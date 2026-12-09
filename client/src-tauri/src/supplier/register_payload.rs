pub(crate) fn supplier_register_message(config: &SupplierAgentConfig) -> SupplierMessage {
    let payload = serde_json::json!({
        "client_id": config.client_id,
        "client_version": env!("CARGO_PKG_VERSION"),
        "client_revision": option_env!("GITHUB_SHA").unwrap_or("unknown"),
        "client_profile": if cfg!(debug_assertions) { "debug" } else { "release" },
        "session_id": config.session_id,
        "partial_update": true,
        "channels": config
            .suppliers
            .iter()
            .filter(|supplier| {
                supplier.source_driver != crate::source_driver::SourceDriverId::LanShare
            })
            .map(|supplier| supplier_register_payload(config, supplier))
            .collect::<Vec<_>>(),
        "transport_features": [
            SUPPLIER_TRANSPORT_FRAME_COMPRESSION_FEATURE,
            SUPPLIER_MESSAGE_CHUNKS_FEATURE,
            SUPPLIER_LARGE_MESSAGES_FEATURE,
            SUPPLIER_TRANSPORT_STREAM_RESUME_FEATURE,
            SUPPLIER_TRANSPORT_STREAM_PROGRESS_FEATURE
        ]
    })
    .as_object()
    .cloned()
    .unwrap_or_default();
    SupplierMessage {
        output_credit: None,
        id: "register".to_string(),
        kind: "register".to_string(),
        payload,
    }
}

pub(crate) fn supplier_register_payload(
    agent: &SupplierAgentConfig,
    config: &SupplierConfig,
) -> serde_json::Map<String, serde_json::Value> {
    let execution_kind = crate::channel_executor::execution_kind_for_source(config.source_driver)
        .unwrap_or(crate::source_driver::ExecutionKind::HttpSurface);
    let is_subscription = execution_kind != crate::source_driver::ExecutionKind::HttpSurface
        || crate::coding_plan::has_quota(config.source_driver);
    let quota = if is_subscription {
        subscription_quota_snapshot(config)
    } else {
        SubscriptionQuotaSnapshot {
            status: "not_applicable".to_string(),
            remaining_ratio: 0.0,
            daily_used: 0,
            daily_limit: 0,
            checked_at_unix: now_unix(),
            quota_source: "unknown".to_string(),
            quota_window: String::new(),
            quota_used_percent: 0.0,
            quota_reset_at_unix: 0,
            quota_windows: Vec::new(),
        }
    };
    let safety = if is_subscription {
        subscription_safety_state_for_channel(config).ok()
    } else {
        None
    };
    let quota_reserve = quota_reserve_decision(
        &quota.quota_windows,
        config.quota_reserve_percent(),
        now_unix(),
    );
    let safety_state = safety
        .as_ref()
        .map(|state| state.state.clone())
        .unwrap_or_else(|| "not_applicable".to_string());
    let derived_health_status = match safety_state.as_str() {
        "risk_blocked" | "auth_error" | "disabled" => "blocked",
        "cooldown" => "degraded",
        _ => "available",
    };
    let health_status = config
        .registration_health_status
        .as_deref()
        .unwrap_or(derived_health_status);
    let derived_quota_status = if safety_state == "quota_exhausted" {
        "exhausted".to_string()
    } else {
        quota.status.clone()
    };
    let quota_status = config
        .registration_quota_status
        .clone()
        .unwrap_or(derived_quota_status);
    let channel_id = if config.channel_id.trim().is_empty() {
        config.node_id.trim().to_string()
    } else {
        config.channel_id.trim().to_string()
    };
    let unit_id = supplier_unit_id(&agent.client_id, &channel_id);
    let provider_kind = supplier_provider_kind(config);
    let endpoint_kind = supplier_endpoint_kind(config);
    let channel = channel_from_supplier(channel_id.clone(), config);
    let cache_domain_id = crate::channel_identity::channel_cache_domain_id(
        &channel,
        &agent.endpoint_key(),
    )
    .unwrap_or_default();
    let cache_domain_confidence = if cache_domain_id.is_empty() {
        "unknown"
    } else {
        "exact"
    };
    let surface_bindings = supplier_surface_bindings(config, &channel_id);
    let native_protocols = supplier_native_protocols(config);
    let mut supported_operations = supplier_supported_operations(config);
    let mut native_capabilities = supplier_native_capability_evidence(config, &native_protocols);
    let effective_capabilities =
        supplier_effective_capability_evidence(config.source_driver, &native_capabilities, &native_protocols);
    let conversion_reachability = supplier_conversion_reachability(config.source_driver, &native_protocols);
    let mut models = config.models.clone();
    if config.source_driver == crate::source_driver::SourceDriverId::OpenAiSubscription
        && config.registration_health_status.as_deref() != Some("blocked")
    {
        // Voice entitlement is separate from the Responses model listing. This
        // declares an executable model, not a successful/paid entitlement probe.
        for model in [crate::codex_identity::LIVE_MODEL, "gpt-live-1-codex"] {
            if !models.iter().any(|listed| listed == model) {
                models.push(model.to_string());
            }
        }
    }
    models = availability::effective_models(&channel, models);
    let images = crate::image_models::ChannelImages::new(&channel);
    let media = crate::media_models::ChannelMedia::new(&channel);
    if config.source_driver == crate::source_driver::SourceDriverId::Openrouter {
        native_capabilities.push(SupplierCapabilityEvidence {
            feature: "image_cost_receipt".into(),
            model_pattern: Some("*".into()),
            state: "supported".into(),
            source: "driver_contract".into(),
            protocol: "openai_responses".into(),
            capability_layer: "model_wire".into(),
            observed_at_unix: 0,
            release_status: Some("supported".into()),
            token_limit: None,
            target_protocol: None,
            conversion_level: None,
        });
    }
    for model in &models {
        let image_contract = images.model(model).filter(|ops| ops.generate || ops.edit);
        let operations = image_contract.into_iter().flat_map(|ops| {
            [(crate::image_models::GENERATE, ops.generate), (crate::image_models::EDIT, ops.edit)]
        }).chain(media.model(model).names().map(|op| (op, true)));
        for (operation, enabled) in operations {
            let openrouter = config.source_driver == crate::source_driver::SourceDriverId::Openrouter;
            if openrouter && enabled
                && matches!(operation, crate::image_models::GENERATE | crate::image_models::EDIT | crate::media_models::VIDEO)
                && !supported_operations.iter().any(|item| item == operation)
            {
                supported_operations.push(operation.to_owned());
            }
            let source = if openrouter && matches!(operation, crate::image_models::GENERATE | crate::image_models::EDIT) {
                "openrouter_images"
            } else {
                "driver_contract"
            };
            native_capabilities.push(SupplierCapabilityEvidence {
                feature: format!("operation:{operation}"), model_pattern: Some(model.clone()),
                state: if enabled { "supported" } else { "unsupported" }.into(), source: source.into(),
                protocol: "openai_responses".into(), capability_layer: "model_wire".into(),
                observed_at_unix: 0, release_status: Some("supported".into()),
                token_limit: None, target_protocol: None, conversion_level: None,
            });
        }
    }
    let mut payload = serde_json::json!({
             "channel_id": channel_id,
             "supplier_unit_id": unit_id,
             "source_driver": config.source_driver,
             "executor": config.executor,
             "name": config.name,
            "public_model": config.public_model,
            "upstream_model": config.upstream_model,
            "models": models,
            "provider_kind": provider_kind,
            "endpoint_kind": endpoint_kind,
            "cache_domain_id": cache_domain_id,
            "cache_domain_confidence": cache_domain_confidence,
            "surface_bindings": surface_bindings,
            "default_target_protocol": config.default_target.protocol.as_str(),
            "duplex_session_kinds": ["openai_responses", "native_realtime", "native_realtime_call"],
            "native_protocols": native_protocols,
            "native_capabilities": native_capabilities,
            "conversion_reachability": conversion_reachability,
            "supported_protocols": native_protocols,
            "protocol_capabilities": supplier_protocol_capabilities(config),
            "price_ratio": config.price_ratio,
            "health_status": health_status,
            "quota_status": quota_status,
            "remaining_ratio": quota.remaining_ratio,
            "daily_used": quota.daily_used,
            "daily_limit": quota.daily_limit,
            "quota_checked_at_unix": quota.checked_at_unix,
            "quota_source": quota.quota_source,
            "quota_window": quota.quota_window,
            "quota_used_percent": quota.quota_used_percent,
            "quota_reset_at_unix": quota.quota_reset_at_unix,
            "quota_windows": quota.quota_windows,
            "safety_state": safety_state,
            "last_error_kind": safety.as_ref().map(|state| state.last_error_kind.clone()).unwrap_or_default(),
            "last_status": safety.as_ref().map(|state| state.last_status).unwrap_or_default(),
            "cooldown_until_unix": safety.as_ref().map(|state| state.cooldown_until_unix).unwrap_or_default(),
            "success_ewma": safety.as_ref().map(|state| state.success_ewma).unwrap_or(1.0),
            "latency_ewma_ms": safety.as_ref().map(|state| state.latency_ewma_ms).unwrap_or_default(),
            "current_concurrency": crate::channel_concurrency::current(&channel_id),
            "max_concurrency": safety.as_ref().map(|state| state.max_concurrency).unwrap_or(config.max_concurrency()),
            "last_probe_ms": 0
        })
        .as_object()
        .cloned()
        .unwrap_or_default();
    payload.insert("gemini_v1".into(), true.into());
    if let Some(observation) = availability::health_observation(&channel_from_supplier(channel_id.clone(), config)) {
        payload.insert("health_observation".into(), serde_json::json!(observation));
    }
    if config.source_driver == crate::source_driver::SourceDriverId::GeminiSubscription && config.subscription.antigravity_agy {
        payload.insert("checks_prepared_context".into(), true.into());
    }
    let failures = local_failure::snapshot(&channel_from_supplier(channel_id.clone(), config));
    if !failures.is_empty() {
        payload.insert("local_failure_observations".into(), failures.into());
    }
    payload.insert(
        "quota_reserve_percent".to_string(),
        serde_json::json!(config.quota_reserve_percent()),
    );
    payload.insert(
        "quota_reserve_blocked".to_string(),
        serde_json::json!(quota_reserve
            .as_ref()
            .is_some_and(|decision| decision.blocked)),
    );
    payload.insert(
        "quota_reserve_window".to_string(),
        serde_json::json!(quota_reserve
            .as_ref()
            .map(|decision| decision.window.clone())
            .unwrap_or_default()),
    );
    payload.insert(
        "quota_reserve_remaining_percent".to_string(),
        serde_json::json!(quota_reserve
            .as_ref()
            .map(|decision| decision.remaining_percent)
            .unwrap_or_default()),
    );
    payload.insert(
        "quota_reserve_reset_at_unix".to_string(),
        serde_json::json!(quota_reserve
            .as_ref()
            .map(|decision| decision.reset_at_unix)
            .unwrap_or_default()),
    );
    payload.insert(
        "effective_capabilities".to_string(),
        serde_json::json!(effective_capabilities),
    );
    payload.insert(
        "supported_operations".to_string(),
        serde_json::json!(supported_operations),
    );
    payload.insert(
        "transport_features".to_string(),
        serde_json::json!([
            SUPPLIER_TRANSPORT_FRAME_COMPRESSION_FEATURE,
            SUPPLIER_TRANSPORT_STREAM_RESUME_FEATURE
        ]),
    );
    if config.registration_removed {
        payload.insert("removed".to_string(), serde_json::Value::Bool(true));
    }
    payload
}

