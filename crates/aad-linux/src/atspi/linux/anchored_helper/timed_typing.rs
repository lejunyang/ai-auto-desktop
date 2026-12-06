use super::*;
use aad_platform::input_timing::TypingPlan;

pub(in crate::atspi::linux) struct TimedTyping {
    pub plan: Arc<TypingPlan>,
    speed: f64,
    pub requested: bool,
    deadline: Instant,
    pub confirmation: Duration,
    pub proof_timeout: Duration,
    measured: Vec<(u64, u64)>,
    delivered: u64,
    released: Value,
    phase: &'static str,
    reason: Option<&'static str>,
    mutation: Option<ProofMismatch>,
}

impl TimedTyping {
    pub(in crate::atspi::linux) fn new(
        plan: TypingPlan,
        speed: f64,
        requested: bool,
        deadline: Instant,
    ) -> Self {
        Self {
            plan: Arc::new(plan),
            speed,
            requested,
            deadline,
            confirmation: FULL_CONFIRMATION,
            proof_timeout: MIN_STROKE_PROOF_TIMEOUT,
            measured: Vec::new(),
            delivered: 0,
            released: json!(true),
            phase: "planning",
            reason: None,
            mutation: None,
        }
    }

    pub(in crate::atspi::linux) fn budget(
        &self,
        confirmation: Duration,
        proof: Duration,
        gaps: usize,
    ) -> Duration {
        let strokes = &self.plan.strokes;
        let mut required = RELEASE_RESERVE
            + FULL_CONFIRMATION
            + proof
            + ACK_HANDOFF_RESERVE
            + NATIVE_STROKE_RESERVE
            + Duration::from_millis(strokes.last().unwrap().hold_ms.into());
        for pair in strokes.windows(2).take(gaps) {
            let gap = Duration::from_millis((pair[1].down_at_ms - pair[0].down_at_ms).into());
            let previous = Duration::from_millis(pair[0].hold_ms.into())
                + confirmation
                + NATIVE_STROKE_RESERVE;
            required += gap.max(previous) + proof + ACK_HANDOFF_RESERVE;
        }
        if self.plan.typo_index.is_some() {
            required += Duration::from_millis(150).saturating_sub(proof) * 2;
        }
        required
    }

    pub(in crate::atspi::linux) fn dispatch_deadline(&self) -> Instant {
        self.deadline - RELEASE_RESERVE
    }

    pub(in crate::atspi::linux) fn proof_deadline(&self, index: usize, now: Instant) -> Instant {
        use aad_platform::input_timing::StrokeRole;
        now + if (self.requested && index == 0)
            || matches!(
                self.plan.strokes[index].role,
                StrokeRole::Typo | StrokeRole::Backspace
            ) {
            Duration::from_millis(150)
        } else {
            self.proof_timeout
        }
    }

    pub(in crate::atspi::linux) fn preflight(&self, now: Instant) -> Result<(), AutomationError> {
        let gaps = self.plan.strokes.len() - 1;
        let required = self
            .budget(
                MIN_INTERMEDIATE_CONFIRMATION,
                MIN_STROKE_PROOF_TIMEOUT,
                gaps,
            )
            .max(self.budget(FULL_CONFIRMATION, MIN_STROKE_PROOF_TIMEOUT, gaps.min(2)));
        let remaining = self.deadline.saturating_duration_since(now);
        if required > remaining {
            return Err(crate::atspi::timeout_error(false)
                .with_detail("dispatch_started", json!(false))
                .with_detail("required_ms", json!(required.as_millis()))
                .with_detail("remaining_ms", json!(remaining.as_millis())));
        }
        Ok(())
    }

    pub(in crate::atspi::linux) fn prepare_first_ack(
        &mut self,
        now: Instant,
    ) -> Result<(), AutomationError> {
        self.preflight(now)?;
        let remaining = self.deadline.saturating_duration_since(now);
        let gaps = self.plan.strokes.len() - 1;
        let fits = |confirmation, proof| self.budget(confirmation, proof, gaps) <= remaining;
        // Reserve every proof at its upper bound before selecting the client's
        // wait. Never spread unused budget into repeated extra full waits.
        let proof_timeout = if fits(MIN_INTERMEDIATE_CONFIRMATION, MAX_STROKE_PROOF_TIMEOUT) {
            MAX_STROKE_PROOF_TIMEOUT
        } else {
            MIN_STROKE_PROOF_TIMEOUT
        };
        let mut low = 50u64;
        let mut high = 250u64;
        while low < high {
            let middle = (low + high).div_ceil(2);
            if fits(Duration::from_millis(middle), proof_timeout) {
                low = middle;
            } else {
                high = middle - 1;
            }
        }
        self.confirmation = Duration::from_millis(low);
        self.proof_timeout = proof_timeout;
        Ok(())
    }

