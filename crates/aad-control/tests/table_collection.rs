//! Interrupt one traversal at a known boundary. The provider's counters are
//! independent of the collection receipt and reveal a replay or a late probe.
use aad_control::*;
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering::SeqCst},
    Arc,
};
use std::time::Duration;

#[derive(Clone, Copy)]
enum Stop {
    Queue,
    Observe,
    Dispatch,
    Wait,
    NextRead,
    Duplicate,
}

struct Grid {
    stop: Stop,
    token: aad_runtime::CancellationToken,
    observations: AtomicUsize,
    wheels: AtomicUsize,
}
impl Backend for Grid {
    fn name(&self) -> &str {
        browser::PROVIDER
    }
    fn capabilities(&self) -> Vec<String> {
        vec!["scroll".into()]
    }
    fn resources(&self, _: Duration) -> Result<Vec<BackendResource>> {
        Ok(vec![BackendResource {
            resource: Resource {
                resource_id: "grid".into(),
                provider: self.name().into(),
                kind: "page".into(),
                name: "test".into(),
                capabilities: self.capabilities(),
                metadata: json!({}),
            },
            selector: json!({}),
        }])
    }
    fn observe(&self, _: &Value, _: usize, _: Duration) -> Result<Value> {
        if self.observations.fetch_add(1, SeqCst) > 0 && matches!(self.stop, Stop::Wait) {
            self.token.cancel();
        }
        if matches!(self.stop, Stop::Observe) {
            return Err(error("CONTROL.TIMEOUT", "renderer did not reply"));
        }
        let visibility = if matches!(self.stop, Stop::Duplicate) {
            "private-state"
        } else {
            "hidden"
        };
        Ok(
            json!({"visibility_state":visibility,"metadata":{"main_frame":true,"url":"private-url"},
            "nodes":[{"node_id":"grid","role":"grid"},{"node_id":"box","role":"region"},
                {"node_id":"field","role":"textbox","name":"private-field","states":{"protected":true}}],
            "truncated":false}),
        )
    }
    fn table_content(&self, _: &Value, _: &str, _: Option<&str>, _: Duration) -> Result<Value> {
        if self.wheels.load(SeqCst) > 0 {
            return Err(error("CONTROL.TIMEOUT", "table read timed out"));
        }
        let mut rows = vec![json!(["ID"]), json!(["private-row"])];
        if matches!(self.stop, Stop::Duplicate) {
            rows.push(rows[1].clone());
        }
        Ok(
            json!({"tables":[{"node_id":"grid","simple_header":true,"declared_data_rows":500,
            "rows":rows,"truncation_reasons":["rows_not_rendered"]}],
            "viewport":{"at_top":true,"offset":0,"at_bottom":false,"other":"private-value"}}),
        )
    }
    fn act(&self, _: &Value, _: &Value, action: &Action, context: &Context) -> Result<Value> {
        assert!(matches!(action, Action::Scroll { .. }));
        context.commit()?;
        self.wheels.fetch_add(1, SeqCst);
        match self.stop {
            Stop::Dispatch => {
                Err(error("CONTROL.TIMEOUT", "no acknowledgement").with_effect("unknown"))
            }
            _ => Ok(json!({"submitted":true})),
        }
    }
}

fn fixture(stop: Stop) -> (Arc<Grid>, Session) {
    let grid = Arc::new(Grid {
        stop,
        token: aad_runtime::CancellationToken::new(),
        observations: AtomicUsize::new(0),
        wheels: AtomicUsize::new(0),
    });
    let session = Session::new(
        vec![grid.clone()],
        Policy {
            allow_input: true,
            ..Policy::default()
        },
    );
    (grid, session)
}

fn spec() -> Value {
    json!({"table":{"role":"grid"},"columns":["ID"],"row_key":"ID",
        "traversal":{"mode":"virtual_scroll","container":{"role":"region"}}})
}

fn collect() -> Operation {
    Operation::CollectTable {
        resource_id: "grid".into(),
        spec: serde_json::from_value(spec()).unwrap(),
    }
}

