//! Saved steps that replay on any provider the session offers.
//!
//! A step names its application the way a person would -- the provider, the
//! process or app name, part of the window title, the start of a page's
//! address -- and then an element by locator and a control action. Replaying
//! a step lists the session's targets, picks the one application that matches,
//! observes it, finds the element and acts, so nothing session-bound is ever
//! stored. The same step runs on Windows UIA, Linux AT-SPI, macOS AX and CDP.
use crate::{error, Action, Expect, Locator, Operation, Request, Session, View, ACTION_NAMES};
use aad_core::AutomationError;
use aad_plugin::{manifest, CapabilityManifest};
use aad_runtime::{CancellationToken, Provider};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

mod preview;
pub use preview::{action_preview, ActionPreview};
mod read;
mod save_as;
mod timings;
pub use timings::StepTimings;

pub const PROVIDER: &str = "control.session";
/// The `format` a saved recording of these steps carries.
pub const FORMAT: &str = "control-steps/1";
const API_VERSION: &str = "ai-auto-desktop.dev/v1alpha1";
const MAX_STEPS: usize = 500;
const MAX_CHECK_MS: u64 = 30_000;

type Result<T> = std::result::Result<T, AutomationError>;

/// Which application or page a step works in. Every given field must match,
/// and exactly one target may match.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct App {
    /// The provider, e.g. `desktop.windows_uia` or `browser.cdp`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Process, application or bundle name, compared case-insensitively.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<String>,
    /// Text the window or page title contains.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// What a page's address starts with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// The workflow input that supplies a step's text or file paths at run time.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub name: String,
    #[serde(default)]
    pub sensitive: bool,
}

/// Wait until an element is there, or gone.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Check {
    pub present: bool,
    #[serde(default = "default_within")]
    pub within_ms: u64,
}

fn default_within() -> u64 {
    5_000
}

/// One saved step: an action on an element, or a check that it is there.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub id: String,
    pub app: App,
    #[serde(default, skip_serializing_if = "Locator::is_empty")]
    pub locator: Locator,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<Vec<crate::fields::ReadField>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect: Option<BTreeMap<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub within_ms: Option<u64>,
    /// A control action without its session-bound parts: a drag names its
    /// destination in `to` instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<Locator>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<Check>,
    /// Bind text or a list of file paths, according to the action type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Input>,
    /// What a person wrote about the step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Evidence-backed suggestions for a request to wait for after this step.
    /// They are advisory: replay keeps its current behaviour unless a person
    /// edits the workflow to consume one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub request_wait_candidates: Vec<Value>,
}

fn invalid(message: impl Into<String>) -> AutomationError {
    error("STEP.INVALID", message)
}

/// Parse the outer arguments separately so Serde retains the collection
/// field path. Its error text can contain resolved, sensitive input values.
fn table_arguments(args: Value) -> Result<(App, Box<crate::table::Collection>, Duration)> {
    let Value::Object(mut fields) = args else {
        return Err(invalid("table collection requires an argument object"));
    };
    let bad_field = |key: &str| {
        invalid(format!("invalid table collection: check {key}"))
            .with_detail("input_argument", json!(key))
    };
    let app = fields
        .remove("app")
        .and_then(|value| App::deserialize(value).ok())
        .ok_or_else(|| bad_field("app"))?;
    let budget = fields
        .remove("timeout_ms")
        .map(|value| {
            value
                .as_u64()
                .ok_or_else(|| "table timeout_ms must be an integer".to_string())
        })
        .transpose()
        .and_then(crate::table::collection_timeout)
        .map_err(|message| invalid(message).with_detail("input_argument", json!("timeout_ms")))?;
    let spec =
        serde_path_to_error::deserialize(Value::Object(fields)).map_err(|failure| match failure
            .path()
            .iter()
            .next()
        {
            Some(serde_path_to_error::Segment::Map { key }) => match key.as_str() {
                "table" | "columns" | "row_key" | "traversal" | "expected_rows" | "max_rows"
                | "max_pages" => bad_field(key),
                _ if valid_id(key) => {
                    invalid(format!("invalid table collection: unknown field `{key}`"))
                }
                _ => invalid("invalid table collection: unknown field"),
            },
            _ => invalid("invalid table collection: provide table, columns, row_key and traversal"),
        })?;
    Ok((app, spec, budget))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && !id.contains("__")
}

