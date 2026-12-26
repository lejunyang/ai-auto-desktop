//! Isolated loopback fixtures exercise the same byte transport as SSH stdio.
use aad_control::{
    transport::{self, Endpoint, RemoteClient},
    *,
};
use serde_json::{json, Value};
use std::io::{self, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

struct Fake {
    writes: AtomicUsize,
    delay: Duration,
}
impl Backend for Fake {
    fn name(&self) -> &str {
        "fixture"
    }
    fn capabilities(&self) -> Vec<String> {
        vec!["click".into()]
    }
    fn resources(&self, _: Duration) -> Result<Vec<BackendResource>> {
        Ok(vec![BackendResource {
            resource: Resource {
                resource_id: "fixture:one".into(),
                provider: "fixture".into(),
                kind: "desktop".into(),
                name: "test".into(),
                capabilities: self.capabilities(),
                metadata: json!({}),
            },
            selector: json!({}),
        }])
    }
    fn observe(&self, _: &Value, _: usize, _: Duration) -> Result<Value> {
        Ok(json!({"nodes":[{"node_id":"n","role":"button","name":"Save"}],"truncated":false}))
    }
    fn act(&self, _: &Value, _: &Value, _: &Action, context: &Context) -> Result<Value> {
        context.commit()?;
        self.writes.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(self.delay);
        Ok(json!({"submitted":true}))
    }
}
struct Harness {
    client: Arc<RemoteClient>,
    socket: TcpStream,
    server: Option<std::thread::JoinHandle<()>>,
    backend: Arc<Fake>,
}
impl Harness {
    fn new(input: bool, delay: Duration, slow_writer: bool) -> Self {
        Self::with_budget(input, delay, slow_writer, 10_000)
    }
    fn with_budget(input: bool, delay: Duration, slow_writer: bool, max_requests: usize) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        let backend = Arc::new(Fake {
            writes: AtomicUsize::new(0),
            delay,
        });
        let endpoint = Arc::new(
            Session::new(
                vec![backend.clone()],
                Policy {
                    allow_input: input,
                    ..Default::default()
                },
            )
            .with_limits(
                Duration::from_secs(3600),
                Duration::from_secs(300),
                max_requests,
            )
            .unwrap(),
        );
        let input = server.try_clone().unwrap();
        let closer = server.try_clone().unwrap();
        let server = std::thread::spawn(move || {
            let _ = transport::serve(input, server, endpoint);
            // `aad control serve` exits once serve returns, closing its pipes.
            // Here serve's reader keeps a clone of the socket open, and a
            // frame it read just before serve stopped would wait for an
            // answer forever: close the socket as the exit would.
            let _ = closer.shutdown(Shutdown::Both);
        });
        let reader = socket.try_clone().unwrap();
        let writer = socket.try_clone().unwrap();
        let client = if slow_writer {
            RemoteClient::from_streams(
                reader,
                SlowWriter {
                    socket: writer,
                    writes: 0,
                },
            )
        } else {
            RemoteClient::from_streams(reader, writer)
        }
        .unwrap();
        Self {
            client: Arc::new(client),
            socket,
            server: Some(server),
            backend,
        }
    }
    fn call(&self, op: Operation) -> Response {
        self.client.request(&Request::new(None, op))
    }
    fn target(&self) -> Target {
        assert!(self
            .call(Operation::Targets { provider: None })
            .error
            .is_none());
        let observation = self
            .call(Operation::Observe {
                resource_id: "fixture:one".into(),
                max_nodes: 10,
                view: Default::default(),
            })
            .data
            .unwrap();
        serde_json::from_value(observation["nodes"][0]["target"].clone()).unwrap()
    }
}

