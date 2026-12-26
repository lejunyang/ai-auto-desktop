//! A helper owns held input; slow AX validation runs outside its polling loop.
use super::*;
use crate::atspi::{CancellationToken, DragPathValidation};
use std::io::{ErrorKind, Write};
use std::os::fd::{AsRawFd, RawFd};

mod timed_typing;
pub(super) use timed_typing::TimedTyping;

struct WorkerPermit(Arc<AtomicBool>);

impl Drop for WorkerPermit {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

pub(super) enum Validation<'a> {
    Worker {
        busy: Arc<AtomicBool>,
        validate: DragPathValidation,
    },
    Inline(&'a dyn Fn(Instant) -> Result<(), AutomationError>),
    Keyboard {
        prove: &'a dyn Fn(usize, Instant) -> Result<KeyboardDecision, AutomationError>,
        focus: &'a dyn Fn(Instant) -> Result<(), AutomationError>,
    },
}

/// Which part of the proven text state stopped a correction. The ACK byte is
/// still `x`; this only keeps the reason the backend already read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ProofMismatch {
    Caret,
    Selection,
    Text,
}

impl ProofMismatch {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Caret => "caret",
            Self::Selection => "selection",
            Self::Text => "text",
        }
    }

    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::Caret => "caret_changed",
            Self::Selection => "selection_changed",
            Self::Text => "text_changed",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum KeyboardDecision {
    Continue,
    Go,
    Stop(ProofMismatch),
}

pub(super) struct Request<'a> {
    pub path: &'a Path,
    pub args: &'a [String],
    pub nonce: &'a str,
    pub payload: Option<&'a [u8]>,
    pub plan: Option<&'a [u8]>,
    pub handshakes: usize,
    pub poll: Duration,
    pub cleanup_grace: Duration,
    pub deadline: Instant,
    pub token: Option<&'a CancellationToken>,
    pub validation: Validation<'a>,
    pub timing: Option<&'a mut FixedInterval>,
    pub timed: Option<&'a mut TimedTyping>,
}

pub(super) const RELEASE_RESERVE: Duration = Duration::from_millis(250);
const MIN_STROKE_PROOF_TIMEOUT: Duration = Duration::from_millis(10);
const MAX_STROKE_PROOF_TIMEOUT: Duration = Duration::from_millis(50);
const FULL_CONFIRMATION: Duration = Duration::from_millis(250);
const FULL_CONFIRMATION_FLOOR_GAPS: u32 = 2;
const MIN_INTERMEDIATE_CONFIRMATION: Duration = Duration::from_millis(50);
const NATIVE_STROKE_RESERVE: Duration = Duration::from_millis(10);
const FINAL_STROKE_RESERVE: Duration = FULL_CONFIRMATION.saturating_add(NATIVE_STROKE_RESERVE);
const ACK_HANDOFF_RESERVE: Duration = Duration::from_millis(10);
const ACK_JITTER: Duration = Duration::from_millis(5);

pub(super) struct FixedInterval {
    interval: Duration,
    strokes: usize,
    deadline: Instant,
    confirmation_in_ack: bool,
    intermediate_confirmation: Duration,
    first_ack: Option<Instant>,
    last_ack: Option<Instant>,
    delay: Duration,
    late_strokes: usize,
}

impl FixedInterval {
    pub(super) fn new(
        interval: Duration,
        strokes: usize,
        deadline: Instant,
        confirmation_in_ack: bool,
    ) -> Self {
        Self {
            interval,
            strokes,
            deadline,
            confirmation_in_ack,
            intermediate_confirmation: FULL_CONFIRMATION,
            first_ack: None,
            last_ack: None,
            delay: Duration::ZERO,
            late_strokes: 0,
        }
    }

    fn offset(&self, index: usize) -> Duration {
        self.interval * index as u32
    }

    fn due(&self, index: usize) -> Option<Instant> {
        self.first_ack
            .map(|first| first + self.offset(index) + self.delay)
    }

    fn record_ack(&mut self, index: usize, now: Instant) {
        if let Some(due) = self.due(index) {
            let late = now.saturating_duration_since(due);
            if late > ACK_JITTER.min(self.interval) {
                self.late_strokes += 1;
                self.delay += late;
            }
        }
        self.first_ack.get_or_insert(now);
        self.last_ack = Some(now);
    }

    pub(super) fn dispatch_deadline(&self) -> Instant {
        self.deadline - RELEASE_RESERVE
    }

    pub(super) fn preflight(&self, now: Instant) -> Result<(), AutomationError> {
        let gaps = (self.strokes - 1) as u32;
        let required = if self.confirmation_in_ack {
            // Preserve the admission budget for up to two full confirmations,
            // even when the helper can use a shorter window for a longer text.
            self.minimum_budget(FULL_CONFIRMATION, gaps.min(FULL_CONFIRMATION_FLOOR_GAPS))
                .max(self.minimum_budget(MIN_INTERMEDIATE_CONFIRMATION, gaps))
        } else {
            self.minimum_budget(FULL_CONFIRMATION, gaps)
        };
        self.budget_slack(now, required).map(|_| ())
    }

    fn prepare_first_ack(&mut self, now: Instant) -> Result<Duration, AutomationError> {
        self.preflight(now)?;
        let remaining = self.deadline.saturating_duration_since(now);
        let gaps = (self.strokes - 1) as u32;
        self.intermediate_confirmation =
            if self.minimum_budget(FULL_CONFIRMATION, gaps) <= remaining {
                FULL_CONFIRMATION
            } else {
                let per_gap = (remaining - FINAL_STROKE_RESERVE - RELEASE_RESERVE) / gaps;
                let confirmation = per_gap
                    .saturating_sub(
                        MAX_STROKE_PROOF_TIMEOUT + NATIVE_STROKE_RESERVE + ACK_HANDOFF_RESERVE,
                    )
                    .max(MIN_INTERMEDIATE_CONFIRMATION);
                Duration::from_millis(confirmation.as_millis() as u64)
            };
        if gaps == 0 {
            return Ok(Duration::ZERO);
        }
        let required = self.minimum_budget(self.intermediate_confirmation, gaps);
        let extra_per_gap = self.budget_slack(now, required)? / gaps;
        Ok((MIN_STROKE_PROOF_TIMEOUT + extra_per_gap).min(MAX_STROKE_PROOF_TIMEOUT))
    }

    fn gap_budget(&self, confirmation: Duration, proof_timeout: Duration) -> Duration {
        // The previous confirmation can run during the interval. The next
        // element proof starts only after both the confirmation and the wait.
        self.interval.max(confirmation + NATIVE_STROKE_RESERVE)
            + proof_timeout
            + ACK_HANDOFF_RESERVE
    }

    fn ack_deadline(&self, next: usize, proof_timeout: Duration) -> Option<Instant> {
        let last = self.last_ack?;
        (next < self.strokes).then(|| {
            let gap = self.gap_budget(self.intermediate_confirmation, proof_timeout);
            let later_gaps = (self.strokes - next - 1) as u32;
            let latest = self.dispatch_deadline() - FINAL_STROKE_RESERVE - gap * later_gaps;
            (last + gap).min(latest)
        })
    }

