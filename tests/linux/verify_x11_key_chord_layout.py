"""Real-entry acceptance for X11 key chords under a second layout group.

Runs the public aad CLI and a control session against a Chromium textarea on a
private Xvfb with openbox, a private D-Bus and a temporary profile. Effects are
read back independently over CDP (textarea value, selection and the page's own
keydown log); keyboard group, locks, full xkbcomp keymap and held keys are read
with Xlib before and after every action. Nothing touches the user's display.

Run inside a private session bus:
    dbus-run-session -- python3 tests/linux/verify_x11_key_chord_layout.py \
        --aad target/debug/aad --helper plugins/linux_atspi/.build/x11_xtest_helper --out DIR
"""
import argparse
import ast
import ctypes as C
import fcntl
import json
import os
from pathlib import Path
import signal
import subprocess as S
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests/linux"))
from verify_x11_element_focus import X11  # noqa: E402

GUI_LOCK = Path("/tmp/aad-study-gui.lock")  # GUI trials on this machine run one at a time
GUI_LOCK_WAIT_S = 600
XKB_USE_CORE_KBD = 0x100
LOCK_MASK = 1 << 1
BASE = "base text"
PAGE = """<!doctype html><title>Key chord layout</title>
<textarea aria-label="LayoutField" style="width:700px;height:300px"></textarea>
<script>
window.__keys = [];
document.querySelector('textarea').addEventListener('keydown', e => window.__keys.push({
  key: e.key, code: e.code, ctrl: e.ctrlKey, shift: e.shiftKey, alt: e.altKey, meta: e.metaKey,
  caps: e.getModifierState('CapsLock'), num: e.getModifierState('NumLock')}));
</script>"""
CDP = """const [port, expression] = process.argv.slice(1);
const pages = await (await fetch(`http://127.0.0.1:${port}/json`)).json();
const page = pages.find(p => p.type === 'page');
const ws = new WebSocket(page.webSocketDebuggerUrl);
await new Promise(r => ws.onopen = r);
ws.send(JSON.stringify({id: 1, method: 'Runtime.evaluate', params: {expression, returnByValue: true}}));
const reply = await new Promise(r => ws.onmessage = e => { const v = JSON.parse(e.data); if (v.id === 1) r(v); });
console.log(JSON.stringify(reply.result.result.value)); ws.close();"""


# Stands in for the helper so a keymap change lands at an exact point of a real
# action: on the helper's first stdout line containing `on`, after `delay_ms`,
# one key's symbol is rewritten, then the line goes on to aad. Armed by a
# trigger file for one key-chord run; the helper itself is unchanged.
WRAPPER = """#!{python} -I
import ctypes as C, json, os, subprocess, sys, time
REAL, TRIGGER, LOG = {real!r}, {trigger!r}, {log!r}

def remap(spec):
    x = C.CDLL("libX11.so.6")
    x.XOpenDisplay.restype, x.XOpenDisplay.argtypes = C.c_void_p, [C.c_char_p]
    x.XGetKeyboardMapping.restype = C.POINTER(C.c_ulong)
    x.XGetKeyboardMapping.argtypes = [C.c_void_p, C.c_ubyte, C.c_int, C.POINTER(C.c_int)]
    x.XChangeKeyboardMapping.argtypes = [C.c_void_p, C.c_int, C.c_int, C.POINTER(C.c_ulong), C.c_int]
    for name in ("XSync",):
        getattr(x, name).argtypes = [C.c_void_p, C.c_int]
    x.XFree.argtypes = x.XCloseDisplay.argtypes = [C.c_void_p]
    display = x.XOpenDisplay(None)
    width = C.c_int()
    row = x.XGetKeyboardMapping(display, spec["keycode"], 1, C.byref(width))
    before = [row[i] for i in range(width.value)]
    after = [spec["to"] if value == spec["from"] else value for value in before]
    x.XChangeKeyboardMapping(display, spec["keycode"], width.value, (C.c_ulong * len(after))(*after), 1)
    x.XSync(display, 0)
    x.XFree(row)
    x.XCloseDisplay(display)
    return before, after

spec = None
if "key-chord" in sys.argv and os.path.exists(TRIGGER):
    spec = json.load(open(TRIGGER))
    os.unlink(TRIGGER)
child = subprocess.Popen([REAL, *sys.argv[1:]], stdout=subprocess.PIPE)
for line in child.stdout:
    if spec and spec["on"].encode() in line:
        time.sleep(spec.get("delay_ms", 0) / 1000)
        before, after = remap(spec)
        with open(LOG, "a") as log:
            log.write(json.dumps(dict(spec, at=line.decode().strip(), before=before, after=after)) + "\\n")
        spec = None
    sys.stdout.buffer.write(line)
    sys.stdout.buffer.flush()
sys.exit(child.wait())
"""


