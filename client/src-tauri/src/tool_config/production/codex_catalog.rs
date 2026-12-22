const CODEX_MANAGED_CATALOG_FILE: &str = "const-api.models.json";
const CODEX_MAX_CATALOG_CONTEXT: u64 = i64::MAX as u64 / 100;
const CODEX_GENERIC_BASE_INSTRUCTIONS: &str = "You are a coding assistant working in the user's workspace. Follow the user's instructions and repository guidance. Inspect relevant files before editing, preserve unrelated changes, use the available tools to complete the task, and verify your work. Report results and any remaining limitations clearly.";

fn codex_catalog_search_field(field: &ToolConfigOwnedField) -> bool {
    matches!(field.path.as_slice(), [ToolConfigFieldPath::Key(key)] if key == "web_search")
}

fn codex_managed_catalog_path() -> PathBuf {
    codex_home().join(CODEX_MANAGED_CATALOG_FILE)
}

fn uses_codex_managed_catalog(doc: &DocumentMut, expected: &Path) -> bool {
    doc.get("model_catalog_json")
        .and_then(Item::as_str)
        .is_some_and(|path| Path::new(path) == expected)
}

pub(crate) fn read_codex_cached_models() -> serde_json::Value {
    // Read-only reuse of Codex's own metadata, never modify its cache. Missing,
    // corrupt or oversized caches are optional; the generic catalog still works.
    let path = codex_home().join("models_cache.json");
    fs::metadata(&path)
        .ok()
        .filter(|metadata| metadata.len() <= 8 * 1024 * 1024)
        .and_then(|_| fs::read(&path).ok())
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or(serde_json::Value::Null)
}

pub(crate) fn codex_catalog_model_eligible(model: &ToolModelInfo) -> bool {
    model.tool_call
        && !model.id.trim().is_empty()
        && (model.output_modalities.is_empty()
            || model
                .output_modalities
                .iter()
                .any(|modality| modality == "text"))
}

// The public model list has already merged platform/local availability and
// normalized IDs. No inference probes are performed while configuring a tool.
pub(crate) fn build_codex_model_catalog(
    models: &[ToolModelInfo],
    cached: &serde_json::Value,
) -> Result<serde_json::Value> {
    let mut entries = BTreeMap::new();
    let mut priorities = HashMap::new();
    for model in models
        .iter()
        .filter(|model| codex_catalog_model_eligible(model))
    {
        let id = crate::config::public_model_name(&model.id);
        if id.is_empty() || entries.contains_key(&id) {
            continue;
        }
        // Exact identity only: never borrow another model's instructions,
        // reasoning limits, freeform tools or experimental Codex capabilities,
        // and never feed CONST's own cached generic entries back in as native.
        let native = cached
            .get("models")
            .and_then(serde_json::Value::as_array)
            .and_then(|models| {
                models.iter().find(|entry| {
                    entry.get("slug").and_then(serde_json::Value::as_str) == Some(id.as_str())
                        && !codex_cached_model_is_const_generated(entry)
                })
            });
        let mut entry = generic_codex_catalog_model(model);
        if let Some(native) = native.filter(|entry| codex_cached_model_complete(entry)).and_then(serde_json::Value::as_object) {
            // Keep newer native metadata while supplying the fields required
            // by older Codex catalog readers (which ignore newer fields).
            if let Some(object) = entry.as_object_mut() {
                object.extend(native.clone());
            }
            let supports_summary = native
                .get("supports_reasoning_summary_parameter")
                .or_else(|| native.get("supports_reasoning_summaries"))
                .cloned()
                .unwrap_or(serde_json::json!(true));
            entry["supports_reasoning_summaries"] = supports_summary.clone();
            entry["supports_reasoning_summary_parameter"] = supports_summary;
            if !native.contains_key("supports_parallel_tool_calls") {
                entry["supports_parallel_tool_calls"] = serde_json::json!(true);
            }
            if let Some(template) = entry
                .pointer("/model_messages/instructions_template")
                .and_then(serde_json::Value::as_str)
            {
                let personality = entry
                    .pointer("/model_messages/instructions_variables/personality_default")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                entry["base_instructions"] =
                    serde_json::json!(template.replace("{{ personality }}", personality));
            }
        }
        entry["slug"] = serde_json::json!(id);
        entry["display_name"] = serde_json::json!(id);
        entry["visibility"] = serde_json::json!("list");
        entry["supported_in_api"] = serde_json::json!(true);
        let (default, maximum) = codex_catalog_windows(model, native);
        entry["context_window"] = default.into();
        entry["max_context_window"] = maximum.into();
        priorities.insert(id.clone(), model.display_priority);
        entries.insert(id, entry);
    }
    if entries.is_empty() {
        return Err(anyhow!(
            "TOOL_CONFIG_MODELS_UNAVAILABLE: No text tool-calling models are available for Codex injection; existing configuration is unchanged."
        ));
    }
    let mut ordered_entries = entries.into_iter().collect::<Vec<_>>();
    ordered_entries.sort_by(|(a, _), (b, _)| priorities[b].cmp(&priorities[a]).then_with(|| a.cmp(b)));
    let models = ordered_entries
        .into_iter().map(|(_, entry)| entry)
        .enumerate()
        .map(|(index, mut entry)| {
            entry["priority"] = serde_json::json!(index);
            entry
        })
        .collect::<Vec<_>>();
    Ok(serde_json::json!({"models": models}))
}

