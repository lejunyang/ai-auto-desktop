use super::*;
use crate::atspi::TimedTextRequest;
use aad_platform::input_timing::{plan_typing, StrokeRole, TypingRequest};

impl LinuxBackend {
    pub(super) fn run_timed_typing(
        &self,
        request: TimedTextRequest<'_>,
    ) -> Result<Value, AutomationError> {
        let TimedTextRequest {
            target,
            window,
            text,
            keys,
            process_id,
            deadline,
            seed,
            speed,
            typo_correction,
        } = request;
        let chars: Vec<_> = text.chars().collect();
        let seed = seed.unwrap_or_else(|| {
            u32::from_le_bytes(uuid::Uuid::new_v4().as_bytes()[..4].try_into().unwrap())
        });
        let plan = plan_typing(TypingRequest {
            chars: &chars,
            seed,
            speed,
            typo: typo_correction,
        })
        .ok_or_else(|| super::super::invalid("invalid timed typing plan"))?;
        let mut timed = anchored_helper::TimedTyping::new(plan, speed, typo_correction, deadline);
        let outcome = (|| {
            timed.preflight(Instant::now())?;
            let mut args = vec![
                "timed-type".into(),
                "--expected-pid".into(),
                process_id.to_string(),
                "--mode".into(),
                if keys { "keys" } else { "unicode" }.into(),
                "--text-event-barrier".into(),
                "required".into(),
                "--text-confirmation-ack".into(),
                "required".into(),
            ];
            let (support, focus) = self.prepare_anchored_keyboard(
                TIMED_TYPING,
                target,
                window,
                process_id,
                deadline,
                &mut args,
            )?;
            require_x11_timed_typing_features(typo_correction, |feature| support.has(feature))?;
            if !keys {
                self.check_text_input_method(deadline)?;
            }
            let proof = typo_correction
                .then(|| self.prepare_typo_proof(target, deadline))
                .transpose()?;
            let plan_for_proof = timed.plan.clone();
            let validate_text = |index, proof_deadline| {
                self.verify_typo_proof(
                    proof.as_ref().unwrap(),
                    target,
                    &plan_for_proof,
                    index,
                    proof_deadline,
                )
            };
            let mut encoded = format!(
                "{} {} {}\n",
                timed.plan.version,
                seed,
                timed.plan.strokes.len()
            );
            for stroke in &timed.plan.strokes {
                let role = match stroke.role {
                    StrokeRole::Text => 0,
                    StrokeRole::Typo => 1,
                    StrokeRole::Backspace => 2,
                    StrokeRole::Retype => 3,
                };
                encoded.push_str(&format!(
                    "{} {} {} {}\n",
                    stroke.down_at_ms, stroke.hold_ms, role, stroke.ch as u32
                ));
            }
            let input = self.run_anchored_keyboard(AnchoredKeyboard {
                support: &support,
                args,
                payload: Some(text.as_bytes()),
                plan: Some(encoded.as_bytes()),
                strokes: timed.plan.strokes.len(),
                target,
                process_id,
                deadline,
                phase: "keyboard_dispatch",
                minimum_events: 2,
                timing: None,
                timed: Some(&mut timed),
                validate: proof.as_ref().map(|_| {
                    &validate_text
                        as &dyn Fn(
                            usize,
                            Instant,
                        )
                            -> Result<anchored_helper::KeyboardDecision, AutomationError>
                }),
            })?;
            timed
                .complete(&input["input_progress"])
                .map_err(|mut error| {
                    if let Some(mapping) = input.get("keyboard_mapping") {
                        error
                            .details
                            .insert("keyboard_mapping".into(), mapping.clone());
                    }
                    error
                })?;
            Ok(
                json!({"native_interface":"Component.grab_focus -> XTEST", "focus":focus,
                "input":input,"synthetic_input":true,"mode":if keys {"keys"} else {"unicode"},
                "input_timing":timed.receipt()}),
            )
        })();
        outcome.map_err(|mut error: AutomationError| {
            let progress = error
                .details
                .get("input_progress")
                .cloned()
                .unwrap_or(Value::Null);
            timed.progress(&progress, false);
            timed.failed(&error);
            let helper_code = error.details.get("helper_code").and_then(Value::as_str);
            let stopped = matches!(
                error.code.as_str(),
                "DRIVER.CANCELLED"
                    | "DRIVER.TIMEOUT"
                    | "DRIVER.FOCUS_LOST"
                    | "DRIVER.CORRECTION_PROOF_FAILED"
            ) || (error.code == "DRIVER.UNKNOWN_EFFECT"
                && (matches!(
                    helper_code,
                    Some("focus_owner_changed" | "caret_proof_failed")
                ) || error.details.get("cause") == Some(&json!("focused_element_changed"))));
            if stopped
                && !matches!(
                    helper_code,
                    Some("keyboard_restore_failed" | "x11_error" | "server_grab_failed")
                )
                && progress["released"] == true
                && progress["delivered"].as_u64().is_some()
            {
                error.effect = if progress["delivered"] == 0 {
                    "not_applied"
                } else {
                    "applied"
                }
                .into();
                error.retryable = false;
            }
            if helper_code == Some("caret_proof_failed") {
                error.code = "DRIVER.CORRECTION_PROOF_FAILED".into();
                let pending = timed.plan.typo_index.is_some_and(|index| {
                    progress["delivered"]
                        .as_u64()
                        .is_some_and(|count| count > index as u64)
                });
                error.message = if pending {
                    "typing stopped after the typo key; correction is incomplete"
                } else {
                    "typing stopped because the field text or insertion point changed"
                }
                .into();
                error
                    .details
                    .insert("correction_pending".into(), json!(pending));
                if let Some(kind) = timed.mutation_kind() {
                    error.details.insert("mutation_kind".into(), json!(kind));
                }
            }
            error.with_detail("input_timing", timed.receipt())
        })
    }
}