    pub(in crate::atspi::linux) fn before_ack(
        &self,
        index: usize,
        now: Instant,
    ) -> Result<(), AutomationError> {
        let strokes = &self.plan.strokes;
        let mut required = RELEASE_RESERVE
            + FULL_CONFIRMATION
            + self.proof_timeout
            + ACK_HANDOFF_RESERVE
            + NATIVE_STROKE_RESERVE
            + Duration::from_millis(strokes.last().unwrap().hold_ms.into());
        for pair in strokes.windows(2).skip(index) {
            required +=
                Duration::from_millis((pair[1].down_at_ms - pair[0].down_at_ms).into()).max(
                    Duration::from_millis(pair[0].hold_ms.into())
                        + self.confirmation
                        + NATIVE_STROKE_RESERVE,
                ) + self.proof_timeout
                    + ACK_HANDOFF_RESERVE;
        }
        if let Some(typo) = self.plan.typo_index {
            let future_proofs = if index < typo {
                2
            } else if index == typo {
                1
            } else {
                0
            };
            required +=
                Duration::from_millis(150).saturating_sub(self.proof_timeout) * future_proofs;
        }
        let remaining = self.deadline.saturating_duration_since(now);
        if required > remaining {
            return Err(crate::atspi::timeout_error(self.phase == "dispatch")
                .with_detail("dispatch_started", json!(self.phase == "dispatch"))
                .with_detail("required_ms", json!(required.as_millis()))
                .with_detail("remaining_ms", json!(remaining.as_millis())));
        }
        Ok(())
    }

    pub(in crate::atspi::linux) fn observe(
        &mut self,
        frame: &Value,
    ) -> Result<(), AutomationError> {
        match frame["event"].as_str() {
            Some("dispatch_started") => {
                self.phase = "dispatch";
                self.released = json!("unknown");
            }
            Some("stroke") => {
                let index = frame["index"]
                    .as_u64()
                    .ok_or_else(|| protocol("invalid stroke index"))?
                    as usize;
                let down = frame["down_ms"]
                    .as_u64()
                    .ok_or_else(|| protocol("invalid stroke timestamp"))?;
                let up = frame["up_ms"]
                    .as_u64()
                    .ok_or_else(|| protocol("invalid stroke timestamp"))?;
                if index != self.measured.len()
                    || index >= self.plan.strokes.len()
                    || up < down
                    || self
                        .measured
                        .last()
                        .is_some_and(|(_, previous)| down < *previous)
                {
                    return Err(protocol("unexpected timed typing measurement sequence"));
                }
                self.measured.push((down, up));
                self.delivered = self.delivered.max(index as u64 + 1);
            }
            _ => {}
        }
        Ok(())
    }

    pub(in crate::atspi::linux) fn progress(&mut self, progress: &Value, complete: bool) {
        if progress["released"] == true {
            self.released = json!(true);
        }
        if let Some(delivered) = progress["delivered"].as_u64() {
            self.delivered = self.delivered.max(delivered);
            if delivered > 0 && self.phase == "planning" {
                self.phase = "dispatch";
            }
        }
        if complete {
            self.phase = "complete";
        }
    }

    pub(in crate::atspi::linux) fn stopped(&mut self, mismatch: ProofMismatch) {
        self.reason = Some(mismatch.reason());
        self.mutation = Some(mismatch);
    }

