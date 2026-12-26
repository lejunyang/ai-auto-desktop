//! Read a saved control action without a session, input substitution or observation.
use super::Step;
use crate::background::{Channel, Reason};
use crate::native::{self, Flavor};
use crate::{Action, ACTION_NAMES};
use serde::Deserialize;
use serde_json::{json, Map, Value};

pub struct ActionPreview {
    /// Safe to include even in a dry run, which never shows action arguments.
    pub fields: Map<String, Value>,
    /// The detailed descriptions also show ordinary literal arguments. Never
    /// include the contents of a bound input or a protected text field.
    pub parameters: Value,
}

/// Only the recorded action contract has this shape. In particular, a
/// control.session.check waits for an element; it does not toggle a checkbox.
pub fn action_preview(uses: &str, with: &Value) -> Option<ActionPreview> {
    if uses != "control.session.act@1" {
        return None;
    }
    let raw = &with["step"];
    let name = raw["action"]["type"]
        .as_str()
        .filter(|name| ACTION_NAMES.contains(name) || matches!(*name, "save_as" | "click_object"))
        .unwrap_or("unknown");
    let mut fields = Map::new();
    fields.insert("recorded_action".into(), json!(name));
    fields.insert("execution_requirement".into(), requirement(raw));

    for (key, label) in [("locator", "locator"), ("to", "destination_locator")] {
        if let Some(locator) = raw[key].as_object() {
            // An open-ended locator can contain field contents and nested
            // selectors. A dry run only needs the element's identifying labels.
            let mut summary = Map::new();
            for key in [
                "role",
                "name",
                "automation_id",
                "class_name",
                "framework_id",
            ] {
                if let Some(text) = locator.get(key).and_then(Value::as_str) {
                    if !text.contains("${{") {
                        summary.insert(key.into(), json!(text));
                    }
                }
            }
            fields.insert(label.into(), Value::Object(summary));
        }
    }
    let mut step = raw.clone();
    if !raw["input"].is_null()
        || raw["locator"]["states"]["protected"] == true
        || name == "secret_input"
    {
        if let Some(action) = step.get_mut("action").and_then(Value::as_object_mut) {
            for key in ["value", "text", "option", "files", "secret_ref"] {
                action.remove(key);
            }
        }
        if let Some(locator) = step.get_mut("locator").and_then(Value::as_object_mut) {
            locator.remove("value");
        }
    }
    let mut parameters = json!({"step": step});
    // Keep direct references, including aliases and the whole inputs scope,
    // without copying inline values from hand-written workflows.
    let inputs = &with["inputs"];
    if let Some(name) = raw["input"]["name"].as_str() {
        if aad_runtime::inputs::bound_member(inputs, name).is_some() {
            parameters["inputs"] = if inputs.is_object() {
                json!({name: inputs[name]})
            } else {
                inputs.clone()
            };
        }
    }
    Some(ActionPreview { fields, parameters })
}

