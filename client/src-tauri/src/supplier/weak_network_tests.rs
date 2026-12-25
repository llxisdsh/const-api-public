// Opt-in cross-language tests, driven by scripts/test-transport-weak-network.mjs.
// Both Rust roles and Go routing/checkpoint/billing are production code. Only
// the upstream model and the loopback socket fault injector are test doubles.
mod weak_network_tests {
    use super::*;
    use serde_json::{Value, json};
    use std::sync::atomic::AtomicUsize;

    const MODEL: &str = "gpt-6.2-sol";
    const WAIT: Duration = Duration::from_secs(90);

    struct TestHome(Option<PathBuf>);
    impl Drop for TestHome {
        fn drop(&mut self) {
            crate::tool_config::set_test_home_override(self.0.take());
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Fault {
        None,
        Slow,
        Crawl,
        Loss,
        Pause,
        Reset,
        PartialResponse,
        PartialUpload,
    }

    #[derive(Clone, Copy, Debug)]
    struct Case {
        usage: &'static str,
        supply: &'static str,
        leg: &'static str,
        direction: &'static str,
        fault: Fault,
    }

    async fn control(client: &Client, base: &str, path: &str, body: Value) -> Value {
        client
            .post(format!("{base}/{path}"))
            .json(&body)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    // Seeded incompressible-ish text exercises encoded wire size, not just a
    // megabyte of repeated 'a' compressed into one packet. Includes UTF-8 and
    // opaque compaction/tool data to catch byte-boundary corruption.
    fn history(size: usize) -> String {
        let mut x = 0x1234_9876_abcd_0073u64;
        let mut text = String::with_capacity(size + 32);
        const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
        for _ in 0..size {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            text.push(ALPHABET[(x % ALPHABET.len() as u64) as usize] as char);
        }
        text.push_str("\n中文🦀 tool result\n");
        text
    }

    fn request(turn: usize, large: bool) -> Value {
        // Large compacted history is opaque, not millions of plaintext tokens.
        // Keep real context-capacity checks enabled in the supplier adapter.
        let large_compaction = large
            && std::env::var("CONST_TRANSPORT_E2E_MODE").as_deref() == Ok("large");
        let mut body = json!({"type":"response.create", "model":MODEL,
            "instructions":"Review this synthetic program, then call read_file.",
            "tools":[{"type":"function","name":"read_file","parameters":{"type":"object","properties":{"path":{"type":"string"}}}}],
            "input":[{"role":"user","content":format!("fixture turn {turn}")},
                {"type":"compaction","encrypted_content":if large_compaction {history(65*1024*1024)} else {"opaque-fixture-state".into()}},
                {"type":"function_call_output","call_id":"call-history","output":history(if large {1024*1024} else {64})}]});
        if turn == 1 {
            body["previous_response_id"] = json!("resp-weak-0");
        }
        body
    }

    fn events(turn: usize, large: bool) -> Vec<Value> {
        let id = format!("resp-weak-{turn}");
        let mut out = vec![
            json!({"type":"response.created","response":{"id":id,"status":"in_progress","output":[]}}),
        ];
        for index in 0..3 {
            let size = if large && index == 0
                && std::env::var("CONST_TRANSPORT_E2E_MODE").as_deref() == Ok("large") {
                65*1024*1024
            } else if large {300*1024} else {32};
            out.push(
                json!({"type":"response.output_text.delta", "response_id":id,
                "item_id":format!("item-{turn}"),"output_index":0,"content_index":0,
                "delta":format!("{index}:{}",history(size))}),
            );
        }
        out.push(
            json!({"type":"response.function_call_arguments.done","response_id":id,
            "item_id":"call-next","output_index":1,"arguments":"{\"path\":\"fixture.rs\"}"}),
        );
        out.push(json!({"type":"response.completed","response":{"id":id,"status":"completed","model":MODEL,
            "output":[],"usage":{"input_tokens":128,"output_tokens":64,"total_tokens":192}}}));
        out
    }

    struct UpstreamCall {
        body: Value,
        start: oneshot::Sender<()>,
        rest: oneshot::Sender<()>,
    }

    struct Upstream {
        address: SocketAddr,
        calls: mpsc::Receiver<UpstreamCall>,
        count: Arc<AtomicUsize>,
        task: tokio::task::JoinHandle<()>,
    }
    impl Drop for Upstream {
        fn drop(&mut self) {
            self.task.abort();
        }
    }
    impl Upstream {
        async fn new() -> Self {
            Self::with_initial_overload(false).await
        }

        async fn with_initial_overload(reject_once: bool) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let (tx, calls) = mpsc::channel(16);
            let count = Arc::new(AtomicUsize::new(0));
            let executions = count.clone();
            let task = tokio::spawn(async move {
                let mut connections = tokio::task::JoinSet::new();
                loop {
                    tokio::select! {
                        accepted = listener.accept() => {
                            let (socket, _) = accepted.unwrap();
                            let tx = tx.clone(); let executions = executions.clone();
                            connections.spawn(async move {
                                let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
                                    .max_message_size(Some(crate::MODEL_MESSAGE_MAX_BYTES))
                                    .max_frame_size(Some(crate::MODEL_MESSAGE_MAX_BYTES));
                                let mut ws = tokio_tungstenite::accept_async_with_config(socket, Some(config)).await.unwrap();
                                while let Some(Ok(frame)) = ws.next().await {
                                    if frame.is_close() { break; }
                                    if !frame.is_text() { continue; }
                                    let body: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                                    let turn = executions.fetch_add(1, Ordering::SeqCst);
                                    if reject_once && turn == 0 {
                                        let event = json!({"type":"error","error":{
                                            "type":"service_unavailable_error","code":"server_is_overloaded"}});
                                        ws.send(WsMessage::Text(event.to_string().into())).await.unwrap();
                                        continue;
                                    }
                                    if body["generate"] == false {
                                        let event = json!({"type":"response.completed","response":{
                                            "id":format!("resp-warmup-{turn}"),"model":body["model"],
                                            "status":"completed","output":[]}});
                                        if ws.send(WsMessage::Text(event.to_string().into())).await.is_err() { break; }
                                        continue;
                                    }
                                    let (start, started) = oneshot::channel();
                                    let (rest, continued) = oneshot::channel();
                                    if tx.send(UpstreamCall { body, start, rest }).await.is_err() { break; }
                                    if started.await.is_err() { break; }
                                    let frames = events(turn, turn == 0);
                                    if ws.send(WsMessage::Text(frames[0].to_string().into())).await.is_err() { break; }
                                    // Explicit barrier: cuts are injected after a known response
                                    // prefix, never by hoping that a sleep hit the right stage.
                                    if continued.await.is_err() { break; }
                                    for event in &frames[1..] {
                                        if ws.send(WsMessage::Text(event.to_string().into())).await.is_err() { return; }
                                    }
                                }
                            });
                        }
                        result = connections.join_next(), if !connections.is_empty() => { result.unwrap().unwrap(); }
                    }
                }
            });
            Self {
                address,
                calls,
                count,
                task,
            }
        }
    }

    struct Agent {
        stop: Option<oneshot::Sender<()>>,
        task: tokio::task::JoinHandle<()>,
        _updates: RegistrationSender,
        state: Arc<StdMutex<SupplierTransportSnapshot>>,
    }
    impl Drop for Agent {
        fn drop(&mut self) {
            if let Some(stop) = self.stop.take() {
                let _ = stop.send(());
            }
            self.task.abort();
        }
    }
    fn native_supplier(upstream: SocketAddr) -> SupplierConfig {
        let mut supplier = default_supplier_config();
        supplier.channel_id = uuid::Uuid::new_v4().to_string();
        supplier.node_id = supplier.channel_id.clone();
        supplier.enabled = true;
        supplier.source_driver = crate::source_driver::SourceDriverId::OpenAiApi;
        supplier.upstream_base_url = format!("http://{upstream}/v1");
        supplier.surface_bindings = crate::source_driver_surface_bindings(
            supplier.source_driver,
            &supplier.upstream_base_url,
        );
        for binding in &mut supplier.surface_bindings {
            binding.verification.state = "verified".into();
            for protocol in &mut binding.protocols {
                protocol.verification.state = "verified".into();
            }
        }
        supplier.api_format = "openai_responses".into();
        supplier.detection_checks.push(ChannelDetectionCheck {
            name: "responses_operation".into(), capability: "openai.responses_websocket".into(),
            status: "verified".into(), ..Default::default()
        });
        supplier.models = vec![MODEL.into()];
        supplier.public_model = MODEL.into();
        supplier.upstream_model = MODEL.into();
        supplier.capability_profiles = vec![ChannelCapabilityProfile {
            protocol: "openai_responses".into(),
            model_pattern: MODEL.into(),
            context_tokens: Some(1_000_000),
            output_tokens: Some(32768),
            non_stream_json: true,
            stream_sse: true,
            tool_calls: true,
            tool_choice: true,
            parallel_tool_calls: true,
            verification_state: "verified".into(),
            ..Default::default()
        }];
        supplier
    }

    fn agent(urls: &Value, transport: &str, supplier: SupplierConfig) -> Agent {
        agent_with_identity(urls, transport, supplier, uuid::Uuid::new_v4().to_string(), "weak-supplier")
    }

    fn agent_with_identity(
        urls: &Value, transport: &str, supplier: SupplierConfig, client_id: String, token: &str,
    ) -> Agent {
        let config = SupplierAgentConfig {
            client_id,
            session_id: uuid::Uuid::new_v4().to_string(),
            suppliers: vec![supplier],
            server_ws_url: urls["websocket"].as_str().unwrap().into(),
            server_quic_url: if transport == "quic" {
                urls["quic"].as_str().unwrap().into()
            } else {
                String::new()
            },
            access_token: Arc::new(StdMutex::new(token.into())),
            account_refresh_notify: Arc::new(Notify::new()),
        };
        let (stop, shutdown) = oneshot::channel();
        let (updates, changes) = registration_channel();
        let state = Arc::new(StdMutex::new(SupplierTransportSnapshot::default()));
        let task = tokio::spawn(run_supplier_agent(config, shutdown, changes, state.clone()));
        Agent {
            stop: Some(stop),
            task,
            _updates: updates,
            state,
        }
    }

    async fn state(client: &Client, base: &str) -> Value {
        control(client, base, "state", Value::Null).await
    }

    async fn fault(client: &Client, base: &str, case: Case) -> Value {
        let mut body = json!({"leg":case.leg,"direction":case.direction});
        match case.fault {
            Fault::None => {}
            Fault::Slow => {
                body["bytes_per_second"] = json!(256 * 1024);
                body["delay_ms"] = json!(1);
            }
            Fault::Crawl => {
                body["bytes_per_second"] = json!(24 * 1024);
            }
            Fault::Loss => {
                body["loss_every"] = json!(19);
                body["reorder_every"] = json!(13);
            }
            Fault::Pause => {
                body["pause_ms"] = json!(2200);
            }
            Fault::Reset | Fault::PartialResponse | Fault::PartialUpload => {
                body["cut"] = json!(true);
            }
        }
        control(client, base, "fault", body).await
    }

    async fn wait_for_bytes(client: &Client, base: &str, case: Case, before: i64) {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let now = state(client, base).await["links"][case.leg][case.direction]["bytes"]
                    .as_i64()
                    .unwrap();
                if now >= before + 64 * 1024 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("fault did not reach the intended partial-message boundary");
    }

    async fn clear_fault(client: &Client, base: &str, case: Case) {
        control(
            client,
            base,
            "fault",
            json!({"leg":case.leg,"direction":case.direction}),
        )
        .await;
    }

    async fn next_event(receiver: &mut PlatformDuplexReceiver) -> Value {
        let wait = if std::env::var("CONST_TRANSPORT_E2E_MODE").as_deref() == Ok("large") {
            Duration::from_secs(300)
        } else { WAIT };
        match tokio::time::timeout(wait, receiver.next())
            .await
            .expect("response stalled")
            .expect("response closed")
            .expect("transport failed")
        {
            PlatformDuplexFrame::Text(text) => serde_json::from_str(&text).unwrap(),
            _ => panic!("unexpected non-text response"),
        }
    }
    fn assert_event(actual: &Value, expected: &Value) {
        // Production adds turn metadata. The original event must be preserved.
        for (key, value) in expected.as_object().unwrap() {
            assert!(
                actual.get(key) == Some(value),
                "response field {key} was lost, duplicated, reordered, or corrupted ({})",
                actual["type"]
            );
        }
    }

    async fn wait_for_registration(client: &Client, base: &str, suppliers: usize) {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if state(client, base).await["nodes"]
                    .as_array()
                    .is_some_and(|nodes| nodes.len() == suppliers)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("supplier registration failed");
    }

    fn consumer_headers() -> reqwest::header::HeaderMap {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::AUTHORIZATION, "Bearer weak-consumer".parse().unwrap());
        headers
    }

