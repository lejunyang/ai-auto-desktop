#!/usr/bin/env python3
"""Accept a Linux AT-SPI `within` locator through the real public entry points.

Every phase runs in its own private D-Bus session and private Xvfb, never on
DISPLAY=:10.  The outer process builds the helpers and fixtures, then runs each
phase inside `dbus-run-session -- xvfb-run` sequentially.  Run it through the
pwsh7 dispatcher, which holds the exclusive GUI lock and returns the real exit
code:

    pwsh -File tests/linux/verify-atspi-within.ps1 -Suite X11 -Artifacts /path/to/T7

Requires /usr/bin/python3 with Pillow, Qt5Widgets (pkg-config), g++,
xfwm4, xvfb-run, dbus-run-session, dbus-send, xprop, flock and pwsh7.  The
built `aad` must be at target/debug/aad or passed with `-AadBin` / AAD_BIN;
the outer process records its absolute path and SHA-256 and every phase
refuses to run a different binary.  Artifacts (raw replies, PNGs, fixture
truth) are written under $OMEM_ARTIFACTS.
"""
import base64
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import select
import shlex
import subprocess
import sys
import tempfile
import time

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
AAD = Path(os.environ.get("AAD_BIN", REPO / "target/debug/aad")).resolve()
OUT = Path(os.environ.get("OMEM_ARTIFACTS", "/tmp/aad-atspi-within")).resolve()
PROVIDER = "desktop.linux_atspi"
LOCATOR = {"role": "push_button", "name": "详情"}
STOCK, SALES = "库存面板", "销售面板"
STOCK_RGB = (21, 108, 219)   # #156cdb
SALES_RGB = (223, 33, 52)    # #df2134
# The reorder fixture paints 甲/乙 instead of 销售/库存.
A_RGB = (210, 55, 82)        # 甲面板
B_RGB = (22, 140, 83)        # 乙面板


# ---------------------------------------------------------------- utilities
def save(name, data):
    (OUT / name).write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n")


def add_record(name, data):
    with (OUT / name).open("a") as handle:
        handle.write(json.dumps(data, ensure_ascii=False) + "\n")


def run_cli(label, args, timeout=40):
    argv = [str(AAD), *map(str, args)]
    result = subprocess.run(argv, capture_output=True, text=True, timeout=timeout)
    payload = None
    try:
        payload = json.loads(result.stdout)
    except json.JSONDecodeError:
        pass
    save(f"{label}.json", {
        "command": shlex.join(argv), "exit": result.returncode,
        "stdout": result.stdout, "stderr": result.stderr,
    })
    return result.returncode, payload


def pixel_counts(path):
    from PIL import Image

    with Image.open(path) as image:
        image.load()
        counts = {color: n for n, color in image.convert("RGB").getcolors(image.width * image.height)}
        return {
            "dimensions": list(image.size),
            "stock_pixels": counts.get(STOCK_RGB, 0),
            "sales_pixels": counts.get(SALES_RGB, 0),
            "a_pixels": counts.get(A_RGB, 0),
            "b_pixels": counts.get(B_RGB, 0),
            "sha256": hashlib.sha256(path.read_bytes()).hexdigest(),
        }


def decode_capture(result, path):
    if not isinstance(result.get("data"), str):
        raise ValueError(f"capture returned no inline data: {list(result)}")
    path.unlink(missing_ok=True)
    path.write_bytes(base64.b64decode(result["data"], validate=True))
    pixels = pixel_counts(path)
    assert hashlib.sha256(result["data"].encode("ascii")).hexdigest() == result["digest"], result
    assert pixels["dimensions"] == [result["width"], result["height"]], pixels
    return pixels


def error_code(payload):
    return ((payload or {}).get("error") or {}).get("code")


def error_details(payload):
    return ((payload or {}).get("error") or {}).get("details") or {}


def read_presses(path):
    """Every accessibility invoke the fixture process actually received."""
    if not path.is_file():
        return []
    presses = []
    for line in path.read_text().splitlines():
        if line.strip():
            presses.append(json.loads(line))
    return presses


def wait_presses(path, count):
    """Wait for at least `count` recorded invokes, then return all of them."""
    wait_for(lambda: len(read_presses(path)) >= count)
    return read_presses(path)


def wait_for(check, tries=80, delay=0.125):
    for _ in range(tries):
        if check():
            return
        time.sleep(delay)
    raise RuntimeError("condition did not become true")


@contextmanager
def background(argv, log_path, **kwargs):
    with open(log_path, "wb") as log:
        process = subprocess.Popen(argv, stderr=log, **kwargs)
        try:
            yield process
        finally:
            if process.stdin:
                process.stdin.close()
            try:
                process.wait(0.5)
            except subprocess.TimeoutExpired:
                process.terminate()
                try:
                    process.wait(2)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()


def aad_identity(binary):
    """The reviewed binary this run is bound to: absolute path, hash, version."""
    path = Path(binary).resolve()
    data = path.read_bytes()
    version = None
    try:
        result = subprocess.run([str(path), "--version"], capture_output=True,
                                text=True, timeout=20)
        version = (result.stdout or result.stderr).strip() or None
    except (OSError, subprocess.SubprocessError):
        pass
    return {"path": str(path), "sha256": hashlib.sha256(data).hexdigest(),
            "version": version}


def record_aad_identity(out, phase, binary, expected_sha=None):
    """Bind a phase to the reviewed binary; a different one is a hard error."""
    identity = aad_identity(binary)
    if expected_sha is not None:
        assert identity["sha256"] == expected_sha, (
            f"{phase} ran {identity['path']} ({identity['sha256']}), "
            f"but the reviewed binary is {expected_sha}")
    (Path(out) / f"aad-{phase}.json").write_text(
        json.dumps(identity, ensure_ascii=False, indent=2) + "\n")
    return identity


def phase_env(base, work, aad):
    """A phase environment that keeps the reviewed binary explicit.

    Inherited AAD_/DBUS_/QT_ variables are dropped (they could point the phase
    at another helper or session); AAD_BIN is then set to the resolved path so
    the child cannot silently fall back to target/debug/aad.
    """
    env = {key: value for key, value in base.items()
           if not key.startswith(("AAD_", "DBUS_", "QT_"))
           and key not in {"NO_AT_BRIDGE", "AT_SPI_BUS_ADDRESS", "WAYLAND_DISPLAY",
                           "DISPLAY", "XAUTHORITY", "SESSION_MANAGER"}}
    env.update({
        "XDG_SESSION_TYPE": "x11", "XDG_CURRENT_DESKTOP": "KDE",
        "XDG_RUNTIME_DIR": str(work / "runtime"), "XDG_CONFIG_HOME": str(work / "config"),
        "XDG_CACHE_HOME": str(work / "cache"), "XDG_DATA_HOME": str(work / "data"),
        "QT_ACCESSIBILITY": "1", "QT_LINUX_ACCESSIBILITY_ALWAYS_ON": "1",
        "QT_QPA_PLATFORM": "xcb", "GDK_BACKEND": "x11",
    })
    env["AAD_BIN"] = str(Path(aad).resolve())
    return env


