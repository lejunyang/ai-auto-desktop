use serde_json::{json, Value};
use std::{fs, path::Path, process::Command};

fn workflow(right_hand_side: &str) -> Value {
    json!({
        "apiVersion": "ai-auto-desktop.dev/v1alpha1",
        "kind": "Workflow",
        "metadata": {"name": "set-variable-reference-check"},
        "variables": {
            "counter": {"schema": {"type": "integer"}, "mutable": true, "initial": 1}
        },
        "budgets": {"max_duration": "10s", "max_executed_steps": 2},
        "steps": [
            {"id": "increment", "type": "set", "assign": {"vars.counter": right_hand_side}},
            {"id": "done", "type": "return", "value": "${{ vars.counter }}"}
        ]
    })
}

fn cli(command: &str, path: &Path, exit_code: i32) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_aad"))
        .arg(command)
        .arg(path)
        .env_remove("AAD_CDP_PORT")
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(exit_code),
        "aad {command}: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn a_set_guard_can_skip_a_read_of_an_optional_variable() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("workflow.yaml");
    for guard in [
        "${{ 'optional' in vars }}",
        "${{ 'optional' in vars and vars.optional > 0 }}",
    ] {
        let mut descriptor = workflow("${{ vars.optional + 1 }}");
        descriptor["steps"][0]["if"] = json!(guard);
        for (declared, output, executed_steps) in [(false, 1, 1), (true, 6, 2)] {
            if declared {
                descriptor["variables"]["optional"] =
                    json!({"schema": {"type": "integer"}, "initial": 5});
            }
            fs::write(&path, serde_yaml::to_string(&descriptor).unwrap()).unwrap();
            assert_eq!(cli("validate", &path, 0)["status"], "valid", "{guard}");
            let run = cli("run", &path, 0);
            assert_eq!(run["status"], "succeeded", "{guard}");
            assert_eq!(run["output"], output, "{guard}");
            assert_eq!(run["executed_steps"], executed_steps, "{guard}");
        }
    }
}

#[test]
fn both_commands_report_misspelled_variables_before_execution() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("workflow.yaml");
    for expression in [
        "${{ vars.coutner + 1 }}",
        "${{ vars.coutner + 1 if True else vars.counter }}",
        "${{ True and vars.coutner + 1 }}",
    ] {
        fs::write(&path, serde_yaml::to_string(&workflow(expression)).unwrap()).unwrap();
        for command in ["validate", "run"] {
            let result = cli(command, &path, 1);
            assert_eq!(result["status"], "invalid", "{expression}");
            assert!(result.get("run_id").is_none(), "{expression}");
            assert!(result.get("executed_steps").is_none(), "{expression}");
            assert_eq!(
                result["error"]["code"], "DESCRIPTOR.INVALID",
                "{expression}"
            );
            let issues = result["error"]["issues"].as_array().unwrap();
            assert_eq!(issues.len(), 1, "{expression}");
            assert_eq!(issues[0]["path"], "$.steps[0].assign.vars.counter");
            let message = issues[0]["message"].as_str().unwrap();
            assert!(message.contains("increment"), "{message}");
            assert!(message.contains("coutner"), "{message}");
        }
    }
}
