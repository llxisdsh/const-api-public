use super::Unsupported;
use anyhow::{Result, anyhow, bail, ensure};
use serde_json::{Map, Value, json};

pub(crate) struct Prompt {
    pub(crate) blocks: Vec<Value>,
    pub(crate) turn_offsets: Vec<usize>,
    pub(crate) tools: Vec<Value>,
    pub(crate) has_image: bool,
    pub(crate) requires_tool: bool,
    pub(crate) structured_output: Option<super::structured::StructuredOutput>,
    pub(crate) unrepresented_settings: Vec<String>,
}

impl Prompt {
    // The shared adapters have already translated Chat, Responses or Messages
    // into Gemini contents. Record turn boundaries so an exact continuation can
    // send its suffix without changing how a fresh session sees the same history.
    pub(crate) fn from_gemini(
        body: &Value,
        inbound_protocol: &str,
        forward_system: bool,
    ) -> Result<Self> {
        let mut prompt = Self {
            blocks: Vec::new(),
            turn_offsets: Vec::new(),
            tools: Vec::new(),
            has_image: false,
            requires_tool: false,
            structured_output: None,
            unrepresented_settings: Vec::new(),
        };
        if let Some(cache) = body
            .get("cachedContent")
            .or_else(|| body.get("cached_content"))
            .filter(|v| !v.is_null())
        {
            ensure!(cache.is_string(), "invalid Gemini cached content name");
            bail!(Unsupported(
                "agy ACP cannot use external cached content".into()
            ));
        }
        if let Some(safety) = body
            .get("safetySettings")
            .or_else(|| body.get("safety_settings"))
            .filter(|v| !v.is_null())
        {
            let settings = safety
                .as_array()
                .ok_or_else(|| anyhow!("invalid Gemini safety settings"))?;
            ensure!(
                settings.iter().all(Value::is_object),
                "invalid Gemini safety setting"
            );
            ensure!(
                settings.is_empty(),
                Unsupported("agy ACP cannot apply per-request safety settings".into())
            );
        }
        if forward_system {
            if let Some(system) = body
                .get("systemInstruction")
                .or_else(|| body.get("system_instruction"))
                .filter(|s| !s.is_null())
            {
                ensure!(
                    system["parts"]
                        .as_array()
                        .is_some_and(|parts| parts.iter().all(|p| p["text"].is_string())),
                    "Gemini system instructions require text parts"
                );
            }
            if Self::system_text(body).any(|text| !text.trim().is_empty()) {
                prompt
                    .blocks
                    .push(json!({"type":"text","text":"Caller system instructions:\n"}));
                prompt
                    .blocks
                    .extend(Self::system_text(body).map(|text| json!({"type":"text","text":text})));
            }
        }
        let contents = body["contents"]
            .as_array()
            .ok_or_else(|| anyhow!("missing conversation contents"))?;
        ensure!(!contents.is_empty(), "missing conversation contents");
        for turn in contents {
            prompt.turn_offsets.push(prompt.blocks.len());
            let role = match turn.get("role").and_then(Value::as_str).unwrap_or("user") {
                "user" => "User",
                "model" => "Assistant",
                _ => bail!("invalid conversation role"),
            };
            let mut role_pushed = false;
            for part in turn["parts"]
                .as_array()
                .ok_or_else(|| anyhow!("missing conversation parts"))?
            {
                if part.get("thought").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                if !role_pushed {
                    prompt
                        .blocks
                        .push(json!({"type":"text","text":format!("{role}:\n")}));
                    role_pushed = true;
                }
                if let Some(text) = part["text"].as_str() {
                    prompt.blocks.push(json!({"type":"text","text":text}));
                } else if let Some(image) = part.get("inlineData").or(part.get("inline_data")) {
                    let mime = image["mimeType"]
                        .as_str()
                        .or(image["mime_type"].as_str())
                        .unwrap_or("");
                    ensure!(
                        !mime.is_empty() && image["data"].is_string(),
                        "invalid inline media"
                    );
                    ensure!(
                        matches!(
                            mime,
                            "image/png" | "image/jpeg" | "image/webp" | "image/gif"
                        ),
                        Unsupported(
                            "agy ACP supports inline PNG, JPEG, WebP and GIF images".into()
                        )
                    );
                    prompt.has_image = true;
                    prompt
                        .blocks
                        .push(json!({"type":"image","mimeType":mime,"data":image["data"]}));
                } else if part
                    .get("functionCall")
                    .or(part.get("functionResponse"))
                    .or(part.get("function_call"))
                    .or(part.get("function_response"))
                    .is_some()
                {
                    // A Gemini part signature authenticates wire history. It is
                    // not conversation text. Keep the original part for resume
                    // matching and leave tool arguments and results untouched.
                    let text = if part.get("thoughtSignature").is_some()
                        || part.get("thought_signature").is_some()
                    {
                        let visible: std::collections::BTreeMap<_, _> = part
                            .as_object()
                            .expect("tool part has a function field")
                            .iter()
                            .filter(|(key, _)| {
                                !matches!(key.as_str(), "thoughtSignature" | "thought_signature")
                            })
                            .collect();
                        serde_json::to_string(&visible)?
                    } else {
                        part.to_string()
                    };
                    prompt.blocks.push(json!({"type":"text","text":text}));
                } else if let Some(file) = part.get("fileData").or_else(|| part.get("file_data")) {
                    ensure!(
                        file.get("fileUri")
                            .or_else(|| file.get("file_uri"))
                            .is_some_and(Value::is_string),
                        "invalid Gemini file reference"
                    );
                    bail!(Unsupported(
                        "agy ACP does not accept file references".into()
                    ));
                } else {
                    bail!("unsupported content part for agy ACP");
                }
            }
        }
        prompt.turn_offsets.push(prompt.blocks.len());
        let output_schema =
            super::structured::append_format_reminder(body, inbound_protocol, &mut prompt.blocks)?;
        prompt.structured_output = output_schema
            .as_ref()
            .map(super::structured::StructuredOutput::compile)
            .transpose()?;

        for group in body["tools"].as_array().into_iter().flatten() {
            let declarations = group
                .get("functionDeclarations")
                .or(group.get("function_declarations"))
                .and_then(Value::as_array);
            let fields = group
                .as_object()
                .filter(|g| !g.is_empty())
                .ok_or_else(|| anyhow!("invalid Gemini tool declaration"))?;
            if fields.iter().any(|(k, v)| {
                k != "functionDeclarations" && k != "function_declarations" && v.is_object()
            }) {
                bail!(Unsupported(
                    "agy ACP supports caller-declared function tools only".into()
                ));
            }
            ensure!(
                fields.len() == 1 && declarations.is_some(),
                "invalid Gemini function declarations"
            );
            for d in declarations.into_iter().flatten() {
                let name = d["name"]
                    .as_str()
                    .filter(|n| !n.is_empty())
                    .ok_or_else(|| anyhow!("unnamed function declaration"))?;
                ensure!(
                    !prompt.tools.iter().any(|t| t["name"] == name),
                    "duplicate function declaration"
                );
                let schema = if let Some(schema) = d
                    .get("parametersJsonSchema")
                    .or(d.get("parameters_json_schema"))
                {
                    schema.clone()
                } else if let Some(schema) = d.get("parameters") {
                    let mut schema = schema.clone();
                    json_schema_types(&mut schema);
                    schema
                } else {
                    json!({"type":"object","properties":{}})
                };
                ensure!(schema.is_object(), "invalid function input schema");
                prompt.tools.push(json!({"name":name,"description":d["description"].as_str().unwrap_or(""),"inputSchema":schema,
                    "_meta":{"antigravity/alwaysLoad":true}}));
            }
        }
        if let Some(config) = body
            .get("toolConfig")
            .or(body.get("tool_config"))
            .and_then(|c| {
                c.get("functionCallingConfig")
                    .or(c.get("function_calling_config"))
            })
        {
            match config["mode"].as_str().unwrap_or("AUTO") {
                "NONE" => prompt.tools.clear(),
                "AUTO" | "MODE_UNSPECIFIED" => {}
                "ANY" | "VALIDATED" => {
                    if let Some(names) = config
                        .get("allowedFunctionNames")
                        .or(config.get("allowed_function_names"))
                        .and_then(Value::as_array)
                    {
                        prompt.tools.retain(|t| names.contains(&t["name"]));
                    }
                    ensure!(
                        !prompt.tools.is_empty(),
                        "tool choice matches no declared function"
                    );
                    prompt.requires_tool = config["mode"] == "ANY";
                    prompt
                        .unrepresented_settings
                        .push("constrained tool sampling".into());
                }
                _ => bail!("unsupported function calling mode for agy ACP"),
            }
        }
        if let Some(config) = body
            .get("generationConfig")
            .or(body.get("generation_config"))
            .and_then(Value::as_object)
        {
            for (k, v) in config {
                match k.as_str() {
                    "thinkingConfig" | "thinking_config" => {}
                    "candidateCount" | "candidate_count" if v == 1 => {}
                    "responseModalities" | "response_modalities"
                        if v.as_array().is_some_and(|a| a.iter().all(|s| s == "TEXT")) => {}
                    "responseMimeType" | "response_mime_type"
                        if v == "application/json"
                            || (v == "text/plain" && prompt.structured_output.is_none()) => {}
                    "responseSchema"
                    | "response_schema"
                    | "responseJsonSchema"
                    | "response_json_schema"
                    | "_responseJsonSchema" => {}
                    "candidateCount" | "candidate_count" if v.as_u64().is_some_and(|n| n > 1) => {
                        bail!(Unsupported("agy ACP supports one candidate".into()))
                    }
                    "responseModalities" | "response_modalities"
                        if v.as_array()
                            .is_some_and(|kinds| kinds.iter().all(Value::is_string)) =>
                    {
                        bail!(Unsupported("agy ACP supports text output only".into()))
                    }
                    "responseMimeType" | "response_mime_type" if v.is_string() => bail!(
                        Unsupported("agy ACP cannot honor the response MIME type".into())
                    ),
                    "candidateCount"
                    | "candidate_count"
                    | "responseModalities"
                    | "response_modalities"
                    | "responseMimeType"
                    | "response_mime_type" => bail!("invalid Gemini {k}"),
                    _ => prompt.unrepresented_settings.push(k.clone()),
                }
            }
        }
        Ok(prompt)
    }