    fn minimum_budget(&self, confirmation: Duration, gaps: u32) -> Duration {
        self.gap_budget(confirmation, MIN_STROKE_PROOF_TIMEOUT) * gaps
            + FINAL_STROKE_RESERVE
            + RELEASE_RESERVE
    }

    fn budget_slack(&self, now: Instant, required: Duration) -> Result<Duration, AutomationError> {
        let remaining = self.deadline.saturating_duration_since(now);
        if required > remaining {
            return Err(super::super::timeout_error(false)
                .with_detail("dispatch_started", json!(false))
                .with_detail("required_ms", json!(required.as_millis()))
                .with_detail("remaining_ms", json!(remaining.as_millis())));
        }
        Ok(remaining - required)
    }

    pub(super) fn receipt(&self) -> Value {
        json!({
            "schedule": "fixed_interval_v1",
            "interval_ms": self.interval.as_millis(),
            "strokes": self.strokes,
            "planned_ms": self.offset(self.strokes - 1).as_millis(),
            "actual_ms": self.first_ack.zip(self.last_ack).map(|(first, last)| (last - first).as_millis()),
            "late_strokes": self.late_strokes,
        })
    }
}

fn nonblocking(fd: RawFd) -> std::io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn drain(reader: &mut impl Read, bytes: &mut Vec<u8>) -> Result<(), AutomationError> {
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(count) => {
                if bytes.len() + count > XTEST_OUTPUT_LIMIT {
                    return Err(protocol("helper output exceeded its limit"));
                }
                bytes.extend_from_slice(&chunk[..count]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(protocol("helper output could not be read")),
        }
    }
}

fn protocol(message: &str) -> AutomationError {
    driver_error("DRIVER.ACTION_FAILED", message)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_drag(
    path: &Path,
    args: &[String],
    nonce: &str,
    point_count: usize,
    deadline: Instant,
    token: Option<&CancellationToken>,
    busy: Arc<AtomicBool>,
    validate: DragPathValidation,
) -> Result<HelperOutput, AutomationError> {
    run(Request {
        path,
        args,
        nonce,
        payload: None,
        plan: None,
        handshakes: point_count + 1,
        poll: Duration::from_millis(5),
        cleanup_grace: Duration::from_millis(500),
        deadline,
        token,
        validation: Validation::Worker { busy, validate },
        timing: None,
        timed: None,
    })
}

fn check_wait(deadline: Instant, token: Option<&CancellationToken>) -> Result<(), AutomationError> {
    if let Some(token) = token {
        token.check()?;
    }
    remaining(deadline, false)?;
    Ok(())
}

fn write_pipe(
    pipe: &mut impl Write,
    bytes: &[u8],
    message: &str,
) -> Result<usize, AutomationError> {
    match pipe.write(bytes) {
        Ok(count) => Ok(count),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::WouldBlock | ErrorKind::Interrupted | ErrorKind::BrokenPipe
            ) =>
        {
            Ok(0)
        } // An exiting helper can still have a terminal result to read.
        Err(_) => Err(protocol(message)),
    }
}

#[derive(PartialEq, Eq)]
enum StreamPhase {
    Dispatch,
    Progress,
    Result,
}

fn collect_frames(
    frames: &mut Vec<u8>,
    output: &mut Vec<u8>,
    phase: &mut StreamPhase,
    mut validate: impl FnMut(&Value) -> Result<(), AutomationError>,
) -> Result<(), AutomationError> {
    let mut cursor = 0;
    while let Some(end) = frames[cursor..].iter().position(|b| *b == b'\n') {
        let end = cursor + end + 1;
        let line = &frames[cursor..end];
        cursor = end;
        let value: Value =
            serde_json::from_slice(line).map_err(|_| protocol("malformed helper frame"))?;
        if *phase == StreamPhase::Result
            || (*phase == StreamPhase::Progress && value.get("event").is_some())
        {
            return Err(protocol("unexpected frame after helper completion"));
        }
        if value["event"] == "validate_segment" {
            validate(&value)?;
        } else {
            if output.len() + line.len() > XTEST_OUTPUT_LIMIT {
                return Err(protocol("helper output exceeded its limit"));
            }
            if value["event"] == "keyboard_mapping" {
                validate(&value)?;
                output.extend_from_slice(line);
                continue;
            }
            output.extend_from_slice(line);
            if value["event"] == "dispatch_started" {
                validate(&value)?;
            } else if value["event"] == "input_progress" {
                if value.get("ok").is_some() || parse_helper_progress(&value).is_none() {
                    return Err(protocol("invalid helper input progress"));
                }
                *phase = StreamPhase::Progress;
            } else if value.get("event").is_none() && value["ok"].is_boolean() {
                *phase = StreamPhase::Result;
            } else if value["event"] == "stroke" {
                let down = value["down_ms"].as_u64();
                let up = value["up_ms"].as_u64();
                if value.as_object().is_none_or(|frame| frame.len() != 4)
                    || !value["index"].is_u64()
                    || !matches!((down, up), (Some(down), Some(up)) if up >= down)
                {
                    return Err(protocol("invalid helper stroke measurement"));
                }
                validate(&value)?;
            } else {
                return Err(protocol("unknown helper frame"));
            }
        }
    }
    frames.drain(..cursor);
    Ok(())
}

