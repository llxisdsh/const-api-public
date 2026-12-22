const TERMINAL_AGENTS: [(&str, &str); 8] = [
    ("omp", "omp"),
    ("crush", "crush"),
    ("kilo", "kilo"),
    ("droid", "droid"),
    ("openclaude", "openclaude"),
    ("continue", "cn"),
    ("prime-agent", "prime-agent"),
    ("jcode", "jcode"),
];

fn terminal_test_paths(tool: &str) -> Vec<PathBuf> {
    match tool {
        "jcode" => {
            let (config, key) = jcode_paths().unwrap();
            vec![config, key]
        }
        "kilo" => vec![kilo_config_path().unwrap()],
        _ => vec![terminal_agent_config_path(tool).unwrap()],
    }
}

fn write_terminal_fixture(
    tool: &str,
    models: &[ToolModelInfo],
    key: &str,
    proto: ToolProtocol,
) -> Result<ToolApplyResult> {
    apply_additional_tool_config_with_model_info_for_protocol(
        tool,
        TOOL_CONFIG_OPENAI_BASE_URL,
        key,
        models,
        proto,
    )
}

#[test]
fn terminal_agents_preview_sync_detect_rotate_and_remove() {
    with_temp_home(|home| {
        let all = admin_order_models(&["z-first", "a-second"]);
        for (tool, command) in TERMINAL_AGENTS {
            assert!(tool_program_commands(tool).contains(&command));
            assert_eq!(tool_model_sync_policy(tool), ToolModelSyncPolicy::Catalog);
            let files = terminal_test_paths(tool);
            let protocol = default_tool_protocol(tool).unwrap();
            let status = |key| {
                check_tool_config_by_name(
                    tool,
                    TOOL_CONFIG_OPENAI_BASE_URL,
                    TOOL_CONFIG_ROOT_URL,
                    key,
                )
                .unwrap_or_else(|e| panic!("{tool}: {e}"))
                .already_configured
            };
            assert!(!status("fixture"));
            assert!(
                !preview_tool_config_apply(|| write_terminal_fixture(
                    tool, &all, "fixture", protocol
                ))
                .unwrap()
                .already_configured
            );
            assert!(
                files
                    .iter()
                    .all(|path| path.starts_with(home) && !path.exists()),
                "{tool}"
            );
            assert!(write_terminal_fixture(tool, &[], "fixture", protocol).is_err());
            write_terminal_fixture(tool, &all, "fixture", protocol)
                .unwrap_or_else(|e| panic!("{tool}: {e}"));
            assert!(status("fixture"), "{tool}");
            assert!(!status("rotated"), "{tool}");
            let output = fs::read_to_string(&files[0]).unwrap();
            assert!(
                output.find("z-first").unwrap() < output.find("a-second").unwrap(),
                "{tool}"
            );
            let unchanged = write_terminal_fixture(tool, &all, "fixture", protocol).unwrap();
            assert!(
                unchanged.already_configured
                    && unchanged.files.is_empty()
                    && unchanged.backups.is_empty(),
                "{tool}"
            );
            let reduced = admin_order_models(&["a-second"]);
            let changed = write_terminal_fixture(tool, &reduced, "rotated", protocol).unwrap();
            assert!(!changed.backups.is_empty(), "{tool}");
            assert!(status("rotated"), "{tool}");
            assert!(
                !fs::read_to_string(&files[0]).unwrap().contains("z-first"),
                "{tool}"
            );
            remove_tool_config_by_name(
                tool,
                TOOL_CONFIG_OPENAI_BASE_URL,
                TOOL_CONFIG_ROOT_URL,
                "rotated",
            )
            .unwrap();
            assert!(!status("rotated"), "{tool}");
            assert!(files.iter().all(|path| !path.exists()), "{tool}");
        }
    });
}

