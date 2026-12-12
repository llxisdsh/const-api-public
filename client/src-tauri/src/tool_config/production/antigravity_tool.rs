// Consumer settings are scoped to the launched CLI. The user's Google login and
// the supplier's separate `agy acp` processes never read this overlay.
fn agy_tool_overlay_path() -> PathBuf {
    crate::client_data_root().join("tools/agy/settings.json")
}

fn agy_tool_default(settings: &serde_json::Value) -> Option<&str> {
    let id = settings.get("model")?.as_str()?;
    let row = settings
        .get("customModelsConfig")?
        .get("customModels")?
        .get(id)?;
    (settings["modelProvider"] == "gemini"
        && row["modelId"] == id
        && row["modelName"]
            .as_str()
            .is_some_and(|name| name.starts_with("gemini-api://")))
    .then_some(id)
}

fn apply_agy_tool_config(models: &[ToolModelInfo]) -> Result<ToolApplyResult> {
    let mut models = configured_additional_tool_models("Antigravity CLI", models)?;
    let path = agy_tool_overlay_path();
    let previous = read_json_or_default(&path, serde_json::Value::Null)?;
    let mut catalog = serde_json::Map::new();
    for model in &mut models {
        let wire_id = model.id.trim();
        // Native model names can overlap with the gateway's. The picker ID
        // identifies this entry; only modelName is sent to the Gemini endpoint.
        let selector = format!("const-{wire_id}");
        let label = model.display_name.trim();
        let mut entry = serde_json::json!({
            "modelId": selector,
            "modelName": format!("gemini-api://{}", urlencoding::encode(wire_id)),
            "label": format!("{} (CONST)", if label.is_empty() { wire_id } else { label }),
            "apiProvider": "API_PROVIDER_GOOGLE_GEMINI",
            "modelFeatures": {
                "supportsToolCalls": model.tool_call,
                "supportsImages": model.input_modalities.iter().any(|s| s == "image"),
                "zeroShotCapable": true
            }
        });
        if let Some(window) = model.history_window_tokens() {
            entry["maxTokens"] = window.into();
        }
        catalog.insert(selector.clone(), entry);
        model.id = selector;
    }
    let selected = agy_tool_default(&previous)
        .filter(|id| catalog.contains_key(*id))
        .unwrap_or(&models[0].id);
    let settings = serde_json::json!({
        "modelProvider": "gemini",
        "model": selected,
        "customModelsConfig": {"customModels": catalog},
    });
    let content =
        json_text_with_model_order(&settings, &["customModelsConfig", "customModels"], &models)?;
    let mut result = ToolApplyBuilder::default();
    write_text_with_backup(&path, &content, "antigravity-cli", &mut result)?;
    Ok(result.finish("antigravity-cli"))
}

fn check_agy_tool_config() -> Result<ToolApplyResult> {
    let path = agy_tool_overlay_path();
    let settings = read_json_or_default(&path, serde_json::Value::Null)?;
    let mut result = ToolApplyBuilder::default();
    observe_json(&path, &settings, &mut result)?;
    let mut result = result.finish("antigravity-cli");
    result.already_configured &= agy_tool_default(&settings).is_some();
    Ok(result)
}

pub(crate) fn launch_agy_tool(
    base_url: &str,
    api_key: &str,
    context: Option<&ToolConfigLaunchContext<'_>>,
) -> Result<(String, PathBuf)> {
    let overlay = agy_tool_overlay_path();
    let settings = read_json_or_default(&overlay, serde_json::Value::Null)?;
    let selected = agy_tool_default(&settings)
        .context("Antigravity CLI has no configured CONST model; configure the tool first")?;
    let location = locate_tool_program("antigravity-cli")?;
    require_unambiguous_tool_program("antigravity-cli", &location.candidates)?;
    let candidate = select_tool_launch_candidate("antigravity-cli", &location.candidates)
        .context("TOOL_START_CANDIDATE_MISSING: Antigravity CLI (agy)")?;
    let path = command_launch_path(Path::new(&candidate.path));
    let endpoint = tool_surface_url(base_url, "gemini");
    launch_command_tool_with_env_and_args(
        "antigravity-cli",
        &path,
        &[
            "--settings",
            &overlay.to_string_lossy(),
            "--model",
            selected,
        ],
        &gemini_cli_child_environment(&endpoint, api_key),
        &["GOOGLE_API_KEY", "GOOGLE_GENAI_USE_VERTEXAI"],
        context,
    )?;
    Ok(("Started Antigravity CLI with CONST models".into(), path))
}