def verify_capture_file(png, payload):
    """The PNG must be the one this call produced, matching its reply."""
    assert png.is_file(), f"capture reported success but wrote no PNG: {png}"
    assert payload.get("path") == str(png), payload
    pixels = pixel_counts(png)
    assert pixels["dimensions"] == [payload["width"], payload["height"]], (pixels, payload)
    encoded = base64.b64encode(png.read_bytes()).decode("ascii")
    assert hashlib.sha256(encoded.encode("ascii")).hexdigest() == payload["digest"], payload
    return pixels


def cli_capture(label, arguments, png, runner=None):
    """Run `aad capture` after removing any stale file, then verify the new one.

    Deleting first means a reused artifact directory cannot satisfy the colour
    and size assertions with a PNG left by an earlier run.
    """
    png.unlink(missing_ok=True)
    code, payload = (runner or run_cli)(label, ["capture", *arguments, "--out", png])
    assert code == 0, payload
    return verify_capture_file(png, payload)


def register_targets(client, resource, pid):
    """A control session only reads resources it listed itself."""
    resources = client.data("targets", provider=PROVIDER)["resources"]
    matches = [r for r in resources if r["resource_id"] == resource]
    assert len(matches) == 1, resources
    assert matches[0].get("metadata", {}).get("process_id") == pid, matches[0]
    return matches[0]


def register_mcp_targets(client, resource, pid):
    targets, _ = client.call("control_targets", {"provider": PROVIDER})
    resources = targets["resources"]
    matches = [r for r in resources if r["resource_id"] == resource]
    assert len(matches) == 1, resources
    assert matches[0].get("metadata", {}).get("process_id") == pid, matches[0]
    return matches[0]


def ancestor_chain(nodes, node):
    """The node followed by each ancestor up to the root, via parent_id."""
    by_id = tree_by_id(nodes)
    chain = []
    current = node
    seen = set()
    while current is not None and current["node_id"] not in seen:
        seen.add(current["node_id"])
        chain.append(current)
        current = by_id.get(current.get("parent_id"))
    return chain


def stock_button_in_tree(nodes):
    """The unique stock container and the unique 详情 button inside it."""
    containers = [n for n in nodes if n.get("name") == STOCK]
    assert len(containers) == 1, containers
    container = containers[0]
    buttons = [n for n in nodes
               if n.get("role") == "push_button" and n.get("name") == "详情"
               and any(a["node_id"] == container["node_id"]
                       for a in ancestor_chain(nodes, n))]
    assert len(buttons) == 1, buttons
    return container, buttons[0]


def assert_same_native(actual, expected):
    """Two observations refer to the same AT-SPI object (not just a name)."""
    actual_prov = actual.get("provenance") or {}
    expected_prov = expected.get("provenance") or {}
    for key in ("bus_name", "object_path"):
        assert actual_prov.get(key), (key, actual_prov)
        assert actual_prov.get(key) == expected_prov.get(key), (
            key, actual_prov.get(key), expected_prov.get(key))


def request_sequence(requests):
    """Request methods sent between two marks."""
    return [request["operation"]["method"] for request in requests]


def assert_stale_act_is_immediate(requests):
    """The stale act must be the only request after the mutation.

    A capture, observe or find in that window retires the observation, so the
    refusal would only prove the observation is gone.  It would not prove the
    driver revalidated the renamed, moved or replaced native objects.
    """
    sequence = request_sequence(requests)
    assert sequence == ["act"], sequence
    return sequence


def stale_act_probe(client, target, mutate, press_log):
    """Mutate, then act on the pre-mutation target as the very next request."""
    mark = client.mark()
    mutate()
    acted = client.tool("act", target=target, action={"type": "invoke"})
    sequence = assert_stale_act_is_immediate(client.since(mark))
    assert "error" in acted, acted
    assert acted["error"]["code"] == "DRIVER.STALE_SNAPSHOT", acted
    assert acted.get("effect") == "not_applied", acted
    presses = read_presses(press_log)
    assert presses == [], presses
    return acted, sequence


def stale_capture_probe(client, target, mutate):
    """Mutate, then capture the pre-mutation target as the next request.

    This runs in its own session and fixture, so it cannot retire the
    observation the act probe depends on.
    """
    mark = client.mark()
    mutate()
    stale = client.tool("capture", target=target)
    sequence = request_sequence(client.since(mark))
    assert sequence == ["capture"], sequence
    assert "error" in stale, stale
    assert stale["error"]["code"] == "DRIVER.STALE_SNAPSHOT", stale
    assert stale.get("effect") == "not_applied", stale
    return stale, sequence


# ------------------------------------------------------------ session setup
def enable_accessibility():
    env = os.environ
    assert env.get("DISPLAY") and env.get("DBUS_SESSION_BUS_ADDRESS"), env
    status = subprocess.run([
        "dbus-send", "--session", "--print-reply", "--dest=org.a11y.Bus",
        "/org/a11y/bus", "org.freedesktop.DBus.Properties.Set",
        "string:org.a11y.Status", "string:ScreenReaderEnabled", "variant:boolean:true",
    ], capture_output=True, text=True)
    save("accessibility-enable.json", {"exit": status.returncode,
                                       "stdout": status.stdout, "stderr": status.stderr})
    status.check_returncode()
    reply = subprocess.run([
        "dbus-send", "--session", "--print-reply", "--dest=org.a11y.Bus",
        "/org/a11y/bus", "org.a11y.Bus.GetAddress",
    ], capture_output=True, text=True, check=True).stdout
    address = reply.split('"')[1]
    subprocess.run(["xprop", "-root", "-f", "AT_SPI_BUS", "8s", "-set", "AT_SPI_BUS", address],
                   check=True)
    save("accessibility-bus.json", {"display": os.environ["DISPLAY"], "address": address})


def start_window_manager():
    context = background(["xfwm4", "--compositor=off"], OUT / "xfwm4.log", stdout=subprocess.DEVNULL)
    manager = context.__enter__()
    wait_for(lambda: "window id #" in subprocess.run(
        ["xprop", "-root", "_NET_SUPPORTING_WM_CHECK"], capture_output=True, text=True).stdout)
    return context, manager