#[test]
fn terminal_agents_respect_mixed_protocol_capabilities_and_own_directories() {
    with_temp_home(|home| {
        let models = protocol_test_models();
        for tool in [
            "omp",
            "prime-agent",
            "kilo",
            "droid",
            "crush",
            "continue",
            "openclaude",
            "jcode",
        ] {
            write_terminal_fixture(tool, &models, "mock", ToolProtocol::OpenAiChat).unwrap();
        }
        for (tool, path) in [
            ("omp", ".omp/agent/models.yml"),
            ("prime-agent", ".prime/agent/models.json"),
        ] {
            let doc = read_agent_document(tool, &home.join(path)).unwrap();
            let rows = doc["providers"]["const-api"]["models"].as_array().unwrap();
            for (id, api, base) in [
                ("native-messages", "anthropic-messages", "/anthropic"),
                ("native-gemini", "google-generative-ai", "/gemini/v1"),
                ("native-responses", "openai-responses", "/v1"),
                ("old-catalog-model", "openai-completions", "/v1"),
            ] {
                let row = rows.iter().find(|r| r["id"] == id).unwrap();
                assert_eq!(row["api"], api);
                assert_eq!(row["baseUrl"], format!("{TOOL_CONFIG_ROOT_URL}{base}"));
                if tool == "omp" {
                    assert!(row.get("thinkingLevelMap").is_none());
                    assert!(row["supportsTools"].is_boolean());
                }
            }
        }
        let kilo = read_json_or_default(&home.join(".config/kilo/kilo.json"), Value::Null).unwrap();
        assert_eq!(
            kilo["provider"]["const-api"]["models"]["native-messages"]["provider"]["api"],
            format!("{TOOL_CONFIG_ROOT_URL}/anthropic/v1")
        );
        assert!(
            kilo["provider"]["const-api"]["options"]
                .get("baseURL")
                .is_none()
        );
        let droid =
            read_json_or_default(&home.join(".factory/settings.json"), Value::Null).unwrap();
        let model = droid["customModels"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["model"] == "native-messages")
            .unwrap();
        assert_eq!(model["provider"], "anthropic");
        assert_eq!(
            model["baseUrl"],
            format!("{TOOL_CONFIG_ROOT_URL}/anthropic")
        );
        assert!(model["id"].as_str().unwrap().starts_with("custom:"));
        let cn = read_agent_document("continue", &home.join(".continue/config.yaml")).unwrap();
        assert_eq!(
            cn["models"][0]["apiBase"],
            format!("{TOOL_CONFIG_OPENAI_BASE_URL}/")
        );
        let oc = read_json_or_default(&home.join(".openclaude.json"), Value::Null).unwrap();
        assert_eq!(oc["providerProfiles"][0]["provider"], "custom");
        assert_eq!(
            oc["providerProfiles"][0]["model"]
                .as_str()
                .unwrap()
                .split(',')
                .count(),
            models.len()
        );
        assert_eq!(
            oc["activeProviderProfileId"],
            oc["providerProfiles"][0]["id"]
        );
        let jcode = fs::read_to_string(home.join(".jcode/config.toml")).unwrap();
        let config: Value = toml_edit::de::from_str(&jcode).unwrap();
        assert_eq!(config["provider"]["default_provider"], "const-api");
        assert_eq!(
            config["providers"]["const-api"]["api_key_env"],
            JCODE_KEY_ENV
        );
        assert!(!jcode.contains("mock"));
        assert!(home.join(".config/jcode/provider-const-api.env").exists());
        assert!(
            !home.join(".claude").exists()
                && !home.join(".pi").exists()
                && !home.join(".config/opencode").exists()
        );
    })
}

