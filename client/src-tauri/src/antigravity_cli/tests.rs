use super::*;
use crate::{supplier, surface_wire::SurfaceEnvelope};
use tokio::sync::mpsc;

#[derive(Clone)]
pub(super) struct MockCli {
    pub(super) node: PathBuf,
    pub(super) trace: PathBuf,
}

// The cross-language suite runs in its own test process. Its production
// supplier spawns independent Tokio tasks that cannot inherit TEST_CLI.
static PLATFORM_CLI: std::sync::OnceLock<MockCli> = std::sync::OnceLock::new();

pub(super) fn mock_cli() -> Option<MockCli> {
    TEST_CLI
        .try_with(Clone::clone)
        .ok()
        .or_else(|| PLATFORM_CLI.get().cloned())
}

pub(crate) fn platform_fixture_channel(home: &Path) -> ChannelConfig {
    PLATFORM_CLI
        .set(MockCli::new(home))
        .ok()
        .expect("isolated platform fixture");
    channel(home)
}

impl MockCli {
    pub(super) const WARM_SLOTS: usize = 8;

    fn new(home: &Path) -> Self {
        let name = if cfg!(windows) { "node.exe" } else { "node" };
        let node = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .filter(|p| p.is_absolute())
            .map(|p| p.join(name))
            .find(|p| p.is_file())
            .expect("Node.js is required for the desktop protocol fixture");
        Self {
            node,
            trace: home.join("fixture-methods"),
        }
    }
}

fn channel(home: &Path) -> ChannelConfig {
    crate::detection::prepare_subscription_token_and_import_in_dir(
        "antigravity",
        json!({"type":"antigravity","email":"fixture@example.test","access_token":"fixture-first",
            "refresh_token":"fixture-renew","expired":"2040-01-01T00:00:00Z"}),
        home,
    )
    .unwrap()
}

#[tokio::test]
async fn antigravity_agy_login_discovery_rotation_and_quota_use_one_channel() {
    crate::tool_config::with_temp_home_async(|home| async move {
        TEST_CLI
            .scope(MockCli::new(&home), async {
                assert_eq!(setup::check_antigravity_cli().await.unwrap(), "1.5.19");
                let trace = home.join("fixture-methods");
                assert_eq!(
                    std::fs::read_to_string(&trace)
                        .unwrap()
                        .lines()
                        .collect::<Vec<_>>(),
                    ["version", "acp-help"]
                );
                std::fs::write(trace.with_extension("stdout-help"), "").unwrap();
                assert_eq!(setup::check_antigravity_cli().await.unwrap(), "1.5.19");
                std::fs::remove_file(trace.with_extension("stdout-help")).unwrap();
                std::fs::write(trace.with_extension("no-login"), "").unwrap();
                assert!(
                    setup::check_antigravity_cli()
                        .await
                        .unwrap_err()
                        .contains("agy acp --help")
                );
                std::fs::remove_file(trace.with_extension("no-login")).unwrap();
                assert!(
                    setup::supported_version("1.5.18")
                        .unwrap_err()
                        .to_string()
                        .contains("1.5.19")
                );
                let login = login::start(false).await.unwrap();
                assert!(!login.auto_callback);
                assert!(
                    login::finish(&login.state, "https://example.test/invalid")
                        .await
                        .is_err()
                );
                let account = login::finish(&login.state, "offline-code").await.unwrap();
                assert!(account.subscription.antigravity_agy && !account.v2.use_system_proxy);
                assert_eq!(account.subscription.account_label, "fixture@example.test");
                assert!(login::finish(&login.state, "offline-code").await.is_err());
                let fresh_login = login::start(false).await.unwrap();
                let rejected = login::finish(&fresh_login.state, "fixture-rejected-code")
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(rejected.contains("agy") && !rejected.contains("fixture-rejected-code"));
                let catalog = catalog(&account).await.unwrap();
                assert!(
                    catalog.contains_key("gemini-4-hydrogen")
                        && catalog.contains_key("fixture-legacy")
                );
                let saved = crate::detection::read_subscription_credential(
                    &crate::detection::subscription_credential_path(&account).unwrap(),
                )
                .unwrap();
                assert!(saved["access_token"] == "fixture-rotated");
                let windows = quota_windows(&account, &Value::Object(catalog))
                    .await
                    .unwrap();
                assert_eq!(windows[0].model.as_deref(), Some("fixture-model"));
                assert_eq!(windows[0].remaining_ratio, 0.4);
                assert!(
                    windows[0].reset_at_unix > 0
                        && supplier::quota_window_limits_supply(&windows[0])
                );
                assert!(!supplier::quota_window_limits_supply(&windows[1]));
                let trace = std::fs::read_to_string(home.join("fixture-methods")).unwrap();
                assert!(!trace.contains("session/prompt"));
            })
            .await;
    })
    .await;
}

#[tokio::test]
async fn antigravity_agy_manual_auth_check_reopens_only_after_official_usage_succeeds() {
    crate::tool_config::with_temp_home_async(|home| async move {
        let cli = MockCli::new(&home);
        let trace = cli.trace.clone();
        TEST_CLI
            .scope(cli, async {
                let account = channel(&home);
                let supplier = crate::supplier_from_channel(&account);
                let mut config = crate::default_config();
                config.channels = vec![account.clone()];
                let state = crate::runtime::create_runtime_state(home.join("client.json"), config);
                let mut blocked = supplier::default_subscription_safety_state(&supplier);
                blocked.state = "auth_error".into();
                blocked.last_error_kind = "auth_error".into();
                supplier::save_subscription_safety_state(blocked).unwrap();
                let run = || {
                    supplier::health_recovery::check_channel(&state, &account, async {
                        let current =
                            supplier::subscription_safety_state_for_channel(&supplier).unwrap();
                        supplier::subscription_safety_validate_state(&current)
                            .map_err(|_| "auth gate still closed".to_owned())
                    })
                };
                let unavailable = trace.with_extension("usage-unavailable");
                std::fs::write(&unavailable, "").unwrap();
                assert!(run().await.is_err());
                assert_eq!(
                    supplier::subscription_safety_state_for_channel(&supplier)
                        .unwrap()
                        .state,
                    "auth_error"
                );
                std::fs::remove_file(unavailable).unwrap();
                run().await.unwrap();
                assert_eq!(
                    std::fs::read_to_string(trace)
                        .unwrap()
                        .lines()
                        .collect::<Vec<_>>(),
                    ["usage", "usage"]
                );
            })
            .await;
    })
    .await;
}

#[tokio::test]
async fn antigravity_agy_group_checks_report_dispatched_prompts_and_the_final_result() {
    use crate::upstream_transport::with_probe_budget;

    crate::tool_config::with_temp_home_async(|home| async move {
        let cli = MockCli::new(&home);
        let trace = cli.trace.clone();
        TEST_CLI
            .scope(cli, async {
                let mut account = channel(&home);
                account.models = vec!["fixture-model".into()];
                let mut prompts = 0;
                for (budget, next_error, status, attempts) in [
                    (2, None, "available", 1),
                    (2, Some("permission_denied"), "available", 2),
                    (2, Some("resource_exhausted"), "inconclusive", 1),
                    (0, None, "deferred", 0),
                ] {
                    if let Some(message) = next_error {
                        std::fs::write(trace.with_extension("next-error"), message).unwrap();
                    }
                    let (report, used) =
                        with_probe_budget(budget, supplier::availability::check(&account)).await;
                    let [group] = report.groups.as_slice() else {
                        panic!("expected one group")
                    };
                    assert_eq!(group.representative, "fixture-model");
                    assert_eq!(group.status, status, "{}", group.message);
                    assert_eq!(
                        (group.attempts, report.attempts, used),
                        (attempts, attempts, attempts)
                    );
                    let methods = std::fs::read_to_string(&trace).unwrap();
                    prompts += attempts;
                    assert_eq!(
                        methods
                            .lines()
                            .filter(|method| *method == "session/prompt")
                            .count(),
                        prompts
                    );
                    if status == "available" {
                        assert_eq!(report.test.unwrap().http_status, 200);
                        assert!(
                            group.message.is_empty()
                                && group.cause.is_empty()
                                && group.rule_id.is_empty()
                        );
                        let saved = supplier::availability::groups_for_channel(&account);
                        assert_eq!(saved[0].attempts, attempts);
                    } else {
                        assert!(report.test.is_none());
                        if budget == 0 {
                            assert!(
                                group.message.contains("probe attempt budget"),
                                "{}",
                                group.message
                            );
                        } else {
                            assert!(group.message.contains("429"), "{}", group.message);
                        }
                    }
                }
                let mut missing = MockCli::new(&home);
                missing.node = home.join("missing-agy");
                let report = TEST_CLI
                    .scope(missing, supplier::availability::check(&account))
                    .await;
                let group = &report.groups[0];
                assert_eq!((group.status.as_str(), group.attempts), ("deferred", 0));
                assert!(group.message.contains("agy --version"), "{}", group.message);
                assert!(!group.message.contains("HTTP 502"));
            })
            .await;
    })
    .await;
}

