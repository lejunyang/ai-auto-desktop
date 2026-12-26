//! The Windows reading of [`aad_platform::interference`].
use aad_platform::interference::Sample;
use windows::Win32::Foundation::POINT;
use windows::Win32::System::DataExchange::GetClipboardSequenceNumber;
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId, GUITHREADINFO,
};

/// Where the person's pointer, focus and clipboard are now.
pub fn sample() -> Sample {
    let mut at = POINT::default();
    let mut threads = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // Thread 0 is the one in front.
    let focus = unsafe { GetGUIThreadInfo(0, &mut threads) }.is_ok();
    let front = unsafe { GetForegroundWindow() };
    let mut process = 0;
    unsafe { GetWindowThreadProcessId(front, Some(&mut process)) };
    Sample {
        pointer: unsafe { GetCursorPos(&mut at) }.ok().map(|()| (at.x, at.y)),
        keyboard_focus: focus.then_some(threads.hwndFocus.0 as u64),
        active_window: (!front.is_invalid()).then_some(front.0 as u64),
        active_process: (process != 0).then_some(process),
        workspace: None,
        clipboard: Some(u64::from(unsafe { GetClipboardSequenceNumber() })).filter(|n| *n != 0),
    }
}
