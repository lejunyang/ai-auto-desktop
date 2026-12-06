use super::*;
use aad_platform::input_timing::{StrokeRole, TypingPlan};

#[derive(Clone)]
pub(super) struct TextState {
    text: String,
    caret: i32,
    selections: i32,
}

pub(super) struct TypoProof {
    base: TextState,
}

fn unavailable() -> AutomationError {
    driver_error("DRIVER.INVALID_REQUEST", "typo_correction requires a provable ordinary single-line editable field without selection or composition")
}

/// Read the selection count through the interface's real method name.
///
/// `atspi-proxies` 0.11 derives `GetNselections` from the Rust method name, but
/// the AT-SPI `org.a11y.atspi.Text` interface defines `GetNSelections`. Calling
/// the generated helper fails with `UnknownMethod` on GTK and other toolkits,
/// so the correction proof could never read the selection state.
async fn n_selections(proxy: &TextProxy<'_>) -> zbus::Result<i32> {
    proxy.inner().call("GetNSelections", &()).await
}

fn ordinary(role: atspi::Role, states: atspi::StateSet, interfaces: atspi::InterfaceSet) -> bool {
    role != atspi::Role::PasswordText
        && interfaces.contains(Interface::Text)
        && interfaces.contains(Interface::EditableText)
        && [
            State::Editable,
            State::Focused,
            State::Enabled,
            State::Sensitive,
        ]
        .into_iter()
        .all(|state| states.contains(state))
        && !states.contains(State::Defunct)
        && states.contains(State::SingleLine)
        && !states.contains(State::MultiLine)
}

impl TypoProof {
    pub(super) fn mismatch(
        &self,
        plan: &TypingPlan,
        index: usize,
        state: &TextState,
    ) -> Option<anchored_helper::ProofMismatch> {
        let mut inserted = Vec::new();
        for stroke in plan.strokes.iter().take(index) {
            if stroke.role == StrokeRole::Backspace {
                inserted.pop();
            } else {
                inserted.push(stroke.ch);
            }
        }
        let base: Vec<_> = self.base.text.chars().collect();
        let caret = self.base.caret as usize;
        let expected: String = base[..caret]
            .iter()
            .chain(&inserted)
            .chain(&base[caret..])
            .collect();
        if state.selections != self.base.selections {
            Some(anchored_helper::ProofMismatch::Selection)
        } else if state.text != expected {
            Some(anchored_helper::ProofMismatch::Text)
        } else if state.caret != self.base.caret + inserted.len() as i32 {
            Some(anchored_helper::ProofMismatch::Caret)
        } else {
            None
        }
    }
}

impl LinuxBackend {
    async fn check_typo_input_method(&self) -> Result<(), AutomationError> {
        let bus = zbus::Proxy::new(
            self.session_bus.inner(),
            DBUS_NAME,
            DBUS_PATH,
            DBUS_INTERFACE,
        )
        .await
        .map_err(|_| unavailable())?;
        let ibus: bool = bus
            .call("NameHasOwner", &("org.freedesktop.IBus",))
            .await
            .map_err(|_| unavailable())?;
        // IBus does not expose a target-bound preedit proof at this boundary.
        if ibus {
            return Err(unavailable());
        }
        let fcitx: bool = bus
            .call("NameHasOwner", &("org.fcitx.Fcitx5",))
            .await
            .map_err(|_| unavailable())?;
        if fcitx {
            let controller = zbus::Proxy::new(
                self.session_bus.inner(),
                "org.fcitx.Fcitx5",
                "/controller",
                "org.fcitx.Fcitx.Controller1",
            )
            .await
            .map_err(|_| unavailable())?;
            let method: String = controller
                .call("CurrentInputMethod", &())
                .await
                .map_err(|_| unavailable())?;
            if !method.starts_with("keyboard-") || method == "keyboard-" {
                return Err(unavailable());
            }
        }
        Ok(())
    }

