//! Workflow descriptions and error reports through the real CLI and MCP server.
use aad_control::steps::{workflow, Step};
use serde_json::{json, Value};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

fn inspect(directory: &Path, args: &[&str], desktop: &str) -> Value {
    call(directory, args, desktop, "describe_workflow", 0)
}

fn call(directory: &Path, args: &[&str], desktop: &str, tool: &str, exit: i32) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_aad"))
        .args(args)
        .env("AAD_RECORDINGS_DIR", directory)
        .env("AAD_CONTROL_LEASE_DIR", directory.join("leases"))
        .env("XDG_SESSION_TYPE", desktop)
        .env_remove("AAD_CDP_PORT")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mcp = args[0] == "mcp";
    if mcp {
        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":tool,"arguments":{"name":"example"}}});
        writeln!(child.stdin.take().unwrap(), "{request}").unwrap();
    }
    let output = child.wait_with_output().unwrap();
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(exit), "{value}");
    if mcp {
        if tool == "describe_workflow" {
            assert_eq!(value["result"]["isError"], false, "{value}");
        }
        return serde_json::from_str(value["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap();
    }
    value
}

#[test]
fn preview_agrees_for_saved_actions_and_never_resolves_inputs() {
    let directory = tempfile::tempdir().unwrap();
    let app = json!({"provider":"desktop.linux_atspi","title":"Form"});
    let steps: Vec<Step> = serde_json::from_value(json!([
        {"id":"rec1","app":app,"locator":{"role":"entry","name":"Name"},
         "action":{"type":"click"}},
        {"id":"rec2","app":app,"locator":{"role":"entry","name":"Name","value":"private_match"},
         "action":{"type":"fill"},"input":{"name":"field","sensitive":true}},
        {"id":"rec3","app":app,"locator":{"name":"Enabled"},"action":{"type":"click"}},
        {"id":"rec4","app":app,"locator":{"name":"Enabled"},"action":{"type":"check","checked":true}},
        {"id":"rec5","app":app,"locator":{"name":"Done"},"check":{"present":true}},
        {"id":"canvas_element","app":app,"locator":{"name":"Canvas"},
         "action":{"type":"drag","fraction":{"fx":0.1,"fy":0.5}},"to":{"name":"Target"}},
        {"id":"other","app":{"provider":"custom.provider"},"locator":{"name":"Save"},
         "action":{"type":"click"}},
        {"id":"literal","app":app,"locator":{"name":"Name"},"action":{"type":"fill","value":"ordinary text"}},
        {"id":"choice","app":{"provider":"browser.cdp"},"locator":{"name":"Size"},
         "action":{"type":"select","option":"Large"}},
        {"id":"alias","app":app,"locator":{"name":"Name"},
         "action":{"type":"fill"},"input":{"name":"local"}},
        {"id":"size","app":app,"locator":{"role":"combo_box","name":"Size"},
         "action":{"type":"select","option":"Medium"}}
    ])).unwrap();
    let mut document = workflow("example", &steps).unwrap();
    document["steps"][1]["with"]["inputs"]["field"] = json!("private_binding");
    let alias = "${{ inputs['field'] }}";
    document["steps"][9]["with"]["inputs"]["local"] = json!(alias);
    let path = directory.path().join("example.workflow.json");
    std::fs::write(&path, document.to_string()).unwrap();

    let explanation = inspect(directory.path(), &["workflows", "example"], "x11");
    let plan = inspect(
        directory.path(),
        &[
            "run",
            "example",
            "--dry-run",
            "--execution",
            "background",
            "--inputs",
            r#"{"field":"private_run_value"}"#,
        ],
        "x11",
    );
    let mcp = inspect(
        directory.path(),
        &["mcp", "--execution", "background"],
        "x11",
    );
    assert_eq!(plan["plan_digest"], mcp["planDigest"]);
    assert_eq!(plan["steps"][0]["uses"], "control.session.act@1");
    assert_eq!(explanation["actions"][0]["action"], "act");
    assert_eq!(mcp["actions"][0]["action"], "click");
    assert_eq!(mcp["actions"][1]["needsInput"], "${{ inputs.field }}");
    assert_eq!(
        explanation["actions"][7]["parameters"]["step"]["action"]["value"],
        "ordinary text"
    );
    assert_eq!(mcp["actions"][7]["writes"], "ordinary text");
    assert_eq!(mcp["actions"][8]["parameters"]["option"], "Large");
    assert_eq!(
        explanation["actions"][9]["parameters"]["inputs"]["local"],
        alias
    );
    assert_eq!(mcp["actions"][9]["needsInput"], alias);
    assert!(!plan.to_string().contains("ordinary text"));
    assert!(!plan.to_string().contains("Large"));
    assert!(!plan.to_string().contains("Medium"));
    assert_eq!(mcp["actions"][10]["parameters"]["option"], "Medium");
    let planned = &plan["steps"];
    for rows in [&explanation["actions"], planned, &mcp["actions"]] {
        assert_eq!(rows.as_array().unwrap().len(), steps.len(), "{rows}");
        for index in [0, 1, 2, 3, 5, 6, 7, 8, 9, 10] {
            for key in ["recorded_action", "locator", "execution_requirement"] {
                assert_eq!(rows[index][key], planned[index][key], "{index} {key}");
            }
        }
        assert_eq!(rows[0]["locator"]["name"], "Name");
        assert_eq!(rows[1]["recorded_action"], "fill");
        assert_eq!(rows[5]["recorded_action"], "drag");
        assert!(rows[4].get("execution_requirement").is_none());
        assert!(!rows.to_string().contains("private_"));
    }
    for index in [0, 2, 5] {
        let requirement = &planned[index]["execution_requirement"];
        assert_eq!(requirement["requires_foreground"], "required");
        assert_eq!(requirement["pointer"], "may_change");
        assert_eq!(requirement["background_refusal"], "shared_input");
    }
    let fill = &planned[1]["execution_requirement"];
    assert_eq!(fill["foreground_channel"], "accessibility");
    assert_eq!(fill["requires_foreground"], "unknown");
    assert_eq!(fill["keyboard_focus"], "unknown");
    assert_eq!(planned[10]["recorded_action"], "select");
    assert_eq!(
        planned[10]["execution_requirement"],
        planned[3]["execution_requirement"]
    );
    assert_eq!(planned[3]["recorded_action"], "check");
    let checkbox = &planned[3]["execution_requirement"];
    assert_eq!(checkbox["foreground_channel"], "accessibility");
    assert_eq!(checkbox["support"], "unknown");
    assert_eq!(checkbox["requires_foreground"], "unknown");
    assert!(checkbox.get("background_refusal").is_none());
    assert_eq!(
        planned[6]["execution_requirement"]["foreground_channel"],
        "unknown"
    );
    #[cfg(target_os = "linux")]
    {
        let wayland = inspect(
            directory.path(),
            &["run", "example", "--dry-run"],
            "wayland",
        );
        let click = &wayland["steps"][0]["execution_requirement"];
        assert_eq!(click["foreground_channel"], "process_input");
        assert_eq!(click["background_refusal"], "shared_input");
        assert_eq!(click["pointer"], "unknown");
        assert_eq!(
            wayland["steps"][1]["execution_requirement"]["background_refusal"],
            "unverified_application"
        );
        assert_eq!(
            wayland["steps"][10]["execution_requirement"]["support"],
            "unsupported"
        );
        assert_eq!(
            wayland["steps"][3]["execution_requirement"]["support"],
            "unsupported"
        );
    }
    assert_eq!(std::fs::read_to_string(path).unwrap(), document.to_string());
}

#[test]
fn sensitive_input_declarations_reveal_only_shape_on_both_surfaces() {
    let directory = tempfile::tempdir().unwrap();
    let document = json!({
        "apiVersion":"ai-auto-desktop.dev/v1alpha1","kind":"Workflow","metadata":{"name":"example"},
        "budgets":{"max_duration":"10s","max_executed_steps":5},
        "inputs":{
            "mode":{"schema":{"type":"string","enum":["blue","green"]},"default":"green"},
            "pin":{"sensitive":true,"default":"hidden_default",
                "schema":{"type":"string","enum":["hidden_default"],"pattern":"hidden_pattern"}},
            "items":{"sensitive":true,"required":true,"schema":{"type":"array","items":{
                "type":"object","properties":{"hidden_key":{"const":"hidden_property"}},
                "required":["hidden_key"],"examples":["hidden_example"],
                "anyOf":[{"type":"string","description":"hidden_annotation"},
                         {"type":["integer","null"],"enum":[1234567]}]
            }}}
        },
        "steps":[{"id":"done","type":"return","value":true}]
    });
    let path = directory.path().join("example.workflow.json");
    std::fs::write(&path, document.to_string()).unwrap();
    let cli = inspect(directory.path(), &["workflows", "example"], "x11");
    let mcp = inspect(directory.path(), &["mcp"], "x11");
    for answer in [&cli, &mcp] {
        assert!(!answer.to_string().contains("hidden_"));
        assert_eq!(answer["redacted_inputs"], json!(["pin", "items"]));
        assert!(!answer["inputs"].to_string().contains("1234567"));
        assert_eq!(answer["inputs_template"]["mode"], "blue");
        assert_eq!(answer["inputs_template"]["pin"], "<secret>");
    }
    assert_eq!(mcp["inputs"]["mode"], document["inputs"]["mode"]);
    assert!(mcp["inputs"]["pin"].get("default").is_none());
    assert_eq!(mcp["inputs"]["items"]["required"], true);
    assert_eq!(
        mcp["inputs"]["items"]["schema"],
        json!({"type":"array","items":{
            "type":"object","anyOf":[{"type":"string"},{"type":["integer","null"]}]
        }})
    );
    for input in cli["inputs"].as_array().unwrap() {
        let name = input["name"].as_str().unwrap();
        assert_eq!(input["schema"], mcp["inputs"][name]["schema"]);
    }
    assert_eq!(std::fs::read_to_string(path).unwrap(), document.to_string());
}

#[test]
fn computed_keys_do_not_reach_cli_mcp_or_journal_errors() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let journal = path.join("run.ndjson");
    let workflow = json!({
        "apiVersion":"ai-auto-desktop.dev/v1alpha1","kind":"Workflow","metadata":{"name":"example"},
        "budgets":{"max_duration":"10s","max_executed_steps":5},
        "inputs":{
            "choices":{"schema":{"type":"object"},"default":{}},
            "pin":{"schema":{"type":"string"},"sensitive":true,"default":"hidden_default"}
        },
        "steps":[{"id":"lookup","type":"return","value":"${{ inputs.choices[inputs.pin] }}"}]
    });
    std::fs::write(path.join("example.workflow.json"), workflow.to_string()).unwrap();
    let cli = call(
        path,
        &[
            "run",
            "example",
            "--inputs",
            r#"{"pin":"hidden_supplied"}"#,
            "--journal",
            journal.to_str().unwrap(),
        ],
        "x11",
        "",
        1,
    );
    let mcp = call(path, &["mcp", "--allow-input"], "x11", "run_workflow", 0);
    let log = std::fs::read_to_string(journal).unwrap();
    for report in [cli.to_string(), mcp.to_string(), log] {
        assert!(report.contains("EXPRESSION.EVALUATION_FAILED"));
        assert!(report.contains("lookup"));
        assert!(report.contains("line 1, column"));
        assert!(!report.contains("hidden_"));
    }
}
