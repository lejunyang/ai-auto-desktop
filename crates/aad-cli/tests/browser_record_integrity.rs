//! Offline recording commands must not consume a steps stream that no longer
//! matches the manifest the recorder committed.

use serde_json::{json, Value};
use std::{fs, path::Path, process::Command};

fn step(id: u64, kind: &str, action: Value) -> Value {
    json!({
        "id": id,
        "at_ms": id,
        "page_id": "page",
        "frame_id": "",
        "kind": kind,
        "action": action,
        "changes": [],
        "screenshots": [],
        "network": [],
        "omitted_changes": 0
    })
}

fn baseline() -> Value {
    step(
        0,
        "baseline",
        json!({"url": "https://example.test/", "title": "Fixture"}),
    )
}

fn click(id: u64, name: &str) -> Value {
    step(
        id,
        "action",
        json!({"kind": "click", "label": name, "url": "https://example.test/", "at_ms": id,
            "control": {"role": "button", "name": name}}),
    )
}

fn manifest(steps: u64) -> Value {
    json!({"kind": "BrowserRecording", "version": 1, "session_id": "s", "status": "complete",
        "started_ms": 0, "updated_ms": 0, "options": {}, "pid": 1, "steps": steps,
        "bytes": 0, "gaps": 0, "filtered_requests": {}})
}

fn write_recording(dir: &Path, steps: &[Value], expected: u64) {
    fs::write(
        dir.join("manifest.json"),
        serde_json::to_string_pretty(&manifest(expected)).unwrap(),
    )
    .unwrap();
    let rows: Vec<String> = steps.iter().map(Value::to_string).collect();
    fs::write(dir.join("steps.jsonl"), rows.join("\n") + "\n").unwrap();
}

/// A finished recording that declares the request-attribution capability.
fn attribution_manifest(
    steps: u64,
    requests: u64,
    intents: u64,
    stacks: u64,
    complete: bool,
) -> Value {
    json!({"kind": "BrowserRecording", "version": 1, "session_id": "s", "status": "complete",
    "started_ms": 0, "updated_ms": 0, "options": {}, "pid": 1, "steps": steps,
    "bytes": 0, "gaps": 0, "filtered_requests": {},
    "request_attribution": {
        "schema": 1, "policy_version": "action-window-1",
        "files": ["evidence/intent.jsonl", "evidence/clocks.jsonl",
            "evidence/initiator.jsonl", "evidence/messages.jsonl",
            "evidence/attribution.jsonl", "evidence/network-requests.jsonl",
            "evidence/request-index.jsonl"],
        "counts": {"intents": intents, "stacks": stacks, "messages": 0,
            "requests": requests, "groups": 1, "evicted_attributions": 0},
        "evidence_complete": complete
    }})
}

struct AttributionFixture {
    requests: u64,
    intents: u64,
    stacks: u64,
}

impl AttributionFixture {
    fn new(requests: u64) -> Self {
        Self {
            requests,
            intents: 1,
            stacks: 1,
        }
    }

    fn write(&self, dir: &Path, steps: &[Value], expected: u64) {
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_string_pretty(&attribution_manifest(
                expected,
                self.requests,
                self.intents,
                self.stacks,
                true,
            ))
            .unwrap(),
        )
        .unwrap();
        let rows: Vec<String> = steps.iter().map(Value::to_string).collect();
        fs::write(dir.join("steps.jsonl"), rows.join("\n") + "\n").unwrap();
        fs::create_dir_all(dir.join("evidence")).unwrap();
        if self.intents > 0 {
            fs::write(
                dir.join("evidence/intent.jsonl"),
                "{\"ref\":\"intent-1\",\"phase\":\"begin\"}\n",
            )
            .unwrap();
        }
        if self.stacks > 0 {
            fs::write(
                dir.join("evidence/initiator.jsonl"),
                "{\"ref\":\"stack-1\",\"status\":\"complete\"}\n",
            )
            .unwrap();
        }
        let phases: Vec<String> = (1..=self.requests)
            .map(|id| {
                // The head request owns the group's stack; a folded member's
                // start row records its own (here absent) identity.
                let stack_ref = if id == 1 && self.stacks > 0 {
                    json!("stack-1")
                } else {
                    Value::Null
                };
                json!({"ref": format!("req-{id}"), "wire_key": format!("page|s|{id}"),
                    "hop": 0, "phase": "start", "stack_ref": stack_ref})
                .to_string()
            })
            .collect();
        fs::write(
            dir.join("evidence/network-requests.jsonl"),
            phases.join("\n") + "\n",
        )
        .unwrap();
        let index: Vec<String> = (1..=self.requests)
            .map(|id| {
                json!({"ref": format!("req-{id}"), "group_ref": "req-1",
                    "wire_key": format!("page|s|{id}"), "hop": 0})
                .to_string()
            })
            .collect();
        fs::write(
            dir.join("evidence/request-index.jsonl"),
            index.join("\n") + "\n",
        )
        .unwrap();
        let members: Vec<String> = (1..=self.requests).map(|id| format!("req-{id}")).collect();
        let mut group = json!({"id": "req-1", "step_id": 1, "association": "assigned",
            "count": self.requests,
            "member_count": self.requests, "members": members, "members_truncated": false,
            "request": {"method": "POST", "url": "https://example.test/api"},
            "response": {"status": 200}, "body_status": "ok",
            "attribution": {"request_ref": "req-1", "state": "assigned", "step_id": 1,
                "confidence": "medium", "reasons": ["same_frame"],
                "evidence_refs": if self.stacks > 0 { json!(["stack-1"]) } else { json!([]) },
                "candidates": []}});
        if self.stacks > 0 {
            group["stack_ref"] = json!("stack-1");
        }
        fs::write(dir.join("evidence/network.jsonl"), group.to_string() + "\n").unwrap();
        let attributions: Vec<String> = (1..=self.requests)
            .map(|id| {
                let evidence_refs = if id == 1 && self.stacks > 0 {
                    json!(["stack-1"])
                } else {
                    json!([])
                };
                json!({"schema": 1, "request_ref": format!("req-{id}"),
                    "state": "assigned", "step_id": 1, "confidence": "medium",
                    "reasons": ["same_frame"], "evidence_refs": evidence_refs, "candidates": [],
                    "candidates_total": 0, "candidates_truncated": false,
                    "policy_version": "action-window-1", "revision": 2, "final": true})
                .to_string()
            })
            .collect();
        fs::write(
            dir.join("evidence/attribution.jsonl"),
            attributions.join("\n") + "\n",
        )
        .unwrap();
    }
}