#[test]
fn terminal_agents_refresh_only_managed_shared_rows() {
    with_temp_home(|_| {
        for (tool, field, user) in [
            (
                "continue",
                "models",
                serde_json::json!({"name":"CONST API · user","model":"user","provider":"openai","apiBase":"http://localhost:9000/v1"}),
            ),
            (
                "droid",
                "customModels",
                serde_json::json!({"id":"custom:const-api-user","displayName":"CONST API · user","model":"user","provider":"openai","baseUrl":"http://localhost:9000/v1"}),
            ),
            (
                "openclaude",
                "providerProfiles",
                serde_json::json!({"name":"Other","id":"other","model":"user","provider":"custom","baseUrl":"http://localhost:9000/v1"}),
            ),
        ] {
            let path = terminal_agent_config_path(tool).unwrap();
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut root = serde_json::json!({field:[user.clone()]});
            if tool == "openclaude" {
                root["activeProviderProfileId"] = "other".into();
            }
            fs::write(&path, json_text(&root).unwrap()).unwrap();
            let models = admin_order_models(&["first", "second"]);
            write_terminal_fixture(tool, &models, "first-key", ToolProtocol::OpenAiChat).unwrap();
            let mut root = read_agent_document(tool, &path).unwrap();
            let extra = serde_json::json!({"name":"Added by user","id":"extra","model":"extra"});
            let owned = root[field].as_array_mut().unwrap().last_mut().unwrap();
            owned["extraArgs"] = serde_json::json!({"seed": 4});
            if tool == "continue" {
                owned["defaultCompletionOptions"]["temperature"] = 0.5.into();
            }
            root[field].as_array_mut().unwrap().push(extra.clone());
            root["customSetting"] = true.into();
            fs::write(&path, json_text(&root).unwrap()).unwrap();
            assert!(
                check_tool_config_by_name(
                    tool,
                    TOOL_CONFIG_OPENAI_BASE_URL,
                    TOOL_CONFIG_ROOT_URL,
                    "first-key"
                )
                .unwrap()
                .already_configured,
                "{tool}"
            );
            write_terminal_fixture(
                tool,
                &admin_order_models(&["second"]),
                "rotated",
                ToolProtocol::OpenAiChat,
            )
            .unwrap();
            let refreshed = read_agent_document(tool, &path).unwrap();
            let owned = refreshed[field].as_array().unwrap().last().unwrap();
            assert_eq!(owned["extraArgs"]["seed"], 4, "{tool}");
            if tool == "continue" {
                assert_eq!(owned["defaultCompletionOptions"]["temperature"], 0.5);
                assert_eq!(owned["defaultCompletionOptions"]["maxTokens"], 8192);
            }
            remove_tool_config_by_name(
                tool,
                TOOL_CONFIG_OPENAI_BASE_URL,
                TOOL_CONFIG_ROOT_URL,
                "rotated",
            )
            .unwrap();
            let root = read_agent_document(tool, &path).unwrap();
            assert_eq!(root[field], serde_json::json!([user, extra]), "{tool}");
            assert_eq!(root["customSetting"], true);
            if tool == "openclaude" {
                assert_eq!(root["activeProviderProfileId"], "other");
            }
        }
    });
}

#[test]
fn terminal_agents_detect_existing_profiles_and_reject_invalid_documents() {
    with_temp_home(|home| {
        let root = home.join(".omp");
        assert_eq!(
            omp_agent_dir(root.clone(), "work", Some(home.join(".pi"))).unwrap(),
            root.join("profiles/work/agent")
        );
        assert!(omp_agent_dir(root, "../bad", None).is_err());
        let models = admin_order_models(&["neon"]);
        for (tool, file) in [
            ("omp", ".omp/agent/models.yaml"),
            ("kilo", ".config/kilo/kilo.jsonc"),
            ("openclaude", ".openclaude/.config.json"),
        ] {
            let path = home.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "{}").unwrap();
            assert_eq!(terminal_test_paths(tool)[0], path);
            write_terminal_fixture(tool, &models, "fixture", ToolProtocol::OpenAiChat).unwrap();
            assert!(fs::read_to_string(&path).unwrap().contains("neon"));
            remove_additional_tool_config(tool).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), "{}");
        }
        for (tool, _) in TERMINAL_AGENTS {
            let path = terminal_test_paths(tool).remove(0);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "[unclosed").unwrap();
            assert!(
                write_terminal_fixture(tool, &models, "fixture", ToolProtocol::OpenAiChat).is_err(),
                "{tool}"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), "[unclosed");
        }
    })
}

