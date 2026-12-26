//! Input for one control behind whatever the person is doing.
//!
//! Nothing here raises a window, moves the focus or uses SendInput. Characters
//! and keys are messages to the control itself; scrolling goes through its
//! accessibility interface. Each is read back, because a control that ignores
//! such a request answers it all the same.
use super::windows::WindowsUiaBackend;
use aad_desktop::backend::{DriverError, InputControl, Result};
use aad_desktop::background::{takes_keys, takes_text, BackgroundInput};
use aad_desktop::Node;
use aad_platform::{ScrollDirection, ScrollSpec};
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Accessibility::{
    IUIAutomation, IUIAutomationElement, IUIAutomationScrollPattern, ScrollAmount,
    ScrollAmount_NoAmount, ScrollAmount_SmallDecrement, ScrollAmount_SmallIncrement,
    UIA_ScrollPatternId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    IsWindowEnabled, MapVirtualKeyW, MAPVK_VK_TO_VSC, VIRTUAL_KEY, VK_BACK, VK_DELETE, VK_DOWN,
    VK_END, VK_ESCAPE, VK_HOME, VK_LEFT, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SPACE, VK_TAB,
    VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetWindowLongW, PostMessageW, SendMessageTimeoutW, ES_PASSWORD, ES_READONLY,
    GWL_STYLE, SMTO_ABORTIFHUNG, WM_CHAR, WM_GETTEXT, WM_GETTEXTLENGTH, WM_KEYDOWN, WM_KEYUP,
};

/// The most text read back to see whether it changed.
const MAX_READ_BACK: usize = 1 << 20;
/// How long a control may take to show what it was sent.
const SHOWN_WITHIN: Duration = Duration::from_millis(600);
/// One wheel notch is three lines by default, and one small step is a line.
const STEPS_PER_NOTCH: u32 = 3;

pub(super) fn send(
    backend: &WindowsUiaBackend,
    window_id: &str,
    node: &Node,
    input: BackgroundInput<'_>,
    control: &InputControl,
) -> Result<Value> {
    control.check()?;
    let element = backend.require(window_id, node)?;
    if unsafe { element.CurrentIsEnabled() }.is_ok_and(|enabled| !enabled.as_bool()) {
        return Err(DriverError::new(
            "DRIVER.TARGET_DISABLED",
            "the element is disabled; nothing was sent",
        )
        .with_detail("reason", json!("element_disabled")));
    }
    match input {
        BackgroundInput::Text(text) => write(&own_window(&element, takes_text)?, text, control),
        BackgroundInput::Key(key) => press(&own_window(&element, takes_keys)?, key, control),
        BackgroundInput::Scroll(scroll) => {
            let window = super::windows::parse_window_id(window_id)?;
            scroll_by(backend.automation(), window, &element, scroll, control)
        }
    }
}

/// The element's own window, when its class is one that takes the messages.
fn own_window(element: &IUIAutomationElement, takes: fn(&str) -> bool) -> Result<HWND> {
    let refuse = |why: &str| Err(DriverError::new("DRIVER.ACTION_UNSUPPORTED", why));
    let Ok(window) = (unsafe { element.CurrentNativeWindowHandle() }) else {
        return refuse("the element has no window of its own to send this to");
    };
    let mut class = [0u16; 256];
    let length = unsafe { GetClassNameW(window, &mut class) } as usize;
    if !takes(&String::from_utf16_lossy(&class[..length])) {
        return refuse("this kind of control ignores input sent to it alone");
    }
    if !unsafe { IsWindowEnabled(window) }.as_bool() {
        return refuse("the control takes no input right now");
    }
    Ok(window)
}

