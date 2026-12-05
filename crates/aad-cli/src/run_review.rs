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
            Some("run.finished") => terminal = Some(payload["status"].clone()),
            Some("run.failed") => terminal = Some(json!("failed")),
            _ => {}
        }
    }
    if sequence == 0 {
        return Err("no complete journal header".into());
    }
    let slowest_steps: Vec<_> = slowest.into_iter().map(|(_, step)| step).collect();
    let mut result = json!({"run_id":run,"plan_digest":digest,"status":terminal.unwrap_or(json!("no_final_event")),
        "last_completed_step":last,"unconfirmed_action":action,"last_action_error":failed,
        "last_complete_event":sequence,"partial_final_line":torn,"slowest_steps":slowest_steps});
    if failed["wait"]["reason"] == "timeout" {
        result["stopped_because"] = json!("wait_timeout");
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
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
            r#"{"kind":"RunEvent","seq":1,"type":"run.started","runId":"r","payload":{"plan_digest":"d"}}"#,
            r#"{"kind":"RunEvent","seq":2,"type":"step.finished","runId":"r","payload":{"id":"rec1","status":"succeeded","elapsed_ms":120}}"#,
            r#"{"kind":"RunEvent","seq":3,"type":"action.started","runId":"r","payload":{"id":"wait_validation","uses":"control.session.read@1"}}"#,
            r#"{"kind":"RunEvent","seq":4,"type":"action.failed","runId":"r","payload":{"id":"wait_validation","uses":"control.session.read@1","error":{"code":"STEP.CHECK_FAILED","message":"wait_validation 等待「校验完成」出现，2 秒内未满足","effect":"not_applied","details":{"wait":{"reason":"timeout","budget_ms":2000,"field":"validation_complete","locator":{"name":"校验完成"},"property":"present","expected":true}}}}}"#,
            r#"{"kind":"RunEvent","seq":5,"type":"step.finished","runId":"r","payload":{"id":"wait_validation","status":"failed","elapsed_ms":2001}}"#,
            r#"{"kind":"RunEvent","seq":6,"type":"run.finished","runId":"r","payload":{"status":"failed"}}"#,
        ];
        let result = inspect(format!("{}\n", events.join("\n")).as_bytes()).unwrap();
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

        // A journal written before waits carried details keeps its fields and
        // gains neither a wait nor a stop reason.
        let old = r#"{"kind":"RunEvent","seq":4,"type":"action.failed","runId":"r","payload":{"id":"wait_validation","uses":"control.session.read@1","error":{"code":"STEP.CHECK_FAILED","message":"field validation_complete did not match the expected value","effect":"not_applied"}}}"#;
        let old_events: Vec<&str> = events
            .iter()
            .map(|event| if *event == events[3] { old } else { *event })
            .collect();
        let result = inspect(format!("{}\n", old_events.join("\n")).as_bytes()).unwrap();
        assert_eq!(result["last_action_error"]["step"], "wait_validation");
        assert!(result["last_action_error"].get("wait").is_none());
        assert!(result.get("stopped_because").is_none());
    }
}
