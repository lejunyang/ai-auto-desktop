"""The person at the desk: a focused GTK text view that records its text.

Every change is written to <out>/fixture-text.json; touching <out>/reset-fixture
clears it and answers with <out>/fixture-reset-ready.
"""
import json
import sys
import time
from pathlib import Path

import gi

gi.require_version("Gtk", "3.0")
from gi.repository import GLib, Gtk  # noqa: E402

out = Path(sys.argv[1])
window = Gtk.Window(title="AAD User Fixture")
window.set_default_size(350, 250)
window.move(980, 80)
view = Gtk.TextView()
window.add(view)
buffer = view.get_buffer()


def changed(buf):
    text = buf.get_text(buf.get_start_iter(), buf.get_end_iter(), True)
    tmp = out / "fixture-text.tmp"
    tmp.write_text(json.dumps({"monotonic": time.monotonic(), "text": text}))
    tmp.replace(out / "fixture-text.json")


def reset():
    request = out / "reset-fixture"
    if request.exists():
        request.unlink()
        buffer.set_text("")
        (out / "fixture-reset-ready").write_text("ready")
    return True


buffer.connect("changed", changed)
GLib.timeout_add(10, reset)
window.connect("destroy", Gtk.main_quit)
window.show_all()
view.grab_focus()
Gtk.main()
