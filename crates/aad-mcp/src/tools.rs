//! Saved-workflow tools and the shared schemas the MCP server publishes.
//!
//! Looking at and acting on the desktop goes through the session tools in
//! [`crate::control_tools`]: an agent lists targets, observes one, finds an
//! element and acts on the session-bound target it was given. The tools here
//! need no live target: they probe the environment and manage workflows saved
//! by name, which re-find every element as they run.

use aad_core::AutomationError;
use aad_runtime::inputs::{self, Surface};
use aad_runtime::Provider;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

/// One callable tool.
pub struct Tool {
    pub name: &'static str,
    pub description: &'static str,
    pub schema: Value,
    /// Whether calling this changes the state of the desktop.
    pub mutating: bool,
}

pub(crate) fn locator_schema() -> Value {
    json!({
        "type": "object",
        "description": "Element selector. Every field given must match, so adding \
    fields narrows the result. Matching is exact unless `match` is \"contains\". \
    When several elements share every attribute -- rows of a table each with their own \
    Edit button, for instance -- narrow with `within`, `near` or `nth` rather than \
    guessing.",
        "properties": {
            "role": {"type": "string", "description": "Control type, e.g. Button, Edit."},
            "name": {"type": "string"},
            "value": {"type": "string"},
            "automation_id": {"type": "string"},
            "class_name": {"type": "string"},
            "framework_id": {"type": "string"},
            "states": {
                "type": "object",
                "properties": {
                    "enabled": {"type": "boolean"},
                    "offscreen": {"type": "boolean"},
                    "focusable": {"type": "boolean"},
                    "focused": {"type": "boolean"},
                    "read_only": {"type": "boolean"},
                    "protected": {
                        "type": "boolean",
                        "description": "True for password fields. Their value cannot be read back, so this is how to identify one."
                    }
                },
                "additionalProperties": false
            },
            "match": {"enum": ["exact", "contains"], "default": "exact"},
            "within": {
                "type": "object",
                "description": "Only match inside the element this describes -- \
    itself a locator, so it can name a container by its own text. Prefer this over \
    `nth` when the container has a name: the row labelled \"Order for Ada\" is still \
    that row after the list is reordered, whereas a position is not. On Linux AT-SPI, \
    within must name the container with `name` (optionally `role`), matched exactly, \
    and the container must be unique.",
                "properties": {},
                "additionalProperties": true
            },
            "near": {
                "type": "object",
                "description": "Only match elements beside another one, for \
    \"the field next to the Password label\".",
                "properties": {
                    "anchor": {
                        "type": "object",
                        "description": "A locator for the element to measure from.",
                        "additionalProperties": true
                    },
                    "direction": {
                        "enum": ["any", "left", "right", "above", "below"],
                        "default": "any",
                        "description": "Where the wanted element sits relative to \
    the anchor. A direction also requires them to share a row or a column."
                    },
                    "within": {
                        "type": "integer",
                        "description": "Maximum gap in pixels between their edges."
                    }
                },
                "required": ["anchor"],
                "additionalProperties": false
            },
            "nth": {
                "description": "Which one to take when several still match, \
    counting from 1 in reading order (top to bottom, then left to right), or \
    \"last\". A last resort: position shifts whenever the interface reflows, and in \
    a browser most of what the platform reports as buttons belongs to the browser \
    itself rather than the page, so counting rarely means what it appears to.",
                "oneOf": [
                    {"type": "integer", "minimum": 1},
                    {"const": "last"}
                ]
            }
        },
        "minProperties": 1,
        "additionalProperties": false
    })
}

pub(crate) fn fields_schema() -> Value {
    json!({"type":"array", "minItems":1, "maxItems":aad_control::MAX_FIND_LOCATORS,
        "items":{"type":"object","required":["as","locator","property"],"additionalProperties":false,
            "properties":{"as":{"type":"string","pattern":"^[a-z][a-z0-9_]{0,63}$"}, "locator":locator_schema(),
                "property":{"enum":["name","value","present","checked","enabled","selected"]}}}})
}

fn steps_schema(max_steps: usize) -> Value {
    json!({
        "type": "array",
        "minItems": 1,
        "maxItems": max_steps,
        "description": "The actions in the order they were performed.",
        "items": {
            "type": "object",
            "description": "Give exactly one of action, check, or read. Read names are workflow outputs.",
            "properties": {
                "id": {
                    "type": "string",
                    "pattern": "^[A-Za-z0-9_-]{1,64}$",
                    "description": "Optional. Steps are numbered s1, \
    s2, ... when left out."
                },
                "app": {
                    "type": "object",
                    "description": "Which application or page, as \
    control_targets lists it. Every field given must match, and exactly one target \
    may match when it runs. Not a resource_id or window id: ids are assigned per \
    session, so a workflow using one works once and then fails.",
                    "properties": {
                        "provider": {
                            "type": "string",
                            "description": "The target's provider, \
    e.g. desktop.windows_uia or browser.cdp."
                        },
                        "process": {
                            "type": "string",
                            "description": "Process, application or \
    bundle name, compared case-insensitively."
                        },
                        "title": {
                            "type": "string",
                            "description": "Text the window title \
    contains. Choose a part that does not change as the application is used -- \
    many titles carry the open document or a status that varies."
                        },
                        "url": {
                            "type": "string",
                            "description": "What a page's address \
    starts with."
                        }
                    },
                    "minProperties": 1,
                    "additionalProperties": false
                },
                "locator": locator_schema(),
                "read": fields_schema(),
                "expect":{"type":"object","minProperties":1,"maxProperties":32,"additionalProperties":{"type":["string","number","boolean"]},"description":"For read: compare named fields from the same observation to these values. A mismatch stops the workflow."},
                "within_ms":{"type":"integer","minimum":1,"maximum":30000,"description":"For read with expect: retry the observation for up to this long. Omit for a single check."},
                "action": crate::control_tools::saved_action_schema(),
                "to": locator_schema(),
                "check": {
                    "type": "object",
                    "description": "Instead of an action: wait until \
    the element is there (present true) or gone (present false).",
                    "properties": {
                        "present": {"type": "boolean"},
                        "within_ms": {
                            "type": "integer", "minimum": 1, "maximum": 30000,
                            "description": "How long to wait. Defaults \
    to 5000."
                        }
                    },
                    "required": ["present"],
                    "additionalProperties": false
                },
                "input": {
                    "type": "object",
                    "description": "Take the value from this workflow input instead of storing it. \
    For fill, type_text or paste, supply a string (for example a credential). For upload or \
    choose_files, supply an array of absolute paths under the server's allowed upload directories. \
    For save_as, supply a new absolute filename under an allowed save directory.",
                    "properties": {
                        "name": {"type": "string", "pattern": "^[A-Za-z0-9_-]{1,64}$"},
                        "sensitive": {
                            "type": "boolean",
                            "description": "True for a password or \
    other secret, so it is never echoed."
                        }
                    },
                    "required": ["name"],
                    "additionalProperties": false
                },
                "note": {"type": "string", "maxLength": 500}
            },
            "required": ["app"],
            "oneOf":[
                {"required":["locator","action"],"not":{"anyOf":[{"required":["read"]},{"required":["expect"]},{"required":["within_ms"]}]}},
                {"required":["locator","check"],"not":{"anyOf":[{"required":["read"]},{"required":["expect"]},{"required":["within_ms"]}]}},
                {"required":["read"],"not":{"anyOf":[{"required":["locator"]},{"required":["action"]},{"required":["check"]},{"required":["to"]},{"required":["input"]}]}}
            ],
            "additionalProperties": false
        }
    })
}

/// Every tool this server publishes.
pub fn catalogue() -> Vec<Tool> {
    let mut tools = vec![
        Tool {
            name: "probe_environment",

            description: "Report whether this machine can support desktop automation, and \
what limits apply, such as a remote session or a non-elevated process.",
            schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            mutating: false,
        },
        Tool {
            name: "run_steps",
            description: "Run actions, checks and named field reads in one call. Read steps return their named values in outputs; expect can compare them with a literal or a previous read. Each step observes its own target. A failure stops later steps; inspect last_completed_step and next_unstarted_step before continuing. phase_timings reports calls, failed_calls and elapsed_us per control operation.",
            schema: json!({"type":"object", "properties":{
                "steps":steps_schema(MAX_INLINE_STEPS), "inputs":{"type":"object"}
            }, "required":["steps"], "additionalProperties":false}),
            mutating: true,
        },
        Tool {
            name: "save_workflow",
            description: "Save actions you have performed as a named workflow that \
run_workflow replays, here or on another machine with the same application. These \
are the same steps `aad record` and the desktop app save, and they run on every \
provider: Windows, Linux, macOS and browser pages. Give the steps in the order they \
were done. Each names its application, the element by locator -- copy the `locator` \
an outline from control_observe gives each element, narrowed with within, near or nth \
where several match -- and the control_act action you used, without its target. A drag names its destination in \
`to`. A step may instead be a check that waits until an element appears or goes \
away. Nothing session-bound is stored: replaying lists the targets again, picks the \
one application the step names, observes it and finds the element, so the workflow \
keeps working after the application restarts. Steps are checked before anything is \
written: a workflow that saves is a workflow that runs.",
            schema: json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "What to call it: a lower-case letter, then \
            lower-case letters, digits and . _ -. run_workflow and describe_workflow take \
            this name."
                    },
                    "steps": steps_schema(500),
                    "overwrite": {
                        "type": "boolean",
                        "description": "Replace an existing workflow of the same \
            name. Without this a name already in use is refused, so two different workflows \
            cannot silently collapse into one."
                    }
                },
                "required": ["name", "steps"],
                "additionalProperties": false
            }),
            mutating: true,
        },
        Tool {
            name: "list_workflows",
            description: "List the saved workflows that can be run by name: saved with \
save_workflow, with `aad record --save`, or in the desktop app.",
            schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            mutating: false,
        },
        Tool {
            name: "describe_workflow",
            description: "Report what a saved workflow would do, without running \
it. Shows actions, targets and named inputs. Recorded actions include static \
foreground input risks. Unknown requirements do not guarantee background support. \
Read this before run_workflow when it matters what gets touched.",
            schema: json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "A name from list_workflows.",
                        "maxLength": 200
                    }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
            mutating: false,
        },
        Tool {
            name: "run_workflow",
            description: "Run a saved workflow and return its outputs. Every step is \
recorded, so a failure reports which step failed and whether it had already taken \
effect. Workflows containing script steps are refused. With durable: true the run is \
journalled to the per-user run store (the same one `aad status` / `aad resume` read) \
so it survives this server exiting: the answer carries a run_id to follow with \
workflow_run_status, workflow_run_events, workflow_run_pause, workflow_run_cancel and \
workflow_run_resume, and a run that outlasts wait_ms is returned as running instead of \
blocking. Durable execution is deliberately narrow: it refuses scripts, write actions \
and sensitive inputs or outputs, and accepts top-level read-only actions only with \
durable_actions: \"read_only\". A refused workflow is reported, not silently run in \
memory, unless fallback_in_memory is true.",
            schema: json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "A name from list_workflows.",
                        "maxLength": 200
                    },
                    "inputs": {
                        "type": "object",
                        "description": "Values for the workflow's declared inputs, as \
            reported by describe_workflow. File selection requires aad mcp --allow-input and \
            --allow-upload-dir DIR at server startup; a caller cannot grant a directory."
                    },
                    "durable": {
                        "type": "boolean",
                        "description": "Journal the run so it can be followed and \
            resumed after this server exits. Off by default."
                    },
                    "durable_actions": {
                        "type": "string",
                        "enum": ["deny", "read_only"],
                        "description": "Durable only. deny (default) refuses every \
            action step; read_only also accepts strictly validated top-level read-only \
            actions. Write actions are always refused."
                    },
                    "fallback_in_memory": {
                        "type": "boolean",
                        "description": "Durable only. If durable execution refuses \
            the workflow before anything ran, run it in memory instead (not resumable) \
            and say why in durable_refusal."
                    },
                    "run_id": {
                        "type": "string",
                        "pattern": "^[A-Za-z0-9._-]{1,128}$",
                        "description": "Durable only. Use this run id instead of a \
            generated one; refused if it already exists."
                    },
                    "wait_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 120000,
                        "description": "Durable only. How long to wait for the run to \
            finish before answering with status running. Defaults to 20000."
                    }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
            mutating: true,
        },
    ];
    tools.extend(crate::durable_tools::catalogue());
    tools.extend(crate::control_tools::catalogue());
    tools.extend(crate::browser_tools::catalogue());
    tools.push(crate::browser_script::tool());
    tools
}

