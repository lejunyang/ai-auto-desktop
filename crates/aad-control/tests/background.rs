//! What a session promises about background execution, whatever the backend.
use aad_control::background::{Channel, Execution, Reason};
use aad_control::*;
use aad_platform::interference::Sample;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

const PROCESS: u32 = 77;

/// Knows how to invoke, check and select in the background.
#[derive(Default)]
struct Fake(AtomicUsize);
impl Backend for Fake {
    fn name(&self) -> &str {
        "fixture"
    }
    fn capabilities(&self) -> Vec<String> {
        vec![
            "click".into(),
            "invoke".into(),
            "check".into(),
            "select".into(),
        ]
    }
    fn resources(&self, _: Duration) -> Result<Vec<BackendResource>> {
        Ok(vec![BackendResource {
            resource: Resource {
                resource_id: "fixture:window".into(),
                provider: "fixture".into(),
                kind: "desktop".into(),
                name: "test".into(),
                capabilities: self.capabilities(),
                metadata: json!({}),
            },
            selector: json!({}),
        }])
    }
    fn observe(&self, _: &Value, _: usize, _: Duration) -> Result<Value> {
        Ok(
            json!({"nodes": [{"node_id": "n", "role": "button", "name": "Save"}], "truncated": false}),
        )
    }
    fn background(
        &self,
        _: &Value,
        _: &Value,
        action: &Action,
    ) -> std::result::Result<Channel, Reason> {
        match action {
            Action::Invoke {} | Action::Check { .. } | Action::Select { .. } => {
                Ok(Channel::Accessibility)
            }
            _ => Err(Reason::SharedInput),
        }
    }
    fn process_id(&self, _: &Value, _: &Value) -> Option<u32> {
        Some(PROCESS)
    }
    fn act(&self, _: &Value, _: &Value, action: &Action, context: &Context) -> Result<Value> {
        context.commit()?;
        self.0.fetch_add(1, Ordering::SeqCst);
        if let Action::Select { option } = action {
            let unchanged = option == "Large";
            return Ok(json!({"selected":option, "no_op":unchanged, "dispatched":!unchanged}));
        }
        if let Action::Check { checked } = action {
            return Ok(json!({"checked":checked, "no_op":checked, "dispatched":!checked}));
        }
        Ok(json!({"ok": true}))
    }
}

/// `takes_over`: the acted-on window is in front after the action.
fn session(execution: Option<Execution>, takes_over: bool) -> (Session, Arc<Fake>) {
    let backend = Arc::new(Fake::default());
    let policy = Policy {
        allow_input: true,
        execution,
        ..Default::default()
    };
    let acted = backend.clone();
    let session = Session::new(vec![backend.clone()], policy).with_interference(move || {
        let front = takes_over && acted.0.load(Ordering::SeqCst) > 0;
        Sample {
            pointer: Some((1, 2)),
            keyboard_focus: Some(5),
            active_window: Some(if front { 6 } else { 5 }),
            active_process: Some(if front { PROCESS } else { 1 }),
            workspace: None,
            clipboard: Some(3),
        }
    });
    (session, backend)
}

fn act(session: &Session, kind: &str, execution: Option<Execution>) -> Response {
    perform(session, json!({"type":kind}), None, execution)
}

fn perform(
    session: &Session,
    action: Value,
    verify: Option<Value>,
    execution: Option<Execution>,
) -> Response {
    let call = |operation, execution| {
        let mut request = Request::new(Some(session.id().into()), operation);
        request.execution = execution;
        session.execute(&request)
    };
    call(Operation::Targets { provider: None }, None);
    let observed = call(
        Operation::Observe {
            resource_id: "fixture:window".into(),
            max_nodes: 10,
            view: Default::default(),
        },
        None,
    );
    let operation = serde_json::from_value(json!({
        "method": "act", "action": action, "verify": verify,
        "target": observed.data.unwrap()["nodes"][0]["target"],
    }))
    .unwrap();
    call(operation, execution)
}

#[test]
fn matching_selection_is_not_committed_even_if_the_user_switches_windows() {
    let (session, _) = session(Some(Execution::Background), true);
    let reply = perform(
        &session,
        json!({"type":"select","option":"Large"}),
        None,
        None,
    );
    assert_eq!(reply.commit_state, CommitState::NotCommitted);
    assert_eq!(reply.effect, "not_applied");
    let data = reply.data.unwrap();
    assert_eq!(data["submitted"], false);
    assert_eq!(data["backend_result"]["no_op"], true);
    assert_eq!(data["execution"]["channel"], "accessibility");
}

