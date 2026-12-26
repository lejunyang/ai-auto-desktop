//! One browser-level Fetch owner. Only this thread writes to its CDP socket.
//! Policy I/O happens on separate threads, including while a tab is idle.
use crate::{
    cdp::Client,
    recording::network::redact_url,
    request_gate::{payload, Decision, Gate, ScopeRead},
    ws::CdpError,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    sync::{mpsc, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

type Key = (String, String);
const TICK: Duration = Duration::from_millis(4);
const REFRESH: Duration = Duration::from_secs(10);
const ATTACH: &str = "Target.setAutoAttach";

#[derive(Clone)]
struct Origin {
    sequence: u64,
    page: String,
    opener: Option<(u64, String)>,
}

#[derive(Default)]
struct History {
    next: u64,
    pending: HashMap<Key, (Origin, Value)>,
    // Network keeps the same id across redirect hops; Fetch assigns one per pause.
    chains: HashMap<Key, Origin>,
    // New pages keep the opener action pending until their first navigation is classified.
    opening: HashMap<String, (u64, String)>,
    blocked: VecDeque<(Origin, Value)>,
}

/// Where joining the request gate stopped.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum GateStage {
    /// Attaching to the browser's CDP port.
    CdpAttach,
    /// Reaching the process that owns the gate for that port.
    GateOwnerConnect,
    /// Reading the gate's configuration or installing it on the browser.
    GateConfigure,
}

/// Why the request gate did not take hold of a browser. It also crosses from
/// the owner process to the caller that asked for the gate.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct GateFailure {
    pub stage: GateStage,
    pub reason: String,
    pub port: u16,
    pub cause: Option<String>,
}

impl GateFailure {
    fn new(stage: GateStage, reason: &str, port: u16, cause: impl std::fmt::Display) -> Self {
        Self {
            stage,
            reason: reason.into(),
            port,
            cause: Some(crate::cdp::bounded_cause(cause)),
        }
    }
    fn configure(port: u16, cause: impl std::fmt::Display) -> Self {
        Self::new(GateStage::GateConfigure, "not_installed", port, cause)
    }
    fn attach(port: u16, error: &CdpError) -> Self {
        Self::new(GateStage::CdpAttach, error.attach_reason(), port, error)
    }
    /// The failure without its cause, for a report that carries that apart.
    pub fn summary(&self) -> String {
        let port = self.port;
        match self.stage {
            GateStage::CdpAttach => {
                format!("the request gate could not attach to the browser on port {port}")
            }
            GateStage::GateOwnerConnect => {
                format!(
                    "the request gate's owner process for browser port {port} could not be reached"
                )
            }
            GateStage::GateConfigure => {
                format!("the request gate could not be set up on browser port {port}")
            }
        }
    }
}

impl std::fmt::Display for GateFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.summary())?;
        match &self.cause {
            Some(cause) => write!(formatter, ": {cause}"),
            None => Ok(()),
        }
    }
}
impl std::error::Error for GateFailure {}

#[path = "gate_peer.rs"]
mod peer;
pub use peer::{enable_shared_owner, serve_owner};

pub struct GateSession(Owner);
enum Owner {
    Local(Local),
    Peer(peer::Peer),
}

/// Membership lasts until the caller detaches, even if policy arrives later.
#[derive(Default)]
pub struct GateParticipant(Participation);

#[derive(Default)]
enum Participation {
    #[default]
    Detached,
    Local(Arc<GateSession>),
    Shared {
        port: u16,
        _membership: std::fs::File,
        active: Mutex<Option<Arc<GateSession>>>,
    },
}

impl GateParticipant {
    pub fn join(port: u16) -> Result<Self, GateFailure> {
        if port == 0 {
            return Ok(Self::default());
        }
        let gate = Gate::from_environment().map_err(|e| GateFailure::configure(port, e))?;
        let participant = if peer::enabled() {
            let membership = peer::participate(port)?;
            let active = match gate {
                Some(gate) => Some(Arc::new(GateSession(Owner::Peer(peer::Peer::join(
                    port, &gate,
                )?)))),
                None => None,
            };
            Participation::Shared {
                port,
                _membership: membership,
                active: Mutex::new(active),
            }
        } else if let Some(gate) = gate {
            Participation::Local(Arc::new(GateSession(Owner::Local(Local::start(
                port, gate,
            )?))))
        } else {
            Participation::Detached
        };
        Ok(Self(participant))
    }