/// The `tools/list` payload.
pub fn list_payload() -> Value {
    json!({
        "tools": catalogue()
            .into_iter()
            .map(|tool| json!({
                "name": tool.name,
                "description": tool.description,
                "inputSchema": tool.schema,
                "annotations": {
                    "readOnlyHint": !tool.mutating,
                    "destructiveHint": tool.mutating,
                },
            }))
            .collect::<Vec<_>>()
    })
}

pub fn find(name: &str) -> Option<Tool> {
    catalogue().into_iter().find(|tool| tool.name == name)
}

/// Execute a tool that does not need the desktop driver.
///
/// Kept separate from [`call`] so that "which tools work without a desktop" is a
/// single fact stated in one place, rather than something a caller has to infer.
pub fn call_without_driver(name: &str, arguments: &Value) -> Result<Value, String> {
    match name {
        "probe_environment" => Ok(aad_probe::probe().to_json()),
        "list_workflows" => list_workflows(),
        "describe_workflow" => describe_workflow(arguments),
        "save_workflow" => save_workflow(arguments),
        other => Err(failure(
            "MCP.DRIVER_REQUIRED",
            &format!("tool {other:?} needs the desktop driver"),
            None,
        )),
    }
}

/// Render a structured failure the same way driver errors are rendered, so an
/// agent sees one error shape regardless of which layer refused.
pub(crate) fn failure(code: &str, message: &str, hint: Option<&str>) -> String {
    let mut payload = json!({
        "code": code,
        "message": message,
        "retryable": false,
        "effect": "not_applied",
    });
    if let Some(hint) = hint {
        payload["hint"] = json!(hint);
    }
    serde_json::to_string(&payload).unwrap_or_else(|_| message.to_string())
}

/// Save performed actions as a named workflow of control steps.
///
/// Compiled before it is written. Saving something the engine would reject leaves
/// an agent believing it has a reusable workflow until the moment it tries to run
/// it, and the reason is harder to read from a run failure than from here.
fn save_workflow(arguments: &Value) -> Result<Value, String> {
    use aad_control::steps;
    let name = arguments
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| failure("MCP.INVALID_ARGUMENT", "name is required", None))?;
    let (saved, compiled) = compile_steps(name, arguments, 500)?;
    let descriptor = &compiled.raw;
    let existing = aad_runtime::recordings::workflow_path(name).ok();
    let replacing = existing.as_ref().is_some_and(|path| path.exists());
    let overwrite = arguments
        .get("overwrite")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if replacing && !overwrite {
        return Err(failure(
            "WORKFLOW.NAME_IN_USE",
            &format!("a workflow named {name:?} already exists"),
            Some("Pass overwrite: true to replace it, or choose another name."),
        ));
    }
    let recording = aad_runtime::recordings::save_recording(name, &steps::recording(name, &saved))
        .map_err(|error| failure(error.code, &error.message, None))?;
    let path = aad_runtime::recordings::save_workflow(name, descriptor)
        .map_err(|error| failure(error.code, &error.message, None))?;
    Ok(
        json!({"kind":"WorkflowSaved", "name":name, "path":path.to_string_lossy(),
        "recording_path":recording.to_string_lossy(), "executed_steps":saved.len(), "replaced":replacing,
        "inputs_required":descriptor["inputs"].as_object().map(|inputs| inputs.keys().collect::<Vec<_>>()).unwrap_or_default()}),
    )
}

const MAX_INLINE_STEPS: usize = 32;

fn compile_steps(
    name: &str,
    arguments: &Value,
    limit: usize,
) -> Result<(Vec<aad_control::steps::Step>, aad_core::WorkflowDescriptor), String> {
    use aad_control::steps::{self, Step};
    aad_runtime::recordings::ensure_no_secret_input(arguments)
        .map_err(|error| failure(error.code, &error.message, None))?;
    let given = arguments
        .get("steps")
        .and_then(Value::as_array)
        .ok_or_else(|| failure("MCP.INVALID_ARGUMENT", "steps is required", None))?;
    if !(1..=limit).contains(&given.len()) {
        return Err(failure(
            "STEP.INVALID",
            &format!("expected 1..{limit} steps"),
            None,
        ));
    }

    let mut saved = Vec::new();
    for (index, given) in given.iter().enumerate() {
        let ordinal = index + 1;
        let mut step = given.clone();
        if !step.is_object() {
            return Err(failure(
                "STEP.INVALID",
                &format!("step {ordinal} is not an object"),
                None,
            ));
        }
        if step.get("id").is_none() {
            step["id"] = json!(format!("s{ordinal}"));
        }
        // A node_id names an element of one observation in one session; saved,
        // it would find nothing the next time.
        if names_a_node(&step["locator"])
            || names_a_node(&step["to"])
            || names_a_node(&step["read"])
        {
            return Err(failure(
                "STEP.INVALID",
                &format!("step {ordinal} finds its element by node_id"),
                Some(
                    "A node_id lasts one observation. Use the element's role and name \
instead, narrowed with within, near or nth if several match.",
                ),
            ));
        }
        if step.get("input").is_some() {
            if let Some(action) = step.get_mut("action").and_then(Value::as_object_mut) {
                action.remove("value");
                action.remove("text");
                if matches!(
                    action.get("type").and_then(Value::as_str),
                    Some("upload" | "choose_files")
                ) {
                    action.remove("files");
                }
            }
        }
        let step: Step = serde_json::from_value(step).map_err(|error| {
            failure(
                "STEP.INVALID",
                &format!("step {ordinal} is not a saved step: {error}"),
                None,
            )
        })?;
        saved.push(step);
    }

    let descriptor = steps::workflow(name, &saved)
        .map_err(|error| failure(&error.code, &error.message, None))?;

    // The same compiler `run_workflow` uses, so "it saved" and "it runs" are the
    // same claim rather than two hopes.
    let compiled = aad_core::compiler::compile_descriptor(descriptor, None).map_err(|error| {
        let located: Vec<Value> = error
            .issues
            .iter()
            .map(|issue| json!({"path": issue.path, "message": issue.message}))
            .collect();
        // Blame follows the path. A problem under $.metadata.name is the name the
        // caller chose; anything else is a defect in how the steps were compiled.
        let names_the_name = error
            .issues
            .iter()
            .any(|issue| issue.path.starts_with("$.metadata.name"));
        let hint = if names_the_name {
            "The name is not allowed. It has to start with a lower-case letter and \
carry only lower-case letters, digits, and . _ - between them, so \
\"submit_button\" where \"SubmitButton\" was refused."
        } else {
            "This is a defect in how the steps were compiled rather than in what \
you supplied. Report the steps you passed, and see `issues` for where it went wrong."
        };
        let mut payload = json!({
            "code": error.code,
            "message": format!("the workflow would not compile: {}", error.message),
            "retryable": false,
            "effect": "not_applied",
            "hint": hint,
            "issues": located,
        });
        if payload["issues"].as_array().is_some_and(Vec::is_empty) {
            payload.as_object_mut().map(|map| map.remove("issues"));
        }
        serde_json::to_string(&payload).unwrap_or_else(|_| error.message.clone())
    })?;

    Ok((saved, compiled))
}

/// Whether a locator, or any locator nested in it, names a session-bound node.
fn names_a_node(locator: &Value) -> bool {
    match locator {
        Value::Object(fields) => {
            fields.contains_key("node_id") || fields.values().any(names_a_node)
        }
        Value::Array(items) => items.iter().any(names_a_node),
        _ => false,
    }
}

/// The saved workflows, newest first.
fn list_workflows() -> Result<Value, String> {
    let saved = aad_runtime::recordings::list_workflows()
        .map_err(|error| failure(error.code, &error.message, None))?;
    // Whether each one would run belongs here rather than one describe call
    // later: an agent picks from this list, and a workflow that cannot run is
    // indistinguishable from one that can until it is tried. Compiling all of
    // them costs about 2ms each. The issues themselves stay in
    // `describe_workflow` -- a listing is for choosing, not for repairing.
    let workflows: Vec<Value> = saved
        .into_iter()
        .map(|entry| {
            let mut row = json!({"name": entry.name, "modified": entry.modified});
            match std::fs::read_to_string(&entry.path)
                .ok()
                .and_then(|body| serde_json::from_str::<Value>(&body).ok())
            {
                Some(document) => {
                    let directory = std::path::Path::new(&entry.path)
                        .parent()
                        .map(std::path::Path::to_path_buf);
                    match aad_core::compiler::compile_descriptor(document, directory) {
                        Ok(_) => row["runnable"] = json!(true),
                        Err(error) => {
                            row["runnable"] = json!(false);
                            row["issue_count"] = json!(error.issues.len());
                        }
                    }
                }
                None => row["runnable"] = json!(false),
            }
            row
        })
        .collect();
    Ok(json!({
        "kind": "WorkflowList",
        "count": workflows.len(),
        "workflows": workflows,
        // Saying where they come from turns an empty list from a dead end into
        // something the agent can explain to the person it is helping.
        "directory": aad_runtime::recordings::recordings_dir().to_string_lossy(),
    }))
}

/// Look up a saved workflow by name and compile it.
///
/// Compiling is what makes the name trustworthy: an agent names a workflow, and
/// the strict compiler decides whether it is runnable, so a malformed file is
/// reported rather than half-executed.
pub(crate) fn compiled_workflow(
    arguments: &Value,
) -> Result<(String, aad_core::WorkflowDescriptor), String> {
    let name = arguments
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| failure("MCP.INVALID_ARGUMENT", "name is required", None))?;

    let path = aad_runtime::recordings::workflow_path(name)
        .map_err(|error| failure(error.code, &error.message, None))?;
    let document = aad_runtime::recordings::load_recording(&path).map_err(|error| {
        failure(
            error.code,
            &error.message,
            Some("Call list_workflows to see which workflows exist."),
        )
    })?;

    let descriptor =
        aad_core::compiler::compile_descriptor(document, path.parent().map(Into::into)).map_err(
            |error| {
                // Where each problem is, not just that there is one: "invalid" alone
                // cannot be acted on, and the paths are what make a repair possible.
                let located: Vec<Value> = error
                    .issues
                    .iter()
                    .map(|issue| json!({"path": issue.path, "message": issue.message}))
                    .collect();
                let payload = json!({
                    "code": error.code,
                    "message": error.message,
                    "retryable": false,
                    "effect": "not_applied",
                    "hint": "The saved workflow is not valid. `issues` says where; the \
                desktop app can repair it, or save it again.",
                    "issues": located,
                });
                serde_json::to_string(&payload).unwrap_or_else(|_| error.message.clone())
            },
        )?;
    Ok((name.to_string(), descriptor))
}