#[test]
fn matching_checkbox_is_not_committed_even_if_the_user_switches_windows() {
    for verify in [None, Some(json!({"name":"Save"}))] {
        let (session, _) = session(Some(Execution::Background), true);
        let response = perform(
            &session,
            json!({"type":"check","checked":true}),
            verify.clone(),
            None,
        );
        assert_eq!(response.commit_state, CommitState::NotCommitted);
        assert_eq!(response.effect, "not_applied");
        let data = response.data.unwrap();
        assert_eq!(data["submitted"], false);
        assert_eq!(data["interference"]["target_took_over"], true);
        if verify.is_some() {
            assert_eq!(data["verified"], true);
        }
        let changed = perform(
            &session,
            json!({"type":"check","checked":false}),
            verify,
            None,
        );
        assert_eq!(changed.commit_state, CommitState::Committed);
        assert_eq!(changed.data.unwrap()["submitted"], true);
    }
}

#[test]
fn what_the_backend_does_not_know_is_refused_before_anything_is_sent() {
    let (session, backend) = session(None, false);
    let response = act(&session, "click", Some(Execution::Background));
    let error = response.error.unwrap();
    assert_eq!(error["code"], "CONTROL.BACKGROUND_UNAVAILABLE");
    assert_eq!(error["effect"], "not_applied");
    assert_eq!(error["details"]["reason"], "shared_input");
    assert_eq!(error["details"]["dispatched"], false);
    // A way that works is named.
    assert_eq!(
        error["details"]["background_actions"],
        json!(["invoke", "check", "select"])
    );
    assert_eq!(response.commit_state, CommitState::NotCommitted);
    assert_eq!(backend.0.load(Ordering::SeqCst), 0);
}

#[test]
fn a_background_session_cannot_be_asked_for_the_foreground() {
    let (session, backend) = session(Some(Execution::Background), false);
    let error = act(&session, "invoke", Some(Execution::Foreground))
        .error
        .unwrap();
    assert_eq!(error["code"], "CONTROL.BACKGROUND_UNAVAILABLE");
    assert_eq!(error["details"]["reason"], "session_is_background");
    // Nor does leaving it out get around the session.
    let error = act(&session, "click", None).error.unwrap();
    assert_eq!(error["details"]["reason"], "shared_input");
    assert_eq!(backend.0.load(Ordering::SeqCst), 0);
    assert!(act(&session, "invoke", None).error.is_none());
    let request = Request::new(Some(session.id().into()), Operation::Capabilities {});
    assert_eq!(
        session.execute(&request).data.unwrap()["execution"],
        "background"
    );
}

#[test]
fn an_answer_says_how_it_was_done_and_what_moved() {
    let (session, _) = session(None, false);
    let data = act(&session, "invoke", Some(Execution::Background))
        .data
        .unwrap();
    assert_eq!(
        data["execution"],
        json!({"mode": "background", "channel": "accessibility"})
    );
    assert_eq!(data["interference"]["active_window"], "unchanged");
    assert_eq!(data["interference"]["workspace"], "unknown");
    // Nobody asked: nothing is measured or said.
    let data = act(&session, "click", None).data.unwrap();
    assert_eq!(
        (data.get("execution"), data.get("interference")),
        (None, None)
    );
}

#[test]
fn a_window_that_comes_to_the_front_anyway_is_reported_and_not_retried() {
    let (background, backend) = session(None, true);
    let response = act(&background, "invoke", Some(Execution::Background));
    let error = response.error.unwrap();
    assert_eq!(error["code"], "CONTROL.BACKGROUND_INTERRUPTED");
    assert_eq!(
        (&error["effect"], &error["retryable"]),
        (&json!("applied"), &json!(false))
    );
    assert_eq!(error["details"]["interference"]["target_took_over"], true);
    assert_eq!(backend.0.load(Ordering::SeqCst), 1);
    // In the foreground the same is only reported.
    let (foreground, _) = session(None, true);
    let data = act(&foreground, "invoke", Some(Execution::Foreground))
        .data
        .unwrap();
    assert_eq!(data["interference"]["target_took_over"], true);
}

struct Looks(aad_plugin::CapabilityManifest);
impl aad_runtime::Provider for Looks {
    fn manifest(&self) -> &aad_plugin::CapabilityManifest {
        &self.0
    }
    fn invoke(&self, action: &str, _: Value, _: Option<Duration>) -> Result<Value> {
        panic!("{action} was sent")
    }
}