fn supplier_supported_operations(config: &SupplierConfig) -> Vec<String> {
    let execution_kind = crate::channel_executor::execution_kind_for_source(config.source_driver)
        .unwrap_or(crate::source_driver::ExecutionKind::HttpSurface);
    let (bound_surfaces, responses_websocket) = if execution_kind == crate::source_driver::ExecutionKind::HttpSurface {
        let channel_id = if config.channel_id.trim().is_empty() {
            config.node_id.trim()
        } else {
            config.channel_id.trim()
        };
        let channel = crate::channel_from_supplier(channel_id.to_string(), config);
        let can_serve_responses = crate::channel_surface::channel_surface_target(
            &channel, crate::surface::ApiSurface::OpenAi,
            Some(crate::protocol::kind::ProtocolKind::OpenAiResponses), false,
        ).is_some();
        let surfaces = crate::channel_surface::normalize_channel_surface_bindings(&channel)
            .into_iter()
            .map(|binding| binding.surface)
            .collect::<std::collections::HashSet<_>>();
        (surfaces, can_serve_responses)
    } else {
        (std::collections::HashSet::new(), admit_subscription_responses_stream(config.source_driver).is_ok())
    };
    let mut operations = crate::surface::registered_supplier_http_operations()
        .into_iter()
        .filter(|(_, operation, _)| crate::openrouter::supports_operation(config.source_driver, *operation))
        // Register image and video creation only for actual account models.
        // Status remains available independently for previously accepted jobs.
        .filter(|(_, op, _)| !(config.source_driver == crate::source_driver::SourceDriverId::Openrouter
            && matches!(op, crate::surface::ApiOperation::ImagesGenerations
                | crate::surface::ApiOperation::ImagesEdits | crate::surface::ApiOperation::VideosCreate)))
        .filter(|(surface, operation, protocol)| match execution_kind {
            crate::source_driver::ExecutionKind::HttpSurface => bound_surfaces.contains(surface),
            _ => {
                crate::source_driver::admit_subscription_operation(
                    config.source_driver,
                    *surface,
                    *operation,
                    *protocol,
                    crate::source_driver::SubscriptionResponseMode::Buffered,
                )
                .is_ok()
                    || crate::source_driver::admit_subscription_operation(
                        config.source_driver,
                        *surface,
                        *operation,
                        *protocol,
                        crate::source_driver::SubscriptionResponseMode::Sse,
                    )
                    .is_ok()
            }
        })
        .map(|(surface, operation, _)| format!("{}.{}", surface.as_str(), operation.as_str()))
        .collect::<Vec<_>>();
    if config.source_driver == crate::source_driver::SourceDriverId::OpenAiSubscription {
        operations.push("openai.realtime_live_connect".to_string());
        operations.push("openai.realtime_live_call_create".to_string());
        operations.push("openai.realtime_calls_create".to_string());
    } else if execution_kind == crate::source_driver::ExecutionKind::HttpSurface
        && bound_surfaces.contains(&crate::surface::ApiSurface::OpenAi) {
        operations.push("openai.realtime_websocket".to_string());
        operations.push("openai.realtime_calls_create".to_string());
        operations.push("openai.realtime_live_call_create".to_string());
    }
    if execution_kind == crate::source_driver::ExecutionKind::HttpSurface
        && bound_surfaces.contains(&crate::surface::ApiSurface::Gemini) {
        operations.push("gemini.live_websocket".to_string());
    }
    // Every model channel can answer token-count preflights: native counters
    // keep their adapters; missing counters use the reviewed local estimator.
    // Keep capability advertisement aligned with execution for routing and
    // rolling-upgrade operation gates.
    let model_channel = execution_kind != crate::source_driver::ExecutionKind::HttpSurface
        || !bound_surfaces.is_empty();
    if model_channel {
        operations.extend([
            "anthropic.count_tokens".to_string(),
            "gemini.count_tokens".to_string(),
            "openai.responses_input_tokens".to_string(),
        ]);
    }
    operations.retain(|operation| operation != "openai.responses_compact"
        || crate::detection::responses_features::operation_support(&config.detection_checks, operation) != Some(false));
    if crate::coding_gateway::is_gateway(config.source_driver) {
        // A coding gateway is not the provider's files/realtime/media API.
        operations.retain(|operation| matches!(operation.as_str(),
            "openai.chat_completions" | "openai.responses" | "anthropic.messages"
            | "gemini.generate_content" | "gemini.stream_generate_content"
            | "anthropic.count_tokens" | "gemini.count_tokens" | "openai.responses_input_tokens")
            || crate::detection::responses_features::operation_support(&config.detection_checks, operation) == Some(true));
    }
    // Describes the supplier tunnel endpoint, including execution through a
    // streaming adapter. A provider's native WebSocket probe remains separate.
    if responses_websocket {
        operations.push("openai.responses_websocket".to_string());
    }
    operations.sort_unstable();
    operations.dedup();
    operations
}

pub(crate) fn admit_subscription_responses_stream(driver: crate::source_driver::SourceDriverId) -> Result<()> {
    crate::source_driver::admit_subscription_operation(
        driver, crate::surface::ApiSurface::OpenAi, crate::surface::ApiOperation::Responses,
        Some(crate::protocol::kind::ProtocolKind::OpenAiResponses),
        crate::source_driver::SubscriptionResponseMode::Sse,
    ).map(|_| ())
}

