#!/usr/bin/env python3
"""Check `aad assist --desktop` on X11, inside an Xvfb of its own.

Needs Xvfb, xauth, openbox, xprop, xev, xdotool, xsetroot and xclip. Starts a private X
server, so the user's desktop is not touched. Checks, each by an effect:
- the stream's pixels are the screen's (the root colour set with xsetroot);
- a still screen sends nothing; moving a window sends patches smaller than
  the screen, and the picture patched together matches a fresh keyframe;
- the pointer goes where the viewer points (read back with xdotool);
- clicks, keys, typed text (a character the keyboard map lacks included) and
  the wheel reach an xev window as X events; Shift held by a viewer that
  leaves is let go;
- the clipboard comes back as xclip holds it; cursor messages carry a shape;
- --list-screens lists the display and the xev window, and --window streams
  just that window.

AAD overrides the aad binary (default target/debug/aad).
"""
import base64
from contextlib import ExitStack, contextmanager
import io
import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(HERE))
sys.path.insert(0, os.path.join(REPO, "tests", "windows"))
from PIL import Image  # noqa: E402
import verify_assist  # noqa: E402
from verify_assist import Viewer  # noqa: E402
from verify_assist_tiles import apply, patches, worst_tile  # noqa: E402
from verify_assist_video import frames_until, listen  # noqa: E402

AAD = os.environ.get("AAD", os.path.join(REPO, "target", "debug", "aad"))
verify_assist.AAD = AAD
WIDTH, HEIGHT = 1280, 800
PROBE = "AADAssistProbe"


@contextmanager
def start_assist(*arguments):
    process = subprocess.Popen([AAD, "--compact", "assist", *arguments], stdout=subprocess.PIPE,
                               stderr=subprocess.PIPE, text=True, encoding="utf-8")
    try:
        line = process.stdout.readline()
        if not line:
            stop(process)
            raise RuntimeError(f"aad assist did not announce a viewer: {process.stderr.read()}")
        yield process, json.loads(line)
    finally:
        stop(process)


def x(*command, **kwargs):
    return subprocess.run(list(command), capture_output=True, text=True, **kwargs)


def tiles_frame(viewer, seconds=8):
    _, frames = frames_until(viewer, seconds, lambda s, f: any(x["codec"] == 6 for x in f))
    return [f for f in frames if f["codec"] == 6]


def collect(viewer, kind, seconds):
    import queue
    found, deadline = [], time.time() + seconds
    while time.time() < deadline:
        try:
            message = viewer.inbox.get(timeout=0.1)
        except queue.Empty:
            continue
        if message and message.get("type") == kind:
            found.append(message)
    return found


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=1)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def private_desktop(stack, directory):
    # Share the former three startup sleeps across the actual readiness checks.
    deadline = time.monotonic() + 3.5
    children = []

    def start(*args, stdout=subprocess.DEVNULL, **kwargs):
        child = subprocess.Popen(args, stdout=stdout, **kwargs)
        stack.callback(stop, child)
        children.append(child)

    def remaining(stage):
        for child in children:
            if child.poll() is not None:
                raise RuntimeError(f"{child.args[0]} exited with {child.returncode} while waiting for {stage}")
        left = deadline - time.monotonic()
        if left <= 0:
            raise RuntimeError(f"desktop startup timed out waiting for {stage}")
        return left

    def wait(stage, ready):
        while True:
            try:
                value = ready(remaining(stage))
            except subprocess.TimeoutExpired as error:
                raise RuntimeError(f"desktop startup timed out waiting for {stage}") from error
            left = remaining(stage)
            if value:
                return value
            time.sleep(min(0.05, left))

    for key in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "SESSION_MANAGER"):
        os.environ.pop(key, None)
    os.environ.update(XDG_SESSION_TYPE="x11", XAUTHORITY=str(directory / "Xauthority"))
    cookie = secrets.token_hex(16)

    def authorize(display):
        x("xauth", "-q", input=f"add {display} . {cookie}\n", check=True, timeout=remaining("xauth"))

    # Xvfb loads the cookie before it chooses a free display. Add the
    # matching client entry only after this server reports its number.
    authorize(":0")
    number = directory / "display"
    with number.open("w") as output:
        fd = output.fileno()
        start("Xvfb", "-displayfd", str(fd), "-screen", "0", f"{WIDTH}x{HEIGHT}x24",
              "-nolisten", "tcp", "-noreset", "-auth", os.environ["XAUTHORITY"], pass_fds=(fd,))
    display = wait("Xvfb -displayfd", lambda _: re.fullmatch(r"([0-9]+)\n", number.read_text()))
    os.environ["DISPLAY"] = ":" + display[1]
    authorize(os.environ["DISPLAY"])
    start("openbox")
    wait("Openbox _NET_SUPPORTING_WM_CHECK", lambda left: re.search(
        r"0x[1-9a-fA-F]", x("xprop", "-root", "_NET_SUPPORTING_WM_CHECK", timeout=left).stdout))
    x("xsetroot", "-solid", "#336699", check=True, timeout=remaining("xsetroot"))
    events = directory / "xev.log"
    start("xev", "-geometry", "400x300+200+150", "-name", PROBE,
          stdout=stack.enter_context(events.open("w")))

    def visible(left):
        # xev reports its own outer window ID. Match it against the mapped
        # client list, even when another window happens to have the same name.
        window = re.match(r"Outer window is (0x[0-9a-fA-F]+),", events.read_text())
        if not window:
            return None
        listing = x(AAD, "--compact", "assist", "--list-screens", check=True, timeout=left)
        try:
            listed = json.loads(listing.stdout)
            matches = [w for w in listed["windows"] if w["title"] == PROBE]
            monitors = listed["monitors"]
        except (ValueError, KeyError, TypeError) as error:
            raise RuntimeError("invalid aad assist --list-screens response") from error
        if len(matches) > 1:
            raise RuntimeError(f"expected one visible {PROBE} window, found {len(matches)}")
        if not matches or not monitors:
            return None
        if matches[0].get("window") != window[1] or not int(window[1], 16):
            raise RuntimeError(f"{PROBE} window ID does not match xev's {window[1]}")
        return listed, matches[0]

    listed, probe = wait(f"xev {PROBE} in aad assist --list-screens", visible)
    return listed, probe, events


