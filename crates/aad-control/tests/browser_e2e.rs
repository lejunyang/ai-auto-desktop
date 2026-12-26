#![cfg(any(target_os = "linux", windows))]
//! Real, sandboxed Chromium against a private loopback page and empty profile.
//!
//! Linux CI points AAD_TEST_CHROME at a sandboxed Chromium; on Windows any
//! installed Chrome or Edge works, since the profile is a fresh temporary one.
use aad_control::{browser::BrowserBackend, *};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

#[path = "browser_cases/access.rs"]
mod access_cases;
#[path = "browser_cases/fill.rs"]
mod fill_cases;
#[path = "browser_cases/inflight.rs"]
mod inflight_cases;
#[path = "browser_cases/picker.rs"]
mod picker_cases;
#[path = "browser_cases/table.rs"]
mod table_cases;

const PAGE: &str = r#"<!doctype html><html><body>
<form onsubmit="event.preventDefault()"><input id="name" aria-label="Name" oninput="document.getElementById('status').value='fill:'+this.value" onkeydown="if(event.key==='Enter')document.getElementById('status').value='key:'+event.isTrusted">
<button id="save" aria-label="Save" type="button" onclick="document.getElementById('status').value='clicked:'+event.isTrusted">Save</button></form>
<output id="status" aria-label="Status">ready</output>
<div id="delegated" aria-label="Delegated login" style="cursor:pointer"><img alt="Login icon" src="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='20' height='20'%3E%3C/svg%3E"></div>
<div aria-label="Plain container">Plain</div><div tabindex="-1" aria-label="Focusable container">Focusable</div>
<ul aria-label="Pointer menu" style="cursor:pointer"><li aria-label="Menu item">Item</li></ul>
<script>document.addEventListener('click',event=>{if(event.target.closest('#delegated'))document.getElementById('status').value='delegated:'+event.isTrusted;});</script>
<input id="protected" aria-label="Protected" type="password" value="redacted-fixture">
<button aria-label="Duplicate">a</button><button aria-label="Duplicate">b</button>
<select aria-label="Size" onchange="document.getElementById('status').value='size:'+this.value"><option value="s">Small</option><option value="l">Large</option></select>
<input type="checkbox" aria-label="Agree" onchange="document.getElementById('status').value='agree:'+this.checked">
<input type="radio" name="tier" aria-label="Basic" checked><input type="radio" name="tier" aria-label="Pro">
<button aria-label="Pointer" onmousedown="document.getElementById('status').value='down:'+event.button+':'+event.isTrusted" ondblclick="document.getElementById('status').value='dbl:'+event.isTrusted" onmouseenter="document.getElementById('status').value='hover:'+event.isTrusted">Pointer</button>
<div aria-label="Log" style="height:40px;overflow:auto" onscroll="document.getElementById('status').value='scrolled:'+(this.scrollTop>0)"><div style="height:400px">rows</div></div>
<div style="position:relative"><button aria-label="Covered">Covered</button><div style="position:absolute;inset:0;background:white"></div></div>
<a href="/second" aria-label="Second page">second</a>
<a href="/download?token=fixture-token&amp;signature=fixture-signature" aria-label="Get report">report</a>
<button aria-label="Popup" onclick="window.open('/second','_blank','popup')">Popup</button>
<button aria-label="Ask" onclick="document.getElementById('status').value='answer:'+prompt('Your name?','guest')">Ask</button>
<button aria-label="Sure" onclick="document.getElementById('status').value='confirm:'+confirm('Sure?')">Sure</button>
<input type="file" aria-label="Attachment" onchange="document.getElementById('status').value='files:'+Array.from(this.files).map(f=>f.name+':'+f.size).join(',')">
<input type="file" aria-label="Hidden upload" multiple style="display:none" onchange="document.getElementById('status').value='hidden:'+Array.from(this.files).map(f=>f.name).join(',')">
<input id="typed" aria-label="Typed" onkeydown="document.getElementById('keylog').value+='d:'+event.key+':'+event.isTrusted+' '" onkeypress="document.getElementById('keylog').value+='p:'+event.key+' '"><output id="keylog" aria-label="Key log"></output>
<ul id="sortable" aria-label="Sortable"><li aria-label="One" style="cursor:grab">One</li><li aria-label="Two" style="cursor:grab">Two</li><li aria-label="Three" style="cursor:grab">Three</li></ul>
<div style="display:flex;gap:20px"><div draggable="true" aria-label="Card" style="width:80px;height:30px" ondragstart="event.dataTransfer.setData('text/plain','card')">Card</div>
<div aria-label="Bin" style="width:120px;height:40px;border:1px solid" ondragover="event.preventDefault()" ondrop="event.preventDefault();document.getElementById('status').value='dropped:'+event.dataTransfer.getData('text/plain')+':'+event.isTrusted">Bin</div></div>
<script>
let held=null,moves=0;const list=document.getElementById('sortable');
list.addEventListener('mousedown',e=>{held=e.target.closest('li');moves=0;e.preventDefault();});
document.addEventListener('mousemove',()=>{if(held)moves++;});
document.addEventListener('mouseup',e=>{if(!held)return;const over=document.elementFromPoint(e.clientX,e.clientY);const li=over&&over.closest('#sortable li');
if(li&&li!==held)li.after(held);document.getElementById('status').value='sorted:'+Array.from(list.children).map(l=>l.textContent).join(',')+':'+(moves>4)+':'+e.isTrusted;held=null;});
</script>
<x-search></x-search><x-card><button slot="action" aria-label="Slotted" onclick="document.getElementById('status').value='slotted'">Slotted</button></x-card><x-closed></x-closed>
<script>
customElements.define('x-search',class extends HTMLElement{constructor(){super();const r=this.attachShadow({mode:'open'});
r.innerHTML='<label>Query <input id=q></label><button id=go>Go</button>';
r.getElementById('go').addEventListener('click',e=>{document.getElementById('status').value='shadow:'+r.getElementById('q').value+':'+e.isTrusted;});}});
customElements.define('x-card',class extends HTMLElement{constructor(){super();this.attachShadow({mode:'open'}).innerHTML='<div><b>Card title</b><slot name=action></slot></div>';}});
customElements.define('x-closed',class extends HTMLElement{constructor(){super();this.attachShadow({mode:'closed'}).innerHTML='<button>Hidden inside</button>';}});
</script>
<nav aria-label="Primary"><a href="?home" aria-label="Home link">Home</a> <a href="?docs">Docs</a></nav>
<main><section aria-label="Results"><table aria-label="Prices"><tr><th>Item</th><th>Cost</th></tr><tr><td>Tea</td><td>3</td></tr><tr><td>Cake</td><td>5</td></tr></table>
<button onclick="document.getElementById('status').value='buy:results'">Buy</button></section>
<section aria-label="Other"><button onclick="document.getElementById('status').value='buy:other'">Buy</button></section></main>
<button aria-labelledby="buyer">x</button><span id="buyer">Labelled elsewhere</span><input type="search" aria-label="Find">
<iframe src="/frame"></iframe><iframe src="XFRAME_URL"></iframe>
</body></html>"#;
/// A host name the fixture browser maps to loopback: a different site from 127.0.0.1.
const CROSS_SITE: &str = "cross-site.test";

/// Answer one fixture request, or nothing. Browsers open sockets before they
/// have a request to send (preconnects). Answering such a socket with the
/// default page before its request arrives makes the browser read that page as
/// the reply to whatever it asks next -- a new tab at /second showing the
/// fixture page -- so only a complete request line is ever answered.
fn respond(mut stream: std::net::TcpStream, page: &str) {
    // Accepted sockets may inherit the listener's non-blocking mode.
    if stream.set_nonblocking(false).is_err() {
        return;
    }
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    while !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(count) => bytes.extend_from_slice(&chunk[..count]),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) && Instant::now() < deadline => {}
            Err(_) => return,
        }
        if bytes.len() > 65536 {
            return;
        }
    }
    let request = String::from_utf8_lossy(&bytes);
    let cors_probe = request
        .split_ascii_whitespace()
        .nth(1)
        .is_some_and(|path| path.split('?').next() == Some("/cors-probe"));
    let mut status = "200 OK";
    let mut headers = "Content-Type: text/html; charset=utf-8";
    let body = if request.starts_with("GET /download") {
        headers = "Content-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"report.txt\"";
        "downloaded body"
    } else if request.starts_with("GET /frame") {
        "<!doctype html><input aria-label='FrameInput' onkeydown=\"document.getElementById('fs').value='key:'+event.key+':'+event.isTrusted\"><button aria-label='FrameButton' onmousedown=\"document.getElementById('fs').value='down:'+event.isTrusted\">Press</button><output id='fs' aria-label='FrameStatus'>ready</output><div style='height:900px'></div>"
    } else if request.starts_with("GET /xframe") {
        "<!doctype html><body style='margin:0'><input aria-label='CrossInput' onkeydown=\"document.getElementById('cs').value='key:'+event.key+':'+event.isTrusted\"><button aria-label='CrossButton' onmousedown=\"document.getElementById('cs').value='down:'+event.button+':'+event.isTrusted\">Press</button><output id='cs' aria-label='CrossStatus'>ready</output><div style='height:900px'></div></body>"
    } else if request.starts_with("GET /api") {
        headers = "Content-Type: application/json";
        r#"{"ok":true,"password":"hunter2"}"#
    } else if cors_probe && request.starts_with("OPTIONS ") {
        status = "204 No Content";
        headers = "Access-Control-Allow-Origin: *\r\nAccess-Control-Allow-Headers: X-Aad-Probe\r\nAccess-Control-Allow-Methods: GET";
        ""
    } else if cors_probe && request.starts_with("GET ") {
        headers = "Access-Control-Allow-Origin: *\r\nContent-Type: application/json";
        r#"{"ok":true}"#
    } else if request.starts_with("GET /second") {
        "<!doctype html><title>Second</title><body><p aria-label='Second marker'>second</p></body>"
    } else {
        page
    };
    let response = format!(
        "HTTP/1.1 {status}\r\n{headers}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
}

#[test]
fn the_fixture_server_answers_only_requests_it_has_read() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let accept = || loop {
        match listener.accept() {
            Ok((stream, _)) => return stream,
            Err(_) => std::thread::sleep(Duration::from_millis(5)),
        }
    };
    // A preconnected socket whose request comes late gets that request's page.
    let mut client = std::net::TcpStream::connect(address).unwrap();
    let server = accept();
    let worker = std::thread::spawn(move || respond(server, PAGE));
    std::thread::sleep(Duration::from_millis(1500));
    client
        .write_all(b"GET /second HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    let mut answer = String::new();
    client.read_to_string(&mut answer).unwrap();
    worker.join().unwrap();
    assert!(answer.contains("Second marker"), "{answer}");
    // One that never sends a request is closed without an answer.
    let mut idle = std::net::TcpStream::connect(address).unwrap();
    let server = accept();
    let worker = std::thread::spawn(move || respond(server, PAGE));
    idle.shutdown(std::net::Shutdown::Write).unwrap();
    let mut answer = String::new();
    idle.read_to_string(&mut answer).unwrap();
    worker.join().unwrap();
    assert_eq!(answer, "");
}

