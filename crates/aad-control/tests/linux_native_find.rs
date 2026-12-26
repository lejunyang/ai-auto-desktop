#![cfg(target_os = "linux")]
use aad_control::{
    native::{Flavor, NativeBackend},
    *,
};
use aad_linux::atspi::{AtspiBackend, AtspiProvider, BackendNode, BackendSnapshot, NativeRef};
use serde_json::{json, Map, Value};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Instant,
};

const LEGACY_DRAG_HELPER: &[&str] = &["type-text", "window-focus", "anchored-drag-between"];

#[derive(Default)]
struct Tree {
    editing: bool,
    distinct: bool,
    after_first: Option<usize>,
    legacy_x11_helper: Option<&'static [&'static str]>,
    incompatible_handshake: bool,
    two_apps: bool,
    context_sibling: bool,
    /// Two named panels, each with a button named 详情.
    panels: bool,
    /// How the panel tree changes after the first capture.
    panels_change: Option<&'static str>,
    truncated: bool,
    captures: AtomicUsize,
    writes: AtomicUsize,
}
impl Tree {
    fn app() -> Map<String, Value> {
        json!({"bus_name":":1.42","name":"Fixture","process_id":4242})
            .as_object()
            .unwrap()
            .clone()
    }

    fn other_app() -> Map<String, Value> {
        json!({"bus_name":":1.43","name":"Other Fixture","process_id":4243})
            .as_object()
            .unwrap()
            .clone()
    }

    fn panel(&self, path: &str, role: &str, name: &str, parent: Option<usize>) -> BackendNode {
        BackendNode {
            native: NativeRef {
                bus_name: ":1.42".into(),
                object_path: path.into(),
            },
            parent_index: parent,
            role: role.into(),
            name: Some(name.into()),
            description: None,
            value: None,
            attributes: Default::default(),
            states: Default::default(),
            bounds: None,
            actions: vec!["invoke".into()],
            provenance: json!({"bus_name":":1.42","object_path":path,"accessible_id":path})
                .as_object()
                .unwrap()
                .clone(),
        }
    }

