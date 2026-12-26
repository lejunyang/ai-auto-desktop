use super::{
    driver_error, remaining, AtspiBackend, AutomationError, BackendNode, BackendSnapshot, Bounds,
    CapturePurpose, Gesture, Map, NativeRef, QtX11Window, Value, WindowAnchor, X11WindowBinding,
    MAX_FIELD_CHARS, MAX_NODES,
};
use atspi::proxy::accessible::AccessibleProxy;
use atspi::proxy::action::ActionProxy;
use atspi::proxy::application::ApplicationProxy;
use atspi::proxy::component::ComponentProxy;
use atspi::proxy::editable_text::EditableTextProxy;
use atspi::proxy::text::TextProxy;
use atspi::{CoordType, Interface, ObjectRef, State};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zbus::blocking::{connection, Connection, Proxy};

mod actions;
mod anchored_helper;
mod combo;
mod coordinates;
mod drag_between;
mod drag_path;
pub(super) mod file_dialog;
mod focus_discovery;
mod gtk3_input;
pub(super) mod gtk4_picker;
pub(super) mod kde_picker;
mod table;
mod timed_click;
mod timed_drag;
mod timed_scroll;
mod timed_typing;
mod typing_proof;
mod wayland_input;
use focus_discovery::FocusDiscovery;
pub use timed_click::check_x11_timed_click_support;
pub use timed_drag::check_x11_timed_drag_support;
pub use timed_scroll::check_x11_timed_scroll_support;
mod window_focus;
use window_focus::{
    append_window_args, append_window_proof_args, AnchoredKeyboard, GEOMETRY_FEATURE,
};

const REGISTRY_NAME: &str = "org.a11y.atspi.Registry";
const REGISTRY_PATH: &str = "/org/a11y/atspi/accessible/root";
const DBUS_NAME: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const DBUS_INTERFACE: &str = "org.freedesktop.DBus";
const ANCHORED_KEYBOARD: &str = "anchored-type-text";
const TEXT_EVENT_BARRIER: &str = "text-event-barrier";
const TEXT_CONFIRMATION_ACK: &str = "text-confirmation-ack-v1";
const TIMED_TYPING: &str = "timed-typing-v1";
const XTEST_OUTPUT_LIMIT: usize = 64 * 1024;
const CAPTURE_OUTPUT_LIMIT: usize = 64 * 1024 * 1024;
const CAPTURE_METADATA_LIMIT: usize = 64 * 1024;
/// How often a bounded read looks at the cancellation token.
const CANCELLATION_POLL: Duration = Duration::from_millis(1);

/// AT-SPI toolkits may include a null object in GetChildren (for example a
/// separator in a Qt menu). It is an absent child, not an inaccessible subtree.
/// Keep the wire count for comparison with ChildCount before removing nulls.
struct ChildReferences {
    items: Vec<NativeRef>,
    returned_count: usize,
}

impl ChildReferences {
    fn new(references: Vec<NativeRef>) -> Self {
        let returned_count = references.len();
        let items = references
            .into_iter()
            .filter(|reference| {
                !matches!(
                    reference.object_path.as_str(),
                    "/org/a11y/atspi/null" | "/org/a11y/atspi/accessible/null"
                )
            })
            .collect();
        Self {
            items,
            returned_count,
        }
    }

    /// Whether a node at the depth limit hides children: real references, or
    /// fewer references than ChildCount (an embedded socket lists none).
    /// Null placeholders that account for the whole count hide nothing.
    fn has_children_beyond(&self, child_count: usize) -> bool {
        !self.items.is_empty() || self.returned_count < child_count
    }
}

/// One accessible's children read by index. at-spi2-atk answers ChildCount and
/// GetChildAtIndex for an occupied AtkSocket (WebKitGTK embeds its web process
/// this way) while its GetChildren stays empty.
trait ChildIndexSource {
    /// Cancellation and deadline, checked before every call and after a
    /// failed one; the calls themselves stop when either runs out.
    fn checkpoint(&self) -> Result<(), AutomationError>;
    fn child_count(&self) -> Result<i32, AutomationError>;
    fn child_at(&self, index: i32) -> Result<NativeRef, AutomationError>;
}

struct IndexedChildren {
    children: ChildReferences,
    /// Why the indexed list is not the complete set of children.
    issue: Option<Value>,
}

/// Reads at most `room` of the `reported` children, then rereads ChildCount so
/// a list that changed while it was read is not taken as complete.
fn children_by_index(
    source: &impl ChildIndexSource,
    reported: usize,
    room: usize,
    max_nodes: usize,
    node_id: &str,
) -> Result<IndexedChildren, AutomationError> {
    let mut references = Vec::new();
    for index in 0..reported.min(room) {
        source.checkpoint()?;
        // `reported` came from an i32 ChildCount.
        match source.child_at(index as i32) {
            Ok(reference) => references.push(reference),
            Err(error) => {
                // A read cut short by the deadline or cancellation ends the
                // observation; it is not a missing child.
                source.checkpoint()?;
                return Ok(IndexedChildren {
                    children: ChildReferences::new(references),
                    issue: Some(
                        json!({"code": "child_index_unavailable", "node_id": node_id, "index": index, "error_code": error.code}),
                    ),
                });
            }
        }
    }
    source.checkpoint()?;
    let issue = if reported > room {
        Some(json!({"code": "max_nodes", "node_id": node_id, "limit": max_nodes}))
    } else {
        let current = source.child_count();
        source.checkpoint()?;
        match current {
            Ok(current) if usize::try_from(current).ok() == Some(reported) => None,
            Ok(current) => Some(
                json!({"code": "child_count_changed", "node_id": node_id, "reported_children": reported, "current_children": current}),
            ),
            Err(error) => Some(
                json!({"code": "child_count_unavailable", "node_id": node_id, "error_code": error.code}),
            ),
        }
    };
    Ok(IndexedChildren {
        children: ChildReferences::new(references),
        issue,
    })
}

struct IndexedTarget<'a> {
    backend: &'a LinuxBackend,
    target: &'a NativeRef,
    deadline: Instant,
}

impl ChildIndexSource for IndexedTarget<'_> {
    fn checkpoint(&self) -> Result<(), AutomationError> {
        self.backend.check_cancelled(false)?;
        remaining(self.deadline, false).map(|_| ())
    }

    fn child_count(&self) -> Result<i32, AutomationError> {
        self.backend.bounded_read(self.deadline, async {
            self.backend
                .accessible_async(self.target)
                .await?
                .child_count()
                .await
                .map_err(|error| native_failure("Accessible.ChildCount", self.target, error))
        })
    }

    fn child_at(&self, index: i32) -> Result<NativeRef, AutomationError> {
        let failure =
            |error: zbus::Error| native_failure("Accessible.GetChildAtIndex", self.target, error);
        let connection = self.backend.connection.inner();
        self.backend.bounded_read(self.deadline, async {
            let reply = connection
                .call_method(
                    Some(self.target.bus_name.as_str()),
                    self.target.object_path.as_str(),
                    Some("org.a11y.atspi.Accessible"),
                    "GetChildAtIndex",
                    &(index,),
                )
                .await
                .map_err(failure)?;
            let (bus_name, object_path): (String, zbus::zvariant::OwnedObjectPath) =
                reply.body().deserialize().map_err(failure)?;
            let object_path = object_path.as_str().to_string();
            // A sandboxed WebKit web process answers with the well-known name
            // it owns. Resolve it to the owner's unique name, the identity every
            // other reference and process lookup uses; a restarted process gets
            // a new one.
            let bus_name = if bus_name.starts_with(':') || bus_name.is_empty() {
                bus_name
            } else {
                connection
                    .call_method(
                        Some(DBUS_NAME),
                        DBUS_PATH,
                        Some(DBUS_INTERFACE),
                        "GetNameOwner",
                        &(bus_name.as_str(),),
                    )
                    .await
                    .and_then(|reply| reply.body().deserialize::<String>())
                    .map_err(failure)?
            };
            Ok(NativeRef {
                bus_name,
                object_path,
            })
        })
    }
}

fn capture_issue(reasons: &mut Vec<Value>, issue: Value) {
    // A broken application must not turn diagnostics into an unbounded output.
    if reasons.len() < 32 {
        reasons.push(issue);
    }
}

fn visible_and_enabled(states: Option<atspi::StateSet>) -> bool {
    states.is_some_and(|states| {
        [
            State::Enabled,
            State::Visible,
            State::Showing,
            State::Sensitive,
        ]
        .into_iter()
        .all(|state| states.contains(state))
    })
}

/// Embedded processes share the tree but not the root's toolkit or PID.
/// Qt 5 reports empty attributes on a QCheckBox. A failed read is different.
fn checkbox_verb(
    application: &Map<String, Value>,
    bus: &str,
    attributes: Option<&std::collections::HashMap<String, String>>,
) -> Option<&'static str> {
    let attributes = attributes?;
    if application.get("bus_name")? != bus || table::protected_attributes(attributes) {
        return None;
    }
    let version = application.get("toolkit_version")?.as_str()?;
    match (
        application.get("toolkit_name")?.as_str()?,
        attributes.get("toolkit").map(String::as_str),
    ) {
        ("gtk", Some("gtk")) if version.starts_with("3.") => Some("click"),
        ("Qt", None | Some("Qt")) if version.starts_with("5.") => Some("Toggle"),
        _ => None,
    }
}

/// The name libatspi (and ATK) gives a numeric role, which is what
/// GetRoleName answers. atspi-common's table matches it for every role but
/// Button, which libatspi calls "push button" like every other toolkit's
/// buttons in a snapshot.
fn atspi_role_name(role: atspi::Role) -> &'static str {
    match role {
        atspi::Role::Button => "push button",
        role => role.name(),
    }
}

/// GTK 4.8 reports SENSITIVE for usable widgets but omits ENABLED, and its
/// children usually omit SHOWING. Read Visible+Sensitive as usable only where
/// that mapping was verified: GTK 4.8 on X11, and GTK 4 on Wayland.
fn gtk4_semantic_states(
    toolkit: Option<&str>,
    version: &str,
    wayland: bool,
    states: Option<atspi::StateSet>,
) -> bool {
    let verified = if wayland {
        version.starts_with("4.")
    } else {
        version == "4.8" || version.starts_with("4.8.")
    };
    toolkit == Some("GTK")
        && verified
        && states.is_some_and(|s| s.contains(State::Visible) && s.contains(State::Sensitive))
}

/// Read-only GTK 3 text views still offer EditableText and can acknowledge
/// SetTextContents without changing the buffer. Other controls keep their rules.
fn gtk3_readonly_multiline(native_role: atspi::Role, states: Option<atspi::StateSet>) -> bool {
    native_role == atspi::Role::Text
        && states.is_some_and(|s| {
            s.contains(State::MultiLine)
                && (s.contains(State::ReadOnly) || !s.contains(State::Editable))
        })
}

/// GTK 4.8 gives a masked single-line GtkEntry the same Text role, states and
/// interfaces as a plain one; only MultiLine proves an ordinary text editor.
fn editable_multiline_text(native_role: atspi::Role, states: Option<atspi::StateSet>) -> bool {
    native_role == atspi::Role::Text
        && states.is_some_and(|s| {
            s.contains(State::Editable)
                && s.contains(State::MultiLine)
                && !s.contains(State::ReadOnly)
        })
}

// Qt 5 indexes AT-SPI text in UTF-16 code units, GTK 3 in Unicode scalars.
// Even a short returned string can be a prefix of a much longer Qt value.
fn complete_text(toolkit: Option<&str>, count: i32, text: &str) -> bool {
    (0..=MAX_FIELD_CHARS as i32).contains(&count)
        && match toolkit {
            Some("Qt") => text.encode_utf16().count() == count as usize,
            Some("gtk") => text.chars().count() == count as usize,
            _ => false,
        }
}

fn canonical_role(native_role: atspi::Role, role_name: &str) -> String {
    // Qt 5 GetRoleName reports the base EditableText role ("text") even when
    // GetRole correctly returns PasswordText. The numeric protocol role is
    // authoritative for protection; never infer it from labels or text values.
    if native_role == atspi::Role::PasswordText {
        "password_text".into()
    } else {
        super::normalize_role(role_name)
    }
}

fn secret_editable(role: &str, editable_interface: bool, states: atspi::StateSet) -> bool {
    matches!(role, "password_text" | "password")
        && editable_interface
        && [State::Editable, State::Enabled, State::Sensitive]
            .into_iter()
            .all(|state| states.contains(state))
}

fn check_fcitx_text_input(session: &Connection) -> Result<(), AutomationError> {
    let query_error = |error: zbus::Error| {
        driver_error(
            "DRIVER.INPUT_METHOD_UNVERIFIED",
            "cannot verify the focused Fcitx5 input method before typing; use set_text/fill",
        )
        .with_detail("reason", json!(error.to_string()))
        .with_detail("input_dispatched", json!(false))
    };
    let bus = Proxy::new(session, DBUS_NAME, DBUS_PATH, DBUS_INTERFACE).map_err(query_error)?;
    let running: bool = bus
        .call("NameHasOwner", &("org.fcitx.Fcitx5",))
        .map_err(query_error)?;
    if !running {
        return Ok(());
    }
    let controller = Proxy::new(
        session,
        "org.fcitx.Fcitx5",
        "/controller",
        "org.fcitx.Fcitx.Controller1",
    )
    .map_err(query_error)?;
    let method: String = controller
        .call("CurrentInputMethod", &())
        .map_err(query_error)?;
    if !method.starts_with("keyboard-") || method == "keyboard-" {
        return Err(driver_error(
            "DRIVER.INPUT_METHOD_ACTIVE",
            "Fcitx5 may compose synthetic keystrokes; switch the target to a keyboard input method or use set_text/fill",
        )
        .with_detail("input_method", json!(method))
        .with_detail("input_dispatched", json!(false)));
    }
    Ok(())
}

/// An application as listed, and why it did not answer when it did not.
type ListedApplication = (Map<String, Value>, Option<AutomationError>);

#[derive(Clone)]
pub struct LinuxBackend {
    session_bus: Connection,
    connection: Connection,
    recordings: Arc<Mutex<BTreeMap<String, LinuxRecorder>>>,
    input_helper_status: Arc<Mutex<Value>>,
    accessibility_address: String,
    focus_discovery: Arc<Mutex<Option<FocusDiscovery>>>,
    cancellation: Option<super::CancellationToken>,
    path_validation_busy: Arc<AtomicBool>,
    coordinate_maps: Arc<Mutex<VecDeque<coordinates::CoordinateMap>>>,
    coordinate_qt_buses: Arc<Mutex<BTreeSet<String>>>,
    geometry_read_busy: Arc<AtomicBool>,
}

impl LinuxBackend {
    pub fn new() -> Result<Self, AutomationError> {
        let session = session_info();
        let session_bus = connection::Builder::session()
            .and_then(|builder| builder.method_timeout(Duration::from_secs(3)).build())
            .map_err(|error| unavailable("session bus is unavailable", &session, error))?;
        let bus = Proxy::new(
            &session_bus,
            "org.a11y.Bus",
            "/org/a11y/bus",
            "org.a11y.Bus",
        )
        .and_then(|proxy| proxy.call::<_, _, String>("GetAddress", &()))
        .map_err(|error| unavailable("AT-SPI bus address is unavailable", &session, error))?;
        let connection = connection::Builder::address(bus.as_str())
            .and_then(|builder| builder.method_timeout(Duration::from_secs(3)).build())
            .map_err(|error| {
                unavailable("AT-SPI accessibility bus is unavailable", &session, error)
            })?;
        let backend = Self {
            session_bus,
            connection,
            recordings: Arc::new(Mutex::new(BTreeMap::new())),
            input_helper_status: Arc::new(Mutex::new(
                json!({"ready": false, "code": "not_probed"}),
            )),
            accessibility_address: bus,
            focus_discovery: Arc::new(Mutex::new(None)),
            cancellation: None,
            path_validation_busy: Arc::new(AtomicBool::new(false)),
            coordinate_maps: Arc::new(Mutex::new(VecDeque::new())),
            coordinate_qt_buses: Arc::new(Mutex::new(BTreeSet::new())),
            geometry_read_busy: Arc::new(AtomicBool::new(false)),
        };
        backend.children(&Self::root_ref(), Instant::now() + Duration::from_secs(3))?;
        Ok(backend)
    }

    fn check_cancelled(&self, dispatched: bool) -> Result<(), AutomationError> {
        match &self.cancellation {
            Some(token) => token.check().map_err(|error| {
                error.with_effect(if dispatched { "unknown" } else { "not_applied" })
            }),
            None => Ok(()),
        }
    }

    /// Awaits an AT-SPI read for no longer than the request allows. The bus
    /// connection's method timeout may be longer than the time left, and a
    /// stalled application must not hold off cancellation either; losing the
    /// race drops the pending call, whose late reply is then discarded.
    fn bounded_read<T>(
        &self,
        deadline: Instant,
        read: impl std::future::Future<Output = Result<T, AutomationError>>,
    ) -> Result<T, AutomationError> {
        let interrupted = async {
            loop {
                self.check_cancelled(false)?;
                let left = remaining(deadline, false)?;
                let delay = if self.cancellation.is_some() {
                    left.min(CANCELLATION_POLL)
                } else {
                    left
                };
                async_io::Timer::after(delay).await;
            }
        };
        zbus::block_on(futures_lite::future::race(read, interrupted))
    }

    fn run_helper(
        &self,
        path: &Path,
        args: &[String],
        input: Option<&[u8]>,
        deadline: Instant,
        stdout_limit: usize,
        stderr_limit: usize,
    ) -> Result<HelperOutput, AutomationError> {
        run_helper_cancellable(
            path,
            args,
            input,
            deadline,
            stdout_limit,
            stderr_limit,
            self.cancellation.as_ref(),
        )
    }

    fn root_ref() -> NativeRef {
        NativeRef {
            bus_name: REGISTRY_NAME.into(),
            object_path: REGISTRY_PATH.into(),
        }
    }

