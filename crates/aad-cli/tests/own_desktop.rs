#![cfg(windows)]
//! A program started, read and filled in where the person cannot see it.
use aad_control::transport::{Endpoint, RemoteClient};
use aad_control::{Operation, Request};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

/// Comes with Windows, is a plain window with a text field, and starts anew
/// each time. Many programs hand over to their running self instead.
const PROGRAM: &str = "charmap.exe";

fn call(server: &RemoteClient, operation: Value) -> Result<Value, Value> {
    let operation: Operation = serde_json::from_value(operation).unwrap();
    let mut request = Request::new(Some(server.session_id().into()), operation);
    request.timeout_ms = 30_000;
    let response = server.request(&request);
    match response.error {
        Some(error) => Err(error),
        None => Ok(response.data.unwrap()),
    }
}

/// The processes with a window on the desktop this test runs on.
fn in_sight() -> Vec<u64> {
    let session = aad_control::Session::native(Default::default());
    let request = Request::new(
        Some(session.id().into()),
        Operation::Targets { provider: None },
    );
    let listed = session.execute(&request).data.unwrap();
    let windows = listed["resources"].as_array().unwrap().iter();
    windows
        .filter_map(|one| one["metadata"]["process_id"].as_u64())
        .collect()
}

fn running(process: u64) -> bool {
    let filter = format!("PID eq {process}");
    let listed = std::process::Command::new("tasklist")
        .args(["/NH", "/FO", "CSV", "/FI", &filter])
        .output()
        .unwrap();
    String::from_utf8_lossy(&listed.stdout).contains(&format!("\"{process}\""))
}

#[test]
fn a_program_is_operated_on_a_desktop_nobody_sees() {
    let argv = [
        env!("CARGO_BIN_EXE_aad"),
        "control",
        "serve",
        "--own-desktop",
        "--allow-input",
        "--allow-launch",
        PROGRAM,
    ];
    let server = RemoteClient::spawn(&argv.map(String::from)).unwrap();
    let offered = call(&server, json!({"method": "capabilities"})).unwrap();
    assert_eq!(offered["own_desktop"], true);
    assert_eq!(offered["execution"], "background");
    // Nothing of the person's is within reach.
    let listed = call(&server, json!({"method": "targets"})).unwrap();
    assert_eq!(listed["resources"], json!([]));

    // Someone else's input on the visible desktop is no reason to wait.
    let visible = aad_control::Session::native(Default::default());
    let _held = visible.input_lease("desktop-input").unwrap();
    let started = call(
        &server,
        json!({"method": "launch", "program": PROGRAM, "wait_ms": 1000}),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    let window = loop {
        let listed = call(&server, json!({"method": "targets"})).unwrap();
        let windows = listed["resources"].as_array().unwrap();
        if let Some(window) = windows
            .iter()
            .find(|window| window["metadata"]["process_name"] == PROGRAM)
        {
            break window.clone();
        }
        assert!(Instant::now() < deadline, "{started} {listed}");
        std::thread::sleep(Duration::from_millis(200));
    };
    let process = window["metadata"]["process_id"].as_u64().unwrap();
    assert!(!in_sight().contains(&process));

    let field = || {
        let observed = call(
            &server,
            json!({"method": "observe", "resource_id": window["resource_id"], "max_nodes": 100}),
        )
        .unwrap();
        let nodes = observed["nodes"].as_array().unwrap();
        let field = nodes.iter().find(|node| {
            let class = node["class_name"].as_str().unwrap_or_default();
            class.to_ascii_uppercase().starts_with("RICHEDIT")
        });
        field.unwrap_or_else(|| panic!("{observed}")).clone()
    };
    let text = || {
        let value = field()["value"].as_str().unwrap_or_default().to_string();
        value.trim_end().to_string()
    };
    let act = |action: Value| {
        call(
            &server,
            json!({"method": "act", "target": field()["target"], "action": action}),
        )
    };
    act(json!({"type": "fill", "value": "filled"})).unwrap();
    assert_eq!(text(), "filled");
    act(json!({"type": "key", "keys": ["end"]})).unwrap();
    act(json!({"type": "type_text", "text": " in"})).unwrap();
    assert_eq!(text(), "filled in");
    // There is no pointer here to click with.
    let refused = act(json!({"type": "click"})).unwrap_err();
    assert_eq!(refused["code"], "CONTROL.BACKGROUND_UNAVAILABLE");

    // Nobody could reach the window afterwards, so it ends with the server.
    assert!(running(process));
    drop(server);
    let deadline = Instant::now() + Duration::from_secs(20);
    while running(process) {
        assert!(Instant::now() < deadline, "it was left behind unseen");
        std::thread::sleep(Duration::from_millis(200));
    }
}
