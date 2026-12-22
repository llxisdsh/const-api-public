// CLI profiles that share the normal preview, manifest and backup lifecycle.
// None of the paths below are probed by starting the vendor's executable.
const OPENCLAUDE_CONST_PROFILE: &str = "const-api";
const JCODE_KEY_ENV: &str = "JCODE_PROVIDER_CONST_API_API_KEY";

fn agent_override(name: &str) -> Option<PathBuf> {
    if test_home_active() {
        None
    } else {
        nonempty_env_path(name).map(expand_tool_home_path)
    }
}

fn kilo_config_path() -> Result<PathBuf> {
    let directory = agent_override("KILO_CONFIG_DIR")
        .map(resolve_tool_path_override)
        .transpose()?;
    if directory.is_none()
        && let Some(file) = agent_override("KILO_CONFIG")
    {
        return resolve_tool_path_override(file);
    }
    let root = directory.unwrap_or_else(|| xdg_tool_config_root().join("kilo"));
    let jsonc = root.join("kilo.jsonc");
    Ok(if jsonc.exists() {
        jsonc
    } else {
        root.join("kilo.json")
    })
}

fn omp_agent_dir(root: PathBuf, profile: &str, directory: Option<PathBuf>) -> Result<PathBuf> {
    let name = profile.trim();
    if name.is_empty() || name == "default" {
        return Ok(directory.unwrap_or_else(|| root.join("agent")));
    }
    // Named profiles take precedence over PI_CODING_AGENT_DIR. Match OMP's
    // portable component grammar before using this environment value in a path.
    let stem = name.split('.').next().unwrap_or_default();
    if name.len() > 64
        || name.ends_with('.')
        || !name.as_bytes()[0].is_ascii_alphanumeric()
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
        || matches!(stem, "con" | "prn" | "aux" | "nul")
        || ((stem.starts_with("com") || stem.starts_with("lpt"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit())
    {
        return Err(anyhow!("Invalid OMP_PROFILE or PI_PROFILE"));
    }
    Ok(root.join("profiles").join(name).join("agent"))
}

fn terminal_agent_config_path(tool: &str) -> Result<PathBuf> {
    Ok(match tool {
        "omp" => {
            let profile = if test_home_active() {
                String::new()
            } else {
                std::env::var("OMP_PROFILE")
                    .or_else(|_| std::env::var("PI_PROFILE"))
                    .unwrap_or_default()
            };
            let root =
                home_dir().join(agent_override("PI_CONFIG_DIR").unwrap_or_else(|| ".omp".into()));
            let dir = omp_agent_dir(root, &profile, agent_override("PI_CODING_AGENT_DIR"))?;
            first_existing_config(dir, &["models.yml", "models.yaml"])
        }
        "prime-agent" => {
            tool_home_override_or_default("PRIME_AGENT_CODING_AGENT_DIR", ".prime/agent")
                .join("models.json")
        }
        "crush" => agent_override("CRUSH_GLOBAL_CONFIG")
            .unwrap_or_else(|| xdg_tool_config_root().join("crush"))
            .join("crush.json"),
        "droid" => home_dir().join(".factory/settings.json"),
        "continue" => {
            tool_home_override_or_default("CONTINUE_GLOBAL_DIR", ".continue").join("config.yaml")
        }
        "openclaude" => {
            let custom = agent_override("OPENCLAUDE_CONFIG_DIR");
            let legacy = custom
                .clone()
                .unwrap_or_else(|| home_dir().join(".openclaude"))
                .join(".config.json");
            if legacy.exists() {
                legacy
            } else {
                let filename = if !test_home_active()
                    && nonempty_env_path("OPENCLAUDE_CUSTOM_OAUTH_URL").is_some()
                {
                    ".openclaude-custom-oauth.json"
                } else {
                    ".openclaude.json"
                };
                custom.unwrap_or_else(home_dir).join(filename)
            }
        }
        _ => return Err(anyhow!("unknown agent: {tool}")),
    })
}

fn read_agent_document(tool: &str, path: &Path) -> Result<Value> {
    let mut root = if tool_config_format(path) == ToolConfigFormat::Yaml {
        let raw = read_text_or_empty(path)?;
        if raw.trim().is_empty() {
            // OMP migrates legacy JSON only when neither YAML file exists.
            // Creating an empty provider list here would hide the old models.
            if tool == "omp" && !path.exists() {
                read_agent_jsonc(&path.with_extension("json"))?
            } else {
                serde_json::json!({})
            }
        } else {
            serde_yaml::from_str::<Value>(&raw).map_err(|err| {
                let loc = err
                    .location()
                    .map(|p| format!("{}:{}", p.line(), p.column()))
                    .unwrap_or_default();
                anyhow!("Invalid YAML {} {loc}", path.display())
            })?
        }
    } else if matches!(tool, "prime-agent" | "crush") {
        read_agent_jsonc(path)?
    } else {
        read_json_or_default(path, serde_json::json!({}))?
    };
    let obj = root
        .as_object_mut()
        .ok_or_else(|| anyhow!("Expected an object in {}", path.display()))?;
    if matches!(tool, "omp" | "prime-agent" | "crush") {
        let providers = obj
            .entry("providers")
            .or_insert_with(|| serde_json::json!({}))
            .as_object_mut()
            .ok_or_else(|| anyhow!("Invalid providers in {}", path.display()))?;
        if providers
            .get(ADDITIONAL_CONST_API_PROVIDER_ID)
            .is_some_and(|p| !p.is_object())
        {
            return Err(anyhow!("Invalid const-api provider in {}", path.display()));
        }
    }
    Ok(root)
}

fn configure_terminal_agent(
    tool: &str,
    base_url: &str,
    api_key: &str,
    models: Option<&[ToolModelInfo]>,
    mut protocol: ToolProtocol,
) -> Result<ToolApplyResult> {
    if tool == "jcode" {
        return configure_jcode(base_url, api_key, models);
    }
    let path = terminal_agent_config_path(tool)?;
    let mut root = read_agent_document(tool, &path)?;
    // The YAML is new, but providers imported from OMP's legacy JSON belong
    // to the user. Only changes relative to that document are ours to undo.
    let migrated = (tool == "omp" && models.is_some() && !path.exists()).then(|| root.clone());
    let configured = match tool {
        "omp" | "prime-agent" => {
            if models.is_none() {
                protocol = pi_protocol(&root);
            }
            let ids =
                upsert_pi_compatible_config(tool, &mut root, base_url, api_key, models, protocol)?;
            !ids.is_empty()
                && root["providers"]["const-api"]["models"]
                    .as_array()
                    .is_some_and(|entries| {
                        entries.iter().all(|row| {
                            row["id"].as_str().is_some_and(|id| !id.trim().is_empty())
                                && row["api"].as_str().and_then(pi_sdk_protocol).is_some()
                        })
                    })
        }
        "crush" => upsert_crush_provider(&mut root, base_url, api_key, models, &mut protocol),
        "droid" | "continue" | "openclaude" => configure_shared_agent_list(
            tool,
            &path,
            &mut root,
            base_url,
            api_key,
            models,
            &mut protocol,
        )?,
        _ => return Err(anyhow!("unknown agent: {tool}")),
    };
    let content = if tool_config_format(&path) == ToolConfigFormat::Yaml {
        serde_yaml::to_string(&root)?
    } else {
        json_text(&root)?
    };
    // Droid exposes the native protocol of each row but has no global
    // fallback field. Keep the menu choice in CONST's own file record.
    let mut result = ToolApplyBuilder {
        migrated,
        fallback_protocol: (tool == "droid").then_some(protocol),
        ..Default::default()
    };
    if models.is_some() {
        write_text_with_backup(&path, &content, tool, &mut result)?;
    } else {
        observe_text(&path, &content, &mut result)?;
    }
    let mut result = result.finish(tool);
    result.already_configured &= configured;
    attach_tool_protocol(&mut result, protocol);
    Ok(result)
}

fn agent_model_name(model: &ToolModelInfo) -> &str {
    if model.display_name.trim().is_empty() {
        model.id.trim()
    } else {
        model.display_name.trim()
    }
}

fn upsert_crush_provider(
    root: &mut Value,
    base_url: &str,
    api_key: &str,
    models: Option<&[ToolModelInfo]>,
    protocol: &mut ToolProtocol,
) -> bool {
    let provider = &mut root["providers"][ADDITIONAL_CONST_API_PROVIDER_ID];
    if models.is_none() {
        *protocol = match provider["type"].as_str() {
            Some("responses") => ToolProtocol::OpenAiResponses,
            Some("messages") => ToolProtocol::AnthropicMessages,
            _ => ToolProtocol::OpenAiChat,
        };
    }
    let kind = match protocol {
        ToolProtocol::OpenAiResponses => "responses",
        ToolProtocol::AnthropicMessages => "messages",
        _ => "completions",
    };
    provider["type"] = kind.into();
    provider["name"] = CONST_API_DISPLAY_NAME.into();
    // Crush appends /v1/messages itself, while its two OpenAI clients
    // expect the version to be part of the configured base.
    provider["base_url"] = tool_surface_url(base_url, protocol.surface()).into();
    provider["api_key"] = api_key.into();
    if provider["disable"] == true {
        provider.as_object_mut().unwrap().remove("disable");
    }
    if let Some(models) = models {
        provider["models"] = Value::Array(models.iter().map(|model| {
            serde_json::json!({
                "id": model.id.trim(), "name": agent_model_name(model),
                "context_window": model.history_window_tokens().unwrap_or(128_000),
                "default_max_tokens": model.output_tokens.unwrap_or(16_384),
                "capabilities": {
                    "vision": model.input_modalities.iter().any(|s|s=="image"),
                    "audio": model.input_modalities.iter().any(|s|s=="audio"),
                },
                "reasoning": {"thinking": if model.reasoning { "toggleable" } else { "none" }},
            })
        }).collect());
    }
    provider["models"].as_array().is_some_and(|rows| {
        !rows.is_empty()
            && rows
                .iter()
                .all(|r| r["id"].as_str().is_some_and(|id| !id.trim().is_empty()))
    })
}

// If every model uses a native protocol, changing the fallback leaves Droid's
// settings untouched. Commit only the preference, after the read-only preview.
fn remember_unchanged_droid_fallback(preview: &ToolApplyResult) -> Result<()> {
    let protocol = preview
        .details
        .get("tool_protocol")
        .context("Missing Droid fallback protocol")?;
    let path = &preview
        .file_statuses
        .first()
        .context("Missing Droid settings path")?
        .path;
    let _guard = tool_config_manifest_lock()
        .lock()
        .map_err(|_| anyhow!("TOOL_CONFIG_MANIFEST_LOCK_POISONED: manifest lock poisoned"))?;
    let mut manifest = load_tool_config_manifest()?;
    let file = manifest
        .files
        .get_mut(path)
        .filter(|file| file.tool == "droid")
        .context("Missing Droid settings record")?;
    if file.fallback_protocol.as_ref() != Some(protocol) {
        file.fallback_protocol = Some(protocol.clone());
        save_tool_config_manifest(&manifest)?;
    }
    Ok(())
}

fn droid_model(model: &ToolModelInfo, protocol: ToolProtocol) -> Value {
    // Factory selects by the unique custom ID, independent of the display name.
    let id = model.id.trim();
    let mut row = serde_json::json!({
        "id": format!("custom:const-api-{}", &sha256_hex(id.as_bytes())[..24]),
        "displayName": format!("CONST API · {}",agent_model_name(model)),
        "model": id,
        "provider": match tool_model_protocol("droid", model, protocol) {
            ToolProtocol::OpenAiResponses => "openai",
            ToolProtocol::AnthropicMessages => "anthropic",
            _ => "generic-chat-completion-api",
        },
        "noImageSupport": !model.input_modalities.iter().any(|s| s == "image"),
    });
    if let Some(n) = model.output_tokens {
        row["maxOutputTokens"] = n.into();
    }
    if let Some(n) = model.maximum_input_tokens().filter(|n| *n > 0) {
        row["maxContextLimit"] = n.into();
    }
    row
}

fn continue_model(model: &ToolModelInfo) -> Value {
    let mut capabilities = Vec::new();
    if model.tool_call {
        capabilities.push("tool_use");
    }
    if model.input_modalities.iter().any(|s| s == "image") {
        capabilities.push("image_input");
    }
    let mut row = serde_json::json!({
        "name": format!("CONST API · {}", model.id.trim()),
        "model": model.id.trim(),
        "roles": ["chat","edit","apply"],
        "capabilities": capabilities,
    });
    if let Some(n) = model.history_window_tokens() {
        row["contextLength"] = n.into();
    }
    if let Some(n) = model.output_tokens {
        row["defaultCompletionOptions"]["maxTokens"] = n.into();
    }
    row
}

fn agent_list_models(
    tool: &str,
    models: &[ToolModelInfo],
    protocol: ToolProtocol,
) -> Result<Vec<Value>> {
    match tool {
        "droid" => Ok(models
            .iter()
            .map(|model| droid_model(model, protocol))
            .collect()),
        "continue" => Ok(models.iter().map(continue_model).collect()),
        "openclaude" => {
            // OpenClaude uses one wire format and splits this field on commas and semicolons.
            let ids = models
                .iter()
                .map(|model| model.id.trim())
                .filter(|id| !id.contains([',', ';']))
                .collect::<Vec<_>>();
            if ids.is_empty() {
                return Err(anyhow!("TOOL_CONFIG_MODELS_UNAVAILABLE: OpenClaude"));
            }
            Ok(vec![serde_json::json!({
                "id": OPENCLAUDE_CONST_PROFILE, "name": CONST_API_DISPLAY_NAME, "provider": "custom",
                "model": ids.join(", "),
                "apiFormat": if protocol==ToolProtocol::OpenAiResponses { "responses" } else { "chat_completions" },
            })])
        }
        _ => Err(anyhow!("unknown shared model list: {tool}")),
    }
}

// Only rows created in this specific file by this profile are replaceable.
// A user-created row with the same display name, endpoint or prefix is unrelated.
fn managed_agent_rows(
    tool: &str,
    path: &Path,
    collection: &str,
    saved_protocol: Option<&mut ToolProtocol>,
) -> Result<BTreeSet<ToolConfigFieldPath>> {
    with_tool_config_presence_files(tool, |files| {
        let Some(file) = files.iter().find(|file| file.path == path) else {
            return Ok(BTreeSet::new());
        };
        if let (Some(protocol), Some(fallback)) = (saved_protocol, file.fallback_protocol) {
            *protocol = fallback;
        }
        Ok(file
            .fields
            .iter()
            .filter_map(|field| match field.path.as_slice() {
                [ToolConfigFieldPath::Key(list), identity]
                    if list == collection && field.applied_sha256.is_none() =>
                {
                    Some(identity.clone())
                }
                _ => None,
            })
            .collect())
    })
}

// Keep user settings such as Droid extraArgs and Continue sampling options.
// Clear stale generated limits if a refreshed model no longer declares them.
fn refresh_agent_row(tool: &str, mut old: Value, mut generated: Value) -> Value {
    let fields = old.as_object_mut().expect("identified agent row");
    let updates = generated.as_object_mut().expect("generated agent row");
    match tool {
        "droid" => {
            fields.remove("maxOutputTokens");
            fields.remove("maxContextLimit");
        }
        "continue" => {
            fields.remove("contextLength");
            if let Some(options) = fields
                .get_mut("defaultCompletionOptions")
                .and_then(Value::as_object_mut)
            {
                options.remove("maxTokens");
                if let Some(limits) = updates.remove("defaultCompletionOptions") {
                    options.insert("maxTokens".into(), limits["maxTokens"].clone());
                }
            }
        }
        _ => {}
    }
    fields.append(updates);
    old
}

fn shared_agent_collection(tool: &str) -> Option<&'static str> {
    match tool {
        "droid" => Some("customModels"),
        "continue" => Some("models"),
        "openclaude" => Some("providerProfiles"),
        _ => None,
    }
}

fn agent_row_conflict(path: &Path) -> anyhow::Error {
    anyhow!(
        serde_json::json!({
            "code": "tool_config_agent_row_conflict",
            "params": { "path": path.display().to_string() }
        })
        .to_string()
    )
}

// Applying and removing must agree on the row identity. A duplicate can be
// introduced by the user after we wrote the file, before cancellation.
fn unique_agent_row_identities(
    path: &Path,
    collection: &str,
    rows: &[Value],
) -> Result<BTreeSet<ToolConfigFieldPath>> {
    let mut ids = BTreeSet::new();
    for identity in rows
        .iter()
        .filter_map(|row| collection_entry_identity(collection, row))
    {
        if !ids.insert(identity) {
            return Err(agent_row_conflict(path));
        }
    }
    Ok(ids)
}

fn ensure_continue_metadata(root: &mut Value, path: &Path) -> Result<()> {
    let obj = root
        .as_object_mut()
        .context("Expected a Continue configuration object")?;
    for (key, default) in [
        ("name", "Local Config"),
        ("version", "1.0.0"),
        ("schema", "v1"),
    ] {
        if obj
            .entry(key)
            .or_insert_with(|| default.into())
            .as_str()
            .is_none_or(|v| v.trim().is_empty())
        {
            return Err(anyhow!("Invalid Continue {key} in {}", path.display()));
        }
    }
    Ok(())
}

fn configure_shared_agent_list(
    tool: &str,
    path: &Path,
    root: &mut Value,
    base_url: &str,
    api_key: &str,
    models: Option<&[ToolModelInfo]>,
    protocol: &mut ToolProtocol,
) -> Result<bool> {
    let collection = shared_agent_collection(tool).context("Unknown shared agent list")?;
    if tool == "continue" {
        // Do not shadow an unconverted Continue config.json with an empty YAML profile.
        let legacy = path.with_extension("json");
        if !path.exists() && legacy.exists() && models.is_some() {
            return Err(anyhow!(
                serde_json::json!({
                    "code": "tool_config_continue_legacy",
                    "params": { "path": legacy.display().to_string() }
                })
                .to_string()
            ));
        }
        ensure_continue_metadata(root, path)?;
    } else if tool == "openclaude" {
        root["activeProviderProfileId"] = OPENCLAUDE_CONST_PROFILE.into();
    }
    let owned = managed_agent_rows(
        tool,
        path,
        collection,
        models.is_none().then_some(&mut *protocol),
    )?;
    let rows = root
        .as_object_mut()
        .unwrap()
        .entry(collection)
        .or_insert_with(|| serde_json::json!([]))
        .as_array_mut()
        .ok_or_else(|| anyhow!("Invalid {collection} in {}", path.display()))?;
    let owned_id =
        |row: &Value| collection_entry_identity(collection, row).filter(|id| owned.contains(id));
    let mut identities = unique_agent_row_identities(path, collection, rows)?;
    let managed = if let Some(models) = models {
        let mut previous = BTreeMap::new();
        rows.retain_mut(|row| {
            if let Some(id) = owned_id(row) {
                previous.insert(id, row.take());
                return false;
            }
            true
        });
        let start = rows.len();
        for entry in agent_list_models(tool, models, *protocol)? {
            let id = collection_entry_identity(collection, &entry)
                .context("Missing agent model identity")?;
            if let Some(old) = previous.remove(&id) {
                rows.push(refresh_agent_row(tool, old, entry));
            } else if !identities.insert(id) {
                return Err(agent_row_conflict(path));
            } else {
                rows.push(entry);
            }
        }
        rows[start..].iter_mut().collect::<Vec<_>>()
    } else {
        // Check connections in place. Users can add and reorder other profiles.
        let existing: Vec<_> = rows
            .iter_mut()
            .filter(|row| owned_id(row).is_some())
            .collect();
        if existing.is_empty() || existing.len() != owned.len() {
            return Ok(false);
        }
        existing
    };
    for row in managed {
        if row["model"].as_str().is_none_or(|id| id.trim().is_empty()) {
            return Ok(false);
        }
        let surface = match tool {
            "droid" => {
                let selected = match row["provider"].as_str() {
                    Some("openai") => ToolProtocol::OpenAiResponses,
                    Some("anthropic") => ToolProtocol::AnthropicMessages,
                    Some("generic-chat-completion-api") => ToolProtocol::OpenAiChat,
                    _ => return Ok(false),
                };
                selected.surface()
            }
            "openclaude" => {
                row["provider"] = "custom".into();
                if models.is_none() {
                    *protocol = match row["apiFormat"].as_str() {
                        Some("responses") => ToolProtocol::OpenAiResponses,
                        Some("chat_completions") => ToolProtocol::OpenAiChat,
                        _ => return Ok(false),
                    };
                }
                "v1"
            }
            _ => {
                row["provider"] = "openai".into();
                row["useLegacyCompletionsEndpoint"] = false.into();
                row["useResponsesApi"] = false.into();
                "v1"
            }
        };
        row["apiKey"] = api_key.into();
        let endpoint = tool_surface_url(base_url, surface);
        if tool == "continue" {
            row["apiBase"] = format!("{endpoint}/").into();
        } else {
            row["baseUrl"] = endpoint.into();
        }
    }
    Ok(true)
}

fn jcode_paths() -> Result<(PathBuf, PathBuf)> {
    let (config, private) = if let Some(root) = agent_override("JCODE_HOME") {
        (root.join("config.toml"), root.join("config/jcode"))
    } else {
        let config_root = if test_home_active() {
            home_dir().join(".config")
        } else {
            dirs::config_dir().context("No jcode user configuration directory")?
        };
        (
            home_dir().join(".jcode/config.toml"),
            config_root.join("jcode"),
        )
    };
    Ok((config, private.join("provider-const-api.env")))
}

fn jcode_table<'a>(table: &'a mut Table, key: &str) -> Result<&'a mut Table> {
    table
        .entry(key)
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_mut()
        .ok_or_else(|| anyhow!("Expected jcode TOML table {key}"))
}

