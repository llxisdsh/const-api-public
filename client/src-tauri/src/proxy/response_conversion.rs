pub(crate) async fn response_from_target_as_inbound(
    resp: reqwest::Response,
    inbound_protocol: &str,
    target_protocol: &str,
    model: &str,
    stream_requested: bool,
    tool_mapping: crate::protocol::conversion::ToolWireMap,
) -> Result<warp::reply::Response> {
    let mut status = warp::http::StatusCode::from_u16(resp.status().as_u16())?;
    let mut interrupted = false;
    let mut headers = resp.headers().clone();
    let content_type = response_content_type(&resp);
    if status.is_success() && stream_requested && content_type.contains("event-stream") {
        // Rendering a different protocol changes the byte length of the stream.
        headers.remove(reqwest::header::CONTENT_LENGTH);
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("text/event-stream"),
        );
        let converter = inbound_sse_stream_converter(inbound_protocol, target_protocol, model)?.with_tool_mapping(tool_mapping);
        return response_from_converted_reqwest_stream(
            status,
            &headers,
            resp.bytes_stream(),
            converter,
        );
    }
    let raw = if content_type.contains("event-stream") {
        crate::sse_buffer::read_sse_body_with_limits(resp).await?
    } else {
        resp.text().await?
    };
    let failure_payload = (!status.is_success()).then(|| {
        let mut payload =
            subscription_http_response_payload(status.as_u16(), &content_type, raw.clone());
        insert_subscription_route_model_failure_evidence(
            &mut payload,
            status.as_u16(),
            &raw,
            Some(model),
        );
        payload
    });
    let body = if !status.is_success() {
        if inbound_protocol != target_protocol
            && content_type.to_ascii_lowercase().contains("json")
            && let Ok(converted) = upstream_http_error_for_inbound(
                &raw,
                status.as_u16(),
                inbound_protocol,
                target_protocol,
                model,
            )
        {
            headers.remove(reqwest::header::CONTENT_LENGTH);
            headers.remove(reqwest::header::CONTENT_ENCODING);
            headers.insert(
                reqwest::header::CONTENT_TYPE,
                reqwest::header::HeaderValue::from_static("application/json"),
            );
            converted.body
        } else {
            raw
        }
    } else if content_type.contains("event-stream") {
        if stream_requested {
            headers.insert(
                reqwest::header::CONTENT_TYPE,
                reqwest::header::HeaderValue::from_static("text/event-stream"),
            );
            if tool_mapping.is_empty() {
                convert_complete_sse(raw.as_bytes(), target_protocol, inbound_protocol, model)?
            } else {
                let mut converter = inbound_sse_stream_converter(inbound_protocol, target_protocol, model)?.with_tool_mapping(tool_mapping);
                let mut output = converter.push(raw.as_bytes()).to_vec();
                output.extend_from_slice(&converter.finish());
                String::from_utf8(output)?
            }
        } else {
            headers.insert(
                reqwest::header::CONTENT_TYPE,
                reqwest::header::HeaderValue::from_static("application/json"),
            );
            let converted = sse_body_from_target_as_inbound_with_report_with_tools(&raw, inbound_protocol, target_protocol, model, &tool_mapping)?;
            interrupted = converted.interrupted;
            converted.body
        }
    } else if stream_requested {
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("text/event-stream"),
        );
        sse_body_from_target_body_as_inbound_with_report_with_tools(&raw, inbound_protocol, target_protocol, model, &tool_mapping)?.body
    } else {
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        );
        let converted = response_body_from_target_as_inbound_with_report_with_tools(&raw, inbound_protocol, target_protocol, model, &tool_mapping)?;
        interrupted = converted.interrupted;
        converted.body
    };
    if interrupted {
        status = warp::http::StatusCode::from_u16(499)?;
    }
    let mut response = response_from_body(status, &headers, body.into())?;
    if interrupted {
        response.extensions_mut().insert(LocalRetryForbidden);
    }
    if let Some(payload) = failure_payload.as_ref() {
        attach_local_model_failure_evidence(&mut response, payload);
    }
    Ok(response)
}

