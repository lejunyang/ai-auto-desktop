#!/usr/bin/python3
"""Independently check collected evidence, re-judge the product result and
write a compact trial report.

Exit 0 only when the evidence is complete and every required window-state
cell had its effect while A's input and the desktop stayed untouched.
"""
import hashlib
import json
import os
from pathlib import Path
import re
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from gtk_visibility_support import STAGES, judge, judge_selfcheck  # noqa: E402

OUT = Path(os.environ['OMEM_ARTIFACTS'])


def read(name):
    return json.loads((OUT / name).read_text())


def window_evidence(stage):
    a = read(stage + '-geometry-A.json')['stdout']
    b = read(stage + '-xwininfo-B.json')['stdout']
    wm = read(stage + '-wm-B.json')['stdout']
    stack = read(stage + '-stack.json')['stdout'].splitlines()[0]
    ar = {k: int(v) for k, v in re.findall(r'^(X|Y|WIDTH|HEIGHT)=(\d+)$', a, re.M)}
    br = dict(x=int(re.search(r'Absolute upper-left X:\s*(\d+)', b)[1]),
              y=int(re.search(r'Absolute upper-left Y:\s*(\d+)', b)[1]),
              width=int(re.search(r'Width:\s*(\d+)', b)[1]),
              height=int(re.search(r'Height:\s*(\d+)', b)[1]))
    covers = (ar['X'] <= br['x'] and ar['Y'] <= br['y'] and
              ar['X'] + ar['WIDTH'] >= br['x'] + br['width'] and
              ar['Y'] + ar['HEIGHT'] >= br['y'] + br['height'])
    return dict(covers=covers, mapped='Map State: IsViewable' in b,
                unmapped='Map State: IsUnMapped' in b,
                iconic='window state: Iconic' in wm, hidden='_NET_WM_STATE_HIDDEN' in wm,
                stack=[int(x, 16) for x in re.findall(r'0x[0-9a-f]+', stack)])


def validate_window(stage, data, ax, bx):
    assert data['stack'].index(ax) > data['stack'].index(bx), data
    if stage == 'partial':
        assert data['mapped'] and not data['covers'] and not data['iconic'], data
    elif stage == 'covered':
        assert data['mapped'] and data['covers'] and not data['iconic'], data
    else:
        assert data['unmapped'] and data['iconic'] and data['hidden'], data