    pub(in crate::atspi::linux) fn mutation_kind(&self) -> Option<&'static str> {
        self.mutation.map(ProofMismatch::as_str)
    }

    pub(in crate::atspi::linux) fn failed(&mut self, error: &AutomationError) {
        let helper = error.details.get("helper_code").and_then(Value::as_str);
        if helper == Some("keyboard_restore_failed") {
            self.phase = "cleanup";
        }
        // A stop decision already recorded which proof failed. The helper's
        // generic caret_proof_failed code must not overwrite that evidence.
        if self.reason.is_some() {
            return;
        }
        self.reason = Some(
            if let Some(kind) = error.details.get("mutation_kind").and_then(Value::as_str) {
                match kind {
                    "caret" => "caret_changed",
                    "selection" => "selection_changed",
                    "text" => "text_changed",
                    _ => "stopped",
                }
            } else if helper == Some("caret_proof_failed")
                || error.code == "DRIVER.CORRECTION_PROOF_FAILED"
            {
                "caret_proof_failed"
            } else if error.code == "DRIVER.CANCELLED" {
                "cancelled"
            } else if error.code == "DRIVER.TIMEOUT" {
                "deadline_exceeded"
            } else if error.code == "DRIVER.INVALID_REQUEST" {
                "proof_unavailable"
            } else {
                "stopped"
            },
        );
    }

    pub(in crate::atspi::linux) fn complete(
        &mut self,
        progress: &Value,
    ) -> Result<(), AutomationError> {
        self.progress(progress, false);
        if progress["delivered"].as_u64() != Some(self.plan.strokes.len() as u64)
            || self.delivered != self.plan.strokes.len() as u64
            || self.measured.len() != self.plan.strokes.len()
            || self.released != true
        {
            return Err(protocol("helper omitted timed typing completion evidence")
                .with_effect("unknown")
                .with_detail("input_progress", progress.clone())
                .with_detail("dispatch_started", json!(self.delivered > 0)));
        }
        self.phase = "complete";
        Ok(())
    }

    pub(in crate::atspi::linux) fn receipt(&self) -> Value {
        let bounds = |values: Vec<u64>| {
            values
                .iter()
                .min()
                .zip(values.iter().max())
                .map(|(min, max)| json!({"min":min,"max":max}))
        };
        let applied = self
            .plan
            .typo_index
            .is_some_and(|index| self.measured.len() > index + 2);
        let reason = if !self.requested {
            "disabled"
        } else if self.plan.typo_index.is_none() {
            "not_planned"
        } else if applied {
            "corrected"
        } else {
            self.reason.unwrap_or("not_applied")
        };
        json!({
            "schedule":"timed_typing_v1", "planner_version":self.plan.version,
            "seed":self.plan.seed, "speed":self.speed,
            "typo_correction":{"requested":self.requested,"planned":self.plan.typo_index.is_some(),"applied":applied,"reason":reason,
                "correction_pending":self.plan.typo_index.is_some_and(|index|self.delivered > index as u64) && !applied},
            "strokes":self.plan.strokes.len(),"delivered":self.delivered,
            "planned_ms":self.plan.duration_ms,"actual_ms":self.measured.last().map(|(_,up)|up),
            "planned_hold_ms":bounds(self.plan.strokes.iter().map(|stroke| u64::from(stroke.hold_ms)).collect()),
            "measured_hold_ms":bounds(self.measured.iter().map(|(down,up)|up-down).collect()),
            "measured_gap_ms":bounds(self.measured.windows(2).map(|pair|pair[1].0-pair[0].0).collect()),
            "late_strokes":self.measured.iter().zip(&self.plan.strokes).filter(|((down,_),stroke)| *down > u64::from(stroke.down_at_ms) + 5).count(),
            "phase":self.phase,"held_released":self.released,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aad_platform::input_timing::{plan_typing, TypingRequest};

    fn timing(text: &str, deadline: Instant) -> TimedTyping {
        TimedTyping::new(
            plan_typing(TypingRequest {
                chars: &text.chars().collect::<Vec<_>>(),
                seed: 42,
                speed: 1.0,
                typo: false,
            })
            .unwrap(),
            1.0,
            false,
            deadline,
        )
    }

    #[test]
    fn timed_typing_admission_is_monotonic_and_admits_120_characters() {
        let now = Instant::now();
        let mut previous = Duration::ZERO;
        for n in 1..=120 {
            let schedule = timing(&"a".repeat(n), now + Duration::from_secs(30));
            let budget = schedule.budget(
                MIN_INTERMEDIATE_CONFIRMATION,
                MIN_STROKE_PROOF_TIMEOUT,
                n - 1,
            );
            assert!(budget >= previous);
            previous = budget;
            schedule.preflight(now).unwrap();
        }
        let schedule = timing("AaLLoo!!, .? Zz", now + Duration::from_millis(50));
        let error = schedule.preflight(now).unwrap_err();
        assert_eq!(error.details["dispatch_started"], false);
        assert!(error.details["required_ms"].as_u64().unwrap() > 50);
    }

    #[test]
    fn timed_typing_first_ack_rechecks_remaining_budget_and_keeps_receipt_private() {
        let now = Instant::now();
        let mut schedule = timing("AaLLoo!!, .? Zz", now + Duration::from_secs(10));
        schedule.prepare_first_ack(now).unwrap();
        assert!((50..=250).contains(&schedule.confirmation.as_millis()));
        assert!(schedule
            .prepare_first_ack(now + Duration::from_secs(9))
            .is_err());
        schedule
            .observe(&json!({"event":"dispatch_started"}))
            .unwrap();
        schedule
            .observe(&json!({"event":"stroke","index":0,"down_ms":0,"up_ms":98}))
            .unwrap();
        schedule.progress(&json!({"delivered":1,"released":true}), false);
        let receipt = schedule.receipt();
        assert_eq!(receipt["delivered"], 1);
        assert_eq!(receipt["held_released"], true);
        assert_eq!(receipt["planner_version"], 2);
        assert_eq!(receipt["seed"], 42);
        let encoded = receipt.to_string();
        for forbidden in ["AaLL", "keycode", "coordinates", "text"] {
            assert!(!encoded.contains(forbidden));
        }
    }

    #[test]
    fn timed_typing_keeps_the_stop_kind_when_the_helper_reports_a_generic_failure() {
        let now = Instant::now();
        let mut schedule = TimedTyping::new(
            plan_typing(TypingRequest {
                chars: &"AaLLoo!!, .? Zz".chars().collect::<Vec<_>>(),
                seed: 18,
                speed: 1.0,
                typo: true,
            })
            .unwrap(),
            1.0,
            true,
            now + Duration::from_secs(30),
        );
        schedule.stopped(ProofMismatch::Selection);
        schedule.failed(
            &driver_error("DRIVER.UNKNOWN_EFFECT", "helper stopped")
                .with_detail("helper_code", json!("caret_proof_failed")),
        );
        assert_eq!(
            schedule.receipt()["typo_correction"]["reason"],
            "selection_changed"
        );
        assert_eq!(schedule.mutation_kind(), Some("selection"));
    }
}
