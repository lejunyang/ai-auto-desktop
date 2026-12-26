use aad_browser::recording::{self, Options};
use aad_control::{browser::BrowserBackend, Locator, Policy, Session};
use aad_core::AutomationError;
use clap::{Args, Subcommand};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

/// Replay wait budget when `--within-ms` is omitted.
const DEFAULT_WITHIN_MS: u64 = 5_000;
/// How long binding may take; unrelated to the replay budget.
const CHECKPOINT_BIND_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the recorder has to append the checkpoint row.
const CHECKPOINT_CONFIRM_TIMEOUT: Duration = Duration::from_secs(10);

mod mixed;

#[derive(Subcommand)]
pub enum Command {
    /// Record a selected Chromium page together with a native AT-SPI/X11 window.
    #[command(subcommand)]
    Mixed(mixed::Command),
    /// List existing browser profile directory IDs and their display names.
    Profiles {
        #[arg(long, value_parser = ["edge", "chrome", "brave"])]
        browser: String,
        /// Custom source user-data directory; default is this browser's daily data.
        #[arg(long)]
        profile_source: Option<PathBuf>,
        /// Include a read-only sample of browser occupancy for the whole user-data directory.
        #[arg(long)]
        include_running: bool,
    },
    /// List pages for explicit selection (does not start or restart a browser).
    Targets {
        #[arg(long, default_value_t = 9222)]
        cdp_port: u16,
        /// Only the standalone browser pages command opts into this lookup.
        #[arg(skip)]
        windows: bool,
    },
    /// Launch a browser or attach to an explicit page and record until stop/Ctrl+C.
    Start(Start),
    /// Request a graceful stop from another terminal.
    Stop {
        #[arg(long)]
        out: PathBuf,
    },
    /// Add a task note and request a screenshot at the next checkpoint.
    ///
    /// Add --wait-name to declare a business state the replay must see before
    /// its next action. The element is located on the recorded page when the
    /// mark is sent, so mark only after you can see it, and act next only
    /// after mark returns.
    Mark {
        #[arg(long)]
        out: PathBuf,
        /// What this mark means. Required unless --wait-name is given.
        #[arg(long, required_unless_present = "wait_name")]
        note: Option<String>,
        /// Exact element name to wait for; makes this an executable checkpoint.
        #[arg(long, value_name = "NAME")]
        wait_name: Option<String>,
        /// Element role to narrow --wait-name; required when the name is shared.
        #[arg(long, requires = "wait_name", value_name = "ROLE")]
        wait_role: Option<String>,
        /// Wait budget in milliseconds, 1..=30000; defaults to 5000.
        #[arg(
            long,
            requires = "wait_name",
            value_name = "MS",
            value_parser = clap::value_parser!(u64).range(1..=30000)
        )]
        within_ms: Option<u64>,
    },
    /// Rebuild the readable walkthrough from a completed recording's steps.
    Export {
        #[arg(long)]
        out: PathBuf,
    },
    /// Print a shareable counts-only summary of a finished recording.
    Summary {
        #[arg(long)]
        out: PathBuf,
    },
    /// Turn a completed recording into steps that replay with `aad run`.
    ///
    /// Each step names its page by address and its element by the role and
    /// name the control session finds it by. Typed passwords become inputs
    /// asked for at run time.
    Steps {
        #[arg(long)]
        out: PathBuf,
        /// Save them as a named recording and workflow, as `aad record --save`.
        #[arg(long, value_name = "NAME")]
        save: Option<String>,
        /// Replace an existing recording of that name.
        #[arg(long, requires = "save")]
        overwrite: bool,
    },
}