pub(super) fn run(request: Request<'_>) -> Result<HelperOutput, AutomationError> {
    let Request {
        path,
        args,
        nonce,
        payload,
        plan,
        handshakes,
        poll,
        cleanup_grace,
        deadline,
        token,
        validation,
        mut timing,
        mut timed,
    } = request;
    check_wait(deadline, token)?;
    // Retained by a blocked read-only worker after cancellation. A second path
    // cannot accumulate more DBus workers while that one is still returning.
    let permit = if let Validation::Worker { busy, .. } = &validation {
        busy.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .map_err(|_| {
                driver_error(
                    "DRIVER.ACTION_UNSUPPORTED",
                    "an earlier drag validation is still returning",
                )
            })?;
        Some(Arc::new(WorkerPermit(busy.clone())))
    } else {
        None
    };
    let mut command = Command::new(path);
    command
        .args(args)
        .current_dir(path.parent().unwrap_or_else(|| Path::new("/")))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    helper_environment(&mut command);
    // Opt in only for Unicode typing. Older helpers ignore this variable.
    let mut allow_loan = matches!(
        args.first().map(String::as_str),
        Some("type-text" | "timed-type")
    ) && !args.windows(2).any(|p| p[0] == "--mode" && p[1] == "keys");
    if allow_loan {
        command.env("AAD_X11_KEYBOARD_MAPPING_V1", "1");
    }
    use std::os::unix::process::CommandExt;
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut child = command
        .spawn()
        .map_err(|_| driver_error("DRIVER.UNAVAILABLE", "anchored helper could not be started"))?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    for fd in [
        child.stdin.as_ref().unwrap().as_raw_fd(),
        stdout.as_raw_fd(),
        stderr.as_raw_fd(),
    ] {
        if nonblocking(fd).is_err() {
            terminate(&mut child);
            return Err(protocol("helper pipes could not be made nonblocking"));
        }
    }
    let mut payload = payload
        .map(|bytes| {
            let mut frame = format!("text {}\n", bytes.len()).into_bytes();
            frame.extend_from_slice(bytes);
            frame
        })
        .unwrap_or_default();
    if let Some(plan) = plan {
        payload.extend_from_slice(format!("plan {}\n", plan.len()).as_bytes());
        payload.extend_from_slice(plan);
    }
    let mut pending = payload.as_slice();
    let mut frames = Vec::new();
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let mut next = 0usize;
    let mut worker: Option<mpsc::Receiver<Result<(), AutomationError>>> = None;
    let mut ready = false;
    let mut validation_pending = false;
    let mut phase = StreamPhase::Dispatch;
    let mut loan_announced = false;
    let mut invalid_frames = false;
    let mut proof_timeout = Duration::ZERO;
    let mut decision = KeyboardDecision::Continue;
    let result = (|| loop {
        check_wait(deadline, token)?;
        let stdin = child.stdin.as_mut().expect("piped stdin");
        if !pending.is_empty() {
            let count = write_pipe(stdin, pending, "helper payload could not be written")?;
            pending = &pending[count..];
        }
        let status = child
            .try_wait()
            .map_err(|_| protocol("helper state unavailable"))?;
        drain(&mut stdout, &mut frames)?;
        drain(&mut stderr, &mut diagnostics)?;
        let mut validation_requested = false;
        collect_frames(&mut frames, &mut output, &mut phase, |value| {
            let first_notice = std::mem::take(&mut allow_loan);
            if value["event"] == "keyboard_mapping" {
                if !first_notice || !pending.is_empty() || !mapping_notice(value) {
                    return Err(protocol("unexpected keyboard mapping notice"));
                }
                loan_announced = true;
                return Ok(());
            }
            if value["event"] == "stroke" {
                if let Some(timed) = &mut timed {
                    timed.observe(value)?;
                }
                return Ok(());
            }
            if value["event"] == "dispatch_started" {
                if let Some(timed) = &mut timed {
                    timed.observe(value)?;
                }
                if next == 0 {
                    return Err(protocol("helper dispatched before validation"));
                }
                return Ok(());
            }
            if validation_requested
                || validation_pending
                || worker.is_some()
                || ready
                || !pending.is_empty()
                || next >= handshakes
                || value["token"] != nonce
                || value["index"].as_u64() != Some(next as u64)
            {
                return Err(protocol("unexpected helper validation sequence"));
            }
            validation_requested = true;
            Ok(())
        })
        .inspect_err(|_| invalid_frames = true)?;
        if let Some(status) = status {
            if !frames.is_empty() {
                return Err(protocol("incomplete helper frame"));
            }
            if status.success() && next != handshakes {
                return Err(protocol("helper skipped validation"));
            }
            return Ok(status);
        }
        if phase != StreamPhase::Dispatch {
            worker = None;
            ready = false;
            validation_pending = false;
        } else {
            validation_pending |= validation_requested;
        }
        let ack_limit = timing
            .as_ref()
            .and_then(|timing| timing.ack_deadline(next, proof_timeout));
        if let Some(limit) = ack_limit.filter(|_| phase == StreamPhase::Dispatch) {
            check_wait(limit, token)?;
        }
        let ack_deadline = ack_limit.unwrap_or(deadline);
        let due = timing.as_ref().and_then(|timing| timing.due(next));
        if validation_pending && due.is_none_or(|due| Instant::now() >= due) {
            validation_pending = false;
            if timing.is_some() {
                check_wait(ack_deadline, token)?;
            }
            match &validation {
                Validation::Inline(validate) => {
                    let mut proof_deadline = ack_limit
                        .map_or(deadline, |limit| limit.min(Instant::now() + proof_timeout));
                    if let Some(timed) = &timed {
                        proof_deadline = proof_deadline.min(Instant::now() + timed.proof_timeout);
                    }
                    validate(proof_deadline)?;
                    ready = true;
                }
                Validation::Keyboard { prove, focus } => {
                    let proof_deadline = timed
                        .as_ref()
                        .unwrap()
                        .proof_deadline(next, Instant::now())
                        .min(deadline);
                    decision = prove(next, proof_deadline)?;
                    // Text reads can change the element focus while the X11
                    // window remains focused. The final proof precedes the ACK.
                    focus(proof_deadline)?;
                    ready = true;
                }
                Validation::Worker { validate, .. } => {
                    let (tx, rx) = mpsc::sync_channel(1);
                    let validate = validate.clone();
                    let permit = permit.clone();
                    let index = next;
                    std::thread::Builder::new()
                        .name("aad-drag-validation".into())
                        .spawn(move || {
                            let _permit = permit;
                            let _ = tx.send(validate(index));
                        })
                        .map_err(|_| protocol("drag validation worker could not be started"))?;
                    worker = Some(rx);
                }
            }
        }
        if let Some(receiver) = &worker {
            match receiver.try_recv() {
                Ok(result) => {
                    result?;
                    worker = None;
                    ready = true;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err(protocol("drag validation worker failed"));
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if ready {
            check_wait(ack_deadline, token)?;
            let stdin = child.stdin.as_mut().expect("piped stdin");
            let now = Instant::now();
            let mut ack = format!("ack {nonce} {next}");
            if let Some(timed) = timed.as_deref_mut().filter(|_| next == 0) {
                timed.prepare_first_ack(now)?;
                ack.push_str(&format!(" {:03}", timed.confirmation.as_millis()));
            }
            if let Some(timed) = &timed {
                timed.before_ack(next, now)?;
            }
            match decision {
                KeyboardDecision::Continue => {}
                KeyboardDecision::Go => ack.push_str(" g"),
                KeyboardDecision::Stop(_) => ack.push_str(" x"),
            }
            if let KeyboardDecision::Stop(mismatch) = decision {
                if let Some(timed) = timed.as_deref_mut() {
                    timed.stopped(mismatch);
                }
            }
            if let Some(timing) = timing.as_deref_mut().filter(|_| next == 0) {
                // Startup, keyboard mapping and the first element proof
                // have already used part of the action's budget.
                proof_timeout = timing.prepare_first_ack(now)?;
                if timing.confirmation_in_ack {
                    ack.push_str(&format!(
                        " {:03}",
                        timing.intermediate_confirmation.as_millis()
                    ));
                }
            }
            ack.push('\n');
            match write_pipe(stdin, ack.as_bytes(), "helper ACK could not be written")? {
                count if count == ack.len() => {
                    if let Some(timing) = &mut timing {
                        timing.record_ack(next, now);
                    }
                    ready = false;
                    next += 1;
                }
                0 => {}
                _ => return Err(protocol("helper ACK was truncated")),
            }
        }
        let wait = if let (true, Some(due)) = (validation_pending, due) {
            poll.min(due.saturating_duration_since(Instant::now()))
        } else {
            poll
        };
        std::thread::sleep(wait);
    })();
    match result {
        Ok(status) => Ok(HelperOutput {
            status,
            stdout: output,
            stderr: diagnostics,
        }),
        Err(error) => {
            let refused = matches!(
                error.code.as_str(),
                "DRIVER.FOCUS_LOST" | "DRIVER.STALE_SNAPSHOT"
            ) && matches!(
                validation,
                Validation::Inline(_) | Validation::Keyboard { .. }
            );
            if refused {
                // Let the helper observe EOF and report its native window
                // check and cleanup before falling back to cancellation.
                child.stdin.take();
                let until = Instant::now() + Duration::from_millis(20);
                while Instant::now() < until && child.try_wait().ok().flatten().is_none() {
                    std::thread::sleep(poll);
                }
            }
            let clean = terminate_with_grace(&mut child, cleanup_grace);
            let _ = drain(&mut stdout, &mut frames);
            // Cancellation can win the race with reading the very first
            // frame. Only a complete, first notice is still admissible here.
            if allow_loan && pending.is_empty() && phase == StreamPhase::Dispatch && !invalid_frames
            {
                loan_announced = frames
                    .split_inclusive(|byte| *byte == b'\n')
                    .next()
                    .filter(|line| line.ends_with(b"\n"))
                    .and_then(|line| serde_json::from_slice(line).ok())
                    .is_some_and(|frame| mapping_notice(&frame));
            }
            // Include evidence written during cleanup, even if a malformed
            // frame caused the protocol loop to stop.
            output.extend_from_slice(&frames);
            let dispatched = helper_dispatched(&output);
            // Salvaging key-release evidence must not turn a rejected notice
            // or invalid completion frame into proof of mapping restoration.
            let receipt = |error| {
                let mut error = with_helper_receipt(error, &output);
                if !loan_announced {
                    error.details.remove("keyboard_mapping");
                } else if invalid_frames {
                    if let Some(mapping) = error.details.get_mut("keyboard_mapping") {
                        mapping["restore"] = json!("unknown");
                    }
                }
                error
            };
            if let Some(timed) = &mut timed {
                for value in frames
                    .split(|byte| *byte == b'\n')
                    .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
                    .filter(|value| {
                        matches!(value["event"].as_str(), Some("stroke" | "dispatch_started"))
                    })
                {
                    if let Err(error) = timed.observe(&value) {
                        return Err(receipt(
                            error
                                .with_effect("unknown")
                                .with_detail("dispatch_started", json!(dispatched)),
                        ));
                    }
                }
            }
            let error = if matches!(
                validation,
                Validation::Inline(_) | Validation::Keyboard { .. }
            ) {
                if let Some(code) = helper_error_code(&output) {
                    error.with_detail("helper_code", json!(code))
                } else {
                    error
                }
            } else {
                error
            };
            Err(receipt(
                error
                    .with_effect(if dispatched || !clean {
                        "unknown"
                    } else {
                        "not_applied"
                    })
                    .with_detail("dispatch_started", json!(dispatched))
                    .with_detail("helper_exited_before_kill", json!(clean)),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    const NONCE: &str = "0123456789abcdef0123456789abcdef";
    const PROGRESS: &str = r#"{"event":"input_progress","unit":"button","delivered":1,"total":1,"proven_window":42,"released":true}"#;

    #[test]
    fn timed_typing_frames_preserve_text_plan_and_per_stroke_validation() {
        let script = Script::new(&format!(
            r#"
IFS= read -r header || exit 1
[ "$header" = "text 1" ] || exit 2
[ "$(dd bs=1 count=1 2>/dev/null)" = "a" ] || exit 3
IFS= read -r header || exit 4
[ "$header" = "plan 6" ] || exit 5
[ "$(dd bs=1 count=6 2>/dev/null)" = "v2plan" ] || exit 6
printf '{{"event":"validate_segment","token":"{NONCE}","index":0}}\n'
IFS= read -r ack || exit 7
[ "$ack" = "ack {NONCE} 0" ] || exit 8
printf '{{"event":"dispatch_started"}}\n'
printf '{{"event":"stroke","index":0,"down_ms":0,"up_ms":115}}\n'
printf '%s\n' '{PROGRESS}'
printf '{{"ok":true,"dispatch_started":true,"events":2}}\n'
"#
        ));
        let proofs = AtomicUsize::new(0);
        let output = run(Request {
            path: Path::new("/bin/sh"),
            args: &script.args,
            nonce: NONCE,
            payload: Some(b"a"),
            plan: Some(b"v2plan"),
            handshakes: 1,
            poll: Duration::from_millis(1),
            cleanup_grace: RELEASE_RESERVE,
            deadline: Instant::now() + Duration::from_secs(2),
            token: None,
            validation: Validation::Inline(&|_| {
                proofs.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
            timing: None,
            timed: None,
        })
        .unwrap();
        assert!(output.status.success());
        assert_eq!(proofs.load(Ordering::SeqCst), 1);
        assert!(String::from_utf8(output.stdout)
            .unwrap()
            .contains("\"up_ms\":115"));
    }

    #[test]
    fn timed_typing_receipts_read_normal_and_cleanup_stroke_frames() {
        use aad_platform::input_timing::{plan_typing, TypingRequest};
        for (cancel, report_progress) in [(false, true), (true, true), (true, false)] {
            let progress = r#"{"event":"input_progress","unit":"codepoint","delivered":1,"total":1,"proven_window":42,"released":true}"#;
            let stroke = r#"{"event":"stroke","index":0,"down_ms":0,"up_ms":100}"#;
            let cleanup_progress = if report_progress { progress } else { "" };
            let ready =
                std::env::temp_dir().join(format!("aad-typing-ready-{}", uuid::Uuid::new_v4()));
            let script = Script::new(&format!(
                r#"
trap 'printf "%s\n" '\''{{"event":"dispatch_started"}}'\'' '\''{stroke}'\'' '\''{cleanup_progress}'\''; exit 0' TERM
printf '{{"event":"validate_segment","token":"{NONCE}","index":0}}\n'
IFS= read -r ack || exit 1
[ "$ack" = "ack {NONCE} 0 250" ] || exit 2
if [ "{cancel}" = "true" ]; then : > '{ready}'; IFS= read -r ignored; else
printf '{{"event":"dispatch_started"}}\n'
printf '%s\n' '{stroke}' '{progress}'
printf '{{"ok":true,"dispatch_started":true,"events":2}}\n'
fi
"#,
                ready = ready.display(),
            ));
            let mut timing = TimedTyping::new(
                plan_typing(TypingRequest {
                    chars: &['a'],
                    seed: 42,
                    speed: 1.0,
                    typo: false,
                })
                .unwrap(),
                1.0,
                false,
                Instant::now() + Duration::from_secs(3),
            );
            let token = CancellationToken::new();
            let cancellation = token.clone();
            let acknowledged = ready.clone();
            let thread = std::thread::spawn(move || {
                if cancel {
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while !acknowledged.exists() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    let received = acknowledged.exists();
                    cancellation.cancel();
                    assert!(received, "helper must receive the ACK before cancellation");
                }
            });
            let result = run(Request {
                path: Path::new("/bin/sh"),
                args: &script.args,
                nonce: NONCE,
                payload: None,
                plan: None,
                handshakes: 1,
                poll: Duration::from_millis(1),
                cleanup_grace: RELEASE_RESERVE,
                deadline: timing.dispatch_deadline(),
                token: Some(&token),
                validation: Validation::Inline(&|_| Ok(())),
                timing: None,
                timed: Some(&mut timing),
            });
            thread.join().unwrap();
            if cancel {
                std::fs::remove_file(&ready).unwrap();
                let error = result.err().unwrap();
                assert_eq!(error.code, "DRIVER.CANCELLED");
                timing.progress(
                    error.details.get("input_progress").unwrap_or(&Value::Null),
                    false,
                );
                assert_eq!(timing.receipt()["phase"], "dispatch");
            } else {
                let output = result.unwrap();
                assert!(output.status.success());
                timing
                    .complete(&helper_input_receipt(&output.stdout)["input_progress"])
                    .unwrap();
            }
            assert_eq!(timing.receipt()["measured_hold_ms"]["max"], 100);
            assert_eq!(
                timing.receipt()["held_released"],
                if report_progress {
                    json!(true)
                } else {
                    json!("unknown")
                }
            );
            assert_eq!(timing.receipt()["delivered"], 1);
        }
    }

    #[test]
    fn correction_stop_ack_preserves_typo_progress_without_dispatching_backspace() {
        use aad_platform::input_timing::{plan_typing, StrokeRole, TypingRequest};
        let plan = plan_typing(TypingRequest {
            chars: &"AaLLoo!!, .? Zz".chars().collect::<Vec<_>>(),
            seed: 18,
            speed: 1.0,
            typo: true,
        })
        .unwrap();
        let typo = plan.typo_index.unwrap();
        let count = plan.strokes.len();
        let script = Script::new(&format!(
            r#"
for index in 0 1 2 3 4 5 6; do
printf '{{"event":"validate_segment","token":"{NONCE}","index":%s}}\n' "$index"
IFS= read -r ack || exit 1
if [ "$index" = 0 ]; then [ "$ack" = "ack {NONCE} 0 250" ] || exit 2; printf '{{"event":"dispatch_started"}}\n'
elif [ "$index" = {typo} ]; then [ "$ack" = "ack {NONCE} $index g" ] || exit 3
elif [ "$index" = 6 ]; then
[ "$ack" = "ack {NONCE} $index x" ] || exit 4
printf '{{"event":"input_progress","unit":"codepoint","delivered":6,"total":{count},"proven_window":42,"released":true}}\n'
printf '{{"ok":false,"code":"caret_proof_failed","dispatch_started":true}}\n'
exit 70
else [ "$ack" = "ack {NONCE} $index" ] || exit 5
fi
printf '{{"event":"stroke","index":%s,"down_ms":%s,"up_ms":%s}}\n' "$index" "$((index*200))" "$((index*200+100))"
done
"#
        ));
        let mut timing =
            TimedTyping::new(plan, 1.0, true, Instant::now() + Duration::from_secs(30));
        let proof_plan = timing.plan.clone();
        let decision = |index: usize, _| {
            Ok(match proof_plan.strokes[index].role {
                StrokeRole::Typo => KeyboardDecision::Go,
                StrokeRole::Backspace => KeyboardDecision::Stop(ProofMismatch::Caret),
                _ => KeyboardDecision::Continue,
            })
        };
        let output = run(Request {
            path: Path::new("/bin/sh"),
            args: &script.args,
            nonce: NONCE,
            payload: None,
            plan: None,
            handshakes: count,
            poll: Duration::from_millis(1),
            cleanup_grace: RELEASE_RESERVE,
            deadline: timing.dispatch_deadline(),
            token: None,
            validation: Validation::Keyboard {
                prove: &decision,
                focus: &|_| Ok(()),
            },
            timing: None,
            timed: Some(&mut timing),
        })
        .unwrap();
        assert_eq!(output.status.code(), Some(70));
        let error = parse_input_helper(output, "keyboard_dispatch", 2, 42).unwrap_err();
        timing.progress(&error.details["input_progress"], false);
        timing.failed(&error);
        assert_eq!(timing.receipt()["delivered"], 6);
        assert_eq!(timing.receipt()["held_released"], true);
        assert_eq!(
            timing.receipt()["typo_correction"]["correction_pending"],
            true
        );
        assert_eq!(timing.receipt()["typo_correction"]["applied"], false);
        assert_eq!(
            timing.receipt()["typo_correction"]["reason"],
            "caret_changed"
        );
    }

    #[test]
    fn correction_go_ack_delivers_the_planned_sequence_and_receipt() {
        use aad_platform::input_timing::{plan_typing, StrokeRole, TypingRequest};
        let plan = plan_typing(TypingRequest {
            chars: &"AaLLoo!!, .? Zz".chars().collect::<Vec<_>>(),
            seed: 18,
            speed: 1.0,
            typo: true,
        })
        .unwrap();
        let typo = plan.typo_index.unwrap();
        let backspace = typo + 1;
        let count = plan.strokes.len();
        let indices = (0..count)
            .map(|index| index.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        let script = Script::new(&format!(
            r#"
for index in {indices}; do
printf '{{"event":"validate_segment","token":"{NONCE}","index":%s}}\n' "$index"
IFS= read -r ack || exit 1
expected="ack {NONCE} $index"
if [ "$index" = 0 ]; then expected="$expected 250"; fi
if [ "$index" = {typo} ] || [ "$index" = {backspace} ]; then expected="$expected g"; fi
[ "$ack" = "$expected" ] || exit 2
if [ "$index" = 0 ]; then printf '{{"event":"dispatch_started"}}\n'; fi
printf '{{"event":"stroke","index":%s,"down_ms":%s,"up_ms":%s}}\n' "$index" "$((index*200))" "$((index*200+100))"
done
printf '{{"event":"input_progress","unit":"codepoint","delivered":{count},"total":{count},"proven_window":42,"released":true}}\n'
printf '{{"ok":true,"dispatch_started":true,"events":34}}\n'
"#
        ));
        let mut timing =
            TimedTyping::new(plan, 1.0, true, Instant::now() + Duration::from_secs(30));
        let proof_plan = timing.plan.clone();
        let decision = |index: usize, _| {
            Ok(
                if matches!(
                    proof_plan.strokes[index].role,
                    StrokeRole::Typo | StrokeRole::Backspace
                ) {
                    KeyboardDecision::Go
                } else {
                    KeyboardDecision::Continue
                },
            )
        };
        let output = run(Request {
            path: Path::new("/bin/sh"),
            args: &script.args,
            nonce: NONCE,
            payload: None,
            plan: None,
            handshakes: count,
            poll: Duration::from_millis(1),
            cleanup_grace: RELEASE_RESERVE,
            deadline: timing.dispatch_deadline(),
            token: None,
            validation: Validation::Keyboard {
                prove: &decision,
                focus: &|_| Ok(()),
            },
            timing: None,
            timed: Some(&mut timing),
        })
        .unwrap();
        assert!(output.status.success());
        let result = parse_input_helper(output, "keyboard_dispatch", 2, 42).unwrap();
        timing.complete(&result["input_progress"]).unwrap();
        assert_eq!(timing.receipt()["typo_correction"]["applied"], true);
        assert_eq!(
            timing.receipt()["typo_correction"]["correction_pending"],
            false
        );
        assert_eq!(timing.receipt()["seed"], 18);
        assert_eq!(timing.receipt()["delivered"], count);
    }

    #[test]
    fn correction_rechecks_element_focus_after_the_text_read_before_acknowledging() {
        use aad_platform::input_timing::{plan_typing, TypingRequest};
        let script = Script::new(&format!(
            r#"
printf '{{"event":"validate_segment","token":"{NONCE}","index":0}}\n'
if IFS= read -r ack; then printf '{{"event":"dispatch_started"}}\n'; exit 70; fi
printf '{{"event":"input_progress","unit":"codepoint","delivered":0,"total":3,"proven_window":42,"released":true}}\n'
printf '{{"ok":false,"code":"path_ack_eof","dispatch_started":false}}\n'
exit 1
"#
        ));
        let mut timing = TimedTyping::new(
            plan_typing(TypingRequest {
                chars: &['a', 'b', 'c'],
                seed: 42,
                speed: 1.0,
                typo: true,
            })
            .unwrap(),
            1.0,
            true,
            Instant::now() + Duration::from_secs(3),
        );
        let focused = AtomicBool::new(true);
        let order = Mutex::new(Vec::new());
        let text = |_: usize, _| {
            order.lock().unwrap().push("text");
            // Same-window sibling takes focus while the old text/caret still match.
            focused.store(false, Ordering::SeqCst);
            Ok(KeyboardDecision::Go)
        };
        let focus = |_| {
            order.lock().unwrap().push("focus");
            if focused.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err(driver_error(
                    "DRIVER.FOCUS_LOST",
                    "the observed control lost keyboard focus",
                )
                .with_detail("cause", json!("focused_element_changed")))
            }
        };
        let result = run(Request {
            path: Path::new("/bin/sh"),
            args: &script.args,
            nonce: NONCE,
            payload: None,
            plan: None,
            handshakes: 3,
            poll: Duration::from_millis(1),
            cleanup_grace: RELEASE_RESERVE,
            deadline: timing.dispatch_deadline(),
            token: None,
            validation: Validation::Keyboard {
                prove: &text,
                focus: &focus,
            },
            timing: None,
            timed: Some(&mut timing),
        });
        let error = result.err().unwrap();
        assert_eq!(error.code, "DRIVER.FOCUS_LOST");
        assert_eq!(error.details["dispatch_started"], false);
        assert_eq!(error.details["input_progress"]["delivered"], 0);
        assert_eq!(*order.lock().unwrap(), vec!["text", "focus"]);
    }

    #[test]
    fn fixed_interval_uses_absolute_offsets_and_does_not_catch_up_after_a_late_ack() {
        let start = Instant::now();
        let interval = Duration::from_millis(50);
        let mut timing = FixedInterval::new(interval, 4, start + Duration::from_secs(5), false);
        assert_eq!(timing.due(0), None);
        timing.record_ack(0, start);
        assert_eq!(timing.due(1), Some(start + interval));
        timing.record_ack(1, start + interval + ACK_JITTER);
        assert_eq!(timing.due(2), Some(start + interval * 2));
        let late_ack = start + Duration::from_millis(154);
        timing.record_ack(2, late_ack);
        assert_eq!(timing.due(3), Some(late_ack + interval));
        assert_eq!(
            timing.receipt(),
            json!({"schedule":"fixed_interval_v1", "interval_ms":50,
            "strokes":4, "planned_ms":150, "actual_ms":154, "late_strokes":1})
        );
    }

    #[test]
    fn fixed_interval_budget_counts_barriers_and_proofs_before_the_first_ack() {
        let now = Instant::now();
        let deadline = now + Duration::from_millis(900);
        let mut timing = FixedInterval::new(Duration::from_millis(50), 2, deadline, false);
        assert_eq!(timing.dispatch_deadline(), deadline - RELEASE_RESERVE);
        assert_eq!(
            timing
                .prepare_first_ack(now + Duration::from_millis(110))
                .unwrap(),
            MIN_STROKE_PROOF_TIMEOUT
        );
        let error = timing
            .prepare_first_ack(now + Duration::from_millis(111))
            .unwrap_err();
        assert_eq!(error.effect, "not_applied");
        assert_eq!(error.details["required_ms"], 790);
        assert_eq!(error.details["remaining_ms"], 789);
        assert_eq!(error.details["dispatch_started"], false);
    }

    #[test]
    fn fixed_interval_budgets_every_confirmation_at_the_same_proof_limit() {
        let start = Instant::now();
        let deadline = start + Duration::from_millis(1090);
        let mut timing = FixedInterval::new(Duration::from_millis(50), 3, deadline, true);
        let proof_timeout = timing.prepare_first_ack(start).unwrap();
        assert_eq!(proof_timeout, Duration::from_millis(20));
        assert_eq!(timing.ack_deadline(0, proof_timeout), None);
        timing.record_ack(0, start);
        assert_eq!(
            timing.ack_deadline(1, proof_timeout),
            Some(start + Duration::from_millis(290))
        );
        timing.record_ack(1, start + Duration::from_millis(289));
        assert_eq!(
            timing.ack_deadline(2, proof_timeout),
            Some(start + Duration::from_millis(579))
        );
        timing.record_ack(2, start + Duration::from_millis(578));
        assert_eq!(timing.ack_deadline(3, proof_timeout), None);
    }

    #[test]
    fn fixed_interval_keeps_full_confirmations_for_short_actions_near_deadline() {
        let start = Instant::now();
        let deadline = start + Duration::from_millis(1_250);
        let mut timing = FixedInterval::new(Duration::from_millis(50), 3, deadline, true);
        assert!(timing.preflight(start).is_ok());
        let error = timing
            .prepare_first_ack(start + Duration::from_millis(350))
            .unwrap_err();
        assert_eq!(error.details["required_ms"], 1070);
        assert_eq!(error.details["remaining_ms"], 900);
        assert_eq!(error.details["dispatch_started"], false);
    }

    #[test]
    fn fixed_interval_keeps_full_confirmation_when_it_fits_at_first_ack() {
        let start = Instant::now();
        let deadline = start + Duration::from_millis(10_200);
        let mut timing = FixedInterval::new(Duration::from_millis(50), 35, deadline, true);
        timing.preflight(start).unwrap();
        let first = start + Duration::from_millis(60);
        let proof = timing.prepare_first_ack(first).unwrap();
        assert_eq!(timing.intermediate_confirmation, FULL_CONFIRMATION);
        timing.record_ack(0, first);
        assert_eq!(
            timing.ack_deadline(1, proof),
            Some(first + FINAL_STROKE_RESERVE + proof + ACK_HANDOFF_RESERVE)
        );
    }

    #[test]
    fn fixed_interval_admits_adjacent_lengths_under_the_same_budget() {
        let start = Instant::now();
        let deadline = start + Duration::from_millis(9_500);
        let interval = Duration::from_millis(50);
        for strokes in [34, 35] {
            let mut timing = FixedInterval::new(interval, strokes, deadline, true);
            timing.preflight(start).unwrap();
            let first = start + Duration::from_millis(250);
            let proof = timing.prepare_first_ack(first).unwrap();
            assert!(timing.intermediate_confirmation < FULL_CONFIRMATION);
            assert!(timing.intermediate_confirmation >= MIN_INTERMEDIATE_CONFIRMATION);
            assert!(
                timing.gap_budget(timing.intermediate_confirmation, proof) * (strokes - 1) as u32
                    + FINAL_STROKE_RESERVE
                    + RELEASE_RESERVE
                    <= deadline - first
            );
        }
    }

    #[test]
    fn fixed_interval_uses_a_smaller_native_wait_when_the_full_window_does_not_fit() {
        let start = Instant::now();
        for (strokes, interval, timeout) in
            [(100, 50, 10_000), (50, 150, 10_000), (120, 50, 30_000)]
        {
            let deadline = start + Duration::from_millis(timeout);
            let mut timing =
                FixedInterval::new(Duration::from_millis(interval), strokes, deadline, true);
            assert!(timing.preflight(start).is_ok());
            assert!(
                FixedInterval::new(Duration::from_millis(interval), strokes, deadline, false)
                    .preflight(start)
                    .is_err()
            );
            let first = start + Duration::from_millis(250);
            let proof = timing.prepare_first_ack(first).unwrap();
            assert!(timing.intermediate_confirmation < FULL_CONFIRMATION);
            let gap = timing.gap_budget(timing.intermediate_confirmation, proof);
            for index in 0..strokes - 1 {
                let ack = first + gap * index as u32;
                timing.record_ack(index, ack);
                assert_eq!(timing.ack_deadline(index + 1, proof), Some(ack + gap));
            }
            assert!(
                first + gap * (strokes - 1) as u32 + FINAL_STROKE_RESERVE + RELEASE_RESERVE
                    <= deadline
            );
        }
    }

    struct Script {
        path: PathBuf,
        args: Vec<String>,
    }
    impl Script {
        fn new(body: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("aad-path-protocol-{}", uuid::Uuid::new_v4()));
            std::fs::write(&path, format!("trap 'exit 0' TERM\n{body}\n")).unwrap();
            // Other test threads can fork while this file is being written.
            // Execute the installed shell and read the fixture as data, so an
            // inherited writable descriptor cannot make exec fail with ETXTBSY.
            let args = vec![path.to_str().unwrap().to_owned()];
            Self { path, args }
        }
    }
    impl Drop for Script {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    #[test]
    fn protocol_fixture_runs_while_a_writable_descriptor_is_retained() {
        let script = Script::new("printf '{\"ok\":true}\\n'");
        let writer = std::fs::OpenOptions::new()
            .append(true)
            .open(&script.path)
            .unwrap();
        let result = run(Request {
            path: Path::new("/bin/sh"),
            args: &script.args,
            nonce: NONCE,
            payload: None,
            plan: None,
            handshakes: 0,
            poll: Duration::from_millis(1),
            cleanup_grace: RELEASE_RESERVE,
            deadline: Instant::now() + Duration::from_secs(2),
            token: None,
            validation: Validation::Inline(&|_| panic!("fixture has no input")),
            timing: None,
            timed: None,
        })
        .unwrap();
        assert!(result.status.success());
        assert_eq!(result.stdout, b"{\"ok\":true}\n");
        drop(writer);
    }

    fn handshake() -> Script {
        handshake_with_first_ack(&format!("ack {NONCE} 0"))
    }

    fn handshake_with_first_ack(first_ack: &str) -> Script {
        Script::new(&format!(
            r#"
for index in 0 1 2 3; do
    printf '{{"event":"validate_segment","token":"{NONCE}","index":%s}}\n' "$index"
    IFS= read -r line || exit 1
    if [ "$index" = 0 ]; then
        [ "$line" = "{first_ack}" ] || exit 2
        printf '{{"event":"dispatch_started"}}\n'
    else
        [ "$line" = "ack {NONCE} $index" ] || exit 2
    fi
done
printf '%s\n' '{PROGRESS}'
sleep 0.2
printf '{{"ok":true,"dispatch_started":true,"events":5}}\n'
"#
        ))
    }

    #[test]
    fn fixed_interval_waits_before_validating_each_next_stroke() {
        let script = handshake_with_first_ack(&format!("ack {NONCE} 0 250"));
        let interval = Duration::from_millis(25);
        let mut timing =
            FixedInterval::new(interval, 4, Instant::now() + Duration::from_secs(5), true);
        let proofs = Mutex::new(Vec::new());
        let output = run(Request {
            path: Path::new("/bin/sh"),
            args: &script.args,
            nonce: NONCE,
            payload: None,
            plan: None,
            handshakes: 4,
            poll: Duration::from_millis(1),
            cleanup_grace: RELEASE_RESERVE,
            deadline: timing.dispatch_deadline(),
            token: None,
            validation: Validation::Inline(&|_| {
                proofs.lock().unwrap().push(Instant::now());
                Ok(())
            }),
            timing: Some(&mut timing),
            timed: None,
        })
        .unwrap();
        assert!(output.status.success());
        let proofs = proofs.into_inner().unwrap();
        assert_eq!(proofs.len(), 4);
        for (index, proof) in proofs.iter().enumerate() {
            assert!(*proof - proofs[0] >= interval * index as u32);
        }
    }

    #[test]
    fn path_protocol_requires_sequential_nonce_bound_fresh_acks() {
        let script = handshake();
        let visited = Arc::new(Mutex::new(Vec::new()));
        let seen = visited.clone();
        let busy = Arc::new(AtomicBool::new(false));
        let result = run_drag(
            Path::new("/bin/sh"),
            &script.args,
            NONCE,
            3,
            Instant::now() + Duration::from_secs(2),
            None,
            busy.clone(),
            Arc::new(move |index| {
                seen.lock().unwrap().push(index);
                Ok(())
            }),
        )
        .unwrap();
        let input = parse_input_helper(result, "drag_path", 5, 42).unwrap();
        assert_eq!(input["input_progress"]["released"], true);
        assert_eq!(input["input_progress"]["delivered"], 1);
        assert_eq!(*visited.lock().unwrap(), vec![0, 1, 2, 3]);
        assert!(!busy.load(Ordering::SeqCst));
        for event in [
            r#"{"event":"validate_segment","token":"wrong","index":0}"#.to_string(),
            format!(r#"{{"event":"validate_segment","token":"{NONCE}","index":1}}"#),
        ] {
            let script = Script::new(&format!("printf '%s\\n' '{event}'\nread ignored"));
            let error = run_drag(
                Path::new("/bin/sh"),
                &script.args,
                NONCE,
                3,
                Instant::now() + Duration::from_secs(2),
                None,
                Arc::new(AtomicBool::new(false)),
                Arc::new(|_| panic!("invalid sequence dispatched validation")),
            )
            .err()
            .unwrap();
            assert_eq!(error.effect, "not_applied");
            assert_eq!(error.code, "DRIVER.ACTION_FAILED");
        }
    }

    #[test]
    fn terminal_progress_preserves_helper_failure_and_rejects_invalid_frames() {
        let initial_progress = PROGRESS.replace("\"delivered\":1", "\"delivered\":0");
        let result = r#"{"ok":false,"code":"focus_owner_changed","dispatch_started":false}"#;
        let invalid_progress = PROGRESS.replace("\"total\":1", "\"total\":0");
        let invalid_loan = r#"{"event":"keyboard_mapping","state":"borrowed"}"#;
        for (body, expected) in [
            (
                format!("printf '%s\\n' '{initial_progress}' '{result}'"),
                "DRIVER.FOCUS_LOST",
            ),
            (
                format!("printf '%s\\n' '{invalid_progress}' '{result}'"),
                "DRIVER.ACTION_FAILED",
            ),
            (
                format!("printf '%s\\n' '{invalid_loan}' '{{\"event\":\"input_progress\",\"unit\":\"codepoint\",\"total\":1,\"delivered\":0,\"proven_window\":42,\"released\":true,\"keyboard_mapping\":\"restored\"}}'"),
                "DRIVER.ACTION_FAILED",
            ),
            (
                format!("printf '%s\\n' '{result}' '{initial_progress}'"),
                "DRIVER.ACTION_FAILED",
            ),
            (
                format!(
                    "printf '%s\\n' '{initial_progress}' '{{\"event\":\"dispatch_started\"}}' '{result}'"
                ),
                "DRIVER.ACTION_FAILED",
            ),
            (
                format!("printf '%s\\n' '{initial_progress}'; printf '%s' '{result}'"),
                "DRIVER.ACTION_FAILED",
            ),
        ] {
            let script = Script::new(&format!("{body}\nexit 73"));
            let error = run_drag(
                Path::new("/bin/sh"),
                &script.args,
                NONCE,
                3,
                Instant::now() + Duration::from_secs(2),
                None,
                Arc::new(AtomicBool::new(false)),
                Arc::new(|_| panic!("terminal frames must not request validation")),
            )
            .and_then(|output| parse_input_helper(output, "drag_path", 5, 42))
            .unwrap_err();
            assert_eq!(error.code, expected, "{body}");
            assert!(!error.details.contains_key("keyboard_mapping"));
            if expected == "DRIVER.FOCUS_LOST" {
                assert_eq!(error.details["input_progress"]["released"], true);
                assert_eq!(error.effect, "not_applied");
            }
        }
    }

    #[test]
    fn inline_handshakes_keep_payload_and_acks_separate_without_retaining_frames() {
        let script = Script::new(&format!(
            r#"
            IFS= read -r header
            [ "$header" = "text 5" ] || exit 1
            [ "$(dd bs=1 count=5 status=none)" = "$(printf 'hi\nab')" ] || exit 2
            index=0
            while [ "$index" -lt 1024 ]; do
                printf '{{"event":"validate_segment","token":"{NONCE}","index":%s}}\n' "$index"
                IFS= read -r ack
                [ "$ack" = "ack {NONCE} $index" ] || exit 3
                index=$((index + 1))
            done
            printf '{{"ok":true}}\n'
            "#,
        ));
        let result = run(Request {
            path: Path::new("/bin/sh"),
            args: &script.args,
            nonce: NONCE,
            payload: Some(b"hi\nab"),
            plan: None,
            handshakes: 1024,
            poll: Duration::from_millis(1),
            cleanup_grace: Duration::from_millis(500),
            deadline: Instant::now() + Duration::from_secs(10),
            token: None,
            validation: Validation::Inline(&|_| Ok(())),
            timing: None,
            timed: None,
        })
        .unwrap();
        assert!(result.status.success(), "{:?}", result.stdout);
        assert_eq!(result.stdout, b"{\"ok\":true}\n");
    }

    #[test]
    fn blocked_ax_worker_cannot_delay_cancel_or_deadline_and_cannot_send_a_late_ack() {
        for cancel in [true, false] {
            let script = handshake();
            let token = super::super::super::CancellationToken::new();
            let signal = token.clone();
            let entered = Arc::new(AtomicBool::new(false));
            let reached = entered.clone();
            let release = Arc::new(AtomicBool::new(false));
            let unblocked = release.clone();
            let busy = Arc::new(AtomicBool::new(false));
            let coordinator = std::thread::spawn(move || {
                let until = Instant::now() + Duration::from_secs(2);
                while !reached.load(Ordering::SeqCst) && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(2));
                }
                if cancel {
                    signal.cancel();
                }
            });
            let started = Instant::now();
            let failure = run_drag(
                Path::new("/bin/sh"),
                &script.args,
                NONCE,
                3,
                started
                    + if cancel {
                        Duration::from_secs(2)
                    } else {
                        Duration::from_millis(250)
                    },
                Some(&token),
                busy.clone(),
                Arc::new(move |index| {
                    if index == 1 {
                        entered.store(true, Ordering::SeqCst);
                        while !unblocked.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                    }
                    Ok(())
                }),
            )
            .err()
            .unwrap();
            assert!(started.elapsed() < Duration::from_secs(1));
            assert_eq!(failure.effect, "unknown");
            assert_eq!(
                failure.code,
                if cancel {
                    "DRIVER.CANCELLED"
                } else {
                    "DRIVER.TIMEOUT"
                }
            );
            assert_eq!(failure.details["helper_exited_before_kill"], true);
            assert!(
                busy.load(Ordering::SeqCst),
                "blocked worker must keep its admission permit"
            );
            let denied = run_drag(
                Path::new("/bin/sh"),
                &script.args,
                NONCE,
                3,
                Instant::now() + Duration::from_secs(1),
                None,
                busy.clone(),
                Arc::new(|_| Ok(())),
            )
            .err()
            .unwrap();
            assert_eq!(denied.code, "DRIVER.ACTION_UNSUPPORTED");
            release.store(true, Ordering::SeqCst);
            coordinator.join().unwrap();
            let until = Instant::now() + Duration::from_secs(1);
            while busy.load(Ordering::SeqCst) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(!busy.load(Ordering::SeqCst));
        }
    }
}
