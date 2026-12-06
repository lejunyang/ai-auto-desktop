"""Offline negative probes for the AT-SPI `within` acceptance harness.

No display, D-Bus or real fixture is used.  Each test reproduces one way the
acceptance run could report a false pass and proves the harness now catches it:

* a phase that loses the reviewed AAD_BIN falls back to another binary;
* a reused artifact directory keeps an old PNG after a capture wrote nothing;
* a stock lookup accepts the identically named sales button;
* a control/MCP session observes a resource it never listed;
* the stale write probe captures or re-observes before the act, so the
  refusal only proves the observation is gone;
* a stale case's fixture truth is only kept in memory, so a failing probe
  loses the mutation state it is meant to explain;
* the pwsh7 dispatcher swallows a failing external exit code.
"""
import base64
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import verify_atspi_within as trial  # noqa: E402

PWSH_CANDIDATES = [
    os.environ.get("PWSH"),
    "/data00/home/lejunyang/.cache/aad-picker-239/pwsh-package/opt/microsoft/powershell/7/pwsh",
    shutil.which("pwsh"),
]
PWSH = next((path for path in PWSH_CANDIDATES if path and Path(path).is_file()), None)


def write_png(path, size=(2, 2), colour=(1, 2, 3)):
    from PIL import Image

    Image.new("RGB", size, colour).save(path)


def capture_payload(png):
    encoded = base64.b64encode(Path(png).read_bytes()).decode("ascii")
    from PIL import Image

    with Image.open(png) as image:
        width, height = image.size
    return {
        "path": str(png), "width": width, "height": height,
        "digest": hashlib.sha256(encoded.encode("ascii")).hexdigest(),
    }


