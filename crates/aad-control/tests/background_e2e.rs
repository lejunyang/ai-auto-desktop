#![cfg(any(target_os = "linux", windows))]
//! Background actions while a person types in another window: in a real
//! Chromium at AAD_TEST_CHROME, and on Windows in WinForms and WPF windows.
//! Needs a desktop whose keyboard and pointer nobody else is using; on Linux an
//! X11 display with a window manager.
use aad_control::{background::Execution, browser::BrowserBackend, *};
use serde_json::{json, Value};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(windows)]
#[path = "background/desktop.rs"]
mod desktop;
#[cfg(target_os = "linux")]
#[path = "background/desktop_x11.rs"]
mod desktop;
#[cfg(target_os = "linux")]
#[path = "background/person_x11.rs"]
mod person;
#[cfg(windows)]
#[path = "background/person_windows.rs"]
mod person;
use person::Person;

const PAGE: &str = r#"<!doctype html><title>Fixture</title><body>
<script>var log=[]; var note=what=>log.push(what);</script>
<button aria-label="Save" onclick="note('save:'+event.isTrusted)" onmousedown="note('down:'+event.isTrusted)">Save</button>
<input aria-label="Name" oninput="note('input:'+this.value)" onkeydown="note('keydown:'+event.key+':'+event.isTrusted)">
<select aria-label="Size" onchange="note('size:'+this.value)"><option value="s">Small</option><option value="l">Large</option></select>
<input type="checkbox" aria-label="Agree" onchange="note('agree:'+this.checked)">
<a href="/second" target="_blank" aria-label="New tab">new</a>
<a href="/second" target="_blank" aria-label="Kept tab" onclick="event.preventDefault(); note('kept')">kept</a>
<button aria-label="Ask" onclick="setTimeout(()=>note('confirm:'+confirm('Sure?')))">Ask</button>
<div aria-label="Log" role="log" tabindex="0" style="height:40px;width:200px;overflow:auto" onscroll="note('scrolled')"><div style="height:400px">rows</div></div>
<canvas aria-label="Board" width="80" height="40" onmousedown="note('board:'+event.button+':'+event.offsetX+':'+event.ctrlKey)" onclick="note('board-click')" oncontextmenu="note('board-menu')" ondblclick="note('board-double')" onmouseover="note('board-over')"></canvas>
<iframe srcdoc="<input aria-label='Inner' oninput='parent.note(&quot;inner:&quot;+this.value)'>" style="height:40px"></iframe>
</body>"#;

/// What of the person's typing arrived, and what moved meanwhile.
#[derive(Debug)]
pub struct Seen {
    pub typed: usize,
    pub received: usize,
    pub exact: bool,
    pub pointer: bool,
    pub active: bool,
    pub clipboard: bool,
}
impl Seen {
    fn undisturbed(&self) -> bool {
        self.exact && !self.pointer && !self.active && !self.clipboard
    }
}

