//! Acting beside the person at the computer instead of in front of them.
//!
//! A request in the background is refused before anything is sent unless its
//! backend knows a way to carry it out that leaves the pointer, the keyboard
//! focus, the window in front and the clipboard alone. What is known to work
//! is each backend's own list, next to the code that acts. Readings before and
//! after the action are reported with the answer; they back the list up and
//! cannot replace it, because a short disturbance falls between them.
use crate::{error, Action, Result};
use aad_core::AutomationError;
use aad_platform::interference::Sample;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::time::{Duration, Instant};

pub const UNAVAILABLE: &str = "CONTROL.BACKGROUND_UNAVAILABLE";
pub const INTERRUPTED: &str = "CONTROL.BACKGROUND_INTERRUPTED";

/// How long after an action a window it raised is still held against it. One
/// that comes later, such as a dialog the page opens in its own time, is not
/// seen.
const SETTLE: Duration = Duration::from_millis(200);

/// Whether an action may use the person's own screen, pointer and keyboard.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Execution {
    /// It may, as when nothing is said; the answer also reports what it moved.
    Foreground,
    /// It must not: what has no known way around them is refused.
    Background,
}

impl std::str::FromStr for Execution {
    type Err = String;
    fn from_str(name: &str) -> std::result::Result<Self, String> {
        match name {
            "foreground" => Ok(Self::Foreground),
            "background" => Ok(Self::Background),
            other => Err(format!("{other:?} is neither foreground nor background")),
        }
    }
}

impl Execution {
    /// The stricter of what two callers ask for.
    pub fn stricter(one: Option<Self>, other: Option<Self>) -> Option<Self> {
        match (one, other) {
            (Some(Self::Background), _) | (_, Some(Self::Background)) => Some(Self::Background),
            (one, other) => one.or(other),
        }
    }
}

/// How an action reaches its target without the person's input devices.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Channel {
    /// The accessibility interface of the application.
    Accessibility,
    /// The page itself: a DOM event or a browser command.
    Page,
    /// Input events the browser sends to that page only.
    PageInput,
    /// Window messages to that one control.
    ControlMessages,
}

/// Why nothing in the background carries out an action.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// It works by bringing its window to the front.
    RequiresForeground,
    /// It works through the one pointer or keyboard the person uses too.
    SharedInput,
    /// It works through the person's clipboard.
    SharedClipboard,
    /// This action is not known to leave the person alone.
    UnverifiedAction,
    /// This application, toolkit or desktop is not.
    UnverifiedApplication,
    /// The session works in the background only.
    SessionIsBackground,
}

impl Reason {
    fn message(self) -> &'static str {
        match self {
            Self::RequiresForeground => {
                "this action brings its window to the front, which background execution rules out"
            }
            Self::SharedInput => {
                "this action uses the pointer or keyboard the person is using too, which \
background execution rules out"
            }
            Self::SharedClipboard => {
                "this action borrows the person's clipboard, which background execution rules out"
            }
            Self::UnverifiedAction => {
                "this action on this element is not known to leave the person undisturbed"
            }
            Self::UnverifiedApplication => {
                "background actions are not known to leave the person undisturbed with this \
application here"
            }
            Self::SessionIsBackground => {
                "this session works in the background only; a request cannot ask for the foreground"
            }
        }
    }
}

/// A refusal before anything was sent.
pub fn unavailable(reason: Reason) -> AutomationError {
    error(UNAVAILABLE, reason.message())
        .with_effect("not_applied")
        .with_retryable(false)
        .with_detail("reason", json!(reason))
        .with_detail("dispatched", json!(false))
}

/// Check before profile selection, copying or shutdown. A headless replacement
/// can still close visible windows, including ones on a different desktop.
pub fn browser_launch(
    execution: Option<Execution>,
    headless: bool,
    close_running: bool,
) -> Result<()> {
    if execution == Some(Execution::Background) {
        if close_running {
            return Err(unavailable(Reason::SessionIsBackground));
        }
        if !headless && !on_own_desktop() {
            return Err(unavailable(Reason::RequiresForeground));
        }
    }
    Ok(())
}

/// What a request runs as, under what its session allows at most.
pub fn resolve(
    request: Option<Execution>,
    session: Option<Execution>,
) -> Result<Option<Execution>> {
    if request == Some(Execution::Foreground) && session == Some(Execution::Background) {
        return Err(unavailable(Reason::SessionIsBackground));
    }
    Ok(request.or(session))
}

/// Actions worth naming to someone whose own was refused.
pub fn alternatives(offered: impl Fn(&Action) -> bool) -> Vec<&'static str> {
    [
        Action::Invoke {},
        Action::Check { checked: true },
        Action::Select {
            option: String::new(),
        },
        Action::Click {
            button: None,
            count: None,
            fraction: None,
            modifiers: Vec::new(),
            hold_ms: None,
            input_timing: None,
        },
        Action::Fill {
            value: String::new(),
        },
        Action::TypeText {
            text: String::new(),
            mode: None,
            input_timing: None,
        },
    ]
    .iter()
    .filter(|action| offered(action))
    .map(Action::name)
    .collect()
}

/// Whether this program has a desktop to itself, which nobody looks at. Only
/// Windows gives it one, see `aad_windows::own_desktop`.
pub fn on_own_desktop() -> bool {
    #[cfg(windows)]
    return aad_windows::own_desktop::here();
    #[cfg(not(windows))]
    false
}