    fn check_text_input_method(&self, deadline: Instant) -> Result<(), AutomationError> {
        remaining(deadline, false)?;
        check_fcitx_text_input(&self.session_bus)?;
        remaining(deadline, false)?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn type_text_mode(
        &self,
        target: &NativeRef,
        window: Option<&WindowAnchor>,
        text: &str,
        keys: bool,
        process_id: u32,
        deadline: Instant,
        interval: Option<Duration>,
    ) -> Result<Value, AutomationError> {
        let mut args = vec![
            "type-text".to_string(),
            "--expected-pid".into(),
            process_id.to_string(),
            "--text-event-barrier".into(),
            "required".into(),
        ];
        if keys {
            args.extend(["--mode".into(), "keys".into()]);
        }
        let (support, focus) = self.prepare_anchored_keyboard(
            if keys { "type-text-keys" } else { "type-text" },
            target,
            window,
            process_id,
            deadline,
            &mut args,
        )?;
        // Unicode insertion cannot silently become IME composition. Explicit
        // keys mode intentionally participates in the current input method.
        if !keys {
            self.check_text_input_method(deadline)
                .map_err(after_focus)?;
        }
        let strokes = text.chars().count();
        let confirmation_in_ack = interval.is_some() && support.has(TEXT_CONFIRMATION_ACK);
        if confirmation_in_ack {
            args.extend(["--text-confirmation-ack".into(), "required".into()]);
        }
        let mut timing = interval.map(|interval| {
            anchored_helper::FixedInterval::new(interval, strokes, deadline, confirmation_in_ack)
        });
        let input = self
            .run_anchored_keyboard(AnchoredKeyboard {
                support: &support,
                args,
                payload: Some(text.as_bytes()),
                plan: None,
                strokes,
                target,
                process_id,
                deadline,
                phase: "keyboard_dispatch",
                minimum_events: 2,
                timing: timing.as_mut(),
                timed: None,
                validate: None,
            })
            .map_err(|error| match &timing {
                Some(timing) => error.with_detail("input_timing", timing.receipt()),
                None => error,
            })?;
        let mut result = json!({"native_interface": "Component.grab_focus -> XTEST", "focus": focus,
            "input": input, "synthetic_input": true, "mode": if keys { "keys" } else { "unicode" }});
        if let Some(timing) = timing {
            result["input_timing"] = timing.receipt();
        }
        Ok(result)
    }

    fn native(reference: ObjectRef) -> NativeRef {
        NativeRef {
            bus_name: reference.name.as_str().to_string(),
            object_path: reference.path.as_str().to_string(),
        }
    }

    fn accessible<'a>(
        &'a self,
        target: &'a NativeRef,
    ) -> Result<AccessibleProxy<'a>, AutomationError> {
        zbus::block_on(self.accessible_async(target))
    }

    async fn accessible_async<'a>(
        &'a self,
        target: &'a NativeRef,
    ) -> Result<AccessibleProxy<'a>, AutomationError> {
        let builder = AccessibleProxy::builder(self.connection.inner())
            .destination(target.bus_name.as_str())
            .and_then(|builder| builder.path(target.object_path.as_str()))
            .map_err(|error| native_failure("Accessible proxy", target, error))?;
        builder
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .map_err(|error| native_failure("Accessible proxy", target, error))
    }

    fn children(
        &self,
        target: &NativeRef,
        deadline: Instant,
    ) -> Result<Vec<NativeRef>, AutomationError> {
        Ok(self.child_references(target, deadline)?.items)
    }

    fn child_references(
        &self,
        target: &NativeRef,
        deadline: Instant,
    ) -> Result<ChildReferences, AutomationError> {
        remaining(deadline, false)?;
        let children = zbus::block_on(self.accessible(target)?.get_children())
            .map_err(|error| native_failure("Accessible.GetChildren", target, error))?;
        remaining(deadline, false)?;
        if children.len() > MAX_NODES {
            return Err(driver_error(
                "DRIVER.OUTPUT_TOO_LARGE",
                "Accessible.GetChildren exceeded the hard fan-out limit",
            ));
        }
        Ok(ChildReferences::new(
            children.into_iter().map(Self::native).collect(),
        ))
    }

    fn direct_windows(
        &self,
        app: &NativeRef,
        deadline: Instant,
    ) -> Result<Vec<NativeRef>, AutomationError> {
        let children = self.child_references(app, deadline)?;
        let count = zbus::block_on(self.accessible(app)?.child_count())
            .map_err(|e| native_failure("application window count", app, e))?;
        let mut paths = BTreeSet::new();
        if usize::try_from(count).ok() != Some(children.returned_count)
            || children.items.len() > 128
            || children
                .items
                .iter()
                .any(|child| child.bus_name != app.bus_name || !paths.insert(&child.object_path))
        {
            return Err(driver_error(
                "DRIVER.COORDINATE_UNPROVEN",
                "complete direct-window inventory unavailable",
            ));
        }
        Ok(children.items)
    }

    fn process_id(&self, bus_name: &str) -> Option<u32> {
        zbus::block_on(self.process_id_async(bus_name))
    }

    async fn process_id_async(&self, bus_name: &str) -> Option<u32> {
        zbus::Proxy::new(
            self.connection.inner(),
            DBUS_NAME,
            DBUS_PATH,
            DBUS_INTERFACE,
        )
        .await
        .ok()?
        .call("GetConnectionUnixProcessID", &(bus_name,))
        .await
        .ok()
    }

    /// What an application says of itself, and why some of it is missing if it
    /// stopped answering by `until`.
    async fn read_application(&self, target: &NativeRef, until: Instant) -> ListedApplication {
        let process_id = self.process_id_async(&target.bus_name).await;
        // The executable's file name, as desktop launch matches a new window
        // of the same program when a launcher hands over to another process.
        let process_name = process_id.and_then(|pid| {
            std::fs::read_link(format!("/proc/{pid}/exe"))
                .ok()
                .and_then(|path| path.file_name()?.to_str().map(str::to_string))
        });
        let mut asked = Asked {
            until,
            silent: false,
        };
        let (mut name, mut locale) = (None, None);
        if let Ok(accessible) = self.accessible_async(target).await {
            name = asked.read(accessible.name()).await;
            locale = asked.read(accessible.locale()).await;
        }
        let application = ApplicationProxy::builder(self.connection.inner())
            .destination(target.bus_name.as_str())
            .and_then(|builder| builder.path(target.object_path.as_str()))
            .map(|builder| builder.cache_properties(zbus::proxy::CacheProperties::No));
        let application = match application {
            Ok(builder) => builder.build().await.ok(),
            Err(_) => None,
        };
        let (mut toolkit_name, mut toolkit_version) = (None, None);
        let (mut atspi_version, mut application_id) = (None, None);
        if let Some(proxy) = application {
            toolkit_name = asked.read(proxy.toolkit_name()).await;
            toolkit_version = asked.read(proxy.version()).await;
            atspi_version = asked.read(proxy.atspi_version()).await;
            application_id = asked.read(proxy.id()).await;
        }
        let info = Map::from_iter([
            ("bus_name".into(), json!(target.bus_name)),
            ("object_path".into(), json!(target.object_path)),
            ("name".into(), optional_text(name)),
            ("process_id".into(), json!(process_id)),
            ("process_name".into(), optional_text(process_name)),
            ("toolkit_name".into(), optional_text(toolkit_name)),
            ("toolkit_version".into(), optional_text(toolkit_version)),
            ("atspi_version".into(), optional_text(atspi_version)),
            ("application_id".into(), json!(application_id)),
            ("locale".into(), optional_text(locale)),
        ]);
        let silent = asked.silent.then(|| {
            native_failure("Application properties", target, "timed out")
                .with_detail("application_responding", json!(false))
                .with_detail("process_id", json!(process_id))
                .with_detail(
                    "hint",
                    json!("Application properties timed out on this read. Wait, refresh the list and confirm the same application before observing it."),
                )
        });
        (info, silent)
    }

    fn application_info(
        &self,
        target: &NativeRef,
        deadline: Instant,
    ) -> Result<Map<String, Value>, AutomationError> {
        let read = async { Ok(self.read_application(target, deadline).await) };
        Ok(self.bounded_read(deadline, read)?.0)
    }

    /// Reads the applications side by side, so that one which does not answer
    /// costs its own wait only, and leaves some of the time for the caller.
    fn read_applications(
        &self,
        targets: &[NativeRef],
        deadline: Instant,
    ) -> Result<Vec<ListedApplication>, AutomationError> {
        let left = remaining(deadline, false)?;
        let until = deadline - (left / 5).min(Duration::from_millis(200));
        let reads = targets
            .iter()
            .map(|target| self.read_application(target, until));
        let reads = side_by_side(reads.collect());
        self.bounded_read(deadline, async { Ok(reads.await) })
    }

    fn resolve_application(
        &self,
        selector: &Map<String, Value>,
        deadline: Instant,
    ) -> Result<(NativeRef, Map<String, Value>), AutomationError> {
        // What the bus itself knows needs no answer from an application, so a
        // stuck one holds up only the selectors that could mean it.
        let mut targets = self.children(&Self::root_ref(), deadline)?;
        let excluded =
            |key: &str, actual: Value| selector.get(key).is_some_and(|wanted| *wanted != actual);
        targets.retain(|target| {
            !excluded("bus_name", json!(target.bus_name))
                && !excluded("object_path", json!(target.object_path))
                && !(selector.contains_key("process_id")
                    && excluded("process_id", json!(self.process_id(&target.bus_name))))
        });
        let (mut matched, mut unanswered) = (Vec::new(), None);
        for (target, (info, silent)) in targets
            .iter()
            .zip(self.read_applications(&targets, deadline)?)
        {
            let differs = selector.iter().any(|(key, wanted)| {
                let actual = info.get(key);
                let unread = silent.is_some() && actual.is_some_and(Value::is_null);
                actual != Some(wanted) && !unread
            });
            if differs {
                continue;
            }
            match silent {
                // It may be the one that was meant: never settle for another.
                Some(error) => unanswered = unanswered.or(Some(error)),
                None => matched.push((target.clone(), info)),
            }
        }
        if matched.len() > 1 {
            return Err(driver_error(
                "DRIVER.AMBIGUOUS",
                "application selector matched multiple AT-SPI applications",
            )
            .with_detail("candidate_count", json!(matched.len())));
        }
        match (unanswered, matched.pop()) {
            (Some(error), _) => Err(error),
            (None, Some(one)) => Ok(one),
            (None, None) => Err(driver_error(
                "DRIVER.NOT_FOUND",
                "application selector matched no AT-SPI application",
            )),
        }
    }

    fn action_proxy<'a>(
        &'a self,
        target: &'a NativeRef,
    ) -> Result<ActionProxy<'a>, AutomationError> {
        let builder = ActionProxy::builder(self.connection.inner())
            .destination(target.bus_name.as_str())
            .and_then(|builder| builder.path(target.object_path.as_str()))
            .map_err(|error| native_failure("Action proxy", target, error))?;
        zbus::block_on(
            builder
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build(),
        )
        .map_err(|error| native_failure("Action proxy", target, error))
    }

    fn text_proxy<'a>(&'a self, target: &'a NativeRef) -> Option<TextProxy<'a>> {
        let builder = TextProxy::builder(self.connection.inner())
            .destination(target.bus_name.as_str())
            .and_then(|builder| builder.path(target.object_path.as_str()))
            .ok()?;
        zbus::block_on(
            builder
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build(),
        )
        .ok()
    }

    fn component_proxy<'a>(
        &'a self,
        target: &'a NativeRef,
    ) -> Result<ComponentProxy<'a>, AutomationError> {
        let builder = ComponentProxy::builder(self.connection.inner())
            .destination(target.bus_name.as_str())
            .and_then(|builder| builder.path(target.object_path.as_str()))
            .map_err(|error| native_failure("Component proxy", target, error))?;
        zbus::block_on(
            builder
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build(),
        )
        .map_err(|error| native_failure("Component proxy", target, error))
    }

    /// Pointer input is proven by live hit tests, with window focus for modifiers.
    #[allow(clippy::too_many_arguments)]
    fn run_pointer_input(
        &self,
        target: &NativeRef,
        window: Option<&WindowAnchor>,
        destination_window: Option<&WindowAnchor>,
        mut args: Vec<String>,
        minimum_events: u64,
        process_id: u32,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        self.check_cancelled(false)?;
        let support = self.probe_input(deadline)?;
        if self.cancellation.is_some() {
            support.require("cooperative-cancel")?;
        }
        let bound_drag = args[0] == "drag";
        if bound_drag {
            DragKind::Straight.require(&support)?;
        } else {
            support.require(&args[0])?;
        }
        if args.iter().any(|arg| arg == "--hold-ms") {
            support.require("bounded-hold")?;
        }
        let modified = args.iter().any(|arg| arg == "--modifiers");
        if modified {
            support.require("pointer-modifiers")?;
            support.require_keyboard_route()?;
        }
        if modified || bound_drag {
            let window = window.ok_or_else(|| {
                driver_error(
                    "DRIVER.ACTION_UNSUPPORTED",
                    "input requires an observed top-level window",
                )
            })?;
            let binding = if modified {
                self.verify_window_with_helper(
                    target,
                    window,
                    process_id,
                    deadline,
                    &support.path,
                    true,
                )?
            } else {
                window.input_binding()?
            };
            append_window_args(&mut args, "--window-", window, Some(binding));
        }
        if bound_drag {
            let destination = destination_window.ok_or_else(|| {
                driver_error(
                    "DRIVER.ACTION_UNSUPPORTED",
                    "drag requires an observed destination window",
                )
            })?;
            append_window_args(
                &mut args,
                "--destination-window-",
                destination,
                Some(destination.input_binding()?),
            );
        }
        args.extend([
            "--deadline-monotonic-ns".into(),
            monotonic_deadline_ns(deadline)?.to_string(),
        ]);
        let output = self.run_helper(
            &support.path,
            &args,
            None,
            deadline,
            XTEST_OUTPUT_LIMIT,
            XTEST_OUTPUT_LIMIT,
        )?;
        parse_input_helper(output, "input_dispatch", minimum_events, process_id)
    }

    fn helper(&self, kind: HelperKind) -> Result<PathBuf, AutomationError> {
        let (environment, file_name, repository_name) = match kind {
            HelperKind::Input => (
                "AAD_LINUX_XTEST_HELPER",
                "aad-linux-xtest-helper",
                "x11_xtest_helper",
            ),
            HelperKind::Capture => (
                "AAD_LINUX_CAPTURE_HELPER",
                "aad-linux-capture-helper",
                "x11_capture_helper",
            ),
        };
        let mut candidates = Vec::new();
        if let Some(path) = std::env::var_os(environment) {
            candidates.push(PathBuf::from(path));
        }
        if let Ok(executable) = std::env::current_exe() {
            if let Some(parent) = executable.parent() {
                candidates.push(parent.join(file_name));
            }
        }
        candidates.push(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../plugins/linux_atspi/.build")
                .join(repository_name),
        );
        let path = candidates
            .into_iter()
            .find(|candidate| candidate.exists())
            .ok_or_else(|| {
                driver_error(
                    "DRIVER.UNAVAILABLE",
                    "required Linux X11 helper was not found",
                )
                .with_detail("environment", json!(environment))
                .with_detail("helper", json!(file_name))
            })?;
        validate_helper(&path)?;
        Ok(path)
    }

    fn probe_input(&self, deadline: Instant) -> Result<InputSupport, AutomationError> {
        if crate::wayland_portal::is_wayland_session() {
            return Err(driver_error(
                "DRIVER.ACTION_UNSUPPORTED",
                "X11 input requires an X11 session",
            ));
        }
        let result = self.helper(HelperKind::Input).and_then(|path| {
            probe_input_helper(&path, deadline).map(|features| InputSupport { path, features })
        });
        *self.input_helper_status.lock().unwrap() = match &result {
            Ok(support) => {
                json!({"ready": true, "protocol": INPUT_HELPER_PROTOCOL, "features": support.features})
            }
            Err(error) => json!({"ready": false, "code": error.code, "message": error.message}),
        };
        result
    }

    fn input_helper(&self, feature: &str, deadline: Instant) -> Result<PathBuf, AutomationError> {
        let support = self.probe_input(deadline)?;
        support.require(feature)?;
        if self.cancellation.is_some()
            && matches!(feature, "pointer-click" | "window-action" | "global-key")
        {
            support.require("cooperative-cancel")?;
        }
        Ok(support.path)
    }

    #[allow(clippy::too_many_arguments)]
    fn read_node(
        &self,
        target: NativeRef,
        parent_index: Option<usize>,
        application: &Map<String, Value>,
        input: Option<&InputSupport>,
        qt_windows: Option<&[QtX11Window]>,
        purpose: CapturePurpose,
        deadline: Instant,
    ) -> Result<(BackendNode, usize), AutomationError> {
        remaining(deadline, false)?;
        let accessible = self.accessible(&target)?;
        // These independent identity/protection queries do not read node text.
        // Pipeline them without caching before deciding whether names are safe.
        let (native_role, (reported, (states, attributes))) =
            zbus::block_on(futures_lite::future::zip(
                accessible.get_role(),
                futures_lite::future::zip(
                    accessible.get_interfaces(),
                    futures_lite::future::zip(accessible.get_state(), accessible.get_attributes()),
                ),
            ));
        let native_role =
            native_role.map_err(|error| native_failure("Accessible.GetRole", &target, error))?;
        // WebKitGTK's web process crashes answering GetRoleName for a column
        // header (2.50.6). Name its roles from the numeric role, as libatspi
        // does for every known role; other toolkits keep their own role names.
        let webkit = attributes.as_ref().is_ok_and(|attributes| {
            attributes.get("toolkit").map(String::as_str) == Some("WebKitGTK")
        });
        let role_name = if webkit && native_role != atspi::Role::Extended {
            atspi_role_name(native_role).to_string()
        } else {
            zbus::block_on(accessible.get_role_name()).unwrap_or_default()
        };
        let role = canonical_role(native_role, &role_name);
        let reported = reported.ok();
        let can_query_actions = reported
            .as_ref()
            .is_none_or(|set| set.contains(Interface::Action));
        let interfaces = reported.unwrap_or_default();
        let states = states.ok();
        let grid_object = matches!(
            native_role,
            atspi::Role::Table
                | atspi::Role::TreeTable
                | atspi::Role::TableCell
                | atspi::Role::TableColumnHeader
                | atspi::Role::ColumnHeader
        ) || interfaces.contains(Interface::TableCell);
        let redact_grid = grid_object
            && (matches!(native_role, atspi::Role::PasswordText)
                || attributes
                    .as_ref()
                    .map_or(true, table::protected_attributes));
        let protected = redact_grid || matches!(role.as_str(), "password_text" | "password");
        let (name, accessible_id, child_count) =
            if purpose == CapturePurpose::ScrollProof && !redact_grid {
                // Accessible properties share one uncached GetAll reply. Text is a
                // different interface and is never requested by this projection.
                // Protected grid names must not be included in a bulk reply.
                let reply = zbus::block_on(self.connection.inner().call_method(
                    Some(target.bus_name.as_str()),
                    target.object_path.as_str(),
                    Some("org.freedesktop.DBus.Properties"),
                    "GetAll",
                    &("org.a11y.atspi.Accessible",),
                ))
                .map_err(|error| native_failure("Accessible.GetAll", &target, error))?;
                let mut properties: std::collections::HashMap<String, zbus::zvariant::OwnedValue> =
                    reply
                        .body()
                        .deserialize()
                        .map_err(|error| native_failure("Accessible.GetAll", &target, error))?;
                (
                    properties
                        .remove("Name")
                        .and_then(|value| String::try_from(value).ok()),
                    properties
                        .remove("AccessibleId")
                        .and_then(|value| String::try_from(value).ok()),
                    properties
                        .remove("ChildCount")
                        .and_then(|value| i32::try_from(value).ok())
                        .unwrap_or(-1),
                )
            } else {
                (
                    (!redact_grid)
                        .then(|| zbus::block_on(accessible.name()).ok())
                        .flatten(),
                    zbus::block_on(accessible.accessible_id()).ok(),
                    zbus::block_on(accessible.child_count()).unwrap_or(-1),
                )
            };
        let description = (!redact_grid && purpose == CapturePurpose::Observation)
            .then(|| zbus::block_on(accessible.description()).ok())
            .flatten();
        let bounds = if interfaces.contains(Interface::Component) {
            self.component_proxy(&target)
                .and_then(|proxy| {
                    zbus::block_on(proxy.get_extents(CoordType::Screen))
                        .map_err(|error| native_failure("Component.GetExtents", &target, error))
                })
                .ok()
                .map(|(x, y, width, height)| Bounds {
                    x,
                    y,
                    width: width.max(0),
                    height: height.max(0),
                })
        } else {
            None
        };
        let value = if purpose == CapturePurpose::ScrollProof
            || protected
            || !interfaces.contains(Interface::Text)
        {
            None
        } else {
            self.text_proxy(&target)
                .and_then(|proxy| {
                    zbus::block_on(proxy.character_count())
                        .ok()
                        .map(|count| (proxy, count))
                })
                .and_then(|(proxy, count)| {
                    zbus::block_on(proxy.get_text(0, count.clamp(0, MAX_FIELD_CHARS as i32)))
                        .ok()
                        .map(|text| (text, count))
                })
        };
        let action_metadata = if purpose == CapturePurpose::Observation && can_query_actions {
            self.canonical_actions(&target, deadline)
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let toolkit = application.get("toolkit_name").and_then(Value::as_str);
        let toolkit_version = application
            .get("toolkit_version")
            .and_then(Value::as_str)
            .unwrap_or("");
        let actionable = states.is_none_or(|states| {
            states.contains(State::Enabled) && states.contains(State::Sensitive)
        });
        // Qualify only the target-addressed operations for which we can prove
        // the role. In particular a masked GtkEntry can have the Text role.
        let gtk4_semantic = gtk4_semantic_states(
            toolkit,
            toolkit_version,
            crate::wayland_portal::is_wayland_session(),
            states,
        );
        let mut actions = Vec::new();
        if actionable
            && states.is_none_or(|states| states.contains(State::Focusable))
            && interfaces.contains(Interface::Component)
        {
            actions.push("focus".into());
        }
        let invoke_action = actions::unique_activation(&action_metadata, native_role);
        if (actionable || (gtk4_semantic && native_role == atspi::Role::Button))
            && invoke_action.is_some()
        {
            actions.push("invoke".into());
        }
        let complete = value
            .as_ref()
            .is_some_and(|(text, count)| complete_text(toolkit, *count, text));
        let value = value.map(|(text, _)| text);
        let gtk3 = toolkit == Some("gtk") && toolkit_version.starts_with("3.");
        let gtk4_editor = gtk4_semantic && editable_multiline_text(native_role, states);
        if (actionable || gtk4_editor)
            && interfaces.contains(Interface::EditableText)
            && !protected
            && !(gtk3 && gtk3_readonly_multiline(native_role, states))
        {
            actions.push("set_text".into());
        }
        if protected
            && interfaces.contains(Interface::EditableText)
            && states.is_some_and(|states| {
                [State::Editable, State::Enabled, State::Sensitive]
                    .into_iter()
                    .all(|state| states.contains(state))
            })
        {
            actions.push("secret_input".into());
        }
        let process_id = application
            .get("process_id")
            .and_then(Value::as_u64)
            .filter(|value| *value > 0 && *value <= u32::MAX as u64);
        let pointer_interactive = visible_and_enabled(states);
        let fully_interactive =
            pointer_interactive && states.is_some_and(|states| states.contains(State::Focusable));
        // Qt Quick can report hidden states for its actual focused text input.
        // Recover only keyboard actions, with independent live focus ownership;
        // input paths repeat the focus check after GrabFocus before dispatch.
        let visibility_recovery = input.is_some_and(InputSupport::has_keyboard_route)
            && !fully_interactive
            && toolkit == Some("Qt")
            && states.is_some_and(|states| {
                [
                    State::Enabled,
                    State::Sensitive,
                    State::Focusable,
                    State::Focused,
                    State::Editable,
                ]
                .into_iter()
                .all(|state| states.contains(state))
            })
            && matches!(role.as_str(), "entry" | "text")
            && interfaces.contains(Interface::Component)
            && bounds.is_some_and(|bounds| bounds.width > 0 && bounds.height > 0)
            && !protected
            && process_id.zip(qt_windows).is_some_and(|(pid, windows)| {
                self.verify_qt_focus(
                    &target,
                    pid as u32,
                    windows,
                    deadline,
                    &input.expect("feature checked").path,
                )
                .is_ok()
            });
        if (fully_interactive || visibility_recovery)
            && states.is_some_and(|states| states.contains(State::Editable))
            && matches!(role.as_str(), "entry" | "text")
            && interfaces.contains(Interface::Component)
            && process_id.is_some()
            && !protected
        {
            for (action, feature) in [("type_text", "type-text"), ("paste", "paste")] {
                if input.is_some_and(|support| support.has_anchored_keyboard(feature)) {
                    actions.push(action.into());
                }
            }
        }
        if visibility_recovery
            && input.is_some_and(|support| support.has_anchored_keyboard("key-chord"))
        {
            actions.push("key_chord".into());
        }
        if pointer_interactive
            && interfaces.contains(Interface::Component)
            && process_id.is_some()
            && bounds.is_some_and(|bounds| bounds.width > 0 && bounds.height > 0)
            && !protected
        {
            for (action, feature) in [
                ("pointer_click", "pointer-click"),
                ("pointer_gesture", "pointer-gesture"),
            ] {
                if input.is_some_and(|support| support.has(feature)) {
                    actions.push(action.into());
                }
            }
            if input.is_some_and(InputSupport::has_drag) {
                actions.push("drag".into());
            }
            if fully_interactive
                && input.is_some_and(|support| support.has_anchored_keyboard("key-chord"))
            {
                actions.push("key_chord".into());
            }
        }
        let check_verb = if native_role == atspi::Role::CheckBox
            && role == "check_box"
            && !protected
            && process_id.is_some()
            && states.and_then(actions::checkbox_state).is_some()
            && !crate::wayland_portal::is_wayland_session()
            && std::env::var_os("DISPLAY").is_some_and(|display| !display.is_empty())
        {
            checkbox_verb(application, &target.bus_name, attributes.as_ref().ok()).filter(|verb| {
                actions::checkbox_action(&action_metadata)
                    .is_some_and(|action| action.name == *verb)
            })
        } else {
            None
        };
        if check_verb.is_some() {
            actions.push("check".into());
        }
        if gtk3
            && matches!(role.as_str(), "check_box" | "toggle_button")
            && states.is_some()
            && action_metadata
                .iter()
                .filter(|action| action.name.eq_ignore_ascii_case("click"))
                .count()
                == 1
        {
            actions.push("toggle".into());
        }
        if gtk3
            && states.is_some_and(|states| states.contains(State::Expandable))
            && action_metadata
                .iter()
                .filter(|action| action.name.eq_ignore_ascii_case("activate"))
                .count()
                == 1
        {
            actions.extend(["expand".into(), "collapse".into()]);
        }
        let state_value = |state| states.map(|set| set.contains(state));
        let mut states_map = BTreeMap::from_iter([
            ("enabled".into(), state_value(State::Enabled)),
            ("visible".into(), state_value(State::Visible)),
            ("showing".into(), state_value(State::Showing)),
            ("focusable".into(), state_value(State::Focusable)),
            ("focused".into(), state_value(State::Focused)),
            ("editable".into(), state_value(State::Editable)),
            ("sensitive".into(), state_value(State::Sensitive)),
            ("protected".into(), Some(protected)),
            (
                "checked".into(),
                states
                    .filter(|set| {
                        native_role != atspi::Role::CheckBox || !set.contains(State::Indeterminate)
                    })
                    .map(|set| set.contains(State::Checked)),
            ),
            ("expandable".into(), state_value(State::Expandable)),
            ("expanded".into(), state_value(State::Expanded)),
            ("selectable".into(), state_value(State::Selectable)),
            ("selected".into(), state_value(State::Selected)),
        ]);
        // Internal only. STATE_NAMES deliberately omits these predicates.
        if gtk3
            && !protected
            && native_role == atspi::Role::Text
            && states.is_some_and(|s| s.contains(State::MultiLine))
        {
            states_map.insert("gtk3_multiline".into(), Some(true));
        }
        if gtk3
            && matches!(
                native_role,
                atspi::Role::ComboBox | atspi::Role::Menu | atspi::Role::MenuItem
            )
        {
            let safe = states.is_some_and(|s| combo::qualifies(native_role, s, child_count))
                && attributes.as_ref().is_ok_and(combo::gtk_attributes)
                && (native_role != atspi::Role::ComboBox
                    || (interfaces.contains(Interface::Selection)
                        && !interfaces.contains(Interface::EditableText)));
            states_map.insert("combo_member".into(), Some(safe));
        }
        let native_actions = action_metadata
            .iter()
            .enumerate()
            .map(|(index, action)| json!({"index": index, "name": action.name, "localized_name": action.localized_name, "description": action.description, "key_binding": action.keybinding}))
            .collect::<Vec<_>>();
        let native_action_name = if check_verb.is_some() {
            check_verb
        } else if actions.contains(&"toggle".to_string()) {
            Some("click")
        } else if actions.contains(&"expand".to_string())
            || actions.contains(&"collapse".to_string())
        {
            Some("activate")
        } else {
            invoke_action.map(|action| action.name.as_str())
        };
        remaining(deadline, false)?;
        Ok((
            BackendNode {
                native: target.clone(),
                parent_index,
                role,
                name,
                description,
                value,
                attributes: attributes.unwrap_or_default().into_iter().collect(),
                states: states_map,
                bounds,
                actions,
                provenance: Map::from_iter([
                    (
                        "visibility_recovery".into(),
                        if visibility_recovery {
                            json!("focused_qt_keyboard")
                        } else {
                            Value::Null
                        },
                    ),
                    ("bus_name".into(), json!(target.bus_name)),
                    ("object_path".into(), json!(target.object_path)),
                    ("accessible_id".into(), optional_text(accessible_id)),
                    (
                        "application_name".into(),
                        application.get("name").cloned().unwrap_or(Value::Null),
                    ),
                    (
                        "toolkit_name".into(),
                        application
                            .get("toolkit_name")
                            .cloned()
                            .unwrap_or(Value::Null),
                    ),
                    (
                        "toolkit_version".into(),
                        application
                            .get("toolkit_version")
                            .cloned()
                            .unwrap_or(Value::Null),
                    ),
                    (
                        "process_id".into(),
                        application
                            .get("process_id")
                            .cloned()
                            .unwrap_or(Value::Null),
                    ),
                    ("atspi_role".into(), json!(native_role as u32)),
                    ("value_redacted".into(), json!(protected)),
                    ("complete_text".into(), json!(complete)),
                    ("coordinate_space".into(), json!("screen")),
                    ("atspi_actions".into(), json!(native_actions)),
                    (
                        "native_action_name".into(),
                        native_action_name.map_or(Value::Null, |value| json!(value)),
                    ),
                    (
                        "native_invoke_name".into(),
                        invoke_action.map_or(Value::Null, |action| json!(action.name)),
                    ),
                ]),
            },
            child_count.max(0) as usize,
        ))
    }
}