    pub fn current(&self) -> Result<Option<Arc<GateSession>>, GateFailure> {
        match &self.0 {
            Participation::Detached => Ok(None),
            Participation::Local(gate) => Ok(Some(gate.clone())),
            Participation::Shared { port, active, .. } => {
                let mut active = active.lock().unwrap();
                if active.is_none() {
                    *active =
                        peer::Peer::existing(*port)?.map(|p| Arc::new(GateSession(Owner::Peer(p))));
                }
                Ok(active.clone())
            }
        }
    }
}

impl GateSession {
    pub fn healthy(&self) -> bool {
        match &self.0 {
            Owner::Local(l) => l.healthy(),
            Owner::Peer(p) => p.call(&json!(["healthy"])).as_bool() == Some(true),
        }
    }
    fn cursor(&self) -> u64 {
        match &self.0 {
            Owner::Local(l) => l.history.lock().unwrap().next,
            Owner::Peer(p) => p.call(&json!(["cursor"])).as_u64().unwrap_or(0),
        }
    }
    pub fn records(&self, page: &str, from: u64) -> Vec<Value> {
        self.window(page, from, u64::MAX)
            .1
            .into_iter()
            .filter(|r| r["page_id"] == page)
            .collect()
    }
    fn window(&self, page: &str, from: u64, end: u64) -> (bool, Vec<Value>) {
        match &self.0 {
            Owner::Local(l) => l.window(page, from, end),
            Owner::Peer(p) => serde_json::from_value(p.call(&json!(["window", page, from, end])))
                .unwrap_or_default(),
        }
    }
    pub fn tracker(self: &Arc<Self>) -> ActionTracker {
        ActionTracker {
            gate: Arc::downgrade(self),
            from: self.cursor(),
        }
    }
}
struct Local {
    history: Arc<Mutex<History>>,
    stop: mpsc::Sender<()>,
    replies: mpsc::Sender<Reply>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Local {
    fn update(&self, gate: Gate) -> Result<(), &'static str> {
        let scope = gate.read_scope();
        ScopeRead::diagnose(&scope);
        let (tx, rx) = mpsc::channel();
        self.replies
            .send(Reply::Configure(gate, scope, tx))
            .map_err(|_| "request gate disconnected")?;
        rx.recv().map_err(|_| "request gate disconnected")?
    }
    pub fn start(port: u16, gate: Gate) -> Result<Self, GateFailure> {
        let scope = gate.read_scope();
        ScopeRead::diagnose(&scope);
        let (client, identity) =
            Client::browser_with_identity_until(port, Instant::now() + Duration::from_secs(5))
                .map_err(|e| GateFailure::attach(port, &e))?;
        let events = client.connection.subscribe(&[
            "Target.targetCreated",
            "Target.targetDestroyed",
            "Target.attachedToTarget",
            "Target.detachedFromTarget",
            "Target.targetInfoChanged",
            "Fetch.requestPaused",
            "Network.responseReceived",
            "Network.loadingFailed",
            "Network.loadingFinished",
        ]);
        let (tx, rx) = mpsc::channel();
        let history = Arc::new(Mutex::new(History::default()));
        let mut driver = Driver {
            client,
            gate,
            scope,
            events,
            pages: HashMap::new(),
            history: history.clone(),
            identity,
        };
        driver
            .client
            .command("Target.setDiscoverTargets", json!({"discover":true}))
            .map_err(|e| GateFailure::configure(port, e))?;
        driver
            .client
            .command(ATTACH, attach())
            .map_err(|e| GateFailure::configure(port, e))?;
        let (done, answers) = mpsc::channel();
        while driver
            .events(&done)
            .map_err(|e| GateFailure::configure(port, e))?
        {}
        let replies = done.clone();
        let worker = thread::spawn(move || driver.run(rx, done, answers));
        Ok(Self {
            replies,
            stop: tx,
            worker: Some(worker),
            history,
        })
    }
    pub fn healthy(&self) -> bool {
        self.worker.as_ref().is_some_and(|w| !w.is_finished())
    }
    fn window(&self, page: &str, from: u64, end: u64) -> (bool, Vec<Value>) {
        let h = self.history.lock().unwrap();
        let in_window = |sequence: u64, id: &str| (from..end).contains(&sequence) && page == id;
        let selected = |origin: &Origin| {
            in_window(origin.sequence, &origin.page)
                || origin
                    .opener
                    .as_ref()
                    .is_some_and(|(seq, id)| in_window(*seq, id))
        };
        let pending = h.pending.values().any(|(origin, _)| selected(origin))
            || h.chains.values().any(selected)
            || h.opening.values().any(|(seq, id)| in_window(*seq, id));
        let records = h
            .blocked
            .iter()
            .filter(|(origin, _)| selected(origin))
            .map(|(_, r)| r.clone())
            .collect();
        (pending, records)
    }
}
pub struct ActionTracker {
    gate: std::sync::Weak<GateSession>,
    from: u64,
}
impl ActionTracker {
    /// End of the action's sampling window. A click's traffic reaches the gate
    /// from another browser process, after the click itself has been answered.
    /// With 12 ms a refused write now and then read as done.
    pub fn end(&self) -> u64 {
        thread::sleep(TICK * 15);
        self.gate.upgrade().map_or(self.from, |g| g.cursor())
    }
    /// Blocked requests in the page window. The flag is false if the deadline
    /// or cancellation came first. A late approval still lets a request out.
    pub fn finish(
        self,
        page: &str,
        end: u64,
        deadline: Instant,
        cancelled: impl Fn() -> bool,
    ) -> (bool, Vec<Value>) {
        // The gate itself gives up on an unanswered decision before this.
        let until = deadline.min(Instant::now() + Duration::from_secs(126));
        loop {
            let Some(gate) = self.gate.upgrade() else {
                return (true, Vec::new());
            };
            let (pending, mut records) = gate.window(page, self.from, end);
            drop(gate);
            if !pending || cancelled() || Instant::now() >= until {
                // Only the action report uses this association. Network and
                // recording evidence match gate decisions to request IDs.
                for record in &mut records {
                    record["association"] =
                        json!({"method":"page_time_window","causality":"unknown"});
                }
                return (!pending, records);
            }
            thread::sleep(TICK * 3);
        }
    }
}
impl Drop for Local {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

struct Target {
    info: Value,
    page: String,
    fetch: bool,
    network_setup: Option<mpsc::Receiver<Result<Value, crate::ws::CdpError>>>,
}
struct Driver {
    events: mpsc::Receiver<Value>,
    client: Client,
    gate: Gate,
    scope: Result<ScopeRead, &'static str>,
    pages: HashMap<String, Target>,
    history: Arc<Mutex<History>>,
    identity: String,
}
enum Reply {
    Configure(
        Gate,
        Result<ScopeRead, &'static str>,
        mpsc::Sender<Result<(), &'static str>>,
    ),
    Scope(u64, Result<ScopeRead, &'static str>),
    Verdict(Key, Option<Value>),
}

fn attach() -> Value {
    json!({"autoAttach":true,"flatten":true,"waitForDebuggerOnStart":true,"filter":[{"type":"browser","exclude":true},{"type":"tab","exclude":true},{}]})
}
fn patterns(scope: Option<&ScopeRead>) -> Value {
    let mut patterns = std::collections::BTreeSet::new();
    for host in scope
        .into_iter()
        .flat_map(ScopeRead::rules)
        .map(|w| w.host.as_deref())
        .chain(scope.is_none().then_some(None))
    {
        for scheme in ["http", "https"] {
            if let Some(host) = host {
                let host = host.to_ascii_lowercase();
                for name in [
                    host.trim_end_matches('.').to_owned(),
                    format!("{}.", host.trim_end_matches('.')),
                ] {
                    patterns.insert(format!("{scheme}://{name}/*"));
                    patterns.insert(format!("{scheme}://{name}:*/*"));
                }
            } else {
                patterns.insert(format!("{scheme}://*"));
            }
        }
    }
    json!(patterns
        .into_iter()
        .map(|p| json!({"urlPattern":p,"requestStage":"Request"}))
        .collect::<Vec<_>>())
}
impl Driver {
    fn configure(&mut self, sid: &str) -> Result<(), &'static str> {
        let patterns = patterns(self.scope.as_ref().ok());
        let target = self.pages.get_mut(sid).unwrap();
        if patterns.as_array().unwrap().is_empty() {
            if target.fetch {
                self.client
                    .session_command(Some(sid), "Fetch.disable", json!({}))
                    .map_err(|_| "request gate disable failed")?;
                self.client
                    .session_command(Some(sid), "Network.disable", json!({}))
                    .map_err(|_| "request gate network tracking failed")?;
                self.history
                    .lock()
                    .unwrap()
                    .chains
                    .retain(|(session, _), _| session != sid);
                target.fetch = false;
            }
        } else {
            if let Err(e) =
                self.client
                    .session_command(Some(sid), "Fetch.enable", json!({"patterns":patterns}))
            {
                if target.info["type"]
                    .as_str()
                    .is_some_and(|t| t.ends_with("worker"))
                    && matches!(e,crate::ws::CdpError::Protocol(ref message) if serde_json::from_str::<Value>(message).is_ok_and(|err|err["code"]== -32601))
                {
                    return Ok(());
                }
                return Err("request gate interception failed");
            }
            if !target.fetch {
                target.network_setup = Some(
                    self.client
                        .begin_session_command(sid, "Network.enable", json!({}))
                        .map_err(|_| "request gate network tracking failed")?,
                );
            }
            target.fetch = true;
        }
        Ok(())
    }
    fn events(&mut self, tx: &mpsc::Sender<Reply>) -> Result<bool, &'static str> {
        let batch = self.client.drain_events();
        if batch.dropped != 0 || batch.failure.is_some() {
            return Err("request gate connection interrupted");
        }
        let events = self.events.try_iter().collect::<Vec<_>>();
        let observed = !events.is_empty();
        for e in events {
            let p = &e["params"];
            let sid = p["sessionId"].as_str().unwrap_or_default();
            match e["method"].as_str() {
                Some("Target.targetCreated") => {
                    let info = &p["targetInfo"];
                    if info["type"] == "page"
                        && info["url"] == ""
                        && !self.scope.as_ref().is_ok_and(|s| s.rules().is_empty())
                    {
                        if let (Some(id), Some(opener)) =
                            (info["targetId"].as_str(), info["openerId"].as_str())
                        {
                            let mut h = self.history.lock().unwrap();
                            let seq = h.next;
                            h.next += 1;
                            h.opening.insert(id.into(), (seq, opener.into()));
                        }
                    }
                }
                Some("Target.targetDestroyed") => {
                    if let Some(id) = p["targetId"].as_str() {
                        self.history.lock().unwrap().opening.remove(id);
                    }
                }
                Some("Target.attachedToTarget") => {
                    let info = &p["targetInfo"];
                    if matches!(
                        info["type"].as_str(),
                        Some(
                            "page"
                                | "iframe"
                                | "worker"
                                | "service_worker"
                                | "shared_worker"
                                | "webview"
                        )
                    ) {
                        let id = info["targetId"].as_str().unwrap_or_default();
                        // A shared target may be reported by multiple related parents.
                        if self.pages.values().any(|t| t.info["targetId"] == id) {
                            let _ = self.client.session_command(
                                e["sessionId"].as_str(),
                                "Target.detachFromTarget",
                                json!({"sessionId":sid}),
                            );
                            continue;
                        }
                        let page = self
                            .pages
                            .get(e["sessionId"].as_str().unwrap_or_default())
                            .map_or(id, |t| &t.page)
                            .to_owned();
                        self.pages.insert(
                            sid.into(),
                            Target {
                                info: info.clone(),
                                page,
                                fetch: false,
                                network_setup: None,
                            },
                        );
                        if let Err(failure) = self.configure(sid) {
                            // A target may disappear between its attach event and our command.
                            if self
                                .client
                                .command("Target.getTargetInfo", json!({"targetId":id}))
                                .is_err()
                            {
                                self.pages.remove(sid);
                                continue;
                            }
                            return Err(failure);
                        }
                        self.client
                            .begin_session_command(sid, ATTACH, attach())
                            .ok();
                    }
                    if p["waitingForDebugger"] == true {
                        self.client
                            .begin_session_command(
                                sid,
                                "Runtime.runIfWaitingForDebugger",
                                json!({}),
                            )
                            .ok();
                    }
                }
                Some("Target.targetInfoChanged") => {
                    let info = &p["targetInfo"];
                    if info["url"].as_str().is_some_and(|url| !url.is_empty()) {
                        if let Some(id) = info["targetId"].as_str() {
                            self.history.lock().unwrap().opening.remove(id);
                        }
                    }
                    for t in self
                        .pages
                        .values_mut()
                        .filter(|t| t.info["targetId"] == info["targetId"])
                    {
                        t.info = info.clone();
                    }
                }
                Some("Target.detachedFromTarget") => {
                    self.pages.remove(sid);
                    let mut history = self.history.lock().unwrap();
                    history.pending.retain(|(s, _), _| s != sid);
                    history.chains.retain(|(s, _), _| s != sid);
                }
                Some(
                    "Network.responseReceived"
                    | "Network.loadingFinished"
                    | "Network.loadingFailed",
                ) => {
                    if let (Some(session), Some(id)) =
                        (e["sessionId"].as_str(), p["requestId"].as_str())
                    {
                        self.history
                            .lock()
                            .unwrap()
                            .chains
                            .remove(&(session.into(), id.into()));
                    }
                }
                Some("Fetch.requestPaused") => {
                    self.paused(e["sessionId"].as_str().unwrap_or_default(), p, tx)?
                }
                _ => {}
            }
        }
        for target in self.pages.values_mut() {
            if let Some(reply) = &target.network_setup {
                match reply.try_recv() {
                    Ok(Ok(_)) => target.network_setup = None,
                    Err(mpsc::TryRecvError::Empty) => {}
                    _ => return Err("request gate network tracking failed"),
                }
            }
        }
        Ok(observed)
    }
    fn resolve(&mut self, key: &Key, allow: bool) -> Result<(), &'static str> {
        let (method, params) = if allow {
            ("Fetch.continueRequest", json!({"requestId":key.1}))
        } else {
            (
                "Fetch.failRequest",
                json!({"requestId":key.1,"errorReason":"BlockedByClient"}),
            )
        };
        self.client
            .session_command(Some(&key.0), method, params)
            .map(|_| ())
            .map_err(|_| "request gate lost paused request")
    }
    fn paused(
        &mut self,
        sid: &str,
        p: &Value,
        tx: &mpsc::Sender<Reply>,
    ) -> Result<(), &'static str> {
        let req = &p["request"];
        let raw = req["url"].as_str().unwrap_or_default();
        let method = req["method"].as_str().unwrap_or_default();
        let key = (
            sid.to_string(),
            p["requestId"].as_str().unwrap_or_default().to_string(),
        );
        let target = self.pages.get(sid).ok_or("unknown request gate target")?;
        let main_document =
            p["resourceType"] == "Document" && p["frameId"] == target.info["targetId"];
        if self.scope.as_ref().is_ok_and(|s| {
            url::Url::parse(raw).is_ok_and(|u| match s {
                ScopeRead::Unsupported(_) => true,
                ScopeRead::Policy(scope) => !scope.matches(&u, method),
            })
        }) {
            if main_document {
                self.history.lock().unwrap().opening.remove(&target.page);
            }
            // Cancellation or tab closure can invalidate this interception id.
            // Other targets continue on their independent sessions.
            let _ = self.resolve(&key, true);
            return Ok(());
        }
        let page = self
            .pages
            .values()
            .find(|t| t.info["targetId"] == target.page)
            .unwrap_or(target);
        let body = payload(
            req,
            json!({"title":page.info["title"],"url":page.info["url"]}),
            &self.identity,
        );
        let mut record = json!({"page_id":target.page,"method":method,"url":crate::recording::network::truncate(&self.gate.redact(&redact_url(raw)),2048).0,"request_id":p["networkId"]});
        let mut h = self.history.lock().unwrap();
        if h.pending.contains_key(&key) {
            return Ok(());
        }
        let origin = Origin {
            opener: if main_document {
                h.opening.remove(&target.page)
            } else {
                None
            },
            sequence: h.next,
            page: target.page.clone(),
        };
        h.next += 1;
        let origin = match p["networkId"].as_str() {
            Some(id) => h
                .chains
                .entry((sid.into(), id.into()))
                .or_insert(origin)
                .clone(),
            None => origin,
        };
        let busy = h.pending.len() >= 128;
        h.pending.insert(key.clone(), (origin, record.clone()));
        drop(h);

        let gate = self.gate.clone();
        let tx = tx.clone();
        let failure = if busy {
            Some("request gate at capacity")
        } else {
            self.scope.as_ref().err().copied()
        };
        let decide = move || {
            let decision = match failure {
                Some(e) => Err(e),
                None => gate.decide(&body),
            };
            let (kind, message, hint, ask) = match decision {
                Ok(Decision::Allow) => {
                    let _ = tx.send(Reply::Verdict(key, None));
                    return;
                }
                Ok(Decision::Pending { message, ask_id }) => (
                    "pending",
                    message,
                    "Wait for owner approval. Check the outcome before deciding whether to retry.",
                    Some(ask_id),
                ),
                Ok(Decision::Deny { message }) => (
                    "deny",
                    message,
                    "The rule forbids this request. Do not try another route.",
                    None,
                ),
                Err(e) => (
                    "unavailable",
                    e.into(),
                    "Restore the request gate and check the outcome before deciding whether to retry.",
                    None,
                ),
            };
            record["decision"] = json!(kind);
            record["message"] =
                json!(crate::recording::network::truncate(&gate.redact(&message), 2048).0);
            record["hint"] = json!(hint);
            if let Some(ask) = ask {
                record["askId"] =
                    json!(crate::recording::network::truncate(&gate.redact(&ask), 512).0);
            }
            let _ = tx.send(Reply::Verdict(key, Some(record)));
        };
        if failure.is_some() {
            decide()
        } else {
            thread::spawn(decide);
        }
        Ok(())
    }
    fn reconfigure(&mut self) -> Result<(), &'static str> {
        for sid in self.pages.keys().cloned().collect::<Vec<_>>() {
            if self.scope.as_ref().is_ok_and(|s| s.rules().is_empty())
                && self
                    .history
                    .lock()
                    .unwrap()
                    .pending
                    .keys()
                    .any(|(s, _)| s == &sid)
            {
                continue;
            }
            self.configure(&sid)?;
        }
        Ok(())
    }
    fn run(
        &mut self,
        stop: mpsc::Receiver<()>,
        tx: mpsc::Sender<Reply>,
        answers: mpsc::Receiver<Reply>,
    ) {
        let mut generation = 0;
        let mut refresh = Some(Instant::now() + REFRESH);
        'drive: while stop.recv_timeout(TICK) == Err(mpsc::RecvTimeoutError::Timeout) {
            if self.events(&tx).is_err() {
                break;
            }
            for reply in answers.try_iter() {
                match reply {
                    Reply::Configure(gate, scope, ack) => {
                        generation += 1;
                        self.abort_pending("request gate credentials changed");
                        self.gate = gate;
                        self.scope = scope;
                        let result = self.reconfigure();
                        let failed = result.is_err();
                        let _ = ack.send(result);
                        if failed {
                            break 'drive;
                        }
                        refresh = Some(Instant::now() + REFRESH);
                    }
                    Reply::Scope(current, scope) => {
                        if current != generation {
                            continue;
                        }
                        refresh = Some(Instant::now() + REFRESH);
                        match (&self.scope, &scope) {
                            (Ok(previous), Ok(next)) if previous.revision() == next.revision() => {
                                continue
                            }
                            // Refresh failures retain a previously supplied policy.
                            (Ok(ScopeRead::Policy(_)) | Err(_), Err(_)) => continue,
                            _ => {}
                        }
                        ScopeRead::diagnose(&scope);
                        self.scope = scope;
                        if self.reconfigure().is_err() {
                            break 'drive;
                        }
                    }
                    Reply::Verdict(key, record) => {
                        if !self.history.lock().unwrap().pending.contains_key(&key) {
                            continue;
                        }
                        let allow = record.is_none();

                        let mut h = self.history.lock().unwrap();
                        let (origin, _) = h.pending.remove(&key).unwrap();
                        if let Some(record) = record {
                            if let Some(id) = record["request_id"].as_str() {
                                h.chains.remove(&(key.0.clone(), id.into()));
                            }
                            if h.blocked.len() == 512 {
                                h.blocked.pop_front();
                            }
                            h.blocked.push_back((origin, record));
                        }
                        let disable = self.scope.as_ref().is_ok_and(|s| s.rules().is_empty())
                            && !h.pending.keys().any(|(s, _)| s == &key.0);
                        drop(h);
                        let _ = self.resolve(&key, allow);
                        if disable && self.configure(&key.0).is_err() {
                            break 'drive;
                        }
                    }
                }
            }
            if refresh.is_some_and(|due| Instant::now() >= due) {
                refresh = None;
                let gate = self.gate.clone();
                let tx = tx.clone();
                thread::spawn(move || {
                    let _ = tx.send(Reply::Scope(generation, gate.read_scope()));
                });
            }
        }
        self.abort_pending("request gate session ended");
    }
    fn abort_pending(&mut self, message: &str) {
        let mut h = self.history.lock().unwrap();
        h.opening.clear();
        h.chains.clear();
        let pending = std::mem::take(&mut h.pending);
        let keys = pending
            .into_iter()
            .map(|(key, (origin, mut record))| {
                record["decision"] = json!("unavailable");
                record["message"] = json!(message);
                if h.blocked.len() == 512 {
                    h.blocked.pop_front();
                }
                h.blocked.push_back((origin, record));
                key
            })
            .collect::<Vec<_>>();
        drop(h);
        for key in keys {
            let _ = self.resolve(&key, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_timer_and_a_submission_in_the_same_window_are_both_candidates() {
        let history = Arc::new(Mutex::new(History::default()));
        let gate = Arc::new(GateSession(Owner::Local(Local {
            history: history.clone(),
            stop: mpsc::channel().0,
            replies: mpsc::channel().0,
            worker: None,
        })));
        let tracker = gate.tracker();
        let mut h = history.lock().unwrap();
        for (page, name) in [
            ("main", "timer"),
            ("main", "submit"),
            ("other", "unrelated"),
            ("main", "later"),
        ] {
            let origin = Origin {
                sequence: h.next,
                page: page.into(),
                opener: None,
            };
            h.next += 1;
            h.blocked.push_back((
                origin,
                json!({"page_id":page,"request_id":name,"decision":"deny"}),
            ));
        }
        drop(h);
        let (decided, records) = tracker.finish("main", 3, Instant::now(), || false);
        assert!(decided);
        assert_eq!(records.len(), 2);
        for (record, name) in records.iter().zip(["timer", "submit"]) {
            assert_eq!(record["request_id"], name);
            assert_eq!(
                record["association"],
                json!({"method":"page_time_window","causality":"unknown"})
            );
        }
        let network = gate.records("main", 0);
        assert_eq!(network.len(), 3);
        assert!(network.iter().all(|r| r.get("association").is_none()));
    }
}
