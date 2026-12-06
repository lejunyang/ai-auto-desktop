"""Accept the X11 human-like drag through the real public entry points.

The original minimal GTK sample from ``verify-x11-decorated-input.py`` is
reused unchanged: a source row and a destination slot in one window with the
default GTK drag icon and its default hotspot. That icon covers the held path
exactly like the original T10 failure, so a passing run proves the feedback
window is no longer mistaken for a target change.

A private Xvfb + D-Bus + xfwm4 session and the study GUI lock are required.
The GUI is serial: never run this against DISPLAY=:10.
"""
import argparse
from contextlib import ExitStack, contextmanager
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import select
import statistics
import subprocess
import sys
import time
import traceback

from verify_x11_timed_click import Control, Mcp, process, run, schema_check, until

PROVIDER = "desktop.linux_atspi"
SURFACE = "Trial drag surface"
ROW = "Trial list row"
SLOT = "Destination slot"
TITLE = "AAD GTK drag source"
SEED = 42
BUTTON1_MASK = 1 << 8
HERE = Path(__file__).resolve().parent
ORIGINAL_FIXTURE = HERE / "verify-x11-decorated-input.py"
LOCK = "/tmp/aad-study-gui.lock"


class Fixture:
    """The unchanged decorated-input drag fixture, driven over stdin/stdout."""

    def __init__(self, child, xid):
        self.child = child
        self.xid = xid
        self.app = {"provider": PROVIDER}

    def read(self):
        self.child.stdin.write(b"read\n")
        self.child.stdin.flush()
        assert select([self.child.stdout], [], [], 5)[0], "fixture read timed out"
        return json.loads(self.child.stdout.readline())

    def wait(self, predicate, description, timeout=5):
        return until(lambda: (state := self.read()) if predicate(state) else None,
                     description, timeout)


class DragControl(Control):
    """A human drag can spend longer than the 3 s default control timeout."""

    def request(self, method, sample=None, timeout=15000, **arguments):
        return super().request(method, sample, timeout=timeout, **arguments)


def find_window(pid):
    result = subprocess.run(["xdotool", "search", "--pid", str(pid), "--name", TITLE],
                            capture_output=True, text=True)
    lines = result.stdout.split()
    return lines[-1] if result.returncode == 0 and lines else None


@contextmanager
def fixture_session(control, errors, obstructed=False):
    """Start one original-sample fixture at a fixed position and stop it after."""
    with process([sys.executable, str(ORIGINAL_FIXTURE), "--drag-fixture", "default",
                  "both", str(int(obstructed))],
                 stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=errors,
                 bufsize=0) as child:
        xid = until(lambda: find_window(child.pid), "drag window")
        # A fixed client position keeps the seeded plan reproducible across
        # the repeated samples.
        run("xdotool", "windowmove", xid, "40", "80")
        run("xdotool", "windowactivate", "--sync", xid)
        time.sleep(0.2)
        resource = until(lambda: next(
            (row for row in control.call("targets", provider=PROVIDER)["resources"]
             if row["metadata"].get("process_id") == child.pid), None), "GTK resource")
        fixture = Fixture(child, xid)
        # The workflow app selector matches the AT-SPI application name, which
        # for a script launched through python is the script's file name.
        name = resource["metadata"].get("name") or resource["metadata"].get("process_name")
        if name:
            fixture.app["process"] = name
        yield fixture, resource["resource_id"]


def anchors(control, resource, sample=None):
    """Observe once and return the surface, row and slot nodes from that tree."""
    observed = control.call("observe", sample, resource_id=resource, max_nodes=512)
    assert not observed["truncated"], observed

    def find(name):
        node = control.call("find", sample, observation_id=observed["observation_id"],
                            locator={"name": name})["node"]
        assert node.get("bounds"), node
        return node

    return find(SURFACE), find(ROW), find(SLOT)


def center(node):
    bounds = node["bounds"]
    return bounds["x"] + bounds["width"] // 2, bounds["y"] + bounds["height"] // 2


def fraction(bounds, point):
    return {"fx": (point[0] - bounds["x"]) / bounds["width"],
            "fy": (point[1] - bounds["y"]) / bounds["height"]}


