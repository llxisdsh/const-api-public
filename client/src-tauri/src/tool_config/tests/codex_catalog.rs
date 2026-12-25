fn catalog_test_model(id: &str) -> ToolModelInfo {
    ToolModelInfo {
        id: id.to_string(),
        tool_call: true,
        context_tokens: Some(65_536),
        output_tokens: Some(8_192),
        input_modalities: vec!["text".into()],
        output_modalities: vec!["text".into()],
        ..Default::default()
    }
}

#[test]
fn codex_written_catalog_follows_injection_settings_on_each_apply() {
    with_temp_home(|_| {
        let payload = serde_json::json!({
            "data": [
                {"id": "aaa-unlisted"},
                {"id": "z-extra"},
                {"id": "demo-first"},
                {"id": "demo-hidden"},
                {"id": "demo-no-tool", "const_api": {"capability_states": {"tool_calls": false}}}
            ],
            "const_api_model_presentation": {"schema_version": 1, "rules": [
                {"pattern": "demo-hidden", "hidden": true},
                {"pattern": "demo-*", "priority": 50, "hidden": false}
            ]}
        });
        let mut config = crate::default_config();
        let settings = &mut config.tool_model_injection;
        settings.extra_models = vec!["z-*".into(), "demo-hidden".into()];
        let path = codex_managed_catalog_path();
        for (all, expected) in [
            (true, vec!["demo-first", "aaa-unlisted", "z-extra"]),
            (false, vec!["demo-first", "z-extra"]),
        ] {
            settings.all_models = all;
            let models = settings.select_from_payload("codex", &payload).unwrap();
            let catalog = build_codex_model_catalog(&models, &serde_json::Value::Null).unwrap();
            apply_test_codex_catalog(&catalog).unwrap();
            let stored = read_json_or_default(&path, serde_json::Value::Null).unwrap();
            let slugs = stored["models"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| entry["slug"].as_str().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(slugs, expected);
        }

        let mut incompatible = payload;
        incompatible["data"].as_array_mut().unwrap().retain(|model| {
            matches!(model["id"].as_str(), Some("demo-no-tool" | "aaa-unlisted"))
        });
        assert_eq!(
            settings.select_from_payload("codex", &incompatible).unwrap_err(),
            "TOOL_MODEL_INJECTION_EMPTY"
        );
    });
}

#[test]
fn codex_conversation_catalog_keeps_vision_but_excludes_media_generators() {
    let mut vision = catalog_test_model("vision-chat");
    vision.input_modalities.push("image".into());
    let mut image = catalog_test_model("gpt-image-2");
    image.output_modalities = vec!["image".into()];
    let mut video = catalog_test_model("video-generator");
    video.output_modalities = vec!["video".into(), "text".into()];
    video.tool_call = false;
    let catalog = build_codex_model_catalog(&[vision, image, video], &serde_json::json!({}))
        .expect("conversation catalog");
    let models = catalog["models"].as_array().unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0]["slug"], "vision-chat");
    assert!(models[0]["input_modalities"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m == "image"));
}

#[test]
fn tool_model_discovery_priority_reaches_array_based_tool_writers() {
    let models = vec![catalog_test_model("aaa"), ToolModelInfo {
        display_priority: 400, ..catalog_test_model("gpt-future")
    }, catalog_test_model("zzz")];
    let codex = build_codex_model_catalog(&models, &serde_json::json!({})).unwrap();
    assert_eq!(codex["models"][0]["slug"], "gpt-future");
    assert_eq!(codex["models"][0]["priority"], 0);
    assert_eq!(openclaw_model_entries(&models, TOOL_CONFIG_ROOT_URL, ToolProtocol::OpenAiResponses)[0]["id"], "gpt-future");
    assert_eq!(vscode_const_api_provider("http://localhost/v1", "test", &models, ToolProtocol::OpenAiChat).unwrap()["models"][0]["id"], "gpt-future");
    assert_eq!(configured_additional_tool_models("test", &models).unwrap()[0].id, "gpt-future");
    let mut workbuddy = serde_json::json!([]);
    for model in &models {
        let mut entry = serde_json::json!({});
        configure_workbuddy_model_entry(&mut entry, model, "http://localhost/v1/chat/completions", "test");
        workbuddy.as_array_mut().unwrap().push(entry);
    }
    normalize_workbuddy_managed_model_ids(&mut workbuddy, "http://localhost/v1/chat/completions", "test", &["gpt-future".into(), "aaa".into(), "zzz".into()]).unwrap();
    assert_eq!(workbuddy[0]["id"], "gpt-future");
}