fn supplier_surface_bindings(config: &SupplierConfig, channel_id: &str) -> Vec<serde_json::Value> {
    let mut channel = crate::channel_from_supplier(channel_id.to_string(), config);
    channel.surface_bindings = config.surface_bindings.clone();
    crate::channel_surface::normalize_channel_surface_bindings(&channel)
        .into_iter()
        .map(|binding| {
            serde_json::json!({
                "surface": binding.surface,
                "endpoint_profile": binding.endpoint_profile,
                "verification": binding.verification,
                "protocols": binding.protocols,
            })
        })
        .collect()
}

fn supplier_native_protocols(config: &SupplierConfig) -> Vec<String> {
    let channel_id = if config.channel_id.trim().is_empty() {
        config.node_id.trim()
    } else {
        config.channel_id.trim()
    };
    let channel = crate::channel_from_supplier(channel_id.to_string(), config);
    crate::channel_surface::protocols_from_surface_bindings(&channel)
}

fn supplier_native_capability_evidence(
    config: &SupplierConfig,
    native_protocols: &[String],
) -> Vec<SupplierCapabilityEvidence> {
    let mut evidence = Vec::new();
    for protocol in native_protocols {
        let mut profiles = config
            .capability_profiles
            .iter()
            .cloned()
            .filter(|profile| profile.protocol.trim() == protocol)
            .collect::<Vec<_>>();
        if profiles.is_empty() {
            profiles.push(ChannelCapabilityProfile {
                protocol: protocol.clone(),
                capability_layer: "model_wire".to_string(),
                non_stream_json: true,
                stream_sse: true,
                verification_state: "inferred".to_string(),
                verified_at_unix: now_unix(),
                ..Default::default()
            });
        }
        for profile in profiles {
            if profile.catalog_metadata && !profile.model_pattern.is_empty()
                && !profile.model_pattern.contains(['*', '?'])
                && !matches!(profile.release_status.as_str(), "suspended" | "prepared")
                && profile.verification_state != "rejected"
            {
                for (feature, token_limit) in [
                    ("context_tokens", profile.context_tokens),
                    ("max_context_tokens", profile.max_context_tokens),
                    ("input_tokens", profile.input_tokens),
                    ("output_tokens", profile.output_tokens),
                ] {
                    if let Some(tokens) =
                        token_limit.filter(|tokens| *tokens > 0 && *tokens <= i64::MAX as u64)
                    {
                        evidence.push(SupplierCapabilityEvidence {
                            feature: feature.into(), token_limit: Some(tokens), state: "supported".into(),
                            source: "provider_metadata".into(), capability_layer: "model_wire".into(),
                            model_pattern: Some(profile.model_pattern.clone()), protocol: protocol.clone(),
                            observed_at_unix: profile.verified_at_unix, target_protocol: None,
                            conversion_level: None, release_status: Some("supported".into()),
                        });
                    }
                }
            }
            let capability_layer =
                crate::model::normalized_capability_layer(&profile.capability_layer).to_string();
            let routable_layer =
                crate::model::capability_layer_is_routable(&capability_layer);
            let model_pattern = if profile.model_pattern.trim().is_empty() {
                None
            } else {
                Some(profile.model_pattern.trim().to_string())
            };
            let source = supplier_capability_evidence_source(config, &profile);
            let observed_at_unix = profile.verified_at_unix.max(0);
            let release_status = (!profile.release_status.trim().is_empty())
                .then(|| profile.release_status.trim().to_ascii_lowercase());
            let release_status_value = release_status.as_deref().unwrap_or("supported");
            // The marker retains the source catalog contract after a gateway's
            // qualified wire ID is projected to its reviewed public name.
            if capability_layer == "model_wire"
                && matches!(source.as_str(), "provider_metadata" | "live_probe" | "user_declaration")
                && matches!(config.source_driver, crate::source_driver::SourceDriverId::OpencodeConsole | crate::source_driver::SourceDriverId::CustomEndpoint | crate::source_driver::SourceDriverId::Openrouter)
                && let Some(operation) = crate::media_models::catalog_native_operation(config.source_driver, &profile)
            {
                evidence.push(SupplierCapabilityEvidence {
                    feature: format!("operation:{operation}"),
                    token_limit: None, state: "supported".into(), source: source.clone(),
                    capability_layer: capability_layer.clone(), model_pattern: model_pattern.clone(),
                    protocol: protocol.clone(), observed_at_unix, target_protocol: None,
                    conversion_level: None, release_status: release_status.clone(),
                });
            }
            for (feature, supported, unsupported) in [
                ("non_stream_json", profile.non_stream_json, profile.catalog_protocol_supported == Some(false)),
                ("stream", profile.stream_sse, profile.stream_sse_unsupported || profile.catalog_protocol_supported == Some(false)),
                ("tool_calls", profile.tool_calls, false),
                ("tool_choice", profile.tool_choice, false),
                ("parallel_tool_calls", profile.parallel_tool_calls, false),
                ("json_schema", profile.json_schema, false),
                ("reasoning", profile.reasoning, false),
                ("thinking", profile.thinking, false),
                ("vision", profile.vision, false),
                (
                    "image_input",
                    profile.vision || profile.image_input,
                    profile.input_modalities_authoritative
                        && !(profile.vision || profile.image_input),
                ),
                (
                    "image_output",
                    profile.image_output,
                    profile.output_modalities_authoritative && !profile.image_output,
                ),
                (
                    "audio_input",
                    profile.audio_input,
                    profile.input_modalities_authoritative && !profile.audio_input,
                ),
                (
                    "audio_output",
                    profile.audio_output,
                    profile.output_modalities_authoritative && !profile.audio_output,
                ),
                (
                    "video_input",
                    profile.video_input,
                    profile.input_modalities_authoritative && !profile.video_input,
                ),
                (
                    "video_output",
                    profile.video_output,
                    profile.output_modalities_authoritative && !profile.video_output,
                ),
                (
                    "file_input",
                    profile.file_input,
                    profile.input_modalities_authoritative && !profile.file_input,
                ),
                (
                    "file_output",
                    profile.file_output,
                    profile.output_modalities_authoritative && !profile.file_output,
                ),
                ("cache_control", profile.cache_control, false),
                ("custom_tool", profile.custom_tool, false),
            ] {
                if (model_pattern.is_some() || !routable_layer) && !supported && !unsupported {
                    continue;
                }
                evidence.push(SupplierCapabilityEvidence {
                    feature: feature.to_string(),
                    token_limit: None,
                    state: if release_status_value == "prepared" {
                        "unknown"
                    } else if release_status_value == "suspended" {
                        "unsupported"
                    } else if supported {
                        "supported"
                    } else if unsupported {
                        "unsupported"
                    } else {
                        "unknown"
                    }
                    .to_string(),
                    source: source.clone(),
                    capability_layer: capability_layer.clone(),
                    model_pattern: model_pattern.clone(),
                    protocol: protocol.clone(),
                    observed_at_unix,
                    target_protocol: None,
                    conversion_level: None,
                    release_status: release_status.clone(),
                });
            }
            let inferred_hosted_tools =
                if routable_layer {
                    supplier_native_hosted_tools_for_protocol(
                        config,
                        protocol,
                        &typed_subscription_provider(config),
                    )
                } else {
                    Vec::new()
                };
            for hosted_tool in
                merged_hosted_tools(profile.hosted_tools, inferred_hosted_tools)
            {
                evidence.push(SupplierCapabilityEvidence {
                    feature: format!("hosted_tool:{hosted_tool}"),
                    token_limit: None,
                    state: match release_status_value {
                        "prepared" => "unknown",
                        "suspended" => "unsupported",
                        _ => "supported",
                    }
                    .to_string(),
                    source: source.clone(),
                    capability_layer: capability_layer.clone(),
                    model_pattern: model_pattern.clone(),
                    protocol: protocol.clone(),
                    observed_at_unix,
                    target_protocol: None,
                    conversion_level: None,
                    release_status: release_status.clone(),
                });
            }
        }
    }
    let compaction_models =
        supplier_server_side_compaction_model_patterns(config, native_protocols);
    let compaction_observed_at = now_unix();
    for model_pattern in compaction_models {
        evidence.push(SupplierCapabilityEvidence {
            feature: "server_side_compaction".to_string(),
            token_limit: None,
            state: "supported".to_string(),
            source: "driver_contract".to_string(),
            capability_layer: "model_wire".to_string(),
            model_pattern: Some(model_pattern),
            protocol: "anthropic_messages".to_string(),
            observed_at_unix: compaction_observed_at,
            target_protocol: None,
            conversion_level: None,
            release_status: Some("experimental".to_string()),
        });
    }
    evidence.extend(supplier_surface_operation_evidence(
        config,
        native_protocols,
    ));
    crate::coding_gateway::scope_native_evidence(config.source_driver, &config.models, &config.capability_profiles, &mut evidence);
    evidence
}

