"""Read real GTK key events and AT-SPI text in a private Xvfb/D-Bus session."""
import argparse
from contextlib import ExitStack
import fcntl
import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
from statistics import median
import subprocess
import sys
import tempfile
import time
import traceback

from verify_x11_element_focus import (MCP, PROVIDER, X11, emit, fixture, install_helper_proxy,
                                      read_rows, self_test_mutation_event, stop, until)

TARGET = "Target entry"
SIBLING = "Sibling entry"
SAMPLES = ("AaLLoo!!, .? Zz", "你好，世界！你好。")
OWNER_APP = "aad-type-interval-owner"


def correlation(left, right):
    """Pearson correlation; 1.0 when both sequences move together."""
    n = len(left)
    mean_left, mean_right = sum(left) / n, sum(right) / n
    spread = sum((value - mean_left) ** 2 for value in left)
    scale = sum((value - mean_right) ** 2 for value in right)
    assert spread and scale, (left, right)
    covariance = sum((a - mean_left) * (b - mean_right) for a, b in zip(left, right))
    return covariance / (spread * scale) ** 0.5


def require_cancel_held(keycode, keys_down):
    """A cancel must be sent while the key is still physically down."""
    assert keycode in keys_down, ("cancel sent after the key was released", keycode, keys_down)


TIMED_PLANNER = 2


def timed_keys(rows, target=TARGET):
    return [row for row in rows if row["kind"] in {"key_down", "key_up"}
            and row["key"] not in {"Shift_L", "Shift_R"} and row.get("target") == target]


def timed_measure(rows, plan, target=TARGET):
    keys = timed_keys(rows, target)
    # A key press without its release (or a release without its press)
    # must fail the sample rather than be silently dropped.
    assert len(keys) % 2 == 0, ("unpaired key events", keys)
    down, up = keys[::2], keys[1::2]
    for press, release in zip(down, up):
        assert press["kind"] == "key_down" and release["kind"] == "key_up", keys
        assert press["keycode"] == release["keycode"] and press["key"] == release["key"], keys
    planned = plan["strokes"]
    assert len(down) == len(planned), ("event/plan stroke mismatch", len(down), len(planned), keys)
    holds = [release["x_time_ms"] - press["x_time_ms"] for press, release in zip(down, up)]
    gaps = [later["x_time_ms"] - earlier["x_time_ms"] for earlier, later in zip(down, down[1:])]
    planned_holds = [stroke["hold_ms"] for stroke in planned]
    planned_gaps = [planned[index + 1]["down_at_ms"] - planned[index]["down_at_ms"]
                    for index in range(len(planned) - 1)]
    # Each GTK hold tracks the planned hold. The helper waits after the
    # confirmed down burst, so it can only overshoot by transport cost.
    for actual, expected in zip(holds, planned_holds):
        assert abs(actual - expected) <= 20, ("hold outside plan ±20 ms", holds, planned_holds)
    # A delayed proof or client acknowledgement shifts the schedule
    # forward; the next down never comes before the planned interval.
    for actual, expected in zip(gaps, planned_gaps):
        assert actual >= expected - 2, ("gap below plan", gaps, planned_gaps)
    # The actual gaps must track the planned ones. A fixed rhythm parked at
    # the longest planned gap (with one jittered outlier) would satisfy the
    # lower bound and a naive max-min spread, so require the two sequences
    # to move together instead.
    if len(gaps) >= 3 and max(planned_gaps) - min(planned_gaps) >= 30:
        assert correlation(planned_gaps, gaps) >= 0.7, \
            ("gaps do not track the plan", gaps, planned_gaps)
    return keys, holds, gaps


def timed_event_receipt(timing, holds, gaps):
    """The helper's measured bounds must agree with GTK's own events."""
    measured, measured_gaps = timing["measured_hold_ms"], timing["measured_gap_ms"]
    assert abs(measured["min"] - min(holds)) <= 25, (measured, holds)
    assert abs(measured["max"] - max(holds)) <= 25, (measured, holds)
    if gaps:
        assert abs(measured_gaps["min"] - min(gaps)) <= 25, (measured_gaps, gaps)
        assert abs(measured_gaps["max"] - max(gaps)) <= 25, (measured_gaps, gaps)


def timed_trigger_between(owner, sink, key):
    """The focus switch must fire while the key is physically held."""
    trigger = next((index for index, row in enumerate(owner) if row["kind"] == "focus_trigger"), None)
    assert trigger is not None, ("missing focus trigger", owner)
    assert owner[trigger].get("key_held") is True, \
        ("focus trigger without a physically held key", owner[trigger])
    down = next((index for index, row in enumerate(owner)
                 if row["kind"] == "key_down" and row["key"] == key), None)
    assert down is not None and down < trigger, ("trigger before the key press", owner)
    up = next((index for index, row in enumerate(owner)
               if row["kind"] == "key_up" and row["key"] == key), None)
    if up is None:
        released = next((row for row in sink
                         if row["kind"] == "key_up" and row["key"] == key), None)
        assert released is not None, ("missing key release", owner, sink)
        assert owner[trigger]["monotonic_ns"] < released["monotonic_ns"], \
            ("trigger after the key release", owner, sink)
    else:
        assert trigger < up, ("trigger after the key release", owner)


