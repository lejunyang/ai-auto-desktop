use super::{error, AutomationError, BTreeMap, Duration, Result, Value};

/// The field and value a read last failed to match.
pub(super) type Mismatch = Option<(String, Value)>;

/// Reads until the expectation holds. When the wait budget runs out,
/// `expire` turns the last failure into the step's receipt, given the field
/// that last failed to match (none when the target could not be observed).
pub(super) fn poll(
    expect: Option<&BTreeMap<String, Value>>,
    within: Option<Duration>,
    timeout: Duration,
    mut read: impl FnMut() -> Result<Value>,
    time_left: impl Fn() -> Duration,
    sleep: impl Fn(Duration),
    expire: impl Fn(AutomationError, &Mismatch) -> AutomationError,
) -> Result<Value> {
    // The wait budget is the deadline only while the run's own deadline is
    // not earlier; when it is, running out is the run's failure, not the
    // wait's, and keeps its existing diagnosis.
    let budget_limited = within.is_some_and(|within| within <= timeout);
    let expired = |failure, mismatch: &Mismatch| {
        if budget_limited {
            expire(failure, mismatch)
        } else {
            failure
        }
    };
    let mut last_observation_error = None;
    let mut last_mismatch = None;
    loop {
        let attempt = read();
        let remaining = time_left();
        // Requests round down to whole milliseconds, so a read can time
        // out just before the expectation deadline.
        let check_expired = budget_limited && remaining <= Duration::from_millis(1);
        let (failure, mismatch) = match attempt {
            Ok(result) => match expect
                .into_iter()
                .flatten()
                .find(|(alias, expected)| result["values"].get(*alias) != Some(*expected))
            {
                None => return Ok(result),
                Some((alias, expected)) => (
                    error(
                        "STEP.CHECK_FAILED",
                        format!("field {alias} did not match the expected value"),
                    ),
                    Some((alias.clone(), expected.clone())),
                ),
            },
            Err(failure)
                if matches!(
                    failure.code.as_str(),
                    "CONTROL.NOT_FOUND" | "DRIVER.NOT_FOUND"
                ) =>
            {
                (failure, None)
            }
            Err(failure)
                if check_expired
                    && matches!(failure.code.as_str(), "CONTROL.TIMEOUT" | "STEP.TIMEOUT") =>
            {
                return Err(match last_observation_error {
                    Some(last) => expired(last, &last_mismatch),
                    None => failure,
                });
            }
            Err(failure) => return Err(failure),
        };
        if within.is_none() || remaining <= Duration::from_millis(1) {
            return Err(expired(failure, &mismatch));
        }
        sleep(remaining.min(Duration::from_millis(100)));
        if time_left().is_zero() {
            return Err(expired(failure, &mismatch));
        }
        last_observation_error = Some(failure);
        last_mismatch = mismatch;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::Cell;

    #[test]
    fn read_deadline_preserves_the_last_observed_mismatch() {
        let ms = Duration::from_millis;
        let within = ms(300);
        let expect = BTreeMap::from([("billed".into(), json!("expected"))]);
        let snapshot = || Ok(json!({"values": {"billed": "Save"}}));
        let fail = |code| Err(error(code, "fixture observation failed"));

        // Each reply specifies how much of the budget its read consumed.
        let run = |timeout: Duration, replies: Vec<(Duration, Result<Value>)>, wake_delay| {
            let remaining = Cell::new(within.min(timeout));
            let advance = |by| remaining.set(remaining.get().saturating_sub(by));
            let mut replies = replies.into_iter();
            let err = poll(
                Some(&expect),
                Some(within),
                timeout,
                || {
                    let (elapsed, reply) = replies.next().unwrap_or_else(|| {
                        panic!(
                            "unexpected additional read with {:?} remaining",
                            remaining.get()
                        )
                    });
                    advance(elapsed);
                    reply
                },
                || remaining.get(),
                |interval| advance(interval + wake_delay),
                // Marks which field the receipt would name.
                |failure, mismatch| match mismatch {
                    Some((alias, _)) => failure.with_detail("expired_field", json!(alias)),
                    None => failure,
                },
            )
            .unwrap_err();
            assert!(
                replies.as_slice().is_empty(),
                "pending {:?}, got {err:?}",
                replies.as_slice()
            );
            err
        };
        let timeout = ms(2000);
        let mismatch = run(
            timeout,
            vec![(ms(0), snapshot()), (ms(199), fail("CONTROL.TIMEOUT"))],
            ms(0),
        );
        assert_eq!(mismatch.code, "STEP.CHECK_FAILED", "{mismatch:?}");
        assert_eq!(
            mismatch.message,
            "field billed did not match the expected value"
        );
        assert_eq!(mismatch.details["expired_field"], "billed");

        // A late wake exhausts the check window before the next read starts.
        let late = run(timeout, vec![(ms(0), snapshot())], ms(200));
        assert_eq!(late.details["expired_field"], "billed");
        assert_eq!((late.code, late.message), (mismatch.code, mismatch.message));

        for (budget, replies, code) in [
            (
                timeout,
                vec![(within, fail("CONTROL.TIMEOUT"))],
                "CONTROL.TIMEOUT",
            ),
            (
                timeout,
                vec![(ms(0), snapshot()), (ms(0), fail("CONTROL.TIMEOUT"))],
                "CONTROL.TIMEOUT",
            ),
            (
                timeout,
                vec![(ms(0), snapshot()), (ms(200), fail("BROWSER.CDP_ERROR"))],
                "BROWSER.CDP_ERROR",
            ),
            (
                ms(225),
                vec![(ms(0), snapshot()), (ms(125), fail("CONTROL.TIMEOUT"))],
                "CONTROL.TIMEOUT",
            ),
        ] {
            let err = run(budget, replies, ms(0));
            assert_eq!(err.code, code, "{err:?}");
            assert!(err.details.get("expired_field").is_none(), "{err:?}");
        }
    }
}
