//! Native Linux AT-SPI capability provider.
//!
//! The stateful driver core is platform-neutral and accepts an injected backend
//! for contract tests. On Linux, [`native_provider`] connects directly to the
//! accessibility D-Bus with pure-Rust `zbus`; no Python worker is involved.

use aad_core::AutomationError;
use aad_platform::input_timing::{typing_options_schema, InputTiming};
use aad_plugin::{manifest, CapabilityManifest};
use aad_runtime::{ArtifactStore, CancellationToken, Provider};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

mod cross_resource;
mod selection;
#[doc(hidden)]
pub use selection::Combo;
mod timed_click;
mod timed_drag;
mod timed_scroll;
pub use cross_resource::{DragBetweenEndpoint, DragBetweenRequest};
#[doc(hidden)]
pub use timed_click::{TimedClickOptions, TimedClickRequest, TimedClickValidation};
#[doc(hidden)]
pub use timed_drag::{TimedDragOptions, TimedDragRequest, TimedDragValidation};
pub use timed_scroll::TimedScrollRequest;

pub const PROVIDER_NAME: &str = "desktop.linux_atspi";
pub const PROVIDER_VERSION: &str = "0.1.0";
const MAX_FIELD_CHARS: usize = 4096;
const MAX_TYPE_TEXT_CHARS: usize = 1024;
const MAX_TYPE_TEXT_BYTES: usize = 4096;
const DEFAULT_MAX_DEPTH: u32 = 32;
const DEFAULT_MAX_NODES: usize = 1000;
const MAX_DEPTH: u32 = 128;
const MAX_NODES: usize = 5000;
const MAX_CANDIDATE_SUMMARIES: usize = 10;
const MAX_WITHIN_CONTAINERS: usize = 8;
const WRITE_ACTIONS: &[&str] = &[
    "activate",
    "check",
    "close_window",
    "collapse",
    "drag",
    "expand",
    "focus",
    "invoke",
    "key_chord",
    "maximize",
    "minimize",
    "paste",
    "pointer_click",
    "pointer_gesture",
    "restore",
    "select",
    "set_text",
    "secret_input",
    "toggle",
    "type_text",
];
/// Actions on a top-level window's own frame node, carried out by the
/// window manager (EWMH) and verified by reading the state back.
pub const WINDOW_ACTIONS: &[&str] = &[
    "minimize",
    "maximize",
    "restore",
    "close_window",
    "activate",
];
const MAX_PASTE_CHARS: usize = 4096;
const DEFAULT_CLIPBOARD_CHARS: usize = 16_384;
const MAX_CLIPBOARD_CHARS: usize = 65_536;
const STATE_NAMES: &[&str] = &[
    "enabled",
    "visible",
    "showing",
    "focusable",
    "focused",
    "editable",
    "sensitive",
    "protected",
    "checked",
    "expandable",
    "expanded",
    "selectable",
    "selected",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeRef {
    pub bus_name: String,
    pub object_path: String,
}

/// A top-level window from the same freshly captured tree as an input target.
/// This is an internal anchor, never a caller-provided coordinate or window id.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowAnchor {
    pub native: NativeRef,
    pub bounds: Bounds,
    x11: Option<X11WindowBinding>,
}

/// Explicit timed input bound to a freshly resolved AT-SPI element.
pub struct TimedTextRequest<'a> {
    pub target: &'a NativeRef,
    pub window: Option<&'a WindowAnchor>,
    pub text: &'a str,
    pub keys: bool,
    pub process_id: u32,
    pub deadline: Instant,
    pub seed: Option<u32>,
    pub speed: f64,
    pub typo_correction: bool,
}

fn timed_typing_unavailable() -> AutomationError {
    driver_error(
        "DRIVER.ACTION_UNSUPPORTED",
        "Linux XTest helper is missing timed-typing-v1",
    )
    .with_detail("required_feature", json!("timed-typing-v1"))
}

/// Private platform state returned by the Linux backend for this observation.
#[doc(hidden)]
#[derive(Clone, Debug, PartialEq)]
pub struct X11WindowBinding {
    client: u32,
    proof: Value,
}

/// Private native path: source, intermediate anchors, then destination. Every
/// coordinate was derived from one revalidated observed surface's fractions.
pub struct DragPathRequest<'a> {
    pub target: &'a NativeRef,
    pub window: Option<&'a WindowAnchor>,
    pub points: &'a [(i32, i32)],
    pub button: u8,
    pub modifiers: &'a [String],
    pub hold_ms: Option<u16>,
    pub process_id: u32,
    pub deadline: Instant,
}

pub type DragPathValidation = Arc<dyn Fn(usize) -> Result<(), AutomationError> + Send + Sync>;

#[derive(Clone, Debug)]
pub struct BackendNode {
    pub native: NativeRef,
    pub parent_index: Option<usize>,
    pub role: String,
    pub name: Option<String>,
    pub description: Option<String>,
    pub value: Option<String>,
    pub attributes: BTreeMap<String, String>,
    pub states: BTreeMap<String, Option<bool>>,
    pub bounds: Option<Bounds>,
    pub actions: Vec<String>,
    pub provenance: Map<String, Value>,
}

#[derive(Clone, Debug)]
pub struct BackendSnapshot {
    pub application: Map<String, Value>,
    pub nodes: Vec<BackendNode>,
    pub truncated: bool,
    /// Bounded, content-free explanations for an incomplete capture.
    pub truncation_reasons: Vec<Value>,
    /// Private geometry inventory used only for Qt/X11 window proof.
    #[doc(hidden)]
    pub qt_x11_windows: Option<Vec<QtX11Window>>,
}

#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct QtX11Window {
    native: NativeRef,
    name: String,
    raw: Bounds,
    candidates: Vec<QtX11Client>,
    unique_client: Option<QtX11Client>,
}

#[derive(Clone, Copy, Debug)]
struct QtX11Client {
    xid: u32,
    bounds: Bounds,
    viewable: bool,
}

/// A pointer gesture, already validated, in X11's own button numbering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gesture {
    /// Button 1 left, 2 middle, 3 right; one or two clicks.
    Click {
        button: u8,
        count: u8,
    },
    /// Button 4 up, 5 down, 6 left, 7 right; one press per notch.
    Wheel {
        button: u8,
        notches: u8,
    },
    Hover {
        ms: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bounds {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Bounds {
    fn to_json(self) -> Value {
        json!({"x": self.x, "y": self.y, "width": self.width, "height": self.height})
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapturePurpose {
    Observation,
    ScrollProof,
}

pub trait AtspiBackend: Send + Sync {
    #[doc(hidden)]
    fn observe_x11_windows(
        &self,
        _snapshot: &mut BackendSnapshot,
        _deadline: Instant,
    ) -> BTreeMap<usize, X11WindowBinding> {
        BTreeMap::new()
    }
    /// Only qualifying, complete combo subtrees may expose select.
    #[doc(hidden)]
    fn observed_combos(
        &self,
        _snapshot: &BackendSnapshot,
        _deadline: Instant,
    ) -> Result<BTreeMap<usize, Combo>, AutomationError> {
        Ok(BTreeMap::new())
    }
    #[doc(hidden)]
    fn select_option(
        &self,
        _combo: &Combo,
        _index: usize,
        _deadline: Instant,
    ) -> Result<Value, AutomationError> {
        Err(selection::unavailable())
    }
    fn read_table(
        &self,
        _target: &NativeRef,
        _columns: &[String],
        _budget: usize,
        _deadline: Instant,
    ) -> Result<Value, AutomationError> {
        Err(driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "no AT-SPI Table reader",
        ))
    }
    fn supports_cross_resource_drag(&self) -> bool {
        false
    }
    fn retains_resource_observations(&self) -> bool {
        false
    }
    fn qt_text_drop(&self, _request: DragBetweenRequest<'_>) -> Result<Value, AutomationError> {
        Err(driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "directed Qt drop is unavailable",
        ))
    }
    fn qt_model_item_drop(
        &self,
        _request: DragBetweenRequest<'_>,
    ) -> Result<Value, AutomationError> {
        Err(driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "directed Qt model item drop is unavailable",
        ))
    }
    fn drag_between(
        &self,
        _request: DragBetweenRequest<'_>,
        _validate: DragPathValidation,
    ) -> Result<Value, AutomationError> {
        Err(driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "cross-resource drag is unavailable",
        ))
    }
    /// Return an invocation-local view sharing persistent observation state.
    /// The token must never replace a session policy or persist into later calls.
    fn cancellation_scope(&self, _token: &CancellationToken) -> Option<Arc<dyn AtspiBackend>> {
        None
    }
    fn name(&self) -> &str;
    fn session_info(&self) -> Map<String, Value>;
    fn inspect_session(&self, _deadline: Instant) -> Map<String, Value> {
        self.session_info()
    }
    /// Explain a missing synthetic action without blocking semantic AT-SPI actions.
    fn check_action_support(
        &self,
        _action: &str,
        _deadline: Instant,
    ) -> Result<(), AutomationError> {
        Ok(())
    }
    fn list_applications(
        &self,
        deadline: Instant,
    ) -> Result<Vec<Map<String, Value>>, AutomationError>;
    fn capture(
        &self,
        application: &Map<String, Value>,
        max_depth: u32,
        max_nodes: usize,
        deadline: Instant,
    ) -> Result<BackendSnapshot, AutomationError>;
    /// Capture a previously observed root, retaining ancestors needed for hit testing.
    fn capture_scope(
        &self,
        _application: &Map<String, Value>,
        _root: &NativeRef,
        _max_depth: u32,
        _max_nodes: usize,
        _deadline: Instant,
    ) -> Result<BackendSnapshot, AutomationError> {
        Err(driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "scoped capture is unavailable",
        ))
    }
    /// A fresh complete tree for scroll identity, protection and hit proof.
    /// Backends without a proof projection retain the ordinary full capture.
    fn capture_scroll_proof(
        &self,
        application: &Map<String, Value>,
        _root: &NativeRef,
        max_depth: u32,
        max_nodes: usize,
        deadline: Instant,
        _purpose: CapturePurpose,
    ) -> Result<BackendSnapshot, AutomationError> {
        self.capture(application, max_depth, max_nodes, deadline)
    }
    fn focus(
        &self,
        target: &NativeRef,
        _window: Option<&WindowAnchor>,
        deadline: Instant,
    ) -> Result<Value, AutomationError>;
    fn invoke(&self, target: &NativeRef, deadline: Instant) -> Result<Value, AutomationError>;
    /// Invoke the exact canonical activation selected by the fresh observation.
    fn invoke_named(
        &self,
        target: &NativeRef,
        name: &str,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        self.named_action(target, name, deadline)
    }
    /// Recheck the observed state at dispatch and confirm the requested state
    /// on the same accessible. A generic activation cannot supply this contract.
    fn set_checked(
        &self,
        _target: &NativeRef,
        _verb: &str,
        _observed: bool,
        _checked: bool,
        _deadline: Instant,
    ) -> Result<Value, AutomationError> {
        Err(driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "setting a checkbox state is unavailable",
        ))
    }
    fn set_text(
        &self,
        target: &NativeRef,
        text: &str,
        deadline: Instant,
    ) -> Result<Value, AutomationError>;
    /// Only the current role and states of the same GTK 3 text view, no text.
    fn gtk3_multiline_writable(&self, _target: &NativeRef) -> bool {
        false
    }
    /// The rest of a large tree may have taken time to scan since this
    /// editor was read. Recheck just that accessible before a guarded write.
    fn verify_fill(
        &self,
        _target: &NativeRef,
        _expected: &str,
        _toolkit: &str,
        _deadline: Instant,
    ) -> Result<(), AutomationError> {
        Err(fill_conflict())
    }
    /// Trusted server-bound replacement for a fresh protected editable element.
    /// Implementations must neither use the clipboard nor expose text or its length.
    fn secret_input(
        &self,
        _target: &NativeRef,
        _text: &str,
        _deadline: Instant,
    ) -> Result<Value, AutomationError> {
        Err(driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "secret replacement is unavailable",
        ))
    }
    fn named_action(
        &self,
        target: &NativeRef,
        name: &str,
        deadline: Instant,
    ) -> Result<Value, AutomationError>;
    fn type_text(
        &self,
        _target: &NativeRef,
        _window: Option<&WindowAnchor>,
        _text: &str,
        _process_id: u32,
        _deadline: Instant,
        _interval: Option<Duration>,
    ) -> Result<Value, AutomationError> {
        Err(driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "native type_text helper is unavailable",
        ))
    }
    /// Send existing layout keys through the focused application's input method.
    /// This does not promise that committed text equals the requested key string.
    fn type_text_keys(
        &self,
        _target: &NativeRef,
        _window: Option<&WindowAnchor>,
        _text: &str,
        _process_id: u32,
        _deadline: Instant,
        _interval: Option<Duration>,
    ) -> Result<Value, AutomationError> {
        Err(driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "layout-aware key typing is unavailable",
        ))
    }
    fn check_timed_typing_support(
        &self,
        _correction: bool,
        _deadline: Instant,
    ) -> Result<(), AutomationError> {
        Err(timed_typing_unavailable())
    }
    fn type_text_timed(&self, _request: TimedTextRequest<'_>) -> Result<Value, AutomationError> {
        Err(timed_typing_unavailable())
    }
    fn pointer_click(
        &self,
        _target: &NativeRef,
        _point: (i32, i32),
        _process_id: u32,
        _deadline: Instant,
    ) -> Result<Value, AutomationError> {
        Err(driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "native pointer_click helper is unavailable",
        ))
    }
    fn pointer_gesture(
        &self,
        _target: &NativeRef,
        _point: (i32, i32),
        _gesture: Gesture,
        _process_id: u32,
        _deadline: Instant,
    ) -> Result<Value, AutomationError> {
        Err(driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "native pointer_gesture helper is unavailable",
        ))
    }
    #[doc(hidden)]
    fn check_timed_click_support(&self, _deadline: Instant) -> Result<(), AutomationError> {
        Err(timed_click::unsupported())
    }
    #[doc(hidden)]
    fn timed_click(&self, _request: TimedClickRequest<'_>) -> Result<Value, AutomationError> {
        Err(timed_click::unsupported())
    }
    #[doc(hidden)]
    fn check_timed_drag_support(&self, _deadline: Instant) -> Result<(), AutomationError> {
        Err(timed_drag::unsupported())
    }
    #[doc(hidden)]
    fn timed_drag(&self, _request: TimedDragRequest<'_>) -> Result<Value, AutomationError> {
        Err(timed_drag::unsupported())
    }

    fn check_timed_scroll_support(&self, _deadline: Instant) -> Result<(), AutomationError> {
        Err(timed_scroll::unsupported())
    }

    fn timed_scroll(&self, _request: TimedScrollRequest<'_>) -> Result<Value, AutomationError> {
        Err(timed_scroll::unsupported())
    }
    fn pointer_click_in_window(
        &self,
        target: &NativeRef,
        _window: Option<&WindowAnchor>,
        point: (i32, i32),
        process_id: u32,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        self.pointer_click(target, point, process_id, deadline)
    }
    #[allow(clippy::too_many_arguments)]
    fn pointer_gesture_modified(
        &self,
        target: &NativeRef,
        _window: Option<&WindowAnchor>,
        point: (i32, i32),
        gesture: Gesture,
        modifiers: &[String],
        hold_ms: Option<u16>,
        process_id: u32,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        if !modifiers.is_empty() || hold_ms.is_some() {
            return Err(driver_error(
                "DRIVER.ACTION_UNSUPPORTED",
                "pointer modifiers or bounded hold are unavailable",
            ));
        }
        self.pointer_gesture(target, point, gesture, process_id, deadline)
    }
    #[allow(clippy::too_many_arguments)]
    fn drag(
        &self,
        _target: &NativeRef,
        _from: (i32, i32),
        _to: (i32, i32),
        _button: u8,
        _process_id: u32,
        _deadline: Instant,
    ) -> Result<Value, AutomationError> {
        Err(driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "native drag helper is unavailable",
        ))
    }
    #[allow(clippy::too_many_arguments)]
    fn drag_modified(
        &self,
        target: &NativeRef,
        _window: Option<&WindowAnchor>,
        _destination_window: Option<&WindowAnchor>,
        from: (i32, i32),
        to: (i32, i32),
        button: u8,
        modifiers: &[String],
        hold_ms: Option<u16>,
        process_id: u32,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        if !modifiers.is_empty() || hold_ms.is_some() {
            return Err(driver_error(
                "DRIVER.ACTION_UNSUPPORTED",
                "drag modifiers or bounded hold are unavailable",
            ));
        }
        self.drag(target, from, to, button, process_id, deadline)
    }
    fn drag_path(
        &self,
        _request: DragPathRequest<'_>,
        _validate: DragPathValidation,
    ) -> Result<Value, AutomationError> {
        Err(driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "anchored drag paths are unavailable",
        ))
    }
    fn key_chord(
        &self,
        _target: &NativeRef,
        _window: Option<&WindowAnchor>,
        _keys: &[String],
        _hold_ms: Option<u16>,
        _process_id: u32,
        _deadline: Instant,
    ) -> Result<Value, AutomationError> {
        Err(driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "native key_chord helper is unavailable",
        ))
    }
    /// Start watching what a person does in an application.
    fn start_recording(
        &self,
        _application: &Map<String, Value>,
        _deadline: Instant,
    ) -> Result<String, AutomationError> {
        Err(driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "this backend cannot record",
        ))
    }
    /// The raw events seen since the last call: `{events, dropped}`.
    fn collect_recording(&self, _id: &str) -> Result<Value, AutomationError> {
        Err(driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "this backend cannot record",
        ))
    }
    fn stop_recording(&self, _id: &str) -> Result<(), AutomationError> {
        Err(driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "this backend cannot record",
        ))
    }
    fn accessible_at_point(
        &self,
        _root: &NativeRef,
        _point: (i32, i32),
        _deadline: Instant,
    ) -> Result<Option<NativeRef>, AutomationError> {
        Err(driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "AT-SPI point lookup is unavailable",
        ))
    }
    /// Hit-test a window-local point in the target's own GTK widget tree.
    fn widget_hit(
        &self,
        _target: &NativeRef,
        _top: &str,
        _point: (i32, i32),
        _deadline: Instant,
    ) -> Result<bool, AutomationError> {
        Ok(false)
    }
    fn gtk3_click(
        &self,
        _target: &NativeRef,
        _window: Option<&WindowAnchor>,
        _point: (i32, i32),
        _process_id: u32,
        _deadline: Instant,
    ) -> Result<Value, AutomationError> {
        Err(driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "GTK widget click is unavailable",
        ))
    }
    /// The element's parent, or `None` above the application.
    fn parent(
        &self,
        _node: &NativeRef,
        _deadline: Instant,
    ) -> Result<Option<NativeRef>, AutomationError> {
        Err(driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "AT-SPI parent lookup is unavailable",
        ))
    }
    fn capture_target(
        &self,
        _target: &NativeRef,
        _bounds: Bounds,
        _process_id: u32,
        _deadline: Instant,
    ) -> Result<(Vec<u8>, Map<String, Value>), AutomationError> {
        Err(driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "native capture_target helper is unavailable",
        ))
    }
    /// One of [`WINDOW_ACTIONS`] on the top-level window at `bounds` owned by
    /// `process_id`; answers only once the window manager reports the state.
    fn window_action(
        &self,
        _target: &NativeRef,
        _window: Option<&WindowAnchor>,
        _action: &str,
        _bounds: Bounds,
        _process_id: u32,
        _deadline: Instant,
    ) -> Result<Value, AutomationError> {
        Err(driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "window actions need an EWMH window manager and the X11 helper",
        ))
    }
    /// Focus the target and paste `text` into it through the clipboard,
    /// putting the previous clipboard back afterwards.
    fn paste(
        &self,
        _target: &NativeRef,
        _window: Option<&WindowAnchor>,
        _text: &str,
        _process_id: u32,
        _deadline: Instant,
    ) -> Result<Value, AutomationError> {
        Err(driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "paste needs the X11 helper",
        ))
    }
    /// The CLIPBOARD selection's text, at most `max_bytes` of UTF-8:
    /// `{"has_text", "text", "truncated"}`.
    fn clipboard_text(
        &self,
        _max_bytes: usize,
        _deadline: Instant,
    ) -> Result<Value, AutomationError> {
        Err(driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "reading the clipboard needs the X11 helper",
        ))
    }
    /// Press a chord wherever keyboard focus is, anchored on nothing.
    fn global_key(&self, _keys: &[String], _deadline: Instant) -> Result<Value, AutomationError> {
        Err(driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "global keys need the X11 helper",
        ))
    }
}

#[derive(Clone)]
struct Scope {
    id: String,
    root: NativeRef,
    fingerprint: String,
    application: Value,
}

#[derive(Clone)]
struct Record {
    public: Value,
    handles: BTreeMap<String, NativeRef>,
    x11_windows: BTreeMap<String, X11WindowBinding>,
    combos: BTreeMap<String, Combo>,
    fingerprints: BTreeMap<String, String>,
    // Only ids. The bounded text itself stays in the existing observation.
    complete_text: BTreeSet<String>,
    gtk3_multiline: BTreeSet<String>,
    members: BTreeSet<String>,
    application_selector: Map<String, Value>,
    max_depth: u32,
    max_nodes: usize,
    scope: Option<Scope>,
    valid: bool,
    created: Instant,
}

#[derive(Default)]
struct DriverState {
    revision: u64,
    current: Option<Record>,
    retained: VecDeque<Record>,
}

pub struct AtspiProvider {
    backend: Arc<dyn AtspiBackend>,
    manifest: CapabilityManifest,
    generation: String,
    state: Arc<Mutex<DriverState>>,
    retain_resources: bool,
    invocation_gate: Arc<Mutex<()>>,
    cancellation: Option<CancellationToken>,
}

impl AtspiProvider {
    pub fn new(backend: Arc<dyn AtspiBackend>) -> Result<Self, AutomationError> {
        let cross_resource_drag = backend.supports_cross_resource_drag();
        let retain_resources = cross_resource_drag || backend.retains_resource_observations();
        let mut document = if cross_resource_drag {
            cross_resource::enabled_manifest()
        } else {
            manifest_document()
        };
        if retain_resources {
            document["retains_resource_observations"] = json!(true);
        }
        Ok(Self {
            backend,
            manifest: manifest::parse(&document).map_err(|reason| {
                driver_error(
                    "DRIVER.INTERNAL",
                    format!("built-in AT-SPI manifest is invalid: {reason}"),
                )
            })?,
            generation: uuid::Uuid::new_v4().simple().to_string(),
            state: Arc::new(Mutex::new(DriverState::default())),
            retain_resources,
            invocation_gate: Arc::new(Mutex::new(())),
            cancellation: None,
        })
    }

    fn deadline(timeout: Option<Duration>) -> Result<Instant, AutomationError> {
        let duration = timeout.unwrap_or(Duration::from_secs(30));
        if duration.is_zero() {
            return Err(timeout_error(false));
        }
        Ok(Instant::now() + duration)
    }

