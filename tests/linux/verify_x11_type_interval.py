"""Read real GTK key events and AT-SPI text in a private Xvfb/D-Bus session."""
import argparse
from contextlib import ExitStack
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

from verify_x11_element_focus import MCP, PROVIDER, X11, emit, fixture, install_helper_proxy, read_rows, stop, until

TARGET = "Target entry"
SIBLING = "Sibling entry"
SAMPLES = ("AaLLoo!!, .? Zz", "你好，世界！你好。")
OWNER_APP = "aad-type-interval-owner"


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
        if group == "fixed":
            os.environ["AAD_LINUX_XTEST_HELPER"] = install_helper_proxy(state, helper)
        logs = {role: root / f"gtk-{role}.ndjson" for role in ("owner", "sink")}
        checks = stack.enter_context((out / "checks.ndjson").open("w"))
        rpc = stack.enter_context((out / "mcp.ndjson").open("w"))
        diagnostics = stack.enter_context((out / "diagnostics.log").open("w"))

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
    else:
        parser = argparse.ArgumentParser(description=__doc__)
        parser.add_argument("aad", type=Path)
        parser.add_argument("helper", type=Path)
        parser.add_argument("output", type=Path)
        parser.add_argument("--group", choices=("default", "fixed"), required=True)
        parser.add_argument("--compare-default", type=Path, metavar="BASELINE_CHECKS_NDJSON")
        args = parser.parse_args()
        args.output.mkdir(parents=True)
        env = dict(os.environ, AAD_CALLER_DISPLAY=os.environ.get("DISPLAY", ""),
                   AAD_CALLER_BUS=os.environ.get("DBUS_SESSION_BUS_ADDRESS", ""),
                   AAD_CALLER_XAUTHORITY=os.environ.get("XAUTHORITY", ""))
        command = ["xvfb-run", "-a", "-n", "170", "-s", "-screen 0 1024x768x24 -nolisten tcp",
                   "dbus-run-session", "--", sys.executable, str(Path(__file__).resolve()), "private",
                   str(args.aad.resolve(strict=True)), str(args.helper.resolve(strict=True)),
                   str(args.output.resolve()), args.group]
        subprocess.run(command, env=env, check=True, timeout=150)
        if args.compare_default:
            for mode in ("keys", "unicode"):
                before, after = [median([gap for row in read_rows(path)
                                         if row["kind"] == "sample" and row["case"].startswith(f"default-{mode}-")
                                         for gap in row["gaps_ms"]])
                                 for path in (args.compare_default, args.output / "checks.ndjson")]
                assert abs(before - after) <= 8, (mode, before, after)
                print(f"PASS default {mode}: baseline median {before} ms, current {after} ms", flush=True)