#[test]
fn terminal_agents_opencode_binaries_share_one_config_and_one_protocol_contract() {
    with_temp_home(|home| {
        for name in ["opencode", "opencode2"] {
            assert!(tool_program_commands("opencode").contains(&name));
            assert!(is_tool_owned_program_path(
                "opencode",
                &home.join(format!("{name}.cmd"))
            ));
            assert!(!is_linux_desktop_program_path("opencode", name));
        }
        assert!(!is_tool_owned_program_path(
            "opencode",
            &home.join("kilo.exe")
        ));
        let config = home.join(".config/opencode/opencode.jsonc");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        let original = r#"{ // V2 fields are user-owned
            "providers":{"other":{"name":"Other"}},"plugins":["other"],
        }"#;
        fs::write(&config, original).unwrap();
        apply_opencode_config_with_model_info_for_protocol(
            TOOL_CONFIG_OPENAI_BASE_URL,
            "fixture",
            &protocol_test_models(),
            ToolProtocol::OpenAiChat,
        )
        .unwrap();
        let root = read_json5_or_default(&config, Value::Null).unwrap();
        assert_eq!(root["providers"]["other"]["name"], "Other");
        assert_eq!(
            root["provider"]["CONST_API"]["models"]["native-gemini"]["provider"]["api"],
            format!("{TOOL_CONFIG_ROOT_URL}/gemini/v1")
        );
        assert!(!home.join(".config/opencode2").exists());
        remove_opencode_config(TOOL_CONFIG_ROOT_URL, "fixture").unwrap();
        assert_eq!(fs::read_to_string(&config).unwrap(), original);
    })
}

