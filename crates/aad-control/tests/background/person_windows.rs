//! The person at a Windows desktop: a window of their own and SendInput keys.
use super::Seen;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::DataExchange::GetClipboardSequenceNumber;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_KEYUP, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEINPUT, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::*;

static RECEIVED: Mutex<Vec<u8>> = Mutex::new(Vec::new());

/// Someone typing steadily into a window of their own.
pub struct Person {
    window: isize,
    centre: (i32, i32),
    /// Nobody sits at a desktop that is not shown: only effects are checked.
    absent: bool,
}

unsafe extern "system" fn procedure(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if message == WM_KEYDOWN {
        RECEIVED.lock().unwrap().push(w.0 as u8);
        return LRESULT(0);
    }
    DefWindowProcW(window, message, w, l)
}

fn send(input: INPUT) {
    unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
}

fn key(code: u8, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(code.into()),
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

impl Person {
    pub fn sit_down((x, y, width, height): (i16, i16, u16, u16)) -> Self {
        let (ready, window) = mpsc::channel();
        std::thread::spawn(move || unsafe {
            let class = WNDCLASSW {
                lpfnWndProc: Some(procedure),
                hInstance: GetModuleHandleW(None).unwrap().into(),
                lpszClassName: w!("aad person"),
                ..Default::default()
            };
            RegisterClassW(&class);
            let (x, y, width, height) = (x.into(), y.into(), width.into(), height.into());
            let window = CreateWindowExW(
                WS_EX_TOPMOST,
                class.lpszClassName,
                w!("person"),
                WS_POPUP | WS_VISIBLE,
                x,
                y,
                width,
                height,
                None,
                None,
                class.hInstance,
                None,
            )
            .unwrap();
            ready.send(window.0 as isize).unwrap();
            let mut message = MSG::default();
            while GetMessageW(&mut message, None, 0, 0).as_bool() {
                DispatchMessageW(&message);
            }
        });
        let person = Self {
            window: window.recv().unwrap(),
            centre: (
                i32::from(x) + i32::from(width) / 2,
                i32::from(y) + i32::from(height) / 2,
            ),
            absent: std::env::var_os("AAD_TEST_HIDDEN_DESKTOP").is_some(),
        };
        person.come_back();
        person
    }
    /// Click the person's own window, as they would to go on typing.
    fn come_back(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.absent && unsafe { GetForegroundWindow() }.0 as isize != self.window {
            assert!(
                Instant::now() < deadline,
                "the person's window never came to the front"
            );
            let _ = unsafe { SetCursorPos(self.centre.0, self.centre.1) };
            for flags in [MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP] {
                send(INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dwFlags: flags,
                            ..Default::default()
                        },
                    },
                });
            }
            std::thread::sleep(Duration::from_millis(120));
        }
    }
    fn state(&self) -> ((i32, i32), isize, u32) {
        let mut at = POINT::default();
        let _ = unsafe { GetCursorPos(&mut at) };
        let front = unsafe { GetForegroundWindow() }.0 as isize;
        ((at.x, at.y), front, unsafe { GetClipboardSequenceNumber() })
    }
    /// Type from before `work` until well after it, and say what of it arrived.
    pub fn while_typing<T>(&self, work: impl FnOnce() -> T) -> (T, Seen) {
        self.come_back();
        RECEIVED.lock().unwrap().clear();
        let before = self.state();
        let stop = Arc::new(AtomicBool::new(self.absent));
        let typing = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut typed = Vec::new();
                while !stop.load(Ordering::SeqCst) {
                    let code = b'A' + (typed.len() % 26) as u8;
                    send(key(code, KEYBD_EVENT_FLAGS(0)));
                    send(key(code, KEYEVENTF_KEYUP));
                    typed.push(code);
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
        std::thread::sleep(Duration::from_millis(100));
        let after = self.state();
        let received = RECEIVED.lock().unwrap().clone();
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
impl Drop for Person {
    fn drop(&mut self) {
        let window = HWND(self.window as *mut _);
        let _ = unsafe { PostMessageW(window, WM_CLOSE, WPARAM(0), LPARAM(0)) };
    }
}