fn supplier_surface_operation_evidence(
    config: &SupplierConfig,
    native_protocols: &[String],
) -> Vec<SupplierCapabilityEvidence> {
    config
        .detection_checks
        .iter()
        .filter(|check| check.name == "surface_operation_family")
        .filter(|check| {
            check.protocol.trim().is_empty()
                || native_protocols
                    .iter()
                    .any(|protocol| protocol == check.protocol.trim())
        })
        .filter_map(|check| {
            let capability = check.capability.trim();
            if capability.is_empty() {
                return None;
            }
            let (state, source) = match check.status.trim().to_ascii_lowercase().as_str() {
                "driver_contract" => ("supported", "driver_contract"),
                "verified" => ("supported", "live_probe"),
                "unsupported" => ("unsupported", "live_probe"),
                "credential_limited" => ("unknown", "credential_scope"),
                _ => ("unknown", "inferred"),
            };
            let protocol = check
                .protocol
                .trim()
                .is_empty()
                .then(|| native_protocols.first().cloned())
                .flatten()
                .unwrap_or_else(|| check.protocol.trim().to_string());
            (!protocol.is_empty()).then(|| SupplierCapabilityEvidence {
                token_limit: None,
                feature: format!("surface_family:{capability}"),
                state: state.to_string(),
                source: source.to_string(),
                capability_layer: "driver".to_string(),
                model_pattern: None,
                protocol,
                observed_at_unix: check.checked_at_unix.max(0),
                target_protocol: None,
                conversion_level: None,
                release_status: Some("supported".to_string()),
            })
        })
        .collect()
}

fn supplier_capability_evidence_source(
    config: &SupplierConfig,
    profile: &ChannelCapabilityProfile,
) -> String {
    match profile.verification_state.trim() {
        "driver_contract" => "driver_contract",
        "verified" => "live_probe",
        "declared" if profile.capability_layer == "driver"
            && matches!(config.executor, crate::model::ChannelExecutorLocator::RetainedSubscription { .. }) => "driver_contract",
        "declared" if config.source_driver == crate::source_driver::SourceDriverId::OpencodeConsole
            && profile.catalog_metadata => "provider_metadata",
        "declared" if source_driver_owns_provider_metadata(config.source_driver) => {
            "provider_metadata"
        }
        "declared" => "user_declaration",
        _ => "inferred",
    }
    .to_string()
}

fn supplier_conversion_reachability(
    source_driver: crate::source_driver::SourceDriverId,
    native_protocols: &[String],
) -> Vec<SupplierConversionReachability> {
    let approximate_adapter = supplier_uses_approximate_subscription(source_driver);
    const INBOUND_PROTOCOLS: [&str; 4] = [
        "openai_responses",
        "openai_chat",
        "anthropic_messages",
        "gemini_native",
    ];
    let mut reachability = Vec::new();
    for source in INBOUND_PROTOCOLS {
        for target in native_protocols {
            if crate::protocol::kind::ProtocolKind::parse(target).is_err() {
                continue;
            }
            reachability.push(SupplierConversionReachability {
                source_protocol: source.to_string(),
                target_protocol: target.clone(),
                state: if source == target && !approximate_adapter {
                    "native"
                } else {
                    "convertible"
                }
                .to_string(),
            });
        }
    }
    reachability
}

fn supplier_uses_approximate_subscription(
    source_driver: crate::source_driver::SourceDriverId,
) -> bool {
    crate::source_driver::source_driver(source_driver)
        .expect("configured source drivers come from the validated manifest")
        .subscription_contract()
        .is_some_and(|contract| {
            let conversion = &contract.generation.conversion;
            [conversion.request, conversion.response, conversion.stream]
                .contains(&crate::source_driver::ConversionLevel::C2)
        })
}

fn supplier_effective_capability_evidence(
    source_driver: crate::source_driver::SourceDriverId,
    native: &[SupplierCapabilityEvidence],
    native_protocols: &[String],
) -> Vec<SupplierCapabilityEvidence> {
    use crate::protocol::kind::ProtocolKind;

    let approximate_adapter = supplier_uses_approximate_subscription(source_driver);

    const INBOUND_PROTOCOLS: [&str; 4] = [
        "openai_responses",
        "openai_chat",
        "anthropic_messages",
        "gemini_native",
    ];
    let native_protocols = native_protocols
        .iter()
        .filter_map(|protocol| ProtocolKind::parse(protocol).ok())
        .collect::<std::collections::HashSet<_>>();
    let mut effective = Vec::new();
    for item in native {
        if !crate::model::capability_layer_is_routable(&item.capability_layer) {
            continue;
        }
        if item.state == "unknown" {
            continue;
        }
        if matches!(
            item.release_status.as_deref(),
            Some("prepared") | Some("suspended")
        ) {
            continue;
        }
        let Ok(target) = ProtocolKind::parse(&item.protocol) else {
            continue;
        };
        if !native_protocols.contains(&target) {
            continue;
        }
        for source_name in INBOUND_PROTOCOLS {
            let Ok(source) = ProtocolKind::parse(source_name) else {
                continue;
            };
            if source != target
                && !effective_feature_is_representable_from(source, &item.feature)
            {
                continue;
            }
            let mut projected = item.clone();
            projected.protocol = source_name.to_string();
            projected.target_protocol = Some(item.protocol.clone());
            projected.conversion_level = Some(
                if approximate_adapter {
                    "compatible"
                } else if source == target {
                    "native"
                } else {
                    "lossless"
                }
                .to_string(),
            );
            effective.push(projected);
        }
    }
    effective
}

fn effective_feature_is_representable_from(
    protocol: crate::protocol::kind::ProtocolKind,
    feature: &str,
) -> bool {
    use crate::protocol::capability::{protocol_wire_supports, Feature};

    let feature = match feature {
        "non_stream_json" => return true,
        "stream" => Feature::Stream,
        "tool_calls" => Feature::Tools,
        "tool_choice" => Feature::ToolChoiceNamed,
        "parallel_tool_calls" => Feature::ParallelTools,
        "json_schema" => Feature::JsonSchema,
        "reasoning" | "thinking" => Feature::Reasoning,
        "vision" | "image_input" => Feature::ImageInput,
        "audio_input" => Feature::AudioInput,
        "audio_output" => Feature::AudioOutput,
        "video_input" => Feature::VideoInput,
        "file_input" => Feature::FileInput,
        "cache_control" => Feature::CacheControl,
        "custom_tool" => Feature::CustomTools,
        feature if feature.starts_with("hosted_tool:") => match &feature["hosted_tool:".len()..] {
            "web_search" => Feature::HostedWebSearch,
            "file_search" => Feature::HostedFileSearch,
            "code_interpreter" | "code_execution" => Feature::HostedCodeExecution,
            "computer_use" => Feature::HostedComputerUse,
            "mcp" => Feature::HostedMcp,
            "url_context" => Feature::HostedUrlContext,
            _ => Feature::HostedProviderTool,
        },
        // Output-only media and resource surfaces do not yet have a protocol-neutral request
        // mapping. Keep them native until an operation adapter proves equivalence.
        _ => return false,
    };
    protocol_wire_supports(protocol, feature)
}

fn supplier_server_side_compaction_model_patterns(
    config: &SupplierConfig,
    native_protocols: &[String],
) -> Vec<String> {
    if config.source_driver != crate::source_driver::SourceDriverId::ClaudeSubscription
        || !native_protocols
            .iter()
            .any(|protocol| protocol.trim() == "anthropic_messages")
    {
        return Vec::new();
    }

    // Older configs can carry a stale discovered model list while the public or
    // default upstream model remains routable. Consider all three sources so an
    // existing alias is not accidentally excluded from the model-scoped contract.
    let candidates = config
        .models
        .iter()
        .map(String::as_str)
        .chain([config.public_model.as_str(), config.upstream_model.as_str()]);
    let mut seen = std::collections::HashSet::new();
    candidates
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .filter(|model| {
            let upstream = crate::supplier::supplier_upstream_model_for_request(
                config,
                Some(model),
            );
            crate::protocol::anthropic_dialect::anthropic_model_supports_server_side_compaction(
                &upstream,
            )
        })
        .filter(|model| seen.insert(model.to_ascii_lowercase()))
        .map(str::to_string)
        .collect()
}

