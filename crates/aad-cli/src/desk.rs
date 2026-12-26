//! The commands a person runs by hand: list, read, find and act.
//!
//! They go through the same control session as `aad control serve` and the MCP
//! tools, so every platform the session supports works here too. A process
//! lives for one command, so `do` observes, finds and acts within that one
//! process rather than taking a reference from an earlier `find`: a reference
//! into a session that has exited would point at nothing.
use aad_control::{
    background::{self, Execution},
    truncation::{self, Truncation},
    Action, Expect, Locator, Operation, PointFailureStage, Policy, Request, Response, Session,
    View, ViewMode,
};
use clap::{Args, Subcommand};
use serde_json::{json, Map, Value};
use std::borrow::Cow;
use std::path::PathBuf;

use crate::{failure, EXIT_FAILED, EXIT_OK, EXIT_USAGE};

#[path = "browser_record/open_picker.rs"]
pub(crate) mod open_picker;

/// Observation can be slow on a large window; the protocol allows up to 30 s.
const TIMEOUT_MS: u64 = 30_000;

#[derive(Args)]
pub struct AppsArgs {
    /// Only list resources whose name contains this text.
    #[arg(long)]
    title: Option<String>,
    /// Only list resources belonging to a process whose name contains this text.
    #[arg(long)]
    process: Option<String>,
}

#[derive(Args)]
pub struct ResourceArgs {
    /// Observe only this unique HTML container id in the selected browser frame.
    #[arg(long)]
    scope_id: Option<String>,
    /// The window or application, from `aad apps`: its resource id, a unique
    /// prefix of the id's hash, or the window id printed beside it.
    resource: String,
    /// Maximum elements to capture (1..2000).
    #[arg(long, default_value_t = 1000)]
    max_nodes: usize,
}

#[derive(Args)]
pub struct OutlineArgs {
    #[command(flatten)]
    at: ResourceArgs,
    /// Maximum elements to report (1..500).
    #[arg(long, default_value_t = 80)]
    limit: usize,
    /// Only list one region, named as `aad overview` reports it (Windows).
    #[arg(long)]
    region: Option<String>,
    /// Stop after roughly this many characters (500..200000, default 20000).
    ///
    /// `--limit` counts elements, which does not bound the answer's size:
    /// elements run from 169 to 4890 characters, and 500 of them reached 188147
    /// on one window here.
    #[arg(long)]
    max_characters: Option<usize>,
    /// Write the listing to this file instead of standard output, with the
    /// largest limits the session allows.
    #[arg(long)]
    out: Option<PathBuf>,
}

/// How to pick one element. `--role`, `--name` and `--locator` with those two
/// fields work everywhere; the rest are evaluated by the Windows driver and
/// refused elsewhere rather than ignored.
#[derive(Args, Default)]
pub struct LocatorArgs {
    /// Match the element's role, for example Button.
    #[arg(long)]
    role: Option<String>,
    /// Match the element's name.
    #[arg(long)]
    name: Option<String>,
    /// Match the element's automation id (Windows).
    #[arg(long)]
    automation_id: Option<String>,
    /// Match names and ids by substring instead of exactly (Windows).
    #[arg(long)]
    contains: bool,
    /// Match only password fields, or only non-password ones (Windows).
    ///
    /// Password fields often carry no stable name, so this is frequently the
    /// only way to address one.
    #[arg(long)]
    protected: Option<bool>,
    /// Which one to take when several match: a number from 1, `first` or `last` (Windows).
    ///
    /// Counted down the screen and then across, over the whole window
    /// including its frame -- pair it with `--in` or `--near` to count inside a
    /// region instead.
    #[arg(long)]
    nth: Option<String>,
    /// Find it beside another element, named here (Windows).
    #[arg(long, value_name = "NAME")]
    near: Option<String>,
    /// Which side of `--near` to look on: left, right, above, below.
    #[arg(long, requires = "near")]
    side: Option<String>,
    /// Ignore anything further than this many pixels from `--near`.
    #[arg(long, requires = "near")]
    within: Option<i32>,
    /// Search only inside the container with this name (Windows; Linux AT-SPI).
    ///
    /// On Linux AT-SPI the name matches exactly and the container must be the
    /// only one in scope. Deliberately not `--within`, which is already a
    /// distance from `--near`.
    #[arg(long = "in", value_name = "NAME")]
    inside: Option<String>,
    /// Narrow `--in` to a container of this role (Windows; Linux AT-SPI exact).
    #[arg(long = "in-role", requires = "inside", value_name = "ROLE")]
    inside_role: Option<String>,
    /// The whole locator as JSON, for shapes the flags cannot express.
    #[arg(long, value_name = "JSON", conflicts_with_all = ["role", "name", "automation_id", "nth", "near", "inside", "protected", "contains"])]
    locator: Option<String>,
}

#[derive(Args)]
pub struct FindArgs {
    #[command(flatten)]
    at: ResourceArgs,
    #[command(flatten)]
    locator: LocatorArgs,
    /// Report absence as `found: false` instead of failing, to ask whether
    /// something is gone.
    #[arg(long)]
    optional: bool,
}

#[derive(Args)]
pub struct Pick {
    /// After dispatch, wait for this JSON locator to appear. Never replay input.
    #[arg(long, value_name = "JSON")]
    verify: Option<String>,
    #[command(flatten)]
    at: ResourceArgs,
    #[command(flatten)]
    locator: LocatorArgs,
}

#[derive(Args, Default)]
pub struct Position {
    /// Horizontal position inside the element, 0.0..1.0 (with --fy).
    #[arg(long, requires = "fy")]
    fx: Option<f64>,
    /// Vertical position inside the element, 0.0..1.0 (with --fx).
    #[arg(long, requires = "fx")]
    fy: Option<f64>,
}

#[derive(Args)]
pub struct ClickArgs {
    #[command(flatten)]
    pick: Pick,
    /// left (default), right or middle.
    #[arg(long, value_parser = ["left", "right", "middle"])]
    button: Option<String>,
    /// 1 (default) or 2 for a double click.
    #[arg(long)]
    count: Option<u8>,
    #[command(flatten)]
    at: Position,
    /// Use a timed physical single left click on an observed X11 button.
    #[arg(long)]
    human: bool,
    /// Timed click speed from 0.5 to 2 (default 1).
    #[arg(long, requires = "human")]
    speed: Option<f64>,
    /// Reproduce the timed click plan for the same start and target geometry.
    #[arg(long, requires = "human")]
    seed: Option<u32>,
    /// Keep the button down for this many milliseconds (1..5000).
    #[arg(long)]
    hold_ms: Option<u64>,
}

#[derive(Args)]
pub struct FillArgs {
    #[command(flatten)]
    pick: Pick,
    /// The value to set.
    #[arg(long)]
    value: String,
}

#[derive(Args)]
pub struct TextArgs {
    #[command(flatten)]
    pick: Pick,
    /// The text to type.
    #[arg(long)]
    text: String,
    /// Input encoding: unicode (default) or layout-aware keys.
    #[arg(long, value_parser = ["unicode", "keys"], default_value = "unicode")]
    mode: String,
    /// Fixed milliseconds between character keystrokes (Linux X11 only).
    #[arg(long, conflicts_with = "human", value_parser = clap::value_parser!(u32).range(i64::from(aad_control::MIN_TYPE_INTERVAL_MS)..=i64::from(aad_control::MAX_TYPE_INTERVAL_MS)))]
    interval_ms: Option<u32>,
    /// Use seeded typing rhythm and hold each key (Linux X11 only).
    #[arg(long)]
    human: bool,
    /// Typing speed multiplier, 0.5–2 (default 1).
    #[arg(long, requires = "human", value_parser = typing_speed)]
    speed: Option<f64>,
    /// Reproduce the timing schedule with this unsigned 32-bit seed.
    #[arg(long, requires = "human")]
    seed: Option<u32>,
    /// Allow an occasional corrected typo (5%) in a provable single-line field with --mode keys and ASCII text.
    #[arg(long, requires = "human")]
    typo_correction: bool,
}