fn interrupt(stop: Stop, observations: usize, wheels: usize) -> Value {
    let (grid, session) = fixture(stop);
    let invoke = |operation| {
        session.execute_cancellable(
            &Request::new(Some(session.id().into()), operation),
            grid.token.clone(),
        )
    };
    assert!(invoke(Operation::Targets { provider: None }).data.is_some());
    if matches!(stop, Stop::Queue) {
        grid.token.cancel();
    }
    let response = invoke(collect());
    assert_eq!(grid.wheels.load(SeqCst), wheels);
    assert_eq!(grid.observations.load(SeqCst), observations);
    assert!(response.data.is_none());
    assert_eq!(
        response.effect,
        if wheels == 0 {
            "not_applied"
        } else {
            "unknown"
        }
    );
    let error = response.error.unwrap();
    assert!(!error.to_string().contains("private-"));
    let progress = &error["details"]["collection"];
    assert_eq!(progress["complete"], false, "{error}");
    assert_eq!(progress["timeout_ms"], 10_000);
    assert!(progress["elapsed_ms"].is_u64());
    assert_eq!(progress["actions"], error["details"]["completed_actions"]);
    assert_eq!(
        error["code"],
        match stop {
            Stop::Duplicate => "CONTROL.TABLE_KEY",
            Stop::Queue | Stop::Wait => "CONTROL.CANCELLED",
            _ => "CONTROL.TIMEOUT",
        }
    );
    progress.clone()
}

#[test]
fn a_queued_collection_returns_without_waiting_for_the_active_operation() {
    let (grid, session) = fixture(Stop::Observe);
    let gate = Arc::new(std::sync::Mutex::new(()));
    let session = Arc::new(session.with_gate(gate.clone()));
    let held = gate.lock().unwrap();
    for cancelled in [false, true] {
        let mut request = Request::new(Some(session.id().into()), collect());
        request.timeout_ms = if cancelled { 120_000 } else { 20 };
        let token = aad_runtime::CancellationToken::new();
        let (send, recv) = std::sync::mpsc::channel();
        let worker = session.clone();
        let stop = token.clone();
        std::thread::spawn(move || {
            let _ = send.send(worker.execute_cancellable(&request, stop));
        });
        if cancelled {
            token.cancel();
        }
        let reply = recv.recv_timeout(Duration::from_secs(1)).unwrap();
        let error = reply.error.unwrap();
        assert_eq!(reply.effect, "not_applied");
        assert_eq!(
            error["code"],
            if cancelled {
                "CONTROL.CANCELLED"
            } else {
                "CONTROL.TIMEOUT"
            }
        );
        assert_eq!(error["details"]["collection"]["failed_stage"], "queue");
        assert_eq!(error["details"]["collection"]["actions"], 0);
    }
    drop(held);
    assert_eq!(grid.observations.load(SeqCst), 0);
}

#[test]
fn only_collection_accepts_a_longer_timeout_and_session_expiry_still_wins() {
    let (grid, session) = fixture(Stop::Observe);
    let session = session
        .with_limits(Duration::from_secs(40), Duration::from_secs(10), 10)
        .unwrap();
    let request = |operation, timeout_ms| {
        let mut request = Request::new(Some(session.id().into()), operation);
        request.timeout_ms = timeout_ms;
        session.execute(&request)
    };
    let targets = || Operation::Targets { provider: None };
    assert!(request(targets(), 30_000).error.is_none());
    for (operation, ms) in [(targets(), 30_001), (collect(), 0), (collect(), 120_001)] {
        assert_eq!(
            request(operation, ms).error.unwrap()["code"],
            "CONTROL.INVALID_REQUEST"
        );
    }
    assert_eq!(grid.observations.load(SeqCst), 0);
    let error = request(collect(), 120_000).error.unwrap();
    assert_eq!(error["code"], "CONTROL.TIMEOUT", "{error}");
    let actual = error["details"]["collection"]["timeout_ms"]
        .as_u64()
        .unwrap();
    assert!((30_001..=40_000).contains(&actual));
    assert_eq!(grid.observations.load(SeqCst), 1);
}

