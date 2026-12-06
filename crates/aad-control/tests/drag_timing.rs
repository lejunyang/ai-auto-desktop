//! Human-like drag timing at the control boundary: request validation,
//! capability gating, and the exact action a provider receives.
use aad_control::*;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct Fake {
    acted: Mutex<Vec<Action>>,
}

impl Backend for Fake {
    fn name(&self) -> &str {
        "fixture"
    }
    fn capabilities(&self) -> Vec<String> {
        vec!["drag".into()]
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
        Ok(json!({"truncated": false, "nodes": [
            {"node_id": "n1", "role": "button", "name": "Save", "actions": ["click", "drag"]},
            {"node_id": "n4", "role": "list", "name": "Done", "actions": ["drag"]}
        ]}))
    }
    fn act(&self, _: &Value, _: &Value, action: &Action, context: &Context) -> Result<Value> {
        context.commit()?;
        self.acted.lock().unwrap().push(action.clone());
        Ok(json!({"ok": true}))
    }
}

/// The same provider, but it advertises human-like drags.
struct Timed(Arc<Fake>);

impl Backend for Timed {
    fn name(&self) -> &str {
        self.0.name()
    }
    fn capabilities(&self) -> Vec<String> {
        self.0.capabilities()
    }
    fn resources(&self, deadline: Duration) -> Result<Vec<BackendResource>> {
        self.0.resources(deadline)
    }
    fn observe(&self, selector: &Value, max: usize, deadline: Duration) -> Result<Value> {
        self.0.observe(selector, max, deadline)
    }
    fn check_drag_timing(&self, _: &Value, _: &Action) -> Result<()> {
        Ok(())
    }
    fn act(
        &self,
        resource: &Value,
        snapshot: &Value,
        action: &Action,
        context: &Context,
    ) -> Result<Value> {
        self.0.act(resource, snapshot, action, context)
    }
}

fn session(supported: bool) -> (Session, Arc<Fake>) {
    let fake = Arc::new(Fake {
        acted: Mutex::new(Vec::new()),
    });
    let backend: Arc<dyn Backend> = if supported {
        Arc::new(Timed(fake.clone()))
    } else {
        fake.clone()
    };
    (
        Session::new(
            vec![backend],
            Policy {
                allow_input: true,
                ..Default::default()
            },
        ),
        fake,
    )
}

fn call(session: &Session, operation: Operation) -> Response {
    session.execute(&Request::new(Some(session.id().into()), operation))
}

fn observe(session: &Session) -> Value {
    assert!(call(session, Operation::Targets { provider: None })
        .error
        .is_none());
    call(
        session,
        Operation::Observe {
            resource_id: "fixture:window".into(),
            max_nodes: 100,
            view: View::default(),
        },
    )
    .data
    .unwrap()
}

fn target(observation: &Value, node: &str) -> Target {
    let nodes = observation["nodes"].as_array().unwrap();
    let node = nodes.iter().find(|n| n["node_id"] == node).unwrap();
    serde_json::from_value(node["target"].clone()).unwrap()
}

fn code(response: &Response) -> String {
    response.error.as_ref().unwrap()["code"]
        .as_str()
        .unwrap()
        .into()
}

fn act(session: &Session, source: Target, action: Value) -> Response {
    call(
        session,
        Operation::Act {
            target: source,
            action: serde_json::from_value(action).unwrap(),
            verify: None,
        },
    )
}

fn drag(to: Target) -> Value {
    json!({
        "type": "drag", "to": to,
        "fraction": {"fx": 0.2, "fy": 0.2},
        "to_fraction": {"fx": 0.8, "fy": 0.8},
        "input_timing": {"speed": 1.5, "seed": 7},
    })
}

#[test]
fn drag_timing_round_trips_to_a_supporting_provider() {
    let (session, backend) = session(true);
    let observation = observe(&session);
    let source = target(&observation, "n1");
    let to = target(&observation, "n4");
    let response = act(&session, source, drag(to));
    assert!(response.error.is_none(), "{response:?}");
    let acted = backend.acted.lock().unwrap();
    let [Action::Drag { input_timing, .. }] = acted.as_slice() else {
        panic!("expected one drag, got {acted:?}");
    };
    let timing = input_timing.as_ref().expect("timing was preserved");
    assert_eq!(timing.seed, Some(7));
    assert_eq!(timing.speed, Some(1.5));
    drop(acted);
    // The same request survives a serialize/deserialize round trip.
    let action = Action::Drag {
        to: target(&observation, "n4"),
        button: None,
        fraction: Some(Fraction { fx: 0.2, fy: 0.2 }),
        to_fraction: Some(Fraction { fx: 0.8, fy: 0.8 }),
        modifiers: Vec::new(),
        hold_ms: None,
        path: Vec::new(),
        input_timing: Some(ClickTiming {
            seed: Some(7),
            speed: Some(1.5),
        }),
    };
    let encoded = serde_json::to_value(&action).unwrap();
    assert_eq!(encoded["input_timing"], json!({"seed": 7, "speed": 1.5}));
    assert_eq!(
        serde_json::from_value::<Action>(encoded).unwrap().name(),
        "drag"
    );
}

#[test]
fn drag_timing_is_refused_before_input_by_default_providers() {
    let (session, backend) = session(false);
    let observation = observe(&session);
    let response = act(
        &session,
        target(&observation, "n1"),
        drag(target(&observation, "n4")),
    );
    assert_eq!(code(&response), "CONTROL.ACTION_UNSUPPORTED");
    assert!(backend.acted.lock().unwrap().is_empty());
}

#[test]
fn drag_timing_rejects_out_of_range_and_conflicting_shapes() {
    let (session, backend) = session(true);
    let observation = observe(&session);
    let source = target(&observation, "n1");
    let to = target(&observation, "n4");
    let with = |field: &str, value: Value| {
        let mut action = drag(to.clone());
        action[field] = value;
        action
    };
    // A seed outside u32 and an unknown timing field are rejected while the
    // request is parsed, before any capability check or input.
    for action in [
        with("input_timing", json!({"seed": 4294967296u64})),
        with("input_timing", json!({"speed": 1.0, "extra": true})),
    ] {
        assert!(serde_json::from_value::<Action>(action).is_err());
    }
    for action in [
        with("input_timing", json!({"speed": 2.5})),
        with("input_timing", json!({"speed": 0.4})),
        with(
            "path",
            json!([{"target": target(&observation, "n4"), "fraction": {"fx": 0.5, "fy": 0.5}}]),
        ),
        with("button", json!("right")),
        with("modifiers", json!(["ctrl"])),
    ] {
        let response = act(&session, source.clone(), action);
        assert_eq!(code(&response), "CONTROL.INVALID_REQUEST", "{response:?}");
    }
    assert!(backend.acted.lock().unwrap().is_empty());
}