#[test]
fn terminal_session_budget_closes_the_transport_instead_of_heartbeating_forever() {
    let h = Harness::with_budget(false, Duration::ZERO, false, 2);
    assert!(h.call(Operation::Capabilities {}).error.is_none());
    let response = h.call(Operation::Capabilities {});
    assert_eq!(response.commit_state, CommitState::NotCommitted);
    assert_eq!(response.error.unwrap()["code"], "CONTROL.SESSION_LIMIT");
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let response = h.call(Operation::Capabilities {});
        assert_eq!(response.commit_state, CommitState::NotCommitted);
        if response.error.unwrap()["code"] == "CONTROL.DISCONNECTED" {
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
}
impl Drop for Harness {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
        self.client.disconnect();
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}
struct SlowWriter {
    socket: TcpStream,
    writes: usize,
}
impl Write for SlowWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.writes += 1;
        if self.writes > 1 {
            std::thread::sleep(Duration::from_millis(700));
        }
        self.socket.write(bytes)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.socket.flush()
    }
}
#[test]
fn persistent_session_negotiates_targets_observes_finds_and_acts() {
    let h = Harness::new(true, Duration::ZERO, false);
    let target = h.target();
    let found = h.call(Operation::Find {
        observation_id: target.observation_id.clone(),
        locator: Box::new(Locator {
            name: Some("Save".into()),
            ..Default::default()
        }),
        expect: Default::default(),
    });
    assert_eq!(
        found.data.unwrap()["target"],
        serde_json::to_value(&target).unwrap()
    );
    assert!(h
        .call(Operation::Act {
            verify: None,
            target,
            action: Action::click()
        })
        .error
        .is_none());
    assert_eq!(h.backend.writes.load(Ordering::SeqCst), 1);
    assert!(h.call(Operation::Close {}).data.unwrap()["closed"]
        .as_bool()
        .unwrap());
}
#[test]
fn client_cannot_elevate_server_grants_or_cross_session_targets() {
    let read_only = Harness::new(false, Duration::ZERO, false);
    let target = read_only.target();
    assert_eq!(
        read_only
            .call(Operation::Act {
                verify: None,
                target: target.clone(),
                action: Action::click()
            })
            .error
            .unwrap()["code"],
        "POLICY.DENIED"
    );
    assert_eq!(read_only.backend.writes.load(Ordering::SeqCst), 0);
    let other = Harness::new(true, Duration::ZERO, false);
    assert_eq!(
        other
            .call(Operation::Act {
                verify: None,
                target,
                action: Action::click()
            })
            .error
            .unwrap()["code"],
        "CONTROL.SESSION_MISMATCH"
    );
}
#[test]
fn cancellation_is_processed_during_an_in_flight_write() {
    let h = Harness::new(true, Duration::from_millis(200), false);
    let target = h.target();
    let request = Request::new(
        None,
        Operation::Act {
            verify: None,
            target,
            action: Action::click(),
        },
    );
    let id = request.request_id.clone();
    let client = h.client.clone();
    let worker = std::thread::spawn(move || client.request(&request));
    let deadline = Instant::now() + Duration::from_secs(2);
    while h.backend.writes.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert_eq!(
        h.call(Operation::Cancel { request_id: id }).data.unwrap()["cancellation_requested"],
        true
    );
    let result = worker.join().unwrap();
    assert_eq!(result.effect, "unknown");
    assert_eq!(result.error.unwrap()["code"], "CONTROL.CANCELLED");
    assert_eq!(h.backend.writes.load(Ordering::SeqCst), 1);
}
#[test]
fn disconnect_during_input_is_unknown_and_never_retried() {
    let h = Harness::new(true, Duration::from_millis(200), false);
    let target = h.target();
    let client = h.client.clone();
    let worker = std::thread::spawn(move || {
        client.request(&Request::new(
            None,
            Operation::Act {
                verify: None,
                target,
                action: Action::click(),
            },
        ))
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    while h.backend.writes.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    // Use the public close operation to wake pending callers deterministically.
    // TCP shutdown on Windows may still deliver the server's cancellation reply
    // through a cloned handle; both paths must retain an unknown input outcome.
    h.client.disconnect();
    h.socket.shutdown(Shutdown::Both).unwrap();
    let response = worker.join().unwrap();
    assert_eq!(response.effect, "unknown");
    assert_eq!(response.commit_state, CommitState::Unknown);
    assert_eq!(response.error.unwrap()["code"], "CONTROL.DISCONNECTED");
    assert_eq!(h.backend.writes.load(Ordering::SeqCst), 1);
}
#[test]
fn a_long_collection_reaches_the_server_without_broadening_other_request_limits() {
    let harness = Harness::new(false, Duration::ZERO, false);
    let mut request = Request::new(None,serde_json::from_value(json!({
        "method":"collect_table","resource_id":"grid","table":{"role":"grid"},
        "columns":["ID"],"row_key":"ID","traversal":{"mode":"virtual_scroll","container":{"role":"region"}}
    })).unwrap());
    request.timeout_ms = 120_000;
    // The read-only endpoint still decides whether this collection can run.
    assert_eq!(
        harness.client.request(&request).error.unwrap()["code"],
        "POLICY.DENIED"
    );
    request.operation = Operation::Targets { provider: None };
    assert_eq!(
        harness.client.request(&request).error.unwrap()["code"],
        "CONTROL.INVALID_REQUEST"
    );
}

#[test]
fn blocked_transport_writer_cannot_defeat_the_client_deadline() {
    let h = Harness::new(false, Duration::ZERO, true);
    let mut request = Request::new(None, Operation::Targets { provider: None });
    request.timeout_ms = 20;
    let started = Instant::now();
    let response = h.client.request(&request);
    assert!(started.elapsed() < Duration::from_millis(500));
    assert_eq!(response.error.unwrap()["code"], "CONTROL.TIMEOUT");
    // The first write still holds the pipe. A queued table request can be
    // withdrawn with certainty before the writer gets a chance to send it.
    let mut queued = Request::new(None,serde_json::from_value(json!({
        "method":"collect_table","resource_id":"grid","table":{"role":"grid"},
        "columns":["ID"],"row_key":"ID","traversal":{"mode":"virtual_scroll","container":{"role":"region"}}
    })).unwrap());
    queued.timeout_ms = 20;
    let response = h.client.request(&queued);
    assert_eq!(response.effect, "not_applied");
    let error = response.error.unwrap();
    assert_eq!(error["code"], "CONTROL.TIMEOUT");
    assert_eq!(error["details"]["collection"]["failed_stage"], "queue");
}
#[test]
fn framing_rejects_truncation_oversize_and_protocol_injection() {
    assert!(transport::read_frame(&mut BufReader::new(&b"123456\n"[..]), 4).is_err());
    assert!(transport::read_frame(&mut BufReader::new(&b"{}"[..]), 64).is_err());
    assert!(serde_json::from_value::<Request>(json!({"request_id":"a","timeout_ms":20,"operation":{"method":"targets","principal":"admin"}})).is_err());
    assert!(serde_json::from_value::<Request>(json!({"request_id":"a","timeout_ms":20,"principal":"admin","operation":{"method":"targets"}})).is_err());
}

#[test]
fn handshake_distinguishes_invalid_frames_eof_and_read_errors() {
    struct FailingReader;
    impl Read for FailingReader {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "fixture read error",
            ))
        }
    }

    let invalid = RemoteClient::from_streams(&b"private startup banner\n"[..], io::sink())
        .err()
        .unwrap();
    assert_eq!(invalid.code, "CONTROL.CONNECT_FAILED");
    assert_eq!(invalid.details["reason"], "invalid_frame");
    assert!(!invalid.message.contains("private startup banner"));

    let eof = RemoteClient::from_streams(io::empty(), io::sink())
        .err()
        .unwrap();
    assert_eq!(eof.code, "CONTROL.CONNECT_FAILED");
    assert_eq!(eof.details["reason"], "eof");

    let read = RemoteClient::from_streams(FailingReader, io::sink())
        .err()
        .unwrap();
    assert_eq!(read.code, "CONTROL.CONNECT_FAILED");
    assert_eq!(read.details["reason"], "read_error");
}

