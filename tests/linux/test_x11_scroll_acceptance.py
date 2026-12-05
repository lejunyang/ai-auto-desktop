"""Negative checks for the GTK acceptance criteria; no display is used."""
import copy
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from verify_x11_timed_scroll import verify_default_rows, verify_speed_samples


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
                     "input": {"input_progress": {"check_ms": [700, 700, 700]}}}}}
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

    def test_early_failure_does_not_count_previous_run(self):
        with tempfile.TemporaryDirectory(dir="target") as directory:
            output = Path(directory)
            (output / "checks.ndjson").write_text('{"name":"old-run","status":"passed"}\n')
            env = {**os.environ, "DISPLAY": ":10"}  # Rejected before any GUI process can start.
            child = subprocess.run([sys.executable, str(Path(__file__).with_name("verify_x11_timed_scroll.py")),
                                    "/unused-aad", "/unused-helper", directory], env=env, capture_output=True)
            self.assertNotEqual(child.returncode, 0)
            summary = json.loads((output / "summary.json").read_text())
            self.assertEqual((summary["passed"], summary["failed"]), (0, 1))


if __name__ == "__main__":
    unittest.main()