    fn typing_state(
        &self,
        target: &NativeRef,
        deadline: Instant,
    ) -> Result<TextState, AutomationError> {
        self.bounded_keyboard_read(deadline, async {
            self.check_typo_input_method().await?;
            let accessible = self
                .accessible_async(target)
                .await
                .map_err(|_| unavailable())?;
            let role = accessible.get_role().await.map_err(|_| unavailable())?;
            let states = accessible.get_state().await.map_err(|_| unavailable())?;
            let interfaces = accessible
                .get_interfaces()
                .await
                .map_err(|_| unavailable())?;
            // Refuse protected or unproven fields before reading their contents.
            if states.contains(State::Defunct) {
                return Err(super::super::stale(
                    "observed accessibility element was removed",
                ));
            }
            if !ordinary(role, states, interfaces) {
                // A control that is no longer focused is a focus change, not an
                // unprovable target. Keep the distinction so cancellation and
                // focus loss are not reported as changed field content.
                if !states.contains(State::Focused) {
                    return Err(driver_error(
                        "DRIVER.FOCUS_LOST",
                        "the observed control lost keyboard focus",
                    )
                    .with_detail("cause", json!("focused_element_changed")));
                }
                return Err(unavailable());
            }
            let proxy = TextProxy::builder(self.connection.inner())
                .destination(target.bus_name.as_str())
                .and_then(|builder| builder.path(target.object_path.as_str()))
                .map_err(|_| unavailable())?
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .await
                .map_err(|_| unavailable())?;
            let count = proxy.character_count().await.map_err(|_| unavailable())?;
            let caret = proxy.caret_offset().await.map_err(|_| unavailable())?;
            let selections = n_selections(&proxy).await.map_err(|_| unavailable())?;
            if !(0..=MAX_FIELD_CHARS as i32).contains(&count) || !(0..=count).contains(&caret) {
                return Err(unavailable());
            }
            let text = proxy.get_text(0, count).await.map_err(|_| unavailable())?;
            // A selection is a provable state, not a read failure: it is
            // reported as a selection mismatch by the correction decision.
            // Only an unstable read is treated as unavailable.
            let newline = text.contains(['\n', '\r']);
            let mismatch = text.chars().count() != count as usize;
            let caret2 = proxy.caret_offset().await.map_err(|_| unavailable())?;
            let count2 = proxy.character_count().await.map_err(|_| unavailable())?;
            let selections2 = n_selections(&proxy).await.map_err(|_| unavailable())?;
            if newline
                || mismatch
                || caret2 != caret
                || count2 != count
                || selections2 != selections
            {
                return Err(unavailable());
            }
            Ok(TextState {
                text,
                caret,
                selections,
            })
        })
    }

    pub(super) fn prepare_typo_proof(
        &self,
        target: &NativeRef,
        deadline: Instant,
    ) -> Result<TypoProof, AutomationError> {
        let base = self.typing_state(
            target,
            deadline.min(Instant::now() + Duration::from_millis(150)),
        )?;
        // The baseline must start without a selection. Later selections are
        // evidence for the correction decision, not a read failure.
        if base.selections != 0 {
            return Err(unavailable());
        }
        Ok(TypoProof { base })
    }

    pub(super) fn verify_typo_proof(
        &self,
        proof: &TypoProof,
        target: &NativeRef,
        plan: &TypingPlan,
        index: usize,
        deadline: Instant,
    ) -> Result<anchored_helper::KeyboardDecision, AutomationError> {
        // Only the strokes that bracket the correction need the full text
        // read. Ordinary strokes keep the cheaper focus proof that runs after
        // this closure, so a long text does not pay for a read on every key.
        let role = plan.strokes[index].role;
        if index != 0
            && !matches!(
                role,
                StrokeRole::Typo | StrokeRole::Backspace | StrokeRole::Retype
            )
        {
            return Ok(anchored_helper::KeyboardDecision::Continue);
        }
        decide(proof, plan, index, self.typing_state(target, deadline))
    }
}

