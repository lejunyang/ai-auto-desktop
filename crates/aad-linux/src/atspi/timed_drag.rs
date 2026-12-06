use super::*;
use aad_platform::input_timing::ClickBounds;

pub(super) fn unsupported() -> AutomationError {
    driver_error(
        "DRIVER.ACTION_UNSUPPORTED",
        "human-like drags require the Linux AT-SPI X11 backend",
    )
}

/// The two endpoints of one human-like drag, reobserved from the same fresh
/// tree. Both must resolve to one bound client window.
pub type TimedDragOptions = super::timed_click::TimedClickOptions;

type DragPoint = (i32, i32);

/// Which fresh observation a helper handshake asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimedDragPhase {
    /// Before any motion: both endpoints still resolve to their elements.
    PreMove,
    /// Before the seeded overshoot: every overshoot point stays in the source.
    Overshoot,
    /// Before the button goes down: source and destination points are clear.
    PrePress,
    /// Before the button comes up: the destination still resolves and is clear.
    PreRelease,
}

pub type TimedDragValidation =
    Arc<dyn Fn(TimedDragPhase, &[DragPoint]) -> Result<(), AutomationError> + Send + Sync>;

pub struct TimedDragRequest<'a> {
    pub(super) target: &'a NativeRef,
    pub(super) window: &'a WindowAnchor,
    pub(super) source: DragPoint,
    pub(super) destination: DragPoint,
    /// The bound client area, not the decorated window frame.
    pub(super) window_bounds: ClickBounds,
    pub(super) source_bounds: ClickBounds,
    pub(super) destination_bounds: ClickBounds,
    pub(super) hold_ms: Option<u16>,
    pub(super) timing: TimedDragOptions,
    pub(super) process_id: u32,
    pub(super) deadline: Instant,
    pub(super) validate: TimedDragValidation,
}

pub(super) struct ObservedDrag<'a> {
    pub(super) args: &'a Map<String, Value>,
    pub(super) fresh: &'a Record,
    pub(super) id: &'a str,
    pub(super) node: &'a Value,
    pub(super) target: &'a NativeRef,
    pub(super) window: Option<&'a WindowAnchor>,
    pub(super) destination_window: Option<&'a WindowAnchor>,
    pub(super) destination_id: &'a str,
    pub(super) source: DragPoint,
    pub(super) destination: DragPoint,
    pub(super) hold_ms: Option<u16>,
    pub(super) timing: TimedDragOptions,
    pub(super) deadline: Instant,
}

/// The client rectangle proven by the observation, so a curve cannot bend into
/// the title bar or border of a decorated window.
fn client_bounds(window: &WindowAnchor) -> Result<ClickBounds, AutomationError> {
    let proof = &window
        .x11
        .as_ref()
        .ok_or_else(|| {
            driver_error(
                "DRIVER.ACTION_UNSUPPORTED",
                "human-like drag requires a proven X11 window",
            )
        })?
        .proof;
    super::timed_click::inclusive_bounds(parse_bounds(Some(&proof["client_bounds"]))?)
}

/// An endpoint stays usable: same identity, visible, enabled, not protected.
fn available(node: &Value) -> bool {
    node["states"]["enabled"] == true
        && node["states"]["sensitive"] == true
        && node["states"]["visible"] == true
        && node["states"]["showing"] == true
        && node["states"]["protected"] != true
        && node["provenance"]["value_redacted"] != true
}

fn exposes_drag(node: &Value) -> bool {
    node["actions"]
        .as_array()
        .is_some_and(|actions| actions.iter().any(|action| action == "drag"))
}

