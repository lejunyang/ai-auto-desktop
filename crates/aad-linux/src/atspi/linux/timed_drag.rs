use super::*;
use crate::atspi::{
    timed_drag::{unsupported, TimedDragPhase},
    TimedDragRequest,
};
use aad_platform::input_timing::{plan_drag, DragGeometry, DRAG_PLANNER_VERSION};
use std::fmt::Write as _;

const FEATURE: &str = "timed-drag-v1";
const CLEANUP: Duration = Duration::from_millis(250);

fn require_features(has: impl Fn(&str) -> bool) -> Result<(), AutomationError> {
    // timed-click-v1 supplies the fresh pointer origin; the geometry proof and
    // cooperative cancel are shared with every anchored X11 input.
    [
        FEATURE,
        "timed-click-v1",
        GEOMETRY_FEATURE,
        "cooperative-cancel",
    ]
    .into_iter()
    .find(|feature| !has(feature))
    .map_or(Ok(()), |feature| Err(missing_helper_feature(feature)))
}

/// Apply the same capability rules to the observation Control will dispatch.
pub fn check_x11_timed_drag_support(helper: &Value) -> Result<(), AutomationError> {
    if helper["ready"] == true {
        let features = helper["features"].as_array();
        return require_features(|name| {
            features.is_some_and(|list| list.iter().any(|f| f == name))
        });
    }
    if helper["code"] == "DRIVER.HELPER_INCOMPATIBLE" {
        let mut error = incompatible_helper("XTest helper handshake is incompatible");
        if let Some(message) = helper["message"].as_str() {
            error.message = message.into();
        }
        return Err(error);
    }
    Err(unsupported())
}

impl LinuxBackend {
    pub(super) fn timed_drag_helper(&self, deadline: Instant) -> Result<PathBuf, AutomationError> {
        if crate::wayland_portal::is_wayland_session() {
            return Err(unsupported());
        }
        let support = self.probe_input(deadline)?;
        require_features(|feature| support.has(feature))?;
        Ok(support.path)
    }

