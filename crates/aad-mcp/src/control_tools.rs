//! Provider-independent tools. Schemas and dispatch both reject extra fields.
//!
//! These are the only way an agent looks at or acts on the desktop: list
//! targets, observe one, find an element, act on the session-bound target the
//! observation returned. Every position is a fraction of an observed element's
//! box, never a screen coordinate.
use crate::tools::Tool;
use aad_control::{
    transport::Endpoint, truncation::Truncation, Operation, PointFailureStage, Request, Response,
};
use serde_json::{json, Map, Value};

/// The one tool answered beside a running call instead of after it.
pub const CANCEL: &str = "control_cancel";

fn target_schema() -> Value {
    let mut properties = Map::new();
    for field in ["session_id", "resource_id", "observation_id", "node_id"] {
        properties.insert(
            field.into(),
            json!({"type":"string","minLength":1,"maxLength":256}),
        );
    }
    json!({
        "type": "object",
        "description": "A target exactly as control_observe or control_find returned it. \
    Quoting it proves the element was observed in this session.",
        "properties": properties,
        "required": ["session_id", "resource_id", "observation_id", "node_id"],
        "additionalProperties": false
    })
}

fn fraction_schema(what: &str) -> Value {
    json!({
        "type": "object",
        "description": format!("{what}, as a fraction of the element's box: fx and fy each \
    from 0.0 (left/top) to 1.0 (right/bottom). Omit for the centre. A position within the \
    observed element, not a screen location."),
        "properties": {
            "fx": {"type": "number", "minimum": 0.0, "maximum": 1.0},
            "fy": {"type": "number", "minimum": 0.0, "maximum": 1.0}
        },
        "required": ["fx", "fy"],
        "additionalProperties": false
    })
}

fn button_schema() -> Value {
    json!({"enum": ["left", "right", "middle"], "description": "Which button. Defaults to left."})
}

fn pointer_modifiers_schema() -> Value {
    json!({
        "type": "array", "maxItems": 4, "uniqueItems": true,
        "items": {"enum": ["ctrl", "shift", "alt", "meta"]},
        "description": "Modifier state held throughout the click or drag. meta means Windows/Command. Omit for no modifiers. Unsupported providers refuse it."
    })
}

fn hold_schema(description: &str) -> Value {
    json!({"type":"integer", "minimum":1, "maximum":5000,
        "description":format!("{description} Within this request only; input is released on completion or failure. Providers refuse unsupported holds or insufficient deadlines.")})
}

fn canvas_object_options() -> Value {
    json!({"type":"object","additionalProperties":false,"properties":{
        "source":{"enum":["auto","editor","flowchart","vision"]},
        "description":{"type":"string","minLength":1,"maxLength":1024},
        "preview":{"type":"boolean","description":"Include a numbered SVG over the verified screenshot."},
        "language":{"type":"string","minLength":1,"maxLength":35}
    }})
}

