#!/usr/bin/env python3
"""Default type-text against real keyboard state, on an Xvfb of its own.

What a key types depends on Caps Lock and the active layout group, and keycodes
lent to characters the layout lacks belong to every client. Each case reads what
a real window received, and the lent keycodes afterwards.

    verify_x11_type_layout.py [path to x11_xtest_helper]
"""
import ctypes as c
import json
import os
import pathlib
import signal
import subprocess
import sys
import time

ROOT = pathlib.Path(__file__).resolve().parents[2]
HELPER = sys.argv[1] if len(sys.argv) > 1 else str(
    ROOT / "plugins/linux_atspi/.build/x11_xtest_helper")

X = c.CDLL("libX11.so.6")
for name in ("XOpenDisplay", "XCreateSimpleWindow", "XDefaultRootWindow", "XGetKeyboardMapping"):
    getattr(X, name).restype = c.c_void_p
X.XInternAtom.restype = c.c_ulong


class KeyEvent(c.Structure):
    _fields_ = [("type", c.c_int), ("serial", c.c_ulong), ("send_event", c.c_int),
                ("display", c.c_void_p), ("window", c.c_ulong), ("root", c.c_ulong),
                ("subwindow", c.c_ulong), ("time", c.c_ulong), ("x", c.c_int), ("y", c.c_int),
                ("x_root", c.c_int), ("y_root", c.c_int), ("state", c.c_uint),
                ("keycode", c.c_uint), ("same_screen", c.c_int)]


class Event(c.Union):
    _fields_ = [("type", c.c_int), ("key", KeyEvent), ("pad", c.c_long * 24)]


class Window:
    """A focused window that records the characters its key presses mean."""

    def __init__(self):
        self.display = c.c_void_p(X.XOpenDisplay(None))
        assert self.display, "no display"
        root = c.c_void_p(X.XDefaultRootWindow(self.display))
        self.window = c.c_void_p(X.XCreateSimpleWindow(
            self.display, root, 0, 0, 300, 200, 0, c.c_ulong(0), c.c_ulong(0)))
        pid = (c.c_ulong * 1)(os.getpid())
        X.XChangeProperty(self.display, self.window, c.c_ulong(self.atom("_NET_WM_PID")),
                          c.c_ulong(6), 32, 0, pid, 1)
        X.XSelectInput(self.display, self.window, c.c_long(1))
        X.XMapWindow(self.display, self.window)
        X.XSync(self.display, 0)
        time.sleep(0.2)
        X.XSetInputFocus(self.display, self.window, 1, c.c_ulong(0))
        X.XSync(self.display, 0)

    def atom(self, name):
        return X.XInternAtom(self.display, name.encode(), 0)

    def read(self, seconds=0.0):
        text, until = "", time.monotonic() + seconds
        while True:
            while X.XPending(self.display):
                event = Event()
                X.XNextEvent(self.display, c.byref(event))
                if event.type == 34:
                    X.XRefreshKeyboardMapping(c.byref(event))
                elif event.type == 2:
                    symbol, held = c.c_ulong(), c.create_string_buffer(16)
                    X.XLookupString(c.byref(event), held, 16, c.byref(symbol), None)
                    value = symbol.value
                    if value & 0xFF000000 == 0x01000000:
                        text += chr(value & 0xFFFFFF)
                    elif value <= 0xFF:
                        text += chr(value)
                    elif value == 0xFF0D:
                        text += "\n"
            if time.monotonic() >= until:
                return text
            time.sleep(0.0005)

    def keymap(self):
        width = c.c_int()
        rows = X.XGetKeyboardMapping(self.display, c.c_ubyte(8), 248, c.byref(width))
        cells = c.cast(rows, c.POINTER(c.c_ulong))
        found = {8 + i: tuple(cells[i * width.value + j] for j in range(width.value))
                 for i in range(248)}
        X.XFree(c.c_void_p(rows))
        return {code: row for code, row in found.items() if any(row)}

    def lock(self, caps, group):
        # Both groups and locks are server state, as a user's own would be.
        X.XkbLockModifiers(self.display, 0x100, 2, 2 if caps else 0)
        X.XkbLockGroup(self.display, 0x100, group)
        X.XSync(self.display, 0)

    def remap(self, code, *symbols):
        row = (c.c_ulong * len(symbols))(*symbols)
        X.XChangeKeyboardMapping(self.display, code, len(symbols), row, 1)
        X.XSync(self.display, 0)