#[test]
fn model_discovery_rules_also_filter_generated_claude_desktop_aliases() {
    let mut config = crate::default_config();
    config.allow_model_substitution = true;
    let routes = crate::tool_model_metadata::claude_picker_models(&config, &[]);
    assert!(routes.len() > 1);
    let hidden = &routes[0];
    let preferred = &routes[1];
    let models = crate::tool_model_metadata::tool_models_from_response(&serde_json::json!({
        "data":[{"id":"gpt-5.6-sol"}],
        "const_api_model_presentation":{"schema_version":1,"rules":[
            {"pattern":hidden,"priority":0,"hidden":true},
            {"pattern":preferred,"priority":500,"hidden":false}
        ]}
    }));
    let injected = claude_desktop_inference_models(&config, &models);
    assert_eq!(injected[0]["name"], preferred.as_str());
    assert!(!injected.iter().any(|entry| entry["name"] == hidden.as_str()));
    assert!(injected.iter().all(|entry| entry.get("const_api").is_none()));
    let code = claude_code_model_picker_options(&config, &Default::default(), &models).unwrap();
    assert!(code.iter().map(|e| &e["model"]).eq(injected.iter().map(|e| &e["name"])));
}

#[test]
fn claude_pickers_use_only_standard_group_members_with_manual_exceptions() {
    let mut config = crate::default_config();
    let models = crate::tool_model_metadata::tool_models_from_ids(&[
        "claude-opus-5-5-high".into(), "claude-opus-latest".into(),
        "claude-sonnet-5-5-medium".into(), "anthropic/claude-opus-5-5".into(),
        "claude-fable-5-1".into(), "gemini-4-neon".into(),
    ]);
    let expected: Vec<_> = crate::tool_model_metadata::active_tool_compatibility_groups()
        .into_iter()
        .flat_map(|group| group.models)
        .filter(|id| id.starts_with("claude-"))
        .collect();
    assert!(expected.contains(&"claude-opus-5-5".to_string()));
    for substitution in [false, true] {
        config.allow_model_substitution = substitution;
        let desktop = claude_desktop_inference_models(&config, &models);
        let code = claude_code_model_picker_options(&config, &Default::default(), &models).unwrap();
        assert!(desktop.iter().map(|e| e["name"].as_str().unwrap()).eq(&expected));
        assert!(code.iter().map(|e| e["model"].as_str().unwrap()).eq(&expected));
        let choices = ClaudeModelSettings {
            main: "claude-opus-5-5-high".into(), opus: "gemini-4-neon".into(),
            fable: "gemini-4-neon".into(), sonnet: "gemini-4-neon".into(),
            haiku: "gemini-4-neon".into(),
        };
        let code = claude_code_model_picker_options(&config, &choices, &models).unwrap();
        assert!(code.iter().map(|e| e["model"].as_str().unwrap())
            .eq(["claude-opus-5-5-high", "opus", "fable", "sonnet", "haiku"]));
        let map = crate::tool_model_mapping::SLOTS.map(|(slot, _)|
            (slot.to_string(), if slot == "main" { choices.main.clone() } else { choices.opus.clone() }));
        let mut profile = serde_json::json!({"inferenceGatewayBaseUrl":"http://127.0.0.1:1/anthropic"});
        crate::tool_model_mapping::configure_profile(&mut profile, &serde_json::Value::Null,
            &map.into(), desktop, &models, &config).unwrap();
        let entries = profile["inferenceModels"].as_array().unwrap();
        assert_eq!(entries[0]["labelOverride"], "claude-opus-5-5-high");
        assert_eq!(entries.len(), 5);
        assert!(entries.iter().all(|row| crate::tool_model_mapping::is_picker_alias(row["name"].as_str().unwrap())));
    }
}

