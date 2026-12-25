//! Input for one control only, beside the person's own pointer and keyboard.
//!
//! Windows' classic controls take characters and single keys as messages of
//! their own, whether or not they have the keyboard. Which controls do is
//! decided by their window class: anything else would drop such a message
//! without a word.
use crate::backend::{DriverError, Result};
use aad_platform::{ScrollDirection, ScrollSpec};
use serde_json::Value;

/// One request, already checked.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BackgroundInput<'a> {
    Text(&'a str),
    Key(&'static str),
    Scroll(ScrollSpec),
}

/// Keys that mean the same without a modifier held down.
const KEYS: [&str; 14] = [
    "enter",
    "escape",
    "tab",
    "space",
    "backspace",
    "delete",
    "home",
    "end",
    "pageup",
    "pagedown",
    "left",
    "right",
    "up",
    "down",
];

/// The key a chord amounts to when it can be sent this way.
pub fn single_key(keys: &[String]) -> Option<&'static str> {
    let [key] = keys else { return None };
    let key = key.to_ascii_lowercase().replace('_', "");
    let key = match key.as_str() {
        "return" => "enter",
        "esc" => "escape",
        "arrowleft" => "left",
        "arrowright" => "right",
        "arrowup" => "up",
        "arrowdown" => "down",
        other => other,
    };
    KEYS.into_iter().find(|known| *known == key)
}

/// The control behind a window class, without what a toolkit wraps around it:
/// `WindowsForms10.EDIT.app.0.141b42a_r6_ad1` is an `EDIT`.
fn control(class: &str) -> String {
    let class = class.to_ascii_uppercase();
    match class.strip_prefix("WINDOWSFORMS10.") {
        Some(wrapped) => wrapped.split('.').next().unwrap_or_default().to_string(),
        None => class,
    }
}

/// Whether a control of this class writes the characters it is sent.
pub fn takes_text(class: &str) -> bool {
    matches!(
        control(class).as_str(),
        "EDIT" | "RICHEDIT" | "RICHEDIT20A" | "RICHEDIT20W" | "RICHEDIT50W" | "RICHEDITD2DPT"
    )
}

/// Whether a control of this class acts on the keys it is sent.
pub fn takes_keys(class: &str) -> bool {
    takes_text(class)
        || matches!(
            control(class).as_str(),
            "LISTBOX" | "SYSLISTVIEW32" | "SYSTREEVIEW32"
        )
}

pub(crate) fn parse(args: &Value) -> Result<BackgroundInput<'_>> {
    let one = [&args["text"], &args["keys"], &args["scroll"]];
    if one.iter().filter(|given| !given.is_null()).count() != 1 {
        return Err(DriverError::invalid("give one of text, keys or scroll"));
    }
    if let Some(text) = args["text"].as_str() {
        return Ok(BackgroundInput::Text(text));
    }
    if let Some(keys) = args["keys"].as_array() {
        let keys: Vec<String> = keys
            .iter()
            .filter_map(|key| key.as_str().map(str::to_string))
            .collect();
        return single_key(&keys).map(BackgroundInput::Key).ok_or_else(|| {
            DriverError::invalid(format!("keys must be one of {}", KEYS.join(", ")))
        });
    }
    let direction = match args["scroll"]["direction"].as_str() {
        Some("up") => ScrollDirection::Up,
        Some("down") => ScrollDirection::Down,
        Some("left") => ScrollDirection::Left,
        Some("right") => ScrollDirection::Right,
        _ => {
            return Err(DriverError::invalid(
                "scroll needs a direction: up, down, left or right",
            ))
        }
    };
    let notches = match args["scroll"].get("notches") {
        None => 3,
        Some(count) => count
            .as_u64()
            .filter(|count| (1..=20).contains(count))
            .ok_or_else(|| DriverError::invalid("scroll takes 1..20 notches"))?
            as u32,
    };
    Ok(BackgroundInput::Scroll(ScrollSpec { direction, notches }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_wrapped_control_is_known_by_the_class_inside() {
        assert!(takes_text("Edit"));
        assert!(takes_text("WindowsForms10.EDIT.app.0.141b42a_r6_ad1"));
        assert!(takes_text("RichEditD2DPT"));
        assert!(takes_keys("WindowsForms10.LISTBOX.app.0.141b42a_r6_ad1"));
        assert!(takes_keys("SysTreeView32"));
        // A list takes keys and writes nothing; the rest answers to neither.
        assert!(!takes_text("ListBox"));
        for other in [
            "Chrome_RenderWidgetHostHWND",
            "HwndWrapper[app;;1]",
            "Button",
            "",
        ] {
            assert!(!takes_keys(other), "{other}");
        }
    }

    #[test]
    fn only_a_key_that_needs_no_modifier_is_sent() {
        let keys =
            |keys: &[&str]| single_key(&keys.iter().map(|k| k.to_string()).collect::<Vec<_>>());
        assert_eq!(keys(&["Enter"]), Some("enter"));
        assert_eq!(keys(&["page_down"]), Some("pagedown"));
        assert_eq!(keys(&["ArrowUp"]), Some("up"));
        assert_eq!(keys(&["ctrl", "a"]), None);
        assert_eq!(keys(&["a"]), None);
        assert_eq!(keys(&[]), None);
    }

    #[test]
    fn a_request_names_one_thing_to_send() {
        assert_eq!(
            parse(&json!({"text": "a"})).unwrap(),
            BackgroundInput::Text("a")
        );
        assert_eq!(
            parse(&json!({"scroll": {"direction": "down"}})).unwrap(),
            BackgroundInput::Scroll(ScrollSpec {
                direction: ScrollDirection::Down,
                notches: 3
            })
        );
        for wrong in [
            json!({}),
            json!({"text": "a", "keys": ["enter"]}),
            json!({"keys": ["ctrl", "c"]}),
            json!({"scroll": {"direction": "in"}}),
            json!({"scroll": {"direction": "up", "notches": 21}}),
        ] {
            assert_eq!(
                parse(&wrong).unwrap_err().code,
                "DRIVER.INVALID_REQUEST",
                "{wrong}"
            );
        }
    }
}