#[tokio::test]
async fn antigravity_agy_buffered_and_streamed_turns_use_the_selected_model_and_stop_once() {
    crate::tool_config::with_temp_home_async(|home| async move {
        let cli = MockCli::new(&home);
        let turns = async {
            let account = channel(&home);
            let config = crate::supplier_from_channel(&account);
            let client = reqwest::Client::new();
            let body = json!({"model":"fixture-model","reasoning_effort":"high","messages":[
                {"role":"system","content":"caller-only fixture system"},
                {"role":"developer","content":"caller-only fixture developer"},
                {"role":"user","content":"hello"}
            ]}).to_string();
            let send = |body: String| {
                let config = &config; let client = &client;
                async move {supplier::forward_subscription_supplier_request(client,config,"/v1/chat/completions",&body,false,None).await}
            };
            let payload = send(body.clone()).await;
            let omitted = |payload: &serde_json::Map<String, Value>| {
                let faults = payload.get("_const_improvement_faults");
                assert!(!faults.is_some_and(|items| items.to_string().contains("caller-only fixture")));
                faults.and_then(Value::as_array).is_some_and(|items| items.iter()
                    .any(|item| item["code"] == "agy_system_instruction_omitted" && item["field_path"] == "systemInstruction"))
            };
            assert!(omitted(&payload));
            let wire = SurfaceEnvelope::from_payload(&payload).unwrap();
            assert_eq!(wire.status,Some(200),"{}",wire.body.utf8().unwrap());
            let response:Value=serde_json::from_str(wire.body.utf8().unwrap()).unwrap();
            assert_eq!(response["choices"][0]["message"]["content"],"hello world");
            assert_eq!(response["usage"]["prompt_tokens"],23);
            assert_eq!(payload["upstream_usage"]["cache_read_tokens"],3);
            assert_eq!(payload["upstream_model"],"fixture-model");
            let missing = send(body.replace("fixture-model","unlisted-model")).await;
            let conflict = send(body.replace("fixture-model","fixture-other-low")).await;
            for rejected in [missing, conflict] {
                assert_eq!(SurfaceEnvelope::from_payload(&rejected).unwrap().status, Some(422));
                assert_eq!(rejected["error_kind"], "capability_mismatch");
                assert_eq!(rejected["safe_to_retry_other_channel"], true);
                assert_eq!(rejected["_const_execution"]["upstream_attempted"], false);
            }
            let native_prompt = json!({"contents":[{"role":"user","parts":[{"text":"hello"}]}]});
            for (field, value, expected) in [
                ("tools", json!([{"googleSearch":{}}]), 422),
                ("generationConfig", json!({"candidateCount":2}), 422),
                ("safetySettings", json!([{"category":"HARM_CATEGORY_HARASSMENT","threshold":"BLOCK_LOW_AND_ABOVE"}]), 422),
                ("contents", json!([{"parts":[{"inlineData":{"mimeType":"application/pdf","data":"YQ=="}}]}]), 422),
                ("contents", json!([{"parts":[{"inlineData":{"mimeType":"image/png"}}]}]), 400),
            ] {
                let mut input = native_prompt.clone();
                input[field] = value;
                let rejected = supplier::forward_subscription_supplier_request(&client, &config,
                    "/v1beta/models/fixture-model:generateContent", &input.to_string(), false, None).await;
                assert_eq!(SurfaceEnvelope::from_payload(&rejected).unwrap().status, Some(expected), "{field}");
                assert_eq!(rejected["safe_to_retry_other_channel"] == true, expected == 422);
            }
            let native = json!({"system_instruction":{"parts":[{"text":"caller-only fixture Gemini"}]},
                "generationConfig":{"thinkingConfig":{"thinkingLevel":"HIGH","includeThoughts":false}},
                "contents":[{"role":"user","parts":[{"text":"verify-depth=fixture-model:high"}]}]});
            let gemini = supplier::forward_subscription_supplier_request(
                &client,&config,"/v1beta/models/fixture-model:generateContent?alt=json",
                &native.to_string(),false,None).await;
            let wire = SurfaceEnvelope::from_payload(&gemini).unwrap();
            assert!(omitted(&gemini));
            assert_eq!(wire.status, Some(200));
            let native_output: Value = serde_json::from_str(wire.body.utf8().unwrap()).unwrap();
            assert_eq!(native_output["candidates"][0]["finishReason"], "STOP");
            assert_eq!(native_output["candidates"][0]["content"]["parts"], json!([{"text":"hello world"}]));
            assert_eq!(native_output["usageMetadata"]["thoughtsTokenCount"], 2);

            // Codex replays saved output after switching providers. Native
            // Astra rejects even one plaintext part in reasoning.content.
            let assert_replayable = |item: &Value| {
                assert_eq!(item["summary"][0]["type"], "summary_text");
                assert!(item.get("content").is_none());
            };
            let request = json!({"model":"fixture-model","input":"hello","reasoning":{"summary":"auto"}});
            let buffered = supplier::forward_subscription_supplier_request(
                &client, &config, "/v1/responses", &request.to_string(), false, None).await;
            let wire = SurfaceEnvelope::from_payload(&buffered).unwrap();
            let body: Value = serde_json::from_str(wire.body.utf8().unwrap()).unwrap();
            assert_replayable(body["output"].as_array().unwrap().iter()
                .find(|item| item["type"] == "reasoning").unwrap());

            for (input,terminal,expected) in [
                (json!({"model":"fixture-model","instructions":"caller-only fixture Responses","input":"hello",
                    "reasoning":{"summary":"auto"},"stream":true}),"stream_end","response.completed"),
                (json!({"model":"fixture-model","input":"interrupt","stream":true}),"error","partial"),
                (json!({"model":"fixture-model","input":"fixture-required-tool weather","stream":true,"tool_choice":"required","tools":[{"type":"function",
                    "name":"weather","parameters":{"type":"object","properties":{"city":{"type":"string"}}}}]}),"stream_end","York"),
            ] {
                let (sender,mut rx) = mpsc::channel(64);
                let answer = supplier::forward_antigravity_subscription_stream_request(&client,&config,"offline",
                    "/v1/responses",&input.to_string(),&sender,None).await.unwrap();
                if let Some(payload) = answer {
                    let code = payload.get("error_kind").and_then(Value::as_str).unwrap_or("unspecified");
                    let status = SurfaceEnvelope::from_payload(&payload).unwrap().status;
                    panic!("expected streamed {expected}, received buffered status {status:?} ({code})");
                }
                drop(sender);
                let mut chunks = String::new();
                let mut kinds = Vec::new();
                while let Some(msg) = rx.recv().await {
                    if msg.kind == "stream_chunk" {
                        chunks.push_str(SurfaceEnvelope::from_payload(&msg.payload).unwrap().body.utf8().unwrap());
                    }
                    if msg.kind == "stream_start" {
                        assert_eq!(omitted(&msg.payload), input["instructions"].is_string());
                    }
                    kinds.push(msg.kind);
                }
                assert_eq!(kinds.first().unwrap(),"stream_start");
                assert_eq!(kinds.last().unwrap(),terminal);
                assert!(chunks.contains(expected));
                if input["input"] == "hello" {
                    assert!(chunks.contains("event: response.reasoning_summary_part.added"));
                    assert!(chunks.contains("event: response.reasoning_summary_text.delta"));
                    assert!(chunks.contains("analysis"));
                    assert!(chunks.contains("event: response.reasoning_summary_text.done"));
                    assert!(chunks.contains("event: response.reasoning_summary_part.done"));
                    let events: Vec<Value> = chunks.lines()
                        .filter_map(|line| line.strip_prefix("data: "))
                        .filter_map(|data| serde_json::from_str(data).ok()).collect();
                    let done = events.iter().find(|event| event["type"] == "response.output_item.done"
                        && event["item"]["type"] == "reasoning").unwrap();
                    assert_replayable(&done["item"]);
                    let completed = events.iter().find(|event| event["type"] == "response.completed").unwrap();
                    assert!(completed["response"]["output"].as_array().unwrap().contains(&done["item"]));
                }
                if terminal=="error" { assert!(!kinds.iter().any(|k|k=="stream_end")); }
            }
            let tools = json!([{"name":"weather","input_schema":{"type":"object","properties":{"city":{"type":"string"}}}}]);
            let mut conversation = json!({"model":"fixture-model","max_tokens":500,"system":"caller-only fixture Anthropic","tools":tools,
                "output_config":{"format":{"type":"json_schema","schema":{"type":"object","required":["title"]}}},
                "messages":[{"role":"user","content":"weather"}]});
            let call = supplier::forward_subscription_supplier_request(&client,&config,"/v1/messages",&conversation.to_string(),false,None).await;
            assert!(omitted(&call));
            let wire = SurfaceEnvelope::from_payload(&call).unwrap();
            let decoded:Value = serde_json::from_str(wire.body.utf8().unwrap()).unwrap();
            assert_eq!(wire.status,Some(200),"{}",decoded["error"]["type"]);
            assert_eq!(decoded["stop_reason"],"tool_use");
            let tool = decoded["content"].as_array().unwrap().iter().find(|b|b["type"]=="tool_use").unwrap();
            assert_eq!(tool["input"]["city"],"York");
            conversation["messages"].as_array_mut().unwrap().extend([
                json!({"role":"assistant","content":decoded["content"]}),
                json!({"role":"user","content":[{"type":"tool_result","tool_use_id":tool["id"],"content":"client-result-fixture"}]})
            ]);
            let reply = supplier::forward_subscription_supplier_request(&client,&config,"/anthropic/v1/messages?beta=true",&conversation.to_string(),false,None).await;
            let wire = SurfaceEnvelope::from_payload(&reply).unwrap();
            assert_eq!(wire.status,Some(200));
            let decoded: Value = serde_json::from_str(wire.body.utf8().unwrap()).unwrap();
            assert_eq!(decoded["content"].as_array().unwrap().len(), 1);
            assert_eq!(decoded["content"][0]["text"], r#"{"title":"ACP"}"#);
            let trace = std::fs::read_to_string(home.join("fixture-methods")).unwrap();
            // One Chat, one Gemini, four Responses (one buffered, three
            // streamed), and two Messages turns. No extra retry or dispatch.
            assert_eq!(trace.lines().filter(|s|*s=="session/prompt").count(),8);
        };
        TEST_CLI.scope(cli, turns).await;
    }).await;
}

#[tokio::test]
async fn antigravity_agy_honors_disabled_thought_output_with_the_selected_models_menu() {
    crate::tool_config::with_temp_home_async(|home| async move {
        TEST_CLI
            .scope(MockCli::new(&home), check_disabled_thought_output(&home))
            .await;
    })
    .await;
}

async fn check_disabled_thought_output(home: &Path) {
    let client = reqwest::Client::new();
    let config = crate::supplier_from_channel(&channel(home));
    for (requested, effort, model, expected_level, approximation) in [
        (
            "gemini-4-hydrogen",
            "high",
            "gemini-4-hydrogen",
            "high",
            false,
        ),
        (
            "gemini-4-hydrogen",
            "none",
            "gemini-4-hydrogen",
            "low",
            true,
        ),
        ("fixture-model", "none", "fixture-model", "off", false),
        (
            "fixture-other-low",
            "none",
            "fixture-other-low",
            "low",
            true,
        ),
        ("fixture-legacy", "none", "fixture-legacy", "auto", true),
        ("fixture-model(high)", "none", "fixture-model", "high", true),
    ] {
        let body = json!({"model":requested,"reasoning_effort":effort,"messages":[{
            "role":"user","content":format!("verify-depth={model}:{expected_level}")}]});
        let payload = supplier::forward_subscription_supplier_request(
            &client,
            &config,
            "/v1/chat/completions",
            &body.to_string(),
            false,
            None,
        )
        .await;
        let wire = SurfaceEnvelope::from_payload(&payload).unwrap();
        assert_eq!(wire.status, Some(200), "{requested}");
        let response: Value = serde_json::from_str(wire.body.utf8().unwrap()).unwrap();
        let message = &response["choices"][0]["message"];
        assert_eq!(message["content"], "hello world");
        assert_eq!(
            message["reasoning_content"].as_str(),
            (effort == "high").then_some("analysis")
        );
        assert_eq!(
            response["usage"]["completion_tokens_details"]["reasoning_tokens"],
            2
        );
        assert_eq!(payload["upstream_model"], model);
        let issues = payload
            .get("_const_improvement_faults")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|f| f["code"] == "reasoning_disable_approximated")
            .count();
        assert_eq!(issues, usize::from(approximation));
    }
    // WorkBuddy reads Chat SSE. Contents, finish and usage still have to be
    // delivered when the CLI sends a thought chunk before the actual answer.
    let body = json!({"model":"gemini-4-hydrogen","reasoning_effort":"none","stream":true,
        "stream_options":{"include_usage":true},"messages":[{"role":"user","content":"verify-depth=gemini-4-hydrogen:low"}]});
    let (sender, mut rx) = mpsc::channel(64);
    let result = supplier::forward_antigravity_subscription_stream_request(
        &client,
        &config,
        "workbuddy",
        "/v1/chat/completions",
        &body.to_string(),
        &sender,
        None,
    )
    .await
    .unwrap();
    assert!(result.is_none());
    drop(sender);
    let mut visible = String::new();
    let mut wire_done = false;
    let mut ended = false;
    while let Some(message) = rx.recv().await {
        match message.kind.as_str() {
            "stream_chunk" => {
                let wire = SurfaceEnvelope::from_payload(&message.payload).unwrap();
                for payload in wire
                    .body
                    .utf8()
                    .unwrap()
                    .lines()
                    .filter_map(|l| l.strip_prefix("data: "))
                {
                    if payload == "[DONE]" {
                        wire_done = true;
                        continue;
                    }
                    let event: Value = serde_json::from_str(payload).unwrap();
                    for choice in event["choices"].as_array().into_iter().flatten() {
                        let delta = &choice["delta"];
                        assert!(delta.get("reasoning_content").is_none());
                        if let Some(text) = delta["content"].as_str() {
                            visible.push_str(text);
                        }
                    }
                }
            }
            "stream_end" => {
                ended = true;
                assert!(
                    message.payload["upstream_usage"]["usage_meters"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|m| m["meter_kind"] == "reasoning_tokens" && m["quantity"] == 2)
                );
            }
            "stream_start" => {}
            other => panic!("unexpected supplier message {other}"),
        }
    }
    assert!(ended && wire_done);
    assert_eq!(visible, "hello world");
    let trace = std::fs::read_to_string(home.join("fixture-methods")).unwrap();
    assert_eq!(
        trace
            .lines()
            .filter(|line| *line == "session/prompt")
            .count(),
        7
    );
}