fn action_schema() -> Value {
    let files = json!({"files": {"type": "array", "minItems": 1, "maxItems": 32,
        "items": {"type": "string", "minLength": 1, "maxLength": 4096}}});
    let variant = |name: &str, description: &str, properties: Value, required: &[&str]| {
        let mut all = Map::from_iter([("type".to_string(), json!({"const": name}))]);
        all.extend(properties.as_object().unwrap().clone());
        let mut required_all = vec!["type"];
        required_all.extend_from_slice(required);
        json!({
            "type": "object",
            "description": description,
            "properties": all,
            "required": required_all,
            "additionalProperties": false
        })
    };
    json!({"oneOf": [
        variant("focus", "Give keyboard focus to the element.", json!({}), &[]),
        variant("click_object", "Find a unique object inside an observed Chromium canvas and click its centre. Match exact labels and immediate, confirmed predecessor (after) or successor (before) labels. Use the read digest with a pixel candidate id.", json!({
            "options":canvas_object_options(), "query":{"type":"object","additionalProperties":false,"properties":{
                "id":{"type":"string"}, "kind":{"type":"string"}, "label":{"type":"string"},
                "region":{"enum":["top_left","top_right","bottom_left","bottom_right"]},
                "min_confidence":{"type":"number","minimum":0,"maximum":1},
                "view_hint":fraction_schema("Centre of a previously seen flowchart view to reveal and search if the object is missing"),
                "after":{"type":"string"}, "before":{"type":"string"}, "digest":{"type":"string"}
            }}
        }), &["query"]),
        variant("invoke", "Activate the element's default action (on Windows a list item, tab or radio button is \
    selected; open one with a double click), such as pressing a \
    button. Prefer this over click where offered: it does not depend on window position or \
    z-order.", json!({}), &[]),
        variant("click", "Click the element. A plain left click unless a button, a double \
    click or a position is given; those need a provider that offers gestures. In a browser a \
    plain click is DOM activation (isTrusted false, works in frames), except canvas surfaces \
    always receive trusted pointer input; giving a position, a \
    button, a count or modifiers sends trusted pointer input instead, also inside frames (cross-origin \
    ones included), and is refused if something else covers the element or its frame.", json!({
            "button": button_schema(),
            "count": {"type": "integer", "enum": [1, 2], "description": "1 for a single click, 2 for a double click."},
            "fraction": fraction_schema("Where inside the element to click"),
            "modifiers": pointer_modifiers_schema(),
            "hold_ms": hold_schema("Keep the button down before release, in milliseconds. Only a single click (count 1) can be held."),
            "input_timing": {
                "type":"object", "additionalProperties":false,
                "description":"Enable a timed physical single unmodified left click on an observed X11 button only. Omit to use the default dispatch.",
                "properties":{
                    "speed":{"type":"number","minimum":aad_control::ClickTiming::MIN_SPEED,"maximum":aad_control::ClickTiming::MAX_SPEED,"default":1,"description":"Scale generated movement and timing. An explicit hold_ms keeps its original duration."},
                    "seed":{"type":"integer","minimum":0,"maximum":4294967295u64,"description":"Reproduce the timing plan for the same start, geometry and planner version. If omitted, the reply reports the generated seed."}
                }
            }
        }), &[]),
        variant("fill", "Replace the element's value directly. Prefer this over \
    type_text for direct replacement without focus. Background fills in X11 and visible Chromium text fields require a complete unchanged value. Never automatically retry a fill conflict.", json!({
            "value": {"type": "string", "maxLength": 4096}
        }), &["value"]),
        variant("secret_input", "Replace an observed protected, editable field from a server-owned secret binding. Requires the operator's separate secret-input grant. The text never passes through the clipboard or the public action; reads and captures remain protected. Not available in saved steps or workflows.", json!({
            "secret_ref": {"type":"string", "minLength":1, "maxLength":64, "pattern":"^[A-Za-z][A-Za-z0-9_-]*$", "description":"An exact binding name listed by control_capabilities; never a secret value or an environment-variable expression."}
        }), &["secret_ref"]),
        variant("type_text", "Type text as keystrokes after focusing the element. Use \
    fill for direct text replacement. For long text on X11, increase timeout_ms up to 30000 if needed.", json!({
            "text": {"type": "string", "maxLength": 1024},
            "mode": {
                "enum": ["unicode", "keys"],
                "default": "unicode",
                "description": "unicode types arbitrary text. keys maps characters through \
    the target window's keyboard layout into virtual-key presses, which Raw Input consumers \
    can see; it rejects characters the layout cannot express. In a browser both are trusted \
    input to the focused field, one character at a time: unicode inserts text (input events, \
    no key events); keys sends keydown/keypress/keyup with key and code on a US layout and \
    rejects other characters. Typing stops with CONTROL.FOCUS_LOST if focus moves away."
            },
            "input_timing": aad_control::typing_options_schema()
        }), &["text"]),
        variant("key", "Press a key combination on the element after focusing it: \
    shortcuts and keys no text can express, such as Ctrl+Z, F5, Tab or Escape. Modifiers \
    (ctrl, shift, alt, win) followed by exactly one main key. Browsers accept editing and \
    navigation keys for the focused element -- Enter, Tab, Escape, arrows, Home/End, \
    Backspace, a single character, Ctrl or Ctrl+Shift with letters, shift or ctrl+shift with \
    arrows. These are page renderer events and do not activate browser accelerators. \
    Ctrl+Tab/PageUp/PageDown, Alt/Meta and function keys except F2 remain unsupported; use \
    explicit page actions for browser tabs.", json!({
            "keys": {"type": "array", "items": {"type": "string", "maxLength": 32}, "minItems": 1, "maxItems": 6},
            "hold_ms": hold_schema("Keep the key combination down before release, in milliseconds.")
        }), &["keys"]),
        variant("scroll", "Scroll the wheel over the element. In a browser, offered on the \
    page body and on scrollable containers, in any frame.", json!({
            "direction": {"enum": ["up", "down", "left", "right"]},
            "notches": {"type": "integer", "minimum": 1, "maximum": 30, "description": "Wheel detents. Defaults to 3."},
            "fraction": fraction_schema("Where inside the element to scroll"),
            "input_timing": {
                "type":"object", "additionalProperties":false,
                "description":"Enable individually revalidated X11 wheel detents. Omit for the existing wheel path. Other providers reject before dispatch.",
                "properties":{
                    "speed":{"type":"number","minimum":aad_control::ClickTiming::MIN_SPEED,"maximum":aad_control::ClickTiming::MAX_SPEED,"default":1,"description":"Divide the seeded 25–45 ms detent intervals by this speed."},
                    "seed":{"type":"integer","minimum":0,"maximum":u32::MAX,"description":"Optional reproducible seed. The reply reports the actual seed and planner version."}
                }
            }
        }), &["direction"]),
        variant("hover", "Move onto the element and dwell, e.g. to raise a tooltip or a \
    menu.", json!({
            "ms": {"type": "integer", "minimum": 1, "maximum": 5000, "description": "How long to dwell. Defaults to 500."},
            "fraction": fraction_schema("Where inside the element to hover")
        }), &[]),
        variant("drag", "Press on the element, glide, release on an element of the \
    same observation, including the same surface at a different fraction. Use for canvas \
    selections, reordering a list or moving an item between panes. In a browser \
    it is trusted pointer input (offered on canvas surfaces, draggable elements, list items and grab cursors; \
    the destination may be any observed element); both ends must be in view together and \
    unobstructed, and an HTML5 drag (draggable, dragstart/drop) is completed with drag \
    events carrying its data.", json!({
            "to": target_schema(),
            "button": button_schema(),
            "fraction": fraction_schema("Where inside the source element to grab"),
            "to_fraction": fraction_schema("Where inside the destination element to release"),
            "modifiers": pointer_modifiers_schema(),
            "hold_ms": hold_schema("Wait at the source with the button held, before the first drag movement, in milliseconds."),
            "input_timing": {
                "type":"object", "additionalProperties":false,
                "description":"Enable a human-like physical drag on an observed X11 window: the pointer glides to the source, presses, follows a generated curve while held and releases on the destination. Both endpoints must be observed in one window. Omit to use the default dispatch.",
                "properties":{
                    "speed":{"type":"number","minimum":0.5,"maximum":2,"default":1,"description":"Scale generated movement and timing. An explicit hold_ms keeps its original duration."},
                    "seed":{"type":"integer","minimum":0,"maximum":4294967295u64,"description":"Reproduce the timing plan for the same start, geometry and planner version. If omitted, the reply reports the generated seed."}
                }
            },
            "path": {
                "type":"array", "maxItems":32,
                "description":"Intermediate anchors to visit in order while holding the button. Every anchor and both endpoints must be the same observed surface, with explicit source and destination fractions. Only immediate actions; saved workflows do not accept these session-bound anchors. Unsupported providers refuse before input.",
                "items": {"type":"object", "properties":{
                    "target": target_schema(),
                    "fraction": fraction_schema("Intermediate location inside the observed surface")
                }, "required":["target","fraction"], "additionalProperties":false}
            }
        }), &["to"]),
        variant("select", "Choose one option from the observed `options`. On Linux X11, use the exact unique \
    enabled label on a closed GTK 3 combo offering select. A matching selection is left alone. \
    Browser <select> controls also accept the option value.", json!({
            "option": {"type": "string", "minLength": 1, "maxLength": 1024}
        }), &["option"]),
        variant("check", "Set an explicit checked state. A matching state is left alone. \
    On Linux X11 use an observed GTK 3 or Qt 5 checkbox offering check. A mixed or changed \
    state requires a new observation. Browsers also support switches and radio buttons. \
    Clear a radio button by checking another one.", json!({
            "checked": {"type": "boolean"}
        }), &["checked"]),
        variant("navigate", "Load an http(s) address or an operator-granted file/internal URL in the observed browser page. \
    Offered on the page's document node of the main frame.", json!({
            "url": {"type": "string", "minLength": 8, "maxLength": 2048}
        }), &["url"]),
        variant("back", "Go back one page in the observed browser page's history.", json!({}), &[]),
        variant("forward", "Go forward one page in the observed browser page's history.", json!({}), &[]),
        variant("reload", "Reload the observed browser page.", json!({}), &[]),
        variant("paste", "Paste text into a focusable text element through the clipboard: \
    the clipboard briefly offers the text -- to the target application only: clipboard \
    history, managers and sync tools that ask are refused -- the element is focused and told \
    to paste (a classic Win32 edit by WM_PASTE, anything else by Ctrl+V), and the clipboard is \
    put back as it was. Use it where an application handles \
    pasted text better than typed keys (rich editors, fields that filter keystrokes); prefer \
    fill where offered. Never offered on password fields.", json!({
            "text": {"type": "string", "minLength": 1, "maxLength": 4096}
        }), &["text"]),
        variant("minimize", "Minimize the observed desktop window. Offered on the \
    window's own node (its root) when the window can be minimized and is not already.", json!({}), &[]),
        variant("maximize", "Maximize the observed desktop window. Offered on its root \
    node when the window can be maximized and is not already.", json!({}), &[]),
        variant("restore", "Return the observed desktop window to its normal size from \
    minimized or maximized. Offered on its root node when it is one of those.", json!({}), &[]),
        variant("close_window", "Ask the observed desktop window to close, as its close \
    button would. The application may refuse or ask to save first; the answer says whether \
    the window closed. Offered on its root node.", json!({}), &[]),
        variant("activate", "Bring the observed desktop window to the foreground, restoring \
    it first if minimized. Refused with DRIVER.ACTIVATION_REFUSED when Windows will not let \
    this process take the foreground. Offered on its root node.", json!({}), &[]),
        variant("open_tab", "Open an http(s) address or an operator-granted file/internal URL in a new tab of the observed \
    page's browser. Offered on the page's document node. The answer names the new page_id; \
    call control_targets to observe it.", json!({
            "url": {"type": "string", "minLength": 8, "maxLength": 2048}
        }), &["url"]),
        variant("activate_page", "Bring the observed browser page (tab) to the front. \
    Offered on the page's document node.", json!({}), &[]),
        variant("close_page", "Close the observed browser page (tab or popup). Offered on \
    the page's document node; its targets stop resolving.", json!({}), &[]),
        variant("accept", "Accept (OK) the JavaScript dialog -- alert, confirm, prompt or \
    leave-page -- that blocks a browser page. While one is open, observing the page shows \
    only that dialog, as a node with role alertdialog. A prompt takes the answer as `text`; \
    without it the prompt's default is used.", json!({
            "text": {"type": "string", "maxLength": 4096}
        }), &[]),
        variant("dismiss", "Dismiss (Cancel) the JavaScript dialog that blocks a browser \
    page, observed as an alertdialog node.", json!({}), &[]),
        variant("upload", "Put local files into a browser file input (<input type=file>, \
    offered even when the page hides it behind a styled button), firing its change event; no \
    file chooser opens. Absolute paths of existing files under a directory the server \
    operator allowed (control_capabilities lists them as upload_dirs); anything else is \
    refused. Several files only where the input takes several.", files.clone(), &["files"]),
        variant("choose_files", "Select granted local files on an observed Chromium file input \
    (including hidden inputs), or click an observed trigger that synchronously activates one \
    connected file input in the same frame. Absolute file paths under upload_dirs only; \
    multiple files require a multiple input. Directory pickers are not supported.", files, &["files"]),
        variant("emulate", "Emulate a device class and/or colour scheme on the observed \
    browser page, offered on its document node of the main frame. Lasts while this session's \
    connection to the page does; reset returns to the browser's own window.", json!({
            "preset": {"enum": ["desktop", "tablet", "mobile", "reset"], "description": "desktop \
    1366x768; tablet 820x1180 at 2x with touch; mobile 390x844 at 3x with touch (a page \
    without a viewport tag still lays out 980 CSS pixels wide, as on a phone); reset clears \
    the emulation."},
            "color_scheme": {"enum": ["light", "dark", "no_preference"], "description": "The \
    prefers-color-scheme the page sees."}
        }), &[]),
        variant("clear_site_data", "Clear the observed browser page's site data -- cookies, \
    localStorage, IndexedDB, cache storage, service workers -- for its origin. Offered on the \
    page's document node of the main frame; a later reload starts signed out.", json!({}), &[]),
    ]})
}

/// A control action as a saved step stores it: a drag names its destination
/// in the step's `to` locator instead of a session-bound target.
pub(crate) fn saved_action_schema() -> Value {
    let mut schema = action_schema();
    if let Some(variants) = schema["oneOf"].as_array_mut() {
        variants.retain(|variant| variant["properties"]["type"]["const"] != "secret_input");
        variants.push(json!({
            "type":"object","description":"Open Chromium Save As from the observed element. Bind a new absolute destination with the step's input, under a server-granted save directory.",
            "properties":{"type":{"const":"save_as"},"trigger":{"enum":["click","enter"]},"source":{"const":"download"}},
            "required":["type","trigger"],"additionalProperties":false
        }));
    }
    for variant in schema["oneOf"].as_array_mut().into_iter().flatten() {
        if matches!(
            variant["properties"]["type"]["const"].as_str(),
            Some("fill" | "type_text" | "paste" | "upload" | "choose_files")
        ) {
            variant["required"] = json!(["type"]);
        }
        if variant["properties"]["type"]["const"] == "drag" {
            if let Some(properties) = variant["properties"].as_object_mut() {
                properties.remove("to");
                properties.remove("path");
            }
            variant["required"] = json!(["type"]);
            variant["description"] = json!(
                "Press on the element, glide, and release on the element the step's \
    `to` locator finds in the same application."
            );
        }
    }
    schema["description"] = json!(
        "The operation on the element identified by the step's locator. When using an input, \
    omit the text or file paths it supplies."
    );
    schema
}

