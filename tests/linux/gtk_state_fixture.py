"""Eight stock GTK controls for the private X11 state comparison trial."""
import json
import os
from pathlib import Path
import sys
import time

import gi

major, mode, output = sys.argv[1:]
gi.require_version("Gtk", major + ".0")
from gi.repository import GLib, Gtk

GLib.set_prgname("aad-gtk-states-" + major + "-" + mode)
loop = GLib.MainLoop()
window = Gtk.Window(title="AAD State " + mode + " GTK" + major)
window.set_default_size(650 if mode == "B" else 420, 680 if mode == "B" else 280)
box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8)
for edge in ("top", "bottom", "start", "end"):
    getattr(box, "set_margin_" + edge)(12)
widgets = {}
clicks = []
keys = []


def name(widget, label):
    if major == "3":
        widget.get_accessible().set_name(label)
    else:
        widget.update_property([Gtk.AccessibleProperty.LABEL], [label])
    widgets[label] = widget
    return widget


def add(widget):
    (box.add if major == "3" else box.append)(widget)


entry = name(Gtk.Entry(), "single")
entry.set_text("" if mode == "A" else "single-original")
if mode == "A":
    add(entry)
    add(Gtk.Label(label="Simulated user: q every 80 ms"))
    def key_received(_widget, event):
        keys.append({"time": time.monotonic(), "keyval": event.keyval})
        return False
    entry.connect("key-press-event", key_received)
else:
    button = name(Gtk.Button(label="button"), "button")
    button.connect("clicked", lambda *_: clicks.append(time.monotonic()))
    add(button)
    add(entry)
    multi = name(Gtk.TextView(), "multi")
    multi.get_buffer().set_text("multi-original")
    multi.set_size_request(-1, 80)
    add(multi)
    check = name(Gtk.CheckButton(label="check"), "check")
    add(check)
    if major == "3":
        dropdown = Gtk.ComboBoxText()
        for label in ("red", "green", "blue"):
            dropdown.append_text(label)
        dropdown.set_active(0)
    else:
        dropdown = Gtk.DropDown.new_from_strings(["red", "green", "blue"])
    name(dropdown, "dropdown")
    add(dropdown)
    spin = name(Gtk.SpinButton.new_with_range(0, 100, 1), "spin")
    spin.set_value(5)
    add(spin)
    slider = name(Gtk.Scale.new_with_range(Gtk.Orientation.HORIZONTAL, 0, 100, 1), "slider")
    slider.set_value(10)
    add(slider)
    listing = name(Gtk.ListBox(), "list")
    listing.set_selection_mode(Gtk.SelectionMode.SINGLE)
    for index in range(20):
        row = name(Gtk.ListBoxRow(), "row-%02d" % index)
        label = Gtk.Label(label="item-%02d" % index)
        (row.add if major == "3" else row.set_child)(label)
        (listing.add if major == "3" else listing.append)(row)
    scroll = Gtk.ScrolledWindow()
    scroll.set_size_request(-1, 150)
    (scroll.add if major == "3" else scroll.set_child)(listing)
    add(scroll)

if major == "3":
    window.add(box)
    window.connect("destroy", lambda *_: loop.quit())
    window.show_all()
else:
    window.set_child(box)
    window.connect("close-request", lambda *_: loop.quit())
    window.present()
if mode == "A":
    entry.grab_focus()


def truth():
    result = {
        "pid": os.getpid(), "gtk": [Gtk.get_major_version(), Gtk.get_minor_version(), Gtk.get_micro_version()],
        "mode": mode, "time": time.monotonic(), "single": entry.get_text(),
        "clicks": clicks, "keys": keys,
        "widgets": {key: {"sensitive": obj.is_sensitive(), "visible": obj.get_visible(),
                          "mapped": obj.get_mapped(), "width": obj.get_allocated_width(),
                          "height": obj.get_allocated_height()} for key, obj in widgets.items()},
    }
    if mode == "B":
        buf = multi.get_buffer()
        result.update(multi=buf.get_text(buf.get_start_iter(), buf.get_end_iter(), True),
                      check=check.get_active(), spin=spin.get_value(), slider=slider.get_value(),
                      dropdown=dropdown.get_active() if major == "3" else dropdown.get_selected(),
                      selected=listing.get_selected_row().get_index() if listing.get_selected_row() else None)
        # A disabled version of the same button is the negative control.
        disabled = Path(output + ".disable").exists()
        button.set_sensitive(not disabled)
        result["disabled_phase"] = disabled
    temp = Path(output + ".tmp")
    temp.write_text(json.dumps(result, indent=2) + "\n")
    temp.replace(output)
    return True


GLib.timeout_add(40, truth)
loop.run()
