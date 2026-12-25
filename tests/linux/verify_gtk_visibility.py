#!/usr/bin/python3
"""GTK4 visibility trial; repeats the GTK3-proven public actions and judges them.

Requires system GTK 4.8/GTK3, Xvfb, xfwm4, xdotool and private D-Bus.
XTest arranges the fixture and generates A's simulated input only.
No raw AT-SPI writes or fallback inputs to target B are performed.
"""
import hashlib
import json
import os
from pathlib import Path
import shlex
import subprocess as S
import sys
import time
import traceback
from gtk_visibility_support import (
    AAD, HERE, OUT, REPO, MCP, STAGES, Recorder, judge, judge_selfcheck, public_raw, raw_tree, run, save,
    truth, wait,
)

CASES = [
    ('button', 'Trial button', {'type': 'invoke'}),
    ('entry', 'Trial entry', {'type': 'fill', 'value': 'visibility entry'}),
    ('multiline', 'Trial multiline', {'type': 'fill', 'value': 'visibility\nmultiline'}),
    ('scroll', 'Trial list scroll', {'type': 'scroll', 'direction': 'down', 'notches': 3}),
]


def screenshot(label):
    # Independent GTK3 root capture, never taken from aad's snapshot data.
    code = ('import gi; gi.require_version("Gdk", "3.0"); '
            'from gi.repository import Gdk; '
            'w=Gdk.get_default_root_window(); '
            'p=Gdk.pixbuf_get_from_window(w,0,0,w.get_width(),w.get_height()); '
            'p.savev(__import__("sys").argv[1],"png",[],[])')
    rc, _ = run(label + '-capture', ['/usr/bin/python3', '-c', code, OUT / (label + '.png')])
    assert rc == 0