fn requirement(raw: &Value) -> Value {
    let mut info = json!({
        "basis": "static_contract",
        "support": "unknown",
        "requires_foreground": "unknown",
        "foreground_channel": "unknown",
        "pointer": "unknown",
        "keyboard_focus": "unknown",
        "clipboard": "unknown",
    });
    let flavor = match raw["app"]["provider"].as_str() {
        Some("desktop.linux_atspi") => Flavor::Linux,
        Some("desktop.windows_uia") => Flavor::Windows,
        Some("desktop.macos_ax") => Flavor::MacOS,
        _ => return info,
    };
    let Ok(step) = Step::deserialize(raw) else {
        return info;
    };
    if step.validate().is_err() {
        return info;
    }
    // As in Step::validate, use placeholders for bound text and drag targets.
    let Ok(action) = step.typed(None, None) else {
        return info;
    };
    let x11 = flavor.x11();
    let wayland = matches!(flavor, Flavor::Linux) && !x11;
    if flavor.native_name(action.name()).is_empty()
        || (action.has_input_timing() && !x11)
        || (wayland
            && (action.hold_ms().is_some()
                || crate::WINDOW_ACTIONS.contains(&action.name())
                || matches!(action, Action::TypeText { .. } | Action::Paste { .. })))
        || matches!(
            (flavor, &action),
            (
                Flavor::MacOS,
                Action::TypeText {
                    mode: Some(crate::TypeMode::Keys),
                    ..
                }
            )
        )
    {
        info["support"] = json!("unsupported");
        return info;
    }

    // These are the default route's risks. Background mode never falls back
    // to it and may have a separate route for an observed Windows control.
    match &action {
        Action::Click { .. }
        | Action::Drag { .. }
        | Action::Hover { .. }
        | Action::Scroll { .. }
        | Action::Key { .. }
        | Action::TypeText { .. } => {
            // AX posts to a pid, and Wayland requires a qualified widget.
            let global = x11 || matches!(flavor, Flavor::Windows);
            info["foreground_channel"] = if global {
                json!("global_input")
            } else {
                json!("process_input")
            };
            if global
                && matches!(
                    action,
                    Action::Click { .. }
                        | Action::Drag { .. }
                        | Action::Hover { .. }
                        | Action::Scroll { .. }
                )
            {
                info["pointer"] = json!("may_change");
            }
            info["keyboard_focus"] = json!("may_change");
        }
        Action::Paste { .. } => {
            info["foreground_channel"] = json!("shared_clipboard");
            info["clipboard"] = json!("may_change");
            info["keyboard_focus"] = json!("may_change");
        }
        Action::Fill { .. } | Action::Invoke {} | Action::Check { .. } | Action::Select { .. } => {
            info["foreground_channel"] = json!(Channel::Accessibility);
        }
        Action::Focus {} | Action::Activate {} | Action::Restore {} => {
            info["keyboard_focus"] = json!("may_change");
        }
        _ => {}
    }
    if matches!(flavor, Flavor::Windows) {
        if matches!(&action, Action::Key { keys, .. } if keys.iter().any(|key| key.contains("${{")))
        {
            return info;
        }
        if let Some(channel) = native::windows_candidate(&action) {
            info["background_candidate"] = json!(channel);
            return info;
        }
    }
    let refusal = match native::background_action(flavor, &action) {
        Err(reason) => Some(reason),
        Ok(()) if matches!(flavor, Flavor::MacOS) || wayland => Some(Reason::UnverifiedApplication),
        Ok(()) => None,
    };
    if let Some(reason) = refusal {
        info["background_refusal"] = json!(reason);
        if matches!(
            reason,
            Reason::RequiresForeground | Reason::SharedInput | Reason::SharedClipboard
        ) {
            info["requires_foreground"] = json!("required");
        }
    }
    info
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preview(provider: &str, action: Value) -> Value {
        let args = json!({"step":{
            "id":"rec1", "app":{"provider":provider},
            "locator":{"role":"entry","within":{"value":"private_match"}}, "action":action
        }});
        let preview = action_preview("control.session.act@1", &args).unwrap();
        let fields = Value::Object(preview.fields);
        assert!(!fields.to_string().contains("private_"));

        fields["execution_requirement"].clone()
    }

    #[test]
    fn only_an_observation_can_confirm_a_windows_background_route() {
        let windows = "desktop.windows_uia";
        for action in [
            json!({"type":"type_text","text":"private_text"}),
            json!({"type":"key","keys":["enter"]}),
        ] {
            let info = preview(windows, action);
            assert_eq!(info["foreground_channel"], "global_input");
            assert_eq!(info["background_candidate"], "control_messages");
            assert_eq!(info["requires_foreground"], "unknown");
            assert!(info.get("background_refusal").is_none());
        }
        let scroll = preview(windows, json!({"type":"scroll","direction":"up"}));
        assert_eq!(scroll["background_candidate"], "accessibility");
        assert_eq!(scroll["pointer"], "may_change");
        for action in [
            json!({"type":"key","keys":["ctrl","a"]}),
            json!({"type":"type_text","text":"private_text","mode":"keys"}),
            json!({"type":"click"}),
        ] {
            let info = preview(windows, action);
            assert_eq!(info["requires_foreground"], "required");
            assert_eq!(info["background_refusal"], "shared_input");
        }
    }

    #[test]
    fn foreground_risks_are_distinct_from_unsupported_or_unverified_actions() {
        let linux = "desktop.linux_atspi";
        let paste = preview(
            "desktop.windows_uia",
            json!({"type":"paste","text":"private_text"}),
        );
        assert_eq!(paste["clipboard"], "may_change");
        assert_eq!(paste["background_refusal"], "shared_clipboard");
        let focus = preview(linux, json!({"type":"focus"}));
        assert_eq!(focus["keyboard_focus"], "may_change");
        assert_eq!(focus["background_refusal"], "requires_foreground");
        for action in [
            json!({"type":"hover"}),
            json!({"type":"scroll","direction":"up"}),
        ] {
            assert_eq!(preview(linux, action)["requires_foreground"], "required");
        }
        let ax = "desktop.macos_ax";
        let click = preview(ax, json!({"type":"click"}));
        assert_eq!(click["foreground_channel"], "process_input");
        assert_eq!(click["requires_foreground"], "required");
        let fill = preview(ax, json!({"type":"fill","value":"private_text"}));
        assert_eq!(fill["background_refusal"], "unverified_application");
        assert_eq!(fill["requires_foreground"], "unknown");
        assert_eq!(fill["support"], "unknown");
    }

    #[test]
    fn platform_limits_and_dynamic_keys_do_not_imply_a_foreground_dispatch() {
        for provider in ["desktop.macos_ax", "desktop.windows_uia"] {
            let timed = preview(provider, json!({"type":"click","input_timing":{"seed":42}}));
            assert_eq!(timed["support"], "unsupported");
            assert_eq!(timed["requires_foreground"], "unknown");
            let check = preview(provider, json!({"type":"check","checked":false}));
            assert_eq!(check["support"], "unsupported");
            assert_eq!(check["foreground_channel"], "unknown");
            let select = preview(provider, json!({"type":"select","option":"Large"}));
            assert_eq!(select["support"], "unsupported");
            assert_eq!(select["foreground_channel"], "unknown");
        }
        let keys = preview(
            "desktop.macos_ax",
            json!({"type":"type_text","text":"abc","mode":"keys"}),
        );
        assert_eq!(keys["support"], "unsupported");
        let dynamic = preview(
            "desktop.windows_uia",
            json!({"type":"key","keys":["${{ inputs.key }}"]}),
        );
        assert_eq!(dynamic["requires_foreground"], "unknown");
        assert!(dynamic.get("background_refusal").is_none());
    }

    #[test]
    fn a_dry_run_shows_only_label_fields_even_for_a_hand_written_locator() {
        let args = json!({"step":{
            "app":{"provider":"browser.cdp"},
            "locator":{"role":"canvas","name":{"secret_ref":"private_name"},"within":{"secret_ref":"private_ref"},"other":"private_extra"},
            "action":{"type":"click_object","query":{"name":"private_query"}}
        }});
        let fields = Value::Object(
            action_preview("control.session.act@1", &args)
                .unwrap()
                .fields,
        );
        assert_eq!(fields["recorded_action"], "click_object");
        assert_eq!(fields["locator"], json!({"role":"canvas"}));
        assert!(!fields.to_string().contains("private_"));
    }

    #[test]
    fn detailed_bindings_keep_direct_references_and_omit_inline_input() {
        let mut args = json!({"step":{"input":{"name":"field","sensitive":true},
            "action":{"type":"fill","value":"private_inline"}}});
        for inputs in [
            json!({"field":"${{ inputs.field }}"}),
            json!({"field":"${{ inputs['label'] }}"}),
            json!("${{ inputs }}"),
        ] {
            args["inputs"] = inputs.clone();
            let view = action_preview("control.session.act@1", &args).unwrap();
            assert_eq!(view.parameters["inputs"], inputs);
            assert!(!view.parameters.to_string().contains("private_inline"));
        }
        args["inputs"] = json!({"field":"${{ inputs.label + 'private_inline' }}"});
        let view = action_preview("control.session.act@1", &args).unwrap();
        assert!(view.parameters.get("inputs").is_none());
    }

    #[test]
    fn never_guess_a_provider_or_expand_an_expression() {
        for provider in [
            "browser.cdp",
            "${{ inputs.provider }}",
            "desktop.linux_atspi.extra",
        ] {
            let info = preview(provider, json!({"type":"click"}));
            assert_eq!(info["requires_foreground"], "unknown");
            assert_eq!(info["foreground_channel"], "unknown");
        }
        let dynamic = preview(
            "desktop.linux_atspi",
            json!({"type":"${{ inputs.action }}"}),
        );
        assert_eq!(dynamic["support"], "unknown");
        assert!(action_preview("control.session.check@1", &Value::Null).is_none());
        assert!(action_preview("other.session.act@1", &Value::Null).is_none());
        assert!(action_preview("control.session.act@2", &Value::Null).is_none());
    }
}
