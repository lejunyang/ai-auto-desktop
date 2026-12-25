//! The person at an X11 desktop: a window of their own and XTEST keys.
use super::Seen;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

/// Someone typing steadily into a window of their own.
pub struct Person {
    connection: RustConnection,
    root: Window,
    window: Window,
    keys: Vec<u8>,
}

impl Person {
    pub fn sit_down((x, y, width, height): (i16, i16, u16, u16)) -> Self {
        let (connection, screen) = x11rb::connect(None).expect("needs an X11 display");
        let screen = &connection.setup().roots[screen];
        let (root, visual) = (screen.root, screen.root_visual);
        let window = connection.generate_id().unwrap();
        let look = CreateWindowAux::new()
            .background_pixel(screen.white_pixel)
            .event_mask(EventMask::KEY_PRESS | EventMask::FOCUS_CHANGE);
        connection
            .create_window(
                0,
                window,
                root,
                x,
                y,
                width,
                height,
                0,
                WindowClass::INPUT_OUTPUT,
                visual,
                &look,
            )
            .unwrap();
        connection
            .change_property8(
                PropMode::REPLACE,
                window,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                b"person",
            )
            .unwrap();
        connection.map_window(window).unwrap();
        connection.flush().unwrap();
        let first = connection.setup().min_keycode;
        let count = connection.setup().max_keycode - first + 1;
        let map = connection
            .get_keyboard_mapping(first, count)
            .unwrap()
            .reply()
            .unwrap();
        let keys = (b'a'..=b'z')
            .map(|letter| {
                let at = map
                    .keysyms
                    .chunks(map.keysyms_per_keycode as usize)
                    .position(|symbols| symbols[0] == u32::from(letter))
                    .expect("a Latin layout");
                first + at as u8
            })
            .collect();
        let person = Self {
            connection,
            root,
            window,
            keys,
        };
        person.come_back();
        person
    }
    fn atom(&self, name: &str) -> Atom {
        self.connection
            .intern_atom(false, name.as_bytes())
            .unwrap()
            .reply()
            .unwrap()
            .atom
    }
    fn active(&self) -> u32 {
        self.connection
            .get_property(
                false,
                self.root,
                self.atom("_NET_ACTIVE_WINDOW"),
                AtomEnum::WINDOW,
                0,
                1,
            )
            .unwrap()
            .reply()
            .unwrap()
            .value32()
            .and_then(|mut words| words.next())
            .unwrap_or(0)
    }
    fn focused(&self) -> bool {
        self.connection
            .get_input_focus()
            .unwrap()
            .reply()
            .unwrap()
            .focus
            == self.window
            && self.active() == self.window
    }
    /// Bring the person's own window back in front, as a click on it would.
    fn come_back(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let event = ClientMessageEvent::new(
                32,
                self.window,
                self.atom("_NET_ACTIVE_WINDOW"),
                [2, 0, 0, 0, 0],
            );
            let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
            self.connection
                .send_event(false, self.root, mask, event)
                .unwrap();
            self.connection.sync().unwrap();
            std::thread::sleep(Duration::from_millis(80));
            if self.focused() {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "needs a window manager that activates windows"
            );
        }
    }
    fn state(&self) -> ((i16, i16), u32, (u32, u32)) {
        let pointer = self
            .connection
            .query_pointer(self.root)
            .unwrap()
            .reply()
            .unwrap();
        let owner = |name| {
            self.connection
                .get_selection_owner(self.atom(name))
                .unwrap()
                .reply()
                .unwrap()
                .owner
        };
        (
            (pointer.root_x, pointer.root_y),
            self.active(),
            (owner("CLIPBOARD"), owner("PRIMARY")),
        )
    }
    /// Type from before `work` until well after it, and say what of it arrived.
    pub fn while_typing<T>(&self, work: impl FnOnce() -> T) -> (T, Seen) {
        self.come_back();
        while self.connection.poll_for_event().unwrap().is_some() {}
        let before = self.state();
        let stop = Arc::new(AtomicBool::new(false));
        let typing = {
            let (stop, keys) = (stop.clone(), self.keys.clone());
            std::thread::spawn(move || {
                let (connection, _) = x11rb::connect(None).unwrap();
                let mut typed = Vec::new();
                while !stop.load(Ordering::SeqCst) {
                    let key = keys[typed.len() % keys.len()];
                    for kind in [KEY_PRESS_EVENT, KEY_RELEASE_EVENT] {
                        connection
                            .xtest_fake_input(kind, key, 0, x11rb::NONE, 0, 0, 0)
                            .unwrap();
                    }
                    connection.sync().unwrap();
                    typed.push(key);
                    std::thread::sleep(Duration::from_millis(12));
                }
                typed
            })
        };
        std::thread::sleep(Duration::from_millis(120));
        let done = work();
        std::thread::sleep(Duration::from_millis(350));
        stop.store(true, Ordering::SeqCst);
        let typed = typing.join().unwrap();
        self.connection.sync().unwrap();
        let after = self.state();
        let mut received = Vec::new();
        while let Some(event) = self.connection.poll_for_event().unwrap() {
            if let Event::KeyPress(key) = event {
                received.push(key.detail);
            }
        }
        let seen = Seen {
            typed: typed.len(),
            received: received.len(),
            exact: typed == received,
            pointer: before.0 != after.0,
            active: before.1 != after.1,
            clipboard: before.2 != after.2,
        };
        (done, seen)
    }
}
