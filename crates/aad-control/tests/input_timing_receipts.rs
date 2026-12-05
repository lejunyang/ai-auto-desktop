use aad_control::{steps, *};
use aad_runtime::Provider;
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};

struct Fixture {
    fail: bool,
    timing: Value,
    progress: Value,
}

impl Backend for Fixture {
    fn name(&self) -> &str {
        "fixture"
    }
    fn capabilities(&self) -> Vec<String> {
        vec!["click".into(), "type_text".into()]
    }
    fn check_input_timing(&self, _: InputTiming) -> Result<()> {
        Ok(())
    }
    fn check_action_support(&self, _: &Value, _: &Action, _: bool) -> Result<()> {
        Ok(())
    }
    fn resources(&self, _: Duration) -> Result<Vec<BackendResource>> {
        Ok(vec![BackendResource {
            resource: Resource {
                resource_id: "fixture:editor".into(),
                provider: self.name().into(),
                kind: "desktop".into(),
                name: "Editor".into(),
                capabilities: self.capabilities(),
                metadata: json!({}),
            },
            selector: json!({}),
        }])
    }
    fn observe(&self, _: &Value, _: usize, _: Duration) -> Result<Value> {
        Ok(json!({"nodes":[{"node_id":"entry","name":"Entry",
            "actions":["click","type_text"]}]}))
    }
    fn act(&self, _: &Value, _: &Value, action: &Action, context: &Context) -> Result<Value> {
        context.commit()?;
        if action.has_click_timing() || action.input_timing().is_some() {
            if self.fail {
                return Err(aad_control::error("DRIVER.UNKNOWN_EFFECT", "interrupted")
                    .with_effect("unknown")
                    .with_detail("input_timing", self.timing.clone())
                    .with_detail("input_progress", self.progress.clone()));
            }
            return Ok(json!({"input_timing":self.timing,
                "input":{"input_progress":self.progress}}));
        }
        Ok(json!({"ok":true}))
    }
}

#[test]
fn clicks_and_typing_record_the_same_receipt_on_success_and_interruption() {
    for (action, timing, progress) in [
        (
            json!({"type":"click","input_timing":{"seed":42}}),
            json!({"planner_version":1,"seed":42,"speed":1.0,"moves":12}),
            json!({"released":true,"up_confirmed":true}),
        ),
        (
            json!({"type":"type_text","text":"abc","input_timing":{"interval_ms":50}}),
            json!({"schedule":"fixed_interval_v1","interval_ms":50,"strokes":3,
                "planned_ms":100,"actual_ms":101,"late_strokes":0}),
            json!({"unit":"codepoint","delivered":3,"total":3,"released":true}),
        ),
        (
            json!({"type":"type_text","text":"abc","mode":"keys",
                "input_timing":{"speed":1,"seed":42}}),
            json!({"schedule":"timed_typing_v1","planner_version":2,"seed":42,
                "speed":1.0,"strokes":3,"planned_ms":460,"actual_ms":480,
                "late_strokes":0,"held_released":true}),
            json!({"unit":"codepoint","delivered":3,"total":3,"released":true}),
        ),
    ] {
        for fail in [false, true] {
            let session = Arc::new(Session::new(
                vec![Arc::new(Fixture {
                    fail,
                    timing: timing.clone(),
                    progress: progress.clone(),
                })],
                Policy {
                    allow_input: true,
                    ..Default::default()
                },
            ));
            let timings = Arc::new(steps::StepTimings::default());
            let provider = steps::StepProvider::new(session).with_timings(timings.clone());
            let step = |action| {
                json!({"step":{"id":"input_window",
                "app":{"provider":"fixture"},"locator":{"name":"Entry"},"action":action}})
            };
            let result = provider.invoke("act", step(action.clone()), Some(Duration::from_secs(2)));
            assert_eq!(result.is_err(), fail, "{result:?}");
            assert_eq!(
                timings.input_timing_receipts()["input_window"],
                json!({"input_timing":timing,"input_progress":progress})
            );
            let mut ordinary = action.clone();
            ordinary.as_object_mut().unwrap().remove("input_timing");
            let mut plain = step(ordinary);
            plain["step"]["id"] = json!("ordinary");
            let result = provider
                .invoke("act", plain, Some(Duration::from_secs(2)))
                .unwrap();
            assert_eq!(result["result"]["backend_result"], json!({"ok":true}));
            assert!(!timings.input_timing_receipts().contains_key("ordinary"));
        }
    }
}
