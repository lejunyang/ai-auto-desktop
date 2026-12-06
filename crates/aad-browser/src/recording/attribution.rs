//! Decide which recorded action, if any, a request belongs to.
//!
//! The decision is evidence-based and deliberately conservative: a request is
//! only assigned to a step when a same-document intent and a script initiator
//! agree inside a bounded time window. Time proximity alone yields a candidate,
//! never an assignment, and unresolved cross-frame or clock cases stay visible.

use super::clock::ClockEvidence;
use serde_json::{json, Value};

/// Requests this soon after an intent may belong to it without async evidence.
pub const SHORT_WINDOW_MS: f64 = 250.0;
/// Requests after an intent may belong to it when an async parent chain exists.
pub const ASYNC_WINDOW_MS: f64 = 2_000.0;
/// How many candidate actions an attribution reports before truncating.
pub const MAX_CANDIDATES: usize = 8;
/// The attribution policy this recording was decided under.
pub const POLICY_VERSION: &str = "action-window-1";

/// One request's facts, already mapped onto the recorder timeline.
pub struct Facts<'a> {
    pub request_ref: &'a str,
    pub frame_id: &'a str,
    pub lo_ms: f64,
    pub hi_ms: f64,
    /// The initiator is a script and a stack was captured.
    pub script: bool,
    /// The captured stack resolved at least one async parent.
    pub async_chain: bool,
    /// The frame that executed the top script stack frame, when the recorder
    /// could trace scriptId -> execution context -> frame.
    pub stack_frame: Option<String>,
    pub gesture: bool,
    /// The same stack fingerprint already repeated in this recording.
    pub background: bool,
    /// The request was raised from a timer callback (`setTimeout` and friends).
    /// The callback's scheduling site does not name which action started the
    /// timer, so a timer is not, by itself, evidence of an action instance.
    pub timer: bool,
    /// The request's own initiator was dispatched from a cross-window message
    /// handler (its async parent names `postMessage`). Only such a request can
    /// be explained by a message receipt; a click handler that happens to run
    /// near a message is not message-triggered.
    pub message_dispatch: bool,
    /// The frame that executed the top call frame of the request's own
    /// `postMessage` parent stack, i.e. the window that actually posted the
    /// message. `None` means the sending frame could not be verified, so a
    /// nearby receipt cannot be tied to this dispatch. When this equals the
    /// request frame the message was a self-post, not cross-window evidence.
    pub message_sender_frame: Option<String>,
    /// Cross-frame message receipts that arrived just before this request.
    pub message: Option<MessageEvidence>,
    /// The request's own source time, mapping status and evidence version.
    pub clock: ClockEvidence,
    pub evidence: Vec<String>,
}

/// The sending side of the cross-window message receipts that could explain a
/// request. `sources` holds the distinct same-origin sender document ids; a
/// `None` element means the sender was cross-origin, so its identity could not
/// be verified.
pub struct MessageEvidence {
    /// The specific receipt the decision used, so a positive result cites the
    /// message dispatch it relied on instead of only a receive time.
    pub reference: String,
    pub sources: Vec<Option<String>>,
    /// When the receipt was delivered, on the recorder timeline.
    pub at_ms: f64,
}

/// One intent that could explain the request.
pub struct Candidate {
    pub intent_ref: String,
    pub step_id: Option<u64>,
    pub frame_id: String,
    /// The document that ran the action, when the recorder knows it. A
    /// cross-frame message can only be matched to a candidate from the sending
    /// document.
    pub document_id: Option<String>,
    /// Where the intent locates on the recorder timeline. When the clock could
    /// not be mapped this is only a locator, never a trusted interval.
    pub lo_ms: f64,
    pub hi_ms: f64,
    /// The intent's source time, mapping status, evidence version and sample.
    /// Only a mapped clock may support an assignment; the rest are kept as
    /// candidates with a `clock_*` reason.
    pub clock: ClockEvidence,
}

impl Candidate {
    fn same_frame(&self, facts: &Facts) -> bool {
        self.frame_id == facts.frame_id
    }
}