fn typing_speed(value: &str) -> Result<f64, &'static str> {
    value
        .parse()
        .ok()
        .filter(|speed| {
            (aad_control::MIN_TYPING_SPEED..=aad_control::MAX_TYPING_SPEED).contains(speed)
        })
        .ok_or("speed must be 0.5..=2")
}

#[derive(Args)]
pub struct SelectArgs {
    #[command(flatten)]
    pick: Pick,
    /// Exact label from the observed options. Browsers also accept a value.
    #[arg(long, value_parser = option_label)]
    option: String,
}

fn option_label(label: &str) -> Result<String, &'static str> {
    if label.trim().is_empty()
        || label.chars().count() > 1024
        || label.chars().any(char::is_control)
    {
        return Err("option must be a nonblank label of up to 1024 characters without controls");
    }
    Ok(label.to_owned())
}

#[derive(Args)]
pub struct CheckArgs {
    #[command(flatten)]
    pick: Pick,
    /// Desired state. An already matching checkbox is left alone.
    #[arg(long, action = clap::ArgAction::Set, required = true)]
    checked: bool,
}

#[derive(Args)]
pub struct KeyArgs {
    #[command(flatten)]
    pick: Pick,
    /// The combination, comma-separated: modifiers then one key, e.g.
    /// `ctrl,c`, `f5`, `shift,end`.
    #[arg(long, value_name = "KEYS")]
    keys: String,
}

#[derive(Args)]
pub struct ScrollArgs {
    #[command(flatten)]
    pick: Pick,
    /// up, down, left or right.
    #[arg(long, value_parser = ["up", "down", "left", "right"])]
    direction: String,
    /// Wheel notches, 1..30 (default 3).
    #[arg(long)]
    notches: Option<u8>,
    #[command(flatten)]
    at: Position,
    /// Use individually revalidated, timed wheel detents on X11.
    #[arg(long)]
    human: bool,
    /// Scale wheel intervals from 0.5 to 2 (default 1).
    #[arg(long, requires = "human")]
    speed: Option<f64>,
    /// Reproduce the wheel timing plan with a 32-bit seed.
    #[arg(long, requires = "human")]
    seed: Option<u32>,
}

#[derive(Args)]
pub struct HoverArgs {
    #[command(flatten)]
    pick: Pick,
    /// How long to rest, 1..5000 ms (default 500).
    #[arg(long)]
    ms: Option<u32>,
    #[command(flatten)]
    at: Position,
}

#[derive(Args)]
pub struct DragArgs {
    #[command(flatten)]
    pick: Pick,
    /// The destination's name.
    #[arg(long, value_name = "NAME")]
    to_name: Option<String>,
    /// The destination's role.
    #[arg(long, value_name = "ROLE")]
    to_role: Option<String>,
    /// The destination's whole locator as JSON.
    #[arg(long, value_name = "JSON", conflicts_with_all = ["to_name", "to_role"])]
    to_locator: Option<String>,
    /// Which button to hold. Defaults to left.
    #[arg(long, value_parser = ["left", "right", "middle"])]
    button: Option<String>,
    #[command(flatten)]
    at: Position,
    /// Horizontal release position inside the destination (with --to-fy).
    #[arg(long, requires = "to_fy")]
    to_fx: Option<f64>,
    /// Vertical release position inside the destination (with --to-fx).
    #[arg(long, requires = "to_fx")]
    to_fy: Option<f64>,
    /// Use a human-like physical drag on an observed X11 window.
    #[arg(long)]
    human: bool,
    /// Human drag speed from 0.5 to 2 (default 1).
    #[arg(long, requires = "human")]
    speed: Option<f64>,
    /// Reproduce the human drag plan for the same start and endpoint geometry.
    #[arg(long, requires = "human")]
    seed: Option<u32>,
}

#[derive(Subcommand)]
pub enum DoCommand {
    /// Select granted files in an already-open Chromium file chooser.
    ChooseFiles(open_picker::Args),
    /// Give an element keyboard focus.
    Focus(Pick),
    /// Activate an element's default action.
    Invoke(Pick),
    /// Click an element; right, middle, double or off-centre with the options.
    Click(ClickArgs),
    /// Replace an element's value. Background fills in X11 and visible Chromium text fields require a complete unchanged value.
    Fill(FillArgs),
    /// Set an observed checkbox to an explicit state.
    Check(CheckArgs),
    /// Select an observed option without opening the list.
    Select(SelectArgs),
    /// Type text into an element.
    TypeText(TextArgs),
    /// Press a key combination on an element, e.g. ctrl,c or f5.
    Key(KeyArgs),
    /// Scroll the wheel over an element.
    Scroll(ScrollArgs),
    /// Rest the pointer over an element.
    Hover(HoverArgs),
    /// Drag one element onto another.
    Drag(DragArgs),
}

#[derive(Args)]
pub struct DoArgs {
    /// background: refuse the action, before anything is sent, if it would
    /// take the pointer, the keyboard focus, the front window or the clipboard
    /// from the person at this computer.
    #[arg(long, global = true, value_name = "foreground|background")]
    execution: Option<Execution>,
    #[command(subcommand)]
    command: DoCommand,
}

type Outcome = Result<Value, (Value, u8)>;

fn usage(message: impl AsRef<str>) -> (Value, u8) {
    (
        failure("CLI.INVALID_ARGUMENTS", message.as_ref(), None),
        EXIT_USAGE,
    )
}

/// One session for one command.
struct Desk {
    session: Session,
}

impl Desk {
    /// With `AAD_CDP_PORT` set, the browser on that loopback debug port is a
    /// target too, e.g. one `aad browser-record start --browser` launched.
    fn open(allow_input: bool) -> Self {
        Self::open_as(allow_input, None)
    }

    fn open_as(allow_input: bool, execution: Option<Execution>) -> Self {
        let port = std::env::var("AAD_CDP_PORT")
            .ok()
            .and_then(|port| port.trim().parse::<u16>().ok())
            .filter(|port| *port != 0);
        Self {
            session: Session::native_with_browser(
                Policy {
                    allow_input,
                    execution: crate::execution::floor(execution),
                    ..Default::default()
                },
                port,
            ),
        }
    }

    fn call(&self, operation: Operation) -> Outcome {
        let mut request = Request::new(Some(self.session.id().to_string()), operation);
        request.timeout_ms = TIMEOUT_MS;
        control_outcome(self.session.execute(&request))
    }

    fn targets(&self) -> Outcome {
        self.call(Operation::Targets { provider: None })
    }

    /// The resource a person named: its id, a unique prefix of its hash, or
    /// the platform's own window id.
    fn resolve(&self, given: &str) -> Result<String, (Value, u8)> {
        let listed = self.targets()?;
        let resources = listed["resources"].as_array().cloned().unwrap_or_default();
        let id = |r: &Value| r["resource_id"].as_str().unwrap_or_default().to_string();
        if let Some(exact) = resources
            .iter()
            .find(|r| id(r) == given || r["metadata"]["window_id"].as_str() == Some(given))
        {
            return Ok(id(exact));
        }
        let matches: Vec<_> = if given.len() >= 4 {
            resources
                .iter()
                .filter(|r| {
                    let id = id(r);
                    let hash = id.rsplit(':').next().unwrap_or_default();
                    hash.starts_with(given) || id.starts_with(given)
                })
                .collect()
        } else {
            Vec::new()
        };
        match matches.as_slice() {
            [one] => Ok(id(one)),
            [] => Err((
                failure(
                    "CONTROL.TARGET_UNKNOWN",
                    &format!("no window or application matches {given:?}"),
                    Some(
                        json!({"hint": hint("CONTROL.TARGET_UNKNOWN", &Value::Null), "unavailable": listed["unavailable"]}),
                    ),
                ),
                EXIT_FAILED,
            )),
            several => Err((
                failure(
                    "CLI.AMBIGUOUS_RESOURCE",
                    &format!(
                        "{} resources start with {given:?}; give more of the id",
                        several.len()
                    ),
                    Some(
                        json!({"candidates": several.iter().map(|r| json!({"resource_id": r["resource_id"], "name": r["name"]})).collect::<Vec<_>>()}),
                    ),
                ),
                EXIT_USAGE,
            )),
        }
    }