def list_fixture(pid):
    for _ in range(40):
        code, payload = run_cli("cli-apps", ["apps"])
        matches = [r for r in (payload or {}).get("apps", [])
                   if r.get("metadata", {}).get("process_id") == pid]
        if code == 0 and len(matches) == 1:
            return matches[0]
        time.sleep(0.15)
    raise RuntimeError("AAD did not see exactly one resource for the fixture")


# ------------------------------------------------------------------ clients
class Control:
    """NDJSON `aad control serve` client."""

    def __init__(self, process, logfile):
        self.process = process
        self.logfile = logfile
        self.index = 0
        self.session_id = None
        self.sent = []

    def mark(self):
        """Index of the next request, so `since` can return the tail."""
        return len(self.sent)

    def since(self, mark):
        return list(self.sent[mark:])

    def send(self, request, reply=True):
        self.sent.append(request)
        add_record(self.logfile, {"sent": request})
        self.process.stdin.write(json.dumps(request, ensure_ascii=False) + "\n")
        self.process.stdin.flush()
        if not reply:
            return None
        readable, _, _ = select.select([self.process.stdout], [], [], 40)
        if not readable:
            raise TimeoutError(f"no reply to {request}")
        response = json.loads(self.process.stdout.readline())
        add_record(self.logfile, {"received": response})
        return response

    def tool(self, method, **args):
        self.index += 1
        request_id = f"t7-{self.index}"
        response = self.send({
            "request_id": request_id, "session_id": self.session_id,
            "operation": {"method": method, **args},
        })
        assert response["request_id"] == request_id, response
        self.session_id = response["session_id"]
        return response

    def data(self, method, **args):
        response = self.tool(method, **args)
        assert "error" not in response, response
        return response.get("data", response)


class Mcp:
    """MCP stdio client."""

    def __init__(self, process, logfile):
        self.process = process
        self.logfile = logfile
        self.index = 0

    def rpc(self, method, params=None):
        request = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            request["params"] = params
        notification = method.startswith("notifications/")
        if not notification:
            self.index += 1
            request["id"] = self.index
        add_record(self.logfile, {"sent": request})
        self.process.stdin.write(json.dumps(request, ensure_ascii=False) + "\n")
        self.process.stdin.flush()
        if notification:
            return None
        readable, _, _ = select.select([self.process.stdout], [], [], 40)
        if not readable:
            raise TimeoutError(f"no reply to {request}")
        response = json.loads(self.process.stdout.readline())
        add_record(self.logfile, {"received": response})
        assert response.get("id") == request["id"], response
        return response

    def call(self, name, arguments):
        response = self.rpc("tools/call", {"name": name, "arguments": arguments})
        result = response["result"]
        payload = json.loads(next(item["text"] for item in result["content"]
                                  if item["type"] == "text"))
        images = [item for item in result["content"] if item["type"] == "image"]
        if result.get("isError"):
            return payload["error"], images
        if "structuredContent" in result:
            return result["structuredContent"], images
        if images:
            payload["data"]["data"] = images[0]["data"]
        return payload["data"], images


# ------------------------------------------------------------------ phases
def tree_by_id(nodes):
    return {node["node_id"]: node for node in nodes}


def stock_node(nodes):
    by_id = tree_by_id(nodes)
    for node in nodes:
        if node.get("role") != "push_button" or node.get("name") != "详情":
            continue
        parent = by_id.get(node.get("parent_id"), {})
        if parent.get("name") == STOCK:
            return node
    raise AssertionError("stock button not found in the observed tree")