    fn call(
        &self,
        action: &str,
        args: Value,
        deadline: Instant,
        artifacts: Option<&ArtifactStore>,
    ) -> Result<Value, AutomationError> {
        let _guard = loop {
            remaining(deadline, false)?;
            if let Some(token) = &self.cancellation {
                token.check()?;
            }
            match self.invocation_gate.try_lock() {
                Ok(guard) => break guard,
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(5)),
                Err(TryLockError::Poisoned(_)) => {
                    return Err(driver_error(
                        "DRIVER.ACTION_FAILED",
                        "provider invocation state is unavailable",
                    ));
                }
            }
        };
        let short = action
            .strip_prefix(PROVIDER_NAME)
            .and_then(|a| a.strip_prefix('.'))
            .and_then(|a| a.strip_suffix("@1"));
        let written = short.is_some_and(|a| {
            WRITE_ACTIONS.contains(&a) || matches!(a, "drag_between" | "global_key")
        });
        let result = self.call_unguarded(action, args, deadline, artifacts);
        // Serializing publication with input prevents an overlapping read from
        // silently re-authorizing records while another call owns native input.
        if written && self.retain_resources {
            if let Ok(mut state) = self.state.lock() {
                state.invalidate_all();
            }
        }
        if !result
            .as_ref()
            .err()
            .is_some_and(|e| e.code == "DRIVER.CANCELLED")
        {
            if let Some(token) = &self.cancellation {
                if token.is_cancelled() {
                    if written {
                        if let Ok(mut state) = self.state.lock() {
                            state.invalidate_all();
                        }
                    }
                    let cancelled = token.check().unwrap_err().with_effect(if written {
                        "unknown"
                    } else {
                        "not_applied"
                    });
                    return Err(with_typing_cleanup(
                        cancelled,
                        short,
                        match &result {
                            Ok(reply) => reply["backend_result"]["input"].as_object(),
                            Err(error) => Some(&error.details),
                        },
                    ));
                }
            }
        }
        result
    }

    fn call_unguarded(
        &self,
        action: &str,
        args: Value,
        deadline: Instant,
        artifacts: Option<&ArtifactStore>,
    ) -> Result<Value, AutomationError> {
        remaining(deadline, false)?;
        let short = action
            .strip_prefix(PROVIDER_NAME)
            .and_then(|value| value.strip_prefix('.'))
            .and_then(|value| value.strip_suffix("@1"))
            .ok_or_else(|| invalid("unknown AT-SPI action"))?;
        let args = args
            .as_object()
            .ok_or_else(|| invalid("args must be an object"))?;
        match short {
            "inspect_session" => {
                only_keys(args, &[])?;
                let session = self.backend.inspect_session(deadline);
                Ok(json!({
                    "backend": self.backend.name(),
                    "session_type": bounded_optional_string(session.get("session_type")),
                    "desktop": bounded_optional_string(session.get("desktop")),
                    "input_helper": session.get("input_helper").cloned().unwrap_or(Value::Null),
                }))
            }
            "list_applications" => {
                only_keys(args, &[])?;
                Ok(json!({
                    "session": self.backend.session_info(),
                    "backend": self.backend.name(),
                    "applications": self.backend.list_applications(deadline)?,
                }))
            }
            "snapshot" => self.snapshot(args, deadline),
            "snapshot_scope" => self.snapshot_scope(args, deadline),
            "read_table" => {
                only_keys(args, &["target", "locator", "columns", "max_characters"])?;
                let columns: Vec<String> =
                    serde_json::from_value(args.get("columns").cloned().unwrap_or(Value::Null))
                        .map_err(|_| invalid("expected table columns"))?;
                if !(1..=32).contains(&columns.len())
                    || columns
                        .iter()
                        .any(|name| name.trim().is_empty() || name.len() > 256)
                    || columns
                        .iter()
                        .collect::<std::collections::BTreeSet<_>>()
                        .len()
                        != columns.len()
                {
                    return Err(invalid("invalid selected columns"));
                }
                let budget = bounded_integer(
                    args.get("max_characters"),
                    20000,
                    500,
                    200000,
                    "max_characters",
                )? as usize;
                let (_, _, node, native) =
                    self.fresh_target(args, deadline, "read_table", false)?;
                if node["states"]["protected"] != false
                    || node["provenance"]["scope_context"] == true
                {
                    return Err(driver_error(
                        "DRIVER.ACTION_UNSUPPORTED",
                        "table identity or protection is incomplete",
                    ));
                }
                self.backend.read_table(&native, &columns, budget, deadline)
            }
            "drag_between" => self.drag_between(args, deadline),
            "find" => self.find(args, deadline),
            "capture_target" => self.capture_target(args, deadline, artifacts),
            "capture" => self.capture_inline(args, deadline),
            "clipboard_read" => {
                only_keys(args, &["max_characters"])?;
                let max = bounded_integer(
                    args.get("max_characters"),
                    DEFAULT_CLIPBOARD_CHARS as u64,
                    1,
                    MAX_CLIPBOARD_CHARS as u64,
                    "max_characters",
                )? as usize;
                // Ask for enough UTF-8 to hold max characters plus one, so a
                // longer clipboard is reported as truncated.
                let read = self.backend.clipboard_text(4 * (max + 1), deadline)?;
                let text = read["text"].as_str().unwrap_or_default();
                let characters = text.chars().count();
                let has_text = read["has_text"] == true;
                Ok(json!({
                    "has_text": has_text,
                    "text": if has_text { json!(text.chars().take(max).collect::<String>()) } else { Value::Null },
                    "characters": characters,
                    "truncated": characters > max || read["truncated"] == true,
                }))
            }
            "global_key" => {
                only_keys(args, &["keys"])?;
                let keys = parse_keys(args.get("keys"))?;
                refuse_reserved_chord(&keys)?;
                self.backend.global_key(&keys, deadline)
            }
            "watch" => {
                only_keys(args, &["application"])?;
                let application = args
                    .get("application")
                    .and_then(Value::as_object)
                    .ok_or_else(|| invalid("watch.application must be an object"))?;
                let id = self.backend.start_recording(application, deadline)?;
                Ok(json!({"capture_id": id}))
            }
            "collect" | "release" => {
                only_keys(args, &["capture_id"])?;
                let id = args
                    .get("capture_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid("capture_id is required"))?;
                if short == "collect" {
                    self.backend.collect_recording(id)
                } else {
                    self.backend.stop_recording(id)?;
                    Ok(json!({"released": true}))
                }
            }
            "secret_input" => self
                .secret_input(args, deadline)
                .map_err(redact_secret_error),
            action if WRITE_ACTIONS.contains(&action) => self.write(action, args, deadline),
            _ => Err(invalid("unknown AT-SPI action")),
        }
    }

    fn snapshot(
        &self,
        args: &Map<String, Value>,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        only_keys(args, &["application", "max_depth", "max_nodes"])?;
        let selector = application_selector(args.get("application"))?;
        let max_depth = bounded_integer(
            args.get("max_depth"),
            DEFAULT_MAX_DEPTH as u64,
            0,
            MAX_DEPTH as u64,
            "max_depth",
        )? as u32;
        let max_nodes = bounded_integer(
            args.get("max_nodes"),
            DEFAULT_MAX_NODES as u64,
            1,
            MAX_NODES as u64,
            "max_nodes",
        )? as usize;
        let record = self.capture(&selector, max_depth, max_nodes, deadline)?;
        Ok(record.public)
    }

    fn capture(
        &self,
        selector: &Map<String, Value>,
        max_depth: u32,
        max_nodes: usize,
        deadline: Instant,
    ) -> Result<Record, AutomationError> {
        self.capture_scoped(selector, max_depth, max_nodes, None, deadline)
    }

    fn snapshot_scope(
        &self,
        args: &Map<String, Value>,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        only_keys(
            args,
            &[
                "target",
                "locator",
                "scope_id",
                "application",
                "max_depth",
                "max_nodes",
            ],
        )?;
        let max_depth = bounded_integer(
            args.get("max_depth"),
            DEFAULT_MAX_DEPTH as u64,
            0,
            MAX_DEPTH as u64,
            "max_depth",
        )? as u32;
        let max_nodes = bounded_integer(
            args.get("max_nodes"),
            DEFAULT_MAX_NODES as u64,
            1,
            MAX_NODES as u64,
            "max_nodes",
        )? as usize;
        let (record, scope) = if let Some(scope_id) = args.get("scope_id") {
            if args.contains_key("target") || args.contains_key("locator") {
                return Err(invalid(
                    "scope_id and target/locator are mutually exclusive",
                ));
            }
            let scope_id = required_string(scope_id, "scope_id")?;
            let selector = application_selector(args.get("application"))?;
            let state = self
                .state
                .lock()
                .map_err(|_| driver_error("DRIVER.ACTION_FAILED", "driver state is unavailable"))?;
            let record = state
                .scope_record(scope_id, self.retain_resources)
                .ok_or_else(|| stale("scope is no longer current"))?
                .clone();
            let scope = record
                .scope
                .as_ref()
                .filter(|scope| scope.id == scope_id)
                .ok_or_else(|| stale("scope is no longer current"))?
                .clone();
            if selector != record.application_selector {
                return Err(stale("scope belongs to a different application selector"));
            }
            (record, scope)
        } else {
            if args.contains_key("application") {
                return Err(invalid("target-based scope uses its observed application"));
            }
            let record = self.observed_record(args)?;
            let node_id = required_string(&args["target"]["node_id"], "target.node_id")?;
            let locator = parse_locator(args.get("locator"))?;
            // This read-only narrowing operation may start from an incomplete
            // tree, but can only select a native identity actually observed.
            let resolved = resolve(&record, &locator, deadline)?;
            let resolved_id = resolved["node_id"].as_str().expect("normalized node id");
            let root = record
                .handles
                .get(node_id)
                .ok_or_else(|| stale("scope root was not observed"))?;
            if !record.members.contains(node_id) {
                return Err(stale("context ancestors cannot expand the observed scope"));
            }
            if record.handles.get(resolved_id) != Some(root)
                || record.fingerprints.get(resolved_id) != record.fingerprints.get(node_id)
            {
                return Err(stale("scope target does not match its observed locator"));
            }
            let scope = Scope {
                id: uuid::Uuid::new_v4().simple().to_string(),
                root: root.clone(),
                fingerprint: record.fingerprints[node_id].clone(),
                application: record.public["application"].clone(),
            };
            (record, scope)
        };
        Ok(self
            .capture_scoped(
                &record.application_selector,
                max_depth,
                max_nodes,
                Some(scope),
                deadline,
            )?
            .public)
    }

    fn capture_scoped(
        &self,
        selector: &Map<String, Value>,
        max_depth: u32,
        max_nodes: usize,
        scope: Option<Scope>,
        deadline: Instant,
    ) -> Result<Record, AutomationError> {
        self.capture_scoped_with_window(selector, max_depth, max_nodes, scope, deadline, None)
    }

    fn capture_scoped_with_window(
        &self,
        selector: &Map<String, Value>,
        max_depth: u32,
        max_nodes: usize,
        scope: Option<Scope>,
        deadline: Instant,
        pinned: Option<&WindowAnchor>,
    ) -> Result<Record, AutomationError> {
        let raw = match scope.as_ref() {
            Some(scope) => {
                self.backend
                    .capture_scope(selector, &scope.root, max_depth, max_nodes, deadline)?
            }
            None => self
                .backend
                .capture(selector, max_depth, max_nodes, deadline)?,
        };
        self.record_capture(raw, selector, max_depth, max_nodes, scope, deadline, pinned)
    }

    #[allow(clippy::too_many_arguments)]
    fn record_capture(
        &self,
        mut raw: BackendSnapshot,
        selector: &Map<String, Value>,
        max_depth: u32,
        max_nodes: usize,
        scope: Option<Scope>,
        deadline: Instant,
        pinned: Option<&WindowAnchor>,
    ) -> Result<Record, AutomationError> {
        if raw.nodes.len() > max_nodes {
            return Err(driver_error(
                "DRIVER.ACTION_FAILED",
                "backend exceeded the requested node limit",
            ));
        }
        let mut eligible = if raw.truncated {
            BTreeMap::new()
        } else {
            self.backend.observed_combos(&raw, deadline)?
        };
        let mut combos = BTreeMap::new();
        let mut observed_windows = match pinned {
            None => self.backend.observe_x11_windows(&mut raw, deadline),
            // The running helper rechecks the pinned XID and geometry before
            // every event. Here the fresh AX tree must still contain the same
            // native top-level accessible at that geometry.
            Some(window) => raw
                .nodes
                .iter()
                .enumerate()
                .filter(|(_, node)| {
                    node.native == window.native && node.bounds == Some(window.bounds)
                })
                .filter_map(|(index, _)| window.x11.clone().map(|proof| (index, proof)))
                .collect(),
        };
        let mut state = self
            .state
            .lock()
            .map_err(|_| driver_error("DRIVER.ACTION_FAILED", "driver state is unavailable"))?;
        state.revision += 1;
        let revision = state.revision;
        let snapshot_id = format!("{}:{revision}", self.generation);
        let mut nodes = Vec::with_capacity(raw.nodes.len());
        let mut handles = BTreeMap::new();
        let mut x11_windows = BTreeMap::new();
        let mut fingerprints = BTreeMap::new();
        let mut complete_text = BTreeSet::new();
        let mut gtk3_multiline = BTreeSet::new();
        let mut members = BTreeSet::new();
        let mut structural_members = BTreeSet::new();
        for (index, item) in raw.nodes.into_iter().enumerate() {
            remaining(deadline, false)?;
            let parent_id = item
                .parent_index
                .map(|parent| {
                    if parent >= index {
                        Err(driver_error(
                            "DRIVER.ACTION_FAILED",
                            "backend returned an invalid parent relationship",
                        ))
                    } else {
                        Ok(format!("n{parent}"))
                    }
                })
                .transpose()?;
            let node_id = format!("n{index}");
            if let Some(binding) = observed_windows.remove(&index) {
                x11_windows.insert(node_id.clone(), binding);
            }
            let in_scope = scope.as_ref().is_none_or(|scope| item.native == scope.root)
                || parent_id
                    .as_ref()
                    .is_some_and(|parent| structural_members.contains(parent));
            if in_scope {
                structural_members.insert(node_id.clone());
            }
            // A recovered focus parent is context: its unenumerated siblings
            // were not captured. Its verified editor child may still be used.
            let member = in_scope && item.provenance.get("focus_context") != Some(&json!(true));
            if member {
                members.insert(node_id.clone());
            }
            let role = normalize_role(&item.role);
            let mut states = Map::new();
            for name in STATE_NAMES {
                states.insert(
                    (*name).into(),
                    item.states
                        .get(*name)
                        .copied()
                        .flatten()
                        .map(Value::Bool)
                        .unwrap_or(Value::Null),
                );
            }
            let mut provenance = item.provenance;
            provenance.insert("backend".into(), json!(self.backend.name()));
            if !member {
                provenance.insert("scope_context".into(), json!(true));
            }
            let protected = states.get("protected") == Some(&Value::Bool(true))
                || provenance.get("value_redacted") == Some(&Value::Bool(true))
                || matches!(role.as_str(), "password_text" | "password");
            if protected {
                states.insert("protected".into(), Value::Bool(true));
                provenance.insert("value_redacted".into(), Value::Bool(true));
            }
            let combo = eligible
                .remove(&index)
                .filter(|combo| member && !protected && combo.target == item.native);
            if member && !protected && item.states.get("gtk3_multiline") == Some(&Some(true)) {
                gtk3_multiline.insert(node_id.clone());
            }
            if provenance.remove("complete_text") == Some(Value::Bool(true))
                && !protected
                && member
                && item.actions.iter().any(|action| action == "set_text")
                && ["enabled", "sensitive", "editable"]
                    .iter()
                    .all(|key| states[*key] == true)
                && item
                    .value
                    .as_ref()
                    .is_some_and(|text| text.chars().count() <= MAX_FIELD_CHARS)
            {
                complete_text.insert(node_id.clone());
            }
            let actions = item
                .actions
                .into_iter()
                .filter(|action| member && action != "select")
                .chain(combo.as_ref().map(|_| "select".to_string()))
                .filter(|action| WRITE_ACTIONS.contains(&action.as_str()))
                .filter(|action| {
                    !protected
                        || !matches!(
                            action.as_str(),
                            "pointer_click"
                                | "check"
                                | "pointer_gesture"
                                | "drag"
                                | "key_chord"
                                | "set_text"
                                | "type_text"
                                | "paste"
                        )
                })
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>();
            let mut node = json!({
                "node_id": node_id,
                "parent_id": parent_id,
                "role": role,
                "name": bounded_string(item.name),
                "description": bounded_string(item.description),
                "value": if protected { Value::Null } else { bounded_string(item.value) },
                "attributes": item.attributes,
                "states": states,
                "bounds": item.bounds.map(Bounds::to_json),
                "actions": actions,
                "provenance": provenance,
            });
            if let Some(combo) = combo {
                combo.publish(&mut node);
                combos.insert(node_id.clone(), combo);
            }
            handles.insert(node_id.clone(), item.native);
            fingerprints.insert(node_id, fingerprint(&node));
            nodes.push(node);
        }
        let mut public = json!({
            "snapshot_id": snapshot_id,
            "revision": revision,
            "session": self.backend.session_info(),
            "backend": self.backend.name(),
            "application": raw.application,
            "nodes": nodes,
            "truncated": raw.truncated,
            "truncation_reasons": raw.truncation_reasons,
        });
        public["metadata"] = json!({"input_helper": public["session"]["input_helper"]});
        if let Some(scope) = &scope {
            if ["bus_name", "object_path", "process_id"]
                .iter()
                .any(|key| public["application"][key] != scope.application[key])
            {
                return Err(stale("scoped application identity changed"));
            }
            let roots = handles
                .iter()
                .filter(|(_, native)| *native == &scope.root)
                .collect::<Vec<_>>();
            if roots.is_empty()
                || roots
                    .iter()
                    .any(|(id, _)| fingerprints.get(*id) != Some(&scope.fingerprint))
            {
                return Err(stale("scope root is absent or its identity changed"));
            }
            public["scope_id"] = json!(scope.id);
            public["scope_revision"] = json!(revision);
        }
        let record = Record {
            public,
            handles,
            combos,
            x11_windows,
            fingerprints,
            complete_text,
            gtk3_multiline,
            members,
            application_selector: selector.clone(),
            max_depth,
            max_nodes,
            scope,
            valid: true,
            created: Instant::now(),
        };
        state.publish(record.clone(), self.retain_resources);
        Ok(record)
    }

    fn current_record(
        &self,
        snapshot_id: &Value,
        revision: &Value,
    ) -> Result<Record, AutomationError> {
        let snapshot_id = required_string(snapshot_id, "snapshot_id")?;
        let revision = revision
            .as_u64()
            .filter(|value| *value > 0)
            .ok_or_else(|| invalid("revision must be a positive integer"))?;
        let state = self
            .state
            .lock()
            .map_err(|_| driver_error("DRIVER.ACTION_FAILED", "driver state is unavailable"))?;
        let record = if self.retain_resources {
            state.retained_record(snapshot_id, revision)
        } else {
            state.current.as_ref()
        }
        .ok_or_else(|| stale("snapshot is not the current driver version"))?;
        if !record.valid
            || record.public["snapshot_id"] != snapshot_id
            || record.public["revision"] != revision
        {
            return Err(stale("snapshot is not the current driver version"));
        }
        Ok(record.clone())
    }

    fn find(&self, args: &Map<String, Value>, deadline: Instant) -> Result<Value, AutomationError> {
        only_keys(args, &["snapshot_id", "revision", "locator"])?;
        let record = self.current_record(
            args.get("snapshot_id").unwrap_or(&Value::Null),
            args.get("revision").unwrap_or(&Value::Null),
        )?;
        if record.public["truncated"] == true {
            return Err(driver_error(
                "DRIVER.SNAPSHOT_TRUNCATED",
                "a truncated snapshot cannot prove a unique match",
            ));
        }
        let locator = parse_locator(args.get("locator"))?;
        let node = resolve(&record, &locator, deadline)?;
        let node_id = node["node_id"].as_str().expect("normalized node id");
        Ok(json!({"target": target(&record, node_id), "node": node}))
    }

    fn observed_record(&self, args: &Map<String, Value>) -> Result<Record, AutomationError> {
        let target_value = args
            .get("target")
            .ok_or_else(|| invalid("target is required"))?;
        let target_object = target_value
            .as_object()
            .ok_or_else(|| invalid("target must be an object"))?;
        only_keys(target_object, &["snapshot_id", "revision", "node_id"])?;
        self.current_record(
            target_object.get("snapshot_id").unwrap_or(&Value::Null),
            target_object.get("revision").unwrap_or(&Value::Null),
        )
    }

    fn revalidate_target(
        args: &Map<String, Value>,
        record: &Record,
        fresh: &Record,
        deadline: Instant,
    ) -> Result<(String, Value, NativeRef), AutomationError> {
        let target_object = args
            .get("target")
            .and_then(Value::as_object)
            .ok_or_else(|| invalid("target must be an object"))?;
        only_keys(target_object, &["snapshot_id", "revision", "node_id"])?;
        if target_object.get("snapshot_id") != record.public.get("snapshot_id")
            || target_object.get("revision") != record.public.get("revision")
        {
            return Err(stale("target does not belong to the observed snapshot"));
        }
        if record.public["truncated"] == true {
            return Err(driver_error(
                "DRIVER.SNAPSHOT_TRUNCATED",
                "a truncated snapshot cannot be used for an action",
            ));
        }
        let node_id = required_string(
            target_object.get("node_id").unwrap_or(&Value::Null),
            "target.node_id",
        )?
        .to_string();
        let locator = parse_locator(args.get("locator"))?;
        let expected = resolve(record, &locator, deadline)?;
        let expected_containers = resolve_within(record, &locator, deadline)?;
        let expected_id = expected["node_id"].as_str().expect("normalized node id");
        if !record.members.contains(&node_id)
            || !record.handles.contains_key(&node_id)
            || record.handles.get(expected_id) != record.handles.get(&node_id)
            || record.fingerprints.get(expected_id) != record.fingerprints.get(&node_id)
        {
            return Err(stale("target does not match the snapshot locator result"));
        }
        let expected_fingerprint = record.fingerprints[&node_id].clone();
        if fresh.public["truncated"] == true {
            return Err(driver_error(
                "DRIVER.SNAPSHOT_TRUNCATED",
                "fresh action snapshot is truncated",
            ));
        }
        let resolved = resolve(fresh, &locator, deadline).map_err(|error| {
            if matches!(error.code.as_str(), "DRIVER.NOT_FOUND" | "DRIVER.AMBIGUOUS") {
                stale("locator no longer resolves to its original unique target").with_cause(error)
            } else {
                error
            }
        })?;
        let fresh_containers = resolve_within(fresh, &locator, deadline).map_err(|error| {
            if matches!(error.code.as_str(), "DRIVER.NOT_FOUND" | "DRIVER.AMBIGUOUS") {
                stale("the container named by within no longer resolves uniquely").with_cause(error)
            } else {
                error
            }
        })?;
        if expected_containers.len() != fresh_containers.len() {
            return Err(stale("the containers named by within changed"));
        }
        for (before, after) in expected_containers.iter().zip(&fresh_containers) {
            let before_id = before["node_id"].as_str().expect("normalized node id");
            let after_id = after["node_id"].as_str().expect("normalized node id");
            if record.handles.get(before_id) != fresh.handles.get(after_id)
                || record.fingerprints.get(before_id) != fresh.fingerprints.get(after_id)
            {
                return Err(stale(
                    "the container named by within resolved to a different native target",
                ));
            }
        }
        let fresh_id = resolved["node_id"]
            .as_str()
            .expect("normalized node id")
            .to_string();
        let previous_native = &record.handles[&node_id];
        let fresh_native = fresh.handles[&fresh_id].clone();
        if previous_native != &fresh_native || fresh.fingerprints[&fresh_id] != expected_fingerprint
        {
            return Err(stale(
                "locator resolved to a different native or semantic target",
            ));
        }
        if resolved["provenance"]["wayland_input_window"].is_string()
            && input_window(record, &node_id).map(|w| w.native)
                != input_window(fresh, &fresh_id).map(|w| w.native)
        {
            return Err(stale("target moved to another Wayland window"));
        }
        Ok((fresh_id, resolved, fresh_native))
    }

    fn fresh_target(
        &self,
        args: &Map<String, Value>,
        deadline: Instant,
        action: &str,
        pin_x11_window: bool,
    ) -> Result<(Record, String, Value, NativeRef), AutomationError> {
        let record = self.observed_record(args)?;
        // Reject invalid observed references before asking the backend for a
        // fresh tree. Both checks use the same identity/fingerprint rules.
        let (observed_id, observed, _) = Self::revalidate_target(args, &record, &record, deadline)?;
        if action == "select" {
            record
                .combos
                .get(&observed_id)
                .ok_or_else(selection::unavailable)?
                .index(args["option"].as_str().expect("validated option"))
                .map_err(|error| error.with_detail("layer", json!("option")))?;
        }
        if action == "check" && checkbox_target(&observed).is_none() {
            return Err(driver_error(
                "DRIVER.ACTION_UNSUPPORTED",
                "check requires an observed checkbox with a known state",
            ));
        }
        let fresh = self.capture_scoped(
            &record.application_selector,
            record.max_depth,
            record.max_nodes,
            record.scope.clone(),
            deadline,
        )?;
        let (fresh_id, resolved, native) =
            Self::revalidate_target(args, &record, &fresh, deadline)?;
        if pin_x11_window {
            revalidate_x11_window(&record, &observed_id, &fresh, &fresh_id)?;
        }
        // On a Chromium checkbox the default action can reverse while the
        // object, role and locator all remain identical.
        if action == "invoke" {
            let before = observed["provenance"]["native_invoke_name"].as_str();
            let after = resolved["provenance"]["native_invoke_name"].as_str();
            let role_specific = |name| matches!(name, Some("jump" | "check" | "uncheck"));
            if before != after && (role_specific(before) || role_specific(after)) {
                return Err(stale(
                    "the observed native activation changed before dispatch",
                ));
            }
        }
        if action == "select" && record.combos.get(&observed_id) != fresh.combos.get(&fresh_id) {
            return Err(stale(
                "combo, options or selection changed after observation",
            ));
        }
        if action == "set_text" && args.get("require_unchanged") == Some(&Value::Bool(true)) {
            // Duplicate tree paths may resolve to one native object. Compare
            // the exact node the caller observed, not the first alias found.
            let id = args["target"]["node_id"]
                .as_str()
                .expect("validated node id");
            let initial = record.public["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|node| node["node_id"] == id)
                .and_then(|node| node["value"].as_str());
            if !record.complete_text.contains(id)
                || !fresh.complete_text.contains(&fresh_id)
                || initial.is_none()
                || initial != resolved["value"].as_str()
            {
                return Err(fill_conflict());
            }
        } else if action == "set_text"
            && args["target"]["node_id"]
                .as_str()
                .is_some_and(|id| record.gtk3_multiline.contains(id))
            && !fresh.gtk3_multiline.contains(&fresh_id)
        {
            // Losing the state set must not drop a known editor's dispatch guard.
            return Err(multiline_unavailable());
        }
        // A change even *to* the requested state makes the observation stale.
        // Only the original, still-current state can authorize a no-op or write.
        if action == "check" && checkbox_target(&observed) != checkbox_target(&resolved) {
            return Err(stale("checkbox state or action changed after observation"));
        }
        Ok((fresh, fresh_id, resolved, native))
    }

    fn secret_input(
        &self,
        args: &Map<String, Value>,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        only_keys(args, &["target", "locator", "text"])?;
        let text = secret_text(args.get("text"))?;
        let observed = self.observed_record(args)?;
        let (_, observed_node, _) = Self::revalidate_target(args, &observed, &observed, deadline)?;
        check_secret_target(&observed_node)?;
        let (fresh, fresh_id, node, native) =
            self.fresh_target(args, deadline, "secret_input", false)?;
        check_secret_target(&node)?;
        remaining(deadline, false)?;
        let result = self.backend.secret_input(&native, text, deadline);
        // The secret endpoint never exposes arbitrary native output, including
        // errors, values, lengths or an echoed request from a broken toolkit.
        if let Ok(mut state) = self.state.lock() {
            if let Some(record) = state.current.as_mut() {
                record.valid = false;
            }
        }
        result?;
        remaining(deadline, true)?;
        Ok(json!({
            "ok": true, "action": "secret_input", "resolved": target(&fresh, &fresh_id),
            "backend_result": {"submitted": true, "redacted": true},
        }))
    }

    fn write(
        &self,
        action: &str,
        args: &Map<String, Value>,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        let mut allowed = vec!["target", "locator"];
        if matches!(action, "set_text" | "type_text" | "paste") {
            allowed.push("text");
        }
        match action {
            "check" => allowed.push("checked"),
            "select" => allowed.push("option"),
            "set_text" => {
                allowed.push("require_unchanged");
                if args
                    .get("require_unchanged")
                    .is_some_and(|value| !value.is_boolean())
                {
                    return Err(invalid("require_unchanged must be boolean"));
                }
            }
            "type_text" => allowed.extend(["mode", "input_timing"]),
            "pointer_click" => allowed.extend(["button", "position"]),
            "pointer_gesture" => allowed.extend([
                "button",
                "count",
                "fraction",
                "scroll",
                "hover_ms",
                "modifiers",
                "hold_ms",
                "input_timing",
            ]),
            "drag" => allowed.extend([
                "to",
                "to_locator",
                "button",
                "fraction",
                "to_fraction",
                "modifiers",
                "hold_ms",
                "path",
                "input_timing",
            ]),
            "key_chord" => allowed.extend(["keys", "hold_ms"]),
            _ => {}
        }
        only_keys(args, &allowed)?;
        if action == "select"
            && !args
                .get("option")
                .and_then(Value::as_str)
                .is_some_and(selection::valid_label)
        {
            return Err(invalid("select requires a nonblank option label up to 1024 characters without control characters"));
        }
        let checked = args.get("checked").and_then(Value::as_bool);
        if action == "check" && checked.is_none() {
            return Err(invalid("check requires a boolean checked"));
        }
        let (type_timing, timing) = match action {
            "type_text" => (
                args.get("input_timing")
                    .map(|value| {
                        serde_json::from_value::<InputTiming>(value.clone())
                            .map_err(|error| invalid(error.to_string()))
                    })
                    .transpose()?,
                None,
            ),
            "pointer_gesture" => (
                None,
                args.get("input_timing")
                    .map(TimedClickOptions::parse)
                    .transpose()?,
            ),
            _ => (None, None),
        };
        let drag_timing = if action == "drag" {
            args.get("input_timing")
                .map(TimedDragOptions::parse)
                .transpose()?
        } else {
            None
        };
        let type_keys = if action == "type_text" {
            match args.get("mode") {
                None | Some(Value::Null) => false,
                Some(Value::String(mode)) if mode == "unicode" => false,
                Some(Value::String(mode)) if mode == "keys" => true,
                _ => return Err(invalid("type_text mode must be unicode or keys")),
            }
        } else {
            false
        };
        if let Some(timing) = type_timing {
            timing
                .validate_text(type_keys, ordinary_text(args.get("text"))?)
                .map_err(invalid)?;
            if matches!(timing, InputTiming::Timed { .. }) {
                self.backend.check_timed_typing_support(
                    matches!(
                        timing,
                        InputTiming::Timed {
                            typo_correction: Some(true),
                            ..
                        }
                    ),
                    deadline,
                )?;
            }
        }
        let path = if action == "drag" {
            parse_drag_path(args)?
        } else {
            Vec::new()
        };
        let gesture = if action == "pointer_gesture" {
            Some(parse_gesture(args)?)
        } else {
            None
        };
        let modifiers = parse_modifiers(args.get("modifiers"))?;
        let hold_ms = parse_hold_ms(args.get("hold_ms"))?;
        if timing.is_some() {
            match gesture {
                Some(Gesture::Click {
                    button: 1,
                    count: 1,
                }) if modifiers.is_empty() => {
                    self.backend.check_timed_click_support(deadline)?;
                }
                Some(Gesture::Wheel { .. }) => self.backend.check_timed_scroll_support(deadline)?,
                _ => {
                    return Err(invalid(
                        "input_timing requires a single unmodified left click or scroll",
                    ))
                }
            }
        }
        if drag_timing.is_some() {
            if !path.is_empty() {
                return Err(invalid("input_timing cannot be combined with drag.path"));
            }
            if !matches!(
                args.get("button").and_then(Value::as_str),
                None | Some("left")
            ) || !modifiers.is_empty()
            {
                return Err(invalid("input_timing requires an unmodified left drag"));
            }
            self.backend.check_timed_drag_support(deadline)?;
        }
        if hold_ms.is_some()
            && gesture.is_some_and(|gesture| !matches!(gesture, Gesture::Click { count: 1, .. }))
        {
            return Err(invalid(
                "hold_ms supports a single click, key chord or drag",
            ));
        }
        if !modifiers.is_empty()
            && matches!(gesture, Some(Gesture::Wheel { .. } | Gesture::Hover { .. }))
        {
            return Err(invalid("modifiers are supported only for clicks and drags"));
        }
        if action == "pointer_click"
            && (args.get("button").is_some_and(|value| value != "left")
                || args.get("position").is_some_and(|value| value != "center"))
        {
            return Err(invalid("pointer_click supports only left/center"));
        }
        // Refresh once for a drag. Refreshing the source already replaces the
        // current snapshot; refreshing its destination separately would reject
        // every valid destination as stale and could mix two different trees.
        let drag_observation = if action == "drag" {
            Some(self.observed_record(args)?)
        } else {
            None
        };
        let pin_x11_window = matches!(action, "type_text" | "key_chord" | "paste" | "drag")
            || WINDOW_ACTIONS.contains(&action)
            || !modifiers.is_empty()
            || timing.is_some();
        let (fresh, fresh_id, node, native) =
            self.fresh_target(args, deadline, action, pin_x11_window)?;
        let available = node["actions"].as_array().expect("normalized action array");
        if !available.iter().any(|value| value == action) {
            self.backend.check_action_support(action, deadline)?;
            return Err(driver_error(
                "DRIVER.ACTION_UNSUPPORTED",
                format!("target does not support native {action}"),
            ));
        }
        let states = node["states"].as_object().expect("normalized states");
        if let (Some(gesture), Some(modes)) = (
            gesture,
            node["provenance"]["wayland_pointer_modes"].as_array(),
        ) {
            let mode = match gesture {
                Gesture::Wheel { .. } => "wheel",
                Gesture::Click { .. } => "click",
                Gesture::Hover { .. } => "hover",
            };
            if !modes.iter().any(|value| value == mode) {
                return Err(driver_error(
                    "DRIVER.ACTION_UNSUPPORTED",
                    "Wayland target does not offer the requested pointer gesture",
                ));
            }
        }
        if node["provenance"]["value_redacted"] == true
            || states.get("protected") == Some(&Value::Bool(true))
        {
            return Err(driver_error(
                "DRIVER.PROTECTED_ELEMENT",
                format!("protected element forbids {action}"),
            ));
        }
        if action == "toggle" && !states.get("checked").is_some_and(Value::is_boolean) {
            return Err(driver_error(
                "DRIVER.ACTION_UNSUPPORTED",
                "target has no observable checked state",
            ));
        }
        if matches!(action, "expand" | "collapse") {
            let expanded = states.get("expanded").and_then(Value::as_bool);
            if states.get("expandable") != Some(&Value::Bool(true)) || expanded.is_none() {
                return Err(driver_error(
                    "DRIVER.ACTION_UNSUPPORTED",
                    "target has no verifiable expanded state",
                ));
            }
            let desired = action == "expand";
            if expanded == Some(desired) {
                return Ok(json!({
                    "ok": true, "action": action, "resolved": target(&fresh, &fresh_id),
                    "backend_result": {"native_interface": "Action.do_action", "dispatched": false, "no_op": true, "observed_state": {"expanded": desired}}
                }));
            }
        }
        // The destination of a drag is re-verified exactly like the source.
        let mut qt_drop = None;
        let mut destination_window = None;
        let mut destination_id = None;
        let destination = if action == "drag" {
            let mut to_args = Map::new();
            to_args.insert(
                "target".into(),
                args.get("to").cloned().unwrap_or(Value::Null),
            );
            to_args.insert(
                "locator".into(),
                args.get("to_locator").cloned().unwrap_or(Value::Null),
            );
            let observed = drag_observation.as_ref().expect("captured for drag");
            let (observed_to_id, _, _) =
                Self::revalidate_target(&to_args, observed, observed, deadline)?;
            let (to_id, to_node, to_native) =
                Self::revalidate_target(&to_args, observed, &fresh, deadline)?;
            revalidate_x11_window(observed, &observed_to_id, &fresh, &to_id)?;
            destination_window = input_window(&fresh, &to_id);
            destination_id = Some(to_id.clone());
            if node["provenance"]["wayland_input_window"].is_string() {
                if !path.is_empty() || hold_ms.is_some() {
                    return Err(driver_error(
                        "DRIVER.ACTION_UNSUPPORTED",
                        "Wayland widget drag does not support waypoints or hold",
                    ));
                }
                if to_native != native {
                    let text_copy = node["provenance"]["qt_text_drag_source"] == true
                        && to_node["provenance"]["qt_text_drop_target"] == true;
                    let item_copy = node["provenance"]["qt_model_item_drag_source"] == true
                        && to_node["provenance"]["qt_model_item_drop_target"] == true;
                    if !(text_copy || item_copy)
                        || to_node["states"]["protected"] != false
                        || to_node["provenance"]["value_redacted"] != false
                        || native.bus_name != to_native.bus_name
                    {
                        return Err(driver_error(
                            "DRIVER.ACTION_UNSUPPORTED",
                            "both Qt copy drop endpoints must be proven",
                        ));
                    }
                    let top = input_window(&fresh, &to_id)
                        .ok_or_else(|| stale("missing destination window"))?;
                    qt_drop = Some((to_native, top, process_id(&to_node, &fresh)?, item_copy));
                }
            }
            let to_point = point_in(
                parse_bounds(to_node.get("bounds"))?,
                parse_fraction(args.get("to_fraction"))?,
            )?;
            self.validate_point(&fresh, &to_id, to_point, deadline)?;
            Some(to_point)
        } else {
            None
        };
        let pointer = if matches!(action, "pointer_gesture" | "drag") {
            let point = point_in(
                parse_bounds(node.get("bounds"))?,
                parse_fraction(args.get("fraction"))?,
            )?;
            self.validate_point(&fresh, &fresh_id, point, deadline)?;
            Some(point)
        } else {
            None
        };
        let keys = if action == "key_chord" {
            Some(parse_keys(args.get("keys"))?)
        } else {
            None
        };
        remaining(deadline, false)?;
        let window = input_window(&fresh, &fresh_id);
        let path_plan = if path.is_empty() {
            None
        } else {
            let bounds = parse_bounds(node.get("bounds"))?;
            let mut points = vec![pointer.expect("drag source")];
            for fraction in path {
                let point = point_in(bounds, Some(fraction))?;
                self.validate_point(&fresh, &fresh_id, point, deadline)?;
                points.push(point);
            }
            points.push(destination.expect("drag destination"));
            let original = drag_observation.clone().expect("drag observation");
            let original_args = args.clone();
            let expected_window = window.clone();
            // A late, read-only capture must not publish a new current snapshot
            // after the action returned or another observation was admitted.
            let validator = self.private_validator();
            let validation_points = points.clone();
            let validate: DragPathValidation = Arc::new(move |index| {
                remaining(deadline, false)?;
                let now = validator.capture_scoped(
                    &original.application_selector,
                    original.max_depth,
                    original.max_nodes,
                    original.scope.clone(),
                    deadline,
                )?;
                let (id, node, _) =
                    Self::revalidate_target(&original_args, &original, &now, deadline)?;
                if parse_bounds(node.get("bounds"))? != bounds
                    || node["states"]["protected"] == true
                    || node["states"]["enabled"] == false
                    || node["states"]["sensitive"] == false
                    || !node["actions"]
                        .as_array()
                        .is_some_and(|actions| actions.iter().any(|a| a == "drag"))
                {
                    return Err(stale("drag surface geometry or input state changed"));
                }
                let current_window = input_window(&now, &id);
                if expected_window != current_window {
                    return Err(stale("drag window identity or geometry changed"));
                }
                let checked = if index == 0 {
                    validation_points.as_slice()
                } else if index < validation_points.len() {
                    &validation_points[index - 1..=index]
                } else if index == validation_points.len() {
                    &validation_points[index - 1..]
                } else {
                    return Err(invalid("unexpected drag validation segment"));
                };
                // A narrow action scope may omit a covering sibling widget.
                // Read the containing window solely to disprove occlusion; it
                // never replaces the action's authorized membership or state.
                let expanded = validator.path_occlusion_record(&now, &id, deadline)?;
                let (visibility, visibility_id) = expanded
                    .as_ref()
                    .map(|(record, id)| (record, id.as_str()))
                    .unwrap_or((&now, id.as_str()));
                // After the press the toolkit's feedback icon can cover the
                // path; the X11 helper has proven top-level stacking for those
                // segments, so AT-SPI only checks inside the bound window. The
                // index-0 preflight keeps the whole-tree check.
                let hit_window = if index >= 1 {
                    expected_window.as_ref().map(|window| &window.native)
                } else {
                    None
                };
                for point in checked {
                    validator.validate_path_point(
                        visibility,
                        visibility_id,
                        *point,
                        hit_window,
                        deadline,
                    )?;
                }
                remaining(deadline, false)?;
                Ok(())
            });
            Some((points, validate))
        };
        if action == "set_text" && args.get("require_unchanged") == Some(&Value::Bool(true)) {
            self.backend.verify_fill(
                &native,
                node["value"].as_str().ok_or_else(fill_conflict)?,
                node["provenance"]["toolkit_name"]
                    .as_str()
                    .ok_or_else(fill_conflict)?,
                deadline,
            )?;
            remaining(deadline, false)?;
        } else if action == "set_text" && fresh.gtk3_multiline.contains(&fresh_id) {
            // The editor may have become read-only while scanning later nodes.
            // Background fills already perform the stronger verification above.
            remaining(deadline, false)?;
            if !self.backend.gtk3_multiline_writable(&native) {
                return Err(multiline_unavailable());
            }
            remaining(deadline, false)?;
        }
        let mut dispatched = false;
        let gtk_pointer = node["provenance"]["coordinate_space"] == "gtk_window_logical";
        let click = |point| {
            let process = process_id(&node, &fresh)?;
            if gtk_pointer {
                self.backend
                    .gtk3_click(&native, window.as_ref(), point, process, deadline)
            } else {
                self.backend.pointer_click_in_window(
                    &native,
                    window.as_ref(),
                    point,
                    process,
                    deadline,
                )
            }
        };
        let result = (|| {
            // Timed actions report the helper's actual dispatch boundary.
            // Their planning and deadline checks can still refuse all input.
            dispatched = timing.is_none() && drag_timing.is_none();
            match action {
                "focus" => self.backend.focus(&native, window.as_ref(), deadline),
                "select" => {
                    dispatched = false;
                    let combo = fresh
                        .combos
                        .get(&fresh_id)
                        .ok_or_else(selection::unavailable)?;
                    let index = combo.index(args["option"].as_str().expect("validated option"))?;
                    self.backend.select_option(combo, index, deadline)
                }
                "check" => {
                    // This backend distinguishes failures before DoAction from
                    // an unconfirmed result after it, including for a no-op.
                    dispatched = false;
                    let (verb, observed) = checkbox_target(&node).expect("revalidated checkbox");
                    self.backend.set_checked(
                        &native,
                        verb,
                        observed,
                        checked.expect("parsed checked"),
                        deadline,
                    )
                }
                "invoke" => match node["provenance"]["native_invoke_name"].as_str() {
                    Some(name) => self.backend.invoke_named(&native, name, deadline),
                    None => self.backend.invoke(&native, deadline),
                },
                "set_text" => {
                    let text = bounded_text(args.get("text"), false)?;
                    self.backend.set_text(&native, text, deadline)
                }
                "type_text" => {
                    let text = ordinary_text(args.get("text"))?;
                    let process = process_id(&node, &fresh)?;
                    let interval = match type_timing {
                        None => None,
                        Some(InputTiming::Fixed { interval_ms }) => {
                            Some(Duration::from_millis(interval_ms.into()))
                        }
                        Some(InputTiming::Timed {
                            seed,
                            speed,
                            typo_correction,
                        }) => {
                            return self.backend.type_text_timed(TimedTextRequest {
                                target: &native,
                                window: window.as_ref(),
                                text,
                                keys: type_keys,
                                process_id: process,
                                deadline,
                                seed,
                                speed: speed.unwrap_or(1.0),
                                typo_correction: typo_correction.unwrap_or(false),
                            });
                        }
                    };
                    if type_keys {
                        self.backend.type_text_keys(
                            &native,
                            window.as_ref(),
                            text,
                            process,
                            deadline,
                            interval,
                        )
                    } else {
                        self.backend.type_text(
                            &native,
                            window.as_ref(),
                            text,
                            process,
                            deadline,
                            interval,
                        )
                    }
                }
                "pointer_click" => {
                    let bounds = parse_bounds(node.get("bounds"))?;
                    if bounds.width <= 0 || bounds.height <= 0 {
                        return Err(driver_error(
                            "DRIVER.ACTION_UNSUPPORTED",
                            "target has no positive-area bounds",
                        ));
                    }
                    let point = (
                        bounds
                            .x
                            .checked_add(bounds.width / 2)
                            .ok_or_else(|| invalid("center overflow"))?,
                        bounds
                            .y
                            .checked_add(bounds.height / 2)
                            .ok_or_else(|| invalid("center overflow"))?,
                    );
                    self.validate_point(&fresh, &fresh_id, point, deadline)?;
                    click(point)
                }
                "pointer_gesture" if let Some(timing) = timing => {
                    let observed = timed_click::ObservedClick {
                        args,
                        fresh: &fresh,
                        id: &fresh_id,
                        node: &node,
                        target: &native,
                        window: window.as_ref(),
                        point: pointer.expect("timed click landing"),
                        hold_ms,
                        timing,
                        deadline,
                    };
                    if let Some(Gesture::Wheel { button, notches }) = gesture {
                        self.dispatch_timed_scroll(observed, button, notches)
                    } else {
                        self.dispatch_timed_click(observed)
                    }
                }
                "pointer_gesture"
                    if gtk_pointer && matches!(gesture, Some(Gesture::Click { .. })) =>
                {
                    if gesture
                        != Some(Gesture::Click {
                            button: 1,
                            count: 1,
                        })
                        || !modifiers.is_empty()
                        || hold_ms.is_some()
                    {
                        return Err(driver_error("DRIVER.ACTION_UNSUPPORTED", "GTK widget click requires a single unmodified left click without a hold"));
                    }
                    click(pointer.expect("computed GTK click point"))
                }
                "pointer_gesture" => {
                    let process = process_id(&node, &fresh)?;
                    self.backend.pointer_gesture_modified(
                        &native,
                        window.as_ref(),
                        pointer.expect("computed above"),
                        gesture.expect("parsed above"),
                        &modifiers,
                        hold_ms,
                        process,
                        deadline,
                    )
                }
                "drag" => {
                    let process = process_id(&node, &fresh)?;
                    let button = match args.get("button").and_then(Value::as_str) {
                        None | Some("left") => 1,
                        Some("middle") => 2,
                        Some("right") => 3,
                        Some(_) => {
                            return Err(invalid("drag.button must be left, middle or right"));
                        }
                    };
                    if let Some(timing) = drag_timing {
                        let destination_id = destination_id
                            .clone()
                            .ok_or_else(|| stale("missing drag destination"))?;
                        return self.dispatch_timed_drag(timed_drag::ObservedDrag {
                            args,
                            fresh: &fresh,
                            id: &fresh_id,
                            node: &node,
                            target: &native,
                            window: window.as_ref(),
                            destination_window: destination_window.as_ref(),
                            destination_id: &destination_id,
                            source: pointer.expect("drag source"),
                            destination: destination.expect("drag destination"),
                            hold_ms,
                            timing,
                            deadline,
                        });
                    }
                    if let Some((points, validate)) = path_plan {
                        return self.backend.drag_path(
                            DragPathRequest {
                                target: &native,
                                window: window.as_ref(),
                                points: &points,
                                button,
                                modifiers: &modifiers,
                                hold_ms,
                                process_id: process,
                                deadline,
                            },
                            validate,
                        );
                    }
                    if let Some((
                        destination_native,
                        destination_window,
                        destination_pid,
                        item_copy,
                    )) = qt_drop
                    {
                        let request = DragBetweenRequest {
                            source: DragBetweenEndpoint {
                                target: &native,
                                window: window
                                    .as_ref()
                                    .ok_or_else(|| stale("missing source window"))?,
                                point: pointer.expect("drag source"),
                                process_id: process,
                            },
                            destination: DragBetweenEndpoint {
                                target: &destination_native,
                                window: &destination_window,
                                point: destination.expect("drag destination"),
                                process_id: destination_pid,
                            },
                            button,
                            modifiers: &modifiers,
                            hold_ms,
                            deadline,
                        };
                        return if item_copy {
                            self.backend.qt_model_item_drop(request)
                        } else {
                            self.backend.qt_text_drop(request)
                        };
                    }
                    self.backend.drag_modified(
                        &native,
                        window.as_ref(),
                        destination_window.as_ref(),
                        pointer.expect("computed above"),
                        destination.expect("computed above"),
                        button,
                        &modifiers,
                        hold_ms,
                        process,
                        deadline,
                    )
                }
                "key_chord" => {
                    let process = process_id(&node, &fresh)?;
                    self.backend.key_chord(
                        &native,
                        window.as_ref(),
                        keys.as_deref().expect("parsed above"),
                        hold_ms,
                        process,
                        deadline,
                    )
                }
                "paste" => {
                    let text = paste_text(args.get("text"))?;
                    let process = process_id(&node, &fresh)?;
                    self.backend
                        .paste(&native, window.as_ref(), text, process, deadline)
                }
                window_action if WINDOW_ACTIONS.contains(&window_action) => {
                    let process = process_id(&node, &fresh)?;
                    let bounds = parse_bounds(node.get("bounds"))?;
                    self.backend.window_action(
                        &native,
                        window.as_ref(),
                        window_action,
                        bounds,
                        process,
                        deadline,
                    )
                }
                "toggle" => self.backend.named_action(&native, "click", deadline),
                "expand" | "collapse" => self.backend.named_action(&native, "activate", deadline),
                _ => unreachable!(),
            }
        })();
        match result {
            Ok(backend_result) => {
                if let Ok(mut state) = self.state.lock() {
                    if let Some(record) = state.current.as_mut() {
                        record.valid = false;
                    }
                }
                remaining(deadline, true).map_err(|error| {
                    with_typing_cleanup(error, Some(action), backend_result["input"].as_object())
                })?;
                Ok(
                    json!({"ok": true, "action": action, "resolved": target(&fresh, &fresh_id), "backend_result": backend_result}),
                )
            }
            Err(error) if error.effect == "unknown" => {
                if let Ok(mut state) = self.state.lock() {
                    if let Some(record) = state.current.as_mut() {
                        record.valid = false;
                    }
                }
                Err(error)
            }
            Err(error)
                if dispatched
                    && error.details.get("dispatch_started") != Some(&Value::Bool(false))
                    && matches!(
                        error.code.as_str(),
                        "DRIVER.ACTION_FAILED" | "DRIVER.TIMEOUT"
                    ) =>
            {
                if let Ok(mut state) = self.state.lock() {
                    if let Some(record) = state.current.as_mut() {
                        record.valid = false;
                    }
                }
                Err(driver_error(
                    "DRIVER.UNKNOWN_EFFECT",
                    "native action result is unknown after dispatch",
                )
                .with_effect("unknown")
                .with_cause(error))
            }
            Err(error) => Err(error),
        }
    }

    fn capture_target(
        &self,
        args: &Map<String, Value>,
        deadline: Instant,
        artifacts: Option<&ArtifactStore>,
    ) -> Result<Value, AutomationError> {
        only_keys(args, &["target", "locator", "format"])?;
        if args.get("format") != Some(&json!("png")) {
            return Err(invalid("capture_target.format must be png"));
        }
        let artifacts = artifacts.ok_or_else(|| {
            driver_error(
                "DRIVER.ARTIFACT_IPC",
                "capture_target requires a Host artifact store",
            )
        })?;
        let mut target_args = args.clone();
        target_args.remove("format");
        let (png, provenance) = self.checked_capture(&target_args, deadline)?;
        let reference = artifacts
            .import_bytes(&png, Some("image/png"))
            .map_err(|cause| {
                driver_error("DRIVER.ARTIFACT_IPC", "Host artifact import failed").with_cause(cause)
            })?;
        Ok(json!({"frame": reference.to_value(), "provenance": provenance}))
    }

    /// The same checked capture answered inline, as the control session's
    /// `capture` expects: `{format, data (base64 PNG), width, height, clipped}`.
    fn capture_inline(
        &self,
        args: &Map<String, Value>,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        use base64::Engine as _;
        only_keys(args, &["target", "locator"])?;
        // A read must not spend the caller's observation: the fresh tree the
        // check takes replaces the current snapshot, so put the observed one back.
        let observed = self.observed_record(args)?;
        let captured = self.checked_capture(args, deadline);
        if let Ok(mut state) = self.state.lock() {
            state.publish(observed, self.retain_resources);
        }
        let (png, provenance) = captured?;
        let (width, height) = png_size(&png).ok_or_else(|| {
            driver_error(
                "DRIVER.CAPTURE_FAILED",
                "X11 capture helper did not return a PNG",
            )
        })?;
        Ok(json!({
            "format": "png",
            "data": base64::engine::general_purpose::STANDARD.encode(&png),
            "width": width,
            "height": height,
            "clipped": false,
            "node_id": provenance["node_id"],
            "provenance": provenance,
        }))
    }

    /// Revalidate the target against a fresh tree, refuse protected or
    /// occluded content, and capture its live bounds through the X11 helper.
    fn checked_capture(
        &self,
        args: &Map<String, Value>,
        deadline: Instant,
    ) -> Result<(Vec<u8>, Map<String, Value>), AutomationError> {
        let (fresh, fresh_id, node, native) =
            self.fresh_target(args, deadline, "capture", false)?;
        let expanded = self.private_window_record(&fresh, &fresh_id, "capture", deadline)?;
        let (visibility, visibility_id) = expanded
            .as_ref()
            .map(|(record, id)| (record, id.as_str()))
            .unwrap_or((&fresh, fresh_id.as_str()));
        let node = visibility.public["nodes"]
            .as_array()
            .expect("normalized nodes")
            .iter()
            .find(|node| node["node_id"] == visibility_id)
            .unwrap_or(&node);
        let states = node["states"].as_object().expect("normalized states");
        if !["visible", "showing"]
            .iter()
            .all(|name| states.get(*name) == Some(&Value::Bool(true)))
        {
            return Err(driver_error(
                "DRIVER.ACTION_UNSUPPORTED",
                "capture_target requires a visible, showing target",
            ));
        }
        let bounds = parse_bounds(node.get("bounds"))?;
        if bounds.width <= 0 || bounds.height <= 0 {
            return Err(driver_error(
                "DRIVER.ACTION_UNSUPPORTED",
                "capture target has no positive-area bounds",
            ));
        }
        let descendants = descendants(visibility, visibility_id);
        let unsafe_node = visibility.public["nodes"]
            .as_array()
            .expect("normalized nodes")
            .iter()
            .find(|candidate| {
                let protected = candidate["provenance"]["value_redacted"] != false
                    || candidate["states"]["protected"] != false
                    || matches!(
                        candidate["role"].as_str(),
                        Some("password_text" | "password")
                    );
                let within = candidate["node_id"]
                    .as_str()
                    .is_some_and(|id| descendants.contains(id));
                // A protected sibling may be painted into the target rectangle.
                // Qt can misreport visible/showing, so those flags cannot clear
                // protection. Missing geometry cannot prove it lies outside.
                protected
                    && (within
                        || parse_bounds(candidate.get("bounds"))
                            .map(|candidate_bounds| {
                                candidate_bounds.width <= 0
                                    || candidate_bounds.height <= 0
                                    || overlaps(bounds, candidate_bounds)
                            })
                            .unwrap_or(true))
            });
        if unsafe_node.is_some() {
            return Err(driver_error(
                "DRIVER.PROTECTED_ELEMENT",
                "capture rectangle is not proven free of protected content in its window",
            )
            .with_detail("check", json!("capture_window_protection")));
        }
        self.validate_point(
            visibility,
            visibility_id,
            (bounds.x + bounds.width / 2, bounds.y + bounds.height / 2),
            deadline,
        )?;
        let ancestors = ancestors(visibility, visibility_id);
        for candidate in visibility.public["nodes"]
            .as_array()
            .expect("normalized nodes")
        {
            let id = candidate["node_id"].as_str().unwrap_or_default();
            if descendants.contains(id) || ancestors.contains(id) {
                continue;
            }
            if let Ok(candidate_bounds) = parse_bounds(candidate.get("bounds")) {
                let visible = candidate["states"]["visible"] != false
                    && candidate["states"]["showing"] != false;
                if visible && overlaps(bounds, candidate_bounds) {
                    return Err(driver_error(
                        "DRIVER.ACTION_UNSUPPORTED",
                        "capture target overlaps a visible node outside its subtree",
                    )
                    .with_detail("check", json!("capture_window_occlusion")));
                }
            }
        }
        let process = process_id(node, &fresh)?;
        remaining(deadline, false)?;
        if let Some(token) = &self.cancellation {
            token.check()?;
        }
        let (png, mut provenance) = self
            .backend
            .capture_target(&native, bounds, process, deadline)?;
        provenance.insert("snapshot_id".into(), fresh.public["snapshot_id"].clone());
        provenance.insert("revision".into(), fresh.public["revision"].clone());
        provenance.insert("node_id".into(), json!(fresh_id));
        provenance.insert("application_process_id".into(), json!(process));
        provenance.insert("private_window_checked".into(), json!(expanded.is_some()));
        Ok((png, provenance))
    }

    fn path_occlusion_record(
        &self,
        record: &Record,
        node_id: &str,
        deadline: Instant,
    ) -> Result<Option<(Record, String)>, AutomationError> {
        let expanded = self.private_window_record(record, node_id, "drag", deadline)?;
        if let Some((visibility, id)) = &expanded {
            let node = visibility.public["nodes"]
                .as_array()
                .expect("normalized nodes")
                .iter()
                .find(|node| node["node_id"] == *id)
                .expect("normalized handle");
            if node["states"]["protected"] == true
                || node["states"]["enabled"] == false
                || node["states"]["sensitive"] == false
                || !node["actions"]
                    .as_array()
                    .is_some_and(|actions| actions.iter().any(|a| a == "drag"))
            {
                return Err(stale(
                    "drag surface input state changed during window capture",
                ));
            }
        }
        Ok(expanded)
    }

    /// Read the complete containing window without publishing nodes or granting
    /// membership outside the observed scope. This only establishes visibility.
    fn private_window_record(
        &self,
        record: &Record,
        node_id: &str,
        purpose: &str,
        deadline: Instant,
    ) -> Result<Option<(Record, String)>, AutomationError> {
        remaining(deadline, false)?;
        if let Some(token) = &self.cancellation {
            token.check()?;
        }
        let Some(scope) = &record.scope else {
            return Ok(None);
        };
        let window = input_window(record, node_id).ok_or_else(|| {
            stale(format!(
                "scoped {purpose} has no observed containing window"
            ))
        })?;
        if scope.root == window.native {
            return Ok(None);
        }
        let window_id = record
            .handles
            .iter()
            .find_map(|(id, native)| (native == &window.native).then_some(id))
            .ok_or_else(|| stale(format!("{purpose} window was not observed")))?;
        let visibility = self.private_validator().capture_scoped(
            &record.application_selector,
            MAX_DEPTH,
            MAX_NODES,
            Some(Scope {
                id: uuid::Uuid::new_v4().simple().to_string(),
                root: window.native.clone(),
                fingerprint: record.fingerprints[window_id].clone(),
                application: record.public["application"].clone(),
            }),
            deadline,
        )?;
        if let Some(token) = &self.cancellation {
            token.check()?;
        }
        if visibility.public["truncated"] == true {
            return Err(driver_error(
                "DRIVER.SNAPSHOT_TRUNCATED",
                format!("{purpose} requires a complete containing-window observation for protection and occlusion checks"),
            ).with_detail("check", json!("containing_window_completeness")));
        }
        let matching = visibility
            .handles
            .iter()
            .filter_map(|(id, native)| (native == &record.handles[node_id]).then_some(id.clone()))
            .collect::<Vec<_>>();
        let [id] = matching.as_slice() else {
            return Err(stale(format!(
                "{purpose} target identity changed during window capture"
            )));
        };
        let node = visibility.public["nodes"]
            .as_array()
            .expect("normalized nodes")
            .iter()
            .find(|node| node["node_id"] == *id)
            .expect("normalized handle");
        let original_node = record.public["nodes"]
            .as_array()
            .expect("normalized nodes")
            .iter()
            .find(|node| node["node_id"] == node_id)
            .expect("normalized handle");
        let observed_window = input_window(&visibility, id);
        if visibility.fingerprints[id] != record.fingerprints[node_id]
            || parse_bounds(node.get("bounds"))? != parse_bounds(original_node.get("bounds"))?
            || observed_window.as_ref().map(|w| (&w.native, w.bounds))
                != Some((&window.native, window.bounds))
        {
            return Err(stale(format!(
                "{purpose} target or window changed during occlusion capture"
            )));
        }
        Ok(Some((visibility, id.clone())))
    }

    fn validate_path_point(
        &self,
        record: &Record,
        node_id: &str,
        point: (i32, i32),
        native_hit_window: Option<&NativeRef>,
        deadline: Instant,
    ) -> Result<(), AutomationError> {
        self.validate_point(record, node_id, point, deadline)?;
        // Some toolkits keep reporting the mouse-grab owner after a sibling
        // widget covers it. A fresh tree that exposes another visible branch
        // at this point cannot establish unobstructed path input. Its stacking
        // order is not assumed; this deliberately rejects uncertain overlaps.
        let allowed = descendants(record, node_id);
        let ancestors = ancestor_chain(record, node_id);
        // Cross-resource drag proves top-level stacking in the X11 helper, which
        // can distinguish an active drag icon from a window that intercepts input.
        // AT-SPI still checks every covering branch inside the endpoint window.
        let within_window = native_hit_window
            .map(|window| {
                ancestors
                    .iter()
                    .map(String::as_str)
                    .find(|id| record.handles[*id] == *window)
                    .map(|id| descendants(record, id))
                    .ok_or_else(|| stale("drag endpoint window missing during hit validation"))
            })
            .transpose()?;
        for candidate in record.public["nodes"].as_array().expect("normalized nodes") {
            let id = candidate["node_id"].as_str().expect("normalized node id");
            if within_window
                .as_ref()
                .is_some_and(|nodes| !nodes.contains(id))
                || allowed.contains(id)
                || ancestors.iter().any(|ancestor| ancestor == id)
                || candidate["states"]["visible"] == false
                || candidate["states"]["showing"] == false
            {
                continue;
            }
            let Ok(bounds) = parse_bounds(candidate.get("bounds")) else {
                continue;
            };
            let (x, y) = (i64::from(point.0), i64::from(point.1));
            if x >= i64::from(bounds.x)
                && y >= i64::from(bounds.y)
                && x < i64::from(bounds.x) + i64::from(bounds.width)
                && y < i64::from(bounds.y) + i64::from(bounds.height)
            {
                return Err(driver_error(
                    "DRIVER.POINT_NOT_PROVEN",
                    "drag path overlaps another visible branch",
                )
                .with_detail("overlapping_node_id", json!(id)));
            }
        }
        Ok(())
    }

    fn validate_point(
        &self,
        record: &Record,
        node_id: &str,
        point: (i32, i32),
        deadline: Instant,
    ) -> Result<(), AutomationError> {
        let node = record.public["nodes"]
            .as_array()
            .and_then(|nodes| nodes.iter().find(|n| n["node_id"] == node_id));
        if let Some(node) =
            node.filter(|n| n["provenance"]["coordinate_space"] == "gtk_window_logical")
        {
            if let Some(top) = node["provenance"]["wayland_input_window"].as_str() {
                if self
                    .backend
                    .widget_hit(&record.handles[node_id], top, point, deadline)?
                {
                    return Ok(());
                }
            }
            return Err(driver_error(
                "DRIVER.POINT_NOT_PROVEN",
                "GTK could not prove the window-local pointer hit",
            ));
        }
        let allowed = descendants(record, node_id);
        // Start at the top-most ancestor that takes part in hit testing (has
        // bounds, unlike the application object above the windows): a lookup
        // from lower down cannot see what covers the target from outside it.
        let positioned = record.public["nodes"]
            .as_array()
            .expect("normalized nodes")
            .iter()
            .filter(|node| node["bounds"].is_object())
            .filter_map(|node| node["node_id"].as_str())
            .collect::<BTreeSet<_>>();
        let mut hit = None;
        // A window-addressed Qt point belongs to the pinned window's logical
        // space. Different Wayland windows may report identical logical origins.
        let window_path = record.public["nodes"].as_array().and_then(|nodes| {
            nodes.iter().find(|n| n["node_id"] == node_id)?["provenance"]["wayland_input_window"]
                .as_str()
        });
        for ancestor in ancestor_chain(record, node_id)
            .into_iter()
            .rev()
            .skip_while(|id| {
                window_path.is_some_and(|path| {
                    !record
                        .handles
                        .get(id)
                        .is_some_and(|r| r.object_path == path)
                })
            })
        {
            if !positioned.contains(ancestor.as_str()) {
                continue;
            }
            if let Some(native) = record.handles.get(&ancestor) {
                match self.backend.accessible_at_point(native, point, deadline) {
                    Ok(Some(found)) => {
                        hit = Some(found);
                        break;
                    }
                    Ok(None) => {}
                    Err(error) if error.code == "DRIVER.ACTION_UNSUPPORTED" => {}
                    Err(error) => return Err(error),
                }
            }
        }
        let mut hit = hit.ok_or_else(|| {
            driver_error(
                "DRIVER.POINT_NOT_PROVEN",
                "AT-SPI could not prove the target at its center point",
            )
        })?;
        // AT-SPI may return an immediate child container rather than the
        // deepest accessible. Follow the actual hit chain, never search other
        // branches after an occluding node or an unsupported hit test.
        let mut visited = BTreeSet::new();
        for _ in 0..32 {
            remaining(deadline, false)?;
            if allowed
                .iter()
                .filter_map(|id| record.handles.get(id))
                .any(|native| native == &hit)
            {
                return Ok(());
            }
            if !visited.insert((hit.bus_name.clone(), hit.object_path.clone())) {
                break;
            }
            match self.backend.accessible_at_point(&hit, point, deadline) {
                Ok(Some(next)) => hit = next,
                Ok(None) => break,
                Err(error) if error.code == "DRIVER.ACTION_UNSUPPORTED" => break,
                Err(error) => return Err(error),
            }
        }
        if self.inside(record, &allowed, &hit, deadline)? {
            return Ok(());
        }
        Err(driver_error(
            "DRIVER.POINT_NOT_PROVEN",
            "center point did not hit the fresh target subtree",
        ))
    }

    /// Whether `hit` lies inside the allowed subtree, by walking up from it
    /// to the first element the snapshot lists. Toolkits such as Chromium
    /// answer a hit test with the deepest element at the point, which is
    /// often one the snapshot does not list: below its depth, or text and
    /// images it does not expose as nodes.
    fn inside(
        &self,
        record: &Record,
        allowed: &BTreeSet<String>,
        hit: &NativeRef,
        deadline: Instant,
    ) -> Result<bool, AutomationError> {
        let mut node = hit.clone();
        for _ in 0..64 {
            remaining(deadline, false)?;
            let mut listed = record
                .handles
                .iter()
                .filter(|(_, native)| **native == node)
                .map(|(id, _)| id)
                .peekable();
            if listed.peek().is_some() {
                return Ok(listed.any(|id| allowed.contains(id)));
            }
            match self.backend.parent(&node, deadline) {
                Ok(Some(parent)) => node = parent,
                Ok(None) => return Ok(false),
                Err(error) if error.code == "DRIVER.ACTION_UNSUPPORTED" => return Ok(false),
                Err(error) => return Err(error),
            }
        }
        Ok(false)
    }
}

impl Provider for AtspiProvider {
    fn manifest(&self) -> &CapabilityManifest {
        &self.manifest
    }

    fn invoke(
        &self,
        action: &str,
        args: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, AutomationError> {
        self.call(action, args, Self::deadline(timeout)?, None)
    }

    fn invoke_cancellable(
        &self,
        action: &str,
        args: Value,
        timeout: Option<Duration>,
        token: &CancellationToken,
    ) -> Result<Value, AutomationError> {
        token.check()?;
        let scoped = Self {
            backend: self
                .backend
                .cancellation_scope(token)
                .unwrap_or_else(|| self.backend.clone()),
            manifest: self.manifest.clone(),
            generation: self.generation.clone(),
            state: self.state.clone(),
            retain_resources: self.retain_resources,
            invocation_gate: self.invocation_gate.clone(),
            cancellation: Some(token.clone()),
        };
        scoped.call(action, args, Self::deadline(timeout)?, None)
    }

    fn invoke_with_artifacts(
        &self,
        action: &str,
        args: Value,
        timeout: Option<Duration>,
        artifacts: &ArtifactStore,
    ) -> Result<Value, AutomationError> {
        self.call(action, args, Self::deadline(timeout)?, Some(artifacts))
    }
}

pub fn manifest_json() -> Value {
    manifest_document()
}

#[cfg(target_os = "linux")]
pub fn native_provider() -> Result<AtspiProvider, AutomationError> {
    let backend: Arc<dyn AtspiBackend> = match linux::LinuxBackend::new() {
        Ok(backend) => Arc::new(backend),
        Err(error) => Arc::new(UnavailableBackend { error }),
    };
    AtspiProvider::new(backend)
}

#[cfg(not(target_os = "linux"))]
pub fn native_provider() -> Result<AtspiProvider, AutomationError> {
    Err(driver_error(
        "DRIVER.UNAVAILABLE",
        "AT-SPI is only available on Linux",
    ))
}

pub fn register(registry: &mut aad_runtime::ProviderRegistry) -> Result<(), AutomationError> {
    registry.insert(Arc::new(native_provider()?));
    Ok(())
}

#[cfg(target_os = "linux")]
struct UnavailableBackend {
    error: AutomationError,
}

#[cfg(target_os = "linux")]
impl UnavailableBackend {
    fn unavailable<T>(&self) -> Result<T, AutomationError> {
        Err(self.error.clone())
    }
}

#[cfg(target_os = "linux")]
impl AtspiBackend for UnavailableBackend {
    fn name(&self) -> &str {
        "unavailable"
    }

    fn session_info(&self) -> Map<String, Value> {
        Map::from_iter([
            ("session_type".into(), environment_value("XDG_SESSION_TYPE")),
            (
                "desktop".into(),
                std::env::var("XDG_CURRENT_DESKTOP")
                    .ok()
                    .filter(|value| !value.is_empty())
                    .or_else(|| {
                        std::env::var("DESKTOP_SESSION")
                            .ok()
                            .filter(|value| !value.is_empty())
                    })
                    .map_or(Value::Null, Value::String),
            ),
        ])
    }

    fn list_applications(
        &self,
        _deadline: Instant,
    ) -> Result<Vec<Map<String, Value>>, AutomationError> {
        self.unavailable()
    }
    fn capture(
        &self,
        _application: &Map<String, Value>,
        _max_depth: u32,
        _max_nodes: usize,
        _deadline: Instant,
    ) -> Result<BackendSnapshot, AutomationError> {
        self.unavailable()
    }
    fn focus(
        &self,
        _target: &NativeRef,
        _window: Option<&WindowAnchor>,
        _deadline: Instant,
    ) -> Result<Value, AutomationError> {
        self.unavailable()
    }
    fn invoke(&self, _target: &NativeRef, _deadline: Instant) -> Result<Value, AutomationError> {
        self.unavailable()
    }
    fn set_text(
        &self,
        _target: &NativeRef,
        _text: &str,
        _deadline: Instant,
    ) -> Result<Value, AutomationError> {
        self.unavailable()
    }
    fn named_action(
        &self,
        _target: &NativeRef,
        _name: &str,
        _deadline: Instant,
    ) -> Result<Value, AutomationError> {
        self.unavailable()
    }
}

#[cfg(target_os = "linux")]
fn environment_value(name: &str) -> Value {
    std::env::var(name)
        .ok()
        .filter(|value| !value.is_empty())
        .map_or(Value::Null, Value::String)
}

fn bounded_optional_string(value: Option<&Value>) -> Value {
    value
        .and_then(Value::as_str)
        .map(|text| Value::String(text.chars().take(MAX_FIELD_CHARS).collect()))
        .unwrap_or(Value::Null)
}

fn bounded_string(value: Option<String>) -> Value {
    value
        .map(|text| Value::String(text.chars().take(MAX_FIELD_CHARS).collect()))
        .unwrap_or(Value::Null)
}

fn required_string<'a>(value: &'a Value, name: &str) -> Result<&'a str, AutomationError> {
    value
        .as_str()
        .filter(|value| !value.is_empty() && value.chars().count() <= MAX_FIELD_CHARS)
        .ok_or_else(|| invalid(format!("{name} must be a bounded non-empty string")))
}