fn assert_evidence_refused(dir: &Path, recordings: &Path, sentinel: &[u8]) {
    for args in [
        vec!["browser", "record", "export", "--out", "."],
        vec!["browser", "record", "steps", "--out", "."],
        vec![
            "browser",
            "record",
            "steps",
            "--out",
            ".",
            "--save",
            "incomplete-evidence",
        ],
    ] {
        let out = run(dir, &args, Some(recordings));
        assert_eq!(out.status.code(), Some(1), "{args:?} {out:?}");
        let body = json(&out);
        assert_eq!(body["error"]["code"], "RECORDING.EVIDENCE_INCONSISTENT");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("complete copy of the original recording directory"),
            "{body}"
        );
    }
    assert_eq!(
        fs::read(dir.join("walkthrough.md")).unwrap(),
        sentinel,
        "a refused export must leave the old walkthrough untouched"
    );
    assert_eq!(
        fs::read_dir(recordings).unwrap().count(),
        0,
        "a refused conversion must not save a recording or workflow"
    );
}

#[test]
fn an_intact_attribution_recording_exports_and_saves() {
    let temp = tempfile::tempdir().unwrap();
    AttributionFixture::new(2).write(temp.path(), &complete_recording(), 4);

    let summary = run(
        temp.path(),
        &["browser", "record", "summary", "--out", "."],
        None,
    );
    assert_eq!(summary.status.code(), Some(0), "{summary:?}");
    let summary = json(&summary);
    assert_eq!(summary["needs_review"], false);
    assert!(summary.get("evidence_integrity").is_none(), "{summary}");

    let export = run(
        temp.path(),
        &["browser", "record", "export", "--out", "."],
        None,
    );
    assert_eq!(export.status.code(), Some(0), "{export:?}");
    assert!(temp.path().join("walkthrough.md").exists());

    let recordings = tempfile::tempdir().unwrap();
    let steps = run(
        temp.path(),
        &[
            "browser", "record", "steps", "--out", ".", "--save", "intact",
        ],
        Some(recordings.path()),
    );
    assert_eq!(steps.status.code(), Some(0), "{steps:?}");
    assert_eq!(json(&steps)["count"], 3);
    assert_eq!(fs::read_dir(recordings.path()).unwrap().count(), 2);
}