impl Step {
    fn input_field(&self) -> Option<&'static str> {
        match self.action.as_ref()?["type"].as_str()? {
            "upload" | "choose_files" => Some("files"),
            "save_as" => Some("destination"),
            "fill" => Some("value"),
            "type_text" | "paste" => Some("text"),
            _ => None,
        }
    }

    /// Everything that can be checked without a desktop.
    pub fn validate(&self) -> Result<()> {
        if !valid_id(&self.id) {
            return Err(invalid(format!(
                "step id {:?} must be 1..64 letters, digits, _ or -",
                self.id
            )));
        }
        if self.app == App::default() {
            return Err(invalid(format!("step {} names no application", self.id)));
        }
        if let Some(fields) = &self.read {
            crate::fields::validate(fields)?;
            if self.action.is_some()
                || self.check.is_some()
                || !self.locator.is_empty()
                || self.input.is_some()
                || self.to.is_some()
            {
                return Err(invalid(
                    "a read step takes its locators from read fields only",
                ));
            }
            if self
                .within_ms
                .is_some_and(|ms| !(1..=MAX_CHECK_MS).contains(&ms) || self.expect.is_none())
            {
                return Err(invalid("within_ms requires expect and must be 1..30000"));
            }
            if let Some(expected) = &self.expect {
                if expected.is_empty()
                    || expected.iter().any(|(alias, value)| {
                        !fields.iter().any(|field| &field.alias == alias)
                            || !matches!(
                                value,
                                Value::String(_) | Value::Bool(_) | Value::Number(_)
                            )
                    })
                {
                    return Err(invalid(
                        "expect compares named read fields to strings, numbers or booleans",
                    ));
                }
            }
            return Ok(());
        }
        if self.locator.is_empty() || self.expect.is_some() || self.within_ms.is_some() {
            return Err(invalid(format!(
                "step {} needs a locator; expect and within_ms belong to read steps",
                self.id
            )));
        }
        match (&self.action, &self.check) {
            (Some(_), Some(_)) | (None, None) => {
                return Err(invalid(format!(
                    "step {} needs exactly one of action and check",
                    self.id
                )))
            }
            (None, Some(check)) if check.within_ms == 0 || check.within_ms > MAX_CHECK_MS => {
                return Err(invalid(format!(
                    "step {} waits 1..{MAX_CHECK_MS} ms",
                    self.id
                )))
            }
            _ => {}
        }
        if let Some(action) = &self.action {
            let name = action["type"].as_str().unwrap_or_default();
            if name == "secret_input" {
                return Err(invalid("secret input is available only as an immediate action, not in saved steps or workflows"));
            }
            if name == "drag"
                && action
                    .get("path")
                    .is_some_and(|path| !path.as_array().is_some_and(Vec::is_empty))
            {
                return Err(invalid("drag paths contain session-bound anchors and are available only as immediate actions"));
            }
            if name == "save_as" {
                if self.app.provider.as_deref() != Some(crate::browser::PROVIDER)
                    || self.input.is_none()
                    || action.as_object().is_none_or(|fields| {
                        fields.len() != if action["source"] == "download" { 3 } else { 2 }
                    })
                    || !matches!(action["trigger"].as_str(), Some("click" | "enter"))
                {
                    return Err(invalid("save_as requires a browser.cdp trigger (click or enter) and a run-supplied destination input"));
                }
            } else if name == "click_object" {
                if self.app.provider.as_deref() != Some(crate::browser::PROVIDER) {
                    return Err(invalid("click_object requires a browser.cdp canvas"));
                }
            } else if !ACTION_NAMES.contains(&name) {
                return Err(invalid(format!(
                    "step {} has no known action type",
                    self.id
                )));
            }
            if (name == "drag") != self.to.is_some() {
                return Err(invalid(format!(
                    "step {}: a drag, and only a drag, names a destination in `to`",
                    self.id
                )));
            }
            if self.input.is_some() && self.input_field().is_none() {
                return Err(invalid(format!("step {} cannot take an input", self.id)));
            }
            if self.input.is_some()
                && self.input_field() == Some("files")
                && action.get("files").is_some()
            {
                return Err(invalid(format!(
                    "step {}: omit files when binding an input",
                    self.id
                )));
            }
            self.typed(None, None)?;
        }
        if let Some(input) = &self.input {
            if !valid_id(&input.name) {
                return Err(invalid(format!("step {} names an invalid input", self.id)));
            }
        }
        Ok(())
    }

    /// The action, with the input's value and the drag destination filled in.
    fn typed(&self, value: Option<&Value>, to: Option<&Value>) -> Result<Action> {
        let mut action = self.action.clone().unwrap_or(Value::Null);
        if action["type"] == "save_as" {
            return Ok(if action["trigger"] == "enter" {
                Action::Key {
                    keys: vec!["enter".into()],
                    hold_ms: None,
                }
            } else {
                // A trusted pointer click supplies transient user activation.
                Action::Click {
                    input_timing: None,
                    button: None,
                    count: None,
                    fraction: Some(crate::Fraction { fx: 0.5, fy: 0.5 }),
                    modifiers: vec![],
                    hold_ms: None,
                }
            });
        }
        if let (Some(_), Some(field)) = (&self.input, self.input_field()) {
            action[field] = value.cloned().unwrap_or_else(|| {
                if field == "files" {
                    json!([])
                } else {
                    json!("")
                }
            });
        }
        if self.to.is_some() {
            action["to"] = to.cloned().unwrap_or_else(|| {
                json!({"session_id": "", "resource_id": "", "observation_id": "", "node_id": ""})
            });
        }
        let action: Action = serde_json::from_value(action)
            .map_err(|e| invalid(format!("step {} has an unusable action: {e}", self.id)))?;
        action
            .validate_input_timing()
            .map_err(|message| invalid(format!("step {}: {message}", self.id)))?;
        Ok(action)
    }
}

