"""Original 2026-11-27 GTK wheel fixture, with interruption and replay controls."""
import gc
import json
from pathlib import Path
import sys
import time

TITLE = "AAD X11 wheel baseline"
TARGET = "Wheel target container"
CONTROL = "Wheel comparison container"
ROWS = 80


def fixture(event_path):
    import gi

    gi.require_version("Gtk", "3.0")
    gi.require_version("Gdk", "3.0")
    from gi.repository import Gdk, GLib, Gtk

    event_log = event_path.open("w", buffering=1)
    mutations = event_path.with_name("gtk-mutations.ndjson").open("w", buffering=1)
    collections = event_path.with_name("fixture-gc.ndjson").open("w", buffering=1)

    def record_collection(phase, info):
        # Separate pauses of this Python fixture from aad pacing.
        collections.write(json.dumps({"phase": phase, "generation": info["generation"],
                                      "monotonic_ns": time.monotonic_ns()}) + "\n")
    gc.callbacks.append(record_collection)
    Gtk.Settings.get_default().set_property("gtk-enable-animations", False)
    window = Gtk.Window(title=TITLE)
    window.set_default_size(740, 325)
    panels = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=24)
    panels.set_border_width(16)
    overlay = Gtk.Overlay()
    overlay.add(panels)
    window.add(overlay)
    trial = 0
    lists = {}
    cover = None
    same_cover = None
    armed = None
    received_count = 0

    def capture(widget, event, label):
        nonlocal received_count, armed
        capture_ns = time.monotonic_ns()
        discrete, direction = event.get_scroll_direction()
        smooth, dx, dy = event.get_scroll_deltas()
        row = {
            "trial": trial,
            "list": label,
            "gdk_time_ms": event.get_time(),
            "received_monotonic_ns": capture_ns,
            "direction": direction.value_nick if discrete else "smooth",
            "smooth_delta": [dx, dy] if smooth else None,
            "modifiers": int(event.get_state()[1]),
        }
        event_log.write(json.dumps(row) + "\n")
        received_count += 1
        if armed and received_count == armed["after"]:
            request, armed = armed, None
            # Mutate after the stock GTK handler consumes this detent, before
            # the next interval. Polling from another process can miss a group.
            # Run immediately after the stock handler, ahead of the next
            # GDK ping or AT-SPI request; a normal idle may trail that proof.
            GLib.idle_add(mutate, request["mode"], received_count, priority=GLib.PRIORITY_HIGH)
        return False  # Let the stock GTK scrolling handlers consume the event.

    for label, accessible_name in [("target", TARGET), ("comparison", CONTROL)]:
        model = Gtk.ListStore(str)
        for i in range(ROWS):
            model.append([f"{label} row {i + 1:02d}"])
        tree = Gtk.TreeView(model=model)
        tree.set_headers_visible(False)
        cell = Gtk.CellRendererText()
        cell.set_fixed_size(-1, 24)
        column = Gtk.TreeViewColumn("Row", cell, text=0)
        column.set_sizing(Gtk.TreeViewColumnSizing.FIXED)
        tree.append_column(column)
        tree.set_fixed_height_mode(True)
        tree.add_events(Gdk.EventMask.SCROLL_MASK)
        box = Gtk.ScrolledWindow()
        box.set_policy(Gtk.PolicyType.NEVER, Gtk.PolicyType.ALWAYS)
        box.set_kinetic_scrolling(False)
        box.get_accessible().set_name(accessible_name)
        box.add(tree)
        panels.pack_start(box, True, True, 0)
        lists[label] = (box, tree, model)

    def state():
        result = {}
        for label, (box, tree, model) in lists.items():
            visible = tree.get_visible_range()
            assert visible, label
            first, last = visible
            adjustment = box.get_vadjustment()
            result[label] = {
                "first_visible": model[first][0],
                "first_visible_index": first.get_indices()[0] + 1,
                "last_visible": model[last][0],
                "vertical_offset_px": adjustment.get_value(),
                "horizontal_offset_px": box.get_hadjustment().get_value(),
                "viewport_height_px": adjustment.get_page_size(),
                "scrollable_px": adjustment.get_upper() - adjustment.get_page_size(),
            }
        return result

    def reply(command, **fields):
        print(json.dumps({"fixture": command, "trial": trial, **fields}), flush=True)

    def mutate(command, after=None):
        nonlocal cover, same_cover
        if command == "move":
            panels.reorder_child(lists["target"][0], 1 if panels.get_children()[0] == lists["target"][0] else 0)
        elif command == "cover":
            cover = Gtk.Window(type=Gtk.WindowType.POPUP)
            box = lists["target"][0]
            _, x, y = box.get_window().get_origin()
            allocation = box.get_allocation()
            cover.move(x + allocation.x, y + allocation.y)
            cover.set_default_size(allocation.width, allocation.height)
            cover.add(Gtk.Label(label="Covered target"))
            cover.show_all()
        elif command == "same-window-cover":
            allocation = lists["target"][0].get_allocation()
            same_cover = Gtk.EventBox()
            same_cover.get_accessible().set_name("Same window covering sibling")
            same_cover.add(Gtk.Label(label="Same window covered target"))
            same_cover.set_halign(Gtk.Align.START)
            same_cover.set_valign(Gtk.Align.START)
            same_cover.set_margin_start(allocation.x)
            same_cover.set_margin_top(allocation.y)
            same_cover.set_size_request(allocation.width, allocation.height)
            same_cover.add_events(Gdk.EventMask.SCROLL_MASK)
            overlay.add_overlay(same_cover)
            overlay.set_overlay_pass_through(same_cover, False)
            same_cover.show_all()
        elif command == "disable":
            lists["target"][0].set_sensitive(False)
        else:
            raise ValueError(command)
        mutations.write(json.dumps({"trial": trial, "mode": command, "after": after,
                                   "monotonic_ns": time.monotonic_ns()}) + "\n")
        return GLib.SOURCE_REMOVE

    def publish(command):
        if trial in (1, 6, 11) and command in ("reset", "read"):
            win = window.get_window()
            width, height = win.get_width(), win.get_height()
            image = Gdk.pixbuf_get_from_window(win, 0, 0, width, height)
            image.savev(str(event_path.with_name(f"trial-{trial}-{command}.png")), "png", [], [])
        reply(command, lists=state())
        return GLib.SOURCE_REMOVE

    def on_command(fd, condition):
        nonlocal trial, cover, same_cover, armed, received_count
        line = sys.stdin.readline()
        if not line:
            Gtk.main_quit()
            return GLib.SOURCE_REMOVE
        request = json.loads(line)
        command = request["command"]
        if command == "reset":
            trial = request["trial"]
            armed, received_count = None, 0
            lists["target"][0].set_sensitive(True)
            for label, (box, _, _) in lists.items():
                box.get_vadjustment().set_value(request.get("offset", 0) if label == "target" else 600)
            GLib.timeout_add(80, publish, "reset")
        elif command == "arm-interruption":
            armed = {"after": request["after"], "mode": request["mode"]}
            GLib.timeout_add(80, publish, command)
        elif command in ("move", "cover", "same-window-cover", "disable"):
            mutate(command)
            GLib.timeout_add(80, publish, command)
        elif command == "uncover":
            cover.destroy()
            cover = None
            GLib.timeout_add(80, publish, "uncover")
        elif command == "same-window-uncover":
            same_cover.destroy()
            same_cover = None
            GLib.timeout_add(80, publish, command)
        elif command == "horizontal":
            box, tree, _ = lists["target"]
            box.set_policy(Gtk.PolicyType.ALWAYS, Gtk.PolicyType.ALWAYS)
            tree.get_column(0).set_fixed_width(1600)
            GLib.timeout_add(80, publish, "horizontal")
        elif command == "horizontal-reset":
            lists["target"][0].get_hadjustment().set_value(request["offset"])
            trial = request["trial"]
            GLib.timeout_add(80, publish, "horizontal-reset")
        elif command == "read":
            GLib.timeout_add(350, publish, "read")
        else:
            raise ValueError(command)
        return GLib.SOURCE_CONTINUE

    window.connect("destroy", Gtk.main_quit)
    window.show_all()

    def dispatch(event, *_):
        if event.type == Gdk.EventType.SCROLL:
            recipient = Gtk.get_event_widget(event)
            label = "outside-lists"
            for name, (box, _, _) in lists.items():
                if recipient == box or recipient.is_ancestor(box):
                    label = name
                    break
            if same_cover and (recipient == same_cover or recipient.is_ancestor(same_cover)):
                label = "same-window-cover"
            # Observe application receipt even when GTK suppresses propagation
            # to an insensitive child; then let the stock handler act normally.
            capture(recipient, event, label)
        Gtk.main_do_event(event)

    Gdk.event_handler_set(dispatch, None)
    stalls = event_path.with_name("fixture-stalls.ndjson").open("w", buffering=1)
    last_tick = [time.monotonic_ns()]

    def tick():
        now = time.monotonic_ns()
        if now - last_tick[0] > 30_000_000:
            stalls.write(json.dumps({"trial": trial, "start_ns": last_tick[0], "end_ns": now}) + "\n")
        last_tick[0] = now
        return GLib.SOURCE_CONTINUE
    GLib.timeout_add(10, tick)
    GLib.io_add_watch(0, GLib.PRIORITY_DEFAULT, GLib.IO_IN | GLib.IO_HUP, on_command)
    GLib.idle_add(reply_ready, reply, Gdk, Gtk)
    Gtk.main()


def reply_ready(reply, gdk, gtk):
    version = f"{gtk.get_major_version()}.{gtk.get_minor_version()}.{gtk.get_micro_version()}"
    reply("ready", display=gdk.Display.get_default().get_name(), gtk=version)
    return False


if __name__ == "__main__":
    fixture(Path(sys.argv[1]))