class State(C.Structure):
    _fields_ = [("group", C.c_ubyte), ("locked_group", C.c_ubyte),
                ("base_group", C.c_ushort), ("latched_group", C.c_ushort),
                ("mods", C.c_ubyte), ("base_mods", C.c_ubyte),
                ("latched_mods", C.c_ubyte), ("locked_mods", C.c_ubyte),
                ("compat_state", C.c_ubyte), ("grab_mods", C.c_ubyte),
                ("compat_grab_mods", C.c_ubyte), ("lookup_mods", C.c_ubyte),
                ("compat_lookup_mods", C.c_ubyte), ("ptr_buttons", C.c_ushort)]


class Keyboard(X11):
    def __init__(self):
        super().__init__()
        api = self.api
        api.XkbGetState.argtypes = [C.c_void_p, C.c_uint, C.POINTER(State)]
        api.XkbLockGroup.argtypes = [C.c_void_p, C.c_uint, C.c_uint]
        api.XkbLockModifiers.argtypes = [C.c_void_p, C.c_uint, C.c_uint, C.c_uint]
        api.XkbKeysymToModifiers.argtypes = [C.c_void_p, C.c_ulong]
        api.XkbKeysymToModifiers.restype = C.c_uint
        self.num_lock = api.XkbKeysymToModifiers(self.display, 0xff7f)

    def state(self):
        value = State()
        assert self.api.XkbGetState(self.display, XKB_USE_CORE_KBD, C.byref(value)) == 0
        return {"group": value.group, "locked_mods": value.locked_mods,
                "base_mods": value.base_mods, "latched_mods": value.latched_mods}

    def set(self, group, caps, num):
        self.num_lock = self.api.XkbKeysymToModifiers(self.display, 0xff7f)
        self.api.XkbLockGroup(self.display, XKB_USE_CORE_KBD, group)
        self.api.XkbLockModifiers(self.display, XKB_USE_CORE_KBD, LOCK_MASK | self.num_lock,
                                  (LOCK_MASK if caps else 0) | (self.num_lock if num else 0))
        self.api.XSync(self.display, 0)
        state = self.state()
        assert state["group"] == group, state
        assert bool(state["locked_mods"] & LOCK_MASK) == caps, state
        assert bool(state["locked_mods"] & self.num_lock) == num, state
        return state


class Control:
    """A private `aad control serve` session, NDJSON on stdin/stdout."""

    def __init__(self, aad, log):
        self.process = S.Popen([str(aad), "control", "serve", "--allow-input", "--compact"],
                               stdin=S.PIPE, stdout=S.PIPE, stderr=log, text=True)
        self.serial = 0
        self.session = self.call({"method": "capabilities"})["session_id"]

    def call(self, operation, timeout_ms=None):
        self.serial += 1
        request = {"request_id": f"r{self.serial}", "operation": operation}
        if getattr(self, "session", None):
            request["session_id"] = self.session
        if timeout_ms:
            request["timeout_ms"] = timeout_ms
        self.process.stdin.write(json.dumps(request) + "\n")
        self.process.stdin.flush()
        while True:
            line = self.process.stdout.readline()
            if not line:
                raise RuntimeError("control session closed")
            reply = json.loads(line)
            if reply.get("request_id") == request["request_id"]:
                return reply

    def close(self):
        try:
            self.process.stdin.close()
            self.process.wait(timeout=5)
        except Exception:
            self.process.kill()


def gui_lock():
    """Hold the machine-wide GUI trial lock, or fail; never run unlocked."""
    handle = GUI_LOCK.open("a")
    end = time.monotonic() + GUI_LOCK_WAIT_S
    while True:
        try:
            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return handle
        except BlockingIOError:
            if time.monotonic() > end:
                raise SystemExit(f"could not take {GUI_LOCK} within {GUI_LOCK_WAIT_S} s")
            time.sleep(1)