    fn observe(&self, at: &ResourceArgs, mut view: View) -> Outcome {
        view.scope_id = at.scope_id.clone();
        let resource_id = self.resolve(&at.resource)?;
        self.call(Operation::Observe {
            resource_id,
            max_nodes: at.max_nodes,
            view,
        })
    }

    fn find(&self, observation: &Value, locator: Locator, expect: Expect) -> Outcome {
        self.call(Operation::Find {
            observation_id: observation["observation_id"]
                .as_str()
                .unwrap_or_default()
                .into(),
            locator: Box::new(locator),
            expect,
        })
    }
}

fn control_outcome(response: Response) -> Outcome {
    let point_failure_stage = response.point_failure_stage();
    match (response.data, response.error) {
        (Some(data), _) => Ok(data),
        (None, error) => {
            let mut error = error.unwrap_or_else(|| json!({"code": "CONTROL.UNKNOWN"}));
            let guidance = match point_failure_stage {
                Some(PointFailureStage::BeforeDispatch) => Some(
                    "The center-point hit could not be confirmed inside the target; no input was sent. \
Run `aad describe` again and narrow the locator to a specific leaf, or scroll and retry. \
Use a keyboard action only if the target offers it."
                        .into(),
                ),
                Some(PointFailureStage::AfterDispatch) => Some(
                    "The drag stopped after input dispatch started because an endpoint could no \
longer be confirmed. Check details.input_progress.delivered and details.input_progress.released \
when present. Run `aad describe` to observe the drag source and target again and verify the \
result before deciding whether to retry."
                        .into(),
                ),
                None => error["code"]
                    .as_str()
                    .and_then(|code| hint(code, &error["details"])),
            };
            if let Some(guidance) = guidance {
                error["hint"] = json!(guidance);
            }
            Err((json!({"status": "error", "error": error}), EXIT_FAILED))
        }
    }
}

/// What the CLI user can do about a failure, in this command line's terms.
fn hint(code: &str, details: &Value) -> Option<Cow<'static, str>> {
    if details["layer"] == "option" {
        return Some("Use `aad find` on the combo box. --option must match one enabled label exactly. Repeated labels cannot be selected by index.".into());
    }
    if code == "CONTROL.OBSERVATION_TRUNCATED" {
        return Some(truncation_hint(details).into());
    }
    Some(Cow::Borrowed(match code {
        "DRIVER.ACTION_FAILED" if details["application_responding"] == false => {
            "Reading application properties timed out. Wait, run `aad apps` to confirm the same \
process and resource ID, then read it with `aad snapshot <resource_id>`."
        }
        "DRIVER.FILL_CONFLICT" | "CONTROL.FILL_CONFLICT" => {
            "Do not retry automatically. Review the current field and confirm that replacement is intended."
        }
        "CONTROL.STALE_TARGET" | "DRIVER.STALE_HANDLE" => {
            "The interface changed while the command ran. Run it again."
        }
        "DRIVER.AMBIGUOUS_MATCH" => {
            "Several elements matched; details.candidates lists them. Narrow it with --in \
(the container) or --near (a neighbouring label), and --nth only when position is all \
that tells them apart."
        }
        // CONTROL.AMBIGUOUS is shared by browser and portable native find
        // (including AX). Each CLI command observes anew, so a node_id from
        // this command cannot safely select a candidate in the next command.
        // A Linux AT-SPI reply also names the failing layer, so the hint can
        // point at a copyable container filter instead.
        code if aad_control::is_ambiguous(code) => match details["layer"].as_str() {
            // The leaf repeated inside the container the caller already named.
            Some("target") if !details["within"].is_null() => {
                "The named container still holds several matching elements. Tighten --role \
and --name, or use a persistent `aad control serve` session: observe there, then select \
a candidate using node_id and observation_id from that same observation."
            }
            // The leaf repeated across the scope; each candidate carries its
            // nearest named ancestor, so the caller can copy that as --in.
            Some("target") => {
                "Several elements matched; details.candidates lists them with their nearest \
named ancestor. Copy that container into --in '<ancestor.name>' (add --in-role \
<ancestor.role> when container names repeat), or use a persistent `aad control serve` \
session and select by node_id from the same observation."
            }
            // The container filter itself matched several elements.
            Some("container") => {
                "The container name matched several elements. Add --in-role <role> to --in, \
or choose a more specific container name; if containers still repeat, use a persistent \
`aad control serve` session and select by node_id."
            }
            _ => {
                "Several elements matched; details.candidates lists them. Use --role and --name \
for an exact match. If those fields cannot distinguish the candidates, use a persistent \
`aad control serve` or MCP session: observe there, then select a candidate using node_id \
and observation_id from that same observation. Do not reuse node_id across CLI commands; \
each command takes a new observation."
            }
        },
        "CONTROL.NOT_FOUND" | "DRIVER.NOT_FOUND" => {
            "Nothing matched. `aad describe` shows what is there; `aad find --optional` asks \
whether something is gone."
        }
        // The element offers the action; the X11 keyboard state cannot express it.
        "DRIVER.ACTION_UNSUPPORTED" if details["helper_code"] == "unsupported_keyboard_mapping" => {
            "The current keyboard layout group and lock state cannot produce this key or text, \
so nothing was sent. aad never switches the layout or Caps Lock itself: switch to a layout \
that has the key, or type text with the default unicode mode."
        }
        "CONTROL.ACTION_UNSUPPORTED" | "DRIVER.ACTION_UNSUPPORTED" => {
            "The element does not offer that action; `aad find` lists its capabilities."
        }
        background::UNAVAILABLE => match details["background_actions"].as_array() {
            Some(actions) if !actions.is_empty() => {
                "Nothing was sent. details.background_actions lists what this element takes \
without disturbing the person."
            }
            _ => {
                "Nothing was sent. This element takes nothing that leaves the person undisturbed; \
run it without --execution background when they can spare the screen."
            }
        },
        background::INTERRUPTED => {
            "The action was carried out, then its window came to the front. Do not run it \
again; `aad describe` shows the result."
        }
        "CONTROL.LOCATOR_UNSUPPORTED" => {
            "This platform matches --role and --name exactly; Linux AT-SPI also accepts \
--in and --in-role. Drop the other extended flags."
        }
        "CONTROL.VIEW_UNSUPPORTED" => {
            "Regions are computed for Windows windows only; use `aad describe` without --region."
        }
        "CONTROL.TARGET_UNKNOWN" => "Run `aad apps` and pass one of the resource ids it lists.",
        "DRIVER.UNAVAILABLE"
            if details["helper"] == "aad-linux-capture-helper"
                && details["environment"] == "AAD_LINUX_CAPTURE_HELPER" =>
        {
            "In an X11 session, use the Linux release package with `aad-linux-capture-helper` \
alongside `aad`, or run `plugins/linux_atspi/build_x11_capture_helper.sh` from the repository \
root for a source build. Set `AAD_LINUX_CAPTURE_HELPER` to use a trusted helper path."
        }
        _ => return None,
    }))
}

/// A truncated capture, by the limit it hit. Each command captures the whole
/// window afresh, so only a persistent session can root a capture lower.
fn truncation_hint(details: &Value) -> String {
    let found = Truncation::from_details(details);
    let mut steps = vec![found.facts()];
    let scoped =
        "Use a persistent `aad control serve` or MCP session: observe, observe again with \
view.scope_target set to an observed node that contains the element, and act on a target from \
that capture.";
    if found.needs_scope() {
        let flag = if found.max_depth.is_some() {
            "a larger --max-nodes does not lift max_depth"
        } else {
            "--max-nodes is already at its 2000 maximum"
        };
        steps.push(format!(
            "Each `aad` command captures the whole window and cannot start lower, and {flag}. \
{scoped} {}",
            truncation::WINDOW_ACTION
        ));
    } else if found.max_nodes.is_some() {
        steps.push("Raise --max-nodes (up to 2000).".into());
    }
    if found.unstable {
        steps.push("Run the command again once the window stops changing.".into());
    }
    if found.unexplained && steps.len() == 1 {
        steps.push(format!(
            "Run the command again. If it stays incomplete, narrow a browser page with --scope-id; \
for a desktop window, {}",
            scoped.replacen("Use", "use", 1)
        ));
    }
    steps.join(" ")
}

