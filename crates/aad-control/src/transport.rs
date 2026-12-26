//! Persistent, bounded NDJSON sessions over authenticated inherited stdio.
//!
//! Authentication is delegated to the OS/SSH BEFORE this process is launched.
//! There is deliberately no TCP listener or client-supplied principal/token.
//! Each process owns one session and immutable server-side grants. Never reuse
//! this parser behind an unauthenticated socket or a shared multi-tenant pipe.

use crate::{error, Operation, Request, Response, Result, Session, PROTOCOL_VERSION};
use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc, Arc, Mutex,
};
use std::time::{Duration, Instant};

pub const MAX_REQUEST_BYTES: usize = 64 * 1024;
pub const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const MAX_IN_FLIGHT: usize = 8;
const TRANSPORT_SLACK: Duration = Duration::from_millis(250);
const CHILD_EXIT_GRACE: Duration = Duration::from_millis(250);

pub trait Endpoint: Send + Sync {
    fn session_id(&self) -> &str;
    fn request(&self, request: &Request) -> Response;
    fn disconnect(&self);
}

impl Endpoint for Session {
    fn session_id(&self) -> &str {
        self.id()
    }
    fn request(&self, request: &Request) -> Response {
        self.execute(request)
    }
    fn disconnect(&self) {
        self.close();
    }
}

/// Read no more than limit+1 bytes, even when a peer never sends a newline.
pub fn read_frame(input: &mut impl BufRead, limit: usize) -> io::Result<Option<Vec<u8>>> {
    match read_bounded_frame(input, limit) {
        Ok(frame) => Ok(Some(frame)),
        Err(FrameError::Eof) => Ok(None),
        Err(FrameError::Io(error)) => Err(error),
        Err(FrameError::Invalid) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversized or incomplete control frame",
        )),
    }
}

enum FrameError {
    Io(io::Error),
    Invalid,
    Eof,
}

fn read_bounded_frame(
    input: &mut impl BufRead,
    limit: usize,
) -> std::result::Result<Vec<u8>, FrameError> {
    let mut bytes = Vec::new();
    let count = input
        .take((limit + 1) as u64)
        .read_until(b'\n', &mut bytes)
        .map_err(FrameError::Io)?;
    if count == 0 {
        return Err(FrameError::Eof);
    }
    if bytes.len() > limit || !bytes.ends_with(b"\n") {
        return Err(FrameError::Invalid);
    }
    Ok(bytes)
}

fn failure(
    request: &Request,
    session_id: &str,
    code: &str,
    message: &str,
    uncertain: bool,
) -> Response {
    let effect = if uncertain && request.mutating() {
        "unknown"
    } else {
        "not_applied"
    };
    Response {
        protocol_version: PROTOCOL_VERSION.into(),
        request_id: request.request_id.clone(),
        session_id: session_id.into(),
        effect: effect.into(),
        commit_state: crate::CommitState::from_effect(effect),
        data: None,
        error: Some(error(code, message).with_effect(effect).to_json()),
    }
}

fn write_response(output: &mut impl Write, response: &Response) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(response)?;
    if bytes.len() > MAX_RESPONSE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "control response exceeded output limit",
        ));
    }
    bytes.push(b'\n');
    write_frame(output, &bytes)
}

fn write_frame(output: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    output.write_all(bytes)?;
    output.flush()
}

fn terminal(response: &Response) -> bool {
    response.error.as_ref().is_some_and(|error| {
        matches!(
            error["code"].as_str(),
            Some("CONTROL.SESSION_CLOSED" | "CONTROL.SESSION_LIMIT")
        )
    }) || (response.error.is_none()
        && response
            .data
            .as_ref()
            .is_some_and(|data| data["closed"] == true))
}

