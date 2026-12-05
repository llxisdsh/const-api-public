use super::*;
use serde_json::json;
use std::sync::{Arc, Mutex};
use warp::Filter;

fn channel_for(driver: crate::source_driver::SourceDriverId, base: &str) -> ChannelConfig {
    let mut channel = channel_from_supplier("refresh-check".into(), &default_supplier_config());
    channel.set_source_driver(driver);
    channel.surface_bindings = crate::source_driver_surface_bindings(driver, base);
    channel.models = vec!["a-first-model".into(), "selected-model".into()];
    channel.upstream_model = "selected-model".into();
    channel.public_model = "selected-model".into();
    channel
}

#[tokio::test]
async fn refreshed_directory_recommends_an_offered_test_model_without_inference() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let captured = calls.clone();
    let routes = warp::method().map(move |method: warp::http::Method| {
        captured.lock().unwrap().push(method);
        warp::reply::json(&json!({"data":[
            {"id":"gemini-4-carbon"}, {"id":"gemini-4-neon"}, {"id":"gemini-4-hydrogen"}
        ]}))
    });
    let (addr, server) = crate::bind_ephemeral!(routes, ([127, 0, 0, 1], 0));
    let task = tokio::spawn(server);
    let mut channel = channel_for(
        crate::source_driver::SourceDriverId::CustomEndpoint,
        &format!("http://{addr}"),
    );
    channel.v2.use_system_proxy = false;
    let result = refresh_channel(channel.clone()).await.unwrap();
    task.abort();
    assert_eq!(
        result.suggested_test_model.as_deref(),
        Some("gemini-4-hydrogen")
    );
    let calls = calls.lock().unwrap();
    assert!(!calls.is_empty() && calls.iter().all(|method| method == "GET"));
    crate::supplier::merge_channel_detection_result(&mut channel, &result);
    assert_eq!(channel.upstream_model, "gemini-4-hydrogen");
    channel.public_model = "gemini-4-carbon".into();
    channel.upstream_model = channel.public_model.clone();
    crate::supplier::merge_channel_detection_result(&mut channel, &result);
    assert_eq!(
        pick_primary_model(&channel.models, &channel),
        "gemini-4-carbon"
    );
}

#[tokio::test]
async fn full_check_of_a_media_only_catalog_never_posts_a_text_probe() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let captured = calls.clone();
    let routes = warp::method().and(warp::path::full()).map(
        move |method: warp::http::Method, path: warp::path::FullPath| {
            captured
                .lock()
                .unwrap()
                .push((method, path.as_str().to_owned()));
            warp::reply::json(&json!({"data":[
                {"id":"gpt-image-2"},
                {"id":"fixture-video","architecture":{"output_modalities":["video"]}},
                {"id":"fixture-voice","output_modalities":["audio"]}
            ]}))
        },
    );
    let (addr, server) = crate::bind_ephemeral!(routes, ([127, 0, 0, 1], 0));
    let server = tokio::spawn(server);
    let mut channel = channel_for(
        crate::source_driver::SourceDriverId::OpenAiApi,
        &format!("http://{addr}"),
    );
    channel.id = "media-only-full-check".into();
    channel.v2.use_system_proxy = false;
    for surface in &mut channel.surface_bindings {
        surface.verification = Default::default();
        for binding in &mut surface.protocols {
            binding.verification = Default::default();
        }
    }
    let result = detect_channel(channel).await;
    server.abort();
    let calls = calls.lock().unwrap();
    assert!(
        calls
            .iter()
            .all(|(method, _)| method == warp::http::Method::GET),
        "{calls:?}"
    );
    assert_eq!(
        calls.len(),
        1,
        "protocols must share the fresh model directory"
    );
    let result = result.unwrap();
    assert_eq!(result.models.len(), 3);
    for id in ["gpt-image-2", "fixture-video", "fixture-voice"] {
        assert!(result.models.iter().any(|model| model == id));
    }
    assert!(!result.surface_results.is_empty());
    assert!(
        result
            .surface_results
            .iter()
            .all(|surface| surface.surface_verification.state == "verified"
                && surface.protocol_verification.state != "verified")
    );
    assert!(
        result
            .detection_evidence
            .iter()
            .any(|check| check.name == "surface_operation_family"
                && check.status == "driver_contract")
    );
}