fn supplier_provider_kind(config: &SupplierConfig) -> String {
    provider_kind_for_driver(config.source_driver).to_string()
}

fn provider_kind_for_driver(driver: crate::source_driver::SourceDriverId) -> &'static str {
    match driver {
        crate::source_driver::SourceDriverId::OpenAiApi
        | crate::source_driver::SourceDriverId::OpenAiSubscription => "openai",
        crate::source_driver::SourceDriverId::AnthropicApi
        | crate::source_driver::SourceDriverId::ClaudeSubscription => "anthropic",
        crate::source_driver::SourceDriverId::GeminiApi
        | crate::source_driver::SourceDriverId::GeminiSubscription => "google",
        crate::source_driver::SourceDriverId::XaiApi
        | crate::source_driver::SourceDriverId::GrokSubscription => "xai",
        crate::source_driver::SourceDriverId::KiroSubscription => "kiro",
        crate::source_driver::SourceDriverId::CursorSubscription => "cursor",
        crate::source_driver::SourceDriverId::MistralApi => "mistral",
        crate::source_driver::SourceDriverId::DeepseekApi => "deepseek",
        crate::source_driver::SourceDriverId::DashscopeApi => "dashscope",
        crate::source_driver::SourceDriverId::MoonshotApi => "moonshot",
        crate::source_driver::SourceDriverId::ZhipuApi => "zhipu",
        crate::source_driver::SourceDriverId::MinimaxApi => "minimax",
        crate::source_driver::SourceDriverId::StepfunApi => "stepfun",
        crate::source_driver::SourceDriverId::AzureOpenAi => "azure_openai",
        crate::source_driver::SourceDriverId::BedrockMantle => "aws_bedrock",
        crate::source_driver::SourceDriverId::GroqApi => "groq",
        crate::source_driver::SourceDriverId::TogetherApi => "together",
        crate::source_driver::SourceDriverId::FireworksApi => "fireworks",
        crate::source_driver::SourceDriverId::PerplexityApi => "perplexity",
        crate::source_driver::SourceDriverId::HuggingfaceApi => "huggingface",
        crate::source_driver::SourceDriverId::NvidiaApi => "nvidia",
        crate::source_driver::SourceDriverId::SiliconflowApi => "siliconflow",
        crate::source_driver::SourceDriverId::VolcengineArkApi => "volcengine_ark",
        crate::source_driver::SourceDriverId::BaiduQianfanApi => "baidu_qianfan",
        crate::source_driver::SourceDriverId::TencentHunyuanApi => "tencent_hunyuan",
        crate::source_driver::SourceDriverId::Openrouter => "openrouter",
        crate::source_driver::SourceDriverId::OpencodeGo
        | crate::source_driver::SourceDriverId::OpencodeZen
        | crate::source_driver::SourceDriverId::OpencodeConsole => "opencode",
        crate::source_driver::SourceDriverId::KiloGateway => "kilo",
        crate::source_driver::SourceDriverId::ClineApi => "cline",
        crate::source_driver::SourceDriverId::CommandCode => "command_code",
        crate::source_driver::SourceDriverId::KimiCode => "moonshot",
        crate::source_driver::SourceDriverId::GlmCodingPlan => "zhipu",
        crate::source_driver::SourceDriverId::MinimaxTokenPlan => "minimax",
        crate::source_driver::SourceDriverId::OllamaCloud => "ollama",
        crate::source_driver::SourceDriverId::MuseCode => "meta",
        crate::source_driver::SourceDriverId::OpenDesignApi
        | crate::source_driver::SourceDriverId::OpenDesignSubscription => "opendesign",
        crate::source_driver::SourceDriverId::CopilotSubscription => "github_copilot",
        crate::source_driver::SourceDriverId::AbacusRoutellm => "abacus",
        crate::source_driver::SourceDriverId::PoeApi => "poe",
        crate::source_driver::SourceDriverId::Ollama
        | crate::source_driver::SourceDriverId::LmStudio
        | crate::source_driver::SourceDriverId::Vllm => "local",
        crate::source_driver::SourceDriverId::LanShare
        | crate::source_driver::SourceDriverId::CustomEndpoint
        | crate::source_driver::SourceDriverId::Omniroute => "custom",
    }
}

fn supplier_endpoint_kind(config: &SupplierConfig) -> String {
    match config.source_driver {
        crate::source_driver::SourceDriverId::OpenAiSubscription
        | crate::source_driver::SourceDriverId::ClaudeSubscription
        | crate::source_driver::SourceDriverId::GeminiSubscription
        | crate::source_driver::SourceDriverId::GrokSubscription
        | crate::source_driver::SourceDriverId::KiroSubscription
        | crate::source_driver::SourceDriverId::CursorSubscription
        | crate::source_driver::SourceDriverId::OpencodeConsole
        | crate::source_driver::SourceDriverId::OpenDesignSubscription
        | crate::source_driver::SourceDriverId::CopilotSubscription => "subscription",
        crate::source_driver::SourceDriverId::Ollama
        | crate::source_driver::SourceDriverId::LmStudio
        | crate::source_driver::SourceDriverId::Vllm => "local",
        crate::source_driver::SourceDriverId::LanShare
        | crate::source_driver::SourceDriverId::CustomEndpoint
        | crate::source_driver::SourceDriverId::Openrouter
        | crate::source_driver::SourceDriverId::OpencodeGo
        | crate::source_driver::SourceDriverId::OpencodeZen
        | crate::source_driver::SourceDriverId::KiloGateway
        | crate::source_driver::SourceDriverId::ClineApi
        | crate::source_driver::SourceDriverId::CommandCode
        | crate::source_driver::SourceDriverId::KimiCode
        | crate::source_driver::SourceDriverId::GlmCodingPlan
        | crate::source_driver::SourceDriverId::MinimaxTokenPlan
        | crate::source_driver::SourceDriverId::OllamaCloud
        | crate::source_driver::SourceDriverId::MuseCode
        | crate::source_driver::SourceDriverId::OpenDesignApi
        | crate::source_driver::SourceDriverId::Omniroute => "compatible_api",
        crate::source_driver::SourceDriverId::AbacusRoutellm
        | crate::source_driver::SourceDriverId::PoeApi => "compatible_api",
        crate::source_driver::SourceDriverId::AzureOpenAi
        | crate::source_driver::SourceDriverId::BedrockMantle
        | crate::source_driver::SourceDriverId::GroqApi
        | crate::source_driver::SourceDriverId::TogetherApi
        | crate::source_driver::SourceDriverId::FireworksApi
        | crate::source_driver::SourceDriverId::PerplexityApi
        | crate::source_driver::SourceDriverId::HuggingfaceApi
        | crate::source_driver::SourceDriverId::NvidiaApi
        | crate::source_driver::SourceDriverId::SiliconflowApi
        | crate::source_driver::SourceDriverId::VolcengineArkApi
        | crate::source_driver::SourceDriverId::BaiduQianfanApi
        | crate::source_driver::SourceDriverId::TencentHunyuanApi => "cloud_api",
        crate::source_driver::SourceDriverId::OpenAiApi
        | crate::source_driver::SourceDriverId::AnthropicApi
        | crate::source_driver::SourceDriverId::GeminiApi
        | crate::source_driver::SourceDriverId::XaiApi
        | crate::source_driver::SourceDriverId::MistralApi
        | crate::source_driver::SourceDriverId::DeepseekApi
        | crate::source_driver::SourceDriverId::DashscopeApi
        | crate::source_driver::SourceDriverId::MoonshotApi
        | crate::source_driver::SourceDriverId::ZhipuApi
        | crate::source_driver::SourceDriverId::MinimaxApi
        | crate::source_driver::SourceDriverId::StepfunApi => "official_api",
    }
    .to_string()
}

fn supplier_protocol_capabilities(config: &SupplierConfig) -> Vec<serde_json::Value> {
    if !config.capability_profiles.is_empty() {
        return supplier_protocol_capabilities_from_profiles(config);
    }
    let protocols = supplier_native_protocols(config);
    let subscription_provider = typed_subscription_provider(config);
    protocols
        .into_iter()
        .map(|protocol| {
            let mut capability = serde_json::json!({
                "protocol": protocol,
                "non_stream_json": true
            });
            // Signed Gemini history pins the next request to its native protocol.
            // The Antigravity adapter implements streamGenerateContent even before
            // the first capability probe. Explicit profiles take precedence above.
            if subscription_provider == "antigravity" && protocol == "gemini_native" {
                capability["stream_sse"] = serde_json::json!(true);
            }
            let hosted_tools = supplier_native_hosted_tools_for_protocol(
                config,
                &protocol,
                &subscription_provider,
            );
            if !hosted_tools.is_empty() {
                capability["hosted_tools"] = serde_json::json!(hosted_tools);
            }
            if supplier_native_custom_tool_for_protocol(config, &protocol, &subscription_provider) {
                capability["custom_tool"] = serde_json::json!(true);
            }
            capability
        })
        .collect()
}