fn lower(value: &Value) -> Option<String> {
    value.as_str().map(str::to_lowercase)
}

/// Whether a target listed by the session is the application a step names.
pub fn matches(app: &App, resource: &Value) -> bool {
    let metadata = &resource["metadata"];
    let process_names = ["process_name", "name", "bundle_id", "application_name"]
        .iter()
        .filter_map(|key| lower(&metadata[*key]))
        .collect::<Vec<_>>();
    app.provider
        .as_ref()
        .is_none_or(|p| resource["provider"] == p.as_str())
        && app
            .process
            .as_ref()
            .is_none_or(|p| process_names.contains(&p.to_lowercase()))
        && app.title.as_ref().is_none_or(|t| {
            lower(&resource["name"]).is_some_and(|name| name.contains(&t.to_lowercase()))
        })
        && app.url.as_ref().is_none_or(|u| {
            metadata["url"]
                .as_str()
                .is_some_and(|url| url.starts_with(u.as_str()))
        })
}

/// How to name `resource` so that, among `all`, it alone matches: its
/// provider and process, then its title or page address only when needed.
/// Titles often carry a document name, so they are left out when they can be.
pub fn describe(resource: &Value, all: &[Value]) -> App {
    let metadata = &resource["metadata"];
    let process = ["process_name", "bundle_id", "name"]
        .iter()
        .find_map(|key| metadata[*key].as_str())
        .filter(|name| !name.is_empty())
        .map(str::to_string);
    let mut app = App {
        provider: resource["provider"].as_str().map(str::to_string),
        process: if resource["provider"] == crate::browser::PROVIDER {
            None
        } else {
            process
        },
        ..Default::default()
    };
    let unique = |app: &App| all.iter().filter(|r| matches(app, r)).count() == 1;
    if unique(&app) {
        return app;
    }
    if let Some(url) = metadata["url"].as_str() {
        app.url = Some(url.to_string());
        if unique(&app) {
            return app;
        }
    }
    app.title = resource["name"].as_str().map(str::to_string);
    app
}

/// A locator for a node, from the driver's own when it offers one.
pub fn locator_for(node: &Value) -> Locator {
    if let Ok(locator) = serde_json::from_value::<Locator>(node["locator"].clone()) {
        if !locator.is_empty() {
            return locator;
        }
    }
    Locator {
        role: node["role"].as_str().map(str::to_string),
        name: node["name"]
            .as_str()
            .filter(|n| !n.is_empty())
            .map(str::to_string),
        ..Default::default()
    }
}

struct StepSession<'a> {
    session: &'a Session,
    token: &'a CancellationToken,
    timings: Option<&'a StepTimings>,
}

fn request(run: &StepSession<'_>, operation: Operation, deadline: Instant) -> Result<Value> {
    run.token.check()?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(error("STEP.TIMEOUT", "the step ran out of time"));
    }
    let mut request = Request::new(Some(run.session.id().to_string()), operation);
    request.timeout_ms =
        (remaining.as_millis() as u64).clamp(1, request.operation.max_timeout_ms());
    let timed = run.timings.map(|timings| (timings, Instant::now()));
    let response = run.session.execute_cancellable(&request, run.token.clone());
    if let Some((timings, start)) = timed {
        timings.record(&request.operation, start.elapsed(), response.data.is_none());
    }
    match response.data {
        Some(data) => Ok(data),
        None => {
            let failure = response.error.unwrap_or_default();
            let mut error = AutomationError::new(
                failure["code"].as_str().unwrap_or("CONTROL.FAILED"),
                failure["message"]
                    .as_str()
                    .unwrap_or("the session refused the request"),
            )
            .with_effect(response.effect);
            if let Some(details) = failure["details"].as_object() {
                error = error.with_details(details.clone());
            }
            Err(error)
        }
    }
}