struct Browser {
    child: Child,
    root: std::path::PathBuf,
    port: u16,
}
impl Browser {
    fn start() -> Self {
        Self::start_with(&[])
    }
    fn start_with(options: &[&str]) -> Self {
        let binary = std::env::var_os("AAD_TEST_CHROME").expect("set AAD_TEST_CHROME");
        let root = std::env::temp_dir().join(format!("aad-background-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                std::thread::spawn(move || answer(stream));
            }
        });
        let mut command = Command::new(binary);
        command
            .args([
                "--remote-debugging-address=127.0.0.1",
                "--remote-debugging-port=0",
                "--no-first-run",
            ])
            .args([
                "--no-default-browser-check",
                "--window-size=700,600",
                "--window-position=300,60",
            ])
            .args(options)
            .arg(format!("--user-data-dir={}", root.display()))
            .arg(&url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        unsafe {
            command.pre_exec(|| match libc::setsid() {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
        let mut browser = Self {
            child: command.spawn().unwrap(),
            root,
            port: 0,
        };
        let deadline = Instant::now() + Duration::from_secs(60);
        while browser.port == 0 || !browser.pages().iter().any(|page| page.title == "Fixture") {
            assert!(Instant::now() < deadline, "Chromium did not start");
            std::thread::sleep(Duration::from_millis(50));
            browser.port = std::fs::read_to_string(browser.root.join("DevToolsActivePort"))
                .ok()
                .and_then(|text| text.lines().next()?.parse().ok())
                .unwrap_or(0);
        }
        browser
    }
    fn pages(&self) -> Vec<aad_browser::cdp::Target> {
        aad_browser::cdp::Client::list_targets(self.port).unwrap_or_default()
    }
    /// What the fixture page noted since the last question.
    fn log(&self) -> String {
        let Some(page) = self
            .pages()
            .into_iter()
            .find(|page| page.title == "Fixture")
        else {
            return "(page gone)".into();
        };
        let mut client = aad_browser::cdp::Client::attach_bare_until(
            &page,
            Instant::now() + Duration::from_secs(3),
        )
        .unwrap();
        client
            .command(
                "Runtime.evaluate",
                json!({"expression": "log.splice(0).join(' ')", "returnByValue": true}),
            )
            .map(|answer| {
                answer["result"]["value"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .unwrap_or_else(|error| format!("({error})"))
    }
}
impl Drop for Browser {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            libc::kill(-(self.child.id() as i32), libc::SIGKILL);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn answer(mut stream: std::net::TcpStream) {
    let mut bytes = Vec::new();
    let mut chunk = [0; 4096];
    while !bytes.windows(4).any(|end| end == b"\r\n\r\n") {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(count) => bytes.extend_from_slice(&chunk[..count]),
        }
    }
    let body = match bytes.starts_with(b"GET /second") {
        true => "<title>Second</title>second",
        false => PAGE,
    };
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

fn call(session: &Session, operation: Operation, execution: Option<Execution>) -> Response {
    let mut request = Request::new(Some(session.id().into()), operation);
    request.execution = execution;
    session.execute(&request)
}

fn target(session: &Session, name: &str) -> Option<Target> {
    let answer = |operation| {
        let response = call(session, operation, None);
        response
            .data
            .unwrap_or_else(|| panic!("{:?}", response.error))
    };
    let listed = answer(Operation::Targets { provider: None });
    let pages = listed["resources"].as_array().unwrap();
    let page = pages
        .iter()
        .find(|page| {
            page["name"] == "Fixture"
                && (page["metadata"]["main_frame"] == true) != (name == "Inner")
        })
        .unwrap_or_else(|| panic!("{listed}"));
    let observed = answer(Operation::Observe {
        resource_id: page["resource_id"].as_str().unwrap().into(),
        max_nodes: 200,
        view: Default::default(),
    });
    let node = observed["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| match name {
            "document" => node["role"] == "document",
            "dialog" => node["role"] == "alertdialog",
            name => node["name"] == name,
        });
    serde_json::from_value(node?["target"].clone()).ok()
}

/// What an action has to do, or say.
enum Then {
    /// Leave this in the fixture's log, or in what it shows.
    Shows(&'static str),
    /// Open this many tabs.
    Opens(usize),
    /// Be refused before anything is sent, for this reason.
    Refuses(&'static str),
    /// Report success; what it did is not visible from outside.
    Works,
}

/// Act while the person types elsewhere: they must not notice, and `then` must
/// hold. `shown` and `tabs` are read after the action.
fn beside(
    person: &Person,
    session: &Session,
    target: Target,
    (name, action, then): (&str, Value, Then),
    shown: impl Fn() -> String,
    tabs: impl Fn() -> usize,
) {
    let operation = Operation::Act {
        target,
        action: serde_json::from_value(action.clone()).unwrap(),
        verify: None,
    };
    let before = tabs();
    let (response, seen) =
        person.while_typing(|| call(session, operation, Some(Execution::Background)));
    let what = format!(
        "{action} on {name}: {seen:?} {:?} {:?}",
        response.data, response.error
    );
    assert!(seen.undisturbed(), "the person noticed {what}");
    if let Then::Refuses(reason) = then {
        let error = response.error.as_ref().unwrap_or_else(|| panic!("{what}"));
        assert_eq!(error["code"], "CONTROL.BACKGROUND_UNAVAILABLE", "{what}");
        assert_eq!(error["details"]["reason"], reason, "{what}");
        assert_eq!(error["effect"], "not_applied", "{what}");
        assert_eq!(shown(), "", "{what}");
        return;
    }
    let data = response.data.unwrap_or_else(|| panic!("{what}"));
    assert_eq!(data["execution"]["mode"], "background", "{what}");
    assert_eq!(data["interference"]["target_took_over"], false, "{what}");
    match then {
        Then::Shows(expected) => {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut seen = shown();
            while !seen.contains(expected) {
                assert!(
                    Instant::now() < deadline,
                    "{expected} not in {seen:?}: {what}"
                );
                std::thread::sleep(Duration::from_millis(100));
                seen += &shown();
            }
        }
        Then::Opens(count) => assert_eq!(tabs(), before + count, "{what}"),
        Then::Works | Then::Refuses(_) => {}
    }
}

/// `person` is where the typing goes: beside the browser, or over all of it.
fn behind(person: Person) {
    use Then::{Opens, Refuses, Shows, Works};
    let browser = Browser::start();
    let session = Session::new(
        vec![Arc::new(BrowserBackend::new(browser.port))],
        Policy {
            allow_input: true,
            ..Default::default()
        },
    );
    let second = browser.pages()[0].url.clone() + "second";
    // Selecting text takes the selection a middle click pastes on X11.
    let select_all = match cfg!(target_os = "linux") {
        true => Refuses("shared_clipboard"),
        false => Shows("keydown:a:true"),
    };
    let part = json!({"fx": 0.25, "fy": 0.5});
    let mut cases = vec![
        ("Save", json!({"type": "click"}), Shows("save:false")),
        (
            "Name",
            json!({"type": "fill", "value": "filled"}),
            Shows("input:filled"),
        ),
        (
            "Size",
            json!({"type": "select", "option": "Large"}),
            Shows("size:l"),
        ),
        (
            "Agree",
            json!({"type": "check", "checked": true}),
            Shows("agree:true"),
        ),
        ("Name", json!({"type": "focus"}), Works),
        (
            "Name",
            json!({"type": "type_text", "text": "héy"}),
            Shows("input:filledhéy"),
        ),
        (
            "Name",
            json!({"type": "type_text", "text": "ab", "mode": "keys"}),
            Shows("keydown:b:true"),
        ),
        (
            "Name",
            json!({"type": "key", "keys": ["enter"]}),
            Shows("keydown:Enter:true"),
        ),
        (
            "Name",
            json!({"type": "key", "keys": ["ctrl", "a"]}),
            select_all,
        ),
        // The browser's own shortcuts stay out of it.
        (
            "Name",
            json!({"type": "key", "keys": ["ctrl", "n"]}),
            Opens(0),
        ),
        (
            "New tab",
            json!({"type": "key", "keys": ["enter"]}),
            Refuses("unverified_action"),
        ),
        (
            "Size",
            json!({"type": "key", "keys": ["space"]}),
            Refuses("unverified_action"),
        ),
        (
            "Name",
            json!({"type": "key", "keys": ["ctrl", "c"]}),
            Refuses("shared_clipboard"),
        ),
        (
            "Inner",
            json!({"type": "type_text", "text": "in"}),
            Shows("inner:in"),
        ),
        (
            "Save",
            json!({"type": "click", "fraction": part}),
            Shows("down:false"),
        ),
        (
            "Board",
            json!({"type": "click"}),
            Shows("board:0:40:false board-click"),
        ),
        (
            "Board",
            json!({"type": "click", "count": 2, "fraction": part, "modifiers": ["ctrl"]}),
            Shows("board:0:20:true board-click board:0:20:true board-click board-double"),
        ),
        (
            "Board",
            json!({"type": "click", "button": "right"}),
            Shows("board-menu"),
        ),
        (
            "Board",
            json!({"type": "click", "hold_ms": 200}),
            Refuses("requires_foreground"),
        ),
        (
            "Board",
            json!({"type": "hover", "ms": 50}),
            Shows("board-over"),
        ),
        (
            "Log",
            json!({"type": "scroll", "direction": "down"}),
            Shows("scrolled"),
        ),
        ("New tab", json!({"type": "click"}), Opens(1)),
        (
            "New tab",
            json!({"type": "click", "fraction": part}),
            Opens(1),
        ),
        ("Kept tab", json!({"type": "click"}), Shows("kept")),
        (
            "document",
            json!({"type": "open_tab", "url": second}),
            Opens(1),
        ),
        (
            "document",
            json!({"type": "activate_page"}),
            Refuses("requires_foreground"),
        ),
        (
            "document",
            json!({"type": "emulate", "color_scheme": "dark"}),
            Works,
        ),
        ("document", json!({"type": "reload"}), Works),
    ];
    // A dialog comes to the front by itself on X11, which no action prevents.
    if cfg!(windows) {
        cases.push(("Ask", json!({"type": "click"}), Works));
        cases.push(("dialog", json!({"type": "accept"}), Shows("confirm:true")));
    }
    for (name, action, then) in cases {
        let target = target(&session, name).unwrap_or_else(|| panic!("{name} not found"));
        if name != "dialog" {
            browser.log();
        }
        beside(
            &person,
            &session,
            target,
            (name, action, then),
            || browser.log(),
            || browser.pages().len(),
        );
    }
}

#[test]
#[ignore = "types and needs Chromium on the desktop it runs on"]
fn a_page_is_operated_beside_a_typing_person() {
    behind(Person::sit_down((0, 0, 200, 200)));
}

#[test]
#[ignore = "types and needs Chromium on the desktop it runs on"]
fn a_page_is_operated_behind_a_typing_person() {
    behind(Person::sit_down((0, 0, 1280, 800)));
}

/// A dialog's window comes to the front whatever opened it. That cannot be
/// refused ahead, so it is said.
#[test]
#[cfg(target_os = "linux")]
#[ignore = "types and needs Chromium on the desktop it runs on"]
fn a_dialog_that_comes_to_the_front_is_reported() {
    let person = Person::sit_down((0, 0, 200, 200));
    let told = (0..3).any(|_| dialog_is_told(&person));
    assert!(told, "a dialog took over three times and was not reported");
}

#[cfg(target_os = "linux")]
fn dialog_is_told(person: &Person) -> bool {
    let browser = Browser::start();
    let session = Session::new(
        vec![Arc::new(BrowserBackend::new(browser.port))],
        Policy {
            allow_input: true,
            execution: Some(Execution::Background),
            ..Default::default()
        },
    );
    let click = |name| Operation::Act {
        target: target(&session, name).unwrap(),
        action: serde_json::from_value(json!({"type": "click"})).unwrap(),
        verify: None,
    };
    let operation = click("Ask");
    let (response, seen) = person.while_typing(|| call(&session, operation, None));
    match response.error {
        Some(error) => {
            assert!(seen.active, "{seen:?} {error}");
            assert_eq!(error["code"], "CONTROL.BACKGROUND_INTERRUPTED", "{error}");
            assert_eq!(error["effect"], "applied");
            let interference = &error["details"]["interference"];
            assert_eq!(interference["active_window"], "changed");
            assert_eq!(interference["target_took_over"], true);
            true
        }
        // Some window managers leave it behind; or it came after the answer.
        None => seen.undisturbed(),
    }
}
