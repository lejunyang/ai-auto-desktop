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
import math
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
CLIENT_SIZE = (680, 400)
SEED = 42
BUTTON1_MASK = 1 << 8
HERE = Path(__file__).resolve().parent
ORIGINAL_FIXTURE = HERE / "verify-x11-decorated-input.py"
LOCK = "/tmp/aad-study-gui.lock"


def readline_bounded(stream, timeout, description):
    """Read one line from a pipe, failing instead of blocking forever."""
    if not select.select([stream], [], [], timeout)[0]:
        raise AssertionError(f"timed out: {description}")
    line = stream.readline()
    if not line:
        raise AssertionError(f"closed: {description}")
    return line


def wait_for(read, predicate, description, timeout=5):
    """Poll ``read`` until ``predicate`` accepts a state.

    The state is read before the predicate runs; the previous inline walrus
    form evaluated the predicate first and raised UnboundLocalError.
    """
    def poll():
        value = read()
        return value if predicate(value) else None
    return until(poll, description, timeout)


class Fixture:
    """The unchanged decorated-input drag fixture, driven over stdin/stdout."""

    def __init__(self, child, xid):
        self.child = child
        self.xid = xid
        self.app = {"provider": PROVIDER}

    def command(self, line):
        self.child.stdin.write((line + "\n").encode())
        self.child.stdin.flush()
        return json.loads(readline_bounded(self.child.stdout, 5, f"fixture {line.split()[0]}"))

    def read(self):
        return self.command("read")

    def report_xid(self):
        """Ask the fixture for its real Gdk client XID, not a title search."""
        xid = self.command("xid").get("xid")
        return str(xid) if xid is not None else None

    def move(self, x, y):
        """Ask the fixture to move its own GTK window to a new position.

        ``xdotool windowmove`` moves the reparented client, which xfwm4 can
        leave at the saved frame position (#2983), so the fixture moves itself.
        The caller still proves the shift through X11 and AT-SPI reads.
        """
        return self.command(f"move {int(x)} {int(y)}")

    def wait(self, predicate, description, timeout=5):
        return wait_for(self.read, predicate, description, timeout)


class DragControl(Control):
    """A human drag can spend longer than the 3 s default control timeout."""

    def request(self, method, sample=None, timeout=15000, **arguments):
        return super().request(method, sample, timeout=timeout, **arguments)


def active_window():
    result = subprocess.run(["xdotool", "getactivewindow"],
                            capture_output=True, text=True)
    return result.stdout.strip() if result.returncode == 0 else None


def activate(xid, timeout=5):
    """Raise and focus a window, bounding the wait for the WM to confirm it.

    ``xdotool windowactivate --sync`` waits for a manager-confirmed transition
    and can spend its whole process timeout when the window is already active
    or xfwm4 ignores a request sent right after a move. Short-circuit an already
    active window, bound the ``--sync`` call, then poll for the activation.
    """
    if active_window() == xid:
        return
    try:
        subprocess.run(["xdotool", "windowactivate", "--sync", xid],
                       timeout=timeout, check=True)
        return
    except (subprocess.TimeoutExpired, subprocess.CalledProcessError):
        pass
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if active_window() == xid:
            return
        time.sleep(0.05)
    raise AssertionError(f"window {xid} did not become active")


def raise_window(xid):
    """Put a moved window back on top without depending on WM focus.

    Pointer events reach the window under the cursor, so a replay only needs the
    fixture stacked after ``windowmove``. ``windowactivate --sync`` can stall
    when xfwm4 declines a focus request for an already-mapped GTK window, so
    raise and focus best-effort and let the drag assertions judge the window.
    """
    subprocess.run(["xdotool", "windowraise", xid], timeout=5)
    subprocess.run(["xdotool", "windowfocus", xid], timeout=5)


@contextmanager
def fixture_session(control, errors, obstructed=False, second_dnd=None):
    """Start one original-sample fixture at a fixed position and stop it after."""
    with process([sys.executable, str(ORIGINAL_FIXTURE), "--drag-fixture", "default",
                  "both", str(int(obstructed)), second_dnd or ""],
                 stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=errors,
                 bufsize=0) as child:
        fixture = Fixture(child, None)
        # The fixture reports its real Gdk client XID; a PID/title search can
        # race the 10x10 GDK leader window during startup (#2983). Prove the
        # reported window is the fixture's full client before moving it.
        xid = until(fixture.report_xid, "drag window xid")
        fixture.xid = xid
        assert_window_identity(window_identity(xid), child.pid, TITLE, CLIENT_SIZE)
        # A fixed client position keeps the seeded plan reproducible across
        # the repeated samples.
        run("xdotool", "windowmove", xid, "40", "80")
        activate(xid)
        time.sleep(0.2)
        resource = until(lambda: next(
            (row for row in control.call("targets", provider=PROVIDER)["resources"]
             if row["metadata"].get("process_id") == child.pid), None), "GTK resource")
        # The AT-SPI surface and the X11 client must describe the same rectangle,
        # so the observed anchors belong to the window we move and prove.
        def surface_matches():
            try:
                surface = anchors(control, resource["resource_id"], "identity")[0]
                assert_surface_matches_window(x11_geometry(xid), surface["bounds"])
            except AssertionError:
                return None
            return surface

        until(surface_matches, "AT-SPI surface matches the X11 client")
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


def x11_geometry(xid):
    """Read the window's absolute geometry from the X server, not AT-SPI."""
    text = run("xwininfo", "-id", str(xid))

    def number(label):
        match = re.search(label + r":\s*(-?\d+)", text)
        assert match, text
        return int(match.group(1))

    return {"x": number("Absolute upper-left X"),
            "y": number("Absolute upper-left Y"),
            "width": number("Width"),
            "height": number("Height")}


def bounds_delta(before, after):
    return after["x"] - before["x"], after["y"] - before["y"]


def window_identity(xid):
    """The X server's own view of the fixture-reported Gdk client window."""
    geometry = x11_geometry(xid)
    text = run("xprop", "-id", str(xid), "_NET_WM_PID", "WM_NAME")
    pid = re.search(r"_NET_WM_PID\(CARDINAL\) = (\d+)", text)
    name = re.search(r'WM_NAME\([^)]*\) = "(.*)"', text)
    return {"xid": int(xid), "pid": int(pid.group(1)) if pid else None,
            "name": name.group(1) if name else None, **geometry}


def assert_window_identity(identity, pid, title, size):
    """Reject a helper/leader window that happens to share the process.

    ``xdotool search --pid --name`` can return the 10x10 GDK leader window
    during startup, and moving that window never moves the drag fixture
    (#2983). The fixture reports its real Gdk client XID; these checks prove
    the reported window belongs to the fixture and is the full client.
    """
    assert identity["pid"] == pid, ("the reported XID belongs to another process",
                                    identity, pid)
    assert identity["name"] == title, ("the reported XID is not the drag window",
                                       identity, title)
    assert (identity["width"], identity["height"]) == tuple(size), (
        "the reported XID is a helper window, not the client", identity, size)


