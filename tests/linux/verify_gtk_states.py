"""Compare aad's public snapshot with uncached, native AT-SPI states.

Run through verify-gtk-states.ps1. Each toolkit gets a private D-Bus, Xvfb,
xfwm4 and GTK3 simulated-user window. No host-display input is dispatched.
This trial measures state/action exposure, not an exhaustive action suite.
"""
import hashlib
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
import threading
import time

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
OUT = Path(os.environ["OMEM_ARTIFACTS"]).resolve()
AAD = Path(os.environ.get("AAD_BIN", REPO / "target/debug/aad")).resolve()
FIELDS = ("enabled", "sensitive", "showing", "visible")
CONTROLS = ("button", "single", "multi", "check", "dropdown", "spin", "slider", "list")
# Public semantic probes. GTK 4.8 single-line entries stay rejected: a masked
# GtkEntry reports the same Text role, states and interfaces as a plain one.
EXPECT = {"3": {"button": "ok", "single": "ok", "multi": "ok"},
          "4": {"button": "ok", "single": "reject", "multi": "ok"}}


def save(name, data):
    (OUT / name).write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n")


def run(label, argv, timeout=45):
    started = time.monotonic()
    proc = subprocess.run(list(map(str, argv)), capture_output=True, text=True, timeout=timeout)
    record = {"command": shlex.join(list(map(str, argv))), "exit": proc.returncode,
              "stdout": proc.stdout, "stderr": proc.stderr, "elapsed": time.monotonic() - started}
    save(label + ".json", record)
    return proc, record


def cli(label, args):
    proc, record = run(label, [AAD, *args])
    try:
        payload = json.loads(proc.stdout)
    except ValueError:
        payload = None
    return proc.returncode, payload


def wait(check, seconds=20):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        value = check()
        if value:
            return value
        time.sleep(0.1)
    raise RuntimeError("condition timed out")


def load(path):
    try:
        return json.loads(Path(path).read_text())
    except (FileNotFoundError, ValueError):
        return {}


def raw_tree(pid):
    import gi
    gi.require_version("Atspi", "2.0")
    from gi.repository import Atspi, Gio, GLib
    session = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    address = session.call_sync("org.a11y.Bus", "/org/a11y/bus", "org.a11y.Bus", "GetAddress",
                                None, None, Gio.DBusCallFlags.NONE, 3000, None).unpack()[0]
    connection = Gio.DBusConnection.new_for_address_sync(address,
        Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION,
        None, None)
    desktop = Atspi.get_desktop(0)
    app = None
    for i in range(desktop.get_child_count()):
        candidate = desktop.get_child_at_index(i)
        if candidate.get_process_id() == pid:
            app = candidate
            break
    if app is None:
        return None
    rows = []
    pending = [(app, None)]
    while pending:
        obj, parent = pending.pop(0)
        obj.clear_cache()
        states = obj.get_state_set()
        record = {"index": len(rows), "parent": parent, "name": obj.get_name(),
                  "role": obj.get_role_name(), "role_id": int(obj.get_role()),
                  "states": {field: states.contains(getattr(Atspi.StateType, field.upper())) for field in FIELDS},
                  "all_states": [state.value_nick for state in states.get_states()],
                  "interfaces": list(obj.get_interfaces()), "native_actions": []}
        record.update(bus_name=obj.app.bus_name, object_path=obj.path)
        if "Action" in record["interfaces"]:
            # libatspi caches NActions; text-dependent actions can change.
            # One raw GetActions reply avoids mixing an old count with new names.
            actions = connection.call_sync(obj.app.bus_name, obj.path, "org.a11y.atspi.Action",
                                           "GetActions", None, None, Gio.DBusCallFlags.NONE,
                                           3000, None).unpack()[0]
            record["native_actions"] = []
            for index, action in enumerate(actions):
                canonical = connection.call_sync(obj.app.bus_name, obj.path, "org.a11y.atspi.Action",
                    "GetName", GLib.Variant("(i)", (index,)), None, Gio.DBusCallFlags.NONE,
                    3000, None).unpack()[0]
                record["native_actions"].append({"name": canonical, "localized_name": action[0],
                    "description": action[1], "key_binding": action[2]})
        component = obj.get_component_iface()
        if component:
            bounds = component.get_extents(Atspi.CoordType.SCREEN)
            record["bounds"] = {key: getattr(bounds, key) for key in ("x", "y", "width", "height")}
        rows.append(record)
        for index in range(obj.get_child_count()):
            child = obj.get_child_at_index(index)
            if child:
                pending.append((child, record["index"]))
    return rows


