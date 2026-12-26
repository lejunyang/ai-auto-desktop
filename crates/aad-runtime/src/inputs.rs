//! Describe declared workflow inputs without evaluating them or using run values.

use aad_core::expression::compile_expression;
use aad_core::model::CompiledStep;
use aad_core::AutomationError;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

#[derive(Clone, Copy)]
pub enum Surface {
    Cli,
    Mcp,
}

const UPLOAD_PATHS: &str =
    "Supply one or more absolute file paths in authorized directories as a JSON array.";
const CLI_UPLOAD_OPTIONS: &str =
    "--allow-upload-dir '<DIR>' --permission desktop.input --permission desktop.observe";
const CONTROL_ACT: &str = "control.session.act";

impl Surface {
    fn upload_hint(self) -> String {
        match self {
            Self::Cli => format!("{UPLOAD_PATHS} Pass {CLI_UPLOAD_OPTIONS}"),
            Self::Mcp => {
                format!("{UPLOAD_PATHS} The server operator grants directories at startup with aad mcp --allow-input --allow-upload-dir <DIR>. See control_capabilities.upload_dirs.")
            }
        }
    }
}

#[derive(serde::Serialize)]
pub struct InputGuidance {
    pub name: String,
    pub schema: Value,
    pub required: bool,
    pub sensitive: bool,
    pub example: Value,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub upload: bool,
}

pub struct WorkflowInputsGuidance {
    pub entries: Vec<InputGuidance>,
    pub template: Map<String, Value>,
    pub template_json: String,
    pub upload_inputs: Vec<String>,
}

impl WorkflowInputsGuidance {
    /// MCP keeps declarations keyed by name. Build sensitive ones only from
    /// the public shape so a stored default never enters the description.
    pub fn declarations(&self, raw: &Value) -> Map<String, Value> {
        let mut result = Map::new();
        for entry in &self.entries {
            let original = &raw["inputs"][&entry.name];
            let declaration = if entry.sensitive {
                let mut public = json!({"sensitive": true, "schema": entry.schema});
                if original.get("required").is_some() {
                    public["required"] = json!(entry.required);
                }
                public
            } else {
                original.clone()
            };
            result.insert(entry.name.clone(), declaration);
        }
        result
    }

    /// Add the fields shared by workflow descriptions on both surfaces.
    pub fn add_to_description(&self, answer: &mut Value, surface: Surface) {
        if self.template.is_empty() {
            return;
        }
        let redacted: Vec<_> = self
            .entries
            .iter()
            .filter(|entry| entry.sensitive)
            .map(|entry| &entry.name)
            .collect();
        if !redacted.is_empty() {
            answer["redacted_inputs"] = json!(redacted);
        }
        answer["inputs_template"] = json!(self.template);
        answer["inputs_json"] = json!(self.template_json);
        let has_upload = !self.upload_inputs.is_empty();
        if has_upload {
            answer["upload_inputs"] = json!(self.upload_inputs);
            answer["upload_hint"] = json!(surface.upload_hint());
        }
        if matches!(surface, Surface::Cli) {
            answer["cli_example"] = json!(cli_inputs_option(&self.template_json, has_upload));
        }
    }
}

pub fn describe(raw: &Value) -> WorkflowInputsGuidance {
    guidance(raw, |_| true)
}

fn template_for_keys(raw: &Value, keys: &[String]) -> WorkflowInputsGuidance {
    guidance(raw, |name| keys.iter().any(|key| key == name))
}

pub(crate) fn attach_error_guidance(raw: &Value, error: AutomationError) -> AutomationError {
    let keys = match error.code.as_str() {
        "INPUT.MISSING" => error
            .details
            .get("missing")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        "STEP.INVALID" => error
            .details
            .get("input")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .into_iter()
            .collect::<Vec<_>>(),
        _ => return error,
    };
    if keys.is_empty() {
        return error;
    }
    let example = template_for_keys(raw, &keys);
    if example.template.is_empty() {
        return error;
    }
    let mut error = error
        .with_detail("inputs_template", Value::Object(example.template))
        .with_detail("inputs_json", Value::String(example.template_json));
    if !example.upload_inputs.is_empty() {
        error = error.with_detail("upload_inputs", json!(example.upload_inputs));
    }
    error
}

