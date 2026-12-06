#!/usr/bin/env python3
"""Read-only AT-SPI `within` lookup on an independent KWin Wayland session.

Run it through the pwsh7 dispatcher, which holds the exclusive GUI lock and
starts the private D-Bus session:

    pwsh -File tests/linux/verify-atspi-within.ps1 -Suite KWin -Artifacts /path/to/T7

No capture and no input are attempted: this only records what `aad find` sees
through the accessibility bus under Wayland.  The within-cases fixture is
reused from $OMEM_ARTIFACTS/fixtures/within-cases after verify_atspi_within.py
has built it, or pass its path as argv[1] / AAD_WITHIN_FIXTURE.
"""
import json
import os
from pathlib import Path
import select
import subprocess
import sys
import tempfile
import time

from verify_atspi_within import ancestor_chain, assert_same_native, stock_button_in_tree

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
AAD = Path(os.environ.get("AAD_BIN", REPO / "target/debug/aad")).resolve()
OUT = Path(os.environ.get("OMEM_ARTIFACTS", "/tmp/aad-atspi-within")).resolve()
if os.environ.get("AAD_WITHIN_FIXTURE"):
    FIXTURE = Path(os.environ["AAD_WITHIN_FIXTURE"]).resolve()
elif len(sys.argv) > 1:
    FIXTURE = Path(sys.argv[1]).resolve()
else:
    FIXTURE = OUT / "fixtures" / "within-cases"
STOCK = "库存面板"


def save(name, data):
    (OUT / name).write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n")


def wait_for(check, tries=150, delay=0.1):
    for _ in range(tries):
        if check():
            return
        time.sleep(delay)
    raise RuntimeError("condition did not become true")