def phase_original(out, fixture):
    # Start the WM first: xfwm4 clears root-window properties on startup, so the
    # AT_SPI_BUS property must be set after it is running (the original trial
    # did the same).  Otherwise the Qt app never finds the accessibility bus.
    wm_context, _ = start_window_manager()
    try:
        enable_accessibility()
        truth_path = out / "fixture-truth.json"
        picture = out / "fixture-window.png"
        press_log = out / "fixture-presses.jsonl"
        press_log.unlink(missing_ok=True)
        with truth_path.open("wb") as truth_file, background(
            [str(fixture), str(picture), str(press_log)], out / "fixture.stderr", stdout=truth_file
        ) as fixture_process:
            wait_for(lambda: truth_path.stat().st_size > 2)
            truth = json.loads(truth_path.read_text())
            save("fixture-truth.json", truth)
            truth_pixels = pixel_counts(picture)
            save("fixture-window-pixels.json", truth_pixels)
            assert truth_pixels["stock_pixels"] > 0 and truth_pixels["sales_pixels"] > 0, truth_pixels

            app = list_fixture(fixture_process.pid)
            resource = app["resource_id"]
            summary = {"resource_id": resource, "cli": {}, "control": {}, "mcp": {}}
            save("cli-resource.json", app)

            code, describe = run_cli("cli-describe", ["describe", resource])
            assert code == 0, describe
            nodes = describe["nodes"]
            by_id = tree_by_id(nodes)
            roles = {node["role"] for node in nodes if node.get("name") == "AAD Two Details Trial"}
            assert {"application", "filler"} <= roles, roles
            stock = stock_node(nodes)
            summary["tree"] = {
                "node_count": describe["node_count"],
                "truncated": describe["truncated"],
                "nodes": [[n["node_id"], n["parent_id"], n["role"], n["name"]] for n in nodes],
                "title_roles": sorted(roles),
            }

            flags = [resource, "--role", LOCATOR["role"], "--name", LOCATOR["name"]]
            ambiguous_capture = out / "cli-ambiguous.png"
            ambiguous_capture.unlink(missing_ok=True)
            checks = [
                ("find", ["find", *flags]),
                ("find-optional", ["find", *flags, "--optional"]),
                ("capture", ["capture", *flags, "--out", ambiguous_capture]),
                ("find-in-stock", ["find", *flags, "--in", STOCK]),
                ("find-in-stock-role", ["find", *flags, "--in", STOCK, "--in-role", "panel"]),
                ("find-in-sales-role", ["find", *flags, "--in", SALES, "--in-role", "panel"]),
                ("find-in-missing", ["find", *flags, "--in", "不存在的面板"]),
                ("find-in-missing-optional", ["find", *flags, "--in", "不存在的面板", "--optional"]),
                ("find-in-title", ["find", *flags, "--in", "AAD Two Details Trial"]),
                ("find-in-title-filler", ["find", *flags, "--in", "AAD Two Details Trial",
                                          "--in-role", "filler"]),
                ("find-truncated", ["find", *flags, "--in", STOCK, "--max-nodes", "2"]),
            ]
            for label, arguments in checks:
                exit_code, payload = run_cli(f"cli-{label}", arguments)
                summary["cli"][label] = {
                    "exit": exit_code,
                    "code": error_code(payload),
                    "layer": error_details(payload).get("layer"),
                    "candidate_count": error_details(payload).get("candidate_count"),
                    "found": (payload or {}).get("found"),
                    "hint": ((payload or {}).get("error") or {}).get("hint"),
                }
                if label == "find-in-stock":
                    assert exit_code == 0 and payload["found"] is True, payload
                    assert payload["node"]["name"] == "详情", payload
                if label == "find-in-stock-role":
                    assert exit_code == 0 and payload["found"] is True, payload
                if label == "find-in-sales-role":
                    assert exit_code == 0 and payload["found"] is True, payload
                if label in ("find", "find-optional"):
                    assert exit_code == 1 and error_code(payload) == "DRIVER.AMBIGUOUS", payload
                    details = error_details(payload)
                    assert details["layer"] == "target", details
                    assert details["candidate_count"] == 2, details
                    ancestors = {c.get("ancestor", {}).get("name") for c in details["candidates"]}
                    assert ancestors == {SALES, STOCK}, ancestors
                if label == "capture":
                    assert exit_code == 1 and error_code(payload) == "DRIVER.AMBIGUOUS", payload
                if label == "find-in-missing":
                    assert exit_code == 1 and error_code(payload) == "DRIVER.NOT_FOUND", payload
                    assert error_details(payload)["layer"] == "container", payload
                if label == "find-in-missing-optional":
                    assert exit_code == 0 and payload["found"] is False, payload
                if label == "find-in-title":
                    assert exit_code == 1 and error_code(payload) == "DRIVER.AMBIGUOUS", payload
                    assert error_details(payload)["layer"] == "container", payload
                    assert error_details(payload)["candidate_count"] == 2, payload
                if label == "find-in-title-filler":
                    assert exit_code == 1 and error_code(payload) == "DRIVER.AMBIGUOUS", payload
                    assert error_details(payload)["layer"] == "target", payload
                    assert error_details(payload)["candidate_count"] == 2, payload
                if label == "find-truncated":
                    assert exit_code == 1 and error_code(payload) == "CONTROL.OBSERVATION_TRUNCATED", payload
            summary["cli"]["ambiguous_capture_png_count"] = int(ambiguous_capture.is_file())
            assert not ambiguous_capture.is_file(), "ambiguous capture must not write a PNG"

            stock_png = out / "cli-stock.png"
            summary["cli"]["capture-stock"] = cli_capture(
                "cli-capture-stock", [*flags, "--in", STOCK], stock_png)
            assert summary["cli"]["capture-stock"]["stock_pixels"] > 0, summary["cli"]["capture-stock"]
            assert summary["cli"]["capture-stock"]["sales_pixels"] == 0, summary["cli"]["capture-stock"]

            sales_png = out / "cli-sales.png"
            summary["cli"]["capture-sales"] = cli_capture(
                "cli-capture-sales", [*flags, "--in", SALES], sales_png)
            assert summary["cli"]["capture-sales"]["sales_pixels"] > 0, summary["cli"]["capture-sales"]
            assert summary["cli"]["capture-sales"]["stock_pixels"] == 0, summary["cli"]["capture-sales"]

            # A real write through the same within selector must reach the stock
            # button and never the adjacent sales one.
            exit_code, payload = run_cli("cli-invoke-stock", [
                "do", "invoke", resource, "--role", LOCATOR["role"],
                "--name", LOCATOR["name"], "--in", STOCK, "--in-role", "panel"])
            assert exit_code == 0, payload
            summary["cli"]["invoke_stock"] = {"exit": exit_code, "payload": payload}

            # ---- NDJSON control session
            with background([str(AAD), "control", "serve", "--allow-input"], out / "control.stderr",
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            text=True, encoding="utf-8") as process:
                (out / "control-transcript.jsonl").write_text("")
                client = Control(process, "control-transcript.jsonl")
                client.data("capabilities")
                register_targets(client, resource, fixture_process.pid)
                outline = client.data("observe", resource_id=resource, view={"mode": "outline"})
                observation_id = outline["observation_id"]
                summary["control"]["outline"] = {
                    "observation_id": observation_id,
                    "node_count": outline["node_count"],
                    "truncated": outline["truncated"],
                }
                selected = stock_node(outline["nodes"])
                summary["control"]["stock_node"] = selected["node_id"]

                bare = client.tool("find", observation_id=observation_id, locator=LOCATOR)
                assert "error" in bare and bare["error"]["code"] == "DRIVER.AMBIGUOUS", bare
                assert bare["error"]["details"]["layer"] == "target", bare
                summary["control"]["bare_find"] = bare["error"]

                found = client.data("find", observation_id=observation_id,
                                    locator={**LOCATOR, "within": {"name": STOCK}})
                target = found["target"]
                summary["control"]["find_within"] = found
                png = out / "control-stock.png"
                summary["control"]["capture_within"] = decode_capture(
                    client.data("capture", target=target), png)
                assert summary["control"]["capture_within"]["stock_pixels"] > 0
                assert summary["control"]["capture_within"]["sales_pixels"] == 0

                found_role = client.data("find", observation_id=observation_id,
                                         locator={**LOCATOR, "within": {"name": STOCK, "role": "panel"}})
                summary["control"]["find_within_role"] = found_role
                assert found_role["target"]["node_id"] == target["node_id"], found_role

                missing = client.tool("find", observation_id=observation_id,
                                      locator={**LOCATOR, "within": {"name": "不存在的面板"}})
                assert missing["error"]["code"] == "DRIVER.NOT_FOUND", missing
                assert missing["error"]["details"]["layer"] == "container", missing
                summary["control"]["missing_container"] = missing["error"]

                container = client.tool("find", observation_id=observation_id,
                                        locator={**LOCATOR, "within": {"name": "AAD Two Details Trial"}})
                assert container["error"]["code"] == "DRIVER.AMBIGUOUS", container
                assert container["error"]["details"]["layer"] == "container", container
                summary["control"]["ambiguous_container"] = container["error"]

                inner = client.tool("find", observation_id=observation_id,
                                    locator={**LOCATOR, "within": {"name": "AAD Two Details Trial",
                                                                   "role": "filler"}})
                assert inner["error"]["code"] == "DRIVER.AMBIGUOUS", inner
                assert inner["error"]["details"]["layer"] == "target", inner
                summary["control"]["ambiguous_inner_leaf"] = inner["error"]

                mixed = client.tool("find", observation_id=observation_id,
                                    locator={"node_id": selected["node_id"], "within": {"name": STOCK}})
                assert mixed["error"]["code"] == "CONTROL.LOCATOR_UNSUPPORTED", mixed
                summary["control"]["node_id_within"] = mixed["error"]

                truncated = client.data("observe", resource_id=resource, max_nodes=2)
                assert truncated["truncated"] is True, truncated
                blocked = client.tool("find", observation_id=truncated["observation_id"],
                                      locator={**LOCATOR, "within": {"name": STOCK}})
                assert blocked["error"]["code"] == "CONTROL.OBSERVATION_TRUNCATED", blocked
                summary["control"]["truncated_find"] = blocked["error"]

                # A new observation replaces the old one: the old target is stale.
                fresh = client.data("observe", resource_id=resource)
                stale = client.tool("capture", target=target)
                assert stale["error"]["code"] in ("CONTROL.STALE_TARGET", "DRIVER.STALE_SNAPSHOT"), stale
                summary["control"]["old_target_after_new_observation"] = stale["error"]

                # Default outline + same-observation node_id still resolves.
                selected_fresh = stock_node(fresh["nodes"])
                by_node = client.data("find", observation_id=fresh["observation_id"],
                                      locator={"node_id": selected_fresh["node_id"]})
                png = out / "control-node-id-stock.png"
                summary["control"]["node_id_capture"] = decode_capture(
                    client.data("capture", target=by_node["target"]), png)
                assert summary["control"]["node_id_capture"]["stock_pixels"] > 0
                assert summary["control"]["node_id_capture"]["sales_pixels"] == 0

                # A within-qualified target's act revalidates container and leaf
                # and must reach the stock button, never the adjacent one.  Do it
                # last: an input attempt retires this session's observations.
                within_fresh = client.data(
                    "find", observation_id=fresh["observation_id"],
                    locator={**LOCATOR, "within": {"name": STOCK}})
                summary["control"]["invoke_within"] = client.data(
                    "act", target=within_fresh["target"], action={"type": "invoke"})
                save("phase-original-control.json", summary["control"])

            # ---- MCP session
            with background([str(AAD), "mcp", "--allow-input"], out / "mcp.stderr",
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            text=True, encoding="utf-8") as process:
                (out / "mcp-transcript.jsonl").write_text("")
                client = Mcp(process, "mcp-transcript.jsonl")
                client.rpc("initialize", {"protocolVersion": "2024-11-05", "capabilities": {},
                                          "clientInfo": {"name": "t7-within", "version": "1"}})
                client.rpc("notifications/initialized")
                listed = client.rpc("tools/list", {})["result"]
                names = {tool["name"] for tool in listed["tools"]}
                assert {"control_targets", "control_observe", "control_find", "control_capture"} <= names
                save("mcp-tools-list.json", listed)
                register_mcp_targets(client, resource, fixture_process.pid)
                outline, _ = client.call("control_observe", {"resource_id": resource})
                observation_id = outline["observation_id"]
                selected = stock_node(outline["nodes"])
                summary["mcp"]["outline"] = {
                    "observation_id": observation_id,
                    "node_count": len(outline["nodes"]),
                    "outline_truncated": outline.get("outline_truncated"),
                }
                found, _ = client.call("control_find", {
                    "observation_id": observation_id,
                    "locator": {**LOCATOR, "within": {"name": STOCK}},
                })
                target = found["target"]
                summary["mcp"]["find_within"] = found
                capture, images = client.call("control_capture", {"target": target})
                image, = images
                png = out / "mcp-stock.png"
                png.write_bytes(base64.b64decode(image["data"], validate=True))
                summary["mcp"]["capture_within"] = pixel_counts(png)
                assert summary["mcp"]["capture_within"]["stock_pixels"] > 0
                assert summary["mcp"]["capture_within"]["sales_pixels"] == 0

                found_role, _ = client.call("control_find", {
                    "observation_id": observation_id,
                    "locator": {**LOCATOR, "within": {"name": STOCK, "role": "panel"}},
                })
                assert found_role["target"]["node_id"] == target["node_id"], found_role
                summary["mcp"]["find_within_role"] = found_role

                bare, _ = client.call("control_find", {
                    "observation_id": observation_id, "locator": LOCATOR})
                assert bare["code"] == "DRIVER.AMBIGUOUS", bare
                assert bare["details"]["layer"] == "target", bare
                assert "within" in (bare.get("hint") or ""), bare
                summary["mcp"]["bare_find"] = bare

                by_node, _ = client.call("control_find", {
                    "observation_id": observation_id,
                    "locator": {"node_id": selected["node_id"]},
                })
                capture, images = client.call("control_capture", {"target": by_node["target"]})
                png = out / "mcp-node-id-stock.png"
                png.write_bytes(base64.b64decode(images[0]["data"], validate=True))
                summary["mcp"]["node_id_capture"] = pixel_counts(png)
                assert summary["mcp"]["node_id_capture"]["stock_pixels"] > 0
                assert summary["mcp"]["node_id_capture"]["sales_pixels"] == 0
                # Last, because an input attempt retires this session's
                # observations; the within target must still hit stock.
                acted, _ = client.call("control_act", {
                    "target": target, "action": {"type": "invoke"}})
                assert "error" not in acted, acted
                summary["mcp"]["invoke_within"] = acted
                save("phase-original-mcp.json", summary["mcp"])

            # CLI, control and MCP each invoked once through the within selector.
            presses = wait_presses(press_log, 3)
            summary["presses"] = presses
            assert len(presses) == 3, presses
            assert {press["panel"] for press in presses} == {STOCK}, presses

            save("phase-original-summary.json", summary)
            return summary
    finally:
        wm_context.__exit__(None, None, None)