#[test]
fn merged_actions_keep_their_wait_candidates_when_saved() {
    let entry = |reference: &str| {
        json!({"ref":reference,"method":"GET","url":format!("https://example.test/api/{reference}"),
            "type":"Fetch","status":200,"count":1,"body_status":"ok","lifecycle":"finished",
            "polling":"no","attribution":{"state":"assigned","confidence":"medium","reasons":["same_document"]}})
    };
    let network = |references: &[&str]| {
        Value::Array(
            references
                .iter()
                .map(|reference| entry(reference))
                .collect(),
        )
    };
    let target = json!({"role":"textbox","name":"Search"});
    let click = |id: u64, at: u64, references: &[&str]| {
        let mut row = step(
            id,
            "action",
            json!({"kind":"click","label":"Search","url":"https://example.test/","at_ms":at,
                "control":target,"document_id":"main","node_id":"5"}),
        );
        if !references.is_empty() {
            row["network"] = network(references);
        }
        row
    };
    let input = |id: u64, at: u64| {
        step(
            id,
            "action",
            json!({"kind":"input","value":"pizza","label":"Search","url":"https://example.test/",
                "at_ms":at,"control":target,"document_id":"main","node_id":"5"}),
        )
    };
    let submit = |id: u64, at: u64, references: &[&str]| {
        let mut row = step(
            id,
            "action",
            json!({"kind":"submit","url":"https://example.test/","at_ms":at,
                "document_id":"main","node_id":"9"}),
        );
        row["network"] = network(references);
        row
    };
    let cases = [
        (
            1,
            vec![baseline(), click(1, 1, &["req-1"]), input(2, 700)],
            json!("fill"),
            json!(["req-1"]),
        ),
        (
            2,
            vec![
                baseline(),
                click(1, 1, &["req-1"]),
                click(2, 200, &["req-2"]),
            ],
            json!("click"),
            json!(["req-1", "req-2"]),
        ),
        (
            1,
            vec![baseline(), click(1, 1, &[]), submit(2, 50, &["req-1"])],
            json!("click"),
            json!(["req-1"]),
        ),
    ];
    for (requests, steps, kind, refs) in cases {
        let temp = tempfile::tempdir().unwrap();
        let expected = steps.len() as u64;
        AttributionFixture::new(requests).write(temp.path(), &steps, expected);
        let recordings = tempfile::tempdir().unwrap();
        let out = run(
            temp.path(),
            &[
                "browser", "record", "steps", "--out", ".", "--save", "merged",
            ],
            Some(recordings.path()),
        );
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        let saved = json(&out)["saved"].clone();
        let path = saved["recording_path"]
            .as_str()
            .unwrap_or_else(|| panic!("no recording saved: {saved}"));
        let document: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        let steps = document["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 1, "{steps:?}");
        assert_eq!(steps[0]["action"]["type"], kind);
        let candidates: Vec<Value> = steps[0]["request_wait_candidates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|candidate| candidate["request_refs"][0].clone())
            .collect();
        assert_eq!(Value::Array(candidates), refs);
    }
}

#[test]
fn a_missing_attribution_journal_fails_summary_export_and_save() {
    let temp = tempfile::tempdir().unwrap();
    AttributionFixture::new(2).write(temp.path(), &complete_recording(), 4);
    fs::remove_file(temp.path().join("evidence/attribution.jsonl")).unwrap();
    let sentinel = b"old walkthrough bytes";
    fs::write(temp.path().join("walkthrough.md"), sentinel).unwrap();
    let recordings = tempfile::tempdir().unwrap();

    let summary = run(
        temp.path(),
        &["browser", "record", "summary", "--out", "."],
        None,
    );
    assert_eq!(summary.status.code(), Some(0), "{summary:?}");
    let summary = json(&summary);
    assert_eq!(summary["needs_review"], true);
    assert_eq!(summary["evidence_integrity"]["consistent"], false);
    assert!(
        summary["evidence_integrity"]["problems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|problem| problem
                .as_str()
                .unwrap()
                .contains("evidence/attribution.jsonl is missing")),
        "{summary}"
    );

    assert_evidence_refused(temp.path(), recordings.path(), sentinel);
}

#[test]
fn a_missing_initiator_journal_fails_export_and_save() {
    let temp = tempfile::tempdir().unwrap();
    AttributionFixture::new(2).write(temp.path(), &complete_recording(), 4);
    fs::remove_file(temp.path().join("evidence/initiator.jsonl")).unwrap();
    let sentinel = b"old walkthrough bytes";
    fs::write(temp.path().join("walkthrough.md"), sentinel).unwrap();
    let recordings = tempfile::tempdir().unwrap();

    let summary = run(
        temp.path(),
        &["browser", "record", "summary", "--out", "."],
        None,
    );
    let summary = json(&summary);
    assert_eq!(summary["needs_review"], true);
    assert!(
        summary["evidence_integrity"]["problems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|problem| problem
                .as_str()
                .unwrap()
                .contains("evidence/initiator.jsonl is missing")),
        "{summary}"
    );

    assert_evidence_refused(temp.path(), recordings.path(), sentinel);
}

#[test]
fn a_dropped_network_group_line_fails_export_and_save() {
    let temp = tempfile::tempdir().unwrap();
    AttributionFixture::new(2).write(temp.path(), &complete_recording(), 4);
    // The manifest records two requests, but the folded projection lost one.
    let group = json!({"id": "req-1", "step_id": 1, "count": 1, "member_count": 1,
        "members": ["req-1"], "members_truncated": false, "stack_ref": "stack-1",
        "request": {"method": "POST", "url": "https://example.test/api"},
        "response": {"status": 200}, "body_status": "ok",
        "attribution": {"state": "assigned", "confidence": "medium", "reasons": ["same_frame"]}});
    fs::write(
        temp.path().join("evidence/network.jsonl"),
        group.to_string() + "\n",
    )
    .unwrap();
    let sentinel = b"old walkthrough bytes";
    fs::write(temp.path().join("walkthrough.md"), sentinel).unwrap();
    let recordings = tempfile::tempdir().unwrap();

    let summary = run(
        temp.path(),
        &["browser", "record", "summary", "--out", "."],
        None,
    );
    let summary = json(&summary);
    assert_eq!(summary["needs_review"], true);
    assert!(
        summary["evidence_integrity"]["problems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|problem| problem
                .as_str()
                .unwrap()
                .contains("evidence/network.jsonl folds 1 requests but manifest records 2")),
        "{summary}"
    );

    assert_evidence_refused(temp.path(), recordings.path(), sentinel);
}

#[test]
fn a_corrupt_network_line_fails_export_and_save() {
    let temp = tempfile::tempdir().unwrap();
    AttributionFixture::new(2).write(temp.path(), &complete_recording(), 4);
    let text = fs::read_to_string(temp.path().join("evidence/network.jsonl")).unwrap();
    fs::write(
        temp.path().join("evidence/network.jsonl"),
        format!("{text}{{\"id\":\"req-2\""),
    )
    .unwrap();
    let sentinel = b"old walkthrough bytes";
    fs::write(temp.path().join("walkthrough.md"), sentinel).unwrap();
    let recordings = tempfile::tempdir().unwrap();

    let summary = run(
        temp.path(),
        &["browser", "record", "summary", "--out", "."],
        None,
    );
    let summary = json(&summary);
    assert_eq!(summary["needs_review"], true);
    assert!(
        summary["evidence_integrity"]["problems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|problem| problem
                .as_str()
                .unwrap()
                .contains("evidence/network.jsonl line 2 is not valid JSON")),
        "{summary}"
    );

    assert_evidence_refused(temp.path(), recordings.path(), sentinel);
}

#[test]
fn a_missing_member_stack_fails_export_and_save() {
    let temp = tempfile::tempdir().unwrap();
    AttributionFixture::new(2).write(temp.path(), &complete_recording(), 4);
    // The second request's own decision cites a stack the journal lost, even
    // though the group head still has its own stack.
    let path = temp.path().join("evidence/attribution.jsonl");
    let rows: Vec<String> = (1..=2u64)
        .map(|id| {
            let evidence = if id == 2 {
                json!(["stack-2"])
            } else {
                json!([])
            };
            json!({"schema": 1, "request_ref": format!("req-{id}"), "state": "assigned",
                "step_id": 1, "confidence": "medium", "reasons": ["same_frame"],
                "evidence_refs": evidence, "candidates": [], "candidates_total": 0,
                "candidates_truncated": false, "policy_version": "action-window-1",
                "revision": 2, "final": true})
            .to_string()
        })
        .collect();
    fs::write(&path, rows.join("\n") + "\n").unwrap();
    let sentinel = b"old walkthrough bytes";
    fs::write(temp.path().join("walkthrough.md"), sentinel).unwrap();
    let recordings = tempfile::tempdir().unwrap();

    let summary = run(
        temp.path(),
        &["browser", "record", "summary", "--out", "."],
        None,
    );
    let summary = json(&summary);
    assert_eq!(summary["needs_review"], true);
    assert!(
        summary["evidence_integrity"]["problems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|problem| problem.as_str().unwrap().contains("cites stack-2")),
        "{summary}"
    );

    assert_evidence_refused(temp.path(), recordings.path(), sentinel);
}

#[test]
fn a_missing_final_revision_fails_export_and_save() {
    let temp = tempfile::tempdir().unwrap();
    AttributionFixture::new(2).write(temp.path(), &complete_recording(), 4);
    // Keep the request ref but drop the final revision, as a copied directory
    // that lost revision 2 would look.
    let path = temp.path().join("evidence/attribution.jsonl");
    let rows: Vec<String> = (1..=2u64)
        .map(|id| {
            let (revision, final_) = if id == 2 { (1, false) } else { (2, true) };
            json!({"schema": 1, "request_ref": format!("req-{id}"), "state": "assigned",
                "step_id": 1, "confidence": "medium", "reasons": ["same_frame"],
                "evidence_refs": [], "candidates": [], "candidates_total": 0,
                "candidates_truncated": false, "policy_version": "action-window-1",
                "revision": revision, "final": final_})
            .to_string()
        })
        .collect();
    fs::write(&path, rows.join("\n") + "\n").unwrap();
    let sentinel = b"old walkthrough bytes";
    fs::write(temp.path().join("walkthrough.md"), sentinel).unwrap();
    let recordings = tempfile::tempdir().unwrap();

    let summary = run(
        temp.path(),
        &["browser", "record", "summary", "--out", "."],
        None,
    );
    let summary = json(&summary);
    assert_eq!(summary["needs_review"], true);
    assert!(
        summary["evidence_integrity"]["problems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|problem| problem
                .as_str()
                .unwrap()
                .contains("without a final revision")),
        "{summary}"
    );

    assert_evidence_refused(temp.path(), recordings.path(), sentinel);
}

#[test]
fn a_dangling_candidate_intent_fails_export_and_save() {
    let temp = tempfile::tempdir().unwrap();
    AttributionFixture::new(2).write(temp.path(), &complete_recording(), 4);
    let path = temp.path().join("evidence/attribution.jsonl");
    let rows: Vec<String> = (1..=2u64)
        .map(|id| {
            let candidates = if id == 2 {
                json!([{"intent_ref": "intent-9", "step_id": 1}])
            } else {
                json!([])
            };
            json!({"schema": 1, "request_ref": format!("req-{id}"), "state": "assigned",
                "step_id": 1, "confidence": "medium", "reasons": ["same_frame"],
                "evidence_refs": [], "candidates": candidates, "candidates_total": 1,
                "candidates_truncated": false, "policy_version": "action-window-1",
                "revision": 2, "final": true})
            .to_string()
        })
        .collect();
    fs::write(&path, rows.join("\n") + "\n").unwrap();
    let sentinel = b"old walkthrough bytes";
    fs::write(temp.path().join("walkthrough.md"), sentinel).unwrap();
    let recordings = tempfile::tempdir().unwrap();

    let summary = run(
        temp.path(),
        &["browser", "record", "summary", "--out", "."],
        None,
    );
    let summary = json(&summary);
    assert_eq!(summary["needs_review"], true);
    assert!(
        summary["evidence_integrity"]["problems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|problem| problem.as_str().unwrap().contains("cites intent intent-9")),
        "{summary}"
    );

    assert_evidence_refused(temp.path(), recordings.path(), sentinel);
}

#[test]
fn a_network_projection_that_disagrees_with_the_final_decision_fails() {
    let temp = tempfile::tempdir().unwrap();
    AttributionFixture::new(2).write(temp.path(), &complete_recording(), 4);
    // The folded projection still says assigned while the final decision says
    // the request was never assigned to the step.
    let path = temp.path().join("evidence/network.jsonl");
    let mut group: Value = serde_json::from_str(fs::read_to_string(&path).unwrap().trim()).unwrap();
    group["attribution"]["state"] = json!("unassigned");
    group["attribution"]["step_id"] = Value::Null;
    fs::write(&path, group.to_string() + "\n").unwrap();
    let sentinel = b"old walkthrough bytes";
    fs::write(temp.path().join("walkthrough.md"), sentinel).unwrap();
    let recordings = tempfile::tempdir().unwrap();

    let summary = run(
        temp.path(),
        &["browser", "record", "summary", "--out", "."],
        None,
    );
    let summary = json(&summary);
    assert_eq!(summary["needs_review"], true);
    assert!(
        summary["evidence_integrity"]["problems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|problem| {
                let problem = problem.as_str().unwrap();
                problem.contains("group req-1 has attribution state=")
                    && problem.contains("unassigned")
            }),
        "{summary}"
    );

    assert_evidence_refused(temp.path(), recordings.path(), sentinel);
}

#[test]
fn a_projection_top_level_step_that_disagrees_with_the_final_decision_fails() {
    let temp = tempfile::tempdir().unwrap();
    AttributionFixture::new(2).write(temp.path(), &complete_recording(), 4);
    // Consumers read the top-level `step_id`, so a projection that points the
    // request at another step while the nested attribution and the final
    // decision still say step 1 must be rejected.
    let path = temp.path().join("evidence/network.jsonl");
    let mut group: Value = serde_json::from_str(fs::read_to_string(&path).unwrap().trim()).unwrap();
    group["step_id"] = json!(2);
    fs::write(&path, group.to_string() + "\n").unwrap();
    let sentinel = b"old walkthrough bytes";
    fs::write(temp.path().join("walkthrough.md"), sentinel).unwrap();
    let recordings = tempfile::tempdir().unwrap();

    let summary = run(
        temp.path(),
        &["browser", "record", "summary", "--out", "."],
        None,
    );
    let summary = json(&summary);
    assert_eq!(summary["needs_review"], true);
    assert!(
        summary["evidence_integrity"]["problems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|problem| {
                let problem = problem.as_str().unwrap();
                problem.contains("group req-1 has top-level step_id=")
                    && problem.contains("final decision has step_id=1")
            }),
        "{summary}"
    );

    assert_evidence_refused(temp.path(), recordings.path(), sentinel);
}

#[test]
fn a_projection_evidence_ref_that_does_not_exist_fails() {
    let temp = tempfile::tempdir().unwrap();
    AttributionFixture::new(2).write(temp.path(), &complete_recording(), 4);
    // Point both the projection and the decision at a stack no initiator
    // journal records. Only checking that a decision cites a ref is not
    // enough; the ref must resolve.
    let decision_path = temp.path().join("evidence/attribution.jsonl");
    let rows: Vec<String> = (1..=2u64)
        .map(|id| {
            let evidence = if id == 1 {
                json!(["missing-stack"])
            } else {
                json!([])
            };
            json!({"schema": 1, "request_ref": format!("req-{id}"), "state": "assigned",
                "step_id": 1, "confidence": "medium", "reasons": ["same_frame"],
                "evidence_refs": evidence, "candidates": [], "candidates_total": 0,
                "candidates_truncated": false, "policy_version": "action-window-1",
                "revision": 2, "final": true})
            .to_string()
        })
        .collect();
    fs::write(&decision_path, rows.join("\n") + "\n").unwrap();
    let group_path = temp.path().join("evidence/network.jsonl");
    let mut group: Value =
        serde_json::from_str(fs::read_to_string(&group_path).unwrap().trim()).unwrap();
    group["attribution"]["evidence_refs"] = json!(["missing-stack"]);
    fs::write(&group_path, group.to_string() + "\n").unwrap();
    let sentinel = b"old walkthrough bytes";
    fs::write(temp.path().join("walkthrough.md"), sentinel).unwrap();
    let recordings = tempfile::tempdir().unwrap();

    let summary = run(
        temp.path(),
        &["browser", "record", "summary", "--out", "."],
        None,
    );
    let summary = json(&summary);
    assert_eq!(summary["needs_review"], true);
    assert!(
        summary["evidence_integrity"]["problems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|problem| problem.as_str().unwrap().contains("cites missing-stack")),
        "{summary}"
    );

    assert_evidence_refused(temp.path(), recordings.path(), sentinel);
}

#[test]
fn a_member_evidence_ref_that_belongs_to_another_request_fails() {
    let temp = tempfile::tempdir().unwrap();
    AttributionFixture::new(2).write(temp.path(), &complete_recording(), 4);
    // `req-2` cites `stack-1`, which resolves but belongs to `req-1`. A member
    // past the group head must not borrow a neighbour's stack either.
    let path = temp.path().join("evidence/attribution.jsonl");
    let rows: Vec<String> = (1..=2u64)
        .map(|id| {
            let evidence = if id == 2 {
                json!(["stack-1"])
            } else {
                json!([])
            };
            json!({"schema": 1, "request_ref": format!("req-{id}"), "state": "assigned",
                "step_id": 1, "confidence": "medium", "reasons": ["same_frame"],
                "evidence_refs": evidence, "candidates": [], "candidates_total": 0,
                "candidates_truncated": false, "policy_version": "action-window-1",
                "revision": 2, "final": true})
            .to_string()
        })
        .collect();
    fs::write(&path, rows.join("\n") + "\n").unwrap();
    let sentinel = b"old walkthrough bytes";
    fs::write(temp.path().join("walkthrough.md"), sentinel).unwrap();
    let recordings = tempfile::tempdir().unwrap();

    let summary = run(
        temp.path(),
        &["browser", "record", "summary", "--out", "."],
        None,
    );
    let summary = json(&summary);
    assert_eq!(summary["needs_review"], true);
    assert!(
        summary["evidence_integrity"]["problems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|problem| {
                let problem = problem.as_str().unwrap();
                problem.contains("attribution for req-2 cites stack-1")
                    && problem.contains("belongs to req-1")
            }),
        "{summary}"
    );

    assert_evidence_refused(temp.path(), recordings.path(), sentinel);
}

#[test]
fn a_projection_stack_ref_that_belongs_to_another_request_fails() {
    let temp = tempfile::tempdir().unwrap();
    AttributionFixture::new(2).write(temp.path(), &complete_recording(), 4);
    // Give `req-2` its own stack, then point the folded group head (`req-1`)
    // at that stack. It resolves, but it is another request's evidence.
    let initiators = temp.path().join("evidence/initiator.jsonl");
    let mut rows = fs::read_to_string(&initiators).unwrap();
    rows.push_str("{\"ref\":\"stack-2\",\"status\":\"complete\"}\n");
    fs::write(&initiators, rows).unwrap();
    let manifest_path = temp.path().join("manifest.json");
    let mut manifest: Value =
        serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
    manifest["request_attribution"]["counts"]["stacks"] = json!(2);
    fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
    let starts_path = temp.path().join("evidence/network-requests.jsonl");
    let starts: Vec<String> = fs::read_to_string(&starts_path)
        .unwrap()
        .lines()
        .map(|line| {
            let mut row: Value = serde_json::from_str(line).unwrap();
            if row["ref"] == "req-2" {
                row["stack_ref"] = json!("stack-2");
            }
            row.to_string()
        })
        .collect();
    fs::write(&starts_path, starts.join("\n") + "\n").unwrap();
    let decisions_path = temp.path().join("evidence/attribution.jsonl");
    let decisions: Vec<String> = fs::read_to_string(&decisions_path)
        .unwrap()
        .lines()
        .map(|line| {
            let mut row: Value = serde_json::from_str(line).unwrap();
            if row["request_ref"] == "req-2" {
                row["evidence_refs"] = json!(["stack-2"]);
            }
            row.to_string()
        })
        .collect();
    fs::write(&decisions_path, decisions.join("\n") + "\n").unwrap();
    let group_path = temp.path().join("evidence/network.jsonl");
    let mut group: Value =
        serde_json::from_str(fs::read_to_string(&group_path).unwrap().trim()).unwrap();
    group["stack_ref"] = json!("stack-2");
    fs::write(&group_path, group.to_string() + "\n").unwrap();
    let sentinel = b"old walkthrough bytes";
    fs::write(temp.path().join("walkthrough.md"), sentinel).unwrap();
    let recordings = tempfile::tempdir().unwrap();

    let summary = run(
        temp.path(),
        &["browser", "record", "summary", "--out", "."],
        None,
    );
    let summary = json(&summary);
    assert_eq!(summary["needs_review"], true);
    assert!(
        summary["evidence_integrity"]["problems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|problem| {
                let problem = problem.as_str().unwrap();
                problem.contains("group req-1 has top-level stack_ref=\"stack-2\"")
                    && problem.contains("start row records \"stack-1\"")
            }),
        "{summary}"
    );

    assert_evidence_refused(temp.path(), recordings.path(), sentinel);
}

fn run(dir: &Path, args: &[&str], recordings: Option<&Path>) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_aad"));
    command.current_dir(dir).args(args);
    if let Some(recordings) = recordings {
        command.env("AAD_RECORDINGS_DIR", recordings);
    }
    command.output().unwrap()
}