def drag_action(surface, row, slot, speed=None):
    action = {"type": "drag", "to": slot["target"],
              "fraction": fraction(surface["bounds"], center(row)),
              "to_fraction": {"fx": 0.5, "fy": 0.5}}
    if speed is not None:
        action["input_timing"] = {"seed": SEED, "speed": speed}
    return action


def place_pointer(surface):
    """Put the pointer at one fixed client point so each plan is reproducible."""
    bounds = surface["bounds"]
    point = (bounds["x"] + 30, bounds["y"] + 30)
    run("xdotool", "mousemove", str(point[0]), str(point[1]))
    time.sleep(0.1)
    return point


def parse_trace(output):
    return [tuple(map(int, line.split())) for line in output.splitlines() if line.strip()]


def record(recorder, perform):
    """Run one action under XRecord and return its reply and timestamped trace."""
    with subprocess.Popen([str(recorder)], stdout=subprocess.PIPE, text=True) as observer:
        assert observer.stdout.readline() == "ready\n", "XRecord setup failed"
        reply = perform()
        try:
            output, _ = observer.communicate(timeout=2)
        except subprocess.TimeoutExpired:
            observer.terminate()
            output, _ = observer.communicate(timeout=5)
    return reply, parse_trace(output)


class Recorder:
    """Watch the XRecord stream live so a cancellation can follow a real event."""

    def __init__(self, path):
        self.child = subprocess.Popen([str(path)], stdout=subprocess.PIPE, text=True, bufsize=1)
        assert self.child.stdout.readline() == "ready\n", "XRecord setup failed"
        self.events = []

    def wait(self, predicate, description, timeout=8):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if select([self.child.stdout], [], [], 0.02)[0]:
                line = self.child.stdout.readline()
                if not line:
                    break
                event = tuple(map(int, line.split()))
                self.events.append(event)
                if predicate(event):
                    return event
        raise AssertionError(f"timed out: {description}")

    def finish(self):
        try:
            output, _ = self.child.communicate(timeout=2)
        except subprocess.TimeoutExpired:
            self.child.terminate()
            output, _ = self.child.communicate(timeout=5)
        self.events.extend(parse_trace(output))
        return self.events


def split_trace(trace):
    downs = [event for event in trace if event[0] == 4 and event[3] == 1]
    ups = [event for event in trace if event[0] == 5 and event[3] == 1]
    moves = [event for event in trace if event[0] == 6 and event[4] & BUTTON1_MASK]
    return downs, ups, moves


def verify_success(fixture, trace, source, destination, receipt=None, progress=None):
    state = fixture.wait(lambda value: value["placements"] == 1, "one placement")
    assert state == {"drops": 1, "placements": 1, "source": 0, "destination": True}, state
    downs, ups, moves = split_trace(trace)
    assert len(downs) == 1 and len(ups) == 1, trace
    assert downs[0][1:3] == source, (downs, source)
    assert ups[0][1:3] == destination, (ups, destination)
    assert moves and moves[-1][1:3] == destination, (moves[-1:], destination)
    if receipt is not None:
        assert progress is not None, "human timing needs a progress receipt"
        assert receipt["seed"] == SEED and receipt["planner_version"] == 1, receipt
        assert receipt["approach_moves"] + receipt["carry_moves"] + 2 == progress["total"], receipt
        assert progress["delivered"] == progress["total"], progress
        assert progress["moves"] == receipt["approach_moves"] + receipt["carry_moves"], progress
        assert progress["down_attempted"] and progress["up_confirmed"], progress
        assert progress["released"] and progress["cleanup_motion"] is False, progress
        # The held carry leaves the straight line before returning to the end.
        assert any(abs(event[2] - source[1]) >= 2 for event in moves), moves
    return state


def verify_interrupted(fixture, response, trace, destination, expect_down):
    assert response["effect"] in ("unknown", "not_applied") and response.get("error"), response
    time.sleep(0.2)
    state = fixture.read()
    assert state["drops"] == 0 and state["placements"] == 0 and state["source"] == 1, state
    downs, ups, moves = split_trace(trace)
    assert len(downs) == (1 if expect_down else 0), trace
    if expect_down:
        assert len(ups) == 1 and ups[0][1:3] != destination, trace
    else:
        assert not ups, trace
    return state


def backend_of(data):
    """The control act data nests the native result under ``backend_result``."""
    backend = data["backend_result"]
    return backend["input_timing"], backend["input"]["input_progress"]