#[test]
fn terminal_agents_preserve_kilo_model_and_refuse_shadowed_connections() {
    with_temp_home(|home| {
        let models = admin_order_models(&["neon", "second"]);
        let kilo = kilo_config_path().unwrap();
        fs::create_dir_all(kilo.parent().unwrap()).unwrap();
        fs::write(&kilo, r#"{"model":"const-api/second","other":"value"}"#).unwrap();
        write_terminal_fixture("kilo", &models, "fixture", ToolProtocol::OpenAiChat).unwrap();
        let root = read_json_or_default(&kilo, Value::Null).unwrap();
        assert_eq!(root["model"], "const-api/second");
        assert_eq!(root["other"], "value");
        let yaml = home.join(".continue/config.yaml");
        fs::create_dir_all(yaml.parent().unwrap()).unwrap();
        fs::write(yaml.with_extension("json"), r#"{"models":[]}"#).unwrap();
        assert!(
            write_terminal_fixture("continue", &models, "fixture", ToolProtocol::OpenAiChat)
                .is_err()
        );
        assert!(!yaml.exists());
        let path = opencode_config_path().unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        for content in [
            r#"{"providers":{"CONST_API":{"name":"Other"}}}"#,
            r#"{"provider":[]}"#,
        ] {
            fs::write(&path, content).unwrap();
            assert!(
                apply_opencode_config_with_model_info(TOOL_CONFIG_ROOT_URL, "fixture", &models)
                    .is_err()
            );
            assert!(check_opencode_config(TOOL_CONFIG_ROOT_URL, "fixture").is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), content);
        }
    })
}

#[test]
fn terminal_agents_use_native_sdk_roots_and_keep_droid_fallback_independent_of_order() {
    with_temp_home(|home| {
        let mut models = admin_order_models(&["first", "second"]);
        for model in &mut models {
            model.native_protocols = vec!["anthropic_messages".to_string()];
        }
        let crush = home.join(".config/crush/crush.json");
        for (protocol, root, kind) in [
            (ToolProtocol::AnthropicMessages, "anthropic", "messages"),
            (ToolProtocol::OpenAiResponses, "v1", "responses"),
            (ToolProtocol::OpenAiChat, "v1", "completions"),
        ] {
            write_terminal_fixture("crush", &models, "fixture", protocol).unwrap();
            let config = read_agent_document("crush", &crush).unwrap();
            let provider = &config["providers"]["const-api"];
            assert_eq!(provider["type"], kind);
            assert_eq!(
                provider["base_url"],
                format!("{TOOL_CONFIG_ROOT_URL}/{root}")
            );
            let status = check_tool_config_by_name(
                "crush",
                TOOL_CONFIG_OPENAI_BASE_URL,
                TOOL_CONFIG_ROOT_URL,
                "fixture",
            )
            .unwrap();
            assert!(status.already_configured);
            assert_eq!(status.details["tool_protocol"], protocol.as_str());
        }
        for fallback in [ToolProtocol::OpenAiChat, ToolProtocol::OpenAiResponses] {
            write_terminal_fixture("droid", &models, "fixture", fallback).unwrap();
            let path = terminal_agent_config_path("droid").unwrap();
            let config = read_agent_document("droid", &path).unwrap();
            assert_eq!(config["customModels"][0]["provider"], "anthropic");
            let status = check_tool_config_by_name(
                "droid",
                TOOL_CONFIG_OPENAI_BASE_URL,
                TOOL_CONFIG_ROOT_URL,
                "fixture",
            )
            .unwrap();
            assert!(status.already_configured);
            assert_eq!(status.details["tool_protocol"], fallback.as_str());
        }
    });
}

#[test]
fn terminal_agents_cancel_rejects_ambiguous_managed_rows_without_losing_ownership() {
    with_temp_home(|_| {
        let models = admin_order_models(&["neon"]);
        for (tool, field) in [
            ("continue", "models"),
            ("droid", "customModels"),
            ("openclaude", "providerProfiles"),
        ] {
            let path = terminal_agent_config_path(tool).unwrap();
            write_terminal_fixture(tool, &models, "fixture", ToolProtocol::OpenAiChat).unwrap();
            let mut root = read_agent_document(tool, &path).unwrap();
            let mut other = root[field][0].clone();
            other["model"] = "user".into();
            root[field].as_array_mut().unwrap().insert(0, other);
            let before = json_text(&root).unwrap();
            fs::write(&path, &before).unwrap();
            assert!(remove_additional_tool_config(tool).is_err(), "{tool}");
            assert!(fs::read_to_string(&path).unwrap() == before, "{tool}");
            root[field].as_array_mut().unwrap().remove(0);
            fs::write(&path, json_text(&root).unwrap()).unwrap();
            remove_additional_tool_config(tool).unwrap();
            assert!(!path.exists(), "{tool}");
        }
    });
}

#[test]
fn terminal_agents_continue_keeps_required_metadata_when_user_adds_a_model() {
    with_temp_home(|_| {
        let path = terminal_agent_config_path("continue").unwrap();
        let models = admin_order_models(&["neon"]);
        write_terminal_fixture("continue", &models, "fixture", ToolProtocol::OpenAiChat).unwrap();
        let mut root = read_agent_document("continue", &path).unwrap();
        let user = serde_json::json!({"name":"Personal","provider":"openai","model":"own","requestOptions":{}});
        root["models"].as_array_mut().unwrap().push(user.clone());
        fs::write(&path, serde_yaml::to_string(&root).unwrap()).unwrap();
        remove_additional_tool_config("continue").unwrap();
        let remaining = read_agent_document("continue", &path).unwrap();
        assert_eq!(remaining["models"], serde_json::json!([user]));
        for key in ["name", "version", "schema"] {
            assert_eq!(remaining[key], root[key], "{key}");
        }
    });
}

#[test]
fn terminal_agents_openclaude_profiles_share_names_but_have_independent_ids() {
    with_temp_home(|_| {
        let path = terminal_agent_config_path("openclaude").unwrap();
        let original = serde_json::json!({"providerProfiles":[
            {"id":"one","name":"Other","provider":"custom","model":"a","baseUrl":"http://localhost:8000"},
            {"id":"two","name":"Other","provider":"custom","model":"b","baseUrl":"http://localhost:8001"}
        ], "activeProviderProfileId":"two"});
        fs::write(&path, json_text(&original).unwrap()).unwrap();
        let models = admin_order_models(&["neon"]);
        write_terminal_fixture("openclaude", &models, "fixture", ToolProtocol::OpenAiChat).unwrap();
        let mut config = read_agent_document("openclaude", &path).unwrap();
        assert_eq!(config["providerProfiles"].as_array().unwrap().len(), 3);
        config["providerProfiles"][0]["model"] = "edited".into();
        fs::write(&path, json_text(&config).unwrap()).unwrap();
        remove_additional_tool_config("openclaude").unwrap();
        let restored = read_agent_document("openclaude", &path).unwrap();
        assert_eq!(restored["providerProfiles"].as_array().unwrap().len(), 2);
        assert_eq!(restored["providerProfiles"][0]["model"], "edited");
        assert_eq!(restored["activeProviderProfileId"], "two");
    });
}

#[test]
fn terminal_agents_droid_saves_fallback_when_preview_needs_no_file_write() {
    with_temp_home(|_| {
        let mut models = admin_order_models(&["neon"]);
        models[0].native_protocols = vec!["anthropic_messages".to_owned()];
        write_terminal_fixture("droid", &models, "fixture", ToolProtocol::OpenAiChat).unwrap();
        let protocol = ToolProtocol::OpenAiResponses;
        let apply = || write_terminal_fixture("droid", &models, "fixture", protocol);
        let preview = || preview_tool_config_apply(apply);
        let current = || {
            check_tool_config_by_name(
                "droid",
                TOOL_CONFIG_OPENAI_BASE_URL,
                TOOL_CONFIG_ROOT_URL,
                "fixture",
            )
            .unwrap()
            .details["tool_protocol"]
                .clone()
        };
        assert!(preview().unwrap().already_configured);
        assert_eq!(current(), "openai_chat");
        set_test_tool_runtime("droid", true);
        let ticket = create_tool_config_operation("droid", ToolConfigAction::Apply, false).unwrap();
        let operation = start_tool_config_operation(
            &ticket.operation_id,
            "droid",
            ToolConfigAction::Apply,
            false,
        )
        .unwrap();
        let outcome = execute_atomic_tool_config_operation_with_preview(
            &operation,
            Some(protocol.as_str()),
            "fallback-only",
            None,
            preview,
            || panic!("Droid settings must not be rewritten"),
            |_| unreachable!(),
        );
        finish_tool_config_operation(&operation, outcome.is_ok());
        assert!(matches!(
            outcome.unwrap(),
            ToolConfigWriteOutcome::Completed(_)
        ));
        assert_eq!(current(), protocol.as_str());
    });
}

#[test]
fn terminal_agents_omp_does_not_claim_migrated_providers() {
    with_temp_home(|_| {
        let path = terminal_agent_config_path("omp").unwrap();
        let legacy = path.with_extension("json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let before = r#"{ // OMP accepts commented JSON
            "providers": {"personal": {"baseUrl":"http://localhost:8080/v1","models":[{"id":"mine"}]}},
        }"#;
        fs::write(&legacy, before).unwrap();
        let models = admin_order_models(&["neon"]);
        write_terminal_fixture("omp", &models, "fixture", ToolProtocol::OpenAiChat).unwrap();
        let mut current = read_agent_document("omp", &path).unwrap();
        assert!(current["providers"]["const-api"].is_object());
        current["providers"]["other"] = serde_json::json!({"models":[{"id":"later"}]});
        fs::write(&path, serde_yaml::to_string(&current).unwrap()).unwrap();
        remove_additional_tool_config("omp").unwrap();
        let remaining = read_agent_document("omp", &path).unwrap();
        assert_eq!(
            remaining["providers"]["personal"]["models"][0]["id"],
            "mine"
        );
        assert_eq!(remaining["providers"]["other"]["models"][0]["id"], "later");
        assert!(remaining["providers"].get("const-api").is_none());
        assert!(fs::read_to_string(legacy).unwrap() == before);
    });
}

#[test]
fn terminal_agents_continue_can_refresh_a_previously_blank_yaml_file() {
    with_temp_home(|_| {
        let path = terminal_agent_config_path("continue").unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "  \n").unwrap();
        for model in ["first", "second"] {
            write_terminal_fixture(
                "continue",
                &admin_order_models(&[model]),
                "fixture",
                ToolProtocol::OpenAiChat,
            )
            .unwrap();
            let config = read_agent_document("continue", &path).unwrap();
            assert_eq!(config["models"].as_array().unwrap().len(), 1);
            assert_eq!(config["models"][0]["model"], model);
        }
        remove_additional_tool_config("continue").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "  \n");
    });
}