#[derive(Args)]
pub struct Start {
    #[arg(long, default_value_t = 9222, conflicts_with = "browser")]
    cdp_port: u16,
    /// Exact page ID returned by browser-record targets. Never guessed by title.
    #[arg(long, required_unless_present = "browser", conflicts_with = "browser")]
    page: Option<String>,
    /// Browser family. Select an existing profile separately with --existing-profile.
    #[arg(long, value_parser = ["edge", "chrome", "brave"])]
    browser: Option<String>,
    /// Open this URL AFTER recording listeners are installed.
    #[arg(long, requires = "browser")]
    url: Option<String>,
    /// Reuse/create a persistent working user-data directory; default is fresh/temp.
    #[arg(long, requires = "browser")]
    profile_dir: Option<PathBuf>,
    /// Copy an existing profile's login files. Omit ID only when exactly one exists.
    #[arg(long, requires = "browser", num_args = 0..=1, value_name = "ID")]
    existing_profile: Option<Option<String>>,
    /// Source user-data directory; defaults to the selected browser's daily data.
    #[arg(long, requires = "existing_profile")]
    profile_source: Option<PathBuf>,
    /// Close all browser windows sharing the directory. Unsaved work may be lost.
    #[arg(long, requires = "browser")]
    kill_browser: bool,
    /// Override executable discovery (use the matching --browser family).
    #[arg(long, requires = "browser")]
    browser_executable: Option<PathBuf>,
    /// Launch without a visible window, mainly for automated fixtures.
    #[arg(long, requires = "browser")]
    headless: bool,
    /// New directory; existing paths are never overwritten.
    #[arg(long)]
    out: PathBuf,
    /// Zero records until Ctrl+C or browser-record stop.
    #[arg(long, default_value_t = 0)]
    seconds: u64,
    /// Opt in to network secret filtering. Default: retain captured raw values.
    #[arg(long)]
    redact_network: bool,
    /// Disable viewport screenshots; otherwise capture key checkpoints.
    #[arg(long)]
    no_screenshots: bool,
    /// Maximum bytes per captured text request/response body. Zero skips bodies.
    #[arg(long, default_value_t = 32768)]
    body_limit: usize,
    /// Stop with an explicit incomplete status at the session storage budget.
    #[arg(long, default_value_t = 104857600)]
    max_bytes: u64,
    /// Stay on the selected page and its frames, without following login popups.
    #[arg(long)]
    no_follow_popups: bool,
}

impl Start {
    pub fn check_launch(&self) -> Result<(), Value> {
        if self.browser.is_some() {
            crate::execution::browser_launch(self.headless, self.kill_browser,
                "Use --headless without --kill-browser, or attach to a known CDP page with --cdp-port and --page.")?;
        }
        Ok(())
    }
}

fn pages(port: u16, windows: bool) -> recording::Result<Value> {
    use aad_browser::cdp::{AttachFailure, Client};

    // Share the existing list budget with the optional browser handshake and all lookups.
    let deadline = Instant::now() + Duration::from_secs(3);
    let targets = Client::list_targets_until(port, deadline)
        .map_err(|error| AttachFailure::new(port, error))?;
    let mut browser = if windows && !targets.is_empty() {
        Client::browser_until(port, deadline).ok()
    } else {
        None
    };
    let mut pages = Vec::with_capacity(targets.len());
    for target in targets {
        let mut page = json!({"id":target.id, "title":target.title, "url":target.url});
        if windows {
            let info = browser
                .as_mut()
                .and_then(|client| {
                    let now = Instant::now();
                    if target.id.is_empty() || now >= deadline {
                        return None;
                    }
                    // Give later pages a chance if one target stalls. Client::command
                    // correlates by request ID and drops late replies after a timeout.
                    client.set_deadline(deadline.min(now + Duration::from_millis(250)));
                    client
                        .command("Browser.getWindowForTarget", json!({"targetId":target.id}))
                        .ok()
                })
                .unwrap_or(Value::Null);
            let id = info["windowId"]
                .as_i64()
                .filter(|&n| n > 0 && n <= i32::MAX as i64);
            let state = info["bounds"]["windowState"].as_str().filter(|s| {
                id.is_some() && matches!(*s, "normal" | "minimized" | "maximized" | "fullscreen")
            });
            page["cdp_window_id"] = json!(id);
            page["window_state"] = json!(state);
        }
        pages.push(page);
    }
    Ok(json!({"pages":pages}))
}