fn supplier_protocol_capabilities_from_profiles(config: &SupplierConfig) -> Vec<serde_json::Value> {
    let subscription_provider = typed_subscription_provider(config);
    let native_protocols = supplier_native_protocols(config);
    config
        .capability_profiles
        .iter()
        .filter(|profile| {
            (profile.verification_state == "verified" || profile.verification_state == "declared")
                && native_protocols.contains(&profile.protocol)
                && profile.model_pattern.trim().is_empty()
                && crate::model::capability_layer_is_routable(&profile.capability_layer)
                && !matches!(
                    profile.release_status.trim().to_ascii_lowercase().as_str(),
                    "prepared" | "suspended"
                )
        })
        .map(|profile| {
            let mut capability = serde_json::json!({
                "protocol": profile.protocol,
                "non_stream_json": profile.non_stream_json,
                "stream_sse": profile.stream_sse
            });
            if profile.tool_calls {
                capability["tool_calls"] = serde_json::json!(true);
            }
            if profile.tool_choice {
                capability["tool_choice"] = serde_json::json!(true);
            }
            if profile.parallel_tool_calls {
                capability["parallel_tool_calls"] = serde_json::json!(true);
            }
            if profile.json_schema {
                capability["json_schema"] = serde_json::json!(true);
            }
            if profile.reasoning {
                capability["reasoning"] = serde_json::json!(true);
            }
            if profile.thinking {
                capability["thinking"] = serde_json::json!(true);
            }
            if profile.vision {
                capability["vision"] = serde_json::json!(true);
            }
            if profile.vision || profile.image_input {
                capability["image_input"] = serde_json::json!(true);
            }
            for (field, supported) in [
                ("image_output", profile.image_output),
                ("audio_input", profile.audio_input),
                ("audio_output", profile.audio_output),
                ("video_input", profile.video_input),
                ("video_output", profile.video_output),
                ("file_input", profile.file_input),
                ("file_output", profile.file_output),
            ] {
                if supported {
                    capability[field] = serde_json::json!(true);
                }
            }
            if profile.cache_control {
                capability["cache_control"] = serde_json::json!(true);
            }
            let hosted_tools = merged_hosted_tools(
                profile.hosted_tools.clone(),
                supplier_native_hosted_tools_for_protocol(
                    config,
                    &profile.protocol,
                    &subscription_provider,
                ),
            );
            if !hosted_tools.is_empty() {
                capability["hosted_tools"] = serde_json::json!(hosted_tools);
            }
            if profile.custom_tool
                || supplier_native_custom_tool_for_protocol(
                    config,
                    &profile.protocol,
                    &subscription_provider,
                )
            {
                capability["custom_tool"] = serde_json::json!(true);
            }
            capability
        })
        .collect()
}

fn merged_hosted_tools(first: Vec<String>, second: Vec<String>) -> Vec<String> {
    let mut merged = Vec::new();
    for tool in first.into_iter().chain(second) {
        let tool = tool.trim();
        if tool.is_empty() || merged.iter().any(|existing| existing == tool) {
            continue;
        }
        merged.push(tool.to_string());
    }
    merged
}

