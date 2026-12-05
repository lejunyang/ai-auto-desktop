use super::*;

pub(super) const CLEANUP: Duration = Duration::from_millis(250);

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
        let validation_deadline = deadline - CLEANUP;
        let validate = Arc::new(move |_| {
            if let Some(token) = &validator.cancellation {
                token.check()?;
            }
            remaining(validation_deadline, false)?;
            let now = validator.capture_scoped_with_window(
                &original.application_selector,
                original.max_depth,
                original.max_nodes,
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
            // Include the whole window so a sibling outside the scoped tree
            // cannot cover the authorized container unnoticed.
            let expanded =
                validator.private_window_record(&now, &id, "timed scroll", validation_deadline)?;
            let (visibility, id) = expanded
                .as_ref()
                .map_or((&now, id.as_str()), |(record, id)| (record, id.as_str()));
            let visible_node = visibility.public["nodes"]
                .as_array()
                .expect("normalized nodes")
                .iter()
                .find(|node| node["node_id"] == id)
                .expect("normalized handle");
            require_scroll_input(visible_node)?;
            validator.validate_path_point(
                visibility,
                id,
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