pub fn run(command: &Command) -> recording::Result<Value> {
    match command {
        Command::Mixed(command) => mixed::run(command),
        Command::Summary { out } => share_summary(out),
        Command::Profiles {
            browser,
            profile_source,
            include_running,
        } => {
            let root = source_root(browser, profile_source)?;
            Ok(aad_browser::launch::profile_listing(
                browser,
                &root,
                *include_running,
            )?)
        }
        Command::Targets { cdp_port, windows } => pages(*cdp_port, *windows),
        Command::Start(args) => {
            if args.out.exists() {
                return Err("recording output must be a new directory".into());
            }
            if args.body_limit > 1024 * 1024 || args.max_bytes < 1024 * 1024 {
                return Err("body limit must be <= 1 MiB; session budget must be >= 1 MiB".into());
            }
            let cancel = Arc::new(AtomicBool::new(false));
            let signal = cancel.clone();
            ctrlc::set_handler(move || signal.store(true, Ordering::SeqCst))?;
            let browser = if let Some(name) = &args.browser {
                let source = if args.existing_profile.is_some() {
                    Some(source_root(name, &args.profile_source)?)
                } else {
                    None
                };
                let profile_id = match (&source, &args.existing_profile) {
                    (Some(root), Some(id)) => {
                        aad_browser::launch::select_profile(root, id.as_deref())
                            .map_err(|e| format!("{e}. List IDs with `aad browser record profiles --browser {name}` using the same profile source."))?
                    }
                    _ => "Default".into(),
                };
                if let Some(root) = &source {
                    eprintln!(
                        "Using existing profile {profile_id} from {} via a working login copy.",
                        root.display()
                    );
                }
                Some(aad_browser::launch::Browser::start(
                    aad_browser::launch::Options {
                        browser: name.clone(),
                        executable: args.browser_executable.clone(),
                        profile_dir: args.profile_dir.clone(),
                        copy_from: source,
                        profile_id,
                        kill_browser: args.kill_browser,
                        headless: args.headless,
                    },
                )?)
            } else {
                None
            };
            let (port, page) = match &browser {
                Some(browser) => {
                    eprintln!("Started browser on port {} with profile {}; it closes when recording ends.", browser.port, browser.profile_dir().display());
                    (browser.port, browser.page.clone())
                }
                None => (
                    args.cdp_port,
                    args.page.clone().ok_or("--page or --browser is required")?,
                ),
            };
            let recorder = aad_control::browser::export::start_recording(
                Options {
                    port,
                    page: page.clone(),
                    out: args.out.clone(),
                    seconds: args.seconds,
                    redact_network: args.redact_network,
                    screenshots: !args.no_screenshots,
                    body_limit: args.body_limit,
                    max_bytes: args.max_bytes,
                    follow_popups: !args.no_follow_popups,
                    checkpoints: true,
                },
                None,
            )?;
            eprintln!("Recording page {} into {}; Ctrl+C or browser-record stop finishes the walkthrough.",page,args.out.display());
            let result = match (&browser, &args.url) {
                (Some(browser), Some(url)) => recorder.run_from_blank(browser, url, &cancel),
                _ => recorder.run(&cancel),
            };
            drop(browser);
            result
        }
        Command::Stop { out } => {
            recording::control(out, "stop", None)?;
            Ok(json!({"stop_requested":true,"out":out}))
        }
        Command::Mark {
            out,
            note,
            wait_name,
            wait_role,
            within_ms,
        } => mark(
            out,
            note.as_deref(),
            wait_name.as_deref(),
            wait_role.as_deref(),
            *within_ms,
        ),
        Command::Export { out } => {
            let recorded = std::fs::read_to_string(out.join("steps.jsonl"))?;
            verify_steps(out, &recorded)?;
            recording::export_text(out, &recorded)?;
            Ok(json!({"exported":true,"out":out.join("walkthrough.md")}))
        }
        Command::Steps {
            out,
            save,
            overwrite,
        } => {
            let recorded = std::fs::read_to_string(out.join("steps.jsonl"))?;
            verify_steps(out, &recorded)?;
            if let Some(name) = save {
                crate::desk::may_save(name, *overwrite)?;
            }
            let batch = aad_control::recording::from_browser_steps(&recorded, &mut 1)?;
            let mut answer = json!({
                "count": batch.steps.len(),
                "steps": batch.steps,
                "skipped": batch.skipped,
            });
            if let Some(name) = save {
                answer["saved"] = crate::desk::save_steps(name, &batch.steps);
            }
            Ok(answer)
        }
    }
}