#[tokio::test]
async fn optional_catalog_failure_keeps_old_models_and_evidence_without_generation() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = requests.clone();
    let routes = warp::method().and(warp::path::full()).map(
        move |method: warp::http::Method, path: warp::path::FullPath| {
            captured.lock().unwrap().push(method.to_string());
            let failure = path.as_str().starts_with("/missing/");
            warp::reply::with_status(
                warp::reply::json(&json!({"data":[{"id":"new-model"}]})),
                if failure {
                    warp::http::StatusCode::NOT_FOUND
                } else {
                    warp::http::StatusCode::OK
                },
            )
        },
    );
    let (addr, server) = crate::bind_ephemeral!(routes, ([127, 0, 0, 1], 0));
    let task = tokio::spawn(server);
    let mut channel = channel_for(
        crate::source_driver::SourceDriverId::CustomEndpoint,
        &format!("http://{addr}"),
    );
    let mut secondary = channel.surface_bindings[0].clone();
    secondary.surface = crate::surface::ApiSurface::Anthropic;
    secondary.base_url = format!("http://{addr}/missing");
    secondary.protocols[0].protocol = "anthropic_messages".into();
    channel.surface_bindings.push(secondary);
    let evidence = ChannelCapabilityProfile {
        protocol: "anthropic_messages".into(),
        model_pattern: "selected-model".into(),
        catalog_metadata: true,
        context_tokens: Some(64000),
        ..Default::default()
    };
    channel.capability_profiles.push(evidence.clone());
    let result = refresh_channel(channel).await.unwrap();
    task.abort();
    assert!(result.models.iter().any(|m| m == "new-model"));
    assert!(result.models.iter().any(|m| m == "selected-model"));
    assert!(result.model_capability_evidence.contains(&evidence));
    assert_eq!(result.warnings.len(), 1);
    assert!(result.warnings[0].contains("previous models retained"));
    assert!(
        requests
            .lock()
            .unwrap()
            .iter()
            .all(|method| method == "GET")
    );
}

#[test]
fn check_projections_preserve_the_same_default_used_by_the_text_test() {
    for driver in crate::source_driver::ALL_SOURCE_DRIVER_IDS {
        let channel = channel_for(driver, "http://127.0.0.1:9");
        let expected = pick_primary_model(&channel.models, &channel);
        let contexts = surface_probe_contexts(channel, SurfaceProbeMode::Creation).unwrap();
        for context in contexts {
            let projection = probe_channel_from_context(&context).unwrap();
            assert_eq!(
                pick_primary_model(&projection.models, &projection),
                expected,
                "{driver:?}"
            );
        }
    }
}