impl AtspiBackend for LinuxBackend {
    fn read_table(
        &self,
        target: &NativeRef,
        columns: &[String],
        budget: usize,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        self.table_records(target, columns, budget, deadline)
    }
    fn supports_cross_resource_drag(&self) -> bool {
        self.probe_input(Instant::now() + Duration::from_secs(1))
            .is_ok_and(|support| DragKind::Between.available(&support))
    }

    fn retains_resource_observations(&self) -> bool {
        !crate::wayland_portal::is_wayland_session()
    }

    fn observe_x11_windows(
        &self,
        snapshot: &mut BackendSnapshot,
        deadline: Instant,
    ) -> BTreeMap<usize, X11WindowBinding> {
        self.capture_x11_window_bindings(snapshot, deadline)
    }
    fn drag_between(
        &self,
        request: super::DragBetweenRequest<'_>,
        validate: super::DragPathValidation,
    ) -> Result<Value, AutomationError> {
        self.run_drag_between(request, validate)
    }

    fn qt_text_drop(
        &self,
        request: super::DragBetweenRequest<'_>,
    ) -> Result<Value, AutomationError> {
        self.wayland_copy_drop(request, wayland_input::CopySource::SelectedText)
    }

    fn qt_model_item_drop(
        &self,
        request: super::DragBetweenRequest<'_>,
    ) -> Result<Value, AutomationError> {
        self.wayland_copy_drop(request, wayland_input::CopySource::ModelItem)
    }

    fn cancellation_scope(
        &self,
        token: &super::CancellationToken,
    ) -> Option<Arc<dyn AtspiBackend>> {
        let mut scoped = self.clone();
        scoped.cancellation = Some(token.clone());
        Some(Arc::new(scoped))
    }

    fn start_recording(
        &self,
        application: &Map<String, Value>,
        deadline: Instant,
    ) -> Result<String, AutomationError> {
        self.start_watch(application, deadline)
    }
    fn collect_recording(&self, id: &str) -> Result<Value, AutomationError> {
        self.collect_watch(id)
    }
    fn stop_recording(&self, id: &str) -> Result<(), AutomationError> {
        self.stop_watch(id)
    }
    fn name(&self) -> &str {
        "rust_atspi"
    }

    fn session_info(&self) -> Map<String, Value> {
        let mut session = session_info();
        session.insert(
            "input_helper".into(),
            self.input_helper_status.lock().unwrap().clone(),
        );
        session
    }

    fn inspect_session(&self, deadline: Instant) -> Map<String, Value> {
        let _ = self.probe_input(deadline);
        self.session_info()
    }

    fn check_action_support(&self, action: &str, deadline: Instant) -> Result<(), AutomationError> {
        if crate::wayland_portal::is_wayland_session()
            && matches!(
                action,
                "key_chord" | "pointer_click" | "pointer_gesture" | "drag"
            )
        {
            return Err(driver_error(
                "DRIVER.ACTION_UNSUPPORTED",
                "target has no qualified Wayland widget input binding",
            ));
        }
        if action == "drag" {
            // The trait receives only the action name. Dispatch checks the selected mode.
            return if self.probe_input(deadline)?.has_drag() {
                Ok(())
            } else {
                Err(incompatible_helper(
                    "no anchored X11 drag mode is available",
                ))
            };
        }
        let feature = match action {
            "type_text" => "type-text",
            "pointer_click" => "pointer-click",
            "pointer_gesture" => "pointer-gesture",
            "key_chord" => "key-chord",
            "paste" => "paste",
            "activate" | "minimize" | "maximize" | "restore" | "close_window" => "window-action",
            _ => return Ok(()),
        };
        let support = self.probe_input(deadline)?;
        if matches!(action, "type_text" | "key_chord" | "paste") {
            return support.require_anchored_keyboard(feature);
        }
        support.require(feature)?;
        if super::WINDOW_ACTIONS.contains(&action) {
            support.require(GEOMETRY_FEATURE)?;
        }
        Ok(())
    }

    fn check_timed_typing_support(
        &self,
        correction: bool,
        deadline: Instant,
    ) -> Result<(), AutomationError> {
        if crate::wayland_portal::is_wayland_session() {
            return Err(driver_error(
                "DRIVER.ACTION_UNSUPPORTED",
                "human typing rhythm is only available on Linux X11",
            ));
        }
        let support = self.probe_input(deadline)?;
        require_x11_timed_typing_features(correction, |feature| support.has(feature))
    }

    fn list_applications(
        &self,
        deadline: Instant,
    ) -> Result<Vec<Map<String, Value>>, AutomationError> {
        let targets = self.children(&Self::root_ref(), deadline)?;
        Ok(self
            .read_applications(&targets, deadline)?
            .into_iter()
            .map(|(mut info, silent)| {
                // Missing optional properties alone do not imply a timeout.
                if let Some(error) = silent {
                    for key in ["application_responding", "cause", "hint"] {
                        if let Some(value) = error.details.get(key) {
                            info.insert(key.into(), value.clone());
                        }
                    }
                }
                info
            })
            .collect())
    }

    fn capture(
        &self,
        application: &Map<String, Value>,
        max_depth: u32,
        max_nodes: usize,
        deadline: Instant,
    ) -> Result<BackendSnapshot, AutomationError> {
        let (root, info) = self.resolve_application(application, deadline)?;
        self.capture_tree(
            root,
            info,
            Vec::new(),
            max_depth,
            max_nodes,
            CapturePurpose::Observation,
            deadline,
        )
    }

    fn capture_scope(
        &self,
        application: &Map<String, Value>,
        root: &NativeRef,
        max_depth: u32,
        max_nodes: usize,
        deadline: Instant,
    ) -> Result<BackendSnapshot, AutomationError> {
        self.capture_scope_with_purpose(
            application,
            root,
            max_depth,
            max_nodes,
            CapturePurpose::Observation,
            deadline,
        )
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
        self.capture_scope_with_purpose(application, root, max_depth, max_nodes, purpose, deadline)
    }

    fn focus(
        &self,
        target: &NativeRef,
        window: Option<&WindowAnchor>,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        self.check_cancelled(false)?;
        remaining(deadline, false)?;
        self.check_cancelled(false)?;
        let accepted = zbus::block_on(self.component_proxy(target)?.grab_focus())
            .map_err(|error| native_failure("Component.GrabFocus", target, error))?;
        self.check_cancelled(true)?;
        if !accepted {
            let process_id = self.process_id(&target.bus_name).ok_or_else(|| {
                driver_error(
                    "DRIVER.ACTION_FAILED",
                    "focus process ownership is unavailable",
                )
            })?;
            self.verify_focused(target, window, process_id, deadline)
                .map_err(|cause| {
                    driver_error(
                        "DRIVER.ACTION_FAILED",
                        "Component.GrabFocus did not accept the request",
                    )
                    .with_cause(cause)
                })?;
            return Ok(
                json!({"native_interface": "Component.grab_focus", "accepted": false, "already_focused": true, "focus_verified": true}),
            );
        }
        Ok(json!({"native_interface": "Component.grab_focus", "accepted": true}))
    }

    fn invoke(&self, target: &NativeRef, deadline: Instant) -> Result<Value, AutomationError> {
        self.check_cancelled(false)?;
        let actions = self.canonical_actions(target, deadline)?;
        let role = zbus::block_on(self.accessible(target)?.get_role())
            .map_err(|error| native_failure("Accessible.GetRole", target, error))?;
        let selected = actions::unique_activation(&actions, role).ok_or_else(|| {
            driver_error(
                "DRIVER.ACTION_UNSUPPORTED",
                "invoke has no unique qualified native action",
            )
        })?;
        self.invoke_canonical(target, &selected.name, deadline)
    }

    fn invoke_named(
        &self,
        target: &NativeRef,
        name: &str,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        self.invoke_canonical(target, name, deadline)
    }

    fn observed_combos(
        &self,
        snapshot: &BackendSnapshot,
        deadline: Instant,
    ) -> Result<BTreeMap<usize, super::Combo>, AutomationError> {
        self.gtk_combos(snapshot, deadline)
    }

    fn select_option(
        &self,
        combo: &super::Combo,
        index: usize,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        self.select_gtk_option(combo, index, deadline)
    }

    fn set_checked(
        &self,
        target: &NativeRef,
        verb: &str,
        observed: bool,
        checked: bool,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        self.set_checkbox_state(target, verb, observed, checked, deadline)
    }

    fn gtk3_multiline_writable(&self, target: &NativeRef) -> bool {
        let Ok(accessible) = self.accessible(target) else {
            return false;
        };
        let Ok(role) = zbus::block_on(accessible.get_role()) else {
            return false;
        };
        let Ok(states) = zbus::block_on(accessible.get_state()) else {
            return false;
        };
        states.contains(State::Enabled)
            && states.contains(State::Sensitive)
            && editable_multiline_text(role, Some(states))
    }

    fn verify_fill(
        &self,
        target: &NativeRef,
        expected: &str,
        toolkit: &str,
        deadline: Instant,
    ) -> Result<(), AutomationError> {
        use super::fill_conflict;
        self.check_cancelled(false)?;
        remaining(deadline, false)?;
        // This verification has no reason to report any text or D-Bus errors.
        let accessible = self.accessible(target).map_err(|_| fill_conflict())?;
        let interfaces =
            zbus::block_on(accessible.get_interfaces()).map_err(|_| fill_conflict())?;
        let states = zbus::block_on(accessible.get_state()).map_err(|_| fill_conflict())?;
        let role = zbus::block_on(accessible.get_role()).map_err(|_| fill_conflict())?;
        if !matches!(role, atspi::Role::Entry | atspi::Role::Text)
            || !interfaces.contains(Interface::EditableText)
            || !interfaces.contains(Interface::Text)
            || states.contains(State::ReadOnly)
            || ![State::Enabled, State::Sensitive, State::Editable]
                .iter()
                .all(|s| states.contains(*s))
        {
            return Err(fill_conflict());
        }
        let proxy = self.text_proxy(target).ok_or_else(fill_conflict)?;
        // Always request the full bounded range. Reusing the old end offset
        // could silently ignore an appended suffix.
        let current = zbus::block_on(proxy.get_text(0, MAX_FIELD_CHARS as i32))
            .map_err(|_| fill_conflict())?;
        let count = zbus::block_on(proxy.character_count()).map_err(|_| fill_conflict())?;
        if current != expected || !complete_text(Some(toolkit), count, &current) {
            return Err(fill_conflict());
        }
        self.check_cancelled(false)
    }

    fn set_text(
        &self,
        target: &NativeRef,
        text: &str,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        self.check_cancelled(false)?;
        remaining(deadline, false)?;
        let builder = EditableTextProxy::builder(self.connection.inner())
            .destination(target.bus_name.as_str())
            .and_then(|builder| builder.path(target.object_path.as_str()))
            .map_err(|error| native_failure("EditableText proxy", target, error))?;
        let proxy = zbus::block_on(
            builder
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build(),
        )
        .map_err(|error| native_failure("EditableText proxy", target, error))?;
        self.check_cancelled(false)?;
        let accepted = zbus::block_on(proxy.set_text_contents(text))
            .map_err(|error| native_failure("EditableText.SetTextContents", target, error))?;
        self.check_cancelled(true)?;
        if !accepted {
            return Err(driver_error(
                "DRIVER.ACTION_FAILED",
                "EditableText.SetTextContents did not accept the request",
            ));
        }
        Ok(json!({"native_interface": "EditableText.set_text_contents", "accepted": true}))
    }

    fn secret_input(
        &self,
        target: &NativeRef,
        text: &str,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        self.check_cancelled(false)?;
        // Recheck the exact accessible immediately before the native setter.
        // Never include D-Bus error text: an application could echo the secret.
        let unavailable = || {
            driver_error(
                "DRIVER.ACTION_UNSUPPORTED",
                "protected replacement could not be verified",
            )
        };
        remaining(deadline, false)?;
        let accessible = self.accessible(target).map_err(|_| unavailable())?;
        let native_role = zbus::block_on(accessible.get_role()).map_err(|_| unavailable())?;
        let role_name = zbus::block_on(accessible.get_role_name()).map_err(|_| unavailable())?;
        let role = canonical_role(native_role, &role_name);
        let interfaces = zbus::block_on(accessible.get_interfaces()).map_err(|_| unavailable())?;
        let states = zbus::block_on(accessible.get_state()).map_err(|_| unavailable())?;
        if !secret_editable(&role, interfaces.contains(Interface::EditableText), states) {
            return Err(unavailable());
        }
        let builder = EditableTextProxy::builder(self.connection.inner())
            .destination(target.bus_name.as_str())
            .and_then(|builder| builder.path(target.object_path.as_str()))
            .map_err(|_| unavailable())?;
        let proxy = zbus::block_on(
            builder
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build(),
        )
        .map_err(|_| unavailable())?;
        remaining(deadline, false)?;
        self.check_cancelled(false)?;
        let accepted = zbus::block_on(proxy.set_text_contents(text)).map_err(|_| {
            driver_error(
                "DRIVER.UNKNOWN_EFFECT",
                "protected replacement was not confirmed",
            )
            .with_effect("unknown")
        })?;
        self.check_cancelled(true)?;
        if !accepted {
            return Err(driver_error(
                "DRIVER.UNKNOWN_EFFECT",
                "protected replacement was not confirmed",
            )
            .with_effect("unknown"));
        }
        Ok(json!({"submitted": true, "redacted": true}))
    }

    fn named_action(
        &self,
        target: &NativeRef,
        name: &str,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        self.dispatch_canonical_verb(target, name, deadline)
    }

    fn accessible_at_point(
        &self,
        root: &NativeRef,
        point: (i32, i32),
        deadline: Instant,
    ) -> Result<Option<NativeRef>, AutomationError> {
        remaining(deadline, false)?;
        let point = if crate::wayland_portal::is_wayland_session() {
            point
        } else {
            self.accessibility_point(root, point, deadline)?
        };
        let reference = zbus::block_on(self.component_proxy(root)?.get_accessible_at_point(
            point.0,
            point.1,
            CoordType::Screen,
        ))
        .map_err(|error| native_failure("Component.GetAccessibleAtPoint", root, error))?;
        if reference.path.as_str() == "/org/a11y/atspi/null" {
            Ok(None)
        } else {
            Ok(Some(Self::native(reference)))
        }
    }

    fn widget_hit(
        &self,
        target: &NativeRef,
        top: &str,
        point: (i32, i32),
        deadline: Instant,
    ) -> Result<bool, AutomationError> {
        self.gtk3_hit(target, top, point, deadline)
    }
    fn gtk3_click(
        &self,
        target: &NativeRef,
        window: Option<&WindowAnchor>,
        point: (i32, i32),
        process_id: u32,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        self.gtk3_input(
            target,
            window,
            wayland_input::Event::Click(point),
            process_id,
            deadline,
        )
    }

    fn parent(
        &self,
        node: &NativeRef,
        deadline: Instant,
    ) -> Result<Option<NativeRef>, AutomationError> {
        remaining(deadline, false)?;
        let parent = zbus::block_on(self.accessible(node)?.parent())
            .map_err(|error| native_failure("Accessible.Parent", node, error))?;
        Ok((parent.path.as_str() != "/org/a11y/atspi/null").then(|| Self::native(parent)))
    }

    fn type_text(
        &self,
        target: &NativeRef,
        window: Option<&WindowAnchor>,
        text: &str,
        process_id: u32,
        deadline: Instant,
        interval: Option<Duration>,
    ) -> Result<Value, AutomationError> {
        self.type_text_mode(target, window, text, false, process_id, deadline, interval)
    }

    fn type_text_keys(
        &self,
        target: &NativeRef,
        window: Option<&WindowAnchor>,
        text: &str,
        process_id: u32,
        deadline: Instant,
        interval: Option<Duration>,
    ) -> Result<Value, AutomationError> {
        self.type_text_mode(target, window, text, true, process_id, deadline, interval)
    }
    fn type_text_timed(
        &self,
        request: crate::atspi::TimedTextRequest<'_>,
    ) -> Result<Value, AutomationError> {
        self.run_timed_typing(request)
    }
    fn pointer_click_in_window(
        &self,
        target: &NativeRef,
        window: Option<&WindowAnchor>,
        point: (i32, i32),
        process_id: u32,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        if crate::wayland_portal::is_wayland_session() {
            return self.wayland_input(
                target,
                window,
                process_id,
                wayland_input::Event::Click(point),
                deadline,
            );
        }
        self.pointer_click(target, point, process_id, deadline)
    }

    fn pointer_click(
        &self,
        _target: &NativeRef,
        point: (i32, i32),
        process_id: u32,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        let path = self.input_helper("pointer-click", deadline)?;
        let args = [
            "pointer-click".to_string(),
            "--expected-pid".into(),
            process_id.to_string(),
            "--x".into(),
            point.0.to_string(),
            "--y".into(),
            point.1.to_string(),
            "--deadline-monotonic-ns".into(),
            monotonic_deadline_ns(deadline)?.to_string(),
        ];
        let output = self.run_helper(
            &path,
            &args,
            None,
            deadline,
            XTEST_OUTPUT_LIMIT,
            XTEST_OUTPUT_LIMIT,
        )?;
        let mut result = parse_input_helper(output, "pointer_dispatch", 3, process_id)?;
        if let Some(object) = result.as_object_mut() {
            object.insert("click_point".into(), json!({"x": point.0, "y": point.1}));
        }
        Ok(
            json!({"native_interface": "XTEST", "input": result, "synthetic_input": true, "button": "left", "position": "center", "click_point": {"x": point.0, "y": point.1}}),
        )
    }

    fn check_timed_click_support(&self, deadline: Instant) -> Result<(), AutomationError> {
        self.timed_click_helper(deadline).map(|_| ())
    }

    fn timed_click(&self, request: super::TimedClickRequest<'_>) -> Result<Value, AutomationError> {
        self.run_timed_click(request)
    }

    fn check_timed_drag_support(&self, deadline: Instant) -> Result<(), AutomationError> {
        self.timed_drag_helper(deadline).map(|_| ())
    }

    fn timed_drag(&self, request: super::TimedDragRequest<'_>) -> Result<Value, AutomationError> {
        self.run_timed_drag(request)
    }

    fn check_timed_scroll_support(&self, deadline: Instant) -> Result<(), AutomationError> {
        self.timed_scroll_helper(deadline).map(|_| ())
    }

    fn timed_scroll(
        &self,
        request: super::TimedScrollRequest<'_>,
    ) -> Result<Value, AutomationError> {
        self.run_timed_scroll(request)
    }

    fn pointer_gesture(
        &self,
        target: &NativeRef,
        point: (i32, i32),
        gesture: Gesture,
        process_id: u32,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        self.pointer_gesture_modified(
            target,
            None,
            point,
            gesture,
            &[],
            None,
            process_id,
            deadline,
        )
    }

