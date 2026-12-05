fn is_codex_responses_lite_rejection(status: u16, raw: &str) -> bool {
    if status != 400 {
        return false;
    }
    let lower = raw.to_ascii_lowercase();
    lower.contains("x-openai-internal-codex-responses-lite")
        && (lower.contains("not supported") || lower.contains("unsupported"))
}

pub(crate) struct OpenAiSubscriptionExchange {
    pub(crate) response: reqwest::Response,
    pub(crate) request_body: String,
    pub(crate) faults: Vec<ImprovementFault>,
    send_started: std::time::Instant,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_openai_subscription_endpoint(
    client: &Client,
    config: &SupplierConfig,
    channel: &ChannelConfig,
    url: &str,
    endpoint_body: &str,
    compact: bool,
    source_protocol: &str,
    model: &str,
    provider: &str,
    cache_identity: Option<&str>,
    request_headers: Option<&reqwest::header::HeaderMap>,
) -> Result<OpenAiSubscriptionExchange> {
    use reqwest::ResponseBuilderExt;

    let grok = provider == "grok";
    let mut prepared = if grok {
        ReportedSubscriptionDialectAdjustment {
            body: openai_subscription_body_with_cache_identity(endpoint_body, cache_identity)?,
            faults: Vec::new(),
            applied_lite: false,
        }
    } else {
        prepare_codex_subscription_endpoint_request(
            config,
            endpoint_body,
            compact,
            model,
            cache_identity,
            request_headers,
        )?
    };
    let (token, credential, _) = if grok {
        ensure_grok_subscription_access_token(client, channel).await?
    } else {
        ensure_openai_subscription_access_token(client, channel).await?
    };
    let token_url = if grok {
        GROK_OAUTH_TOKEN_URL
    } else {
        OPENAI_OAUTH_TOKEN_URL
    };
    let send_started = std::time::Instant::now();
    let mut retried = false;
    loop {
        let mut response = send_openai_subscription_response_request(
            client,
            channel,
            url,
            &token,
            &credential,
            &prepared.body,
            token_url,
            provider,
            request_headers,
        )
        .await?;
        if response.status() == reqwest::StatusCode::BAD_REQUEST {
            crate::upstream_failure::log_reasoning_rejection(
                &channel.id,
                "openai_responses",
                400,
                prepared.body.as_bytes(),
            );
            // Classification consumes the error body. Retain its original bytes
            // and repeated headers so either caller can forward it unchanged.
            let mut buffered = http::Response::builder()
                .status(response.status())
                .version(response.version())
                .url(response.url().clone())
                .body(())?;
            *buffered.headers_mut() = std::mem::take(response.headers_mut());
            buffered
                .extensions_mut()
                .extend(std::mem::take(response.extensions_mut()));
            let bytes = response.bytes().await?;
            let raw = String::from_utf8_lossy(&bytes);
            if !retried && prepared.applied_lite && is_codex_responses_lite_rejection(400, &raw) {
                // Only a Lite prefix generated here has a known standard form.
                crate::detection::observe_openai_subscription_responses_lite_rejection(
                    config, model,
                );
                // A caller without a conversation ID received one on the first
                // attempt. Restore its metadata when rebuilding the original input.
                let metadata = top_level_json_raw_token(prepared.body.as_bytes(), "client_metadata")
                    .context("prepared Responses Lite request is missing client_metadata")?;
                let retry_body =
                    rewrite_top_level_json_field(endpoint_body, "client_metadata", metadata, true)?;
                prepared = prepare_codex_subscription_endpoint_request_with_lite_override(
                    config,
                    &retry_body,
                    compact,
                    model,
                    cache_identity,
                    request_headers,
                    Some(false),
                )?;
                retried = true;
                continue;
            }
            if let Some(fault) = ImprovementFault::unrecovered_provider_rejection(
                provider,
                url,
                source_protocol,
                "openai_responses",
                model,
                400,
                &raw,
            ) {
                prepared.faults.push(fault);
            }
            response = buffered.map(|_| bytes).into();
        }
        if retried {
            prepared.faults.push(ImprovementFault::endpoint_retry(
                "codex_responses_lite_rejected_fallback", "openai", "chatgpt_codex_subscription",
                source_protocol, "openai_responses", model, "$", 400, response.status().is_success(),
                "The model rejected the Responses Lite dialect before execution; CONST API retried once with the standard Responses dialect",
            ));
        }
        return Ok(OpenAiSubscriptionExchange {
            response,
            request_body: prepared.body,
            faults: prepared.faults,
            send_started,
        });
    }
}

#[cfg(test)]
pub(crate) async fn forward_openai_subscription_stream_request(
    client: &Client,
    config: &SupplierConfig,
    msg_id: &str,
    path: &str,
    body: &str,
    outbound: &SupplierOutbound,
    upstream_override: Option<&str>,
) -> Result<Option<serde_json::Map<String, serde_json::Value>>> {
    let cache_identity = subscription_body_cache_identity(body);
    forward_openai_subscription_stream_request_with_capacity(
        client,
        config,
        msg_id,
        path,
        body,
        outbound,
        upstream_override,
        None,
        cache_identity.as_deref(),
        None,
    )
    .await
}

pub(crate) async fn forward_openai_subscription_stream_request_with_capacity(
    client: &Client,
    config: &SupplierConfig,
    msg_id: &str,
    path: &str,
    body: &str,
    outbound: &SupplierOutbound,
    upstream_override: Option<&str>,
    capacity: Option<SubscriptionRequestCapacity>,
    cache_identity: Option<&str>,
    request_headers: Option<&reqwest::header::HeaderMap>,
) -> Result<Option<serde_json::Map<String, serde_json::Value>>> {
    let started_at = std::time::Instant::now();
    let provider = subscription_provider_from_config(config);
    let grok = provider == "grok";
    let _safety_guard = match subscription_safety_enter_with_capacity(
        config,
        body,
        capacity.unwrap_or_else(|| SubscriptionRequestCapacity::for_path(path)),
    ) {
        Ok(guard) => guard,
        Err(payload) => {
            let _ =
                append_subscription_wire_audit(config, path, body, &payload, started_at.elapsed());
            return Ok(Some(payload));
        }
    };
    if subscription_inbound_protocol(path).is_none() {
        let payload = subscription_wire_error_response(
            501,
            "subscription_stream_not_supported",
            "OpenAI account subscription could not identify the inbound protocol",
        );
        let _ = append_subscription_wire_audit(config, path, body, &payload, started_at.elapsed());
        return Ok(Some(payload));
    }
    let channel = channel_from_supplier("subscription-runtime".to_string(), config);
    let model = channel_upstream_model_for_request(
        &channel,
        requested_model_from_body_or_path(body, path).as_deref(),
    );
    let conversion_body = json_body_with_stream(body, false).unwrap_or_else(|_| body.to_string());
    let conversion = upstream_request_for_api_format_with_profiles_report(
        "openai_responses",
        path,
        &conversion_body,
        &model,
        &config.capability_profiles,
    )
    .map_err(request_conversion_failure)?;
    let mut improvement_faults = conversion.faults;
    let upstream_body = conversion.body;
    let inbound_protocol = conversion.inbound_protocol;
    let target_protocol = conversion.target_protocol;
    debug_assert_eq!(target_protocol, "openai_responses");
    let endpoint_body = json_body_with_stream(&upstream_body, true)?;
    let url = upstream_override.map(str::to_string).unwrap_or_else(|| {
        if grok {
            GROK_RESPONSES_URL.to_string()
        } else {
            codex_responses_url()
        }
    });
    let attempt = send_openai_subscription_endpoint(
        client,
        config,
        &channel,
        &url,
        &endpoint_body,
        false,
        &inbound_protocol,
        &model,
        &provider,
        cache_identity,
        request_headers,
    )
    .await?;
    let upstream_send_started = attempt.send_started;
    let upstream_send_ms = elapsed_millis_u64(upstream_send_started);
    improvement_faults.extend(attempt.faults);
    let upstream_body_for_log = attempt.request_body;
    let resp = attempt.response;
    let status = resp.status().as_u16();
    let content_type = response_content_type(&resp);
    if !(200..300).contains(&status) {
        let headers = resp.headers().clone();
        let raw = resp.text().await?;
        let mut payload = subscription_wire_response_payload_with_header_map(
            status,
            &content_type,
            raw.clone(),
            &headers,
            false,
        );
        attach_improvement_faults(&mut payload, &improvement_faults);
        let returned_body = subscription_wire_body_text(&payload);
        insert_subscription_exchange_metrics(
            &mut payload,
            body,
            &upstream_body_for_log,
            &raw,
            &returned_body,
        );
        let _ = append_supplier_raw_exchange_log(
            config,
            &provider,
            path,
            &url,
            body,
            &upstream_body_for_log,
            status,
            &content_type,
            &raw,
            &content_type,
            &returned_body,
            None,
        );
        let _ = append_subscription_wire_audit(config, path, body, &payload, started_at.elapsed());
        return Ok(Some(payload));
    }
    let stream_headers = subscription_stream_headers(resp.headers());
    let mut started = false;
    let mut stream = SupplierByteStreamBatcher::new(resp.bytes_stream());
    let mut converter =
        inbound_sse_stream_converter(&inbound_protocol, "openai_responses", &model)?;
    let mut upstream_utf8 = crate::protocol::stream::Utf8ChunkDecoder::new();
    let mut converted_utf8 = crate::protocol::stream::Utf8ChunkDecoder::new();
    let mut grok_ping_filter = grok.then(GrokResponsesPingFilter::default);
    let capture_raw = raw_debug_logs_enabled();
    let mut terminal_raw = SubscriptionOutputCapture::new(capture_raw);
    let mut converted_raw = SubscriptionOutputCapture::new(capture_raw);
    let mut timed_out = false;
    let mut output = crate::protocol::stream::DeliveredStreamOutput::new(&inbound_protocol);
    let mut read_error = None;
    let mut upstream_usage = SupplierUpstreamUsageAccumulator::new("openai_responses");
    let mut continuation =
        (!grok).then(|| CodexHttpContinuationCollector::new(config, &upstream_body_for_log));
    let body_read_started = std::time::Instant::now();
    let mut stream_debug = SubscriptionStreamDebug {
        upstream_send_ms,
        ..Default::default()
    };
    let mut timing_sse_decoder = Some(crate::protocol::stream::SseDecoder::default());
    loop {
        let batch = match stream.next().await {
            Ok(SupplierStreamRead::Chunk(batch)) => batch,
            Ok(SupplierStreamRead::End) => break,
            Err(error) => {
                read_error = Some(error);
                break;
            }
            Ok(SupplierStreamRead::InactivityTimeout) => {
                timed_out = true;
                let failed = converter.fail(
                    "stream_inactivity_timeout",
                    "upstream stream produced no event before the inactivity deadline",
                );
                let text = converted_utf8.push(&failed)?;
                if started && !text.is_empty() {
                    converted_raw.push_str(&text);
                    send_subscription_stream_chunk(
                        outbound,
                        msg_id,
                        status,
                        &stream_headers,
                        &mut started,
                        &improvement_faults,
                        text.as_bytes(),
                    )
                    .await?;
                    output.observe(text.as_bytes());
                }
                break;
            }
        };
        let chunk = batch.bytes;
        if stream_debug.first_body_chunk_ms.is_none() {
            stream_debug.first_body_chunk_ms = Some(elapsed_millis_u64(body_read_started));
        }
        stream_debug.upstream_chunk_count += batch.source_chunks;
        stream_debug.upstream_response_bytes += chunk.len();
        stream_debug.largest_upstream_chunk_bytes = stream_debug
            .largest_upstream_chunk_bytes
            .max(batch.largest_source_chunk);
        if let Some(decoder) = timing_sse_decoder.as_mut() {
            if let Ok(frames) = decoder.push(&chunk) {
                for frame in frames {
                    let elapsed = elapsed_millis_u64(upstream_send_started);
                    stream_debug.first_sse_event_ms.get_or_insert(elapsed);
                    if responses_sse_event_is_meaningful(&frame.data) {
                        stream_debug.first_meaningful_event_ms = Some(elapsed);
                        timing_sse_decoder = None;
                        break;
                    }
                }
            }
        }
        upstream_usage.push(&chunk);
        terminal_raw.push_str(&upstream_utf8.push(&chunk)?);
        if let Some(continuation) = continuation.as_mut() {
            let _ = continuation.push(config, &chunk);
        }
        let (converter_input, _) = if let Some(filter) = grok_ping_filter.as_mut() {
            filter.push(&chunk)
        } else {
            (chunk.to_vec(), true)
        };
        if converter_input.is_empty() {
            continue;
        }
        let converted = converter.push(&converter_input);
        let conversion_failed = converter.failure().is_some();
        if conversion_failed && !started {
            break;
        }
        if converted.is_empty() {
            continue;
        }
        let text = converted_utf8.push(&converted)?;
        if text.is_empty() {
            continue;
        }
        converted_raw.push_str(&text);
        send_subscription_stream_chunk(
            outbound,
            msg_id,
            status,
            &stream_headers,
            &mut started,
            &improvement_faults,
            text.as_bytes(),
        )
        .await?;
        output.observe(text.as_bytes());
        if conversion_failed {
            break;
        }
    }
    stream_debug.body_read_ms = elapsed_millis_u64(body_read_started);
    if read_error.is_none() {
        terminal_raw.push_str(&upstream_utf8.finish()?);
        if let Some(continuation) = continuation.as_mut() {
            let _ = continuation.finish(config);
        }
        if let Some(filter) = grok_ping_filter.as_mut() {
            let (filtered_tail, _) = filter.finish();
            if !filtered_tail.is_empty() {
                let converted = converter.push(&filtered_tail);
                if !converted.is_empty() {
                    let text = converted_utf8.push(&converted)?;
                    if !text.is_empty() {
                        converted_raw.push_str(&text);
                        send_subscription_stream_chunk(
                            outbound,
                            msg_id,
                            status,
                            &stream_headers,
                            &mut started,
                            &improvement_faults,
                            text.as_bytes(),
                        )
                        .await?;
                        output.observe(text.as_bytes());
                    }
                }
            }
        }
        let tail = converter.finish();
        let conversion_failed = converter.failure().is_some();
        let mut tail_text = String::new();
        if !conversion_failed || started {
            tail_text = converted_utf8.push(&tail)?;
            tail_text.push_str(&converted_utf8.finish()?);
        }
        if !tail_text.is_empty() {
            converted_raw.push_str(&tail_text);
            send_subscription_stream_chunk(
                outbound,
                msg_id,
                status,
                &stream_headers,
                &mut started,
                &improvement_faults,
                tail_text.as_bytes(),
            )
            .await?;
            output.observe(tail_text.as_bytes());
        }
    }
    improvement_faults.extend(improvement_faults_from_stream_notices(
        converter.take_notices(),
        "openai_responses",
        &inbound_protocol,
        &model,
    ));
    let (upstream_usage, observed_error, _) = upstream_usage.finish_subscription();
    let mut terminal_error = subscription_stream_terminal_payload(
        observed_error, &converter, read_error.as_ref(), timed_out, started, output.produced,
    );
    if !started {
        if let Some(payload) = terminal_error.as_mut() {
            attach_improvement_faults(payload, &improvement_faults);
        }
    }
    let mut payload = terminal_error.clone().unwrap_or_else(|| {
        subscription_wire_response_payload(status, "text/event-stream", String::new())
    });
    attach_improvement_faults(&mut payload, &improvement_faults);
    attach_upstream_usage(&mut payload, upstream_usage.as_ref());
    let error_body = terminal_error.as_ref().map(subscription_wire_body_text).unwrap_or_default();
    insert_subscription_exchange_metrics_with_returned_bytes(
        &mut payload,
        body,
        &upstream_body_for_log,
        &error_body,
        stream_debug.upstream_response_bytes,
        converted_raw.len(),
    );
    insert_subscription_stream_debug_metrics(&mut payload, &stream_debug);
    let _ = append_supplier_raw_exchange_log(
        config,
        &provider,
        path,
        &url,
        body,
        &upstream_body_for_log,
        status,
        &content_type,
        terminal_raw.as_str(),
        "text/event-stream",
        converted_raw.as_str(),
        Some(&stream_debug),
    );
    let _ = append_subscription_wire_audit(config, path, body, &payload, started_at.elapsed());
    if let Some(payload) = terminal_error {
        if !started {
            return Ok(Some(payload));
        }
        send_supplier_message(
            outbound,
            SupplierMessage {
                output_credit: None,
                id: msg_id.to_string(),
                kind: "error".to_string(),
                payload,
            },
        )
        .await?;
    } else {
        finish_subscription_stream(
            outbound,
            msg_id,
            status,
            &stream_headers,
            &mut started,
            &improvement_faults,
            upstream_usage.as_ref(),
        )
        .await?;
    }
    Ok(None)
}

#[cfg(test)]
pub(crate) async fn forward_openai_subscription_buffered_request(
    client: &Client,
    config: &SupplierConfig,
    path: &str,
    body: &str,
    stream_response: bool,
    upstream_override: Option<&str>,
) -> Result<serde_json::Map<String, serde_json::Value>> {
    let cache_identity = subscription_body_cache_identity(body);
    forward_openai_subscription_buffered_request_with_capacity(
        client,
        config,
        path,
        body,
        stream_response,
        upstream_override,
        None,
        cache_identity.as_deref(),
        None,
    )
    .await
}

pub(crate) async fn forward_openai_subscription_buffered_request_with_capacity(
    client: &Client,
    config: &SupplierConfig,
    path: &str,
    body: &str,
    stream_response: bool,
    upstream_override: Option<&str>,
    capacity: Option<SubscriptionRequestCapacity>,
    cache_identity: Option<&str>,
    request_headers: Option<&reqwest::header::HeaderMap>,
) -> Result<serde_json::Map<String, serde_json::Value>> {
    let started_at = std::time::Instant::now();
    let provider = subscription_provider_from_config(config);
    let grok = provider == "grok";
    let _safety_guard = match subscription_safety_enter_with_capacity(
        config,
        body,
        capacity.unwrap_or_else(|| SubscriptionRequestCapacity::for_path(path)),
    ) {
        Ok(guard) => guard,
        Err(payload) => {
            let _ =
                append_subscription_wire_audit(config, path, body, &payload, started_at.elapsed());
            return Ok(payload);
        }
    };
    if subscription_inbound_protocol(path).is_none() {
        let payload = subscription_wire_error_response(
            501,
            "subscription_stream_not_supported",
            "OpenAI account subscription could not identify the inbound protocol",
        );
        let _ = append_subscription_wire_audit(config, path, body, &payload, started_at.elapsed());
        return Ok(payload);
    }
    let channel = channel_from_supplier("subscription-runtime".to_string(), config);
    let model = channel_upstream_model_for_request(
        &channel,
        requested_model_from_body_or_path(body, path).as_deref(),
    );
    let compact = !grok && is_openai_responses_compact_path(path);
    let conversion_body = if compact {
        json_body_without_stream(body).unwrap_or_else(|_| body.to_string())
    } else {
        json_body_with_stream(body, false).unwrap_or_else(|_| body.to_string())
    };
    let conversion = upstream_request_for_api_format_with_profiles_report(
        "openai_responses",
        path,
        &conversion_body,
        &model,
        &config.capability_profiles,
    )
    .map_err(request_conversion_failure)?;
    let mut improvement_faults = conversion.faults;
    let upstream_body = conversion.body;
    let inbound_protocol = conversion.inbound_protocol;
    let target_protocol = conversion.target_protocol;
    debug_assert_eq!(target_protocol, "openai_responses");
    let endpoint_body = if compact {
        json_body_without_stream(&upstream_body)?
    } else {
        json_body_with_stream(&upstream_body, true)?
    };
    let base_url = upstream_override.map(str::to_string).unwrap_or_else(|| {
        if grok {
            GROK_RESPONSES_URL.to_string()
        } else {
            codex_responses_url()
        }
    });
    let url = openai_subscription_operation_url(base_url, compact);
    let attempt = send_openai_subscription_endpoint(
        client,
        config,
        &channel,
        &url,
        &endpoint_body,
        compact,
        &inbound_protocol,
        &model,
        &provider,
        cache_identity,
        request_headers,
    )
    .await?;
    improvement_faults.extend(attempt.faults);
    let upstream_body_for_log = attempt.request_body;
    let resp = attempt.response;
    let status = resp.status().as_u16();
    let content_type = response_content_type(&resp);
    let response_headers = resp.headers().clone();
    if !(200..300).contains(&status) {
        let raw = resp.text().await?;
        let mut payload = subscription_wire_response_payload_with_header_map(
            status,
            &content_type,
            raw.clone(),
            &response_headers,
            false,
        );
        attach_improvement_faults(&mut payload, &improvement_faults);
        let returned_body = subscription_wire_body_text(&payload);
        insert_subscription_exchange_metrics(
            &mut payload,
            body,
            &upstream_body_for_log,
            &raw,
            &returned_body,
        );
        let _ = append_supplier_raw_exchange_log(
            config,
            &provider,
            path,
            &url,
            body,
            &upstream_body_for_log,
            status,
            &content_type,
            &raw,
            &content_type,
            &returned_body,
            None,
        );
        let _ = append_subscription_wire_audit(config, path, body, &payload, started_at.elapsed());
        return Ok(payload);
    }

    let raw = crate::sse_buffer::read_sse_body_with_limits(resp).await?;
    let upstream_usage = upstream_usage_from_response("openai_responses", raw.as_bytes());
    if !content_type.contains("event-stream") && !looks_like_sse_body(&raw) {
        if !grok {
            let _ =
                capture_codex_http_subscription_continuation(config, &upstream_body_for_log, &raw);
        }
        let mut payload = subscription_wire_response_payload_with_header_map(
            status,
            &content_type,
            raw.clone(),
            &response_headers,
            false,
        );
        attach_improvement_faults(&mut payload, &improvement_faults);
        attach_upstream_usage(&mut payload, upstream_usage.as_ref());
        let returned_body = subscription_wire_body_text(&payload);
        insert_subscription_exchange_metrics(
            &mut payload,
            body,
            &upstream_body_for_log,
            &raw,
            &returned_body,
        );
        let _ = append_supplier_raw_exchange_log(
            config,
            &provider,
            path,
            &url,
            body,
            &upstream_body_for_log,
            status,
            &content_type,
            &raw,
            &content_type,
            &returned_body,
            None,
        );
        let _ = append_subscription_wire_audit(config, path, body, &payload, started_at.elapsed());
        return Ok(payload);
    }
    if let Some(mut payload) = subscription_terminal_wire_error_payload(&raw) {
        attach_improvement_faults(&mut payload, &improvement_faults);
        attach_upstream_usage(&mut payload, upstream_usage.as_ref());
        let returned_body = subscription_wire_body_text(&payload);
        insert_subscription_exchange_metrics(
            &mut payload,
            body,
            &upstream_body_for_log,
            &raw,
            &returned_body,
        );
        let _ = append_supplier_raw_exchange_log(
            config,
            &provider,
            path,
            &url,
            body,
            &upstream_body_for_log,
            status,
            &content_type,
            &raw,
            &content_type,
            &returned_body,
            None,
        );
        let _ = append_subscription_wire_audit(config, path, body, &payload, started_at.elapsed());
        return Ok(payload);
    }
    if !grok {
        let _ = capture_codex_http_subscription_continuation(config, &upstream_body_for_log, &raw);
    }
    let response_raw = if grok {
        filter_grok_responses_sse(&raw)
    } else {
        raw.clone()
    };
    let response_body = if stream_response {
        if inbound_protocol == target_protocol {
            response_raw.clone()
        } else {
            let converted = canonical_stream_events_from_target_sse_with_report(
                &response_raw,
                &inbound_protocol,
                &target_protocol,
                &model,
            )?;
            improvement_faults.extend(converted.faults);
            sse_from_canonical_stream_events_with_source(
                &converted.events,
                &target_protocol,
                &inbound_protocol,
                &model,
            )?
        }
    } else if inbound_protocol == target_protocol && target_protocol == "openai_responses" {
        match openai_responses_completed_body_from_sse(&response_raw) {
            Ok(body) => body,
            Err(error) => {
                eprintln!(
                    "[const-api][protocol] native Responses stream lacks a complete response body; rebuilding from events: {error}"
                );
                let converted = sse_body_from_target_as_inbound_with_report(
                    &response_raw,
                    &inbound_protocol,
                    &target_protocol,
                    &model,
                )?;
                improvement_faults.extend(converted.faults);
                converted.body
            }
        }
    } else {
        let converted = sse_body_from_target_as_inbound_with_report(
            &response_raw,
            &inbound_protocol,
            &target_protocol,
            &model,
        )?;
        improvement_faults.extend(converted.faults);
        converted.body
    };
    let response_content_type = if stream_response {
        "text/event-stream"
    } else {
        "application/json"
    };
    let returned_body = response_body.clone();
    let mut payload = subscription_wire_response_payload_with_header_map(
        status,
        response_content_type,
        response_body,
        &response_headers,
        true,
    );
    attach_improvement_faults(&mut payload, &improvement_faults);
    attach_upstream_usage(&mut payload, upstream_usage.as_ref());
    insert_subscription_exchange_metrics(
        &mut payload,
        body,
        &upstream_body_for_log,
        &raw,
        &returned_body,
    );
    let _ = append_supplier_raw_exchange_log(
        config,
        &provider,
        path,
        &url,
        body,
        &upstream_body_for_log,
        status,
        &content_type,
        &raw,
        response_content_type,
        &subscription_wire_body_text(&payload),
        None,
    );
    let _ = append_subscription_wire_audit(config, path, body, &payload, started_at.elapsed());
    Ok(payload)
}

#[cfg(test)]
mod openai_subscription_recovery_tests {
    use super::*;

    #[test]
    fn recognizes_only_the_pre_execution_responses_lite_rejection() {
        assert!(is_codex_responses_lite_rejection(
            400,
            r#"{"error":{"message":"This model is not supported when using X-OpenAI-Internal-Codex-Responses-Lite."}}"#,
        ));
        assert!(!is_codex_responses_lite_rejection(
            400,
            r#"{"error":{"message":"Unsupported parameter: temperature"}}"#,
        ));
        assert!(!is_codex_responses_lite_rejection(
            429,
            "X-OpenAI-Internal-Codex-Responses-Lite is not supported",
        ));
    }
}