#[tokio::test]
async fn information_refresh_for_direct_http_drivers_never_requests_generation() {
    use crate::source_driver::{ALL_SOURCE_DRIVER_IDS, ExecutionKind, SourceDriverId};
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = requests.clone();
    let routes = warp::method().and(warp::path::full()).map(move |method: warp::http::Method, path: warp::path::FullPath| {
        captured.lock().unwrap().push((method.to_string(), path.as_str().to_string()));
        warp::reply::json(&json!({
            "data":[{"id":"selected-model","context_length":64000,"supported_parameters":["tools"]}],
            "models":[{"name":"models/selected-model","inputTokenLimit":64000}]
        }))
    });
    let (addr, server) = crate::bind_ephemeral!(routes, ([127, 0, 0, 1], 0));
    let task = tokio::spawn(server);
    for driver in ALL_SOURCE_DRIVER_IDS {
        if crate::source_driver::source_driver(driver)
            .unwrap()
            .execution_kind()
            != ExecutionKind::HttpSurface
        {
            continue;
        }
        // Copilot's token exchange and Poe's official-bot catalog have dedicated
        // GET-only refresh tests; neither accepts this generic API-key fixture.
        if matches!(
            driver,
            SourceDriverId::CopilotSubscription | SourceDriverId::PoeApi
        ) {
            continue;
        }
        // Managed HTTP subscriptions cannot consume the generic API-key
        // fixture. Dedicated OpenCode/OpenDesign tests cover their credentials
        // and read-only catalogs.
        if matches!(
            driver,
            SourceDriverId::OpencodeConsole | SourceDriverId::OpenDesignSubscription
        ) {
            continue;
        }
        for verified in [false, true] {
            requests.lock().unwrap().clear();
            let mut channel = channel_for(driver, &format!("http://{addr}"));
            if verified {
                for surface in &mut channel.surface_bindings {
                    surface.verification = SurfaceVerification {
                        state: "verified".into(),
                        checked_at_unix: 42,
                        summary: "original check".into(),
                    };
                    for protocol in &mut surface.protocols {
                        protocol.verification = ProtocolVerification {
                            state: "verified".into(),
                            checked_at_unix: 43,
                            summary: "original execution check".into(),
                        };
                    }
                }
            }
            let protocol = channel.v2.default_target.protocol.as_str().to_string();
            let live = ChannelCapabilityProfile {
                protocol: protocol.clone(),
                model_pattern: "selected-model".into(),
                custom_tool: true,
                verification_state: "verified".into(),
                verified_at_unix: 41,
                ..Default::default()
            };
            channel.capability_profiles = vec![
                live.clone(),
                ChannelCapabilityProfile {
                    protocol: protocol.clone(),
                    model_pattern: "selected-model".into(),
                    catalog_metadata: true,
                    context_tokens: Some(128000),
                    verification_state: "declared".into(),
                    ..Default::default()
                },
            ];
            channel.detection_checks = vec![ChannelDetectionCheck {
                name: "responses_operation".into(),
                status: "unsupported".into(),
                protocol: protocol.clone(),
                capability: "openai.responses_compact".into(),
                checked_at_unix: 40,
                message: "checked earlier".into(),
            }];
            let result = refresh_channel(channel.clone())
                .await
                .unwrap_or_else(|err| panic!("{driver:?}: {err:#}"));
            assert_eq!(result.models, ["selected-model"], "{driver:?}");
            assert!(
                result
                    .model_capability_evidence
                    .iter()
                    .any(|e| e.model_pattern == live.model_pattern
                        && e.custom_tool
                        && e.verified_at_unix == 41),
                "{driver:?}"
            );
            assert_eq!(result.detection_evidence.len(), 1, "{driver:?}");
            assert!(
                result
                    .model_capability_evidence
                    .iter()
                    .all(|e| !e.catalog_metadata || e.context_tokens != Some(128000)),
                "{driver:?}"
            );
            for surface in &result.surface_results {
                let saved = channel
                    .surface_bindings
                    .iter()
                    .find(|s| s.surface == surface.surface)
                    .unwrap();
                assert_eq!(
                    surface.surface_verification.checked_at_unix,
                    saved.verification.checked_at_unix
                );
                let saved_protocol = saved
                    .protocols
                    .iter()
                    .find(|p| p.protocol == surface.protocol.as_str())
                    .unwrap();
                assert_eq!(
                    surface.protocol_verification.state,
                    saved_protocol.verification.state
                );
                assert_eq!(
                    surface.protocol_verification.checked_at_unix,
                    saved_protocol.verification.checked_at_unix
                );
            }
            let requests = requests.lock().unwrap();
            assert!(!requests.is_empty(), "{driver:?}");
            assert!(
                requests.iter().all(|(method, path)| method == "GET"
                    && (path.ends_with("/models")
                        || path.ends_with("/models/user")
                        || path == "/api/tags")),
                "{driver:?}: {requests:?}"
            );
            if driver == SourceDriverId::Openrouter {
                assert_eq!(
                    requests.len(),
                    1,
                    "OpenRouter surfaces must share one account catalog fetch"
                );
                assert!(requests[0].1.ends_with("/models/user"));
            }
        }
    }
    task.abort();
}