/// Send a message and wait for its answer, for as long as the action may take.
fn ask(
    window: HWND,
    message: u32,
    wparam: usize,
    lparam: isize,
    control: &InputControl,
) -> Result<usize> {
    let patience = control
        .deadline
        .saturating_duration_since(Instant::now())
        .min(Duration::from_secs(2))
        .as_millis()
        .max(1) as u32;
    let mut answer = 0;
    let sent = unsafe {
        SendMessageTimeoutW(
            window,
            message,
            WPARAM(wparam),
            LPARAM(lparam),
            SMTO_ABORTIFHUNG,
            patience,
            Some(&mut answer),
        )
    };
    match sent.0 {
        0 => Err(DriverError::new(
            "DRIVER.ACTION_FAILED",
            format!(
                "the control did not answer: {}",
                windows::core::Error::from_win32()
            ),
        )),
        _ => Ok(answer),
    }
}

fn contents(window: HWND, control: &InputControl) -> Option<String> {
    let length = ask(window, WM_GETTEXTLENGTH, 0, 0, control).ok()?;
    if length > MAX_READ_BACK {
        return None;
    }
    let mut text = vec![0u16; length + 1];
    let read = ask(
        window,
        WM_GETTEXT,
        text.len(),
        text.as_mut_ptr() as isize,
        control,
    )
    .ok()?;
    Some(String::from_utf16_lossy(&text[..read.min(length)]))
}

