//! AT-SPI localized action labels are for display. Only GetName is the
//! machine-readable action identifier; an empty translation is not an index.
//! Labels are read per index: WebKitGTK never answers the bulk GetActions.
//! Qt 5 has only the bulk call, and refuses the other at once.
use super::*;

const MAX_ACTIONS: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct NativeAction {
    pub name: String,
    pub localized_name: String,
    pub description: String,
    pub keybinding: String,
}

#[derive(Clone, Copy, PartialEq)]
enum CheckboxRead {
    Before,
    Immediate,
    Settled,
}

trait ActionSource {
    fn role(&self) -> Result<atspi::Role, AutomationError>;
    fn checked(&self, read: CheckboxRead) -> Result<Option<bool>, AutomationError>;
    fn count(&self) -> Result<i32, AutomationError>;
    fn name(&self, index: i32) -> Result<String, AutomationError>;
    fn label(&self, index: i32) -> Result<atspi::Action, AutomationError>;
    fn dispatch(&self, index: i32) -> Result<bool, AutomationError>;
}

fn unsupported() -> AutomationError {
    driver_error(
        "DRIVER.ACTION_UNSUPPORTED",
        "target has no unique qualified native action",
    )
}

fn read(source: &impl ActionSource) -> Result<Vec<NativeAction>, AutomationError> {
    let count = usize::try_from(source.count()?)
        .ok()
        .filter(|count| *count <= MAX_ACTIONS)
        .ok_or_else(unsupported)?;
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut result = Vec::with_capacity(count);
    for index in 0..count as i32 {
        let name = source.name(index)?;
        if name.len() > 128 || name.chars().any(char::is_control) {
            return Err(unsupported());
        }
        let label = source.label(index)?;
        result.push(NativeAction {
            name,
            localized_name: label.name,
            description: label.description,
            keybinding: label.keybinding,
        });
    }
    if source.count()? != count as i32 {
        return Err(super::super::stale(
            "native action list changed while reading",
        ));
    }
    Ok(result)
}

fn is_activation(name: &str) -> bool {
    ["click", "press", "activate"]
        .iter()
        .any(|verb| name.eq_ignore_ascii_case(verb))
}

pub(super) fn unique_activation(
    actions: &[NativeAction],
    role: atspi::Role,
) -> Option<&NativeAction> {
    let mut matches = actions.iter().filter(|action| {
        is_activation(&action.name)
            || matches!(
                (role, action.name.as_str()),
                (atspi::Role::Link, "jump") | (atspi::Role::CheckBox, "check" | "uncheck")
            )
    });
    let selected = matches.next()?;
    matches.next().is_none().then_some(selected)
}

fn dispatch_named(source: &impl ActionSource, expected: &str) -> Result<Value, AutomationError> {
    dispatch_selected(source, expected, true)
}

fn dispatch_selected(
    source: &impl ActionSource,
    expected: &str,
    activation: bool,
) -> Result<Value, AutomationError> {
    // The expected canonical name comes from the provider's fresh target.
    // Re-resolve the live index, never reuse an observed numerical index.
    if !activation && !is_activation(expected) {
        return Err(unsupported());
    }
    dispatch_qualified(source, expected, activation)
}

fn dispatch_qualified(
    source: &impl ActionSource,
    expected: &str,
    activation: bool,
) -> Result<Value, AutomationError> {
    let actions = read(source)?;
    let selected = if activation {
        unique_activation(&actions, source.role()?).ok_or_else(unsupported)?
    } else {
        // toggle/expand/collapse select a specified verb, not a generic
        // activation. Other activation verbs do not make that verb ambiguous.
        let mut matches = actions
            .iter()
            .filter(|action| action.name.eq_ignore_ascii_case(expected));
        let selected = matches.next().ok_or_else(unsupported)?;
        if matches.next().is_some() {
            return Err(unsupported());
        }
        selected
    };
    if activation && selected.name != expected {
        return Err(super::super::stale(
            "native action changed after target validation",
        ));
    }
    let index = verified_index(source, &actions, selected)?;
    submit(source, index, selected)
}