fn view_schema() -> Value {
    json!({
        "type": "object",
        "description": "How much of the observation to return. The whole capture is kept \
    either way, so any node of it can be found or acted on.",
        "properties": {
            "scope_id": {"type":"string", "minLength":1, "maxLength":256, "description":"Browser: unique HTML id in the selected frame, or an opaque scope id returned by a previous scoped observation. Native: opaque id returned by an earlier scoped observation of this resource. Re-captures a complete subtree, not region view filtering. Cannot be combined with scope_target."},
            "scope_target": target_schema(),
            "mode": {
                "enum": ["outline", "overview", "text", "nodes"],
                "default": "outline",
                "description": "outline (default): elements you can act on or read, \
    bounded by limit and max_characters. overview: the window's regions and their sizes \
    without their contents -- start here on any window of substance. Measured across one \
    desktop, nine windows out of twenty held more interactive elements than an outline \
    returns, the largest 367; an overview cost about 2000 characters where listing 500 \
    elements cost 127000. Regions are computed for Windows windows and for browser pages \
    (their landmarks: header, nav, main, aside, footer, form, dialog, named sections and \
    role=region, named by their accessible name or else their role); elsewhere use outline. \
    text (browser pages): read-only, the visible text of the page or of one region, cut \
    at max_characters, with its tables as rows of cells -- for reading content rather \
    than names. nodes: every captured node, for callers that need the raw tree."
            },
            "region": {
                "type": "string",
                "description": "Outline or text: list or read just this region, named as the overview \
    reports it. It is the same name a locator carries in `within`, so a region drilled into \
    and a locator written against it agree."
            },
            "limit": {
                "type": "integer", "minimum": 1, "maximum": 500,
                "description": "Outline only: maximum elements (default 80). `matched` in \
    the answer says how many were eligible, so it tells you whether raising this would show more."
            },
            "max_characters": {
                "type": "integer", "minimum": 500, "maximum": 200000,
                "description": "Outline or text: stop after roughly this many characters \
    (default 20000; for text, the text and the tables each). An element count does not bound the size -- elements ran from 169 to \
    4890 characters, and 500 of them reached 188147 on one window. When the outline is cut, \
    `stopped_by` says which ceiling bit: raising `limit` helps when it says `limit` and does \
    nothing when it says `characters`, where narrowing to a region is the way forward."
            }
        },
        "additionalProperties": false
    })
}

fn locator_schema() -> Value {
    let mut locator = crate::tools::locator_schema();
    locator["properties"]["node_id"] = json!({
        "type": "string",
        "description": "A node_id from this observation. Works on every provider."
    });
    locator["description"] = json!(format!(
        "{} role, name and node_id work on every provider. Windows evaluates every \
field; browser pages also take value, states, match, within (a container, or a region name \
from the overview) and nth (counted top to bottom, then left to right), and refuse \
automation_id, class_name, framework_id and near.",
        locator["description"].as_str().unwrap_or_default()
    ));
    locator
}

pub fn catalogue() -> Vec<Tool> {
    let definitions = [
        (
            "control_capabilities",
            "Start here: this session's providers, the actions each offers and whether the \
server operator granted input. Unsupported capabilities are never synthesized.",
            json!({}),
            vec![],
            false,
        ),
        (
            "control_targets",
            "List the desktop windows or applications and the browser pages or frames this \
session may observe. Resource IDs are chosen by the server, not given as OS handles or URLs. \
Browser pages carry metadata.page_id; a tab or popup the page opened (window.open, \
target=_blank, a sign-in popup) carries metadata.opener_page_id naming its opener. Call \
this again after an action may have opened or closed a page. If the provider is known, list only its resources without polling unrelated desktops or browsers.",
            json!({"provider":{"type":"string"}}),
            vec![],
            false,
        ),
        (
            "control_observe",
            "Observe one resource from control_targets. Answers with session-bound targets \
for the nodes it shows, plus their capabilities. On a crowded window ask for an overview \
first, then an outline of one region. A new observation of the same provider, or any \
input attempt, invalidates earlier targets.",
            json!({
                "resource_id": {"type": "string"},
                "max_nodes": {"type": "integer", "minimum": 1, "maximum": 2000, "description": "Capture budget (default 1000). A capture that hits it is truncated and cannot be used to find or act."},
                "view": view_schema()
            }),
            vec!["resource_id"],
            false,
        ),
        (
            "control_find",
            "Find exactly one node in an existing observation and return its target. \
Several matches fail with the candidates listed so the locator can be narrowed; never \
the first one. To ask whether something has gone away, pass expect: optional and read \
`found`. On Linux AT-SPI, locator.within names the unique container the target sits in.",
            json!({
                "observation_id": {"type": "string"},
                "locator": locator_schema(),
                "expect": {
                    "enum": ["one", "optional"],
                    "default": "one",
                    "description": "one: a miss is an error, which is what you want when \
            acquiring something to act on. optional: a miss is an ordinary answer with found=false, \
            for asking whether a dialog has closed or a spinner has gone. Neither lets an ambiguous \
            match through."
                }
            }),
            vec!["observation_id", "locator"],
            false,
        ),
        (
            "control_collect_table",
            "Collect an HTML table or DOM-owned ARIA grid/table from the current page forward using a stable selected column as row_key. Pagination requires an observed First control or expected_rows to confirm the start, and advances using freshly observed Next controls. Virtual scrolling starts at the top and needs expected_rows or aria-rowcount to confirm completeness. Inspect complete and stop_reason. Requires input permission.",
            json!({
                "resource_id":{"type":"string"},"table":crate::tools::locator_schema(),
                "columns":{"type":"array","minItems":1,"maxItems":32,"uniqueItems":true,"items":{"type":"string","minLength":1,"maxLength":256}},
                "row_key":{"type":"string"},"traversal":{"oneOf":[
                    {"type":"object","properties":{"mode":{"const":"pagination"},"next":crate::tools::locator_schema(),"first":crate::tools::locator_schema()},"required":["mode","next"],"additionalProperties":false},
                    {"type":"object","properties":{"mode":{"const":"virtual_scroll"},"container":crate::tools::locator_schema()},"required":["mode","container"],"additionalProperties":false}
                ]},
                "expected_rows":{"type":"integer","minimum":0,"description":"Expected number of unique data rows, excluding the header."},
                "max_pages":{"type":"integer","minimum":1,"maximum":256,"default":64},
                "max_rows":{"type":"integer","minimum":1,"maximum":10000,"default":10000}
            }),
            vec!["resource_id","table","columns","row_key","traversal"],
            true,
        ),
        (
            "control_read_table",
            "Read selected columns of an observed Chromium HTML/ARIA table or Linux AT-SPI Table into records. Linux requires unique named column headers and unprotected plain-text leaf cells, and reads the running application's accessible rows. Check truncated and truncation_reasons. Chromium supports /Group/Leaf header paths (escape ~ as ~0 and / as ~1) and returns rendered rows with null for missing cells.",
            json!({"target":target_schema(),"columns":{"type":"array","minItems":1,"maxItems":32,"uniqueItems":true,"items":{"type":"string","minLength":1,"maxLength":256}},
                "max_characters":{"type":"integer","minimum":aad_control::MIN_OUTLINE_CHARACTERS,"maximum":aad_control::MAX_OUTLINE_CHARACTERS}}),
            vec!["target","columns"],
            false,
        ),
        (
            "control_read_fields",
            "Read 1..32 named fields from one fresh observation. Returns only values keyed by alias. Use present to test existence; other properties require one matching element.",
            json!({"resource_id":{"type":"string"},"fields":crate::tools::fields_schema()}),
            vec!["resource_id", "fields"],
            false,
        ),
        (
            "control_find_many",
            "Resolve 1..32 locators in order on one retained observation without refreshing it. Optional misses return found=false; an ambiguous or failing lookup stops the batch (zero-based locator_index). Targets are not a queue of future writes.",
            json!({
                "observation_id": {"type":"string"},
                "locators": {"type":"array", "minItems":1, "maxItems":aad_control::MAX_FIND_LOCATORS, "items":locator_schema()},
                "expect": {"enum":["one","optional"], "default":"one"}
            }),
            vec!["observation_id", "locators"],
            false,
        ),
        (
            "control_wait",
            "Wait for something to happen on one resource from control_targets: observe it \
again and again (every interval_ms) until the locator's element appears, disappears, or \
reaches the given states, or timeout_ms runs out (CONTROL.WAIT_TIMEOUT). Use it after an \
action that loads, opens or closes something, instead of observing in a loop yourself. \
When the element is found the answer carries its target, from an observation that stays \
current, so control_act can use it directly. Several matches are never treated as found; \
narrow the locator. control_cancel stops a wait.",
            json!({
                "resource_id": {"type": "string"},
                "locator": locator_schema(),
                "condition": {
                    "enum": ["appears", "disappears", "state"],
                    "description": "appears: exactly one element matches. disappears: none \
            matches. state: exactly one matches and its `states` equal those given in `states`."
                },
                "states": {
                    "type": "object",
                    "description": "For condition state: state names and values the element \
            must show, as observations report them in `states`, e.g. {\"enabled\": true} or \
            {\"checked\": true}.",
                    "minProperties": 1,
                    "maxProperties": 16,
                    "additionalProperties": {"type": ["boolean", "string", "number"]}
                },
                "max_nodes": {"type": "integer", "minimum": 1, "maximum": 2000, "description": "Capture budget of each observation (default 1000)."},
                "interval_ms": {"type": "integer", "minimum": 50, "maximum": 5000, "description": "Pause between observations (default 250)."}
            }),
            vec!["resource_id", "locator", "condition"],
            false,
        ),
        (
            "control_act",
            "Perform a typed action on an observed, freshly revalidated target. Every \
attempt consumes that provider's observation, so observe again before the next one. \
Submission is not proof the task succeeded: observe again and check. Never retry an \
unknown-effect write automatically. CDP error.details.blocked_requests lists policy decisions by page and time window. Concurrent traffic may be unrelated. Check the outcome and follow the policy hints.",
            json!({"target": target_schema(), "action": action_schema(), "verify": locator_schema()}),
            vec!["target", "action"],
            true,
        ),
        (
            "control_capture",
            "Take a PNG screenshot of one observed element, e.g. a login QR code to show a person, the page body for the whole page, or a Windows window's root node for the whole window. Read-only. The answer carries the image and a `digest` of it: capture again later and compare digests to tell whether what is shown has changed (a QR code that refreshed) without looking at the image. Browser pages and desktop windows on Windows, Linux (KDE/X11) and macOS (providers listing `capture` under `reads` in control_capabilities; macOS needs Screen Recording permission); password fields are refused, and a minimized window must be restored first.",
            json!({"target": target_schema()}),
            vec!["target"],
            false,
        ),
        (
            "control_watch_qr",
            "Read-only QR polling for at most five seconds. Supply the prior version to deduplicate. Only explicit expired/confirmed locators establish those states; confirmed stops monitoring. Send returned PNG only to the owner, without logging it or decoded challenge data. No automatic refresh or input.",
            json!({"resource_id":{"type":"string"}, "locator":locator_schema(), "expired":locator_schema(), "confirmed":locator_schema(), "previous":{"type":"string"}}),
            vec!["resource_id", "locator"],
            false,
        ),
        (
            "control_read_canvas_objects",
            "Read editor objects, pixel flowchart nodes and arrows, or visual candidates matching a description in an observed Chromium canvas. Pixel results cover the visible crop. Object boxes use fractions of the full canvas. The result includes edges and a selection digest.",
            json!({"target":target_schema(),"options":canvas_object_options()}),
            vec!["target"],
            false,
        ),
        (
            "control_read_text",
            "Read the text an observed element shows by running OCR on its pixels -- for \
canvases, custom-drawn controls and windows whose accessibility tree is empty or unnamed, \
where control_observe finds nothing to read. Read-only. Answers `text`, and `lines` each \
with `words`, every one with a `box` of fx/fy/fw/fh: fractions of the element's box, not \
screen positions. The lines are not targets: to act on a word, click the element it was \
read from with `fraction` at the word's centre (fx + fw/2, fy + fh/2), which is anchored \
and revalidated on that element -- read again first if the content may have moved. \
`digest` identifies the screenshot used for OCR. When supplied by the provider, \
`provenance` describes the source of those pixels. Chromium reads labels in the visible part of a scrolled or scaled canvas. \
Desktop providers use Windows OCR on Windows and Tesseract elsewhere when installed; \
OCR can misread characters such as I and l.",
            json!({
                "target": target_schema(),
                "language": {
                    "type": "string", "minLength": 1, "maxLength": 35,
                    "pattern": "^[A-Za-z0-9-]+$",
                    "description": "BCP-47 tag of the OCR language, e.g. en-US or zh-Hans-CN. \
Defaults to the user's languages; a language without an installed OCR pack is refused with \
the installed ones listed."
                }
            }),
            vec!["target"],
            false,
        ),
        (
            "desktop_launch",
            "Start a program the server operator allowlisted (aad mcp --allow-input \
--allow-launch PROGRAM), with arguments, then wait for its windows and answer them as \
`resources`, ready for control_observe. `program` must name an allowlist entry exactly; \
control_capabilities lists them under `launch` when granted. The program is started \
directly -- never through a shell, `start`, or a file/URL association -- and shells or \
script hosts are refused even if allowlisted. A program that hands over to another \
process (a launcher stub) is matched by its image name among new windows.",
            json!({
                "program": {"type": "string", "minLength": 1, "maxLength": 260,
                    "description": "An allowlisted program, exactly as listed."},
                "args": {"type": "array", "maxItems": 32,
                    "items": {"type": "string", "maxLength": 1024},
                    "description": "Arguments passed as an argv, not interpreted by any shell."},
                "wait_ms": {"type": "integer", "minimum": 0, "maximum": 30000, "default": 10000,
                    "description": "How long to wait for a window; bounded by timeout_ms."}
            }),
            vec!["program"],
            true,
        ),
        (
            "control_global_key",
            "Press a key combination wherever keyboard focus is -- system shortcuts such as \
Win+D (show desktop) or Alt+Tab -- anchored on no observed element. Offered only when the \
server operator granted it (aad mcp --allow-input --allow-global-keys). Prefer control_act's \
`key` on an observed element: that one is anchored and focus is checked. This one is not: \
the keys go to whatever holds focus, so the answer's commit_state is `unknown` even when \
delivered; observe again to learn what happened and never repeat it blindly. Modifiers \
(ctrl, shift, alt, win) then exactly one main key. Ctrl+Alt+Del and Win+L are refused, and \
nothing is sent while a UAC prompt or the lock screen owns the input desktop.",
            json!({
                "keys": {"type": "array", "items": {"type": "string", "maxLength": 32}, "minItems": 1, "maxItems": 6}
            }),
            vec!["keys"],
            true,
        ),
        (
            "clipboard_read",
            "Read the desktop clipboard's text. Read-only, but offered only when the server \
operator granted it (aad mcp --allow-clipboard-read): the clipboard often holds passwords \
and private text. Content that its source marked as not for clipboard readers (password \
managers do) is refused. Text only; at most max_characters are returned, with the full \
length in `characters`.",
            json!({
                "max_characters": {"type": "integer", "minimum": 1, "maximum": 65536, "default": 16384}
            }),
            vec![],
            false,
        ),
        (
            CANCEL,
            "Request cancellation of an in-flight or waiting control request. Answered at once, \
beside the call it stops: the reply says whether the cancellation was taken, and the cancelled \
call reports its own effect. If input was already dispatched, that effect is unknown; \
cancellation never means rollback.",
            json!({"target_request_id": {"type": "string"}}),
            vec!["target_request_id"],
            false,
        ),
        (
            "control_close",
            "Close the control session, invalidate its observations and request \
cancellation of all in-flight work.",
            json!({}),
            vec![],
            false,
        ),
    ];
    definitions
        .into_iter()
        .map(|(name, description, properties, required, mutating)| {
            let mut properties = properties.as_object().unwrap().clone();
            properties.insert(
                "request_id".into(),
                json!({"type":"string","minLength":1,"maxLength":128}),
            );
            let timeout_limit = if name == "control_collect_table" {
                aad_control::MAX_COLLECTION_TIMEOUT_MS
            } else {
                aad_control::MAX_TIMEOUT_MS
            };
            properties.insert(
                "timeout_ms".into(),
                json!({"type":"integer","minimum":1,"maximum":timeout_limit,"default":10000}),
            );
            if TAKES_EXECUTION.contains(&name) {
                properties.insert(
                    "execution".into(),
                    json!({"enum":["foreground","background"],"description":"background: the \
person at this computer keeps working in another window. What would take the pointer, the \
keyboard focus, the front window or the clipboard from them is refused before anything is \
sent, naming the actions that do work. Use it whenever they did not ask to watch; without \
it an action may take over their screen."}),
                );
            }
            Tool {
                name,
                description,
                schema: json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}),
                mutating,
            }
        })
        .collect()
}