impl AtspiProvider {
    pub(super) fn dispatch_timed_drag(
        &self,
        observed: ObservedDrag<'_>,
    ) -> Result<Value, AutomationError> {
        let ObservedDrag {
            args,
            fresh,
            id,
            node,
            target,
            window,
            destination_window,
            destination_id,
            source,
            destination,
            hold_ms,
            timing,
            deadline,
        } = observed;
        let deadline = deadline.min(Instant::now() + Duration::from_secs(7));
        let window = window
            .filter(|window| window.x11.is_some())
            .ok_or_else(|| {
                driver_error(
                    "DRIVER.ACTION_UNSUPPORTED",
                    "human-like drag requires a proven X11 window",
                )
            })?;
        if !destination_window
            .filter(|destination| destination.x11.is_some())
            .is_some_and(|destination| destination == window)
        {
            return Err(driver_error(
                "DRIVER.ACTION_UNSUPPORTED",
                "a human-like drag requires both endpoints in one window",
            ));
        }
        let destination_node = fresh.public["nodes"]
            .as_array()
            .and_then(|nodes| {
                nodes
                    .iter()
                    .find(|candidate| candidate["node_id"] == destination_id)
            })
            .ok_or_else(|| stale("drag destination left the observation"))?;
        let source_observed = parse_bounds(node.get("bounds"))?;
        let destination_observed = parse_bounds(destination_node.get("bounds"))?;
        let source_bounds = super::timed_click::inclusive_bounds(source_observed)?;
        let destination_bounds = super::timed_click::inclusive_bounds(destination_observed)?;
        let window_bounds = client_bounds(window)?;
        let process_id = process_id(node, fresh)?;
        let original = fresh.clone();
        let original_id = id.to_string();
        // Node ids are ``n{index}`` and only meaningful inside one capture, so
        // identity across a reobservation is pinned by the locator, native
        // handle and fingerprint inside ``revalidate_target``, never by the id.
        let mut source_args = args.clone();
        source_args.insert("target".into(), super::target(fresh, id));
        let mut destination_args = Map::new();
        // The destination is reobserved from the same fresh tree as the source,
        // so its reference must belong to that tree instead of the caller's
        // earlier observation. The verified locator still pins the identity.
        destination_args.insert("target".into(), super::target(fresh, destination_id));
        destination_args.insert(
            "locator".into(),
            args.get("to_locator").cloned().unwrap_or(Value::Null),
        );
        let expected_window = window.clone();
        let expected_destination = destination_id.to_string();
        let validator = self.private_validator();
        // Every phase reobserves the same bound window and revalidates the
        // endpoints from that fresh tree. Nothing from the caller's earlier
        // observation is trusted beyond the private proof.
        let validate = Arc::new(move |phase: TimedDragPhase, points: &[DragPoint]| {
            if let Some(token) = &validator.cancellation {
                token.check()?;
            }
            let now = validator.capture_scoped_with_window(
                &original.application_selector,
                original.max_depth,
                original.max_nodes,
                original.scope.clone(),
                deadline,
                Some(&expected_window),
            )?;
            let (to_id, to_node, _) =
                Self::revalidate_target(&destination_args, &original, &now, deadline)?;
            if parse_bounds(to_node.get("bounds"))? != destination_observed || !available(&to_node)
            {
                return Err(stale("drag destination geometry or input state changed"));
            }
            // The release no longer needs the source, so a source that left the
            // fresh tree between the last carry point and the release is fine.
            let source_id = if phase == TimedDragPhase::PreRelease {
                None
            } else {
                let (id, source_node, _) =
                    Self::revalidate_target(&source_args, &original, &now, deadline)?;
                if parse_bounds(source_node.get("bounds"))? != source_observed
                    || !available(&source_node)
                    || !exposes_drag(&source_node)
                {
                    return Err(stale("drag source geometry or input state changed"));
                }
                revalidate_x11_window(&original, &original_id, &now, &id)?;
                Some(id)
            };
            revalidate_x11_window(&original, &expected_destination, &now, &to_id)?;
            let anchor = source_id.as_deref().unwrap_or(&to_id);
            let expanded = validator.private_window_record(&now, anchor, "human drag", deadline)?;
            let visibility = expanded.as_ref().map_or(&now, |(record, _)| record);
            let visible = |native: &NativeRef| {
                visibility
                    .handles
                    .iter()
                    .find_map(|(id, handle)| (handle == native).then_some(id.as_str()))
            };
            let source_visible = source_id
                .as_ref()
                .and_then(|id| now.handles.get(id))
                .and_then(|native| visible(native));
            let destination_visible = now.handles.get(&to_id).and_then(|native| visible(native));
            // Once the button is down the toolkit's drag feedback icon can sit
            // over the path. The X11 helper has already proven top-level
            // stacking for the held moves, so AT-SPI only has to reject
            // obstructions inside the bound endpoint window. Pre-press phases
            // keep the whole-tree check so a stale or foreign icon still fails.
            let hit_window = if phase == TimedDragPhase::PreRelease {
                Some(&expected_window.native)
            } else {
                None
            };
            let check = |id: &str, point: DragPoint| {
                validator.validate_path_point(visibility, id, point, hit_window, deadline)
            };
            match phase {
                TimedDragPhase::PreMove | TimedDragPhase::PrePress => {
                    let source_id =
                        source_visible.ok_or_else(|| stale("drag source window handle changed"))?;
                    let destination_id = destination_visible
                        .ok_or_else(|| stale("drag destination window handle changed"))?;
                    check(source_id, points[0])?;
                    for point in &points[1..] {
                        check(destination_id, *point)?;
                    }
                }
                TimedDragPhase::Overshoot => {
                    let source_id =
                        source_visible.ok_or_else(|| stale("drag source window handle changed"))?;
                    for point in points {
                        check(source_id, *point)?;
                    }
                }
                TimedDragPhase::PreRelease => {
                    let destination_id = destination_visible
                        .ok_or_else(|| stale("drag destination window handle changed"))?;
                    for point in points {
                        check(destination_id, *point)?;
                    }
                }
            }
            remaining(deadline, false)?;
            Ok(())
        });
        self.backend.timed_drag(TimedDragRequest {
            target,
            window,
            source,
            destination,
            window_bounds,
            source_bounds,
            destination_bounds,
            hold_ms,
            timing,
            process_id,
            deadline,
            validate,
        })
    }
}