    fn pointer_gesture_modified(
        &self,
        target: &NativeRef,
        window: Option<&WindowAnchor>,
        point: (i32, i32),
        gesture: Gesture,
        modifiers: &[String],
        hold_ms: Option<u16>,
        process_id: u32,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        if crate::wayland_portal::is_wayland_session() {
            if hold_ms.is_some() {
                return Err(driver_error(
                    "DRIVER.ACTION_UNSUPPORTED",
                    "Qt widget pointer holds are unavailable",
                ));
            }
            if matches!(gesture, Gesture::Wheel { .. })
                && self.gtk3_application(&target.bus_name)?
            {
                return self.gtk3_input(
                    target,
                    window,
                    wayland_input::Event::Gesture(point, gesture, modifiers),
                    process_id,
                    deadline,
                );
            }
            return self.wayland_input(
                target,
                window,
                process_id,
                wayland_input::Event::Gesture(point, gesture, modifiers),
                deadline,
            );
        }
        let mut args = vec![
            "pointer-gesture".to_string(),
            "--expected-pid".into(),
            process_id.to_string(),
            "--x".into(),
            point.0.to_string(),
            "--y".into(),
            point.1.to_string(),
        ];
        let minimum = match gesture {
            Gesture::Click { button, count } => {
                args.extend([
                    "--mode".into(),
                    "click".into(),
                    "--button".into(),
                    button.to_string(),
                    "--count".into(),
                    count.to_string(),
                ]);
                1 + 2 * u64::from(count)
            }
            Gesture::Wheel { button, notches } => {
                args.extend([
                    "--mode".into(),
                    "wheel".into(),
                    "--button".into(),
                    button.to_string(),
                    "--notches".into(),
                    notches.to_string(),
                ]);
                1 + 2 * u64::from(notches)
            }
            Gesture::Hover { ms } => {
                args.extend([
                    "--mode".into(),
                    "hover".into(),
                    "--hover-ms".into(),
                    ms.to_string(),
                ]);
                1
            }
        };
        if !modifiers.is_empty() {
            args.extend(["--modifiers".into(), modifiers.join(",")]);
        }
        if let Some(ms) = hold_ms {
            args.extend(["--hold-ms".into(), ms.to_string()]);
        }
        let input = self.run_pointer_input(
            target,
            window,
            None,
            args,
            minimum + 2 * modifiers.len() as u64,
            process_id,
            deadline,
        )?;
        Ok(
            json!({"native_interface": "XTEST", "input": input, "modifiers": modifiers, "synthetic_input": true, "point": {"x": point.0, "y": point.1}}),
        )
    }

    fn drag(
        &self,
        target: &NativeRef,
        from: (i32, i32),
        to: (i32, i32),
        button: u8,
        process_id: u32,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        self.drag_modified(
            target,
            None,
            None,
            from,
            to,
            button,
            &[],
            None,
            process_id,
            deadline,
        )
    }

    fn drag_modified(
        &self,
        target: &NativeRef,
        window: Option<&WindowAnchor>,
        destination_window: Option<&WindowAnchor>,
        from: (i32, i32),
        to: (i32, i32),
        button: u8,
        modifiers: &[String],
        hold_ms: Option<u16>,
        process_id: u32,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        if crate::wayland_portal::is_wayland_session() {
            if hold_ms.is_some() {
                return Err(driver_error(
                    "DRIVER.ACTION_UNSUPPORTED",
                    "Qt widget pointer holds are unavailable",
                ));
            }
            return self.wayland_input(
                target,
                window,
                process_id,
                wayland_input::Event::Drag {
                    from,
                    to,
                    button,
                    modifiers,
                },
                deadline,
            );
        }
        let mut args = vec![
            "drag".to_string(),
            "--expected-pid".into(),
            process_id.to_string(),
            "--x".into(),
            from.0.to_string(),
            "--y".into(),
            from.1.to_string(),
            "--to-x".into(),
            to.0.to_string(),
            "--to-y".into(),
            to.1.to_string(),
            "--button".into(),
            button.to_string(),
        ];
        if !modifiers.is_empty() {
            args.extend(["--modifiers".into(), modifiers.join(",")]);
        }
        if let Some(ms) = hold_ms {
            args.extend(["--hold-ms".into(), ms.to_string()]);
        }
        let input = self.run_pointer_input(
            target,
            window,
            destination_window,
            args,
            3 + 2 * modifiers.len() as u64,
            process_id,
            deadline,
        )?;
        Ok(
            json!({"native_interface": "XTEST", "input": input, "modifiers": modifiers, "synthetic_input": true, "from": {"x": from.0, "y": from.1}, "to": {"x": to.0, "y": to.1}}),
        )
    }

    fn drag_path(
        &self,
        request: super::DragPathRequest<'_>,
        validate: super::DragPathValidation,
    ) -> Result<Value, AutomationError> {
        self.run_drag_path(request, validate)
    }

    fn key_chord(
        &self,
        target: &NativeRef,
        window: Option<&WindowAnchor>,
        keys: &[String],
        hold_ms: Option<u16>,
        process_id: u32,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        if crate::wayland_portal::is_wayland_session() {
            if hold_ms.is_some() {
                return Err(driver_error(
                    "DRIVER.ACTION_UNSUPPORTED",
                    "Wayland widget keys do not support a hold duration",
                ));
            }
            if self.gtk3_application(&target.bus_name)? {
                return self.gtk3_input(
                    target,
                    window,
                    wayland_input::Event::Key(keys),
                    process_id,
                    deadline,
                );
            }
            return self.wayland_input(
                target,
                window,
                process_id,
                wayland_input::Event::Key(keys),
                deadline,
            );
        }
        let mut args = vec![
            "key-chord".to_string(),
            "--expected-pid".into(),
            process_id.to_string(),
            "--keys".into(),
            keys.join(","),
        ];
        if let Some(ms) = hold_ms {
            args.extend(["--hold-ms".into(), ms.to_string()]);
        }
        let (support, focus) = self.prepare_anchored_keyboard(
            "key-chord",
            target,
            window,
            process_id,
            deadline,
            &mut args,
        )?;
        let mut input = self.run_anchored_keyboard(AnchoredKeyboard {
            support: &support,
            args,
            payload: None,
            plan: None,
            strokes: 1,
            target,
            process_id,
            deadline,
            phase: "input_dispatch",
            minimum_events: 2 * keys.len() as u64,
            timing: None,
            timed: None,
            validate: None,
        })?;
        input["focus"] = focus;
        Ok(
            json!({"native_interface": "Component.grab_focus -> XTEST", "input": input, "synthetic_input": true, "keys": keys}),
        )
    }

    fn capture_target(
        &self,
        target: &NativeRef,
        bounds: Bounds,
        process_id: u32,
        deadline: Instant,
    ) -> Result<(Vec<u8>, Map<String, Value>), AutomationError> {
        self.verify_coordinate_target(target, deadline)?;
        let path = self.helper(HelperKind::Capture)?;
        let args = [
            "capture-target".to_string(),
            "--expected-pid".into(),
            process_id.to_string(),
            "--x".into(),
            bounds.x.to_string(),
            "--y".into(),
            bounds.y.to_string(),
            "--width".into(),
            bounds.width.to_string(),
            "--height".into(),
            bounds.height.to_string(),
            "--deadline-monotonic-ns".into(),
            monotonic_deadline_ns(deadline)?.to_string(),
        ];
        let output = self.run_helper(
            &path,
            &args,
            None,
            deadline,
            CAPTURE_OUTPUT_LIMIT,
            CAPTURE_METADATA_LIMIT,
        )?;
        let metadata = parse_one_json_object(&output.stderr, "capture helper metadata")?;
        if !output.status.success() {
            return Err(map_capture_failure(output.status, &metadata));
        }
        validate_capture_metadata(&metadata, process_id, bounds, output.stdout.len())?;
        let provenance = Map::from_iter([
            ("capture_method".into(), metadata["capture_method"].clone()),
            ("format".into(), metadata["format"].clone()),
            ("mime_type".into(), metadata["mime_type"].clone()),
            ("target_process_id".into(), metadata["target_pid"].clone()),
            ("target_window".into(), metadata["target_window"].clone()),
            (
                "target_top_level_window".into(),
                metadata["target_top_level_window"].clone(),
            ),
            ("root_window".into(), metadata["root_window"].clone()),
            ("bounds".into(), bounds.to_json()),
            (
                "root_size".into(),
                json!({"width": metadata["root_width"], "height": metadata["root_height"]}),
            ),
            (
                "cursor_included".into(),
                metadata["cursor_included"].clone(),
            ),
            (
                "occlusion_checked".into(),
                metadata["occlusion_checked"].clone(),
            ),
            (
                "same_euid_verified".into(),
                metadata["same_euid_verified"].clone(),
            ),
            ("scene_stable".into(), metadata["scene_stable"].clone()),
        ]);
        Ok((output.stdout, provenance))
    }

    fn window_action(
        &self,
        target: &NativeRef,
        window: Option<&WindowAnchor>,
        action: &str,
        bounds: Bounds,
        process_id: u32,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        let path = self.input_helper("window-action", deadline)?;
        self.input_helper(GEOMETRY_FEATURE, deadline)?;
        let binding = window
            .filter(|window| window.native == *target && window.bounds == bounds)
            .and_then(|window| window.x11.as_ref())
            .ok_or_else(|| {
                driver_error(
                    "DRIVER.ACTION_UNSUPPORTED",
                    "observation has no proven window action target",
                )
            })?;
        let mut args = window_args("window-action", process_id, bounds);
        append_window_proof_args(&mut args, "--window-", binding);
        args.extend([
            "--action".into(),
            if action == "close_window" {
                "close"
            } else {
                action
            }
            .into(),
            "--deadline-monotonic-ns".into(),
            monotonic_deadline_ns(deadline)?.to_string(),
        ]);
        let output = self.run_helper(
            &path,
            &args,
            None,
            deadline,
            XTEST_OUTPUT_LIMIT,
            XTEST_OUTPUT_LIMIT,
        )?;
        let result = parse_input_helper(output, "window_dispatch", 1, process_id)?;
        if result["reached"] != true
            || result["window"] != binding.client
            || result["window_binding"] != "geometry"
        {
            return Err(driver_error(
                "DRIVER.UNKNOWN_EFFECT",
                "the window manager did not confirm the requested window state and binding",
            )
            .with_effect("unknown")
            .with_detail(
                "observed_state",
                json!({"exists": result["exists"], "minimized": result["minimized"], "maximized": result["maximized"], "active": result["active"]}),
            ));
        }
        Ok(
            json!({"native_interface": "EWMH", "action": action, "window": result["window"], "window_binding": result["window_binding"], "verified": true, "observed_state": {"exists": result["exists"], "minimized": result["minimized"], "maximized": result["maximized"], "active": result["active"]}}),
        )
    }

    fn paste(
        &self,
        target: &NativeRef,
        window: Option<&WindowAnchor>,
        text: &str,
        process_id: u32,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        let mut args = vec![
            "paste".to_string(),
            "--expected-pid".into(),
            process_id.to_string(),
        ];
        let (support, focus) = self
            .prepare_anchored_keyboard("paste", target, window, process_id, deadline, &mut args)?;
        let input = self.run_anchored_keyboard(AnchoredKeyboard {
            support: &support,
            args,
            payload: Some(text.as_bytes()),
            plan: None,
            strokes: 1,
            target,
            process_id,
            deadline,
            phase: "keyboard_dispatch",
            minimum_events: 4,
            timing: None,
            timed: None,
            validate: None,
        })?;
        if input["consumed"] != true {
            let mut error = driver_error(
                "DRIVER.PASTE_NOT_CONSUMED",
                "paste text was not served to the target; inspect paste diagnostics",
            )
            .with_effect("unknown")
            .with_detail("clipboard_restored", input["restored"].clone())
            .with_detail("paste_diagnostics", input["paste_diagnostics"].clone());
            if let Some(progress) = input.get("input_progress") {
                error = error.with_detail("input_progress", progress.clone());
            }
            return Err(error);
        }
        Ok(
            json!({"native_interface": "Component.grab_focus -> X11 CLIPBOARD + XTEST Ctrl+V", "focus": focus, "input": input, "synthetic_input": true, "clipboard_restored": input["restored"]}),
        )
    }

    fn clipboard_text(
        &self,
        max_bytes: usize,
        deadline: Instant,
    ) -> Result<Value, AutomationError> {
        let path = self.input_helper("clipboard-read", deadline)?;
        let args = [
            "clipboard-read".to_string(),
            "--max-bytes".into(),
            max_bytes.clamp(1, 1 << 20).to_string(),
            "--deadline-monotonic-ns".into(),
            monotonic_deadline_ns(deadline)?.to_string(),
        ];
        let output = self.run_helper(
            &path,
            &args,
            None,
            deadline,
            8 * 1024 * 1024,
            XTEST_OUTPUT_LIMIT,
        )?;
        if let Some(code) = helper_error_code(&output.stdout) {
            return Err(map_helper_code(&code).unwrap_or_else(|| {
                driver_error("DRIVER.ACTION_FAILED", "the clipboard could not be read")
                    .with_detail("helper_code", json!(code))
            }));
        }
        let read = parse_one_json_object(&output.stdout, "clipboard helper result")
            .map_err(|_| driver_error("DRIVER.ACTION_FAILED", "the clipboard could not be read"))?;
        if !output.status.success() || read.get("ok") != Some(&Value::Bool(true)) {
            return Err(driver_error(
                "DRIVER.ACTION_FAILED",
                "the clipboard could not be read",
            ));
        }
        Ok(Value::Object(read))
    }

    fn global_key(&self, keys: &[String], deadline: Instant) -> Result<Value, AutomationError> {
        let path = self.input_helper("global-key", deadline)?;
        let args = [
            "global-key".to_string(),
            "--keys".into(),
            keys.join(","),
            "--deadline-monotonic-ns".into(),
            monotonic_deadline_ns(deadline)?.to_string(),
        ];
        let output = self.run_helper(
            &path,
            &args,
            None,
            deadline,
            XTEST_OUTPUT_LIMIT,
            XTEST_OUTPUT_LIMIT,
        )?;
        let input = parse_input_helper(output, "keyboard_dispatch", 2 * keys.len() as u64, 0)?;
        Ok(json!({"native_interface": "XTEST", "keys": keys, "events": input["events"]}))
    }
}

fn window_args(command: &str, process_id: u32, bounds: Bounds) -> Vec<String> {
    vec![
        command.to_string(),
        "--expected-pid".into(),
        process_id.to_string(),
        "--x".into(),
        bounds.x.to_string(),
        "--y".into(),
        bounds.y.to_string(),
        "--width".into(),
        bounds.width.to_string(),
        "--height".into(),
        bounds.height.to_string(),
    ]
}

impl LinuxBackend {
    fn capture_scope_with_purpose(
        &self,
        application: &Map<String, Value>,
        root: &NativeRef,
        max_depth: u32,
        max_nodes: usize,
        purpose: CapturePurpose,
        deadline: Instant,
    ) -> Result<BackendSnapshot, AutomationError> {
        let (app, info) = self.resolve_application(application, deadline)?;
        let mut current = root.clone();
        let mut ancestors = Vec::new();
        let mut visited = std::collections::BTreeSet::new();
        while current != app {
            remaining(deadline, false)?;
            if current.bus_name != app.bus_name
                || !visited.insert(current.object_path.clone())
                || ancestors.len() >= super::MAX_DEPTH as usize
            {
                return Err(super::stale(
                    "scope root is not proven to belong to its observed application",
                ));
            }
            current = self.parent(&current, deadline)?.ok_or_else(|| {
                super::stale("scope root is detached from its observed application")
            })?;
            ancestors.push(current.clone());
        }
        ancestors.reverse();
        self.capture_tree(
            root.clone(),
            info,
            ancestors,
            max_depth,
            max_nodes,
            purpose,
            deadline,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn capture_tree(
        &self,
        root: NativeRef,
        mut info: Map<String, Value>,
        ancestors: Vec<NativeRef>,
        max_depth: u32,
        max_nodes: usize,
        purpose: CapturePurpose,
        deadline: Instant,
    ) -> Result<BackendSnapshot, AutomationError> {
        self.ensure_focus_discovery(&info, deadline);
        let input = self.probe_input(deadline).ok();
        let qt_windows = self.read_qt_x11_windows(&mut info, deadline)?;
        let mut snapshot = self.capture_tree_nodes(
            root.clone(),
            info,
            ancestors,
            max_depth,
            max_nodes,
            input.as_ref(),
            qt_windows.as_deref(),
            purpose,
            deadline,
        )?;
        snapshot.qt_x11_windows = qt_windows;
        self.append_focused_branch(
            &root,
            &mut snapshot,
            max_depth,
            max_nodes,
            input.as_ref(),
            purpose,
            deadline,
        )?;
        self.normalize_coordinates(&mut snapshot, deadline)?;
        Ok(snapshot)
    }

    #[allow(clippy::too_many_arguments)]
    fn capture_tree_nodes(
        &self,
        root: NativeRef,
        info: Map<String, Value>,
        ancestors: Vec<NativeRef>,
        max_depth: u32,
        max_nodes: usize,
        input: Option<&InputSupport>,
        qt_windows: Option<&[QtX11Window]>,
        purpose: CapturePurpose,
        deadline: Instant,
    ) -> Result<BackendSnapshot, AutomationError> {
        let mut nodes = Vec::new();
        if ancestors.len() >= max_nodes {
            return Err(driver_error(
                "DRIVER.OUTPUT_TOO_LARGE",
                "scope ancestors exceed the node budget",
            ));
        }
        for ancestor in ancestors {
            let parent = nodes.len().checked_sub(1);
            nodes.push(
                self.read_node(
                    ancestor, parent, &info, input, qt_windows, purpose, deadline,
                )?
                .0,
            );
        }
        let parent = nodes.len().checked_sub(1);
        // Children may live on another bus (an embedded web process), so a
        // node is identified by bus and path together.
        let mut visited: BTreeSet<(String, String)> = nodes
            .iter()
            .map(|node| {
                (
                    node.native.bus_name.clone(),
                    node.native.object_path.clone(),
                )
            })
            .collect();
        visited.insert((root.bus_name.clone(), root.object_path.clone()));
        let mut queue = VecDeque::from([(root, parent, 0u32)]);
        let mut truncated = false;
        let mut truncation_reasons = Vec::new();
        while let Some((target, parent, depth)) = queue.pop_front() {
            self.check_cancelled(false)?;
            remaining(deadline, false)?;
            if nodes.len() >= max_nodes {
                truncated = true;
                capture_issue(
                    &mut truncation_reasons,
                    json!({"code": "max_nodes", "limit": max_nodes}),
                );
                break;
            }
            let (node, child_count) = self.read_node(
                target.clone(),
                parent,
                &info,
                input,
                qt_windows,
                purpose,
                deadline,
            )?;
            let current = nodes.len();
            nodes.push(node);
            match self.child_references(&target, deadline) {
                Ok(listed) => {
                    let node_id = format!("n{current}");
                    if listed.returned_count > child_count {
                        truncated = true;
                        capture_issue(
                            &mut truncation_reasons,
                            json!({"code": "child_count_changed", "node_id": node_id, "reported_children": child_count, "returned_children": listed.returned_count}),
                        );
                    }
                    if depth >= max_depth {
                        if listed.has_children_beyond(child_count) {
                            truncated = true;
                            capture_issue(
                                &mut truncation_reasons,
                                json!({"code": "max_depth", "node_id": node_id, "limit": max_depth}),
                            );
                        }
                        continue;
                    }
                    let children = if listed.returned_count < child_count {
                        let indexed = children_by_index(
                            &IndexedTarget {
                                backend: self,
                                target: &target,
                                deadline,
                            },
                            child_count,
                            max_nodes.saturating_sub(nodes.len() + queue.len()),
                            max_nodes,
                            &node_id,
                        )?;
                        if let Some(issue) = indexed.issue {
                            truncated = true;
                            capture_issue(&mut truncation_reasons, issue);
                        }
                        indexed.children
                    } else {
                        listed
                    };
                    for child in children.items {
                        if nodes.len() + queue.len() >= max_nodes {
                            truncated = true;
                            capture_issue(
                                &mut truncation_reasons,
                                json!({"code": "max_nodes", "node_id": node_id, "limit": max_nodes}),
                            );
                            break;
                        }
                        if !visited.insert((child.bus_name.clone(), child.object_path.clone())) {
                            // A repeated child or a cycle; its subtree is already
                            // queued or captured elsewhere.
                            truncated = true;
                            capture_issue(
                                &mut truncation_reasons,
                                json!({"code": "duplicate_child", "node_id": node_id, "bus_name": child.bus_name, "object_path": child.object_path}),
                            );
                            continue;
                        }
                        queue.push_back((child, Some(current), depth + 1));
                    }
                }
                Err(error)
                    if error.code == "DRIVER.TIMEOUT"
                        || error.code == "DRIVER.OUTPUT_TOO_LARGE" =>
                {
                    return Err(error);
                }
                Err(error) => {
                    truncated = true;
                    capture_issue(
                        &mut truncation_reasons,
                        json!({"code": "children_unavailable", "node_id": format!("n{current}"), "error_code": error.code}),
                    );
                }
            }
        }
        Ok(BackendSnapshot {
            application: info,
            nodes,
            truncated,
            truncation_reasons,
            qt_x11_windows: None,
        })
    }

    // A read-only view for window actions or exact client title conversion.
    fn window_info(
        &self,
        process_id: u32,
        bounds: Bounds,
        path: &Path,
        deadline: Instant,
        request_proof: bool,
    ) -> Option<Value> {
        let mut args = window_args("window-info", process_id, bounds);
        if request_proof {
            args.extend(["--geometry-proof".into(), "1".into()]);
        }
        args.extend([
            "--deadline-monotonic-ns".into(),
            monotonic_deadline_ns(deadline).ok()?.to_string(),
        ]);
        let output = self
            .run_helper(
                path,
                &args,
                None,
                deadline.min(Instant::now() + Duration::from_secs(2)),
                XTEST_OUTPUT_LIMIT,
                XTEST_OUTPUT_LIMIT,
            )
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let info = parse_one_json_object(&output.stdout, "window info").ok()?;
        (info.get("ok") == Some(&json!(true)) && !info.contains_key("dispatch_started"))
            .then_some(Value::Object(info))
    }
}

const INPUT_HELPER_PROTOCOL: u64 = 1;
const KEYBOARD_ROUTE_FEATURES: [&str; 4] = [
    "focus-info",
    "window-focus",
    "atomic-key-dispatch",
    GEOMETRY_FEATURE,
];

#[derive(Clone, Copy)]
enum DragKind {
    Straight,
    Path,
    Between,
}

impl DragKind {
    const ALL: [Self; 3] = [Self::Straight, Self::Path, Self::Between];

    fn required_features(self) -> &'static [&'static str] {
        match self {
            Self::Straight => &["drag", "anchored-straight-drag", GEOMETRY_FEATURE],
            Self::Path => &[
                "drag",
                "anchored-drag-path",
                "cooperative-cancel",
                "window-focus",
                GEOMETRY_FEATURE,
            ],
            Self::Between => &[
                "anchored-drag-between",
                "cooperative-cancel",
                "window-focus",
                GEOMETRY_FEATURE,
            ],
        }
    }

    fn available(self, support: &InputSupport) -> bool {
        self.required_features()
            .iter()
            .all(|feature| support.has(feature))
    }

    fn require(self, support: &InputSupport) -> Result<(), AutomationError> {
        self.required_features()
            .iter()
            .try_for_each(|feature| support.require(feature))
    }
}

/// Capabilities describe the binary, not the user's display. Live display,
/// focus, UID and hit checks still run for every actual operation.
struct InputSupport {
    path: PathBuf,
    features: BTreeSet<String>,
}

fn anchored_keyboard_features(feature: &str) -> impl Iterator<Item = &str> {
    std::iter::once(feature)
        .chain([ANCHORED_KEYBOARD])
        .chain(KEYBOARD_ROUTE_FEATURES)
        .chain(
            matches!(feature, "type-text" | "type-text-keys" | TIMED_TYPING)
                .then_some(TEXT_EVENT_BARRIER),
        )
}

/// Check the XTest keyboard route against features from a successful helper handshake.
pub fn require_x11_keyboard_features(
    command: &str,
    mut has_feature: impl FnMut(&str) -> bool,
) -> Result<(), AutomationError> {
    if let Some(missing) = anchored_keyboard_features(command).find(|feature| !has_feature(feature))
    {
        return Err(missing_helper_feature(missing));
    }
    Ok(())
}

/// Use the same helper capability check for native workflows and control.
pub fn require_x11_timed_typing_features(
    correction: bool,
    mut has_feature: impl FnMut(&str) -> bool,
) -> Result<(), AutomationError> {
    if !has_feature(TIMED_TYPING) {
        return Err(super::timed_typing_unavailable());
    }
    require_x11_keyboard_features(TIMED_TYPING, &mut has_feature)?;
    for feature in [TEXT_CONFIRMATION_ACK, "cooperative-cancel"] {
        if !has_feature(feature) {
            return Err(missing_helper_feature(feature));
        }
    }
    if correction && !has_feature("timed-typing-correction-v1") {
        return Err(missing_helper_feature("timed-typing-correction-v1"));
    }
    Ok(())
}

impl InputSupport {
    fn has_drag(&self) -> bool {
        DragKind::ALL.into_iter().any(|kind| kind.available(self))
    }