/// The tools whose actions can keep out of the person's way.
const TAKES_EXECUTION: [&str; 2] = ["control_act", "control_collect_table"];

/// The protocol method a session tool calls, or `None` for other tools.
pub fn method(name: &str) -> Option<&str> {
    match name {
        "desktop_launch" => Some("launch"),
        "clipboard_read" => Some("clipboard_read"),
        other => other.strip_prefix("control_"),
    }
}

/// Session tools that need a grant beyond input. A local server lists one
/// only when its operator granted it; a remote session refuses on its side.
pub fn granted(name: &str, policy: &aad_control::Policy) -> bool {
    match name {
        "desktop_launch" => policy.allow_input && !policy.launch.is_empty(),
        "clipboard_read" => policy.allow_clipboard_read,
        "control_global_key" => policy.allow_input && policy.allow_global_keys,
        _ => true,
    }
}

pub fn prepare(name: &str, arguments: &Value, endpoint: &dyn Endpoint) -> Result<Request, String> {
    let mut args = arguments
        .as_object()
        .cloned()
        .ok_or_else(|| "arguments must be an object".to_string())?;
    let mut request = Request::new(
        Some(endpoint.session_id().into()),
        Operation::Capabilities {},
    );
    if let Some(id) = args.remove("request_id") {
        request.request_id = id
            .as_str()
            .ok_or("request_id must be a string")?
            .to_string();
    }
    if let Some(timeout) = args.remove("timeout_ms") {
        request.timeout_ms = timeout.as_u64().ok_or("timeout_ms must be an integer")?;
    }
    if TAKES_EXECUTION.contains(&name) {
        request.execution = args
            .remove("execution")
            .map(serde_json::from_value)
            .transpose()
            .map_err(|_| "execution must be foreground or background")?;
    }
    let method = method(name).ok_or("unknown control tool")?;
    if method == "cancel" {
        let id = args
            .remove("target_request_id")
            .ok_or("target_request_id is required")?;
        args.insert("request_id".into(), id);
    }
    // An agent pays for every node it is shown, so the default here is the
    // bounded outline rather than the protocol's raw node list.
    if method == "observe" {
        let view = args.entry("view").or_insert_with(|| json!({}));
        if let Some(view) = view.as_object_mut() {
            view.entry("mode").or_insert_with(|| json!("outline"));
        }
    }
    args.insert("method".into(), json!(method));
    request.operation = serde_json::from_value(Value::Object(args)).map_err(|e| e.to_string())?;
    request.validate_bounds()?;
    Ok(request)
}