pub(crate) enum InboundSseStreamConverter {
    Passthrough,
    Canonical(Box<crate::protocol::stream::StreamConverter>),
}

impl InboundSseStreamConverter {
    pub(crate) fn with_tool_mapping(self, mapping: crate::protocol::conversion::ToolWireMap) -> Self {
        match self {
            Self::Canonical(converter) => Self::Canonical(Box::new((*converter).with_tool_mapping(mapping))),
            other => other,
        }
    }
    pub(crate) fn push(&mut self, chunk: &[u8]) -> bytes::Bytes {
        match self {
            Self::Passthrough => bytes::Bytes::copy_from_slice(chunk),
            Self::Canonical(converter) => converter.push(chunk),
        }
    }

    pub(crate) fn finish(&mut self) -> bytes::Bytes {
        match self {
            Self::Passthrough => bytes::Bytes::new(),
            Self::Canonical(converter) => converter.finish(),
        }
    }

    pub(crate) fn fail(
        &mut self,
        code: &'static str,
        message: impl Into<String>,
    ) -> bytes::Bytes {
        let message = message.into();
        match self {
            Self::Canonical(converter) => converter.fail(code, message),
            Self::Passthrough => bytes::Bytes::from(format!(
                "event: error\ndata: {}\n\n",
                serde_json::json!({
                    "type":"error",
                    "error":{"type":code,"message":message}
                })
            )),
        }
    }

    pub(crate) fn failure(&self) -> Option<String> {
        match self {
            Self::Passthrough => None,
            Self::Canonical(converter) => converter.failure().map(ToString::to_string),
        }
    }

    pub(crate) fn interrupted(&self) -> bool {
        matches!(self, Self::Canonical(converter) if converter.interrupted)
    }

    pub(crate) fn take_notices(
        &mut self,
    ) -> Vec<crate::protocol::stream::StreamConversionNotice> {
        match self {
            Self::Passthrough => Vec::new(),
            Self::Canonical(converter) => converter.take_notices(),
        }
    }
}

pub(crate) fn inbound_sse_stream_converter(
    inbound_protocol: &str,
    target_protocol: &str,
    model: &str,
) -> Result<InboundSseStreamConverter> {
    let inbound = crate::protocol::kind::ProtocolKind::parse(inbound_protocol)?;
    let target = crate::protocol::kind::ProtocolKind::parse(target_protocol)?;
    Ok(if inbound == target {
        InboundSseStreamConverter::Passthrough
    } else {
        InboundSseStreamConverter::Canonical(Box::new(
            crate::protocol::stream::stream_converter(target, inbound, model),
        ))
    })
}

fn response_from_converted_reqwest_stream<S>(
    status: warp::http::StatusCode,
    headers: &reqwest::header::HeaderMap,
    stream: S,
    converter: InboundSseStreamConverter,
) -> Result<warp::reply::Response>
where
    S: Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
{
    let stream: BoxStream<'static, Result<bytes::Bytes, reqwest::Error>> = Box::pin(stream);
    let converted = futures_util::stream::unfold(
        (stream, converter, false),
        |(mut stream, mut converter, done)| async move {
            if done {
                return None;
            }
            loop {
                let next = match tokio::time::timeout(
                    Duration::from_secs(
                        crate::protocol::stream::STREAM_INACTIVITY_TIMEOUT_SECS,
                    ),
                    stream.next(),
                )
                .await
                {
                    Ok(next) => next,
                    Err(_) => {
                        let error = converter.fail(
                            "stream_inactivity_timeout",
                            "upstream stream produced no event before the inactivity deadline",
                        );
                        return Some((Ok(error), (stream, converter, true)));
                    }
                };
                let Some(next) = next else {
                    break;
                };
                match next {
                    Ok(chunk) => {
                        let converted = converter.push(&chunk);
                        if !converted.is_empty() {
                            let done = converter.interrupted();
                            return Some((Ok(converted), (stream, converter, done)));
                        }
                    }
                    Err(error) => return Some((Err(error), (stream, converter, true))),
                }
            }
            let tail = converter.finish();
            (!tail.is_empty()).then_some((Ok(tail), (stream, converter, true)))
        },
    );
    response_from_stream(status, headers, converted)
}