impl LocatorArgs {
    fn build(&self) -> Result<Locator, (Value, u8)> {
        let value = if let Some(raw) = &self.locator {
            serde_json::from_str::<Value>(raw)
                .map_err(|error| usage(format!("--locator is not valid JSON: {error}")))?
        } else {
            let mut locator = Map::new();
            let mut put = |key: &str, value: Value| {
                locator.insert(key.into(), value);
            };
            if let Some(role) = &self.role {
                put("role", json!(role));
            }
            if let Some(name) = &self.name {
                put("name", json!(name));
            }
            if let Some(id) = &self.automation_id {
                put("automation_id", json!(id));
            }
            if let Some(protected) = self.protected {
                put("states", json!({"protected": protected}));
            }
            if self.contains {
                put("match", json!("contains"));
            }
            if let Some(nth) = &self.nth {
                // A number if it looks like one, so `--nth 2` and `--nth last`
                // both reach the driver in the shape it expects.
                put(
                    "nth",
                    nth.parse::<u64>().map_or_else(|_| json!(nth), |n| json!(n)),
                );
            }
            if let Some(near) = &self.near {
                let mut relation = json!({"anchor": {"name": near}});
                if let Some(side) = &self.side {
                    relation["direction"] = json!(side);
                }
                if let Some(within) = self.within {
                    relation["within"] = json!(within);
                }
                put("near", relation);
            }
            if let Some(inside) = &self.inside {
                let mut container = json!({"name": inside});
                if let Some(role) = &self.inside_role {
                    container["role"] = json!(role);
                }
                put("within", container);
            }
            Value::Object(locator)
        };
        let locator: Locator = serde_json::from_value(value)
            .map_err(|error| usage(format!("not a usable locator: {error}")))?;
        if locator.is_empty() {
            return Err(usage(
                "give at least one of --role, --name, --automation-id, --protected, --nth, --near, --in or --locator",
            ));
        }
        Ok(locator)
    }
}

impl Position {
    fn fraction(&self) -> Value {
        match (self.fx, self.fy) {
            (Some(fx), Some(fy)) => json!({"fx": fx, "fy": fy}),
            _ => Value::Null,
        }
    }
}

/// Drop what only means something inside the session that just ended.
fn public(node: &Value) -> Value {
    let mut node = node.clone();
    if let Some(object) = node.as_object_mut() {
        object.remove("target");
    }
    node
}

fn finish(outcome: Outcome) -> (Value, u8) {
    match outcome {
        Ok(value) => (value, EXIT_OK),
        Err(failed) => failed,
    }
}

pub fn apps(args: &AppsArgs) -> (Value, u8) {
    let desk = Desk::open(false);
    finish(desk.targets().map(|listed| {
        let contains = |value: &Value, wanted: &Option<String>| match wanted {
            None => true,
            Some(wanted) => value
                .as_str()
                .is_some_and(|actual| actual.to_lowercase().contains(&wanted.to_lowercase())),
        };
        let apps: Vec<Value> = listed["resources"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|r| {
                let process = r["metadata"]
                    .get("process_name")
                    .or_else(|| r["metadata"].get("name"))
                    .cloned()
                    .unwrap_or(Value::Null);
                contains(&r["name"], &args.title) && contains(&process, &args.process)
            })
            .collect();
        json!({"count": apps.len(), "apps": apps, "unavailable": listed["unavailable"]})
    }))
}

pub fn describe(args: &OutlineArgs) -> (Value, u8) {
    let desk = Desk::open(false);
    let to_file = args.out.is_some();
    let view = View {
        scope_id: args.at.scope_id.clone(),
        scope_target: None,
        mode: ViewMode::Outline,
        region: args.region.clone(),
        limit: Some(if to_file {
            aad_control::MAX_OUTLINE_LIMIT
        } else {
            args.limit
        }),
        max_characters: if to_file {
            Some(aad_control::MAX_OUTLINE_CHARACTERS)
        } else {
            args.max_characters
        },
    };
    match (desk.observe(&args.at, view), &args.out) {
        (Ok(answer), Some(path)) => crate::write_listing(&answer, path, args.max_characters),
        (outcome, _) => finish(outcome),
    }
}

pub fn overview(args: &ResourceArgs) -> (Value, u8) {
    let view = View {
        mode: ViewMode::Overview,
        ..Default::default()
    };
    finish(Desk::open(false).observe(args, view))
}

pub fn snapshot(args: &ResourceArgs) -> (Value, u8) {
    finish(Desk::open(false).observe(args, View::default()))
}

pub fn find(args: &FindArgs) -> (Value, u8) {
    let locator = match args.locator.build() {
        Ok(locator) => locator,
        Err(failed) => return failed,
    };
    let desk = Desk::open(false);
    let expect = if args.optional {
        Expect::Optional
    } else {
        Expect::One
    };
    finish(
        desk.observe(&args.at, View::default())
            .and_then(|observed| desk.find(&observed, locator, expect))
            .map(|mut found| {
                if let Some(object) = found.as_object_mut() {
                    object.remove("target");
                    object.remove("observation_id");
                }
                if let Some(node) = found.get("node").map(public) {
                    found["node"] = node;
                }
                found
            }),
    )
}

#[derive(Args)]
pub struct CaptureArgs {
    #[command(flatten)]
    pick: Pick,
    /// Where to write the PNG.
    #[arg(long, value_name = "FILE")]
    out: std::path::PathBuf,
}

/// Write a PNG of one element; `digest` changes when what it shows changes.
pub fn capture(args: &CaptureArgs) -> (Value, u8) {
    let locator = match args.pick.locator.build() {
        Ok(locator) => locator,
        Err(failed) => return failed,
    };
    let desk = Desk::open(false);
    finish(
        desk.observe(&args.pick.at, View::default())
            .and_then(|observed| desk.find(&observed, locator, Expect::One))
            .and_then(|found| {
                let target = serde_json::from_value(found["target"].clone())
                    .map_err(|e| usage(format!("no target: {e}")))?;
                desk.call(Operation::Capture { target })
            })
            .and_then(|mut shot| {
                let data = shot
                    .as_object_mut()
                    .and_then(|fields| fields.remove("data"))
                    .unwrap_or_default();
                let bytes = decode_base64(data.as_str().unwrap_or_default())
                    .ok_or_else(|| usage("the screenshot was not valid base64"))?;
                std::fs::write(&args.out, bytes)
                    .map_err(|e| usage(format!("could not write {}: {e}", args.out.display())))?;
                shot["path"] = json!(args.out.display().to_string());
                Ok(shot)
            }),
    )
}

fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let value = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let clean: Vec<u8> = text.bytes().filter(|c| !c.is_ascii_whitespace()).collect();
    let mut bytes = Vec::with_capacity(clean.len() / 4 * 3);
    for chunk in clean.chunks(4) {
        let digits: Vec<u8> = chunk
            .iter()
            .take_while(|c| **c != b'=')
            .map(|c| value(*c))
            .collect::<Option<_>>()?;
        let mut word = 0u32;
        for (index, digit) in digits.iter().enumerate() {
            word |= u32::from(*digit) << (18 - 6 * index);
        }
        bytes.extend_from_slice(&word.to_be_bytes()[1..digits.len().max(1)]);
    }
    Some(bytes)
}

