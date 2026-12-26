//! The three read-only ways to inspect the same recording, without a desktop.
use aad_control::steps::{workflow, Step};
use serde_json::{json, Value};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

fn inspect(directory: &Path, args: &[&str], desktop: &str) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_aad"))
        .args(args)
        .env("AAD_RECORDINGS_DIR", directory)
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
            "params":{"name":"describe_workflow","arguments":{"name":"example"}}});
        writeln!(child.stdin.take().unwrap(), "{request}").unwrap();
    }
    let output = child.wait_with_output().unwrap();
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(output.status.success(), "{value}");
    if mcp {
        assert_eq!(value["result"]["isError"], false, "{value}");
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
         "action":{"type":"fill"},"input":{"name":"local"}}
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
    let planned = &plan["steps"];
    for rows in [&explanation["actions"], planned, &mcp["actions"]] {
        assert_eq!(rows.as_array().unwrap().len(), steps.len(), "{rows}");
        for index in [0, 1, 2, 3, 5, 6, 7, 8, 9] {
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
    assert_eq!(
        planned[3]["execution_requirement"]["support"],
        "unsupported"
    );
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
    }
    assert_eq!(std::fs::read_to_string(path).unwrap(), document.to_string());
}
