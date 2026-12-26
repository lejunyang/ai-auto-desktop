"""aad on WebKitGTK pages while a person keeps typing in another window.

For every case a typing thread sends known characters (XTEST, one per 40 ms) to
the user fixture from before the aad call until after its receipt, and a
recorder on its own X connection polls the active window, input focus, pointer
and stacking order every 5 ms. A case passes only if the fixture received
exactly the characters sent, the recorder saw no change, and the page reported
the expected events (or none). Three recorder controls must fail: a no-op
passes, deliberate focus theft and a dropped character are detected.

Cases per host (a plain WebKitGTK window and MiniBrowser, WebKit sandbox on):
invoke and focus on a button, link, checkbox, select and an iframe button
through `aad do`; control_wait for a button that appears ~1 s into the call,
then control_act on its target; and a target kept across a reload started by
page script (no control write in between), which must be refused by native
revalidation with no page event, while a fresh target still works.

Run through run.sh, which supplies the private X display, session bus,
AT-SPI bus and XDG_RUNTIME_DIR. argv: aad-binary out-dir display hosts
"""
import ctypes
import hashlib
import json
import os
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlparse

AAD, OUT, DISPLAY, HOSTS = sys.argv[1], Path(sys.argv[2]), sys.argv[3], sys.argv[4].split(",")
HERE = Path(__file__).resolve().parent
MINIBROWSER = "/usr/lib/x86_64-linux-gnu/webkit2gtk-4.1/MiniBrowser"
POLL = 0.005
KEY_INTERVAL = 0.04
events, cases, children, commands = [], [], [], {}
command_count = 0
FRAME = b"""<button id="frame-button">Trial Frame Button</button><script>
for (const t of ['click', 'focus']) document.addEventListener(t, e => parent.post(
  {kind: 'event', type: e.type, target: e.target.id, isTrusted: e.isTrusted, frame: true}), true);
</script>"""


def save(name, data):
    (OUT / name).write_text(json.dumps(data, ensure_ascii=False, indent=2))


def run(args, label, timeout=60):
    global command_count
    command_count += 1
    stem = f"{command_count:03d}-{label}"
    start = time.monotonic()
    try:
        done = subprocess.run(args, capture_output=True, timeout=timeout)
        code, out, err = done.returncode, done.stdout.decode(errors="replace"), done.stderr.decode(errors="replace")
    except subprocess.TimeoutExpired as error:
        code, out, err = 124, (error.stdout or b"").decode(errors="replace"), "harness timeout"
    (OUT / f"{stem}.stdout").write_text(out)
    (OUT / f"{stem}.stderr").write_text(err)
    record = dict(command=args, exit_code=code, start=start, end=time.monotonic(), stdout=f"{stem}.stdout")
    with (OUT / "commands.jsonl").open("a") as log:
        log.write(json.dumps(record) + "\n")
    try:
        value = json.loads(out)
    except ValueError:
        value = None
    return code, value, record, out


def spawn(args, label, env=None):
    log = (OUT / f"{label}.log").open("w")
    process = subprocess.Popen(args, env=env, stdout=log, stderr=log)
    children.append((process, log))
    return process


def wait_for(check, timeout=12):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        value = check()
        if value:
            return value
        time.sleep(0.05)
    raise RuntimeError("wait condition timed out")


def ready_count(instance):
    return len([e for e in events if e.get("instance") == instance and e["kind"] == "ready"])