def descendants(root):
    children = {}
    for entry in Path("/proc").iterdir():
        if entry.name.isdigit():
            try:
                parent = int((entry / "stat").read_text().rsplit(")", 1)[1].split()[1])
                children.setdefault(parent, []).append(int(entry.name))
            except (OSError, IndexError, ValueError):
                pass
    found, pending = [], [root]
    while pending:
        pid = pending.pop()
        found.append(pid)
        pending.extend(children.get(pid, []))
    return found


def environment_of(pid):
    try:
        raw = (Path("/proc") / str(pid) / "environ").read_bytes()
    except OSError:
        return None
    return dict(item.split(b"=", 1) for item in raw.split(b"\0") if b"=" in item)


def x11_displays(pids):
    """X displays the processes are connected to, from their X11 socket peers.

    Chromium overwrites /proc/<pid>/environ with its process title, so its
    environment cannot show where it draws; its open X connections can.
    """
    lines = S.run(["ss", "-xan"], stdout=S.PIPE, text=True, check=True).stdout.splitlines()[1:]
    local, peer = {}, {}
    for line in lines:
        fields = line.split()
        if len(fields) >= 8 and fields[5].isdigit() and fields[7].isdigit():
            local[int(fields[5])] = fields[4]
            peer[int(fields[5])] = int(fields[7])
    result = {}
    for pid in pids:
        try:
            links = [os.readlink(entry) for entry in (Path("/proc") / str(pid) / "fd").iterdir()]
        except OSError:
            continue
        for link in links:
            if link.startswith("socket:["):
                path = local.get(peer.get(int(link[8:-1]), -1), "")
                if "/.X11-unix/X" in path:
                    result.setdefault(pid, set()).add(":" + path.rsplit("X", 1)[1])
    return {pid: sorted(values) for pid, values in result.items()}