/// The rules for Windows programs, which need no Windows to be read.
#[test]
fn each_windows_toolkit_offers_what_it_was_seen_to_do() {
    let control = |id: &str, parent: &str, role: &str, framework: Value, class: &str| {
        json!({"node_id": id, "parent_id": parent, "role": role, "framework_id": framework,
               "class_name": class})
    };
    let snapshot = json!({"nodes": [
        control("form", "", "window", json!("WinForm"), "Form"),
        control("edit", "form", "edit", json!("WinForm"), "WindowsForms10.EDIT.app.0.1"),
        control("list", "form", "list", json!("WinForm"), "WindowsForms10.LISTBOX.app.0.1"),
        // An item of a classic list names no toolkit.
        control("item", "list", "list_item", Value::Null, ""),
        control("combo", "form", "combo_box", json!("WinForm"), "WindowsForms10.COMBOBOX.app.0.1"),
        control("wpf_list", "", "list", json!("WPF"), "ListBox"),
        control("wpf_text", "", "edit", json!("WPF"), "TextBox"),
        control("frame", "", "window", json!("Win32"), "Chrome_WidgetWin_1"),
        control("menu", "frame", "button", json!("Chrome"), "BrowserAppMenuButton"),
        control("page", "frame", "document", json!("Chrome"), ""),
        control("save", "page", "button", json!("Chrome"), ""),
        control("link", "page", "hyperlink", json!("Chrome"), ""),
        control("game", "", "button", json!("Unity"), ""),
    ]});
    let backend = native::NativeBackend::new(
        Arc::new(Looks(
            aad_plugin::manifest::parse(&aad_plugin::manifest::document(
                "desktop.windows_uia",
                json!({"list_windows": {"contract_major": 1, "effect": {"default_class": "read_only"},
                       "risk": {"category": "observe", "level": "low"}}})
                .as_object()
                .unwrap()
                .clone(),
            ))
            .unwrap(),
        )),
        native::Flavor::Windows,
    );
    let decide = |id: &str, action: Value| {
        let nodes = snapshot["nodes"].as_array().unwrap();
        let node = nodes.iter().find(|node| node["node_id"] == id).unwrap();
        backend.background(&snapshot, node, &serde_json::from_value(action).unwrap())
    };
    let text = json!({"type": "type_text", "text": "a"});
    let invoke = json!({"type": "invoke"});
    let fill = json!({"type": "fill", "value": "a"});
    let down = json!({"type": "key", "keys": ["down"]});
    let scroll = json!({"type": "scroll", "direction": "down"});
    for (id, action, expected) in [
        ("edit", &text, Ok(Channel::ControlMessages)),
        ("edit", &fill, Ok(Channel::Accessibility)),
        (
            "edit",
            &json!({"type": "key", "keys": ["ctrl", "a"]}),
            Err(Reason::SharedInput),
        ),
        (
            "edit",
            &json!({"type": "paste", "text": "a"}),
            Err(Reason::SharedClipboard),
        ),
        (
            "edit",
            &json!({"type": "focus"}),
            Err(Reason::RequiresForeground),
        ),
        ("list", &down, Ok(Channel::ControlMessages)),
        ("list", &scroll, Ok(Channel::Accessibility)),
        ("item", &invoke, Ok(Channel::Accessibility)),
        ("combo", &fill, Err(Reason::UnverifiedAction)),
        ("combo", &invoke, Err(Reason::UnverifiedAction)),
        ("wpf_list", &down, Err(Reason::SharedInput)),
        ("wpf_text", &text, Err(Reason::SharedInput)),
        ("wpf_text", &fill, Ok(Channel::Accessibility)),
        ("menu", &invoke, Err(Reason::UnverifiedApplication)),
        ("save", &invoke, Ok(Channel::Accessibility)),
        ("save", &json!({"type": "click"}), Err(Reason::SharedInput)),
        ("link", &invoke, Err(Reason::UnverifiedAction)),
        ("game", &invoke, Err(Reason::UnverifiedApplication)),
    ] {
        assert_eq!(decide(id, action.clone()), expected, "{action} on {id}");
    }
}

/// A workflow may call a driver directly, past the session's own check.
#[test]
fn a_workflow_in_the_background_only_looks() {
    struct Driver(aad_plugin::CapabilityManifest, AtomicUsize);
    impl aad_runtime::Provider for Driver {
        fn manifest(&self) -> &aad_plugin::CapabilityManifest {
            &self.0
        }
        fn invoke(&self, _: &str, _: Value, _: Option<Duration>) -> Result<Value> {
            self.1.fetch_add(1, Ordering::SeqCst);
            Ok(json!({}))
        }
    }
    let action = |category: &str| {
        json!({"contract_major": 1, "effect": {"default_class": "idempotent"},
               "risk": {"category": category, "level": "low"}})
    };
    let actions = json!({"watch": action("observe"), "set_text": action("input")});
    let document =
        aad_plugin::manifest::document("desktop.fixture", actions.as_object().unwrap().clone());
    let driver = Arc::new(Driver(
        aad_plugin::manifest::parse(&document).unwrap(),
        AtomicUsize::new(0),
    ));
    let provider = |execution| {
        native::workflow_provider(driver.clone() as Arc<dyn aad_runtime::Provider>, execution)
    };
    let held = provider(Some(Execution::Background));
    assert!(held
        .invoke("desktop.fixture.watch@1", json!({}), None)
        .is_ok());
    let error = held
        .invoke("desktop.fixture.set_text@1", json!({}), None)
        .unwrap_err();
    assert_eq!(error.code, "CONTROL.BACKGROUND_UNAVAILABLE");
    assert_eq!(driver.1.load(Ordering::SeqCst), 1);
    assert!(provider(None)
        .invoke("desktop.fixture.set_text@1", json!({}), None)
        .is_ok());
}