def compare(snapshot, raw, truth):
    nodes = snapshot["nodes"]
    results = []
    for name in CONTROLS:
        native = [node for node in raw if node["name"] == name]
        public = [node for node in nodes if node.get("name") == name]
        if len(native) > 1:
            native = [node for node in native if node["role"] != "label"]
        if len(public) > 1:
            public = [node for node in public if node["role"] != "label"]
        # GTK4 GtkEntry has a separate inner Text object bearing the same label.
        editable = [node for node in public if "editabletext" in
                    str(node.get("provenance", {})).lower() or node.get("states", {}).get("editable")]
        if len(public) > 1 and editable:
            public = editable
        if len(native) > 1:
            candidates = [node for node in native if "EditableText" in node["interfaces"]]
            if candidates:
                native = candidates
        assert len(native) == 1 and len(public) == 1, (name, native, public)
        source, node = native[0], public[0]
        assert (source["bus_name"], source["object_path"]) == (node["provenance"]["bus_name"], node["provenance"]["object_path"])
        public_states = {field: node["states"].get(field) for field in FIELDS}
        assert source["states"] == public_states, (name, source["states"], public_states)
        assert source["role_id"] == node["provenance"]["atspi_role"], (name, source, node)
        native_names = [action["name"] for action in source["native_actions"]]
        public_names = [action["name"] for action in node["provenance"].get("atspi_actions", [])]
        assert native_names == public_names, (name, native_names, public_names)
        results.append({"control": name, "aad_role": node["role"], "raw_role": source["role"],
                        "states": public_states, "aad_actions": node.get("actions", []),
                        "native_actions": native_names, "interfaces": source["interfaces"],
                        "fixture": truth["widgets"][name], "states_match": True, "role_match": True,
                        "native_actions_match": True, "node_id": node["node_id"]})
    return results