def main(args):
    # A SIGTERM must still run the cleanup below.
    signal.signal(signal.SIGTERM, lambda *_: (_ for _ in ()).throw(SystemExit(143)))
    lock = gui_lock()
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=True)
    aad, helper = args.aad.resolve(), args.helper.resolve()
    children, rows, serial = [], [], 0
    runtime = tempfile.TemporaryDirectory(prefix="aad-chord-", ignore_cleanup_errors=True)
    log = (out / "commands.ndjson").open("w")

    def run(argv, check=False, timeout=60):
        nonlocal serial
        serial += 1
        p = S.run([str(v) for v in argv], stdout=S.PIPE, stderr=S.PIPE, timeout=timeout)
        base = out / f"cmd-{serial:04}"
        base.with_suffix(".stdout").write_bytes(p.stdout)
        base.with_suffix(".stderr").write_bytes(p.stderr)
        log.write(json.dumps({"serial": serial, "argv": [str(v) for v in argv], "exit": p.returncode}) + "\n")
        log.flush()
        if check:
            assert p.returncode == 0, (argv, p.returncode, p.stdout, p.stderr)
        return p

    def until(fn, label, seconds=20):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            value = fn()
            if value:
                return value
            time.sleep(.05)
        raise RuntimeError("timed out: " + label)

    try:
        # Keyring and agent sockets let Chromium reach a wallet prompt on another display.
        for key in ["AT_SPI_BUS_ADDRESS", "WAYLAND_DISPLAY", "NO_AT_BRIDGE", "AAD_CDP_PORT",
                    "XMODIFIERS", "GTK_IM_MODULE", "QT_IM_MODULE", "SESSION_MANAGER",
                    "GPG_AGENT_INFO", "SSH_AUTH_SOCK", "GNOME_KEYRING_CONTROL"]:
            os.environ.pop(key, None)
        trigger, remaps = Path(runtime.name) / "remap.json", out / "remaps.ndjson"
        wrapped = Path(runtime.name) / "x11_xtest_helper"
        wrapped.write_text(WRAPPER.format(python=sys.executable, real=str(helper), trigger=str(trigger),
                                          log=str(remaps)))
        wrapped.chmod(0o700)
        os.environ.update(XDG_SESSION_TYPE="x11", GDK_BACKEND="x11", XDG_RUNTIME_DIR=runtime.name,
                          AAD_LINUX_XTEST_HELPER=str(wrapped))
        display_file = out / "display-number"
        with display_file.open("w") as f:
            children.append(S.Popen(["Xvfb", "-displayfd", str(f.fileno()), "-screen", "0", "1280x960x24",
                                     "-nolisten", "tcp", "-noreset"], pass_fds=[f.fileno()],
                                    stderr=(out / "xvfb.stderr").open("w")))
            until(lambda: display_file.read_text().strip(), "private display")
        os.environ["DISPLAY"] = ":" + display_file.read_text().strip()
        children.append(S.Popen(["openbox"], stdout=S.DEVNULL, stderr=(out / "openbox.stderr").open("w")))
        run(["dbus-update-activation-environment", "DISPLAY", "XDG_RUNTIME_DIR"], check=True)
        for prop in ["IsEnabled", "ScreenReaderEnabled"]:
            run(["gdbus", "call", "--session", "--dest", "org.a11y.Bus", "--object-path", "/org/a11y/bus",
                 "--method", "org.freedesktop.DBus.Properties.Set", "org.a11y.Status", prop, "<true>"], check=True)
        address = run(["gdbus", "call", "--session", "--dest", "org.a11y.Bus", "--object-path", "/org/a11y/bus",
                       "--method", "org.a11y.Bus.GetAddress"], check=True).stdout.decode()
        os.environ["AT_SPI_BUS_ADDRESS"] = ast.literal_eval(address.strip())[0]
        keyboard = Keyboard()
        run(["setxkbmap", "-layout", "us,de", "-option", ""], check=True)
        html = out / "textarea.html"
        html.write_text(PAGE)
        profile = out / "profile"
        chromium = S.Popen(["chromium", "--no-sandbox", "--no-first-run", "--disable-sync",
                            "--disable-background-networking", "--disable-component-update",
                            # No keyring prompt: its keyboard grab would swallow the chords.
                            "--password-store=basic", "--force-renderer-accessibility", "--remote-debugging-port=0",
                            "--remote-debugging-address=127.0.0.1", "--user-data-dir=" + str(profile),
                            "--window-position=0,0", "--window-size=1000,700", html.as_uri()],
                           stdout=S.DEVNULL, stderr=(out / "chromium.stderr").open("w"))
        children.append(chromium)
        port = int(until(lambda: (profile / "DevToolsActivePort").exists() and
                         (profile / "DevToolsActivePort").read_text().splitlines()[0], "CDP port"))

        def page(expression):
            p = run(["node", "--input-type=module", "-e", CDP, str(port), expression], check=True)
            return json.loads(p.stdout)

        until(lambda: page("document.readyState === 'complete' && !!document.querySelector('textarea')"), "page")

        def apps():
            listing = json.loads(run([aad, "apps", "--compact"]).stdout or b"{}")
            found = [r for r in listing.get("apps", []) if r.get("name") == "Chromium"]
            return found[0]["resource_id"] if len(found) == 1 else None

        resource = until(apps, "Chromium resource", 40)
        # Every Chromium process must draw on the private display only.
        displays = x11_displays(descendants(chromium.pid))
        (out / "chromium-displays.json").write_text(json.dumps(displays, indent=2) + "\n")
        assert displays and all(value == [os.environ["DISPLAY"]] for value in displays.values()), displays
        locator = ["--name", "LayoutField"]
        version = run([aad, "--version"], check=True).stdout.decode().strip()
        identity = {"aad": str(aad), "helper": str(helper), "version": version,
                    "display": os.environ["DISPLAY"], "chromium": run(["chromium", "--version"]).stdout.decode().strip()}
        (out / "identity.json").write_text(json.dumps(identity, indent=2) + "\n")
        print(json.dumps({"identity": identity}), flush=True)

        def keymap():
            return run(["xkbcomp", "-xkb", os.environ["DISPLAY"], "-"], check=True).stdout

        def reset(caret=len(BASE)):
            page(f"(() => {{ const t = document.querySelector('textarea'); t.value = {json.dumps(BASE)}; "
                 f"t.focus(); t.setSelectionRange({caret}, {caret}); window.__keys = []; return true; }})()")

        def readback():
            return page("(() => { const t = document.querySelector('textarea'); return {value: t.value, "
                        "selection: [t.selectionStart, t.selectionEnd], keys: window.__keys, "
                        "focused: document.activeElement === t}; })()")

        def aad_do(*argv):
            p = run([aad, "do", *argv, "--compact"])
            try:
                receipt = json.loads(p.stdout)
            except ValueError:
                receipt = {"unparsed": p.stdout.decode(errors="replace")}
            return p.returncode, receipt

        def record(case, entry, action, expected, check, before_state, before_map, rc, receipt, extra=None,
                   remap_at=None):
            # remap_at: the fixture rewrote the keymap at this helper event, so
            # the keymap must have changed, and at that point.
            time.sleep(.15)
            after = readback()
            state = keyboard.state()
            row = {"case": case, "entry": entry, "action": action, "expected": expected, "exit": rc,
                   "readback": after, "state_before": before_state, "state_after": state,
                   "keymap_unchanged": keymap() == before_map, "keys_down_after": keyboard.keys_down(),
                   "receipt": receipt}
            if extra:
                row.update(extra)
            row["state_unchanged"] = (state["group"] == before_state["group"] and
                                      state["locked_mods"] == before_state["locked_mods"])
            if remap_at:
                row["remap"] = remapped()
                keymap_ok = not row["keymap_unchanged"] and remap_at in row["remap"].get("at", "")
            else:
                keymap_ok = row["keymap_unchanged"]
            row["passed"] = bool(check(rc, after, receipt) and row["state_unchanged"] and
                                 keymap_ok and not row["keys_down_after"])
            rows.append(row)
            print(json.dumps({k: row[k] for k in ["case", "entry", "action", "exit", "passed"]} |
                             {"value": after["value"], "selection": after["selection"],
                              "keys": [(k["key"], k["code"], k["ctrl"], k["shift"]) for k in after["keys"]]},
                             ensure_ascii=False), flush=True)
            return row

        def key(case, keys, expected, check, group, caps=False, num=False, caret=len(BASE), typed=None):
            reset(caret)
            if typed is not None:
                # Build a real undo step first, in the first (US) group.
                keyboard.set(0, False, False)
                rc, _ = aad_do("focus", resource, *locator)
                rc, _ = aad_do("type-text", resource, *locator, "--text", typed)
                assert readback()["value"] == BASE + typed, readback()
                page("window.__keys = []")
            before_state = keyboard.set(group, caps, num)
            before_map = keymap()
            rc, receipt = aad_do("key", resource, *locator, "--keys", keys)
            return record(case, "cli", keys, expected, check, before_state, before_map, rc, receipt)

        def main_key(after):
            return after["keys"][-1] if after["keys"] else {}

        def sent(name, ctrl=False, shift=False):
            return lambda after: (main_key(after).get("key") == name and main_key(after).get("ctrl") == ctrl
                                  and main_key(after).get("shift") == shift)

        def values(node, name):
            if isinstance(node, dict):
                return ([node[name]] if name in node else []) + [v for x in node.values() for v in values(x, name)]
            if isinstance(node, list):
                return [v for x in node for v in values(x, name)]
            return []

        def refused(rc, after, receipt):
            return (rc != 0 and not after["keys"] and after["value"] == BASE and
                    "unsupported_keyboard_mapping" in values(receipt, "helper_code") and
                    values(receipt, "dispatch_started") and not any(values(receipt, "dispatch_started")))

        # Undo/redo red-green: the same textarea, a real typed X as the undo step.
        run(["setxkbmap", "-layout", "us,de", "-option", ""], check=True)
        key("us ctrl,z undoes", "ctrl,z", BASE, lambda rc, a, r: rc == 0 and a["value"] == BASE and sent("z", True)(a),
            0, typed="X")
        key("de ctrl,z undoes", "ctrl,z", BASE, lambda rc, a, r: rc == 0 and a["value"] == BASE and sent("z", True)(a),
            1, typed="X")
        # Redo baseline in US, then the same in de, each right after a real undo.
        for group, name in [(0, "us"), (1, "de")]:
            reset()
            keyboard.set(0, False, False)
            aad_do("type-text", resource, *locator, "--text", "X")
            keyboard.set(group, False, False)
            aad_do("key", resource, *locator, "--keys", "ctrl,z")
            undone = readback()["value"]
            page("window.__keys = []")
            before_state, before_map = keyboard.state(), keymap()
            rc, receipt = aad_do("key", resource, *locator, "--keys", "ctrl,shift,z")
            record(f"{name} ctrl,shift,z redoes", "cli", "ctrl,shift,z", BASE + "X",
                   lambda rc, a, r: rc == 0 and a["value"] == BASE + "X" and sent("Z", True, True)(a),
                   before_state, before_map, rc, receipt, {"value_after_undo": undone})

        XK_z, XK_Z, XK_X = 0x7a, 0x5a, 0x58

        def de_z_key():
            # The key whose second group is z/Z: the de Z key.
            found = [code for code, row in keyboard.keyboard_mapping().items() if row[2:4] == (XK_z, XK_Z)]
            assert len(found) == 1, found
            return found[0]

        def arm(on, delay_ms=0):
            trigger.write_text(json.dumps({"keycode": de_z_key(), "from": XK_Z, "to": XK_X,
                                           "on": on, "delay_ms": delay_ms}))

        def remapped():
            lines = remaps.read_text().splitlines() if remaps.exists() else []
            return json.loads(lines[-1]) if lines else {}

        def shift_level_refused(rc, a, r):
            progress = (values(r, "input_progress") or [{}])[0]
            return (rc != 0 and not a["keys"] and a["value"] == BASE and
                    "keyboard_mapping_changed" in values(r, "helper_code") and
                    values(r, "dispatch_started") == [False] and progress.get("delivered") == 0 and
                    progress.get("released") is True)

        # Only the Shift level of the de Z key changes while aad waits for the
        # observed element's keyboard anchor: unshifted it still types z, but
        # ctrl,shift,z would reach X11 clients as Ctrl+Shift+X.
        run(["setxkbmap", "-layout", "us,de", "-option", ""], check=True)
        reset()
        before_state, before_map = keyboard.set(1, False, False), keymap()
        arm("validate_segment")
        rc, receipt = aad_do("key", resource, *locator, "--keys", "ctrl,shift,z")
        record("de shift level change during the observed handshake", "cli", "ctrl,shift,z",
               "refused before dispatch", shift_level_refused, before_state, before_map, rc, receipt,
               remap_at="validate_segment")
        run(["setxkbmap", "-layout", "us,de", "-option", ""], check=True)

        # Layout x lock matrix.
        def selects_all(rc, a, r):
            return rc == 0 and a["selection"] == [0, len(BASE)] and a["value"] == BASE
        for layouts, group, latin in [("us", 0, True), ("us,de", 1, True), ("us,ru", 1, False)]:
            run(["setxkbmap", "-layout", layouts, "-option", ""], check=True)
            for caps in (False, True):
                for num in (False, True):
                    tag = f"{layouts} g{group}{' caps' if caps else ''}{' num' if num else ''}"
                    if latin:
                        key(f"{tag} ctrl,a", "ctrl,a", "select all",
                            lambda rc, a, r, caps=caps: selects_all(rc, a, r) and sent("A" if caps else "a", True)(a),
                            group, caps, num, caret=3)
                    else:
                        key(f"{tag} ctrl,a", "ctrl,a", "refused before dispatch", refused, group, caps, num, caret=3)
                    key(f"{tag} shift,end", "shift,end", "select to end",
                        lambda rc, a, r: selects_all(rc, a, r) and sent("End", shift=True)(a), group, caps, num, caret=0)
                    key(f"{tag} f2", "f2", "F2 keydown",
                        lambda rc, a, r: rc == 0 and a["value"] == BASE and sent("F2")(a), group, caps, num)
                    key(f"{tag} 1", "1", "types 1",
                        lambda rc, a, r: rc == 0 and a["value"] == BASE + "1" and sent("1")(a), group, caps, num)

        # Control session: the same backend, plus hold_ms.
        run(["setxkbmap", "-layout", "us,de", "-option", ""], check=True)
        control = Control(aad, (out / "control.stderr").open("w"))
        try:
            targets = control.call({"method": "targets"})
            (out / "control-targets.json").write_text(json.dumps(targets, indent=2))
            candidates = [t for t in targets["data"]["resources"] if t.get("name") == "Chromium"]
            assert len(candidates) == 1, candidates
            target_id = candidates[0]["resource_id"]
            act_ms = []  # duration of each act request alone, without observe/find

            def act(action, timeout_ms=10000):
                # Every act revokes the observation it used: observe afresh.
                observed = control.call({"method": "observe", "resource_id": target_id, "max_nodes": 2000})
                observation = values(observed, "observation_id")[0]
                found = control.call({"method": "find", "observation_id": observation,
                                      "locator": {"name": "LayoutField"}})
                started = time.monotonic()
                reply = control.call({"method": "act", "target": {
                    "session_id": control.session, "resource_id": target_id,
                    "observation_id": observation, "node_id": values(found, "node_id")[0]},
                    "action": action}, timeout_ms=timeout_ms)
                act_ms.append(round((time.monotonic() - started) * 1000))
                return reply

            for hold in (None, 300):
                # The undo step is typed through the same session, which owns input.
                reset()
                keyboard.set(0, False, False)
                typed = act({"type": "type_text", "text": "X"})
                typed_value = readback()["value"]
                page("window.__keys = []")
                before_state = keyboard.set(1, False, False)
                before_map = keymap()
                action = {"type": "key", "keys": ["ctrl", "z"]}
                if hold:
                    action["hold_ms"] = hold
                reply = act(action)
                elapsed = act_ms[-1]
                record(f"control de ctrl,z{' hold ' + str(hold) if hold else ''}", "control", "ctrl,z", BASE,
                       lambda rc, a, r, typed_value=typed_value: (rc == 0 and typed_value == BASE + "X" and
                                                                  a["value"] == BASE and sent("z", True)(a)),
                       before_state, before_map, 1 if "error" in reply else 0, reply,
                       {"elapsed_ms": elapsed, "hold_ms": hold, "value_after_type": typed_value,
                        "type_reply_error": typed.get("error")})
            # The same Shift-level change during a hold, through the control session.
            reset()
            before_state, before_map = keyboard.set(1, False, False), keymap()
            arm("dispatch_started", delay_ms=200)
            reply = act({"type": "key", "keys": ["ctrl", "shift", "z"], "hold_ms": 2000})
            elapsed = act_ms[-1]

            def hold_stopped(rc, a, r):
                progress = (values(r, "input_progress") or [{}])[0]
                return (rc != 0 and "keyboard_mapping_changed" in values(r, "helper_code") and
                        True in values(r, "dispatch_started") and progress.get("delivered") == 1 and
                        progress.get("released") is True and elapsed < 1800)
            record("control de shift level change during hold", "control", "ctrl,shift,z hold 2000",
                   "stopped, own keys released", hold_stopped, before_state, before_map,
                   1 if "error" in reply else 0, reply, {"elapsed_ms": elapsed}, remap_at="dispatch_started")
            run(["setxkbmap", "-layout", "us,de", "-option", ""], check=True)
        finally:
            control.close()
    finally:
        (out / "results.json").write_text(json.dumps(rows, indent=2, ensure_ascii=False) + "\n")
        passed = sum(1 for row in rows if row["passed"])
        summary = {"passed": passed, "failed": len(rows) - passed,
                   "failures": [row["case"] for row in rows if not row["passed"]]}
        (out / "summary.json").write_text(json.dumps(summary, indent=2, ensure_ascii=False) + "\n")
        print(json.dumps({"summary": summary}, ensure_ascii=False), flush=True)
        for p in reversed(children):
            if p.poll() is None:
                p.terminate()
                try:
                    p.wait(timeout=3)
                except S.TimeoutExpired:
                    p.kill()
        # Services our private bus activated (portals, wallet) carry its unique
        # address; stop those and nothing else.
        bus = os.environ.get("DBUS_SESSION_BUS_ADDRESS", "").encode()
        stopped = []
        if bus:
            for entry in Path("/proc").iterdir():
                if entry.name.isdigit() and int(entry.name) != os.getpid():
                    env = environment_of(entry.name)
                    if env and env.get(b"DBUS_SESSION_BUS_ADDRESS") == bus:
                        try:
                            os.kill(int(entry.name), signal.SIGTERM)
                            stopped.append(int(entry.name))
                        except OSError:
                            pass
        (out / "cleanup.json").write_text(json.dumps({"private_bus_services_stopped": stopped}) + "\n")
        log.close()
        try:
            runtime.cleanup()
        except PermissionError:
            pass  # xdg-document-portal may leave its read-only FUSE mount behind.
        lock.close()
    return 0 if rows and all(row["passed"] for row in rows) else 1


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--aad", type=Path, default=ROOT / "target/debug/aad")
    parser.add_argument("--helper", type=Path, default=ROOT / "plugins/linux_atspi/.build/x11_xtest_helper")
    parser.add_argument("--out", type=Path, required=True)
    sys.exit(main(parser.parse_args()))
