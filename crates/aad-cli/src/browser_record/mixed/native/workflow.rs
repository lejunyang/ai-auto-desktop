use super::{Watch, Window, PROVIDER};
use aad_browser::recording::Result;
use aad_control::steps::Step;
use serde_json::{json, Value};

impl Watch {
    pub fn compile_action(
        &self,
        step: &Step,
        window: &Window,
        compiled: &mut Vec<Value>,
    ) -> Result<()> {
        // Linux control resources span the whole app. Restrict the fresh
        // observation to the named window before finding the action's target.
        let output =
            |part: &str, field: &str| format!("${{{{ steps.{}_{part}.output.{field} }}}}", step.id);
        let mut add = |part: &str, action: &str, args: Value| {
            let contract = self.contract(action);
            compiled.push(json!({
                "id":format!("{}_{part}",step.id),"type":"action","uses":format!("{PROVIDER}.{action}@1"),
                "with":args,"effect":{"class":contract["effect"]["default_class"]},"risk":contract["risk"]
            }));
        };
        let find = |snapshot: &str, locator: Value| {
            json!({
                "snapshot_id":output(snapshot,"snapshot_id"),"revision":output(snapshot,"revision"),"locator":locator
            })
        };
        add(
            "app",
            "snapshot",
            json!({"application":{"name":self.app_name},"max_nodes":2000}),
        );
        add("window", "find", find("app", json!(window)));
        add(
            "scope",
            "snapshot_scope",
            json!({"target":output("window","target"),"locator":window,"max_nodes":2000}),
        );
        add("control", "find", find("scope", json!(step.locator)));
        let mut args = json!({"target":output("control","target"),"locator":step.locator});
        let action = step.action.as_ref().ok_or("missing native action")?;
        let method = match action["type"].as_str() {
            Some("fill") => {
                args["text"] = action["value"].clone();
                "set_text"
            }
            Some("key") => {
                args["keys"] = action["keys"].clone();
                "key_chord"
            }
            Some("scroll") => {
                args["scroll"] = json!({"direction":action["direction"]});
                if let Some(notches) = action.get("notches") {
                    args["scroll"]["notches"] = notches.clone();
                }
                for key in ["fraction", "input_timing"] {
                    if let Some(value) = action.get(key) {
                        args[key] = value.clone();
                    }
                }
                "pointer_gesture"
            }
            Some("click")
                if [
                    "button",
                    "count",
                    "fraction",
                    "modifiers",
                    "hold_ms",
                    "input_timing",
                ]
                .iter()
                .all(|key| action[key].is_null()) =>
            {
                "pointer_click"
            }
            Some("click") => {
                for key in [
                    "count",
                    "button",
                    "fraction",
                    "modifiers",
                    "hold_ms",
                    "input_timing",
                ] {
                    if let Some(v) = action.get(key) {
                        args[key] = v.clone();
                    }
                }
                "pointer_gesture"
            }
            _ => return Err("unsupported native action in workflow".into()),
        };
        add("act", method, args);
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use aad_plugin::CapabilityManifest;
    use aad_runtime::Provider;
    use std::sync::Arc;
    use std::time::Duration;

    struct Fixture(CapabilityManifest);
    impl Provider for Fixture {
        fn manifest(&self) -> &CapabilityManifest {
            &self.0
        }
        fn invoke(
            &self,
            _: &str,
            _: Value,
            _: Option<Duration>,
        ) -> std::result::Result<Value, aad_core::AutomationError> {
            panic!("compiling a saved action must not dispatch input")
        }
    }

    #[test]
    fn native_scroll_workflow_keeps_fraction_timing_and_default_detents() {
        let watch = Watch {
            provider: Arc::new(Fixture(
                aad_plugin::manifest::parse(&aad_plugin::manifest::document(PROVIDER,
                    ["snapshot","find","snapshot_scope","pointer_gesture"].into_iter().map(|name| (
                        name.into(), json!({"contract_major":1,"effect":{"default_class":if name=="pointer_gesture" {"non_idempotent"} else {"read_only"}},
                            "risk":{"category":"modify","level":"high"}})
                    )).collect())).unwrap(),
            )),
            capture: None,
            app_name: "Fixture".into(),
            bus: ":1.42".into(),
            main: Window {
                role: "frame".into(),
                name: "Main".into(),
            },
            main_path: String::new(),
            dialogs: vec![],
        };
        for notches in [None, Some(5)] {
            let mut action = json!({"type":"scroll","direction":"left","fraction":{"fx":0.25,"fy":0.75},
                "input_timing":{"seed":42,"speed":2.0}});
            if let Some(n) = notches {
                action["notches"] = json!(n);
            }
            let step: Step = serde_json::from_value(json!({"id":"wheel","app":{"title":"Main"},"locator":{"name":"Target"},"action":action})).unwrap();
            let mut compiled = vec![];
            watch
                .compile_action(&step, &watch.main, &mut compiled)
                .unwrap();
            assert_eq!(compiled.len(), 5);
            assert_eq!(compiled[0]["uses"], "desktop.linux_atspi.snapshot@1");
            assert_eq!(compiled[4]["uses"], "desktop.linux_atspi.pointer_gesture@1");
            let args = &compiled[4]["with"];
            assert_eq!(args["input_timing"], action["input_timing"]);
            assert_eq!(args["fraction"], action["fraction"]);
            assert_eq!(args["scroll"]["direction"], "left");
            assert_eq!(args["scroll"].get("notches"), action.get("notches"));
        }
    }
}
