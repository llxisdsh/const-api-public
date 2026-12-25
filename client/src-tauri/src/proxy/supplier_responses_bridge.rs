use crate::protocol::kind::ProtocolKind;
use crate::surface_wire::{SurfaceEnvelope, WireBody};
use serde_json::{Map as JsonMap, Value as JsonValue, json};

enum ResponsesChannelRoute {
    Native(ResponsesWebsocketNativeRoute),
    Adapted {
        upstream_owns_responses: bool,
        local_reason: &'static str,
    },
}

// Both local and platform calls use the selected channel's execution contract.
fn responses_channel_route(
    channel: &ChannelConfig,
    selected: Option<&str>,
    headers: &reqwest::header::HeaderMap,
) -> Result<ResponsesChannelRoute> {
    use crate::source_driver::ExecutionKind;
    let driver = crate::source_driver::source_driver(channel.source_driver())?;
    let selected = selected
        .filter(|s| !s.is_empty())
        .map(ProtocolKind::parse)
        .transpose()?;
    let (protocol, local_reason) = if driver.execution_kind() == ExecutionKind::HttpSurface {
        let target = match selected {
            Some(protocol) => crate::channel_surface::channel_protocol_target(channel, protocol),
            None => crate::channel_surface::channel_surface_target(
                channel,
                crate::surface::ApiSurface::OpenAi,
                Some(ProtocolKind::OpenAiResponses),
                false,
            ),
        }
        .ok_or_else(|| anyhow!("channel has no generation endpoint for the selected protocol"))?;
        if target.protocol == ProtocolKind::OpenAiResponses
            && channel_has_native_responses_websocket(channel)
        {
            return Ok(ResponsesChannelRoute::Native(
                ResponsesWebsocketNativeRoute::HttpSurface {
                    channel: Box::new(channel.clone()),
                    target,
                },
            ));
        }
        (target.protocol, "local_websocket_unverified")
    } else {
        admit_subscription_responses_stream(channel.source_driver())?;
        let protocol = driver.default_target.protocol;
        anyhow::ensure!(
            selected.is_none_or(|p| p == protocol),
            "selected protocol does not match the subscription adapter"
        );
        if driver.execution_kind() == ExecutionKind::OpenAiSubscription
            && crate::codex_identity::codex_request_is_native(Some(headers))
        {
            return Ok(ResponsesChannelRoute::Native(
                ResponsesWebsocketNativeRoute::OpenAiSubscription {
                    channel: Box::new(channel.clone()),
                },
            ));
        }
        (protocol, "local_subscription_adapter")
    };
    Ok(ResponsesChannelRoute::Adapted {
        // OpenCode Console accepts the Responses format but does not store
        // responses. An ID from another connection cannot be resolved there.
        upstream_owns_responses: protocol == ProtocolKind::OpenAiResponses
            && channel.source_driver() != crate::source_driver::SourceDriverId::OpencodeConsole,
        local_reason,
    })
}

fn prepare_adapted_supplier_turn(
    history: &mut ResponsesWebsocketBridgeState,
    frame: JsonValue,
    upstream_owns_responses: bool,
) -> std::result::Result<ResponsesWebsocketBridgeRequest, (&'static str, &'static str)> {
    if !upstream_owns_responses {
        if !frame["conversation"].is_null() {
            return Err(("unsupported_conversation", "This channel requires the conversation input in the request."));
        }
        if frame["previous_response_id"].as_str().map(str::trim).filter(|id| !id.is_empty())
            .is_some_and(|id| Some(id) != history.last_response_id.as_deref())
        {
            return Err(("previous_response_not_found", "Previous response is unavailable on this connection. Retry with complete input."));
        }
    }
    history.prepare(frame)
}

