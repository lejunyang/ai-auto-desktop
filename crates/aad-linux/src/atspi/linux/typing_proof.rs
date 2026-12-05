use super::*;
use aad_platform::input_timing::{StrokeRole, TypingPlan};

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
    pub(super) fn matches(&self, plan: &TypingPlan, index: usize, state: &TextState) -> bool {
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
        state.selections == 0
            && state.caret == self.base.caret + inserted.len() as i32
            && state.text == expected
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
            if !ordinary(role, states, interfaces) {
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
            let selections = proxy.get_nselections().await.map_err(|_| unavailable())?;
            if !(0..=MAX_FIELD_CHARS as i32).contains(&count)
                || !(0..=count).contains(&caret)
                || selections != 0
            {
                return Err(unavailable());
            }
            let text = proxy.get_text(0, count).await.map_err(|_| unavailable())?;
            if text.contains(['\n', '\r'])
                || text.chars().count() != count as usize
                || proxy.caret_offset().await.map_err(|_| unavailable())? != caret
                || proxy.character_count().await.map_err(|_| unavailable())? != count
                || proxy.get_nselections().await.map_err(|_| unavailable())? != 0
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
        Ok(TypoProof {
            base: self.typing_state(
                target,
                deadline.min(Instant::now() + Duration::from_millis(150)),
            )?,
        })
    }

    pub(super) fn verify_typo_proof(
        &self,
        proof: &TypoProof,
        target: &NativeRef,
        plan: &TypingPlan,
        index: usize,
        deadline: Instant,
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
        let current = self.typing_state(target, deadline);
        let matches = current
            .as_ref()
            .is_ok_and(|state| proof.matches(plan, index, state));
        if matches {
            Ok(
                if matches!(role, StrokeRole::Typo | StrokeRole::Backspace) {
                    anchored_helper::KeyboardDecision::Go
                } else {
                    anchored_helper::KeyboardDecision::Continue
                },
            )
        } else if matches!(role, StrokeRole::Typo | StrokeRole::Backspace) {
            Ok(anchored_helper::KeyboardDecision::Stop)
        } else {
            Err(driver_error(
                "DRIVER.CORRECTION_PROOF_FAILED",
                "typing stopped because the field text or insertion point changed",
            ))
        }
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
        assert!(proof.matches(&plan, 0, &proof.base));
        let inserted: String = plan.strokes[..typo + 1]
            .iter()
            .map(|stroke| stroke.ch)
            .collect();
        let mut current = TextState {
            text: format!("left{inserted}RIGHT"),
            caret: 4 + (typo + 1) as i32,
            selections: 0,
        };
        assert!(proof.matches(&plan, typo + 1, &current));
        current.caret -= 1;
        assert!(!proof.matches(&plan, typo + 1, &current));
        current.caret += 1;
        current.selections = 1;
        assert!(!proof.matches(&plan, typo + 1, &current));
        current.selections = 0;
        current.text.push('!');
        assert!(!proof.matches(&plan, typo + 1, &current));
        let correct_prefix: String = plan.strokes[..typo]
            .iter()
            .map(|stroke| stroke.ch)
            .collect();
        let after_backspace = TextState {
            text: format!("left{correct_prefix}RIGHT"),
            caret: 4 + typo as i32,
            selections: 0,
        };
        assert!(proof.matches(&plan, typo + 2, &after_backspace));
        let final_state = TextState {
            text: format!("left{}RIGHT", chars.iter().collect::<String>()),
            caret: 4 + chars.len() as i32,
            selections: 0,
        };
        assert!(proof.matches(&plan, plan.strokes.len(), &final_state));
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