def write_truth(path, phase, value):
    """Persist one fixture phase the moment it is read.

    The per-session truth file has to survive a probe assertion, so both the
    pre-mutation and post-mutation state are written at the read boundary
    instead of after the case completes.
    """
    truth = {}
    if path.stat().st_size:
        truth = json.loads(path.read_text())
    truth[phase] = value
    path.write_text(json.dumps(truth, ensure_ascii=False, indent=2) + "\n")


def launch_cases(out, fixture, mode, session="run"):
    """Start the cases fixture in `mode` and record its pre-mutation truth."""
    truth = out / f"cases-{mode}-{session}-truth.json"
    truth.write_text("")
    press_log = out / f"cases-{mode}-{session}-presses.jsonl"
    press_log.unlink(missing_ok=True)
    stderr = open(out / f"cases-{mode}-{session}.stderr", "wb")
    process = subprocess.Popen(
        [str(fixture), str(out), mode, str(press_log)],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=stderr,
        text=True, encoding="utf-8")
    process.fixture_stderr = stderr
    line = process.stdout.readline()
    if not line:
        raise RuntimeError(f"{mode} fixture produced no truth line")
    before = json.loads(line)
    write_truth(truth, "before", before)
    assert before["phase"] == "before", before
    return process, press_log, truth