/// Build the attribution value for one request.
pub fn decide(facts: &Facts, candidates: &[Candidate]) -> Value {
    let window = if facts.async_chain {
        ASYNC_WINDOW_MS
    } else {
        SHORT_WINDOW_MS
    };
    let mut matched: Vec<&Candidate> = candidates
        .iter()
        .filter(|c| {
            // A candidate whose own clock could not be mapped is located only
            // by the recorder's arrival stamp, which lags the browser event time
            // by up to the clock precision floor. Allow that much before the
            // locator so a synchronous request still names the failed intent;
            // an unmapped clock can never assign, so this only keeps the
            // failure reason visible.
            let lag = if c.clock.is_mapped() {
                0.0
            } else {
                super::clock::PRECISION_FLOOR_MS
            };
            facts.hi_ms >= c.lo_ms - lag && facts.lo_ms <= c.hi_ms + window
        })
        .collect();
    // Same-frame candidates are the strongest; report them first.
    matched.sort_by_key(|c| !c.same_frame(facts));
    let total = matched.len();
    matched.truncate(MAX_CANDIDATES);
    let candidates_json: Vec<Value> = matched
        .iter()
        .map(|c| {
            json!({
                "intent_ref": c.intent_ref,
                "step_id": c.step_id,
                "frame_id": c.frame_id,
                "document_id": c.document_id,
                "clock": c.clock.to_json(),
                "reasons": if c.same_frame(facts) { vec!["same_frame"] } else { vec!["cross_frame"] }
            })
        })
        .collect();
    let build = |state: &str, step: Option<u64>, confidence: &str, reasons: Vec<String>| {
        json!({
            "schema":1,
            "request_ref":facts.request_ref,
            "state":state,
            "step_id":step,
            "confidence":confidence,
            "reasons":reasons,
            "candidates":candidates_json,
            "candidates_total":total,
            "candidates_truncated":total > MAX_CANDIDATES,
            "evidence_refs":facts.evidence,
            "request_clock":facts.clock.to_json(),
            "policy_version":POLICY_VERSION,
            "revision":1,
            "final":false
        })
    };
    // An intent whose own clock could not be mapped is a candidate locator, not
    // trusted evidence. Never assign on it; keep it visible with the reason.
    let clock_reason = |clock: &ClockEvidence| format!("clock_{}", clock.status.as_str());
    if matched.is_empty() {
        let reason = if facts.background {
            "background_or_timer"
        } else {
            "no_action_in_window"
        };
        return build("unassigned", None, "none", vec![reason.to_string()]);
    }
    // A call site already repeating before any action is background work even
    // when it happens to fall inside an action's time window.
    if facts.background {
        return build(
            "unassigned",
            None,
            "none",
            vec!["background_or_timer".to_string()],
        );
    }
    // A timer callback's scheduling site does not identify which action started
    // it. Existence of a script stack is therefore not enough: the same timer
    // could have been scheduled before the action or by unrelated code. Keep it
    // unassigned here; a verified polling root may still link it to the request
    // that started the polling.
    if facts.timer {
        return build(
            "unassigned",
            None,
            "low",
            vec!["timer_initiator".to_string()],
        );
    }
    // A cross-frame message can only explain a request whose own initiator was
    // dispatched from a message handler. The request's async parent naming
    // `postMessage` is that evidence; a click handler that merely runs near a
    // message is not message-triggered and must let the action paths decide.
    // Residual user activation after a click does not turn a message-dispatched
    // request into a click request, so gesture alone is not a conflict.
    //
    // `postMessage` also describes a window posting to itself, so the parent
    // name alone does not prove a cross-window sender. The frame that ran the
    // postMessage call is the sending window: when it is the request's own
    // frame this was a self-message and any nearby cross-window receipt is
    // unrelated; when it cannot be resolved the receipt cannot be tied to this
    // dispatch either.
    if facts.message_dispatch && facts.message_sender_frame.as_deref() != Some(facts.frame_id) {
        if let Some(message) = facts.message.as_ref() {
            let with_message = |mut value: Value| {
                value["message_ref"] = json!(message.reference);
                value["message_at_ms"] = json!(message.at_ms);
                value
            };
            let sender = match message.sources.as_slice() {
                [Some(document)] => Some(document.as_str()),
                _ => None,
            };
            let Some(sender) = sender else {
                return with_message(build(
                    "ambiguous",
                    None,
                    "low",
                    vec!["message_source_unverified".to_string()],
                ));
            };
            // The request's own postMessage parent stack must name the sending
            // frame; without it the nearby receipt is not this dispatch.
            let Some(sender_frame) = facts.message_sender_frame.as_deref() else {
                return with_message(build(
                    "ambiguous",
                    None,
                    "low",
                    vec!["message_sender_unverified".to_string()],
                ));
            };
            let by_sender: Vec<&&Candidate> = matched
                .iter()
                .filter(|candidate| {
                    candidate.frame_id == sender_frame
                        && candidate.document_id.as_deref() == Some(sender)
                })
                .collect();
            return with_message(match by_sender.as_slice() {
                [only] => match only.step_id {
                    Some(step) if only.clock.is_mapped() => {
                        let reasons = vec![
                            "cross_frame".to_string(),
                            "message_receipt".to_string(),
                            "unique_intent".to_string(),
                        ];
                        build("assigned", Some(step), "medium", reasons)
                    }
                    Some(_) => build("unassigned", None, "low", vec![clock_reason(&only.clock)]),
                    None => build(
                        "unassigned",
                        None,
                        "low",
                        vec!["intent_not_completed".to_string()],
                    ),
                },
                [] => build(
                    "ambiguous",
                    None,
                    "low",
                    vec!["message_sender_not_an_action".to_string()],
                ),
                _ => build(
                    "ambiguous",
                    None,
                    "low",
                    vec!["message_multiple_actions".to_string()],
                ),
            });
        }
    }
    // The recorder traced the top script frame to a different document than
    // the request frame. That is direct evidence of which action ran the code,
    // so check it before the same-frame shortcut, which would otherwise pick an
    // earlier action that merely shares the request's document.
    if let Some(stack_frame) = facts.stack_frame.as_deref() {
        if stack_frame != facts.frame_id {
            let by_stack: Vec<&&Candidate> = matched
                .iter()
                .filter(|c| c.frame_id == stack_frame)
                .collect();
            return match by_stack.as_slice() {
                [only] => match only.step_id {
                    Some(step) if only.clock.is_mapped() => {
                        let mut reasons = vec![
                            "cross_frame".to_string(),
                            "stack_context".to_string(),
                            "within_window".to_string(),
                        ];
                        if facts.gesture {
                            reasons.push("user_gesture".to_string());
                        }
                        build("assigned", Some(step), "medium", reasons)
                    }
                    Some(_) => build("unassigned", None, "low", vec![clock_reason(&only.clock)]),
                    None => build(
                        "unassigned",
                        None,
                        "low",
                        vec!["intent_not_completed".to_string()],
                    ),
                },
                [] => build(
                    "ambiguous",
                    None,
                    "low",
                    vec!["cross_frame_stack_no_action".to_string()],
                ),
                _ => build(
                    "ambiguous",
                    None,
                    "low",
                    vec!["cross_frame_multiple_actions".to_string()],
                ),
            };
        }
    }
    let same: Vec<&&Candidate> = matched.iter().filter(|c| c.same_frame(facts)).collect();
    if !same.is_empty() {
        if same.len() > 1 {
            return build(
                "ambiguous",
                None,
                "low",
                vec!["multiple_actions_in_window".to_string()],
            );
        }
        let chosen = same[0];
        let Some(step) = chosen.step_id else {
            return build(
                "unassigned",
                None,
                "low",
                vec!["intent_not_completed".to_string()],
            );
        };
        if !chosen.clock.is_mapped() {
            return build("unassigned", None, "low", vec![clock_reason(&chosen.clock)]);
        }
        if facts.script && !facts.background {
            let mut reasons = vec![
                "same_frame".to_string(),
                "script_stack".to_string(),
                "within_window".to_string(),
            ];
            if facts.gesture {
                reasons.push("user_gesture".to_string());
            }
            return build("assigned", Some(step), "medium", reasons);
        }
        return build(
            "unassigned",
            None,
            "low",
            vec!["time_only_no_stack".to_string()],
        );
    }
    build(
        "ambiguous",
        None,
        "low",
        vec!["cross_frame_evidence_missing".to_string()],
    )
}