def matrix(control, errors, recorder, samples, sample_count):
    cases = [("default", None)] * sample_count + \
            [(f"speed-{int(speed)}", speed) for speed in (1.0, 2.0)
             for _ in range(sample_count)]
    plans = {1.0: [], 2.0: []}
    baseline = {}
    checks = []

    def check(name, verify):
        try:
            verify()
        except AssertionError as error:
            checks.append({"name": name, "status": "failed", "failure": str(error)})
        else:
            checks.append({"name": name, "status": "passed"})

    for index, (label, speed) in enumerate(cases):
        name = f"{label}-{index}"

        def sample():
            with fixture_session(control, errors) as (fixture, resource):
                surface, row, slot = anchors(control, resource, name)
                geometry = (surface["bounds"], row["bounds"], slot["bounds"])
                if label in baseline:
                    assert geometry == baseline[label], (label, geometry, baseline[label])
                else:
                    baseline[label] = geometry
                place_pointer(surface)
                action = drag_action(surface, row, slot, speed)
                data, trace = record(recorder, lambda: control.call(
                    "act", name, target=surface["target"], action=action))
                samples.write(json.dumps({"name": name, "action": action,
                                          "reply": data, "trace": trace}) + "\n")
                if speed is None:
                    verify_success(fixture, trace, center(row), center(slot))
                else:
                    receipt, progress = backend_of(data)
                    plans[speed].append(receipt)
                    verify_success(fixture, trace, center(row), center(slot),
                                   receipt, progress)

        check(name, sample)

    def determinism():
        for speed, repeated in plans.items():
            assert len(repeated) == sample_count and all(p == repeated[0] for p in repeated), \
                (speed, repeated)

    check("seed-determinism", determinism)

    def ordering():
        assert statistics.median(p["carry_ms"] for p in plans[2.0]) < \
               statistics.median(p["carry_ms"] for p in plans[1.0])
        assert statistics.median(p["approach_ms"] for p in plans[2.0]) < \
               statistics.median(p["approach_ms"] for p in plans[1.0])

    check("speed-ordering", ordering)
    return checks, plans