    fn has(&self, feature: &str) -> bool {
        self.features.contains(feature)
    }

    fn has_anchored_keyboard(&self, feature: &str) -> bool {
        anchored_keyboard_features(feature).all(|feature| self.has(feature))
    }

    fn require_anchored_keyboard(&self, feature: &str) -> Result<(), AutomationError> {
        require_x11_keyboard_features(feature, |required| self.has(required))
    }

    fn require(&self, feature: &str) -> Result<(), AutomationError> {
        if self.has(feature) {
            Ok(())
        } else {
            Err(missing_helper_feature(feature))
        }
    }

    fn has_keyboard_route(&self) -> bool {
        KEYBOARD_ROUTE_FEATURES
            .iter()
            .all(|feature| self.has(feature))
    }

    fn require_keyboard_route(&self) -> Result<(), AutomationError> {
        for feature in KEYBOARD_ROUTE_FEATURES {
            self.require(feature)?;
        }
        Ok(())
    }
}

fn missing_helper_feature(feature: &str) -> AutomationError {
    incompatible_helper("required helper feature is unavailable")
        .with_detail("required_feature", json!(feature))
}

fn incompatible_helper(reason: &str) -> AutomationError {
    driver_error(
        "DRIVER.HELPER_INCOMPATIBLE",
        format!("{reason}; rebuild and install the Linux XTest helper from the same source as aad"),
    )
    .with_detail("expected_protocol", json!(INPUT_HELPER_PROTOCOL))
    .with_detail("dispatch_started", json!(false))
}

fn parse_helper_description(output: HelperOutput) -> Result<BTreeSet<String>, AutomationError> {
    if !output.status.success() {
        return Err(incompatible_helper(
            "Linux XTest helper does not support the capability handshake",
        ));
    }
    let description =
        parse_one_json_object(&output.stdout, "input helper capabilities").map_err(|_| {
            incompatible_helper("Linux XTest helper returned an invalid capability handshake")
        })?;
    if description.get("helper").and_then(Value::as_str) != Some("aad-linux-xtest")
        || description.get("protocol").and_then(Value::as_u64) != Some(INPUT_HELPER_PROTOCOL)
    {
        return Err(incompatible_helper(
            "Linux XTest helper protocol does not match this adapter",
        ));
    }
    let features = description
        .get("features")
        .and_then(Value::as_array)
        .filter(|items| items.len() <= 64)
        .ok_or_else(|| incompatible_helper("Linux XTest helper feature list is invalid"))?;
    let mut result = BTreeSet::new();
    for feature in features {
        let feature = feature
            .as_str()
            .filter(|feature| {
                !feature.is_empty()
                    && feature.len() <= 64
                    && feature
                        .bytes()
                        .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == b'-')
            })
            .ok_or_else(|| incompatible_helper("Linux XTest helper feature name is invalid"))?;
        if !result.insert(feature.to_string()) {
            return Err(incompatible_helper(
                "Linux XTest helper features contain duplicates",
            ));
        }
    }
    Ok(result)
}

fn probe_input_helper(path: &Path, deadline: Instant) -> Result<BTreeSet<String>, AutomationError> {
    let output = run_helper(
        path,
        &["describe".into()],
        None,
        deadline.min(Instant::now() + Duration::from_millis(500)),
        XTEST_OUTPUT_LIMIT,
        XTEST_OUTPUT_LIMIT,
    )
    .map_err(|error| {
        incompatible_helper("Linux XTest helper capability handshake failed")
            .with_detail("cause_code", json!(error.code))
    })?;
    parse_helper_description(output)
}

#[derive(Clone, Copy)]
enum HelperKind {
    Input,
    Capture,
}

struct HelperOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn validate_helper(path: &Path) -> Result<(), AutomationError> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let metadata = std::fs::symlink_metadata(path).map_err(|error| {
        driver_error("DRIVER.UNAVAILABLE", "Linux X11 helper cannot be inspected")
            .with_detail("cause", json!(error.to_string()))
    })?;
    if !metadata.is_file()
        || metadata.file_type().is_symlink()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.permissions().mode() & 0o022 != 0
        || metadata.permissions().mode() & 0o100 == 0
    {
        return Err(driver_error(
            "DRIVER.UNAVAILABLE",
            "Linux X11 helper identity or permissions are not trusted",
        ));
    }
    Ok(())
}

fn helper_environment(command: &mut Command) {
    command.env_clear();
    for name in [
        "DISPLAY",
        "XAUTHORITY",
        "XDG_SESSION_TYPE",
        "XDG_CURRENT_DESKTOP",
        "DESKTOP_SESSION",
    ] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
}

fn run_helper(
    path: &Path,
    args: &[String],
    input: Option<&[u8]>,
    deadline: Instant,
    stdout_limit: usize,
    stderr_limit: usize,
) -> Result<HelperOutput, AutomationError> {
    run_helper_cancellable(
        path,
        args,
        input,
        deadline,
        stdout_limit,
        stderr_limit,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_helper_cancellable(
    path: &Path,
    args: &[String],
    input: Option<&[u8]>,
    deadline: Instant,
    stdout_limit: usize,
    stderr_limit: usize,
    token: Option<&super::CancellationToken>,
) -> Result<HelperOutput, AutomationError> {
    if let Some(token) = token {
        token.check()?;
    }
    remaining(deadline, false)?;
    let mut command = Command::new(path);
    command
        .args(args)
        .current_dir(path.parent().unwrap_or_else(|| Path::new("/")))
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    helper_environment(&mut command);
    use std::os::unix::process::CommandExt;
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().map_err(|error| {
        driver_error(
            "DRIVER.UNAVAILABLE",
            "Linux X11 helper could not be started",
        )
        .with_detail("cause", json!(error.to_string()))
    })?;
    if let Some(stdin) = child.stdin.as_ref() {
        use std::os::fd::AsRawFd;
        let fd = stdin.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            terminate(&mut child);
            return Err(driver_error(
                "DRIVER.UNAVAILABLE",
                "helper input pipe could not be made cancellable",
            ));
        }
    }
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let mut stderr = child.stderr.take().expect("stderr is piped");
    let (sender, receiver) = mpsc::channel();
    let stdout_sender = sender.clone();
    let stdout_thread = std::thread::spawn(move || {
        let _ = stdout_sender.send(("stdout", read_bounded(&mut stdout, stdout_limit)));
    });
    let stderr_thread = std::thread::spawn(move || {
        let _ = sender.send(("stderr", read_bounded(&mut stderr, stderr_limit)));
    });
    let mut stdout_result = None;
    let mut stderr_result = None;
    let mut status = None;
    let mut input_offset = 0;
    loop {
        match receiver.recv_timeout(Duration::from_millis(10)) {
            Ok(("stdout", Ok(bytes))) => stdout_result = Some(bytes),
            Ok(("stderr", Ok(bytes))) => stderr_result = Some(bytes),
            Ok((name, Err(error))) => {
                terminate(&mut child);
                let _ = stdout_thread.join();
                let _ = stderr_thread.join();
                return Err(driver_error(
                    "DRIVER.ACTION_FAILED",
                    "Linux X11 helper output exceeded its limit",
                )
                .with_detail("stream", json!(name))
                .with_detail("cause", json!(error.to_string())));
            }
            Ok(_) | Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => {
            }
        }
        if status.is_none() {
            status = child.try_wait().map_err(|error| {
                driver_error(
                    "DRIVER.ACTION_FAILED",
                    "Linux X11 helper state could not be read",
                )
                .with_detail("cause", json!(error.to_string()))
            })?;
        }
        if let Some(token) = token.filter(|token| token.is_cancelled()) {
            // Let the helper's signal handler release owned input and restore
            // the clipboard. Cleanup is independent of the cancelled token.
            let clean_exit = terminate_with_grace(&mut child, Duration::from_secs(3));
            let _ = stdout_thread.join();
            let _ = stderr_thread.join();
            while let Ok((name, result)) = receiver.try_recv() {
                if name == "stdout" {
                    stdout_result = result.ok();
                }
            }
            let dispatched = stdout_result.as_deref().is_some_and(helper_dispatched);
            let error = token
                .check()
                .unwrap_err()
                .with_effect(if dispatched || !clean_exit {
                    "unknown"
                } else {
                    "not_applied"
                })
                .with_detail("dispatch_started", json!(dispatched))
                .with_detail("helper_exited_before_kill", json!(clean_exit));
            return Err(with_helper_receipt(
                error,
                stdout_result.as_deref().unwrap_or_default(),
            ));
        }
        if status.is_some() && stdout_result.is_some() && stderr_result.is_some() {
            break;
        }
        if Instant::now() >= deadline {
            let clean_exit = terminate_with_grace(&mut child, Duration::from_secs(3));
            let _ = stdout_thread.join();
            let _ = stderr_thread.join();
            while let Ok((name, result)) = receiver.try_recv() {
                if name == "stdout" {
                    stdout_result = result.ok();
                }
            }
            let dispatched = stdout_result.as_deref().is_some_and(helper_dispatched);
            let error = super::timeout_error(dispatched || !clean_exit)
                .with_detail("dispatch_started", json!(dispatched))
                .with_detail("helper_exited_before_kill", json!(clean_exit));
            return Err(with_helper_receipt(
                error,
                stdout_result.as_deref().unwrap_or_default(),
            ));
        }
        if let (Some(input), Some(stdin)) = (input, child.stdin.as_mut()) {
            // A helper may stop consuming stdin. Never block cancellation or
            // the deadline on a payload larger than the kernel pipe capacity.
            let result = stdin.write(&input[input_offset..]);
            match result {
                Ok(written) => {
                    input_offset += written;
                    if input_offset == input.len() {
                        child.stdin.take();
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => {
                    let clean_exit = terminate_with_grace(&mut child, Duration::from_secs(3));
                    let _ = stdout_thread.join();
                    let _ = stderr_thread.join();
                    while let Ok((name, result)) = receiver.try_recv() {
                        if name == "stdout" {
                            stdout_result = result.ok();
                        }
                    }
                    let dispatched = stdout_result.as_deref().is_some_and(helper_dispatched);
                    let error =
                        driver_error("DRIVER.ACTION_FAILED", "helper input could not be written")
                            .with_effect(if dispatched || !clean_exit {
                                "unknown"
                            } else {
                                "not_applied"
                            })
                            .with_detail("dispatch_started", json!(dispatched))
                            .with_detail("helper_exited_before_kill", json!(clean_exit));
                    return Err(with_helper_receipt(
                        error,
                        stdout_result.as_deref().unwrap_or_default(),
                    ));
                }
            }
        }
    }
    let _ = stdout_thread.join();
    let _ = stderr_thread.join();
    Ok(HelperOutput {
        status: status.expect("helper exited"),
        stdout: stdout_result.unwrap_or_default(),
        stderr: stderr_result.unwrap_or_default(),
    })
}

fn helper_dispatched(bytes: &[u8]) -> bool {
    bytes
        .split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .any(|value| value["event"] == "dispatch_started" || value["dispatch_started"] == true)
}

fn mapping_notice(frame: &Value) -> bool {
    frame["event"] == "keyboard_mapping"
        && frame["state"] == "borrowed"
        && frame.as_object().is_some_and(|object| object.len() == 2)
}

fn helper_input_receipt(bytes: &[u8]) -> Map<String, Value> {
    let mut receipt = Map::new();
    let mut mapping = None;
    let mut duplicate = false;
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        let Ok(frame) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let complete = line.ends_with(b"\n");
        if complete && mapping_notice(&frame) {
            // The guard can outlive a killed helper. Its eventual result is
            // unknown unless the helper actually reported it before exiting.
            duplicate |= mapping.replace("unknown").is_some();
        }
        if frame["event"] == "input_progress" {
            if let Some(progress) = parse_helper_progress(&frame) {
                if complete
                    && mapping.is_some()
                    && !duplicate
                    && progress["unit"] == "codepoint"
                    && frame.get("ok").is_none()
                {
                    mapping = match frame["keyboard_mapping"].as_str() {
                        Some("restored") => Some("restored"),
                        Some("conflict") => Some("conflict"),
                        Some("failed") => Some("failed"),
                        Some("unknown") => Some("unknown"),
                        _ => mapping,
                    };
                }
                receipt.insert("input_progress".into(), progress);
            }
            break;
        }
    }
    if let Some(restore) = mapping {
        receipt.insert(
            "keyboard_mapping".into(),
            json!({"modified":true, "restore":restore, "scope":"x11_core_keyboard"}),
        );
    }
    receipt
}

fn parse_helper_progress(progress: &Value) -> Option<Value> {
    let unit = progress["unit"].as_str()?;
    let delivered = progress["delivered"].as_u64()?;
    let total = progress["total"].as_u64()?;
    let proven_window = progress["proven_window"].as_u64()?;
    let released = progress["released"].as_bool()?;
    if !matches!(
        unit,
        "codepoint" | "key" | "chord" | "paste" | "button" | "pointer_event" | "wheel_detent"
    ) || delivered > total
        || proven_window > u64::from(u32::MAX)
    {
        return None;
    }
    let mut result = json!({"unit": unit, "delivered": delivered, "total": total,
                "proven_window": proven_window, "released": released});
    if unit == "wheel_detent" {
        let moved = progress["pointer_moved"].as_bool()?;
        let attempted = progress["attempted"].as_u64()?;
        let dispatched = progress["dispatch_ms"].as_array()?;
        let checks = progress["check_ms"].as_array()?;
        // Older helpers did not measure barriers. Preserve that unknown
        // rather than manufacturing zero waits for their progress receipts.
        let barriers = match progress.get("barrier_wait_ms") {
            Some(value) => Some(value.as_array()?),
            None => None,
        };
        if !(1..=30).contains(&total)
            || attempted > total
            || attempted < delivered
            || attempted - delivered > 1
            || (attempted > 0 && !moved)
            || dispatched.len() as u64 != delivered
            || barriers.is_some_and(|waits| waits.len() as u64 != delivered)
            || checks.len() as u64 > total
            || (checks.len() as u64) < attempted
            || dispatched
                .iter()
                .chain(checks)
                .chain(barriers.into_iter().flatten())
                .any(|ms| ms.as_u64().is_none_or(|ms| ms > 7000))
            || dispatched
                .windows(2)
                .any(|pair| pair[0].as_u64() > pair[1].as_u64())
        {
            return None;
        }
        result["pointer_moved"] = json!(moved);
        result["attempted"] = json!(attempted);
        result["dispatch_ms"] = json!(dispatched);
        result["check_ms"] = json!(checks);
        if let Some(barriers) = barriers {
            result["barrier_wait_ms"] = json!(barriers);
        }
    }
    if unit == "pointer_event" {
        let moves = progress["moves"].as_u64()?;
        let press_check_ms = progress["press_check_ms"].as_u64()?;
        let release_check_ms = progress["release_check_ms"].as_u64()?;
        let down_attempted = progress["down_attempted"].as_bool()?;
        let up_confirmed = progress["up_confirmed"].as_bool()?;
        let cleanup_motion = progress["cleanup_motion"].as_bool()?;
        if moves > delivered || (up_confirmed && !down_attempted) {
            return None;
        }
        result["moves"] = json!(moves);
        result["press_check_ms"] = json!(press_check_ms);
        result["release_check_ms"] = json!(release_check_ms);
        result["down_attempted"] = json!(down_attempted);
        result["up_confirmed"] = json!(up_confirmed);
        result["cleanup_motion"] = json!(cleanup_motion);
    }
    Some(result)
}

fn with_helper_receipt(mut error: AutomationError, stdout: &[u8]) -> AutomationError {
    error.details.extend(helper_input_receipt(stdout));
    for frame in stdout
        .split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .filter(|value| value["ok"].is_boolean())
    {
        if let Some(restored) = frame["restored"].as_str().filter(|state| {
            matches!(
                *state,
                "untouched" | "restored" | "ownership_changed" | "cleared" | "lost" | "unknown"
            )
        }) {
            error = error.with_detail("clipboard_restored", json!(restored));
        }
    }
    error
}

fn read_bounded(reader: &mut impl Read, limit: usize) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "output limit exceeded",
        ));
    }
    Ok(bytes)
}

fn terminate(child: &mut Child) {
    terminate_with_grace(child, Duration::from_millis(200));
}

fn terminate_with_grace(child: &mut Child, grace: Duration) -> bool {
    // Never signal a helper's process group after the helper has exited.
    if child.try_wait().ok().flatten().is_some() {
        return true;
    }
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGTERM);
    }
    // Signal first, then EOF: a cooperative helper must not treat an unfinished
    // text frame as an ordinary completed request before seeing cancellation.
    child.stdin.take();
    let grace = Instant::now() + grace;
    while Instant::now() < grace {
        if child.try_wait().ok().flatten().is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}

fn parse_input_helper(
    output: HelperOutput,
    phase: &str,
    minimum_events: u64,
    process_id: u32,
) -> Result<Value, AutomationError> {
    let mut dispatched = false;
    let mut result = None;
    for line in output.stdout.split(|byte| *byte == b'\n') {
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if value["event"] == "dispatch_started" {
            dispatched = true;
        } else if value.get("ok").is_some() {
            dispatched |= value["dispatch_started"] == true;
            result = value.as_object().cloned();
        }
    }
    if output.status.success() {
        let result = result.ok_or_else(|| {
            with_helper_receipt(
                driver_error("DRIVER.UNKNOWN_EFFECT", "helper success result is missing")
                    .with_effect("unknown"),
                &output.stdout,
            )
        })?;
        if !dispatched
            || result.get("ok") != Some(&Value::Bool(true))
            || result
                .get("events")
                .and_then(Value::as_u64)
                .is_none_or(|events| events < minimum_events)
        {
            return Err(with_helper_receipt(
                driver_error(
                    "DRIVER.UNKNOWN_EFFECT",
                    "helper did not prove successful input dispatch",
                )
                .with_effect("unknown"),
                &output.stdout,
            ));
        }
        let mut answer = json!({"native_interface": "XTEST", "synthetic_input": true, "submitted": true, "events": result["events"], "codepoints": result.get("codepoints").cloned().unwrap_or(Value::Null), "expected_process_id": process_id});
        answer
            .as_object_mut()
            .unwrap()
            .extend(helper_input_receipt(&output.stdout));
        // Window and paste commands report what they observed afterwards.
        for key in [
            "consumed",
            "restored",
            "reached",
            "window",
            "window_binding",
            "action",
            "exists",
            "minimized",
            "maximized",
            "active",
        ] {
            if let Some(value) = result.get(key) {
                answer[key] = value.clone();
            }
        }
        if let Some(diagnostics) = result.get("paste_diagnostics").and_then(Value::as_object) {
            let mut safe = Map::new();
            for key in [
                "selection_requests",
                "accepted_requests",
                "rejected_requests",
                "targets_requests",
                "metadata_requests",
                "text_requests",
                "unsupported_requests",
                "failed_writes",
                "selection_lost",
                "deadline_exceeded",
                "target_window_found",
                "resource_mask_available",
            ] {
                if let Some(value) = diagnostics
                    .get(key)
                    .filter(|value| value.is_u64() || value.is_boolean())
                {
                    safe.insert(key.into(), value.clone());
                }
            }
            answer["paste_diagnostics"] = Value::Object(safe);
        }
        return Ok(answer);
    }
    let code = output.status.code();
    let helper_code = helper_error_code(&output.stdout);
    if dispatched && helper_code.as_deref() == Some("drag_endpoint_changed") {
        return Err(with_helper_receipt(
            driver_error(
                "DRIVER.POINT_NOT_PROVEN",
                "a drag endpoint no longer matches its observed window after dispatch started",
            )
            .with_effect("unknown")
            .with_detail("phase", json!(phase))
            .with_detail("helper_code", json!(helper_code))
            .with_detail("dispatch_started", json!(true)),
            &output.stdout,
        ));
    }
    if !dispatched {
        if let Some(mapped) = helper_code.as_deref().and_then(map_helper_code) {
            return Err(with_helper_receipt(
                mapped
                    .with_detail("helper_code", json!(helper_code))
                    .with_detail("helper_exit_code", json!(code))
                    .with_detail("dispatch_started", json!(false)),
                &output.stdout,
            ));
        }
    }
    if dispatched || code == Some(70) {
        let message = match helper_code.as_deref() {
            Some("text_stroke_unconfirmed") => {
                "the X11 application did not acknowledge the last key release; typing stopped"
            }
            _ => "XTest helper failed after dispatch",
        };
        return Err(with_helper_receipt(
            driver_error("DRIVER.UNKNOWN_EFFECT", message)
                .with_effect("unknown")
                .with_detail("phase", json!(phase))
                .with_detail("helper_code", json!(helper_code))
                .with_detail("dispatch_started", json!(dispatched)),
            &output.stdout,
        ));
    }
    let (error_code, message, retryable) = match code {
        Some(69) => ("DRIVER.UNAVAILABLE", "X11/XTest is unavailable", false),
        Some(74) => (
            "DRIVER.ACTION_UNSUPPORTED",
            "the current X11 keyboard group and lock state cannot produce the requested \
             text or keys; nothing was sent",
            false,
        ),
        Some(75) => (
            "DRIVER.TIMEOUT",
            "XTest helper timed out before dispatch",
            true,
        ),
        _ => (
            "DRIVER.ACTION_FAILED",
            "XTest helper failed before dispatch",
            false,
        ),
    };
    Err(with_helper_receipt(
        driver_error(error_code, message)
            .with_retryable(retryable)
            .with_detail("helper_exit_code", json!(code))
            .with_detail("helper_code", json!(helper_code))
            .with_detail("dispatch_started", json!(false)),
        &output.stdout,
    ))
}