def pairing_self_test():
    """The pairing checks must reject bad event streams, not just accept good ones."""
    plan = {"version": TIMED_PLANNER, "strokes": [
        {"ch": "a", "down_at_ms": 0, "hold_ms": 100, "role": "text"},
        {"ch": "b", "down_at_ms": 180, "hold_ms": 110, "role": "text"},
        {"ch": "c", "down_at_ms": 450, "hold_ms": 120, "role": "text"},
        {"ch": "d", "down_at_ms": 650, "hold_ms": 100, "role": "text"},
    ]}

    def key(kind, name, t):
        return {"kind": kind, "key": name, "keycode": 10, "x_time_ms": t, "target": TARGET}

    def must_fail(what, test):
        try:
            test()
        except AssertionError:
            return
        raise AssertionError(f"the pairing check accepted {what}")

    def fixed_stream(strokes, holds, gaps):
        """A fixed cadence: every hold the same, every gap from the list."""
        assert len(gaps) == len(strokes) - 1, (len(gaps), len(strokes))
        starts = [0]
        for gap in gaps:
            starts.append(starts[-1] + gap)
        events = []
        for stroke, start, hold in zip(strokes, starts, holds):
            events.append(key("key_down", stroke["ch"], start))
            events.append(key("key_up", stroke["ch"], start + hold))
        return events

    # This build's plan_typing output for the 15-character sample at seed 42.
    # The near-fixed streams below stay inside the ±20 ms hold tolerance and
    # above every planned gap, so only the plan-tracking check can reject them.
    seed42_speed1 = {"version": TIMED_PLANNER, "strokes": [
        {"ch": ch, "down_at_ms": down, "hold_ms": hold, "role": "text"}
        for ch, down, hold in (
            ("A", 0, 98), ("a", 265, 95), ("L", 514, 106), ("L", 742, 118),
            ("o", 940, 110), ("o", 1175, 95), ("!", 1323, 107), ("!", 1574, 96),
            (",", 1842, 94), (" ", 2060, 105), (".", 2250, 111), ("?", 2516, 126),
            (" ", 2789, 104), ("Z", 2984, 128), ("z", 3194, 105))]}
    seed42_speed2 = {"version": TIMED_PLANNER, "strokes": [
        {"ch": ch, "down_at_ms": down, "hold_ms": hold, "role": "text"}
        for ch, down, hold in (
            ("A", 0, 49), ("a", 133, 48), ("L", 258, 53), ("L", 372, 59),
            ("o", 471, 55), ("o", 589, 48), ("!", 663, 54), ("!", 789, 48),
            (",", 923, 47), (" ", 1032, 53), (".", 1127, 56), ("?", 1260, 63),
            (" ", 1397, 52), ("Z", 1495, 64), ("z", 1600, 53))]}
    near_fixed_slow = [300] * 14
    near_fixed_slow[11] = 306
    near_fixed_fast = [150] * 14
    near_fixed_fast[5] = 156

    good = [key("key_down", "a", 0), key("key_up", "a", 100),
            key("key_down", "b", 180), key("key_up", "b", 290),
            key("key_down", "c", 450), key("key_up", "c", 570),
            key("key_down", "d", 650), key("key_up", "d", 750)]
    timed_measure(good, plan)
    must_fail("a fixed rhythm", lambda: timed_measure(
        [key("key_down", "a", 0), key("key_up", "a", 100),
         key("key_down", "b", 200), key("key_up", "b", 300),
         key("key_down", "c", 400), key("key_up", "c", 500),
         key("key_down", "d", 600), key("key_up", "d", 700)], plan))
    # Fixed cadence parked at the longest planned gap, with one jittered
    # outlier: the lower bound and max-min spread both pass.
    must_fail("a fixed rhythm at the longest planned gap", lambda: timed_measure(
        [key("key_down", "a", 0), key("key_up", "a", 100),
         key("key_down", "b", 270), key("key_up", "b", 380),
         key("key_down", "c", 540), key("key_up", "c", 660),
         key("key_down", "d", 816), key("key_up", "d", 916)], plan))
    # The exact near-fixed samples an independent review used to slip past the
    # earlier lower-bound + max-min checks: fixed 110 ms holds at 300 ms gaps
    # (one 306) against the seed 42 speed 1 plan, and fixed 55 ms holds at
    # 150 ms gaps (one 156) against the speed 2 plan. Each hold sits inside the
    # ±20 ms tolerance and each gap is above its planned value.
    must_fail("a near-fixed rhythm against the seed 42 speed 1 plan", lambda: timed_measure(
        fixed_stream(seed42_speed1["strokes"], [110] * 15, near_fixed_slow), seed42_speed1))
    must_fail("a near-fixed rhythm against the seed 42 speed 2 plan", lambda: timed_measure(
        fixed_stream(seed42_speed2["strokes"], [55] * 15, near_fixed_fast), seed42_speed2))
    must_fail("a hold outside the plan", lambda: timed_measure(
        [key("key_down", "a", 0), key("key_up", "a", 150),
         key("key_down", "b", 180), key("key_up", "b", 290),
         key("key_down", "c", 450), key("key_up", "c", 570),
         key("key_down", "d", 650), key("key_up", "d", 750)], plan))
    must_fail("a gap below the plan", lambda: timed_measure(
        [key("key_down", "a", 0), key("key_up", "a", 100),
         key("key_down", "b", 100), key("key_up", "b", 210),
         key("key_down", "c", 450), key("key_up", "c", 570),
         key("key_down", "d", 650), key("key_up", "d", 750)], plan))
    must_fail("a missing key release", lambda: timed_measure(good[:-1], plan))
    must_fail("a receipt that disagrees with the events", lambda: timed_event_receipt(
        {"measured_hold_ms": {"min": 50, "max": 130},
         "measured_gap_ms": {"min": 190, "max": 200}}, [100, 110, 120], [200, 200]))
    trigger = [key("key_down", "a", 0), {"kind": "focus_trigger", "monotonic_ns": 5,
                                         "key_held": True},
               key("key_up", "a", 100)]
    timed_trigger_between(trigger, [], "a")
    must_fail("a missing focus trigger", lambda: timed_trigger_between(
        [key("key_down", "a", 0), key("key_up", "a", 100)], [], "a"))
    must_fail("a trigger after the release", lambda: timed_trigger_between(
        [key("key_down", "a", 0), key("key_up", "a", 100),
         {"kind": "focus_trigger", "monotonic_ns": 200, "key_held": True}], [], "a"))
    must_fail("a missing release around the trigger", lambda: timed_trigger_between(
        [key("key_down", "a", 0), {"kind": "focus_trigger", "monotonic_ns": 5,
                                   "key_held": True}], [], "a"))
    # The release reached the X server first, but the main loop still delivered
    # down -> changed -> up. Callback order alone says "held"; the trigger's
    # XQueryKeymap result says otherwise and must reject the sample.
    must_fail("a queued release before the focus trigger", lambda: timed_trigger_between(
        [key("key_down", "a", 0), {"kind": "focus_trigger", "monotonic_ns": 5,
                                   "key_held": False},
         key("key_up", "a", 100)], [], "a"))
    require_cancel_held(10, [10, 50])
    must_fail("a cancel after the key was released", lambda: require_cancel_held(10, [50]))
    self_test_mutation_event()
    print("PASS timed-pairing-self-test: fixed rhythm (including one parked at the "
          "longest planned gap and the exact near-fixed seed 42 speed 1/2 samples), "
          "hold/gap drift, a queued release before the trigger, cancel after release, "
          "missing trigger/release and the original kind= mutation conflict are "
          "rejected", flush=True)


def action(text, mode, interval):
    result = dict(type="type_text", text=text)
    if mode == "keys":
        result["mode"] = mode
    if interval is not None:
        result["input_timing"] = dict(interval_ms=interval)
    return result


def strokes(rows):
    return [row for row in rows if row["kind"] in {"key_down", "key_up"}
            and row["key"] not in {"Shift_L", "Shift_R"}]


def measure(rows, text, target=TARGET, *, timing_outliers=0):
    keys = strokes(rows)
    assert len(keys) == 2 * len(text), keys
    down, up = keys[::2], keys[1::2]
    for press, release in zip(down, up):
        assert press["kind"] == "key_down" and release["kind"] == "key_up", keys
        assert press["keycode"] == release["keycode"] and press["key"] == release["key"], keys
        assert press["target"] == release["target"] == target, keys
    assert [row["value"] for row in rows if row["kind"] == "text"] == [
        text[:index] for index in range(1, len(text) + 1)
    ], rows
    holds = [release["x_time_ms"] - press["x_time_ms"] for press, release in zip(down, up)]
    gaps = [later["x_time_ms"] - earlier["x_time_ms"] for earlier, later in zip(down, down[1:])]
    assert all(hold > 0 for hold in holds) and sum(hold > 2 for hold in holds) <= timing_outliers, holds
    return holds, gaps