pub(crate) struct ReportedResponseConversion {
    pub(crate) body: String,
    pub(crate) faults: Vec<ImprovementFault>,
    pub(crate) interrupted: bool,
}

fn buffered_response_conversion(
    result: std::result::Result<
        crate::protocol::NonStreamConversion,
        crate::protocol::ProtocolFacadeError,
    >,
    upstream: crate::protocol::kind::ProtocolKind,
    caller: crate::protocol::kind::ProtocolKind,
    model: &str,
    mut faults: Vec<ImprovementFault>,
) -> Result<ReportedResponseConversion> {
    let converted = match result {
        Ok(converted) => converted,
        Err(error) if error.code() == "response_interrupted" => {
            return Ok(ReportedResponseConversion {
                body: crate::protocol::adapters::interrupted_response_body(caller).to_string(),
                faults,
                interrupted: true,
            });
        }
        Err(error) => return Err(error.into()),
    };
    faults.extend(improvement_faults_from_conversion_plan(
        &converted.plan,
        upstream.as_str(),
        caller.as_str(),
        model,
    ));
    Ok(ReportedResponseConversion {
        body: serde_json::to_string(&converted.body)?,
        faults,
        interrupted: false,
    })
}

pub(crate) fn improvement_faults_from_stream_notices(
    notices: Vec<crate::protocol::stream::StreamConversionNotice>,
    source_protocol: &str,
    target_protocol: &str,
    model: &str,
) -> Vec<ImprovementFault> {
    notices
        .into_iter()
        .map(|notice| {
            ImprovementFault::conversion_warning(
                notice.code,
                source_protocol,
                target_protocol,
                model,
                &notice.path,
                &notice.summary,
            )
        })
        .collect()
}

// Tests without tool remapping use these convenience wrappers. Runtime callers
// retain the request's ToolWireMap through the *_with_tools entry points.
#[cfg(test)]
pub(crate) fn response_body_from_target_as_inbound(
    raw: &str,
    inbound_protocol: &str,
    target_protocol: &str,
    model: &str,
) -> Result<String> {
    Ok(response_body_from_target_as_inbound_with_report(
        raw,
        inbound_protocol,
        target_protocol,
        model,
    )?
    .body)
}

pub(crate) fn response_body_from_target_as_inbound_with_report(
    raw: &str,
    inbound_protocol: &str,
    target_protocol: &str,
    model: &str,
) -> Result<ReportedResponseConversion> {
    response_body_from_target_as_inbound_with_report_with_tools(
        raw,
        inbound_protocol,
        target_protocol,
        model,
        &Default::default(),
    )
}

pub(crate) fn upstream_http_error_for_inbound(
    raw: &str,
    status: u16,
    inbound: &str,
    target: &str,
    model: &str,
) -> Result<ReportedResponseConversion> {
    let value: serde_json::Value = serde_json::from_str(raw)?;
    anyhow::ensure!(
        crate::upstream_failure::error_object(&value).is_some(),
        "unrecognized upstream error envelope"
    );
    let caller = crate::protocol::kind::ProtocolKind::parse(inbound)?;
    let upstream = crate::protocol::kind::ProtocolKind::parse(target)?;
    let (source_context, inbound_context) = response_contexts(upstream, caller, model);
    let mut response = crate::protocol::decode_response(upstream, &value, &source_context)?;
    if let Some(error) = &mut response.error {
        // Some gateways reuse context_length_exceeded for byte limits. A
        // request-size rejection or TPM throttle must not trigger compaction.
        if status == 413 {
            error.provider_code = Some("request_too_large".into());
        } else if status == 429
            && matches!(
                error.provider_code.as_deref().unwrap_or(&error.code),
                "context_length_exceeded" | "context_window_exceeded" | "model_context_window_exceeded"
                    | "invalid_request_error" | "provider_error"
            )
        {
            error.provider_code = Some("rate_limit_exceeded".into());
        }
    }
    let converted = crate::protocol::convert_canonical_response(
        upstream, caller, response, &value, &source_context, &inbound_context,
    );
    let mut converted = buffered_response_conversion(converted, upstream, caller, model, Vec::new())?;
    let mut body: serde_json::Value = serde_json::from_str(&converted.body)?;
    anyhow::ensure!(
        body.get("error").is_some_and(serde_json::Value::is_object),
        "converted body omitted upstream error"
    );
    if inbound == "gemini_native" {
        body["error"]["code"] = status.into();
        converted.body = serde_json::to_string(&body)?;
    }
    Ok(converted)
}

