"""Read GTK wheel events and final list state through the real public entry points."""
import argparse
from contextlib import ExitStack
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
from select import select
import statistics
import subprocess
import sys
import time
import traceback

from verify_x11_timed_click import Control, Mcp, process, run, schema_check, until

TITLE = "AAD X11 wheel baseline"
TARGET = "Wheel target container"
PROVIDER = "desktop.linux_atspi"
# GDK/helper/check timestamps are integer milliseconds (up to 3 ms rounding).
# Allow another 7 ms for the 1 ms handshake polling and X/GTK scheduling.
# This 10 ms bound stays below the shortest 12 ms speed=1/2 plan difference.
INTERVAL_JITTER_MS = 10


def barrier_overruns(timing, progress):
    # The barrier after detent i overlaps the interval before detent i+1.
    # Only its excess over that planned interval adds to the observed gap.
    return [max(0, wait - planned) for wait, planned in
            zip(progress["barrier_wait_ms"], timing["intervals_ms"])]


def adjusted_receive_gaps(result):
    backend = result["reply"]["backend_result"]
    progress, timing = backend["input"]["input_progress"], backend["input_timing"]
    return [gap - checked - excess for gap, checked, excess in
            zip(result["receive_gaps_ms"], progress["check_ms"][1:], barrier_overruns(timing, progress))]


def receive_latencies(events):
    # Xvfb's server timestamps use CLOCK_MONOTONIC, truncated to 32-bit ms.
    # Signed modular subtraction also handles the X timestamp wrapping.
    return [((event["received_monotonic_ns"] / 1e6 - event["gdk_time_ms"] + 2**31)
             % 2**32) - 2**31 for event in events]


def verify_event_timing(events, gaps, timing, progress, check_received=True):
    assert len(progress["barrier_wait_ms"]) == len(events), progress
    for gap, planned, checked, excess in zip(gaps, timing["intervals_ms"],
            progress["check_ms"][1:], barrier_overruns(timing, progress)):
        assert -3 <= gap - planned - checked - excess <= INTERVAL_JITTER_MS, (gap, planned, checked, excess)
    delays = receive_latencies(events)
    if check_received:
        assert all(-1 <= delay <= INTERVAL_JITTER_MS for delay in delays), delays
    return delays


class ScrollControl(Control):
    def request(self, method, sample=None, timeout=12000, **arguments):
        return super().request(method, sample, timeout=timeout, **arguments)


class Fixture:
    def __init__(self, child, events):
        self.child, self.events = child, events
        self.trial = 0
        assert select([child.stdout], [], [], 10)[0], "GTK window did not start"
        self.ready = json.loads(child.stdout.readline())
        assert self.ready["fixture"] == "ready", self.ready

    def command(self, command, **args):
        self.child.stdin.write((json.dumps({"command": command, **args}) + "\n").encode())
        assert select([self.child.stdout], [], [], 8)[0], command
        reply = json.loads(self.child.stdout.readline())
        assert reply["fixture"] == command, reply
        return reply["lists"]

    def reset(self, offset=0, horizontal=False):
        self.trial += 1
        return self.command("horizontal-reset" if horizontal else "reset",
                            trial=self.trial, offset=offset)

    def received(self):
        return [event for line in self.events.read_text().splitlines()
                if (event := json.loads(line))["trial"] == self.trial]


def target(control, resource, locator, sample=None):
    observed = control.call("observe", sample, resource_id=resource, max_nodes=500)
    assert not observed["truncated"], observed
    return control.call("find", sample, observation_id=observed["observation_id"], locator=locator)["target"]


def action(speed=1, seed=42, direction="down", notches=3):
    return {"type": "scroll", "direction": direction, "notches": notches,
            "fraction": {"fx": 0.5, "fy": 0.5},
            "input_timing": {"speed": speed, "seed": seed}}


