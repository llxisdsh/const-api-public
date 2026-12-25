async fn supplier_public_search(
    config: &SupplierConfig,
    model: &str,
    query: &str,
    body: &str,
    gemini: bool,
    outbound: Option<(&SupplierOutbound, &str)>,
) -> Result<Option<serde_json::Map<String, serde_json::Value>>> {
    use crate::proxy::agent_search;
    let started_at = Instant::now();
    let search = crate::web_search::shared_search(
        &serde_json::json!({"query":query,"sources":"auto"}), config.use_system_proxy,
    ).await;
    let empty = search.is_none();
    let (mime, data) = if gemini {
        agent_search::gemini_response(model, query, search)
    } else {
        agent_search::wire_response(model, query, outbound.is_some(), search)
    };
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(reqwest::header::CONTENT_TYPE, reqwest::header::HeaderValue::from_static(mime));
    if empty {
        // Older clients still receive a complete protocol-native unavailable result.
        headers.insert(agent_search::PUBLIC_SEARCH_MISS, reqwest::header::HeaderValue::from_static("1"));
    }
    // A web lookup did not run a model. Explicit zeroes prevent estimated billing.
    let usage = SupplierUpstreamUsage {
        input_tokens: Some(0),
        output_tokens: Some(0),
        ..SupplierUpstreamUsage::new("gemini_native")
    };
    let mut payload = subscription_wire_response_payload_with_header_map(
        200, mime, if outbound.is_some() { String::new() } else { data.clone() }, &headers, true,
    );
    payload.insert("upstream_model".into(), model.into());
    payload.insert("upstream_transport".into(), "public_search".into());
    payload.insert("response_body_bytes".into(), data.len().into());
    attach_upstream_usage(&mut payload, Some(&usage));
    if let Some((sender, id)) = outbound {
        let _ = append_subscription_wire_audit(
            config,
            "/anthropic/v1/messages",
            body,
            &payload,
            started_at.elapsed(),
        );
        let mut started = false;
        send_subscription_stream_chunk(
            sender,
            id,
            200,
            &headers,
            &mut started,
            &[],
            data.as_bytes(),
        )
        .await?;
        finish_subscription_stream(sender, id, 200, &headers, &mut started, &[], Some(&usage))
            .await?;
        Ok(None)
    } else {
        Ok(Some(payload))
    }
}

fn agy_local_failure(status: u16, code: &str, message: &str, prompt_dispatched: bool) -> serde_json::Map<String, serde_json::Value> {
    let mut payload = subscription_error_response(status, code, message);
    payload.insert("failure_stage".into(), "local_admission".into());
    payload.insert("upstream_attempted".into(), prompt_dispatched.into());
    payload.insert("upstream_transport".into(), "agy_acp".into());
    payload
}

fn agy_context_rejection(code: &str, message: &str, inbound: &str) -> serde_json::Map<String, serde_json::Value> {
    let body = crate::context_capacity::rejection_body(inbound, code, message);
    let mut payload = subscription_wire_response_payload_with_owned_headers(400, "application/json", body.to_string(),
        &[("x-const-error-code".into(), code.into())], true);
    payload.insert("error_code".into(), code.into());
    payload.insert("failure_scope".into(), "request".into());
    payload.insert("upstream_attempted".into(), false.into());
    payload
}

