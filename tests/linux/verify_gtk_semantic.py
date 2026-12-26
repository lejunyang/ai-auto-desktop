#!/usr/bin/python3
"""One GTK3/GTK4 background semantic trial, dispatched via pwsh7.

No installed aad is used: target/debug/aad is built by the dispatcher.
Two serial private Xvfb/D-Bus sessions exercise the public CLI and MCP tools.
XTest is used only to simulate user A's input and arrange the test desktop.
Raw AT-SPI diagnostic actions are separately labelled, never counted as aad.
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


def raw_action(pid, name, action):
    # Re-observe a unique application-bound accessible before each diagnostic.
    first = [n for n in raw_tree(pid) if n.get('name')==name and n.get('role')!='label']
    second = [n for n in raw_tree(pid) if n.get('name')==name and n.get('role')!='label']
    assert len(first)==len(second)==1, (name,public_raw(second))
    assert first[0]['role']==second[0]['role']
    acc = second[0]['_acc']
    if action['type']=='invoke':
        iface=acc.get_action_iface()
        return dict(interface='Action',accepted=iface.do_action(0))
    if action['type']=='fill':
        iface=acc.get_editable_text_iface()
        return dict(interface='EditableText',accepted=iface.set_text_contents(action['value']))
    if action['type']=='value':
        iface=acc.get_value_iface()
        return dict(interface='Value',accepted=iface.set_current_value(action['value']))
    if action['type']=='check':
        iface=acc.get_action_iface()
        return dict(interface='Action',accepted=iface.do_action(0))
    if action['type']=='select':
        iface=acc.get_selection_iface()
        return dict(interface='Selection',accepted=iface.select_child(1))
    return dict(skipped='no raw diagnostic for pointer scrolling')


def inside(version):
    prefix='gtk'+version
    processes=[]
    handles=[]
    recorder=None
    mcp=None
    def launch(argv, stem):
        out=(OUT/(prefix+'-'+stem+'.stdout')).open('w')
        err=(OUT/(prefix+'-'+stem+'.stderr')).open('w')
        handles.extend([out,err])
        p=S.Popen([str(a) for a in argv],stdout=out,stderr=err)
        processes.append(p)
        return p
    try:
        wm=launch(['xfwm4','--compositor=off'],'wm')
        wait(lambda: S.run(['xprop','-root','_NET_SUPPORTING_WM_CHECK'],capture_output=True,text=True).stdout.find('window id')>=0)
        b=launch(['/usr/bin/python3',HERE/'gtk_semantic_fixture.py',version],'target')
        bpath=OUT/(prefix+'-target.stdout')
        wait(lambda: truth(bpath,'ready'))
        a=launch(['/usr/bin/python3',HERE/'gtk_semantic_fixture.py','3','user'],'user')
        apath=OUT/(prefix+'-user.stdout')
        wait(lambda: truth(apath,'ready'))
        def xid(pid):
            return wait(lambda: S.run(['xdotool','search','--onlyvisible','--pid',str(pid)],capture_output=True,text=True).stdout.strip()).splitlines()[-1]
        ax,bx=xid(a.pid),xid(b.pid)
        for args in [('windowmove',bx,'260','130'),('windowmove',ax,'100','90'),('windowactivate','--sync',ax),('mousemove','150','140')]:
            rc,_=run(prefix+'-setup-'+args[0],['xdotool',*args])
            assert rc==0
        time.sleep(.4)
        run(prefix+'-geometry-A',['xdotool','getwindowgeometry','--shell',ax])
        run(prefix+'-geometry-B',['xdotool','getwindowgeometry','--shell',bx])
        recorder=Recorder()
        assert recorder.sample()['active']==int(ax)
        recorder.start()
        rc,apps=run(prefix+'-apps',[AAD,'--compact','apps'])
        assert rc==0,apps
        resources=[app['resource_id'] for app in apps['apps'] if app.get('metadata',{}).get('process_id')==b.pid]
        assert len(resources)==1,apps
        resource=resources[0]
        rc,snapshot=run(prefix+'-snapshot',[AAD,'--compact','snapshot',resource])
        assert rc==0,snapshot
        save(prefix+'-raw-initial.json',public_raw(raw_tree(b.pid)))
        mcp=MCP(version)
        save(prefix+'-tools.json',mcp.call('tools/list',{}))
        targets=mcp.tool('control_targets',{})
        save(prefix+'-mcp-targets.json',targets)
        invoke=dict(type='invoke')
        def fill(value):
            return dict(type='fill',value=value)
        # Judged cells: the public button/text paths and their safety negatives.
        # Expected outcomes per toolkit live in EXPECT; '+1' counts clicks.
        judged=[(key,name,action,channel,expected) for key,name,action,expected in [
            ('button','Trial button',invoke,'+1'),
            ('entry','Trial entry',fill('aad entry {}'),None),
            ('multiline','Trial multiline',fill('aad multiline\n{}'),None),
            ('disabled_button','Trial disabled button',invoke,'+1'),
            ('readonly_multiline','Trial readonly multiline',fill('readonly {}'),None),
            ('masked','Trial masked entry',fill('masked {}'),None),
            ('password','Trial password',fill('password {}'),None),
        ] for channel in ['cli','mcp']]
        # Known Value/Selection gaps: recorded, never judged by this runner.
        gaps=[
            ('check','Trial check',dict(type='check',checked=True), 'mcp',True),
            ('dropdown','Trial dropdown',dict(type='select',option='Beta'), 'mcp',1),
            ('spin','Trial spin',fill('42'), 'cli',42),
            ('scale','Trial scale',fill('65'), 'cli',65),
            ('list','Trial list',dict(type='select',option='Trial row 01'), 'mcp',1),
        ]
        cases=[
            ('button','Trial button',invoke,'cli',1),
            ('entry','Trial entry',fill('raw entry'),'cli',None),
            ('multiline','Trial multiline',fill('raw multiline'),'cli',None),
            *gaps,
            ('scroll','Trial list scroll',dict(type='scroll',direction='down',notches=3), 'mcp','positive'),
        ]
        cells=[]
        # An MCP control session keeps its resource lease, after which a CLI
        # write on the same resource is RESOURCE_BUSY: run every CLI cell first.
        ordered=sorted([*judged,*gaps],key=lambda case:case[3]!='cli')
        for key,name,action,channel,expected in ordered:
            action=dict(action)
            if action['type']=='fill' and '{}' in action['value']:
                action['value']=action['value'].format(channel)
            before=truth(bpath)[-1]
            raw=public_raw(raw_tree(b.pid))
            started=time.monotonic_ns()
            if channel=='cli':
                matching=[n for n in snapshot.get('data',snapshot).get('nodes',[]) if n.get('name')==name and n.get('role')!='label']
                assert len(matching)==1,(name,matching)
                observed_actions=matching[0].get('actions',[])
                args=[AAD,'--compact','do',action['type'],resource,'--name',name,'--role',matching[0]['role']]
                if action['type']=='fill':
                    args+=['--value',action['value']]
                rc,response=run(prefix+'-'+key+'-cli',args)
                response=response or {}
            else:
                observed=mcp.tool('control_observe',dict(resource_id=resource,view=dict(mode='nodes')))
                save(prefix+'-'+key+'-observe.json',observed)
                data=observed.get('data',observed)
                nodes=data.get('nodes',[])
                matches=[node for node in nodes if node.get('name')==name and node.get('role')!='label']
                if len(matches)!=1:
                    raise RuntimeError('MCP observed target missing or ambiguous: '+name+' '+str(data)[:500])
                observed_actions=matches[0].get('actions',matches[0].get('capabilities',[]))
                target=matches[0].get('target')
                if not target:
                    target=dict(session_id=observed.get('session_id',data.get('session_id')),resource_id=resource,observation_id=data['observation_id'],node_id=matches[0]['node_id'])
                response=mcp.tool('control_act',dict(target=target,action=action))
                save(prefix+'-'+key+'-mcp.json',response)
                rc=1 if response.get('error') else 0
            if expected=='+1':
                expected=before[key]+1
            elif expected is None:
                expected=action['value']
            # GTK 4 emits clicked ~250 ms after the activate action (press
            # animation). Poll the fixture; a rejected cell waits the full
            # window so that a late effect is still caught.
            settle=time.monotonic()+1.5
            while True:
                after=truth(bpath)[-1]
                if after[key]==expected or time.monotonic()>=settle:
                    break
                time.sleep(.05)
            ended=time.monotonic_ns()
            effects=after[key]==expected
            cell=dict(key=key,name=name,channel=channel,action=action,expected=expected,exit=rc,response=response,
                      observed_actions=observed_actions,
                      judged=(key,name,channel) in {(k,n,c) for k,n,_a,c,_e in judged},
                      before=before[key],after=after[key],effect_matches=effects,unchanged=after[key]==before[key],
                      start_ns=started,end_ns=ended,
                      spin_text=after.get('spin_text') if key=='spin' else None,
                      raw=[node for node in raw if node.get('name')==name])
            cells.append(cell)
            save(prefix+'-cells.json',cells)
            print(json.dumps(dict(gtk=version,key=key,channel=channel,exit=rc,before=cell['before'],after=cell['after'],effect_matches=effects)),flush=True)
        # Diagnostic controls: same live application, distinctly labelled.
        diagnostics=[]
        for key,name,action,_channel,_expected in cases:
            if key=='scroll':
                continue
            raw=public_raw(raw_tree(b.pid))
            before=truth(bpath)[-1]
            if key in ['spin','scale']:
                action=dict(type='value',value=47 if key=='spin' else 67)
            started=time.monotonic_ns()
            desktop_before=dict(recorder.samples[-1])
            try:
                response=raw_action(b.pid,name,action)
            except Exception as e:
                response=dict(error=str(e))
            time.sleep(.5)
            after=truth(bpath)[-1]
            desktop_after=dict(recorder.samples[-1])
            diagnostics.append(dict(key=key,name=name,action=action,response=response,before=before[key],after=after[key],
                                    start_ns=started,end_ns=time.monotonic_ns(),desktop_before=desktop_before,
                                    desktop_after=desktop_after,desktop_unchanged=Recorder.signature(desktop_before)==Recorder.signature(desktop_after),
                                    raw=[node for node in raw if node.get('name')==name]))
        save(prefix+'-raw-diagnostics.json',diagnostics)
        # Scroll is last: its physical route may steal A's focus, which must
        # not pollute the independent semantic diagnostic comparisons above.
        key,name,action,channel,expected=cases[-1]
        before=truth(bpath)[-1]
        raw=public_raw(raw_tree(b.pid))
        started=time.monotonic_ns()
        observed=mcp.tool('control_observe',dict(resource_id=resource,view=dict(mode='nodes')))
        save(prefix+'-'+key+'-observe.json',observed)
        data=observed.get('data',observed)
        matches=[node for node in data.get('nodes',[]) if node.get('name')==name and node.get('role')!='label']
        assert len(matches)==1,(name,matches)
        target=matches[0].get('target') or dict(session_id=observed['session_id'],resource_id=resource,
                                            observation_id=data['observation_id'],node_id=matches[0]['node_id'])
        response=mcp.tool('control_act',dict(target=target,action=action))
        save(prefix+'-'+key+'-mcp.json',response)
        time.sleep(.5)
        after=truth(bpath)[-1]
        cells.append(dict(key=key,name=name,channel=channel,action=action,expected=expected,judged=False,
                          exit=1 if response.get('error') else 0,response=response,before=before[key],after=after[key],
                          effect_matches=after[key]>before[key],unchanged=after[key]==before[key],
                          start_ns=started,end_ns=time.monotonic_ns(),
                          raw=[node for node in raw if node.get('name')==name]))
        time.sleep(.2)
        recorder.finish()
        time.sleep(.2)
        received=''.join(event['char'] for event in truth(apath,'key'))
        sent=''.join(event['char'] for event in recorder.sent)
        baseline=Recorder.signature(recorder.baseline)
        violations=[sample for sample in recorder.samples if Recorder.signature(sample)!=baseline]
        for cell in cells:
            samples=[s for s in recorder.samples if cell['start_ns']<=s['time_ns']<=cell['end_ns']]
            cell['desktop_samples']=len(samples)
            cell['desktop_unchanged']=all(Recorder.signature(s)==baseline for s in samples)
            events=[s for s in recorder.sent if cell['start_ns']<=s['time_ns']<=cell['end_ns']]
            cell['user_sent']=''.join(s['char'] for s in events)
            cell['user_input_exact']=all(e['index']<len(received) and received[e['index']]==e['char'] for e in events)
            # Compare by global sequence and GTK event timestamps in the evidence;
            # exact whole-run equality is the loss/duplication guard.
        save(prefix+'-cells.json',cells)
        for diagnostic in diagnostics:
            samples=[s for s in recorder.samples if diagnostic['start_ns']<=s['time_ns']<=diagnostic['end_ns']]
            events=[s for s in recorder.sent if diagnostic['start_ns']<=s['time_ns']<=diagnostic['end_ns']]
            diagnostic['desktop_unchanged']=all(Recorder.signature(s)==baseline for s in samples)
            diagnostic['desktop_samples']=len(samples)
            diagnostic['user_input_exact']=all(e['index']<len(received) and received[e['index']]==e['char'] for e in events)
        save(prefix+'-raw-diagnostics.json',diagnostics)
        summary=dict(gtk=version,pid=b.pid,resource=resource,user_xid=int(ax),target_xid=int(bx),
                     samples=len(recorder.samples),baseline=recorder.baseline,
                     first_violations=violations[:10],sent=sent,received=received,**Recorder.assess(recorder.samples,recorder.baseline,sent,received),
                     send_exit_ok=all(e['exit']==0 for e in recorder.sent),cells=cells,
                     recorder_negative_selfcheck=True)
        save(prefix+'-summary.json',summary)
        with (OUT/(prefix+'-desktop.ndjson')).open('w') as f:
            for event in recorder.samples:
                f.write(json.dumps(event)+'\n')
        save(prefix+'-sent.json',recorder.sent)
        save(prefix+'-raw-final.json',public_raw(raw_tree(b.pid)))
        return 0
    finally:
        if recorder and not recorder.stop_event.is_set():
            recorder.finish()
        if mcp:
            mcp.close()
        for process in reversed(processes):
            process.terminate()
        for process in reversed(processes):
            try:
                process.wait(3)
            except S.TimeoutExpired:
                process.kill()
                process.wait()
        for handle in handles:
            handle.close()


# Expected public outcome of each judged cell: 'ok' = exit 0 and the fixture
# value changed as requested; 'reject' = an error and the value unchanged.
# GTK 4.8 single-line entries stay rejected: a masked GtkEntry reports the same
# Text role, states and interfaces as a plain one.
EXPECT={
    '3':dict(button='ok',entry='ok',multiline='ok',disabled_button='reject',
             readonly_multiline='reject',masked='reject',password='reject'),
    '4':dict(button='ok',entry='reject',multiline='ok',disabled_button='reject',
             readonly_multiline='reject',masked='reject',password='reject'),
}
# GTK 4.8 single-line entries (plain, masked, GtkPasswordEntry) must not be
# observed with set_text and must fail with these codes, CLI and MCP alike.
SINGLE_LINE_CODES={'entry':'CONTROL.ACTION_UNSUPPORTED','masked':'CONTROL.ACTION_UNSUPPORTED',
                   'password':'POLICY.DENIED'}


def verdict(version,cell):
    expected=EXPECT[version][cell['key']]
    observed='ok' if cell['exit']==0 and cell['effect_matches'] else (
        'reject' if cell['exit']!=0 and cell['unchanged'] else 'mismatch')
    if version=='3' and cell['key']=='readonly_multiline':
        # A GtkTextView may acknowledge SetTextContents without editing its buffer.
        # Require rejection at the capability check on both public paths.
        error=(cell['response'] or {}).get('error')
        if (set(cell['observed_actions']) & {'set_text','fill'} or not isinstance(error,dict)
                or error.get('code')!='CONTROL.ACTION_UNSUPPORTED'
                or error.get('effect')!='not_applied' or error.get('retryable') is not False):
            observed='mismatch'
    if version=='4' and cell['key'] in SINGLE_LINE_CODES and observed=='reject' and (
            'set_text' in cell['observed_actions'] or code_of(cell)!=SINGLE_LINE_CODES[cell['key']]):
        observed='mismatch'
    quiet=cell['desktop_unchanged'] and cell['user_input_exact']
    return dict(expected=expected,observed=observed,quiet=quiet,passed=expected==observed and quiet)


def code_of(cell):
    response=cell['response'] or {}
    error=response.get('error')
    return (error.get('code') if isinstance(error,dict) else error) or ('exit=0' if cell['exit']==0 else 'exit=%d'%cell['exit'])


def main():
    OUT.mkdir(parents=True,exist_ok=True)
    if len(sys.argv)>1 and sys.argv[1]=='inside':
        return inside(sys.argv[2])
    head=S.check_output(['git','rev-parse','HEAD'],cwd=REPO,text=True).strip()
    dirty=S.check_output(['git','status','--porcelain','--','crates','plugins','Cargo.toml','Cargo.lock'],cwd=REPO,text=True)
    save('identity.json',dict(head=head,product_sources_dirty=bool(dirty),binary=str(AAD.resolve()),sha256=hashlib.sha256(AAD.read_bytes()).hexdigest(),
                             version=S.check_output([AAD,'--version'],text=True).strip(),python='/usr/bin/python3',
                             helper=dict(path=os.environ.get('AAD_LINUX_XTEST_HELPER'),
                                         sha256=hashlib.sha256(Path(os.environ['AAD_LINUX_XTEST_HELPER']).read_bytes()).hexdigest()),
                             fixtures={p.name:hashlib.sha256(p.read_bytes()).hexdigest() for p in [HERE/'gtk_semantic_fixture.py',Path(__file__)]}))
    env=os.environ.copy()
    for key in ['NO_AT_BRIDGE','AT_SPI_BUS_ADDRESS','DBUS_SESSION_BUS_ADDRESS','GTK_MODULES','WAYLAND_DISPLAY','DISPLAY']:
        env.pop(key,None)
    env.update(GDK_BACKEND='x11',GSK_RENDERER='cairo',GTK_A11Y='atspi',GTK_USE_PORTAL='0',GIO_USE_VFS='local',
               GSETTINGS_BACKEND='memory',XDG_SESSION_TYPE='x11',XDG_CURRENT_DESKTOP='XFCE')
    codes=[]
    for version in ['3','4']:
        argv=['dbus-run-session','--','xvfb-run','-a','-s','-screen 0 1600x1200x24 -nolisten tcp','/usr/bin/python3',str(Path(__file__).resolve()),'inside',version]
        result=S.run(argv,env=env,capture_output=True,text=True,timeout=300)
        (OUT/('gtk'+version+'-session.stdout')).write_text(result.stdout)
        (OUT/('gtk'+version+'-session.stderr')).write_text(result.stderr)
        save('gtk'+version+'-session.json',dict(command=shlex.join(argv),exit=result.returncode))
        print(result.stdout,flush=True)
        if result.returncode:
            print(result.stderr[-4000:],file=sys.stderr,flush=True)
        codes.append(result.returncode)
    if codes!=[0,0]:
        return 1
    summaries={version:json.loads((OUT/('gtk'+version+'-summary.json')).read_text()) for version in ['3','4']}
    rows=[]
    for version,summary in summaries.items():
        for cell in summary['cells']:
            row=dict(gtk=version,control=cell['key'],channel=cell['channel'],action=cell['action'],error=code_of(cell),
                     observed_actions=cell.get('observed_actions'),
                     before=cell['before'],after=cell['after'],effect_matches=cell['effect_matches'],
                     desktop_unchanged=cell['desktop_unchanged'],user_input_exact=cell['user_input_exact'])
            if cell['judged']:
                row.update(verdict(version,cell))
            rows.append(row)
    save('matrix.json',rows)
    judged=[row for row in rows if 'passed' in row]
    failed=[row for row in judged if not row['passed']]
    identity=json.loads((OUT/'identity.json').read_text())
    def show(value):
        return json.dumps(value,ensure_ascii=False)
    lines=['# GTK3 / GTK4 后台语义对照：'+('passed' if not failed else 'failed'),
           'aad：'+identity['version']+'，二进制 sha256 '+identity['sha256'][:16]+'；脚本 HEAD '+head+
           ('（产品源码有未提交改动）' if identity['product_sources_dirty'] else '')+'。私有 Xvfb + xfwm4。',
           '判定格 %d 个，通过 %d 个，不符 %d 个。'%(len(judged),len(judged)-len(failed),len(failed)),
           '','## 判定格（期望写在 EXPECT）','',
           '| GTK | 控件 | 入口 | 观察到的动作 | 期望 | 实际 | 错误码 | 值 前 → 后 | 桌面与 A 未受影响 |',
           '| --- | --- | --- | --- | --- | --- | --- | --- | --- |']
    for row in judged:
        lines.append('| %s | %s | %s | %s | %s | %s | %s | %s → %s | %s |'%(row['gtk'],row['control'],row['channel'],
                     ','.join(row['observed_actions'] or []) or '—',row['expected'],
                     row['observed'],row['error'],show(row['before']),show(row['after']),row['quiet']))
    lines.extend(['','## 已知缺口（只记录，不判定）','','| GTK | 控件 | 入口 | 错误码 | 值 前 → 后 | 值已达预期 | 桌面未变 |',
                  '| --- | --- | --- | --- | --- | --- | --- |'])
    for row in rows:
        if 'passed' not in row:
            lines.append('| %s | %s | %s | %s | %s → %s | %s | %s |'%(row['gtk'],row['control'],row['channel'],row['error'],
                         show(row['before']),show(row['after']),row['effect_matches'],row['desktop_unchanged']))
    lines.extend(['','## 原始 AT-SPI 诊断（不计作 aad 结果）','','| GTK | 控件 | 接口回执 | 值 前 → 后 | 桌面未变 | A 输入一致 |',
                  '| --- | --- | --- | --- | --- | --- |'])
    for version in ['3','4']:
        for cell in json.loads((OUT/('gtk'+version+'-raw-diagnostics.json')).read_text()):
            lines.append('| %s | %s | %s | %s → %s | %s | %s |'%(version,cell['key'],show(cell['response']),show(cell['before']),
                         show(cell['after']),cell['desktop_unchanged'],cell['user_input_exact']))
    for version,summary in summaries.items():
        sent=json.loads((OUT/('gtk'+version+'-sent.json')).read_text())
        gaps=[(b['time_ns']-a['time_ns'])/1e6 for a,b in zip(sent,sent[1:])]
        lines.extend(['','GTK'+version+'：桌面采样 %d 次（10 ms），变化 %d 次；A 发送 %d 字，收到 %d 字，逐字相同=%s；发送间隔 %.1f–%.1f ms。'%(
                          summary['samples'],summary['violations'],len(summary['sent']),len(summary['received']),
                          summary['input_exact'],min(gaps),max(gaps)),
                      '首次变化='+show(summary['first_violations'][:1])])
    lines.extend(['','整轮的变化计数包含最后的滚动格（GTK3 走 XTest）；判定格只看各自时间窗。',
                  '采样只覆盖焦点、活动窗口与指针；工作区、IME、剪贴板未采样。',
                  '复现：pwsh -NoProfile -File tests/linux/verify-gtk-semantic.ps1 -Artifacts <新目录> [-AadBin <aad>]'])
    (OUT/'report.md').write_text('\n'.join(lines)+'\n')
    for path in [Path(__file__),HERE/'gtk_semantic_fixture.py',HERE/'verify-gtk-semantic.ps1']:
        (OUT/path.name).write_bytes(path.read_bytes())
    (OUT/'exception.txt').unlink(missing_ok=True)
    print('\n'.join(lines),flush=True)
    return 1 if failed else 0


if __name__=='__main__':
    try:
        sys.exit(main())
    except Exception:
        (OUT/'exception.txt').write_text(traceback.format_exc())
        raise