def verify_default_rows(before, after):
    assert before["target"]["first_visible_index"] == 1, before
    assert before["comparison"]["first_visible_index"] == 24, before
    assert after["target"]["first_visible_index"] == 6, after
    assert after["comparison"]["first_visible_index"] == 24, after


def verify_speed_samples(results):
    plans = {speed: [r["reply"]["backend_result"]["input_timing"] for r in results
                    if r["name"].startswith(f"speed-{speed}-")] for speed in (1, 2)}
    for speed, repeated in plans.items():
        assert len(repeated) == 5 and all(p == repeated[0] for p in repeated), (speed, repeated)
    # plan_scroll divides the seeded integer draw by speed, rounding half up.
    assert plans[2][0]["intervals_ms"] == [(ms + 1) // 2 for ms in plans[1][0]["intervals_ms"]], plans
    adjusted = {speed: [gap for r in results if r["name"].startswith(f"speed-{speed}-")
        for gap in adjusted_receive_gaps(r)]
        for speed in (1, 2)}
    pairs = [slow - fast for slow, fast in zip(adjusted[1], adjusted[2])]
    return {"plans": plans, "adjusted_gaps_ms": adjusted, "paired_savings_ms": pairs,
            "speed_ordering": "passed" if statistics.median(pairs) > 0 else "failed"}


def verify_group_progress(progress, count):
    assert progress["delivered"] == progress["attempted"] == progress["total"] == count, progress
    assert len(progress["check_ms"]) == len(progress["dispatch_ms"]) == count, progress
    assert progress["dispatch_ms"][-1] < 6750, progress  # 7 s, reserving 250 ms cleanup.
    # Group interiors use only the existing X11/ACK checks, not another tree read.
    assert all(ms < 100 for i, ms in enumerate(progress["check_ms"]) if i % 3), progress


def verify_group_interruption(mode, after_count, progress, received, before, after):
    delivered = progress["delivered"]
    assert progress["released"] and delivered == progress["attempted"] == len(received), progress
    assert after_count <= delivered <= 3, (mode, after_count, progress)
    assert all(e["list"] == "target" for e in received[:after_count]), received
    others = received[after_count:]
    assert len(others) <= 3 - after_count, received
    if mode == "move":
        assert all(e["list"] == "comparison" for e in others), received
        assert (after["comparison"] != before["comparison"]) == bool(others), (before, after, received)
    else:
        assert after["comparison"] == before["comparison"], (before, after)
        expected = "same-window-cover" if mode == "same-window-cover" else "target"
        assert all(e["list"] == expected for e in others), received


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("aad", type=Path)
    parser.add_argument("helper", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--baseline", action="store_true")
    parser.add_argument("--probe", action="store_true", help="only check the N3 30-detent budget")
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    (args.output / "checks.ndjson").write_text("")
    (args.output / "fixture-stalls.ndjson").write_text("")
    display = os.environ["DISPLAY"]
    assert re.fullmatch(r":[0-9]+", display) and int(display[1:]) >= 118, display
    assert os.environ["DBUS_SESSION_BUS_ADDRESS"] and Path(os.environ["XAUTHORITY"]).is_file()
    args.output.mkdir(parents=True, exist_ok=True)
    os.environ["AAD_LINUX_XTEST_HELPER"] = str(args.helper.resolve())
    events = args.output / "gtk-scroll-events.ndjson"
    events.touch()
    files = [args.aad, args.helper, Path(__file__).with_name("x11_scroll_fixture.py")]
    environment = {"display": display, "checkout": run("git", "rev-parse", "HEAD"),
                   "baseline": "115686f" if args.baseline else None,
                   "aad_version": run(args.aad, "--version"),
                   "helper": json.loads(run(args.helper, "describe")),
                   "sha256": {str(p): hashlib.sha256(p.read_bytes()).hexdigest() for p in files}}
    (args.output / "environment.json").write_text(json.dumps(environment, indent=2) + "\n")
    results = []
    with ExitStack() as stack:
        # A private display still shares the study's GUI reservation.
        lock = stack.enter_context(open("/tmp/aad-study-gui.lock", "a"))
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        errors = stack.enter_context((args.output / "processes.log").open("w"))
        log = stack.enter_context((args.output / "public-replies.ndjson").open("w", buffering=1))
        records = stack.enter_context((args.output / "samples.ndjson").open("w", buffering=1))
        completed = stack.enter_context((args.output / "checks.ndjson").open("w", buffering=1))
        checks = []

        def passed(name):
            check = {"name": name, "status": "passed"}
            completed.write(json.dumps(check) + "\n")
            checks.append(check)

        def check_sample(name, verify):
            # A timing failure must not prevent independent samples from
            # running. Keep it failed and return nonzero after the matrix.
            try:
                verify()
            except AssertionError as error:
                check = {"name": name, "status": "failed", "failure": str(error)}
                completed.write(json.dumps(check) + "\n")
                checks.append(check)
            else:
                passed(name)
        options = {"stdin": subprocess.PIPE, "stdout": subprocess.PIPE, "stderr": errors, "bufsize": 0}
        stack.enter_context(process(["xfwm4", "--compositor=off"], stdout=errors, stderr=errors))
        until(lambda: re.search("0x[1-9a-f]", run("xprop", "-root", "_NET_SUPPORTING_WM_CHECK")), "xfwm4")
        child = stack.enter_context(process([sys.executable, files[2], events], **options))
        fixture = Fixture(child, events)
        xid = run("xdotool", "search", "--pid", str(child.pid), "--name", TITLE).splitlines()[-1]
        run("xdotool", "windowactivate", "--sync", xid)

        def open_control():
            control = ScrollControl(stack.enter_context(process([args.aad, "control", "serve", "--allow-input",
                                                          "--provider", PROVIDER], **options)), log)
            resource = until(lambda: next((r["resource_id"] for r in control.call("targets", provider=PROVIDER)
                                          ["resources"] if r["metadata"]["process_id"] == child.pid), None), "GTK resource")
            return control, resource

        control, resource = open_control()
        locator = {"role": "scroll_pane", "name": TARGET}

        def verify(name, before, reply, requested, backend=None, partial=False, check_received_timing=True):
            after = fixture.command("read")
            received = fixture.received()
            times = [e["gdk_time_ms"] for e in received]
            gaps = [(b - a) % 2**32 for a, b in zip(times, times[1:])]
            receive_gaps = [(b["received_monotonic_ns"] - a["received_monotonic_ns"]) / 1e6
                            for a, b in zip(received, received[1:])]
            result = {"name": name, "trial": fixture.trial, "action": requested, "reply": reply,
                      "before": before, "after": after, "events": received,
                      "gdk_gaps_ms": gaps, "receive_gaps_ms": receive_gaps,
                      "receive_latency_ms": receive_latencies(received)}
            records.write(json.dumps(result) + "\n")
            results.append(result)
            assert all(e["list"] == "target" for e in received), received
            assert before["comparison"] == after["comparison"], (before, after)
            direction, count = requested["direction"], requested["notches"]
            assert all(e["direction"] == direction for e in received), received
            if partial:
                assert 0 < len(received) < count, received
            else:
                assert len(received) == count, (name, reply, received)
            if name.startswith("default-"):
                verify_default_rows(before, after)
            axis = "horizontal_offset_px" if direction in ("left", "right") else "vertical_offset_px"
            delta = after["target"][axis] - before["target"][axis]
            assert (delta > 0) == (direction in ("down", "right")) and delta != 0, (name, before, after)
            if backend is not None:
                timing, progress = backend["input_timing"], backend["input"]["input_progress"]
                assert timing["seed"] == requested["input_timing"]["seed"], timing
                assert timing["speed"] == requested["input_timing"]["speed"], timing
                verify_group_progress(progress, count)
                assert progress["delivered"] == len(received), progress
                assert progress["released"] == (direction in ("up", "down")), progress
                assert len(progress["check_ms"]) == count, progress
                verify_event_timing(received, gaps, timing, progress, check_received_timing)
            return result

        if args.probe:
            before = fixture.reset()
            requested = action(speed=2, notches=30)
            reply = control.read(control.request("act", "n3-thirty-probe",
                target=target(control, resource, locator), action=requested), "n3-thirty-probe")
            assert not reply.get("error"), reply
            verify("n3-thirty-probe", before, reply, requested, reply["data"]["backend_result"], check_received_timing=False)
            passed("n3-thirty-probe")
            control.call("close")
            summary = {"passed": 1, "failed": 0, "checks": checks}
            (args.output / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
            print(json.dumps(summary))
            return

        cases = [(None, attempt) for attempt in range(5)]
        if not args.baseline:
            cases += [(mode, attempt) for attempt in range(5) for mode in (1, 2)]
        for mode, attempt in cases:
            name = f"default-{attempt}" if mode is None else f"speed-{mode}-{attempt}"
            before = fixture.reset()
            anchor = target(control, resource, locator, name)
            requested = action(speed=mode or 1, notches=7 if mode else 3)
            if mode is None:
                del requested["input_timing"]
            reply = control.call("act", name, target=anchor, action=requested)
            check_sample(name, lambda: verify(name, before, reply, requested, reply["backend_result"] if mode else None))
        if not args.baseline:
            speed_check = verify_speed_samples(results)
            plans = speed_check["plans"]
            (args.output / "speed-check.json").write_text(json.dumps(speed_check, indent=2) + "\n")
            def speed_ordering():
                assert speed_check["speed_ordering"] == "passed", speed_check
            check_sample("paired-speed-and-seed", speed_ordering)
            before = fixture.reset()
            requested = action(seed=43)
            reply = control.call("act", target=target(control, resource, locator), action=requested)
            def different_seed():
                verify("different-seed", before, reply, requested, reply["backend_result"])
                assert reply["backend_result"]["input_timing"]["intervals_ms"] != plans[1][0]["intervals_ms"][:2]
            check_sample("different-seed", different_seed)
            before = fixture.reset(offset=600)
            requested = action(direction="up", notches=1)
            reply = control.call("act", target=target(control, resource, locator), action=requested)
            check_sample("up-one", lambda: verify("up-one", before, reply, requested, reply["backend_result"]))

            anchor = target(control, resource, locator)
            control.call("observe", resource_id=resource)
            before = fixture.reset()
            stale = control.read(control.request("act", target=anchor, action=action()), "stale")
            assert stale["error"] and stale["effect"] == "not_applied", stale
            assert fixture.command("read") == before and not fixture.received()
            records.write(json.dumps({"name": "stale-reference", "reply": stale}) + "\n")
            results.append({"name": "stale-reference", "reply": stale})
            passed("stale-reference")

            before = fixture.reset()
            short = control.read(control.request("act", timeout=220, target=target(control, resource, locator),
                                                 action=action(notches=30)), "short")
            assert short["error"] and short["effect"] == "not_applied", short
            assert fixture.command("read") == before and not fixture.received()
            records.write(json.dumps({"name": "short-budget", "reply": short}) + "\n")
            results.append({"name": "short-budget", "reply": short})
            passed("short-budget")

            for count in (1, 2, 3, 4, 7, 30):
                for speed in (1, 2):
                    before = fixture.reset()
                    name = f"n3-{count}-speed-{speed}"
                    requested = action(speed=speed, notches=count)
                    def group_sample():
                        reply = control.call("act", name, target=target(control, resource, locator), action=requested)
                        verify(name, before, reply, requested, reply["backend_result"])
                    check_sample(name, group_sample)
                    delivered_events = fixture.received()
                    def no_extra_detents():
                        time.sleep(0.2)
                        assert fixture.received() == delivered_events, "detents after completion"
                    check_sample(name + "-no-extra-detents", no_extra_detents)

            interruptions = [("cancel", 1), ("cover", 1)] + [(mode, count)
                for mode in ("same-window-cover", "disable", "move") for count in (3, 1)]
            for interrupt, after_count in interruptions:
                before = fixture.reset()
                name = f"{interrupt}-after-{after_count}"
                requested = action(speed=0.5, notches=30)
                if interrupt != "cancel":
                    fixture.command("arm-interruption", mode=interrupt, after=after_count)
                ticket = control.request("act", name, target=target(control, resource, locator), action=requested)
                if interrupt == "cancel":
                    until(fixture.received, "first detent")
                    assert control.call("cancel", request_id=ticket)["cancellation_requested"]
                reply = control.read(ticket, name)
                after, received = fixture.command("read"), fixture.received()
                result = {"name": name, "trial": fixture.trial, "action": requested, "reply": reply,
                          "before": before, "after": after, "events": received, "mutation_after": after_count,
                          "receive_latency_ms": receive_latencies(received)}
                records.write(json.dumps(result) + "\n")
                results.append(result)
                def interruption_sample():
                    assert reply["error"] and reply["effect"] == "unknown", reply
                    expected = {"cancel": "DRIVER.CANCELLED", "same-window-cover": "DRIVER.POINT_NOT_PROVEN",
                                "disable": "DRIVER.STALE_SNAPSHOT", "move": "DRIVER.STALE_SNAPSHOT"}
                    if interrupt == "cover":
                        assert reply["error"]["code"] == "DRIVER.UNKNOWN_EFFECT", reply
                        assert reply["error"]["details"]["helper_code"] == "target_point_mismatch", reply
                    else:
                        assert reply["error"]["code"] == expected[interrupt], (interrupt, reply)
                    progress = reply["error"]["details"]["input_progress"]
                    assert progress["released"] and progress["delivered"] == progress["attempted"] < 30, reply
                    if interrupt != "cancel":
                        mutations = [json.loads(line) for line in (args.output / "gtk-mutations.ndjson").read_text().splitlines()]
                        assert any(m["trial"] == fixture.trial and m["mode"] == interrupt and m["after"] == after_count for m in mutations), mutations
                    verify_group_interruption(interrupt, after_count, progress, received, before, after)
                check_sample(name, interruption_sample)
                def received_on_time():
                    assert all(-1 <= delay <= INTERVAL_JITTER_MS for delay in result["receive_latency_ms"]), result
                check_sample(name + "-receipt-timing", received_on_time)
                def no_extra_interrupted_detents():
                    time.sleep(0.2)
                    assert fixture.received() == result["events"], "detents after interruption"
                check_sample(name + "-no-extra-detents", no_extra_interrupted_detents)
                if interrupt == "cover":
                    fixture.command("uncover")
                elif interrupt == "same-window-cover":
                    fixture.command("same-window-uncover")

            control.call("close")
            before = fixture.reset()
            cli = json.loads(run(args.aad, "do", "scroll", resource, "--name", TARGET, "--human",
                                 "--direction", "down", "--notches", "3", "--seed", "42", "--speed", "1"))
            check_sample("cli", lambda: verify("cli", before, cli, action(), cli["result"]["backend_result"]))
            mcp = Mcp(stack.enter_context(process([args.aad, "mcp", "--allow-input"], **options)), log)
            mcp.rpc("initialize", {"protocolVersion": "2024-11-05", "capabilities": {},
                                   "clientInfo": {"name": "timed-scroll-fixture", "version": "1"}})
            for tool in mcp.rpc("tools/list", {})["tools"]:
                schema_check(tool["inputSchema"])
            mcp.tool("control_targets", {"provider": PROVIDER})
            observed = mcp.tool("control_observe", {"resource_id": resource})["data"]
            anchor = mcp.tool("control_find", {"observation_id": observed["observation_id"], "locator": locator})["data"]["target"]
            before = fixture.reset()
            reply = mcp.tool("control_act", {"target": anchor, "action": action()})
            check_sample("mcp-act", lambda: verify("mcp-act", before, reply, action(), reply["data"]["backend_result"]))
            step = {"id": "scroll", "app": {"process": "x11_scroll_fixture.py", "provider": PROVIDER},
                    "locator": locator, "action": action()}
            before = fixture.reset()
            inline = mcp.tool("run_steps", {"steps": [step]})
            def inline_sample():
                verify("mcp-inline", before, inline, action())
                assert inline["steps"][0]["input_timing"]["seed"] == 42, inline
            check_sample("mcp-inline", inline_sample)
            mcp.tool("save_workflow", {"name": "timed_scroll_fixture", "steps": [step]})
            described = mcp.tool("describe_workflow", {"name": "timed_scroll_fixture"})
            assert described["actions"][0]["parameters"]["input_timing"] == action()["input_timing"], described
            fixture.command("move")
            before = fixture.reset()
            replay = mcp.tool("run_workflow", {"name": "timed_scroll_fixture"})
            def mcp_replay_sample():
                verify("mcp-replay-moved", before, replay, action())
                assert replay["status"] == "succeeded" and replay["steps"][0]["input_timing"]["seed"] == 42, replay
            check_sample("mcp-replay-moved", mcp_replay_sample)
            mcp.tool("control_close", {})
            before = fixture.reset()
            replay = json.loads(run(args.aad, "run", "timed_scroll_fixture", "--permission", "desktop.input",
                                    "--permission", "desktop.observe"))
            def cli_replay_sample():
                verify("cli-replay-moved", before, replay, action())
                assert replay["step_input_timing"]["scroll"]["input_timing"]["seed"] == 42, replay
            check_sample("cli-replay-moved", cli_replay_sample)
            control, resource = open_control()
            fixture.command("horizontal")
            for direction, offset in (("right", 0), ("left", 600)):
                before = fixture.reset(offset, horizontal=True)
                requested = action(direction=direction)
                reply = control.call("act", target=target(control, resource, locator), action=requested)
                check_sample(direction, lambda: verify(direction, before, reply, requested, reply["backend_result"]))
            control.call("close")
        summary = {"passed": sum(c["status"] == "passed" for c in checks),
                   "failed": sum(c["status"] == "failed" for c in checks), "checks": checks, "display": display,
                   "gdk_gap_medians_ms": {mode: statistics.median([gap for r in results
                       if r["name"].startswith(mode) for gap in r.get("gdk_gaps_ms", [])])
                       for mode in (["default"] if args.baseline else ["default", "speed-1-", "speed-2-"])}}
        summary["fixture_stalls"] = [json.loads(line) for line in
            (args.output / "fixture-stalls.ndjson").read_text().splitlines()]
        if not args.baseline:
            summary["speed_ordering"] = speed_check["speed_ordering"]
            summary["validation_adjusted_medians_ms"] = {
                mode: statistics.median([gap for r in results if r["name"].startswith(mode)
                    for gap in adjusted_receive_gaps(r)])
                for mode in ("speed-1-", "speed-2-")}
        (args.output / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
        print(json.dumps(summary, indent=2))
        if summary["failed"]:
            raise SystemExit(1)


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        # Keep the failed run reviewable, including failures before the final summary.
        output = Path(sys.argv[3])
        completed = output / "checks.ndjson"
        checks = [json.loads(line) for line in completed.read_text().splitlines()] if completed.exists() else []
        checks.append({"name": "interrupted-check", "status": "failed", "failure": str(error)})
        summary = {"passed": sum(c["status"] == "passed" for c in checks), "checks": checks,
                   "failed": sum(c["status"] == "failed" for c in checks),
                   "failure": str(error), "traceback": traceback.format_exc()}
        stalls = output / "fixture-stalls.ndjson"
        summary["fixture_stalls"] = [json.loads(line) for line in stalls.read_text().splitlines()] if stalls.exists() else []
        output.mkdir(parents=True, exist_ok=True)
        (output / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
        raise