    pub(super) fn run_timed_drag(
        &self,
        request: TimedDragRequest<'_>,
    ) -> Result<Value, AutomationError> {
        let TimedDragRequest {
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
        } = request;
        self.check_cancelled(false)?;
        let path = self.timed_drag_helper(deadline)?;
        let binding =
            self.verify_window_with_helper(target, window, process_id, deadline, &path, true)?;
        let dispatch_deadline = deadline - CLEANUP;
        remaining(dispatch_deadline, false)?;
        let mut args = vec![
            "timed-click-origin".into(),
            "--expected-pid".into(),
            process_id.to_string(),
            "--deadline-monotonic-ns".into(),
            monotonic_deadline_ns(dispatch_deadline)?.to_string(),
        ];
        append_window_args(&mut args, "--window-", window, Some(binding));
        let output = self.run_helper(
            &path,
            &args,
            None,
            dispatch_deadline,
            XTEST_OUTPUT_LIMIT,
            XTEST_OUTPUT_LIMIT,
        )?;
        if !output.status.success() {
            return parse_input_helper(output, "timed_drag_origin", 0, process_id);
        }
        let origin: Value = serde_json::from_slice(&output.stdout).map_err(|_| {
            driver_error(
                "DRIVER.ACTION_FAILED",
                "XTest helper returned no pointer origin",
            )
        })?;
        let coordinate = |field| {
            origin[field]
                .as_i64()
                .and_then(|n| i32::try_from(n).ok())
                .ok_or_else(|| driver_error("DRIVER.ACTION_FAILED", "invalid XTest pointer origin"))
        };
        let start = (coordinate("x")?, coordinate("y")?);
        let seed = timing
            .seed
            .unwrap_or_else(|| uuid::Uuid::new_v4().as_u128() as u32);
        let mut geometry = DragGeometry {
            start,
            source,
            destination,
            window: window_bounds,
            source_hit: source_bounds,
            destination_hit: destination_bounds,
            allow_overshoot: true,
        };
        let plan_for = |geometry| {
            plan_drag(geometry, seed, timing.speed, hold_ms).ok_or_else(|| {
                driver_error(
                    "DRIVER.POINT_NOT_PROVEN",
                    "the pointer and both drag endpoints must be inside the observed X11 window",
                )
            })
        };
        let mut plan = plan_for(geometry)?;
        let mut overshoot = plan
            .approach
            .iter()
            .filter(|step| step.overshoot)
            .map(|step| step.point)
            .collect::<Vec<_>>();
        if !overshoot.is_empty() {
            match validate(TimedDragPhase::Overshoot, &overshoot) {
                Ok(()) => {}
                Err(error) if error.code == "DRIVER.POINT_NOT_PROVEN" => {
                    geometry.allow_overshoot = false;
                    plan = plan_for(geometry)?;
                    overshoot.clear();
                }
                Err(error) => return Err(error),
            }
        }
        let has_overshoot = !overshoot.is_empty();
        let receipt = json!({
            "planner_version": DRAG_PLANNER_VERSION, "seed": seed, "speed": timing.speed,
            "approach_ms": plan.approach_ms, "settle_ms": plan.settle_ms, "hold_ms": plan.hold_ms,
            "carry_ms": plan.carry_ms, "release_settle_ms": plan.release_settle_ms,
            "approach_moves": plan.approach.len(), "carry_moves": plan.carry.len(),
            "overshoot": has_overshoot,
        });
        if remaining(dispatch_deadline, false)?
            < Duration::from_millis(u64::from(plan.duration_ms()) + 50)
        {
            return Err(driver_error(
                "DRIVER.TIMEOUT",
                "the human-like drag cannot finish within the input deadline",
            )
            .with_detail("dispatch_started", json!(false))
            .with_detail("input_timing", receipt));
        }
        let (sx, sy) = start;
        let (srcx, srcy) = source;
        let (dx, dy) = destination;
        let mut payload = format!(
            "{sx} {sy} {srcx} {srcy} {dx} {dy} {} {} {} {} {}\n",
            plan.settle_ms,
            plan.hold_ms,
            plan.release_settle_ms,
            plan.approach.len(),
            plan.carry.len()
        );
        for step in &plan.approach {
            let (x, y) = step.point;
            writeln!(
                payload,
                "{} {x} {y} {}",
                step.at_ms,
                u8::from(step.overshoot)
            )
            .unwrap();
        }
        for step in &plan.carry {
            let (x, y) = step.point;
            writeln!(payload, "{} {x} {y}", step.at_ms).unwrap();
        }
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        args[0] = "timed-drag".into();
        args.extend(["--anchor-token".into(), nonce.clone()]);
        let pre_press = 1 + usize::from(has_overshoot);
        let pre_release = pre_press + 1;
        let handshakes = pre_release + 1;
        let validate_phase = Arc::new(move |index: usize| {
            let phase = if index == 0 {
                TimedDragPhase::PreMove
            } else if has_overshoot && index == 1 {
                TimedDragPhase::Overshoot
            } else if index == pre_press {
                TimedDragPhase::PrePress
            } else if index == pre_release {
                TimedDragPhase::PreRelease
            } else {
                return Err(driver_error(
                    "DRIVER.ACTION_FAILED",
                    "unexpected human drag validation index",
                ));
            };
            match phase {
                TimedDragPhase::Overshoot => validate(TimedDragPhase::Overshoot, &overshoot),
                TimedDragPhase::PreMove | TimedDragPhase::PrePress => {
                    validate(phase, &[source, destination])
                }
                TimedDragPhase::PreRelease => validate(TimedDragPhase::PreRelease, &[destination]),
            }
        });
        let input = anchored_helper::run(anchored_helper::Request {
            path: &path,
            args: &args,
            nonce: &nonce,
            payload: Some(payload.as_bytes()),
            plan: None,
            handshakes,
            poll: Duration::from_millis(1),
            cleanup_grace: CLEANUP,
            deadline: dispatch_deadline,
            token: self.cancellation.as_ref(),
            timing: None,
            validation: anchored_helper::Validation::Worker {
                busy: self.path_validation_busy.clone(),
                validate: validate_phase,
            },
            timed: None,
        })
        .and_then(|output| {
            parse_input_helper(
                output,
                "timed_drag",
                (plan.approach.len() + plan.carry.len() + 2) as u64,
                process_id,
            )
        })
        .map_err(|error| error.with_detail("input_timing", receipt.clone()))?;
        Ok(json!({
            "native_interface": "AT-SPI hit revalidation -> XTEST", "synthetic_input": true,
            "input": input, "input_timing": receipt,
        }))
    }
}