async fn run_adapted_supplier_responses(
    client: &Client,
    config: &SupplierConfig,
    mut open: SupplierMessage,
    mut wire: SurfaceEnvelope,
    upstream_owns_responses: bool,
    mut commands: tokio::sync::mpsc::Receiver<SupplierMessage>,
    outbound: &SupplierOutbound,
    mut admission: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let headers = responses_websocket_bridge_headers(&wire.header_map()?);
    wire.headers = crate::surface_wire::header_pairs(&headers);
    wire.method = "POST".into();
    wire.operation = Some(crate::surface::ApiOperation::Responses);
    wire.stream = Some(true);
    wire.body = WireBody::default();
    let safety_identifier = open.payload.remove("_const_safety_identifier");
    drop(open.payload);
    let control = |kind: &str, payload: JsonValue| SupplierMessage {
        id: open.id.clone(),
        kind: kind.into(),
        payload: payload.as_object().unwrap().clone(),
        output_credit: None,
    };
    send_supplier_message(
        outbound,
        control(
            "duplex_opened",
            json!({"session_kind":"openai_responses","transport":"websocket"}),
        ),
    )
    .await?;
    let mut history = ResponsesWebsocketBridgeState::default();
    loop {
        let command = tokio::select! {
            biased;
            _ = async { let _ = admission.wait_for(|accepting| !*accepting).await; } => {
                send_supplier_message(outbound, control("duplex_close", json!({"code":1001,"reason":"channel stopped"}))).await?;
                return Ok(());
            }
            command = commands.recv() => command,
        };
        let Some(command) = command else {
            return Ok(());
        };
        if command.kind == "duplex_close" {
            break;
        }
        let text = supplier_responses_command_text(&command)?;
        let model = wire
            .selected_upstream_model
            .as_deref()
            .or(wire.requested_model.as_deref());
        let mut turn = AdaptedResponsesTurn {
            id: &open.id,
            outbound,
            model,
            sequence: 0,
            turn_id: command
                .payload
                .get(SUPPLIER_DUPLEX_TURN_ID_FIELD)
                .and_then(JsonValue::as_str),
        };
        let request = validate_response_create_frame(text).and_then(|mut frame| {
            if let Some(model) = model { frame["model"] = model.into(); }
            prepare_adapted_supplier_turn(&mut history, frame, upstream_owns_responses)
        });
        match request {
            Err((code, message)) => {
                turn.fail(responses_websocket_validation_status(code), code, message)
                    .await?
            }
            Ok(ResponsesWebsocketBridgeRequest::Warmup { response_id }) => {
                for event in responses_websocket_warmup_events(&response_id) {
                    turn.emit(event, JsonMap::new()).await?;
                }
            }
            Ok(ResponsesWebsocketBridgeRequest::Http {
                body,
                submitted_input,
                reusable_history,
            }) => {
                let Some(_guard) = crate::update_activity::try_begin_supplier_request(&open.id)
                else {
                    turn.fail(
                        503,
                        "client_updating",
                        "The supplier is updating. Retry shortly.",
                    )
                    .await?;
                    continue;
                };
                let mut request = crate::surface_wire::wire_payload(SurfaceEnvelope {
                    body: WireBody::from_bytes(&body),
                    ..wire.clone()
                })?;
                drop(body);
                if let Some(safety) = &safety_identifier {
                    request.insert("_const_safety_identifier".into(), safety.clone());
                }
                let message = SupplierMessage {
                    id: turn.turn_id.unwrap_or(&open.id).into(),
                    kind: "request".into(),
                    payload: request,
                    output_credit: None,
                };
                // Both futures belong to this turn. Dropping it also drops the
                // adapter (including its agy child) and never resubmits input.
                let interrupt = tokio::select! {
                    biased;
                    result = Box::pin(turn.execute(client, config, message)) => {
                        match result {
                            Ok(mut capture) => {
                                capture.stored &= upstream_owns_responses;
                                history.commit(submitted_input, reusable_history, capture);
                            }
                            Err(error) => turn.fail(502, "supplier_stream_error", &error.to_string()).await?,
                        }
                        continue;
                    }
                    command = commands.recv() => command,
                };
                let closing = interrupt
                    .as_ref()
                    .is_none_or(|cmd| cmd.kind == "duplex_close");
                if !closing
                    && !is_responses_interrupt_frame(supplier_responses_command_text(
                        interrupt.as_ref().unwrap(),
                    )?)
                {
                    anyhow::bail!("supplier duplex turn already in progress");
                }
                turn.emit(
                    json!({"type":"response.cancelled","response":{"status":"cancelled"}}),
                    JsonMap::from_iter([("error_kind".into(), "downstream_cancelled".into()),
                        ("failure_scope".into(), "request".into())]),
                )
                .await?;
                if closing {
                    break;
                }
            }
        }
    }
    send_supplier_message(outbound, control("duplex_close", json!({}))).await
}

