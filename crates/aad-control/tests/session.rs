use aad_control::*;
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;

struct Fake {
    calls: AtomicUsize,
    delay: Duration,
    before_commit: Duration,
    entered: std::sync::atomic::AtomicBool,
}
impl Backend for Fake {
    fn name(&self) -> &str {
        "fixture"
    }
    fn capabilities(&self) -> Vec<String> {
        vec!["click".into()]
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
        Ok(json!({"nodes": [{"node_id":"n", "role":"button", "name":"Save"}], "truncated":false}))
    }
    fn act(&self, _: &Value, _: &Value, _: &Action, context: &Context) -> Result<Value> {
        self.entered.store(true, Ordering::SeqCst);
        std::thread::sleep(self.before_commit);
        context.commit()?;
        self.calls.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(self.delay);
        Ok(json!({"ok":true}))
    }
}
fn call(session: &Session, op: Operation) -> Response {
    session.execute(&Request::new(Some(session.id().into()), op))
}

#[test]
fn single_step_verification_never_replays_input() {
    for (name, verified) in [("Save", true), ("Never appears", false)] {
        let (session, backend) = fixture(true, Duration::ZERO);
        let target = observed(&session);
        let operation = serde_json::from_value(json!({
            "method": "act", "target": target,
            "action": {"type": "click"}, "verify": {"name": name}
        }))
        .unwrap();
        let mut request = Request::new(Some(session.id().into()), operation);
        request.timeout_ms = 600;
        let response = session.execute(&request);
        assert!(response.error.is_none(), "{:?}", response.error);
        let data = response.data.unwrap();
        assert_eq!(data["submitted"], true);
        assert_eq!(data["verified"], verified);
        assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
    }
}
fn observed(session: &Session) -> Target {
    assert!(call(session, Operation::Targets { provider: None })
        .error
        .is_none());
    let observed = call(
        session,
        Operation::Observe {
            resource_id: "fixture:window".into(),
            max_nodes: 10,
            view: Default::default(),
        },
    )
    .data
    .unwrap();
    serde_json::from_value(observed["nodes"][0]["target"].clone()).unwrap()
}
fn fixture(input: bool, delay: Duration) -> (Arc<Session>, Arc<Fake>) {
    let backend = Arc::new(Fake {
        calls: AtomicUsize::new(0),
        delay,
        before_commit: Duration::ZERO,
        entered: std::sync::atomic::AtomicBool::new(false),
    });
    (
        Arc::new(Session::new(
            vec![backend.clone()],
            Policy {
                allow_input: input,
                ..Default::default()
            },
        )),
        backend,
    )
}

#[test]
fn fixed_type_interval_is_opt_in_and_rejected_before_an_unsupported_provider_dispatches() {
    let (session, backend) = fixture(true, Duration::ZERO);
    let target = observed(&session);
    let operation = serde_json::from_value(json!({
        "method": "act", "target": target,
        "action": {"type":"type_text", "text":"text", "input_timing":{"interval_ms":50}},
    }))
    .unwrap();
    let response = call(&session, operation);
    let error = response.error.unwrap();
    assert_eq!(error["code"], "CONTROL.ACTION_UNSUPPORTED");
    assert!(error["message"].as_str().unwrap().contains("Linux X11"));
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
    assert!(!backend.entered.load(Ordering::SeqCst));
}