class Page(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        url = urlparse(self.path)
        query = {k: v[0] for k, v in parse_qs(url.query).items()}
        if url.path == "/cmd":
            body = commands.pop(query.get("instance", ""), "").encode()
        elif url.path == "/arm":
            instance, command = query["instance"], query["cmd"]
            threading.Timer(float(query.get("delay", 0)), commands.__setitem__, (instance, command)).start()
            body = b"armed"
        elif url.path == "/wait-ready":
            wait_for(lambda: ready_count(query["instance"]) >= int(query["count"]), 20)
            time.sleep(0.3)
            body = b"ready"
        elif url.path == "/frame":
            body = FRAME
        else:
            body = (HERE / "page.html").read_bytes()
        self.send_response(200)
        self.send_header("Content-Type", "text/html")
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        data["received"] = time.monotonic()
        events.append(data)
        with (OUT / "page-events.jsonl").open("a") as log:
            log.write(json.dumps(data) + "\n")
        self.send_response(200)
        self.end_headers()


class X:
    """One Xlib connection: desktop state for the recorder, XTEST keys for the user."""

    def __init__(self):
        lib = self.lib = ctypes.CDLL("libX11.so.6")
        self.xtest = ctypes.CDLL("libXtst.so.6")
        P, U, I = ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int
        lib.XOpenDisplay.restype, lib.XOpenDisplay.argtypes = P, [ctypes.c_char_p]
        lib.XDefaultRootWindow.argtypes, lib.XDefaultRootWindow.restype = [P], U
        lib.XInternAtom.argtypes, lib.XInternAtom.restype = [P, ctypes.c_char_p, I], U
        lib.XGetWindowProperty.argtypes = [P, U, U, ctypes.c_long, ctypes.c_long, I, U, ctypes.POINTER(U),
                                           ctypes.POINTER(I), ctypes.POINTER(U), ctypes.POINTER(U),
                                           ctypes.POINTER(ctypes.POINTER(ctypes.c_ubyte))]
        lib.XGetInputFocus.argtypes = [P, ctypes.POINTER(U), ctypes.POINTER(I)]
        lib.XQueryPointer.argtypes = [P, U, ctypes.POINTER(U), ctypes.POINTER(U)] + [ctypes.POINTER(I)] * 4 + [
            ctypes.POINTER(ctypes.c_uint)]
        lib.XFree.argtypes = lib.XFlush.argtypes = [P]
        lib.XStringToKeysym.argtypes, lib.XStringToKeysym.restype = [ctypes.c_char_p], U
        lib.XKeysymToKeycode.argtypes, lib.XKeysymToKeycode.restype = [P, U], ctypes.c_uint
        self.xtest.XTestFakeKeyEvent.argtypes = [P, ctypes.c_uint, I, U]
        self.display = lib.XOpenDisplay(DISPLAY.encode())
        if not self.display:
            raise RuntimeError("XOpenDisplay failed")
        self.root = lib.XDefaultRootWindow(self.display)

    def root_property(self, name):
        atom = self.lib.XInternAtom(self.display, name.encode(), 0)
        kind, fmt, count, after = ctypes.c_ulong(), ctypes.c_int(), ctypes.c_ulong(), ctypes.c_ulong()
        data = ctypes.POINTER(ctypes.c_ubyte)()
        rc = self.lib.XGetWindowProperty(self.display, self.root, atom, 0, 1024, 0, 0, ctypes.byref(kind),
                                         ctypes.byref(fmt), ctypes.byref(count), ctypes.byref(after),
                                         ctypes.byref(data))
        value = list(ctypes.cast(data, ctypes.POINTER(ctypes.c_ulong))[:count.value]) \
            if rc == 0 and fmt.value == 32 and data else []
        if data:
            self.lib.XFree(data)
        return value

    def state(self):
        focus, revert = ctypes.c_ulong(), ctypes.c_int()
        self.lib.XGetInputFocus(self.display, ctypes.byref(focus), ctypes.byref(revert))
        ints = [ctypes.c_int() for _ in range(4)]
        windows = [ctypes.c_ulong() for _ in range(2)]
        mask = ctypes.c_uint()
        self.lib.XQueryPointer(self.display, self.root, *map(ctypes.byref, windows), *map(ctypes.byref, ints),
                               ctypes.byref(mask))
        return dict(active=self.root_property("_NET_ACTIVE_WINDOW"), focus=focus.value,
                    pointer=[ints[0].value, ints[1].value], stack=self.root_property("_NET_CLIENT_LIST_STACKING"))

    def key(self, char):
        code = self.lib.XKeysymToKeycode(self.display, self.lib.XStringToKeysym(char.encode()))
        self.xtest.XTestFakeKeyEvent(self.display, code, 1, 0)
        self.xtest.XTestFakeKeyEvent(self.display, code, 0, 0)
        self.lib.XFlush(self.display)


def xdotool_windows(*args):
    done = subprocess.run(["xdotool", "search", *args], capture_output=True)
    return [int(w) for w in done.stdout.split()] if done.returncode == 0 else []


def fixture_text():
    try:
        return json.loads((OUT / "fixture-text.json").read_text())["text"]
    except (OSError, ValueError):
        return ""


def one_case(instance, action, name, fixture, command, mcp=False):
    label = f"{instance}-{action}-{name.replace(' ', '-')}"
    (OUT / "fixture-reset-ready").unlink(missing_ok=True)
    (OUT / "reset-fixture").touch()
    wait_for(lambda: (OUT / "fixture-reset-ready").exists())
    run(["xdotool", "windowactivate", "--sync", str(fixture)], f"{label}-fixture-focus", timeout=6)
    run(["xdotool", "mousemove", "1390", "860"], f"{label}-pointer")
    time.sleep(0.12)
    baseline = X().state()
    stop, sent, samples, polls = threading.Event(), [], [], []

    def recorder():
        x, last, written = X(), None, 0
        while not stop.is_set():
            now = time.monotonic()
            state = x.state()
            polls.append(now)
            if state != last or now - written > 0.1:
                samples.append(dict(monotonic=now, **state))
                last, written = state, now
            stop.wait(POLL)

    def user():
        x, i = X(), 0
        while not stop.is_set():
            char = "abcdefghijklmnopqrstuvwxyz"[i % 26]
            x.key(char)
            sent.append(dict(char=char, time=time.monotonic()))
            i += 1
            stop.wait(KEY_INTERVAL)

    threads = [threading.Thread(target=recorder), threading.Thread(target=user)]
    for thread in threads:
        thread.start()
    time.sleep(0.16)
    t0 = time.monotonic()
    code, value, record, out = run(command, label)
    t1 = time.monotonic()
    time.sleep(0.25)
    stop.set()
    for thread in threads:
        thread.join()
    expected = "".join(s["char"] for s in sent)
    drain = time.monotonic() + 1
    while fixture_text() != expected and time.monotonic() < drain:
        time.sleep(0.03)
    received = fixture_text()
    gaps = [b - a for a, b in zip(polls, polls[1:])]
    page = [e for e in events if e.get("instance") == instance and t0 - 0.01 <= e["received"] <= t1 + 0.25]
    case = dict(
        label=label, instance=instance, action=action, name=name, exit_code=code, response=value,
        mcp_steps=[json.loads(line) for line in out.splitlines() if line.startswith("{")] if mcp else None,
        call_start=t0, receipt=t1, typing_start=sent[0]["time"], typing_end=sent[-1]["time"],
        typing_covers_call=sent[0]["time"] < t0 and sent[-1]["time"] > t1,
        keys_during_call=len([s for s in sent if t0 <= s["time"] <= t1]),
        expected=expected, received=received, characters_equal=received == expected,
        polls=len(polls), median_poll_interval=sorted(gaps)[len(gaps) // 2], max_poll_interval=max(gaps),
        baseline=baseline, final=X().state(),
        state_changes=[s for s in samples if any(s[k] != baseline[k] for k in baseline)], samples=samples,
        sent=sent, page_events=[e for e in page if e["kind"] != "state"],
        page_states=[e for e in page if e["kind"] == "state"])
    save(f"{label}.json", case)
    cases.append(case)
    print(f"CASE {label} exit={code} chars={len(received)}/{len(expected)} equal={case['characters_equal']} "
          f"covers={case['typing_covers_call']} keys_during={case['keys_during_call']} polls={len(polls)} "
          f"median_poll={case['median_poll_interval'] * 1000:.1f}ms changes={len(case['state_changes'])} "
          f"events={[(e['kind'], e.get('type'), e.get('target')) for e in case['page_events']]}", flush=True)
    return case


def mcp(script):
    return [sys.executable, str(HERE / "mcp_client.py"), AAD, json.dumps(script)]


def exercise(instance, resource, fixture, host_window, base):
    code, snapshot, _, _ = run([AAD, "snapshot", resource, "--max-nodes", "2000", "--compact"], f"{instance}-snapshot")
    save(f"{instance}-snapshot-summary.json", dict(exit_code=code, node_count=len(snapshot["nodes"]),
                                                   truncated=snapshot["truncated"],
                                                   reasons=snapshot["truncation_reasons"]))
    one_case(instance, "recorder-control", "No Op", fixture, ["sleep", "0.5"])
    one_case(instance, "recorder-control", "Focus Theft", fixture,
             ["xdotool", "windowactivate", "--sync", str(host_window)])
    one_case(instance, "recorder-control", "Dropped Character", fixture, ["xdotool", "key", "BackSpace"])
    for name in ("Trial Button", "Trial Link", "Trial Checkbox", "Trial Select", "Trial Frame Button"):
        for action in ("invoke", "focus"):
            one_case(instance, action, name, fixture,
                     [AAD, "do", action, resource, "--name", name, "--max-nodes", "2000", "--compact"])
    one_case(instance, "wait-invoke", "Late Button", fixture, mcp([
        ["control_targets", {}],
        ["http", f"{base}/arm?instance={instance}&cmd=late&delay=1"],
        ["control_wait", {"resource_id": resource, "locator": {"name": "Late Button"}, "condition": "appears",
                          "max_nodes": 2000, "timeout_ms": 8000}, "w"],
        ["control_act", {"target": "$w.data.target", "action": {"type": "invoke"}}]]), mcp=True)
    # Keep a target, reload from page script with no control write in between,
    # confirm the new document shows the same control (separate aad process),
    # act on the old target, then on a fresh one.
    one_case(instance, "stale-after-page-reload", "Trial Button", fixture, mcp([
        ["control_targets", {}],
        ["control_observe", {"resource_id": resource, "max_nodes": 2000}, "o"],
        ["control_find", {"observation_id": "$o.data.observation_id", "locator": {"name": "Trial Button"}}, "f"],
        ["http", f"{base}/arm?instance={instance}&cmd=reload&delay=0"],
        ["http", f"{base}/wait-ready?instance={instance}&count={ready_count(instance) + 1}"],
        ["exec", [AAD, "find", resource, "--name", "Trial Button", "--max-nodes", "2000", "--compact"]],
        ["control_act", {"target": "$f.data.target", "action": {"type": "invoke"}}],
        ["sleep", 600],
        ["control_observe", {"resource_id": resource, "max_nodes": 2000}, "o2"],
        ["control_find", {"observation_id": "$o2.data.observation_id", "locator": {"name": "Trial Button"}}, "f2"],
        ["control_act", {"target": "$f2.data.target", "action": {"type": "invoke"}}]]), mcp=True)


def step(case, kind, index=0):
    return [s for s in case["mcp_steps"] if s["step"] == kind][index]


def verdicts():
    """Every expectation, so a failure names the case and what was wrong."""
    failures = []

    def check(case, ok, what):
        if not ok:
            failures.append(f"{case['label']}: {what}")

    for case in cases:
        try:
            judge(case, check)
        except (KeyError, IndexError, TypeError) as error:
            failures.append(f"{case['label']}: unexpected response ({error!r})")
    return failures


def judge(case, check):
    """Check one case against what its action must and must not do."""
    kinds = [(e["kind"], e.get("type"), e.get("target")) for e in case["page_events"]]
    trusted = all(e.get("isTrusted") is not False for e in case["page_events"] if e["kind"] == "event")
    check(case, case["typing_covers_call"], "typing did not span the call")
    check(case, case["median_poll_interval"] < 0.02, "recorder polled slower than 20 ms")
    if case["action"] == "recorder-control":
        undisturbed = case["characters_equal"] and not case["state_changes"]
        check(case, undisturbed == (case["name"] == "No Op"), "recorder control gave the wrong verdict")
        return
    check(case, case["characters_equal"], f"user text {case['received']!r} != {case['expected']!r}")
    check(case, not case["state_changes"], "desktop state changed during the call")
    check(case, trusted, "an untrusted page event")
    target = {"Trial Button": "button", "Trial Link": "link", "Trial Checkbox": "checkbox",
              "Trial Select": "select", "Trial Frame Button": "frame-button", "Late Button": "late"}[case["name"]]
    if case["action"] == "invoke" and case["name"] == "Trial Select":
        check(case, case["response"]["error"]["code"] == "CONTROL.ACTION_UNSUPPORTED"
              and case["response"]["error"]["effect"] == "not_applied", "select invoke was not refused")
        check(case, not [k for k in kinds if k[0] == "event"], "refused select invoke reached the page")
    elif case["action"] in ("invoke", "focus"):
        check(case, case["exit_code"] == 0, "aad call failed")
        check(case, ("event", "click" if case["action"] == "invoke" else "focus", target) in kinds,
              f"page did not report the {case['action']}")
        if case["action"] == "focus":
            check(case, not [k for k in kinds if k[1] == "click"], "focus clicked")
    elif case["action"] == "wait-invoke":
        shown = [e["received"] for e in case["page_events"] if e["kind"] == "late-shown"]
        wait, act = step(case, "control_wait"), step(case, "control_act")
        check(case, shown and wait["end"] >= shown[0] and not wait["result"].get("isError"),
              "control_wait did not return the target after the button appeared")
        check(case, act["result"].get("effect") == "applied" and ("event", "click", "late") in kinds,
              "invoke on the waited target had no page effect")
    elif case["action"] == "stale-after-page-reload":
        old, new = step(case, "control_find")["result"]["data"]["node"], step(case, "exec")["result"]["result"]
        stale, fresh = step(case, "control_act", 0), step(case, "control_act", 1)
        error = stale["result"].get("error") or {}
        between = [e for e in case["page_events"] if e["kind"] == "event"
                   and stale["start"] <= e["received"] < fresh["start"]]
        check(case, ("ready",) in [k[:1] for k in kinds] and new.get("found") and new["match_count"] == 1,
              "the reloaded document did not show the same control")
        check(case, old["provenance"]["object_path"] != new["node"]["provenance"]["object_path"],
              "reload kept the native object")
        check(case, error.get("code") == "DRIVER.STALE_SNAPSHOT" and error.get("effect") == "not_applied",
              f"old target was not refused by native revalidation: {error}")
        check(case, not between, f"page events after acting on the old target: {between}")
        check(case, fresh["result"].get("effect") == "applied" and ("event", "click", "button") in kinds,
              "fresh target had no page effect")


def main():
    assert os.environ["XDG_RUNTIME_DIR"] != f"/run/user/{os.getuid()}", "use a private XDG_RUNTIME_DIR"
    OUT.mkdir(parents=True, exist_ok=True)
    for name in ("AT_SPI_BUS_ADDRESS", "WAYLAND_DISPLAY", "WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS"):
        os.environ.pop(name, None)
    for name in ("XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME"):
        os.environ[name] = str(OUT / name.lower())
    os.environ.update(DISPLAY=DISPLAY, NO_AT_BRIDGE="0", GTK_MODULES="gail:atk-bridge", GTK_USE_PORTAL="0")
    number = DISPLAY.lstrip(":")
    if Path(f"/tmp/.X{number}-lock").exists():
        raise RuntimeError(f"X display {DISPLAY} is in use")
    spawn(["Xvfb", DISPLAY, "-screen", "0", "1440x900x24", "-nolisten", "tcp"], "xvfb")
    wait_for(lambda: Path(f"/tmp/.X11-unix/X{number}").exists())
    spawn(["openbox"], "openbox")
    time.sleep(0.5)
    run(["gdbus", "call", "--session", "--dest", "org.a11y.Bus", "--object-path", "/org/a11y/bus", "--method",
         "org.freedesktop.DBus.Properties.Set", "org.a11y.Status", "ScreenReaderEnabled", "<true>"], "a11y-on")
    _, _, _, address = run(["gdbus", "call", "--session", "--dest", "org.a11y.Bus", "--object-path",
                            "/org/a11y/bus", "--method", "org.a11y.Bus.GetAddress"], "a11y-address")
    server = ThreadingHTTPServer(("127.0.0.1", 0), Page)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{server.server_port}"
    spawn([sys.executable, str(HERE / "user_fixture.py"), str(OUT)], "user-fixture")
    fixture = wait_for(lambda: xdotool_windows("--name", "^AAD User Fixture$"))[-1]
    subprocess.run(["gcc", "-O2", "-o", str(OUT / "webkit-host"), str(HERE / "host.c"),
                    *subprocess.check_output(["pkg-config", "--cflags", "--libs", "webkit2gtk-4.1"],
                                             text=True).split()], check=True)
    save("environment.json", dict(aad=AAD, aad_sha256=hashlib.sha256(Path(AAD).read_bytes()).hexdigest(),
                                  aad_version=run([AAD, "--version"], "aad-version")[3].strip(),
                                  display=DISPLAY, xdg_runtime_dir=os.environ["XDG_RUNTIME_DIR"],
                                  accessibility_bus=address.strip(), webkit_sandbox="enabled",
                                  input_helper=os.environ.get("AAD_LINUX_XTEST_HELPER")))
    for instance in HOSTS:
        url = f"{base}/?instance={instance}"
        host = spawn([str(OUT / "webkit-host"), url] if instance == "host" else [MINIBROWSER, "--private", url],
                     instance)
        wait_for(lambda: ready_count(instance), 60)
        time.sleep(0.8)
        _, apps, _, _ = run([AAD, "apps", "--compact"], f"{instance}-apps")
        resource, = [a["resource_id"] for a in apps["apps"] if a["metadata"].get("process_id") == host.pid]
        window = wait_for(lambda: xdotool_windows("--pid", str(host.pid), "--onlyvisible"))[-1]
        exercise(instance, resource, fixture, window, base)
        host.terminate()
        host.wait(timeout=6)
    failures = verdicts()
    save("summary.json", dict(cases=len(cases), failures=failures, rows=[
        dict(label=c["label"], exit_code=c["exit_code"], characters=f"{len(c['received'])}/{len(c['expected'])}",
             characters_equal=c["characters_equal"], typing_covers_call=c["typing_covers_call"],
             keys_during_call=c["keys_during_call"], polls=c["polls"],
             median_poll_ms=round(c["median_poll_interval"] * 1000, 2),
             max_poll_ms=round(c["max_poll_interval"] * 1000, 2), state_changes=len(c["state_changes"]),
             page_events=[(e["kind"], e.get("type"), e.get("target"), e.get("isTrusted"))
                          for e in c["page_events"]]) for c in cases]))
    print("\n".join(failures) or f"all {len(cases)} cases as expected")
    return 1 if failures else 0


if __name__ == "__main__":
    status = 1
    try:
        status = main()
    finally:
        for process, log in reversed(children):
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
            log.close()
    sys.exit(status)
