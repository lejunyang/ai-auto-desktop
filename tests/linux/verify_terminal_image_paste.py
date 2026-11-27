"""Run under xvfb-run. A foreground terminal helper gets only the PNG."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import tty
from concurrent.futures import ThreadPoolExecutor

from verify_assist_clipboard_x11 import AAD, Client, png


def read_clip(target):
    return subprocess.run(["xclip", "-selection", "clipboard", "-o", "-t", target],
                          capture_output=True, timeout=5)


def wait_for(path):
    end = time.monotonic() + 5
    while not path.exists():
        if time.monotonic() >= end:
            raise TimeoutError(path)
        time.sleep(.02)


def reader(work):
    tty.setraw(0)
    (work / "ready").touch()
    if os.read(0, 1) != b"\x16":
        raise ValueError("expected Ctrl+V")
    (work / "key").touch()
    wait_for(work / "checked")
    (work / "targets").write_bytes(read_clip("TARGETS").stdout)
    (work / "image").write_bytes(read_clip("image/png").stdout)
    # Keep the target focused until its paste completes.
    wait_for(work / "done")


def main(work):
    terminal = subprocess.Popen(["xterm", "-title", "aad-terminal-image-test", "-e",
                                 sys.executable, __file__, str(work)])
    try:
        wait_for(work / "ready")
        window = subprocess.check_output(["xdotool", "search", "--name", "^aad-terminal-image-test$"]).split()[0]
        subprocess.run(["xdotool", "windowfocus", "--sync", window], check=True)
        with subprocess.Popen([AAD, "--compact", "assist", "--desktop", "--codecs", "jpeg"],
                              stdout=subprocess.PIPE, stdin=subprocess.PIPE, text=True) as aad:
            try:
                client = Client(json.loads(aad.stdout.readline())["websocket"])
                client.wait(lambda m: m["type"] == "ready")
                client.send({"type": "take"})
                picture = png(32, 32)
                with ThreadPoolExecutor(1) as pool:
                    result = pool.submit(client.paste, {"text/plain": "private text"},
                                         [("test.png", "image/png", picture)])
                    wait_for(work / "key")
                    outside = read_clip("image/png")
                    assert outside.returncode != 0 and not outside.stdout
                    (work / "checked").touch()
                    assert result.result(timeout=12)["state"] == "pasted"
                assert (work / "targets").read_bytes().splitlines() == [b"TARGETS", b"image/png"]
                assert (work / "image").read_bytes() == picture
            finally:
                aad.terminate()
                aad.wait(timeout=5)
    finally:
        (work / "done").touch()
        terminal.terminate()
        terminal.wait(timeout=5)


if __name__ == "__main__":
    if len(sys.argv) == 2:
        reader(Path(sys.argv[1]))
    else:
        with tempfile.TemporaryDirectory() as directory:
            main(Path(directory))