def main():
    assert os.environ.get("DBUS_SESSION_BUS_ADDRESS"), "run under dbus-run-session"
    assert FIXTURE.is_file(), f"missing within-cases fixture: {FIXTURE} (run verify_atspi_within.py first)"
    OUT.mkdir(parents=True, exist_ok=True)
    root = Path(tempfile.mkdtemp(prefix="aad-t7-kwin-"))
    for name in ("config", "cache", "data", "state"):
        (root / name).mkdir(mode=0o700)
    socket = "aad-t7-kwin"
    env = {key: value for key, value in os.environ.items()
           if key not in {"DISPLAY", "AT_SPI_BUS_ADDRESS", "NO_AT_BRIDGE",
                          "WAYLAND_DISPLAY", "QT_QPA_PLATFORM", "GDK_BACKEND"}}
    env.update({
        "XDG_RUNTIME_DIR": str(root),
        "XDG_CONFIG_HOME": str(root / "config"),
        "XDG_CACHE_HOME": str(root / "cache"),
        "XDG_DATA_HOME": str(root / "data"),
        "XDG_STATE_HOME": str(root / "state"),
        "XDG_SESSION_TYPE": "wayland",
        "XDG_CURRENT_DESKTOP": "KDE",
        "WAYLAND_DISPLAY": socket,
        "GDK_BACKEND": "wayland",
        "QT_QPA_PLATFORM": "wayland",
        "QT_ACCESSIBILITY": "1",
        "QT_LINUX_ACCESSIBILITY_ALWAYS_ON": "1",
        "QT_QPA_PLATFORMTHEME": "generic",
    })
    compositor_log = (OUT / "kwin.stderr").open("wb")
    compositor = subprocess.Popen(
        ["kwin_wayland", "--virtual", "--no-lockscreen", "--socket", socket],
        env=env, stdout=subprocess.DEVNULL, stderr=compositor_log)
    fixture = None
    try:
        wait_for(lambda: (root / socket).exists(), tries=100)
        enable = subprocess.run([
            "dbus-send", "--session", "--print-reply", "--dest=org.a11y.Bus",
            "/org/a11y/bus", "org.freedesktop.DBus.Properties.Set",
            "string:org.a11y.Status", "string:ScreenReaderEnabled", "variant:boolean:true",
        ], capture_output=True, text=True, env=env)
        address = subprocess.run([
            "dbus-send", "--session", "--print-reply", "--dest=org.a11y.Bus",
            "/org/a11y/bus", "org.a11y.Bus.GetAddress",
        ], capture_output=True, text=True, env=env)
        save("kwin-accessibility.json", {
            "enable_exit": enable.returncode,
            "enable_stderr": enable.stderr,
            "address_stdout": address.stdout,
            "address_stderr": address.stderr,
        })

        fixture = subprocess.Popen(
            [str(FIXTURE), str(OUT), "baseline"], env=env, stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, stderr=(OUT / "kwin-fixture.stderr").open("wb"),
            text=True, encoding="utf-8")
        ready, _, _ = select.select([fixture.stdout], [], [], 20)
        if not ready:
            raise RuntimeError("Wayland fixture produced no truth line")
        truth = json.loads(fixture.stdout.readline())
        save("kwin-fixture-truth.json", truth)
        assert truth["phase"] == "before", truth

        def aad(*args):
            result = subprocess.run([str(AAD), *map(str, args)], env=env,
                                    capture_output=True, text=True, timeout=40)
            try:
                payload = json.loads(result.stdout)
            except json.JSONDecodeError:
                payload = None
            return result.returncode, payload, result

        app = None
        for _ in range(60):
            code, payload, _ = aad("apps")
            matches = [r for r in (payload or {}).get("apps", [])
                       if r.get("metadata", {}).get("process_id") == fixture.pid]
            if code == 0 and len(matches) == 1:
                app = matches[0]
                break
            time.sleep(0.2)
        assert app is not None, "aad apps did not list the Wayland fixture"
        resource = app["resource_id"]
        save("kwin-resource.json", app)

        code, describe, raw = aad("describe", resource)
        save("kwin-describe.json", {"exit": code, "stdout": raw.stdout, "stderr": raw.stderr})
        assert code == 0, raw.stdout
        assert describe.get("truncated") is not True, describe.get("truncation_reasons")
        tree = describe["nodes"]
        save("kwin-tree.json", [[n["node_id"], n["parent_id"], n["role"], n["name"]] for n in tree])

        flags = [resource, "--role", "push_button", "--name", "详情"]
        bare_code, bare, bare_raw = aad("find", *flags)
        save("kwin-find-bare.json", {"exit": bare_code, "stdout": bare_raw.stdout,
                                     "stderr": bare_raw.stderr})
        assert bare_code == 1 and bare["error"]["code"] == "DRIVER.AMBIGUOUS", bare
        assert bare["error"]["details"]["layer"] == "target", bare

        stock_code, stock, stock_raw = aad("find", *flags, "--in", STOCK, "--in-role", "panel")
        save("kwin-find-stock.json", {"exit": stock_code, "stdout": stock_raw.stdout,
                                      "stderr": stock_raw.stderr})
        assert stock_code == 0 and stock["found"] is True, stock
        assert stock["node"]["name"] == "详情", stock
        # describe and find are separate observations, so node_id is not shared.
        # Prove the hit is the button under the unique stock container by its
        # native AT-SPI identity (bus_name + object_path), and save the chain.
        container, expected_button = stock_button_in_tree(tree)
        assert_same_native(stock["node"], expected_button)
        chain = ancestor_chain(tree, expected_button)
        assert container["node_id"] in {n["node_id"] for n in chain}, chain

        missing_code, missing, missing_raw = aad("find", *flags, "--in", "不存在的面板")
        save("kwin-find-missing.json", {"exit": missing_code, "stdout": missing_raw.stdout,
                                        "stderr": missing_raw.stderr})
        assert missing_code == 1 and missing["error"]["code"] == "DRIVER.NOT_FOUND", missing
        assert missing["error"]["details"]["layer"] == "container", missing

        save("kwin-summary.json", {
            "session_type": env["XDG_SESSION_TYPE"],
            "wayland_display": socket,
            "tree": [[n["node_id"], n["parent_id"], n["role"], n["name"]] for n in tree],
            "bare": bare["error"],
            "stock": stock,
            "stock_container": {
                "node_id": container["node_id"], "name": container["name"],
                "provenance": container.get("provenance"),
            },
            "stock_expected_button": {
                "node_id": expected_button["node_id"],
                "provenance": expected_button.get("provenance"),
                "ancestor_chain": [[n["node_id"], n["role"], n["name"]] for n in chain],
            },
            "stock_found_provenance": stock["node"].get("provenance"),
            "missing": missing["error"],
        })
    finally:
        if fixture is not None:
            if fixture.stdin:
                fixture.stdin.close()
            try:
                fixture.wait(1)
            except subprocess.TimeoutExpired:
                fixture.terminate()
                try:
                    fixture.wait(3)
                except subprocess.TimeoutExpired:
                    fixture.kill()
                    fixture.wait()
        if compositor.poll() is None:
            compositor.terminate()
            try:
                compositor.wait(3)
            except subprocess.TimeoutExpired:
                compositor.kill()
                compositor.wait()
        compositor_log.close()


if __name__ == "__main__":
    main()