pub(crate) fn attach_step_error_guidance(
    raw: &Value,
    step: &CompiledStep,
    mut error: AutomationError,
) -> AutomationError {
    if error.code != "STEP.INVALID"
        || error
            .location
            .step_path
            .as_deref()
            .is_some_and(|path| path != step.path)
        || error.details.contains_key("inputs_template")
    {
        return error;
    }
    let binding = match step.get_str("uses").map(action_name) {
        Some("control.session.collect_table") => error
            .details
            .remove("input_argument")
            .and_then(|key| bound_member(step.get("with")?, key.as_str()?)),
        Some(CONTROL_ACT) => {
            // Control names its local input. Follow the binding so callers can
            // pass the workflow key even when the two names differ.
            error
                .details
                .get("input")
                .and_then(|key| bound_member(&step.get("with")?["inputs"], key.as_str()?))
        }
        _ => return attach_error_guidance(raw, error),
    };
    let Some(binding) = binding.filter(|key| raw["inputs"].get(key).is_some()) else {
        return error;
    };
    error = error.with_detail("input", json!(binding));
    attach_error_guidance(raw, error)
}

pub fn error_hint(surface: Surface, error: &AutomationError) -> Option<String> {
    let template = error.details.get("inputs_json")?.as_str()?;
    let (example, argument) = match surface {
        Surface::Cli => (cli_inputs_option(template, false), "--inputs"),
        Surface::Mcp => (template.to_owned(), "inputs"),
    };
    let mut hint = format!(
        "Replace the placeholders in {example}. Merge the updated keys into your original inputs and pass the complete object in {argument} when you retry."
    );
    if error.details.contains_key("upload_inputs") {
        hint.push(' ');
        hint.push_str(&surface.upload_hint());
    }
    Some(hint)
}

fn guidance(raw: &Value, include: impl Fn(&str) -> bool) -> WorkflowInputsGuidance {
    let mut uploads = BTreeSet::new();
    collect_upload_inputs(raw, &mut uploads);
    let entries: Vec<_> = raw["inputs"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(name, _)| include(name))
        .map(|(name, definition)| {
            let sensitive = definition["sensitive"] == true;
            let schema = &definition["schema"];
            let upload = uploads.contains(name);
            let example = if upload {
                json!(["/absolute/path/to/file"])
            } else {
                placeholder(schema, sensitive)
            };
            InputGuidance {
                name: name.clone(),
                schema: if sensitive {
                    schema_shape(schema)
                } else {
                    schema.clone()
                },
                required: definition["required"] == true,
                sensitive,
                example,
                upload,
            }
        })
        .collect();
    let template: Map<String, Value> = entries
        .iter()
        .map(|entry| (entry.name.clone(), entry.example.clone()))
        .collect();
    WorkflowInputsGuidance {
        upload_inputs: entries
            .iter()
            .filter(|entry| entry.upload)
            .map(|entry| entry.name.clone())
            .collect(),
        template_json: Value::Object(template.clone()).to_string(),
        entries,
        template,
    }
}

/// A type hint, never a replacement for the schema used to validate data.
/// Free-form values (including property names, references and extensions)
/// may themselves be sensitive, even deep inside an array or a union.
fn schema_shape(schema: &Value) -> Value {
    fn is_type(value: &Value) -> bool {
        matches!(
            value.as_str(),
            Some("null" | "boolean" | "integer" | "number" | "string" | "array" | "object")
        )
    }

    let Some(fields) = schema.as_object() else {
        return if schema.is_boolean() {
            schema.clone()
        } else {
            json!({})
        };
    };
    let mut shape = Map::new();
    for (key, value) in fields {
        let child = match key.as_str() {
            "type"
                if is_type(value)
                    || value
                        .as_array()
                        .is_some_and(|items| !items.is_empty() && items.iter().all(is_type)) =>
            {
                value.clone()
            }
            "items" | "prefixItems" | "anyOf" | "oneOf" | "allOf" if value.is_array() => {
                Value::Array(value.as_array().unwrap().iter().map(schema_shape).collect())
            }
            "items" | "contains" | "additionalProperties" => schema_shape(value),
            _ => continue,
        };
        shape.insert(key.clone(), child);
    }
    Value::Object(shape)
}

