//! Watching a person work and writing down what they did as saved steps.
//!
//! Each native provider that can watch offers `watch`, `collect` and
//! `release`. The Windows driver returns its own recorded steps; the AT-SPI
//! and AX providers return raw interaction events in one shared shape, which
//! [`from_events`] turns into steps:
//!
//! ```json
//! {"kind": "click", "button": "left", "node": {"role": "push_button", "name": "Save"}}
//! {"kind": "wheel", "direction": "down", "node": {...}}
//! {"kind": "key", "keys": ["ctrl", "s"], "node": {...}}
//! {"kind": "text", "node": {"role": "text", "name": "Note", "value": "hello", "protected": false}}
//! {"kind": "toggle", "checked": true, "node": {...}}
//! ```
//!
//! `node` describes the element the way that provider's snapshot does, so a
//! locator built from it finds the same element on replay.
use crate::fields::{Property, ReadField};
use crate::steps::{self, App, Input, Step};
use crate::{error, Expect, Locator, Operation, Request, Session, View};
use aad_core::AutomationError;
use aad_runtime::Provider;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

const WINDOWS: &str = "desktop.windows_uia";
const LINUX: &str = "desktop.linux_atspi";
const MACOS: &str = "desktop.macos_ax";
/// Two clicks on one element closer than this are one double click.
const DOUBLE_CLICK_MS: u64 = 500;
/// A click this soon before a toggle or an edit of the same element was only
/// the way that change was made, not a step of its own.
const CAUSE_MS: u64 = 1_500;
const TIMEOUT: Duration = Duration::from_secs(10);

type Result<T> = std::result::Result<T, AutomationError>;

/// What one collection produced.
#[derive(Debug, Default)]
pub struct Batch {
    pub steps: Vec<Step>,
    /// Raw browser recording row kept for each normalized replay step. This is
    /// the primary row; actions folded into the step are in
    /// [`Batch::source_row_members`].
    pub source_rows: BTreeMap<String, u64>,
    /// Every raw recording row a final step came from, including actions that
    /// were folded into it (the click behind an edit, both clicks of a double
    /// click, a deduplicated form submission).
    pub source_row_members: BTreeMap<String, Vec<u64>>,
    /// Interactions that cannot become a replayable step, with the reason.
    pub skipped: Vec<Value>,
    /// Events the provider had to drop because nobody collected in time.
    pub dropped: u64,
}

impl Batch {
    pub fn to_json(&self) -> Value {
        json!({"steps": self.steps, "skipped": self.skipped, "dropped": self.dropped})
    }
}

fn same(left: &Value, right: &Value) -> bool {
    !left["capture_identity"].is_null()
        && left["capture_identity"] == right["capture_identity"]
        && left["protected"] == right["protected"]
        && left["role"] == right["role"]
        && left["name"] == right["name"]
}

fn locator(node: &Value) -> Locator {
    Locator {
        role: node["role"].as_str().map(str::to_string),
        name: node["name"]
            .as_str()
            .filter(|n| !n.is_empty())
            .map(str::to_string),
        within: node.get("captured_container").cloned(),
        states: node
            .get("file_hidden")
            .map(|hidden| json!({"hidden":hidden})),
        ..Default::default()
    }
}

fn at(event: &Value) -> u64 {
    event["at_ms"].as_u64().unwrap_or(0)
}