    fn usage_endpoint(urls: &Value, transport: &str) -> Endpoint {
        Endpoint {
            server_id: String::new(), name: "weak-network-fixture".into(), enabled: true,
            base_url: urls["usage"]["base_url"].as_str().unwrap().into(),
            supplier_ws_url: urls["usage"]["websocket"].as_str().unwrap().into(),
            supplier_quic_url: if transport == "quic" {
                urls["usage"]["quic"].as_str().unwrap().into()
            } else { String::new() },
        }
    }

    async fn run_case(client: &Client, base: &str, case: Case) {
        let started = Instant::now();
        let urls = control(client, base, "reset", Value::Null).await;
        let mut upstream = Upstream::new().await;
        let mut agent = agent(&urls["supply"], case.supply, native_supplier(upstream.address));
        wait_for_registration(client, base, 1).await;
        assert!(
            agent
                .state
                .lock()
                .unwrap()
                .nodes
                .values()
                .any(|node| node.connected_transport == case.supply),
            "supplier did not use the requested transport"
        );
        let endpoint = usage_endpoint(&urls, case.usage);
        let pool = PlatformDuplexPool::default();
        let headers = consumer_headers();
        let open = || {
            open_platform_responses_duplex(
                &pool,
                &endpoint,
                Arc::new(StdMutex::new("weak-consumer".into())),
                Arc::new(Notify::new()),
                headers.clone(),
            )
        };
        let (session, transport) = open().await.expect("usage tunnel failed");
        assert_eq!(
            transport, case.usage,
            "the test silently fell back before fault injection"
        );
        let (mut sender, mut receiver) = session.split();
        if matches!(case.fault, Fault::PartialUpload) {
            control(
                client,
                base,
                "fault",
                json!({"leg":case.leg,"direction":case.direction,"bytes_per_second":32*1024}),
            )
            .await;
            let before = state(client, base).await["links"][case.leg][case.direction]["bytes"]
                .as_i64()
                .unwrap();
            let upload = tokio::spawn(async move {
                let result = sender
                    .send(PlatformDuplexFrame::Text(request(0, true).to_string()))
                    .await;
                (sender, result)
            });
            wait_for_bytes(client, base, case, before).await;
            let previous_registration = agent
                .state
                .lock()
                .unwrap()
                .nodes
                .values()
                .map(|node| node.last_register_ack_unix)
                .max()
                .unwrap_or_default();
            assert_eq!(
                upstream.count.load(Ordering::SeqCst),
                0,
                "a partial request executed"
            );
            assert!(
                fault(client, base, case).await["cut_connections"]
                    .as_u64()
                    .unwrap()
                    > 0
            );
            // A partial upload is not permission to execute again. Model a caller
            // cancelling that ambiguous turn, then making an explicit new request.
            // The first-frame expiry itself is covered by the Go virtual-clock test.
            let (old_sender, _) = tokio::time::timeout(Duration::from_secs(5), upload)
                .await
                .unwrap()
                .unwrap();
            drop(old_sender);
            drop(receiver);
            clear_fault(client, base, case).await;
            if case.leg == "supply" {
                // With only a WS candidate, the real agent has a reconnect
                // backoff. A new call before its next registration is a routing
                // rejection, not a failed replay of the abandoned upload.
                tokio::time::timeout(Duration::from_secs(15), async {
                    loop {
                        if agent
                            .state
                            .lock()
                            .unwrap()
                            .nodes
                            .values()
                            .any(|node| node.last_register_ack_unix > previous_registration)
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                })
                .await
                .expect("supplier did not register again after the partial upload");
            }
            let (new, _) = open().await.unwrap();
            (sender, receiver) = new.split();
            assert_eq!(
                upstream.count.load(Ordering::SeqCst),
                0,
                "reconnect replayed an incomplete request"
            );
        } else if !matches!(case.fault, Fault::Reset | Fault::PartialResponse) {
            fault(client, base, case).await;
        }
        // Turn 0: large coding history. Turn 1: same conversation after recovery.
        // Turn 2: a new conversation on the same pool; neither may be poisoned.
        for turn in 0..3 {
            if turn > 0 && matches!(case.fault, Fault::Pause) {
                fault(client, base, case).await;
            }
            if turn == 2 {
                let (next, _) = open().await.unwrap();
                (sender, receiver) = next.split();
            }
            let expected = request(turn, turn == 0);
            let encoded = expected.to_string();
            if turn == 0 && std::env::var("CONST_TRANSPORT_E2E_MODE").as_deref() == Ok("large") {
                assert!(encoded.len() > 64 * 1024 * 1024);
            }
            let send = sender.send(PlatformDuplexFrame::Text(encoded));
            let upload = async {
                // Debug Rust plus Go's race instrumentation parses a real
                // 65 MiB payload at each boundary; this is not a network SLA.
                let wait = if std::env::var("CONST_TRANSPORT_E2E_MODE").as_deref() == Ok("large") {
                    Duration::from_secs(300)
                } else {
                    WAIT
                };
                let call = tokio::time::timeout(wait, async {
                    tokio::select! {
                        call=upstream.calls.recv()=>call.expect("upstream fixture stopped"),
                        error=receiver.next()=>panic!("platform replied before upstream execution: {error:?}"),
                    }
                }).await.expect("request never reached upstream");
                for key in [
                    "model",
                    "instructions",
                    "tools",
                    "input",
                    "previous_response_id",
                ] {
                    assert!(
                        call.body[key] == expected[key],
                        "request field {key} corrupted"
                    );
                }
                call
            };
            let (sent, call) = tokio::join!(send, upload);
            sent.expect("request upload failed");
            call.start.send(()).unwrap();
            let expected_events = events(turn, turn == 0);
            assert_event(&next_event(&mut receiver).await, &expected_events[0]);
            if matches!(case.fault, Fault::Reset) {
                let result = fault(client, base, case).await;
                assert!(
                    result["cut_connections"].as_u64().unwrap() > 0,
                    "reset did not hit a live connection"
                );
            }
            if turn == 0 && matches!(case.fault, Fault::PartialResponse) {
                control(
                    client,
                    base,
                    "fault",
                    json!({"leg":case.leg,"direction":case.direction,"bytes_per_second":32*1024}),
                )
                .await;
                let before = state(client, base).await["links"][case.leg][case.direction]["bytes"]
                    .as_i64()
                    .unwrap();
                call.rest.send(()).unwrap();
                wait_for_bytes(client, base, case, before).await;
                assert!(
                    fault(client, base, case).await["cut_connections"]
                        .as_u64()
                        .unwrap()
                        > 0
                );
                clear_fault(client, base, case).await;
            } else {
                call.rest.send(()).unwrap();
            }
            for event in &expected_events[1..] {
                assert_event(&next_event(&mut receiver).await, event);
            }
            assert_eq!(
                upstream.count.load(Ordering::SeqCst),
                turn + 1,
                "network recovery re-executed upstream"
            );
            if turn == 0 && matches!(case.fault, Fault::Crawl) {
                assert!(
                    started.elapsed() > Duration::from_secs(30),
                    "slow upload did not cross the former first-frame deadline"
                );
                clear_fault(client, base, case).await;
            }
        }
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let s = state(client, base).await;
                if s["usage"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|record| record["http_status"] == 200)
                    .count()
                    >= 3
                {
                    break s;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("settlement did not finish");
        let usage = result["usage"].as_array().unwrap();
        assert_eq!(
            usage
                .iter()
                .filter(|record| record["http_status"] == 200)
                .count(),
            3,
            "duplicate settlement"
        );
        for record in usage {
            if matches!(case.fault, Fault::PartialUpload) && record["http_status"] != 200 {
                assert_eq!(record["charged"], 0.0, "incomplete upload was billed");
                continue;
            }
            assert_eq!(record["http_status"], 200, "failed settlement: {record}");
            assert_eq!(record["input_tokens"], 128);
            assert_eq!(record["output_tokens"], 64);
        }
        if matches!(case.fault, Fault::Loss) {
            let direction = &result["links"][case.leg][case.direction];
            assert!(
                direction["dropped"].as_i64().unwrap() > 0
                    && direction["reordered"].as_i64().unwrap() > 0,
                "UDP faults were not exercised"
            );
        }
        drop(sender);
        drop(receiver);
        let _ = agent.stop.take().unwrap().send(());
        tokio::time::timeout(Duration::from_secs(5), &mut agent.task)
            .await
            .expect("supplier did not stop")
            .unwrap();
        println!(
            "PASS {case:?} elapsed_ms={} executions=3 settlements=3",
            started.elapsed().as_millis()
        );
    }

    async fn adapter_turn(sender: &mut PlatformDuplexSender, receiver: &mut PlatformDuplexReceiver, frame: Value) -> Value {
        sender.send(PlatformDuplexFrame::Text(frame.to_string())).await.unwrap();
        loop {
            let event = next_event(receiver).await;
            if matches!(event["type"].as_str(), Some("response.completed" | "response.failed" | "response.incomplete" | "response.cancelled" | "error")) {
                return event;
            }
        }
    }

    async fn run_http_responses(client: &Client, base: &str) {
        use warp::Filter;

        let urls = control(client, base, "reset", Value::Null).await;
        let calls = Arc::new(StdMutex::new(Vec::new()));
        let recorded = calls.clone();
        let route = warp::post().and(warp::path!("v1" / "responses")).and(warp::body::json())
            .map(move |body: Value| {
                let mut calls = recorded.lock().unwrap();
                calls.push(body);
                let number = calls.len();
                if matches!(number, 4 | 5) {
                    let event = json!({"type":"error","x_fixture_event":number,
                        "error":{"code":429,"message":"rate limit exceeded"}});
                    return warp::reply::with_header(format!("data: {event}\n\n"), "content-type", "text/event-stream");
                }
                let output = if number == 1 {
                    json!([{"type":"function_call","call_id":"call-weather","name":"weather","arguments":"{}"}])
                } else { json!([]) };
                let mut event = json!({"x_fixture_event":number,
                    "response":{"id":format!("resp-http-{number}"),"object":"response","status":"completed",
                    "store":calls.last().unwrap()["store"],"model":MODEL,"output":output,
                    "usage":{"input_tokens":11,"output_tokens":2,"total_tokens":13}}});
                if number > 1 { event["type"] = "response.completed".into(); }
                warp::reply::with_header(format!("event: response.completed\ndata: {event}\n\n"), "content-type", "text/event-stream")
            });
        let (address, server) = crate::bind_ephemeral!(route, ([127, 0, 0, 1], 0));
        let task = tokio::spawn(server);
        let mut supplier = native_supplier(address);
        supplier.detection_checks.clear();
        let _agent = agent(&urls["supply"], "websocket", supplier);
        wait_for_registration(client, base, 1).await;
        let pool = PlatformDuplexPool::default();
        let (session, _) = open_platform_responses_duplex(&pool, &usage_endpoint(&urls, "websocket"),
            Arc::new(StdMutex::new("weak-consumer".into())), Arc::new(Notify::new()), consumer_headers()).await.unwrap();
        let (mut sender, mut receiver) = session.split();
        let tools = json!([{"type":"function","name":"weather","parameters":{"type":"object","properties":{}}}]);
        let input = json!([{"role":"user","content":"weather"}]);
        let first = adapter_turn(&mut sender, &mut receiver, json!({"type":"response.create","model":MODEL,
            "store":false,"input":input,"tools":tools,"x_fixture_request":"keep"})).await;
        assert_eq!(first["x_fixture_event"], 1, "{first}");
        let tool_output = json!({"type":"function_call_output","call_id":"call-weather","output":"sunny"});
        let second = adapter_turn(&mut sender, &mut receiver, json!({"type":"response.create","model":MODEL,
            "previous_response_id":first["response"]["id"],"input":[tool_output],"tools":tools,"store":true})).await;
        assert_eq!(second["x_fixture_event"], 2, "{second}");
        let delta = json!([{"role":"user","content":"next"}]);
        let third = adapter_turn(&mut sender, &mut receiver, json!({"type":"response.create","model":MODEL,
            "previous_response_id":second["response"]["id"],"input":delta})).await;
        assert_eq!(third["x_fixture_event"], 3, "{third}");
        let limited = adapter_turn(&mut sender, &mut receiver, json!({"type":"response.create",
            "model":MODEL,"input":"rate limit fixture"})).await;
        assert_eq!(limited["type"], "error", "{limited}");
        assert_eq!(limited["status"], 429, "{limited}");
        assert_eq!(limited["error"]["code"], 429);
        assert_eq!(limited["x_fixture_event"], 5);
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 5);
        assert_eq!(calls[3], calls[4], "exactly one supplier retry");
        assert_eq!(calls[0]["input"], input);
        assert_eq!(calls[0]["tools"], tools);
        assert_eq!(calls[0]["x_fixture_request"], "keep");
        assert_eq!(calls[1]["input"], json!([input[0], first["response"]["output"][0], tool_output]));
        assert!(calls[1].get("previous_response_id").is_none());
        assert_eq!(calls[2]["previous_response_id"], second["response"]["id"]);
        assert_eq!(calls[2]["input"], delta);
        assert_eq!(second["response"]["usage"]["input_tokens"], 11);
        task.abort();
        println!("PASS Responses WS through Go to HTTP/SSE: native fields, tool call/result, stored parent, usage and in-stream 429");
    }

    fn neon_api_supplier(address: SocketAddr) -> SupplierConfig {
        use crate::source_driver::SourceDriverId;
        const NEON: &str = "gemini-4-neon";
        let mut supplier = native_supplier(address);
        supplier.source_driver = SourceDriverId::GeminiApi;
        supplier.default_target = crate::source_driver::source_driver(supplier.source_driver).unwrap().default_target.clone();
        supplier.api_format = "gemini_native".into();
        supplier.upstream_base_url = format!("http://{address}");
        supplier.surface_bindings = crate::source_driver_surface_bindings(supplier.source_driver, &supplier.upstream_base_url);
        supplier.detection_checks.clear();
        supplier.capability_profiles[0].protocol = supplier.api_format.clone();
        supplier.capability_profiles[0].model_pattern = NEON.into();
        supplier.models = vec![NEON.into()];
        supplier.public_model = NEON.into();
        supplier.upstream_model = NEON.into();
        supplier
    }

    async fn run_gemini_api(client: &Client, base: &str) {
        use warp::Filter;

        const NEON: &str = "gemini-4-neon";
        let urls = control(client, base, "reset", Value::Null).await;
        let calls = Arc::new(StdMutex::new(Vec::new()));
        let recorded = calls.clone();
        let route = warp::post().and(warp::path::full()).and(warp::body::json())
            .map(move |path: warp::path::FullPath, body: Value| {
                recorded.lock().unwrap().push((path.as_str().to_owned(), body));
                // Gemini can omit responseId. Both turns must still have distinct Responses IDs.
                let event = json!({"modelVersion":NEON,"candidates":[{"content":{"role":"model",
                    "parts":[{"text":"Gemini answer"}]},"finishReason":"STOP"}],
                    "usageMetadata":{"promptTokenCount":12,"candidatesTokenCount":2,"totalTokenCount":14}});
                warp::reply::with_header(format!("data: {event}\n\n"), "content-type", "text/event-stream")
            });
        let (address, server) = crate::bind_ephemeral!(route, ([127, 0, 0, 1], 0));
        let task = tokio::spawn(server);
        let mut supplier = neon_api_supplier(address);
        supplier.price_ratio = 1.2;
        let mut cfg = crate::default_config();
        cfg.api_key = "desktop-fixture".into();
        cfg.account_device_api_key = "weak-consumer".into();
        cfg.channels.clear();
        cfg.endpoints = vec![usage_endpoint(&urls, "websocket")];
        cfg.allow_model_substitution = false;
        cfg.max_input_price_usd_per_1m = crate::local_pricing::normalize_max_input_price_usd(Some(1.0 / 7.0)).unwrap();
        let shared = Arc::new(crate::proxy::ProxyShared::from_config(cfg, client.clone()));
        *shared.platform_access_token.lock().unwrap() = "weak-consumer".into();
        let proxy = crate::proxy_routes(shared.clone());
        let mapping = crate::tool_model_mapping::encode(&crate::tool_model_mapping::ModelMap::from([
            ("main".into(), NEON.into()),
        ])).unwrap();
        let desktop = || warp::test::request().method("POST").path("/tools/claude-desktop/anthropic/v1/messages")
            .header("x-api-key","desktop-fixture").header(crate::tool_model_mapping::HEADER, &mapping)
            .header("accept-language", "en-US")
            .header("user-agent","claude-cli/2.1.354")
            .json(&json!({"model":"const-claude-main","max_tokens":64,"stream":true,
                "messages":[{"role":"user","content":"Hello"}]}));
        let absent = desktop().reply(&proxy).await;
        assert_eq!(absent.status(), 503);
        assert_eq!(absent.headers()["x-const-error-code"], "no_supplier_route");
        let _agent = agent(&urls["supply"], "websocket", supplier);
        wait_for_registration(client, base, 1).await;
        crate::native_i18n::set_display_language("zh-CN");
        let capped = desktop().reply(&proxy).await;
        crate::native_i18n::set_display_language("en-US");
        let capped_en = desktop().reply(&proxy).await;
        crate::native_i18n::set_display_language("");
        assert_eq!(capped.status(), 422, "Neon price limit: {}", String::from_utf8_lossy(capped.body()));
        assert_eq!(capped.headers()["x-const-error-code"], "input_price_limit_exceeded");
        assert!(capped.headers()["x-const-lowest-input-price-usd"].to_str().unwrap().parse::<f64>().unwrap() > 1.0 / 7.0);
        let failure: Value = serde_json::from_slice(capped.body()).unwrap();
        assert_eq!(failure["error"]["type"], "invalid_request_error");
        let message = failure["error"]["message"].as_str().unwrap();
        assert!(message.contains(NEON) && message.contains("input_price_limit_exceeded"));
        assert!(message.contains("上限 ¥1。") && !message.contains('$'), "{message}");
        assert_eq!(capped_en.status(), 422);
        let failure_en: Value = serde_json::from_slice(capped_en.body()).unwrap();
        let message_en = failure_en["error"]["message"].as_str().unwrap();
        assert!(message_en.contains("$0.142857") && !message_en.contains('¥'), "{message_en}");
        assert!(calls.lock().unwrap().is_empty(), "capped model reached the upstream");
        println!("PASS Claude Desktop Neon: 503 when absent, localized CNY/USD 422 when only 1.2x is available, zero dispatches");
        // Exercise the live settings and real proxy on one socket. An over-limit
        // continuation must not consume its parent or close the session.
        shared.live_config.lock().unwrap().max_input_price_usd_per_1m = Some(10.0);
        let mut ws = warp::test::ws().path("/v1/responses")
            .header("authorization", "Bearer desktop-fixture")
            .handshake(proxy).await.unwrap();
        let mut frame = json!({"type":"response.create","model":NEON,"input":"first turn"});
        let mut ids = Vec::new();
        for turn in 0..3 {
            if turn == 2 {
                shared.live_config.lock().unwrap().max_input_price_usd_per_1m = None;
            }
            ws.send_text(frame.to_string()).await;
            let event = loop {
                let msg = tokio::time::timeout(Duration::from_secs(10), ws.recv()).await.unwrap().unwrap();
                let event: Value = serde_json::from_str(msg.to_str().unwrap()).unwrap();
                match event["type"].as_str() {
                    Some("response.created") if turn == 0 => {
                        shared.live_config.lock().unwrap().max_input_price_usd_per_1m = Some(0.0);
                    }
                    Some("response.completed" | "response.failed" | "error") => break event,
                    _ => {}
                }
            };
            if turn == 1 {
                assert_eq!(event["status"], 422);
                assert_eq!(event["error"]["code"], "input_price_limit_exceeded");
                assert_eq!(calls.lock().unwrap().len(), 1);
                continue;
            }
            assert_eq!(event["type"], "response.completed");
            let response = &event["response"];
            assert_eq!(response["usage"]["input_tokens"], 12);
            ids.push(response["id"].as_str().unwrap().to_owned());
            frame = json!({"type":"response.create","model":NEON,"previous_response_id":response["id"],"input":"second turn"});
        }
        assert_ne!(ids[0], ids[1]);
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|(path, _)| path.ends_with("/models/gemini-4-neon:streamGenerateContent")));
        let contents = calls[1].1["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 3);
        assert_eq!(contents[0]["parts"][0]["text"], "first turn");
        assert_eq!(contents[1]["parts"][0]["text"], "Gemini answer");
        assert_eq!(contents[2]["parts"][0]["text"], "second turn");
        task.abort();
        println!("PASS Responses WS through Go to Gemini API: cap changed and cleared, two executions, exact history");
    }