#[tokio::test]
async fn antigravity_agy_validates_structured_messages_before_stream_completion() {
    crate::tool_config::with_temp_home_async(|home| async move {
        TEST_CLI
            .scope(MockCli::new(&home), check_structured_replies(&home))
            .await;
    })
    .await;
}

async fn check_structured_replies(home: &Path) {
    let config = crate::supplier_from_channel(&channel(home));
    let client = reqwest::Client::new();
    let schema = json!({
        "type": "object", "additionalProperties": false, "required": ["title"],
        "$defs": {"title": {"type": "string", "minLength": 2}},
        "properties": {"title": {"$ref": "#/$defs/title"}}
    });
    for (case, display, succeeds) in [
        ("fixture-title", "summarized", true),
        ("fixture-title", "omitted", true),
        ("fixture-title fixture-wrong-type", "summarized", false),
    ] {
        let input = json!({"model":"fixture-model", "stream":true, "max_tokens":128,
                    "thinking":{"type":"adaptive","display":display},
                    "output_config":{"effort":"high","format":{"type":"json_schema","schema":schema}},
                    "messages":[{"role":"user","content":format!("{case} verify-depth=fixture-model:high")}]});
        let (sender, mut rx) = mpsc::channel(64);
        let result = supplier::forward_antigravity_subscription_stream_request(
            &client,
            &config,
            "structured",
            "/anthropic/v1/messages?beta=true",
            &input.to_string(),
            &sender,
            None,
        )
        .await
        .unwrap();
        assert!(result.is_none());
        drop(sender);
        let mut message_stopped = false;
        let mut saw_summary = false;
        let mut answer = String::new();
        let mut kinds = Vec::new();
        while let Some(msg) = rx.recv().await {
            if msg.kind == "stream_chunk" {
                let wire = SurfaceEnvelope::from_payload(&msg.payload).unwrap();
                for data in wire
                    .body
                    .utf8()
                    .unwrap()
                    .lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                {
                    let event: Value = serde_json::from_str(data).unwrap();
                    if event["delta"]["type"] == "thinking_delta" {
                        assert!(answer.is_empty());
                        saw_summary = true;
                    }
                    if event["delta"]["type"] == "text_delta" {
                        answer.push_str(event["delta"]["text"].as_str().unwrap());
                    }
                    message_stopped |= event["type"] == "message_stop";
                }
            } else if msg.kind == "error" {
                assert_eq!(msg.payload["safe_to_retry_other_channel"], false);
                assert_eq!(msg.payload["upstream_usage"]["cache_read_tokens"], 3);
                let wire = SurfaceEnvelope::from_payload(&msg.payload).unwrap();
                assert!(
                    wire.body
                        .utf8()
                        .unwrap()
                        .contains("invalid_structured_output")
                );
            }
            kinds.push(msg.kind);
        }
        assert_eq!(
            kinds.last().map(String::as_str),
            Some(if succeeds { "stream_end" } else { "error" })
        );
        assert_eq!(message_stopped, succeeds);
        assert_eq!(saw_summary, display == "summarized");
        if succeeds {
            assert_eq!(answer, r#"{"title":"ACP"}"#);
        }
    }
    for (case, status, finish) in [
        ("fixture-object", 200, "stop"),
        ("fixture-malformed", 502, ""),
        ("fixture-truncated", 200, "length"),
        ("fixture-refusal", 200, "content_filter"),
    ] {
        let input = json!({"model":"fixture-model", "response_format":{"type":"json_object"},
                    "messages":[{"role":"user","content":case}]});
        let reply = supplier::forward_subscription_supplier_request(
            &client,
            &config,
            "/v1/chat/completions",
            &input.to_string(),
            false,
            None,
        )
        .await;
        let wire = SurfaceEnvelope::from_payload(&reply).unwrap();
        assert_eq!(wire.status, Some(status));
        let body: Value = serde_json::from_str(wire.body.utf8().unwrap()).unwrap();
        if status == 200 {
            assert_eq!(body["choices"][0]["finish_reason"], finish);
            if finish == "stop" {
                assert_eq!(
                    body["choices"][0]["message"]["content"],
                    r#"{"title":"ACP"}"#
                );
            }
        } else {
            assert_eq!(reply["safe_to_retry_other_channel"], false);
            assert!(
                wire.body
                    .utf8()
                    .unwrap()
                    .contains("invalid_structured_output")
            );
            assert!(!wire.body.utf8().unwrap().contains("not JSON"));
        }
    }
    let trace = std::fs::read_to_string(home.join("fixture-methods")).unwrap();
    assert_eq!(
        trace
            .lines()
            .filter(|line| *line == "session/prompt")
            .count(),
        7
    );
}

#[test]
fn antigravity_agy_preserves_quoted_notices_and_arbitrary_chunk_boundaries() {
    use message_text::MessageText;
    let warning =
        "⚠ RESOURCE_EXHAUSTED (code 429): Resource has been exhausted (e.g. check quota).";
    let framed = format!("\r\n{warning}\r\n");
    for at in framed.char_indices().map(|(i, _)| i).chain([framed.len()]) {
        let mut text = MessageText::default();
        assert!(text.push(&framed[..at]).is_empty());
        assert!(text.push(&framed[at..]).is_empty());
        assert_eq!(text.finish(true).unwrap_err().status, 429);
    }
    for answer in [
        format!("The message was {warning}"),
        format!("First line\n{warning}\nHere is what it means."),
        json!({"notice": warning}).to_string(),
        "⚠ RESO".into(),
        "\r\n".into(),
    ] {
        let mut text = MessageText::default();
        let mut actual = String::new();
        for c in answer.chars() {
            actual.push_str(&text.push(&c.to_string()));
        }
        actual.push_str(&text.finish(true).unwrap());
        assert_eq!(actual, answer);
    }
    let mut text = MessageText::default();
    assert_eq!(text.push("ordinary token"), "ordinary token");
    assert!(text.push(&framed).is_empty());
    assert_eq!(text.finish(false).unwrap(), framed);
}

#[tokio::test]
async fn antigravity_agy_delivers_terminal_429_as_an_upstream_error() {
    crate::tool_config::with_temp_home_async(|home| async move {
        TEST_CLI
            .scope(MockCli::new(&home), check_terminal_429(&home))
            .await;
    })
    .await;
}

async fn check_terminal_429(home: &Path) {
    let config = crate::supplier_from_channel(&channel(home));
    let client = reqwest::Client::new();
    let body = json!({"model":"fixture-model","messages":[{"role":"user","content":"fixture-terminal-429"}]});
    let buffered = supplier::forward_subscription_supplier_request(
        &client,
        &config,
        "/v1/chat/completions",
        &body.to_string(),
        false,
        None,
    )
    .await;
    let check_error = |payload: &serde_json::Map<String, Value>, partial: bool| {
        let wire = SurfaceEnvelope::from_payload(payload).unwrap();
        assert_eq!(wire.status, Some(429));
        let body: Value = serde_json::from_str(wire.body.utf8().unwrap()).unwrap();
        assert_eq!(body["error"]["type"], "rate_limited");
        assert_eq!(payload["error_kind"], "rate_limited");
        assert_eq!(payload["upstream_usage"]["input_tokens"], 9);
        assert_eq!(payload["safe_to_retry_other_channel"], false);
        assert_eq!(payload["safe_to_retry_same_channel"], false);
        let evidence = &payload["_const_execution"];
        assert_eq!(evidence["error_code"], "rate_limited");
        assert_eq!(evidence["fault_domain_hint"], "upstream_provider");
        assert_eq!(evidence["usable_output_produced"], partial);
    };
    check_error(&buffered, false);
    for partial in [false, true] {
        let mut input = body.clone();
        input["max_tokens"] = 64.into();
        input["stream"] = true.into();
        input["output_config"] =
            json!({"format":{"type":"json_schema","schema":{"type":"object"}}});
        if partial {
            input["messages"][0]["content"] = "fixture-terminal-429 fixture-after-output".into();
        }
        let (sender, mut rx) = mpsc::channel(32);
        let result = supplier::forward_antigravity_subscription_stream_request(
            &client,
            &config,
            "limited",
            "/anthropic/v1/messages",
            &input.to_string(),
            &sender,
            None,
        )
        .await
        .unwrap();
        drop(sender);
        if partial {
            assert!(result.is_none());
            let mut answer = String::new();
            let mut error_events = 0;
            let mut terminal_errors = 0;
            while let Some(msg) = rx.recv().await {
                match msg.kind.as_str() {
                    "stream_start" => {}
                    "stream_chunk" => {
                        let wire = SurfaceEnvelope::from_payload(&msg.payload).unwrap();
                        for line in wire
                            .body
                            .utf8()
                            .unwrap()
                            .lines()
                            .filter_map(|l| l.strip_prefix("data: "))
                        {
                            let event: Value = serde_json::from_str(line).unwrap();
                            assert_ne!(event["type"], "message_stop");
                            if event["type"] == "error" {
                                error_events += 1;
                            }
                            if let Some(delta) = event["delta"]["text"].as_str() {
                                answer.push_str(delta);
                            }
                        }
                    }
                    "error" => {
                        check_error(&msg.payload, true);
                        terminal_errors += 1;
                    }
                    unexpected => panic!("unexpected supplier message {unexpected}"),
                }
            }
            assert_eq!(answer.trim_end(), "partial answer");
            assert_eq!((error_events, terminal_errors), (1, 1));
        } else {
            check_error(&result.unwrap(), false);
            assert!(rx.recv().await.is_none());
        }
    }
    let trace = std::fs::read_to_string(home.join("fixture-methods")).unwrap();
    assert_eq!(
        trace
            .lines()
            .filter(|line| *line == "session/prompt")
            .count(),
        3
    );
}

#[test]
fn antigravity_agy_schema_checks_use_the_requested_dialect_and_prompt_budget() {
    let parse = |config: Value, inbound: &str| {
        prompt::Prompt::from_gemini(
            &json!({
                "contents":[{"parts":[{"text":"structured"}]}], "generation_config":config
            }),
            inbound,
            false,
        )
    };
    for (config, inbound, answer, valid) in [
        (
            json!({"response_mime_type":"application/json"}),
            "openai_chat",
            "[]",
            false,
        ),
        (
            json!({"response_mime_type":"application/json"}),
            "gemini_native",
            "[]",
            true,
        ),
        (
            json!({"response_schema":{"type":"ARRAY","minItems":"1","items":{"type":"STRING","nullable":true}}}),
            "gemini_native",
            "[null]",
            true,
        ),
        (
            json!({"response_schema":{"type":"ARRAY","minItems":"1"}}),
            "gemini_native",
            "[]",
            false,
        ),
        (
            json!({"response_json_schema":{"type":"string","nullable":true}}),
            "gemini_native",
            "null",
            false,
        ),
        (
            json!({"response_json_schema":{"type":"array","items":{"type":"boolean"}}}),
            "gemini_native",
            "[false]",
            true,
        ),
    ] {
        let mut output = parse(config, inbound).unwrap().structured_output.unwrap();
        output
            .observe(&[json!({"text":"thinking", "thought":true})], false)
            .unwrap();
        assert_eq!(
            output.observe(&[json!({"text":answer})], true).is_ok(),
            valid
        );
    }
    for schema in [
        json!({"$ref":"https://example.invalid/schema.json"}),
        json!({"$ref":"file:///unavailable/schema.json"}),
        json!({"type":"not-a-json-type"}),
        json!({"description":"x".repeat(128 * 1024)}),
    ] {
        assert!(parse(json!({"responseJsonSchema":schema}), "gemini_native").is_err());
    }
}

#[test]
fn antigravity_agy_preserves_reported_usage_shapes_and_restricts_tool_permissions() {
    for (input, total) in [(30, 40), (21, 40)] {
        let measured = prompt::gemini_usage(&json!({"inputTokens":input,"cachedReadTokens":7,
            "cachedWriteTokens":2,"thoughtTokens":8,"outputTokens":10,"totalTokens":total}));
        assert_eq!(measured["promptTokenCount"], 30);
        assert_eq!(measured["candidatesTokenCount"], 2);
    }
    assert_eq!(prompt::gemini_usage(&Value::Null), json!({}));
    let mut partial = history::TurnUsage::default();
    partial.record(&json!({"usage":{"inputTokens":10,"outputTokens":0}}));
    partial.record(&json!({"usage":{"inputTokens":5,"cachedReadTokens":3,"cachedWriteTokens":1,"outputTokens":1,"totalTokens":10}}));
    assert_eq!(partial.metadata["promptTokenCount"], 19);
    assert!(partial.metadata["cachedContentTokenCount"].is_null());
    assert!(partial.cache_write.is_none());
    let options = json!([{"kind":"allow_once","optionId":"yes"}]);
    for (call, expected) in [
        (
            json!({"name":"run_command","title":"mcp_consttools_weather"}),
            "cancelled",
        ),
        (
            json!({"toolName":"read_file","title":"mcp_consttools_weather"}),
            "cancelled",
        ),
        (
            json!({"name":"mcp_consttools_weather","title":"Get weather"}),
            "selected",
        ),
        (json!({"title":"mcp(consttools/weather)"}), "selected"),
    ] {
        assert_eq!(
            tools::permission(
                &json!({"sessionId":"s","toolCall":call,"options":options}),
                "s",
                &["weather".into()]
            )["outcome"]["outcome"],
            expected
        );
    }
    for title in [
        "run mcp(consttools/weather)",
        "mcp(consttools/unknown)",
        "read_file",
    ] {
        assert_eq!(
            tools::permission(
                &json!({"sessionId":"s","toolCall":{"title":title},"options":options}),
                "s",
                &["weather".into()]
            )["outcome"]["outcome"],
            "cancelled"
        );
    }
}

#[cfg(windows)]
#[test]
fn antigravity_agy_cleanup_retries_until_the_token_handle_is_released() {
    use std::os::windows::fs::OpenOptionsExt;
    let home = Home::new().unwrap();
    let token = home.token_file();
    let root = home.home.parent().unwrap().to_owned();
    std::fs::write(&token, b"fixture").unwrap();
    let locked_file = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&token)
        .unwrap();
    drop(home);
    drop(locked_file);
    let until = std::time::Instant::now() + Duration::from_secs(5);
    while root.exists() && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!root.exists());
}