fn placeholder(schema: &Value, sensitive: bool) -> Value {
    if !sensitive {
        if let Some(first) = schema["enum"].get(0) {
            return first.clone();
        }
    }
    let declared_type = &schema["type"];
    let schema_type = declared_type.as_str().or_else(|| {
        let types = declared_type.as_array()?;
        let mut names = types.iter().filter_map(Value::as_str);
        names
            .find(|kind| *kind != "null")
            .or_else(|| types.first().and_then(Value::as_str))
    });
    match schema_type {
        Some("string") if !sensitive => json!("<string>"),
        Some("number") => json!(0.0),
        Some("integer") if !sensitive => json!(schema["minimum"].as_u64().unwrap_or(0)),
        Some("integer") => json!(0),
        Some("boolean") => json!(false),
        Some("array") => json!([placeholder(&schema["items"], sensitive)]),
        Some("object") => json!({}),
        Some("null") => Value::Null,
        _ if sensitive => json!("<secret>"),
        _ => json!("<value>"),
    }
}

/// Read the binding from an action argument before interpolation.
fn bound_input(value: &Value) -> Option<String> {
    let expression = crate::template::whole(value.as_str()?)?;
    Some(
        compile_expression(expression)
            .ok()?
            .direct_input_reference()?
            .to_owned(),
    )
}

/// Find the workflow input supplied unchanged as a member of an argument object.
pub fn bound_member(object: &Value, key: &str) -> Option<String> {
    if let Some(member) = object.get(key) {
        return bound_input(member);
    }
    let expression = crate::template::whole(object.as_str()?)?;
    compile_expression(expression)
        .ok()?
        .is_input_scope()
        .then(|| key.to_owned())
}

fn action_name(uses: &str) -> &str {
    uses.split_once('@').map_or(uses, |(name, _)| name)
}

fn collect_upload_inputs(node: &Value, uploads: &mut BTreeSet<String>) {
    let action = node["uses"].as_str().map(action_name);
    let args = &node["with"];
    let binding = match action {
        Some(CONTROL_ACT)
            if matches!(
                args["step"]["action"]["type"].as_str(),
                Some("upload" | "choose_files")
            ) =>
        {
            args["step"]["input"]["name"]
                .as_str()
                .and_then(|name| bound_member(&args["inputs"], name))
        }
        Some("browser.cdp.upload" | "browser.cdp.choose_files") => {
            args.get("files").and_then(bound_input)
        }
        _ => None,
    };
    if let Some(key) = binding {
        uploads.insert(key);
    }
    for child in ["steps", "then", "else", "cases", "default", "finally"]
        .into_iter()
        .filter_map(|key| node[key].as_array())
        .flatten()
    {
        collect_upload_inputs(child, uploads);
    }
    if let Some(handler) = node.get("on_error") {
        collect_upload_inputs(handler, uploads);
    }
}