#[test]
fn handshake_reports_write_error_while_response_stream_is_open() {
    struct FailingWriter;
    impl Write for FailingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "fixture write error",
            ))
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (reader, _) = listener.accept().unwrap();
    let write = RemoteClient::from_streams(reader, FailingWriter)
        .err()
        .unwrap();
    assert_eq!(write.code, "CONTROL.CONNECT_FAILED");
    assert_eq!(write.details["reason"], "write_error");
    drop(peer);
}

#[cfg(unix)]
#[test]
fn handshake_preserves_the_child_exit_code_in_details() {
    for (script, reason) in [
        ("exit 23", "child_exited"),
        ("printf 'invalid frame\\n'; exit 23", "invalid_frame"),
    ] {
        let failure = RemoteClient::spawn(&["/bin/sh".into(), "-c".into(), script.into()])
            .err()
            .unwrap();
        assert_eq!(failure.code, "CONTROL.CONNECT_FAILED");
        assert_eq!(failure.details["reason"], reason);
        assert_eq!(failure.details["child_exited"], true);
        assert_eq!(failure.details["exit_code"], 23);
    }
}

#[test]
fn handshake_rejects_an_already_closed_session() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (mut peer, _) = listener.accept().unwrap();
    let server = std::thread::spawn(move || {
        let frame = transport::read_frame(&mut BufReader::new(&peer), transport::MAX_REQUEST_BYTES)
            .unwrap()
            .unwrap();
        let request: Request = serde_json::from_slice(&frame).unwrap();
        writeln!(
            peer,
            "{}",
            json!({
                "protocol_version": PROTOCOL_VERSION,
                "request_id": request.request_id,
                "session_id": "closed-session",
                "effect": "not_applied",
                "commit_state": "not_committed",
                "data": {"session_id": "closed-session", "closed": true},
            })
        )
        .unwrap();
    });

    let failure = RemoteClient::from_streams(client.try_clone().unwrap(), client)
        .err()
        .expect("a terminal handshake must fail");
    server.join().unwrap();
    assert_eq!(failure.code, "CONTROL.CONNECT_FAILED");
    assert_eq!(failure.details["reason"], "rejected");
}

