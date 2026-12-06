use super::*;
use crate::atspi::{
    timed_scroll::{CLEANUP, VERIFICATION_GROUP_NOTCHES},
    TimedScrollRequest,
};
use aad_platform::input_timing::{plan_scroll, SCROLL_PLANNER_VERSION};
use std::fmt::Write as _;

const FEATURE: &str = "timed-scroll-v1";

pub fn check_x11_timed_scroll_support(helper: &Value) -> Result<(), AutomationError> {
    super::timed_click::check_x11_timing_support(helper, FEATURE)
}

impl LinuxBackend {
    pub(super) fn timed_scroll_helper(
        &self,
        deadline: Instant,
    ) -> Result<PathBuf, AutomationError> {
        self.timing_helper(FEATURE, deadline)
    }

    pub(super) fn run_timed_scroll(
        &self,
        request: TimedScrollRequest<'_>,
    ) -> Result<Value, AutomationError> {
        let TimedScrollRequest {
            target,
            window,
            point,
            button,
            notches,
            timing,
            process_id,
            deadline,
            validate,
        } = request;
        let seed = timing
            .seed
            .unwrap_or_else(|| uuid::Uuid::new_v4().as_u128() as u32);
        let plan = plan_scroll(notches, seed, timing.speed).expect("validated scroll timing");
        let receipt = json!({
            "planner_version": SCROLL_PLANNER_VERSION, "seed": seed, "speed": timing.speed,
            "notches": notches, "intervals_ms": plan.intervals_ms,
            "planned_duration_ms": plan.duration_ms(),
            "verification_group_notches": VERIFICATION_GROUP_NOTCHES,
        });
        let run = || {
            self.check_cancelled(false)?;
            let path = self.timed_scroll_helper(deadline)?;
            let binding =
                self.verify_window_with_helper(target, window, process_id, deadline, &path, false)?;
            let dispatch_deadline = deadline - CLEANUP;
            if remaining(dispatch_deadline, false)?
                < Duration::from_millis(u64::from(plan.duration_ms()) + 50)
            {
                return Err(driver_error(
                    "DRIVER.TIMEOUT",
                    "the timed scroll cannot finish within the input deadline",
                )
                .with_detail("dispatch_started", json!(false)));
            }
            let (x, y) = point;
            let mut payload = format!("{x} {y} {button} {notches}\n");
            for interval in &plan.intervals_ms {
                writeln!(payload, "{interval}").unwrap();
            }
            let nonce = uuid::Uuid::new_v4().simple().to_string();
            let mut args = vec![
                "timed-scroll".into(),
                "--expected-pid".into(),
                process_id.to_string(),
                "--deadline-monotonic-ns".into(),
                monotonic_deadline_ns(dispatch_deadline)?.to_string(),
                "--anchor-token".into(),
                nonce.clone(),
            ];
            append_window_args(&mut args, "--window-", window, Some(binding));
            let output = anchored_helper::run(anchored_helper::Request {
                path: &path,
                args: &args,
                nonce: &nonce,
                payload: Some(payload.as_bytes()),
                plan: None,
                // One before moving the pointer, one before each detent.
                handshakes: usize::from(notches) + 1,
                poll: Duration::from_millis(1),
                cleanup_grace: CLEANUP,
                deadline: dispatch_deadline,
                token: self.cancellation.as_ref(),
                validation: anchored_helper::Validation::Worker {
                    busy: self.path_validation_busy.clone(),
                    validate,
                },
                timing: None,
                timed: None,
            })?;
            parse_input_helper(output, "timed_scroll", u64::from(notches), process_id)
        };
        let input = run().map_err(|error| error.with_detail("input_timing", receipt.clone()))?;
        Ok(
            json!({"native_interface":"AT-SPI hit revalidation -> XTEST", "synthetic_input":true,
                  "input":input, "input_timing":receipt}),
        )
    }
}