/// The action and the element it applies to, still to be resolved.
fn plan(command: &DoCommand) -> Result<(&Pick, Value, Option<Locator>), (Value, u8)> {
    let (pick, mut action, to) = match command {
        DoCommand::ChooseFiles(_) => unreachable!("choose-files has a native dialog target"),
        DoCommand::Focus(pick) => (pick, json!({"type": "focus"}), None),
        DoCommand::Invoke(pick) => (pick, json!({"type": "invoke"}), None),
        DoCommand::Select(args) => (
            &args.pick,
            json!({"type": "select", "option": args.option}),
            None,
        ),
        DoCommand::Check(args) => (
            &args.pick,
            json!({"type": "check", "checked": args.checked}),
            None,
        ),
        DoCommand::Click(args) => {
            if args.speed.is_some_and(|speed| {
                !(aad_control::ClickTiming::MIN_SPEED..=aad_control::ClickTiming::MAX_SPEED)
                    .contains(&speed)
            }) {
                return Err(usage("speed must be in 0.5..2"));
            }
            let timing = args.human.then_some(aad_control::ClickTiming {
                seed: args.seed,
                speed: args.speed,
            });
            (
                &args.pick,
                json!({"type": "click", "button": args.button, "count": args.count,
                    "fraction": args.at.fraction(), "hold_ms": args.hold_ms, "input_timing": timing}),
                None,
            )
        }
        DoCommand::Fill(args) => (
            &args.pick,
            json!({"type": "fill", "value": args.value}),
            None,
        ),
        DoCommand::TypeText(args) => {
            let mut action = json!({"type": "type_text", "text": args.text, "mode": args.mode});
            let timing = if args.human {
                Some(aad_control::InputTiming::Timed {
                    speed: args.speed,
                    seed: args.seed,
                    typo_correction: args.typo_correction.then_some(true),
                })
            } else {
                args.interval_ms
                    .map(|interval_ms| aad_control::InputTiming::Fixed { interval_ms })
            };
            if let Some(timing) = timing {
                timing
                    .validate_text(args.mode == "keys", &args.text)
                    .map_err(usage)?;
                action["input_timing"] = json!(timing);
            }
            (&args.pick, action, None)
        }
        DoCommand::Key(args) => {
            // Empty segments are dropped so a stray comma is not a blank key.
            let keys: Vec<&str> = args
                .keys
                .split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .collect();
            (&args.pick, json!({"type": "key", "keys": keys}), None)
        }
        DoCommand::Scroll(args) => {
            if args.speed.is_some_and(|speed| {
                !(aad_control::ClickTiming::MIN_SPEED..=aad_control::ClickTiming::MAX_SPEED)
                    .contains(&speed)
            }) {
                return Err(usage("speed must be in 0.5..2"));
            }
            let timing = args.human.then_some(aad_control::ClickTiming {
                seed: args.seed,
                speed: args.speed,
            });
            (
                &args.pick,
                json!({"type": "scroll", "direction": args.direction, "notches": args.notches,
                    "fraction": args.at.fraction(), "input_timing": timing}),
                None,
            )
        }
        DoCommand::Hover(args) => (
            &args.pick,
            json!({"type": "hover", "ms": args.ms, "fraction": args.at.fraction()}),
            None,
        ),
        DoCommand::Drag(args) => {
            if args
                .speed
                .is_some_and(|speed| !(0.5..=2.0).contains(&speed))
            {
                return Err(usage("speed must be in 0.5..2"));
            }
            let timing = args.human.then_some(aad_control::ClickTiming {
                seed: args.seed,
                speed: args.speed,
            });
            let to = if let Some(raw) = &args.to_locator {
                serde_json::from_str::<Value>(raw)
                    .map_err(|error| usage(format!("--to-locator is not valid JSON: {error}")))?
            } else {
                let mut to = Map::new();
                if let Some(name) = &args.to_name {
                    to.insert("name".into(), json!(name));
                }
                if let Some(role) = &args.to_role {
                    to.insert("role".into(), json!(role));
                }
                Value::Object(to)
            };
            let to: Locator = serde_json::from_value(to)
                .map_err(|error| usage(format!("not a usable destination: {error}")))?;
            if to.is_empty() {
                return Err(usage(
                    "drag needs a destination: --to-name, --to-role or --to-locator",
                ));
            }
            let to_fraction = match (args.to_fx, args.to_fy) {
                (Some(fx), Some(fy)) => json!({"fx": fx, "fy": fy}),
                _ => Value::Null,
            };
            (
                &args.pick,
                json!({"type": "drag", "button": args.button, "fraction": args.at.fraction(), "to_fraction": to_fraction, "input_timing": timing}),
                Some(to),
            )
        }
    };
    if let Some(object) = action.as_object_mut() {
        object.retain(|_, value| !value.is_null());
    }
    Ok((pick, action, to))
}

pub fn act(args: &DoArgs) -> (Value, u8) {
    let command = &args.command;
    if let DoCommand::ChooseFiles(args) = command {
        return open_picker::choose(args);
    }
    let (pick, mut action, to) = match plan(command) {
        Ok(planned) => planned,
        Err(failed) => return failed,
    };
    let locator = match pick.locator.build() {
        Ok(locator) => locator,
        Err(failed) => return failed,
    };
    // Typed now with a placeholder destination, so a malformed action is a
    // usage error before anything on screen is touched.
    let mut check = action.clone();
    if to.is_some() {
        check["to"] =
            json!({"session_id": "", "resource_id": "", "observation_id": "", "node_id": ""});
    }
    if let Err(error) = serde_json::from_value::<Action>(check) {
        return usage(format!("not a usable action: {error}"));
    }

    // Running `aad do` is the person's own grant of input.
    let desk = Desk::open_as(true, args.execution);
    let outcome = (|| {
        let observed = desk.observe(&pick.at, View::default())?;
        let found = desk.find(&observed, locator, Expect::One)?;
        if let Some(to) = to {
            let destination = desk.find(&observed, to, Expect::One)?;
            action["to"] = destination["target"].clone();
        }
        let action: Action =
            serde_json::from_value(action).map_err(|error| usage(error.to_string()))?;
        let result = desk.call(Operation::Act {
            verify: pick
                .verify
                .as_ref()
                .map(|value| serde_json::from_str(value))
                .transpose()
                .map_err(|error| usage(format!("invalid verification locator: {error}")))?,
            target: serde_json::from_value(found["target"].clone())
                .map_err(|error| usage(error.to_string()))?,
            action,
        })?;
        Ok(json!({"acted_on": public(&found["node"]), "result": result}))
    })();
    finish(outcome)
}

#[derive(Args)]
pub struct RecordArgs {
    /// The window or application to watch, as for `aad describe`.
    resource: String,
    /// How long to record for, in seconds (1..600; default 15).
    ///
    /// A command-line session has no other way to be told "stop now": the
    /// process stays alive to hold the watch, then reports. With
    /// `--until-stdin-closes` this is only the longest it may run (up to 3600,
    /// default 3600).
    #[arg(long)]
    seconds: Option<u64>,
    /// Stop as soon as standard input closes, for a host that starts the
    /// recording and ends it when the person says they are done.
    #[arg(long)]
    until_stdin_closes: bool,
    /// Save the steps as a named recording and workflow, ready for `aad run`.
    ///
    /// The steps name the application by process or title and each element by
    /// locator, never by an id that only exists in this session, so the saved
    /// workflow replays later, on this or another machine of the same kind.
    #[arg(long, value_name = "NAME")]
    save: Option<String>,
    /// Replace an existing recording of that name.
    #[arg(long)]
    overwrite: bool,
}

fn automation(error: aad_core::AutomationError) -> (Value, u8) {
    let mut error = error.to_json();
    if let Some(hint) = error["code"]
        .as_str()
        .and_then(|code| hint(code, &error["details"]))
    {
        error["hint"] = json!(hint);
    }
    (json!({"status": "error", "error": error}), EXIT_FAILED)
}

/// The longest a recording may run, in seconds.
fn record_limit(seconds: Option<u64>, until_stdin_closes: bool) -> u64 {
    match (seconds, until_stdin_closes) {
        (Some(seconds), false) => seconds.clamp(1, 600),
        (None, false) => 15,
        (Some(seconds), true) => seconds.clamp(1, 3600),
        (None, true) => 3600,
    }
}