/// Wait for the control to hold something else than `before`.
fn changed(window: HWND, before: &Option<String>, control: &InputControl) -> Result<Option<bool>> {
    if before.is_none() {
        return Ok(None);
    }
    let until = Instant::now() + SHOWN_WITHIN;
    loop {
        let now = contents(window, control);
        if now.is_some() && now != *before {
            return Ok(Some(true));
        }
        if Instant::now() >= until {
            return Ok(Some(false));
        }
        control
            .check()
            .map_err(|error| error.with_effect("unknown"))?;
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn write(window: &HWND, text: &str, control: &InputControl) -> Result<Value> {
    let window = *window;
    let style = unsafe { GetWindowLongW(window, GWL_STYLE) };
    if style & (ES_PASSWORD | ES_READONLY) != 0 {
        return Err(DriverError::new(
            "DRIVER.ACTION_UNSUPPORTED",
            "a protected or read-only field takes no text this way",
        ));
    }
    let before = contents(window, control);
    // A line break is the Enter key's character.
    let text = text.replace("\r\n", "\r").replace('\n', "\r");
    let units: Vec<u16> = text.encode_utf16().collect();
    for (sent, unit) in units.iter().enumerate() {
        let progress = |error: DriverError| {
            let effect = if sent == 0 { "not_applied" } else { "unknown" };
            error
                .with_effect(effect)
                .with_detail("characters_sent", json!(sent))
        };
        control.check().map_err(progress)?;
        ask(window, WM_CHAR, usize::from(*unit), 1, control)
            .map_err(|error| progress(error).with_effect("unknown"))?;
    }
    if units.is_empty() {
        return Ok(json!({"method": "control_messages", "characters_sent": 0}));
    }
    let shown = changed(window, &before, control)?;
    // Typing the same over a selection leaves the text as it was.
    if shown == Some(false) && !before.unwrap_or_default().contains(&text) {
        return Err(DriverError::new(
            "DRIVER.ACTION_FAILED",
            "the control answered every character and wrote none of them",
        )
        .with_effect("unknown"));
    }
    Ok(json!({"method": "control_messages", "characters_sent": units.len(), "text_changed": shown}))
}

fn virtual_key(name: &str) -> VIRTUAL_KEY {
    match name {
        "enter" => VK_RETURN,
        "escape" => VK_ESCAPE,
        "tab" => VK_TAB,
        "space" => VK_SPACE,
        "backspace" => VK_BACK,
        "delete" => VK_DELETE,
        "home" => VK_HOME,
        "end" => VK_END,
        "pageup" => VK_PRIOR,
        "pagedown" => VK_NEXT,
        "left" => VK_LEFT,
        "right" => VK_RIGHT,
        "up" => VK_UP,
        _ => VK_DOWN,
    }
}

fn press(window: &HWND, name: &str, control: &InputControl) -> Result<Value> {
    let window = *window;
    let key = virtual_key(name);
    let scan = unsafe { MapVirtualKeyW(u32::from(key.0), MAPVK_VK_TO_VSC) } as isize;
    let extended = matches!(
        key,
        VK_DELETE | VK_HOME | VK_END | VK_PRIOR | VK_NEXT | VK_LEFT | VK_RIGHT | VK_UP | VK_DOWN
    );
    let down = 1 | scan << 16 | isize::from(extended) << 24;
    let up = down | 1 << 30 | 1 << 31;
    control.check()?;
    // Posted, not sent: the application's own message loop turns a key into a
    // character, or into a dialog's default button.
    for (message, state) in [(WM_KEYDOWN, down), (WM_KEYUP, up)] {
        unsafe { PostMessageW(window, message, WPARAM(key.0.into()), LPARAM(state)) }.map_err(
            |error| {
                DriverError::new("DRIVER.ACTION_FAILED", format!("key not taken: {error}"))
                    .with_effect(if message == WM_KEYDOWN {
                        "not_applied"
                    } else {
                        "unknown"
                    })
            },
        )?;
    }
    Ok(json!({"method": "control_messages", "key": name}))
}

/// The element, or the nearest thing around it, that scrolls this way.
fn scroller(
    automation: &IUIAutomation,
    window: HWND,
    element: &IUIAutomationElement,
    vertical: bool,
) -> Option<IUIAutomationScrollPattern> {
    let walker = unsafe { automation.ControlViewWalker() }.ok()?;
    let mut at = element.clone();
    for _ in 0..32 {
        let pattern =
            unsafe { at.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId) };
        if let Ok(pattern) = pattern {
            let scrolls = match vertical {
                true => unsafe { pattern.CurrentVerticallyScrollable() },
                false => unsafe { pattern.CurrentHorizontallyScrollable() },
            };
            if scrolls.is_ok_and(|scrolls| scrolls.as_bool()) {
                return Some(pattern);
            }
        }
        if unsafe { at.CurrentNativeWindowHandle() }.is_ok_and(|own| own == window) {
            return None;
        }
        at = unsafe { walker.GetParentElement(&at) }.ok()?;
    }
    None
}

fn scroll_by(
    automation: &IUIAutomation,
    window: HWND,
    element: &IUIAutomationElement,
    scroll: ScrollSpec,
    control: &InputControl,
) -> Result<Value> {
    let vertical = matches!(
        scroll.direction,
        ScrollDirection::Up | ScrollDirection::Down
    );
    let pattern = scroller(automation, window, element, vertical).ok_or_else(|| {
        DriverError::new(
            "DRIVER.ACTION_UNSUPPORTED",
            "neither the element nor anything around it says it scrolls this way",
        )
    })?;
    let position = || match vertical {
        true => unsafe { pattern.CurrentVerticalScrollPercent() }.ok(),
        false => unsafe { pattern.CurrentHorizontalScrollPercent() }.ok(),
    };
    let step = match scroll.direction {
        ScrollDirection::Up | ScrollDirection::Left => ScrollAmount_SmallDecrement,
        ScrollDirection::Down | ScrollDirection::Right => ScrollAmount_SmallIncrement,
    };
    let (across, along): (ScrollAmount, ScrollAmount) = match vertical {
        true => (ScrollAmount_NoAmount, step),
        false => (step, ScrollAmount_NoAmount),
    };
    let before = position();
    for sent in 0..scroll.notches * STEPS_PER_NOTCH {
        let effect = if sent == 0 { "not_applied" } else { "unknown" };
        control.check().map_err(|error| error.with_effect(effect))?;
        unsafe { pattern.Scroll(across, along) }.map_err(|error| {
            DriverError::new("DRIVER.ACTION_FAILED", format!("scroll failed: {error}"))
                .with_effect("unknown")
        })?;
    }
    let until = Instant::now() + SHOWN_WITHIN;
    let mut now = position();
    // Unchanged at the end it is already scrolled to, which is no failure.
    while now == before && Instant::now() < until {
        control
            .check()
            .map_err(|error| error.with_effect("unknown"))?;
        std::thread::sleep(Duration::from_millis(20));
        now = position();
    }
    Ok(json!({"method": "scroll_pattern", "moved": now != before,
        "percent_before": before, "percent": now}))
}
