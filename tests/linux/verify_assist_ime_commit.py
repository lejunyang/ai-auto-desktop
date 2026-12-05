"""With GTK 3 and Fcitx5 Pinyin installed, run under xvfb-run -a dbus-run-session."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

from verify_assist_clipboard_x11 import AAD, Client


def widget():
    import gi
    gi.require_version("Gtk", "3.0")
    from gi.repository import Gtk
    window = Gtk.Window(title="aad-ime-test")
    entry = Gtk.Entry()
    entry.connect("preedit-changed", lambda _, text: print(json.dumps({"preedit": text}), flush=True))
    entry.connect("changed", lambda e: print(json.dumps({"entry": e.get_text()}), flush=True))
    window.add(entry)
    window.show_all()
    entry.grab_focus()
    Gtk.main()


def observe(events, start, predicate):
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        rows = [json.loads(line) for line in events.read_text().splitlines()[start:]]
        if any(predicate(row) for row in rows):
            return rows
        time.sleep(.05)
    raise AssertionError(f"missing expected input event in {rows}")


def main(work):
    config = work / "fcitx5"
    config.mkdir()
    (config / "profile").write_text(
        "[Groups/0]\nName=Default\nDefault Layout=us\nDefaultIM=pinyin\n"
        "[Groups/0/Items/0]\nName=keyboard-us\n[Groups/0/Items/1]\nName=pinyin\n"
        "[GroupOrder]\n0=Default\n")
    env = dict(os.environ, XDG_CONFIG_HOME=str(work), GTK_IM_MODULE="fcitx",
               XMODIFIERS="@im=fcitx", GDK_BACKEND="x11", NO_AT_BRIDGE="1")
    children = []
    events = work / "events"
    try:
        children.append(subprocess.Popen(["fcitx5", "-D", "--disable", "cloudpinyin,clipboard,wayland,waylandim"],
                                         env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))
        time.sleep(1)
        with events.open("w") as output:
            children.append(subprocess.Popen([sys.executable, __file__, "widget"], env=env, stdout=output))
        win = subprocess.check_output(["xdotool", "search", "--sync", "--name", "^aad-ime-test$"], timeout=8).split()[0]
        subprocess.run(["xdotool", "windowfocus", "--sync", win], check=True)
        subprocess.run(["fcitx5-remote", "-s", "pinyin"], env=env, check=True)
        subprocess.run(["fcitx5-remote", "-o"], env=env, check=True)
        aad = subprocess.Popen([AAD, "--compact", "assist", "--desktop", "--codecs", "jpeg"], env=env,
                               stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        children.append(aad)
        client = Client(json.loads(aad.stdout.readline())["websocket"])
        client.wait(lambda m: m["type"] == "ready")
        client.send({"type": "take"})
        client.wait(lambda m: m["type"] == "control" and m["you"])

        # The same physical keys really do start a composition in this widget.
        subprocess.run(["xdotool", "key", "n", "i"], check=True)
        observe(events, 0, lambda row: bool(row.get("preedit")))
        subprocess.run(["xdotool", "key", "Escape"], check=True)
        observe(events, 0, lambda row: row.get("preedit") == "")
        start = len(events.read_text().splitlines())
        text = "nihao你好"
        client.send({"type": "text", "text": text, "committed": True, "modifiers": []})
        rows = observe(events, start, lambda row: row.get("entry") == text)
        assert not any(row.get("preedit") for row in rows), rows
        assert subprocess.check_output(["fcitx5-remote", "-n"], env=env, text=True).strip() == "pinyin"
    finally:
        for child in reversed(children):
            child.terminate()
            child.wait(timeout=5)


if __name__ == "__main__":
    if sys.argv[1:] == ["widget"]:
        widget()
    else:
        with tempfile.TemporaryDirectory() as directory:
            main(Path(directory))