    fn panel_snapshot(&self) -> BackendSnapshot {
        let changed = self.captures.load(Ordering::SeqCst) > 1;
        let mut stock = self.panel("/panels/stock", "panel", "库存面板", Some(1));
        let mut stock_button = self.panel("/panels/stock/detail", "push_button", "详情", Some(3));
        if changed {
            match self.panels_change {
                Some("rename") => stock.name = Some("库存面板（改）".into()),
                Some("move") => stock_button.parent_index = Some(2),
                Some("replace") => {
                    stock.native.object_path = "/panels/stock-2".into();
                    stock
                        .provenance
                        .insert("object_path".into(), json!("/panels/stock-2"));
                }
                _ => {}
            }
        }
        let mut nodes = vec![
            self.panel("/panels/app", "application", "Fixture", None),
            self.panel("/panels/filler", "filler", "Fixture", Some(0)),
            self.panel("/panels/sales", "panel", "销售面板", Some(1)),
            stock,
            self.panel("/panels/sales/detail", "push_button", "详情", Some(2)),
            stock_button,
        ];
        if changed && self.panels_change == Some("extra_container") {
            nodes.push(self.panel("/panels/stock-2", "panel", "库存面板", Some(1)));
        }
        if changed && self.panels_change == Some("extra_leaf") {
            nodes.push(self.panel("/panels/stock/detail-2", "push_button", "详情", Some(3)));
        }
        BackendSnapshot {
            application: Self::app(),
            nodes,
            truncated: self.truncated,
            truncation_reasons: vec![],
            qt_x11_windows: None,
        }
    }
}
impl AtspiBackend for Tree {
    fn name(&self) -> &str {
        "fixture"
    }
    fn session_info(&self) -> Map<String, Value> {
        if self.incompatible_handshake {
            Map::from_iter([(
                "input_helper".into(),
                json!({"ready":false,"code":"DRIVER.HELPER_INCOMPATIBLE","message":"fixture rejected describe"}),
            )])
        } else if let Some(features) = self.legacy_x11_helper {
            Map::from_iter([(
                "input_helper".into(),
                json!({"ready":true,"protocol":1,"features":features}),
            )])
        } else {
            Map::new()
        }
    }
    fn list_applications(&self, _: Instant) -> Result<Vec<Map<String, Value>>> {
        let mut applications = vec![Self::app()];
        if self.two_apps {
            applications.push(Self::other_app());
        }
        Ok(applications)
    }
    fn retains_resource_observations(&self) -> bool {
        self.two_apps
    }
    fn capture(
        &self,
        application: &Map<String, Value>,
        _: u32,
        _: usize,
        _: Instant,
    ) -> Result<BackendSnapshot> {
        let capture = self.captures.fetch_add(1, Ordering::SeqCst);
        if self.editing {
            let mut draft = self.panel("/draft", "text", "Draft", None);
            draft.actions = vec!["set_text".into()];
            for key in ["enabled", "editable", "sensitive"] {
                draft.states.insert(key.into(), Some(true));
            }
            draft.value = Some(if capture == 0 { "initial" } else { "edited" }.into());
            draft.provenance.insert("complete_text".into(), json!(true));
            draft.provenance.insert("toolkit_name".into(), json!("gtk"));
            draft
                .provenance
                .insert("toolkit_version".into(), json!("3.24"));
            return Ok(BackendSnapshot {
                application: application.clone(),
                nodes: vec![draft],
                truncated: false,
                truncation_reasons: vec![],
                qt_x11_windows: None,
            });
        }
        if self.panels {
            return Ok(self.panel_snapshot());
        }
        let count = if capture > 0 {
            self.after_first.unwrap_or(2)
        } else {
            2
        };
        let bus_name = application["bus_name"].as_str().unwrap();
        let nodes = (0..count)
            .map(|i| {
                let path = if self.distinct && i == 1 {
                    "/other"
                } else {
                    "/allow"
                };
                BackendNode {
                    native: NativeRef {
                        bus_name: bus_name.into(),
                        object_path: path.into(),
                    },
                    parent_index: None,
                    role: "push_button".into(),
                    name: Some("允许".into()),
                    description: None,
                    value: None,
                    attributes: Default::default(),
                    states: Default::default(),
                    bounds: None,
                    actions: vec![],
                    provenance: json!({"bus_name":bus_name,"object_path":path,
                        "focus_context": self.context_sibling && i == 1})
                    .as_object()
                    .unwrap()
                    .clone(),
                }
            })
            .collect();
        Ok(BackendSnapshot {
            application: application.clone(),
            nodes,
            truncated: false,
            truncation_reasons: vec![],
            qt_x11_windows: None,
        })
    }
    fn focus(
        &self,
        _: &NativeRef,
        _: Option<&aad_linux::atspi::WindowAnchor>,
        _: Instant,
    ) -> Result<Value> {
        unreachable!()
    }
    fn invoke(&self, _: &NativeRef, _: Instant) -> Result<Value> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"accepted": true}))
    }
    fn verify_fill(&self, _: &NativeRef, expected: &str, _: &str, _: Instant) -> Result<()> {
        assert_eq!(expected, "edited");
        Ok(())
    }
    fn set_text(&self, _: &NativeRef, _: &str, _: Instant) -> Result<Value> {
        assert!(self.editing);
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"accepted": true}))
    }
    fn named_action(&self, _: &NativeRef, _: &str, _: Instant) -> Result<Value> {
        unreachable!()
    }
}