#[test]
fn reconnect_never_replays_pending_input_or_accepts_old_targets() {
    let h = Harness::new(true, Duration::from_millis(150), false);
    let target = h.target();
    let old_target = target.clone();
    let client = h.client.clone();
    let worker = std::thread::spawn(move || {
        client.request(&Request::new(
            None,
            Operation::Act {
                verify: None,
                target,
                action: Action::click(),
            },
        ))
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    while h.backend.writes.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    h.socket.shutdown(Shutdown::Both).unwrap();
    assert_eq!(worker.join().unwrap().commit_state, CommitState::Unknown);
    drop(h);
    let new = Harness::new(true, Duration::ZERO, false);
    assert_eq!(new.backend.writes.load(Ordering::SeqCst), 0);
    let rejected = new.call(Operation::Act {
        verify: None,
        target: old_target,
        action: Action::click(),
    });
    assert_eq!(rejected.commit_state, CommitState::NotCommitted);
    assert_eq!(rejected.error.unwrap()["code"], "CONTROL.SESSION_MISMATCH");
    assert_eq!(new.backend.writes.load(Ordering::SeqCst), 0);
}

/// A request issued while the client reader is handling the terminal response
/// must fail fast. It once could register after the reader had exited and then
/// wait out its whole timeout (seen about once in a hundred runs).
#[test]
fn requests_racing_a_terminal_response_fail_fast() {
    for i in 0..300 {
        let h = Harness::with_budget(false, Duration::ZERO, false, 2);
        assert!(h.call(Operation::Capabilities {}).error.is_none());
        assert_eq!(
            h.call(Operation::Capabilities {}).error.unwrap()["code"],
            "CONTROL.SESSION_LIMIT"
        );
        let start = Instant::now();
        let response = h.call(Operation::Capabilities {});
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "iteration {i}: {} after {:?}",
            response.error.unwrap()["code"],
            start.elapsed()
        );
    }
}
