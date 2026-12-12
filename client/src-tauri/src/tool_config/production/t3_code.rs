fn t3_settings_path() -> PathBuf {
    tool_home_override_or_default("T3CODE_HOME", ".t3").join("userdata/settings.json")
}

fn t3_claude_home() -> PathBuf {
    crate::client_data_root().join("tools/t3-code/claude")
}

fn t3_instance_id(home: &Path) -> String {
    // The desktop and dev profiles can add or remove their own instance independently.
    format!(
        "const-api-{}",
        &hex::encode(Sha256::digest(home.to_string_lossy().as_bytes()))[..12]
    )
}

fn t3_owned_instance(instance: &serde_json::Value, home: &Path) -> bool {
    instance["driver"] == "claudeAgent"
        && instance
            .pointer("/config/homePath")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|path| Path::new(path) == home)
}

#[cfg(target_os = "windows")]
fn t3_desktop_shim_missing_target(path: &Path) -> bool {
    if !path
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("t3.cmd"))
        || !fs::metadata(path).is_ok_and(|file| file.len() <= 16 * 1024)
    {
        return false;
    }
    let Ok(script) = fs::read_to_string(path) else {
        return false;
    };
    if !script
        .lines()
        .any(|line| line.starts_with("rem Written by T3 Code:"))
    {
        return false;
    }
    script
        .lines()
        .find_map(|line| {
            line.strip_prefix("if exist \"")?
                .strip_suffix("\" goto run")
        })
        .is_some_and(|target| !Path::new(&target.replace("%%", "%")).is_file())
}

fn configure_t3_code(
    base_url: &str,
    api_key: &str,
    models: Option<&[ToolModelInfo]>,
) -> Result<ToolApplyResult> {
    let path = t3_settings_path();
    let home = t3_claude_home();
    let auth_path = home.join("settings.json");
    let id = t3_instance_id(&home);
    let mut root = read_json_or_default(&path, serde_json::json!({}))?;
    let mut claude = read_json_or_default(&auth_path, serde_json::json!({}))?;
    if !root.is_object()
        || root
            .get("providerInstances")
            .is_some_and(|p| !p.is_object())
        || !claude.is_object()
        || claude.get("env").is_some_and(|p| !p.is_object())
    {
        return Err(anyhow!(
            "T3 Code providerInstances and Claude settings.env must be objects"
        ));
    }
    let endpoint = tool_surface_url(base_url, "anthropic");
    // T3 reads the Claude instance's user settings during both the auth probe
    // and inference. Its shared settings/export never has to contain the key.
    claude["env"]["ANTHROPIC_BASE_URL"] = serde_json::json!(endpoint);
    claude["env"]["ANTHROPIC_AUTH_TOKEN"] = serde_json::json!(api_key);
    claude["env"]["ANTHROPIC_API_KEY"] = serde_json::json!("");
    let mut result = ToolApplyBuilder::default();
    if let Some(models) = models {
        let models = configured_additional_tool_models("T3 Code", models)?;
        if let Some(existing) = root["providerInstances"].get(&id)
            && !t3_owned_instance(existing, &home)
        {
            return Err(anyhow!(
                "T3 Code provider instance {id} already belongs to a different configuration"
            ));
        }
        let instance = &mut root["providerInstances"][&id];
        instance["driver"] = "claudeAgent".into();
        instance["displayName"] = if crate::config::development_profile_active() {
            "CONST API (Dev)"
        } else {
            CONST_API_DISPLAY_NAME
        }
        .into();
        instance["enabled"] = true.into();
        instance["config"]["enabled"] = true.into();
        instance["config"]["homePath"] = serde_json::json!(home);
        instance["config"]["customModels"] = models
            .iter()
            .map(|model| {
                let name = model.display_name.trim();
                if name.is_empty() || name == model.id {
                    serde_json::json!(model.id)
                } else {
                    serde_json::json!({"slug": model.id, "name": name})
                }
            })
            .collect::<Vec<_>>()
            .into();
        if !models.iter().any(|m| claude["model"] == m.id) {
            claude["model"] = serde_json::json!(models[0].id);
        }
        with_tool_config_file_transaction("t3-code", &[auth_path.clone(), path.clone()], || {
            write_json_with_backup(&auth_path, &claude, "t3-code", &mut result)?;
            write_json_with_backup(&path, &root, "t3-code", &mut result)
        })?;
    } else {
        let instance = &root["providerInstances"][&id];
        let configured = t3_owned_instance(instance, &home)
            && instance["enabled"] != false
            && instance["config"]["enabled"] != false
            && instance["config"]["customModels"]
                .as_array()
                .is_some_and(|models| !models.is_empty());
        observe_json(&auth_path, &claude, &mut result)?;
        observe_json(&path, &root, &mut result)?;
        let mut result = result.finish("t3-code");
        result.already_configured &= configured;
        return Ok(result);
    }
    Ok(result.finish("t3-code"))
}

fn remove_t3_code_config() -> Result<ToolApplyResult> {
    let path = t3_settings_path();
    let home = t3_claude_home();
    let id = t3_instance_id(&home);
    remove_tool_config_with_json_cleanup("t3-code", &path, None, |root, _| {
        if !t3_owned_instance(&root["providerInstances"][&id], &home) {
            return Ok(false);
        }
        if let Some(providers) = root["providerInstances"].as_object_mut() {
            providers.remove(&id);
        }
        Ok(true)
    })
}