/// The `code` of the helper's failure record, if it printed one.
fn helper_error_code(stdout: &[u8]) -> Option<String> {
    stdout
        .split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .find(|value| value["ok"] == false)
        .and_then(|value| value["code"].as_str().map(str::to_string))
}

/// Helper refusals that have a precise driver meaning (all before dispatch).
fn map_helper_code(code: &str) -> Option<AutomationError> {
    Some(match code {
        "window_manager_unsupported" => driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "the window manager does not support this EWMH window request",
        ),
        "window_not_found" | "window_ambiguous" | "target_window_changed" => driver_error(
            "DRIVER.STALE_SNAPSHOT",
            "no single top-level X11 window of the process matches the observed frame",
        ),
        "clipboard_protected" => driver_error(
            "DRIVER.CLIPBOARD_PROTECTED",
            "the clipboard holds content marked for password managers (x-kde-passwordManagerHint)",
        ),
        "clipboard_too_large" => driver_error(
            "DRIVER.CLIPBOARD_TOO_LARGE",
            "the clipboard holds more than can be kept, so nothing was pasted",
        ),
        "clipboard_unreadable" => driver_error(
            "DRIVER.CLIPBOARD_BUSY",
            "the original clipboard contents could not be saved, so nothing was pasted",
        ),
        "clipboard_owner_changed" => driver_error(
            "DRIVER.CLIPBOARD_BUSY",
            "clipboard ownership changed before dispatch, so nothing was pasted",
        ),
        "clipboard_timestamp_unavailable" => driver_error(
            "DRIVER.CLIPBOARD_BUSY",
            "the X server did not provide a clipboard timestamp, so nothing was pasted",
        ),
        "clipboard_busy" => driver_error(
            "DRIVER.CLIPBOARD_BUSY",
            "the clipboard could not be preserved for this paste, so nothing was pasted",
        ),
        "focus_owner_mismatch" | "focus_owner_changed" => driver_error(
            "DRIVER.FOCUS_LOST",
            "keyboard focus is not in the target's process; no key was sent",
        ),
        "text_event_barrier_unavailable" => driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "the observed X11 window does not offer keyboard processing acknowledgements; no key was sent",
        ),
        "target_point_mismatch" => driver_error(
            "DRIVER.POINT_NOT_PROVEN",
            "the pointer location is not on a target-process window; no input was sent",
        ),
        "pointer_position_changed" => driver_error(
            "DRIVER.STALE_SNAPSHOT",
            "pointer position changed after the timed click was planned",
        ),
        "pointer_state_changed" | "unsupported_pointer_mapping" => driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "timed click requires an idle pointer and an ordinary left-button mapping",
        ),
        "no_timed_click_escape" => driver_error(
            "DRIVER.POINT_NOT_PROVEN",
            "timed click could not prove a release location outside the button",
        ),
        "modifier_unavailable_or_held" => driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "a pointer modifier is unavailable or already held; no input was sent",
        ),
        "input_already_held" => driver_error(
            "DRIVER.ACTION_UNSUPPORTED",
            "external input is already held; no input was sent or released",
        ),
        _ => return None,
    })
}

fn after_focus(error: AutomationError) -> AutomationError {
    if error.code == "DRIVER.CANCELLED" {
        error.with_effect("unknown")
    } else if error.code == "DRIVER.UNKNOWN_EFFECT" {
        error
    } else {
        let progress = error.details.get("input_progress").cloned();
        let mut result = driver_error(
            "DRIVER.UNKNOWN_EFFECT",
            "target focus changed before synthetic input completed",
        )
        .with_effect("unknown")
        .with_cause(error);
        if let Some(progress) = progress {
            result = result.with_detail("input_progress", progress);
        }
        result
    }
}

fn parse_one_json_object(bytes: &[u8], name: &str) -> Result<Map<String, Value>, AutomationError> {
    let lines = bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    if lines.len() != 1 {
        return Err(driver_error(
            "DRIVER.CAPTURE_FAILED",
            format!("{name} must contain exactly one record"),
        ));
    }
    serde_json::from_slice::<Value>(lines[0])
        .ok()
        .and_then(|value| value.as_object().cloned())
        .ok_or_else(|| driver_error("DRIVER.CAPTURE_FAILED", format!("{name} is invalid")))
}

fn map_capture_failure(status: ExitStatus, metadata: &Map<String, Value>) -> AutomationError {
    let code = status.code();
    let (error_code, message, retryable) = match code {
        Some(69) => ("DRIVER.UNAVAILABLE", "X11 capture is unavailable", false),
        Some(75) => ("DRIVER.TIMEOUT", "X11 capture helper timed out", true),
        _ => (
            "DRIVER.CAPTURE_FAILED",
            "X11 capture helper failed closed",
            false,
        ),
    };
    driver_error(error_code, message)
        .with_retryable(retryable)
        .with_detail("helper_exit_code", json!(code))
        .with_detail(
            "helper_code",
            metadata.get("code").cloned().unwrap_or(Value::Null),
        )
}

fn validate_capture_metadata(
    metadata: &Map<String, Value>,
    process_id: u32,
    bounds: Bounds,
    png_bytes: usize,
) -> Result<(), AutomationError> {
    let integer = |name: &str| metadata.get(name).and_then(Value::as_u64);
    let signed = |name: &str| metadata.get(name).and_then(Value::as_i64);
    if metadata.get("ok") != Some(&Value::Bool(true))
        || integer("schema_version") != Some(1)
        || metadata.get("capture_method") != Some(&json!("x11_root_xgetimage"))
        || metadata.get("format") != Some(&json!("png"))
        || metadata.get("mime_type") != Some(&json!("image/png"))
        || integer("expected_pid") != Some(u64::from(process_id))
        || integer("target_pid") != Some(u64::from(process_id))
        || signed("x") != Some(i64::from(bounds.x))
        || signed("y") != Some(i64::from(bounds.y))
        || signed("width") != Some(i64::from(bounds.width))
        || signed("height") != Some(i64::from(bounds.height))
        || integer("png_bytes") != Some(png_bytes as u64)
        || metadata.get("cursor_included") != Some(&Value::Bool(false))
        || metadata.get("occlusion_checked") != Some(&Value::Bool(true))
        || metadata.get("same_euid_verified") != Some(&Value::Bool(true))
        || metadata.get("scene_stable") != Some(&Value::Bool(true))
        || [
            "target_window",
            "target_top_level_window",
            "root_window",
            "root_width",
            "root_height",
        ]
        .iter()
        .any(|name| integer(name).is_none_or(|value| value == 0))
    {
        return Err(driver_error(
            "DRIVER.CAPTURE_FAILED",
            "X11 capture helper evidence does not match the request",
        ));
    }
    Ok(())
}

fn monotonic_deadline_ns(deadline: Instant) -> Result<u64, AutomationError> {
    remaining(deadline, false)?;
    let mut clock = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut clock) } != 0 {
        return Err(driver_error(
            "DRIVER.UNAVAILABLE",
            "monotonic clock is unavailable",
        ));
    }
    let now = u64::try_from(clock.tv_sec)
        .unwrap_or(0)
        .saturating_mul(1_000_000_000)
        .saturating_add(u64::try_from(clock.tv_nsec).unwrap_or(0));
    let delta = deadline
        .saturating_duration_since(Instant::now())
        .as_nanos()
        .min(u128::from(u64::MAX)) as u64;
    Ok(now.saturating_add(delta))
}

fn optional_text(value: Option<String>) -> Value {
    value
        .map(|value| Value::String(value.chars().take(MAX_FIELD_CHARS).collect()))
        .unwrap_or(Value::Null)
}

fn session_info() -> Map<String, Value> {
    let optional = |name: &str| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.is_empty())
            .map_or(Value::Null, Value::String)
    };
    Map::from_iter([
        ("session_type".into(), optional("XDG_SESSION_TYPE")),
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
        ("display".into(), optional("DISPLAY")),
        ("wayland_display".into(), optional("WAYLAND_DISPLAY")),
        (
            "session_bus_advertised".into(),
            json!(std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some()),
        ),
        (
            "atspi_bus_advertised".into(),
            json!(std::env::var_os("AT_SPI_BUS_ADDRESS").is_some()),
        ),
    ])
}

fn unavailable(
    message: &str,
    session: &Map<String, Value>,
    error: impl std::fmt::Display,
) -> AutomationError {
    driver_error("DRIVER.UNAVAILABLE", message)
        .with_detail("reason", json!("session_or_bus_unavailable"))
        .with_detail("session", Value::Object(session.clone()))
        .with_detail("cause", json!(error.to_string()))
}

/// Optional reads from one application. After one goes unanswered the others
/// are not tried: each would wait as long again.
struct Asked {
    until: Instant,
    silent: bool,
}

impl Asked {
    async fn read<T>(
        &mut self,
        read: impl std::future::Future<Output = zbus::Result<T>>,
    ) -> Option<T> {
        if self.silent {
            return None;
        }
        let late = async {
            async_io::Timer::at(self.until).await;
            Err(zbus::Error::InputOutput(Arc::new(
                std::io::ErrorKind::TimedOut.into(),
            )))
        };
        match futures_lite::future::race(read, late).await {
            Ok(value) => Some(value),
            Err(error) => {
                self.silent = matches!(&error, zbus::Error::InputOutput(cause)
                    if cause.kind() == std::io::ErrorKind::TimedOut);
                None
            }
        }
    }
}

