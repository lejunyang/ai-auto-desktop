//! Chrome DevTools Protocol (CDP) client for Chromium pages.
//!
//! Purpose: for Chromium-based apps (Edge/Chrome browsers, and Electron apps
//! started with a debug port), read the *rendered* page text and user
//! activity directly from the page, bypassing the noisy/anonymous UIA tree.
//! See `docs/research/electron-cdp-observation.md`.
//!
//! Security posture:
//! - only connects to loopback; the ambient observer never opens the browser,
//!   navigates or dispatches input. `aad-control` uses the trusted low-level
//!   command primitive for separately authorized, observed-element actions;
//! - attaching requires an existing debug endpoint; explicit
//!   [`crate::launch`] callers can start an owned browser and open a URL after
//!   recording is installed;
//! - the injected script only attaches passive listeners and queues events;
//!   it is removed by a page reload/navigation and re-installed by
//!   [`Client::ensure_installed`].

use crate::connection::Connection;
use crate::ws::WebSocket;
use serde::Serialize;
use std::io::{Read, Write};
use std::time::Duration;

pub use crate::connection::EventBatch;
pub use crate::ws::CdpError;

/// Only for the initial CDP handshake. Missing pages and failures during
/// recording must not be described as a failure to reach the selected port.
#[derive(Debug)]
pub struct AttachFailure {
    port: u16,
    reason: &'static str,
    cause: String,
}

pub(crate) fn bounded_cause(cause: impl std::fmt::Display) -> String {
    let mut cause = cause.to_string();
    let end = (0..=512.min(cause.len()))
        .rev()
        .find(|at| cause.is_char_boundary(*at))
        .unwrap_or(0);
    cause.truncate(end);
    cause
}

impl CdpError {
    pub(crate) fn attach_reason(&self) -> &'static str {
        match self {
            // A refused port is one or the other, depending on the system.
            Self::Connect(_) | Self::Io(_) => "endpoint_unreachable",
            Self::CommandTimeout | Self::TransportTimeout(_) => "timeout",
            Self::Protocol(_) | Self::BadUrl | Self::Interrupted(_) => "protocol_error",
        }
    }
}

impl AttachFailure {
    pub fn new(port: u16, error: CdpError) -> Self {
        Self {
            port,
            reason: error.attach_reason(),
            cause: bounded_cause(error),
        }
    }

    pub fn add_diagnostics(&self, error: &mut serde_json::Value, hint: &str) {
        error["details"] = serde_json::json!({
            "failed_stage":"cdp_attach", "reason":self.reason, "browser_port":self.port
        });
        error["cause"] = serde_json::json!({"message":self.cause});
        error["hint"] = hint.into();
    }
}

impl std::fmt::Display for AttachFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.cause)
    }
}
impl std::error::Error for AttachFailure {}

/// A page/frame target exposed at `/json/list`. The websocket field keeps the
/// devtools protocol's camelCase name; it is an external contract.
#[allow(non_snake_case)]
#[derive(Debug, Clone, serde::Deserialize)]
pub struct Target {
    #[serde(rename = "type")]
    pub kind: String,
    pub title: String,
    pub url: String,
    #[serde(default, rename = "webSocketDebuggerUrl")]
    pub webSocketDebuggerUrl: String,
    #[serde(default)]
    pub id: String,
}

/// One observed in-page activity event, produced by the injected listeners.
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct ObservedActivity {
    /// `click` or `input`.
    pub kind: String,
    /// Best-effort human label for the element (aria-label, text, value, id).
    pub label: Option<String>,
    /// Tag name, e.g. `a`, `input`, `button`.
    pub tag: Option<String>,
    /// Link href for anchors.
    pub href: Option<String>,
    /// Current value of input/textarea/select.
    pub value: Option<String>,
    /// Input type (`text`, `search`, `password`, ...).
    #[serde(rename = "type")]
    pub input_type: Option<String>,
    /// URL of the page when it happened.
    pub url: String,
    #[serde(flatten)]
    pub metadata: serde_json::Map<String, serde_json::Value>,
}

/// A point-in-time reading of a tab.
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct PageState {
    pub title: String,
    pub url: String,
    /// Rendered visible text (`document.body.innerText`).
    pub text: String,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Debug, serde::Deserialize)]
pub struct ActivityReport {
    pub events: Vec<ObservedActivity>,
    pub dropped: u64,
}