// One final ACP prompt owns the answer. Both API response modes share its
// model selection, tool handoff, usage, and terminal error handling.
async fn forward_antigravity_acp(
    config: &SupplierConfig,
    path: &str,
    body: &str,
    cache_identity: Option<&str>,
    request_headers: Option<&reqwest::header::HeaderMap>,
    outbound: Option<(&SupplierOutbound, &str)>,
) -> Result<Option<serde_json::Map<String, serde_json::Value>>> {
    use crate::antigravity_cli::{
        Frame, RpcError, SessionMode,
        continuation::{AssistantReply, Continuation, Running, StartError},
        history::{Submission, TurnUsage},
        message_text::{MessageText, TerminalNotice},
        prompt::Prompt,
        tools::{ToolCatalog, next_call},
    };
    use crate::surface::resolve_api_route;
    use serde_json::{Value, json};

    let started_at = std::time::Instant::now();
    let forward_system = crate::runtime::agy_forward_system(config);
    // Suppliers accept both the public mount and the provider-relative path.
    let path_only = path.split_once('?').map_or(path, |(base, _)| base);
    let mounted: std::borrow::Cow<'_, str> = match path_only {
        "/messages" | "/v1/messages" => "/anthropic/v1/messages".into(),
        gemini if gemini.starts_with("/v1beta/models/") || gemini.starts_with("/v1/models/") => format!("/gemini{gemini}").into(),
        public => public.into(),
    };
    if !resolve_api_route("POST", &mounted, false)
        .is_some_and(|r| crate::source_driver::is_generation_operation(r.operation))
    {
        return Ok(Some(subscription_wire_error_response(
            400,
            "surface_operation_not_supported",
            "Antigravity ACP supports conversation generation on this channel",
        )));
    }
    let channel = channel_from_supplier(config.channel_id.clone(), config);
    let model = channel_upstream_model_for_request(
        &channel,
        requested_model_from_body_or_path(body, path).as_deref(),
    );
    // A standalone search on a live shared route needs only public sources.
    // Never open an ACP session or load a subscription account for it.
    let gemini = mounted.ends_with(":generateContent") && outbound.is_none() && body.contains("googleSearch");
    if (gemini || mounted == "/anthropic/v1/messages" && body.contains("web_search_20250305"))
        && http_usage::INGRESS.try_with(|value| *value == "supplier_agent").unwrap_or(false)
        && crate::runtime::supplier_search_enabled(config)
        && let Ok(req) = serde_json::from_str::<Value>(body)
    {
        let query = if gemini {
            request_headers.and_then(|h| crate::proxy::agent_search::gemini_query(h, &req))
                .and_then(|q| crate::web_search::public_query(q).ok())
        } else {
            crate::proxy::agent_search::supplier_query(&req)
        };
        if let Some(query) = query {
            return supplier_public_search(config, &model, &query, body, gemini, outbound).await;
        }
    }
    let converted = upstream_request_for_api_format_with_profiles_report(
        "gemini_native",
        path,
        &json_body_with_stream(body, false).map_err(request_conversion_failure)?,
        &model,
        &config.capability_profiles,
    )
    .map_err(request_conversion_failure)?;
    let gemini: Value = serde_json::from_str(&converted.body)?;
    let preflight_error = |error: &anyhow::Error, status: u16, code: &str| {
        if let Some(limit) = error.downcast_ref::<crate::antigravity_cli::Unsupported>() {
            supplier_execution_error_payload(&request_conversion_failure(format!("capability_mismatch: {limit}")))
        } else {
            subscription_wire_error_response(status, code, &error.to_string())
        }
    };
    let mut prompt = match Prompt::from_gemini(&gemini, &converted.inbound_protocol, forward_system) {
        Ok(prompt) => prompt,
        Err(error) => {
            return Ok(Some(preflight_error(&error, 400, "unsupported_acp_input")));
        }
    };
    let mut faults = converted.faults;
    if !forward_system && Prompt::system_text(&gemini).any(|text| !text.trim().is_empty()) {
        faults.push(ImprovementFault::endpoint_adjustment(
            "agy_system_instruction_omitted", "antigravity", "agy_acp",
            &converted.inbound_protocol, "gemini_native", &model, "systemInstruction",
            "agy ACP uses the official agent's system prompt; caller system instructions were omitted",
        ));
    }
    if !prompt.unrepresented_settings.is_empty() {
        faults.push(ImprovementFault::endpoint_adjustment(
            "agy_generation_controls",
            "antigravity",
            "agy_acp",
            &converted.inbound_protocol,
            "gemini_native",
            &model,
            "generationConfig",
            &format!(
                "ACP provides no direct control for {}",
                prompt.unrepresented_settings.join(", ")
            ),
        ));
    }
    let mut renderer =
        inbound_sse_stream_converter(&converted.inbound_protocol, "gemini_native", &model)?
            .with_tool_mapping(converted.tool_mapping.clone());
    let contents = gemini["contents"].as_array().expect("validated agy conversation");
    let selection = crate::antigravity_models::requested_acp_model(&model, body)?;
    let continuation = Continuation::new(cache_identity, &channel, &selection, &converted.inbound_protocol,
        &prompt, contents);
    let tools = ToolCatalog::new(std::mem::take(&mut prompt.tools));
    // Count the complete conversation before dropping a resumed prefix. Only the
    // catalog actually advertised to agy consumes its initial declaration budget.
    let prepared = crate::context_capacity::Requirement::for_prepared_prompt(&prompt.blocks, tools.advertised(), &gemini);
    let limits = crate::tool_model_metadata::channel_model_token_limits(&channel, &model);
    if let Some(overflow) = prepared.exceeded_limit(limits) {
        let mut rejection = agy_context_rejection(overflow.code(), &overflow.message(), &converted.inbound_protocol);
        rejection.insert("context_limit".into(), overflow.kind.into());
        return Ok(Some(rejection));
    }
    let previous = match &continuation {
        Some(key) => key.checkout(contents).await,
        None => None,
    };
    let (saved, skip_turns) = previous.map_or((None, 0), |(saved, n)| (Some(saved), n));
    let (Running { mut session, mut bridge }, models) = match Running::open(&channel, tools, prompt.requires_tool, saved).await {
        Ok(agent) => agent,
        Err(StartError::Tools(error)) => {
            let message = crate::native_i18n::text(
                "无法建立 agy 工具连接。请确认 CONST API 可以监听本机回环地址后重试。",
                "Could not open the agy tool connection. Check that CONST API can listen on the loopback interface, then retry.",
            );
            return Ok(Some(agy_local_failure(502, "agy_tools_unavailable", &format!("{message} ({error})"), false)));
        }
        Err(StartError::EmptyCatalog(error)) => {
            return Ok(Some(agy_local_failure(502, "agy_empty_model_catalog", &error.to_string(), false)));
        }
        Err(StartError::Session(error)) => {
            let message = error.to_string();
            let payload = match error.downcast_ref::<RpcError>() {
                Some(rpc) => subscription_wire_error_response(rpc.status, "agy_session_unavailable", &message),
                None => agy_local_failure(502, "agy_session_unavailable", &message, false),
            };
            return Ok(Some(payload));
        }
    };
    let session_mode = session.mode;
    let reused_turns = if session_mode == SessionMode::New { 0 } else { skip_turns };
    if reused_turns > 0 {
        prompt.blocks.drain(..prompt.turn_offsets[reused_turns]);
    }
    let submission = match Submission::plan(std::mem::take(&mut prompt.blocks), prompt.structured_output.is_some()) {
        Ok(plan) => plan,
        Err(error) => {
            session.close_after_turn(false).await;
            // The replay limit is measured in bytes, not model tokens.
            let message = if converted.inbound_protocol == "anthropic_messages" {
                format!("prompt is too long: {error}")
            } else {
                error.to_string()
            };
            return Ok(Some(agy_context_rejection(crate::context_capacity::CONTEXT_ERROR, &message, &converted.inbound_protocol)));
        }
    };
    let selected = match session.choose_model(&selection, models).await {
        Ok(selected) if !prompt.has_image || session.images => selected,
        Ok(_) => {
            session.close_after_turn(false).await;
            return Ok(Some(supplier_execution_error_payload(&request_conversion_failure(
                "capability_mismatch: This agy session does not accept images",
            ))));
        }
        Err(error) => {
            session.close_after_turn(false).await;
            let status = error
                .downcast_ref::<RpcError>()
                .map_or(502, |err| err.status);
            return Ok(Some(preflight_error(&error, status, "agy_model_selection_failed")));
        }
    };
    let upstream_model = selected.id;
    if selection.disabled {
        // The shared Gemini converter describes a native HTTP approximation.
        // For ACP, report the setting actually available on this account.
        faults.retain(|fault| fault.code != "reasoning_disable_approximated");
        if let Some(detail) = &selected.disable_adjustment {
            faults.push(ImprovementFault::endpoint_adjustment(
                "reasoning_disable_approximated",
                "antigravity",
                "agy_acp",
                &converted.inbound_protocol,
                "gemini_native",
                &model,
                "reasoning",
                detail,
            ));
        }
    }
    let response_id = format!("agy-{}", uuid::Uuid::new_v4().simple());
    if let Some(bridge) = &mut bridge
        && let Err(error) = bridge.wait_for_list().await
    {
        session.close_after_turn(false).await;
        return Ok(Some(agy_local_failure(
            502,
            "agy_tools_unavailable",
            &error.to_string(),
            false,
        )));
    }
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::CONTENT_TYPE,
        reqwest::header::HeaderValue::from_static("text/event-stream"),
    );
    let mut parts: Vec<Value> = Vec::new();
    let mut received = false;
    let mut produced = false;
    let mut started = false;
    let mut returned_bytes = 0;
    let mut terminal_bytes = [bytes::Bytes::new(), bytes::Bytes::new()];
    let mut buffered_bytes = 0;
    let mut message_text = MessageText::default();
    let mut usage = TurnUsage::default();
    let mut confirmed_end = false;
    let mut reply = AssistantReply::default();
    let mut reusable_reply = true;
    let mut prepare_ms = None;
    let mut first_text_ms = None;
    let mut first_output_ms = None;
    let mut stop = None;
    let turn = async {
        let downstream_closed = || async {
            match outbound {
                Some((sender, _)) => sender.closed().await,
                None => std::future::pending().await,
            }
        };
        if let Some(bridge) = &mut bridge {
            bridge.start_turn();
        }
        tokio::select! {
            biased;
            _ = downstream_closed() => anyhow::bail!("Antigravity request cancelled by downstream"),
            result = session.seed_history(submission.history, &mut bridge, &mut usage) => result?,
        }
        let request_id = session
            .begin(
                "session/prompt",
                json!({
                    "sessionId": session.id,
                    "prompt": submission.current,
                }),
            )
            .await?;
        prepare_ms = Some(elapsed_millis_u64(started_at));
        loop {
            let mut part = None;
            let mut receipt = None;
            tokio::select! {
                biased;
                _ = downstream_closed() => anyhow::bail!("Antigravity request cancelled by downstream"),
                call = next_call(&mut bridge) => {
                    received = true;
                    part = Some(json!({"functionCall":call?}));
                    first_output_ms.get_or_insert_with(|| elapsed_millis_u64(started_at));
                    stop = Some("STOP");
                    session.cancel().await?;
                    // Some CLI versions include measured usage with the cancelled
                    // turn. The caller owns the tool result even without a receipt.
                    if let Ok(Ok(result)) = tokio::time::timeout(
                        std::time::Duration::from_secs(2), session.reply(request_id)
                    ).await {
                        confirmed_end = result["stopReason"] == "cancelled";
                        receipt = Some(result);
                    }
                }
                frame = session.next(request_id) => {
                    let frame = frame?;
                    received = true;
                    match frame {
                        Frame::Update(update) => {
                            let thought = match update["sessionUpdate"].as_str() {
                                Some("agent_message_chunk") => false,
                                Some("agent_thought_chunk") if !selected.hide_thoughts => true,
                                _ => continue,
                            };
                            anyhow::ensure!(update["content"]["type"] == "text", "agy returned an unsupported output part");
                            let text = update["content"]["text"].as_str().context("missing agy output text")?;
                            if text.is_empty() { continue; }
                            if thought {
                                part = Some(json!({"text":text,"thought":true}));
                            } else {
                                let ready = message_text.push(text);
                                if ready.is_empty() { continue; }
                                part = Some(json!({"text":ready}));
                            }
                        }
                        Frame::Done(result) => {
                            confirmed_end = result["stopReason"] == "end_turn";
                            stop = Some(match result["stopReason"].as_str() {
                                Some("end_turn") => "STOP",
                                Some("max_tokens" | "max_turn_requests") => "MAX_TOKENS",
                                Some("refusal") => "SAFETY",
                                _ => anyhow::bail!("agy did not complete the prompt"),
                            });
                            receipt = Some(result);
                        }
                    }
                }
            }
            if let Some(receipt) = receipt {
                usage.record(&receipt);
            }
            let tool_call = part
                .as_ref()
                .is_some_and(|p| p.get("functionCall").is_some());
            let final_answer = stop == Some("STOP") && !tool_call;
            let mut event_parts = Vec::new();
            if stop.is_some() {
                // Read the receipt above even when the CLI's final line is an error.
                // Tool handoffs, refusals and token limits retain any unfinished line.
                let tail = message_text.finish(final_answer)?;
                anyhow::ensure!(
                    !prompt.requires_tool || tool_call,
                    "agy ended the turn without the required client tool call"
                );
                if !tail.is_empty() {
                    event_parts.push(json!({"text":tail}));
                }
            }
            event_parts.extend(part);
            if !event_parts.is_empty() {
                first_output_ms.get_or_insert_with(|| elapsed_millis_u64(started_at));
                if first_text_ms.is_none() && event_parts.iter().any(|p| p["thought"] != true && p["text"].as_str().is_some_and(|s| !s.is_empty())) {
                    first_text_ms = Some(elapsed_millis_u64(started_at));
                }
            }
            if continuation.is_some() && reusable_reply {
                reusable_reply = reply.observe(&event_parts);
            }
            produced |= !event_parts.is_empty();
            if let Some(output) = &mut prompt.structured_output {
                output
                    .observe(&event_parts, final_answer)
                    .map_err(|cause| {
                        execution_failure(
                            "response_protocol_convert",
                            "upstream_provider",
                            "invalid_structured_output",
                            true,
                            true,
                            started,
                            produced,
                            recommendation("deny", "review", "none", "review", "none"),
                            cause,
                        )
                    })?;
            }
            if stop == Some("STOP") && !produced {
                anyhow::bail!("agy ended the turn without returning any content");
            }
            if let Some((sender, id)) = outbound {
                let mut candidate = json!({"index":0});
                if !event_parts.is_empty() {
                    candidate["content"] = json!({"role":"model","parts":event_parts});
                }
                if let Some(stop) = stop {
                    candidate["finishReason"] = stop.into();
                }
                let mut event =
                    json!({"responseId":response_id,"modelVersion":model,"candidates":[candidate]});
                if !usage.metadata.is_null() {
                    event["usageMetadata"] = usage.metadata.clone();
                }
                let bytes = renderer.push(format!("data: {event}\n\n").as_bytes());
                if let Some(message) = renderer.failure() {
                    anyhow::bail!("{message}");
                }
                returned_bytes += bytes.len();
                if stop.is_some() {
                    terminal_bytes[0] = bytes;
                } else {
                    send_subscription_stream_chunk(
                        sender, id, 200, &headers, &mut started, &faults, &bytes,
                    ).await?;
                }
            } else {
                for part in event_parts {
                    buffered_bytes += part["text"]
                        .as_str()
                        .map_or_else(|| part.to_string().len(), str::len);
                    anyhow::ensure!(
                        buffered_bytes <= crate::protocol::stream::MAX_STREAM_BYTES,
                        "buffered agy response exceeds the response size limit"
                    );
                    // Coalesce adjacent deltas. Keep text, thoughts and calls in their original order.
                    if let Some(last) = parts.last_mut()
                        && last["thought"] == part["thought"]
                        && let Some(text) = part["text"].as_str()
                        && let Some(Value::String(previous)) = last.get_mut("text")
                    {
                        previous.push_str(text);
                    } else {
                        parts.push(part);
                    }
                }
            }
            if stop.is_some() {
                break;
            }
        }
        if outbound.is_some() {
            let tail = renderer.finish();
            if let Some(message) = renderer.failure() {
                anyhow::bail!("{message}");
            }
            returned_bytes += tail.len();
            terminal_bytes[1] = tail;
        }
        Ok::<_, anyhow::Error>(())
    };
    let processing = tokio::time::timeout(crate::MODEL_REQUEST_TIMEOUT, turn)
        .await
        .context("Antigravity ACP prompt timed out")
        .and_then(|result| result);
    if processing.is_err() && stop.is_none() && session.prompt_dispatched {
        let _ = session.cancel().await;
    }
    let prompt_dispatched = session.prompt_dispatched;
    let saved = Running { session, bridge }.finish_turn(
        processing.is_ok() && confirmed_end && reusable_reply && continuation.is_some()
    ).await;
    let record_session = |payload: &mut serde_json::Map<String, Value>| {
        payload.insert("upstream_transport".into(), "agy_acp".into());
        payload.insert("agy_reused_turns".into(), reused_turns.into());
        payload.insert("agy_session_mode".into(), session_mode.as_str().into());
        if let Some(ms) = prepare_ms { payload.insert("agy_prepare_ms".into(), ms.into()); }
        if let Some(ms) = first_text_ms { payload.insert("agy_first_text_ms".into(), ms.into()); }
        if let Some(ms) = first_output_ms {
            payload.insert("first_meaningful_event_ms".into(), ms.into());
            payload.insert("routing_latency_ms".into(), ms.into());
        }
    };
    let mut measured = upstream_usage_from_value("gemini_native", &json!({"usageMetadata":usage.metadata}));
    if let Some(measured) = &mut measured {
        measured.cache_write_tokens = usage.cache_write;
        measured.input_tokens_include_cache_write = true;
    }
    if let Err(error) = processing {
        if outbound.is_some_and(|(s, _)| s.is_closed()) {
            return Err(error);
        }
        if matches!(
            error.downcast_ref::<crate::upstream_transport::UpstreamTransportError>(),
            Some(crate::upstream_transport::UpstreamTransportError::ProbeBudgetExceeded)
        ) {
            let mut payload = agy_local_failure(503, "probe_budget_exhausted", &error.to_string(), prompt_dispatched);
            attach_upstream_usage(&mut payload, measured.as_ref());
            record_session(&mut payload);
            return Ok(Some(payload));
        }
        let notice = error.downcast_ref::<TerminalNotice>().copied();
        let status = notice
            .map(|n| n.status)
            .or_else(|| error.downcast_ref::<RpcError>().map(|e| e.status))
            .unwrap_or(502);
        let message = error.to_string();
        let rejected = matches!(status, 400 | 401 | 403 | 429);
        let invalid_output = error
            .downcast_ref::<SupplierExecutionFailure>()
            .is_some_and(|failure| failure.evidence.error_code == "invalid_structured_output");
        let mut payload = if let Some(notice) = notice {
            let mut payload = subscription_wire_error_response(status, notice.code, &message);
            let failure = execution_failure(
                "upstream_stream",
                notice.fault_domain,
                notice.code,
                true,
                true,
                started,
                produced,
                recommendation("deny", "review", "none", "review", "none"),
                &message,
            );
            attach_execution_evidence(&mut payload, &execution_evidence_for_error(&failure));
            payload.insert("safe_to_retry_same_channel".into(), false.into());
            payload
        } else if invalid_output {
            supplier_execution_error_payload(&error)
        } else {
            let failure = execution_failure(
                "upstream_stream",
                if rejected {
                    "upstream_provider"
                } else {
                    "transport"
                },
                if rejected {
                    "agy_prompt_failed"
                } else {
                    "ambiguous_transport"
                },
                true,
                received || rejected,
                started,
                produced,
                recommendation(
                    "deny",
                    "review",
                    "none",
                    if rejected { "eligible" } else { "ineligible" },
                    if rejected && !produced {
                        "other_channel"
                    } else {
                        "none"
                    },
                ),
                &message,
            );
            supplier_execution_error_payload(&failure)
        };
        attach_upstream_usage(&mut payload, measured.as_ref());
        record_session(&mut payload);
        if notice.is_some() || !rejected || produced {
            payload.insert("safe_to_retry_other_channel".into(), false.into());
        }
        payload
            .get_mut("wire")
            .expect("execution error wire envelope")["status"] = status.into();
        attach_improvement_faults(&mut payload, &faults);
        if let Some((sender, id)) = outbound
            && started
        {
            let _ =
                append_subscription_wire_audit(config, path, body, &payload, started_at.elapsed());
            let code = if let Some(notice) = notice {
                notice.code
            } else if invalid_output {
                "invalid_structured_output"
            } else {
                "agy_prompt_failed"
            };
            let bytes = renderer.fail(code, message);
            send_subscription_stream_chunk(
                sender,
                id,
                status,
                &headers,
                &mut started,
                &faults,
                &bytes,
            )
            .await?;
            send_supplier_message(
                sender,
                SupplierMessage {
                    output_credit: None,
                    id: id.into(),
                    kind: "error".into(),
                    payload,
                },
            )
            .await?;
            return Ok(None);
        }
        return Ok(Some(payload));
    }
    let mut native = json!({"responseId":response_id,"modelVersion":model,"candidates":[{
        "index":0,"content":{"role":"model","parts":parts},"finishReason":stop
    }]});
    if !usage.metadata.is_null() {
        native["usageMetadata"] = usage.metadata;
    }
    let raw = native.to_string();
    let mut payload = if outbound.is_some() {
        subscription_wire_response_payload(200, "text/event-stream", String::new())
    } else {
        let response = response_body_from_target_as_inbound_with_report_with_tools(
            &raw,
            &converted.inbound_protocol,
            "gemini_native",
            &model,
            &converted.tool_mapping,
        )
        .map_err(|e| response_conversion_failure(false, produced, e))?;
        returned_bytes = response.body.len();
        faults.extend(response.faults);
        subscription_wire_response_payload(200, "application/json", response.body)
    };
    payload.insert("upstream_model".into(), upstream_model.into());
    record_session(&mut payload);
    payload.insert("response_body_bytes".into(), returned_bytes.into());
    attach_upstream_usage(&mut payload, measured.as_ref());
    attach_improvement_faults(&mut payload, &faults);
    anyhow::ensure!(!outbound.is_some_and(|(sender, _)| sender.is_closed()),
        "Antigravity request cancelled by downstream");
    // An API client can submit its tool result as soon as it sees the last
    // SSE event. Make its continuation available before releasing that event.
    if let (Some(key), Some(saved)) = (continuation, saved) {
        key.park(reply, saved);
    }
    if let Some((sender, id)) = outbound {
        for bytes in terminal_bytes {
            send_subscription_stream_chunk(sender, id, 200, &headers, &mut started, &faults, &bytes).await?;
        }
        finish_subscription_stream(sender, id, 200, &headers, &mut started, &faults, measured.as_ref()).await?;
        let _ = append_subscription_wire_audit(config, path, body, &payload, started_at.elapsed());
        Ok(None)
    } else {
        Ok(Some(payload))
    }
}