def mutate_cases(process, mode, truth):
    process.stdin.write("go\n")
    process.stdin.flush()
    line = process.stdout.readline()
    if not line:
        raise RuntimeError(f"{mode} fixture produced no post-mutation line")
    after = json.loads(line)
    write_truth(truth, "after", after)
    assert after["phase"] == "after", after
    return after


def start_control(out, log, allow_input=True):
    argv = [str(AAD), "control", "serve"]
    if allow_input:
        argv.append("--allow-input")
    (out / log).write_text("")
    process = subprocess.Popen(
        argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        stderr=open(out / "cases-control.stderr", "ab"), text=True, encoding="utf-8")
    client = Control(process, log)
    client.data("capabilities")
    return process, client


def stop_process(process):
    if process.stdin:
        process.stdin.close()
    try:
        process.wait(0.5)
    except subprocess.TimeoutExpired:
        process.terminate()
        try:
            process.wait(2)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
    if process.stdout:
        process.stdout.close()
    stderr = getattr(process, "fixture_stderr", None)
    if stderr is not None:
        stderr.close()


def select_stock_target(client, process):
    """Observe the fixture and return its stock 详情 target."""
    app = list_fixture(process.pid)
    resource = app["resource_id"]
    register_targets(client, resource, process.pid)
    outline = client.data("observe", resource_id=resource)
    found = client.data("find", observation_id=outline["observation_id"],
                        locator={**LOCATOR, "within": {"name": STOCK}})
    target = found["target"]
    assert stock_node(outline["nodes"])["node_id"] == target["node_id"], found
    return outline, target


def run_stale_case(out, fixture, mode, expected_change):
    """Act first after the mutation; verify the capture refusal separately.

    The act session must not capture or re-observe between the mutation and
    the write: either would retire the observation, and the refusal would stop
    proving the driver revalidated the original native objects.
    """
    record = {"expected": expected_change, "sessions": {}}

    process, press_log, truth_path = launch_cases(out, fixture, mode, "act")
    control, client = start_control(out, f"cases-{mode}-act-transcript.jsonl")
    try:
        _, target = select_stock_target(client, process)
        truth = {}

        def mutate_act():
            truth.update(mutate_cases(process, mode, truth_path))
            time.sleep(0.7)

        acted, sequence = stale_act_probe(client, target, mutate_act, press_log)
        record["sessions"]["act"] = {
            "sequence": sequence,
            "press_log": press_log.name,
            "truth_file": truth_path.name,
            "truth_after": truth,
            "error": acted["error"],
            "effect": acted.get("effect"),
            "presses": read_presses(press_log),
        }
    finally:
        stop_process(control)
        stop_process(process)

    process, press_log, truth_path = launch_cases(out, fixture, mode, "capture")
    control, client = start_control(out, f"cases-{mode}-capture-transcript.jsonl",
                                    allow_input=False)
    try:
        _, target = select_stock_target(client, process)
        truth = {}

        def mutate_capture():
            truth.update(mutate_cases(process, mode, truth_path))
            time.sleep(0.7)

        stale, sequence = stale_capture_probe(client, target, mutate_capture)
        record["sessions"]["capture"] = {
            "sequence": sequence,
            "press_log": press_log.name,
            "truth_file": truth_path.name,
            "truth_after": truth,
            "error": stale["error"],
            "effect": stale.get("effect"),
            "presses": read_presses(press_log),
        }
        assert read_presses(press_log) == [], read_presses(press_log)
    finally:
        stop_process(control)
        stop_process(process)

    return record


def run_stale_cases(out, fixture):
    return {mode: run_stale_case(out, fixture, mode, expected)
            for mode, expected in [("rename", "container renamed"),
                                   ("move", "leaf moved out"),
                                   ("replace", "container replaced")]}


def phase_stale(out, fixture):
    """Only the three stale write cases, for the post-handoff GUI rerun."""
    wm_context, _ = start_window_manager()
    summary = {"cases": {}}
    try:
        enable_accessibility()
        summary["cases"] = run_stale_cases(out, fixture)
        save("phase-stale-summary.json", summary)
        return summary
    finally:
        wm_context.__exit__(None, None, None)


def phase_cases(out, fixture):
    """Stale, duplicate, missing and truncation cases on the cases fixture."""
    wm_context, _ = start_window_manager()
    summary = {"cases": {}}
    try:
        enable_accessibility()

        # ---- stale cases: the write after the mutation must be the act itself;
        # the capture refusal is checked in its own session.
        summary["cases"].update(run_stale_cases(out, fixture))

        # ---- duplicate container / duplicate leaf / missing container
        for mode in ("dup-container", "dup-leaf", "missing-container"):
            process, _, _ = launch_cases(out, fixture, mode)
            control, client = start_control(out, "cases-control-transcript.jsonl")
            try:
                app = list_fixture(process.pid)
                resource = app["resource_id"]
                register_targets(client, resource, process.pid)
                outline = client.data("observe", resource_id=resource)
                found = client.tool("find", observation_id=outline["observation_id"],
                                    locator={**LOCATOR, "within": {"name": STOCK}})
                record = {"node_count": outline["node_count"],
                          "truncated": outline["truncated"],
                          "code": found.get("error", {}).get("code")}
                if mode == "dup-container":
                    assert found["error"]["code"] == "DRIVER.AMBIGUOUS", found
                    assert found["error"]["details"]["layer"] == "container", found
                    assert found["error"]["details"]["candidate_count"] == 2, found
                elif mode == "dup-leaf":
                    assert found["error"]["code"] == "DRIVER.AMBIGUOUS", found
                    assert found["error"]["details"]["layer"] == "target", found
                    assert found["error"]["details"]["candidate_count"] == 2, found
                else:
                    assert found["error"]["code"] == "DRIVER.NOT_FOUND", found
                    assert found["error"]["details"]["layer"] == "container", found
                    optional = client.tool("find", observation_id=outline["observation_id"],
                                           locator={**LOCATOR, "within": {"name": STOCK}},
                                           expect="optional")
                    record["optional"] = optional.get("data", optional)
                    assert optional.get("data", {}).get("found") is False, optional
                # The CLI capture path must refuse with the same layer and write no PNG.
                capture_png = out / f"cases-{mode}-capture.png"
                capture_png.unlink(missing_ok=True)
                exit_code, capture_payload = run_cli(f"cases-{mode}-capture", [
                    "capture", resource, "--role", LOCATOR["role"], "--name", LOCATOR["name"],
                    "--in", STOCK, "--out", capture_png])
                record["cli_capture"] = {
                    "exit": exit_code,
                    "code": error_code(capture_payload),
                    "layer": error_details(capture_payload).get("layer"),
                    "png_count": int(capture_png.is_file()),
                }
                assert not capture_png.is_file(), f"{mode} capture must not write a PNG"
                if mode == "dup-container":
                    assert exit_code == 1 and error_code(capture_payload) == "DRIVER.AMBIGUOUS", capture_payload
                    assert error_details(capture_payload)["layer"] == "container", capture_payload
                elif mode == "dup-leaf":
                    assert exit_code == 1 and error_code(capture_payload) == "DRIVER.AMBIGUOUS", capture_payload
                    assert error_details(capture_payload)["layer"] == "target", capture_payload
                else:
                    assert exit_code == 1 and error_code(capture_payload) == "DRIVER.NOT_FOUND", capture_payload
                    assert error_details(capture_payload)["layer"] == "container", capture_payload
                    exit_code, optional_payload = run_cli(f"cases-{mode}-find-optional", [
                        "find", resource, "--role", LOCATOR["role"], "--name", LOCATOR["name"],
                        "--in", STOCK, "--optional"])
                    record["cli_find_optional"] = {
                        "exit": exit_code,
                        "found": (optional_payload or {}).get("found"),
                    }
                    assert exit_code == 0 and (optional_payload or {}).get("found") is False, optional_payload
                record["error"] = found.get("error")
                summary["cases"][mode] = record
            finally:
                stop_process(control)
                stop_process(process)

        save("phase-cases-summary.json", summary)
        return summary
    finally:
        wm_context.__exit__(None, None, None)