fn bounded_text(value: Option<&Value>, non_empty: bool) -> Result<&str, AutomationError> {
    let value = value
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("text must be a string"))?;
    if value.chars().count() > MAX_FIELD_CHARS
        || (non_empty && value.is_empty())
        || value.contains('\0')
    {
        return Err(invalid("text is outside the allowed range"));
    }
    Ok(value)
}

fn checkbox_target(node: &Value) -> Option<(&str, bool)> {
    if node["role"] != "check_box"
        || !node["actions"]
            .as_array()?
            .iter()
            .any(|action| action == "check")
    {
        return None;
    }
    Some((
        node["provenance"]["native_action_name"].as_str()?,
        node["states"]["checked"].as_bool()?,
    ))
}

fn check_secret_target(node: &Value) -> Result<(), AutomationError> {
    if node["states"]["protected"] != true
        || node["states"]["editable"] != true
        || node["states"]["enabled"] != true
        || node["states"]["sensitive"] != true
        || !node["actions"]
            .as_array()
            .is_some_and(|actions| actions.iter().any(|action| action == "secret_input"))
    {
        return Err(driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "secret replacement requires an observed and fresh protected editable target",
        ));
    }
    Ok(())
}

fn secret_text(value: Option<&Value>) -> Result<&str, AutomationError> {
    value
        .and_then(Value::as_str)
        .filter(|text| text.chars().count() <= 1024 && !text.contains(['\0', '\r', '\n']))
        .ok_or_else(|| invalid("secret replacement is outside the allowed range"))
}

fn redact_secret_error(error: AutomationError) -> AutomationError {
    let code = match error.code.as_str() {
        "DRIVER.INVALID_REQUEST"
        | "DRIVER.STALE_SNAPSHOT"
        | "DRIVER.SNAPSHOT_TRUNCATED"
        | "DRIVER.NOT_FOUND"
        | "DRIVER.AMBIGUOUS"
        | "DRIVER.ACTION_UNSUPPORTED"
        | "DRIVER.PROTECTED_ELEMENT"
        | "DRIVER.TIMEOUT"
        | "DRIVER.CANCELLED"
        | "DRIVER.OUTPUT_TOO_LARGE"
        | "DRIVER.UNKNOWN_EFFECT" => error.code.as_str(),
        _ => "DRIVER.UNKNOWN_EFFECT",
    };
    driver_error(code, "secret replacement was not confirmed")
        .with_effect(
            if error.effect == "unknown" || code == "DRIVER.UNKNOWN_EFFECT" {
                "unknown"
            } else {
                "not_applied"
            },
        )
        .with_detail("redacted", json!(true))
}

fn ordinary_text(value: Option<&Value>) -> Result<&str, AutomationError> {
    let text = bounded_text(value, true)?;
    if text.chars().count() > MAX_TYPE_TEXT_CHARS
        || text.len() > MAX_TYPE_TEXT_BYTES
        || text.chars().any(|character| {
            let code = character as u32;
            (code < 0x20 && character != '\n')
                || (0x7f..=0x9f).contains(&code)
                || (0xfdd0..=0xfdef).contains(&code)
                || matches!(code & 0xffff, 0xfffe | 0xffff)
        })
    {
        return Err(invalid(
            "type_text accepts only bounded ordinary UTF-8 text",
        ));
    }
    Ok(text)
}

fn application_selector(value: Option<&Value>) -> Result<Map<String, Value>, AutomationError> {
    let object = value
        .and_then(Value::as_object)
        .filter(|object| !object.is_empty())
        .ok_or_else(|| invalid("application must contain an exact selector"))?;
    only_keys(object, &["bus_name", "name", "process_id", "toolkit_name"])?;
    let mut result = Map::new();
    for name in ["bus_name", "name", "toolkit_name"] {
        if let Some(value) = object.get(name) {
            result.insert(
                name.into(),
                json!(required_string(value, &format!("application.{name}"))?),
            );
        }
    }
    if let Some(value) = object.get("process_id") {
        let process = value
            .as_u64()
            .filter(|value| *value <= u32::MAX as u64)
            .ok_or_else(|| invalid("application.process_id must be a non-negative integer"))?;
        result.insert("process_id".into(), json!(process));
    }
    Ok(result)
}

fn bounded_integer(
    value: Option<&Value>,
    default: u64,
    minimum: u64,
    maximum: u64,
    name: &str,
) -> Result<u64, AutomationError> {
    value
        .map_or(Some(default), Value::as_u64)
        .filter(|value| (*value >= minimum) && (*value <= maximum))
        .ok_or_else(|| invalid(format!("{name} is outside its allowed range")))
}

fn only_keys(object: &Map<String, Value>, allowed: &[&str]) -> Result<(), AutomationError> {
    let fields = object
        .keys()
        .filter(|key| !allowed.contains(&key.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    if fields.is_empty() {
        Ok(())
    } else {
        Err(invalid("request contains unsupported fields").with_detail("fields", json!(fields)))
    }
}

fn normalize_role(value: &str) -> String {
    let value = value.trim().to_ascii_lowercase().replace([' ', '-'], "_");
    if value.is_empty() {
        "unknown".into()
    } else {
        value
    }
}

fn parse_locator(value: Option<&Value>) -> Result<Map<String, Value>, AutomationError> {
    let object = value
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("locator must be an object"))?;
    let allowed = [
        "role",
        "name",
        "description",
        "value",
        "bus_name",
        "object_path",
        "toolkit_name",
        "attributes",
        "states",
        "actions",
        "match",
        "within",
    ];
    only_keys(object, &allowed)?;
    if object
        .keys()
        .all(|key| matches!(key.as_str(), "match" | "within"))
    {
        return Err(invalid("locator requires at least one selection condition"));
    }
    if object.get("match").is_some_and(|value| value != "exact") {
        return Err(invalid("only exact locators are supported"));
    }
    let mut result = Map::new();
    result.insert("match".into(), json!("exact"));
    for name in ["role", "name", "bus_name", "object_path", "toolkit_name"] {
        if let Some(value) = object.get(name) {
            result.insert(
                name.into(),
                json!(required_string(value, &format!("locator.{name}"))?),
            );
        }
    }
    for name in ["description", "value"] {
        if let Some(value) = object.get(name) {
            if value.is_null() {
                result.insert(name.into(), Value::Null);
            } else {
                result.insert(
                    name.into(),
                    json!(required_string(value, &format!("locator.{name}"))?),
                );
            }
        }
    }
    if let Some(value) = object.get("attributes") {
        let attributes = value
            .as_object()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| invalid("locator.attributes must be a non-empty object"))?;
        for (key, value) in attributes {
            if key.is_empty() || key.chars().count() > MAX_FIELD_CHARS {
                return Err(invalid("locator attribute key is invalid"));
            }
            required_string(value, "locator attribute value")?;
        }
        result.insert("attributes".into(), value.clone());
    }
    if let Some(value) = object.get("states") {
        let states = value
            .as_object()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| invalid("locator.states must be a non-empty object"))?;
        only_keys(states, STATE_NAMES)?;
        if states
            .values()
            .any(|value| !value.is_null() && !value.is_boolean())
        {
            return Err(invalid("locator state must be boolean or null"));
        }
        result.insert("states".into(), value.clone());
    }
    if let Some(value) = object.get("actions") {
        let actions = value
            .as_array()
            .filter(|items| !items.is_empty())
            .ok_or_else(|| invalid("locator.actions must be a non-empty array"))?;
        let mut seen = BTreeSet::new();
        for action in actions {
            let action = action
                .as_str()
                .filter(|action| WRITE_ACTIONS.contains(action))
                .ok_or_else(|| invalid("locator.actions contains an unsupported action"))?;
            if !seen.insert(action) {
                return Err(invalid("locator.actions must be unique"));
            }
        }
        result.insert("actions".into(), value.clone());
    }
    if let Some(value) = object.get("within") {
        result.insert("within".into(), parse_within(value)?);
    }
    Ok(result)
}

/// A container filter: `{name, role?}`, or 1..8 of them that must all hold.
/// Normalized to an array either way so matching has one shape to read.
fn parse_within(value: &Value) -> Result<Value, AutomationError> {
    let conditions: Vec<&Value> = match value {
        Value::Object(_) => vec![value],
        Value::Array(items) if (1..=MAX_WITHIN_CONTAINERS).contains(&items.len()) => {
            items.iter().collect()
        }
        Value::Array(_) => {
            return Err(invalid(
                "locator.within must hold between 1 and 8 containers",
            ))
        }
        _ => {
            return Err(invalid(
                "locator.within must be a container object or an array of them",
            ))
        }
    };
    let mut parsed = Vec::with_capacity(conditions.len());
    for condition in conditions {
        let condition = condition
            .as_object()
            .ok_or_else(|| invalid("locator.within must describe a container"))?;
        only_keys(condition, &["name", "role"])?;
        let mut container = Map::new();
        container.insert(
            "name".into(),
            json!(required_string(
                condition
                    .get("name")
                    .ok_or_else(|| invalid("locator.within.name is required"))?,
                "locator.within.name"
            )?),
        );
        if let Some(role) = condition.get("role") {
            container.insert(
                "role".into(),
                json!(required_string(role, "locator.within.role")?),
            );
        }
        parsed.push(Value::Object(container));
    }
    Ok(Value::Array(parsed))
}