fn verified_index(
    source: &impl ActionSource,
    actions: &[NativeAction],
    selected: &NativeAction,
) -> Result<usize, AutomationError> {
    let index = actions
        .iter()
        .position(|action| std::ptr::eq(action, selected))
        .expect("selected action belongs to the list");
    // A same-length reordering must not redirect DoAction to another verb.
    if source.count()? != actions.len() as i32 || source.name(index as i32)? != selected.name {
        return Err(super::super::stale(
            "native action slot changed before dispatch",
        ));
    }
    Ok(index)
}

fn submit(
    source: &impl ActionSource,
    index: usize,
    selected: &NativeAction,
) -> Result<Value, AutomationError> {
    if !source.dispatch(index as i32)? {
        return Err(dispatch_uncertain(driver_error(
            "DRIVER.ACTION_FAILED",
            "Action.DoAction did not accept the request",
        )));
    }
    Ok(json!({
        "native_interface":"Action.do_action", "native_action_name":selected.name,
        "native_action":{"index":index,"name":selected.name,
            "localized_name":selected.localized_name,"description":selected.description,
            "key_binding":selected.keybinding},
        "accepted":true,"dispatched":true,"no_op":false
    }))
}

// Both toolkits omit CHECKABLE even on a real checkbox. Qt can set CHECKED
// and INDETERMINATE together. Neither the role nor CHECKED alone is enough.
pub(super) fn checkbox_state(states: atspi::StateSet) -> Option<bool> {
    if !visible_and_enabled(Some(states))
        || [
            State::Indeterminate,
            State::Invalid,
            State::Defunct,
            State::Stale,
            State::ReadOnly,
            State::HasPopup,
            State::Expandable,
            State::Expanded,
            State::Busy,
            State::Pressed,
        ]
        .into_iter()
        .any(|state| states.contains(state))
    {
        return None;
    }
    Some(states.contains(State::Checked))
}

// Only these exact canonical action lists were verified. In particular,
// Toggle stays outside generic invoke and cannot be requested by name.
pub(super) fn checkbox_action(actions: &[NativeAction]) -> Option<&NativeAction> {
    match actions {
        [click] if click.name == "click" => Some(click),
        [toggle, focus] if toggle.name == "Toggle" && focus.name == "SetFocus" => Some(toggle),
        _ => None,
    }
}

fn set_checked(
    source: &impl ActionSource,
    expected: &str,
    observed: bool,
    checked: bool,
) -> Result<Value, AutomationError> {
    let actions = read(source)?;
    let selected = checkbox_action(&actions)
        .filter(|action| action.name == expected)
        .ok_or_else(|| super::super::stale("checkbox action changed before dispatch"))?;
    if source.checked(CheckboxRead::Before)? != Some(observed) {
        return Err(super::super::stale(
            "checkbox state changed before dispatch",
        ));
    }
    if observed == checked {
        return Ok(json!({"dispatched":false,"no_op":true,"checked":checked}));
    }
    // Reading the role and state can race a slot change to SetFocus.
    let index = verified_index(source, &actions, selected)?;
    let mut result = submit(source, index, selected)?;
    // Require both confirmations. A later match cannot erase a failed
    // first read, and a callback may undo the change after the first match.
    for (read, stage) in [
        (CheckboxRead::Immediate, "immediate"),
        (CheckboxRead::Settled, "settled"),
    ] {
        let uncertain = |error| {
            dispatch_uncertain(error)
                .with_retryable(false)
                .with_detail("phase", json!("post_dispatch"))
                .with_detail("readback", json!(stage))
        };
        let after = source.checked(read).map_err(uncertain)?;
        if after != Some(checked) {
            let reason = match after {
                None => "checkbox_state_unavailable",
                Some(_) if read == CheckboxRead::Immediate => "checkbox_state_unchanged",
                Some(_) => "checkbox_state_reverted",
            };
            return Err(uncertain(driver_error(
                "DRIVER.UNKNOWN_EFFECT",
                "the requested checkbox state was not confirmed after dispatch",
            ))
            .with_detail("reason", json!(reason)));
        }
    }
    result["checked"] = json!(checked);
    Ok(result)
}

fn dispatch_uncertain(error: AutomationError) -> AutomationError {
    error
        .with_effect("unknown")
        .with_detail("dispatch_started", json!(true))
}

struct DbusActions<'a> {
    backend: &'a LinuxBackend,
    target: &'a NativeRef,
    deadline: Instant,
}