pub(crate) fn response_body_from_target_as_inbound_with_report_with_tools(
    raw: &str,
    inbound_protocol: &str,
    target_protocol: &str,
    model: &str,
    tool_mapping: &crate::protocol::conversion::ToolWireMap,
) -> Result<ReportedResponseConversion> {
    let inbound = crate::protocol::kind::ProtocolKind::parse(inbound_protocol)?;
    let target = crate::protocol::kind::ProtocolKind::parse(target_protocol)?;
    if inbound == target {
        return Ok(ReportedResponseConversion {
            body: raw.to_string(),
            faults: Vec::new(),
            interrupted: false,
        });
    }
    let value = serde_json::from_str(raw)?;
    let (source_context, inbound_context) = response_contexts(target, inbound, model);
    let converted = if tool_mapping.is_empty() {
        crate::protocol::convert_response_non_stream(target, inbound, &value, &source_context, &inbound_context)
    } else {
        let mut response = crate::protocol::decode_response(target, &value, &source_context)?;
        tool_mapping.restore_response(&mut response)?;
        crate::protocol::convert_canonical_response(target, inbound, response, &value, &source_context, &inbound_context)
    };
    buffered_response_conversion(converted, target, inbound, model, Vec::new())
}

#[cfg(test)]
mod http_error_projection_tests {
    use super::*;
    #[tokio::test]
    async fn local_buffered_interruption_preserves_native_item_or_returns_caller_error() {
        let body = serde_json::json!({"id":"resp-1","model":"model","status":"incomplete",
            "incomplete_details":{"reason":"steered"},"output":[{"type":"function_call","name":"lookup",
            "call_id":"call-1","arguments":"{","status":"incomplete"}]});
        let sse = format!(
            "data: {}\n\n",
            serde_json::json!({"type":"response.incomplete","response":body})
        );
        let buffered =
            sse_body_from_target_as_inbound(&sse, "openai_responses", "openai_responses", "model")
                .unwrap();
        let native: serde_json::Value = serde_json::from_str(&buffered).unwrap();
        assert_eq!(native["output"][0]["arguments"], "{");
        assert_eq!(native["output"][0]["status"], "incomplete");
        for (mime, entity) in [
            ("application/json", body.to_string()),
            ("text/event-stream", sse),
        ] {
            let upstream = warp::http::Response::builder()
                .header("content-type", mime)
                .body(entity)
                .unwrap()
                .into();
            let response = response_from_target_as_inbound(
                upstream,
                "gemini_native",
                "openai_responses",
                "model",
                false,
                Default::default(),
            )
            .await
            .unwrap();
            assert_eq!(response.status().as_u16(), 499);
            assert!(response.extensions().get::<LocalRetryForbidden>().is_some());
            let bytes = http_body_util::BodyExt::collect(response.into_body())
                .await
                .unwrap()
                .to_bytes();
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(value["error"]["status"], "CANCELLED");
        }
    }