/// Record a mark. Without `--wait-name` this is a plain note. With it, prove
/// the locator is unique on the recorded page, store a structured checkpoint
/// row in recording order, and only return after the recorder has written it.
fn mark(
    out: &std::path::Path,
    note: Option<&str>,
    wait_name: Option<&str>,
    wait_role: Option<&str>,
    within_ms: Option<u64>,
) -> recording::Result<Value> {
    let Some(wait_name) = wait_name else {
        recording::control(out, "mark", note)?;
        return Ok(json!({"mark_requested":true,"out":out}));
    };
    validate_wait(wait_name, wait_role, note)?;
    let within_ms = within_ms.unwrap_or(DEFAULT_WITHIN_MS);
    let manifest = recording::read_manifest(out)?;
    if manifest["kind"] != "BrowserRecording" || manifest["status"] != "recording" {
        return Err("not an active browser recording".into());
    }
    // Check the capability before connecting: an old recorder or a mixed
    // recording gets a clean refusal and nothing is written.
    if manifest["checkpoints"] != true {
        return Err(Box::new(AutomationError::new(
            "RECORDING.CHECKPOINT_UNSUPPORTED",
            "this recording does not accept wait checkpoints; restart it with a current aad",
        )));
    }
    let port = manifest["options"]["port"]
        .as_u64()
        .and_then(|port| u16::try_from(port).ok())
        .ok_or("recording manifest is missing its browser port")?;
    let page = manifest["options"]["page"]
        .as_str()
        .ok_or("recording manifest is missing its page id")?;
    let locator = Locator {
        role: wait_role.map(str::to_string),
        name: Some(wait_name.to_string()),
        ..Default::default()
    };
    let mark_id = uuid::Uuid::new_v4().to_string();
    let session = Session::new(
        vec![Arc::new(BrowserBackend::new(port)) as Arc<dyn aad_control::Backend>],
        Policy::default(),
    );
    let bound =
        aad_control::recording::bind_checkpoint(&session, page, &locator, CHECKPOINT_BIND_TIMEOUT);
    let mut checkpoint = json!({
        "schema": 1,
        "mark_id": mark_id,
        "note": note,
        "locator": {"name": wait_name},
        "within_ms": within_ms,
    });
    if let Some(role) = wait_role {
        checkpoint["locator"]["role"] = json!(role);
    }
    let failure = match &bound {
        Ok(url) => {
            checkpoint["state"] = json!("bound");
            checkpoint["url"] = json!(url);
            None
        }
        Err(err) => {
            checkpoint["state"] = json!("unbound");
            checkpoint["failure"] = json!({"code": err.code, "message": err.message});
            Some(err.clone())
        }
    };
    recording::checkpoint(out, &checkpoint)?;
    let source_row = await_checkpoint(out, &mark_id)?;
    match failure {
        None => Ok(json!({
            "checkpoint": "bound",
            "mark_id": mark_id,
            "source_row": source_row,
            "out": out,
            "url": checkpoint["url"],
            "locator": checkpoint["locator"],
            "within_ms": within_ms,
        })),
        Some(err) => {
            let mut details = serde_json::Map::new();
            details.insert("mark_id".into(), json!(mark_id));
            details.insert("source_row".into(), json!(source_row));
            details.insert(
                "reason".into(),
                json!({"code": err.code, "message": err.message}),
            );
            Err(Box::new(
                AutomationError::new(
                    "RECORDING.CHECKPOINT_UNBOUND",
                    format!(
                        "the checkpoint could not be bound to a unique element ({}: {}); correct the name or role and mark again before the next action",
                        err.code, err.message
                    ),
                )
                .with_details(details),
            ))
        }
    }
}

/// Content rules for an explicit wait; clap already enforces presence, the
/// role/within-ms dependency, and the 1..=30000 range.
fn validate_wait(name: &str, role: Option<&str>, note: Option<&str>) -> recording::Result<()> {
    if name.trim().is_empty() {
        return Err("--wait-name must not be blank".into());
    }
    if name.len() > 1024 {
        return Err("--wait-name exceeds 1024 bytes".into());
    }
    if name.contains("${{") {
        return Err("--wait-name must not contain template markers".into());
    }
    if let Some(role) = role {
        if role.trim().is_empty() {
            return Err("--wait-role must not be blank".into());
        }
        if role.contains("${{") {
            return Err("--wait-role must not contain template markers".into());
        }
    }
    if note.is_some_and(|note| note.len() > 4096) {
        return Err("note exceeds 4096 bytes".into());
    }
    Ok(())
}

