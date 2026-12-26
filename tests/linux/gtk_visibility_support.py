#!/usr/bin/python3
"""Shared observation, CLI/MCP transport and simulated-user recording helpers.

The visibility trial uses a workspace build and a private display.
Raw AT-SPI traversal only reads state; target writes use aad.
"""
import ctypes as C
import hashlib
import json
import os
from pathlib import Path
import select
import shlex
import subprocess as S
import sys
import threading
import time
import traceback

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
OUT = Path(os.environ['OMEM_ARTIFACTS'])
AAD = Path(os.environ.get('AAD_BIN', REPO / 'target/debug/aad')).resolve()


def save(name, value):
    (OUT / name).write_text(json.dumps(value, indent=2, ensure_ascii=False) + '\n')


def run(label, argv, timeout=45):
    result = S.run([str(a) for a in argv], capture_output=True, text=True, timeout=timeout)
    record = dict(command=shlex.join([str(a) for a in argv]), exit=result.returncode,
                  stdout=result.stdout, stderr=result.stderr)
    save(label + '.json', record)
    try:
        data = json.loads(result.stdout)
    except ValueError:
        data = None
    return result.returncode, data


def truth(path, kind='state'):
    values = []
    if path.exists():
        for line in path.read_text().splitlines():
            try:
                data = json.loads(line)
                if data.get('kind') == kind:
                    values.append(data)
            except ValueError:
                pass
    return values


def wait(check, seconds=15):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        value = check()
        if value:
            return value
        time.sleep(.05)
    raise RuntimeError('readiness check timed out')


class Recorder:
    def __init__(self):
        self.lib = C.CDLL('libX11.so.6')
        self.lib.XOpenDisplay.argtypes = [C.c_char_p]
        self.lib.XOpenDisplay.restype = C.c_void_p
        self.lib.XDefaultRootWindow.argtypes = [C.c_void_p]
        self.lib.XDefaultRootWindow.restype = C.c_ulong
        self.lib.XInternAtom.argtypes = [C.c_void_p, C.c_char_p, C.c_int]
        self.lib.XInternAtom.restype = C.c_ulong
        self.lib.XGetInputFocus.argtypes = [C.c_void_p, C.POINTER(C.c_ulong), C.POINTER(C.c_int)]
        self.lib.XQueryPointer.argtypes = [C.c_void_p, C.c_ulong, C.POINTER(C.c_ulong), C.POINTER(C.c_ulong), C.POINTER(C.c_int), C.POINTER(C.c_int), C.POINTER(C.c_int), C.POINTER(C.c_int), C.POINTER(C.c_uint)]
        self.lib.XGetWindowProperty.argtypes = [C.c_void_p, C.c_ulong, C.c_ulong, C.c_long, C.c_long, C.c_int, C.c_ulong, C.POINTER(C.c_ulong), C.POINTER(C.c_int), C.POINTER(C.c_ulong), C.POINTER(C.c_ulong), C.POINTER(C.POINTER(C.c_ubyte))]
        self.lib.XFree.argtypes = [C.c_void_p]
        self.lib.XCloseDisplay.argtypes = [C.c_void_p]
        self.display = self.lib.XOpenDisplay(None)
        assert self.display
        self.root = self.lib.XDefaultRootWindow(self.display)
        self.atom = self.lib.XInternAtom(self.display, b'_NET_ACTIVE_WINDOW', 0)
        self.samples = []
        self.sent = []
        self.stop_event = threading.Event()

    def sample(self):
        focus, revert = C.c_ulong(), C.c_int()
        self.lib.XGetInputFocus(self.display, C.byref(focus), C.byref(revert))
        root, child, x, y, wx, wy, mask = C.c_ulong(), C.c_ulong(), C.c_int(), C.c_int(), C.c_int(), C.c_int(), C.c_uint()
        self.lib.XQueryPointer(self.display, self.root, C.byref(root), C.byref(child), C.byref(x), C.byref(y), C.byref(wx), C.byref(wy), C.byref(mask))
        actual, fmt, count, left, data = C.c_ulong(), C.c_int(), C.c_ulong(), C.c_ulong(), C.POINTER(C.c_ubyte)()
        self.lib.XGetWindowProperty(self.display, self.root, self.atom, 0, 1, 0, 0, C.byref(actual), C.byref(fmt), C.byref(count), C.byref(left), C.byref(data))
        active = C.cast(data, C.POINTER(C.c_ulong))[0] if count.value else 0
        if data:
            self.lib.XFree(data)
        return dict(time_ns=time.monotonic_ns(), focus=focus.value, active=active, pointer=[x.value,y.value])

    @staticmethod
    def signature(sample):
        return (sample['focus'], sample['active'], tuple(sample['pointer']))

    def monitor(self):
        while not self.stop_event.is_set():
            self.samples.append(self.sample())
            self.stop_event.wait(.01)

    def input(self):
        index = 0
        target = time.monotonic()
        alphabet = 'abcdefghijklmnopqrstuvwxyz0123456789'
        while not self.stop_event.is_set():
            char = alphabet[index % len(alphabet)]
            event = dict(time_ns=time.monotonic_ns(), char=char, index=index)
            result = S.run(['xdotool','key','--delay','0',char], capture_output=True, text=True)
            event['exit'] = result.returncode
            event['stderr'] = result.stderr
            self.sent.append(event)
            index += 1
            target += .08
            self.stop_event.wait(max(0, target-time.monotonic()))

    def start(self):
        self.baseline = self.sample()
        # A deliberately changed signature and dropped character must fail.
        changed = dict(self.baseline, focus=self.baseline['focus']+1)
        probe = self.assess([changed], self.baseline, 'abc', 'ac')
        assert probe['violations']==1 and not probe['input_exact'],probe
        self.threads = [threading.Thread(target=self.monitor), threading.Thread(target=self.input)]
        for thread in self.threads:
            thread.start()

    @classmethod
    def assess(cls, samples, baseline, sent, received):
        return dict(violations=sum(cls.signature(s)!=cls.signature(baseline) for s in samples),
                    input_exact=sent==received)

    def finish(self):
        self.stop_event.set()
        for thread in self.threads:
            thread.join(3)
        self.lib.XCloseDisplay(self.display)