/// Cancellation and close bypass the action worker gate. At most eight request
/// workers and sixteen unread input frames exist. Disconnect cancels all work;
/// no action is retried, and an interrupted write's effect stays unknown.
pub fn serve(
    input: impl Read + Send + 'static,
    output: impl Write + Send + 'static,
    endpoint: Arc<dyn Endpoint>,
) -> io::Result<()> {
    let (tx, rx) = mpsc::sync_channel(16);
    let reader = std::thread::spawn(move || {
        let mut input = BufReader::new(input);
        loop {
            let frame = read_frame(&mut input, MAX_REQUEST_BYTES);
            let done = !matches!(frame, Ok(Some(_)));
            if tx.send(frame).is_err() || done {
                break;
            }
        }
    });
    let output = Arc::new(Mutex::new(output));
    let active = Arc::new(AtomicUsize::new(0));
    let io_failed = Arc::new(AtomicBool::new(false));
    let mut last_message = Instant::now();
    let mut collecting_until = last_message;
    loop {
        if io_failed.load(Ordering::SeqCst) {
            endpoint.disconnect();
            break;
        }
        let frame = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Ok(Some(frame))) => frame,
            Ok(Ok(None)) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                endpoint.disconnect();
                break;
            }
            Ok(Err(e)) => {
                endpoint.disconnect();
                return Err(e);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // The connection must send requests/heartbeats while idle. A
                // partial-line peer cannot keep a control process alive forever.
                // A bounded collection can legitimately run longer than the
                // idle period even on a direct pipe with no heartbeat.
                if active.load(Ordering::SeqCst) == 0 {
                    collecting_until = last_message;
                } else if Instant::now() < collecting_until {
                    last_message = Instant::now();
                }
                if last_message.elapsed() > Duration::from_secs(60) {
                    endpoint.disconnect();
                    break;
                }
                continue;
            }
        };
        last_message = Instant::now();
        let request: Request = match serde_json::from_slice(&frame) {
            Ok(request) => request,
            Err(e) => {
                endpoint.disconnect();
                return Err(io::Error::new(io::ErrorKind::InvalidData, e));
            }
        };
        if matches!(
            request.operation,
            Operation::Cancel { .. } | Operation::Close {}
        ) {
            let closing = matches!(request.operation, Operation::Close {});
            write_response(&mut *output.lock().unwrap(), &endpoint.request(&request))?;
            if closing {
                break;
            }
            continue;
        }
        if active.load(Ordering::SeqCst) >= MAX_IN_FLIGHT {
            write_response(
                &mut *output.lock().unwrap(),
                &failure(
                    &request,
                    endpoint.session_id(),
                    "CONTROL.BUSY",
                    "too many in-flight requests",
                    false,
                ),
            )?;
            continue;
        }
        if matches!(request.operation, Operation::CollectTable { .. })
            && request.validate_bounds().is_ok()
        {
            collecting_until =
                collecting_until.max(last_message + Duration::from_millis(request.timeout_ms));
        }
        active.fetch_add(1, Ordering::SeqCst);
        let (endpoint, output, active, io_failed) = (
            endpoint.clone(),
            output.clone(),
            active.clone(),
            io_failed.clone(),
        );
        std::thread::spawn(move || {
            let response = endpoint.request(&request);
            if write_response(&mut *output.lock().unwrap(), &response).is_err() {
                io_failed.store(true, Ordering::SeqCst);
                endpoint.disconnect();
            }
            // Expiry/quota are terminal authority boundaries. Do not keep a
            // closed server process alive solely on client heartbeat requests.
            if terminal(&response) {
                io_failed.store(true, Ordering::SeqCst);
            }
            active.fetch_sub(1, Ordering::SeqCst);
        });
    }
    endpoint.disconnect();
    // Reader may still be blocked in inherited stdin after an idle timeout.
    // Do not join it; the CLI process exits and reclaims that private pipe.
    drop(reader);
    Ok(())
}

type Pending = Arc<Mutex<BTreeMap<String, mpsc::SyncSender<Response>>>>;

struct Packet {
    request: Request,
    queued: Instant,
    // The writer and an expiring caller compete to claim this packet.
    // Whichever loses can no longer send it or promise it was never sent.
    claimed: Option<Arc<AtomicBool>>,
}

fn read_response(input: &mut impl BufRead) -> std::result::Result<Response, HandshakeError> {
    let frame = read_bounded_frame(input, MAX_RESPONSE_BYTES)?;
    let response: Response =
        serde_json::from_slice(&frame).map_err(|_| HandshakeError::InvalidFrame)?;
    if response.protocol_version != PROTOCOL_VERSION
        || response.data.is_some() == response.error.is_some()
        || !matches!(
            response.effect.as_str(),
            "not_applied" | "applied" | "contextual" | "unknown"
        )
        || response.commit_state != crate::CommitState::from_effect(&response.effect)
    {
        return Err(HandshakeError::InvalidFrame);
    }
    Ok(response)
}