/// Where the person's pointer, focus and clipboard are, as this system tells.
pub fn sample() -> Sample {
    #[cfg(windows)]
    return aad_windows::interference::sample();
    #[cfg(target_os = "linux")]
    return aad_linux::interference::sample();
    #[cfg(not(any(windows, target_os = "linux")))]
    Sample::default()
}

/// What changed for the person while an action ran.
pub struct Interference {
    fields: Map<String, Value>,
    /// The window in front, or the keyboard focus, went to the target.
    pub target_took_over: bool,
}

impl Interference {
    /// `target` is the process acted on, which a window in front afterwards is
    /// held against. A person moves too, so other changes blame nobody.
    pub fn between(before: &Sample, after: &Sample, started: Instant, target: Option<u32>) -> Self {
        fn changed<T: PartialEq>(before: Option<T>, after: Option<T>) -> &'static str {
            match (before, after) {
                (Some(before), Some(after)) if before == after => "unchanged",
                (Some(_), Some(_)) => "changed",
                _ => "unknown",
            }
        }
        let active = changed(before.active_window, after.active_window);
        let target_took_over = active == "changed"
            && target.is_some()
            && after.active_process == target
            && before.active_process != target;
        let mut fields = Map::new();
        for (name, state) in [
            ("pointer", changed(before.pointer, after.pointer)),
            (
                "keyboard_focus",
                changed(before.keyboard_focus, after.keyboard_focus),
            ),
            ("active_window", active),
            ("workspace", changed(before.workspace, after.workspace)),
            ("clipboard", changed(before.clipboard, after.clipboard)),
        ] {
            fields.insert(name.into(), json!(state));
        }
        fields.insert("target_took_over".into(), json!(target_took_over));
        fields.insert(
            "compared_over_ms".into(),
            json!(started.elapsed().as_millis() as u64),
        );
        Self {
            fields,
            target_took_over,
        }
    }
    /// The same, looking on for a moment after the action was answered.
    pub fn after(
        read: &dyn Fn() -> Sample,
        before: &Sample,
        started: Instant,
        target: Option<u32>,
    ) -> Self {
        let until = Instant::now() + SETTLE;
        loop {
            let seen = Self::between(before, &read(), started, target);
            if seen.target_took_over || Instant::now() >= until {
                return seen;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    pub fn to_json(&self) -> Value {
        Value::Object(self.fields.clone())
    }
}

/// The receipt of an action that was sent.
pub fn receipt(execution: Execution, channel: Option<Channel>) -> Value {
    let mut receipt = json!({"mode": execution});
    if let Some(channel) = channel {
        receipt["channel"] = json!(channel);
    }
    receipt
}

#[cfg(test)]
mod tests {
    use super::*;

    fn front(window: u64, process: u32) -> Sample {
        Sample {
            pointer: Some((3, 4)),
            keyboard_focus: Some(window),
            active_window: Some(window),
            active_process: Some(process),
            workspace: None,
            clipboard: Some(9),
        }
    }

    #[test]
    fn a_request_may_tighten_its_session_and_never_loosen_it() {
        use Execution::{Background, Foreground};
        assert_eq!(resolve(None, None).unwrap(), None);
        assert_eq!(resolve(Some(Background), None).unwrap(), Some(Background));
        assert_eq!(
            resolve(Some(Background), Some(Foreground)).unwrap(),
            Some(Background)
        );
        assert_eq!(resolve(None, Some(Background)).unwrap(), Some(Background));
        let refused = resolve(Some(Foreground), Some(Background)).unwrap_err();
        assert_eq!(refused.code, UNAVAILABLE);
        assert_eq!(refused.details["reason"], "session_is_background");
        assert_eq!(refused.effect, "not_applied");
        assert_eq!(
            Execution::stricter(Some(Foreground), Some(Background)),
            Some(Background)
        );
        assert_eq!(
            Execution::stricter(None, Some(Foreground)),
            Some(Foreground)
        );
    }

    #[test]
    fn only_the_target_coming_to_the_front_is_held_against_the_action() {
        let start = Instant::now();
        let still = Interference::between(&front(1, 10), &front(1, 10), start, Some(20));
        assert!(!still.target_took_over);
        assert_eq!(still.fields["active_window"], "unchanged");
        assert_eq!(still.fields["workspace"], "unknown");

        let taken = Interference::between(&front(1, 10), &front(2, 20), start, Some(20));
        assert!(taken.target_took_over);
        assert_eq!(taken.fields["keyboard_focus"], "changed");

        // The person went somewhere else meanwhile, or was in the target
        // application all along.
        let elsewhere = Interference::between(&front(1, 10), &front(3, 30), start, Some(20));
        assert!(!elsewhere.target_took_over);
        let own = Interference::between(&front(1, 20), &front(2, 20), start, Some(20));
        assert!(!own.target_took_over);
    }

    #[test]
    fn what_was_not_read_stays_unknown() {
        let nothing =
            Interference::between(&Sample::default(), &front(2, 20), Instant::now(), Some(20));
        assert!(!nothing.target_took_over);
        assert_eq!(nothing.fields["pointer"], "unknown");
        assert_eq!(nothing.fields["active_window"], "unknown");
    }
}