fn supplier_responses_command_text(command: &SupplierMessage) -> Result<&str> {
    anyhow::ensure!(
        command.kind == "duplex_client_frame"
            && command
                .payload
                .get("frame_type")
                .and_then(JsonValue::as_str)
                == Some("text"),
        "expected a text Responses WebSocket frame"
    );
    command
        .payload
        .get("data")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| anyhow!("missing Responses WebSocket data"))
}

struct AdaptedResponsesTurn<'a> {
    id: &'a str,
    turn_id: Option<&'a str>,
    model: Option<&'a str>,
    sequence: u64,
    outbound: &'a SupplierOutbound,
}

impl AdaptedResponsesTurn<'_> {
    async fn emit(
        &mut self,
        event: impl Into<ResponsesWebsocketBridgeEvent>,
        mut metadata: JsonMap<String, JsonValue>,
    ) -> Result<()> {
        let mut event = event.into();
        let observation = metadata.get("failure_observation_v1");
        let provider_failure = observation.is_some();
        let receipt_status = metadata.get("status").and_then(JsonValue::as_u64)
            .and_then(|status| u16::try_from(status).ok())
            .or_else(|| {
                let failure: crate::upstream_failure::Failure =
                    serde_json::from_value(observation?.clone()).ok()?;
                // A generic 502 from classification adds no information to the SSE event.
                Some(failure.effective_status()).filter(|&status| status != 502)
            });
        let terminal = responses_websocket_terminal_metadata_from_value(&event.value, receipt_status);
        metadata.insert("frame_type".into(), "text".into());
        metadata.insert("turn_terminal".into(), terminal.is_some().into());
        if let Some(terminal) = terminal {
            metadata.insert("status".into(), terminal.status.into());
            // WS callers see only the JSON frame. Both stream_end and error receipts
            // can supply the status omitted by an SSE error.
            if provider_failure && terminal.event_type == "error" && event.value["status"].is_null() {
                event.value["status"] = terminal.status.into();
                event.text = event.value.to_string();
            }
            // The executor may have observed a provider error or generated this
            // envelope itself. Its diagnosis takes precedence over the rendered frame.
            if terminal.status >= 400 {
                if !metadata.contains_key("error_kind") && !metadata.contains_key(crate::supplier::EXECUTION_EVIDENCE_FIELD)
                    && !metadata.contains_key("failure_observation_v1") {
                    attach_responses_websocket_terminal_metadata(&mut metadata, &terminal, false);
                    if terminal.status != 499 {
                        attach_responses_websocket_failure_observation(&mut metadata, &event.text, self.model);
                    }
                } else if let Some(code) = terminal.error_code {
                    metadata.entry("error_code").or_insert(code.into());
                }
            }
        }
        metadata.insert("data".into(), event.text.into());
        attach_supplier_duplex_turn(&mut metadata, self.turn_id, &mut self.sequence);
        send_supplier_message(
            self.outbound,
            SupplierMessage {
                id: self.id.into(),
                kind: "duplex_server_frame".into(),
                payload: metadata,
                output_credit: None,
            },
        )
        .await?;
        Ok(())
    }

    async fn fail(&mut self, status: u16, code: &str, message: &str) -> Result<()> {
        let (error_type, kind) = if matches!(status, 400 | 413) {
            ("invalid_request_error", "request_error")
        } else {
            ("upstream_error", code)
        };
        let mut metadata = JsonMap::from_iter([
            ("error_kind".into(), kind.into()),
            ("failure_scope".into(), "request".into()),
        ]);
        if code == "previous_response_not_found" {
            metadata.insert("failure_stage".into(), "continuation_replay".into());
            metadata.insert("request_sent".into(), false.into());
        }
        self.emit(json!({"type":"error","status":status,"error":{"type":error_type,"code":code,"message":message}}), metadata).await
    }

    async fn execute(
        &mut self,
        client: &Client,
        config: &SupplierConfig,
        message: SupplierMessage,
    ) -> Result<ResponsesWebsocketBridgeCapture> {
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        let execute = IN_PROCESS_SUPPLIER_OUTPUT.scope(sender.clone(), async move {
            execute_supplier_request_and_report(client, config, message, &sender, None).await;
        });
        let ((), result) = tokio::join!(execute, self.relay(receiver));
        // Release the executor's concurrency slot and finish its audit before
        // the terminal lets the caller submit the next turn on this tunnel.
        let (capture, event, metadata) = result?;
        self.emit(event, metadata).await?;
        Ok(capture)
    }

    async fn relay(
        &mut self,
        mut receiver: tokio::sync::mpsc::Receiver<SupplierMessage>,
    ) -> Result<(
        ResponsesWebsocketBridgeCapture,
        ResponsesWebsocketBridgeEvent,
        JsonMap<String, JsonValue>,
    )> {
        let mut capture = ResponsesWebsocketBridgeCapture::default();
        let mut decoder = crate::protocol::stream::SseDecoder::default();
        let mut metadata = JsonMap::new();
        let mut terminal = None;
        while let Some(mut message) = receiver.recv().await {
            let frames = match message.kind.as_str() {
                "stream_start" => {
                    message.payload.remove("wire");
                    metadata.extend(message.payload);
                    continue;
                }
                "stream_chunk" => {
                    let body =
                        crate::surface_wire::SurfaceEnvelope::from_payload(&message.payload)?.body;
                    match body.utf8() {
                        Ok(text) => decoder.push(text.as_bytes())?,
                        Err(_) => decoder.push(&body.decode()?)?,
                    }
                }
                "stream_end" => {
                    message.payload.remove("wire");
                    metadata.extend(message.payload);
                    decoder.finish()?
                }
                "error" | "http_response" => {
                    let wire = SurfaceEnvelope::from_payload(&message.payload)?;
                    message.payload.remove("wire");
                    metadata.extend(message.payload);
                    let status = wire.status.unwrap_or(502);
                    if !(200..300).contains(&status) {
                        metadata.insert("status".into(), status.into());
                        // Subscription executors follow the rendered SSE failure with
                        // its upstream receipt. Keep the caller's original terminal.
                        if metadata.contains_key("failure_observation_v1")
                            && let Some(event) = terminal.take().filter(|event: &ResponsesWebsocketBridgeEvent| {
                                matches!(event.value["type"].as_str(), Some("response.failed" | "error"))
                            })
                        {
                            return Ok((capture, event, metadata));
                        }
                        // A pending success was never delivered and cannot seed a continuation.
                        capture = ResponsesWebsocketBridgeCapture::default();
                    }
                    let body = wire.body.decode()?;
                    let mut response =
                        serde_json::from_slice::<JsonValue>(&body).unwrap_or_default();
                    let event = if !(200..300).contains(&status) {
                        let error = response.get_mut("error").map(JsonValue::take).filter(JsonValue::is_object)
                            .unwrap_or_else(|| {
                                let detail = response.get("message").and_then(JsonValue::as_str)
                                    .or_else(|| std::str::from_utf8(&body).ok().filter(|_| response.is_null()))
                                    .map(crate::upstream_failure::safe_excerpt).filter(|text| !text.is_empty());
                                json!({"type":"upstream_error","code":metadata.get("error_kind"),
                                    "message":detail.as_deref().unwrap_or("The supplier rejected the request.")})
                            });
                        let mut frame = json!({"type":"error","status":status,"error":error});
                        attach_bridge_retry_after(&mut frame, wire.header_utf8("retry-after").ok().flatten());
                        frame
                    } else {
                        responses_websocket_buffered_terminal(response)?
                    };
                    capture.observe(&event);
                    return Ok((capture, event.into(), metadata));
                }
                _ => anyhow::bail!("unexpected generation adapter message"),
            };
            for frame in frames {
                if terminal.is_some() {
                    continue;
                }
                let Some(event) = ResponsesWebsocketBridgeEvent::from_sse(frame)? else {
                    continue;
                };
                capture.observe(&event.value);
                if capture.terminal {
                    // End metadata owns reported usage and the actual status
                    // when an adapter reports a failure after partial output.
                    terminal = Some(event);
                } else {
                    self.emit(event, JsonMap::new()).await?;
                }
            }
            if message.kind == "stream_end" {
                let event = terminal.ok_or_else(|| {
                    anyhow!("supplier stream ended without a terminal Responses event")
                })?;
                return Ok((capture, event, metadata));
            }
        }
        Err(anyhow!("supplier stream closed before completion"))
    }
}