fn canonical_count(proxy: &ActionProxy<'_>) -> zbus::Result<i32> {
    // atspi-proxies 0.11's `nactions` accessor maps to `Nactions`, but AT-SPI
    // specifies the case-sensitive wire property `NActions`.
    zbus::block_on(proxy.inner().get_property::<i32>("NActions"))
}

impl DbusActions<'_> {
    fn check(&self, dispatched: bool) -> Result<(), AutomationError> {
        remaining(self.deadline, dispatched)?;
        self.backend.check_cancelled(dispatched)
    }
}

impl ActionSource for DbusActions<'_> {
    fn role(&self) -> Result<atspi::Role, AutomationError> {
        self.check(false)?;
        zbus::block_on(self.backend.accessible(self.target)?.get_role())
            .map_err(|err| native_failure("Accessible.GetRole", self.target, err))
    }

    fn checked(&self, read: CheckboxRead) -> Result<Option<bool>, AutomationError> {
        let dispatched = read != CheckboxRead::Before;
        self.check(dispatched)?;
        let accessible = self.backend.accessible(self.target)?;
        let checked = self.backend.bounded_read(self.deadline, async {
            // GTK idle handlers can run after the first GetState. Give the
            // event loop a short turn within the original deadline.
            if read == CheckboxRead::Settled {
                async_io::Timer::after(Duration::from_millis(20)).await;
                self.check(true)?;
            }
            let role = accessible
                .get_role()
                .await
                .map_err(|error| native_failure("Accessible.GetRole", self.target, error))?;
            if role != atspi::Role::CheckBox {
                return Ok(None);
            }
            let states = accessible
                .get_state()
                .await
                .map_err(|error| native_failure("Accessible.GetState", self.target, error))?;
            Ok(checkbox_state(states))
        })?;
        self.check(dispatched)?;
        Ok(checked)
    }

    fn count(&self) -> Result<i32, AutomationError> {
        self.check(false)?;
        let count = canonical_count(&self.backend.action_proxy(self.target)?)
            .map_err(|error| native_failure("Action.NActions", self.target, error))?;
        self.check(false)?;
        Ok(count)
    }

    fn name(&self, index: i32) -> Result<String, AutomationError> {
        self.check(false)?;
        let name = zbus::block_on(self.backend.action_proxy(self.target)?.get_name(index))
            .map_err(|error| native_failure("Action.GetName", self.target, error))?;
        self.check(false)?;
        Ok(name)
    }

    fn label(&self, index: i32) -> Result<atspi::Action, AutomationError> {
        self.check(false)?;
        let proxy = self.backend.action_proxy(self.target)?;
        let name = match zbus::block_on(proxy.get_localized_name(index)) {
            Ok(name) => name,
            Err(zbus::Error::MethodError(..)) => {
                self.check(false)?;
                let actions = zbus::block_on(proxy.get_actions())
                    .map_err(|error| native_failure("Action.GetActions", self.target, error))?;
                self.check(false)?;
                return actions
                    .into_iter()
                    .nth(index as usize)
                    .ok_or_else(unsupported);
            }
            Err(error) => {
                return Err(native_failure(
                    "Action.GetLocalizedName",
                    self.target,
                    error,
                ))
            }
        };
        self.check(false)?;
        let description = zbus::block_on(proxy.get_description(index))
            .map_err(|error| native_failure("Action.GetDescription", self.target, error))?;
        self.check(false)?;
        let keybinding = zbus::block_on(proxy.get_key_binding(index))
            .map_err(|error| native_failure("Action.GetKeyBinding", self.target, error))?;
        self.check(false)?;
        Ok(atspi::Action {
            name,
            description,
            keybinding,
        })
    }

    fn dispatch(&self, index: i32) -> Result<bool, AutomationError> {
        self.check(false)?;
        let proxy = self.backend.action_proxy(self.target)?;
        self.check(false)?;
        let result = zbus::block_on(proxy.do_action(index)).map_err(|error| {
            dispatch_uncertain(native_failure("Action.DoAction", self.target, error))
        })?;
        self.check(true).map_err(dispatch_uncertain)?;
        Ok(result)
    }
}