fn node_matches(node: &Value, locator: &Map<String, Value>) -> bool {
    for name in ["role", "name", "description", "value"] {
        if locator
            .get(name)
            .is_some_and(|wanted| node.get(name) != Some(wanted))
        {
            return false;
        }
    }
    for name in ["bus_name", "object_path", "toolkit_name"] {
        if locator
            .get(name)
            .is_some_and(|wanted| node["provenance"].get(name) != Some(wanted))
        {
            return false;
        }
    }
    for (name, wanted) in locator
        .get("attributes")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        if node["attributes"].get(name) != Some(wanted) {
            return false;
        }
    }
    for (name, wanted) in locator
        .get("states")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        if node["states"].get(name) != Some(wanted) {
            return false;
        }
    }
    let actions = node["actions"].as_array().expect("normalized actions");
    locator
        .get("actions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .all(|wanted| actions.contains(wanted))
}

fn resolve(
    record: &Record,
    locator: &Map<String, Value>,
    deadline: Instant,
) -> Result<Value, AutomationError> {
    let containers = resolve_within(record, locator, deadline)?;
    let scoped = if containers.is_empty() {
        None
    } else {
        let mut allowed: Option<BTreeSet<String>> = None;
        for container in &containers {
            let id = container["node_id"].as_str().expect("normalized node id");
            let subtree = descendants(record, id);
            allowed = Some(match allowed {
                None => subtree,
                Some(current) => current.intersection(&subtree).cloned().collect(),
            });
        }
        let mut allowed = allowed.expect("at least one container");
        // A container is not its own descendant, even if it also matches the
        // leaf conditions.
        for container in &containers {
            allowed.remove(container["node_id"].as_str().expect("normalized node id"));
        }
        Some(allowed)
    };
    let mut candidates = Vec::new();
    for node in record.public["nodes"].as_array().expect("normalized nodes") {
        remaining(deadline, false)?;
        let id = node["node_id"].as_str().expect("normalized node id");
        if !record.members.contains(id) || !node_matches(node, locator) {
            continue;
        }
        if scoped.as_ref().is_some_and(|allowed| !allowed.contains(id)) {
            continue;
        }
        // Multiple tree paths can expose the same accessible. Collapse only
        // identical native identities with identical identity fingerprints.
        if candidates.iter().any(|candidate: &Value| {
            let other = candidate["node_id"].as_str().expect("normalized node id");
            record.handles.get(id) == record.handles.get(other)
                && record.fingerprints.get(id) == record.fingerprints.get(other)
        }) {
            continue;
        }
        candidates.push(node.clone());
    }
    match candidates.as_slice() {
        [one] => Ok(one.clone()),
        [] => {
            let mut failure = driver_error("DRIVER.NOT_FOUND", "locator matched no node");
            if scoped.is_some() {
                failure = failure.with_detail("layer", json!("target"));
                if let Some(within) = within_detail(locator) {
                    failure = failure.with_detail("within", within);
                }
            }
            Err(failure)
        }
        many => Err(ambiguous_error(
            record,
            many,
            "target",
            within_detail(locator),
        )),
    }
}

/// The failing container as a caller wrote it, not the normalized array.
fn within_detail(locator: &Map<String, Value>) -> Option<Value> {
    locator.get("within").map(|within| match within.as_array() {
        Some(items) if items.len() == 1 => items[0].clone(),
        _ => within.clone(),
    })
}

/// Each `within` condition must name exactly one container among the observed
/// scope members. The leaf is then searched only in the intersection of their
/// subtrees.
fn resolve_within(
    record: &Record,
    locator: &Map<String, Value>,
    deadline: Instant,
) -> Result<Vec<Value>, AutomationError> {
    let Some(conditions) = locator.get("within").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut containers = Vec::with_capacity(conditions.len());
    for condition in conditions {
        remaining(deadline, false)?;
        let wanted = condition.as_object().expect("normalized within condition");
        let mut matching: Vec<Value> = Vec::new();
        for node in record.public["nodes"].as_array().expect("normalized nodes") {
            let id = node["node_id"].as_str().expect("normalized node id");
            if !record.members.contains(id) || !node_matches(node, wanted) {
                continue;
            }
            if matching.iter().any(|other| {
                let other = other["node_id"].as_str().expect("normalized node id");
                record.handles.get(id) == record.handles.get(other)
                    && record.fingerprints.get(id) == record.fingerprints.get(other)
            }) {
                continue;
            }
            matching.push(node.clone());
        }
        match matching.as_slice() {
            [only] => containers.push(only.clone()),
            [] => {
                return Err(driver_error(
                    "DRIVER.NOT_FOUND",
                    "the container named by within matched no node",
                )
                .with_detail("layer", json!("container"))
                .with_detail("within", condition.clone()))
            }
            many => {
                return Err(ambiguous_error(
                    record,
                    many,
                    "container",
                    Some(condition.clone()),
                ))
            }
        }
    }
    Ok(containers)
}

fn ambiguous_error(
    record: &Record,
    matches: &[Value],
    layer: &str,
    within: Option<Value>,
) -> AutomationError {
    let mut failure = driver_error(
        "DRIVER.AMBIGUOUS",
        format!(
            "locator matched {} nodes at the {layer} layer",
            matches.len()
        ),
    )
    .with_detail("layer", json!(layer))
    .with_detail("candidate_count", json!(matches.len()))
    .with_detail(
        "candidates",
        json!(matches
            .iter()
            .take(MAX_CANDIDATE_SUMMARIES)
            .map(|node| candidate_summary(record, node))
            .collect::<Vec<_>>()),
    );
    if let Some(within) = within {
        failure = failure.with_detail("within", within);
    }
    failure
}

/// A candidate with the nearest named ancestor, so a caller can copy a
/// container selector without reading the whole tree.
fn candidate_summary(record: &Record, node: &Value) -> Value {
    let mut summary = node.clone();
    let ancestor = nearest_named_ancestor(
        record,
        node["node_id"].as_str().expect("normalized node id"),
    );
    if let Some(object) = summary.as_object_mut() {
        object.insert("ancestor".into(), ancestor);
    }
    summary
}

fn nearest_named_ancestor(record: &Record, node_id: &str) -> Value {
    let nodes = record.public["nodes"].as_array().expect("normalized nodes");
    for id in ancestor_chain(record, node_id).into_iter().skip(1) {
        let Some(node) = nodes.iter().find(|node| node["node_id"] == id) else {
            continue;
        };
        let name = node["name"].as_str().unwrap_or_default();
        if !name.is_empty() {
            return json!({"node_id": id, "role": node["role"], "name": name});
        }
    }
    Value::Null
}

fn target(record: &Record, node_id: &str) -> Value {
    json!({"snapshot_id": record.public["snapshot_id"], "revision": record.public["revision"], "node_id": node_id})
}

fn input_window(record: &Record, node_id: &str) -> Option<WindowAnchor> {
    let nodes = record.public["nodes"].as_array()?;
    // Follow the captured structure, including read-only context ancestors.
    // Some virtualized Qt objects have an incomplete native Parent property.
    for id in ancestor_chain(record, node_id) {
        let node = nodes.iter().find(|node| node["node_id"] == id)?;
        let parent = node["parent_id"].as_str()?;
        let parent = nodes.iter().find(|node| node["node_id"] == parent)?;
        if parent["role"] == "application" {
            let bounds = parse_bounds(node.get("bounds")).ok()?;
            if bounds.width <= 0 || bounds.height <= 0 {
                return None;
            }
            return Some(WindowAnchor {
                native: record.handles.get(&id)?.clone(),
                bounds,
                x11: record.x11_windows.get(&id).cloned(),
            });
        }
    }
    None
}

fn revalidate_x11_window(
    observed: &Record,
    observed_id: &str,
    fresh: &Record,
    fresh_id: &str,
) -> Result<(), AutomationError> {
    let binding = |record, id| input_window(record, id).filter(|window| window.x11.is_some());
    if binding(observed, observed_id) != binding(fresh, fresh_id) {
        return Err(stale("observed X11 window geometry or identity changed"));
    }
    Ok(())
}

fn descendants(record: &Record, node_id: &str) -> BTreeSet<String> {
    let nodes = record.public["nodes"].as_array().expect("normalized nodes");
    let mut result = BTreeSet::from([node_id.to_string()]);
    let mut queue = VecDeque::from([node_id.to_string()]);
    while let Some(parent) = queue.pop_front() {
        for node in nodes {
            if node["parent_id"] == parent {
                if let Some(id) = node["node_id"].as_str() {
                    if result.insert(id.to_string()) {
                        queue.push_back(id.to_string());
                    }
                }
            }
        }
    }
    result
}

fn ancestors(record: &Record, node_id: &str) -> BTreeSet<String> {
    ancestor_chain(record, node_id).into_iter().collect()
}

/// The node, its parent and so on up to the root, in that order.
fn ancestor_chain(record: &Record, node_id: &str) -> Vec<String> {
    let nodes = record.public["nodes"].as_array().expect("normalized nodes");
    let parents = nodes
        .iter()
        .filter_map(|node| {
            Some((
                node["node_id"].as_str()?.to_string(),
                node["parent_id"].as_str().map(str::to_string),
            ))
        })
        .collect::<BTreeMap<_, _>>();
    let mut result = Vec::new();
    let mut current = Some(node_id.to_string());
    while let Some(id) = current {
        current = parents.get(&id).cloned().flatten();
        result.push(id);
    }
    result
}

fn overlaps(left: Bounds, right: Bounds) -> bool {
    left.x < right.x.saturating_add(right.width)
        && right.x < left.x.saturating_add(left.width)
        && left.y < right.y.saturating_add(right.height)
        && right.y < left.y.saturating_add(left.height)
}

fn fingerprint(node: &Value) -> String {
    let identity = json!({
        "role": node["role"],
        "name": node["name"],
        "bus_name": node["provenance"]["bus_name"],
        "object_path": node["provenance"]["object_path"],
        "accessible_id": node["provenance"]["accessible_id"],
        "application_name": node["provenance"]["application_name"],
        "toolkit_name": node["provenance"]["toolkit_name"],
        "process_id": node["provenance"]["process_id"],
    });
    let encoded = serde_json::to_vec(&identity).expect("identity is serializable");
    format!("sha256:{:x}", Sha256::digest(encoded))
}

/// Width and height from a PNG's IHDR chunk.
fn png_size(png: &[u8]) -> Option<(u32, u32)> {
    if png.len() < 24 || &png[..8] != b"\x89PNG\r\n\x1a\n" || &png[12..16] != b"IHDR" {
        return None;
    }
    let read = |at: usize| u32::from_be_bytes([png[at], png[at + 1], png[at + 2], png[at + 3]]);
    Some((read(16), read(20)))
}

fn process_id(node: &Value, record: &Record) -> Result<u32, AutomationError> {
    let process = node["provenance"]["process_id"]
        .as_u64()
        .filter(|value| *value > 0 && *value <= u32::MAX as u64)
        .ok_or_else(|| stale("target application process ownership cannot be proven"))?;
    if record.public["application"]["process_id"] != process {
        return Err(stale("target application process ownership changed"));
    }
    Ok(process as u32)
}

/// The same request shape the Windows driver takes, mapped to X11 buttons.
fn parse_gesture(args: &Map<String, Value>) -> Result<Gesture, AutomationError> {
    let given = |name: &str| args.get(name).is_some_and(|value| !value.is_null());
    if let Some(scroll) = args.get("scroll").filter(|value| !value.is_null()) {
        if given("button") || given("count") || given("hover_ms") {
            return Err(invalid("a scroll takes no button, count or hover_ms"));
        }
        let scroll = scroll
            .as_object()
            .ok_or_else(|| invalid("scroll must be an object"))?;
        only_keys(scroll, &["direction", "notches"])?;
        let button = match scroll.get("direction").and_then(Value::as_str) {
            Some("up") => 4,
            Some("down") => 5,
            Some("left") => 6,
            Some("right") => 7,
            _ => return Err(invalid("scroll.direction must be up, down, left or right")),
        };
        let notches = match scroll.get("notches") {
            None | Some(Value::Null) => 3,
            Some(value) => value
                .as_u64()
                .filter(|n| (1..=30).contains(n))
                .ok_or_else(|| invalid("scroll.notches must be 1..30"))?
                as u8,
        };
        return Ok(Gesture::Wheel { button, notches });
    }
    if let Some(ms) = args.get("hover_ms").filter(|value| !value.is_null()) {
        if given("button") || given("count") {
            return Err(invalid("a hover takes no button or count"));
        }
        let ms = ms
            .as_u64()
            .filter(|ms| (1..=5000).contains(ms))
            .ok_or_else(|| invalid("hover_ms must be 1..5000"))? as u32;
        return Ok(Gesture::Hover { ms });
    }
    let button = match args.get("button") {
        None | Some(Value::Null) => 1,
        Some(value) => match value.as_str() {
            Some("left") => 1,
            Some("middle") => 2,
            Some("right") => 3,
            _ => return Err(invalid("button must be left, middle or right")),
        },
    };
    let count = match args.get("count") {
        None | Some(Value::Null) => 1,
        Some(value) => value
            .as_u64()
            .filter(|n| matches!(n, 1 | 2))
            .ok_or_else(|| invalid("count must be 1 or 2"))? as u8,
    };
    Ok(Gesture::Click { button, count })
}

fn parse_hold_ms(value: Option<&Value>) -> Result<Option<u16>, AutomationError> {
    value
        .map(|value| {
            value
                .as_u64()
                .filter(|value| (1..=5000).contains(value))
                .map(|value| value as u16)
                .ok_or_else(|| invalid("hold_ms must be an integer from 1 to 5000"))
        })
        .transpose()
}

fn parse_modifiers(value: Option<&Value>) -> Result<Vec<String>, AutomationError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let values = value
        .as_array()
        .filter(|values| values.len() <= 4)
        .ok_or_else(|| invalid("modifiers must be an array of at most four modifiers"))?;
    let mut result = Vec::new();
    for value in values {
        let key = value
            .as_str()
            .filter(|key| matches!(*key, "ctrl" | "shift" | "alt" | "meta"))
            .ok_or_else(|| invalid("modifiers support ctrl, shift, alt and meta"))?;
        if result.iter().any(|item| item == key) {
            return Err(invalid("modifiers must be unique"));
        }
        result.push(key.to_string());
    }
    Ok(result)
}

fn parse_drag_path(args: &Map<String, Value>) -> Result<Vec<(f64, f64)>, AutomationError> {
    let Some(value) = args.get("path") else {
        return Ok(Vec::new());
    };
    let anchors = value
        .as_array()
        .ok_or_else(|| invalid("path must be an array"))?;
    if anchors.len() > 32 {
        return Err(invalid("path permits at most 32 anchors"));
    }
    if anchors.is_empty() {
        return Ok(Vec::new());
    }
    if args.get("target") != args.get("to")
        || parse_fraction(args.get("fraction"))?.is_none()
        || parse_fraction(args.get("to_fraction"))?.is_none()
    {
        return Err(invalid(
            "drag paths require one observed surface and explicit endpoint fractions",
        ));
    }
    anchors
        .iter()
        .map(|anchor| {
            let anchor = anchor
                .as_object()
                .ok_or_else(|| invalid("path anchor must be an object"))?;
            only_keys(anchor, &["target", "locator", "fraction"])?;
            if anchor.get("target") != args.get("target")
                || anchor
                    .get("locator")
                    .is_some_and(|locator| Some(locator) != args.get("locator"))
            {
                return Err(invalid("path anchor must name the same observed surface"));
            }
            parse_fraction(anchor.get("fraction"))?
                .ok_or_else(|| invalid("path anchor requires an explicit fraction"))
        })
        .collect()
}

fn parse_fraction(value: Option<&Value>) -> Result<Option<(f64, f64)>, AutomationError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let object = value
                .as_object()
                .ok_or_else(|| invalid("fraction must be an object"))?;
            only_keys(object, &["fx", "fy"])?;
            let part = |name: &str| {
                object
                    .get(name)
                    .and_then(Value::as_f64)
                    .filter(|f| (0.0..=1.0).contains(f))
                    .ok_or_else(|| invalid("fraction.fx and fraction.fy must lie in 0..1"))
            };
            Ok(Some((part("fx")?, part("fy")?)))
        }
    }
}

/// A point inside the element, one pixel in from its edges so the hit lands
/// on the element rather than on its border.
fn point_in(bounds: Bounds, fraction: Option<(f64, f64)>) -> Result<(i32, i32), AutomationError> {
    if bounds.width <= 0 || bounds.height <= 0 {
        return Err(driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "target has no positive-area bounds",
        ));
    }
    let (fx, fy) = fraction.unwrap_or((0.5, 0.5));
    let along = |start: i32, size: i32, f: f64| {
        let offset = (f64::from(size) * f).round() as i32;
        start
            + if size < 3 {
                size / 2
            } else {
                offset.clamp(1, size - 2)
            }
    };
    Ok((
        along(bounds.x, bounds.width, fx),
        along(bounds.y, bounds.height, fy),
    ))
}

fn parse_keys(value: Option<&Value>) -> Result<Vec<String>, AutomationError> {
    let keys = value
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("keys must be an array"))?;
    if keys.is_empty() || keys.len() > 6 {
        return Err(invalid("keys must hold 1..6 names"));
    }
    keys.iter()
        .map(|key| {
            key.as_str()
                .filter(|key| {
                    !key.is_empty()
                        && key.len() <= 32
                        && key.chars().all(|c| c.is_ascii_alphanumeric())
                })
                .map(str::to_string)
                .ok_or_else(|| invalid("each key is a short alphanumeric name"))
        })
        .collect()
}

/// Chords a global key never presses: X's zap (Ctrl+Alt+Backspace), the
/// session's logout/lock shortcuts (Ctrl+Alt+Delete, Ctrl+Alt+L, Super+L).
fn refuse_reserved_chord(keys: &[String]) -> Result<(), AutomationError> {
    let lower: Vec<String> = keys.iter().map(|key| key.to_ascii_lowercase()).collect();
    let has = |names: &[&str]| lower.iter().any(|key| names.contains(&key.as_str()));
    let main = lower.last().map(String::as_str).unwrap_or_default();
    let ctrl_alt = has(&["ctrl", "control"]) && has(&["alt"]);
    let super_key = has(&["win", "super", "meta"]);
    if (ctrl_alt && matches!(main, "backspace" | "delete" | "l")) || (super_key && main == "l") {
        return Err(driver_error(
            "DRIVER.KEY_RESERVED",
            "Ctrl+Alt+Backspace, Ctrl+Alt+Delete, Ctrl+Alt+L and Super+L are never pressed",
        ));
    }
    Ok(())
}

/// Text for `paste`: 1..4096 characters, no NUL.
fn paste_text(value: Option<&Value>) -> Result<&str, AutomationError> {
    let text = bounded_text(value, true)?;
    if text.chars().count() > MAX_PASTE_CHARS {
        return Err(invalid("paste text is 1..4096 characters"));
    }
    Ok(text)
}

fn parse_bounds(value: Option<&Value>) -> Result<Bounds, AutomationError> {
    let value = value
        .and_then(Value::as_object)
        .ok_or_else(|| driver_error("DRIVER.ACTION_UNSUPPORTED", "target has no valid bounds"))?;
    let integer = |name| {
        value
            .get(name)
            .and_then(Value::as_i64)
            .and_then(|value| i32::try_from(value).ok())
            .ok_or_else(|| driver_error("DRIVER.ACTION_UNSUPPORTED", "target has no valid bounds"))
    };
    Ok(Bounds {
        x: integer("x")?,
        y: integer("y")?,
        width: integer("width")?,
        height: integer("height")?,
    })
}

// Publication may time out or be cancelled after the helper returned. Keep
// only the sanitized typing receipts, never the full backend reply.
fn with_typing_cleanup(
    mut error: AutomationError,
    action: Option<&str>,
    input: Option<&Map<String, Value>>,
) -> AutomationError {
    if let Some(input) =
        input.filter(|i| action == Some("type_text") && i.contains_key("keyboard_mapping"))
    {
        for key in ["keyboard_mapping", "input_progress"] {
            if let Some(value) = input.get(key) {
                error.details.insert(key.into(), value.clone());
            }
        }
    }
    error
}

fn remaining(deadline: Instant, post_dispatch: bool) -> Result<Duration, AutomationError> {
    let value = deadline.saturating_duration_since(Instant::now());
    if value.is_zero() {
        Err(timeout_error(post_dispatch))
    } else {
        Ok(value)
    }
}

fn timeout_error(post_dispatch: bool) -> AutomationError {
    driver_error("DRIVER.TIMEOUT", "request deadline elapsed")
        .with_retryable(!post_dispatch)
        .with_effect(if post_dispatch {
            "unknown"
        } else {
            "not_applied"
        })
        .with_detail(
            "phase",
            json!(if post_dispatch {
                "post_dispatch"
            } else {
                "before_dispatch"
            }),
        )
}

fn invalid(message: impl Into<String>) -> AutomationError {
    driver_error("DRIVER.INVALID_REQUEST", message)
}

fn multiline_unavailable() -> AutomationError {
    driver_error(
        "DRIVER.ACTION_UNSUPPORTED",
        "could not verify that the multiline editor is still writable",
    )
    .with_detail("dispatched", json!(false))
}

fn fill_conflict() -> AutomationError {
    driver_error(
        "DRIVER.FILL_CONFLICT",
        "editable text changed or could not be verified in full; review the field before replacing it",
    )
    .with_retryable(false)
    .with_detail("dispatched", json!(false))
}

fn stale(message: impl Into<String>) -> AutomationError {
    driver_error("DRIVER.STALE_SNAPSHOT", message)
}

fn driver_error(code: &str, message: impl Into<String>) -> AutomationError {
    AutomationError::new(code, message)
        .with_category("driver")
        .with_effect("not_applied")
}

fn target_schema() -> Value {
    json!({"type": "object", "required": ["snapshot_id", "revision", "node_id"], "properties": {"snapshot_id": {"type": "string", "minLength": 1}, "revision": {"type": "integer", "minimum": 1}, "node_id": {"type": "string", "minLength": 1}}, "additionalProperties": false})
}

fn locator_schema() -> Value {
    json!({"type": "object", "properties": {
        "role": {"type": "string", "maxLength": 256}, "name": {"type": "string", "maxLength": MAX_FIELD_CHARS},
        "description": {"type": ["string", "null"], "maxLength": MAX_FIELD_CHARS}, "value": {"type": ["string", "null"], "maxLength": MAX_FIELD_CHARS},
        "bus_name": {"type": "string", "maxLength": MAX_FIELD_CHARS}, "object_path": {"type": "string", "maxLength": MAX_FIELD_CHARS},
        "toolkit_name": {"type": "string", "maxLength": MAX_FIELD_CHARS},
        "attributes": {"type": "object", "minProperties": 1, "additionalProperties": {"type": "string", "maxLength": MAX_FIELD_CHARS}},
        "states": {"type": "object", "minProperties": 1, "properties": STATE_NAMES.iter().map(|name| ((*name).to_string(), json!({"type": ["boolean", "null"]}))).collect::<Map<_,_>>(), "additionalProperties": false},
        "actions": {"type": "array", "minItems": 1, "items": {"enum": WRITE_ACTIONS}, "uniqueItems": true}, "match": {"const": "exact"},
        "within": {"oneOf": [within_schema(), {"type": "array", "minItems": 1, "maxItems": MAX_WITHIN_CONTAINERS, "items": within_schema()}]}
    }, "additionalProperties": false, "minProperties": 1})
}

fn within_schema() -> Value {
    json!({"type": "object", "properties": {
        "name": {"type": "string", "minLength": 1, "maxLength": MAX_FIELD_CHARS},
        "role": {"type": "string", "minLength": 1, "maxLength": 256}
    }, "required": ["name"], "additionalProperties": false})
}

fn application_schema() -> Value {
    json!({"type": "object", "minProperties": 1, "properties": {"bus_name": {"type": "string", "maxLength": MAX_FIELD_CHARS}, "name": {"type": "string", "maxLength": MAX_FIELD_CHARS}, "process_id": {"type": "integer", "minimum": 0}, "toolkit_name": {"type": "string", "maxLength": MAX_FIELD_CHARS}}, "additionalProperties": false})
}

fn error_contracts(write: bool, locator: bool, capture: bool) -> Vec<Value> {
    let mut values = vec![
        (
            "DRIVER.INVALID_REQUEST",
            "动作参数无效。",
            false,
            "not_applied",
        ),
        (
            "DRIVER.UNAVAILABLE",
            "Linux AT-SPI 后端不可用。",
            false,
            "not_applied",
        ),
        (
            "DRIVER.ACTION_FAILED",
            "AT-SPI 原生操作失败。",
            false,
            "not_applied",
        ),
        ("DRIVER.TIMEOUT", "请求截止时间已到。", true, "not_applied"),
        (
            "DRIVER.CANCELLED",
            "调用已取消；已派发输入的效果可能未知。",
            false,
            if write { "unknown" } else { "not_applied" },
        ),
        (
            "DRIVER.OUTPUT_TOO_LARGE",
            "规范化响应超过线路限制。",
            false,
            "not_applied",
        ),
    ];
    if locator {
        values.extend([
            (
                "DRIVER.NOT_FOUND",
                "定位器没有匹配节点。",
                false,
                "not_applied",
            ),
            (
                "DRIVER.AMBIGUOUS",
                "定位器匹配多个节点。",
                false,
                "not_applied",
            ),
            (
                "DRIVER.STALE_SNAPSHOT",
                "快照目标已不再是当前版本。",
                false,
                "not_applied",
            ),
            (
                "DRIVER.SNAPSHOT_TRUNCATED",
                "有界快照无法证明唯一性。",
                false,
                "not_applied",
            ),
        ]);
    }
    if write || capture {
        values.extend([
            (
                "DRIVER.POINT_NOT_PROVEN",
                "中心点命中无法确认属于目标子树，未发送输入。",
                false,
                "not_applied",
            ),
            (
                "DRIVER.ACTION_UNSUPPORTED",
                "目标缺少所需 AT-SPI 接口。",
                false,
                "not_applied",
            ),
            (
                "DRIVER.PROTECTED_ELEMENT",
                "目标是受保护元素。",
                false,
                "not_applied",
            ),
        ]);
    }
    if write {
        values.push((
            "DRIVER.HELPER_INCOMPATIBLE",
            "Linux XTest helper 协议或所需能力不兼容；请从同一源码重新构建安装 helper。",
            false,
            "not_applied",
        ));
    }
    if write {
        values.push((
            "DRIVER.UNKNOWN_EFFECT",
            "原生动作可能已生效。",
            false,
            "unknown",
        ));
    }
    if capture {
        values.extend([
            (
                "DRIVER.CAPTURE_FAILED",
                "X11 目标截图失败。",
                false,
                "not_applied",
            ),
            (
                "DRIVER.ARTIFACT_IPC",
                "截图 artifact 传输失败。",
                false,
                "not_applied",
            ),
        ]);
    }
    values.into_iter().map(|(code, description, retryable, effect)| json!({"code": code, "description": description, "retryable": retryable, "effect": effect, "data_schema": {"type": "object"}})).collect()
}

#[allow(clippy::too_many_arguments)]
fn contract(
    description: &str,
    effect: &str,
    category: &str,
    level: &str,
    permissions: &[&str],
    input: Value,
    output: Value,
    write: bool,
    locator: bool,
) -> Value {
    json!({"contract_major": 1, "description": description, "effect": {"default_class": effect}, "risk": {"category": category, "level": level}, "permissions": permissions, "input_schema": input, "output_schema": output, "errors": error_contracts(write, locator, false)})
}