fn json(out: &std::process::Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|_| {
        panic!(
            "not JSON: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

fn complete_recording() -> Vec<Value> {
    vec![
        baseline(),
        click(1, "Draft"),
        click(2, "Review"),
        click(3, "Confirm"),
    ]
}

#[test]
fn an_intact_recording_keeps_every_click_and_writes_the_same_walkthrough() {
    let temp = tempfile::tempdir().unwrap();
    write_recording(temp.path(), &complete_recording(), 4);

    let summary = run(
        temp.path(),
        &["browser", "record", "summary", "--out", "."],
        None,
    );
    assert_eq!(summary.status.code(), Some(0), "{summary:?}");
    let summary = json(&summary);
    assert_eq!(summary["status"], "complete");
    assert_eq!(summary["steps"], 4);
    assert_eq!(summary["needs_review"], false);
    assert!(summary.get("integrity").is_none());

    let export = run(
        temp.path(),
        &["browser", "record", "export", "--out", "."],
        None,
    );
    assert_eq!(export.status.code(), Some(0), "{export:?}");
    let walkthrough = fs::read_to_string(temp.path().join("walkthrough.md")).unwrap();
    for heading in [
        "## 0.",
        "## 1. 点击「Draft」",
        "## 2. 点击「Review」",
        "## 3. 点击「Confirm」",
    ] {
        assert!(
            walkthrough.contains(heading),
            "missing {heading}: {walkthrough}"
        );
    }

    let steps = run(
        temp.path(),
        &["browser", "record", "steps", "--out", "."],
        None,
    );
    assert_eq!(steps.status.code(), Some(0), "{steps:?}");
    let steps = json(&steps);
    assert_eq!(steps["count"], 3);
    assert_eq!(steps["skipped"], json!([]));
}

#[test]
fn a_deleted_middle_row_is_reported_and_never_becomes_a_draft() {
    let temp = tempfile::tempdir().unwrap();
    let mut rows = complete_recording();
    rows.remove(2);
    write_recording(temp.path(), &rows, 4);
    let sentinel = b"old walkthrough bytes";
    fs::write(temp.path().join("walkthrough.md"), sentinel).unwrap();
    let recordings = tempfile::tempdir().unwrap();

    let summary = run(
        temp.path(),
        &["browser", "record", "summary", "--out", "."],
        None,
    );
    assert_eq!(summary.status.code(), Some(0), "{summary:?}");
    let summary = json(&summary);
    assert_eq!(summary["status"], "complete");
    assert_eq!(summary["steps"], 4);
    assert_eq!(summary["needs_review"], true);
    assert_eq!(
        summary["integrity"],
        json!({"code": "RECORDING.STEPS_INCONSISTENT", "file": "steps.jsonl",
            "expected": 4, "actual": 3, "missing_count": 1, "missing_ids": [2],
            "missing_ids_truncated": false, "ordered": false})
    );

    for args in [
        vec!["browser", "record", "export", "--out", "."],
        vec!["browser", "record", "steps", "--out", "."],
        vec![
            "browser", "record", "steps", "--out", ".", "--save", "missing",
        ],
    ] {
        let out = run(temp.path(), &args, Some(recordings.path()));
        assert_eq!(out.status.code(), Some(1), "{args:?} {out:?}");
        let body = json(&out);
        assert_eq!(body["error"]["code"], "RECORDING.STEPS_INCONSISTENT");
        assert_eq!(body["error"]["missing_ids"], json!([2]));
        assert!(body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("complete copy of the original recording directory"));
    }
    assert_eq!(
        fs::read(temp.path().join("walkthrough.md")).unwrap(),
        sentinel,
        "a failed export must leave the old walkthrough untouched"
    );
    assert_eq!(fs::read_dir(recordings.path()).unwrap().count(), 0);
}

#[test]
fn a_deleted_last_row_is_reported_as_the_final_id() {
    let temp = tempfile::tempdir().unwrap();
    let mut rows = complete_recording();
    rows.pop();
    write_recording(temp.path(), &rows, 4);

    let summary = run(
        temp.path(),
        &["browser", "record", "summary", "--out", "."],
        None,
    );
    let summary = json(&summary);
    assert_eq!(summary["needs_review"], true);
    assert_eq!(summary["integrity"]["missing_count"], 1);
    assert_eq!(summary["integrity"]["missing_ids"], json!([3]));

    let steps = run(
        temp.path(),
        &["browser", "record", "steps", "--out", "."],
        None,
    );
    assert_eq!(steps.status.code(), Some(1));
    assert_eq!(
        json(&steps)["error"]["code"],
        "RECORDING.STEPS_INCONSISTENT"
    );
}

#[test]
fn duplicate_ids_with_the_same_row_count_are_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let rows = vec![
        baseline(),
        click(1, "Draft"),
        click(1, "Draft"),
        click(3, "Confirm"),
    ];
    write_recording(temp.path(), &rows, 4);

    let summary = run(
        temp.path(),
        &["browser", "record", "summary", "--out", "."],
        None,
    );
    let summary = json(&summary);
    assert_eq!(summary["steps"], 4);
    assert_eq!(summary["needs_review"], true);
    assert_eq!(summary["integrity"]["actual"], 4);
    assert_eq!(summary["integrity"]["missing_count"], 1);
    assert_eq!(summary["integrity"]["missing_ids"], json!([2]));

    let export = run(
        temp.path(),
        &["browser", "record", "export", "--out", "."],
        None,
    );
    assert_eq!(export.status.code(), Some(1));
    assert_eq!(
        json(&export)["error"]["code"],
        "RECORDING.STEPS_INCONSISTENT"
    );
}

#[test]
fn out_of_range_ids_are_rejected_and_the_gap_is_named() {
    let temp = tempfile::tempdir().unwrap();
    let rows = vec![
        baseline(),
        click(1, "Draft"),
        click(2, "Review"),
        click(5, "Confirm"),
    ];
    write_recording(temp.path(), &rows, 4);
    let sentinel = b"old walkthrough bytes";
    fs::write(temp.path().join("walkthrough.md"), sentinel).unwrap();
    let recordings = tempfile::tempdir().unwrap();

    let summary = run(
        temp.path(),
        &["browser", "record", "summary", "--out", "."],
        None,
    );
    let summary = json(&summary);
    assert_eq!(summary["steps"], 4);
    assert_eq!(summary["needs_review"], true);
    assert_eq!(summary["integrity"]["actual"], 4);
    assert_eq!(summary["integrity"]["missing_count"], 1);
    assert_eq!(summary["integrity"]["missing_ids"], json!([3]));
    assert_eq!(summary["integrity"]["missing_ids_truncated"], false);

    for args in [
        vec!["browser", "record", "export", "--out", "."],
        vec!["browser", "record", "steps", "--out", "."],
        vec![
            "browser",
            "record",
            "steps",
            "--out",
            ".",
            "--save",
            "out-of-range",
        ],
    ] {
        let out = run(temp.path(), &args, Some(recordings.path()));
        assert_eq!(out.status.code(), Some(1), "{args:?} {out:?}");
        let body = json(&out);
        assert_eq!(body["error"]["code"], "RECORDING.STEPS_INCONSISTENT");
        assert_eq!(body["error"]["missing_count"], 1);
        assert_eq!(body["error"]["missing_ids"], json!([3]));
        assert_eq!(body["error"]["missing_ids_truncated"], false);
    }
    assert_eq!(
        fs::read(temp.path().join("walkthrough.md")).unwrap(),
        sentinel
    );
    assert_eq!(fs::read_dir(recordings.path()).unwrap().count(), 0);
}

#[test]
fn a_huge_manifest_count_against_a_small_file_finishes_and_reports_the_exact_shortfall() {
    let temp = tempfile::tempdir().unwrap();
    write_recording(temp.path(), &complete_recording(), u64::MAX);
    let sentinel = b"old walkthrough bytes";
    fs::write(temp.path().join("walkthrough.md"), sentinel).unwrap();
    let recordings = tempfile::tempdir().unwrap();

    let summary = run(
        temp.path(),
        &["browser", "record", "summary", "--out", "."],
        None,
    );
    assert_eq!(summary.status.code(), Some(0), "{summary:?}");
    let summary = json(&summary);
    assert_eq!(summary["steps"], json!(u64::MAX));
    assert_eq!(summary["needs_review"], true);
    assert_eq!(summary["integrity"]["expected"], json!(u64::MAX));
    assert_eq!(summary["integrity"]["actual"], 4);
    assert_eq!(summary["integrity"]["missing_count"], json!(u64::MAX - 4));
    assert_eq!(
        summary["integrity"]["missing_ids"]
            .as_array()
            .unwrap()
            .len(),
        64
    );
    assert_eq!(summary["integrity"]["missing_ids"][0], 4);
    assert_eq!(summary["integrity"]["missing_ids_truncated"], true);

    for args in [
        vec!["browser", "record", "export", "--out", "."],
        vec!["browser", "record", "steps", "--out", "."],
        vec!["browser", "record", "steps", "--out", ".", "--save", "huge"],
    ] {
        let out = run(temp.path(), &args, Some(recordings.path()));
        assert_eq!(out.status.code(), Some(1), "{args:?} {out:?}");
        let body = json(&out);
        assert_eq!(body["error"]["code"], "RECORDING.STEPS_INCONSISTENT");
        assert_eq!(body["error"]["missing_count"], json!(u64::MAX - 4));
        assert_eq!(body["error"]["missing_ids"].as_array().unwrap().len(), 64);
        assert_eq!(body["error"]["missing_ids_truncated"], true);
    }
    assert_eq!(
        fs::read(temp.path().join("walkthrough.md")).unwrap(),
        sentinel
    );
    assert_eq!(fs::read_dir(recordings.path()).unwrap().count(), 0);
}

#[test]
fn a_large_gap_is_reported_with_a_bounded_id_list() {
    let temp = tempfile::tempdir().unwrap();
    write_recording(temp.path(), &[baseline()], 10_000);

    let summary = run(
        temp.path(),
        &["browser", "record", "summary", "--out", "."],
        None,
    );
    let summary = json(&summary);
    assert_eq!(summary["needs_review"], true);
    assert_eq!(summary["integrity"]["expected"], 10_000);
    assert_eq!(summary["integrity"]["actual"], 1);
    assert_eq!(summary["integrity"]["missing_count"], 9_999);
    assert_eq!(
        summary["integrity"]["missing_ids"]
            .as_array()
            .unwrap()
            .len(),
        64
    );
    assert_eq!(summary["integrity"]["missing_ids"][0], 1);
    assert_eq!(summary["integrity"]["missing_ids_truncated"], true);

    let steps = run(
        temp.path(),
        &["browser", "record", "steps", "--out", "."],
        None,
    );
    assert_eq!(steps.status.code(), Some(1));
    let body = json(&steps);
    assert_eq!(body["error"]["missing_count"], 9_999);
    assert_eq!(body["error"]["missing_ids_truncated"], true);
    assert!(body["error"]["message"]
        .as_str()
        .unwrap()
        .contains("missing 9999 step ids"));
}

fn active_manifest(checkpoints: bool) -> Value {
    json!({"kind": "BrowserRecording", "version": 1, "session_id": "s", "status": "recording",
        "started_ms": 0, "updated_ms": 0,
        "options": {"port": 1, "page": "page"}, "pid": 1, "steps": 0, "bytes": 0,
        "gaps": 0, "filtered_requests": {}, "checkpoints": checkpoints})
}

fn write_active(dir: &Path, checkpoints: bool) {
    fs::write(
        dir.join("manifest.json"),
        serde_json::to_string_pretty(&active_manifest(checkpoints)).unwrap(),
    )
    .unwrap();
}

#[test]
fn a_note_only_mark_is_still_a_plain_note() {
    let temp = tempfile::tempdir().unwrap();
    write_active(temp.path(), true);

    let out = run(
        temp.path(),
        &[
            "browser",
            "record",
            "mark",
            "--out",
            ".",
            "--note",
            "等到校验完成才继续",
        ],
        None,
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(json(&out)["mark_requested"], true);
    let commands = fs::read_to_string(temp.path().join("commands.jsonl")).unwrap();
    assert!(commands.contains("\"kind\":\"mark\""), "{commands}");
    assert!(commands.contains("等到校验完成才继续"), "{commands}");
}

#[test]
fn an_explicit_wait_on_a_recorder_without_checkpoints_is_refused_without_writing() {
    let temp = tempfile::tempdir().unwrap();
    write_active(temp.path(), false);

    let out = run(
        temp.path(),
        &[
            "browser",
            "record",
            "mark",
            "--out",
            ".",
            "--wait-name",
            "校验完成",
        ],
        None,
    );
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let body = json(&out);
    assert_eq!(body["error"]["code"], "RECORDING.CHECKPOINT_UNSUPPORTED");
    assert!(!temp.path().join("commands.jsonl").exists());
}

#[test]
fn wait_options_need_a_name_and_stay_in_range() {
    let temp = tempfile::tempdir().unwrap();
    write_active(temp.path(), true);

    for args in [
        vec!["browser", "record", "mark", "--out", "."],
        vec![
            "browser",
            "record",
            "mark",
            "--out",
            ".",
            "--wait-role",
            "status",
        ],
        vec![
            "browser",
            "record",
            "mark",
            "--out",
            ".",
            "--within-ms",
            "1000",
        ],
        vec![
            "browser",
            "record",
            "mark",
            "--out",
            ".",
            "--wait-name",
            "x",
            "--within-ms",
            "0",
        ],
        vec![
            "browser",
            "record",
            "mark",
            "--out",
            ".",
            "--wait-name",
            "x",
            "--within-ms",
            "30001",
        ],
    ] {
        let out = run(temp.path(), &args, None);
        assert_eq!(out.status.code(), Some(2), "{args:?} {out:?}");
    }
    assert!(!temp.path().join("commands.jsonl").exists());
}

#[test]
fn a_blank_wait_name_is_rejected_before_connecting() {
    let temp = tempfile::tempdir().unwrap();
    write_active(temp.path(), true);

    let out = run(
        temp.path(),
        &[
            "browser",
            "record",
            "mark",
            "--out",
            ".",
            "--wait-name",
            "   ",
        ],
        None,
    );
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(!temp.path().join("commands.jsonl").exists());
}

#[test]
fn a_bad_checkpoint_stops_steps_and_leaves_saved_products_alone() {
    let temp = tempfile::tempdir().unwrap();
    let rows = vec![
        baseline(),
        click(1, "开始校验"),
        step(
            2,
            "checkpoint",
            json!({"schema":1,"mark_id":"m2","note":null,"locator":{"name":"校验完成"},
                "within_ms":8000,"state":"bound","url":"about:blank"}),
        ),
        click(3, "继续"),
    ];
    write_recording(temp.path(), &rows, 4);
    let recordings = tempfile::tempdir().unwrap();

    let out = run(
        temp.path(),
        &[
            "browser",
            "record",
            "steps",
            "--out",
            ".",
            "--save",
            "bad",
            "--overwrite",
        ],
        Some(recordings.path()),
    );
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let body = json(&out);
    assert_eq!(body["error"]["code"], "RECORDING.CHECKPOINT_INVALID");
    assert_eq!(body["error"]["checkpoints"][0]["source_row"], 2);
    assert_eq!(
        body["error"]["checkpoints"][0]["reason"],
        "checkpoint page address cannot be replayed"
    );
    assert_eq!(
        fs::read_dir(recordings.path()).unwrap().count(),
        0,
        "a refused conversion must not write a recording or workflow"
    );
}

#[test]
fn a_non_string_checkpoint_role_stops_steps_and_keeps_saved_products() {
    let temp = tempfile::tempdir().unwrap();
    let rows = vec![
        baseline(),
        click(1, "开始校验"),
        step(
            2,
            "checkpoint",
            json!({"schema":1,"mark_id":"m2","note":null,
                "locator":{"role":42,"name":"校验完成"},
                "within_ms":8000,"state":"bound","url":"https://example.test/"}),
        ),
        click(3, "继续"),
    ];
    write_recording(temp.path(), &rows, 4);
    let recordings = tempfile::tempdir().unwrap();
    let workflow = recordings.path().join("keep.workflow.json");
    let recording = recordings.path().join("keep.recording.json");
    fs::write(&workflow, "{\"kept\":\"workflow\"}").unwrap();
    fs::write(&recording, "{\"kept\":\"recording\"}").unwrap();

    let out = run(
        temp.path(),
        &[
            "browser",
            "record",
            "steps",
            "--out",
            ".",
            "--save",
            "keep",
            "--overwrite",
        ],
        Some(recordings.path()),
    );
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let body = json(&out);
    assert_eq!(body["error"]["code"], "RECORDING.CHECKPOINT_INVALID");
    assert_eq!(body["error"]["checkpoints"][0]["source_row"], 2);
    assert_eq!(
        body["error"]["checkpoints"][0]["reason"],
        "checkpoint element role must be a string"
    );
    assert_eq!(
        fs::read_to_string(&workflow).unwrap(),
        "{\"kept\":\"workflow\"}",
        "a refused conversion must not replace the saved workflow"
    );
    assert_eq!(
        fs::read_to_string(&recording).unwrap(),
        "{\"kept\":\"recording\"}",
        "a refused conversion must not replace the saved recording"
    );
}