struct Fixture {
    child: Child,
    root: PathBuf,
    stop: Arc<AtomicBool>,
    server: Option<std::thread::JoinHandle<()>>,
    port: u16,
    url: String,
    page_id: String,
}
impl Fixture {
    fn new() -> Self {
        Self::with_automation(false)
    }
    fn with_automation(automation: bool) -> Self {
        Self::with_mode(automation, false)
    }
    fn with_mode(automation: bool, headed: bool) -> Self {
        let binary = std::env::var_os("AAD_TEST_CHROME")
            .expect("set AAD_TEST_CHROME to a sandbox-capable Chromium binary");
        let root = std::env::temp_dir().join(format!("aad-browser-e2e-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        // Another site on the same server, so its frame runs out of process.
        let page = PAGE.replace(
            "XFRAME_URL",
            &format!(
                "http://{CROSS_SITE}:{}/xframe",
                listener.local_addr().unwrap().port()
            ),
        );
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let server = std::thread::spawn(move || {
            while !stopped.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        // One thread per connection: a socket the browser opens
                        // ahead of time must not hold up the next request.
                        let page = page.clone();
                        std::thread::spawn(move || respond(stream, &page));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5))
                    }
                    Err(e) => panic!("{e}"),
                }
            }
        });
        let mut command = Command::new(binary);
        command
            .args([
                "--remote-debugging-address=127.0.0.1",
                "--remote-debugging-port=0",
                "--no-first-run",
                "--no-default-browser-check",
                "--site-per-process",
            ])
            .arg(format!("--host-resolver-rules=MAP {CROSS_SITE} 127.0.0.1"))
            .arg(format!("--user-data-dir={}", root.display()))
            .arg(&url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        if automation {
            command.arg("--enable-automation");
        }
        if headed {
            command.args(["--force-renderer-accessibility", "--window-size=1000,700"]);
        } else {
            command.arg("--headless=new");
        }
        // Reclaim only this fixture's own process group, never all Chrome processes.
        #[cfg(unix)]
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let child = command.spawn().unwrap();
        let mut fixture = Self {
            child,
            root,
            stop,
            server: Some(server),
            port: 0,
            url,
            page_id: String::new(),
        };
        // The tests start their Chromiums at once, which on a small CI runner
        // can take well over 20 seconds.
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Ok(text) = std::fs::read_to_string(fixture.root.join("DevToolsActivePort")) {
                if let Some(port) = text.lines().next().and_then(|s| s.parse().ok()) {
                    fixture.port = port;
                    break;
                }
            }
            assert!(
                fixture.child.try_wait().unwrap().is_none(),
                "sandboxed Chromium exited before publishing its private debug port"
            );
            assert!(Instant::now() < deadline, "Chromium startup timed out");
            std::thread::sleep(Duration::from_millis(25));
        }
        // Bind the raw verifier to one explicit page identity. URL discovery is
        // only for initial startup; navigation can temporarily publish an empty
        // URL and must never redirect this verifier to another page.
        loop {
            if let Ok(targets) = aad_browser::cdp::Client::list_targets(fixture.port) {
                if let Some(target) = targets.iter().find(|t| t.url.starts_with(&fixture.url)) {
                    fixture.page_id = target.id.clone();
                    break;
                }
            }
            assert!(Instant::now() < deadline, "fixture page startup timed out");
            std::thread::sleep(Duration::from_millis(20));
        }
        fixture
    }
    fn client(&self) -> aad_browser::cdp::Client {
        let target = aad_browser::cdp::Client::list_targets(self.port)
            .unwrap()
            .into_iter()
            .find(|t| t.id == self.page_id)
            .expect("the fixture's explicit page target disappeared");
        aad_browser::cdp::Client::attach(&target).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            libc::kill(-(self.child.id() as i32), libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.child.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        #[cfg(unix)]
        unsafe {
            libc::kill(-(self.child.id() as i32), libc::SIGKILL);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.server.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn call(session: &Session, op: Operation) -> Response {
    session.execute(&Request::new(Some(session.id().into()), op))
}
fn observe(session: &Session, resource: &str) -> Value {
    let response = call(
        session,
        Operation::Observe {
            resource_id: resource.into(),
            max_nodes: 500,
            view: Default::default(),
        },
    );
    assert!(response.error.is_none(), "{response:?}");
    response.data.unwrap()
}
fn find(session: &Session, observation: &Value, role: &str, name: &str) -> Target {
    let response = call(
        session,
        Operation::Find {
            observation_id: observation["observation_id"].as_str().unwrap().into(),
            locator: Box::new(Locator {
                name: Some(name.into()),
                role: Some(role.into()),
                ..Default::default()
            }),
            expect: Default::default(),
        },
    );
    assert!(response.error.is_none(), "find {role}/{name}: {response:?}");
    serde_json::from_value(response.data.unwrap()["target"].clone()).unwrap()
}
fn document(session: &Session, observation: &Value) -> Target {
    let response = call(
        session,
        Operation::Find {
            observation_id: observation["observation_id"].as_str().unwrap().into(),
            locator: Box::new(Locator {
                role: Some("document".into()),
                ..Default::default()
            }),
            expect: Default::default(),
        },
    );
    assert!(response.error.is_none(), "find document: {response:?}");
    serde_json::from_value(response.data.unwrap()["target"].clone()).unwrap()
}
fn act(session: &Session, target: Target, action: Action) -> Response {
    call(
        session,
        Operation::Act {
            target,
            action,
            verify: None,
        },
    )
}
fn node<'a>(observation: &'a Value, name: &str) -> &'a Value {
    observation["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["name"] == name)
        .unwrap_or_else(|| panic!("no node named {name}"))
}
fn actions(observation: &Value, name: &str) -> Vec<String> {
    serde_json::from_value(node(observation, name)["actions"].clone()).unwrap()
}
fn status(observation: &Value) -> &str {
    observation["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["name"] == "Status")
        .unwrap()["value"]
        .as_str()
        .unwrap()
}

/// Sessions hold the per-user input lease until they close, so the browser
/// tests take turns instead of refusing each other with RESOURCE_BUSY.
fn serial() -> std::sync::MutexGuard<'static, ()> {
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}
fn session_for(fixture: &Fixture) -> (Session, Arc<BrowserBackend>) {
    let backend = Arc::new(BrowserBackend::new(fixture.port));
    let session = Session::new(
        vec![backend.clone()],
        Policy {
            allow_input: true,
            ..Default::default()
        },
    );
    (session, backend)
}
/// A session restricted to the server's resource allowlist, still allowed to
/// drive input so a fixture dialog can be opened.
fn granted_session(fixture: &Fixture, resources: impl IntoIterator<Item = String>) -> Session {
    Session::new(
        vec![Arc::new(BrowserBackend::new(fixture.port))],
        Policy {
            allow_input: true,
            resources: Some(resources.into_iter().collect()),
            ..Default::default()
        },
    )
}
/// The resources listed now, after control_targets.
fn targets(session: &Session) -> Vec<Value> {
    let response = call(session, Operation::Targets { provider: None });
    assert!(response.error.is_none(), "{response:?}");
    let data = response.data.unwrap();
    // A failed listing is not an empty one: it would make a closed tab
    // look gone and drop every resource the test still uses.
    assert!(
        data["unavailable"].get(browser::PROVIDER).is_none(),
        "the browser could not be listed: {data}"
    );
    data["resources"].as_array().unwrap().clone()
}
/// The main frame of the page with this id.
fn main_of(session: &Session, page_id: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(found) = targets(session)
            .iter()
            .find(|r| r["metadata"]["page_id"] == page_id && r["metadata"]["main_frame"] == true)
        {
            return found["resource_id"].as_str().unwrap().to_string();
        }
        assert!(Instant::now() < deadline, "page {page_id} was not listed");
        std::thread::sleep(Duration::from_millis(50));
    }
}
fn call_within(session: &Session, op: Operation, timeout_ms: u64) -> Response {
    let mut request = Request::new(Some(session.id().into()), op);
    request.timeout_ms = timeout_ms;
    session.execute(&request)
}
fn wait_until(session: &Session, resource: &str, name: &str, condition: WaitCondition) -> Response {
    call_within(
        session,
        Operation::Wait {
            resource_id: resource.into(),
            locator: Box::new(Locator {
                name: Some(name.into()),
                ..Default::default()
            }),
            condition,
            states: None,
            max_nodes: 500,
            interval_ms: Some(100),
        },
        10_000,
    )
}

fn value<'a>(observation: &'a Value, name: &str) -> &'a str {
    node(observation, name)["value"]
        .as_str()
        .unwrap_or_default()
}
/// Observe the main frame and act on the node with this role and name.
fn act_on(session: &Session, main: &str, role: &str, name: &str, action: Action) -> Response {
    let observed = observe(session, main);
    let target = find(session, &observed, role, name);
    act(session, target, action)
}
fn keys(keys: &[&str]) -> Action {
    Action::Key {
        hold_ms: None,
        keys: keys.iter().map(|k| k.to_string()).collect(),
    }
}
fn type_text(text: &str, mode: Option<TypeMode>) -> Action {
    Action::TypeText {
        text: text.into(),
        mode,
        input_timing: None,
    }
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn delegated_icons_click_without_advertising_unusable_keyboard_input() {
    let _serial = serial();
    let fixture = Fixture::new();
    let (session, _) = session_for(&fixture);
    let main = main_of(&session, &fixture.page_id);
    assert!(
        wait_until(&session, &main, "Delegated login", WaitCondition::Appears)
            .error
            .is_none()
    );
    let observed = observe(&session, &main);
    for name in ["Plain container", "Delegated login"] {
        assert!(!actions(&observed, name).contains(&"focus".to_string()));
        assert!(!actions(&observed, name).contains(&"key".to_string()));
    }
    assert!(actions(&observed, "Delegated login").contains(&"click".to_string()));
    // The cursor is inherited: the icon inside shows it too, but the click
    // belongs to its container. Items picked from a pointer list keep it.
    assert!(!actions(&observed, "Login icon").contains(&"click".to_string()));
    assert!(actions(&observed, "Menu item").contains(&"click".to_string()));
    for name in ["Plain container", "Delegated login"] {
        let refused = act_on(&session, &main, "generic", name, keys(&["Enter"]));
        assert_eq!(refused.commit_state, CommitState::NotCommitted);
        assert_eq!(refused.error.unwrap()["code"], "CONTROL.ACTION_UNSUPPORTED");
        let refused = act_on(&session, &main, "generic", name, Action::Focus {});
        assert_eq!(refused.commit_state, CommitState::NotCommitted);
        assert_eq!(refused.error.unwrap()["code"], "CONTROL.ACTION_UNSUPPORTED");
    }
    let focused = act_on(
        &session,
        &main,
        "generic",
        "Focusable container",
        Action::Focus {},
    );
    assert!(focused.error.is_none(), "{focused:?}");
    let clicked = act_on(
        &session,
        &main,
        "generic",
        "Delegated login",
        Action::click(),
    );
    assert!(clicked.error.is_none(), "{clicked:?}");
    assert_eq!(
        value(&observe(&session, &main), "Status"),
        "delegated:false"
    );
    let clicked = act_on(
        &session,
        &main,
        "generic",
        "Delegated login",
        trusted_click(),
    );
    assert!(clicked.error.is_none(), "{clicked:?}");
    assert_eq!(value(&observe(&session, &main), "Status"), "delegated:true");
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn a_recorded_browser_task_replays_as_saved_steps() {
    use aad_browser::recording::{Options, Recorder};
    let _serial = serial();
    let fixture = Fixture::new();
    let (session, _) = session_for(&fixture);
    let main = main_of(&session, &fixture.page_id);
    assert!(
        wait_until(&session, &main, "Status", WaitCondition::Appears)
            .error
            .is_none()
    );
    let out = fixture.root.join("recording");
    let recorder = Recorder::start(Options {
        port: fixture.port,
        page: fixture.page_id.clone(),
        out: out.clone(),
        seconds: 0,
        redact_network: true,
        screenshots: false,
        body_limit: 0,
        max_bytes: 1 << 20,
        follow_popups: false,
        checkpoints: false,
    })
    .unwrap();
    let finish = Arc::new(AtomicBool::new(false));
    let finished = finish.clone();
    let recording = std::thread::spawn(move || recorder.run(&finished).map_err(|e| e.to_string()));
    // What a person does: types a name, then saves.
    let typed = act_on(&session, &main, "textbox", "Name", type_text("Ada", None));
    assert!(typed.error.is_none(), "{typed:?}");
    let saved = act_on(&session, &main, "button", "Save", trusted_click());
    assert!(saved.error.is_none(), "{saved:?}");
    std::thread::sleep(Duration::from_millis(800));
    finish.store(true, Ordering::SeqCst);
    recording.join().unwrap().unwrap();

    let recorded = std::fs::read_to_string(out.join("steps.jsonl")).unwrap();
    let batch = recording::from_browser_steps(&recorded, &mut 1).unwrap();
    let summary: Vec<(String, Value)> = batch
        .steps
        .iter()
        .map(|s| {
            (
                s.locator.name.clone().unwrap_or_default(),
                s.action.as_ref().unwrap()["type"].clone(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            ("Name".into(), json!("fill")),
            ("Save".into(), json!("click"))
        ],
        "skipped: {:?}",
        batch.skipped
    );
    assert_eq!(batch.steps[0].action.as_ref().unwrap()["value"], "Ada");
    assert_eq!(
        batch.steps[0].app.url.as_deref(),
        Some(fixture.url.as_str())
    );

    // The same page afresh: the replay finds both elements again by role and
    // name, among the page and its same-site frame, and has the same effect.
    let body = document(&session, &observe(&session, &main));
    assert!(act(&session, body, Action::Reload {}).error.is_none());
    let main = main_of(&session, &fixture.page_id);
    assert!(
        wait_until(&session, &main, "Status", WaitCondition::Appears)
            .error
            .is_none()
    );
    assert_eq!(value(&observe(&session, &main), "Name"), "");
    for step in &batch.steps {
        steps::perform(
            &session,
            step,
            &serde_json::Map::new(),
            Duration::from_secs(10),
        )
        .unwrap_or_else(|e| panic!("step {}: {e:?}", step.id));
    }
    let observed = observe(&session, &main);
    assert_eq!(value(&observed, "Name"), "Ada");
    assert!(
        status(&observed).starts_with("clicked:"),
        "{}",
        status(&observed)
    );
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn typing_sends_trusted_keystrokes_and_shortcuts_stay_on_the_focused_field() {
    let _serial = serial();
    let fixture = Fixture::new();
    let (session, _) = session_for(&fixture);
    let main = main_of(&session, &fixture.page_id);
    let ready = wait_until(&session, &main, "Typed", WaitCondition::Appears);
    assert!(ready.error.is_none(), "{ready:?}");
    let observed = observe(&session, &main);
    assert!(actions(&observed, "Typed").contains(&"type_text".to_string()));
    assert!(!actions(&observed, "Save").contains(&"type_text".to_string()));
    // Keys mode: real key events with key, code and the text they type.
    let typed = act_on(
        &session,
        &main,
        "textbox",
        "Typed",
        type_text("Ab1!", Some(TypeMode::Keys)),
    );
    assert!(typed.error.is_none(), "{typed:?}");
    assert_eq!(typed.data.unwrap()["backend_result"]["keystrokes"], 4);
    let observed = observe(&session, &main);
    assert_eq!(value(&observed, "Typed"), "Ab1!");
    assert_eq!(
        value(&observed, "Key log"),
        "d:A:true p:A d:b:true p:b d:1:true p:1 d:!:true p:! "
    );
    // A character a US layout has no key for is refused before anything is sent.
    let refused = act_on(
        &session,
        &main,
        "textbox",
        "Typed",
        type_text("é", Some(TypeMode::Keys)),
    );
    assert_eq!(refused.commit_state, CommitState::NotCommitted);
    assert_eq!(refused.error.unwrap()["code"], "CONTROL.INVALID_REQUEST");
    // Ctrl+A selects the field's text, so typing replaces it; unicode mode
    // inserts any character.
    let selected = act_on(&session, &main, "textbox", "Typed", keys(&["ctrl", "a"]));
    assert!(selected.error.is_none(), "{selected:?}");
    let typed = act_on(&session, &main, "textbox", "Typed", type_text("Zé日", None));
    assert!(typed.error.is_none(), "{typed:?}");
    assert_eq!(value(&observe(&session, &main), "Typed"), "Zé日");
    // Shift+Arrow extends the selection; Backspace removes it.
    for chord in [
        &["shift", "ArrowLeft"][..],
        &["shift", "ArrowLeft"],
        &["Backspace"],
    ] {
        let pressed = act_on(&session, &main, "textbox", "Typed", keys(chord));
        assert!(pressed.error.is_none(), "{chord:?}: {pressed:?}");
    }
    assert_eq!(value(&observe(&session, &main), "Typed"), "Z");
    // Undo brings the deleted text back.
    let undone = act_on(&session, &main, "textbox", "Typed", keys(&["ctrl", "z"]));
    assert!(undone.error.is_none(), "{undone:?}");
    assert_eq!(value(&observe(&session, &main), "Typed"), "Zé日");
    // OS modifiers and function keys outside the supported set remain refused.
    for chord in [&["F12"][..], &["alt", "F4"], &["ctrl", "Tab"]] {
        let refused = act_on(&session, &main, "textbox", "Typed", keys(chord));
        assert_eq!(refused.commit_state, CommitState::NotCommitted, "{chord:?}");
        assert_eq!(
            refused.error.unwrap()["code"],
            "CONTROL.ACTION_UNSUPPORTED",
            "{chord:?}"
        );
    }
    assert_eq!(
        targets(&session)
            .iter()
            .filter(|r| r["metadata"]["main_frame"] == true)
            .count(),
        1,
        "no tab was opened"
    );
}

#[test]
#[ignore = "requires isolated Chromium; set AAD_TEST_HEADED=1 to also verify native browser UI"]
fn page_shortcuts_reach_editors_without_falling_back_to_browser_ui() {
    let _serial = serial();
    let headed = std::env::var("AAD_TEST_HEADED").as_deref() == Ok("1");
    let fixture = Fixture::with_mode(false, headed);
    let (session, _) = session_for(&fixture);
    let main = main_of(&session, &fixture.page_id);
    let ready = wait_until(&session, &main, "Typed", WaitCondition::Appears);
    assert!(ready.error.is_none(), "{ready:?}");
    assert_eq!(
        page_value(
            &fixture,
            r#"document.title='AAD page shortcut fixture';
        document.body.innerHTML='<textarea aria-label="Shortcut editor"></textarea><output aria-label="Shortcut effect">ready</output>';
        window.keyEffects=[];window.editorHandlesKeys=false;
        document.querySelector('textarea').addEventListener('keydown',e=>{
            window.keyEffects.push(['down',e.key,e.ctrlKey,e.shiftKey,e.isTrusted]);
            if(window.editorHandlesKeys){e.preventDefault();document.querySelector('output').value='handled:'+e.key;}
        });
        document.querySelector('textarea').addEventListener('keyup',e=>window.keyEffects.push(['up',e.key,e.ctrlKey,e.shiftKey,e.isTrusted]));true"#
        ),
        true
    );
    assert!(act_on(
        &session,
        &main,
        "textbox",
        "Shortcut editor",
        Action::Focus {}
    )
    .error
    .is_none());

    // In headed validation a separate, read-only native provider checks the
    // real Chrome application, including its toolbar and native dialogs.
    let native = if headed {
        let (backends, failures) = native::backends();
        assert!(
            failures.is_empty(),
            "native UI verification unavailable: {failures:?}"
        );
        let backend = backends.into_iter().next().expect("native UI verifier");
        let deadline = Instant::now() + Duration::from_secs(10);
        let resource = loop {
            let resources = backend.resources(Duration::from_secs(3)).unwrap();
            if let Some(resource) = resources
                .into_iter()
                .find(|resource| resource.resource.metadata["process_id"] == fixture.child.id())
            {
                break resource;
            }
            assert!(
                Instant::now() < deadline,
                "fixture browser never appeared in native accessibility"
            );
            std::thread::sleep(Duration::from_millis(100));
        };
        Some((backend, resource.selector))
    } else {
        None
    };
    let native_state = || -> Value {
        let Some((backend, selector)) = &native else {
            return Value::Null;
        };
        let observed = backend
            .observe(selector, 2000, Duration::from_secs(5))
            .unwrap();
        assert_ne!(
            observed["truncated"], true,
            "native browser capture must be complete"
        );
        let nodes = observed["nodes"].as_array().unwrap();
        assert!(
            nodes
                .iter()
                .any(|node| node["name"] == "Shortcut editor" && node["states"]["focused"] == true),
            "native focus left the fixture editor: {observed}"
        );
        json!(nodes
            .iter()
            .filter(|node| matches!(
                node["role"].as_str(),
                Some("window" | "frame" | "dialog" | "alert" | "alertdialog")
            ))
            .map(|node| json!([node["role"], node["name"]]))
            .collect::<Vec<_>>())
    };
    let initial_native = native_state();
    let initial_pages = targets(&session)
        .iter()
        .filter(|resource| resource["metadata"]["main_frame"] == true)
        .count();
    for handled in [true, false] {
        assert_eq!(
            page_value(
                &fixture,
                &format!("window.editorHandlesKeys={handled};true")
            ),
            true
        );
        for chord in [
            &["ctrl", "k"][..],
            &["ctrl", "s"],
            &["ctrl", "f"],
            &["ctrl", "p"],
            &["ctrl", "l"],
            &["ctrl", "t"],
            &["ctrl", "w"],
            &["ctrl", "shift", "n"],
            &["ctrl", "shift", "i"],
        ] {
            assert_eq!(
                page_value(
                    &fixture,
                    "window.keyEffects=[];document.querySelector('output').value='ready';true"
                ),
                true
            );
            let result = act_on(&session, &main, "textbox", "Shortcut editor", keys(chord));
            assert!(
                result.error.is_none(),
                "{chord:?}, handler={handled}: {result:?}"
            );
            let shift = chord.contains(&"shift");
            let letter = chord.last().unwrap();
            let key = if shift {
                letter.to_ascii_uppercase()
            } else {
                letter.to_string()
            };
            assert_eq!(
                page_value(&fixture, "window.keyEffects"),
                json!([
                    ["down", key, true, shift, true],
                    ["up", key, true, shift, true]
                ])
            );
            assert_eq!(
                page_value(&fixture, "document.querySelector('output').value"),
                if handled {
                    json!(format!("handled:{key}"))
                } else {
                    json!("ready")
                }
            );
            assert_eq!(page_value(&fixture,"document.hasFocus() && document.activeElement===document.querySelector('textarea')"),true);
            assert_eq!(page_value(&fixture, "location.href"), fixture.url);
            assert_eq!(
                targets(&session)
                    .iter()
                    .filter(|resource| resource["metadata"]["main_frame"] == true)
                    .count(),
                initial_pages
            );
            assert_eq!(
                native_state(),
                initial_native,
                "browser window/dialog changed after {chord:?}"
            );
        }
    }
    eprintln!(
        "page shortcut validation: headed={headed}, native_ui_checked={}",
        native.is_some()
    );
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn a_timed_out_page_key_still_releases_before_any_more_typing() {
    let _serial = serial();
    let fixture = Fixture::new();
    let (session, _) = session_for(&fixture);
    let main = main_of(&session, &fixture.page_id);
    let ready = wait_until(&session, &main, "Typed", WaitCondition::Appears);
    assert!(ready.error.is_none(), "{ready:?}");
    let gate = TcpListener::bind("127.0.0.1:0").unwrap();
    gate.set_nonblocking(true).unwrap();
    assert_eq!(
        page_value(
            &fixture,
            &r#"window.releaseProof=[];
        const field=document.getElementById('typed');
        field.addEventListener('keydown',e=>{window.releaseProof.push('down:'+e.key);if(e.ctrlKey&&e.key==='k'){const wait=new XMLHttpRequest();wait.open('GET','KEY_GATE',false);wait.send();}});
        field.addEventListener('keyup',e=>window.releaseProof.push('up:'+e.key));true"#
                .replace("KEY_GATE", &format!("http://{}/cors-probe", gate.local_addr().unwrap())),
        ),
        true
    );
    let observed = observe(&session, &main);
    let target = find(&session, &observed, "textbox", "Typed");
    let mut request = Request::new(
        Some(session.id().into()),
        Operation::Act {
            target,
            action: keys(&["ctrl", "k"]),
            verify: None,
        },
    );
    request.timeout_ms = 1000;
    let response = std::thread::scope(|scope| {
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let session = &session;
        let request = &request;
        let pending = scope.spawn(move || {
            started_tx.send(Instant::now()).unwrap();
            session.execute(request)
        });
        let started = started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let deadline = started + Duration::from_millis(request.timeout_ms);
        let stream = loop {
            match gate.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("key gate: {e}"),
            }
            assert!(Instant::now() < deadline, "keydown never reached its gate");
            std::thread::sleep(Duration::from_millis(5));
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        assert_eq!(
            stream.peek(&mut [0]).unwrap(),
            1,
            "keydown gate sent no request"
        );
        assert!(
            Instant::now() < deadline,
            "keydown reached its gate too late"
        );
        // Keep keyDown pending until the request times out, then give the
        // existing 200 ms cleanup budget room to dispatch and confirm keyUp.
        let release_at = deadline + Duration::from_millis(50);
        std::thread::sleep(release_at.saturating_duration_since(Instant::now()));
        respond(stream, "");
        pending.join().unwrap()
    });
    let proof = page_value(&fixture, "window.releaseProof");
    eprintln!("timed-out key: {response:?}; page events: {proof}");
    let error = response.error.as_ref().expect("keyDown must time out");
    assert_eq!(error["code"], "CONTROL.TIMEOUT", "{response:?}");
    assert_eq!(response.effect, "unknown");
    assert_eq!(response.commit_state, CommitState::Unknown);
    assert_eq!(
        error["details"]["key_released"], true,
        "{response:?}; page events: {proof}"
    );
    assert_eq!(proof, json!(["down:k", "up:k"]));
    let typed = act_on(
        &session,
        &main,
        "textbox",
        "Typed",
        type_text("z", Some(TypeMode::Keys)),
    );
    assert!(typed.error.is_none(), "{typed:?}");
    assert_eq!(value(&observe(&session, &main), "Typed"), "z");
    assert_eq!(
        page_value(&fixture, "window.releaseProof"),
        json!(["down:k", "up:k", "down:z", "up:z"])
    );
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn closed_shadow_hosts_are_observed_visual_surfaces_with_trusted_pointer_input() {
    use base64::Engine;
    let _serial = serial();
    let fixture = Fixture::new();
    let (session, _) = session_for(&fixture);
    let main = main_of(&session, &fixture.page_id);
    let ready = wait_until(&session, &main, "Typed", WaitCondition::Appears);
    assert!(ready.error.is_none(), "{ready:?}");
    assert_eq!(
        page_value(
            &fixture,
            r#"document.body.innerHTML='<x-private aria-label="Private panel" style="display:block;width:300px;height:120px"></x-private><x-plain aria-label="Plain custom element" style="display:block;width:300px;height:30px"></x-plain>';
        window.privateEvents=[];
        const host=document.querySelector('x-private'),root=host.attachShadow({mode:'closed'});
        root.innerHTML='<canvas aria-label="Internal drawing" width="300" height="120" style="display:block"></canvas>';
        const canvas=root.querySelector('canvas'),ctx=canvas.getContext('2d');
        window.privateCanvas=canvas;
        canvas.addEventListener('mousedown',e=>{window.privateEvents.push(['down',e.isTrusted]);ctx.fillStyle='red';ctx.fillRect(0,0,300,120);});
        canvas.addEventListener('mousemove',e=>{if(e.buttons===1){ctx.fillStyle='blue';ctx.fillRect(e.offsetX-4,e.offsetY-4,8,8);}});
        canvas.addEventListener('mouseup',e=>window.privateEvents.push(['up',e.isTrusted]));
        canvas.addEventListener('wheel',e=>{e.preventDefault();window.privateEvents.push(['wheel',e.deltaY,e.isTrusted]);},{passive:false});
        host.shadowRoot===null"#
        ),
        true
    );
    let observed = observe(&session, &main);
    assert!(!observed["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|n| n["name"] == "Internal drawing"));
    assert_eq!(node(&observed, "Private panel")["surface"], "closed_shadow");
    let capabilities = &node(&observed, "Private panel")["capabilities"];
    for name in ["click", "hover", "scroll", "drag"] {
        assert!(
            capabilities.as_array().unwrap().contains(&json!(name)),
            "{capabilities}"
        );
    }
    assert!(!capabilities.as_array().unwrap().contains(&json!("fill")));
    assert!(!capabilities
        .as_array()
        .unwrap()
        .contains(&json!("type_text")));
    assert!(actions(&observed, "Plain custom element").is_empty());
    let target =
        serde_json::from_value(node(&observed, "Private panel")["target"].clone()).unwrap();
    let clicked = act(&session, target, Action::click());
    assert!(clicked.error.is_none(), "{clicked:?}");
    assert_eq!(
        page_value(&fixture, "window.privateEvents"),
        json!([["down", true], ["up", true]])
    );

    // Decode the public screenshot independently of DOM and event assertions.
    let observed = observe(&session, &main);
    let target =
        serde_json::from_value(node(&observed, "Private panel")["target"].clone()).unwrap();
    let captured = call(&session, Operation::Capture { target });
    assert!(captured.error.is_none(), "{captured:?}");
    let captured = captured.data.unwrap();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(captured["data"].as_str().unwrap())
        .unwrap();
    let image = image::load_from_memory(&bytes).unwrap().into_rgb8();
    assert_eq!(image.dimensions(), (300, 120));
    assert_eq!(image.get_pixel(150, 60).0, [255, 0, 0]);

    // Drilling into the observed host preserves its capability and anchor.
    let observed = observe(&session, &main);
    let target =
        serde_json::from_value(node(&observed, "Private panel")["target"].clone()).unwrap();
    let scoped = observe_view(
        &session,
        &main,
        View {
            scope_target: Some(target),
            ..Default::default()
        },
    );
    assert!(scoped.error.is_none(), "{scoped:?}");
    let scoped = scoped.data.unwrap();
    assert_eq!(scoped["nodes"].as_array().unwrap().len(), 1);
    let target: Target =
        serde_json::from_value(node(&scoped, "Private panel")["target"].clone()).unwrap();
    let dragged = act(
        &session,
        target.clone(),
        Action::Drag {
            path: Vec::new(),
            to: target,
            button: None,
            fraction: Some(Fraction { fx: 0.2, fy: 0.5 }),
            to_fraction: Some(Fraction { fx: 0.8, fy: 0.5 }),
            modifiers: Vec::new(),
            hold_ms: None,
            input_timing: None,
        },
    );
    assert!(dragged.error.is_none(), "{dragged:?}");
    assert_eq!(
        page_value(
            &fixture,
            "Array.from(window.privateCanvas.getContext('2d').getImageData(150,60,1,1).data)"
        ),
        json!([0, 0, 255, 255])
    );
    assert_eq!(page_value(&fixture, "window.privateEvents=[];true"), true);
    let observed = observe(&session, &main);
    let target =
        serde_json::from_value(node(&observed, "Private panel")["target"].clone()).unwrap();
    let scrolled = act(
        &session,
        target,
        Action::Scroll {
            direction: Direction::Down,
            notches: Some(1),
            fraction: None,
            input_timing: None,
        },
    );
    assert!(scrolled.error.is_none(), "{scrolled:?}");
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        let events = page_value(&fixture, "window.privateEvents");
        if events == json!([["wheel", 100, true]]) {
            break;
        }
        assert!(Instant::now() < until, "{events}");
        std::thread::sleep(Duration::from_millis(20));
    }

    let observed = observe(&session, &main);
    let target =
        serde_json::from_value(node(&observed, "Private panel")["target"].clone()).unwrap();
    assert_eq!(page_value(&fixture,"window.privateEvents=[];const cover=document.createElement('div');cover.id='cover';cover.style='position:fixed;inset:0;background:white;z-index:999';document.body.append(cover);true"),true);
    assert_eq!(
        act(&session, target, Action::click()).error.unwrap()["code"],
        "CONTROL.OCCLUDED"
    );
    assert_eq!(page_value(&fixture, "window.privateEvents"), json!([]));
    assert_eq!(
        page_value(&fixture, "document.getElementById('cover').remove();true"),
        true
    );

    // The marker belongs to this element identity, never its tag or name.
    let observed = observe(&session, &main);
    let target =
        serde_json::from_value(node(&observed, "Private panel")["target"].clone()).unwrap();
    assert_eq!(page_value(&fixture,"const old=document.querySelector('x-private');old.replaceWith(old.cloneNode(false));true"),true);
    assert_eq!(
        act(&session, target, Action::click()).error.unwrap()["code"],
        "CONTROL.STALE_TARGET"
    );
    let replaced = observe(&session, &main);
    assert!(node(&replaced, "Private panel")["surface"].is_null());
    assert!(actions(&replaced, "Private panel").is_empty());
    // Truncated observations must still identify hosts in their retained nodes.
    assert_eq!(page_value(&fixture,"document.querySelector('x-private').attachShadow({mode:'closed'}).innerHTML='<button>Inside</button>';for(let i=0;i<2100;i++){const p=document.createElement('p');p.textContent='row';document.body.append(p);}true"),true);
    let large = call(
        &session,
        Operation::Observe {
            resource_id: main.clone(),
            max_nodes: 2000,
            view: Default::default(),
        },
    );
    assert!(large.error.is_none(), "{large:?}");
    let large = large.data.unwrap();
    assert_eq!(large["nodes"].as_array().unwrap().len(), 2000);
    assert_eq!(large["truncated"], true);
    assert_eq!(node(&large, "Private panel")["surface"], "closed_shadow");
    assert_eq!(page_value(&fixture,"for(let i=0;i<10000;i++){const p=document.createElement('p');p.textContent='row';document.body.append(p);}true"),true);
    let large = observe(&session, &main);
    assert_eq!(
        large["metadata"]["closed_shadow_inspection"]["complete"],
        false
    );
    let host = serde_json::from_value(node(&large, "Private panel")["target"].clone()).unwrap();
    let scoped = observe_view(
        &session,
        &main,
        View {
            scope_target: Some(host),
            ..Default::default()
        },
    );
    assert!(scoped.error.is_none(), "{scoped:?}");
    let scoped = scoped.data.unwrap();
    assert_eq!(
        scoped["metadata"]["closed_shadow_inspection"]["complete"],
        true
    );
    assert_eq!(node(&scoped, "Private panel")["surface"], "closed_shadow");
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn closed_shadow_passwords_block_surface_input_and_covering_captures() {
    let _serial = serial();
    let fixture = Fixture::new();
    let (session, _) = session_for(&fixture);
    let main = main_of(&session, &fixture.page_id);
    let ready = wait_until(&session, &main, "Typed", WaitCondition::Appears);
    assert!(ready.error.is_none(), "{ready:?}");
    assert_eq!(
        page_value(
            &fixture,
            r#"document.body.innerHTML='<div aria-label="Private login" tabindex="0" style="display:block;width:300px;height:120px"></div>';
        window.privateHost=document.querySelector('div');window.privateRoot=privateHost.attachShadow({mode:'closed'});
        privateRoot.innerHTML='<button>Login</button>';window.privateClicks=0;privateHost.addEventListener('click',()=>window.privateClicks++);true"#
        ),
        true
    );
    let target = |observed: &Value| {
        serde_json::from_value::<Target>(node(observed, "Private login")["target"].clone()).unwrap()
    };
    let observed = observe(&session, &main);
    let before = target(&observed);
    assert_eq!(
        page_value(
            &fixture,
            r#"window.privatePassword=document.createElement('input');privatePassword.type='password';privatePassword.value='closed-synthetic-private';privateRoot.append(privatePassword);true"#
        ),
        true
    );
    assert_eq!(
        act(&session, before, Action::click()).error.unwrap()["code"],
        "CONTROL.ACTION_UNSUPPORTED"
    );
    assert_eq!(page_value(&fixture, "window.privateClicks"), 0);
    let observed = observe(&session, &main);
    assert_eq!(
        node(&observed, "Private login")["states"]["protected"],
        true
    );
    assert_eq!(node(&observed, "Private login")["capabilities"], json!([]));
    assert!(!observed.to_string().contains("closed-synthetic-private"));
    assert_eq!(
        act(&session, target(&observed), keys(&["a"]))
            .error
            .unwrap()["code"],
        "POLICY.DENIED"
    );
    assert_eq!(
        call(
            &session,
            Operation::Capture {
                target: target(&observed)
            }
        )
        .error
        .unwrap()["code"],
        "CONTROL.ACTION_UNSUPPORTED"
    );
    assert_eq!(
        capture_document(&session, &main).error.unwrap()["code"],
        "CONTROL.ACTION_UNSUPPORTED"
    );

    // A reveal toggle and a fresh observation must not erase known protection.
    assert_eq!(
        page_value(&fixture, "privatePassword.type='text';true"),
        true
    );
    let revealed = observe(&session, &main);
    assert_eq!(
        node(&revealed, "Private login")["states"]["protected"],
        true
    );
    assert_eq!(
        capture_document(&session, &main).error.unwrap()["code"],
        "CONTROL.ACTION_UNSUPPORTED"
    );
    // Moving the revealed field outside the host retains its identity too.
    assert_eq!(page_value(&fixture,"privatePassword.setAttribute('aria-label','Moved private field');document.body.append(privatePassword);true"),true);
    let moved = observe(&session, &main);
    assert_eq!(node(&moved, "Moved private field")["value"], Value::Null);
    assert_eq!(
        capture_document(&session, &main).error.unwrap()["code"],
        "CONTROL.ACTION_UNSUPPORTED"
    );
    assert_eq!(page_value(&fixture, "privatePassword.remove();true"), true);
    assert!(capture_document(&session, &main).error.is_none());

    // Every private field must be remembered, not just the first match.
    assert_eq!(page_value(&fixture,"window.privatePair=['Private one','Private two'].map(name=>{const input=document.createElement('input');input.type='password';input.value='pair-private';input.setAttribute('aria-label',name);privateRoot.append(input);return input;});true"),true);
    observe(&session, &main);
    assert_eq!(
        page_value(
            &fixture,
            "for(const input of privatePair){input.type='text';document.body.append(input);}true"
        ),
        true
    );
    let moved = observe(&session, &main);
    for name in ["Private one", "Private two"] {
        assert_eq!(node(&moved, name)["value"], Value::Null, "{name}");
        assert_eq!(node(&moved, name)["states"]["protected"], true, "{name}");
    }
    assert!(!moved.to_string().contains("pair-private"));
    assert_eq!(
        capture_document(&session, &main).error.unwrap()["code"],
        "CONTROL.ACTION_UNSUPPORTED"
    );
    assert_eq!(
        page_value(
            &fixture,
            "for(const input of privatePair)input.remove();true"
        ),
        true
    );
    assert!(capture_document(&session, &main).error.is_none());

    // A newly attached nested closed root is inspected before the next write.
    let observed = observe(&session, &main);
    let before = target(&observed);
    assert_eq!(page_value(&fixture,"const nested=document.createElement('div');privateRoot.append(nested);nested.attachShadow({mode:'closed'}).innerHTML='<input type=password>';true"),true);
    assert_eq!(
        act(&session, before, Action::click()).error.unwrap()["code"],
        "CONTROL.ACTION_UNSUPPORTED"
    );
    assert_eq!(
        capture_document(&session, &main).error.unwrap()["code"],
        "CONTROL.ACTION_UNSUPPORTED"
    );
    assert_eq!(
        page_value(&fixture, "privateRoot.replaceChildren();true"),
        true
    );
    assert!(capture_document(&session, &main).error.is_none());

    // An unobserved child frame may still appear in a main-frame screenshot.
    assert_eq!(page_value(&fixture,"window.privateFrame=document.createElement('iframe');privateFrame.src='/frame';document.body.append(privateFrame);true"),true);
    let until = Instant::now() + Duration::from_secs(3);
    loop {
        if page_value(
            &fixture,
            "!!privateFrame.contentDocument.querySelector('input')",
        ) == true
        {
            break;
        }
        assert!(Instant::now() < until, "child fixture did not load");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(page_value(&fixture,"const inner=privateFrame.contentDocument.createElement('div');inner.style='width:120px;height:40px';privateFrame.contentDocument.body.append(inner);inner.attachShadow({mode:'closed'}).innerHTML='<input type=password>';true"),true);
    assert_eq!(
        capture_document(&session, &main).error.unwrap()["code"],
        "CONTROL.ACTION_UNSUPPORTED"
    );
    assert_eq!(page_value(&fixture, "privateFrame.remove();true"), true);
    assert!(capture_document(&session, &main).error.is_none());
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn fractions_stay_relative_to_the_full_element_when_the_viewport_clips_it() {
    let _serial = serial();
    let fixture = Fixture::new();
    let (session, _) = session_for(&fixture);
    let main = main_of(&session, &fixture.page_id);
    let ready = wait_until(&session, &main, "Typed", WaitCondition::Appears);
    assert!(ready.error.is_none(), "{ready:?}");
    assert_eq!(
        page_value(
            &fixture,
            r#"document.body.innerHTML='<canvas aria-label="Clipped surface" width="1200" height="120" style="position:fixed;left:-300px;top:30px"></canvas>';
        window.fractionEvents=[];const surface=document.querySelector('canvas');
        for(const kind of ['mousedown','mouseup'])surface.addEventListener(kind,e=>{
            const box=surface.getBoundingClientRect();
            window.fractionEvents.push([kind,Math.round(e.clientX-box.left),Math.round(e.clientY-box.top),e.isTrusted]);
        });true"#
        ),
        true
    );
    let click = |fraction| Action::Click {
        input_timing: None,
        button: None,
        count: None,
        fraction,
        modifiers: Vec::new(),
        hold_ms: None,
    };
    let clicked = act_on(
        &session,
        &main,
        "canvas",
        "Clipped surface",
        click(Some(Fraction { fx: 0.5, fy: 0.5 })),
    );
    assert!(clicked.error.is_none(), "{clicked:?}");
    assert_eq!(
        page_value(&fixture, "window.fractionEvents"),
        json!([["mousedown", 600, 60, true], ["mouseup", 600, 60, true]])
    );
    assert_eq!(page_value(&fixture, "window.fractionEvents=[];true"), true);
    let invisible = act_on(
        &session,
        &main,
        "canvas",
        "Clipped surface",
        click(Some(Fraction { fx: 0.1, fy: 0.5 })),
    );
    assert_eq!(invisible.error.unwrap()["code"], "CONTROL.OCCLUDED");
    assert_eq!(page_value(&fixture, "window.fractionEvents"), json!([]));
    let observed = observe(&session, &main);
    let surface = find(&session, &observed, "canvas", "Clipped surface");
    let dragged = act(
        &session,
        surface.clone(),
        Action::Drag {
            path: Vec::new(),
            to: surface,
            button: None,
            fraction: Some(Fraction { fx: 0.3, fy: 0.5 }),
            to_fraction: Some(Fraction { fx: 0.8, fy: 0.5 }),
            modifiers: Vec::new(),
            hold_ms: None,
            input_timing: None,
        },
    );
    assert!(dragged.error.is_none(), "{dragged:?}");
    assert_eq!(
        page_value(&fixture, "window.fractionEvents"),
        json!([["mousedown", 360, 60, true], ["mouseup", 960, 60, true]])
    );
    assert_eq!(page_value(&fixture, "window.fractionEvents=[];true"), true);
    // No explicit fraction still picks a visible point.
    let clicked = act_on(&session, &main, "canvas", "Clipped surface", click(None));
    assert!(clicked.error.is_none(), "{clicked:?}");
    assert_eq!(page_value(&fixture, "window.fractionEvents.length"), 2);
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn bounded_holds_have_real_durations_and_release_on_focus_occlusion_and_cancel() {
    let _serial = serial();
    let fixture = Fixture::new();
    let (session, _) = session_for(&fixture);
    let session = Arc::new(session);
    let main = main_of(&session, &fixture.page_id);
    let ready = wait_until(&session, &main, "Typed", WaitCondition::Appears);
    assert!(ready.error.is_none(), "{ready:?}");
    assert_eq!(
        page_value(
            &fixture,
            r#"document.body.innerHTML='<input aria-label="Hold editor"><input aria-label="Other"><canvas aria-label="Hold surface" width="300" height="100" style="display:block"></canvas>';
        window.holdEvents=[];window.changeDuringHold='';
        document.addEventListener('keydown',e=>{
            window.holdEvents.push(['keyDown',performance.now(),e.isTrusted,e.repeat]);
            if(window.changeDuringHold==='focus')setTimeout(()=>document.querySelectorAll('input')[1].focus(),50);
        },true);
        document.addEventListener('keyup',e=>window.holdEvents.push(['keyUp',performance.now(),e.isTrusted,e.repeat]),true);
        document.addEventListener('mousedown',e=>{
            window.holdEvents.push(['mouseDown',performance.now(),e.isTrusted,e.buttons]);
            if(window.changeDuringHold==='overlay')setTimeout(()=>{
                const cover=document.createElement('div');cover.id='cover';cover.style='position:fixed;inset:0;background:white;z-index:9999';document.body.appendChild(cover);
            },50);
        },true);
        document.addEventListener('mousemove',e=>{if(e.buttons)window.holdEvents.push(['mouseMove',performance.now(),e.isTrusted,e.buttons]);},true);
        document.addEventListener('mouseup',e=>window.holdEvents.push(['mouseUp',performance.now(),e.isTrusted,e.buttons]),true);true"#
        ),
        true
    );
    let held_key = || Action::Key {
        keys: vec!["ctrl".into(), "k".into()],
        hold_ms: Some(180),
    };
    let held_click = || Action::Click {
        input_timing: None,
        button: None,
        count: None,
        fraction: None,
        modifiers: Vec::new(),
        hold_ms: Some(180),
    };
    for (role, name, action, down, up) in [
        ("textbox", "Hold editor", held_key(), "keyDown", "keyUp"),
        (
            "canvas",
            "Hold surface",
            held_click(),
            "mouseDown",
            "mouseUp",
        ),
    ] {
        assert_eq!(page_value(&fixture, "window.holdEvents=[];true"), true);
        let result = act_on(&session, &main, role, name, action);
        assert!(result.error.is_none(), "{result:?}");
        let proof = page_value(&fixture, "window.holdEvents");
        let events = proof.as_array().unwrap();
        assert_eq!(events.len(), 2, "{proof}");
        assert_eq!(events[0][0], down);
        assert_eq!(events[1][0], up);
        assert!(
            events[1][1].as_f64().unwrap() - events[0][1].as_f64().unwrap() >= 170.0,
            "{proof}"
        );
        assert!(events.iter().all(|event| event[2] == true));
    }
    assert_eq!(page_value(&fixture, "window.holdEvents=[];true"), true);
    let observed = observe(&session, &main);
    let surface = find(&session, &observed, "canvas", "Hold surface");
    let result = act(
        &session,
        surface.clone(),
        Action::Drag {
            path: Vec::new(),
            to: surface,
            button: None,
            fraction: Some(Fraction { fx: 0.2, fy: 0.5 }),
            to_fraction: Some(Fraction { fx: 0.8, fy: 0.5 }),
            modifiers: Vec::new(),
            hold_ms: Some(180),
            input_timing: None,
        },
    );
    assert!(result.error.is_none(), "{result:?}");
    let proof = page_value(&fixture, "window.holdEvents");
    let events = proof.as_array().unwrap();
    assert_eq!(events[0][0], "mouseDown");
    assert_eq!(events[1][0], "mouseMove");
    assert!(
        events[1][1].as_f64().unwrap() - events[0][1].as_f64().unwrap() >= 170.0,
        "{proof}"
    );
    assert_eq!(events.last().unwrap()[0], "mouseUp");
    assert_eq!(events.last().unwrap()[3], 0);

    // The deadline includes room for release; refuse before any input.
    assert_eq!(page_value(&fixture, "window.holdEvents=[];true"), true);
    let observed = observe(&session, &main);
    let response = call_within(
        &session,
        Operation::Act {
            target: find(&session, &observed, "textbox", "Hold editor"),
            action: held_key(),
            verify: None,
        },
        250,
    );
    assert_eq!(response.error.unwrap()["code"], "CONTROL.TIMEOUT");
    assert_eq!(page_value(&fixture, "window.holdEvents"), json!([]));

    assert_eq!(
        page_value(
            &fixture,
            "window.changeDuringHold='focus';window.holdEvents=[];true"
        ),
        true
    );
    let result = act_on(&session, &main, "textbox", "Hold editor", held_key());
    assert_eq!(result.error.as_ref().unwrap()["code"], "CONTROL.FOCUS_LOST");
    assert_eq!(result.error.unwrap()["details"]["key_released"], true);
    assert_eq!(
        page_value(&fixture, "window.holdEvents.map(e=>e[0])"),
        json!(["keyDown", "keyUp"])
    );

    assert_eq!(
        page_value(
            &fixture,
            "window.changeDuringHold='overlay';window.holdEvents=[];true"
        ),
        true
    );
    let result = act_on(&session, &main, "canvas", "Hold surface", held_click());
    assert_eq!(result.error.as_ref().unwrap()["code"], "CONTROL.OCCLUDED");
    assert_eq!(
        result.error.unwrap()["details"]["pointer_button_released"],
        true
    );
    assert_eq!(
        page_value(&fixture, "window.holdEvents.map(e=>e[0])"),
        json!(["mouseDown", "mouseUp"])
    );
    assert_eq!(page_value(&fixture,"document.getElementById('cover').remove();window.changeDuringHold='';window.holdEvents=[];true"),true);

    // Cancelling during a hold must still produce the matching release.
    let observed = observe(&session, &main);
    let request = Request::new(
        Some(session.id().into()),
        Operation::Act {
            target: find(&session, &observed, "textbox", "Hold editor"),
            action: Action::Key {
                keys: vec!["ctrl".into(), "k".into()],
                hold_ms: Some(1500),
            },
            verify: None,
        },
    );
    let request_id = request.request_id.clone();
    let worker_session = session.clone();
    let worker = std::thread::spawn(move || worker_session.execute(&request));
    let deadline = Instant::now() + Duration::from_secs(5);
    while page_value(&fixture, "window.holdEvents.length>0") != true {
        assert!(Instant::now() < deadline, "held key was never pressed");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(session.cancel(&request_id));
    let response = worker.join().unwrap();
    assert_eq!(
        response.error.as_ref().unwrap()["code"],
        "CONTROL.CANCELLED"
    );
    assert_eq!(response.error.unwrap()["details"]["key_released"], true);
    assert_eq!(
        page_value(&fixture, "window.holdEvents.map(e=>e[0])"),
        json!(["keyDown", "keyUp"])
    );
}

fn drag_to(session: &Session, main: &str, from: &str, (role, to): (&str, &str)) -> Response {
    let observed = observe(session, main);
    let source = find(session, &observed, "listitem", from);
    let to = find(session, &observed, role, to);
    act(
        session,
        source,
        Action::Drag {
            path: Vec::new(),
            hold_ms: None,
            modifiers: Vec::new(),
            to,
            button: None,
            fraction: None,
            to_fraction: Some(Fraction { fx: 0.5, fy: 0.8 }),
            input_timing: None,
        },
    )
}

fn surface_path(target: &Target, points: &[(f64, f64)], hold_ms: Option<u64>) -> Action {
    Action::Drag {
        to: target.clone(),
        button: None,
        modifiers: vec![PointerModifier::Ctrl],
        hold_ms,
        fraction: Some(Fraction { fx: 0.1, fy: 0.1 }),
        to_fraction: Some(Fraction { fx: 0.9, fy: 0.1 }),
        path: points
            .iter()
            .map(|&(fx, fy)| DragAnchor {
                target: target.clone(),
                fraction: Fraction { fx, fy },
            })
            .collect(),
        input_timing: None,
    }
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn drag_paths_draw_the_requested_shape_on_canvas_and_closed_shadow_surfaces() {
    use base64::Engine;
    let _serial = serial();
    let fixture = Fixture::new();
    let (session, _) = session_for(&fixture);
    let main = main_of(&session, &fixture.page_id);
    let ready = wait_until(&session, &main, "Typed", WaitCondition::Appears);
    assert!(ready.error.is_none(), "{ready:?}");
    for closed in [false, true] {
        assert_eq!(
            page_value(
                &fixture,
                &format!(
                    r#"(() => {{
            document.body.innerHTML='';
            const host=document.createElement({tag});host.setAttribute('aria-label','Path surface');
            host.style='display:block;width:300px;height:200px';document.body.append(host);
            const canvas={canvas};canvas.width=300;canvas.height=200;canvas.style='display:block';
            window.pathEvents=[];const ink=canvas.getContext('2d');
            for(const type of ['mousedown','mousemove','mouseup'])canvas.addEventListener(type,e=>{{
                if(type==='mousemove'&&e.buttons!==1)return;
                window.pathEvents.push([type,e.offsetX,e.offsetY,e.buttons,e.ctrlKey,e.isTrusted,performance.now()]);
                if(type==='mousedown'){{ink.beginPath();ink.moveTo(e.offsetX,e.offsetY);}}
                if(type==='mousemove'){{ink.strokeStyle='blue';ink.lineWidth=6;ink.lineTo(e.offsetX,e.offsetY);ink.stroke();}}
            }});return true;
        }})()"#,
                    tag = if closed { "'x-path'" } else { "'canvas'" },
                    canvas = if closed {
                        "host.attachShadow({mode:'closed'}).appendChild(document.createElement('canvas'))"
                    } else {
                        "host"
                    }
                )
            ),
            true
        );
        let observed = observe(&session, &main);
        let target: Target =
            serde_json::from_value(node(&observed, "Path surface")["target"].clone()).unwrap();
        let result = act(
            &session,
            target.clone(),
            surface_path(&target, &[(0.1, 0.9), (0.9, 0.9)], Some(100)),
        );
        assert!(result.error.is_none(), "closed={closed}: {result:?}");
        assert_eq!(result.data.unwrap()["backend_result"]["steps"], 3);
        let events = page_value(&fixture, "window.pathEvents");
        let events = events.as_array().unwrap();
        assert_eq!(events.len(), 5, "{events:?}");
        for (event, (kind, x, y, buttons)) in events.iter().zip([
            ("mousedown", 30, 20, 1),
            ("mousemove", 30, 180, 1),
            ("mousemove", 270, 180, 1),
            ("mousemove", 270, 20, 1),
            ("mouseup", 270, 20, 0),
        ]) {
            assert_eq!(
                &event.as_array().unwrap()[..6],
                &[
                    json!(kind),
                    json!(x),
                    json!(y),
                    json!(buttons),
                    json!(true),
                    json!(true)
                ]
            );
        }
        assert!(events[1][6].as_f64().unwrap() - events[0][6].as_f64().unwrap() >= 100.0);
        for index in 2..4 {
            assert!(
                events[index][6].as_f64().unwrap() - events[index - 1][6].as_f64().unwrap() >= 15.0
            );
        }
        let observed = observe(&session, &main);
        let target =
            serde_json::from_value(node(&observed, "Path surface")["target"].clone()).unwrap();
        let capture = call(&session, Operation::Capture { target });
        assert!(capture.error.is_none(), "{capture:?}");
        let capture = capture.data.unwrap();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(capture["data"].as_str().unwrap())
            .unwrap();
        let image = image::load_from_memory(&bytes).unwrap().into_rgb8();
        for (x, y) in [(30, 100), (150, 180), (270, 100)] {
            assert_eq!(image.get_pixel(x, y).0, [0, 0, 255]);
        }
        assert_eq!(
            image.get_pixel(150, 20).0,
            [255, 255, 255],
            "a direct line would paint the top edge"
        );
    }
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn drag_paths_preflight_every_anchor_and_release_after_mutation_timeout_or_cancel() {
    let _serial = serial();
    let fixture = Fixture::new();
    let (session, _) = session_for(&fixture);
    let session = Arc::new(session);
    let main = main_of(&session, &fixture.page_id);
    let ready = wait_until(&session, &main, "Typed", WaitCondition::Appears);
    assert!(ready.error.is_none(), "{ready:?}");
    assert_eq!(
        page_value(
            &fixture,
            r#"document.body.innerHTML='<canvas aria-label="Path surface" width="300" height="200" style="display:block"></canvas>';
        window.pathCanvas=document.querySelector('canvas');window.pathEvents=[];window.pathFailure='';
        document.addEventListener('mousedown',e=>window.pathEvents.push(['down',e.buttons,e.isTrusted]));
        document.addEventListener('mouseup',e=>window.pathEvents.push(['up',e.buttons,e.isTrusted]));
        pathCanvas.addEventListener('mousemove',e=>{
            if(e.buttons!==1)return;window.pathEvents.push(['move',e.buttons,e.isTrusted]);
            // Slow each move enough for the long path to exceed its deadline, but
            // let the renderer handle cleanup between moves.
            if(window.pathFailure==='timeout'){const until=performance.now()+60;while(performance.now()<until){}}
            if(window.pathEvents.filter(e=>e[0]==='move').length!==1)return;
            if(window.pathFailure==='overlay'){const b=pathCanvas.getBoundingClientRect(),cover=document.createElement('div');cover.id='path-cover';cover.style=`position:fixed;left:${b.left+250}px;top:${b.top+160}px;width:40px;height:40px;background:white;z-index:999`;document.body.append(cover);}
            if(window.pathFailure==='move')pathCanvas.style.marginLeft='20px';
        });true"#
        ),
        true
    );
    let get_target = || {
        let observed = observe(&session, &main);
        serde_json::from_value::<Target>(node(&observed, "Path surface")["target"].clone()).unwrap()
    };
    let target = get_target();
    let refused = call_within(
        &session,
        Operation::Act {
            target: target.clone(),
            action: surface_path(&target, &[(0.1, 0.9), (0.9, 0.9)], None),
            verify: None,
        },
        100,
    );
    assert_eq!(refused.error.unwrap()["code"], "CONTROL.TIMEOUT");
    assert_eq!(page_value(&fixture, "window.pathEvents"), json!([]));
    assert_eq!(page_value(&fixture, "pathCanvas.draggable=true;true"), true);
    let target = get_target();
    let refused = act(
        &session,
        target.clone(),
        surface_path(&target, &[(0.1, 0.9)], None),
    );
    assert_eq!(refused.error.unwrap()["code"], "CONTROL.ACTION_UNSUPPORTED");
    assert_eq!(page_value(&fixture, "window.pathEvents"), json!([]));
    assert_eq!(page_value(&fixture,"pathCanvas.draggable=false;const cover=document.createElement('div');cover.id='path-cover';cover.style='position:fixed;left:20px;top:170px;width:50px;height:40px;background:white;z-index:999';document.body.append(cover);true"),true);
    let target = get_target();
    let refused = act(
        &session,
        target.clone(),
        surface_path(&target, &[(0.1, 0.9)], None),
    );
    assert_eq!(refused.error.unwrap()["code"], "CONTROL.OCCLUDED");
    assert_eq!(page_value(&fixture, "window.pathEvents"), json!([]));
    assert_eq!(
        page_value(
            &fixture,
            "document.getElementById('path-cover').remove();true"
        ),
        true
    );
    let wait_for_event = |kind: &str| {
        let mut client = fixture.client();
        let until = Instant::now() + Duration::from_secs(3);
        client.set_deadline(until);
        let mut events = Vec::new();
        loop {
            let observed = client
                .eval("window.pathEvents")
                .unwrap_or_else(|e| panic!("waiting for {kind}: {e}; last events: {events:?}"));
            events = serde_json::from_value::<Vec<Value>>(observed["result"]["value"].clone())
                .unwrap_or_else(|e| panic!("reading path events: {e}; response: {observed}"));
            if events.iter().any(|event| event[0] == kind) {
                break events;
            }
            assert!(Instant::now() < until, "waiting for {kind}: {events:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    for (mode, code) in [
        ("overlay", "CONTROL.OCCLUDED"),
        ("move", "CONTROL.STALE_TARGET"),
    ] {
        assert_eq!(
            page_value(
                &fixture,
                &format!("window.pathEvents=[];window.pathFailure='{mode}';true")
            ),
            true
        );
        let target = get_target();
        let result = call_within(
            &session,
            Operation::Act {
                target: target.clone(),
                action: surface_path(&target, &[(0.1, 0.9), (0.9, 0.9)], None),
                verify: None,
            },
            3000,
        );
        let error = result
            .error
            .as_ref()
            .unwrap_or_else(|| panic!("{mode}: {result:?}"));
        assert_eq!(error["code"], code, "{mode}: {result:?}");
        assert_eq!(
            error["details"]["pointer_button_released"], true,
            "{mode}: {result:?}"
        );
        assert_eq!(
            wait_for_event("up"),
            [
                json!(["down", 1, true]),
                json!(["move", 1, true]),
                json!(["up", 0, true])
            ],
            "{mode}: {result:?}"
        );
        assert_eq!(page_value(&fixture,"document.getElementById('path-cover')?.remove();pathCanvas.style.marginLeft='0';true"),true);
    }
    let points: Vec<_> = (0..32)
        .map(|index| {
            if index % 2 == 0 {
                (0.1, 0.9)
            } else {
                (0.9, 0.9)
            }
        })
        .collect();
    for (mode, code) in [
        ("timeout", "CONTROL.TIMEOUT"),
        ("cancel", "CONTROL.CANCELLED"),
    ] {
        assert_eq!(
            page_value(
                &fixture,
                &format!("window.pathEvents=[];window.pathFailure='{mode}';true")
            ),
            true
        );
        let target = get_target();
        let operation = Operation::Act {
            target: target.clone(),
            action: surface_path(&target, &points, None),
            verify: None,
        };
        let result = if mode == "timeout" {
            call_within(&session, operation, 1500)
        } else {
            let request = Request::new(Some(session.id().into()), operation);
            let request_id = request.request_id.clone();
            let worker_session = session.clone();
            let worker = std::thread::spawn(move || worker_session.execute(&request));
            let events = wait_for_event("move");
            assert!(
                session.cancel(&request_id),
                "cancel {request_id}: {events:?}"
            );
            worker.join().unwrap()
        };
        let error = result
            .error
            .as_ref()
            .unwrap_or_else(|| panic!("{mode}: {result:?}"));
        assert_eq!(error["code"], code, "{mode}: {result:?}");
        if mode == "timeout" {
            assert!(
                error["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("deadline")),
                "{result:?}"
            );
        }
        assert_eq!(
            error["details"]["pointer_button_released"], true,
            "{mode}: {result:?}"
        );
        let events = wait_for_event("up");
        // The complete path has one move per anchor plus the destination.
        assert!(
            (3..points.len() + 3).contains(&events.len()),
            "{mode}: {events:?}"
        );
        assert_eq!(events[0], json!(["down", 1, true]), "{mode}: {events:?}");
        for event in &events[1..events.len() - 1] {
            assert_eq!(*event, json!(["move", 1, true]), "{mode}: {events:?}");
        }
        assert_eq!(
            events.last(),
            Some(&json!(["up", 0, true])),
            "{mode}: {events:?}"
        );
    }
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn canvas_surfaces_take_trusted_clicks_wheels_and_drags_inside_the_same_element() {
    let _serial = serial();
    let fixture = Fixture::new();
    let (session, _) = session_for(&fixture);
    let main = main_of(&session, &fixture.page_id);
    let loaded = wait_until(&session, &main, "Name", WaitCondition::Appears);
    assert!(loaded.error.is_none(), "{loaded:?}");
    page_value(
        &fixture,
        r#"document.body.innerHTML='<canvas aria-label="Drawing" width="300" height="150" style="border:1px solid"></canvas>';
        window.surfaceEvents=[];
        const surface=document.querySelector('canvas'), ink=surface.getContext('2d');
        let drawing=false;
        surface.addEventListener('pointerdown',e=>{
            drawing=true;ink.fillStyle='red';ink.fillRect(e.offsetX-2,e.offsetY-2,4,4);
            ink.beginPath();ink.moveTo(e.offsetX,e.offsetY);
            window.surfaceEvents.push(['down',e.isTrusted]);
        });
        surface.addEventListener('pointermove',e=>{if(drawing){ink.strokeStyle='blue';ink.lineWidth=3;ink.lineTo(e.offsetX,e.offsetY);ink.stroke();window.surfaceEvents.push(['move',e.isTrusted]);}});
        surface.addEventListener('pointerup',e=>{drawing=false;window.surfaceEvents.push(['up',e.isTrusted]);});
        surface.addEventListener('wheel',e=>{e.preventDefault();window.surfaceEvents.push(['wheel',e.isTrusted,e.deltaY]);},{passive:false});
        true"#,
    );
    let observed = observe(&session, &main);
    let offered = actions(&observed, "Drawing");
    for action in ["click", "hover", "scroll", "drag"] {
        assert!(
            offered.iter().any(|offered| offered == action),
            "{offered:?}"
        );
    }
    // Even the default click must reach pointer handlers, not only HTMLElement.click.
    let canvas = find(&session, &observed, "canvas", "Drawing");
    let clicked = act(&session, canvas, Action::click());
    assert!(clicked.error.is_none(), "{clicked:?}");
    assert_eq!(
        clicked.data.unwrap()["backend_result"]["trusted_event"],
        true
    );
    assert_eq!(
        page_value(&fixture, "window.surfaceEvents"),
        json!([["down", true], ["up", true]])
    );
    assert_eq!(
        page_value(&fixture, "Array.from(document.querySelector('canvas').getContext('2d').getImageData(150,75,1,1).data)"),
        json!([255, 0, 0, 255])
    );

    page_value(&fixture, "window.surfaceEvents=[];true");
    let observed = observe(&session, &main);
    let canvas = find(&session, &observed, "canvas", "Drawing");
    let dragged = act(
        &session,
        canvas.clone(),
        Action::Drag {
            path: Vec::new(),
            hold_ms: None,
            modifiers: Vec::new(),
            to: canvas,
            button: None,
            fraction: Some(Fraction { fx: 0.2, fy: 0.5 }),
            to_fraction: Some(Fraction { fx: 0.8, fy: 0.5 }),
            input_timing: None,
        },
    );
    assert!(dragged.error.is_none(), "{dragged:?}");
    let events = page_value(&fixture, "window.surfaceEvents");
    let events = events.as_array().unwrap();
    assert_eq!(events.first().unwrap(), &json!(["down", true]));
    assert_eq!(events.last().unwrap(), &json!(["up", true]));
    assert!(events.len() > 6, "{events:?}");
    assert!(events.iter().all(|event| event[1] == true));
    assert_eq!(
        page_value(&fixture, "Array.from(document.querySelector('canvas').getContext('2d').getImageData(150,75,1,1).data)"),
        json!([0, 0, 255, 255])
    );

    page_value(&fixture, "window.surfaceEvents=[];true");
    let wheeled = act_on(
        &session,
        &main,
        "canvas",
        "Drawing",
        Action::Scroll {
            direction: Direction::Down,
            notches: Some(1),
            fraction: None,
            input_timing: None,
        },
    );
    assert!(wheeled.error.is_none(), "{wheeled:?}");
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let events = page_value(&fixture, "window.surfaceEvents");
        if events.as_array().is_some_and(|events| !events.is_empty()) {
            assert_eq!(events, json!([["wheel", true, 100]]));
            break;
        }
        assert!(Instant::now() < deadline, "wheel was not delivered");
        std::thread::sleep(Duration::from_millis(10));
    }

    // Adding surface capabilities must not bypass normal obstruction checks.
    page_value(
        &fixture,
        "const cover=document.createElement('div');cover.style='position:fixed;inset:0;background:white;z-index:1000';document.body.append(cover);window.surfaceEvents=[];true",
    );
    let observed = observe(&session, &main);
    let canvas = find(&session, &observed, "canvas", "Drawing");
    let covered = act(&session, canvas, Action::click());
    assert_eq!(covered.error.unwrap()["code"], "CONTROL.OCCLUDED");
    assert_eq!(page_value(&fixture, "window.surfaceEvents"), json!([]));
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn verified_headless_instances_are_isolated_but_all_attachments_share_ownership() {
    let _serial = serial();
    let desktop = Session::new(Vec::new(), Policy::default());
    desktop.input_lease("desktop-input").unwrap();
    let first = Fixture::with_automation(true);
    let backend = Arc::new(BrowserBackend::launched(first.port));
    let owned = Session::new(
        vec![backend],
        Policy {
            allow_input: true,
            ..Default::default()
        },
    );
    let owned_main = main_of(&owned, &first.page_id);
    let loaded = wait_until(&owned, &owned_main, "Name", WaitCondition::Appears);
    assert!(loaded.error.is_none(), "{loaded:?}");
    page_value(
        &first,
        "window.saveCount=0;document.getElementById('save').onclick=()=>window.saveCount++;true",
    );
    let observed = observe(&owned, &owned_main);
    assert_eq!(observed["metadata"]["headless_input"], true);
    let instance = observed["metadata"]["browser_instance_id"].clone();
    assert!(instance.as_str().is_some_and(|id| !id.is_empty()));
    let clicked = act(
        &owned,
        find(&owned, &observed, "button", "Save"),
        Action::click(),
    );
    assert!(clicked.error.is_none(), "{clicked:?}");
    assert_eq!(page_value(&first, "window.saveCount"), 1);

    let (attached, _) = session_for(&first);
    let attached_main = main_of(&attached, &first.page_id);
    let observed = observe(&attached, &attached_main);
    assert_eq!(observed["metadata"]["browser_instance_id"], instance);
    assert_eq!(observed["metadata"]["headless_input"], true);
    let refused = act(
        &attached,
        find(&attached, &observed, "button", "Save"),
        Action::click(),
    );
    assert_eq!(refused.error.unwrap()["code"], "CONTROL.RESOURCE_BUSY");
    assert_eq!(page_value(&first, "window.saveCount"), 1);

    // Exercise the actual shared launcher, including its automation switch,
    // as well as an independently started browser attached only by port.
    let second = aad_browser::launch::Browser::start(aad_browser::launch::Options {
        browser: "chrome".into(),
        executable: Some(std::env::var_os("AAD_TEST_CHROME").unwrap().into()),
        profile_dir: None,
        copy_from: None,
        profile_id: "Default".into(),
        kill_browser: false,
        headless: true,
    })
    .unwrap();
    let independent = Session::new(
        vec![Arc::new(BrowserBackend::new(second.port))],
        Policy {
            allow_input: true,
            ..Default::default()
        },
    );
    let independent_main = main_of(&independent, &second.page);
    let observed = observe(&independent, &independent_main);
    let navigated = act(
        &independent,
        document(&independent, &observed),
        Action::Navigate {
            url: first.url.clone(),
        },
    );
    assert!(navigated.error.is_none(), "{navigated:?}");
    let loaded = wait_until(
        &independent,
        &independent_main,
        "Name",
        WaitCondition::Appears,
    );
    assert!(loaded.error.is_none(), "{loaded:?}");
    assert_ne!(
        observe(&independent, &independent_main)["metadata"]["browser_instance_id"],
        instance
    );
    let clicked = act_on(
        &independent,
        &independent_main,
        "button",
        "Save",
        Action::click(),
    );
    assert!(clicked.error.is_none(), "{clicked:?}");
    assert_eq!(
        status(&observe(&independent, &independent_main)),
        "clicked:false"
    );

    // Without command-line verification, even an actually headless browser
    // conservatively needs the physical desktop in addition to its instance.
    let unknown = Fixture::new();
    let (fallback, _) = session_for(&unknown);
    let fallback_main = main_of(&fallback, &unknown.page_id);
    assert!(
        wait_until(&fallback, &fallback_main, "Name", WaitCondition::Appears)
            .error
            .is_none()
    );
    assert_eq!(
        observe(&fallback, &fallback_main)["metadata"]["headless_input"],
        false
    );
    let refused = act_on(&fallback, &fallback_main, "button", "Save", Action::click());
    assert_eq!(refused.error.unwrap()["code"], "CONTROL.RESOURCE_BUSY");
    assert_eq!(status(&observe(&fallback, &fallback_main)), "ready");
    desktop.close();
    let clicked = act_on(&fallback, &fallback_main, "button", "Save", Action::click());
    assert!(clicked.error.is_none(), "{clicked:?}");
    assert_eq!(status(&observe(&fallback, &fallback_main)), "clicked:false");
    owned.close();
    let clicked = act_on(&attached, &attached_main, "button", "Save", Action::click());
    assert!(clicked.error.is_none(), "{clicked:?}");
    assert_eq!(page_value(&first, "window.saveCount"), 2);
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn pointer_modifiers_reach_click_drag_and_drop_without_keyboard_state() {
    let _serial = serial();
    let fixture = Fixture::new();
    let (session, _) = session_for(&fixture);
    let main = main_of(&session, &fixture.page_id);
    let ready = wait_until(&session, &main, "Name", WaitCondition::Appears);
    assert!(ready.error.is_none(), "{ready:?}");
    page_value(
        &fixture,
        r#"document.body.innerHTML='<canvas aria-label="Modified surface" tabindex="0" width="300" height="120"></canvas><div draggable="true" aria-label="Modified card" style="width:80px;height:40px">Card</div><div aria-label="Modified bin" style="width:120px;height:60px">Bin</div>';
        window.gestureEvents=[];window.keyEvents=[];
        const flags=e=>(e.altKey?1:0)|(e.ctrlKey?2:0)|(e.metaKey?4:0)|(e.shiftKey?8:0);
        const surface=document.querySelector('canvas');surface.focus();
        for(const kind of ['keydown','keyup'])document.addEventListener(kind,e=>window.keyEvents.push(kind));
        for(const kind of ['pointerdown','pointermove','pointerup','click'])surface.addEventListener(kind,e=>window.gestureEvents.push([kind,flags(e),e.isTrusted,e.buttons]));
        const card=document.querySelector('[draggable]'),bin=document.querySelector('[aria-label="Modified bin"]');
        card.addEventListener('dragstart',e=>e.dataTransfer.setData('text/plain','modified-card'));
        bin.addEventListener('dragover',e=>e.preventDefault());
        bin.addEventListener('drop',e=>{e.preventDefault();window.dropped=[e.dataTransfer.getData('text/plain'),flags(e),e.isTrusted];});true"#,
    );
    for (modifiers, expected) in [
        (vec![PointerModifier::Alt], 1),
        (vec![PointerModifier::Ctrl], 2),
        (vec![PointerModifier::Meta], 4),
        (vec![PointerModifier::Shift], 8),
        (vec![PointerModifier::Ctrl, PointerModifier::Shift], 10),
        (vec![], 0),
    ] {
        page_value(&fixture, "window.gestureEvents=[];true");
        let clicked = act_on(
            &session,
            &main,
            "canvas",
            "Modified surface",
            Action::Click {
                input_timing: None,
                hold_ms: None,
                button: None,
                count: None,
                fraction: None,
                modifiers,
            },
        );
        assert!(clicked.error.is_none(), "{clicked:?}");
        let events = page_value(
            &fixture,
            "window.gestureEvents.filter(e=>e[0]!=='pointermove')",
        );
        assert_eq!(
            events,
            json!([
                ["pointerdown", expected, true, 1],
                ["pointerup", expected, true, 0],
                ["click", expected, true, 0]
            ])
        );
    }
    page_value(&fixture, "window.gestureEvents=[];true");
    let observed = observe(&session, &main);
    let surface = find(&session, &observed, "canvas", "Modified surface");
    let dragged = act(
        &session,
        surface.clone(),
        Action::Drag {
            path: Vec::new(),
            hold_ms: None,
            to: surface,
            button: None,
            fraction: Some(Fraction { fx: 0.2, fy: 0.5 }),
            to_fraction: Some(Fraction { fx: 0.8, fy: 0.5 }),
            modifiers: vec![PointerModifier::Ctrl, PointerModifier::Shift],
            input_timing: None,
        },
    );
    assert!(dragged.error.is_none(), "{dragged:?}");
    let events = page_value(&fixture, "window.gestureEvents");
    let events = events.as_array().unwrap();
    assert!(events.len() > 6, "{events:?}");
    assert!(
        events.iter().all(|e| e[1] == 10 && e[2] == true),
        "{events:?}"
    );
    assert!(events.iter().any(|e| e[0] == "pointermove" && e[3] == 1));
    assert!(events.iter().any(|e| e[0] == "pointerup" && e[3] == 0));

    let observed = observe(&session, &main);
    let card: Target =
        serde_json::from_value(node(&observed, "Modified card")["target"].clone()).unwrap();
    let bin: Target =
        serde_json::from_value(node(&observed, "Modified bin")["target"].clone()).unwrap();
    let dropped = act(
        &session,
        card,
        Action::Drag {
            path: Vec::new(),
            hold_ms: None,
            to: bin,
            button: None,
            fraction: None,
            to_fraction: None,
            modifiers: vec![PointerModifier::Alt, PointerModifier::Ctrl],
            input_timing: None,
        },
    );
    assert!(dropped.error.is_none(), "{dropped:?}");
    assert_eq!(
        page_value(&fixture, "window.dropped"),
        json!(["modified-card", 3, true])
    );
    // An ordinary later event has no modifiers or held mouse button, and no
    // keyboard events were sent to the independently focused element.
    page_value(&fixture, "window.gestureEvents=[];true");
    let hovered = act_on(
        &session,
        &main,
        "canvas",
        "Modified surface",
        Action::Hover {
            fraction: None,
            ms: Some(1),
        },
    );
    assert!(hovered.error.is_none(), "{hovered:?}");
    assert_eq!(
        page_value(&fixture, "window.gestureEvents"),
        json!([["pointermove", 0, true, 0]])
    );
    assert_eq!(page_value(&fixture, "window.keyEvents"), json!([]));
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn drags_move_pointer_sortables_and_html5_draggables() {
    let _serial = serial();
    let fixture = Fixture::new();
    let (session, _) = session_for(&fixture);
    let main = main_of(&session, &fixture.page_id);
    let ready = wait_until(&session, &main, "Bin", WaitCondition::Appears);
    assert!(ready.error.is_none(), "{ready:?}");
    let observed = observe(&session, &main);
    for name in ["One", "Card"] {
        assert!(
            actions(&observed, name).contains(&"drag".to_string()),
            "{name}"
        );
    }
    // A pointer-driven sortable: press, glide, release, all trusted.
    let dragged = drag_to(&session, &main, "One", ("listitem", "Three"));
    assert!(dragged.error.is_none(), "{dragged:?}");
    assert_eq!(dragged.data.unwrap()["backend_result"]["html5_drag"], false);
    assert_eq!(
        status(&observe(&session, &main)),
        "sorted:Two,Three,One:true:true"
    );
    // An HTML5 draggable reaches its drop target with its data.
    let observed = observe(&session, &main);
    let card: Target = serde_json::from_value(node(&observed, "Card")["target"].clone()).unwrap();
    let bin: Target = serde_json::from_value(node(&observed, "Bin")["target"].clone()).unwrap();
    let dropped = act(
        &session,
        card,
        Action::Drag {
            path: Vec::new(),
            hold_ms: None,
            modifiers: Vec::new(),
            to: bin,
            button: None,
            fraction: None,
            to_fraction: None,
            input_timing: None,
        },
    );
    assert!(dropped.error.is_none(), "{dropped:?}");
    assert_eq!(dropped.data.unwrap()["backend_result"]["html5_drag"], true);
    assert_eq!(status(&observe(&session, &main)), "dropped:card:true");
    // A destination something else covers is refused before anything is pressed.
    let covered = drag_to(&session, &main, "Two", ("button", "Covered"));
    assert_eq!(
        covered.commit_state,
        CommitState::NotCommitted,
        "{covered:?}"
    );
    assert_eq!(covered.error.unwrap()["code"], "CONTROL.OCCLUDED");
    assert_eq!(status(&observe(&session, &main)), "dropped:card:true");
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn controls_inside_open_shadow_roots_are_observed_and_operated() {
    let _serial = serial();
    let fixture = Fixture::new();
    let (session, _) = session_for(&fixture);
    let main = main_of(&session, &fixture.page_id);
    let loaded = wait_until(&session, &main, "Go", WaitCondition::Appears);
    assert!(loaded.error.is_none(), "{loaded:?}");
    let observed = observe(&session, &main);
    let query = |observed: &Value| {
        observed["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["role"] == "textbox" && n["name"] == "Query")
            .cloned()
            .expect("the shadow field is observed")
    };
    assert!(query(&observed)["actions"]
        .as_array()
        .unwrap()
        .contains(&json!("fill")));
    // Slotted content shows once, where it is slotted; a closed root stays shut.
    let slotted = observed["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|n| n["name"] == "Slotted" && n["role"] == "button")
        .count();
    assert_eq!(slotted, 1);
    assert!(observed["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .all(|n| n["name"] != "Hidden inside"));
    let filled = act_on(
        &session,
        &main,
        "textbox",
        "Query",
        Action::Fill { value: "ab".into() },
    );
    assert!(filled.error.is_none(), "{filled:?}");
    // Focus inside the shadow root is the field's own: typing reaches it.
    let typed = act_on(
        &session,
        &main,
        "textbox",
        "Query",
        type_text("c", Some(TypeMode::Keys)),
    );
    assert!(typed.error.is_none(), "{typed:?}");
    let observed = observe(&session, &main);
    assert_eq!(query(&observed)["value"], "abc");
    assert_eq!(query(&observed)["states"]["focused"], true);
    // A trusted click is hit-tested through the shadow host to the button.
    let clicked = act_on(
        &session,
        &main,
        "button",
        "Go",
        Action::Click {
            input_timing: None,
            hold_ms: None,
            modifiers: Vec::new(),
            button: None,
            count: None,
            fraction: Some(Fraction { fx: 0.5, fy: 0.5 }),
        },
    );
    assert!(clicked.error.is_none(), "{clicked:?}");
    assert_eq!(status(&observe(&session, &main)), "shadow:abc:true");
    let clicked = act_on(&session, &main, "button", "Slotted", Action::click());
    assert!(clicked.error.is_none(), "{clicked:?}");
    assert_eq!(status(&observe(&session, &main)), "slotted");
    // A shadow control that changes after it was observed is stale.
    let observed = observe(&session, &main);
    let go = find(&session, &observed, "button", "Go");
    fixture
        .client()
        .eval(
            "document.querySelector('x-search').shadowRoot.getElementById('go').textContent='Went'",
        )
        .unwrap();
    let stale = act(&session, go, Action::click());
    assert_eq!(stale.error.unwrap()["code"], "CONTROL.STALE_TARGET");
}

/// The resource of the frame whose metadata satisfies `wanted`, once listed.
fn frame_of(session: &Session, wanted: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(found) = targets(session)
            .into_iter()
            .find(|r| r["metadata"]["main_frame"] == false && wanted(&r["metadata"]))
        {
            return found;
        }
        assert!(Instant::now() < deadline, "the frame was not listed");
        std::thread::sleep(Duration::from_millis(50));
    }
}
fn trusted_click() -> Action {
    Action::Click {
        input_timing: None,
        hold_ms: None,
        modifiers: Vec::new(),
        button: None,
        count: None,
        fraction: Some(Fraction { fx: 0.5, fy: 0.5 }),
    }
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn frames_in_and_out_of_process_take_trusted_pointer_and_keyboard_input() {
    let _serial = serial();
    let fixture = Fixture::new();
    let (session, _) = session_for(&fixture);
    let main = main_of(&session, &fixture.page_id);
    let main_frame = targets(&session)
        .into_iter()
        .find(|r| r["resource_id"] == main.as_str())
        .unwrap()["metadata"]["frame_id"]
        .clone();
    // The cross-site frame runs in its own renderer and is listed with its parent.
    let cross = frame_of(&session, |m| m["out_of_process"] == true);
    assert_eq!(cross["metadata"]["parent_frame_id"], main_frame);
    assert!(cross["metadata"]["url"]
        .as_str()
        .unwrap()
        .contains(CROSS_SITE));
    let cross = cross["resource_id"].as_str().unwrap().to_string();
    let local = frame_of(&session, |m| {
        m["url"].as_str().is_some_and(|u| u.ends_with("/frame"))
    });
    let local = local["resource_id"].as_str().unwrap().to_string();
    let loaded = wait_until(&session, &cross, "CrossButton", WaitCondition::Appears);
    assert!(loaded.error.is_none(), "{loaded:?}");

    // Out of process: pointer, keyboard and typing reach the frame's elements.
    let clicked = act_on(&session, &cross, "button", "CrossButton", trusted_click());
    assert!(clicked.error.is_none(), "{clicked:?}");
    assert_eq!(
        value(&observe(&session, &cross), "CrossStatus"),
        "down:0:true"
    );
    let right = act_on(
        &session,
        &cross,
        "button",
        "CrossButton",
        Action::Click {
            input_timing: None,
            hold_ms: None,
            modifiers: Vec::new(),
            button: Some(Button::Right),
            count: None,
            fraction: None,
        },
    );
    assert!(right.error.is_none(), "{right:?}");
    assert_eq!(
        value(&observe(&session, &cross), "CrossStatus"),
        "down:2:true"
    );
    let typed = act_on(
        &session,
        &cross,
        "textbox",
        "CrossInput",
        type_text("hi", Some(TypeMode::Keys)),
    );
    assert!(typed.error.is_none(), "{typed:?}");
    let observed = observe(&session, &cross);
    assert_eq!(value(&observed, "CrossInput"), "hi");
    assert_eq!(value(&observed, "CrossStatus"), "key:i:true");
    let pressed = act_on(&session, &cross, "textbox", "CrossInput", keys(&["Enter"]));
    assert!(pressed.error.is_none(), "{pressed:?}");
    assert_eq!(
        value(&observe(&session, &cross), "CrossStatus"),
        "key:Enter:true"
    );

    // In process: the frame's offset in the page is applied.
    let clicked = act_on(&session, &local, "button", "FrameButton", trusted_click());
    assert!(clicked.error.is_none(), "{clicked:?}");
    assert_eq!(
        value(&observe(&session, &local), "FrameStatus"),
        "down:true"
    );
    let typed = act_on(
        &session,
        &local,
        "textbox",
        "FrameInput",
        type_text("ok", None),
    );
    assert!(typed.error.is_none(), "{typed:?}");
    assert_eq!(value(&observe(&session, &local), "FrameInput"), "ok");

    // Something the page lays over a frame is hit, not the frame's element.
    fixture
        .client()
        .eval(
            "const veil=document.createElement('div'); veil.style='position:fixed;inset:0;z-index:9'; \
             document.body.appendChild(veil); true",
        )
        .unwrap();
    for frame in [&cross, &local] {
        let name = if frame == &cross {
            "CrossButton"
        } else {
            "FrameButton"
        };
        let covered = act_on(&session, frame, "button", name, trusted_click());
        assert_eq!(
            covered.commit_state,
            CommitState::NotCommitted,
            "{covered:?}"
        );
        assert_eq!(covered.error.unwrap()["code"], "CONTROL.OCCLUDED");
    }
}

fn observe_view(session: &Session, resource: &str, view: View) -> Response {
    call(
        session,
        Operation::Observe {
            resource_id: resource.into(),
            max_nodes: 2000,
            view,
        },
    )
}
fn locate(session: &Session, observation: &Value, locator: Value) -> Response {
    call(
        session,
        Operation::Find {
            observation_id: observation["observation_id"].as_str().unwrap().into(),
            locator: Box::new(serde_json::from_value(locator).unwrap()),
            expect: Default::default(),
        },
    )
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn observed_elements_scope_large_pages_without_html_ids_and_keep_their_identity() {
    let _serial = serial();
    let fixture = Fixture::new();
    let (session, _) = session_for(&fixture);
    let main = main_of(&session, &fixture.page_id);
    let loaded = wait_until(&session, &main, "Name", WaitCondition::Appears);
    assert!(loaded.error.is_none(), "{loaded:?}");
    page_value(
        &fixture,
        r#"document.body.innerHTML='<section aria-label="Local form"><button onclick="this.nextElementSibling.textContent=\'Saved locally\'">Save locally</button><output></output></section>';
        window.localForm=document.querySelector('section');
        for(let i=0;i<2100;i++){const row=document.createElement('p');row.textContent='Outside '+i;document.body.append(row);}
        true"#,
    );
    let whole = observe(&session, &main);
    assert_eq!(whole["truncated"], true);
    let root: Target =
        serde_json::from_value(node(&whole, "Local form")["target"].clone()).unwrap();
    let narrowed = observe_view(
        &session,
        &main,
        View {
            scope_target: Some(root),
            ..Default::default()
        },
    );
    assert!(narrowed.error.is_none(), "{narrowed:?}");
    let observed = narrowed.data.unwrap();
    assert_eq!(observed["truncated"], false);
    assert_eq!(observed["nodes"].as_array().unwrap().len(), 3);
    let scope = observed["scope"]["id"].as_str().unwrap().to_string();
    assert!(scope.starts_with("aad:browser-scope:"));
    assert_eq!(page_value(&fixture, "window.localForm.id"), "");
    let target = find(&session, &observed, "button", "Save locally");
    let saved = call(
        &session,
        Operation::Act {
            target,
            action: Action::click(),
            verify: Some(Box::new(Locator {
                name: Some("Saved locally".into()),
                ..Default::default()
            })),
        },
    );
    assert!(saved.error.is_none(), "{saved:?}");
    assert_eq!(
        page_value(
            &fixture,
            "window.localForm.querySelector('output').textContent"
        ),
        "Saved locally"
    );

    // A page cannot redirect the opaque scope by creating a matching HTML id.
    page_value(
        &fixture,
        &format!(
            "const impostor=document.createElement('section');impostor.id={};impostor.innerHTML='<button>Impostor</button>';document.body.prepend(impostor);true",
            serde_json::to_string(&scope).unwrap()
        ),
    );
    let recaptured = observe_view(
        &session,
        &main,
        View {
            scope_id: Some(scope.clone()),
            ..Default::default()
        },
    );
    assert!(recaptured.error.is_none(), "{recaptured:?}");
    let recaptured = recaptured.data.unwrap();
    assert!(recaptured["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .all(|node| node["name"] != "Impostor"));
    find(&session, &recaptured, "button", "Save locally");

    // Even an identical replacement cannot take over the original DOM identity.
    page_value(
        &fixture,
        "window.localForm.replaceWith(window.localForm.cloneNode(true));true",
    );
    let replaced = observe_view(
        &session,
        &main,
        View {
            scope_id: Some(scope),
            ..Default::default()
        },
    );
    assert_eq!(replaced.error.unwrap()["code"], "CONTROL.STALE_TARGET");

    // An observed element within an open shadow root needs no document id either.
    page_value(
        &fixture,
        "document.body.innerHTML='<x-local></x-local>';document.querySelector('x-local').attachShadow({mode:'open'}).innerHTML='<section aria-label=\"Shadow form\"><button>Shadow save</button></section>';true",
    );
    let whole = observe(&session, &main);
    let root = serde_json::from_value(node(&whole, "Shadow form")["target"].clone()).unwrap();
    let shadow = observe_view(
        &session,
        &main,
        View {
            scope_target: Some(root),
            ..Default::default()
        },
    );
    assert!(shadow.error.is_none(), "{shadow:?}");
    let shadow = shadow.data.unwrap();
    assert_eq!(shadow["nodes"].as_array().unwrap().len(), 2);
    find(&session, &shadow, "button", "Shadow save");
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn scoped_observations_ignore_unrelated_updates_but_reject_related_changes() {
    let _serial = serial();
    let fixture = Fixture::new();
    let (session, _) = session_for(&fixture);
    let main = main_of(&session, &fixture.page_id);
    let loaded = wait_until(&session, &main, "Name", WaitCondition::Appears);
    assert!(loaded.error.is_none(), "{loaded:?}");
    let reset = || {
        page_value(
            &fixture,
            r#"clearInterval(window.scopeTicker);
            document.head.innerHTML='<style id="scope-style">.scope-hidden { display:none }</style>';
            document.body.innerHTML='<div id="scope-parent"><section id="scope"><button aria-label="Scoped save" onclick="document.getElementById(\'scope-result\').textContent=\'saved\'">Save</button><button class="scope-hidden">Hidden</button></section></div><output id="scope-result"></output><span id="scope-ticker" style="position:fixed;right:0;bottom:0">0</span>';
            true"#,
        );
    };
    let scoped = || {
        let result = observe_view(
            &session,
            &main,
            View {
                scope_id: Some("scope".into()),
                ..Default::default()
            },
        );
        assert!(result.error.is_none(), "{result:?}");
        result.data.unwrap()
    };

    reset();
    let observed = scoped();
    page_value(
        &fixture,
        r#"window.scopeTicks=0; window.scopeTicker=setInterval(()=>{
            const ticker=document.getElementById('scope-ticker');
            ticker.textContent=String(++window.scopeTicks);
            ticker.dataset.tick=String(window.scopeTicks);
        },10); true"#,
    );
    std::thread::sleep(Duration::from_millis(100));
    assert!(page_value(&fixture, "window.scopeTicks").as_u64().unwrap() > 0);
    // Both locator resolution and the write must survive unrelated DOM churn.
    let target = find(&session, &observed, "button", "Scoped save");
    let clicked = act(&session, target, trusted_click());
    assert!(clicked.error.is_none(), "{clicked:?}");
    assert_eq!(
        page_value(
            &fixture,
            "document.getElementById('scope-result').textContent"
        ),
        "saved"
    );

    for mutation in [
        "document.querySelector('#scope button').textContent='Changed'",
        "document.getElementById('scope-parent').className='changed'",
        "document.getElementById('scope').replaceWith(document.getElementById('scope').cloneNode(true))",
        "document.body.append(document.getElementById('scope'))",
        // These mutations are outside the subtree but change its layout or
        // membership: they cannot be treated like the unrelated timer above.
        "document.getElementById('scope-style').textContent='.scope-hidden { display:block }'",
        "const banner=document.createElement('div');banner.style.height='100px';document.body.prepend(banner)",
        // The scope selector must still denote exactly the original region.
        "const duplicate=document.createElement('section');duplicate.id='scope';document.body.append(duplicate)",
    ] {
        reset();
        let observed = scoped();
        let target = find(&session, &observed, "button", "Scoped save");
        page_value(&fixture, &format!("{mutation}; true"));
        let found = locate(&session, &observed, json!({"name":"Scoped save"}));
        assert_eq!(found.error.unwrap()["code"], "CONTROL.STALE_TARGET", "{mutation}");
        let clicked = act(&session, target, trusted_click());
        assert_eq!(clicked.error.unwrap()["code"], "CONTROL.STALE_TARGET", "{mutation}");
        assert_eq!(
            page_value(&fixture, "document.getElementById('scope-result').textContent"),
            "",
            "{mutation}"
        );
    }
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn pages_read_as_regions_text_and_accessible_names_and_locators_narrow() {
    let _serial = serial();
    let fixture = Fixture::new();
    let (session, _) = session_for(&fixture);
    let main = main_of(&session, &fixture.page_id);
    let loaded = wait_until(&session, &main, "Find", WaitCondition::Appears);
    assert!(loaded.error.is_none(), "{loaded:?}");
    // Roles and names from the browser's accessibility tree.
    let observed = observe(&session, &main);
    let accessibility = &observed["metadata"]["accessibility"];
    assert_eq!(accessibility["applied"], true, "{accessibility}");
    eprintln!(
        "accessibility: {} nodes in {} ms",
        accessibility["nodes"], accessibility["ms"]
    );
    assert_eq!(node(&observed, "Find")["role"], "searchbox");
    assert_eq!(node(&observed, "Labelled elsewhere")["role"], "button");
    assert_eq!(node(&observed, "Status")["role"], "status");
    assert!(observed["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|n| n["role"] == "document"));

    // An overview names the landmarks; an outline drills into one.
    let overview = observe_view(
        &session,
        &main,
        View {
            mode: ViewMode::Overview,
            ..Default::default()
        },
    );
    assert!(overview.error.is_none(), "{overview:?}");
    let regions: Vec<String> = overview.data.unwrap()["regions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["region"].as_str().unwrap().to_string())
        .collect();
    for region in ["Primary", "Results", "Other", "(loose in the page)"] {
        assert!(
            regions.contains(&region.to_string()),
            "{region}: {regions:?}"
        );
    }
    let outline = observe_view(
        &session,
        &main,
        View {
            mode: ViewMode::Outline,
            region: Some("Results".into()),
            ..Default::default()
        },
    )
    .data
    .unwrap();
    assert_eq!(outline["region"], "Results");
    let names: Vec<&str> = outline["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"Buy") && names.contains(&"Tea"),
        "{names:?}"
    );
    assert!(!names.contains(&"Home link"), "{names:?}");
    let missing = observe_view(
        &session,
        &main,
        View {
            mode: ViewMode::Outline,
            region: Some("Nowhere".into()),
            ..Default::default()
        },
    );
    let failure = missing.error.unwrap();
    assert_eq!(failure["code"], "CONTROL.NOT_FOUND");
    assert!(failure["details"]["regions"].as_array().unwrap().len() >= 3);

    // Text: the region's words and its table as rows; the page bounded.
    let text = observe_view(
        &session,
        &main,
        View {
            mode: ViewMode::Text,
            region: Some("Results".into()),
            ..Default::default()
        },
    );
    assert!(text.error.is_none(), "{text:?}");
    let text = text.data.unwrap();
    assert!(text["text"].as_str().unwrap().contains("Buy"), "{text}");
    assert!(!text["text"].as_str().unwrap().contains("Home"), "{text}");
    assert_eq!(text["tables"][0]["name"], "Prices");
    assert_eq!(
        text["tables"][0]["rows"],
        json!([["Item", "Cost"], ["Tea", "3"], ["Cake", "5"]])
    );
    fixture
        .client()
        .eval("const notes=document.createElement('p'); notes.textContent='word '.repeat(300); document.body.appendChild(notes); true")
        .unwrap();
    let page = observe_view(
        &session,
        &main,
        View {
            mode: ViewMode::Text,
            max_characters: Some(500),
            ..Default::default()
        },
    )
    .data
    .unwrap();
    assert_eq!(page["text_truncated"], true, "{page}");
    assert_eq!(page["text"].as_str().unwrap().chars().count(), 500);
    assert!(page["characters"].as_u64().unwrap() > 500);

    // Locators: within a region, the nth on screen, a contained name.
    let observed = observe(&session, &main);
    let ambiguous = locate(
        &session,
        &observed,
        json!({"role": "button", "name": "Buy"}),
    );
    assert_eq!(ambiguous.error.unwrap()["code"], "CONTROL.AMBIGUOUS");
    let other = locate(
        &session,
        &observed,
        json!({"role": "button", "name": "Buy", "within": {"name": "Other"}}),
    );
    assert!(other.error.is_none(), "{other:?}");
    let first = locate(
        &session,
        &observed,
        json!({"role": "button", "name": "Buy", "nth": 1}),
    );
    let first: Target = serde_json::from_value(first.data.unwrap()["target"].clone()).unwrap();
    let contained = locate(
        &session,
        &observed,
        json!({"name": "home", "match": "contains"}),
    );
    assert_eq!(contained.data.unwrap()["node"]["name"], "Home link");
    let refused = locate(&session, &observed, json!({"automation_id": "x"}));
    assert_eq!(
        refused.error.unwrap()["code"],
        "CONTROL.LOCATOR_UNSUPPORTED"
    );
    assert!(act(&session, first, Action::click()).error.is_none());
    assert_eq!(status(&observe(&session, &main)), "buy:results");
    let observed = observe(&session, &main);
    let last = locate(
        &session,
        &observed,
        json!({"role": "button", "name": "Buy", "nth": "last"}),
    );
    let last: Target = serde_json::from_value(last.data.unwrap()["target"].clone()).unwrap();
    assert!(act(&session, last, Action::click()).error.is_none());
    assert_eq!(status(&observe(&session, &main)), "buy:other");

    // Cost of the accessibility pass on a crowded page.
    fixture
        .client()
        .eval(
            "const many=document.createElement('div'); for (let i=0;i<500;i++) { \
             const b=document.createElement('button'); b.textContent='Item '+i; many.appendChild(b); } \
             document.body.appendChild(many); true",
        )
        .unwrap();
    let started = Instant::now();
    let crowded = observe_view(&session, &main, View::default()).data.unwrap();
    eprintln!(
        "crowded page: {} nodes observed in {} ms, accessibility {}",
        crowded["node_count"],
        started.elapsed().as_millis(),
        crowded["metadata"]["accessibility"]
    );
}

fn page_value(fixture: &Fixture, expression: &str) -> Value {
    fixture.client().eval(expression).unwrap()["result"]["value"].clone()
}

fn secret_session(fixture: &Fixture) -> Session {
    Session::new(
        vec![Arc::new(BrowserBackend::new(fixture.port))],
        Policy {
            allow_input: true,
            allow_secret_input: true,
            secret_bindings: SecretBindings::new([(
                "login".into(),
                "browser-synthetic-private-输入".into(),
            )])
            .unwrap(),
            ..Default::default()
        },
    )
}

fn input_secret(session: &Session, resource: &str, name: &str) -> Response {
    let observed = observe(session, resource);
    act(
        session,
        find(session, &observed, "textbox", name),
        Action::SecretInput {
            secret_ref: "login".into(),
        },
    )
}

fn capture_document(session: &Session, resource: &str) -> Response {
    let observed = observe(session, resource);
    call(
        session,
        Operation::Capture {
            target: document(session, &observed),
        },
    )
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn secret_input_revalidates_passwords_and_keeps_revealed_fields_redacted() {
    let _serial = serial();
    let fixture = Fixture::new();
    let (denied, _) = session_for(&fixture);
    let main = main_of(&denied, &fixture.page_id);
    assert!(
        wait_until(&denied, &main, "Protected", WaitCondition::Appears)
            .error
            .is_none()
    );
    let observed = observe(&denied, &main);
    assert_eq!(node(&observed, "Protected")["capabilities"], json!([]));
    assert_eq!(
        input_secret(&denied, &main, "Protected").error.unwrap()["code"],
        "POLICY.DENIED"
    );
    drop(denied);

    let session = secret_session(&fixture);
    let main = main_of(&session, &fixture.page_id);
    assert_eq!(
        page_value(
            &fixture,
            r#"(() => {
        const field=document.getElementById('protected');
        window.secretEffect={input:false,change:false};
        for(const event of ['input','change']) field.addEventListener(event,()=>{
            window.secretEffect[event]=field.value==='browser-synthetic-private-输入';
        });
        return field.value!=='browser-synthetic-private-输入';
    })()"#
        ),
        true
    );
    let observed = observe(&session, &main);
    let protected = node(&observed, "Protected");
    assert_eq!(protected["capabilities"], json!(["secret_input"]));
    assert!(protected["value"].is_null());
    for action in [
        Action::Fill {
            value: "ordinary".into(),
        },
        Action::TypeText {
            text: "ordinary".into(),
            mode: None,
            input_timing: None,
        },
        Action::Paste {
            text: "ordinary".into(),
        },
        Action::Key {
            hold_ms: None,
            keys: vec!["A".into()],
        },
    ] {
        let observed = observe(&session, &main);
        let result = act(
            &session,
            find(&session, &observed, "textbox", "Protected"),
            action,
        );
        assert!(
            result.error.is_some(),
            "ordinary input must refuse a protected field"
        );
    }
    let result = input_secret(&session, &main, "Protected");
    assert!(result.error.is_none(), "{result:?}");
    assert_eq!(
        result.data.as_ref().unwrap()["backend_result"],
        json!({"submitted":true,"redacted":true})
    );
    assert!(!serde_json::to_string(&result)
        .unwrap()
        .contains("browser-synthetic-private"));
    assert_eq!(
        page_value(
            &fixture,
            "window.secretEffect.input && window.secretEffect.change"
        ),
        true
    );
    assert_eq!(
        capture_document(&session, &main).error.unwrap()["code"],
        "CONTROL.ACTION_UNSUPPORTED"
    );

    // Showing a previously written field cannot turn it into a public value,
    // an ordinary text-input target, or pixels in its parent's screenshot.
    assert_eq!(
        page_value(
            &fixture,
            "document.getElementById('protected').type='text'; true"
        ),
        true
    );
    let observed = observe(&session, &main);
    let protected = node(&observed, "Protected");
    assert_eq!(protected["states"]["protected"], true);
    assert!(protected["value"].is_null());
    assert_eq!(protected["capabilities"], json!([]));
    assert!(!observed.to_string().contains("browser-synthetic-private"));
    assert_eq!(
        call(
            &session,
            Operation::Capture {
                target: find(&session, &observed, "textbox", "Protected")
            }
        )
        .error
        .unwrap()["code"],
        "CONTROL.ACTION_UNSUPPORTED"
    );
    assert_eq!(
        capture_document(&session, &main).error.unwrap()["code"],
        "CONTROL.ACTION_UNSUPPORTED"
    );
    assert!(input_secret(&session, &main, "Name").error.is_some());

    // Each stale or no-longer-editable target must fail before changing it.
    for mutation in [
        "field.type='text'",
        "field.readOnly=true",
        "field.disabled=true",
        "field.replaceWith(field.cloneNode(true))",
    ] {
        assert_eq!(page_value(&fixture, "{const field=document.getElementById('protected');field.type='password';field.readOnly=false;field.disabled=false;field.value='unchanged';} true"), true);
        let observed = observe(&session, &main);
        let target = find(&session, &observed, "textbox", "Protected");
        assert_eq!(
            page_value(
                &fixture,
                &format!("{{const field=document.getElementById('protected');{mutation};}} true")
            ),
            true
        );
        let result = act(
            &session,
            target,
            Action::SecretInput {
                secret_ref: "login".into(),
            },
        );
        assert_eq!(
            result.error.as_ref().unwrap()["code"],
            "CONTROL.SECRET_INPUT_FAILED"
        );
        assert!(!serde_json::to_string(&result)
            .unwrap()
            .contains("browser-synthetic-private"));
        assert_eq!(
            page_value(
                &fixture,
                "document.getElementById('protected').value==='unchanged'"
            ),
            true
        );
    }
    assert_eq!(
        page_value(
            &fixture,
            "document.getElementById('protected').remove(); true"
        ),
        true
    );
    let captured = capture_document(&session, &main);
    assert!(captured.error.is_none(), "{captured:?}");
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn secret_child_fields_block_capture_only_while_they_remain_visible() {
    let _serial = serial();
    let fixture = Fixture::new();
    let session = secret_session(&fixture);
    let main = main_of(&session, &fixture.page_id);
    let frame = frame_of(&session, |meta| {
        meta["url"]
            .as_str()
            .is_some_and(|url| url.ends_with("/frame"))
    });
    let resource = frame["resource_id"].as_str().unwrap();
    assert!(
        wait_until(&session, resource, "FrameInput", WaitCondition::Appears)
            .error
            .is_none()
    );
    assert_eq!(page_value(&fixture, "document.querySelector('iframe').contentDocument.querySelector('input').type='password'; true"), true);
    let result = input_secret(&session, resource, "FrameInput");
    assert!(result.error.is_none(), "{result:?}");
    assert_eq!(page_value(&fixture, "document.querySelector('iframe').contentDocument.querySelector('input').value==='browser-synthetic-private-输入'"), true);
    assert_eq!(
        capture_document(&session, &main).error.unwrap()["code"],
        "CONTROL.ACTION_UNSUPPORTED"
    );
    assert_eq!(page_value(&fixture, "window.detachedSecret=document.querySelector('iframe').contentDocument.querySelector('input'); window.detachedSecret.type='text'; window.detachedSecret.remove(); true"), true);
    let recovered = capture_document(&session, &main);
    assert!(recovered.error.is_none(), "{recovered:?}");

    // A temporary removal must not erase protection when the same field is
    // reinserted, even after capture discarded and reattached its CDP client.
    assert_eq!(page_value(&fixture, "document.querySelector('iframe').contentDocument.body.prepend(window.detachedSecret); true"), true);
    let observed = observe(&session, resource);
    assert!(node(&observed, "FrameInput")["value"].is_null());
    assert_eq!(node(&observed, "FrameInput")["states"]["protected"], true);
    assert_eq!(
        capture_document(&session, &main).error.unwrap()["code"],
        "CONTROL.ACTION_UNSUPPORTED"
    );
    assert_eq!(
        page_value(&fixture, "document.querySelector('iframe').remove(); true"),
        true
    );
    let recovered = capture_document(&session, &main);
    assert!(recovered.error.is_none(), "{recovered:?}");
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn targets_keep_ready_pages_when_another_tab_has_not_committed() {
    let _serial = serial();
    let fixture = Fixture::new();
    let (session, _) = session_for(&fixture);
    let main = main_of(&session, &fixture.page_id);
    let iframe = frame_of(&session, |meta| {
        meta["url"]
            .as_str()
            .is_some_and(|url| url.ends_with("/frame"))
    });
    // Keep the HTTP connection open without answering it so the new tab's
    // pending URL is discoverable while its main document stays uncommitted.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/pending-document", listener.local_addr().unwrap());
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut browser = aad_browser::cdp::Client::browser_until(fixture.port, deadline).unwrap();
    let slow = browser
        .command("Target.createTarget", json!({"url":url}))
        .unwrap();
    let target = loop {
        if let Some(target) = aad_browser::cdp::Client::list_targets(fixture.port)
            .unwrap()
            .into_iter()
            .find(|target| target.id == slow["targetId"] && target.url == url)
        {
            break target;
        }
        assert!(
            Instant::now() < deadline,
            "the pending navigation was not listed"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut cdp = aad_browser::cdp::Client::attach_bare_until(&target, deadline).unwrap();
    let tree = cdp.command("Page.getFrameTree", json!({})).unwrap();
    assert_eq!(tree["frameTree"]["frame"]["url"], "", "{tree}");

    let resources = targets(&session);
    assert!(resources.iter().any(|item| item["resource_id"] == main));
    assert!(resources
        .iter()
        .any(|item| item["resource_id"] == iframe["resource_id"]));
    let pending = resources
        .iter()
        .find(|item| item["metadata"]["page_id"] == slow["targetId"])
        .expect("the pending tab should still be listed");
    assert_eq!(pending["metadata"]["url"], "", "{pending}");
    assert_eq!(pending["capabilities"], json!([]), "{pending}");
    assert_eq!(
        session
            .browser_network(&main, 1, false, Duration::from_secs(5))
            .unwrap()["scope"],
        "page"
    );
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn network_queries_scope_requests_before_limiting_and_keep_detached_sources() {
    let _serial = serial();
    let fixture = Fixture::new();
    let (session, _) = session_for(&fixture);
    let main = main_of(&session, &fixture.page_id);
    let same = frame_of(&session, |meta| {
        meta["url"]
            .as_str()
            .is_some_and(|url| url.ends_with("/frame"))
    });
    let cross = frame_of(&session, |meta| meta["out_of_process"] == true);
    let same_id = same["metadata"]["frame_id"].as_str().unwrap();
    let cross_id = cross["metadata"]["frame_id"].as_str().unwrap();
    let timeout = Duration::from_secs(5);
    let read = |resource, limit| session.browser_network(resource, limit, false, timeout);

    // The independent CDP connection identifies the renderer that emitted each request.
    let mut cdp = fixture.client();
    cdp.command(
        "Target.setAutoAttach",
        json!({"autoAttach":true,"waitForDebuggerOnStart":false,"flatten":true}),
    )
    .unwrap();
    cdp.command("Network.enable", json!({})).unwrap();
    let child = cdp
        .drain_events()
        .events
        .into_iter()
        .find(|event| {
            event["method"] == "Target.attachedToTarget"
                && event["params"]["targetInfo"]["targetId"] == cross_id
        })
        .unwrap();
    let child_session = child["params"]["sessionId"].as_str().unwrap();
    cdp.session_command(Some(child_session), "Network.enable", json!({}))
        .unwrap();
    let evaluate = |cdp: &mut aad_browser::cdp::Client, session, expression| {
        let result = cdp
            .session_command(
                session,
                "Runtime.evaluate",
                json!({"expression":expression,"awaitPromise":true,"returnByValue":true}),
            )
            .unwrap();
        assert_eq!(result["result"]["value"], 200, "{expression}: {result}");
    };
    evaluate(
        &mut cdp,
        None,
        "frames[0].fetch('/api?scope=same').then(async r => { await r.text(); return r.status })",
    );
    evaluate(
        &mut cdp,
        Some(child_session),
        "fetch('/api?scope=cross').then(async r => { await r.text(); return r.status })",
    );
    evaluate(
        &mut cdp,
        None,
        "fetch('/api?scope=main').then(async r => { await r.text(); return r.status })",
    );
    let events = cdp.drain_events().events;
    let probes = |url: &str| url.contains("/api?scope=");
    let page = read(&main, 50).unwrap();
    assert_eq!(page["scope"], "page");
    assert!(page["frame_id"].is_null());
    assert_eq!(page["summary"]["scope"], "returned requests only");
    assert_eq!(page["summary"]["counts_over"], page["summary"]["scope"]);
    let requests = page["requests"].as_array().unwrap();
    let samples: Vec<_> = requests
        .iter()
        .filter(|row| probes(row["url"].as_str().unwrap()))
        .collect();
    assert_eq!(samples.len(), 3, "{page}");
    for sample in samples {
        let sent = events
            .iter()
            .find(|event| {
                event["method"] == "Network.requestWillBeSent"
                    && event["params"]["request"]["url"] == sample["url"]
            })
            .unwrap();
        assert_eq!(sample["frame_id"], sent["params"]["frameId"]);
        assert_eq!(sample["request_id"], sent["params"]["requestId"]);
        assert_eq!(sample["frame_state"], "live");
        assert_eq!(sample["status"], 200);
        assert_eq!(sample["state"], "finished");
        assert!(sample.get("body").is_none());
    }
    for (resource, id, marker) in [(&same, same_id, "same"), (&cross, cross_id, "cross")] {
        let resource = resource["resource_id"].as_str().unwrap();
        let response = read(resource, 1).unwrap();
        assert_eq!(response["scope"], "frame");
        assert_eq!(response["summary"]["scope"], page["summary"]["scope"]);
        assert_eq!(response["frame_id"], id);
        assert_eq!(response["held"], page["held"]);
        let rows = response["requests"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["frame_id"], id);
        assert!(
            rows[0]["url"].as_str().unwrap().ends_with(marker),
            "{response}"
        );
    }
    let last = read(&main, 1).unwrap();
    assert!(last["requests"][0]["url"]
        .as_str()
        .unwrap()
        .ends_with("scope=main"));
    assert_eq!(last["omitted_by_limit"], requests.len() - 1);
    let cross_resource = cross["resource_id"].as_str().unwrap();
    let bodies = session
        .browser_network(cross_resource, 1, true, timeout)
        .unwrap();
    let body = &bodies["requests"][0]["body"];
    let text = body["text"].as_str().expect("OOPIF response body");
    assert!(
        text.contains("\"ok\":true") && !text.contains("hunter2"),
        "{body}"
    );

    let cors_url = format!("{}cors-probe", fixture.url);
    let expression = format!(
        "fetch('{cors_url}', {{headers:{{'X-Aad-Probe':'preflight'}}}}).then(async r => {{ await r.text(); return r.status }})"
    );
    evaluate(&mut cdp, Some(child_session), &expression);
    let events = cdp.drain_events().events;
    let preflight = events
        .iter()
        .find(|event| {
            event["method"] == "Network.requestWillBeSent"
                && event["sessionId"] == child_session
                && event["params"]["request"]["url"] == cors_url
                && event["params"]["request"]["method"] == "OPTIONS"
        })
        .unwrap();
    assert!(preflight["params"]["frameId"].is_null(), "{preflight}");
    let page = read(&main, 50).unwrap();
    let options = page["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["url"] == cors_url && row["method"] == "OPTIONS")
        .unwrap();
    assert_eq!(options["request_id"], preflight["params"]["requestId"]);
    assert_eq!(options["status"], 204);
    assert!(options["frame_id"].is_null(), "{options}");
    assert_eq!(options["frame_state"], "unknown");
    let frame = read(cross_resource, 1).unwrap();
    let get = &frame["requests"][0];
    assert_eq!(get["url"], cors_url, "{frame}");
    assert_eq!(get["method"], "GET", "{frame}");
    assert_eq!(get["frame_id"], cross_id);
    assert_eq!(get["status"], 200);

    let prompt = find(&session, &observe(&session, &main), "button", "Ask");
    let clicked = act(&session, prompt, Action::click());
    assert!(clicked.error.is_none(), "{clicked:?}");
    let blocked_page = read(&main, 50).unwrap();
    assert_eq!(blocked_page["scope"], "page");
    assert_eq!(blocked_page["frame_access_checked"], false);
    assert!(blocked_page["frame_scope_unavailable"].is_null());
    let blocked_frame = read(cross["resource_id"].as_str().unwrap(), 50).unwrap();
    assert_eq!(blocked_frame["scope"], "page");
    assert_eq!(blocked_frame["requests"], blocked_page["requests"]);
    assert!(blocked_frame["frame_scope_unavailable"].is_string());
    let dialog = find(
        &session,
        &observe(&session, &main),
        "alertdialog",
        "Your name?",
    );
    let dismissed = act(&session, dialog, Action::Dismiss {});
    assert!(dismissed.error.is_none(), "{dismissed:?}");

    assert_eq!(
        page_value(
            &fixture,
            "document.querySelectorAll('iframe')[1].src = '/frame?scope=returned'; true",
        ),
        true
    );
    let deadline = Instant::now() + timeout;
    while !cdp.drain_events().events.iter().any(|event| {
        event["method"] == "Target.detachedFromTarget"
            && event["params"]["sessionId"] == child_session
    }) {
        assert!(
            Instant::now() < deadline,
            "the original OOPIF session is still attached"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let returned = frame_of(&session, |meta| {
        meta["out_of_process"] == false
            && meta["url"]
                .as_str()
                .is_some_and(|url| url.ends_with("/frame?scope=returned"))
    });
    assert_eq!(returned["resource_id"], cross_resource);
    let bodies = session
        .browser_network(cross_resource, 50, true, timeout)
        .unwrap();
    let old_cross_request = bodies["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["url"].as_str().unwrap().ends_with("scope=cross"))
        .unwrap();
    assert_eq!(
        old_cross_request["frame_state"], "live",
        "{old_cross_request}"
    );
    assert!(old_cross_request["body"].is_null(), "{old_cross_request}");
    assert_eq!(
        old_cross_request["body_unavailable"], "request session ended",
        "{old_cross_request}"
    );

    page_value(
        &fixture,
        "document.querySelectorAll('iframe').forEach(f => f.remove())",
    );
    assert_eq!(
        read(same["resource_id"].as_str().unwrap(), 50)
            .unwrap_err()
            .code,
        "CONTROL.STALE_TARGET",
    );
    let page = read(&main, 50).unwrap();
    for frame in [same_id, cross_id] {
        assert!(
            page["requests"].as_array().unwrap().iter().any(|row| {
                row["frame_id"] == frame
                    && row["frame_state"] == "detached"
                    && probes(row["url"].as_str().unwrap())
            }),
            "{page}"
        );
    }
    let bodies = session.browser_network(&main, 50, true, timeout).unwrap();
    let detached = bodies["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| {
            row["frame_id"] == cross_id && row["url"].as_str().unwrap().ends_with("scope=cross")
        })
        .unwrap();
    assert!(detached["body"].is_null());
    assert_eq!(detached["body_unavailable"], "frame detached");
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn network_page_summary_keeps_granted_frames_across_a_dialog_relisting() {
    let _serial = serial();
    let fixture = Fixture::new();
    let (discovery, _) = session_for(&fixture);
    let main = main_of(&discovery, &fixture.page_id);
    let same = frame_of(&discovery, |meta| {
        meta["url"]
            .as_str()
            .is_some_and(|url| url.ends_with("/frame"))
    });
    let same_resource = same["resource_id"].as_str().unwrap().to_string();
    let same_frame = same["metadata"]["frame_id"].as_str().unwrap().to_string();
    discovery.close();

    // The server grants the page and the iframe. Both must stay readable in
    // the network summary even when a dialog degrades the next listing.
    let session = granted_session(&fixture, [main.clone(), same_resource.clone()]);
    let listed = targets(&session);
    assert!(listed.iter().any(|item| item["resource_id"] == main));
    assert!(listed
        .iter()
        .any(|item| item["resource_id"] == same_resource));

    let timeout = Duration::from_secs(5);
    let marker = "scope=before-dialog";
    assert_eq!(
        page_value(
            &fixture,
            &format!(
                "document.querySelectorAll('iframe')[0].contentWindow.fetch('/api?{marker}').then(async r => {{ await r.text(); return r.status }})"
            ),
        ),
        200
    );
    // Let collection observe the iframe request before the page blocks.
    let deadline = Instant::now() + timeout;
    loop {
        let page = session.browser_network(&main, 50, false, timeout).unwrap();
        let collected = page["requests"].as_array().unwrap().iter().any(|row| {
            row["url"].as_str().is_some_and(|url| url.ends_with(marker))
                && row["frame_id"] == same_frame
                && row["state"] == "finished"
        });
        if collected {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the iframe request was not collected: {page}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let prompt = find(&session, &observe(&session, &main), "button", "Ask");
    let clicked = act(&session, prompt, Action::click());
    assert!(clicked.error.is_none(), "{clicked:?}");
    let before = session.browser_network(&main, 50, false, timeout).unwrap();
    assert_eq!(before["scope"], "page");
    assert_eq!(before["frame_access_checked"], false);
    assert_eq!(before["withheld_by_grant"], 0, "{before}");
    assert!(
        before["requests"].as_array().unwrap().iter().any(|row| {
            row["url"].as_str().is_some_and(|url| url.ends_with(marker))
                && row["frame_id"] == same_frame
        }),
        "{before}"
    );

    // A dialog lists only the page's main frame; the operable resources shrink
    // but the server's iframe grant does not.
    let relisted = targets(&session);
    assert!(
        !relisted
            .iter()
            .any(|item| item["resource_id"] == same_resource),
        "the dialog should list only the main page resource: {relisted:?}"
    );
    let after = session.browser_network(&main, 50, false, timeout).unwrap();
    assert_eq!(after["withheld_by_grant"], 0, "{after}");
    assert!(
        after["requests"].as_array().unwrap().iter().any(|row| {
            row["url"].as_str().is_some_and(|url| url.ends_with(marker))
                && row["frame_id"] == same_frame
        }),
        "{after}"
    );
    // Scope filtering happens before the limit, so the newest iframe request
    // survives limit=1 instead of yielding an older main-frame row.
    let latest = session.browser_network(&main, 1, false, timeout).unwrap();
    assert!(
        latest["requests"][0]["url"]
            .as_str()
            .unwrap()
            .ends_with(marker),
        "{latest}"
    );
    assert_eq!(latest["requests"][0]["frame_id"], same_frame);

    let dialog = find(
        &session,
        &observe(&session, &main),
        "alertdialog",
        "Your name?",
    );
    let dismissed = act(&session, dialog, Action::Dismiss {});
    assert!(dismissed.error.is_none(), "{dismissed:?}");
}

fn restricted_ndjson(
    fixture: &Fixture,
    resources: impl IntoIterator<Item = String>,
) -> (
    transport::RemoteClient,
    std::thread::JoinHandle<std::io::Result<()>>,
) {
    let restricted = Arc::new(Session::new(
        vec![Arc::new(BrowserBackend::new(fixture.port))],
        Policy {
            resources: Some(resources.into_iter().collect()),
            ..Default::default()
        },
    ));
    // A loopback socket pair: `std::io::pipe` is newer than the crate's MSRV.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let client_stream = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server_stream, _) = listener.accept().unwrap();
    let server_in = server_stream.try_clone().unwrap();
    let server = std::thread::spawn(move || transport::serve(server_in, server_stream, restricted));
    let client_in = client_stream.try_clone().unwrap();
    let client = transport::RemoteClient::from_streams(client_in, client_stream).unwrap();
    (client, server)
}

fn ndjson_call(client: &transport::RemoteClient, operation: Operation) -> Value {
    use aad_control::transport::Endpoint;

    let response = client.request(&Request::new(Some(client.session_id().into()), operation));
    assert!(response.error.is_none(), "{response:?}");
    response.data.unwrap()
}

fn attach_network_probe(cdp: &mut aad_browser::cdp::Client, frame: &str) -> String {
    cdp.command(
        "Target.setAutoAttach",
        json!({"autoAttach":true,"waitForDebuggerOnStart":false,"flatten":true}),
    )
    .unwrap();
    let child = cdp
        .drain_events()
        .events
        .into_iter()
        .find(|event| {
            event["method"] == "Target.attachedToTarget"
                && event["params"]["targetInfo"]["targetId"] == frame
        })
        .unwrap();
    let session = child["params"]["sessionId"].as_str().unwrap().to_string();
    // The target can be attached during navigation. Wait for the fixture's
    // actual document before issuing fetches or adding its nested iframe.
    let deadline = Instant::now() + Duration::from_secs(10);
    cdp.set_deadline(deadline);
    loop {
        let ready = cdp.session_command(
            Some(&session),
            "Runtime.evaluate",
            json!({"expression":"document.readyState==='complete' && location.pathname==='/xframe' && !!document.querySelector('[aria-label=CrossInput]')", "returnByValue":true}),
        ).unwrap();
        if ready["result"]["value"] == true {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "cross-site document was not ready: {ready}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    cdp.clear_deadline();
    session
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn ndjson_network_page_summary_respects_the_resource_allowlist_before_limiting() {
    let _serial = serial();
    let fixture = Fixture::new();
    let (discovery, _) = session_for(&fixture);
    let main = main_of(&discovery, &fixture.page_id);
    let cross = frame_of(&discovery, |meta| meta["out_of_process"] == true);
    let cross_frame = cross["metadata"]["frame_id"].as_str().unwrap();
    discovery.close();
    let (client, server) = restricted_ndjson(&fixture, [main.clone()]);
    let listed = ndjson_call(&client, Operation::Targets { provider: None });
    let resources = listed["resources"].as_array().unwrap();
    assert_eq!(resources.len(), 1, "{listed}");
    assert_eq!(resources[0]["resource_id"], main);
    let read = |limit| {
        ndjson_call(
            &client,
            Operation::BrowserNetwork {
                resource_id: main.clone(),
                limit,
            },
        )
    };

    let mut cdp = fixture.client();
    let child = attach_network_probe(&mut cdp, cross_frame);
    let cors = format!(
        "fetch('{}cors-probe', {{headers:{{'X-Aad-Probe':'restricted'}}}})",
        fixture.url
    );
    for (session, fetch) in [
        (None, "fetch('/api?scope=allowed')"),
        (Some(child.as_str()), cors.as_str()),
    ] {
        let expression = format!("{fetch}.then(async r => {{ await r.text(); return r.status }})");
        let result = cdp
            .session_command(
                session,
                "Runtime.evaluate",
                json!({"expression":expression,"awaitPromise":true,"returnByValue":true}),
            )
            .unwrap();
        assert_eq!(result["result"]["value"], 200, "{result}");
    }
    let page = read(500);
    assert_eq!(page["scope"], "page");
    assert!(
        page["requests"].as_array().unwrap().iter().all(|row| {
            row["frame_id"] != cross_frame && !row["url"].as_str().unwrap().ends_with("/cors-probe")
        }),
        "{page}"
    );
    assert!(page["withheld_by_grant"].as_u64().unwrap() >= 2, "{page}");
    let latest = read(1);
    assert!(
        latest["requests"][0]["url"]
            .as_str()
            .unwrap()
            .ends_with("scope=allowed"),
        "{latest}"
    );
    ndjson_call(&client, Operation::Close {});
    server.join().unwrap().unwrap();
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn ndjson_network_preflight_uses_the_initiating_nested_frame_grant() {
    let _serial = serial();
    let fixture = Fixture::new();
    let (discovery, _) = session_for(&fixture);
    let main = main_of(&discovery, &fixture.page_id);
    let outer = frame_of(&discovery, |meta| {
        meta["out_of_process"] == true
            && meta["url"]
                .as_str()
                .is_some_and(|url| url.ends_with("/xframe"))
    });
    let outer_frame = outer["metadata"]["frame_id"].as_str().unwrap();
    let outer_resource = outer["resource_id"].as_str().unwrap();
    let mut cdp = fixture.client();
    let child = attach_network_probe(&mut cdp, outer_frame);
    cdp.session_command(Some(&child), "Network.enable", json!({}))
        .unwrap();
    cdp.session_command(
        Some(&child),
        "Runtime.evaluate",
        json!({"expression":"const iframe = document.createElement('iframe'); iframe.src = '/xframe?role=inner'; document.body.append(iframe)"}),
    ).unwrap();
    let inner = frame_of(&discovery, |meta| {
        meta["parent_frame_id"] == outer_frame
            && meta["url"]
                .as_str()
                .is_some_and(|url| url.ends_with("/xframe?role=inner"))
    });
    let inner_frame = inner["metadata"]["frame_id"].as_str().unwrap();
    discovery.close();

    let (client, server) = restricted_ndjson(&fixture, [main.clone(), outer_resource.into()]);
    let listed = ndjson_call(&client, Operation::Targets { provider: None });
    let ids: std::collections::BTreeSet<_> = listed["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|resource| resource["resource_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [main.as_str(), outer_resource].into());
    let read = |limit| {
        ndjson_call(
            &client,
            Operation::BrowserNetwork {
                resource_id: main.clone(),
                limit,
            },
        )
    };

    for (marker, frame) in [("outer", outer_frame), ("inner", inner_frame)] {
        let url = format!("{}cors-probe?source={marker}", fixture.url);
        let world = cdp
            .session_command(
                Some(&child),
                "Page.createIsolatedWorld",
                json!({"frameId":frame}),
            )
            .unwrap();
        let result = cdp.session_command(
            Some(&child),
            "Runtime.evaluate",
            json!({
                "contextId": world["executionContextId"],
                "expression": format!("fetch('{url}', {{headers:{{'X-Aad-Probe':'nested'}}}}).then(async r => {{await r.text(); return r.status}})"),
                "awaitPromise": true,
                "returnByValue": true
            }),
        ).unwrap();
        assert_eq!(result["result"]["value"], 200, "{marker}: {result}");
        let events = cdp.drain_events().events;
        let sent = |method| {
            events
                .iter()
                .find(|event| {
                    event["method"] == "Network.requestWillBeSent"
                        && event["sessionId"] == child
                        && event["params"]["request"]["url"] == url
                        && event["params"]["request"]["method"] == method
                })
                .unwrap()
        };
        let get = sent("GET");
        let options = sent("OPTIONS");
        assert_eq!(get["params"]["frameId"], frame);
        assert!(options["params"]["frameId"].is_null(), "{options}");
        assert_eq!(
            options["params"]["initiator"]["requestId"],
            get["params"]["requestId"]
        );
    }
    let full = read(500);
    let latest = read(1);
    let rows = full["requests"].as_array().unwrap();
    assert!(
        rows.iter()
            .all(|row| !row["url"].as_str().unwrap().ends_with("source=inner")),
        "limit=500: {full}\nlimit=1: {latest}"
    );
    assert!(full["withheld_by_grant"].as_u64().unwrap() >= 2, "{full}");
    for (method, status) in [("GET", 200), ("OPTIONS", 204)] {
        let row = rows
            .iter()
            .find(|row| {
                row["method"] == method && row["url"].as_str().unwrap().ends_with("source=outer")
            })
            .unwrap();
        assert_eq!(row["status"], status);
        if method == "OPTIONS" {
            assert!(row["frame_id"].is_null(), "{row}");
            assert!(row.get("initiator_request_id").is_none(), "{row}");
        }
    }
    assert!(
        latest["requests"][0]["url"]
            .as_str()
            .unwrap()
            .ends_with("source=outer"),
        "{latest}"
    );
    ndjson_call(&client, Operation::Close {});
    server.join().unwrap().unwrap();
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn pages_emulate_devices_list_storage_and_requests_and_clear_site_data() {
    let _serial = serial();
    let fixture = Fixture::new();
    let (session, _) = session_for(&fixture);
    let main = main_of(&session, &fixture.page_id);
    let loaded = wait_until(&session, &main, "Name", WaitCondition::Appears);
    assert!(loaded.error.is_none(), "{loaded:?}");
    let observed = observe(&session, &main);
    for action in ["emulate", "clear_site_data"] {
        assert!(observed["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["role"] == "document"
                && n["capabilities"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|a| a == action)));
    }
    // A phone in dark mode, then back.
    let body = document(&session, &observed);
    let refused = act(
        &session,
        body,
        Action::Emulate {
            preset: None,
            color_scheme: None,
        },
    );
    assert_eq!(refused.error.unwrap()["code"], "CONTROL.INVALID_REQUEST");
    let body = document(&session, &observe(&session, &main));
    let phone = act(
        &session,
        body,
        Action::Emulate {
            preset: Some(DevicePreset::Mobile),
            color_scheme: Some(ColorScheme::Dark),
        },
    );
    assert!(phone.error.is_none(), "{phone:?}");
    // A page without a viewport tag lays out at 980 CSS pixels, as on a phone.
    assert_eq!(page_value(&fixture, "screen.width"), 390);
    assert_eq!(
        page_value(
            &fixture,
            "matchMedia('(prefers-color-scheme: dark)').matches"
        ),
        true
    );
    assert_eq!(page_value(&fixture, "navigator.maxTouchPoints"), 5);
    let body = document(&session, &observe(&session, &main));
    let reset = act(
        &session,
        body,
        Action::Emulate {
            preset: Some(DevicePreset::Reset),
            color_scheme: None,
        },
    );
    assert!(reset.error.is_none(), "{reset:?}");
    assert_ne!(page_value(&fixture, "screen.width"), 390);

    // Storage: cookie names and flags, values only under the operator's grant.
    page_value(
        &fixture,
        "document.cookie='theme=dark; path=/'; localStorage.setItem('cart','3 items'); true",
    );
    let stored = session
        .browser_storage(&main, Duration::from_secs(5))
        .unwrap();
    let theme = stored["cookies"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "theme")
        .cloned()
        .unwrap_or_else(|| panic!("{stored}"));
    assert!(theme.get("value").is_none(), "{theme}");
    assert_eq!(theme["path"], "/");
    let cart = &stored["local_storage"]["keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["key"] == "cart")
        .cloned()
        .unwrap();
    assert_eq!(cart["value_length"], 7);
    assert!(cart.get("value").is_none());
    let trusted = Session::new(
        vec![Arc::new(BrowserBackend::new(fixture.port))],
        Policy {
            allow_cookie_values: true,
            ..Default::default()
        },
    );
    let trusted_main = main_of(&trusted, &fixture.page_id);
    let shown = trusted
        .browser_storage(&trusted_main, Duration::from_secs(5))
        .unwrap();
    assert!(shown["cookies"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["name"] == "theme" && c["value"] == "dark"));
    drop(trusted);

    // Requests the page made since this session attached, bodies on request.
    page_value(
        &fixture,
        "fetch('/api?token=secret&page=2').then(r => r.text()).then(() => true)",
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let api = loop {
        let listed = session
            .browser_network(&main, 50, true, Duration::from_secs(5))
            .unwrap();
        if let Some(found) = listed["requests"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["url"].as_str().unwrap().contains("/api") && r["state"] == "finished")
        {
            break found.clone();
        }
        assert!(
            Instant::now() < deadline,
            "no finished api request: {listed}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(api["method"], "GET");
    assert_eq!(api["status"], 200);
    assert_eq!(api["mime_type"], "application/json");
    let url = api["url"].as_str().unwrap();
    assert!(!url.contains("secret") && url.contains("page=2"), "{url}");
    let body = api["body"]["text"].as_str().unwrap();
    assert!(
        body.contains("\"ok\":true") && !body.contains("hunter2"),
        "{body}"
    );
    assert_eq!(
        session
            .browser_network(&main, 0, false, Duration::from_secs(5))
            .unwrap_err()
            .code,
        "CONTROL.INVALID_REQUEST"
    );

    // Clearing site data takes the cookies and storage with it.
    let body = document(&session, &observe(&session, &main));
    let cleared = act(&session, body, Action::ClearSiteData {});
    assert!(cleared.error.is_none(), "{cleared:?}");
    let after = session
        .browser_storage(&main, Duration::from_secs(5))
        .unwrap();
    assert_eq!(after["cookies"], json!([]), "{after}");
    assert_eq!(after["local_storage"]["count"], 0, "{after}");
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn wait_returns_an_element_that_appears_after_a_timer_ready_to_act_on() {
    let _serial = serial();
    let fixture = Fixture::new();
    let (session, _) = session_for(&fixture);
    let main = main_of(&session, &fixture.page_id);
    // The fixture may still be committing its first document; a timer set in
    // the outgoing one would never fire.
    let loaded = wait_until(&session, &main, "Name", WaitCondition::Appears);
    assert!(loaded.error.is_none(), "{loaded:?}");
    fixture
        .client()
        .eval(
            "setTimeout(() => { const b = document.createElement('button'); \
             b.setAttribute('aria-label', 'Late'); b.textContent = 'Late'; \
             b.onclick = () => document.getElementById('status').value = 'late:clicked'; \
             document.body.appendChild(b); }, 700); true",
        )
        .unwrap();
    let started = Instant::now();
    let response = wait_until(&session, &main, "Late", WaitCondition::Appears);
    assert!(response.error.is_none(), "{response:?}");
    let data = response.data.unwrap();
    assert!(started.elapsed() >= Duration::from_millis(500));
    assert!(data["polls"].as_u64().unwrap() >= 2, "{data}");
    assert_eq!(data["node"]["role"], "button");
    let target: Target = serde_json::from_value(data["target"].clone()).unwrap();
    let clicked = act(&session, target, Action::click());
    assert!(clicked.error.is_none(), "{clicked:?}");
    assert_eq!(status(&observe(&session, &main)), "late:clicked");
    fixture
        .client()
        .eval("setTimeout(() => document.querySelector('[aria-label=Late]').remove(), 500); true")
        .unwrap();
    let gone = wait_until(&session, &main, "Late", WaitCondition::Disappears);
    assert_eq!(gone.data.unwrap()["satisfied"], true);
    let never = call_within(
        &session,
        Operation::Wait {
            resource_id: main.clone(),
            locator: Box::new(Locator {
                name: Some("Never there".into()),
                ..Default::default()
            }),
            condition: WaitCondition::Appears,
            states: None,
            max_nodes: 500,
            interval_ms: Some(100),
        },
        1_000,
    );
    assert_eq!(never.error.unwrap()["code"], "CONTROL.WAIT_TIMEOUT");
}

fn visibility(fixture: &Fixture, page_id: &str) -> String {
    let target = aad_browser::cdp::Client::list_targets(fixture.port)
        .unwrap()
        .into_iter()
        .find(|t| t.id == page_id)
        .expect("page is listed");
    aad_browser::cdp::Client::attach(&target)
        .unwrap()
        .eval("document.visibilityState")
        .unwrap()["result"]["value"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn tabs_open_front_and_close_and_popups_name_their_opener() {
    let _serial = serial();
    let fixture = Fixture::new();
    let (session, _) = session_for(&fixture);
    let main = main_of(&session, &fixture.page_id);
    let ready = wait_until(&session, &main, "Name", WaitCondition::Appears);
    assert!(ready.error.is_none(), "{ready:?}");
    let observed = observe(&session, &main);
    let offered = &observed["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["role"] == "document")
        .unwrap()["capabilities"];
    for action in ["open_tab", "activate_page", "close_page"] {
        assert!(
            offered.as_array().unwrap().iter().any(|a| a == action),
            "{action} on the document: {offered}"
        );
    }
    let body = document(&session, &observed);
    let refused = act(
        &session,
        body,
        Action::OpenTab {
            url: "javascript:alert(1)".into(),
        },
    );
    assert_eq!(refused.error.unwrap()["code"], "CONTROL.INVALID_REQUEST");
    let body = document(&session, &observe(&session, &main));
    let opened = act(
        &session,
        body,
        Action::OpenTab {
            url: format!("{}second", fixture.url),
        },
    );
    assert!(opened.error.is_none(), "{opened:?}");
    let tab = opened.data.unwrap()["backend_result"]["page_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(tab, fixture.page_id);
    let second = main_of(&session, &tab);
    let arrived = wait_until(&session, &second, "Second marker", WaitCondition::Appears);
    assert!(arrived.error.is_none(), "{arrived:?}");
    assert_eq!(visibility(&fixture, &tab), "visible");
    assert_eq!(visibility(&fixture, &fixture.page_id), "hidden");

    // Front the first page again, then close the tab from its own document.
    let body = document(&session, &observe(&session, &main));
    let fronted = act(&session, body, Action::ActivatePage {});
    assert!(fronted.error.is_none(), "{fronted:?}");
    let deadline = Instant::now() + Duration::from_secs(5);
    while visibility(&fixture, &fixture.page_id) != "visible" {
        assert!(
            Instant::now() < deadline,
            "activate_page did not front the page"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let body = document(&session, &observe(&session, &second));
    let closed = act(&session, body, Action::ClosePage {});
    assert!(closed.error.is_none(), "{closed:?}");
    let deadline = Instant::now() + Duration::from_secs(5);
    while targets(&session)
        .iter()
        .any(|r| r["metadata"]["page_id"] == tab.as_str())
    {
        assert!(Instant::now() < deadline, "close_page left the tab open");
        std::thread::sleep(Duration::from_millis(50));
    }

    // A popup the page opens is listed with the page that opened it. A
    // popup needs a user gesture, so the click is trusted pointer input.
    let observed = observe(&session, &main);
    let popup = find(&session, &observed, "button", "Popup");
    let clicked = act(
        &session,
        popup,
        Action::Click {
            input_timing: None,
            hold_ms: None,
            modifiers: Vec::new(),
            button: None,
            count: None,
            fraction: Some(Fraction { fx: 0.5, fy: 0.5 }),
        },
    );
    assert!(clicked.error.is_none(), "{clicked:?}");
    let deadline = Instant::now() + Duration::from_secs(10);
    let popup = loop {
        if let Some(found) = targets(&session).into_iter().find(|r| {
            r["metadata"]["opener_page_id"] == fixture.page_id.as_str()
                && r["metadata"]["main_frame"] == true
        }) {
            break found;
        }
        assert!(Instant::now() < deadline, "the popup was not listed");
        std::thread::sleep(Duration::from_millis(50));
    };
    let resource = popup["resource_id"].as_str().unwrap();
    let arrived = wait_until(&session, resource, "Second marker", WaitCondition::Appears);
    assert!(arrived.error.is_none(), "{arrived:?}");
    // The opener itself was opened by nobody.
    assert!(targets(&session)
        .iter()
        .filter(|r| r["metadata"]["page_id"] == fixture.page_id.as_str())
        .all(|r| r["metadata"]["opener_page_id"].is_null()));
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn uploads_reach_file_inputs_only_from_allowed_directories() {
    let _serial = serial();
    let fixture = Fixture::new();
    let allowed = std::env::temp_dir().join(format!("aad-upload-{}", uuid::Uuid::new_v4()));
    let outside = std::env::temp_dir().join(format!("aad-upload-out-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&allowed).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(allowed.join("report.txt"), "hello").unwrap();
    std::fs::write(allowed.join("notes.txt"), "n").unwrap();
    std::fs::write(outside.join("secret.txt"), "secret").unwrap();
    let path = |dir: &PathBuf, name: &str| dir.join(name).display().to_string();
    let session = Session::new(
        vec![Arc::new(BrowserBackend::new(fixture.port))],
        Policy {
            allow_input: true,
            upload_roots: vec![allowed.clone()],
            ..Default::default()
        },
    );
    let main = main_of(&session, &fixture.page_id);
    let ready = wait_until(&session, &main, "Name", WaitCondition::Appears);
    assert!(ready.error.is_none(), "{ready:?}");
    let observed = observe(&session, &main);
    // A file input takes files and nothing else.
    assert_eq!(actions(&observed, "Attachment"), ["upload", "choose_files"]);
    assert_eq!(node(&observed, "Hidden upload")["states"]["hidden"], true);
    let input = find(&session, &observed, "button", "Attachment");
    let fill = act(
        &session,
        input,
        Action::Fill {
            value: "C:\\fakepath".into(),
        },
    );
    assert_eq!(fill.error.unwrap()["code"], "CONTROL.ACTION_UNSUPPORTED");
    for (files, code) in [
        (vec![path(&outside, "secret.txt")], "POLICY.DENIED"),
        (vec!["report.txt".to_string()], "CONTROL.INVALID_REQUEST"),
        (
            vec![path(&allowed, "missing.txt")],
            "CONTROL.FILE_NOT_FOUND",
        ),
        (
            vec![path(&allowed, "report.txt"), path(&allowed, "notes.txt")],
            "CONTROL.INVALID_REQUEST",
        ),
    ] {
        let observed = observe(&session, &main);
        let input = find(&session, &observed, "button", "Attachment");
        let refused = act(&session, input, Action::Upload { files });
        assert_eq!(refused.commit_state, CommitState::NotCommitted);
        assert_eq!(refused.error.unwrap()["code"], code);
    }
    assert_eq!(status(&observe(&session, &main)), "ready");
    let observed = observe(&session, &main);
    let input = find(&session, &observed, "button", "Attachment");
    let uploaded = act(
        &session,
        input,
        Action::Upload {
            files: vec![path(&allowed, "report.txt")],
        },
    );
    assert!(uploaded.error.is_none(), "{uploaded:?}");
    let observed = observe(&session, &main);
    assert_eq!(status(&observed), "files:report.txt:5");
    assert_eq!(
        node(&observed, "Attachment")["files"],
        json!(["report.txt"])
    );
    // A hidden input behind a styled button still takes several files.
    let input = find(&session, &observed, "button", "Hidden upload");
    let uploaded = act(
        &session,
        input,
        Action::Upload {
            files: vec![path(&allowed, "report.txt"), path(&allowed, "notes.txt")],
        },
    );
    assert!(uploaded.error.is_none(), "{uploaded:?}");
    assert_eq!(
        status(&observe(&session, &main)),
        "hidden:report.txt,notes.txt"
    );
    drop(session);
    // Without a grant every upload is refused.
    let (session, _) = session_for(&fixture);
    let main = main_of(&session, &fixture.page_id);
    let observed = observe(&session, &main);
    let input = find(&session, &observed, "button", "Attachment");
    let refused = act(
        &session,
        input,
        Action::Upload {
            files: vec![path(&allowed, "report.txt")],
        },
    );
    assert_eq!(refused.error.unwrap()["code"], "POLICY.DENIED");
    let _ = std::fs::remove_dir_all(&allowed);
    let _ = std::fs::remove_dir_all(&outside);
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn downloads_land_in_the_session_directory_and_are_listed() {
    let _serial = serial();
    let fixture = Fixture::new();
    // A browser attached by port is somebody's own: its downloads stay put.
    {
        let (session, backend) = session_for(&fixture);
        targets(&session);
        let attached = backend.downloads(Duration::from_secs(5)).unwrap();
        assert_eq!(attached["tracking"], false, "{attached}");
        assert_eq!(
            attached["reason"],
            "attached browser: downloads are not redirected"
        );
    }
    // The fixture launched this one, so the session routes its downloads.
    // Chromium resets the download setting when any browser-level DevTools
    // client goes away, here the one above; the session sets it again.
    let session = Session::native_with_browser(
        Policy {
            allow_input: true,
            ..Default::default()
        },
        None,
    );
    session.attach_launched_browser(fixture.port).unwrap();
    let main = main_of(&session, &fixture.page_id);
    let ready = wait_until(&session, &main, "Name", WaitCondition::Appears);
    assert!(ready.error.is_none(), "{ready:?}");
    let before = session.browser_downloads(Duration::from_secs(5)).unwrap();
    assert_eq!(before["tracking"], true, "{before}");
    assert_eq!(before["downloads"], json!([]));
    let observed = observe(&session, &main);
    let link = find(&session, &observed, "link", "Get report");
    let clicked = act(&session, link, Action::click());
    assert!(clicked.error.is_none(), "{clicked:?}");
    let clicked = clicked.data.unwrap();
    assert!(clicked["backend_result"].get("download_source").is_none());
    assert!(!clicked.to_string().contains("fixture-token"));
    assert!(!clicked.to_string().contains("fixture-signature"));
    let deadline = Instant::now() + Duration::from_secs(10);
    let item = loop {
        let listed = session.browser_downloads(Duration::from_secs(5)).unwrap();
        if let Some(done) = listed["downloads"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["state"] == "completed")
        {
            break done.clone();
        }
        assert!(Instant::now() < deadline, "no completed download: {listed}");
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(item["suggested_filename"], "report.txt");
    assert_eq!(
        item["url"],
        format!(
            "{}download?token=fixture-token&signature=fixture-signature",
            fixture.url
        )
    );
    assert_eq!(item["received_bytes"], 15);
    let saved = PathBuf::from(item["path"].as_str().unwrap());
    assert!(saved.starts_with(before["directory"].as_str().unwrap()));
    assert_eq!(std::fs::read_to_string(&saved).unwrap(), "downloaded body");
    // The page itself stayed where it was.
    let observed = observe(&session, &main);
    assert_eq!(status(&observed), "ready");
    // Export can still attribute a second download from the exact same link.
    let cursor = session.download_cursor(Duration::from_secs(5)).unwrap();
    cursor.require_idle().unwrap();
    let link = find(&session, &observed, "link", "Get report");
    let expected = aad_control::browser::export::ExpectedFile {
        filename: "report.txt".into(),
        bytes: None,
        sha256: None,
    };
    let source = session
        .click_for_export(link, &expected, 5000, Default::default())
        .unwrap();
    let frame = observed["metadata"]["frame_id"].as_str().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let verified = loop {
        if let Some(file) = session
            .poll_export(
                &cursor,
                frame,
                source.as_ref(),
                &expected,
                Duration::from_secs(5),
                || Ok(()),
            )
            .unwrap()
        {
            break file;
        }
        assert!(Instant::now() < deadline, "no verified export");
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(verified["attribution"], "link_url");
    assert_ne!(verified["guid"], item["guid"]);
    assert_eq!(
        std::fs::read_to_string(verified["path"].as_str().unwrap()).unwrap(),
        "downloaded body"
    );
    // Releasing hands the browser its own setting back; nothing is routed after.
    session.release_browser_downloads();
    let released = session.browser_downloads(Duration::from_secs(5)).unwrap();
    assert_eq!(released["tracking"], false, "{released}");
    assert_eq!(released["downloads"].as_array().unwrap().len(), 2);
    let _ = std::fs::remove_dir_all(before["directory"].as_str().unwrap());
}

fn only_dialog(observed: &Value) -> &Value {
    let nodes = observed["nodes"].as_array().unwrap();
    assert_eq!(
        nodes.len(),
        1,
        "a blocked page shows only its dialog: {observed}"
    );
    assert_eq!(nodes[0]["role"], "alertdialog");
    &nodes[0]
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn a_page_blocked_by_anothers_dialog_does_not_fail_the_listing() {
    let _serial = serial();
    let fixture = Fixture::new();
    let (session, _) = session_for(&fixture);
    let main = main_of(&session, &fixture.page_id);
    let ready = wait_until(&session, &main, "Name", WaitCondition::Appears);
    assert!(ready.error.is_none(), "{ready:?}");
    // Opened by the page, so it shares the renderer the prompt will block.
    // A popup needs a user gesture, so the click is trusted pointer input.
    let popup = find(&session, &observe(&session, &main), "button", "Popup");
    let gesture = Action::Click {
        input_timing: None,
        hold_ms: None,
        modifiers: Vec::new(),
        button: None,
        count: None,
        fraction: Some(Fraction { fx: 0.5, fy: 0.5 }),
    };
    assert!(act(&session, popup, gesture).error.is_none());
    let sibling_of = |listed: &[Value]| {
        listed
            .iter()
            .find(|r| r["metadata"]["opener_page_id"] == fixture.page_id.as_str())
            .cloned()
    };
    let opened = Instant::now();
    while !sibling_of(&targets(&session))
        .is_some_and(|page| !page["capabilities"].as_array().unwrap().is_empty())
    {
        assert!(opened.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(50));
    }

    let ask = find(&session, &observe(&session, &main), "button", "Ask");
    assert!(act(&session, ask, Action::click()).error.is_none());
    let started = Instant::now();
    let listed = targets(&session);
    assert!(started.elapsed() < Duration::from_secs(4));
    let asking = listed
        .iter()
        .find(|r| r["resource_id"] == main.as_str())
        .unwrap();
    assert_eq!(asking["metadata"]["dialog"]["type"], "prompt", "{asking}");
    let sibling = sibling_of(&listed).unwrap();
    assert_eq!(sibling["metadata"]["responsive"], false, "{sibling}");
    assert_eq!(sibling["metadata"]["unresponsive_stage"], "frame_tree");
    assert_eq!(sibling["capabilities"], json!([]));

    // Answered in the same session, both pages work again.
    let prompt = find(
        &session,
        &observe(&session, &main),
        "alertdialog",
        "Your name?",
    );
    let accepted = act(&session, prompt, Action::Accept { text: None });
    assert!(accepted.error.is_none(), "{accepted:?}");
    let sibling = sibling_of(&targets(&session)).unwrap();
    assert_eq!(sibling["metadata"]["responsive"], Value::Null, "{sibling}");
    assert!(!sibling["capabilities"].as_array().unwrap().is_empty());
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn dialogs_block_the_page_until_accepted_or_dismissed() {
    let _serial = serial();
    let fixture = Fixture::new();
    let (session, _) = session_for(&fixture);
    let main = main_of(&session, &fixture.page_id);
    let ready = wait_until(&session, &main, "Name", WaitCondition::Appears);
    assert!(ready.error.is_none(), "{ready:?}");

    // A click that opens a prompt is delivered; the page then shows the prompt.
    let observed = observe(&session, &main);
    let ask = find(&session, &observed, "button", "Ask");
    let started = Instant::now();
    let clicked = act(&session, ask, Action::click());
    assert!(clicked.error.is_none(), "{clicked:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(
        clicked.data.unwrap()["backend_result"]["dialog_opened"],
        true
    );
    let listed = targets(&session);
    let page = listed
        .iter()
        .find(|r| r["metadata"]["page_id"] == fixture.page_id.as_str())
        .unwrap();
    assert_eq!(page["metadata"]["dialog"]["type"], "prompt", "{page}");
    assert_eq!(page["resource_id"], main.as_str());
    let blocked = observe(&session, &main);
    let dialog = only_dialog(&blocked);
    assert_eq!(dialog["name"], "Your name?");
    assert_eq!(dialog["value"], "guest");
    assert_eq!(dialog["dialog"]["type"], "prompt");
    assert_eq!(dialog["capabilities"], json!(["accept", "dismiss"]));
    let target = find(&session, &blocked, "alertdialog", "Your name?");
    let capture = call(
        &session,
        Operation::Capture {
            target: target.clone(),
        },
    );
    assert_eq!(capture.error.unwrap()["code"], "CONTROL.DIALOG_OPEN");
    let accepted = act(
        &session,
        target,
        Action::Accept {
            text: Some("Ada".into()),
        },
    );
    assert!(accepted.error.is_none(), "{accepted:?}");
    // The receipt names the answered resource, page, frame and dialog as
    // observed, and does not echo the prompt answer.
    let receipt = accepted.data.unwrap();
    assert_eq!(receipt["resource_id"], main.as_str(), "{receipt}");
    let answered = &receipt["backend_result"];
    let observed = &blocked["metadata"];
    assert_eq!(answered["page_id"], fixture.page_id.as_str(), "{receipt}");
    for key in ["page_id", "frame_id", "dialog_id"] {
        assert!(answered[key].is_string(), "{receipt}");
        assert_eq!(answered[key], observed[key], "{key}: {receipt}");
    }
    assert!(!receipt.to_string().contains("Ada"), "{receipt}");
    assert_eq!(status(&observe(&session, &main)), "answer:Ada");

    // A confirm: text is refused, dismiss answers false.
    let observed = observe(&session, &main);
    let sure = find(&session, &observed, "button", "Sure");
    assert!(act(&session, sure, Action::click()).error.is_none());
    let blocked = observe(&session, &main);
    assert_eq!(only_dialog(&blocked)["dialog"]["type"], "confirm");
    let target = find(&session, &blocked, "alertdialog", "Sure?");
    let refused = act(
        &session,
        target,
        Action::Accept {
            text: Some("no".into()),
        },
    );
    assert_eq!(refused.error.unwrap()["code"], "CONTROL.INVALID_REQUEST");
    let blocked = observe(&session, &main);
    let target = find(&session, &blocked, "alertdialog", "Sure?");
    assert!(act(&session, target, Action::Dismiss {}).error.is_none());
    assert_eq!(status(&observe(&session, &main)), "confirm:false");

    // A dialog a timer opens: acting on an earlier target is refused at
    // once instead of timing out, and nothing reaches the page.
    fixture
        .client()
        .eval("setTimeout(() => alert('Timer fired'), 300); true")
        .unwrap();
    let observed = observe(&session, &main);
    let name = find(&session, &observed, "textbox", "Name");
    std::thread::sleep(Duration::from_millis(800));
    let started = Instant::now();
    let refused = act(
        &session,
        name,
        Action::Fill {
            value: "must not land".into(),
        },
    );
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(refused.commit_state, CommitState::NotCommitted);
    let failure = refused.error.unwrap();
    assert_eq!(failure["code"], "CONTROL.DIALOG_OPEN");
    assert_eq!(failure["details"]["dialog"]["message"], "Timer fired");
    let blocked = observe(&session, &main);
    assert_eq!(only_dialog(&blocked)["dialog"]["type"], "alert");
    let target = find(&session, &blocked, "alertdialog", "Timer fired");
    assert!(act(&session, target, Action::Accept { text: None })
        .error
        .is_none());
    let observed = observe(&session, &main);
    assert_ne!(node(&observed, "Name")["value"], "must not land");

    // A dialog that opened before a session ever looked at the page cannot be
    // answered through CDP: the browser lets only a connection that saw it
    // open handle it, and the blocked renderer never answers a new one. It is
    // listed as unresponsive, quickly, rather than hanging the listing.
    drop(session);
    fixture
        .client()
        .eval("setTimeout(() => alert('Early'), 200); true")
        .unwrap();
    std::thread::sleep(Duration::from_millis(700));
    let (late, _) = session_for(&fixture);
    let started = Instant::now();
    let listed = targets(&late);
    assert!(started.elapsed() < Duration::from_secs(6));
    let page = listed
        .iter()
        .find(|r| r["metadata"]["page_id"] == fixture.page_id.as_str())
        .unwrap();
    assert_eq!(page["metadata"]["responsive"], false, "{page}");
    assert_eq!(page["capabilities"], json!([]));
    let seen = call_within(
        &late,
        Operation::Observe {
            resource_id: page["resource_id"].as_str().unwrap().into(),
            max_nodes: 500,
            view: Default::default(),
        },
        10_000,
    );
    assert_eq!(seen.error.unwrap()["code"], "BROWSER.PAGE_UNRESPONSIVE");
}

#[test]
#[ignore = "requires isolated Chromium with its sandbox enabled; CI runs it explicitly"]
fn browser_actions_are_observed_document_bound_and_have_real_page_effects() {
    let _serial = serial();
    let fixture = Fixture::new();
    let session = Session::new(
        vec![Arc::new(BrowserBackend::new(fixture.port))],
        Policy {
            allow_input: true,
            ..Default::default()
        },
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let resources = loop {
        let response = call(&session, Operation::Targets { provider: None });
        let data = response.data.unwrap();
        if data["resources"].as_array().unwrap().iter().any(|r| {
            r["metadata"]["main_frame"] == false
                && r["metadata"]["url"]
                    .as_str()
                    .is_some_and(|u| u.ends_with("/frame"))
        }) {
            break data;
        }
        assert!(Instant::now() < deadline, "iframe did not load: {data}");
        std::thread::sleep(Duration::from_millis(20));
    };
    let main = resources["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["metadata"]["main_frame"] == true)
        .unwrap()["resource_id"]
        .as_str()
        .unwrap();
    let frame = resources["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| {
            r["metadata"]["main_frame"] == false
                && r["metadata"]["url"]
                    .as_str()
                    .is_some_and(|u| u.ends_with("/frame"))
        })
        .unwrap()["resource_id"]
        .as_str()
        .unwrap();
    let first = observe(&session, main);
    let target = find(&session, &first, "textbox", "Name");
    // A read-only peer must have its own isolated world, not overwrite this
    // connection's node/observation map merely by observing the same document.
    let reader = Session::new(
        vec![Arc::new(BrowserBackend::new(fixture.port))],
        Policy::default(),
    );
    call(&reader, Operation::Targets { provider: None });
    observe(&reader, main);
    let protected = first["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["name"] == "Protected")
        .unwrap();
    assert!(protected["value"].is_null());
    assert_eq!(protected["capabilities"], json!([]));
    assert_eq!(
        call(
            &session,
            Operation::Find {
                observation_id: first["observation_id"].as_str().unwrap().into(),
                locator: Box::new(Locator {
                    name: Some("Duplicate".into()),
                    ..Default::default()
                }),
                expect: Default::default(),
            }
        )
        .error
        .unwrap()["code"],
        "CONTROL.AMBIGUOUS"
    );
    assert!(act(
        &session,
        target,
        Action::Fill {
            value: "hello from fixture".into()
        }
    )
    .error
    .is_none());
    let observed = observe(&session, main);
    assert_eq!(status(&observed), "fill:hello from fixture");
    let target = find(&session, &observed, "textbox", "Name");
    let result = act(
        &session,
        target,
        Action::Key {
            hold_ms: None,
            keys: vec!["Enter".into()],
        },
    );
    assert!(result.error.is_none(), "{result:?}");
    let observed = observe(&session, main);
    assert_eq!(status(&observed), "key:true");
    let target = find(&session, &observed, "button", "Save");
    let clicked = act(&session, target, Action::click());
    assert!(clicked.error.is_none(), "{clicked:?}");
    assert!(clicked.data.unwrap()["backend_result"]
        .get("download_source")
        .is_none());
    let observed = observe(&session, main);
    assert_eq!(status(&observed), "clicked:false");
    // Choices: a list box by label or value, a checkbox both ways, a radio only on.
    let target = find(&session, &observed, "combobox", "Size");
    assert_eq!(
        node(&observed, "Size")["options"],
        json!(["Small", "Large"])
    );
    let result = act(
        &session,
        target,
        Action::Select {
            option: "Large".into(),
        },
    );
    assert!(result.error.is_none(), "{result:?}");
    let observed = observe(&session, main);
    assert_eq!(status(&observed), "size:l");
    let target = find(&session, &observed, "combobox", "Size");
    let missing = act(
        &session,
        target,
        Action::Select {
            option: "Huge".into(),
        },
    );
    assert_eq!(missing.error.unwrap()["code"], "CONTROL.OPTION_NOT_FOUND");
    let observed = observe(&session, main);
    let target = find(&session, &observed, "checkbox", "Agree");
    assert_eq!(node(&observed, "Agree")["states"]["checked"], false);
    assert!(act(&session, target, Action::Check { checked: true })
        .error
        .is_none());
    let observed = observe(&session, main);
    assert_eq!(status(&observed), "agree:true");
    let target = find(&session, &observed, "checkbox", "Agree");
    let unchanged = act(&session, target, Action::Check { checked: true });
    assert_eq!(unchanged.data.unwrap()["backend_result"]["unchanged"], true);
    let observed = observe(&session, main);
    let target = find(&session, &observed, "radio", "Basic");
    assert_eq!(
        act(&session, target, Action::Check { checked: false })
            .error
            .unwrap()["code"],
        "CONTROL.ACTION_UNSUPPORTED",
        "a radio is cleared by checking another"
    );

    // Trusted pointer input: right button, double click, hover and the wheel.
    let observed = observe(&session, main);
    let target = find(&session, &observed, "button", "Pointer");
    let right = act(
        &session,
        target,
        Action::Click {
            input_timing: None,
            hold_ms: None,
            modifiers: Vec::new(),
            button: Some(Button::Right),
            count: None,
            fraction: None,
        },
    );
    assert!(right.error.is_none(), "{right:?}");
    let observed = observe(&session, main);
    assert_eq!(status(&observed), "down:2:true");
    let target = find(&session, &observed, "button", "Pointer");
    assert!(act(
        &session,
        target,
        Action::Click {
            input_timing: None,
            hold_ms: None,
            modifiers: Vec::new(),
            button: None,
            count: Some(2),
            fraction: None
        }
    )
    .error
    .is_none());
    let observed = observe(&session, main);
    assert_eq!(status(&observed), "dbl:true");
    fixture
        .client()
        .eval("document.getElementById('status').value='ready'")
        .unwrap();
    let observed = observe(&session, main);
    let target = find(&session, &observed, "textbox", "Name");
    // Move the pointer off the button so entering it again is observable.
    assert!(act(
        &session,
        target,
        Action::Hover {
            ms: Some(1),
            fraction: None
        }
    )
    .error
    .is_none());
    let observed = observe(&session, main);
    let target = find(&session, &observed, "button", "Pointer");
    assert!(act(
        &session,
        target,
        Action::Hover {
            ms: Some(50),
            fraction: None
        }
    )
    .error
    .is_none());
    let observed = observe(&session, main);
    assert_eq!(status(&observed), "hover:true");
    assert!(actions(&observed, "Log").contains(&"scroll".to_string()));
    let target = find(&session, &observed, "generic", "Log");
    let wheel = act(
        &session,
        target,
        Action::Scroll {
            direction: Direction::Down,
            notches: Some(2),
            fraction: None,
            input_timing: None,
        },
    );
    assert!(wheel.error.is_none(), "{wheel:?}");
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let observed = observe(&session, main);
        if status(&observed) == "scrolled:true" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the wheel did not scroll the log"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
    // A point that lands on something laid over the element is refused, not clicked.
    let observed = observe(&session, main);
    let target = find(&session, &observed, "button", "Covered");
    let covered = act(
        &session,
        target,
        Action::Click {
            input_timing: None,
            hold_ms: None,
            modifiers: Vec::new(),
            button: None,
            count: None,
            fraction: Some(Fraction { fx: 0.5, fy: 0.5 }),
        },
    );
    assert_eq!(covered.effect, "not_applied");
    assert_eq!(covered.error.unwrap()["code"], "CONTROL.OCCLUDED");

    let observed = observe(&session, main);
    let target = find(&session, &observed, "button", "Save");
    fixture
        .client()
        .eval("document.getElementById('save').setAttribute('aria-label','Replaced')")
        .unwrap();
    let stale = act(&session, target, Action::click());
    assert_eq!(stale.effect, "not_applied");
    assert_eq!(stale.error.unwrap()["code"], "CONTROL.STALE_TARGET");
    // The frame is listed as soon as it exists; its document may still be loading.
    let loaded = wait_until(&session, frame, "FrameInput", WaitCondition::Appears);
    assert!(loaded.error.is_none(), "{loaded:?}");
    let observed = observe(&session, frame);
    for name in [
        "navigate",
        "back",
        "forward",
        "reload",
        "open_tab",
        "close_page",
    ] {
        assert!(
            observed["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .all(|n| !n["actions"].as_array().unwrap().iter().any(|a| a == name)),
            "{name} must not be offered inside a frame"
        );
    }
    for name in ["key", "type_text", "fill"] {
        assert!(actions(&observed, "FrameInput").contains(&name.to_string()));
    }
    let frame_target = find(&session, &observed, "textbox", "FrameInput");
    let mut forged = frame_target.clone();
    forged.resource_id = main.into();
    assert_eq!(
        act(
            &session,
            forged,
            Action::Fill {
                value: "bad".into()
            }
        )
        .error
        .unwrap()["code"],
        "POLICY.DENIED"
    );
    assert!(act(
        &session,
        frame_target,
        Action::Fill {
            value: "inside frame".into()
        }
    )
    .error
    .is_none());
    let observed = observe(&session, frame);
    assert_eq!(
        observed["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["name"] == "FrameInput")
            .unwrap()["value"],
        "inside frame"
    );
    let old_frame_target = find(&session, &observed, "textbox", "FrameInput");
    let old_frame = resources["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["resource_id"] == frame)
        .unwrap()["metadata"]["frame_id"]
        .as_str()
        .unwrap();
    fixture.client().eval("document.querySelector('iframe').remove(); const replacement=document.createElement('iframe'); replacement.src='/frame'; document.body.appendChild(replacement)").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while fixture
        .client()
        .command("Page.getFrameTree", json!({}))
        .unwrap()
        .to_string()
        .contains(old_frame)
    {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let stale = act(
        &session,
        old_frame_target,
        Action::Fill {
            value: "must not reach replacement frame".into(),
        },
    );
    assert_eq!(stale.commit_state, CommitState::NotCommitted);
    assert_eq!(stale.error.unwrap()["code"], "CONTROL.STALE_TARGET");
    let observed = observe(&session, main);
    let target = find(&session, &observed, "textbox", "Name");
    fixture
        .client()
        .command(
            "Page.navigate",
            json!({"url":format!("{}other",fixture.url)}),
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if fixture.client().state().unwrap().url.ends_with("/other") {
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let stale = act(
        &session,
        target,
        Action::Fill {
            value: "must not reach new document".into(),
        },
    );
    assert_eq!(stale.effect, "not_applied");
    assert_eq!(stale.error.unwrap()["code"], "CONTROL.STALE_TARGET");

    // Page actions live on the document node and address the main frame.
    let wait_for = |session: &Session, suffix: &str| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if fixture.client().state().unwrap().url.ends_with(suffix) {
                // Let the new document finish building before it is observed.
                std::thread::sleep(Duration::from_millis(100));
                return observe(session, main);
            }
            assert!(Instant::now() < deadline, "did not reach {suffix}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let observed = wait_for(&session, "/other");
    let body = document(&session, &observed);
    let refused = act(
        &session,
        body,
        Action::Navigate {
            url: "file:///etc/passwd".into(),
        },
    );
    assert_eq!(refused.error.unwrap()["code"], "POLICY.DENIED");
    let observed = observe(&session, main);
    let body = document(&session, &observed);
    let url = format!("{}second", fixture.url);
    assert!(act(&session, body, Action::Navigate { url })
        .error
        .is_none());
    let observed = wait_for(&session, "/second");
    assert!(observed["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|n| n["name"] == "Second marker"));
    let body = document(&session, &observed);
    assert!(act(&session, body, Action::Back {}).error.is_none());
    let observed = wait_for(&session, "/other");
    let body = document(&session, &observed);
    assert!(act(&session, body, Action::Forward {}).error.is_none());
    let observed = wait_for(&session, "/second");
    let body = document(&session, &observed);
    let reload = act(&session, body, Action::Reload {});
    assert!(reload.error.is_none(), "{reload:?}");
    let observed = wait_for(&session, "/second");
    let body = document(&session, &observed);
    assert!(
        act(&session, body, Action::Forward {}).error.unwrap()["code"]
            == "CONTROL.ACTION_UNSUPPORTED"
    );
}