#[test]
fn human_typing_rejects_unavailable_providers_and_invalid_correction() {
    let (session, backend) = fixture(true, Duration::ZERO);
    let target = observed(&session);
    for (mode, text, timing, code, message) in [
        (
            "unicode",
            "text",
            json!({}),
            "CONTROL.ACTION_UNSUPPORTED",
            "human typing rhythm",
        ),
        (
            "unicode",
            "text",
            json!({"typo_correction":true}),
            "CONTROL.INVALID_REQUEST",
            "mode=keys",
        ),
        (
            "keys",
            "文本",
            json!({"typo_correction":true}),
            "CONTROL.INVALID_REQUEST",
            "ASCII text",
        ),
    ] {
        let operation = serde_json::from_value(json!({
            "method": "act", "target": target,
            "action": {"type":"type_text", "text":text, "mode":mode, "input_timing":timing},
        }))
        .unwrap();
        let error = call(&session, operation).error.unwrap();
        assert_eq!(error["code"], code);
        assert!(error["message"].as_str().unwrap().contains(message));
    }
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn targets_are_session_bound_consumed_and_not_replayable() {
    let (a, backend) = fixture(true, Duration::ZERO);
    let (b, _) = fixture(true, Duration::ZERO);
    let target = observed(&a);
    assert_eq!(
        call(
            &b,
            Operation::Act {
                verify: None,
                target: target.clone(),
                action: Action::click()
            }
        )
        .error
        .unwrap()["code"],
        "CONTROL.SESSION_MISMATCH"
    );
    let request = Request::new(
        Some(a.id().into()),
        Operation::Act {
            verify: None,
            target: target.clone(),
            action: Action::click(),
        },
    );
    assert!(a.execute(&request).error.is_none());
    assert_eq!(
        a.execute(&request).error.unwrap()["code"],
        "CONTROL.DUPLICATE_REQUEST"
    );
    assert_eq!(
        call(
            &a,
            Operation::Act {
                verify: None,
                target,
                action: Action::click()
            }
        )
        .error
        .unwrap()["code"],
        "CONTROL.STALE_TARGET"
    );
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn batch_lookup_uses_one_read_only_observation_and_preserves_order() {
    let (session, backend) = fixture(false, Duration::ZERO);
    let target = observed(&session);
    let lookup = |locators: Value, expect: &str| {
        call(&session, serde_json::from_value(json!({
        "method":"find_many", "observation_id":target.observation_id, "locators":locators, "expect":expect
    })).unwrap())
    };
    let locators = json!([{"name":"Missing"}, {"name":"Save"}]);
    let results = lookup(locators.clone(), "optional").data.unwrap();
    assert_eq!(results["results"][0]["found"], false);
    assert_eq!(results["results"][1]["target"], json!(target));
    assert_eq!(
        lookup(locators.clone(), "one").error.unwrap()["details"]["locator_index"],
        0
    );
    for invalid in [
        json!([]),
        json!([{}]),
        json!(vec![json!({"name":"Save"}); 33]),
    ] {
        assert_eq!(
            lookup(invalid, "one").error.unwrap()["code"],
            "CONTROL.INVALID_REQUEST"
        );
    }
    observed(&session);
    assert!(lookup(locators, "optional").error.is_some());
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
}
#[test]
fn policy_and_unsupported_actions_do_not_dispatch() {
    let (session, backend) = fixture(false, Duration::ZERO);
    let target = observed(&session);
    assert_eq!(
        call(
            &session,
            Operation::Act {
                verify: None,
                target,
                action: Action::click()
            }
        )
        .effect,
        "not_applied"
    );
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
    let (session, backend) = fixture(true, Duration::ZERO);
    let target = observed(&session);
    assert_eq!(
        call(
            &session,
            Operation::Act {
                verify: None,
                target,
                action: Action::Key {
                    hold_ms: None,
                    keys: vec!["Enter".into()]
                }
            }
        )
        .error
        .unwrap()["code"],
        "CONTROL.ACTION_UNSUPPORTED"
    );
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn timed_click_rejects_ineligible_requests_without_dispatching() {
    let (session, backend) = fixture(true, Duration::ZERO);
    let target = observed(&session);
    for (action, code) in [
        (
            json!({"type":"scroll","direction":"down","input_timing":{"seed":42,"speed":1.0}}),
            "CONTROL.ACTION_UNSUPPORTED",
        ),
        (
            json!({"type":"scroll","direction":"left","input_timing":{"speed":0.49}}),
            "CONTROL.INVALID_REQUEST",
        ),
        (
            json!({"type":"scroll","direction":"right","input_timing":{"speed":2.01}}),
            "CONTROL.INVALID_REQUEST",
        ),
        (
            json!({"type":"click","input_timing":{"seed":42,"speed":1.5}}),
            "CONTROL.ACTION_UNSUPPORTED",
        ),
        (
            json!({"type":"click","count":2,"input_timing":{}}),
            "CONTROL.INVALID_REQUEST",
        ),
        (
            json!({"type":"click","input_timing":{"speed":0.49}}),
            "CONTROL.INVALID_REQUEST",
        ),
    ] {
        let reply = call(
            &session,
            Operation::Act {
                verify: None,
                target: target.clone(),
                action: serde_json::from_value(action).unwrap(),
            },
        );
        assert_eq!(reply.effect, "not_applied");
        assert_eq!(reply.error.unwrap()["code"], code);
    }
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
    for action in [
        json!({"type":"invoke","input_timing":{}}),
        json!({"type":"click","input_timing":{"point":{"x":15,"y":4}}}),
        json!({"type":"click","input_timing":{"seed":4294967296u64}}),
    ] {
        assert!(serde_json::from_value::<Action>(action).is_err());
    }
}
#[test]
fn cancellation_after_dispatch_reports_unknown_and_does_not_retry() {
    let (session, backend) = fixture(true, Duration::from_millis(80));
    let target = observed(&session);
    let request = Request::new(
        Some(session.id().into()),
        Operation::Act {
            verify: None,
            target,
            action: Action::click(),
        },
    );
    let id = request.request_id.clone();
    let running = session.clone();
    let worker = std::thread::spawn(move || running.execute(&request));
    while backend.calls.load(Ordering::SeqCst) == 0 {
        std::thread::yield_now();
    }
    assert!(session.cancel(&id));
    let response = worker.join().unwrap();
    assert_eq!(response.effect, "unknown");
    assert_eq!(response.error.unwrap()["code"], "CONTROL.CANCELLED");
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
}
#[test]
fn unknown_fields_and_coordinate_bypasses_are_rejected() {
    assert!(serde_json::from_value::<Action>(json!({"type":"click","x":10,"y":20})).is_err());
    assert!(serde_json::from_value::<Target>(json!({"session_id":"s","resource_id":"r","observation_id":"o","node_id":"n","provider":"arbitrary"})).is_err());
}

#[test]
fn cancellation_before_worker_admission_prevents_dispatch() {
    let (session, backend) = fixture(true, Duration::ZERO);
    let target = observed(&session);
    let request = Request::new(
        Some(session.id().into()),
        Operation::Act {
            verify: None,
            target,
            action: Action::click(),
        },
    );
    assert!(session.cancel(&request.request_id));
    let response = session.execute(&request);
    assert_eq!(response.commit_state, CommitState::NotCommitted);
    assert_eq!(response.error.unwrap()["code"], "CONTROL.CANCELLED");
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn cancellation_during_preflight_wins_before_the_atomic_commit_boundary() {
    let backend = Arc::new(Fake {
        calls: AtomicUsize::new(0),
        delay: Duration::ZERO,
        before_commit: Duration::from_millis(100),
        entered: std::sync::atomic::AtomicBool::new(false),
    });
    let session = Arc::new(Session::new(
        vec![backend.clone()],
        Policy {
            allow_input: true,
            ..Default::default()
        },
    ));
    let target = observed(&session);
    let request = Request::new(
        Some(session.id().into()),
        Operation::Act {
            verify: None,
            target,
            action: Action::click(),
        },
    );
    let id = request.request_id.clone();
    let running = session.clone();
    let worker = std::thread::spawn(move || running.execute(&request));
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !backend.entered.load(Ordering::SeqCst) {
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert!(session.cancel(&id));
    let response = worker.join().unwrap();
    assert_eq!(response.commit_state, CommitState::NotCommitted);
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn deadline_before_and_after_commit_has_distinct_effects() {
    for before in [true, false] {
        let backend = Arc::new(Fake {
            calls: AtomicUsize::new(0),
            delay: if before {
                Duration::ZERO
            } else {
                Duration::from_millis(180)
            },
            before_commit: if before {
                Duration::from_millis(180)
            } else {
                Duration::ZERO
            },
            entered: std::sync::atomic::AtomicBool::new(false),
        });
        let session = Session::new(
            vec![backend.clone()],
            Policy {
                allow_input: true,
                ..Default::default()
            },
        );
        let target = observed(&session);
        let mut request = Request::new(
            Some(session.id().into()),
            Operation::Act {
                verify: None,
                target,
                action: Action::click(),
            },
        );
        request.timeout_ms = 100;
        let response = session.execute(&request);
        assert_eq!(response.error.unwrap()["code"], "CONTROL.TIMEOUT");
        assert_eq!(
            response.commit_state,
            if before {
                CommitState::NotCommitted
            } else {
                CommitState::Unknown
            }
        );
        assert_eq!(backend.calls.load(Ordering::SeqCst), usize::from(!before));
    }
}

/// A window whose contents change as it is observed again and again.
struct Changing {
    observed: AtomicUsize,
    acted: AtomicUsize,
}
impl Backend for Changing {
    fn name(&self) -> &str {
        "changing"
    }
    fn capabilities(&self) -> Vec<String> {
        vec!["click".into()]
    }
    fn resources(&self, _: Duration) -> Result<Vec<BackendResource>> {
        Ok(vec![BackendResource {
            resource: Resource {
                resource_id: "changing:window".into(),
                provider: "changing".into(),
                kind: "desktop".into(),
                name: "changing".into(),
                capabilities: self.capabilities(),
                metadata: json!({}),
            },
            selector: json!({}),
        }])
    }
    fn observe(&self, _: &Value, _: usize, _: Duration) -> Result<Value> {
        let poll = self.observed.fetch_add(1, Ordering::SeqCst) + 1;
        let mut nodes = vec![
            json!({"node_id":"save", "role":"button", "name":"Save"}),
            json!({"node_id":"t1", "role":"button", "name":"Twin"}),
            json!({"node_id":"t2", "role":"button", "name":"Twin"}),
            json!({"node_id":"toggle", "role":"checkbox", "name":"Agree", "states": {"checked": poll >= 3, "enabled": true}}),
        ];
        if poll >= 3 {
            nodes.push(json!({"node_id":"done", "role":"button", "name":"Done"}));
        } else {
            nodes.push(json!({"node_id":"spinner", "role":"progressbar", "name":"Loading"}));
        }
        Ok(json!({"nodes": nodes, "truncated": false}))
    }
    fn act(&self, _: &Value, node: &Value, _: &Action, context: &Context) -> Result<Value> {
        context.commit()?;
        self.acted.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"clicked": node["node_id"]}))
    }
}
fn changing() -> (Arc<Session>, Arc<Changing>) {
    let backend = Arc::new(Changing {
        observed: AtomicUsize::new(0),
        acted: AtomicUsize::new(0),
    });
    let session = Arc::new(Session::new(
        vec![backend.clone()],
        Policy {
            allow_input: true,
            ..Default::default()
        },
    ));
    assert!(call(&session, Operation::Targets { provider: None })
        .error
        .is_none());
    (session, backend)
}
fn wait_for(name: &str, condition: WaitCondition, states: Option<Value>) -> Operation {
    Operation::Wait {
        resource_id: "changing:window".into(),
        locator: Box::new(Locator {
            name: Some(name.into()),
            ..Default::default()
        }),
        condition,
        states,
        max_nodes: 50,
        interval_ms: Some(50),
    }
}

#[test]
fn wait_returns_an_actionable_target_once_the_element_appears() {
    let (session, backend) = changing();
    let response = call(&session, wait_for("Done", WaitCondition::Appears, None));
    assert_eq!(response.commit_state, CommitState::NotCommitted);
    let data = response
        .data
        .expect("the element appears on the third look");
    assert_eq!(data["satisfied"], true);
    assert_eq!(data["polls"], 3);
    assert_eq!(data["node"]["name"], "Done");
    assert_eq!(backend.observed.load(Ordering::SeqCst), 3);
    // The last observation stays current: the target is acted on directly.
    let target: Target = serde_json::from_value(data["target"].clone()).unwrap();
    assert_eq!(target.observation_id, data["observation_id"]);
    let acted = call(
        &session,
        Operation::Act {
            verify: None,
            target,
            action: Action::click(),
        },
    );
    assert!(acted.error.is_none(), "{acted:?}");
    assert_eq!(acted.data.unwrap()["backend_result"]["clicked"], "done");
    assert_eq!(backend.acted.load(Ordering::SeqCst), 1);
}

#[test]
fn wait_sees_an_element_go_and_a_state_arrive() {
    let (session, _) = changing();
    let gone = call(
        &session,
        wait_for("Loading", WaitCondition::Disappears, None),
    );
    let data = gone.data.unwrap();
    assert_eq!(data["satisfied"], true);
    assert!(data.get("target").is_none());
    let (session, _) = changing();
    let checked = call(
        &session,
        wait_for(
            "Agree",
            WaitCondition::State,
            Some(json!({"checked": true})),
        ),
    );
    let data = checked.data.unwrap();
    assert_eq!(data["node"]["states"]["checked"], true);
    assert_eq!(data["polls"], 3);
}

#[test]
fn wait_never_counts_an_ambiguous_match_and_reports_a_timeout() {
    let (session, _) = changing();
    let mut request = Request::new(
        Some(session.id().into()),
        wait_for("Twin", WaitCondition::Appears, None),
    );
    request.timeout_ms = 600;
    let response = session.execute(&request);
    let failure = response.error.unwrap();
    assert_eq!(failure["code"], "CONTROL.AMBIGUOUS");
    // The candidates can be narrowed in the observation they came from.
    let observation_id = failure["details"]["observation_id"].as_str().unwrap();
    let narrowed = call(
        &session,
        Operation::Find {
            observation_id: observation_id.into(),
            locator: Box::new(Locator {
                node_id: failure["details"]["candidates"][0]["node_id"]
                    .as_str()
                    .map(str::to_string),
                ..Default::default()
            }),
            expect: Expect::One,
        },
    );
    assert!(narrowed.error.is_none(), "{narrowed:?}");
    // Two of them are still something present: they have not disappeared.
    let mut request = Request::new(
        Some(session.id().into()),
        wait_for("Twin", WaitCondition::Disappears, None),
    );
    request.timeout_ms = 600;
    assert_eq!(
        session.execute(&request).error.unwrap()["code"],
        "CONTROL.AMBIGUOUS"
    );
    let mut request = Request::new(
        Some(session.id().into()),
        wait_for("Never", WaitCondition::Appears, None),
    );
    request.timeout_ms = 600;
    let response = session.execute(&request);
    assert_eq!(response.commit_state, CommitState::NotCommitted);
    let failure = response.error.unwrap();
    assert_eq!(failure["code"], "CONTROL.WAIT_TIMEOUT");
    assert!(failure["details"]["polls"].as_u64().unwrap() >= 2);
    let refused = call(&session, wait_for("Agree", WaitCondition::State, None));
    assert_eq!(refused.error.unwrap()["code"], "CONTROL.INVALID_REQUEST");
    let refused = call(
        &session,
        wait_for(
            "Agree",
            WaitCondition::Appears,
            Some(json!({"checked": true})),
        ),
    );
    assert_eq!(refused.error.unwrap()["code"], "CONTROL.INVALID_REQUEST");
}

#[test]
fn a_wait_in_progress_can_be_cancelled() {
    let (session, backend) = changing();
    let mut request = Request::new(
        Some(session.id().into()),
        wait_for("Never", WaitCondition::Appears, None),
    );
    request.timeout_ms = 20_000;
    let id = request.request_id.clone();
    let running = session.clone();
    let started = std::time::Instant::now();
    let worker = std::thread::spawn(move || running.execute(&request));
    while backend.observed.load(Ordering::SeqCst) < 2 {
        assert!(started.elapsed() < Duration::from_secs(5));
        std::thread::yield_now();
    }
    assert!(session.cancel(&id));
    let response = worker.join().unwrap();
    assert_eq!(response.error.unwrap()["code"], "CONTROL.CANCELLED");
    assert_eq!(response.commit_state, CommitState::NotCommitted);
    assert!(started.elapsed() < Duration::from_secs(5));
}

/// Remembers the files each upload handed it.
struct Uploader {
    files: std::sync::Mutex<Vec<Vec<String>>>,
}
impl Backend for Uploader {
    fn name(&self) -> &str {
        "uploader"
    }
    fn capabilities(&self) -> Vec<String> {
        vec!["upload".into(), "choose_files".into()]
    }
    fn resources(&self, _: Duration) -> Result<Vec<BackendResource>> {
        Ok(vec![BackendResource {
            resource: Resource {
                resource_id: "uploader:page".into(),
                provider: "uploader".into(),
                kind: "browser".into(),
                name: "form".into(),
                capabilities: self.capabilities(),
                metadata: json!({}),
            },
            selector: json!({}),
        }])
    }
    fn observe(&self, _: &Value, _: usize, _: Duration) -> Result<Value> {
        Ok(
            json!({"nodes": [{"node_id":"file", "role":"button", "name":"Attach", "actions":self.capabilities()}], "truncated": false}),
        )
    }
    fn act(&self, _: &Value, _: &Value, action: &Action, context: &Context) -> Result<Value> {
        context.commit()?;
        if let Action::Upload { files } | Action::ChooseFiles { files } = action {
            self.files.lock().unwrap().push(files.clone());
        }
        Ok(json!({}))
    }
}

#[test]
fn uploads_name_only_existing_files_under_the_server_grant() {
    check_file_grant(|files| Action::Upload { files });
}

#[test]
fn choose_files_uses_the_same_server_grant() {
    check_file_grant(|files| Action::ChooseFiles { files });
}

fn check_file_grant(make_action: fn(Vec<String>) -> Action) {
    let allowed = std::env::temp_dir().join(format!("aad-grant-{}", uuid::Uuid::new_v4()));
    let outside = std::env::temp_dir().join(format!("aad-outside-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(allowed.join("sub")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(allowed.join("sub").join("a.txt"), "a").unwrap();
    std::fs::write(outside.join("b.txt"), "b").unwrap();
    let backend = Arc::new(Uploader {
        files: Default::default(),
    });
    let session = |roots: Vec<std::path::PathBuf>| {
        let session = Session::new(
            vec![backend.clone()],
            Policy {
                allow_input: true,
                upload_roots: roots,
                ..Default::default()
            },
        );
        assert!(call(&session, Operation::Targets { provider: None })
            .error
            .is_none());
        session
    };
    let upload = |session: &Session, files: Vec<String>| {
        let observed = call(
            session,
            Operation::Observe {
                resource_id: "uploader:page".into(),
                max_nodes: 10,
                view: Default::default(),
            },
        )
        .data
        .unwrap();
        let target: Target =
            serde_json::from_value(observed["nodes"][0]["target"].clone()).unwrap();
        call(
            session,
            Operation::Act {
                verify: None,
                target,
                action: make_action(files),
            },
        )
    };
    let inside = allowed.join("sub").join("a.txt").display().to_string();
    // No grant: nothing is uploaded, however plain the path.
    let none = session(Vec::new());
    assert_eq!(
        upload(&none, vec![inside.clone()]).error.unwrap()["code"],
        "POLICY.DENIED"
    );
    let granted = session(vec![allowed.clone()]);
    let escape = allowed
        .join("sub")
        .join("..")
        .join("..")
        .join(outside.file_name().unwrap())
        .join("b.txt")
        .display()
        .to_string();
    for (files, code) in [
        (vec![escape], "POLICY.DENIED"),
        (
            vec![outside.join("b.txt").display().to_string()],
            "POLICY.DENIED",
        ),
        (vec!["sub/a.txt".to_string()], "CONTROL.INVALID_REQUEST"),
        (
            vec![allowed.join("sub").display().to_string()],
            "CONTROL.FILE_NOT_FOUND",
        ),
        (vec![], "CONTROL.INVALID_REQUEST"),
        (
            vec![inside.clone(); MAX_UPLOAD_FILES + 1],
            "CONTROL.INVALID_REQUEST",
        ),
        (vec!["bad\npath".into()], "CONTROL.INVALID_REQUEST"),
    ] {
        let response = upload(&granted, files);
        assert_eq!(response.commit_state, CommitState::NotCommitted);
        assert_eq!(response.error.unwrap()["code"], code);
    }
    assert!(backend.files.lock().unwrap().is_empty());
    #[cfg(unix)]
    {
        let link = allowed.join("outside-link");
        std::os::unix::fs::symlink(outside.join("b.txt"), &link).unwrap();
        let escaped = upload(&granted, vec![link.display().to_string()]);
        assert_eq!(escaped.error.unwrap()["code"], "POLICY.DENIED");
        assert!(backend.files.lock().unwrap().is_empty());
    }
    assert!(upload(&granted, vec![inside]).error.is_none());
    let handed = backend.files.lock().unwrap()[0][0].clone();
    // The provider gets the resolved path, in a form a browser accepts.
    assert!(!handed.starts_with(r"\\?\"), "{handed}");
    assert_eq!(
        std::fs::canonicalize(&handed).unwrap(),
        std::fs::canonicalize(allowed.join("sub").join("a.txt")).unwrap()
    );
    assert_eq!(
        call(&granted, Operation::Capabilities {}).data.unwrap()["upload_dirs"][0],
        json!(allowed)
    );
    let _ = std::fs::remove_dir_all(allowed);
    let _ = std::fs::remove_dir_all(outside);
}

#[test]
fn close_expiry_and_bounded_replay_guard_revoke_observations() {
    let (session, backend) = fixture(true, Duration::ZERO);
    let target = observed(&session);
    session.close();
    let response = call(
        &session,
        Operation::Act {
            verify: None,
            target,
            action: Action::click(),
        },
    );
    assert_eq!(response.error.unwrap()["code"], "CONTROL.SESSION_CLOSED");
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
    let (session, _) = fixture(false, Duration::ZERO);
    let session = Arc::try_unwrap(session)
        .ok()
        .unwrap()
        .with_limits(Duration::from_secs(5), Duration::from_millis(1), 3)
        .unwrap();
    let target = observed(&session);
    std::thread::sleep(Duration::from_millis(10));
    assert_eq!(
        call(
            &session,
            Operation::Find {
                observation_id: target.observation_id,
                locator: Box::new(Locator {
                    node_id: Some("n".into()),
                    ..Default::default()
                }),
                expect: Default::default(),
            }
        )
        .error
        .unwrap()["code"],
        "CONTROL.STALE_TARGET"
    );
    assert_eq!(
        call(&session, Operation::Capabilities {}).error.unwrap()["code"],
        "CONTROL.SESSION_LIMIT"
    );
    assert_eq!(
        call(&session, Operation::Capabilities {}).error.unwrap()["code"],
        "CONTROL.SESSION_CLOSED"
    );
    let (session, _) = fixture(false, Duration::ZERO);
    let session = Arc::try_unwrap(session)
        .ok()
        .unwrap()
        .with_limits(Duration::from_millis(1), Duration::from_secs(1), 8)
        .unwrap();
    std::thread::sleep(Duration::from_millis(10));
    assert_eq!(
        call(&session, Operation::Targets { provider: None })
            .error
            .unwrap()["code"],
        "CONTROL.SESSION_CLOSED"
    );
}

#[test]
fn scoped_discovery_polls_and_replaces_only_the_requested_provider() {
    struct Inventory {
        name: &'static str,
        polls: AtomicUsize,
    }
    impl Backend for Inventory {
        fn name(&self) -> &str {
            self.name
        }
        fn capabilities(&self) -> Vec<String> {
            Vec::new()
        }
        fn resources(&self, _: Duration) -> Result<Vec<BackendResource>> {
            if self.polls.fetch_add(1, Ordering::SeqCst) > 0 {
                return Ok(Vec::new());
            }
            Ok(vec![BackendResource {
                resource: Resource {
                    provider: self.name.into(),
                    resource_id: format!("{}:window", self.name),
                    kind: "desktop".into(),
                    name: "window".into(),
                    capabilities: self.capabilities(),
                    metadata: json!({}),
                },
                selector: json!({}),
            }])
        }
        fn observe(&self, _: &Value, _: usize, _: Duration) -> Result<Value> {
            Ok(json!({"nodes": [], "truncated": false}))
        }
        fn act(&self, _: &Value, _: &Value, _: &Action, _: &Context) -> Result<Value> {
            unreachable!()
        }
    }
    let inventory = |name| {
        Arc::new(Inventory {
            name,
            polls: AtomicUsize::new(0),
        })
    };
    let browser = inventory("browser");
    let desktop = inventory("desktop");
    let session = Session::new(vec![desktop.clone(), browser.clone()], Policy::default());
    let discover_browser = || Operation::Targets {
        provider: Some("browser".into()),
    };
    let observe = |resource_id: &str| Operation::Observe {
        resource_id: resource_id.into(),
        max_nodes: 10,
        view: Default::default(),
    };
    let initial: Operation = serde_json::from_value(json!({"method": "targets"})).unwrap();
    assert_eq!(
        call(&session, initial).data.unwrap()["resources"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        call(&session, discover_browser()).data.unwrap()["resources"],
        json!([])
    );
    assert!(call(&session, observe("browser:window")).error.is_some());
    assert!(call(&session, observe("desktop:window")).error.is_none());
    assert_eq!(desktop.polls.load(Ordering::SeqCst), 1);
    let restricted = Session::new(
        vec![browser.clone()],
        Policy {
            providers: ["desktop".into()].into_iter().collect(),
            ..Default::default()
        },
    );
    assert_eq!(
        call(&restricted, discover_browser()).error.unwrap()["code"],
        "POLICY.DENIED"
    );
    assert_eq!(browser.polls.load(Ordering::SeqCst), 2);
}

struct Reader {
    provenance: Option<Value>,
}
impl Backend for Reader {
    fn name(&self) -> &str {
        "fixture"
    }
    fn capabilities(&self) -> Vec<String> {
        vec!["click".into()]
    }
    fn reads(&self) -> Vec<String> {
        vec!["capture".into(), "read_text".into()]
    }
    fn resources(&self, timeout: Duration) -> Result<Vec<BackendResource>> {
        Fake {
            calls: AtomicUsize::new(0),
            delay: Duration::ZERO,
            before_commit: Duration::ZERO,
            entered: std::sync::atomic::AtomicBool::new(false),
        }
        .resources(timeout)
    }
    fn observe(&self, _: &Value, _: usize, _: Duration) -> Result<Value> {
        Ok(json!({"nodes": [{"node_id":"n", "role":"pane", "name":"Canvas"}], "truncated":false}))
    }
    fn capture(&self, _: &Value, _: &Value, _: Duration) -> Result<Value> {
        Ok(json!({"format":"png","data":"cGl4ZWxz","width":200,"height":50}))
    }
    fn read_text(
        &self,
        _: &Value,
        node: &Value,
        language: Option<&str>,
        _: Duration,
    ) -> Result<Value> {
        assert_eq!(node["node_id"], "n");
        let mut read = json!({
            "engine": "fixture-ocr",
            "language": language.unwrap_or("en-US"),
            "format": "png", "data": "cGl4ZWxz", "width": 200, "height": 50,
            "lines": [{"text": "Total 42", "bounds": {"x": 20, "y": 10, "width": 100, "height": 25},
                "words": [{"text": "Total", "bounds": {"x": 20, "y": 10, "width": 60, "height": 25}},
                          {"text": "42", "bounds": {"x": 90, "y": 10, "width": 30, "height": 25}}]}],
        });
        if let Some(source) = &self.provenance {
            read["provenance"] = source.clone();
        }
        Ok(read)
    }
    fn act(&self, _: &Value, _: &Value, _: &Action, _: &Context) -> Result<Value> {
        unreachable!("reading never acts")
    }
}

#[test]
fn recognised_text_comes_back_as_element_fractions_with_the_capture_digest() {
    // Read-only: no input grant needed, and the observation stays usable.
    let session = Session::new(
        vec![Arc::new(Reader { provenance: None })],
        Policy::default(),
    );
    let target = observed(&session);
    let read = call(
        &session,
        Operation::ReadText {
            target: target.clone(),
            language: None,
        },
    );
    assert_eq!(read.commit_state, CommitState::NotCommitted);
    let read = read.data.unwrap();
    assert_eq!(read["text"], "Total 42");
    assert!(read.get("provenance").is_none());
    assert_eq!(read["read_only"], true);
    assert_eq!(
        read["lines"][0]["box"],
        json!({"fx": 0.1, "fy": 0.2, "fw": 0.5, "fh": 0.5})
    );
    assert_eq!(read["lines"][0]["words"][1]["box"]["fx"], 0.45);
    // Neither the image nor any pixel or screen coordinate is handed out.
    let text = read.to_string();
    for absent in ["\"data\"", "\"x\"", "\"y\"", "\"bounds\""] {
        assert!(!text.contains(absent), "{absent} in {text}");
    }
    // The digest is the one a capture of the same pixels carries.
    let shot = call(
        &session,
        Operation::Capture {
            target: target.clone(),
        },
    )
    .data
    .unwrap();
    assert_eq!(read["digest"], shot["digest"]);

    let refused = call(
        &session,
        Operation::ReadText {
            target,
            language: Some("en US; rm".into()),
        },
    );
    assert_eq!(refused.error.unwrap()["code"], "CONTROL.INVALID_REQUEST");
}

#[test]
fn ocr_only_reports_the_checked_source_of_the_image_it_read() {
    let source = json!({
        "capture_method": "x11_root_xgetimage", "target_process_id": 42,
        "target_window": 123, "snapshot_id": "s:3", "revision": 3, "node_id": "n",
        "bounds": {"x": 12, "y": 31, "width": 200, "height": 50},
        "private_window_checked": false
    });
    for provenance in [
        source,
        Value::Null,
        json!(true),
        json!("unknown"),
        json!([]),
    ] {
        let reader = Reader {
            provenance: Some(provenance.clone()),
        };
        let session = Session::new(vec![Arc::new(reader)], Policy::default());
        let target = observed(&session);
        let read = call(
            &session,
            Operation::ReadText {
                target,
                language: None,
            },
        )
        .data
        .unwrap();
        assert_eq!(
            read.get("provenance"),
            provenance.is_object().then_some(&provenance)
        );
        assert!(read.get("data").is_none());
        assert!(read["lines"][0].get("bounds").is_none());
    }
}

#[test]
fn a_provider_without_ocr_refuses_to_read_text() {
    let (session, _) = fixture(true, Duration::ZERO);
    let target = observed(&session);
    let refused = call(
        &session,
        Operation::ReadText {
            target,
            language: None,
        },
    );
    assert_eq!(refused.error.unwrap()["code"], "CONTROL.ACTION_UNSUPPORTED");
}

#[test]
fn the_clipboard_is_read_only_with_its_own_grant() {
    struct Clipboard;
    impl Backend for Clipboard {
        fn name(&self) -> &str {
            "fixture"
        }
        fn capabilities(&self) -> Vec<String> {
            vec!["paste".into()]
        }
        fn clipboard_read(&self, max: Option<usize>, _: Duration) -> Result<Value> {
            Ok(
                json!({"has_text": true, "text": "copied", "characters": 6, "truncated": max == Some(1)}),
            )
        }
        fn resources(&self, _: Duration) -> Result<Vec<BackendResource>> {
            Ok(Vec::new())
        }
        fn observe(&self, _: &Value, _: usize, _: Duration) -> Result<Value> {
            unreachable!()
        }
        fn act(&self, _: &Value, _: &Value, _: &Action, _: &Context) -> Result<Value> {
            unreachable!()
        }
    }
    let read = Operation::ClipboardRead {
        max_characters: None,
    };
    // Input alone does not grant it, and it is not advertised without the grant.
    let input_only = Session::new(
        vec![Arc::new(Clipboard)],
        Policy {
            allow_input: true,
            ..Default::default()
        },
    );
    assert_eq!(
        call(&input_only, read.clone()).error.unwrap()["code"],
        "POLICY.DENIED"
    );
    assert!(call(&input_only, Operation::Capabilities {})
        .data
        .unwrap()
        .get("clipboard_read")
        .is_none());
    let granted = Session::new(
        vec![Arc::new(Clipboard)],
        Policy {
            allow_clipboard_read: true,
            ..Default::default()
        },
    );
    assert_eq!(
        call(&granted, Operation::Capabilities {}).data.unwrap()["clipboard_read"],
        true
    );
    let answer = call(&granted, read);
    assert_eq!(answer.commit_state, CommitState::NotCommitted);
    assert_eq!(answer.data.unwrap()["text"], "copied");
    let bounded = call(
        &granted,
        Operation::ClipboardRead {
            max_characters: Some(0),
        },
    );
    assert_eq!(bounded.error.unwrap()["code"], "CONTROL.INVALID_REQUEST");
}

#[test]
fn global_keys_need_both_grants_and_never_claim_a_verified_effect() {
    struct Keys(AtomicUsize);
    impl Backend for Keys {
        fn name(&self) -> &str {
            "fixture"
        }
        fn capabilities(&self) -> Vec<String> {
            vec!["key".into()]
        }
        fn offers_global_keys(&self) -> bool {
            true
        }
        fn global_key(&self, keys: &[String], context: &Context) -> Result<Value> {
            context.commit()?;
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"keys": keys}))
        }
        fn resources(&self, _: Duration) -> Result<Vec<BackendResource>> {
            Ok(Vec::new())
        }
        fn observe(&self, _: &Value, _: usize, _: Duration) -> Result<Value> {
            unreachable!()
        }
        fn act(&self, _: &Value, _: &Value, _: &Action, _: &Context) -> Result<Value> {
            unreachable!()
        }
    }
    let press = || Operation::GlobalKey {
        keys: vec!["win".into(), "d".into()],
    };
    for policy in [
        Policy::default(),
        Policy {
            allow_input: true,
            ..Default::default()
        },
        Policy {
            allow_global_keys: true,
            ..Default::default()
        },
    ] {
        let backend = Arc::new(Keys(AtomicUsize::new(0)));
        let session = Session::new(vec![backend.clone()], policy);
        let refused = call(&session, press());
        assert_eq!(refused.error.unwrap()["code"], "POLICY.DENIED");
        assert_eq!(refused.commit_state, CommitState::NotCommitted);
        assert_eq!(backend.0.load(Ordering::SeqCst), 0);
        assert!(call(&session, Operation::Capabilities {})
            .data
            .unwrap()
            .get("global_keys")
            .is_none());
    }
    let backend = Arc::new(Keys(AtomicUsize::new(0)));
    let session = Session::new(
        vec![backend.clone()],
        Policy {
            allow_input: true,
            allow_global_keys: true,
            ..Default::default()
        },
    );
    assert_eq!(
        call(&session, Operation::Capabilities {}).data.unwrap()["global_keys"],
        true
    );
    let pressed = call(&session, press());
    assert!(pressed.error.is_none(), "{:?}", pressed.error);
    assert_eq!(pressed.effect, "dispatched");
    assert_eq!(pressed.commit_state, CommitState::Unknown);
    assert_eq!(pressed.data.unwrap()["verified"], false);
    assert_eq!(backend.0.load(Ordering::SeqCst), 1);
    let malformed = call(
        &session,
        Operation::GlobalKey {
            keys: vec!["x".into(); 7],
        },
    );
    assert_eq!(malformed.error.unwrap()["code"], "CONTROL.INVALID_REQUEST");
}

#[test]
fn eight_active_waits_are_cancelled_without_replay() {
    let (session, backend) = changing();
    let mut workers = Vec::new();
    let mut ids = Vec::new();
    for _ in 0..8 {
        let mut request = Request::new(
            Some(session.id().into()),
            wait_for("Never", WaitCondition::Appears, None),
        );
        request.timeout_ms = 20_000;
        ids.push(request.request_id.clone());
        let running = session.clone();
        let observed = backend.observed.load(Ordering::SeqCst);
        workers.push(std::thread::spawn(move || running.execute(&request)));
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while backend.observed.load(Ordering::SeqCst) == observed {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
    }
    for id in ids {
        let result = call(&session, Operation::Cancel { request_id: id });
        assert!(result.error.is_none(), "{result:?}");
    }
    for worker in workers {
        let response = worker.join().unwrap();
        assert_eq!(response.error.unwrap()["code"], "CONTROL.CANCELLED");
        assert_eq!(response.commit_state, CommitState::NotCommitted);
    }
    assert_eq!(backend.acted.load(Ordering::SeqCst), 0);
}

/// A browser-shaped backend whose listing can degrade the way a page blocked
/// by a JavaScript dialog does: only the main frame resource remains.
struct GrantedBrowser {
    degraded: std::sync::atomic::AtomicBool,
    allowed: std::sync::Mutex<Option<Vec<String>>>,
}
impl Backend for GrantedBrowser {
    fn name(&self) -> &str {
        "browser"
    }
    fn capabilities(&self) -> Vec<String> {
        Vec::new()
    }
    fn resources(&self, _: Duration) -> Result<Vec<BackendResource>> {
        let listed = |id: &str, frame: &str, main: bool| BackendResource {
            resource: Resource {
                resource_id: id.into(),
                provider: "browser".into(),
                kind: "browser".into(),
                name: id.into(),
                capabilities: Vec::new(),
                metadata: json!({"page_id":"P","frame_id":frame,"main_frame":main}),
            },
            selector: json!({"page_id":"P","frame_id":frame}),
        };
        let mut items = vec![listed("browser:page", "M", true)];
        if !self.degraded.load(Ordering::SeqCst) {
            items.push(listed("browser:frame", "F", false));
        }
        Ok(items)
    }
    fn observe(&self, _: &Value, _: usize, _: Duration) -> Result<Value> {
        Ok(json!({"nodes": [], "truncated": false}))
    }
    fn act(&self, _: &Value, _: &Value, _: &Action, _: &Context) -> Result<Value> {
        Ok(json!({}))
    }
    fn network(
        &self,
        _: &Value,
        allowed_frames: Option<&std::collections::BTreeSet<String>>,
        _: usize,
        _: bool,
        _: Duration,
    ) -> Result<Value> {
        *self.allowed.lock().unwrap() = allowed_frames.map(|set| set.iter().cloned().collect());
        Ok(json!({"requests": [], "summary": {}}))
    }
}

#[test]
fn network_grants_survive_a_degraded_target_listing() {
    let backend = Arc::new(GrantedBrowser {
        degraded: std::sync::atomic::AtomicBool::new(false),
        allowed: std::sync::Mutex::new(None),
    });
    let session = Session::new(
        vec![backend.clone()],
        Policy {
            resources: Some(
                ["browser:page".into(), "browser:frame".into()]
                    .into_iter()
                    .collect(),
            ),
            ..Default::default()
        },
    );
    let listed = call(&session, Operation::Targets { provider: None });
    assert_eq!(
        listed.data.unwrap()["resources"].as_array().unwrap().len(),
        2
    );

    // A dialog lists only the main frame; the operable set shrinks.
    backend.degraded.store(true, Ordering::SeqCst);
    let listed = call(&session, Operation::Targets { provider: None });
    assert_eq!(
        listed.data.unwrap()["resources"].as_array().unwrap().len(),
        1
    );

    // The page's network read still scopes to every frame the allowlist resolved.
    let response = call(
        &session,
        Operation::BrowserNetwork {
            resource_id: "browser:page".into(),
            limit: 50,
        },
    );
    assert!(response.error.is_none(), "{response:?}");
    assert_eq!(
        *backend.allowed.lock().unwrap(),
        Some(vec!["F".to_string(), "M".to_string()])
    );

    // The iframe resource itself is not operable while the dialog blocks.
    let unknown = call(
        &session,
        Operation::BrowserNetwork {
            resource_id: "browser:frame".into(),
            limit: 50,
        },
    );
    assert_eq!(unknown.error.unwrap()["code"], "CONTROL.TARGET_UNKNOWN");
}