/// Poll the recorder's live evidence stream until the checkpoint row with this
/// mark id appears, then return its source row id.
fn await_checkpoint(out: &std::path::Path, mark_id: &str) -> recording::Result<u64> {
    let path = out.join("evidence/actions.jsonl");
    let deadline = Instant::now() + CHECKPOINT_CONFIRM_TIMEOUT;
    loop {
        if let Ok(text) = std::fs::read_to_string(&path) {
            for line in text.lines() {
                let Ok(row) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                if row["kind"] == "checkpoint" && row["action"]["mark_id"] == mark_id {
                    if let Some(id) = row["id"].as_u64() {
                        return Ok(id);
                    }
                }
            }
        }
        if Instant::now() >= deadline {
            return Err(Box::new(AutomationError::new(
                "RECORDING.CHECKPOINT_UNCONFIRMED",
                "the recorder did not record the checkpoint within 10 seconds; stop the recording and check it with `aad browser record steps`",
            )));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn share_summary(out: &std::path::Path) -> recording::Result<Value> {
    let manifest = recording::read_manifest(out)?;
    if manifest["kind"] != "BrowserRecording" || manifest["version"] != 1 {
        return Err("expected a browser recording manifest".into());
    }
    let status = match manifest["status"].as_str() {
        Some("complete") => "complete",
        Some("incomplete") => "incomplete",
        _ => return Err("finish recording before exporting its summary".into()),
    };
    let count = |key: &str| manifest[key].as_u64().ok_or("missing recording count");
    let steps = count("steps")?;
    let gaps = count("gaps")?;
    let filtered = manifest["filtered_requests"]
        .as_object()
        .ok_or("missing filtered request counts")?
        .values()
        .try_fold(0u64, |sum, item| sum.checked_add(item.as_u64()?))
        .ok_or("invalid filtered request count")?;
    let recorded = std::fs::read_to_string(out.join("steps.jsonl")).unwrap_or_default();
    let integrity = recording::steps_integrity(&recorded, steps);
    let capability = recording::capability_integrity(out)?;
    let evidence_ok = capability
        .as_ref()
        .is_none_or(|capability| capability.consistent && capability.complete);
    let mut summary = json!({"kind":"RecordingSummary","status":status,"steps":steps,"gaps":gaps,
        "needs_review":status=="incomplete" || gaps!=0 || !integrity.consistent() || !evidence_ok,"filtered_requests":filtered});
    if !integrity.consistent() {
        summary["integrity"] = integrity.report();
    }
    if let Some(capability) = capability {
        if !capability.consistent || !capability.complete {
            summary["evidence_integrity"] = capability.report();
        }
    }
    Ok(summary)
}

/// Refuse to rebuild or save from a finished recording whose steps stream no
/// longer matches the manifest, before the caller consumes that stream.
fn verify_steps(out: &std::path::Path, contents: &str) -> recording::Result<()> {
    // A new recording also promises request-attribution evidence. Check it
    // before any derived product is written; legacy directories have no such
    // capability and keep their old path.
    if let Some(capability) = recording::capability_integrity(out)? {
        if !capability.consistent {
            return Err(recording::EvidenceInconsistent(capability).into());
        }
    }
    let Some(expected) = finished_step_count(out)? else {
        return Ok(());
    };
    let integrity = recording::steps_integrity(contents, expected);
    if !integrity.consistent() {
        return Err(recording::StepsInconsistent(integrity).into());
    }
    Ok(())
}

/// The step count of a finished `BrowserRecording` v1, or `None` when this is
/// not one (no manifest, another format, or a recording still in progress).
fn finished_step_count(out: &std::path::Path) -> recording::Result<Option<u64>> {
    if !out.join("manifest.json").exists() {
        return Ok(None);
    }
    let manifest = recording::read_manifest(out)?;
    if manifest["kind"] != "BrowserRecording" || manifest["version"] != 1 {
        return Ok(None);
    }
    if !matches!(manifest["status"].as_str(), Some("complete" | "incomplete")) {
        return Ok(None);
    }
    Ok(Some(
        manifest["steps"]
            .as_u64()
            .ok_or("missing recording count")?,
    ))
}

fn source_root(browser: &str, explicit: &Option<PathBuf>) -> recording::Result<PathBuf> {
    explicit
        .clone()
        .or_else(|| aad_browser::launch::real_user_data(browser))
        .ok_or_else(|| {
            "browser profile source not found; use --profile-source <user-data-dir>".into()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_content_rules_reject_blank_and_template_values() {
        assert!(validate_wait("校验完成", Some("status"), None).is_ok());
        assert!(validate_wait("  ", None, None).is_err());
        assert!(validate_wait("${{x}}", None, None).is_err());
        assert!(validate_wait("x", Some("  "), None).is_err());
        assert!(validate_wait("x", Some("${{y}}"), None).is_err());
        assert!(validate_wait(&"a".repeat(1025), None, None).is_err());
        assert!(validate_wait("x", None, Some(&"n".repeat(4097))).is_err());
    }

    #[test]
    fn a_recorded_checkpoint_is_recognised_by_its_mark_id() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("evidence")).unwrap();
        std::fs::write(
            temp.path().join("evidence/actions.jsonl"),
            "{\"id\":4,\"kind\":\"checkpoint\",\"action\":{\"mark_id\":\"m1\"}}\n",
        )
        .unwrap();
        assert_eq!(await_checkpoint(temp.path(), "m1").unwrap(), 4);
    }
}