def start(text):
    deadline = time.clock_gettime_ns(time.CLOCK_MONOTONIC) + 8_000_000_000
    child = subprocess.Popen(
        [HELPER, "type-text", "--expected-pid", str(os.getpid()),
         "--deadline-monotonic-ns", str(deadline)],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        start_new_session=True)
    child.stdin.write(text.encode())
    child.stdin.close()
    return child


def typed(window, text):
    child, received = start(text), ""
    while child.poll() is None:
        received += window.read(0.001)
    received += window.read(0.1)
    return child.returncode, received, child.stdout.read().decode() + child.stderr.read().decode()


def main():
    # The window comes first: Xvfb forgets the layout once its last client leaves.
    window, failures = Window(), []
    subprocess.run(["setxkbmap", "-layout", "us,de,ru"], check=True)
    window.read(0.2)

    def check(name, ok, detail):
        print(("ok   " if ok else "FAIL ") + name + ("" if ok else f": {detail}"))
        if not ok:
            failures.append(name)

    before = window.keymap()
    assert before[29][:4:2] == (0x79, 0x7A), f"no second layout: {before[29]}"
    for caps in (False, True):
        for group, layout in enumerate(("us", "de", "ru")):
            window.lock(caps, group)
            for text in ("AaBbYyZz123!", "yz AZ 09", "éÉ€ñÑ", "a\nb"):
                code, received, output = typed(window, text)
                name = f"{layout}{' caps' if caps else ''} {text!r}"
                check(name, code == 0 and received == text, (code, received, output[-200:]))
    check("lent keys are returned", window.keymap() == before, "map differs")

    # Another client changing the layout mid-way must stop the typing.
    window.lock(False, 0)
    child, received = start("a" * 400), ""
    while len(received) < 20 and child.poll() is None:
        received += window.read(0.005)
    window.lock(True, 0)
    while child.poll() is None:
        received += window.read(0.01)
    received += window.read(0.1)
    output = child.stdout.read().decode() + child.stderr.read().decode()
    check("a lock change stops the typing", child.returncode != 0 and set(received) == {"a"}
          and "keyboard_state_changed" in output, (child.returncode, received, output[-200:]))

    # A second client may keep the base letter and change just its Shift level.
    # Both the helper and its guard must leave that edit intact and return the
    # other key. Wait for that return before checking the edited key.
    window.lock(False, 0)
    for stop, edit in ((signal.SIGKILL, False), (signal.SIGTERM, True), (signal.SIGKILL, True)):
        child, received = start("é中" * 200), ""
        while len(received) < 5 and child.poll() is None:
            received += window.read(0.005)
        lent = {k: v for k, v in window.keymap().items() if k not in before}
        assert received.startswith("é中") and len(lent) == 2, (received, lent)
        code = next(k for k, row in lent.items() if row[0] == ord("é"))
        expected = before.copy()
        if edit:
            window.remap(code, ord("é"), ord("X"))
            expected[code] = window.keymap()[code]
            assert expected[code][:2] == (ord("é"), ord("X")), expected[code]
        os.killpg(child.pid, stop)
        child.wait(timeout=3)
        if stop == signal.SIGKILL:
            assert child.returncode == -stop, child.returncode
        until = time.monotonic() + 3
        while (lent.keys() - {code}) & window.keymap().keys() and time.monotonic() < until:
            window.read(0.05)
        actual = window.keymap()
        check(f"{stop.name} returns only unmodified keys (edit={edit})", actual == expected,
              {k: (expected.get(k), actual.get(k)) for k in lent})
        if edit:
            window.remap(code, 0)
        window.read(0.05)
    code, received, output = typed(window, "é中")
    check("fresh typing after cleanup", code == 0 and received == "é中" and window.keymap() == before,
          (code, received, output[-200:]))
    print(f"{len(failures)} failed")
    return 1 if failures else 0


if __name__ == "__main__":
    if os.environ.get("AAD_LAYOUT_TEST_DISPLAY") != "1":
        env = {**os.environ, "AAD_LAYOUT_TEST_DISPLAY": "1", "XDG_SESSION_TYPE": "x11"}
        env.pop("WAYLAND_DISPLAY", None)
        sys.exit(subprocess.run(
            ["xvfb-run", "-a", "--server-args=-screen 0 640x480x24 -nolisten tcp",
             sys.executable, *sys.argv], env=env).returncode)
    sys.exit(main())