    // Use the same Antigravity adapter and desktop session on both sides
    // of a live reorder. Only the first turn should produce a market bill.
    async fn run_market_priority(client: &Client, base: &str, home: &std::path::Path, mut channel: ChannelConfig) {
        use warp::Filter;

        let urls = control(client, base, "reset", Value::Null).await;
        let mut cfg = crate::default_config();
        cfg.api_key = "desktop-fixture".into();
        cfg.account_device_api_key = "weak-consumer".into();
        cfg.max_input_price_usd_per_1m = crate::local_pricing::normalize_max_input_price_usd(Some(1.0 / 7.0)).unwrap();
        cfg.allow_model_substitution = false;
        let id = uuid::Uuid::new_v4().to_string();
        channel.id = id.clone();
        channel.enabled = true;
        channel.share_enabled = true;
        channel.price_ratio = 0.02;
        let own = crate::supplier_from_channel(&channel);
        channel.v2.local_priority = Some(3);
        cfg.channels = vec![channel];
        cfg.platform_priority = Some(2);
        cfg.prefer_local_supply = true;
        cfg.platform_supply_enabled = true;
        cfg.endpoints = vec![usage_endpoint(&urls, "websocket")];
        let _own = agent_with_identity(
            &urls["supply"], "websocket", own, cfg.client_id.clone(), &cfg.account_device_api_key,
        );
        wait_for_registration(client, base, 1).await;
        let shared = Arc::new(crate::proxy::ProxyShared::from_config(cfg, client.clone()));
        let proxy = warp::method().and(warp::path::full()).and(crate::proxy::optional_raw_query())
            .and(warp::header::headers_cloned()).and(warp::body::bytes())
            .and(crate::proxy::with_shared(shared.clone())).and_then(crate::proxy::proxy_request);
        let mapping = crate::tool_model_mapping::encode(&crate::tool_model_mapping::ModelMap::from([
            ("main".into(), "gemini-4-neon".into()),
        ])).unwrap();
        let prompt_count = || std::fs::read_to_string(home.join("fixture-methods")).unwrap()
            .lines().filter(|line| *line == "session/prompt").count();
        let before = prompt_count();
        for (rank, ingress, count) in [(2, "supplier_agent", 1), (4, "local_proxy", 2)] {
            shared.live_config.lock().unwrap().platform_priority = Some(rank);
            let response = warp::test::request().method("POST").path("/tools/claude-desktop/anthropic/v1/messages")
                .header("x-api-key","desktop-fixture").header(crate::tool_model_mapping::HEADER, &mapping)
                .header("user-agent","claude-cli/2.1.354").header("x-claude-code-session-id", "market-priority")
                .json(&json!({"model":"const-claude-main","max_tokens":64,"stream":true,"output_config":{"effort":"low"},
                    "messages":[{"role":"user","content":format!("turn {count} verify-depth=gemini-4-neon:low")}]}))
                .reply(&proxy).await;
            assert_eq!(response.status(), 200, "Neon market rank {rank}: {}", String::from_utf8_lossy(response.body()));
            assert!(String::from_utf8_lossy(response.body()).contains("message_stop"));
            assert!(!response.headers().contains_key("x-const-api-market-tried-units"));
            assert_eq!(prompt_count(), before + count);
            let rows = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let rows = read_subscription_usage_records(50, None).unwrap().into_iter()
                        .filter(|row| row["channel_id"] == id).collect::<Vec<_>>();
                    if rows.len() >= count {
                        break rows;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }).await.expect("Antigravity channel log after the last SSE frame");
            assert_eq!(rows.len(), count);
            assert_eq!(rows[0]["ingress"], ingress, "Neon market rank {rank}");
        }
        let records = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let s = state(client, base).await;
                if s["ledger"].as_array().is_some_and(|rows| !rows.is_empty())
                    && s["usage"].as_array().is_some_and(|rows| !rows.is_empty()) {
                    break s;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }).await.expect("market call should produce usage and a bill");
        assert_eq!(records["ledger"].as_array().unwrap().len(), 1);
        assert_eq!(records["usage"].as_array().unwrap().len(), 1);
        let bill = &records["ledger"][0];
        assert_eq!(bill["request_id"], records["usage"][0]["request_id"]);
        assert_eq!(bill["channel_id"], id);
        assert_eq!(bill["price_ratio"], 0.02);
        assert!(bill["charged_usd"].as_f64().unwrap() > 0.0);
        println!("PASS Claude Desktop Neon ACP: own 0.02x market then local, two executions, two channel logs, one usage and one bill");
    }

    async fn run_acp(client: &Client, base: &str, home: &std::path::Path) {
        const NEON: &str = "gemini-4-neon";
        let urls = control(client, base, "reset", Value::Null).await;
        let mut sol = Upstream::with_initial_overload(true).await;
        let _sol_agent = agent(&urls["supply"], "websocket", native_supplier(sol.address));
        wait_for_registration(client, base, 1).await;
        let endpoint = usage_endpoint(&urls, "websocket");
        let pool = PlatformDuplexPool::default();
        let open = |id: &'static str| {
            let mut headers = consumer_headers();
            headers.insert("session_id", reqwest::header::HeaderValue::from_static(id));
            headers.insert("x-const-api-allow-model-substitution", "1".parse().unwrap());
            open_platform_responses_duplex(&pool, &endpoint, Arc::new(StdMutex::new("weak-consumer".into())),
                Arc::new(Notify::new()), headers)
        };
        let prompt = |marker: &str| json!({"type":"response.create",
            "instructions":"caller-only fixture system", "reasoning":{"effort":"low"},
            "input":[
                {"role":"developer","content":"caller-only fixture first developer"},
                {"role":"developer","content":"caller-only fixture second developer"},
                {"role":"user","content":format!("{marker} verify-depth={NEON}:low")}
            ]});
        let switched = json!({"type":"response.create", "model":NEON, "reasoning":{"effort":"low"},
            "input":[{"role":"user","content":"original visible question"},
                {"type":"reasoning","summary":[],"encrypted_content":"opaque-fixture-reasoning"},
                {"role":"assistant","content":"original visible answer"},
                {"role":"user","content":format!("verify-switched-history verify-depth={NEON}:low")}]});
        {
            let (session, _) = open("fixture-substitution-control").await.unwrap();
            let (mut sender, mut receiver) = session.split();
            let (event, ()) = tokio::join!(adapter_turn(&mut sender, &mut receiver, switched.clone()), async {
                let call = tokio::time::timeout(WAIT, sol.calls.recv()).await
                    .expect("Sol should receive the generation").expect("Sol upstream closed");
                assert_eq!(call.body["model"], MODEL);
                assert_eq!(call.body["input"], switched["input"]);
                call.start.send(()).unwrap();
                call.rest.send(()).unwrap();
            });
            assert_eq!(event["response"]["model"], MODEL, "Sol must be an eligible substitute: {event}");
            assert_eq!(sol.count.load(Ordering::SeqCst), 2, "one retry on the bound supplier");
        }
        let mut channel = crate::antigravity_cli::platform_fixture_channel(home);
        channel.models = vec![NEON.into()];
        channel.price_ratio = 0.02;
        let cheap_id = channel.id.clone();
        let mut supplier = crate::supplier_from_channel(&channel);
        supplier.enabled = true;
        supplier.public_model = NEON.into();
        supplier.upstream_model = NEON.into();
        let _agent = agent(&urls["supply"], "websocket", supplier);
        wait_for_registration(client, base, 2).await;
        let (session, transport) = open("fixture-neon-conversation").await.unwrap();
        assert_eq!(transport, "websocket");
        let (mut sender, mut receiver) = session.split();
        let warmup = adapter_turn(&mut sender, &mut receiver, json!({"type":"response.create",
            "model":NEON, "generate":false})).await;
        assert_eq!(warmup["type"], "response.completed", "{warmup}");
        let trace = home.join("fixture-methods");
        let methods = || std::fs::read_to_string(&trace).unwrap_or_default();
        assert!(!methods().contains("session/prompt"));
        let mut parent = warmup["response"]["id"].clone();
        for (index, input) in ["first-user-marker", "verify-delta"].into_iter().enumerate() {
            let mut frame = prompt(input);
            frame["previous_response_id"] = parent.clone();
            if index == 0 { frame["model"] = NEON.into(); }
            let event = adapter_turn(&mut sender, &mut receiver, frame).await;
            assert_eq!(event["type"], "response.completed", "{event}");
            let response = &event["response"];
            assert!(response["id"].is_string());
            assert_ne!(response["id"], parent);
            assert!(response["output"].to_string().contains("hello world"), "{response}");
            assert_eq!(response["usage"]["input_tokens"], 23);
            assert_eq!(response["usage"]["input_tokens_details"]["cached_tokens"], 3);
            parent = response["id"].clone();
        }
        let trace = methods();
        for (method, expected) in [("initialize",1), ("session/new",1), ("session/resume",0), ("session/prompt",2)] {
            assert_eq!(trace.lines().filter(|line| *line == method).count(), expected, "{trace}");
        }
        let records = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let s = state(client, base).await;
                if s["usage"].as_array().is_some_and(|rows| rows.len() >= 3) { break s; }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }).await.expect("the Sol control and both ACP turns must settle");
        let rows = records["usage"].as_array().unwrap();
        assert_eq!(rows.len(), 3, "warmup was billed or a turn settled twice");
        let control = rows.iter().find(|row| row["upstream_model"] == MODEL).expect("Sol usage");
        assert_eq!(control["model"], NEON);
        assert_eq!(control["route_reason"], "model_substitution");
        let neon: Vec<_> = rows.iter().filter(|row| row["upstream_model"] == NEON).collect();
        assert_eq!(neon.len(), 2);
        for row in neon {
            assert_eq!(row["http_status"], 200);
            assert_eq!(row["model"], NEON);
            assert_eq!(row["input_tokens"], 23);
            assert_eq!(row["cache_read_tokens"], 3);
        }
        let unknown = adapter_turn(&mut sender, &mut receiver, json!({"type":"response.create","model":NEON,
            "previous_response_id":"resp-outside-this-connection","input":"unreachable"})).await;
        assert_eq!(unknown["error"]["code"], "previous_response_not_found", "{unknown}");
        assert_eq!(methods(), trace);

        // A Responses caller sends only the tool result and the parent response
        // ID on its next turn. The original call must survive both the catalog
        // handoff and the platform's reconstruction of that conversation.
        let tool_help = "synthetic tool option ".repeat(1200);
        let mut tools: Vec<_> = (0..115).map(|i| json!({"type":"function",
            "name":format!("extension_{i}"),"description":tool_help,"parameters":{"type":"object"}})).collect();
        for (name, key) in [("Read", "file_path"), ("Bash", "command")] {
            tools.push(json!({"type":"function","name":name,"description":format!("Instructions for {name}"),
                "parameters":{"type":"object","properties":{(key):{"type":"string"}},"required":[key]}}));
        }
        let mut request = prompt("fixture-catalog Read");
        request["model"] = NEON.into();
        // Exceeds Neon's window on the incoming wire. agy omits the caller
        // instructions and exposes the large catalog through one MCP function.
        request["instructions"] = "caller-only fixture system ".repeat(80_000).into();
        request["tools"] = tools.into();
        let event = adapter_turn(&mut sender, &mut receiver, request.clone()).await;
        assert_eq!(event["type"], "response.completed", "{event}");
        let response = &event["response"];
        let call = response["output"].as_array().unwrap().iter()
            .find(|item| item["type"] == "function_call").expect("caller tool missing");
        assert_eq!(call["name"], "Read");
        assert_eq!(serde_json::from_str::<Value>(call["arguments"].as_str().unwrap()).unwrap(),
            json!({"file_path":"caller/file.txt"}));
        let call_id = call["call_id"].as_str().filter(|id| !id.is_empty()).unwrap();
        request["previous_response_id"] = response["id"].clone();
        request["input"] = json!([{"type":"function_call_output","call_id":call_id,
            "output":format!("client-result-fixture verify-original-Read verify-depth={NEON}:low")}]);
        let result = adapter_turn(&mut sender, &mut receiver, request).await;
        assert_eq!(result["type"], "response.completed", "{result}");
        assert!(result["response"]["output"].to_string().contains("hello world"), "{result}");
        println!("PASS oversized caller instructions and 117 tools through Responses WS, Go and ACP: original Read call and result ID");

        {
            let (session, _) = open("fixture-model-switch-with-history").await.unwrap();
            let (mut sender, mut receiver) = session.split();
            let event = adapter_turn(&mut sender, &mut receiver, switched).await;
            assert_eq!(event["type"], "response.completed", "{event}");
            assert_eq!(event["response"]["model"], NEON);
            assert_eq!(methods().lines().filter(|line| *line == "session/prompt").count(), 5);
        }
        // Change the supplier's local policy after the platform socket opened.
        // The next turn observes the saved choice even with the original channel snapshot.
        let supplier_state = {
            let mut cfg = crate::default_config();
            cfg.configure_search_skill = false;
            channel.enabled = true;
            channel.share_enabled = true;
            cfg.channels = vec![channel];
            let path = home.join("acp-channel-config.json");
            crate::write_config_to_path(&path, &cfg).unwrap();
            let state = crate::runtime::load_or_create_runtime_state(path).unwrap();
            for (forward, marker) in [(true, "verify-system-prefix"), (false, "fixture-disabled-system")] {
                crate::config::commit_config_update(&state.config_path, &state.proxy_config, |cfg| {
                    cfg.channels[0].subscription.agy_forward_system = Some(forward);
                    Ok(())
                }).unwrap();
                let event = adapter_turn(&mut sender, &mut receiver, json!({
                    "type":"response.create", "model":NEON, "reasoning":{"effort":"low"},
                    "instructions":"fixture instruction A", "input":[
                        {"role":"developer","content":"fixture instruction B"},
                        {"role":"user","content":format!("{marker} verify-depth={NEON}:low")}
                    ]
                })).await;
                assert_eq!(event["type"], "response.completed", "channel opt-in={forward}: {event}");
            }
            println!("PASS Antigravity channel prompt settings on the same platform WebSocket");
            state
        };
        // Codex can retry an initial HTTP 503 even with no supplier attempts.
        // Exercise the HTTP entry and its own preflight with the switch off.
        let http = client.post(format!("{}/v1/responses", endpoint.base_url))
            .bearer_auth("weak-consumer")
            .header("x-const-api-model-route-mode", "exact-only")
            .header("x-const-stream-id", "fixture-neon-large-off-http")
            .json(&json!({"model":NEON, "stream":true, "reasoning":{"effort":"low"},
                "instructions":"caller-only fixture system ".repeat(70_000),
                "input":[
                    {"role":"user","content":format!("seed-start {} seed-middle {} seed-end","a".repeat(1_064_000),"b".repeat(1_064_000))},
                    {"type":"reasoning","summary":[],"encrypted_content":"x".repeat(1_450_000)},
                    {"type":"custom_tool_call","call_id":"call_old","name":"old_tool","input":"earlier input"},
                    {"type":"custom_tool_call_output","call_id":"call_old","output":"earlier result"},
                    {"role":"user","content":format!("verify-whole-history HTTP fixture verify-depth={NEON}:low")}
                ]}))
            .send().await.unwrap();
        assert_eq!(http.status(), reqwest::StatusCode::OK);
        let sse = http.text().await.unwrap();
        assert!(sse.contains("response.completed") && sse.contains("hello world"), "incomplete Neon HTTP response");
        println!("PASS long Responses HTTP history through Go to Neon ACP: cold history survived, caller instructions omitted");
        let prompts_after_success = methods();
        let excess = json!({"model":NEON,"stream":true,"input":"x".repeat(4_250_000)});
        let preview = client.post(format!("{}/api/supplier/route/plan",endpoint.base_url))
            .bearer_auth("weak-consumer").header("x-const-api-model-route-mode","exact-only")
            .json(&json!({"model":NEON,"path":"/v1/responses","stream":true,"body":excess})).send().await.unwrap()
            .error_for_status().unwrap().json::<Value>().await.unwrap();
        assert_eq!(preview["data"]["selected"],false);
        assert!(preview["data"]["candidates"].as_array().unwrap().iter().any(|c| c["filter_reason"]=="context_capacity_exceeded"));
        let rejected = client.post(format!("{}/v1/responses",endpoint.base_url)).bearer_auth("weak-consumer")
            .header("x-const-api-model-route-mode","exact-only").json(&excess).send().await.unwrap();
        assert_eq!(rejected.status(), reqwest::StatusCode::BAD_REQUEST);
        assert_eq!(rejected.headers()["x-const-error-code"],"context_length_exceeded");
        assert_eq!(rejected.headers()["x-const-api-upstream-attempts-used"],"0");
        let body = rejected.json::<Value>().await.unwrap();
        assert_eq!(body["error"]["code"], "context_length_exceeded");
        for (size, max_tokens, code) in [
            (4_250_000, 32_000, "context_length_exceeded"),
            (10, 1_100_000, "output_limit_exceeded"),
        ] {
            let rejected = client.post(format!("{}/anthropic/v1/messages?beta=true", endpoint.base_url))
                .bearer_auth("weak-consumer")
                .header("x-const-api-model-route-mode", "exact-only")
                .json(&json!({"model":NEON, "stream":true, "max_tokens":max_tokens,
                    "messages":[{"role":"user", "content":"x".repeat(size)}]}))
                .send().await.unwrap();
            assert_eq!(rejected.status(), reqwest::StatusCode::BAD_REQUEST);
            assert_eq!(rejected.headers()["x-const-error-code"], code);
            assert_eq!(rejected.headers()["x-const-api-upstream-attempts-used"], "0");
            let body = rejected.json::<Value>().await.unwrap();
            assert_eq!(body["error"]["type"], "invalid_request_error");
            let message = body["error"]["message"].as_str().unwrap();
            assert_eq!(message.contains("prompt is too long: "), size > 10);
            assert_eq!(message.contains("output token limit"), size == 10);
        }
        assert_eq!(methods(),prompts_after_success);
        println!("PASS Neon market preflight: only oversized history signals compaction; zero upstream dispatches");
        // Use the Desktop profile's actual URL and headers. Go must receive the
        // mapped target, including when cross-model fallback is disabled.
        {
            use warp::Filter;
            // Substitute only the public endpoint. Both clients, the Go platform
            // and the supplier's normal source selection and HTTP parser run.
            let queries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let observed = queries.clone();
            let mdn = warp::get().and(warp::path("search"))
                .and(warp::query::<std::collections::HashMap<String, String>>())
                .and(warp::header::headers_cloned())
                .map(move |params: std::collections::HashMap<String, String>, headers: warp::http::HeaderMap| {
                    assert!(matches!(params["q"].as_str(), "CONST fixture MDN" | "example search" | "first miss" | "both miss"));
                    assert_eq!(params["locale"], "en-US");
                    assert_eq!(params["size"], "5");
                    assert_eq!(params.len(), 3);
                    for private in ["authorization", "cookie", "x-api-key", "x-const-search", "x-claude-code-session-id"] {
                        assert!(!headers.contains_key(private));
                    }
                    let attempt = observed.fetch_add(1, Ordering::SeqCst);
                    if params["q"] == "both miss" || (params["q"] == "first miss" && attempt == 0) {
                        return warp::reply::json(&json!({"documents":[]}));
                    }
                    warp::reply::json(&json!({"documents":[{"mdn_url":"/en-US/docs/Fetch","title":"Fetch","summary":"fixture"}]}))
                });
            let (addr, serve) = crate::bind_ephemeral!(mdn, ([127, 0, 0, 1], 0));
            crate::web_search::FIXTURE_MDN.set(format!("http://{addr}/search")).unwrap();
            let mdn_task = tokio::spawn(serve);
            let mut cfg = crate::default_config();
            cfg.api_key = "desktop-fixture".into();
            cfg.configure_search_skill = false;
            cfg.account_device_api_key = "weak-consumer".into();
            cfg.channels.clear();
            cfg.endpoints = vec![endpoint.clone()];
            cfg.allow_model_substitution = false;
            let shared = Arc::new(crate::proxy::ProxyShared::from_config(cfg, client.clone()));
            let proxy = warp::method().and(warp::path::full()).and(crate::proxy::optional_raw_query())
                .and(warp::header::headers_cloned()).and(warp::body::bytes())
                .and(crate::proxy::with_shared(shared.clone())).and_then(crate::proxy::proxy_request);
            let map = crate::tool_model_mapping::ModelMap::from([("sonnet".into(), NEON.into())]);
            let header = crate::tool_model_mapping::encode(&map).unwrap();
            for stream in [false, true] {
                let mapped = warp::test::request().method("POST").path("/tools/claude-desktop/anthropic/v1/messages")
                    .header("x-api-key","desktop-fixture").header(crate::tool_model_mapping::HEADER, &header)
                    .header("user-agent","claude-cli/2.1.353").header("x-claude-code-session-id", "fixture-desktop")
                    .json(&json!({"model":"const-claude-sonnet","max_tokens":64,"stream":stream,"output_config":{"effort":"low"},
                        "messages":[{"role":"user","content":format!("verify-depth={NEON}:low")}]}))
                    .reply(&proxy).await;
                assert_eq!(mapped.status(), 200, "{}", String::from_utf8_lossy(mapped.body()));
                assert!(!mapped.headers().contains_key("x-const-search"));
                let search_request = || warp::test::request().method("POST").path(crate::web_search::SUPPLIER_PATH)
                    .header("x-api-key","desktop-fixture")
                    .json(&json!({"tool":"claude","query":"CONST fixture MDN","sources":"mdn","session":"fixture-desktop"}));
                let search = search_request().reply(&proxy).await;
                assert_eq!(search.status(),200, "no supplier search result (stream={stream})");
                let result: Value = serde_json::from_slice(search.body()).unwrap();
                assert_eq!(result["results"][0]["url"], "https://developer.mozilla.org/en-US/docs/Fetch");
                if stream {
                    // The ticket still has a use left. Turning off sharing must
                    // take effect before the supplier makes another HTTP request.
                    for enabled in [false, true] {
                        crate::config::commit_config_update(&supplier_state.config_path, &supplier_state.proxy_config, |cfg| {
                            cfg.channels[0].share_enabled = enabled;
                            Ok(())
                        }).unwrap();
                        if !enabled {
                            assert_eq!(search_request().reply(&proxy).await.status(), 503);
                        }
                    }
                    let events: Vec<Value> = std::str::from_utf8(mapped.body()).unwrap().lines()
                        .filter_map(|line| serde_json::from_str(line.strip_prefix("data:")?.trim()).ok()).collect();
                    assert!(events.iter().any(|e| e["type"] == "message_start" && e["message"]["model"] == NEON));
                    assert!(events.iter().any(|e| e["type"] == "message_stop"));
                } else {
                    let reply: Value = serde_json::from_slice(mapped.body()).unwrap();
                    assert_eq!(reply["model"], NEON);
                    let text: String = reply["content"].as_array().unwrap().iter().filter_map(|b| b["text"].as_str()).collect();
                    assert_eq!(text, "hello world");
                    assert!(reply["usage"]["input_tokens"].as_u64().is_some_and(|n| n > 0));
                }
            }
            println!("PASS buffered and streaming Desktop mapping and supplier search through the consumer proxy, real Go platform and Neon ACP supplier");

            let before_search = methods();
            queries.store(0, Ordering::SeqCst);
            let gemini = warp::test::request().method("POST")
                .path("/gemini/v1beta/models/gemini-4-neon:generateContent")
                .header("x-api-key", "desktop-fixture").header("user-agent", "GeminiCLI/0.1")
                .json(&json!({"systemInstruction":{"parts":[{"text":"caller-only fixture"}]},
                    "contents":[{"role":"user","parts":[{"text":"example search"}]}],
                    "tools":[{"googleSearch":{}}]})).reply(&proxy).await;
            assert_eq!(gemini.status(),200,"Gemini CLI helper rejected: {}",String::from_utf8_lossy(gemini.body()));
            let result:Value=serde_json::from_slice(gemini.body()).unwrap();
            assert_eq!(result["candidates"][0]["groundingMetadata"]["groundingChunks"][0]["web"]["uri"],
                "https://developer.mozilla.org/en-US/docs/Fetch", "missing Gemini CLI grounding: {result}");
            assert_eq!(result["usageMetadata"]["totalTokenCount"], 0);
            assert_eq!(queries.load(Ordering::SeqCst), 1);
            assert_eq!(methods(), before_search);
            assert!(!result.to_string().contains("caller-only"));
            println!("PASS Gemini CLI standalone search through Go and public sources without ACP");
            // A second Neon supplier advertises native hosted search. Search must not
            // change the chosen price, even without a consumer cap (JSON).
            let expensive_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let calls = expensive_calls.clone();
            let route = warp::post().map(move || {
                calls.fetch_add(1, Ordering::SeqCst);
                warp::reply::json(&json!({"modelVersion":NEON, "candidates":[{"content":{"role":"model",
                    "parts":[{"text":"expensive"}]},"finishReason":"STOP"}]}))
            });
            let (addr, server) = crate::bind_ephemeral!(route, ([127, 0, 0, 1], 0));
            let task = tokio::spawn(server);
            let mut expensive = neon_api_supplier(addr);
            expensive.price_ratio = 1.2;
            expensive.capability_profiles[0].hosted_tools = vec!["web_search".into()];
            let _expensive_agent = agent(&urls["supply"], "websocket", expensive);
            wait_for_registration(client, base, 3).await;
            for (allow, stream, query) in [
                (true, false, "example search"), (true, true, "example search"),
                (true, false, "first miss"), (true, true, "first miss"),
                (true, true, "both miss"), (false, true, "example search"),
            ] {
                queries.store(0, Ordering::SeqCst);
                shared.live_config.lock().unwrap().max_input_price_usd_per_1m = stream.then_some(0.1);
                crate::config::commit_config_update(&supplier_state.config_path, &supplier_state.proxy_config, |cfg| {
                    cfg.channels[0].share_enabled = allow;
                    Ok(())
                }).unwrap();
                let reply = warp::test::request().method("POST")
                    .path("/tools/claude-desktop/anthropic/v1/messages?beta=true")
                    .header("x-api-key","desktop-fixture").header(crate::tool_model_mapping::HEADER, &header)
                    .header("user-agent", "claude-cli/2.1.353")
                    .json(&json!({
                        "model":"const-claude-sonnet", "max_tokens":32000, "stream":stream,
                        "system":[{"type":"text","text":"You run a web search for another Claude model, caller-only fixture"}],
                        "messages":[{"role":"user","content":[{"type":"text","text":format!("Perform a web search for the query: {query}")}]}],
                        "tools":[{"type":"web_search_20250305","name":"web_search","max_uses":8}],
                        "tool_choice":{"type":"auto"}
                    })).reply(&proxy).await;
                let body = std::str::from_utf8(reply.body()).unwrap();
                assert_eq!(reply.status(), 200, "search allowed={allow}, stream={stream}: {body}");
                assert!(!reply.headers().contains_key(crate::proxy::agent_search::PUBLIC_SEARCH_MISS));
                assert_eq!(body.contains("https://developer.mozilla.org/en-US/docs/Fetch"), query != "both miss", "{query} stream={stream}: {body}");
                assert_eq!(body.contains("unavailable"), query == "both miss", "{body}");
                assert!(!body.contains("caller-only"));
                if stream {
                    assert_eq!(body.matches("event: message_stop").count(), 1);
                }
                assert_eq!(queries.load(Ordering::SeqCst), if query == "example search" { 1 } else { 2 });
                assert_eq!(methods(), before_search, "independent search started agy");
            }
            // Two normal Desktop turns, five public lookups and one preflight
            // refusal. A local fallback must not create another market request.
            let usage = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let snapshot = state(client, base).await;
                    let rows: Vec<_> = snapshot["usage"].as_array().unwrap().iter()
                        .filter(|row| row["request_path"].as_str().is_some_and(|p| p.contains("/messages")))
                        .cloned().collect();
                    if rows.len() >= 8 {
                        break rows;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }).await.expect("Desktop and search records did not settle");
            assert_eq!(usage.len(), 8, "unexpected duplicate settlement");
            for stream in [false, true] {
                let searches: Vec<_> = usage.iter().filter(|row| {
                    row["stream"].as_bool().unwrap_or(false) == stream && row["input_tokens"].as_u64().unwrap_or(0) == 0
                        && row["http_status"] == 200
                }).collect();
                assert_eq!(searches.len(), if stream { 3 } else { 2 }, "public lookups, stream={stream}");
                for search in searches {
                    assert_eq!(search["upstream_model"], NEON);
                    assert_eq!(search["channel_id"], cheap_id);
                    assert_eq!(search["pricing_evidence"]["price_ratio"], 0.02);
                    assert_eq!(search["output_tokens"].as_u64().unwrap_or(0), 0);
                    assert_eq!(search["charged"], 0.0);
                    assert_eq!(search["supplier_earned"], 0.0);
                }
            }
            let refused = usage.iter().find(|row| row["http_status"] == 422).expect("revoked search");
            assert_eq!(refused["charged"], 0.0);
            assert_eq!(refused["supplier_earned"], 0.0);
            assert_eq!(expensive_calls.load(Ordering::SeqCst), 0);
            task.abort();
            mdn_task.abort();
            println!("PASS Claude Desktop WebSearch on Neon 0.02x over 1.2x without ACP or charges, JSON, capped SSE, at most one local fallback, revoked sharing and skill off");
        }
        // Sol is in the same fixture compatibility group. With its channel offline,
        // the Gemini URL still names Sol while the platform dispatches Neon.
        drop(_sol_agent);
        wait_for_registration(client, base, 1).await;
        for (version, action) in [
            ("v1", "generateContent"),
            ("v1beta", "streamGenerateContent?alt=sse"),
        ] {
            let url = format!("{}/gemini/{version}/models/{MODEL}:{action}", endpoint.base_url);
            let reply = client.post(url)
                .bearer_auth("weak-consumer")
                .header("x-const-api-allow-model-substitution", "1")
                .json(&json!({
                    "contents": [{"role":"user", "parts":[{"text":format!("verify-depth={NEON}:low")}]}],
                    "generationConfig": {"thinkingConfig":{"thinkingLevel":"LOW"}}
                }))
                .send().await.unwrap();
            let status = reply.status();
            let body = reply.text().await.unwrap();
            assert_eq!(status, reqwest::StatusCode::OK, "{body}");
            let events: Vec<Value> = if action == "generateContent" {
                vec![serde_json::from_str(&body).unwrap()]
            } else {
                body.lines().filter_map(|line| line.strip_prefix("data:"))
                    .map(|data| serde_json::from_str(data.trim()).unwrap()).collect()
            };
            assert!(events.iter().any(|e| e["modelVersion"] == NEON), "{body}");
            assert!(events.iter().any(|e| e["candidates"][0]["finishReason"] == "STOP"), "{body}");
        }
        println!("PASS Gemini JSON and SSE with an unavailable URL model through platform substitution and Neon ACP");
        let _sol_agent = agent(&urls["supply"], "websocket", native_supplier(sol.address));
        wait_for_registration(client, base, 2).await;
        let before_failure = methods().lines().filter(|line| *line == "session/prompt").count();
        let failed = adapter_turn(&mut sender, &mut receiver, json!({"type":"response.create","model":NEON,
            "reasoning":{"effort":"low"},"input":format!("fixture-terminal-429 fixture-after-output verify-depth={NEON}:low")})).await;
        assert_eq!(failed["type"], "error", "{failed}");
        assert_eq!(failed["status"], 429, "{failed}");
        assert_eq!(methods().lines().filter(|line| *line == "session/prompt").count(), before_failure + 1);
        assert_eq!(sol.count.load(Ordering::SeqCst), 2, "only the substitution control and its retry should reach Sol");
        println!("PASS Responses WS through Go: Sol substitution when Neon is absent, exact Neon ACP when both are available, two turns, cached usage and upstream 429");

        let own = supplier_state.proxy_config.lock().unwrap().channels[0].clone();
        drop(_agent);
        drop(_sol_agent);
        run_market_priority(client, base, home, own).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires the real Go platform fixture: node scripts/test-transport-weak-network.mjs"]
    async fn real_platform_weak_network_matrix() {
        let base = std::env::var("CONST_TRANSPORT_E2E_URL").expect("use the integration runner");
        let mode = std::env::var("CONST_TRANSPORT_E2E_MODE").unwrap_or_else(|_| "all".into());
        let _lock = crate::tool_config::test_home_lock().lock().unwrap();
        let home = tempfile::tempdir().unwrap();
        let _home = TestHome(crate::tool_config::set_test_home_override(Some(
            home.path().into(),
        )));
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap();
        let mut cases = Vec::new();
        if mode == "adapters" || mode == "all" {
            run_acp(&client, &base, home.path()).await;
            run_http_responses(&client, &base).await;
            run_gemini_api(&client, &base).await;
        }
        for transport in ["quic", "websocket"] {
            if mode != "all" && mode != "large" && mode != "adapters" && mode != transport {
                continue;
            }
            let baseline = Case {
                usage: transport,
                supply: transport,
                leg: "usage",
                direction: "up",
                fault: Fault::None,
            };
            cases.push(baseline);
            if mode == "large" || mode == "adapters" {
                continue;
            }
            cases.push(Case {
                fault: Fault::Crawl,
                ..baseline
            });
            for fault in [Fault::Slow, Fault::Loss, Fault::Pause] {
                if matches!(fault, Fault::Loss) && transport != "quic" {
                    continue;
                }
                for leg in ["usage", "supply"] {
                    for direction in ["up", "down"] {
                        cases.push(Case {
                            leg,
                            direction,
                            fault,
                            ..baseline
                        });
                    }
                }
            }
            for leg in ["usage", "supply"] {
                cases.push(Case {
                    leg,
                    fault: Fault::Reset,
                    ..baseline
                });
            }
            for (leg, direction) in [("usage", "down"), ("supply", "up")] {
                cases.push(Case {
                    leg,
                    direction,
                    fault: Fault::PartialResponse,
                    ..baseline
                });
            }
            for (leg, direction) in [("usage", "up"), ("supply", "down")] {
                cases.push(Case {
                    leg,
                    direction,
                    fault: Fault::PartialUpload,
                    ..baseline
                });
            }
        }
        if mode == "all" {
            cases.push(Case {
                usage: "quic",
                supply: "websocket",
                leg: "supply",
                direction: "down",
                fault: Fault::Slow,
            });
            cases.push(Case {
                usage: "websocket",
                supply: "quic",
                leg: "usage",
                direction: "down",
                fault: Fault::Slow,
            });
        }
        let count = cases.len();
        for case in cases {
            run_case(&client, &base, case).await;
        }
        println!(
            "weak-network matrix: {count} scenarios passed (real Rust / Go / Rust, loopback upstream)"
        );
    }
}
