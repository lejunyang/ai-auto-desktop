//! Explicit CDP page/frame resources. No arbitrary evaluation in the public API.
use crate::background::{Channel, Reason};
use crate::{
    error, native::resource_id, Action, Backend, BackendResource, Button, Direction,
    PointerModifier, Resource, Result, PAGE_ACTIONS, TAB_ACTIONS,
};
use aad_browser::cdp::{Client, Target};
use aad_core::AutomationError;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const PROVIDER: &str = "browser.cdp";
pub mod export;

/// Page operations and verified canvas recognition use a main-frame target.
fn main_frame_only(action: &str) -> bool {
    action == "click_object" || PAGE_ACTIONS.contains(&action)
}

/// How long a newly attached page may take to answer before it counts as blocked.
const RESPONSIVE: Duration = Duration::from_secs(2);
const DIALOG_OPENING: &str = "Page.javascriptDialogOpening";
const DOWNLOAD_BEGIN: &str = "Browser.downloadWillBegin";
const DOWNLOAD_PROGRESS: &str = "Browser.downloadProgress";
/// Downloads remembered per session; the oldest are forgotten first.
const MAX_DOWNLOADS: usize = 200;
/// These tokens are never interpreted as HTML ids, including after expiry.
const ELEMENT_SCOPE_PREFIX: &str = "aad:browser-scope:";
const MAX_ELEMENT_SCOPES: usize = 64;

/// Downloads go to a directory of this session's own, and are tracked from
/// the browser's events -- only for a browser this server launched. A
/// person's own browser, attached by port, keeps its download settings.
#[derive(Default)]
struct Downloads {
    /// Whether the attached browser is one this server launched.
    launched: bool,
    /// Whether the current browser connection redirected downloads.
    routed: bool,
    /// Downloads were handed back, as the session or the browser closes.
    released: bool,
    directory: Option<std::path::PathBuf>,
    /// Why downloads could not be routed to the directory, if they could not.
    failure: Option<String>,
    items: Vec<Value>,
    sequence: u64,
    lost: u64,
}

impl Downloads {
    /// Route this browser's downloads into the session directory. A browser
    /// that refuses still works; the answer then says why nothing is tracked.
    fn configure(&mut self, client: &mut Client) {
        if !self.launched || self.released {
            return;
        }
        self.failure = (|| {
                if self.directory.is_none() {
                    let directory = std::env::temp_dir().canonicalize().map_err(|err| err.to_string())?.join(format!("aad-downloads-{}", uuid::Uuid::new_v4()));
                    let builder = &mut std::fs::DirBuilder::new();
                    #[cfg(unix)]
                    std::os::unix::fs::DirBuilderExt::mode(builder, 0o700);
                    builder.create(&directory).map_err(|err| err.to_string())?;
                    self.directory = Some(directory);
                }
                client
                    .command(
                        "Browser.setDownloadBehavior",
                        json!({"behavior": "allow", "downloadPath": self.directory, "eventsEnabled": true}),
                    )
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            })()
            .err();
        self.routed = self.failure.is_none();
    }

    /// Hand downloads back to the browser's own setting. Best effort: the
    /// browser may already be gone.
    fn reset(&mut self, client: &mut Client) {
        self.released = self.launched;
        if self.routed {
            client.set_deadline(Instant::now() + Duration::from_secs(1));
            let _ = client.command(
                "Browser.setDownloadBehavior",
                json!({"behavior": "default", "eventsEnabled": false}),
            );
            self.routed = false;
        }
    }

    fn track(&mut self, client: &Client) {
        let batch = client.drain_events();
        self.lost += batch.dropped;
        for event in batch.events {
            self.apply(&event);
        }
    }

    fn apply(&mut self, event: &Value) {
        let params = &event["params"];
        let Some(guid) = params["guid"].as_str() else {
            return;
        };
        match event["method"].as_str() {
            Some(DOWNLOAD_BEGIN) => {
                self.sequence += 1;
                if self.items.len() >= MAX_DOWNLOADS {
                    self.items.remove(0);
                }
                self.items.push(json!({
                    "guid": guid,
                    "sequence": self.sequence,
                    "frame_id": params["frameId"],
                    "url": params["url"],
                    "suggested_filename": params["suggestedFilename"],
                    "state": "in_progress",
                    "received_bytes": 0,
                    "total_bytes": null,
                    "path": null,
                }));
            }
            Some(DOWNLOAD_PROGRESS) => {
                let directory = self.directory.clone();
                let Some(item) = self.items.iter_mut().find(|item| item["guid"] == guid) else {
                    return;
                };
                item["received_bytes"] = params["receivedBytes"].clone();
                if params["totalBytes"]
                    .as_f64()
                    .is_some_and(|total| total > 0.0)
                {
                    item["total_bytes"] = params["totalBytes"].clone();
                }
                item["state"] = json!(match params["state"].as_str() {
                    Some("completed") => "completed",
                    Some("canceled") => "canceled",
                    _ => "in_progress",
                });
                if params["state"] == "completed" {
                    item["path_reported"] = json!(params["filePath"].is_string());
                    // Newer browsers say where; otherwise the suggested name
                    // in the directory, when that file is there.
                    let path = params["filePath"]
                        .as_str()
                        .map(std::path::PathBuf::from)
                        .or_else(|| {
                            let filename = item["suggested_filename"].as_str()?;
                            if !export::safe_filename(filename) {
                                return None;
                            }
                            Some(directory?.join(filename)).filter(|path| path.is_file())
                        });
                    item["path"] = json!(path);
                }
            }
            _ => {}
        }
    }

    fn answer(&self) -> Value {
        let reason = if !self.launched {
            Some("attached browser: downloads are not redirected".to_string())
        } else if self.released {
            Some("downloads were handed back to the browser's own setting".to_string())
        } else {
            self.failure.clone()
        };
        json!({
            "directory": self.directory,
            "tracking": self.launched && self.routed && !self.released,
            "reason": reason,
            "downloads": self.items,
            "sequence": self.sequence,
            "lost": self.lost,
        })
    }
}
const DIALOG_CLOSED: &str = "Page.javascriptDialogClosed";
const DRAG_INTERCEPTED: &str = "Input.dragIntercepted";
const ATTACHED: &str = "Target.attachedToTarget";
const REQUEST_SENT: &str = "Network.requestWillBeSent";
const RESPONSE_RECEIVED: &str = "Network.responseReceived";
const LOADING_FINISHED: &str = "Network.loadingFinished";
const LOADING_FAILED: &str = "Network.loadingFailed";
/// Requests remembered per page; the oldest are forgotten first.
const MAX_REQUESTS: usize = 500;
const DETACHED: &str = "Target.detachedFromTarget";
/// Out-of-process frames followed per page.
const MAX_CHILD_FRAMES: usize = 64;

struct Page {
    connection_failed: bool,
    /// Whether the connection's domains are enabled. A dialog that opens
    /// meanwhile interrupts that; it is finished once the dialog is gone.
    initialised: bool,
    client: Client,
    target: Target,
    /// The JavaScript dialog blocking this page, as the browser announced it.
    dialog: Option<Value>,
    /// The main frame id the last frame tree reported.
    main_frame: Option<String>,
    /// The drag data of an HTML5 drag the browser intercepted, while one is in flight.
    drag: Option<Value>,
    /// Out-of-process frames attached to this connection: CDP session id to frame id.
    children: BTreeMap<String, String>,
    fresh: Vec<String>,
    access: crate::browser_access::BrowserAccess,
    /// Last verified access to current frames and granted frames with retained requests.
    frame_access: BTreeMap<String, FrameAccess>,
    /// Committed document identities and the parent document that embeds them.
    frame_documents: BTreeMap<String, FrameDocument>,
    /// Whether Network is enabled for a verified session (empty id for the page).
    network_sessions: BTreeMap<String, bool>,
    /// Recent requests of the page, for browser_network.
    network: NetworkLog,
    history: std::sync::Arc<Mutex<DiagnosticHistory>>,
}

/// Bounded history survives page connection replacement within this backend.
#[derive(Default)]
struct DiagnosticHistory {
    events: std::collections::VecDeque<(Instant, Value)>,
    generation: u64,
    discarded: u64,
    started: Option<u128>,
}
impl DiagnosticHistory {
    fn record(&mut self, kind: &str, details: Value) {
        let now = Instant::now();
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        self.started.get_or_insert(timestamp);
        self.prune();
        while self.events.len() >= 128 {
            self.events.pop_front();
            self.discarded += 1;
        }
        self.events.push_back((
            now,
            json!({"kind":kind,"at_unix_ms":timestamp,
            "generation":self.generation,"details":details}),
        ));
    }
    fn prune(&mut self) {
        while self
            .events
            .front()
            .is_some_and(|(at, _)| at.elapsed() > Duration::from_secs(300))
        {
            self.events.pop_front();
            self.discarded += 1;
        }
    }
    fn snapshot(&mut self, page: &str) -> Value {
        self.prune();
        json!({"page_id":page,"generation":self.generation,
            "collection_started_unix_ms":self.started,
            "retained_from_unix_ms":self.events.front().map(|(_,v)|v["at_unix_ms"].clone()),
            "sampled_at_unix_ms":std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis(),
            "discarded_timeline_events":self.discarded,"max_age_ms":300000,"capacity":128,
            "events":self.events.iter().map(|(_,v)|v.clone()).collect::<Vec<_>>()})
    }
}
/// A page's recent requests as the Network domain reported them.
#[derive(Default)]
struct NetworkLog {
    entries: std::collections::VecDeque<Value>,
    /// Requests evicted from the bounded request cache.
    dropped: u64,
    /// Raw CDP events lost before consumption; not a request count.
    dropped_events: u64,
    seen: u64,
}

enum FrameAccess {
    Granted,
    Denied(Box<AutomationError>),
    Detached,
}

struct FrameDocument {
    loader: String,
    /// The parent frame and its loader when this embedding was established.
    parent: Option<(String, String)>,
}

/// The session's root is useful for document checks, but a session can
/// multiplex several frames and so cannot establish resource ownership.
fn request_or_session_frame(request: &Value) -> Option<&str> {
    request["frame_id"]
        .as_str()
        .or_else(|| request["session_frame_id"].as_str())
}

fn browser_selector(page_id: &str, frame_id: &str) -> Value {
    json!({"page_id": page_id, "frame_id": frame_id})
}

impl NetworkLog {
    fn verified_source<'a>(&'a self, request: &'a Value) -> (Option<&'a str>, bool) {
        let own_grant = request["document_granted"] == true;
        if let Some(frame) = request["frame_id"].as_str() {
            return (Some(frame), own_grant);
        }
        let Some(initiator) = request["initiator_request_id"].as_str() else {
            return (None, own_grant);
        };
        // Resolve against the retained log after draining events, regardless
        // of whether CDP delivered the request or its preflight first.
        let mut frame = None;
        let mut document_granted = own_grant;
        for entry in self.entries.iter().filter(|entry| {
            entry["session"] == request["session"] && entry["request_id"] == initiator
        }) {
            document_granted &= entry["document_granted"] == true;
            if let Some(id) = entry["frame_id"].as_str() {
                // Redirect hops can reuse the request id.
                if frame.is_some_and(|known| known != id) {
                    return (None, own_grant);
                }
                frame = Some(id);
            }
        }
        (
            frame,
            if frame.is_some() {
                document_granted
            } else {
                own_grant
            },
        )
    }

    /// Fold one event in; false if it is not a network event.
    fn apply(
        &mut self,
        session: &str,
        child_frame: Option<&str>,
        document_granted: bool,
        event: &Value,
    ) -> bool {
        let params = &event["params"];
        let id = params["requestId"].as_str().unwrap_or_default();
        fn find<'a>(
            entries: &'a mut std::collections::VecDeque<Value>,
            session: &str,
            id: &str,
        ) -> Option<&'a mut Value> {
            entries.iter_mut().rev().find(|entry| {
                entry["session"] == session
                    && entry["request_id"] == id
                    && entry["state"] == "pending"
            })
        }
        match event["method"].as_str() {
            Some(REQUEST_SENT) => {
                if let Some(previous) = find(&mut self.entries, session, id) {
                    // A redirect reuses the request id.
                    previous["status"] = params["redirectResponse"]["status"].clone();
                    previous["state"] = json!("redirected");
                }
                if self.entries.len() >= MAX_REQUESTS {
                    self.entries.pop_front();
                    self.dropped += 1;
                }
                self.seen += 1;
                let url = params["request"]["url"].as_str().unwrap_or_default();
                self.entries.push_back(json!({
                    "request_id": id,
                    "session": session,
                    "frame_id": params["frameId"].as_str().filter(|id| !id.is_empty()),
                    "session_frame_id": child_frame,
                    "initiator_request_id": params["initiator"]["requestId"].as_str().filter(|id| !id.is_empty()),
                    "document_granted": document_granted,
                    "method": params["request"]["method"],
                    "url": aad_browser::recording::network::redact_url(url).chars().take(2048).collect::<String>(),
                    "resource_type": params["type"],
                    "state": "pending",
                    "status": null,
                    "mime_type": null,
                    "wall_time": params["wallTime"],
                    "started": params["timestamp"],
                    "duration_ms": null,
                    "encoded_bytes": null,
                    "from_cache": false,
                    "error": null,
                }));
            }
            Some(RESPONSE_RECEIVED) => {
                if let Some(entry) = find(&mut self.entries, session, id) {
                    let response = &params["response"];
                    entry["status"] = response["status"].clone();
                    entry["mime_type"] = response["mimeType"].clone();
                    entry["from_cache"] = json!(
                        response["fromDiskCache"] == true
                            || response["fromServiceWorker"] == true
                            || response["fromPrefetchCache"] == true
                    );
                }
            }
            Some(LOADING_FINISHED) | Some(LOADING_FAILED) => {
                if let Some(entry) = find(&mut self.entries, session, id) {
                    let failed = event["method"] == LOADING_FAILED;
                    entry["state"] = json!(if failed { "failed" } else { "finished" });
                    if let (Some(end), Some(start)) =
                        (params["timestamp"].as_f64(), entry["started"].as_f64())
                    {
                        entry["duration_ms"] = json!(((end - start) * 1000.0).round());
                    }
                    if failed {
                        entry["error"] = params["errorText"].clone();
                        entry["canceled"] = params["canceled"].clone();
                    } else {
                        entry["encoded_bytes"] = params["encodedDataLength"].clone();
                    }
                }
            }
            _ => return false,
        }
        true
    }
}