def assert_surface_matches_window(window, surface):
    """The AT-SPI surface must be the same rectangle as the X11 client."""
    actual = (surface["x"], surface["y"], surface["width"], surface["height"])
    expected = (window["x"], window["y"], window["width"], window["height"])
    assert actual == expected, ("the AT-SPI surface does not match the X11 client",
                                actual, expected)


def assert_endpoints_follow_window(saved, moved):
    """The window moved and both endpoints shifted by exactly that offset.

    A replay that silently stays at the saved position still hits the centres
    computed from its own observation, so compare against the geometry captured
    when the workflow was saved (#2983).
    """
    delta = bounds_delta(saved["window"], moved["window"])
    assert delta != (0, 0), ("the window did not move", saved["window"], moved["window"])
    for name in ("row", "slot"):
        assert (moved[name]["width"], moved[name]["height"]) == \
               (saved[name]["width"], saved[name]["height"]), (
            f"the {name} changed size", saved[name], moved[name])
        assert bounds_delta(saved[name], moved[name]) == delta, (
            f"the {name} did not shift with the window",
            saved[name], moved[name], delta)
    return delta


def geometry_snapshot(fixture, control, resource, sample):
    """One X11 window read plus one fresh AT-SPI observation of the endpoints."""
    surface, row, slot = anchors(control, resource, sample)
    window = x11_geometry(fixture.xid)
    assert_surface_matches_window(window, surface["bounds"])
    return {"window": window,
            "surface": surface["bounds"],
            "row": row["bounds"],
            "slot": slot["bounds"],
            "nodes": {"surface": surface, "row": row, "slot": slot}}


def move_window(fixture, x, y, timeout=5):
    """Move the fixture and wait until the X server reports a new origin."""
    before = x11_geometry(fixture.xid)
    fixture.move(x, y)
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        after = x11_geometry(fixture.xid)
        if (after["x"], after["y"]) != (before["x"], before["y"]):
            return before, after
        time.sleep(0.02)
    raise AssertionError(f"window did not move from {before}: {x11_geometry(fixture.xid)}")


def prepare_moved_replay(fixture, control, resource, sample, saved, x, y, timeout=5):
    """Move the window and prove both anchors moved with it.

    The saved geometry comes from the inline run that wrote the workflow. A
    replay that stays where it was saved used to pass the centre checks, so the
    window must differ from the saved origin and the source and destination
    must shift by that same offset.
    """
    before = geometry_snapshot(fixture, control, resource, sample + "-before")
    x11_before, x11_after = move_window(fixture, x, y, timeout)
    raise_window(fixture.xid)
    deadline = time.monotonic() + timeout
    while True:
        try:
            after = geometry_snapshot(fixture, control, resource, sample + "-after")
            delta = assert_endpoints_follow_window(saved, after)
            assert_endpoints_follow_window(before, after)
        except AssertionError:
            if time.monotonic() >= deadline:
                raise
            time.sleep(0.1)
            continue
        geometry = {"saved": {key: saved[key] for key in ("window", "surface", "row", "slot")},
                    "before": {key: before[key] for key in ("window", "surface", "row", "slot")},
                    "after": {key: after[key] for key in ("window", "surface", "row", "slot")},
                    "x11": {"before": x11_before, "after": x11_after},
                    "delta": {"x": delta[0], "y": delta[1]}}
        return {"nodes": after["nodes"], "geometry": geometry}


def stop_control(control):
    """Stop the acting server so its OS-level input lease is released.

    The matrix acts through one long-lived ``aad control serve`` session, which
    keeps the ``desktop-input`` flock until the server stops. ``Operation::Close``
    would also stop it, but closing is terminal; the CLI/MCP/native checks only
    need a read-only observer afterwards, so terminate and let ``main`` start a
    fresh server. The lock is an ``flock``, so process exit frees it.
    """
    if control.child.poll() is None:
        control.child.terminate()
        try:
            control.child.wait(timeout=3)
        except subprocess.TimeoutExpired:
            control.child.kill()
            control.child.wait()


def contains(bounds, point):
    x, y = point
    return (bounds["x"] <= x < bounds["x"] + bounds["width"]
            and bounds["y"] <= y < bounds["y"] + bounds["height"])


def fraction(bounds, point):
    return {"fx": (point[0] - bounds["x"]) / bounds["width"],
            "fy": (point[1] - bounds["y"]) / bounds["height"]}


def curve_points(start, end, steps=12):
    """The original explicit-path cubic, sampled once per waypoint."""
    controls = [start[1], start[1] - 120, end[1] - 120, end[1]]
    points = []
    for step in range(1, steps + 1):
        t = step / steps
        s = t**3 * (10 + t * (-15 + 6 * t))
        y = sum(math.comb(3, i) * (1 - s)**(3 - i) * s**i * p
                for i, p in enumerate(controls))
        points.append((round(start[0] + s * (end[0] - start[0])), round(y)))
    return points


def straight_action(surface, row, slot):
    """The old straight dispatch: source surface, destination slot node."""
    return {"type": "drag", "to": slot["target"],
            "fraction": fraction(surface["bounds"], center(row)),
            "to_fraction": {"fx": 0.5, "fy": 0.5}}


def curve_action(surface, row, slot):
    """The original failing sample: 12 explicit waypoints, default GTK icon."""
    start, end = center(row), center(slot)
    points = curve_points(start, end)
    action = {"type": "drag", "to": surface["target"],
              "fraction": fraction(surface["bounds"], start),
              "to_fraction": fraction(surface["bounds"], end),
              "path": [{"target": surface["target"],
                        "fraction": fraction(surface["bounds"], point)}
                       for point in points[:-1]]}
    return action, points


def distinct_action(surface, row, slot):
    """A path whose source differs from the release target (the original refusal)."""
    return {"type": "drag", "to": slot["target"],
            "fraction": fraction(surface["bounds"], center(row)),
            "to_fraction": fraction(surface["bounds"], center(slot)),
            "path": [{"target": row["target"], "fraction": {"fx": 0.75, "fy": 0.5}}]}


def human_action(row, slot, speed):
    """Two independently observed endpoints; each fraction is inside its node."""
    return {"type": "drag", "to": slot["target"],
            "fraction": {"fx": 0.5, "fy": 0.5},
            "to_fraction": {"fx": 0.5, "fy": 0.5},
            "input_timing": {"seed": SEED, "speed": speed}}


def drag_action(surface, row, slot, speed=None):
    """Human drag with the surface as the source (kept for the cover samples)."""
    action = straight_action(surface, row, slot)
    if speed is not None:
        action["input_timing"] = {"seed": SEED, "speed": speed}
    return action