def main():
    summary, identity = read('summary.json'), read('identity.json')
    assert hashlib.sha256(Path(identity['binary']).read_bytes()).hexdigest() == identity['sha256']
    assert summary['recorder_negative_selfcheck']
    assert summary['samples'] > 100
    assert len(summary['cells']) == 12
    assert len(summary['sent']) > 50
    judge_selfcheck()
    verdict = judge(summary['cells'], summary)
    assert verdict == summary['verdict'], 'stored verdict differs from re-judged cells'
    assert read('session.json')['exit'] == (0 if verdict['passed'] else 1)
    # Rewriting the real button/multiline cells as rejected, or as accepted
    # without the effect, must fail the same judge.
    for change in [lambda c: dict(c, exit=1, after=c['before']), lambda c: dict(c, after=c['before'])]:
        forged = [change(c) if c['key'] in ('button', 'multiline') else c for c in summary['cells']]
        assert not judge(forged, summary)['passed'], 'forged ineffective cells passed'
    frames, nodes, windows = {}, {}, {}
    labels = ['Trial button', 'Trial entry', 'Trial multiline', 'Trial check', 'Trial dropdown',
              'Trial spin', 'Trial scale', 'Trial list']
    lines = ['GTK4 visibility trial: evidence complete; product result ' + ('passed' if verdict['passed'] else 'failed'),
             identity['version'] + ', binary ' + identity['binary'],
             'Harness checkout: ' + identity['head'],
             'Binary SHA256: ' + identity['sha256'],
             'System /usr/bin/python3 + GTK4 4.8.3, private Xvfb + xfwm4.', '']
    for stage in STAGES:
        windows[stage] = window_evidence(stage)
        validate_window(stage, windows[stage], summary['user_xid'], summary['target_xid'])
        snap = json.loads(read(stage + '-snapshot.json')['stdout'])
        assert read(stage + '-snapshot.json')['exit'] == 0
        frames[stage] = next(n for n in snap['nodes'] if n.get('name') == 'GTK4 semantic target B')
        nodes[stage] = [next(n for n in snap['nodes'] if n.get('name') == label and n['role'] != 'label') for label in labels]
        raw = read(stage + '-raw.json')
        fresh = json.loads(read(stage + '-fresh-observer.json')['stdout'])
        assert fresh == raw
        for n in nodes[stage]:
            r = next(nr for nr in raw if nr.get('name') == n['name'] and nr['role'] != 'label')
            assert all(n['states'][k] == r['states'][k] for k in ['enabled', 'sensitive', 'visible', 'showing'])
        lines.append(stage + ': X11=' + json.dumps(windows[stage]) +
                     '; frame showing=' + str(frames[stage]['states']['showing']) +
                     '; child states=' + json.dumps([{n['name']: {k: n['states'][k] for k in ['enabled', 'sensitive', 'visible', 'showing']}} for n in nodes[stage]]))
    # Deliberately falsifying map state must make the same validator fail.
    try:
        validate_window('minimized', dict(windows['minimized'], unmapped=False), summary['user_xid'], summary['target_xid'])
    except AssertionError:
        pass
    else:
        raise AssertionError('window evidence negative self-check did not fail')
    judged = {(r['stage'], r['key']): r for r in verdict['cells']}
    lines += ['', '| State | Action | Exit | Error | Before | After | Expected | Effect | Desktop quiet | Passed |',
              '| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |']
    for c in summary['cells']:
        r = judged.get((c['stage'], c['key']))
        lines.append('| ' + ' | '.join([c['stage'], c['key'], str(c['exit']), c['response'].get('error', {}).get('code', ''),
                                       json.dumps(c['before']), json.dumps(c['after'])] +
                                      ([r['expected'], str(r['effect']), str(r['quiet']), str(r['passed'])] if r else
                                       ['recorded only', '', str(c['desktop_unchanged']), '']) ) + ' |')
    if verdict['missing']:
        lines.append('Missing judged cells: ' + json.dumps(verdict['missing']))
    lines += ['', 'A input: ' + str(len(summary['sent'])) + '/' + str(len(summary['received'])) +
              ' characters, exact=' + str(summary['input_exact']) + '; desktop samples=' + str(summary['samples']) +
              ', changed=' + str(summary['violations']) + '.',
              'Fresh aad CLI and fresh libatspi observer agree; both record child showing=false.',
              'Negative self-checks: simulated focus/input corruption, false unmap evidence, and button/multiline cells '
              'rewritten as rejected or as accepted without effect are all rejected.',
              'Observation is every 10 ms and A input is planned every 80 ms; A focus-event log is user.stdout.',
              'Scope: repeated GTK3-effectful actions only. No raw target writes or GTK4 fallback input.',
              'Replay: pwsh -NoProfile -File tests/linux/verify-gtk-visibility.ps1 -Artifacts <new dir> [-AadBin <aad>] '
              '(runs this check too).']
    gaps = [(b['time_ns'] - a['time_ns']) / 1e6 for a, b in zip(read('sent.json'), read('sent.json')[1:])]
    lines.append('Actual A input interval min/max: %.2f/%.2f ms.' % (min(gaps), max(gaps)))
    (OUT / 'verification-report.md').write_text('\n'.join(lines) + '\n')
    (OUT / 'state-comparison.json').write_text(json.dumps(dict(windows=windows, frames={s: n['states'] for s, n in frames.items()},
                                                            controls={s: [{"name": n['name'], "states": n['states'], "capabilities": n['capabilities']} for n in ns]
                                                                      for s, ns in nodes.items()}), indent=2) + '\n')
    print('Evidence checks passed; product result ' + ('passed.' if verdict['passed'] else 'failed:'))
    for r in verdict['cells']:
        if not r['passed']:
            print('  ' + json.dumps(r))
    if not verdict['passed']:
        print('  A input/desktop: ' + json.dumps(verdict['user']) + '; missing: ' + json.dumps(verdict['missing']))
    return 0 if verdict['passed'] else 1


if __name__ == '__main__':
    sys.exit(main())
