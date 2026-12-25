//! What a session promises about background execution, whatever the backend.
use aad_control::background::{Channel, Execution, Reason};
use aad_control::*;
use aad_platform::interference::Sample;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

const PROCESS: u32 = 77;

/// Knows how to invoke in the background and nothing else.
#[derive(Default)]
struct Fake(AtomicUsize);
impl Backend for Fake {
    fn name(&self) -> &str {
        "fixture"
    }
    fn capabilities(&self) -> Vec<String> {
        vec!["click".into(), "invoke".into()]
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
            Action::Invoke {} => Ok(Channel::Accessibility),
            _ => Err(Reason::SharedInput),
        }
    }
    fn process_id(&self, _: &Value, _: &Value) -> Option<u32> {
        Some(PROCESS)
    }
    fn act(&self, _: &Value, _: &Value, _: &Action, context: &Context) -> Result<Value> {
        context.commit()?;
        self.0.fetch_add(1, Ordering::SeqCst);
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
        "method": "act", "action": {"type": kind},
        "target": observed.data.unwrap()["nodes"][0]["target"],
    }))
    .unwrap();
    call(operation, execution)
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
    assert_eq!(error["details"]["background_actions"], json!(["invoke"]));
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