def native_workflow(pid):
    """A real native ``desktop.linux_atspi.drag@1`` workflow for one fixture.

    The source row and the destination slot are resolved from one fresh
    snapshot and passed to the provider as independent targets, which is the
    D3 contract the control/MCP samples also exercise.
    """
    def find(step_id, name):
        return {"id": step_id, "type": "action", "uses": f"{PROVIDER}.find@1",
                "with": {"snapshot_id": "${{ steps.capture.output.snapshot_id }}",
                         "revision": "${{ steps.capture.output.revision }}",
                         "locator": {"name": name}},
                "effect": {"class": "read_only"},
                "risk": {"category": "observe", "level": "low"},
                "timeout": "5s", "retry": {"max_attempts": 1}}

    return {
        "apiVersion": "ai-auto-desktop.dev/v1alpha1",
        "kind": "Workflow",
        "metadata": {"name": "timed-drag-native", "version": "0.1.0"},
        "requires": {
            "platforms": ["linux"],
            "permissions": ["desktop.observe", "desktop.input"],
            "capabilities": [{"name": PROVIDER, "version": "^0.1.0"}],
        },
        "budgets": {"max_duration": "30s", "max_executed_steps": 4},
        "policy": {"allowed_risk": {"categories": ["observe", "modify"],
                                    "max_level": "high"}},
        "outputs": {"drag": {"value": "${{ steps.drag.output }}"}},
        "steps": [
            {"id": "capture", "type": "action", "uses": f"{PROVIDER}.snapshot@1",
             "with": {"application": {"process_id": pid}},
             "effect": {"class": "read_only"},
             "risk": {"category": "observe", "level": "low"},
             "timeout": "5s", "retry": {"max_attempts": 1}},
            find("row", ROW),
            find("slot", SLOT),
            {"id": "drag", "type": "action", "uses": f"{PROVIDER}.drag@1",
             "with": {"target": "${{ steps.row.output.target }}",
                      "locator": {"name": ROW},
                      "to": "${{ steps.slot.output.target }}",
                      "to_locator": {"name": SLOT},
                      "fraction": {"fx": 0.5, "fy": 0.5},
                      "to_fraction": {"fx": 0.5, "fy": 0.5},
                      "input_timing": {"seed": SEED, "speed": 1}},
             "effect": {"class": "non_idempotent"},
             "risk": {"category": "modify", "level": "high"},
             "timeout": "20s", "retry": {"max_attempts": 1}},
        ],
    }


def place_pointer(surface):
    """Put the pointer at one fixed client point so each plan is reproducible."""
    bounds = surface["bounds"]
    point = (bounds["x"] + 30, bounds["y"] + 30)
    run("xdotool", "mousemove", str(point[0]), str(point[1]))
    time.sleep(0.1)
    return point


def record(recorder, perform, continuous=False, settle=None):
    """Run one action under XRecord and return its reply and timestamped trace.

    The recorder lives in the shared ``process`` manager, so a rejection that
    raises before any press still ends within a bounded time instead of
    waiting forever for a release that will never arrive.
    """
    argv = [str(recorder)] + (["--continuous"] if continuous else [])
    with recorder_session(argv) as observer:
        reply = perform()
        if settle is not None:
            observer.settle(quiet=settle)
        return reply, observer.finish()


def run_json(*argv):
    """Run a CLI command that prints one JSON value and surface its refusal.

    ``aad do`` prints its error object to stdout and exits non-zero, so a plain
    ``check_output`` would abort the whole matrix with an opaque traceback.
    """
    completed = subprocess.run(argv, text=True, capture_output=True, timeout=20)
    assert completed.returncode == 0, (
        completed.returncode, completed.stdout.strip(), completed.stderr.strip())
    return json.loads(completed.stdout)


@contextmanager
def recorder_session(argv, ready_timeout=5):
    """Start the XRecord reader under bounded process management."""
    with process(argv, stdout=subprocess.PIPE, bufsize=0) as child:
        recorder = Recorder(child)
        recorder.wait_ready(ready_timeout)
        yield recorder


class Recorder:
    """Read the XRecord stream from a managed child; never owns its process.

    Reads raw bytes and keeps its own line buffer. A buffered text stream can
    pull several lines from the pipe on one ``readline`` and leave the rest in
    user space, so a batch of moves plus the press looks quiet to ``select``
    and the press is stranded (#2975). Consuming the line buffer before waiting
    on the descriptor avoids that.
    """

    def __init__(self, child):
        self.child = child
        self.fd = child.stdout.fileno()
        self.buffer = b""
        self.pending = []
        self.events = []
        self.seen = 0
        self.closed = False

    def _fill(self):
        """Move every complete line out of the byte buffer into ``pending``."""
        while b"\n" in self.buffer:
            line, self.buffer = self.buffer.split(b"\n", 1)
            line = line.strip()
            if line:
                self.pending.append(line)

    def _consume(self):
        """Append all buffered lines to ``events``; return how many were added."""
        self._fill()
        count = 0
        while self.pending:
            self.events.append(tuple(map(int, self.pending.pop(0).split())))
            count += 1
        return count

    def _pull(self, timeout):
        """Wait up to ``timeout`` and append any new bytes to the buffer."""
        if self.closed or not select.select([self.fd], [], [], timeout)[0]:
            return False
        chunk = os.read(self.fd, 65536)
        if not chunk:
            self.closed = True
            return False
        self.buffer += chunk
        return True

    def _pump(self, timeout):
        # Consume already-buffered complete lines before waiting on the fd.
        if self._consume():
            return True
        if not self._pull(timeout):
            return False
        return self._consume() > 0

    def _next_line(self, timeout, description):
        deadline = time.monotonic() + timeout
        while True:
            self._fill()
            if self.pending:
                return self.pending.pop(0)
            if self.closed:
                raise AssertionError(f"closed: {description}")
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise AssertionError(f"timed out: {description}")
            self._pull(remaining)

    def wait_ready(self, timeout):
        line = self._next_line(timeout, "XRecord setup")
        assert line == b"ready", f"XRecord setup failed: {line!r}"

    def wait(self, predicate, description, timeout=8):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            self._pump(0.02)
            # A single flush can deliver several events; scan every new one so
            # a press behind trailing motion is still matched.
            while self.seen < len(self.events):
                event = self.events[self.seen]
                self.seen += 1
                if predicate(event):
                    return event
        raise AssertionError(f"timed out: {description}")

    def settle(self, quiet=0.3, timeout=3):
        """Keep reading until the stream has been quiet for ``quiet`` seconds."""
        deadline = time.monotonic() + timeout
        quiet_since = time.monotonic()
        while time.monotonic() < deadline:
            if self._pump(0.02):
                quiet_since = time.monotonic()
            elif time.monotonic() - quiet_since >= quiet:
                break
        return self.events

    def _drain(self):
        """Read whatever the dead child left in the pipe without blocking."""
        while True:
            try:
                chunk = os.read(self.fd, 65536)
            except OSError:
                break
            if not chunk:
                break
            self.buffer += chunk
        self._consume()

    def finish(self, timeout=2, quiet=0.2):
        """Drain, then stop the reader within a bounded time."""
        deadline = time.monotonic() + timeout
        quiet_since = time.monotonic()
        while time.monotonic() < deadline and not self.closed:
            if self._pump(0.02):
                quiet_since = time.monotonic()
            elif self.child.poll() is not None or \
                    time.monotonic() - quiet_since >= quiet:
                break
        if self.child.poll() is None:
            self.child.terminate()
            try:
                self.child.wait(timeout=2)
            except subprocess.TimeoutExpired:
                self.child.kill()
                self.child.wait()
        self._drain()
        self.closed = True
        return self.events


def elapsed_ms(first, second):
    """Difference between two X server timestamps that wrap at 2**32 ms."""
    return (second - first) % (2**32)