fn supplier_native_hosted_tools_for_protocol(
    config: &SupplierConfig,
    protocol: &str,
    subscription_provider: &str,
) -> Vec<String> {
    if protocol == "openai_responses" && matches!(subscription_provider, "openai" | "codex") {
        return [
            "code_interpreter",
            "file_search",
            "image_generation",
            "mcp",
            "web_search",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
    }
    if !subscription_provider.is_empty() {
        return Vec::new();
    }
    match protocol {
        "openai_responses" if is_native_openai_channel(config) => [
            "code_interpreter",
            "file_search",
            "image_generation",
            "mcp",
            "web_search",
        ]
        .into_iter()
        .map(str::to_string)
        .collect(),
        "gemini_native" if is_native_gemini_channel(config) => {
            ["code_execution", "file_search", "url_context", "web_search"]
                .into_iter()
                .map(str::to_string)
                .collect()
        }
        _ => Vec::new(),
    }
}

fn supplier_native_custom_tool_for_protocol(
    config: &SupplierConfig,
    protocol: &str,
    subscription_provider: &str,
) -> bool {
    if protocol != "openai_responses" {
        return false;
    }
    if !subscription_provider.is_empty() {
        return matches!(subscription_provider, "openai" | "codex");
    }
    subscription_provider.is_empty() && is_native_openai_channel(config)
}

fn is_native_openai_channel(config: &SupplierConfig) -> bool {
    config.source_driver == crate::source_driver::SourceDriverId::OpenAiApi
}

fn is_native_gemini_channel(config: &SupplierConfig) -> bool {
    config.source_driver == crate::source_driver::SourceDriverId::GeminiApi
}

fn typed_subscription_provider(config: &SupplierConfig) -> String {
    crate::channel_executor::execution_kind_for_source(config.source_driver)
        .ok()
        .and_then(crate::channel_executor::subscription_provider_for_execution_kind)
        .unwrap_or_default()
        .to_string()
}

fn source_driver_owns_provider_metadata(
    source_driver: crate::source_driver::SourceDriverId,
) -> bool {
    matches!(
        source_driver,
        crate::source_driver::SourceDriverId::OpenAiApi
            | crate::source_driver::SourceDriverId::AnthropicApi
            | crate::source_driver::SourceDriverId::GeminiApi
            | crate::source_driver::SourceDriverId::XaiApi
            | crate::source_driver::SourceDriverId::MistralApi
            | crate::source_driver::SourceDriverId::DeepseekApi
            | crate::source_driver::SourceDriverId::DashscopeApi
            | crate::source_driver::SourceDriverId::MoonshotApi
            | crate::source_driver::SourceDriverId::ZhipuApi
            | crate::source_driver::SourceDriverId::MinimaxApi
            | crate::source_driver::SourceDriverId::StepfunApi
            | crate::source_driver::SourceDriverId::AzureOpenAi
            | crate::source_driver::SourceDriverId::BedrockMantle
            | crate::source_driver::SourceDriverId::GroqApi
            | crate::source_driver::SourceDriverId::TogetherApi
            | crate::source_driver::SourceDriverId::FireworksApi
            | crate::source_driver::SourceDriverId::PerplexityApi
            | crate::source_driver::SourceDriverId::HuggingfaceApi
            | crate::source_driver::SourceDriverId::NvidiaApi
            | crate::source_driver::SourceDriverId::SiliconflowApi
            | crate::source_driver::SourceDriverId::VolcengineArkApi
            | crate::source_driver::SourceDriverId::BaiduQianfanApi
            | crate::source_driver::SourceDriverId::TencentHunyuanApi
            | crate::source_driver::SourceDriverId::OpencodeGo
            | crate::source_driver::SourceDriverId::OpencodeZen
            | crate::source_driver::SourceDriverId::KiloGateway
            | crate::source_driver::SourceDriverId::ClineApi
            | crate::source_driver::SourceDriverId::CopilotSubscription
            | crate::source_driver::SourceDriverId::AbacusRoutellm
            | crate::source_driver::SourceDriverId::PoeApi
            | crate::source_driver::SourceDriverId::OpenAiSubscription
            | crate::source_driver::SourceDriverId::ClaudeSubscription
            | crate::source_driver::SourceDriverId::GeminiSubscription
            | crate::source_driver::SourceDriverId::GrokSubscription
            | crate::source_driver::SourceDriverId::KiroSubscription
            | crate::source_driver::SourceDriverId::CursorSubscription
    )
}

#[cfg(test)]
mod surface_operation_evidence_tests {
    use super::*;

    #[test]
    fn openrouter_registers_video_creation_only_with_an_observed_video_model() {
        let mut channel = crate::channel_from_supplier("router".into(), &crate::default_supplier_config());
        channel.set_source_driver(crate::source_driver::SourceDriverId::Openrouter);
        channel.surface_bindings = crate::source_driver_surface_bindings(channel.source_driver(), "https://openrouter.ai/api/v1");
        for binding in &mut channel.surface_bindings {
            binding.verification.state = "verified".into();
        }
        let model = "google/veo-3.1";
        channel.models = vec![model.into()];
        for video in [false, true] {
            channel.capability_profiles = vec![ChannelCapabilityProfile {
                protocol: "openai_responses".into(),
                model_pattern: model.into(),
                capability_layer: "model_wire".into(),
                verification_state: "declared".into(),
                catalog_media_operations: crate::media_models::MediaOperations { video, speech: false },
                ..Default::default()
            }];
            let config = crate::supplier_from_channel(&channel);
            let payload = supplier_register_payload(&SupplierAgentConfig::single(config.clone()), &config);
            let ops = payload["supported_operations"].as_array().unwrap();
            assert_eq!(ops.iter().any(|op| op == crate::media_models::VIDEO), video);
            assert!(ops.iter().any(|op| op == "openai.videos_get"));
        }
    }

    #[test]
    fn openai_subscription_registers_images_without_claiming_video_operations() {
        let mut channel = crate::channel_from_supplier(
            "subscription-images".into(),
            &crate::default_supplier_config(),
        );
        channel.set_source_driver(crate::source_driver::SourceDriverId::OpenAiSubscription);
        channel.surface_bindings = crate::source_driver_surface_bindings(channel.source_driver(), "");
        crate::channel_surface::validate_channel_v2(&channel).unwrap();
        channel.models = vec!["gpt-image-2".into()];
        channel.capability_profiles.push(ChannelCapabilityProfile {
            protocol: "openai_responses".into(),
            model_pattern: "gpt-image-2".into(),
            capability_layer: "model_wire".into(),
            verification_state: "declared".into(),
            catalog_metadata: true,
            catalog_text_output: Some(false),
            image_output: true,
            ..Default::default()
        });
        let config = crate::supplier_from_channel(&channel);
        let operations = supplier_supported_operations(&config);
        assert!(
            operations
                .iter()
                .any(|op| op == "openai.images_generations")
        );
        assert!(operations.iter().any(|op| op == "openai.images_edits"));
        assert!(!operations.iter().any(|op| op.starts_with("openai.videos")));
        let protocols = supplier_native_protocols(&config);
        assert_eq!(protocols, ["openai_responses"]);
        let evidence = supplier_native_capability_evidence(&config, &protocols);
        assert!(evidence.iter().any(|e| e.feature == "image_output"
            && e.state == "supported"
            && e.model_pattern.as_deref() == Some("gpt-image-2")));
    }

    #[test]
    fn subscription_evidence_distinguishes_adapter_catalog_and_live_probes() {
        use crate::source_driver::{ALL_SOURCE_DRIVER_IDS, source_driver};
        for id in ALL_SOURCE_DRIVER_IDS {
            let driver = source_driver(id).unwrap();
            if driver.subscription_contract().is_none() { continue; }
            let mut channel = crate::channel_from_supplier("evidence".into(), &crate::default_supplier_config());
            channel.set_source_driver(id);
            let config = crate::supplier_from_channel(&channel);
            let mut profile = ChannelCapabilityProfile {
                capability_layer: "driver".into(), verification_state: "declared".into(),
                ..Default::default()
            };
            assert_eq!(supplier_capability_evidence_source(&config, &profile), "driver_contract", "{id:?}");
            profile.capability_layer = "model_wire".into();
            profile.catalog_metadata = true;
            assert_eq!(supplier_capability_evidence_source(&config, &profile), "provider_metadata", "{id:?}");
            profile.verification_state = "verified".into();
            assert_eq!(supplier_capability_evidence_source(&config, &profile), "live_probe", "{id:?}");
        }
    }

    #[test]
    fn subscription_conversion_metadata_does_not_claim_private_bridges_are_native() {
        use crate::source_driver::{ALL_SOURCE_DRIVER_IDS, SourceDriverId, source_driver};
        for id in ALL_SOURCE_DRIVER_IDS {
            let driver = source_driver(id).unwrap();
            if driver.subscription_contract().is_none() { continue; }
            let target = driver.preferred_protocol().unwrap().to_string();
            let protocols = vec![target.clone()];
            let bridge = matches!(id, SourceDriverId::KiroSubscription | SourceDriverId::CursorSubscription);
            let reachability = supplier_conversion_reachability(id, &protocols);
            assert_eq!(reachability.len(), 4, "{id:?}");
            for route in reachability {
                assert_eq!(route.state == "native", !bridge && route.source_protocol == target, "{id:?}");
            }
            let evidence = vec![SupplierCapabilityEvidence {
                feature: "tool_calls".into(), state: "supported".into(), protocol: target.clone(),
                capability_layer: "driver".into(), source: "driver_contract".into(),
                token_limit: None, model_pattern: None, observed_at_unix: 0,
                target_protocol: None, conversion_level: None, release_status: None,
            }];
            let effective = supplier_effective_capability_evidence(id, &evidence, &protocols);
            assert_eq!(effective.len(), 4, "{id:?}");
            for item in effective {
                assert_eq!(item.target_protocol.as_deref(), Some(target.as_str()));
                assert_eq!(item.conversion_level.as_deref(), Some(if bridge { "compatible" }
                    else if item.protocol == target { "native" } else { "lossless" }), "{id:?}");
            }
        }
    }

    #[test]
    fn account_gateways_register_catalog_claims_as_metadata_not_live_probe() {
        for driver in [crate::source_driver::SourceDriverId::CopilotSubscription,
            crate::source_driver::SourceDriverId::AbacusRoutellm,
            crate::source_driver::SourceDriverId::PoeApi] {
            let channel = crate::coding_gateway::tests::channel(driver, "https://example.test/v1");
            let config = crate::supplier_from_channel(&channel);
            let profile = ChannelCapabilityProfile { verification_state:"declared".into(), catalog_metadata:true, ..Default::default() };
            assert_eq!(supplier_capability_evidence_source(&config, &profile), "provider_metadata");
            assert_ne!(supplier_provider_kind(&config), "custom");
        }
    }

    #[test]
    fn coding_gateways_register_model_scoped_dialects_and_conversion_evidence() {
        use crate::source_driver::SourceDriverId;
        for driver in [SourceDriverId::OpencodeGo, SourceDriverId::OpencodeZen] {
            let mut channel = crate::coding_gateway::tests::channel(driver, "https://opencode.ai/zen/v1");
            channel.models = vec!["gpt-5.6-luna".into(), "qwen3.8-max".into(), "kimi-k3".into()];
            if driver == SourceDriverId::OpencodeZen {
                channel.models.push("gemini-3.8-flash".into());
            }
            let config = crate::supplier_from_channel(&channel);
            let operations = supplier_supported_operations(&config);
            for operation in ["gemini.generate_content", "gemini.stream_generate_content"] {
                assert!(operations.iter().any(|item| item == operation));
            }
            assert!(!operations.iter().any(|item| item == "gemini.live_websocket" || item == "gemini.files_create"));
            let protocols = supplier_native_protocols(&config);
            let evidence = supplier_native_capability_evidence(&config, &protocols);
            let effective = supplier_effective_capability_evidence(config.source_driver, &evidence, &protocols);
            for model in &channel.models {
                let native = crate::coding_gateway::model_protocol(driver, model).unwrap();
                for protocol in &protocols {
                    let mode = evidence.iter().find(|item| {
                        item.model_pattern.as_ref() == Some(model)
                            && item.protocol == *protocol && item.feature == "non_stream_json"
                    }).unwrap();
                    assert_eq!(mode.state, if protocol == native.as_str() { "supported" } else { "unsupported" });
                }
                assert!(effective.iter().any(|item| {
                    item.model_pattern.as_ref() == Some(model) && item.protocol == "openai_responses"
                        && item.target_protocol.as_deref() == Some(native.as_str())
                        && item.feature == "non_stream_json" && item.state == "supported"
                }));
            }
            assert!(!evidence.iter().any(|item| item.model_pattern.is_none()));
        }
    }

    #[test]
    fn multisurface_channels_register_native_gemini_images_only_for_confirmed_endpoints() {
        use crate::coding_gateway::ConsoleImageApi;
        let mut config = crate::default_config().supplier;
        config.source_driver = crate::source_driver::SourceDriverId::OpencodeConsole;
        config.models = vec!["gemini-image".into(), "other-image".into()];
        config.capability_profiles = [
            ("gemini-image", ConsoleImageApi::Gemini),
            ("other-image", ConsoleImageApi::Openai),
        ]
        .into_iter()
        .map(|(id, api)| ChannelCapabilityProfile {
            model_pattern: id.into(),
            protocol: "gemini_native".into(),
            capability_layer: "model_wire".into(),
            catalog_metadata: true,
            catalog_protocol_supported: Some(true),
            verification_state: "declared".into(),
            image_input: true,
            image_output: true,
            opencode_image_api: Some(api),
            ..Default::default()
        })
        .collect();
        let evidence = supplier_native_capability_evidence(&config, &["gemini_native".into()]);
        let declared: Vec<_> = evidence
            .iter()
            .filter(|e| e.feature == "operation:gemini.generate_content.image")
            .map(|e| {
                (
                    e.model_pattern.as_deref(),
                    e.source.as_str(),
                    e.state.as_str(),
                )
            })
            .collect();
        assert_eq!(
            declared,
            [(Some("gemini-image"), "provider_metadata", "supported")]
        );

        config.source_driver = crate::source_driver::SourceDriverId::CustomEndpoint;
        for profile in &mut config.capability_profiles {
            profile.opencode_image_api = None;
        }
        config.capability_profiles[1].catalog_protocol_supported = None;
        let evidence = supplier_native_capability_evidence(&config, &["gemini_native".into()]);
        let declared: Vec<_> = evidence
            .iter()
            .filter(|e| e.feature == "operation:gemini.generate_content.image")
            .map(|e| (e.model_pattern.as_deref(), e.source.as_str()))
            .collect();
        assert_eq!(declared, [(Some("gemini-image"), "user_declaration")]);
    }

    #[test]
    fn openrouter_music_registration_uses_the_original_catalog_identity() {
        let mut config = crate::default_config().supplier;
        config.source_driver = crate::source_driver::SourceDriverId::Openrouter;
        config.models = vec!["lyria-3-clip-preview".into(), "audio-chat".into()];
        config.capability_profiles = config
            .models
            .iter()
            .zip(["google/lyria-3-clip-preview", "other/lyria-3-clip-preview"])
            .map(|(id, wire)| ChannelCapabilityProfile {
                model_pattern: id.clone(),
                protocol: "openai_chat".into(),
                capability_layer: "model_wire".into(),
                catalog_metadata: true,
                catalog_source_model: Some(wire.into()),
                catalog_protocol_supported: Some(true),
                verification_state: "declared".into(),
                audio_output: true,
                ..Default::default()
            })
            .collect();
        let evidence = supplier_native_capability_evidence(&config, &["openai_chat".into()]);
        let music: Vec<_> = evidence
            .iter()
            .filter(|e| e.feature == "operation:openai.chat_completions.music")
            .map(|e| e.model_pattern.as_deref())
            .collect();
        assert_eq!(music, [Some("lyria-3-clip-preview")]);
    }

    #[test]
    fn numeric_catalog_limits_are_exact_scoped_and_survive_registration_json() {
        let mut channel = crate::default_config().channels.remove(0);
        channel.capability_profiles = vec![ChannelCapabilityProfile {
            protocol: "openai_responses".into(),
            model_pattern: "Vendor/model".into(),
            catalog_metadata: true,
            context_tokens: Some(1000000),
            output_tokens: Some(64000),
            max_context_tokens: Some(1050000),
            input_tokens: Some(922000),
            verification_state: "declared".into(),
            verified_at_unix: 42,
            ..Default::default()
        }];
        let evidence = supplier_native_capability_evidence(&crate::supplier_from_channel(&channel), &["openai_responses".into()]);
        let limit = evidence.iter().find(|e| e.feature == "context_tokens").unwrap();
        let json = serde_json::to_value(limit).unwrap();
        assert_eq!(json["token_limit"], 1000000);
        assert_eq!(json["model_pattern"], "Vendor/model");
        assert_eq!(json["source"], "provider_metadata");
        for (feature, expected) in [("max_context_tokens", 1050000), ("input_tokens", 922000)] {
            let item = evidence.iter().find(|e| e.feature == feature).unwrap();
            assert_eq!(serde_json::to_value(item).unwrap()["token_limit"], expected);
        }
        channel.capability_profiles[0].release_status = "suspended".into();
        assert!(!supplier_native_capability_evidence(&crate::supplier_from_channel(&channel), &["openai_responses".into()]).iter().any(|e| e.token_limit.is_some()));
    }

    #[test]
    fn responses_extension_probes_limit_operations_and_scope_custom_tools() {
        let mut channel = crate::channel_from_supplier("router".into(), &crate::default_supplier_config());
        channel.set_source_driver(crate::source_driver::SourceDriverId::Openrouter);
        channel.surface_bindings = crate::source_driver_surface_bindings(channel.source_driver(), "https://openrouter.ai/api/v1");
        channel.models = vec!["gpt-5.6-luna".into(), "glm-5.3".into()];
        channel.capability_profiles = vec![ChannelCapabilityProfile {
            protocol: "openai_responses".into(), model_pattern:"gpt-5.6-luna".into(), custom_tool:true,
            verification_state:"verified".into(), ..Default::default()
        }];
        channel.detection_checks = vec![
            ChannelDetectionCheck { name:"responses_operation".into(), capability:"openai.responses_compact".into(), status:"unsupported".into(), ..Default::default() },
            ChannelDetectionCheck { name:"responses_operation".into(), capability:"openai.responses_websocket".into(), status:"verified".into(), ..Default::default() },
        ];
        let config = crate::supplier_from_channel(&channel);
        let operations = supplier_supported_operations(&config);
        assert!(!operations.contains(&"openai.responses_compact".into()));
        assert!(!operations.iter().any(|op| op.starts_with("openai.images_")));
        assert!(!operations.contains(&"openai.videos_create".into()));
        assert!(operations.contains(&"openai.videos_get".into()));
        assert!(operations.contains(&"openai.embeddings".into()));
        assert!(operations.contains(&"openai.responses_input_tokens".into()));
        assert!(operations.contains(&"openai.responses_websocket".into()));
        let evidence = supplier_native_capability_evidence(&config, &["openai_responses".into()]);
        let custom: Vec<_> = evidence.iter().filter(|e| e.feature == "custom_tool" && e.state == "supported").collect();
        assert_eq!(custom.len(), 1);
        assert_eq!(custom[0].model_pattern.as_deref(), Some("gpt-5.6-luna"));
    }

    #[test]
    fn supplier_accepts_responses_websocket_with_or_without_native_upstream_support() {
        let mut channel = crate::channel_from_supplier("openai-api".into(), &crate::default_supplier_config());
        channel.set_source_driver(crate::source_driver::SourceDriverId::OpenAiApi);
        channel.surface_bindings = crate::source_driver_surface_bindings(
            crate::source_driver::SourceDriverId::OpenAiApi,
            "https://api.openai.com/v1",
        );
        channel.models = vec!["gpt-5.6-luna".into()];
        let operations = supplier_supported_operations(&crate::supplier_from_channel(&channel));
        assert!(operations.contains(&"openai.responses_websocket".into()));
        assert_eq!(crate::detection::responses_features::operation_support(
            &channel.detection_checks, "openai.responses_websocket"), None);

        channel.detection_checks.push(ChannelDetectionCheck {
            name: "responses_operation".into(),
            capability: "openai.responses_websocket".into(),
            status: "verified".into(),
            ..Default::default()
        });
        let operations = supplier_supported_operations(&crate::supplier_from_channel(&channel));
        assert!(operations.contains(&"openai.responses_websocket".into()));
    }

    #[test]
    fn surface_family_checks_are_advisory_capability_evidence() {
        let mut config = crate::default_supplier_config();
        config.detection_checks = vec![
            ChannelDetectionCheck {
                name: "surface_operation_family".to_string(),
                status: "verified".to_string(),
                checked_at_unix: 42,
                protocol: "openai_responses".to_string(),
                capability: "openai.files_uploads".to_string(),
                message: "HTTP 200".to_string(),
            },
            ChannelDetectionCheck {
                name: "surface_operation_family".to_string(),
                status: "unsupported".to_string(),
                checked_at_unix: 43,
                protocol: "openai_responses".to_string(),
                capability: "openai.vector_stores".to_string(),
                message: "HTTP 404".to_string(),
            },
        ];
        let evidence = supplier_surface_operation_evidence(
            &config,
            &["openai_responses".to_string()],
        );
        assert_eq!(evidence.len(), 2);
        assert!(evidence.iter().any(|item| {
            item.feature == "surface_family:openai.files_uploads"
                && item.state == "supported"
                && item.source == "live_probe"
        }));
        assert!(evidence.iter().any(|item| {
            item.feature == "surface_family:openai.vector_stores"
                && item.state == "unsupported"
        }));
    }
}