def phase(major):
    assert os.environ["DISPLAY"] != os.environ.get("TRIAL_HOST_DISPLAY"), "host display reused"
    processes = []
    logs = []
    stop = threading.Event()
    sent = []
    guard = []
    def start(argv, name):
        handle = open(OUT / (name + ".log"), "w")
        logs.append(handle)
        proc = subprocess.Popen(argv, stdout=handle, stderr=handle)
        processes.append(proc)
        return proc
    try:
        wm = start(["xfwm4", "--compositor=off", "--sm-client-disable"], "wm")
        wait(lambda: subprocess.run(["xprop", "-root", "_NET_SUPPORTING_WM_CHECK"],
                                    capture_output=True, text=True).stdout.find("window id") >= 0)
        target_file, user_file = OUT / "target-truth.json", OUT / "user-truth.json"
        for path in (target_file, user_file, Path(str(target_file) + ".disable")):
            path.unlink(missing_ok=True)
        target = start(["/usr/bin/python3", str(HERE / "gtk_state_fixture.py"), major, "B", str(target_file)], "target")
        user = start(["/usr/bin/python3", str(HERE / "gtk_state_fixture.py"), "3", "A", str(user_file)], "user")
        wait(lambda: load(target_file).get("pid") == target.pid and load(user_file).get("pid") == user.pid)
        def window(title):
            proc = subprocess.run(["xdotool", "search", "--name", "^" + title + "$"], capture_output=True, text=True)
            return proc.stdout.strip().splitlines()[0] if proc.returncode == 0 else None
        b = wait(lambda: window("AAD State B GTK" + major))
        a = wait(lambda: window("AAD State A GTK3"))
        for label, argv in [("move-b", ["xdotool", "windowmove", b, "400", "180"]),
                            ("move-a", ["xdotool", "windowmove", a, "150", "100"]),
                            ("activate-a", ["xdotool", "windowactivate", "--sync", a]),
                            ("pointer-a", ["xdotool", "mousemove", "200", "150"])]:
            proc, _ = run(label, argv)
            assert proc.returncode == 0
        run("geometry-a", ["xdotool", "getwindowgeometry", "--shell", a])
        run("geometry-b", ["xdotool", "getwindowgeometry", "--shell", b])
        def focus_pointer():
            focused = subprocess.check_output(["xdotool", "getwindowfocus"], text=True).strip()
            pointer = subprocess.check_output(["xdotool", "getmouselocation", "--shell"], text=True)
            coords = {key: int(val) for key, val in (line.split("=") for line in pointer.splitlines())}
            return {"time": time.monotonic(), "focus": focused, "x": coords["X"], "y": coords["Y"]}
        initial = focus_pointer()
        def typing():
            deadline = time.monotonic()
            try:
                while not stop.is_set():
                    guard.append(focus_pointer())
                    proc = subprocess.run(["xdotool", "key", "--clearmodifiers", "q"], capture_output=True, text=True)
                    sent.append({"time": time.monotonic(), "exit": proc.returncode})
                    deadline += 0.08
                    stop.wait(max(0, deadline - time.monotonic()))
            except Exception as error:
                sent.append({"error": repr(error)})
        thread = threading.Thread(target=typing)
        thread.start()
        wait(lambda: len(load(user_file).get("single", "")) >= 4)
        code, apps = cli("apps", ["apps"])
        assert code == 0, apps
        resources = apps["apps"]
        selected = [r for r in resources if r.get("metadata", {}).get("process_id") == target.pid]
        assert len(selected) == 1, selected
        resource = selected[0]["resource_id"]
        raw = wait(lambda: raw_tree(target.pid))
        save("raw-atspi.json", raw)
        code, snapshot = cli("snapshot", ["snapshot", resource])
        assert code == 0, snapshot
        save("fixture-before.json", load(target_file))
        matrix = compare(snapshot, raw, load(target_file))
        save("comparison.json", matrix)
        # Only semantic invoke/fill probes; pointer/scroll would change the user guard.
        probes = []
        for action, name, extras in [("invoke", "button", []), ("fill", "single", ["--value", "single-updated"]),
                                      ("fill", "multi", ["--value", "multi-updated"])]:
            role = next(row["aad_role"] for row in matrix if row["control"] == name)
            code, payload = cli("probe-" + name, ["do", action, resource, "--role", role, "--name", name, *extras])
            probes.append({"control": name, "exit": code, "reply": payload})
        # GTK 4 emits clicked ~250 ms after the activate action; poll, and
        # let rejected probes wait the whole window to catch late effects.
        def changes():
            after = load(target_file)
            return {"button": len(after.get("clicks", [])) == 1,
                    "single": after.get("single") == "single-updated",
                    "multi": after.get("multi") == "multi-updated"}
        settle = time.monotonic() + 1.5
        while not all(changes()[probe["control"]] for probe in probes if probe["exit"] == 0) \
                and time.monotonic() < settle:
            time.sleep(0.05)
        time.sleep(0.3)
        changed = changes()
        for probe in probes:
            probe["changed"] = changed[probe["control"]]
            probe["expected"] = EXPECT[major][probe["control"]]
            probe["observed"] = "ok" if probe["exit"] == 0 and probe["changed"] else (
                "reject" if probe["exit"] != 0 and not probe["changed"] else "mismatch")
        save("semantic-probes.json", probes)
        assert all(probe["observed"] == probe["expected"] for probe in probes), probes
        # Same stock button, now truly disabled: the observer must distinguish it.
        Path(str(target_file) + ".disable").touch()
        wait(lambda: load(target_file).get("disabled_phase"))
        time.sleep(0.15)
        disabled_raw = raw_tree(target.pid)
        save("disabled-raw.json", disabled_raw)
        code, disabled_snapshot = cli("disabled-snapshot", ["snapshot", resource])
        assert code == 0
        save("disabled-comparison.json", compare(disabled_snapshot, disabled_raw, load(target_file)))
        role = next(row["aad_role"] for row in matrix if row["control"] == "button")
        code, payload = cli("disabled-invoke", ["do", "invoke", resource, "--role", role, "--name", "button"])
        assert code != 0, payload
        stop.set()
        thread.join(timeout=3)
        time.sleep(0.15)
        final = focus_pointer()
        user_truth = load(user_file)
        target_truth = load(target_file)
        save("fixture-after.json", target_truth)
        save("user-after.json", user_truth)
        save("guard.json", {"display": os.environ["DISPLAY"], "session_type": os.environ["XDG_SESSION_TYPE"],
                            "initial": initial, "final": final, "samples": guard, "sent": sent,
                            "received": len(user_truth.get("single", ""))})
        assert all(sample["focus"] == initial["focus"] and sample["x"] == 200 and sample["y"] == 150 for sample in [*guard, final])
        assert user_truth["single"] == "q" * len(sent), (len(user_truth["single"]), len(sent))
        assert len(user_truth["keys"]) == len(sent)
        assert all(event.get("exit") == 0 for event in sent), sent
        assert initial["focus"] == a, (initial, a)
        from PIL import ImageGrab
        ImageGrab.grab().save(OUT / "desktop.png")
        save("result.json", {"gtk": target_truth["gtk"], "matrix": matrix, "probes": probes,
                             "guard_ok": True, "sent": len(sent), "received": len(user_truth["single"])})
    finally:
        stop.set()
        for proc in reversed(processes):
            proc.terminate()
        for proc in reversed(processes):
            try:
                proc.wait(3)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
        for log in logs:
            log.close()


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    if "--phase" in sys.argv:
        phase(sys.argv[-1])
        return
    if "--negative-recorder-check" in sys.argv:
        proc, record = run("negative-command", ["/usr/bin/python3", "-c", "raise SystemExit(17)"])
        assert proc.returncode == 17 and record["exit"] == 17
        # Deliberate invalid comparison: must actually raise.
        try:
            compare({"nodes": []}, [], {"widgets": {}})
        except AssertionError:
            save("negative-recorder.json", {"exit_preserved": 17, "missing_nodes_rejected": True})
            sys.exit(17)
        raise AssertionError("comparison accepted missing nodes")
    proc, head = run("head", ["git", "rev-parse", "HEAD"])
    assert proc.returncode == 0
    code, _ = cli("version", ["--version"])
    assert code == 0
    save("identity.json", {"baseline": head["stdout"].strip(), "binary": str(AAD),
                           "binary_sha256": hashlib.sha256(AAD.read_bytes()).hexdigest(),
                           "source_sha256": {name: hashlib.sha256((HERE / name).read_bytes()).hexdigest()
                                             for name in ("gtk_state_fixture.py", "verify_gtk_states.py", "verify-gtk-states.ps1")}})
    host_display = os.environ.get("DISPLAY", "")
    for major in ("3", "4"):
        work = OUT / ("gtk" + major)
        work.mkdir(exist_ok=True)
        env = {key: value for key, value in os.environ.items()
               if not key.startswith(("AAD_", "DBUS_", "QT_", "AT_SPI_"))
               and key not in {"DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY", "SESSION_MANAGER", "NO_AT_BRIDGE", "GTK_MODULES"}}
        runtime = work / "runtime"
        runtime.mkdir(mode=0o700, exist_ok=True)
        env.update(OMEM_ARTIFACTS=str(work), AAD_BIN=str(AAD), TRIAL_HOST_DISPLAY=host_display,
                   XDG_RUNTIME_DIR=str(runtime), XDG_CONFIG_HOME=str(work / "config"),
                   XDG_CACHE_HOME=str(work / "cache"), XDG_DATA_HOME=str(work / "data"),
                   XDG_SESSION_TYPE="x11", XDG_CURRENT_DESKTOP="XFCE", GDK_BACKEND="x11",
                   GTK_A11Y="atspi")
        argv = ["dbus-run-session", "--", "xvfb-run", "-a", "-s", "-screen 0 1280x1000x24",
                "/usr/bin/python3", str(Path(__file__).resolve()), "--phase", major]
        proc = subprocess.run(argv, env=env, capture_output=True, text=True, timeout=180)
        save("phase-gtk" + major + ".json", {"command": shlex.join(argv), "exit": proc.returncode,
                                            "stdout": proc.stdout, "stderr": proc.stderr})
        assert proc.returncode == 0, proc.stderr
    save("results.json", {"gtk3": load(OUT / "gtk3/result.json"), "gtk4": load(OUT / "gtk4/result.json")})
    print("State comparison completed; see results.json")


if __name__ == "__main__":
    main()
