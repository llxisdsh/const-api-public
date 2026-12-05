use anyhow::{Result, anyhow, ensure};
use serde_json::{Value, json};

use crate::protocol::{
    adapters::gemini_response_format, ir::ResponseFormat, stream::MAX_STREAM_BYTES,
};

pub(crate) struct StructuredOutput {
    validator: jsonschema::Validator,
    answer: String,
}

// ACP carries the final-answer requirement in the prompt. Its serialized
// schema counts toward the CLI's text limit just like the conversation.
pub(super) fn append_format_reminder(
    body: &Value,
    inbound_protocol: &str,
    blocks: &mut Vec<Value>,
) -> Result<Option<Value>> {
    let format =
        gemini_response_format(body).map_err(|_| anyhow!("invalid JSON response schema"))?;
    let schema = match format {
        ResponseFormat::Text => return Ok(None),
        ResponseFormat::JsonObject if inbound_protocol == "gemini_native" => Value::Bool(true),
        ResponseFormat::JsonObject => json!({"type":"object"}),
        ResponseFormat::JsonSchema { mut schema, .. } => {
            let config = body
                .get("generationConfig")
                .or(body.get("generation_config"));
            let has_json_schema = config.is_some_and(|c| {
                [
                    "responseJsonSchema",
                    "response_json_schema",
                    "_responseJsonSchema",
                ]
                .iter()
                .any(|k| c.get(*k).is_some())
            });
            if !has_json_schema
                && config.is_some_and(|c| {
                    c.get("responseSchema")
                        .or(c.get("response_schema"))
                        .is_some()
                })
            {
                lower_proto_constraints(&mut schema)?;
            }
            schema
        }
    };
    let reminder = format!(
        "For your final text answer, return exactly one JSON value matching this schema. \
             Omit Markdown fences and surrounding prose. Tool calls may precede the final answer.\n{schema}"
    );
    ensure!(
        reminder.len() + 1 <= super::history::PROMPT_BYTES,
        "the output schema alone exceeds agy's 128 KiB single-prompt text limit"
    );
    blocks.push(json!({"type":"text","text":reminder}));
    Ok(Some(schema))
}

impl StructuredOutput {
    pub(super) fn compile(schema: &Value) -> Result<Self> {
        // A caller-supplied schema may use local $defs. Resolving a reference
        // must never read from the supplier's filesystem or its network.
        let validator = jsonschema::options().offline().build(schema)
            .map_err(|_| anyhow!("invalid JSON response schema or unresolved reference; include referenced definitions in the request"))?;
        Ok(Self {
            validator,
            answer: String::new(),
        })
    }

    pub(crate) fn observe(&mut self, parts: &[Value], final_answer: bool) -> Result<()> {
        for text in parts
            .iter()
            .filter(|p| p["thought"] != true)
            .filter_map(|p| p["text"].as_str())
        {
            ensure!(
                self.answer.len() + text.len() <= MAX_STREAM_BYTES,
                "agy structured response exceeds the validation size limit"
            );
            self.answer.push_str(text);
        }
        if final_answer {
            let value: Value = serde_json::from_str(&self.answer).map_err(|error| {
                anyhow!("agy returned invalid JSON for the requested output format ({} text bytes, line {}, column {})",
                    self.answer.len(), error.line(), error.column())
            })?;
            ensure!(
                self.validator.is_valid(&value),
                "agy returned JSON that does not match the requested response schema"
            );
        }
        Ok(())
    }
}

// Gemini's protobuf Schema uses string-encoded int64 limits and OpenAPI
// nullability. Standard responseJsonSchema documents must keep their own dialect.
fn lower_proto_constraints(schema: &mut Value) -> Result<()> {
    let Some(fields) = schema.as_object_mut() else {
        return Ok(());
    };
    for name in [
        "minItems",
        "maxItems",
        "minProperties",
        "maxProperties",
        "minLength",
        "maxLength",
    ] {
        if let Some(value) = fields.get_mut(name)
            && let Some(encoded) = value.as_str()
        {
            *value = encoded
                .parse::<u64>()
                .map_err(|_| anyhow!("invalid Gemini schema limit {name}"))?
                .into();
        }
    }
    if let Some(map) = fields.get_mut("properties").and_then(Value::as_object_mut) {
        for child in map.values_mut() {
            lower_proto_constraints(child)?;
        }
    }
    for name in ["items", "additionalProperties"] {
        if let Some(child) = fields.get_mut(name) {
            lower_proto_constraints(child)?;
        }
    }
    if let Some(items) = fields.get_mut("anyOf").and_then(Value::as_array_mut) {
        for child in items {
            lower_proto_constraints(child)?;
        }
    }
    if fields.remove("nullable") == Some(Value::Bool(true)) {
        *schema = json!({"anyOf":[{"type":"null"}, schema.take()]});
    }
    Ok(())
}