/// The one resource a step's application names.
fn resource(session: &StepSession<'_>, app: &App, deadline: Instant) -> Result<Option<String>> {
    let listed = request(
        session,
        Operation::Targets {
            provider: app.provider.clone(),
        },
        deadline,
    )?;
    let found: Vec<&Value> = listed["resources"]
        .as_array()
        .map(|all| all.iter().filter(|r| matches(app, r)).collect())
        .unwrap_or_default();
    match closest(app, found).as_slice() {
        [] => Ok(None),
        [one] => Ok(one["resource_id"].as_str().map(str::to_string)),
        several => Err(error(
            "STEP.APP_AMBIGUOUS",
            format!("{} windows match the step's application", several.len()),
        )
        .with_detail(
            "candidates",
            json!(several
                .iter()
                .take(10)
                .map(|r| json!({"name": r["name"], "provider": r["provider"]}))
                .collect::<Vec<_>>()),
        )),
    }
}

/// A page and the frames inside it can all start with a step's address: the
/// step means the one whose address is exactly that (query and fragment
/// aside), when only one is.
pub(crate) fn closest<'a>(app: &App, found: Vec<&'a Value>) -> Vec<&'a Value> {
    let Some(url) = app.url.as_deref().filter(|_| found.len() > 1) else {
        return found;
    };
    let page =
        |address: &str| address[..address.find(['?', '#']).unwrap_or(address.len())].to_string();
    let exact: Vec<&Value> = found
        .iter()
        .copied()
        .filter(|r| r["metadata"]["url"].as_str().map(page).as_deref() == Some(url))
        .collect();
    if exact.len() == 1 {
        exact
    } else {
        found
    }
}

fn observe(session: &StepSession<'_>, resource_id: String, deadline: Instant) -> Result<Value> {
    request(
        session,
        Operation::Observe {
            resource_id,
            max_nodes: crate::MAX_NODES,
            view: View::default(),
        },
        deadline,
    )
}

fn find(
    session: &StepSession<'_>,
    observation: &Value,
    locator: &Locator,
    expect: Expect,
    deadline: Instant,
) -> Result<Value> {
    request(
        session,
        Operation::Find {
            observation_id: observation["observation_id"]
                .as_str()
                .unwrap_or_default()
                .into(),
            locator: Box::new(locator.clone()),
            expect,
        },
        deadline,
    )
}

/// Run one step now. `inputs` supplies values for steps that take one.
pub fn perform(
    session: &Session,
    step: &Step,
    inputs: &Map<String, Value>,
    timeout: Duration,
) -> Result<Value> {
    let token = CancellationToken::new();
    perform_step(
        &StepSession {
            session,
            token: &token,
            timings: None,
        },
        step,
        inputs,
        timeout,
    )
}

