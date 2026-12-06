use serde_json::{json, Value};
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

pub fn review(path: &Path) -> Result<Value, String> {
    let mut reader = BufReader::new(File::open(path).map_err(|err| err.to_string())?);
    if reader
        .fill_buf()
        .map_err(|err| err.to_string())?
        .starts_with(b"SQLite format 3\0")
    {
        aad_runtime::recovery::review(path).map_err(|err| err.message)
    } else {
        inspect(reader)
    }
}

fn inspect(mut input: impl BufRead) -> Result<Value, String> {
    let mut sequence = 0u64;
    let mut run = Value::Null;
    let mut digest = Value::Null;
    let mut last = Value::Null;
    let mut action = Value::Null;
    let mut failed = Value::Null;
    let mut terminal = None;
    let mut terminal_error = Value::Null;
    let mut torn = false;
    let mut line = Vec::new();
    let mut slowest = Vec::<(u64, Value)>::with_capacity(6);
    loop {
        line.clear();
        let size = input
            .by_ref()
            .take(4 * 1024 * 1024 + 1)
            .read_until(b'\n', &mut line)
            .map_err(|err| err.to_string())?;
        if size == 0 {
            break;
        }
        if size > 4 * 1024 * 1024 {
            return Err("journal event exceeds size limit".into());
        }
        if line.last() != Some(&b'\n') {
            torn = true;
            break;
        }
        sequence += 1;
        let event: Value = serde_json::from_slice(&line)
            .map_err(|_| format!("invalid event at line {sequence}"))?;
        let payload = &event["payload"];
        if event["kind"] != "RunEvent" || event["seq"] != sequence || terminal.is_some() {
            return Err(format!("invalid journal sequence at line {sequence}"));
        }
        if sequence == 1 {
            if event["type"] != "run.started"
                || !event["runId"].is_string()
                || !payload["plan_digest"].is_string()
            {
                return Err("missing run header".into());
            }
            run = event["runId"].clone();
            digest = payload["plan_digest"].clone();
        } else if event["runId"] != run {
            return Err("mixed run IDs".into());
        }
        if event["type"] == "step.finished" {
            if let (Some(elapsed), Some(id), Some(status)) = (
                payload["elapsed_ms"].as_u64(),
                payload["id"].as_str(),
                payload["status"].as_str(),
            ) {
                // Keep earlier steps first on ties. A loop may finish the
                // same step repeatedly, so retain the original event number.
                let index = slowest.partition_point(|(ms, _)| *ms >= elapsed);
                if index < 5 {
                    slowest.insert(
                        index,
                        (
                            elapsed,
                            json!({"step":id,"status":status,
                        "elapsed_ms":elapsed,"event":sequence}),
                        ),
                    );
                    slowest.truncate(5);
                }
            }
        }
        match event["type"].as_str() {
            Some("action.started") => {
                action = json!({"step":payload["id"],"uses":payload["uses"],"effect":"unknown"})
            }
            Some("action.finished") => action = Value::Null,
            Some("action.failed") => {
                action = Value::Null;
                let error = &payload["error"];
                let mut entry =
                    json!({"step":payload["id"],"code":error["code"],"effect":error["effect"]});
                // A wait that ran out carries the page condition and the
                // budget it missed; older journals have neither and read back
                // exactly as before.
                if let Some(message) = error["message"].as_str() {
                    entry["message"] = json!(message);
                }
                if let Some(wait) = error["details"].get("wait").filter(|wait| wait.is_object()) {
                    entry["wait"] = wait.clone();
                }
                failed = entry;
            }
            Some("step.finished") if payload["status"] == "succeeded" => {
                last = payload["id"].clone()
            }
            Some("run.finished") => {
                terminal = Some(payload["status"].clone());
                terminal_error = payload["error"].clone();
            }
            Some("run.failed") => {
                terminal = Some(json!("failed"));
                terminal_error = payload["error"].clone();
            }
            _ => {}
        }
    }
    if sequence == 0 {
        return Err("no complete journal header".into());
    }
    let slowest_steps: Vec<_> = slowest.into_iter().map(|(_, step)| step).collect();
    // Only the terminal error can say why the run stopped. A wait timeout that
    // a handler absorbed and the workflow continued past stays in
    // `last_action_error` as history but does not become the stop reason;
    // neither does a later error of another kind.
    let stopped_on_wait_timeout = terminal
        .as_ref()
        .and_then(Value::as_str)
        .is_some_and(|status| status != "succeeded")
        && terminal_error["details"]["wait"]["reason"] == "timeout";
    let mut result = json!({"run_id":run,"plan_digest":digest,"status":terminal.unwrap_or(json!("no_final_event")),
        "last_completed_step":last,"unconfirmed_action":action,"last_action_error":failed,
        "last_complete_event":sequence,"partial_final_line":torn,"slowest_steps":slowest_steps});
    if stopped_on_wait_timeout {
        result["stopped_because"] = json!("wait_timeout");
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    // A wait that ran out, as both `action.failed` and the terminal
    // `run.finished` error carry it.
    const WAIT_ERROR: &str = r#"{"code":"STEP.CHECK_FAILED","message":"wait_validation 等待「校验完成」出现，2 秒内未满足","effect":"not_applied","details":{"wait":{"reason":"timeout","budget_ms":2000,"field":"validation_complete","locator":{"name":"校验完成"},"property":"present","expected":true}}}"#;
    // A journal from before waits carried details: same failure, no wait.
    const OLD_ERROR: &str = r#"{"code":"STEP.CHECK_FAILED","message":"field validation_complete did not match the expected value","effect":"not_applied"}"#;
    // The workflow's cleanup wait runs out too, but its handler absorbs it.
    const CLEANUP_WAIT_ERROR: &str = r#"{"code":"STEP.CHECK_FAILED","message":"wait_cleanup 等待「清理完成」出现，2 秒内未满足","effect":"not_applied","details":{"wait":{"reason":"timeout","budget_ms":2000,"field":"cleanup_complete","locator":{"name":"清理完成"},"property":"present","expected":true}}}"#;

    fn event(seq: u64, kind: &str, payload: &str) -> String {
        format!(
            r#"{{"kind":"RunEvent","seq":{seq},"type":"{kind}","runId":"r","payload":{payload}}}"#
        )
    }

    fn inspect_events(events: &[String]) -> Value {
        inspect(format!("{}\n", events.join("\n")).as_bytes()).unwrap()
    }

    #[test]
    fn tolerates_only_a_torn_final_line_and_keeps_unknown_input_visible() {
        let header = r#"{"kind":"RunEvent","seq":1,"type":"run.started","runId":"r","payload":{"plan_digest":"digest"}}"#;
        let enter = r#"{"kind":"RunEvent","seq":2,"type":"action.started","runId":"r","payload":{"id":"submit","uses":"control.session.act@1"}}"#;
        let log = format!("{header}\n{enter}\n{{");
        let result = inspect(log.as_bytes()).unwrap();
        assert_eq!(result["unconfirmed_action"]["step"], "submit");
        assert_eq!(result["partial_final_line"], true);
        assert_eq!(result["status"], "no_final_event");
        assert!(inspect(log.replace("\"seq\":2", "\"seq\":3").as_bytes()).is_err());
        assert!(inspect(format!("{log}\n").as_bytes()).is_err());
    }

    #[test]
    fn a_wait_timeout_reads_back_the_condition_and_budget() {
        let events = [
            event(1, "run.started", r#"{"plan_digest":"d"}"#),
            event(
                2,
                "step.finished",
                r#"{"id":"rec1","status":"succeeded","elapsed_ms":120}"#,
            ),
            event(
                3,
                "action.started",
                r#"{"id":"wait_validation","uses":"control.session.read@1"}"#,
            ),
            event(
                4,
                "action.failed",
                &format!(
                    r#"{{"id":"wait_validation","uses":"control.session.read@1","error":{WAIT_ERROR}}}"#
                ),
            ),
            event(
                5,
                "step.finished",
                r#"{"id":"wait_validation","status":"failed","elapsed_ms":2001}"#,
            ),
            event(
                6,
                "run.finished",
                &format!(r#"{{"status":"failed","error":{WAIT_ERROR}}}"#),
            ),
        ];
        let result = inspect_events(&events);
        assert_eq!(result["status"], "failed");
        assert_eq!(result["last_completed_step"], "rec1");
        assert_eq!(result["stopped_because"], "wait_timeout");
        let error = &result["last_action_error"];
        assert_eq!(error["step"], "wait_validation");
        assert_eq!(error["code"], "STEP.CHECK_FAILED");
        assert_eq!(
            error["message"],
            "wait_validation 等待「校验完成」出现，2 秒内未满足"
        );
        assert_eq!(error["wait"]["reason"], "timeout");
        assert_eq!(error["wait"]["budget_ms"], 2000);
        assert_eq!(error["wait"]["field"], "validation_complete");
        assert_eq!(error["wait"]["locator"], json!({"name": "校验完成"}));
        assert_eq!(error["wait"]["property"], "present");
        assert_eq!(error["wait"]["expected"], true);
    }

    #[test]
    fn a_journal_from_before_wait_details_gains_no_stop_reason() {
        let events = [
            event(1, "run.started", r#"{"plan_digest":"d"}"#),
            event(
                2,
                "action.started",
                r#"{"id":"wait_validation","uses":"control.session.read@1"}"#,
            ),
            event(
                3,
                "action.failed",
                &format!(
                    r#"{{"id":"wait_validation","uses":"control.session.read@1","error":{OLD_ERROR}}}"#
                ),
            ),
            event(
                4,
                "step.finished",
                r#"{"id":"wait_validation","status":"failed","elapsed_ms":2001}"#,
            ),
            event(
                5,
                "run.finished",
                &format!(r#"{{"status":"failed","error":{OLD_ERROR}}}"#),
            ),
        ];
        let result = inspect_events(&events);
        assert_eq!(result["last_action_error"]["step"], "wait_validation");
        assert!(result["last_action_error"].get("wait").is_none());
        assert!(result.get("stopped_because").is_none());
    }

    #[test]
    fn an_absorbed_wait_timeout_that_the_workflow_continues_past_is_not_a_stop_reason() {
        let events = [
            event(1, "run.started", r#"{"plan_digest":"d"}"#),
            event(
                2,
                "action.started",
                r#"{"id":"wait_validation","uses":"control.session.read@1"}"#,
            ),
            event(
                3,
                "action.failed",
                &format!(
                    r#"{{"id":"wait_validation","uses":"control.session.read@1","error":{WAIT_ERROR}}}"#
                ),
            ),
            event(
                4,
                "handler.started",
                r#"{"id":"wait_validation","mode":"continue"}"#,
            ),
            event(
                5,
                "handler.finished",
                r#"{"id":"wait_validation","absorbed":true}"#,
            ),
            // An absorbed step emits no succeeded `step.finished`; the next
            // step's completion is what moves `last_completed_step` forward.
            event(
                6,
                "step.finished",
                r#"{"id":"rec2","status":"succeeded","elapsed_ms":40}"#,
            ),
            event(7, "run.finished", r#"{"status":"succeeded","error":null}"#),
        ];
        let result = inspect_events(&events);
        assert_eq!(result["status"], "succeeded");
        assert_eq!(result["last_completed_step"], "rec2");
        // The absorbed failure stays visible as history...
        assert_eq!(result["last_action_error"]["step"], "wait_validation");
        assert_eq!(result["last_action_error"]["wait"]["reason"], "timeout");
        // ...but it did not stop the run.
        assert!(result.get("stopped_because").is_none());
    }

    #[test]
    fn a_handler_that_returns_successfully_is_not_a_stop_reason() {
        let events = [
            event(1, "run.started", r#"{"plan_digest":"d"}"#),
            event(
                2,
                "action.started",
                r#"{"id":"wait_validation","uses":"control.session.read@1"}"#,
            ),
            event(
                3,
                "action.failed",
                &format!(
                    r#"{{"id":"wait_validation","uses":"control.session.read@1","error":{WAIT_ERROR}}}"#
                ),
            ),
            event(
                4,
                "handler.started",
                r#"{"id":"wait_validation","mode":"return"}"#,
            ),
            event(
                5,
                "handler.finished",
                r#"{"id":"wait_validation","absorbed":true}"#,
            ),
            event(6, "run.finished", r#"{"status":"succeeded","error":null}"#),
        ];
        let result = inspect_events(&events);
        assert_eq!(result["status"], "succeeded");
        assert!(result.get("stopped_because").is_none());
    }

    #[test]
    fn a_later_error_of_another_kind_is_the_stop_reason_not_the_absorbed_wait() {
        let later = r#"{"code":"CONTROL.NOT_FOUND","message":"missing","effect":"not_applied"}"#;
        let events = [
            event(1, "run.started", r#"{"plan_digest":"d"}"#),
            event(
                2,
                "action.started",
                r#"{"id":"wait_validation","uses":"control.session.read@1"}"#,
            ),
            event(
                3,
                "action.failed",
                &format!(
                    r#"{{"id":"wait_validation","uses":"control.session.read@1","error":{WAIT_ERROR}}}"#
                ),
            ),
            event(
                4,
                "handler.finished",
                r#"{"id":"wait_validation","absorbed":true}"#,
            ),
            event(
                5,
                "action.started",
                r#"{"id":"rec2","uses":"control.session.act@1"}"#,
            ),
            event(
                6,
                "action.failed",
                &format!(r#"{{"id":"rec2","uses":"control.session.act@1","error":{later}}}"#),
            ),
            event(
                7,
                "step.finished",
                r#"{"id":"rec2","status":"failed","elapsed_ms":30}"#,
            ),
            event(
                8,
                "run.finished",
                &format!(r#"{{"status":"failed","error":{later}}}"#),
            ),
        ];
        let result = inspect_events(&events);
        assert_eq!(result["status"], "failed");
        assert_eq!(result["last_action_error"]["step"], "rec2");
        assert!(result["last_action_error"].get("wait").is_none());
        assert!(result.get("stopped_because").is_none());
    }

    #[test]
    fn a_failed_body_with_an_absorbed_cleanup_timeout_still_stops_on_the_wait() {
        // The body wait is unhandled, so the run ends on it. The cleanup wait
        // that also runs out is absorbed by its own handler; it stays history
        // and must not hide why the run stopped.
        let events = [
            event(1, "run.started", r#"{"plan_digest":"d"}"#),
            event(
                2,
                "step.started",
                r#"{"id":"wait_main","type":"action","path":"$.steps[0]"}"#,
            ),
            event(
                3,
                "action.started",
                r#"{"id":"wait_main","uses":"control.session.read@1"}"#,
            ),
            event(
                4,
                "action.failed",
                &format!(
                    r#"{{"id":"wait_main","uses":"control.session.read@1","error":{WAIT_ERROR}}}"#
                ),
            ),
            event(
                5,
                "step.finished",
                r#"{"id":"wait_main","status":"failed","elapsed_ms":2001}"#,
            ),
            event(6, "cleanup.started", r#"{"id":"$workflow"}"#),
            event(
                7,
                "step.started",
                r#"{"id":"wait_cleanup","type":"action","path":"$.finally[0]"}"#,
            ),
            event(
                8,
                "action.started",
                r#"{"id":"wait_cleanup","uses":"control.session.read@1"}"#,
            ),
            event(
                9,
                "action.failed",
                &format!(
                    r#"{{"id":"wait_cleanup","uses":"control.session.read@1","error":{CLEANUP_WAIT_ERROR}}}"#
                ),
            ),
            event(
                10,
                "handler.started",
                r#"{"id":"wait_cleanup","mode":"continue"}"#,
            ),
            event(
                11,
                "handler.finished",
                r#"{"id":"wait_cleanup","absorbed":true}"#,
            ),
            event(12, "cleanup.finished", r#"{"id":"$workflow","ok":true}"#),
            event(
                13,
                "run.finished",
                &format!(r#"{{"status":"failed","error":{WAIT_ERROR}}}"#),
            ),
        ];
        let result = inspect_events(&events);
        assert_eq!(result["status"], "failed");
        assert_eq!(result["stopped_because"], "wait_timeout");
        // The absorbed cleanup failure remains the latest historical error.
        assert_eq!(result["last_action_error"]["step"], "wait_cleanup");
        assert_eq!(result["last_action_error"]["wait"]["reason"], "timeout");
    }

    // A provider that always reports the same wait running out, standing in for
    // the read step while the real engine and the real review path run.
    struct WaitProvider {
        manifest: aad_plugin::CapabilityManifest,
    }

    impl WaitProvider {
        fn new() -> Self {
            let actions = json!({
                "wait": {"contract_major": 1, "effect": {"default_class": "read_only"}}
            });
            let document = aad_plugin::manifest::document(
                "fixture",
                actions.as_object().cloned().unwrap_or_default(),
            );
            Self {
                manifest: aad_plugin::manifest::parse(&document).expect("fixture manifest"),
            }
        }
    }

    impl aad_runtime::Provider for WaitProvider {
        fn manifest(&self) -> &aad_plugin::CapabilityManifest {
            &self.manifest
        }

        fn invoke(
            &self,
            _action: &str,
            _args: Value,
            _timeout: Option<std::time::Duration>,
        ) -> Result<Value, aad_core::AutomationError> {
            let details = json!({"wait": {"reason": "timeout", "budget_ms": 2000,
                "field": "validation_complete", "locator": {"name": "校验完成"},
                "property": "present", "expected": true}});
            Err(aad_core::AutomationError::new(
                "STEP.CHECK_FAILED",
                "wait_validation 等待「校验完成」出现，2 秒内未满足",
            )
            .with_effect("not_applied")
            .with_details(details.as_object().cloned().unwrap_or_default()))
        }
    }

    #[test]
    fn a_real_run_and_review_report_the_body_wait_as_the_stop_reason() {
        let workflow = aad_core::compile_descriptor(
            json!({
                "apiVersion": "ai-auto-desktop.dev/v1alpha1",
                "kind": "Workflow",
                "metadata": {"name": "wait-stop-reason", "version": "1.0.0"},
                "budgets": {"max_duration": "30s", "max_executed_steps": 10},
                "steps": [{
                    "id": "wait_main", "type": "action", "uses": "fixture.wait@1", "with": {},
                    "effect": {"class": "read_only"}
                }],
                "finally": [{
                    "id": "wait_cleanup", "type": "action", "uses": "fixture.wait@1", "with": {},
                    "effect": {"class": "read_only"},
                    "on_error": {
                        "match": {"codes": ["STEP.CHECK_FAILED"]},
                        "steps": [],
                        "outcome": {"mode": "continue"}
                    }
                }]
            }),
            None,
        )
        .expect("fixture workflow compiles");

        let directory = tempfile::tempdir().unwrap();
        let journal = directory.path().join("run.ndjson");
        let sink = aad_runtime::NdjsonSink::new(std::fs::File::create(&journal).unwrap());
        let mut providers = aad_runtime::ProviderRegistry::new();
        providers.insert(std::sync::Arc::new(WaitProvider::new()));
        let run = aad_runtime::run(
            &workflow,
            aad_runtime::RunOptions::default()
                .with_providers(providers)
                .with_sink(std::sync::Arc::new(sink)),
        );
        assert_eq!(run.status, aad_runtime::RunStatus::Failed);
        assert_eq!(
            run.error.as_ref().unwrap().message,
            "wait_validation 等待「校验完成」出现，2 秒内未满足"
        );

        let result = review(&journal).unwrap();
        assert_eq!(result["status"], "failed");
        assert_eq!(result["stopped_because"], "wait_timeout");
        assert_eq!(result["last_action_error"]["step"], "wait_cleanup");
    }
}