enum HandshakeError {
    InvalidFrame,
    Eof,
    Read(io::Error),
    Write(io::Error),
    Timeout,
    Rejected,
    Stopped,
}

impl From<FrameError> for HandshakeError {
    fn from(error: FrameError) -> Self {
        match error {
            FrameError::Invalid => Self::InvalidFrame,
            FrameError::Eof => Self::Eof,
            FrameError::Io(error) => Self::Read(error),
        }
    }
}

impl HandshakeError {
    fn diagnostic(self, child: &mut Option<Child>, deadline: Instant) -> crate::AutomationError {
        // Pipe closure can become visible before the child's exit status.
        let possible_exit = matches!(self, Self::InvalidFrame | Self::Eof)
            || matches!(&self, Self::Write(e) if e.kind() == io::ErrorKind::BrokenPipe);
        if possible_exit {
            if let Some(status) = child
                .as_mut()
                .and_then(|child| observe_exit(deadline, || child.try_wait()))
            {
                *child = None;
                let failure = if matches!(self, Self::InvalidFrame) {
                    let mut failure = self.failure(false);
                    failure
                        .message
                        .push_str(". Child exited before the remote handshake");
                    failure
                } else {
                    connect_failure("child_exited", "child exited before the remote handshake")
                };
                let mut failure = failure.with_detail("child_exited", true.into());
                if let Some(code) = status.code() {
                    failure.message.push_str(&format!(" (exit code {code})"));
                    failure = failure.with_detail("exit_code", code.into());
                }
                return failure;
            }
        }
        self.failure(child.is_some())
    }

    fn failure(self, has_child: bool) -> crate::AutomationError {
        match self {
            Self::InvalidFrame => connect_failure(
                "invalid_frame",
                "remote handshake received an invalid response frame",
            ),
            Self::Eof if has_child => connect_failure(
                "child_stdout_closed",
                "child stdout closed before the remote handshake while the child was still running",
            ),
            Self::Eof => connect_failure(
                "eof",
                "remote response stream ended before the handshake completed",
            ),
            Self::Read(error) => connect_failure(
                "read_error",
                format!("remote handshake read failed: {error}"),
            ),
            Self::Write(error) => connect_failure(
                "write_error",
                format!("remote handshake write failed: {error}"),
            ),
            Self::Timeout => connect_failure("timeout", "remote handshake timed out"),
            Self::Rejected => connect_failure("rejected", "remote server rejected the handshake"),
            Self::Stopped => connect_failure(
                "stopped",
                "remote transport stopped before the handshake completed",
            ),
        }
    }
}

fn connect_failure(reason: &str, message: impl Into<String>) -> crate::AutomationError {
    error("CONTROL.CONNECT_FAILED", message).with_detail("reason", reason.into())
}

fn observe_exit(
    deadline: Instant,
    mut try_wait: impl FnMut() -> io::Result<Option<ExitStatus>>,
) -> Option<ExitStatus> {
    loop {
        match try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        std::thread::sleep(Duration::from_millis(5).min(remaining));
    }
}

enum HandshakeEvent {
    // Boxed: a response is far larger than the write result (clippy::large_enum_variant).
    Read(Box<std::result::Result<Response, HandshakeError>>),
    Write(io::Result<()>),
}