/// Raw recording rows already folded into an event. A click can be merged into
/// the edit or toggle it caused, so the final step must remember every row
/// whose requests may belong to it.
fn member_rows(event: &Value) -> Vec<u64> {
    event["member_source_rows"]
        .as_array()
        .map(|rows| rows.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default()
}

fn push_member_row(event: &mut Value, row: u64) {
    let mut rows = member_rows(event);
    if !rows.contains(&row) {
        rows.push(row);
        event["member_source_rows"] = json!(rows);
    }
}

fn append_member_rows(target: &mut Value, extra: &Value) {
    for row in member_rows(extra) {
        push_member_row(target, row);
    }
}

/// Turn raw events, oldest first, into steps for `app`. `next` numbers the
/// step ids and is advanced past every id used.
pub fn from_events(app: &App, events: &[Value], next: &mut usize) -> Batch {
    collect_events(app, events, next, false).0
}

fn collect_events(
    app: &App,
    events: &[Value],
    next: &mut usize,
    defer_final_edit: bool,
) -> (Batch, Option<Value>) {
    let mut batch = Batch::default();
    // Each kept event, and how many clicks or notches it stands for.
    let mut kept: Vec<(Value, u64)> = Vec::new();
    let mut last_node: Option<Value> = None;
    for event in events {
        let mut event = event.clone();
        let kind = event["kind"].as_str().unwrap_or_default().to_string();
        if kind == "focus_boundary" {
            last_node = event["node"].is_object().then(|| event["node"].clone());
            kept.push((event, 0));
            continue;
        }
        // Rows folded into this event by an earlier merge (or by the previous
        // poll, for a deferred edit) stay attached; add this event's own row.
        if let Some(row) = event["source_row"].as_u64() {
            push_member_row(&mut event, row);
        }
        if kind == "key" && event["node"].is_null() {
            match &last_node {
                Some(node) => event["node"] = node.clone(),
                None => {
                    batch.skipped.push(
                        json!({"reason": "按键时不知道焦点在哪个元素上", "summary": event["keys"]}),
                    );
                    continue;
                }
            }
        }
        let node = event["node"].clone();
        if node["role"].as_str().is_none_or(str::is_empty) {
            batch
                .skipped
                .push(json!({"reason": "无法识别操作的元素", "summary": kind}));
            last_node = None;
            kept.push((json!({"kind": "focus_boundary"}), 0));
            continue;
        }
        last_node = Some(node.clone());
        if let Some((previous, count)) = kept.last_mut() {
            let close = at(&event).saturating_sub(at(previous));
            let on_same = same(&previous["node"], &node);
            match (previous["kind"].as_str().unwrap_or_default(), kind.as_str()) {
                // Typing raises an event per keystroke: keep the final text.
                ("text", "text") if on_same && close <= CAUSE_MS => {
                    append_member_rows(&mut event, previous);
                    *previous = event;
                    continue;
                }
                ("click", "click")
                    if on_same
                        && previous["button"] == event["button"]
                        && *count == 1
                        && close <= DOUBLE_CLICK_MS =>
                {
                    append_member_rows(previous, &event);
                    *count = 2;
                    continue;
                }
                ("wheel", "wheel") if on_same && previous["direction"] == event["direction"] => {
                    append_member_rows(previous, &event);
                    *count = (*count + 1).min(30);
                    continue;
                }
                // The click that toggled a box or focused a field is folded
                // into the change it caused.
                ("click", "toggle" | "text")
                    if on_same
                        && *count == 1
                        && previous["button"] == "left"
                        && close <= CAUSE_MS =>
                {
                    // The folded click came first; keep rows in that order.
                    let mut rows = member_rows(previous);
                    for row in member_rows(&event) {
                        if !rows.contains(&row) {
                            rows.push(row);
                        }
                    }
                    kept.pop();
                    if !rows.is_empty() {
                        event["member_source_rows"] = json!(rows);
                    }
                }
                _ => {}
            }
        }
        kept.push((event, 1));
    }
    // Normalize clicks and edits before deciding what to hold for the next
    // poll. A double-click preceding an edit is a separate recorded action.
    let tail = if defer_final_edit
        && kept.last().is_some_and(|(event, _)| {
            event["kind"] == "text" && !event["node"]["capture_identity"].is_null()
        }) {
        kept.pop().map(|(event, _)| event)
    } else {
        None
    };
    for (event, count) in kept {
        if event["kind"] == "focus_boundary" {
            continue;
        }
        let node = &event["node"];
        let id = format!("rec{next}");
        *next += 1;
        let mut input = None;
        let action = match event["kind"].as_str().unwrap_or_default() {
            "canvas_click" if app.provider.as_deref() == Some(BROWSER) => {
                let Some(action) = canvas_action(&event["observed"]) else {
                    batch.skipped.push(json!({"reason":"canvas_object_unresolved","source_row":event["source_row"]}));
                    continue;
                };
                action
            }
            "click" => {
                let mut action = json!({"type": "click"});
                if let Some(button) = event["button"].as_str().filter(|b| *b != "left") {
                    action["button"] = json!(button);
                }
                if count == 2 {
                    action["count"] = json!(2);
                }
                action
            }
            "wheel" => json!({"type": "scroll", "direction": event["direction"], "notches": count}),
            "key" => json!({"type": "key", "keys": event["keys"]}),
            "toggle" => json!({"type": "check", "checked": event["checked"] == true}),
            "save_as" if app.provider.as_deref() == Some(BROWSER) => {
                input = Some(Input {
                    name: format!("{id}_destination"),
                    sensitive: false,
                });
                let mut action = json!({"type":"save_as","trigger":event["trigger"]});
                if event["source"] == "download" {
                    action["source"] = json!("download");
                }
                action
            }
            "upload" if app.provider.as_deref() == Some(BROWSER) => {
                input = Some(Input {
                    name: format!("{id}_files"),
                    sensitive: false,
                });
                json!({"type":"upload"})
            }
            "text" if node["protected"] == true => {
                input = Some(Input {
                    name: format!("{id}_text"),
                    sensitive: true,
                });
                json!({"type": "fill"})
            }
            "text" => json!({"type": "fill", "value": node["value"].as_str().unwrap_or_default()}),
            other => {
                batch
                    .skipped
                    .push(json!({"reason": format!("不认识的事件 {other:?}")}));
                continue;
            }
        };
        let step = Step {
            read: None,
            expect: None,
            within_ms: None,
            id,
            app: app.clone(),
            locator: locator(node),
            action: Some(action),
            to: None,
            check: None,
            input,
            note: None,
            request_wait_candidates: Vec::new(),
        };
        match step.validate() {
            Ok(()) => {
                if let Some(row) = event["source_row"].as_u64() {
                    batch.source_rows.insert(step.id.clone(), row);
                }
                let rows = member_rows(&event);
                if !rows.is_empty() {
                    batch.source_row_members.insert(step.id.clone(), rows);
                }
                batch.steps.push(step);
            }
            Err(problem) => batch
                .skipped
                .push(json!({"reason": problem.message, "summary": event["kind"]})),
        }
    }
    (batch, tail)
}

const BROWSER: &str = "browser.cdp";

pub(crate) fn valid_view_hint(hint: &Value) -> bool {
    hint.as_object().is_some_and(|fields| fields.len() == 2)
        && ["fx", "fy"].iter().all(|key| {
            hint[key]
                .as_f64()
                .is_some_and(|fraction| (0.0..=1.0).contains(&fraction))
        })
}

fn canvas_action(action: &Value) -> Option<Value> {
    if action["kind"] != "canvas_click"
        || action["trusted"] != true
        || action["tag"] != "canvas"
        || action["dom_event"] != "click"
    {
        return None;
    }
    let evidence = &action["canvas"];
    let fields = evidence["query"].as_object()?;
    if fields.is_empty()
        || fields.iter().any(|(key, value)| {
            if key == "view_hint" {
                return !valid_view_hint(value);
            }
            value
                .as_str()
                .is_none_or(|s| s.trim().is_empty() || s.len() > 1024 || s.contains("${{"))
        })
    {
        return None;
    }
    let valid = match evidence["source"].as_str()? {
        "editor" => {
            fields.len() == 1
                && fields.get("id").and_then(Value::as_str).is_some_and(|id| {
                    id.len() <= 64
                        && id.bytes().enumerate().all(|(index, byte)| {
                            byte.is_ascii_alphanumeric()
                                || byte == b'_'
                                || index != 0 && b".:-".contains(&byte)
                        })
                })
        }
        "flowchart" => {
            fields.keys().all(|key| {
                matches!(
                    key.as_str(),
                    "label" | "kind" | "after" | "before" | "view_hint"
                )
            }) && (fields.contains_key("label") || fields.contains_key("kind"))
        }
        _ => false,
    };
    valid.then(
        || json!({"type":"click_object","query":fields,"options":{"source":evidence["source"]}}),
    )
}

/// The page a recorded browser action happened on, as a step names it: the
/// address up to its path, so a query or fragment that changes per visit
/// does not keep the step from finding its page.
fn page_of(url: &str) -> Option<String> {
    let cut = url.find(['?', '#']).unwrap_or(url.len());
    let page = &url[..cut];
    (page.starts_with("http://") || page.starts_with("https://")).then(|| page.to_string())
}

/// Prove that a checkpoint's locator resolves to exactly one element on the
/// main document of the recorded page, and that replay can select that page by
/// its address alone. Returns the page address without query or fragment.
///
/// The observation and the replay selection reuse the step runtime's own
/// rules, so a checkpoint that binds here is one a saved step can find again.
pub fn bind_checkpoint(
    session: &Session,
    page_id: &str,
    locator: &Locator,
    timeout: Duration,
) -> Result<String> {
    let deadline = Instant::now() + timeout;
    let listed = execute(
        session,
        Operation::Targets {
            provider: Some(BROWSER.into()),
        },
        deadline,
    )?;
    if let Some(failure) = listed["unavailable"].get(BROWSER) {
        return Err(error(
            failure["code"].as_str().unwrap_or("BROWSER.CDP_ERROR"),
            failure["message"]
                .as_str()
                .unwrap_or("Chromium discovery failed"),
        ));
    }
    let resources: Vec<Value> = listed["resources"].as_array().cloned().unwrap_or_default();
    let bound = select_bound_page(&resources, page_id)?;
    let resource_id = bound.resource_id.as_str();
    let observation = execute(
        session,
        Operation::Observe {
            resource_id: resource_id.into(),
            max_nodes: crate::MAX_NODES,
            view: View::default(),
        },
        deadline,
    )?;
    if observation["truncated"] == true {
        return Err(error(
            "CONTROL.OBSERVATION_TRUNCATED",
            "the page's observation was truncated; reduce its size before marking",
        ));
    }
    let found = execute(
        session,
        Operation::Find {
            observation_id: observation["observation_id"]
                .as_str()
                .unwrap_or_default()
                .into(),
            locator: Box::new(locator.clone()),
            expect: Expect::Optional,
        },
        deadline,
    )?;
    if found["found"] != true {
        return Err(error(
            "CONTROL.NOT_FOUND",
            "no element matched the checkpoint on the recorded page's main document; check the name and role, and note that iframes are not searched",
        )
        .with_detail(
            "locator",
            json!({"role": locator.role, "name": locator.name}),
        ));
    }
    Ok(bound.page)
}

#[derive(Debug)]
struct BoundPage {
    resource_id: String,
    page: String,
}

/// Pick the recorded page out of a `targets` listing and prove that replay can
/// select it by address alone. Everything here is decided from the listing, so
/// it is testable without a browser.
fn select_bound_page(resources: &[Value], page_id: &str) -> Result<BoundPage> {
    let target = resources
        .iter()
        .find(|resource| {
            resource["metadata"]["page_id"].as_str() == Some(page_id)
                && resource["metadata"]["main_frame"] == true
        })
        .ok_or_else(|| {
            error(
                "STEP.APP_NOT_FOUND",
                format!("the recorded page {page_id} is not open; select it again before marking"),
            )
        })?;
    if let Some(access) = target["metadata"]["access_error"].as_object() {
        return Err(error(
            access
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("BROWSER.ACCESS_DENIED"),
            access
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("the recorded page is not accessible"),
        ));
    }
    if target["metadata"]["responsive"] == false {
        return Err(error(
            "BROWSER.PAGE_UNRESPONSIVE",
            "the recorded page did not answer; reopen it and mark again",
        ));
    }
    let url = target["metadata"]["url"].as_str().unwrap_or_default();
    let Some(page) = page_of(url).filter(|page| !page.contains("${{")) else {
        return Err(error(
            "RECORDING.CHECKPOINT_INVALID",
            format!("page address {url:?} cannot be replayed; only http(s) addresses without ${{{{ are supported"),
        ));
    };
    // The checkpoint is bound to this page only if replay, which selects a
    // page by address, can pick this same page out on its own.
    let app = App {
        provider: Some(BROWSER.into()),
        url: Some(page.clone()),
        ..Default::default()
    };
    let found: Vec<&Value> = resources
        .iter()
        .filter(|r| steps::matches(&app, r))
        .collect();
    let selected = steps::closest(&app, found);
    let resource_id = target["resource_id"].as_str().unwrap_or_default();
    match selected.as_slice() {
        [only] if only["resource_id"].as_str() == Some(resource_id) => Ok(BoundPage {
            resource_id: resource_id.into(),
            page,
        }),
        several => Err(error(
            "STEP.APP_AMBIGUOUS",
            format!(
                "{} pages match the checkpoint's address; replay cannot select the recorded page",
                several.len()
            ),
        )
        .with_detail(
            "candidates",
            json!(several
                .iter()
                .take(10)
                .map(|r| json!({"name": r["name"], "url": r["metadata"]["url"]}))
                .collect::<Vec<_>>()),
        )),
    }
}

fn execute(session: &Session, operation: Operation, deadline: Instant) -> Result<Value> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(error(
            "CONTROL.TIMEOUT",
            "binding the checkpoint ran out of time",
        ));
    }
    let mut request = Request::new(Some(session.id().into()), operation);
    request.timeout_ms = (remaining.as_millis() as u64).clamp(1, crate::MAX_TIMEOUT_MS);
    let response = session.execute(&request);
    match response.data {
        Some(data) => Ok(data),
        None => {
            let failure = response.error.unwrap_or_default();
            let mut error = error(
                failure["code"].as_str().unwrap_or("CONTROL.FAILED"),
                failure["message"]
                    .as_str()
                    .unwrap_or("the session refused the request"),
            );
            if let Some(details) = failure["details"].as_object() {
                error = error.with_details(details.clone());
            }
            Err(error)
        }
    }
}