# Required effect of each window-state cell, judged per stage: the button
# click counter rises by exactly one, the multiline text equals the requested
# value, and the GTK 4.8 single-line entry stays rejected with its value
# unchanged (a masked GtkEntry looks the same as a plain one). Scroll is
# recorded only.
STAGES = ['partial', 'covered', 'minimized']
EXPECT = dict(button='+1', multiline='value', entry='reject')


def cell_effect(expected, cell):
    if expected == '+1':
        return cell['exit'] == 0 and cell['after'] == cell['before'] + 1
    if expected == 'value':
        return cell['exit'] == 0 and cell['after'] == cell['action']['value']
    return cell['exit'] != 0 and cell['after'] == cell['before']


def judge(cells, summary):
    """Product verdict over the collected cells and A's input/desktop record."""
    rows = []
    for cell in cells:
        expected = EXPECT.get(cell['key'])
        if expected is None:
            continue
        effect = cell_effect(expected, cell)
        quiet = cell['desktop_samples'] > 0 and cell['desktop_unchanged']
        rows.append(dict(stage=cell['stage'], key=cell['key'], expected=expected, exit=cell['exit'],
                         before=cell['before'], after=cell['after'], effect=effect, quiet=quiet,
                         passed=effect and quiet))
    seen = [(r['stage'], r['key']) for r in rows]
    missing = [[s, k] for s in STAGES for k in EXPECT if seen.count((s, k)) != 1]
    user = dict(input_exact=summary['input_exact'], send_exit_ok=summary['send_exit_ok'],
                characters=len(summary['sent']), desktop_violations=summary['violations'])
    user_ok = (user['input_exact'] and user['send_exit_ok'] and user['characters'] > 0
               and user['desktop_violations'] == 0)
    return dict(cells=rows, missing=missing, user=user,
                passed=user_ok and not missing and all(r['passed'] for r in rows))