#[test]
fn restricted_injection_preserves_claude_desktop_compatible_models() {
    let mut config = crate::default_config();
    config.allow_model_substitution = true;
    config.tool_model_injection.all_models = false;
    // No native Claude supply, and no Haiku recommendation: compatible models
    // must still be derived from the full supply snapshot, with admin hiding kept.
    let payload = serde_json::json!({
        "data": [{"id": "gpt-5.6-sol"}],
        "const_api_model_presentation": {"schema_version": 1, "rules": [
            {"pattern": "claude-opus-5", "hidden": true},
            {"pattern": "claude-opus-*", "hidden": false},
            {"pattern": "claude-sonnet-*", "hidden": false}
        ]}
    });
    let models = config
        .tool_model_injection
        .select_from_payload("claude-desktop", &payload)
        .unwrap();
    let injected = claude_desktop_inference_models(&config, &models);
    assert!(injected.iter().any(|entry| entry["name"]
        .as_str()
        .unwrap()
        .starts_with("claude-haiku-")));
    assert!(!injected.iter().any(|entry| entry["name"] == "claude-opus-5"));
    let full = crate::tool_model_metadata::tool_models_from_response(&payload);
    assert_eq!(injected, claude_desktop_inference_models(&config, &full));
    assert_eq!(
        config
            .tool_model_injection
            .select_from_payload("workbuddy", &payload)
            .unwrap_err(),
        "TOOL_MODEL_INJECTION_EMPTY"
    );

    config.allow_model_substitution = false;
    let off = claude_desktop_inference_models(&config, &models);
    assert!(off.iter().map(|e| &e["name"]).eq(injected.iter().map(|e| &e["name"])));
    assert!(off.iter().all(|e| e["supports1m"] == false));
    assert!(crate::model_compatibility::model_compatibility_candidates(&config, "claude-haiku-5-5").is_empty());
}

fn apply_test_codex_catalog(catalog: &serde_json::Value) -> Result<ToolApplyResult> {
    apply_codex_config_with_catalog_and_progress(
        TOOL_CONFIG_OPENAI_BASE_URL,
        "sk-test",
        catalog,
        &mut |_, _, _, _| {},
    )
}

#[test]
fn codex_catalog_filters_deduplicates_and_preserves_exact_native_metadata() {
    let mut native = generic_codex_catalog_model(&catalog_test_model("gpt-test"));
    native["base_instructions"] = serde_json::json!("native instruction template");
    native["apply_patch_tool_type"] = serde_json::json!("freeform");
    native["context_window"] = serde_json::json!(32_768);
    native["auto_compact_token_limit"] = serde_json::json!(24_000);
    let cached = serde_json::json!({"models": [native, {"slug": "bad-cache"}]});
    let models = vec![
        catalog_test_model("vendor/Z-model"),
        catalog_test_model("Gpt-test"),
        ToolModelInfo {
            context_tokens: Some(1_000_000),
            ..catalog_test_model("z-model")
        },
        ToolModelInfo {
            tool_call: false,
            ..catalog_test_model("no-tools")
        },
        ToolModelInfo {
            output_modalities: vec!["audio".into()],
            ..catalog_test_model("voice")
        },
        catalog_test_model("bad-cache"),
    ];
    let catalog = build_codex_model_catalog(&models, &cached).unwrap();
    let entries = catalog["models"].as_array().unwrap();
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry["slug"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["bad-cache", "gpt-test", "z-model"]
    );
    assert_eq!(entries[0]["shell_type"], "default");
    assert_eq!(
        entries[1]["base_instructions"],
        "native instruction template"
    );
    assert_eq!(entries[1]["apply_patch_tool_type"], "freeform");
    assert_eq!(entries[1]["context_window"], 32_768);
    assert_eq!(entries[1]["max_context_window"], 65_536);
    assert_eq!(entries[2]["context_window"], 65_536);
    assert_eq!(entries[2]["priority"], 2);
    assert!(entries[2]["apply_patch_tool_type"].is_null());
    assert_eq!(entries[2]["supports_reasoning_summary_parameter"], false);
    assert_eq!(entries[1]["auto_compact_token_limit"], 24_000);
    assert!(entries[2].get("auto_compact_token_limit").is_none());
}