def after_anchor(time, anchor):
    """True when a server timestamp is strictly after ``anchor`` (wrap-aware)."""
    return ((time - anchor + 2**31) % (2**32)) - 2**31 > 0


def reply_time(recorder):
    """Sample the X server clock right after a reply.

    The helper forces the server to process its input before it answers, so
    every event it dispatched has an earlier server time. Anything later than
    this anchor was sent after the action had already returned.
    """
    return int(run(str(recorder), "--time"))


def phases(trace):
    """Split the trace at the real press and release instead of by mask alone."""
    downs = [(index, event) for index, event in enumerate(trace)
             if event[0] == 4 and event[3] == 1]
    ups = [(index, event) for index, event in enumerate(trace)
           if event[0] == 5 and event[3] == 1]
    return downs, ups


def event_points(trace):
    """The actual X11 press and release points, for the raw sample record."""
    downs, ups = phases(trace)
    return {"press": list(downs[0][1][1:3]) if downs else None,
            "release": list(ups[0][1][1:3]) if ups else None}


def assert_old_path_events(trace, source, destination, expected=None, moves=12):
    """Straight or explicit-path dispatch: one press, one release, N waypoints."""
    downs, ups = phases(trace)
    assert len(downs) == 1 and len(ups) == 1, trace
    (down_index, down), (up_index, up) = downs[0], ups[0]
    assert down_index < up_index, trace
    assert down[1:3] == source, (down, source)
    assert up[1:3] == destination, (up, destination)
    carry = [event for index, event in enumerate(trace)
             if down_index < index < up_index and event[0] == 6]
    assert len(carry) == moves, (len(carry), moves, carry)
    assert carry[-1][1:3] == destination, (carry[-1:], destination)
    if expected is not None:
        actual = [event[1:3] for event in carry]
        assert actual == expected, (actual, expected)
    assert not [event for index, event in enumerate(trace) if index > up_index], \
        "input after the release"


def assert_success_events(trace, source, destination, receipt, progress):
    """The real X11 stream must match the dispatched plan and its timing.

    The counts come from the actual MotionNotify stream, so a helper that drops
    moves or returns before moving fails here. The X server timestamps prove
    the approach, hold and carry took measurable time, and the revalidation
    latency reported in the progress receipt is subtracted before comparing.
    """
    assert progress is not None, "human timing needs a progress receipt"
    assert receipt["seed"] == SEED and receipt["planner_version"] == 1, receipt
    downs, ups = phases(trace)
    assert len(downs) == 1 and len(ups) == 1, trace
    (down_index, down), (up_index, up) = downs[0], ups[0]
    assert down_index < up_index, trace
    assert down[1:3] == source, (down, source)
    assert up[1:3] == destination, (up, destination)
    approach = [event for index, event in enumerate(trace)
                if index < down_index and event[0] == 6]
    carry = [event for index, event in enumerate(trace)
             if down_index < index < up_index and event[0] == 6]
    after = [event for index, event in enumerate(trace) if index > up_index]
    assert not after, ("input after the release", after)
    assert len(approach) == receipt["approach_moves"], \
        (len(approach), receipt["approach_moves"], approach)
    assert len(carry) == receipt["carry_moves"], (len(carry), receipt["carry_moves"], carry)
    assert carry and carry[-1][1:3] == destination, (carry[-1:], destination)
    # The held carry leaves the straight line before returning to the end.
    assert any(abs(event[2] - source[1]) >= 2 for event in carry), carry
    # Server timestamps: the phases really took the planned time. The measured
    # AT-SPI revalidation is subtracted, the rest is scheduler tolerance.
    if approach:
        span = elapsed_ms(approach[0][5], down[5]) - progress["press_check_ms"]
        expected = receipt["approach_ms"] + receipt["settle_ms"]
        assert span >= expected // 2, ("approach too short", span, expected, approach)
        assert span <= expected + 1500, ("approach too long", span, expected)
    carry_span = elapsed_ms(down[5], up[5]) - progress["release_check_ms"]
    expected_carry = receipt["hold_ms"] + receipt["carry_ms"] + receipt["release_settle_ms"]
    assert carry_span >= expected_carry // 2, ("carry too short", carry_span, expected_carry)
    assert carry_span <= expected_carry + 1500, ("carry too long", carry_span, expected_carry)
    # Movement must be spread over its phase, not dispatched in one instant and
    # padded with a wait. Measure the first-to-last move of each phase against
    # the planned movement time; hold and settle are already counted above.
    if len(approach) >= 2:
        motion = elapsed_ms(approach[0][5], approach[-1][5])
        assert motion >= receipt["approach_ms"] // 3, \
            ("approach motion sent in one instant", motion, receipt["approach_ms"])
        assert motion <= receipt["approach_ms"] + 1500, \
            ("approach motion too slow", motion, receipt["approach_ms"])
    if len(carry) >= 2:
        motion = elapsed_ms(carry[0][5], carry[-1][5])
        assert motion >= receipt["carry_ms"] // 3, \
            ("carry motion sent in one instant", motion, receipt["carry_ms"])
        assert motion <= receipt["carry_ms"] + 1500, \
            ("carry motion too slow", motion, receipt["carry_ms"])
    assert receipt["approach_moves"] + receipt["carry_moves"] + 2 == progress["total"], receipt
    assert progress["delivered"] == progress["total"], progress
    assert progress["moves"] == receipt["approach_moves"] + receipt["carry_moves"], progress
    assert progress["down_attempted"] and progress["up_confirmed"], progress
    assert progress["released"] and progress["cleanup_motion"] is False, progress


def assert_interrupted_events(trace, destination, expect_down, progress, reply_anchor=None):
    """A refused drag must release where it stopped and then stay silent."""
    if reply_anchor is not None:
        late = [event for event in trace if after_anchor(event[5], reply_anchor)]
        assert not late, ("input after the reply", late)
    downs, ups = phases(trace)
    assert len(downs) == (1 if expect_down else 0), trace
    if not expect_down:
        assert not ups, trace
        if progress is not None:
            assert progress.get("down_attempted") is False, progress
        return
    assert len(ups) == 1, trace
    (down_index, down), (up_index, up) = downs[0], ups[0]
    assert down_index < up_index, trace
    carry = [event for index, event in enumerate(trace)
             if down_index < index < up_index and event[0] == 6]
    last_held = carry[-1] if carry else down
    assert up[1:3] == last_held[1:3], ("released away from the last held point", up, last_held)
    assert up[1:3] != destination, (up, destination)
    after = [event for index, event in enumerate(trace) if index > up_index]
    assert not after, ("input after the release", after)
    assert progress is not None, "an interrupted drag must report progress"
    assert progress["down_attempted"] is True, progress
    assert progress["released"] is True, progress
    assert progress["cleanup_motion"] is False, progress


def verify_success(fixture, trace, source, destination, receipt=None, progress=None,
                   expected=None):
    state = fixture.wait(lambda value: value["placements"] == 1, "one placement")
    assert state == {"drops": 1, "placements": 1, "source": 0, "destination": True}, state
    if receipt is None:
        assert_old_path_events(trace, source, destination, expected)
    else:
        assert_success_events(trace, source, destination, receipt, progress)
    return state


