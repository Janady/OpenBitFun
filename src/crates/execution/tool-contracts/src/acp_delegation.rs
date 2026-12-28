//! Product delegation adds model choice to the SDK's portable ACP prompt.
use super::{acp_tool_bridge, ValidationResult};
use serde_json::{json, Value};

pub const ACP_LIST_MODELS_TOOL_NAME: &str = "acp__list_models";
pub const ACP_MODEL_HINT: &str = "Use the user's exact model_id if specified. For task-specific model selection call acp__list_models with the target client first. Omit model_id to use that client's delegation default or the agent's own model.";

pub fn acp_external_agent_tool_input_schema() -> Value {
    let mut schema = acp_tool_bridge::acp_external_agent_tool_input_schema();
    schema["properties"]["model_id"] = json!({
        "type":"string", "minLength":1,
        "description":"Exact ACP model ID for this task only. See acp__list_models."
    });
    schema["x-property-order"] = json!(["prompt", "model_id", "workspace_path", "timeout_seconds"]);
    schema
}

pub fn validate_acp_external_agent_tool_input(input: &Value) -> ValidationResult {
    let result = acp_tool_bridge::validate_acp_external_agent_tool_input(input);
    if result.result
        && input
            .get("model_id")
            .is_some_and(|id| id.as_str().is_none_or(|s| s.trim().is_empty()))
    {
        return invalid("model_id must be a non-empty string");
    }
    result
}

fn invalid(message: &str) -> ValidationResult {
    ValidationResult {
        result: false,
        message: Some(message.into()),
        error_code: Some(400),
        meta: None,
    }
}

pub fn acp_list_models_input_schema() -> Value {
    json!({
        "type":"object",
        "properties":{"client":{"type":"string","minLength":1,
            "description":"Exact ACP client ID. Omit to list eligible local and account-device targets without starting them."}},
        "additionalProperties":false
    })
}

pub fn validate_acp_list_models_input(input: &Value) -> ValidationResult {
    if input.as_object().is_none_or(|fields| {
        fields.iter().any(|(key, value)| {
            key != "client" || value.as_str().is_none_or(|s| s.trim().is_empty())
        })
    }) {
        return invalid("Only an optional non-empty client ID is allowed");
    }
    ValidationResult::default()
}

/// Explicit choices in the current user turn. Parse only the structured
/// ACP reference emitted by promptReferences.ts, never model names in prose.
/// These are preferences for an already authorized client, not tool grants.
#[derive(Debug, Default)]
pub struct AcpModelChoices(Vec<(String, Option<String>)>);

impl AcpModelChoices {
    pub fn from_request(text: &str) -> Self {
        fn quoted(s: &str) -> Option<(String, &str)> {
            let mut stream = serde_json::Deserializer::from_str(s).into_iter::<String>();
            let value = stream.next()?.ok()?;
            Some((value, &s[stream.byte_offset()..]))
        }
        fn reference(s: &str) -> Option<(String, Option<String>)> {
            let (_, s) = quoted(s)?;
            let (client, s) = quoted(s.strip_prefix(" (client: ")?)?;
            let s = if let Some(tool) = s.strip_prefix(", tool: ") {
                quoted(tool)?.1
            } else {
                s
            };
            if s.starts_with(')') {
                return Some((client, None));
            }
            let (model, tail) = quoted(s.strip_prefix(", model_id: ")?)?;
            (tail.starts_with(')') && !model.trim().is_empty()).then_some((client, Some(model)))
        }
        Self(
            text.match_indices("ACP \"")
                .filter_map(|(index, _)| reference(&text[index + "ACP ".len()..]))
                .collect(),
        )
    }

    pub fn resolve(
        &self,
        client: &str,
        proposed: Option<String>,
    ) -> Result<Option<String>, String> {
        let mut models = self
            .0
            .iter()
            .filter(|(id, _)| id == client)
            .map(|(_, model)| model);
        let Some(first) = models.next() else {
            return Ok(proposed);
        };
        if models.all(|model| model == first) {
            return Ok(first.clone());
        }
        // The same agent can be mentioned twice, including one reference
        // that deliberately leaves the default selected.
        if self
            .0
            .iter()
            .any(|(agent, model)| agent == client && model == &proposed)
        {
            return Ok(proposed);
        }
        Err("Multiple models were selected for this ACP agent. Pass the exact model_id for this task.".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_choices_bind_to_the_exact_client_and_only_this_request() {
        let text = r#"ACP "Demo" (client: "fleet:a/demo", tool: "acp__fleet_prompt", model_id: "fast\"1") ACP "Demo" (client: "demo", model_id: "local")"#;
        let choices = AcpModelChoices::from_request(text);
        assert_eq!(
            choices.resolve("fleet:a/demo", None).unwrap().unwrap(),
            "fast\"1"
        );
        assert_eq!(
            choices
                .resolve("demo", Some("wrong".into()))
                .unwrap()
                .unwrap(),
            "local"
        );
        assert_eq!(choices.resolve("fleet:b/demo", None).unwrap(), None);
        let both = AcpModelChoices::from_request(&format!(
            r#"{text} ACP "Demo" (client: "demo", model_id: "slow")"#
        ));
        let mixed =
            AcpModelChoices::from_request(&format!(r#"{text} ACP "Demo" (client: "demo")"#));
        assert_eq!(mixed.resolve("demo", None).unwrap(), None);
        assert_eq!(
            mixed
                .resolve("demo", Some("local".into()))
                .unwrap()
                .as_deref(),
            Some("local")
        );
        assert!(both.resolve("demo", None).is_err());
        assert!(both.resolve("demo", Some("slow".into())).is_ok());
        assert_eq!(
            AcpModelChoices::from_request("model_id: \"local\"")
                .resolve("demo", None)
                .unwrap(),
            None
        );
    }
}