/// Watch a window for a while and report, or save, what was done in it.
pub fn record(args: &RecordArgs) -> (Value, u8) {
    use aad_control::{recording::Recording, steps};
    let desk = Desk::open(false);
    let outcome = (|| {
        if let Some(name) = &args.save {
            may_save(name, args.overwrite).map_err(usage)?;
        }
        let resource_id = desk.resolve(&args.resource)?;
        let listed = desk.targets()?;
        let all = listed["resources"].as_array().cloned().unwrap_or_default();
        let resource = all
            .iter()
            .find(|r| r["resource_id"] == resource_id.as_str())
            .cloned()
            .ok_or_else(|| usage("the window closed"))?;
        let app = steps::describe(&resource, &all);
        let seconds = record_limit(args.seconds, args.until_stdin_closes);
        let closed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut recording =
            Recording::start(&desk.session, &resource, app.clone(), 1).map_err(automation)?;
        if args.until_stdin_closes {
            let closed = closed.clone();
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
                closed.store(true, std::sync::atomic::Ordering::SeqCst);
            });
        }
        let name = resource["name"].as_str().unwrap_or("the window");
        if args.until_stdin_closes {
            eprintln!("recording {name} until standard input closes (at most {seconds}s)…");
        } else {
            eprintln!("recording {name} for {seconds}s…");
        }
        let started = std::time::Instant::now();
        let deadline = started + std::time::Duration::from_secs(seconds);
        let (mut recorded, mut skipped, mut dropped) = (Vec::new(), Vec::new(), 0);
        // Collected as it goes: the providers buffer a bounded number of events.
        while std::time::Instant::now() < deadline
            && !closed.load(std::sync::atomic::Ordering::SeqCst)
        {
            std::thread::sleep(std::time::Duration::from_millis(300));
            let batch = recording.collect().map_err(automation)?;
            recorded.extend(batch.steps);
            skipped.extend(batch.skipped);
            dropped += batch.dropped;
        }
        let batch = recording.stop().map_err(automation)?;
        recorded.extend(batch.steps);
        skipped.extend(batch.skipped);
        dropped += batch.dropped;
        let mut answer = json!({
            "app": app,
            "seconds": started.elapsed().as_secs(),
            "stopped_by": if closed.load(std::sync::atomic::Ordering::SeqCst) {
                "stdin_closed"
            } else {
                "time"
            },
            "count": recorded.len(),
            "steps": recorded,
            "skipped": skipped,
            "dropped": dropped,
        });
        if let Some(name) = &args.save {
            answer["saved"] = save_steps(name, &recorded);
        }
        Ok(answer)
    })();
    finish(outcome)
}

/// Refuse to replace a saved recording unless asked to.
pub fn may_save(name: &str, overwrite: bool) -> Result<(), String> {
    let existing = aad_runtime::recordings::workflow_path(name).map_err(|e| e.message)?;
    if existing.exists() && !overwrite {
        return Err(format!(
            "a recording called {name:?} exists; pass --overwrite to replace it"
        ));
    }
    Ok(())
}

