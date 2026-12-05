"""Negative checks for the GTK acceptance criteria; no display is used."""
import copy
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from verify_x11_timed_scroll import (verify_default_rows, verify_speed_samples,
                                    verify_group_progress, verify_group_interruption, verify_event_timing)


class AcceptanceChecks(unittest.TestCase):
    def test_default_requires_exact_initial_and_final_rows(self):
        before = {"target": {"first_visible_index": 1}, "comparison": {"first_visible_index": 24}}
        after = {"target": {"first_visible_index": 6}, "comparison": {"first_visible_index": 24}}
        verify_default_rows(before, after)
        for phase, label, wrong in ((0, "target", 2), (0, "comparison", 23),
                                    (1, "target", 5), (1, "target", 7), (1, "comparison", 25)):
            states = copy.deepcopy([before, after])
            states[phase][label]["first_visible_index"] = wrong
            with self.subTest(phase=phase, label=label, wrong=wrong), self.assertRaises(AssertionError):
                verify_default_rows(*states)

    def samples(self):
        return [{"name": f"speed-{speed}-{attempt}",
                 "receive_gaps_ms": [700 + gap for gap in ([32, 33] if speed == 1 else [16, 17])],
                 "reply": {"backend_result": {
                     "input_timing": {"seed": 42, "speed": speed, "intervals_ms": [32, 33] if speed == 1 else [16, 17]},
                     "input": {"input_progress": {"check_ms": [700, 700, 700], "barrier_wait_ms": [0, 0, 0]}}}}}
                for attempt in range(5) for speed in (1, 2)]

    def test_both_speeds_must_repeat_their_plan(self):
        for speed in (1, 2):
            samples = self.samples()
            samples[speed - 1]["reply"]["backend_result"]["input_timing"]["intervals_ms"][0] += 1
            with self.subTest(speed=speed), self.assertRaises(AssertionError):
                verify_speed_samples(samples)

    def test_speed_plan_must_scale(self):
        samples = self.samples()
        for row in samples[1::2]:
            row["reply"]["backend_result"]["input_timing"]["intervals_ms"] = [32, 33]
        with self.assertRaises(AssertionError):
            verify_speed_samples(samples)

    def test_application_receipt_must_show_speed_ordering(self):
        samples = self.samples()
        self.assertEqual(verify_speed_samples(samples)["speed_ordering"], "passed")
        for row in samples[1::2]:
            row["receive_gaps_ms"] = [740, 740]
        self.assertEqual(verify_speed_samples(samples)["speed_ordering"], "failed")

    def test_barrier_only_deducts_wait_exceeding_the_planned_interval(self):
        events = [{"gdk_time_ms": ms, "received_monotonic_ns": (ms + 2) * 1_000_000}
                  for ms in (100, 135, 270)]
        timing = {"intervals_ms": [32, 33]}
        progress = {"check_ms": [700, 1, 1], "barrier_wait_ms": [20, 130, 0]}
        verify_event_timing(events, [35, 135], timing, progress)
        # Subtracting the entire barrier would incorrectly accept this short gap.
        with self.assertRaises(AssertionError):
            verify_event_timing(events, [15, 135], timing, progress)
        with self.assertRaises(AssertionError):
            verify_event_timing(events, [35, 135], timing, {**progress, "barrier_wait_ms": [0, 0, 0]})

    def test_each_event_rejects_receipt_backlog_even_with_equal_neighbor_delays(self):
        progress = {"check_ms": [700, 1], "barrier_wait_ms": [0, 0]}
        timing = {"intervals_ms": [32]}
        events = [{"gdk_time_ms": ms, "received_monotonic_ns": (ms + 180) * 1_000_000}
                  for ms in (100, 134)]
        with self.assertRaises(AssertionError):
            verify_event_timing(events, [34], timing, progress)
        # The server's uint32 timestamp can wrap within a run.
        for event in events:
            event["received_monotonic_ns"] = (event["gdk_time_ms"] + 2**32 + 3) * 1_000_000
        verify_event_timing(events, [34], timing, progress)

    def test_n3_requires_complete_bounded_delivery_and_light_group_interiors(self):
        progress = {"delivered": 4, "attempted": 4, "total": 4,
                    "check_ms": [300, 1, 1, 300], "dispatch_ms": [600, 634, 668, 1000]}
        verify_group_progress(progress, 4)
        for field, value in (("delivered", 3), ("attempted", 3), ("total", 30),
                             ("check_ms", [300, 300, 1, 300]), ("dispatch_ms", [600, 634, 668, 6750])):
            with self.subTest(field=field), self.assertRaises(AssertionError):
                verify_group_progress({**progress, field: value}, 4)

    def test_n3_move_allows_only_two_group_interior_misdeliveries(self):
        before = {"comparison": {"first_visible_index": 24}}
        moved = {"comparison": {"first_visible_index": 27}}
        progress = {"delivered": 3, "attempted": 3, "released": True}
        received = [{"list": name} for name in ("target", "comparison", "comparison")]
        verify_group_interruption("move", 1, progress, received, before, moved)
        verify_group_interruption("move", 3, progress, [{"list": "target"}] * 3, before, before)
        for changed, rows, after, result in (
            (1, received + [{"list": "comparison"}], moved, {**progress, "delivered": 4, "attempted": 4}),
            (3, received, moved, progress),
            (1, received, before, progress),
            (1, received, moved, {**progress, "released": False}),
        ):
            with self.subTest(changed=changed, rows=rows), self.assertRaises(AssertionError):
                verify_group_interruption("move", changed, result, rows, before, after)

    def test_early_failure_does_not_count_previous_run(self):
        with tempfile.TemporaryDirectory(dir="target") as directory:
            output = Path(directory)
            (output / "checks.ndjson").write_text('{"name":"old-run","status":"passed"}\n')
            (output / "fixture-stalls.ndjson").write_text('{"trial":99,"start_ns":1,"end_ns":2}\n')
            env = {**os.environ, "DISPLAY": ":10"}  # Rejected before any GUI process can start.
            child = subprocess.run([sys.executable, str(Path(__file__).with_name("verify_x11_timed_scroll.py")),
                                    "/unused-aad", "/unused-helper", directory], env=env, capture_output=True)
            self.assertNotEqual(child.returncode, 0)
            summary = json.loads((output / "summary.json").read_text())
            self.assertEqual((summary["passed"], summary["failed"]), (0, 1))
            self.assertEqual(summary["fixture_stalls"], [])


if __name__ == "__main__":
    unittest.main()