def phase_reorder(out, fixture):
    """The order fixture: the same within selector must follow the panel."""
    wm_context, _ = start_window_manager()
    summary = {"phases": [], "control_phases": []}
    try:
        enable_accessibility()
        press_log = out / "reorder-presses.jsonl"
        press_log.unlink(missing_ok=True)
        process = subprocess.Popen(
            [str(fixture), str(out), str(press_log)], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=open(out / "reorder-fixture.stderr", "wb"), text=True, encoding="utf-8")
        try:
            before = json.loads(process.stdout.readline())
            assert before["phase"] == "before" and before["left_to_right"] == ["甲面板", "乙面板"], before
            app = list_fixture(process.pid)
            resource = app["resource_id"]
            summary["resource_id"] = resource
            summary["fixture"] = before

            # CLI before the swap.
            code, payload = run_cli("reorder-cli-before", [
                "find", resource, "--role", "push_button", "--name", "详情",
                "--in", "乙面板", "--in-role", "panel"])
            assert code == 0 and payload["found"] is True, payload
            png = out / "reorder-cli-before.png"
            summary["cli_before"] = cli_capture("reorder-cli-before-capture", [
                resource, "--role", "push_button", "--name", "详情",
                "--in", "乙面板", "--in-role", "panel"], png)
            assert summary["cli_before"]["b_pixels"] > 0
            assert summary["cli_before"]["a_pixels"] == 0
            code, payload = run_cli("reorder-cli-invoke-before", [
                "do", "invoke", resource, "--role", "push_button", "--name", "详情",
                "--in", "乙面板", "--in-role", "panel"])
            assert code == 0, payload

            with background([str(AAD), "mcp"], out / "reorder-mcp.stderr",
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            text=True, encoding="utf-8") as server, background(
                    [str(AAD), "control", "serve"], out / "reorder-control.stderr",
                    stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                    text=True, encoding="utf-8") as control_server:
                (out / "reorder-mcp-transcript.jsonl").write_text("")
                client = Mcp(server, "reorder-mcp-transcript.jsonl")
                client.rpc("initialize", {"protocolVersion": "2024-11-05", "capabilities": {},
                                          "clientInfo": {"name": "t7-reorder", "version": "1"}})
                client.rpc("notifications/initialized")
                client.rpc("tools/list", {})
                register_mcp_targets(client, resource, process.pid)
                (out / "reorder-control-transcript.jsonl").write_text("")
                control = Control(control_server, "reorder-control-transcript.jsonl")
                control.data("capabilities")
                register_targets(control, resource, process.pid)

                def select_and_capture(label):
                    outline, _ = client.call("control_observe", {"resource_id": resource})
                    panels = [n for n in outline["nodes"] if n.get("name") in ("甲面板", "乙面板")]
                    buttons = [n for n in outline["nodes"] if n.get("name") == "详情"]
                    assert len(panels) == 2 and len(buttons) == 2, outline
                    found, _ = client.call("control_find", {
                        "observation_id": outline["observation_id"],
                        "locator": {"role": "push_button", "name": "详情",
                                    "within": {"name": "乙面板", "role": "panel"}},
                    })
                    target = found["target"]
                    capture, images = client.call("control_capture", {"target": target})
                    png = out / f"reorder-{label}.png"
                    png.write_bytes(base64.b64decode(images[0]["data"], validate=True))
                    pixels = pixel_counts(png)
                    assert pixels["b_pixels"] > 0 and pixels["a_pixels"] == 0, pixels
                    return {
                        "observation_id": outline["observation_id"],
                        "panel_order": [p["name"] for p in panels],
                        "target": target,
                        "pixels": pixels,
                        "node_id": target["node_id"],
                    }

                def control_select_and_capture(label):
                    outline = control.data("observe", resource_id=resource)
                    panels = [n for n in outline["nodes"] if n.get("name") in ("甲面板", "乙面板")]
                    buttons = [n for n in outline["nodes"] if n.get("name") == "详情"]
                    assert len(panels) == 2 and len(buttons) == 2, outline
                    found = control.data("find", observation_id=outline["observation_id"],
                                         locator={"role": "push_button", "name": "详情",
                                                  "within": {"name": "乙面板", "role": "panel"}})
                    target = found["target"]
                    png = out / f"reorder-control-{label}.png"
                    pixels = decode_capture(control.data("capture", target=target), png)
                    assert pixels["b_pixels"] > 0 and pixels["a_pixels"] == 0, pixels
                    return {
                        "observation_id": outline["observation_id"],
                        "panel_order": [p["name"] for p in panels],
                        "target": target,
                        "pixels": pixels,
                        "node_id": target["node_id"],
                    }

                first = select_and_capture("before")
                summary["phases"].append({"phase": "before", **first})
                control_first = control_select_and_capture("before")
                summary["control_phases"].append({"phase": "before", **control_first})
                process.stdin.write("swap\n")
                process.stdin.flush()
                after = json.loads(process.stdout.readline())
                assert after["phase"] == "after" and after["left_to_right"] == ["乙面板", "甲面板"], after
                summary["fixture_after"] = after
                time.sleep(0.6)
                control_second = control_select_and_capture("after")
                summary["control_phases"].append({"phase": "after", **control_second})
                second = select_and_capture("after")
                summary["phases"].append({"phase": "after", **second})
                assert first["observation_id"] != second["observation_id"]
                assert first["panel_order"] != second["panel_order"]
                assert control_first["observation_id"] != control_second["observation_id"]
                assert control_first["panel_order"] != control_second["panel_order"]

            # CLI after the swap: the same selector still reaches the stock panel.
            code, payload = run_cli("reorder-cli-after", [
                "find", resource, "--role", "push_button", "--name", "详情",
                "--in", "乙面板", "--in-role", "panel"])
            assert code == 0 and payload["found"] is True, payload
            png = out / "reorder-cli-after.png"
            summary["cli_after"] = cli_capture("reorder-cli-after-capture", [
                resource, "--role", "push_button", "--name", "详情",
                "--in", "乙面板", "--in-role", "panel"], png)
            assert summary["cli_after"]["b_pixels"] > 0
            assert summary["cli_after"]["a_pixels"] == 0
            code, payload = run_cli("reorder-cli-invoke-after", [
                "do", "invoke", resource, "--role", "push_button", "--name", "详情",
                "--in", "乙面板", "--in-role", "panel"])
            assert code == 0, payload

            # The CLI invoke before and after the swap both reached 乙, never 甲.
            presses = wait_presses(press_log, 2)
            summary["presses"] = presses
            assert len(presses) == 2, presses
            assert {press["panel"] for press in presses} == {"乙面板"}, presses

            save("phase-reorder-summary.json", summary)
            return summary
        finally:
            stop = process
            if stop.stdin:
                stop.stdin.close()
            try:
                stop.wait(0.5)
            except subprocess.TimeoutExpired:
                stop.terminate()
                try:
                    stop.wait(2)
                except subprocess.TimeoutExpired:
                    stop.kill()
                    stop.wait()
    finally:
        wm_context.__exit__(None, None, None)