/// Steps for a browser recording's `steps.jsonl` (aad-browser's recorder), oldest
/// first. Each action names its element by `control`, the role and name the
/// control session finds it by; actions recorded without one (older
/// recordings) are skipped. A form submission is skipped as well: the click
/// or Enter that caused it is already a step.
pub fn from_browser_steps(steps_jsonl: &str, next: &mut usize) -> Result<Batch> {
    let mut batch = Batch::default();
    // Consecutive actions on one page replay against that page.
    let mut runs: Vec<(App, Vec<Value>)> = Vec::new();
    // Unbound declarations that a later bound mark may still supersede.
    let mut pending: Vec<(u64, Value)> = Vec::new();
    // Checkpoint problems that make the whole conversion fail.
    let mut problems: Vec<Value> = Vec::new();
    // Per-row network summaries, so a final replay step can offer the requests
    // its source action triggered as wait candidates.
    let mut row_network: BTreeMap<u64, Vec<Value>> = BTreeMap::new();
    for line in steps_jsonl.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(step) = serde_json::from_str::<Value>(line) else {
            batch.skipped.push(json!({"reason": "无法读取的记录行"}));
            continue;
        };
        if let (Some(row), Some(network)) = (step["id"].as_u64(), step["network"].as_array()) {
            if !network.is_empty() {
                row_network.insert(row, network.clone());
            }
        }
        if step["kind"] == "file_chooser_pending" {
            batch
                .skipped
                .push(json!({"reason":"file_chooser_outcome_unobserved"}));
        }
        if step["kind"] == "file_chooser_without_dom_input" {
            batch
                .skipped
                .push(json!({"reason":"file_chooser_without_dom_input"}));
        }
        if matches!(
            step["kind"].as_str(),
            Some("save_picker_pending" | "save_picker_finished")
        ) && step["action"]["trigger_id"].is_null()
        {
            batch
                .skipped
                .push(json!({"reason":"save_picker_trigger_unobserved"}));
        }
        if step["kind"] == "checkpoint" {
            // A checkpoint ends the current action run: replay must not merge
            // actions across a wait it never saw.
            flush_runs(&mut runs, &mut batch, next);
            match checkpoint_wait(&step) {
                Ok(CheckpointOutcome::Bound { source_row, step }) => {
                    for (row, _) in pending.drain(..) {
                        batch.skipped.push(json!({
                            "reason": "checkpoint_superseded", "source_row": row, "noop": true
                        }));
                    }
                    batch.source_rows.insert(step.id.clone(), source_row);
                    batch.steps.push(*step);
                }
                Ok(CheckpointOutcome::Unbound {
                    source_row,
                    failure,
                }) => {
                    pending.push((source_row, failure));
                }
                Err(reason) => problems.push(json!({"source_row": step["id"], "reason": reason})),
            }
            continue;
        }
        if step["kind"] != "action" {
            continue;
        }
        // An action taken while a declared wait was still unbound can never be
        // replayed with that condition in place; a later mark cannot fix it.
        for (row, failure) in pending.drain(..) {
            problems.push(json!({
                "source_row": row, "reason": "checkpoint_unbound_before_action", "failure": failure
            }));
        }
        let action = &step["action"];
        let kind = action["kind"].as_str().unwrap_or_default();
        if matches!(kind, "file_activation" | "file_trigger") {
            runs.push((App::default(), Vec::new()));
            continue;
        }
        let file_reason = match kind {
            "save_pending" => Some("save_picker_outcome_unobserved"),
            "save_cancel" => Some("save_picker_cancelled"),
            "save_failed" => Some("save_picker_selection_unconfirmed"),
            "download_canceled" => Some("download_canceled_or_interrupted"),
            "save_as"
                if action["trusted"] != true
                    || !matches!(action["trigger"].as_str(), Some("click" | "enter")) =>
            {
                Some("save_picker_trigger_unobserved")
            }
            "file_cancel"
                if !(action["trusted"] == true
                    && action["dom_event"] == "cancel"
                    && action["type"] == "file"
                    && action["tag"] == "input") =>
            {
                Some("unverified_file_selection")
            }
            "file_cancel" => Some("file_selection_cancelled_or_unchanged"),
            "file_empty" => Some("file_selection_cleared"),
            "file_directory" => Some("directory_upload_unsupported"),
            "file_trigger_uncertain" => Some("custom_file_chooser_trigger_unresolved"),
            "file_target_unobserved" => Some("file_input_locator_unobserved"),
            "upload"
                if !(action["tag"] == "input"
                    && action["type"] == "file"
                    && action["trusted"] == true
                    && action["dom_event"] == "input"
                    && action["hidden"].is_boolean()) =>
            {
                Some("unverified_file_selection")
            }
            "upload" => None,
            _ if action["type"] == "file" => Some("file_selection_outcome_unknown"),
            _ => None,
        };
        if let Some(reason) = file_reason {
            let mut skipped = json!({"reason":reason});
            if matches!(
                reason,
                "file_selection_cancelled_or_unchanged" | "save_picker_cancelled"
            ) {
                skipped["noop"] = json!(true);
            }
            batch.skipped.push(skipped);
            runs.push((App::default(), Vec::new()));
            continue;
        }
        if kind == "submit" {
            // The click or Enter that submitted the form is already a step.
            // Keep the submit row attached to it, so requests recorded against
            // the submission still become candidates for that step.
            if let Some((_, events)) = runs.last_mut() {
                if let Some(event) = events.last_mut() {
                    let same_document = action["document_id"].as_str().is_some_and(|document| {
                        event["node"]["capture_identity"][0].as_str() == Some(document)
                    });
                    if same_document
                        && matches!(
                            event["kind"].as_str(),
                            Some("click" | "canvas_click" | "key")
                        )
                    {
                        if let Some(row) = step["id"].as_u64() {
                            push_member_row(event, row);
                        }
                    }
                }
            }
            continue;
        }
        let control = &action["control"];
        if control["role"].as_str().is_none_or(str::is_empty) {
            batch.skipped.push(json!({
                "reason": "记录里没有控制会话的定位（旧版录制）",
                "summary": format!("{kind} {}", action["label"].as_str().unwrap_or_default()),
            }));
            continue;
        }
        let Some(page) = action["url"].as_str().and_then(page_of) else {
            batch
                .skipped
                .push(json!({"reason": "不在网页上的操作", "summary": kind}));
            continue;
        };
        let mut node = json!({"role": control["role"], "name": control["name"],"protected":action["protected"] == true});
        if let (Some(role), Some(name)) = (
            control["within"]["role"].as_str(),
            control["within"]["name"].as_str(),
        ) {
            if !role.is_empty() && !name.is_empty() {
                node["captured_container"] = json!({"role":role,"name":name});
            }
        }
        if let (Some(doc), Some(id)) = (action["document_id"].as_str(), action["node_id"].as_str())
        {
            node["capture_identity"] = json!([doc, id]);
        }
        if kind == "input" && action["truncated"] == true {
            batch
                .skipped
                .push(json!({"reason":"输入内容未完整录下，请手工补齐","summary":"input"}));
            runs.push((App::default(), Vec::new()));
            continue;
        }
        let at_ms = action["at_ms"].clone();
        let mut event = match kind {
            "canvas_click" | "click" if kind == "canvas_click" || action["tag"] == "canvas" => {
                if node.to_string().contains("${{") || page.contains("${{") {
                    batch
                        .skipped
                        .push(json!({"reason":"canvas_object_unresolved","source_row":step["id"]}));
                    runs.push((App::default(), Vec::new()));
                    continue;
                }
                json!({"kind":"canvas_click","observed":action,"node":node,"at_ms":at_ms})
            }
            "save_as" => {
                json!({"kind":"save_as","trigger":action["trigger"],"source":action["source"],"node":node,"at_ms":at_ms})
            }
            "upload" => {
                node["file_hidden"] = action["hidden"].clone();
                json!({"kind":"upload","node":node,"at_ms":at_ms})
            }
            "click" => json!({"kind": "click", "button": "left", "node": node, "at_ms": at_ms}),
            "enter" => json!({"kind": "key", "keys": ["enter"], "node": node, "at_ms": at_ms}),
            "input" if matches!(action["type"].as_str(), Some("checkbox" | "radio")) => json!({
                "kind": "toggle", "checked": action["checked"] == true, "node": node, "at_ms": at_ms,
            }),
            "input" => {
                node["value"] = action["value"].clone();
                node["protected"] = json!(action["protected"] == true);
                json!({"kind": "text", "node": node, "at_ms": at_ms})
            }
            other => {
                batch
                    .skipped
                    .push(json!({"reason": format!("不认识的浏览器操作 {other:?}")}));
                continue;
            }
        };
        event["source_row"] = step["id"].clone();
        // Seed the member rows now so a later deduplicated submit row can
        // attach to this action in chronological order.
        if let Some(row) = step["id"].as_u64() {
            push_member_row(&mut event, row);
        }
        let app = App {
            provider: Some(BROWSER.into()),
            url: Some(page),
            ..Default::default()
        };
        match runs.last_mut() {
            Some((last, events)) if *last == app => events.push(event),
            _ => runs.push((app, vec![event])),
        }
    }
    flush_runs(&mut runs, &mut batch, next);
    // Attach request-wait suggestions to the final replay steps, after action
    // merging, so a candidate follows the step a person will actually replay.
    // A merged step reads the network of every row folded into it, not just its
    // primary row.
    for step in &mut batch.steps {
        let rows = batch
            .source_row_members
            .get(&step.id)
            .cloned()
            .or_else(|| {
                batch
                    .source_rows
                    .get(&step.id)
                    .copied()
                    .map(|row| vec![row])
            })
            .unwrap_or_default();
        if rows.is_empty() {
            continue;
        }
        step.request_wait_candidates = request_wait_candidates(&step.id, &rows, &row_network);
    }
    // A declaration still unbound when the recording ends blocks conversion.
    for (row, failure) in pending.drain(..) {
        problems
            .push(json!({"source_row": row, "reason": "checkpoint_unbound", "failure": failure}));
    }
    if !problems.is_empty() {
        let mut failure = error(
            "RECORDING.CHECKPOINT_INVALID",
            "the recording has a wait checkpoint that cannot become a replay step",
        );
        failure
            .details
            .insert("checkpoints".into(), Value::Array(problems));
        return Err(failure);
    }
    Ok(batch)
}