fn manifest_document() -> Value {
    let common_write = || json!({"type": "object", "required": ["target", "locator"], "properties": {"target": target_schema(), "locator": locator_schema()}, "additionalProperties": false});
    let write_output = || json!({"type": "object", "required": ["ok", "action", "resolved"], "properties": {"ok": {"const": true}, "action": {"enum": WRITE_ACTIONS}, "resolved": target_schema(), "backend_result": {}}, "additionalProperties": false});
    let mut actions = Map::new();
    actions.insert("read_table".into(), contract(
        "读取已观察且再次验证的 AT-SPI Table 中指定列。",
        "read_only", "observe", "low", &["desktop.observe"],
        json!({"type":"object","additionalProperties":false,"required":["target","locator","columns"],
            "properties":{"target":target_schema(),"locator":locator_schema(),
                "columns":{"type":"array","items":{"type":"string","minLength":1,"maxLength":256},"minItems":1,"maxItems":32,"uniqueItems":true},
                "max_characters":{"type":"integer","minimum":500,"maximum":200000}}}),
        json!({"type":"object","additionalProperties":false,"required":["scope","records","row_count","truncated","truncation_reasons"],
            "properties":{"scope":{"const":"atspi_table_rows"},"row_count":{"type":"integer","minimum":0},
                "records":{"type":"array","maxItems":500,"items":{"type":"object","additionalProperties":{"type":"string"}}},
                "truncated":{"type":"boolean"},"truncation_reasons":{"type":"array","items":{"type":"string"}}}}),
        false, true,
    ));
    actions.insert("inspect_session".into(), contract("返回不含应用内容的当前 AT-SPI backend 与桌面会话类型。", "read_only", "observe", "low", &["desktop.observe"], json!({"type": "object", "additionalProperties": false}), json!({"type": "object", "required": ["backend", "session_type", "desktop"], "properties": {"backend": {"type": "string", "maxLength": 128}, "session_type": {"type": ["string", "null"], "maxLength": 128}, "desktop": {"type": ["string", "null"], "maxLength": 256}}, "additionalProperties": false}), false, false));
    actions["inspect_session"]["output_schema"]["properties"]["input_helper"] =
        json!({"type": ["object", "null"]});
    actions["inspect_session"]["sensitivity"] =
        json!({"input": "public", "output": "public", "error": "public"});
    actions["inspect_session"]["durability"] = json!({"checkpoint_fields": {
        "backend": {"pointer": "/backend", "schema": {"type": "string", "maxLength": 128}},
        "session_type": {"pointer": "/session_type", "schema": {"type": ["string", "null"], "maxLength": 128}},
        "desktop": {"pointer": "/desktop", "schema": {"type": ["string", "null"], "maxLength": 256}}
    }});
    actions.insert("list_applications".into(), contract("通过 AT-SPI desktop 根节点枚举当前会话的桌面应用。", "read_only", "observe", "low", &["desktop.observe"], json!({"type": "object", "additionalProperties": false}), json!({"type": "object", "required": ["session", "backend", "applications"], "properties": {"session": {"type": "object"}, "backend": {"type": "string"}, "applications": {"type": "array", "items": {"type": "object"}}}, "additionalProperties": false}), false, false));
    let mut snapshot_output = json!({"type": "object", "required": ["snapshot_id", "revision", "session", "backend", "application", "nodes", "truncated", "truncation_reasons"], "properties": {"snapshot_id": {"type": "string"}, "revision": {"type": "integer", "minimum": 1}, "session": {"type": "object"}, "backend": {"type": "string"}, "application": {"type": "object"}, "nodes": {"type": "array", "items": {"type": "object"}}, "truncated": {"type": "boolean"}, "truncation_reasons": {"type": "array", "items": {"type": "object"}, "maxItems": 32}}, "additionalProperties": false});
    snapshot_output["properties"]["metadata"] = json!({"type": "object", "properties": {"input_helper": {"type": ["object", "null"]}}, "additionalProperties": false});
    actions.insert("snapshot".into(), contract("抓取一个精确应用选择器对应的有界 AT-SPI 可访问性树。", "read_only", "observe", "low", &["desktop.observe"], json!({"type": "object", "required": ["application"], "properties": {"application": application_schema(), "max_depth": {"type": "integer", "minimum": 0, "maximum": MAX_DEPTH}, "max_nodes": {"type": "integer", "minimum": 1, "maximum": MAX_NODES}}, "additionalProperties": false}), snapshot_output.clone(), false, false));
    let mut scoped_output = snapshot_output;
    scoped_output["properties"]["scope_id"] = json!({"type": "string", "minLength": 1});
    scoped_output["properties"]["scope_revision"] = json!({"type": "integer", "minimum": 1});
    scoped_output["required"]
        .as_array_mut()
        .unwrap()
        .extend([json!("scope_id"), json!("scope_revision")]);
    actions.insert("snapshot_scope".into(), contract("重新验证已观察目标并抓取其有界子树及命中校验所需祖先；可用当前 scope_id 刷新同一范围。", "read_only", "observe", "low", &["desktop.observe"], json!({"type": "object", "properties": {"target": target_schema(), "locator": locator_schema(), "scope_id": {"type": "string", "minLength": 1}, "application": application_schema(), "max_depth": {"type": "integer", "minimum": 0, "maximum": MAX_DEPTH}, "max_nodes": {"type": "integer", "minimum": 1, "maximum": MAX_NODES}}, "oneOf": [{"required": ["target", "locator"], "not": {"anyOf": [{"required": ["scope_id"]}, {"required": ["application"]}]}}, {"required": ["scope_id", "application"], "not": {"anyOf": [{"required": ["target"]}, {"required": ["locator"]}]}}], "additionalProperties": false}), scoped_output, false, true));
    actions["snapshot"]["errors"].as_array_mut().unwrap().extend([
        json!({"code": "DRIVER.NOT_FOUND", "description": "定位器没有匹配节点。", "retryable": false, "effect": "not_applied", "data_schema": {"type": "object"}}),
        json!({"code": "DRIVER.AMBIGUOUS", "description": "定位器匹配多个节点。", "retryable": false, "effect": "not_applied", "data_schema": {"type": "object"}}),
    ]);
    actions.insert("find".into(), contract("在当前完整快照中解析仅支持精确匹配的定位器。", "read_only", "observe", "low", &["desktop.observe"], json!({"type": "object", "required": ["snapshot_id", "revision", "locator"], "properties": {"snapshot_id": {"type": "string", "minLength": 1}, "revision": {"type": "integer", "minimum": 1}, "locator": locator_schema()}, "additionalProperties": false}), json!({"type": "object", "required": ["target", "node"], "properties": {"target": target_schema(), "node": {"type": "object"}}, "additionalProperties": false}), false, true));
    for (name, effect, category, level, description) in [
        (
            "focus",
            "contextual",
            "navigate",
            "medium",
            "重新验证目标后调用 AT-SPI Component.grab_focus。",
        ),
        (
            "invoke",
            "non_idempotent",
            "modify",
            "high",
            "重新验证目标后调用 AT-SPI Action.do_action。",
        ),
        (
            "toggle",
            "non_idempotent",
            "modify",
            "high",
            "重新验证 GTK3 目标及 checked 状态后，精确调用名为 click 的 AT-SPI 动作。",
        ),
        (
            "expand",
            "idempotent",
            "modify",
            "medium",
            "重新验证 GTK3 目标后，在需要时精确调用名为 activate 的 AT-SPI 动作以展开。",
        ),
        (
            "collapse",
            "idempotent",
            "modify",
            "medium",
            "重新验证 GTK3 目标后，在需要时精确调用名为 activate 的 AT-SPI 动作以折叠。",
        ),
    ] {
        actions.insert(
            name.into(),
            contract(
                description,
                effect,
                category,
                level,
                &["desktop.observe", "desktop.input"],
                common_write(),
                write_output(),
                true,
                true,
            ),
        );
    }
    actions.insert("select".into(), contract(
        "按完整的已观察标签选择 X11 GTK 3 组合框中唯一可用的选项，不打开菜单。",
        "idempotent", "modify", "medium", &["desktop.observe", "desktop.input"],
        json!({"type":"object", "required":["target","locator","option"], "additionalProperties":false,
            "properties":{"target":target_schema(), "locator":locator_schema(), "option":{"type":"string","minLength":1,"maxLength":selection::MAX_OPTION}}}),
        write_output(), true, true,
    ));
    actions.insert("check".into(), contract(
        "复核 X11 上 GTK 3 或 Qt 5 复选框的已观察状态，按需执行一次 AT-SPI 动作并回读。",
        "idempotent", "modify", "medium", &["desktop.observe", "desktop.input"],
        json!({"type":"object", "required":["target","locator","checked"], "additionalProperties":false,
            "properties":{"target":target_schema(), "locator":locator_schema(), "checked":{"type":"boolean"}}}),
        write_output(), true, true,
    ));
    for (name, description, min_length) in [
        (
            "set_text",
            "重新验证目标后调用 AT-SPI EditableText.set_text_contents。",
            0,
        ),
        (
            "type_text",
            "重新验证并聚焦目标后，通过受限 KDE/X11 XTest helper 显式输入普通 UTF-8 文本。",
            1,
        ),
    ] {
        actions.insert(name.into(), contract(description, "contextual", "input", "high", &["desktop.observe", "desktop.input"], json!({"type": "object", "required": ["target", "locator", "text"], "properties": {"target": target_schema(), "locator": locator_schema(), "text": {"type": "string", "minLength": min_length, "maxLength": if name == "type_text" { MAX_TYPE_TEXT_CHARS } else { MAX_FIELD_CHARS }}}, "additionalProperties": false}), write_output(), true, true));
        if name == "set_text" {
            actions[name]["input_schema"]["properties"]["require_unchanged"] = json!({
                "type": "boolean",
                "description": "Require a complete unchanged observation before replacement."
            });
            actions[name]["input_schema"]["properties"]["text"]
                .as_object_mut()
                .unwrap()
                .remove("minLength");
        } else {
            actions[name]["input_schema"]["properties"]["mode"] =
                json!({"type": ["string", "null"], "enum": ["unicode", "keys", null]});
            actions[name]["input_schema"]["properties"]["input_timing"] = typing_options_schema();
            actions[name]["description"] = json!(
                "重新验证并聚焦目标后输入；unicode 为默认普通文本路径，keys 使用现有布局键位参与输入法组合，不保证提交文本等于键串。"
            );
        }
    }
    actions.insert("secret_input".into(), contract(
        "仅供服务器绑定 secret 的专用入口；重新验证 protected editable 后替换，不使用剪贴板，不返回值或长度。",
        "contextual", "input", "high", &["desktop.observe", "desktop.input"],
        json!({"type": "object", "required": ["target", "locator", "text"], "properties": {"target": target_schema(), "locator": locator_schema(), "text": {"type": "string", "maxLength": 1024}}, "additionalProperties": false}),
        write_output(), true, true,
    ));
    actions["secret_input"]["sensitivity"] =
        json!({"input": "sensitive", "output": "public", "error": "public"});
    actions.insert("pointer_click".into(), contract("重新验证目标与中心点命中后执行左键单击；支持 KDE/X11 XTest、Wayland Qt Widgets 和启用定向输入的 GTK 3 按钮与绘图区。", "non_idempotent", "modify", "high", &["desktop.observe", "desktop.input"], json!({"type": "object", "required": ["target", "locator"], "properties": {"target": target_schema(), "locator": locator_schema(), "button": {"enum": ["left"]}, "position": {"enum": ["center"]}}, "additionalProperties": false}), write_output(), true, true));
    let point_input = |extra: Value, required: &[&str]| {
        let mut properties = json!({"target": target_schema(), "locator": locator_schema()});
        properties
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let mut all = vec!["target", "locator"];
        all.extend_from_slice(required);
        json!({"type": "object", "required": all, "properties": properties, "additionalProperties": false})
    };
    let fraction = json!({"type": "object", "required": ["fx", "fy"], "properties": {"fx": {"type": "number", "minimum": 0, "maximum": 1}, "fy": {"type": "number", "minimum": 0, "maximum": 1}}, "additionalProperties": false});
    let button = json!({"enum": ["left", "middle", "right"]});
    actions.insert("pointer_gesture".into(), contract("重新验证目标和比例位置的命中后，按节点公布的模式执行单击、双击、滚轮或悬停。Wayland GTK 3 支持已验证控件上的无修饰左键单击和滚轮。", "non_idempotent", "modify", "high", &["desktop.observe", "desktop.input"], point_input(json!({"button": button, "count": {"enum": [1, 2]}, "fraction": fraction, "scroll": {"type": "object", "required": ["direction"], "properties": {"direction": {"enum": ["up", "down", "left", "right"]}, "notches": {"type": "integer", "minimum": 1, "maximum": 30}}, "additionalProperties": false}, "hover_ms": {"type": "integer", "minimum": 1, "maximum": 5000}}), &[]), write_output(), true, true));
    actions["pointer_gesture"]["input_schema"]["properties"]["input_timing"] = json!({
        "type":"object","additionalProperties":false,"properties":{
            "seed":{"type":"integer","minimum":0,"maximum":u32::MAX},
            "speed":{"type":"number","minimum":aad_platform::input_timing::MIN_CLICK_SPEED,"maximum":aad_platform::input_timing::MAX_CLICK_SPEED,"default":1}
        }
    });
    actions.insert("drag".into(), contract("分别重新验证起点与终点后执行拖拽。KDE/X11 使用 XTest helper；Wayland Qt Widgets 要求两个端点和直线路径均命中同一控件。", "non_idempotent", "modify", "high", &["desktop.observe", "desktop.input"], point_input(json!({"to": target_schema(), "to_locator": locator_schema(), "button": button, "fraction": fraction, "to_fraction": fraction}), &["to", "to_locator"]), write_output(), true, true));
    // Human-like drag timing shares the click timing object. It only applies to
    // one unmodified left drag whose endpoints are in the same window, and it
    // cannot be combined with an explicit path (the curve replaces the path).
    actions["drag"]["input_schema"]["properties"]["input_timing"] = json!({
        "type":"object","additionalProperties":false,"properties":{
            "seed":{"type":"integer","minimum":0,"maximum":u32::MAX},
            "speed":{"type":"number","minimum":0.5,"maximum":2,"default":1}
        }
    });
    actions["drag"]["description"] = json!(
        "分别重新验证起点与终点后执行拖拽。KDE/X11 使用 XTest helper；Wayland Qt Widgets 要求两个端点和直线路径均命中同一控件。input_timing 仅用于同一窗口内、无修饰的左键拖拽，不能与 path 同时使用。"
    );
    actions.insert("key_chord".into(), contract("重新验证元素后向其发送组合键；KDE/X11 验证原生焦点，Wayland Qt Widgets 需要已聚焦的元素和显式启用的窗口定向输入。", "non_idempotent", "input", "high", &["desktop.observe", "desktop.input"], point_input(json!({"keys": {"type": "array", "minItems": 1, "maxItems": 6, "items": {"type": "string", "minLength": 1, "maxLength": 32}}}), &["keys"]), write_output(), true, true));
    for name in ["pointer_gesture", "drag"] {
        actions[name]["input_schema"]["properties"]["modifiers"] = json!({"type": "array", "maxItems": 4, "uniqueItems": true, "items": {"enum": ["ctrl", "shift", "alt", "meta"]}});
    }
    actions["drag"]["input_schema"]["properties"]["path"] = json!({
        "type": "array", "maxItems": 32,
        "items": {"type": "object", "required": ["target", "fraction"],
            "properties": {"target": target_schema(), "locator": locator_schema(), "fraction": fraction},
            "additionalProperties": false}
    });
    for name in ["pointer_gesture", "drag", "key_chord"] {
        actions[name]["input_schema"]["properties"]["hold_ms"] =
            json!({"type": "integer", "minimum": 1, "maximum": 5000});
    }
    for (name, description) in [
        (
            "minimize",
            "重新验证顶层窗口 frame 后，经 X11 helper 向窗口管理器发 ICCCM WM_CHANGE_STATE（XIconifyWindow），等待（有上限）_NET_WM_STATE_HIDDEN / IconicState 真的出现。",
        ),
        (
            "maximize",
            "重新验证顶层窗口 frame 后，经 EWMH _NET_WM_STATE 请求最大化，等待两个 MAXIMIZED 状态出现。",
        ),
        (
            "restore",
            "最小化时经 _NET_ACTIVE_WINDOW 还原、最大化时移除 MAXIMIZED 状态，等待状态真的改变。",
        ),
        (
            "close_window",
            "经 EWMH _NET_CLOSE_WINDOW 请求窗口管理器关闭窗口（应用可能先询问），等待窗口消失。",
        ),
        (
            "activate",
            "经 EWMH _NET_ACTIVE_WINDOW 请求激活窗口，等待 _NET_ACTIVE_WINDOW 指向它。",
        ),
    ] {
        actions.insert(
            name.into(),
            contract(
                description,
                if name == "close_window" {
                    "non_idempotent"
                } else {
                    "idempotent"
                },
                "modify",
                "high",
                &["desktop.observe", "desktop.input"],
                common_write(),
                write_output(),
                true,
                true,
            ),
        );
    }
    actions.insert("paste".into(), contract("重新验证并聚焦可编辑、非受保护目标后，由 X11 helper 持有 CLIPBOARD、只向目标进程提供文字并发送 Ctrl+V，之后尽力恢复原剪贴板。", "contextual", "input", "high", &["desktop.observe", "desktop.input"], json!({"type": "object", "required": ["target", "locator", "text"], "properties": {"target": target_schema(), "locator": locator_schema(), "text": {"type": "string", "minLength": 1, "maxLength": MAX_PASTE_CHARS}}, "additionalProperties": false}), write_output(), true, true));
    let mut clipboard = contract(
        "读取 X11 CLIPBOARD 选区的文字（只读、有上限）；带 x-kde-passwordManagerHint 的内容拒绝。",
        "read_only",
        "observe",
        "high",
        &["desktop.clipboard_read"],
        json!({"type": "object", "properties": {"max_characters": {"type": "integer", "minimum": 1, "maximum": MAX_CLIPBOARD_CHARS}}, "additionalProperties": false}),
        json!({"type": "object", "required": ["has_text", "text", "characters", "truncated"], "properties": {"has_text": {"type": "boolean"}, "text": {"type": ["string", "null"]}, "characters": {"type": "integer", "minimum": 0}, "truncated": {"type": "boolean"}}, "additionalProperties": false}),
        false,
        false,
    );
    clipboard["sensitivity"] = json!({"input": "public", "output": "sensitive", "error": "public"});
    actions.insert("clipboard_read".into(), clipboard);
    actions.insert("global_key".into(), contract("不锚定任何元素，经 X11 helper 在当前焦点处按下组合键；拒绝 Ctrl+Alt+Backspace/Delete/L 与 Super+L。", "non_idempotent", "input", "high", &["desktop.input"], json!({"type": "object", "required": ["keys"], "properties": {"keys": {"type": "array", "minItems": 1, "maxItems": 6, "items": {"type": "string", "minLength": 1, "maxLength": 32}}}, "additionalProperties": false}), json!({"type": "object"}), true, false));
    let capture_id = json!({"type": "object", "required": ["capture_id"], "properties": {"capture_id": {"type": "string", "minLength": 1, "maxLength": 64}}, "additionalProperties": false});
    actions.insert("watch".into(), contract("开始记录本人在一个应用里的点击、滚轮、组合键、文本修改和勾选（AT-SPI 事件 + XRecord），只读，不注入输入。", "idempotent", "observe", "medium", &["desktop.observe"], json!({"type": "object", "required": ["application"], "properties": {"application": {"type": "object"}}, "additionalProperties": false}), json!({"type": "object"}), false, false));
    actions.insert(
        "collect".into(),
        contract(
            "取走上次以来记录到的原始交互事件。",
            "read_only",
            "observe",
            "low",
            &["desktop.observe"],
            capture_id.clone(),
            json!({"type": "object"}),
            false,
            false,
        ),
    );
    actions.insert(
        "release".into(),
        contract(
            "停止记录并结束输入监听 helper。",
            "idempotent",
            "observe",
            "low",
            &["desktop.observe"],
            capture_id,
            json!({"type": "object"}),
            false,
            false,
        ),
    );
    let capture_provenance = json!({"type": "object", "required": ["capture_method", "snapshot_id", "revision", "node_id", "application_process_id", "format", "mime_type", "target_process_id", "target_window", "target_top_level_window", "root_window", "bounds", "root_size", "cursor_included", "occlusion_checked", "same_euid_verified", "scene_stable"], "properties": {
        "capture_method": {"const": "x11_root_xgetimage"}, "snapshot_id": {"type": "string", "minLength": 1}, "revision": {"type": "integer", "minimum": 1}, "node_id": {"type": "string", "minLength": 1}, "application_process_id": {"type": "integer", "minimum": 1},
        "format": {"const": "png"}, "mime_type": {"const": "image/png"}, "target_process_id": {"type": "integer", "minimum": 1}, "target_window": {"type": "integer", "minimum": 1}, "target_top_level_window": {"type": "integer", "minimum": 1}, "root_window": {"type": "integer", "minimum": 1},
        "bounds": {"type": "object", "required": ["x", "y", "width", "height"], "properties": {"x": {"type": "integer"}, "y": {"type": "integer"}, "width": {"type": "integer", "minimum": 1}, "height": {"type": "integer", "minimum": 1}}, "additionalProperties": false},
        "root_size": {"type": "object", "required": ["width", "height"], "properties": {"width": {"type": "integer", "minimum": 1}, "height": {"type": "integer", "minimum": 1}}, "additionalProperties": false},
        "cursor_included": {"const": false}, "occlusion_checked": {"const": true}, "same_euid_verified": {"const": true}, "scene_stable": {"const": true}
    }, "additionalProperties": false});
    let mut capture = contract(
        "重新验证精确 AT-SPI 目标后，经固定 X11 helper 截取其 fresh screen bounds；仅输出 host 托管 PNG artifact 与可审计 provenance。",
        "read_only",
        "observe",
        "medium",
        &["desktop.observe", "desktop.capture"],
        json!({"type": "object", "required": ["target", "locator", "format"], "properties": {"target": target_schema(), "locator": locator_schema(), "format": {"const": "png"}}, "additionalProperties": false}),
        json!({"type": "object", "required": ["frame", "provenance"], "properties": {"frame": {"type": "object"}, "provenance": capture_provenance}, "additionalProperties": false}),
        false,
        true,
    );
    capture["artifacts"] = json!({"outputs": {"frame": {"pointer": "/frame", "media_types": ["image/png"], "max_size_bytes": 64 * 1024 * 1024}}});
    capture["errors"] = json!(error_contracts(false, true, true));
    capture["sensitivity"] = json!({"input": "public", "output": "sensitive", "error": "public"});
    actions.insert("capture_target".into(), capture);
    let mut inline = contract(
        "与 capture_target 相同的重新验证、保护与遮挡检查后，按 fresh screen bounds 截图，直接返回 base64 PNG（供控制会话 capture）。",
        "read_only",
        "observe",
        "medium",
        &["desktop.observe", "desktop.capture"],
        json!({"type": "object", "required": ["target", "locator"], "properties": {"target": target_schema(), "locator": locator_schema()}, "additionalProperties": false}),
        json!({"type": "object", "required": ["format", "data", "width", "height", "clipped", "node_id", "provenance"], "properties": {"format": {"const": "png"}, "data": {"type": "string"}, "width": {"type": "integer", "minimum": 1}, "height": {"type": "integer", "minimum": 1}, "clipped": {"type": "boolean"}, "node_id": {"type": "string"}, "provenance": {"type": "object"}}, "additionalProperties": false}),
        false,
        true,
    );
    inline["errors"] = json!(error_contracts(false, true, true));
    inline["sensitivity"] = json!({"input": "public", "output": "sensitive", "error": "public"});
    actions.insert("capture".into(), inline);
    json!({"apiVersion": "ai-auto-desktop.dev/v1alpha1", "kind": "CapabilityManifest", "metadata": {"name": PROVIDER_NAME, "version": PROVIDER_VERSION, "description": "Linux 原生 AT-SPI 语义桌面驱动。"}, "actions": actions, "runtime": {"kind": "builtin", "protocol": "rust-provider-v1", "platforms": ["linux"]}})
}

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::file_dialog::GtkFileDialog;
#[cfg(target_os = "linux")]
pub(crate) use linux::gtk4_picker::Gtk4Picker;
#[cfg(target_os = "linux")]
pub(crate) use linux::kde_picker::KdeDialog;
#[cfg(target_os = "linux")]
pub use linux::{
    check_x11_timed_click_support, check_x11_timed_drag_support, check_x11_timed_scroll_support,
    require_x11_keyboard_features, require_x11_timed_typing_features,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone, Default)]
    struct FakeBackend {
        captures: Arc<AtomicUsize>,
        scoped_captures: Arc<AtomicUsize>,
        pixel_captures: Arc<AtomicUsize>,
        writes: Arc<AtomicUsize>,
        cancellation: Option<CancellationToken>,
        cancel_in_capture: bool,
        cancel_in_write: bool,
        late_write_success: bool,
        uncertain_write_failure: bool,
        subscription_lifetime: Arc<()>,
        changed: bool,
        duplicate: bool,
        alias: bool,
        replaced: bool,
        truncated: bool,
        scoped_truncated: bool,
        scope_context: bool,
        focus_context: bool,
        visibility_recovery: bool,
        refused_input: bool,
        secret_protected: bool,
        secret_editable: bool,
        secret_loses_protection: bool,
        secret_failure: bool,
        checkbox: Option<[Option<bool>; 2]>,
        combo: Option<&'static str>,
        draft: Option<[(Option<&'static str>, bool); 2]>,
        late_edit: bool,
        gtk3_multiline: [bool; 2],
        hit_chain: u8,
        path_supported: bool,
        scroll_supported: bool,
        scroll_failure: u8,
        scroll_metadata: Option<(Option<String>, Option<String>)>,
        scroll_metadata_changed: bool,
        scroll_proof_purposes: Arc<Mutex<Vec<CapturePurpose>>>,
        path_changed_after: usize,
        path_window_visibility: u8,
        drag_windows: bool,
        /// One bound frame with a draggable source row and destination slot.
        timed_drag_windows: bool,
        timed_drag_supported: bool,
        move_drag_destination: bool,
        capture_only_target: bool,
        cancel_in_window_capture: bool,
        cross_supported: bool,
        /// Containers above the target, which is then `n{depth}`.
        depth: usize,
        /// Two named panels, each holding a button with the same name.
        panels: bool,
        /// How the panel fixture changes after its first capture.
        panels_change: Option<&'static str>,
    }

    impl FakeBackend {
        fn application() -> Map<String, Value> {
            Map::from_iter([
                ("bus_name".into(), json!(":1.42")),
                ("object_path".into(), json!("/org/a11y/app")),
                ("name".into(), json!("Fixture")),
                ("process_id".into(), json!(4242)),
                ("toolkit_name".into(), json!("gtk")),
                ("toolkit_version".into(), json!("3.24")),
            ])
        }

        fn node(&self, object_path: &str) -> BackendNode {
            let changed = self.changed && self.captures.load(Ordering::SeqCst) > 1;
            let mut node = BackendNode {
                native: NativeRef {
                    bus_name: ":1.42".into(),
                    object_path: object_path.into(),
                },
                parent_index: None,
                role: "push button".into(),
                name: Some("Save".into()),
                description: Some("Save the document".into()),
                value: None,
                attributes: BTreeMap::from_iter([("automation-id".into(), "save".into())]),
                states: BTreeMap::from_iter([
                    ("enabled".into(), Some(true)),
                    ("visible".into(), Some(true)),
                    ("showing".into(), Some(true)),
                    ("focusable".into(), Some(true)),
                    ("sensitive".into(), Some(true)),
                    (
                        "protected".into(),
                        Some(
                            self.secret_protected
                                && !(self.secret_loses_protection
                                    && self.captures.load(Ordering::SeqCst) > 1),
                        ),
                    ),
                    ("editable".into(), Some(self.secret_editable)),
                ]),
                bounds: Some(Bounds {
                    x: if (self.scroll_failure == 1
                        && self.writes.load(Ordering::SeqCst) > 0
                        && object_path == "/org/a11y/save")
                        || (self.path_changed_after > 0
                            && self.captures.load(Ordering::SeqCst) >= self.path_changed_after)
                    {
                        11
                    } else {
                        10
                    },
                    y: 20,
                    width: 40,
                    height: 20,
                }),
                actions: vec![
                    "focus".into(),
                    "invoke".into(),
                    "pointer_click".into(),
                    "pointer_gesture".into(),
                    "drag".into(),
                    "key_chord".into(),
                    "minimize".into(),
                    "paste".into(),
                    "secret_input".into(),
                    "set_text".into(),
                    "type_text".into(),
                ],
                provenance: Map::from_iter([
                    (
                        "visibility_recovery".into(),
                        if self.visibility_recovery {
                            json!("focused_qt_keyboard")
                        } else {
                            Value::Null
                        },
                    ),
                    ("bus_name".into(), json!(":1.42")),
                    ("object_path".into(), json!(object_path)),
                    (
                        "accessible_id".into(),
                        json!(if changed { "replacement" } else { "save" }),
                    ),
                    ("application_name".into(), json!("Fixture")),
                    ("toolkit_name".into(), json!("gtk")),
                    ("process_id".into(), json!(4242)),
                    ("value_redacted".into(), json!(false)),
                    ("coordinate_space".into(), json!("screen")),
                ]),
            };
            if object_path == "/org/a11y/save" {
                if self.combo.is_some() {
                    node.role = "combo_box".into();
                }
                if let Some(drafts) = self.draft {
                    let fresh = self.captures.load(Ordering::SeqCst) > 1;
                    let (value, complete) = drafts[usize::from(fresh)];
                    node.role = "text".into();
                    node.states.insert("editable".into(), Some(true));
                    node.states.insert(
                        "gtk3_multiline".into(),
                        Some(self.gtk3_multiline[usize::from(fresh)]),
                    );
                    node.value = value.map(String::from);
                    node.provenance
                        .insert("complete_text".into(), json!(complete));
                }
                if let Some(states) = self.checkbox {
                    let fresh = self.captures.load(Ordering::SeqCst) > 1;
                    node.role = "check box".into();
                    node.actions.push("check".into());
                    node.states
                        .insert("checked".into(), states[usize::from(fresh)]);
                    node.provenance
                        .insert("native_action_name".into(), json!("click"));
                }
                if let Some((description, value)) = &self.scroll_metadata {
                    node.description = description.clone();
                    node.value = value.clone();
                }
                if self.scroll_metadata_changed && self.writes.load(Ordering::SeqCst) > 0 {
                    node.description = Some("Changed description".into());
                    node.value = Some("Changed value".into());
                    node.actions.retain(|action| action != "invoke");
                }
            }
            if self.writes.load(Ordering::SeqCst) > 0 && object_path == "/org/a11y/save" {
                match self.scroll_failure {
                    4 => {
                        node.states.insert("protected".into(), Some(true));
                    }
                    5 => {
                        node.actions.retain(|action| action != "pointer_gesture");
                    }
                    6 => {
                        node.states.insert("enabled".into(), Some(false));
                    }
                    _ => {}
                }
            }
            node
        }

        /// Two named panels with a same-named button in each. Later captures
        /// can rename a panel, move a button out of its panel, replace the
        /// panel's native object or add a second same-named container/leaf.
        fn panel_snapshot(&self) -> BackendSnapshot {
            let changed = self.captures.load(Ordering::SeqCst) > 1;
            let panel = |path: &str, role: &str, name: &str, parent: Option<usize>| {
                let mut node = self.node(path);
                node.role = role.into();
                node.name = Some(name.into());
                node.description = None;
                node.attributes.clear();
                node.parent_index = parent;
                node.provenance.insert("accessible_id".into(), json!(path));
                node
            };
            let mut application = self.node("/panels/app");
            application.role = "application".into();
            application.name = Some("Fixture".into());
            application.bounds = None;
            application.parent_index = None;
            application
                .provenance
                .insert("accessible_id".into(), json!("/panels/app"));
            let filler = panel("/panels/filler", "filler", "Fixture", Some(0));
            let sales = panel("/panels/sales", "panel", "销售面板", Some(1));
            let mut stock = panel("/panels/stock", "panel", "库存面板", Some(1));
            let sales_button = panel("/panels/sales/detail", "push button", "详情", Some(2));
            let mut stock_button = panel("/panels/stock/detail", "push button", "详情", Some(3));
            if changed {
                match self.panels_change {
                    Some("rename") => stock.name = Some("库存面板（改）".into()),
                    Some("move") => stock_button.parent_index = Some(2),
                    Some("replace") => {
                        stock.native.object_path = "/panels/stock-2".into();
                        stock
                            .provenance
                            .insert("object_path".into(), json!("/panels/stock-2"));
                    }
                    _ => {}
                }
            }
            let mut nodes = vec![
                application,
                filler,
                sales,
                stock,
                sales_button,
                stock_button,
            ];
            if changed && self.panels_change == Some("extra_container") {
                nodes.push(panel("/panels/stock-2", "panel", "库存面板", Some(1)));
            }
            if changed && self.panels_change == Some("extra_leaf") {
                nodes.push(panel(
                    "/panels/stock/detail-2",
                    "push button",
                    "详情",
                    Some(3),
                ));
            }
            BackendSnapshot {
                application: Self::application(),
                nodes,
                truncated: false,
                truncation_reasons: vec![],
                qt_x11_windows: None,
            }
        }
    }

    impl AtspiBackend for FakeBackend {
        fn observed_combos(
            &self,
            snapshot: &BackendSnapshot,
            _: Instant,
        ) -> Result<BTreeMap<usize, Combo>, AutomationError> {
            let Some(case) = self.combo else {
                return Ok(BTreeMap::new());
            };
            let native = |path: &str| NativeRef {
                bus_name: ":1.42".into(),
                object_path: path.into(),
            };
            let mut combo = Combo {
                process_id: 4242,
                parents: vec![native("/frame"), native("/org/a11y/app")],
                target: snapshot.nodes[0].native.clone(),
                menu: native("/menu"),
                rows: ["Small", "Large", "Repeat", "Repeat", "Disabled"]
                    .iter()
                    .enumerate()
                    .map(|(i, name)| selection::Row {
                        native: native(&format!("/item/{i}")),
                        label: (*name).into(),
                        enabled: i < 3,
                    })
                    .collect(),
                current: native("/item/0"),
            };
            if self.captures.load(Ordering::SeqCst) > 1 {
                match case {
                    "selection" => combo.current = native("/item/1"),
                    "new_item" => combo.rows[1].native = native("/replacement"),
                    "moved" => combo.parents[0] = native("/other_frame"),
                    "disabled" => combo.rows[1].enabled = false,
                    "order" => combo.rows.swap(0, 1),
                    "new_duplicate" => combo.rows[4].label = "Large".into(),
                    "popup" => return Ok(BTreeMap::new()),
                    _ => {}
                }
            }
            Ok(BTreeMap::from([(0, combo)]))
        }
        fn select_option(
            &self,
            combo: &Combo,
            index: usize,
            _: Instant,
        ) -> Result<Value, AutomationError> {
            assert_eq!(combo.rows[index].label, "Large");
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"selected":"Large","dispatched":true}))
        }

        fn observe_x11_windows(
            &self,
            snapshot: &mut BackendSnapshot,
            _deadline: Instant,
        ) -> BTreeMap<usize, X11WindowBinding> {
            if self.timed_drag_windows {
                return BTreeMap::from_iter([(
                    1,
                    X11WindowBinding {
                        client: 1,
                        proof: json!({"client_bounds": snapshot.nodes[1].bounds.unwrap().to_json()}),
                    },
                )]);
            }
            if self.scroll_supported {
                return BTreeMap::from([(
                    1,
                    X11WindowBinding {
                        client: 42,
                        proof: json!({"client_bounds":snapshot.nodes[1].bounds.unwrap().to_json()}),
                    },
                )]);
            }
            if !self.drag_windows {
                return BTreeMap::new();
            }
            [1, 2].into_iter().map(|index| {
                (index, X11WindowBinding {
                    client: index as u32,
                            proof: json!({"client_bounds": snapshot.nodes[index].bounds.unwrap().to_json()}),
                })
            }).collect()
        }
        fn supports_cross_resource_drag(&self) -> bool {
            self.cross_supported
        }
        fn drag_between(
            &self,
            request: DragBetweenRequest<'_>,
            validate: DragPathValidation,
        ) -> Result<Value, AutomationError> {
            validate(0)?;
            self.writes.fetch_add(1, Ordering::SeqCst);
            for index in 1..=cross_resource::CROSS_DRAG_SEGMENTS + 3 {
                validate(index).map_err(|e| e.with_effect("unknown"))?;
            }
            Ok(
                json!({"source_pid":request.source.process_id,"destination_pid":request.destination.process_id,"source_bus":request.source.target.bus_name,"destination_bus":request.destination.target.bus_name}),
            )
        }
        fn cancellation_scope(&self, token: &CancellationToken) -> Option<Arc<dyn AtspiBackend>> {
            let mut scoped = self.clone();
            scoped.cancellation = Some(token.clone());
            Some(Arc::new(scoped))
        }
        fn name(&self) -> &str {
            "fake_atspi"
        }
        fn session_info(&self) -> Map<String, Value> {
            Map::from_iter([
                ("session_type".into(), json!("x11")),
                ("desktop".into(), json!("KDE")),
                (
                    "input_helper".into(),
                    json!({"ready": false, "code": "DRIVER.HELPER_INCOMPATIBLE"}),
                ),
            ])
        }
        fn list_applications(
            &self,
            _deadline: Instant,
        ) -> Result<Vec<Map<String, Value>>, AutomationError> {
            Ok(vec![Self::application()])
        }
        fn capture(
            &self,
            _application: &Map<String, Value>,
            _max_depth: u32,
            _max_nodes: usize,
            _deadline: Instant,
        ) -> Result<BackendSnapshot, AutomationError> {
            self.captures.fetch_add(1, Ordering::SeqCst);
            if self.cancel_in_capture && self.captures.load(Ordering::SeqCst) == 2 {
                if let Some(token) = &self.cancellation {
                    token.cancel();
                    token.check()?;
                }
            }
            if self.timed_drag_windows {
                let mut app = self.node("/app");
                app.role = "application".into();
                app.bounds = None;
                let mut frame = self.node("/window");
                frame.role = "frame".into();
                frame.parent_index = Some(0);
                frame.name = Some("Drag Window".into());
                frame.bounds = Some(Bounds {
                    x: 10,
                    y: 20,
                    width: 200,
                    height: 100,
                });
                let mut source = self.node("/source");
                source.role = "list item".into();
                source.parent_index = Some(1);
                source.name = Some("Source Row".into());
                source.attributes =
                    BTreeMap::from_iter([("automation-id".into(), "source-row".into())]);
                source.bounds = Some(Bounds {
                    x: 20,
                    y: 30,
                    width: 40,
                    height: 20,
                });
                let mut destination = self.node("/destination");
                destination.role = "list item".into();
                destination.parent_index = Some(1);
                destination.name = Some("Destination Slot".into());
                destination.attributes =
                    BTreeMap::from_iter([("automation-id".into(), "destination-slot".into())]);
                destination.bounds = Some(Bounds {
                    x: 140,
                    y: 30,
                    width: 40,
                    height: 20,
                });
                return Ok(BackendSnapshot {
                    application: Self::application(),
                    nodes: vec![app, frame, source, destination],
                    truncated: false,
                    truncation_reasons: vec![],
                    qt_x11_windows: None,
                });
            }
            if self.panels {
                return Ok(self.panel_snapshot());
            }
            if self.drag_windows {
                let mut app = self.node("/app");
                app.role = "application".into();
                app.bounds = None;
                let mut source = self.node("/source");
                source.role = "frame".into();
                source.parent_index = Some(0);
                source.name = Some("Source".into());
                let mut destination = source.clone();
                destination.native.object_path = "/destination".into();
                destination.name = Some("Destination".into());
                destination.bounds.as_mut().unwrap().x += 100;
                if self.move_drag_destination && self.captures.load(Ordering::SeqCst) > 1 {
                    destination.bounds.as_mut().unwrap().x += 10;
                }
                return Ok(BackendSnapshot {
                    application: Self::application(),
                    nodes: vec![app, source, destination],
                    truncated: false,
                    truncation_reasons: vec![],
                    qt_x11_windows: None,
                });
            }
            let path = if self.replaced && self.captures.load(Ordering::SeqCst) > 1 {
                "/org/a11y/replacement"
            } else {
                "/org/a11y/save"
            };
            let mut nodes = (0..self.depth)
                .map(|level| {
                    let mut node = self.node(&format!("/chain/{level}"));
                    node.parent_index = level.checked_sub(1);
                    if level == 0 {
                        // Like the application object: no Component, no bounds.
                        node.bounds = None;
                    }
                    node.role = "filler".into();
                    if self.path_window_visibility != 0 || self.cross_supported {
                        node.role = if level == 0 { "application" } else { "frame" }.into();
                    }
                    node.name = None;
                    node.description = None;
                    node.attributes.clear();
                    if self.focus_context && level + 1 == self.depth {
                        node.provenance.insert("focus_context".into(), json!(true));
                    }
                    node.provenance
                        .insert("accessible_id".into(), json!(format!("chain-{level}")));
                    node
                })
                .collect::<Vec<_>>();
            let mut target = self.node(path);
            if self.capture_only_target {
                target.actions.clear();
            }
            target.parent_index = self.depth.checked_sub(1);
            nodes.push(target);
            if self.scroll_failure == 2 && self.writes.load(Ordering::SeqCst) > 0 {
                let mut overlay = self.node("/window/scroll-overlay");
                overlay.parent_index = Some(1);
                overlay.name = Some("Cover".into());
                nodes.push(overlay);
            }
            if self.alias {
                nodes.push(self.node(path));
            }
            if self.duplicate {
                nodes.push(self.node("/org/a11y/save-2"));
            }
            let mut application = Self::application();
            if self.cross_supported {
                let pid = _application
                    .get("process_id")
                    .and_then(Value::as_u64)
                    .unwrap_or(4242);
                let bus = format!(":1.{pid}");
                application.insert("process_id".into(), json!(pid));
                application.insert("bus_name".into(), json!(bus));
                for node in &mut nodes {
                    node.native.bus_name = bus.clone();
                    node.provenance.insert("bus_name".into(), json!(bus));
                    node.provenance.insert("process_id".into(), json!(pid));
                }
            }
            Ok(BackendSnapshot {
                application,
                nodes,
                truncated: self.truncated,
                qt_x11_windows: None,
                truncation_reasons: if self.truncated {
                    vec![json!({"code": "max_nodes", "limit": 1000})]
                } else {
                    vec![]
                },
            })
        }
        fn capture_scope(
            &self,
            _application: &Map<String, Value>,
            root: &NativeRef,
            _max_depth: u32,
            _max_nodes: usize,
            _deadline: Instant,
        ) -> Result<BackendSnapshot, AutomationError> {
            self.scoped_captures.fetch_add(1, Ordering::SeqCst);
            if self.path_window_visibility != 0 || self.cross_supported {
                let mut snapshot = self.capture(_application, _max_depth, _max_nodes, _deadline)?;
                if root.object_path == "/chain/1" {
                    if self.cancel_in_window_capture {
                        if let Some(token) = &self.cancellation {
                            token.cancel();
                            token.check()?;
                        }
                    }
                    if matches!(self.path_window_visibility, 2 | 4 | 5 | 6) {
                        let mut overlay = self.node("/window/overlay");
                        overlay.name = Some("Disabled covering sibling".into());
                        overlay.parent_index = Some(1);
                        overlay.states.insert("enabled".into(), Some(false));
                        if self.path_window_visibility >= 4 {
                            overlay.role = "password text".into();
                            overlay.states.insert("protected".into(), Some(true));
                            // Qt can expose a visible QML control with false
                            // visible/showing flags: they cannot unprotect it.
                            overlay.states.insert("visible".into(), Some(false));
                            overlay.states.insert("showing".into(), Some(false));
                        }
                        if self.path_window_visibility == 5 {
                            overlay.bounds = None;
                        }
                        if self.path_window_visibility == 6 {
                            overlay.bounds.as_mut().unwrap().x += 100;
                        }
                        snapshot.nodes.push(overlay);
                    }
                    if self.path_window_visibility == 7 {
                        snapshot.nodes[2].bounds.as_mut().unwrap().x += 1;
                    }
                    snapshot.truncated = self.path_window_visibility == 3;
                }
                return Ok(snapshot);
            }
            let mut node = self.node(&root.object_path);
            if self.changed {
                node.name = Some("Changed".into());
            }
            if self.replaced {
                node.native.object_path = "/replacement".into();
            }
            let mut nodes = Vec::new();
            if self.scope_context {
                let mut context = self.node("/context");
                context.name = Some("Context".into());
                nodes.push(context);
                node.parent_index = Some(0);
            }
            nodes.push(node);
            Ok(BackendSnapshot {
                application: Self::application(),
                nodes,
                truncated: self.scoped_truncated,
                truncation_reasons: vec![],
                qt_x11_windows: None,
            })
        }
        fn focus(
            &self,
            _target: &NativeRef,
            _window: Option<&WindowAnchor>,
            _deadline: Instant,
        ) -> Result<Value, AutomationError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"accepted": true}))
        }
        fn invoke(&self, _target: &NativeRef, deadline: Instant) -> Result<Value, AutomationError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            if self.late_write_success {
                std::thread::sleep(
                    deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(1),
                );
            }
            if self.uncertain_write_failure {
                return Err(driver_error(
                    "DRIVER.INPUT_FAILED",
                    "helper stopped with uncertain input state",
                )
                .with_effect("unknown")
                .with_detail("dispatch_started", json!(false)));
            }
            if self.cancel_in_write {
                if let Some(token) = &self.cancellation {
                    token.cancel();
                    return Err(token.check().unwrap_err().with_effect("unknown"));
                }
            }
            Ok(json!({"accepted": true}))
        }
        fn secret_input(
            &self,
            _target: &NativeRef,
            text: &str,
            _deadline: Instant,
        ) -> Result<Value, AutomationError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            if self.secret_failure {
                return Err(
                    driver_error("DRIVER.ACTION_FAILED", format!("toolkit echoed {text}"))
                        .with_detail("value", json!(text))
                        .with_detail("length", json!(text.len())),
                );
            }
            // Deliberately hostile metadata verifies the provider never forwards it.
            Ok(json!({"submitted": true, "value": text, "length": text.len()}))
        }
        fn verify_fill(
            &self,
            _: &NativeRef,
            _: &str,
            _: &str,
            _: Instant,
        ) -> Result<(), AutomationError> {
            if self.late_edit {
                Err(fill_conflict())
            } else {
                Ok(())
            }
        }
        fn set_text(
            &self,
            _target: &NativeRef,
            _text: &str,
            _deadline: Instant,
        ) -> Result<Value, AutomationError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"accepted": true}))
        }
        fn type_text(
            &self,
            _target: &NativeRef,
            _window: Option<&WindowAnchor>,
            _text: &str,
            _process_id: u32,
            deadline: Instant,
            interval: Option<Duration>,
        ) -> Result<Value, AutomationError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            if self.late_write_success || self.cancel_in_write {
                if self.late_write_success {
                    std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
                } else {
                    self.cancellation.as_ref().unwrap().cancel();
                }
                return Ok(json!({"input":{
                    "keyboard_mapping":{"modified":true,"scope":"x11_core_keyboard","restore":"restored"},
                    "input_progress":{"unit":"codepoint","released":true},"text":"private"
                }}));
            }
            Ok(json!({"mode": "unicode", "interval_ms":interval.map(|value| value.as_millis())}))
        }
        fn type_text_keys(
            &self,
            _target: &NativeRef,
            _window: Option<&WindowAnchor>,
            _text: &str,
            _process_id: u32,
            _deadline: Instant,
            interval: Option<Duration>,
        ) -> Result<Value, AutomationError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"mode": "keys", "interval_ms":interval.map(|value| value.as_millis())}))
        }
        fn named_action(
            &self,
            _target: &NativeRef,
            _name: &str,
            _deadline: Instant,
        ) -> Result<Value, AutomationError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"accepted": true}))
        }
        fn pointer_click(
            &self,
            _target: &NativeRef,
            point: (i32, i32),
            process_id: u32,
            _deadline: Instant,
        ) -> Result<Value, AutomationError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(
                json!({"submitted": true, "click_point": {"x": point.0, "y": point.1}, "expected_process_id": process_id}),
            )
        }
        fn pointer_gesture(
            &self,
            _target: &NativeRef,
            point: (i32, i32),
            gesture: Gesture,
            _process_id: u32,
            _deadline: Instant,
        ) -> Result<Value, AutomationError> {
            if self.refused_input {
                return Err(
                    driver_error("DRIVER.ACTION_FAILED", "helper refused before input")
                        .with_detail("dispatch_started", json!(false)),
                );
            }
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"point": {"x": point.0, "y": point.1}, "gesture": format!("{gesture:?}")}))
        }
        fn capture_scroll_proof(
            &self,
            application: &Map<String, Value>,
            root: &NativeRef,
            max_depth: u32,
            max_nodes: usize,
            deadline: Instant,
            purpose: CapturePurpose,
        ) -> Result<BackendSnapshot, AutomationError> {
            self.scroll_proof_purposes.lock().unwrap().push(purpose);
            let mut snapshot =
                self.capture_scope(application, root, max_depth, max_nodes, deadline)?;
            if purpose == CapturePurpose::ScrollProof {
                for node in &mut snapshot.nodes {
                    node.description = None;
                    node.value = None;
                    node.actions.retain(|action| action != "invoke");
                }
            }
            Ok(snapshot)
        }
        fn check_timed_scroll_support(&self, _deadline: Instant) -> Result<(), AutomationError> {
            if self.scroll_supported {
                Ok(())
            } else {
                Err(timed_scroll::unsupported())
            }
        }
        fn timed_scroll(&self, request: TimedScrollRequest<'_>) -> Result<Value, AutomationError> {
            (request.validate)(0)?;
            for index in 0..request.notches {
                (request.validate)(usize::from(index) + 1).map_err(|error| {
                    error
                        .with_effect(if index > 0 { "unknown" } else { "not_applied" })
                        .with_detail(
                            "input_progress",
                            json!({"unit":"wheel_detent","delivered":index,
                            "total":request.notches,"released":true}),
                        )
                })?;
                self.writes.fetch_add(1, Ordering::SeqCst);
                if self.scroll_failure == 3 {
                    self.cancellation.as_ref().unwrap().cancel();
                }
            }
            Ok(
                json!({"button":request.button,"point":request.point,"seed":request.timing.seed,
                "input_progress":{"unit":"wheel_detent","delivered":request.notches,"total":request.notches,"released":true}}),
            )
        }
        fn key_chord(
            &self,
            _target: &NativeRef,
            _window: Option<&WindowAnchor>,
            keys: &[String],
            hold_ms: Option<u16>,
            _process_id: u32,
            _deadline: Instant,
        ) -> Result<Value, AutomationError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"keys": keys, "hold_ms": hold_ms}))
        }
        fn window_action(
            &self,
            _target: &NativeRef,
            _window: Option<&WindowAnchor>,
            action: &str,
            bounds: Bounds,
            process_id: u32,
            _deadline: Instant,
        ) -> Result<Value, AutomationError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"action": action, "bounds": bounds.to_json(), "process_id": process_id}))
        }
        fn paste(
            &self,
            _target: &NativeRef,
            _window: Option<&WindowAnchor>,
            text: &str,
            _process_id: u32,
            _deadline: Instant,
        ) -> Result<Value, AutomationError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"pasted": text}))
        }
        fn clipboard_text(
            &self,
            max_bytes: usize,
            _deadline: Instant,
        ) -> Result<Value, AutomationError> {
            let text = "héllo world".repeat(4);
            let cut = (0..=max_bytes.min(text.len()))
                .rev()
                .find(|at| text.is_char_boundary(*at))
                .unwrap_or(0);
            Ok(json!({"has_text": true, "text": &text[..cut], "truncated": text.len() > max_bytes}))
        }
        fn global_key(
            &self,
            keys: &[String],
            _deadline: Instant,
        ) -> Result<Value, AutomationError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"keys": keys}))
        }
        fn pointer_gesture_modified(
            &self,
            target: &NativeRef,
            _window: Option<&WindowAnchor>,
            point: (i32, i32),
            gesture: Gesture,
            modifiers: &[String],
            hold_ms: Option<u16>,
            process_id: u32,
            deadline: Instant,
        ) -> Result<Value, AutomationError> {
            let mut result = self.pointer_gesture(target, point, gesture, process_id, deadline)?;
            result["modifiers"] = json!(modifiers);
            result["hold_ms"] = json!(hold_ms);
            Ok(result)
        }
        fn drag_modified(
            &self,
            target: &NativeRef,
            _window: Option<&WindowAnchor>,
            _destination_window: Option<&WindowAnchor>,
            from: (i32, i32),
            to: (i32, i32),
            button: u8,
            modifiers: &[String],
            hold_ms: Option<u16>,
            process_id: u32,
            deadline: Instant,
        ) -> Result<Value, AutomationError> {
            let mut result = self.drag(target, from, to, button, process_id, deadline)?;
            result["modifiers"] = json!(modifiers);
            result["hold_ms"] = json!(hold_ms);
            Ok(result)
        }
        fn drag(
            &self,
            _target: &NativeRef,
            from: (i32, i32),
            to: (i32, i32),
            _button: u8,
            _process_id: u32,
            _deadline: Instant,
        ) -> Result<Value, AutomationError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"from": from, "to": to}))
        }
        fn drag_path(
            &self,
            request: DragPathRequest<'_>,
            validate: DragPathValidation,
        ) -> Result<Value, AutomationError> {
            if !self.path_supported {
                return Err(driver_error(
                    "DRIVER.ACTION_UNSUPPORTED",
                    "path unavailable",
                ));
            }
            validate(0)?;
            self.writes.fetch_add(1, Ordering::SeqCst);
            for index in 1..=request.points.len() {
                validate(index).map_err(|e| e.with_effect("unknown"))?;
            }
            Ok(json!({"points": request.points, "validated": request.points.len() + 1}))
        }
        fn check_timed_drag_support(&self, _deadline: Instant) -> Result<(), AutomationError> {
            if self.timed_drag_supported {
                Ok(())
            } else {
                Err(timed_drag::unsupported())
            }
        }
        fn timed_drag(&self, request: TimedDragRequest<'_>) -> Result<Value, AutomationError> {
            // Mirror the helper's handshake order so the provider's phase
            // revalidation chain runs against a fresh snapshot.
            let source = request.source;
            let destination = request.destination;
            (request.validate)(timed_drag::TimedDragPhase::PreMove, &[source, destination])?;
            (request.validate)(timed_drag::TimedDragPhase::PrePress, &[source, destination])?;
            (request.validate)(timed_drag::TimedDragPhase::PreRelease, &[destination])?;
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(json!({
                "phases": ["PreMove", "PrePress", "PreRelease"],
                "source": source,
                "destination": destination
            }))
        }
        fn start_recording(
            &self,
            application: &Map<String, Value>,
            _deadline: Instant,
        ) -> Result<String, AutomationError> {
            assert_eq!(application.get("bus_name"), Some(&json!(":1.42")));
            Ok("watch-1".into())
        }
        fn collect_recording(&self, id: &str) -> Result<Value, AutomationError> {
            assert_eq!(id, "watch-1");
            Ok(
                json!({"events": [{"kind": "click", "button": "left", "node": {"role": "push_button", "name": "Save"}}], "dropped": 0}),
            )
        }
        fn stop_recording(&self, _id: &str) -> Result<(), AutomationError> {
            Ok(())
        }
        fn accessible_at_point(
            &self,
            root: &NativeRef,
            point: (i32, i32),
            _deadline: Instant,
        ) -> Result<Option<NativeRef>, AutomationError> {
            if self.timed_drag_windows {
                let path = match root.object_path.as_str() {
                    "/source" | "/destination" => root.object_path.clone(),
                    "/window" => {
                        let inside = |x: i32, y: i32, w: i32, h: i32| {
                            point.0 >= x && point.0 < x + w && point.1 >= y && point.1 < y + h
                        };
                        if inside(140, 30, 40, 20) {
                            "/destination".into()
                        } else if inside(20, 30, 40, 20) {
                            "/source".into()
                        } else {
                            return Ok(None);
                        }
                    }
                    _ => return Ok(None),
                };
                return Ok(Some(NativeRef {
                    bus_name: root.bus_name.clone(),
                    object_path: path,
                }));
            }
            if let Some(level) = root.object_path.strip_prefix("/chain/") {
                // 5: a popup covers the window; 6: nothing does.
                let level: usize = level.parse().unwrap();
                if level == 0 {
                    return Err(driver_error(
                        "DRIVER.ACTION_FAILED",
                        "the application object has no Component interface",
                    ));
                }
                let object_path = if level == 1 && self.hit_chain == 5 {
                    "/occluder".to_string()
                } else if level == 1 && matches!(self.hit_chain, 7 | 8) {
                    // Like Chromium: the deepest element, which is not listed.
                    "/leaf".to_string()
                } else if level + 1 == self.depth {
                    "/org/a11y/save".to_string()
                } else {
                    format!("/chain/{}", level + 1)
                };
                return Ok(Some(NativeRef {
                    bus_name: root.bus_name.clone(),
                    object_path,
                }));
            }
            match (self.hit_chain, root.object_path.as_str()) {
                (0, _) => Ok(Some(root.clone())),
                (4, _) => Ok(None),
                (_, "/org/a11y/save") => Ok(Some(NativeRef {
                    bus_name: root.bus_name.clone(),
                    object_path: "/container".into(),
                })),
                (1, "/container") => Ok(Some(NativeRef {
                    bus_name: root.bus_name.clone(),
                    object_path: "/org/a11y/save".into(),
                })),
                (2, _) => Ok(Some(root.clone())),
                _ => Ok(None),
            }
        }
        fn parent(
            &self,
            node: &NativeRef,
            _deadline: Instant,
        ) -> Result<Option<NativeRef>, AutomationError> {
            // 7: the leaf is inside the target; 8: inside one of its ancestors.
            let path = match (self.hit_chain, node.object_path.as_str()) {
                (7, "/leaf") => "/org/a11y/save",
                (8, "/leaf") => "/chain/3",
                _ => {
                    return Err(driver_error(
                        "DRIVER.ACTION_UNSUPPORTED",
                        "this fixture has no parent here",
                    ));
                }
            };
            Ok(Some(NativeRef {
                bus_name: node.bus_name.clone(),
                object_path: path.into(),
            }))
        }
        fn capture_target(
            &self,
            _target: &NativeRef,
            bounds: Bounds,
            process_id: u32,
            _deadline: Instant,
        ) -> Result<(Vec<u8>, Map<String, Value>), AutomationError> {
            self.pixel_captures.fetch_add(1, Ordering::SeqCst);
            const PNG: &[u8] = &[
                137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0,
                1, 8, 4, 0, 0, 0, 181, 28, 12, 2, 0, 0, 0, 11, 73, 68, 65, 84, 120, 218, 99, 100,
                248, 15, 0, 1, 5, 1, 1, 39, 24, 227, 102, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96,
                130,
            ];
            Ok((
                PNG.to_vec(),
                Map::from_iter([
                    ("capture_method".into(), json!("fake")),
                    ("format".into(), json!("png")),
                    ("mime_type".into(), json!("image/png")),
                    ("target_process_id".into(), json!(process_id)),
                    ("bounds".into(), bounds.to_json()),
                    ("cursor_included".into(), json!(false)),
                ]),
            ))
        }
    }

    fn take_snapshot(provider: &AtspiProvider) -> Value {
        provider
            .invoke(
                "desktop.linux_atspi.snapshot@1",
                json!({"application": {"name": "Fixture"}}),
                Some(Duration::from_secs(2)),
            )
            .unwrap()
    }

    fn locator() -> Value {
        json!({"role": "push_button", "name": "Save", "attributes": {"automation-id": "save"}})
    }

    #[test]
    fn secret_replacement_and_clear_redact_backend_output_and_reject_ordinary_input() {
        let backend = Arc::new(FakeBackend {
            secret_protected: true,
            secret_editable: true,
            ..Default::default()
        });
        let provider = AtspiProvider::new(backend.clone()).unwrap();
        for text in ["test-secret-私密", ""] {
            let observed = take_snapshot(&provider);
            assert!(observed["nodes"][0]["value"].is_null());
            for forbidden in ["set_text", "type_text", "paste", "key_chord"] {
                assert!(!observed["nodes"][0]["actions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|action| action == forbidden));
            }
            let args = json!({"target": {"snapshot_id": observed["snapshot_id"], "revision": observed["revision"], "node_id": "n0"}, "locator": locator(), "text": text});
            let result = provider
                .invoke(
                    "desktop.linux_atspi.secret_input@1",
                    args,
                    Some(Duration::from_secs(2)),
                )
                .unwrap();
            assert_eq!(
                result["backend_result"],
                json!({"submitted": true, "redacted": true})
            );
            assert!(!result.to_string().contains("test-secret"));
            assert!(!result.to_string().contains("length"));
        }
        assert_eq!(backend.writes.load(Ordering::SeqCst), 2);
        let observed = take_snapshot(&provider);
        let args = json!({"target": {"snapshot_id": observed["snapshot_id"], "revision": observed["revision"], "node_id": "n0"}, "locator": locator(), "text": "ordinary"});
        assert!(provider
            .invoke(
                "desktop.linux_atspi.set_text@1",
                args,
                Some(Duration::from_secs(2))
            )
            .is_err());
        assert_eq!(backend.writes.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn secret_replacement_rechecks_protection_and_editability_and_sanitizes_errors() {
        for (protected, editable, lost) in [
            (false, true, false),
            (true, false, false),
            (true, true, true),
        ] {
            let backend = Arc::new(FakeBackend {
                secret_protected: protected,
                secret_editable: editable,
                secret_loses_protection: lost,
                ..Default::default()
            });
            let provider = AtspiProvider::new(backend.clone()).unwrap();
            let observed = take_snapshot(&provider);
            let args = json!({"target": {"snapshot_id": observed["snapshot_id"], "revision": observed["revision"], "node_id": "n0"}, "locator": locator(), "text": "never-dispatched"});
            assert!(provider
                .invoke(
                    "desktop.linux_atspi.secret_input@1",
                    args,
                    Some(Duration::from_secs(2))
                )
                .is_err());
            assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
            if !protected || !editable {
                assert_eq!(
                    backend.captures.load(Ordering::SeqCst),
                    1,
                    "unobserved protected/editable status must be refused before refresh"
                );
            }
        }
        let backend = Arc::new(FakeBackend {
            secret_protected: true,
            secret_editable: true,
            secret_failure: true,
            ..Default::default()
        });
        let provider = AtspiProvider::new(backend).unwrap();
        let observed = take_snapshot(&provider);
        let args = json!({"target": {"snapshot_id": observed["snapshot_id"], "revision": observed["revision"], "node_id": "n0"}, "locator": locator(), "text": "dont-echo-me"});
        let error = provider
            .invoke(
                "desktop.linux_atspi.secret_input@1",
                args,
                Some(Duration::from_secs(2)),
            )
            .unwrap_err();
        assert_eq!(error.code, "DRIVER.UNKNOWN_EFFECT");
        assert_eq!(
            error.details,
            json!({"redacted": true}).as_object().unwrap().clone()
        );
        assert!(!format!("{error:?}").contains("dont-echo-me"));
        assert!(!format!("{error:?}").contains("length"));
        for text in [
            "bad\nvalue".to_string(),
            "bad\rvalue".into(),
            "bad\0value".into(),
            "a".repeat(1025),
        ] {
            assert!(secret_text(Some(&json!(text))).is_err());
        }
        assert_eq!(secret_text(Some(&json!(""))).unwrap(), "");
    }

    #[test]
    fn explicit_keys_typing_selects_its_backend_and_refuses_invalid_modes_before_capture() {
        for mode in [
            None,
            Some(json!(null)),
            Some(json!("unicode")),
            Some(json!("keys")),
            Some(json!("auto")),
            Some(json!(true)),
        ] {
            let backend = Arc::new(FakeBackend::default());
            let provider = AtspiProvider::new(backend.clone()).unwrap();
            let observed = take_snapshot(&provider);
            let mut args = json!({"target":{"snapshot_id":observed["snapshot_id"],"revision":observed["revision"],"node_id":"n0"}, "locator":locator(), "text":"nihao"});
            if let Some(mode) = &mode {
                args["mode"] = mode.clone();
            }
            let result = provider.invoke(
                "desktop.linux_atspi.type_text@1",
                args,
                Some(Duration::from_secs(1)),
            );
            if matches!(mode.as_ref(), Some(value) if value == "auto" || value == true) {
                assert!(result.is_err());
                assert_eq!(backend.captures.load(Ordering::SeqCst), 1);
                assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
            } else {
                assert_eq!(
                    result.unwrap()["backend_result"]["mode"],
                    if mode == Some(json!("keys")) {
                        "keys"
                    } else {
                        "unicode"
                    }
                );
                assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
            }
        }
    }

    #[test]
    fn native_timed_typing_rejects_bad_options_and_missing_helper_before_capture() {
        let backend = Arc::new(FakeBackend::default());
        let provider = AtspiProvider::new(backend.clone()).unwrap();
        let observed = take_snapshot(&provider);
        for (timing, code) in [
            (json!({"interval_ms":50,"seed":1}), "DRIVER.INVALID_REQUEST"),
            (json!({"typo_correction":true}), "DRIVER.INVALID_REQUEST"),
            (json!({}), "DRIVER.ACTION_UNSUPPORTED"),
        ] {
            let error = provider.invoke(
                "desktop.linux_atspi.type_text@1",
                json!({
                    "target":{"snapshot_id":observed["snapshot_id"],"revision":observed["revision"],"node_id":"n0"},
                    "locator":locator(), "text":"nihao", "input_timing":timing,
                }),
                Some(Duration::from_secs(1)),
            ).unwrap_err();
            assert_eq!(error.code, code);
            if code == "DRIVER.ACTION_UNSUPPORTED" {
                assert_eq!(error.details["required_feature"], "timed-typing-v1");
            }
        }
        assert_eq!(backend.captures.load(Ordering::SeqCst), 1);
        assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn input_timing_options_are_parsed_by_their_action() {
        for mode in ["unicode", "keys"] {
            for interval in [None, Some(50)] {
                let backend = Arc::new(FakeBackend::default());
                let provider = AtspiProvider::new(backend.clone()).unwrap();
                let observed = take_snapshot(&provider);
                let mut args = json!({"target":{"snapshot_id":observed["snapshot_id"],
                    "revision":observed["revision"],"node_id":"n0"},
                    "locator":locator(),"text":"abc","mode":mode});
                if let Some(interval) = interval {
                    args["input_timing"] = json!({"interval_ms":interval});
                }
                let result = provider
                    .invoke(
                        "desktop.linux_atspi.type_text@1",
                        args,
                        Some(Duration::from_secs(1)),
                    )
                    .unwrap();
                assert_eq!(result["backend_result"]["mode"], mode);
                assert_eq!(result["backend_result"]["interval_ms"], json!(interval));
                assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
            }
        }
        for (action, timing, code) in [
            (
                "pointer_gesture",
                json!({"seed":42,"speed":1.0}),
                "DRIVER.ACTION_UNSUPPORTED",
            ),
            (
                "pointer_gesture",
                json!({"interval_ms":50}),
                "DRIVER.INVALID_REQUEST",
            ),
            ("type_text", json!({"seed":42}), "DRIVER.ACTION_UNSUPPORTED"),
        ] {
            let backend = Arc::new(FakeBackend::default());
            let provider = AtspiProvider::new(backend.clone()).unwrap();
            let observed = take_snapshot(&provider);
            let mut args = json!({"target":{"snapshot_id":observed["snapshot_id"],
                "revision":observed["revision"],"node_id":"n0"},
                "locator":locator(),"input_timing":timing});
            if action == "type_text" {
                args["text"] = json!("abc");
            }
            let error = provider
                .invoke(
                    &format!("desktop.linux_atspi.{action}@1"),
                    args,
                    Some(Duration::from_secs(1)),
                )
                .unwrap_err();
            assert_eq!(error.code, code);
            assert_eq!(backend.captures.load(Ordering::SeqCst), 1);
            assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn manifest_keeps_the_complete_linux_action_surface() {
        let document = manifest_document();
        let parsed = manifest::parse(&document).unwrap();
        for action in [
            "inspect_session",
            "list_applications",
            "snapshot",
            "snapshot_scope",
            "find",
            "capture_target",
            "capture",
            "minimize",
            "maximize",
            "restore",
            "close_window",
            "activate",
            "paste",
            "clipboard_read",
            "global_key",
            "focus",
            "invoke",
            "pointer_click",
            "pointer_gesture",
            "drag",
            "key_chord",
            "set_text",
            "type_text",
            "check",
            "select",
            "toggle",
            "expand",
            "collapse",
        ] {
            assert!(
                parsed
                    .resolve(&format!("{PROVIDER_NAME}.{action}@1"))
                    .is_some(),
                "{action}"
            );
        }
        assert!(parsed.actions["capture_target"].has_artifacts());
    }

    #[test]
    fn scoped_reads_recover_truncated_observations_and_keep_writes_scoped() {
        let backend = Arc::new(FakeBackend {
            truncated: true,
            ..Default::default()
        });
        let provider = AtspiProvider::new(backend.clone()).unwrap();
        let observed = take_snapshot(&provider);
        let scoped = provider.invoke("desktop.linux_atspi.snapshot_scope@1", json!({"target": {"snapshot_id": observed["snapshot_id"], "revision": observed["revision"], "node_id": "n0"}, "locator": locator(), "max_nodes": 20}), Some(Duration::from_secs(2))).unwrap();
        assert_eq!(scoped["truncated"], false);
        assert_eq!(scoped["scope_revision"], scoped["revision"]);
        let write_args = json!({"target": {"snapshot_id": scoped["snapshot_id"], "revision": scoped["revision"], "node_id": "n0"}, "locator": locator()});
        provider
            .invoke(
                "desktop.linux_atspi.focus@1",
                write_args.clone(),
                Some(Duration::from_secs(2)),
            )
            .unwrap();
        assert_eq!(
            backend.captures.load(Ordering::SeqCst),
            1,
            "write refresh must not fall back to the full application"
        );
        assert_eq!(backend.scoped_captures.load(Ordering::SeqCst), 2);
        assert_eq!(
            provider
                .invoke(
                    "desktop.linux_atspi.focus@1",
                    write_args,
                    Some(Duration::from_secs(2))
                )
                .unwrap_err()
                .code,
            "DRIVER.STALE_SNAPSHOT"
        );
        let refreshed = provider.invoke("desktop.linux_atspi.snapshot_scope@1", json!({"scope_id": scoped["scope_id"], "application": {"name": "Fixture"}, "max_nodes": 20}), Some(Duration::from_secs(2))).unwrap();
        assert_eq!(refreshed["scope_id"], scoped["scope_id"]);
        assert!(refreshed["revision"].as_u64() > scoped["revision"].as_u64());
    }

    #[test]
    fn scoped_reads_reject_forged_mismatched_and_expired_roots() {
        for (changed, replaced, node_id, name) in [
            (false, false, "missing", "Save"),
            (false, false, "n0", "Wrong"),
            (true, false, "n0", "Save"),
            (false, true, "n0", "Save"),
        ] {
            let backend = Arc::new(FakeBackend {
                truncated: true,
                changed,
                replaced,
                ..Default::default()
            });
            let provider = AtspiProvider::new(backend).unwrap();
            let observed = take_snapshot(&provider);
            assert!(provider.invoke("desktop.linux_atspi.snapshot_scope@1", json!({"target": {"snapshot_id": observed["snapshot_id"], "revision": observed["revision"], "node_id": node_id}, "locator": {"name": name}}), Some(Duration::from_secs(2))).is_err());
        }
        let provider = AtspiProvider::new(Arc::new(FakeBackend::default())).unwrap();
        let observed = take_snapshot(&provider);
        let scoped = provider.invoke("desktop.linux_atspi.snapshot_scope@1", json!({"target": {"snapshot_id": observed["snapshot_id"], "revision": observed["revision"], "node_id": "n0"}, "locator": locator()}), Some(Duration::from_secs(2))).unwrap();
        let refresh = |id: Value, app: &str| json!({"scope_id": id, "application": {"name": app}});
        for args in [
            refresh(json!("invented"), "Fixture"),
            refresh(scoped["scope_id"].clone(), "Other"),
        ] {
            assert_eq!(
                provider
                    .invoke(
                        "desktop.linux_atspi.snapshot_scope@1",
                        args,
                        Some(Duration::from_secs(2))
                    )
                    .unwrap_err()
                    .code,
                "DRIVER.STALE_SNAPSHOT"
            );
        }
        take_snapshot(&provider);
        assert_eq!(
            provider
                .invoke(
                    "desktop.linux_atspi.snapshot_scope@1",
                    refresh(scoped["scope_id"].clone(), "Fixture"),
                    Some(Duration::from_secs(2))
                )
                .unwrap_err()
                .code,
            "DRIVER.STALE_SNAPSHOT"
        );
    }

    #[test]
    fn truncated_scopes_still_cannot_authorize_writes() {
        let backend = Arc::new(FakeBackend {
            truncated: true,
            scoped_truncated: true,
            ..Default::default()
        });
        let provider = AtspiProvider::new(backend.clone()).unwrap();
        let observed = take_snapshot(&provider);
        let scoped = provider.invoke("desktop.linux_atspi.snapshot_scope@1", json!({"target": {"snapshot_id": observed["snapshot_id"], "revision": observed["revision"], "node_id": "n0"}, "locator": locator()}), Some(Duration::from_secs(2))).unwrap();
        let result = provider.invoke("desktop.linux_atspi.focus@1", json!({"target": {"snapshot_id": scoped["snapshot_id"], "revision": scoped["revision"], "node_id": "n0"}, "locator": locator()}), Some(Duration::from_secs(2))).unwrap_err();
        assert_eq!(result.code, "DRIVER.SNAPSHOT_TRUNCATED");
        assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn scope_ancestors_are_context_and_cannot_authorize_broader_actions_or_captures() {
        let backend = Arc::new(FakeBackend {
            scope_context: true,
            ..Default::default()
        });
        let provider = AtspiProvider::new(backend.clone()).unwrap();
        let observed = take_snapshot(&provider);
        let scoped = provider.invoke("desktop.linux_atspi.snapshot_scope@1", json!({"target": {"snapshot_id": observed["snapshot_id"], "revision": observed["revision"], "node_id": "n0"}, "locator": locator()}), Some(Duration::from_secs(2))).unwrap();
        assert_eq!(scoped["nodes"][0]["provenance"]["scope_context"], true);
        assert_eq!(scoped["nodes"][0]["actions"], json!([]));
        assert_eq!(scoped["nodes"][1]["parent_id"], "n0");
        let found = provider.invoke("desktop.linux_atspi.find@1", json!({"snapshot_id": scoped["snapshot_id"], "revision": scoped["revision"], "locator": {"role": "push_button"}}), Some(Duration::from_secs(2))).unwrap();
        assert_eq!(
            found["target"]["node_id"], "n1",
            "context nodes must not make scoped locators ambiguous"
        );
        for action in ["focus", "capture", "snapshot_scope"] {
            let args = json!({"target": {"snapshot_id": scoped["snapshot_id"], "revision": scoped["revision"], "node_id": "n0"}, "locator": {"name": "Context"}});
            assert!(provider
                .invoke(
                    &format!("desktop.linux_atspi.{action}@1"),
                    args,
                    Some(Duration::from_secs(2))
                )
                .is_err());
        }
        assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
        assert_eq!(backend.scoped_captures.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn focused_keyboard_recovery_does_not_require_pointer_hit_testing() {
        for hit_chain in [1, 2] {
            let backend = Arc::new(FakeBackend {
                visibility_recovery: true,
                hit_chain,
                ..Default::default()
            });
            let provider = AtspiProvider::new(backend.clone()).unwrap();
            let observed = take_snapshot(&provider);
            let result = provider.invoke("desktop.linux_atspi.key_chord@1", json!({"target": {"snapshot_id": observed["snapshot_id"], "revision": observed["revision"], "node_id": "n0"}, "locator": locator(), "keys": ["ctrl", "a"]}), Some(Duration::from_secs(2)));
            result.unwrap();
            assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn same_element_drag_revalidates_both_fractions_in_one_fresh_snapshot() {
        let backend = Arc::new(FakeBackend {
            hit_chain: 1,
            ..Default::default()
        });
        let provider = AtspiProvider::new(backend.clone()).unwrap();
        let observed = take_snapshot(&provider);
        let target = json!({"snapshot_id": observed["snapshot_id"], "revision": observed["revision"], "node_id": "n0"});
        let result = provider.invoke("desktop.linux_atspi.drag@1", json!({"target": target, "locator": locator(), "to": target, "to_locator": locator(), "fraction": {"fx": 0.1, "fy": 0.5}, "to_fraction": {"fx": 0.9, "fy": 0.5}}), Some(Duration::from_secs(2))).unwrap();
        assert_ne!(
            result["backend_result"]["from"],
            result["backend_result"]["to"]
        );
        assert_eq!(backend.captures.load(Ordering::SeqCst), 2);
        assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
        let observed = take_snapshot(&provider);
        let target = json!({"snapshot_id": observed["snapshot_id"], "revision": observed["revision"], "node_id": "n0"});
        let mut stale_end = target.clone();
        stale_end["revision"] = json!(0);
        let result = provider.invoke("desktop.linux_atspi.drag@1", json!({"target": target, "locator": locator(), "to": stale_end, "to_locator": locator(), "fraction": {"fx": 0.1, "fy": 0.5}, "to_fraction": {"fx": 0.9, "fy": 0.5}}), Some(Duration::from_secs(2))).unwrap_err();
        assert_eq!(result.code, "DRIVER.STALE_SNAPSHOT");
        assert_eq!(
            backend.writes.load(Ordering::SeqCst),
            1,
            "stale destination must not dispatch another drag"
        );
    }

    #[test]
    fn straight_drag_rejects_a_moved_destination_window_before_dispatch() {
        for moved in [false, true] {
            let backend = Arc::new(FakeBackend {
                drag_windows: true,
                move_drag_destination: moved,
                ..Default::default()
            });
            let provider = AtspiProvider::new(backend.clone()).unwrap();
            let observed = take_snapshot(&provider);
            let target = |node_id| {
                json!({"snapshot_id": observed["snapshot_id"],
                "revision": observed["revision"], "node_id": node_id})
            };
            let result = provider.invoke(
                "desktop.linux_atspi.drag@1",
                json!({
                    "target": target("n1"), "locator": {"name": "Source"},
                    "to": target("n2"), "to_locator": {"name": "Destination"},
                    "modifiers": ["ctrl"]
                }),
                Some(Duration::from_secs(2)),
            );
            if moved {
                let failure = result.unwrap_err();
                assert_eq!(failure.code, "DRIVER.STALE_SNAPSHOT");
                assert_eq!(failure.effect, "not_applied");
            } else {
                assert_eq!(result.unwrap()["backend_result"]["to"], json!([130, 30]));
            }
            assert_eq!(backend.writes.load(Ordering::SeqCst), usize::from(!moved));
        }
    }

    #[test]
    fn timed_drag_reobserves_both_endpoints_from_the_fresh_snapshot() {
        let backend = Arc::new(FakeBackend {
            timed_drag_windows: true,
            timed_drag_supported: true,
            ..Default::default()
        });
        let provider = AtspiProvider::new(backend.clone()).unwrap();
        let observed = take_snapshot(&provider);
        assert_eq!(observed["revision"], json!(1));
        let target = |node_id| {
            json!({"snapshot_id": observed["snapshot_id"],
            "revision": observed["revision"], "node_id": node_id})
        };
        // The caller's observation is revision 1; the provider refreshes the
        // tree to revision 2 before any input. Both endpoints must be rebuilt
        // from that fresh tree or the destination check rejects PreMove.
        let result = provider.invoke(
            "desktop.linux_atspi.drag@1",
            json!({
                "target": target("n2"), "locator": {"name": "Source Row"},
                "to": target("n3"), "to_locator": {"name": "Destination Slot"},
                "input_timing": {"seed": 7, "speed": 1.0}
            }),
            Some(Duration::from_secs(2)),
        );
        let result = result.unwrap();
        assert_eq!(
            result["backend_result"]["phases"],
            json!(["PreMove", "PrePress", "PreRelease"])
        );
        assert_eq!(result["backend_result"]["source"], json!([40, 40]));
        assert_eq!(result["backend_result"]["destination"], json!([160, 40]));
        assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
    }

    fn timed_drag_args(observed: &Value) -> Value {
        let endpoint = |node_id: &str| {
            json!({"snapshot_id": observed["snapshot_id"],
            "revision": observed["revision"], "node_id": node_id})
        };
        json!({
            "target": endpoint("n2"), "locator": {"name": "Source Row"},
            "to": endpoint("n3"), "to_locator": {"name": "Destination Slot"},
            "input_timing": {"seed": 42, "speed": 1.0}
        })
    }

    #[test]
    fn drag_manifest_and_native_entry_accept_strict_input_timing() {
        // The published drag contract must accept the `with` object the workflow
        // engine validates before the provider runs, or the native entry can
        // never reach the timing parser.
        let document = manifest_document();
        let schema = &document["actions"]["drag"]["input_schema"];
        let compiled = jsonschema::JSONSchema::compile(schema).expect("drag schema compiles");
        let valid = json!({
            "target": {"snapshot_id": "snap", "revision": 1, "node_id": "n2"},
            "locator": {"name": "Source Row"},
            "to": {"snapshot_id": "snap", "revision": 1, "node_id": "n3"},
            "to_locator": {"name": "Destination Slot"},
            "input_timing": {"seed": 42, "speed": 1.0}
        });
        assert!(compiled.validate(&valid).is_ok(), "{valid}");
        let mutators: [fn(&mut Value); 3] = [
            |v| v["input_timing"]["speed"] = json!(0.4),
            |v| v["input_timing"]["seed"] = json!(-1),
            |v| v["input_timing"]["unexpected"] = json!(true),
        ];
        for mutate in mutators {
            let mut candidate = valid.clone();
            mutate(&mut candidate);
            assert!(
                compiled.validate(&candidate).is_err(),
                "strict schema must reject {candidate}"
            );
        }
        // Cross-resource drag copies the drag contract but stays on the straight
        // path, so timing must be absent there and rejected if supplied.
        let cross = cross_resource::enabled_manifest();
        let cross_schema = &cross["actions"]["drag_between"]["input_schema"];
        assert!(cross_schema["properties"].get("input_timing").is_none());
        let cross_compiled = jsonschema::JSONSchema::compile(cross_schema).unwrap();
        assert!(cross_compiled.validate(&valid).is_err());
    }

    #[test]
    fn native_drag_input_timing_reaches_the_provider_and_rejects_bad_options() {
        // Valid native parameters dispatch the timed drag once.
        let backend = Arc::new(FakeBackend {
            timed_drag_windows: true,
            timed_drag_supported: true,
            ..Default::default()
        });
        let provider = AtspiProvider::new(backend.clone()).unwrap();
        let observed = take_snapshot(&provider);
        provider
            .invoke(
                "desktop.linux_atspi.drag@1",
                timed_drag_args(&observed),
                Some(Duration::from_secs(2)),
            )
            .unwrap();
        assert_eq!(backend.writes.load(Ordering::SeqCst), 1);

        // Bad speed, bad seed, and path+timing are rejected before any input.
        let mutators: [fn(&mut Value); 3] = [
            |v| v["input_timing"]["speed"] = json!(0.4),
            |v| v["input_timing"]["seed"] = json!(-1),
            |v| {
                v["to"] = v["target"].clone();
                v["to_locator"] = v["locator"].clone();
                v["fraction"] = json!({"fx": 0.2, "fy": 0.5});
                v["to_fraction"] = json!({"fx": 0.8, "fy": 0.5});
                v["path"] =
                    json!([{"target": v["target"].clone(), "fraction": {"fx": 0.5, "fy": 0.5}}]);
            },
        ];
        for mutate in mutators {
            let backend = Arc::new(FakeBackend {
                timed_drag_windows: true,
                timed_drag_supported: true,
                ..Default::default()
            });
            let provider = AtspiProvider::new(backend.clone()).unwrap();
            let observed = take_snapshot(&provider);
            let mut args = timed_drag_args(&observed);
            mutate(&mut args);
            let error = provider
                .invoke(
                    "desktop.linux_atspi.drag@1",
                    args.clone(),
                    Some(Duration::from_secs(2)),
                )
                .unwrap_err();
            assert_eq!(error.code, "DRIVER.INVALID_REQUEST", "{args}");
            assert_eq!(backend.writes.load(Ordering::SeqCst), 0, "{args}");
        }
    }

    fn path_args(observed: &Value) -> Value {
        let target = json!({"snapshot_id": observed["snapshot_id"], "revision": observed["revision"], "node_id": "n0"});
        json!({"target": target, "locator": locator(), "to": target, "to_locator": locator(),
            "fraction": {"fx": 0.1, "fy": 0.1}, "to_fraction": {"fx": 0.9, "fy": 0.9},
            "path": [{"target": target, "fraction": {"fx": 0.8, "fy": 0.2}},
                     {"target": target, "fraction": {"fx": 0.2, "fy": 0.8}}]})
    }

    #[test]
    fn drag_path_freshly_captures_each_segment_without_publishing_worker_observations() {
        let backend = Arc::new(FakeBackend {
            path_supported: true,
            ..Default::default()
        });
        let provider = AtspiProvider::new(backend.clone()).unwrap();
        let observed = take_snapshot(&provider);
        let result = provider
            .invoke(
                "desktop.linux_atspi.drag@1",
                path_args(&observed),
                Some(Duration::from_secs(2)),
            )
            .unwrap();
        assert_eq!(
            result["backend_result"]["points"],
            json!([[14, 22], [42, 24], [18, 36], [46, 38]])
        );
        assert_eq!(result["backend_result"]["validated"], 5);
        assert_eq!(backend.captures.load(Ordering::SeqCst), 7);
        let state = provider.state.lock().unwrap();
        assert_eq!(
            state.revision, 2,
            "worker captures must not replace the provider's current state"
        );
        assert!(!state.current.as_ref().unwrap().valid);
    }

    #[test]
    fn drag_path_rejects_bad_anchors_before_capture_and_changed_geometry_before_next_motion() {
        for variant in ["foreign", "missing_fraction", "overflow", "destination"] {
            let backend = Arc::new(FakeBackend {
                path_supported: true,
                ..Default::default()
            });
            let provider = AtspiProvider::new(backend.clone()).unwrap();
            let observed = take_snapshot(&provider);
            let mut args = path_args(&observed);
            match variant {
                "foreign" => args["path"][0]["target"]["revision"] = json!(0),
                "missing_fraction" => {
                    args.as_object_mut().unwrap().remove("fraction");
                }
                "overflow" => args["path"] = json!(vec![args["path"][0].clone(); 33]),
                _ => args["to"]["node_id"] = json!("n1"),
            }
            assert_eq!(
                provider
                    .invoke(
                        "desktop.linux_atspi.drag@1",
                        args,
                        Some(Duration::from_secs(2))
                    )
                    .unwrap_err()
                    .code,
                "DRIVER.INVALID_REQUEST"
            );
            assert_eq!(backend.captures.load(Ordering::SeqCst), 1);
            assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
        }
        for (supported, changes_at, writes, code) in [
            (false, 0, 0, "DRIVER.ACTION_UNSUPPORTED"),
            (true, 3, 0, "DRIVER.STALE_SNAPSHOT"),
            (true, 4, 1, "DRIVER.STALE_SNAPSHOT"),
        ] {
            let backend = Arc::new(FakeBackend {
                path_supported: supported,
                path_changed_after: changes_at,
                ..Default::default()
            });
            let provider = AtspiProvider::new(backend.clone()).unwrap();
            let observed = take_snapshot(&provider);
            let error = provider
                .invoke(
                    "desktop.linux_atspi.drag@1",
                    path_args(&observed),
                    Some(Duration::from_secs(2)),
                )
                .unwrap_err();
            assert_eq!(error.code, code);
            assert_eq!(backend.writes.load(Ordering::SeqCst), writes);
            assert_eq!(
                error.effect,
                if writes == 0 {
                    "not_applied"
                } else {
                    "unknown"
                }
            );
        }
    }

    #[test]
    fn scoped_drag_reads_the_complete_window_for_occlusion_without_expanding_authority() {
        for mode in [1, 2, 3] {
            let backend = Arc::new(FakeBackend {
                depth: 2,
                path_supported: true,
                path_window_visibility: mode,
                ..Default::default()
            });
            let provider = AtspiProvider::new(backend.clone()).unwrap();
            let initial = take_snapshot(&provider);
            let scoped = provider.invoke("desktop.linux_atspi.snapshot_scope@1", json!({
                "target":{"snapshot_id":initial["snapshot_id"],"revision":initial["revision"],"node_id":"n2"},
                "locator":locator()
            }), Some(Duration::from_secs(2))).unwrap();
            let mut args = path_args(&scoped);
            args["target"]["node_id"] = json!("n2");
            args["to"]["node_id"] = json!("n2");
            for anchor in args["path"].as_array_mut().unwrap() {
                anchor["target"]["node_id"] = json!("n2");
            }
            let result = provider.invoke(
                "desktop.linux_atspi.drag@1",
                args,
                Some(Duration::from_secs(2)),
            );
            if mode == 1 {
                result.unwrap();
                assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
            } else {
                let error = result.unwrap_err();
                assert_eq!(
                    error.code,
                    if mode == 2 {
                        "DRIVER.POINT_NOT_PROVEN"
                    } else {
                        "DRIVER.SNAPSHOT_TRUNCATED"
                    }
                );
                assert_eq!(error.effect, "not_applied");
                assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
            }
            let state = provider.state.lock().unwrap();
            let current = state.current.as_ref().unwrap();
            assert_eq!(state.revision, 3, "window captures must remain private");
            assert_eq!(
                current.scope.as_ref().unwrap().root.object_path,
                "/org/a11y/save"
            );
            assert_eq!(current.members, BTreeSet::from(["n2".to_string()]));
            assert!(backend.scoped_captures.load(Ordering::SeqCst) >= 4);
        }
    }

    fn cross_snapshot(provider: &AtspiProvider, pid: u32) -> Value {
        provider
            .invoke(
                "desktop.linux_atspi.snapshot@1",
                json!({"application":{"process_id":pid}}),
                Some(Duration::from_secs(2)),
            )
            .unwrap()
    }

    fn cross_args(source: &Value, destination: &Value) -> Value {
        json!({"target":{"snapshot_id":source["snapshot_id"],"revision":source["revision"],"node_id":"n2"},
            "locator":locator(), "to":{"snapshot_id":destination["snapshot_id"],"revision":destination["revision"],"node_id":"n2"},
            "to_locator":locator(),"fraction":{"fx":0.1,"fy":0.2},"to_fraction":{"fx":0.9,"fy":0.8}})
    }

    #[test]
    fn cross_drag_keeps_both_original_resources_and_invalidates_every_retained_record() {
        let backend = Arc::new(FakeBackend {
            cross_supported: true,
            depth: 2,
            ..Default::default()
        });
        let provider = AtspiProvider::new(backend.clone()).unwrap();
        let source = cross_snapshot(&provider, 4242);
        let destination = cross_snapshot(&provider, 4243);
        let untouched = cross_snapshot(&provider, 4244);
        let result = provider
            .invoke(
                "desktop.linux_atspi.drag_between@1",
                cross_args(&source, &destination),
                Some(Duration::from_secs(5)),
            )
            .unwrap();
        assert_eq!(result["backend_result"]["source_pid"], 4242);
        assert_eq!(result["backend_result"]["destination_pid"], 4243);
        assert_eq!(result["backend_result"]["source_bus"], ":1.4242");
        assert_eq!(result["backend_result"]["destination_bus"], ":1.4243");
        assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
        let state = provider.state.lock().unwrap();
        assert_eq!(
            state.revision, 3,
            "private endpoint refreshes cannot publish observations"
        );
        assert_eq!(state.retained.len(), 3);
        assert!(state.retained.iter().all(|r| !r.valid));
        drop(state);
        for observed in [&source, &destination, &untouched] {
            assert_eq!(
                provider
                    .current_record(&observed["snapshot_id"], &observed["revision"])
                    .err()
                    .unwrap()
                    .code,
                "DRIVER.STALE_SNAPSHOT"
            );
        }
    }

    #[test]
    fn retained_resources_are_latest_per_identity_bounded_and_expiring() {
        let provider = AtspiProvider::new(Arc::new(FakeBackend {
            cross_supported: true,
            depth: 2,
            ..Default::default()
        }))
        .unwrap();
        let first = cross_snapshot(&provider, 4242);
        let replaced = cross_snapshot(&provider, 4242);
        assert!(provider
            .current_record(&first["snapshot_id"], &first["revision"])
            .is_err());
        assert!(provider
            .current_record(&replaced["snapshot_id"], &replaced["revision"])
            .is_ok());
        for pid in 4243..4259 {
            cross_snapshot(&provider, pid);
        }
        assert_eq!(provider.state.lock().unwrap().retained.len(), 16);
        assert!(provider
            .current_record(&replaced["snapshot_id"], &replaced["revision"])
            .is_err());
        let latest = cross_snapshot(&provider, 4260);
        {
            let mut state = provider.state.lock().unwrap();
            for r in &mut state.retained {
                r.created -= Duration::from_secs(301);
            }
        }
        assert!(provider
            .current_record(&latest["snapshot_id"], &latest["revision"])
            .is_err());
    }

    #[test]
    fn cross_drag_refuses_missing_stale_scope_path_and_unsupported_without_input() {
        for variant in ["stale", "path", "scope", "unsupported"] {
            let backend = Arc::new(FakeBackend {
                cross_supported: variant != "unsupported",
                depth: 2,
                ..Default::default()
            });
            let provider = AtspiProvider::new(backend.clone()).unwrap();
            let source = cross_snapshot(&provider, 4242);
            let destination = cross_snapshot(&provider, 4243);
            let mut args = cross_args(&source, &destination);
            match variant {
                "stale" => args["to"]["revision"] = json!(0),
                "path" => args["path"] = json!([]),
                "scope" => {
                    let mut state = provider.state.lock().unwrap();
                    state.retained.front_mut().unwrap().members.remove("n2");
                }
                _ => {}
            }
            assert!(provider
                .invoke(
                    "desktop.linux_atspi.drag_between@1",
                    args,
                    Some(Duration::from_secs(2))
                )
                .is_err());
            assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
            if variant != "unsupported" {
                assert!(provider
                    .state
                    .lock()
                    .unwrap()
                    .retained
                    .iter()
                    .all(|r| !r.valid));
            }
        }
    }

    #[test]
    fn provider_invocation_gate_obeys_deadline_and_cancellation_without_publication() {
        let backend = Arc::new(FakeBackend {
            cross_supported: true,
            depth: 2,
            ..Default::default()
        });
        let provider = Arc::new(AtspiProvider::new(backend.clone()).unwrap());
        cross_snapshot(&provider, 4242);
        let guard = provider.invocation_gate.lock().unwrap();
        let error = provider
            .invoke(
                "desktop.linux_atspi.snapshot@1",
                json!({"application":{"process_id":4243}}),
                Some(Duration::from_millis(20)),
            )
            .unwrap_err();
        assert_eq!(error.code, "DRIVER.TIMEOUT");
        let token = CancellationToken::new();
        let sent = token.clone();
        let p = provider.clone();
        let pending = std::thread::spawn(move || {
            p.invoke_cancellable(
                "desktop.linux_atspi.snapshot@1",
                json!({"application":{"process_id":4243}}),
                Some(Duration::from_secs(2)),
                &sent,
            )
        });
        std::thread::sleep(Duration::from_millis(20));
        token.cancel();
        assert_eq!(
            pending.join().unwrap().unwrap_err().code,
            "DRIVER.CANCELLED"
        );
        assert_eq!(backend.captures.load(Ordering::SeqCst), 1);
        assert_eq!(provider.state.lock().unwrap().retained.len(), 1);
        drop(guard);
        cross_snapshot(&provider, 4243);
        assert_eq!(provider.state.lock().unwrap().retained.len(), 2);
    }

    #[test]
    fn pointer_modifiers_are_validated_before_refresh_and_forwarded() {
        for modifiers in [
            json!(["ctrl", "ctrl"]),
            json!(["super"]),
            json!([1]),
            json!("ctrl"),
        ] {
            let backend = Arc::new(FakeBackend::default());
            let provider = AtspiProvider::new(backend.clone()).unwrap();
            let observed = take_snapshot(&provider);
            let args = json!({"target": {"snapshot_id": observed["snapshot_id"], "revision": observed["revision"], "node_id": "n0"}, "locator": locator(), "modifiers": modifiers});
            assert_eq!(
                provider
                    .invoke(
                        "desktop.linux_atspi.pointer_gesture@1",
                        args,
                        Some(Duration::from_secs(2))
                    )
                    .unwrap_err()
                    .code,
                "DRIVER.INVALID_REQUEST"
            );
            assert_eq!(backend.captures.load(Ordering::SeqCst), 1);
            assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
        }
        for action in ["pointer_gesture", "drag"] {
            let backend = Arc::new(FakeBackend {
                hit_chain: 1,
                ..Default::default()
            });
            let provider = AtspiProvider::new(backend.clone()).unwrap();
            let observed = take_snapshot(&provider);
            let target = json!({"snapshot_id": observed["snapshot_id"], "revision": observed["revision"], "node_id": "n0"});
            let mut args =
                json!({"target": target, "locator": locator(), "modifiers": ["ctrl", "shift"]});
            if action == "drag" {
                args["to"] = target;
                args["to_locator"] = locator();
            }
            let result = provider
                .invoke(
                    &format!("desktop.linux_atspi.{action}@1"),
                    args,
                    Some(Duration::from_secs(2)),
                )
                .unwrap();
            assert_eq!(
                result["backend_result"]["modifiers"],
                json!(["ctrl", "shift"])
            );
            assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn bounded_holds_validate_before_refresh_and_retain_observed_targets() {
        for extra in [
            json!({"hold_ms": 0}),
            json!({"hold_ms": 5001}),
            json!({"hold_ms": -1}),
            json!({"hold_ms": 1.5}),
            json!({"hold_ms": "100"}),
            json!({"hold_ms": null}),
            json!({"hold_ms": 100, "count": 2}),
            json!({"hold_ms": 100, "hover_ms": 100}),
            json!({"hold_ms": 100, "scroll": {"direction": "down"}}),
        ] {
            let backend = Arc::new(FakeBackend::default());
            let provider = AtspiProvider::new(backend.clone()).unwrap();
            let observed = take_snapshot(&provider);
            let mut args = json!({"target": {"snapshot_id": observed["snapshot_id"], "revision": observed["revision"], "node_id": "n0"}, "locator": locator()});
            args.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            assert_eq!(
                provider
                    .invoke(
                        "desktop.linux_atspi.pointer_gesture@1",
                        args,
                        Some(Duration::from_secs(2))
                    )
                    .unwrap_err()
                    .code,
                "DRIVER.INVALID_REQUEST"
            );
            assert_eq!(backend.captures.load(Ordering::SeqCst), 1);
            assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
        }
        for action in ["pointer_gesture", "drag", "key_chord"] {
            let backend = Arc::new(FakeBackend {
                hit_chain: 1,
                ..Default::default()
            });
            let provider = AtspiProvider::new(backend.clone()).unwrap();
            let observed = take_snapshot(&provider);
            let target = json!({"snapshot_id": observed["snapshot_id"], "revision": observed["revision"], "node_id": "n0"});
            let mut args = json!({"target": target, "locator": locator(), "hold_ms": 250});
            if action == "drag" {
                args["to"] = target;
                args["to_locator"] = locator();
            } else if action == "key_chord" {
                args["keys"] = json!(["ctrl", "a"]);
            }
            let result = provider
                .invoke(
                    &format!("desktop.linux_atspi.{action}@1"),
                    args.clone(),
                    Some(Duration::from_secs(2)),
                )
                .unwrap();
            assert_eq!(result["backend_result"]["hold_ms"], 250);
            assert_eq!(backend.captures.load(Ordering::SeqCst), 2);
            assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
            assert_eq!(
                provider
                    .invoke(
                        &format!("desktop.linux_atspi.{action}@1"),
                        args,
                        Some(Duration::from_secs(2))
                    )
                    .unwrap_err()
                    .code,
                "DRIVER.STALE_SNAPSHOT"
            );
            assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn recovered_focus_context_is_read_only_but_keeps_its_observed_child_usable() {
        let backend = Arc::new(FakeBackend {
            depth: 2,
            focus_context: true,
            ..Default::default()
        });
        let provider = AtspiProvider::new(backend.clone()).unwrap();
        let observed = take_snapshot(&provider);
        assert_eq!(observed["nodes"][1]["provenance"]["scope_context"], true);
        assert_eq!(observed["nodes"][1]["actions"], json!([]));
        assert!(!observed["nodes"][2]["actions"]
            .as_array()
            .unwrap()
            .is_empty());
        let context_target = json!({"snapshot_id": observed["snapshot_id"], "revision": observed["revision"], "node_id": "n1"});
        let context_locator = json!({"bus_name": ":1.42", "object_path": "/chain/1"});
        assert!(provider
            .invoke(
                "desktop.linux_atspi.snapshot_scope@1",
                json!({"target": context_target, "locator": context_locator}),
                Some(Duration::from_secs(2))
            )
            .is_err());
        assert!(provider.invoke("desktop.linux_atspi.find@1", json!({"snapshot_id": observed["snapshot_id"], "revision": observed["revision"], "locator": context_locator}), Some(Duration::from_secs(2))).is_err());
        assert!(provider
            .invoke(
                "desktop.linux_atspi.capture@1",
                json!({"target": context_target, "locator": context_locator}),
                Some(Duration::from_secs(2))
            )
            .is_err());
        assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
        let observed = take_snapshot(&provider);
        let target = json!({"snapshot_id": observed["snapshot_id"], "revision": observed["revision"], "node_id": "n2"});
        provider
            .invoke(
                "desktop.linux_atspi.invoke@1",
                json!({"target": target, "locator": locator()}),
                Some(Duration::from_secs(2)),
            )
            .unwrap();
        assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn proven_input_refusal_does_not_become_unknown_effect() {
        let backend = Arc::new(FakeBackend {
            hit_chain: 1,
            refused_input: true,
            ..Default::default()
        });
        let provider = AtspiProvider::new(backend.clone()).unwrap();
        let observed = take_snapshot(&provider);
        let error = provider.invoke("desktop.linux_atspi.pointer_gesture@1", json!({"target": {"snapshot_id": observed["snapshot_id"], "revision": observed["revision"], "node_id": "n0"}, "locator": locator()}), Some(Duration::from_secs(2))).unwrap_err();
        assert_eq!(error.code, "DRIVER.ACTION_FAILED");
        assert_eq!(error.effect, "not_applied");
        assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn cancelled_invocation_keeps_record_and_subscription_state_without_leaking_its_token() {
        let backend = Arc::new(FakeBackend {
            cancel_in_capture: true,
            ..Default::default()
        });
        let provider = AtspiProvider::new(backend.clone()).unwrap();
        let initial = take_snapshot(&provider);
        let args = json!({"target": {"snapshot_id": initial["snapshot_id"], "revision": initial["revision"], "node_id": "n0"}, "locator": locator()});
        let cancelled = CancellationToken::new();
        let error = provider
            .invoke_cancellable(
                "desktop.linux_atspi.focus@1",
                args.clone(),
                Some(Duration::from_secs(2)),
                &cancelled,
            )
            .unwrap_err();
        assert_eq!(error.code, "DRIVER.CANCELLED");
        assert_eq!(error.effect, "not_applied");
        assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
        assert_eq!(Arc::strong_count(&backend.subscription_lifetime), 1);
        assert!(backend.cancellation.is_none());
        // A fresh token shares the same original record and can finish the call.
        provider
            .invoke_cancellable(
                "desktop.linux_atspi.focus@1",
                args,
                Some(Duration::from_secs(2)),
                &CancellationToken::new(),
            )
            .unwrap();
        assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
        assert_eq!(Arc::strong_count(&backend.subscription_lifetime), 1);
        // The ordinary entry point also remains unaffected by the cancelled call.
        take_snapshot(&provider);
        assert!(backend.cancellation.is_none());
        assert_eq!(Arc::strong_count(&backend.subscription_lifetime), 1);
    }

    #[test]
    fn cancellation_after_native_dispatch_invalidates_the_observed_record() {
        let backend = Arc::new(FakeBackend {
            cancel_in_write: true,
            ..Default::default()
        });
        let provider = AtspiProvider::new(backend.clone()).unwrap();
        let initial = take_snapshot(&provider);
        let args = json!({"target": {"snapshot_id": initial["snapshot_id"], "revision": initial["revision"], "node_id": "n0"}, "locator": locator()});
        let error = provider
            .invoke_cancellable(
                "desktop.linux_atspi.invoke@1",
                args.clone(),
                Some(Duration::from_secs(2)),
                &CancellationToken::new(),
            )
            .unwrap_err();
        assert_eq!(error.code, "DRIVER.CANCELLED");
        assert_eq!(error.effect, "unknown");
        let stale = provider
            .invoke(
                "desktop.linux_atspi.invoke@1",
                args,
                Some(Duration::from_secs(2)),
            )
            .unwrap_err();
        assert_eq!(stale.code, "DRIVER.STALE_SNAPSHOT");
        assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn typing_cleanup_survives_cancellation_or_deadline_after_helper_reply() {
        for late in [false, true] {
            let provider = AtspiProvider::new(Arc::new(FakeBackend {
                late_write_success: late,
                cancel_in_write: !late,
                ..Default::default()
            }))
            .unwrap();
            let observed = take_snapshot(&provider);
            let error = provider.invoke_cancellable(
                "desktop.linux_atspi.type_text@1",
                json!({"target":{"snapshot_id":observed["snapshot_id"],"revision":observed["revision"],"node_id":"n0"},"locator":locator(),"text":"private"}),
                Some(Duration::from_millis(100)),
                &CancellationToken::new(),
            ).unwrap_err();
            assert_eq!(
                error.code,
                if late {
                    "DRIVER.TIMEOUT"
                } else {
                    "DRIVER.CANCELLED"
                }
            );
            assert_eq!(error.effect, "unknown");
            assert_eq!(error.details["keyboard_mapping"]["restore"], "restored");
            assert_eq!(error.details["input_progress"]["released"], true);
            assert!(!error.to_json().to_string().contains("private"));
        }
    }

    #[test]
    fn late_success_and_unknown_failure_invalidate_even_the_fresh_record() {
        for late in [true, false] {
            let backend = Arc::new(FakeBackend {
                late_write_success: late,
                uncertain_write_failure: !late,
                ..Default::default()
            });
            let provider = AtspiProvider::new(backend.clone()).unwrap();
            let initial = take_snapshot(&provider);
            let args = json!({"target": {"snapshot_id": initial["snapshot_id"], "revision": initial["revision"], "node_id": "n0"}, "locator": locator()});
            let error = provider
                .invoke(
                    "desktop.linux_atspi.invoke@1",
                    args,
                    Some(Duration::from_millis(50)),
                )
                .unwrap_err();
            assert_eq!(
                error.code,
                if late {
                    "DRIVER.TIMEOUT"
                } else {
                    "DRIVER.INPUT_FAILED"
                }
            );
            assert_eq!(error.effect, "unknown");
            if !late {
                assert_eq!(error.details["dispatch_started"], false);
            }
            let fresh = provider.state.lock().unwrap().current.clone().unwrap();
            assert!(!fresh.valid);
            assert_ne!(fresh.public["revision"], initial["revision"]);
            // Guessing the internally refreshed revision must not recover authority.
            let guessed = json!({"target": {"snapshot_id": fresh.public["snapshot_id"], "revision": fresh.public["revision"], "node_id": "n0"}, "locator": locator()});
            let stale = provider
                .invoke(
                    "desktop.linux_atspi.invoke@1",
                    guessed,
                    Some(Duration::from_secs(1)),
                )
                .unwrap_err();
            assert_eq!(stale.code, "DRIVER.STALE_SNAPSHOT");
            assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn keyboard_window_comes_from_observed_ancestry_including_read_only_context() {
        let provider = AtspiProvider::new(Arc::new(FakeBackend {
            depth: 2,
            ..Default::default()
        }))
        .unwrap();
        take_snapshot(&provider);
        let mut record = provider.state.lock().unwrap().current.clone().unwrap();
        record.public["nodes"][0]["role"] = json!("application");
        record.public["nodes"][1]["role"] = json!("frame");
        record.members.remove("n1");
        record.public["nodes"][1]["provenance"]["scope_context"] = json!(true);
        let window = input_window(&record, "n2").unwrap();
        assert_eq!(window.native, record.handles["n1"]);
        assert_eq!(
            window.bounds,
            parse_bounds(record.public["nodes"][1].get("bounds")).unwrap()
        );
        record.public["nodes"][2]["parent_id"] = json!("missing");
        assert!(input_window(&record, "n2").is_none());
        record.public["nodes"][2]["parent_id"] = json!("n1");
        record.public["nodes"][1]["bounds"]["width"] = json!(0);
        assert!(input_window(&record, "n2").is_none());
    }

    #[test]
    fn snapshot_and_exact_find_preserve_the_contract() {
        let provider = AtspiProvider::new(Arc::new(FakeBackend::default())).unwrap();
        let snapshot = take_snapshot(&provider);
        assert_eq!(snapshot["backend"], "fake_atspi");
        assert_eq!(snapshot["nodes"][0]["role"], "push_button");
        assert_eq!(snapshot["truncation_reasons"], json!([]));
        assert_eq!(
            snapshot["metadata"]["input_helper"],
            snapshot["session"]["input_helper"]
        );
        assert_eq!(
            snapshot["metadata"]["input_helper"]["code"],
            "DRIVER.HELPER_INCOMPATIBLE"
        );
        let found = provider.invoke("desktop.linux_atspi.find@1", json!({"snapshot_id": snapshot["snapshot_id"], "revision": snapshot["revision"], "locator": locator()}), Some(Duration::from_secs(2))).unwrap();
        assert_eq!(found["target"]["node_id"], "n0");
        assert_eq!(found["node"]["name"], "Save");
    }

    #[test]
    fn native_aliases_and_identity_locators_preserve_action_guards() {
        for (alias, duplicate, replaced, changed, node, expected_error) in [
            (true, false, false, false, "n1", None),
            (false, true, false, false, "n0", None),
            (
                true,
                false,
                true,
                false,
                "n1",
                Some("DRIVER.STALE_SNAPSHOT"),
            ),
            (
                true,
                false,
                false,
                true,
                "n1",
                Some("DRIVER.STALE_SNAPSHOT"),
            ),
        ] {
            let backend = Arc::new(FakeBackend {
                alias,
                duplicate,
                replaced,
                changed,
                ..Default::default()
            });
            let provider = AtspiProvider::new(backend.clone()).unwrap();
            let snapshot = take_snapshot(&provider);
            let mut selection = locator();
            if duplicate {
                selection["bus_name"] = json!(":1.42");
                selection["object_path"] = json!("/org/a11y/save");
            }
            let result = provider.invoke("desktop.linux_atspi.invoke@1", json!({
                "target": {"snapshot_id": snapshot["snapshot_id"], "revision": snapshot["revision"], "node_id": node},
                "locator": selection
            }), Some(Duration::from_secs(2)));
            if let Some(code) = expected_error {
                assert_eq!(result.unwrap_err().code, code);
                assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
            } else {
                result.unwrap();
                assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
            }
        }
    }

    #[test]
    fn ambiguous_and_truncated_snapshots_fail_closed() {
        let provider = AtspiProvider::new(Arc::new(FakeBackend {
            duplicate: true,
            ..Default::default()
        }))
        .unwrap();
        let snapshot = take_snapshot(&provider);
        let error = provider.invoke("desktop.linux_atspi.find@1", json!({"snapshot_id": snapshot["snapshot_id"], "revision": snapshot["revision"], "locator": {"role": "push_button", "name": "Save"}}), Some(Duration::from_secs(2))).unwrap_err();
        assert_eq!(error.code, "DRIVER.AMBIGUOUS");

        let provider = AtspiProvider::new(Arc::new(FakeBackend {
            truncated: true,
            ..Default::default()
        }))
        .unwrap();
        let snapshot = take_snapshot(&provider);
        assert_eq!(
            snapshot["truncation_reasons"],
            json!([{"code": "max_nodes", "limit": 1000}])
        );
        let error = provider.invoke("desktop.linux_atspi.find@1", json!({"snapshot_id": snapshot["snapshot_id"], "revision": snapshot["revision"], "locator": locator()}), Some(Duration::from_secs(2))).unwrap_err();
        assert_eq!(error.code, "DRIVER.SNAPSHOT_TRUNCATED");
    }

    #[test]
    fn select_requires_a_unique_enabled_observed_label_and_same_ordered_rows() {
        for (case, option, expected) in [
            ("same", "Large", ""),
            ("same", "Missing", "DRIVER.NOT_FOUND"),
            ("same", "Repeat", "DRIVER.AMBIGUOUS"),
            ("same", "Disabled", "DRIVER.ACTION_UNSUPPORTED"),
            ("same", "   ", "DRIVER.INVALID_REQUEST"),
            ("selection", "Large", "DRIVER.STALE_SNAPSHOT"),
            ("new_item", "Large", "DRIVER.STALE_SNAPSHOT"),
            ("new_duplicate", "Large", "DRIVER.STALE_SNAPSHOT"),
            ("moved", "Large", "DRIVER.STALE_SNAPSHOT"),
            ("disabled", "Large", "DRIVER.STALE_SNAPSHOT"),
            ("order", "Large", "DRIVER.STALE_SNAPSHOT"),
            ("popup", "Large", "DRIVER.STALE_SNAPSHOT"),
        ] {
            let backend = Arc::new(FakeBackend {
                combo: Some(case),
                ..Default::default()
            });
            let provider = AtspiProvider::new(backend.clone()).unwrap();
            let snapshot = take_snapshot(&provider);
            assert_eq!(snapshot["nodes"][0]["options"][1], "Large");
            let mut args = json!({"target":{"snapshot_id":snapshot["snapshot_id"],"revision":snapshot["revision"],"node_id":"n0"},
              "locator":{"role":"combo_box","name":"Save"},"option":option});
            let select = |args| {
                provider.invoke(
                    "desktop.linux_atspi.select@1",
                    args,
                    Some(Duration::from_secs(2)),
                )
            };
            args["target"]["revision"] = json!(999);
            if !option.trim().is_empty() {
                assert_eq!(
                    select(args.clone()).unwrap_err().code,
                    "DRIVER.STALE_SNAPSHOT"
                );
            }
            args["target"]["revision"] = snapshot["revision"].clone();
            let result = select(args);
            if expected.is_empty() {
                assert_eq!(result.unwrap()["backend_result"]["selected"], "Large");
                assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
            } else {
                let err = result.unwrap_err();
                assert_eq!(err.code, expected, "{case}");
                assert_eq!(err.effect, "not_applied");
                assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
            }
        }
    }

    #[test]
    fn gtk3_multiline_needs_a_last_state_check_even_without_a_draft_guard() {
        for gtk3_multiline in [[true, true], [true, false]] {
            let backend = Arc::new(FakeBackend {
                gtk3_multiline,
                draft: Some([(Some("old"), true); 2]),
                ..Default::default()
            });
            let provider = AtspiProvider::new(backend.clone()).unwrap();
            let snapshot = take_snapshot(&provider);
            assert!(!snapshot.to_string().contains("gtk3_multiline"));
            let args = json!({
                "target":{"snapshot_id":snapshot["snapshot_id"],"revision":snapshot["revision"],"node_id":"n0"},
                "locator":{"name":"Save"}, "text":"replacement"
            });
            let failure = provider
                .invoke(
                    "desktop.linux_atspi.set_text@1",
                    args,
                    Some(Duration::from_secs(2)),
                )
                .unwrap_err();
            assert_eq!(failure.code, "DRIVER.ACTION_UNSUPPORTED");
            assert_eq!(failure.effect, "not_applied");
            assert_eq!(failure.details["dispatched"], false);
            assert!(!failure.retryable);
            assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn guarded_set_text_needs_complete_equal_values_and_never_echoes_drafts() {
        let old = (Some("draft-A"), true);
        let edited = (Some("draft-B"), true);
        let empty = (Some(""), true);
        let missing = (None, false);
        let prefix = (Some("draft-A"), false);
        for (draft, guarded, late_edit, writes) in [
            ([old, old], true, false, 1),
            ([empty, empty], true, false, 1),
            ([old, edited], true, false, 0),
            ([empty, edited], true, false, 0),
            ([old, empty], true, false, 0),
            ([missing, missing], true, false, 0),
            ([missing, empty], true, false, 0),
            ([old, prefix], true, false, 0),
            ([prefix, old], true, false, 0),
            ([old, edited], false, false, 1),
            ([old, old], true, true, 0),
        ] {
            let backend = Arc::new(FakeBackend {
                draft: Some(draft),
                late_edit,
                ..Default::default()
            });
            let provider = AtspiProvider::new(backend.clone()).unwrap();
            let snapshot = take_snapshot(&provider);
            assert!(!snapshot.to_string().contains("complete_text"));
            let mut args = json!({
                "target":{"snapshot_id":snapshot["snapshot_id"],"revision":snapshot["revision"],"node_id":"n0"},
                "locator":{"name":"Save"}, "text":"draft-B"
            });
            if guarded {
                args["require_unchanged"] = json!(true);
            }
            let result = provider.invoke(
                "desktop.linux_atspi.set_text@1",
                args,
                Some(Duration::from_secs(2)),
            );
            if writes == 0 {
                let failure = result.unwrap_err();
                assert_eq!(failure.code, "DRIVER.FILL_CONFLICT");
                assert_eq!(failure.effect, "not_applied");
                assert_eq!(failure.details["dispatched"], false);
                assert!(!failure.retryable);
                assert!(!failure.to_json().to_string().contains("draft-"));
            } else {
                result.unwrap();
            }
            assert_eq!(backend.writes.load(Ordering::SeqCst), writes);
        }
    }

    #[test]
    fn check_requires_a_boolean_and_the_same_known_state_in_both_snapshots() {
        for (states, code) in [
            ([None, Some(false)], "DRIVER.ACTION_UNSUPPORTED"),
            ([Some(false), None], "DRIVER.STALE_SNAPSHOT"),
            ([Some(false), Some(true)], "DRIVER.STALE_SNAPSHOT"),
            ([Some(true), Some(false)], "DRIVER.STALE_SNAPSHOT"),
        ] {
            let backend = Arc::new(FakeBackend {
                checkbox: Some(states),
                ..Default::default()
            });
            let provider = AtspiProvider::new(backend.clone()).unwrap();
            let snapshot = take_snapshot(&provider);
            assert_eq!(snapshot["nodes"][0]["role"], "check_box");
            let mut args = json!({
                "target":{"snapshot_id":snapshot["snapshot_id"],"revision":snapshot["revision"],"node_id":"n0"},
                "locator":{"name":"Save"}
            });
            let check = |args| {
                provider
                    .invoke(
                        "desktop.linux_atspi.check@1",
                        args,
                        Some(Duration::from_secs(2)),
                    )
                    .unwrap_err()
            };
            assert_eq!(check(args.clone()).code, "DRIVER.INVALID_REQUEST");
            args["checked"] = json!("false");
            assert_eq!(check(args.clone()).code, "DRIVER.INVALID_REQUEST");
            assert_eq!(backend.captures.load(Ordering::SeqCst), 1);
            args["checked"] = json!(true);
            let err = check(args);
            assert_eq!(err.code, code);
            assert_eq!(err.effect, "not_applied");
            assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn write_actions_refresh_and_reject_semantic_staleness() {
        let backend = Arc::new(FakeBackend::default());
        let provider = AtspiProvider::new(backend.clone()).unwrap();
        let snapshot = take_snapshot(&provider);
        let result = provider.invoke("desktop.linux_atspi.pointer_click@1", json!({"target": {"snapshot_id": snapshot["snapshot_id"], "revision": snapshot["revision"], "node_id": "n0"}, "locator": locator()}), Some(Duration::from_secs(2))).unwrap();
        assert_eq!(
            result["backend_result"]["click_point"],
            json!({"x": 30, "y": 30})
        );
        assert_eq!(backend.writes.load(Ordering::SeqCst), 1);

        let backend = Arc::new(FakeBackend {
            changed: true,
            ..Default::default()
        });
        let provider = AtspiProvider::new(backend.clone()).unwrap();
        let snapshot = take_snapshot(&provider);
        let error = provider.invoke("desktop.linux_atspi.invoke@1", json!({"target": {"snapshot_id": snapshot["snapshot_id"], "revision": snapshot["revision"], "node_id": "n0"}, "locator": locator()}), Some(Duration::from_secs(2))).unwrap_err();
        assert_eq!(error.code, "DRIVER.STALE_SNAPSHOT");
        assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn pointer_hit_descends_containers_but_rejects_stuck_or_missing_hits() {
        for hit_chain in [1, 2, 3, 4] {
            let backend = Arc::new(FakeBackend {
                hit_chain,
                ..Default::default()
            });
            let provider = AtspiProvider::new(backend.clone()).unwrap();
            let snapshot = take_snapshot(&provider);
            let result = provider.invoke("desktop.linux_atspi.pointer_click@1", json!({
                "target":{"snapshot_id":snapshot["snapshot_id"],"revision":snapshot["revision"],"node_id":"n0"},
                "locator":locator()
            }), Some(Duration::from_secs(2)));
            if hit_chain == 1 {
                result.unwrap();
                assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
            } else {
                let error = result.unwrap_err();
                assert_eq!(error.code, "DRIVER.POINT_NOT_PROVEN");
                assert_eq!(error.effect, "not_applied");
                assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
            }
        }
    }

    #[test]
    fn pointer_hit_proof_starts_at_the_window_root() {
        // With ten ancestors "n9" sorts after "n10": a start picked by id
        // order would be the target's parent, below whatever covers it. The
        // root has no bounds, like an application, and is not hit tested.
        for (hit_chain, proven) in [(5, false), (6, true)] {
            assert_eq!(
                click_through_chain(hit_chain),
                proven,
                "hit chain {hit_chain}"
            );
        }
    }

    #[test]
    fn a_deepest_hit_the_snapshot_does_not_list_counts_inside_its_listed_parent() {
        // The hit is a leaf below what the snapshot lists. It proves the
        // target only when walking up from it reaches the target first.
        assert!(click_through_chain(7));
        assert!(!click_through_chain(8));
    }

    /// Click `n10` under ten containers; whether the hit proof let it through.
    fn click_through_chain(hit_chain: u8) -> bool {
        let backend = Arc::new(FakeBackend {
            hit_chain,
            depth: 10,
            ..Default::default()
        });
        let provider = AtspiProvider::new(backend.clone()).unwrap();
        let snapshot = take_snapshot(&provider);
        let result = provider.invoke("desktop.linux_atspi.pointer_click@1", json!({
            "target":{"snapshot_id":snapshot["snapshot_id"],"revision":snapshot["revision"],"node_id":"n10"},
            "locator":locator()
        }), Some(Duration::from_secs(2)));
        match result {
            Ok(_) => {
                assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
                true
            }
            Err(error) => {
                assert_eq!(error.code, "DRIVER.POINT_NOT_PROVEN");
                assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
                false
            }
        }
    }

    #[test]
    fn gestures_and_chords_are_reverified_and_mapped_to_x11_buttons() {
        let backend = Arc::new(FakeBackend::default());
        let provider = AtspiProvider::new(backend.clone()).unwrap();
        let invoke = |action: &str, extra: Value| {
            let snapshot = take_snapshot(&provider);
            let mut args = json!({"target": {"snapshot_id": snapshot["snapshot_id"], "revision": snapshot["revision"], "node_id": "n0"}, "locator": locator()});
            args.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            provider.invoke(
                &format!("desktop.linux_atspi.{action}@1"),
                args,
                Some(Duration::from_secs(2)),
            )
        };
        // Bounds are 10,20 40x20: a quarter across lands at x 20, the bottom edge is inset.
        let right = invoke(
            "pointer_gesture",
            json!({"button": "right", "fraction": {"fx": 0.25, "fy": 1.0}}),
        )
        .unwrap();
        assert_eq!(right["backend_result"]["point"], json!({"x": 20, "y": 38}));
        assert_eq!(
            right["backend_result"]["gesture"],
            "Click { button: 3, count: 1 }"
        );
        let wheel = invoke(
            "pointer_gesture",
            json!({"scroll": {"direction": "left", "notches": 2}}),
        )
        .unwrap();
        assert_eq!(
            wheel["backend_result"]["gesture"],
            "Wheel { button: 6, notches: 2 }"
        );
        let hover = invoke("pointer_gesture", json!({"hover_ms": 300})).unwrap();
        assert_eq!(hover["backend_result"]["gesture"], "Hover { ms: 300 }");
        let chord = invoke("key_chord", json!({"keys": ["ctrl", "a"]})).unwrap();
        assert_eq!(chord["backend_result"]["keys"], json!(["ctrl", "a"]));
        assert_eq!(backend.writes.load(Ordering::SeqCst), 4);

        for (action, extra) in [
            (
                "pointer_gesture",
                json!({"scroll": {"direction": "down"}, "count": 2}),
            ),
            ("pointer_gesture", json!({"hover_ms": 9000})),
            (
                "pointer_gesture",
                json!({"fraction": {"fx": 1.5, "fy": 0.5}}),
            ),
            ("key_chord", json!({"keys": ["ctrl", "a;rm"]})),
            ("key_chord", json!({"keys": []})),
            (
                "drag",
                json!({"to": {"snapshot_id": "x", "revision": 1, "node_id": "n0"}, "to_locator": locator(), "button": "side"}),
            ),
        ] {
            assert!(
                invoke(action, extra.clone()).is_err(),
                "{action} {extra} must be refused"
            );
        }
        assert_eq!(
            backend.writes.load(Ordering::SeqCst),
            4,
            "nothing refused reached input"
        );
    }

    #[test]
    fn timed_scroll_rechecks_group_starts_and_cancels_between_them() {
        for failure in 0..=6 {
            let backend = Arc::new(FakeBackend {
                depth: 2,
                path_window_visibility: 1,
                scroll_supported: true,
                scroll_failure: failure,
                ..Default::default()
            });
            let provider = AtspiProvider::new(backend.clone()).unwrap();
            let snapshot = take_snapshot(&provider);
            let token = CancellationToken::new();
            let result = provider.invoke_cancellable(
                "desktop.linux_atspi.pointer_gesture@1",
                json!({"target":{"snapshot_id":snapshot["snapshot_id"],"revision":snapshot["revision"],"node_id":"n2"},
                    "locator":locator(),"scroll":{"direction":"left","notches":7},
                    "fraction":{"fx":0.25,"fy":0.5},"input_timing":{"seed":42,"speed":2}}),
                Some(Duration::from_secs(2)), &token,
            );
            if failure == 0 {
                let result = result.unwrap();
                assert_eq!(result["backend_result"]["button"], 6);
                assert_eq!(result["backend_result"]["point"], json!([20, 30]));
                assert_eq!(result["backend_result"]["seed"], 42);
                assert_eq!(backend.writes.load(Ordering::SeqCst), 7);
            } else {
                let error = result.unwrap_err();
                assert_eq!(error.effect, "unknown", "{error:?}");
                let delivered = if failure == 3 { 1 } else { 3 };
                assert_eq!(
                    error.details["input_progress"]["delivered"], delivered,
                    "{error:?}"
                );
                assert_eq!(error.details["input_progress"]["released"], true);
                assert_eq!(backend.writes.load(Ordering::SeqCst), delivered);
            }
            // The action refreshes publicly once; phase reads stay private.
            assert_eq!(provider.state.lock().unwrap().revision, 2);
        }
    }

    #[test]
    fn timed_scroll_collects_only_before_moving_and_at_group_starts() {
        for notches in [1usize, 2, 3, 4, 7, 30] {
            let backend = Arc::new(FakeBackend {
                depth: 2,
                path_window_visibility: 1,
                scroll_supported: true,
                ..Default::default()
            });
            let provider = AtspiProvider::new(backend.clone()).unwrap();
            let snapshot = take_snapshot(&provider);
            provider.invoke(
                "desktop.linux_atspi.pointer_gesture@1",
                json!({"target":{"snapshot_id":snapshot["snapshot_id"],"revision":snapshot["revision"],"node_id":"n2"},
                    "locator":locator(),"scroll":{"direction":"down","notches":notches},
                    "input_timing":{"seed":42,"speed":1}}),
                Some(Duration::from_secs(2)),
            ).unwrap();
            assert_eq!(backend.writes.load(Ordering::SeqCst), notches);
            // Public observe + initial action refresh + pre-motion proof + groups.
            assert_eq!(
                backend.captures.load(Ordering::SeqCst),
                3 + notches.div_ceil(3)
            );
            assert_eq!(provider.state.lock().unwrap().revision, 2);
        }
    }

    #[test]
    fn timed_scroll_metadata_locators_keep_full_reads_even_for_null() {
        for condition in [
            json!({"description":"Save the document"}),
            json!({"description":null}),
            json!({"value":"original"}),
            json!({"value":null}),
            json!({"actions":["invoke"]}),
        ] {
            let backend = Arc::new(FakeBackend {
                depth: 2,
                path_window_visibility: 1,
                scroll_supported: true,
                scroll_metadata: Some((
                    (condition.get("description") != Some(&Value::Null))
                        .then(|| "Save the document".into()),
                    (condition["value"] == "original").then(|| "original".into()),
                )),
                scroll_metadata_changed: true,
                ..Default::default()
            });
            let provider = AtspiProvider::new(backend.clone()).unwrap();
            let snapshot = take_snapshot(&provider);
            let mut selected = locator();
            selected
                .as_object_mut()
                .unwrap()
                .extend(condition.as_object().unwrap().clone());
            let error = provider.invoke(
                "desktop.linux_atspi.pointer_gesture@1",
                json!({"target":{"snapshot_id":snapshot["snapshot_id"],"revision":snapshot["revision"],"node_id":"n2"},
                    "locator":selected,"scroll":{"direction":"down","notches":7},
                    "input_timing":{"seed":42,"speed":1}}),
                Some(Duration::from_secs(2)),
            ).unwrap_err();
            assert_eq!(
                error.code, "DRIVER.STALE_SNAPSHOT",
                "{condition}: {error:?}"
            );
            assert_eq!(error.details["input_progress"]["delivered"], 3);
            let purposes = backend.scroll_proof_purposes.lock().unwrap();
            assert_eq!(*purposes, vec![CapturePurpose::Observation; 3]);
        }
    }

    #[test]
    fn timed_scroll_scoped_proof_keeps_authorization_and_full_window_visibility() {
        for mode in [1, 2, 3, 6, 7] {
            let backend = Arc::new(FakeBackend {
                depth: 2,
                path_window_visibility: mode,
                scroll_supported: true,
                ..Default::default()
            });
            let provider = AtspiProvider::new(backend.clone()).unwrap();
            let snapshot = take_snapshot(&provider);
            let scoped = provider.invoke("desktop.linux_atspi.snapshot_scope@1", json!({
                "target":{"snapshot_id":snapshot["snapshot_id"],"revision":snapshot["revision"],"node_id":"n2"},
                "locator":locator()
            }), Some(Duration::from_secs(2))).unwrap();
            let result = provider.invoke("desktop.linux_atspi.pointer_gesture@1", json!({
                "target":{"snapshot_id":scoped["snapshot_id"],"revision":scoped["revision"],"node_id":"n2"},
                "locator":locator(),"scroll":{"direction":"down","notches":3},
                "input_timing":{"seed":42,"speed":1}
            }), Some(Duration::from_secs(2)));
            if matches!(mode, 1 | 6) {
                result.unwrap();
                assert_eq!(backend.writes.load(Ordering::SeqCst), 3);
            } else {
                let error = result.unwrap_err();
                assert_eq!(
                    error.code,
                    match mode {
                        2 => "DRIVER.POINT_NOT_PROVEN",
                        3 => "DRIVER.SNAPSHOT_TRUNCATED",
                        _ => "DRIVER.STALE_SNAPSHOT",
                    },
                    "mode {mode}: {error:?}"
                );
                assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
            }
            let current = provider.state.lock().unwrap().current.clone().unwrap();
            assert!(current.scope.is_some());
            assert_eq!(current.members.len(), 1);
        }
    }

    #[test]
    fn watching_is_routed_to_the_backend_and_validated() {
        let provider = AtspiProvider::new(Arc::new(FakeBackend::default())).unwrap();
        let call = |action: &str, args: Value| {
            provider.invoke(
                &format!("desktop.linux_atspi.{action}@1"),
                args,
                Some(Duration::from_secs(2)),
            )
        };
        let started = call("watch", json!({"application": {"bus_name": ":1.42"}})).unwrap();
        assert_eq!(started["capture_id"], "watch-1");
        let collected = call("collect", json!({"capture_id": "watch-1"})).unwrap();
        assert_eq!(collected["events"][0]["kind"], "click");
        assert_eq!(
            call("release", json!({"capture_id": "watch-1"})).unwrap()["released"],
            true
        );
        assert!(call("watch", json!({"application": "x"})).is_err());
        assert!(call("collect", json!({"capture_id": "watch-1", "extra": 1})).is_err());
    }

    #[test]
    fn capture_target_returns_a_host_managed_artifact() {
        let provider = AtspiProvider::new(Arc::new(FakeBackend::default())).unwrap();
        let snapshot = take_snapshot(&provider);
        let store = ArtifactStore::default();
        let result = provider.invoke_with_artifacts("desktop.linux_atspi.capture_target@1", json!({"target": {"snapshot_id": snapshot["snapshot_id"], "revision": snapshot["revision"], "node_id": "n0"}, "locator": locator(), "format": "png"}), Some(Duration::from_secs(2)), &store).unwrap();
        assert_eq!(result["frame"]["kind"], "ArtifactRef");
        assert!(result["frame"].get("path").is_none());
        assert!(!store.resolve(&result["frame"]).unwrap().is_empty());
    }

    #[test]
    fn scoped_capture_checks_private_window_before_reading_pixels() {
        for mode in 1..=7 {
            let backend = Arc::new(FakeBackend {
                depth: 2,
                path_window_visibility: mode,
                capture_only_target: true,
                ..Default::default()
            });
            let provider = AtspiProvider::new(backend.clone()).unwrap();
            let initial = take_snapshot(&provider);
            let scoped = provider.invoke("desktop.linux_atspi.snapshot_scope@1", json!({
                "target":{"snapshot_id":initial["snapshot_id"],"revision":initial["revision"],"node_id":"n2"},
                "locator":locator()
            }), Some(Duration::from_secs(2))).unwrap();
            let args = json!({"target":{"snapshot_id":scoped["snapshot_id"],"revision":scoped["revision"],"node_id":"n2"},"locator":locator()});
            let result = provider.invoke(
                "desktop.linux_atspi.capture@1",
                args,
                Some(Duration::from_secs(2)),
            );
            if matches!(mode, 1 | 6) {
                result.unwrap();
                assert_eq!(backend.pixel_captures.load(Ordering::SeqCst), 1);
            } else {
                let error = result.unwrap_err();
                assert_eq!(
                    error.code,
                    match mode {
                        2 => "DRIVER.ACTION_UNSUPPORTED",
                        3 => "DRIVER.SNAPSHOT_TRUNCATED",
                        4 | 5 => "DRIVER.PROTECTED_ELEMENT",
                        _ => "DRIVER.STALE_SNAPSHOT",
                    }
                );
                assert_eq!(
                    backend.pixel_captures.load(Ordering::SeqCst),
                    0,
                    "mode {mode}: unsafe pixels must never reach the backend"
                );
            }
            let state = provider.state.lock().unwrap();
            assert_eq!(
                state.revision, 3,
                "private window observation must not publish"
            );
            let current = state.current.as_ref().unwrap();
            assert_eq!(current.public["snapshot_id"], scoped["snapshot_id"]);
            assert_eq!(current.members, BTreeSet::from(["n2".to_string()]));
            assert_eq!(
                current.scope.as_ref().unwrap().root.object_path,
                "/org/a11y/save"
            );
        }
    }

    #[test]
    fn scoped_capture_cancellation_is_private_and_does_not_poison_the_next_call() {
        let backend = Arc::new(FakeBackend {
            depth: 2,
            path_window_visibility: 1,
            cancel_in_window_capture: true,
            ..Default::default()
        });
        let lifetime = Arc::strong_count(&backend.subscription_lifetime);
        let provider = AtspiProvider::new(backend.clone()).unwrap();
        let initial = take_snapshot(&provider);
        let scoped = provider.invoke("desktop.linux_atspi.snapshot_scope@1", json!({
            "target":{"snapshot_id":initial["snapshot_id"],"revision":initial["revision"],"node_id":"n2"},
            "locator":locator()
        }), Some(Duration::from_secs(2))).unwrap();
        let args = json!({"target":{"snapshot_id":scoped["snapshot_id"],"revision":scoped["revision"],"node_id":"n2"},"locator":locator()});
        let token = CancellationToken::new();
        let result = provider
            .invoke_cancellable(
                "desktop.linux_atspi.capture@1",
                args.clone(),
                Some(Duration::from_secs(2)),
                &token,
            )
            .unwrap_err();
        assert_eq!(result.code, "DRIVER.CANCELLED");
        assert_eq!(backend.pixel_captures.load(Ordering::SeqCst), 0);
        assert!(backend.cancellation.is_none());
        assert_eq!(Arc::strong_count(&backend.subscription_lifetime), lifetime);
        provider
            .invoke(
                "desktop.linux_atspi.capture@1",
                args,
                Some(Duration::from_secs(2)),
            )
            .unwrap();
        assert_eq!(backend.pixel_captures.load(Ordering::SeqCst), 1);
        assert_eq!(
            provider
                .state
                .lock()
                .unwrap()
                .current
                .as_ref()
                .unwrap()
                .public["snapshot_id"],
            scoped["snapshot_id"]
        );
    }

    #[test]
    fn window_actions_paste_clipboard_and_global_keys_are_validated_and_routed() {
        let backend = Arc::new(FakeBackend::default());
        let provider = AtspiProvider::new(backend.clone()).unwrap();
        let call = |action: &str, extra: Value| {
            let snapshot = take_snapshot(&provider);
            let mut args = json!({"target": {"snapshot_id": snapshot["snapshot_id"], "revision": snapshot["revision"], "node_id": "n0"}, "locator": locator()});
            args.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            provider.invoke(
                &format!("desktop.linux_atspi.{action}@1"),
                args,
                Some(Duration::from_secs(2)),
            )
        };
        let minimized = call("minimize", json!({})).unwrap();
        assert_eq!(minimized["backend_result"]["action"], "minimize");
        assert_eq!(minimized["backend_result"]["process_id"], 4242);
        assert_eq!(
            minimized["backend_result"]["bounds"],
            json!({"x": 10, "y": 20, "width": 40, "height": 20})
        );
        // The node does not offer maximize, so it is refused before input.
        assert_eq!(
            call("maximize", json!({})).unwrap_err().code,
            "DRIVER.ACTION_UNSUPPORTED"
        );
        let pasted = call("paste", json!({"text": "粘贴 text"})).unwrap();
        assert_eq!(pasted["backend_result"]["pasted"], "粘贴 text");
        for bad in [
            json!({"text": ""}),
            json!({"text": "x".repeat(4097)}),
            json!({}),
        ] {
            assert!(call("paste", bad.clone()).is_err(), "{bad}");
        }
        assert_eq!(backend.writes.load(Ordering::SeqCst), 2);

        let direct = |action: &str, args: Value| {
            provider.invoke(
                &format!("desktop.linux_atspi.{action}@1"),
                args,
                Some(Duration::from_secs(2)),
            )
        };
        let read = direct("clipboard_read", json!({"max_characters": 5})).unwrap();
        assert_eq!(read["text"], "héllo");
        assert_eq!(read["truncated"], true);
        let whole = direct("clipboard_read", json!({})).unwrap();
        assert_eq!(whole["characters"], 44);
        assert_eq!(whole["truncated"], false);
        assert!(direct("clipboard_read", json!({"max_characters": 0})).is_err());
        assert!(direct("clipboard_read", json!({"max_characters": 65_537})).is_err());

        assert_eq!(
            direct("global_key", json!({"keys": ["alt", "tab"]})).unwrap()["keys"],
            json!(["alt", "tab"])
        );
        for reserved in [
            json!(["ctrl", "alt", "backspace"]),
            json!(["ctrl", "alt", "delete"]),
            json!(["control", "alt", "l"]),
            json!(["super", "l"]),
            json!(["win", "L"]),
        ] {
            assert_eq!(
                direct("global_key", json!({"keys": reserved}))
                    .unwrap_err()
                    .code,
                "DRIVER.KEY_RESERVED"
            );
        }
        assert!(direct("global_key", json!({"keys": ["ctrl", "a;b"]})).is_err());
        assert_eq!(backend.writes.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn inline_capture_answers_a_png_and_keeps_the_observation_usable() {
        let backend = Arc::new(FakeBackend::default());
        let provider = AtspiProvider::new(backend.clone()).unwrap();
        let snapshot = take_snapshot(&provider);
        let target = json!({"snapshot_id": snapshot["snapshot_id"], "revision": snapshot["revision"], "node_id": "n0"});
        let shot = provider
            .invoke(
                "desktop.linux_atspi.capture@1",
                json!({"target": target, "locator": locator()}),
                Some(Duration::from_secs(2)),
            )
            .unwrap();
        assert_eq!(shot["format"], "png");
        assert_eq!(
            (shot["width"].clone(), shot["height"].clone()),
            (json!(1), json!(1))
        );
        assert!(shot["data"]
            .as_str()
            .is_some_and(|data| data.starts_with("iVBOR")));
        assert_eq!(shot["provenance"]["node_id"], "n0");
        // The read did not replace the caller's snapshot.
        provider
            .invoke(
                "desktop.linux_atspi.pointer_click@1",
                json!({"target": target, "locator": locator()}),
                Some(Duration::from_secs(2)),
            )
            .unwrap();
        assert!(provider
            .invoke(
                "desktop.linux_atspi.capture@1",
                json!({"target": target, "locator": locator(), "format": "png"}),
                Some(Duration::from_secs(2)),
            )
            .is_err());
    }

    fn detail_locator(within: Value) -> Value {
        json!({"role": "push_button", "name": "详情", "within": within})
    }

    fn panel_provider(change: Option<&'static str>) -> AtspiProvider {
        AtspiProvider::new(Arc::new(FakeBackend {
            panels: true,
            panels_change: change,
            ..Default::default()
        }))
        .unwrap()
    }

    fn find(
        provider: &AtspiProvider,
        snapshot: &Value,
        locator: Value,
    ) -> Result<Value, AutomationError> {
        provider.invoke(
            "desktop.linux_atspi.find@1",
            json!({
                "snapshot_id": snapshot["snapshot_id"],
                "revision": snapshot["revision"],
                "locator": locator,
            }),
            Some(Duration::from_secs(2)),
        )
    }

    #[test]
    fn find_within_resolves_a_unique_container_then_a_unique_leaf() {
        let provider = panel_provider(None);
        let snapshot = take_snapshot(&provider);
        for within in [
            json!({"name": "库存面板"}),
            json!({"name": "库存面板", "role": "panel"}),
            json!([{"name": "库存面板"}, {"role": "panel", "name": "库存面板"}]),
        ] {
            let found = find(&provider, &snapshot, detail_locator(within.clone()))
                .unwrap_or_else(|error| panic!("{within}: {error:?}"));
            assert_eq!(found["node"]["node_id"], "n5", "{within}");
        }
    }

    #[test]
    fn find_without_within_names_the_target_layer_and_readable_ancestors() {
        let provider = panel_provider(None);
        let snapshot = take_snapshot(&provider);
        let error = find(
            &provider,
            &snapshot,
            json!({"role": "push_button", "name": "详情"}),
        )
        .unwrap_err();
        assert_eq!(error.code, "DRIVER.AMBIGUOUS");
        assert_eq!(error.details["layer"], "target");
        assert_eq!(error.details["candidate_count"], 2);
        let candidates = error.details["candidates"].as_array().unwrap();
        for panel in ["销售面板", "库存面板"] {
            assert!(
                candidates
                    .iter()
                    .any(|candidate| candidate["ancestor"]["name"] == panel),
                "{panel}: {candidates:?}"
            );
        }
    }

    #[test]
    fn find_within_names_the_container_layer_and_missing_conditions() {
        let provider = panel_provider(None);
        let snapshot = take_snapshot(&provider);
        // The application and its filler share a name: the container is not unique.
        let error = find(
            &provider,
            &snapshot,
            detail_locator(json!({"name": "Fixture"})),
        )
        .unwrap_err();
        assert_eq!(error.code, "DRIVER.AMBIGUOUS");
        assert_eq!(error.details["layer"], "container");
        assert_eq!(error.details["candidate_count"], 2);
        // Narrowing the role leaves one container, but two leaves inside it.
        let error = find(
            &provider,
            &snapshot,
            detail_locator(json!({"name": "Fixture", "role": "filler"})),
        )
        .unwrap_err();
        assert_eq!(error.code, "DRIVER.AMBIGUOUS");
        assert_eq!(error.details["layer"], "target");

        let error = find(
            &provider,
            &snapshot,
            detail_locator(json!({"name": "不存在的面板"})),
        )
        .unwrap_err();
        assert_eq!(error.code, "DRIVER.NOT_FOUND");
        assert_eq!(error.details["layer"], "container");

        let error = find(
            &provider,
            &snapshot,
            json!({"role": "push_button", "name": "不存在", "within": {"name": "库存面板"}}),
        )
        .unwrap_err();
        assert_eq!(error.code, "DRIVER.NOT_FOUND");
        assert_eq!(error.details["layer"], "target");
        assert_eq!(error.details["within"], json!({"name": "库存面板"}));
    }

    #[test]
    fn find_within_requires_a_leaf_condition_and_bounded_containers() {
        let provider = panel_provider(None);
        let snapshot = take_snapshot(&provider);
        for locator in [
            json!({"within": {"name": "库存面板"}}),
            json!({"name": "详情", "within": {"role": "panel"}}),
            json!({"name": "详情", "within": {"name": ""}}),
            json!({"name": "详情", "within": {"name": "库存面板", "extra": true}}),
            json!({"name": "详情", "within": [{"name": "库存面板"}, {"name": "销售面板"}, {"name": "库存面板"}, {"name": "销售面板"}, {"name": "库存面板"}, {"name": "销售面板"}, {"name": "库存面板"}, {"name": "销售面板"}, {"name": "库存面板"}]}),
            json!({"name": "详情", "within": "库存面板"}),
        ] {
            let error = find(&provider, &snapshot, locator.clone())
                .expect_err(&format!("{locator} must be refused"));
            assert_eq!(error.code, "DRIVER.INVALID_REQUEST", "{locator}: {error:?}");
        }
    }

    #[test]
    fn actions_refuse_a_container_that_renamed_moved_or_changed_identity() {
        for change in ["rename", "move", "replace", "extra_container", "extra_leaf"] {
            let backend = Arc::new(FakeBackend {
                panels: true,
                panels_change: Some(change),
                ..Default::default()
            });
            let provider = AtspiProvider::new(backend.clone()).unwrap();
            let snapshot = take_snapshot(&provider);
            let error = provider
                .invoke(
                    "desktop.linux_atspi.invoke@1",
                    json!({
                        "target": {"snapshot_id": snapshot["snapshot_id"], "revision": snapshot["revision"], "node_id": "n5"},
                        "locator": detail_locator(json!({"name": "库存面板"})),
                    }),
                    Some(Duration::from_secs(2)),
                )
                .unwrap_err();
            assert_eq!(error.code, "DRIVER.STALE_SNAPSHOT", "{change}: {error:?}");
            assert_eq!(backend.writes.load(Ordering::SeqCst), 0, "{change}");
        }
    }

    #[test]
    fn actions_revalidate_an_unchanged_container_and_leaf() {
        let backend = Arc::new(FakeBackend {
            panels: true,
            ..Default::default()
        });
        let provider = AtspiProvider::new(backend.clone()).unwrap();
        let snapshot = take_snapshot(&provider);
        provider
            .invoke(
                "desktop.linux_atspi.invoke@1",
                json!({
                    "target": {"snapshot_id": snapshot["snapshot_id"], "revision": snapshot["revision"], "node_id": "n5"},
                    "locator": detail_locator(json!({"name": "库存面板"})),
                }),
                Some(Duration::from_secs(2)),
            )
            .unwrap();
        assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
    }
}