/// The recovery that actually works for a failure, by error code.
fn hint(code: &str, details: &Value) -> Option<&'static str> {
    if details["layer"] == "option" {
        return Some("Observe the combo again. Use the exact label of a unique enabled option in `options`. Repeated labels cannot be selected by index.");
    }
    Some(match code {
        "DRIVER.ACTION_FAILED" if details["application_responding"] == false => {
            "Reading application properties timed out. Wait, call control_targets to confirm the same \
process and resource ID, then call control_observe for that resource."
        }
        "DRIVER.FILL_CONFLICT" | "CONTROL.FILL_CONFLICT" => {
            "Do not retry automatically. Review the current field and confirm that replacement is intended."
        }
        "CONTROL.STALE_TARGET" | "DRIVER.STALE_HANDLE" => {
            "The interface changed since it was observed, or a newer observation or an \
input attempt replaced this one. Call control_observe again and use a target from that answer."
        }
        // Recommending automation_id and role would mislead: colliding elements
        // usually already share both -- five Edit buttons in a table have the
        // same role and no automation_id. Ordered by how well each survives the
        // interface changing.
        "DRIVER.AMBIGUOUS_MATCH" => {
            "The locator matched several elements, listed in details.candidates. Narrow \
it with `within` to name the container the wanted one sits in -- a row labelled with its \
own text stays correct after the list reorders -- or with `near` to place it against a \
neighbouring label. Use `nth` only when nothing distinguishes them but position, or pick \
the node_id of the right candidate."
        }
        // Browser and AX share CONTROL.AMBIGUOUS. With no provider context,
        // the portable locator fields are the recovery that works for both.
        // A Linux AT-SPI reply also names the failing layer, so it can point
        // at `within` with the candidate's nearest named ancestor.
        code if aad_control::is_ambiguous(code) => match details["layer"].as_str() {
            // The leaf repeated inside the container the caller already named.
            Some("target") if !details["within"].is_null() => {
                "The named container still holds several matching elements. Use exact \
role/name fields, or pass the wanted candidate's node_id in the locator with the \
observation that supplied it."
            }
            Some("target") => {
                "The locator matched several elements, listed in details.candidates with \
their nearest named ancestor. Pass locator.within {\"name\": <ancestor.name>, \
\"role\": <ancestor.role>} to keep the search inside that container, or pick the \
wanted candidate's node_id from the same observation."
            }
            Some("container") => {
                "The container named by within matched several elements. Add within.role \
or choose a more specific container name, or pick the wanted candidate's node_id from \
the same observation."
            }
            _ => {
                "The locator matched several elements, listed in details.candidates. Use exact \
role/name fields to distinguish them, or pass the wanted candidate's node_id in the locator. \
Use node_id only with the observation that supplied the candidates."
            }
        },
        "CONTROL.NOT_FOUND" | "DRIVER.NOT_FOUND" => {
            "No element matched. Read an outline with control_observe to see what is \
present, or observe again if it may still be appearing. To ask whether something is \
gone, pass expect: optional."
        }
        "CONTROL.ACTION_UNSUPPORTED" | "DRIVER.ACTION_UNSUPPORTED" => {
            "This node does not offer that action; its `capabilities` in the observation \
list what it does."
        }
        "CONTROL.LOCATOR_UNSUPPORTED" => {
            "This provider does not evaluate one of the locator's fields (the message names \
it). Linux AT-SPI accepts role, name and within. Drop the other fields, narrow with the \
ones it takes, or take the node_id from an outline."
        }
        "CONTROL.VIEW_UNSUPPORTED" => {
            "Regions are computed for Windows windows and browser pages, and the text view for \
browser pages. Observe with view mode outline."
        }
        "DRIVER.OCCLUDED" if details["reason"] == "target_outside_display" => {
            "The point is off every display, so nothing was sent. Move the window back onto a \
display, or give fx/fy for a part of the element that is on one, then observe again. invoke \
(desktop) does not need the element on a display."
        }
        "CONTROL.OCCLUDED" | "DRIVER.OCCLUDED" => {
            "Something is laid over the element, such as a dialog, a banner or a menu, so pointer input would land on that instead; nothing was sent. Observe again and deal with what covers it, or use invoke (desktop) or a plain click (browser DOM activation), which do not depend on what is on top."
        }
        "DRIVER.PROTECTED_ELEMENT" => {
            "Password and other protected fields are never captured or read. Capture an \
element around it, or ask the person you are helping."
        }
        "DRIVER.SECURE_DESKTOP" => {
            "A UAC prompt or the lock screen owns input; automation never reaches it. Ask \
the person you are helping to deal with it, then observe again."
        }
        "DRIVER.KEY_RESERVED" => {
            "Ctrl+Alt+Del and Win+L are never pressed: the first cannot be synthesized and \
the second would lock everyone out. Ask the person you are helping."
        }
        "DRIVER.CLIPBOARD_PROTECTED" => {
            "What is on the clipboard was marked by its source (e.g. a password manager) as \
not for clipboard readers. It is not read; ask the person you are helping if you need it."
        }
        "DRIVER.CLIPBOARD_BUSY" => {
            "Another application held the clipboard open. Nothing was pasted or read; try \
again shortly."
        }
        "DRIVER.CLIPBOARD_TOO_LARGE" => {
            "The clipboard holds more than a paste can preserve, so nothing was pasted rather \
than lose it. Use fill or type_text instead."
        }
        "DRIVER.PASTE_NOT_CONSUMED" => {
            "Ctrl+V reached the element but it never asked for the text, so it does not \
paste plain text (or used the shortcut for something else). Observe to see what happened, \
then use fill or type_text. The clipboard was put back."
        }
        "DRIVER.FOCUS_LOST" => {
            "The observed element lost keyboard focus, possibly to another control in the same \
window. Observe the field again before retrying, or use fill. When present, \
details.input_progress.delivered gives the number of strokes sent."
        }
        "DRIVER.ACTIVATION_REFUSED" => {
            "Windows' foreground lock kept this window from coming forward. Actions that do \
not need the foreground (invoke, fill) still work; otherwise ask the person to click the \
window once, then observe again."
        }
        "DRIVER.OCR_UNAVAILABLE" => {
            "No OCR for that language here: on Windows no OCR language pack is installed for \
it, elsewhere Tesseract or its language data is missing (or, on macOS, not allowed to run \
unsandboxed). details.available_languages lists what is installed when OCR exists at all; \
pass one of those, or omit language. Language packs or Tesseract are installed by whoever \
administers the machine."
        }
        "DRIVER.OCR_FAILED" => {
            "OCR could not read the image. Capture the element to see what it shows; \
a very small or very large element reads poorly -- try its container or a smaller part."
        }
        "DRIVER.SCREEN_RECORDING_DENIED" => {
            "macOS has not granted Screen Recording to MacOSAXHelper.app, so nothing was \
captured. The person at the Mac grants it in System Settings > Privacy & Security > Screen \
Recording; the helper never asks by itself."
        }
        "DRIVER.TARGET_DISABLED" => {
            "The window or the element takes no input right now, and nothing was raised or sent. \
For reason window_disabled a dialog of the same application is open: observe \
details.blocking_window_id when it is given and deal with it first. For element_disabled wait \
until it is enabled, then observe again."
        }
        "DRIVER.WINDOW_MINIMIZED" => {
            "The window is minimized, so it shows nothing. Restore it (the window node's \
`restore` action, where offered), observe again and retry."
        }
        "BROWSER.CONTEXT_LOST" => {
            "The page was between documents (navigating or replacing a frame) while it was \
being looked at. Observe again; control_wait keeps polling through this by itself."
        }
        "CONTROL.FOCUS_LOST" | "CONTROL.FOCUS_FAILED" => {
            "Keyboard focus is not (or no longer) on the observed element, so further keys \
would land elsewhere; details.typed says how many characters were sent. Observe again, \
check the field's value, and continue with fill or type_text on the field's new target."
        }
        aad_control::background::UNAVAILABLE => match details["background_actions"].as_array() {
            Some(actions) if !actions.is_empty() => {
                "Nothing was sent. details.background_actions lists what this element takes \
without disturbing the person: use one of those. If none does what is needed, ask the person \
before acting in the foreground."
            }
            _ => {
                "Nothing was sent. Look for another way to the same result, such as a different \
element or the page in the browser. Otherwise ask the person before acting in the foreground."
            }
        },
        aad_control::background::INTERRUPTED => {
            "The action was carried out, then its window came to the front of the person's. Do \
not repeat it: observe again, and tell the person what happened."
        }
        "CONTROL.OPTION_NOT_FOUND" => {
            "No option has that label or value. The observation lists the labels in the node's `options`."
        }
        "CONTROL.DIALOG_OPEN" => {
            "A JavaScript dialog (alert, confirm, prompt or leave-page) blocks this browser \
page, so nothing else on it can be done. Call control_observe on the page: it shows the \
dialog as an alertdialog node with its message; control_act accept (with `text` for a \
prompt) or dismiss on it, then observe again."
        }
        "BROWSER.PAGE_UNRESPONSIVE" => {
            "The browser page does not answer, usually because a JavaScript dialog opened \
before this session first looked at it; such a dialog cannot be answered from here. Ask the \
person to close it in the browser, then call control_targets again."
        }
        "CONTROL.WAIT_TIMEOUT" => {
            "The condition did not hold before timeout_ms ran out; details.present says \
whether the element was there at the last look. Observe an outline to see what the page or \
window shows now, or wait again with a longer timeout_ms (up to 30000)."
        }
        "CONTROL.TARGET_UNKNOWN" => {
            "Call control_targets first, then observe a resource_id it returned."
        }
        "POLICY.DENIED" => {
            "Whoever started this server did not grant this: input needs aad mcp \
--allow-input; desktop_launch also an --allow-launch entry for the program; a file upload \
needs the file under a directory given with --allow-upload-dir (control_capabilities lists \
them as upload_dirs). Do not look for another way to act; ask the person you are helping."
        }
        "CONTROL.LAUNCH_FAILED" => {
            "The allowlisted program could not be found or started; details name it. Ask \
the person running the server to check the --allow-launch entry."
        }
        "CONTROL.FILE_NOT_FOUND" => {
            "No regular file exists at that path. Upload takes absolute paths of existing \
files; check the name, or ask the person where the file is."
        }
        _ => return None,
    })
}