/// Report what a workflow would do, without running it.
fn describe_workflow(arguments: &Value) -> Result<Value, String> {
    let (name, descriptor) = compiled_workflow(arguments)?;
    let raw = &descriptor.raw;

    let steps: Vec<Value> = raw["steps"]
        .as_array()
        .map(|steps| {
            steps
                .iter()
                .map(|step| {
                    json!({
                        "id": step.get("id").cloned().unwrap_or(Value::Null),
                        "type": step.get("type").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let guidance = inputs::describe(raw);
    let mut answer = json!({
        "kind": "WorkflowDescription",
        "name": name,
        "planDigest": aad_runtime::plan_digest(&descriptor),
        "inputs": guidance.declarations(raw),
        "outputs": raw.get("outputs").cloned().unwrap_or(json!({})),
        "steps": steps,
        "step_count": steps.len(),
        // What it will actually touch. Step ids and types do not answer the
        // question asked before running something, so an agent deciding whether to
        // run a saved workflow had only its name and a step count to go on.
        "actions": what_it_does(raw),
        // Stated up front so an agent learns the limit from a read-only call
        // rather than from a refused run.
        "runnable": !uses_scripts(raw),
    });
    guidance.add_to_description(&mut answer, Surface::Mcp);
    Ok(answer)
}

/// Fold the executed steps back into the actions they came from.
///
/// One saved action expands into snapshot/find/act, so reading a workflow back
/// step by step shows three entries for every one that was recorded, none of them
/// naming the element or the window.
fn what_it_does(raw: &Value) -> Vec<Value> {
    let Some(steps) = raw.get("steps").and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut actions = Vec::new();
    for step in steps {
        let id = step.get("id").and_then(Value::as_str).unwrap_or_default();
        let uses = step.get("uses").and_then(Value::as_str).unwrap_or_default();
        if uses.starts_with(&format!("{}.", aad_control::steps::PROVIDER)) {
            let with = &step["with"];
            if let Some(preview) = aad_control::steps::action_preview(uses, with) {
                let mut entry = saved_step(id, &preview.parameters);
                entry.as_object_mut().unwrap().extend(preview.fields);
                actions.push(entry);
            } else {
                actions.push(saved_step(id, with));
            }
            continue;
        }
        // The suffixes `assemble` emits. A step carrying neither is the action.
        if id.ends_with("_window") || id.ends_with("_element") || id.ends_with("_destination") {
            continue;
        }

        let action = uses
            .rsplit_once('.')
            .map(|(_, tail)| tail.split('@').next().unwrap_or(tail))
            .unwrap_or(uses);

        let borrowed = |suffix: &str, key: &str| -> Option<Value> {
            let wanted = format!("{id}{suffix}");
            steps
                .iter()
                .find(|other| other.get("id").and_then(Value::as_str) == Some(wanted.as_str()))
                .and_then(|other| other.get("with"))
                .and_then(|with| with.get(key))
                .cloned()
        };

        let mut entry = serde_json::Map::new();
        entry.insert("id".into(), json!(id));
        entry.insert("action".into(), json!(action));
        if let Some(window) = borrowed("_window", "window") {
            entry.insert("window".into(), window);
        }
        if let Some(locator) = borrowed("_element", "locator") {
            entry.insert("finds".into(), locator);
        }
        if let Some(locator) = borrowed("_destination", "locator") {
            entry.insert("destination".into(), locator);
        }

        let with = step.get("with");
        if let Some(with) = with.and_then(Value::as_object) {
            let parameters: serde_json::Map<String, Value> = with
                .iter()
                .filter(|(key, _)| !matches!(key.as_str(), "target" | "to" | "value" | "text"))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            if !parameters.is_empty() {
                entry.insert("parameters".into(), Value::Object(parameters));
            }
        }
        for key in ["value", "text"] {
            let Some(argument) = with.and_then(|with| with.get(key)).and_then(Value::as_str) else {
                continue;
            };
            // A credential is stored as a reference to an input rather than as
            // text. Reporting the reference says what has to be supplied without
            // handing the secret to whoever asked what the workflow does.
            if argument.contains("inputs.") {
                entry.insert("needsInput".into(), json!(argument));
            } else {
                entry.insert("writes".into(), json!(argument));
            }
        }
        actions.push(Value::Object(entry));
    }
    actions
}

/// What one saved control step does, in the shape `what_it_does` reports.
fn saved_step(id: &str, with: &Value) -> Value {
    let step = &with["step"];
    let mut entry = json!({"id": id, "app": step["app"], "finds": step["locator"]});
    if let Some(check) = step.get("check") {
        entry["action"] = json!("check");
        entry["parameters"] = check.clone();
        return entry;
    }
    let mut action = step["action"].as_object().cloned().unwrap_or_default();
    entry["action"] = action.remove("type").unwrap_or(Value::Null);
    if let Some(to) = step.get("to") {
        entry["destination"] = to.clone();
    }
    if let Some(input) = step["input"]["name"].as_str() {
        // Named, never its value: a credential stays with whoever runs it.
        entry["needsInput"] = match with["inputs"].get(input) {
            Some(binding) if inputs::bound_member(&with["inputs"], input).is_some() => {
                binding.clone()
            }
            _ => json!(format!("${{{{ inputs.{input} }}}}")),
        };
    }
    for key in ["value", "text"] {
        if let Some(text) = action.remove(key) {
            entry["writes"] = text;
        }
    }
    if !action.is_empty() {
        entry["parameters"] = Value::Object(action);
    }
    entry
}

/// Whether any step in the document is a script step.
fn uses_scripts(raw: &Value) -> bool {
    fn walk(value: &Value) -> bool {
        match value {
            Value::Object(map) => {
                if map.get("type").and_then(Value::as_str) == Some("script") {
                    return true;
                }
                map.values().any(walk)
            }
            Value::Array(items) => items.iter().any(walk),
            _ => false,
        }
    }
    walk(raw)
}

/// Map the snapshot and finds linked by each legacy recorded action.
fn legacy_helper_steps(
    descriptor: &aad_core::WorkflowDescriptor,
) -> BTreeMap<&str, (&str, &'static str)> {
    let steps: BTreeMap<_, _> = descriptor
        .all_steps()
        .into_iter()
        .map(|step| (step.id.as_str(), step))
        .collect();
    let mut helpers = BTreeMap::new();
    for (&id, step) in &steps {
        if !step
            .get_str("uses")
            .is_some_and(|uses| uses.starts_with("desktop.windows_uia."))
        {
            continue;
        }
        let Some(args) = step.get("with") else {
            continue;
        };
        let window_id = format!("{id}_window");
        let Some(window) = steps.get(window_id.as_str()) else {
            continue;
        };
        if window.get_str("uses") != Some("desktop.windows_uia.snapshot@1") {
            continue;
        }
        let snapshot_ref = format!("${{{{ steps.{window_id}.output.snapshot_id }}}}");
        let linked_find = |suffix, field| {
            let find_id = format!("{id}_{suffix}");
            let find = steps.get(find_id.as_str())?;
            (find.get_str("uses") == Some("desktop.windows_uia.find@1")
                && find.get("with")?["snapshot_id"] == snapshot_ref
                && args[field] == format!("${{{{ steps.{find_id}.output.ref }}}}"))
            .then_some(find.id.as_str())
        };
        let Some(element) = linked_find("element", "target") else {
            continue;
        };
        helpers.insert(window.id.as_str(), (id, "locating the window"));
        helpers.insert(element, (id, "finding the element"));
        if let Some(destination) = linked_find("destination", "to") {
            helpers.insert(destination, (id, "finding the drag destination"));
        }
    }
    helpers
}

/// Fold the run's events into one entry per logical step.
///
/// A saved action expands into snapshot/find/act, and an agent that saved one step
/// should read one step back. Only the last of the three says what was done; the
/// first two are how the element was reached.
///
/// Steps that never ran are reported as such rather than omitted. Leaving them out
/// makes a run that stopped halfway look like a shorter workflow that finished,
/// which is the reading that leads to a blind retry.
fn walk_through(
    descriptor: &aad_core::WorkflowDescriptor,
    result: &aad_runtime::RunResult,
) -> Vec<Value> {
    // id -> (status, error), in the order the engine reported them.
    let mut seen: Vec<String> = Vec::new();
    let mut states: BTreeMap<String, (String, Option<Value>)> = BTreeMap::new();

    for event in &result.events {
        if event.event_type != "step.finished" {
            continue;
        }
        let Some(id) = event.payload.get("id").and_then(Value::as_str) else {
            continue;
        };
        let status = event
            .payload
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let error = event.payload.get("error").cloned();
        if !states.contains_key(id) {
            seen.push(id.to_string());
        }
        states.insert(id.to_string(), (status, error));
    }

    // Group the executed helper steps back under the action they came from. Most
    // actions expand to snapshot/find/act; drag has a second find for its
    // destination and therefore expands to four.
    let helpers = legacy_helper_steps(descriptor);
    let mut order: Vec<String> = Vec::new();
    let mut grouped: BTreeMap<String, Vec<(String, String, Option<Value>)>> = BTreeMap::new();
    for id in &seen {
        let logical = helpers
            .get(id.as_str())
            .map_or(id.as_str(), |(action, _)| action)
            .to_string();
        if !grouped.contains_key(&logical) {
            order.push(logical.clone());
        }
        let (status, error) = states.get(id).cloned().unwrap_or_default();
        grouped
            .entry(logical)
            .or_default()
            .push((id.clone(), status, error));
    }

    let mut steps = Vec::new();
    for logical in order {
        let parts = grouped.get(&logical).cloned().unwrap_or_default();

        // Failed anywhere in the group means the action did not complete, and the
        // phase says whether the element was even reached -- "could not find it"
        // and "found it but the action was refused" call for different next moves.
        let failing = parts.iter().find(|(_, status, _)| status == "failed");
        let mut entry = serde_json::Map::new();
        entry.insert("id".into(), json!(logical));

        match failing {
            Some((id, _, error)) => {
                entry.insert("status".into(), json!("failed"));
                entry.insert(
                    "phase".into(),
                    json!(helpers
                        .get(id.as_str())
                        .map_or("performing the action", |(_, phase)| phase)),
                );
                if let Some(error) = error {
                    entry.insert("error".into(), error.clone());
                }
            }
            None => {
                // A saved control step (control-steps/1) runs as one step of its
                // own; an expanded action needs its helper steps and the action.
                let expected = if parts.iter().all(|(id, _, _)| id == &logical) {
                    1
                } else if parts
                    .iter()
                    .any(|(id, _, _)| id != &logical && id.ends_with("_destination"))
                {
                    4
                } else {
                    3
                };
                let done = parts.len() == expected
                    && parts.iter().any(|(id, _, _)| id == &logical)
                    && parts.iter().all(|(_, status, _)| status == "succeeded");
                entry.insert(
                    "status".into(),
                    json!(if done { "succeeded" } else { "incomplete" }),
                );
            }
        }
        steps.push(Value::Object(entry));
    }

    steps
}

/// Look again at what the failing step was reaching for.
///
/// An error code says an action failed; it does not say why. On this desktop a
/// disabled button reports `0x80040200`, and reading the element back shows
/// `enabled: false` -- that is the answer, and it is not in the code.
///
/// The reading can itself fail: an element removed from the page gives
/// `DRIVER.NOT_FOUND`, a closed window `DRIVER.WINDOW_NOT_FOUND`. Both were
/// measured. So a failed look is reported as a failed look and never replaces the
/// original error -- an agent shown a diagnosis error instead of the real one is
/// worse off than an agent shown no diagnosis at all.
fn why_it_failed(
    driver: &Arc<dyn Provider>,
    descriptor: &aad_core::WorkflowDescriptor,
    failing_step: &str,
) -> Option<Value> {
    // The window and locator come from the descriptor rather than from the run:
    // they say what was being reached for, which is what needs looking at again.
    let steps = descriptor.raw.get("steps")?.as_array()?;
    let find_id = format!("{failing_step}_element");
    let window_id = format!("{failing_step}_window");

    let locator = steps
        .iter()
        .find(|step| step.get("id").and_then(Value::as_str) == Some(find_id.as_str()))
        .and_then(|step| step.get("with"))
        .and_then(|with| with.get("locator"))
        .cloned();
    let window = steps
        .iter()
        .find(|step| step.get("id").and_then(Value::as_str) == Some(window_id.as_str()))
        .and_then(|step| step.get("with"))
        .and_then(|with| with.get("window"))
        .cloned();

    let mut report = serde_json::Map::new();

    // The window first: minimised or gone explains a whole class of failures, and
    // it explains them for every element inside it at once.
    if let Some(window) = &window {
        match driver.invoke("desktop.windows_uia.list_windows@1", json!({}), None) {
            Ok(listing) => {
                let wanted_title = window.get("title").and_then(Value::as_str);
                let wanted_process = window.get("process_name").and_then(Value::as_str);
                let found = listing
                    .get("windows")
                    .and_then(Value::as_array)
                    .and_then(|windows| {
                        windows.iter().find(|candidate| {
                            let title_matches = wanted_title.is_none_or(|want| {
                                candidate
                                    .get("title")
                                    .and_then(Value::as_str)
                                    .is_some_and(|title| title.contains(want))
                            });
                            let process_matches = wanted_process.is_none_or(|want| {
                                candidate
                                    .get("process_name")
                                    .and_then(Value::as_str)
                                    .is_some_and(|name| name.eq_ignore_ascii_case(want))
                            });
                            title_matches && process_matches
                        })
                    });
                match found {
                    Some(candidate) => {
                        report.insert(
                            "window".into(),
                            json!({
                                "present": true,
                                "title": candidate.get("title").cloned().unwrap_or(Value::Null),
                                "is_minimized": candidate
                                    .get("is_minimized")
                                    .cloned()
                                    .unwrap_or(Value::Null),
                                "is_foreground": candidate
                                    .get("is_foreground")
                                    .cloned()
                                    .unwrap_or(Value::Null),
                            }),
                        );
                    }
                    None => {
                        report.insert(
                            "window".into(),
                            json!({
                                "present": false,
                                "note": "The window the step names is not open. It may \
have been closed, or its title may have changed past the part the workflow matches on."
                            }),
                        );
                    }
                }
            }
            Err(error) => {
                report.insert("window".into(), json!({"unreadable": brief(&error)}));
            }
        }
    }

    // Then the element. `enabled`, `offscreen` and `read_only` are the three states
    // that turn "the action failed" into a reason.
    if let (Some(locator), Some(window)) = (&locator, &window) {
        let request = json!({"window": window, "locator": locator, "expect": "one"});
        match driver.invoke("desktop.windows_uia.find@1", request, None) {
            Ok(found) => {
                let node = found.get("node").cloned().unwrap_or(Value::Null);
                report.insert(
                    "element".into(),
                    json!({
                        "present": true,
                        "states": node.get("states").cloned().unwrap_or(Value::Null),
                        "actions": node.get("actions").cloned().unwrap_or(Value::Null),
                        "name": node.get("name").cloned().unwrap_or(Value::Null),
                        "value": node.get("value").cloned().unwrap_or(Value::Null),
                    }),
                );
            }
            Err(error) => {
                // Not the original failure -- the original stays where it is. This
                // only says the element could not be looked at now.
                report.insert(
                    "element".into(),
                    json!({
                        "present": false,
                        "looking_failed": brief(&error),
                    }),
                );
            }
        }
    }

    if report.is_empty() {
        None
    } else {
        Some(Value::Object(report))
    }
}

/// looks like a broken recording rather than a mis-wired caller.
/// Every `uses` in a descriptor, nested steps included.
fn uses_of(value: &Value, found: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            if let Some(uses) = map.get("uses").and_then(Value::as_str) {
                found.push(uses.to_string());
            }
            map.values().for_each(|child| uses_of(child, found));
        }
        Value::Array(items) => items.iter().for_each(|child| uses_of(child, found)),
        _ => {}
    }
}

/// Whether a workflow drives the desktop only through saved control steps.
///
/// Those steps go through the session, which serialises each request itself,
/// so the caller must not hold the session's gate around the run; a workflow
/// calling the native drivers directly needs the caller to hold it. One that
/// does both cannot be serialised either way and is refused.
pub(crate) fn steps_through_session(arguments: &Value) -> Result<bool, String> {
    let (name, descriptor) = compiled_workflow(arguments)?;
    let mut uses = Vec::new();
    uses_of(&descriptor.raw, &mut uses);
    let steps = uses
        .iter()
        .any(|u| u.starts_with(&format!("{}.", aad_control::steps::PROVIDER)));
    let native = uses.iter().any(|u| u.starts_with("desktop."));
    if steps && native {
        return Err(failure(
            "MCP.MIXED_WORKFLOW",
            &format!("workflow {name:?} mixes saved control steps with direct driver actions"),
            Some("Save it again as control steps only, or as driver actions only."),
        ));
    }
    Ok(steps)
}

/// The permissions a workflow run over MCP is granted. Only reached when
/// whoever started the server granted input.
pub(crate) const WORKFLOW_PERMISSIONS: [&str; 2] = ["desktop.input", "desktop.observe"];

/// The `run_workflow` arguments that only mean something for a durable run.
const DURABLE_ONLY: [&str; 4] = ["durable_actions", "fallback_in_memory", "run_id", "wait_ms"];

/// Refuse arguments the schema does not declare.
///
/// The published schema says `additionalProperties: false`; enforcing it here
/// means a misspelt `durable` is an error rather than a silently in-memory run.
pub(crate) fn check_arguments(arguments: &Value, allowed: &[&str]) -> Result<(), String> {
    let Some(fields) = arguments.as_object() else {
        return Err(failure(
            "MCP.INVALID_ARGUMENT",
            "arguments must be an object",
            None,
        ));
    };
    if let Some(unknown) = fields.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(failure(
            "MCP.INVALID_ARGUMENT",
            &format!("unknown argument {unknown:?}"),
            Some(&format!("Accepted arguments: {}.", allowed.join(", "))),
        ));
    }
    Ok(())
}

/// Whether a `run_workflow` call asked for a durable run.
pub(crate) fn wants_durable(arguments: &Value) -> bool {
    arguments.get("durable").and_then(Value::as_bool) == Some(true)
}

/// Check `run_workflow` arguments for the mode they were sent in.
pub(crate) fn check_run_arguments(arguments: &Value, durable: bool) -> Result<(), String> {
    let mut allowed = vec!["name", "inputs", "durable"];
    if durable {
        allowed.extend(DURABLE_ONLY);
    } else if let Some(stray) = DURABLE_ONLY
        .iter()
        .find(|field| arguments.get(**field).is_some())
    {
        return Err(failure(
            "MCP.INVALID_ARGUMENT",
            &format!("{stray} only applies to a durable run"),
            Some("Pass durable: true as well, or leave it out."),
        ));
    }
    check_arguments(arguments, &allowed)?;
    match arguments.get("durable") {
        None | Some(Value::Bool(_)) => Ok(()),
        Some(_) => Err(failure(
            "MCP.INVALID_ARGUMENT",
            "durable must be a boolean",
            None,
        )),
    }
}

/// Refused by name before anything runs. A script step executes arbitrary
/// code, and an agent choosing to run a workflow is not the same as a person
/// deciding to trust that code.
pub(crate) fn refuse_scripts(
    name: &str,
    descriptor: &aad_core::WorkflowDescriptor,
) -> Result<(), String> {
    if uses_scripts(&descriptor.raw) {
        return Err(failure(
            "MCP.SCRIPTS_REFUSED",
            &format!("workflow {name:?} contains a script step, which this server will not run"),
            Some(
                "Scripts execute arbitrary code, so they must be run deliberately \
by a person: use `aad run <file> --allow-scripts`.",
            ),
        ));
    }
    Ok(())
}

/// The workflow inputs a call supplied.
pub(crate) fn workflow_inputs(arguments: &Value) -> Result<serde_json::Map<String, Value>, String> {
    match arguments.get("inputs") {
        None | Some(Value::Null) => Ok(serde_json::Map::new()),
        Some(Value::Object(map)) => Ok(map.clone()),
        Some(_) => Err(failure(
            "MCP.INVALID_ARGUMENT",
            "inputs must be an object",
            None,
        )),
    }
}

/// The same registry the CLI builds, so a workflow behaves identically
/// whether a person ran it or an agent did.
pub(crate) fn session_providers(
    session: &Arc<aad_control::Session>,
    timings: Option<Arc<aad_control::steps::StepTimings>>,
) -> Result<aad_runtime::ProviderRegistry, String> {
    let mut providers = aad_runtime::ProviderRegistry::new();
    // The session's own native instances, so a workflow shares the snapshot
    // store and input serialisation of the tools that observed the desktop.
    for provider in session.providers() {
        providers.insert(provider.clone());
    }
    let mut steps = aad_control::steps::StepProvider::new(session.clone());
    if let Some(timings) = timings {
        steps = steps.with_timings(timings);
    }
    providers.insert(Arc::new(steps));
    aad_ocr::register(&mut providers)
        .map_err(|error| failure(&error.code, &error.message, None))?;
    Ok(providers)
}

pub(crate) fn run_workflow(
    session: &Arc<aad_control::Session>,
    arguments: &Value,
    cancel: Option<&aad_runtime::CancellationToken>,
) -> Result<Value, String> {
    check_run_arguments(arguments, false)?;
    let (name, descriptor) = compiled_workflow(arguments)?;
    refuse_scripts(&name, &descriptor)?;
    execute_compiled(
        session,
        descriptor,
        arguments,
        aad_runtime::RunOptions {
            cancel: cancel
                .map(aad_runtime::CancellationToken::shared_flag)
                .unwrap_or_default(),
            ..Default::default()
        },
    )
}

pub(crate) fn run_inline(
    session: &Arc<aad_control::Session>,
    arguments: &Value,
    cancel: &aad_runtime::CancellationToken,
) -> Result<Value, String> {
    check_arguments(arguments, &["steps", "inputs"])?;
    let (_, descriptor) = compile_steps("inline", arguments, MAX_INLINE_STEPS)?;
    let options = aad_runtime::RunOptions {
        cancel: cancel.shared_flag(),
        max_duration: Some(std::time::Duration::from_secs(30)),
        ..Default::default()
    };
    execute_compiled(session, descriptor, arguments, options)
}

// A workflow error can originate outside the desktop driver. Never copy
// arbitrary fields from it into a typing receipt.
fn keyboard_mapping_receipt(uses: &str, args: &Value, error: &AutomationError) -> Option<Value> {
    let action = &args["step"]["action"];
    let typing = match uses {
        "control.session.act@1" if action["type"] == "type_text" => action,
        "desktop.linux_atspi.type_text@1" => args,
        _ => return None,
    };
    // The runtime wraps only cancellations before dispatch this way.
    let source = if error.code == "WORKFLOW.CANCELLED" && error.effect == "not_applied" {
        error.cause.as_deref().filter(|cause| {
            matches!(
                cause.code.as_str(),
                "CONTROL.CANCELLED" | "DRIVER.CANCELLED"
            ) && cause.effect == "not_applied"
        })?
    } else {
        error
    };
    let mapping = source.details.get("keyboard_mapping")?;
    if typing
        .get("mode")
        .is_some_and(|mode| !mode.is_null() && mode != "unicode")
        || mapping["modified"] != true
        || mapping["scope"] != "x11_core_keyboard"
        || !matches!(
            mapping["restore"].as_str(),
            Some("restored" | "failed" | "conflict" | "unknown")
        )
    {
        return None;
    }
    let mut receipt = json!({"keyboard_mapping":{
        "modified": true, "scope": "x11_core_keyboard", "restore": mapping["restore"]
    }});
    if let Some(p) = source.details.get("input_progress") {
        if let (Some(delivered), Some(total), Some(released)) = (
            p["delivered"].as_u64(),
            p["total"].as_u64(),
            p["released"].as_bool(),
        ) {
            if p["unit"] == "codepoint" && delivered <= total {
                receipt["input_progress"] = json!({
                    "unit":"codepoint", "delivered":delivered, "total":total, "released":released
                });
            }
        }
    }
    Some(receipt)
}

fn execute_compiled(
    session: &Arc<aad_control::Session>,
    descriptor: aad_core::WorkflowDescriptor,
    arguments: &Value,
    options: aad_runtime::RunOptions,
) -> Result<Value, String> {
    let name = &descriptor.name;
    let inputs = workflow_inputs(arguments)?;
    let mut providers_used = descriptor
        .steps
        .iter()
        .filter_map(|step| step.get("uses").and_then(Value::as_str));
    let is_control_step = |uses: &str| uses.starts_with("control.session.");
    let typed =
        providers_used.next().is_some_and(is_control_step) && providers_used.all(is_control_step);
    let timings = Arc::new(aad_control::steps::StepTimings::default());
    let providers = session_providers(session, Some(timings.clone()))?;
    let artifacts = Arc::new(aad_runtime::ArtifactStore::default());

    let result = aad_runtime::run(
        &descriptor,
        options
            .with_inputs(inputs)
            .with_providers(providers)
            .with_artifacts(artifacts)
            .with_granted_permissions(WORKFLOW_PERMISSIONS),
    );

    let mut progress: Vec<Value> = if typed {
        result
            .events
            .iter()
            .filter(|event| event.event_type == "step.finished")
            .map(|event| event.payload.clone())
            .collect()
    } else {
        walk_through(&descriptor, &result)
    };
    let receipts = timings.input_timing_receipts();
    for step in &mut progress {
        if let Some(receipt) = step["id"].as_str().and_then(|id| receipts.get(id)) {
            step["input_timing"] = receipt["input_timing"].clone();
            step["input_progress"] = receipt["input_progress"].clone();
        }
    }

    let mut payload = json!({
        "kind": "WorkflowRun",
        "name": name,
        "status": result.status.as_str(),
        "outputs": result.outputs,
        "executed_steps": result.executed_steps,
        "elapsed_ms": (result.duration_seconds * 1000.0).round() as u64,
        // What actually happened, step by step. `executed_steps` alone cannot tell
        // "all six succeeded" from "it reached the sixth and failed there", and
        // that difference decides whether retrying is safe: a workflow that wrote
        // a value and failed to submit will write it twice.
        "steps": progress,
    });
    if typed {
        payload["phase_timings"] = timings.snapshot();
    }
    if let Some(error) = &result.error {
        // Carry the effect through verbatim. Whether a failed step already
        // changed the desktop is the one thing the agent cannot re-derive, and
        // guessing it either way would be worse than saying so.
        payload["error"] = json!({
            "code": error.code,
            "message": error.message,
            "effect": error.effect,
            "stepId": error.location.step_id,
        });
        if error.details.contains_key("input_timing") {
            payload["error"]["details"] = json!({
                "input_timing": error.details.get("input_timing"),
                "input_progress": error.details.get("input_progress")
            });
        }
        if let Some(receipt) = error.location.step_id.as_ref().and_then(|id| {
            let step = descriptor.steps.iter().find(|step| &step.id == id)?;
            keyboard_mapping_receipt(step.get("uses")?.as_str()?, step.get("with")?, error)
        }) {
            let details = &mut payload["error"]["details"];
            details["keyboard_mapping"] = receipt["keyboard_mapping"].clone();
            if details["input_progress"].is_null() && receipt["input_progress"].is_object() {
                details["input_progress"] = receipt["input_progress"].clone();
            }
        }
        if matches!(error.code.as_str(), "INPUT.MISSING" | "STEP.INVALID") {
            let details: Map<String, Value> = [
                "missing",
                "input",
                "inputs_template",
                "inputs_json",
                "upload_inputs",
            ]
            .into_iter()
            .filter_map(|key| Some((key.to_owned(), error.details.get(key)?.clone())))
            .collect();
            if !details.is_empty() {
                payload["error"]["details"] = Value::Object(details);
            }
            if let Some(hint) = inputs::error_hint(Surface::Mcp, error) {
                payload["error"]["hint"] = json!(hint);
            }
        }
        if typed {
            let last = progress
                .iter()
                .rev()
                .find(|step| step["status"] == "succeeded");
            let next = descriptor
                .steps
                .iter()
                .position(|step| Some(&step.id) == error.location.step_id.as_ref())
                .and_then(|index| descriptor.steps.get(index + 1));
            payload["last_completed_step"] = json!(last.map(|step| &step["id"]));
            payload["next_unstarted_step"] = json!(next.map(|step| &step.id));
        }
    }

    // Only when something actually failed. A successful run should not pay for a
    // second look, nor carry one in its answer.
    if result.error.is_some() {
        let stumbled = progress.iter().find_map(|step| {
            (step.get("status").and_then(Value::as_str) == Some("failed"))
                .then(|| step.get("id").and_then(Value::as_str))
                .flatten()
        });
        let windows = session
            .providers()
            .iter()
            .find(|provider| provider.manifest().name == "desktop.windows_uia");
        if let (Some(failing), Some(driver)) = (stumbled, windows) {
            if let Some(context) = why_it_failed(driver, &descriptor, failing) {
                // Deliberately beside the error rather than inside it: this is a
                // fresh reading taken afterwards, not part of what the engine
                // reported, and conflating the two would misdate it.
                payload["at_the_time_of_failure"] = context;
            }
        }
    }

    Ok(payload)
}

/// The parts of a provider error a caller acts on.
pub(crate) fn brief(error: &AutomationError) -> Value {
    let mut payload = json!({
        "code": error.code,
        "message": error.message,
        "retryable": error.retryable,
        "effect": error.effect,
    });
    if !error.details.is_empty() {
        payload["details"] = Value::Object(error.details.clone());
    }
    payload
}

#[cfg(test)]
pub(crate) mod tests {

    #[test]
    fn writing_to_a_file_is_not_offered_over_mcp() {
        // Reading a window is declared read_only. Landing bytes on disk breaks
        // that, and an MCP client has no trusted directory convention -- handing
        // it an arbitrary path puts the permission decision with the party that
        // has the least context. The CLI is where a person supplies the path.
        for tool in catalogue() {
            let properties = tool.schema["properties"].as_object();
            let Some(properties) = properties else {
                continue;
            };
            for forbidden in ["out", "path", "file", "output_path", "written_to"] {
                assert!(
                    !properties.contains_key(forbidden),
                    "{} must not take {forbidden:?}",
                    tool.name
                );
            }
        }
    }

    /// Build a RunResult carrying the events a real run emits, so the folding is
    /// tested against the shape the engine actually produces rather than a guess.
    /// Measured on this desktop: 26 events for a two-action workflow, with `id`
    /// and `status` on `step.finished`.
    fn run_with(steps: &[(&str, &str)]) -> aad_runtime::RunResult {
        let events = steps
            .iter()
            .enumerate()
            .map(|(index, (id, status))| aad_runtime::RunEvent {
                run_id: "r".into(),
                seq: index as u64 + 1,
                event_type: "step.finished".into(),
                payload: json!({"id": id, "status": status}),
                created_at: "2026-01-01T00:00:00Z".into(),
            })
            .collect();
        aad_runtime::RunResult {
            run_id: "r".into(),
            workflow: "w".into(),
            plan_digest: "d".into(),
            status: aad_runtime::RunStatus::Failed,
            outputs: serde_json::Map::new(),
            return_value: None,
            error: None,
            executed_steps: steps.len() as u64,
            duration_seconds: 0.0,
            started_at: "2026-01-01T00:00:00Z".into(),
            finished_at: "2026-01-01T00:00:00Z".into(),
            events,
            artifacts: None,
        }
    }

    fn legacy_summary(actions: &[&str], events: &[(&str, &str)]) -> Vec<Value> {
        use aad_runtime::assemble::{assemble, PerformedStep};

        let actions: Vec<_> = actions
            .iter()
            .map(|&action| PerformedStep {
                action: action.into(),
                locator: json!({"name": "Source"}),
                window: json!({"title": "Fixture"}),
                argument: None,
                parameters: Default::default(),
                destination: (action == "drag").then(|| json!({"name": "Destination"})),
                protected: false,
            })
            .collect();
        let raw = assemble("summary", &actions).unwrap();
        let descriptor = aad_core::compile_descriptor(raw, None).unwrap();
        walk_through(&descriptor, &run_with(events))
    }

    #[test]
    fn a_run_that_stopped_halfway_says_which_step_did_it() {
        // The problem this solves: `executed_steps` alone cannot tell "all of them
        // succeeded" from "it reached the last one and failed there". An agent
        // reading the first meaning retries blindly, and a workflow that wrote a
        // value and failed to submit writes it twice.
        let steps = legacy_summary(
            &["invoke", "invoke"],
            &[
                ("step_1_window", "succeeded"),
                ("step_1_element", "succeeded"),
                ("step_1", "succeeded"),
                ("step_2_window", "succeeded"),
                ("step_2_element", "succeeded"),
                ("step_2", "failed"),
            ],
        );

        assert_eq!(
            steps.len(),
            2,
            "two performed actions, not six executed steps"
        );
        assert_eq!(steps[0]["id"], "step_1");
        assert_eq!(steps[0]["status"], "succeeded");
        assert_eq!(steps[1]["id"], "step_2");
        assert_eq!(steps[1]["status"], "failed");
    }

    #[test]
    fn where_it_failed_distinguishes_not_finding_from_not_working() {
        // "could not find the element" and "found it but the action was refused"
        // call for different next moves, and the error code alone does not
        // separate them.
        let missing = legacy_summary(
            &["invoke"],
            &[("step_1_window", "succeeded"), ("step_1_element", "failed")],
        );
        assert_eq!(missing[0]["phase"], "finding the element");

        let refused = legacy_summary(
            &["invoke"],
            &[
                ("step_1_window", "succeeded"),
                ("step_1_element", "succeeded"),
                ("step_1", "failed"),
            ],
        );
        assert_eq!(refused[0]["phase"], "performing the action");

        let no_window = legacy_summary(&["invoke"], &[("step_1_window", "failed")]);
        assert_eq!(no_window[0]["phase"], "locating the window");
    }

    #[test]
    fn a_drag_run_is_reported_as_one_four_phase_action() {
        let steps = legacy_summary(
            &["drag"],
            &[
                ("step_1_window", "succeeded"),
                ("step_1_element", "succeeded"),
                ("step_1_destination", "succeeded"),
                ("step_1", "succeeded"),
            ],
        );
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0]["id"], "step_1");
        assert_eq!(steps[0]["status"], "succeeded");

        let failed = legacy_summary(
            &["drag"],
            &[
                ("step_1_window", "succeeded"),
                ("step_1_element", "succeeded"),
                ("step_1_destination", "failed"),
            ],
        );
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0]["phase"], "finding the drag destination");
    }

    #[test]
    fn a_control_step_that_ran_is_done() {
        // `aad record` and browser recordings save one control step per action,
        // with nothing expanded around it.
        let mut raw = pure_workflow();
        raw["steps"] = json!([
            {"id": "rec1_window", "type": "action", "uses": "control.session.act@1", "with": {}},
            {"id": "rec2_element", "type": "action", "uses": "control.session.act@1", "with": {}},
        ]);
        raw["outputs"] = json!({});
        let descriptor = aad_core::compile_descriptor(raw, None).unwrap();
        let steps = walk_through(
            &descriptor,
            &run_with(&[("rec1_window", "succeeded"), ("rec2_element", "succeeded")]),
        );
        assert_eq!(steps[0]["id"], "rec1_window");
        assert_eq!(steps[0]["status"], "succeeded");
        assert_eq!(steps[1]["id"], "rec2_element");
        assert_eq!(steps[1]["status"], "succeeded");
        let failed = walk_through(&descriptor, &run_with(&[("rec1_window", "failed")]));
        assert_eq!(failed[0]["status"], "failed");
        assert_eq!(failed[0]["phase"], "performing the action");
    }

    #[test]
    fn an_action_reported_only_in_part_is_not_called_done() {
        // A group missing its third entry means the run stopped before the action
        // itself. Calling that "succeeded" because nothing failed would be the
        // same false reassurance in a different shape.
        let steps = legacy_summary(
            &["invoke"],
            &[
                ("step_1_window", "succeeded"),
                ("step_1_element", "succeeded"),
            ],
        );
        assert_eq!(steps[0]["status"], "incomplete");
        assert!(
            steps[0].get("error").is_none(),
            "nothing failed, so no error"
        );
    }

    #[test]
    fn reading_a_workflow_back_says_what_it_will_touch() {
        // Step ids and types do not answer the question asked before running
        // something. An agent looking at `step_1_window` / `action` has only the
        // name and a count to decide on, and the three executed steps behind one
        // recorded action make even the count misleading.
        let raw = json!({
            "steps": [
                {"id": "step_1_window", "uses": "desktop.windows_uia.snapshot@1",
                 "with": {"window": {"process_name": "msedge.exe", "title": "Fixture"}}},
                {"id": "step_1_element", "uses": "desktop.windows_uia.find@1",
                 "with": {"locator": {"role": "edit", "automation_id": "city"}}},
                {"id": "step_1", "uses": "desktop.windows_uia.set_value@1",
                 "with": {"value": "Praha"}},
            ]
        });
        let actions = what_it_does(&raw);

        assert_eq!(actions.len(), 1, "one recorded action, not three steps");
        assert_eq!(actions[0]["action"], "set_value");
        assert_eq!(actions[0]["window"]["process_name"], "msedge.exe");
        assert_eq!(actions[0]["finds"]["automation_id"], "city");
        assert_eq!(actions[0]["writes"], "Praha");
    }

    #[test]
    fn structured_actions_are_described_without_helper_steps() {
        let raw = json!({
            "steps": [
                {"id": "step_1_window", "uses": "desktop.windows_uia.snapshot@1",
                 "with": {"window": {"process_name": "app.exe"}}},
                {"id": "step_1_element", "uses": "desktop.windows_uia.find@1",
                 "with": {"locator": {"role": "listitem", "name": "Todo"}}},
                {"id": "step_1_destination", "uses": "desktop.windows_uia.find@1",
                 "with": {"locator": {"role": "listitem", "name": "Done"}}},
                {"id": "step_1", "uses": "desktop.windows_uia.drag@1",
                 "with": {
                    "target": "${{ steps.step_1_element.output.ref }}",
                    "to": "${{ steps.step_1_destination.output.ref }}",
                    "button": "left",
                    "fraction": {"fx": 0.8, "fy": 0.5}
                 }},
            ]
        });
        let actions = what_it_does(&raw);
        assert_eq!(actions.len(), 1, "helper finds must not look like actions");
        assert_eq!(actions[0]["action"], "drag");
        assert_eq!(actions[0]["destination"]["name"], "Done");
        assert_eq!(actions[0]["parameters"]["button"], "left");
        assert_eq!(actions[0]["parameters"]["fraction"]["fx"], 0.8);
        assert!(actions[0]["parameters"].get("target").is_none());
        assert!(actions[0]["parameters"].get("to").is_none());
    }

    #[test]
    fn a_credential_is_named_rather_than_shown() {
        // Someone asking what a workflow does is not asking for its password.
        let raw = json!({
            "steps": [
                {"id": "step_1_window", "uses": "desktop.windows_uia.snapshot@1",
                 "with": {"window": {"process_name": "app.exe"}}},
                {"id": "step_1_element", "uses": "desktop.windows_uia.find@1",
                 "with": {"locator": {"role": "edit"}}},
                {"id": "step_1", "uses": "desktop.windows_uia.set_value@1",
                 "with": {"value": "${{ inputs.step_1_secret }}"}},
            ]
        });
        let actions = what_it_does(&raw);
        assert_eq!(actions[0]["needsInput"], "${{ inputs.step_1_secret }}");
        assert!(
            actions[0].get("writes").is_none(),
            "a reference is not a value to write"
        );
    }

    #[test]
    fn an_agent_can_keep_what_it_worked_out() {
        // Without this an agent explores a window, acts, and loses all of it when
        // the session ends: the next run starts from control_observe again. The
        // targets it holds are no help -- a snapshot handle stops resolving once
        // the snapshot is gone.
        let tools = catalogue();
        let saving = tools
            .iter()
            .find(|tool| tool.name == "save_workflow")
            .expect("an agent needs a way to save what it did");
        assert!(saving.mutating, "it writes a file");

        let properties = &saving.schema["properties"];
        // It takes the steps, not a descriptor. Expanding one performed action
        // into engine steps is exactly what goes wrong when written by hand.
        assert!(properties.get("steps").is_some());
        assert!(
            properties.get("descriptor").is_none() && properties.get("workflow").is_none(),
            "compiling is this tool's job, not the caller's"
        );

        let step = &saving.schema["properties"]["steps"]["items"];
        assert_eq!(step["required"], json!(["app"]));
        assert_eq!(step["oneOf"][0]["required"], json!(["locator", "action"]));
        assert_eq!(step["additionalProperties"], false);
        assert_eq!(step["properties"]["locator"]["additionalProperties"], false);
        // The actions are control_act's, so every provider's can be saved.
        let variants = step["properties"]["action"]["oneOf"].as_array().unwrap();
        // Except secret_input: protected input is immediate-only and never saved.
        for action in aad_control::ACTION_NAMES {
            let savable = variants
                .iter()
                .any(|variant| variant["properties"]["type"]["const"] == *action);
            if action == "secret_input" {
                assert!(!savable, "secret_input must never be savable");
            } else {
                assert!(savable, "{action} must be savable");
            }
        }
        let drag = variants
            .iter()
            .find(|variant| variant["properties"]["type"]["const"] == "drag")
            .unwrap();
        for variant in variants.iter().filter(|v| {
            matches!(
                v["properties"]["type"]["const"].as_str(),
                Some("upload" | "choose_files")
            )
        }) {
            assert_eq!(
                variant["required"],
                json!(["type"]),
                "a saved step may bind files at run time"
            );
        }
        assert!(
            drag["properties"].get("to").is_none(),
            "a saved drag names its destination by locator, in the step's `to`"
        );
        assert!(step["properties"]["to"].is_object());
    }

    #[test]
    fn the_schema_warns_against_the_two_things_that_break_replay() {
        // Both were found the hard way on this desktop: a window id works in the
        // session that recorded it and never again, and a title carrying the open
        // document or a live status stops matching as soon as the application is
        // used.
        let tools = catalogue();
        let saving = tools
            .iter()
            .find(|tool| tool.name == "save_workflow")
            .expect("save_workflow");
        let app = &saving.schema["properties"]["steps"]["items"]["properties"]["app"];

        let described = app["description"].as_str().unwrap_or_default();
        assert!(
            described.contains("ids are assigned"),
            "say why an id will not do: {described:?}"
        );
        for id in ["window_id", "resource_id"] {
            assert!(
                app["properties"].get(id).is_none(),
                "and do not accept a {id}"
            );
        }
        assert_eq!(app["additionalProperties"], false);

        let title = app["properties"]["title"]["description"]
            .as_str()
            .unwrap_or_default();
        assert!(
            title.contains("does not change") || title.contains("varies"),
            "warn that titles move: {title:?}"
        );
    }

    #[test]
    fn a_credential_is_declared_rather_than_written_down() {
        let tools = catalogue();
        let saving = tools
            .iter()
            .find(|tool| tool.name == "save_workflow")
            .expect("save_workflow");
        let input = saving.schema["properties"]["steps"]["items"]["properties"]["input"]
            ["description"]
            .as_str()
            .unwrap_or_default();
        assert!(
            input.contains("input") && input.contains("credential"),
            "an agent has to know a password is not stored: {input:?}"
        );
    }

    use super::*;

    #[test]
    fn every_tool_publishes_a_usable_schema() {
        for tool in catalogue() {
            assert!(!tool.name.is_empty());
            assert!(
                tool.description.len() > 20,
                "{} needs a description an agent can act on",
                tool.name
            );
            assert_eq!(tool.schema["type"], "object", "{}", tool.name);
            // A permissive schema lets an agent send anything and get a
            // confusing failure later; every tool must be strict.
            assert_eq!(
                tool.schema["additionalProperties"],
                json!(false),
                "{} must reject unknown arguments",
                tool.name
            );
        }
    }

    #[test]
    fn tool_names_are_unique() {
        let mut names: Vec<&str> = catalogue().iter().map(|tool| tool.name).collect();
        let count = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), count);
    }

    fn raw_coordinate_property(schema: &Value, path: &str) -> Option<String> {
        if let Some(entries) = schema.as_array() {
            return entries.iter().enumerate().find_map(|(index, entry)| {
                raw_coordinate_property(entry, &format!("{path}[{index}]"))
            });
        }
        if let Some(properties) = schema["properties"].as_object() {
            for name in properties.keys() {
                if ["x", "y", "point", "coordinates", "position"].contains(&name.as_str()) {
                    return Some(format!("{path}.properties.{name}"));
                }
            }
        }
        schema
            .as_object()?
            .iter()
            .find_map(|(name, child)| raw_coordinate_property(child, &format!("{path}.{name}")))
    }

    #[test]
    fn nested_selectors_cannot_smuggle_in_a_coordinate() {
        for tool in list_payload()["tools"].as_array().unwrap() {
            let found =
                raw_coordinate_property(&tool["inputSchema"], tool["name"].as_str().unwrap());
            assert!(found.is_none(), "raw screen coordinate at {found:?}");
        }
    }

    #[test]
    fn no_tool_accepts_raw_screen_coordinates() {
        // Clicking a coordinate an agent invented is precisely the failure mode
        // the snapshot discipline exists to prevent.
        for tool in catalogue() {
            let properties = tool.schema["properties"].as_object().unwrap();
            for forbidden in ["x", "y", "point", "coordinates", "position"] {
                assert!(
                    !properties.contains_key(forbidden),
                    "{} must not accept {forbidden}",
                    tool.name
                );
            }
        }
    }

    #[test]
    fn coordinate_guard_reaches_deep_schema_branches() {
        for keyword in ["oneOf", "anyOf", "allOf", "prefixItems"] {
            let schema = json!({"properties":{"action":{(keyword):[
                {"items":{"properties":{"input_timing":{"properties":{"coordinates":{"type":"array"}}}}}}
            ]}}});
            assert_eq!(raw_coordinate_property(&schema, "tool"), Some(format!(
                "tool.properties.action.{keyword}[0].items.properties.input_timing.properties.coordinates"
            )));
        }
        for keyword in ["$defs", "definitions", "patternProperties"] {
            let schema =
                json!({(keyword):{"nested": {"additionalProperties":{"properties":{"point":{}}}}}});
            assert_eq!(
                raw_coordinate_property(&schema, "tool"),
                Some(format!(
                    "tool.{keyword}.nested.additionalProperties.properties.point"
                ))
            );
        }
    }

    #[test]
    fn an_unknown_tool_is_reported_rather_than_guessed() {
        let error = find("teleport");
        assert!(error.is_none());
    }

    #[test]
    fn the_list_payload_matches_the_catalogue() {
        let payload = list_payload();
        assert_eq!(
            payload["tools"].as_array().unwrap().len(),
            catalogue().len()
        );
    }

    #[test]
    fn probing_the_environment_needs_no_desktop() {
        // The tool must answer even where automation itself cannot run.
        let offline = call_without_driver("probe_environment", &json!({})).unwrap();
        assert_eq!(offline["kind"], "CapabilityProbe");
    }

    /// Point the recordings store at a scratch directory for one test.
    ///
    /// The store is chosen by an environment variable, which is process-wide, so
    /// these tests hold a lock and run one at a time rather than fighting over it.
    pub(crate) struct ScratchStore {
        pub(crate) directory: std::path::PathBuf,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    static STORE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    impl ScratchStore {
        pub(crate) fn new(label: &str) -> Self {
            let lock = STORE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
            let directory = std::env::temp_dir().join(format!(
                "aad-mcp-{label}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&directory);
            std::fs::create_dir_all(&directory).expect("scratch store");
            // SAFETY: serialised by STORE_LOCK.
            unsafe { std::env::set_var("AAD_RECORDINGS_DIR", &directory) };
            Self {
                directory,
                _lock: lock,
            }
        }

        pub(crate) fn save(&self, name: &str, descriptor: Value) {
            aad_runtime::recordings::save_workflow(name, &descriptor).expect("save");
        }
    }

    impl Drop for ScratchStore {
        fn drop(&mut self) {
            unsafe { std::env::remove_var("AAD_RECORDINGS_DIR") };
            let _ = std::fs::remove_dir_all(&self.directory);
        }
    }

    /// A workflow that needs no desktop, so a run can be asserted end to end.
    pub(crate) fn pure_workflow() -> Value {
        json!({
            "apiVersion": "ai-auto-desktop.dev/v1alpha1",
            "kind": "Workflow",
            "metadata": {"name": "mcp.pure"},
            "budgets": {"max_duration": "30s", "max_executed_steps": 20},
            "inputs": {"who": {"schema": {"type": "string"}, "default": "world"}},
            "variables": {
                "greeting": {"schema": {"type": "string"}, "mutable": true, "initial": ""}
            },
            "steps": [{
                "id": "greet", "type": "set",
                "assign": {"vars.greeting": "${{ inputs.who }}"}
            }],
            "outputs": {"greeting": {"value": "${{ vars.greeting }}"}}
        })
    }

    /// A backend with one clickable button, so a recorded `action` step has
    /// somewhere real to land without touching the actual desktop.
    struct StubBackend;

    fn stub_window() -> aad_desktop::WindowInfo {
        aad_desktop::WindowInfo {
            window_id: "w1".into(),
            title: "Fixture".into(),
            process_id: 7,
            process_name: Some("fixture.exe".into()),
            class_name: Some("FixtureClass".into()),
            bounds: Some(aad_desktop::Bounds {
                x: 0,
                y: 0,
                width: 400,
                height: 300,
            }),
            is_foreground: true,
            is_minimized: false,
        }
    }

    fn stub_node() -> aad_desktop::Node {
        aad_desktop::Node {
            node_id: "n1".into(),
            role: "Button".into(),
            name: Some("Save".into()),
            value: None,
            automation_id: Some("saveButton".into()),
            class_name: None,
            framework_id: None,
            bounds: Some(aad_desktop::Bounds {
                x: 10,
                y: 10,
                width: 60,
                height: 20,
            }),
            states: aad_desktop::States {
                enabled: Some(true),
                ..Default::default()
            },
            actions: vec!["invoke".into(), "focus".into()],
            depth: 1,
            parent_id: None,
            children: Vec::new(),
        }
    }

    impl aad_desktop::Backend for StubBackend {
        fn list_windows(&self) -> Result<Vec<aad_desktop::WindowInfo>, aad_desktop::DriverError> {
            Ok(vec![stub_window()])
        }

        fn capture(
            &self,
            _window_id: &str,
            _limits: aad_desktop::CaptureLimits,
        ) -> Result<aad_desktop::CapturedTree, aad_desktop::DriverError> {
            Ok(aad_desktop::CapturedTree {
                window: stub_window(),
                root_id: Some("n1".into()),
                truncated: false,
                nodes: vec![stub_node()],
            })
        }

        fn verify(
            &self,
            _window_id: &str,
            _node: &aad_desktop::Node,
        ) -> Result<bool, aad_desktop::DriverError> {
            Ok(true)
        }

        fn focus(&self, _w: &str, _n: &aad_desktop::Node) -> Result<(), aad_desktop::DriverError> {
            Ok(())
        }
        fn invoke(&self, _w: &str, _n: &aad_desktop::Node) -> Result<(), aad_desktop::DriverError> {
            Ok(())
        }
        fn set_value(
            &self,
            _w: &str,
            _n: &aad_desktop::Node,
            _v: &str,
        ) -> Result<(), aad_desktop::DriverError> {
            Ok(())
        }
        fn type_text(
            &self,
            _w: &str,
            _n: &aad_desktop::Node,
            _t: &str,
        ) -> Result<(), aad_desktop::DriverError> {
            Ok(())
        }
        fn pointer_click(
            &self,
            _w: &str,
            _n: &aad_desktop::Node,
        ) -> Result<(), aad_desktop::DriverError> {
            Ok(())
        }
    }

    /// A driver over the stub backend, with a private snapshot store.
    /// A session whose only native provider is the stub driver.
    pub(crate) fn stub_session() -> Arc<aad_control::Session> {
        Arc::new(
            aad_control::Session::new(Vec::new(), aad_control::Policy::default())
                .with_providers(vec![stub_driver()]),
        )
    }

    pub(crate) fn stub_driver() -> Arc<dyn Provider> {
        Arc::new(aad_desktop::UiaDriver::with_store(
            Arc::new(StubBackend),
            aad_desktop::SnapshotStore::new(8, std::time::Duration::from_secs(60)),
        ))
    }

    #[test]
    fn saving_secret_actions_refuses_before_serializing_or_echoing_input() {
        let store = ScratchStore::new("secret-save-refusal");
        for step in [
            json!({"action":{"type":"secret_input","secret_ref":"password","text":"synthetic-fixture"}}),
            json!({"uses":"desktop.macos_ax.secret_input@1","with":{"text":"synthetic-fixture"}}),
        ] {
            let error =
                call_without_driver("save_workflow", &json!({"name":"blocked","steps":[step]}))
                    .unwrap_err();
            assert!(error.contains("STORE.SECRET_INPUT_UNSUPPORTED"));
            assert!(!error.contains("synthetic-fixture"));
        }
        assert_eq!(std::fs::read_dir(&store.directory).unwrap().count(), 0);
    }

    #[test]
    fn keyboard_mapping_receipt_only_exposes_known_unicode_cleanup_fields() {
        let action = json!({"type":"type_text","text":"private"});
        let mapping = json!({"modified":true,"restore":"unknown","scope":"x11_core_keyboard",
                             "keycode":42,"text":"private"});
        let mut error = AutomationError::new("DRIVER.CANCELLED", "cancelled")
            .with_effect("not_applied")
            .with_detail(
                "input_progress",
                json!({"unit":"codepoint","delivered":0,"total":4,
                "released":true,"proven_window":42,"text":"private"}),
            )
            .with_detail("keyboard_mapping", mapping);
        let control = |action: &Value, error: &AutomationError| {
            keyboard_mapping_receipt(
                "control.session.act@1",
                &json!({"step":{"action":action}}),
                error,
            )
        };
        let wrapped = AutomationError::new("WORKFLOW.CANCELLED", "cancelled")
            .with_effect("not_applied")
            .with_cause(error.clone());
        assert_eq!(
            control(&action, &error),
            Some(json!({
                "keyboard_mapping":{"modified":true,"restore":"unknown","scope":"x11_core_keyboard"},
                "input_progress":{"unit":"codepoint","delivered":0,"total":4,"released":true}
            }))
        );
        assert_eq!(control(&action, &wrapped), control(&action, &error));
        assert_eq!(
            keyboard_mapping_receipt("desktop.linux_atspi.type_text@1", &json!({}), &wrapped),
            control(&action, &error)
        );
        assert!(
            keyboard_mapping_receipt("desktop.linux_atspi.click@1", &json!({}), &error).is_none()
        );
        for other in [
            json!({"type":"click"}),
            json!({"type":"type_text","mode":"keys"}),
        ] {
            assert!(control(&other, &error).is_none());
        }
        error.details.get_mut("keyboard_mapping").unwrap()["restore"] = json!("private");
        assert!(control(&action, &error).is_none());
    }

    #[test]
    fn invalid_typo_modes_are_refused_before_saving_or_running_steps() {
        let store = ScratchStore::new("invalid-typing-save");
        for (mode, text) in [("unicode", "abc"), ("keys", "你好"), ("keys", "a\nb")] {
            let step = json!({
                "app":{"provider":"desktop.linux_atspi","title":"typing fixture"},
                "locator":{"role":"entry","name":"Editor"},
                "action":{"type":"type_text","text":text,"mode":mode,"input_timing":{"typo_correction":true}}
            });
            let args = json!({"name":"invalid", "steps":[step]});
            let error = call_without_driver("save_workflow", &args).unwrap_err();
            let error: Value = serde_json::from_str(&error).unwrap();
            assert_eq!(error["code"], "STEP.INVALID");
            assert!(error["message"]
                .as_str()
                .unwrap()
                .contains("typo_correction"));
            let error = run_inline(
                &stub_session(),
                &json!({"steps":[step]}),
                &aad_runtime::CancellationToken::new(),
            )
            .unwrap_err();
            let error: Value = serde_json::from_str(&error).unwrap();
            assert_eq!(error["code"], "STEP.INVALID");
            assert_eq!(std::fs::read_dir(&store.directory).unwrap().count(), 0);
        }
    }

    #[test]
    fn structured_actions_survive_the_mcp_save_and_describe_round_trip() {
        let store = ScratchStore::new("structured-save");
        let app = json!({"provider": "desktop.windows_uia", "process": "fixture.exe"});
        let saved = call_without_driver(
            "save_workflow",
            &json!({
                "name": "structured_actions",
                "steps": [
                    {
                        "app": app,
                        "locator": {"role": "edit", "name": "Editor"},
                        "action": {"type": "key", "keys": ["ctrl", "a"]}
                    },
                    {
                        "app": app,
                        "locator": {"role": "listitem", "name": "Todo"},
                        "action": {
                            "type": "drag",
                            "button": "left",
                            "fraction": {"fx": 0.8, "fy": 0.5},
                            "to_fraction": {"fx": 0.2, "fy": 0.5}
                        },
                        "to": {"role": "listitem", "name": "Done"}
                    },
                    {
                        "app": app,
                        "locator": {"role": "text", "name": "Moved"},
                        "check": {"present": true, "within_ms": 2000}
                    },
                    {
                        "app": {"provider":"desktop.linux_atspi", "title":"click fixture"},
                        "locator": {"role":"push_button", "name":"Target"},
                        "action": {"type":"click", "input_timing":{"seed":42,"speed":1.5}}
                    },
                    {
                        "app":{"provider":"desktop.linux_atspi","title":"wheel fixture"},
                        "locator":{"role":"scroll_pane","name":"Target list"},
                        "action":{"type":"scroll","direction":"right","notches":5,"fraction":{"fx":0.25,"fy":0.75},"input_timing":{"seed":42,"speed":2.0}}
                    },
                    {
                        "app": {"provider":"desktop.linux_atspi", "title":"typing fixture"},
                        "locator": {"role":"entry", "name":"Editor"},
                        "action": {"type":"type_text", "text":"AaLLoo!!, .? Zz", "mode":"keys", "input_timing":{"seed":18,"speed":1,"typo_correction":true}}
                    }
                ]
            }),
        )
        .expect("save structured actions");
        assert_eq!(saved["executed_steps"], 6);
        assert!(saved["recording_path"].is_string());

        let stored: Value = serde_json::from_str(
            &std::fs::read_to_string(store.directory.join("structured_actions.workflow.json"))
                .expect("read saved workflow"),
        )
        .expect("parse saved workflow");
        assert_eq!(stored["steps"][0]["id"], "s1");
        assert_eq!(stored["steps"][0]["uses"], "control.session.act@1");
        assert_eq!(stored["steps"][2]["uses"], "control.session.check@1");
        assert_eq!(
            stored["steps"][1]["with"]["step"]["action"]["to_fraction"]["fx"],
            0.2
        );

        // The recording beside it is what the desktop app and `aad record` use.
        let recording: Value = serde_json::from_str(
            &std::fs::read_to_string(saved["recording_path"].as_str().unwrap())
                .expect("read saved recording"),
        )
        .expect("parse saved recording");
        assert_eq!(
            aad_control::steps::steps_of(&recording)
                .expect("steps")
                .len(),
            6
        );

        let described =
            call_without_driver("describe_workflow", &json!({"name": "structured_actions"}))
                .expect("describe structured actions");
        let actions = described["actions"].as_array().unwrap();
        assert_eq!(actions.len(), 6);
        assert_eq!(actions[0]["action"], "key");
        assert_eq!(actions[0]["app"]["process"], "fixture.exe");
        assert_eq!(actions[0]["parameters"]["keys"], json!(["ctrl", "a"]));
        assert_eq!(actions[1]["finds"]["name"], "Todo");
        assert_eq!(actions[1]["destination"]["name"], "Done");
        assert_eq!(actions[2]["action"], "check");
        assert_eq!(actions[3]["finds"]["name"], "Target");
        assert_eq!(
            actions[3]["parameters"]["input_timing"],
            json!({"seed":42,"speed":1.5})
        );
        assert_eq!(
            actions[4]["parameters"]["input_timing"],
            json!({"seed":42,"speed":2.0})
        );
        assert_eq!(
            actions[4]["parameters"]["fraction"],
            json!({"fx":0.25,"fy":0.75})
        );
        assert_eq!(actions[4]["parameters"]["direction"], "right");
        assert_eq!(actions[4]["parameters"]["notches"], 5);
        let options = json!({"seed":18,"speed":1,"typo_correction":true});
        assert_eq!(actions[5]["parameters"]["input_timing"], options);
        assert_eq!(
            stored["steps"][5]["with"]["step"]["action"]["input_timing"],
            options
        );
        assert_eq!(
            stored["steps"][5]["with"]["step"]["locator"]["name"],
            "Editor"
        );
    }

    #[test]
    fn saved_text_from_an_input_is_not_written_down() {
        let store = ScratchStore::new("input-save");
        let saved = call_without_driver(
            "save_workflow",
            &json!({
                "name": "sign_in",
                "steps": [{
                    "app": {"process": "fixture.exe"},
                    "locator": {"role": "edit", "states": {"protected": true}},
                    "action": {"type": "fill", "value": "hunter2"},
                    "input": {"name": "password", "sensitive": true}
                }]
            }),
        )
        .expect("save");
        assert_eq!(saved["inputs_required"], json!(["password"]));
        for file in ["sign_in.workflow.json", "sign_in.recording.json"] {
            let body = std::fs::read_to_string(store.directory.join(file)).unwrap_or_default();
            assert!(!body.is_empty(), "{file} was written");
            assert!(!body.contains("hunter2"), "{file} must not hold the secret");
        }
        let described = call_without_driver("describe_workflow", &json!({"name": "sign_in"}))
            .expect("describe");
        assert_eq!(
            described["actions"][0]["needsInput"],
            "${{ inputs.password }}"
        );
        assert!(described["actions"][0].get("writes").is_none());
    }

    #[test]
    fn session_bound_and_malformed_steps_are_refused_before_writing() {
        let store = ScratchStore::new("bad-steps");
        let app = json!({"process": "fixture.exe"});
        for (step, code) in [
            (
                json!({"app": app, "locator": {"node_id": "n4"}, "action": {"type": "invoke"}}),
                "STEP.INVALID",
            ),
            (
                json!({"app": app, "locator": {"role": "button", "within": {"node_id": "n1"}}, "action": {"type": "invoke"}}),
                "STEP.INVALID",
            ),
            (
                json!({"app": app, "locator": {"role": "button"}}),
                "STEP.INVALID",
            ),
            (
                json!({"app": app, "locator": {"role": "edit"}, "action": {"type": "fill"}}),
                "STEP.INVALID",
            ),
            (
                json!({"app": {}, "locator": {"role": "button"}, "action": {"type": "invoke"}}),
                "STEP.INVALID",
            ),
            (
                json!({"app": app, "locator": {"role": "item"}, "action": {"type": "drag"}}),
                "STEP.INVALID",
            ),
            (
                json!({"app": {"window_id": "hwnd:1"}, "locator": {"role": "button"}, "action": {"type": "invoke"}}),
                "STEP.INVALID",
            ),
        ] {
            let refused = call_without_driver(
                "save_workflow",
                &json!({"name": "refused", "steps": [step]}),
            )
            .expect_err("refused");
            let payload: Value = serde_json::from_str(&refused).expect("structured");
            assert_eq!(payload["code"], code, "{step}: {payload}");
        }
        assert!(
            std::fs::read_dir(&store.directory)
                .unwrap()
                .next()
                .is_none(),
            "nothing is written for a refused workflow"
        );
    }

    #[test]
    fn saved_workflows_are_listed_by_name() {
        let store = ScratchStore::new("list");
        store.save("checkout", pure_workflow());

        let listed = call_without_driver("list_workflows", &json!({})).expect("list");

        assert_eq!(listed["count"], json!(1));
        assert_eq!(listed["workflows"][0]["name"], json!("checkout"));
        // The directory is reported so an empty list can be explained.
        assert!(listed["directory"].as_str().is_some());
    }

    #[test]
    fn describing_a_workflow_reports_its_inputs_without_running_it() {
        let store = ScratchStore::new("describe");
        store.save("greeter", pure_workflow());

        let described = call_without_driver("describe_workflow", &json!({"name": "greeter"}))
            .expect("describe");

        assert_eq!(described["name"], json!("greeter"));
        assert_eq!(described["step_count"], json!(1));
        assert!(
            described["inputs"]["who"].is_object(),
            "declared inputs are reported"
        );
        assert_eq!(described["inputs_template"], json!({"who":"<string>"}));
        assert_eq!(described["inputs_json"], r#"{"who":"<string>"}"#);
        assert!(described["outputs"]["greeting"].is_object());
        assert!(described["runnable"].as_bool().unwrap());
        assert!(
            described["planDigest"]
                .as_str()
                .unwrap()
                .starts_with("sha256:"),
            "the digest identifies exactly what was inspected"
        );
    }

    #[test]
    fn workflow_input_errors_return_the_same_upload_template_as_description() {
        let store = ScratchStore::new("attachment-input");
        let step = serde_json::from_value(json!({
            "id":"rec1", "app":{"provider":"browser.cdp"}, "locator":{"name":"Attachments"},
            "action":{"type":"upload"}, "input":{"name":"rec1_files"}
        }))
        .unwrap();
        let mut workflow = aad_control::steps::workflow("attachment", &[step]).unwrap();
        workflow["inputs"]["label"] = json!({"schema":{"type":"string"},"required":true});
        workflow["inputs"]["secret"] =
            json!({"schema":{"type":"string"},"sensitive":true,"default":"stored secret"});
        store.save("attachment", workflow);

        let described = describe_workflow(&json!({"name":"attachment"})).unwrap();
        assert_eq!(
            described["inputs"]["rec1_files"]["schema"],
            json!({"type":"array","items":{"type":"string"}})
        );
        assert_eq!(described["inputs_template"]["secret"], "<secret>");
        assert!(described["upload_hint"]
            .as_str()
            .unwrap()
            .contains("control_capabilities.upload_dirs"));
        let session = stub_session();
        let upload_template = json!({"rec1_files":["/absolute/path/to/file"]});
        for (supplied, code) in [
            (json!({"label":"report"}), "INPUT.MISSING"),
            (
                json!({"label":"report","rec1_files":"wrong shape","secret":"supplied secret"}),
                "STEP.INVALID",
            ),
        ] {
            let result = run_workflow(
                &session,
                &json!({"name":"attachment","inputs":supplied}),
                None,
            )
            .unwrap();
            let error = &result["error"];
            assert_eq!(result["status"], "failed");
            assert_eq!(error["code"], code);
            let details = error["details"].as_object().unwrap();
            assert_eq!(details.len(), 4);
            assert_eq!(details["upload_inputs"], json!(["rec1_files"]));
            assert_eq!(details["inputs_template"], upload_template);
            assert_eq!(details["inputs_json"], upload_template.to_string());
            if code == "INPUT.MISSING" {
                assert_eq!(details["missing"], json!(["rec1_files"]));
            } else {
                assert_eq!(details["input"], "rec1_files");
            }
            let hint = error["hint"].as_str().unwrap();
            assert!(hint.contains("Merge the updated keys into your original inputs and pass the complete object in inputs when you retry."));
            assert!(hint.contains("server operator"));
            assert!(hint.contains("control_capabilities.upload_dirs"));
            assert!(!error.to_string().contains("stored secret"));
            assert!(!error.to_string().contains("supplied secret"));
        }
    }

    #[test]
    fn an_unknown_workflow_name_is_reported_with_a_way_forward() {
        let _store = ScratchStore::new("missing");

        let error = call_without_driver("describe_workflow", &json!({"name": "nope"}))
            .expect_err("a missing workflow is an error");
        let payload: Value = serde_json::from_str(&error).expect("structured error");

        assert_eq!(payload["code"], json!("STORE.NOT_FOUND"));
        assert!(
            payload["hint"].as_str().unwrap().contains("list_workflows"),
            "the agent must be told how to find the real names"
        );
        assert_eq!(payload["effect"], json!("not_applied"));
    }

    #[test]
    fn a_workflow_name_cannot_escape_the_store() {
        let _store = ScratchStore::new("escape");

        // A name is untrusted input that becomes a path. Traversal must be
        // refused by name, not resolved and then read.
        for name in ["../../secrets", "..\\..\\secrets", "a/b", "a\\b"] {
            let error =
                call_without_driver("describe_workflow", &json!({"name": name})).unwrap_err();
            let payload: Value = serde_json::from_str(&error).unwrap();
            assert_eq!(
                payload["code"],
                json!("STORE.NAME_INVALID"),
                "{name:?} must be refused as a name"
            );
        }
    }

    #[test]
    fn running_a_saved_workflow_returns_its_outputs() {
        let store = ScratchStore::new("run");
        store.save("greeter", pure_workflow());

        let result = run_workflow(
            &stub_session(),
            &json!({"name": "greeter", "inputs": {"who": "agent"}}),
            None,
        )
        .expect("run");

        assert_eq!(result["status"], json!("succeeded"));
        assert_eq!(result["outputs"]["greeting"], json!("agent"));
        assert_eq!(result["executed_steps"], json!(1));
    }

    #[test]
    fn a_recorded_workflow_reaches_the_desktop_provider() {
        // Recordings compile to `action` steps that dispatch through the desktop
        // provider. If the run is not given that provider, every real recording
        // fails on its first step -- and it fails looking like a broken
        // recording rather than a mis-wired caller, which is why this is
        // asserted with an action step rather than a pure one.
        let store = ScratchStore::new("action");
        let mut workflow = pure_workflow();
        workflow["steps"] = json!([{
            "id": "press",
            "type": "action",
            "uses": "desktop.windows_uia.find@1",
            "with": {
                "window": {"class_name": "FixtureClass"},
                "locator": {"automation_id": "saveButton"}
            }
        }]);
        workflow["variables"] = json!({});
        workflow["outputs"] = json!({});
        store.save("recorded", workflow);

        let result = run_workflow(&stub_session(), &json!({"name": "recorded"}), None)
            .expect("the run completes");

        assert_eq!(
            result["status"],
            json!("succeeded"),
            "an action step must resolve against the registered provider: {result}"
        );
        assert_eq!(result["executed_steps"], json!(1));
    }

    #[test]
    fn the_answers_name_their_fields_one_way() {
        // Eleven of the fourteen tools answered in snake_case and the workflow
        // three in camelCase, so the same number carried three names:
        // `executed_steps` from save_workflow, `stepCount` from
        // describe_workflow and `stepsExecuted` from run_workflow. An agent that
        // has read `node_id` and `snapshot_id` will guess `executed_steps`, and
        // guessing wrong reads as the field being absent rather than misspelt.
        //
        // `planDigest` and `apiVersion` are deliberately exempt: they are the
        // spec's own persisted field names, read back from checkpoints and
        // workflow documents, so renaming them here would disagree with the files
        // on disk.
        const SPEC_FIELDS: [&str; 4] = ["planDigest", "apiVersion", "stepId", "kind"];

        fn offenders(value: &Value, at: String, found: &mut Vec<String>) {
            match value {
                Value::Object(fields) => {
                    for (key, nested) in fields {
                        if key.chars().any(|c| c.is_uppercase())
                            && !SPEC_FIELDS.contains(&key.as_str())
                        {
                            found.push(format!("{at}.{key}"));
                        }
                        offenders(nested, format!("{at}.{key}"), found);
                    }
                }
                Value::Array(items) => {
                    for (at_index, nested) in items.iter().enumerate() {
                        offenders(nested, format!("{at}[{at_index}]"), found);
                    }
                }
                _ => {}
            }
        }

        let store = ScratchStore::new("naming");
        store.save("greeter", pure_workflow());

        let described = describe_workflow(&json!({"name": "greeter"})).expect("describe");
        let ran = run_workflow(
            &stub_session(),
            &json!({"name": "greeter", "inputs": {"who": "a"}}),
            None,
        )
        .expect("run");

        let mut found = Vec::new();
        offenders(&described, "describe_workflow".into(), &mut found);
        offenders(&ran, "run_workflow".into(), &mut found);
        assert!(
            found.is_empty(),
            "these fields are not snake_case: {found:?}"
        );
    }

    #[test]
    fn a_workflow_with_a_script_step_is_refused_before_it_runs() {
        let store = ScratchStore::new("scripts");
        let mut workflow = pure_workflow();
        workflow["steps"] = json!([{
            "id": "shell", "type": "script",
            "runtime": "python",
            "output_schema": {"type": "object"},
            "source": "import json; print(json.dumps({}))"
        }]);
        workflow["outputs"] = json!({});
        store.save("dangerous", workflow);

        let error = run_workflow(&stub_session(), &json!({"name": "dangerous"}), None)
            .expect_err("must be refused");
        let payload: Value = serde_json::from_str(&error).expect("structured error");

        assert_eq!(payload["code"], json!("MCP.SCRIPTS_REFUSED"));
        // Nothing ran, so the refusal must not imply a half-done run.
        assert_eq!(payload["effect"], json!("not_applied"));
        assert!(
            payload["hint"]
                .as_str()
                .unwrap()
                .contains("--allow-scripts"),
            "the refusal must say who can run it and how"
        );
    }

    #[test]
    fn describing_a_script_workflow_says_it_is_not_runnable() {
        // The limit should be discoverable from a read-only call rather than
        // only from a refused run.
        let store = ScratchStore::new("script-describe");
        let mut workflow = pure_workflow();
        workflow["steps"] = json!([{
            "id": "shell", "type": "script",
            "runtime": "python",
            "output_schema": {"type": "object"},
            "source": "print('hi')"
        }]);
        workflow["outputs"] = json!({});
        store.save("dangerous", workflow);

        let described =
            call_without_driver("describe_workflow", &json!({"name": "dangerous"})).unwrap();

        assert_eq!(described["runnable"], json!(false));
    }

    #[test]
    fn a_failing_workflow_reports_the_step_and_whether_it_took_effect() {
        let store = ScratchStore::new("failure");
        let mut workflow = pure_workflow();
        workflow["steps"] = json!([{
            "id": "boom", "type": "set",
            "assign": {"vars.greeting": "${{ vars['mis' + 'sing'] }}"}
        }]);
        store.save("broken", workflow);

        let result = run_workflow(&stub_session(), &json!({"name": "broken"}), None)
            .expect("a dynamic key is resolved during execution");
        assert_eq!(result["status"], "failed");
        assert_eq!(result["error"]["code"], "EXPRESSION.EVALUATION_FAILED");
        assert_eq!(result["error"]["effect"], "not_applied");
        assert_eq!(result["error"]["stepId"], "boom");
    }

    #[test]
    fn an_undeclared_set_read_returns_the_compiler_issue() {
        let store = ScratchStore::new("invalid-set");
        let mut workflow = pure_workflow();
        workflow["steps"] = json!([{
            "id": "assign", "type": "set",
            "assign": {"vars.greeting": "${{ vars.missing }}"}
        }]);
        store.save("broken", workflow);

        let error = run_workflow(&stub_session(), &json!({"name": "broken"}), None)
            .expect_err("an undeclared variable is a descriptor error");
        let payload: Value = serde_json::from_str(&error).unwrap();
        assert_eq!(payload["code"], "DESCRIPTOR.INVALID");
        assert_eq!(payload["effect"], "not_applied");
        let issue = &payload["issues"][0];
        assert_eq!(issue["path"], "$.steps[0].assign.vars.greeting");
        let message = issue["message"].as_str().unwrap();
        assert!(message.contains("missing"));
        assert!(message.contains("assign"));
    }

    #[test]
    fn run_workflow_rejects_inputs_that_are_not_an_object() {
        let store = ScratchStore::new("bad-inputs");
        store.save("greeter", pure_workflow());

        let error = run_workflow(
            &stub_session(),
            &json!({"name": "greeter", "inputs": "who=agent"}),
            None,
        )
        .expect_err("must be refused");
        let payload: Value = serde_json::from_str(&error).unwrap();

        assert_eq!(payload["code"], json!("MCP.INVALID_ARGUMENT"));
    }

    #[test]
    fn the_workflow_tools_are_annotated_by_what_they_actually_do() {
        let payload = list_payload();
        let tools = payload["tools"].as_array().unwrap();
        let read_only = |name: &str| -> bool {
            tools
                .iter()
                .find(|tool| tool["name"] == name)
                .and_then(|tool| tool["annotations"]["readOnlyHint"].as_bool())
                .unwrap_or_else(|| panic!("missing annotation for {name}"))
        };

        assert!(read_only("list_workflows"));
        assert!(read_only("describe_workflow"));
        // Running a workflow drives the desktop, so it must not be advertised
        // as safe to call speculatively.
        assert!(!read_only("run_workflow"));
        assert!(!read_only("run_steps"));
    }

    #[test]
    fn inline_steps_preflight_the_whole_batch_and_never_save_it() {
        let store = ScratchStore::new("inline");
        let session = stub_session();
        let token = aad_runtime::CancellationToken::new();
        let check = json!({"app":{"process":"missing"}, "locator":{"name":"field"},"check":{"present":false}});
        for args in [
            json!({"steps":[check, {"type":"script"}]}),
            json!({"steps":vec![check.clone();33]}),
            json!({"steps":[check],"durable":true}),
        ] {
            assert!(run_inline(&session, &args, &token).is_err());
        }
        let args = json!({"steps":[check,check]});
        assert_eq!(
            run_inline(&session, &args, &token).unwrap()["executed_steps"],
            2
        );
        token.cancel();
        let stopped = run_inline(&session, &args, &token).unwrap();
        assert_eq!(stopped["executed_steps"], 0);
        assert!(!store.directory.join("inline.workflow.json").exists());
        assert!(!store.directory.join("inline.recording.json").exists());
    }
}