fn perform_step(
    session: &StepSession<'_>,
    step: &Step,
    inputs: &Map<String, Value>,
    timeout: Duration,
) -> Result<Value> {
    step.validate()?;
    let start = Instant::now();
    let deadline = start + timeout;
    if let Some(check) = &step.check {
        return wait(session, step, check, deadline);
    }
    if let Some(fields) = &step.read {
        let within = step.within_ms.map(Duration::from_millis);
        let deadline = start + within.unwrap_or(timeout).min(timeout);
        let resource_id = resource(session, &step.app, deadline)?.ok_or_else(|| {
            error(
                "STEP.APP_NOT_FOUND",
                "no open window matches the step's application",
            )
        })?;
        return read::poll(
            step.expect.as_ref(),
            within,
            timeout,
            || {
                request(
                    session,
                    Operation::ReadFields {
                        resource_id: resource_id.clone(),
                        fields: fields.clone(),
                    },
                    deadline,
                )
            },
            || deadline.saturating_duration_since(Instant::now()),
            std::thread::sleep,
            |failure, mismatch| {
                expired_wait(step, within.unwrap_or_default(), mismatch).unwrap_or(failure)
            },
        );
    }
    let value = match &step.input {
        Some(input) => {
            let invalid_input = |message| invalid(message).with_detail("input", json!(input.name));
            let value = inputs
                .get(&input.name)
                .ok_or_else(|| invalid_input(format!("input {} is required", input.name)))?;
            if step.input_field() == Some("files") {
                if !value.as_array().is_some_and(|files| {
                    !files.is_empty()
                        && files
                            .iter()
                            .all(|file| file.as_str().is_some_and(|path| !path.is_empty()))
                }) {
                    return Err(invalid_input(format!(
                        "input {} must be a nonempty array of file paths",
                        input.name
                    )));
                }
            } else if !value.is_string() {
                return Err(invalid_input(format!(
                    "input {} must be a string",
                    input.name
                )));
            }
            Some(value)
        }
        None => None,
    };
    let destination = if step.input_field() == Some("destination") {
        Some(save_as::destination(
            session.session,
            value.and_then(Value::as_str).unwrap_or_default(),
        )?)
    } else {
        None
    };
    let resource_id = resource(session, &step.app, deadline)?.ok_or_else(|| {
        error(
            "STEP.APP_NOT_FOUND",
            "no open window matches the step's application",
        )
    })?;
    let observation = observe(session, resource_id, deadline)?;
    let found = find(session, &observation, &step.locator, Expect::One, deadline)?;
    let to = match &step.to {
        Some(to) => Some(find(session, &observation, to, Expect::One, deadline)?["target"].clone()),
        None => None,
    };
    let action = step.typed(value, to.as_ref())?;
    let picker_deadline = deadline.min(Instant::now() + Duration::from_secs(30));
    let download = step
        .action
        .as_ref()
        .is_some_and(|a| a["source"] == "download");
    if download && found["node"]["download_link"] != true {
        return Err(invalid(
            "download Save As requires an observed download link",
        ));
    }
    let picker = destination
        .as_ref()
        .map(|_| {
            save_as::Picker::watch(
                session.session,
                &observation["metadata"],
                picker_deadline,
                download,
            )
        })
        .transpose()?;
    let target = serde_json::from_value(found["target"].clone())
        .map_err(|e| error("STEP.BAD_TARGET", e.to_string()))?;
    let timed = action.has_input_timing();
    let result = request(
        session,
        Operation::Act {
            target,
            action,
            verify: None,
        },
        deadline,
    );
    if let Some(timings) = session.timings.filter(|_| timed) {
        match &result {
            Ok(result) => {
                let backend = &result["backend_result"];
                timings.record_input_timing(
                    &step.id,
                    &backend["input_timing"],
                    &backend["input"]["input_progress"],
                );
            }
            Err(error) => {
                let details = &error.details;
                timings.record_input_timing(
                    &step.id,
                    details.get("input_timing").unwrap_or(&Value::Null),
                    details.get("input_progress").unwrap_or(&Value::Null),
                );
            }
        }
    }
    let result = result?;
    if let (Some(mut picker), Some(destination)) = (picker, destination) {
        picker
            .select(session.token, &destination, picker_deadline)
            .map_err(|failure| failure.with_effect("unknown"))?;
        return Ok(
            json!({"step":step.id,"element":public(&found["node"]),"result":{"destination_selected":true,"picker_closed":true}}),
        );
    }
    Ok(json!({"step": step.id, "element": public(&found["node"]), "result": result}))
}

/// A wait that ran out with its expectation still unmet says what the page
/// had to show and how long it was allowed to, rather than only which field
/// differed. Single checks, cancellation, ambiguity and an earlier run-level
/// deadline keep their own diagnoses.
fn expired_wait(
    step: &Step,
    within: Duration,
    mismatch: &Option<(String, Value)>,
) -> Option<AutomationError> {
    let (alias, expected) = mismatch.as_ref()?;
    let field = step
        .read
        .as_ref()?
        .iter()
        .find(|field| &field.alias == alias)?;
    let target = field
        .locator
        .name
        .as_ref()
        .map(|name| format!("「{name}」"))
        .unwrap_or_else(|| "元素".to_string());
    let condition = match (field.property, expected) {
        (crate::fields::Property::Present, Value::Bool(true)) => format!("等待{target}出现"),
        (crate::fields::Property::Present, Value::Bool(false)) => format!("等待{target}消失"),
        (property, expected) => format!(
            "等待{target}的{}为 {}",
            property_label(property),
            plain(expected)
        ),
    };
    Some(
        error(
            "STEP.CHECK_FAILED",
            format!("{} {condition}，{}内未满足", step.id, budget(within)),
        )
        .with_detail(
            "wait",
            json!({
                "reason": "timeout",
                "budget_ms": within.as_millis() as u64,
                "field": alias,
                "locator": field.locator,
                "property": serde_json::to_value(field.property).unwrap_or(Value::Null),
                "expected": expected,
            }),
        ),
    )
}