fn codex_cached_model_is_const_generated(entry: &serde_json::Value) -> bool {
    entry.get("description").and_then(serde_json::Value::as_str) == Some(CONST_API_DISPLAY_NAME)
        && entry
            .pointer("/model_messages/instructions_template")
            .and_then(serde_json::Value::as_str)
            == Some(CODEX_GENERIC_BASE_INSTRUCTIONS)
}

fn codex_cached_model_complete(entry: &serde_json::Value) -> bool {
    entry
        .get("shell_type")
        .is_some_and(serde_json::Value::is_string)
        && entry
            .get("supported_reasoning_levels")
            .is_some_and(serde_json::Value::is_array)
        && entry
            .get("support_verbosity")
            .is_some_and(serde_json::Value::is_boolean)
        && entry
            .get("truncation_policy")
            .is_some_and(serde_json::Value::is_object)
        && (entry
            .get("base_instructions")
            .is_some_and(serde_json::Value::is_string)
            || entry
                .pointer("/model_messages/instructions_template")
                .is_some_and(serde_json::Value::is_string))
}

fn codex_catalog_windows(
    model: &ToolModelInfo,
    native: Option<&serde_json::Value>,
) -> (u64, u64) {
    let native_window = |field: &str| native?.get(field)?.as_u64().filter(|n| *n > 0);
    let native_default = native_window("context_window");
    // The native default controls ordinary compaction. The ceiling clamps a
    // user's explicit TOML override and therefore follows the usable route.
    let route = model.history_window_tokens();
    let maximum = route
        .or_else(|| native_window("max_context_window"))
        .or(native_default)
        .unwrap_or(32_768)
        .min(CODEX_MAX_CATALOG_CONTEXT);
    let default = native_default.or_else(|| {
        // A new installation may not yet have an official Codex cache.
        // Use the signed OpenAI model default, independent of other suppliers'
        // smaller default budgets. Third-party models keep their own route size.
        if route.is_some() && model.catalog_vendor == "openai" {
            crate::tool_model_metadata::catalog_model_token_limits(&model.id).context_tokens
        } else {
            None
        }
    });
    (default.unwrap_or(maximum).min(maximum), maximum)
}

fn generic_codex_catalog_model(model: &ToolModelInfo) -> serde_json::Value {
    let efforts = model
        .reasoning_efforts
        .iter()
        .filter(|effort| {
            matches!(
                effort.as_str(),
                "none" | "minimal" | "low" | "medium" | "high" | "xhigh"
            )
        })
        .map(|effort| serde_json::json!({"effort": effort, "description": effort}))
        .collect::<Vec<_>>();
    let default_effort = efforts
        .iter()
        .find(|effort| effort["effort"] == "medium")
        .or_else(|| efforts.first())
        .map(|effort| effort["effort"].clone());
    let normalized_id = crate::config::public_model_name(&model.id).to_ascii_lowercase();
    let is_gemini = model.catalog_vendor == "google"
        || normalized_id.starts_with("gemini-")
        || normalized_id.contains("/gemini-");
    let legacy_non_thinking_gemini = (normalized_id.starts_with("gemini-2.0-")
        || normalized_id.starts_with("gemini-1.")
        || normalized_id == "gemini-pro"
        || normalized_id == "gemini-pro-vision")
        && !normalized_id.contains("thinking");
    let has_reasoning = model.reasoning
        || efforts
            .iter()
            .any(|effort| effort["effort"].as_str() != Some("none"));
    let supports_summary = is_gemini && !legacy_non_thinking_gemini && has_reasoning;
    let instructions = CODEX_GENERIC_BASE_INSTRUCTIONS;
    serde_json::json!({
        "slug": model.id,
        "display_name": model.id,
        "description": "CONST API",
        "default_reasoning_level": default_effort,
        "supported_reasoning_levels": efforts,
        // `default` is supported by older Codex and an alias of unified_exec
        // in current Codex. It uses function tools, not native OpenAI tools.
        "shell_type": "default",
        "visibility": "list",
        "supported_in_api": true,
        "priority": 0,
        "availability_nux": null,
        "upgrade": null,
        "base_instructions": instructions,
        "supports_reasoning_summaries": supports_summary,
        "supports_parallel_tool_calls": false,
        "supports_reasoning_summary_parameter": supports_summary,
        "default_reasoning_summary": if supports_summary { "auto" } else { "none" },
        "support_verbosity": false,
        "default_verbosity": null,
        "apply_patch_tool_type": null,
        "truncation_policy": {"mode": "tokens", "limit": 10_000},
        "experimental_supported_tools": [],
        "input_modalities": if model.input_modalities.iter().any(|modality| modality == "image") {
            vec!["text", "image"]
        } else { vec!["text"] },
        "supports_search_tool": false,
        "supports_experimental_context": false,
        "use_responses_lite": false,
        "node_repl_disabled": true,
    })
}

fn codex_catalog_has_models(value: &serde_json::Value) -> bool {
    value.get("models").and_then(serde_json::Value::as_array)
        .is_some_and(|models| !models.is_empty())
}

fn check_codex_managed_catalog(result: &mut ToolApplyBuilder) -> Result<()> {
    let path = codex_managed_catalog_path();
    let value = read_json_or_default(&path, serde_json::Value::Null)?;
    if codex_catalog_has_models(&value) {
        observe_json(&path, &value, result)?;
    } else {
        // A deleted or empty directory can be rebuilt on the next explicit launch.
        let mut status = file_status_for(&path, &[])?;
        status.already_configured = false;
        status.changed = true;
        result.file_statuses.push(status);
    }
    Ok(())
}