#[cfg(test)]
mod responses_channel_execution_tests {
    use super::*;

    #[tokio::test]
    async fn adapted_relay_preserves_rate_limit_backoff_without_supplier_headers() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("retry-after", "7".parse().unwrap());
        headers.insert("set-cookie", "fixture".parse().unwrap());
        let payload = crate::surface_wire::http_response_payload(
            429, &headers, br#"{"error":{"type":"rate_limit_error","code":"rate_limit_exceeded"}}"#
        ).unwrap();
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        sender.send(SupplierMessage { id: "fixture".into(), kind: "http_response".into(), payload, output_credit: None }).await.unwrap();
        let mut turn = AdaptedResponsesTurn {
            id: "fixture", turn_id: Some("turn"), model: Some("model"), sequence: 0, outbound: &sender,
        };
        let (capture, terminal, _) = turn.relay(receiver).await.unwrap();
        assert!(!capture.completed);
        assert_eq!(terminal.value["status"], 429);
        assert_eq!(terminal.value["error"]["code"], "rate_limit_exceeded");
        assert_eq!(terminal.value["headers"], json!({"retry-after":"7"}));
    }

    #[tokio::test]
    async fn adapted_relay_keeps_provider_terminal_and_discards_unconfirmed_success() {
        for reported in [true, false] {
            let event = if reported {
                json!({"type":"response.failed","response":{"id":"resp_fixture","status":"failed",
                    "error":{"code":"server_is_overloaded","message":"fixture busy"}}})
            } else {
                json!({"type":"response.completed","response":{"id":"resp_fixture","status":"completed"}})
            };
            let sse = format!("data: {event}\n\n");
            let receipt = if reported {
                crate::supplier::subscription_sse_terminal_error_payload(&sse).unwrap()
            } else {
                let mut payload = crate::surface_wire::http_response_payload(502, &Default::default(),
                    br#"{"error":{"code":"upstream_stream_read_failed"}}"#).unwrap();
                payload.insert("error_kind".into(), "upstream_stream_read_failed".into());
                payload
            };
            let (sender, receiver) = tokio::sync::mpsc::channel(2);
            for (kind, payload) in [
                ("stream_chunk", crate::surface_wire::stream_chunk_payload(sse.as_bytes()).unwrap()),
                ("error", receipt),
            ] {
                sender.send(SupplierMessage { id: "fixture".into(), kind: kind.into(), payload, output_credit: None }).await.unwrap();
            }
            let mut turn = AdaptedResponsesTurn {
                id: "fixture", turn_id: Some("turn"), model: Some("model"), sequence: 0, outbound: &sender,
            };
            let (capture, terminal, metadata) = turn.relay(receiver).await.unwrap();
            assert!(!capture.completed);
            if reported {
                assert_eq!(terminal.value, event);
                assert_eq!(metadata["error_kind"], "provider_overload");
            } else {
                assert_eq!(terminal.value["error"]["code"], "upstream_stream_read_failed");
            }
        }
    }

    #[tokio::test]
    async fn adapted_terminal_keeps_the_source_of_each_failure() {
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        IN_PROCESS_SUPPLIER_OUTPUT.scope(sender.clone(), async {
            let mut turn = AdaptedResponsesTurn {
                id: "fixture", turn_id: Some("turn"), model: Some("model"), sequence: 0, outbound: &sender,
            };
            turn.fail(400, "previous_response_not_found", "missing parent").await.unwrap();
            let local = receiver.recv().await.unwrap().payload;
            assert_eq!(local["error_code"], "previous_response_not_found");
            assert_eq!(local["error_kind"], "request_error");
            assert_eq!(local["request_sent"], false);
            assert!(!local.contains_key("provider_event_type") && !local.contains_key("failure_observation_v1"));

            let evidence = json!({"error_code":"upstream_stream_read_failed","response_started":true});
            let classified = json!({"_const_execution":evidence, "error_kind":"upstream_stream_read_failed",
                "safe_to_retry_other_channel":false});
            turn.emit(json!({"type":"error","status":502,"error":{"code":"upstream_stream_read_failed"}}),
                classified.as_object().unwrap().clone()).await.unwrap();
            let interrupted = receiver.recv().await.unwrap().payload;
            assert_eq!(interrupted["_const_execution"], evidence);
            assert_eq!(interrupted["safe_to_retry_other_channel"], false);
            assert!(!interrupted.contains_key("provider_event_type") && !interrupted.contains_key("failure_observation_v1"));

            let overload = json!({"type":"error","status":503,"error":{"code":"server_is_overloaded","message":"overloaded"}});
            turn.emit(overload.clone(), JsonMap::new()).await.unwrap();
            let provider = receiver.recv().await.unwrap().payload;
            assert_eq!(provider["error_kind"], "provider_overload");
            assert_eq!(provider["failure_observation_v1"]["cause"], "provider_overload");
            assert_eq!(serde_json::from_str::<JsonValue>(provider["data"].as_str().unwrap()).unwrap(), overload);
        }).await;
    }

    #[test]
    fn opencode_responses_replay_only_known_history_and_request_full_input_on_miss() {
        let mut channel =
            channel_from_supplier("opencode".into(), &default_supplier_config());
        let driver = crate::source_driver::SourceDriverId::OpencodeConsole;
        channel.set_source_driver(driver);
        channel.surface_bindings =
            crate::source_driver_surface_bindings(driver, "http://127.0.0.1:1");
        let ResponsesChannelRoute::Adapted { upstream_owns_responses, .. } =
            responses_channel_route(&channel, Some("openai_responses"), &Default::default()).unwrap()
        else { panic!("expected HTTP bridge") };
        let mut history = ResponsesWebsocketBridgeState::default();
        let follow = json!({"type":"response.create","previous_response_id":"resp_a","input":"next"});
        assert!(matches!(
            prepare_adapted_supplier_turn(&mut history, follow.clone(), upstream_owns_responses),
            Err(("previous_response_not_found", _))
        ));
        let ResponsesWebsocketBridgeRequest::Http { body, .. } =
            prepare_adapted_supplier_turn(&mut history, follow.clone(), true).unwrap()
        else { panic!("expected passthrough") };
        assert_eq!(serde_json::from_slice::<JsonValue>(&body).unwrap()["previous_response_id"], "resp_a");

        history.last_response_id = Some("resp_a".into());
        history.history = vec![json!({"role":"assistant","content":"earlier"})];
        let ResponsesWebsocketBridgeRequest::Http { body, .. } =
            prepare_adapted_supplier_turn(&mut history, follow, upstream_owns_responses).unwrap()
        else { panic!("expected replay") };
        let request: JsonValue = serde_json::from_slice(&body).unwrap();
        assert!(request.get("previous_response_id").is_none());
        assert_eq!(request["input"], json!([{"role":"assistant","content":"earlier"},{"role":"user","content":"next"}]));
    }

    #[test]
    fn selected_protocol_uses_the_channels_existing_generation_adapter() {
        let headers = reqwest::header::HeaderMap::new();
        for driver in crate::source_driver::ALL_SOURCE_DRIVER_IDS {
            let mut channel =
                channel_from_supplier("fixture-channel".into(), &default_supplier_config());
            channel.set_source_driver(driver);
            channel.surface_bindings =
                crate::source_driver_surface_bindings(driver, "http://127.0.0.1:1");
            let protocol = crate::source_driver::source_driver(driver)
                .unwrap()
                .default_target
                .protocol;
            let route =
                responses_channel_route(&channel, Some(protocol.as_str()), &headers).unwrap();
            assert!(
                matches!(route, ResponsesChannelRoute::Adapted { upstream_owns_responses, .. }
                if upstream_owns_responses == (protocol == ProtocolKind::OpenAiResponses
                    && driver != crate::source_driver::SourceDriverId::OpencodeConsole)),
                "{driver:?}"
            );
        }
    }
}