fn property_label(property: crate::fields::Property) -> &'static str {
    match property {
        crate::fields::Property::Name => "名称",
        crate::fields::Property::Value => "值",
        crate::fields::Property::Present => "存在",
        crate::fields::Property::Checked => "勾选状态",
        crate::fields::Property::Enabled => "可用状态",
        crate::fields::Property::Selected => "选中状态",
    }
}

fn plain(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        value => value.to_string(),
    }
}

fn budget(within: Duration) -> String {
    let ms = within.as_millis() as u64;
    if ms % 1000 == 0 {
        format!("{} 秒", ms / 1000)
    } else if ms < 1000 {
        format!("{ms} 毫秒")
    } else {
        let mut fraction = format!("{:03}", ms % 1000);
        while fraction.ends_with('0') {
            fraction.pop();
        }
        format!("{}.{} 秒", ms / 1000, fraction)
    }
}

/// Wait as the session's own wait does: several matches are a passing state
/// (a tree mid-change can show an element twice), neither the one element
/// that should be there nor its absence, so they are waited out.
fn wait(session: &StepSession<'_>, step: &Step, check: &Check, deadline: Instant) -> Result<Value> {
    let until = Instant::now() + Duration::from_millis(check.within_ms);
    let deadline = deadline.min(until + Duration::from_secs(5));
    loop {
        let (seen, ambiguous) = match resource(session, &step.app, deadline)? {
            None => (Some(false), None),
            Some(resource_id) => {
                let observation = observe(session, resource_id, deadline)?;
                match find(
                    session,
                    &observation,
                    &step.locator,
                    Expect::Optional,
                    deadline,
                ) {
                    Ok(found) => (Some(found["found"] == true), None),
                    Err(e) if crate::is_ambiguous(&e.code) => (None, Some(e)),
                    Err(e) => return Err(e),
                }
            }
        };
        if seen == Some(check.present) {
            return Ok(json!({"step": step.id, "present": check.present}));
        }
        if Instant::now() >= until {
            if let Some(ambiguous) = ambiguous {
                return Err(ambiguous);
            }
            return Err(error(
                "STEP.CHECK_FAILED",
                if check.present {
                    "the element did not appear in time"
                } else {
                    "the element was still there"
                },
            ));
        }
        std::thread::sleep(
            Duration::from_millis(250).min(until.saturating_duration_since(Instant::now())),
        );
    }
}

fn public(node: &Value) -> Value {
    let mut node = node.clone();
    if let Some(object) = node.as_object_mut() {
        object.remove("target");
    }
    node
}

