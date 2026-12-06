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