#[test]
fn background_replay_stops_on_an_edit_and_a_new_step_observes_afresh() {
    if aad_linux::wayland_portal::is_wayland_session() {
        return;
    }
    let tree = Arc::new(Tree {
        editing: true,
        ..Default::default()
    });
    let provider = Arc::new(AtspiProvider::new(tree.clone()).unwrap());
    let session = Session::new(
        vec![Arc::new(NativeBackend::new(provider, Flavor::Linux))],
        Policy {
            allow_input: true,
            execution: Some(background::Execution::Background),
            ..Default::default()
        },
    )
    .with_interference(Default::default);
    let step = serde_json::from_value(json!({
        "id":"fill", "app":{"provider":"desktop.linux_atspi"},
        "locator":{"name":"Draft"}, "action":{"type":"fill","value":"replacement"}
    }))
    .unwrap();
    let perform = || {
        steps::perform(
            &session,
            &step,
            &Map::new(),
            std::time::Duration::from_secs(3),
        )
    };
    let refusal = perform().unwrap_err();
    assert_eq!(refusal.code, "DRIVER.FILL_CONFLICT");
    assert_eq!(refusal.effect, "not_applied");
    assert!(!refusal.retryable);
    assert_eq!(tree.writes.load(Ordering::SeqCst), 0);
    assert_eq!(tree.captures.load(Ordering::SeqCst), 2);
    perform().unwrap();
    assert_eq!(tree.writes.load(Ordering::SeqCst), 1);
}

#[test]
fn session_find_uses_native_identity_and_preserves_optional_and_node_id() {
    for distinct in [false, true] {
        let provider = Arc::new(
            AtspiProvider::new(Arc::new(Tree {
                distinct,
                ..Default::default()
            }))
            .unwrap(),
        );
        let session = Session::new(
            vec![Arc::new(NativeBackend::new(provider, Flavor::Linux))],
            Policy::default(),
        );
        let call = |op| session.execute(&Request::new(Some(session.id().into()), op));
        let targets = call(Operation::Targets { provider: None }).data.unwrap();
        let resource = targets["resources"][0]["resource_id"].as_str().unwrap();
        let observation = call(Operation::Observe {
            resource_id: resource.into(),
            max_nodes: 10,
            view: Default::default(),
        })
        .data
        .unwrap();
        let find = |locator, expect| {
            call(Operation::Find {
                observation_id: observation["observation_id"].as_str().unwrap().into(),
                locator: Box::new(locator),
                expect,
            })
        };
        let named = || Locator {
            name: Some("允许".into()),
            ..Default::default()
        };
        for expect in [Expect::One, Expect::Optional] {
            let result = find(named(), expect);
            if distinct {
                assert_eq!(result.error.unwrap()["code"], "DRIVER.AMBIGUOUS");
            } else {
                assert_eq!(result.data.unwrap()["match_count"], 1);
            }
        }
        let result = find(
            Locator {
                node_id: Some("n1".into()),
                ..named()
            },
            Expect::One,
        );
        assert_eq!(result.data.unwrap()["target"]["node_id"], "n1");
        let missing = || Locator {
            name: Some("missing".into()),
            ..Default::default()
        };
        assert_eq!(
            find(missing(), Expect::Optional).data.unwrap()["found"],
            false
        );
        assert_eq!(
            find(missing(), Expect::One).error.unwrap()["code"],
            "DRIVER.NOT_FOUND"
        );
    }
}