fn wait_for_handshake(
    events: mpsc::Receiver<HandshakeEvent>,
    deadline: Instant,
    child: &mut Option<Child>,
) -> Result<Response> {
    let mut read = None;
    let mut write = None;
    let mut failure_deadline = None;
    let mut interruption = HandshakeError::Stopped;
    while read.is_none() || write.is_none() {
        let remaining = failure_deadline
            .unwrap_or(deadline)
            .saturating_duration_since(Instant::now());
        let failed = match events.recv_timeout(remaining) {
            Ok(HandshakeEvent::Read(result)) => read.insert(*result).is_err(),
            Ok(HandshakeEvent::Write(result)) => write.insert(result).is_err(),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                interruption = HandshakeError::Timeout;
                break;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if failed {
            // Once startup has failed, use one short budget to collect the
            // other direction's result and observe a possible child exit.
            failure_deadline.get_or_insert_with(|| Instant::now() + CHILD_EXIT_GRACE);
        }
    }

    let (primary, write_failure) = match (read, write) {
        (Some(Ok(response)), Some(Ok(()))) => return Ok(response),
        (Some(Err(read_error)), write) => (read_error, write.and_then(io::Result::err)),
        (_, Some(Err(write_error))) => (HandshakeError::Write(write_error), None),
        _ => (interruption, None),
    };
    let mut failure = primary.diagnostic(child, failure_deadline.unwrap_or_else(Instant::now));
    if let Some(write_error) = write_failure {
        failure.add_suppressed(HandshakeError::Write(write_error).failure(false));
    }
    Err(failure)
}

pub struct RemoteClient {
    id: String,
    writer: mpsc::SyncSender<Packet>,
    pending: Pending,
    closed: Arc<AtomicBool>,
    child: Mutex<Option<Child>>,
}

impl RemoteClient {
    /// The argv is trusted operator configuration (for example ssh -T), never
    /// accepted from a control request or MCP tool. No local shell expansion.
    pub fn spawn(argv: &[String]) -> Result<Self> {
        let program = argv
            .first()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| error("CONTROL.INVALID_REQUEST", "remote command argv is empty"))?;
        let mut child = Command::new(program)
            .args(&argv[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| error("CONTROL.CONNECT_FAILED", e.to_string()))?;
        let input = child.stdout.take().unwrap();
        let output = child.stdin.take().unwrap();
        Self::connect(input, output, Some(child))
    }

    /// Stream injection is for already authenticated transports and isolated
    /// fixtures. It does not authenticate an arbitrary socket by itself.
    pub fn from_streams(
        input: impl Read + Send + 'static,
        output: impl Write + Send + 'static,
    ) -> Result<Self> {
        Self::connect(input, output, None)
    }

    fn connect(
        input: impl Read + Send + 'static,
        output: impl Write + Send + 'static,
        child: Option<Child>,
    ) -> Result<Self> {
        let pending: Pending = Arc::new(Mutex::new(BTreeMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let (writer, queue) = mpsc::sync_channel::<Packet>(MAX_IN_FLIGHT);
        let mut client = Self {
            id: String::new(),
            writer,
            pending: pending.clone(),
            closed: closed.clone(),
            child: Mutex::new(child),
        };
        let request = Request::new(None, Operation::Capabilities {});
        let deadline = Instant::now() + Duration::from_millis(request.timeout_ms) + TRANSPORT_SLACK;
        let mut handshake_bytes = serde_json::to_vec(&request).map_err(|cause| {
            error(
                "CONTROL.CONNECT_FAILED",
                format!("could not encode remote handshake request: {cause}"),
            )
        })?;
        handshake_bytes.push(b'\n');
        let (read_startup, startup_events) = mpsc::channel();
        let write_startup = read_startup.clone();
        let (accept_handshake, handshake_accepted) = mpsc::channel();
        let (failed, writing) = (closed.clone(), pending.clone());
        std::thread::spawn(move || {
            let mut output = output;
            let result = write_frame(&mut output, &handshake_bytes);
            let write_failed = result.is_err();
            let _ = write_startup.send(HandshakeEvent::Write(result));
            drop(write_startup);
            if write_failed {
                failed.store(true, Ordering::SeqCst);
                return;
            }
            while let Ok(mut packet) = queue.recv() {
                if failed.load(Ordering::SeqCst) {
                    break;
                }
                if packet
                    .request
                    .after_queue(packet.queued.elapsed(), false)
                    .is_err()
                {
                    continue;
                }
                // Already validated against MAX_REQUEST_BYTES at admission.
                // Re-encode only after deducting any wait behind a slow pipe.
                let mut bytes =
                    serde_json::to_vec(&packet.request).expect("validated control request");
                bytes.push(b'\n');
                if packet
                    .claimed
                    .is_some_and(|claimed| claimed.swap(true, Ordering::SeqCst))
                {
                    continue;
                }
                if write_frame(&mut output, &bytes).is_err() {
                    failed.store(true, Ordering::SeqCst);
                    writing.lock().unwrap().clear();
                    break;
                }
            }
        });
        std::thread::spawn(move || {
            let mut input = BufReader::new(input);
            let hello = read_response(&mut input)
                .and_then(|response| validate_handshake(response, &request.request_id));
            let _ = read_startup.send(HandshakeEvent::Read(Box::new(hello)));
            drop(read_startup);
            // Keep the response pipe open while startup is diagnosed. Closing
            // it sooner could make a child exit while writing its response.
            if handshake_accepted.recv().is_ok() {
                while let Ok(response) = read_response(&mut input) {
                    let terminal = terminal(&response);
                    if let Some(sender) = pending.lock().unwrap().remove(&response.request_id) {
                        let _ = sender.send(response);
                    }
                    if terminal {
                        break;
                    }
                }
            }
            closed.store(true, Ordering::SeqCst);
            // Dropping senders wakes callers, which classify their own pending
            // write as unknown rather than fabricating a successful response.
            pending.lock().unwrap().clear();
        });
        let response =
            wait_for_handshake(startup_events, deadline, client.child.get_mut().unwrap())?;
        let _ = accept_handshake.send(());
        client.id = response.session_id;
        let (heartbeat, closed, id) = (
            client.writer.clone(),
            client.closed.clone(),
            client.id.clone(),
        );
        std::thread::spawn(move || {
            while !closed.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_secs(20));
                if closed.load(Ordering::SeqCst) {
                    break;
                }
                let mut request = Request::new(Some(id.clone()), Operation::Capabilities {});
                request.timeout_ms = 5_000;
                let _ = heartbeat.try_send(Packet {
                    request,
                    queued: Instant::now(),
                    claimed: None,
                });
            }
        });
        Ok(client)
    }

    fn exchange(&self, request: &Request) -> Response {
        if let Err(message) = request.validate_bounds() {
            return failure(
                request,
                &self.id,
                "CONTROL.INVALID_REQUEST",
                &message,
                false,
            );
        }
        if self.closed.load(Ordering::SeqCst) {
            return failure(
                request,
                &self.id,
                "CONTROL.DISCONNECTED",
                "control transport is closed",
                false,
            );
        }
        let queued = Instant::now();
        let timeout = Duration::from_millis(request.timeout_ms);
        let bytes = match serde_json::to_vec(request) {
            Ok(bytes) => bytes,
            Err(e) => {
                return failure(
                    request,
                    &self.id,
                    "CONTROL.INVALID_REQUEST",
                    &e.to_string(),
                    false,
                )
            }
        };
        if bytes.len() + 1 > MAX_REQUEST_BYTES {
            return failure(
                request,
                &self.id,
                "CONTROL.INVALID_REQUEST",
                "request exceeds frame limit",
                false,
            );
        }
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let mut pending = self.pending.lock().unwrap();
            // Recheck under the lock: the reader marks the transport closed
            // before it takes this lock to drop every pending sender, so a
            // request either sees `closed` here or is woken by that clear.
            // Checked only above, a request racing a terminal response could
            // register after the reader exited and wait out its whole timeout.
            if self.closed.load(Ordering::SeqCst) {
                return failure(
                    request,
                    &self.id,
                    "CONTROL.DISCONNECTED",
                    "control transport is closed",
                    false,
                );
            }
            if pending.len() >= MAX_IN_FLIGHT {
                return failure(
                    request,
                    &self.id,
                    "CONTROL.BUSY",
                    "too many in-flight requests",
                    false,
                );
            }
            if pending.contains_key(&request.request_id) {
                return failure(
                    request,
                    &self.id,
                    "CONTROL.DUPLICATE_REQUEST",
                    "request id is already pending",
                    false,
                );
            }
            pending.insert(request.request_id.clone(), tx);
        }
        let claimed = Arc::new(AtomicBool::new(false));
        let written = self.writer.try_send(Packet {
            request: request.clone(),
            queued,
            claimed: Some(claimed.clone()),
        });
        if written.is_err() {
            self.pending.lock().unwrap().remove(&request.request_id);
            return failure(
                request,
                &self.id,
                "CONTROL.DISCONNECTED",
                "control request write failed",
                false,
            );
        }
        let response = match rx.recv_timeout(timeout.saturating_sub(queued.elapsed())) {
            Err(mpsc::RecvTimeoutError::Timeout) if !claimed.swap(true, Ordering::SeqCst) => {
                self.pending.lock().unwrap().remove(&request.request_id);
                let error = request.queue_failure(queued.elapsed(), false);
                return Response {
                    protocol_version: PROTOCOL_VERSION.into(),
                    request_id: request.request_id.clone(),
                    session_id: self.id.clone(),
                    effect: "not_applied".into(),
                    commit_state: crate::CommitState::NotCommitted,
                    data: None,
                    error: Some(error.to_json()),
                };
            }
            Err(mpsc::RecvTimeoutError::Timeout) => rx.recv_timeout(TRANSPORT_SLACK),
            result => result,
        };
        match response {
            Ok(response) => {
                if !self.id.is_empty() && response.session_id != self.id {
                    return failure(
                        request,
                        &self.id,
                        "CONTROL.SESSION_MISMATCH",
                        "response belongs to another session",
                        true,
                    );
                }
                response
            }
            Err(reason) => {
                self.pending.lock().unwrap().remove(&request.request_id);
                if matches!(reason, mpsc::RecvTimeoutError::Timeout) {
                    // Cancellation is best effort after a client deadline. Its
                    // acknowledgement cannot prove that an input was not applied.
                    let mut cancel = Request::new(
                        Some(self.id.clone()),
                        Operation::Cancel {
                            request_id: request.request_id.clone(),
                        },
                    );
                    cancel.timeout_ms = 1_000;
                    let _ = self.writer.try_send(Packet {
                        request: cancel,
                        queued: Instant::now(),
                        claimed: None,
                    });
                }
                failure(
                    request,
                    &self.id,
                    if matches!(reason, mpsc::RecvTimeoutError::Timeout) {
                        "CONTROL.TIMEOUT"
                    } else {
                        "CONTROL.DISCONNECTED"
                    },
                    "remote request interrupted; never automatically retry a write",
                    true,
                )
            }
        }
    }
}