class PhaseBinary(unittest.TestCase):
    def test_phase_env_keeps_the_reviewed_binary(self):
        with tempfile.TemporaryDirectory() as temp:
            work = Path(temp)
            for name in ("runtime", "config", "cache", "data"):
                (work / name).mkdir()
            reviewed = work / "reviewed-aad"
            reviewed.write_bytes(b"reviewed")
            env = trial.phase_env({
                "PATH": "/usr/bin", "AAD_BIN": "/stale/aad",
                "AAD_LINUX_XTEST_HELPER": "/stale/helper",
            }, work, reviewed)
            self.assertEqual(env["AAD_BIN"], str(reviewed.resolve()))
            self.assertEqual(env["PATH"], "/usr/bin")
            self.assertNotIn("AAD_LINUX_XTEST_HELPER", env)

    def test_phase_identity_rejects_a_different_binary(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            reviewed = out / "reviewed-aad"
            reviewed.write_bytes(b"reviewed")
            other = out / "other-aad"
            other.write_bytes(b"other")
            expected = trial.aad_identity(reviewed)["sha256"]
            with self.assertRaises(AssertionError):
                trial.record_aad_identity(out, "cases", other, expected)
            identity = trial.record_aad_identity(out, "cases", reviewed, expected)
            self.assertEqual(identity["sha256"], expected)
            self.assertTrue((out / "aad-cases.json").is_file())


class CaptureFreshness(unittest.TestCase):
    def test_capture_requires_a_png_written_this_run(self):
        with tempfile.TemporaryDirectory() as temp:
            png = Path(temp) / "cli-stock.png"
            write_png(png)
            payload = capture_payload(png)

            recorded = []

            def wrote_nothing(label, arguments):
                recorded.append(list(arguments))
                return 0, payload

            with self.assertRaisesRegex(
                    AssertionError, "capture reported success but wrote no PNG"):
                trial.cli_capture("probe", ["resource"], png, runner=wrote_nothing)

            self.assertEqual(len(recorded), 1)
            self.assertEqual(recorded[0][-2], "--out")
            self.assertEqual(recorded[0][-1], png)

    def test_capture_accepts_the_new_file_and_its_reply(self):
        with tempfile.TemporaryDirectory() as temp:
            png = Path(temp) / "cli-stock.png"

            def writes_file(label, arguments):
                write_png(png, size=(3, 4), colour=(21, 108, 219))
                return 0, capture_payload(png)

            pixels = trial.cli_capture("probe", ["resource"], png, runner=writes_file)
            self.assertEqual(pixels["dimensions"], [3, 4])
            self.assertGreater(pixels["stock_pixels"], 0)


class StockIdentity(unittest.TestCase):
    def nodes(self):
        provenance = {"bus_name": ":1.7"}
        return [
            {"node_id": "w", "parent_id": None, "role": "application",
             "name": "win", "provenance": provenance},
            {"node_id": "s", "parent_id": "w", "role": "panel", "name": "销售面板",
             "provenance": {**provenance, "object_path": "/sales"}},
            {"node_id": "k", "parent_id": "w", "role": "panel", "name": "库存面板",
             "provenance": {**provenance, "object_path": "/stock"}},
            {"node_id": "bs", "parent_id": "s", "role": "push_button", "name": "详情",
             "provenance": {**provenance, "object_path": "/sales/btn"}},
            {"node_id": "bk", "parent_id": "k", "role": "push_button", "name": "详情",
             "provenance": {**provenance, "object_path": "/stock/btn"}},
        ]

    def test_stock_selection_rejects_a_sales_button(self):
        nodes = self.nodes()
        container, expected = trial.stock_button_in_tree(nodes)
        self.assertEqual(container["node_id"], "k")
        self.assertEqual(expected["node_id"], "bk")
        trial.assert_same_native(nodes[4], expected)
        with self.assertRaises(AssertionError):
            trial.assert_same_native(nodes[3], expected)

    def test_duplicate_stock_container_is_rejected(self):
        nodes = self.nodes() + [
            {"node_id": "k2", "parent_id": "w", "role": "panel", "name": "库存面板",
             "provenance": {"bus_name": ":1.7", "object_path": "/stock2"}},
        ]
        with self.assertRaises(AssertionError):
            trial.stock_button_in_tree(nodes)


class FakeControl:
    def __init__(self, resources):
        self.resources = resources

    def data(self, method, **arguments):
        assert method == "targets", method
        return {"resources": self.resources}


class FakeMcp:
    def __init__(self, resources):
        self.resources = resources

    def call(self, name, arguments):
        assert name == "control_targets", name
        return {"resources": self.resources}, []


class SessionRegistration(unittest.TestCase):
    def test_unlisted_resource_is_rejected(self):
        with self.assertRaises(AssertionError):
            trial.register_targets(FakeControl([]), "r1", 42)
        with self.assertRaises(AssertionError):
            trial.register_targets(
                FakeControl([{"resource_id": "r1", "metadata": {"process_id": 7}}]), "r1", 42)
        listed = trial.register_targets(
            FakeControl([{"resource_id": "r1", "metadata": {"process_id": 42}}]), "r1", 42)
        self.assertEqual(listed["resource_id"], "r1")

    def test_unlisted_mcp_resource_is_rejected(self):
        with self.assertRaises(AssertionError):
            trial.register_mcp_targets(FakeMcp([]), "r1", 42)
        listed = trial.register_mcp_targets(
            FakeMcp([{"resource_id": "r1", "metadata": {"process_id": 42}}]), "r1", 42)
        self.assertEqual(listed["resource_id"], "r1")


class FakeStaleControl:
    """Records control requests and answers with a refused stale write."""

    def __init__(self):
        self.sent = []

    def mark(self):
        return len(self.sent)

    def since(self, mark):
        return list(self.sent[mark:])

    def tool(self, method, **arguments):
        self.sent.append({"operation": {"method": method, **arguments}})
        return {"error": {"code": "DRIVER.STALE_SNAPSHOT"}, "effect": "not_applied"}


class StaleActOrder(unittest.TestCase):
    """The act must be the first request after the rename/move/replace."""

    def probe(self, mutate):
        with tempfile.TemporaryDirectory() as temp:
            return trial.stale_act_probe(
                FakeStaleControl(), {"node_id": "n"}, mutate,
                Path(temp) / "presses.jsonl")

    def test_capture_before_the_act_is_rejected(self):
        client = FakeStaleControl()

        def mutate_then_capture():
            client.tool("capture", target={"node_id": "n"})

        with tempfile.TemporaryDirectory() as temp:
            with self.assertRaises(AssertionError):
                trial.stale_act_probe(
                    client, {"node_id": "n"}, mutate_then_capture,
                    Path(temp) / "presses.jsonl")

    def test_reobserve_before_the_act_is_rejected(self):
        client = FakeStaleControl()

        def mutate_then_observe():
            client.tool("observe", resource_id="r")

        with tempfile.TemporaryDirectory() as temp:
            with self.assertRaises(AssertionError):
                trial.stale_act_probe(
                    client, {"node_id": "n"}, mutate_then_observe,
                    Path(temp) / "presses.jsonl")

    def test_the_act_alone_is_accepted(self):
        acted, sequence = self.probe(lambda: None)
        self.assertEqual(sequence, ["act"])
        self.assertEqual(acted["error"]["code"], "DRIVER.STALE_SNAPSHOT")
        self.assertEqual(acted["effect"], "not_applied")

    def test_sequence_checker_rejects_a_request_before_the_act(self):
        self.assertEqual(
            trial.request_sequence([{"operation": {"method": "act"}}]), ["act"])
        for wrong in ("capture", "observe", "find"):
            with self.assertRaises(AssertionError):
                trial.assert_stale_act_is_immediate([
                    {"operation": {"method": wrong}},
                    {"operation": {"method": "act"}},
                ])


class TruthPersistence(unittest.TestCase):
    """Each fixture phase must reach disk before a probe can fail."""

    def fixture(self, root):
        path = root / "fixture"
        path.write_text(
            f"#!{sys.executable}\n"
            "import json, sys\n"
            "mode = sys.argv[2]\n"
            "print(json.dumps({'phase': 'before', 'mode': mode}), flush=True)\n"
            "sys.stdin.readline()\n"
            "phase = 'unexpected' if mode == 'bad-after' else 'after'\n"
            "print(json.dumps({'phase': phase, 'mode': mode}), flush=True)\n")
        path.chmod(0o755)
        return path

    def test_before_and_after_are_saved_at_the_read_boundary(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            out = root / "out"
            out.mkdir()
            fixture = self.fixture(root)
            stale = out / "cases-rename-act-truth.json"
            stale.write_text('{"before": "stale"}')
            process, _, truth = trial.launch_cases(out, fixture, "rename", "act")
            try:
                saved = json.loads(truth.read_text())
                self.assertEqual(saved, {"before": {"phase": "before", "mode": "rename"}})
                after = trial.mutate_cases(process, "rename", truth)
                saved = json.loads(truth.read_text())
                self.assertEqual(saved["before"]["phase"], "before")
                self.assertEqual(saved["after"], after)
            finally:
                trial.stop_process(process)

    def test_after_is_saved_before_the_phase_assertion(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            out = root / "out"
            out.mkdir()
            fixture = self.fixture(root)
            process, _, truth = trial.launch_cases(out, fixture, "bad-after", "act")
            try:
                with self.assertRaises(AssertionError):
                    trial.mutate_cases(process, "bad-after", truth)
                saved = json.loads(truth.read_text())
                self.assertEqual(saved["after"]["phase"], "unexpected")
            finally:
                trial.stop_process(process)


class PowerShellDispatch(unittest.TestCase):
    @unittest.skipUnless(PWSH, "pwsh7 is not available")
    def test_wrapper_returns_the_external_exit_code(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            stub = root / "stub-python"
            stub.write_text("#!/bin/sh\nexit 7\n")
            stub.chmod(0o755)
            result = subprocess.run([
                PWSH, "-NoProfile", "-File", str(HERE / "verify-atspi-within.ps1"),
                "-Suite", "X11", "-Artifacts", str(root / "out"),
                "-Python", str(stub), "-LockFile", str(root / "gui.lock"),
            ], capture_output=True, text=True, timeout=120)
            self.assertEqual(result.returncode, 7,
                             (result.returncode, result.stdout, result.stderr))
            self.assertTrue((root / "out").is_dir())


if __name__ == "__main__":
    unittest.main()