def judge_selfcheck():
    """Rejected, ineffective or noisy cells must fail the same judge."""
    def cell(stage, key, exit, before, after, value=None):
        action = {'type': 'fill', 'value': value} if value is not None else {'type': 'invoke'}
        return dict(stage=stage, key=key, action=action, exit=exit, before=before, after=after,
                    desktop_samples=5, desktop_unchanged=True)
    good = []
    for i, stage in enumerate(STAGES):
        good += [cell(stage, 'button', 0, i, i + 1),
                 cell(stage, 'entry', 1, '', ''),
                 cell(stage, 'multiline', 0, 'old', 'new ' + stage, 'new ' + stage)]
    user = dict(input_exact=True, send_exit_ok=True, sent='abc', violations=0)
    assert judge(good, user)['passed']
    broken = {
        'button rejected': ('minimized', 'button', dict(exit=1, after=2)),
        'button success without click': ('minimized', 'button', dict(after=2)),
        'button clicked twice': ('minimized', 'button', dict(after=4)),
        'multiline rejected': ('covered', 'multiline', dict(exit=1, after='old')),
        'multiline success without write': ('covered', 'multiline', dict(after='old')),
        'entry accepted': ('partial', 'entry', dict(exit=0, after='x')),
        'entry rejected but changed': ('partial', 'entry', dict(after='x')),
        'desktop changed in window': ('covered', 'button', dict(desktop_unchanged=False)),
        'no desktop sample in window': ('covered', 'button', dict(desktop_samples=0)),
    }
    for label, (stage, key, change) in broken.items():
        cells = [dict(c, **change) if (c['stage'], c['key']) == (stage, key) else dict(c) for c in good]
        assert not judge(cells, user)['passed'], label
    assert not judge(good[:-1], user)['passed'], 'missing cell'
    for change in [dict(input_exact=False), dict(send_exit_ok=False), dict(sent=''), dict(violations=1)]:
        assert not judge(good, dict(user, **change))['passed'], change


class MCP:
    def __init__(self, version):
        self.version = version
        self.index = 0
        self.log = (OUT / ('gtk'+version+'-mcp.ndjson')).open('w')
        self.err = (OUT / ('gtk'+version+'-mcp.stderr')).open('w')
        self.process = S.Popen([str(AAD),'mcp','--allow-input','--provider','desktop.linux_atspi'], stdin=S.PIPE, stdout=S.PIPE, stderr=self.err, text=True)
        self.call('initialize', {'protocolVersion':'2024-11-05','capabilities':{},'clientInfo':{'name':'gtk-semantic-trial','version':'1'}})
        self.process.stdin.write(json.dumps({'jsonrpc':'2.0','method':'notifications/initialized'})+'\n')
        self.process.stdin.flush()

    def call(self, method, params):
        self.index += 1
        request = dict(jsonrpc='2.0', id=self.index, method=method, params=params)
        self.log.write(json.dumps(dict(kind='request',time_ns=time.monotonic_ns(),data=request))+'\n')
        self.log.flush()
        self.process.stdin.write(json.dumps(request)+'\n')
        self.process.stdin.flush()
        if not select.select([self.process.stdout],[],[],45)[0]:
            raise RuntimeError('MCP timeout')
        line = self.process.stdout.readline()
        response = json.loads(line)
        self.log.write(json.dumps(dict(kind='response',time_ns=time.monotonic_ns(),data=response))+'\n')
        self.log.flush()
        return response

    def tool(self, name, args):
        result = self.call('tools/call', dict(name=name, arguments=args))
        if 'error' in result:
            return result
        result = result['result']
        if result.get('structuredContent'):
            return result['structuredContent']
        for content in result.get('content',[]):
            if content.get('type') == 'text':
                try:
                    return json.loads(content['text'])
                except ValueError:
                    return result
        return result

    def close(self):
        self.process.stdin.close()
        try:
            self.process.wait(3)
        except S.TimeoutExpired:
            self.process.terminate()
            self.process.wait(3)
        self.log.close()
        self.err.close()


def raw_tree(pid):
    import gi
    gi.require_version('Atspi','2.0')
    from gi.repository import Atspi
    Atspi.init()
    desktop = Atspi.get_desktop(0)
    result = []
    def walk(acc, depth=0):
        if depth > 15 or len(result)>1500:
            return
        try:
            acc.clear_cache()
            states = acc.get_state_set()
            names = {name:states.contains(getattr(Atspi.StateType,name.upper())) for name in ['enabled','sensitive','showing','visible','editable','checked','selected','focusable','focused']}
            interfaces = list(acc.get_interfaces())
            item = dict(name=acc.get_name(),role=acc.get_role_name(),states=names,interfaces=interfaces,depth=depth)
            action = acc.get_action_iface()
            if action:
                item['actions'] = [action.get_action_name(i) for i in range(action.get_n_actions())]
            item['_acc'] = acc
            result.append(item)
            for i in range(acc.get_child_count()):
                walk(acc.get_child_at_index(i),depth+1)
        except Exception as e:
            result.append(dict(error=str(e),depth=depth))
    for i in range(desktop.get_child_count()):
        app = desktop.get_child_at_index(i)
        if app and app.get_process_id() == pid:
            walk(app)
    return result


def public_raw(nodes):
    return [{k:v for k,v in node.items() if k != '_acc'} for node in nodes]


