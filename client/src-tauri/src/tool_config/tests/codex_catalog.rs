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
    config.allow_model_equivalence = true;
    let model_ids = ["gpt-5.6-sol".to_string()];
    let routes = crate::model_compatibility::anthropic_model_routes(&config, &model_ids);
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
}

#[test]
fn restricted_injection_preserves_claude_desktop_compatible_models() {
    let mut config = crate::default_config();
    config.allow_model_equivalence = true;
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

    config.allow_model_equivalence = false;
    assert!(
        claude_desktop_inference_models(&config, &models).is_empty(),
        "exemption must not enable compatible routing"
    );
}

fn apply_test_codex_catalog(
    source: CodexModelSource,
    catalog: Option<&serde_json::Value>,
) -> Result<ToolApplyResult> {
    apply_codex_config_with_catalog_and_progress(
        TOOL_CONFIG_OPENAI_BASE_URL,
        "sk-test",
        Some(source),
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
fn codex_catalog_switch_restores_custom_directory_and_does_not_change_selected_model() {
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
        apply_test_codex_catalog(CodexModelSource::Const, Some(&catalog)).unwrap();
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
            Some("disabled")
        );
        // Legacy calls must not silently disable a selected custom directory.
        apply_codex_config(TOOL_CONFIG_OPENAI_BASE_URL, "sk-test").unwrap();
        assert_eq!(
            current_codex_model_source().unwrap(),
            CodexModelSource::Const
        );
        let repeated = apply_test_codex_catalog(CodexModelSource::Const, Some(&catalog)).unwrap();
        assert!(repeated.files.is_empty());
        apply_test_codex_catalog(CodexModelSource::Codex, None).unwrap();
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
        assert_eq!(
            current_codex_model_source().unwrap(),
            CodexModelSource::Codex
        );
        // Generated file is retained while connected for reuse, and normal
        // manifest removal cleans it up without touching the user's directory.
        remove_codex_config(TOOL_CONFIG_OPENAI_BASE_URL, "sk-test").unwrap();
        assert!(!codex_managed_catalog_path().exists());
    });
}

#[test]
fn codex_catalog_empty_apply_does_not_write_configuration() {
    with_temp_home(|home| {
        let error = apply_test_codex_catalog(
            CodexModelSource::Const,
            Some(&serde_json::json!({"models": []})),
        )
        .unwrap_err();
        assert!(error.to_string().contains("MODELS_UNAVAILABLE"));
        assert!(!home.join(".codex/config.toml").exists());
        assert!(!home.join(".codex/auth.json").exists());
        assert!(!codex_managed_catalog_path().exists());
    });
}

#[test]
fn codex_catalog_disable_without_manifest_and_remove_both_modes() {
    with_temp_home(|home| {
        let config_path = home.join(".codex/config.toml");
        fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        let mut doc = DocumentMut::new();
        doc["model_catalog_json"] =
            toml_value(codex_managed_catalog_path().to_string_lossy().as_ref());
        fs::write(&config_path, doc.to_string()).unwrap();
        apply_test_codex_catalog(CodexModelSource::Codex, None).unwrap();
        assert!(!read_text_or_empty(&config_path)
            .unwrap()
            .contains("model_catalog_json"));
        remove_codex_config(TOOL_CONFIG_OPENAI_BASE_URL, "sk-test").unwrap();
    });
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
            apply_test_codex_catalog(CodexModelSource::Const, Some(&catalog)).unwrap();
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
fn codex_catalog_disable_preserves_later_user_edits() {
    with_temp_home(|home| {
        let catalog =
            build_codex_model_catalog(&[catalog_test_model("custom")], &serde_json::Value::Null)
                .unwrap();
        apply_test_codex_catalog(CodexModelSource::Const, Some(&catalog)).unwrap();
        let path = home.join(".codex/config.toml");
        let mut doc = read_text_or_empty(&path)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        doc["model_catalog_json"] = toml_value("C:/user/edited.json");
        fs::write(&path, doc.to_string()).unwrap();
        apply_test_codex_catalog(CodexModelSource::Codex, None).unwrap();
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
        assert!(apply_test_codex_catalog(CodexModelSource::Const, Some(&catalog)).is_err());
        assert!(!codex_managed_catalog_path().exists());
        assert!(!home.join(".codex/config.toml").exists());
        assert_eq!(fs::read(tool_config_manifest_path()).unwrap(), before);
    });
}