#[test]
fn antigravity_agy_frames_preserve_text_images_tool_results_and_the_final_schema() {
    let result = format!(
        r#"{{"functionResponse":{{"result":"{}"}}}}"#,
        "文🙂".repeat(52_000)
    );
    let image = json!({"type":"image","mimeType":"image/png","data":"fixture"});
    let schema = json!({"type":"text","text":"s".repeat(127 * 1024)});
    let blocks = vec![
        json!({"type":"text","text":"User:\n"}),
        image.clone(),
        json!({"type":"text","text":result}),
        schema.clone(),
    ];
    let plan = history::Submission::plan(blocks, true).unwrap();
    assert!(plan.history.len() >= 2);
    assert!(plan.current.last() == Some(&schema));
    let mut all = Vec::new();
    for mut frame in plan.history {
        assert!(
            frame
                .iter()
                .map(|v| v["text"].as_str().map_or(0, str::len) + 1)
                .sum::<usize>()
                <= 128 * 1024
        );
        frame.pop(); // continuation notice
        all.extend(frame);
    }
    all.extend(plan.current);
    assert_eq!(all[1], image);
    let joined: String = all[2..all.len() - 1]
        .iter()
        .map(|v| v["text"].as_str().unwrap())
        .collect();
    assert!(joined == result);
    assert!(
        history::Submission::plan(
            vec![json!({"type":"text","text":"x".repeat(4 * 1024 * 1024)})],
            false
        )
        .is_err()
    );
}

const CALLER_A: &str = "c1_0123456789abcdef0123456789abcdef01234567";
const CALLER_B: &str = "c1_1123456789abcdef0123456789abcdef01234567";