# -------------------------------------------------------------------- outer
def build_fixtures(work):
    flags = shlex.split(subprocess.check_output(
        ["pkg-config", "--cflags", "--libs", "Qt5Widgets"], text=True))
    built = {}
    for name, source in [
        ("two-details", HERE / "qt_two_details_fixture.cpp"),
        ("within-cases", HERE / "qt_within_cases_fixture.cpp"),
        ("order", HERE / "qt_order_fixture.cpp"),
    ]:
        target = work / name
        subprocess.run(["g++", "-std=c++17", "-O2", "-Wall", "-Wextra", "-Werror", "-fPIC",
                        "-no-pie", str(source), "-o", str(target), *flags], check=True)
        built[name] = target
    return built


def build_helpers(work):
    helpers = work / "helpers"
    env = {**os.environ, "AI_AUTO_DESKTOP_LINUX_ATSPI_BUILD_DIR": str(helpers)}
    for script in ("build_x11_capture_helper.sh", "build_x11_xtest_helper.sh"):
        subprocess.run(["sh", f"plugins/linux_atspi/{script}"], cwd=REPO, env=env, check=True)
    return helpers / "x11_capture_helper", helpers / "x11_xtest_helper"


def outer():
    assert AAD.is_file(), AAD
    OUT.mkdir(parents=True, exist_ok=True)
    # Keep the compiled fixtures under the artifact dir so the KWin read-only
    # script can reuse the same within-cases binary.
    fixture_dir = OUT / "fixtures"
    fixture_dir.mkdir(parents=True, exist_ok=True)
    fixtures = build_fixtures(fixture_dir)
    with tempfile.TemporaryDirectory(prefix="aad-t7-") as temp:
        work = Path(temp)
        capture_helper, xtest_helper = build_helpers(work)
        identity = aad_identity(AAD)
        save("aad-outer.json", identity)
        env = phase_env(os.environ, work, AAD)
        env.update({
            "AAD_LINUX_CAPTURE_HELPER": str(capture_helper),
            "AAD_LINUX_XTEST_HELPER": str(xtest_helper),
            "T7_AAD_SHA256": identity["sha256"],
        })
        for directory in ("runtime", "config", "cache", "data"):
            (work / directory).mkdir(mode=0o700)
        available = {
            "original": fixtures["two-details"],
            "cases": fixtures["within-cases"],
            "reorder": fixtures["order"],
            # Only the three stale write cases; used for the post-handoff rerun.
            "stale": fixtures["within-cases"],
        }
        only = [name.strip() for name in os.environ.get("T7_PHASES", "").split(",")
                if name.strip()]
        unknown = set(only) - set(available)
        assert not unknown, unknown
        plan = [(name, available[name]) for name in (only or ["original", "cases", "reorder"])]
        results = {}
        for phase, fixture in plan:
            display = 150 + len(results)
            command = [
                "dbus-run-session", "--", "xvfb-run", "-a", "-n", str(display),
                "-s", "-screen 0 1024x768x24 -nolisten tcp",
                "/usr/bin/python3", str(Path(__file__).resolve()), "--inside", phase,
                "--fixture", str(fixture), "--out", str(OUT),
            ]
            save(f"launch-{phase}.json", command)
            subprocess.run(command, env=env, check=True)
            results[phase] = "ok"
        save("phases.json", results)


def inside(phase, fixture):
    global OUT
    OUT = Path(os.environ["T7_OUT"]).resolve() if "T7_OUT" in os.environ else OUT
    record_aad_identity(OUT, phase, AAD, os.environ.get("T7_AAD_SHA256"))
    if phase == "original":
        phase_original(OUT, Path(fixture))
    elif phase == "cases":
        phase_cases(OUT, Path(fixture))
    elif phase == "reorder":
        phase_reorder(OUT, Path(fixture))
    elif phase == "stale":
        phase_stale(OUT, Path(fixture))
    else:
        raise SystemExit(f"unknown phase {phase}")


def main():
    args = sys.argv[1:]
    if args and args[0] == "--inside":
        phase = args[1]
        fixture = args[args.index("--fixture") + 1]
        out = args[args.index("--out") + 1]
        os.environ["T7_OUT"] = out
        inside(phase, fixture)
        return
    outer()


if __name__ == "__main__":
    main()
