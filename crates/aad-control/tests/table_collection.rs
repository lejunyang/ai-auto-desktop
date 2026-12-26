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

fn interrupt(stop: Stop, observations: usize, wheels: usize) -> Value {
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
    let response = invoke(serde_json::from_value(json!({
        "method":"collect_table","resource_id":"grid","table":{"role":"grid"},
        "columns":["ID"],"row_key":"ID","traversal":{"mode":"virtual_scroll","container":{"role":"region"}}
    })).unwrap());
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