def inside():
    processes, handles = [], []
    recorder = mcp = None

    def launch(argv, name):
        out, err = (OUT / (name + '.stdout')).open('w'), (OUT / (name + '.stderr')).open('w')
        handles.extend([out, err])
        p = S.Popen([str(a) for a in argv], stdout=out, stderr=err)
        processes.append(p)
        save(name + '-launch.json', {'argv': [str(a) for a in argv], 'pid': p.pid})
        return p

    judge_selfcheck()
    try:
        launch(['xfwm4', '--compositor=off'], 'wm')
        wait(lambda: 'window id' in S.run(['xprop', '-root', '_NET_SUPPORTING_WM_CHECK'], capture_output=True, text=True).stdout)
        b = launch(['/usr/bin/python3', HERE / 'gtk_semantic_fixture.py', '4'], 'target')
        bp = OUT / 'target.stdout'
        wait(lambda: truth(bp, 'ready'))
        a = launch(['/usr/bin/python3', HERE / 'gtk_semantic_fixture.py', '3', 'user'], 'user')
        ap = OUT / 'user.stdout'
        wait(lambda: truth(ap, 'ready'))

        def xid(pid):
            return wait(lambda: S.run(['xdotool', 'search', '--onlyvisible', '--pid', str(pid)], capture_output=True, text=True).stdout.strip()).splitlines()[-1]

        ax, bx = xid(a.pid), xid(b.pid)
        for i, args in enumerate([
            ('windowmove', bx, '260', '130'), ('windowmove', ax, '100', '90'),
            ('windowactivate', '--sync', ax), ('mousemove', '150', '140'),
        ]):
            rc, _ = run('setup-' + str(i), ['xdotool', *args])
            assert rc == 0
        time.sleep(.4)
        rc, apps = run('apps', [AAD, '--compact', 'apps'])
        assert rc == 0, apps
        resources = [r['resource_id'] for r in apps['apps'] if r.get('metadata', {}).get('process_id') == b.pid]
        assert len(resources) == 1, apps
        resource = resources[0]
        mcp = MCP('4')
        save('mcp-tools.json', mcp.call('tools/list', {}))
        save('mcp-targets.json', mcp.tool('control_targets', {}))
        recorder = Recorder()
        assert recorder.sample()['active'] == int(ax)
        recorder.start()
        cells, stages = [], []
        for stage in STAGES:
            if stage == 'covered':
                rc, _ = run('covered-arrange', ['xdotool', 'windowsize', ax, '1100', '1050'])
                assert rc == 0
            elif stage == 'minimized':
                rc, _ = run('minimized-arrange', ['xdotool', 'windowminimize', bx])
                assert rc == 0
            time.sleep(.5)
            run(stage + '-geometry-A', ['xdotool', 'getwindowgeometry', '--shell', ax])
            run(stage + '-geometry-B', ['xdotool', 'getwindowgeometry', '--shell', bx])
            run(stage + '-xwininfo-B', ['xwininfo', '-id', bx, '-stats'])
            run(stage + '-wm-B', ['xprop', '-id', bx, 'WM_STATE', '_NET_WM_STATE'])
            run(stage + '-stack', ['xprop', '-root', '_NET_CLIENT_LIST_STACKING', '_NET_ACTIVE_WINDOW'])
            screenshot(stage)
            rc, snap = run(stage + '-snapshot', [AAD, '--compact', 'snapshot', resource])
            # A fresh observer process avoids reusing libatspi's object cache
            # across map/unmap transitions. The regular aad CLI is also fresh.
            rc_raw, raw = run(stage + '-fresh-observer', [
                '/usr/bin/python3', str(Path(__file__).resolve()), 'raw', str(b.pid),
            ])
            assert rc_raw == 0 and raw, raw
            save(stage + '-raw.json', raw)
            stages.append({'stage': stage, 'snapshot_exit': rc, 'snapshot': snap, 'raw': raw,
                           'truth': truth(bp)[-1], 'time_ns': time.monotonic_ns()})
            for key, name, base_action in CASES:
                action = dict(base_action)
                if action['type'] == 'fill':
                    action['value'] += ' ' + stage
                before = truth(bp)[-1]
                started = time.monotonic_ns()
                if key != 'scroll':
                    # Same name + observed role as the preceding GTK3 CLI trial.
                    nodes = (snap or {}).get('data', snap or {}).get('nodes', [])
                    matches = [n for n in nodes if n.get('name') == name and n.get('role') != 'label']
                    args = [AAD, '--compact', 'do', action['type'], resource, '--name', name]
                    if len(matches) == 1:
                        args += ['--role', matches[0]['role']]
                    if action['type'] == 'fill':
                        args += ['--value', action['value']]
                    rc, response = run(stage + '-' + key + '-cli', args)
                else:
                    obs = mcp.tool('control_observe', {'resource_id': resource, 'view': {'mode': 'nodes'}})
                    save(stage + '-scroll-observe.json', obs)
                    data = obs.get('data', obs)
                    matches = [n for n in data.get('nodes', []) if n.get('name') == name and n.get('role') != 'label']
                    if len(matches) == 1:
                        node = matches[0]
                        target = node.get('target') or dict(session_id=obs['session_id'], resource_id=resource,
                                                            observation_id=data['observation_id'], node_id=node['node_id'])
                        response = mcp.tool('control_act', {'target': target, 'action': action})
                        rc = int(bool(response.get('error')))
                    else:
                        response, rc = {'observation': obs, 'act_not_sent': 'target not observable'}, 1
                    save(stage + '-scroll-mcp.json', response)
                # GTK 4 emits clicked ~250 ms after the activate action.
                time.sleep(.8)
                after = truth(bp)[-1]
                cell = dict(stage=stage, key=key, action=action, exit=rc, response=response,
                            before=before[key], after=after[key], start_ns=started, end_ns=time.monotonic_ns())
                cells.append(cell)
                save('cells.json', cells)
                print(json.dumps(cell), flush=True)
        recorder.finish()
        time.sleep(.25)
        sent = ''.join(e['char'] for e in recorder.sent)
        received = ''.join(e['char'] for e in truth(ap, 'key'))
        for cell in cells:
            samples = [s for s in recorder.samples if cell['start_ns'] <= s['time_ns'] <= cell['end_ns']]
            cell['desktop_samples'] = len(samples)
            cell['desktop_unchanged'] = all(Recorder.signature(s) == Recorder.signature(recorder.baseline) for s in samples)
        save('cells.json', cells)
        save('stages.json', stages)
        save('sent.json', recorder.sent)
        with (OUT / 'desktop.ndjson').open('w') as f:
            for sample in recorder.samples:
                f.write(json.dumps(sample) + '\n')
        summary = dict(pid=b.pid, resource=resource, user_xid=int(ax), target_xid=int(bx),
                       baseline=recorder.baseline, cells=cells, samples=len(recorder.samples),
                       sent=sent, received=received, send_exit_ok=all(e['exit'] == 0 for e in recorder.sent),
                       recorder_negative_selfcheck=True,
                       **Recorder.assess(recorder.samples, recorder.baseline, sent, received))
        summary['verdict'] = judge(cells, summary)
        save('summary.json', summary)
        print(json.dumps(dict(verdict=summary['verdict'])), flush=True)
        return 0 if summary['verdict']['passed'] else 1
    finally:
        if recorder and not recorder.stop_event.is_set():
            recorder.finish()
        if mcp:
            mcp.close()
        for p in reversed(processes):
            p.terminate()
            try:
                p.wait(3)
            except S.TimeoutExpired:
                p.kill()
                p.wait()
        for f in handles:
            f.close()


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    if len(sys.argv) > 1 and sys.argv[1] == 'raw':
        print(json.dumps(public_raw(raw_tree(int(sys.argv[2])))), flush=True)
        return 0
    if len(sys.argv) > 1 and sys.argv[1] == 'inside':
        return inside()
    head = S.check_output(['git', 'rev-parse', 'HEAD'], cwd=REPO, text=True).strip()
    dirty = S.check_output(['git', 'status', '--porcelain', '--', 'crates', 'plugins', 'Cargo.toml', 'Cargo.lock'],
                           cwd=REPO, text=True)
    save('identity.json', dict(head=head, product_sources_dirty=bool(dirty), binary=str(AAD.resolve()), sha256=hashlib.sha256(AAD.read_bytes()).hexdigest(),
                               version=S.check_output([AAD, '--version'], text=True).strip(),
                               platform=S.check_output(['uname', '-a'], text=True).strip(), python='/usr/bin/python3',
                               fixture_hashes={p.name: hashlib.sha256(p.read_bytes()).hexdigest() for p in
                                               [HERE / 'gtk_semantic_fixture.py', HERE / 'gtk_visibility_support.py', Path(__file__)]}))
    env = os.environ.copy()
    for key in ['NO_AT_BRIDGE', 'AT_SPI_BUS_ADDRESS', 'DBUS_SESSION_BUS_ADDRESS', 'GTK_MODULES', 'AAD_LINUX_XTEST_HELPER', 'AAD_CDP_PORT',
                'DISPLAY', 'WAYLAND_DISPLAY']:
        env.pop(key, None)
    env.update(GDK_BACKEND='x11', GSK_RENDERER='cairo', GTK_A11Y='atspi', GTK_USE_PORTAL='0', GIO_USE_VFS='local',
               GSETTINGS_BACKEND='memory', XDG_SESSION_TYPE='x11', XDG_CURRENT_DESKTOP='XFCE')
    argv = ['dbus-run-session', '--', 'xvfb-run', '-a', '-s', '-screen 0 1600x1200x24 -nolisten tcp',
            '/usr/bin/python3', str(Path(__file__).resolve()), 'inside']
    r = S.run(argv, env=env, capture_output=True, text=True, timeout=240)
    (OUT / 'session.stdout').write_text(r.stdout)
    (OUT / 'session.stderr').write_text(r.stderr)
    save('session.json', dict(command=shlex.join(argv), exit=r.returncode))
    print(r.stdout, flush=True)
    if r.returncode:
        print(r.stderr[-4000:], file=sys.stderr, flush=True)
    return r.returncode


if __name__ == '__main__':
    try:
        sys.exit(main())
    except Exception:
        (OUT / 'exception.txt').write_text(traceback.format_exc())
        raise