/// An attribution that inherits from the request that triggered this one
/// (preflight, redirect) without raising its confidence.
pub fn inherit(root: &Value, facts: &Facts) -> Value {
    let step = root["step_id"].as_u64();
    json!({
        "schema":1,
        "request_ref":facts.request_ref,
        "state":if step.is_some() {"assigned"} else {"unassigned"},
        "step_id":step,
        "confidence":if step.is_some() {"medium"} else {"none"},
        "reasons":["initiator_request"],
        "candidates":[],
        "candidates_total":0,
        "candidates_truncated":false,
        "evidence_refs":facts.evidence,
        "request_clock":facts.clock.to_json(),
        "root_request_ref":root["request_ref"],
        "policy_version":POLICY_VERSION,
        "revision":1,
        "final":false
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mapped_clock(lo: f64, hi: f64) -> ClockEvidence {
        ClockEvidence {
            source: super::super::clock::ClockSource::Performance,
            source_identity: "perf::doc".into(),
            source_ms: lo,
            status: super::super::clock::ClockStatus::Mapped,
            version: 1,
            sample_ref: Some("clock-1".into()),
            interval: Some(super::super::clock::MappedTime {
                lo_ms: lo,
                hi_ms: hi,
            }),
        }
    }
    fn unmapped_clock(status: super::super::clock::ClockStatus) -> ClockEvidence {
        ClockEvidence {
            source: super::super::clock::ClockSource::Performance,
            source_identity: "perf::doc".into(),
            source_ms: 0.0,
            status,
            version: 1,
            sample_ref: Some("clock-1".into()),
            interval: None,
        }
    }
    fn facts<'a>(frame: &'a str, lo: f64, hi: f64) -> Facts<'a> {
        Facts {
            request_ref: "req-1",
            frame_id: frame,
            lo_ms: lo,
            hi_ms: hi,
            script: true,
            async_chain: false,
            stack_frame: None,
            gesture: true,
            background: false,
            timer: false,
            message_dispatch: false,
            message_sender_frame: None,
            message: None,
            clock: mapped_clock(lo, hi),
            evidence: vec!["stack-1".into()],
        }
    }
    fn candidate(intent: &str, frame: &str, lo: f64, hi: f64, step: Option<u64>) -> Candidate {
        Candidate {
            intent_ref: intent.into(),
            step_id: step,
            frame_id: frame.into(),
            document_id: None,
            lo_ms: lo,
            hi_ms: hi,
            clock: mapped_clock(lo, hi),
        }
    }
    fn candidate_in_document(
        intent: &str,
        frame: &str,
        document: &str,
        lo: f64,
        hi: f64,
        step: Option<u64>,
    ) -> Candidate {
        Candidate {
            document_id: Some(document.into()),
            ..candidate(intent, frame, lo, hi, step)
        }
    }
    fn candidate_with_clock(
        intent: &str,
        frame: &str,
        lo: f64,
        hi: f64,
        step: Option<u64>,
        clock: ClockEvidence,
    ) -> Candidate {
        Candidate {
            clock,
            ..candidate(intent, frame, lo, hi, step)
        }
    }

    #[test]
    fn a_unique_same_frame_script_request_is_assigned_medium() {
        let f = facts("frame-a", 1_000.0, 1_010.0);
        let c = [candidate("intent-1", "frame-a", 900.0, 950.0, Some(2))];
        let a = decide(&f, &c);
        assert_eq!(a["state"], "assigned");
        assert_eq!(a["step_id"], 2);
        assert_eq!(a["confidence"], "medium");
    }

    #[test]
    fn time_proximity_without_a_script_stack_is_only_a_candidate() {
        let mut f = facts("frame-a", 1_000.0, 1_010.0);
        f.script = false;
        let c = [candidate("intent-1", "frame-a", 900.0, 950.0, Some(2))];
        let a = decide(&f, &c);
        assert_eq!(a["state"], "unassigned");
        assert_eq!(a["confidence"], "low");
        assert_eq!(a["candidates"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn two_actions_in_the_window_are_ambiguous() {
        let f = facts("frame-a", 1_000.0, 1_010.0);
        let c = [
            candidate("intent-1", "frame-a", 900.0, 950.0, Some(2)),
            candidate("intent-2", "frame-a", 980.0, 990.0, Some(3)),
        ];
        let a = decide(&f, &c);
        assert_eq!(a["state"], "ambiguous");
        assert_eq!(a["step_id"], Value::Null);
    }

    #[test]
    fn a_request_outside_the_window_is_unassigned() {
        let f = facts("frame-a", 5_000.0, 5_010.0);
        let c = [candidate("intent-1", "frame-a", 900.0, 950.0, Some(2))];
        let a = decide(&f, &c);
        assert_eq!(a["state"], "unassigned");
        assert_eq!(a["reasons"][0], "no_action_in_window");
    }

    #[test]
    fn cross_frame_needs_a_message_receipt() {
        let mut f = facts("main", 1_000.0, 1_010.0);
        let c = [candidate_in_document(
            "intent-1",
            "iframe",
            "doc-a",
            900.0,
            950.0,
            Some(2),
        )];
        let a = decide(&f, &c);
        assert_eq!(a["state"], "ambiguous");
        // The request's own initiator is a message dispatch, so the receipt can
        // explain it.
        f.message_dispatch = true;
        f.message_sender_frame = Some("iframe".into());
        f.gesture = false;
        f.message = Some(MessageEvidence {
            reference: "message-1".into(),
            sources: vec![Some("doc-a".into())],
            at_ms: 960.0,
        });
        let a = decide(&f, &c);
        assert_eq!(a["state"], "assigned");
        assert_eq!(a["step_id"], 2);
        assert_eq!(a["message_ref"], "message-1");
    }

    #[test]
    fn a_message_from_an_unverifiable_sender_stays_ambiguous() {
        // Cross-origin senders cannot expose their document id, so a unique
        // cross-frame candidate is still not proof that this action sent it.
        let mut f = facts("main", 1_000.0, 1_010.0);
        f.message_dispatch = true;
        f.gesture = false;
        f.message = Some(MessageEvidence {
            reference: "message-1".into(),
            sources: vec![None],
            at_ms: 960.0,
        });
        let c = [candidate_in_document(
            "intent-a",
            "iframe-a",
            "doc-a",
            900.0,
            950.0,
            Some(2),
        )];
        let a = decide(&f, &c);
        assert_eq!(a["state"], "ambiguous");
        assert_eq!(a["step_id"], Value::Null);
        assert!(a["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("message_source_unverified")));
    }

    #[test]
    fn a_message_from_another_frame_does_not_land_on_the_unique_candidate() {
        // A is clicked, but the message that triggered the main-document fetch
        // came from B. A shared time window must not hand the request to A.
        let mut f = facts("main", 1_000.0, 1_010.0);
        f.message_dispatch = true;
        f.message_sender_frame = Some("iframe-b".into());
        f.gesture = false;
        f.message = Some(MessageEvidence {
            reference: "message-1".into(),
            sources: vec![Some("doc-b".into())],
            at_ms: 960.0,
        });
        let c = [candidate_in_document(
            "intent-a",
            "iframe-a",
            "doc-a",
            900.0,
            950.0,
            Some(2),
        )];
        let a = decide(&f, &c);
        assert_eq!(a["state"], "ambiguous");
        assert_eq!(a["step_id"], Value::Null);
        assert!(a["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("message_sender_not_an_action")));
    }

    #[test]
    fn a_message_does_not_let_the_same_frame_shortcut_steal_the_request() {
        // The request is in the main document and a main-document click is
        // recent, but the message that explains it came from an iframe. The
        // time-only same-frame shortcut must not win over the sender evidence.
        let mut f = facts("main", 1_000.0, 1_010.0);
        f.message_dispatch = true;
        f.message_sender_frame = Some("iframe-b".into());
        f.gesture = false;
        f.message = Some(MessageEvidence {
            reference: "message-1".into(),
            sources: vec![Some("doc-b".into())],
            at_ms: 960.0,
        });
        let c = [candidate_in_document(
            "intent-main",
            "main",
            "doc-main",
            900.0,
            950.0,
            Some(2),
        )];
        let a = decide(&f, &c);
        assert_eq!(a["state"], "ambiguous");
        assert_eq!(a["step_id"], Value::Null);
    }

    #[test]
    fn a_message_that_only_updates_the_ui_does_not_steal_a_click_request() {
        // An iframe B posts a message that only updates the UI, then the user
        // clicks a main-document button whose own handler fetches. The request's
        // initiator is the click, not a message dispatch, so the nearby receipt
        // is noise and the click keeps the request.
        let mut f = facts("main", 1_000.0, 1_010.0);
        f.message = Some(MessageEvidence {
            reference: "message-1".into(),
            sources: vec![Some("doc-b".into())],
            at_ms: 800.0,
        });
        let c = [candidate_in_document(
            "intent-main",
            "main",
            "doc-main",
            900.0,
            950.0,
            Some(2),
        )];
        let a = decide(&f, &c);
        assert_eq!(a["state"], "assigned");
        assert_eq!(a["step_id"], 2);
        assert!(a["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("user_gesture")));
    }

    #[test]
    fn a_click_request_is_not_taken_by_a_competing_sender_action() {
        // B is clicked and posts a message that only updates the UI; the user
        // holds the main save button and releases it, and the main click
        // handler fetches. Both B and the main button are in the request window
        // and the message arrives after the main intent, but the request's own
        // initiator is the main click, so the message must not hand it to B.
        for message_at in [980.0_f64, 1_002.0] {
            let mut f = facts("main", 1_006.0, 1_007.0);
            f.stack_frame = Some("main".into());
            f.message = Some(MessageEvidence {
                reference: "message-9".into(),
                sources: vec![Some("doc-b".into())],
                at_ms: message_at,
            });
            let c = [
                candidate_in_document("intent-b", "iframe-b", "doc-b", 900.0, 905.0, Some(2)),
                candidate_in_document("intent-main", "main", "doc-main", 1_000.0, 1_005.0, Some(3)),
            ];
            let a = decide(&f, &c);
            assert_eq!(a["state"], "assigned", "at {message_at}");
            assert_eq!(a["step_id"], 3, "at {message_at}");
            assert!(!a["reasons"]
                .as_array()
                .unwrap()
                .contains(&json!("message_receipt")));
            assert_eq!(a["candidates_total"], 2, "both actions stay visible");
        }
    }

    #[test]
    fn a_message_dispatched_request_names_the_sending_action() {
        // The request's own initiator is a postMessage dispatch and both the
        // sender (B) and a main button are in the window. The sender's action
        // is the only verifiable origin, so the decision names it and cites the
        // receipt it used.
        let mut f = facts("main", 1_006.0, 1_007.0);
        f.message_dispatch = true;
        f.message_sender_frame = Some("iframe-b".into());
        f.gesture = false;
        f.message = Some(MessageEvidence {
            reference: "message-7".into(),
            sources: vec![Some("doc-b".into())],
            at_ms: 1_002.0,
        });
        let c = [
            candidate_in_document("intent-b", "iframe-b", "doc-b", 900.0, 905.0, Some(2)),
            candidate_in_document("intent-main", "main", "doc-main", 1_000.0, 1_005.0, Some(3)),
        ];
        let a = decide(&f, &c);
        assert_eq!(a["state"], "assigned");
        assert_eq!(a["step_id"], 2);
        assert_eq!(a["message_ref"], "message-7");
        assert!(a["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("message_receipt")));
    }

    #[test]
    fn a_self_message_does_not_hand_the_request_to_a_nearby_iframe_action() {
        // The main button posts a message to its own window and the fetch runs
        // in that self-message handler. The request's own postMessage parent
        // stack top frame is the main document, so the nearby receipt from
        // iframe B cannot explain it; the main click keeps the request.
        let mut f = facts("main", 1_006.0, 1_007.0);
        f.stack_frame = Some("main".into());
        f.message_dispatch = true;
        f.message_sender_frame = Some("main".into());
        f.message = Some(MessageEvidence {
            reference: "message-b-ui-only".into(),
            sources: vec![Some("doc-b".into())],
            at_ms: 1_002.0,
        });
        let c = [
            candidate_in_document("intent-b", "iframe-b", "doc-b", 900.0, 905.0, Some(2)),
            candidate_in_document("intent-main", "main", "doc-main", 1_000.0, 1_005.0, Some(3)),
        ];
        let a = decide(&f, &c);
        assert_eq!(a["state"], "assigned");
        assert_eq!(a["step_id"], 3);
        assert!(!a["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("message_receipt")));
        assert_eq!(a["candidates_total"], 2, "both actions stay visible");
    }

    #[test]
    fn a_message_dispatch_without_a_verified_sender_frame_is_ambiguous() {
        // The request's own initiator names a postMessage parent, but the
        // sending frame could not be resolved (e.g. an OOPIF sender). A nearby
        // receipt from B must not be promoted to an assignment.
        let mut f = facts("main", 1_006.0, 1_007.0);
        f.message_dispatch = true;
        f.message_sender_frame = None;
        f.message = Some(MessageEvidence {
            reference: "message-b".into(),
            sources: vec![Some("doc-b".into())],
            at_ms: 1_002.0,
        });
        let c = [
            candidate_in_document("intent-b", "iframe-b", "doc-b", 900.0, 905.0, Some(2)),
            candidate_in_document("intent-main", "main", "doc-main", 1_000.0, 1_005.0, Some(3)),
        ];
        let a = decide(&f, &c);
        assert_eq!(a["state"], "ambiguous");
        assert_eq!(a["step_id"], Value::Null);
        assert!(a["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("message_sender_unverified")));
    }

    #[test]
    fn cross_frame_with_stack_context_is_assigned_medium() {
        let mut f = facts("main", 1_000.0, 1_010.0);
        f.stack_frame = Some("iframe".into());
        let c = [candidate("intent-1", "iframe", 900.0, 950.0, Some(2))];
        let a = decide(&f, &c);
        assert_eq!(a["state"], "assigned");
        assert_eq!(a["step_id"], 2);
        assert_eq!(a["confidence"], "medium");
        assert!(a["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("stack_context")));
    }

    #[test]
    fn cross_frame_with_two_stack_actions_is_ambiguous() {
        let mut f = facts("main", 1_000.0, 1_010.0);
        f.stack_frame = Some("iframe".into());
        let c = [
            candidate("intent-1", "iframe", 900.0, 950.0, Some(2)),
            candidate("intent-2", "iframe", 960.0, 990.0, Some(3)),
        ];
        let a = decide(&f, &c);
        assert_eq!(a["state"], "ambiguous");
        assert_eq!(a["step_id"], Value::Null);
    }

    #[test]
    fn a_fast_earlier_same_frame_click_does_not_steal_the_iframe_request() {
        // Click the main button, then click the iframe's submit within 250ms.
        // The request is sent by the main document but its top script frame is
        // the iframe, so the iframe action must win over the earlier main one.
        let mut f = facts("main", 1_000.0, 1_010.0);
        f.stack_frame = Some("iframe".into());
        let c = [
            candidate("intent-main", "main", 900.0, 950.0, Some(2)),
            candidate("intent-iframe", "iframe", 960.0, 990.0, Some(3)),
        ];
        let a = decide(&f, &c);
        assert_eq!(a["state"], "assigned");
        assert_eq!(a["step_id"], 3);
        assert!(a["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("cross_frame")));
    }

    #[test]
    fn a_stack_frame_without_a_matching_action_is_ambiguous_not_the_main_action() {
        let mut f = facts("main", 1_000.0, 1_010.0);
        f.stack_frame = Some("iframe".into());
        let c = [candidate("intent-main", "main", 900.0, 950.0, Some(2))];
        let a = decide(&f, &c);
        assert_eq!(a["state"], "ambiguous");
        assert_eq!(a["step_id"], Value::Null);
        assert_eq!(a["reasons"][0], "cross_frame_stack_no_action");
    }

    #[test]
    fn an_uncompleted_intent_never_assigns() {
        let f = facts("frame-a", 1_000.0, 1_010.0);
        let c = [candidate("intent-1", "frame-a", 900.0, 950.0, None)];
        let a = decide(&f, &c);
        assert_eq!(a["state"], "unassigned");
        assert_eq!(a["reasons"][0], "intent_not_completed");
    }

    #[test]
    fn a_background_call_site_inside_the_window_stays_unassigned() {
        let mut f = facts("frame-a", 1_000.0, 1_010.0);
        f.async_chain = true;
        f.background = true;
        let c = [candidate("intent-1", "frame-a", 900.0, 950.0, Some(2))];
        let a = decide(&f, &c);
        assert_eq!(a["state"], "unassigned");
        assert_eq!(a["step_id"], Value::Null);
        assert_eq!(a["reasons"][0], "background_or_timer");
    }

    #[test]
    fn a_timer_callback_inside_the_window_stays_unassigned() {
        // The first fire of a timer scheduled before the click has no
        // pre-action sample, so it is not classified as background. The timer
        // initiator still cannot tie it to this action instance.
        let mut f = facts("frame-a", 1_000.0, 1_010.0);
        f.async_chain = true;
        f.timer = true;
        let c = [candidate("intent-1", "frame-a", 900.0, 950.0, Some(2))];
        let a = decide(&f, &c);
        assert_eq!(a["state"], "unassigned");
        assert_eq!(a["step_id"], Value::Null);
        assert_eq!(a["reasons"][0], "timer_initiator");
    }

    #[test]
    fn a_timer_from_a_cross_frame_action_stays_unassigned() {
        let mut f = facts("main", 1_000.0, 1_010.0);
        f.timer = true;
        f.stack_frame = Some("iframe".into());
        let c = [candidate("intent-iframe", "iframe", 960.0, 990.0, Some(3))];
        let a = decide(&f, &c);
        assert_eq!(a["state"], "unassigned");
        assert_eq!(a["step_id"], Value::Null);
        assert_eq!(a["reasons"][0], "timer_initiator");
    }

    #[test]
    fn an_unmapped_intent_clock_cannot_assign_and_stays_a_candidate() {
        let f = facts("frame-a", 1_000.0, 1_010.0);
        let c = [candidate_with_clock(
            "intent-1",
            "frame-a",
            900.0,
            950.0,
            Some(2),
            unmapped_clock(super::super::clock::ClockStatus::Missing),
        )];
        let a = decide(&f, &c);
        assert_eq!(a["state"], "unassigned");
        assert_eq!(a["step_id"], Value::Null);
        assert_eq!(a["reasons"][0], "clock_missing");
        // The candidate is kept so the missing clock is traceable.
        assert_eq!(a["candidates"].as_array().unwrap().len(), 1);
        assert_eq!(a["candidates"][0]["clock"]["status"], "missing");
        assert_eq!(a["candidates"][0]["clock"]["version"], 1);
    }

    #[test]
    fn a_conflicting_intent_clock_cannot_assign() {
        let f = facts("frame-a", 1_000.0, 1_010.0);
        let c = [candidate_with_clock(
            "intent-1",
            "frame-a",
            900.0,
            950.0,
            Some(2),
            unmapped_clock(super::super::clock::ClockStatus::Conflict),
        )];
        let a = decide(&f, &c);
        assert_eq!(a["state"], "unassigned");
        assert_eq!(a["reasons"][0], "clock_conflict");
    }

    #[test]
    fn a_cross_frame_stack_action_with_an_unmapped_clock_cannot_assign() {
        let mut f = facts("main", 1_000.0, 1_010.0);
        f.stack_frame = Some("iframe".into());
        let c = [candidate_with_clock(
            "intent-iframe",
            "iframe",
            960.0,
            990.0,
            Some(3),
            unmapped_clock(super::super::clock::ClockStatus::Uncertain),
        )];
        let a = decide(&f, &c);
        assert_eq!(a["state"], "unassigned");
        assert_eq!(a["reasons"][0], "clock_uncertain");
    }

    #[test]
    fn an_unmapped_intent_locator_just_after_the_request_is_still_a_candidate() {
        // The recorder stamps an unmapped intent on arrival, which can lag the
        // browser event time by about a millisecond, so a synchronous request
        // can end just before the locator. It must still be reported as the
        // candidate that explains the request, with the clock failure reason.
        let f = facts("frame-a", 999.0, 1_000.0);
        let c = [candidate_with_clock(
            "intent-1",
            "frame-a",
            1_001.0,
            1_001.0,
            Some(2),
            unmapped_clock(super::super::clock::ClockStatus::Conflict),
        )];
        let a = decide(&f, &c);
        assert_eq!(a["state"], "unassigned");
        assert_eq!(a["reasons"][0], "clock_conflict");
        assert_eq!(a["candidates"].as_array().unwrap().len(), 1);
    }
}