impl LinuxBackend {
    pub(super) fn set_checkbox_state(
        &self,
        target: &NativeRef,
        verb: &str,
        observed: bool,
        checked: bool,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        set_checked(
            &DbusActions {
                backend: self,
                target,
                deadline,
            },
            verb,
            observed,
            checked,
        )
    }

    pub(super) fn show_file_location(
        &self,
        chooser: &NativeRef,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        dispatch_qualified(
            &DbusActions {
                backend: self,
                target: chooser,
                deadline,
            },
            "show_location",
            false,
        )
    }
    pub(super) fn canonical_actions(
        &self,
        target: &NativeRef,
        deadline: Instant,
    ) -> Result<Vec<NativeAction>, AutomationError> {
        read(&DbusActions {
            backend: self,
            target,
            deadline,
        })
    }

    pub(super) fn invoke_canonical(
        &self,
        target: &NativeRef,
        expected: &str,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        dispatch_named(
            &DbusActions {
                backend: self,
                target,
                deadline,
            },
            expected,
        )
    }

    pub(super) fn dispatch_canonical_verb(
        &self,
        target: &NativeRef,
        expected: &str,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        dispatch_selected(
            &DbusActions {
                backend: self,
                target,
                deadline,
            },
            expected,
            false,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    struct WireActions;

    #[zbus::interface(name = "org.a11y.atspi.Action")]
    impl WireActions {
        #[zbus(property, name = "NActions")]
        fn count(&self) -> i32 {
            2
        }
    }

    #[test]
    #[ignore = "run under dbus-run-session; exercises a private real D-Bus service"]
    fn canonical_action_count_uses_exact_atspi_wire_property() {
        let server = zbus::block_on(
            zbus::connection::Builder::session()
                .unwrap()
                .serve_at("/action", WireActions)
                .unwrap()
                .build(),
        )
        .unwrap();
        let client = zbus::block_on(zbus::Connection::session()).unwrap();
        let proxy = zbus::block_on(
            ActionProxy::builder(&client)
                .destination(server.unique_name().unwrap().as_str())
                .unwrap()
                .path("/action")
                .unwrap()
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build(),
        )
        .unwrap();
        assert_eq!(canonical_count(&proxy).unwrap(), 2);
        assert!(zbus::block_on(proxy.inner().get_property::<i32>("Nactions")).is_err());
    }

    struct Source {
        role: atspi::Role,
        states: [Option<atspi::StateSet>; 3],
        names: Vec<String>,
        localized: Vec<String>,
        calls: Cell<usize>,
        changed_count: bool,
        changed_slot: Cell<bool>,
        swap_on_read: bool,
        accepted: bool,
        dispatched: RefCell<Vec<i32>>,
    }

    impl Source {
        fn new(names: &[&str]) -> Self {
            Self {
                role: atspi::Role::Button,
                states: [None; 3],
                names: names.iter().map(|s| (*s).into()).collect(),
                localized: vec![String::new(); names.len()],
                calls: Cell::new(0),
                changed_count: false,
                changed_slot: Cell::new(false),
                swap_on_read: false,
                accepted: true,
                dispatched: RefCell::new(Vec::new()),
            }
        }
    }

    impl ActionSource for Source {
        fn role(&self) -> Result<atspi::Role, AutomationError> {
            Ok(self.role)
        }
        fn checked(&self, read: CheckboxRead) -> Result<Option<bool>, AutomationError> {
            if self.swap_on_read {
                self.changed_slot.set(true);
            }
            if self.role != atspi::Role::CheckBox {
                return Ok(None);
            }
            self.states[read as usize]
                .map(checkbox_state)
                .ok_or_else(|| crate::atspi::timeout_error(false))
        }
        fn count(&self) -> Result<i32, AutomationError> {
            let n = self.names.len() as i32;
            Ok(n + i32::from(self.changed_count && self.calls.get() > 0))
        }
        fn name(&self, index: i32) -> Result<String, AutomationError> {
            self.calls.set(self.calls.get() + 1);
            if self.changed_slot.get() && self.calls.get() > self.names.len() {
                return Ok("SetFocus".into());
            }
            Ok(self.names[index as usize].clone())
        }
        fn label(&self, index: i32) -> Result<atspi::Action, AutomationError> {
            Ok(atspi::Action {
                name: self.localized[index as usize].clone(),
                description: String::new(),
                keybinding: String::new(),
            })
        }
        fn dispatch(&self, index: i32) -> Result<bool, AutomationError> {
            self.dispatched.borrow_mut().push(index);
            Ok(self.accepted)
        }
    }

    #[test]
    fn check_only_dispatches_a_verified_change() {
        for names in [vec!["click"], vec!["Toggle", "SetFocus"]] {
            for checked in [false, true] {
                for observed in [false, true] {
                    let mut source = Source::new(&names);
                    source.role = atspi::Role::CheckBox;
                    source.states =
                        [observed, checked, checked].map(|on| checkbox_states(on, None));
                    let result = set_checked(&source, names[0], observed, checked).unwrap();
                    assert_eq!(result["checked"], checked);
                    assert_eq!(result["no_op"], observed == checked);
                    assert_eq!(result["dispatched"], observed != checked);
                    let expected = if observed == checked { vec![] } else { vec![0] };
                    assert_eq!(*source.dispatched.borrow(), expected);
                }
            }
        }
    }

    fn checkbox_states(on: bool, extra: Option<State>) -> Option<atspi::StateSet> {
        Some(
            [
                State::Visible,
                State::Showing,
                State::Enabled,
                State::Sensitive,
            ]
            .into_iter()
            .chain(on.then_some(State::Checked))
            .chain(extra)
            .collect(),
        )
    }

    #[test]
    fn check_rejects_unknown_mixed_stale_and_unqualified_targets_before_dispatch() {
        let mut source = Source::new(&["click"]);
        source.role = atspi::Role::CheckBox;
        for states in [
            None,
            Some(atspi::StateSet::new(State::Visible)),
            checkbox_states(true, None),
            checkbox_states(true, Some(State::Indeterminate)),
            checkbox_states(false, Some(State::Indeterminate)),
            checkbox_states(false, Some(State::HasPopup)),
            checkbox_states(false, Some(State::Defunct)),
            checkbox_states(false, Some(State::ReadOnly)),
        ] {
            source.states[0] = states;
            for desired in [false, true] {
                assert_eq!(
                    set_checked(&source, "click", false, desired)
                        .unwrap_err()
                        .effect,
                    "not_applied"
                );
            }
        }
        source.states[0] = checkbox_states(false, None);
        source.role = atspi::Role::Button;
        assert!(set_checked(&source, "click", false, true).is_err());
        assert!(source.dispatched.borrow().is_empty());

        let mut reordered = Source::new(&["Toggle", "SetFocus"]);
        reordered.role = atspi::Role::CheckBox;
        reordered.swap_on_read = true;
        reordered.states[0] = checkbox_states(false, None);
        assert!(set_checked(&reordered, "Toggle", false, true).is_err());
        assert!(reordered.dispatched.borrow().is_empty());

        for names in [
            vec!["click", "click"],
            vec!["Toggle", "Press"],
            vec!["press"],
        ] {
            let mut source = Source::new(&names);
            source.role = atspi::Role::CheckBox;
            source.states[0] = checkbox_states(false, None);
            assert!(set_checked(&source, names[0], false, true).is_err());
            assert!(source.dispatched.borrow().is_empty());
        }
    }

    #[test]
    fn check_never_retries_an_unconfirmed_dispatch() {
        let off = checkbox_states(false, None);
        let on = checkbox_states(true, None);
        let mixed = checkbox_states(true, Some(State::Indeterminate));
        for (states, stage, reason) in [
            ([off, None, on], "immediate", None),
            (
                [off, off, on],
                "immediate",
                Some("checkbox_state_unchanged"),
            ),
            (
                [off, mixed, on],
                "immediate",
                Some("checkbox_state_unavailable"),
            ),
            ([off, on, None], "settled", None),
            ([off, on, off], "settled", Some("checkbox_state_reverted")),
            (
                [off, on, mixed],
                "settled",
                Some("checkbox_state_unavailable"),
            ),
        ] {
            let mut source = Source::new(&["Toggle", "SetFocus"]);
            source.role = atspi::Role::CheckBox;
            source.states = states;
            let error = set_checked(&source, "Toggle", false, true).unwrap_err();
            assert_eq!(error.effect, "unknown");
            assert!(!error.retryable);
            assert_eq!(error.details["phase"], "post_dispatch");
            assert_eq!(error.details["readback"], stage);
            if let Some(reason) = reason {
                assert_eq!(error.details["reason"], reason);
            } else {
                assert_eq!(error.code, "DRIVER.TIMEOUT");
            }
            assert_eq!(error.details["dispatch_started"], true);
            assert_eq!(*source.dispatched.borrow(), vec![0]);
        }
    }

    #[test]
    fn canonical_verb_survives_empty_or_unrelated_localized_label() {
        let mut source = Source::new(&["showContextMenu", "press"]);
        source.localized = vec!["press".into(), String::new()];
        let actions = read(&source).unwrap();
        assert_eq!(
            unique_activation(&actions, source.role).unwrap().name,
            "press"
        );
        let result = dispatch_named(&source, "press").unwrap();
        assert_eq!(result["native_action"]["index"], 1);
        assert_eq!(*source.dispatched.borrow(), vec![1]);
        assert_eq!(result["native_action"]["localized_name"], "");
        let qt = Source::new(&["Press", "SetFocus"]);
        dispatch_named(&qt, "Press").unwrap();
        assert_eq!(*qt.dispatched.borrow(), vec![0]);
    }

    #[test]
    fn role_specific_activation_requires_the_live_role_and_unique_verb() {
        for (role, name) in [
            (atspi::Role::Link, "jump"),
            (atspi::Role::CheckBox, "check"),
            (atspi::Role::CheckBox, "uncheck"),
        ] {
            let mut source = Source::new(&["showContextMenu", name]);
            assert!(dispatch_named(&source, name).is_err());
            source.role = role;
            assert!(dispatch_named(&source, "click").is_err());
            assert!(source.dispatched.borrow().is_empty());
            dispatch_named(&source, name).unwrap();
            let mut ambiguous = Source::new(&["press", name]);
            ambiguous.role = role;
            assert!(dispatch_named(&ambiguous, name).is_err());
            assert!(ambiguous.dispatched.borrow().is_empty());
        }
    }

    #[test]
    fn unknown_empty_and_multiple_activation_verbs_never_dispatch() {
        for names in [
            vec![""],
            vec!["showContextMenu"],
            vec!["focus"],
            vec!["press", "click"],
            vec!["Press", "press"],
        ] {
            let source = Source::new(&names);
            assert!(dispatch_named(&source, "press").is_err());
            assert!(source.dispatched.borrow().is_empty());
        }
    }

    #[test]
    fn fresh_name_count_or_final_slot_changes_never_dispatch() {
        let changed_verb = Source::new(&["click", "showContextMenu"]);
        assert!(dispatch_named(&changed_verb, "press").is_err());
        assert!(changed_verb.dispatched.borrow().is_empty());
        for (changed_count, changed_slot) in [(true, false), (false, true)] {
            let mut source = Source::new(&["press", "showContextMenu"]);
            source.changed_count = changed_count;
            source.changed_slot.set(changed_slot);
            assert!(dispatch_named(&source, "press").is_err());
            assert!(source.dispatched.borrow().is_empty());
        }
    }

    #[test]
    fn specific_gtk_verbs_preserve_case_and_ignore_other_activation_verbs() {
        let source = Source::new(&["Click", "Activate"]);
        assert!(dispatch_named(&source, "Click").is_err());
        dispatch_selected(&source, "click", false).unwrap();
        dispatch_selected(&source, "activate", false).unwrap();
        assert_eq!(*source.dispatched.borrow(), vec![0, 1]);
        let duplicate = Source::new(&["click", "Click", "activate"]);
        assert!(dispatch_selected(&duplicate, "click", false).is_err());
        assert!(duplicate.dispatched.borrow().is_empty());
    }

    #[test]
    fn failed_native_dispatch_is_uncertain_and_marks_dispatch_started() {
        let mut source = Source::new(&["press"]);
        source.accepted = false;
        let error = dispatch_named(&source, "press").unwrap_err();
        assert_eq!(error.effect, "unknown");
        assert_eq!(error.details["dispatch_started"], true);
        let transport = dispatch_uncertain(driver_error("DRIVER.ACTION_FAILED", "transport"));
        assert_eq!(transport.effect, "unknown");
        assert_eq!(transport.details["dispatch_started"], true);
    }
}