fn configure_jcode(
    base_url: &str,
    api_key: &str,
    models: Option<&[ToolModelInfo]>,
) -> Result<ToolApplyResult> {
    let (path, key_path) = jcode_paths()?;
    let mut document = read_text_or_empty(&path)?
        .parse::<DocumentMut>()
        .map_err(|err| tool_config_file_error("parse", &path, err.into()))?;
    let previous = document
        .get("provider")
        .and_then(|p| p.get("default_model"))
        .and_then(Item::as_str)
        .unwrap_or_default()
        .to_string();
    let providers = jcode_table(document.as_table_mut(), "providers")?;
    let profile = jcode_table(providers, ADDITIONAL_CONST_API_PROVIDER_ID)?;
    profile["type"] = toml_value("openai-compatible");
    profile["base_url"] = toml_value(tool_surface_url(base_url, "v1"));
    profile["auth"] = toml_value("bearer");
    profile["api_key_env"] = toml_value(JCODE_KEY_ENV);
    profile["env_file"] = toml_value("provider-const-api.env");
    profile["requires_api_key"] = toml_value(true);
    for conflict in ["api_key", "auth_header", "api"] {
        profile.remove(conflict);
    }
    let mut selected = previous;
    if let Some(models) = models {
        if !models.iter().any(|m| m.id.trim() == selected) {
            selected = models[0].id.trim().to_string();
        }
        let mut entries = toml_edit::ArrayOfTables::new();
        for model in models {
            let mut entry = Table::new();
            entry["id"] = toml_value(model.id.trim());
            entry["reasoning"] = toml_value(model.reasoning);
            if let Some(n) = model
                .history_window_tokens()
                .and_then(|n| i64::try_from(n).ok())
            {
                entry["context_window"] = toml_value(n);
            }
            let mut inputs = toml_edit::Array::new();
            inputs.push("text");
            if model.input_modalities.iter().any(|m| m == "image") {
                inputs.push("image");
            }
            entry["input"] = toml_value(inputs);
            entries.push(entry);
        }
        profile["models"] = Item::ArrayOfTables(entries);
        profile["default_model"] = toml_value(&selected);
    }
    let valid = !selected.is_empty()
        && profile
            .get("models")
            .and_then(Item::as_array_of_tables)
            .is_some_and(|rows| {
                rows.iter()
                    .any(|row| row.get("id").and_then(Item::as_str) == Some(selected.as_str()))
            });
    let defaults = jcode_table(document.as_table_mut(), "provider")?;
    defaults["default_provider"] = toml_value(ADDITIONAL_CONST_API_PROVIDER_ID);
    defaults["default_model"] = toml_value(selected);
    let config = document.to_string();
    let key_file = upsert_env_vars(&read_text_or_empty(&key_path)?, &[(JCODE_KEY_ENV, api_key)]);
    let mut result = ToolApplyBuilder::default();
    if models.is_some() {
        with_tool_config_file_transaction("jcode", &[path.clone(), key_path.clone()], || {
            write_text_with_backup(&key_path, &key_file, "jcode", &mut result)?;
            write_text_with_backup(&path, &config, "jcode", &mut result)
        })?;
    } else {
        observe_text(&path, &config, &mut result)?;
        observe_text(&key_path, &key_file, &mut result)?;
    }
    let mut result = result.finish("jcode");
    result.already_configured &= valid;
    attach_tool_protocol(&mut result, ToolProtocol::OpenAiChat);
    Ok(result)
}