/// Turn one read of the target field into a correction decision.
///
/// A failed read keeps its own error (cancellation, deadline or focus loss).
/// Only a successfully read state can prove that the content, caret or
/// selection changed, and each of those keeps its own kind.
fn decide(
    proof: &TypoProof,
    plan: &TypingPlan,
    index: usize,
    current: Result<TextState, AutomationError>,
) -> Result<anchored_helper::KeyboardDecision, AutomationError> {
    let role = plan.strokes[index].role;
    if index != 0
        && !matches!(
            role,
            StrokeRole::Typo | StrokeRole::Backspace | StrokeRole::Retype
        )
    {
        return Ok(anchored_helper::KeyboardDecision::Continue);
    }
    let state = current?;
    match (role, proof.mismatch(plan, index, &state)) {
        (StrokeRole::Typo | StrokeRole::Backspace, None) => {
            Ok(anchored_helper::KeyboardDecision::Go)
        }
        (StrokeRole::Typo | StrokeRole::Backspace, Some(mismatch)) => {
            Ok(anchored_helper::KeyboardDecision::Stop(mismatch))
        }
        (_, None) => Ok(anchored_helper::KeyboardDecision::Continue),
        (_, Some(mismatch)) => Err(driver_error(
            "DRIVER.CORRECTION_PROOF_FAILED",
            "typing stopped because the field text or insertion point changed",
        )
        .with_detail("mutation_kind", json!(mismatch.as_str()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aad_platform::input_timing::{plan_typing, TypingRequest};

    #[test]
    fn correction_proves_the_full_field_caret_and_empty_selection_before_deleting() {
        let chars: Vec<_> = "AaLLoo!!, .? Zz".chars().collect();
        let plan = plan_typing(TypingRequest {
            chars: &chars,
            seed: 18,
            speed: 1.0,
            typo: true,
        })
        .unwrap();
        let typo = plan.typo_index.unwrap();
        let proof = TypoProof {
            base: TextState {
                text: "leftRIGHT".into(),
                caret: 4,
                selections: 0,
            },
        };
        assert_eq!(proof.mismatch(&plan, 0, &proof.base), None);
        let inserted: String = plan.strokes[..typo + 1]
            .iter()
            .map(|stroke| stroke.ch)
            .collect();
        let mut current = TextState {
            text: format!("left{inserted}RIGHT"),
            caret: 4 + (typo + 1) as i32,
            selections: 0,
        };
        assert_eq!(proof.mismatch(&plan, typo + 1, &current), None);
        current.caret -= 1;
        assert_eq!(
            proof.mismatch(&plan, typo + 1, &current),
            Some(anchored_helper::ProofMismatch::Caret)
        );
        current.caret += 1;
        current.selections = 1;
        assert_eq!(
            proof.mismatch(&plan, typo + 1, &current),
            Some(anchored_helper::ProofMismatch::Selection)
        );
        current.selections = 0;
        current.text.push('!');
        assert_eq!(
            proof.mismatch(&plan, typo + 1, &current),
            Some(anchored_helper::ProofMismatch::Text)
        );
        let correct_prefix: String = plan.strokes[..typo]
            .iter()
            .map(|stroke| stroke.ch)
            .collect();
        let after_backspace = TextState {
            text: format!("left{correct_prefix}RIGHT"),
            caret: 4 + typo as i32,
            selections: 0,
        };
        assert_eq!(proof.mismatch(&plan, typo + 2, &after_backspace), None);
        let final_state = TextState {
            text: format!("left{}RIGHT", chars.iter().collect::<String>()),
            caret: 4 + chars.len() as i32,
            selections: 0,
        };
        assert_eq!(
            proof.mismatch(&plan, plan.strokes.len(), &final_state),
            None
        );
    }

    #[test]
    fn correction_decisions_name_the_changed_part_and_keep_read_errors() {
        let chars: Vec<_> = "AaLLoo!!, .? Zz".chars().collect();
        let plan = plan_typing(TypingRequest {
            chars: &chars,
            seed: 18,
            speed: 1.0,
            typo: true,
        })
        .unwrap();
        let typo = plan.typo_index.unwrap();
        let proof = TypoProof {
            base: TextState {
                text: "leftRIGHT".into(),
                caret: 4,
                selections: 0,
            },
        };
        let inserted: String = plan.strokes[..typo + 1]
            .iter()
            .map(|stroke| stroke.ch)
            .collect();
        let base = TextState {
            text: format!("left{inserted}RIGHT"),
            caret: 4 + (typo + 1) as i32,
            selections: 0,
        };
        let stop = |state| decide(&proof, &plan, typo + 1, Ok(state));
        assert!(matches!(
            stop(base.clone()),
            Ok(anchored_helper::KeyboardDecision::Go)
        ));
        // Retype proves the corrected state; its mismatch is an error rather
        // than another authorization byte.
        let retype = decide(&proof, &plan, typo + 2, Ok(TextState { ..base.clone() }));
        assert_eq!(retype.unwrap_err().details["mutation_kind"], "text");
        // The Typo stroke authorizes the typo key; the Backspace stroke proves
        // the same field immediately before deleting.
        let mut changed = TextState { ..base.clone() };
        changed.caret -= 1;
        assert!(matches!(
            stop(changed.clone()),
            Ok(anchored_helper::KeyboardDecision::Stop(
                anchored_helper::ProofMismatch::Caret
            ))
        ));
        changed.caret += 1;
        changed.selections = 1;
        assert!(matches!(
            stop(changed.clone()),
            Ok(anchored_helper::KeyboardDecision::Stop(
                anchored_helper::ProofMismatch::Selection
            ))
        ));
        changed.selections = 0;
        changed.text.push('!');
        assert!(matches!(
            stop(changed.clone()),
            Ok(anchored_helper::KeyboardDecision::Stop(
                anchored_helper::ProofMismatch::Text
            ))
        ));
        // A read that failed keeps its own cancellation, deadline or focus
        // error instead of being reported as changed field content.
        for code in ["DRIVER.CANCELLED", "DRIVER.TIMEOUT", "DRIVER.FOCUS_LOST"] {
            let error = decide(
                &proof,
                &plan,
                typo + 1,
                Err(driver_error(code, "read failed")),
            )
            .unwrap_err();
            assert_eq!(error.code, code);
            assert!(
                error.details.get("mutation_kind").is_none(),
                "{:?}",
                error.details
            );
        }
    }

    #[test]
    fn correction_requires_plain_editable_single_line_text_interfaces() {
        let states: atspi::StateSet = [
            State::Editable,
            State::Focused,
            State::Enabled,
            State::Sensitive,
            State::SingleLine,
        ]
        .into_iter()
        .collect();
        let interfaces: atspi::InterfaceSet = [Interface::Text, Interface::EditableText]
            .into_iter()
            .collect();
        assert!(ordinary(atspi::Role::Entry, states, interfaces));
        assert!(!ordinary(atspi::Role::PasswordText, states, interfaces));
        assert!(!ordinary(
            atspi::Role::Entry,
            states,
            [Interface::Text].into_iter().collect()
        ));
        let multiline: atspi::StateSet = [
            State::Editable,
            State::Focused,
            State::Enabled,
            State::Sensitive,
            State::MultiLine,
        ]
        .into_iter()
        .collect();
        assert!(!ordinary(atspi::Role::Entry, multiline, interfaces));
        for extra in [vec![], vec![State::SingleLine, State::MultiLine]] {
            let uncertain: atspi::StateSet = [
                State::Editable,
                State::Focused,
                State::Enabled,
                State::Sensitive,
            ]
            .into_iter()
            .chain(extra)
            .collect();
            assert!(!ordinary(atspi::Role::Entry, uncertain, interfaces));
        }
    }
}
