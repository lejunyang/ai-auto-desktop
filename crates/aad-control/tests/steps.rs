//! Saved steps: application matching, replay through the session, compilation.
use aad_control::steps::{self, App, Check, Input, Step};
use aad_control::*;
use aad_runtime::Provider;
use serde_json::{json, Map, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Two windows of one editor and a browser page; a button appears once clicked.
struct Fake {
    acted: Mutex<Vec<Action>>,
    /// How many more observations show the "Saved" text twice, as an
    /// accessibility tree can while it changes.
    twins: Mutex<usize>,
    cancel_on_observe: Mutex<Option<aad_runtime::CancellationToken>>,
    partial_scroll: Mutex<bool>,
    fail_timing: Mutex<bool>,
}

fn resource(id: &str, name: &str, metadata: Value) -> BackendResource {
    BackendResource {
        resource: Resource {
            resource_id: id.into(),
            provider: "fixture".into(),
            kind: "desktop".into(),
            name: name.into(),
            capabilities: vec![
                "click".into(),
                "fill".into(),
                "drag".into(),
                "scroll".into(),
                "type_text".into(),
            ],
            metadata,
        },
        selector: json!({"id": id}),
    }
}
impl Backend for Fake {
    fn name(&self) -> &str {
        "fixture"
    }
    fn capabilities(&self) -> Vec<String> {
        vec![
            "click".into(),
            "fill".into(),
            "drag".into(),
            "scroll".into(),
            "type_text".into(),
        ]
    }
    fn check_input_timing(&self, _: InputTiming) -> Result<()> {
        Ok(())
    }
    fn resources(&self, _: Duration) -> Result<Vec<BackendResource>> {
        Ok(vec![
            resource(
                "fixture:a",
                "notes.txt - Editor",
                json!({"process_name": "Editor.exe"}),
            ),
            resource(
                "fixture:b",
                "todo.txt - Editor",
                json!({"process_name": "Editor.exe"}),
            ),
            resource(
                "fixture:c",
                "Calculator",
                json!({"process_name": "calc.exe"}),
            ),
        ])
    }
    fn observe(&self, _: &Value, _: usize, _: Duration) -> Result<Value> {
        if let Some(token) = self.cancel_on_observe.lock().unwrap().take() {
            token.cancel();
        }
        let clicked = !self.acted.lock().unwrap().is_empty();
        let mut nodes = vec![
            json!({"node_id": "n1", "role": "button", "name": "Save", "actions": ["click", "drag"]}),
            json!({"node_id": "n2", "role": "edit", "name": "Text", "value": "Sample", "actions": ["fill", "type_text"]}),
            json!({"node_id": "n3", "role": "list", "name": "Bin", "actions": ["drag", "scroll"]}),
            json!({"node_id": "n6", "role": "edit", "name": "Password", "value": "fixture-secret", "states": {"protected": true, "enabled": false}}),
            json!({"node_id": "n7", "role": "edit", "name": "Truncated", "value": "partial", "value_truncated": true}),
            json!({"node_id": "n8", "role": "edit", "name": "Oversized", "value": "x".repeat(4097)}),
        ];
        if clicked {
            nodes.push(json!({"node_id": "n4", "role": "text", "name": "Saved", "actions": []}));
            let mut twins = self.twins.lock().unwrap();
            if *twins > 0 {
                *twins -= 1;
                nodes
                    .push(json!({"node_id": "n5", "role": "text", "name": "Saved", "actions": []}));
            }
        }
        Ok(json!({"truncated": false, "nodes": nodes}))
    }
    fn act(&self, _: &Value, _: &Value, action: &Action, context: &Context) -> Result<Value> {
        context.commit()?;
        self.acted.lock().unwrap().push(action.clone());
        if let Action::Scroll {
            input_timing: Some(timing),
            notches,
            ..
        } = action
        {
            let receipt = json!({"seed":timing.seed.unwrap_or(123),"speed":timing.speed.unwrap_or(1.0),"planner_version":1});
            if *self.partial_scroll.lock().unwrap() {
                context.cancel();
                return Err(context.commit().unwrap_err().with_effect("unknown")
                    .with_detail("input_timing", receipt)
                    .with_detail("input_progress",json!({"unit":"wheel_detent","delivered":1,"total":notches.unwrap_or(3),"released":true})));
            }
            return Ok(json!({"input_timing":receipt,"input":{"input_progress":{
                "unit":"wheel_detent","delivered":notches.unwrap_or(3),"total":notches.unwrap_or(3),"released":true}}}));
        }
        if let Action::TypeText {
            input_timing: Some(InputTiming::Timed { seed, .. }),
            ..
        } = action
        {
            let receipt = json!({"schedule":"timed_typing_v1","planner_version":2,"seed":seed,"strokes":3,"delivered":3,"held_released":true});
            let progress = json!({"unit":"codepoint","total":3,"delivered":3,"released":true});
            if *self.fail_timing.lock().unwrap() {
                return Err(
                    aad_core::AutomationError::new("DRIVER.CANCELLED", "typing stopped")
                        .with_effect("applied")
                        .with_detail("input_timing", receipt)
                        .with_detail("input_progress", progress),
                );
            }
            return Ok(json!({"input_timing":receipt,"input":{"input_progress":progress}}));
        }
        Ok(json!({"ok": true}))
    }
    fn check_action_support(&self, _: &Value, _: &Action, _: bool) -> Result<()> {
        Ok(())
    }
}

fn session() -> (Arc<Session>, Arc<Fake>) {
    let backend = Arc::new(Fake {
        acted: Mutex::new(Vec::new()),
        twins: Mutex::new(0),
        cancel_on_observe: Mutex::default(),
        partial_scroll: Mutex::new(false),
        fail_timing: Mutex::new(false),
    });
    let session = Session::new(
        vec![backend.clone()],
        Policy {
            allow_input: true,
            ..Default::default()
        },
    );
    (Arc::new(session), backend)
}

fn named(role: &str, name: &str) -> Locator {
    Locator {
        role: Some(role.into()),
        name: Some(name.into()),
        ..Default::default()
    }
}

fn app(title: Option<&str>) -> App {
    App {
        process: Some("editor.exe".into()),
        title: title.map(str::to_string),
        ..Default::default()
    }
}

#[test]
fn cancelling_after_observation_stops_a_saved_click_before_dispatch() {
    let (session, backend) = session();
    let token = aad_runtime::CancellationToken::new();
    *backend.cancel_on_observe.lock().unwrap() = Some(token.clone());
    let timings = Arc::new(steps::StepTimings::default());
    let provider = steps::StepProvider::new(session).with_timings(timings.clone());
    let failure = provider
        .invoke_cancellable(
            "act",
            json!({"step":{
                "id":"save","app":{"title":"notes.txt"},"locator":{"name":"Save"},
                "action":{"type":"click"}
            }}),
            Some(Duration::from_secs(2)),
            &token,
        )
        .unwrap_err();
    assert!(failure.code.ends_with(".CANCELLED"), "{failure:?}");
    assert_eq!(failure.effect, "not_applied");
    assert!(backend.acted.lock().unwrap().is_empty());
    let totals = timings.snapshot();
    assert_eq!(totals["targets"]["calls"], 1);
    assert_eq!(totals["observe"]["calls"], 1);
    assert_eq!(totals["act"]["calls"], 0);
}

#[test]
fn saved_timed_scroll_relocates_and_preserves_success_and_partial_receipts() {
    for partial in [false, true] {
        let (session, backend) = session();
        *backend.partial_scroll.lock().unwrap() = partial;
        let timings = Arc::new(steps::StepTimings::default());
        let provider = steps::StepProvider::new(session).with_timings(timings.clone());
        let action = json!({"type":"scroll","direction":"left","notches":5,
            "fraction":{"fx":0.25,"fy":0.75},"input_timing":{"seed":42,"speed":2.0}});
        let result = provider.invoke("act", json!({"step":{
            "id":"wheel","app":{"title":"notes.txt"},"locator":{"role":"list","name":"Bin"},"action":action
        }}), Some(Duration::from_secs(2)));
        if partial {
            let error = result.unwrap_err();
            assert!(error.code.ends_with(".CANCELLED"));
            assert_eq!(error.effect, "unknown");
            assert_eq!(error.details["input_progress"]["delivered"], 1);
        } else {
            assert!(result.is_ok(), "{result:?}");
        }
        let receipts = timings.input_timing_receipts();
        assert_eq!(receipts["wheel"]["input_timing"]["seed"], 42);
        assert_eq!(receipts["wheel"]["input_timing"]["speed"], 2.0);
        assert_eq!(
            receipts["wheel"]["input_progress"]["delivered"],
            if partial { 1 } else { 5 }
        );
        assert_eq!(
            serde_json::to_value(&backend.acted.lock().unwrap()[0]).unwrap(),
            action
        );
        assert_eq!(timings.snapshot()["observe"]["calls"], 1);
    }
}

#[test]
fn cancelled_saved_timed_scroll_stops_before_the_current_action() {
    let (session, backend) = session();
    let token = aad_runtime::CancellationToken::new();
    *backend.cancel_on_observe.lock().unwrap() = Some(token.clone());
    let provider = steps::StepProvider::new(session);
    let error = provider
        .invoke_cancellable(
            "act",
            json!({"step":{
                "id":"wheel","app":{"title":"notes.txt"},"locator":{"name":"Bin"},
                "action":{"type":"scroll","direction":"down","input_timing":{"seed":42}}
            }}),
            Some(Duration::from_secs(2)),
            &token,
        )
        .unwrap_err();
    assert!(error.code.ends_with(".CANCELLED"));
    assert_eq!(error.effect, "not_applied");
    assert!(backend.acted.lock().unwrap().is_empty());
}

#[test]
fn timed_typing_receipts_survive_immediate_saved_recipe_and_failed_steps() {
    let (session, backend) = session();
    let step = act(
        "type",
        Some("notes"),
        named("edit", "Text"),
        json!({"type":"type_text","text":"abc","mode":"keys","input_timing":{"seed":18,"speed":1}}),
    );
    let immediate = steps::perform(&session, &step, &Map::new(), Duration::from_secs(5)).unwrap();
    assert_eq!(
        immediate["result"]["backend_result"]["input_timing"]["seed"],
        18
    );
    let timings = Arc::new(steps::StepTimings::default());
    let provider = Arc::new(steps::StepProvider::new(session).with_timings(timings.clone()));
    provider
        .invoke("act", json!({"step":step}), Some(Duration::from_secs(5)))
        .unwrap();
    assert_eq!(
        timings.input_timing_receipts()["type"]["input_timing"]["planner_version"],
        2
    );
    let recording = steps::recording("timed", std::slice::from_ref(&step));
    let restored = steps::steps_of(&recording).unwrap();
    assert_eq!(restored[0].action, step.action);
    let mut raw = steps::workflow("timed", &restored).unwrap();
    raw["budgets"]["max_executed_steps"] = json!(2);
    raw["variables"] = json!({"label":{"schema":{"type":"string"},"mutable":true,"initial":""}});
    raw["steps"].as_array_mut().unwrap().insert(
        0,
        json!({"id":"prepare","type":"set","assign":{"vars.label":"ready"}}),
    );
    let descriptor = aad_core::compile_descriptor(raw, None).unwrap();
    let mut providers = aad_runtime::ProviderRegistry::new();
    providers.insert(provider.clone());
    let result = aad_runtime::run(
        &descriptor,
        aad_runtime::RunOptions::default()
            .with_providers(providers)
            .with_granted_permissions(["desktop.input", "desktop.observe"]),
    );
    assert_eq!(result.status.as_str(), "succeeded", "{:?}", result.error);
    assert_eq!(
        timings.input_timing_receipts()["type"]["input_timing"]["seed"],
        18
    );
    *backend.fail_timing.lock().unwrap() = true;
    let failed = provider
        .invoke("act", json!({"step":step}), Some(Duration::from_secs(5)))
        .unwrap_err();
    assert_eq!(failed.effect, "applied");
    assert_eq!(failed.details["input_timing"]["held_released"], true);
    assert_eq!(
        timings.input_timing_receipts()["type"]["input_progress"]["delivered"],
        3
    );
}

#[test]
fn a_running_workflow_passes_its_cancel_signal_to_the_current_step() {
    let (session, backend) = session();
    let token = aad_runtime::CancellationToken::new();
    *backend.cancel_on_observe.lock().unwrap() = Some(token.clone());
    let click = act(
        "save",
        Some("notes"),
        named("button", "Save"),
        json!({"type":"click"}),
    );
    let descriptor =
        aad_core::compile_descriptor(steps::workflow("cancel-save", &[click]).unwrap(), None)
            .unwrap();
    let mut providers = aad_runtime::ProviderRegistry::new();
    providers.insert(Arc::new(steps::StepProvider::new(session)));
    let options = aad_runtime::RunOptions {
        cancel: token.shared_flag(),
        ..Default::default()
    }
    .with_providers(providers)
    .with_granted_permissions(["desktop.input", "desktop.observe"]);
    let result = aad_runtime::engine::run(&descriptor, options);
    assert_eq!(result.status.as_str(), "cancelled", "{:?}", result.error);
    assert_eq!(result.error.unwrap().effect, "not_applied");
    assert!(backend.acted.lock().unwrap().is_empty());
}

#[test]
fn reads_named_fields_in_a_read_only_session() {
    let (_, backend) = session();
    let session = Session::new(vec![backend], Policy::default());
    let request = |op| session.execute(&Request::new(Some(session.id().into()), op));
    request(Operation::Targets { provider: None });
    let read = |fields: Value| {
        request(
            serde_json::from_value(json!({
                "method":"read_fields","resource_id":"fixture:a","fields":fields
            }))
            .unwrap(),
        )
    };
    let field = |alias: &str, name: &str, property: &str| {
        json!({
            "as": alias,
            "locator": {"name": name},
            "property": property,
        })
    };
    let label = field("label", "Save", "name");
    let absent = field("saved", "Saved", "present");
    assert_eq!(
        read(json!([label, absent])).data.unwrap(),
        json!({"values":{"label":"Save","saved":false}})
    );
    for fields in [json!([]), json!(vec![label.clone(); 33])] {
        let error = read(fields).error.unwrap();
        assert_eq!(error["code"], "CONTROL.INVALID_REQUEST");
        assert_eq!(error["details"], json!({}));
    }
    for (fields, alias) in [
        (json!([label, label]), "label"),
        (json!([field("Bad", "Save", "name")]), "Bad"),
        (
            json!([{"as":"empty","locator":{},"property":"value"}]),
            "empty",
        ),
    ] {
        let error = read(fields).error.unwrap();
        assert_eq!(error["code"], "CONTROL.INVALID_REQUEST");
        assert_eq!(error["details"]["field"], alias);
    }

    for (alias, name, code) in [
        ("missing", "Missing", "CONTROL.NOT_FOUND"),
        ("pin", "Password", "POLICY.DENIED"),
        ("partial", "Truncated", "CONTROL.FIELD_TOO_LARGE"),
        ("long", "Oversized", "CONTROL.FIELD_TOO_LARGE"),
    ] {
        let reply = read(json!([label, field(alias, name, "value")]));
        assert!(reply.data.is_none());
        let error = reply.error.unwrap();
        assert_eq!(error["code"], code);
        assert_eq!(error["details"]["field"], alias);
        assert!(!error.to_string().contains("fixture-secret"));
    }
    for (name, available) in [
        ("Save", json!(["name", "present"])),
        ("Text", json!(["name", "value", "present"])),
        ("Password", json!(["name", "present", "enabled"])),
        ("Truncated", json!(["name", "present"])),
        ("Oversized", json!(["name", "present"])),
    ] {
        let reply = read(json!([label, field("price", name, "checked")]));
        assert!(reply.data.is_none());
        let error = reply.error.unwrap();
        assert_eq!(error["code"], "CONTROL.FIELD_UNAVAILABLE");
        assert_eq!(error["message"], "field price does not expose Checked");
        assert_eq!(
            error["details"],
            json!({"field":"price","property":"checked","available_properties":available})
        );
        assert!(!error.to_string().contains("fixture-secret"));
    }
}

#[test]
fn read_step_reports_the_field_that_did_not_match() {
    let (session, _) = session();
    let step: Step = serde_json::from_value(json!({
        "id":"receipt","app":{"provider":"fixture","title":"notes.txt"},
        "read":[{"as":"billed","locator":{"name":"Save"},"property":"name"}],
        "expect":{"billed":"expected"}
    }))
    .unwrap();
    let err = steps::perform(&session, &step, &Map::new(), Duration::from_secs(2)).unwrap_err();
    assert_eq!(err.code, "STEP.CHECK_FAILED", "{err:?}");
    assert_eq!(err.message, "field billed did not match the expected value");
}

#[test]
fn a_presence_wait_that_runs_out_names_the_condition_and_budget() {
    let (session, _) = session();
    let step: Step = serde_json::from_value(json!({
        "id":"wait_validation","app":{"provider":"fixture","title":"notes"},
        "read":[{"as":"validation_complete","locator":{"name":"Saved"},"property":"present"}],
        "expect":{"validation_complete":true},"within_ms":250
    }))
    .unwrap();
    let failure = steps::perform(&session, &step, &Map::new(), Duration::from_secs(5)).unwrap_err();
    assert_eq!(failure.code, "STEP.CHECK_FAILED");
    assert_eq!(
        failure.message,
        "wait_validation 等待「Saved」出现，250 毫秒内未满足"
    );
    let wait = &failure.details["wait"];
    assert_eq!(wait["reason"], "timeout");
    assert_eq!(wait["budget_ms"], 250);
    assert_eq!(wait["field"], "validation_complete");
    assert_eq!(wait["locator"], json!({"name": "Saved"}));
    assert_eq!(wait["property"], "present");
    assert_eq!(wait["expected"], true);

    // Without a budget this is one assertion, not a wait that ran out, so it
    // keeps its original diagnosis.
    let once: Step = serde_json::from_value(json!({
        "id":"assert_validation","app":{"provider":"fixture","title":"notes"},
        "read":[{"as":"validation_complete","locator":{"name":"Saved"},"property":"present"}],
        "expect":{"validation_complete":true}
    }))
    .unwrap();
    let failure = steps::perform(&session, &once, &Map::new(), Duration::from_secs(5)).unwrap_err();
    assert_eq!(failure.code, "STEP.CHECK_FAILED");
    assert_eq!(
        failure.message,
        "field validation_complete did not match the expected value"
    );
    assert!(failure.details.is_empty());
}

#[test]
fn read_steps_preserve_their_contract_when_saved() {
    let read: Step = serde_json::from_value(json!({
        "app":{"provider":"fixture"},"id":"receipt",
        "read":[{"as":"amount","locator":{"name":"Total"},"property":"value"}],
        "expect":{"amount":"20.00"}
    }))
    .unwrap();
    let saved = steps::recording("receipt", std::slice::from_ref(&read));
    assert!(saved["steps"][0].get("locator").is_none());
    assert_eq!(steps::steps_of(&saved).unwrap()[0], read);
    let document = steps::workflow("receipt", std::slice::from_ref(&read)).unwrap();
    assert_eq!(document["steps"][0]["effect"]["class"], "read_only");
    let mut duplicate = read.clone();
    duplicate.id = "again".into();
    assert!(steps::workflow("receipt", &[read.clone(), duplicate]).is_err());
    for extra in [
        json!({"action":{"type":"click"}}),
        json!({"expect":{"typo":true}}),
        json!({"within_ms":0}),
        json!({"expect":{"amount":[]}}),
        json!({"within_ms":5,"expect":null}),
    ] {
        let mut raw = serde_json::to_value(&read).unwrap();
        raw.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        assert!(serde_json::from_value::<Step>(raw)
            .unwrap()
            .validate()
            .is_err());
    }
}

fn act(id: &str, title: Option<&str>, locator: Locator, action: Value) -> Step {
    Step {
        id: id.into(),
        read: None,
        expect: None,
        within_ms: None,
        app: app(title),
        locator,
        action: Some(action),
        to: None,
        check: None,
        input: None,
        note: None,
        request_wait_candidates: Vec::new(),
    }
}

#[test]
fn saved_steps_and_compiled_workflows_refuse_secret_input() {
    let step = act(
        "password",
        None,
        Locator::default(),
        json!({"type":"secret_input","secret_ref":"password"}),
    );
    assert_eq!(step.validate().unwrap_err().code, "STEP.INVALID");
    assert_eq!(
        steps::workflow("login", &[step]).unwrap_err().code,
        "STEP.INVALID"
    );
}

fn targets(session: &Session) -> Vec<Value> {
    let response = session.execute(&Request::new(
        Some(session.id().into()),
        Operation::Targets { provider: None },
    ));
    response.data.unwrap()["resources"]
        .as_array()
        .unwrap()
        .clone()
}

#[test]
fn an_application_is_named_by_process_and_only_then_by_title() {
    let (session, _) = session();
    let all = targets(&session);
    let calculator = all.iter().find(|r| r["name"] == "Calculator").unwrap();
    let named = steps::describe(calculator, &all);
    assert_eq!(named.process.as_deref(), Some("calc.exe"));
    assert_eq!(named.title, None, "a unique process needs no title");
    let notes = all
        .iter()
        .find(|r| r["name"] == "notes.txt - Editor")
        .unwrap();
    let named = steps::describe(notes, &all);
    assert_eq!(named.title.as_deref(), Some("notes.txt - Editor"));
    assert_eq!(all.iter().filter(|r| steps::matches(&named, r)).count(), 1);
}

#[test]
fn a_step_replays_by_finding_its_window_and_element_again() {
    let (session, backend) = session();
    let ambiguous = act(
        "save",
        None,
        named("button", "Save"),
        json!({"type": "click"}),
    );
    let refused =
        steps::perform(&session, &ambiguous, &Map::new(), Duration::from_secs(5)).unwrap_err();
    assert_eq!(refused.code, "STEP.APP_AMBIGUOUS");
    assert!(backend.acted.lock().unwrap().is_empty());

    let step = act(
        "save",
        Some("notes"),
        named("button", "Save"),
        json!({"type": "click"}),
    );
    let done = steps::perform(&session, &step, &Map::new(), Duration::from_secs(5)).unwrap();
    assert_eq!(done["element"]["name"], "Save");
    assert!(
        done["element"].get("target").is_none(),
        "nothing session-bound leaves"
    );

    let mut drag = act(
        "move",
        Some("todo"),
        named("button", "Save"),
        json!({"type": "drag"}),
    );
    drag.to = Some(named("list", "Bin"));
    steps::perform(&session, &drag, &Map::new(), Duration::from_secs(5)).unwrap();
    let acted = backend.acted.lock().unwrap();
    assert!(matches!(acted.last(), Some(Action::Drag { .. })));
}

#[test]
fn an_input_supplies_text_that_is_never_stored() {
    let (session, backend) = session();
    let mut step = act(
        "secret",
        Some("notes"),
        named("edit", "Text"),
        json!({"type": "fill"}),
    );
    step.input = Some(Input {
        name: "password".into(),
        sensitive: true,
    });
    let missing = steps::perform(&session, &step, &Map::new(), Duration::from_secs(5));
    assert_eq!(missing.unwrap_err().code, "STEP.INVALID");
    let inputs = Map::from_iter([("password".to_string(), json!("hunter2"))]);
    steps::perform(&session, &step, &inputs, Duration::from_secs(5)).unwrap();
    assert!(matches!(
        backend.acted.lock().unwrap().last(),
        Some(Action::Fill { value }) if value == "hunter2"
    ));
    let workflow = steps::workflow("login", &[step]).unwrap();
    assert!(!workflow.to_string().contains("hunter2"));
    assert_eq!(workflow["inputs"]["password"]["sensitive"], true);
    assert_eq!(
        workflow["inputs"]["password"]["schema"],
        json!({"type":"string"})
    );
    assert_eq!(
        workflow["steps"][0]["with"]["inputs"]["password"],
        "${{ inputs.password }}"
    );
}

#[test]
fn a_saved_step_rejects_session_bound_path_anchors_before_replay() {
    let (session, backend) = session();
    let mut step = act(
        "path",
        Some("todo"),
        named("button", "Save"),
        json!({"type":"drag", "path":[{
            "target":{"session_id":"old","resource_id":"old","observation_id":"old","node_id":"n1"},
            "fraction":{"fx":0.5,"fy":0.5}
        }]}),
    );
    step.to = Some(named("list", "Bin"));
    assert_eq!(step.validate().unwrap_err().code, "STEP.INVALID");
    assert_eq!(
        steps::perform(&session, &step, &Map::new(), Duration::from_secs(5))
            .unwrap_err()
            .code,
        "STEP.INVALID"
    );
    assert!(backend.acted.lock().unwrap().is_empty());
    step.action = Some(json!({"type":"drag", "path":[]}));
    step.validate().unwrap();
}

#[test]
fn a_saved_drag_step_keeps_human_timing_and_still_rejects_session_bound_paths() {
    let (_session, backend) = session();
    let mut step = act(
        "human-drag",
        Some("todo"),
        named("button", "Save"),
        json!({
            "type":"drag",
            "fraction":{"fx":0.2,"fy":0.2},
            "to_fraction":{"fx":0.8,"fy":0.8},
            "input_timing":{"speed":1.5,"seed":9},
        }),
    );
    step.to = Some(named("list", "Bin"));
    step.validate().unwrap();
    // Both locators and the seed/speed survive a saved recording; no node
    // references or release coordinates are stored.
    let saved = steps::recording("human-drag", std::slice::from_ref(&step));
    let round = &steps::steps_of(&saved).unwrap()[0];
    assert_eq!(
        round.action.as_ref().unwrap()["input_timing"],
        json!({"speed":1.5,"seed":9})
    );
    assert_eq!(round.locator, step.locator);
    assert_eq!(round.to, step.to);
    // A path stays session-bound and is still refused in a saved step.
    step.action = Some(json!({
        "type":"drag",
        "path":[{
            "target":{"session_id":"old","resource_id":"old","observation_id":"old","node_id":"n1"},
            "fraction":{"fx":0.5,"fy":0.5}
        }],
        "input_timing":{"speed":1.5},
    }));
    assert_eq!(step.validate().unwrap_err().code, "STEP.INVALID");
    assert!(backend.acted.lock().unwrap().is_empty());
}

#[test]
fn a_check_waits_for_an_element_to_appear() {
    let (session, _) = session();
    let check = Step {
        read: None,
        expect: None,
        within_ms: None,
        id: "saved".into(),
        app: app(Some("notes")),
        locator: named("text", "Saved"),
        action: None,
        to: None,
        check: Some(Check {
            present: true,
            within_ms: 300,
        }),
        input: None,
        note: None,
        request_wait_candidates: Vec::new(),
    };
    let early = steps::perform(&session, &check, &Map::new(), Duration::from_secs(5));
    assert_eq!(early.unwrap_err().code, "STEP.CHECK_FAILED");
    let click = act(
        "save",
        Some("notes"),
        named("button", "Save"),
        json!({"type": "click"}),
    );
    steps::perform(&session, &click, &Map::new(), Duration::from_secs(5)).unwrap();
    assert_eq!(
        steps::perform(&session, &check, &Map::new(), Duration::from_secs(5)).unwrap()["present"],
        true
    );
}

#[test]
fn a_check_waits_out_a_moment_of_two_matches() {
    let (session, backend) = session();
    let click = act(
        "save",
        Some("notes"),
        named("button", "Save"),
        json!({"type": "click"}),
    );
    steps::perform(&session, &click, &Map::new(), Duration::from_secs(5)).unwrap();
    let check = |present: bool, within_ms: u64| Step {
        read: None,
        expect: None,
        within_ms: None,
        id: "saved".into(),
        app: app(Some("notes")),
        locator: named("text", "Saved"),
        action: None,
        to: None,
        check: Some(Check { present, within_ms }),
        input: None,
        note: None,
        request_wait_candidates: Vec::new(),
    };
    *backend.twins.lock().unwrap() = 2;
    let passed = steps::perform(
        &session,
        &check(true, 3_000),
        &Map::new(),
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(passed["present"], true);
    assert_eq!(*backend.twins.lock().unwrap(), 0);
    // Two that stay are reported as two, whether one or none was expected.
    *backend.twins.lock().unwrap() = usize::MAX;
    for present in [true, false] {
        let refused = steps::perform(
            &session,
            &check(present, 600),
            &Map::new(),
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert_eq!(refused.code, "CONTROL.AMBIGUOUS");
    }
}

#[test]
fn a_recorded_file_selection_requires_paths_from_the_run() {
    let (session, backend) = session();
    let mut step = act(
        "rec1",
        None,
        named("button", "Attachments"),
        json!({"type":"upload"}),
    );
    step.input = Some(Input {
        name: "rec1_files".into(),
        sensitive: false,
    });
    let recorded = steps::recording("attach", std::slice::from_ref(&step));
    let restored = steps::steps_of(&recorded).unwrap();
    let document = steps::workflow("attach", &restored).unwrap();
    assert_eq!(
        document["inputs"]["rec1_files"],
        json!({"schema":{"type":"array","items":{"type":"string"}},"sensitive":false,"required":true})
    );
    assert_eq!(
        document["steps"][0]["with"]["inputs"]["rec1_files"],
        "${{ inputs.rec1_files }}"
    );
    assert_eq!(
        document["steps"][0]["with"]["step"]["action"],
        json!({"type":"upload"})
    );
    for inputs in [
        json!({}),
        json!({"rec1_files":null}),
        json!({"rec1_files":"file.txt"}),
        json!({"rec1_files":[]}),
        json!({"rec1_files":[""]}),
        json!({"rec1_files":["ok", 2]}),
    ] {
        let error = steps::perform(
            &session,
            &step,
            inputs.as_object().unwrap(),
            Duration::from_secs(1),
        )
        .unwrap_err();
        assert_eq!(error.code, "STEP.INVALID");
        assert!(error.message.contains("rec1_files"));
        assert_eq!(error.details["input"], "rec1_files");
    }
    assert!(backend.acted.lock().unwrap().is_empty());
    let mut text = step.clone();
    text.id = "other".into();
    text.action = Some(json!({"type":"paste"}));
    assert!(steps::workflow("attach", &[step.clone(), text]).is_err());
    step.action = Some(json!({"type":"upload","files":["recorded.txt"]}));
    assert!(step.validate().is_err());
    step.input = None;
    step.validate().expect("legacy literal upload still works");
}

#[test]
fn invalid_text_input_guidance_names_the_bound_workflow_key() {
    let (session, backend) = session();
    let mut step = act("fill", None, named("edit", "Text"), json!({"type":"fill"}));
    step.input = Some(Input {
        name: "step_text".into(),
        sensitive: true,
    });
    let mut raw = steps::workflow("text", &[step]).unwrap();
    raw["inputs"] = json!({
        "password":{"schema":{"type":"string"},"sensitive":true,"default":"stored value"},
        "other":{"schema":{"type":"number"}}
    });
    raw["steps"][0]["with"]["inputs"]["step_text"] = json!("${{ inputs['password'] }}");
    let descriptor = aad_core::compile_descriptor(raw, None).unwrap();
    let mut providers = aad_runtime::ProviderRegistry::new();
    providers.insert(Arc::new(steps::StepProvider::new(session)));
    let result = aad_runtime::run(
        &descriptor,
        aad_runtime::RunOptions::default()
            .with_providers(providers)
            .with_granted_permissions(["desktop.observe", "desktop.input"])
            .with_inputs(Map::from_iter([(
                "password".into(),
                json!(["supplied value"]),
            )])),
    );
    let error = result.error.unwrap();
    assert_eq!(error.code, "STEP.INVALID");
    assert_eq!(error.message, "input step_text must be a string");
    assert_eq!(error.details["input"], "password");
    assert_eq!(
        error.details["inputs_template"],
        json!({"password":"<secret>"})
    );
    let rendered = error.to_json().to_string();
    assert!(!rendered.contains("stored value"));
    assert!(!rendered.contains("supplied value"));
    assert!(backend.acted.lock().unwrap().is_empty());
}

#[test]
fn only_confirmed_save_as_triggers_compile_and_destinations_are_runtime_only() {
    let row = |id, kind, trigger| {
        json!({"id":id,"kind":"action","action":{
            "kind":kind,"trigger":trigger,"trusted":true,"document_id":"doc","node_id":"button",
            "url":"https://example.test/export","control":{"role":"button","name":"Export"}
        }})
    };
    let rows = [
        row(1, "save_pending", "click"),
        row(2, "save_as", "enter"),
        row(3, "save_failed", "click"),
        row(4, "save_cancel", "click"),
    ]
    .map(|r| r.to_string())
    .join("\n");
    let batch = aad_control::recording::from_browser_steps(&rows, &mut 1).unwrap();
    assert_eq!(batch.steps.len(), 1);
    assert_eq!(batch.skipped.len(), 3);
    assert_eq!(batch.source_rows["rec1"], 2);
    let mut step = batch.steps[0].clone();
    let workflow = steps::workflow("export", std::slice::from_ref(&step)).unwrap();
    assert_eq!(
        workflow["inputs"]["rec1_destination"]["schema"],
        json!({"type":"string"})
    );
    assert_eq!(
        workflow["steps"][0]["with"]["step"]["action"],
        json!({"type":"save_as","trigger":"enter"})
    );
    for action in [
        json!({"type":"save_as","trigger":"enter","destination":"recorded.txt"}),
        json!({"type":"save_as","trigger":"enter","allow_save_dir":"/tmp"}),
        json!({"type":"save_as","trigger":"double_click"}),
    ] {
        step.action = Some(action);
        assert!(step.validate().is_err());
    }
    step.action = Some(json!({"type":"save_as","trigger":"click"}));
    step.input = None;
    assert!(step.validate().is_err());
}

#[test]
fn malformed_steps_are_refused_before_any_desktop_call() {
    let base = act(
        "ok",
        Some("notes"),
        named("button", "Save"),
        json!({"type": "click"}),
    );
    let mut cases = Vec::new();
    let mut bad = base.clone();
    bad.id = "two__parts".into();
    cases.push(bad);
    let mut bad = base.clone();
    bad.action = Some(json!({"type": "teleport"}));
    cases.push(bad);
    let mut bad = base.clone();
    bad.action = Some(json!({"type": "drag"}));
    cases.push(bad);
    let mut bad = base.clone();
    bad.app = App::default();
    cases.push(bad);
    let mut bad = base.clone();
    bad.input = Some(Input {
        name: "x".into(),
        sensitive: false,
    });
    cases.push(bad);
    let mut bad = base.clone();
    bad.action = Some(json!({"type": "click", "button": "left", "x": 10}));
    cases.push(bad);
    for step in cases {
        assert_eq!(
            step.validate().unwrap_err().code,
            "STEP.INVALID",
            "{step:?}"
        );
    }
    assert!(steps::workflow("dup", &[base.clone(), base]).is_err());
}

#[test]
fn compiled_steps_run_through_the_engine() {
    let (session, backend) = session();
    let steps = vec![
        act(
            "save",
            Some("notes"),
            named("button", "Save"),
            json!({"type": "click"}),
        ),
        Step {
            id: "saved".into(),
            read: None,
            expect: None,
            within_ms: None,
            app: app(Some("notes")),
            locator: named("text", "Saved"),
            action: None,
            to: None,
            check: Some(Check {
                present: true,
                within_ms: 1000,
            }),
            input: None,
            note: None,
            request_wait_candidates: Vec::new(),
        },
    ];
    let document = steps::workflow("save-notes", &steps).unwrap();
    let descriptor = aad_core::compile_descriptor(document, None).unwrap();
    let mut providers = aad_runtime::ProviderRegistry::new();
    let provider = Arc::new(steps::StepProvider::new(session));
    assert!(provider.manifest().actions.contains_key("act"));
    providers.insert(provider);
    let result = aad_runtime::engine::run(
        &descriptor,
        aad_runtime::RunOptions::default()
            .with_providers(providers)
            .with_granted_permissions(["desktop.input", "desktop.observe"]),
    );
    assert_eq!(result.status.as_str(), "succeeded", "{:?}", result.error);
    assert_eq!(backend.acted.lock().unwrap().len(), 1);

    let saved = steps::recording("save-notes", &steps);
    assert_eq!(steps::steps_of(&saved).unwrap(), steps);
    assert!(steps::steps_of(&json!({"kind": "Recording", "steps": []})).is_err());
}

#[test]
fn windows_captures_convert_and_unreplayable_ones_say_why() {
    let app = app(Some("notes"));
    let typed = json!({"action": "set_value", "locator": {"role": "edit", "name": "Text"}, "argument": "hello", "protected": false, "replayable": true, "summary": "edit Text"});
    let step = steps::from_windows_capture("s1", &app, &typed).unwrap();
    assert_eq!(step.action, Some(json!({"type": "fill", "value": "hello"})));
    let secret = json!({"action": "set_value", "locator": {"role": "edit", "name": "Password"}, "argument": null, "protected": true, "replayable": true});
    let step = steps::from_windows_capture("s2", &app, &secret).unwrap();
    assert_eq!(step.input.unwrap().name, "s2_text");
    let lost = json!({"action": "invoke", "locator": null, "replayable": false, "unresolved": "not in the snapshot"});
    assert_eq!(
        steps::from_windows_capture("s3", &app, &lost).unwrap_err(),
        "not in the snapshot"
    );
}