#[tokio::test]
async fn information_refresh_errors_do_not_fall_back_to_generation_or_clear_saved_data() {
    for status in [401, 429, 503] {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let routes = warp::method().map(move |method: warp::http::Method| {
            captured.lock().unwrap().push(method.to_string());
            warp::reply::with_status(
                warp::reply::json(&json!({"error":{"message":"unavailable"}})),
                warp::http::StatusCode::from_u16(status).unwrap(),
            )
        });
        let (addr, server) = crate::bind_ephemeral!(routes, ([127, 0, 0, 1], 0));
        let task = tokio::spawn(server);
        let channel = channel_for(
            crate::source_driver::SourceDriverId::Openrouter,
            &format!("http://{addr}"),
        );
        assert!(refresh_channel(channel.clone()).await.is_err());
        assert_eq!(channel.models.len(), 2);
        assert_eq!(requests.lock().unwrap().as_slice(), ["GET"]);
        task.abort();
    }
}

#[tokio::test]
async fn information_refresh_accepts_an_authoritative_empty_openrouter_account_catalog() {
    let routes = warp::get()
        .and(warp::path!("v1" / "models" / "user"))
        .map(|| warp::reply::json(&json!({"data":[]})));
    let (addr, server) = crate::bind_ephemeral!(routes, ([127, 0, 0, 1], 0));
    let task = tokio::spawn(server);
    let channel = channel_for(
        crate::source_driver::SourceDriverId::Openrouter,
        &format!("http://{addr}"),
    );
    let result = refresh_channel(channel).await.unwrap();
    assert!(result.models.is_empty());
    task.abort();
}

#[test]
fn missing_rotation_is_expired() {
    let missing_refresh = crate::detection::valid_opencode_refresh_credentials(serde_json::json!({
        "access_token": "access-a",
        "org_id": "org-a"
    }));
    let error = missing_refresh.expect_err("missing rotated token must fail");
    let wire = crate::subscription_oauth_error::oauth_wire_error_from_anyhow(&error).unwrap();
    assert_eq!(wire.status, 401);
    assert_eq!(wire.error_type, "subscription_credential_expired");
    assert!(!wire.message.contains("access-a"));

    let expired = crate::subscription_oauth_error::SubscriptionOAuthError::from_response(
        "opencode",
        400,
        &serde_json::json!({"error": "invalid_grant"}),
    );
    assert_eq!(expired.wire_error().status, 401);

    let (access, token) = crate::detection::valid_opencode_refresh_credentials(serde_json::json!({
        "access_token": "access-b",
        "refresh_token": "refresh-b",
        "expires_in": 3600
    }))
    .unwrap();
    assert_eq!(access, "access-b");
    assert_eq!(token["refresh_token"], "refresh-b");
    assert_eq!(token["expires_in"], 3600);
}

#[test]
fn import_keeps_console_identity() {
    let temp = tempfile::tempdir().unwrap();
    let channel = crate::detection::prepare_subscription_token_and_import_in_dir(
        "opencode",
        serde_json::json!({
            "type": "opencode",
            "provider": "opencode",
            "access_token": "access-a",
            "refresh_token": "refresh-a",
            "expires_in": 3600,
            "org_id": "org-a"
        }),
        temp.path(),
    )
    .unwrap();
    assert_eq!(
        channel.source_driver(),
        crate::source_driver::SourceDriverId::OpencodeConsole
    );
    assert_eq!(channel.subscription.platform, "opencode");
    let token = crate::detection::read_subscription_credential(std::path::Path::new(
        &channel.subscription.credential_ref,
    ))
    .unwrap();
    assert_eq!(token["type"], "opencode");
    assert_eq!(token["org_id"], "org-a");
    assert!(token["expired"].as_i64().unwrap() > crate::now_unix());
}