#[test]
fn workflow_timeout_errors_keep_the_binding_without_echoing_the_input() {
    use aad_runtime::Provider;
    let (grid, session) = fixture(Stop::Observe);
    let provider = steps::StepProvider::new(Arc::new(session));
    for value in [
        json!("private-value"),
        json!(0),
        json!(120_001),
        json!(-5),
        json!(1.5),
        Value::Null,
    ] {
        let mut args = spec();
        args["app"] = json!({"provider":browser::PROVIDER});
        args["timeout_ms"] = value;
        let failure = provider
            .invoke("control.session.collect_table@1", args, None)
            .unwrap_err();
        assert_eq!(failure.code, "STEP.INVALID");
        assert_eq!(
            failure.details.get("input_argument"),
            Some(&json!("timeout_ms"))
        );
        assert!(failure.message.contains("timeout_ms"));
        assert!(!failure.to_json().to_string().contains("private-value"));
    }
    assert_eq!(grid.observations.load(SeqCst), 0);
}

#[test]
fn explicit_timeout_preserves_other_collection_input_bindings() {
    use aad_runtime::Provider;
    let (_, session) = fixture(Stop::Observe);
    let provider = steps::StepProvider::new(Arc::new(session));
    for (field, value) in [
        ("max_pages", json!("private-value")),
        ("columns", json!("private-value")),
        ("traversal", json!("private-value")),
        ("traversal", json!({"mode":"private-value"})),
        ("app", json!({"private-value":"extra"})),
        ("table", json!({"private-value":"extra"})),
    ] {
        let mut args = spec();
        args["app"] = json!({"provider":browser::PROVIDER});
        args["timeout_ms"] = json!(45_000);
        args[field] = value;
        let failure = provider
            .invoke("control.session.collect_table@1", args, None)
            .unwrap_err();
        assert_eq!(failure.code, "STEP.INVALID");
        assert_eq!(failure.details.get("input_argument"), Some(&json!(field)));
        assert!(!failure.to_json().to_string().contains("private-value"));
    }
    let mut args = spec();
    args["app"] = json!({"provider":browser::PROVIDER});
    args["extra"] = json!("private-value");
    let failure = provider
        .invoke("control.session.collect_table@1", args, None)
        .unwrap_err();
    assert_eq!(
        failure.message,
        "invalid table collection: unknown field `extra`"
    );
    assert!(!failure.details.contains_key("input_argument"));
}

#[test]
fn sensitive_table_bindings_keep_guidance_without_entering_the_journal() {
    let (grid, session) = fixture(Stop::Observe);
    let provider = Arc::new(steps::StepProvider::new(Arc::new(session)));
    for (field, kind, placeholder) in [
        ("timeout_ms", "integer", json!(0)),
        ("max_pages", "integer", json!(0)),
        ("columns", "array", json!(["<secret>"])),
        ("traversal", "object", json!({})),
    ] {
        let mut args = spec();
        args["app"] = json!({"provider":browser::PROVIDER});
        args["timeout_ms"] = json!(45_000);
        args[field] = json!("${{ inputs.limit }}");
        let raw = json!({
            "apiVersion":"ai-auto-desktop.dev/v1alpha1","kind":"Workflow",
            "metadata":{"name":"ledger","version":"0.1.0"},
            "requires":{"capabilities":[{"name":"control.session","version":">=0.1.0"}],"permissions":["desktop.observe","desktop.input"]},
            "budgets":{"max_duration":"1m","max_executed_steps":1},
            "inputs":{"limit":{"schema":{"type":kind},"sensitive":true,"required":true}},
            "steps":[{"id":"collect","type":"action","uses":"control.session.collect_table@1",
                "effect":{"class":"non_idempotent"},"risk":{"category":"modify","level":"high"},"with":args}]
        });
        let descriptor = aad_core::compile_descriptor(raw, None).unwrap();
        let mut providers = aad_runtime::ProviderRegistry::new();
        providers.insert(provider.clone());
        let result = aad_runtime::run(
            &descriptor,
            aad_runtime::RunOptions::default()
                .with_providers(providers)
                .with_granted_permissions(["desktop.observe", "desktop.input"])
                .with_inputs(serde_json::Map::from_iter([(
                    "limit".into(),
                    json!("private-value"),
                )])),
        );
        let error = result.error.unwrap();
        assert_eq!(error.code, "STEP.INVALID");
        assert!(!result.events.is_empty());
        assert!(
            !result
                .events
                .iter()
                .any(|event| event.to_json().to_string().contains("private-value")),
            "journal echoed {field}"
        );
        assert!(
            !error.to_json().to_string().contains("private-value"),
            "error echoed {field}"
        );
        assert_eq!(error.details["input"], "limit");
        assert_eq!(
            error.details["inputs_template"],
            json!({"limit":placeholder})
        );
    }
    assert_eq!(grid.observations.load(SeqCst), 0);
}