fn validate_handshake(
    response: Response,
    request_id: &str,
) -> std::result::Result<Response, HandshakeError> {
    if response.request_id != request_id {
        return Err(HandshakeError::InvalidFrame);
    }
    if response.error.is_some() || terminal(&response) {
        return Err(HandshakeError::Rejected);
    }
    if response.session_id.is_empty()
        || response
            .data
            .as_ref()
            .and_then(|data| data["session_id"].as_str())
            != Some(response.session_id.as_str())
    {
        return Err(HandshakeError::InvalidFrame);
    }
    Ok(response)
}

impl Endpoint for RemoteClient {
    fn session_id(&self) -> &str {
        &self.id
    }
    fn request(&self, request: &Request) -> Response {
        let mut request = request.clone();
        if request.session_id.is_none() {
            request.session_id = Some(self.id.clone());
        }
        self.exchange(&request)
    }
    fn disconnect(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.pending.lock().unwrap().clear();
        if let Some(mut child) = self.child.lock().unwrap().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
impl Drop for RemoteClient {
    fn drop(&mut self) {
        self.disconnect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_keeps_read_and_write_failures_in_either_arrival_order() {
        for write_first in [false, true] {
            let (sender, receiver) = mpsc::channel();
            let mut events = [
                HandshakeEvent::Read(Box::new(Err(HandshakeError::InvalidFrame))),
                HandshakeEvent::Write(Err(io::ErrorKind::BrokenPipe.into())),
            ];
            if write_first {
                events.reverse();
            }
            for event in events {
                sender.send(event).unwrap();
            }
            let failure = wait_for_handshake(
                receiver,
                Instant::now() + Duration::from_secs(10),
                &mut None,
            )
            .err()
            .unwrap();
            assert_eq!(failure.details["reason"], "invalid_frame");
            assert_eq!(failure.suppressed.len(), 1);
            assert_eq!(failure.suppressed[0].details["reason"], "write_error");
        }
    }

    #[test]
    fn exit_observation_probes_even_when_the_deadline_has_passed() {
        let mut checked = false;
        let status = observe_exit(Instant::now(), || {
            checked = true;
            Ok(None)
        });
        assert!(checked);
        assert!(status.is_none());
    }

    #[test]
    fn exit_observation_retries_an_interrupted_wait() {
        let mut outcomes = [
            Err(io::ErrorKind::Interrupted.into()),
            Err(io::Error::other("fixture wait error")),
        ]
        .into_iter();
        let status = observe_exit(Instant::now() + Duration::from_secs(10), || {
            outcomes.next().unwrap()
        });
        assert!(outcomes.next().is_none());
        assert!(status.is_none());
    }
}