    #[test]
    fn cross_protocol_errors_keep_the_http_status_and_plain_unknown_bodies_stay_raw() {
        for (status, kind) in [(413, "request_too_large"), (429, "rate_limit_error")] {
            let converted = upstream_http_error_for_inbound(
                r#"{"error":{"type":"invalid_request_error","code":"context_length_exceeded","message":"request exceeds a limit"}}"#,
                status, "anthropic_messages", "openai_responses", "test",
            ).unwrap();
            let body: serde_json::Value = serde_json::from_str(&converted.body).unwrap();
            assert_eq!(body["error"]["type"], kind);
            assert_eq!(body["error"]["message"], "request exceeds a limit");
        }
        let projected = upstream_http_error_for_inbound(
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"quota exhausted"}}"#,
            429,
            "gemini_native",
            "anthropic_messages",
            "test",
        )
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&projected.body).unwrap();
        assert_eq!(value["error"]["code"], 429);
        assert_eq!(value["error"]["message"], "quota exhausted");
        assert!(
            upstream_http_error_for_inbound(
                r#"{"message":"gateway failure"}"#,
                502,
                "openai_chat",
                "gemini_native",
                "test"
            )
            .is_err()
        );
    }
}

#[cfg(test)]
pub(crate) fn sse_body_from_target_as_inbound(
    raw: &str,
    inbound_protocol: &str,
    target_protocol: &str,
    model: &str,
) -> Result<String> {
    Ok(sse_body_from_target_as_inbound_with_report(
        raw,
        inbound_protocol,
        target_protocol,
        model,
    )?
    .body)
}

pub(crate) fn sse_body_from_target_as_inbound_with_report(
    raw: &str,
    inbound_protocol: &str,
    target_protocol: &str,
    model: &str,
) -> Result<ReportedResponseConversion> {
    sse_body_from_target_as_inbound_with_report_with_tools(raw, inbound_protocol, target_protocol, model, &Default::default())
}

pub(crate) fn sse_body_from_target_as_inbound_with_report_with_tools(
    raw: &str,
    inbound_protocol: &str,
    target_protocol: &str,
    model: &str,
    tool_mapping: &crate::protocol::conversion::ToolWireMap,
) -> Result<ReportedResponseConversion> {
    let inbound = crate::protocol::kind::ProtocolKind::parse(inbound_protocol)?;
    let target = crate::protocol::kind::ProtocolKind::parse(target_protocol)?;
    let (mut response, notices) =
        canonical_response_from_target_sse_with_notices(raw.as_bytes(), target, model)?;
    if inbound != target {
        tool_mapping.restore_response(&mut response)?;
    }
    let faults = improvement_faults_from_stream_notices(
        notices,
        target.as_str(),
        inbound.as_str(),
        model,
    );
    if inbound == target {
        let context = crate::protocol::adapters::AdapterContext::runtime(
            format!("response:{}", target.as_str()),
            "response-upstream",
            None,
            model,
        );
        let body = crate::protocol::encode_response(
            target,
            &response,
            &crate::protocol::conversion::ConversionPlan::native_passthrough(target),
            &context,
        )
        .map_err(|error| anyhow!("{}: {error}", error.code()))?;
        return Ok(ReportedResponseConversion {
            body: serde_json::to_string(&body)?,
            faults,
            interrupted: false,
        });
    }
    let (source_context, inbound_context) = response_contexts(target, inbound, model);
    let converted = crate::protocol::convert_canonical_response(
        target,
        inbound,
        response,
        &serde_json::Value::Null,
        &source_context,
        &inbound_context,
    );
    buffered_response_conversion(converted, target, inbound, model, faults)
}

#[cfg(test)]
pub(crate) fn sse_body_from_target_body_as_inbound(
    raw: &str,
    inbound_protocol: &str,
    target_protocol: &str,
    model: &str,
) -> Result<String> {
    Ok(sse_body_from_target_body_as_inbound_with_report(
        raw,
        inbound_protocol,
        target_protocol,
        model,
    )?
    .body)
}