/// Save recorded steps as a named recording and the workflow that replays
/// them, answering where they went or why they were not saved.
pub fn save_steps(name: &str, recorded: &[aad_control::steps::Step]) -> Value {
    use aad_control::steps;
    use aad_runtime::recordings;
    if recorded.is_empty() {
        return json!({"failed": "nothing replayable was recorded"});
    }
    let workflow = match steps::workflow(name, recorded) {
        Ok(workflow) => workflow,
        Err(error) => return json!({"failed": error.message}),
    };
    let written = recordings::save_recording(name, &steps::recording(name, recorded))
        .and_then(|recording| recordings::save_workflow(name, &workflow).map(|w| (recording, w)));
    match written {
        Ok((recording, workflow)) => json!({
            "recording_path": recording.display().to_string(),
            "workflow_path": workflow.display().to_string(),
            "run": format!(
                "aad run {} --permission desktop.input --permission desktop.observe",
                workflow.display()
            ),
        }),
        Err(error) => json!({"failed": error.message}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Probe {
        #[command(subcommand)]
        command: DoCommand,
    }

    fn parse(args: &[&str]) -> Result<DoCommand, clap::Error> {
        let mut argv = vec!["do"];
        argv.extend_from_slice(args);
        Probe::try_parse_from(argv).map(|p| p.command)
    }

    #[test]
    fn select_requires_an_exact_bounded_label() {
        let cmd = parse(&["select", "Fixture", "--name", "Size", "--option", " Large "]).unwrap();
        assert_eq!(
            plan(&cmd).unwrap().1,
            json!({"type":"select","option":" Large "})
        );
        assert!(parse(&["select", "Fixture", "--name", "Size"]).is_err());
        for bad in ["", "  ", "X\nY", &"x".repeat(1025)] {
            assert!(parse(&["select", "Fixture", "--name", "Size", "--option", bad]).is_err());
        }
    }

    #[test]
    fn check_requires_an_explicit_boolean() {
        for value in ["true", "false"] {
            let command =
                parse(&["check", "Fixture", "--name", "Wrap", "--checked", value]).unwrap();
            assert_eq!(
                plan(&command).unwrap().1,
                json!({"type": "check", "checked": value == "true"})
            );
        }
        assert!(parse(&["check", "Fixture", "--name", "Wrap"]).is_err());
        assert!(parse(&["check", "Fixture", "--name", "Wrap", "--checked"]).is_err());
        assert!(parse(&["check", "Fixture", "--name", "Wrap", "--checked", "toggle"]).is_err());
    }

    #[test]
    fn timed_click_flags_are_explicit_and_action_local() {
        let command = parse(&[
            "click",
            "Fixture",
            "--name",
            "OK",
            "--human",
            "--seed",
            "0",
            "--speed",
            "1.5",
            "--hold-ms",
            "40",
        ])
        .unwrap();
        assert_eq!(
            plan(&command).unwrap().1["input_timing"],
            json!({"seed":0,"speed":1.5})
        );
        let ordinary = parse(&["click", "Fixture", "--name", "OK"]).unwrap();
        assert!(plan(&ordinary).unwrap().1.get("input_timing").is_none());
        assert!(parse(&["click", "Fixture", "--name", "OK", "--seed", "0"]).is_err());
        assert!(parse(&["invoke", "Fixture", "--name", "OK", "--human"]).is_err());
        let bad = parse(&[
            "click", "Fixture", "--name", "OK", "--human", "--speed", "NaN",
        ])
        .unwrap();
        assert!(plan(&bad).is_err());
    }

    #[test]
    fn timed_drag_flags_are_explicit_and_action_local() {
        let command = parse(&[
            "drag",
            "Fixture",
            "--name",
            "Row",
            "--to-name",
            "Slot",
            "--human",
            "--seed",
            "3",
            "--speed",
            "1.5",
        ])
        .unwrap();
        assert_eq!(
            plan(&command).unwrap().1["input_timing"],
            json!({"seed":3,"speed":1.5})
        );
        let ordinary = parse(&["drag", "Fixture", "--name", "Row", "--to-name", "Slot"]).unwrap();
        assert!(plan(&ordinary).unwrap().1.get("input_timing").is_none());
        assert!(parse(&[
            "drag",
            "Fixture",
            "--name",
            "Row",
            "--to-name",
            "Slot",
            "--seed",
            "3",
        ])
        .is_err());
        let bad = parse(&[
            "drag",
            "Fixture",
            "--name",
            "Row",
            "--to-name",
            "Slot",
            "--human",
            "--speed",
            "NaN",
        ])
        .unwrap();
        assert!(plan(&bad).is_err());
    }

    #[test]
    fn timed_scroll_flags_preserve_semantics_and_reject_bad_speed() {
        let command = parse(&[
            "scroll",
            "Fixture",
            "--name",
            "Target",
            "--direction",
            "left",
            "--notches",
            "5",
            "--fx",
            "0.25",
            "--fy",
            "0.5",
            "--human",
            "--seed",
            "4294967295",
            "--speed",
            "2",
        ])
        .unwrap();
        let action = plan(&command).unwrap().1;
        assert_eq!(action["input_timing"], json!({"seed":u32::MAX,"speed":2.0}));
        assert_eq!(action["direction"], "left");
        assert_eq!(action["notches"], 5);
        assert_eq!(action["fraction"], json!({"fx":0.25,"fy":0.5}));
        let ordinary = parse(&[
            "scroll",
            "Fixture",
            "--name",
            "Target",
            "--direction",
            "down",
        ])
        .unwrap();
        assert!(plan(&ordinary).unwrap().1.get("input_timing").is_none());
        for speed in ["NaN", "inf", "0.49", "2.01"] {
            let command = parse(&[
                "scroll",
                "Fixture",
                "--name",
                "Target",
                "--direction",
                "down",
                "--human",
                "--speed",
                speed,
            ])
            .unwrap();
            assert!(plan(&command).is_err());
        }
        assert!(parse(&["scroll", "Fixture", "--direction", "down", "--seed", "1"]).is_err());
        assert!(parse(&[
            "scroll",
            "Fixture",
            "--direction",
            "down",
            "--human",
            "--seed",
            "4294967296"
        ])
        .is_err());
    }

    #[test]
    fn a_recording_a_host_stops_runs_until_then_within_an_hour() {
        assert_eq!(record_limit(None, false), 15);
        assert_eq!(record_limit(Some(9_000), false), 600);
        assert_eq!(record_limit(None, true), 3_600);
        assert_eq!(record_limit(Some(9_000), true), 3_600);
        assert_eq!(record_limit(Some(120), true), 120);
    }

    #[test]
    fn locator_flags_build_the_session_locator() {
        let args = LocatorArgs {
            role: Some("Button".into()),
            nth: Some("2".into()),
            near: Some("Username".into()),
            within: Some(40),
            inside: Some("Details".into()),
            protected: Some(true),
            ..Default::default()
        };
        let locator = serde_json::to_value(args.build().unwrap()).unwrap();
        assert_eq!(locator["role"], "Button");
        assert_eq!(locator["nth"], 2);
        assert_eq!(locator["near"]["anchor"]["name"], "Username");
        assert_eq!(locator["near"]["within"], 40, "the pixel distance");
        assert_eq!(locator["within"]["name"], "Details", "the container");
        assert_eq!(locator["states"]["protected"], true);
    }

    #[test]
    fn an_empty_or_malformed_locator_is_a_usage_error() {
        for args in [
            LocatorArgs::default(),
            LocatorArgs {
                locator: Some("{not json".into()),
                ..Default::default()
            },
            LocatorArgs {
                locator: Some(r#"{"colour":"red"}"#.into()),
                ..Default::default()
            },
        ] {
            let (payload, code) = args.build().unwrap_err();
            assert_eq!(code, EXIT_USAGE);
            assert_eq!(payload["error"]["code"], "CLI.INVALID_ARGUMENTS");
        }
    }

    #[test]
    fn every_action_needs_a_resource_and_parses_into_a_typed_action() {
        assert!(parse(&["invoke", "--name", "OK"]).is_err(), "no resource");
        for args in [
            vec!["focus", "w", "--name", "OK"],
            vec!["invoke", "w", "--name", "OK"],
            vec![
                "click", "w", "--name", "OK", "--button", "right", "--count", "2",
            ],
            vec!["fill", "w", "--name", "Search", "--value", "x"],
            vec!["type-text", "w", "--name", "Search", "--text", "x"],
            vec!["key", "w", "--name", "Search", "--keys", "ctrl, a,"],
            vec![
                "scroll",
                "w",
                "--name",
                "List",
                "--direction",
                "down",
                "--fx",
                "0.5",
                "--fy",
                "0.5",
            ],
            vec!["hover", "w", "--name", "Help", "--ms", "300"],
            vec![
                "drag",
                "w",
                "--name",
                "File",
                "--to-name",
                "Trash",
                "--to-fx",
                "0.2",
                "--to-fy",
                "0.8",
            ],
        ] {
            let command = parse(&args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
            let (_, mut action, to) = plan(&command).unwrap();
            if to.is_some() {
                action["to"] = json!({"session_id": "s", "resource_id": "r", "observation_id": "o", "node_id": "n"});
            }
            let typed: Action = serde_json::from_value(action.clone())
                .unwrap_or_else(|e| panic!("{args:?} -> {action}: {e}"));
            assert_eq!(typed.name().replace('_', "-"), args[0]);
        }
        let (_, key, _) =
            plan(&parse(&["key", "w", "--name", "x", "--keys", "ctrl, a,"]).unwrap()).unwrap();
        assert_eq!(key["keys"], json!(["ctrl", "a"]));
    }

    #[test]
    fn type_text_interval_is_an_explicit_bounded_action_option() {
        let mut args = vec!["type-text", "window", "--name", "Entry", "--text", "abc"];
        let command = parse(&args).unwrap();
        assert!(plan(&command).unwrap().1.get("input_timing").is_none());
        args.extend(["--interval-ms", "150"]);
        let command = parse(&args).unwrap();
        assert_eq!(
            plan(&command).unwrap().1["input_timing"],
            json!({"interval_ms":150})
        );
        for invalid in ["0", "2001", "1.5"] {
            args[7] = invalid;
            assert!(parse(&args).is_err());
        }
    }

    #[test]
    fn type_text_human_flags_follow_the_shared_action_contract() {
        let base = ["type-text", "window", "--name", "Entry", "--text", "abc"];
        for (flags, expected) in [
            (vec!["--human"], json!({})),
            (
                vec![
                    "--human",
                    "--speed",
                    "0.5",
                    "--seed",
                    "4294967295",
                    "--mode",
                    "keys",
                    "--typo-correction",
                ],
                json!({"speed":0.5,"seed":u32::MAX,"typo_correction":true}),
            ),
        ] {
            let command = parse(&[base.as_slice(), &flags].concat()).unwrap();
            let action = plan(&command).unwrap().1;
            assert_eq!(action["input_timing"], expected);
            assert!(serde_json::from_value::<Action>(action).is_ok());
        }
        for flags in [
            vec!["--seed", "42"],
            vec!["--speed", "2"],
            vec!["--typo-correction"],
            vec!["--human", "--interval-ms", "50"],
            vec!["--human", "--speed", "NaN"],
            vec!["--human", "--speed", "2.01"],
        ] {
            assert!(
                parse(&[base.as_slice(), &flags].concat()).is_err(),
                "{flags:?}"
            );
        }
        let command =
            parse(&[base.as_slice(), &["--human", "--typo-correction"]].concat()).unwrap();
        assert!(plan(&command).is_err());
    }

    #[test]
    fn incomplete_or_conflicting_pointer_requests_fail_before_the_desktop() {
        for args in [
            vec!["click", "w", "--name", "x", "--fx", "0.5"],
            vec!["scroll", "w", "--name", "x"],
            vec![
                "drag",
                "w",
                "--name",
                "x",
                "--to-name",
                "y",
                "--to-fx",
                "0.8",
            ],
            vec![
                "drag",
                "w",
                "--name",
                "x",
                "--to-name",
                "y",
                "--to-locator",
                "{}",
            ],
            vec![
                "type-text",
                "w",
                "--name",
                "x",
                "--text",
                "x",
                "--mode",
                "guess",
            ],
        ] {
            assert!(parse(&args).is_err(), "{args:?} must be rejected");
        }
        let drag = parse(&["drag", "w", "--name", "x"]).unwrap();
        let Err((_, code)) = plan(&drag) else {
            panic!("a drag needs a destination");
        };
        assert_eq!(code, EXIT_USAGE);
    }

    #[test]
    fn hints_speak_in_command_line_terms() {
        let missed = json!({"application_responding": false});
        let guidance = hint("DRIVER.ACTION_FAILED", &missed).unwrap();
        assert!(guidance.contains("aad apps") && guidance.contains("aad snapshot"));
        assert!(hint("DRIVER.ACTION_FAILED", &Value::Null).is_none());
        assert!(hint("DRIVER.FILL_CONFLICT", &Value::Null)
            .unwrap()
            .contains("Do not retry"));
        for code in [
            "CONTROL.AMBIGUOUS",
            "DRIVER.AMBIGUOUS_MATCH",
            "DRIVER.AMBIGUOUS",
        ] {
            let recovery = hint(code, &Value::Null).unwrap();
            if code == "DRIVER.AMBIGUOUS_MATCH" {
                for flag in ["--in", "--near", "--nth"] {
                    assert!(recovery.contains(flag), "{code}: {flag}");
                }
            } else {
                for field in [
                    "--role",
                    "--name",
                    "candidates",
                    "aad control serve",
                    "MCP",
                    "observation_id from that same observation",
                    "Do not reuse node_id across CLI commands",
                ] {
                    assert!(recovery.contains(field), "{code}: {field}");
                }
                for unsupported in ["--in", "--near", "--nth", "--locator"] {
                    assert!(!recovery.contains(unsupported), "{code}: {unsupported}");
                }
            }
        }
        assert!(hint("CONTROL.TARGET_UNKNOWN", &Value::Null)
            .unwrap()
            .contains("aad apps"));
        assert!(hint("CONTROL.SOMETHING_ELSE", &Value::Null).is_none());
    }

    #[test]
    fn truncation_hints_follow_the_limit_that_was_hit() {
        let refused = |details: Value| {
            let response = Response {
                protocol_version: "aad-control/1".into(),
                request_id: "r".into(),
                session_id: "s".into(),
                effect: "not_applied".into(),
                commit_state: aad_control::CommitState::NotCommitted,
                data: None,
                error: Some(json!({"code": "CONTROL.OBSERVATION_TRUNCATED", "details": details})),
            };
            let Err((value, code)) = control_outcome(response) else {
                panic!("a truncated capture is a failure");
            };
            assert_eq!(code, EXIT_FAILED);
            value["error"]["hint"].as_str().unwrap().to_string()
        };
        // The Electron sample: cut at max_depth 32 with --max-nodes 2000.
        let depth = refused(json!({
            "truncation_reasons": [{"code":"max_depth","node_id":"n57","limit":32}],
            "max_nodes": 2000
        }));
        assert!(depth.contains("max_depth 32"), "{depth}");
        assert!(depth.contains("does not lift max_depth"), "{depth}");
        assert!(depth.contains("aad control serve"), "{depth}");
        assert!(depth.contains("view.scope_target"), "{depth}");
        assert!(
            depth.contains(aad_control::truncation::WINDOW_ACTION),
            "{depth}"
        );
        assert!(!depth.contains("Raise --max-nodes"), "{depth}");

        let below = refused(json!({
            "truncation_reasons": [{"code":"max_nodes","limit":1000}],
            "max_nodes": 1000
        }));
        assert!(below.contains("max_nodes 1000"), "{below}");
        assert!(
            below.ends_with("Raise --max-nodes (up to 2000)."),
            "{below}"
        );
        let spent = refused(json!({
            "truncation_reasons": [{"code":"max_nodes","limit":2000}],
            "max_nodes": 2000
        }));
        assert!(spent.contains("already at its 2000 maximum"), "{spent}");
        assert!(!spent.contains("Raise --max-nodes"), "{spent}");

        let several = refused(json!({
            "truncation_reasons": [{"code":"max_depth","limit":32},
                                   {"code":"max_nodes","limit":600},
                                   {"code":"child_count_changed","node_id":"n2"}],
            "max_nodes": 600
        }));
        for part in ["max_depth 32", "max_nodes 600", "stops changing"] {
            assert!(several.contains(part), "{part}: {several}");
        }

        for details in [
            Value::Null,
            json!({"truncation_reasons": [], "max_nodes": 1000}),
        ] {
            let general = refused(details);
            assert!(general.contains("Run the command again"), "{general}");
            assert!(general.contains("--scope-id"), "{general}");
            assert!(!general.contains("Raise --max-nodes"), "{general}");
        }
    }

    #[test]
    fn ambiguous_hint_points_at_a_container_filter_by_layer() {
        // A leaf repeated across the scope: candidates carry their ancestor,
        // so the hint names a copyable --in/--in-role filter.
        let scope = json!({"layer": "target"});
        let recovery = hint("DRIVER.AMBIGUOUS", &scope).unwrap();
        assert!(recovery.contains("--in '<ancestor.name>'"), "{recovery}");
        assert!(recovery.contains("--in-role"), "{recovery}");

        // The leaf still repeated inside a named container: point at role/name
        // or a persistent session instead of the same --in again.
        let inside = json!({"layer": "target", "within": {"name": "Stock panel"}});
        let recovery = hint("DRIVER.AMBIGUOUS", &inside).unwrap();
        assert!(recovery.contains("--role"), "{recovery}");
        assert!(recovery.contains("aad control serve"), "{recovery}");
        assert!(!recovery.contains("--in '<ancestor.name>'"), "{recovery}");

        // The container itself repeated: suggest --in-role.
        let container = json!({"layer": "container"});
        let recovery = hint("DRIVER.AMBIGUOUS", &container).unwrap();
        assert!(recovery.contains("--in-role"), "{recovery}");

        // A reply with no layer keeps the original text.
        let recovery = hint("DRIVER.AMBIGUOUS", &Value::Null).unwrap();
        assert!(recovery.contains("Do not reuse node_id across CLI commands"));
        assert!(!recovery.contains("--in '<ancestor.name>'"));
    }

    #[test]
    fn keyboard_mapping_refusal_does_not_blame_the_element() {
        let mapping =
            json!({"helper_code": "unsupported_keyboard_mapping", "helper_exit_code": 74});
        let recovery = hint("DRIVER.ACTION_UNSUPPORTED", &mapping).unwrap();
        assert!(recovery.contains("keyboard layout"), "{recovery}");
        assert!(!recovery.contains("does not offer"), "{recovery}");
        assert!(hint("DRIVER.ACTION_UNSUPPORTED", &Value::Null)
            .unwrap()
            .contains("does not offer that action"));
    }

    #[test]
    fn only_missing_x11_capture_helper_gets_install_hint() {
        let capture = json!({
            "helper": "aad-linux-capture-helper",
            "environment": "AAD_LINUX_CAPTURE_HELPER",
        });
        let recovery = hint("DRIVER.UNAVAILABLE", &capture).unwrap();
        assert!(recovery.contains("X11 session"));
        assert!(recovery.contains("plugins/linux_atspi/build_x11_capture_helper.sh"));
        assert!(hint("DRIVER.CAPTURE_FAILED", &capture).is_none());

        let input = json!({
            "helper": "aad-linux-xtest-helper",
            "environment": "AAD_LINUX_XTEST_HELPER",
        });
        assert!(hint("DRIVER.UNAVAILABLE", &input).is_none());
        assert!(hint("DRIVER.UNAVAILABLE", &json!({"helper_exit_code": 69})).is_none());
        assert!(hint("DRIVER.UNAVAILABLE", &Value::Null).is_none());
    }

    #[test]
    fn point_not_proven_reply_matches_dispatch_stage() {
        let code = "DRIVER.POINT_NOT_PROVEN";
        let response = Response {
            protocol_version: aad_control::PROTOCOL_VERSION.into(),
            request_id: "r".into(),
            session_id: "s".into(),
            effect: "not_applied".into(),
            commit_state: aad_control::CommitState::NotCommitted,
            data: None,
            error: Some(json!({"code": code, "effect": "not_applied", "details": {
                "dispatch_started": false,
            }})),
        };
        let (reply, exit) = finish(control_outcome(response.clone()));
        assert_eq!(exit, EXIT_FAILED);
        assert_eq!(reply["status"], "error");
        assert_eq!(reply["error"]["code"], code);
        assert_eq!(reply["error"]["effect"], "not_applied");
        assert_eq!(reply["error"]["details"]["dispatch_started"], false);
        let guidance = reply["error"]["hint"].as_str().unwrap();
        for way in [
            "no input was sent",
            "aad describe",
            "leaf",
            "scroll",
            "keyboard",
        ] {
            assert!(guidance.contains(way), "{way}");
        }

        let progress = json!({"unit": "button", "delivered": 1, "total": 1, "released": true});
        let (reply, exit) = finish(control_outcome(Response {
            effect: "unknown".into(),
            commit_state: aad_control::CommitState::Unknown,
            error: Some(json!({"code": code, "effect": "unknown", "details": {
                "dispatch_started": true,
                "input_progress": progress,
            }})),
            ..response
        }));
        assert_eq!(exit, EXIT_FAILED);
        assert_eq!(reply["status"], "error");
        assert_eq!(reply["error"]["code"], code);
        assert_eq!(reply["error"]["effect"], "unknown");
        assert_eq!(reply["error"]["details"]["dispatch_started"], true);
        assert_eq!(reply["error"]["details"]["input_progress"], progress);
        let guidance = reply["error"]["hint"].as_str().unwrap();
        for way in [
            "input dispatch started",
            "details.input_progress.delivered",
            "details.input_progress.released",
            "aad describe",
            "drag source and target",
            "verify the result before deciding whether to retry",
        ] {
            assert!(guidance.contains(way), "{way}");
        }
        assert!(!guidance.contains("no input was sent"));
        assert!(!guidance.contains("scroll and retry"));
    }
}