    pub(crate) fn system_text(body: &Value) -> impl Iterator<Item = &str> {
        body.get("systemInstruction")
            .or_else(|| body.get("system_instruction"))
            .and_then(|system| system["parts"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|part| part["text"].as_str())
    }
}

fn json_schema_types(schema: &mut Value) {
    if let Some(value) = schema.get_mut("type")
        && let Some(kind) = value.as_str()
    {
        *value = kind.to_ascii_lowercase().into();
    }
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        for value in properties.values_mut() {
            json_schema_types(value);
        }
    }
    if let Some(items) = schema.get_mut("items") {
        json_schema_types(items);
    }
    for key in ["anyOf", "allOf", "oneOf"] {
        for value in schema
            .get_mut(key)
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            json_schema_types(value);
        }
    }
}

pub(crate) fn gemini_usage(value: &Value) -> Value {
    let mut usage = Map::new();
    let field = |key: &str| value[key].as_u64();
    let cache = field("cachedReadTokens")
        .unwrap_or(0)
        .saturating_add(field("cachedWriteTokens").unwrap_or(0));
    let total = field("totalTokens");
    let output = field("outputTokens");
    if let Some(input) = field("inputTokens") {
        // Recent CLI versions report uncached input. Earlier versions included
        // cached tokens. Use the reported total to distinguish the two shapes.
        let already_inclusive = output.zip(total).map_or(cache <= input, |(o, t)| {
            let sum = input.saturating_add(o);
            t.abs_diff(sum) <= t.abs_diff(sum.saturating_add(cache))
        });
        usage.insert(
            "promptTokenCount".into(),
            if already_inclusive {
                input
            } else {
                input.saturating_add(cache)
            }
            .into(),
        );
    }
    if let Some(output) = output {
        usage.insert(
            "candidatesTokenCount".into(),
            output
                .saturating_sub(field("thoughtTokens").unwrap_or(0))
                .into(),
        );
    }
    for (source, target) in [
        ("cachedReadTokens", "cachedContentTokenCount"),
        ("thoughtTokens", "thoughtsTokenCount"),
        ("totalTokens", "totalTokenCount"),
    ] {
        if let Some(n) = field(source) {
            usage.insert(target.into(), n.into());
        }
    }
    Value::Object(usage)
}