pub(crate) fn sse_body_from_target_body_as_inbound_with_report(
    raw: &str,
    inbound_protocol: &str,
    target_protocol: &str,
    model: &str,
) -> Result<ReportedResponseConversion> {
    sse_body_from_target_body_as_inbound_with_report_with_tools(raw, inbound_protocol, target_protocol, model, &Default::default())
}

pub(crate) fn sse_body_from_target_body_as_inbound_with_report_with_tools(
    raw: &str,
    inbound_protocol: &str,
    target_protocol: &str,
    model: &str,
    tool_mapping: &crate::protocol::conversion::ToolWireMap,
) -> Result<ReportedResponseConversion> {
    let inbound = crate::protocol::kind::ProtocolKind::parse(inbound_protocol)?;
    let target = crate::protocol::kind::ProtocolKind::parse(target_protocol)?;
    let source_context = crate::protocol::adapters::AdapterContext::runtime(
        format!("response:{}", target.as_str()),
        "response-upstream",
        None,
        model,
    );
    let value = serde_json::from_str(raw)?;
    let mut response = crate::protocol::decode_response(target, &value, &source_context)
        .map_err(|error| anyhow!("{}: {error}", error.code()))?;
    if inbound != target {
        if target == crate::protocol::kind::ProtocolKind::OpenAiResponses {
            response.omit_unfinished_responses_tools();
        }
        tool_mapping.restore_response(&mut response)?;
    }
    let (events, mut notices) =
        crate::protocol::stream::events_from_response_with_notices(&response)?;
    notices.extend(crate::protocol::stream::stream_rendering_notices(
        &events, inbound, None,
    ));
    let faults = improvement_faults_from_stream_notices(
        notices,
        target.as_str(),
        inbound.as_str(),
        model,
    );
    Ok(ReportedResponseConversion {
        body: render_events_with_source(&events, target, inbound, model)?,
        faults,
        interrupted: inbound != crate::protocol::kind::ProtocolKind::OpenAiResponses
            && response.finish.reason == crate::protocol::ir::FinishReason::Cancelled,
    })
}

#[cfg(test)]
pub(crate) fn canonical_stream_events_from_target_sse(
    raw: &str,
    target_protocol: &str,
    model: &str,
) -> Result<Vec<crate::protocol::ir::CanonicalStreamEvent>> {
    let target = crate::protocol::kind::ProtocolKind::parse(target_protocol)?;
    parse_stream_events(raw.as_bytes(), target, model)
}

pub(crate) fn sse_stream_from_target_as_inbound_with_report(
    raw: &str,
    inbound_protocol: &str,
    target_protocol: &str,
    model: &str,
) -> Result<ReportedResponseConversion> {
    let mut converter = inbound_sse_stream_converter(inbound_protocol, target_protocol, model)?;
    let mut output = converter.push(raw.as_bytes()).to_vec();
    output.extend_from_slice(&converter.finish());
    if let Some(error) = converter.failure() {
        return Err(anyhow!(error));
    }
    Ok(ReportedResponseConversion {
        body: String::from_utf8(output)?,
        interrupted: converter.interrupted(),
        faults: improvement_faults_from_stream_notices(
            converter.take_notices(),
            target_protocol,
            inbound_protocol,
            model,
        ),
    })
}

#[cfg(test)]
pub(crate) fn sse_from_canonical_stream_events(
    events: &[crate::protocol::ir::CanonicalStreamEvent],
    inbound_protocol: &str,
    model: &str,
) -> Result<String> {
    let inbound = crate::protocol::kind::ProtocolKind::parse(inbound_protocol)?;
    render_events_with_source(events, None, inbound, model)
}

#[cfg(test)]
pub(crate) fn sse_from_canonical_stream_events_with_source(
    events: &[crate::protocol::ir::CanonicalStreamEvent],
    source_protocol: &str,
    inbound_protocol: &str,
    model: &str,
) -> Result<String> {
    let source = crate::protocol::kind::ProtocolKind::parse(source_protocol)?;
    let inbound = crate::protocol::kind::ProtocolKind::parse(inbound_protocol)?;
    render_events_with_source(events, source, inbound, model)
}