fn typing_timeout_hint(details: &Value) -> Option<String> {
    let started =
        details["dispatch_started"]
            .as_bool()
            .or_else(|| match details["phase"].as_str() {
                Some("before_dispatch") => Some(false),
                Some("post_dispatch") => Some(true),
                _ => None,
            });
    let has_progress = details["input_progress"]["unit"] == "codepoint";
    match started {
        Some(false) => match (
            details["required_ms"].as_u64(),
            details["remaining_ms"].as_u64(),
        ) {
            (Some(required), Some(remaining)) => Some(format!(
                "Typing did not start. The typing plan requires {required} ms, and {remaining} ms remained."
            )),
            _ if has_progress => Some("The deadline elapsed before typing started.".into()),
            _ => None,
        },
        Some(true) if has_progress => Some(
            "The deadline elapsed while typing. Check details.input_progress.delivered \
and observe the field before continuing. On X11, increase timeout_ms up to 30000 or use fill."
                .into(),
        ),
        _ => None,
    }
}

pub fn payload(response: Response) -> Value {
    let point_failure_stage = response.point_failure_stage();
    let mut value = serde_json::to_value(response).unwrap();
    let error = &value["error"];
    let details = &error["details"];
    let guidance = match (point_failure_stage, error["code"].as_str()) {
        (Some(PointFailureStage::AfterDispatch), _) => Some(
            "The drag stopped after input dispatch started because an endpoint could no \
longer be confirmed. Check details.input_progress.delivered and details.input_progress.released \
when present. Call control_observe again for the drag source and target and verify the result \
before retrying."
                .into(),
        ),
        (Some(PointFailureStage::BeforeDispatch), _) => Some(
            "The center-point hit could not be confirmed inside the target; no input was sent. \
Call control_observe again and select a specific leaf node, or scroll and retry. \
Use a keyboard action only if the target's capabilities offer it."
                .into(),
        ),
        (_, Some("DRIVER.UNKNOWN_EFFECT")) if details["cause"] == "focused_element_changed" => {
            Some(
                "Keyboard focus moved to another control. Check details.input_progress.delivered \
and observe the field's current value before continuing with fill or type_text."
                    .into(),
            )
        }
        (_, Some("DRIVER.TIMEOUT")) => typing_timeout_hint(details),
        // The limit that was hit decides the recovery: more nodes never lift a
        // depth limit.
        (_, Some("CONTROL.OBSERVATION_TRUNCATED")) => {
            Some(Truncation::from_details(details).recovery())
        }
        (_, Some("DRIVER.CLIPBOARD_BUSY"))
            if matches!(
                details["helper_code"].as_str(),
                Some(
                    "clipboard_unreadable"
                        | "clipboard_owner_changed"
                        | "clipboard_timestamp_unavailable"
                        | "clipboard_busy"
                )
            ) =>
        {
            Some("Use fill or type_text to enter the text without replacing the clipboard.".into())
        }
        (_, code) => code.and_then(|code| hint(code, details)).map(str::to_owned),
    };
    if let Some(guidance) = guidance {
        value["error"]["hint"] = json!(guidance);
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str) -> Tool {
        catalogue().into_iter().find(|t| t.name == name).unwrap()
    }
    fn variant(name: &str) -> Value {
        tool("control_act").schema["properties"]["action"]["oneOf"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["properties"]["type"]["const"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("no {name} action"))
    }

    #[test]
    fn schemas_require_session_observation_and_resource_bound_targets() {
        let act = tool("control_act");
        assert!(act.mutating);
        assert!(act.schema["required"]
            .as_array()
            .unwrap()
            .contains(&json!("target")));
        for target in [
            &act.schema["properties"]["target"],
            &variant("drag")["properties"]["to"],
        ] {
            for field in ["session_id", "resource_id", "observation_id", "node_id"] {
                assert!(target["required"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(field)));
            }
        }
    }

    #[test]
    fn every_protocol_action_is_published_and_parses() {
        for name in aad_control::ACTION_NAMES {
            let schema = variant(name);
            let mut sample = json!({"type": name});
            for field in schema["required"].as_array().unwrap() {
                let field = field.as_str().unwrap();
                sample[field] = match field {
                    "type" => json!(name),
                    "value" | "text" | "secret_ref" => json!("x"),
                    "keys" => json!(["enter"]),
                    "direction" => json!("down"),
                    "option" => json!("x"),
                    "checked" => json!(true),
                    "url" => json!("https://example.com/"),
                    "files" => json!(["C:/upload/report.txt"]),
                    "to" => {
                        json!({"session_id":"s","resource_id":"r","observation_id":"o","node_id":"n"})
                    }
                    other => panic!("no sample for {other}"),
                };
            }
            serde_json::from_value::<aad_control::Action>(sample)
                .unwrap_or_else(|e| panic!("{name}: {e}"));
        }
    }

    #[test]
    fn select_requires_a_bounded_label_in_live_and_saved_actions() {
        let saved = saved_action_schema();
        let saved_select = saved["oneOf"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["properties"]["type"]["const"] == "select")
            .unwrap();
        for schema in [&variant("select"), saved_select] {
            assert_eq!(schema["required"], json!(["type", "option"]));
            assert_eq!(
                schema["properties"]["option"],
                json!({"type":"string","minLength":1,"maxLength":1024})
            );
            assert_eq!(schema["additionalProperties"], false);
        }
    }

    #[test]
    fn check_requires_a_boolean_in_live_and_saved_actions() {
        let saved = saved_action_schema();
        let saved_check = saved["oneOf"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["properties"]["type"]["const"] == "check")
            .unwrap();
        for schema in [&variant("check"), saved_check] {
            assert_eq!(schema["required"], json!(["type", "checked"]));
            assert_eq!(schema["properties"]["checked"]["type"], "boolean");
            assert_eq!(schema["additionalProperties"], false);
        }
    }

    #[test]
    fn secrets_expose_only_a_binding_name_and_cannot_be_saved() {
        let schema = variant("secret_input");
        assert_eq!(schema["required"], json!(["type", "secret_ref"]));
        assert_eq!(schema["properties"].as_object().unwrap().len(), 2);
        assert_eq!(schema["properties"]["secret_ref"]["maxLength"], 64);
        assert!(!saved_action_schema()["oneOf"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["properties"]["type"]["const"] == "secret_input"));
        assert!(serde_json::from_value::<aad_control::Action>(
            json!({"type":"secret_input","secret_ref":"password","text":"synthetic-fixture"})
        )
        .is_err());
    }

    #[test]
    fn click_and_drag_publish_bounded_unique_pointer_modifiers() {
        for kind in ["click", "drag"] {
            let schema = variant(kind);
            let modifiers = &schema["properties"]["modifiers"];
            assert_eq!(modifiers["maxItems"], 4);
            assert_eq!(modifiers["uniqueItems"], true);
            assert_eq!(
                modifiers["items"]["enum"],
                json!(["ctrl", "shift", "alt", "meta"])
            );
            let mut action = json!({"type":kind, "modifiers":["ctrl", "shift"]});
            if kind == "drag" {
                action["to"] = json!({"session_id":"s", "resource_id":"r", "observation_id":"o", "node_id":"n"});
            }
            let parsed: aad_control::Action = serde_json::from_value(action.clone()).unwrap();
            assert_eq!(serde_json::to_value(parsed).unwrap(), action);
        }
        for kind in ["scroll", "hover"] {
            assert!(variant(kind)["properties"].get("modifiers").is_none());
        }
    }

    #[test]
    fn timed_scroll_schema_and_typed_action_share_speed_seed_and_defaults() {
        let schema = variant("scroll");
        let timing = &schema["properties"]["input_timing"];
        assert_eq!(timing["additionalProperties"], false);
        assert_eq!(
            timing["properties"]["speed"]["minimum"],
            aad_control::ClickTiming::MIN_SPEED
        );
        assert_eq!(
            timing["properties"]["speed"]["maximum"],
            aad_control::ClickTiming::MAX_SPEED
        );
        assert_eq!(timing["properties"]["seed"]["maximum"], u32::MAX);
        assert_eq!(schema["properties"]["notches"]["maximum"], 30);
        for speed in [0.5, 1.0, 2.0] {
            let action: aad_control::Action =
                serde_json::from_value(json!({"type":"scroll","direction":"up",
                "input_timing":{"speed":speed,"seed":u32::MAX}}))
                .unwrap();
            assert!(action.has_input_timing());
        }
        for seed in [json!(-1), json!(4294967296u64), json!(1.5)] {
            assert!(serde_json::from_value::<aad_control::Action>(
                json!({"type":"scroll","direction":"up","input_timing":{"seed":seed}})
            )
            .is_err());
        }
        assert!(serde_json::from_value::<aad_control::Action>(
            json!({"type":"scroll","direction":"up","input_timing":{"point":{"x":0,"y":0}}})
        )
        .is_err());
    }

    #[test]
    fn drag_paths_require_observed_targets_and_are_not_saved() {
        let schema = variant("drag");
        let path = &schema["properties"]["path"];
        assert_eq!(path["maxItems"], 32);
        assert_eq!(path["items"]["required"], json!(["target", "fraction"]));
        assert_eq!(path["items"]["additionalProperties"], false);
        let saved = saved_action_schema();
        let drag = saved["oneOf"]
            .as_array()
            .unwrap()
            .iter()
            .find(|variant| variant["properties"]["type"]["const"] == "drag")
            .unwrap();
        assert!(drag["properties"].get("path").is_none());
    }

    #[test]
    fn an_agent_can_ration_the_answer_by_size_not_only_by_count() {
        let view = &tool("control_observe").schema["properties"]["view"]["properties"];
        let text = view["max_characters"]["description"]
            .as_str()
            .unwrap_or_default();
        assert!(text.contains("stopped_by"), "{text:?}");
        assert!(text.contains("region"), "{text:?}");
        assert!(view["limit"].is_object());
    }

    #[test]
    fn a_crowded_window_can_be_read_in_two_steps() {
        let observe = tool("control_observe");
        assert!(!observe.mutating);
        assert!(observe.description.contains("overview"));
        let view = &observe.schema["properties"]["view"]["properties"];
        assert_eq!(
            view["mode"]["enum"],
            json!(["outline", "overview", "text", "nodes"])
        );
        assert!(view["mode"]["description"]
            .as_str()
            .unwrap()
            .contains("367"));
        // The region the overview names is the ancestor name `within` matches.
        assert!(view["region"]["description"]
            .as_str()
            .unwrap()
            .contains("within"));
    }

    #[test]
    fn observing_over_mcp_defaults_to_the_bounded_outline() {
        let session = aad_control::Session::new(Vec::new(), Default::default());
        let request = prepare("control_observe", &json!({"resource_id": "r"}), &session).unwrap();
        match request.operation {
            Operation::Observe { view, .. } => {
                assert_eq!(view.mode, aad_control::ViewMode::Outline)
            }
            other => panic!("{other:?}"),
        }
        let raw = prepare(
            "control_observe",
            &json!({"resource_id": "r", "view": {"mode": "nodes"}}),
            &session,
        )
        .unwrap();
        assert!(matches!(
            raw.operation,
            Operation::Observe { view, .. } if view.mode == aad_control::ViewMode::Nodes
        ));
    }

    #[test]
    fn an_action_can_be_asked_to_stay_in_the_background() {
        use aad_control::background::{Execution, INTERRUPTED, UNAVAILABLE};
        let session = aad_control::Session::new(Vec::new(), Default::default());
        let act = |execution: Value| {
            let target = json!({"session_id": "s", "resource_id": "r", "observation_id": "o",
                                "node_id": "n"});
            let mut arguments = json!({"target": target, "action": {"type": "invoke"}});
            if !execution.is_null() {
                arguments["execution"] = execution;
            }
            prepare("control_act", &arguments, &session).map(|request| request.execution)
        };
        assert_eq!(act(json!("background")), Ok(Some(Execution::Background)));
        assert_eq!(act(Value::Null), Ok(None));
        // Not quietly run in front of the person.
        assert!(act(json!("backgroud")).is_err());
        let offers = |name| !tool(name).schema["properties"]["execution"].is_null();
        assert!(offers("control_act") && offers("control_collect_table"));
        assert!(!offers("control_observe"));
        let some = json!({"background_actions": ["invoke"]});
        assert_ne!(hint(UNAVAILABLE, &some), hint(UNAVAILABLE, &Value::Null));
        assert!(hint(INTERRUPTED, &Value::Null)
            .unwrap()
            .contains("not repeat"));
    }

    #[test]
    fn waiting_is_a_read_only_tool_that_parses_into_the_protocol() {
        let wait = tool("control_wait");
        assert!(!wait.mutating);
        assert_eq!(
            wait.schema["properties"]["condition"]["enum"],
            json!(["appears", "disappears", "state"])
        );
        let session = aad_control::Session::new(Vec::new(), Default::default());
        let request = prepare(
            "control_wait",
            &json!({"resource_id": "r", "locator": {"name": "Done"}, "condition": "state",
                    "states": {"enabled": true}, "interval_ms": 100, "timeout_ms": 5000}),
            &session,
        )
        .unwrap();
        assert!(!request.mutating());
        assert_eq!(request.timeout_ms, 5000);
        match request.operation {
            Operation::Wait {
                condition, states, ..
            } => {
                assert_eq!(condition, aad_control::WaitCondition::State);
                assert_eq!(states, Some(json!({"enabled": true})));
            }
            other => panic!("{other:?}"),
        }
        assert!(prepare(
            "control_wait",
            &json!({"resource_id": "r", "locator": {"name": "Done"}, "condition": "loaded"}),
            &session,
        )
        .is_err());
    }

    #[test]
    fn emulation_takes_preset_names_never_sizes_or_positions() {
        let emulate = variant("emulate");
        let mut fields: Vec<&String> = emulate["properties"].as_object().unwrap().keys().collect();
        fields.sort();
        assert_eq!(fields, ["color_scheme", "preset", "type"]);
        assert_eq!(
            emulate["properties"]["preset"]["enum"],
            json!(["desktop", "tablet", "mobile", "reset"])
        );
        assert_eq!(variant("clear_site_data")["required"], json!(["type"]));
    }

    #[test]
    fn collecting_tables_requires_input_and_rejects_file_arguments() {
        assert!(tool("control_collect_table").mutating);
        let session = aad_control::Session::new(Vec::new(), Default::default());
        let mut args = json!({"resource_id":"r","table":{"name":"Ledger"},
            "columns":["ID"],"row_key":"ID","traversal":{"mode":"pagination","next":{"name":"Next"}}});
        let request = prepare("control_collect_table", &args, &session).unwrap();
        assert!(request.mutating());
        assert_eq!(request.timeout_ms, 10_000);
        assert_eq!(
            session.execute(&request).error.unwrap()["code"],
            "POLICY.DENIED"
        );
        assert_eq!(
            tool("control_collect_table").schema["properties"]["timeout_ms"]["maximum"],
            120_000
        );
        assert_eq!(
            tool("control_act").schema["properties"]["timeout_ms"]["maximum"],
            30_000
        );
        args["timeout_ms"] = json!(120_001);
        assert!(prepare("control_collect_table", &args, &session).is_err());
        args["timeout_ms"] = json!(120_000);
        assert_eq!(
            prepare("control_collect_table", &args, &session)
                .unwrap()
                .timeout_ms,
            120_000
        );
        assert!(prepare("control_targets", &json!({"timeout_ms":30_001}), &session).is_err());
        args["output"] = json!("ledger.csv");
        assert!(prepare("control_collect_table", &args, &session).is_err());
    }

    #[test]
    fn reading_text_is_a_read_only_request_on_an_observed_target() {
        let tool = tool("control_read_text");
        assert!(!tool.mutating);
        assert!(tool.description.contains("fraction"));
        let session = aad_control::Session::new(Vec::new(), Default::default());
        let target = json!({"session_id":"s","resource_id":"r","observation_id":"o","node_id":"n"});
        let request = prepare(
            "control_read_text",
            &json!({"target": target, "language": "en-US"}),
            &session,
        )
        .unwrap();
        assert!(!request.mutating());
        match request.operation {
            Operation::ReadText { target, language } => {
                assert_eq!(target.node_id, "n");
                assert_eq!(language.as_deref(), Some("en-US"));
            }
            other => panic!("{other:?}"),
        }
        assert!(prepare(
            "control_read_text",
            &json!({"target": target, "region": "x"}),
            &session
        )
        .is_err());
    }

    #[test]
    fn asking_whether_something_is_gone_is_expressible() {
        let expect = &tool("control_find").schema["properties"]["expect"];
        assert_eq!(expect["enum"], json!(["one", "optional"]));
    }

    #[test]
    fn an_agent_can_express_which_of_several_namesakes_it_means() {
        let locator = &tool("control_find").schema["properties"]["locator"]["properties"];
        for field in ["within", "near", "nth"] {
            let described = locator[field]["description"]
                .as_str()
                .unwrap_or_default()
                .len();
            assert!(described > 40, "{field} needs to say when it applies");
        }
        assert!(locator["node_id"].is_object());
        // Password fields often have no stable name; `protected` is how to find one.
        assert_eq!(
            locator["states"]["properties"]["protected"]["type"],
            "boolean"
        );
        // Every published field is one the protocol accepts.
        let mut sample = Map::new();
        for field in locator.as_object().unwrap().keys() {
            sample.insert(
                field.clone(),
                match field.as_str() {
                    "states" => json!({"protected": true}),
                    "within" => json!({"name": "row"}),
                    "near" => json!({"anchor": {"name": "City"}}),
                    "nth" => json!(1),
                    "match" => json!("contains"),
                    _ => json!("x"),
                },
            );
        }
        serde_json::from_value::<aad_control::Locator>(Value::Object(sample)).unwrap();
    }

    #[test]
    fn text_input_is_bounded_in_the_schema() {
        assert_eq!(
            variant("type_text")["properties"]["text"]["maxLength"],
            1024
        );
        assert_eq!(variant("fill")["properties"]["value"]["maxLength"], 4096);
        assert_eq!(
            variant("type_text")["properties"]["mode"]["enum"],
            json!(["unicode", "keys"])
        );
    }

    #[test]
    fn type_interval_contract_matches_immediate_and_saved_action_schemas() {
        let immediate = variant("type_text");
        let saved = saved_action_schema();
        let saved_type = saved["oneOf"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["properties"]["type"]["const"] == "type_text")
            .unwrap();
        let timing = &immediate["properties"]["input_timing"];
        assert_eq!(timing, &saved_type["properties"]["input_timing"]);
        let fixed = &timing["oneOf"][0];
        let human = &timing["oneOf"][1];
        assert_eq!(fixed["required"], json!(["interval_ms"]));
        assert_eq!(fixed["additionalProperties"], false);
        assert_eq!(fixed["properties"]["interval_ms"]["minimum"], 1);
        assert_eq!(fixed["properties"]["interval_ms"]["maximum"], 2000);
        assert_eq!(human["additionalProperties"], false);
        assert_eq!(human["properties"]["speed"]["minimum"], 0.5);
        assert_eq!(human["properties"]["speed"]["maximum"], 2.0);
        assert_eq!(human["properties"]["seed"]["maximum"], u32::MAX);
        for options in [
            json!({"interval_ms":1}),
            json!({"interval_ms":2000}),
            json!({}),
            json!({"speed":0.5, "seed":0}),
            json!({"speed":2.0, "seed":u32::MAX, "typo_correction":true}),
        ] {
            let value =
                json!({"type":"type_text", "mode":"keys", "text":"abc", "input_timing":options});
            let action: aad_control::Action = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(action).unwrap(), value);
        }
        for options in [
            Value::Null,
            json!([]),
            json!({"interval_ms":0}),
            json!({"interval_ms":2001}),
            json!({"interval_ms":1.5}),
            json!({"interval_ms":50,"seed":42}),
            json!({"speed":0.49}),
            json!({"speed":2.01}),
            json!({"speed":null}),
            json!({"seed":-1}),
            json!({"seed":u64::from(u32::MAX)+1}),
            json!({"typo_correction":1}),
            json!({"unexpected":false}),
        ] {
            assert!(serde_json::from_value::<aad_control::Action>(
                json!({"type":"type_text", "text":"abc", "input_timing":options})
            )
            .is_err());
        }
        assert!(serde_json::from_value::<aad_control::Action>(
            json!({"type":"click", "input_timing":{"interval_ms":50}})
        )
        .is_err());
        let default = json!({"type":"type_text", "text":"abc"});
        let action: aad_control::Action = serde_json::from_value(default.clone()).unwrap();
        assert_eq!(serde_json::to_value(action).unwrap(), default);
    }

    fn failure_response(code: &str) -> Response {
        Response {
            protocol_version: "aad-control/1".into(),
            request_id: "r".into(),
            session_id: "s".into(),
            effect: "not_applied".into(),
            commit_state: aad_control::CommitState::NotCommitted,
            data: None,
            error: Some(json!({"code": code})),
        }
    }

    #[test]
    fn failures_carry_the_recovery_that_works() {
        let mut missed = failure_response("DRIVER.ACTION_FAILED");
        assert!(payload(failure_response("DRIVER.ACTION_FAILED"))["error"]
            .get("hint")
            .is_none());
        missed.error.as_mut().unwrap()["details"] = json!({"application_responding": false});
        let missed = payload(missed);
        let guidance = missed["error"]["hint"].as_str().unwrap();
        assert!(guidance.contains("control_targets") && guidance.contains("control_observe"));
        let conflict = payload(failure_response("DRIVER.FILL_CONFLICT"));
        assert!(conflict["error"]["hint"]
            .as_str()
            .unwrap()
            .contains("Do not retry"));
        let stale = payload(failure_response("CONTROL.STALE_TARGET"));
        assert!(stale["error"]["hint"]
            .as_str()
            .unwrap()
            .contains("control_observe"));
        for code in [
            "CONTROL.AMBIGUOUS",
            "DRIVER.AMBIGUOUS_MATCH",
            "DRIVER.AMBIGUOUS",
        ] {
            let ambiguous = payload(failure_response(code));
            let hint = ambiguous["error"]["hint"].as_str().unwrap();
            for way in ["node_id", "candidates"] {
                assert!(hint.contains(way), "{code}: {way}");
            }
            if code == "DRIVER.AMBIGUOUS_MATCH" {
                for way in ["within", "near", "nth"] {
                    assert!(hint.contains(way), "{code}: {way}");
                }
            } else {
                assert!(hint.contains("role/name"), "{code}");
                for unsupported in ["within", "near", "nth"] {
                    assert!(!hint.contains(unsupported), "{code}: {unsupported}");
                }
            }
        }
        assert!(payload(failure_response("CONTROL.SOMETHING_ELSE"))["error"]
            .get("hint")
            .is_none());
    }

    fn truncation_hint(details: Value) -> String {
        let mut response = failure_response("CONTROL.OBSERVATION_TRUNCATED");
        response.error.as_mut().unwrap()["details"] = details;
        let refused = payload(response);
        assert_eq!(refused["effect"], "not_applied");
        refused["error"]["hint"].as_str().unwrap().into()
    }

    #[test]
    fn truncation_hints_follow_the_limit_that_was_hit() {
        // The Electron sample: 406 nodes, cut at max_depth 32 with max_nodes 2000.
        let depth = truncation_hint(json!({
            "truncation_reasons": [{"code":"max_depth","node_id":"n57","limit":32}],
            "max_nodes": 2000
        }));
        assert!(depth.contains("does not lift max_depth"), "{depth}");
        assert!(depth.contains("view.scope_target"), "{depth}");
        assert!(
            depth.contains(aad_control::truncation::WINDOW_ACTION),
            "{depth}"
        );
        assert!(!depth.contains("Raise max_nodes"), "{depth}");

        let below = truncation_hint(json!({
            "truncation_reasons": [{"code":"max_nodes","limit":300}],
            "max_nodes": 300
        }));
        assert!(below.starts_with("Raise max_nodes (up to 2000)"), "{below}");
        let spent = truncation_hint(json!({
            "truncation_reasons": [{"code":"max_nodes","limit":2000}],
            "max_nodes": 2000
        }));
        assert!(spent.contains("already at its 2000 maximum"), "{spent}");
        assert!(!spent.contains("Raise max_nodes"), "{spent}");

        let several = truncation_hint(json!({
            "truncation_reasons": [{"code":"max_depth","limit":32},
                                   {"code":"max_nodes","limit":800},
                                   {"code":"children_unavailable","node_id":"n4"}],
            "max_nodes": 800
        }));
        assert!(several.contains("does not lift max_depth"), "{several}");
        assert!(several.contains("stops changing"), "{several}");

        for details in [
            json!({}),
            json!({"truncation_reasons": [], "max_nodes": 1000}),
        ] {
            let general = truncation_hint(details);
            assert!(general.starts_with("Observe again"), "{general}");
            assert!(!general.contains("Raise max_nodes"), "{general}");
        }
    }

    #[test]
    fn ambiguous_hint_uses_the_failing_layer() {
        let with_details = |details: Value| {
            let mut response = failure_response("DRIVER.AMBIGUOUS");
            response.error.as_mut().unwrap()["details"] = details;
            payload(response)
        };
        // A leaf repeated across the scope: point at within with the ancestor.
        let scope = with_details(json!({"layer": "target"}));
        let hint = scope["error"]["hint"].as_str().unwrap();
        assert!(hint.contains("within"), "{hint}");
        assert!(hint.contains("ancestor"), "{hint}");
        // The leaf still repeated inside a named container: role/name or node_id.
        let inside = with_details(json!({"layer": "target", "within": {"name": "Stock panel"}}));
        let hint = inside["error"]["hint"].as_str().unwrap();
        assert!(hint.contains("role/name"), "{hint}");
        assert!(!hint.contains("ancestor"), "{hint}");
        // The container itself repeated: within.role.
        let container = with_details(json!({"layer": "container"}));
        let hint = container["error"]["hint"].as_str().unwrap();
        assert!(hint.contains("within.role"), "{hint}");
    }

    #[test]
    fn point_not_proven_guidance_matches_dispatch_state() {
        let code = "DRIVER.POINT_NOT_PROVEN";
        let mut response = failure_response(code);
        response.error.as_mut().unwrap()["details"] = json!({"dispatch_started": false});
        let point = payload(response.clone());
        assert_eq!(point["error"]["code"], code);
        assert_eq!(point["effect"], "not_applied");
        assert_eq!(point["commit_state"], "not_committed");
        assert_eq!(point["error"]["details"]["dispatch_started"], false);
        let hint = point["error"]["hint"].as_str().unwrap();
        for way in [
            "no input was sent",
            "control_observe",
            "leaf",
            "scroll",
            "keyboard",
        ] {
            assert!(hint.contains(way), "{way}");
        }

        let progress = json!({"unit": "button", "delivered": 1, "total": 1,
                              "proven_window": 42, "released": true});
        let point = payload(Response {
            effect: "unknown".into(),
            commit_state: aad_control::CommitState::Unknown,
            error: Some(json!({"code": code, "details": {
                "dispatch_started": true,
                "input_progress": progress,
            }})),
            ..response
        });
        assert_eq!(point["error"]["code"], code);
        assert_eq!(point["effect"], "unknown");
        assert_eq!(point["commit_state"], "unknown");
        assert_eq!(point["error"]["details"]["dispatch_started"], true);
        assert_eq!(point["error"]["details"]["input_progress"], progress);
        let hint = point["error"]["hint"].as_str().unwrap();
        for way in [
            "input dispatch started",
            "details.input_progress.delivered",
            "details.input_progress.released",
            "control_observe",
            "drag source and target",
            "before retrying",
        ] {
            assert!(hint.contains(way), "{way}");
        }
        assert!(!hint.contains("no input was sent"));
    }
}
