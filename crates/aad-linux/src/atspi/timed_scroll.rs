use super::*;

pub(super) const CLEANUP: Duration = Duration::from_millis(250);
// The X11 helper waits for the application at the same group boundaries
// (kVerificationGroupNotches in plugins/linux_atspi/x11_timed_scroll.hpp).
pub(super) const VERIFICATION_GROUP_NOTCHES: usize = 3;

pub(super) fn unsupported() -> AutomationError {
    driver_error(
        "DRIVER.ACTION_UNSUPPORTED",
        "timed scroll requires the Linux AT-SPI X11 backend",
    )
}

pub struct TimedScrollRequest<'a> {
    pub(super) target: &'a NativeRef,
    pub(super) window: &'a WindowAnchor,
    pub(super) point: (i32, i32),
    pub(super) button: u8,
    pub(super) notches: u8,
    pub(super) timing: TimedClickOptions,
    pub(super) process_id: u32,
    pub(super) deadline: Instant,
    pub(super) validate: DragPathValidation,
}

fn require_scroll_input(node: &Value) -> Result<(), AutomationError> {
    if node["states"]["protected"] == true
        || node["provenance"]["value_redacted"] == true
        || ["enabled", "sensitive", "visible", "showing"]
            .iter()
            .any(|key| node["states"][key] != true)
        || !node["actions"]
            .as_array()
            .is_some_and(|actions| actions.iter().any(|action| action == "pointer_gesture"))
    {
        return Err(stale("timed scroll container input state changed"));
    }
    Ok(())
}

impl AtspiProvider {
    pub(super) fn dispatch_timed_scroll(
        &self,
        observed: timed_click::ObservedClick<'_>,
        button: u8,
        notches: u8,
    ) -> Result<Value, AutomationError> {
        let timed_click::ObservedClick {
            args,
            fresh,
            id,
            node,
            target,
            window,
            point,
            timing,
            deadline,
            ..
        } = observed;
        let deadline = deadline.min(Instant::now() + Duration::from_secs(7));
        let window = window
            .filter(|window| window.x11.is_some())
            .ok_or_else(unsupported)?;
        let bounds = parse_bounds(node.get("bounds"))?;
        require_scroll_input(node)?;
        let process_id = process_id(node, fresh)?;
        let original = fresh.clone();
        let original_id = id.to_string();
        let mut original_args = args.clone();
        original_args.insert("target".into(), super::target(fresh, id));
        let expected_window = window.clone();
        let validator = self.private_validator();
        // An application observation still re-resolves across that application.
        // A scoped observation needs the containing window for sibling occlusion.
        let proof_root = if original.scope.is_some() {
            expected_window.native.clone()
        } else {
            NativeRef {
                bus_name: original.public["application"]["bus_name"]
                    .as_str()
                    .expect("normalized application bus")
                    .into(),
                object_path: original.public["application"]["object_path"]
                    .as_str()
                    .expect("normalized application path")
                    .into(),
            }
        };
        let locator = parse_locator(args.get("locator"))?;
        // Null predicates also need their real fresh values. Preserve every
        // locator condition when proving uniqueness in the original scope.
        let purpose = if ["description", "value", "actions"]
            .iter()
            .any(|field| locator.contains_key(*field))
        {
            CapturePurpose::Observation
        } else {
            CapturePurpose::ScrollProof
        };
        let validation_deadline = deadline - CLEANUP;
        let validate = Arc::new(move |phase| {
            if let Some(token) = &validator.cancellation {
                token.check()?;
            }
            remaining(validation_deadline, false)?;
            // Phase 0 proves the target before moving. Phases 1/4/7... prove
            // each group's first detent; the helper still guards every ACK and
            // atomic dispatch. A changed sibling can receive up to two detents.
            if phase > 0 && (phase - 1) % VERIFICATION_GROUP_NOTCHES != 0 {
                return Ok(());
            }
            let raw = validator.backend.capture_scroll_proof(
                &original.application_selector,
                &proof_root,
                MAX_DEPTH,
                MAX_NODES,
                validation_deadline,
                purpose,
            )?;
            // Capture the complete tree once, but retain the original scope
            // membership for locator resolution and observation authorization.
            let now = validator.record_capture(
                raw,
                &original.application_selector,
                MAX_DEPTH,
                MAX_NODES,
                original.scope.clone(),
                validation_deadline,
                Some(&expected_window),
            )?;
            let (id, node, _) =
                Self::revalidate_target(&original_args, &original, &now, validation_deadline)?;
            revalidate_x11_window(&original, &original_id, &now, &id)?;
            require_scroll_input(&node)?;
            if parse_bounds(node.get("bounds"))? != bounds {
                return Err(stale("timed scroll container geometry changed"));
            }
            validator.validate_path_point(
                &now,
                &id,
                point,
                Some(&expected_window.native),
                validation_deadline,
            )?;
            remaining(validation_deadline, false)?;
            Ok(())
        });
        self.backend.timed_scroll(TimedScrollRequest {
            target,
            window,
            point,
            button,
            notches,
            timing,
            process_id,
            deadline,
            validate,
        })
    }
}