/// How the browser names elements (role and accessible name), shared by the
/// control session and the recorder so recorded steps replay.
pub const NAMING: &str = include_str!("naming.js");

/// Shared passive observer. A nonempty binding streams actions to the host.
pub fn observer_script(binding: &str) -> String {
    include_str!("observer.js")
        .replace("/*AAD_NAMING*/", NAMING)
        .replace(
            "'__AAD_BINDING__'",
            &serde_json::to_string(binding).unwrap(),
        )
}

/// A connected CDP page session.
pub struct Client {
    pub(crate) connection: Connection,
    pub(crate) next_id: u64,
    pub(crate) deadline: Option<std::time::Instant>,
}

impl Client {
    pub fn set_cancellation(&mut self, cancel: std::sync::Arc<std::sync::atomic::AtomicBool>) {
        self.connection.set_cancellation(cancel);
    }

    /// List debuggable targets over HTTP. Returns an error when no browser is
    /// listening on `port`, so callers can fall back to UIA.
    pub fn list_targets(port: u16) -> Result<Vec<Target>, CdpError> {
        Self::list_targets_until(port, std::time::Instant::now() + Duration::from_secs(3))
    }
    pub fn list_targets_until(
        port: u16,
        deadline: std::time::Instant,
    ) -> Result<Vec<Target>, CdpError> {
        Self::list_targets_cancellable(port, deadline, None)
    }
    pub fn list_targets_cancellable(
        port: u16,
        deadline: std::time::Instant,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<Vec<Target>, CdpError> {
        let body = http_get_cancellable(port, "/json/list", deadline, cancel)?;
        let targets: Vec<Target> = serde_json::from_str(&body)
            .map_err(|error| CdpError::protocol(format!("could not parse /json/list: {error}")))?;
        Ok(targets
            .into_iter()
            .filter(|target| target.kind == "page" && !target.webSocketDebuggerUrl.is_empty())
            .collect())
    }

    /// Whether a CDP endpoint answers on this port (cheap probe).
    pub fn available(port: u16) -> bool {
        http_get(port, "/json/version").is_ok()
    }

    /// Browser identity from `/json/version`; used to wait for a cold start.
    pub fn version(port: u16) -> Result<String, CdpError> {
        let body = http_get(port, "/json/version")?;
        let value: serde_json::Value =
            serde_json::from_str(&body).map_err(|error| CdpError::protocol(error.to_string()))?;
        Ok(value
            .get("Browser")
            .and_then(|browser| browser.as_str())
            .unwrap_or("")
            .to_string())
    }

    /// Attach to one page target over its WebSocket URL.
    pub fn attach(target: &Target) -> Result<Self, CdpError> {
        Self::attach_until(target, std::time::Instant::now() + Duration::from_secs(10))
    }

    pub fn attach_until(target: &Target, deadline: std::time::Instant) -> Result<Self, CdpError> {
        Self::attach_cancellable(target, deadline, None)
    }
    pub fn attach_cancellable(
        target: &Target,
        deadline: std::time::Instant,
        cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<Self, CdpError> {
        let ws = WebSocket::connect_cancellable(
            &target.webSocketDebuggerUrl,
            deadline,
            cancel.as_deref(),
        )?;
        let mut client = Client {
            connection: Connection::new(ws)?,
            next_id: 0,
            deadline: Some(deadline),
        };
        if let Some(cancel) = cancel {
            client.set_cancellation(cancel);
        }
        client.enable_runtime()?;
        client.deadline = None;
        Ok(client)
    }

    /// Attach to a page without enabling any domain. Unlike [`Client::attach_until`]
    /// this answers even while a JavaScript dialog blocks the page's renderer.
    pub fn attach_bare_until(
        target: &Target,
        deadline: std::time::Instant,
    ) -> Result<Self, CdpError> {
        let ws = WebSocket::connect_until(&target.webSocketDebuggerUrl, deadline)?;
        Ok(Client {
            connection: Connection::new(ws)?,
            next_id: 0,
            deadline: None,
        })
    }

    /// Attach to the browser itself rather than one page, for the `Target`
    /// and `Browser` domains. The endpoint comes from `/json/version` and is
    /// always reached on loopback at `port`, whatever host the browser names.
    pub fn browser_until(port: u16, deadline: std::time::Instant) -> Result<Self, CdpError> {
        Self::browser_with_identity_until(port, deadline).map(|(client, _)| client)
    }

    /// The connection and the browser instance id from its validated endpoint.
    /// All attached sessions use this same identity for cooperating input locks.
    pub fn browser_with_identity_until(
        port: u16,
        deadline: std::time::Instant,
    ) -> Result<(Self, String), CdpError> {
        let body = http_get_until(port, "/json/version", deadline)?;
        let value: serde_json::Value =
            serde_json::from_str(&body).map_err(|error| CdpError::protocol(error.to_string()))?;
        let endpoint = browser_endpoint(port, value["webSocketDebuggerUrl"].as_str())?;
        let identity = endpoint.rsplit('/').next().unwrap().to_string();
        let ws = WebSocket::connect_until(&endpoint, deadline)?;
        Ok((
            Client {
                connection: Connection::new(ws)?,
                next_id: 0,
                deadline: None,
            },
            identity,
        ))
    }

    /// Deadline for a trusted application's sequence of CDP calls. This is a
    /// library primitive, never a pass-through method exposed to AI clients.
    pub fn set_deadline(&mut self, deadline: std::time::Instant) {
        self.deadline = Some(deadline);
    }

    /// The deadline that currently bounds every request, if any.
    pub fn deadline(&self) -> Option<std::time::Instant> {
        self.deadline
    }

    pub fn clear_deadline(&mut self) {
        self.deadline = None;
    }

    pub fn command(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, CdpError> {
        self.send(method, params)
    }

    /// Trusted internal primitive for a flattened child target session.
    pub fn session_command(
        &mut self,
        session: Option<&str>,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, CdpError> {
        self.next_id += 1;
        let mut message = serde_json::json!({"id":self.next_id,"method":method,"params":params});
        if let Some(session) = session {
            message["sessionId"] = serde_json::json!(session);
        }
        let deadline = self
            .deadline
            .unwrap_or_else(|| std::time::Instant::now() + Duration::from_secs(8));
        self.connection.command(self.next_id, &message, deadline)
    }

    /// A renderer can defer its reply until a paused navigation proceeds. Let the
    /// Fetch event loop service that request while the command is outstanding.
    pub(crate) fn begin_session_command(
        &mut self,
        session: &str,
        method: &str,
        params: serde_json::Value,
    ) -> Result<std::sync::mpsc::Receiver<Result<serde_json::Value, CdpError>>, CdpError> {
        self.next_id += 1;
        let mut message = serde_json::json!({"id":self.next_id,"method":method,"params":params});
        if !session.is_empty() {
            message["sessionId"] = session.into();
        }
        let deadline = self
            .deadline
            .unwrap_or_else(|| std::time::Instant::now() + Duration::from_secs(8));
        self.connection
            .begin_command(self.next_id, &message, deadline)
    }

    /// Trusted internal primitive: several commands on one (child) session,
    /// all sent before any reply is awaited. Replies are in command order.
    pub fn session_pipeline(
        &mut self,
        session: Option<&str>,
        commands: &[(&str, serde_json::Value)],
    ) -> Vec<Result<serde_json::Value, CdpError>> {
        let messages: Vec<(u64, serde_json::Value)> = commands
            .iter()
            .map(|(method, params)| {
                self.next_id += 1;
                let mut message =
                    serde_json::json!({"id": self.next_id, "method": method, "params": params});
                if let Some(session) = session {
                    message["sessionId"] = serde_json::json!(session);
                }
                (self.next_id, message)
            })
            .collect();
        let deadline = self
            .deadline
            .unwrap_or_else(|| std::time::Instant::now() + Duration::from_secs(8));
        self.connection.pipeline(&messages, deadline)
    }

    /// Queue only the `keep` event methods from now on, dropping others
    /// already queued, and abandon any command waiting for its reply with
    /// [`CdpError::Interrupted`] when an `interrupt` event arrives -- e.g. a
    /// JavaScript dialog, which blocks the page until it is handled.
    pub fn filter_events(&self, keep: &[&str], interrupt: &[&str]) {
        self.connection.filter(Some(keep), interrupt);
    }

    /// Events are received continuously, including while the caller is idle.
    pub fn drain_events(&self) -> EventBatch {
        self.connection.drain()
    }

    fn send(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, CdpError> {
        self.next_id += 1;
        let id = self.next_id;
        let message = serde_json::json!({"id": id, "method": method, "params": params});
        let deadline = self
            .deadline
            .unwrap_or_else(|| std::time::Instant::now() + Duration::from_secs(8));
        self.connection.command(id, &message, deadline)
    }

    fn enable_runtime(&mut self) -> Result<(), CdpError> {
        self.send("Runtime.enable", serde_json::json!({}))?;
        Ok(())
    }

    /// Install the passive observation listeners into the current page if they
    /// are not already present. Idempotent; re-run after every navigation.
    pub fn ensure_installed(&mut self) -> Result<(), CdpError> {
        self.eval(&observer_script(""))?;
        Ok(())
    }

    /// Read and clear the queue of activity events collected on the page.
    pub fn drain_activity(&mut self) -> Result<Vec<ObservedActivity>, CdpError> {
        Ok(self.drain_activity_report()?.events)
    }

    pub fn drain_activity_report(&mut self) -> Result<ActivityReport, CdpError> {
        // The injected code keeps a global array; return it and reset.
        let result = self.eval(
            "globalThis.__aadCdp ? globalThis.__aadCdp.takeReport() : {events:[],dropped:0}",
        )?;
        let value = result
            .get("result")
            .and_then(|result| result.get("value"))
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        serde_json::from_value(value)
            .map_err(|error| CdpError::protocol(format!("bad activity: {error}")))
    }

    /// Current title/url/rendered text.
    pub fn state(&mut self) -> Result<PageState, CdpError> {
        let result = self.eval(STATE_JS)?;
        let raw = result
            .get("result")
            .and_then(|result| result.get("value"))
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        serde_json::from_value(raw)
            .map_err(|error| CdpError::protocol(format!("bad state: {error}")))
    }

    /// Evaluate an expression and return its value (returnByValue).
    ///
    /// Read-only in intent; the ambient observer never calls `Input.*` or
    /// `Page.navigate`. Public so the CLI watch loop can also run the
    /// install/drain/state scripts.
    pub fn eval(&mut self, expression: &str) -> Result<serde_json::Value, CdpError> {
        let result = self.send(
            "Runtime.evaluate",
            serde_json::json!({
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": true,
            }),
        )?;
        if let Some(error) = result.get("exceptionDetails") {
            return Err(CdpError::protocol(format!("evaluation failed: {error}")));
        }
        Ok(result)
    }
}

/// The loopback browser endpoint for the id `/json/version` reported.
fn browser_endpoint(port: u16, reported: Option<&str>) -> Result<String, CdpError> {
    let id = reported
        .and_then(|url| url.split_once("/devtools/browser/"))
        .map(|(_, id)| id)
        .filter(|id| {
            !id.is_empty()
                && id.len() <= 128
                && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
        .ok_or_else(CdpError::bad_url)?;
    Ok(format!("ws://127.0.0.1:{port}/devtools/browser/{id}"))
}

fn http_get(port: u16, path: &str) -> Result<String, CdpError> {
    http_get_until(
        port,
        path,
        std::time::Instant::now() + Duration::from_secs(3),
    )
}
fn http_get_until(port: u16, path: &str, deadline: std::time::Instant) -> Result<String, CdpError> {
    http_get_cancellable(port, path, deadline, None)
}
pub(crate) fn http_get_cancellable(
    port: u16,
    path: &str,
    deadline: std::time::Instant,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<String, CdpError> {
    let remaining = || {
        if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::SeqCst)) {
            return Err(CdpError::connect("cancelled"));
        }
        deadline
            .checked_duration_since(std::time::Instant::now())
            .ok_or(CdpError::TransportTimeout("HTTP deadline elapsed"))
    };
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = crate::tcp::connect(address, deadline, cancel, "http")?;
    stream
        .set_write_timeout(Some(remaining()?))
        .map_err(CdpError::io)?;
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).map_err(CdpError::io)?;

    // The devtools server is authoritative about the body length; read exactly
    // Content-Length rather than read_to_end, which blocked until timeout when
    // the server held the connection open after sending the response.
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut content_length: Option<usize> = None;
    let mut header_end = None;
    loop {
        stream
            .set_read_timeout(Some(remaining()?.min(Duration::from_millis(50))))
            .map_err(CdpError::io)?;
        let read = match stream.read(&mut chunk) {
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue
            }
            result => result.map_err(CdpError::io)?,
        };
        if read == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..read]);
        if header_end.is_none() {
            if let Some(headers) = raw
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .map(|split| split + 4)
            {
                header_end = Some(headers);
                let header_text = String::from_utf8_lossy(&raw[..headers]);
                let status_ok = header_text.starts_with("HTTP/1.1 200");
                if !status_ok {
                    return Err(CdpError::protocol(format!(
                        "non-200 from /json: {}",
                        header_text.lines().next().unwrap_or("")
                    )));
                }
                for line in header_text.lines() {
                    let line = line.to_ascii_lowercase();
                    if let Some(value) = line.strip_prefix("content-length:") {
                        let value = value
                            .trim()
                            .parse::<usize>()
                            .map_err(|_| CdpError::protocol("invalid content length"))?;
                        if value > 16 * 1024 * 1024 {
                            return Err(CdpError::protocol("http response too large"));
                        }
                        content_length = Some(value);
                    }
                }
            } else if raw.len() > 16384 {
                return Err(CdpError::protocol("http header too large"));
            }
        }
        if let (Some(length), Some(body_start)) = (content_length, header_end) {
            let end = body_start + length;
            if raw.len() >= end {
                raw.truncate(end);
                break;
            }
        }
        if raw.len() > 16 * 1024 * 1024 {
            return Err(CdpError::protocol("http response too large"));
        }
    }

    let start = header_end.ok_or_else(|| CdpError::protocol("incomplete HTTP header"))?;
    if content_length.is_some_and(|length| raw.len() - start != length) {
        return Err(CdpError::protocol("incomplete HTTP body"));
    }
    String::from_utf8(raw[start..].to_vec())
        .map_err(|_| CdpError::protocol("HTTP body is not UTF-8"))
}

const STATE_JS: &str = r#"
(() => ({
  title: document.title || "",
  url: location.href || "",
  text: (document.body ? document.body.innerText : "").slice(0, 200000),
  truncated: (document.body ? document.body.innerText.length : 0) > 200000,
}))()
"#;

#[cfg(test)]
mod http_tests {
    use super::*;
    #[test]
    fn discovery_cancel_does_not_wait_for_server_response() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = cancel.clone();
        let (release, held) = std::sync::mpsc::channel();
        let peer = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 1024];
            assert!(stream.read(&mut request).unwrap() > 0);
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            held.recv().unwrap();
        });
        let start = std::time::Instant::now();
        assert!(Client::list_targets_cancellable(
            port,
            start + Duration::from_secs(3),
            Some(&cancel)
        )
        .is_err());
        assert!(start.elapsed() < Duration::from_secs(1));
        release.send(()).unwrap();
        peer.join().unwrap();
    }

    use std::net::TcpListener;
    use std::time::Instant;
    fn server(response: Vec<u8>, trickle: bool) -> (u16, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let worker = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let mut request = [0; 1024];
            let _ = stream.read(&mut request);
            if trickle {
                for byte in response {
                    std::thread::sleep(Duration::from_millis(15));
                    if stream.write_all(&[byte]).is_err() {
                        break;
                    }
                }
            } else {
                let _ = stream.write_all(&response);
            }
        });
        (port, worker)
    }
    #[test]
    fn the_browser_endpoint_stays_on_loopback_and_takes_only_an_id() {
        assert_eq!(
            browser_endpoint(
                9222,
                Some("ws://example.com:1/devtools/browser/8f18-4c01-ad0f")
            )
            .unwrap(),
            "ws://127.0.0.1:9222/devtools/browser/8f18-4c01-ad0f"
        );
        for bad in [
            None,
            Some("ws://127.0.0.1:9222/devtools/page/abc"),
            Some("ws://127.0.0.1:9222/devtools/browser/"),
            Some("ws://127.0.0.1:9222/devtools/browser/a/../b"),
            Some("ws://127.0.0.1:9222/devtools/browser/a?b"),
        ] {
            assert!(browser_endpoint(9222, bad).is_err(), "{bad:?}");
        }
    }
    #[test]
    fn malicious_content_length_is_rejected_without_integer_overflow() {
        let (port, worker) = server(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n[]",
                usize::MAX
            )
            .into_bytes(),
            false,
        );
        assert!(
            http_get_until(port, "/json/list", Instant::now() + Duration::from_secs(1)).is_err()
        );
        worker.join().unwrap();
    }
    #[test]
    fn discovery_uses_the_request_deadline_even_when_headers_trickle() {
        let (port, worker) = server(
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]".to_vec(),
            true,
        );
        let start = Instant::now();
        assert!(Client::list_targets_until(port, start + Duration::from_millis(60)).is_err());
        assert!(start.elapsed() < Duration::from_millis(300));
        worker.join().unwrap();
    }
}