#[test]
fn codex_catalog_context_and_reasoning_are_bounded_without_guessing_capabilities() {
    let mut model = catalog_test_model("custom-model");
    model.context_tokens = None;
    model.reasoning_efforts = vec!["medium".into(), "future-level".into()];
    let catalog = build_codex_model_catalog(std::slice::from_ref(&model), &serde_json::Value::Null).unwrap();
    let entry = &catalog["models"][0];
    assert_eq!(entry["context_window"], 32_768);
    assert_eq!(entry["default_reasoning_level"], "medium");
    assert_eq!(
        entry["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    model.context_tokens = Some(u64::MAX);
    assert_eq!(codex_catalog_windows(&model, None), (CODEX_MAX_CATALOG_CONTEXT, CODEX_MAX_CATALOG_CONTEXT));
    assert!(build_codex_model_catalog(&[], &serde_json::Value::Null).is_err());

    let gemini_reasoning = ToolModelInfo {
        catalog_vendor: "google".into(),
        reasoning: true,
        reasoning_efforts: vec!["low".into(), "medium".into(), "high".into()],
        ..catalog_test_model("gemini-3.1-pro")
    };
    let gemini_legacy = ToolModelInfo {
        catalog_vendor: "google".into(),
        reasoning: true,
        ..catalog_test_model("gemini-2.0-flash")
    };
    let openai_generic = ToolModelInfo {
        catalog_vendor: "openai".into(),
        reasoning: true,
        reasoning_efforts: vec!["medium".into()],
        ..catalog_test_model("gpt-future")
    };
    let gemini_catalog = build_codex_model_catalog(
        &[gemini_reasoning, gemini_legacy, openai_generic],
        &serde_json::Value::Null,
    )
    .unwrap();
    let entries = gemini_catalog["models"].as_array().unwrap();
    let by_slug = |slug: &str| {
        entries
            .iter()
            .find(|entry| entry["slug"] == slug)
            .expect(slug)
    };
    assert_eq!(by_slug("gemini-3.1-pro")["supports_reasoning_summaries"], true);
    assert_eq!(
        by_slug("gemini-3.1-pro")["supports_reasoning_summary_parameter"],
        true
    );
    assert_eq!(by_slug("gemini-3.1-pro")["default_reasoning_summary"], "auto");
    assert_eq!(
        by_slug("gemini-2.0-flash")["supports_reasoning_summary_parameter"],
        false
    );
    assert_eq!(by_slug("gemini-2.0-flash")["default_reasoning_summary"], "none");
    assert_eq!(
        by_slug("gpt-future")["supports_reasoning_summary_parameter"],
        false
    );
}

#[test]
fn codex_context_limits_use_model_defaults_or_real_api_limits_after_loading_old_channels() {
    use crate::source_driver::SourceDriverId;

    for (driver, joint, budget) in [
        (SourceDriverId::OpenAiSubscription, 1_050_000, 922_000),
        (SourceDriverId::OpenAiApi, 872_000, 872_000),
    ] {
        let mut channel = crate::channel_from_supplier("test".into(), &crate::default_supplier_config());
        channel.set_source_driver(driver);
        let id = "gpt-6.2-astra";
        channel.capability_profiles = vec![crate::model::ChannelCapabilityProfile {
            protocol: "openai_responses".into(),
            model_pattern: id.into(),
            catalog_metadata: true,
            context_tokens: Some(272_000),
            max_context_tokens: Some(872_000),
            ..Default::default()
        }];
        let channel = crate::config::normalize_channel(channel, 0, None, None);
        let limits = crate::tool_model_metadata::channel_model_token_limits(&channel, id);
        let model = ToolModelInfo {
            context_tokens: limits.context_tokens,
            max_context_tokens: limits.max_context_tokens,
            input_tokens: limits.input_tokens,
            ..catalog_test_model(id)
        };
        assert_eq!(model.maximum_context_tokens(), Some(joint));
        let mut native = generic_codex_catalog_model(&model);
        native["context_window"] = serde_json::json!(272_000);
        native["max_context_window"] = serde_json::json!(872_000);
        native["auto_compact_token_limit"] = serde_json::json!(24_000);
        let catalog = build_codex_model_catalog(&[model], &serde_json::json!({"models":[native]})).unwrap();
        let entry = &catalog["models"][0];
        assert_eq!(entry["context_window"], 272_000);
        assert_eq!(entry["max_context_window"], budget);
        assert_eq!(entry["auto_compact_token_limit"], 24_000);
    }
}

#[test]
fn codex_windows_respect_a_smaller_input_only_route_and_leave_compaction_to_codex() {
    let mut model = crate::tool_model_metadata::tool_models_from_ids(&["gpt-6.2-astra".into()]).remove(0);
    assert_eq!(model.catalog_vendor, "openai");
    let mut native = generic_codex_catalog_model(&model);
    native["context_window"] = 272_000.into();
    native["max_context_window"] = 872_000.into();
    model.max_context_tokens = Some(1_050_000);
    model.context_tokens = Some(32_000); // another supplier's default
    for (input, default) in [(922_000, 272_000), (120_000, 120_000)] {
        model.input_tokens = Some(input);
        let catalog = build_codex_model_catalog(std::slice::from_ref(&model), &serde_json::json!({"models":[native]})).unwrap();
        let entry = &catalog["models"][0];
        assert_eq!(entry["context_window"], default);
        assert_eq!(entry["max_context_window"], input);
        assert!(entry.get("auto_compact_token_limit").is_none());
        let generic = build_codex_model_catalog(std::slice::from_ref(&model), &serde_json::Value::Null).unwrap();
        assert_eq!(generic["models"][0]["context_window"], default);
        assert_eq!(generic["models"][0]["max_context_window"], input);
        let partial = serde_json::json!({"models":[{
            "slug":model.id, "context_window":272_000, "max_context_window":872_000
        }]});
        let catalog = build_codex_model_catalog(std::slice::from_ref(&model), &partial).unwrap();
        assert_eq!(catalog["models"][0]["context_window"], default);
        assert_eq!(catalog["models"][0]["max_context_window"], input);
    }
    // With no route or catalog limits, even an incomplete exact native
    // entry can supply the defaults. Never borrow another model's window.
    model.input_tokens = None;
    model.max_context_tokens = None;
    model.context_tokens = None;
    let cached = serde_json::json!({"models":[{"slug":model.id,"context_window":272000,"max_context_window":872000}]});
    let catalog = build_codex_model_catalog(std::slice::from_ref(&model), &cached).unwrap();
    assert_eq!(catalog["models"][0]["context_window"], 272000);
    assert_eq!(catalog["models"][0]["max_context_window"], 872000);
    model.id = "unrelated".into();
    assert_eq!(build_codex_model_catalog(&[model], &cached).unwrap()["models"][0]["context_window"], 32768);
}

#[test]
fn codex_catalog_matches_offline_codex_smoke_fixture() {
    let catalog = build_codex_model_catalog(
        &[catalog_test_model("const-test")],
        &serde_json::Value::Null,
    )
    .unwrap();
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/codex-models.json")).unwrap();
    assert_eq!(catalog, fixture);
}

#[test]
fn codex_catalog_restores_custom_directory_and_does_not_change_selected_model() {
    with_temp_home(|home| {
        let config_path = home.join(".codex/config.toml");
        fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        fs::write(
            &config_path,
            "model = 'my-chosen-model'\nmodel_context_window = 500000\nmodel_auto_compact_token_limit = 17000\nmodel_catalog_json = 'C:/custom/models.json'\nweb_search = 'live'\n",
        )
        .unwrap();
        let catalog = build_codex_model_catalog(
            &[catalog_test_model("third-party")],
            &serde_json::Value::Null,
        )
        .unwrap();
        apply_test_codex_catalog(&catalog).unwrap();
        let checked = check_codex_config(TOOL_CONFIG_OPENAI_BASE_URL, "sk-test").unwrap();
        assert!(checked.already_configured);
        assert_eq!(checked.details["codex_model_source"], "const");
        assert_eq!(checked.details["model_sync_policy"], "catalog");
        assert_eq!(
            read_text_or_empty(&config_path)
                .unwrap()
                .parse::<DocumentMut>()
                .unwrap()["web_search"]
                .as_str(),
            Some("live")
        );
        let repeated = apply_test_codex_catalog(&catalog).unwrap();
        assert!(repeated.files.is_empty());
        remove_codex_config(TOOL_CONFIG_OPENAI_BASE_URL, "sk-test").unwrap();
        let config = read_text_or_empty(&config_path)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(config["model"].as_str(), Some("my-chosen-model"));
        assert_eq!(config["model_context_window"].as_integer(), Some(500000));
        assert_eq!(config["model_auto_compact_token_limit"].as_integer(), Some(17000));
        assert_eq!(config["web_search"].as_str(), Some("live"));
        assert_eq!(
            config["model_catalog_json"].as_str(),
            Some("C:/custom/models.json")
        );
        assert!(!codex_managed_catalog_path().exists());
    });
}

#[test]
fn codex_catalog_empty_apply_does_not_write_configuration() {
    with_temp_home(|home| {
        let error = apply_test_codex_catalog(&serde_json::json!({"models": []})).unwrap_err();
        assert!(error.to_string().contains("MODELS_UNAVAILABLE"));
        assert!(!home.join(".codex/config.toml").exists());
        assert!(!home.join(".codex/auth.json").exists());
        assert!(!codex_managed_catalog_path().exists());
    });
}

#[test]
fn codex_catalog_upgrades_legacy_provider_on_first_apply_and_recovers_missing_directory() {
    with_temp_home(|_| {
        let config_path = codex_home().join("config.toml");
        let auth_path = codex_home().join("auth.json");
        fs::create_dir_all(codex_home()).unwrap();
        let legacy = upsert_codex_toml(
            "model = 'gpt-6.2-astra'\nweb_search = 'cached'\n",
            TOOL_CONFIG_OPENAI_BASE_URL,
            "sk-test",
        )
        .unwrap();
        let auth = upsert_codex_auth(serde_json::json!({}), "sk-test").unwrap();
        let mut builder = ToolApplyBuilder::default();
        write_json_with_backup(&auth_path, &auth, "codex", &mut builder).unwrap();
        write_text_with_backup(&config_path, &legacy, "codex", &mut builder).unwrap();
        let check = || check_codex_config(TOOL_CONFIG_OPENAI_BASE_URL, "sk-test").unwrap();
        let launch_ready = || check_codex_launch_config(TOOL_CONFIG_OPENAI_BASE_URL, "sk-test").unwrap().already_configured;
        let status = check();
        assert!(!status.already_configured);
        assert_eq!(status.details["has_managed_config"], "true");
        assert_eq!(status.details["model_sync_policy"], "catalog");
        assert!(launch_ready());
        assert!(!check_codex_launch_config(TOOL_CONFIG_OPENAI_BASE_URL, "sk-different").unwrap().already_configured);
        assert!(apply_test_codex_catalog(&serde_json::json!({"models":[]})).is_err());
        assert_eq!(fs::read_to_string(&config_path).unwrap(), legacy);
        assert!(!codex_managed_catalog_path().exists());

        let catalog = build_codex_model_catalog(&[catalog_test_model("gpt-6.2-astra")], &serde_json::Value::Null).unwrap();
        apply_test_codex_catalog(&catalog).unwrap();
        let applied = fs::read_to_string(&config_path).unwrap().parse::<DocumentMut>().unwrap();
        assert!(uses_codex_managed_catalog(&applied, &codex_managed_catalog_path()));
        assert_eq!(applied["model"].as_str(), Some("gpt-6.2-astra"));
        assert_eq!(applied["web_search"].as_str(), Some("cached"));
        assert!(check().already_configured);
        assert!(apply_test_codex_catalog(&catalog).unwrap().files.is_empty());
        fs::remove_file(codex_managed_catalog_path()).unwrap();
        assert!(!check().already_configured);
        assert!(!launch_ready());
        apply_test_codex_catalog(&catalog).unwrap();
        assert!(check().already_configured);
        remove_codex_config(TOOL_CONFIG_OPENAI_BASE_URL, "sk-test").unwrap();
        assert!(!codex_managed_catalog_path().exists());
        assert!(!read_text_or_empty(&config_path).unwrap().contains("model_catalog_json"));
    });
}

#[test]
fn codex_catalog_remove_both_modes() {
    for mode in [
        ToolConfigRemoveMode::RestorePreConst,
        ToolConfigRemoveMode::NativeRoute,
    ] {
        with_temp_home(|home| {
            let catalog = build_codex_model_catalog(
                &[catalog_test_model("custom")],
                &serde_json::Value::Null,
            )
            .unwrap();
            apply_test_codex_catalog(&catalog).unwrap();
            remove_codex_config_with_progress_and_mode(
                TOOL_CONFIG_OPENAI_BASE_URL,
                "sk-test",
                mode,
                &mut |_, _, _, _| {},
            )
            .unwrap();
            assert!(!codex_managed_catalog_path().exists());
            assert!(!read_text_or_empty(&home.join(".codex/config.toml"))
                .unwrap()
                .contains("model_catalog_json"));
        });
    }
}

#[test]
fn codex_catalog_removal_preserves_later_user_edits() {
    with_temp_home(|home| {
        let catalog =
            build_codex_model_catalog(&[catalog_test_model("custom")], &serde_json::Value::Null)
                .unwrap();
        apply_test_codex_catalog(&catalog).unwrap();
        let path = home.join(".codex/config.toml");
        let mut doc = read_text_or_empty(&path)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        doc["model_catalog_json"] = toml_value("C:/user/edited.json");
        fs::write(&path, doc.to_string()).unwrap();
        remove_codex_config(TOOL_CONFIG_OPENAI_BASE_URL, "sk-test").unwrap();
        assert!(read_text_or_empty(&path)
            .unwrap()
            .contains("C:/user/edited.json"));
    });
}

#[test]
fn codex_catalog_failed_config_write_rolls_back_directory_and_manifest() {
    with_temp_home(|home| {
        let auth_path = home.join(".codex").join("auth.json");
        let mut builder = ToolApplyBuilder::default();
        write_json_with_backup(
            &auth_path,
            &serde_json::json!({"OPENAI_API_KEY": "other-key"}),
            "claude",
            &mut builder,
        )
        .unwrap();
        let before = fs::read(tool_config_manifest_path()).unwrap();
        let catalog =
            build_codex_model_catalog(&[catalog_test_model("custom")], &serde_json::Value::Null)
                .unwrap();
        assert!(apply_test_codex_catalog(&catalog).is_err());
        assert!(!codex_managed_catalog_path().exists());
        assert!(!home.join(".codex/config.toml").exists());
        assert_eq!(fs::read(tool_config_manifest_path()).unwrap(), before);
    });
}

#[test]
fn codex_web_search_is_never_managed_by_a_new_install_or_reapply() {
    let catalog = build_codex_model_catalog(
        &[catalog_test_model("custom")], &serde_json::Value::Null,
    ).unwrap();
    for choice in [None, Some("live"), Some("cached"), Some("disabled")] {
        with_temp_home(|_| {
            let path = codex_home().join("config.toml");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut original = "model = 'custom'\n".to_string();
            if let Some(choice) = choice {
                original.push_str(&format!("web_search = '{choice}' # personal\n"));
            }
            fs::write(&path, &original).unwrap();
            for _ in 0..2 {
                apply_test_codex_catalog(&catalog).unwrap();
                let text = read_text_or_empty(&path).unwrap();
                let doc = text.parse::<DocumentMut>().unwrap();
                assert_eq!(doc.get("web_search").and_then(Item::as_str), choice);
                if choice.is_some() {
                    assert!(text.contains("# personal"));
                }
                let manifest = load_tool_config_manifest().unwrap();
                assert!(!manifest.files[&manifest_file_key(&path)].fields.iter().any(codex_catalog_search_field));
            }
            remove_codex_config(TOOL_CONFIG_ROOT_URL, "sk-test").unwrap();
            assert_eq!(read_text_or_empty(&path).unwrap(), original);
        });
    }
}

#[test]
fn codex_reapply_retires_legacy_web_search_without_double_space_and_ignores_const_cache() {
    let catalog =
        build_codex_model_catalog(&[catalog_test_model("custom")], &serde_json::Value::Null)
            .unwrap();

    // 1. Legacy apply that overwrote user's `web_search = "live"` with `"disabled"`
    //    restores `"live"` cleanly (no double space) and releases manifest ownership.
    with_temp_home(|_| {
        let config_path = codex_home().join("config.toml");
        fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        fs::write(&config_path, "web_search = \"live\"\n").unwrap();
        apply_test_codex_catalog(&catalog).unwrap();
        // Simulate an older CONST build having written `web_search = "disabled"`.
        let mut legacy = read_text_or_empty(&config_path)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        legacy["web_search"] = toml_value("disabled");
        let mut builder = ToolApplyBuilder::default();
        write_text_with_backup(&config_path, &legacy.to_string(), "codex", &mut builder).unwrap();

        apply_test_codex_catalog(&catalog).unwrap();
        let text = read_text_or_empty(&config_path).unwrap();
        assert!(!text.contains("=  \""), "restored TOML must not double-space: {text}");
        let doc = text.parse::<DocumentMut>().unwrap();
        assert_eq!(doc["web_search"].as_str(), Some("live"));
        let manifest = load_tool_config_manifest().unwrap();
        let ownership = manifest.files.get(&manifest_file_key(&config_path)).unwrap();
        assert!(
            !ownership.fields.iter().any(codex_catalog_search_field),
            "retired web_search field must be released from manifest after restore"
        );
    });

    // 2. Legacy apply that added `web_search = "disabled"` when absent removes it on reapply;
    //    a later user edit (`web_search = "cached"`) is preserved.
    for (user_edit, expected) in [(None, None), (Some("cached"), Some("cached"))] {
        with_temp_home(|_| {
            let config_path = codex_home().join("config.toml");
            apply_test_codex_catalog(&catalog).unwrap();
            let mut legacy = read_text_or_empty(&config_path)
                .unwrap()
                .parse::<DocumentMut>()
                .unwrap();
            legacy["web_search"] = toml_value("disabled");
            let mut builder = ToolApplyBuilder::default();
            write_text_with_backup(&config_path, &legacy.to_string(), "codex", &mut builder)
                .unwrap();
            if let Some(edited) = user_edit {
                let mut doc = read_text_or_empty(&config_path)
                    .unwrap()
                    .parse::<DocumentMut>()
                    .unwrap();
                doc["web_search"] = toml_value(edited);
                fs::write(&config_path, doc.to_string()).unwrap();
            }

            apply_test_codex_catalog(&catalog).unwrap();
            let doc = read_text_or_empty(&config_path)
                .unwrap()
                .parse::<DocumentMut>()
                .unwrap();
            assert_eq!(doc.get("web_search").and_then(Item::as_str), expected);
            let manifest = load_tool_config_manifest().unwrap();
            let ownership = manifest.files.get(&manifest_file_key(&config_path)).unwrap();
            assert!(!ownership.fields.iter().any(codex_catalog_search_field));
        });
    }

    // 3. Cached CONST-generated entries in models_cache.json are ignored as native metadata.
    let cached = serde_json::json!({
        "models": [{
            "slug": "claude-opus-5-5",
            "display_name": "claude-opus-5-5",
            "description": "CONST API",
            "shell_type": "unified_exec",
            "supported_reasoning_levels": [{"effort": "medium", "description": "medium"}],
            "support_verbosity": false,
            "truncation_policy": {"mode": "tokens", "limit": 10000},
            "model_messages": {
                "instructions_template": CODEX_GENERIC_BASE_INSTRUCTIONS
            },
            "supports_parallel_tool_calls": true
        }]
    });
    let built = build_codex_model_catalog(&[catalog_test_model("claude-opus-5-5")], &cached)
        .unwrap();
    let entry = &built["models"][0];
    assert_eq!(entry["shell_type"], "default");
    assert_eq!(entry["supports_parallel_tool_calls"], false);
}