/// Runs the reads concurrently and returns their results in order.
async fn side_by_side<T>(reads: Vec<impl std::future::Future<Output = T>>) -> Vec<T> {
    let mut reads: Vec<_> = reads.into_iter().map(Box::pin).collect();
    let mut results: Vec<Option<T>> = reads.iter().map(|_| None).collect();
    std::future::poll_fn(|context| {
        for (read, result) in reads.iter_mut().zip(&mut results) {
            if result.is_none() {
                if let std::task::Poll::Ready(value) = read.as_mut().poll(context) {
                    *result = Some(value);
                }
            }
        }
        if results.iter().all(Option::is_some) {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
    results.into_iter().flatten().collect()
}

fn native_failure(
    operation: &str,
    target: &NativeRef,
    error: impl std::fmt::Display,
) -> AutomationError {
    driver_error(
        "DRIVER.ACTION_FAILED",
        format!("AT-SPI native operation {operation} failed"),
    )
    .with_detail("operation", json!(operation))
    .with_detail("bus_name", json!(target.bus_name))
    .with_detail("object_path", json!(target.object_path))
    .with_detail("cause", json!(error.to_string()))
}

// ---------------------------------------------------------------------------
// Watching a person work
//
// Two sources feed one buffer of raw events in the shared shape that
// `aad_control::recording` turns into steps: AT-SPI signals from the watched
// application (text edits, checked state, focus), and the XTest helper's
// `record-input`, which reports clicks, wheel turns and key presses landing on
// that application's windows. Elements are described through `read_node`, so
// a recorded locator matches what a snapshot shows.
// ---------------------------------------------------------------------------

const MAX_WATCHED: usize = 2_000;
const WATCH_LIFETIME: Duration = Duration::from_secs(3_600);

#[derive(Default)]
struct Watched {
    events: VecDeque<Value>,
    dropped: u64,
    /// The element that last took focus, for key presses.
    focused: Option<Value>,
}

impl Watched {
    fn push(&mut self, event: Value) {
        if self.events.len() >= MAX_WATCHED {
            self.events.pop_front();
            self.dropped += 1;
        }
        self.events.push_back(event);
    }
}

pub(crate) struct LinuxRecorder {
    stop: Arc<AtomicBool>,
    buffer: Arc<Mutex<Watched>>,
    input: Child,
}

/// Milliseconds on the same clock as the helper's `steady_clock`.
fn monotonic_ms() -> u64 {
    let mut clock = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut clock) };
    u64::try_from(clock.tv_sec).unwrap_or(0) * 1_000
        + u64::try_from(clock.tv_nsec).unwrap_or(0) / 1_000_000
}

/// A key press worth a step: a combination with ctrl, alt or super, or a key
/// no text change would show. Plain typing is recorded as the text it made.
fn chord(value: &Value) -> Option<Vec<String>> {
    let raw = value["key"].as_str()?;
    let key = match raw {
        "Return" | "KP_Enter" => "enter".to_string(),
        "Tab" | "ISO_Left_Tab" => "tab".into(),
        "Escape" => "escape".into(),
        "BackSpace" => "backspace".into(),
        "Delete" => "delete".into(),
        "Prior" => "pageup".into(),
        "Next" => "pagedown".into(),
        "Home" | "End" | "Left" | "Right" | "Up" | "Down" | "Insert" => raw.to_lowercase(),
        "space" => "space".into(),
        other if other.len() == 1 => other.to_lowercase(),
        other
            if other.starts_with('F')
                && other[1..]
                    .parse::<u8>()
                    .is_ok_and(|n| (1..=24).contains(&n)) =>
        {
            other.to_lowercase()
        }
        _ => return None,
    };
    let held = |name: &str| value[name] == true;
    let named =
        matches!(key.as_str(), "enter" | "tab" | "escape") || key.starts_with('f') && key.len() > 1;
    if !(held("ctrl") || held("alt") || held("super") || named) {
        return None;
    }
    let mut keys = Vec::new();
    for (flag, name) in [
        ("ctrl", "ctrl"),
        ("shift", "shift"),
        ("alt", "alt"),
        ("super", "super"),
    ] {
        if held(flag) {
            keys.push(name.to_string());
        }
    }
    keys.push(key);
    Some(keys)
}

impl LinuxBackend {
    /// An element as the watched events carry it.
    fn describe(&self, target: &NativeRef, info: &Map<String, Value>) -> Option<Value> {
        let deadline = Instant::now() + Duration::from_secs(2);
        let (node, _) = self
            .read_node(
                target.clone(),
                None,
                info,
                None,
                None,
                CapturePurpose::Observation,
                deadline,
            )
            .ok()?;
        let protected = node.states.get("protected").copied().flatten() == Some(true);
        Some(json!({
            "role": node.role,
            "name": node.name.unwrap_or_default(),
            "capture_identity": [target.bus_name, target.object_path],
            "protected": protected,
            "value": if protected { Value::Null } else { json!(node.value) },
        }))
    }

    /// The deepest element of the application under a screen point.
    fn element_at(&self, root: &NativeRef, point: (i32, i32)) -> Option<NativeRef> {
        let deadline = Instant::now() + Duration::from_secs(2);
        for window in self.children(root, deadline).ok()? {
            let Ok(Some(mut current)) = self.accessible_at_point(&window, point, deadline) else {
                continue;
            };
            for _ in 0..32 {
                match self.accessible_at_point(&current, point, deadline) {
                    Ok(Some(next)) if next != current => current = next,
                    _ => break,
                }
            }
            return Some(current);
        }
        None
    }

    fn watch_signals(
        self,
        root: NativeRef,
        info: Map<String, Value>,
        stop: Arc<AtomicBool>,
        buffer: Arc<Mutex<Watched>>,
    ) {
        // Applications only emit what someone has asked the registry for.
        if let Ok(registry) = Proxy::new(
            &self.connection,
            REGISTRY_NAME,
            "/org/a11y/atspi/registry",
            "org.a11y.atspi.Registry",
        ) {
            // GTK's bridge reads the libatspi spelling; Qt 5 only recognises
            // the D-Bus one ("Object:TextChanged") and ignores the other.
            for event in [
                "object:text-changed",
                "object:state-changed:checked",
                "object:state-changed:focused",
                "Object:TextChanged",
                "Object:StateChanged",
            ] {
                if registry
                    .call_method("RegisterEvent", &(event, Vec::<String>::new(), ""))
                    .is_err()
                {
                    let _ = registry.call_method("RegisterEvent", &(event,));
                }
            }
        }
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(root.bus_name.as_str())
            .and_then(|builder| builder.interface("org.a11y.atspi.Event.Object"))
            .map(|builder| builder.build());
        let Ok(rule) = rule else { return };
        let Ok(messages) =
            zbus::blocking::MessageIterator::for_match_rule(rule, &self.connection, Some(256))
        else {
            return;
        };
        for message in messages {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            let Ok(message) = message else { continue };
            let header = message.header();
            let (Some(member), Some(path)) = (header.member(), header.path()) else {
                continue;
            };
            let member = member.to_string();
            let target = NativeRef {
                bus_name: root.bus_name.clone(),
                object_path: path.to_string(),
            };
            let body = message.body();
            let (kind, detail) = match body.deserialize::<(
                String,
                i32,
                i32,
                zbus::zvariant::OwnedValue,
                std::collections::HashMap<String, zbus::zvariant::OwnedValue>,
            )>() {
                Ok(fields) => (fields.0, fields.1),
                // Qt 5 ends the body with the application's root reference.
                Err(_) => match body.deserialize::<(
                    String,
                    i32,
                    i32,
                    zbus::zvariant::OwnedValue,
                    (String, zbus::zvariant::OwnedObjectPath),
                )>() {
                    Ok(fields) => (fields.0, fields.1),
                    Err(_) => {
                        match body.deserialize::<(String, i32, i32, zbus::zvariant::OwnedValue)>() {
                            Ok(fields) => (fields.0, fields.1),
                            Err(_) => continue,
                        }
                    }
                },
            };
            let at_ms = monotonic_ms();
            match (member.as_str(), kind.as_str()) {
                ("TextChanged", _) => {
                    if let Some(node) = self.describe(&target, &info) {
                        buffer
                            .lock()
                            .unwrap()
                            .push(json!({"kind": "text", "at_ms": at_ms, "node": node}));
                    }
                }
                ("StateChanged", "checked") => {
                    if let Some(node) = self.describe(&target, &info) {
                        buffer.lock().unwrap().push(
                            json!({"kind": "toggle", "checked": detail == 1, "at_ms": at_ms, "node": node}),
                        );
                    }
                }
                ("StateChanged", "focused") if detail == 1 => {
                    let node = self.describe(&target, &info);
                    let mut buffer = buffer.lock().unwrap();
                    buffer.focused = node.clone();
                    buffer.push(json!({"kind":"focus_boundary","at_ms":at_ms,"node":node}));
                }
                _ => {}
            }
        }
    }

    fn watch_input(
        self,
        root: NativeRef,
        info: Map<String, Value>,
        output: std::process::ChildStdout,
        buffer: Arc<Mutex<Watched>>,
    ) {
        use std::io::BufRead;
        for line in std::io::BufReader::new(output).lines() {
            let Ok(line) = line else { break };
            let Ok(value) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let at_ms = value["at_ms"].as_u64().unwrap_or_else(monotonic_ms);
            match value["event"].as_str() {
                Some("button") => {
                    let point = (
                        value["x"].as_i64().unwrap_or(0) as i32,
                        value["y"].as_i64().unwrap_or(0) as i32,
                    );
                    let node = self
                        .element_at(&root, point)
                        .and_then(|target| self.describe(&target, &info))
                        .unwrap_or(Value::Null);
                    let event = match value["button"].as_u64() {
                        Some(1) => json!({"kind": "click", "button": "left"}),
                        Some(2) => json!({"kind": "click", "button": "middle"}),
                        Some(3) => json!({"kind": "click", "button": "right"}),
                        Some(4) => json!({"kind": "wheel", "direction": "up"}),
                        Some(5) => json!({"kind": "wheel", "direction": "down"}),
                        Some(6) => json!({"kind": "wheel", "direction": "left"}),
                        Some(7) => json!({"kind": "wheel", "direction": "right"}),
                        _ => continue,
                    };
                    let mut event = event;
                    event["at_ms"] = json!(at_ms);
                    event["node"] = node;
                    buffer.lock().unwrap().push(event);
                }
                Some("key") => {
                    if let Some(keys) = chord(&value) {
                        let mut buffer = buffer.lock().unwrap();
                        let node = buffer.focused.clone().unwrap_or(Value::Null);
                        buffer.push(
                            json!({"kind": "key", "keys": keys, "at_ms": at_ms, "node": node}),
                        );
                    }
                }
                _ => {}
            }
        }
    }

    fn start_watch(
        &self,
        application: &Map<String, Value>,
        deadline: Instant,
    ) -> Result<String, AutomationError> {
        let (root, info) = self.resolve_application(application, deadline)?;
        let process_id = info
            .get("process_id")
            .and_then(Value::as_u64)
            .or_else(|| self.process_id(&root.bus_name).map(u64::from))
            .ok_or_else(|| {
                driver_error(
                    "DRIVER.ACTION_UNSUPPORTED",
                    "the application has no process id",
                )
            })?;
        let helper = self.input_helper("record-input", deadline)?;
        let mut command = Command::new(&helper);
        helper_environment(&mut command);
        command
            .args([
                "record-input".to_string(),
                "--expected-pid".into(),
                process_id.to_string(),
                "--deadline-monotonic-ns".into(),
                monotonic_deadline_ns(Instant::now() + WATCH_LIFETIME)?.to_string(),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut input = command.spawn().map_err(|error| {
            driver_error(
                "DRIVER.UNAVAILABLE",
                format!("cannot start the input watcher: {error}"),
            )
        })?;
        let output = input.stdout.take().expect("stdout is piped");
        let stop = Arc::new(AtomicBool::new(false));
        let buffer = Arc::new(Mutex::new(Watched::default()));
        // Each source gets its own connection, so a slow element read in one
        // never holds up the other or the provider's own requests.
        let signals = LinuxBackend::new()?;
        let pointer = LinuxBackend::new()?;
        {
            let (root, info, stop, buffer) =
                (root.clone(), info.clone(), stop.clone(), buffer.clone());
            std::thread::spawn(move || signals.watch_signals(root, info, stop, buffer));
        }
        {
            let buffer = buffer.clone();
            std::thread::spawn(move || pointer.watch_input(root, info, output, buffer));
        }
        let id = uuid::Uuid::new_v4().simple().to_string();
        self.recordings.lock().unwrap().insert(
            id.clone(),
            LinuxRecorder {
                stop,
                buffer,
                input,
            },
        );
        Ok(id)
    }

    fn collect_watch(&self, id: &str) -> Result<Value, AutomationError> {
        let recordings = self.recordings.lock().unwrap();
        let recorder = recordings
            .get(id)
            .ok_or_else(|| driver_error("DRIVER.NOT_FOUND", "no such recording"))?;
        let mut buffer = recorder.buffer.lock().unwrap();
        let mut events: Vec<Value> = buffer.events.drain(..).collect();
        events.sort_by_key(|event| event["at_ms"].as_u64().unwrap_or(0));
        let dropped = std::mem::take(&mut buffer.dropped);
        Ok(json!({"events": events, "dropped": dropped}))
    }

    fn stop_watch(&self, id: &str) -> Result<(), AutomationError> {
        let Some(mut recorder) = self.recordings.lock().unwrap().remove(id) else {
            return Err(driver_error("DRIVER.NOT_FOUND", "no such recording"));
        };
        recorder.stop.store(true, Ordering::SeqCst);
        // Closing stdin tells the helper to stop; it checks every 100 ms.
        drop(recorder.input.stdin.take());
        let until = Instant::now() + Duration::from_secs(2);
        while Instant::now() < until {
            if matches!(recorder.input.try_wait(), Ok(Some(_))) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = recorder.input.kill();
        let _ = recorder.input.wait();
        Ok(())
    }
}

#[cfg(test)]
mod capture_tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn numeric_password_role_overrides_qt_generic_text_role_name() {
        assert_eq!(
            canonical_role(atspi::Role::PasswordText, "text"),
            "password_text"
        );
        assert_eq!(
            canonical_role(atspi::Role::PasswordText, ""),
            "password_text"
        );
        assert_eq!(canonical_role(atspi::Role::Text, "text"), "text");
        assert_eq!(
            canonical_role(atspi::Role::Text, "password text"),
            "password_text"
        );
        let states = [State::Editable, State::Enabled, State::Sensitive]
            .into_iter()
            .collect();
        assert!(secret_editable(
            &canonical_role(atspi::Role::PasswordText, "text"),
            true,
            states
        ));
        assert!(!secret_editable(
            &canonical_role(atspi::Role::Text, "text"),
            true,
            states
        ));
    }

    #[test]
    fn secret_native_guard_requires_password_editability_and_enabled_state() {
        let states = [State::Editable, State::Enabled, State::Sensitive]
            .into_iter()
            .collect();
        assert!(secret_editable("password_text", true, states));
        assert!(!secret_editable("text", true, states));
        assert!(!secret_editable("password_text", false, states));
        assert!(!secret_editable(
            "password_text",
            true,
            [State::Enabled, State::Sensitive].into_iter().collect()
        ));
        assert!(!secret_editable(
            "password_text",
            true,
            [State::Editable, State::Sensitive].into_iter().collect()
        ));
    }

    #[test]
    fn helper_handshake_rejects_legacy_malformed_and_wrong_protocol_without_input() {
        for (status, body) in [
            (64, r#"{"ok":false,"code":"invalid_arguments"}"#),
            (
                0,
                r#"{"helper":"aad-linux-xtest","protocol":0,"features":[]}"#,
            ),
            (
                0,
                r#"{"helper":"another-helper","protocol":1,"features":[]}"#,
            ),
            (
                0,
                r#"{"helper":"aad-linux-xtest","protocol":1,"features":["drag","drag"]}"#,
            ),
            (
                0,
                r#"{"helper":"aad-linux-xtest","protocol":1,"features":["arbitrary text"]}"#,
            ),
            (0, "not json"),
        ] {
            let error = parse_helper_description(HelperOutput {
                status: ExitStatus::from_raw(status << 8),
                stdout: body.as_bytes().to_vec(),
                stderr: vec![],
            })
            .unwrap_err();
            assert_eq!(error.code, "DRIVER.HELPER_INCOMPATIBLE");
            assert_eq!(error.effect, "not_applied");
            assert_eq!(error.details["dispatch_started"], false);
        }
    }

    #[test]
    fn legacy_x11_helper_does_not_offer_anchored_keyboard() {
        let support = InputSupport {
            path: PathBuf::new(),
            features: ["type-text", "type-text-keys", "focus-info", "window-focus"]
                .into_iter()
                .map(str::to_string)
                .collect(),
        };
        for feature in ["type-text", "type-text-keys"] {
            assert!(!support.has_anchored_keyboard(feature));
            let error = support.require_anchored_keyboard(feature).unwrap_err();
            assert_eq!(error.code, "DRIVER.HELPER_INCOMPATIBLE");
            assert_eq!(error.details["required_feature"], ANCHORED_KEYBOARD);
        }
    }

    #[test]
    fn only_typing_requires_a_helper_that_waits_for_key_processing() {
        let mut support = InputSupport {
            path: PathBuf::new(),
            features: [
                "type-text",
                "type-text-keys",
                "key-chord",
                "paste",
                ANCHORED_KEYBOARD,
            ]
            .into_iter()
            .chain(KEYBOARD_ROUTE_FEATURES)
            .map(str::to_string)
            .collect(),
        };
        for feature in ["paste", "key-chord"] {
            assert!(support.has_anchored_keyboard(feature));
            assert!(support.require_anchored_keyboard(feature).is_ok());
        }
        for feature in ["type-text", "type-text-keys"] {
            assert!(!support.has_anchored_keyboard(feature));
            let error = support.require_anchored_keyboard(feature).unwrap_err();
            assert_eq!(error.code, "DRIVER.HELPER_INCOMPATIBLE");
            assert_eq!(error.details["required_feature"], TEXT_EVENT_BARRIER);
        }
        support.features.insert(TEXT_EVENT_BARRIER.into());
        for feature in ["type-text", "type-text-keys"] {
            assert!(support.has_anchored_keyboard(feature));
            assert!(support.require_anchored_keyboard(feature).is_ok());
        }
    }

    #[test]
    fn capability_probe_executes_only_describe_and_never_requires_a_display() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("aad-helper-probe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let helper = dir.join("helper");
        // The fake helper rejects any command other than describe. This exercises
        // the real subprocess boundary without touching an X server or user input.
        std::fs::write(&helper, concat!(
            "#!/bin/sh\n",
            "test \"$#\" = 1 && test \"$1\" = describe || exit 91\n",
            "printf '%s\\n' '{\"helper\":\"aad-linux-xtest\",\"protocol\":1,\"features\":[\"pointer-gesture\"]}'\n",
        )).unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let result = probe_input_helper(&helper, Instant::now() + Duration::from_secs(2));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            result.unwrap(),
            BTreeSet::from(["pointer-gesture".to_string()])
        );
    }

    #[test]
    fn helper_features_are_individually_required_and_unknown_future_features_are_safe() {
        let features = parse_helper_description(HelperOutput {
            status: ExitStatus::from_raw(0),
            stdout: br#"{"helper":"aad-linux-xtest","protocol":1,"features":["pointer-gesture","future-read-only"]}"#.to_vec(),
            stderr: vec![],
        }).unwrap();
        let support = InputSupport {
            path: "/unused".into(),
            features,
        };
        assert!(support.require("pointer-gesture").is_ok());
        let error = support.require("pointer-modifiers").unwrap_err();
        assert_eq!(error.code, "DRIVER.HELPER_INCOMPATIBLE");
        assert_eq!(error.details["required_feature"], "pointer-modifiers");
        let error = support.require("bounded-hold").unwrap_err();
        assert_eq!(error.code, "DRIVER.HELPER_INCOMPATIBLE");
        assert_eq!(error.details["required_feature"], "bounded-hold");
        assert!(!support.has("focus-info"));
        assert!(!support.has("window-focus"));
    }

    #[test]
    fn old_helper_supports_plain_pointer_input_without_proving_keyboard_dispatch() {
        let features = parse_helper_description(HelperOutput {
            status: ExitStatus::from_raw(0),
            stdout: br#"{"helper":"aad-linux-xtest","protocol":1,"features":["pointer-gesture","type-text","key-chord","paste","focus-info","window-focus"]}"#.to_vec(),
            stderr: vec![],
        }).unwrap();
        let mut support = InputSupport {
            path: "/unused".into(),
            features,
        };
        assert!(support.require("pointer-gesture").is_ok());
        assert!(!support.has_keyboard_route());
        let error = support.require_keyboard_route().unwrap_err();
        assert_eq!(error.code, "DRIVER.HELPER_INCOMPATIBLE");
        assert_eq!(error.details["required_feature"], "atomic-key-dispatch");
        support.features.insert("atomic-key-dispatch".into());
        let error = support.require_keyboard_route().unwrap_err();
        assert_eq!(error.code, "DRIVER.HELPER_INCOMPATIBLE");
        assert_eq!(error.details["required_feature"], GEOMETRY_FEATURE);
        support.features.insert(GEOMETRY_FEATURE.into());
        assert!(support.has_keyboard_route());
        assert!(support.require_keyboard_route().is_ok());
    }

    #[test]
    fn partial_helpers_advertise_only_drag_modes_they_can_dispatch() {
        let mut support = InputSupport {
            path: "/unused".into(),
            features: ["cooperative-cancel", "window-focus", GEOMETRY_FEATURE]
                .map(str::to_owned)
                .into(),
        };
        assert!(!support.has_drag());

        support.features.insert("drag".into());
        support.features.insert("anchored-drag-path".into());
        assert!(support.has_drag());
        assert!(DragKind::Path.require(&support).is_ok());
        assert_eq!(
            DragKind::Straight.require(&support).unwrap_err().details["required_feature"],
            "anchored-straight-drag"
        );
        assert!(!DragKind::Between.available(&support));

        support.features.remove("drag");
        support.features.remove("anchored-drag-path");
        support.features.insert("anchored-drag-between".into());
        assert!(support.has_drag());
        assert!(DragKind::Between.require(&support).is_ok());
        assert!(!DragKind::Path.available(&support));
        assert!(!DragKind::Straight.available(&support));

        support.features.remove("cooperative-cancel");
        assert!(!support.has_drag());
        assert_eq!(
            DragKind::Between.require(&support).unwrap_err().details["required_feature"],
            "cooperative-cancel"
        );
    }

    #[test]
    fn cancellation_waits_for_helper_cleanup_and_preserves_dispatch_evidence() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("aad-helper-cancel-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let helper = dir.join("helper");
        std::fs::write(
            &helper,
            concat!(
                "#!/bin/sh\n",
                "cleanup() { touch cleaned; printf '%s\\n' '{\"event\":\"input_progress\",\"unit\":\"chord\",\"delivered\":1,\"total\":1,\"proven_window\":42,\"released\":true}'; exit 0; }\n",
                "trap cleanup TERM\n",
                "printf '%s\\n' '{\"event\":\"dispatch_started\"}'\n",
                "touch ready\n",
                "while :; do sleep 0.01; done\n",
            ),
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let token = super::super::CancellationToken::new();
        let worker_token = token.clone();
        let ready = dir.join("ready");
        let canceller = std::thread::spawn(move || {
            let until = Instant::now() + Duration::from_secs(3);
            while !ready.exists() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            worker_token.cancel();
        });
        let error = run_helper_cancellable(
            &helper,
            &[],
            None,
            Instant::now() + Duration::from_secs(5),
            4096,
            4096,
            Some(&token),
        )
        .err()
        .expect("helper must observe cancellation");
        canceller.join().unwrap();
        assert_eq!(error.code, "DRIVER.CANCELLED");
        assert_eq!(error.effect, "unknown");
        assert_eq!(error.details["dispatch_started"], true);
        assert_eq!(error.details["helper_exited_before_kill"], true);
        assert_eq!(error.details["input_progress"]["delivered"], 1);
        assert_eq!(error.details["input_progress"]["released"], true);
        assert!(dir.join("cleaned").exists());
        let timeout = run_helper_cancellable(
            &helper,
            &[],
            None,
            Instant::now() + Duration::from_secs(1),
            4096,
            4096,
            None,
        )
        .err()
        .expect("helper must observe the deadline");
        assert_eq!(timeout.code, "DRIVER.TIMEOUT");
        assert_eq!(timeout.effect, "unknown");
        assert_eq!(
            timeout.details["input_progress"],
            error.details["input_progress"]
        );
        std::fs::remove_file(dir.join("ready")).unwrap();
        let error = run_helper_cancellable(
            &helper,
            &[],
            None,
            Instant::now() + Duration::from_secs(5),
            4096,
            4096,
            Some(&token),
        )
        .err()
        .expect("cancelled invocation must not start helper");
        assert_eq!(error.effect, "not_applied");
        assert!(!dir.join("ready").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cancellation_interrupts_a_large_payload_when_the_helper_never_reads_stdin() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("aad-helper-pipe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let helper = dir.join("helper");
        std::fs::write(
            &helper,
            concat!(
                "#!/bin/sh\n",
                "trap 'touch cleaned; exit 0' TERM\n",
                "touch ready\n",
                "while :; do sleep 0.01; done\n",
            ),
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let token = super::super::CancellationToken::new();
        let worker_token = token.clone();
        let ready = dir.join("ready");
        let canceller = std::thread::spawn(move || {
            let until = Instant::now() + Duration::from_secs(3);
            while !ready.exists() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            // Give the writer time to fill the bounded kernel pipe first.
            std::thread::sleep(Duration::from_millis(50));
            worker_token.cancel();
        });
        let started = Instant::now();
        let error = run_helper_cancellable(
            &helper,
            &[],
            Some(&vec![b'a'; 4 * 1024 * 1024]),
            Instant::now() + Duration::from_secs(5),
            4096,
            4096,
            Some(&token),
        )
        .err()
        .expect("blocked input must cancel");
        canceller.join().unwrap();
        assert_eq!(error.code, "DRIVER.CANCELLED");
        assert_eq!(error.effect, "not_applied");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(dir.join("cleaned").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn forced_helper_termination_cannot_prove_non_dispatch_from_missing_output() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("aad-helper-forced-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let helper = dir.join("helper");
        std::fs::write(
            &helper,
            "#!/bin/sh\ntrap '' TERM\ntouch ready\nwhile :; do sleep 0.01; done\n",
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let token = super::super::CancellationToken::new();
        let worker_token = token.clone();
        let ready = dir.join("ready");
        let canceller = std::thread::spawn(move || {
            let until = Instant::now() + Duration::from_secs(3);
            while !ready.exists() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            worker_token.cancel();
        });
        let error = run_helper_cancellable(
            &helper,
            &[],
            Some(&vec![b'a'; 4 * 1024 * 1024]),
            Instant::now() + Duration::from_secs(5),
            4096,
            4096,
            Some(&token),
        )
        .err()
        .expect("uncooperative helper must stop");
        canceller.join().unwrap();
        assert_eq!(error.code, "DRIVER.CANCELLED");
        assert_eq!(error.effect, "unknown");
        assert_eq!(error.details["dispatch_started"], false);
        assert_eq!(error.details["helper_exited_before_kill"], false);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn nonblocking_helper_input_delivers_the_whole_frame_then_eof() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("aad-helper-frame-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let helper = dir.join("helper");
        std::fs::write(
            &helper,
            "#!/bin/sh\ncat > received\nprintf '%s\\n' '{\"ok\":true}'\n",
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let payload = "synthetic-中文-frame".repeat(16_384).into_bytes();
        let output = run_helper_cancellable(
            &helper,
            &[],
            Some(&payload),
            Instant::now() + Duration::from_secs(5),
            4096,
            4096,
            Some(&super::super::CancellationToken::new()),
        )
        .unwrap_or_else(|error| panic!("helper delivery failed: {}", error.code));
        assert!(output.status.success());
        assert_eq!(std::fs::read(dir.join("received")).unwrap(), payload);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn helper_refusals_preserve_proven_non_dispatch_and_specific_cause() {
        let error = parse_input_helper(HelperOutput {
            status: ExitStatus::from_raw(73 << 8),
            stdout: b"{\"ok\":false,\"code\":\"target_point_mismatch\",\"dispatch_started\":false}\n".to_vec(),
            stderr: vec![],
        }, "pointer_dispatch", 1, 42).unwrap_err();
        assert_eq!(error.code, "DRIVER.POINT_NOT_PROVEN");
        assert_eq!(error.effect, "not_applied");
        assert_eq!(error.details["helper_code"], "target_point_mismatch");
        assert_eq!(error.details["dispatch_started"], false);
    }

    #[test]
    fn paste_refusals_explain_why_the_clipboard_could_not_be_preserved() {
        for (helper_code, exit, reason) in [
            (
                "clipboard_unreadable",
                69,
                "original clipboard contents could not be saved",
            ),
            ("clipboard_owner_changed", 73, "clipboard ownership changed"),
            (
                "clipboard_timestamp_unavailable",
                69,
                "X server did not provide a clipboard timestamp",
            ),
            ("clipboard_busy", 73, "clipboard could not be preserved"),
        ] {
            let stdout = json!({"ok": false, "code": helper_code, "dispatch_started": false,
                                "restored": "untouched"});
            let error = parse_input_helper(
                HelperOutput {
                    status: ExitStatus::from_raw(exit << 8),
                    stdout: stdout.to_string().into_bytes(),
                    stderr: vec![],
                },
                "keyboard_dispatch",
                4,
                42,
            )
            .unwrap_err();
            assert_eq!(error.code, "DRIVER.CLIPBOARD_BUSY");
            assert_eq!(error.effect, "not_applied");
            assert_eq!(error.details["helper_code"], helper_code);
            assert_eq!(error.details["dispatch_started"], false);
            assert_eq!(error.details["clipboard_restored"], "untouched");
            assert!(error.message.contains(reason), "{}", error.message);
            assert!(
                error.message.contains("nothing was pasted"),
                "{}",
                error.message
            );
        }

        let obsolete = with_helper_receipt(
            driver_error("DRIVER.CLIPBOARD_BUSY", "clipboard refused"),
            br#"{"ok":false,"restored":"none"}"#,
        );
        assert!(obsolete.details.get("clipboard_restored").is_none());
    }

    #[test]
    fn keyboard_mapping_receipt_requires_evidence_separate_from_released_keys() {
        let borrowed = json!({"event":"keyboard_mapping", "state":"borrowed"});
        let dispatch = format!("{}\n{}", borrowed, json!({"event":"dispatch_started"}));
        let progress = json!({"event":"input_progress","unit":"codepoint","total":2,
            "delivered":1,"proven_window":42,"released":true,"text":"private","keycode":42});
        let output = |status, stdout: String| HelperOutput {
            status: ExitStatus::from_raw(status),
            stdout: stdout.into_bytes(),
            stderr: vec![],
        };
        let expected = |state| json!({"modified":true,"restore":state,"scope":"x11_core_keyboard"});
        let before_input = parse_input_helper(
            output(libc::SIGKILL, format!("{borrowed}\n")),
            "keyboard_dispatch",
            2,
            42,
        )
        .unwrap_err();
        assert_eq!(before_input.details["dispatch_started"], false);
        assert_eq!(
            before_input.details["keyboard_mapping"],
            expected("unknown")
        );
        let killed = parse_input_helper(
            output(libc::SIGKILL, format!("{dispatch}\n")),
            "keyboard_dispatch",
            2,
            42,
        )
        .unwrap_err();
        assert_eq!(killed.code, "DRIVER.UNKNOWN_EFFECT");
        assert_eq!(killed.details["keyboard_mapping"], expected("unknown"));
        assert!(!killed.details.contains_key("input_progress"));

        for state in ["restored", "failed", "conflict", "unknown", "private"] {
            let mut frame = progress.clone();
            frame["keyboard_mapping"] = json!(state);
            let error = with_helper_receipt(
                driver_error("DRIVER.CANCELLED", "cancelled"),
                format!("{dispatch}\n{frame}\n").as_bytes(),
            );
            let safe = if state == "private" { "unknown" } else { state };
            assert_eq!(error.details["keyboard_mapping"], expected(safe));
            assert_eq!(error.details["input_progress"]["released"], true);
            assert!(!error.to_json().to_string().contains("private"));
            assert!(!error.to_json().to_string().contains("keycode"));
            assert!(!helper_input_receipt(frame.to_string().as_bytes())
                .contains_key("keyboard_mapping"));
            let repeated = format!("{borrowed}\n{borrowed}\n{frame}\n");
            let incomplete = format!("{borrowed}\n{frame}");
            assert_eq!(
                helper_input_receipt(incomplete.as_bytes())["keyboard_mapping"],
                expected("unknown")
            );
            assert_eq!(
                helper_input_receipt(repeated.as_bytes())["keyboard_mapping"],
                expected("unknown")
            );
        }
        let legacy = with_helper_receipt(
            driver_error("DRIVER.TIMEOUT", "timeout"),
            format!("{progress}\n").as_bytes(),
        );
        assert!(!legacy.details.contains_key("keyboard_mapping"));
        let interrupted = with_helper_receipt(
            driver_error("DRIVER.TIMEOUT", "timeout"),
            format!("{dispatch}\n{progress}\n").as_bytes(),
        );
        assert_eq!(interrupted.details["keyboard_mapping"], expected("unknown"));
    }

    #[test]
    fn helper_progress_preserves_partial_effect_and_excludes_payloads() {
        let success = parse_input_helper(HelperOutput {
            status: ExitStatus::from_raw(0),
            stdout: br#"{"event":"input_progress","unit":"codepoint","delivered":2,"total":2,"proven_window":42,"released":true,"text":"private"}
{"ok":true,"dispatch_started":true,"events":4}"#.to_vec(),
            stderr: vec![],
        }, "keyboard_dispatch", 2, 42).unwrap();
        assert_eq!(
            success["input_progress"],
            json!({"unit":"codepoint", "delivered":2,
            "total":2, "proven_window":42, "released":true})
        );

        for (dispatched, exit, code, effect, delivered) in [
            (false, 73, "DRIVER.FOCUS_LOST", "not_applied", 0),
            (true, 70, "DRIVER.UNKNOWN_EFFECT", "unknown", 1),
        ] {
            let stdout = format!(
                "{}\n{}\n",
                json!({"event":"input_progress", "unit":"codepoint", "delivered":delivered,
                    "total":2, "proven_window":42, "released":true}),
                json!({"ok":false, "code":"focus_owner_changed", "dispatch_started":dispatched}),
            );
            let error = parse_input_helper(
                HelperOutput {
                    status: ExitStatus::from_raw(exit << 8),
                    stdout: stdout.into_bytes(),
                    stderr: vec![],
                },
                "keyboard_dispatch",
                2,
                42,
            )
            .unwrap_err();
            assert_eq!(error.code, code);
            assert_eq!(error.effect, effect);
            assert_eq!(error.details["input_progress"]["delivered"], delivered);
            let redacted = super::super::redact_secret_error(error);
            assert_eq!(
                redacted.details,
                Map::from_iter([("redacted".into(), json!(true))])
            );
        }
    }

    #[test]
    fn scroll_receipts_bound_partial_detents_and_dispatch_times() {
        let progress = json!({"event":"input_progress","unit":"wheel_detent","total":3,
            "delivered":1,"attempted":1,"proven_window":42,"released":true,"pointer_moved":true,
            "dispatch_ms":[9],"check_ms":[8],"point":{"x":10,"y":20}});
        let safe = parse_helper_progress(&progress).unwrap();
        assert!(safe.get("point").is_none());
        assert!(safe.get("barrier_wait_ms").is_none());
        let mut measured = progress.clone();
        measured["barrier_wait_ms"] = json!([120]);
        assert_eq!(
            parse_helper_progress(&measured).unwrap()["barrier_wait_ms"],
            json!([120])
        );
        for (field, value) in [
            ("total", json!(31)),
            ("attempted", json!(3)),
            ("pointer_moved", json!(false)),
            ("dispatch_ms", json!([7001])),
            ("check_ms", json!([])),
            ("dispatch_ms", json!([1, 2])),
            ("barrier_wait_ms", json!([])),
            ("barrier_wait_ms", json!([7001])),
        ] {
            let mut bad = progress.clone();
            bad[field] = value;
            assert!(parse_helper_progress(&bad).is_none(), "{bad}");
        }
        for (moved, delivered, exit) in [(false, 0, 73), (true, 0, 70), (true, 1, 70)] {
            let mut frame = progress.clone();
            frame["pointer_moved"] = json!(moved);
            frame["delivered"] = json!(delivered);
            frame["attempted"] = json!(delivered);
            frame["dispatch_ms"] = if delivered == 0 {
                json!([])
            } else {
                json!([9])
            };
            let stdout = format!(
                "{frame}\n{}\n",
                json!({"ok":false,"code":"target_point_mismatch","dispatch_started":moved})
            );
            let error = parse_input_helper(
                HelperOutput {
                    status: ExitStatus::from_raw(exit << 8),
                    stdout: stdout.into_bytes(),
                    stderr: vec![],
                },
                "timed_scroll",
                3,
                42,
            )
            .unwrap_err();
            assert_eq!(error.effect, if moved { "unknown" } else { "not_applied" });
            assert_eq!(error.details["input_progress"]["delivered"], delivered);
            assert_eq!(error.details["input_progress"]["pointer_moved"], moved);
        }
    }

    #[test]
    fn paste_diagnostics_keep_counts_and_flags_without_payloads() {
        let result = parse_input_helper(HelperOutput {
            status: ExitStatus::from_raw(0),
            stdout: b"{\"ok\":true,\"dispatch_started\":true,\"events\":4,\"consumed\":false,\"paste_diagnostics\":{\"selection_requests\":3,\"target_window_found\":true,\"text_requests\":\"secret\",\"clipboard_text\":\"secret\"}}\n".to_vec(),
            stderr: vec![],
        }, "keyboard_dispatch", 4, 42).unwrap();
        assert_eq!(
            result["paste_diagnostics"],
            json!({"selection_requests": 3, "target_window_found": true})
        );
    }

    #[test]
    fn checkbox_requires_the_verified_application_and_its_own_bus() {
        let app = |toolkit: &str, version: &str| {
            Map::from_iter([
                ("bus_name".into(), json!(":1.3")),
                ("toolkit_name".into(), json!(toolkit)),
                ("toolkit_version".into(), json!(version)),
            ])
        };
        let empty = std::collections::HashMap::new();
        let gtk = std::collections::HashMap::from([("toolkit".into(), "gtk".into())]);
        let qt5 = app("Qt", "5.15");
        assert_eq!(checkbox_verb(&qt5, ":1.3", Some(&empty)), Some("Toggle"));
        assert_eq!(checkbox_verb(&qt5, ":1.4", Some(&empty)), None);
        assert_eq!(checkbox_verb(&qt5, ":1.3", None), None);
        assert_eq!(checkbox_verb(&qt5, ":1.3", Some(&gtk)), None);
        assert_eq!(checkbox_verb(&app("Qt", "6.1"), ":1.3", Some(&empty)), None);
        assert_eq!(
            checkbox_verb(&app("gtk", "3.24"), ":1.3", Some(&gtk)),
            Some("click")
        );
        assert_eq!(checkbox_verb(&app("gtk", "4.8"), ":1.3", Some(&gtk)), None);
    }

    #[test]
    fn pointer_state_requires_visibility_but_not_keyboard_focusability() {
        let states = [
            State::Enabled,
            State::Visible,
            State::Showing,
            State::Sensitive,
        ]
        .into_iter()
        .collect::<atspi::StateSet>();
        assert!(!states.contains(State::Focusable));
        assert!(visible_and_enabled(Some(states)));
        assert!(!visible_and_enabled(None));
        assert!(!visible_and_enabled(Some(
            [
                State::Enabled,
                State::Showing,
                State::Sensitive,
                State::Focusable
            ]
            .into_iter()
            .collect()
        )));
    }

    #[test]
    fn gtk4_semantic_states_cover_verified_x11_and_wayland_releases_only() {
        let set = |states: &[State]| Some(states.iter().copied().collect::<atspi::StateSet>());
        // GTK 4.8.3 on X11 and Wayland: Sensitive+Visible, no Enabled/Showing.
        let gtk48 = set(&[State::Sensitive, State::Visible, State::Focusable]);
        assert!(gtk4_semantic_states(Some("GTK"), "4.8.3", false, gtk48));
        assert!(gtk4_semantic_states(Some("GTK"), "4.8", false, gtk48));
        assert!(gtk4_semantic_states(Some("GTK"), "4.8.3", true, gtk48));
        // X11 mappings of other releases are unverified; Wayland keeps 4.x.
        for version in ["4.10.1", "4.80.0", "4.", "", "5.0.0"] {
            assert!(!gtk4_semantic_states(Some("GTK"), version, false, gtk48));
        }
        assert!(gtk4_semantic_states(Some("GTK"), "4.10.1", true, gtk48));
        // A disabled widget drops Sensitive; hidden ones drop Visible.
        let disabled = set(&[State::Visible, State::Focusable]);
        let hidden = set(&[State::Sensitive]);
        for wayland in [false, true] {
            assert!(!gtk4_semantic_states(
                Some("GTK"),
                "4.8.3",
                wayland,
                disabled
            ));
            assert!(!gtk4_semantic_states(Some("GTK"), "4.8.3", wayland, hidden));
            assert!(!gtk4_semantic_states(Some("GTK"), "4.8.3", wayland, None));
            // GTK 3 reports toolkit "gtk" and keeps its Enabled-based rule.
            assert!(!gtk4_semantic_states(Some("gtk"), "4.8.3", wayland, gtk48));
            assert!(!gtk4_semantic_states(Some("Qt"), "4.8.3", wayland, gtk48));
        }
    }

    #[test]
    fn gtk3_readonly_filter_only_matches_confirmed_multiline_text() {
        let set = |states: &[State]| Some(states.iter().copied().collect::<atspi::StateSet>());
        let readonly = set(&[State::MultiLine, State::Enabled, State::Sensitive]);
        assert!(gtk3_readonly_multiline(atspi::Role::Text, readonly));
        assert!(gtk3_readonly_multiline(
            atspi::Role::Text,
            set(&[State::Editable, State::MultiLine, State::ReadOnly])
        ));
        assert!(!gtk3_readonly_multiline(
            atspi::Role::Text,
            set(&[State::Editable, State::MultiLine])
        ));
        assert!(!gtk3_readonly_multiline(
            atspi::Role::Text,
            set(&[State::SingleLine])
        ));
        assert!(!gtk3_readonly_multiline(atspi::Role::Text, None));
        assert!(!gtk3_readonly_multiline(atspi::Role::Entry, readonly));
        assert!(!gtk3_readonly_multiline(
            atspi::Role::PasswordText,
            readonly
        ));
    }

    #[test]
    fn gtk4_editor_requires_an_editable_multiline_text_role() {
        let set = |states: &[State]| Some(states.iter().copied().collect::<atspi::StateSet>());
        let editor = set(&[State::Editable, State::MultiLine, State::Sensitive]);
        assert!(editable_multiline_text(atspi::Role::Text, editor));
        // A masked GtkEntry is a single-line Text node indistinguishable from
        // a plain one; GtkPasswordEntry has its own protected role.
        let single = set(&[State::Editable, State::Sensitive, State::Visible]);
        assert!(!editable_multiline_text(atspi::Role::Text, single));
        assert!(!editable_multiline_text(atspi::Role::PasswordText, editor));
        assert!(!editable_multiline_text(atspi::Role::Entry, editor));
        let read_only = set(&[State::Editable, State::MultiLine, State::ReadOnly]);
        assert!(!editable_multiline_text(atspi::Role::Text, read_only));
        let not_editable = set(&[State::MultiLine, State::Sensitive]);
        assert!(!editable_multiline_text(atspi::Role::Text, not_editable));
        assert!(!editable_multiline_text(atspi::Role::Text, None));
    }

    #[test]
    fn text_completeness_obeys_the_toolkits_offset_units() {
        assert!(complete_text(Some("gtk"), 0, ""));
        assert!(complete_text(Some("gtk"), 2, "a😀"));
        assert!(complete_text(Some("Qt"), 3, "a😀"));
        assert!(!complete_text(Some("Qt"), 3, "a"));
        assert!(!complete_text(Some("gtk"), -1, ""));
        assert!(!complete_text(None, 0, ""));
        let prefix = "😀".repeat(MAX_FIELD_CHARS / 2);
        assert!(complete_text(Some("Qt"), MAX_FIELD_CHARS as i32, &prefix));
        assert!(!complete_text(
            Some("Qt"),
            MAX_FIELD_CHARS as i32 + 1,
            &prefix
        ));
    }

    #[test]
    fn gtk48_single_line_entries_never_qualify_for_semantic_set_text() {
        // GTK 4.8.3 (private Xvfb): a plain GtkEntry and a set_visibility(false)
        // GtkEntry both report Text with these states, the same interfaces and
        // the same "activate" action; only GtkPasswordEntry reports PasswordText.
        let entry = [
            State::Editable,
            State::Focusable,
            State::Sensitive,
            State::Visible,
        ]
        .into_iter()
        .collect::<atspi::StateSet>();
        for wayland in [false, true] {
            assert!(gtk4_semantic_states(
                Some("GTK"),
                "4.8.3",
                wayland,
                Some(entry)
            ));
            for role in [atspi::Role::Text, atspi::Role::PasswordText] {
                assert!(!editable_multiline_text(role, Some(entry)));
            }
        }
        assert_eq!(
            canonical_role(atspi::Role::PasswordText, "password text"),
            "password_text"
        );
    }

    #[test]
    fn null_children_do_not_become_unavailable_nodes_or_count_mismatches() {
        let native = |path: &str| NativeRef {
            bus_name: ":1.42".into(),
            object_path: path.into(),
        };
        let children = ChildReferences::new(vec![
            native("/org/a11y/atspi/null"),
            native("/org/a11y/atspi/accessible/null"),
            native("/org/a11y/atspi/accessible/42"),
            native("/org/a11y/atspi/accessible/nullish"),
        ]);
        assert_eq!(children.returned_count, 4);
        assert_eq!(children.items.len(), 2);
        assert_eq!(
            children.items[0].object_path,
            "/org/a11y/atspi/accessible/42"
        );
        assert_eq!(
            children.items[1].object_path,
            "/org/a11y/atspi/accessible/nullish"
        );
    }

    struct IndexedSource {
        counts: std::cell::RefCell<Vec<i32>>,
        children: Vec<Result<&'static str, &'static str>>,
        reads: std::cell::Cell<usize>,
        cancel_after: Option<usize>,
    }

    impl IndexedSource {
        fn new(counts: &[i32], children: &[Result<&'static str, &'static str>]) -> Self {
            Self {
                counts: std::cell::RefCell::new(counts.to_vec()),
                children: children.to_vec(),
                reads: std::cell::Cell::new(0),
                cancel_after: None,
            }
        }
    }

    impl ChildIndexSource for IndexedSource {
        fn checkpoint(&self) -> Result<(), AutomationError> {
            match self.cancel_after {
                Some(limit) if self.reads.get() >= limit => {
                    Err(driver_error("DRIVER.CANCELLED", "cancelled"))
                }
                _ => Ok(()),
            }
        }
        fn child_count(&self) -> Result<i32, AutomationError> {
            let mut counts = self.counts.borrow_mut();
            if counts.is_empty() {
                return Err(driver_error("DRIVER.ACTION_FAILED", "gone"));
            }
            Ok(counts.remove(0))
        }
        fn child_at(&self, index: i32) -> Result<NativeRef, AutomationError> {
            self.reads.set(self.reads.get() + 1);
            match self.children[index as usize] {
                Ok(path) => Ok(NativeRef {
                    bus_name: ":1.77".into(),
                    object_path: path.into(),
                }),
                Err(code) => Err(driver_error(code, "no child")),
            }
        }
    }

    fn paths(indexed: &IndexedChildren) -> Vec<&str> {
        indexed
            .children
            .items
            .iter()
            .map(|child| child.object_path.as_str())
            .collect()
    }

    /// atspi_role_get_name for roles 0..=129, libatspi 2.46 (at-spi2-core).
    const LIBATSPI_ROLE_NAMES: [&str; 130] = [
        "invalid",
        "accelerator label",
        "alert",
        "animation",
        "arrow",
        "calendar",
        "canvas",
        "check box",
        "check menu item",
        "color chooser",
        "column header",
        "combo box",
        "date editor",
        "desktop icon",
        "desktop frame",
        "dial",
        "dialog",
        "directory pane",
        "drawing area",
        "file chooser",
        "filler",
        "focus traversable",
        "font chooser",
        "frame",
        "glass pane",
        "html container",
        "icon",
        "image",
        "internal frame",
        "label",
        "layered pane",
        "list",
        "list item",
        "menu",
        "menu bar",
        "menu item",
        "option pane",
        "page tab",
        "page tab list",
        "panel",
        "password text",
        "popup menu",
        "progress bar",
        "push button",
        "radio button",
        "radio menu item",
        "root pane",
        "row header",
        "scroll bar",
        "scroll pane",
        "separator",
        "slider",
        "spin button",
        "split pane",
        "status bar",
        "table",
        "table cell",
        "table column header",
        "table row header",
        "tearoff menu item",
        "terminal",
        "text",
        "toggle button",
        "tool bar",
        "tool tip",
        "tree",
        "tree table",
        "unknown",
        "viewport",
        "window",
        "extended",
        "header",
        "footer",
        "paragraph",
        "ruler",
        "application",
        "autocomplete",
        "editbar",
        "embedded",
        "entry",
        "chart",
        "caption",
        "document frame",
        "heading",
        "page",
        "section",
        "redundant object",
        "form",
        "link",
        "input method window",
        "table row",
        "tree item",
        "document spreadsheet",
        "document presentation",
        "document text",
        "document web",
        "document email",
        "comment",
        "list box",
        "grouping",
        "image map",
        "notification",
        "info bar",
        "level bar",
        "title bar",
        "block quote",
        "audio",
        "video",
        "definition",
        "article",
        "landmark",
        "log",
        "marquee",
        "math",
        "rating",
        "timer",
        "static",
        "math fraction",
        "math root",
        "subscript",
        "superscript",
        "description list",
        "description term",
        "description value",
        "footnote",
        "content deletion",
        "content insertion",
        "mark",
        "suggestion",
        "push button menu",
    ];

    #[test]
    fn webkit_roles_are_named_as_libatspi_names_them() {
        // WebKitGTK nodes are named from the numeric role; the names must stay
        // the ones GetRoleName gives every other toolkit, so one locator role
        // (push_button, column_header, ...) matches across a snapshot.
        for (number, libatspi) in LIBATSPI_ROLE_NAMES.iter().enumerate() {
            let role = atspi::Role::try_from(number as u32).unwrap();
            assert_eq!(
                canonical_role(role, atspi_role_name(role)),
                canonical_role(role, libatspi),
                "role {number}"
            );
        }
        assert_eq!(
            canonical_role(atspi::Role::Button, atspi_role_name(atspi::Role::Button)),
            "push_button"
        );
        assert_eq!(
            canonical_role(
                atspi::Role::ColumnHeader,
                atspi_role_name(atspi::Role::ColumnHeader)
            ),
            "column_header"
        );
    }

    #[test]
    fn the_depth_limit_hides_real_or_unlisted_children_but_not_null_slots() {
        let native = |path: &str| NativeRef {
            bus_name: ":1.42".into(),
            object_path: path.into(),
        };
        // A Qt separator: ChildCount=1 and GetChildren lists only the null object.
        let null_only = ChildReferences::new(vec![native("/org/a11y/atspi/null")]);
        assert!(!null_only.has_children_beyond(1));
        assert!(!ChildReferences::new(Vec::new()).has_children_beyond(0));
        // An occupied WebKitGTK socket: ChildCount=1 and GetChildren is empty.
        assert!(ChildReferences::new(Vec::new()).has_children_beyond(1));
        // A null slot plus a missing reference still hides one child.
        assert!(null_only.has_children_beyond(2));
        let real = ChildReferences::new(vec![
            native("/org/a11y/atspi/null"),
            native("/org/a11y/atspi/accessible/7"),
        ]);
        assert!(real.has_children_beyond(2));
    }

    #[test]
    fn embedded_socket_children_are_read_by_index_when_the_count_holds() {
        let source = IndexedSource::new(&[1], &[Ok("/org/a11y/webkit/accessible/1")]);
        let indexed = children_by_index(&source, 1, 100, 100, "n2").unwrap();
        assert_eq!(paths(&indexed), ["/org/a11y/webkit/accessible/1"]);
        assert_eq!(indexed.children.items[0].bus_name, ":1.77");
        assert_eq!(indexed.children.returned_count, 1);
        assert_eq!(indexed.issue, None);
    }

    #[test]
    fn indexed_children_keep_null_slots_in_the_returned_count() {
        let source = IndexedSource::new(
            &[2],
            &[
                Ok("/org/a11y/atspi/null"),
                Ok("/org/a11y/atspi/accessible/5"),
            ],
        );
        let indexed = children_by_index(&source, 2, 100, 100, "n0").unwrap();
        assert_eq!(paths(&indexed), ["/org/a11y/atspi/accessible/5"]);
        assert_eq!(indexed.children.returned_count, 2);
        assert_eq!(indexed.issue, None);
    }

    #[test]
    fn a_count_that_changes_while_reading_by_index_stays_incomplete() {
        let source = IndexedSource::new(&[2], &[Ok("/a"), Ok("/b"), Ok("/c")]);
        let indexed = children_by_index(&source, 3, 100, 100, "n4").unwrap();
        assert_eq!(paths(&indexed), ["/a", "/b", "/c"]);
        assert_eq!(
            indexed.issue,
            Some(
                json!({"code": "child_count_changed", "node_id": "n4", "reported_children": 3, "current_children": 2})
            )
        );
        let unreadable = IndexedSource::new(&[], &[Ok("/a")]);
        let indexed = children_by_index(&unreadable, 1, 100, 100, "n4").unwrap();
        assert_eq!(indexed.issue.unwrap()["code"], "child_count_unavailable");
    }

    #[test]
    fn an_unreadable_index_stops_the_read_and_names_the_index() {
        let source = IndexedSource::new(&[3], &[Ok("/a"), Err("DRIVER.ACTION_FAILED"), Ok("/c")]);
        let indexed = children_by_index(&source, 3, 100, 100, "n1").unwrap();
        assert_eq!(paths(&indexed), ["/a"]);
        assert_eq!(source.reads.get(), 2);
        assert_eq!(
            indexed.issue,
            Some(
                json!({"code": "child_index_unavailable", "node_id": "n1", "index": 1, "error_code": "DRIVER.ACTION_FAILED"})
            )
        );
    }

    #[test]
    fn indexed_reads_stop_at_the_node_budget_and_on_cancellation() {
        let source = IndexedSource::new(&[5], &[Ok("/a"), Ok("/b"), Ok("/c"), Ok("/d"), Ok("/e")]);
        let indexed = children_by_index(&source, 5, 2, 40, "n7").unwrap();
        assert_eq!(paths(&indexed), ["/a", "/b"]);
        assert_eq!(source.reads.get(), 2);
        assert_eq!(
            indexed.issue,
            Some(json!({"code": "max_nodes", "node_id": "n7", "limit": 40}))
        );

        let mut cancelled = IndexedSource::new(&[3], &[Ok("/a"), Ok("/b"), Ok("/c")]);
        cancelled.cancel_after = Some(1);
        let error = children_by_index(&cancelled, 3, 100, 100, "n0")
            .err()
            .unwrap();
        assert_eq!(error.code, "DRIVER.CANCELLED");
        assert_eq!(cancelled.reads.get(), 1);
    }

    #[test]
    fn a_read_cut_short_by_cancellation_is_not_a_missing_child() {
        // The bounded read returns DRIVER.CANCELLED when the token fires
        // while GetChildAtIndex is pending; the capture stops there.
        let mut source = IndexedSource::new(&[2], &[Err("DRIVER.CANCELLED"), Ok("/b")]);
        source.cancel_after = Some(1);
        let error = children_by_index(&source, 2, 100, 100, "n0").err().unwrap();
        assert_eq!(error.code, "DRIVER.CANCELLED");
        assert_eq!(source.reads.get(), 1);
    }

    #[test]
    fn truncation_diagnostics_are_bounded() {
        let mut reasons = Vec::new();
        for i in 0..40 {
            capture_issue(
                &mut reasons,
                json!({"code": "children_unavailable", "node_id": format!("n{i}"), "error_code": "DRIVER.UNAVAILABLE"}),
            );
        }
        assert_eq!(reasons.len(), 32);
        assert_eq!(reasons[0]["node_id"], "n0");
        assert_eq!(reasons[31]["node_id"], "n31");
    }
}

#[cfg(test)]
mod watching {
    use super::*;

    #[test]
    fn only_chords_and_named_keys_become_steps() {
        let key = |name: &str, ctrl: bool| json!({"key": name, "ctrl": ctrl, "shift": false, "alt": false, "super": false});
        assert_eq!(
            chord(&key("s", true)),
            Some(vec!["ctrl".to_string(), "s".to_string()])
        );
        assert_eq!(
            chord(&key("Return", false)),
            Some(vec!["enter".to_string()])
        );
        assert_eq!(chord(&key("F5", false)), Some(vec!["f5".to_string()]));
        assert_eq!(
            chord(&key("a", false)),
            None,
            "plain typing is recorded as text"
        );
        assert_eq!(chord(&key("Left", false)), None);
        assert_eq!(chord(&key("dead_acute", true)), None);
    }
}