def verify_interrupted(fixture, response, trace, destination, expect_down, reply_anchor=None):
    assert response["effect"] in ("unknown", "not_applied") and response.get("error"), response
    details = (response.get("error") or {}).get("details") or {}
    assert_interrupted_events(trace, destination, expect_down,
                              details.get("input_progress"), reply_anchor)
    time.sleep(0.2)
    state = fixture.read()
    assert state["drops"] == 0 and state["placements"] == 0 and state["source"] == 1, state
    return state


def backend_of(data):
    """The control act data nests the native result under ``backend_result``."""
    backend = data["backend_result"]
    return backend["input_timing"], backend["input"]["input_progress"]


def trace_spans(trace):
    """Approach and held *motion* spans from the X server timestamps.

    These measure the first-to-last move of each phase, so a fast plan that
    still waits before the press cannot look slower than it moved.
    """
    downs, _ = phases(trace)
    down_index, _ = downs[0]
    approach = [event for index, event in enumerate(trace)
                if index < down_index and event[0] == 6]
    ups = [(index, event) for index, event in enumerate(trace)
           if index > down_index and event[0] == 5 and event[3] == 1]
    up_index, _ = ups[0]
    carry = [event for index, event in enumerate(trace)
             if down_index < index < up_index and event[0] == 6]
    approach_ms = elapsed_ms(approach[0][5], approach[-1][5]) if len(approach) >= 2 else 0
    carry_ms = elapsed_ms(carry[0][5], carry[-1][5]) if len(carry) >= 2 else 0
    return approach_ms, carry_ms


def carry_points(trace):
    downs, ups = phases(trace)
    down_index, _ = downs[0]
    up_index, _ = ups[0]
    return [event[1:3] for event in trace[down_index + 1:up_index] if event[0] == 6]


def matrix(control, errors, recorder, samples, sample_count):
    """Default straight, the explicit default-icon curve, then two human speeds.

    ``default`` and ``curve`` exercise the old straight and explicit-path
    dispatch under the unchanged GTK icon (D1). The human groups anchor the
    source row and the destination slot independently (D3), so no sample ever
    passes the whole surface as the source.
    """
    cases = ([("default", None, "straight")] * sample_count
             + [("curve", None, "curve")] * sample_count
             + [(f"speed-{int(speed)}", speed, "human") for speed in (1.0, 2.0)
                for _ in range(sample_count)])
    plans = {1.0: [], 2.0: []}
    recorded = {1.0: [], 2.0: []}
    baseline = {}
    checks = []

    def check(name, verify):
        try:
            verify()
        except AssertionError as error:
            checks.append({"name": name, "status": "failed", "failure": str(error)})
        else:
            checks.append({"name": name, "status": "passed"})

    for index, (label, speed, kind) in enumerate(cases):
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
                if kind == "straight":
                    action, target = straight_action(surface, row, slot), surface["target"]
                elif kind == "curve":
                    action, points = curve_action(surface, row, slot)
                    target = surface["target"]
                else:
                    action, target = human_action(row, slot, speed), row["target"]
                data, trace = record(recorder, lambda: control.call(
                    "act", name, target=target, action=action))
                samples.write(json.dumps({"name": name, "action": action,
                                          "reply": data, "trace": trace}) + "\n")
                if kind == "straight":
                    verify_success(fixture, trace, center(row), center(slot))
                elif kind == "curve":
                    verify_success(fixture, trace, center(row), center(slot), expected=points)
                else:
                    receipt, progress = backend_of(data)
                    plans[speed].append(receipt)
                    recorded[speed].append(trace)
                    verify_success(fixture, trace, center(row), center(slot),
                                   receipt, progress)

        check(name, sample)

    def determinism():
        for speed, repeated in plans.items():
            assert len(repeated) == sample_count, (speed, len(repeated), sample_count)
            assert all(p == repeated[0] for p in repeated), (speed, repeated)
        # The seed must reproduce the held path itself, not only the receipt.
        for speed, traces in recorded.items():
            paths = [carry_points(trace) for trace in traces]
            assert len(paths) == sample_count, (speed, len(paths), sample_count)
            assert all(path == paths[0] for path in paths), (speed, paths)

    check("seed-determinism", determinism)

    def ordering():
        # Planned durations and the spans the server actually measured must
        # both shrink at speed 2; the receipt alone cannot prove the dispatch.
        assert plans[1.0] and plans[2.0], ("a speed group produced no sample", plans)
        for field in ("carry_ms", "approach_ms"):
            assert statistics.median(p[field] for p in plans[2.0]) < \
                   statistics.median(p[field] for p in plans[1.0]), (field, plans)
        assert recorded[1.0] and recorded[2.0], ("a speed group recorded no trace", recorded)
        for index in (0, 1):
            fast = statistics.median(trace_spans(trace)[index] for trace in recorded[2.0])
            slow = statistics.median(trace_spans(trace)[index] for trace in recorded[1.0])
            assert fast < slow, ("actual span did not scale", index, fast, slow)

    check("speed-ordering", ordering)

    def distinct():
        with fixture_session(control, errors) as (fixture, resource):
            surface, row, slot = anchors(control, resource, "distinct")
            place_pointer(surface)
            action = distinct_action(surface, row, slot)
            # The original refusal must send no input at all, so the trace has
            # no press and no release.
            response, trace = record(recorder, lambda: control.read(control.request(
                "act", "distinct", target=row["target"], action=action), "distinct"))
            samples.write(json.dumps({"name": "distinct", "action": action,
                                      "reply": response, "trace": trace}) + "\n")
            assert response["effect"] == "not_applied", response
            assert (response.get("error") or {}).get("code") == "CONTROL.INVALID_REQUEST", response
            downs, ups = phases(trace)
            assert not downs and not ups, ("refused path dispatched input", trace)
            time.sleep(0.2)
            state = fixture.read()
            assert state["drops"] == 0 and state["placements"] == 0, state

    check("distinct-endpoints", distinct)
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


