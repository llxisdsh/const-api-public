    #[test]
    fn input_price_limit_does_not_mask_local_errors() {
        let market_price = || {
            let mut response = error_response(StatusCode::UNPROCESSABLE_ENTITY, "over limit");
            response.headers_mut().insert(PLATFORM_ERROR_CODE_HEADER, "input_price_limit_exceeded".parse().unwrap());
            response
        };
        let local = ModelSupplyScope::Local(LocalPriorityBand::All);
        let mut failures = ModelRouteFailures::default();
        failures.remember_response(ModelSupplyScope::Platform, market_price());
        failures.remember_error(local, anyhow!("local transport failed"));
        assert_eq!(failures.finish().unwrap_err().to_string(), "local transport failed");

        let mut failures = ModelRouteFailures::default();
        failures.remember_response(local, error_response(StatusCode::BAD_REQUEST, "invalid arguments"));
        failures.remember_response(ModelSupplyScope::Platform, market_price());
        assert_eq!(failures.finish().unwrap().status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn later_route_miss_preserves_the_actionable_context_error() {
        let mut failures = ModelRouteFailures::default();
        let mut context = error_response(StatusCode::BAD_REQUEST, "context limit");
        context.headers_mut().insert("x-const-error-code", "context_length_exceeded".parse().unwrap());
        failures.remember_response(ModelSupplyScope::Platform, context);
        failures.remember_response(ModelSupplyScope::Platform, error_response(StatusCode::SERVICE_UNAVAILABLE, "no alternative"));
        assert_eq!(failures.finish().unwrap().status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn desktop_mapping_uses_only_its_authenticated_ingress_for_messages_and_counts() {
        use crate::tool_model_mapping::{self as mapping, ModelMap};
        use std::io::Write;
        use warp::Filter;
        let captured = Arc::new(StdMutex::new(Vec::new()));
        let received = captured.clone();
        let upstream = warp::post().and(warp::path::full()).and(warp::header::headers_cloned())
            .and(warp::body::json()).map(move |path: warp::path::FullPath, headers: warp::http::HeaderMap, body: serde_json::Value| {
                assert!(!headers.contains_key(mapping::HEADER));
                received.lock().unwrap().push((path.as_str().to_string(), body["model"].clone()));
                warp::reply::json(&serde_json::json!({"id":"fixture","model":body["model"],"input_tokens":2,
                    "type":"message","role":"assistant","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn",
                    "usage":{"input_tokens":2,"output_tokens":1},
                    "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}))
            });
        let directory = warp::get().and(warp::path!("v1" / "models")).and(warp::header::headers_cloned())
            .map(|headers: warp::http::HeaderMap| {
                assert!(!headers.contains_key(mapping::HEADER));
                warp::reply::json(&serde_json::json!({"data":[{"id":"gemini-4-neon"},{"id":"claude-sonnet-5-5"},{"id":"claude-opus-5-5"}]}))
            });
        let (address, server) = crate::bind_ephemeral!(upstream.or(directory), ([127,0,0,1],0));
        let task = tokio::spawn(server);
        let mapping = mapping::encode(&ModelMap::from([
            ("sonnet".into(),"gemini-4-neon".into()),("haiku".into(),"missing-model".into())])).unwrap();
        for local in [true, false] {
            let mut cfg = default_config();
            cfg.api_key = "test-owner".into();
            cfg.allow_model_substitution = false;
            cfg.protect_outgoing_secrets = false;
            cfg.channels.clear();
            cfg.endpoints.clear();
            if local {
                cfg.channels.push(local_model_channel(&["gemini-4-neon","claude-sonnet-5-5","claude-opus-5-5"], &format!("http://{address}/v1")));
            } else {
                cfg.account_device_api_key = "test-platform".into();
                cfg.endpoints.push(Endpoint { server_id:String::new(), name:"platform".into(), base_url:format!("http://{address}"),
                    supplier_ws_url:String::new(),supplier_quic_url:String::new(),enabled:true });
            }
            let shared = Arc::new(ProxyShared::from_config(normalize_config(cfg), Client::new()));
            let proxy = warp::method().and(warp::path::full()).and(optional_raw_query()).and(warp::header::headers_cloned())
                .and(warp::body::bytes()).and(with_shared(shared)).and_then(proxy_request);
            let send = |path, key| warp::test::request().method("POST").path(path).header("x-api-key",key)
                .header("content-type","application/json").header(crate::tool_model_mapping::HEADER,&mapping);
            let body = serde_json::json!({"model":"claude-sonnet-5-5","max_tokens":10,"messages":[{"role":"user","content":"hello"}]});
            let path = "/tools/claude-desktop/anthropic/v1/messages";
            assert_eq!(send(path,"wrong").json(&body).reply(&proxy).await.status(), 401);
            let query = |path: &str| warp::test::request().path(path).header("x-api-key","test-owner")
                .header(crate::tool_model_mapping::HEADER, &mapping);
            let dir = "/tools/claude-desktop/anthropic/v1/models";
            let first = query(&format!("{dir}?limit=1")).reply(&proxy).await;
            assert_eq!(first.status(), 200);
            let page: serde_json::Value = serde_json::from_slice(first.body()).unwrap();
            assert_eq!(page["has_more"], true, "{page}");
            let next = query(&format!("{dir}?after_id={}", page["last_id"].as_str().unwrap())).reply(&proxy).await;
            let next: serde_json::Value = serde_json::from_slice(next.body()).unwrap();
            assert_eq!(next["has_more"], false);
            assert!(next["data"].as_array().unwrap().len() > 1);
            assert_ne!(next["first_id"], page["first_id"]);
            let detail = query(&format!("{dir}/const-claude-sonnet")).reply(&proxy).await;
            let detail: serde_json::Value = serde_json::from_slice(detail.body()).unwrap();
            assert_eq!(detail["display_name"], "sonnet → gemini-4-neon");
            let tier = query(&format!("{dir}/claude-sonnet-5-5")).reply(&proxy).await;
            assert_eq!(serde_json::from_slice::<serde_json::Value>(tier.body()).unwrap(), detail);
            assert_eq!(query(&format!("{dir}/const-claude-haiku")).reply(&proxy).await.status(), 404);
            for id in ["CLAUDE-OPUS-5-5%5B1m%5D", "CONST-CLAUDE-SONNET%5B1M%5D"] {
                assert_eq!(query(&format!("{dir}/{id}")).reply(&proxy).await.status(), 200, "{id}");
            }
            for id in ["%FF", "%ZZ"] {
                assert_eq!(query(&format!("{dir}/{id}")).reply(&proxy).await.status(), 400);
            }
            let count = captured.lock().unwrap().len();
            let stale = serde_json::json!({"model":"const-claude-sonnet[1m]","messages":[]});
            for path in ["/anthropic/v1/messages", "/anthropic/v1/messages/count_tokens"] {
                assert_eq!(send(path, "test-owner").json(&stale).reply(&proxy).await.status(), 400);
            }
            assert_eq!(captured.lock().unwrap().len(), count);
            let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            gzip.write_all(body.to_string().as_bytes()).unwrap();
            let answer = send(path,"test-owner").header("content-encoding","gzip").body(gzip.finish().unwrap()).reply(&proxy).await;
            assert_eq!(answer.status(),200,"local={local}: {}",String::from_utf8_lossy(answer.body()));
            assert_eq!(captured.lock().unwrap().last().unwrap().1,"gemini-4-neon");
            assert_eq!(send("/anthropic/v1/messages","test-owner").json(&body).reply(&proxy).await.status(),200);
            assert_eq!(captured.lock().unwrap().last().unwrap().1,"claude-sonnet-5-5");
            if !local {
                assert_eq!(send("/tools/claude-desktop/anthropic/v1/messages/count_tokens","test-owner").json(&body).reply(&proxy).await.status(),200);
                let calls = captured.lock().unwrap();
                let (path, id) = calls.last().unwrap();
                assert!(path.ends_with("/messages/count_tokens"));
                assert_eq!(id,"gemini-4-neon");
            }
        }
        task.abort();
    }

    #[tokio::test]
    async fn consumer_http_protects_the_same_text_before_local_or_platform_routing() {
        use warp::Filter;
        use crate::outgoing_secrets::SYNTHETIC_KEY as CANARY;
        let mut received = Vec::new();
        for local in [true, false] {
            let seen = Arc::new(StdMutex::new(Vec::<String>::new()));
            let captured = seen.clone();
            let upstream = warp::post().and(warp::path::full()).and(warp::body::json())
                .map(move |path: warp::path::FullPath, value: serde_json::Value| {
                    assert_eq!(path.as_str(), "/v1/chat/completions");
                    captured.lock().unwrap().push(value["messages"][0]["content"].as_str().unwrap().into());
                    warp::reply::json(&serde_json::json!({"id":"fixture","object":"chat.completion","model":"model-a",
                        "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
                        "usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4}}))
                });
            let (addr, server) = crate::bind_ephemeral!(upstream, ([127,0,0,1], 0));
            let provider = tokio::spawn(server);
            let mut config = default_config();
            config.protect_outgoing_secrets = true;
            config.prefer_local_supply = local;
            config.api_key = "canary-consumer".into();
            config.channels = if local { vec![local_model_channel(&["model-a"], &format!("http://{addr}/v1"))] } else { vec![] };
            config.endpoints.clear();
            if !local {
                config.account_device_api_key = "platform-transport-fixture".into();
                config.endpoints.push(Endpoint { server_id:String::new(),name:"platform".into(),base_url:format!("http://{addr}"),
                    supplier_ws_url:String::new(),supplier_quic_url:String::new(),enabled:true });
            }
            let shared = Arc::new(ProxyShared::from_config(normalize_config(config), Client::new()));
            let proxy = warp::method().and(warp::path::full()).and(optional_raw_query()).and(warp::header::headers_cloned())
                .and(warp::body::bytes()).and(with_shared(shared)).and_then(proxy_request);
            let (address, server) = crate::bind_ephemeral!(proxy, ([127,0,0,1],0));
            let ingress = tokio::spawn(server);
            let response = Client::builder().no_proxy().build().unwrap().post(format!("http://{address}/v1/chat/completions"))
                .bearer_auth("canary-consumer").header("session-id","test-session").json(&serde_json::json!({
                    "model":"model-a","messages":[{"role":"user","content":CANARY}]
                })).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "local={local}");
            let values = seen.lock().unwrap();
            assert_eq!(values.len(), 1);
            assert!(values[0].starts_with("[CONST_SECRET_"));
            received.push(values[0].clone());
            ingress.abort();
            provider.abort();
        }
        assert_eq!(received[0], received[1]);
    }

    #[tokio::test]
    async fn per_request_route_headers_isolate_probes_without_changing_channel_settings() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};

        // Each side is a working upstream. A hidden fallback is observable even
        // if its response happens to have the same HTTP status as the first.
        let endpoint = |name: &'static str, failed: Arc<AtomicBool>, hits: Arc<AtomicUsize>| {
            warp::path::full()
                .and(warp::header::optional("x-const-api-model-route-mode"))
                .map(move |path: warp::path::FullPath, mode: Option<String>| {
                    if path.as_str() == "/v1/models" {
                        return warp::reply::json(&serde_json::json!({"object":"list","data":[
                            {"id":"platform-catalog","object":"model","owned_by":"platform"}
                        ]})).into_response();
                    }
                    hits.fetch_add(1, SeqCst);
                    if name == "platform" && mode.as_deref() != Some("exact-only") {
                        return warp::reply::with_status("expected the exact model first", StatusCode::BAD_REQUEST).into_response();
                    }
                    if failed.load(SeqCst) {
                        return warp::reply::with_status("upstream capacity exhausted", StatusCode::TOO_MANY_REQUESTS).into_response();
                    }
                    warp::reply::json(&serde_json::json!({"id":name,"object":"chat.completion","model":"model-a",
                        "choices":[{"index":0,"message":{"role":"assistant","content":name},"finish_reason":"stop"}]})).into_response()
                })
        };
        let local_failed = Arc::new(AtomicBool::new(false));
        let platform_failed = Arc::new(AtomicBool::new(false));
        let local_hits = Arc::new(AtomicUsize::new(0));
        let platform_hits = Arc::new(AtomicUsize::new(0));
        let (local_addr, local) = crate::bind_ephemeral!(
            endpoint("local", local_failed.clone(), local_hits.clone()), ([127, 0, 0, 1], 0));
        let (platform_addr, platform) = crate::bind_ephemeral!(
            endpoint("platform", platform_failed.clone(), platform_hits.clone()), ([127, 0, 0, 1], 0));
        let local = tokio::spawn(local);
        let platform = tokio::spawn(platform);
        let shared = model_catalog_test_shared(platform_addr, Duration::from_secs(5));
        {
            let mut cfg = shared.live_config.lock().unwrap();
            cfg.channels = vec![local_model_channel(&["model-a"], &format!("http://{local_addr}/v1"))];
            cfg.allow_model_substitution = false;
        }
        let routes = crate::proxy_routes(shared.clone());
        let post = || warp::test::request().method("POST").path("/v1/chat/completions")
            .header("authorization", "Bearer sk-local-models")
            .json(&serde_json::json!({"model":"model-a","messages":[{"role":"user","content":"hi"}]}));
        let models = || warp::test::request().path("/v1/models")
            .header("authorization", "Bearer sk-local-models");
        for (mode, expect_local, expect_platform) in [
            (Some(SKIP_LOCAL_SHORT_CIRCUIT_HEADER), false, true),
            (Some(USE_LOCAL_SHORT_CIRCUIT_HEADER), true, false),
            (None, true, true),
        ] {
            let request = |r: warp::test::RequestBuilder| match mode {
                Some(name) => r.header(name, "1"),
                None => r,
            };
            for catalog in [models(), models().header(
                crate::model_discovery::CATALOG_HEADER, crate::model_discovery::TOOL_CONFIG_VIEW,
            )] {
                let response = request(catalog).reply(&routes).await;
                assert_eq!(response.status(), StatusCode::OK);
                let body: serde_json::Value = serde_json::from_slice(response.body()).unwrap();
                let ids = body["data"].as_array().unwrap();
                assert_eq!(ids.iter().any(|m| m["id"] == "model-a"), expect_local, "{mode:?}");
                assert_eq!(ids.iter().any(|m| m["id"] == "platform-catalog"), expect_platform, "{mode:?}");
            }
            let local_before = local_hits.load(SeqCst);
            let platform_before = platform_hits.load(SeqCst);
            assert_eq!(request(post()).reply(&routes).await.status(), StatusCode::OK, "{mode:?}");
            let use_local = !expect_platform;
            assert_eq!(local_hits.load(SeqCst) - local_before, usize::from(use_local));
            assert_eq!(platform_hits.load(SeqCst) - platform_before, usize::from(!use_local));
            if mode.is_none() { continue; }
            let failed = if use_local { &local_failed } else { &platform_failed };
            let other_hits = if use_local { &platform_hits } else { &local_hits };
            let before = other_hits.load(SeqCst);
            failed.store(true, SeqCst);
            assert_eq!(request(post()).reply(&routes).await.status(), StatusCode::TOO_MANY_REQUESTS, "{mode:?}");
            failed.store(false, SeqCst);
            assert_eq!(other_hits.load(SeqCst), before, "{mode:?} crossed to the healthy side");
        }
        let before_followups = (local_hits.load(SeqCst), platform_hits.load(SeqCst));
        shared.local_resource_owners.bind_many(vec![LocalResourceOwner {
            key: LocalResourceOwnerKey { surface: crate::surface::ApiSurface::OpenAi,
                resource_type: "response".into(), resource_id: "resp_fixture".into() },
            channel_id: "local-models".into(), route_model: "model-a".into(), updated_at_unix: now_unix(),
        }]).await.unwrap();
        let followup = warp::test::request().path("/v1/responses/resp_fixture")
            .header("authorization", "Bearer sk-local-models").header(SKIP_LOCAL_SHORT_CIRCUIT_HEADER, "1").reply(&routes).await;
        assert_eq!(followup.status(), StatusCode::CONFLICT);
        let upload = warp::test::request().method("POST").path("/v1/files")
            .header("authorization", "Bearer sk-local-models")
            .header("content-type", "multipart/form-data; boundary=test").header(SKIP_LOCAL_SHORT_CIRCUIT_HEADER, "1").reply(&routes).await;
        assert_eq!(upload.status(), StatusCode::NOT_IMPLEMENTED);
        let gemini_upload = warp::test::request().method("PUT")
            .path(&format!("{GEMINI_UPLOAD_SESSION_PREFIX}{}", "a".repeat(48)))
            .header("authorization", "Bearer sk-local-models").header(SKIP_LOCAL_SHORT_CIRCUIT_HEADER, "1").reply(&routes).await;
        assert_eq!(gemini_upload.status(), StatusCode::CONFLICT);
        assert_eq!((local_hits.load(SeqCst), platform_hits.load(SeqCst)), before_followups);
        shared.platform_api_key.lock().unwrap().clear();
        let before = (local_hits.load(SeqCst), platform_hits.load(SeqCst));
        assert_eq!(post().header(SKIP_LOCAL_SHORT_CIRCUIT_HEADER, "1").reply(&routes).await.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(models().header(SKIP_LOCAL_SHORT_CIRCUIT_HEADER, "1").reply(&routes).await.status(), StatusCode::UNAUTHORIZED);
        assert_eq!((local_hits.load(SeqCst), platform_hits.load(SeqCst)), before);
        local.abort();
        platform.abort();
    }

    #[test]
    fn local_priority_tiers_balance_equal_accounts_without_overriding_fidelity() {
        let mut config = default_config();
        config.channels = (0..3).map(|i| {
            let mut channel = local_model_channel(&["model-a"], "https://priority.test/v1");
            channel.id = format!("priority-selection-{i}");
            channel.v2.local_priority = Some(if i == 2 { 2 } else { 1 });
            channel
        }).collect();
        let peers = || local_priority_candidates(&config, config.channels.iter().map(|c| (c, 0, 0)))
            .iter().map(|c| c.id.clone()).collect::<Vec<_>>();
        assert_eq!(peers(), vec!["priority-selection-0", "priority-selection-1"]);
        let active = crate::channel_concurrency::Guard::acquire(&config.channels[0].id, 0).unwrap();
        assert_eq!(peers(), vec!["priority-selection-1"]);
        let other_active = crate::channel_concurrency::Guard::acquire(&config.channels[1].id, 0).unwrap();
        assert_eq!(peers(), vec!["priority-selection-0", "priority-selection-1"], "an idle backup cannot override an available higher tier");
        let selected = select_local_channel_route_where(&config, "/v1/chat/completions", br#"{"model":"model-a","messages":[]}"#, |c| c.v2.local_priority == Some(2)).unwrap();
        assert_eq!(selected.channel.id, "priority-selection-2");
        for ranks in [(1, 0), (0, 1)] {
            let best = select_local_priority_channel(&config, config.channels.iter().enumerate()
                .map(|(i, c)| if i == 2 { (c, 0, 0) } else { (c, ranks.0, ranks.1) })).unwrap();
            assert_eq!(best.id, "priority-selection-2", "capability and protocol fidelity precede tiers");
        }
        let before = local_model_route_preference_context(&config, false, true);
        config.channels[2].v2.local_priority = Some(1);
        let after = local_model_route_preference_context(&config, false, true);
        assert_ne!(before.policy_fingerprint, after.policy_fingerprint);
        drop((active, other_active));
    }

    #[tokio::test]
    async fn local_priority_http_balances_new_sessions_keeps_affinity_and_falls_back_at_capacity() {
        let upstream = warp::path!(String / "v1" / "chat" / "completions")
            .map(|account: String| warp::reply::json(&serde_json::json!({"account":account,"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]})));
        let (addr, server) = crate::bind_ephemeral!(upstream, ([127, 0, 0, 1], 0));
        let task = tokio::spawn(server);
        let mut config = default_config();
        config.endpoints.clear();
        config.account_device_api_key.clear();
        config.prefer_local_supply = true;
        config.allow_model_substitution = false;
        config.channels = ["a", "b", "backup"].iter().map(|name| {
            let mut channel = local_model_channel(&["model-a"], &format!("http://{addr}/{name}/v1"));
            channel.id = format!("priority-http-{name}");
            channel.v2.max_concurrency = 2;
            channel.v2.local_priority = Some(if *name == "backup" { 2 } else { 1 });
            channel
        }).collect();
        let shared = Arc::new(ProxyShared::from_config(normalize_config(config), Client::new()));
        async fn request(shared: &Arc<ProxyShared>, session: &str) -> String {
            let mut headers = HeaderMap::new();
            headers.insert("x-conversation-id", session.parse().unwrap());
            let response = forward_with_failover(warp::http::Method::POST, "/v1/chat/completions", "", headers,
                bytes::Bytes::from_static(br#"{"model":"model-a","messages":[]}"#), shared).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = crate::test_body_bytes(response.into_body()).await.unwrap();
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()["account"].as_str().unwrap().to_string()
        }
        let a_busy = crate::channel_concurrency::Guard::acquire("priority-http-a", 2).unwrap();
        assert_eq!(request(&shared, "session-b").await, "b", "new session uses the less busy peer");
        drop(a_busy);
        let b_busy = crate::channel_concurrency::Guard::acquire("priority-http-b", 2).unwrap();
        assert_eq!(request(&shared, "session-b").await, "b", "existing session remains on its account");
        assert_eq!(request(&shared, "session-a").await, "a", "another session can use the idle peer");
        let a1 = crate::channel_concurrency::Guard::acquire("priority-http-a", 2).unwrap();
        let a2 = crate::channel_concurrency::Guard::acquire("priority-http-a", 2).unwrap();
        let b2 = crate::channel_concurrency::Guard::acquire("priority-http-b", 2).unwrap();
        assert_eq!(request(&shared, "session-backup").await, "backup", "full first tier falls through without spending upstream attempts");
        drop((a1, a2, b_busy, b2));
        assert_ne!(request(&shared, "session-recovered").await, "backup", "new sessions return to the recovered first tier");
        assert_eq!(request(&shared, "session-backup").await, "backup", "keep the successful route inside the reselection cooldown");
        {
            let mut preferences=shared.local_model_route_preferences.lock().unwrap();
            for preference in preferences.values_mut() { preference.last_reselection_at_unix -= LOCAL_MODEL_RESELECTION_SECONDS; }
        }
        let reselected=request(&shared,"session-backup").await;
        assert_ne!(reselected,"backup", "normal selection restores higher-priority supply at a new request boundary");
        assert_eq!(request(&shared,"session-backup").await,reselected,"new stable route remains sticky within its tier");
        task.abort();
    }

    #[tokio::test]
    async fn local_priority_one_shot_request_uses_headroom_before_a_full_channel() {
        let upstream = warp::path!(String / "v1" / "embeddings")
            .map(|account: String| warp::reply::json(&serde_json::json!({"account":account,"data":[]})));
        let (addr, server) = crate::bind_ephemeral!(upstream, ([127, 0, 0, 1], 0));
        let task = tokio::spawn(server);
        let mut config = default_config();
        config.endpoints.clear();
        config.account_device_api_key.clear();
        config.prefer_local_supply = true;
        config.channels = [("small", 1, 1), ("large", 20, 1), ("backup", 20, 2)].iter().map(|(name, limit, tier)| {
            let mut channel = local_model_channel(&["embed-a"], &format!("http://{addr}/{name}/v1"));
            channel.id = format!("one-shot-{name}");
            channel.v2.max_concurrency = *limit;
            channel.v2.local_priority = Some(*tier);
            channel
        }).collect();
        let shared = Arc::new(ProxyShared::from_config(normalize_config(config), Client::new()));
        async fn embed(shared: &Arc<ProxyShared>) -> (StatusCode, String) {
            let response = forward_with_failover(warp::http::Method::POST, "/v1/embeddings", "", HeaderMap::new(),
                bytes::Bytes::from_static(br#"{"model":"embed-a","input":"hi"}"#), shared).await.unwrap();
            let status = response.status();
            let body = crate::test_body_bytes(response.into_body()).await.unwrap();
            let account = serde_json::from_slice::<serde_json::Value>(&body).ok()
                .and_then(|value| value["account"].as_str().map(str::to_string)).unwrap_or_default();
            (status, account)
        }
        // A full small channel loses to a busier peer that still has headroom.
        let small = crate::channel_concurrency::Guard::acquire("one-shot-small", 1).unwrap();
        let large = [(); 2].map(|()| crate::channel_concurrency::Guard::acquire("one-shot-large", 20).unwrap());
        assert_eq!(embed(&shared).await, (StatusCode::OK, "large".into()));
        // A full first tier falls through to the next tier instead of returning 429.
        let large_rest = (2..20).map(|_| crate::channel_concurrency::Guard::acquire("one-shot-large", 20).unwrap()).collect::<Vec<_>>();
        assert_eq!(embed(&shared).await, (StatusCode::OK, "backup".into()));
        drop((small, large, large_rest));
        task.abort();
    }

    #[test]
    fn malformed_optional_model_metadata_cannot_panic_during_capacity_merge() {
        for malformed in [serde_json::json!("unexpected"), serde_json::json!([1]), serde_json::json!(true), serde_json::Value::Null] {
            let mut preferred = serde_json::json!({"id":"unknown-context-model","const_api":malformed});
            let additional = serde_json::json!({"id":"unknown-context-model","const_api":{"context_tokens":1000000}});
            merge_model_entry_metadata(&mut preferred, &additional);
            assert!(preferred["const_api"].is_object());
            assert!(preferred["const_api"]["context_tokens"].is_null());
            assert_eq!(preferred["const_api"]["supports_1m"], false);
        }
    }

    #[test]
    fn image_generation_selects_account_subscription_without_exposing_it_to_other_opaque_routes() {
        let mut config = default_config();
        config.channels = vec![openai_subscription_channel(&["gpt-5.6-sol", "gpt-image-2"])];
        let ready = HashSet::from(["openai-account-subscription".to_string()]);
        let body = br#"{
            "model":"gpt-image-2",
            "prompt":"draw a geometric test card",
            "size":"auto",
            "quality":"auto"
        }"#;

        let image = select_ready_local_channel(
            &config,
            &warp::http::Method::POST,
            "/v1/images/generations",
            body,
            &ready,
        )
        .expect("image route selection")
        .expect("subscription image channel");
        assert_eq!(image.channel.id, "openai-account-subscription");
        assert_eq!(image.route_model, "gpt-image-2");

        let edit = select_ready_local_channel(
            &config,
            &warp::http::Method::POST,
            "/v1/images/edits",
            body,
            &ready,
        )
        .expect("image edit route selection")
        .expect("subscription image edit channel");
        assert_eq!(edit.channel.id, "openai-account-subscription");
        assert_eq!(edit.route_model, "gpt-image-2");

        let now = now_unix();
        let image_quota = HashMap::from([(
            crate::supplier::model_quota_route_key("openai-account-subscription", "gpt-image-2"),
            crate::supplier::LocalModelQuotaRouteState {
                runtime_cooldown_until_unix: now + 60,
                runtime_failed_at_unix: now,
                runtime_quota_failure: true,
                ..Default::default()
            },
        )]);
        let blocked = select_ready_local_channel_with_model_quota(
            &config,
            &warp::http::Method::POST,
            "/v1/images/generations",
            body,
            &ready,
            &image_quota,
            now,
        )
        .expect("model-scoped image quota selection");
        assert!(blocked.is_none());

        let opaque = select_ready_local_channel(
            &config,
            &warp::http::Method::POST,
            "/v1/files/raw",
            body,
            &ready,
        )
        .expect("opaque route selection");
        assert!(opaque.is_none());
    }

    #[test]
    fn model_quota_cooldown_skips_only_that_channel_model_route() {
        let mut first = local_model_channel(&["model-a", "model-b"], "https://first.test/v1");
        first.id = "first".to_string();
        let mut second = local_model_channel(&["model-a", "model-b"], "https://second.test/v1");
        second.id = "second".to_string();
        let mut config = default_config();
        config.channels = vec![first, second];
        let ready = HashSet::from(["first".to_string(), "second".to_string()]);
        let now = now_unix();
        let routes = HashMap::from([
            (
                crate::supplier::model_quota_route_key("first", "model-a"),
                crate::supplier::LocalModelQuotaRouteState {
                    runtime_cooldown_until_unix: now + 60,
                    runtime_failed_at_unix: now,
                    runtime_quota_failure: true,
                    ..Default::default()
                },
            ),
            (
                crate::supplier::model_quota_route_key("first", "model-b"),
                crate::supplier::LocalModelQuotaRouteState::default(),
            ),
            (
                crate::supplier::model_quota_route_key("second", "model-a"),
                crate::supplier::LocalModelQuotaRouteState::default(),
            ),
        ]);

        let model_a = select_ready_local_channel_with_model_quota(
            &config,
            &warp::http::Method::POST,
            "/v1/chat/completions",
            br#"{"model":"model-a","messages":[]}"#,
            &ready,
            &routes,
            now,
        )
        .expect("model-a route")
        .expect("model-a fallback channel");
        assert_eq!(model_a.channel.id, "second");

        let model_b = select_ready_local_channel_with_model_quota(
            &config,
            &warp::http::Method::POST,
            "/v1/chat/completions",
            br#"{"model":"model-b","messages":[]}"#,
            &ready,
            &routes,
            now,
        )
        .expect("model-b route")
        .expect("model-b remains available");
        assert_eq!(model_b.channel.id, "first");
    }

    #[test]
    fn local_soft_model_failure_keeps_last_resort_without_overriding_healthy_priority() {
        let mut first = local_model_channel(&["model-a", "model-b"], "https://first.test/v1");
        first.id = "first".to_string();
        let mut second = first.clone();
        second.id = "second".to_string();
        let mut config = default_config();
        config.channels = vec![first, second];
        let ready = HashSet::from(["first".to_string(), "second".to_string()]);
        let now = now_unix();
        let key = crate::supplier::model_quota_route_key("first", "model-a");
        let mut failure = crate::supplier::LocalModelQuotaRouteState::default();
        failure.record_runtime_failure(now, 0, true);
        let mut routes = HashMap::from([(key.clone(), failure)]);
        let select = |cfg: &ClientConfig, routes: &HashMap<String, crate::supplier::LocalModelQuotaRouteState>| {
            select_ready_local_channel_with_model_quota(
                cfg, &warp::http::Method::POST, "/v1/chat/completions",
                br#"{"model":"model-a","messages":[]}"#, &ready, routes, now,
            ).unwrap().map(|selected| selected.channel.id.clone())
        };
        assert_eq!(select(&config, &routes).as_deref(), Some("second"));
        config.channels.truncate(1);
        assert_eq!(select(&config, &routes).as_deref(), Some("first"), "do not turn a soft failure into no route");
        assert!(routes.get_mut(&key).unwrap().claim_runtime_probe(now));
        assert!(select(&config, &routes).is_none(), "only one recovery attempt can be in flight");
        routes.get_mut(&key).unwrap().record_success();
        assert_eq!(select(&config, &routes).as_deref(), Some("first"));
        routes.get_mut(&key).unwrap().record_runtime_failure(now, 1800, true);
        assert!(select(&config, &routes).is_none(), "an explicit retry hint must still be respected");
    }

    #[test]
    fn image_generation_prefers_ready_account_subscription_at_higher_priority() {
        let mut direct =
            verified_openai_channel("openai-api", &["gpt-image-2"], "https://api.openai.com/v1");
        direct.v2.local_priority = Some(2);
        let mut subscription = openai_subscription_channel(&["gpt-5.6-sol", "gpt-image-2"]);
        subscription.v2.local_priority = Some(1);
        let mut config = default_config();
        config.channels = vec![subscription, direct];
        let ready = HashSet::from([
            "openai-account-subscription".to_string(),
            "openai-api".to_string(),
        ]);

        let selected = select_ready_local_channel(
            &config,
            &warp::http::Method::POST,
            "/v1/images/generations",
            br#"{"model":"gpt-image-2","prompt":"draw a tiny test card"}"#,
            &ready,
        )
        .expect("image route selection")
        .expect("account subscription image channel");

        assert_eq!(selected.channel.id, "openai-account-subscription");
        assert_eq!(selected.route_model, "gpt-image-2");
        assert_eq!(
            crate::channel_executor::execution_kind_for_source(selected.channel.source_driver())
                .expect("subscription execution kind"),
            crate::source_driver::ExecutionKind::OpenAiSubscription
        );
    }

    #[test]
    fn image_generation_falls_back_to_ready_openai_api_when_subscription_is_not_ready() {
        let direct =
            verified_openai_channel("openai-api", &["gpt-image-2"], "https://api.openai.com/v1");
        let mut config = default_config();
        config.channels = vec![openai_subscription_channel(&["gpt-5.6-sol", "gpt-image-2"]), direct];
        let ready = HashSet::from(["openai-api".to_string()]);

        let selected = select_ready_local_channel(
            &config,
            &warp::http::Method::POST,
            "/v1/images/generations",
            br#"{"model":"gpt-image-2","prompt":"draw a tiny test card"}"#,
            &ready,
        )
        .expect("image route selection")
        .expect("fallback OpenAI API image channel");

        assert_eq!(selected.channel.id, "openai-api");
        assert_eq!(selected.route_model, "gpt-image-2");
        assert_eq!(
            crate::channel_executor::execution_kind_for_source(selected.channel.source_driver())
                .expect("direct execution kind"),
            crate::source_driver::ExecutionKind::HttpSurface
        );
    }

    #[test]
    fn embeddings_selects_matching_direct_http_surface_not_account_subscription() {
        let mut direct = verified_openai_channel(
            "direct-openai",
            &["text-embedding-3-large"],
            "https://api.test/v1",
        );
        direct.upstream_model = "text-embedding-3-large".to_string();
        let mut config = default_config();
        config.channels = vec![
            openai_subscription_channel(&["text-embedding-3-large"]),
            direct,
        ];
        let ready = HashSet::from([
            "openai-account-subscription".to_string(),
            "direct-openai".to_string(),
        ]);

        let selected = select_ready_local_channel(
            &config,
            &warp::http::Method::POST,
            "/v1/embeddings",
            br#"{"model":"text-embedding-3-large","input":"embed me"}"#,
            &ready,
        )
        .expect("embedding route selection")
        .expect("direct embedding channel");

        assert_eq!(selected.channel.id, "direct-openai");
        assert_eq!(
            crate::channel_executor::execution_kind_for_source(selected.channel.source_driver())
                .expect("direct execution kind"),
            crate::source_driver::ExecutionKind::HttpSurface
        );
    }

    #[test]
    fn subscription_image_urls_follow_codex_native_images_endpoints() {
        assert_eq!(
            codex_image_url_from_responses_url(
                "https://chatgpt.com/backend-api/codex/responses",
                "images/generations",
            ),
            "https://chatgpt.com/backend-api/codex/images/generations"
        );
        assert_eq!(
            codex_image_url_from_responses_url(
                "https://example.test/backend-api/codex/responses?client_version=1.2.3",
                "images/edits",
            ),
            "https://example.test/backend-api/codex/images/edits?client_version=1.2.3"
        );
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn subscription_images_obey_channel_capacity_before_contacting_upstream() {
        let _home_guard = crate::tool_config::test_home_lock()
            .lock().unwrap_or_else(|error| error.into_inner());
        let mut channel = local_model_channel(&["gpt-image-2"], "http://127.0.0.1:9");
        channel.id = "safety-local-image-capacity".into();
        channel.set_source_driver(crate::source_driver::SourceDriverId::OpenAiSubscription);
        channel.v2.max_concurrency = 1;
        // No credentials: reaching token loading instead of rejecting at admission
        // is a regression, and cannot accidentally execute a live generation.
        let _active = crate::channel_concurrency::Guard::acquire(&channel.id, 1).unwrap();
        let response = forward_openai_subscription_image_request(
            &Client::new(), &channel, "/v1/images/generations", &HeaderMap::new(),
            bytes::Bytes::from_static(br#"{"model":"gpt-image-2","prompt":"one dot"}"#),
        ).await.unwrap();
        assert_eq!(response.status().as_u16(), 429);
        assert_eq!(response.headers().get("retry-after").unwrap(), "1");
        let body = crate::test_body_bytes(response.into_body()).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("concurrency_full"));
    }

    #[test]
    fn subscription_image_request_preserves_native_body_and_codex_headers() {
        let body = bytes::Bytes::from_static(
            br#"{"model":"gpt-image-2","prompt":"draw a test card","quality":"low"}"#,
        );
        let mut inbound_headers = HeaderMap::new();
        inbound_headers.insert(
            "content-type",
            "application/json; charset=utf-8"
                .parse()
                .expect("content type"),
        );
        inbound_headers.insert("originator", "Codex Desktop".parse().expect("originator"));
        inbound_headers.insert(
            "user-agent",
            "Codex Desktop/0.999.0 (Windows 11; x86_64) vscode"
                .parse()
                .expect("user agent"),
        );
        inbound_headers.insert(
            "x-codex-turn-metadata",
            r#"{"turn_id":"turn-test"}"#.parse().expect("turn metadata"),
        );
        inbound_headers.insert(
            "x-client-request-id",
            "request-test".parse().expect("client request id"),
        );
        let request = openai_subscription_image_request_builder(
            &Client::new(),
            "https://chatgpt.com/backend-api/codex/images/generations",
            "test-access-token",
            &serde_json::json!({"account_id":"account-test"}),
            &inbound_headers,
            OpenAiSubscriptionImagePayload {
                body: body.clone(),
                content_type: "application/json; charset=utf-8".to_string(),
            }, Default::default(),
        )
        .expect("image transport")
        .build()
        .expect("native image request");

        assert_eq!(
            request.url().as_str(),
            "https://chatgpt.com/backend-api/codex/images/generations"
        );
        assert_eq!(
            request
                .headers()
                .get("authorization")
                .and_then(|v| v.to_str().ok()),
            Some("Bearer test-access-token")
        );
        assert_eq!(
            request
                .headers()
                .get("chatgpt-account-id")
                .and_then(|v| v.to_str().ok()),
            Some("account-test")
        );
        assert_eq!(
            request
                .headers()
                .get("originator")
                .and_then(|v| v.to_str().ok()),
            Some(active_codex_identity().originator.as_str())
        );
        assert_eq!(
            request
                .headers()
                .get("user-agent")
                .and_then(|v| v.to_str().ok()),
            Some(active_codex_identity().user_agent.as_str())
        );
        assert_eq!(
            request
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("application/json; charset=utf-8")
        );
        assert_eq!(
            request
                .headers()
                .get("version")
                .and_then(|value| value.to_str().ok()),
            Some(active_codex_identity().version.as_str())
        );
        assert_eq!(
            request
                .headers()
                .get("x-codex-turn-metadata")
                .and_then(|v| v.to_str().ok()),
            Some(r#"{"turn_id":"turn-test"}"#)
        );
        assert_eq!(
            request
                .headers()
                .get("x-client-request-id")
                .and_then(|v| v.to_str().ok()),
            Some("request-test")
        );
        assert!(request.headers().get("openai-beta").is_none());
        assert_eq!(
            request.body().and_then(reqwest::Body::as_bytes),
            Some(body.as_ref())
        );
    }
    #[tokio::test]
    async fn subscription_identity_codex_http_wire_is_shared_across_text_image_and_voice() {
        use warp::Filter;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let route = warp::header::headers_cloned().and(warp::body::bytes())
            .map(move |headers: reqwest::header::HeaderMap, body: bytes::Bytes| {
                tx.send((headers, body)).unwrap();
                "{}"
            });
        let (address, server) = crate::bind_ephemeral!(route, ([127, 0, 0, 1], 0));
        let server = tokio::spawn(server);
        let client = Client::builder().no_proxy().timeout(Duration::from_secs(5)).build().unwrap();
        let identity = active_codex_identity();
        let credential = serde_json::json!({"account_id":"fixture-account"});
        let mut headers = warp::http::HeaderMap::new();
        headers.insert("originator", "codex_vscode".parse().unwrap());
        headers.insert("user-agent", "codex_vscode/9.9.9".parse().unwrap());
        headers.insert("version", "9.9.9".parse().unwrap());
        headers.insert("session-id", "fixture-session".parse().unwrap());
        headers.insert("x-codex-turn-metadata", r#"{"turn_id":"fixture-turn"}"#.parse().unwrap());
        headers.insert("openai-beta", "future-feature=v1".parse().unwrap());
        headers.insert("openai-alpha", "quicksilver=v1".parse().unwrap());
        headers.insert("authorization", "Bearer must-not-forward".parse().unwrap());
        headers.insert("cookie", "must-not-forward".parse().unwrap());
        let body = r#"{ "input":"fixture", "tools":[{"type":"function","name":"probe","parameters":{"type":"object","properties":{}}}],"tool_choice":"required" }"#;
        let url = format!("http://{address}/test");
        let requests = [
            crate::supplier::openai_subscription_response_request(&client, &url, "fixture-token", &credential, body.into(), Some(&headers)).unwrap(),
            openai_subscription_image_request_builder(&client, &url, "fixture-token", &credential, &headers,
                OpenAiSubscriptionImagePayload { body: body.into(), content_type:"application/json".into() }, Default::default(),).unwrap(),
            openai_subscription_realtime_call_request(&client, &url, "fixture-token", &credential, &headers,
                OpenAiSubscriptionRealtimeCallPayload { body: body.into(), content_type:"application/json", upstream_model:"fixture".into() }, Default::default(),).unwrap(),
        ];
        for (index, request) in requests.into_iter().enumerate() {
            assert!(request.send().await.unwrap().status().is_success());
            let (received, payload) = rx.recv().await.unwrap();
            for (name, expected) in [("originator", &identity.originator), ("user-agent", &identity.user_agent), ("version", &identity.version)] {
                assert_eq!(received[name], *expected);
            }
            assert_eq!(received["authorization"], "Bearer fixture-token");
            assert_eq!(received["chatgpt-account-id"], "fixture-account");
            assert_eq!(received["session-id"], "fixture-session");
            assert_eq!(received["x-codex-turn-metadata"], headers["x-codex-turn-metadata"]);
            assert!(!received.contains_key("cookie"));
            assert!(received["openai-beta"].to_str().unwrap().contains("future-feature=v1"));
            if index == 2 { assert_eq!(received["openai-alpha"], "quicksilver=v1"); }
            let payload = if index == 0 {
                zstd::stream::decode_all(std::io::Cursor::new(payload)).unwrap()
            } else { payload.to_vec() };
            assert_eq!(payload, body.as_bytes());
        }
        server.abort();
    }

    #[tokio::test]
    async fn subscription_images_preserve_json_and_normalize_public_multipart_edits() {
        let boundary = "const-api-image-boundary";
        let multipart_body = bytes::Bytes::from_static(
            concat!(
                "--const-api-image-boundary\r\n",
                "Content-Disposition: form-data; name=\"model\"\r\n\r\n",
                "gpt-image-2\r\n",
                "--const-api-image-boundary\r\n",
                "Content-Disposition: form-data; name=\"prompt\"\r\n\r\n",
                "add a tiny mark\r\n",
                "--const-api-image-boundary\r\n",
                "Content-Disposition: form-data; name=\"n\"\r\n\r\n",
                "1\r\n",
                "--const-api-image-boundary\r\n",
                "Content-Disposition: form-data; name=\"stream\"\r\n\r\n",
                "true\r\n",
                "--const-api-image-boundary\r\n",
                "Content-Disposition: form-data; name=\"output_format\"\r\n\r\ngif\r\n",
                "--const-api-image-boundary\r\n",
                "Content-Disposition: form-data; name=\"frame_count\"\r\n\r\n9\r\n",
                "--const-api-image-boundary\r\n",
                "Content-Disposition: form-data; name=\"frame_duration_ms\"\r\n\r\n200\r\n",
                "--const-api-image-boundary\r\n",
                "Content-Disposition: form-data; name=\"client_trace\"\r\n\r\n",
                "preserve-me\r\n",
                "--const-api-image-boundary\r\n",
                "Content-Disposition: form-data; name=\"mask[image_url]\"\r\n\r\n",
                "data:image/png;base64,bWFzaw==\r\n",
                "--const-api-image-boundary\r\n",
                "Content-Disposition: form-data; name=\"image[]\"; filename=\"tiny.png\"\r\n",
                "Content-Type: image/png\r\n\r\n",
                "tiny-png\r\n",
                "--const-api-image-boundary--\r\n"
            )
            .as_bytes(),
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            "content-type",
            format!("multipart/form-data; boundary={boundary}")
                .parse()
                .expect("multipart content type"),
        );

        let normalized =
            normalize_openai_subscription_image_payload("images/edits", &headers, multipart_body)
                .await
                .expect("normalize image edit multipart");
        assert_eq!(normalized.content_type, "application/json");
        let value: serde_json::Value =
            serde_json::from_slice(&normalized.body).expect("normalized image edit JSON");
        assert_eq!(value["model"], "gpt-image-2");
        assert_eq!(value["prompt"], "add a tiny mark");
        assert_eq!(value["n"], 1);
        assert_eq!(value["stream"], true);
        assert_eq!(value["client_trace"], "preserve-me");
        assert_eq!(value["output_format"], "gif");
        assert_eq!(value["frame_count"], 9);
        assert_eq!(value["frame_duration_ms"], 200);
        assert_eq!(
            value
                .pointer("/mask/image_url")
                .and_then(serde_json::Value::as_str),
            Some("data:image/png;base64,bWFzaw==")
        );
        let expected_image = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(b"tiny-png")
        );
        assert_eq!(
            value
                .pointer("/images/0/image_url")
                .and_then(serde_json::Value::as_str),
            Some(expected_image.as_str())
        );

        let native = bytes::Bytes::from_static(
            br#"{"model":"gpt-image-2","prompt":"keep exact JSON spacing"}"#,
        );
        let normalized = normalize_openai_subscription_image_payload(
            "images/generations",
            &HeaderMap::new(),
            native.clone(),
        )
        .await
        .expect("preserve native image JSON");
        assert_eq!(normalized.body, native);
        assert_eq!(normalized.content_type, "application/json");
    }

    #[test]
    fn one_model_or_optional_feature_failure_does_not_take_the_channel_offline() {
        assert!(!local_response_marks_channel_unready_for_request(
            "POST",
            "/v1/images/generations",
            StatusCode::SERVICE_UNAVAILABLE,
        ));
        assert!(!local_response_marks_channel_unready_for_request(
            "POST",
            "/v1/images/edits",
            StatusCode::SERVICE_UNAVAILABLE,
        ));
        assert!(!local_response_marks_channel_unready_for_request(
            "POST",
            "/v1/responses",
            StatusCode::SERVICE_UNAVAILABLE,
        ));
        assert!(local_response_marks_channel_unready_for_request(
            "POST",
            "/v1/images/generations",
            StatusCode::UNAUTHORIZED,
        ));
        assert!(!local_response_marks_channel_unready_for_request(
            "POST",
            "/v1/responses",
            StatusCode::NOT_IMPLEMENTED,
        ));
        assert!(local_response_allows_request_retry(
            "POST",
            "/v1/responses",
            StatusCode::SERVICE_UNAVAILABLE,
        ));
        assert!(local_response_allows_request_retry(
            "POST",
            "/anthropic/v1/messages",
            StatusCode::NOT_FOUND,
        ));
        assert!(!local_response_allows_request_retry(
            "GET",
            "/v1/files/file-1",
            StatusCode::NOT_FOUND,
        ));
        assert_eq!(
            local_channel_readiness_observation(
                StatusCode::SERVICE_UNAVAILABLE,
                false,
                false,
            ),
            None,
            "a request-local failure must not overwrite existing channel readiness"
        );
        assert_eq!(
            local_channel_readiness_observation(StatusCode::SERVICE_UNAVAILABLE, true, false),
            None,
            "a model-local failure must not overwrite channel readiness"
        );
        assert_eq!(
            local_channel_readiness_observation(StatusCode::SERVICE_UNAVAILABLE, false, true),
            Some(false)
        );
        assert_eq!(
            local_channel_readiness_observation(StatusCode::OK, false, false),
            Some(true),
            "a successful real request is direct channel-health evidence"
        );
    }

    #[tokio::test]
    async fn verified_local_subscription_opaque_request_preserves_wire_shape() {
        let upstream = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind opaque upstream");
        let upstream_addr = upstream.local_addr().expect("opaque upstream address");
        let (captured_tx, captured_rx) = tokio::sync::oneshot::channel();
        let upstream_task = tokio::spawn(async move {
            let (mut stream, _) = upstream.accept().await.expect("opaque upstream request");
            let mut request = Vec::new();
            let header_end = loop {
                let mut chunk = [0_u8; 1024];
                let read = stream
                    .read(&mut chunk)
                    .await
                    .expect("read opaque upstream request");
                assert!(read > 0, "opaque upstream closed before headers");
                request.extend_from_slice(&chunk[..read]);
                if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let headers = std::str::from_utf8(&request[..header_end])
                .expect("opaque upstream headers")
                .to_string();
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().expect("content length"))
                })
                .unwrap_or(0);
            while request.len() < header_end + content_length {
                let mut chunk = [0_u8; 1024];
                let read = stream
                    .read(&mut chunk)
                    .await
                    .expect("read opaque upstream body");
                assert!(read > 0, "opaque upstream closed before body");
                request.extend_from_slice(&chunk[..read]);
            }
            let request_line = headers.lines().next().expect("opaque request line");
            captured_tx
                .send((
                    request_line.to_string(),
                    headers,
                    request[header_end..header_end + content_length].to_vec(),
                ))
                .expect("send opaque capture");
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 2\r\nConnection: close\r\n\r\n\x00\xff",
                )
                .await
                .expect("write opaque upstream response");
        });

        let base_url = format!("http://{upstream_addr}");
        let mut channel = local_model_channel(&["opaque-local-model"], &base_url);
        channel.kind = "subscription_adapter".to_string();
        channel.api_format = "subscription_skeleton".to_string();
        channel.subscription.platform = "openai".to_string();
        channel.surface_bindings = vec![ChannelSurfaceBinding {
            surface: crate::surface::ApiSurface::OpenAi,
            base_url,
            endpoint_profile: "openai_compatible".to_string(),
            auth_scheme: "none".to_string(),
            protocols: vec![ChannelProtocolBinding {
                protocol: "openai_chat".to_string(),
                preferred: true,
                verification: ProtocolVerification {
                    state: "verified".to_string(),
                    checked_at_unix: 1,
                    summary: String::new(),
                },
            }],
            operation_overrides: Vec::new(),
            verification: SurfaceVerification {
                state: "verified".to_string(),
                checked_at_unix: 1,
                summary: String::new(),
            },
        }];

        let mut headers = HeaderMap::new();
        headers.insert("x-opaque-marker", "preserve-me".parse().expect("header"));
        let request_body = bytes::Bytes::from_static(b"\xff\x00opaque-body");
        let response = forward_local_channel_once(
            warp::http::Method::PATCH,
            "/v1/future-operation",
            "mode=raw%2Fvalue",
            headers,
            request_body.clone(),
            &Client::new(),
            &default_config(),
            &channel,
        )
        .await
        .expect("verified opaque subscription forward");

        let (request_line, captured_headers, captured_body) =
            captured_rx.await.expect("captured opaque request");
        upstream_task.await.expect("opaque upstream task");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            request_line,
            "PATCH /v1/future-operation?mode=raw%2Fvalue HTTP/1.1"
        );
        assert!(captured_headers
            .to_ascii_lowercase()
            .contains("x-opaque-marker: preserve-me"));
        assert_eq!(captured_body, request_body);
    }

    #[test]
    fn local_selection_requires_a_ready_channel() {
        let mut cfg = default_config();
        cfg.channels = vec![local_model_channel(
            &["Local-Ready-Model"],
            "http://127.0.0.1:9/v1",
        )];
        let body = br#"{"model":"local-ready-model","messages":[]}"#;
        let mut ready_channel_ids = HashSet::new();

        assert!(select_ready_local_channel(
            &cfg,
            &warp::http::Method::POST,
            "/v1/chat/completions",
            body,
            &ready_channel_ids,
        )
        .unwrap()
        .is_none());
        assert!(local_model_entries(&cfg, &ready_channel_ids).is_empty());

        ready_channel_ids.insert("local-models".to_string());
        // A legacy local-only config must remain usable while load-time
        // normalization mirrors the retired sharing field.
        cfg.channels[0].share_enabled = false;
        cfg.channels[0].capability_profiles = vec![ChannelCapabilityProfile {
            protocol: "openai_chat".to_string(),
            reasoning: true,
            vision: true,
            tool_calls: true,
            verification_state: "verified".to_string(),
            ..Default::default()
        }];
        let entries = local_model_entries(&cfg, &ready_channel_ids);
        assert!(select_ready_local_channel(
            &cfg,
            &warp::http::Method::POST,
            "/v1/chat/completions",
            body,
            &ready_channel_ids,
        )
        .unwrap()
        .is_some());
        assert_eq!(entries[0]["id"], "Local-Ready-Model");
        assert_eq!(entries[0]["const_api"]["reasoning"], true);
        assert_eq!(entries[0]["const_api"]["vision"], true);
        assert_eq!(entries[0]["const_api"]["tool_calls"], true);
    }

    #[tokio::test]
    async fn ready_local_route_wins_when_local_is_preferred() {
        assert_generation_route_preference(true, "local", 0, 1).await;
    }

    #[test]
    fn websocket_prefers_platform_exact_before_a_local_compatible_model() {
        let mut config = default_config();
        config.prefer_local_supply = true;
        config.account_device_api_key = "platform-device-key".into();
        config.channels = vec![local_model_channel(&["model-b"], "http://127.0.0.1/v1")];
        configure_model_compatibility_pair(&mut config, "model-a", "model-b");
        let shared = ProxyShared::from_config(normalize_config(config), Client::new());
        let select = |headers: &HeaderMap| select_responses_websocket_route(
            &shared, &shared.config_snapshot(), headers, br#"{"model":"model-a","input":[]}"#,
        );
        assert!(matches!(select(&HeaderMap::new()),
            ResponsesWebsocketRoute::Platform(PlatformModelRouteMode::ExactOnly)));
        let mut headers = HeaderMap::new();
        headers.insert(USE_LOCAL_SHORT_CIRCUIT_HEADER, "1".parse().unwrap());
        assert!(matches!(select(&headers), ResponsesWebsocketRoute::HttpBridge("local_compatible_route")));
        shared.platform_api_key.lock().unwrap().clear();
        assert!(matches!(select(&HeaderMap::new()), ResponsesWebsocketRoute::HttpBridge("local_compatible_route")));
    }

    #[tokio::test]
    async fn platform_route_wins_when_platform_is_preferred_and_available() {
        assert_generation_route_preference(false, "platform", 1, 0).await;
    }

    #[tokio::test]
    async fn online_exact_route_precedes_ready_local_compatibility_route() {
        let platform_headers = Arc::new(StdMutex::new(Vec::<(String, Option<String>)>::new()));
        let platform_headers_filter = platform_headers.clone();
        let platform = warp::method()
            .and(warp::path::full())
            .and(warp::header::optional::<String>(
                PLATFORM_MODEL_ROUTE_MODE_HEADER,
            ))
            .and(warp::header::optional::<String>(
                "x-const-api-allow-model-equivalence",
            ))
            .map(
                move |method: warp::http::Method,
                      path: warp::path::FullPath,
                      mode: Option<String>,
                      equivalence: Option<String>| {
                    if method == warp::http::Method::POST
                        && path.as_str() == "/v1/chat/completions"
                    {
                        platform_headers_filter
                            .lock()
                            .expect("platform headers")
                            .push((mode.unwrap_or_default(), equivalence));
                    }
                    warp::reply::json(&serde_json::json!({
                        "id": "platform-exact",
                        "source": "platform-exact",
                        "choices": []
                    }))
                },
            );
        let (platform_addr, platform_server) =
            crate::bind_ephemeral!(platform, ([127, 0, 0, 1], 0));
        let platform_task = tokio::spawn(platform_server);

        let local_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let local_calls_filter = local_calls.clone();
        let local = warp::any().map(move || {
            local_calls_filter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            warp::reply::json(&serde_json::json!({
                "id": "local-compatible",
                "source": "local-compatible",
                "choices": []
            }))
        });
        let (local_addr, local_server) =
            crate::bind_ephemeral!(local, ([127, 0, 0, 1], 0));
        let local_task = tokio::spawn(local_server);

        let mut config = default_config();
        config.account_device_api_key = "sk-platform-device".to_string();
        config.prefer_local_supply = true;
        config.endpoints = vec![Endpoint {
            server_id: String::new(),
            name: "platform".to_string(),
            base_url: format!("http://{platform_addr}"),
            supplier_ws_url: String::new(),
            supplier_quic_url: String::new(),
            enabled: true,
        }];
        config.channels = vec![local_model_channel(
            &["model-b"],
            &format!("http://{local_addr}/v1"),
        )];
        configure_model_compatibility_pair(&mut config, "model-a", "model-b");
        let shared = Arc::new(ProxyShared::from_config(
            normalize_config(config),
            Client::new(),
        ));

        let response = forward_with_failover(
            warp::http::Method::POST,
            "/v1/chat/completions",
            "",
            HeaderMap::new(),
            bytes::Bytes::from_static(br#"{"model":"model-a","messages":[]}"#),
            &shared,
        )
        .await
        .expect("platform exact response");
        let body = crate::test_body_bytes(response.into_body())
            .await
            .expect("platform body");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).expect("platform json")["source"],
            "platform-exact"
        );
        assert_eq!(
            platform_headers.lock().expect("platform headers").as_slice(),
            [("exact-only".to_string(), None)]
        );
        assert_eq!(
            local_calls.load(std::sync::atomic::Ordering::SeqCst),
            0
        );

        platform_task.abort();
        local_task.abort();
    }

    #[tokio::test]
    async fn local_route_preference_respects_fidelity_and_supply_order_after_login() {
        let platform_requests = Arc::new(StdMutex::new(Vec::<(String, String)>::new()));
        let platform_requests_filter = platform_requests.clone();
        let platform = warp::method()
            .and(warp::path::full())
            .and(warp::header::optional::<String>(
                PLATFORM_MODEL_ROUTE_MODE_HEADER,
            ))
            .and(warp::body::bytes())
            .map(
                move |method: warp::http::Method,
                      path: warp::path::FullPath,
                      mode: Option<String>,
                      body: bytes::Bytes| {
                    if method != warp::http::Method::POST
                        || path.as_str() != "/v1/chat/completions"
                    {
                        return warp::reply::with_status("ok", StatusCode::OK).into_response();
                    }
                    let model = serde_json::from_slice::<serde_json::Value>(&body)
                        .ok()
                        .and_then(|value| {
                            value
                                .get("model")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_string)
                        })
                        .unwrap_or_default();
                    let mode = mode.unwrap_or_default();
                    platform_requests_filter
                        .lock()
                        .expect("platform requests")
                        .push((model.clone(), mode.clone()));
                    if model == "model-fallback" {
                        let response = warp::reply::with_status(
                            warp::reply::json(&serde_json::json!({
                                "error": {"message": "no exact platform route"}
                            })),
                            StatusCode::SERVICE_UNAVAILABLE,
                        );
                        let response = warp::reply::with_header(
                            response,
                            PLATFORM_MODEL_ROUTE_MODE_APPLIED_HEADER,
                            mode,
                        );
                        let response = warp::reply::with_header(
                            response,
                            PLATFORM_UPSTREAM_ATTEMPTS_USED_HEADER,
                            "0",
                        );
                        return warp::reply::with_header(
                            response,
                            PLATFORM_MODEL_FALLBACK_SAFE_HEADER,
                            "1",
                        )
                        .into_response();
                    }
                    warp::reply::json(&serde_json::json!({
                        "id": "platform-exact",
                        "source": format!("platform:{model}"),
                        "choices": []
                    }))
                    .into_response()
                },
            );
        let (platform_addr, platform_server) =
            crate::bind_ephemeral!(platform, ([127, 0, 0, 1], 0));
        let platform_task = tokio::spawn(platform_server);

        let local_models = Arc::new(StdMutex::new(Vec::<String>::new()));
        let local_models_filter = local_models.clone();
        let local = warp::path::full().and(warp::body::bytes()).map(
            move |path: warp::path::FullPath, body: bytes::Bytes| {
                if path.as_str() == "/healthz" {
                    return warp::reply::with_status("ok", StatusCode::OK).into_response();
                }
                let model = serde_json::from_slice::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|value| {
                        value
                            .get("model")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_string)
                    })
                    .unwrap_or_default();
                local_models_filter
                    .lock()
                    .expect("local models")
                    .push(model);
                warp::reply::json(&serde_json::json!({
                    "id": "local",
                    "source": "local",
                    "choices": []
                }))
                .into_response()
            },
        );
        let (local_addr, local_server) =
            crate::bind_ephemeral!(local, ([127, 0, 0, 1], 0));
        let local_task = tokio::spawn(local_server);

        let mut config = default_config();
        config.account_device_api_key.clear();
        config.prefer_local_supply = true;
        config.endpoints = vec![Endpoint {
            server_id: String::new(),
            name: "platform".to_string(),
            base_url: format!("http://{platform_addr}"),
            supplier_ws_url: String::new(),
            supplier_quic_url: String::new(),
            enabled: true,
        }];
        config.channels = vec![local_model_channel(
            &["model-b"],
            &format!("http://{local_addr}/v1"),
        )];
        configure_model_compatibility_pair(&mut config, "model-a", "model-b");
        let profile_key = model_compatibility_profile_key("platform-1", "user-1")
            .expect("compatibility profile key");
        config
            .model_compatibility_profiles
            .get_mut(&profile_key)
            .expect("compatibility profile")
            .model_groups[0]
            .match_models
            .push("model-fallback".to_string());
        let config = normalize_config(config);
        let readiness = Arc::new(StdMutex::new(HashMap::from([(
            config.channels[0].id.clone(),
            true,
        )])));
        let platform_api_key = Arc::new(StdMutex::new(String::new()));
        let live_config = Arc::new(crate::config::LiveClientConfig::new(config.clone()));
        let shared = Arc::new(ProxyShared::with_platform_api_key(
            config,
            Client::new(),
            platform_api_key.clone(),
            live_config.clone(),
            readiness,
        ));

        for model in ["model-a", "model-b", "model-fallback"] {
            assert_eq!(
                forward_chat_json(&shared, model, "same-session").await["source"],
                "local"
            );
        }
        assert!(
            platform_requests
                .lock()
                .expect("platform requests")
                .is_empty()
        );

        *platform_api_key.lock().expect("platform key") = "device-key".to_string();
        assert_eq!(
            forward_chat_json(&shared, "model-a", "same-session").await["source"],
            "platform:model-a"
        );

        live_config
            .lock()
            .expect("live config")
            .prefer_local_supply = false;
        assert_eq!(
            forward_chat_json(&shared, "model-b", "same-session").await["source"],
            "platform:model-b"
        );

        live_config
            .lock()
            .expect("live config")
            .prefer_local_supply = true;
        assert_eq!(
            forward_chat_json(&shared, "model-fallback", "same-session").await["source"],
            "local"
        );
        assert_eq!(
            forward_chat_json(&shared, "model-fallback", "same-session").await["source"],
            "local"
        );

        assert_eq!(
            platform_requests
                .lock()
                .expect("platform requests")
                .as_slice(),
            [
                ("model-a".to_string(), "exact-only".to_string()),
                ("model-b".to_string(), "exact-only".to_string()),
                ("model-fallback".to_string(), "exact-only".to_string()),
                ("model-fallback".to_string(), "exact-only".to_string()),
            ]
        );
        assert_eq!(
            local_models.lock().expect("local models").as_slice(),
            ["model-b", "model-b", "model-b", "model-b", "model-b"]
        );

        platform_task.abort();
        local_task.abort();
    }

    #[tokio::test]
    async fn local_route_sticky_compatibility_yields_to_recovered_exact_routes() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let platform_exact_available = Arc::new(AtomicBool::new(false));
        let platform_available_filter = platform_exact_available.clone();
        let platform = warp::any().map(move || {
            if platform_available_filter.load(Ordering::SeqCst) {
                return warp::reply::json(&serde_json::json!({
                    "source": "platform-exact",
                    "choices": [{"finish_reason":"stop","message":{"role":"assistant","content":"ok"}}]
                }))
                .into_response();
            }
            let response = warp::reply::with_status(
                warp::reply::json(&serde_json::json!({"error": {"message": "no exact route"}})),
                StatusCode::SERVICE_UNAVAILABLE,
            );
            let response = warp::reply::with_header(
                response,
                PLATFORM_MODEL_ROUTE_MODE_APPLIED_HEADER,
                "exact-only",
            );
            let response = warp::reply::with_header(
                response,
                PLATFORM_UPSTREAM_ATTEMPTS_USED_HEADER,
                "0",
            );
            warp::reply::with_header(response, PLATFORM_MODEL_FALLBACK_SAFE_HEADER, "1")
                .into_response()
        });
        let (platform_addr, platform_server) = crate::bind_ephemeral!(platform, ([127, 0, 0, 1], 0));
        let platform_task = tokio::spawn(platform_server);

        let fail_local_exact = Arc::new(AtomicBool::new(false));
        let fail_local_filter = fail_local_exact.clone();
        let local = warp::body::json().map(move |body: serde_json::Value| {
            let model = body["model"].as_str().expect("model");
            if model == "model-a" && fail_local_filter.load(Ordering::SeqCst) {
                return warp::reply::with_status(
                    warp::reply::json(&serde_json::json!({"error": {"message": "temporary failure"}})),
                    StatusCode::SERVICE_UNAVAILABLE,
                )
                .into_response();
            }
            warp::reply::json(&serde_json::json!({
                "source": format!("local:{model}"),
                "choices": [{"finish_reason":"stop","message":{"role":"assistant","content":"ok"}}]
            }))
            .into_response()
        });
        let (local_addr, local_server) = crate::bind_ephemeral!(local, ([127, 0, 0, 1], 0));
        let local_task = tokio::spawn(local_server);
        let challenger = warp::any().map(|| {
            warp::reply::json(&serde_json::json!({
                "source": "challenger",
                "choices": [{"finish_reason":"stop","message":{"role":"assistant","content":"ok"}}]
            }))
        });
        let (challenger_addr, challenger_server) =
            crate::bind_ephemeral!(challenger, ([127, 0, 0, 1], 0));
        let challenger_task = tokio::spawn(challenger_server);

        for prefer_local in [true, false] {
            platform_exact_available.store(false, Ordering::SeqCst);
            fail_local_exact.store(false, Ordering::SeqCst);
            let mut config = default_config();
            config.prefer_local_supply = prefer_local;
            config.account_device_api_key = "test-device-key".to_string();
            config.endpoints = vec![Endpoint {
                server_id: String::new(),
                name: "platform".to_string(),
                base_url: format!("http://{platform_addr}"),
                supplier_ws_url: String::new(),
                supplier_quic_url: String::new(),
                enabled: true,
            }];
            config.channels = [
                ("sticky-challenger", "model-b", challenger_addr),
                ("sticky-primary", "model-b", local_addr),
                ("sticky-exact", "model-a", local_addr),
            ]
            .into_iter()
            .map(|(id, model, addr)| {
                let mut channel = local_model_channel(&[model], &format!("http://{addr}/v1"));
                channel.id = id.to_string();
                channel.node_id = format!("node-{id}");
                channel
            })
            .collect();
            configure_model_compatibility_pair(&mut config, "model-a", "model-b");
            let config = normalize_config(config);
            let readiness = Arc::new(StdMutex::new(HashMap::from([(
                "sticky-primary".to_string(),
                true,
            )])));
            let shared = Arc::new(ProxyShared::with_platform_api_key(
                config.clone(),
                Client::new(),
                Arc::new(StdMutex::new("test-device-key".to_string())),
                Arc::new(crate::config::LiveClientConfig::new(config)),
                readiness.clone(),
            ));
            assert_eq!(
                forward_chat_json(&shared, "model-a", "same-session").await["source"],
                "local:model-b"
            );

            // A newly ready, earlier-listed compatible channel must not steal
            // the established cache route within the compatibility stage.
            readiness.lock().unwrap().insert("sticky-challenger".to_string(), true);
            assert_eq!(
                forward_chat_json(&shared, "model-a", "same-session").await["source"],
                "local:model-b"
            );

            platform_exact_available.store(true, Ordering::SeqCst);
            assert_eq!(
                forward_chat_json(&shared, "model-a", "same-session").await["source"],
                "platform-exact"
            );

            platform_exact_available.store(false, Ordering::SeqCst);
            readiness.lock().unwrap().insert("sticky-challenger".to_string(), false);
            assert_eq!(
                forward_chat_json(&shared, "model-a", "same-session").await["source"],
                "local:model-b"
            );

            // Readiness changes without editing the configuration must still
            // restore exact-model priority over an existing compatible route.
            readiness.lock().unwrap().insert("sticky-exact".to_string(), true);
            assert_eq!(
                forward_chat_json(&shared, "model-a", "same-session").await["source"],
                "local:model-a"
            );

            // Exact-first does not disable safe fallback when that route fails.
            fail_local_exact.store(true, Ordering::SeqCst);
            assert_eq!(
                forward_chat_json(&shared, "model-a", "same-session").await["source"],
                "local:model-b"
            );
        }
        platform_task.abort();
        local_task.abort();
        challenger_task.abort();
    }

    #[tokio::test]
    async fn online_exact_insufficient_balance_falls_back_to_local_compatibility() {
        crate::client_toasts::clear_client_toast_notices();
        let platform_modes = Arc::new(StdMutex::new(Vec::<String>::new()));
        let platform_modes_filter = platform_modes.clone();
        let platform = warp::method()
            .and(warp::path::full())
            .and(warp::header::optional::<String>(
                PLATFORM_MODEL_ROUTE_MODE_HEADER,
            ))
            .map(
                move |method: warp::http::Method,
                      path: warp::path::FullPath,
                      mode: Option<String>| {
                    if method != warp::http::Method::POST
                        || path.as_str() != "/v1/chat/completions"
                    {
                        return warp::reply::with_status("ok", StatusCode::OK).into_response();
                    }
                    let mode = mode.unwrap_or_default();
                    platform_modes_filter
                        .lock()
                        .expect("platform modes")
                        .push(mode.clone());
                    let response = warp::reply::with_status(
                        warp::reply::json(&serde_json::json!({
                            "error": {
                                "message": "insufficient_balance: balance must be positive before a paid request",
                                "type": "invalid_request_error"
                            }
                        })),
                        StatusCode::PAYMENT_REQUIRED,
                    );
                    let response = warp::reply::with_header(
                        response,
                        PLATFORM_MODEL_ROUTE_MODE_APPLIED_HEADER,
                        mode,
                    );
                    let response = warp::reply::with_header(
                        response,
                        "X-Const-Error-Code",
                        "insufficient_balance",
                    );
                    let response = warp::reply::with_header(
                        response,
                        "X-Const-Suggested-Action",
                        "open_funds_topup",
                    );
                    let response = warp::reply::with_header(
                        response,
                        "X-Const-Topup-Available",
                        "true",
                    );
                    warp::reply::with_header(response, "X-Request-Id", "request-balance-1")
                        .into_response()
                },
            );
        let (platform_addr, platform_server) =
            crate::bind_ephemeral!(platform, ([127, 0, 0, 1], 0));
        let platform_task = tokio::spawn(platform_server);

        let local_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let local_calls_filter = local_calls.clone();
        let local = warp::path::full().map(move |path: warp::path::FullPath| {
            if path.as_str() != "/healthz" {
                local_calls_filter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            warp::reply::json(&serde_json::json!({
                "id": "local-compatible",
                "source": "local-compatible",
                "choices": []
            }))
        });
        let (local_addr, local_server) =
            crate::bind_ephemeral!(local, ([127, 0, 0, 1], 0));
        let local_task = tokio::spawn(local_server);

        let mut config = default_config();
        config.account_device_api_key = "sk-platform-device".to_string();
        config.prefer_local_supply = true;
        config.endpoints = vec![Endpoint {
            server_id: String::new(),
            name: "platform".to_string(),
            base_url: format!("http://{platform_addr}"),
            supplier_ws_url: String::new(),
            supplier_quic_url: String::new(),
            enabled: true,
        }];
        config.channels = vec![local_model_channel(
            &["model-b"],
            &format!("http://{local_addr}/v1"),
        )];
        configure_model_compatibility_pair(&mut config, "model-a", "model-b");
        let shared = Arc::new(ProxyShared::from_config(
            normalize_config(config),
            Client::new(),
        ));

        let response = forward_with_failover(
            warp::http::Method::POST,
            "/v1/chat/completions",
            "",
            HeaderMap::new(),
            bytes::Bytes::from_static(br#"{"model":"model-a","messages":[]}"#),
            &shared,
        )
        .await
        .expect("local compatibility response");
        let body = crate::test_body_bytes(response.into_body())
            .await
            .expect("local compatibility body");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).expect("local json")["source"],
            "local-compatible"
        );
        assert_eq!(
            platform_modes.lock().expect("platform modes").as_slice(),
            ["exact-only"]
        );
        assert_eq!(
            local_calls.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert!(crate::client_toasts::drain_client_toast_notices_inner().is_empty());

        crate::client_toasts::clear_client_toast_notices();

        let final_balance_response = warp::reply::with_header(
            warp::reply::with_header(
                warp::reply::with_header(
                    warp::reply::with_header(
                        warp::reply::with_status("balance required", StatusCode::PAYMENT_REQUIRED),
                        "X-Const-Error-Code",
                        "insufficient_balance",
                    ),
                    "X-Const-Suggested-Action",
                    "open_funds_topup",
                ),
                "X-Const-Topup-Available",
                "true",
            ),
            "X-Request-Id",
            "request-balance-final",
        )
        .into_response();
        crate::client_toasts::record_platform_toast(&final_balance_response);
        let toast_notices = crate::client_toasts::drain_client_toast_notices_inner();
        assert_eq!(toast_notices.len(), 1);
        let matching = serde_json::to_value(&toast_notices[0]).expect("serialize notice");
        assert_eq!(matching["code"], "insufficient_balance");
        assert_eq!(matching["context"], "request_blocked");
        assert!(matching["dedupeKey"]
            .as_str()
            .is_some_and(|key| key.starts_with("insufficient_balance:")));

        platform_task.abort();
        local_task.abort();
    }

    #[tokio::test]
    async fn final_failure_follows_actual_fallback_order_for_every_model_routing_switch() {
        crate::client_toasts::clear_client_toast_notices();
        let call_order = Arc::new(StdMutex::new(Vec::<String>::new()));
        let platform_order = call_order.clone();
        let platform = warp::method()
            .and(warp::path::full())
            .and(warp::header::optional::<String>(
                PLATFORM_MODEL_ROUTE_MODE_HEADER,
            ))
            .map(
                move |method: warp::http::Method,
                      path: warp::path::FullPath,
                      mode: Option<String>| {
                    if method != warp::http::Method::POST
                        || path.as_str() != "/v1/chat/completions"
                    {
                        return warp::reply::with_status("ok", StatusCode::OK).into_response();
                    }
                    platform_order
                        .lock()
                        .expect("call order")
                        .push(format!("platform:{}", mode.as_deref().unwrap_or("configured")));
                    let response = warp::reply::with_status(
                        warp::reply::json(&serde_json::json!({
                            "error": {
                                "type": "invalid_request_error",
                                "message": "platform-balance-final"
                            }
                        })),
                        StatusCode::PAYMENT_REQUIRED,
                    );
                    let response = warp::reply::with_header(
                        response,
                        PLATFORM_ERROR_CODE_HEADER,
                        "insufficient_balance",
                    );
                    if let Some(mode) = mode {
                        return warp::reply::with_header(
                            response,
                            PLATFORM_MODEL_ROUTE_MODE_APPLIED_HEADER,
                            mode,
                        )
                        .into_response();
                    }
                    response.into_response()
                },
            );
        let (platform_addr, platform_server) =
            crate::bind_ephemeral!(platform, ([127, 0, 0, 1], 0));
        let platform_task = tokio::spawn(platform_server);

        let local_order = call_order.clone();
        let local_successes_remaining = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let local_successes_filter = local_successes_remaining.clone();
        let local = warp::method()
            .and(warp::path::full())
            .and(warp::body::bytes())
            .map(move |method: warp::http::Method,
                       path: warp::path::FullPath,
                       body: bytes::Bytes| {
                if method == warp::http::Method::POST
                    && path.as_str() == "/v1/chat/completions"
                {
                    let model = serde_json::from_slice::<serde_json::Value>(&body)
                        .ok()
                        .and_then(|value| {
                            value
                                .get("model")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_string)
                        })
                        .unwrap_or_default();
                    local_order
                        .lock()
                        .expect("call order")
                        .push(format!("local:{model}"));
                    if local_successes_filter.swap(0, std::sync::atomic::Ordering::SeqCst) > 0 {
                        return warp::reply::json(&serde_json::json!({
                            "id": "local-success",
                            "source": "local-compatible"
                        }))
                        .into_response();
                    }
                    return warp::reply::with_status(
                        warp::reply::json(&serde_json::json!({
                            "error": {
                                "type": "concurrency_full",
                                "message": "local-capacity-final"
                            }
                        })),
                        StatusCode::TOO_MANY_REQUESTS,
                    )
                    .into_response();
                }
                warp::reply::with_status("ok", StatusCode::OK).into_response()
            });
        let (local_addr, local_server) =
            crate::bind_ephemeral!(local, ([127, 0, 0, 1], 0));
        let local_task = tokio::spawn(local_server);

        for allow_equivalence in [false, true] {
            for prefer_local in [false, true] {
                call_order.lock().expect("call order").clear();
                let mut config = default_config();
                config.account_device_api_key = "sk-platform-device".to_string();
                config.prefer_local_supply = prefer_local;
                config.allow_model_substitution = allow_equivalence;
                config.endpoints = vec![Endpoint {
                    server_id: String::new(),
                    name: "platform".to_string(),
                    base_url: format!("http://{platform_addr}"),
                    supplier_ws_url: String::new(),
                    supplier_quic_url: String::new(),
                    enabled: true,
                }];
                config.channels = vec![local_model_channel(
                    &["model-a"],
                    &format!("http://{local_addr}/v1"),
                )];
                if allow_equivalence {
                    configure_model_compatibility_pair(&mut config, "model-a", "model-b");
                }
                let shared = Arc::new(ProxyShared::from_config(
                    normalize_config(config),
                    Client::new(),
                ));

                let response = forward_with_failover(
                    warp::http::Method::POST,
                    "/v1/chat/completions",
                    "",
                    HeaderMap::new(),
                    bytes::Bytes::from_static(br#"{"model":"model-a","messages":[]}"#),
                    &shared,
                )
                .await
                .expect("final routed failure");
                let status = response.status();
                let body = crate::test_body_bytes(response.into_body())
                    .await
                    .expect("failure body");
                let body = String::from_utf8_lossy(&body);

                if prefer_local {
                    assert_eq!(status, StatusCode::PAYMENT_REQUIRED);
                    assert!(body.contains("platform-balance-final"));
                } else {
                    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
                    assert!(body.contains("local-capacity-final"));
                }
                // This 429 came from the mock HTTP upstream, after admission.
                // It gets one retry within its tier. The market 402 gets none.
                let expected = if prefer_local {
                    vec!["local:model-a", "local:model-a", "platform:exact-only"]
                } else {
                    vec!["platform:exact-only", "local:model-a", "local:model-a"]
                };
                assert_eq!(*call_order.lock().expect("call order"), expected);
            }
        }

        for prefer_local in [false, true] {
            call_order.lock().expect("call order").clear();
            let mut config = default_config();
            config.account_device_api_key = "sk-platform-device".to_string();
            config.prefer_local_supply = prefer_local;
            config.endpoints = vec![Endpoint {
                server_id: String::new(),
                name: "platform".to_string(),
                base_url: format!("http://{platform_addr}"),
                supplier_ws_url: String::new(),
                supplier_quic_url: String::new(),
                enabled: true,
            }];
            config.channels.clear();
            configure_model_compatibility_pair(&mut config, "model-a", "model-b");
            let shared = Arc::new(ProxyShared::from_config(
                normalize_config(config),
                Client::new(),
            ));

            let response = forward_with_failover(
                warp::http::Method::POST,
                "/v1/chat/completions",
                "",
                HeaderMap::new(),
                bytes::Bytes::from_static(br#"{"model":"model-a","messages":[]}"#),
                &shared,
            )
            .await
            .expect("platform balance without a local route");
            assert_eq!(response.status(), StatusCode::PAYMENT_REQUIRED);
            let body = crate::test_body_bytes(response.into_body())
                .await
                .expect("platform failure body");
            assert!(String::from_utf8_lossy(&body).contains("platform-balance-final"));
            assert_eq!(
                *call_order.lock().expect("call order"),
                vec!["platform:exact-only".to_string()]
            );
        }

        call_order.lock().expect("call order").clear();
        local_successes_remaining.store(1, std::sync::atomic::Ordering::SeqCst);
        let mut config = default_config();
        config.account_device_api_key = "sk-platform-device".to_string();
        config.prefer_local_supply = false;
        config.endpoints = vec![Endpoint {
            server_id: String::new(),
            name: "platform".to_string(),
            base_url: format!("http://{platform_addr}"),
            supplier_ws_url: String::new(),
            supplier_quic_url: String::new(),
            enabled: true,
        }];
        config.channels = vec![local_model_channel(
            &["model-b"],
            &format!("http://{local_addr}/v1"),
        )];
        configure_model_compatibility_pair(&mut config, "model-a", "model-b");
        let shared = Arc::new(ProxyShared::from_config(
            normalize_config(config),
            Client::new(),
        ));
        let sticky_body = bytes::Bytes::from_static(
            br#"{"model":"model-a","prompt_cache_key":"sticky-route","messages":[]}"#,
        );

        let response = forward_with_failover(
            warp::http::Method::POST,
            "/v1/chat/completions",
            "",
            HeaderMap::new(),
            sticky_body.clone(),
            &shared,
        )
        .await
        .expect("initial compatible local success");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            *call_order.lock().expect("call order"),
            vec![
                "platform:exact-only".to_string(),
                "local:model-b".to_string()
            ]
        );

        call_order.lock().expect("call order").clear();
        let response = forward_with_failover(
            warp::http::Method::POST,
            "/v1/chat/completions",
            "",
            HeaderMap::new(),
            sticky_body,
            &shared,
        )
        .await
        .expect("sticky local capacity failure");
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        let body = crate::test_body_bytes(response.into_body())
            .await
            .expect("sticky local failure body");
        assert!(String::from_utf8_lossy(&body).contains("local-capacity-final"));
        assert_eq!(
            *call_order.lock().expect("call order"),
            vec!["platform:exact-only", "local:model-b", "local:model-b"]
        );

        platform_task.abort();
        local_task.abort();
        crate::client_toasts::clear_client_toast_notices();
    }

    #[tokio::test]
    async fn local_concurrency_full_skips_the_same_account_and_preserves_platform_fallback_budget() {
        let platform_modes = Arc::new(StdMutex::new(Vec::<String>::new()));
        let platform_modes_filter = platform_modes.clone();
        let platform = warp::method()
            .and(warp::path::full())
            .and(warp::header::optional::<String>(
                PLATFORM_MODEL_ROUTE_MODE_HEADER,
            ))
            .map(move |method: warp::http::Method,
                       path: warp::path::FullPath,
                       mode: Option<String>| {
                if method != warp::http::Method::POST || path.as_str() != "/v1/responses" {
                    return warp::reply::with_status("ok", StatusCode::OK).into_response();
                }
                let mode = mode.unwrap_or_default();
                platform_modes_filter
                    .lock()
                    .expect("platform modes")
                    .push(mode.clone());
                if mode == "compatible-only" {
                    return warp::reply::json(&serde_json::json!({
                        "id": "platform-compatible",
                        "source": "platform-compatible"
                    }))
                    .into_response();
                }
                let response = warp::reply::with_status(
                    warp::reply::json(&serde_json::json!({
                        "error": {"message": "no exact platform route"}
                    })),
                    StatusCode::SERVICE_UNAVAILABLE,
                );
                let response = warp::reply::with_header(
                    response,
                    PLATFORM_MODEL_ROUTE_MODE_APPLIED_HEADER,
                    mode,
                );
                let response = warp::reply::with_header(
                    response,
                    PLATFORM_MODEL_FALLBACK_SAFE_HEADER,
                    "1",
                );
                warp::reply::with_header(response, PLATFORM_UPSTREAM_ATTEMPTS_USED_HEADER, "1")
                    .into_response()
            });
        let (platform_addr, platform_server) =
            crate::bind_ephemeral!(platform, ([127, 0, 0, 1], 0));
        let platform_task = tokio::spawn(platform_server);

        let request_body =
            br#"{"model":"model-a","input":"hello","store":false}"#;
        let mut channels = Vec::new();
        let mut held_capacity = Vec::new();
        for index in 0..4 {
            let mut channel = openai_subscription_channel(&["model-a", "model-b"]);
            channel.id = format!("safety-proxy-capacity-fallback-{index}");
            channel.node_id = format!("node-{}", channel.id);
            channel.v2.max_concurrency = 1;
            channel.subscription.rpm_limit = 0;
            channel.v2.quota_reserve_percent = 0;
            held_capacity.push(subscription_safety_enter(
                &supplier_from_channel(&channel),
                std::str::from_utf8(request_body).expect("request body"),
            ).expect("reserve each local subscription slot"));
            channels.push(channel);
        }

        let mut config = default_config();
        config.account_device_api_key = "sk-platform-device".to_string();
        config.prefer_local_supply = true;
        config.endpoints = vec![Endpoint {
            server_id: String::new(),
            name: "platform".to_string(),
            base_url: format!("http://{platform_addr}"),
            supplier_ws_url: String::new(),
            supplier_quic_url: String::new(),
            enabled: true,
        }];
        config.channels = channels;
        configure_model_compatibility_pair(&mut config, "model-a", "model-b");
        let shared = Arc::new(ProxyShared::from_config(
            normalize_config(config),
            Client::new(),
        ));

        let response = forward_with_failover(
            warp::http::Method::POST,
            "/v1/responses",
            "",
            HeaderMap::new(),
            bytes::Bytes::from_static(request_body),
            &shared,
        )
        .await
        .expect("platform compatibility fallback");
        assert_eq!(response.status(), StatusCode::OK);
        let body = crate::test_body_bytes(response.into_body())
            .await
            .expect("platform response body");
        let body: serde_json::Value =
            serde_json::from_slice(&body).expect("platform response JSON");
        assert_eq!(body["source"], "platform-compatible");
        assert_eq!(
            platform_modes.lock().expect("platform modes").as_slice(),
            ["exact-only", "compatible-only"]
        );

        platform_task.abort();
    }

    #[tokio::test]
    async fn local_api_capacity_rejections_reach_the_fourth_channel_without_harming_health() {
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let received = requests.clone();
        let upstream = warp::any().map(move || {
            received.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            warp::reply::json(&serde_json::json!({"source": "fourth-channel"}))
        });
        let (address, server) = crate::bind_ephemeral!(upstream, ([127, 0, 0, 1], 0));
        let task = tokio::spawn(server);
        let mut config = default_config();
        config.account_device_api_key.clear();
        config.endpoints.clear();
        config.prefer_local_supply = true;
        config.channels.clear();
        let mut held = Vec::new();
        for index in 0..4 {
            let mut channel = local_model_channel(&["model-a"], &format!("http://{address}/v1"));
            channel.id = format!("api-capacity-fallback-{index}");
            channel.v2.max_concurrency = 1;
            if index < 3 {
                held.push(crate::channel_concurrency::Guard::acquire(&channel.id, 1).unwrap());
            }
            config.channels.push(channel);
        }
        let shared = Arc::new(ProxyShared::from_config(normalize_config(config), Client::new()));
        let response = forward_with_failover(
            warp::http::Method::POST, "/v1/chat/completions", "", HeaderMap::new(),
            bytes::Bytes::from_static(br#"{"model":"model-a","messages":[]}"#), &shared,
        ).await.expect("capacity fallback");
        assert_eq!(response.status(), StatusCode::OK);
        let body = crate::test_body_bytes(response.into_body()).await.unwrap();
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&body).unwrap()["source"], "fourth-channel");
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
        let ready = shared.ready_local_channel_ids();
        for index in 0..3 {
            assert!(ready.contains(&format!("api-capacity-fallback-{index}")), "busy is not unhealthy");
        }
        assert_eq!(crate::channel_concurrency::current("api-capacity-fallback-3"), 0);
        let _last_slot = crate::channel_concurrency::Guard::acquire("api-capacity-fallback-3", 1).unwrap();
        let error = tokio::time::timeout(std::time::Duration::from_secs(2), forward_with_failover(
            warp::http::Method::POST, "/v1/chat/completions", "", HeaderMap::new(),
            bytes::Bytes::from_static(br#"{"model":"model-a","messages":[]}"#), &shared,
        )).await.expect("an all-full pool must terminate").unwrap_err();
        assert_eq!(proxy_execution_error_response(&error).status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1, "all-full pool must not dispatch");
        task.abort();
    }

    #[test]
    fn local_capacity_budget_exemption_requires_pre_dispatch_proof() {
        let local = crate::supplier::subscription_structured_error_response(
            429, "concurrency_full", "local capacity full", 1, 0,
        );
        for upstream_attempted in [None, Some(false), Some(true)] {
            let mut payload = local.clone();
            if let Some(attempted) = upstream_attempted {
                payload.get_mut(crate::supplier::EXECUTION_EVIDENCE_FIELD).unwrap()["upstream_attempted"] = attempted.into();
            } else {
                payload.remove(crate::supplier::EXECUTION_EVIDENCE_FIELD);
            }
            let mut response = error_response(StatusCode::TOO_MANY_REQUESTS, "full");
            attach_local_model_failure_evidence(&mut response, &payload);
            assert_eq!(response.extensions().get::<LocalAdmissionFailure>(), Some(&LocalAdmissionFailure::ConcurrencyFull {
                before_dispatch: upstream_attempted == Some(false),
            }));
        }
        let error = crate::supplier::channel_concurrency_failure();
        assert_eq!(local_execution_error_retry_scope(&error, false, "/v1/responses"), LocalRouteRetryScope::AdmissionCapacity);
        assert_eq!(local_execution_error_retry_scope(&error, true, "/v1/responses"), LocalRouteRetryScope::None);
    }

    #[tokio::test]
    async fn cyber_policy_falls_back_locally_without_reentering_platform() {
        let platform_modes = Arc::new(StdMutex::new(Vec::<String>::new()));
        let platform_modes_filter = platform_modes.clone();
        let platform = warp::method()
            .and(warp::path::full())
            .and(warp::header::optional::<String>(
                PLATFORM_MODEL_ROUTE_MODE_HEADER,
            ))
            .map(
                move |method: warp::http::Method,
                      path: warp::path::FullPath,
                      mode: Option<String>| {
                    if method != warp::http::Method::POST
                        || path.as_str() != "/v1/chat/completions"
                    {
                        return warp::reply::with_status("ok", StatusCode::OK).into_response();
                    }
                    let mode = mode.unwrap_or_default();
                    platform_modes_filter
                        .lock()
                        .expect("platform modes")
                        .push(mode.clone());
                    let response = warp::reply::with_status(
                        warp::reply::json(&serde_json::json!({
                            "error": {"code": "cyber_policy", "message": "blocked"}
                        })),
                        StatusCode::BAD_GATEWAY,
                    );
                    let response = warp::reply::with_header(
                        response,
                        PLATFORM_MODEL_ROUTE_MODE_APPLIED_HEADER,
                        mode,
                    );
                    let response = warp::reply::with_header(
                        response,
                        PLATFORM_MODEL_FALLBACK_SCOPE_HEADER,
                        PLATFORM_MODEL_FALLBACK_SCOPE_LOCAL_ONLY,
                    );
                    warp::reply::with_header(response, PLATFORM_ERROR_CODE_HEADER, "cyber_policy")
                        .into_response()
                },
            );
        let (platform_addr, platform_server) =
            crate::bind_ephemeral!(platform, ([127, 0, 0, 1], 0));
        let platform_task = tokio::spawn(platform_server);

        let local_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let local_calls_filter = local_calls.clone();
        let local = warp::path::full().map(move |path: warp::path::FullPath| {
            if path.as_str() != "/healthz" {
                local_calls_filter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            warp::reply::json(&serde_json::json!({
                "id": "local-policy-fallback",
                "source": "local-policy-fallback",
                "choices": []
            }))
        });
        let (local_addr, local_server) =
            crate::bind_ephemeral!(local, ([127, 0, 0, 1], 0));
        let local_task = tokio::spawn(local_server);

        let mut config = default_config();
        config.account_device_api_key = "sk-platform-device".to_string();
        config.prefer_local_supply = false;
        config.endpoints = vec![
            Endpoint {
                server_id: String::new(),
                name: "platform-a".to_string(),
                base_url: format!("http://{platform_addr}"),
                supplier_ws_url: String::new(),
                supplier_quic_url: String::new(),
                enabled: true,
            },
            Endpoint {
                server_id: String::new(),
                name: "platform-b".to_string(),
                base_url: format!("http://{platform_addr}"),
                supplier_ws_url: String::new(),
                supplier_quic_url: String::new(),
                enabled: true,
            },
        ];
        config.channels = vec![local_model_channel(
            &["model-b"],
            &format!("http://{local_addr}/v1"),
        )];
        configure_model_compatibility_pair(&mut config, "model-a", "model-b");
        let shared = Arc::new(ProxyShared::from_config(
            normalize_config(config.clone()),
            Client::new(),
        ));

        let response = forward_with_failover(
            warp::http::Method::POST,
            "/v1/chat/completions",
            "",
            HeaderMap::new(),
            bytes::Bytes::from_static(br#"{"model":"model-a","messages":[]}"#),
            &shared,
        )
        .await
        .expect("local-only fallback response");
        let body = crate::test_body_bytes(response.into_body())
            .await
            .expect("local-only fallback body");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).expect("local JSON")["source"],
            "local-policy-fallback"
        );
        assert_eq!(
            platform_modes.lock().expect("platform modes").as_slice(),
            ["exact-only"]
        );
        assert_eq!(local_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        config.channels.clear();
        let no_local = Arc::new(ProxyShared::from_config(normalize_config(config), Client::new()));
        let response = forward_with_failover(
            warp::http::Method::POST,
            "/v1/chat/completions",
            "",
            HeaderMap::new(),
            bytes::Bytes::from_static(br#"{"model":"model-a","messages":[]}"#),
            &no_local,
        )
        .await
        .expect("original policy response");
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = crate::test_body_bytes(response.into_body())
            .await
            .expect("policy response body");
        assert!(String::from_utf8_lossy(&body).contains("cyber_policy"));
        assert_eq!(
            platform_modes.lock().expect("platform modes").as_slice(),
            ["exact-only", "exact-only"]
        );

        platform_task.abort();
        local_task.abort();
    }

    #[tokio::test]
    async fn claude_never_receives_intermediate_balance_error_when_local_compatibility_succeeds() {
        crate::client_toasts::clear_client_toast_notices();
        let platform_modes = Arc::new(StdMutex::new(Vec::<String>::new()));
        let platform_modes_filter = platform_modes.clone();
        let platform = warp::method()
            .and(warp::path::full())
            .and(warp::header::optional::<String>(
                PLATFORM_MODEL_ROUTE_MODE_HEADER,
            ))
            .map(
                move |method: warp::http::Method,
                      path: warp::path::FullPath,
                      mode: Option<String>| {
                    if method == warp::http::Method::POST
                        && path.as_str() == "/anthropic/v1/messages"
                    {
                        let mode = mode.unwrap_or_default();
                        platform_modes_filter
                            .lock()
                            .expect("platform modes")
                            .push(mode.clone());
                        let response = warp::reply::with_header(
                            warp::reply::with_status(
                                warp::reply::json(&serde_json::json!({
                                    "error": {
                                        "type": "invalid_request_error",
                                        "message": "insufficient_balance"
                                    }
                                })),
                                StatusCode::PAYMENT_REQUIRED,
                            ),
                            PLATFORM_MODEL_ROUTE_MODE_APPLIED_HEADER,
                            mode,
                        );
                        return warp::reply::with_header(
                            response,
                            "X-Const-Error-Code",
                            "insufficient_balance",
                        )
                        .into_response();
                    }
                    warp::reply::with_status("not found", StatusCode::NOT_FOUND).into_response()
                },
            );
        let (platform_addr, platform_server) =
            crate::bind_ephemeral!(platform, ([127, 0, 0, 1], 0));
        let platform_task = tokio::spawn(platform_server);

        let local_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let local_calls_filter = local_calls.clone();
        let local = warp::path::full().map(move |path: warp::path::FullPath| {
            if path.as_str() == "/v1/chat/completions" {
                local_calls_filter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return warp::reply::json(&serde_json::json!({
                    "id": "chatcmpl-local",
                    "model": "gpt-local",
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": "local answer"},
                        "finish_reason": "stop"
                    }],
                    "usage": {"prompt_tokens": 8, "completion_tokens": 2, "total_tokens": 10}
                }))
                .into_response();
            }
            warp::reply::with_status("not found", StatusCode::NOT_FOUND).into_response()
        });
        let (local_addr, local_server) =
            crate::bind_ephemeral!(local, ([127, 0, 0, 1], 0));
        let local_task = tokio::spawn(local_server);

        for prefer_local in [false, true] {
            let mut config = default_config();
            config.account_device_api_key = "sk-platform-device".to_string();
            config.prefer_local_supply = prefer_local;
            config.endpoints = vec![Endpoint {
                server_id: String::new(),
                name: "platform".to_string(),
                base_url: format!("http://{platform_addr}"),
                supplier_ws_url: String::new(),
                supplier_quic_url: String::new(),
                enabled: true,
            }];
            config.channels = vec![local_model_channel(
                &["gpt-local"],
                &format!("http://{local_addr}/v1"),
            )];
            configure_model_compatibility_pair(&mut config, "claude-opus-5", "gpt-local");
            let shared = Arc::new(ProxyShared::from_config(
                normalize_config(config),
                Client::new(),
            ));

            let response = forward_with_failover(
                warp::http::Method::POST,
                "/anthropic/v1/messages",
                "beta=true",
                HeaderMap::new(),
                bytes::Bytes::from_static(
                    br#"{"model":"claude-opus-5","max_tokens":64,"messages":[{"role":"user","content":"hello"}]}"#,
                ),
                &shared,
            )
            .await
            .expect("Claude local compatibility response");
            assert_eq!(response.status(), StatusCode::OK);
            let body = crate::test_body_bytes(response.into_body())
                .await
                .expect("Claude response body");
            let body: serde_json::Value = serde_json::from_slice(&body).expect("Claude JSON");
            assert_eq!(body["type"], "message");
            assert_eq!(body["content"][0]["text"], "local answer");
            assert!(crate::client_toasts::drain_client_toast_notices_inner().is_empty());
        }

        assert_eq!(local_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(
            platform_modes.lock().expect("platform modes").as_slice(),
            ["exact-only", "exact-only"]
        );

        platform_task.abort();
        local_task.abort();
    }

    #[tokio::test]
    async fn explicit_unsafe_platform_failure_is_not_replayed_on_another_route() {
        let first_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let first_calls_filter = first_calls.clone();
        let first_platform = warp::method().and(warp::path::full()).map(
            move |method: warp::http::Method, path: warp::path::FullPath| {
                if method == warp::http::Method::POST
                    && path.as_str() == "/v1/chat/completions"
                {
                    first_calls_filter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                warp::reply::with_header(
                    warp::reply::with_status(
                        "upstream outcome is ambiguous",
                        StatusCode::SERVICE_UNAVAILABLE,
                    ),
                    PLATFORM_MODEL_ROUTE_MODE_APPLIED_HEADER,
                    "exact-only",
                )
            },
        );
        let (first_addr, first_server) =
            crate::bind_ephemeral!(first_platform, ([127, 0, 0, 1], 0));
        let first_task = tokio::spawn(first_server);

        let second_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let second_calls_filter = second_calls.clone();
        let second_platform = warp::method().and(warp::path::full()).map(
            move |method: warp::http::Method, path: warp::path::FullPath| {
                if method == warp::http::Method::POST
                    && path.as_str() == "/v1/chat/completions"
                {
                    second_calls_filter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                warp::reply::json(&serde_json::json!({"source": "second-platform"}))
            },
        );
        let (second_addr, second_server) =
            crate::bind_ephemeral!(second_platform, ([127, 0, 0, 1], 0));
        let second_task = tokio::spawn(second_server);

        let local_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let local_calls_filter = local_calls.clone();
        let local = warp::method().and(warp::path::full()).map(
            move |method: warp::http::Method, path: warp::path::FullPath| {
                if method == warp::http::Method::POST
                    && path.as_str() == "/v1/chat/completions"
                {
                    local_calls_filter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                warp::reply::json(&serde_json::json!({"source": "local-compatible"}))
            },
        );
        let (local_addr, local_server) =
            crate::bind_ephemeral!(local, ([127, 0, 0, 1], 0));
        let local_task = tokio::spawn(local_server);

        let mut config = default_config();
        config.account_device_api_key = "sk-platform-device".to_string();
        config.prefer_local_supply = true;
        config.endpoints = vec![
            Endpoint {
                server_id: String::new(),
                name: "first-platform".to_string(),
                base_url: format!("http://{first_addr}"),
                supplier_ws_url: String::new(),
                supplier_quic_url: String::new(),
                enabled: true,
            },
            Endpoint {
                server_id: String::new(),
                name: "second-platform".to_string(),
                base_url: format!("http://{second_addr}"),
                supplier_ws_url: String::new(),
                supplier_quic_url: String::new(),
                enabled: true,
            },
        ];
        config.channels = vec![local_model_channel(
            &["model-b"],
            &format!("http://{local_addr}/v1"),
        )];
        configure_model_compatibility_pair(&mut config, "model-a", "model-b");
        let shared = Arc::new(ProxyShared::from_config(
            normalize_config(config),
            Client::new(),
        ));

        let response = forward_with_failover(
            warp::http::Method::POST,
            "/v1/chat/completions",
            "",
            HeaderMap::new(),
            bytes::Bytes::from_static(br#"{"model":"model-a","messages":[]}"#),
            &shared,
        )
        .await
        .expect("explicit unsafe platform response");
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(first_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(second_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(local_calls.load(std::sync::atomic::Ordering::SeqCst), 0);

        first_task.abort();
        second_task.abort();
        local_task.abort();
    }

    #[tokio::test]
    async fn local_preference_routes_exact_scopes_before_compatibility_scopes() {
        let sequence = Arc::new(StdMutex::new(Vec::<String>::new()));
        let platform_sequence = sequence.clone();
        let platform = warp::method()
            .and(warp::path::full())
            .and(warp::header::optional::<String>(
                PLATFORM_MODEL_ROUTE_MODE_HEADER,
            ))
            .and(warp::header::optional::<String>(
                "x-const-api-allow-model-equivalence",
            ))
            .and(warp::header::optional::<String>(
                PLATFORM_UPSTREAM_ATTEMPT_BUDGET_HEADER,
            ))
            .map(
                move |method: warp::http::Method,
                      path: warp::path::FullPath,
                      mode: Option<String>,
                      equivalence: Option<String>,
                      budget: Option<String>| {
                    if method != warp::http::Method::POST
                        || path.as_str() != "/v1/chat/completions"
                    {
                        return warp::reply::with_status("ok", StatusCode::OK).into_response();
                    }
                    let mode = mode.unwrap_or_default();
                    platform_sequence
                        .lock()
                        .expect("route sequence")
                        .push(format!(
                            "platform:{mode}:{}:budget={}",
                            equivalence.as_deref().unwrap_or("off"),
                            budget.as_deref().unwrap_or("missing")
                        ));
                    if mode == "exact-only" {
                        let response = warp::reply::with_status(
                            warp::reply::json(&serde_json::json!({
                                "error": {"message": "no exact platform route"}
                            })),
                            StatusCode::SERVICE_UNAVAILABLE,
                        );
                        let response = warp::reply::with_header(
                            response,
                            PLATFORM_MODEL_ROUTE_MODE_APPLIED_HEADER,
                            "exact-only",
                        );
                        let response = warp::reply::with_header(
                            response,
                            PLATFORM_UPSTREAM_ATTEMPTS_USED_HEADER,
                            "0",
                        );
                        return warp::reply::with_header(
                            response,
                            PLATFORM_MODEL_FALLBACK_SAFE_HEADER,
                            "1",
                        )
                        .into_response();
                    }
                    warp::reply::with_header(
                        warp::reply::json(&serde_json::json!({
                            "id": "platform-compatible",
                            "source": "platform-compatible",
                            "choices": []
                        })),
                        PLATFORM_MODEL_ROUTE_MODE_APPLIED_HEADER,
                        "compatible-only",
                    )
                    .into_response()
                },
            );
        let (platform_addr, platform_server) =
            crate::bind_ephemeral!(platform, ([127, 0, 0, 1], 0));
        let platform_task = tokio::spawn(platform_server);

        let exact_sequence = sequence.clone();
        let exact_local = warp::path::full().map(move |path: warp::path::FullPath| {
            if path.as_str() != "/healthz" {
                exact_sequence
                    .lock()
                    .expect("route sequence")
                    .push("local:exact".to_string());
            }
            warp::reply::with_status("exact local unavailable", StatusCode::SERVICE_UNAVAILABLE)
        });
        let (exact_addr, exact_server) =
            crate::bind_ephemeral!(exact_local, ([127, 0, 0, 1], 0));
        let exact_task = tokio::spawn(exact_server);

        let compatible_sequence = sequence.clone();
        let compatible_local = warp::path::full().map(move |path: warp::path::FullPath| {
            if path.as_str() != "/healthz" {
                compatible_sequence
                    .lock()
                    .expect("route sequence")
                    .push("local:compatible".to_string());
            }
            warp::reply::with_status(
                "compatible local unavailable",
                StatusCode::SERVICE_UNAVAILABLE,
            )
        });
        let (compatible_addr, compatible_server) =
            crate::bind_ephemeral!(compatible_local, ([127, 0, 0, 1], 0));
        let compatible_task = tokio::spawn(compatible_server);

        let mut exact_channel = local_model_channel(
            &["model-a"],
            &format!("http://{exact_addr}/v1"),
        );
        exact_channel.id = "local-exact".to_string();
        exact_channel.node_id = "node-local-exact".to_string();
        let mut compatible_channel = local_model_channel(
            &["model-b"],
            &format!("http://{compatible_addr}/v1"),
        );
        compatible_channel.id = "local-compatible".to_string();
        compatible_channel.node_id = "node-local-compatible".to_string();

        let mut config = default_config();
        config.account_device_api_key = "sk-platform-device".to_string();
        config.prefer_local_supply = true;
        config.endpoints = vec![Endpoint {
            server_id: String::new(),
            name: "platform".to_string(),
            base_url: format!("http://{platform_addr}"),
            supplier_ws_url: String::new(),
            supplier_quic_url: String::new(),
            enabled: true,
        }];
        config.channels = vec![exact_channel, compatible_channel];
        configure_model_compatibility_pair(&mut config, "model-a", "model-b");
        let shared = Arc::new(ProxyShared::from_config(
            normalize_config(config),
            Client::new(),
        ));

        let response = forward_with_failover(
            warp::http::Method::POST,
            "/v1/chat/completions",
            "",
            HeaderMap::new(),
            bytes::Bytes::from_static(br#"{"model":"model-a","messages":[]}"#),
            &shared,
        )
        .await
        .expect("compatible platform response");
        let body = crate::test_body_bytes(response.into_body())
            .await
            .expect("compatible platform body");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).expect("platform json")["source"],
            "platform-compatible"
        );
        assert_eq!(
            sequence.lock().expect("route sequence").as_slice(),
            [
                "local:exact",
                "platform:exact-only:off:budget=2",
                "local:compatible",
                "platform:compatible-only:1:budget=1",
            ]
        );

        platform_task.abort();
        exact_task.abort();
        compatible_task.abort();
    }

    #[tokio::test]
    async fn local_provider_failure_degrades_only_failed_model_and_keeps_successful_route() {
        let sequence = Arc::new(StdMutex::new(Vec::<String>::new()));
        let sequence_filter = sequence.clone();
        let upstream = warp::path::full()
            .and(warp::body::bytes())
            .map(move |path: warp::path::FullPath, body: bytes::Bytes| {
                if path.as_str() == "/healthz" {
                    return warp::reply::with_status("ok", StatusCode::OK).into_response();
                }
                let model = serde_json::from_slice::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|value| value.get("model").and_then(|model| model.as_str()).map(str::to_string))
                    .unwrap_or_default();
                sequence_filter
                    .lock()
                    .expect("model sequence")
                    .push(model.clone());
                if model == "model-b" {
                    return warp::reply::with_status(
                        warp::reply::json(&serde_json::json!({
                            "error": {
                                "code": 503,
                                "message": "Service temporarily unavailable",
                                "status": "UNAVAILABLE"
                            }
                        })),
                        StatusCode::SERVICE_UNAVAILABLE,
                    )
                    .into_response();
                }
                warp::reply::json(&serde_json::json!({
                    "id": "fallback-success",
                    "source": model,
                    "choices": []
                }))
                .into_response()
            });
        let (upstream_addr, upstream_server) =
            crate::bind_ephemeral!(upstream, ([127, 0, 0, 1], 0));
        let upstream_task = tokio::spawn(upstream_server);

        let mut config = default_config();
        config.account_device_api_key.clear();
        config.prefer_local_supply = true;
        config.endpoints.clear();
        config.channels = vec![local_model_channel(
            &["model-b", "model-c"],
            &format!("http://{upstream_addr}/v1"),
        )];
        configure_model_compatibility_pair(&mut config, "model-a", "model-b");
        let profile_key = model_compatibility_profile_key("platform-1", "user-1")
            .expect("compatibility profile key");
        let group = &mut config
            .model_compatibility_profiles
            .get_mut(&profile_key)
            .expect("compatibility profile")
            .model_groups[0];
        group.models.push("model-c".to_string());
        group.match_models.push("model-c".to_string());
        let config = normalize_config(config);
        assert_eq!(
            crate::model_compatibility::model_compatibility_candidates(&config, "model-a"),
            ["model-b", "model-c"]
        );
        let shared = Arc::new(ProxyShared::from_config(config, Client::new()));
        let request_body = bytes::Bytes::from_static(
            br#"{"model":"model-a","prompt_cache_key":"same-session","messages":[]}"#,
        );

        for _ in 0..2 {
            let response = forward_with_failover(
                warp::http::Method::POST,
                "/v1/chat/completions",
                "",
                HeaderMap::new(),
                request_body.clone(),
                &shared,
            )
            .await
            .expect("local compatible response");
            assert_eq!(response.status(), StatusCode::OK);
        }

        assert_eq!(
            sequence.lock().expect("model sequence").as_slice(),
            ["model-b", "model-c", "model-c"]
        );
        let failed_key = crate::supplier::model_quota_route_key("local-models", "model-b");
        {
            let routes = shared.local_model_quota_routes.lock().expect("model health");
            assert_eq!(routes[&failed_key].runtime_failure_count, 1);
            let successful_key = crate::supplier::model_quota_route_key("local-models", "model-c");
            assert!(!routes.get(&successful_key).is_some_and(|route| route.has_runtime_failure()),
                "one model's 503 must not degrade another model on the same channel");
        }
        assert_eq!(
            shared
                .local_channel_readiness
                .lock()
                .expect("channel readiness")
                .get("local-models"),
            Some(&true)
        );

        upstream_task.abort();
    }

    #[tokio::test]
    async fn local_ten_channels_retry_only_short_rejections_before_failover() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let all_fail = Arc::new(AtomicBool::new(false));
        let fail = all_fail.clone();
        let calls = Arc::new(StdMutex::new(Vec::new()));
        let seen = calls.clone();
        let upstream = warp::path::param::<usize>().and(warp::path::tail())
            .and(warp::body::bytes()).map(move |index: usize, _: warp::path::Tail, _: bytes::Bytes| {
                seen.lock().unwrap().push(index);
                let (status, code) = match index % 4 { 0 => (402, "insufficient_quota"), 1 => (429, "rate_limit_error"), 2 => (503, "model_capacity_exhausted"), _ => (429, "FreeUsageLimitError") };
                if index == 9 && !fail.load(Ordering::SeqCst) {
                    warp::reply::json(&serde_json::json!({"source":"tenth-channel"})).into_response()
                } else {
                    let message = if code == "FreeUsageLimitError" { "Free models work in OpenCode (https://opencode.ai)" } else { "rejected" };
                    warp::reply::with_status(warp::reply::json(&serde_json::json!({"error":{"code":code,"message":message}})), StatusCode::from_u16(status).unwrap()).into_response()
                }
            });
        let (address, server) = crate::bind_ephemeral!(upstream, ([127,0,0,1],0));
        let task = tokio::spawn(server);
        let mut cfg = default_config();
        cfg.account_device_api_key.clear(); cfg.endpoints.clear(); cfg.prefer_local_supply = true;
        cfg.channels = (0..10).map(|index| {
            let mut channel = local_model_channel(&["model-a"], &format!("http://{address}/{index}/v1"));
            channel.id = format!("ten-failover-{index}"); channel.v2.local_priority = Some(index+1); channel
        }).collect();
        for exhausted in [false, true] {
            all_fail.store(exhausted, Ordering::SeqCst); calls.lock().unwrap().clear();
            let shared = Arc::new(ProxyShared::from_config(normalize_config(cfg.clone()), Client::new()));
            let response = tokio::time::timeout(Duration::from_secs(6), forward_with_failover(
                warp::http::Method::POST, "/v1/chat/completions", "", HeaderMap::new(),
                bytes::Bytes::from_static(br#"{"model":"model-a","messages":[]}"#), &shared)).await.unwrap().unwrap();
            assert_eq!(response.status(), if exhausted { StatusCode::TOO_MANY_REQUESTS } else { StatusCode::OK });
            let mut expected = vec![0, 1, 1, 2, 2, 3, 4, 5, 5, 6, 6, 7, 8, 9];
            if exhausted { expected.push(9); }
            assert_eq!(*calls.lock().unwrap(), expected, "retry within a candidate, never revisit it");
            assert_eq!(shared.local_channel_readiness.lock().unwrap().get("ten-failover-3"), Some(&true), "a rejected free model must not disable paid models on the channel");
        }
        task.abort();
    }

    #[tokio::test]
    async fn local_unknown_failure_never_exceeds_three_upstream_dispatches() {
        let sequence = Arc::new(StdMutex::new(Vec::<String>::new()));
        let sequence_filter = sequence.clone();
        let upstream = warp::body::bytes().map(move |body: bytes::Bytes| {
            let model = serde_json::from_slice::<serde_json::Value>(&body)
                .ok()
                .and_then(|value| value.get("model").and_then(|model| model.as_str()).map(str::to_string))
                .unwrap_or_default();
            sequence_filter
                .lock()
                .expect("model sequence")
                .push(model.clone());
            warp::reply::with_status(
                warp::reply::json(&serde_json::json!({
                    "error": {
                        "code": 503,
                        "message": "temporary server failure"
                    }
                })),
                StatusCode::SERVICE_UNAVAILABLE,
            )
        });
        let (upstream_addr, upstream_server) =
            crate::bind_ephemeral!(upstream, ([127, 0, 0, 1], 0));
        let upstream_task = tokio::spawn(upstream_server);

        let models = ["model-b", "model-c", "model-d", "model-e"];
        let mut config = default_config();
        config.account_device_api_key.clear();
        config.prefer_local_supply = true;
        config.endpoints.clear();
        config.channels = vec![local_model_channel(
            &models,
            &format!("http://{upstream_addr}/v1"),
        )];
        configure_model_compatibility_pair(&mut config, "model-a", "model-b");
        let profile_key = model_compatibility_profile_key("platform-1", "user-1")
            .expect("compatibility profile key");
        let group = &mut config
            .model_compatibility_profiles
            .get_mut(&profile_key)
            .expect("compatibility profile")
            .model_groups[0];
        group.models = models.iter().map(|model| (*model).to_string()).collect();
        group.match_models = std::iter::once("model-a".to_string())
            .chain(models.iter().map(|model| (*model).to_string()))
            .collect();
        let shared = Arc::new(ProxyShared::from_config(
            normalize_config(config),
            Client::new(),
        ));

        let response = forward_with_failover(
            warp::http::Method::POST,
            "/v1/chat/completions",
            "",
            HeaderMap::new(),
            bytes::Bytes::from_static(br#"{"model":"model-a","messages":[]}"#),
            &shared,
        )
        .await
        .expect("final provider failure");
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            sequence.lock().expect("model sequence").as_slice(),
            ["model-b", "model-c", "model-d"]
        );
        let health = shared
            .local_model_quota_routes
            .lock()
            .expect("model health");
        for model in ["model-b", "model-c", "model-d"] {
            let key = crate::supplier::model_quota_route_key("local-models", model);
            let state = health
                .get(&key)
                .copied()
                .expect("structured model failure health");
            assert!(state.runtime_failure_count > 0);
            assert!(!state.available_at(now_unix()));
        }
        assert!(
            !health.contains_key(&crate::supplier::model_quota_route_key(
                "local-models",
                "model-e"
            )),
            "the untried model must remain healthy"
        );

        upstream_task.abort();
    }

    #[tokio::test]
    async fn local_and_platform_model_metadata_are_merged_without_changing_local_identity() {
        let local = serde_json::json!({
            "id": "Shared-Model",
            "object": "model",
            "owned_by": "local",
            "const_api": {
                "source": "local_supplier",
                "supported_protocols": ["openai_responses"],
                "reasoning": false
            }
        });
        let platform = serde_json::json!({
            "id": "shared-model",
            "object": "model",
            "owned_by": "platform",
            "const_api": {
                "supported_protocols": ["openai_chat"],
                "reasoning": true,
                "context_tokens": 123456,
                "effective_capabilities": [{"feature":"vision","state":"supported"}]
            }
        });
        let config = default_config();
        let response =
            local_models_response(&config, crate::surface::ApiSurface::OpenAi, &[platform], false, "fallback")
                .expect("platform response");
        let response = merge_local_models_response(
            response,
            &config,
            crate::surface::ApiSurface::OpenAi,
            &[local],
            true,
            false,
        )
        .await
        .expect("merged response");
        let body = crate::test_body_bytes(response.into_body())
            .await
            .expect("merged body");
        let payload: serde_json::Value = serde_json::from_slice(&body).expect("merged JSON");
        let models = payload["data"].as_array().expect("models");

        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["id"], "shared-model");
        assert_eq!(models[0]["owned_by"], "local");
        assert_eq!(models[0]["const_api"]["reasoning"], true);
        assert!(models[0]["const_api"]["context_tokens"].is_null());
        assert_eq!(models[0]["const_api"]["supports_1m"], false);
        assert_eq!(
            models[0]["const_api"]["supported_protocols"],
            serde_json::json!(["openai_responses", "openai_chat"])
        );
        assert_eq!(
            models[0]["const_api"]["effective_capabilities"][0]["feature"],
            "vision"
        );
    }

    #[tokio::test]
    async fn shared_model_catalog_normalizes_local_platform_and_native_surfaces() {
        let mut config = default_config();
        config.allow_model_substitution = false;
        let local = serde_json::json!({"id": "local/CLAUDE-SONNET-4-6", "owned_by": "local",
            "const_api": {"context_tokens": 1234}});
        for surface in [crate::surface::ApiSurface::OpenAi, crate::surface::ApiSurface::Anthropic, crate::surface::ApiSurface::Gemini] {
            for prefer_local in [false, true] {
                let entries = if surface == crate::surface::ApiSurface::Gemini {
                    serde_json::json!({"models": [
                        {"name": "models/vendor/CLAUDE-SONNET-4-6", "const_api": {"context_tokens": 4321}},
                        {"name": "models/other/claude-sonnet-4-6", "const_api": {"context_tokens": 9999}},
                        {"name": "models/vendor/Claude-Haiku-4-5:free", "inputTokenLimit": 2048}
                    ]})
                } else {
                    serde_json::json!({"data": [
                        {"id": "vendor/CLAUDE-SONNET-4-6", "const_api": {"context_tokens": 4321}},
                        {"id": "other/claude-sonnet-4-6", "const_api": {"context_tokens": 9999}},
                        {"id": "vendor/Claude-Haiku-4-5:free"}, null, {"id": "vendor/"}
                    ]})
                };
                let response = warp::reply::json(&entries).into_response();
                let response = merge_local_models_response(response, &config, surface, std::slice::from_ref(&local), prefer_local, false).await.unwrap();
                let bytes = crate::test_body_bytes(response.into_body()).await.unwrap();
                let payload: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                let collection = if surface == crate::surface::ApiSurface::Gemini { "models" } else { "data" };
                let models = payload[collection].as_array().unwrap();
                let ids = models.iter().filter_map(|entry| model_id_for_surface(surface, entry)).collect::<Vec<_>>();
                assert_eq!(ids, ["claude-haiku-4-5:free", "claude-sonnet-4-6"]);
                assert_eq!(models[1]["const_api"]["context_tokens"], 1234);
                if surface == crate::surface::ApiSurface::Gemini {
                    assert_eq!(models[0]["inputTokenLimit"], 2048);
                }
            }
        }
        assert_eq!(local["id"], "local/CLAUDE-SONNET-4-6");
    }

    #[test]
    fn short_model_routes_resolve_original_ids_without_equivalence_or_path_guessing() {
        let mut config = default_config();
        config.allow_model_substitution = false;
        let channel = local_model_channel(&["Vendor/MiXeD:free", "Second/MiXeD:free"], "http://127.0.0.1:9/v1");
        assert!(channel_supports_model(&channel, "mixed:free"));
        assert!(!channel_supports_model(&channel, "Third/mixed:free"));
        assert!(!channel_supports_model(&channel, "mixed"));
        for requested in ["mixed:free", "Vendor/MiXeD:free"] {
            assert_eq!(channel_upstream_model_for_request(&channel, Some(requested)), "Vendor/MiXeD:free");
            assert_eq!(supplier_upstream_model_for_request(&supplier_from_channel(&channel), Some(requested)), "Vendor/MiXeD:free");
        }
        config.channels = vec![channel];
        let selected = select_local_channel_route_where(&config, "/v1/chat/completions", br#"{"model":"mixed:free","messages":[]}"#, |_| true).unwrap();
        assert!(!selected.substituted);
        assert_eq!(selected.channel.id, "local-models");
    }

    #[tokio::test]
    async fn platform_only_anthropic_catalog_is_rewritten_to_compatible_routes() {
        let mut config = default_config();
        config.allow_model_substitution = true;
        let platform = serde_json::json!({
            "id": "gpt-5.6-sol",
            "object": "model",
            "owned_by": "platform"
        });
        let response =
            local_models_response(&config, crate::surface::ApiSurface::OpenAi, &[platform], false, "fallback")
                .expect("platform response");
        let response = merge_local_models_response(
            response,
            &config,
            crate::surface::ApiSurface::Anthropic,
            &[],
            false,
            false,
        )
        .await
        .expect("rewritten response");
        let body = crate::test_body_bytes(response.into_body())
            .await
            .expect("rewritten body");
        let payload: serde_json::Value = serde_json::from_slice(&body).expect("rewritten JSON");
        let models = payload["data"].as_array().expect("models");
        let route = models
            .iter()
            .find(|model| model["id"] == "claude-sonnet-5-5")
            .expect("sonnet route");

        assert_eq!(route["display_name"], "claude-sonnet-5-5");
        assert!(route.get("anthropic_family_tier").is_none());
        assert!(models
            .iter()
            .all(|model| model["id"].as_str().is_some_and(|id| id.contains("claude"))));
        assert_eq!(payload["first_id"], models[0]["id"]);
        assert_eq!(payload["last_id"], models.last().expect("last model")["id"]);
        assert_eq!(payload["has_more"], false);
    }

    #[tokio::test]
    async fn local_model_details_use_the_requested_native_surface_shape() {
        let models = ["Claude-Sonnet-5-5", "Model:free", "Model%3Afree", "Model+Plus"]
            .map(|id| serde_json::json!({
                "id": id,
                "object": "model",
                "owned_by": "local",
                "const_api": { "source": "local_supplier" }
            }));
        let tests = [
            ("/v1/models/claude-sonnet-5-5", "id", "claude-sonnet-5-5"),
            ("/v1/models/model:free", "id", "model:free"),
            ("/v1/models/model%3Afree", "id", "model:free"),
            ("/v1/models/model%3afree", "id", "model:free"),
            ("/v1/models/model%253Afree", "id", "model%3afree"),
            ("/v1/models/model+plus", "id", "model+plus"),
            (
                "/anthropic/v1/models/claude-sonnet-5-5",
                "display_name",
                "claude-sonnet-5-5",
            ),
            (
                "/gemini/v1beta/models/claude-sonnet-5-5",
                "name",
                "models/claude-sonnet-5-5",
            ),
            ("/gemini/v1beta/models/model:free", "name", "models/model:free"),
            ("/gemini/v1beta/models/model%3Afree", "name", "models/model:free"),
        ];
        let config = default_config();
        for (path, field, expected) in tests {
            let route = crate::surface::resolve_api_route("GET", path, false).unwrap();
            assert_eq!(route.operation, crate::surface::ApiOperation::GetModel, "{path}");
            let response =
                local_model_control_response(&config, &route, &models, false, "fallback")
                    .expect("model detail response");
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let body = crate::test_body_bytes(response.into_body())
                .await
                .expect("detail body");
            let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(payload[field], expected, "{path}: {payload}");
        }
    }

    #[tokio::test]
    async fn local_model_details_with_suffixes_do_not_forward_to_supplier() {
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let upstream_requests = requests.clone();
        let upstream = warp::any().map(move || {
            upstream_requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            warp::reply::with_status("unexpected supplier request", StatusCode::BAD_GATEWAY)
        });
        let (upstream_addr, upstream_server) =
            crate::bind_ephemeral!(upstream, ([127, 0, 0, 1], 0));
        let upstream_task = tokio::spawn(upstream_server);
        let mut config = default_config();
        config.endpoints.clear();
        config.account_device_api_key.clear();
        config.prefer_local_supply = true;
        config.api_key = "sk-model-details".to_string();
        config.channels = vec![local_model_channel(
            &["model:free"], &format!("http://{upstream_addr}/v1"),
        )];
        let shared = Arc::new(ProxyShared::from_config(normalize_config(config), Client::new()));
        for path in ["/v1/models/model:free", "/v1/models/model%3Afree"] {
            let response = warp::test::request()
                .method("GET")
                .path(path)
                .header("authorization", "Bearer sk-model-details")
                .reply(&crate::proxy_routes(shared.clone()))
                .await;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let body: serde_json::Value = serde_json::from_slice(response.body()).unwrap();
            assert_eq!(body["id"], "model:free", "{path}");
        }
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 0);
        upstream_task.abort();
    }

    #[tokio::test]
    async fn anthropic_model_catalog_exposes_compatible_routes_for_gpt_models() {
        let mut config = default_config();
        config.allow_model_substitution = true;
        let model = serde_json::json!({
            "id": "gpt-5.6-sol",
            "object": "model",
            "owned_by": "local",
            "const_api": { "source": "local_supplier" }
        });

        let response = local_models_response(
            &config,
            crate::surface::ApiSurface::Anthropic,
            std::slice::from_ref(&model),
            false,
            "fallback",
        )
        .expect("Anthropic model list");
        let body = crate::test_body_bytes(response.into_body())
            .await
            .expect("model list body");
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();

        let models = payload["data"].as_array().expect("models");
        let sonnet = models
            .iter()
            .find(|model| model["id"] == "claude-sonnet-5-5")
            .expect("sonnet route");

        assert_eq!(sonnet["display_name"], "claude-sonnet-5-5");
        assert_eq!(sonnet["const_api"]["source"], "local_supplier");
        assert!(sonnet.get("anthropic_family_tier").is_none());
        assert!(sonnet.get("is_family_default").is_none());
        assert!(sonnet.get("supports_1m").is_none());
        assert!(sonnet.get("max_input_tokens").is_none());
        let haiku = models
            .iter()
            .find(|model| model["id"] == "claude-haiku-5-5")
            .expect("haiku route backed by higher compatible supply");
        assert_eq!(haiku["const_api"]["source"], "local_supplier");
        let actual_routes = models
            .iter()
            .filter_map(|model| model["id"].as_str())
            .collect::<Vec<_>>();
        let mut expected_routes = crate::model_compatibility::anthropic_model_routes(
            &config,
            &["gpt-5.6-sol".to_string()],
        );
        expected_routes.sort();
        assert_eq!(
            actual_routes,
            expected_routes.iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert!(!payload.to_string().contains("\"id\":\"gpt-5.6-sol\""));
    }

    #[tokio::test]
    async fn openai_model_catalog_keeps_only_actual_live_models_with_equivalence_enabled() {
        let mut config = default_config();
        assert!(!config.allow_model_substitution);
        config.allow_model_substitution = true;
        let model = serde_json::json!({
            "id": "gpt-5.6-sol",
            "object": "model",
            "owned_by": "local"
        });

        let response = local_models_response(
            &config,
            crate::surface::ApiSurface::OpenAi,
            std::slice::from_ref(&model),
            false,
            "fallback",
        )
        .expect("OpenAI model list");
        let body = crate::test_body_bytes(response.into_body())
            .await
            .expect("model list body");
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let models = payload["data"].as_array().expect("models");

        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["id"], "gpt-5.6-sol");
        assert!(!payload.to_string().contains("claude-haiku-4-5"));
    }

    #[tokio::test]
    async fn anthropic_alias_metadata_comes_from_the_first_available_route_candidate() {
        let mut config = default_config();
        config.allow_model_substitution = true;
        let models = [
            serde_json::json!({
                "id": "gpt-5.6-sol",
                "object": "model",
                "const_api": { "vision": false, "source": "frontier" }
            }),
            serde_json::json!({
                "id": "claude-fable-5",
                "object": "model",
                "const_api": { "vision": true, "source": "apex" }
            }),
        ];

        let response =
            local_models_response(&config, crate::surface::ApiSurface::Anthropic, &models, false, "fallback")
                .expect("Anthropic model list");
        let body = crate::test_body_bytes(response.into_body())
            .await
            .expect("model list body");
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let opus = payload["data"]
            .as_array()
            .expect("models")
            .iter()
            .find(|model| model["id"] == "claude-sonnet-5-5")
            .expect("frontier Claude route");

        assert_eq!(opus["const_api"]["source"], "frontier");
        assert_eq!(opus["const_api"]["vision"], false);
    }

    #[tokio::test]
    async fn local_missing_model_uses_native_error_shape() {
        let route = crate::surface::resolve_api_route("GET", "/anthropic/v1/models/missing", false)
            .unwrap();
        let response = local_model_control_response(&default_config(), &route, &[], false, "fallback")
            .expect("missing model response");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(response.headers().contains_key("x-request-id"));
        let body = crate::test_body_bytes(response.into_body())
            .await
            .expect("error body");
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["type"], "error");
        assert_eq!(payload["error"]["type"], "not_found_error");
    }

    #[test]
    fn official_openai_tool_route_rank_uses_executable_protocol() {
        let mut channel = local_model_channel(&["gpt-6-astra"], "http://127.0.0.1:9/v1");
        channel.set_source_driver(crate::source_driver::SourceDriverId::OpenAiApi);
        channel.v2.default_target.protocol = crate::protocol::kind::ProtocolKind::OpenAiChat;
        let tools = crate::protocol::openai_compatibility::ToolRequest::from_body(br#"{"tools":[{"type":"function"}],"reasoning_effort":"high"}"#);
        assert_eq!(local_channel_protocol_fidelity_rank(&channel, "openai_chat", "gpt-6-astra", || tools), None);
        let mut responses = channel.surface_bindings[0].protocols[0].clone();
        responses.protocol = "openai_responses".into();
        responses.preferred = false;
        channel.surface_bindings[0].protocols.push(responses);
        assert_eq!(local_channel_protocol_fidelity_rank(&channel, "openai_chat", "gpt-6-astra", || tools), Some(1));
        assert_eq!(local_channel_protocol_fidelity_rank(&channel, "openai_chat", "gpt-6-astra", Default::default), Some(0));
        channel.set_source_driver(crate::source_driver::SourceDriverId::CustomEndpoint);
        assert_eq!(local_channel_protocol_fidelity_rank(&channel, "openai_chat", "gpt-6-astra", || {
            panic!("custom endpoints do not inspect the official OpenAI tool restrictions")
        }), Some(0));
    }

    #[test]
    fn local_selection_prefers_native_protocol_before_manual_order() {
        let mut responses = local_model_channel(&["shared-model"], "http://127.0.0.1:9/v1");
        responses.id = "responses".to_string();
        responses.v2.default_target.protocol = crate::protocol::kind::ProtocolKind::OpenAiResponses;
        responses.surface_bindings[0].protocols = vec![ChannelProtocolBinding {
            protocol: "openai_responses".to_string(),
            preferred: true,
            verification: ProtocolVerification::default(),
        }];
        responses.api_format = "openai_responses".to_string();
        responses.supported_protocols = vec!["openai_responses".to_string()];
        responses.capability_profiles = vec![ChannelCapabilityProfile {
            protocol: "openai_responses".to_string(),
            non_stream_json: true,
            verification_state: "verified".to_string(),
            ..Default::default()
        }];
        let mut chat = local_model_channel(&["shared-model"], "http://127.0.0.1:10/v1");
        chat.id = "chat".to_string();
        chat.capability_profiles = vec![ChannelCapabilityProfile {
            protocol: "openai_chat".to_string(),
            non_stream_json: true,
            verification_state: "verified".to_string(),
            ..Default::default()
        }];
        let mut cfg = default_config();
        cfg.channels = vec![responses, chat];

        let selected = select_local_channel(
            &cfg,
            "/v1/chat/completions",
            br#"{"model":"shared-model","messages":[]}"#,
        )
        .expect("native protocol channel");

        assert_eq!(selected.id, "chat");
    }

    #[test]
    fn local_protocol_rank_uses_actual_default_target_not_an_unused_surface() {
        let mut channel = local_model_channel(&["shared-model"], "http://127.0.0.1:9/v1");
        let mut anthropic = channel.surface_bindings[0].clone();
        anthropic.surface = crate::surface::ApiSurface::Anthropic;
        anthropic.base_url = "http://127.0.0.1:10".to_string();
        anthropic.endpoint_profile = "anthropic".to_string();
        anthropic.protocols = vec![ChannelProtocolBinding {
            protocol: "anthropic_messages".to_string(),
            preferred: true,
            verification: ProtocolVerification::default(),
        }];
        channel.surface_bindings.push(anthropic);
        channel.v2.default_target = crate::model::ChannelTarget {
            surface: crate::surface::ApiSurface::Anthropic,
            protocol: crate::protocol::kind::ProtocolKind::AnthropicMessages,
        };

        // An OpenAI Chat binding exists, but unmatched Responses actually uses
        // the Anthropic default, so this is cross-surface conversion, not rank 1.
        assert_eq!(
            local_channel_protocol_fidelity_rank(&channel, "openai_responses", "shared-model", Default::default),
            Some(2)
        );
        assert_eq!(local_channel_protocol_fidelity_rank(&channel, "openai_chat", "shared-model", Default::default), Some(0));
        channel.v2.default_target = crate::model::ChannelTarget {
            surface: crate::surface::ApiSurface::OpenAi,
            protocol: crate::protocol::kind::ProtocolKind::OpenAiChat,
        };
        assert_eq!(
            local_channel_protocol_fidelity_rank(&channel, "openai_responses", "shared-model", Default::default),
            Some(1)
        );
        // A model-specific gateway dialect overrides the channel-wide default.
        channel.set_source_driver(crate::source_driver::SourceDriverId::OpencodeZen);
        assert_eq!(local_channel_protocol_fidelity_rank(&channel, "anthropic_messages", "claude-test", Default::default), Some(0));
        assert_eq!(local_channel_protocol_fidelity_rank(&channel, "openai_chat", "claude-test", Default::default), Some(2));
    }

    #[test]
    fn local_preflight_failures_retry_without_penalty_but_never_replay_started_or_owned_requests() {
        use crate::channel_executor::surface_operation_not_supported_error;
        let path = "/v1/chat/completions";
        for error in [
            surface_operation_not_supported_error("Responses binding rejected"),
            crate::supplier::request_conversion_failure("unsupported required feature"),
        ] {
            assert_eq!(local_execution_error_retry_scope(&error, false, path), LocalRouteRetryScope::Preflight);
            assert_eq!(local_execution_error_retry_scope(&error, true, path), LocalRouteRetryScope::None);
        }
        for error in [
            crate::channel_executor::ambiguous_transport_error("outcome unknown"),
            crate::channel_executor::response_conversion_error("invalid upstream body"),
            crate::supplier::response_conversion_failure(false, false, "invalid upstream body"),
            crate::supplier::upstream_stream_failure(true, true, "stream interrupted"),
        ] {
            assert_eq!(local_execution_error_retry_scope(&error, false, path), LocalRouteRetryScope::None);
        }
    }

    #[test]
    fn local_selection_skips_a_catalog_model_with_a_rejected_native_binding() {
        use crate::source_driver::SourceDriverId;
        for state in ["rejected", "failed", "unsupported", "missing"] {
            let mut denied = crate::coding_gateway::tests::channel(SourceDriverId::CopilotSubscription, "http://127.0.0.1:9");
            denied.id = "denied-first".into();
            denied.enabled = true;
            denied.models = vec!["gpt-6-luna".into()];
            denied.capability_profiles = ["openai_chat", "openai_responses"].into_iter().map(|protocol| ChannelCapabilityProfile {
                protocol: protocol.into(), model_pattern: "gpt-6-luna".into(), catalog_metadata: true,
                catalog_protocol_supported: Some(protocol == "openai_responses"), ..Default::default()
            }).collect();
            for binding in &mut denied.surface_bindings {
                if state == "missing" {
                    binding.protocols.retain(|p| p.protocol != "openai_responses");
                } else {
                    for protocol in &mut binding.protocols {
                        if protocol.protocol == "openai_responses" {
                            protocol.verification.state = state.into();
                        }
                    }
                }
            }
            let mut available = local_model_channel(&["gpt-6-luna"], "http://127.0.0.1:10/v1");
            available.id = "available-second".into();
            let mut config = default_config();
            config.channels = vec![denied, available];
            let selected = select_local_channel_route_where(&config, "/v1/chat/completions",
                br#"{"model":"gpt-6-luna","messages":[]}"#, |_| true).unwrap();
            assert_eq!(selected.channel.id, "available-second", "{state}");
            // A rejected optional Responses binding must not exclude a model
            // whose catalog also explicitly permits the still-usable Chat API.
            config.channels[0].capability_profiles[0].catalog_protocol_supported = Some(true);
            let selected = select_local_channel_route_where(&config, "/v1/chat/completions",
                br#"{"model":"gpt-6-luna","messages":[]}"#, |_| true).unwrap();
            assert_eq!(selected.channel.id, "denied-first", "Chat remains executable: {state}");
        }
    }

    #[tokio::test]
    async fn local_model_refusal_retries_another_channel_without_disabling_other_models() {
        for (status, code, can_retry) in [
            (StatusCode::BAD_REQUEST, "model_not_supported", true),
            (StatusCode::NOT_FOUND, "model_not_found", true),
            (StatusCode::BAD_REQUEST, "invalid_argument", false),
        ] {
            let calls = Arc::new(StdMutex::new(Vec::<String>::new()));
            let recorded = calls.clone();
            let upstream = warp::path::param::<String>()
                .and(warp::body::json())
                .map(move |channel: String, body: serde_json::Value| {
                    let model = body["model"].as_str().unwrap().to_string();
                    recorded.lock().unwrap().push(format!("{channel}:{model}"));
                    if channel == "first" && model == "model-a" {
                        return warp::reply::with_status(
                            warp::reply::json(&serde_json::json!({"error": {
                                "code": code, "message": "request rejected"
                            }})),
                            status,
                        ).into_response();
                    }
                    warp::reply::json(&serde_json::json!({
                        "id": "success", "source": channel, "choices": []
                    })).into_response()
                });
            let (address, server) = crate::bind_ephemeral!(upstream, ([127, 0, 0, 1], 0));
            let server = tokio::spawn(server);
            for (prefer_local, allow_equivalence) in [(true, true), (true, false), (false, true), (false, false)] {
                calls.lock().unwrap().clear();
                let mut config = default_config();
                config.account_device_api_key.clear();
                config.endpoints.clear();
                config.prefer_local_supply = prefer_local;
                config.allow_model_substitution = allow_equivalence;
                config.channels = ["first", "second"].into_iter().map(|id| {
                    let mut channel = local_model_channel(
                        &["model-a", "model-b"], &format!("http://{address}/{id}/v1"),
                    );
                    channel.id = id.into();
                    channel
                }).collect();
                let shared = Arc::new(ProxyShared::from_config(normalize_config(config), Client::new()));
                // Distinct cache identities ensure the second request is routed
                // by health, not by the first request's successful-channel affinity.
                for index in 0..2 {
                    let response = forward_with_failover(
                        warp::http::Method::POST, "/v1/chat/completions", "", HeaderMap::new(),
                        bytes::Bytes::from(serde_json::json!({
                            "model":"model-a", "messages":[], "prompt_cache_key":format!("request-{index}")
                        }).to_string()), &shared,
                    ).await.unwrap();
                    assert_eq!(response.status(), if can_retry { StatusCode::OK } else { status },
                        "{code}, prefer_local={prefer_local}");
                    let _ = crate::test_body_bytes(response.into_body()).await.unwrap();
                }
                assert_eq!(forward_chat_json(&shared, "model-b", "other-model").await["source"], "first");
                let expected = if can_retry {
                    vec!["first:model-a", "second:model-a", "second:model-a", "first:model-b"]
                } else {
                    vec!["first:model-a", "first:model-a", "first:model-b"]
                };
                assert_eq!(*calls.lock().unwrap(), expected, "{code}, prefer_local={prefer_local}");
                let health = shared.local_model_quota_routes.lock().unwrap();
                let failed_key = crate::supplier::model_quota_route_key("first", "model-a");
                assert_eq!(health.get(&failed_key).is_some_and(|state| state.has_runtime_failure()), can_retry);
                assert!(!health.get(&crate::supplier::model_quota_route_key("first", "model-b"))
                    .is_some_and(|state| state.has_runtime_failure()));
                assert_eq!(shared.local_channel_readiness.lock().unwrap().get("first"), Some(&true));
            }
            server.abort();
        }
    }

    #[tokio::test]
    async fn local_explicitly_unsafe_failure_never_replays_on_another_channel() {
        let calls = Arc::new(StdMutex::new(Vec::<String>::new()));
        let recorded = calls.clone();
        let upstream = warp::path::param::<String>().map(move |channel: String| {
            recorded.lock().unwrap().push(channel);
            warp::reply::with_status(
                warp::reply::json(&serde_json::json!({"error": {
                    "message": "captcha verification required"
                }})),
                StatusCode::FORBIDDEN,
            )
        });
        let (address, server) = crate::bind_ephemeral!(upstream, ([127, 0, 0, 1], 0));
        let server = tokio::spawn(server);
        for allow_equivalence in [false, true] {
            for (path, body) in [
                ("/v1/chat/completions", r#"{"model":"model-a","messages":[]}"#),
                ("/gemini/v1beta/models/model-a:generateContent", r#"{"contents":[{"role":"user","parts":[{"text":"hello"}]}]}"#),
            ] {
                calls.lock().unwrap().clear();
                let mut config = default_config();
                config.account_device_api_key.clear();
                config.endpoints.clear();
                config.allow_model_substitution = allow_equivalence;
                config.channels = ["first", "second"].into_iter().map(|id| {
                    let mut channel = local_model_channel(&["model-a"], &format!("http://{address}/{id}/v1"));
                    channel.id = id.into();
                    channel
                }).collect();
                let shared = Arc::new(ProxyShared::from_config(normalize_config(config), Client::new()));
                let response = forward_with_failover(
                    warp::http::Method::POST, path, "", HeaderMap::new(),
                    bytes::Bytes::from_static(body.as_bytes()), &shared,
                ).await.unwrap();
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
                assert!(response.extensions().get::<LocalRetryForbidden>().is_some());
                assert_eq!(*calls.lock().unwrap(), ["first"], "{path}, equivalence={allow_equivalence}");
            }
        }
        server.abort();
    }

    #[tokio::test]
    async fn local_conversion_failure_falls_through_without_sending_or_disabling_the_channel() {
        let calls = Arc::new(StdMutex::new(Vec::<String>::new()));
        let recorded = calls.clone();
        let upstream = warp::path::param::<String>().map(move |channel: String| {
            recorded.lock().unwrap().push(channel.clone());
            warp::reply::json(&serde_json::json!({
                "id": "converted-success", "object": "response", "model": "model-a",
                "status": "completed", "output": [{"type":"message", "role":"assistant",
                    "content":[{"type":"output_text","text":"OK"}]}]
            }))
        });
        let (address, server) = crate::bind_ephemeral!(upstream, ([127, 0, 0, 1], 0));
        let server = tokio::spawn(server);
        let mut config = default_config();
        config.account_device_api_key.clear();
        config.endpoints.clear();
        config.prefer_local_supply = true;
        config.channels = [("text-only-0", false), ("text-only-1", false),
            ("text-only-2", false), ("text-only-3", false), ("audio", true)]
            .into_iter().map(|(id, audio_input)| {
            let mut channel = openai_api_channel(id, "model-a", &format!("http://{address}/{id}/v1"));
            channel.capability_profiles = vec![ChannelCapabilityProfile {
                protocol: "openai_responses".into(), model_pattern: "model-a".into(),
                verification_state: "verified".into(), input_modalities_authoritative: true,
                verified_at_unix: now_unix(), non_stream_json: true, audio_input, ..Default::default()
            }];
            channel
        }).collect();
        let config = normalize_config(config);
        // Responses audio is an evidence-gated extension: four channels cannot
        // encode it. These preflight failures must not consume the three actual
        // upstream attempts before the last channel's supported dialect.
        let path = "/gemini/v1beta/models/model-a:generateContent";
        let body = bytes::Bytes::from_static(br#"{"contents":[{"role":"user","parts":[{"inlineData":{"mimeType":"audio/wav","data":"AAAA"}}]}]}"#);
        for channel in &config.channels {
            let conversion = upstream_request_for_api_format_with_profiles_report(
                "openai_responses", path, std::str::from_utf8(&body).unwrap(), "model-a",
                &channel.capability_profiles,
            );
            assert_eq!(conversion.is_ok(), channel.id == "audio", "{}", channel.id);
        }
        assert_eq!(select_local_channel(&config, path, &body).unwrap().id, "text-only-0");
        let shared = Arc::new(ProxyShared::from_config(config, Client::new()));
        let response = forward_with_failover(
            warp::http::Method::POST, path, "", HeaderMap::new(), body, &shared,
        ).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = crate::test_body_bytes(response.into_body()).await.unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["candidates"][0]["content"]["parts"][0]["text"], "OK");
        assert_eq!(*calls.lock().unwrap(), ["audio"]);
        for index in 0..4 {
            let id = format!("text-only-{index}");
            assert_ne!(shared.local_channel_readiness.lock().unwrap().get(&id), Some(&false));
            assert!(!shared.local_model_quota_routes.lock().unwrap()
                .get(&crate::supplier::model_quota_route_key(&id, "model-a"))
                .is_some_and(|state| state.has_runtime_failure()));
        }
        server.abort();
    }

    #[tokio::test]
    async fn local_response_conversion_failure_never_dispatches_another_channel() {
        let calls = Arc::new(StdMutex::new(Vec::<String>::new()));
        let recorded = calls.clone();
        let upstream = warp::path::param::<String>().map(move |channel: String| {
            recorded.lock().unwrap().push(channel);
            warp::reply::with_header("invalid upstream JSON", "content-type", "application/json")
        });
        let (address, server) = crate::bind_ephemeral!(upstream, ([127, 0, 0, 1], 0));
        let server = tokio::spawn(server);
        let mut config = default_config();
        config.account_device_api_key.clear();
        config.endpoints.clear();
        config.channels = ["first", "second"].into_iter().map(|id| {
            let mut channel = local_model_channel(&["model-a"], &format!("http://{address}/{id}/v1"));
            channel.id = id.into();
            channel
        }).collect();
        let shared = Arc::new(ProxyShared::from_config(normalize_config(config), Client::new()));
        let error = forward_with_failover(
            warp::http::Method::POST, "/gemini/v1beta/models/model-a:generateContent", "", HeaderMap::new(),
            bytes::Bytes::from_static(br#"{"contents":[{"role":"user","parts":[{"text":"hello"}]}]}"#), &shared,
        ).await.unwrap_err();
        let evidence = crate::supplier::execution_evidence_for_error(&error);
        assert!(evidence.upstream_attempted && evidence.upstream_response_received);
        assert_eq!(evidence.error_code, "response_conversion_failed");
        assert_eq!(*calls.lock().unwrap(), ["first"]);
        assert_ne!(shared.local_channel_readiness.lock().unwrap().get("first"), Some(&false));
        server.abort();
    }

    #[tokio::test]
    async fn local_owner_success_keeps_general_session_on_last_stable_channel() {
        let calls = Arc::new(StdMutex::new(Vec::<String>::new()));
        let recorded = calls.clone();
        let upstream = warp::path::param::<String>().map(move |channel: String| {
            recorded.lock().unwrap().push(channel);
            warp::reply::json(&serde_json::json!({"status":"completed","output":[]}))
        });
        let (address, server) = crate::bind_ephemeral!(upstream, ([127, 0, 0, 1], 0));
        let server = tokio::spawn(server);
        let mut config = default_config();
        config.account_device_api_key.clear();
        config.endpoints.clear();
        config.prefer_local_supply = true;
        config.channels = ["owner", "stable"].into_iter().map(|id| {
            openai_api_channel(id, "model-a", &format!("http://{address}/{id}/v1"))
        }).collect();
        let shared = Arc::new(ProxyShared::from_config(normalize_config(config), Client::new()));
        let mut headers = HeaderMap::new();
        headers.insert("x-conversation-id", "owner-regression-session".parse().unwrap());
        let body = br#"{"model":"model-a","input":"continue"}"#;
        let key = local_model_route_affinity_key("/v1/responses", &headers, body).unwrap();
        let context = local_model_route_preference_context(&shared.config_snapshot(), false, true);
        shared.promote_local_model_route(
            &key, &model_quota_route_key("stable", "model-a"), context, now_unix(), std::time::Instant::now(),
        );
        shared.local_resource_owners.bind_many(vec![LocalResourceOwner {
            key: LocalResourceOwnerKey {
                surface: crate::surface::ApiSurface::OpenAi,
                resource_type: "response".into(), resource_id: "resp_sticky_old_owner".into(),
            },
            channel_id: "owner".into(), route_model: "model-a".into(), updated_at_unix: now_unix(),
        }]).await.unwrap();
        for body in [
            br#"{"model":"model-a","previous_response_id":"resp_sticky_old_owner","input":"continue"}"#.as_slice(),
            body.as_slice(),
        ] {
            let response = forward_with_failover(
                warp::http::Method::POST, "/v1/responses", "", headers.clone(),
                bytes::Bytes::copy_from_slice(body), &shared,
            ).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            crate::test_body_bytes(response.into_body()).await.unwrap();
            assert_eq!(shared.preferred_local_model_route(&key, context, now_unix()), Some(model_quota_route_key("stable", "model-a")));
        }
        assert_eq!(*calls.lock().unwrap(), ["owner", "stable"]);
        server.abort();
    }

    #[tokio::test]
    async fn local_owner_bound_model_refusal_is_returned_once_without_rebalancing() {
        let calls = Arc::new(StdMutex::new(Vec::<String>::new()));
        let recorded = calls.clone();
        let upstream = warp::path::param::<String>().map(move |channel: String| {
            recorded.lock().unwrap().push(channel);
            warp::reply::with_status(
                warp::reply::json(&serde_json::json!({"error":{"code":"model_not_supported"}})),
                StatusCode::BAD_REQUEST,
            )
        });
        let (address, server) = crate::bind_ephemeral!(upstream, ([127, 0, 0, 1], 0));
        let server = tokio::spawn(server);
        let mut config = default_config();
        config.account_device_api_key.clear();
        config.endpoints.clear();
        config.channels = ["first", "second"].into_iter().map(|id| {
            openai_api_channel(id, "model-a", &format!("http://{address}/{id}/v1"))
        }).collect();
        let shared = Arc::new(ProxyShared::from_config(normalize_config(config), Client::new()));
        shared.local_resource_owners.bind_many(vec![LocalResourceOwner {
            key: LocalResourceOwnerKey {
                surface: crate::surface::ApiSurface::OpenAi,
                resource_type: "response".into(), resource_id: "resp_owned".into(),
            },
            channel_id: "first".into(), route_model: "model-a".into(), updated_at_unix: now_unix(),
        }]).await.unwrap();
        let response = forward_with_failover(
            warp::http::Method::POST, "/v1/responses", "", HeaderMap::new(),
            bytes::Bytes::from_static(br#"{"model":"model-a","previous_response_id":"resp_owned","input":"continue"}"#), &shared,
        ).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(*calls.lock().unwrap(), ["first"]);
        server.abort();
    }

    #[tokio::test]
    async fn local_owner_unavailable_returns_without_spinning_or_platform_fallback() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = calls.clone();
        let upstream = warp::any().map(move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            warp::reply::json(&serde_json::json!({"totalTokens":12,"candidates":[]}))
        });
        let (address, server) = crate::bind_ephemeral!(upstream, ([127, 0, 0, 1], 0));
        let task = tokio::spawn(server);
        let mut config = default_config();
        config.account_device_api_key = "owner-test-platform-key".into();
        config.prefer_local_supply = true;
        config.endpoints = vec![Endpoint {
            server_id: String::new(), name: "owner-test-platform".into(),
            base_url: format!("http://{address}"), supplier_ws_url: String::new(),
            supplier_quic_url: String::new(), enabled: true,
        }];
        config.channels = vec![gemini_api_channel("owner", "model-a", &format!("http://{address}/v1beta"))];
        let shared = Arc::new(ProxyShared::from_config(normalize_config(config), Client::new()));
        shared.local_resource_owners.bind_many(vec![LocalResourceOwner {
            key: LocalResourceOwnerKey {
                surface: crate::surface::ApiSurface::Gemini,
                resource_type: "cached_content".into(), resource_id: "cache_busy".into(),
            },
            channel_id: "owner".into(), route_model: "model-a".into(), updated_at_unix: now_unix(),
        }]).await.unwrap();
        let route_key = model_quota_route_key("owner", "model-a");
        for unavailable in ["cooldown", "probe", "channel"] {
            for (method, path, body) in [
                (warp::http::Method::POST, "/gemini/v1beta/models/model-a:generateContent", r#"{"cachedContent":"cachedContents/cache_busy","contents":[]}"#),
                (warp::http::Method::POST, "/gemini/v1beta/models/model-a:countTokens", r#"{"generateContentRequest":{"model":"models/model-a","cachedContent":"cachedContents/cache_busy","contents":[]}}"#),
                (warp::http::Method::GET, "/gemini/v1beta/cachedContents/cache_busy", ""),
            ] {
                // A short finite lease also makes a regression terminate: the
                // old busy loop dispatches after expiry instead of returning 503.
                let until = now_unix() + 2;
                let state = crate::supplier::LocalModelQuotaRouteState {
                    runtime_failure_count: 1,
                    runtime_cooldown_until_unix: if unavailable == "cooldown" { until } else { 0 },
                    runtime_probe_until_unix: if unavailable == "probe" { until } else { 0 },
                    ..Default::default()
                };
                shared.local_model_quota_routes.lock().unwrap().insert(route_key.clone(), state);
                shared.set_local_channel_ready("owner", unavailable != "channel");
                let response = forward_with_failover(
                    method, path, "", HeaderMap::new(), bytes::Bytes::from(body), &shared,
                ).await.unwrap();
                assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{unavailable}: {path}");
                let body = crate::test_body_bytes(response.into_body()).await.unwrap();
                assert_eq!(serde_json::from_slice::<serde_json::Value>(&body).unwrap()["error"]["status"], "UNAVAILABLE");
                assert_eq!(shared.local_model_quota_routes.lock().unwrap().get(&route_key), Some(&state),
                    "a rejected owner request must neither extend cooldown nor release another probe");
                assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0,
                    "neither the owner nor the platform may be dispatched while unavailable");
            }
        }
        // Existing expiry and soft-failure last-resort rules must still allow
        // the same owner; the fix must not add a new persistent blocked state.
        shared.set_local_channel_ready("owner", true);
        for soft in [false, true] {
            shared.local_model_quota_routes.lock().unwrap().insert(route_key.clone(),
                crate::supplier::LocalModelQuotaRouteState {
                    runtime_failure_count: 1,
                    runtime_cooldown_until_unix: now_unix() + if soft { 60 } else { -1 },
                    runtime_soft_failure: soft,
                    ..Default::default()
                });
            let response = forward_with_failover(
                warp::http::Method::POST, "/gemini/v1beta/models/model-a:countTokens", "",
                HeaderMap::new(), bytes::Bytes::from_static(br#"{"generateContentRequest":{"model":"models/model-a","cachedContent":"cachedContents/cache_busy","contents":[]}}"#), &shared,
            ).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "soft={soft}");
            crate::test_body_bytes(response.into_body()).await.unwrap();
            assert_eq!(shared.local_resource_owners.get(crate::surface::ApiSurface::Gemini,
                "cached_content", "cache_busy").unwrap().channel_id, "owner");
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        task.abort();
    }

    #[tokio::test]
    async fn local_rejected_bindings_do_not_consume_attempts_before_a_working_candidate() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = calls.clone();
        let upstream = warp::any().map(move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            warp::reply::json(&serde_json::json!({"id":"working-candidate", "choices":[]}))
        });
        let (address, server) = crate::bind_ephemeral!(upstream, ([127, 0, 0, 1], 0));
        let server = tokio::spawn(server);
        for prefer_local in [true, false] {
            let mut config = default_config();
            config.account_device_api_key.clear();
            config.endpoints.clear();
            config.prefer_local_supply = prefer_local;
            config.channels = (0..5).map(|index| {
                let mut channel = crate::coding_gateway::tests::channel(
                    crate::source_driver::SourceDriverId::OpencodeZen, &format!("http://{address}"),
                );
                channel.id = format!("rejected-{index}");
                channel.enabled = true;
                channel.models = vec!["gpt-test".into()];
                for binding in &mut channel.surface_bindings {
                    for protocol in &mut binding.protocols {
                        if protocol.protocol == "openai_responses" {
                            protocol.verification.state = "rejected".into();
                        }
                    }
                }
                channel
            }).collect();
            config.channels.push(local_model_channel(&["gpt-test"], &format!("http://{address}/v1")));
            let shared = Arc::new(ProxyShared::from_config(normalize_config(config), Client::new()));
            let response = forward_with_failover(warp::http::Method::POST, "/v1/chat/completions", "",
                HeaderMap::new(), bytes::Bytes::from_static(br#"{"model":"gpt-test","messages":[]}"#), &shared,
            ).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "prefer_local={prefer_local}");
            let body = crate::test_body_bytes(response.into_body()).await.unwrap();
            assert_eq!(serde_json::from_slice::<serde_json::Value>(&body).unwrap()["id"], "working-candidate");
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        server.abort();
    }

    #[test]
    fn short_model_projection_keeps_only_evidence_for_the_original_model() {
        let original = serde_json::json!({"id": "First/MiXeD:free", "const_api": {
            "effective_capabilities": [
                {"model_pattern": "First/*", "feature": "reasoning", "state": "supported"},
                {"model_pattern": "Other/*", "feature": "vision", "state": "supported"}
            ]
        }});
        let projected = render_model_for_surface(crate::surface::ApiSurface::OpenAi, &original);
        assert_eq!(projected["const_api"]["effective_capabilities"], serde_json::json!([
            {"model_pattern": "mixed:free", "feature": "reasoning", "state": "supported"}
        ]));
        assert_eq!(original["const_api"]["effective_capabilities"][0]["model_pattern"], "First/*");
        let models = crate::tool_model_metadata::tool_models_from_response(&serde_json::json!({"data": [projected]}));
        assert!(models[0].reasoning);
        assert!(!models[0].attachment);
    }

    #[test]
    fn local_priority_selects_first_equally_suitable_same_model_channel() {
        let mut first = local_model_channel(&["shared-model"], "http://127.0.0.1:9/v1");
        first.id = "first".to_string();
        let mut second = local_model_channel(&["shared-model"], "http://127.0.0.1:10/v1");
        second.id = "second".to_string();
        let mut cfg = default_config();
        cfg.channels = vec![first, second];
        let body = br#"{"model":"shared-model","messages":[]}"#;

        for allow_unverified in [false, true] {
            cfg.allow_unverified_platform_routes = allow_unverified;
            assert_eq!(
                select_local_channel(&cfg, "/v1/chat/completions", body)
                    .expect("first priority channel")
                    .id,
                "first"
            );
        }

        cfg.channels.swap(0, 1);
        assert_eq!(
            select_local_channel(&cfg, "/v1/chat/completions", body)
                .expect("reordered priority channel")
                .id,
            "second"
        );
    }

    #[test]
    fn local_selection_uses_protocol_conversion_when_no_native_channel_exists() {
        let mut responses = local_model_channel(&["shared-model"], "http://127.0.0.1:9/v1");
        responses.v2.default_target.protocol = crate::protocol::kind::ProtocolKind::OpenAiResponses;
        responses.surface_bindings[0].protocols = vec![ChannelProtocolBinding {
            protocol: "openai_responses".to_string(),
            preferred: true,
            verification: ProtocolVerification::default(),
        }];
        responses.api_format = "openai_responses".to_string();
        responses.supported_protocols = vec!["openai_responses".to_string()];
        responses.capability_profiles = vec![ChannelCapabilityProfile {
            protocol: "openai_responses".to_string(),
            non_stream_json: true,
            verification_state: "verified".to_string(),
            ..Default::default()
        }];
        let mut cfg = default_config();
        cfg.channels = vec![responses];

        let selected = select_local_channel(
            &cfg,
            "/v1/chat/completions",
            br#"{"model":"shared-model","messages":[]}"#,
        )
        .expect("convertible responses channel");

        assert_eq!(selected.api_format, "openai_responses");
    }

    #[test]
    fn local_selection_prefers_positive_file_evidence_but_keeps_unknown_fallbacks() {
        let responses_channel = |id: &str, file_input: bool, authoritative: bool| {
            let mut channel =
                local_model_channel(&["shared-model"], "http://127.0.0.1:9/v1");
            channel.id = id.to_string();
            channel.v2.default_target.protocol =
                crate::protocol::kind::ProtocolKind::OpenAiResponses;
            channel.surface_bindings[0].protocols = vec![ChannelProtocolBinding {
                protocol: "openai_responses".to_string(),
                preferred: true,
                verification: ProtocolVerification::default(),
            }];
            channel.api_format = "openai_responses".to_string();
            channel.supported_protocols = vec!["openai_responses".to_string()];
            channel.capability_profiles = vec![ChannelCapabilityProfile {
                protocol: "openai_responses".to_string(),
                capability_layer: "driver".to_string(),
                non_stream_json: true,
                file_input,
                input_modalities_authoritative: authoritative,
                verification_state: "verified".to_string(),
                ..Default::default()
            }];
            channel
        };
        let mut cfg = default_config();
        cfg.channels = vec![
            responses_channel("unknown", false, false),
            responses_channel("file-capable", true, true),
        ];
        let body = br#"{
            "model":"shared-model",
            "input":[{"role":"user","content":[{"type":"input_file","file_id":"file_123"}]}]
        }"#;

        let selected =
            select_local_channel_route_where(&cfg, "/v1/responses", body, |_| true)
                .expect("file-capable route");

        assert_eq!(selected.channel.id, "file-capable");

        cfg.channels = vec![responses_channel("unknown", false, false)];
        let fallback =
            select_local_channel_route_where(&cfg, "/v1/responses", body, |_| true)
                .expect("unknown evidence remains routable");
        assert_eq!(fallback.channel.id, "unknown");

        let mut confirmed_unsupported =
            responses_channel("confirmed-unsupported", false, true);
        confirmed_unsupported.capability_profiles[0].model_pattern =
            "shared-model".to_string();
        confirmed_unsupported.capability_profiles[0].verified_at_unix = now_unix();
        cfg.channels = vec![
            confirmed_unsupported,
            responses_channel("unknown", false, false),
        ];
        let fallback =
            select_local_channel_route_where(&cfg, "/v1/responses", body, |_| true)
                .expect("confirmed negative is skipped while an unknown path exists");
        assert_eq!(fallback.channel.id, "unknown");
    }

    #[tokio::test]
    async fn local_subscription_buffered_stream_fallback_preserves_native_json() {
        let mut config = default_supplier_config();
        config.kind = "subscription_adapter".to_string();
        config.api_format = "subscription_skeleton".to_string();
        config.upstream_model = "claude-test".to_string();
        config.models = vec!["claude-test".to_string()];
        config.subscription.platform = "claude".to_string();
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        );
        let body = serde_json::json!({
            "id": "chatcmpl_local",
            "object": "chat.completion",
            "model": "claude-test",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "local stream"},
                "finish_reason": "stop"
            }]
        })
        .to_string();
        let payload = crate::surface_wire::http_response_payload(200, &headers, body.as_bytes())
            .expect("typed local subscription response");

        let response = subscription_payload_as_local_stream_response(
            &config,
            "/v1/chat/completions",
            r#"{"model":"claude-test","stream":true,"messages":[]}"#,
            payload,
        )
        .expect("native response");
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );
        let body = crate::test_body_bytes(response.into_body())
            .await
            .expect("stream body");
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("chat.completion"), "{body}");
        assert!(body.contains("local stream"), "{body}");
        assert!(!body.contains("[DONE]"), "{body}");
    }

    #[test]
    fn response_shape_matrix_covers_all_protocol_pairs() {
        let fixtures = [
            (
                "openai_chat",
                include_str!("../../../tests/fixtures/protocol-v2/openai-chat/basic-tools.json"),
                include_str!("../../../tests/fixtures/protocol-v2/openai-chat/basic-tools.sse"),
            ),
            (
                "openai_responses",
                include_str!("../../../tests/fixtures/protocol-v2/openai-responses/basic-tools.json"),
                include_str!("../../../tests/fixtures/protocol-v2/openai-responses/basic-tools.sse"),
            ),
            (
                "anthropic_messages",
                include_str!(
                    "../../../tests/fixtures/protocol-v2/anthropic-messages/basic-tools.json"
                ),
                include_str!("../../../tests/fixtures/protocol-v2/anthropic-messages/basic-tools.sse"),
            ),
            (
                "gemini_native",
                include_str!("../../../tests/fixtures/protocol-v2/gemini-native/basic-tools.json"),
                include_str!("../../../tests/fixtures/protocol-v2/gemini-native/basic-tools.sse"),
            ),
        ];
        let inbound_protocols = [
            "openai_chat",
            "openai_responses",
            "anthropic_messages",
            "gemini_native",
        ];

        for (upstream_protocol, fixture, upstream_sse) in fixtures {
            let fixture: serde_json::Value = serde_json::from_str(fixture).expect("fixture");
            let upstream_json = serde_json::to_string(&fixture["response"]).expect("response");
            for inbound_protocol in inbound_protocols {
                let native = inbound_protocol == upstream_protocol;
                let json_to_json = response_body_from_target_as_inbound(
                    &upstream_json,
                    inbound_protocol,
                    upstream_protocol,
                    "source-model",
                )
                .unwrap_or_else(|error| {
                    panic!(
                        "non-stream -> non-stream {upstream_protocol} -> {inbound_protocol}: {error}"
                    )
                });
                serde_json::from_str::<serde_json::Value>(&json_to_json).unwrap_or_else(|error| {
                    panic!("non-stream JSON {upstream_protocol} -> {inbound_protocol}: {error}")
                });

                let json_to_stream = sse_body_from_target_body_as_inbound(
                    &upstream_json,
                    inbound_protocol,
                    upstream_protocol,
                    "source-model",
                )
                .unwrap_or_else(|error| {
                    panic!(
                        "non-stream -> stream {upstream_protocol} -> {inbound_protocol}: {error}"
                    )
                });
                assert!(!json_to_stream.is_empty());
                canonical_stream_events_from_target_sse(
                    &json_to_stream,
                    inbound_protocol,
                    "source-model",
                )
                .unwrap_or_else(|error| {
                    panic!("rendered stream {upstream_protocol} -> {inbound_protocol}: {error}")
                });

                let stream_to_json = sse_body_from_target_as_inbound(
                    upstream_sse,
                    inbound_protocol,
                    upstream_protocol,
                    "source-model",
                )
                .unwrap_or_else(|error| {
                    panic!(
                        "stream -> non-stream {upstream_protocol} -> {inbound_protocol}: {error}"
                    )
                });
                serde_json::from_str::<serde_json::Value>(&stream_to_json).unwrap_or_else(
                    |error| {
                        panic!("buffered JSON {upstream_protocol} -> {inbound_protocol}: {error}")
                    },
                );

                if native {
                    let mut converter = inbound_sse_stream_converter(
                        inbound_protocol,
                        upstream_protocol,
                        "source-model",
                    )
                    .unwrap();
                    assert_eq!(
                        converter.push(upstream_sse.as_bytes()),
                        bytes::Bytes::copy_from_slice(upstream_sse.as_bytes())
                    );
                    assert!(converter.finish().is_empty());
                    continue;
                }

                let events = canonical_stream_events_from_target_sse(
                    upstream_sse,
                    upstream_protocol,
                    "source-model",
                )
                .unwrap_or_else(|error| panic!("parse {upstream_protocol} stream: {error}"));
                let stream_to_stream =
                    sse_from_canonical_stream_events(&events, inbound_protocol, "source-model")
                        .unwrap_or_else(|error| {
                            panic!(
                        "stream -> stream {upstream_protocol} -> {inbound_protocol}: {error}"
                    )
                        });
                assert!(!stream_to_stream.is_empty());
                canonical_stream_events_from_target_sse(
                    &stream_to_stream,
                    inbound_protocol,
                    "source-model",
                )
                .unwrap_or_else(|error| {
                    panic!("converted stream {upstream_protocol} -> {inbound_protocol}: {error}")
                });
            }
        }
    }

    #[test]
    fn local_proxy_auth_requires_configured_key_for_api_paths() {
        let mut cfg = default_config();
        cfg.api_key = "sk-local-test".to_string();
        let headers = HeaderMap::new();

        assert!(!local_proxy_request_authorized(
            "/v1/models",
            "",
            &headers,
            &cfg
        ));
        assert!(!local_proxy_request_authorized(
            "/api/me", "", &headers, &cfg
        ));
        assert!(local_proxy_request_authorized(
            "/healthz", "", &headers, &cfg
        ));

        let mut bearer_headers = HeaderMap::new();
        bearer_headers.insert(
            "authorization",
            "Bearer sk-local-test".parse().expect("header"),
        );
        assert!(local_proxy_request_authorized(
            "/v1/models",
            "",
            &bearer_headers,
            &cfg
        ));

        let mut api_key_headers = HeaderMap::new();
        api_key_headers.insert("x-api-key", "sk-local-test".parse().expect("header"));
        assert!(local_proxy_request_authorized(
            "/api/me",
            "",
            &api_key_headers,
            &cfg
        ));

        let mut gemini_headers = HeaderMap::new();
        gemini_headers.insert("x-goog-api-key", "sk-local-test".parse().expect("header"));
        assert!(local_proxy_request_authorized(
            "/gemini/v1beta/models",
            "",
            &gemini_headers,
            &cfg
        ));
        assert!(local_proxy_request_authorized(
            "/gemini/v1beta/models",
            "alt=sse&key=sk-local-test",
            &HeaderMap::new(),
            &cfg
        ));
        assert!(!local_proxy_request_authorized(
            "/api/me",
            "key=sk-local-test",
            &HeaderMap::new(),
            &cfg
        ));

        cfg.allow_lan_access = true;
        assert!(local_proxy_request_authorized(
            "/v1/models",
            "",
            &bearer_headers,
            &cfg
        ));
        assert!(!local_proxy_request_authorized(
            "/v1/models",
            "",
            &HeaderMap::new(),
            &cfg
        ));

        cfg.api_key = String::new();
        assert!(!local_proxy_request_authorized(
            "/v1/models",
            "",
            &api_key_headers,
            &cfg
        ));
    }

    #[test]
    fn lan_share_member_key_requires_lan_access_and_only_resolves_on_restricted_http() {
        let mut cfg = default_config();
        cfg.api_key = "sk-owner".to_string();
        let members = vec![LanShareMember {
            id: "member-a".to_string(),
            name: "Office A".to_string(),
            api_key: "cst-lan-member-a".to_string(),
            enabled: true,
            weekly_token_limit: 50_000,
        }];
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            "Bearer cst-lan-member-a".parse().expect("member header"),
        );

        assert!(local_proxy_request_identity_with_members(
            "/v1/models",
            "",
            &headers,
            &cfg,
            &members,
        )
        .is_none());

        cfg.allow_lan_access = true;
        let identity = local_proxy_request_identity_with_members(
            "/v1/models",
            "",
            &headers,
            &cfg,
            &members,
        )
            .expect("LAN member identity");
        let LocalProxyRequestIdentity::LanShareMember { member, .. } = identity else {
            panic!("member key must not resolve as the owner");
        };
        assert_eq!(member.id, "member-a");
        assert!(!local_proxy_request_authorized(
            "/v1/models",
            "",
            &headers,
            &cfg,
        ));
    }

    #[tokio::test]
    async fn models_endpoint_merges_ready_local_catalog_when_platform_is_preferred() {
        let platform_models = warp::path!("v1" / "models").map(|| {
            warp::reply::json(&serde_json::json!({
                "object": "list",
                "data": [
                    {"id": "platform-live-model", "object": "model", "owned_by": "platform"}
                ]
            }))
        });
        let (platform_addr, platform_server) =
            crate::bind_ephemeral!(platform_models, ([127, 0, 0, 1], 0));
        tokio::spawn(platform_server);

        let mut cfg = default_config();
        cfg.listen = "127.0.0.1:0".to_string();
        cfg.api_key = "sk-local-models".to_string();
        cfg.account_device_api_key = "sk-platform-device".to_string();
        cfg.prefer_local_supply = false;
        cfg.endpoints = vec![Endpoint {
            server_id: String::new(),
            name: "platform".to_string(),
            base_url: format!("http://{platform_addr}"),
            supplier_ws_url: String::new(),
            supplier_quic_url: String::new(),
            enabled: true,
        }];
        cfg.channels = vec![local_model_channel(
            &["local-live-model", "PLATFORM-LIVE-MODEL"],
            "http://127.0.0.1:9/v1",
        )];
        let shared = Arc::new(ProxyShared::from_config(
            normalize_config(cfg),
            Client::new(),
        ));
        let routes = warp::any()
            .and(warp::method())
            .and(warp::path::full())
            .and(optional_raw_query())
            .and(warp::header::headers_cloned())
            .and(warp::body::bytes())
            .and(with_shared(shared))
            .and_then(proxy_request);
        let (proxy_addr, proxy_server) = crate::bind_ephemeral!(routes, ([127, 0, 0, 1], 0));
        tokio::spawn(proxy_server);

        let value: serde_json::Value = Client::new()
            .get(format!("http://{proxy_addr}/v1/models"))
            .bearer_auth("sk-local-models")
            .send()
            .await
            .expect("models response")
            .json()
            .await
            .expect("models json");
        let ids: Vec<_> = value["data"]
            .as_array()
            .expect("model list")
            .iter()
            .filter_map(|item| item["id"].as_str())
            .collect();

        assert_eq!(ids, vec!["local-live-model", "platform-live-model"]);
    }

    fn model_catalog_test_shared(
        platform_addr: std::net::SocketAddr,
        upstream_timeout: Duration,
    ) -> Arc<ProxyShared> {
        let mut cfg = default_config();
        cfg.listen = "127.0.0.1:0".to_string();
        cfg.api_key = "sk-local-models".to_string();
        cfg.account_device_api_key = "sk-platform-device".to_string();
        cfg.prefer_local_supply = false;
        cfg.endpoints = vec![Endpoint {
            server_id: String::new(),
            name: "platform".to_string(),
            base_url: format!("http://{platform_addr}"),
            supplier_ws_url: String::new(),
            supplier_quic_url: String::new(),
            enabled: true,
        }];
        cfg.channels = vec![local_model_channel(
            &["claude-sonnet-5-5"],
            "http://127.0.0.1:9/v1",
        )];
        let mut shared = ProxyShared::from_config(normalize_config(cfg), Client::new());
        shared.model_catalog_upstream_timeout = upstream_timeout;
        Arc::new(shared)
    }

    #[tokio::test]
    async fn model_catalog_timeout_uses_stale_cache_on_every_surface() {
        let slow = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let slow_filter = slow.clone();
        let platform = warp::path::full().and_then(move |path: warp::path::FullPath| {
            let slow = slow_filter.clone();
            async move {
                if slow.load(std::sync::atomic::Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                let payload = match path.as_str() {
                    "/gemini/v1beta/models" => serde_json::json!({
                        "models": [{
                            "id": "platform-only-model",
                            "name": "models/platform-only-model"
                        }]
                    }),
                    _ => serde_json::json!({
                        "object": "list",
                        "data": [{
                            "id": "platform-only-model",
                            "object": "model",
                            "owned_by": "platform"
                        }]
                    }),
                };
                Ok::<_, Infallible>(warp::reply::json(&payload))
            }
        });
        let (platform_addr, platform_server) =
            crate::bind_ephemeral!(platform, ([127, 0, 0, 1], 0));
        tokio::spawn(platform_server);
        let shared = model_catalog_test_shared(platform_addr, Duration::from_millis(50));
        let cases = [
            (crate::surface::ApiSurface::OpenAi, "/v1/models"),
            (
                crate::surface::ApiSurface::Anthropic,
                "/anthropic/v1/models",
            ),
            (
                crate::surface::ApiSurface::Gemini,
                "/gemini/v1beta/models",
            ),
        ];

        for (surface, path) in cases {
            let response = forward_with_failover(
                warp::http::Method::GET,
                path,
                "page=1",
                HeaderMap::new(),
                bytes::Bytes::new(),
                &shared,
            )
            .await
            .unwrap_or_else(|error| panic!("warm {path}: {error}"));
            assert!(response.headers().get(MODEL_CATALOG_CACHE_HEADER).is_none());
            let body = crate::test_body_bytes(response.into_body())
                .await
                .expect("warm model catalog body");
            assert!(model_catalog_body_has_models(surface, &body), "{path}");
        }

        slow.store(true, std::sync::atomic::Ordering::SeqCst);
        for cached in shared.model_catalog_snapshots.lock().unwrap().values_mut() {
            cached.received_at -= MODEL_CATALOG_FRESH_TTL;
        }
        for (surface, path) in cases {
            let response = tokio::time::timeout(
                Duration::from_secs(1),
                forward_with_failover(
                    warp::http::Method::GET,
                    path,
                    "page=1",
                    HeaderMap::new(),
                    bytes::Bytes::new(),
                    &shared,
                ),
            )
            .await
            .unwrap_or_else(|_| panic!("stale fallback exceeded deadline for {path}"))
            .unwrap_or_else(|error| panic!("stale {path}: {error}"));
            assert_eq!(
                response
                    .headers()
                    .get(MODEL_CATALOG_CACHE_HEADER)
                    .and_then(|value| value.to_str().ok()),
                Some("stale"),
                "{path}"
            );
            let body = crate::test_body_bytes(response.into_body())
                .await
                .expect("stale model catalog body");
            assert!(model_catalog_body_has_models(surface, &body), "{path}");
            assert!(String::from_utf8_lossy(&body).contains("local_supplier"), "{path}");
        }
    }

    #[tokio::test]
    async fn cold_model_catalog_timeout_uses_ready_local_models_on_every_surface() {
        let platform = warp::path::full().and_then(|_: warp::path::FullPath| async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            Ok::<_, Infallible>(warp::reply::json(&serde_json::json!({
                "object": "list",
                "data": [{"id": "too-late"}]
            })))
        });
        let (platform_addr, platform_server) =
            crate::bind_ephemeral!(platform, ([127, 0, 0, 1], 0));
        tokio::spawn(platform_server);
        let shared = model_catalog_test_shared(platform_addr, Duration::from_millis(50));

        for (surface, path) in [
            (crate::surface::ApiSurface::OpenAi, "/v1/models"),
            (
                crate::surface::ApiSurface::Anthropic,
                "/anthropic/v1/models",
            ),
            (
                crate::surface::ApiSurface::Gemini,
                "/gemini/v1beta/models",
            ),
        ] {
            let response = tokio::time::timeout(
                Duration::from_secs(1),
                forward_with_failover(
                    warp::http::Method::GET,
                    path,
                    "",
                    HeaderMap::new(),
                    bytes::Bytes::new(),
                    &shared,
                ),
            )
            .await
            .unwrap_or_else(|_| panic!("cold fallback exceeded deadline for {path}"))
            .unwrap_or_else(|error| panic!("cold {path}: {error}"));
            assert!(response.headers().get(MODEL_CATALOG_CACHE_HEADER).is_none());
            let body = crate::test_body_bytes(response.into_body())
                .await
                .expect("cold model catalog body");
            assert!(model_catalog_body_has_models(surface, &body), "{path}");
            assert!(String::from_utf8_lossy(&body).contains("local_supplier"), "{path}");
        }
    }

    #[tokio::test]
    async fn model_catalog_deadline_does_not_limit_generation_requests() {
        let platform = warp::path::full().and_then(|_: warp::path::FullPath| async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            Ok::<_, Infallible>(warp::reply::json(&serde_json::json!({
                "id": "generation-response",
                "choices": []
            })))
        });
        let (platform_addr, platform_server) =
            crate::bind_ephemeral!(platform, ([127, 0, 0, 1], 0));
        tokio::spawn(platform_server);
        let mut cfg = default_config();
        cfg.account_device_api_key = "sk-platform-device".to_string();
        cfg.allow_model_substitution = false;
        cfg.endpoints = vec![Endpoint {
            server_id: String::new(),
            name: "platform".to_string(),
            base_url: format!("http://{platform_addr}"),
            supplier_ws_url: String::new(),
            supplier_quic_url: String::new(),
            enabled: true,
        }];
        cfg.channels.clear();
        let mut shared = ProxyShared::from_config(normalize_config(cfg), Client::new());
        shared.model_catalog_upstream_timeout = Duration::from_millis(20);
        let shared = Arc::new(shared);

        let response = tokio::time::timeout(
            Duration::from_secs(1),
            forward_with_failover(
                warp::http::Method::POST,
                "/v1/chat/completions",
                "",
                HeaderMap::new(),
                bytes::Bytes::from_static(br#"{"model":"gpt-test","messages":[]}"#),
                &shared,
            ),
        )
        .await
        .expect("generation request completed within its normal timeout")
        .expect("generation response");

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn model_catalog_auth_rejection_clears_the_matching_cache() {
        let platform = warp::path::full().map(|_: warp::path::FullPath| {
            warp::reply::with_status(
                warp::reply::json(&serde_json::json!({
                    "error": {"message": "unauthorized"}
                })),
                StatusCode::UNAUTHORIZED,
            )
        });
        let (platform_addr, platform_server) =
            crate::bind_ephemeral!(platform, ([127, 0, 0, 1], 0));
        tokio::spawn(platform_server);
        let shared = model_catalog_test_shared(platform_addr, Duration::from_millis(50));
        let cached_body = bytes::Bytes::from_static(
            br#"{"object":"list","data":[{"id":"cached-model"}]}"#,
        );
        shared.remember_model_catalog_snapshot(
            crate::surface::ApiSurface::OpenAi,
            "",
            "sk-platform-device",
            &cached_body,
        );
        shared.remember_model_catalog_snapshot(
            crate::surface::ApiSurface::OpenAi,
            "page=2",
            "sk-platform-device",
            &cached_body,
        );
        assert!(shared
            .cached_model_catalog_response(crate::surface::ApiSurface::OpenAi, "")
            .expect("seeded cache lookup")
            .is_some());
        assert!(shared
            .cached_model_catalog_response(crate::surface::ApiSurface::OpenAi, "page=2")
        .expect("seeded query cache lookup")
            .is_some());

        for cached in shared.model_catalog_snapshots.lock().unwrap().values_mut() {
            cached.received_at -= MODEL_CATALOG_FRESH_TTL;
        }

        forward_with_failover(
            warp::http::Method::GET,
            "/v1/models",
            "",
            HeaderMap::new(),
            bytes::Bytes::new(),
            &shared,
        )
        .await
        .expect("local response after platform auth rejection");

        assert!(shared
            .cached_model_catalog_response(crate::surface::ApiSurface::OpenAi, "")
            .expect("post-auth-rejection cache lookup")
            .is_none());
        assert!(shared
            .cached_model_catalog_response(crate::surface::ApiSurface::OpenAi, "page=2")
            .expect("post-auth-rejection query cache lookup")
            .is_some());
    }

    #[test]
    fn model_catalog_cache_does_not_cross_platform_credentials() {
        let mut cfg = default_config();
        cfg.account_device_api_key = "sk-platform-old".to_string();
        let shared = ProxyShared::from_config(normalize_config(cfg), Client::new());
        let body = bytes::Bytes::from_static(
            br#"{"object":"list","data":[{"id":"cached-model"}]}"#,
        );
        shared.remember_model_catalog_snapshot(
            crate::surface::ApiSurface::OpenAi,
            "page=1",
            "sk-platform-old",
            &body,
        );
        assert!(shared
            .cached_model_catalog_response(crate::surface::ApiSurface::OpenAi, "page=1")
            .expect("old-key cache lookup")
            .is_some());

        *shared.platform_api_key.lock().expect("platform key lock") =
            "sk-platform-new".to_string();
        assert!(shared
            .cached_model_catalog_response(crate::surface::ApiSurface::OpenAi, "page=1")
            .expect("new-key cache lookup")
            .is_none());

        *shared.platform_api_key.lock().expect("platform key lock") =
            "sk-platform-old".to_string();
        shared.clear_model_catalog_snapshot(
            crate::surface::ApiSurface::OpenAi,
            "page=1",
            "sk-platform-new",
        );
        assert!(shared
            .cached_model_catalog_response(crate::surface::ApiSurface::OpenAi, "page=1")
            .expect("mismatched clear lookup")
            .is_some());
        shared.clear_model_catalog_snapshot(
            crate::surface::ApiSurface::OpenAi,
            "page=1",
            "sk-platform-old",
        );
        assert!(shared
            .cached_model_catalog_response(crate::surface::ApiSurface::OpenAi, "page=1")
            .expect("cleared cache lookup")
            .is_none());
    }

    #[test]
    fn model_catalog_cache_does_not_cross_query() {
        let mut cfg = default_config();
        cfg.account_device_api_key = "sk-platform".to_string();
        let shared = ProxyShared::from_config(normalize_config(cfg), Client::new());
        let body = bytes::Bytes::from_static(
            br#"{"object":"list","data":[{"id":"verified-model"}]}"#,
        );
        shared.remember_model_catalog_snapshot(
            crate::surface::ApiSurface::OpenAi,
            "",
            "sk-platform",
            &body,
        );

        assert!(shared
            .cached_model_catalog_response(crate::surface::ApiSurface::OpenAi, "")
            .expect("matching query cache lookup")
            .is_some());
        assert!(shared
            .cached_model_catalog_response(crate::surface::ApiSurface::OpenAi, "page=2")
            .expect("different query cache lookup")
            .is_none());
    }

    #[test]
    fn local_gemini_query_auth_removes_only_the_exact_used_segment() {
        let mut cfg = default_config();
        cfg.api_key = "local-proxy-key".to_string();
        let raw = "tag=one&k%65y=local-proxy-key&key=semantic&escape=%2f&empty=&bare";
        assert_eq!(
            strip_local_auth_query(
                "/gemini/v1beta/models/gemini:generateContent",
                raw,
                &HeaderMap::new(),
                &cfg,
            ),
            "tag=one&key=semantic&escape=%2f&empty=&bare"
        );
    }

    #[test]
    fn local_gemini_query_auth_removes_every_exact_matching_segment_only() {
        let mut cfg = default_config();
        cfg.api_key = "local-proxy-key".to_string();
        let raw = concat!(
            "key=local-proxy-key&tag=one&k%65y=local-proxy-key&",
            "key=semantic&Key=local-proxy-key&key=local-proxy-key%2F&empty=&bare"
        );
        assert_eq!(
            strip_local_auth_query(
                "/gemini/v1beta/models/gemini:generateContent",
                raw,
                &HeaderMap::new(),
                &cfg,
            ),
            "tag=one&key=semantic&Key=local-proxy-key&key=local-proxy-key%2F&empty=&bare"
        );
    }

    #[test]
    fn valid_header_presentation_preserves_matching_query_presentations() {
        let mut cfg = default_config();
        cfg.api_key = "local-proxy-key".to_string();
        let mut headers = HeaderMap::new();
        headers.insert("x-goog-api-key", "local-proxy-key".parse().unwrap());
        let raw = "key=local-proxy-key&k%65y=local-proxy-key&key=semantic";

        assert_eq!(
            strip_local_auth_query(
                "/gemini/v1beta/models/gemini:generateContent",
                raw,
                &headers,
                &cfg,
            ),
            raw
        );
    }

    #[test]
    fn invalid_header_does_not_hide_valid_query_presentation() {
        let mut cfg = default_config();
        cfg.api_key = "local-proxy-key".to_string();
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer invalid-key".parse().unwrap());
        let raw = "key=local-proxy-key&tag=one&k%65y=local-proxy-key&key=semantic";

        assert_eq!(
            strip_local_auth_query(
                "/gemini/v1beta/models/gemini:generateContent",
                raw,
                &headers,
                &cfg,
            ),
            "tag=one&key=semantic"
        );
    }

    #[test]
    fn local_header_auth_preserves_semantic_key_query_bytes_on_every_surface() {
        let mut cfg = default_config();
        cfg.api_key = "local-proxy-key".to_string();
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer local-proxy-key".parse().unwrap());
        let raw = "key=semantic&k%65y=second&tag=&bare";
        for path in [
            "/v1/future",
            "/anthropic/v1/future",
            "/gemini/v1beta/future",
        ] {
            assert_eq!(strip_local_auth_query(path, raw, &headers, &cfg), raw);
        }
    }

    #[tokio::test]
    async fn models_endpoint_uses_local_catalog_without_platform_login_or_connection() {
        let mut cfg = default_config();
        cfg.listen = "127.0.0.1:0".to_string();
        cfg.account_device_api_key.clear();
        cfg.prefer_local_supply = false;
        cfg.endpoints = vec![Endpoint {
            server_id: String::new(),
            name: "offline-platform".to_string(),
            base_url: "http://127.0.0.1:9".to_string(),
            supplier_ws_url: String::new(),
            supplier_quic_url: String::new(),
            enabled: true,
        }];
        cfg.channels = vec![local_model_channel(
            &["Local-Model-A", "local-model-a", "local-model-b"],
            "http://127.0.0.1:11434/v1",
        )];
        let shared = Arc::new(ProxyShared::from_config(
            normalize_config(cfg),
            Client::new(),
        ));

        let response = forward_with_failover(
            warp::http::Method::GET,
            "/v1/models",
            "",
            HeaderMap::new(),
            bytes::Bytes::new(),
            &shared,
        )
        .await
        .expect("local model response");
        let body = crate::test_body_bytes(response.into_body())
            .await
            .expect("models body");
        let value: serde_json::Value = serde_json::from_slice(&body).expect("models json");
        let ids: Vec<_> = value["data"]
            .as_array()
            .expect("model list")
            .iter()
            .filter_map(|item| item["id"].as_str())
            .collect();

        assert_eq!(ids, vec!["local-model-a", "local-model-b"]);
    }

    #[tokio::test]
    async fn persisted_user_model_compatibility_substitutes_a_ready_local_model_offline() {
        let response_body = br#"{"id":"local","choices":[]}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            response_body.len()
        )
        .into_bytes()
        .into_iter()
        .chain(response_body.iter().copied())
        .collect();
        let (upstream_base_url, captured, capture_task) = capture_one_http_request(response).await;

        let mut cfg = default_config();
        cfg.account_platform_id = "platform-1".to_string();
        cfg.account_user_id = "user-1".to_string();
        cfg.account_device_api_key.clear();
        cfg.prefer_local_supply = true;
        cfg.allow_model_substitution = true;
        cfg.endpoints.clear();
        cfg.channels = vec![verified_openai_channel(
            "compatible-local",
            &["model-b"],
            &format!("{upstream_base_url}/v1"),
        )];
        cfg.model_compatibility_profiles.insert(
            model_compatibility_profile_key("platform-1", "user-1").expect("profile key"),
            LocalModelCompatibilityProfile {
                platform_id: "platform-1".to_string(),
                user_id: "user-1".to_string(),
                base_release_id: "release-1".to_string(),
                model_version_id: "models-1".to_string(),
                compatibility_version_id: "compat-1".to_string(),
                revision: 1,
                model_groups: vec![ModelCompatibilityGroupConfig {
                    id: "compatible".to_string(),
                    label: "Compatible".to_string(),
                    description: String::new(),
                    aliases: vec!["model-family".to_string()],
                    models: vec!["model-b".to_string()],
                    match_models: vec!["model-a".to_string(), "model-b".to_string()],
                    disabled: false,
                }],
                template_model_groups: Vec::new(),
                catalog_models: Vec::new(),
                sync_status: "synced".to_string(),
                customized: true,
                pending_reset: false,
                updated_at_unix_ms: 1,
            },
        );
        let shared = Arc::new(ProxyShared::from_config(
            normalize_config(cfg),
            Client::new(),
        ));

        let response = forward_with_failover(
            warp::http::Method::POST,
            "/v1/chat/completions",
            "",
            HeaderMap::new(),
            bytes::Bytes::from_static(br#"{"model":"model-a","messages":[]}"#),
            &shared,
        )
        .await
        .expect("compatible local response");
        assert_eq!(response.status(), StatusCode::OK);

        let captured = captured.await.expect("captured local request");
        let body = decoded_raw_http_body(&captured.headers, &captured.body);
        let payload: serde_json::Value =
            serde_json::from_slice(&body).expect("captured local request body");
        assert_eq!(payload["model"], "model-b");
        capture_task.await.expect("capture task");
    }

    #[tokio::test]
    async fn logged_out_fidelity_skips_platform_and_reaches_local_compatibility() {
        let platform_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let platform_calls_filter = platform_calls.clone();
        let platform = warp::any().map(move || {
            platform_calls_filter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            warp::reply::with_status(
                warp::reply::json(&serde_json::json!({
                    "error": {"message": "invalid api key"}
                })),
                StatusCode::UNAUTHORIZED,
            )
        });
        let (platform_addr, platform_server) =
            crate::bind_ephemeral!(platform, ([127, 0, 0, 1], 0));
        let platform_task = tokio::spawn(platform_server);

        let local_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let local_calls_filter = local_calls.clone();
        let local = warp::any().map(move || {
            local_calls_filter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            warp::reply::json(&serde_json::json!({
                "id": "local-compatible",
                "source": "local-compatible",
                "choices": []
            }))
        });
        let (local_addr, local_server) =
            crate::bind_ephemeral!(local, ([127, 0, 0, 1], 0));
        let local_task = tokio::spawn(local_server);

        let mut cfg = default_config();
        cfg.account_device_api_key.clear();
        cfg.prefer_local_supply = true;
        cfg.endpoints = vec![Endpoint {
            server_id: String::new(),
            name: "configured-but-logged-out-platform".to_string(),
            base_url: format!("http://{platform_addr}"),
            supplier_ws_url: String::new(),
            supplier_quic_url: String::new(),
            enabled: true,
        }];
        cfg.channels = vec![verified_openai_channel(
            "local-compatible",
            &["model-b"],
            &format!("http://{local_addr}/v1"),
        )];
        configure_model_compatibility_pair(&mut cfg, "model-a", "model-b");
        let shared = Arc::new(ProxyShared::from_config(
            normalize_config(cfg),
            Client::new(),
        ));

        let response = forward_with_failover(
            warp::http::Method::POST,
            "/v1/chat/completions",
            "",
            HeaderMap::new(),
            bytes::Bytes::from_static(br#"{"model":"model-a","messages":[]}"#),
            &shared,
        )
        .await
        .expect("local compatible response");
        let body = crate::test_body_bytes(response.into_body())
            .await
            .expect("local compatible body");
        let payload: serde_json::Value =
            serde_json::from_slice(&body).expect("local compatible json");

        assert_eq!(payload["source"], "local-compatible");
        assert_eq!(
            platform_calls.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert_eq!(local_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        platform_task.abort();
        local_task.abort();
    }

    #[tokio::test]
    async fn subscription_token_count_fallback_stops_before_compatible_platform_forwarding() {
        let platform_modes = Arc::new(StdMutex::new(Vec::new()));
        let captured_modes = platform_modes.clone();
        let native_count_available = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let count_available = native_count_available.clone();
        let platform = warp::method()
            .and(warp::path::full())
            .and(warp::header::optional::<String>(
                PLATFORM_MODEL_ROUTE_MODE_HEADER,
            ))
            .map(
                move |method: warp::http::Method, path: warp::path::FullPath, mode: Option<String>| {
                    if method != warp::http::Method::POST
                        || path.as_str() != "/anthropic/v1/messages/count_tokens"
                    {
                        return warp::reply::with_status("ok", StatusCode::OK).into_response();
                    }
                    let mode = mode.unwrap_or_default();
                    captured_modes.lock().unwrap().push(mode.clone());
                    if count_available.load(std::sync::atomic::Ordering::SeqCst) {
                        return warp::reply::json(&serde_json::json!({"input_tokens":73}))
                            .into_response();
                    }
                    let response = warp::reply::with_status(
                        warp::reply::json(&serde_json::json!({"error":{"message":"no exact route"}})),
                        StatusCode::SERVICE_UNAVAILABLE,
                    );
                    let response = warp::reply::with_header(
                        response,
                        PLATFORM_MODEL_ROUTE_MODE_APPLIED_HEADER,
                        mode,
                    );
                    let response =
                        warp::reply::with_header(response, PLATFORM_UPSTREAM_ATTEMPTS_USED_HEADER, "0");
                    warp::reply::with_header(response, PLATFORM_MODEL_FALLBACK_SAFE_HEADER, "1")
                        .into_response()
                },
            );
        let (address, server) = crate::bind_ephemeral!(platform, ([127, 0, 0, 1], 0));
        let task = tokio::spawn(server);

        for logged_in in [false, true] {
            let mut config = default_config();
            config.account_device_api_key = if logged_in { "count-fixture-key" } else { "" }.into();
            config.prefer_local_supply = true;
            config.endpoints = vec![Endpoint {
                server_id: String::new(),
                name: "count-platform".into(),
                base_url: format!("http://{address}"),
                supplier_ws_url: String::new(),
                supplier_quic_url: String::new(),
                enabled: true,
            }];
            config.channels = vec![openai_subscription_channel(&["count-local-model"])];
            config.channels[0].id = format!("count-route-{logged_in}");
            config.channels[0].subscription.credential_ref = "missing-count-fixture".into();
            configure_model_compatibility_pair(
                &mut config,
                "count-requested-model",
                "count-local-model",
            );
            config.platform_id = config.account_platform_id.clone();
            let shared = Arc::new(ProxyShared::from_config(
                normalize_config(config),
                Client::new(),
            ));
            let response = forward_with_failover(
                    warp::http::Method::POST, "/anthropic/v1/messages/count_tokens", "beta=true",
                    HeaderMap::new(),
                    bytes::Bytes::from_static(br#"{"model":"count-requested-model","messages":[{"role":"user","content":"count me"}]}"#),
                    &shared,
                ).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.headers()["x-const-api-token-count-estimated"],
                "true"
            );
            let body = crate::test_body_bytes(response.into_body()).await.unwrap();
            assert!(
                serde_json::from_slice::<serde_json::Value>(&body).unwrap()["input_tokens"]
                    .as_u64()
                    .unwrap()
                    > 0
            );
            let modes = platform_modes.lock().unwrap();
            if logged_in {
                assert_eq!(
                    *modes,
                    vec!["exact-only"],
                    "preserve exact-model priority; no compatible platform round trip"
                );
                drop(modes);
                let path = "/anthropic/v1/messages/count_tokens";
                let mut headers = HeaderMap::new();
                headers.insert("session_id", "count-stable-session".parse().unwrap());
                let body = bytes::Bytes::from_static(br#"{"model":"count-requested-model","messages":[{"role":"user","content":"count me"}]}"#);
                let key = local_model_route_affinity_key(path, &headers, &body).unwrap();
                let config = shared.config_snapshot();
                let context = local_model_route_preference_context(&config, true, true);
                let route = local_model_route_key(&config.channels[0], "count-local-model");
                shared.promote_local_model_route(
                    &key,
                    &route,
                    context,
                    now_unix(),
                    std::time::Instant::now(),
                );
                native_count_available.store(true, std::sync::atomic::Ordering::SeqCst);
                let response =
                    forward_with_failover(warp::http::Method::POST, path, "", headers, body, &shared)
                        .await
                        .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                assert!(
                    response
                        .headers()
                        .get("x-const-api-token-count-estimated")
                        .is_none()
                );
                assert_eq!(
                    shared.preferred_local_model_route(&key, context, now_unix()),
                    Some(route),
                    "a successful platform count must not displace the last successful generation route",
                );
            } else {
                assert!(modes.is_empty(), "offline counting must stay local");
            }
        }
        task.abort();
    }

    #[tokio::test]
    async fn model_inventory_filters_platform_stages_in_both_supply_orders_but_preserves_continuations()
    {
        let posts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let captured = posts.clone();
        let platform = warp::method().map(move |method: warp::http::Method| {
                if method == warp::http::Method::GET {
                    warp::reply::json(&serde_json::json!({"object":"account_model_compatibility",
                        "aliases":{"count-requested-model":"count-local-model"},
                        "routing_model_inventory":{"schema_version":1,"models":["unrelated"],"identity_aliases":{}}
                    })).into_response()
                } else {
                    captured.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    warp::reply::json(&serde_json::json!({"input_tokens":5})).into_response()
                }
            });
        let (address, server) = crate::bind_ephemeral!(platform, ([127, 0, 0, 1], 0));
        let task = tokio::spawn(server);
        for prefer_local in [true, false] {
            let mut config = default_config();
            config.account_platform_id = "inventory-test".into();
            config.platform_id = "inventory-test".into();
            config.account_user_id = "inventory-user".into();
            config.account_device_api_key = "fixture-key".into();
            config.prefer_local_supply = prefer_local;
            config.endpoints = vec![Endpoint {
                server_id: String::new(),
                name: "inventory".into(),
                base_url: format!("http://{address}"),
                supplier_ws_url: String::new(),
                supplier_quic_url: String::new(),
                enabled: true,
            }];
            config.channels = vec![openai_subscription_channel(&["count-local-model"])];
            config.channels[0].subscription.credential_ref = "missing-count-fixture".into();
            configure_model_compatibility_pair(
                &mut config,
                "count-requested-model",
                "count-local-model",
            );
            config.platform_id = config.account_platform_id.clone();
            let cache = Arc::new(StdMutex::new(
                crate::model_compatibility::ModelCompatibilityHttpCache::default(),
            ));
            crate::model_compatibility::load_model_inventory_fixture(&config, &cache)
                .await
                .unwrap();
            let mut shared = ProxyShared::from_config(normalize_config(config.clone()), Client::new());
            shared.model_compatibility_http_cache = Some(cache.clone());
            let shared = Arc::new(shared);
            let before = posts.load(std::sync::atomic::Ordering::SeqCst);
            for (path, body) in [
                (
                    "/anthropic/v1/messages/count_tokens",
                    r#"{"model":"count-requested-model","messages":[{"role":"user","content":"count me"}]}"#,
                ),
                (
                    "/v1/responses/input_tokens",
                    r#"{"model":"count-requested-model","input":"count me"}"#,
                ),
                (
                    "/gemini/v1beta/models/count-requested-model:countTokens",
                    r#"{"contents":[{"parts":[{"text":"count me"}]}]}"#,
                ),
            ] {
                let response = forward_with_failover(
                    warp::http::Method::POST,
                    path,
                    "",
                    HeaderMap::new(),
                    bytes::Bytes::from(body),
                    &shared,
                )
                .await
                .unwrap();
                assert_eq!(
                    response.status(),
                    StatusCode::OK,
                    "{path} prefer_local={prefer_local}"
                );
                assert_eq!(
                    response.headers()["x-const-api-token-count-estimated"],
                    "true"
                );
            }
            assert_eq!(
                posts.load(std::sync::atomic::Ordering::SeqCst),
                before,
                "no platform POST needed in either fidelity stage"
            );
            config.channels.clear();
            config.allow_model_substitution = false;
            let mut shared = ProxyShared::from_config(config, Client::new());
            shared.model_compatibility_http_cache = Some(cache);
            let shared = Arc::new(shared);
            for (path, body) in [
                ("/v1/responses", r#"{"model":"missing","previous_response_id":"resp_owned","input":"continue"}"#),
                ("/v1/responses/input_tokens", r#"{"model":"missing","previous_response_id":"resp_owned","input":"count"}"#),
                ("/v1/responses/input_tokens", r#"{"model":"missing","conversation":"conv_owned","input":"count"}"#),
                ("/v1/responses/input_tokens", r#"{"model":"missing","input":[{"role":"user","content":[{"type":"input_file","file_id":"file_owned"}]}]}"#),
                ("/v1/chat/completions", r#"{"model":"missing","messages":[{"role":"user","content":[{"type":"file","file":{"file_id":"file_owned"}}]}]}"#),
                ("/anthropic/v1/messages/count_tokens", r#"{"model":"missing","messages":[{"role":"user","content":[{"type":"document","source":{"type":"file","file_id":"file_owned"}}]}]}"#),
                ("/gemini/v1beta/models/missing:countTokens", r#"{"contents":[{"parts":[{"fileData":{"fileUri":"https://generativelanguage.googleapis.com/v1beta/files/owned"}}]}]}"#),
                ("/gemini/v1beta/models/missing:countTokens", r#"{"cachedContent":"cachedContents/owned","contents":[]}"#),
                ("/gemini/v1beta/models/missing:countTokens", r#"{"generateContentRequest":{"model":"models/missing","cachedContent":"cachedContents/owned","contents":[]}}"#),
                ("/gemini/v1beta/models/missing:generateContent", r#"{"cachedContent":"cachedContents/owned","contents":[{"role":"user","parts":[{"text":"continue"}]}]}"#),
            ] {
                let before = posts.load(std::sync::atomic::Ordering::SeqCst);
                let response = forward_with_failover(
                    warp::http::Method::POST,
                    path,
                    "",
                    HeaderMap::new(),
                    bytes::Bytes::from(body),
                    &shared,
                )
                .await
                .unwrap();
                assert_eq!(response.status(), StatusCode::OK, "{path} prefer_local={prefer_local}");
                assert_eq!(
                    posts.load(std::sync::atomic::Ordering::SeqCst),
                    before + 1,
                    "{path}: resources and continuations must still reach the platform",
                );
            }
        }
        task.abort();
    }

    #[tokio::test]
    async fn unknown_cached_content_never_reaches_a_compatible_local_model() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = calls.clone();
        let upstream = warp::any().map(move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            warp::reply::json(&serde_json::json!({"totalTokens":12}))
        });
        let (address, server) = crate::bind_ephemeral!(upstream, ([127, 0, 0, 1], 0));
        let task = tokio::spawn(server);
        let mut config = default_config();
        config.account_device_api_key.clear();
        config.endpoints.clear();
        config.channels = vec![gemini_api_channel("unrelated", "model-b", &format!("http://{address}/v1beta"))];
        configure_model_compatibility_pair(&mut config, "model-a", "model-b");
        let shared = Arc::new(ProxyShared::from_config(normalize_config(config), Client::new()));
        for (path, body) in [
            ("/gemini/v1beta/models/model-a:generateContent", r#"{"cachedContent":"cachedContents/unknown","contents":[{"role":"user","parts":[{"text":"continue"}]}]}"#),
            ("/gemini/v1beta/models/model-a:countTokens", r#"{"generateContentRequest":{"model":"models/model-a","cachedContent":"cachedContents/unknown","contents":[]}}"#),
        ] {
            let response = forward_with_failover(
                warp::http::Method::POST, path, "", HeaderMap::new(), bytes::Bytes::from(body), &shared,
            ).await.unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        task.abort();
    }

    #[test]
    fn local_route_does_not_guess_compatible_models_without_an_active_profile() {
        let mut cfg = default_config();
        cfg.allow_model_substitution = true;
        cfg.account_platform_id.clear();
        cfg.account_user_id.clear();
        cfg.channels = vec![local_model_channel(
            &["actual-local-model"],
            "http://127.0.0.1:9/v1",
        )];

        assert!(select_local_channel_route_where(
            &cfg,
            "/v1/chat/completions",
            br#"{"model":"unknown-compatible-alias","messages":[]}"#,
            |_| true,
        )
        .is_none());
    }

    #[test]
    fn logged_out_local_route_uses_embedded_compatibility_defaults() {
        let mut cfg = default_config();
        cfg.account_platform_id.clear();
        cfg.account_user_id.clear();
        cfg.account_device_api_key.clear();
        cfg.allow_model_substitution = true;
        cfg.model_compatibility_profiles.clear();
        cfg.channels = vec![local_model_channel(
            &["gpt-5.6-sol"],
            "http://127.0.0.1:9/v1",
        )];

        let selected = select_local_channel_route_where(
            &cfg,
            "/anthropic/v1/messages",
            br#"{"model":"claude-sonnet-5-5","messages":[]}"#,
            |_| true,
        )
        .expect("embedded compatibility route");

        assert_eq!(selected.route_model, "gpt-5.6-sol");
        assert!(selected.substituted);
    }

    #[test]
    fn lower_group_request_uses_an_available_higher_group_route() {
        let mut cfg = default_config();
        cfg.account_platform_id.clear();
        cfg.account_user_id.clear();
        cfg.account_device_api_key.clear();
        cfg.allow_model_substitution = true;
        cfg.model_compatibility_profiles.clear();
        cfg.channels = vec![local_model_channel(
            &["gpt-5.6-sol"],
            "http://127.0.0.1:9/v1",
        )];

        let selected = select_local_channel_route_where(
            &cfg,
            "/anthropic/v1/messages",
            br#"{"model":"claude-sonnet-5-5","max_tokens":1,"messages":[{"role":"user","content":"."}]}"#,
            |_| true,
        )
        .expect("higher compatibility route");

        assert_eq!(selected.route_model, "gpt-5.6-sol");
        assert!(selected.substituted);
    }

    #[test]
    fn ordinary_anthropic_request_uses_the_same_upward_search() {
        let mut cfg = default_config();
        cfg.account_platform_id.clear();
        cfg.account_user_id.clear();
        cfg.account_device_api_key.clear();
        cfg.allow_model_substitution = true;
        cfg.model_compatibility_profiles.clear();
        cfg.channels = vec![local_model_channel(
            &["gpt-5.6-sol"],
            "http://127.0.0.1:9/v1",
        )];

        let selected = select_local_channel_route_where(
            &cfg,
            "/anthropic/v1/messages",
            br#"{"model":"claude-sonnet-5-5","max_tokens":2,"messages":[{"role":"user","content":"."}]}"#,
            |_| true,
        )
        .expect("ordinary higher compatibility route");
        assert_eq!(selected.route_model, "gpt-5.6-sol");
        assert!(selected.substituted);
    }

    #[tokio::test]
    async fn local_failure_is_not_replaced_by_platform_failure_when_logged_out() {
        let local = warp::any().map(|| {
            warp::reply::with_status(
                warp::reply::json(&serde_json::json!({
                    "error": {"message": "local upstream failed"}
                })),
                StatusCode::BAD_GATEWAY,
            )
        });
        let (local_addr, local_server) = crate::bind_ephemeral!(local, ([127, 0, 0, 1], 0));
        tokio::spawn(local_server);

        let mut cfg = default_config();
        cfg.account_device_api_key.clear();
        cfg.prefer_local_supply = false;
        cfg.endpoints = vec![Endpoint {
            server_id: String::new(),
            name: "offline-platform".to_string(),
            base_url: "http://127.0.0.1:9".to_string(),
            supplier_ws_url: String::new(),
            supplier_quic_url: String::new(),
            enabled: true,
        }];
        let mut local_channel =
            local_model_channel(&["local-model"], &format!("http://{local_addr}/v1"));
        local_channel.capability_profiles = vec![ChannelCapabilityProfile {
            protocol: "openai_chat".to_string(),
            non_stream_json: true,
            verification_state: "verified".to_string(),
            ..Default::default()
        }];
        cfg.channels = vec![local_channel];
        let shared = Arc::new(ProxyShared::from_config(
            normalize_config(cfg),
            Client::new(),
        ));

        let response = forward_with_failover(
            warp::http::Method::POST,
            "/v1/chat/completions",
            "",
            HeaderMap::new(),
            bytes::Bytes::from_static(br#"{"model":"LOCAL-MODEL","messages":[]}"#),
            &shared,
        )
        .await
        .expect("local error response");
        let status = response.status();
        let body = crate::test_body_bytes(response.into_body())
            .await
            .expect("local error body");

        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert!(String::from_utf8_lossy(&body).contains("local upstream failed"));
    }

    #[tokio::test]
    async fn platform_failure_falls_back_to_ready_local_channel_when_local_is_not_preferred() {
        let platform_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let platform_calls_filter = platform_calls.clone();
        let platform = warp::path::full().map(move |path: warp::path::FullPath| {
            if path.as_str() == "/healthz" {
                return warp::reply::with_status("ok", StatusCode::OK);
            }
            platform_calls_filter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            warp::reply::with_status("platform unavailable", StatusCode::BAD_GATEWAY)
        });
        let (platform_addr, platform_server) =
            crate::bind_ephemeral!(platform, ([127, 0, 0, 1], 0));
        tokio::spawn(platform_server);

        let local_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let local_calls_filter = local_calls.clone();
        let local = warp::any().map(move || {
            local_calls_filter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            warp::reply::json(&serde_json::json!({
                "id": "local",
                "choices": [{"message": {"role": "assistant", "content": "local fallback"}}]
            }))
        });
        let (local_addr, local_server) = crate::bind_ephemeral!(local, ([127, 0, 0, 1], 0));
        tokio::spawn(local_server);

        let mut cfg = default_config();
        cfg.account_device_api_key = "sk-platform-device".to_string();
        cfg.prefer_local_supply = false;
        cfg.endpoints = vec![Endpoint {
            server_id: String::new(),
            name: "platform".to_string(),
            base_url: format!("http://{platform_addr}"),
            supplier_ws_url: String::new(),
            supplier_quic_url: String::new(),
            enabled: true,
        }];
        cfg.channels = vec![local_model_channel(
            &["local-model"],
            &format!("http://{local_addr}/v1"),
        )];
        let shared = Arc::new(ProxyShared::from_config(
            normalize_config(cfg),
            Client::new(),
        ));

        let response = forward_with_failover(
            warp::http::Method::POST,
            "/v1/chat/completions",
            "",
            HeaderMap::new(),
            bytes::Bytes::from_static(br#"{"model":"LOCAL-MODEL","messages":[]}"#),
            &shared,
        )
        .await
        .expect("local fallback response");
        let body = crate::test_body_bytes(response.into_body())
            .await
            .expect("local fallback body");

        assert!(String::from_utf8_lossy(&body).contains("local fallback"));
        assert_eq!(platform_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(local_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn forward_once_negotiates_compressed_platform_responses() {
        let seen_encoding = Arc::new(std::sync::Mutex::new(None::<String>));
        let seen_encoding_filter = seen_encoding.clone();
        let platform_models = warp::path!("v1" / "models")
            .and(warp::header::optional::<String>("accept-encoding"))
            .map(move |encoding: Option<String>| {
                *seen_encoding_filter.lock().expect("lock") = encoding;
                warp::reply::json(&serde_json::json!({
                    "object": "list",
                    "data": []
                }))
            });
        let (platform_addr, platform_server) =
            crate::bind_ephemeral!(platform_models, ([127, 0, 0, 1], 0));
        tokio::spawn(platform_server);

        let mut cfg = default_config();
        cfg.api_key = "sk-local-models".to_string();
        let endpoint = Endpoint {
            server_id: String::new(),
            name: "platform".to_string(),
            base_url: format!("http://{platform_addr}"),
            supplier_ws_url: String::new(),
            supplier_quic_url: String::new(),
            enabled: true,
        };
        let mut headers = HeaderMap::new();
        headers.insert("accept-encoding", "gzip, deflate".parse().expect("header"));

        let response = forward_once(
            warp::http::Method::GET,
            "/v1/models",
            "",
            false,
            headers,
            bytes::Bytes::new(),
            &Client::new(),
            &cfg,
            &endpoint,
            "",
        )
        .await
        .expect("forward");

        assert_eq!(response.status(), StatusCode::OK);
        let encoding = seen_encoding
            .lock()
            .expect("lock")
            .clone()
            .unwrap_or_default();
        assert!(encoding.contains("zstd"), "accept-encoding={encoding:?}");
        assert!(encoding.contains("gzip"), "accept-encoding={encoding:?}");
        assert!(!encoding.contains("identity"), "accept-encoding={encoding:?}");
    }

    #[tokio::test]
    async fn forward_once_owns_and_clamps_the_platform_attempt_budget() {
        let seen_budget = Arc::new(std::sync::Mutex::new(None::<String>));
        let seen_budget_filter = seen_budget.clone();
        let platform_models = warp::path!("v1" / "models")
            .and(warp::header::optional::<String>(
                "x-const-api-upstream-attempt-budget",
            ))
            .map(move |budget: Option<String>| {
                *seen_budget_filter.lock().expect("lock") = budget;
                warp::reply::json(&serde_json::json!({
                    "object": "list",
                    "data": []
                }))
            });
        let (platform_addr, platform_server) =
            crate::bind_ephemeral!(platform_models, ([127, 0, 0, 1], 0));
        tokio::spawn(platform_server);

        let cfg = default_config();
        let endpoint = Endpoint {
            server_id: String::new(),
            name: "platform".to_string(),
            base_url: format!("http://{platform_addr}"),
            supplier_ws_url: String::new(),
            supplier_quic_url: String::new(),
            enabled: true,
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-const-api-upstream-attempt-budget",
            "99".parse().expect("caller budget"),
        );

        let response = forward_once(
            warp::http::Method::GET,
            "/v1/models",
            "",
            false,
            headers,
            bytes::Bytes::new(),
            &Client::new(),
            &cfg,
            &endpoint,
            "",
        )
        .await
        .expect("forward");

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            seen_budget.lock().expect("lock").as_deref(),
            Some("3")
        );
    }

    #[test]
    fn platform_request_compression_uses_zstd_for_large_json() {
        let raw = serde_json::json!({
            "model": "gpt-test",
            "messages": [{"role": "user", "content": "compressible request content ".repeat(512)}]
        })
        .to_string();
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        );

        let compressed = compress_platform_request_body(
            &mut headers,
            bytes::Bytes::copy_from_slice(raw.as_bytes()),
        )
        .expect("compress request");

        assert_eq!(
            headers
                .get(reqwest::header::CONTENT_ENCODING)
                .and_then(|value| value.to_str().ok()),
            Some("zstd")
        );
        assert!(compressed.len() < raw.len());
        let decoded = zstd::bulk::decompress(&compressed, raw.len()).expect("decompress request");
        assert_eq!(decoded, raw.as_bytes());
    }

    #[test]
    fn platform_request_compression_skips_small_json() {
        let raw = bytes::Bytes::from_static(br#"{"model":"gpt-test"}"#);
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        );

        let forwarded = compress_platform_request_body(&mut headers, raw.clone())
            .expect("inspect request");

        assert_eq!(forwarded, raw);
        assert!(headers.get(reqwest::header::CONTENT_ENCODING).is_none());
    }

    #[tokio::test]
    async fn forward_once_sends_large_json_as_zstd() {
        let seen_request = Arc::new(std::sync::Mutex::new(None::<(String, bytes::Bytes)>));
        let seen_request_filter = seen_request.clone();
        let platform = warp::path!("v1" / "responses")
            .and(warp::header::optional::<String>("content-encoding"))
            .and(warp::body::bytes())
            .map(move |encoding: Option<String>, body: bytes::Bytes| {
                *seen_request_filter.lock().expect("lock") =
                    Some((encoding.unwrap_or_default(), body));
                warp::reply::json(&serde_json::json!({"ok": true}))
            });
        let (platform_addr, platform_server) =
            crate::bind_ephemeral!(platform, ([127, 0, 0, 1], 0));
        tokio::spawn(platform_server);

        let raw = serde_json::json!({
            "model": "gpt-test",
            "input": "large compressible platform request ".repeat(512)
        })
        .to_string();
        let mut headers = HeaderMap::new();
        headers.insert("content-type", "application/json".parse().expect("header"));
        let cfg = default_config();
        let endpoint = Endpoint {
            server_id: String::new(),
            name: "platform".to_string(),
            base_url: format!("http://{platform_addr}"),
            supplier_ws_url: String::new(),
            supplier_quic_url: String::new(),
            enabled: true,
        };

        let response = forward_once(
            warp::http::Method::POST,
            "/v1/responses",
            "",
            false,
            headers,
            bytes::Bytes::copy_from_slice(raw.as_bytes()),
            &Client::new(),
            &cfg,
            &endpoint,
            "",
        )
        .await
        .expect("forward");
        assert_eq!(response.status(), StatusCode::OK);

        let (encoding, compressed) = seen_request
            .lock()
            .expect("lock")
            .clone()
            .expect("captured request");
        assert_eq!(encoding, "zstd");
        let decoded = zstd::bulk::decompress(&compressed, raw.len()).expect("decompress request");
        assert_eq!(decoded, raw.as_bytes());
    }

    #[tokio::test]
    async fn forward_once_auto_decompresses_zstd_response() {
        let raw = bytes::Bytes::from(
            serde_json::json!({"data": "compressed platform response ".repeat(512)}).to_string(),
        );
        let compressed = bytes::Bytes::from(
            zstd::bulk::compress(&raw, 5).expect("compress platform response"),
        );
        let platform = warp::path!("v1" / "models").map(move || {
            let chunk = compressed.clone();
            let stream = futures_util::stream::once(async move {
                Ok::<bytes::Bytes, Infallible>(chunk)
            });
            let mut response = crate::test_stream_response(stream);
            response.headers_mut().insert(
                "content-type",
                "application/json".parse().expect("content type"),
            );
            response.headers_mut().insert(
                "content-encoding",
                "zstd".parse().expect("content encoding"),
            );
            response
        });
        let (platform_addr, platform_server) =
            crate::bind_ephemeral!(platform, ([127, 0, 0, 1], 0));
        tokio::spawn(platform_server);

        let cfg = default_config();
        let endpoint = Endpoint {
            server_id: String::new(),
            name: "platform".to_string(),
            base_url: format!("http://{platform_addr}"),
            supplier_ws_url: String::new(),
            supplier_quic_url: String::new(),
            enabled: true,
        };
        let response = forward_once(
            warp::http::Method::GET,
            "/v1/models",
            "",
            false,
            HeaderMap::new(),
            bytes::Bytes::new(),
            &Client::new(),
            &cfg,
            &endpoint,
            "",
        )
        .await
        .expect("forward");

        assert!(response.headers().get("content-encoding").is_none());
        let body = crate::test_body_bytes(response.into_body())
            .await
            .expect("response body");
        assert_eq!(body, raw);
    }

    #[tokio::test]
    async fn forward_once_streams_requested_response_without_buffering_for_json_content_type() {
        let platform_stream = warp::path!("v1" / "responses").map(|| {
            let stream = futures_util::stream::unfold(0, |state| async move {
                match state {
                    0 => Some((
                        Ok::<bytes::Bytes, Infallible>(bytes::Bytes::from_static(
                            b"data: first\n\n",
                        )),
                        1,
                    )),
                    1 => {
                        tokio::time::sleep(Duration::from_millis(800)).await;
                        Some((
                            Ok::<bytes::Bytes, Infallible>(bytes::Bytes::from_static(
                                b"data: second\n\n",
                            )),
                            2,
                        ))
                    }
                    _ => None,
                }
            });
            warp::http::Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(crate::test_stream_response(stream).into_body())
                .expect("stream response")
        });
        let (platform_addr, platform_server) =
            crate::bind_ephemeral!(platform_stream, ([127, 0, 0, 1], 0));
        tokio::spawn(platform_server);

        let mut cfg = default_config();
        cfg.api_key = "sk-local-models".to_string();
        let endpoint = Endpoint {
            server_id: String::new(),
            name: "platform".to_string(),
            base_url: format!("http://{platform_addr}"),
            supplier_ws_url: String::new(),
            supplier_quic_url: String::new(),
            enabled: true,
        };

        let response = tokio::time::timeout(
            Duration::from_millis(400),
            forward_once(
                warp::http::Method::POST,
                "/v1/responses",
                "",
                false,
                HeaderMap::new(),
                bytes::Bytes::from_static(br#"{"model":"gpt-test","stream":true}"#),
                &Client::new(),
                &cfg,
                &endpoint,
                "",
            ),
        )
        .await
        .expect("streaming response should return before the tail chunk")
        .expect("forward");

        let mut body = response.into_body().into_data_stream();
        let first = body
            .next()
            .await
            .expect("first chunk")
            .expect("first chunk ok");
        assert_eq!(first, bytes::Bytes::from_static(b"data: first\n\n"));
    }

    #[tokio::test]
    async fn converted_gemini_sse_drops_upstream_byte_length() {
        let raw = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"gateway reply\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let upstream = warp::http::Response::builder()
            .header("content-type", "text/event-stream")
            .header("content-length", raw.len())
            .body(raw)
            .unwrap();
        let response = response_from_target_as_inbound(
            reqwest::Response::from(upstream), "gemini_native", "openai_chat", "fixture",
            true, Default::default(),
        ).await.unwrap();
        assert!(!response.headers().contains_key("content-length"));
        let bytes = crate::test_body_bytes(response.into_body()).await.unwrap();
        let sse = std::str::from_utf8(&bytes).unwrap();
        assert!(sse.contains("gateway reply") && sse.contains("\"finishReason\":\"STOP\""));
    }

    #[tokio::test]
    async fn response_from_target_as_inbound_streams_native_sse_without_buffering() {
        let upstream_stream = warp::path!("v1" / "responses").map(|| {
            let stream = futures_util::stream::unfold(0, |state| async move {
                match state {
                    0 => Some((
                        Ok::<bytes::Bytes, Infallible>(bytes::Bytes::from_static(
                            b"event: response.output_text.delta\ndata: {\"delta\":\"first\"}\n\n",
                        )),
                        1,
                    )),
                    1 => {
                        tokio::time::sleep(Duration::from_millis(800)).await;
                        Some((
                            Ok::<bytes::Bytes, Infallible>(bytes::Bytes::from_static(
                                b"event: response.completed\ndata: {}\n\n",
                            )),
                            2,
                        ))
                    }
                    _ => None,
                }
            });
            warp::http::Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(crate::test_stream_response(stream).into_body())
                .expect("stream response")
        });
        let (upstream_addr, upstream_server) =
            crate::bind_ephemeral!(upstream_stream, ([127, 0, 0, 1], 0));
        tokio::spawn(upstream_server);
        let upstream = Client::new()
            .post(format!("http://{upstream_addr}/v1/responses"))
            .send()
            .await
            .expect("upstream response");

        let response = tokio::time::timeout(
            Duration::from_millis(400),
            response_from_target_as_inbound(
                upstream,
                "openai_responses",
                "openai_responses",
                "gpt-test",
                true,
                Default::default(),
            ),
        )
        .await
        .expect("local channel stream should return before the tail chunk")
        .expect("response");

        let mut body = response.into_body().into_data_stream();
        let first = body
            .next()
            .await
            .expect("first chunk")
            .expect("first chunk ok");
        assert_eq!(
            first,
            bytes::Bytes::from_static(
                b"event: response.output_text.delta\ndata: {\"delta\":\"first\"}\n\n"
            )
        );
    }

    #[tokio::test]
    async fn response_from_target_as_inbound_attaches_exact_model_failure_evidence() {
        let upstream_error = warp::path!("v1" / "responses").map(|| {
            warp::reply::with_status(
                warp::reply::json(&serde_json::json!({
                    "error": {
                        "code": "model_not_found",
                        "message": "requested model is unavailable"
                    }
                })),
                StatusCode::NOT_FOUND,
            )
        });
        let (upstream_addr, upstream_server) =
            crate::bind_ephemeral!(upstream_error, ([127, 0, 0, 1], 0));
        tokio::spawn(upstream_server);
        let upstream = Client::new()
            .post(format!("http://{upstream_addr}/v1/responses"))
            .send()
            .await
            .expect("upstream response");

        let response = response_from_target_as_inbound(
            upstream,
            "anthropic_messages",
            "openai_responses",
            "gpt-missing",
            false,
            Default::default(),
        )
        .await
        .expect("response");
        let evidence = response
            .extensions()
            .get::<LocalModelRouteFailureEvidence>()
            .expect("model failure evidence");
        assert_eq!(evidence.failure_model, "gpt-missing");
    }

    #[tokio::test]
    async fn native_passthrough_attaches_exact_model_failure_evidence() {
        let upstream_error = warp::path!("v1" / "responses").map(|| {
            warp::reply::with_status(
                warp::reply::json(&serde_json::json!({
                    "error": {
                        "type": "model_not_supported",
                        "message": "model is not supported"
                    }
                })),
                StatusCode::NOT_FOUND,
            )
        });
        let (upstream_addr, upstream_server) =
            crate::bind_ephemeral!(upstream_error, ([127, 0, 0, 1], 0));
        tokio::spawn(upstream_server);
        let upstream = Client::new()
            .post(format!("http://{upstream_addr}/v1/responses"))
            .send()
            .await
            .expect("upstream response");

        let response = response_from_reqwest_with_upstream_model(
            upstream,
            false,
            Some("gpt-native-missing"),
        )
        .await
        .expect("response");
        let evidence = response
            .extensions()
            .get::<LocalModelRouteFailureEvidence>()
            .expect("model failure evidence");
        assert_eq!(evidence.failure_model, "gpt-native-missing");
    }

    #[tokio::test]
    async fn response_from_target_as_inbound_bridges_native_json_to_requested_stream() {
        let upstream_json = warp::path!("v1" / "responses").map(|| {
            warp::reply::with_header(
                serde_json::json!({
                    "id": "resp_1",
                    "object": "response",
                    "status": "completed",
                    "model": "gpt-test",
                    "output": [{
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "json hello"}]
                    }]
                })
                .to_string(),
                "content-type",
                "application/json",
            )
        });
        let (upstream_addr, upstream_server) =
            crate::bind_ephemeral!(upstream_json, ([127, 0, 0, 1], 0));
        tokio::spawn(upstream_server);
        let upstream = Client::new()
            .post(format!("http://{upstream_addr}/v1/responses"))
            .send()
            .await
            .expect("upstream response");

        let response = response_from_target_as_inbound(
            upstream,
            "openai_responses",
            "openai_responses",
            "gpt-test",
            true,
            Default::default(),
        )
        .await
        .expect("response");
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        let body = crate::test_body_bytes(response.into_body())
            .await
            .expect("body");
        let body = String::from_utf8_lossy(&body);

        assert!(content_type.contains("text/event-stream"));
        assert!(body.contains("response.output_text.delta"), "{body}");
        assert!(body.contains("json hello"), "{body}");
        assert!(body.contains("response.completed"), "{body}");
    }

    #[tokio::test]
    async fn response_from_target_as_inbound_streams_chat_sse_to_gemini_sse() {
        let upstream_stream = warp::path!("v1" / "chat" / "completions").map(|| {
            let stream = futures_util::stream::iter(vec![Ok::<bytes::Bytes, Infallible>(
                bytes::Bytes::from_static(
                    b"data: {\"id\":\"chatcmpl_1\",\"model\":\"gpt-test\",\"choices\":[{\"delta\":{\"content\":\"hello gemini\"},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"chatcmpl_1\",\"model\":\"gpt-test\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
data: [DONE]\n\n",
                ),
            )]);
            warp::http::Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(crate::test_stream_response(stream).into_body())
                .expect("stream response")
        });
        let (upstream_addr, upstream_server) =
            crate::bind_ephemeral!(upstream_stream, ([127, 0, 0, 1], 0));
        tokio::spawn(upstream_server);
        let upstream = Client::new()
            .post(format!("http://{upstream_addr}/v1/chat/completions"))
            .send()
            .await
            .expect("upstream response");

        let response = response_from_target_as_inbound(
            upstream,
            "gemini_native",
            "openai_chat",
            "gemini-test",
            true,
            Default::default(),
        )
        .await
        .expect("response");
        let body = crate::test_body_bytes(response.into_body())
            .await
            .expect("body");
        let body = String::from_utf8_lossy(&body);

        assert!(body.contains("\"candidates\""), "{body}");
        assert!(body.contains("hello gemini"), "{body}");
        assert!(!body.contains("chat.completion.chunk"), "{body}");
    }

    #[test]
    fn response_from_body_preserves_content_encoding_when_body_is_still_encoded() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            "application/json".parse().expect("content type"),
        );
        headers.insert(
            reqwest::header::CONTENT_ENCODING,
            "gzip".parse().expect("content encoding"),
        );
        headers.insert(
            reqwest::header::CONTENT_LENGTH,
            "1234".parse().expect("content length"),
        );

        let response = response_from_body(
            StatusCode::OK,
            &headers,
            bytes::Bytes::from_static(&[0x1f, 0x8b, 0x08, 0x00]),
        )
        .expect("response");

        assert_eq!(
            response
                .headers()
                .get("content-encoding")
                .and_then(|value| value.to_str().ok()),
            Some("gzip")
        );
        assert!(
            response.headers().get("content-length").is_none(),
            "content-length is unsafe after proxy body rebuilding"
        );
    }

    #[test]
    fn raw_proxy_debug_headers_keep_credentials() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer secret".parse().expect("auth"));
        headers.insert("x-api-key", "sk-secret".parse().expect("api key"));
        headers.insert("cookie", "session=secret".parse().expect("cookie"));

        let raw = raw_proxy_headers(&headers);

        assert_eq!(raw["authorization"], "Bearer secret");
        assert_eq!(raw["x-api-key"], "sk-secret");
        assert_eq!(raw["cookie"], "session=secret");
    }

    #[test]
    fn raw_proxy_debug_headers_redact_credentials() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer secret".parse().expect("auth"));
        headers.insert("x-api-key", "sk-secret".parse().expect("api key"));
        headers.insert("cookie", "session=secret".parse().expect("cookie"));
        headers.insert(
            "content-type",
            "application/json".parse().expect("content type"),
        );

        let sanitized = sanitized_proxy_headers(&headers);

        assert_eq!(sanitized["authorization"], "<redacted>");
        assert_eq!(sanitized["x-api-key"], "<redacted>");
        assert_eq!(sanitized["cookie"], "<redacted>");
        assert_eq!(sanitized["content-type"], "application/json");
    }

    #[test]
    fn raw_proxy_logger_rebuilds_response_body_without_legacy_file() {
        let _guard = crate::tool_config::test_home_lock()
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let dir = tempfile::tempdir().expect("tempdir");
        let previous = crate::tool_config::set_test_home_override(Some(dir.path().to_path_buf()));
        let response = warp::http::Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(bytes::Bytes::from_static(b"data: {\"ok\":true}\n\ndata: [DONE]\n\n").into())
            .expect("response");

        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let (status, content_type, body) = runtime.block_on(async {
            let rebuilt = append_raw_proxy_exchange_log_and_rebuild_response(
                &warp::http::Method::POST,
                "/v1/chat/completions",
                "",
                &HeaderMap::new(),
                br#"{"model":"gpt-test"}"#,
                response,
            )
            .await;
            let status = rebuilt.status();
            let content_type = rebuilt
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_string();
            let body = crate::test_body_bytes(rebuilt.into_body())
                .await
                .expect("body");
            (status, content_type, body)
        });

        assert_eq!(status, StatusCode::OK);
        assert!(content_type.contains("text/event-stream"));
        assert_eq!(
            String::from_utf8_lossy(&body),
            "data: {\"ok\":true}\n\ndata: [DONE]\n\n"
        );
        assert!(!dir
            .path()
            .join(".const-api")
            .join("debug")
            .join("raw-traffic.jsonl")
            .exists());
        crate::tool_config::set_test_home_override(previous);
    }

    #[test]
    fn recent_request_status_stays_in_memory_for_the_active_client_scope() {
        let headers = warp::http::HeaderMap::new();
        write_local_proxy_recent_request_status(
            &warp::http::Method::POST,
            "/v1/responses",
            &headers,
            br#"{"model":"gpt-memory"}"#,
            StatusCode::OK,
        )
        .expect("record recent request");
        let status = local_proxy_recent_request_status().expect("recent request status");
        assert_eq!(status["path"], "/v1/responses");
        assert_eq!(status["model"], "gpt-memory");
    }

    #[test]
    fn runtime_platform_key_is_independent_and_updateable_without_proxy_restart() {
        let mut cfg = default_config();
        cfg.api_key = "local-fixed-key".to_string();
        cfg.account_device_api_key.clear();
        let shared = ProxyShared::from_config(cfg, Client::new());

        assert!(shared.platform_api_key.lock().expect("key lock").is_empty());

        *shared.platform_api_key.lock().expect("key lock") = "platform-device-key".to_string();
        assert_eq!(
            shared.platform_api_key.lock().expect("key lock").as_str(),
            "platform-device-key"
        );
    }

    #[test]
    fn local_surface_manifest_publishes_only_the_three_canonical_mounts() {
        let manifest = crate::surface::surface_manifest();
        assert_eq!(manifest["version"], 3);
        assert_eq!(
            manifest["surfaces"]
                .as_array()
                .unwrap()
                .iter()
                .map(|surface| surface["mount"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["/v1", "/anthropic", "/gemini"]
        );
        assert_eq!(
            manifest["surfaces"][0]["protocols"],
            serde_json::json!(["openai_responses", "openai_chat"])
        );
        assert!(is_local_proxy_api_path("/anthropic/v1/messages"));
        assert!(is_local_proxy_api_path(
            "/gemini/v1beta/models/gemini-test:generateContent"
        ));
        assert!(!is_local_proxy_api_path("/v1beta/models/gemini-test"));
    }

    #[tokio::test]
    async fn local_root_explains_standard_surfaces_without_auth_or_backend_secrets() {
        let shared = Arc::new(ProxyShared::from_config(default_config(), Client::new()));
        let html = warp::test::request()
            .method("GET")
            .path("/")
            .reply(&crate::proxy_routes(shared.clone()))
            .await;
        assert_eq!(html.status(), StatusCode::OK);
        assert!(html.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/html"));
        assert_eq!(html.headers()["cache-control"], "no-store");
        assert!(html.headers().contains_key("content-security-policy"));
        let html_body = String::from_utf8_lossy(html.body());
        for expected in ["/v1", "/anthropic", "/gemini", "/.well-known/const-api"] {
            assert!(html_body.contains(expected), "{expected}");
        }
        assert!(!html_body.contains("token"));
        assert!(!html_body.contains("cookie"));

        let json = warp::test::request()
            .method("GET")
            .path("/")
            .header("accept", "application/json")
            .reply(&crate::proxy_routes(shared.clone()))
            .await;
        assert_eq!(json.status(), StatusCode::OK);
        let document: serde_json::Value = serde_json::from_slice(json.body()).unwrap();
        assert_eq!(document["name"], "CONST API");
        assert_eq!(document["surfaces"][0]["base_path"], "/v1");
        assert_eq!(
            document["execution_backends"][1]["id"],
            "subscription_driver"
        );
        assert_eq!(document["execution_backends"][1]["public_protocol"], false);
        assert_eq!(document["management_api"]["exposed"], false);

        let method = warp::test::request()
            .method("POST")
            .path("/")
            .reply(&crate::proxy_routes(shared))
            .await;
        assert_eq!(method.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(method.headers()["allow"], "GET");
    }

    #[tokio::test]
    async fn management_paths_fail_closed_before_authentication_or_forwarding() {
        let shared = Arc::new(ProxyShared::from_config(default_config(), Client::new()));
        for path in [
            "/v1/organization/audit_logs",
            "/v1/organization/projects/project_1",
            "/v1/projects/project_1/api_keys",
        ] {
            let response = warp::test::request()
                .method("GET")
                .path(path)
                .reply(&crate::proxy_routes(shared.clone()))
                .await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
            assert_eq!(
                response.headers()["x-const-error-code"],
                "management_surface_not_exposed",
                "{path}"
            );
            let payload: serde_json::Value = serde_json::from_slice(response.body()).unwrap();
            assert!(
                payload["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("independent management endpoint"),
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn platform_only_model_catalog_normalizes_live_and_cached_responses() {
        let offline = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let offline_filter = offline.clone();
        let platform = warp::path::full().map(move |path: warp::path::FullPath| {
            if offline_filter.load(std::sync::atomic::Ordering::SeqCst) {
                return warp::reply::with_status("unavailable", StatusCode::SERVICE_UNAVAILABLE).into_response();
            }
            let payload = if path.as_str().contains("gemini") {
                serde_json::json!({"models": [
                    {"name": "models/Vendor/Claude-Sonnet-4-6"},
                    {"name": "models/Other/claude-sonnet-4-6"}
                ]})
            } else {
                serde_json::json!({"data": [
                    {"id": "Vendor/Claude-Sonnet-4-6"},
                    {"id": "Other/claude-sonnet-4-6"}
                ]})
            };
            warp::reply::json(&payload).into_response()
        });
        let (address, server) = crate::bind_ephemeral!(platform, ([127, 0, 0, 1], 0));
        let server_task = tokio::spawn(server);
        let mut config = default_config();
        config.account_device_api_key = "sk-platform".into();
        config.prefer_local_supply = false;
        config.allow_model_substitution = false;
        config.channels.clear();
        config.supplier.enabled = false;
        config.endpoints = vec![Endpoint {
            server_id: String::new(),
            name: "platform".into(), base_url: format!("http://{address}"),
            supplier_ws_url: String::new(), supplier_quic_url: String::new(), enabled: true,
        }];
        let shared = Arc::new(ProxyShared::from_config(config, Client::new()));
        for cached in [false, true] {
            offline.store(cached, std::sync::atomic::Ordering::SeqCst);
            for (surface, path, key) in [
                (crate::surface::ApiSurface::OpenAi, "/v1/models", "data"),
                (crate::surface::ApiSurface::Anthropic, "/anthropic/v1/models", "data"),
                (crate::surface::ApiSurface::Gemini, "/gemini/v1beta/models", "models"),
            ] {
                let response = forward_with_failover(warp::http::Method::GET, path, "", HeaderMap::new(), bytes::Bytes::new(), &shared).await.unwrap();
                assert_eq!(response.headers().contains_key(MODEL_CATALOG_CACHE_HEADER), cached);
                let body = crate::test_body_bytes(response.into_body()).await.unwrap();
                let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let ids = payload[key].as_array().unwrap().iter()
                    .filter_map(|entry| model_id_for_surface(surface, entry)).collect::<Vec<_>>();
                assert_eq!(ids, ["claude-sonnet-4-6"], "{path}, cached={cached}");
            }
        }
        server_task.abort();
    }

    #[test]
    fn realtime_call_local_route_follows_channel_priority_across_backend_kinds() {
        let subscription = openai_subscription_channel(&["gpt-realtime-1.5"]);
        let api = openai_api_channel(
            "openai-api-realtime",
            "gpt-realtime-2.1",
            "https://api.openai.com",
        );
        let mut config = default_config();
        config.channels = vec![subscription.clone(), api.clone()];

        let selected = select_openai_realtime_call_channel_where(&config, "", |_| true)
            .expect("subscription route");
        assert_eq!(selected.id, subscription.id);

        let selected = select_openai_realtime_call_channel_where(&config, "gpt-realtime-2.1", |_| true)
            .expect("native public Realtime route");
        assert_eq!(selected.id, api.id, "a public model must not be silently mapped to private GPT-Live");

        config.channels.reverse();
        let selected = select_openai_realtime_call_channel_where(&config, "", |_| true)
            .expect("API route");
        assert_eq!(selected.id, api.id);

        let route = crate::surface::resolve_api_route(
            "POST",
            "/v1/realtime/calls",
            false,
        )
        .expect("Realtime calls route");
        assert_eq!(route.operation, crate::surface::ApiOperation::RealtimeCallsCreate);
        assert!(crate::surface::api_operation_requires_local_backend(
            route.operation
        ));
        assert!(!local_response_marks_channel_unready_for_request(
            "POST",
            "/v1/realtime/calls",
            StatusCode::FORBIDDEN,
        ));
        let live = crate::surface::resolve_api_route("POST", "/v1/live", false)
            .expect("Codex Live call route");
        assert_eq!(
            live.operation,
            crate::surface::ApiOperation::RealtimeLiveCallCreate
        );
        assert!(crate::surface::api_operation_requires_local_backend(
            live.operation
        ));
        assert!(!local_response_marks_channel_unready_for_request(
            "POST",
            "/v1/live",
            StatusCode::FORBIDDEN,
        ));
        assert!(local_response_marks_channel_unready_for_request(
            "POST",
            "/v1/responses",
            StatusCode::FORBIDDEN,
        ));
    }
    #[test]
    fn context_capacity_filters_small_local_routes_before_priority_and_affinity() {
        let mut config = default_config();
        config.allow_model_substitution = false;
        config.channels = [("context-small", 20000, 1), ("context-large", 200000, 2)]
            .into_iter()
            .map(|(id, window, priority)| {
                let mut channel = local_model_channel(&["model-a"], "https://fixture.invalid/v1");
                channel.id = id.into();
                channel.v2.local_priority = Some(priority);
                channel.capability_profiles = vec![crate::model::ChannelCapabilityProfile {
                    protocol: "openai_chat".into(),
                    model_pattern: "model-a".into(),
                    catalog_metadata: true,
                    context_tokens: Some(window),
                    output_tokens: Some(4000),
                    verification_state: "declared".into(),
                    ..Default::default()
                }];
                channel
            })
            .collect();
        let short = br#"{"model":"model-a","messages":[{"role":"user","content":"hello"}],"max_tokens":4000}"#;
        assert_eq!(
            select_local_channel(&config, "/v1/chat/completions", short)
                .unwrap()
                .id,
            "context-small"
        );
        let long = serde_json::to_vec(&serde_json::json!({"model":"model-a","messages":[{"role":"user","content":"x".repeat(100000)}],"max_tokens":4000})).unwrap();
        assert_eq!(
            select_local_channel(&config, "/v1/chat/completions", &long)
                .unwrap()
                .id,
            "context-large"
        );
        assert!(
            select_local_channel_route_where(&config, "/v1/chat/completions", &long, |channel| {
                channel.id == "context-small"
            })
            .is_none()
        );
        let error = crate::channel_executor::check_request_context_capacity(
            &config.channels[0],
            "/v1/chat/completions",
            &long,
            "model-a",
        )
        .unwrap_err();
        assert!(!local_execution_error_marks_channel_unready(&error));
        let evidence = crate::supplier::execution_evidence_for_error(&error);
        assert!(!evidence.upstream_attempted);
        assert_eq!(evidence.error_code, "context_length_exceeded");
        assert_eq!(
            proxy_execution_error_response(&error).status(),
            StatusCode::BAD_REQUEST
        );
        assert!(
            crate::channel_executor::check_request_context_capacity(
                &config.channels[0],
                "/v1/responses/input_tokens",
                &long,
                "model-a"
            )
            .is_ok()
        );
    }

    #[test]
    fn context_capacity_pool_projection_keeps_legacy_platforms_conservative() {
        let large = serde_json::json!({"id":"window-fixture","const_api":{"context_tokens":272000,"max_context_tokens":1050000,"input_tokens":922000,"output_tokens":128000,"supports_1m":true}});
        let mut combined = large.clone();
        merge_model_entry_metadata(
            &mut combined,
            &serde_json::json!({"id":"window-fixture","const_api":{"context_tokens":500000,"output_tokens":128000,"supports_1m":false}}),
        );
        assert_eq!(combined["const_api"]["max_context_tokens"], 500000);
        assert_eq!(combined["const_api"]["supports_1m"], false);
        let mut combined = large;
        merge_model_entry_metadata(
            &mut combined,
            &serde_json::json!({"id":"window-fixture","const_api":{"context_tokens":500000,"max_context_tokens":500000,"input_tokens":372000,"output_tokens":128000,"supports_1m":false}}),
        );
        assert_eq!(combined["const_api"]["context_tokens"], 272000);
        assert_eq!(combined["const_api"]["max_context_tokens"], 1050000);
        assert_eq!(combined["const_api"]["input_tokens"], 922000);
        assert_eq!(combined["const_api"]["supports_1m"], true);
    }

    #[tokio::test]
    async fn context_capacity_http_growing_session_skips_small_sticky_upstream() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let recorded = calls.clone();
        let upstream = warp::path!(String / "v1" / "chat" / "completions").map(move |account:String| {
            recorded.lock().unwrap().push(account.clone());
            warp::reply::json(&serde_json::json!({"account":account,"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}))
        });
        let (addr, server) = crate::bind_ephemeral!(upstream, ([127, 0, 0, 1], 0));
        let task = tokio::spawn(server);
        let mut config = default_config();
        config.endpoints.clear();
        config.account_device_api_key.clear();
        config.prefer_local_supply = true;
        config.allow_model_substitution = false;
        config.channels = [("small", 10000, 1), ("large", 200000, 2)]
            .into_iter()
            .map(|(name, window, priority)| {
                let mut channel =
                    local_model_channel(&["model-a"], &format!("http://{addr}/{name}/v1"));
                channel.id = format!("context-http-{name}");
                channel.v2.local_priority = Some(priority);
                channel.capability_profiles = vec![crate::model::ChannelCapabilityProfile {
                    protocol: "openai_chat".into(),
                    model_pattern: "model-a".into(),
                    catalog_metadata: true,
                    context_tokens: Some(window),
                    output_tokens: Some(4000),
                    verification_state: "declared".into(),
                    ..Default::default()
                }];
                channel
            })
            .collect();
        let shared = Arc::new(ProxyShared::from_config(
            normalize_config(config),
            Client::new(),
        ));
        for (size, expected) in [(20, "small"), (100000, "large")] {
            let mut headers = HeaderMap::new();
            headers.insert(
                "x-conversation-id",
                "context-growing-session".parse().unwrap(),
            );
            let body=serde_json::to_vec(&serde_json::json!({"model":"model-a","messages":[{"role":"user","content":"x".repeat(size)}],"max_tokens":1000})).unwrap();
            let response = forward_with_failover(
                warp::http::Method::POST,
                "/v1/chat/completions",
                "",
                headers,
                bytes::Bytes::from(body),
                &shared,
            )
            .await
            .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = crate::test_body_bytes(response.into_body()).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body).unwrap()["account"],
                expected
            );
        }
        for path in ["/v1/chat/completions", "/v1/responses", "/anthropic/v1/messages", "/gemini/v1/models/model-a:generateContent"] {
            let text = "x".repeat(800000);
            let body = match path {
                "/v1/responses" => serde_json::json!({"model":"model-a","input":text,"max_output_tokens":1000}),
                p if p.starts_with("/gemini/") => serde_json::json!({"contents":[{"role":"user","parts":[{"text":text}]}],"generationConfig":{"maxOutputTokens":1000}}),
                _ => serde_json::json!({"model":"model-a","messages":[{"role":"user","content":text}],"max_tokens":1000}),
            };
            let response = forward_with_failover(
                warp::http::Method::POST, path, "", HeaderMap::new(), body.to_string().into(), &shared,
            ).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
            assert_eq!(response.headers()["x-const-error-code"], "context_length_exceeded");
            let bytes = crate::test_body_bytes(response.into_body()).await.unwrap();
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let message = value["error"]["message"].as_str().unwrap();
            assert!(message.contains(" tokens > 199000 maximum"), "{path} {message}");
            match path {
                "/anthropic/v1/messages" => assert_eq!(value["type"], "error"),
                p if p.starts_with("/gemini/") => assert_eq!(value["error"]["status"], "INVALID_ARGUMENT"),
                _ => assert_eq!(value["error"]["code"], "context_length_exceeded"),
            }
        }
        let output_only = forward_with_failover(
            warp::http::Method::POST, "/v1/responses", "", HeaderMap::new(),
            serde_json::json!({"model":"model-a","input":"short","max_output_tokens":4001}).to_string().into(),
            &shared,
        ).await.unwrap();
        assert_eq!(output_only.status(), StatusCode::BAD_REQUEST);
        assert_eq!(output_only.headers()["x-const-error-code"], "output_limit_exceeded");
        let bytes = crate::test_body_bytes(output_only.into_body()).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["error"]["code"], "output_limit_exceeded");
        assert_eq!(*calls.lock().unwrap(), vec!["small", "large"]);
        task.abort();
    }
    #[test]
    fn native_media_routing_matches_account_models_and_respects_api_priority() {
        let mut config = default_config();
        let mut openai = openai_subscription_channel(&["gpt-image-2"]);
        openai.v2.local_priority = Some(1);
        let mut grok = openai_subscription_channel(&["grok-imagine-image", "grok-imagine-video"]);
        grok.id = "grok-media-routing".into();
        grok.set_source_driver(crate::source_driver::SourceDriverId::GrokSubscription);
        grok.v2.local_priority = Some(2);
        config.channels = vec![openai, grok];
        let ready = config.channels.iter().map(|c| c.id.clone()).collect::<HashSet<_>>();
        for (path, model, expected) in [
            ("/v1/images/generations", "grok-imagine-image", Some("grok-media-routing")),
            ("/v1/images/edits", "gpt-image-2", Some("openai-account-subscription")),
            ("/v1/videos/generations", "grok-imagine-video", Some("grok-media-routing")),
            ("/v1/images/generations", "unknown-image", None),
            ("/v1/videos", "gpt-image-2", None),
        ] {
            let body = serde_json::json!({"model":model}).to_string();
            let selected = select_ready_local_channel_with_model_route_policy(&config, &warp::http::Method::POST,
                path, body.as_bytes(), &ready, &HashMap::new(), now_unix(), ModelMatchMode::Configured,
                None, &HashSet::new(), &HashSet::new());
            assert_eq!(selected.map(|s| s.channel.id.as_str()), expected, "{path} {model}");
        }
        let mut api = openai_api_channel("image-api", "gpt-image-2", "https://example.test/v1");
        api.v2.local_priority = Some(1);
        config.channels[0].v2.local_priority = Some(2);
        config.channels.push(api);
        let route = crate::surface::resolve_api_route("POST", "/v1/images/generations", false).unwrap();
        assert_eq!(select_native_media_channel_where(&config, &route, "gpt-image-2", |_| true).unwrap().id, "image-api");
    }

    #[test]
    fn public_image_model_advertises_the_operation_of_its_routed_wire_id() {
        use crate::image_models::{EDIT, GENERATE, ImageOperations};

        let public = "canvas";
        let base = "studio/canvas";
        let variant = "studio/canvas[1m]";
        let mut channel = openai_api_channel("image-alias", base, "https://example.test/v1");
        for (id, generate) in [(base, true), (variant, false)] {
            channel.capability_profiles.push(crate::model::ChannelCapabilityProfile {
                model_pattern: id.into(),
                verification_state: "declared".into(),
                catalog_image_operations: Some(ImageOperations { generate, edit: !generate }),
                ..Default::default()
            });
        }
        channel.public_model = public.into();
        let ready = HashSet::from([channel.id.clone()]);
        for (ids, expected) in [
            (vec![variant.into(), base.into()], GENERATE),
            (vec![base.into(), variant.into()], GENERATE),
            (vec![variant.into()], EDIT),
            (vec![], GENERATE),
        ] {
            channel.models = ids;
            let mut config = default_config();
            config.channels = vec![channel.clone()];
            let models = render_models_for_surface(&config, crate::surface::ApiSurface::OpenAi, &local_model_entries(&config, &ready));
            assert_eq!(models.len(), 1);
            assert_eq!(models[0]["id"], public);
            assert_eq!(models[0]["const_api"]["image_operations"], serde_json::json!([expected]));
        }
    }

    #[test]
    fn images_discovery_and_route_use_the_same_exact_channel_operation() {
        use crate::image_models::{EDIT, GENERATE, ImageOperations};
        let id = "canvas-fixture";
        let wire = "studio/canvas-fixture";
        let channel = |name: &str, rank, ops: Option<ImageOperations>| {
            let mut channel = openai_api_channel(name, wire, "https://example.test/v1");
            channel.v2.local_priority = Some(rank);
            channel.capability_profiles = vec![crate::model::ChannelCapabilityProfile {
                model_pattern: wire.into(), protocol: "openai_chat".into(), verification_state: "declared".into(),
                catalog_image_operations: ops, image_output: true, ..Default::default()
            }];
            channel
        };
        let generate = ImageOperations { generate: true, edit: false };
        let edit = ImageOperations { generate: false, edit: true };
        let mut config = default_config();
        config.channels = vec![channel("unknown", 1, None), channel("generator", 2, Some(generate)),
            channel("editor", 3, Some(edit))];
        let model = |ids: &[&str]| local_model_entries(&config, &ids.iter().map(|s| s.to_string()).collect())
            .into_iter().find(|m| m["id"] == wire).unwrap();
        assert!(model(&["unknown"])["const_api"].get("image_operations").is_none());
        assert_eq!(model(&["unknown", "generator"])["const_api"]["image_operations"], serde_json::json!([GENERATE]));
        assert_eq!(model(&["unknown", "generator", "editor"])["const_api"]["image_operations"], serde_json::json!([GENERATE, EDIT]));
        for (path, expected) in [("/v1/images/generations", "generator"), ("/v1/images/edits", "editor")] {
            let route = crate::surface::resolve_api_route("POST", path, false).unwrap();
            for request_model in [id, wire] {
                assert_eq!(select_native_media_channel_where(&config, &route, request_model, |_| true).unwrap().id, expected);
            }
            assert_eq!(select_native_media_channel_where(&config, &route, id, |c| c.id == "unknown").unwrap().id, "unknown");
        }
        config.channels[0].set_source_driver(crate::source_driver::SourceDriverId::Openrouter);
        config.channels[0].capability_profiles[0].catalog_image_operations = Some(generate);
        assert!(crate::image_models::ChannelImages::new(&config.channels[0]).model(id).unwrap().names().next().is_none());
    }

    #[test]
    fn video_and_speech_routes_use_exact_wire_evidence_with_legacy_fallback() {
        use crate::media_models::MediaOperations;
        let mut config = default_config();
        let wire = "vendor/studio";
        config.channels = [
            ("legacy", 1, false, false),
            ("movie", 2, true, false),
            ("voice", 3, false, true),
        ].into_iter().map(|(name, rank, video, speech)| {
            let mut channel = openai_api_channel(name, wire, "https://example.test/v1");
            channel.v2.local_priority = Some(rank);
            channel.capability_profiles.push(crate::model::ChannelCapabilityProfile {
                model_pattern: wire.into(), verification_state: "declared".into(),
                catalog_media_operations: MediaOperations { video, speech }, ..Default::default()
            });
            channel
        }).collect();
        for (path, expected) in [("/v1/videos", "movie"), ("/v1/audio/speech", "voice")] {
            for model in [wire, "studio"] {
                let body = serde_json::to_vec(&serde_json::json!({"model": model})).unwrap();
                for (ready, want) in [
                    (config.channels.iter().map(|c| c.id.clone()).collect(), expected),
                    (HashSet::from(["legacy".to_string()]), "legacy"),
                ] {
                    let selected = select_ready_local_channel(&config, &warp::http::Method::POST, path, &body, &ready)
                        .unwrap().unwrap();
                    assert_eq!(selected.channel.id, want, "{path} {model}");
                }
            }
        }
    }

    #[tokio::test]
    async fn multipart_image_routing_uses_uploaded_model_among_multiple_channels() {
        let mut config = default_config();
        let mut first = openai_api_channel("first-other-image", "another-image", "https://example.test/v1");
        first.v2.local_priority = Some(1);
        let mut target = openai_subscription_channel(&["gpt-image-2"]);
        target.v2.local_priority = Some(2);
        config.channels = vec![first, target];
        let ready = config.channels.iter().map(|c| c.id.clone()).collect::<HashSet<_>>();
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("content-type", "multipart/form-data; boundary=fixture".parse().unwrap());
        let body = bytes::Bytes::from_static(b"--fixture\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ngpt-image-2\r\n--fixture\r\nContent-Disposition: form-data; name=\"image\"; filename=\"image.png\"\r\nContent-Type: image/png\r\n\r\n\0\xff\r\n--fixture--\r\n");
        let routing = crate::media_request::media_routing_body(crate::surface::ApiOperation::ImagesEdits, &headers, &body).await.unwrap();
        let selected = select_ready_local_channel_with_model_route_policy(&config, &warp::http::Method::POST,
            "/v1/images/edits", &routing, &ready, &HashMap::new(), now_unix(), ModelMatchMode::Configured,
            None, &HashSet::new(), &HashSet::new()).unwrap();
        assert_eq!(selected.channel.id, "openai-account-subscription");
        assert_eq!(selected.route_model, "gpt-image-2");
    }

    #[test]
    fn non_text_model_does_not_inherit_channel_wide_dialogue_capabilities() {
        let mut channel = openai_subscription_channel(&["gpt-image-2", "gpt-6-astra"]);
        channel.capability_profiles = vec![
            crate::model::ChannelCapabilityProfile {
                protocol:"openai_responses".into(), verification_state:"verified".into(),
                tool_calls:true, tool_choice:true, reasoning:true, json_schema:true, ..Default::default()
            },
            crate::model::ChannelCapabilityProfile {
                protocol:"openai_responses".into(), model_pattern:"gpt-image-2".into(),
                verification_state:"declared".into(), catalog_metadata:true,
                catalog_text_output:Some(false), image_output:true, image_input:true, ..Default::default()
            },
        ];
        let image = LocalModelCapability::from_channel(&channel, "gpt-image-2").into_metadata();
        assert_eq!(image["image_output"], true);
        assert_eq!(image["image_input"], true);
        for field in ["tool_calls", "tool_choice", "reasoning", "json_schema"] { assert_eq!(image[field], false); }
        let text = LocalModelCapability::from_channel(&channel, "gpt-6-astra").into_metadata();
        assert_eq!(text["tool_calls"], true);
        assert_eq!(text["reasoning"], true);
    }

    #[tokio::test]
    async fn video_creation_changes_platform_only_after_confirmed_rejection() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let rejected = Arc::new(AtomicBool::new(false));
        let mode = rejected.clone();
        let first = warp::post().and(warp::path!("v1" / "videos")).map(move || {
            let mut response = warp::reply::with_status("no acknowledgement", StatusCode::SERVICE_UNAVAILABLE).into_response();
            response.headers_mut().insert(PLATFORM_MODEL_FALLBACK_SAFE_HEADER, "1".parse().unwrap());
            response.headers_mut().insert(PLATFORM_UPSTREAM_ATTEMPTS_USED_HEADER,
                if mode.load(Ordering::SeqCst) { "0" } else { "1" }.parse().unwrap());
            response
        });
        let creates = Arc::new(AtomicUsize::new(0));
        let calls = creates.clone();
        let next = warp::post().and(warp::path!("v1" / "videos")).map(move || {
            calls.fetch_add(1, Ordering::SeqCst);
            warp::reply::json(&serde_json::json!({"id":"accepted"}))
        });
        let (a, s1) = crate::bind_ephemeral!(first, ([127, 0, 0, 1], 0));
        let (b, s2) = crate::bind_ephemeral!(next, ([127, 0, 0, 1], 0));
        let tasks = [tokio::spawn(s1), tokio::spawn(s2)];
        let mut config = default_config();
        config.channels.clear();
        config.prefer_local_supply = false;
        config.endpoints = [a, b].into_iter().map(|addr| Endpoint {
            server_id: String::new(), name: addr.to_string(), base_url: format!("http://{addr}"),
            supplier_ws_url: String::new(), supplier_quic_url: String::new(), enabled: true,
        }).collect();
        let shared = Arc::new(ProxyShared::with_platform_api_key(config.clone(), Client::new(),
            Arc::new(StdMutex::new("test-device-key".to_string())), Arc::new(crate::config::LiveClientConfig::new(config)), Default::default()));
        for (confirmed, status, count) in [(false, StatusCode::SERVICE_UNAVAILABLE, 0), (true, StatusCode::OK, 1)] {
            rejected.store(confirmed, Ordering::SeqCst);
            let response = forward_with_failover(warp::http::Method::POST, "/v1/videos", "", HeaderMap::new(),
                bytes::Bytes::from_static(br#"{"model":"video","prompt":"test"}"#), &shared).await.unwrap();
            assert_eq!(response.status(), status);
            assert_eq!(creates.load(Ordering::SeqCst), count);
        }
        for task in tasks { task.abort(); }
    }

    #[test]
    fn input_price_limit_unknown_is_eligible_even_at_zero_without_becoming_a_quote() {
        let mut cfg = default_config();
        cfg.max_input_price_usd_per_1m = Some(0.0);
        let mut channel = local_model_channel(&["private-unlisted"], "http://127.0.0.1:9/v1");
        channel.share_enabled = false;
        channel.price_ratio = 3.0;
        cfg.channels = vec![channel];
        let method = warp::http::Method::POST;
        let path = "/v1/chat/completions";
        let body = br#"{"model":"private-unlisted","messages":[]}"#;
        let mut prices = RouteBlockTracker::for_request(&cfg, &method, path, body);
        let ready = HashSet::from([cfg.channels[0].id.clone()]);
        let selected = select_ready_local_channel_with_model_route_policy_in_band(
            &cfg, &method, path, body, &ready, &HashMap::new(), now_unix(),
            ModelMatchMode::ExactOnly, LocalPriorityBand::All, None,
            &HashSet::new(), &HashSet::new(), &mut prices,
        ).expect("missing price must not block a ready channel");
        assert_eq!(selected.route_model, "private-unlisted");
        assert!(prices.lowest.is_none());
        assert!(prices.build_response(path, body).is_none());
    }

    #[tokio::test]
    async fn input_price_limit_blocks_bundled_model_before_local_dispatch() {
        let mut cfg = default_config();
        cfg.platform_supply_enabled = false;
        cfg.account_device_api_key.clear();
        cfg.endpoints.clear();
        cfg.max_input_price_usd_per_1m = Some(1.0);
        let mut channel = local_model_channel(&["step-5"], "http://127.0.0.1:9/v1");
        channel.share_enabled = false;
        channel.price_ratio = 2.0;
        cfg.channels = vec![channel];
        let shared = Arc::new(ProxyShared::from_config(cfg, Client::new()));
        let blocked = forward_with_failover(
            warp::http::Method::POST, "/v1/chat/completions", "", HeaderMap::new(),
            bytes::Bytes::from_static(br#"{"model":"step-5","messages":[]}"#), &shared,
        ).await.unwrap();
        assert_eq!(blocked.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(blocked.headers()[crate::local_pricing::PLATFORM_LOWEST_INPUT_PRICE_USD_HEADER], "2");
    }

    #[tokio::test]
    async fn input_price_limit_uses_standard_short_reference_for_local_priority_request() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let upstream = warp::post()
            .and(warp::path!("v1" / "chat" / "completions"))
            .map(move || {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                warp::reply::json(&serde_json::json!({
                    "id": "chatcmpl-local-priority",
                    "object": "chat.completion",
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": "ok"},
                        "finish_reason": "stop"
                    }]
                }))
            });
        let (addr, server) = crate::bind_ephemeral!(upstream, ([127, 0, 0, 1], 0));
        let task = tokio::spawn(server);

        let mut cfg = default_config();
        cfg.platform_supply_enabled = false;
        cfg.account_device_api_key.clear();
        cfg.endpoints.clear();
        // Gemini's priority tariff is above this cap, while its standard
        // short-context reference tariff is within it.
        cfg.max_input_price_usd_per_1m = Some(0.4);
        let mut channel = local_model_channel(
            &["gemini-2.5-flash"],
            &format!("http://{addr}/v1"),
        );
        channel.share_enabled = false;
        cfg.channels = vec![channel];

        let shared = Arc::new(ProxyShared::from_config(cfg, Client::new()));
        let response = forward_with_failover(
            warp::http::Method::POST,
            "/v1/chat/completions",
            "",
            HeaderMap::new(),
            bytes::Bytes::from_static(
                br#"{"model":"gemini-2.5-flash","service_tier":"priority","messages":[]}"#,
            ),
            &shared,
        )
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // The same affordability decision must survive a large context and a
        // faster service tier. Those fields affect the frozen execution quote,
        // but they do not create a second input-price gate.
        let config = shared.config_snapshot();
        let long_body = br#"{"model":"gemini-2.5-flash","service_tier":"priority","messages":[{"role":"user","content":"large context"}]}"#;
        let mut prices = RouteBlockTracker::for_request(
            &config,
            &warp::http::Method::POST,
            "/v1/chat/completions",
            long_body,
        );
        assert!(prices.allows_local(&config.channels[0], "gemini-2.5-flash"));
        task.abort();
    }

    #[tokio::test]
    async fn input_price_limit_filters_exact_then_compatible_before_any_dispatch() {
        let mut cfg = default_config();
        cfg.platform_supply_enabled = false;
        cfg.account_device_api_key.clear();
        cfg.endpoints.clear();
        configure_model_compatibility_pair(&mut cfg, "model-a", "model-b");
        cfg.max_input_price_usd_per_1m = Some(1.0);
        let priced = |id: &str, model: &str, priority, ratio| {
            let mut channel = local_model_channel(&[model], "http://127.0.0.1:9/v1");
            channel.id = id.into();
            channel.share_enabled = false;
            channel.price_ratio = ratio;
            channel.v2.local_priority = Some(priority);
            channel.capability_profiles.push(ChannelCapabilityProfile {
                protocol: "openai_chat".into(),
                model_pattern: model.into(),
                catalog_input_usd_per_1m: Some(2.0),
                catalog_metadata: true,
                non_stream_json: true,
                ..Default::default()
            });
            channel
        };
        cfg.channels = vec![
            priced("expensive", "model-a", 1, 2.0),
            priced("compatible", "model-b", 2, 0.75),
            priced("affordable", "model-a", 3, 0.5),
            priced("unready", "model-a", 4, 0.6),
        ];
        let ready = HashSet::from(["expensive".to_owned(), "compatible".to_owned(), "affordable".to_owned()]);
        let body = br#"{"model":"model-a","messages":[]}"#;
        let select = |cfg: &ClientConfig| select_ready_local_channel_with_model_route_policy(
            cfg, &warp::http::Method::POST, "/v1/chat/completions", body, &ready, &HashMap::new(),
            now_unix(), ModelMatchMode::Configured, None, &HashSet::new(), &HashSet::new(),
        ).map(|selection| (selection.channel.id.clone(), selection.substituted));
        assert_eq!(select(&cfg), Some(("affordable".into(), false)));
        cfg.channels[1].price_ratio = 0.0;
        assert_eq!(select(&cfg), Some(("affordable".into(), false)));
        cfg.channels[2].price_ratio = 1.0;
        assert_eq!(select(&cfg), Some(("compatible".into(), true)));
        cfg.allow_model_substitution = false;
        assert_eq!(select(&cfg), None);
        cfg.allow_model_substitution = true;
        cfg.channels[1].price_ratio = 0.75;
        let shared = Arc::new(ProxyShared::from_config(cfg, Client::new()));
        shared.set_local_channel_ready("unready", false);
        let blocked = forward_with_failover(
            warp::http::Method::POST, "/v1/chat/completions", "", HeaderMap::new(),
            bytes::Bytes::from_static(body), &shared,
        ).await.unwrap();
        assert_eq!(blocked.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(blocked.headers()[crate::local_pricing::PLATFORM_LOWEST_INPUT_PRICE_USD_HEADER], "1.5");
        assert_eq!(blocked.headers()[crate::local_pricing::PLATFORM_LOWEST_INPUT_PRICE_MODEL_HEADER], "model-b");
    }

    #[tokio::test]
    async fn capped_market_request_cannot_execute_on_legacy_server() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        let legacy = warp::post().and(warp::path!("v1" / "chat" / "completions"))
            .map(move || {
                seen.fetch_add(1, Ordering::SeqCst);
                "uncapped"
            });
        let (addr, server) = crate::bind_ephemeral!(legacy, ([127, 0, 0, 1], 0));
        let task = tokio::spawn(server);
        let mut cfg = default_config();
        cfg.account_device_api_key = "fixture".into();
        cfg.max_input_price_usd_per_1m = Some(0.0);
        cfg.channels.clear();
        cfg.endpoints = vec![Endpoint {
            server_id: String::new(), name: "legacy".into(), enabled: true,
            base_url: format!("http://{addr}"), supplier_ws_url: String::new(), supplier_quic_url: String::new(),
        }];
        let shared = Arc::new(ProxyShared::from_config(normalize_config(cfg), Client::new()));
        let response = forward_with_failover(
            warp::http::Method::POST, "/v1/chat/completions", "", HeaderMap::new(),
            bytes::Bytes::from_static(br#"{"model":"gpt-5.2-codex","messages":[]}"#), &shared,
        ).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(response.headers()[PLATFORM_ERROR_CODE_HEADER], "input_price_limit_unsupported");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        task.abort();
    }

    #[tokio::test]
    async fn max_input_price_limit_skips_unshared_local_and_reports_lowest_across_market_and_local() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let local_calls = Arc::new(AtomicUsize::new(0));
        let local_calls_ref = local_calls.clone();
        let local_upstream = warp::post()
            .and(warp::path!("v1" / "chat" / "completions"))
            .map(move || {
                local_calls_ref.fetch_add(1, Ordering::SeqCst);
                warp::reply::json(&serde_json::json!({
                    "id": "chatcmpl-local",
                    "object": "chat.completion",
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": "ok"},
                        "finish_reason": "stop"
                    }]
                }))
            });
        let (local_addr, local_server) = crate::bind_ephemeral!(local_upstream, ([127, 0, 0, 1], 0));
        let local_task = tokio::spawn(local_server);

        let saw_price_header = Arc::new(StdMutex::new(None::<String>));
        let saw_price_header_ref = saw_price_header.clone();
        let platform_upstream = warp::post()
            .and(warp::path!("_const" / "priced" / "v1" / "chat" / "completions"))
            .and(warp::header::optional::<String>(
                crate::local_pricing::MAX_INPUT_PRICE_USD_HEADER,
            ))
            .map(move |limit_header: Option<String>| {
                *saw_price_header_ref.lock().unwrap() = limit_header;
                let mut response = warp::reply::with_status(
                    warp::reply::json(&serde_json::json!({
                        "error": {
                            "message": "platform too expensive",
                            "type": "invalid_request_error",
                            "code": "input_price_limit_exceeded"
                        }
                    })),
                    StatusCode::UNPROCESSABLE_ENTITY,
                )
                .into_response();
                let headers = response.headers_mut();
                headers.insert(
                    PLATFORM_ERROR_CODE_HEADER,
                    "input_price_limit_exceeded".parse().unwrap(),
                );
                headers.insert(PLATFORM_MODEL_FALLBACK_SAFE_HEADER, "1".parse().unwrap());
                headers.insert(PLATFORM_UPSTREAM_ATTEMPTS_USED_HEADER, "0".parse().unwrap());
                headers.insert(
                    crate::local_pricing::PLATFORM_LOWEST_INPUT_PRICE_USD_HEADER,
                    "6".parse().unwrap(),
                );
                headers.insert(
                    crate::local_pricing::PLATFORM_LOWEST_INPUT_PRICE_MODEL_HEADER,
                    "gpt-expensive".parse().unwrap(),
                );
                response
            });
        let (platform_addr, platform_server) =
            crate::bind_ephemeral!(platform_upstream, ([127, 0, 0, 1], 0));
        let platform_task = tokio::spawn(platform_server);

        let mut config = default_config();
        config.platform_priority = Some(1);
        config.platform_supply_enabled = true;
        config.allow_model_substitution = false;
        config.max_input_price_usd_per_1m = Some(2.0);
        let mut channel = local_model_channel(
            &["local-only-expensive"],
            &format!("http://{local_addr}/v1"),
        );
        channel.id = "local-expensive".to_string();
        channel.v2.local_priority = Some(2);
        channel.price_ratio = 0.2;
        channel.share_enabled = false;
        channel.capability_profiles.push(ChannelCapabilityProfile {
            protocol: "openai_chat".to_string(),
            model_pattern: "local-only-expensive".to_string(),
            catalog_input_usd_per_1m: Some(25.0),
            catalog_metadata: true,
            non_stream_json: true,
            ..Default::default()
        });
        config.channels = vec![channel];
        config.endpoints = vec![Endpoint {
            server_id: String::new(),
            name: "platform".to_string(),
            base_url: format!("http://{platform_addr}"),
            supplier_ws_url: String::new(),
            supplier_quic_url: String::new(),
            enabled: true,
        }];

        let mut ready = HashMap::new();
        ready.insert("local-expensive".to_string(), true);
        let live = Arc::new(crate::config::LiveClientConfig::new(config.clone()));
        let shared = Arc::new(ProxyShared::with_platform_api_key(
            config,
            Client::new(),
            Arc::new(StdMutex::new("test-device-key".to_string())),
            live,
            Arc::new(StdMutex::new(ready)),
        ));

        // Caller-supplied header must be stripped and replaced by configured limit (2).
        // When only platform matches and exceeds the cap, return localized 422.
        let mut incoming_headers = HeaderMap::new();
        incoming_headers.insert(
            crate::local_pricing::MAX_INPUT_PRICE_USD_HEADER,
            "999".parse().unwrap(),
        );
        let response = forward_with_failover(
            warp::http::Method::POST,
            "/v1/chat/completions",
            "",
            incoming_headers,
            bytes::Bytes::from_static(br#"{"model":"gpt-expensive","messages":[{"role":"user","content":"hi"}]}"#),
            &shared,
        )
        .await
        .expect("price limit response");

        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(local_calls.load(Ordering::SeqCst), 0);
        assert_eq!(saw_price_header.lock().unwrap().as_deref(), Some("2"));
        assert_eq!(
            response
                .headers()
                .get(crate::local_pricing::PLATFORM_LOWEST_INPUT_PRICE_USD_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some("6")
        );
        let body = crate::test_body_bytes(response.into_body())
            .await
            .expect("error body");
        let payload: serde_json::Value = serde_json::from_slice(&body).expect("json error");
        assert_eq!(payload["error"]["code"], "input_price_limit_exceeded");
        let message = payload["error"]["message"].as_str().unwrap_or_default();
        let expected = crate::local_pricing::format_input_price_limit_message(
            "gpt-expensive", 2.0, 6.0, "gpt-expensive", crate::local_pricing::current_display_cny_per_usd(),
        );
        assert_eq!(message, expected);

        // Unshared local quote is $25 × 0.2 = $5, below the market minimum of $6.
        let local_response = forward_with_failover(
            warp::http::Method::POST,
            "/v1/chat/completions",
            "",
            HeaderMap::new(),
            bytes::Bytes::from_static(br#"{"model":"local-only-expensive","messages":[{"role":"user","content":"hi"}]}"#),
            &shared,
        )
        .await
        .expect("local and market price rejection");
        assert_eq!(local_response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(local_response.headers()[crate::local_pricing::PLATFORM_LOWEST_INPUT_PRICE_USD_HEADER], "5");
        assert_eq!(local_response.headers()[crate::local_pricing::PLATFORM_LOWEST_INPUT_PRICE_MODEL_HEADER], "local-only-expensive");
        assert_eq!(local_calls.load(Ordering::SeqCst), 0);

        local_task.abort();
        platform_task.abort();
    }

    #[test]
    fn market_priority_only_offers_later_shared_units_and_skips_dispatched_fallbacks() {
        let mut config = default_config();
        config.platform_priority = Some(2);
        config.platform_supply_enabled = true;
        config.prefer_local_supply = true; // legacy value must not override the list
        let mut later = local_model_channel(&["gemini-4-neon"], "http://127.0.0.1:1/v1");
        later.id = "later".into();
        later.v2.local_priority = Some(3);
        later.share_enabled = true;
        let mut earlier = later.clone();
        earlier.id = "earlier".into();
        earlier.v2.local_priority = Some(1);
        let mut private = later.clone();
        private.id = "private".into();
        private.share_enabled = false;
        let mut disabled = later.clone();
        disabled.id = "disabled".into();
        disabled.enabled = false;
        config.channels = vec![earlier, later, private, disabled];
        let mut headers = HeaderMap::new();
        headers.insert(MARKET_OWN_UNITS_HEADER, "forged".parse().unwrap());
        headers.insert(MARKET_TRIED_UNITS_HEADER, "forged".parse().unwrap());
        let market = |cfg: &ClientConfig| platform_request_headers(
            &headers, cfg, "test-device", PlatformModelRouteMode::ExactOnly, 3,
        ).unwrap();
        let sent = market(&config);
        let expected = supplier_unit_id(&config.client_id, "later");
        assert_eq!(sent[MARKET_OWN_UNITS_HEADER], expected);
        assert!(!sent.contains_key(MARKET_TRIED_UNITS_HEADER));
        let tried = MarketTriedChannels::read(&config, &format!("{expected},forged").parse().unwrap()).unwrap();
        assert_eq!(tried.0, vec!["later"]);
        config.platform_priority = Some(4);
        config.prefer_local_supply = false;
        assert_eq!(market(&config)[MARKET_OWN_UNITS_HEADER], "none");
        config.platform_priority = Some(1);
        config.platform_supply_enabled = false;
        assert!(!market(&config).contains_key(MARKET_OWN_UNITS_HEADER));
    }

    #[tokio::test]
    async fn unified_platform_priority_partitions_local_tiers_and_honors_disable_switch() {
        use std::sync::atomic::AtomicUsize;
        let sub_calls = Arc::new(AtomicUsize::new(0));
        let sub_calls_ref = sub_calls.clone();
        let sub_upstream = warp::post()
            .and(warp::path!("v1" / "chat" / "completions"))
            .map(move || {
                sub_calls_ref.fetch_add(1, Ordering::SeqCst);
                warp::reply::json(&serde_json::json!({
                    "id": "chatcmpl-sub",
                    "object": "chat.completion",
                    "model": "gpt-unified",
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": "from-sub"}, "finish_reason": "stop"}]
                }))
            });
        let (sub_addr, sub_server) = crate::bind_ephemeral!(sub_upstream, ([127, 0, 0, 1], 0));
        let sub_task = tokio::spawn(sub_server);

        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls_ref = fallback_calls.clone();
        let fallback_upstream = warp::post()
            .and(warp::path!("v1" / "chat" / "completions"))
            .map(move || {
                fallback_calls_ref.fetch_add(1, Ordering::SeqCst);
                warp::reply::json(&serde_json::json!({
                    "id": "chatcmpl-fallback",
                    "object": "chat.completion",
                    "model": "gpt-unified",
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": "from-fallback"}, "finish_reason": "stop"}]
                }))
            });
        let (fallback_addr, fallback_server) =
            crate::bind_ephemeral!(fallback_upstream, ([127, 0, 0, 1], 0));
        let fallback_task = tokio::spawn(fallback_server);

        let platform_calls = Arc::new(AtomicUsize::new(0));
        let platform_calls_ref = platform_calls.clone();
        let platform_price_reject = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let platform_price_reject_ref = platform_price_reject.clone();
        let tried = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tried_ref = tried.clone();
        let platform_upstream = warp::post()
            .and(warp::path!("_const" / "priced" / "v1" / "chat" / "completions"))
            .and(warp::header::headers_cloned())
            .map(move |request: HeaderMap| {
                platform_calls_ref.fetch_add(1, Ordering::SeqCst);
                if tried_ref.load(Ordering::SeqCst) {
                    let mut response = warp::reply::with_status("rejected", StatusCode::SERVICE_UNAVAILABLE).into_response();
                    response.headers_mut().insert(PLATFORM_MODEL_FALLBACK_SAFE_HEADER, "1".parse().unwrap());
                    response.headers_mut().insert(MARKET_TRIED_UNITS_HEADER, request[MARKET_OWN_UNITS_HEADER].clone());
                    return response;
                }
                if platform_price_reject_ref.load(Ordering::SeqCst) {
                    let mut response = warp::reply::with_status(
                        warp::reply::json(&serde_json::json!({
                            "error": {
                                "message": "too expensive",
                                "type": "invalid_request_error",
                                "code": "input_price_limit_exceeded"
                            }
                        })),
                        StatusCode::UNPROCESSABLE_ENTITY,
                    )
                    .into_response();
                    let headers = response.headers_mut();
                    headers.insert(
                        PLATFORM_ERROR_CODE_HEADER,
                        "input_price_limit_exceeded".parse().unwrap(),
                    );
                    headers.insert(PLATFORM_MODEL_FALLBACK_SAFE_HEADER, "1".parse().unwrap());
                    headers.insert(PLATFORM_UPSTREAM_ATTEMPTS_USED_HEADER, "0".parse().unwrap());
                    headers.insert(
                        crate::local_pricing::PLATFORM_LOWEST_INPUT_PRICE_USD_HEADER,
                        "9".parse().unwrap(),
                    );
                    headers.insert(
                        crate::local_pricing::PLATFORM_LOWEST_INPUT_PRICE_MODEL_HEADER,
                        "gpt-unified".parse().unwrap(),
                    );
                    return response;
                }
                warp::reply::json(&serde_json::json!({
                    "id": "chatcmpl-platform",
                    "object": "chat.completion",
                    "model": "gpt-unified",
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": "from-platform"}, "finish_reason": "stop"}]
                }))
                .into_response()
            });
        let (platform_addr, platform_server) =
            crate::bind_ephemeral!(platform_upstream, ([127, 0, 0, 1], 0));
        let platform_task = tokio::spawn(platform_server);

        let mut sub_channel = local_model_channel(&["gpt-unified"], &format!("http://{sub_addr}/v1"));
        sub_channel.id = "local-sub".to_string();
        sub_channel.v2.local_priority = Some(1);

        let mut fallback_channel =
            local_model_channel(&["gpt-unified"], &format!("http://{fallback_addr}/v1"));
        fallback_channel.id = "local-fallback".to_string();
        fallback_channel.share_enabled = true;
        fallback_channel.v2.local_priority = Some(3);
        fallback_channel.price_ratio = 0.5;
        fallback_channel.capability_profiles.push(ChannelCapabilityProfile {
            protocol: "openai_chat".into(),
            model_pattern: "gpt-unified".into(),
            catalog_input_usd_per_1m: Some(2.0),
            catalog_metadata: true,
            non_stream_json: true,
            ..Default::default()
        });

        let mut config = default_config();
        config.platform_priority = Some(2);
        config.platform_supply_enabled = true;
        config.max_input_price_usd_per_1m = Some(1.0);
        config.channels = vec![sub_channel, fallback_channel];
        config.endpoints = vec![Endpoint {
            server_id: String::new(),
            name: "platform".to_string(),
            base_url: format!("http://{platform_addr}"),
            supplier_ws_url: String::new(),
            supplier_quic_url: String::new(),
            enabled: true,
        }];

        let mut ready = HashMap::new();
        ready.insert("local-sub".to_string(), true);
        ready.insert("local-fallback".to_string(), true);
        let live = Arc::new(crate::config::LiveClientConfig::new(config.clone()));
        let shared = Arc::new(ProxyShared::with_platform_api_key(
            config,
            Client::new(),
            Arc::new(StdMutex::new("test-device-key".to_string())),
            live,
            Arc::new(StdMutex::new(ready)),
        ));
        let request_body = bytes::Bytes::from_static(
            br#"{"model":"gpt-unified","messages":[{"role":"user","content":"hi"}]}"#,
        );

        // 1. Tier 1 has no known reference price and keeps its position ahead of the market.
        let r1 = forward_with_failover(
            warp::http::Method::POST,
            "/v1/chat/completions",
            "",
            HeaderMap::new(),
            request_body.clone(),
            &shared,
        )
        .await
        .expect("tier 1 response");
        assert_eq!(r1.status(), StatusCode::OK);
        assert_eq!(sub_calls.load(Ordering::SeqCst), 1);
        assert_eq!(platform_calls.load(Ordering::SeqCst), 0);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 0);

        // 2. Tier 1 unready: routes to Tier 2 (CONST Model Marketplace), NOT Tier 3 (fallback).
        shared.set_local_channel_ready("local-sub", false);
        let r2 = forward_with_failover(
            warp::http::Method::POST,
            "/v1/chat/completions",
            "",
            HeaderMap::new(),
            request_body.clone(),
            &shared,
        )
        .await
        .expect("tier 2 response");
        assert_eq!(r2.status(), StatusCode::OK);
        assert_eq!(platform_calls.load(Ordering::SeqCst), 1);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 0);

        // 3. A market price rejection leaves the affordable tier 3 route available.
        platform_price_reject.store(true, Ordering::SeqCst);
        let r3 = forward_with_failover(
            warp::http::Method::POST,
            "/v1/chat/completions",
            "",
            HeaderMap::new(),
            request_body.clone(),
            &shared,
        )
        .await
        .expect("tier 3 fallback response");
        assert_eq!(r3.status(), StatusCode::OK);
        assert_eq!(platform_calls.load(Ordering::SeqCst), 2);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);

        // If the same supplier actually ran through the market, a safe
        // fallback must not dispatch to that channel again on this device.
        tried.store(true, Ordering::SeqCst);
        let failed = forward_with_failover(
            warp::http::Method::POST, "/v1/chat/completions", "", HeaderMap::new(),
            request_body.clone(), &shared,
        ).await.unwrap();
        assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(!failed.headers().contains_key(MARKET_TRIED_UNITS_HEADER));
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
        assert_eq!(platform_calls.load(Ordering::SeqCst), 3);
        tried.store(false, Ordering::SeqCst);

        // 4. Disabling Model Marketplace (`platform_supply_enabled = false`) skips platform completely.
        platform_price_reject.store(false, Ordering::SeqCst);
        shared.live_config.lock().unwrap().platform_supply_enabled = false;
        let r4 = forward_with_failover(
            warp::http::Method::POST,
            "/v1/chat/completions",
            "",
            HeaderMap::new(),
            request_body.clone(),
            &shared,
        )
        .await
        .expect("platform disabled local-only response");
        assert_eq!(r4.status(), StatusCode::OK);
        assert_eq!(platform_calls.load(Ordering::SeqCst), 3);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 2);

        // With the market disabled an over-limit local route must stop before dispatch.
        shared.live_config.lock().unwrap().channels[1].price_ratio = 2.0;
        let blocked = forward_with_failover(
            warp::http::Method::POST, "/v1/chat/completions", "", HeaderMap::new(),
            request_body.clone(), &shared,
        ).await.unwrap();
        assert_eq!(blocked.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(blocked.headers()[crate::local_pricing::PLATFORM_LOWEST_INPUT_PRICE_USD_HEADER], "4");
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 2);

        // A test header cannot enable the market behind the user's back.
        let mut headers = HeaderMap::new();
        headers.insert(SKIP_LOCAL_SHORT_CIRCUIT_HEADER, "1".parse().unwrap());
        let r5 = forward_with_failover(
            warp::http::Method::POST,
            "/v1/chat/completions",
            "",
            headers,
            request_body,
            &shared,
        )
        .await
        .expect("disabled market");
        assert_eq!(r5.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(platform_calls.load(Ordering::SeqCst), 3);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 2);

        sub_task.abort();
        fallback_task.abort();
        platform_task.abort();
    }

    #[tokio::test]
    async fn input_price_limit_skips_unbilled_input_tokens_and_strips_internal_headers() {
        let saw_price_header = Arc::new(StdMutex::new(false));
        let saw_price_header_clone = Arc::clone(&saw_price_header);
        let upstream = warp::post()
            .and(warp::path!("v1" / "responses" / "input_tokens"))
            .and(warp::header::headers_cloned())
            .map(move |headers: HeaderMap| {
                if headers.contains_key(crate::local_pricing::MAX_INPUT_PRICE_USD_HEADER) {
                    *saw_price_header_clone.lock().unwrap() = true;
                }
                warp::reply::json(&serde_json::json!({"object": "response.input_tokens", "input_tokens": 12}))
            });
        let (addr, server) = crate::bind_ephemeral!(upstream, ([127, 0, 0, 1], 0));
        let task = tokio::spawn(server);

        let mut config = default_config();
        config.prefer_local_supply = true;
        config.max_input_price_usd_per_1m = Some(0.0);
        let mut channel = local_model_channel(&["gpt-expensive"], &format!("http://{addr}/v1"));
        channel.id = "local-expensive".to_string();
        channel.capability_profiles.push(ChannelCapabilityProfile {
            protocol: "openai_responses".to_string(),
            model_pattern: "gpt-expensive".to_string(),
            catalog_input_usd_per_1m: Some(15.0),
            catalog_metadata: true,
            non_stream_json: true,
            ..Default::default()
        });
        config.channels = vec![channel];
        config.endpoints.clear();

        let mut ready = HashMap::new();
        ready.insert("local-expensive".to_string(), true);
        let live = Arc::new(crate::config::LiveClientConfig::new(config.clone()));
        let shared = Arc::new(ProxyShared::with_platform_api_key(
            config,
            Client::new(),
            Arc::new(StdMutex::new(String::new())),
            live,
            Arc::new(StdMutex::new(ready)),
        ));

        let mut incoming_headers = HeaderMap::new();
        incoming_headers.insert(
            crate::local_pricing::MAX_INPUT_PRICE_USD_HEADER,
            "1.5".parse().unwrap(),
        );
        let response = forward_with_failover(
            warp::http::Method::POST,
            "/v1/responses/input_tokens",
            "",
            incoming_headers,
            bytes::Bytes::from_static(br#"{"model":"gpt-expensive","input":"hello"}"#),
            &shared,
        )
        .await
        .expect("unbilled input_tokens response");

        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            !*saw_price_header.lock().unwrap(),
            "internal price limit header must never be forwarded upstream"
        );
        task.abort();
    }

    #[tokio::test]
    async fn disabled_platform_supply_preserves_management_api_and_blocks_skip_local_consumer_leak() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let management_auth = Arc::new(StdMutex::new(None::<String>));
        let management_auth_ref = Arc::clone(&management_auth);
        let consumer_calls = Arc::new(AtomicUsize::new(0));
        let consumer_calls_ref = Arc::clone(&consumer_calls);

        let api_me = warp::get()
            .and(warp::path!("api" / "me"))
            .and(warp::header::optional::<String>("authorization"))
            .map(move |auth: Option<String>| {
                *management_auth_ref.lock().unwrap() = auth;
                warp::reply::json(&serde_json::json!({"ok": true}))
            });
        let chat = warp::post()
            .and(warp::path!("v1" / "chat" / "completions"))
            .map(move || {
                consumer_calls_ref.fetch_add(1, Ordering::SeqCst);
                warp::reply::with_status("should not be reached", StatusCode::OK)
            });
        let (platform_addr, platform_server) =
            crate::bind_ephemeral!(api_me.or(chat), ([127, 0, 0, 1], 0));
        let platform_task = tokio::spawn(platform_server);

        let mut config = default_config();
        config.platform_supply_enabled = false;
        config.channels.clear();
        config.endpoints = vec![Endpoint {
            server_id: "platform-1".to_string(),
            name: "platform".to_string(),
            enabled: true,
            base_url: format!("http://{platform_addr}"),
            supplier_ws_url: String::new(),
            supplier_quic_url: String::new(),
        }];
        let live = Arc::new(crate::config::LiveClientConfig::new(config.clone()));
        let shared = Arc::new(ProxyShared::with_platform_api_key(
            config,
            Client::new(),
            Arc::new(StdMutex::new("sk-platform-token".to_string())),
            live,
            Arc::new(StdMutex::new(HashMap::new())),
        ));

        // Management /api/* traffic must still authenticate against platform when marketplace is disabled.
        let mgmt_resp = forward_with_failover(
            warp::http::Method::GET,
            "/api/me",
            "",
            HeaderMap::new(),
            bytes::Bytes::new(),
            &shared,
        )
        .await
        .expect("management api response");
        assert_eq!(mgmt_resp.status(), StatusCode::OK);
        assert_eq!(
            management_auth.lock().unwrap().as_deref(),
            Some("Bearer sk-platform-token")
        );

        // Consumer request with X-Const-Api-Skip-Local: 1 must NOT leak to platform when disabled.
        let mut skip_headers = HeaderMap::new();
        skip_headers.insert(SKIP_LOCAL_SHORT_CIRCUIT_HEADER, "1".parse().unwrap());
        let consumer_resp = forward_with_failover(
            warp::http::Method::POST,
            "/v1/chat/completions",
            "",
            skip_headers,
            bytes::Bytes::from_static(br#"{"model":"gpt-6","messages":[{"role":"user","content":"hi"}]}"#),
            &shared,
        )
        .await
        .expect("disabled platform consumer response");
        assert_eq!(consumer_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            consumer_calls.load(Ordering::SeqCst),
            0,
            "consumer request must never reach platform endpoints when platform_supply_enabled=false"
        );

        platform_task.abort();
    }

    #[tokio::test]
    async fn after_platform_local_resource_owner_continuation_routes_locally_without_hitting_platform() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let platform_calls = Arc::new(AtomicUsize::new(0));
        let platform_calls_ref = Arc::clone(&platform_calls);
        let platform_upstream = warp::post()
            .and(warp::path!("v1" / "responses"))
            .map(move || {
                platform_calls_ref.fetch_add(1, Ordering::SeqCst);
                warp::reply::with_status(
                    warp::reply::json(&serde_json::json!({"error": {"message": "unknown response"}})),
                    StatusCode::BAD_REQUEST,
                )
            });
        let (platform_addr, platform_server) =
            crate::bind_ephemeral!(platform_upstream, ([127, 0, 0, 1], 0));
        let platform_task = tokio::spawn(platform_server);

        let local_calls = Arc::new(AtomicUsize::new(0));
        let local_calls_ref = Arc::clone(&local_calls);
        let local_upstream = warp::post()
            .and(warp::path!("v1" / "responses"))
            .map(move || {
                local_calls_ref.fetch_add(1, Ordering::SeqCst);
                warp::reply::json(&serde_json::json!({
                    "id": "resp_local_turn_2",
                    "object": "response",
                    "status": "completed",
                    "output": []
                }))
            });
        let (local_addr, local_server) =
            crate::bind_ephemeral!(local_upstream, ([127, 0, 0, 1], 0));
        let local_task = tokio::spawn(local_server);

        let mut config = default_config();
        config.platform_priority = Some(1);
        config.platform_supply_enabled = true;
        let mut after_channel =
            openai_api_channel("ch-after", "gpt-6", &format!("http://{local_addr}/v1"));
        after_channel.v2.local_priority = Some(2);
        config.channels = vec![after_channel];
        config.endpoints = vec![Endpoint {
            server_id: "platform-1".to_string(),
            name: "platform".to_string(),
            enabled: true,
            base_url: format!("http://{platform_addr}"),
            supplier_ws_url: String::new(),
            supplier_quic_url: String::new(),
        }];

        let mut ready = HashMap::new();
        ready.insert("ch-after".to_string(), true);
        let live = Arc::new(crate::config::LiveClientConfig::new(config.clone()));
        let shared = Arc::new(ProxyShared::with_platform_api_key(
            config,
            Client::new(),
            Arc::new(StdMutex::new("sk-platform-token".to_string())),
            live,
            Arc::new(StdMutex::new(ready)),
        ));
        shared
            .local_resource_owners
            .bind_many(vec![LocalResourceOwner {
                key: LocalResourceOwnerKey {
                    surface: crate::surface::ApiSurface::OpenAi,
                    resource_type: "response".into(),
                    resource_id: "resp_local_turn_1".into(),
                },
                channel_id: "ch-after".into(),
                route_model: "gpt-6".into(),
                updated_at_unix: now_unix(),
            }])
            .await
            .expect("bind local resource owner");

        let resp = forward_with_failover(
            warp::http::Method::POST,
            "/v1/responses",
            "",
            HeaderMap::new(),
            bytes::Bytes::from_static(
                br#"{"model":"gpt-6","previous_response_id":"resp_local_turn_1","input":"continue"}"#,
            ),
            &shared,
        )
        .await
        .expect("local resource continuation response");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(local_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            platform_calls.load(Ordering::SeqCst),
            0,
            "local-owned continuation must not leak to platform even when channel is AfterPlatform"
        );

        {
            let mut current = shared.live_config.lock().unwrap();
            current.max_input_price_usd_per_1m = Some(1.0);
            current.channels[0].capability_profiles.push(ChannelCapabilityProfile {
                model_pattern: "gpt-6".into(),
                catalog_input_usd_per_1m: Some(4.0),
                ..Default::default()
            });
        }
        let blocked = forward_with_failover(
            warp::http::Method::POST, "/v1/responses", "", HeaderMap::new(),
            bytes::Bytes::from_static(
                br#"{"model":"gpt-6","previous_response_id":"resp_local_turn_1","input":"continue"}"#,
            ), &shared,
        ).await.unwrap();
        assert_eq!(blocked.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(blocked.headers()[crate::local_pricing::PLATFORM_LOWEST_INPUT_PRICE_USD_HEADER], "4");
        assert_eq!(local_calls.load(Ordering::SeqCst), 1);
        assert_eq!(platform_calls.load(Ordering::SeqCst), 0);

        platform_task.abort();
        local_task.abort();
    }

    #[tokio::test]
    async fn web_search_endpoints_require_owner_and_eligible_routes_regardless_of_skill_installation() {
        let mut cfg=default_config();
        cfg.api_key="fixture-owner".into();
        cfg.channels.clear();
        let shared=Arc::new(ProxyShared::from_config(cfg,Client::new()));
        let proxy=warp::method().and(warp::path::full()).and(optional_raw_query())
            .and(warp::header::headers_cloned()).and(warp::body::bytes())
            .and(with_shared(shared.clone())).and_then(proxy_request);
        let send = |path: &str, key: &str, query: &str| warp::test::request().method("POST")
            .path(path).header("x-api-key", key).json(&serde_json::json!({"query":query}));
        for skill in [false, true] {
            shared.live_config.lock().unwrap().configure_search_skill = skill;
            let path = crate::web_search::SUPPLIER_PATH;
            assert_eq!(send(path, "fixture-owner", "test").reply(&proxy).await.status(), 503);
            assert_eq!(send(path, "not-owner", "test").reply(&proxy).await.status(), 403);
            assert_eq!(send("/__const/agy-search", "fixture-owner", "test").reply(&proxy).await.status(), 404);
        }
    }

    fn claude_web_search_helper(stream: bool) -> serde_json::Value {
        serde_json::json!({
            "model":"gemini-4-neon","stream":stream,"max_tokens":32000,
            "system":[{"type":"text","text":"You run a web search for another Claude model, which is waiting on the result."}],
            "messages":[{"role":"user","content":[{"type":"text","text":"Perform a web search for the query: mock query"}]}],
            "tools":[{"type":"web_search_20250305","name":"web_search","max_uses":8}],
            "tool_choice":{"type":"auto"}
        })
    }

    #[tokio::test]
    async fn claude_web_search_helper_only_converts_preflight_refusal_after_routing() {
        use std::sync::atomic::AtomicUsize;
        let requests = Arc::new(AtomicUsize::new(0));
        let calls = requests.clone();
        let platform = warp::post().and(warp::path!("_const" / "priced" / "anthropic" / "v1" / "messages"))
            .and(warp::body::bytes())
            .map(move |_: bytes::Bytes| {
                calls.fetch_add(1, Ordering::SeqCst);
                let mut reply = error_response(StatusCode::UNPROCESSABLE_ENTITY, "unsupported hosted tool");
                for (name, value) in [(PLATFORM_ERROR_CODE_HEADER, "capability_mismatch"),
                    (PLATFORM_UPSTREAM_ATTEMPTS_USED_HEADER, "0"), (PLATFORM_MODEL_FALLBACK_SAFE_HEADER, "1")] {
                    reply.headers_mut().insert(name, value.parse().unwrap());
                }
                reply
            });
        let (addr, server) = crate::bind_ephemeral!(platform, ([127,0,0,1],0));
        let task = tokio::spawn(server);
        let mut cfg = default_config();
        cfg.api_key = "fixture-owner".into();
        cfg.configure_search_skill = false;
        cfg.account_device_api_key = "fixture-platform".into();
        cfg.channels.clear();
        cfg.allow_model_substitution = false;
        cfg.max_input_price_usd_per_1m = Some(0.1);
        cfg.endpoints = vec![Endpoint {
            server_id:String::new(), name:"fixture".into(), base_url:format!("http://{addr}"),
            supplier_ws_url:String::new(),supplier_quic_url:String::new(),enabled:true,
        }];
        let shared = Arc::new(ProxyShared::from_config(normalize_config(cfg), Client::new()));
        let proxy = warp::method().and(warp::path::full()).and(optional_raw_query())
            .and(warp::header::headers_cloned()).and(warp::body::bytes())
            .and(with_shared(shared)).and_then(proxy_request);
        let send = |body: &serde_json::Value| warp::test::request()
            .method("POST").path("/anthropic/v1/messages?beta=true")
            .header("x-api-key", "fixture-owner").header("user-agent","claude-cli/2.1.348 (external, sdk-cli)")
            .json(body);
        let mut helper = claude_web_search_helper(true);
        // A restricted query cannot be widened to a public search, even on preflight failure.
        helper["tools"][0]["allowed_domains"] = serde_json::json!(["example.test"]);
        let response = send(&helper).reply(&proxy).await;
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        assert_eq!(response.status(), StatusCode::OK, "code={:?}, attempts={:?} safe={:?}",
            response.headers().get(PLATFORM_ERROR_CODE_HEADER), response.headers().get(PLATFORM_UPSTREAM_ATTEMPTS_USED_HEADER),
            response.headers().get(PLATFORM_MODEL_FALLBACK_SAFE_HEADER));
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        let events = std::str::from_utf8(response.body()).unwrap().lines()
            .filter_map(|s| s.strip_prefix("data: "))
            .map(|s| serde_json::from_str::<serde_json::Value>(s).unwrap()).collect::<Vec<_>>();
        assert_eq!(events.iter().map(|e| e["type"].as_str().unwrap()).collect::<Vec<_>>(),
            ["message_start","content_block_start","content_block_delta","content_block_stop",
             "content_block_start","content_block_stop","message_delta","message_stop"]);
        assert_eq!(events[1]["content_block"]["id"], events[4]["content_block"]["tool_use_id"]);
        assert_eq!(events[2]["delta"]["partial_json"], r#"{"query":"mock query"}"#);
        assert_eq!(events[4]["content_block"]["content"]["error_code"], "unavailable");
        assert_eq!(events[6]["usage"]["output_tokens"], 0);
        helper["stream"] = false.into();
        let response = send(&helper).reply(&proxy).await;
        let message: serde_json::Value = serde_json::from_slice(response.body()).unwrap();
        assert_eq!(message["content"][1]["content"]["type"],"web_search_tool_result_error");
        assert_eq!(message["usage"]["server_tool_use"]["web_search_requests"],0);
        helper["system"] = serde_json::json!([{"type":"text","text":"normal agent"}]);
        assert_eq!(send(&helper).reply(&proxy).await.status(), 422);
        assert_eq!(requests.load(Ordering::SeqCst), 3);
        task.abort();
    }

    #[tokio::test]
    async fn gemini_cli_web_search_keeps_private_context_out_and_preserves_grounding() {
        use crate::web_search::{Hit, SearchResults};
        let path = "/gemini/v1beta/models/gemini-4-neon:generateContent";
        let mut headers = HeaderMap::new();
        headers.insert("user-agent", "GeminiCLI/0.1".parse().unwrap());
        let refusal = agent_search::record_unused_budget(
            &warp::http::Method::POST, path, &headers,
            Ok(crate::local_pricing::build_input_price_limit_response(
                path,"gemini-4-neon",0.1,1.2,"gemini-4-neon",7.0)),
        ).unwrap();
        let req = serde_json::json!({
            "contents":[{"role":"user","parts":[{"text":"public query"}]}],
            "tools":[{"googleSearch":{}}],"systemInstruction":{"parts":[{"text":"private fixture"}]}
        });
        let classify = |body:&serde_json::Value| agent_search::refused_helper(&headers,&body.to_string().into(),&refusal);
        assert!(agent_search::gemini_query(&HeaderMap::new(),&req).is_none());
        for (key,value) in [
            ("contents",serde_json::json!([req["contents"][0],req["contents"][0]])),
            ("tools",serde_json::json!([{"googleSearch":{"excludeDomains":["example.test"]}}])),
            ("tools",serde_json::json!([{"googleSearch":{}},{"googleMaps":{}}])),
            ("cachedContent",serde_json::json!("private")),
        ] {
            let mut other=req.clone();
            other[key]=value;
            assert!(classify(&other).is_none(),"{key}");
            assert!(agent_search::missed_helper(&warp::http::Method::POST, path, &headers, &other.to_string().into()).is_none());
        }
        let reply=classify(&req).unwrap().resolve(async |q: &str| {
            assert_eq!(q,"public query");
            Ok(SearchResults {source:"mock".into(),results:vec![Hit{
                source:"mock".into(),title:"Demo".into(),url:"https://example.test/".into(),snippet:"excerpt".into(),
            }]})
        }).await;
        assert_eq!(reply.status(),StatusCode::OK);
        let raw=http_body_util::BodyExt::collect(reply.into_body()).await.unwrap().to_bytes();
        let response:serde_json::Value=serde_json::from_slice(&raw).unwrap();
        assert!(!response.to_string().contains("private fixture"));
        let candidate=&response["candidates"][0];
        assert_eq!(candidate["groundingMetadata"]["groundingChunks"][0]["web"]["uri"],"https://example.test/");
        assert!(candidate["content"]["parts"][0]["text"].as_str().unwrap().contains("excerpt"));
        assert_eq!(response["usageMetadata"]["totalTokenCount"],0);
    }

    #[tokio::test]
    async fn claude_web_search_local_results_match_stream_and_json_without_replaying_model() {
        use crate::web_search::{Hit, SearchResults};
        let mut headers = HeaderMap::new();
        headers.insert("user-agent", "claude-cli/2.1.353".parse().unwrap());
        let path = "/anthropic/v1/messages";
        let refusal = agent_search::record_unused_budget(
            &warp::http::Method::POST, path, &headers,
            Ok(crate::local_pricing::build_input_price_limit_response(
                path, "gemini-4-neon", 0.1, 1.2, "gemini-4-neon", 7.0)),
        ).unwrap();
        let classify = |request: serde_json::Value| {
            agent_search::refused_helper(&headers, &request.to_string().into(), &refusal).unwrap()
        };
        let lookup = async |query: &str| {
            assert_eq!(query, "mock query");
            Ok(SearchResults { source: "mock".into(), results: vec![Hit {
                source: "mock".into(), title: "Example".into(), url: "https://example.test/".into(), snippet: "网页摘录".into(),
            }] })
        };
        let bytes = async |reply: warp::reply::Response| {
            assert_eq!(reply.status(), 200);
            http_body_util::BodyExt::collect(reply.into_body()).await.unwrap().to_bytes()
        };
        let body = bytes(classify(claude_web_search_helper(false)).resolve(lookup).await).await;
        let msg: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let blocks = &msg["content"];
        assert_eq!(blocks[0]["id"], blocks[1]["tool_use_id"]);
        assert_eq!(blocks[1]["content"], serde_json::json!([{
            "type":"web_search_result","title":"Example","url":"https://example.test/"
        }]));
        assert!(blocks[2]["text"].as_str().unwrap().contains("网页摘录"));
        assert_eq!(msg["usage"]["server_tool_use"]["web_search_requests"], 0);
        assert_eq!(msg["stop_reason"], "end_turn");
        let body = bytes(classify(claude_web_search_helper(true)).resolve(lookup).await).await;
        let events = std::str::from_utf8(&body).unwrap().lines()
            .filter_map(|s| s.strip_prefix("data: "))
            .map(|s| serde_json::from_str::<serde_json::Value>(s).unwrap()).collect::<Vec<_>>();
        assert_eq!(events[1]["content_block"]["id"], events[4]["content_block"]["tool_use_id"]);
        assert_eq!(events[4]["content_block"]["content"], blocks[1]["content"]);
        assert_eq!(events[6]["content_block"]["type"], "text");
        assert_eq!(events[7]["delta"]["text"], blocks[2]["text"]);
        assert_eq!(events[8]["type"], "content_block_stop");
        assert_eq!(events[9]["delta"]["stop_reason"], "end_turn");
        assert_eq!(events[10]["type"], "message_stop");

        for restriction in [
            serde_json::json!({"blocked_domains":["example.test"]}),
            serde_json::json!({"allowed_domains":["example.test"]}),
            serde_json::json!({"max_uses":0}),
            serde_json::json!({"user_location":{"country":"CA"}}),
        ] {
            let mut helper = claude_web_search_helper(false);
            helper["tools"][0].as_object_mut().unwrap().extend(restriction.as_object().unwrap().clone());
            let reply = classify(helper).resolve(async |_| panic!("unexpected network search")).await;
            let msg: serde_json::Value = serde_json::from_slice(&bytes(reply).await).unwrap();
            assert_eq!(msg["content"][1]["content"]["error_code"], "unavailable");
        }
        let reply = classify(claude_web_search_helper(false))
            .resolve(async |_| Err("offline".into())).await;
        let msg: serde_json::Value = serde_json::from_slice(&bytes(reply).await).unwrap();
        assert_eq!(msg["content"][1]["content"]["error_code"], "unavailable");
    }

    #[test]
    fn claude_web_search_does_not_hide_main_turns_forced_tools_or_post_dispatch_errors() {
        let mut headers = HeaderMap::new();
        headers.insert("user-agent", "claude-cli/2.1.348".parse().unwrap());
        let path = "/anthropic/v1/messages";
        let req = claude_web_search_helper(true);
        let eligible = |request: &serde_json::Value, response: &warp::reply::Response| {
            agent_search::refused_helper(&headers, &request.to_string().into(), response).is_some()
        };
        let preflight = |result| agent_search::record_unused_budget(
            &warp::http::Method::POST, path, &headers, result).unwrap();
        let missed = |request: &serde_json::Value| {
            agent_search::missed_helper(&warp::http::Method::POST, path, &headers, &request.to_string().into()).is_some()
        };
        assert!(missed(&req));
        for (field, value) in [
            ("allowed_domains", serde_json::json!(["example.test"])),
            ("blocked_domains", serde_json::json!(["example.test"])),
            ("user_location", serde_json::json!({"type":"approximate","city":"Berlin"})),
        ] {
            let mut restricted = req.clone();
            restricted["tools"][0][field] = value;
            assert!(!missed(&restricted));
        }
        let mut price = crate::local_pricing::build_input_price_limit_response(
            path,"gemini-4-neon",0.1,1.2,"gemini-4-neon",7.0);
        assert!(!eligible(&req, &price));
        price = preflight(Ok(price));
        assert!(eligible(&req, &price));
        for (key, value) in [
            ("tool_choice", serde_json::json!({"type":"tool","name":"web_search"})),
            ("tools", serde_json::json!([{"name":"WebSearch","input_schema":{"type":"object"}}])),
            ("tools", serde_json::json!([req["tools"][0],{"name":"Read","input_schema":{}}])),
            ("messages", serde_json::json!([req["messages"][0],req["messages"][0]])),
            ("system", serde_json::json!([])),
        ] {
            let mut changed = req.clone();
            changed[key] = value;
            assert!(!eligible(&changed,&price), "{key}");
            assert!(!missed(&changed), "{key}");
        }
        let mut refusal = preflight(Ok(error_response(StatusCode::UNPROCESSABLE_ENTITY, "other 422")));
        assert!(!eligible(&req,&refusal));
        refusal.headers_mut().insert(PLATFORM_ERROR_CODE_HEADER, "capability_mismatch".parse().unwrap());
        refusal.headers_mut().insert(PLATFORM_MODEL_FALLBACK_SAFE_HEADER,"1".parse().unwrap());
        assert!(!eligible(&req,&refusal));
        refusal.headers_mut().insert(PLATFORM_UPSTREAM_ATTEMPTS_USED_HEADER,"1".parse().unwrap());
        assert!(!eligible(&req,&refusal));
        refusal.headers_mut().insert(PLATFORM_UPSTREAM_ATTEMPTS_USED_HEADER,"0".parse().unwrap());
        assert!(eligible(&req, &refusal));
        let other = agent_search::record_unused_budget(
            &warp::http::Method::POST, path, &HeaderMap::new(),
            Ok(crate::local_pricing::build_input_price_limit_response(
                path,"gemini-4-neon",0.1,1.2,"gemini-4-neon",7.0))).unwrap();
        assert!(!eligible(&req, &other));
        let mut payload = serde_json::json!({
            "error_kind":"capability_mismatch", "safe_to_retry_other_channel":true
        });
        // Even a valid local refusal must not hide a previous upstream attempt.
        assert!(!eligible(&req, &proxy_execution_error_response(&anyhow!(payload.to_string()))));
        assert!(eligible(&req, &preflight(Err(anyhow!(payload.to_string())))));
        payload[crate::supplier::EXECUTION_EVIDENCE_FIELD] = serde_json::json!({"upstream_attempted":true});
        assert!(!eligible(&req, &preflight(Err(anyhow!(payload.to_string())))));
        let mut local = error_response(StatusCode::UNPROCESSABLE_ENTITY,"local");
        local.extensions_mut().insert(LocalCapabilityMismatch);
        assert!(!eligible(&req,&local));
        local.extensions_mut().insert(LocalRetryBudgetExempt {channel_admission:false});
        assert!(!eligible(&req,&local));
        local = preflight(Ok(local));
        assert!(eligible(&req,&local));
        local.extensions_mut().insert(LocalRetryForbidden);
        assert!(!eligible(&req,&local));
    }

    #[tokio::test]
    async fn codex_implicit_web_search_strips_for_non_openai_and_falls_back_on_openai_422() {
        use warp::Filter;

        // Unit checks for vendor detection and tool_choice preservation.
        assert!(crate::tool_model_metadata::catalog_model_is_openai("gpt-6.2-astra"));
        assert!(crate::tool_model_metadata::catalog_model_is_openai("gpt-5.4-preview"));
        assert!(crate::tool_model_metadata::catalog_model_is_openai("o3-mini"));
        assert!(crate::tool_model_metadata::catalog_model_is_openai("openai/custom"));
        assert!(!crate::tool_model_metadata::catalog_model_is_openai("claude-opus-5-5"));
        assert!(!crate::tool_model_metadata::catalog_model_is_openai("gemini-4-neon"));
        assert!(!crate::tool_model_metadata::catalog_model_is_openai("custom-third-party"));

        let mut forced = serde_json::json!({
            "model": "claude-opus-5-5",
            "tools": [{"type": "web_search"}],
            "tool_choice": {"type": "web_search"}
        });
        assert!(!strip_codex_implicit_web_search_value(&mut forced));
        assert_eq!(forced["tools"].as_array().unwrap().len(), 1);

        let mut required_only_search = serde_json::json!({
            "model": "claude-opus-5-5",
            "tools": [{"type": "web_search"}],
            "tool_choice": "required"
        });
        assert!(!strip_codex_implicit_web_search_value(&mut required_only_search));
        assert_eq!(required_only_search["tools"].as_array().unwrap().len(), 1);

        let mut sole_search_auto = serde_json::json!({
            "model": "claude-opus-5-5",
            "tools": [{"type": "web_search"}],
            "parallel_tool_calls": true
        });
        assert!(strip_codex_implicit_web_search_value(&mut sole_search_auto));
        assert!(sole_search_auto.get("tools").is_none());
        assert!(sole_search_auto.get("parallel_tool_calls").is_none());

        // Verify fallback safety gate across local and platform scopes:
        // LocalRetryForbidden, pricing_not_supported 422, post-dispatch platform 422, and plain 503 never replay.
        let mut forbidden_422 = error_response(StatusCode::UNPROCESSABLE_ENTITY, "post-dispatch 422");
        forbidden_422.extensions_mut().insert(LocalRetryForbidden);
        assert!(!response_allows_codex_web_search_fallback(
            ModelSupplyScope::Local(LocalPriorityBand::All),
            &forbidden_422
        ));

        let mut local_cap_422 = error_response(StatusCode::UNPROCESSABLE_ENTITY, "capability mismatch");
        local_cap_422.extensions_mut().insert(LocalCapabilityMismatch);
        assert!(response_allows_codex_web_search_fallback(
            ModelSupplyScope::Local(LocalPriorityBand::All),
            &local_cap_422
        ));

        let mut pricing_422 = error_response(StatusCode::UNPROCESSABLE_ENTITY, "no pricing");
        pricing_422.headers_mut().insert(
            PLATFORM_ERROR_CODE_HEADER,
            warp::http::HeaderValue::from_static("pricing_not_supported"),
        );
        pricing_422.headers_mut().insert(
            PLATFORM_MODEL_ROUTE_MODE_APPLIED_HEADER,
            warp::http::HeaderValue::from_static("exact-only"),
        );
        pricing_422.headers_mut().insert(
            PLATFORM_MODEL_FALLBACK_SAFE_HEADER,
            warp::http::HeaderValue::from_static("1"),
        );
        assert!(!response_allows_codex_web_search_fallback(
            ModelSupplyScope::Platform,
            &pricing_422
        ));

        let mut unsafe_platform_422 = error_response(StatusCode::UNPROCESSABLE_ENTITY, "post-dispatch");
        unsafe_platform_422.headers_mut().insert(
            PLATFORM_MODEL_ROUTE_MODE_APPLIED_HEADER,
            warp::http::HeaderValue::from_static("exact-only"),
        );
        assert!(!response_allows_codex_web_search_fallback(
            ModelSupplyScope::Platform,
            &unsafe_platform_422
        ));

        let mut safe_platform_422 = error_response(StatusCode::UNPROCESSABLE_ENTITY, "capability mismatch");
        safe_platform_422.headers_mut().insert(
            PLATFORM_MODEL_ROUTE_MODE_APPLIED_HEADER,
            warp::http::HeaderValue::from_static("exact-only"),
        );
        safe_platform_422.headers_mut().insert(
            PLATFORM_MODEL_FALLBACK_SAFE_HEADER,
            warp::http::HeaderValue::from_static("1"),
        );
        assert!(!response_allows_codex_web_search_fallback(
            ModelSupplyScope::Platform, &safe_platform_422
        ));
        safe_platform_422.headers_mut().insert(
            PLATFORM_ERROR_CODE_HEADER,
            warp::http::HeaderValue::from_static("capability_mismatch"),
        );
        assert!(response_allows_codex_web_search_fallback(
            ModelSupplyScope::Platform,
            &safe_platform_422
        ));

        let plain_503 = error_response(StatusCode::SERVICE_UNAVAILABLE, "upstream overloaded");
        assert!(!response_allows_codex_web_search_fallback(
            ModelSupplyScope::Platform,
            &plain_503
        ));
        assert!(!response_allows_codex_web_search_fallback(
            ModelSupplyScope::Local(LocalPriorityBand::All),
            &plain_503
        ));

        let mut no_route_503 = error_response(StatusCode::SERVICE_UNAVAILABLE, "no route");
        no_route_503.extensions_mut().insert(LocalNoMatchingRoute);
        assert!(response_allows_codex_web_search_fallback(
            ModelSupplyScope::Local(LocalPriorityBand::All),
            &no_route_503
        ));

        let mut mixed_allowed = serde_json::json!({
            "model": "claude-opus-5-5",
            "tools": [
                {"type": "function", "name": "shell"},
                {"type": "web_search_preview"}
            ],
            "tool_choice": {
                "type": "allowed_tools",
                "mode": "auto",
                "tools": [
                    {"type": "function", "name": "shell"},
                    {"type": "web_search_preview"}
                ]
            },
            "include": ["web_search_call.action.sources", "reasoning.encrypted_content"]
        });
        assert!(strip_codex_implicit_web_search_value(&mut mixed_allowed));
        assert_eq!(mixed_allowed["tools"].as_array().unwrap().len(), 1);
        assert_eq!(mixed_allowed["tool_choice"]["tools"].as_array().unwrap().len(), 1);
        assert_eq!(
            mixed_allowed["include"],
            serde_json::json!(["reasoning.encrypted_content"])
        );

        // End-to-end HTTP proxy checks.
        let seen = Arc::new(StdMutex::new(Vec::<serde_json::Value>::new()));
        let reject_openai_web_search = Arc::new(AtomicBool::new(false));
        let seen_filter = seen.clone();
        let reject_filter = reject_openai_web_search.clone();
        let upstream = warp::post()
            .and(warp::path!("v1" / "responses"))
            .and(warp::header::headers_cloned())
            .and(warp::body::bytes())
            .map(move |headers: warp::http::HeaderMap, raw: bytes::Bytes| {
                let decoded = if headers.contains_key(warp::http::header::CONTENT_ENCODING) {
                    crate::outgoing_secrets::decoded_prompt(&headers, &raw).unwrap()
                } else {
                    raw
                };
                let body: serde_json::Value = serde_json::from_slice(&decoded).unwrap();
                seen_filter.lock().unwrap().push(body.clone());
                let has_web_search = body
                    .get("tools")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|tools| tools.iter().any(tool_entry_is_codex_web_search));
                if reject_filter.load(Ordering::SeqCst) && has_web_search {
                    let mut response = error_response(StatusCode::UNPROCESSABLE_ENTITY, "unsupported request");
                    if body["input"] != "unrelated rejection" {
                        response.headers_mut().insert(PLATFORM_ERROR_CODE_HEADER, "capability_mismatch".parse().unwrap());
                        response.headers_mut().insert(PLATFORM_MODEL_FALLBACK_SAFE_HEADER, "1".parse().unwrap());
                        if body["input"] == "attempts exhausted" {
                            response.headers_mut().insert(PLATFORM_UPSTREAM_ATTEMPTS_USED_HEADER, "3".parse().unwrap());
                        }
                    }
                    return response;
                }
                warp::reply::json(&serde_json::json!({
                    "id": "resp_ok",
                    "object": "response",
                    "status": "completed",
                    "model": body["model"],
                    "output": []
                }))
                .into_response()
            });
        let (address, server) = crate::bind_ephemeral!(upstream, ([127, 0, 0, 1], 0));
        let task = tokio::spawn(server);

        let mut cfg = default_config();
        cfg.api_key = "test-owner-key".into();
        cfg.account_device_api_key = "test-platform-key".into();
        cfg.protect_outgoing_secrets = false;
        cfg.channels.clear();
        cfg.endpoints = vec![Endpoint {
            server_id: String::new(),
            name: "platform".into(),
            base_url: format!("http://{address}"),
            supplier_ws_url: String::new(),
            supplier_quic_url: String::new(),
            enabled: true,
        }];
        let shared = Arc::new(ProxyShared::from_config(normalize_config(cfg), Client::new()));
        let proxy = warp::method()
            .and(warp::path::full())
            .and(optional_raw_query())
            .and(warp::header::headers_cloned())
            .and(warp::body::bytes())
            .and(with_shared(shared))
            .and_then(proxy_request);

        let codex_post = |body: &serde_json::Value| {
            warp::test::request()
                .method("POST")
                .path("/v1/responses")
                .header("authorization", "Bearer test-owner-key")
                .header("content-type", "application/json")
                .header("originator", "Codex Desktop")
                .header("user-agent", "Codex Desktop/0.177.1 (Windows 11; x86_64) unknown")
                .json(body)
        };

        // 1. Native Codex + non-OpenAI model proactively strips implicit web_search before upstream.
        let claude_req = serde_json::json!({
            "model": "claude-opus-5-5",
            "input": "hello",
            "tools": [
                {"type": "function", "name": "shell"},
                {"type": "web_search", "external_web_access": true}
            ],
            "include": ["web_search_call.action.sources", "reasoning.encrypted_content"]
        });
        let r1 = codex_post(&claude_req).reply(&proxy).await;
        assert_eq!(r1.status(), 200);
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert_eq!(
            seen.lock().unwrap()[0]["tools"],
            serde_json::json!([{"type": "function", "name": "shell"}])
        );
        assert_eq!(
            seen.lock().unwrap()[0]["include"],
            serde_json::json!(["reasoning.encrypted_content"])
        );

        // 2. Native Codex + OpenAI model preserves web_search when upstream supports it.
        seen.lock().unwrap().clear();
        let openai_req = serde_json::json!({
            "model": "gpt-6.2-astra",
            "input": "hello",
            "tools": [
                {"type": "function", "name": "shell"},
                {"type": "web_search", "external_web_access": true}
            ],
            "include": ["web_search_call.action.sources"]
        });
        let r2 = codex_post(&openai_req).reply(&proxy).await;
        assert_eq!(r2.status(), 200);
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert_eq!(seen.lock().unwrap()[0]["tools"].as_array().unwrap().len(), 2);

        // 3. Native Codex + OpenAI model falls back once without web_search after 422 capability_mismatch.
        seen.lock().unwrap().clear();
        reject_openai_web_search.store(true, Ordering::SeqCst);
        let r3 = codex_post(&openai_req).reply(&proxy).await;
        assert_eq!(r3.status(), 200);
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert_eq!(seen.lock().unwrap()[0]["tools"].as_array().unwrap().len(), 2);
        assert_eq!(
            seen.lock().unwrap()[1]["tools"],
            serde_json::json!([{"type": "function", "name": "shell"}])
        );
        assert!(seen.lock().unwrap()[1].get("include").is_none());

        // 4. Compressed (gzip) OpenAI POST /v1/responses still enters fidelity stages and falls back on 422.
        {
            use std::io::Write;
            seen.lock().unwrap().clear();
            reject_openai_web_search.store(true, Ordering::SeqCst);
            let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            gzip.write_all(openai_req.to_string().as_bytes()).unwrap();
            let r_gz = warp::test::request()
                .method("POST")
                .path("/v1/responses")
                .header("authorization", "Bearer test-owner-key")
                .header("content-type", "application/json")
                .header("content-encoding", "gzip")
                .header("originator", "Codex Desktop")
                .header("user-agent", "Codex Desktop/0.177.1 (Windows 11; x86_64) unknown")
                .body(gzip.finish().unwrap())
                .reply(&proxy)
                .await;
            assert_eq!(r_gz.status(), 200);
            assert_eq!(seen.lock().unwrap().len(), 2);
            assert_eq!(
                seen.lock().unwrap()[1]["tools"],
                serde_json::json!([{"type": "function", "name": "shell"}])
            );
        }

        for input in ["unrelated rejection", "attempts exhausted"] {
            seen.lock().unwrap().clear();
            let mut rejected = openai_req.clone();
            rejected["input"] = input.into();
            let response = codex_post(&rejected).reply(&proxy).await;
            assert_eq!(response.status(), 422);
            assert_eq!(seen.lock().unwrap().len(), 1, "{input}");
        }

        // 5. Non-Codex caller retains web_search even on non-OpenAI models.
        seen.lock().unwrap().clear();
        reject_openai_web_search.store(false, Ordering::SeqCst);
        let r4 = warp::test::request()
            .method("POST")
            .path("/v1/responses")
            .header("authorization", "Bearer test-owner-key")
            .header("content-type", "application/json")
            .json(&claude_req)
            .reply(&proxy)
            .await;
        assert_eq!(r4.status(), 200);
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert_eq!(seen.lock().unwrap()[0]["tools"].as_array().unwrap().len(), 2);

        task.abort();
    }

    #[tokio::test]
    async fn codex_implicit_web_search_preserves_local_priority_and_forced_search() {
        use warp::Filter;

        let seen_chat = Arc::new(StdMutex::new(Vec::<serde_json::Value>::new()));
        let seen_filter = seen_chat.clone();
        let chat_upstream = warp::post()
            .and(warp::path!("v1" / "chat" / "completions"))
            .and(warp::body::json())
            .map(move |body: serde_json::Value| {
                seen_filter.lock().unwrap().push(body.clone());
                warp::reply::json(&serde_json::json!({
                    "id": "chatcmpl_codex_retry",
                    "object": "chat.completion",
                    "model": body["model"],
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": "ok"},
                        "finish_reason": "stop"
                    }]
                }))
            });
        // The first local channel can run this model, but its Chat wire cannot
        // represent hosted search. Don't skip it for the metered market.
        let market_calls = Arc::new(StdMutex::new(Vec::new()));
        let calls = market_calls.clone();
        let market = warp::post()
            .and(warp::path!("v1" / "responses"))
            .and(warp::body::json())
            .map(move |body: serde_json::Value| {
                calls.lock().unwrap().push(body["tool_choice"].clone());
                warp::reply::json(&serde_json::json!({
                    "id": "resp_market", "object": "response", "status": "completed",
                    "model": body["model"], "output": []
                }))
            });
        let (address, server) = crate::bind_ephemeral!(chat_upstream.or(market), ([127, 0, 0, 1], 0));
        let task = tokio::spawn(server);

        let mut cfg = default_config();
        cfg.api_key = "test-owner-key".into();
        cfg.account_device_api_key = "test-platform-key".into();
        cfg.platform_priority = Some(2);
        cfg.platform_supply_enabled = true;
        cfg.endpoints = vec![Endpoint {
            server_id: String::new(),
            name: "platform".into(),
            base_url: format!("http://{address}"),
            supplier_ws_url: String::new(),
            supplier_quic_url: String::new(),
            enabled: true,
        }];
        cfg.protect_outgoing_secrets = false;
        cfg.allow_model_substitution = true;
        let mut chat_channel =
            local_model_channel(&["gpt-6.2-astra"], &format!("http://{address}/v1"));
        chat_channel.v2.local_priority = Some(1);
        let ready_id = chat_channel.id.clone();
        cfg.channels = vec![chat_channel];

        let mut ready = HashMap::new();
        ready.insert(ready_id, true);
        let cfg = normalize_config(cfg);
        let live = Arc::new(crate::config::LiveClientConfig::new(cfg.clone()));
        let platform_key = Arc::new(StdMutex::new(cfg.account_device_api_key.clone()));
        let shared = Arc::new(ProxyShared::with_platform_api_key(
            cfg,
            Client::new(),
            platform_key,
            live,
            Arc::new(StdMutex::new(ready)),
        ));
        let proxy = warp::method()
            .and(warp::path::full())
            .and(optional_raw_query())
            .and(warp::header::headers_cloned())
            .and(warp::body::bytes())
            .and(with_shared(shared))
            .and_then(proxy_request);

        let req_body = serde_json::json!({
            "model": "gpt-6.2-astra",
            "input": "hello",
            "tools": [
                {"type": "function", "name": "shell", "parameters": {"type": "object"}},
                {"type": "web_search", "external_web_access": true}
            ],
            "include": ["web_search_call.action.sources"]
        });
        let resp = warp::test::request()
            .method("POST")
            .path("/v1/responses")
            .header("authorization", "Bearer test-owner-key")
            .header("content-type", "application/json")
            .header("originator", "Codex Desktop")
            .header("user-agent", "Codex Desktop/0.177.1 (Windows 11; x86_64) unknown")
            .json(&req_body)
            .reply(&proxy)
            .await;
        assert_eq!(
            resp.status(),
            200,
            "local chat-only exact model should succeed after stripping implicit web_search: {}",
            String::from_utf8_lossy(resp.body())
        );
        assert!(
            market_calls.lock().unwrap().is_empty(),
            "implicit search skipped local priority"
        );
        {
            let calls = seen_chat.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0]["tools"].as_array().unwrap().len(), 1);
            assert_eq!(calls[0]["tools"][0]["function"]["name"], "shell");
        }

        let mut forced = req_body;
        forced["tool_choice"] = serde_json::json!({"type": "web_search"});
        let response = warp::test::request()
            .method("POST")
            .path("/v1/responses")
            .header("authorization", "Bearer test-owner-key")
            .header("originator", "Codex Desktop")
            .header("user-agent", "Codex Desktop/0.177.1")
            .json(&forced)
            .reply(&proxy)
            .await;
        assert_eq!(response.status(), 200);
        assert_eq!(*market_calls.lock().unwrap(), vec![forced["tool_choice"].clone()]);
        assert_eq!(seen_chat.lock().unwrap().len(), 1);

        // No search tool is removed in this case. Compressed input must still
        // reach the exact local model rather than falling through to the market.
        use std::io::Write;
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gzip.write_all(br#"{"model":"gpt-6.2-astra","input":"hi"}"#).unwrap();
        let compressed = warp::test::request()
            .method("POST")
            .path("/v1/responses")
            .header("authorization", "Bearer test-owner-key")
            .header("content-type", "application/json")
            .header("content-encoding", "gzip")
            .header("originator", "Codex Desktop")
            .header("user-agent", "Codex Desktop/0.177.1")
            .body(gzip.finish().unwrap())
            .reply(&proxy)
            .await;
        assert_eq!(compressed.status(), 200);
        let calls = seen_chat.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|call| call["model"] == "gpt-6.2-astra"));

        task.abort();
    }