def run(aad, helper, out, group):
    plan_probe = os.environ.get("AAD_TYPING_PLAN_PROBE") or None
    with tempfile.TemporaryDirectory(prefix="aad-type-interval-") as scratch, ExitStack() as stack:
        root = Path(scratch)
        for key in ("XDG_RUNTIME_DIR", "XDG_CACHE_HOME", "XDG_DATA_HOME", "XDG_CONFIG_HOME",
                    "XDG_STATE_HOME", "AAD_CONTROL_LEASE_DIR", "AAD_RECORDINGS_DIR"):
            private = root / key
            private.mkdir(mode=0o700)
            os.environ[key] = str(private)
        os.environ.update(GDK_BACKEND="x11", XDG_SESSION_TYPE="x11", GTK_IM_MODULE="simple",
                          AAD_LINUX_XTEST_HELPER=helper)
        for key in ("AT_SPI_BUS_ADDRESS", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "NO_AT_BRIDGE",
                    "GTK_A11Y", "GTK_MODULES", "QT_IM_MODULE", "XMODIFIERS", "AAD_CDP_PORT"):
            os.environ.pop(key, None)
        state = root / "case.json"
        if group in {"fixed", "timed"}:
            os.environ["AAD_LINUX_XTEST_HELPER"] = install_helper_proxy(state, helper)
        logs = {role: root / f"gtk-{role}.ndjson" for role in ("owner", "sink")}
        checks = stack.enter_context((out / "checks.ndjson").open("w"))
        rpc = stack.enter_context((out / "mcp.ndjson").open("w"))
        diagnostics = stack.enter_context((out / "diagnostics.log").open("w"))
        diagnostics_seen = [0]

        def fixture_exception():
            """Return fresh fixture/helper stderr that carries a traceback.

            A GTK callback that raises only reaches the fixture's stderr, so a
            case that looks green must still fail when its fixture crashed.
            """
            with (out / "diagnostics.log").open() as handle:
                handle.seek(diagnostics_seen[0])
                fresh = handle.read()
                diagnostics_seen[0] = handle.tell()
            return fresh if "Traceback (most recent call last):" in fresh else ""

        def set_case(case, **options):
            replacement = state.with_suffix(".tmp")
            replacement.write_text(json.dumps(dict(case=case, **options)))
            replacement.replace(state)

        def rows(role, case):
            return [row for row in read_rows(logs[role]) if row.get("case") == case]

        def start(args, stdout=subprocess.PIPE, stdin=subprocess.PIPE):
            process = subprocess.Popen(args, stdin=stdin, stdout=stdout, stderr=diagnostics, text=True)
            stack.callback(stop, process)
            return process

        set_case("startup")
        windows = {}
        for role, path in logs.items():
            stack.callback(shutil.copyfile, path, out / path.name)
            stream = stack.enter_context(path.open("w"))
            start([sys.executable, __file__, "fixture", role, str(state)], stdout=stream, stdin=None)
            windows[role] = until(lambda: next((row for row in read_rows(path) if row["kind"] == "ready"), None), role)

        x11 = X11()
        x11.focus(windows["owner"]["xid"])
        original_keymap = x11.keyboard_mapping()
        mcp = MCP(start([aad, "mcp", "--allow-input"]), rpc)
        mcp.recv(mcp.send("initialize", dict(protocolVersion="2025-03-26", capabilities={},
                                            clientInfo=dict(name="aad-x11-type-interval", version="1"))))
        mcp.send("notifications/initialized", {}, notification=True)

        def owner_resource():
            reply = mcp.tool("targets", provider=PROVIDER)
            return next((item["resource_id"] for item in reply["data"]["resources"]
                         if item["metadata"].get("process_id") == windows["owner"]["pid"]), None)

        resource = until(owner_resource, "fixture's AT-SPI resource")
        emit(checks, "fixture", display=os.environ["DISPLAY"], windows=windows, resource=resource)

        def cli(*args):
            result = subprocess.run([aad, *args], stdout=subprocess.PIPE, stderr=diagnostics,
                                    text=True, timeout=35)
            value = json.loads(result.stdout)
            emit(checks, "cli", args=args, status=result.returncode, response=value)
            assert result.returncode == 0, value
            return value

        def prepare(case, **options):
            x11.focus(windows["owner"]["xid"])
            set_case(case, **options)
            until(lambda: all(any(row["kind"] == "reset" for row in rows(role, case)) for role in logs), case)

        def mcp_call(tool, **arguments):
            return mcp.recv(mcp.send("tools/call", dict(name=tool, arguments=arguments)))

        def typing_step(spec):
            return dict(id="type", app=dict(provider=PROVIDER, title=OWNER_APP),
                        locator=dict(name=TARGET), action=spec)

        def save_typing(name, spec):
            saved = mcp_call("save_workflow", name=name, steps=[typing_step(spec)])
            assert "path" in saved, saved
            workflow = Path(saved["path"]).read_text()
            assert ("input_timing" in workflow) == ("input_timing" in spec) and "observation_id" not in workflow, workflow

        def replay_recipe(text, spec):
            typing = typing_step(dict(spec, text="${{ entry_text }}"))
            typing["id"] = "type_window"
            app = typing.pop("app")
            source = root / "interval_recipe.yaml"
            source.write_text(json.dumps({
                "kind": "Recipe", "format": "recipe/2", "name": "interval_recipe",
                "phases": [{"app": app, "steps": [{"set": {"entry_text": text}}, typing]}],
            }))
            workflow = Path(os.environ["AAD_RECORDINGS_DIR"]) / "interval_recipe.workflow.json"
            cli("recipe", str(source), "--out", str(workflow))
            assignment, typed = json.loads(workflow.read_text())["steps"]
            assert assignment["type"] == "set" and typed["uses"] == "control.session.act@1"
            assert typed["id"].endswith("_type_window"), typed
            result = mcp_call("run_workflow", name="interval_recipe")
            assert result["status"] == "succeeded" and result["phase_timings"]["act"]["calls"] == 1, result
            steps = {step["id"]: step for step in result["steps"]}
            assert steps[assignment["id"]]["status"] == "succeeded" and isinstance(steps[assignment["id"]]["elapsed_ms"], int), result
            assert steps[typed["id"]]["status"] == "succeeded", result
            return steps[typed["id"]]

        def observe():
            reply = mcp.tool("observe", resource_id=resource, view={"mode": "nodes"})
            return next(node["target"] for node in reply["data"]["nodes"] if node.get("name") == TARGET)

        def observed_values(case, expected, *, sibling=""):
            def after_reset(role):
                events = rows(role, case)
                reset = next(index for index, row in enumerate(events) if row["kind"] == "reset")
                return events[reset + 1:]

            owner, sink = (after_reset(role) for role in ("owner", "sink"))
            actual = {name: cli("find", resource, "--name", name)["node"].get("value") or ""
                      for name in (TARGET, SIBLING)}
            emit(checks, "readback", case=case, values=actual, keys_down=x11.keys_down())
            assert actual == {TARGET: expected, SIBLING: sibling}, actual
            assert not any(row["kind"].startswith("key_") or row["kind"] == "text" for row in sink), sink
            targets = {TARGET, SIBLING} if sibling else {TARGET}
            assert all(row["target"] in targets for row in owner if row["kind"].startswith("key_")), owner
            assert not x11.keys_down() and x11.keyboard_mapping() == original_keymap, case
            return owner

        def control_act(spec, case):
            with subprocess.Popen([aad, "control", "serve", "--provider", PROVIDER, "--allow-input"],
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=diagnostics, text=True) as control:
                session_id = None

                def request(request_id, operation):
                    nonlocal session_id
                    call = dict(request_id=request_id, operation=operation)
                    if session_id is not None:
                        call["session_id"] = session_id
                    print(json.dumps(call), file=control.stdin, flush=True)
                    reply = json.loads(control.stdout.readline())
                    emit(checks, "control", request=call, response=reply)
                    assert reply["request_id"] == request_id and not reply.get("error"), reply
                    session_id = reply["session_id"]
                    return reply["data"]

                request(f"{case}-capabilities", dict(method="capabilities"))
                request(f"{case}-targets", dict(method="targets", provider=PROVIDER))
                observed = request(f"{case}-observe", dict(method="observe", resource_id=resource))
                target = next(node["target"] for node in observed["nodes"] if node.get("name") == TARGET)
                return request(case, dict(method="act", target=target, action=spec))["backend_result"]

        def normal(case, text, mode, interval, via="mcp", *, timeout_ms=None, timing_outliers=0):
            prepare(case)
            spec = action(text, mode, interval)
            if via == "cli":
                flags = ["--mode", "keys"] if mode == "keys" else []
                if interval is not None:
                    flags += ["--interval-ms", str(interval)]
                result = cli("do", "type-text", resource, "--name", TARGET, "--text", text, *flags)
                backend = result["result"]["backend_result"]
            elif via == "control":
                backend = control_act(spec, case)
            elif via in {"steps", "saved", "durable-fallback"}:
                if via in {"saved", "durable-fallback"}:
                    workflow_name = f"interval-{case}"
                    save_typing(workflow_name, spec)
                    options = dict(durable=True, fallback_in_memory=True) if via == "durable-fallback" else {}
                    result = mcp_call("run_workflow", name=workflow_name, **options)
                    if via == "durable-fallback":
                        assert result["durable"] is False and result["durable_refusal"], result
                else:
                    result = mcp_call("run_steps", steps=[typing_step(spec)])
                assert result["status"] == "succeeded" and result["phase_timings"]["act"]["calls"] == 1, result
                backend = next(step for step in result["steps"] if step["id"] == "type")
            elif via == "recipe":
                backend = replay_recipe(text, spec)
            else:
                options = {} if timeout_ms is None else {"timeout_ms": timeout_ms}
                reply = mcp.tool("act", request_id=case, target=observe(), action=spec, **options)
                assert reply["effect"] == "applied", reply
                backend = reply["data"]["backend_result"]
            held, gaps = measure(observed_values(case, text), text, timing_outliers=timing_outliers)
            timing = backend.get("input_timing")
            if interval is None:
                assert timing is None and "input_progress" not in backend, backend
                assert all(gap > 0 for gap in gaps) and median(gaps) < 30, gaps
            else:
                delayed = sum(gap > interval + 15 for gap in gaps)
                assert delayed * 4 <= len(gaps) and abs(median(gaps) - interval) <= 5, gaps
                assert sum(gap < interval - 8 for gap in gaps) <= timing_outliers, gaps
                plan = {"schedule": "fixed_interval_v1", "interval_ms": interval,
                        "strokes": len(text), "planned_ms": (len(text) - 1) * interval}
                assert timing is not None and {key: timing[key] for key in plan} == plan, backend
                progress = (backend["input_progress"] if via in {"steps", "saved", "recipe", "durable-fallback"}
                            else backend["input"]["input_progress"])
                assert (progress["delivered"], progress["total"], progress["released"]) == (len(text), len(text), True), backend
                assert timing["late_strokes"] + timing_outliers >= delayed, (timing, gaps)
                assert abs(timing["actual_ms"] - sum(gaps)) <= 15, (timing, gaps)
            emit(checks, "sample", case=case, via=via, interval_ms=interval,
                 holds_ms=held, gaps_ms=gaps, timing=timing)
            print(f"PASS {case}: {via}, hold {min(held)}–{max(held)} ms, gap {min(gaps)}–{max(gaps)} ms", flush=True)

        def long_workflow(case):
            prepare(case)
            text = "a" * 100
            spec = action(text, "unicode", 50)
            second = dict(typing_step(spec), id="type_again", locator=dict(name=SIBLING))
            result = mcp_call("run_steps", steps=[typing_step(spec), second])
            assert result["status"] == "succeeded" and result["phase_timings"]["act"]["calls"] == 2, result
            timings = [step["input_timing"] for step in result["steps"] if step["id"] in {"type", "type_again"}]
            assert len(timings) == 2 and all(item["strokes"] == 100 and item["planned_ms"] == 4950
                                             for item in timings), result
            events = observed_values(case, text, sibling=text)
            for target, timing in zip((TARGET, SIBLING), timings):
                held, gaps = measure([row for row in events if row.get("target") == target], text, target,
                                     timing_outliers=len(text) // 20)
                assert abs(median(gaps) - 50) <= 5, gaps
                emit(checks, "sample", case=case, target=target, holds_ms=held, gaps_ms=gaps, timing=timing)
            print(f"PASS {case}: 200 real strokes in two steps", flush=True)

        if group == "default":
            for via in ("cli", "control"):
                normal(f"default-{via}", SAMPLES[0], "keys", None, via)
            for mode, text in zip(("keys", "unicode"), SAMPLES):
                for index in range(3):
                    normal(f"default-{mode}-{index + 1}", text, mode, None)
            for via in ("steps", "saved", "recipe", "durable-fallback"):
                normal(f"default-{via}", SAMPLES[0], "keys", None, via)
            raised = fixture_exception()
            assert not raised, ("fixture raised an exception", raised)
            return

        def interrupted(case):
            text = "a汉b"
            options = {"switch": "sibling" if case == "sibling" else "sink",
                       "sink_xid": windows["sink"]["xid"]} if case in {"sibling", "other-window"} else {}
            prepare(case, **options)
            spec = action(text, "unicode", 750)
            if case == "saved-cancel":
                save_typing(case, spec)
                pending = mcp.send("tools/call", dict(name="run_workflow", arguments=dict(name=case)))
            else:
                pending = mcp.tool("act", wait=False, request_id=case, target=observe(),
                                   action=spec, timeout_ms=5000)
            if case in {"cancel", "saved-cancel"}:
                until(lambda: any(row["kind"] == "key_up" for row in rows("owner", case)), "first release")
                assert x11.keyboard_mapping() != original_keymap
                mcp.send("notifications/cancelled", {"requestId": pending}, notification=True)
            reply = mcp.recv(pending)
            if case == "saved-cancel":
                assert reply["status"] == "unknown_effect", reply
                reply = next(step for step in reply["steps"] if step["id"] == "type")
                assert reply["status"] == "failed", reply
            error = reply["error"]
            effect = reply.get("effect", error.get("effect"))
            details = error["details"]
            assert effect == "unknown", reply
            if case in {"cancel", "saved-cancel"}:
                assert error["code"] == "DRIVER.CANCELLED", reply
            else:
                assert error["code"] == "DRIVER.UNKNOWN_EFFECT", reply
                reason = ("cause", "focused_element_changed") if case == "sibling" else ("helper_code", "focus_owner_changed")
                assert details.get(reason[0]) == reason[1], reply
            progress = details["input_progress"]
            assert (progress["delivered"], progress["total"], progress["released"]) == (1, 3, True), reply
            assert details["input_timing"]["actual_ms"] == 0, reply
            input_events = [row for row in observed_values(case, "a") if row["kind"].startswith("key_")]
            assert [row["kind"] for row in input_events] == ["key_down", "key_up"], input_events
            print(f"PASS {case}: {error['code']}, {len(input_events)} key events at target", flush=True)

        def denied_budget(case, text, interval, timeout_ms, *, at_first_ack=False, **options):
            prepare(case, **options)
            reply = mcp.tool("act", request_id=case, target=observe(),
                             action=action(text, "unicode", interval), timeout_ms=timeout_ms)
            assert not any(row["kind"].startswith("key_") for row in observed_values(case, "")), reply
            error = reply["error"]
            details = error["details"]
            assert error["code"] == "DRIVER.TIMEOUT" and reply["effect"] == "not_applied", reply
            assert details["phase"] == "before_dispatch" and details["dispatch_started"] is False, reply
            assert details["required_ms"] > details["remaining_ms"], reply
            assert details["input_timing"]["actual_ms"] is None, reply
            hint = error["hint"]
            assert "Typing did not start" in hint, reply
            assert f"requires {details['required_ms']} ms" in hint, reply
            assert f"{details['remaining_ms']} ms remained" in hint, reply
            assert "input_progress.delivered" not in hint, reply
            if at_first_ack:
                progress = details["input_progress"]
                assert (progress["delivered"], progress["total"], progress["released"]) == (0, len(text), True), reply
            print(f"PASS {case}: {details['remaining_ms']} ms left, {details['required_ms']} ms required, zero keys", flush=True)

        def timeout_after_dispatch(case):
            prepare(case)
            pending = mcp.tool("act", wait=False, request_id=case, target=observe(),
                               action=action("a汉b", "unicode", 750), timeout_ms=5000)
            until(lambda: any(row["kind"] == "key_up" for row in rows("owner", case)), "first release")
            # Let GTK acknowledge the first stroke, then stall the next AT-SPI proof.
            time.sleep(0.1)
            owner_pid = windows["owner"]["pid"]
            os.kill(owner_pid, signal.SIGSTOP)
            try:
                reply = mcp.recv(pending)
            finally:
                os.kill(owner_pid, signal.SIGCONT)
            error = reply["error"]
            details = error["details"]
            assert error["code"] == "DRIVER.TIMEOUT" and reply["effect"] == "unknown", reply
            assert details["phase"] == "post_dispatch" and details["dispatch_started"] is True, reply
            progress = details["input_progress"]
            assert (progress["delivered"], progress["total"], progress["released"]) == (1, 3, True), reply
            hint = error["hint"]
            assert "deadline elapsed while typing" in hint and "input_progress.delivered" in hint, reply
            assert "observe the field" in hint, reply
            assert [row["kind"] for row in strokes(observed_values(case, "a"))] == ["key_down", "key_up"], reply
            print(f"PASS {case}: 1/3 keys delivered, field verification guidance", flush=True)

        def compact_confirmation_expired(case):
            prepare(case, queue_delay_ms=150, queue_delay_strokes=1)
            text = "a" * 100
            reply = mcp.tool("act", request_id=case, target=observe(), action=action(text, "unicode", 50))
            assert reply["effect"] == "unknown", reply
            details = reply["error"]["details"]
            assert details["helper_code"] == "text_stroke_unconfirmed", reply
            progress = details["input_progress"]
            assert (progress["delivered"], progress["total"], progress["released"]) == (1, len(text), True), reply
            until(lambda: any(row["kind"] == "key_up" for row in rows("owner", case)), "GTK queue to drain")
            events = observed_values(case, "a")
            assert [row["kind"] for row in events if row["kind"].startswith("key_")] == ["key_down", "key_up"], events
            print(f"PASS {case}: exceeded the compact confirmation window; stopped after the first stroke", flush=True)

        def delayed_text(case, text, interval, timeout_ms, *, queue_delay_ms=150, queue_delay_strokes=1, **options):
            keysym = 0x01000000 | ord(text[-1])
            assert all(keysym not in symbols for symbols in original_keymap.values()), original_keymap
            prepare(case, queue_delay_ms=queue_delay_ms, queue_delay_strokes=queue_delay_strokes, **options)
            reply = mcp.tool("act", request_id=case, target=observe(),
                             action=action(text, "unicode", interval), timeout_ms=timeout_ms)
            assert reply["effect"] == "applied", reply
            backend = reply["data"]["backend_result"]
            progress = backend["input"]["input_progress"]
            assert (progress["delivered"], progress["total"], progress["released"]) == (len(text), len(text), True), reply
            timing = backend["input_timing"]
            events = observed_values(case, text)
            held, gaps = measure(events, text)
            resumes = [row["monotonic_ns"] for row in events if row["kind"] == "x_queue_resumed"]
            assert len(resumes) == queue_delay_strokes, events
            presses = strokes(events)[::2]
            following = presses[1:] if gaps else presses
            assert all(row["monotonic_ns"] > resumed for row, resumed in zip(following, resumes)), events
            assert timing["strokes"] == len(text) and timing["planned_ms"] == interval * (len(text) - 1), reply
            if gaps:
                assert all(gap >= queue_delay_ms - 25 for gap in gaps[:queue_delay_strokes]), gaps
                assert abs(timing["actual_ms"] - sum(gaps)) <= 15, (timing, gaps)
                assert timing["late_strokes"] == queue_delay_strokes, reply
            else:
                assert timing["actual_ms"] == timing["late_strokes"] == 0, reply
            emit(checks, "sample", case=case, gaps_ms=gaps, holds_ms=held, timing=timing)
            print(f"PASS {case}: delayed GTK confirmation, complete text and restored temporary key", flush=True)

        failures = []

        def check(case, test, *args, **options):
            try:
                test(case, *args, **options)
            except (AssertionError, KeyError, RuntimeError) as error:
                failures.append(case)
                emit(checks, "failure", case=case, error=str(error))
                print(f"FAIL {case}", file=sys.stderr, flush=True)
                traceback.print_exc()
            else:
                raised = fixture_exception()
                if raised:
                    failures.append(case)
                    emit(checks, "failure", case=case,
                         error="fixture raised an exception; see diagnostics.log", stderr=raised)
                    print(f"FAIL {case}: fixture exception in diagnostics.log", file=sys.stderr, flush=True)

        # --- Timed (human-like) typing acceptance group ---
        assert group != "timed" or plan_probe, "--plan-probe is required for --group timed"
        plan_cache = {}

        def typing_plan(text, seed, speed, typo):
            """Ask this build's plan_typing for the exact strokes to expect."""
            key = (text, seed, float(speed), bool(typo))
            if key not in plan_cache:
                result = subprocess.run([plan_probe, text, str(seed), repr(float(speed)),
                                         "1" if typo else "0"],
                                        stdout=subprocess.PIPE, stderr=diagnostics, text=True, timeout=30)
                assert result.returncode == 0, result.stderr
                plan_cache[key] = json.loads(result.stdout)
            return plan_cache[key]

        def timed_action(text, mode, *, speed=None, seed=None, typo=None):
            timing = {}
            if speed is not None:
                timing["speed"] = speed
            if seed is not None:
                timing["seed"] = seed
            if typo is not None:
                timing["typo_correction"] = typo
            spec = dict(type="type_text", text=text, input_timing=timing)
            if mode == "keys":
                spec["mode"] = mode
            return spec

        def timed_receipt(backend, plan, *, requested, applied, reason, seed=None):
            timing = backend.get("input_timing")
            assert timing is not None, backend
            strokes = len(plan["strokes"])
            planned_holds = [stroke["hold_ms"] for stroke in plan["strokes"]]
            planned = plan["typo_index"] is not None
            assert timing["schedule"] == "timed_typing_v1", timing
            assert timing["planner_version"] == TIMED_PLANNER == plan["version"], (timing, plan)
            if seed is None:
                assert isinstance(timing["seed"], int) and timing["seed"] >= 0, timing
            else:
                assert timing["seed"] == seed, timing
            assert timing["strokes"] == strokes and timing["delivered"] == strokes, (timing, strokes)
            assert timing["planned_ms"] == plan["duration_ms"], (timing, plan)
            assert timing["planned_hold_ms"] == {"min": min(planned_holds), "max": max(planned_holds)}, timing
            assert timing["phase"] == "complete" and timing["held_released"] is True, timing
            correction = timing["typo_correction"]
            assert (correction["requested"], correction["planned"], correction["applied"],
                    correction["reason"]) == (requested, planned, applied, reason), timing
            assert correction["correction_pending"] is False, timing
            assert timing["actual_ms"] is not None and timing["actual_ms"] >= timing["planned_ms"] - 2, timing
            measured = timing["measured_hold_ms"]
            assert measured and measured["min"] <= measured["max"], timing
            # The helper holds each key for real, unlike the near-zero fixed taps.
            assert measured["min"] >= 40, timing
            return timing

        def timed_readback(case):
            def after_reset(role):
                events = rows(role, case)
                reset = next(index for index, row in enumerate(events) if row["kind"] == "reset")
                return events[reset + 1:]
            actual = {name: cli("find", resource, "--name", name)["node"].get("value") or ""
                      for name in (TARGET, SIBLING)}
            emit(checks, "readback", case=case, values=actual, keys_down=x11.keys_down())
            return actual, after_reset("owner"), after_reset("sink")

        def timed_run(case, text, mode, *, via="mcp", speed=None, seed=None, typo=None,
                      timeout_ms=None):
            prepare(case)
            spec = timed_action(text, mode, speed=speed, seed=seed, typo=typo)
            if via == "cli":
                flags = ["--human"]
                if mode == "keys":
                    flags += ["--mode", "keys"]
                if speed is not None:
                    flags += ["--speed", str(speed)]
                if seed is not None:
                    flags += ["--seed", str(seed)]
                if typo:
                    flags += ["--typo-correction"]
                result = cli("do", "type-text", resource, "--name", TARGET, "--text", text, *flags)
                backend = result["result"]["backend_result"]
            elif via == "control":
                backend = control_act(spec, case)
            elif via in {"steps", "saved"}:
                if via == "saved":
                    workflow_name = f"timed-{case}"
                    save_typing(workflow_name, spec)
                    result = mcp_call("run_workflow", name=workflow_name)
                else:
                    result = mcp_call("run_steps", steps=[typing_step(spec)])
                assert result["status"] == "succeeded" and result["phase_timings"]["act"]["calls"] == 1, result
                backend = next(step for step in result["steps"] if step["id"] == "type")
            elif via == "recipe":
                backend = replay_recipe(text, spec)
            else:
                call = {} if timeout_ms is None else {"timeout_ms": timeout_ms}
                reply = mcp.tool("act", request_id=case, target=observe(), action=spec, **call)
                assert reply["effect"] == "applied", reply
                backend = reply["data"]["backend_result"]
            return backend

        def timed_text_prefixes(owner, text):
            assert [row["value"] for row in owner if row["kind"] == "text"] == [
                text[:index] for index in range(1, len(text) + 1)], owner

        def timed_complete(case, text, mode, *, via="mcp", speed=None, seed=None, typo=None):
            plan = typing_plan(text, seed, speed or 1.0, bool(typo))
            backend = timed_run(case, text, mode, via=via, speed=speed, seed=seed, typo=typo)
            actual, owner, sink = timed_readback(case)
            assert actual == {TARGET: text, SIBLING: ""}, (case, actual)
            assert not any(row["kind"].startswith("key_") or row["kind"] == "text" for row in sink), sink
            assert not x11.keys_down() and x11.keyboard_mapping() == original_keymap, case
            keys, holds, gaps = timed_measure(owner, plan)
            planned = plan["typo_index"] is not None
            reason = "disabled" if not typo else ("corrected" if planned else "not_planned")
            timing = timed_receipt(backend, plan, requested=bool(typo), applied=bool(typo) and planned,
                                   reason=reason, seed=seed)
            timed_event_receipt(timing, holds, gaps)
            if not typo:
                timed_text_prefixes(owner, text)
            emit(checks, "sample", case=case, via=via, holds_ms=holds, gaps_ms=gaps,
                 timing=timing, plan=plan)
            print(f"PASS {case}: {via} timed typing, hold {min(holds)}–{max(holds)} ms, "
                  f"gap {min(gaps)}–{max(gaps)} ms", flush=True)
            return timing, holds, gaps, plan

        def timed_typo_hit(case):
            text = SAMPLES[0]
            timing, holds, gaps, plan = timed_complete(
                case, text, "keys", speed=1.0, seed=18, typo=True)
            typo = plan["typo_index"]
            assert typo is not None, plan
            owner = rows("owner", case)
            names = [row["key"] for row in timed_keys(owner)[::2]]
            assert "BackSpace" in names, names
            wrong = [row["value"] for row in owner if row["kind"] == "text"
                     and len(row["value"]) == typo + 1 and row["value"][:typo] == text[:typo]
                     and row["value"][typo] != text[typo]]
            assert wrong, (text, [row["value"] for row in owner if row["kind"] == "text"])
            planned_wrong = plan["strokes"][typo]["ch"]
            assert wrong[0][typo] == planned_wrong, (wrong, planned_wrong)
            print(f"PASS {case}: seeded typo {wrong[0][typo]!r} corrected back to {text[typo]!r}", flush=True)

        def timed_typo_off(case):
            text = SAMPLES[0]
            timing, holds, gaps, plan = timed_complete(case, text, "keys", speed=1.0, seed=18, typo=False)
            assert plan["typo_index"] is None, plan
            names = [row["key"] for row in timed_keys(rows("owner", case))[::2]]
            assert "BackSpace" not in names, names

        def timed_speed(case, speed):
            return timed_complete(case, SAMPLES[0], "keys", speed=speed, seed=42, typo=False)

        def timed_speed_compare():
            slow = timed_speed("timed-speed-1", 1.0)
            fast = timed_speed("timed-speed-2", 2.0)
            assert fast[0]["planned_ms"] < slow[0]["planned_ms"] * 0.6, (slow[0], fast[0])
            assert fast[0]["planned_ms"] > slow[0]["planned_ms"] * 0.4, (slow[0], fast[0])
            assert max(fast[1]) < max(slow[1]), (slow[1], fast[1])
            assert median(fast[2]) < median(slow[2]), (slow[2], fast[2])
            print(f"PASS timed-speed: planned {slow[0]['planned_ms']} → {fast[0]['planned_ms']} ms, "
                  f"median gap {median(slow[2]):.0f} → {median(fast[2]):.0f} ms", flush=True)

        def timed_repeat():
            first = timed_speed("timed-repeat-1", 1.0)
            second = timed_speed("timed-repeat-2", 1.0)
            plan = lambda timing: {key: timing[key] for key in
                                   ("seed", "speed", "planner_version", "strokes",
                                    "planned_ms", "planned_hold_ms")}
            assert plan(first[0]) == plan(second[0]), (plan(first[0]), plan(second[0]))
            print(f"PASS timed-repeat: identical {first[0]['planned_ms']} ms plan for seed 42", flush=True)

        def timed_defaults(case):
            text = SAMPLES[0]
            prepare(case)
            spec = dict(type="type_text", text=text, mode="keys", input_timing={})
            reply = mcp.tool("act", request_id=case, target=observe(), action=spec, timeout_ms=10000)
            assert reply["effect"] == "applied", reply
            timing = reply["data"]["backend_result"]["input_timing"]
            actual, owner, sink = timed_readback(case)
            assert actual == {TARGET: text, SIBLING: ""}, actual
            seed = timing["seed"]
            assert timing["speed"] == 1.0 and isinstance(seed, int) and seed >= 0, timing
            assert timing["typo_correction"]["reason"] == "disabled", timing
            plan = typing_plan(text, seed, 1.0, False)
            keys, holds, gaps = timed_measure(owner, plan)
            timed_event_receipt(timing, holds, gaps)
            timed_text_prefixes(owner, text)
            prepare(f"{case}-replay")
            replay = mcp.tool("act", request_id=f"{case}-replay", target=observe(),
                              action=timed_action(text, "keys", speed=1.0, seed=seed, typo=False),
                              timeout_ms=10000)
            assert replay["effect"] == "applied", replay
            again = replay["data"]["backend_result"]["input_timing"]
            assert (again["seed"], again["planned_ms"], again["planned_hold_ms"]) == (
                seed, timing["planned_ms"], timing["planned_hold_ms"]), (timing, again)
            print(f"PASS {case}: omitted options used speed 1 and seed {seed}", flush=True)

        def timed_correction_stop(case, *, mutation=None, focus_to=None):
            text = SAMPLES[0]
            plan = typing_plan(text, 18, 1.0, True)
            typo_index = plan["typo_index"]
            assert typo_index is not None, plan
            wrong = plan["strokes"][typo_index]["ch"]
            options = {}
            if mutation:
                options["mutate"] = dict(mutation, key=wrong)
            if focus_to:
                options.update(switch=focus_to, switch_when="up", switch_key=wrong)
            prepare(case, **options)
            reply = mcp.tool("act", request_id=case, target=observe(),
                             action=timed_action(text, "keys", speed=1.0, seed=18, typo=True),
                             timeout_ms=10000)
            error, details = reply["error"], reply["error"]["details"]
            assert reply["effect"] == "applied", reply
            timing = details["input_timing"]
            correction = timing["typo_correction"]
            assert timing["delivered"] == typo_index + 1, timing
            assert (correction["requested"], correction["planned"], correction["applied"]) == (
                True, True, False), timing
            assert correction["correction_pending"] is True, timing
            if focus_to:
                # The same-window focus proof fails before the backspace ACK, so
                # the stop is reported as a focus change rather than a proof byte.
                assert error["code"] == "DRIVER.UNKNOWN_EFFECT", reply
                assert details.get("cause") == "focused_element_changed", reply
                assert correction["reason"] == "stopped", timing
                assert "correction_pending" not in details, reply
            else:
                assert error["code"] == "DRIVER.CORRECTION_PROOF_FAILED", reply
                # #2699: a successful re-read names which proof failed; the
                # helper's generic caret_proof_failed must not hide it.
                assert correction["reason"] == f"{mutation['kind']}_changed", timing
                assert details.get("mutation_kind") == mutation["kind"], reply
                assert details.get("correction_pending") is True, reply
            actual, owner, sink = timed_readback(case)
            if mutation:
                # The fixture must log the change it actually made, named by
                # mutation_kind, after the wrong key and before any stop.
                mutations = [row for row in owner if row["kind"] == "mutated"]
                assert len(mutations) == 1, ("missing or repeated mutated event", owner)
                assert mutations[0]["mutation_kind"] == mutation["kind"], mutations
                index = owner.index(mutations[0])
                ups = [position for position, row in enumerate(owner)
                       if row["kind"] == "key_up" and row["key"] == wrong]
                assert ups and ups[0] < index, ("mutation logged before the wrong key release", owner)
                assert not any(row["kind"] == "key_down" and row["key"] not in {"Shift_L", "Shift_R"}
                               for row in owner[index + 1:]), ("key pressed after the mutation", owner)
            expected = text[:typo_index] + wrong
            if mutation and mutation["kind"] == "text":
                expected += mutation.get("append", "!")
            assert actual[TARGET] == expected, (actual, expected)
            assert actual[SIBLING] == "", actual
            assert not any(row["kind"] == "text" for row in sink), sink
            assert not x11.keys_down() and x11.keyboard_mapping() == original_keymap, case
            names = [row["key"] for row in timed_keys(owner)[::2]]
            assert "BackSpace" not in names, names
            print(f"PASS {case}: stopped before backspace, field kept {expected!r}", flush=True)

        def timed_focus_hold(case, switch, *, when="down"):
            text = SAMPLES[0]
            # Switch on the first real character, never on Shift, so the target
            # has already received the key press before focus moves.
            options = dict(switch=switch, switch_when=when, switch_key=text[0])
            if switch == "sink":
                options["sink_xid"] = windows["sink"]["xid"]
            prepare(case, **options)
            reply = mcp.tool("act", request_id=case, target=observe(),
                             action=timed_action(text, "keys", speed=1.0, seed=42, typo=False),
                             timeout_ms=10000)
            error, details = reply["error"], reply["error"]["details"]
            assert error["code"] in {"DRIVER.FOCUS_LOST", "DRIVER.UNKNOWN_EFFECT"}, reply
            assert (details.get("helper_code") == "focus_owner_changed"
                    or details.get("cause") == "focused_element_changed"), reply
            assert reply["effect"] == "applied", reply
            timing = details["input_timing"]
            assert 1 <= timing["delivered"] < timing["strokes"], timing
            assert timing["held_released"] is True, timing
            assert not x11.keys_down() and x11.keyboard_mapping() == original_keymap, case
            timed_trigger_between(rows("owner", case), rows("sink", case), text[0])
            actual, _owner, sink = timed_readback(case)
            assert actual[SIBLING] == "" and actual[TARGET] == text[:timing["delivered"]], (actual, timing)
            assert not any(row["kind"] == "text" for row in sink), sink
            print(f"PASS {case}: {switch} focus change during hold, "
                  f"{timing['delivered']}/{timing['strokes']} strokes", flush=True)

        def held_stroke(role, case):
            keys = [row for row in rows(role, case) if row["kind"] in {"key_down", "key_up"}
                    and row["key"] not in {"Shift_L", "Shift_R"}]
            return keys[-1]["keycode"] if keys and keys[-1]["kind"] == "key_down" else None

        def timed_cancel(case):
            text = SAMPLES[0]
            prepare(case)
            pending = mcp.tool("act", wait=False, request_id=case, target=observe(),
                               action=timed_action(text, "keys", speed=1.0, seed=42, typo=False),
                               timeout_ms=10000)

            def cancel_when_held():
                keycode = held_stroke("owner", case)
                if keycode is None or keycode not in x11.keys_down():
                    return None
                return keycode

            keycode = until(cancel_when_held, "a physically held key", seconds=10)
            held = x11.keys_down()
            require_cancel_held(keycode, held)
            emit(checks, "cancel_key_state", case=case, keycode=keycode, keys_down=held)
            mcp.send("notifications/cancelled", {"requestId": pending}, notification=True)
            reply = mcp.recv(pending)
            error, details = reply["error"], reply["error"]["details"]
            assert error["code"] == "DRIVER.CANCELLED", reply
            assert reply["effect"] == "applied", reply
            timing = details["input_timing"]
            assert timing["phase"] == "dispatch" and timing["held_released"] is True, details
            assert 1 <= timing["delivered"] < timing["strokes"], timing
            assert not x11.keys_down() and x11.keyboard_mapping() == original_keymap, case
            actual, _owner, sink = timed_readback(case)
            assert actual[SIBLING] == "" and actual[TARGET] == text[:timing["delivered"]], (actual, timing)
            print(f"PASS {case}: cancelled while holding, "
                  f"{timing['delivered']}/{timing['strokes']} strokes released", flush=True)

        def timed_budget(case, text, timeout_ms):
            prepare(case)
            reply = mcp.tool("act", request_id=case, target=observe(),
                             action=timed_action(text, "keys", speed=1.0, seed=18, typo=False),
                             timeout_ms=timeout_ms)
            assert not any(row["kind"].startswith("key_") for row in rows("owner", case)), reply
            error, details = reply["error"], reply["error"]["details"]
            assert error["code"] == "DRIVER.TIMEOUT" and reply["effect"] == "not_applied", reply
            assert details["dispatch_started"] is False, reply
            assert details["required_ms"] > details["remaining_ms"], reply
            timing = details["input_timing"]
            assert timing["schedule"] == "timed_typing_v1", details
            assert timing["delivered"] == 0 and timing["phase"] == "planning", details
            assert timing["held_released"] is True, details
            print(f"PASS {case}: {details['remaining_ms']} ms left, "
                  f"{details['required_ms']} ms required, zero keys", flush=True)

        def timed_saved_moved(case):
            text = SAMPLES[0]
            plan = typing_plan(text, 42, 1.0, False)
            prepare(case)
            spec = timed_action(text, "keys", speed=1.0, seed=42, typo=False)
            workflow_name = f"timed-{case}"
            save_typing(workflow_name, spec)
            state.with_suffix(".move").write_text("120,90")
            until(lambda: any(row["kind"] == "window_moved" for row in rows("owner", case)), "window move")
            x11.focus(windows["owner"]["xid"])
            result = mcp_call("run_workflow", name=workflow_name)
            assert result["status"] == "succeeded" and result["phase_timings"]["act"]["calls"] == 1, result
            backend = next(step for step in result["steps"] if step["id"] == "type")
            actual, owner, sink = timed_readback(case)
            assert actual == {TARGET: text, SIBLING: ""}, actual
            keys, holds, gaps = timed_measure(owner, plan)
            timing = timed_receipt(backend, plan, requested=False, applied=False,
                                   reason="disabled", seed=42)
            timed_event_receipt(timing, holds, gaps)
            timed_text_prefixes(owner, text)
            print(f"PASS {case}: saved workflow re-observed the moved window", flush=True)

        def timed_surfaces():
            help_text = subprocess.run([aad, "do", "type-text", "--help"], capture_output=True,
                                       text=True, timeout=30).stdout
            for flag in ("--interval-ms", "--human", "--speed", "--seed", "--typo-correction"):
                assert flag in help_text, (flag, help_text)
            listing = mcp.recv(mcp.send("tools/list", {}))
            tools = {tool["name"]: tool for tool in listing["tools"]}
            schema = json.dumps(tools["control_act"]["inputSchema"])
            for name in ("interval_ms", "typo_correction", "speed", "seed"):
                assert f'"{name}"' in schema, (name, schema)
            emit(checks, "surfaces", help=help_text, act_schema=tools["control_act"]["inputSchema"])
            print("PASS timed-surfaces: CLI help and MCP act schema expose both timing shapes", flush=True)

        def timed_group():
            check("timed-pairing-self-test", lambda _case: pairing_self_test())
            check("timed-surfaces", lambda _case: timed_surfaces())
            for via in ("cli", "control", "mcp", "steps", "saved", "recipe"):
                check(f"timed-public-{via}", timed_complete, SAMPLES[0], "keys", via=via,
                      speed=1.0, seed=42, typo=True)
            check("timed-typo-hit", timed_typo_hit)
            check("timed-typo-off", timed_typo_off)
            check("timed-unicode", timed_complete, SAMPLES[1], "unicode", speed=1.0, seed=42, typo=False)
            check("timed-defaults", timed_defaults)
            check("timed-speed", lambda _case: timed_speed_compare())
            check("timed-repeat", lambda _case: timed_repeat())
            for name, mutation in (("caret", {"kind": "caret"}),
                                   ("selection", {"kind": "selection", "start": 0, "end": 99}),
                                   ("text", {"kind": "text", "append": "!"})):
                check(f"timed-correction-{name}", timed_correction_stop, mutation=mutation)
            check("timed-correction-sibling", timed_correction_stop, focus_to="sibling")
            check("timed-focus-hold-sink", timed_focus_hold, "sink")
            check("timed-focus-hold-sibling", timed_focus_hold, "sibling")
            check("timed-cancel-hold", timed_cancel)
            check("timed-budget", timed_budget, SAMPLES[0], 700)
            check("timed-saved-moved", timed_saved_moved)

        if group == "timed":
            timed_group()
            raised = fixture_exception()
            assert not raised, ("fixture raised an exception", raised)
            assert not failures, failures
            return

        for index, via in enumerate(("cli", "control", "mcp")):
            for mode, text in zip(("keys", "unicode"), SAMPLES):
                for interval in (50, 150):
                    check(f"fixed-{mode}-{interval}-{index + 1}", normal, text, mode, interval, via)
        check("fixed-inline-steps", normal, SAMPLES[0], "keys", 150, "steps")
        check("fixed-saved-workflow", normal, SAMPLES[1], "unicode", 50, "saved")
        check("fixed-durable-fallback", normal, SAMPLES[1], "unicode", 50, "durable-fallback")
        check("fixed-recipe-with-set", normal, SAMPLES[1], "unicode", 50, "recipe")
        for case, count, interval, timeout in (
            ("fixed-100-characters", 100, 50, 30000),
            ("fixed-100-characters-default-timeout", 100, 50, None),
            ("fixed-50-characters-default-timeout", 50, 150, None),
            ("fixed-120-characters", 120, 50, 30000),
            ("fixed-34-characters-9500ms", 34, 50, 9500),
            ("fixed-35-characters-9500ms", 35, 50, 9500),
        ):
            check(case, normal, "a" * count, "unicode", interval, timeout_ms=timeout, timing_outliers=count // 20)
        check("fixed-two-long-steps", long_workflow)
        for case in ("sibling", "other-window", "cancel", "saved-cancel"):
            check(case, interrupted)
            if case in {"cancel", "saved-cancel"}:
                check(f"{case}-recovered", normal, "a汉b", "unicode", 50)
        check("budget", denied_budget, "a汉b", 750, 700)
        # Leave enough request time to launch, then vary the time left at the
        # helper's first handshake independently of the AT-SPI startup cost.
        check("budget-after-startup", denied_budget, "a汉b", 750, 2800,
              at_first_ack=True, helper_start_remaining_ms=1500)
        check("budget-intermediate-barrier", denied_budget, "a汉", 50, 1350,
              at_first_ack=True, helper_start_remaining_ms=410, queue_delay_ms=150)
        check("budget-two-intermediate-barriers", denied_budget, "ab汉", 50, 1650,
              at_first_ack=True, helper_start_remaining_ms=710, queue_delay_ms=220, queue_delay_strokes=2)
        check("timeout-after-dispatch", timeout_after_dispatch)
        check("compact-confirmation-expired", compact_confirmation_expired)
        check("delayed-intermediate-key", delayed_text, "a汉", 50, 1350, helper_start_remaining_ms=710)
        check("delayed-two-intermediate-keys", delayed_text, "ab汉", 50, 1900,
              helper_start_remaining_ms=1050, queue_delay_ms=220, queue_delay_strokes=2)
        check("delayed-final-key", delayed_text, "汉", 150, 1500, pause_before_first_stroke=True)
        check("delayed-35-characters", delayed_text, "ab" + "a" * 32 + "汉", 50, 10520,
              helper_start_remaining_ms=9950, queue_delay_ms=220, queue_delay_strokes=2)
        raised = fixture_exception()
        assert not raised, ("fixture raised an exception", raised)
        assert not failures, failures


if __name__ == "__main__":
    if sys.argv[1:2] == ["fixture"]:
        from gi.repository import GLib

        role = sys.argv[2]
        GLib.set_prgname(OWNER_APP if role == "owner" else "aad-type-interval-sink")
        fixture(role, Path(sys.argv[3]))
    elif sys.argv[1:2] == ["private"]:
        for current, caller in (("DISPLAY", "AAD_CALLER_DISPLAY"), ("XAUTHORITY", "AAD_CALLER_XAUTHORITY"),
                                ("DBUS_SESSION_BUS_ADDRESS", "AAD_CALLER_BUS")):
            assert os.environ[current] != os.environ[caller], current
        assert os.environ["DISPLAY"] != ":10"
        run(sys.argv[2], sys.argv[3], Path(sys.argv[4]), sys.argv[5])
    elif sys.argv[1:2] == ["self-test"]:
        pairing_self_test()
    else:
        parser = argparse.ArgumentParser(description=__doc__)
        parser.add_argument("aad", type=Path)
        parser.add_argument("helper", type=Path)
        parser.add_argument("output", type=Path)
        parser.add_argument("--group", choices=("default", "fixed", "timed"), required=True)
        parser.add_argument("--plan-probe", type=Path,
                            help="test-only typing_plan example built from this tree (required for --group timed)")
        parser.add_argument("--compare-default", type=Path, metavar="BASELINE_CHECKS_NDJSON",
                            help="compare default-group gaps with a saved default-group checks.ndjson")
        parser.add_argument("--lock", type=Path, default=Path("/tmp/aad-study-gui.lock"))
        parser.add_argument("--no-lock", action="store_true",
                            help="skip the shared GUI lock (never use while another GUI run is active)")
        args = parser.parse_args()
        if args.group == "timed" and args.plan_probe is None:
            parser.error("--plan-probe is required for --group timed")
        if args.compare_default is not None and args.group != "default":
            parser.error("--compare-default compares default-group gaps; use it with --group default")
        args.output.mkdir(parents=True)
        lock = None
        if args.group == "timed" and not args.no_lock:
            lock = args.lock.open("a")
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                raise SystemExit(f"GUI lock {args.lock} is held; the display is not handed over")
        root = Path(__file__).resolve().parents[2]

        def git(*arguments):
            try:
                return subprocess.run(["git", "-C", str(root), *arguments], capture_output=True,
                                      text=True, check=True).stdout.strip()
            except (OSError, subprocess.CalledProcessError):
                return ""

        def digest(path):
            return hashlib.sha256(path.read_bytes()).hexdigest()

        environment = {
            "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "group": args.group,
            "branch": git("rev-parse", "--abbrev-ref", "HEAD"),
            "commit": git("rev-parse", "HEAD"),
            "worktree_dirty": bool(git("status", "--porcelain")),
            "aad": str(args.aad.resolve(strict=True)),
            "aad_sha256": digest(args.aad.resolve(strict=True)),
            "aad_version": subprocess.run([str(args.aad.resolve(strict=True)), "--version"],
                                          capture_output=True, text=True).stdout.strip(),
            "helper": str(args.helper.resolve(strict=True)),
            "helper_sha256": digest(args.helper.resolve(strict=True)),
            "helper_describe": subprocess.run([str(args.helper.resolve(strict=True)), "describe"],
                                              capture_output=True, text=True).stdout.strip(),
            "caller_display": os.environ.get("DISPLAY", ""),
            "plan_probe": str(args.plan_probe.resolve(strict=True)) if args.plan_probe else "",
        }
        (args.output / "environment.json").write_text(json.dumps(environment, indent=2, sort_keys=True))
        env = dict(os.environ, AAD_CALLER_DISPLAY=os.environ.get("DISPLAY", ""),
                   AAD_CALLER_BUS=os.environ.get("DBUS_SESSION_BUS_ADDRESS", ""),
                   AAD_CALLER_XAUTHORITY=os.environ.get("XAUTHORITY", ""),
                   AAD_TYPING_PLAN_PROBE=(str(args.plan_probe.resolve(strict=True))
                                          if args.plan_probe else ""))
        command = ["xvfb-run", "-a", "-n", "170", "-s", "-screen 0 1024x768x24 -nolisten tcp",
                   "dbus-run-session", "--", sys.executable, str(Path(__file__).resolve()), "private",
                   str(args.aad.resolve(strict=True)), str(args.helper.resolve(strict=True)),
                   str(args.output.resolve()), args.group]
        subprocess.run(command, env=env, check=True, timeout=400 if args.group == "timed" else 150)
        if args.compare_default:
            for mode in ("keys", "unicode"):
                before, after = [median([gap for row in read_rows(path)
                                         if row["kind"] == "sample" and row["case"].startswith(f"default-{mode}-")
                                         for gap in row["gaps_ms"]])
                                 for path in (args.compare_default, args.output / "checks.ndjson")]
                assert abs(before - after) <= 8, (mode, before, after)
                print(f"PASS default {mode}: baseline median {before} ms, current {after} ms", flush=True)