/// Session-level find against the two-panel fixture. `observe_count` controls
/// how many times the fixture is captured before the returned observation: a
/// change fixture mutates only after its first capture, so two observes show
/// the mutated tree while one observe keeps the original tree and lets the
/// next action's fresh capture apply the change.
fn panel_session(
    change: Option<&'static str>,
    truncated: bool,
    observe_count: usize,
) -> (Session, Value, Arc<Tree>) {
    let tree = Arc::new(Tree {
        panels: true,
        panels_change: change,
        truncated,
        ..Default::default()
    });
    let provider = Arc::new(AtspiProvider::new(tree.clone()).unwrap());
    let session = Session::new(
        vec![Arc::new(NativeBackend::new(provider, Flavor::Linux))],
        Policy {
            allow_input: true,
            ..Default::default()
        },
    );
    let call = |op| session.execute(&Request::new(Some(session.id().into()), op));
    let targets = call(Operation::Targets { provider: None }).data.unwrap();
    let resource = targets["resources"][0]["resource_id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut observation = Value::Null;
    for _ in 0..observe_count {
        observation = call(Operation::Observe {
            resource_id: resource.clone(),
            max_nodes: 10,
            view: Default::default(),
        })
        .data
        .unwrap();
    }
    (session, observation, tree)
}

#[test]
fn session_within_selects_the_unique_named_container() {
    for within in [
        json!({"name": "库存面板"}),
        json!({"name": "库存面板", "role": "panel"}),
    ] {
        let (session, observation, _) = panel_session(None, false, 1);
        let call = |op| session.execute(&Request::new(Some(session.id().into()), op));
        let find = |locator: Locator, expect| {
            call(Operation::Find {
                observation_id: observation["observation_id"].as_str().unwrap().into(),
                locator: Box::new(locator),
                expect,
            })
        };
        let locator = Locator {
            role: Some("push_button".into()),
            name: Some("详情".into()),
            within: Some(within),
            ..Default::default()
        };
        let result = find(locator.clone(), Expect::One);
        assert!(result.error.is_none(), "{result:?}");
        assert_eq!(result.data.unwrap()["node"]["node_id"], "n5");

        // Without the container the two 详情 buttons stay ambiguous.
        let bare = Locator {
            role: Some("push_button".into()),
            name: Some("详情".into()),
            ..Default::default()
        };
        let ambiguous = find(bare, Expect::One);
        assert_eq!(ambiguous.error.unwrap()["code"], "DRIVER.AMBIGUOUS");
    }
}

#[test]
fn session_within_optional_missing_container_or_leaf_is_not_found() {
    let (session, observation, _) = panel_session(None, false, 1);
    let call = |op| session.execute(&Request::new(Some(session.id().into()), op));
    let find = |locator: Locator, expect| {
        call(Operation::Find {
            observation_id: observation["observation_id"].as_str().unwrap().into(),
            locator: Box::new(locator),
            expect,
        })
    };
    let missing_container = Locator {
        role: Some("push_button".into()),
        name: Some("详情".into()),
        within: Some(json!({"name": "不存在"})),
        ..Default::default()
    };
    assert_eq!(
        find(missing_container.clone(), Expect::Optional)
            .data
            .unwrap()["found"],
        false
    );
    assert_eq!(
        find(missing_container, Expect::One).error.unwrap()["code"],
        "DRIVER.NOT_FOUND"
    );

    let missing_leaf = Locator {
        role: Some("push_button".into()),
        name: Some("不存在".into()),
        within: Some(json!({"name": "库存面板"})),
        ..Default::default()
    };
    assert_eq!(
        find(missing_leaf.clone(), Expect::Optional).data.unwrap()["found"],
        false
    );
    let failure = find(missing_leaf, Expect::One).error.unwrap();
    assert_eq!(failure["code"], "DRIVER.NOT_FOUND");
    assert_eq!(failure["details"]["layer"], "target");
}

#[test]
fn session_within_duplicate_container_is_ambiguous_even_optional() {
    let (session, observation, _) = panel_session(Some("extra_container"), false, 2);
    let call = |op| session.execute(&Request::new(Some(session.id().into()), op));
    let locator = Locator {
        role: Some("push_button".into()),
        name: Some("详情".into()),
        within: Some(json!({"name": "库存面板"})),
        ..Default::default()
    };
    for expect in [Expect::One, Expect::Optional] {
        let result = call(Operation::Find {
            observation_id: observation["observation_id"].as_str().unwrap().into(),
            locator: Box::new(locator.clone()),
            expect,
        });
        let failure = result.error.unwrap();
        assert_eq!(failure["code"], "DRIVER.AMBIGUOUS");
        assert_eq!(failure["details"]["layer"], "container");
    }
}

#[test]
fn session_within_rejects_unsupported_locator_shapes() {
    let (session, observation, _) = panel_session(None, false, 1);
    let call = |op| session.execute(&Request::new(Some(session.id().into()), op));
    let find = |locator: Locator| {
        call(Operation::Find {
            observation_id: observation["observation_id"].as_str().unwrap().into(),
            locator: Box::new(locator),
            expect: Expect::One,
        })
    };
    // `within` must be an object and the only extension: a string, an array,
    // or another portable-extension sibling keeps the portable refusal.
    for within in [
        json!("库存面板"),
        json!([{"name": "库存面板"}]),
        json!({"name": "库存面板"}),
    ] {
        let mut locator = Locator {
            role: Some("push_button".into()),
            name: Some("详情".into()),
            within: Some(within),
            ..Default::default()
        };
        if locator.within.as_ref().unwrap().is_object() {
            locator.value = Some("sibling-extension".into());
        }
        assert_eq!(
            find(locator).error.unwrap()["code"],
            "CONTROL.LOCATOR_UNSUPPORTED",
        );
    }
    // node_id is resolved by the session, so a within alongside it is never
    // forwarded to the driver and stays on the portable refusal.
    let locator = Locator {
        role: Some("push_button".into()),
        name: Some("详情".into()),
        node_id: Some("n5".into()),
        within: Some(json!({"name": "库存面板"})),
        ..Default::default()
    };
    assert_eq!(
        find(locator).error.unwrap()["code"],
        "CONTROL.LOCATOR_UNSUPPORTED",
    );
    // The driver validates the container itself once it is forwarded.
    for within in [
        json!({"role": "panel"}),
        json!({"name": "库存面板", "value": "x"}),
    ] {
        let locator = Locator {
            role: Some("push_button".into()),
            name: Some("详情".into()),
            within: Some(within),
            ..Default::default()
        };
        assert_eq!(
            find(locator).error.unwrap()["code"],
            "DRIVER.INVALID_REQUEST"
        );
    }
}

#[test]
fn session_within_rejects_a_truncated_observation() {
    let (session, observation, _) = panel_session(None, true, 1);
    assert_eq!(observation["truncated"], true);
    let call = |op| session.execute(&Request::new(Some(session.id().into()), op));
    let locator = Locator {
        role: Some("push_button".into()),
        name: Some("详情".into()),
        within: Some(json!({"name": "库存面板"})),
        ..Default::default()
    };
    let result = call(Operation::Find {
        observation_id: observation["observation_id"].as_str().unwrap().into(),
        locator: Box::new(locator),
        expect: Expect::One,
    });
    assert_eq!(
        result.error.unwrap()["code"],
        "CONTROL.OBSERVATION_TRUNCATED"
    );
}

/// Find the stock button through `within`, then capture it. Capture shares
/// `locator_of` with every write action, revalidates the container and leaf
/// against a fresh capture, and does not take the global input lease, so it
/// stays deterministic while other GUI runs may hold that lease.
fn capture_after_within(session: &Session, observation: &Value, within: Value) -> Response {
    let call = |op| session.execute(&Request::new(Some(session.id().into()), op));
    let found = call(Operation::Find {
        observation_id: observation["observation_id"].as_str().unwrap().into(),
        locator: Box::new(Locator {
            role: Some("push_button".into()),
            name: Some("详情".into()),
            within: Some(within),
            ..Default::default()
        }),
        expect: Expect::One,
    });
    let target = found.data.expect("find must resolve the stock button")["target"].clone();
    call(serde_json::from_value(json!({"method": "capture", "target": target})).unwrap())
}

#[test]
fn session_within_capture_revalidates_the_container_and_leaf() {
    // The fixture is not visible/showing, so an unchanged capture stops at the
    // visibility check after revalidation rather than reporting a stale target.
    let (session, observation, _) = panel_session(None, false, 1);
    let response = capture_after_within(&session, &observation, json!({"name": "库存面板"}));
    let failure = response.error.expect("the fixture has no real pixels");
    assert_eq!(failure["code"], "DRIVER.ACTION_UNSUPPORTED", "{failure:?}");
    assert_eq!(
        failure["message"],
        "capture_target requires a visible, showing target"
    );
}

#[test]
fn session_within_capture_is_stale_when_the_container_changes() {
    for change in ["rename", "move", "replace", "extra_container"] {
        let (session, observation, tree) = panel_session(Some(change), false, 1);
        let response = capture_after_within(&session, &observation, json!({"name": "库存面板"}));
        assert_eq!(response.effect, "not_applied", "{change}");
        assert_eq!(
            response.error.unwrap()["code"],
            "DRIVER.STALE_SNAPSHOT",
            "{change}"
        );
        assert_eq!(tree.writes.load(Ordering::SeqCst), 0, "{change}");
    }
}

#[test]
fn session_within_capture_passes_when_a_second_leaf_appears() {
    // The observed leaf is still pinned by its native object_path, so a new
    // same-named leaf in the same container does not make it stale.
    let (session, observation, _) = panel_session(Some("extra_leaf"), false, 1);
    let response = capture_after_within(&session, &observation, json!({"name": "库存面板"}));
    let failure = response.error.expect("the fixture has no real pixels");
    assert_eq!(failure["code"], "DRIVER.ACTION_UNSUPPORTED", "{failure:?}");
}

#[test]
fn a_new_observation_does_not_inherit_a_retained_container_filter() {
    let (session, observation, _) = panel_session(None, false, 1);
    let call = |op| session.execute(&Request::new(Some(session.id().into()), op));
    let find = |observation_id: &str, within: Option<Value>| {
        call(Operation::Find {
            observation_id: observation_id.into(),
            locator: Box::new(Locator {
                role: Some("push_button".into()),
                name: Some("详情".into()),
                within,
                ..Default::default()
            }),
            expect: Expect::One,
        })
    };
    // The first find records the container on the matched node.
    let found = find(
        observation["observation_id"].as_str().unwrap(),
        Some(json!({"name": "库存面板"})),
    );
    assert!(found.error.is_none(), "{found:?}");

    // A fresh observation starts clean, so the bare leaf is ambiguous again.
    let fresh = call(Operation::Observe {
        resource_id: observation["resource_id"].as_str().unwrap().into(),
        max_nodes: 10,
        view: Default::default(),
    })
    .data
    .unwrap();
    let bare = find(fresh["observation_id"].as_str().unwrap(), None);
    assert_eq!(bare.error.unwrap()["code"], "DRIVER.AMBIGUOUS");
}

#[test]
fn session_wait_reobserves_native_ambiguity_until_unique_or_absent() {
    for (count, condition) in [(1, "appears"), (0, "disappears")] {
        let tree = Arc::new(Tree {
            distinct: true,
            after_first: Some(count),
            ..Default::default()
        });
        let provider = Arc::new(AtspiProvider::new(tree.clone()).unwrap());
        let session = Session::new(
            vec![Arc::new(NativeBackend::new(provider, Flavor::Linux))],
            Policy::default(),
        );
        let targets = session
            .execute(&Request::new(
                Some(session.id().into()),
                Operation::Targets { provider: None },
            ))
            .data
            .unwrap();
        let op = serde_json::from_value(json!({
            "method":"wait", "resource_id":targets["resources"][0]["resource_id"],
            "locator":{"name":"允许"}, "condition":condition
        }))
        .unwrap();
        let result = session.execute(&Request::new(Some(session.id().into()), op));
        assert!(result.error.is_none(), "{result:?}");
        assert!(tree.captures.load(Ordering::SeqCst) >= 2);
    }
}

#[test]
fn explicit_x11_actions_report_missing_geometry_feature_before_capability_rejection() {
    assert_x11_helper_rejection(false);
}

#[test]
fn explicit_x11_actions_report_incompatible_handshake_before_capability_rejection() {
    assert_x11_helper_rejection(true);
}

#[test]
fn explicit_x11_keyboard_actions_report_missing_features_of_geometry_helper() {
    let tree = Arc::new(Tree {
        distinct: true,
        legacy_x11_helper: Some(&[
            "focus-info",
            "type-text",
            "type-text-keys",
            "key-chord",
            "paste",
            "window-focus",
            "window-geometry-proof-v1",
            "cooperative-cancel",
        ]),
        ..Default::default()
    });
    let provider = Arc::new(AtspiProvider::new(tree.clone()).unwrap());
    let session = Session::new(
        vec![Arc::new(NativeBackend::new(provider, Flavor::Linux))],
        Policy {
            allow_input: true,
            ..Default::default()
        },
    );
    let call = |operation| session.execute(&Request::new(Some(session.id().into()), operation));
    let targets = call(Operation::Targets { provider: None }).data.unwrap();
    let observed = call(Operation::Observe {
        resource_id: targets["resources"][0]["resource_id"]
            .as_str()
            .unwrap()
            .into(),
        max_nodes: 10,
        view: Default::default(),
    })
    .data
    .unwrap();
    let node = &observed["nodes"][0];
    for action in [
        json!({"type":"type_text","text":"seed"}),
        json!({"type":"type_text","text":"seed","mode":"keys"}),
        json!({"type":"key","keys":["ctrl","a"]}),
        json!({"type":"paste","text":"seed"}),
    ] {
        let op =
            serde_json::from_value(json!({"method":"act","target":node["target"],"action":action}))
                .unwrap();
        let response = call(op);
        assert_eq!(response.effect, "not_applied");
        let failure = response.error.unwrap();
        assert_eq!(failure["code"], "DRIVER.HELPER_INCOMPATIBLE");
        assert_eq!(failure["details"]["required_feature"], "anchored-type-text");
        assert_eq!(failure["details"]["dispatch_started"], false);
    }
    assert_eq!(tree.captures.load(Ordering::SeqCst), 1);
}

fn assert_x11_helper_rejection(incompatible_handshake: bool) {
    let tree = Arc::new(Tree {
        distinct: true,
        legacy_x11_helper: Some(LEGACY_DRAG_HELPER),
        incompatible_handshake,
        context_sibling: true,
        ..Default::default()
    });
    let provider = Arc::new(AtspiProvider::new(tree.clone()).unwrap());
    let session = Session::new(
        vec![Arc::new(NativeBackend::new(provider, Flavor::Linux))],
        Policy {
            allow_input: true,
            ..Default::default()
        },
    );
    let call = |operation| session.execute(&Request::new(Some(session.id().into()), operation));
    let targets = call(Operation::Targets { provider: None }).data.unwrap();
    let observed = call(Operation::Observe {
        resource_id: targets["resources"][0]["resource_id"]
            .as_str()
            .unwrap()
            .into(),
        max_nodes: 10,
        view: Default::default(),
    })
    .data
    .unwrap();
    let node = &observed["nodes"][0];
    assert!(!node["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .any(|name| name == "type_text"));
    for (action, code) in [
        (
            json!({"type":"type_text","text":"seed"}),
            "DRIVER.HELPER_INCOMPATIBLE",
        ),
        (json!({"type":"close_window"}), "DRIVER.HELPER_INCOMPATIBLE"),
        (
            json!({"type":"click","input_timing":{"seed":1}}),
            "DRIVER.HELPER_INCOMPATIBLE",
        ),
        (
            json!({"type":"scroll","direction":"down","input_timing":{"seed":1}}),
            "DRIVER.HELPER_INCOMPATIBLE",
        ),
        (
            json!({"type":"drag","to":node["target"]}),
            "DRIVER.HELPER_INCOMPATIBLE",
        ),
        (
            json!({"type":"click"}),
            if incompatible_handshake {
                "DRIVER.HELPER_INCOMPATIBLE"
            } else {
                "CONTROL.ACTION_UNSUPPORTED"
            },
        ),
        (
            json!({"type":"fill","value":"seed"}),
            "CONTROL.ACTION_UNSUPPORTED",
        ),
    ] {
        let straight_drag = action["type"] == "drag";
        let op =
            serde_json::from_value(json!({"method":"act","target":node["target"],"action":action}))
                .unwrap();
        let response = call(op);
        assert_eq!(response.effect, "not_applied");
        let failure = response.error.unwrap();
        assert_eq!(failure["code"], code);
        if incompatible_handshake && code == "DRIVER.HELPER_INCOMPATIBLE" {
            assert_eq!(failure["message"], "fixture rejected describe");
        } else if action["input_timing"].is_object() {
            assert_eq!(
                failure["details"]["required_feature"],
                if action["type"] == "scroll" {
                    "timed-scroll-v1"
                } else {
                    "timed-click-v1"
                }
            );
        } else if straight_drag {
            assert_eq!(
                failure["message"],
                "Linux XTest helper is missing window-geometry-proof-v1. Upgrade aad and its helper together."
            );
        }
    }
    let context = &observed["nodes"][1];
    assert_eq!(context["provenance"]["scope_context"], true);
    for (target, action) in [
        (&context["target"], json!({"type":"close_window"})),
        (
            &node["target"],
            json!({"type":"drag","to":context["target"],"modifiers":["shift"]}),
        ),
    ] {
        let op = serde_json::from_value(json!({"method":"act","target":target,"action":action}))
            .unwrap();
        let response = call(op);
        assert_eq!(response.effect, "not_applied");
        assert_eq!(response.error.unwrap()["code"], "CONTROL.STALE_TARGET");
    }
    assert_eq!(tree.captures.load(Ordering::SeqCst), 1);
}

#[test]
fn legacy_x11_helper_retains_both_drag_observations_for_authorization() {
    for allow_input in [true, false] {
        let tree = Arc::new(Tree {
            distinct: true,
            legacy_x11_helper: Some(LEGACY_DRAG_HELPER),
            two_apps: true,
            context_sibling: true,
            ..Default::default()
        });
        let provider = Arc::new(AtspiProvider::new(tree.clone()).unwrap());
        let session = Session::new(
            vec![Arc::new(NativeBackend::new(provider, Flavor::Linux))],
            Policy {
                allow_input,
                ..Default::default()
            },
        );
        let call = |op| session.execute(&Request::new(Some(session.id().into()), op));
        let caps = call(Operation::Capabilities {}).data.unwrap();
        assert_eq!(caps["providers"][0]["cross_resource_drag"], false);
        assert_eq!(caps["providers"][0]["max_retained_observations"], 16);
        let targets = call(Operation::Targets { provider: None }).data.unwrap();
        let observe = |index: usize| {
            call(Operation::Observe {
                resource_id: targets["resources"][index]["resource_id"]
                    .as_str()
                    .unwrap()
                    .into(),
                max_nodes: 10,
                view: Default::default(),
            })
            .data
            .unwrap()
        };
        let source = observe(0);
        let destination = observe(1);
        let drag = |source: &Value, destination: &Value, code: &str| {
            let op = serde_json::from_value(json!({
                "method":"act", "target":source["target"],
                "action":{"type":"drag","to":destination["target"]}
            }))
            .unwrap();
            let response = call(op);
            assert_eq!(response.effect, "not_applied");
            assert_eq!(response.error.unwrap()["code"], code);
        };
        if allow_input {
            drag(
                &source["nodes"][0],
                &destination["nodes"][0],
                "DRIVER.HELPER_INCOMPATIBLE",
            );
            drag(
                &destination["nodes"][0],
                &source["nodes"][0],
                "DRIVER.HELPER_INCOMPATIBLE",
            );
            drag(
                &source["nodes"][0],
                &destination["nodes"][1],
                "CONTROL.STALE_TARGET",
            );
            drag(
                &source["nodes"][1],
                &destination["nodes"][0],
                "CONTROL.STALE_TARGET",
            );
        } else {
            drag(
                &source["nodes"][0],
                &destination["nodes"][0],
                "POLICY.DENIED",
            );
        }
        assert_eq!(tree.captures.load(Ordering::SeqCst), 2);
    }
}