def main():
    result = {}
    with tempfile.TemporaryDirectory(prefix="aad-assist-") as tmp, ExitStack() as stack:
        listed, probe, events = private_desktop(stack, Path(tmp))
        result["lists_display_and_window"] = bool(listed["monitors"]) and probe is not None
        with start_assist("--desktop", "--codecs", "tiles") as (assist, announce):
            result["capture"] = announce["source"].get("capture")
            viewer = listen(Viewer(announce["websocket"]))
            # Cursor messages are kept as they pass, the first with its shape.
            cursors = []
            original = viewer.inbox.get

            def tapped(*a, **k):
                message = original(*a, **k)
                if message and message.get("type") == "cursor":
                    cursors.append(message)
                return message

            viewer.inbox.get = tapped
            viewer.send({"type": "hello", "accept": ["tiles"]})
            frames = tiles_frame(viewer)
            canvas = None
            for frame in frames:
                canvas = apply(canvas, frame)
            result["frame_size"] = list(canvas.size)
            # Lossy WebP: within a few steps of the colour.
            pixel = canvas.getpixel((10, 10))
            result["root_pixel"] = list(pixel)
            result["root_colour_seen"] = all(abs(a - b) <= 6 for a, b in zip(pixel, (0x33, 0x66, 0x99)))
            _, still = frames_until(viewer, 3.0)
            result["still_screen_frames"] = len([f for f in still if f["codec"] == 6])
            # Move the window: only where it was and is are sent.
            wid = probe["window"]
            x("xdotool", "windowmove", str(int(wid, 16)), "420", "260")
            moved = tiles_frame(viewer, 3)
            area = sum(p["rect"][2] * p["rect"][3] for f in moved for p in patches(f))
            result["move_patch_share"] = round(area / (WIDTH * HEIGHT), 3)
            for frame in moved:
                canvas = apply(canvas, frame)
            viewer.send({"type": "keyframe"})
            later = tiles_frame(viewer, 6)
            index = next(i for i, f in enumerate(later) if f["keyframe"])
            for frame in later[:index]:
                canvas = apply(canvas, frame)
            result["worst_tile_vs_keyframe"] = round(worst_tile(canvas, apply(None, later[index])), 1)
            # The pointer goes where the viewer points.
            viewer.send({"type": "mouse", "action": "move", "x": 0.5, "y": 0.5})
            time.sleep(0.3)
            location = dict(re.findall(r"(\w+):(\d+)", x("xdotool", "getmouselocation").stdout))
            result["pointer_at"] = [int(location.get("x", -1)), int(location.get("y", -1))]
            # Click in the xev window (now at 420,260), type, scroll.
            fx, fy = (420 + 200) / WIDTH, (260 + 150) / HEIGHT
            for action in ("move", "down", "up"):
                viewer.send({"type": "mouse", "action": action, "button": "left", "x": fx, "y": fy})
                time.sleep(0.1)
            viewer.send({"type": "text", "text": "aZ;中"})
            viewer.send({"type": "key", "action": "down", "key": "Control", "code": "ControlLeft"})
            viewer.send({"type": "key", "action": "up", "key": "Control", "code": "ControlLeft"})
            viewer.send({"type": "mouse", "action": "wheel", "x": fx, "y": fy, "dx": 0, "dy": 100})
            # Hold Shift and leave.
            viewer.send({"type": "key", "action": "down", "key": "Shift", "code": "ShiftLeft"})
            collect(viewer, "cursor", 1.0)
            viewer.close()
            time.sleep(1.0)
            # The clipboard as xclip holds it.
            subprocess.run(["xclip", "-selection", "clipboard"], input="from the X clipboard", text=True)
            second = listen(Viewer(announce["websocket"]))
            second.send({"type": "clipboard"})
            answers, errors = [], []
            deadline = time.time() + 6
            while time.time() < deadline and not answers and not errors:
                try:
                    message = second.inbox.get(timeout=6)
                except Exception:
                    errors.append(f"nothing from the server; it exited: {assist.poll()}")
                    break
                if message and message.get("type") == "clipboard":
                    answers.append(message)
                elif message and message.get("type") == "error":
                    errors.append(message["message"])
            result["clipboard_errors"] = errors
            second.close()
        result["assist_stderr"] = assist.stderr.read()[-800:]
        log = events.read_text()
        # What each key press typed, as xev decodes it.
        presses = re.findall(r'KeyPress event[^\n]*\n[^\n]*\n[^\n]*\n\s+XLookupString gives \d+ bytes: (?:\([0-9a-f ]+\) )?"(.*)"', log)
        result["typed_strings"] = [t for t in presses if t]
        result["text_reaches_window"] = "aZ;中" in "".join(presses)
        result["click_reaches_window"] = "ButtonPress event" in log and "button 1," in log
        result["ctrl_reaches_window"] = "Control_L" in log
        result["wheel_reaches_window"] = "button 5," in log
        result["shift_let_go"] = bool(re.search(r"KeyRelease event.*\n.*\n.*Shift_L", log))
        shaped = [c for c in cursors if c.get("shape")]
        result["cursor_shape"] = bool(shaped) and Image.open(io.BytesIO(base64.b64decode(shaped[0]["shape"]["png"]))).size == (
            shaped[0]["shape"]["width"], shaped[0]["shape"]["height"])
        result["clipboard"] = answers[0].get("text") if answers else None
        # Just the window.
        with start_assist("--desktop", "--window", wid, "--codecs", "tiles", "--view-only") as (_, announce):
            viewer = listen(Viewer(announce["websocket"]))
            viewer.send({"type": "hello", "accept": ["tiles"]})
            window_frames = tiles_frame(viewer)
            viewer.close()
            result["window_frame_size"] = [window_frames[0]["width"], window_frames[0]["height"]]
    result["passed"] = (result.get("lists_display_and_window") and result.get("capture") == "x11-damage"
                        and result.get("frame_size") == [WIDTH, HEIGHT] and result.get("root_colour_seen")
                        and result.get("still_screen_frames") == 0 and 0 < result.get("move_patch_share", 1) < 0.5
                        and result.get("worst_tile_vs_keyframe", 99) < 24
                        and abs(result["pointer_at"][0] - WIDTH // 2) <= 1 and abs(result["pointer_at"][1] - HEIGHT // 2) <= 1
                        and result["text_reaches_window"] and result["click_reaches_window"]
                        and result["ctrl_reaches_window"] and result["wheel_reaches_window"] and result["shift_let_go"]
                        and result["cursor_shape"] and result["clipboard"] == "from the X clipboard"
                        and result.get("window_frame_size") == [400, 300])
    print(json.dumps(result, ensure_ascii=False, indent=1))
    return 0 if result["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