static AUTO_ATTACH: std::sync::LazyLock<Value> = std::sync::LazyLock::new(
    || json!({"autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true}),
);
static NETWORK_BUFFERS: std::sync::LazyLock<Value> = std::sync::LazyLock::new(
    || json!({"maxTotalBufferSize": 8_000_000, "maxResourceBufferSize": 1_000_000}),
);

impl Page {
    fn verified_access(&self, frame_id: &str) -> Result<()> {
        match self.frame_access.get(frame_id) {
            Some(FrameAccess::Granted) => Ok(()),
            Some(FrameAccess::Denied(denied)) => Err((**denied).clone()),
            Some(FrameAccess::Detached) | None => {
                Err(error("CONTROL.STALE_TARGET", "browser frame was detached"))
            }
        }
    }

    fn invalidate_frame_grants(&mut self, frame_id: &str) {
        let mut children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for (child, document) in &self.frame_documents {
            if let Some((parent, _)) = &document.parent {
                children.entry(parent).or_default().push(child);
            }
        }
        let mut pending = vec![frame_id];
        while let Some(id) = pending.pop() {
            self.frame_access.remove(id);
            pending.extend(children.remove(id).into_iter().flatten());
        }
    }

    fn granted_parent(&self, document: &FrameDocument) -> bool {
        document.parent.as_ref().is_none_or(|(parent, loader)| {
            !loader.is_empty()
                && self
                    .frame_documents
                    .get(parent)
                    .is_some_and(|doc| doc.loader == *loader)
                && matches!(self.frame_access.get(parent), Some(FrameAccess::Granted))
        })
    }

    fn update_navigated_document(&mut self, id: &str, frame: &Value, url: &str) {
        self.invalidate_frame_grants(id);
        let Some(document) = self.frame_documents.get_mut(id) else {
            return;
        };
        if let Some(parent) = frame["parentId"].as_str() {
            if document
                .parent
                .as_ref()
                .is_none_or(|(known, _)| known != parent)
            {
                self.frame_documents.remove(id);
                return;
            }
        }
        if let Some(loader) = frame["loaderId"].as_str() {
            document.loader = loader.to_owned();
        }
        let document = &self.frame_documents[id];
        if !document.loader.is_empty() && self.granted_parent(document) {
            let access = match self.access.check_document(url) {
                Ok(()) => FrameAccess::Granted,
                Err(denied) => FrameAccess::Denied(Box::new(denied)),
            };
            self.frame_access.insert(id.to_owned(), access);
        }
    }

    fn request_document_granted(&self, params: &Value, child_frame: Option<&str>) -> bool {
        if params["documentURL"]
            .as_str()
            .filter(|url| !url.is_empty())
            .is_some_and(|url| self.access.check_document(url).is_err())
        {
            return false;
        }
        let Some(id) = params["frameId"].as_str().filter(|id| !id.is_empty()) else {
            // Preflights can have no frameId. Their initiator is verified
            // separately against the retained requests in this session.
            return child_frame
                .is_none_or(|id| matches!(self.frame_access.get(id), Some(FrameAccess::Granted)));
        };
        let Some(document) = self.frame_documents.get(id) else {
            return false;
        };
        let loader = params["loaderId"].as_str().unwrap_or_default();
        if loader.is_empty() || !self.granted_parent(document) {
            return false;
        }
        if params["type"] == "Document" {
            // The navigation request precedes commit. Authorize its actual
            // destination under the already verified embedding document.
            return params["request"]["url"]
                .as_str()
                .is_some_and(|url| self.access.check_document(url).is_ok());
        }
        loader == document.loader && matches!(self.frame_access.get(id), Some(FrameAccess::Granted))
    }

    /// Follow nested out-of-process frames.
    /// A frame that went away meanwhile is dropped by its detach event.
    /// Enable what the page's connection needs. A dialog opening meanwhile is
    /// not a failure: only the connection that saw it open can answer it, so
    /// the connection is kept with the dialog known.
    fn initialise(&mut self) -> Result<()> {
        for (method, params) in [
            // Dialog events need the Page domain. Enabling it waits for the
            // renderer, which a dialog opened before this connection blocks
            // for good.
            ("Page.enable", json!({})),
            ("Runtime.enable", json!({})),
            // Cross-origin frames run in their own renderer: follow them as
            // flattened child sessions on this connection.
            ("Target.setAutoAttach", AUTO_ATTACH.clone()),
        ] {
            if let Err(e) = self.client.command(method, params) {
                self.sync_dialog();
                if self.dialog.is_some() {
                    return Ok(());
                }
                return Err(cdp_error(e));
            }
        }
        self.initialised = true;
        Ok(())
    }
    fn adopt(&mut self) {
        self.sync_dialog();
        while self.dialog.is_none() && !self.fresh.is_empty() {
            for session in std::mem::take(&mut self.fresh) {
                if !self.children.contains_key(&session) {
                    continue;
                }
                let _ = self
                    .client
                    .session_command(Some(&session), "Page.enable", json!({}));
                let _ = self.client.session_command(
                    Some(&session),
                    "Target.setAutoAttach",
                    AUTO_ATTACH.clone(),
                );
            }
            self.sync_dialog();
        }
    }

    /// Apply the dialog events received since the last look.
    fn sync_dialog(&mut self) {
        let batch = self.client.drain_events();
        // One request can produce multiple events; keep the units separate.
        self.network.dropped_events += batch.dropped;
        if batch.dropped > 0 {
            // A lost navigation event can make a live grant stale.
            self.frame_documents.clear();
            self.frame_access
                .retain(|_, access| !matches!(access, FrameAccess::Granted));
            self.history
                .lock()
                .unwrap()
                .record("event_gap", json!({"dropped_events":batch.dropped}));
        }
        if batch.failure.is_some() && !self.connection_failed {
            self.connection_failed = true;
            self.history.lock().unwrap().record(
                "connection_failure",
                json!({"reason":"CDP connection failed"}),
            );
        }
        for event in batch.events {
            if matches!(
                event["method"].as_str(),
                Some("Page.frameNavigated" | "Page.navigatedWithinDocument")
            ) {
                let params = &event["params"];
                let url = params["url"]
                    .as_str()
                    .or_else(|| params["frame"]["url"].as_str())
                    .unwrap_or_default();
                let frame_id = params["frameId"]
                    .as_str()
                    .or_else(|| params["frame"]["id"].as_str());
                // A same-document URL change keeps the existing embedding
                // valid when the new URL is still granted.
                if let Some(id) = frame_id.filter(|id| {
                    event["method"] == "Page.frameNavigated"
                        || !matches!(self.frame_access.get(*id), Some(FrameAccess::Granted))
                        || self.access.check_document(url).is_err()
                }) {
                    self.update_navigated_document(id, &params["frame"], url);
                }
                let mut details = json!({"url":url,"frame_id":frame_id,
                    "method":event["method"]});
                aad_browser::recording::network::redact(&mut details);
                self.history.lock().unwrap().record("navigation", details);
            }
            let session = event["sessionId"].as_str().unwrap_or_default();
            if self.network_sessions.get(session) == Some(&true) {
                let child_frame = self.children.get(session).map(String::as_str);
                let document_granted = event["method"] != REQUEST_SENT
                    || self.request_document_granted(&event["params"], child_frame);
                if self
                    .network
                    .apply(session, child_frame, document_granted, &event)
                {
                    continue;
                }
            }
            match event["method"].as_str() {
                Some(DIALOG_OPENING) => {
                    let params = &event["params"];
                    let text = |key: &str| {
                        params[key]
                            .as_str()
                            .map(|s| s.chars().take(4096).collect::<String>())
                    };
                    self.dialog = Some(json!({
                        "dialog_id": uuid::Uuid::new_v4().to_string(),
                        "type": text("type").unwrap_or_else(|| "alert".into()),
                        "message": text("message").unwrap_or_default(),
                        "default_prompt": text("defaultPrompt"),
                        "url": text("url"),
                    }));
                }
                Some(DIALOG_CLOSED) => self.dialog = None,
                Some("Page.frameAttached") => {
                    let params = &event["params"];
                    if let (Some(id), Some(parent)) =
                        (params["frameId"].as_str(), params["parentFrameId"].as_str())
                    {
                        let loader = self
                            .frame_documents
                            .get(parent)
                            .map_or_else(String::new, |doc| doc.loader.clone());
                        self.frame_documents
                            .entry(id.to_owned())
                            .or_insert_with(|| FrameDocument {
                                loader: String::new(),
                                parent: Some((parent.to_owned(), loader)),
                            });
                    }
                }
                Some("Page.frameDetached") if event["params"]["reason"] == "swap" => {
                    if let Some(id) = event["params"]["frameId"].as_str() {
                        self.invalidate_frame_grants(id);
                    }
                }
                Some(DRAG_INTERCEPTED) => self.drag = Some(event["params"]["data"].clone()),
                Some(ATTACHED) if event["params"]["targetInfo"]["type"] == "iframe" => {
                    let params = &event["params"];
                    if let (Some(session), Some(frame)) = (
                        params["sessionId"].as_str(),
                        params["targetInfo"]["targetId"].as_str(),
                    ) {
                        if self.children.len() < MAX_CHILD_FRAMES {
                            self.children.insert(session.into(), frame.into());
                            self.fresh.push(session.into());
                        }
                    }
                }
                Some(DETACHED) => {
                    if let Some(session) = event["params"]["sessionId"].as_str() {
                        self.children.remove(session);
                        self.network_sessions.remove(session);
                    }
                }
                _ => {}
            }
        }
    }
}

fn dialog_open(dialog: &Value) -> AutomationError {
    error(
        "CONTROL.DIALOG_OPEN",
        format!(
            "a JavaScript {} dialog blocks this page",
            dialog["type"].as_str().unwrap_or("alert")
        ),
    )
    .with_detail(
        "dialog",
        json!({"type": dialog["type"], "message": dialog["message"]}),
    )
}

/// What an observation of a page blocked by a dialog shows: the dialog alone.
fn dialog_snapshot(page_id: &str, frame_id: &str, main: bool, dialog: &Value) -> Value {
    let prompt = dialog["type"] == "prompt";
    json!({
        "snapshot_id": uuid::Uuid::new_v4().to_string(),
        "document_token": null,
        "truncated": false,
        "nodes": [{
            "node_id": "dialog",
            "role": "alertdialog",
            "name": dialog["message"],
            "tag": null,
            "value": if prompt { dialog["default_prompt"].clone() } else { Value::Null },
            "states": {"enabled": true, "modal": true, "focused": true},
            "actions": ["accept", "dismiss"],
            "dialog": {
                "type": dialog["type"],
                "message": dialog["message"],
                "default_prompt": dialog["default_prompt"],
                "url": dialog["url"],
            },
        }],
        "metadata": {
            "page_id": page_id,
            "frame_id": frame_id,
            "main_frame": main,
            "dialog_id": dialog["dialog_id"],
            "dialog": dialog["type"],
        },
    })
}
#[derive(Clone)]
struct ElementScope {
    token: String,
    page_id: String,
    frame_id: String,
    loader_id: Value,
    backend_node_id: i64,
}

#[derive(Clone)]
struct BrowserInput {
    instance: String,
    headless: bool,
    /// The browser's main process, which its windows belong to.
    process: Option<u32>,
}

#[derive(Clone)]
struct SecretFrame {
    loader: Value,
    nodes: BTreeSet<i64>,
}

/// The main process among those a browser reports as its own.
fn browser_process(answer: &Value) -> Option<u32> {
    let processes = answer["processInfo"].as_array()?;
    let main = processes.iter().find(|one| one["type"] == "browser")?;
    u32::try_from(main["id"].as_u64()?).ok()
}

/// Only the browser process's own command line establishes isolation; a
/// page's user agent, launch request, or caller-supplied flag cannot do so.
fn verified_headless(command_line: &Value) -> bool {
    let Some(arguments) = command_line["arguments"].as_array() else {
        return false;
    };
    let switches: Vec<&str> = arguments
        .iter()
        .skip(1)
        .filter_map(Value::as_str)
        .take_while(|argument| *argument != "--")
        .filter(|argument| argument.starts_with("--headless"))
        .collect();
    !switches.is_empty()
        && switches.iter().all(|argument| {
            matches!(
                *argument,
                "--headless" | "--headless=new" | "--headless=old"
            )
        })
}

/// Whether an action on this element is pointer input the browser sends. A
/// plain DOM click works in any frame. Canvas handlers usually need pointer
/// down/up; those and explicit gestures use trusted input.
fn trusted_pointer(node: &Value, action: &Action) -> bool {
    match action {
        Action::Click { .. } => {
            node["tag"] == "canvas" || node["surface"] == "closed_shadow" || !action.plain_click()
        }
        Action::ClickObject { .. }
        | Action::Scroll { .. }
        | Action::Hover { .. }
        | Action::Drag { .. } => true,
        _ => false,
    }
}

/// How a browser window behind the person's own carries out an action.
///
/// Tried beside a person typing in another window (tests/background_e2e.rs):
/// the browser raises its window for any pointer button it is sent, a tap
/// included, and for a tab that opens in front, but not for keys, the wheel or
/// a resting pointer. A dialog that closes hands the focus back to its window.
fn in_background(node: &Value, action: &Action) -> std::result::Result<Channel, Reason> {
    match action {
        Action::Click {
            hold_ms: None,
            input_timing: None,
            ..
        } => Ok(Channel::Page),
        Action::Key { keys, .. } if uses_clipboard(keys) => Err(Reason::SharedClipboard),
        Action::Key { keys, .. } if opens_something(node, keys) => Err(Reason::UnverifiedAction),
        Action::Key { .. }
        | Action::TypeText { .. }
        | Action::Scroll {
            input_timing: None, ..
        }
        | Action::Hover { .. } => Ok(Channel::PageInput),
        Action::Focus {}
        | Action::Fill { .. }
        | Action::SecretInput { .. }
        | Action::Select { .. }
        | Action::Check { .. }
        | Action::Navigate { .. }
        | Action::Back {}
        | Action::Forward {}
        | Action::Reload {}
        | Action::OpenTab { .. }
        | Action::ClosePage {}
        | Action::Upload { .. }
        | Action::Emulate { .. }
        | Action::ClearSiteData {} => Ok(Channel::Page),
        // Windows leaves the focus where it is when a window in the back goes.
        Action::Accept { .. } | Action::Dismiss {} if cfg!(windows) => Ok(Channel::Page),
        Action::ActivatePage {}
        | Action::Accept { .. }
        | Action::Dismiss {}
        | Action::Click { .. }
        | Action::Drag { .. } => Err(Reason::RequiresForeground),
        _ => Err(Reason::UnverifiedAction),
    }
}

/// Whether these keys press a link, a button or a list instead of writing. The
/// page takes them for the person's own, so what opens then opens in front;
/// a click made by the page does not.
fn opens_something(node: &Value, keys: &[String]) -> bool {
    let presses = ["enter", "return", "space", "alt", "f4"];
    let pressed = keys
        .iter()
        .any(|key| presses.iter().any(|name| key.eq_ignore_ascii_case(name)));
    pressed
        && (matches!(node["role"].as_str(), Some("link" | "button"))
            || matches!(node["tag"].as_str(), Some("a" | "button" | "select")))
}

/// Whether a chord copies, cuts or pastes: through the person's clipboard. On
/// Linux, selecting text alone takes what a middle click pastes from them.
fn uses_clipboard(keys: &[String]) -> bool {
    let has = |names: &[&str]| {
        keys.iter()
            .any(|key| names.iter().any(|name| key.eq_ignore_ascii_case(name)))
    };
    let command = has(&["ctrl", "control", "meta", "cmd", "command", "win"]);
    let selects = command && has(&["a"])
        || has(&["shift"])
            && has(&[
                "left",
                "right",
                "up",
                "down",
                "arrowleft",
                "arrowright",
                "arrowup",
                "arrowdown",
                "home",
                "end",
                "pageup",
                "pagedown",
                "page_up",
                "page_down",
            ]);
    command && has(&["c", "x", "v", "insert"])
        || has(&["shift"]) && has(&["insert", "delete"])
        || cfg!(target_os = "linux") && selects
}

fn browser_input_keys(snapshot: &Value) -> Result<Vec<String>> {
    let instance = snapshot["metadata"]["browser_instance_id"]
        .as_str()
        .filter(|id| {
            !id.is_empty()
                && id.len() <= 128
                && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
        .ok_or_else(|| {
            error(
                "CONTROL.STALE_TARGET",
                "browser input identity is missing; observe again",
            )
        })?;
    // Every attachment contends on the instance even when headless status is
    // unknown. Otherwise a failed command-line query could select another lock.
    let mut keys = vec![format!("browser-input:{instance}")];
    if snapshot["metadata"]["headless_input"] != true {
        keys.push("desktop-input".into());
    }
    Ok(keys)
}

use aad_browser::gate_session::{GateFailure, GateParticipant, GateSession, GateStage};
type GateOwner = std::result::Result<GateParticipant, GateFailure>;

fn gate_error(failure: &GateFailure) -> AutomationError {
    let recovery = match failure.stage {
        GateStage::CdpAttach => {
            "Nothing usable answers CDP on that port. Check which browser it belongs to (its \
profile's DevToolsActivePort). A browser already open without a debugging port stays as it is: \
drive its window through the native desktop provider, or open another one with a temporary \
profile and a debugging port when the page itself has to be reached."
        }
        GateStage::GateOwnerConnect => {
            "Check that the current user owns ~/.aad-request-gates (on Windows \
%LOCALAPPDATA%\\.aad-request-gates) and that no other account can read it. The gate is never \
skipped."
        }
        GateStage::GateConfigure => {
            "Check that the browser is still running and that AAD_REQUEST_GATE_URL and \
AAD_REQUEST_GATE_TOKEN (or OMEM_URL and OMEM_TOKEN) are both set, then attach again. The gate is \
never skipped."
        }
    };
    let mut details = serde_json::Map::new();
    details.insert("failed_stage".into(), json!(failure.stage));
    details.insert("reason".into(), json!(failure.reason));
    details.insert("browser_port".into(), json!(failure.port));
    details.insert("recovery".into(), json!(recovery));
    let mut error = error("BROWSER.REQUEST_GATE", failure.summary()).with_details(details);
    error.raw_cause = failure
        .cause
        .as_ref()
        .map(|cause| json!({"message": cause}));
    error
}

pub struct BrowserBackend {
    request_gate: Mutex<GateOwner>,
    access: crate::browser_access::BrowserAccess,
    /// The loopback CDP port; 0 until a browser is attached.
    port: AtomicU16,
    pages: Mutex<BTreeMap<String, Page>>,
    histories: Mutex<BTreeMap<String, std::sync::Arc<Mutex<DiagnosticHistory>>>>,
    /// The browser-level connection, for tabs and downloads; opened when first needed.
    browser: Mutex<Option<Client>>,
    input_identity: Mutex<Option<BrowserInput>>,
    secret_frames: Mutex<BTreeMap<(String, String), SecretFrame>>,
    downloads: Mutex<Downloads>,
    world: String,
    last_context: Mutex<Option<(String, Ctx<'static>)>>,
    element_scopes: Mutex<VecDeque<ElementScope>>,
    closed: AtomicBool,
}

impl BrowserBackend {
    pub fn new(port: u16) -> Self {
        Self::with_access(port, Default::default())
    }

    pub fn with_access(port: u16, access: crate::browser_access::BrowserAccess) -> Self {
        Self {
            access,
            request_gate: Mutex::new(GateParticipant::join(port)),
            port: AtomicU16::new(port),
            pages: Mutex::new(BTreeMap::new()),
            histories: Mutex::new(BTreeMap::new()),
            browser: Mutex::new(None),
            input_identity: Mutex::new(None),
            secret_frames: Mutex::new(BTreeMap::new()),
            downloads: Mutex::new(Downloads::default()),
            world: format!("aad-control-{}", uuid::Uuid::new_v4()),
            last_context: Mutex::new(None),
            element_scopes: Mutex::new(VecDeque::new()),
            closed: AtomicBool::new(false),
        }
    }

    /// A provider for a browser this server launched on `port`: its
    /// downloads go to the session's directory and are listed.
    pub fn launched(port: u16) -> Self {
        let backend = Self::new(port);
        backend.downloads.lock().unwrap().launched = true;
        backend
    }

    /// Work with a browser someone else started on `port` from now on. Its
    /// download settings are left alone.
    pub fn attach(&self, port: u16) {
        self.switch(port, false);
    }

    /// Work with a browser this server launched on `port` from now on.
    pub fn attach_launched(&self, port: u16) {
        self.switch(port, true);
    }

    /// Give the current launched browser its own download setting back.
    pub fn release_downloads(&self) {
        if let Ok(mut slot) = self.browser.try_lock() {
            if let Some(client) = slot.as_mut() {
                self.downloads.lock().unwrap().reset(client);
            }
        }
    }

    fn switch(&self, port: u16, launched: bool) {
        self.release_downloads();
        {
            let mut downloads = self.downloads.lock().unwrap();
            downloads.launched = launched;
            downloads.released = false;
        }
        self.pages.lock().unwrap().clear();
        self.histories.lock().unwrap().clear();
        *self.browser.lock().unwrap() = None;
        *self.input_identity.lock().unwrap() = None;
        self.secret_frames.lock().unwrap().clear();
        *self.last_context.lock().unwrap() = None;
        self.element_scopes.lock().unwrap().clear();
        let mut gate = self.request_gate.lock().unwrap();
        *gate = GateParticipant::join(port);
        self.port.store(port, Ordering::SeqCst);
    }

    /// The attached CDP port, if any.
    pub fn attached_port(&self) -> Option<u16> {
        Some(self.port.load(Ordering::SeqCst)).filter(|port| *port != 0)
    }

    fn current_gate(&self) -> Result<Option<std::sync::Arc<GateSession>>> {
        self.request_gate
            .lock()
            .unwrap()
            .as_ref()
            .map_err(gate_error)?
            .current()
            .map_err(|e| gate_error(&e))
    }

    pub(crate) fn gate_configured(&self) -> bool {
        matches!(self.current_gate(), Ok(Some(_)))
    }
    pub(crate) fn gate_tracker(&self) -> Option<aad_browser::gate_session::ActionTracker> {
        self.current_gate().ok().flatten().map(|g| g.tracker())
    }
    fn port(&self) -> Result<u16> {
        if self.current_gate()?.is_some_and(|g| !g.healthy()) {
            return Err(error("BROWSER.REQUEST_GATE", "request gate disconnected"));
        }
        match self.port.load(Ordering::SeqCst) {
            0 => Err(error(
                "BROWSER.NOT_CONNECTED",
                "no browser is attached to this session",
            )),
            port => Ok(port),
        }
    }

    fn page<'a>(
        &self,
        pages: &'a mut BTreeMap<String, Page>,
        target: &Target,
        deadline: Instant,
    ) -> Result<&'a mut Page> {
        if pages
            .get(&target.id)
            .is_some_and(|page| page.target.webSocketDebuggerUrl != target.webSocketDebuggerUrl)
        {
            pages.remove(&target.id);
        }
        if !pages.contains_key(&target.id) {
            if pages.len() >= 64 {
                // Never evict a page with an open dialog: reattaching to a
                // blocked page waits for the dialog to go.
                if let Some(id) = pages
                    .iter()
                    .find(|(_, page)| page.dialog.is_none())
                    .map(|(id, _)| id.clone())
                {
                    pages.remove(&id);
                }
            }
            let client = Client::attach_bare_until(target, deadline).map_err(cdp_error)?;
            client.filter_events(
                &[
                    "Page.frameNavigated",
                    "Page.navigatedWithinDocument",
                    "Page.frameAttached",
                    "Page.frameDetached",
                    DIALOG_OPENING,
                    DIALOG_CLOSED,
                    DRAG_INTERCEPTED,
                    ATTACHED,
                    DETACHED,
                    REQUEST_SENT,
                    RESPONSE_RECEIVED,
                    LOADING_FINISHED,
                    LOADING_FAILED,
                ],
                &[DIALOG_OPENING],
            );
            let history = {
                let mut histories = self.histories.lock().unwrap();
                if histories.len() >= 64 && !histories.contains_key(&target.id) {
                    if let Some(key) = histories.keys().next().cloned() {
                        histories.remove(&key);
                    }
                }
                histories.entry(target.id.clone()).or_default().clone()
            };
            {
                let mut h = history.lock().unwrap();
                h.generation += 1;
                let reconnect = h.generation > 1;
                h.record(
                    if reconnect {
                        "reconnect_gap"
                    } else {
                        "attached"
                    },
                    json!({"unobserved_events":"unknown","pre_attach_history_available":false}),
                );
            }
            pages.insert(
                target.id.clone(),
                Page {
                    connection_failed: false,
                    initialised: false,
                    client,
                    target: target.clone(),
                    dialog: None,
                    main_frame: None,
                    drag: None,
                    children: BTreeMap::new(),
                    fresh: Vec::new(),
                    access: self.access.clone(),
                    frame_access: BTreeMap::new(),
                    frame_documents: BTreeMap::new(),
                    network_sessions: BTreeMap::new(),
                    network: NetworkLog::default(),
                    history,
                },
            );
        }
        let page = pages.get_mut(&target.id).unwrap();
        if !page.initialised {
            page.sync_dialog();
        }
        if !page.initialised && page.dialog.is_none() {
            // Fail fast rather than hang on a page that cannot answer.
            page.client
                .set_deadline(deadline.min(Instant::now() + RESPONSIVE));
            if let Err(e) = page.initialise() {
                pages.remove(&target.id);
                return Err(
                    if e.code == "CONTROL.TIMEOUT" && Instant::now() < deadline {
                        error(
                            "BROWSER.PAGE_UNRESPONSIVE",
                            "the page did not answer: a JavaScript dialog that opened before this \
                         session attached, or a busy script, blocks it",
                        )
                    } else {
                        e
                    },
                );
            }
        }
        let page = pages.get_mut(&target.id).unwrap();
        page.client.set_deadline(deadline);
        page.adopt();
        Ok(page)
    }

    /// Work on one page's connection with its dialog state up to date.
    fn with_page_state<T>(
        &self,
        page_id: &str,
        timeout: Duration,
        f: impl FnOnce(&mut Page) -> Result<T>,
    ) -> Result<T> {
        self.with_page_frames(page_id, timeout, |page, _| f(page))
    }

    fn with_page_frames<T>(
        &self,
        page_id: &str,
        timeout: Duration,
        f: impl FnOnce(&mut Page, Option<&[(String, FrameEntry)]>) -> Result<T>,
    ) -> Result<T> {
        let deadline = Instant::now() + timeout;
        if self.closed.load(Ordering::SeqCst) {
            return Err(error("CONTROL.SESSION_CLOSED", "browser session is closed"));
        }
        // Re-discover, so a browser restart or closed tab cannot reuse an old connection.
        let targets = Client::list_targets_until(self.port()?, deadline).map_err(cdp_error)?;
        let target = targets
            .iter()
            .find(|target| target.id == page_id)
            .ok_or_else(|| error("CONTROL.STALE_TARGET", "browser tab no longer exists"))?;
        // /json/list may briefly publish an empty URL across navigation. The
        // renderer's fresh main frame below is the authority in that case.
        if !target.url.is_empty() {
            self.access.check_document(&target.url)?;
        }
        let mut pages = self.pages.lock().unwrap();
        if self.closed.load(Ordering::SeqCst) {
            return Err(error("CONTROL.SESSION_CLOSED", "browser session is closed"));
        }
        pages.retain(|id, _| targets.iter().any(|target| target.id == *id));
        let page = self.page(&mut pages, target, deadline)?;
        let result = (|| {
            if let Some(dialog) = &page.dialog {
                self.access
                    .check_document(dialog["url"].as_str().unwrap_or_default())?;
                f(page, None)
            } else {
                let frames = self.verify_ready_frames(page)?;
                page.verified_access(page.main_frame.as_deref().unwrap())?;
                f(page, Some(&frames))
            }
        })();
        if self.closed.load(Ordering::SeqCst) {
            self.clear_context(&mut pages, Instant::now() + Duration::from_millis(100));
        }
        if let Some(page) = pages.get_mut(page_id) {
            page.sync_dialog();
            // A fresh connection on the next call recovers from a broken one,
            // but not while a dialog blocks the page: attaching would hang.
            if page.connection_failed || (result.is_err() && page.dialog.is_none()) {
                page.history.lock().unwrap().record("connection_discarded", json!({
                    "cached_requests_lost":page.network.entries.len(),
                    "evicted_requests":page.network.dropped,"dropped_events":page.network.dropped_events
                }));
                pages.remove(page_id);
            }
        }
        result
    }

    /// The current frame and every embedding document must be in the server
    /// grant. Re-read the frame tree rather than trusting a retained URL.
    fn locate(&self, page: &mut Page, frame_id: &str) -> Result<FrameEntry> {
        let frames = self.verify_ready_frames(page)?;
        page.verified_access(frame_id)?;
        frames
            .into_iter()
            .find(|(id, _)| id == frame_id)
            .map(|(_, entry)| entry)
            .ok_or_else(|| error("CONTROL.STALE_TARGET", "browser frame was detached"))
    }

    /// Operations that need a live document wait for the renderer to commit.
    fn verify_ready_frames(&self, page: &mut Page) -> Result<Vec<(String, FrameEntry)>> {
        // A freshly opened tab can take well over 200ms to publish its first
        // main-frame URL on a cold browser; never outlast the request itself.
        let mut until = Instant::now() + Duration::from_secs(2);
        if let Some(deadline) = page.client.deadline() {
            until = until.min(deadline);
        }
        let (frames, main) = loop {
            let frames = frame_map(page)?;
            if let Some(main) = ready_main_frame(&frames) {
                let main = main.to_owned();
                break (frames, main);
            }
            if Instant::now() >= until {
                // Waits poll through this; actions still stop and re-observe.
                return Err(error(
                    "CONTROL.STALE_TARGET",
                    "browser main document URL is not ready; observe again",
                )
                .with_detail("document_ready", json!(false)));
            }
            // The CDP client's original request deadline still bounds each
            // refresh. Never substitute the previously granted URL.
            std::thread::sleep(Duration::from_millis(5));
        };

        self.refresh_frame_access(page, &frames, &main);
        self.collect_network(page, &frames, &main);
        Ok(frames)
    }

    fn refresh_frame_access(&self, page: &mut Page, frames: &[(String, FrameEntry)], main: &str) {
        let retained: BTreeSet<_> = page
            .network
            .entries
            .iter()
            .filter_map(request_or_session_frame)
            .collect();
        page.frame_access.retain(|id, access| {
            if !matches!(access, FrameAccess::Denied(_)) && retained.contains(id.as_str()) {
                *access = FrameAccess::Detached;
                true
            } else {
                false
            }
        });
        for (id, _) in frames {
            let access = match self.check_frame_access(frames, id) {
                Ok(()) => FrameAccess::Granted,
                Err(denied) => FrameAccess::Denied(Box::new(denied)),
            };
            page.frame_access.insert(id.clone(), access);
        }
        let loaders: BTreeMap<_, _> = frames
            .iter()
            .map(|(id, entry)| {
                (
                    id.as_str(),
                    entry.frame["loaderId"].as_str().unwrap_or_default(),
                )
            })
            .collect();
        page.frame_documents = frames
            .iter()
            .filter(|(_, entry)| entry.main() || entry.parent.is_some())
            .map(|(id, entry)| {
                let parent = entry.parent.as_ref().map(|parent| {
                    let loader = loaders.get(parent.as_str()).copied().unwrap_or_default();
                    (parent.clone(), loader.to_owned())
                });
                (
                    id.clone(),
                    FrameDocument {
                        loader: loaders[id.as_str()].to_owned(),
                        parent,
                    },
                )
            })
            .collect();
        page.main_frame = Some(main.to_owned());
    }

    fn check_frame_access(&self, frames: &[(String, FrameEntry)], frame_id: &str) -> Result<()> {
        let mut id = frame_id;
        let mut seen = BTreeSet::new();
        loop {
            if !seen.insert(id) {
                return Err(error(
                    "CONTROL.STALE_TARGET",
                    "browser frame ancestry is cyclic",
                ));
            }
            let entry = frames
                .iter()
                .find(|(known, _)| known == id)
                .map(|(_, entry)| entry)
                .ok_or_else(|| {
                    error(
                        "CONTROL.STALE_TARGET",
                        "browser frame ancestry is incomplete",
                    )
                })?;
            self.access
                .check_document(entry.frame["url"].as_str().unwrap_or_default())
                .map_err(|error| {
                    error
                        .with_detail(
                            "frame_url_missing",
                            json!(entry.frame["url"].as_str().is_none_or(str::is_empty)),
                        )
                        .with_detail("main_frame", json!(entry.main()))
                })?;
            match entry.parent.as_deref() {
                Some(parent) => id = parent,
                None if entry.main() => return Ok(()),
                None => {
                    return Err(error(
                        "CONTROL.STALE_TARGET",
                        "browser frame has no verified main document",
                    ))
                }
            }
        }
    }

    fn collect_network(&self, page: &mut Page, frames: &[(String, FrameEntry)], main: &str) {
        // An attaching OOPIF can announce an empty target URL. Use the
        // renderer's current frame tree and verify every embedding document.
        let sessions = page
            .children
            .iter()
            .map(|(session, frame)| (session.as_str(), frame.as_str()));
        for (session, frame) in std::iter::once(("", main)).chain(sessions) {
            let session_id = (!session.is_empty()).then_some(session);
            if !frames.iter().any(|(id, entry)| {
                id == frame
                    && entry.session.as_deref() == session_id
                    && entry.frame["url"]
                        .as_str()
                        .is_some_and(|url| !url.is_empty())
            }) {
                continue;
            }
            let granted = matches!(page.frame_access.get(frame), Some(FrameAccess::Granted));
            let previous = page.network_sessions.get(session).copied();
            if previous == Some(granted) {
                continue;
            }
            if granted {
                match run(
                    &mut page.client,
                    session_id,
                    "Network.enable",
                    NETWORK_BUFFERS.clone(),
                ) {
                    Ok(_) => {
                        page.network_sessions.insert(session.to_owned(), true);
                    }
                    Err(error) if session_id.is_none() => {
                        page.history.lock().unwrap().record("frame_not_collected",
                            json!({"frame_id":frame,"reason":"Network.enable failed","code":error.code}));
                    }
                    Err(_) => {}
                }
            } else {
                page.network_sessions.insert(session.to_owned(), false);
                if previous == Some(true) {
                    let _ = page
                        .client
                        .session_command(session_id, "Network.disable", json!({}));
                }
                page.history.lock().unwrap().record("frame_not_collected",
                    json!({"frame_id":frame,"reason":"frame document or ancestor is outside the grant"}));
            }
        }
    }

    /// Run commands on the browser-level connection, opening it when needed.
    /// A failure drops it, so the next call reconnects to the current browser.
    fn with_browser<T>(
        &self,
        deadline: Instant,
        f: impl FnOnce(&mut Client) -> Result<T>,
    ) -> Result<T> {
        let port = self.port()?;
        let mut slot = self.browser.lock().unwrap();
        if slot.is_none() {
            let (mut client, instance) =
                Client::browser_with_identity_until(port, deadline).map_err(cdp_error)?;
            client.set_deadline(deadline);
            let headless = client
                .command("Browser.getBrowserCommandLine", json!({}))
                .ok()
                .is_some_and(|command_line| verified_headless(&command_line));
            let process = client
                .command("SystemInfo.getProcessInfo", json!({}))
                .ok()
                .and_then(|answer| browser_process(&answer));
            let mut known = self.input_identity.lock().unwrap();
            // Process arguments are immutable. A transient query failure on
            // reconnect cannot revoke already established isolation.
            let headless = headless
                || known
                    .as_ref()
                    .is_some_and(|old| old.instance == instance && old.headless);
            *known = Some(BrowserInput {
                instance,
                headless,
                process,
            });
            client.filter_events(&[DOWNLOAD_BEGIN, DOWNLOAD_PROGRESS], &[]);
            self.downloads.lock().unwrap().lost += 1;
            *slot = Some(client);
        }
        let client = slot.as_mut().unwrap();
        client.set_deadline(deadline);
        // Chromium drops the download setting whenever any browser-level
        // DevTools client detaches, so a launched browser gets it every time.
        self.downloads.lock().unwrap().configure(client);
        client.set_deadline(deadline);
        let result = f(client);
        self.downloads.lock().unwrap().track(client);
        if result.is_err() {
            *slot = None;
        }
        result
    }

    fn browser_input(&self, deadline: Instant) -> Result<BrowserInput> {
        // Confirm that the browser connection is alive before binding a new
        // observation to its identity (a debug port may have been reused).
        self.with_browser(deadline, |client| {
            command(client, "Browser.getVersion", json!({}))
        })?;
        self.input_identity.lock().unwrap().clone().ok_or_else(|| {
            error(
                "BROWSER.BAD_RESULT",
                "browser input identity is unavailable",
            )
        })
    }

    /// What the browser downloaded since this session first connected to it:
    /// each by guid, address, suggested name, state, bytes and saved path.
    pub fn downloads(&self, timeout: Duration) -> Result<Value> {
        self.with_browser(Instant::now() + timeout, |_| Ok(()))?;
        Ok(self.downloads.lock().unwrap().answer())
    }

    /// Which page opened each page, by target id, as the browser reports it.
    fn openers(&self, deadline: Instant) -> BTreeMap<String, (String, Option<String>)> {
        self.with_browser(deadline, |client| {
            command(client, "Target.getTargets", json!({}))
        })
        .map(|answer| {
            answer["targetInfos"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|info| {
                    Some((
                        info["targetId"].as_str()?.to_string(),
                        (
                            info["openerId"].as_str()?.to_string(),
                            info["openerFrameId"]
                                .as_str()
                                .filter(|_| info["canAccessOpener"] == true)
                                .map(str::to_owned),
                        ),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
    }

    /// Open, front or close a tab after the observed document was confirmed.
    /// The tab a link asked for, where the page left opening it to us.
    fn opened_behind(
        &self,
        page_id: &str,
        clicked: &Value,
        context: &crate::Context,
    ) -> Option<Result<Value>> {
        let url = clicked["open_behind"].as_str()?.to_owned();
        Some(context.remaining().and_then(|left| {
            self.tab(
                page_id,
                &Action::OpenTab { url },
                true,
                Instant::now() + left,
            )
        }))
    }

    fn tab(
        &self,
        page_id: &str,
        action: &Action,
        behind: bool,
        deadline: Instant,
    ) -> Result<Value> {
        let unknown = |e: AutomationError| e.with_effect("unknown");
        self.with_browser(deadline, |client| match action {
            Action::OpenTab { url } => {
                let mut params = json!({"url": url});
                if behind {
                    params["background"] = json!(true);
                }
                let created = command(client, "Target.createTarget", params).map_err(unknown)?;
                let id = created["targetId"].as_str().ok_or_else(|| {
                    error("BROWSER.BAD_RESULT", "the browser named no new page").with_effect("unknown")
                })?;
                Ok(json!({"submitted": true, "native_operation": "Target.createTarget", "page_id": id, "opener_page_id": page_id}))
            }
            Action::ActivatePage {} => {
                command(client, "Target.activateTarget", json!({"targetId": page_id}))
                    .map_err(unknown)?;
                Ok(json!({"submitted": true, "native_operation": "Target.activateTarget", "page_id": page_id}))
            }
            Action::ClosePage {} => {
                let closed = command(client, "Target.closeTarget", json!({"targetId": page_id}))
                    .map_err(unknown)?;
                // Chromium reports `success: false` when the page refused, e.g.
                // it no longer exists; older versions omit the field.
                if closed["success"] == false {
                    return Err(error("BROWSER.CLOSE_REFUSED", "the browser did not close the page")
                        .with_effect("unknown"));
                }
                Ok(json!({"submitted": true, "native_operation": "Target.closeTarget", "page_id": page_id}))
            }
            _ => unreachable!("only tab actions reach here"),
        })
    }

    fn clear_context(&self, pages: &mut BTreeMap<String, Page>, deadline: Instant) {
        if let Some((page, context)) = self.last_context.lock().unwrap().take() {
            // A page blocked by a dialog cannot evaluate; its world goes with the document.
            if let Some(page) = pages.get_mut(&page).filter(|page| page.dialog.is_none()) {
                page.client.set_deadline(deadline);
                let _ = eval(
                    &mut page.client,
                    &context,
                    "delete globalThis.__aadControlV1".into(),
                );
            }
        }
    }

    /// Observation resets discard the JS node map. Keep only DOM identities
    /// in Rust so a revealed field remains protected in the next observation,
    /// including after a CDP connection is replaced.
    fn restore_secrets(
        &self,
        client: &mut Client,
        context: &Ctx,
        page_id: &str,
        frame_id: &str,
        loader: &Value,
    ) -> Result<()> {
        let key = (page_id.into(), frame_id.into());
        let marked = self.secret_frames.lock().unwrap().get(&key).cloned();
        let Some(marked) = marked else {
            return Ok(());
        };
        if marked.loader != *loader {
            self.secret_frames.lock().unwrap().remove(&key);
            return Ok(());
        }
        for backend_node in marked.nodes {
            let resolved = match run(
                client,
                context.session.as_deref(),
                "DOM.resolveNode",
                json!({"backendNodeId":backend_node,"executionContextId":context.id}),
            ) {
                Ok(resolved) => resolved,
                // The renderer no longer owns this DOM identity. A different
                // element can never inherit the same backend node identity.
                Err(e) if e.message.contains("No node with given id found") => continue,
                Err(_) => {
                    return Err(error(
                        "CONTROL.ACTION_UNSUPPORTED",
                        "cannot confirm protected element identity",
                    ))
                }
            };
            let object = resolved["object"]["objectId"].as_str().ok_or_else(|| {
                error(
                    "CONTROL.ACTION_UNSUPPORTED",
                    "cannot confirm protected element identity",
                )
            })?;
            let marked = run(
                client,
                context.session.as_deref(),
                "Runtime.callFunctionOn",
                json!({"objectId":object,"functionDeclaration":"function(){return globalThis.__aadControlV1.mark_secret(this);}","returnByValue":true}),
            );
            let _ = run(
                client,
                context.session.as_deref(),
                "Runtime.releaseObject",
                json!({"objectId":object}),
            );
            if evaluated(marked?)? != true {
                return Err(error(
                    "CONTROL.ACTION_UNSUPPORTED",
                    "cannot confirm protected element identity",
                ));
            }
        }
        Ok(())
    }
}

fn cdp_error(e: aad_browser::cdp::CdpError) -> AutomationError {
    use aad_browser::cdp::CdpError;
    if matches!(e, CdpError::CommandTimeout | CdpError::TransportTimeout(_)) {
        return error("CONTROL.TIMEOUT", e.to_string());
    }
    if e.interrupted_by() == Some(DIALOG_OPENING) {
        return error(
            "CONTROL.DIALOG_OPEN",
            "a JavaScript dialog opened and blocks the page",
        );
    }
    let message = e.to_string();
    // The world or document went away under the command: navigation or
    // context churn. A fresh observation recovers.
    if [
        "Cannot find context with specified id",
        "Execution context was destroyed",
        "Inspected target navigated or closed",
        "Cannot find default execution context",
    ]
    .iter()
    .any(|text| message.contains(text))
    {
        return error("BROWSER.CONTEXT_LOST", message).with_retryable(true);
    }
    error("BROWSER.CDP_ERROR", message)
}
fn command(client: &mut Client, method: &str, params: Value) -> Result<Value> {
    client.command(method, params).map_err(cdp_error)
}
fn eval(client: &mut Client, context: &Ctx, expression: String) -> Result<Value> {
    let raw = run(
        client,
        context.session.as_deref(),
        "Runtime.evaluate",
        json!({"expression":expression,"contextId":context.id,"returnByValue":true,"awaitPromise":false}),
    )?;
    evaluated(raw)
}

fn evaluated(raw: Value) -> Result<Value> {
    if raw.get("exceptionDetails").is_some() {
        return Err(error(
            "CONTROL.STALE_TARGET",
            "browser execution context failed or was replaced",
        ));
    }
    raw.get("result")
        .and_then(|r| r.get("value"))
        .cloned()
        .ok_or_else(|| error("BROWSER.BAD_RESULT", "expression did not return a value"))
}
fn frames(tree: &Value) -> Vec<Value> {
    let mut result = Vec::new();
    let mut pending = vec![tree];
    while let Some(tree) = pending.pop() {
        result.push(tree["frame"].clone());
        if result.len() >= 4096 {
            break;
        }
        if let Some(children) = tree["childFrames"].as_array() {
            let remaining = 4096usize.saturating_sub(result.len() + pending.len());
            pending.extend(children.iter().rev().take(remaining));
        }
    }
    result
}
/// The frame as the session running it reports it now.
fn current_frame(client: &mut Client, session: Option<&str>, frame_id: &str) -> Result<Value> {
    frames(&run(client, session, "Page.getFrameTree", json!({}))?["frameTree"])
        .into_iter()
        .find(|frame| frame["id"] == frame_id)
        .ok_or_else(|| error("CONTROL.STALE_TARGET", "browser frame was detached"))
}

/// A command on the page's own session (`None`) or an out-of-process frame's.
fn run(client: &mut Client, session: Option<&str>, method: &str, params: Value) -> Result<Value> {
    client
        .session_command(session, method, params)
        .map_err(cdp_error)
}

/// An isolated world: the CDP session whose renderer runs the frame, and the
/// world's execution context there.
#[derive(Clone)]
struct Ctx<'a> {
    session: Option<String>,
    id: i64,
    input: Option<InputAccess>,
    action: Option<&'a crate::Context>,
}

impl<'a> Ctx<'a> {
    fn new(session: Option<String>, id: i64) -> Self {
        Self {
            session,
            id,
            input: None,
            action: None,
        }
    }

    fn check_input(&self, client: &mut Client) -> Result<()> {
        input_boundary(self.action, || {
            if let Some(input) = &self.input {
                input.check(client)?;
            }
            Ok(())
        })
    }

    fn commit_input(&self, client: &mut Client) -> Result<()> {
        self.check_input(client)?;
        if let Some(action) = self.action {
            action.commit()?;
        }
        Ok(())
    }
}

/// A fresh CDP query may outlast the caller's cancellation/deadline. Reject
/// both before starting it and after it returns, including before scrolling.
fn input_boundary(
    action: Option<&crate::Context>,
    verify: impl FnOnce() -> Result<()>,
) -> Result<()> {
    if let Some(action) = action {
        action.remaining()?;
    }
    verify()?;
    if let Some(action) = action {
        action.remaining()?;
    }
    Ok(())
}

/// A held input belongs to the observed document and all of its embedding
/// documents. Same-document URL changes do not replace the loader, and file
/// grants can cease to resolve, so retaining only loader ids is insufficient.
#[derive(Clone, Debug)]
struct InputAccess {
    access: crate::browser_access::BrowserAccess,
    chain: Vec<(String, FrameEntry)>,
}

impl InputAccess {
    fn new(
        access: crate::browser_access::BrowserAccess,
        frames: &[(String, FrameEntry)],
        frame_id: &str,
    ) -> Result<Self> {
        let mut chain = Vec::new();
        let mut id = frame_id;
        let mut seen = BTreeSet::new();
        loop {
            if !seen.insert(id) {
                return Err(error(
                    "CONTROL.STALE_TARGET",
                    "browser input ancestry is cyclic",
                ));
            }
            let entry = frames
                .iter()
                .find(|(known, _)| known == id)
                .map(|(_, entry)| entry)
                .ok_or_else(|| {
                    error(
                        "CONTROL.STALE_TARGET",
                        "browser input ancestry is incomplete",
                    )
                })?;
            access.check_document(entry.frame["url"].as_str().unwrap_or_default())?;
            chain.push((id.to_string(), entry.clone()));
            match entry.parent.as_deref() {
                Some(parent) => id = parent,
                None if entry.main() => return Ok(Self { access, chain }),
                None => {
                    return Err(error(
                        "CONTROL.STALE_TARGET",
                        "browser input has no verified main document",
                    ))
                }
            }
        }
    }

    fn check(&self, client: &mut Client) -> Result<()> {
        let mut current = Vec::new();
        let tree = run(client, None, "Page.getFrameTree", json!({}))?;
        tree_entries(&tree["frameTree"], None, &mut current);
        let mut seen = BTreeSet::new();
        // Enclosing renderer trees can carry placeholders for deeper remote
        // frames. Merge outer to inner so each frame's own renderer wins.
        for session in self
            .chain
            .iter()
            .rev()
            .filter_map(|(_, entry)| entry.session.as_deref())
        {
            if !seen.insert(session) {
                continue;
            }
            let tree = run(client, Some(session), "Page.getFrameTree", json!({}))?;
            let mut own = Vec::new();
            tree_entries(&tree["frameTree"], Some(session), &mut own);
            merge_frames(&mut current, own);
        }
        self.validate(&current)
    }

    fn validate(&self, frames: &[(String, FrameEntry)]) -> Result<()> {
        for (id, observed) in &self.chain {
            let now = frames
                .iter()
                .find(|(known, _)| known == id)
                .map(|(_, entry)| entry)
                .ok_or_else(|| error("CONTROL.STALE_TARGET", "browser input frame was detached"))?;
            // Report a revoked grant even when navigation also replaced the
            // loader. Cleanup is allowed, ordinary input must stop.
            self.access
                .check_document(now.frame["url"].as_str().unwrap_or_default())?;
            if now.session != observed.session
                || now.parent != observed.parent
                || now.frame["loaderId"] != observed.frame["loaderId"]
            {
                return Err(error(
                    "CONTROL.STALE_TARGET",
                    "browser input document or ancestry changed",
                ));
            }
        }
        Ok(())
    }
}

/// Where a frame lives: the CDP session that runs it (`None`: the page's
/// own renderer), its frame record, its parent, and whether it is the root of
/// that session -- an out-of-process frame, or the main frame.
#[derive(Clone, Debug)]
struct FrameEntry {
    session: Option<String>,
    frame: Value,
    parent: Option<String>,
    root: bool,
}

impl FrameEntry {
    fn main(&self) -> bool {
        self.session.is_none() && self.parent.is_none()
    }
}

fn ready_main_frame(frames: &[(String, FrameEntry)]) -> Option<&str> {
    frames
        .iter()
        .find(|(_, entry)| {
            entry.main()
                && entry.frame["url"]
                    .as_str()
                    .is_some_and(|url| !url.is_empty())
        })
        .map(|(id, _)| id.as_str())
}

fn tree_entries(tree: &Value, session: Option<&str>, out: &mut Vec<(String, FrameEntry)>) {
    let mut pending = vec![(tree, None::<String>, true)];
    while let Some((tree, parent, root)) = pending.pop() {
        let Some(id) = tree["frame"]["id"].as_str().map(str::to_string) else {
            continue;
        };
        if out.len() >= 4096 {
            break;
        }
        let parent = parent.or_else(|| tree["frame"]["parentId"].as_str().map(str::to_string));
        for child in tree["childFrames"].as_array().into_iter().flatten().rev() {
            pending.push((child, Some(id.clone()), false));
        }
        out.push((
            id,
            FrameEntry {
                session: session.map(str::to_string),
                frame: tree["frame"].clone(),
                parent,
                root,
            },
        ));
    }
}

/// Every frame of a page, in tree order, each with the session that runs it.
/// A frame an out-of-process session runs is taken from that session, keeping
/// the parent the page's own tree knows it by.
fn frame_map(page: &mut Page) -> Result<Vec<(String, FrameEntry)>> {
    let mut all = Vec::new();
    let tree = run(&mut page.client, None, "Page.getFrameTree", json!({}))?;
    tree_entries(&tree["frameTree"], None, &mut all);
    let sessions: Vec<String> = page.children.keys().cloned().collect();
    for session in sessions {
        // A frame that is going away answers with an error; its detach event follows.
        let Ok(tree) = run(
            &mut page.client,
            Some(&session),
            "Page.getFrameTree",
            json!({}),
        ) else {
            continue;
        };
        let mut own = Vec::new();
        tree_entries(&tree["frameTree"], Some(&session), &mut own);
        merge_frames(&mut all, own);
    }
    Ok(all)
}

/// Fold an out-of-process session's frames into the page's: the session
/// runs them, so its records win, keeping the parent the page knew.
fn merge_frames(all: &mut Vec<(String, FrameEntry)>, own: Vec<(String, FrameEntry)>) {
    for (id, mut entry) in own {
        match all.iter_mut().find(|(known, _)| *known == id) {
            Some((_, existing)) => {
                if entry.parent.is_none() {
                    entry.parent = existing.parent.take();
                }
                *existing = entry;
            }
            None => all.push((id, entry)),
        }
    }
}

/// Captures larger than this keep their heuristic roles and names: the
/// browser's accessibility tree is asked once per node.
const MAX_ACCESSIBLE_NODES: usize = 2_000;
/// Accessibility queries sent before their replies are awaited.
const AX_PIPELINE: usize = 100;

/// Discover private shadow root identities without exporting their descendants
/// or inspecting value attributes. Inspection is bounded and fails closed.
fn closed_root_ids(tree: &Value) -> Result<Vec<i64>> {
    let mut roots = Vec::new();
    let mut stack = vec![tree];
    let mut scanned = 0;
    while let Some(node) = stack.pop() {
        scanned += 1;
        if scanned > 20_000 {
            return Err(error(
                "CONTROL.ACTION_UNSUPPORTED",
                "cannot confirm protected closed-shadow content within the inspection budget",
            ));
        }
        if node["shadowRootType"] == "closed" {
            roots.push(node["backendNodeId"].as_i64().ok_or_else(|| {
                error("BROWSER.BAD_RESULT", "closed shadow root has no identity")
            })?);
        }
        for field in ["children", "shadowRoots"] {
            if let Some(children) = node[field].as_array() {
                stack.extend(children);
            }
        }
    }
    Ok(roots)
}

fn refresh_closed_roots(
    client: &mut Client,
    context: &Ctx,
    observed: Option<&Value>,
    reset: bool,
) -> Result<()> {
    let session = context.session.as_deref();
    const GROUP: &str = "aad-control-private-shadow-roots";
    if reset {
        eval(
            client,
            context,
            "globalThis.__aadControlV1.reset_closed_roots()".into(),
        )?;
    }
    let result = (|| -> Result<()> {
        let expression = observed
            .map(|args| format!("globalThis.__aadControlV1.scope_element({args})"))
            .unwrap_or_else(|| "document.documentElement".into());
        let body = run(
            client,
            session,
            "Runtime.evaluate",
            json!({"expression":expression,"contextId":context.id,"objectGroup":GROUP}),
        )?;
        let object = body["result"]["objectId"].as_str().ok_or_else(|| {
            if observed.is_some() {
                error("CONTROL.STALE_TARGET", "observed element no longer exists")
            } else {
                error("BROWSER.BAD_RESULT", "frame has no document root")
            }
        })?;
        let described = run(
            client,
            session,
            "DOM.describeNode",
            json!({"objectId":object,"depth":-1,"pierce":true}),
        )?;
        for id in closed_root_ids(&described["node"])? {
            let root = run(
                client,
                session,
                "DOM.resolveNode",
                json!({"backendNodeId":id,"executionContextId":context.id,"objectGroup":GROUP}),
            )?;
            let object = root["object"]["objectId"]
                .as_str()
                .ok_or_else(|| error("BROWSER.BAD_RESULT", "closed shadow root disappeared"))?;
            let registered = run(
                client,
                session,
                "Runtime.callFunctionOn",
                json!({"objectId":object,"functionDeclaration":"function(){return globalThis.__aadControlV1.mark_closed_root(this);}","returnByValue":true}),
            )?;
            if evaluated(registered)? != true {
                return Err(error(
                    "CONTROL.ACTION_UNSUPPORTED",
                    "cannot confirm protected closed-shadow content",
                ));
            }
        }
        eval(
            client,
            context,
            "globalThis.__aadControlV1.record_closed_protection()".into(),
        )?;
        Ok(())
    })();
    let _ = run(
        client,
        session,
        "Runtime.releaseObjectGroup",
        json!({"objectGroup":GROUP}),
    );
    result
}

/// Roles and names as the browser's accessibility tree has them, for each
/// observed element. An element the tree ignores, an internal role
/// (`StaticText`, `LabelText`, ...) or an empty name keeps the heuristic
/// value; the page body stays `document`, where page actions live.
fn accessibility(client: &mut Client, context: &Ctx, nodes: &mut [Value]) -> Result<Value> {
    let started = Instant::now();
    if nodes.len() > MAX_ACCESSIBLE_NODES {
        return Ok(json!({"applied": false, "reason": "too many nodes", "nodes": nodes.len()}));
    }
    let session = context.session.as_deref();
    const GROUP: &str = "aad-control-accessibility";
    let list = run(
        client,
        session,
        "Runtime.evaluate",
        json!({"expression": "globalThis.__aadControlV1.elements()", "contextId": context.id,
            "returnByValue": false, "objectGroup": GROUP}),
    )?;
    let result = (|| -> Result<usize> {
        let array = list["result"]["objectId"]
            .as_str()
            .ok_or_else(|| error("BROWSER.BAD_RESULT", "no element list"))?;
        let properties = run(
            client,
            session,
            "Runtime.getProperties",
            json!({"objectId": array, "ownProperties": true}),
        )?;
        let elements: Vec<(usize, String)> = properties["result"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|property| {
                Some((
                    property["name"].as_str()?.parse::<usize>().ok()?,
                    property["value"]["objectId"].as_str()?.to_string(),
                ))
            })
            .filter(|(index, _)| *index < nodes.len())
            .collect();
        let mut applied = 0;
        // One element per call, many calls in flight: the round trips, not
        // the browser's work, dominate a sequential pass.
        for chunk in elements.chunks(AX_PIPELINE) {
            // Each element's backend id with its tree node: for an element the
            // tree leaves out, the browser may answer with another node.
            let calls: Vec<(&str, Value)> = chunk
                .iter()
                .flat_map(|(_, object)| {
                    [
                        ("DOM.describeNode", json!({"objectId": object})),
                        (
                            "Accessibility.getPartialAXTree",
                            json!({"objectId": object, "fetchRelatives": false}),
                        ),
                    ]
                })
                .collect();
            let replies = client.session_pipeline(session, &calls);
            for ((index, _), pair) in chunk.iter().zip(replies.chunks(2)) {
                let (Ok(described), Ok(tree)) = (&pair[0], &pair[1]) else {
                    continue;
                };
                let backend = &described["node"]["backendNodeId"];
                let Some(ax) = tree["nodes"].as_array().and_then(|nodes| {
                    nodes
                        .iter()
                        .find(|n| !backend.is_null() && n["backendDOMNodeId"] == *backend)
                }) else {
                    continue;
                };
                if apply_accessibility(&mut nodes[*index], ax) {
                    applied += 1;
                }
            }
        }
        Ok(applied)
    })();
    let _ = run(
        client,
        session,
        "Runtime.releaseObjectGroup",
        json!({"objectGroup": GROUP}),
    );
    Ok(
        json!({"applied": true, "nodes": nodes.len(), "from_tree": result?,
        "ms": started.elapsed().as_millis() as u64}),
    )
}

/// Take the accessibility tree's role and name where it has meaningful ones.
fn apply_accessibility(node: &mut Value, ax: &Value) -> bool {
    if ax["ignored"] == true || node["role"] == "document" {
        return false;
    }
    let mut changed = false;
    if let Some(role) = ax["role"]["value"].as_str().filter(|role| {
        role.chars().next().is_some_and(|c| c.is_ascii_lowercase()) && *role != "none"
    }) {
        changed |= node["role"] != role;
        node["role"] = json!(role);
    }
    if let Some(name) = ax["name"]["value"]
        .as_str()
        .map(str::trim)
        // A revealed password changed to a submit/button input can acquire an
        // AX name derived from its value. Keep its explicit DOM label instead.
        .filter(|name| !name.is_empty() && node["states"]["protected"] != true)
    {
        let name: String = name.chars().take(256).collect();
        changed |= node["name"] != name.as_str();
        node["name"] = json!(name);
    }
    changed
}

/// Name every landmark's region -- its name, else its role, numbered when
/// repeated -- and give each node the region it sits in (null outside any).
fn regions(nodes: &mut [Value]) {
    let mut labels: BTreeMap<String, String> = BTreeMap::new();
    let mut used: BTreeMap<String, usize> = BTreeMap::new();
    for node in nodes.iter_mut() {
        if node["landmark"] != true {
            continue;
        }
        let base = node["name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .or_else(|| node["role"].as_str())
            .unwrap_or("region")
            .to_string();
        let count = used.entry(base.clone()).or_default();
        *count += 1;
        let label = if *count == 1 {
            base
        } else {
            format!("{base} ({count})")
        };
        node["landmark"] = json!(label);
        labels.insert(node["node_id"].as_str().unwrap_or_default().into(), label);
    }
    let parents: BTreeMap<String, Option<String>> = nodes
        .iter()
        .map(|n| {
            (
                n["node_id"].as_str().unwrap_or_default().to_string(),
                n["parent"].as_str().map(str::to_string),
            )
        })
        .collect();
    for node in nodes.iter_mut() {
        let mut at = node["parent"].as_str().map(str::to_string);
        let mut region = Value::Null;
        for _ in 0..parents.len() {
            let Some(id) = at else { break };
            if let Some(label) = labels.get(&id) {
                region = json!(label);
                break;
            }
            at = parents.get(&id).cloned().flatten();
        }
        node["region"] = region;
    }
}

/// Resolve a locator in a browser capture: role, name, node_id, value and
/// states, `match: contains` (case-insensitive, for name and value), `within`
/// a container another locator names (an overview's region name works as its
/// `name`), and `nth` counted top to bottom, then left to right.
pub(crate) fn browser_find(
    snapshot: &Value,
    locator: &crate::Locator,
    expect: crate::Expect,
) -> Result<Value> {
    let nodes = snapshot["nodes"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let candidates = matching(nodes, locator, 0)?;
    let order: Vec<&str> = snapshot["order"]
        .as_array()
        .map(|o| o.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut candidates = candidates;
    candidates.sort_by_key(|n| {
        let id = n["node_id"].as_str().unwrap_or_default();
        order.iter().position(|o| *o == id).unwrap_or(usize::MAX)
    });
    let total = candidates.len();
    if let Some(nth) = &locator.nth {
        let index = match nth {
            Value::String(word) if word == "first" => Some(0),
            Value::String(word) if word == "last" => total.checked_sub(1),
            Value::Number(n) => match n.as_u64() {
                Some(0) | None => {
                    return Err(error(
                        "CONTROL.INVALID_REQUEST",
                        "nth counts from 1, or is \"first\" or \"last\"",
                    ))
                }
                Some(n) => Some(n as usize - 1).filter(|i| *i < total),
            },
            _ => {
                return Err(error(
                    "CONTROL.INVALID_REQUEST",
                    "nth is a positive number, \"first\" or \"last\"",
                ))
            }
        };
        candidates = index.map(|i| vec![candidates[i]]).unwrap_or_default();
    }
    match candidates.as_slice() {
        [] if expect == crate::Expect::Optional => Ok(json!({"found": false})),
        [] => Err(error(
            "CONTROL.NOT_FOUND",
            "find must resolve exactly one observed node",
        )
        .with_retryable(true)),
        [only] => Ok(json!({"found": true, "node_id": only["node_id"], "match_count": total})),
        many => Err(error(
            "CONTROL.AMBIGUOUS",
            format!("the locator matched {} observed nodes", many.len()),
        )
        .with_detail("match_count", json!(many.len()))
        .with_detail(
            "candidates",
            json!(many
                .iter()
                .take(10)
                .map(
                    |n| json!({"node_id": n["node_id"], "role": n["role"], "name": n["name"],
                    "region": n["region"]})
                )
                .collect::<Vec<_>>()),
        )),
    }
}

fn matching<'a>(
    nodes: &'a [Value],
    locator: &crate::Locator,
    depth: usize,
) -> Result<Vec<&'a Value>> {
    let unsupported: Vec<&str> = [
        ("automation_id", locator.automation_id.is_some()),
        ("class_name", locator.class_name.is_some()),
        ("framework_id", locator.framework_id.is_some()),
        ("near", locator.near.is_some()),
    ]
    .iter()
    .filter(|(_, present)| *present)
    .map(|(name, _)| *name)
    .collect();
    if !unsupported.is_empty() {
        return Err(error(
            "CONTROL.LOCATOR_UNSUPPORTED",
            format!(
                "browser pages do not match {}; use role, name, value, states, match, within or nth",
                unsupported.join(", ")
            ),
        ));
    }
    if depth > 4 {
        return Err(error(
            "CONTROL.INVALID_REQUEST",
            "within is nested too deeply",
        ));
    }
    let contains = match locator.match_mode.as_deref() {
        None | Some("exact") => false,
        Some("contains") => true,
        Some(_) => {
            return Err(error(
                "CONTROL.INVALID_REQUEST",
                "match is exact or contains",
            ))
        }
    };
    let text = |expected: &str, actual: &Value| {
        actual.as_str().is_some_and(|actual| {
            if contains {
                actual.to_lowercase().contains(&expected.to_lowercase())
            } else {
                actual == expected
            }
        })
    };
    let states = match &locator.states {
        None => serde_json::Map::new(),
        Some(Value::Object(states)) => states.clone(),
        Some(_) => {
            return Err(error(
                "CONTROL.INVALID_REQUEST",
                "states is an object of state names and values",
            ))
        }
    };
    let container = match &locator.within {
        None => None,
        Some(within) => {
            let within: crate::Locator = serde_json::from_value(within.clone()).map_err(|e| {
                error(
                    "CONTROL.INVALID_REQUEST",
                    format!("within is a locator: {e}"),
                )
            })?;
            let found = browser_find_in(nodes, &within, depth + 1)?;
            Some(found)
        }
    };
    let parents: BTreeMap<&str, &str> = nodes
        .iter()
        .filter_map(|n| Some((n["node_id"].as_str()?, n["parent"].as_str()?)))
        .collect();
    let inside = |node: &Value, container: &str| {
        let mut at = node["parent"].as_str();
        for _ in 0..nodes.len() {
            match at {
                Some(id) if id == container => return true,
                Some(id) => at = parents.get(id).copied(),
                None => return false,
            }
        }
        false
    };
    Ok(nodes
        .iter()
        .filter(|n| {
            locator.role.as_ref().is_none_or(|v| n["role"] == *v)
                && locator.name.as_ref().is_none_or(|v| text(v, &n["name"]))
                && locator.node_id.as_ref().is_none_or(|v| n["node_id"] == *v)
                && locator.value.as_ref().is_none_or(|v| text(v, &n["value"]))
                && states.iter().all(|(key, value)| n["states"][key] == *value)
                && container.as_deref().is_none_or(|c| inside(n, c))
        })
        .collect())
}

/// The one container a `within` names.
fn browser_find_in(nodes: &[Value], locator: &crate::Locator, depth: usize) -> Result<String> {
    let found = matching(nodes, locator, depth)?;
    match found.as_slice() {
        [only] => Ok(only["node_id"].as_str().unwrap_or_default().to_string()),
        [] => Err(error(
            "CONTROL.NOT_FOUND",
            "the container `within` names is not in this observation",
        )
        .with_retryable(true)),
        many => Err(error(
            "CONTROL.AMBIGUOUS",
            format!("`within` matched {} containers; name one", many.len()),
        )
        .with_detail("match_count", json!(many.len()))),
    }
}

/// What a browser-level hit test must find at one step out of a frame.
#[derive(Clone, Debug)]
enum Expect {
    /// A node of this frame: no same-process frame or element covers it.
    Frame(String),
    /// The element that hosts the out-of-process frame below, or that frame:
    /// hit-testing in the parent renderer reports the remote frame's node.
    Owner(i64, String),
}

/// One step from a frame towards the main frame: the frame owner element in
/// the session that holds it, and what hit-testing there must find.
#[derive(Clone, Debug)]
struct Level {
    session: Option<String>,
    owner: i64,
    expect: Expect,
}

/// How a point in a frame's viewport reaches the page. Trusted input goes to
/// the page's own session in its main-frame coordinates; the browser routes
/// it into same-process and out-of-process frames alike.
#[derive(Clone, Debug, Default)]
struct Route {
    levels: Vec<Level>,
}

impl Route {
    /// The owner elements between `frame_id` and the main frame, scrolled
    /// into view from the outermost in.
    fn to(page: &mut Page, frame_id: &str, context: &Ctx) -> Result<Self> {
        let map = frame_map(page)?;
        let entry = |id: &str| {
            map.iter()
                .find(|(known, _)| known == id)
                .map(|(_, entry)| entry.clone())
                .ok_or_else(|| error("CONTROL.STALE_TARGET", "browser frame was detached"))
        };
        let owner = |client: &mut Client, session: Option<&str>, frame: &str| -> Result<i64> {
            run(
                client,
                session,
                "DOM.getFrameOwner",
                json!({"frameId": frame}),
            )?["backendNodeId"]
                .as_i64()
                .ok_or_else(|| error("BROWSER.BAD_RESULT", "frame owner has no node"))
        };
        let mut levels = Vec::new();
        let mut current = entry(frame_id)?;
        if !current.root {
            let session = current.session.clone();
            levels.push(Level {
                owner: owner(&mut page.client, session.as_deref(), frame_id)?,
                session,
                expect: Expect::Frame(frame_id.to_string()),
            });
        }
        while let Some(session) = current.session.clone() {
            if levels.len() >= 16 {
                return Err(error(
                    "CONTROL.ACTION_UNSUPPORTED",
                    "the frame is nested too deeply for trusted input",
                ));
            }
            let root = page
                .children
                .get(&session)
                .cloned()
                .ok_or_else(|| error("CONTROL.STALE_TARGET", "browser frame was detached"))?;
            let parent = entry(&root)?
                .parent
                .ok_or_else(|| error("BROWSER.BAD_RESULT", "out-of-process frame has no parent"))?;
            current = entry(&parent)?;
            let id = owner(&mut page.client, current.session.as_deref(), &root)?;
            levels.push(Level {
                session: current.session.clone(),
                owner: id,
                expect: Expect::Owner(id, root.clone()),
            });
        }
        for level in levels.iter().rev() {
            context.commit_input(&mut page.client)?;
            run(
                &mut page.client,
                level.session.as_deref(),
                "DOM.scrollIntoViewIfNeeded",
                json!({"backendNodeId": level.owner}),
            )?;
        }
        Ok(Self { levels })
    }

    /// The frame point in main-frame coordinates, after hit-testing every step
    /// out: an element or frame laid over the way in makes it `CONTROL.OCCLUDED`.
    fn page_point(&self, client: &mut Client, point: (f64, f64)) -> Result<(f64, f64)> {
        let (mut x, mut y) = point;
        for level in &self.levels {
            let model = run(
                client,
                level.session.as_deref(),
                "DOM.getBoxModel",
                json!({"backendNodeId": level.owner}),
            )?;
            let content = &model["model"]["content"];
            let (Some(left), Some(top)) = (content[0].as_f64(), content[1].as_f64()) else {
                return Err(error("CONTROL.OCCLUDED", "the frame is not laid out"));
            };
            x += left;
            y += top;
            // Box models are in viewport coordinates; hit-testing takes document
            // coordinates, so the scroll offset of that renderer's root is added.
            let metrics = run(
                client,
                level.session.as_deref(),
                "Page.getLayoutMetrics",
                json!({}),
            )?;
            let scrolled = &metrics["cssLayoutViewport"];
            let (sx, sy) = (
                scrolled["pageX"].as_f64().unwrap_or_default(),
                scrolled["pageY"].as_f64().unwrap_or_default(),
            );
            let hit = run(
                client,
                level.session.as_deref(),
                "DOM.getNodeForLocation",
                json!({"x": (x + sx).round() as i64, "y": (y + sy).round() as i64,
                    "includeUserAgentShadowDOM": false, "ignorePointerEventsNone": false}),
            )
            .map_err(|_| error("CONTROL.OCCLUDED", "nothing of the frame is at that point"))?;
            let found = match &level.expect {
                Expect::Frame(frame) => hit["frameId"] == frame.as_str(),
                Expect::Owner(owner, frame) => {
                    hit["backendNodeId"].as_i64() == Some(*owner)
                        || hit["frameId"] == frame.as_str()
                }
            };
            if !found {
                return Err(error(
                    "CONTROL.OCCLUDED",
                    "something in an enclosing frame covers the element",
                ));
            }
        }
        Ok((x, y))
    }
}

impl Backend for BrowserBackend {
    fn connection(&self) -> Option<Value> {
        Some(match self.attached_port() {
            Some(port) => json!({"state": "configured", "browser_port": port}),
            None => json!({"state": "not_configured"}),
        })
    }
    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.port.store(0, Ordering::SeqCst);
        *self.request_gate.lock().unwrap() = Ok(GateParticipant::default());
        self.element_scopes.lock().unwrap().clear();
        self.release_downloads();
        if let Ok(mut pages) = self.pages.try_lock() {
            self.clear_context(&mut pages, Instant::now() + Duration::from_millis(100));
        }
    }
    fn capture(&self, snapshot: &Value, node: &Value, timeout: Duration) -> Result<Value> {
        self.capture_node(snapshot, node, timeout)
    }
    fn read_text(
        &self,
        snapshot: &Value,
        node: &Value,
        language: Option<&str>,
        timeout: Duration,
    ) -> Result<Value> {
        crate::pixel_text::read_capture(language, timeout, aad_ocr::TextLayout::Sparse, |left| {
            self.visible_canvas(snapshot, node, left)
                .map(|(_, shot)| shot)
        })
    }
    fn view(
        &self,
        snapshot: &Value,
        view: &crate::View,
        timeout: Duration,
    ) -> Result<Option<Value>> {
        if view.mode != crate::ViewMode::Text {
            // Outline and overview come from the capture's regions.
            return Ok(None);
        }
        if snapshot["metadata"]["dialog_id"].is_string() {
            return Err(error(
                "CONTROL.DIALOG_OPEN",
                "a JavaScript dialog blocks this page; its message is in the observation",
            ));
        }
        self.text(snapshot, view, timeout).map(Some)
    }
    fn table_content(
        &self,
        snapshot: &Value,
        table_id: &str,
        container_id: Option<&str>,
        timeout: Duration,
    ) -> Result<Value> {
        self.text_at(
            snapshot,
            json!(table_id),
            container_id,
            crate::MAX_OUTLINE_CHARACTERS,
            timeout,
        )
    }
    fn find(
        &self,
        snapshot: &Value,
        locator: &crate::Locator,
        expect: crate::Expect,
        timeout: Duration,
    ) -> Result<Option<Value>> {
        if snapshot["scope_id"].is_string() {
            let meta = &snapshot["metadata"];
            self.with_page_state(meta["page_id"].as_str().unwrap_or_default(), timeout, |page| {
                let entry = self.locate(page, meta["frame_id"].as_str().unwrap_or_default())?;
                let context = Ctx::new(entry.session.clone(), meta["context_id"].as_i64().unwrap_or_default());
                let args = json!({"document_token":snapshot["document_token"], "observation":snapshot["snapshot_id"]});
                checked(eval(&mut page.client, &context, format!("globalThis.__aadControlV1.validate_scope({args})"))?)
            })?;
        }
        browser_find(snapshot, locator, expect).map(Some)
    }
    fn storage(&self, selector: &Value, timeout: Duration, values: bool) -> Result<Value> {
        self.read_storage(selector, timeout, values)
    }
    fn network(
        &self,
        selector: &Value,
        allowed_frames: Option<&BTreeSet<String>>,
        limit: usize,
        bodies: bool,
        timeout: Duration,
    ) -> Result<Value> {
        self.read_network(selector, allowed_frames, limit, bodies, timeout)
    }
    fn reads(&self) -> Vec<String> {
        let mut reads = vec!["capture".into(), "read_canvas_objects".into()];
        if crate::pixel_text::tesseract().is_ok() {
            reads.push("read_text".into());
        }
        reads
    }
    fn lease_keys(&self, snapshot: &Value) -> Result<Vec<String>> {
        browser_input_keys(snapshot)
    }
    fn background(
        &self,
        snapshot: &Value,
        node: &Value,
        action: &Action,
    ) -> std::result::Result<Channel, Reason> {
        // A browser without windows has nothing to disturb anyone with.
        if snapshot["metadata"]["headless_input"] == true {
            return Ok(Channel::Page);
        }
        in_background(node, action)
    }
    fn process_id(&self, _snapshot: &Value, _node: &Value) -> Option<u32> {
        self.input_identity.lock().unwrap().as_ref()?.process
    }
    fn name(&self) -> &str {
        PROVIDER
    }
    fn capabilities(&self) -> Vec<String> {
        [
            "focus",
            "click",
            "click_object",
            "fill",
            "type_text",
            "secret_input",
            "key",
            "scroll",
            "hover",
            "drag",
            "select",
            "check",
            "navigate",
            "back",
            "forward",
            "reload",
            "open_tab",
            "activate_page",
            "close_page",
            "accept",
            "dismiss",
            "upload",
            "choose_files",
            "emulate",
            "clear_site_data",
        ]
        .map(String::from)
        .to_vec()
    }
    fn resources(&self, timeout: Duration) -> Result<Vec<BackendResource>> {
        if self.port.load(Ordering::SeqCst) == 0 {
            return Ok(Vec::new());
        }
        let deadline = Instant::now() + timeout;
        let targets = Client::list_targets_until(self.port()?, deadline).map_err(cdp_error)?;
        // Best effort: without the browser connection pages are still listed,
        // just without who opened them.
        let openers = self.openers(deadline);
        let mut pages = self.pages.lock().unwrap();
        pages.retain(|id, _| targets.iter().any(|target| target.id == *id));
        let mut resources = Vec::new();
        for target in targets.iter().take(64) {
            let opener = openers.get(&target.id);
            if let Err(denied) = self.access.check_document(&target.url) {
                let selector = browser_selector(&target.id, &target.id);
                resources.push(BackendResource {
                    resource: Resource {
                        resource_id: resource_id(PROVIDER, &selector),
                        provider: PROVIDER.into(),
                        kind: "browser".into(),
                        name: target.title.clone(),
                        capabilities: Vec::new(),
                        metadata: json!({"page_id":target.id,"frame_id":target.id,
                            "main_frame":true,"url":target.url,
                            "access_error":{"code":denied.code,"message":denied.message}}),
                    },
                    selector,
                });
                continue;
            }
            // Listed, so a person can be told, but nothing is offered on it.
            let unresponsive = |frame_id: &str, stage: &str| {
                let selector = browser_selector(&target.id, frame_id);
                BackendResource {
                    resource: Resource {
                        resource_id: resource_id(PROVIDER, &selector),
                        provider: PROVIDER.into(),
                        kind: "browser".into(),
                        name: target.title.clone(),
                        capabilities: Vec::new(),
                        metadata: json!({"page_id": target.id, "frame_id": frame_id,
                            "url": target.url, "main_frame": true, "responsive": false,
                            "unresponsive_stage": stage,
                            "opener_page_id": opener.map(|pair| &pair.0)}),
                    },
                    selector,
                }
            };
            let page = match self.page(&mut pages, target, deadline) {
                Ok(page) => page,
                Err(e) if e.code == "BROWSER.PAGE_UNRESPONSIVE" => {
                    resources.push(unresponsive(&target.id, "attach"));
                    continue;
                }
                // A tab being closed is still listed for a moment after its
                // connection stops answering; it is gone, not a failure.
                Err(_) if self.closing(&target.id, deadline) => {
                    pages.remove(&target.id);
                    continue;
                }
                Err(e) => return Err(e),
            };
            // One page that cannot answer, such as another page of a renderer
            // that a dialog blocks, must not take the others' time.
            let patience = deadline.min(Instant::now() + RESPONSIVE);
            let map = if page.dialog.is_some() {
                None
            } else {
                page.client.set_deadline(patience);
                let map = frame_map(page);
                page.client.set_deadline(deadline);
                if map.is_err() {
                    page.sync_dialog();
                }
                match map {
                    Ok(map) => Some(map),
                    // The dialog opened while the frames were being asked for.
                    Err(_) if page.dialog.is_some() => None,
                    Err(_) if self.closing(&target.id, deadline) => {
                        pages.remove(&target.id);
                        continue;
                    }
                    Err(e) if e.code == "CONTROL.TIMEOUT" && Instant::now() < deadline => {
                        let frame = page.main_frame.as_deref().unwrap_or(&target.id);
                        resources.push(unresponsive(frame, "frame_tree"));
                        continue;
                    }
                    Err(e) => return Err(e),
                }
            };
            if let Some(dialog) = &page.dialog {
                // The renderer is blocked: list the page by its last known
                // main frame without asking it for its frames.
                let frame_id = page.main_frame.clone().unwrap_or_else(|| target.id.clone());
                let selector = browser_selector(&target.id, &frame_id);
                resources.push(BackendResource {
                    resource: Resource {
                        resource_id: resource_id(PROVIDER, &selector),
                        provider: PROVIDER.into(),
                        kind: "browser".into(),
                        name: target.title.clone(),
                        capabilities: vec!["accept".into(), "dismiss".into()],
                        metadata: json!({"page_id": target.id, "frame_id": frame_id, "url": target.url,
                            "main_frame": true, "opener_page_id": opener.map(|pair| &pair.0),
                            "dialog": {"type": dialog["type"], "message": dialog["message"]}}),
                    },
                    selector,
                });
                continue;
            }
            let map = map.expect("a page without a dialog listed its frames");
            let Some(main) = ready_main_frame(&map) else {
                let frame_id = map
                    .iter()
                    .find(|(_, entry)| entry.main())
                    .map_or(target.id.as_str(), |(id, _)| id.as_str());
                let selector = browser_selector(&target.id, frame_id);
                resources.push(BackendResource {
                    resource: Resource {
                        resource_id: resource_id(PROVIDER, &selector),
                        provider: PROVIDER.into(),
                        kind: "browser".into(),
                        name: target.title.clone(),
                        capabilities: Vec::new(),
                        metadata: json!({"page_id": target.id, "frame_id": frame_id, "url": "",
                            "main_frame": true, "document_ready": false,
                            "opener_page_id": opener.map(|pair| &pair.0)}),
                    },
                    selector,
                });
                continue;
            };
            self.refresh_frame_access(page, &map, main);
            self.collect_network(page, &map, main);
            for (id, entry) in map.into_iter().take(64) {
                let selector = browser_selector(&target.id, &id);
                let main = entry.main();
                let mut capabilities = self.capabilities();
                // Navigation and tabs address the page, not a frame.
                if !main {
                    capabilities.retain(|s| !main_frame_only(s));
                }
                let access_error = page
                    .verified_access(&id)
                    .err()
                    .map(|error| json!({"code":error.code,"message":error.message}));
                if access_error.is_some() {
                    capabilities.clear();
                }
                resources.push(BackendResource {
                    resource: Resource {
                        resource_id: resource_id(PROVIDER, &selector),
                        provider: PROVIDER.into(),
                        kind: "browser".into(),
                        name: target.title.clone(),
                        capabilities,
                        metadata: json!({"page_id": target.id, "frame_id": id,
                            "url": entry.frame["url"], "main_frame": main,
                            "access_error": access_error,
                            "parent_frame_id": entry.parent,
                            "out_of_process": entry.session.is_some(),
                            "opener_page_id": opener.map(|pair| &pair.0),
                            "opener_frame_id": opener.and_then(|pair| pair.1.as_ref()),
                            "page_list_complete":targets.len()<=64,
                            "click_semantics": "dom_activation; trusted cdp input on canvases or with button, count or fraction",
                            "fill_semantics": "dom_value_and_events",
                            "key_semantics": "cdp_input_to_the_focused_element",
                            "type_text_semantics": "cdp_insert_text_or_us_key_events",
                            "pointer_semantics": "cdp_input_in_page_coordinates_hit_tested_through_frames"}),
                    },
                    selector,
                });
            }
        }
        if self.closed.load(Ordering::SeqCst) {
            self.clear_context(&mut pages, Instant::now() + Duration::from_millis(100));
        }
        Ok(resources)
    }
    fn observe_target_scope(
        &self,
        snapshot: &Value,
        node: &Value,
        max_nodes: usize,
        timeout: Duration,
    ) -> Result<Value> {
        let deadline = Instant::now() + timeout;
        let meta = &snapshot["metadata"];
        let page_id = meta["page_id"].as_str().unwrap_or_default();
        let frame_id = meta["frame_id"].as_str().unwrap_or_default();
        let backend_node_id = self.with_page_state(page_id, timeout, |page| {
            if let Some(dialog) = &page.dialog {
                return Err(dialog_open(dialog));
            }
            let entry = self.locate(page, frame_id)?;
            if entry.frame["loaderId"] != meta["loader_id"] {
                return Err(error("CONTROL.STALE_TARGET", "browser document navigated"));
            }
            let context = Ctx::new(
                entry.session,
                meta["context_id"].as_i64().unwrap_or_default(),
            );
            let args = json!({"document_token":snapshot["document_token"],
                "observation":snapshot["snapshot_id"], "node_id":node["node_id"]});
            let element = run(
                &mut page.client,
                context.session.as_deref(),
                "Runtime.evaluate",
                json!({"expression":format!("globalThis.__aadControlV1.scope_element({args})"),
                    "contextId":context.id, "returnByValue":false}),
            )?;
            let object = element["result"]["objectId"]
                .as_str()
                .filter(|_| element["result"]["subtype"] == "node")
                .ok_or_else(|| {
                    error("CONTROL.STALE_TARGET", "scope root was replaced or changed")
                })?;
            let described = run(
                &mut page.client,
                context.session.as_deref(),
                "DOM.describeNode",
                json!({"objectId":object}),
            );
            let _ = run(
                &mut page.client,
                context.session.as_deref(),
                "Runtime.releaseObject",
                json!({"objectId":object}),
            );
            described?["node"]["backendNodeId"]
                .as_i64()
                .ok_or_else(|| error("BROWSER.BAD_RESULT", "scope root has no DOM identity"))
        })?;
        let token = format!("{ELEMENT_SCOPE_PREFIX}{}", uuid::Uuid::new_v4());
        {
            let mut scopes = self.element_scopes.lock().unwrap();
            scopes.push_back(ElementScope {
                token: token.clone(),
                page_id: page_id.into(),
                frame_id: frame_id.into(),
                loader_id: meta["loader_id"].clone(),
                backend_node_id,
            });
            while scopes.len() > MAX_ELEMENT_SCOPES {
                scopes.pop_front();
            }
        }
        self.observe_scope(
            &json!({"page_id":page_id, "frame_id":frame_id}),
            &token,
            max_nodes,
            deadline.saturating_duration_since(Instant::now()),
        )
    }
    fn observe_scope(
        &self,
        selector: &Value,
        scope: &str,
        max_nodes: usize,
        timeout: Duration,
    ) -> Result<Value> {
        let mut selector = selector.clone();
        selector["scope_id"] = json!(scope);
        if scope.starts_with(ELEMENT_SCOPE_PREFIX) {
            let bound = self
                .element_scopes
                .lock()
                .unwrap()
                .iter()
                .find(|known| known.token == scope)
                .cloned()
                .ok_or_else(|| {
                    error(
                        "CONTROL.STALE_TARGET",
                        "observed scope expired or is unknown",
                    )
                })?;
            if selector["page_id"] != bound.page_id || selector["frame_id"] != bound.frame_id {
                return Err(error(
                    "CONTROL.STALE_TARGET",
                    "scope belongs to another browser frame",
                ));
            }
            selector["scope_backend_node_id"] = json!(bound.backend_node_id);
            selector["scope_loader_id"] = bound.loader_id;
        }
        self.observe(&selector, max_nodes, timeout)
    }
    fn observe(&self, selector: &Value, max_nodes: usize, timeout: Duration) -> Result<Value> {
        let deadline = Instant::now() + timeout;
        let input = self.browser_input(deadline)?;
        self.clear_context(
            &mut self.pages.lock().unwrap(),
            deadline.min(Instant::now() + Duration::from_millis(100)),
        );
        let page_id = selector["page_id"].as_str().unwrap();
        let frame_id = selector["frame_id"].as_str().unwrap();
        let attempt = || {
            self.with_page_state(page_id,deadline.saturating_duration_since(Instant::now()),|page|{
            if let Some(dialog)=&page.dialog {
                let main=page.main_frame.as_deref().is_none_or(|main|main==frame_id);
                return Ok(dialog_snapshot(page_id,frame_id,main,dialog));
            }
            let entry=self.locate(page,frame_id)?;
            if selector["scope_backend_node_id"].is_i64() && entry.frame["loaderId"]!=selector["scope_loader_id"] {
                return Err(error("CONTROL.STALE_TARGET","scope document navigated"));
            }
            let frame=entry.frame.clone();
            let session=entry.session.clone();
            let client=&mut page.client;
            let context=run(client,session.as_deref(),"Page.createIsolatedWorld",json!({"frameId":frame_id,"worldName":self.world,"grantUniveralAccess":false}))?["executionContextId"].as_i64()
                .ok_or_else(||error("BROWSER.BAD_RESULT","frame did not provide an isolated context"))?;
            let context=Ctx::new(session.clone(),context);
            let nonce=serde_json::to_string(&uuid::Uuid::new_v4().to_string()).unwrap();
            eval(client,&context,include_str!("browser.js").replace("/*AAD_NAMING*/",aad_browser::cdp::NAMING).replace("NONCE",&nonce))?;
            self.restore_secrets(client,&context,page_id,frame_id,&frame["loaderId"])?;
            let observation=uuid::Uuid::new_v4().to_string();
            *self.last_context.lock().unwrap()=Some((page_id.into(),context.clone()));
            let mut result=if let Some(backend_node_id)=selector["scope_backend_node_id"].as_i64() {
                let resolved=run(client,session.as_deref(),"DOM.resolveNode",json!({"backendNodeId":backend_node_id,"executionContextId":context.id}))
                    .map_err(|e|error("CONTROL.STALE_TARGET","observed scope root is no longer available").with_cause(e))?;
                let object=resolved["object"]["objectId"].as_str()
                    .ok_or_else(||error("CONTROL.STALE_TARGET","observed scope root is no longer available"))?;
                let captured=run(client,session.as_deref(),"Runtime.callFunctionOn",json!({"objectId":object,
                    "functionDeclaration":"function(id,limit,scope){return globalThis.__aadControlV1.observe(id,limit,scope,this);}",
                    "arguments":[{"value":observation},{"value":max_nodes},{"value":selector["scope_id"]}],"returnByValue":true}));
                let _=run(client,session.as_deref(),"Runtime.releaseObject",json!({"objectId":object}));
                evaluated(captured?)?
            } else {
                eval(client,&context,format!("globalThis.__aadControlV1.observe({}, {}, {})",serde_json::to_string(&observation).unwrap(),max_nodes,selector["scope_id"]))?
            };
            if let Some(code) = result["error"].as_str() { return Err(error(code, "scope must identify one complete container in this frame")); }
            let scope_inspect=selector["scope_id"].is_string().then(||json!({"document_token":result["document_token"],"observation":observation,"node_id":result["nodes"][0]["node_id"]}));
            let shadow=match refresh_closed_roots(client,&context,scope_inspect.as_ref(),true) {
                Ok(())=>json!({"complete":true}),
                Err(e) if e.code=="CONTROL.ACTION_UNSUPPORTED"=>json!({"complete":false,"reason":e.message}),
                Err(e)=>return Err(e),
            };
            let surfaces=eval(client,&context,"globalThis.__aadControlV1.surface_state()".into())?;
            for (node,surface) in result["nodes"].as_array_mut().into_iter().flatten().zip(surfaces.as_array().into_iter().flatten()) {
                if node["node_id"]!=surface["node_id"] {return Err(error("BROWSER.BAD_RESULT","private inspection lost the observed node identity"));}
                node["actions"]=surface["actions"].clone();
                node["states"]["protected"]=surface["protected"].clone();
                if surface["protected"]==true {node["value"]=Value::Null;}
                if !surface["surface"].is_null() {node["surface"]=surface["surface"].clone();}
            }
            let main=entry.main();
            if !main {if let Some(nodes)=result["nodes"].as_array_mut(){for node in nodes {if let Some(actions)=node["actions"].as_array_mut(){actions.retain(|v|!v.as_str().is_some_and(main_frame_only));}}}}
            result["snapshot_id"]=json!(observation);
            // Roles and names as the browser's accessibility tree has them; a
            // failure there leaves the heuristic ones rather than failing the look.
            let mut nodes=result["nodes"].as_array().cloned().unwrap_or_default();
            let accessible=accessibility(client,&context,&mut nodes).unwrap_or_else(|e|json!({"applied":false,"reason":e.message}));
            regions(&mut nodes);
            result["nodes"]=json!(nodes);
            result["metadata"]=json!({"page_id":page_id,"frame_id":frame_id,"loader_id":frame["loaderId"],"context_id":context.id,"main_frame":main,"parent_frame_id":entry.parent,"out_of_process":session.is_some(),"accessibility":accessible,"closed_shadow_inspection":shadow});
            Ok(result)
        })
        };
        // An isolated world destroyed under the observation (navigation,
        // context churn) is created again once, within the deadline.
        let mut result = match attempt() {
            Err(e) if e.code == "BROWSER.CONTEXT_LOST" && Instant::now() < deadline => attempt(),
            other => other,
        }?;
        result["metadata"]["browser_instance_id"] = json!(input.instance);
        result["metadata"]["headless_input"] = json!(input.headless);
        Ok(result)
    }
    fn secret_input(
        &self,
        snapshot: &Value,
        node: &Value,
        text: &str,
        action_context: &crate::Context,
    ) -> Result<Value> {
        let perform = || -> Result<Value> {
            if text.chars().count() > 1024
                || text.chars().any(|ch| matches!(ch, '\0' | '\r' | '\n'))
                || node["states"]["protected"] != true
                || !node["actions"]
                    .as_array()
                    .is_some_and(|actions| actions.iter().any(|action| action == "secret_input"))
            {
                return Err(error(
                    "CONTROL.ACTION_UNSUPPORTED",
                    "secret input requires an editable password field and bounded single-line text",
                ));
            }
            let meta = &snapshot["metadata"];
            let input = self.browser_input(Instant::now() + action_context.remaining()?)?;
            if meta["browser_instance_id"] != input.instance {
                return Err(error(
                    "CONTROL.STALE_TARGET",
                    "browser input instance changed",
                ));
            }
            let page_id = meta["page_id"].as_str().unwrap_or_default();
            let frame_id = meta["frame_id"].as_str().unwrap_or_default();
            self.with_page_state(page_id,action_context.remaining()?,|page|{
                if let Some(dialog)=&page.dialog{return Err(dialog_open(dialog));}
                let entry=self.locate(page,frame_id)?;
                if entry.frame["loaderId"]!=meta["loader_id"] {return Err(error("CONTROL.STALE_TARGET","browser document navigated"));}
                let mut context=Ctx::new(entry.session,meta["context_id"].as_i64().unwrap_or_default());
                context.input=Some(InputAccess::new(self.access.clone(),&frame_map(page)?,frame_id)?);
                context.action=Some(action_context);
                let args=json!({"document_token":snapshot["document_token"],"observation":snapshot["snapshot_id"],"node_id":node["node_id"],"action":"secret_input"});
                let value=serde_json::to_string(text).map_err(|_|error("CONTROL.INVALID_REQUEST","invalid secret binding"))?;
                let element=run(&mut page.client,context.session.as_deref(),"Runtime.evaluate",json!({"expression":format!("globalThis.__aadControlV1.element({args})"),"contextId":context.id,"returnByValue":false}))?;
                let object=element["result"]["objectId"].as_str().filter(|_|element["result"]["subtype"]=="node")
                    .ok_or_else(||error("CONTROL.STALE_TARGET","password field no longer available"))?;
                let described=run(&mut page.client,context.session.as_deref(),"DOM.describeNode",json!({"objectId":object}));
                let _=run(&mut page.client,context.session.as_deref(),"Runtime.releaseObject",json!({"objectId":object}));
                let backend_node=described?["node"]["backendNodeId"].as_i64()
                    .ok_or_else(||error("BROWSER.BAD_RESULT","no password field identity"))?;
                {
                    let mut secrets=self.secret_frames.lock().unwrap();
                    let marked=secrets.entry((page_id.into(),frame_id.into())).or_insert_with(||SecretFrame{loader:entry.frame["loaderId"].clone(),nodes:BTreeSet::new()});
                    if marked.loader!=entry.frame["loaderId"] {
                        marked.loader=entry.frame["loaderId"].clone();
                        marked.nodes.clear();
                    }
                    marked.nodes.insert(backend_node);
                }
                context.check_input(&mut page.client)?;
                action_context.commit()?;
                checked(eval(&mut page.client,&context,format!("globalThis.__aadControlV1.secret_input({args},{value})")).map_err(|e|e.with_effect("unknown"))?)?;
                Ok(json!({"submitted":true,"redacted":true}))
            })
        };
        // CDP and page exceptions can carry arbitrary text. The dedicated
        // boundary never returns them, even to callers using Backend directly.
        perform().map_err(|failure| {
            error("CONTROL.SECRET_INPUT_FAILED", "secret input failed").with_effect(
                if failure.effect == "not_applied" {
                    "not_applied"
                } else {
                    "unknown"
                },
            )
        })
    }
    fn act(
        &self,
        snapshot: &Value,
        node: &Value,
        action: &Action,
        action_context: &crate::Context,
    ) -> Result<Value> {
        self.act_with_source(snapshot, node, action, action_context, None)
    }
}

impl BrowserBackend {
    pub(crate) fn act_with_source(
        &self,
        snapshot: &Value,
        node: &Value,
        action: &Action,
        action_context: &crate::Context,
        download_source: Option<&mut Option<export::DownloadSource>>,
    ) -> Result<Value> {
        let resolved_click;
        let object_guard;
        let (action, guard) = if let Action::ClickObject { query, options } = action {
            let options = crate::canvas_objects::Options {
                preview: false,
                ..options.clone()
            };
            (resolved_click, object_guard) =
                self.resolve_object_click(snapshot, node, &options, query, action_context)?;
            (&resolved_click, Some(&object_guard))
        } else {
            (action, None)
        };
        if let Action::Navigate { url } | Action::OpenTab { url } = action {
            self.access.navigation_url(url)?;
        }
        let meta = &snapshot["metadata"];
        let input = self.browser_input(Instant::now() + action_context.remaining()?)?;
        if meta["browser_instance_id"] != input.instance {
            return Err(error(
                "CONTROL.STALE_TARGET",
                "browser input instance changed; observe again",
            ));
        }
        if !node["actions"]
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v == action.name()))
        {
            return Err(error(
                "CONTROL.ACTION_UNSUPPORTED",
                "node does not support this browser operation",
            ));
        }
        let trusted = trusted_pointer(node, action);
        // A window nobody sees may be used like any other.
        let behind = action_context.in_background() && !input.headless;
        if self.downloads.lock().unwrap().launched {
            // A click may start a download: make sure it lands in the session directory.
            let _ = self.with_browser(Instant::now() + action_context.remaining()?, |_| Ok(()));
        }
        if matches!(action, Action::Accept { .. } | Action::Dismiss {}) {
            return self.answer_dialog(snapshot, action, action_context);
        }
        let page_id = meta["page_id"].as_str().unwrap();
        let frame_id = meta["frame_id"].as_str().unwrap();
        let result = self.with_page_state(page_id,action_context.remaining()?,|state|{
            if let Some(dialog)=&state.dialog {return Err(dialog_open(dialog));}
            let entry=self.locate(state,frame_id)?;
            if entry.frame["loaderId"]!=meta["loader_id"] {return Err(error("CONTROL.STALE_TARGET","browser document navigated"));}
            let mut context=Ctx::new(entry.session.clone(),meta["context_id"].as_i64().unwrap_or_default());
            context.input=Some(InputAccess::new(self.access.clone(),&frame_map(state)?,frame_id)?);
            context.action=Some(action_context);
            let mut inspect=json!({"document_token":snapshot["document_token"],"observation":snapshot["snapshot_id"],"node_id":node["node_id"]});
            // Link attribution needs the closed roots of the whole document.
            // If that inspection is incomplete, keep the scoped safety check
            // for the click and leave the download without URL evidence.
            let capture = download_source.is_some() && !trusted && node["tag"] == "a"
                && refresh_closed_roots(&mut state.client,&context,None,true).is_ok();
            if !capture {
                refresh_closed_roots(&mut state.client,&context,Some(&inspect),true)?;
            }
            if let Action::Drag{to,..}=action {
                if to.node_id!=node["node_id"] {
                    inspect["node_id"]=json!(to.node_id);
                    refresh_closed_roots(&mut state.client,&context,Some(&inspect),false)?;
                }
            }
            // Trusted pointer input is addressed to the page; the owner
            // elements of enclosing frames are brought into view first.
            let pressed_by_page=behind && trusted && matches!(action,Action::Click {..});
            let route=if trusted && !pressed_by_page {Route::to(state,frame_id,&context)?} else {Route::default()};
            if let Action::Drag {to,fraction,to_fraction,button,modifiers,hold_ms,path,input_timing:_}=action {
                if !path.is_empty() && node["tag"]!="canvas" && node["surface"]!="closed_shadow" {return Err(error("CONTROL.ACTION_UNSUPPORTED","browser drag paths require an observed canvas or closed-shadow surface"));}
                let observed=|node_id:&str,fraction:&Option<crate::Fraction>,action:Value|{let mut args=json!({"document_token":snapshot["document_token"],"observation":snapshot["snapshot_id"],"node_id":node_id,"action":action,"frame_id":frame_id,"loader_id":meta["loader_id"]});if let Some(f)=fraction{args["fraction"]=json!({"fx":f.fx,"fy":f.fy});}args};
                let from=observed(node["node_id"].as_str().unwrap_or_default(),fraction,json!("drag"));
                let onto=observed(&to.node_id,to_fraction,Value::Null);
                let path:Vec<_>=path.iter().map(|anchor|observed(&anchor.target.node_id,&Some(anchor.fraction),json!("drag"))).collect();
                return drag(state,&context,&route,&from,&onto,*button,pointer_modifiers(modifiers),*hold_ms,&path,action_context);
            }
            let client=&mut state.client;
            let mut args=json!({"document_token":snapshot["document_token"],"observation":snapshot["snapshot_id"],"node_id":node["node_id"],"action":action.name(),"frame_id":frame_id,"loader_id":meta["loader_id"]});
            match action {
                Action::Fill {value}=>args["value"]=json!(value),
                Action::Select {option}=>args["option"]=json!(option),
                Action::Check {checked}=>args["checked"]=json!(checked),
                Action::Click {fraction:Some(f),..}|Action::Scroll {fraction:Some(f),..}|Action::Hover {fraction:Some(f),..}=>args["fraction"]=json!({"fx":f.fx,"fy":f.fy}),
                _=>{}
            }
            args["behind"]=json!(behind);
            if pressed_by_page {
                if let Action::Click {button,count,modifiers,..}=action {
                    args["button"]=json!(button.unwrap_or(Button::Left));
                    args["count"]=json!(count.unwrap_or(1));
                    args["modifiers"]=json!(modifiers);
                }
                context.check_input(client)?;
                action_context.commit()?;
                let result=checked(eval(client,&context,format!("globalThis.__aadControlV1.press({args})")).map_err(|e|e.with_effect("unknown"))?)?;
                return self.opened_behind(page_id,&result,action_context).unwrap_or(Ok(result));
            }
            if trusted {
                if guard.is_some() { args["noscroll"]=json!(true); }
                return pointer(client,&context,&route,&args,action,action_context,guard);
            }
            if let Action::Upload {files}=action {
                return upload(client,&context,&args,node,files,action_context);
            }
            if let Action::ChooseFiles {files}=action {
                args["file_count"]=json!(files.len());
                if node["actions"].as_array().is_some_and(|actions|actions.iter().any(|name|name=="upload")) {
                    return upload(client,&context,&args,node,files,action_context);
                }
                let child=context.session.as_ref().map(|id|state.children.get(id).map(String::as_str)
                    .ok_or_else(||error("CONTROL.STALE_TARGET","picker target detached"))).transpose()?;
                return choose_files(client,&state.target,child,&context,&args,files,action_context);
            }
            if TAB_ACTIONS.contains(&action.name()) {
                // Anchored like navigation: the observed document must still be there.
                checked(eval(client,&context,format!("globalThis.__aadControlV1.confirm({args})"))?)?;
                context.check_input(client)?;
                action_context.commit()?;
                return self.tab(page_id,action,behind,Instant::now()+action_context.remaining()?);
            }
            if PAGE_ACTIONS.contains(&action.name()) {
                return page(client,&context,&args,action,action_context);
            }
            if matches!(action,Action::Key {..}|Action::TypeText {..}) {
                if behind {
                    // Keys sent to a page reach it whichever window is in
                    // front; this tells the page that it has the focus. It
                    // stays so for as long as the session looks at the page:
                    // losing the focus after each action would close the
                    // suggestions a field just opened.
                    for session in [None,context.session.as_deref()] {
                        run(client,session,"Emulation.setFocusEmulationEnabled",json!({"enabled":true}))?;
                    }
                }
                keyboard(client,&context,&args,action,action_context)
            } else {
                // Verification and DOM activation/fill happen in one JS turn in
                // the observed isolated world, preventing a navigation redirect.
                context.check_input(client)?;
                action_context.commit()?;
                let mut result=checked(eval(client,&context,format!("globalThis.__aadControlV1.act({args},{capture})")).map_err(|e|e.with_effect("unknown"))?)?;
                if let Some(opened) = self.opened_behind(page_id,&result,action_context) {
                    return opened;
                }
                if let Some(source) = download_source {
                    *source = result.as_object_mut()
                        .and_then(|result| result.remove("download_source"))
                        .and_then(|source| serde_json::from_value(source).ok());
                }
                Ok(result)
            }
        });
        match result {
            // The input was delivered and the page answered it with a dialog,
            // which now blocks it: the next observation shows the dialog.
            Err(e)
                if e.code == "CONTROL.DIALOG_OPEN"
                    && e.effect != "not_applied"
                    && !matches!(action, Action::ChooseFiles { .. }) =>
            {
                Ok(
                    json!({"submitted": true, "native_operation": action.name(), "dialog_opened": true}),
                )
            }
            other => other,
        }
    }

    /// Whether a target that stopped answering is a tab being closed: it
    /// leaves the browser's list within a moment. Looking only once is not
    /// enough; the list can still name it right after its connection ended.
    fn closing(&self, id: &str, deadline: Instant) -> bool {
        let until = deadline.min(Instant::now() + Duration::from_millis(1500));
        loop {
            let listed = self
                .port()
                .ok()
                .and_then(|port| Client::list_targets_until(port, until).ok());
            match listed {
                Some(now) if now.iter().all(|t| t.id != id) => return true,
                None => return false,
                Some(_) => {}
            }
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Accept or dismiss the dialog the observation showed, if it is still the one open.
    fn answer_dialog(
        &self,
        snapshot: &Value,
        action: &Action,
        action_context: &crate::Context,
    ) -> Result<Value> {
        let meta = &snapshot["metadata"];
        let expected = meta["dialog_id"].as_str().ok_or_else(|| {
            error(
                "CONTROL.ACTION_UNSUPPORTED",
                "only an observed dialog can be accepted or dismissed",
            )
        })?;
        let page_id = meta["page_id"].as_str().unwrap_or_default();
        self.with_page_state(page_id, action_context.remaining()?, |page| {
            let dialog = page
                .dialog
                .clone()
                .filter(|dialog| dialog["dialog_id"] == expected)
                .ok_or_else(|| {
                    error(
                        "CONTROL.STALE_TARGET",
                        "the dialog was already closed or replaced",
                    )
                })?;
            let (accept, text) = match action {
                Action::Accept { text } => (true, text.clone()),
                _ => (false, None),
            };
            if text.is_some() && dialog["type"] != "prompt" {
                return Err(error(
                    "CONTROL.INVALID_REQUEST",
                    "only a prompt dialog takes text",
                ));
            }
            let mut params = json!({"accept": accept});
            if let Some(text) = &text {
                params["promptText"] = json!(text);
            }
            action_context.commit()?;
            command(&mut page.client, "Page.handleJavaScriptDialog", params)
                .map_err(|e| e.with_effect("unknown"))?;
            page.dialog = None;
            // Name what was answered: the tab this connection belongs to, the
            // observed frame, and the dialog matched above. Never the prompt text.
            Ok(
                json!({"submitted": true, "native_operation": "Page.handleJavaScriptDialog",
                "accepted": accept, "dialog_type": dialog["type"],
                "page_id": page.target.id, "frame_id": meta["frame_id"],
                "dialog_id": dialog["dialog_id"]}),
            )
        })
    }
}

impl BrowserBackend {
    /// The observed page's or region's visible text, with its tables as rows.
    fn text(&self, snapshot: &Value, view: &crate::View, timeout: Duration) -> Result<Value> {
        let nodes = snapshot["nodes"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let region = match &view.region {
            None => Value::Null,
            Some(region) => nodes
                .iter()
                .find(|n| n["landmark"] == region.as_str())
                .map(|n| n["node_id"].clone())
                .ok_or_else(|| {
                    let names: Vec<&Value> = nodes
                        .iter()
                        .filter(|n| n["landmark"].is_string())
                        .map(|n| &n["landmark"])
                        .collect();
                    error(
                        "CONTROL.NOT_FOUND",
                        format!("no region named {region:?} on this page"),
                    )
                    .with_detail("regions", json!(names))
                })?,
        };
        let max = view
            .max_characters
            .unwrap_or(crate::DEFAULT_OUTLINE_CHARACTERS);
        let mut answer = self.text_at(snapshot, region, None, max, timeout)?;
        if let Some(region) = &view.region {
            answer["region"] = json!(region);
        }
        Ok(answer)
    }

    fn text_at(
        &self,
        snapshot: &Value,
        node: Value,
        container: Option<&str>,
        max: usize,
        timeout: Duration,
    ) -> Result<Value> {
        let meta = &snapshot["metadata"];
        let page_id = meta["page_id"].as_str().unwrap_or_default();
        let frame_id = meta["frame_id"].as_str().unwrap_or_default();
        self.with_page_state(page_id, timeout, |page| {
            if let Some(dialog) = &page.dialog {
                return Err(dialog_open(dialog));
            }
            let entry = self.locate(page, frame_id)?;
            if entry.frame["loaderId"] != meta["loader_id"] {
                return Err(error("CONTROL.STALE_TARGET", "browser document navigated"));
            }
            let context = Ctx::new(
                entry.session,
                meta["context_id"].as_i64().unwrap_or_default(),
            );
            let args = json!({"document_token": snapshot["document_token"],
                "observation": snapshot["snapshot_id"], "node_id": node, "container":container, "max_characters": max});
            checked(eval(
                &mut page.client,
                &context,
                format!("globalThis.__aadControlV1.text({args})"),
            )?)
        })
    }
}

/// Cookies and storage keys a storage answer lists at most.
const MAX_COOKIES: usize = 500;
const MAX_STORAGE_KEYS: usize = 1000;
/// Response body characters a network answer carries per request.
const MAX_BODY: usize = 4096;

impl BrowserBackend {
    /// The cookies the browser would send to a page or frame's address, and its
    /// origin's localStorage keys. Read-only. Cookie values only when the
    /// server operator allowed them; storage values never.
    pub fn read_storage(&self, selector: &Value, timeout: Duration, values: bool) -> Result<Value> {
        let page_id = selector["page_id"].as_str().unwrap_or_default();
        let frame_id = selector["frame_id"].as_str().unwrap_or_default();
        self.with_page_state(page_id, timeout, |page| {
            if let Some(dialog) = &page.dialog {
                return Err(dialog_open(dialog));
            }
            let entry = self.locate(page, frame_id)?;
            let url = entry.frame["url"].as_str().unwrap_or_default().to_string();
            let origin = entry.frame["securityOrigin"].as_str().unwrap_or_default().to_string();
            let client = &mut page.client;
            let session = entry.session.as_deref();
            let found = run(client, session, "Network.getCookies", json!({"urls": [url]}))?;
            let all = found["cookies"].as_array().cloned().unwrap_or_default();
            let cookies: Vec<Value> = all
                .iter()
                .take(MAX_COOKIES)
                .map(|cookie| {
                    let mut listed = json!({
                        "name": cookie["name"], "domain": cookie["domain"], "path": cookie["path"],
                        "expires": if cookie["session"] == true { Value::Null } else { cookie["expires"].clone() },
                        "session": cookie["session"], "http_only": cookie["httpOnly"],
                        "secure": cookie["secure"], "same_site": cookie["sameSite"],
                        "size": cookie["size"],
                    });
                    if values {
                        listed["value"] = cookie["value"].clone();
                    }
                    listed
                })
                .collect();
            // Storage of an opaque origin (about:blank, data:) is not readable.
            let storage = if origin.starts_with("http://") || origin.starts_with("https://") {
                let _ = run(client, session, "DOMStorage.enable", json!({}));
                let items = run(
                    client,
                    session,
                    "DOMStorage.getDOMStorageItems",
                    json!({"storageId": {"securityOrigin": origin, "isLocalStorage": true}}),
                );
                let _ = run(client, session, "DOMStorage.disable", json!({}));
                let items = items?;
                let entries = items["entries"].as_array().cloned().unwrap_or_default();
                json!({
                    "keys": entries.iter().take(MAX_STORAGE_KEYS).map(|pair| json!({
                        "key": pair[0], "value_length": pair[1].as_str().map(|v| v.chars().count()),
                    })).collect::<Vec<_>>(),
                    "count": entries.len(),
                    "truncated": entries.len() > MAX_STORAGE_KEYS,
                })
            } else {
                Value::Null
            };
            Ok(json!({
                "url": aad_browser::recording::network::redact_url(&url),
                "origin": origin,
                "cookies": cookies,
                "cookie_count": all.len(),
                "cookies_truncated": all.len() > MAX_COOKIES,
                "cookie_values": if values { "shown" } else { "redacted: the server was not started with --allow-cookie-values" },
                "local_storage": storage,
            }))
        })
    }

    /// The selected page or frame's recent requests since collection started,
    /// newest last. With `bodies`, finished text responses carry up to 4096
    /// characters of their body, sensitive JSON fields redacted.
    pub fn read_network(
        &self,
        selector: &Value,
        allowed_frames: Option<&BTreeSet<String>>,
        limit: usize,
        bodies: bool,
        timeout: Duration,
    ) -> Result<Value> {
        let page_id = selector["page_id"].as_str().unwrap_or_default();
        let frame_id = selector["frame_id"].as_str().unwrap_or_default();
        self.with_page_frames(page_id, timeout, |page, frames| {
            page.sync_dialog();
            let main = page.main_frame.as_deref().unwrap_or(page_id);
            let page_selected = frame_id == page_id || frame_id == main;
            let frame_access_checked = frames.is_some() && page.dialog.is_none();
            let frame_scope = (!page_selected && frame_access_checked).then_some(frame_id);
            let frame_scope_unavailable = (!page_selected && frame_scope.is_none())
                .then_some("a JavaScript dialog blocks frame verification");
            // A refused selector does not make the page connection or its log stale.
            if let Some(frame) = frame_scope {
                if let Err(denied) = page.verified_access(frame) {
                    return Ok(Err(denied));
                }
            }
            let log = &page.network;
            let mut withheld_by_grant = 0;
            let visible: Vec<_> = log.entries.iter().filter_map(|request| {
                let source = request["frame_id"].as_str();
                if frame_scope.is_some() && frame_scope != source {
                    return None;
                }
                let (verified, document_granted) = log.verified_source(request);
                let resource_granted = allowed_frames
                    .is_none_or(|allowed| verified.is_some_and(|id| allowed.contains(id)));
                let document_frame = verified.or_else(|| request_or_session_frame(request));
                let access = document_frame.and_then(|id| page.frame_access.get(id));
                let detached = matches!(access, Some(FrameAccess::Detached));
                let withheld = document_frame.is_some()
                    && !matches!(access, Some(FrameAccess::Granted | FrameAccess::Detached));
                if withheld || !resource_granted || !document_granted {
                    withheld_by_grant += 1;
                    return None;
                }
                let label = match (source, access) {
                    (Some(_), Some(FrameAccess::Granted)) => "live",
                    (Some(_), Some(FrameAccess::Detached)) => "detached",
                    _ => "unknown",
                };
                Some((request, label, detached))
            }).collect();
            let skip = visible.len().saturating_sub(limit);
            let (dropped, seen, held) = (log.dropped, log.seen, log.entries.len());
            let mut selected: Vec<_> = visible.into_iter().skip(skip).map(|(entry, label, detached)| {
                let mut request = entry.clone();
                request["frame_state"] = json!(label);
                (request, detached)
            }).collect();
            if bodies && page.dialog.is_none() {
                for (request, detached) in selected.iter_mut().filter(|(r, _)| {
                    r["state"] == "finished"
                        && self.access.check_document(r["url"].as_str().unwrap_or_default()).is_ok()
                        && r["mime_type"].as_str().is_some_and(|mime| {
                            mime.starts_with("text/")
                                || mime.contains("json")
                                || mime.contains("xml")
                                || mime.contains("javascript")
                        })
                }) {
                    let session = request["session"].as_str().filter(|id| !id.is_empty());
                    if session.is_some_and(|id| !page.children.contains_key(id)) {
                        let reason = if *detached {
                            "frame detached"
                        } else {
                            "request session ended"
                        };
                        request["body"] = Value::Null;
                        request["body_unavailable"] = json!(reason);
                        continue;
                    }
                    let body = run(
                        &mut page.client,
                        session,
                        "Network.getResponseBody",
                        json!({"requestId": request["request_id"]}),
                    );
                    request["body"] = match body {
                        Ok(body) if body["base64Encoded"] != true => {
                            let text = body["body"].as_str().unwrap_or_default();
                            let mut shown = match serde_json::from_str::<Value>(text) {
                                Ok(mut parsed) => {
                                    aad_browser::recording::network::redact(&mut parsed);
                                    parsed.to_string()
                                }
                                Err(_) => text.to_string(),
                            };
                            let total = shown.chars().count();
                            if total > MAX_BODY {
                                shown = shown.chars().take(MAX_BODY).collect();
                            }
                            json!({"text": shown, "characters": total, "truncated": total > MAX_BODY})
                        }
                        // Evicted from the browser's buffer, or binary.
                        _ => {
                            request["body_unavailable"] = json!("evicted_or_binary");
                            Value::Null
                        }
                    };
                }
            }
            let mut requests: Vec<_> = selected.into_iter().map(|(request, _)| request).collect();
            for request in &mut requests {
                if let Some(object) = request.as_object_mut() {
                    object.remove("started");
                    object.remove("session");
                    object.remove("session_frame_id");
                    object.remove("initiator_request_id");
                    object.remove("document_granted");
                }
            }
            // Summarize only the returned window; never infer authentication
            // failure from a URL containing "login" or from a redirect alone.
            if let Some(gate) = self.current_gate()? {
                // Gate records come from a separate CDP connection and have
                // no session identity that can be compared with this log.
                for mut blocked in gate.records(page_id, 0) {
                    if let Some(entry) = requests.iter_mut().rev().find(|request| {
                        request["request_id"] == blocked["request_id"] && request["state"] == "failed"
                    }) {
                        blocked["match"] = json!("page_and_request_id");
                        entry["request_gate"] = blocked;
                    }
                }
            }
            let summary = network_summary(&requests);
            Ok(Ok(json!({
                "requests": requests,
                "summary": summary,
                "page_id": page_id,
                "scope": if frame_scope.is_some() { "frame" } else { "page" },
                "frame_id": frame_scope,
                "frame_access_checked": frame_access_checked,
                "frame_scope_unavailable": frame_scope_unavailable,
                "withheld_by_grant": withheld_by_grant,
                "omitted_by_limit": skip,
                "held": held,
                "seen": seen,
                "dropped": dropped,
                "dropped_unit": "evicted_requests",
                "evicted_requests": dropped,
                "dropped_events": page.network.dropped_events,
                "event_collection_gap": page.network.dropped_events > 0,
                "counts_unit": {
                    "held": "page", "seen": "page", "evicted_requests": "page",
                    "dropped_events": "page", "omitted_by_limit": "scope",
                },
                "collection": {
                    "page": "the page session's Network.enable in the current connection generation",
                    "frames": "in-process frames use their parent session; each out-of-process frame starts at its own Network.enable after attachment",
                },
                "since": "current connection generation; earlier connection gaps are in timeline",
                "timeline":page.history.lock().unwrap().snapshot(page_id),
            })))
        })?
    }
}

fn network_summary(requests: &[Value]) -> Value {
    let scope = "returned requests only";
    json!({
        "scope": scope,
        "counts_over": scope,
        "document_requests": requests.iter().filter(|r| r["resource_type"] == "Document").count(),
        "redirects": requests.iter().filter(|r| r["state"] == "redirected").count(),
        "http_401": requests.iter().filter(|r| r["status"].as_f64() == Some(401.0)).count(),
        "http_403": requests.iter().filter(|r| r["status"].as_f64() == Some(403.0)).count(),
        "request_failures": requests.iter().filter(|r| r["state"] == "failed").count(),
        "missing_evidence": ["requests before attachment", "authentication outcome"],
    })
}

#[cfg(test)]
mod diagnostic_summary_tests {
    use super::*;

    #[test]
    fn status_counts_accept_integer_and_float_representations() {
        let result = network_summary(&[
            json!({"status": 401}),
            json!({"status": 401.0}),
            json!({"status": 403}),
            json!({"status": 403.0}),
            json!({"status": null}),
            json!({}),
            json!({"status": 401.5}),
            json!({"status": "403"}),
        ]);
        assert_eq!(result["scope"], "returned requests only");
        assert_eq!(result["counts_over"], result["scope"]);
        assert_eq!(result["http_401"], 2);
        assert_eq!(result["http_403"], 2);
    }

    #[test]
    fn ordinary_login_navigation_is_not_an_authentication_failure() {
        let result = network_summary(&[
            json!({"url": "https://example.test/login", "resource_type": "Document", "state": "redirected", "status": 302}),
            json!({"status": 401}),
            json!({"status": 403}),
            json!({"state": "failed"}),
        ]);
        assert_eq!(result["redirects"], 1);
        assert_eq!(result["document_requests"], 1);
        assert_eq!(result["http_401"], 1);
        assert_eq!(result["http_403"], 1);
        assert_eq!(result["request_failures"], 1);
        assert_eq!(network_summary(&[])["http_401"], 0);
    }
}

/// The most pixels one capture returns; a long page body is cut at this height.
const MAX_CAPTURE: (f64, f64) = (4096.0, 8192.0);
mod canvas_grid;
mod canvas_objects;
mod canvas_vision;
mod flowchart;

impl BrowserBackend {
    /// A PNG of the observed element, scrolled into view first.
    pub(crate) fn capture_node(
        &self,
        snapshot: &Value,
        node: &Value,
        timeout: Duration,
    ) -> Result<Value> {
        self.with_capture_target(snapshot, node, timeout, |client, context, args| {
            let rect = checked(eval(
                client,
                context,
                format!("globalThis.__aadControlV1.rect({args})"),
            )?)?;
            let number = |key: &str| rect[key].as_f64().unwrap_or_default();
            let (width, height) = (
                number("width").min(MAX_CAPTURE.0),
                number("height").min(MAX_CAPTURE.1),
            );
            let shot = command(
                client,
                "Page.captureScreenshot",
                json!({
                    "format":"png","captureBeyondViewport":true,
                    "clip":{"x":number("x"),"y":number("y"),"width":width,"height":height,"scale":1}
                }),
            )?;
            let data = shot["data"]
                .as_str()
                .ok_or_else(|| error("BROWSER.BAD_RESULT", "no screenshot data"))?;
            Ok(
                json!({"format":"png","data":data,"width":width.round(),"height":height.round(),
                "clipped":width<number("width") || height<number("height")}),
            )
        })
    }

    fn with_capture_target<T>(
        &self,
        snapshot: &Value,
        node: &Value,
        timeout: Duration,
        capture: impl FnOnce(&mut Client, &Ctx, &Value) -> Result<T>,
    ) -> Result<T> {
        let meta = &snapshot["metadata"];
        if meta["main_frame"] != true {
            return Err(error(
                "CONTROL.ACTION_UNSUPPORTED",
                "screenshots are taken of the main frame's elements only",
            ));
        }
        let page_id = meta["page_id"].as_str().unwrap_or_default();
        let frame_id = meta["frame_id"].as_str().unwrap_or_default();
        self.with_page_state(page_id, timeout, |page| {
            if let Some(dialog) = &page.dialog {
                return Err(dialog_open(dialog));
            }
            if current_frame(&mut page.client, None, frame_id)?["loaderId"] != meta["loader_id"] {
                return Err(error("CONTROL.STALE_TARGET", "browser document navigated"));
            }
            let marked:Vec<_>=self.secret_frames.lock().unwrap().iter()
                .filter(|((known_page,known_frame),_)|known_page==page_id && known_frame!=frame_id)
                .map(|(key,frame)|(key.clone(),frame.clone())).collect();
            for (key,secret) in marked {
                let current=match self.locate(page,&key.1) {
                    Ok(entry)=>entry,
                    Err(e) if e.code=="CONTROL.STALE_TARGET"=>{
                        self.secret_frames.lock().unwrap().remove(&key);
                        continue;
                    }
                    Err(_)=>return Err(error("CONTROL.ACTION_UNSUPPORTED","capture cannot confirm protected child-frame visibility")),
                };
                if current.frame["loaderId"]!=secret.loader {
                    self.secret_frames.lock().unwrap().remove(&key);
                    continue;
                }
                // Child sessions belong to a connection, so recover this
                // backend's named world after reconnecting, too. An absent
                // marker in an unchanged document is unknown, never safe.
                let visible=(|| -> Result<Value> {
                    let created=run(&mut page.client,current.session.as_deref(),"Page.createIsolatedWorld",json!({"frameId":key.1,"worldName":self.world,"grantUniveralAccess":false}))?;
                    let id=created["executionContextId"].as_i64().ok_or_else(||error("BROWSER.BAD_RESULT","no protected frame context"))?;
                    let context=Ctx::new(current.session,id);
                    let nonce=serde_json::to_string(&uuid::Uuid::new_v4().to_string()).unwrap();
                    eval(&mut page.client,&context,include_str!("browser.js").replace("/*AAD_NAMING*/",aad_browser::cdp::NAMING).replace("NONCE",&nonce))?;
                    self.restore_secrets(&mut page.client,&context,page_id,&key.1,&current.frame["loaderId"])?;
                    eval(&mut page.client,&context,"globalThis.__aadControlV1.secrets_visible()".into())
                })().map_err(|_|error("CONTROL.ACTION_UNSUPPORTED","capture cannot confirm protected child-frame visibility"))?;
                if visible!=false {
                    return Err(error("CONTROL.ACTION_UNSUPPORTED","capture may include a protected child-frame element"));
                }
            }
            // A main-frame capture can include any child frame, even when its
            // DOM was never in the caller's observation. Inspect protection in
            // each frame's own isolated world; unknown visibility fails closed.
            let current_frames = frame_map(page)?;
            for (child_id,entry) in &current_frames {
                if child_id==frame_id {continue;}
                self.check_frame_access(&current_frames,child_id)?;
                let safe=(||->Result<bool> {
                    let created=run(&mut page.client,entry.session.as_deref(),"Page.createIsolatedWorld",json!({"frameId":child_id,"worldName":self.world,"grantUniveralAccess":false}))?;
                    let id=created["executionContextId"].as_i64().ok_or_else(||error("BROWSER.BAD_RESULT","no child context"))?;
                    let context=Ctx::new(entry.session.clone(),id);
                    let nonce=serde_json::to_string(&uuid::Uuid::new_v4().to_string()).unwrap();
                    eval(&mut page.client,&context,include_str!("browser.js").replace("/*AAD_NAMING*/",aad_browser::cdp::NAMING).replace("NONCE",&nonce))?;
                    refresh_closed_roots(&mut page.client,&context,None,true)?;
                    Ok(eval(&mut page.client,&context,"globalThis.__aadControlV1.closed_protected_visible()".into())?==false)
                })().unwrap_or(false);
                if !safe {return Err(error("CONTROL.ACTION_UNSUPPORTED","capture may include protected closed-shadow content in a child frame"));}
            }
            let client=&mut page.client;
            let context = Ctx::new(None, meta["context_id"].as_i64().unwrap_or_default());
            refresh_closed_roots(client,&context,None,true)?;
            let args = json!({"document_token": snapshot["document_token"], "observation": snapshot["snapshot_id"], "node_id": node["node_id"]});
            capture(client, &context, &args)
        })
    }
}

fn mouse(client: &mut Client, params: Value) -> Result<Value> {
    command(client, "Input.dispatchMouseEvent", params).map_err(|e| e.with_effect("unknown"))
}

const INPUT_CLEANUP: Duration = Duration::from_millis(200);

fn hold_preflight(context: &crate::Context, hold_ms: Option<u64>) -> Result<()> {
    if let Some(ms) = hold_ms {
        if !(1..=5000).contains(&ms) {
            return Err(error(
                "CONTROL.INVALID_REQUEST",
                "hold_ms must be in 1..5000",
            ));
        }
        if context.remaining()? < Duration::from_millis(ms) + INPUT_CLEANUP {
            return Err(error(
                "CONTROL.TIMEOUT",
                "request deadline does not cover the hold and input release",
            ));
        }
    }
    Ok(())
}

fn wait_hold<T>(
    client: &mut T,
    hold_ms: Option<u64>,
    context: &crate::Context,
    verify: impl Fn(&mut T) -> Result<()>,
) -> Result<()> {
    let Some(ms) = hold_ms else {
        return Ok(());
    };
    let until = Instant::now() + Duration::from_millis(ms);
    loop {
        context.remaining()?;
        verify(client).map_err(|e| e.with_effect("unknown"))?;
        context.remaining()?;
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        std::thread::sleep(remaining.min(Duration::from_millis(25)));
    }
}

fn held_pointer(
    client: &mut Client,
    context: &Ctx,
    route: &Route,
    args: &Value,
    expected: (f64, f64),
) -> Result<()> {
    // landing rechecks the private frame/ancestor grant and loader chain.
    let mut still = args.clone();
    still["noscroll"] = json!(true);
    let local = landing(client, context, &still)?;
    let actual = route.page_point(client, local)?;
    if (actual.0 - expected.0).abs() > 0.5 || (actual.1 - expected.1).abs() > 0.5 {
        return Err(error("CONTROL.STALE_TARGET", "held pointer target moved"));
    }
    Ok(())
}

/// CDP carries modifier state on each pointer event, so a gesture does not
/// send keys to a different focused element or leave modifier keys pressed.
fn pointer_modifiers(modifiers: &[PointerModifier]) -> u32 {
    modifiers.iter().fold(0, |bits, modifier| {
        bits | match modifier {
            PointerModifier::Alt => ALT,
            PointerModifier::Ctrl => CTRL,
            PointerModifier::Meta => META,
            PointerModifier::Shift => SHIFT,
        }
    })
}

/// Trusted pointer input at a point the page confirmed lands on the node.
fn pointer(
    client: &mut Client,
    context: &Ctx,
    route: &Route,
    args: &Value,
    action: &Action,
    action_context: &crate::Context,
    guard: Option<&canvas_objects::Guard>,
) -> Result<Value> {
    if let Action::Click { hold_ms, .. } = action {
        hold_preflight(action_context, *hold_ms)?;
    }
    let point = match (landing(client, context, args), guard) {
        (Err(err), Some(editor @ canvas_objects::Guard::Editor(_)))
            if err.code == "CONTROL.OCCLUDED" =>
        {
            editor.reveal(client, context, args)?;
            landing(client, context, args).map_err(|e| e.with_effect("contextual"))?
        }
        (result, _) => result?,
    };
    let (x, y) = route.page_point(client, point)?;
    let modifiers = match action {
        Action::Click { modifiers, .. } => pointer_modifiers(modifiers),
        _ => 0,
    };
    action_context.commit()?;
    arrive(
        client,
        context,
        route,
        args,
        (x, y),
        modifiers,
        action_context,
    )?;
    match action {
        Action::Click {
            button,
            count,
            hold_ms,
            ..
        } => {
            hold_preflight(action_context, *hold_ms)?;
            let (name, mask) = match button {
                None | Some(Button::Left) => ("left", 1),
                Some(Button::Right) => ("right", 2),
                Some(Button::Middle) => ("middle", 4),
            };
            for click in 1..=count.unwrap_or(1) {
                if let Some(guard) = guard {
                    guard
                        .check(client, context, args)
                        .map_err(|e| e.with_effect("contextual"))?;
                }
                held_pointer(client, context, route, args, (x, y))
                    .map_err(|e| e.with_effect(if click > 1 { "unknown" } else { "contextual" }))?;
                action_context.commit()?;
                let deadline = Instant::now() + action_context.remaining()?;
                let pressed = mouse(
                    client,
                    json!({"type": "mousePressed", "x": x, "y": y, "button": name, "buttons": mask, "clickCount": click, "modifiers": modifiers}),
                ).and_then(|_|wait_hold(client,*hold_ms,action_context,|client|held_pointer(client,context,route,args,(x,y))));
                // Even an errored dispatch may already have pressed the button.
                if pressed.is_err() {
                    client.set_deadline(Instant::now() + INPUT_CLEANUP);
                }
                let released = mouse(
                    client,
                    json!({"type": "mouseReleased", "x": x, "y": y, "button": name, "buttons": 0, "clickCount": click, "modifiers": modifiers}),
                );
                let cleared = released.is_ok()
                    || if pressed.is_ok() {
                        client.set_deadline(Instant::now() + INPUT_CLEANUP);
                        mouse(client,json!({"type":"mouseReleased","x":x,"y":y,"button":name,"buttons":0,"modifiers":0})).is_ok()
                    } else {
                        false
                    };
                client.set_deadline(deadline);
                pressed
                    .and(released)
                    .map_err(|e| e.with_detail("pointer_button_released", json!(cleared)))?;
            }
        }
        Action::Scroll {
            direction, notches, ..
        } => {
            held_pointer(client, context, route, args, (x, y))
                .map_err(|e| e.with_effect("contextual"))?;
            action_context.commit()?;
            let distance = 100.0 * f64::from(notches.unwrap_or(3));
            let (dx, dy) = match direction {
                Direction::Up => (0.0, -distance),
                Direction::Down => (0.0, distance),
                Direction::Left => (-distance, 0.0),
                Direction::Right => (distance, 0.0),
            };
            mouse(
                client,
                json!({"type": "mouseWheel", "x": x, "y": y, "deltaX": dx, "deltaY": dy}),
            )?;
        }
        Action::Hover { ms, .. } => {
            wait_hold(
                client,
                Some(u64::from(ms.unwrap_or(500))),
                action_context,
                |client| held_pointer(client, context, route, args, (x, y)),
            )?;
        }
        _ => unreachable!("only pointer actions are trusted"),
    }
    Ok(
        json!({"submitted": true, "native_operation": "Input.dispatchMouseEvent", "trusted_event": true}),
    )
}

/// Where the page confirmed pointer input lands on an observed node.
fn landing(client: &mut Client, context: &Ctx, args: &Value) -> Result<(f64, f64)> {
    if args["noscroll"] == true {
        context.check_input(client)?;
    } else {
        context.commit_input(client)?;
    }
    let point = checked(eval(
        client,
        context,
        format!("globalThis.__aadControlV1.point({args})"),
    )?)?;
    match (point["x"].as_f64(), point["y"].as_f64()) {
        (Some(x), Some(y)) => Ok((x, y)),
        _ => Err(error("BROWSER.BAD_RESULT", "page did not report a point")),
    }
}

/// How long the browser may take to route the pointer into a frame.
const ROUTING: Duration = Duration::from_millis(1500);

/// Move the pointer onto the point. Inside a frame, the browser routes input
/// by compositor hit-test data that lags behind scrolling, so the move is
/// repeated until the frame itself reports the element under the pointer
/// (`:hover`); only then may a button go down.
#[allow(clippy::too_many_arguments)]
fn arrive(
    client: &mut Client,
    context: &Ctx,
    route: &Route,
    args: &Value,
    (x, y): (f64, f64),
    modifiers: u32,
    action_context: &crate::Context,
) -> Result<()> {
    context.check_input(client)?;
    action_context.commit()?;
    mouse(
        client,
        json!({"type": "mouseMoved", "x": x, "y": y, "modifiers": modifiers}),
    )?;
    if route.levels.is_empty() {
        return Ok(());
    }
    let until = Instant::now() + ROUTING.min(action_context.remaining()?);
    loop {
        let hovered = eval(
            client,
            context,
            format!("globalThis.__aadControlV1.hovered({args})"),
        )
        .map_err(|e| e.with_effect("contextual"))?;
        if hovered["ok"] == true {
            return Ok(());
        }
        if Instant::now() >= until {
            return Err(error(
                "CONTROL.OCCLUDED",
                "the browser did not route the pointer into the frame's element",
            )
            .with_effect("contextual"));
        }
        std::thread::sleep(Duration::from_millis(25));
        // A move to the same point is not delivered again; nudge and return.
        held_pointer(client, context, route, args, (x, y))
            .map_err(|e| e.with_effect("contextual"))?;
        action_context.commit()?;
        mouse(
            client,
            json!({"type": "mouseMoved", "x": x + 0.5, "y": y, "modifiers": modifiers}),
        )?;
        context
            .check_input(client)
            .map_err(|e| e.with_effect("contextual"))?;
        action_context.commit()?;
        mouse(
            client,
            json!({"type": "mouseMoved", "x": x, "y": y, "modifiers": modifiers}),
        )?;
    }
}

/// Mouse moves between press and release, so pointer handlers see a glide.
const DRAG_STEPS: u32 = 12;
/// How long an HTML5 drag may take to reach the browser after the last move.
const DRAG_SETTLE: Duration = Duration::from_millis(150);
const DRAG_PATH_INTERVAL_MS: u64 = 16;

fn drag_path_preflight(
    context: &crate::Context,
    hold_ms: Option<u64>,
    anchors: usize,
) -> Result<()> {
    if anchors > 0
        && context.remaining()?
            < Duration::from_millis(
                hold_ms.unwrap_or(0) + (anchors as u64 + 1) * DRAG_PATH_INTERVAL_MS,
            ) + INPUT_CLEANUP
    {
        return Err(error(
            "CONTROL.TIMEOUT",
            "request deadline does not cover the drag path and input release",
        ));
    }
    Ok(())
}

fn path_surface(client: &mut Client, context: &Ctx, args: &Value) -> Result<()> {
    checked(eval(
        client,
        context,
        format!("globalThis.__aadControlV1.path_surface({args})"),
    )?)?;
    Ok(())
}

/// Press on one observed node, glide, release on another. Both ends are hit
/// tested while both are in view. An HTML5 drag (draggable, dragstart/drop)
/// is intercepted by the browser and finished with drag events at the
/// destination, since headless Chrome has no OS drag loop to run it.
#[allow(clippy::too_many_arguments)]
fn drag(
    page: &mut Page,
    context: &Ctx,
    route: &Route,
    from: &Value,
    onto: &Value,
    button: Option<Button>,
    modifiers: u32,
    hold_ms: Option<u64>,
    path: &[Value],
    action_context: &crate::Context,
) -> Result<Value> {
    hold_preflight(action_context, hold_ms)?;
    drag_path_preflight(action_context, hold_ms, path.len())?;
    let deadline = Instant::now() + action_context.remaining()?;
    let client = &mut page.client;
    landing(client, context, from)?;
    landing(client, context, onto)?;
    // Bringing the destination into view may have moved the source: both
    // must be hit where they are now, without scrolling again.
    let still = |args: &Value| {
        let mut args = args.clone();
        args["noscroll"] = json!(true);
        args
    };
    let both = |e: AutomationError| {
        if e.code == "CONTROL.OCCLUDED" {
            error(
                "CONTROL.OCCLUDED",
                "the drag's source and destination cannot both be in view, or something covers one",
            )
        } else {
            e
        }
    };
    let start = landing(client, context, &still(from)).map_err(both)?;
    let start = route.page_point(client, start)?;
    let end = landing(client, context, &still(onto))?;
    let end = route.page_point(client, end)?;
    let mut waypoints = Vec::new();
    if !path.is_empty() {
        path_surface(client, context, from)?;
        for args in path.iter().chain(std::iter::once(onto)) {
            let point = landing(client, context, &still(args))?;
            waypoints.push((args, route.page_point(client, point)?));
        }
    }
    let (name, mask) = match button {
        None | Some(Button::Left) => ("left", 1),
        Some(Button::Right) => ("right", 2),
        Some(Button::Middle) => ("middle", 4),
    };
    page.sync_dialog();
    page.drag = None;
    action_context.commit()?;
    let client = &mut page.client;
    let enabled = command(
        client,
        "Input.setInterceptDrags",
        json!({"enabled": name == "left"}),
    )
    .map_err(|e| e.with_effect("unknown"));
    let mut held = false;
    let mut last = start;
    let result = (|| -> Result<Value> {
        enabled?;
        arrive(
            &mut page.client,
            context,
            route,
            from,
            start,
            modifiers,
            action_context,
        )?;
        hold_preflight(action_context, hold_ms)?;
        drag_path_preflight(action_context, hold_ms, path.len())?;
        if !path.is_empty() {
            held_pointer(&mut page.client, context, route, from, start)?;
            for (args, point) in &waypoints {
                held_pointer(&mut page.client, context, route, args, *point)?;
            }
            path_surface(&mut page.client, context, from)?;
        }
        context.check_input(&mut page.client)?;
        action_context.commit()?;
        held = true;
        mouse(
            &mut page.client,
            json!({"type": "mousePressed", "x": start.0, "y": start.1, "button": name, "buttons": mask, "clickCount": 1, "modifiers": modifiers}),
        )?;
        wait_hold(&mut page.client, hold_ms, action_context, |client| {
            held_pointer(client, context, route, from, start)?;
            held_pointer(client, context, route, onto, end)
        })?;
        let mut intercepted = None;
        if !path.is_empty() {
            let mut prior = (from, start);
            for (args, point) in &waypoints {
                wait_hold(
                    &mut page.client,
                    Some(DRAG_PATH_INTERVAL_MS),
                    action_context,
                    |client| {
                        path_surface(client, context, from)?;
                        held_pointer(client, context, route, prior.0, prior.1)?;
                        held_pointer(client, context, route, args, *point)
                    },
                )?;
                action_context.commit()?;
                last = *point;
                mouse(
                    &mut page.client,
                    json!({"type":"mouseMoved","x":point.0,"y":point.1,"button":name,"buttons":mask,"modifiers":modifiers}),
                )?;
                page.sync_dialog();
                if page.drag.take().is_some() {
                    return Err(error(
                        "CONTROL.ACTION_UNSUPPORTED",
                        "HTML5 drag interception is unsupported for a surface path",
                    )
                    .with_effect("unknown"));
                }
                prior = (args, *point);
            }
            action_context.remaining()?;
            held_pointer(&mut page.client, context, route, onto, end)?;
        } else {
            for step in 1..=DRAG_STEPS {
                context
                    .check_input(&mut page.client)
                    .map_err(|e| e.with_effect("unknown"))?;
                action_context.commit()?;
                let f = f64::from(step) / f64::from(DRAG_STEPS);
                let (x, y) = (
                    start.0 + (end.0 - start.0) * f,
                    start.1 + (end.1 - start.1) * f,
                );
                last = (x, y);
                mouse(
                    &mut page.client,
                    json!({"type": "mouseMoved", "x": x, "y": y, "button": name, "buttons": mask, "modifiers": modifiers}),
                )?;
                page.sync_dialog();
                if let Some(data) = page.drag.take() {
                    intercepted = Some(data);
                    break;
                }
            }
            let settle = Instant::now() + DRAG_SETTLE;
            while intercepted.is_none() && name == "left" && Instant::now() < settle {
                std::thread::sleep(Duration::from_millis(10));
                context
                    .check_input(&mut page.client)
                    .map_err(|e| e.with_effect("unknown"))?;
                action_context.remaining()?;
                page.sync_dialog();
                intercepted = page.drag.take();
            }
        }
        let client = &mut page.client;
        let operation = match &intercepted {
            Some(data) => {
                for kind in ["dragEnter", "dragOver", "drop"] {
                    context
                        .check_input(client)
                        .map_err(|e| e.with_effect("unknown"))?;
                    action_context.commit()?;
                    command(
                        client,
                        "Input.dispatchDragEvent",
                        json!({"type": kind, "x": end.0, "y": end.1, "data": data, "modifiers": modifiers}),
                    )
                    .map_err(|e| e.with_effect("unknown"))?;
                }
                "Input.dispatchDragEvent"
            }
            None => "Input.dispatchMouseEvent",
        };
        last = end;
        mouse(
            client,
            json!({"type": "mouseReleased", "x": end.0, "y": end.1, "button": name, "buttons": 0, "clickCount": 1, "modifiers": modifiers}),
        )?;
        held = false;
        Ok(
            json!({"submitted": true, "native_operation": operation, "trusted_event": true,
                "html5_drag": intercepted.is_some(), "steps": if path.is_empty(){DRAG_STEPS as usize}else{waypoints.len()}}),
        )
    })();
    if result.is_err() {
        page.client.set_deadline(Instant::now() + INPUT_CLEANUP);
    }
    let cleared = if held {
        // Cleanup is best effort; preserve the original error and its unknown
        // effect if the renderer or the connection can no longer answer.
        mouse(
            &mut page.client,
            json!({"type": "mouseReleased", "x": last.0, "y": last.1, "button": name, "buttons": 0, "modifiers": 0}),
        ).is_ok()
    } else {
        true
    };
    // Cancel even if the interception event has not reached this connection
    // yet. Releasing the held pointer takes priority in the cleanup budget.
    let cancelled =
        result.is_ok() || command(&mut page.client, "Input.cancelDragging", json!({})).is_ok();
    let disabled = command(
        &mut page.client,
        "Input.setInterceptDrags",
        json!({"enabled": false}),
    );
    let interception_cleared = disabled.is_ok();
    page.client.set_deadline(deadline);
    result
        .and_then(|value| {
            disabled
                .map(|_| value)
                .map_err(|e| e.with_effect("unknown"))
        })
        .map_err(|e| {
            e.with_detail("pointer_button_released", json!(cleared))
                .with_detail("drag_interception_cleared", json!(interception_cleared))
                .with_detail("html5_drag_cancelled", json!(cancelled))
        })
}

fn choose_files(
    client: &mut Client,
    target: &Target,
    child: Option<&str>,
    context: &Ctx,
    args: &Value,
    files: &[String],
    action: &crate::Context,
) -> Result<Value> {
    const INTERCEPT: &str = "Page.setInterceptFileChooserDialog";
    const OPENED: &str = "Page.fileChooserOpened";
    let refused = || {
        error(
            "CONTROL.STALE_TARGET",
            "could not attribute one current file input to the observed trigger",
        )
    };
    checked(eval(
        client,
        context,
        format!("globalThis.__aadControlV1.confirm({args})"),
    )?)?;
    let deadline = Instant::now() + action.remaining()?;
    let mut watch = Client::attach_bare_until(target, deadline).map_err(cdp_error)?;
    watch.set_deadline(deadline);
    watch.filter_events(
        &[
            OPENED,
            "Page.frameNavigated",
            "Page.navigatedWithinDocument",
            "Page.frameRequestedNavigation",
            "Page.frameStartedNavigating",
            "Page.frameDetached",
            "Page.documentOpened",
        ],
        &[],
    );
    let session = context.session.as_deref();
    let watch_session = if let Some(child) = child {
        Some(
            command(
                &mut watch,
                "Target.attachToTarget",
                json!({"targetId":child,"flatten":true}),
            )?["sessionId"]
                .as_str()
                .ok_or_else(refused)?
                .to_owned(),
        )
    } else {
        None
    };
    let watcher = watch_session.as_deref();
    run(&mut watch, watcher, "Page.enable", json!({}))?;
    run(&mut watch, watcher, INTERCEPT, json!({"enabled":true}))?;
    let group = uuid::Uuid::new_v4().to_string();
    let result = (|| {
        let click = (|| {
            context.commit_input(client)?;
            run(
                client,
                session,
                "Runtime.evaluate",
                json!({"expression":format!("globalThis.__aadControlV1.begin_picker({args})"),
                "contextId":context.id,"userGesture":true,"objectGroup":group}),
            )
        })();
        watch.set_deadline(Instant::now() + Duration::from_millis(500));
        let disarmed = run(&mut watch, watcher, INTERCEPT, json!({"enabled":false}));
        let click = click?;
        disarmed?;
        let witness = click["result"]["objectId"]
            .as_str()
            .filter(|_| click["result"]["type"] == "function")
            .ok_or_else(refused)?;
        let batch = watch.drain_events();
        let [event] = batch.events.as_slice() else {
            return Err(refused());
        };
        if batch.failure.is_some()
            || batch.dropped != 0
            || event["method"] != OPENED
            || event["sessionId"].as_str() != watcher
            || event["params"]["frameId"] != args["frame_id"]
        {
            return Err(refused());
        }
        let backend_id = event["params"]["backendNodeId"]
            .as_i64()
            .ok_or_else(refused)?;
        let multiple = match event["params"]["mode"].as_str() {
            Some("selectMultiple") => true,
            Some("selectSingle") if files.len() == 1 => false,
            Some("selectSingle") => {
                return Err(error(
                    "CONTROL.INVALID_REQUEST",
                    "this file chooser takes one file",
                ))
            }
            _ => return Err(refused()),
        };
        let resolved = run(
            client,
            session,
            "DOM.resolveNode",
            json!({"backendNodeId":backend_id,"executionContextId":context.id,"objectGroup":group}),
        )?;
        let opened = resolved["object"]["objectId"]
            .as_str()
            .filter(|_| resolved["object"]["subtype"] == "node")
            .ok_or_else(refused)?;
        context.check_input(client)?;
        let verified = run(
            client,
            session,
            "Runtime.callFunctionOn",
            json!({"objectId":witness,
            "functionDeclaration":"function(input, mode) { return this(input, mode); }",
            "arguments":[{"objectId":opened},{"value":multiple}], "returnByValue":true}),
        )?;
        if evaluated(verified)? != true {
            return Err(refused());
        }
        let late = watch.drain_events();
        if late.failure.is_some() || late.dropped != 0 || !late.events.is_empty() {
            return Err(refused());
        }
        action.remaining()?;
        set_file_input(client, session, opened, files)
    })();
    client.set_deadline(Instant::now() + Duration::from_millis(500));
    let _ = run(
        client,
        session,
        "Runtime.releaseObjectGroup",
        json!({"objectGroup":group}),
    );
    client.set_deadline(deadline);
    result
}

/// Files into the observed file input. The session has already resolved the
/// paths under the server's upload grant; the page never names a path.
fn upload(
    client: &mut Client,
    context: &Ctx,
    args: &Value,
    node: &Value,
    files: &[String],
    action_context: &crate::Context,
) -> Result<Value> {
    if node["directory"] == true && (!node["directory_manifest"].is_object() || files.len() != 1) {
        return Err(error(
            "POLICY.DENIED",
            "directory selection requires a verified snapshot",
        ));
    }
    if files.len() > 1 && node["multiple"] != true {
        return Err(error(
            "CONTROL.INVALID_REQUEST",
            "this file input takes one file",
        ));
    }
    checked(eval(
        client,
        context,
        format!("globalThis.__aadControlV1.confirm({args})"),
    )?)?;
    let session = context.session.as_deref();
    let element = run(
        client,
        session,
        "Runtime.evaluate",
        json!({"expression": format!("globalThis.__aadControlV1.element({args})"),
               "contextId": context.id, "returnByValue": false}),
    )?;
    let object = element["result"]["objectId"]
        .as_str()
        .filter(|_| element["result"]["subtype"] == "node")
        .ok_or_else(|| error("CONTROL.STALE_TARGET", "the file input was replaced"))?
        .to_string();
    let result = (|| {
        context.check_input(client)?;
        action_context.commit()?;
        let result = set_file_input(client, session, &object, files)?;
        if node["directory"] != true {
            return Ok(result);
        }
        let deadline = Instant::now() + action_context.remaining()?.min(Duration::from_secs(5));
        loop {
            let state = eval(
                client,
                context,
                format!("globalThis.__aadControlV1.directory_result({args})"),
            )
            .and_then(checked)
            .map_err(|err| err.with_effect("unknown"))?;
            if state["ready"] == true {
                if state["manifest"] != node["directory_manifest"] {
                    return Err(error(
                        "BROWSER.DIRECTORY_MISMATCH",
                        "the selected paths and sizes do not match the granted snapshot",
                    )
                    .with_effect("unknown"));
                }
                return Ok(
                    json!({"submitted":true,"native_operation":"DOM.setFileInputFiles","directory":true,"files":state["files"]}),
                );
            }
            action_context.remaining()?;
            if Instant::now() >= deadline {
                return Err(error(
                    "BROWSER.DIRECTORY_UNCONFIRMED",
                    "directory selection was dispatched but its FileList could not be confirmed",
                )
                .with_effect("unknown"));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    })();
    let _ = run(
        client,
        session,
        "Runtime.releaseObject",
        json!({"objectId": object}),
    );
    result
}

fn set_file_input(
    client: &mut Client,
    session: Option<&str>,
    object: &str,
    files: &[String],
) -> Result<Value> {
    run(
        client,
        session,
        "DOM.setFileInputFiles",
        json!({"files": files, "objectId": object}),
    )
    .map_err(|e| e.with_effect("unknown"))?;
    Ok(
        json!({"submitted": true, "native_operation": "DOM.setFileInputFiles", "files": files.len()}),
    )
}

/// Navigation of the observed page, after confirming the document is the one observed.
fn page(
    client: &mut Client,
    context: &Ctx,
    args: &Value,
    action: &Action,
    action_context: &crate::Context,
) -> Result<Value> {
    checked(eval(
        client,
        context,
        format!("globalThis.__aadControlV1.confirm({args})"),
    )?)?;
    let step = match action {
        Action::Back {} => Some(-1),
        Action::Forward {} => Some(1),
        _ => None,
    };
    let entry = match step {
        Some(step) => {
            let history = command(client, "Page.getNavigationHistory", json!({}))?;
            let index = history["currentIndex"].as_i64().unwrap_or(0) + step;
            let entry = usize::try_from(index)
                .ok()
                .and_then(|index| history["entries"].as_array()?.get(index).cloned());
            Some(entry.ok_or_else(|| {
                error(
                    "CONTROL.ACTION_UNSUPPORTED",
                    "there is no page in that direction of the history",
                )
            })?)
        }
        None => None,
    };
    if let (Some(input), Some(entry)) = (&context.input, &entry) {
        input
            .access
            .check_document(entry["url"].as_str().unwrap_or_default())?;
    }
    // Site data belongs to the page's origin; an opaque one has none to clear.
    let origin = match action {
        Action::ClearSiteData {} => {
            let tree = command(client, "Page.getFrameTree", json!({}))?;
            let origin = tree["frameTree"]["frame"]["securityOrigin"]
                .as_str()
                .filter(|o| o.starts_with("http://") || o.starts_with("https://"))
                .ok_or_else(|| {
                    error(
                        "CONTROL.ACTION_UNSUPPORTED",
                        "only an http or https page has site data to clear",
                    )
                })?;
            Some(origin.to_string())
        }
        _ => None,
    };
    context.check_input(client)?;
    action_context.commit()?;
    let unknown = |e: AutomationError| e.with_effect("unknown");
    let operation = match action {
        Action::Navigate { url } => {
            let result = command(client, "Page.navigate", json!({"url": url})).map_err(unknown)?;
            if let Some(text) = result["errorText"].as_str().filter(|t| !t.is_empty()) {
                return Err(error("BROWSER.NAVIGATION_FAILED", text).with_effect("contextual"));
            }
            "Page.navigate"
        }
        Action::Back {} | Action::Forward {} => {
            let entry = entry.expect("looked up above");
            command(
                client,
                "Page.navigateToHistoryEntry",
                json!({"entryId": entry["id"]}),
            )
            .map_err(unknown)?;
            "Page.navigateToHistoryEntry"
        }
        Action::Reload {} => {
            command(client, "Page.reload", json!({})).map_err(unknown)?;
            "Page.reload"
        }
        Action::Emulate {
            preset,
            color_scheme,
        } => {
            emulate(client, *preset, *color_scheme).map_err(unknown)?;
            return Ok(
                json!({"submitted": true, "native_operation": "Emulation.setDeviceMetricsOverride",
                    "preset": preset, "color_scheme": color_scheme,
                    "lasts": "while this session's connection to the page lasts"}),
            );
        }
        Action::ClearSiteData {} => {
            let origin = origin.expect("looked up above");
            run(
                client,
                None,
                "Storage.clearDataForOrigin",
                json!({"origin": origin, "storageTypes": SITE_DATA}),
            )
            .map_err(unknown)?;
            return Ok(
                json!({"submitted": true, "native_operation": "Storage.clearDataForOrigin",
                    "origin": origin, "cleared": SITE_DATA}),
            );
        }
        _ => unreachable!("only page actions reach here"),
    };
    Ok(json!({"submitted": true, "native_operation": operation}))
}

/// What clear_site_data removes for the page's origin.
const SITE_DATA: &str = "cookies,local_storage,indexeddb,cache_storage,service_workers,file_systems,websql,shared_storage,storage_buckets";

/// Viewport, scale, mobile mode and touch for each device class: preset
/// names only, so no caller supplies a size or position.
fn emulate(
    client: &mut Client,
    preset: Option<crate::DevicePreset>,
    color_scheme: Option<crate::ColorScheme>,
) -> Result<()> {
    use crate::DevicePreset::*;
    let device = |width: u32, height: u32, scale: f64, mobile: bool| json!({"width": width, "height": height, "deviceScaleFactor": scale, "mobile": mobile});
    match preset {
        None => {}
        Some(Reset) => {
            command(client, "Emulation.clearDeviceMetricsOverride", json!({}))?;
            command(
                client,
                "Emulation.setTouchEmulationEnabled",
                json!({"enabled": false}),
            )?;
            if color_scheme.is_none() {
                command(
                    client,
                    "Emulation.setEmulatedMedia",
                    json!({"features": []}),
                )?;
            }
        }
        Some(preset) => {
            let (metrics, touch) = match preset {
                Desktop => (device(1366, 768, 1.0, false), false),
                Tablet => (device(820, 1180, 2.0, true), true),
                Mobile => (device(390, 844, 3.0, true), true),
                Reset => unreachable!(),
            };
            command(client, "Emulation.setDeviceMetricsOverride", metrics)?;
            let mut touch_params = json!({"enabled": touch});
            if touch {
                touch_params["maxTouchPoints"] = json!(5);
            }
            command(client, "Emulation.setTouchEmulationEnabled", touch_params)?;
        }
    }
    if let Some(scheme) = color_scheme {
        let value = match scheme {
            crate::ColorScheme::Light => "light",
            crate::ColorScheme::Dark => "dark",
            crate::ColorScheme::NoPreference => "",
        };
        command(
            client,
            "Emulation.setEmulatedMedia",
            json!({"features": [{"name": "prefers-color-scheme", "value": value}]}),
        )?;
    }
    Ok(())
}

impl Drop for BrowserBackend {
    fn drop(&mut self) {
        self.close();
    }
}

fn checked(value: Value) -> Result<Value> {
    if value["error"] == "CONTROL.FILL_CONFLICT" {
        return Err(error(
            "CONTROL.FILL_CONFLICT",
            "editable text changed or could not be verified in full; review the field before replacing it",
        )
        .with_retryable(false)
        .with_detail("dispatched", json!(false)));
    }
    if let Some(code) = value["error"].as_str() {
        Err(error(
            code,
            "browser node was replaced, protected or no longer supports the action",
        )
        .with_effect(if value["effect"] == "contextual" {
            "contextual"
        } else {
            "not_applied"
        }))
    } else {
        Ok(value)
    }
}

const ALT: u32 = 1;
const CTRL: u32 = 2;
const META: u32 = 4;
const SHIFT: u32 = 8;

/// One key press as CDP dispatches it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct KeyPress {
    key: String,
    code: String,
    virtual_key: u32,
    modifiers: u32,
    /// What the key types, if anything: a keypress and an input event follow.
    text: Option<String>,
}

/// The key a US layout types `character` with, and whether it needs Shift.
fn us_key(character: char) -> Option<(String, String, u32, bool)> {
    const SHIFTED_DIGITS: &str = ")!@#$%^&*(";
    const PUNCTUATION: [(char, char, &str, u32); 11] = [
        ('-', '_', "Minus", 189),
        ('=', '+', "Equal", 187),
        ('[', '{', "BracketLeft", 219),
        (']', '}', "BracketRight", 221),
        ('\\', '|', "Backslash", 220),
        (';', ':', "Semicolon", 186),
        ('\'', '"', "Quote", 222),
        (',', '<', "Comma", 188),
        ('.', '>', "Period", 190),
        ('/', '?', "Slash", 191),
        ('`', '~', "Backquote", 192),
    ];
    let named = |key: &str, code: &str, vk: u32, shift: bool| {
        Some((key.to_string(), code.to_string(), vk, shift))
    };
    match character {
        'a'..='z' => {
            let upper = character.to_ascii_uppercase();
            named(
                &character.to_string(),
                &format!("Key{upper}"),
                upper as u32,
                false,
            )
        }
        'A'..='Z' => named(
            &character.to_string(),
            &format!("Key{character}"),
            character as u32,
            true,
        ),
        '0'..='9' => named(
            &character.to_string(),
            &format!("Digit{character}"),
            character as u32,
            false,
        ),
        ' ' => named(" ", "Space", 32, false),
        '\n' | '\r' => named("Enter", "Enter", 13, false),
        '\t' => named("Tab", "Tab", 9, false),
        _ => {
            if let Some(digit) = SHIFTED_DIGITS.find(character) {
                return named(
                    &character.to_string(),
                    &format!("Digit{digit}"),
                    '0' as u32 + digit as u32,
                    true,
                );
            }
            PUNCTUATION
                .iter()
                .find(|(plain, shifted, _, _)| *plain == character || *shifted == character)
                .and_then(|(plain, _, code, vk)| {
                    named(&character.to_string(), code, *vk, *plain != character)
                })
        }
    }
}

/// The press that types `character` on a US layout, with its text.
fn typed_key(character: char) -> Option<KeyPress> {
    let (key, code, virtual_key, shift) = us_key(character)?;
    let text = match character {
        '\n' | '\r' => Some("\r".to_string()),
        '\t' => None,
        other => Some(other.to_string()),
    };
    Some(KeyPress {
        key,
        code,
        virtual_key,
        modifiers: if shift { SHIFT } else { 0 },
        text,
    })
}

/// A chord for the focused element. These are renderer events: page editors
/// may use Ctrl+K/S and other letters without invoking browser accelerators.
/// OS modifiers and function keys still use the bounded set supported here.
fn key_chord(keys: &[String]) -> Result<KeyPress> {
    let mut modifiers: u32 = 0;
    let mut primary = None;
    for key in keys {
        match key.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => modifiers |= CTRL,
            "alt" | "option" => modifiers |= ALT,
            "meta" | "command" | "cmd" | "win" | "super" => modifiers |= META,
            "shift" => modifiers |= SHIFT,
            _ => {
                if primary.replace(key.as_str()).is_some() {
                    return Err(error(
                        "CONTROL.INVALID_REQUEST",
                        "key requires one primary key",
                    ));
                }
            }
        }
    }
    let key =
        primary.ok_or_else(|| error("CONTROL.INVALID_REQUEST", "key requires a primary key"))?;
    let lower = key.to_ascii_lowercase();
    let named: Option<(&str, u32)> = match lower.as_str() {
        "enter" | "return" => Some(("Enter", 13)),
        "tab" => Some(("Tab", 9)),
        "escape" | "esc" => Some(("Escape", 27)),
        "backspace" => Some(("Backspace", 8)),
        "delete" | "del" => Some(("Delete", 46)),
        "insert" => Some(("Insert", 45)),
        "arrowleft" | "left" => Some(("ArrowLeft", 37)),
        "arrowright" | "right" => Some(("ArrowRight", 39)),
        "arrowup" | "up" => Some(("ArrowUp", 38)),
        "arrowdown" | "down" => Some(("ArrowDown", 40)),
        "home" => Some(("Home", 36)),
        "end" => Some(("End", 35)),
        "pageup" => Some(("PageUp", 33)),
        "pagedown" => Some(("PageDown", 34)),
        "space" | "spacebar" => Some((" ", 32)),
        // F2 edits a grid cell; every other function key is the browser's.
        "f2" => Some(("F2", 113)),
        _ => None,
    };
    let character = (key.chars().count() == 1)
        .then(|| key.chars().next().unwrap())
        .filter(|c| us_key(*c).is_some() && !c.is_control());
    let refuse = || {
        Err(error(
            "CONTROL.ACTION_UNSUPPORTED",
            format!(
                "{} is not a supported element-scoped key; only supported editing, \
                 page shortcuts and navigation keys are sent",
                keys.join("+")
            ),
        ))
    };
    if modifiers & (ALT | META) != 0 {
        return refuse();
    }
    let navigation = matches!(
        named.map(|(k, _)| k),
        Some("ArrowLeft" | "ArrowRight" | "ArrowUp" | "ArrowDown" | "Home" | "End")
    );
    let allowed = match (modifiers & CTRL != 0, modifiers & SHIFT != 0) {
        (false, _) => named.is_some() || character.is_some(),
        // Tab switching has explicit page actions. Letter shortcuts also
        // belong to page editors and are delivered without browser fallback.
        (true, false) => {
            navigation
                || matches!(
                    named.map(|(k, _)| k),
                    Some("Enter" | "Backspace" | "Delete" | " ")
                )
                || character.is_some_and(|c| c.is_ascii_alphabetic())
        }
        (true, true) => navigation || character.is_some_and(|c| c.is_ascii_alphabetic()),
    };
    if !allowed {
        return refuse();
    }
    if let Some((name, vk)) = named {
        let code = if name == " " { "Space" } else { name };
        let text = (modifiers & CTRL == 0)
            .then(|| match name {
                "Enter" => Some("\r".to_string()),
                " " => Some(" ".to_string()),
                _ => None,
            })
            .flatten();
        return Ok(KeyPress {
            key: name.into(),
            code: code.into(),
            virtual_key: vk,
            modifiers,
            text,
        });
    }
    let character = character.expect("allowed keys are named or typed");
    // With Ctrl, a letter names its key: Ctrl+A is Ctrl+a, not Ctrl+Shift+a.
    let character = if modifiers & CTRL != 0 {
        character.to_ascii_lowercase()
    } else {
        character
    };
    let (mut key, code, virtual_key, shift) = us_key(character).unwrap();
    if shift {
        modifiers |= SHIFT;
    }
    if modifiers & SHIFT != 0 && !shift {
        // Shift+1 types "!": the key's shifted character, as the layout has it.
        if let Some(shifted) = (' '..='~').find(|c| {
            us_key(*c).is_some_and(|(_, other, _, needs_shift)| other == code && needs_shift)
        }) {
            key = shifted.to_string();
        }
    }
    let text = (modifiers & CTRL == 0).then(|| key.clone());
    Ok(KeyPress {
        key,
        code,
        virtual_key,
        modifiers,
        text,
    })
}

/// Native virtual key 0 makes Chromium set skip_if_unhandled. This bypasses
/// browser accelerators both before renderer dispatch and after an unhandled
/// renderer event, while preserving trusted DOM key/code/modifier fields.
fn key_event(press: &KeyPress, release: bool) -> Value {
    let mut event = json!({"type": if release {"keyUp"} else if press.text.is_some() {"keyDown"} else {"rawKeyDown"},
        "key": press.key, "code": press.code, "windowsVirtualKeyCode": press.virtual_key,
        "nativeVirtualKeyCode": 0, "modifiers": press.modifiers});
    if !release {
        if let Some(text) = &press.text {
            event["text"] = json!(text);
            event["unmodifiedText"] = json!(text);
        }
    }
    event
}

/// Even a timed-out dispatch may already have pressed a key. A short cleanup
/// budget permits release after the request deadline; it never permits more
/// typing, and the original deadline is restored afterwards.
fn press(
    client: &mut Client,
    press: &KeyPress,
    deadline: Instant,
    hold_ms: Option<u64>,
    context: &crate::Context,
    verify: impl Fn(&mut Client) -> Result<()>,
) -> Result<()> {
    hold_preflight(context, hold_ms)?;
    let pressed = command(client, "Input.dispatchKeyEvent", key_event(press, false))
        .map_err(|e| e.with_effect("unknown"))
        .and_then(|_| wait_hold(client, hold_ms, context, verify));
    if pressed.is_err() {
        client.set_deadline(Instant::now() + INPUT_CLEANUP);
    }
    let released = command(client, "Input.dispatchKeyEvent", key_event(press, true))
        .map_err(|e| e.with_effect("unknown"));
    let cleared = if released.is_ok() {
        true
    } else if pressed.is_ok() {
        client.set_deadline(Instant::now() + INPUT_CLEANUP);
        command(client, "Input.dispatchKeyEvent", key_event(press, true)).is_ok()
    } else {
        false
    };
    client.set_deadline(deadline);
    pressed
        .and(released)
        .map_err(|e| e.with_detail("key_released", json!(cleared)))?;
    Ok(())
}

/// What a typing request sends, character by character, checked before
/// anything is sent: a character a US layout cannot type refuses the whole text.
enum Keystrokes {
    Presses(Vec<KeyPress>),
    Text(Vec<String>),
}

fn keystrokes(text: &str, mode: Option<crate::TypeMode>) -> Result<Keystrokes> {
    match mode {
        None | Some(crate::TypeMode::Unicode) => Ok(Keystrokes::Text(
            text.chars().map(|c| c.to_string()).collect(),
        )),
        Some(crate::TypeMode::Keys) => text
            .chars()
            .map(|character| {
                typed_key(character).ok_or_else(|| {
                    error(
                        "CONTROL.INVALID_REQUEST",
                        format!(
                            "character {character:?} has no key on a US layout; use mode \
                             unicode or fill"
                        ),
                    )
                    .with_detail("character", json!(character.to_string()))
                })
            })
            .collect::<Result<Vec<_>>>()
            .map(Keystrokes::Presses),
    }
}

/// Focus the observed element, confirm the keystrokes would reach it, then
/// send a chord or type text, re-confirming focus between characters.
fn keyboard(
    client: &mut Client,
    context: &Ctx,
    args: &Value,
    action: &Action,
    action_context: &crate::Context,
) -> Result<Value> {
    let hold_ms = match action {
        Action::Key { hold_ms, .. } => *hold_ms,
        _ => None,
    };
    hold_preflight(action_context, hold_ms)?;
    let strokes = match action {
        Action::Key { keys, .. } => Keystrokes::Presses(vec![key_chord(keys)?]),
        Action::TypeText { text, mode, .. } => keystrokes(text, *mode)?,
        _ => unreachable!("only keyboard actions reach here"),
    };
    context.check_input(client)?;
    action_context.commit()?;
    checked(
        eval(
            client,
            context,
            format!("globalThis.__aadControlV1.act({args})"),
        )
        .map_err(|e| e.with_effect("unknown"))?,
    )?;
    let focused = |client: &mut Client, effect: &str| -> Result<()> {
        context
            .check_input(client)
            .map_err(|e| e.with_effect(effect))?;
        let verify = eval(
            client,
            context,
            format!("globalThis.__aadControlV1.verify({args})"),
        )
        .map_err(|e| e.with_effect(effect))?;
        if verify["ok"] != true {
            return Err(error(
                "CONTROL.FOCUS_LOST",
                "keyboard focus left the observed element, or its document changed",
            )
            .with_effect(effect));
        }
        Ok(())
    };
    focused(client, "contextual")?;
    let (count, operation) = match &strokes {
        Keystrokes::Presses(presses) => (presses.len(), "Input.dispatchKeyEvent"),
        Keystrokes::Text(chunks) => (chunks.len(), "Input.insertText"),
    };
    for index in 0..count {
        if index > 0 {
            // Typing stops where focus moved: later keys would land elsewhere.
            focused(client, "contextual").map_err(|e| e.with_detail("typed", json!(index)))?;
        }
        action_context.commit()?;
        match &strokes {
            Keystrokes::Presses(presses) => press(
                client,
                &presses[index],
                Instant::now() + action_context.remaining()?,
                hold_ms,
                action_context,
                |client| focused(client, "unknown"),
            )?,
            Keystrokes::Text(chunks) => {
                command(client, "Input.insertText", json!({"text": chunks[index]}))
                    .map_err(|e| e.with_effect("unknown"))?;
            }
        }
    }
    Ok(
        json!({"submitted": true, "native_operation": operation, "trusted_event": true,
        "keystrokes": count}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_input_queries_cannot_outlive_their_dispatch_permission() {
        let action = crate::Context::new(Duration::from_secs(1), true);
        let result = input_boundary(Some(&action), || {
            action.cancel();
            Ok(())
        });
        assert_eq!(result.unwrap_err().code, "CONTROL.CANCELLED");
        let result = input_boundary(Some(&action), || {
            panic!("cancelled input must not even query")
        });
        assert_eq!(result.unwrap_err().code, "CONTROL.CANCELLED");
        let action = crate::Context::new(Duration::from_millis(2), true);
        let result = input_boundary(Some(&action), || {
            std::thread::sleep(Duration::from_millis(4));
            Ok(())
        });
        assert_eq!(result.unwrap_err().code, "CONTROL.TIMEOUT");
    }

    #[test]
    fn input_grants_recheck_ancestor_urls_and_identity_between_events() {
        let frame = |id: &str, url: &str, parent: Option<&str>| {
            (
                id.to_string(),
                FrameEntry {
                    session: None,
                    frame: json!({"id":id,"url":url,"loaderId":format!("loader-{id}")}),
                    parent: parent.map(String::from),
                    root: parent.is_none(),
                },
            )
        };
        let frames = vec![
            frame("main", "https://example.test/", None),
            frame("child", "about:srcdoc", Some("main")),
        ];
        let guard = InputAccess::new(Default::default(), &frames, "child").unwrap();
        let mut current = frames.clone();
        current[0].1.frame["url"] = json!("https://example.test/another#state");
        assert!(guard.validate(&current).is_ok());
        current[0].1.frame["url"] = json!("chrome://settings/");
        assert_eq!(guard.validate(&current).unwrap_err().code, "POLICY.DENIED");
        current = frames.clone();
        current[0].1.frame["loaderId"] = json!("replaced");
        assert_eq!(
            guard.validate(&current).unwrap_err().code,
            "CONTROL.STALE_TARGET"
        );
        current = frames.clone();
        current[1].1.parent = None;
        assert_eq!(
            guard.validate(&current).unwrap_err().code,
            "CONTROL.STALE_TARGET"
        );
        current = frames.clone();
        current[1].1.session = Some("replacement-renderer".into());
        assert_eq!(
            guard.validate(&current).unwrap_err().code,
            "CONTROL.STALE_TARGET"
        );
        current.pop();
        assert_eq!(
            guard.validate(&current).unwrap_err().code,
            "CONTROL.STALE_TARGET"
        );
    }

    #[test]
    fn a_slow_hold_verification_cannot_hide_cancellation_or_deadline() {
        let context = crate::Context::new(Duration::from_secs(1), true);
        let result = wait_hold(&mut (), Some(1), &context, |_| {
            context.cancel();
            std::thread::sleep(Duration::from_millis(2));
            Ok(())
        });
        assert_eq!(result.unwrap_err().code, "CONTROL.CANCELLED");
        let context = crate::Context::new(Duration::from_millis(2), true);
        let result = wait_hold(&mut (), Some(1), &context, |_| {
            std::thread::sleep(Duration::from_millis(4));
            Ok(())
        });
        assert_eq!(result.unwrap_err().code, "CONTROL.TIMEOUT");
    }

    #[test]
    fn browser_document_grants_cover_embedding_frames_without_blocking_unrelated_siblings() {
        let backend = BrowserBackend::new(0);
        let frame = |id: &str, url: &str, parent: Option<&str>| {
            (
                id.to_string(),
                FrameEntry {
                    session: None,
                    frame: json!({"id":id,"url":url}),
                    parent: parent.map(String::from),
                    root: parent.is_none(),
                },
            )
        };
        let mut frames = vec![
            frame("main", "https://example.test/", None),
            frame("permitted", "about:srcdoc", Some("main")),
            frame("private", "file:///synthetic-ungranted.html", Some("main")),
            frame("nested", "https://example.test/child", Some("private")),
        ];
        assert!(backend.check_frame_access(&frames, "permitted").is_ok());
        assert_eq!(
            backend
                .check_frame_access(&frames, "private")
                .unwrap_err()
                .code,
            "POLICY.DENIED"
        );
        assert_eq!(
            backend
                .check_frame_access(&frames, "nested")
                .unwrap_err()
                .code,
            "POLICY.DENIED"
        );
        frames[0].1.frame["url"] = json!("chrome://settings/");
        assert_eq!(
            backend
                .check_frame_access(&frames, "permitted")
                .unwrap_err()
                .code,
            "POLICY.DENIED"
        );
        frames[0].1.frame["url"] = json!("https://example.test/");
        frames[1].1.parent = Some("missing".into());
        assert_eq!(
            backend
                .check_frame_access(&frames, "permitted")
                .unwrap_err()
                .code,
            "CONTROL.STALE_TARGET"
        );
        frames[1].1.parent = Some("permitted".into());
        assert_eq!(
            backend
                .check_frame_access(&frames, "permitted")
                .unwrap_err()
                .code,
            "CONTROL.STALE_TARGET"
        );
    }

    #[test]
    fn private_shadow_discovery_follows_nested_roots_and_fails_closed_at_its_bound() {
        let tree = json!({"children":[{"shadowRoots":[
            {"shadowRootType":"closed","backendNodeId":7,"children":[
                {"shadowRoots":[{"shadowRootType":"closed","backendNodeId":9}]}
            ]},
            {"shadowRootType":"open","backendNodeId":11}
        ]}],"contentDocument":{"shadowRoots":[{"shadowRootType":"closed","backendNodeId":13}]}});
        assert_eq!(closed_root_ids(&tree).unwrap(), vec![7, 9]);
        assert!(closed_root_ids(&json!({"shadowRootType":"closed"})).is_err());
        assert_eq!(
            closed_root_ids(&json!({"children":vec![json!({});20_000]}))
                .unwrap_err()
                .code,
            "CONTROL.ACTION_UNSUPPORTED"
        );
    }

    #[test]
    fn isolation_requires_the_browser_command_line_not_a_page_claim() {
        for switch in ["--headless", "--headless=new", "--headless=old"] {
            assert!(verified_headless(
                &json!({"arguments":["chromium",switch,"--enable-automation"]})
            ));
        }
        for untrusted in [
            json!({"userAgent":"HeadlessChrome", "headless":true}),
            json!({"arguments":["--headless=new"]}),
            json!({"arguments":["chromium","--","--headless=new"]}),
            json!({"arguments":["chromium","--headless=false"]}),
            json!({"arguments":["chromium","--headless=new","--headless=unknown"]}),
            json!({"arguments":["chromium","--enable-automation"]}),
        ] {
            assert!(!verified_headless(&untrusted), "{untrusted}");
        }
        assert!(browser_input_keys(&json!({})).is_err());
    }

    #[test]
    fn headless_and_unknown_attachments_share_an_instance_lock_and_fallback_owns_desktop() {
        let id = uuid::Uuid::new_v4().to_string();
        let another = uuid::Uuid::new_v4().to_string();
        let desktop = format!("test-desktop-{id}");
        let keys = |instance: &str, headless: bool| {
            let mut keys = browser_input_keys(
                &json!({"metadata":{"browser_instance_id":instance,"headless_input":headless}}),
            )
            .unwrap();
            assert_eq!(keys.contains(&"desktop-input".to_string()), !headless);
            // Real filesystem locks, in a unique desktop namespace so this
            // non-GUI unit test cannot block someone else's foreground work.
            for key in &mut keys {
                if key == "desktop-input" {
                    *key = desktop.clone();
                }
            }
            keys
        };
        let session = || crate::Session::new(Vec::new(), crate::Policy::default());
        let unknown = session();
        let confirmed = session();
        let independent = session();
        unknown.input_leases(&keys(&id, false)).unwrap();
        assert_eq!(
            confirmed.input_leases(&keys(&id, true)).err().unwrap().code,
            "CONTROL.RESOURCE_BUSY"
        );
        independent.input_leases(&keys(&another, true)).unwrap();
        unknown.close();
        crate::lease::once_released(|| confirmed.input_leases(&keys(&id, true))).unwrap();
        let retried = session();
        assert_eq!(
            retried.input_leases(&keys(&id, false)).err().unwrap().code,
            "CONTROL.RESOURCE_BUSY"
        );

        let native = session();
        native.input_lease(&desktop).unwrap();
        let fresh = uuid::Uuid::new_v4().to_string();
        let fallback = session();
        assert_eq!(
            fallback
                .input_leases(&keys(&fresh, false))
                .err()
                .unwrap()
                .code,
            "CONTROL.RESOURCE_BUSY"
        );
        // Losing desktop acquisition releases the newly taken instance lock.
        let isolated = session();
        crate::lease::once_released(|| isolated.input_leases(&keys(&fresh, true))).unwrap();
    }
    #[test]
    fn unknown_element_scope_tokens_never_fall_back_to_html_ids() {
        let backend = BrowserBackend::new(0);
        let failure = backend
            .observe_scope(
                &json!({"page_id":"page", "frame_id":"frame"}),
                "aad:browser-scope:unknown",
                100,
                Duration::from_millis(50),
            )
            .unwrap_err();
        assert_eq!(failure.code, "CONTROL.STALE_TARGET");
    }

    #[test]
    fn close_revokes_port_while_page_connection_is_busy() {
        let backend = std::sync::Arc::new(BrowserBackend::new(9222));
        let pages = backend.pages.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let closing = backend.clone();
        let worker = std::thread::spawn(move || {
            closing.close();
            tx.send(()).unwrap();
        });
        let completed = rx.recv_timeout(Duration::from_secs(1));
        drop(pages);
        worker.join().unwrap();
        completed.expect("close must not wait for a stalled page command");
        assert_eq!(backend.attached_port(), None);
        assert!(backend.closed.load(Ordering::SeqCst));
    }

    #[test]
    fn downloads_follow_the_browser_events_and_stay_bounded() {
        let directory = std::env::temp_dir().join(format!("aad-dl-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("report.txt"), "body").unwrap();
        let mut downloads = Downloads {
            launched: true,
            routed: true,
            directory: Some(directory.clone()),
            ..Default::default()
        };
        assert_eq!(downloads.answer()["tracking"], true);
        let attached = Downloads::default();
        assert_eq!(attached.answer()["tracking"], false);
        assert_eq!(
            attached.answer()["reason"],
            "attached browser: downloads are not redirected"
        );
        downloads.apply(&json!({"method": DOWNLOAD_BEGIN, "params": {"guid": "g1",
            "url": "http://127.0.0.1/download", "suggestedFilename": "report.txt"}}));
        downloads.apply(
            &json!({"method": DOWNLOAD_PROGRESS, "params": {"guid": "g1",
            "receivedBytes": 2, "totalBytes": 4, "state": "inProgress"}}),
        );
        assert_eq!(downloads.items[0]["state"], "in_progress");
        assert!(downloads.items[0]["path"].is_null());
        downloads.apply(
            &json!({"method": DOWNLOAD_PROGRESS, "params": {"guid": "g1",
            "receivedBytes": 4, "totalBytes": 4, "state": "completed"}}),
        );
        let item = &downloads.answer()["downloads"][0];
        assert_eq!(item["state"], "completed");
        assert_eq!(item["received_bytes"], 4);
        assert_eq!(item["path"], json!(directory.join("report.txt")));
        // A progress event for an unknown download is ignored.
        downloads.apply(
            &json!({"method": DOWNLOAD_PROGRESS, "params": {"guid": "nope", "state": "completed"}}),
        );
        for n in 0..MAX_DOWNLOADS + 5 {
            downloads
                .apply(&json!({"method": DOWNLOAD_BEGIN, "params": {"guid": format!("x{n}")}}));
        }
        assert_eq!(downloads.items.len(), MAX_DOWNLOADS);
        assert_ne!(downloads.items[0]["guid"], "g1");
        std::fs::remove_dir_all(directory).unwrap();
    }
    #[test]
    fn a_blocked_page_shows_only_its_dialog_and_offers_only_answers() {
        let dialog = json!({"dialog_id": "d1", "type": "prompt", "message": "Your name?",
            "default_prompt": "guest", "url": "http://127.0.0.1/"});
        let snapshot = dialog_snapshot("p", "f", true, &dialog);
        let nodes = snapshot["nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0]["role"], "alertdialog");
        assert_eq!(nodes[0]["value"], "guest");
        assert_eq!(nodes[0]["actions"], json!(["accept", "dismiss"]));
        assert_eq!(snapshot["metadata"]["dialog_id"], "d1");
        assert_eq!(snapshot["truncated"], false);
        let alert = dialog_snapshot(
            "p",
            "f",
            true,
            &json!({"dialog_id": "d2", "type": "alert", "message": "Hi", "default_prompt": ""}),
        );
        assert!(alert["nodes"][0]["value"].is_null());
        let refused = dialog_open(&dialog);
        assert_eq!(refused.code, "CONTROL.DIALOG_OPEN");
        assert_eq!(refused.effect, "not_applied");
        assert_eq!(refused.details["dialog"]["message"], "Your name?");
        assert_eq!(
            cdp_error(aad_browser::cdp::CdpError::Interrupted(
                DIALOG_OPENING.into()
            ))
            .code,
            "CONTROL.DIALOG_OPEN"
        );
        let lost = cdp_error(aad_browser::cdp::CdpError::protocol(
            r#"{"code":-32000,"message":"Cannot find context with specified id"}"#,
        ));
        assert_eq!(
            (lost.code.as_str(), lost.retryable),
            ("BROWSER.CONTEXT_LOST", true)
        );
    }
    #[test]
    fn local_cdp_deadlines_are_control_timeouts() {
        use aad_browser::cdp::CdpError;
        for deadline in [
            CdpError::CommandTimeout,
            CdpError::TransportTimeout("TCP deadline elapsed"),
        ] {
            assert_eq!(cdp_error(deadline).code, "CONTROL.TIMEOUT");
        }
        assert_eq!(
            cdp_error(CdpError::protocol("command deadline elapsed")).code,
            "BROWSER.CDP_ERROR"
        );
    }
    #[test]
    fn keys_are_allowlisted_without_arbitrary_cdp_parameters() {
        let chord =
            |keys: &[&str]| key_chord(&keys.iter().map(|k| k.to_string()).collect::<Vec<_>>());
        assert_eq!(
            chord(&["ctrl", "a"]).unwrap(),
            KeyPress {
                key: "a".into(),
                code: "KeyA".into(),
                virtual_key: 65,
                modifiers: CTRL,
                text: None
            }
        );
        let enter = chord(&["Enter"]).unwrap();
        assert_eq!((enter.virtual_key, enter.text.as_deref()), (13, Some("\r")));
        // Editing shortcuts scoped to the focused element.
        for keys in [
            &["ctrl", "c"][..],
            &["ctrl", "v"],
            &["ctrl", "x"],
            &["ctrl", "z"],
            &["ctrl", "shift", "z"],
            &["ctrl", "k"],
            &["ctrl", "s"],
            &["ctrl", "t"],
            &["ctrl", "w"],
            &["ctrl", "shift", "n"],
            &["ctrl", "shift", "i"],
            &["shift", "ArrowLeft"],
            &["ctrl", "shift", "End"],
            &["shift", "Tab"],
            &["a"],
            &["shift", "1"],
            &["F2"],
        ] {
            assert!(chord(keys).is_ok(), "{keys:?}");
        }
        let bang = chord(&["shift", "1"]).unwrap();
        assert_eq!((bang.key.as_str(), bang.text.as_deref()), ("!", Some("!")));
        let shifted = chord(&["shift", "a"]).unwrap();
        assert_eq!((shifted.key.as_str(), shifted.modifiers), ("A", SHIFT));
        // OS modifiers and unsupported function keys are still refused.
        for keys in [
            &["ctrl", "Tab"][..],
            &["ctrl", "PageDown"],
            &["F12"],
            &["F5"],
            &["alt", "F4"],
            &["alt", "ArrowLeft"],
            &["meta", "a"],
        ] {
            let refused = chord(keys).unwrap_err();
            assert_eq!(refused.code, "CONTROL.ACTION_UNSUPPORTED", "{keys:?}");
            assert!(refused.message.contains("element-scoped"), "{keys:?}");
        }
        assert!(chord(&["Enter", "Tab"]).is_err());
        assert!(chord(&["ctrl"]).is_err());
    }

    #[test]
    fn page_keys_never_create_native_browser_accelerators() {
        for keys in [["ctrl", "s"], ["ctrl", "k"], ["ctrl", "w"]] {
            let press = key_chord(&keys.map(str::to_string)).unwrap();
            for release in [false, true] {
                let event = key_event(&press, release);
                assert_eq!(event["nativeVirtualKeyCode"], 0);
                assert_eq!(event["windowsVirtualKeyCode"], press.virtual_key);
                assert_eq!(event["modifiers"], CTRL);
                assert!(event.get("text").is_none());
            }
        }
    }

    #[test]
    fn frames_of_child_sessions_join_the_page_tree_with_their_parents() {
        let tree = json!({"frame": {"id": "main", "loaderId": "l"}, "childFrames": [
            {"frame": {"id": "a", "parentId": "main"}, "childFrames": [{"frame": {"id": "a1", "parentId": "a"}}]},
            {"frame": {"id": "b", "parentId": "main"}},
        ]});
        let mut all = Vec::new();
        tree_entries(&tree, None, &mut all);
        let ids: Vec<_> = all.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["main", "a", "a1", "b"]);
        assert!(all[0].1.main() && all[0].1.root);
        assert_eq!(all[2].1.parent.as_deref(), Some("a"));
        assert!(!all[1].1.root);
        // An out-of-process frame's own tree names no parent for its root;
        // the page's record of it does. Its child is new to the page.
        let child = json!({"frame": {"id": "b", "url": "http://other.test/"}, "childFrames": [
            {"frame": {"id": "b1", "parentId": "b"}}]});
        let mut own = Vec::new();
        tree_entries(&child, Some("S1"), &mut own);
        merge_frames(&mut all, own);
        let b = &all.iter().find(|(id, _)| id == "b").unwrap().1;
        assert_eq!(b.session.as_deref(), Some("S1"));
        assert_eq!(b.parent.as_deref(), Some("main"));
        assert!(b.root && !b.main());
        let b1 = &all.iter().find(|(id, _)| id == "b1").unwrap().1;
        assert_eq!(
            (b1.session.as_deref(), b1.parent.as_deref(), b1.root),
            (Some("S1"), Some("b"), false)
        );
        assert_eq!(all.len(), 5);
    }

    #[test]
    fn accessible_roles_and_names_win_unless_internal_ignored_or_empty() {
        let mut node = json!({"role": "textbox", "name": "q"});
        assert!(apply_accessibility(
            &mut node,
            &json!({"role": {"value": "searchbox"}, "name": {"value": "Search"}})
        ));
        assert_eq!(node, json!({"role": "searchbox", "name": "Search"}));
        let mut label = json!({"role": "generic", "name": "Query"});
        assert!(!apply_accessibility(
            &mut label,
            &json!({"role": {"value": "LabelText"}, "name": {"value": ""}})
        ));
        assert_eq!(label, json!({"role": "generic", "name": "Query"}));
        let mut hidden = json!({"role": "button", "name": "x"});
        assert!(!apply_accessibility(
            &mut hidden,
            &json!({"ignored": true, "role": {"value": "none"}})
        ));
        let mut body = json!({"role": "document", "name": ""});
        apply_accessibility(&mut body, &json!({"role": {"value": "generic"}}));
        assert_eq!(body["role"], "document");
    }

    #[test]
    fn protected_nodes_never_import_a_value_derived_accessible_name() {
        let mut node = json!({"role":"textbox","name":"login","value":null,
            "states":{"protected":true}});
        assert!(apply_accessibility(
            &mut node,
            &json!({
                "role":{"value":"button"},"name":{"value":"synthetic-private-value"},
                "value":{"value":"synthetic-private-value"}
            })
        ));
        assert_eq!(node["role"], "button");
        assert_eq!(node["name"], "login");
        assert!(node["value"].is_null());
        assert!(!node.to_string().contains("synthetic-private-value"));
    }

    fn capture() -> Value {
        let mut nodes = vec![
            json!({"node_id": "n0", "role": "document", "name": "", "parent": null}),
            json!({"node_id": "n1", "role": "navigation", "name": "", "parent": "n0", "landmark": true}),
            json!({"node_id": "n2", "role": "link", "name": "Home", "parent": "n1"}),
            json!({"node_id": "n3", "role": "region", "name": "Results", "parent": "n0", "landmark": true}),
            json!({"node_id": "n4", "role": "generic", "name": "", "parent": "n3"}),
            json!({"node_id": "n5", "role": "button", "name": "Buy now", "parent": "n4", "states": {"enabled": true}}),
            json!({"node_id": "n6", "role": "region", "name": "Other", "parent": "n0", "landmark": true}),
            json!({"node_id": "n7", "role": "button", "name": "Buy now", "parent": "n6", "states": {"enabled": false}}),
            json!({"node_id": "n8", "role": "navigation", "name": "", "parent": "n0", "landmark": true}),
        ];
        regions(&mut nodes);
        // Screen order puts Other's button above Results'.
        json!({"nodes": nodes, "order": ["n0", "n1", "n2", "n6", "n7", "n3", "n4", "n5", "n8"]})
    }

    #[test]
    fn landmarks_name_regions_and_nodes_know_theirs() {
        let snapshot = capture();
        let nodes = snapshot["nodes"].as_array().unwrap();
        assert_eq!(nodes[1]["landmark"], "navigation");
        assert_eq!(nodes[8]["landmark"], "navigation (2)");
        assert_eq!(nodes[2]["region"], "navigation");
        assert_eq!(nodes[5]["region"], "Results");
        assert_eq!(nodes[7]["region"], "Other");
        assert!(nodes[0]["region"].is_null() && nodes[3]["region"].is_null());
    }

    #[test]
    fn browser_locators_narrow_by_container_position_text_and_state() {
        let snapshot = capture();
        let find = |locator: Value, expect: crate::Expect| {
            browser_find(&snapshot, &serde_json::from_value(locator).unwrap(), expect)
        };
        let one = crate::Expect::One;
        let ambiguous = find(json!({"role": "button", "name": "Buy now"}), one).unwrap_err();
        assert_eq!(ambiguous.code, "CONTROL.AMBIGUOUS");
        assert_eq!(ambiguous.details["candidates"][0]["region"], "Other");
        let within = find(
            json!({"role": "button", "within": {"name": "Results"}}),
            one,
        )
        .unwrap();
        assert_eq!(within["node_id"], "n5");
        // nth counts top to bottom, so the first is Other's.
        let first = find(json!({"role": "button", "nth": 1}), one).unwrap();
        assert_eq!(
            (first["node_id"].as_str(), first["match_count"].as_u64()),
            (Some("n7"), Some(2))
        );
        assert_eq!(
            find(json!({"role": "button", "nth": "last"}), one).unwrap()["node_id"],
            "n5"
        );
        assert_eq!(
            find(json!({"role": "button", "nth": 3}), crate::Expect::Optional).unwrap()["found"],
            false
        );
        assert_eq!(
            find(json!({"role": "button", "nth": 0}), one)
                .unwrap_err()
                .code,
            "CONTROL.INVALID_REQUEST"
        );
        assert_eq!(
            find(
                json!({"name": "buy", "match": "contains", "states": {"enabled": false}}),
                one
            )
            .unwrap()["node_id"],
            "n7"
        );
        assert_eq!(
            find(json!({"name": "buy"}), crate::Expect::Optional).unwrap()["found"],
            false
        );
        assert_eq!(
            find(
                json!({"role": "link", "within": {"role": "navigation"}}),
                one
            )
            .unwrap_err()
            .code,
            "CONTROL.AMBIGUOUS",
            "two navigation landmarks: within must name one"
        );
        for field in [
            json!({"automation_id": "x"}),
            json!({"near": {"anchor": {"name": "a"}}}),
        ] {
            assert_eq!(
                find(field, one).unwrap_err().code,
                "CONTROL.LOCATOR_UNSUPPORTED"
            );
        }
    }

    #[test]
    fn diagnostic_timeline_bounds_age_capacity_and_connection_generations() {
        let mut history = DiagnosticHistory {
            generation: 1,
            ..Default::default()
        };
        history.record("attached", json!({}));
        history.events.front_mut().unwrap().0 = Instant::now() - Duration::from_secs(301);
        history.prune();
        assert_eq!(history.discarded, 1);
        assert!(history.events.is_empty());
        for _ in 0..130 {
            history.record("navigation", json!({"url":"/login"}));
        }
        assert_eq!(history.events.len(), 128);
        assert_eq!(history.discarded, 3);
        history.record("connection_failure", json!({}));
        history.generation += 1;
        history.record("reconnect_gap", json!({"unobserved_events":"unknown"}));
        let snapshot = history.snapshot("page");
        assert_eq!(snapshot["generation"], 2);
        assert_eq!(snapshot["events"][127]["kind"], "reconnect_gap");
        assert!(snapshot["collection_started_unix_ms"].is_number());
    }

    #[test]
    fn the_network_log_follows_requests_redirects_and_failures_within_its_bound() {
        let mut log = NetworkLog::default();
        let sent = |id: &str, url: &str, at: f64| {
            json!({"method": REQUEST_SENT, "params": {"requestId": id, "type": "Fetch",
                "timestamp": at, "wallTime": 1.0, "request": {"method": "GET", "url": url}}})
        };
        assert!(log.apply(
            "",
            None,
            true,
            &sent("1", "http://a.test/api?token=s3cret&page=2", 1.0)
        ));
        assert!(log.apply(
            "",
            None,
            true,
            &json!({"method": RESPONSE_RECEIVED, "params": {"requestId": "1",
            "response": {"status": 200, "mimeType": "application/json", "fromDiskCache": true}}})
        ));
        assert!(log.apply(
            "",
            None,
            true,
            &json!({"method": LOADING_FINISHED, "params": {"requestId": "1",
            "timestamp": 1.25, "encodedDataLength": 42}})
        ));
        let first = &log.entries[0];
        assert_eq!(first["state"], "finished");
        assert_eq!(first["status"], 200);
        assert_eq!(first["duration_ms"], 250.0);
        assert_eq!(first["from_cache"], true);
        let url = first["url"].as_str().unwrap();
        assert!(!url.contains("s3cret") && url.contains("page=2"), "{url}");
        // A redirect reuses the id: the first hop is closed, a new entry opens.
        log.apply("", None, true, &sent("2", "http://a.test/old", 2.0));
        let mut hop = sent("2", "http://a.test/new", 2.1);
        hop["params"]["redirectResponse"] = json!({"status": 301});
        log.apply("", None, true, &hop);
        log.apply(
            "",
            None,
            true,
            &json!({"method": LOADING_FAILED, "params": {"requestId": "2",
            "timestamp": 2.2, "errorText": "net::ERR_ABORTED", "canceled": true}}),
        );
        assert_eq!(log.entries[1]["state"], "redirected");
        assert_eq!(log.entries[1]["status"], 301);
        assert_eq!(log.entries[2]["state"], "failed");
        assert_eq!(log.entries[2]["error"], "net::ERR_ABORTED");
        assert!(!log.apply(
            "",
            None,
            true,
            &json!({"method": DIALOG_OPENING, "params": {}})
        ));
        for n in 0..MAX_REQUESTS {
            log.apply(
                "",
                None,
                true,
                &sent(&format!("x{n}"), "http://a.test/", 3.0),
            );
        }
        assert_eq!(log.entries.len(), MAX_REQUESTS);
        assert_eq!(log.dropped, 3);
        // Event loss is measured independently of request eviction and the
        // caller's display limit; multiple events can describe one request.
        log.dropped_events += 7;
        let omitted_by_limit = log.entries.len().saturating_sub(2);
        assert_eq!(omitted_by_limit, MAX_REQUESTS - 2);
        assert_eq!(log.dropped_events, 7);
        assert_eq!(log.dropped, 3);
        assert_eq!(log.seen, MAX_REQUESTS as u64 + 3);
    }

    #[test]
    fn network_events_keep_request_ids_and_frame_sources_separate_by_session() {
        let mut log = NetworkLog::default();
        let sent = |frame: Value| {
            json!({"method": REQUEST_SENT, "params": {"requestId": "shared",
                "frameId": frame, "timestamp": 1.0,
                "request": {"method": "GET", "url": "http://a.test/api"}}})
        };
        log.apply("", None, true, &sent(json!("main")));
        log.apply("child", Some("oopif"), true, &sent(json!("nested")));
        log.apply("other", Some("other-frame"), true, &sent(Value::Null));
        log.apply(
            "child",
            Some("oopif"),
            true,
            &json!({"method": RESPONSE_RECEIVED, "params": {"requestId": "shared",
                "response": {"status": 200}}}),
        );
        log.apply(
            "",
            None,
            true,
            &json!({"method": LOADING_FAILED, "params": {"requestId": "shared",
                "timestamp": 1.1}}),
        );
        log.apply(
            "child",
            Some("oopif"),
            true,
            &json!({"method": LOADING_FINISHED, "params": {"requestId": "shared",
                "timestamp": 1.5}}),
        );
        log.apply("", None, true, &sent(Value::Null));

        assert_eq!(log.entries[0]["frame_id"], "main");
        assert_eq!(log.entries[0]["state"], "failed");
        assert!(log.entries[0]["status"].is_null());
        assert_eq!(log.entries[1]["frame_id"], "nested");
        assert_eq!(log.entries[1]["state"], "finished");
        assert_eq!(log.entries[1]["status"], 200);
        assert_eq!(log.entries[1]["duration_ms"], 500.0);
        assert!(log.entries[2]["frame_id"].is_null());
        assert_eq!(
            request_or_session_frame(&log.entries[2]),
            Some("other-frame")
        );
        assert_eq!(log.verified_source(&log.entries[2]), (None, true));
        assert_eq!(log.entries[2]["state"], "pending");
        assert!(log.entries[3]["frame_id"].is_null());
    }

    #[test]
    fn network_sources_follow_only_verified_initiators_in_the_same_session() {
        let mut log = NetworkLog::default();
        let sent = |id: &str, frame: Option<&str>, initiator: Option<&str>| {
            json!({"method": REQUEST_SENT, "params": {"requestId": id, "frameId": frame,
                "initiator": {"requestId": initiator},
                "request": {"method": "GET", "url": "http://a.test/api"}}})
        };
        let preflight = sent("preflight", None, Some("fetch"));
        let fetch = sent("fetch", Some("inner"), None);
        log.apply("child", Some("outer"), true, &preflight);
        log.apply("other-session", Some("other"), true, &fetch);
        assert_eq!(log.verified_source(&log.entries[0]), (None, true));

        log.apply("child", Some("outer"), true, &fetch);
        assert_eq!(log.verified_source(&log.entries[0]), (Some("inner"), true));
        log.apply("child", Some("outer"), false, &fetch);
        assert_eq!(log.verified_source(&log.entries[0]), (Some("inner"), false));
        log.apply(
            "child",
            Some("outer"),
            true,
            &sent("fetch", Some("outer"), None),
        );
        assert_eq!(log.verified_source(&log.entries[0]), (None, true));
    }

    #[test]
    fn typing_in_keys_mode_needs_a_us_key_for_every_character() {
        let Keystrokes::Presses(presses) =
            keystrokes("Hi, 9!\n", Some(crate::TypeMode::Keys)).unwrap()
        else {
            panic!("keys mode presses keys")
        };
        let summary: Vec<_> = presses
            .iter()
            .map(|p| (p.code.as_str(), p.modifiers, p.text.as_deref()))
            .collect();
        assert_eq!(
            summary,
            [
                ("KeyH", SHIFT, Some("H")),
                ("KeyI", 0, Some("i")),
                ("Comma", 0, Some(",")),
                ("Space", 0, Some(" ")),
                ("Digit9", 0, Some("9")),
                ("Digit1", SHIFT, Some("!")),
                ("Enter", 0, Some("\r")),
            ]
        );
        let refused = keystrokes("café", Some(crate::TypeMode::Keys))
            .err()
            .unwrap();
        assert_eq!(refused.code, "CONTROL.INVALID_REQUEST");
        assert_eq!(refused.details["character"], "é");
        // Unicode mode inserts any text, one character at a time.
        let Keystrokes::Text(chunks) = keystrokes("日本é", None).unwrap() else {
            panic!("unicode mode inserts text")
        };
        assert_eq!(chunks, ["日", "本", "é"]);
    }
}