/// A step recorded by the Windows driver's capture, in this format.
/// `app` names the window that was being recorded. Steps that cannot replay
/// come back as `None` with the reason.
pub fn from_windows_capture(
    id: &str,
    app: &App,
    captured: &Value,
) -> std::result::Result<Step, String> {
    if captured["replayable"] != true {
        return Err(captured["unresolved"]
            .as_str()
            .unwrap_or("the element could not be described")
            .to_string());
    }
    let raw = captured["locator"].as_object().cloned().unwrap_or_default();
    let locator: Locator = serde_json::from_value(Value::Object(raw.clone())).unwrap_or(Locator {
        role: raw.get("role").and_then(Value::as_str).map(str::to_string),
        name: raw.get("name").and_then(Value::as_str).map(str::to_string),
        automation_id: raw
            .get("automation_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        class_name: raw
            .get("class_name")
            .and_then(Value::as_str)
            .map(str::to_string),
        ..Default::default()
    });
    let argument = captured["argument"].as_str().unwrap_or_default();
    let protected = captured["protected"] == true;
    let (action, input) = match captured["action"].as_str().unwrap_or_default() {
        "invoke" => (json!({"type": "invoke"}), None),
        "focus" => (json!({"type": "focus"}), None),
        "pointer_click" => (json!({"type": "click"}), None),
        "set_value" if protected => (
            json!({"type": "fill"}),
            Some(Input {
                name: format!("{id}_text"),
                sensitive: true,
            }),
        ),
        "set_value" => (json!({"type": "fill", "value": argument}), None),
        "type_text" if protected => (
            json!({"type": "type_text"}),
            Some(Input {
                name: format!("{id}_text"),
                sensitive: true,
            }),
        ),
        "type_text" => (json!({"type": "type_text", "text": argument}), None),
        other => return Err(format!("the recorder produced an unknown action {other:?}")),
    };
    Ok(Step {
        id: id.to_string(),
        read: None,
        expect: None,
        within_ms: None,
        app: app.clone(),
        locator,
        action: Some(action),
        to: None,
        check: None,
        input,
        note: captured["summary"].as_str().map(str::to_string),
        request_wait_candidates: Vec::new(),
    })
}

/// The saved recording document for `steps`.
pub fn recording(name: &str, steps: &[Step]) -> Value {
    json!({
        "apiVersion": API_VERSION,
        "kind": "Recording",
        "format": FORMAT,
        "metadata": {"name": name},
        "steps": steps,
    })
}

/// The steps of a saved recording, refusing other formats.
pub fn steps_of(document: &Value) -> Result<Vec<Step>> {
    if document["format"] != FORMAT {
        return Err(invalid(format!(
            "this recording is not in the {FORMAT} format; record it again"
        )));
    }
    serde_json::from_value(document["steps"].clone())
        .map_err(|e| invalid(format!("the recording's steps are unreadable: {e}")))
}

/// A workflow the engine runs through [`StepProvider`].
pub fn workflow(name: &str, steps: &[Step]) -> Result<Value> {
    if steps.is_empty() || steps.len() > MAX_STEPS {
        return Err(invalid(format!("a workflow holds 1..{MAX_STEPS} steps")));
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut inputs = BTreeMap::new();
    let mut outputs = BTreeMap::new();
    let mut compiled = Vec::new();
    for step in steps {
        step.validate()?;
        if !seen.insert(step.id.clone()) {
            return Err(invalid(format!("step id {} is used twice", step.id)));
        }
        let mut with = json!({"step": step});
        if let Some(input) = &step.input {
            let schema = if step.input_field() == Some("files") {
                json!({"type": "array", "items": {"type": "string"}})
            } else {
                json!({"type": "string"})
            };
            let definition = inputs.entry(input.name.clone()).or_insert_with(
                || json!({"schema": schema, "required": true, "sensitive": input.sensitive}),
            );
            if definition["schema"] != schema {
                return Err(invalid(format!(
                    "input {} cannot supply both text and files",
                    input.name
                )));
            }
            if input.sensitive {
                definition["sensitive"] = json!(true);
            }
            with["inputs"] = json!({ &input.name: format!("${{{{ inputs.{} }}}}", input.name) });
        }
        if let Some(fields) = &step.read {
            for field in fields {
                let expression = format!(
                    "${{{{ steps['{}'].output.values['{}'] }}}}",
                    step.id, field.alias
                );
                if outputs
                    .insert(field.alias.clone(), json!({"value":expression}))
                    .is_some()
                {
                    return Err(invalid(format!("output {} is used twice", field.alias)));
                }
            }
        }
        let (uses, effect, risk) = if step.check.is_some() || step.read.is_some() {
            (
                if step.read.is_some() { "read" } else { "check" },
                "read_only",
                json!({"category": "observe", "level": "low"}),
            )
        } else {
            (
                "act",
                "non_idempotent",
                json!({"category": "modify", "level": "high"}),
            )
        };
        compiled.push(json!({
            "id": step.id,
            "type": "action",
            "uses": format!("{PROVIDER}.{uses}@1"),
            "with": with,
            "effect": {"class": effect},
            "risk": risk,
        }));
    }
    // Request-wait suggestions stay advisory metadata: they follow the final
    // step id but never enter the executed `with.step` contract.
    let mut advisories = BTreeMap::new();
    for step in steps {
        if !step.request_wait_candidates.is_empty() {
            advisories.insert(step.id.clone(), json!(step.request_wait_candidates));
        }
    }
    let mut document = json!({
        "apiVersion": API_VERSION,
        "kind": "Workflow",
        "metadata": {"name": name, "version": "0.1.0"},
        "requires": {
            "capabilities": [{"name": PROVIDER, "version": ">=0.1.0"}],
            "permissions": ["desktop.input", "desktop.observe"],
        },
        "budgets": {"max_duration": "10m", "max_executed_steps": steps.len()},
        "steps": compiled,
    });
    if !advisories.is_empty() {
        document["metadata"]["annotations"] = json!({"request_wait_candidates": advisories});
    }
    if !inputs.is_empty() {
        document["inputs"] = json!(inputs);
    }
    if !outputs.is_empty() {
        document["outputs"] = json!(outputs);
    }
    Ok(document)
}

/// Runs compiled steps for the workflow engine through one session.
pub struct StepProvider {
    session: Arc<Session>,
    manifest: CapabilityManifest,
    timings: Option<Arc<StepTimings>>,
}

impl StepProvider {
    pub fn new(session: Arc<Session>) -> Self {
        let mut actions = Map::new();
        let contract = |summary: &str, effect: &str, category: &str, level: &str| {
            json!({
                "contract_major": 1,
                "summary": summary,
                "effect": {"default_class": effect},
                "risk": {"category": category, "level": level},
            })
        };
        actions.insert(
            "act".into(),
            contract(
                "Find the step's element in its application and act on it.",
                "non_idempotent",
                "modify",
                "high",
            ),
        );
        actions.insert(
            "check".into(),
            contract(
                "Wait until the step's element is present, or absent.",
                "read_only",
                "observe",
                "low",
            ),
        );
        actions.insert(
            "read".into(),
            contract(
                "Read named fields and check their observed values.",
                "read_only",
                "observe",
                "low",
            ),
        );
        actions.insert(
            "collect_table".into(),
            contract(
                "Collect keyed records through observed pagination or scrolling.",
                "non_idempotent",
                "modify",
                "high",
            ),
        );
        let mut document = manifest::document(PROVIDER, actions);
        document["metadata"]["version"] = json!("0.1.0");
        Self {
            session,
            manifest: manifest::parse(&document).expect("the built-in manifest is valid"),
            timings: None,
        }
    }

    pub fn with_timings(mut self, timings: Arc<StepTimings>) -> Self {
        self.timings = Some(timings);
        self
    }
}

impl Provider for StepProvider {
    fn manifest(&self) -> &CapabilityManifest {
        &self.manifest
    }
    fn invoke(&self, action: &str, args: Value, timeout: Option<Duration>) -> Result<Value> {
        self.invoke_cancellable(
            action,
            args,
            timeout,
            &aad_runtime::CancellationToken::new(),
        )
    }

    fn invoke_cancellable(
        &self,
        action: &str,
        args: Value,
        timeout: Option<Duration>,
        token: &aad_runtime::CancellationToken,
    ) -> Result<Value> {
        token.check()?;
        let run = StepSession {
            session: &self.session,
            token,
            timings: self.timings.as_deref(),
        };
        let name = action
            .strip_prefix(PROVIDER)
            .and_then(|rest| rest.strip_prefix('.'))
            .and_then(|rest| rest.split('@').next())
            .unwrap_or(action);
        if name == "collect_table" {
            let (app, spec, budget) = table_arguments(args)?;
            if app == App::default() {
                return Err(invalid("table collection requires an application selector"));
            }
            let deadline = Instant::now() + timeout.map_or(budget, |outer| outer.min(budget));
            let resource_id = resource(&run, &app, deadline)?.ok_or_else(|| {
                error("STEP.APP_NOT_FOUND", "no open page matches the application")
            })?;
            return request(
                &run,
                Operation::CollectTable { resource_id, spec },
                deadline,
            );
        }
        let step: Step = serde_json::from_value(args["step"].clone())
            .map_err(|e| invalid(format!("unreadable step: {e}")))?;
        let expected = if step.read.is_some() {
            "read"
        } else if step.check.is_some() {
            "check"
        } else {
            "act"
        };
        if name != expected {
            return Err(invalid(format!("{action} does not run this step")));
        }
        let inputs = args["inputs"].as_object().cloned().unwrap_or_default();
        perform_step(
            &run,
            &step,
            &inputs,
            timeout.unwrap_or(Duration::from_secs(30)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_budget_reads_as_seconds_or_milliseconds() {
        assert_eq!(budget(Duration::from_millis(2000)), "2 秒");
        assert_eq!(budget(Duration::from_millis(500)), "500 毫秒");
        assert_eq!(budget(Duration::from_millis(1500)), "1.5 秒");
        assert_eq!(budget(Duration::from_millis(1250)), "1.25 秒");
    }

    #[test]
    fn request_wait_candidates_land_in_workflow_annotations() {
        let step: Step = serde_json::from_value(json!({
            "id": "rec1",
            "app": {"provider": "browser.cdp", "url": "https://example.test/checkout"},
            "locator": {"role": "button", "name": "Pay"},
            "action": {"type": "click"},
            "request_wait_candidates": [{"schema": 1, "id": "wait-rec1-req-1"}],
        }))
        .unwrap();
        let document = workflow("recorded", &[step]).unwrap();
        assert_eq!(
            document["metadata"]["annotations"]["request_wait_candidates"]["rec1"][0]["id"],
            "wait-rec1-req-1"
        );
        assert!(document["steps"][0]["with"]["step"]["request_wait_candidates"].is_array());
    }
}