def probe():
    """Headless checks for the pipe polling and managed recorder lifecycle."""
    import threading

    def pipe():
        read_fd, write_fd = os.pipe()
        return os.fdopen(read_fd, "r"), os.fdopen(write_fd, "w")

    reader, writer = pipe()
    writer.write("not ready\nready\n")
    writer.flush()
    assert readline_bounded(reader, 1, "ready") == "not ready\n"
    states = iter([{"placements": 0}, {"placements": 1}])
    assert wait_for(lambda: next(states), lambda value: value["placements"] == 1,
                    "placement", 1) == {"placements": 1}
    reader.close()
    writer.close()

    reader, writer = pipe()
    threading.Timer(0.2, lambda: (writer.write("ready\n"), writer.flush())).start()
    assert readline_bounded(reader, 2, "delayed ready") == "ready\n"
    reader.close()
    writer.close()

    reader, writer = pipe()
    try:
        readline_bounded(reader, 0.2, "silent ready")
    except AssertionError:
        pass
    else:
        raise AssertionError("a silent pipe must time out")
    reader.close()
    writer.close()

    start = time.monotonic()
    try:
        with recorder_session([sys.executable, "-c",
                               "import time; print('ready', flush=True); time.sleep(60)"],
                              ready_timeout=2):
            raise AssertionError("pre-press rejection")
    except AssertionError as error:
        assert str(error) == "pre-press rejection", error
    assert time.monotonic() - start < 5, "recorder cleanup was not bounded"

    start = time.monotonic()
    try:
        with recorder_session([sys.executable, "-c", "import time; time.sleep(60)"],
                              ready_timeout=0.3):
            raise AssertionError("unreachable")
    except AssertionError as error:
        assert "XRecord setup" in str(error), error
    assert time.monotonic() - start < 5, "ready timeout was not bounded"

    # One flush can deliver moves and then the press. The old text-buffered
    # reader pulled the whole batch into user space, so select saw a quiet fd
    # and the press was stranded (#2975). wait() must still match it.
    batch = ("import sys,time;"
             "sys.stdout.write('ready\\n');"
             "sys.stdout.write('6 10 10 0 0 10\\n6 20 10 0 0 20\\n4 30 10 1 0 30\\n');"
             "sys.stdout.flush();time.sleep(60)")
    with recorder_session([sys.executable, "-c", batch], ready_timeout=2) as observer:
        press = observer.wait(lambda event: event[0] == 4, "batched press", timeout=2)
        assert press[1:3] == (30, 10), press

    # A later chunk after the batch must be read as well.
    split = ("import sys,time;"
             "sys.stdout.write('ready\\n6 10 10 0 0 10\\n');"
             "sys.stdout.flush();time.sleep(0.2);"
             "sys.stdout.write('4 30 10 1 0 30\\n');"
             "sys.stdout.flush();time.sleep(60)")
    with recorder_session([sys.executable, "-c", split], ready_timeout=2) as observer:
        press = observer.wait(lambda event: event[0] == 4, "split press", timeout=3)
        assert press[1:3] == (30, 10), press

    def rejects(verify, label):
        try:
            verify()
        except AssertionError:
            return
        raise AssertionError(f"{label} was accepted")

    source, destination = (100, 100), (300, 100)
    receipt = {"planner_version": 1, "seed": SEED, "approach_moves": 3, "carry_moves": 3,
               "approach_ms": 40, "settle_ms": 20, "hold_ms": 30, "carry_ms": 90,
               "release_settle_ms": 10}
    progress = {"press_check_ms": 0, "release_check_ms": 0, "total": 8, "delivered": 8,
                "moves": 6, "down_attempted": True, "up_confirmed": True,
                "released": True, "cleanup_motion": False}
    good = [(6, 90, 100, 0, 0, 0), (6, 95, 100, 0, 0, 20), (6, 100, 100, 0, 0, 40),
            (4, 100, 100, 1, 0, 60), (6, 150, 90, 0, BUTTON1_MASK, 90),
            (6, 200, 80, 0, BUTTON1_MASK, 120), (6, 300, 100, 0, BUTTON1_MASK, 150),
            (5, 300, 100, 1, BUTTON1_MASK, 160)]
    assert_success_events(good, source, destination, receipt, progress)
    # The speed/seed ordering compares the server-measured approach and carry
    # spans, so those helpers must split the same real trace. An earlier
    # version kept whole events instead of (index, event) pairs (#2973).
    assert trace_spans(good) == (40, 60), trace_spans(good)
    assert carry_points(good) == [(150, 90), (200, 80), (300, 100)], carry_points(good)
    instant = [event[:5] + (60,) for event in good]
    rejects(lambda: assert_success_events(instant, source, destination, receipt, progress),
            "an instantaneous trace")
    rejects(lambda: assert_success_events(good[:5] + good[6:], source, destination,
                                          receipt, progress), "a dropped carry move")
    rejects(lambda: assert_success_events(good + [(6, 310, 100, 0, 0, 180)],
                                          source, destination, receipt, progress),
            "motion after the release")
    reordered = good[:3] + [good[7], good[3]] + good[4:7]
    rejects(lambda: assert_success_events(reordered, source, destination,
                                          receipt, progress), "a release before the press")
    # Each phase's moves land on one timestamp, then a wait pads the total
    # span. The old total-span checks accepted this (#2973).
    concentrated = ([(6, 90, 100, 0, 0, 0), (6, 95, 100, 0, 0, 0),
                     (6, 100, 100, 0, 0, 0), (4, 100, 100, 1, 0, 60)]
                    + [(6, 150, 90, 0, BUTTON1_MASK, 90),
                       (6, 200, 80, 0, BUTTON1_MASK, 90),
                       (6, 300, 100, 0, BUTTON1_MASK, 90),
                       (5, 300, 100, 1, BUTTON1_MASK, 160)])
    rejects(lambda: assert_success_events(concentrated, source, destination,
                                          receipt, progress),
            "motion sent in one instant then padded with a wait")

    held = [(6, 100, 100, 0, 0, 0), (4, 100, 100, 1, 0, 10),
            (6, 150, 110, 0, BUTTON1_MASK, 40), (6, 200, 120, 0, BUTTON1_MASK, 60),
            (5, 200, 120, 1, BUTTON1_MASK, 70)]
    held_progress = {"down_attempted": True, "released": True, "cleanup_motion": False}
    assert_interrupted_events(held, destination, True, held_progress)
    rejects(lambda: assert_interrupted_events(held[:-1] + [(5, 250, 120, 1, BUTTON1_MASK, 70)],
                                              destination, True, held_progress),
            "a release away from the last held point")
    rejects(lambda: assert_interrupted_events(held + [(6, 210, 120, 0, 0, 80)],
                                              destination, True, held_progress),
            "motion after the release")
    rejects(lambda: assert_interrupted_events(held + [(4, 210, 120, 1, 0, 80)],
                                              destination, True, held_progress),
            "a second press after the release")
    rejects(lambda: assert_interrupted_events(held, destination, True,
                                              {"down_attempted": True, "released": False,
                                               "cleanup_motion": False}),
            "a drag that never released the button")

    # Cancel before the press: input dispatched before the reply is expected,
    # but anything after the reply boundary must fail (#2974).
    anchor = 1000
    early = [(6, 10, 10, 0, 0, 900), (6, 20, 10, 0, 0, 950)]
    assert_interrupted_events(early, destination, False, None, anchor)
    rejects(lambda: assert_interrupted_events(early + [(6, 30, 10, 0, 0, 1100)],
                                              destination, False, None, anchor),
            "motion after the reply")
    rejects(lambda: assert_interrupted_events(early + [(4, 30, 10, 1, 0, 1100)],
                                              destination, False, None, anchor),
            "a press after the reply")
    rejects(lambda: assert_interrupted_events(early + [(5, 30, 10, 1, 0, 1100)],
                                              destination, False, None, anchor),
            "a release after the reply")
    # The server clock wraps at 2**32 ms; the comparison must follow it.
    wrap_anchor = 2**32 - 5
    assert_interrupted_events([(6, 10, 10, 0, 0, wrap_anchor - 5)], destination,
                              False, None, wrap_anchor)
    rejects(lambda: assert_interrupted_events([(6, 10, 10, 0, 0, 10)], destination,
                                              False, None, wrap_anchor),
            "a post-wrap motion after the reply")

    straight = [(4, 100, 100, 1, 0, 10), (6, 200, 100, 0, BUTTON1_MASK, 20),
                (6, 300, 100, 0, BUTTON1_MASK, 25), (5, 300, 100, 1, BUTTON1_MASK, 30)]
    assert_old_path_events(straight, source, destination, moves=2)
    rejects(lambda: assert_old_path_events(straight, source, destination,
                                           expected=[(200, 100), (290, 100)]),
            "an explicit path that missed its waypoints")

    # A saved replay must prove the window and both anchors really moved.
    # The old centre checks accepted a replay that stayed at the saved origin
    # (#2983).
    saved_geometry = {
        "window": {"x": 5, "y": 29, "width": 680, "height": 400},
        "row": {"x": 50, "y": 198, "width": 136, "height": 56},
        "slot": {"x": 498, "y": 198, "width": 136, "height": 58}}
    moved_geometry = {
        "window": {"x": 145, "y": 209, "width": 680, "height": 400},
        "row": {"x": 190, "y": 378, "width": 136, "height": 56},
        "slot": {"x": 638, "y": 378, "width": 136, "height": 58}}
    assert assert_endpoints_follow_window(saved_geometry, moved_geometry) == (140, 180)
    rejects(lambda: assert_endpoints_follow_window(saved_geometry, saved_geometry),
            "a replay that stayed at the saved position")
    stuck = {"window": moved_geometry["window"],
             "row": saved_geometry["row"], "slot": saved_geometry["slot"]}
    rejects(lambda: assert_endpoints_follow_window(saved_geometry, stuck),
            "a window that moved without its endpoints")
    skewed = {"window": moved_geometry["window"],
              "row": {"x": saved_geometry["row"]["x"] + 140,
                      "y": saved_geometry["row"]["y"] + 179,
                      "width": 136, "height": 56},
              "slot": moved_geometry["slot"]}
    rejects(lambda: assert_endpoints_follow_window(saved_geometry, skewed),
            "a source that shifted by a different offset")
    resized = {"window": moved_geometry["window"],
               "row": {**moved_geometry["row"], "width": 130},
               "slot": moved_geometry["slot"]}
    rejects(lambda: assert_endpoints_follow_window(saved_geometry, resized),
            "a source that changed size")

    # The fixture reports its own XID. A helper window that shares the PID and
    # even the title must be rejected, not moved as if it were the client
    # (#2983). A 10x10 GDK leader window was the observed false positive.
    identity = {"xid": 0x200003, "pid": 4242, "name": TITLE,
                "x": 5, "y": 29, "width": 680, "height": 400}
    assert_window_identity(identity, 4242, TITLE, CLIENT_SIZE)
    rejects(lambda: assert_window_identity({**identity, "width": 10, "height": 10},
                                           4242, TITLE, CLIENT_SIZE),
            "a 10x10 helper window")
    rejects(lambda: assert_window_identity({**identity, "pid": 1},
                                           4242, TITLE, CLIENT_SIZE),
            "a window owned by another process")
    rejects(lambda: assert_window_identity({**identity, "name": "leader"},
                                           4242, TITLE, CLIENT_SIZE),
            "a window with another title")
    assert_surface_matches_window({"x": 45, "y": 109, "width": 680, "height": 400},
                                  {"x": 45, "y": 109, "width": 680, "height": 400})
    rejects(lambda: assert_surface_matches_window(
        {"x": 45, "y": 109, "width": 680, "height": 400},
        {"x": 45, "y": 109, "width": 10, "height": 10}),
        "a surface that is not the client rectangle")
    print(json.dumps({"probe": "passed"}))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("aad", type=Path)
    parser.add_argument("helper", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--sample-count", type=int, default=5)
    parser.add_argument("--only", choices=("all", "mcp-and-workflow"), default="all",
                        help="run the whole matrix or only the moved MCP/CLI replay groups")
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

        full = args.only == "all"

        def full_check(name, verify):
            """Run a check that is part of the full matrix, not the replay-only run."""
            if full:
                check(name, verify)

        stack.enter_context(process(["xfwm4", "--compositor=off"], stdout=errors, stderr=errors))
        until(lambda: re.search("0x[1-9a-f]", run("xprop", "-root", "_NET_SUPPORTING_WM_CHECK")),
              "xfwm4")
        options = {"stdin": subprocess.PIPE, "stdout": subprocess.PIPE,
                   "stderr": errors, "bufsize": 0}
        control = DragControl(stack.enter_context(process(
            [str(args.aad), "control", "serve", "--allow-input", "--provider", PROVIDER], **options)),
            log)

        plans = {}
        if full:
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
                    action=drag_action(surface, row, slot, 1.0)), "ordinary-cover"),
                    continuous=True, settle=0.3)
                samples.write(json.dumps({"name": "ordinary-cover", "reply": response,
                                          "trace": trace}) + "\n")
                verify_interrupted(fixture, response, trace, center(slot), expect_down=True)

        full_check("ordinary-cover", ordinary_cover)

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
                        action=drag_action(surface, row, slot, 1.0)), "cross-cover"),
                        continuous=True, settle=0.3)
                    samples.write(json.dumps({"name": "cross-cover", "reply": response,
                                              "trace": trace}) + "\n")
                    verify_interrupted(fixture, response, trace, destination, expect_down=True)

        full_check("cross-process-cover", cross_cover)

        def second_dnd_cover(position):
            # A second same-client input-capable DND window must not be skipped
            # as feedback (D2); the drag refuses and releases in place. For the
            # target sample the overlay must cover the real release point.
            with fixture_session(control, errors, second_dnd=position) as (fixture, resource):
                surface, row, slot = anchors(control, resource, f"second-dnd-{position}")
                place_pointer(surface)
                response, trace = record(recorder, lambda: control.read(control.request(
                    "act", f"second-dnd-{position}", target=row["target"],
                    action=human_action(row, slot, 1.0)), f"second-dnd-{position}"),
                    continuous=True, settle=0.3)
                samples.write(json.dumps({"name": f"second-dnd-{position}",
                                          "reply": response, "trace": trace}) + "\n")
                state = verify_interrupted(fixture, response, trace, center(slot), expect_down=True)
                rect = state.get("second")
                assert rect, ("the second DND window reported no input region", state)
                if position == "destination":
                    assert contains(rect, center(slot)), \
                        ("the second DND window misses the release point", rect, center(slot))
                else:
                    middle = ((center(row)[0] + center(slot)[0]) // 2,
                              (center(row)[1] + center(slot)[1]) // 2)
                    assert contains(rect, middle), \
                        ("the second DND window misses the held path", rect, middle)

        full_check("second-dnd-over-path", lambda: second_dnd_cover("mid"))
        full_check("second-dnd-over-target", lambda: second_dnd_cover("destination"))

        def cancel(phase):
            with fixture_session(control, errors) as (fixture, resource):
                surface, row, slot = anchors(control, resource, f"cancel-{phase}")
                place_pointer(surface)
                action = drag_action(surface, row, slot, 0.5)
                with recorder_session([str(recorder), "--continuous"]) as observer:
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
                    # Boundary between dispatched input and anything sent once
                    # the action had returned; sampled before more events land.
                    anchor = reply_time(recorder)
                    observer.settle(quiet=0.3)
                    trace = observer.finish()
                samples.write(json.dumps({"name": f"cancel-{phase}", "reply": response,
                                          "trace": trace, "reply_anchor": anchor}) + "\n")
                verify_interrupted(fixture, response, trace, center(slot),
                                   expect_down=(phase == "after-press"), reply_anchor=anchor)

        full_check("cancel-before-press", lambda: cancel("before-press"))
        full_check("cancel-after-press", lambda: cancel("after-press"))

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

        full_check("already-held-button", already_held)

        def recovery():
            with fixture_session(control, errors) as (fixture, resource):
                surface, row, slot = anchors(control, resource, "recovery")
                place_pointer(surface)
                data, trace = record(recorder, lambda: control.call(
                    "act", "recovery", target=row["target"],
                    action=human_action(row, slot, 1.0)))
                samples.write(json.dumps({"name": "recovery", "reply": data,
                                          "trace": trace}) + "\n")
                receipt, progress = backend_of(data)
                verify_success(fixture, trace, center(row), center(slot), receipt, progress)

        full_check("recovery-after-interruptions", recovery)

        # The acting server still holds the exclusive ``desktop-input`` flock.
        # The CLI/MCP/native checks each start their own process that must take
        # it, so stop the actor and observe through a fresh read-only server.
        # In replay-only mode the first server never acted, so it already is
        # that observer and the MCP/CLI replays can take the lease themselves.
        if full:
            stop_control(control)
            control = DragControl(stack.enter_context(process(
                [str(args.aad), "control", "serve", "--allow-input", "--provider", PROVIDER],
                **options)), log)

        def cli_entry():
            with fixture_session(control, errors) as (fixture, resource):
                surface, row, slot = anchors(control, resource, "cli")
                place_pointer(surface)
                result, trace = record(recorder, lambda: run_json(
                    str(args.aad), "do", "drag", resource, "--name", ROW,
                    "--to-name", SLOT, "--fx", "0.5", "--fy", "0.5",
                    "--to-fx", "0.5", "--to-fy", "0.5", "--human", "--seed", str(SEED),
                    "--speed", "1"))
                data = result["result"]
                samples.write(json.dumps({"name": "cli", "reply": data, "trace": trace}) + "\n")
                receipt, progress = backend_of(data)
                verify_success(fixture, trace, center(row), center(slot), receipt, progress)

        full_check("cli", cli_entry)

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
                    "target": row["target"],
                    "action": human_action(row, slot, 1.0)}))
                samples.write(json.dumps({"name": "mcp-act", "reply": body,
                                          "trace": trace}) + "\n")
                receipt, progress = backend_of(body["data"])
                verify_success(fixture, trace, center(row), center(slot), receipt, progress)
                # An input attempt retires the observation it acted from, so the
                # destination must be found again through a fresh capture.
                fresh = mcp.tool("control_observe", {"resource_id": resource})["data"]
                assert mcp.tool("control_find", {
                    "observation_id": fresh["observation_id"],
                    "locator": {"name": SLOT}})["data"]["node"]["bounds"], \
                    "destination stays observable"

            with fixture_session(control, errors) as (fixture, resource):
                surface, row, slot = anchors(control, resource, "mcp-inline")
                # The replay must differ from the geometry saved here, otherwise
                # it silently re-runs at the same position (#2983).
                saved = {"window": x11_geometry(fixture.xid),
                         "surface": surface["bounds"],
                         "row": row["bounds"], "slot": slot["bounds"]}
                step = {"id": "drag", "app": fixture.app,
                        "locator": {"name": ROW}, "to": {"name": SLOT},
                        "action": {"type": "drag",
                                   "fraction": {"fx": 0.5, "fy": 0.5},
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
                prepared = prepare_moved_replay(fixture, control, resource, "mcp-replay",
                                                saved, 140, 180)
                surface, row, slot = (prepared["nodes"][name]
                                      for name in ("surface", "row", "slot"))
                place_pointer(surface)
                replay, trace = record(recorder, lambda: mcp.tool(
                    "run_workflow", {"name": "timed_drag_fixture"}))
                samples.write(json.dumps({"name": "mcp-replay", "reply": replay,
                                          "trace": trace, "events": event_points(trace),
                                          "geometry": prepared["geometry"]}) + "\n")
                assert replay["status"] == "succeeded", replay
                receipt = replay["steps"][0]["input_timing"]
                assert receipt["seed"] == SEED and receipt["speed"] == 1, receipt
                state = verify_success(fixture, trace, center(row), center(slot), receipt,
                                       replay["steps"][0]["input_progress"])
                samples.write(json.dumps({"name": "mcp-replay-state", "state": state,
                                          "seed": receipt["seed"], "speed": receipt["speed"],
                                          "events": event_points(trace)}) + "\n")
            mcp.tool("control_close", {})

            with fixture_session(control, errors) as (fixture, resource):
                prepared = prepare_moved_replay(fixture, control, resource, "cli-replay",
                                                saved, 60, 220)
                surface, row, slot = (prepared["nodes"][name]
                                      for name in ("surface", "row", "slot"))
                place_pointer(surface)
                replay, trace = record(recorder, lambda: json.loads(run(
                    str(args.aad), "run", "timed_drag_fixture",
                    "--permission", "desktop.input", "--permission", "desktop.observe")))
                samples.write(json.dumps({"name": "cli-replay", "reply": replay,
                                          "trace": trace, "events": event_points(trace),
                                          "geometry": prepared["geometry"]}) + "\n")
                assert replay["status"] == "succeeded", replay
                timing = replay["step_input_timing"]["drag"]
                receipt = timing["input_timing"]
                assert receipt["seed"] == SEED and receipt["speed"] == 1, receipt
                state = verify_success(fixture, trace, center(row), center(slot), receipt,
                                       timing["input_progress"])
                samples.write(json.dumps({"name": "cli-replay-state", "state": state,
                                          "seed": receipt["seed"], "speed": receipt["speed"],
                                          "events": event_points(trace)}) + "\n")

        check("mcp-and-workflow", mcp_entries)

        def native_entry():
            with fixture_session(control, errors) as (fixture, resource):
                surface, row, slot = anchors(control, resource, "native")
                descriptor = args.output / "native-drag.json"
                descriptor.write_text(json.dumps(native_workflow(fixture.child.pid)) + "\n")
                place_pointer(surface)
                replay, trace = record(recorder, lambda: json.loads(run(
                    str(args.aad), "run", str(descriptor),
                    "--permission", "desktop.observe", "--permission", "desktop.input")))
                samples.write(json.dumps({"name": "native", "reply": replay,
                                          "trace": trace}) + "\n")
                assert replay["status"] == "succeeded", replay
                backend = replay["outputs"]["drag"]["backend_result"]
                verify_success(fixture, trace, center(row), center(slot),
                               backend["input_timing"], backend["input"]["input_progress"])

        full_check("native-workflow", native_entry)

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
    if sys.argv[1:2] == ["--probe"]:
        probe()
    elif len(sys.argv) >= 3 and sys.argv[1] == "--occluder":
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