fn convert_complete_sse(
    raw: &[u8],
    source: &str,
    target: &str,
    model: &str,
) -> Result<String> {
    let source = crate::protocol::kind::ProtocolKind::parse(source)?;
    let target = crate::protocol::kind::ProtocolKind::parse(target)?;
    if source == target {
        return String::from_utf8(raw.to_vec()).map_err(Into::into);
    }
    let events = parse_stream_events(raw, source, model)?;
    render_events_with_source(&events, source, target, model)
}

fn parse_stream_events(
    raw: &[u8],
    protocol: crate::protocol::kind::ProtocolKind,
    model: &str,
) -> Result<Vec<crate::protocol::ir::CanonicalStreamEvent>> {
    Ok(parse_stream_events_with_notices(raw, protocol, model)?.0)
}

fn parse_stream_events_with_notices(
    raw: &[u8],
    protocol: crate::protocol::kind::ProtocolKind,
    model: &str,
) -> Result<(
    Vec<crate::protocol::ir::CanonicalStreamEvent>,
    Vec<crate::protocol::stream::StreamConversionNotice>,
)> {
    let mut parser = crate::protocol::stream::StreamParser::new(protocol, model);
    let mut events = parser.push(raw)?;
    events.extend(parser.finish()?);
    Ok((events, parser.take_notices()))
}

fn canonical_response_from_target_sse_with_notices(
    raw: &[u8],
    protocol: crate::protocol::kind::ProtocolKind,
    model: &str,
) -> Result<(
    crate::protocol::ir::CanonicalResponseV2,
    Vec<crate::protocol::stream::StreamConversionNotice>,
)> {
    let mut parser = crate::protocol::stream::StreamParser::new(protocol, model).retaining_partial_tools();
    let mut accumulator = crate::protocol::stream::CanonicalAccumulator::new();
    for event in parser.push(raw)?.into_iter().chain(parser.finish()?) {
        accumulator.push(&event)?;
    }
    Ok((accumulator.finish()?, parser.take_notices()))
}

fn render_events_with_source(
    events: &[crate::protocol::ir::CanonicalStreamEvent],
    source: impl Into<Option<crate::protocol::kind::ProtocolKind>>,
    protocol: crate::protocol::kind::ProtocolKind,
    model: &str,
) -> Result<String> {
    let mut renderer = crate::protocol::stream::StreamRenderer::new(protocol, model);
    if let Some(source) = source.into() {
        renderer = renderer.with_source_protocol(source);
    }
    let mut output = Vec::new();
    for event in events {
        output.extend_from_slice(&renderer.push(event)?);
    }
    output.extend_from_slice(&renderer.finish()?);
    String::from_utf8(output).map_err(Into::into)
}

fn response_contexts(
    source: crate::protocol::kind::ProtocolKind,
    target: crate::protocol::kind::ProtocolKind,
    model: &str,
) -> (
    crate::protocol::adapters::AdapterContext,
    crate::protocol::adapters::AdapterContext,
) {
    (
        crate::protocol::adapters::AdapterContext::runtime(
            format!("response:{}", source.as_str()),
            "response-upstream",
            None,
            model,
        ),
        crate::protocol::adapters::AdapterContext::runtime(
            format!("response:{}", target.as_str()),
            "response-inbound",
            None,
            model,
        ),
    )
}

#[cfg(test)]
pub(crate) fn responses_body_to_chat_body(raw: &str, model: &str) -> Result<String> {
    response_body_from_target_as_inbound(raw, "openai_chat", "openai_responses", model)
}

#[cfg(test)]
pub(crate) fn anthropic_message_to_chat_body(raw: &str, model: &str) -> Result<String> {
    response_body_from_target_as_inbound(raw, "openai_chat", "anthropic_messages", model)
}

#[cfg(test)]
pub(crate) fn gemini_native_response_to_chat_body(raw: &str, model: &str) -> Result<String> {
    response_body_from_target_as_inbound(raw, "openai_chat", "gemini_native", model)
}