fn cli_inputs_option(template_json: &str, upload: bool) -> String {
    // A JSON apostrophe escape keeps the argument single-quoted in PowerShell
    // and POSIX shells, including when a declared enum contains apostrophes.
    let template = template_json.replace('\'', "\\u0027");
    let mut option = format!("--inputs '{template}'");
    if upload {
        option.push(' ');
        option.push_str(CLI_UPLOAD_OPTIONS);
    }
    option
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guidance_uses_declared_types_without_using_sensitive_values() {
        let raw = json!({"inputs": {
            "user": {"schema":{"type":"string"}, "required":true},
            "amount": {"schema":{"type":"number"}, "required":true},
            "count": {"schema":{"type":"integer","minimum":2}},
            "options": {"schema":{"type":"object"}, "default":{"from_default":true}},
            "mode": {"schema":{"type":"string","enum":["don't","do"]}},
            "enabled": {"schema":{"type":"boolean"}},
            "list": {"schema":{"type":"array","items":{"type":"integer"}}},
            "extra": {"schema":true},
            "token": {"schema":{"type":"string","enum":["secret_enum"],"const":"secret_const"}, "sensitive":true, "default":"secret_default"},
            "codes": {"schema":{"type":"array","items":{"type":"integer","enum":[34567]}}, "sensitive":true}
        }});
        let guidance = describe(&raw);
        assert_eq!(
            json!(guidance.template),
            json!({
                "user":"<string>", "amount":0.0, "count":2, "options":{},
                "mode":"don't", "enabled":false, "list":[0], "extra":"<value>",
                "token":"<secret>", "codes":[0]
            })
        );
        let token = guidance
            .entries
            .iter()
            .find(|entry| entry.name == "token")
            .unwrap();
        assert_eq!(token.schema, json!({"type":"string"}));
        let declarations = guidance.declarations(&raw);
        assert_eq!(
            declarations["token"],
            json!({"schema":{"type":"string"},"sensitive":true})
        );
        assert_eq!(
            declarations["codes"]["schema"],
            json!({"type":"array","items":{"type":"integer"}})
        );
        assert_eq!(declarations["mode"], raw["inputs"]["mode"]);
        assert_eq!(raw["inputs"]["token"]["default"], "secret_default");
        assert!(token.sensitive);
        assert!(!token.required);
        let option = cli_inputs_option(&guidance.template_json, false);
        let json_arg = option
            .strip_prefix("--inputs '")
            .unwrap()
            .strip_suffix('\'')
            .unwrap();
        assert!(!json_arg.contains('\''));
        assert_eq!(
            serde_json::from_str::<Value>(json_arg).unwrap(),
            json!(guidance.template)
        );
    }

    #[test]
    fn only_file_bindings_in_workflow_steps_get_upload_guidance() {
        let raw = json!({
            "inputs":{
                "attachment":{"schema":{"type":"array","items":{"type":"string"}},"required":true},
                "other_files":{"schema":{"type":"array","items":{"type":"string"}}},
                "destination":{"schema":{"type":"string"}},
                "tags":{"schema":{"type":"array","items":{"type":"string"}}}
            },
            "steps":[{"type":"switch","cases":[{"steps":[
                {"uses":"control.session.act@1","with":{
                    "step":{"action":{"type":"choose_files"},"input":{"name":"files"}},
                    "inputs":{"files":"${{ inputs['attachment'] }}"}
                }}
            ]}],"default":[{"uses":"control.session.act@1","with":{
                "step":{"action":{"type":"save_as"},"input":{"name":"destination"}},
                "inputs":{"destination":"${{ inputs.destination }}"}
            }}]}],
            "on_error":{"steps":[{"finally":[
                {"uses":"browser.cdp.upload@1","with":{"files":"${{ inputs.other_files }}"}}
            ]}]}
        });
        let cli = describe(&raw);
        assert_eq!(cli.upload_inputs, ["attachment", "other_files"]);
        assert_eq!(cli.template["tags"], json!(["<string>"]));
        assert_eq!(cli.template["destination"], json!("<string>"));
        let files = template_for_keys(&raw, &["attachment".to_owned()]);
        assert_eq!(
            files.template_json,
            r#"{"attachment":["/absolute/path/to/file"]}"#
        );
        let mut answer = json!({});
        cli.add_to_description(&mut answer, Surface::Cli);
        let grants =
            "--allow-upload-dir '<DIR>' --permission desktop.input --permission desktop.observe";
        assert!(answer["cli_example"].as_str().unwrap().ends_with(grants));
        assert!(answer["upload_hint"].as_str().unwrap().ends_with(grants));
        let missing = AutomationError::new("INPUT.MISSING", "required input is missing")
            .with_detail("missing", json!(["attachment"]));
        let error = attach_error_guidance(&raw, missing);
        assert!(error_hint(Surface::Cli, &error).unwrap().ends_with(grants));
        let mut answer = json!({});
        cli.add_to_description(&mut answer, Surface::Mcp);
        assert!(answer["upload_hint"]
            .as_str()
            .unwrap()
            .contains("control_capabilities.upload_dirs"));
        assert!(answer.get("cli_example").is_none());
    }
}