def occluder_mode(x, y, width, height):
    import gi

    gi.require_version("Gtk", "3.0")
    from gi.repository import Gtk

    window = Gtk.Window(type=Gtk.WindowType.POPUP)
    window.set_title("AAD occluder")
    window.set_decorated(False)
    window.set_accept_focus(False)
    window.set_focus_on_map(False)
    window.set_skip_taskbar_hint(True)
    window.set_skip_pager_hint(True)
    window.set_default_size(width, height)
    window.move(x, y)

    def mapped(*_):
        print("ready", flush=True)
        return False

    window.connect("map-event", mapped)
    window.show_all()
    Gtk.main()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("aad", type=Path)
    parser.add_argument("helper", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--sample-count", type=int, default=5)
    args = parser.parse_args()
    display = os.environ.get("DISPLAY", "")
    assert re.fullmatch(r":[0-9]+", display) and int(display[1:]) >= 118, display
    assert Path(os.environ["XAUTHORITY"]).is_file() and os.environ["DBUS_SESSION_BUS_ADDRESS"]
    helper = args.helper.resolve()
    os.environ["AAD_LINUX_XTEST_HELPER"] = str(helper)
    args.output.mkdir(parents=True, exist_ok=True)
    (args.output / "checks.ndjson").write_text("")
    recorder = args.output / "x11-pointer-events"
    flags = subprocess.check_output(["pkg-config", "--cflags", "--libs", "x11", "xtst"],
                                    text=True).split()
    subprocess.run(["cc", "-std=c11", "-O2", "-Wall", "-Wextra", "-Werror",
                    str(HERE / "x11_pointer_events.c"), "-o", str(recorder), *flags], check=True)
    files = [args.aad.resolve(), helper, Path(__file__).resolve(), ORIGINAL_FIXTURE,
             HERE / "x11_pointer_events.c"]
    environment = {
        "display": display, "commit": run("git", "rev-parse", "HEAD"),
        "dirty": run("git", "status", "--short"), "aad_version": run(args.aad, "--version"),
        "helper": json.loads(run(helper, "describe")),
        "gtk": run("pkg-config", "--modversion", "gtk+-3.0"),
        "sha256": {str(path): hashlib.sha256(path.read_bytes()).hexdigest() for path in files},
    }
    (args.output / "environment.json").write_text(json.dumps(environment, indent=2) + "\n")
    checks = []
    with ExitStack() as stack:
        lock = stack.enter_context(open(LOCK, "a"))
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        errors = stack.enter_context((args.output / "processes.log").open("w"))
        log = stack.enter_context((args.output / "public-replies.ndjson").open("w", buffering=1))
        samples = stack.enter_context((args.output / "samples.ndjson").open("w", buffering=1))
        completed = stack.enter_context((args.output / "checks.ndjson").open("w", buffering=1))

        def check(name, verify):
            try:
                verify()
            except AssertionError as error:
                record = {"name": name, "status": "failed", "failure": str(error)}
            else:
                record = {"name": name, "status": "passed"}
            completed.write(json.dumps(record) + "\n")
            checks.append(record)

        stack.enter_context(process(["xfwm4", "--compositor=off"], stdout=errors, stderr=errors))
        until(lambda: re.search("0x[1-9a-f]", run("xprop", "-root", "_NET_SUPPORTING_WM_CHECK")),
              "xfwm4")
        options = {"stdin": subprocess.PIPE, "stdout": subprocess.PIPE,
                   "stderr": errors, "bufsize": 0}
        control = DragControl(stack.enter_context(process(
            [str(args.aad), "control", "serve", "--allow-input", "--provider", PROVIDER], **options)),
            log)

        matrix_checks, plans = matrix(control, errors, recorder, samples, args.sample_count)
        for entry in matrix_checks:
            completed.write(json.dumps(entry) + "\n")
        checks.extend(matrix_checks)

        def ordinary_cover():
            with fixture_session(control, errors, obstructed=True) as (fixture, resource):
                surface, row, slot = anchors(control, resource, "ordinary-cover")
                place_pointer(surface)
                response, trace = record(recorder, lambda: control.read(control.request(
                    "act", "ordinary-cover", target=surface["target"],
                    action=drag_action(surface, row, slot, 1.0)), "ordinary-cover"))
                samples.write(json.dumps({"name": "ordinary-cover", "reply": response,
                                          "trace": trace}) + "\n")
                verify_interrupted(fixture, response, trace, center(slot), expect_down=True)

        check("ordinary-cover", ordinary_cover)

        def cross_cover():
            with fixture_session(control, errors) as (fixture, resource):
                surface, row, slot = anchors(control, resource, "cross-cover")
                source, destination = center(row), center(slot)
                middle = ((source[0] + destination[0]) // 2, (source[1] + destination[1]) // 2)
                # A wide band over the middle of the held path catches a carry
                # point while leaving the approach (which stays left of the
                # source) and both endpoints clear.
                with process([sys.executable, str(Path(__file__).resolve()), "--occluder",
                              str(middle[0] - 90), str(source[1] - 110), "180", "220"],
                             stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                             stderr=errors, text=True) as occluder:
                    assert occluder.stdout.readline() == "ready\n", "occluder did not map"
                    time.sleep(0.2)
                    # The fixture keeps the focus it got when it was started;
                    # reactivating it would raise it above the occluder.
                    place_pointer(surface)
                    response, trace = record(recorder, lambda: control.read(control.request(
                        "act", "cross-cover", target=surface["target"],
                        action=drag_action(surface, row, slot, 1.0)), "cross-cover"))
                    samples.write(json.dumps({"name": "cross-cover", "reply": response,
                                              "trace": trace}) + "\n")
                    verify_interrupted(fixture, response, trace, destination, expect_down=True)

        check("cross-process-cover", cross_cover)

        def cancel(phase):
            with fixture_session(control, errors) as (fixture, resource):
                surface, row, slot = anchors(control, resource, f"cancel-{phase}")
                place_pointer(surface)
                action = drag_action(surface, row, slot, 0.5)
                observer = Recorder(recorder)
                try:
                    ticket = control.request("act", f"cancel-{phase}",
                                             target=surface["target"], action=action)
                    if phase == "before-press":
                        observer.wait(lambda event: event[0] == 6, "approach motion")
                    else:
                        observer.wait(lambda event: event[0] == 4 and event[3] == 1,
                                      "button press")
                    assert control.call("cancel", f"cancel-{phase}",
                                        request_id=ticket)["cancellation_requested"]
                    response = control.read(ticket, f"cancel-{phase}")
                    trace = observer.finish()
                finally:
                    if observer.child.poll() is None:
                        observer.child.terminate()
                samples.write(json.dumps({"name": f"cancel-{phase}", "reply": response,
                                          "trace": trace}) + "\n")
                verify_interrupted(fixture, response, trace, center(slot),
                                   expect_down=(phase == "after-press"))

        check("cancel-before-press", lambda: cancel("before-press"))
        check("cancel-after-press", lambda: cancel("after-press"))

        def already_held():
            with fixture_session(control, errors) as (fixture, resource):
                surface, row, slot = anchors(control, resource, "already-held")
                place_pointer(surface)
                run("xdotool", "mousedown", "1")
                try:
                    response = control.read(control.request(
                        "act", "already-held", target=surface["target"],
                        action=drag_action(surface, row, slot, 1.0)), "already-held")
                    assert response["effect"] == "not_applied" and response.get("error"), response
                    time.sleep(0.2)
                    state = fixture.read()
                    assert state["drops"] == 0 and state["placements"] == 0, state
                finally:
                    run("xdotool", "mouseup", "1")

        check("already-held-button", already_held)

        def recovery():
            with fixture_session(control, errors) as (fixture, resource):
                surface, row, slot = anchors(control, resource, "recovery")
                place_pointer(surface)
                data, trace = record(recorder, lambda: control.call(
                    "act", "recovery", target=surface["target"],
                    action=drag_action(surface, row, slot, 1.0)))
                samples.write(json.dumps({"name": "recovery", "reply": data,
                                          "trace": trace}) + "\n")
                receipt, progress = backend_of(data)
                verify_success(fixture, trace, center(row), center(slot), receipt, progress)

        check("recovery-after-interruptions", recovery)

        def cli_entry():
            with fixture_session(control, errors) as (fixture, resource):
                surface, row, slot = anchors(control, resource, "cli")
                point = fraction(surface["bounds"], center(row))
                place_pointer(surface)
                result, trace = record(recorder, lambda: json.loads(run(
                    str(args.aad), "do", "drag", resource, "--name", SURFACE,
                    "--to-name", SLOT, "--fx", str(point["fx"]), "--fy", str(point["fy"]),
                    "--to-fx", "0.5", "--to-fy", "0.5", "--human", "--seed", str(SEED),
                    "--speed", "1")))
                data = result["result"]
                samples.write(json.dumps({"name": "cli", "reply": data, "trace": trace}) + "\n")
                receipt, progress = backend_of(data)
                verify_success(fixture, trace, center(row), center(slot), receipt, progress)

        check("cli", cli_entry)

        def mcp_entries():
            mcp = Mcp(stack.enter_context(process([str(args.aad), "mcp", "--allow-input"],
                                                  **options)), log)
            mcp.rpc("initialize", {"protocolVersion": "2024-11-05", "capabilities": {},
                                   "clientInfo": {"name": "timed-drag-fixture", "version": "1"}})
            tools = mcp.rpc("tools/list", {})["tools"]
            for tool in tools:
                schema_check(tool["inputSchema"])
            catalogue = {tool["name"]: tool["inputSchema"] for tool in tools}
            for schema in (catalogue["control_act"]["properties"]["action"],
                           catalogue["run_steps"]["properties"]["steps"]["items"]
                           ["properties"]["action"],
                           catalogue["save_workflow"]["properties"]["steps"]["items"]
                           ["properties"]["action"]):
                drag = next(variant for variant in schema["oneOf"]
                            if variant["properties"]["type"]["const"] == "drag")
                props = drag["properties"]["input_timing"]["properties"]
                assert props["seed"]["maximum"] == 2**32 - 1 and props["speed"]["minimum"] == 0.5

            with fixture_session(control, errors) as (fixture, resource):
                mcp.tool("control_targets", {"provider": PROVIDER})
                observed = mcp.tool("control_observe", {"resource_id": resource})["data"]

                def node(name):
                    return mcp.tool("control_find", {
                        "observation_id": observed["observation_id"],
                        "locator": {"name": name}})["data"]["node"]

                # The MCP session only accepts targets from its own observation.
                surface, row, slot = node(SURFACE), node(ROW), node(SLOT)
                place_pointer(surface)
                body, trace = record(recorder, lambda: mcp.tool("control_act", {
                    "target": surface["target"],
                    "action": drag_action(surface, row, slot, 1.0)}))
                samples.write(json.dumps({"name": "mcp-act", "reply": body,
                                          "trace": trace}) + "\n")
                receipt, progress = backend_of(body["data"])
                verify_success(fixture, trace, center(row), center(slot), receipt, progress)
                assert node(SLOT)["bounds"], "destination stays observable"

            with fixture_session(control, errors) as (fixture, resource):
                surface, row, slot = anchors(control, resource, "mcp-inline")
                step = {"id": "drag", "app": fixture.app,
                        "locator": {"name": SURFACE}, "to": {"name": SLOT},
                        "action": {"type": "drag",
                                   "fraction": fraction(surface["bounds"], center(row)),
                                   "to_fraction": {"fx": 0.5, "fy": 0.5},
                                   "input_timing": {"seed": SEED, "speed": 1}}}
                place_pointer(surface)
                inline, trace = record(recorder, lambda: mcp.tool("run_steps",
                                                                  {"steps": [step]}))
                samples.write(json.dumps({"name": "mcp-inline", "reply": inline,
                                          "trace": trace}) + "\n")
                verify_success(fixture, trace, center(row), center(slot),
                               inline["steps"][0]["input_timing"],
                               inline["steps"][0]["input_progress"])
                mcp.tool("save_workflow", {"name": "timed_drag_fixture", "steps": [step]})
                described = mcp.tool("describe_workflow", {"name": "timed_drag_fixture"})
                assert described["actions"][0]["parameters"]["input_timing"] == step["action"]["input_timing"], described

            with fixture_session(control, errors) as (fixture, resource):
                # The saved step resolves the same names at a new window position.
                run("xdotool", "windowmove", fixture.xid, "140", "180")
                run("xdotool", "windowactivate", "--sync", fixture.xid)
                time.sleep(0.2)
                surface, row, slot = anchors(control, resource, "mcp-replay")
                place_pointer(surface)
                replay, trace = record(recorder, lambda: mcp.tool(
                    "run_workflow", {"name": "timed_drag_fixture"}))
                samples.write(json.dumps({"name": "mcp-replay", "reply": replay,
                                          "trace": trace}) + "\n")
                assert replay["status"] == "succeeded", replay
                verify_success(fixture, trace, center(row), center(slot),
                               replay["steps"][0]["input_timing"],
                               replay["steps"][0]["input_progress"])
            mcp.tool("control_close", {})

            with fixture_session(control, errors) as (fixture, resource):
                run("xdotool", "windowmove", fixture.xid, "60", "220")
                run("xdotool", "windowactivate", "--sync", fixture.xid)
                time.sleep(0.2)
                surface, row, slot = anchors(control, resource, "cli-replay")
                place_pointer(surface)
                replay, trace = record(recorder, lambda: json.loads(run(
                    str(args.aad), "run", "timed_drag_fixture",
                    "--permission", "desktop.input", "--permission", "desktop.observe")))
                samples.write(json.dumps({"name": "cli-replay", "reply": replay,
                                          "trace": trace}) + "\n")
                assert replay["status"] == "succeeded", replay
                timing = replay["step_input_timing"]["drag"]
                verify_success(fixture, trace, center(row), center(slot),
                               timing["input_timing"], timing["input_progress"])

        check("mcp-and-workflow", mcp_entries)

        control.call("close")

        summary = {"passed": sum(entry["status"] == "passed" for entry in checks),
                   "failed": sum(entry["status"] == "failed" for entry in checks),
                   "checks": checks, "display": display,
                   "speed_plans": {str(speed): plan for speed, plan in plans.items()}}
        (args.output / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
        print(json.dumps(summary, indent=2))
        if summary["failed"]:
            raise SystemExit(1)


if __name__ == "__main__":
    if len(sys.argv) >= 3 and sys.argv[1] == "--occluder":
        occluder_mode(*(int(value) for value in sys.argv[2:6]))
    else:
        try:
            main()
        except Exception as error:
            output = Path(sys.argv[3])
            output.mkdir(parents=True, exist_ok=True)
            (output / "summary.json").write_text(json.dumps(
                {"failure": str(error), "traceback": traceback.format_exc()}, indent=2) + "\n")
            raise