#[tokio::test]
async fn antigravity_agy_channel_system_prefix_scopes_resumes_and_cleanup_preserves_success() {
    // The desktop has one live config per process. Exercise both profiles
    // without changing the environment or config of concurrent tests.
    const CHILD: &str = "CONST_AGY_TEST_SYSTEM_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let name = std::thread::current().name().unwrap().to_owned();
        for profile in ["production", "dev"] {
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &name, "--nocapture"])
                .env(CHILD, "1")
                .env("CONST_API_CLIENT_PROFILE", profile)
                .output()
                .unwrap();
            assert!(
                result.status.success()
                    && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
                "{profile} ACP fixture failed: {}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
        return;
    }
    crate::tool_config::with_temp_home_async(|home| async move {
        TEST_CLI.scope(MockCli::new(&home), async {
            let first = channel(&home);
            let mut sibling = first.clone();
            sibling.id = "second-agy".into(); // same account, independent sharing
            let mut seed = crate::default_config();
            seed.channels = vec![first.clone(), sibling.clone()];
            let config_path = home.join("client.json");
            crate::write_config_to_path(&config_path, &seed).unwrap();
            let mut legacy: Value = serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
            for channel in legacy["channels"].as_array_mut().unwrap() {
                channel["subscription"].as_object_mut().unwrap().remove("agy_forward_system");
            }
            legacy["channels"][0]["subscription"]["dev_agy_forward_system"] = true.into();
            std::fs::write(&config_path, serde_json::to_vec(&legacy).unwrap()).unwrap();
            let migrated = crate::load_config_from_path(&config_path).unwrap();
            let inherits_dev = crate::config::dev_agy_forward_system_available();
            assert_eq!(migrated.channels[0].subscription.agy_forward_system, Some(inherits_dev));
            assert_eq!(migrated.channels[1].subscription.agy_forward_system, Some(false));
            legacy["dev_agy_forward_system"] = true.into();
            legacy["channels"][0]["subscription"].as_object_mut().unwrap().remove("dev_agy_forward_system");
            legacy["channels"][1]["subscription"]["dev_agy_forward_system"] = false.into();
            std::fs::write(&config_path, serde_json::to_vec(&legacy).unwrap()).unwrap();
            let runtime = crate::runtime::load_or_create_runtime_state(config_path).unwrap();
            // Keep this execution snapshot across saves, like an open platform duplex.
            let config = crate::supplier_from_channel(&first);
            assert_eq!(crate::runtime::agy_forward_system(&config), inherits_dev);
            assert!(!crate::runtime::agy_forward_system(&crate::supplier_from_channel(&sibling)));
            let save = |id: &str, on| {
                crate::config::commit_config_update(&runtime.config_path, &runtime.proxy_config, |cfg| {
                    let base = cfg.channels.iter().find(|channel| channel.id == id).unwrap().clone();
                    let mut edited = base.clone();
                    edited.subscription.agy_forward_system = Some(on);
                    crate::apply_renderer_supplier_channel(cfg, &edited, &base, true)
                }).unwrap();
            };
            save(&first.id, true);
            assert!(crate::runtime::agy_forward_system(&config));
            let saved_json: Value = serde_json::from_slice(&std::fs::read(&runtime.config_path).unwrap()).unwrap();
            assert!(saved_json.get("dev_agy_forward_system").is_none());
            assert!(saved_json["channels"][1]["subscription"].get("dev_agy_forward_system").is_none());
            assert_eq!(saved_json["channels"][0]["subscription"]["agy_forward_system"], true);
            let reloaded = crate::load_config_from_path(&runtime.config_path).unwrap();
            assert_eq!(reloaded.channels[0].subscription.agy_forward_system, Some(true));
            assert_eq!(reloaded.channels[1].subscription.agy_forward_system, Some(false));
            let path = "/v1beta/models/fixture-model:generateContent";
            let client = reqwest::Client::new();
            // Forwarding is enabled on this channel. Its real, prepared prompt
            // must fit, including caller instructions, before any CLI call.
            let mut narrow = config.clone();
            narrow.capability_profiles.push(crate::model::ChannelCapabilityProfile {
                model_pattern: "fixture-model".into(), catalog_metadata: true,
                protocol: "gemini_native".into(), context_tokens: Some(512), ..Default::default()
            });
            let too_long = json!({"systemInstruction":{"parts":[{"text":"s".repeat(8192)}]},
                "contents":[{"role":"user","parts":[{"text":"hello"}]}]});
            let before = std::fs::read(home.join("fixture-methods")).unwrap_or_default();
            let rejected = supplier::forward_subscription_supplier_request(&client, &narrow,
                path, &too_long.to_string(), false, None).await;
            let wire = SurfaceEnvelope::from_payload(&rejected).unwrap();
            assert_eq!(wire.status, Some(400));
            assert_eq!(wire.header_map().unwrap()["x-const-error-code"], "context_length_exceeded");
            let rejected_body: Value = serde_json::from_str(wire.body.utf8().unwrap()).unwrap();
            assert_eq!(rejected_body["error"]["status"], "INVALID_ARGUMENT");
            let responses = json!({"model":"fixture-model","instructions":"s".repeat(8192),"input":"hello"});
            let rejected = supplier::forward_subscription_supplier_request(&client, &narrow,
                "/v1/responses", &responses.to_string(), false, None).await;
            let wire = SurfaceEnvelope::from_payload(&rejected).unwrap();
            assert_eq!(wire.header_map().unwrap()["x-const-error-code"], "context_length_exceeded");
            let rejected_body: Value = serde_json::from_str(wire.body.utf8().unwrap()).unwrap();
            assert_eq!(rejected_body["error"]["code"], "context_length_exceeded");
            let profile = narrow.capability_profiles.last_mut().unwrap();
            profile.input_tokens = Some(512);
            profile.max_context_tokens = Some(512);
            profile.output_tokens = Some(256);
            for (size, output, limit) in [(1700, 128, "window"), (4096, 128, "input"), (12, 300, "output")] {
                let messages = json!({"model":"fixture-model","max_tokens":output,"stream":true,
                    "messages":[{"role":"user","content":"x".repeat(size)}]});
                let rejected = supplier::forward_subscription_supplier_request(&client, &narrow,
                    "/v1/messages", &messages.to_string(), false, None).await;
                let wire = SurfaceEnvelope::from_payload(&rejected).unwrap();
                assert_eq!(wire.status, Some(400));
                let code = if limit == "output" { "output_limit_exceeded" } else { "context_length_exceeded" };
                assert_eq!(wire.header_map().unwrap()["x-const-error-code"], code);
                assert_eq!(rejected["error_code"], code);
                assert_eq!(rejected["upstream_attempted"], false);
                assert_eq!(rejected["context_limit"], limit);
                let body: Value = serde_json::from_str(wire.body.utf8().unwrap()).unwrap();
                assert_eq!(body["error"]["type"], "invalid_request_error");
                let message = body["error"]["message"].as_str().unwrap();
                if limit == "output" {
                    assert!(!message.contains("prompt is too long"));
                    assert!(message.contains("output token limit"));
                } else {
                    assert!(message.starts_with("prompt is too long: "), "{message}");
                    assert!(message.contains(" tokens > 384 maximum"), "{message}");
                }
            }
            assert_eq!(std::fs::read(home.join("fixture-methods")).unwrap_or_default(), before);
            let sibling_supplier = crate::supplier_from_channel(&sibling);
            let private = supplier::forward_subscription_supplier_request(&client, &sibling_supplier, path,
                &json!({"systemInstruction":{"parts":[{"text":"caller-only fixture sibling"}]},
                    "contents":[{"role":"user","parts":[{"text":"hello"}]}]}).to_string(), false, None).await;
            assert_eq!(SurfaceEnvelope::from_payload(&private).unwrap().status, Some(200));
            assert!(private["_const_improvement_faults"].to_string().contains("agy_system_instruction_omitted"));
            for (route, input) in [
                ("/v1/chat/completions", json!({"model":"fixture-model","messages":[
                    {"role":"system","content":"fixture instruction A"},{"role":"developer","content":"fixture instruction B"},
                    {"role":"user","content":"verify-system-prefix"}]})),
                ("/v1/responses", json!({"model":"fixture-model","instructions":"fixture instruction A","input":[
                    {"role":"developer","content":"fixture instruction B"},{"role":"user","content":"verify-system-prefix"}]})),
                ("/v1/messages", json!({"model":"fixture-model","max_tokens":128,"system":[
                    {"type":"text","text":"fixture instruction A"},{"type":"text","text":"fixture instruction B"}],
                    "messages":[{"role":"user","content":"verify-system-prefix"}]})),
            ] {
                let payload = supplier::forward_subscription_supplier_request(
                    &client, &config, route, &input.to_string(), false, None
                ).await;
                assert_eq!(SurfaceEnvelope::from_payload(&payload).unwrap().status, Some(200), "{route}");
                assert!(!payload.get("_const_improvement_faults").is_some_and(|items|
                    items.to_string().contains("agy_system_instruction_omitted")));
            }
            let send = |body: Value| {
                let config = &config;
                let client = &client;
                async move {
                    let payload = supplier::forward_subscription_supplier_request_with_capacity(
                        client, config, path, &body.to_string(), false, None, None, Some(CALLER_B), None
                    ).await;
                    let wire = SurfaceEnvelope::from_payload(&payload).unwrap();
                    assert_eq!(wire.status, Some(200));
                    (serde_json::from_str::<Value>(wire.body.utf8().unwrap()).unwrap(), payload["agy_reused_turns"].as_u64().unwrap())
                }
            };
            let instruction = json!({"parts":[{"text":"fixture instruction A"},{"text":"fixture instruction B"}]});
            let mut request = json!({"systemInstruction":instruction,"contents":[
                {"role":"user","parts":[{"text":"verify-system-prefix"}]}
            ]});
            let (reply, reused) = send(request.clone()).await;
            assert_eq!(reused, 0);
            request["contents"].as_array_mut().unwrap().extend([
                reply["candidates"][0]["content"].clone(), json!({"role":"user","parts":[{"text":"verify-system-suffix"}]})
            ]);
            let (reply, reused) = send(request.clone()).await;
            assert_eq!(reused, 2);
            // Changing the forwarded text under the same identity starts cold.
            request["contents"].as_array_mut().unwrap().extend([
                reply["candidates"][0]["content"].clone(), json!({"role":"user","parts":[{"text":"fixture-changed-system"}]})
            ]);
            request["systemInstruction"]["parts"] = json!([{"text":"replacement fixture instruction"}]);
            let (reply, reused) = send(request.clone()).await;
            assert_eq!(reused, 0);
            // A warm workspace would leak previously enabled instructions.
            request["contents"].as_array_mut().unwrap().extend([
                reply["candidates"][0]["content"].clone(), json!({"role":"user","parts":[{"text":"fixture-disabled-system fixture-cleanup-failure"}]})
            ]);
            let (tx, mut rx) = mpsc::channel(32);
            let body = request.to_string();
            save(&sibling.id, true);
            save(&first.id, false);
            assert!(crate::runtime::agy_forward_system(&sibling_supplier));
            assert!(!crate::runtime::agy_forward_system(&config));
            let result = supplier::forward_antigravity_subscription_stream_request_with_capacity(
                &client, &config, "channel-system-test", "/v1beta/models/fixture-model:streamGenerateContent",
                &body, &tx, None, None, Some(CALLER_B)
            ).await.unwrap();
            assert!(result.is_none());
            drop(tx);
            let mut last = None;
            while let Some(msg) = rx.recv().await {
                assert_ne!(msg.kind, "error");
                last = Some(msg);
            }
            let terminal = last.unwrap();
            assert_eq!(terminal.kind, "stream_end");
            assert!(terminal.payload["upstream_usage"]["input_tokens"].as_u64().unwrap() > 0);
            let methods = std::fs::read_to_string(home.join("fixture-methods")).unwrap();
            assert!(!methods.lines().any(|line| line == "session/resume"));
            verify_shared_search(&runtime, &config).await;
        }).await;
    }).await;
}

