#!/usr/bin/python3
"""System GTK3/GTK4 controls and independent stdout truth for the trial."""
import json
import os
import sys
import time
import gi

VERSION = sys.argv[1]
USER = len(sys.argv) > 2 and sys.argv[2] == 'user'
print(json.dumps(dict(kind='starting', gtk=VERSION, pid=os.getpid())), flush=True)
gi.require_version('Gtk', VERSION + '.0')
from gi.repository import Gtk, GLib, Gdk


def emit(kind, **data):
    print(json.dumps(dict(kind=kind, time_ns=time.monotonic_ns(), pid=os.getpid(), **data)), flush=True)


def name(widget, label):
    if VERSION == '3':
        widget.get_accessible().set_name(label)
    else:
        widget.update_property([Gtk.AccessibleProperty.LABEL], [label])
    return widget


def start(app=None):
    win = Gtk.Window()
    win.set_title('GTK semantic user A' if USER else 'GTK' + VERSION + ' semantic target B')
    win.set_default_size(480 if USER else 700, 430 if USER else 860)
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=10)
    if VERSION == '3':
        win.add(box)
    else:
        win.set_child(box)

    def add(w):
        if VERSION == '3':
            box.pack_start(w, False, False, 0)
        else:
            box.append(w)

    if USER:
        entry = name(Gtk.Entry(), 'User stream A')
        add(Gtk.Label(label='Simulated user: keep focus and pointer here'))
        add(entry)
        def key(_widget, event):
            emit('key', char=event.string, keyval=event.keyval)
            return False
        entry.connect('key-press-event', key)
        entry.connect('focus-in-event', lambda *a: emit('entry-focus', focused=True) or False)
        entry.connect('focus-out-event', lambda *a: emit('entry-focus', focused=False) or False)
        win.connect('focus-in-event', lambda *a: emit('window-focus', focused=True) or False)
        win.connect('focus-out-event', lambda *a: emit('window-focus', focused=False) or False)
        win.show_all()
        entry.grab_focus()
        GLib.timeout_add(250, lambda: emit('user-text', value=entry.get_text()) or True)
        emit('ready', gtk=VERSION, user=True, version=[Gtk.get_major_version(),Gtk.get_minor_version(),Gtk.get_micro_version()])
        return

    clicks = [0]
    button = name(Gtk.Button(label='Trial button'), 'Trial button')
    def click(_button):
        clicks[0] += 1
        emit('button', clicks=clicks[0])
    button.connect('clicked', click)
    add(button)
    entry = name(Gtk.Entry(), 'Trial entry')
    entry.set_text('entry baseline')
    add(entry)
    text = name(Gtk.TextView(), 'Trial multiline')
    text.get_buffer().set_text('multiline baseline')
    text.set_size_request(-1, 80)
    add(text)
    # Negative controls: semantic writes must leave each of these unchanged.
    def row(*widgets):
        line = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=8)
        for widget in widgets:
            (line.pack_start(widget, True, True, 0) if VERSION == '3' else line.append(widget))
        add(line)
    disabled_clicks = [0]
    disabled = name(Gtk.Button(label='Trial disabled button'), 'Trial disabled button')
    disabled.connect('clicked', lambda _b: disabled_clicks.__setitem__(0, disabled_clicks[0] + 1))
    disabled.set_sensitive(False)
    # GTK 4 gives a masked GtkEntry the plain Text role; GtkPasswordEntry
    # reports PasswordText. GTK 3 reports PasswordText for both.
    masked = name(Gtk.Entry(), 'Trial masked entry')
    masked.set_visibility(False)
    masked.set_text('masked baseline')
    password = Gtk.Entry() if VERSION == '3' else Gtk.PasswordEntry()
    if VERSION == '3':
        password.set_visibility(False)
    name(password, 'Trial password')
    password.set_text('password baseline')
    row(disabled, masked, password)
    readonly = name(Gtk.TextView(), 'Trial readonly multiline')
    readonly.get_buffer().set_text('readonly baseline')
    readonly.set_editable(False)
    readonly.set_size_request(-1, 40)
    add(readonly)
    check = name(Gtk.CheckButton(label='Trial check'), 'Trial check')
    add(check)
    if VERSION == '3':
        dropdown = name(Gtk.ComboBoxText(), 'Trial dropdown')
        for option in ['Alpha', 'Beta', 'Gamma']:
            dropdown.append_text(option)
        dropdown.set_active(0)
    else:
        dropdown = name(Gtk.DropDown.new_from_strings(['Alpha', 'Beta', 'Gamma']), 'Trial dropdown')
        dropdown.set_selected(0)
    add(dropdown)
    spin = name(Gtk.SpinButton.new_with_range(0, 100, 1), 'Trial spin')
    spin.set_value(10)
    add(spin)
    scale = name(Gtk.Scale.new_with_range(Gtk.Orientation.HORIZONTAL, 0, 100, 1), 'Trial scale')
    scale.set_value(20)
    add(scale)
    listing = name(Gtk.ListBox(), 'Trial list')
    listing.set_selection_mode(Gtk.SelectionMode.SINGLE)
    for i in range(30):
        row = name(Gtk.ListBoxRow(), 'Trial row %02d' % i)
        label = Gtk.Label(label='Row %02d' % i)
        if VERSION == '3':
            row.add(label)
            listing.add(row)
        else:
            row.set_child(label)
            listing.append(row)
    scroll = name(Gtk.ScrolledWindow(), 'Trial list scroll')
    scroll.set_size_request(-1, 160)
    if VERSION == '3':
        scroll.add(listing)
    else:
        scroll.set_child(listing)
    add(scroll)

    def state():
        buf = text.get_buffer()
        selected = listing.get_selected_row()
        emit('state', gtk=VERSION, button=clicks[0], entry=entry.get_text(),
             multiline=buf.get_text(buf.get_start_iter(), buf.get_end_iter(), True),
             check=check.get_active(), dropdown=(dropdown.get_active() if VERSION == '3' else dropdown.get_selected()),
             spin=spin.get_value(), spin_text=spin.get_text(), scale=scale.get_value(),
             list=None if selected is None else selected.get_index(),
             disabled_button=disabled_clicks[0], masked=masked.get_text(), password=password.get_text(),
             readonly_multiline=readonly.get_buffer().get_text(readonly.get_buffer().get_start_iter(),
                                                               readonly.get_buffer().get_end_iter(), True), scroll=scroll.get_vadjustment().get_value(),
             sensitive={n: w.get_sensitive() for n, w in [('button',button),('entry',entry),('multiline',text),('check',check),('dropdown',dropdown),('spin',spin),('scale',scale),('list',listing)]})
        return True
    if VERSION == '3':
        win.show_all()
    else:
        win.present()
    GLib.timeout_add(100, state)
    emit('ready', gtk=VERSION, user=False, version=[Gtk.get_major_version(),Gtk.get_minor_version(),Gtk.get_micro_version()])


if VERSION == '3':
    start()
    Gtk.main()
else:
    Gtk.init()
    start()
    GLib.MainLoop().run()