const WAIT_CANDIDATE_LIMIT: usize = 8;
const WAIT_CANDIDATE_TIMEOUT_MS: u64 = 5_000;

/// Structured suggestions for a request to wait for after `step_id`, derived
/// from the requests the recording attributed to every action folded into that
/// step. They are advice only: replay keeps its current behaviour unless a
/// person edits a workflow to consume one.
fn request_wait_candidates(
    step_id: &str,
    rows: &[u64],
    row_network: &BTreeMap<u64, Vec<Value>>,
) -> Vec<Value> {
    let mut candidates: Vec<Value> = Vec::new();
    // A request summarized by more than one source row stays one candidate;
    // remember every row that contributed it.
    let mut by_ref: BTreeMap<String, usize> = BTreeMap::new();
    for row in rows {
        let Some(network) = row_network.get(row) else {
            continue;
        };
        for entry in network {
            let Some(reference) = entry["ref"].as_str() else {
                continue;
            };
            if let Some(&index) = by_ref.get(reference) {
                if let Some(list) = candidates[index]["source_rows"].as_array_mut() {
                    let value = json!(row);
                    if !list.contains(&value) {
                        list.push(value);
                    }
                }
                continue;
            }
            if entry["attribution"]["state"] != "assigned"
                || entry["attribution"]["confidence"] != "medium"
            {
                continue;
            }
            if entry["lifecycle"] != "finished" {
                continue;
            }
            if !matches!(entry["type"].as_str(), Some("XHR" | "Fetch")) {
                continue;
            }
            let Some(method) = entry["method"].as_str().filter(|m| !m.is_empty()) else {
                continue;
            };
            let Some(url) = entry["url"].as_str().filter(|u| !u.is_empty()) else {
                continue;
            };
            let mut blockers = Vec::new();
            if matches!(entry["polling"].as_str(), Some("yes" | "suspected")) {
                blockers.push(json!("polling_requires_page_checkpoint"));
            }
            let reasons = entry["attribution"]["reasons"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            by_ref.insert(reference.to_string(), candidates.len());
            candidates.push(json!({
                "schema": 1,
                "id": format!("wait-{step_id}-{reference}"),
                "source_rows": [row],
                "request_refs": [reference],
                "after_step_id": step_id,
                "state": "candidate",
                "confidence": "medium",
                "reasons": reasons,
                "match": {"method": method, "url": url, "url_mode": "exact"},
                "completion": "loadingFinished",
                "on_loading_failed": "fail",
                "timeout_ms": WAIT_CANDIDATE_TIMEOUT_MS,
                "scope": "new_requests_after_action",
                "invalidated_by": ["navigation", "detach", "authorization_change"],
                "business_completion": false,
                "blockers": blockers,
            }));
        }
    }
    candidates.truncate(WAIT_CANDIDATE_LIMIT);
    candidates
}

/// Turn the accumulated action events into steps and append them, advancing
/// `next` past every action id used.
fn flush_runs(runs: &mut Vec<(App, Vec<Value>)>, batch: &mut Batch, next: &mut usize) {
    for (app, events) in runs.drain(..) {
        let part = from_events(&app, &events, next);
        batch.steps.extend(part.steps);
        batch.source_rows.extend(part.source_rows);
        batch.source_row_members.extend(part.source_row_members);
        batch.skipped.extend(part.skipped);
    }
}

enum CheckpointOutcome {
    Bound { source_row: u64, step: Box<Step> },
    Unbound { source_row: u64, failure: Value },
}

/// Validate one recorded checkpoint row and, if it is bound, build the
/// read+expect+within_ms step that replays it. Unbound rows are reported so
/// the caller can decide whether a later mark supersedes them.
fn checkpoint_wait(step: &Value) -> std::result::Result<CheckpointOutcome, String> {
    let action = &step["action"];
    let source_row = step["id"].as_u64().unwrap_or(0);
    if action["schema"].as_u64() != Some(1) {
        return Err("unsupported checkpoint schema".into());
    }
    let name = action["locator"]["name"]
        .as_str()
        .filter(|name| !name.trim().is_empty())
        .ok_or("checkpoint has no element name")?;
    if name.len() > 1024 {
        return Err("checkpoint element name exceeds 1024 bytes".into());
    }
    if name.contains("${{") {
        return Err("checkpoint element name contains template markers".into());
    }
    // A missing role keeps the locator optional; a present role must be a
    // usable string. A wrong type must not silently fall back to name-only,
    // which would replay a weaker condition than the operator declared.
    let role = match action["locator"].get("role") {
        None => None,
        Some(Value::String(role)) => {
            if role.trim().is_empty() {
                return Err("checkpoint element role is blank".into());
            }
            if role.contains("${{") {
                return Err("checkpoint element role contains template markers".into());
            }
            Some(role.clone())
        }
        Some(_) => return Err("checkpoint element role must be a string".into()),
    };
    let within = action["within_ms"]
        .as_u64()
        .filter(|ms| (1..=30_000).contains(ms))
        .ok_or("checkpoint wait budget must be 1..30000 ms")?;
    match action["state"].as_str() {
        Some("bound") => {
            let url = action["url"].as_str().unwrap_or_default();
            let page = page_of(url)
                .filter(|page| !page.contains("${{"))
                .ok_or("checkpoint page address cannot be replayed")?;
            let alias = format!("wait{source_row}_present");
            let mut expect = BTreeMap::new();
            expect.insert(alias.clone(), Value::Bool(true));
            let step = Step {
                id: format!("wait{source_row}"),
                app: App {
                    provider: Some(BROWSER.into()),
                    url: Some(page),
                    ..Default::default()
                },
                locator: Locator::default(),
                read: Some(vec![ReadField {
                    alias,
                    locator: Locator {
                        role,
                        name: Some(name.to_string()),
                        ..Default::default()
                    },
                    property: Property::Present,
                }]),
                expect: Some(expect),
                within_ms: Some(within),
                action: None,
                to: None,
                check: None,
                input: None,
                note: action["note"]
                    .as_str()
                    .filter(|note| !note.is_empty())
                    .map(str::to_string),
                request_wait_candidates: Vec::new(),
            };
            Ok(CheckpointOutcome::Bound {
                source_row,
                step: Box::new(step),
            })
        }
        Some("unbound") => {
            let code = action["failure"]["code"]
                .as_str()
                .filter(|code| !code.trim().is_empty())
                .ok_or("unbound checkpoint has no failure code")?;
            let message = action["failure"]["message"].as_str().unwrap_or_default();
            Ok(CheckpointOutcome::Unbound {
                source_row,
                failure: json!({"code": code, "message": message}),
            })
        }
        _ => Err("checkpoint state must be bound or unbound".into()),
    }
}

/// A recording in progress on one window or application.
pub struct Recording {
    provider: Arc<dyn Provider>,
    name: String,
    capture: String,
    app: App,
    next: usize,
    tail: Option<Value>,
}

fn across_polls(
    tail: &mut Option<Value>,
    mut events: Vec<Value>,
    gap: bool,
    finish: bool,
    app: &App,
    next: &mut usize,
) -> Batch {
    let mut batch = Batch::default();
    if let Some(previous) = tail.take() {
        if gap {
            batch = from_events(app, &[previous], next);
        } else {
            events.insert(0, previous);
        }
    }
    let (rest, pending) = collect_events(app, &events, next, !finish);
    *tail = pending;
    batch.steps.extend(rest.steps);
    batch.skipped.extend(rest.skipped);
    batch
}

/// Whether the provider behind `resource` can watch a person work.
pub fn supported(session: &Session, resource: &Value) -> bool {
    provider(session, resource).is_some()
}

fn provider(session: &Session, resource: &Value) -> Option<Arc<dyn Provider>> {
    let name = resource["provider"].as_str()?;
    session
        .providers()
        .iter()
        .find(|p| p.manifest().name == name && p.manifest().actions.contains_key("watch"))
        .cloned()
}

impl Recording {
    /// Start watching `resource`, a target as the session listed it.
    pub fn start(session: &Session, resource: &Value, app: App, next: usize) -> Result<Self> {
        let provider = provider(session, resource).ok_or_else(|| {
            error(
                "RECORDING.UNSUPPORTED",
                "this window's provider cannot record what a person does",
            )
        })?;
        let name = provider.manifest().name.clone();
        let metadata = &resource["metadata"];
        let args = match name.as_str() {
            WINDOWS => json!({"window_id": metadata["window_id"]}),
            LINUX => json!({"application": {"bus_name": metadata["bus_name"]}}),
            MACOS => json!({"app": {"process_id": metadata["process_id"]}}),
            other => {
                return Err(error(
                    "RECORDING.UNSUPPORTED",
                    format!("{other} cannot record"),
                ))
            }
        };
        let started = provider.invoke(&format!("{name}.watch@1"), args, Some(TIMEOUT))?;
        let capture = started["capture_id"]
            .as_str()
            .ok_or_else(|| {
                error(
                    "RECORDING.BAD_PROVIDER_OUTPUT",
                    "watch returned no capture id",
                )
            })?
            .to_string();
        Ok(Self {
            provider,
            name,
            capture,
            app,
            next,
            tail: None,
        })
    }

    /// The steps recorded since the last collection.
    pub fn collect(&mut self) -> Result<Batch> {
        self.collect_inner(false)
    }

    fn collect_inner(&mut self, finish: bool) -> Result<Batch> {
        let raw = self.provider.invoke(
            &format!("{}.collect@1", self.name),
            json!({"capture_id": self.capture}),
            Some(TIMEOUT),
        )?;
        let dropped = raw["dropped"].as_u64().unwrap_or(0);
        let mut batch = if self.name == WINDOWS {
            let mut batch = Batch::default();
            for captured in raw["steps"].as_array().cloned().unwrap_or_default() {
                let id = format!("rec{}", self.next);
                self.next += 1;
                match steps::from_windows_capture(&id, &self.app, &captured) {
                    Ok(step) => batch.steps.push(step),
                    Err(reason) => batch
                        .skipped
                        .push(json!({"reason": reason, "summary": captured["summary"]})),
                }
            }
            batch
        } else {
            let events = raw["events"].as_array().cloned().unwrap_or_default();
            let idle = events.is_empty();
            across_polls(
                &mut self.tail,
                events,
                dropped != 0,
                finish || idle,
                &self.app,
                &mut self.next,
            )
        };
        batch.dropped = dropped;
        Ok(batch)
    }

    /// Collect what is left and stop watching.
    pub fn stop(mut self) -> Result<Batch> {
        let last = self.collect_inner(true);
        let released = self.provider.invoke(
            &format!("{}.release@1", self.name),
            json!({"capture_id": self.capture}),
            Some(TIMEOUT),
        );
        let batch = last?;
        released?;
        Ok(batch)
    }

    /// The id the next recorded step will get.
    pub fn next_id(&self) -> usize {
        self.next
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view_hint_only_accompanies_a_semantic_pixel_selector() {
        let action = |source: &str, query: Value| {
            canvas_action(
                &json!({"kind":"canvas_click","trusted":true,"tag":"canvas","dom_event":"click",
                "canvas":{"source":source,"query":query}}),
            )
        };
        let hint = json!({"fx":0.25,"fy":0.75});
        let query = json!({"label":"Ready","view_hint":hint});
        assert_eq!(action("flowchart", query.clone()).unwrap()["query"], query);
        assert!(action("editor", json!({"id":"ready","view_hint":hint})).is_none());
        assert!(action("flowchart", json!({"view_hint":hint})).is_none());
        for invalid in [
            Value::Null,
            json!({"fx":0.5}),
            json!({"fx":"0.5","fy":0.75}),
            json!({"fx":-0.1,"fy":0.75}),
            json!({"fx":0.5,"fy":1.01}),
            json!({"fx":0.5,"fy":0.75,"extra":"not evidence"}),
        ] {
            assert!(action("flowchart", json!({"kind":"rectangle","view_hint":invalid})).is_none());
        }
    }

    fn resource(id: &str, page_id: &str, url: &str) -> Value {
        json!({"resource_id":id,"provider":"browser.cdp","name":"page",
            "metadata":{"page_id":page_id,"frame_id":format!("{page_id}-root"),
                "main_frame":true,"url":url}})
    }

    #[test]
    fn a_checkpoint_binds_the_one_page_replay_can_select_by_address() {
        let resources = [resource(
            "r1",
            "page-a",
            "https://example.test/checkout?step=2",
        )];
        let bound = select_bound_page(&resources, "page-a").unwrap();
        assert_eq!(bound.resource_id, "r1");
        assert_eq!(bound.page, "https://example.test/checkout");
    }

    #[test]
    fn a_closed_or_missing_page_does_not_bind() {
        let resources = [resource("r1", "page-a", "https://example.test/checkout")];
        let failure = select_bound_page(&resources, "page-b").unwrap_err();
        assert_eq!(failure.code, "STEP.APP_NOT_FOUND");
    }

    #[test]
    fn two_pages_on_one_address_are_ambiguous_for_replay() {
        let resources = [
            resource("r1", "page-a", "https://example.test/checkout"),
            resource("r2", "page-b", "https://example.test/checkout?cart=1"),
        ];
        let failure = select_bound_page(&resources, "page-a").unwrap_err();
        assert_eq!(failure.code, "STEP.APP_AMBIGUOUS");
        assert_eq!(failure.details["candidates"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn a_sibling_address_sharing_the_prefix_is_not_mistaken_for_the_page() {
        // Replay matches addresses by prefix, so /a also lists /ab; the exact
        // page still wins and the checkpoint binds.
        let resources = [
            resource("r1", "page-a", "https://example.test/a"),
            resource("r2", "page-b", "https://example.test/ab"),
        ];
        let bound = select_bound_page(&resources, "page-a").unwrap();
        assert_eq!(bound.resource_id, "r1");
    }

    #[test]
    fn an_address_that_cannot_be_replayed_does_not_bind() {
        let resources = [resource("r1", "page-a", "about:blank")];
        let failure = select_bound_page(&resources, "page-a").unwrap_err();
        assert_eq!(failure.code, "RECORDING.CHECKPOINT_INVALID");
    }

    #[test]
    fn a_page_replay_cannot_access_does_not_bind() {
        let mut denied = resource("r1", "page-a", "https://example.test/checkout");
        denied["metadata"]["access_error"] =
            json!({"code":"BROWSER.ACCESS_DENIED","message":"blocked"});
        let failure = select_bound_page(&[denied], "page-a").unwrap_err();
        assert_eq!(failure.code, "BROWSER.ACCESS_DENIED");
        let mut unresponsive = resource("r2", "page-b", "https://example.test/checkout");
        unresponsive["metadata"]["responsive"] = json!(false);
        let failure = select_bound_page(&[unresponsive], "page-b").unwrap_err();
        assert_eq!(failure.code, "BROWSER.PAGE_UNRESPONSIVE");
    }

    #[test]
    fn normalized_browser_steps_keep_their_actual_evidence_rows() {
        let row = |id, kind, value| {
            json!({"id":id,"kind":"action","action":{
                "kind":kind,"value":value,"control":{"role":"textbox","name":"Order"},
                "url":"https://example.test/new","document_id":"main","node_id":"5","at_ms":id
            }})
            .to_string()
        };
        let rows = [
            row(4, "click", ""),
            row(7, "input", "a"),
            row(9, "input", "ab"),
            row(18, "enter", ""),
        ]
        .join("\n");
        let batch = from_browser_steps(&rows, &mut 1).unwrap();
        assert_eq!(batch.steps.len(), 2);
        assert_eq!(batch.source_rows["rec1"], 9);
        assert_eq!(batch.source_rows["rec2"], 18);
    }

    #[test]
    fn an_assigned_finished_request_becomes_a_wait_candidate_on_its_step() {
        let network = [
            json!({"ref":"req-1","method":"POST","url":"https://example.test/api/order","type":"XHR",
                "status":201,"count":1,"body_status":"ok","lifecycle":"finished","polling":"no",
                "attribution":{"state":"assigned","confidence":"medium","reasons":["same_document","script_stack"]}}),
            json!({"ref":"req-2","method":"GET","url":"https://example.test/background","type":"XHR",
                "status":200,"count":1,"body_status":"ok","lifecycle":"finished","polling":"no",
                "attribution":{"state":"unassigned","confidence":"none","reasons":["outside_window"]}}),
            json!({"ref":"req-3","method":"GET","url":"https://example.test/api/status","type":"Fetch",
                "status":200,"count":5,"body_status":"ok","lifecycle":"finished","polling":"yes",
                "attribution":{"state":"assigned","confidence":"medium","reasons":["related_root"]}}),
        ];
        let row = json!({"id":4,"kind":"action","network":network,"action":{
            "kind":"click","control":{"role":"button","name":"Pay"},
            "url":"https://example.test/checkout","document_id":"main","node_id":"5","at_ms":4
        }});
        let batch = from_browser_steps(&row.to_string(), &mut 1).unwrap();
        assert_eq!(batch.steps.len(), 1);
        let candidates = &batch.steps[0].request_wait_candidates;
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0]["after_step_id"], "rec1");
        assert_eq!(candidates[0]["source_rows"], json!([4]));
        assert_eq!(candidates[0]["request_refs"], json!(["req-1"]));
        assert_eq!(
            candidates[0]["match"]["url"],
            "https://example.test/api/order"
        );
        assert_eq!(candidates[0]["blockers"], json!([]));
        assert_eq!(
            candidates[1]["blockers"],
            json!(["polling_requires_page_checkpoint"])
        );
        assert_eq!(candidates[1]["business_completion"], false);
    }

    #[test]
    fn an_unfinished_or_unassigned_request_offers_no_wait_candidate() {
        let network = [
            json!({"ref":"req-1","method":"POST","url":"https://example.test/api/order","type":"XHR",
                "status":0,"count":1,"body_status":"pending_timeout","lifecycle":"unfinished","polling":"no",
                "attribution":{"state":"assigned","confidence":"medium","reasons":["same_document"]}}),
            json!({"ref":"req-2","method":"POST","url":"https://example.test/api/other","type":"XHR",
                "status":500,"count":1,"body_status":"ok","lifecycle":"failed","polling":"no",
                "attribution":{"state":"assigned","confidence":"medium","reasons":["same_document"]}}),
            json!({"ref":"req-3","method":"POST","url":"https://example.test/api/low","type":"XHR",
                "status":200,"count":1,"body_status":"ok","lifecycle":"finished","polling":"no",
                "attribution":{"state":"ambiguous","confidence":"low","reasons":["clock_overlap"]}}),
        ];
        let row = json!({"id":4,"kind":"action","network":network,"action":{
            "kind":"click","control":{"role":"button","name":"Pay"},
            "url":"https://example.test/checkout","document_id":"main","node_id":"5","at_ms":4
        }});
        let batch = from_browser_steps(&row.to_string(), &mut 1).unwrap();
        assert!(batch.steps[0].request_wait_candidates.is_empty());
    }

    #[test]
    fn a_click_folded_into_a_fill_keeps_its_wait_candidates() {
        let network = [
            json!({"ref":"req-1","method":"GET","url":"https://example.test/api/suggest","type":"Fetch",
            "status":200,"count":1,"body_status":"ok","lifecycle":"finished","polling":"no",
            "attribution":{"state":"assigned","confidence":"medium","reasons":["same_document","script_stack"]}}),
        ];
        let click = json!({"id":4,"kind":"action","network":network,"action":{
            "kind":"click","control":{"role":"textbox","name":"Search"},
            "url":"https://example.test/search","document_id":"main","node_id":"5","at_ms":4
        }});
        let input = json!({"id":7,"kind":"action","action":{
            "kind":"input","value":"pizza","control":{"role":"textbox","name":"Search"},
            "url":"https://example.test/search","document_id":"main","node_id":"5","at_ms":700
        }});
        let rows = [click.to_string(), input.to_string()].join("\n");
        let batch = from_browser_steps(&rows, &mut 1).unwrap();
        assert_eq!(batch.steps.len(), 1);
        assert_eq!(batch.steps[0].action.as_ref().unwrap()["type"], "fill");
        assert_eq!(batch.source_rows["rec1"], 7);
        assert_eq!(batch.source_row_members["rec1"], vec![4, 7]);
        let candidates = &batch.steps[0].request_wait_candidates;
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0]["source_rows"], json!([4]));
        assert_eq!(candidates[0]["request_refs"], json!(["req-1"]));
        assert_eq!(
            candidates[0]["match"]["url"],
            "https://example.test/api/suggest"
        );
    }

    #[test]
    fn both_clicks_of_a_double_click_contribute_candidates() {
        let entry = |reference: &str| {
            json!({"ref":reference,"method":"POST","url":format!("https://example.test/api/{reference}"),
                "type":"XHR","status":200,"count":1,"body_status":"ok","lifecycle":"finished","polling":"no",
                "attribution":{"state":"assigned","confidence":"medium","reasons":["same_document"]}})
        };
        let click = |id: u64, at: u64, network: Value| {
            json!({"id":id,"kind":"action","network":network,"action":{
                "kind":"click","control":{"role":"button","name":"Open"},
                "url":"https://example.test/items","document_id":"main","node_id":"5","at_ms":at
            }})
        };
        let rows = [
            click(4, 4, json!([entry("req-1")])).to_string(),
            click(6, 200, json!([entry("req-2")])).to_string(),
        ]
        .join("\n");
        let batch = from_browser_steps(&rows, &mut 1).unwrap();
        assert_eq!(batch.steps.len(), 1);
        assert_eq!(batch.steps[0].action.as_ref().unwrap()["count"], 2);
        assert_eq!(batch.source_rows["rec1"], 4);
        assert_eq!(batch.source_row_members["rec1"], vec![4, 6]);
        let refs: Vec<_> = batch.steps[0]
            .request_wait_candidates
            .iter()
            .map(|candidate| candidate["request_refs"][0].clone())
            .collect();
        assert_eq!(refs, vec![json!("req-1"), json!("req-2")]);
    }

    #[test]
    fn a_deduplicated_submit_row_still_supplies_candidates() {
        let network = [
            json!({"ref":"req-9","method":"POST","url":"https://example.test/api/checkout","type":"XHR",
            "status":201,"count":1,"body_status":"ok","lifecycle":"finished","polling":"no",
            "attribution":{"state":"assigned","confidence":"medium","reasons":["same_document"]}}),
        ];
        let click = json!({"id":4,"kind":"action","action":{
            "kind":"click","control":{"role":"button","name":"Place order"},
            "url":"https://example.test/checkout","document_id":"main","node_id":"5","at_ms":4
        }});
        let submit = json!({"id":6,"kind":"action","network":network,"action":{
            "kind":"submit","url":"https://example.test/checkout","document_id":"main","node_id":"9","at_ms":50
        }});
        let rows = [click.to_string(), submit.to_string()].join("\n");
        let batch = from_browser_steps(&rows, &mut 1).unwrap();
        assert_eq!(batch.steps.len(), 1);
        assert_eq!(batch.steps[0].action.as_ref().unwrap()["type"], "click");
        assert_eq!(batch.source_rows["rec1"], 4);
        assert_eq!(batch.source_row_members["rec1"], vec![4, 6]);
        let candidates = &batch.steps[0].request_wait_candidates;
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0]["source_rows"], json!([6]));
        assert_eq!(candidates[0]["request_refs"], json!(["req-9"]));
    }

    #[test]
    fn file_selection_never_imports_a_filename_or_an_unverified_outcome() {
        let mut action = json!({"kind":"upload","url":"https://example.test/form?transient=1","control":{"role":"button","name":"Attachments","within":{"role":"form","name":"Invoice"}},"tag":"input","type":"file","hidden":true,"trusted":true,"dom_event":"input","value":"C:\\fakepath\\private.txt","files":["private.txt"]});
        let import = |action: &Value| {
            from_browser_steps(
                &json!({"kind":"action","action":action}).to_string(),
                &mut 3,
            )
            .unwrap()
        };
        let valid = import(&action);
        assert!(valid.skipped.is_empty());
        let step = serde_json::to_value(&valid.steps[0]).unwrap();
        assert_eq!(step["action"], json!({"type":"upload"}));
        assert_eq!(
            step["input"],
            json!({"name":"rec3_files","sensitive":false})
        );
        assert_eq!(
            step["locator"],
            json!({"name":"Attachments","role":"button","within":{"role":"form","name":"Invoice"},"states":{"hidden":true}})
        );
        assert!(!step.to_string().contains("private.txt"));
        action["trusted"] = json!(false);
        assert_eq!(
            import(&action).skipped[0]["reason"],
            "unverified_file_selection"
        );
        for (kind, reason) in [
            ("file_directory", "directory_upload_unsupported"),
            ("input", "file_selection_outcome_unknown"),
            ("file_empty", "file_selection_cleared"),
            ("file_cancel", "file_selection_cancelled_or_unchanged"),
        ] {
            action["trusted"] = json!(true);
            action["kind"] = json!(kind);
            if kind == "file_cancel" {
                action["dom_event"] = json!("cancel");
            }
            let batch = import(&action);
            assert!(batch.steps.is_empty());
            assert_eq!(batch.skipped[0]["reason"], reason);
            assert_eq!(batch.skipped[0]["noop"] == true, kind == "file_cancel");
        }
    }

    fn node(role: &str, name: &str) -> Value {
        json!({"role": role, "name": name,"capture_identity":[role,name]})
    }

    #[test]
    fn input_spans_polls_but_never_merges_distinct_rows_or_crosses_a_gap() {
        let edit = |id, value| json!({"kind":"text","at_ms":20,"node":{"role":"text","name":"Qty","capture_identity":id,"value":value}});
        let mut tail = None;
        let mut next = 1;
        let mut poll =
            |events, gap, finish| across_polls(&mut tail, events, gap, finish, &app(), &mut next);
        assert!(poll(vec![edit(1, "1")], false, false).steps.is_empty());
        let first = poll(vec![edit(1, "12"), edit(2, "3")], false, false);
        assert_eq!(actions(&first), vec![json!({"type":"fill","value":"12"})]);
        let last = poll(vec![edit(2, "34")], true, true);
        assert_eq!(
            actions(&last),
            vec![
                json!({"type":"fill","value":"3"}),
                json!({"type":"fill","value":"34"})
            ]
        );
        assert!(!last.to_json().to_string().contains("capture_identity"));
    }
    fn event(kind: &str, at_ms: u64, node: Value, extra: Value) -> Value {
        let mut event = json!({"kind": kind, "at_ms": at_ms, "node": node});
        event
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        event
    }
    fn actions(batch: &Batch) -> Vec<Value> {
        batch
            .steps
            .iter()
            .map(|s| s.action.clone().unwrap())
            .collect()
    }
    fn app() -> App {
        App {
            process: Some("editor".into()),
            ..Default::default()
        }
    }

    #[test]
    fn typing_becomes_one_fill_and_the_focusing_click_disappears() {
        let field = node("text", "Note");
        let typed = |value: &str, at| {
            let mut field = field.clone();
            field["value"] = json!(value);
            event("text", at, field, json!({}))
        };
        let events = vec![
            event("click", 0, node("text", "Note"), json!({"button": "left"})),
            typed("h", 100),
            typed("hi", 200),
            event(
                "click",
                5_000,
                node("push_button", "Save"),
                json!({"button": "left"}),
            ),
        ];
        let mut next = 1;
        let batch = from_events(&app(), &events, &mut next);
        assert_eq!(
            actions(&batch),
            vec![
                json!({"type": "fill", "value": "hi"}),
                json!({"type": "click"})
            ]
        );
        assert_eq!(batch.steps[0].id, "rec1");
        assert_eq!(next, 3);
    }

    #[test]
    fn deferring_an_edit_preserves_double_clicks_and_unknown_target_boundaries() {
        let field = node("text", "Note");
        let click = |ms| event("click", ms, field.clone(), json!({"button":"left"}));
        let edit = |ms, value: &str| {
            let mut node = field.clone();
            node["value"] = json!(value);
            event("text", ms, node, json!({}))
        };
        let mut next = 1;
        let mut tail = None;
        let first = across_polls(
            &mut tail,
            vec![click(0), click(50), edit(75, "a")],
            false,
            false,
            &app(),
            &mut next,
        );
        assert_eq!(actions(&first), vec![json!({"type":"click","count":2})]);
        let next_poll = vec![
            event("click", 80, Value::Null, json!({})),
            event("key", 85, Value::Null, json!({"keys":["enter"]})),
            edit(95, "b"),
        ];
        let last = across_polls(&mut tail, next_poll, false, true, &app(), &mut next);
        assert_eq!(
            actions(&last),
            vec![
                json!({"type":"fill","value":"a"}),
                json!({"type":"fill","value":"b"})
            ]
        );
        assert_eq!(last.skipped.len(), 2);
    }

    #[test]
    fn clicks_wheels_toggles_and_chords_keep_their_shape() {
        let list = node("list", "Files");
        let box_ = node("check_box", "Wrap");
        let events = vec![
            event("click", 0, list.clone(), json!({"button": "left"})),
            event("click", 200, list.clone(), json!({"button": "left"})),
            event("click", 2_000, list.clone(), json!({"button": "right"})),
            event("wheel", 3_000, list.clone(), json!({"direction": "down"})),
            event("wheel", 3_050, list.clone(), json!({"direction": "down"})),
            event("click", 4_000, box_.clone(), json!({"button": "left"})),
            event("toggle", 4_100, box_, json!({"checked": true})),
            json!({"kind": "key", "at_ms": 5_000, "keys": ["ctrl", "s"], "node": null}),
        ];
        let batch = from_events(&app(), &events, &mut 1);
        assert_eq!(
            actions(&batch),
            vec![
                json!({"type": "click", "count": 2}),
                json!({"type": "click", "button": "right"}),
                json!({"type": "scroll", "direction": "down", "notches": 2}),
                json!({"type": "check", "checked": true}),
                json!({"type": "key", "keys": ["ctrl", "s"]}),
            ]
        );
        assert_eq!(
            batch.steps[4].locator.role.as_deref(),
            Some("check_box"),
            "a key goes to the element last interacted with"
        );
    }

    #[test]
    fn secrets_become_inputs_and_unknown_elements_are_reported() {
        let mut secret = node("password_text", "Password");
        secret["protected"] = json!(true);
        secret["value"] = json!("hunter2");
        let events = vec![
            json!({"kind": "key", "keys": ["enter"], "node": null}),
            event("text", 10, secret, json!({})),
            event(
                "click",
                20,
                json!({"role": "", "name": ""}),
                json!({"button": "left"}),
            ),
        ];
        let batch = from_events(&app(), &events, &mut 1);
        assert_eq!(batch.steps.len(), 1);
        assert_eq!(batch.steps[0].action, Some(json!({"type": "fill"})));
        assert!(batch.steps[0].input.as_ref().unwrap().sensitive);
        assert!(!serde_json::to_string(&batch.steps)
            .unwrap()
            .contains("hunter2"));
        assert_eq!(batch.skipped.len(), 2);
    }

    fn click_row(id: u64, at_ms: u64, name: &str) -> Value {
        json!({"id":id,"kind":"action","action":{"kind":"click","control":{"role":"button","name":name},"url":"https://example.test/page","at_ms":at_ms}})
    }

    fn bound_checkpoint(id: u64, note: Value) -> Value {
        json!({"id":id,"kind":"checkpoint","action":{"schema":1,"mark_id":format!("m{id}"),"note":note,
            "locator":{"role":"status","name":"校验完成"},"within_ms":8000,"state":"bound",
            "url":"https://example.test/page"}})
    }

    fn unbound_checkpoint(id: u64) -> Value {
        json!({"id":id,"kind":"checkpoint","action":{"schema":1,"mark_id":format!("m{id}"),"note":null,
            "locator":{"name":"校验完成"},"within_ms":5000,"state":"unbound",
            "failure":{"code":"CONTROL.NOT_FOUND","message":"no element matched"}}})
    }

    fn rows(rows: &[Value]) -> String {
        rows.iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn a_bound_checkpoint_between_two_clicks_becomes_one_wait_step() {
        let recorded = rows(&[
            click_row(1, 100, "开始校验"),
            bound_checkpoint(2, json!("等到校验完成才继续")),
            click_row(3, 400, "继续"),
        ]);
        let batch = from_browser_steps(&recorded, &mut 1).unwrap();
        let ids: Vec<&str> = batch.steps.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["rec1", "wait2", "rec2"]);
        let wait = serde_json::to_value(&batch.steps[1]).unwrap();
        assert_eq!(
            wait["app"],
            json!({"provider":"browser.cdp","url":"https://example.test/page"})
        );
        assert_eq!(
            wait["read"],
            json!([{"as":"wait2_present","locator":{"role":"status","name":"校验完成"},"property":"present"}])
        );
        assert_eq!(wait["expect"], json!({"wait2_present":true}));
        assert_eq!(wait["within_ms"], 8000);
        assert_eq!(wait["note"], "等到校验完成才继续");
        assert_eq!(batch.source_rows["wait2"], 2);
        assert!(batch.skipped.is_empty());
    }

    #[test]
    fn a_checkpoint_keeps_two_clicks_from_merging_into_a_double_click() {
        let recorded = rows(&[
            click_row(1, 100, "继续"),
            bound_checkpoint(2, Value::Null),
            click_row(3, 150, "继续"),
        ]);
        let batch = from_browser_steps(&recorded, &mut 1).unwrap();
        let actions: Vec<_> = batch
            .steps
            .iter()
            .filter(|s| s.action.is_some())
            .map(|s| s.id.as_str())
            .collect();
        assert_eq!(actions, ["rec1", "rec2"]);
        let wait = serde_json::to_value(&batch.steps[1]).unwrap();
        assert!(wait.get("note").is_none(), "an empty note is omitted");
    }

    #[test]
    fn a_bound_checkpoint_before_the_first_action_is_kept() {
        let recorded = rows(&[bound_checkpoint(1, Value::Null), click_row(2, 100, "继续")]);
        let batch = from_browser_steps(&recorded, &mut 1).unwrap();
        let ids: Vec<&str> = batch.steps.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["wait1", "rec1"]);
    }

    #[test]
    fn an_unbound_checkpoint_at_the_end_blocks_conversion() {
        let recorded = rows(&[click_row(1, 100, "开始校验"), unbound_checkpoint(2)]);
        let failure = from_browser_steps(&recorded, &mut 1).unwrap_err();
        assert_eq!(failure.code, "RECORDING.CHECKPOINT_INVALID");
        let checkpoints = failure.details["checkpoints"].as_array().unwrap();
        assert_eq!(checkpoints.len(), 1);
        assert_eq!(checkpoints[0]["source_row"], 2);
        assert_eq!(checkpoints[0]["reason"], "checkpoint_unbound");
        assert_eq!(checkpoints[0]["failure"]["code"], "CONTROL.NOT_FOUND");
    }

    #[test]
    fn a_later_bound_checkpoint_supersedes_an_unbound_one() {
        let recorded = rows(&[
            click_row(1, 100, "开始校验"),
            unbound_checkpoint(2),
            bound_checkpoint(3, Value::Null),
            click_row(4, 400, "继续"),
        ]);
        let batch = from_browser_steps(&recorded, &mut 1).unwrap();
        let ids: Vec<&str> = batch.steps.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["rec1", "wait3", "rec2"]);
        assert_eq!(
            batch.skipped,
            vec![json!({"reason":"checkpoint_superseded","source_row":2,"noop":true})]
        );
    }

    #[test]
    fn an_action_after_an_unbound_checkpoint_blocks_even_if_relabelled() {
        let recorded = rows(&[
            unbound_checkpoint(1),
            click_row(2, 100, "继续"),
            bound_checkpoint(3, Value::Null),
        ]);
        let failure = from_browser_steps(&recorded, &mut 1).unwrap_err();
        assert_eq!(failure.code, "RECORDING.CHECKPOINT_INVALID");
        let checkpoints = failure.details["checkpoints"].as_array().unwrap();
        assert_eq!(checkpoints[0]["source_row"], 1);
        assert_eq!(checkpoints[0]["reason"], "checkpoint_unbound_before_action");
    }

    #[test]
    fn a_corrupt_checkpoint_names_its_source_row() {
        let mut broken = bound_checkpoint(2, Value::Null);
        broken["action"]["schema"] = json!(2);
        let recorded = rows(&[click_row(1, 100, "开始校验"), broken]);
        let failure = from_browser_steps(&recorded, &mut 1).unwrap_err();
        assert_eq!(failure.code, "RECORDING.CHECKPOINT_INVALID");
        let checkpoints = failure.details["checkpoints"].as_array().unwrap();
        assert_eq!(checkpoints[0]["source_row"], 2);
        assert_eq!(checkpoints[0]["reason"], "unsupported checkpoint schema");
    }

    #[test]
    fn a_non_string_checkpoint_role_blocks_conversion() {
        for wrong in [
            json!(3),
            json!(true),
            json!(["status"]),
            json!({"role": "status"}),
        ] {
            let mut broken = bound_checkpoint(2, Value::Null);
            broken["action"]["locator"]["role"] = wrong.clone();
            let recorded = rows(&[click_row(1, 100, "开始校验"), broken]);
            let failure = from_browser_steps(&recorded, &mut 1).unwrap_err();
            assert_eq!(failure.code, "RECORDING.CHECKPOINT_INVALID", "{wrong}");
            let checkpoints = failure.details["checkpoints"].as_array().unwrap();
            assert_eq!(checkpoints[0]["source_row"], 2, "{wrong}");
            assert_eq!(
                checkpoints[0]["reason"], "checkpoint element role must be a string",
                "{wrong}"
            );
        }
    }

    #[test]
    fn a_checkpoint_without_a_role_keeps_an_optional_locator() {
        let mut checkpoint = bound_checkpoint(2, Value::Null);
        checkpoint["action"]["locator"]
            .as_object_mut()
            .unwrap()
            .remove("role");
        let recorded = rows(&[click_row(1, 100, "开始校验"), checkpoint]);
        let batch = from_browser_steps(&recorded, &mut 1).unwrap();
        let wait = serde_json::to_value(&batch.steps[1]).unwrap();
        assert_eq!(
            wait["read"],
            json!([{"as":"wait2_present","locator":{"name":"校验完成"},"property":"present"}])
        );
    }
}