// Runs in the isolated live-config fixture above, with a tunnel snapshot that
// predates all of these setting changes.
async fn verify_shared_search(
    runtime: &crate::model::AppState,
    config: &crate::model::SupplierConfig,
) {
    let set = |enabled, share| {
        crate::config::commit_config_update(&runtime.config_path, &runtime.proxy_config, |cfg| {
            cfg.configure_search_skill = false;
            let current = cfg
                .channels
                .iter_mut()
                .find(|c| c.id == config.channel_id)
                .unwrap();
            current.enabled = enabled;
            current.share_enabled = share;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            crate::runtime::supplier_search_enabled(config),
            enabled && share
        );
    };
    let helper = json!({
        "model":"fixture-model","max_tokens":100,"stream":false,
        "system":[{"type":"text","text":"You run a web search for another Claude model, caller-only fixture"}],
        "messages":[{"role":"user","content":[{"type":"text","text":"Perform a web search for the query: example search"}]}],
        "tools":[{"type":"web_search_20250305","name":"web_search","max_uses":8}],
        "tool_choice":{"type":"auto"}
    });
    let run = async |request: &Value| {
        supplier::http_usage::INGRESS
            .scope("supplier_agent", scoped_messages(config, request, CALLER_A))
            .await
    };
    set(true, false);
    assert_eq!(run(&helper).await.0, 422);
    set(false, true);
    assert_eq!(run(&helper).await.0, 422);
    set(true, true);
    assert_eq!(scoped_messages(config, &helper, CALLER_A).await.0, 422);
    let mut restricted = helper.clone();
    restricted["tools"][0]["allowed_domains"] = json!(["example.test"]);
    assert!(crate::proxy::agent_search::supplier_query(&restricted).is_none());
    assert_eq!(run(&restricted).await.0, 422);
    // Public network access is disabled here. The two-client transport fixture
    // exercises live loopback hits for both JSON and SSE.
    let (status, response) = run(&helper).await;
    assert_eq!(status, 200);
    assert_eq!(
        response["content"][1]["content"]["error_code"],
        "unavailable"
    );
    assert_eq!(response["usage"]["input_tokens"], 0);
    assert_eq!(response["usage"]["output_tokens"], 0);
    assert!(!response.to_string().contains("caller-only"));
    set(true, false);
    assert_eq!(run(&helper).await.0, 422);
}

async fn scoped_messages(
    config: &crate::model::SupplierConfig,
    request: &Value,
    scope: &str,
) -> (u16, Value) {
    let payload = supplier::forward_subscription_supplier_request_with_capacity(
        &reqwest::Client::new(),
        config,
        "/v1/messages",
        &request.to_string(),
        false,
        None,
        None,
        Some(scope),
        None,
    )
    .await;
    let wire = SurfaceEnvelope::from_payload(&payload).unwrap();
    (
        wire.status.unwrap(),
        serde_json::from_str(wire.body.utf8().unwrap()).unwrap(),
    )
}

fn messages(first: &str) -> Value {
    json!({"model":"fixture-model","max_tokens":100,"messages":[{"role":"user","content":first}]})
}

fn follow(request: &Value, answer: Value, next: &str) -> Value {
    let mut request = request.clone();
    request["messages"].as_array_mut().unwrap().extend([
        json!({"role":"assistant","content":answer}),
        json!({"role":"user","content":next}),
    ]);
    request
}

#[tokio::test]
async fn antigravity_agy_reopens_an_empty_menu_only_once_before_the_first_prompt() {
    crate::tool_config::with_temp_home_async(|home| async move {
        TEST_CLI.scope(MockCli::new(&home), async {
            let config = crate::supplier_from_channel(&channel(&home));
            let trace = home.join("fixture-methods");
            let empty = home.join("fixture-methods.empty-menu");
            let count = |method: &str| std::fs::read_to_string(&trace).unwrap()
                .lines().filter(|line| *line == method).count();
            let mut request = messages("hello");
            request["tools"] = json!([{
                "name":"WebSearch",
                "input_schema":{"type":"object","properties":{"query":{"type":"string"}},"required":["query"]}
            }]);
            std::fs::write(&empty, "once").unwrap();
            let (status, answer) = scoped_messages(&config, &request, CALLER_A).await;
            assert_eq!(status, 200);
            assert_eq!(answer["content"][0]["name"], "WebSearch");
            assert_eq!((count("session/new"), count("session/prompt")), (2, 1));

            std::fs::write(&empty, "always").unwrap();
            let (status, error) = scoped_messages(&config, &messages("second"), CALLER_B).await;
            assert_eq!(status, 502);
            assert_eq!(error["error"]["type"], "agy_empty_model_catalog");
            assert_eq!((count("session/new"), count("session/prompt")), (4, 1));
            let ((status, _), attempts) = crate::upstream_transport::with_probe_budget(
                1, scoped_messages(&config, &messages("probe"), CALLER_B),
            ).await;
            assert_eq!((status, attempts), (502, 0));
            assert_eq!((count("session/new"), count("session/prompt")), (5, 1));
        }).await;
    }).await;
}

#[tokio::test]
async fn antigravity_agy_accepts_claude_websearch_function_but_rejects_hosted_search() {
    crate::tool_config::with_temp_home_async(|home| async move {
        TEST_CLI.scope(MockCli::new(&home), async {
            let config = crate::supplier_from_channel(&channel(&home));
            let client = reqwest::Client::new();
            let mut main = messages("hello");
            main["tools"] = json!([{
                "name":"WebSearch",
                "input_schema":{"type":"object","properties":{"query":{"type":"string"}},"required":["query"]}
            }]);
            let (status, answer) = scoped_messages(&config, &main, CALLER_A).await;
            assert_eq!(status, 200);
            assert_eq!(answer["content"][0]["name"], "WebSearch");
            assert_eq!(answer["content"][0]["input"]["query"], "example search");

            // Claude Code sends a separate hosted search request after calling the WebSearch function.
            for stream in [false, true] {
                let hosted = json!({
                    "model":"fixture-model", "max_tokens":32000, "stream":stream,
                    "messages":[{"role":"user","content":"example search"}],
                    "tools":[{"type":"web_search_20250305","name":"web_search","max_uses":8}],
                    "tool_choice":{"type":"auto"}, "output_config":{"effort":"high"}
                });
                let path = "/anthropic/v1/messages?beta=true";
                let rejected = if stream {
                    let (sender, mut rx) = mpsc::channel(64);
                    let rejection = supplier::forward_antigravity_subscription_stream_request(
                        &client, &config, "offline", path, &hosted.to_string(), &sender, None,
                    ).await.unwrap().expect("hosted search must fail before opening the stream");
                    assert!(rx.try_recv().is_err());
                    rejection
                } else {
                    supplier::forward_subscription_supplier_request(
                        &client, &config, path, &hosted.to_string(), false, None,
                    ).await
                };
                assert_eq!(SurfaceEnvelope::from_payload(&rejected).unwrap().status, Some(422));
                assert_eq!(rejected["error_kind"], "capability_mismatch");
                assert_eq!(rejected["error"], "agy ACP supports caller-declared function tools only");
                assert_eq!(rejected["issue_code"], "unsupported_required_feature");
                assert_eq!(rejected["safe_to_retry_other_channel"], true);
                assert_eq!(rejected["_const_execution"]["upstream_attempted"], false);
            }
        }).await;
    }).await;
}

#[tokio::test]
async fn antigravity_agy_large_tool_list_returns_original_claude_code_calls() {
    crate::tool_config::with_temp_home_async(|home| async move {
        TEST_CLI.scope(MockCli::new(&home), async {
            let config = crate::supplier_from_channel(&channel(&home));
            let mut tools: Vec<_> = (0..114).map(|i| json!({
                "name":format!("extension_{i}"), "input_schema":{"type":"object"}
            })).collect();
            for (name, key) in [("Read", "file_path"), ("Bash", "command"), ("weather", "city")] {
                tools.push(json!({"name":name, "description":format!("Instructions for {name}"),
                    "input_schema":{"type":"object","properties":{(key):{"type":"string"}},"required":[key]}}));
            }
            let mut request = messages("fixture-catalog Read");
            request["tools"] = tools.into();
            let (status, answer) = scoped_messages(&config, &request, CALLER_A).await;
            assert_eq!(status, 200);
            assert_eq!(answer["stop_reason"], "tool_use");
            let read = &answer["content"][0];
            assert_eq!(read["type"], "tool_use");
            assert_eq!(read["name"], "Read");
            assert_eq!(read["input"], json!({"file_path":"caller/file.txt"}));

            let mut continued = request.clone();
            continued["messages"].as_array_mut().unwrap().extend([
                json!({"role":"assistant","content":answer["content"]}),
                json!({"role":"user","content":[{"type":"tool_result","tool_use_id":read["id"],
                    "content":"client-result-fixture verify-delta verify-original-Read"}]}),
            ]);
            let (status, result) = scoped_messages(&config, &continued, CALLER_A).await;
            assert_eq!(status, 200);
            assert_eq!(result["stop_reason"], "end_turn");

            request["messages"][0]["content"] = "fixture-catalog Bash".into();
            request["stream"] = true.into();
            let (tx, mut rx) = mpsc::channel(32);
            let output = supplier::forward_antigravity_subscription_stream_request(
                &reqwest::Client::new(), &config, "stream", "/v1/messages", &request.to_string(), &tx, None,
            ).await.unwrap();
            assert!(output.is_none());
            drop(tx);
            let mut events = Vec::new();
            let mut last = String::new();
            while let Some(msg) = rx.recv().await {
                if msg.kind == "stream_chunk" {
                    let wire = SurfaceEnvelope::from_payload(&msg.payload).unwrap();
                    events.extend(wire.body.utf8().unwrap().lines().filter_map(|line| line.strip_prefix("data: "))
                        .map(|data| serde_json::from_str::<Value>(data).unwrap()));
                }
                last = msg.kind;
            }
            assert_eq!(last, "stream_end");
            assert!(events.iter().any(|e| e["content_block"]["name"] == "Bash"));
            let input: String = events.iter().filter_map(|e| e["delta"]["partial_json"].as_str()).collect();
            assert_eq!(serde_json::from_str::<Value>(&input).unwrap(), json!({"command":"echo fixture"}));
            assert!(events.iter().any(|e| e["delta"]["stop_reason"] == "tool_use"));

            // A named choice projects only the selected declaration, even if the
            // original request included a large catalog.
            request["stream"] = false.into();
            request["tool_choice"] = json!({"type":"tool","name":"weather"});
            let (status, answer) = scoped_messages(&config, &request, CALLER_A).await;
            assert_eq!(status, 200);
            assert_eq!(answer["content"][0]["name"], "weather");
        }).await;
    }).await;
}

#[tokio::test]
async fn antigravity_agy_seeds_a_long_cold_turn_then_streams_only_the_new_turn() {
    crate::tool_config::with_temp_home_async(|home| async move {
        TEST_CLI.scope(MockCli::new(&home), async {
            let config = crate::supplier_from_channel(&channel(&home));
            let started_ms = supplier::now_unix_millis();
            let first = messages(&format!("first-user-marker seed-start{}seed-middle{}seed-end verify-whole-history",
                "语".repeat(47_000), "言".repeat(47_000)));
            let ((status, answer), attempts) = crate::upstream_transport::with_probe_budget(
                3, scoped_messages(&config, &first, CALLER_A),
            ).await;
            assert_eq!((status, attempts), (200, 3));
            // Two acknowledged seed receipts and one actual answer.
            assert_eq!(answer["usage"]["cache_read_input_tokens"], 5);
            let next = follow(&first, answer["content"].clone(), "verify-delta");
            let (tx, mut rx) = mpsc::channel(32);
            let output = supplier::forward_antigravity_subscription_stream_request_with_capacity(
                &reqwest::Client::new(), &config, "stream", "/v1/messages", &next.to_string(),
                &tx, None, None, Some(CALLER_A),
            ).await.unwrap();
            if let Some(payload) = output {
                let error = SurfaceEnvelope::from_payload(&payload).unwrap();
                let value: Value = serde_json::from_str(error.body.utf8().unwrap()).unwrap();
                let methods = std::fs::read_to_string(home.join("fixture-methods")).unwrap();
                panic!("offline continuation failed: status {:?}, error {}, method sequence {methods}",
                    error.status, value["error"]);
            }
            drop(tx);
            let mut last = String::new();
            while let Some(msg) = rx.recv().await { last = msg.kind; }
            assert_eq!(last, "stream_end");
            let trace = std::fs::read_to_string(home.join("fixture-methods")).unwrap();
            assert_eq!(trace.lines().filter(|s| *s == "session/new").count(), 1);
            assert_eq!(trace.lines().filter(|s| *s == "initialize").count(), 1);
            assert!(!trace.lines().any(|s| s == "session/resume"));
            assert_eq!(trace.lines().filter(|s| *s == "session/prompt").count(), 4);
            let (partial, attempts) = crate::upstream_transport::with_probe_budget(1,
                supplier::forward_subscription_supplier_request(&reqwest::Client::new(), &config,
                    "/v1/messages", &first.to_string(), false, None),
            ).await;
            assert_eq!(attempts, 1);
            assert_eq!(partial["failure_stage"], "local_admission");
            assert_eq!(partial["upstream_attempted"], true);
            assert_eq!(partial["upstream_usage"]["cache_read_tokens"], 1);
            // Other parallel fixtures can finish calls between these two turns.
            let rows = supplier::read_subscription_usage_records(2000, Some(started_ms - 1)).unwrap();
            let mut usage: Vec<_> = rows.iter()
                .filter(|row| row["channel_id"] == config.channel_id && row["status"] == 200)
                .map(|row| {
                    assert!(row["agy_prepare_ms"].as_u64().unwrap() <= row["agy_first_text_ms"].as_u64().unwrap());
                    (row["agy_reused_turns"].as_u64(), row["cache_read_tokens"].as_u64(), row["agy_session_mode"].as_str())
                })
                .collect();
            usage.sort_unstable();
            assert_eq!(usage, [(Some(0), Some(5), Some("new")), (Some(2), Some(3), Some("live"))]);
        }).await;
    }).await;
}

#[tokio::test]
async fn antigravity_agy_branches_callers_lost_sessions_and_seed_failures_stay_isolated() {
    crate::tool_config::with_temp_home_async(|home| async move {
        TEST_CLI
            .scope(MockCli::new(&home), async {
                let config = crate::supplier_from_channel(&channel(&home));
                let first = messages("first-user-marker");
                assert_eq!(scoped_messages(&config, &first, CALLER_A).await.0, 200);
                for (scope, history, answer) in [
                    (CALLER_B, &first, "hello world"),
                    (CALLER_A, &first, "edited assistant answer"),
                    (
                        CALLER_A,
                        &messages("first-user-marker (edited)"),
                        "hello world",
                    ),
                ] {
                    let request = follow(history, json!(answer), "verify-cold");
                    assert_eq!(scoped_messages(&config, &request, scope).await.0, 200);
                }
                let good = follow(&first, json!("hello world"), "verify-delta");
                assert_eq!(scoped_messages(&config, &good, CALLER_A).await.0, 200);
                let lost = messages("first-user-marker fixture-forget-session");
                assert_eq!(scoped_messages(&config, &lost, CALLER_A).await.0, 200);
                let restored = follow(&lost, json!("hello world"), "verify-cold");
                assert_eq!(scoped_messages(&config, &restored, CALLER_A).await.0, 200);
                let trace_file = home.join("fixture-methods");
                let trace = std::fs::read_to_string(&trace_file).unwrap();
                assert_eq!(trace.lines().filter(|s| *s == "session/resume").count(), 1);
                for marker in ["fixture-late-message", "fixture-late-malformed"] {
                    let first = messages(&format!("first-user-marker {marker}"));
                    assert_eq!(scoped_messages(&config, &first, CALLER_A).await.0, 200);
                    let next = follow(&first, json!("hello world"), "verify-cold");
                    assert_eq!(scoped_messages(&config, &next, CALLER_A).await.0, 200);
                }
                let trace = std::fs::read_to_string(&trace_file).unwrap();
                let declined =
                    messages(&format!("fixture-seed-refused {}", "x".repeat(145 * 1024)));
                let (status, error) = scoped_messages(&config, &declined, CALLER_A).await;
                assert_eq!(status, 502);
                assert!(!error.to_string().contains("premature answer"));
                let after = std::fs::read_to_string(&trace_file).unwrap();
                assert_eq!(
                    after[trace.len()..]
                        .lines()
                        .filter(|s| *s == "session/prompt")
                        .count(),
                    1
                );
            })
            .await;
    })
    .await;
}

#[tokio::test]
async fn antigravity_agy_resumes_confirmed_tool_handoff_with_the_callers_real_result() {
    crate::tool_config::with_temp_home_async(|home| async move {
        TEST_CLI.scope(MockCli::new(&home), async {
            let config = crate::supplier_from_channel(&channel(&home));
            let mut request = messages("first-user-marker weather");
            request["tools"] = json!([{"name":"weather","input_schema":{"type":"object","properties":{"city":{"type":"string"}}}}]);
            let (status, answer) = scoped_messages(&config, &request, CALLER_A).await;
            assert_eq!(status,200);
            let call = answer["content"].as_array().unwrap().iter().find(|p| p["type"]=="tool_use").unwrap();
            request["messages"].as_array_mut().unwrap().extend([
                json!({"role":"assistant","content":answer["content"]}),
                json!({"role":"user","content":[{"type":"tool_result","tool_use_id":call["id"],
                    "content":"client-result-fixture verify-delta"}]})
            ]);
            assert_eq!(scoped_messages(&config,&request,CALLER_A).await.0,200);
            let trace = std::fs::read_to_string(home.join("fixture-methods")).unwrap();
            assert_eq!(trace.lines().filter(|s| *s == "initialize").count(),1);
            assert_eq!(trace.lines().filter(|s| *s == "session/resume").count(),0);
            assert_eq!(trace.lines().filter(|s| *s == "session/prompt").count(),2);
        }).await;
    }).await;
}

#[tokio::test]
async fn antigravity_agy_does_not_reuse_an_unconfirmed_tool_turn_or_replay_a_dispatched_prompt() {
    crate::tool_config::with_temp_home_async(|home| async move {
        TEST_CLI
            .scope(MockCli::new(&home), async {
                let config = crate::supplier_from_channel(&channel(&home));
                std::fs::write(home.join("fixture-methods.unconfirmed-cancel"), "").unwrap();
                let mut first = messages("first-user-marker weather");
                first["tools"] =
                    json!([{"name":"weather","input_schema":{"type":"object","properties":{}}}]);
                let (status, answer) = scoped_messages(&config, &first, CALLER_A).await;
                assert_eq!(status, 200);
                let call = answer["content"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|p| p["type"] == "tool_use")
                    .unwrap();
                first["messages"].as_array_mut().unwrap().extend([
                    json!({"role":"assistant","content":answer["content"]}),
                    json!({"role":"user","content":[{"type":"tool_result","tool_use_id":call["id"],
                    "content":"client-result-fixture verify-cold"}]}),
                ]);
                assert_eq!(scoped_messages(&config, &first, CALLER_A).await.0, 200);
                let trace = || std::fs::read_to_string(home.join("fixture-methods")).unwrap();
                assert_eq!(trace().lines().filter(|s| *s == "session/new").count(), 2);

                let first = messages("first-user-marker before disconnect");
                assert_eq!(scoped_messages(&config, &first, CALLER_A).await.0, 200);
                let before = trace();
                let interrupted = follow(&first, json!("hello world"), "verify-delta interrupt");
                assert_eq!(
                    scoped_messages(&config, &interrupted, CALLER_A).await.0,
                    502
                );
                let all = trace();
                let methods: Vec<_> = all[before.len()..].lines().collect();
                assert_eq!(
                    methods.iter().filter(|m| **m == "session/prompt").count(),
                    1
                );
                assert!(!methods.contains(&"initialize"));
            })
            .await;
    })
    .await;
}

#[tokio::test]
async fn antigravity_agy_evicts_to_disk_and_rechecks_the_channel_before_warm_reuse() {
    crate::tool_config::with_temp_home_async(|home| async move {
        TEST_CLI
            .scope(MockCli::new(&home), async {
                let channel = channel(&home);
                let config = crate::supplier_from_channel(&channel);
                let first = messages("first-user-marker oldest");
                assert_eq!(scoped_messages(&config, &first, CALLER_A).await.0, 200);
                let second = messages("first-user-marker second oldest");
                assert_eq!(scoped_messages(&config, &second, CALLER_A).await.0, 200);
                let trace = || std::fs::read_to_string(home.join("fixture-methods")).unwrap();
                for n in 0..MockCli::WARM_SLOTS - 1 {
                    let other = messages(&format!("other conversation {n}"));
                    assert_eq!(scoped_messages(&config, &other, CALLER_A).await.0, 200);
                    if n == 3 {
                        // Six sessions are parked. A four-slot pool would already
                        // have evicted the second conversation from memory.
                        let before = trace();
                        let next = follow(&second, json!("hello world"), "verify-delta");
                        assert_eq!(scoped_messages(&config, &next, CALLER_A).await.0, 200);
                        let after = trace();
                        let calls: Vec<_> = after[before.len()..].lines().collect();
                        assert!(calls.contains(&"session/list"));
                        assert!(!calls.contains(&"initialize"));
                    }
                }
                let next = follow(&first, json!("hello world"), "verify-delta");
                assert_eq!(scoped_messages(&config, &next, CALLER_A).await.0, 200);
                assert_eq!(
                    trace().lines().filter(|s| *s == "session/resume").count(),
                    1
                );

                let owned = messages("first-user-marker before signing in again");
                assert_eq!(scoped_messages(&config, &owned, CALLER_A).await.0, 200);
                let path =
                    crate::detection::managed_subscription_credential_path(&channel).unwrap();
                let mut credential = crate::detection::read_subscription_credential(&path).unwrap();
                credential["refresh_token"] = "fixture-new-owner".into();
                crate::detection::write_subscription_credential_atomically(&path, &credential)
                    .unwrap();
                let before = trace();
                let next = follow(&owned, json!("hello world"), "verify-cold");
                assert_eq!(scoped_messages(&config, &next, CALLER_A).await.0, 200);
                let methods = trace();
                let methods = &methods[before.len()..];
                assert!(methods.lines().any(|s| s == "session/new"));
                assert!(!methods.lines().any(|s| s == "session/resume"));
                let managed = crate::detection::read_subscription_credential(&path).unwrap();
                assert_eq!(managed["refresh_token"], "fixture-new-owner");
            })
            .await;
    })
    .await;
}

#[tokio::test]
async fn antigravity_agy_reactivates_only_a_confirmed_session_and_current_menu() {
    crate::tool_config::with_temp_home_async(|home| async move {
        TEST_CLI.scope(MockCli::new(&home), async {
            let channel = channel(&home);
            let config = crate::supplier_from_channel(&channel);
            std::fs::write(home.join("fixture-methods.legacy-menu"), "").unwrap();
            let mut legacy = Session::open(&channel, None, false).await.unwrap();
            let high = crate::antigravity_models::requested_acp_model(
                "fixture-legacy", r#"{"reasoning_effort":"high"}"#,
            ).unwrap();
            legacy.choose_model(&high, catalog::offered(&legacy.info).unwrap()).await.unwrap();
            assert_eq!(legacy.info["configOptions"][1]["currentValue"], "high");
            legacy.call("session/prompt", json!({"sessionId":legacy.id,
                "prompt":[{"type":"text","text":"verify-depth=fixture-legacy:high fixture-active-menu"}]})).await.unwrap();
            assert_eq!(legacy.info["configOptions"][0]["currentValue"], "fixture-default");
            legacy.choose_model(&high, catalog::offered(&legacy.info).unwrap()).await.unwrap();
            assert_eq!(legacy.info["configOptions"][0]["currentValue"], "fixture-legacy");
            legacy.finish().await.unwrap();
            let trace = || std::fs::read_to_string(home.join("fixture-methods")).unwrap();
            let first = messages("first-user-marker fixture-active-menu");
            assert_eq!(scoped_messages(&config, &first, CALLER_A).await.0, 200);
            let before = trace();
            let next = follow(&first, json!("hello world"), "verify-delta");
            assert_eq!(scoped_messages(&config, &next, CALLER_A).await.0, 200);
            let methods = trace();
            assert!(methods[before.len()..].lines().any(|s| s == "session/set_config_option"));
            assert!(!methods[before.len()..].lines().any(|s| s == "initialize"));

            for behavior in ["missing", "wrong-id", "paged", "hang"] {
                let first = messages(&format!("first-user-marker check {behavior}"));
                assert_eq!(scoped_messages(&config, &first, CALLER_A).await.0, 200);
                std::fs::write(home.join("fixture-methods.list-behavior"), behavior).unwrap();
                let before = trace();
                let paged = behavior == "paged";
                let next = follow(&first, json!("hello world"), if paged { "verify-delta" } else { "verify-cold" });
                assert_eq!(scoped_messages(&config, &next, CALLER_A).await.0, 200, "{behavior}");
                let methods = trace();
                let methods: Vec<_> = methods[before.len()..].lines().collect();
                assert_eq!(methods.contains(&"session/resume"), paged, "{behavior}");
                assert_eq!(methods.contains(&"session/new"), !paged, "{behavior}");
                assert_eq!(methods.iter().filter(|m| **m == "session/prompt").count(), 1);
                assert!(!methods.contains(&"hung-graceful-close"));
            }
        }).await;
    }).await;
}

#[tokio::test]
async fn antigravity_agy_drains_idle_processes_concurrently() {
    crate::tool_config::with_temp_home_async(|home| async move {
        TEST_CLI
            .scope(MockCli::new(&home), async {
                let config = crate::supplier_from_channel(&channel(&home));
                for i in 0..3 {
                    let first = messages(&format!("independent fixture {i}"));
                    assert_eq!(scoped_messages(&config, &first, CALLER_A).await.0, 200);
                }
                std::fs::write(home.join("fixture-methods.shutdown-barrier"), "3").unwrap();
                continuation::clear_idle_workspaces().await;
                let trace = std::fs::read_to_string(home.join("fixture-methods")).unwrap();
                assert_eq!(trace.lines().filter(|s| *s == "graceful-exit").count(), 3);
            })
            .await;
    })
    .await;
}

#[tokio::test]
async fn antigravity_agy_parks_without_a_token_and_recovers_an_exited_process() {
    use continuation::{Running, Saved};
    use tools::ToolCatalog;
    crate::tool_config::with_temp_home_async(|home| async move {
        TEST_CLI
            .scope(MockCli::new(&home), async {
                let channel = channel(&home);
                let session = Session::open(&channel, None, false).await.unwrap();
                let token = session.account.home.token_file();
                let workspace = session.account.home.workspace.clone();
                assert!(token.is_file());
                let Some(Saved::Running(mut live)) = (Running {
                    session,
                    bridge: None,
                })
                .finish_turn(true)
                .await
                else {
                    panic!("the confirmed session should stay live")
                };
                assert!(!token.exists());
                live.session.child.kill().await.unwrap();
                let (active, _) = Running::open(
                    &channel,
                    ToolCatalog::new(vec![]),
                    false,
                    Some(Saved::Running(live)),
                )
                .await
                .ok()
                .expect("restore the confirmed workspace");
                assert_eq!(active.session.mode.as_str(), "resume");
                assert!(token.is_file());
                assert_eq!(active.session.account.home.workspace, workspace);
                active.session.finish().await.unwrap();
                assert!(!token.exists());

                // Older ACP peers may offer resume but no read-only session check.
                std::fs::write(home.join("fixture-methods.no-list"), "").unwrap();
                let session = Session::open(&channel, None, false).await.unwrap();
                let saved = (Running {
                    session,
                    bridge: None,
                })
                .finish_turn(true)
                .await;
                assert!(matches!(saved, Some(Saved::Disk(_))));
            })
            .await;
    })
    .await;
}

#[test]
fn antigravity_agy_prompt_omits_only_wire_signatures_on_tool_parts() {
    let call = json!({"functionCall":{"name":"inspect","args":{"thoughtSignature":"argument"}}});
    let result =
        json!({"functionResponse":{"name":"inspect","response":{"thought_signature":"result"}}});
    let mut body = json!({"contents":[
        {"role":"user","parts":[{"text":"question"}]},
        {"role":"model","parts":[call]},
        {"role":"user","parts":[result]}
    ]});
    let expected = prompt::Prompt::from_gemini(&body, "anthropic_messages", false).unwrap();
    body["contents"][1]["parts"][0]["thoughtSignature"] = "opaque".repeat(4096).into();
    body["contents"][2]["parts"][0]["thought_signature"] = "other".into();
    let actual = prompt::Prompt::from_gemini(&body, "anthropic_messages", false).unwrap();
    assert_eq!(actual.blocks, expected.blocks);
    for part in [call, result] {
        assert!(
            actual
                .blocks
                .iter()
                .any(|block| block["text"] == part.to_string())
        );
    }
}

#[test]
fn prompt_skips_gemini_thought_parts_including_signature_only() {
    let body = json!({
        "contents": [
            {"role": "user", "parts": [{"text": "Question"}]},
            {"role": "model", "parts": [
                {"thought": true, "thoughtSignature": "thought-only-turn"}
            ]},
            {"role": "model", "parts": [
                {"thought": true, "text": "Private chain of thought"},
                {"thought": true, "thoughtSignature": "opaque-sig"},
                {"text": "Visible answer"}
            ]},
            {"role": "user", "parts": [{"text": "Follow up"}]}
        ]
    });
    let prompt = prompt::Prompt::from_gemini(&body, "gemini_native", false).expect("prompt");
    let combined: String = prompt
        .blocks
        .iter()
        .filter_map(|block| block["text"].as_str())
        .collect();
    assert!(combined.contains("Visible answer"));
    assert!(combined.contains("Follow up"));
    assert!(!combined.contains("Private chain of thought"));
    assert_eq!(
        prompt
            .blocks
            .iter()
            .filter(|block| block["text"] == "Assistant:\n")
            .count(),
        1,
        "thought-only model turn must not leave a dangling Assistant header"
    );

    let mut reply = continuation::AssistantReply::default();
    assert!(reply.observe(&[
        json!({"thought": true, "thoughtSignature": "opaque-sig"}),
        json!({"thought": true, "text": "", "thoughtSignature": "empty-sig"}),
        json!({"text": "Visible answer"}),
    ]));
}