#[test]
fn workflow_collection_respects_the_step_and_explicit_collection_limits() {
    use aad_runtime::Provider;
    let (grid, session) = fixture(Stop::Observe);
    let provider = steps::StepProvider::new(Arc::new(session));
    let run = |ms: Option<u64>, outer| {
        let mut args = spec();
        args["app"] = json!({"provider":browser::PROVIDER});
        if let Some(ms) = ms {
            args["timeout_ms"] = json!(ms);
        }
        provider
            .invoke(
                "control.session.collect_table@1",
                args,
                Some(Duration::from_secs(outer)),
            )
            .unwrap_err()
    };
    for ms in [0, 120_001] {
        assert_eq!(run(Some(ms), 90).code, "STEP.INVALID");
    }
    assert_eq!(grid.observations.load(SeqCst), 0);
    for (ms, outer, limit) in [
        (None, 90, 30_000),
        (Some(45_000), 90, 45_000),
        (Some(120_000), 20, 20_000),
    ] {
        let failure = run(ms, outer);
        assert_eq!(failure.code, "CONTROL.TIMEOUT", "{failure:?}");
        let actual = failure.details["collection"]["timeout_ms"]
            .as_u64()
            .unwrap();
        assert!((limit - 1000..=limit).contains(&actual), "{actual}");
    }
}

#[test]
fn timeout_before_first_read_does_not_claim_an_empty_table() {
    let cancelled = interrupt(Stop::Queue, 0, 0);
    assert_eq!(cancelled["failed_stage"], "queue");
    assert_eq!(cancelled["stop_reason"], "cancelled");
    let receipt = interrupt(Stop::Observe, 1, 0);
    assert_eq!(receipt["failed_stage"], "observe");
    assert_eq!(receipt["records_verified"], false);
    assert_eq!(receipt["row_count"], 0);
    assert_eq!(receipt["pages"], 0);
    assert_eq!(receipt["actions"], 0);
    assert!(receipt["last_observation"].is_null());
}

#[test]
fn failed_merge_does_not_count_part_of_an_invalid_window() {
    let receipt = interrupt(Stop::Duplicate, 1, 0);
    assert_eq!(receipt["last_observation"]["visibility_state"], "unknown");
    assert_eq!(receipt["failed_stage"], "merge");
    assert_eq!(receipt["row_count"], 0);
    assert_eq!(receipt["pages"], 0);
}

#[test]
fn an_unacknowledged_wheel_is_not_counted_as_completed() {
    let receipt = interrupt(Stop::Dispatch, 1, 1);
    assert_eq!(receipt["failed_stage"], "dispatch");
    assert_eq!(receipt["actions"], 0);
    assert_eq!(receipt["unconfirmed_actions"], 1);
}

#[test]
fn preserve_the_last_verified_window_after_dispatch_without_exposing_cells() {
    for (stop, observations, stage, reason) in [
        (Stop::Wait, 2, "observe", "cancelled"),
        (Stop::NextRead, 2, "table_content", "timeout"),
    ] {
        let receipt = interrupt(stop, observations, 1);
        assert_eq!(receipt["failed_stage"], stage);
        assert_eq!(receipt["stop_reason"], reason);
        assert_eq!(receipt["records_verified"], true);
        assert_eq!(receipt["row_count"], 1);
        assert_eq!(receipt["expected_rows"], 500);
        assert_eq!(receipt["pages"], 1);
        assert_eq!(receipt["actions"], 1);
        assert_eq!(receipt["unconfirmed_actions"], 0);
        assert_eq!(receipt["last_observation"]["visibility_state"], "hidden");
        assert_eq!(receipt["last_observation"]["viewport"]["offset"], 0);
    }
}
