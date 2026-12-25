use crate::channel_surface::{
    ChannelSurfaceTarget, channel_protocol_target, channel_surface_target, parse_http_surface_base,
    validate_channel_v2,
};
use crate::detection::gemini_openai_base;
use crate::model::ChannelConfig;
use crate::proxy::{json_body_with_stream, upstream_request_for_api_format_with_profiles_report};
use crate::supplier::{
    IMAGE_RESPONSE_FORMAT_HEADER, anthropic_body_with_automatic_cache, bedrock_anthropic_base,
    join_upstream_url, openai_body_with_cache_identity, requested_model_from_body_or_path,
    rewrite_supplier_body_model, supplier_target_stream_requested,
    supplier_upstream_model_for_request, supplier_upstream_path, top_level_json_bool,
};
use crate::surface::{ApiOperation, ApiRoute, resolve_api_route};
use crate::{
    SKIP_LOCAL_SHORT_CIRCUIT_HEADER, USE_LOCAL_SHORT_CIRCUIT_HEADER, supplier_from_channel,
};
use anyhow::{Context, Result, anyhow};
use bytes::Bytes;
use reqwest::{Client, Method, Response, Url, header::HeaderMap};
use std::{error::Error as StdError, fmt};

const TOKEN_COUNT_ESTIMATED_HEADER: &str = "x-const-api-token-count-estimated";

pub(crate) struct ChannelRequest {
    pub(crate) method: Method,
    pub(crate) path: String,
    pub(crate) raw_query: String,
    pub(crate) has_query: bool,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Bytes,
    pub(crate) stream_requested: Option<bool>,
    pub(crate) selected_upstream_model: Option<String>,
    pub(crate) selected_target_protocol: Option<String>,
    pub(crate) cache_identity: Option<String>,
    pub(crate) safety_identifier: Option<String>,
}

#[derive(Debug)]
pub(crate) struct ChannelExecution {
    pub(crate) tool_mapping: crate::protocol::conversion::ToolWireMap,
    pub(crate) response: Response,
    pub(crate) inbound_protocol: Option<String>,
    pub(crate) target_protocol: String,
    pub(crate) upstream_model: String,
    pub(crate) inbound_stream_requested: bool,
    pub(crate) native_passthrough: bool,
    pub(crate) opaque: bool,
    pub(crate) improvement_faults: Vec<crate::supplier::ImprovementFault>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChannelExecutionErrorCode {
    AmbiguousTransport,
    UpstreamRejected,
    ConversionFailed,
    SurfaceOperationNotSupported,
    AuthenticationFailed,
    UpstreamTimeout,
    ContextCapacityExceeded {
        protocol: &'static str,
        code: &'static str,
    },
}

impl ChannelExecutionErrorCode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::AmbiguousTransport => "ambiguous_transport",
            Self::UpstreamRejected => "upstream_rejected",
            Self::ConversionFailed => "conversion_failed",
            Self::SurfaceOperationNotSupported => "surface_operation_not_supported",
            Self::AuthenticationFailed => "authentication_failed",
            Self::UpstreamTimeout => "upstream_timeout",
            Self::ContextCapacityExceeded { code, .. } => code,
        }
    }
}

#[derive(Debug)]
struct ChannelExecutionError {
    code: ChannelExecutionErrorCode,
    message: String,
    source: Option<Box<dyn StdError + Send + Sync>>,
}

impl fmt::Display for ChannelExecutionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ChannelExecutionError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.source
            .as_deref()
            .map(|source| source as &(dyn StdError + 'static))
    }
}

fn execution_error(code: ChannelExecutionErrorCode, error: impl fmt::Display) -> anyhow::Error {
    anyhow::Error::new(ChannelExecutionError {
        code,
        message: error.to_string(),
        source: None,
    })
}

fn execution_error_with_source(
    code: ChannelExecutionErrorCode,
    error: impl StdError + Send + Sync + 'static,
) -> anyhow::Error {
    anyhow::Error::new(ChannelExecutionError {
        code,
        message: error.to_string(),
        source: Some(Box::new(error)),
    })
}

fn channel_execution_error(error: &anyhow::Error) -> Option<&ChannelExecutionError> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ChannelExecutionError>())
}

pub(crate) fn channel_execution_error_code(error: &anyhow::Error) -> Option<&'static str> {
    channel_execution_error(error).map(|error| error.code.as_str())
}

pub(crate) fn context_rejection(
    error: &anyhow::Error,
) -> Option<(&'static str, serde_json::Value)> {
    let rejection = channel_execution_error(error)?;
    let ChannelExecutionErrorCode::ContextCapacityExceeded { protocol, code } = rejection.code
    else {
        return None;
    };
    Some((
        code,
        crate::context_capacity::rejection_body(protocol, code, &rejection.message),
    ))
}

pub(crate) fn response_conversion_error(error: impl fmt::Display) -> anyhow::Error {
    // The upstream has already answered. Unlike request conversion, this is
    // not a pre-dispatch failure and must not authorize another model call.
    crate::supplier::response_conversion_failure(false, false, error)
}

pub(crate) fn ambiguous_transport_error(error: impl fmt::Display) -> anyhow::Error {
    execution_error(ChannelExecutionErrorCode::AmbiguousTransport, error)
}

pub(crate) fn surface_operation_not_supported_error(error: impl fmt::Display) -> anyhow::Error {
    execution_error(
        ChannelExecutionErrorCode::SurfaceOperationNotSupported,
        error,
    )
}

pub(crate) fn check_request_context_capacity(
    channel: &ChannelConfig,
    path: &str,
    body: &[u8],
    model: &str,
) -> Result<()> {
    let requirement = crate::context_capacity::Requirement::for_request(path, body);
    if let Some(overflow) = requirement.channel_overflow(channel, model) {
        let protocol = resolve_api_route("POST", path.split('?').next().unwrap_or(path), false)
            .and_then(|route| route.protocol)
            .expect("capacity is checked only for generation operations");
        return Err(execution_error(
            ChannelExecutionErrorCode::ContextCapacityExceeded {
                protocol: protocol.as_str(),
                code: overflow.code(),
            },
            overflow.message(),
        ));
    }
    Ok(())
}

// Selection and execution must agree on whether this model has an executable
// dialect. A usable channel default alone is not sufficient for coding gateways.
pub(crate) fn resolve_model_protocol_target(
    channel: &ChannelConfig,
    upstream_model: &str,
    target: ChannelSurfaceTarget,
    explicitly_selected: bool,
    tools: impl FnOnce() -> crate::protocol::openai_compatibility::ToolRequest,
) -> Result<ChannelSurfaceTarget> {
    if channel.source_driver() == crate::source_driver::SourceDriverId::OpenAiApi
        && target.protocol == crate::protocol::kind::ProtocolKind::OpenAiChat
        && tools().requires_responses(upstream_model)
    {
        // Also repair a Chat hint from an adjacent older server version. Both
        // endpoints belong to this channel; never change account/model or drop tools.
        return channel_protocol_target(channel, crate::protocol::kind::ProtocolKind::OpenAiResponses)
            .ok_or_else(|| surface_operation_not_supported_error(format!(
                "OpenAI model {upstream_model} requires an available openai_responses binding for this tool request"
            )));
    }
    let Some(protocol) = crate::coding_gateway::channel_model_protocol(channel, upstream_model)
    else {
        return Ok(target);
    };
    let supported = crate::coding_gateway::catalog_protocol_support(
        &channel.capability_profiles,
        upstream_model,
        target.protocol,
    )
    .unwrap_or_else(|| {
        crate::coding_gateway::model_supports_protocol(
            channel.source_driver(),
            upstream_model,
            target.protocol,
        )
    });
    if supported {
        return Ok(target);
    }
    if explicitly_selected {
        return Err(surface_operation_not_supported_error(format!(
            "selected target {} does not match gateway model {upstream_model} dialect {protocol}",
            target.protocol,
        )));
    }
    if crate::coding_gateway::catalog_protocol_support(
        &channel.capability_profiles,
        upstream_model,
        protocol,
    ) == Some(false)
    {
        return Err(surface_operation_not_supported_error(format!(
            "gateway catalog has no supported target protocol for {upstream_model}",
        )));
    }
    channel_protocol_target(channel, protocol).ok_or_else(|| {
        surface_operation_not_supported_error(format!(
            "gateway model {upstream_model} requires an available {protocol} binding",
        ))
    })
}

impl ChannelExecution {
    #[cfg(test)]
    pub(crate) fn error_code(&self) -> Option<ChannelExecutionErrorCode> {
        match self.response.status().as_u16() {
            200..=299 => None,
            401 | 403 => Some(ChannelExecutionErrorCode::AuthenticationFailed),
            _ => Some(ChannelExecutionErrorCode::UpstreamRejected),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChannelExecutionBackend {
    HttpSurface,
    RetainedSubscription { provider: &'static str },
}

pub(crate) fn channel_execution_backend(
    channel: &ChannelConfig,
    route: &ApiRoute,
) -> Result<ChannelExecutionBackend> {
    if route.operation == ApiOperation::Opaque
        || subscription_uses_local_token_count(channel, route)?
        || (channel.source_driver() == crate::source_driver::SourceDriverId::GrokSubscription
            && crate::supplier::grok_media_operation(route).is_some())
    {
        return Ok(ChannelExecutionBackend::HttpSurface);
    }
    let execution_kind = execution_kind_for_source(channel.source_driver())?;
    Ok(
        match subscription_provider_for_execution_kind(execution_kind) {
            Some(provider) => ChannelExecutionBackend::RetainedSubscription { provider },
            None => ChannelExecutionBackend::HttpSurface,
        },
    )
}

fn subscription_uses_local_token_count(channel: &ChannelConfig, route: &ApiRoute) -> Result<bool> {
    if !matches!(
        route.operation,
        ApiOperation::CountTokens | ApiOperation::ResponsesInputTokens
    ) {
        return Ok(false);
    }
    // Native subscription counters keep their own authentication and wire
    // contracts. Other counters use the same no-I/O estimate as API channels,
    // before retained subscription admission can reject the auxiliary request.
    if channel.source_driver() == crate::source_driver::SourceDriverId::GeminiSubscription
        && channel.subscription.antigravity_agy
    {
        return Ok(true);
    }
    Ok(
        crate::source_driver::source_driver(channel.source_driver())?
            .subscription_contract()
            .is_some_and(|contract| {
                !contract.special_operations.iter().any(|special| {
                    special.surface == route.surface && special.operation == route.operation
                })
            }),
    )
}

pub(crate) fn admit_retained_subscription_operation(
    channel: &ChannelConfig,
    route: &ApiRoute,
    stream: bool,
) -> Result<&'static crate::source_driver::SubscriptionOperationCapability> {
    let mode = if stream {
        crate::source_driver::SubscriptionResponseMode::Sse
    } else {
        crate::source_driver::SubscriptionResponseMode::Buffered
    };
    crate::source_driver::admit_subscription_operation(
        channel.source_driver(),
        route.surface,
        route.operation,
        route.protocol,
        mode,
    )
    .map_err(|error| {
        execution_error(
            ChannelExecutionErrorCode::SurfaceOperationNotSupported,
            error,
        )
    })
}

pub(crate) fn execution_kind_for_source(
    source_driver: crate::source_driver::SourceDriverId,
) -> Result<crate::source_driver::ExecutionKind> {
    Ok(crate::source_driver::source_driver(source_driver)?.execution_kind())
}

pub(crate) fn subscription_provider_for_execution_kind(
    execution_kind: crate::source_driver::ExecutionKind,
) -> Option<&'static str> {
    match execution_kind {
        crate::source_driver::ExecutionKind::OpenAiSubscription => Some("openai"),
        crate::source_driver::ExecutionKind::ClaudeSubscription => Some("claude"),
        crate::source_driver::ExecutionKind::GeminiSubscription => Some("antigravity"),
        crate::source_driver::ExecutionKind::GrokSubscription => Some("grok"),
        crate::source_driver::ExecutionKind::KiroSubscription => Some("kiro"),
        crate::source_driver::ExecutionKind::CursorSubscription => Some("cursor"),
        crate::source_driver::ExecutionKind::HttpSurface => None,
    }
}

pub(crate) async fn execute_channel_request(
    client: &Client,
    channel: &ChannelConfig,
    mut request: ChannelRequest,
) -> Result<ChannelExecution> {
    let inbound_bytes = request.body.len();
    let route = resolve_api_route(
        request.method.as_str(),
        &request.path,
        request_is_websocket(&request.headers),
    )
    .ok_or_else(|| {
        execution_error(
            ChannelExecutionErrorCode::SurfaceOperationNotSupported,
            "request path is outside the configured API surfaces",
        )
    })?;
    let opaque = route.operation == ApiOperation::Opaque;
    if !crate::openrouter::supports_operation(channel.source_driver(), route.operation) {
        return Err(surface_operation_not_supported_error(
            "OpenRouter does not support OpenAI image variations",
        ));
    }
    let image_operation = matches!(
        route.operation,
        ApiOperation::ImagesGenerations | ApiOperation::ImagesEdits
    );
    if image_operation {
        Box::pin(crate::media_request::prepare_supplier_image_request(
            channel.source_driver(),
            route.operation,
            &mut request,
        ))
        .await
        .map_err(|error| execution_error(ChannelExecutionErrorCode::ConversionFailed, error))?;
    }
    if channel.source_driver() == crate::source_driver::SourceDriverId::GrokSubscription
        && crate::supplier::grok_media_operation(&route).is_some()
    {
        return Box::pin(crate::supplier::execute_grok_media_request(
            client, channel, request,
        ))
        .await;
    }
    if !crate::detection::responses_features::channel_allows_path(channel, &request.path) {
        return Err(execution_error(
            ChannelExecutionErrorCode::SurfaceOperationNotSupported,
            "native Responses compaction endpoint was not supported in the channel check",
        ));
    }
    let selected_target_protocol = request
        .selected_target_protocol
        .as_deref()
        // A generation-protocol hint from platform routing must not redirect
        // resource/media operations away from their own API surface.
        .filter(|_| route.protocol.is_some() && route.operation != ApiOperation::EmbedContent)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let mut target = if opaque {
        channel_surface_target(channel, route.surface, route.protocol, true)
    } else if let Some(selected) = selected_target_protocol {
        crate::protocol::kind::ProtocolKind::parse(selected)
            .ok()
            .and_then(|protocol| channel_protocol_target(channel, protocol))
    } else {
        channel_surface_target(channel, route.surface, route.protocol, false)
    }
    .ok_or_else(|| {
        let message = if opaque {
            format!(
                "channel has no verified matching {} surface for opaque operation",
                route.surface.as_str()
            )
        } else if let Some(selected) = selected_target_protocol {
            format!("channel does not expose selected target protocol {selected}")
        } else {
            "channel has no executable API surface".to_string()
        };
        execution_error(
            ChannelExecutionErrorCode::SurfaceOperationNotSupported,
            message,
        )
    })?;
    let target_protocol_is_selected = selected_target_protocol.is_some();
    validate_channel_v2(channel).map_err(|error| {
        execution_error(
            ChannelExecutionErrorCode::SurfaceOperationNotSupported,
            error,
        )
    })?;
    let routing_body =
        crate::media_request::media_routing_body(route.operation, &request.headers, &request.body)
            .await
            .map_err(|error| execution_error(ChannelExecutionErrorCode::ConversionFailed, error))?;
    let requested_model = std::str::from_utf8(&routing_body)
        .ok()
        .and_then(|body| requested_model_from_body_or_path(body, &request.path))
        .or_else(|| requested_model_from_path(&request.path));
    let supplier = supplier_from_channel(channel);
    let mut upstream_model = request
        .selected_upstream_model
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            supplier_upstream_model_for_request(&supplier, requested_model.as_deref())
        });
    if image_operation
        && channel.source_driver() == crate::source_driver::SourceDriverId::OpencodeConsole
    {
        use crate::coding_gateway::ConsoleImageApi;
        match crate::coding_gateway::console_image_api(channel, &upstream_model) {
            Some(ConsoleImageApi::Gemini) => {
                return Err(surface_operation_not_supported_error(
                    "this OpenCode image model uses Gemini generateContent",
                ));
            }
            _ if crate::image_models::ChannelImages::new(channel)
                .supports(&upstream_model, route.operation)
                == Some(false) =>
            {
                return Err(surface_operation_not_supported_error(
                    "the OpenCode model directory does not support this Images operation for the selected model",
                ));
            }
            // Older ID-only catalogs retain their explicit native call path.
            Some(ConsoleImageApi::Openai) | None => {}
            Some(ConsoleImageApi::Xai) => {
                // Only switch paths on the configured origin. Never send the
                // account's bearer credential to a URL supplied by a model row.
                let mut base = Url::parse(&target.base_url)?;
                base.set_path("/inference/xai/v1");
                target.base_url = base.into();
                Box::pin(crate::media_request::prepare_supplier_image_request(
                    crate::source_driver::SourceDriverId::XaiApi,
                    route.operation,
                    &mut request,
                ))
                .await
                .map_err(|e| execution_error(ChannelExecutionErrorCode::ConversionFailed, e))?;
            }
        }
    }
    if !opaque
        && channel.source_driver() == crate::source_driver::SourceDriverId::AnthropicApi
        && target.surface == crate::surface::ApiSurface::Anthropic
    {
        upstream_model = crate::config::without_context_hint(&upstream_model).to_string();
    }
    if route.protocol.is_some() {
        check_request_context_capacity(channel, &request.path, &request.body, &upstream_model)?;
        target = resolve_model_protocol_target(
            channel,
            &upstream_model,
            target,
            target_protocol_is_selected,
            || crate::protocol::openai_compatibility::ToolRequest::from_body(&request.body),
        )?;
    }
    // Adapt only this candidate, after resolving its actual wire protocol.
    // A Chat-only local channel should not lose its place to the market just
    // because Codex advertised optional search. Forced search stays required.
    if route.operation == ApiOperation::Responses
        && !crate::protocol::capability::protocol_wire_supports(
            target.protocol,
            crate::protocol::capability::Feature::HostedWebSearch,
        )
        && let Some(stripped) = crate::proxy::maybe_strip_codex_implicit_web_search_body(
            &request.headers,
            &request.body,
            false,
        )
    {
        request.body = stripped;
    }
    let body_text = std::str::from_utf8(&request.body).ok();
    let inbound_stream_requested = request.stream_requested.unwrap_or_else(|| {
        (route.operation == crate::surface::ApiOperation::AudioSpeech
            && crate::supplier::top_level_json_string(&routing_body, "stream_format").as_deref()
                == Some("sse"))
            || top_level_json_bool(&routing_body, "stream")
                .unwrap_or_else(|| request.path.contains(":streamGenerateContent"))
    });

    let openrouter_images = image_operation
        && channel.source_driver() == crate::source_driver::SourceDriverId::Openrouter;
    if openrouter_images
        && (inbound_stream_requested
            || crate::image_models::ChannelImages::new(channel)
                .supports(&upstream_model, route.operation)
                != Some(true))
    {
        return Err(surface_operation_not_supported_error(
            "OpenRouter requires a buffered image operation declared for this model in the account image directory",
        ));
    }
    let target_protocol = target.protocol.as_str().to_string();
    let inbound_protocol = route.protocol.map(|protocol| protocol.as_str().to_string());
    let upstream_stream_requested = if let Some(inbound_protocol) = &inbound_protocol {
        supplier_target_stream_requested(
            &supplier,
            inbound_protocol,
            &target_protocol,
            inbound_stream_requested,
        )
    } else {
        inbound_stream_requested
    };

    if matches!(
        route.operation,
        ApiOperation::CountTokens | ApiOperation::ResponsesInputTokens
    ) && (subscription_uses_local_token_count(channel, &route)?
        || inbound_protocol
        .as_deref()
        .is_some_and(|inbound| inbound != target_protocol)
        // Gateway token-count support is a local estimate unless an actual
        // upstream operation has been independently verified.
        || (crate::coding_gateway::is_gateway(channel.source_driver())
            && crate::detection::responses_features::operation_support(
                &channel.detection_checks,
                &format!("{}.{}", route.surface.as_str(), route.operation.as_str()),
            ) != Some(true))
        || (route.operation == ApiOperation::ResponsesInputTokens
            && crate::detection::responses_features::operation_support(
                &channel.detection_checks,
                "openai.responses_input_tokens",
            ) == Some(false)))
    {
        let body = body_text.ok_or_else(|| {
            execution_error(
                ChannelExecutionErrorCode::ConversionFailed,
                "token-count operations require a UTF-8 JSON request body",
            )
        })?;
        if route.surface == crate::surface::ApiSurface::Gemini {
            let fields = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(body)
                .map_err(|_| {
                execution_error(
                    ChannelExecutionErrorCode::ConversionFailed,
                    "token-count operations require a JSON object",
                )
            })?;
            if crate::protocol::adapters::gemini_cached_content_names(&fields, true)
                .next()
                .is_some()
            {
                return Err(surface_operation_not_supported_error(
                    "cachedContent contains upstream-only context; token counting requires the cache owner's native countTokens operation and cannot be estimated locally",
                ));
            }
        }
        let estimated = crate::supplier::estimate_subscription_tokens(body).max(1);
        let response_body = match route.surface {
            crate::surface::ApiSurface::Anthropic => serde_json::json!({
                "input_tokens": estimated,
            }),
            crate::surface::ApiSurface::Gemini => serde_json::json!({
                "totalTokens": estimated,
            }),
            crate::surface::ApiSurface::OpenAi => serde_json::json!({
                "object": "response.input_tokens",
                "input_tokens": estimated,
            }),
        };
        let summary = "The selected channel has no equivalent native token-count wire operation; CONST API returned a local estimate without sending a paid model request.";
        let fault = crate::supplier::ImprovementFault::conversion_warning(
            "token_count_locally_estimated",
            inbound_protocol.as_deref().unwrap_or_default(),
            &target_protocol,
            requested_model.as_deref().unwrap_or(&upstream_model),
            &request.path,
            summary,
        );
        let response = http::Response::builder()
            .status(http::StatusCode::OK)
            .header(http::header::CONTENT_TYPE, "application/json")
            .header(TOKEN_COUNT_ESTIMATED_HEADER, "true")
            .body(serde_json::to_vec(&response_body)?)?;
        return Ok(ChannelExecution {
            response: response.into(),
            inbound_protocol: inbound_protocol.clone(),
            target_protocol: inbound_protocol.clone().unwrap_or(target_protocol),
            upstream_model,
            inbound_stream_requested: false,
            native_passthrough: true,
            opaque: false,
            improvement_faults: vec![fault],
            tool_mapping: Default::default(),
        });
    }

    let resource_native_operation = matches!(
        route.operation,
        ApiOperation::RealtimeCallsCreate
            | ApiOperation::RealtimeLiveCallCreate
            | ApiOperation::ResponsesGet
            | ApiOperation::ResponsesDelete
            | ApiOperation::ResponsesCancel
            | ApiOperation::ResponsesInputItems
            | ApiOperation::ConversationsCreate
            | ApiOperation::ConversationsGet
            | ApiOperation::ConversationsUpdate
            | ApiOperation::ConversationsDelete
            | ApiOperation::ConversationItemsCreate
            | ApiOperation::ConversationItemsList
            | ApiOperation::ConversationItemGet
            | ApiOperation::ConversationItemDelete
            | ApiOperation::FilesCreate
            | ApiOperation::FilesList
            | ApiOperation::FilesGet
            | ApiOperation::FilesDelete
            | ApiOperation::FilesContent
            | ApiOperation::UploadsCreate
            | ApiOperation::UploadPartsCreate
            | ApiOperation::UploadsComplete
            | ApiOperation::UploadsCancel
            | ApiOperation::ImagesGenerations
            | ApiOperation::ImagesEdits
            | ApiOperation::ImagesVariations
            | ApiOperation::AudioSpeech
            | ApiOperation::AudioTranscriptions
            | ApiOperation::AudioTranslations
            | ApiOperation::VideosCreate
            | ApiOperation::VideosList
            | ApiOperation::VideosGet
            | ApiOperation::VideosDelete
            | ApiOperation::VideosContent
            | ApiOperation::VideosRemix
            | ApiOperation::VideosEdit
            | ApiOperation::VideosExtend
            | ApiOperation::BatchesCreate
            | ApiOperation::BatchesList
            | ApiOperation::BatchesGet
            | ApiOperation::BatchesCancel
            | ApiOperation::BatchesDelete
            | ApiOperation::BatchesResults
            | ApiOperation::ContentProvenanceChecks
            | ApiOperation::CachedContentsCreate
            | ApiOperation::CachedContentsList
            | ApiOperation::CachedContentsGet
            | ApiOperation::CachedContentsUpdate
            | ApiOperation::CachedContentsDelete
            | ApiOperation::InteractionsCreate
            | ApiOperation::InteractionsGet
            | ApiOperation::InteractionsDelete
            | ApiOperation::InteractionsCancel
    );
    if (resource_native_operation
        || matches!(
            route.operation,
            ApiOperation::Embeddings | ApiOperation::EmbedContent
        ))
        && target.surface != route.surface
    {
        return Err(execution_error(
            ChannelExecutionErrorCode::SurfaceOperationNotSupported,
            "this operation requires a native matching API surface",
        ));
    }
    let mut tool_mapping = crate::protocol::conversion::ToolWireMap::default();
    let (mut upstream_path, mut upstream_body, native_passthrough, improvement_faults) =
        if openrouter_images {
            let body = Box::pin(crate::openrouter::images::request_body(
                route.operation,
                &request.headers,
                request.body.clone(),
                &crate::openrouter::upstream_model(channel, &upstream_model),
            ))
            .await
            .map_err(|e| execution_error(ChannelExecutionErrorCode::ConversionFailed, e))?;
            ("/v1/images".into(), body, true, Vec::new())
        } else if resource_native_operation {
            let body = match (route.operation, body_text) {
                (ApiOperation::CachedContentsCreate, Some(body))
                    if !upstream_model.trim().is_empty() =>
                {
                    let model = format!(
                        "models/{}",
                        upstream_model.trim().trim_start_matches("models/")
                    );
                    Bytes::from(rewrite_supplier_body_model(body, &model))
                }
                _ => request.body.clone(),
            };
            (route.relative_path.clone(), body, true, Vec::new())
        } else if inbound_protocol.is_some() {
            let body = body_text.ok_or_else(|| {
                execution_error(
                    ChannelExecutionErrorCode::ConversionFailed,
                    "known generation operations require a UTF-8 JSON request body",
                )
            })?;
            let conversion_body = if upstream_stream_requested != inbound_stream_requested {
                json_body_with_stream(body, upstream_stream_requested).map_err(|error| {
                    execution_error(ChannelExecutionErrorCode::ConversionFailed, error)
                })?
            } else {
                body.to_string()
            };
            let conversion = upstream_request_for_api_format_with_profiles_report(
                &target_protocol,
                &request.path,
                &conversion_body,
                &upstream_model,
                &channel.capability_profiles,
            )
            .map_err(|error| execution_error(ChannelExecutionErrorCode::ConversionFailed, error))?;
            tool_mapping = conversion.tool_mapping;
            (
                conversion.path,
                Bytes::from(conversion.body),
                conversion.inbound_protocol == conversion.target_protocol
                    && upstream_stream_requested == inbound_stream_requested,
                conversion.faults,
            )
        } else if opaque {
            (
                route.relative_path.clone(),
                request.body.clone(),
                target.surface == route.surface,
                Vec::new(),
            )
        } else {
            let mut body = request.body.clone();
            if !upstream_model.trim().is_empty() {
                if let Ok(text) = std::str::from_utf8(&body) {
                    let rewritten = rewrite_supplier_body_model(text, &upstream_model);
                    body = Bytes::from(rewritten);
                }
            }
            (
                supplier_upstream_path(&route.relative_path, &upstream_model),
                body,
                target.surface == route.surface,
                Vec::new(),
            )
        };

    if channel.source_driver() == crate::source_driver::SourceDriverId::OpenAiApi
        && target.protocol == crate::protocol::kind::ProtocolKind::OpenAiChat
        && inbound_protocol.is_some()
        && !resource_native_operation
    {
        if let Some(normalized) = crate::protocol::openai_compatibility::normalize_chat_token_limit(
            &upstream_body,
            &upstream_model,
        )? {
            upstream_body = Bytes::from(normalized);
        }
    }
    let cross_protocol = inbound_protocol
        .as_deref()
        .is_some_and(|inbound| inbound != target_protocol);
    if cross_protocol
        && channel.source_driver() == crate::source_driver::SourceDriverId::OpenAiApi
        && matches!(
            target.protocol,
            crate::protocol::kind::ProtocolKind::OpenAiResponses
                | crate::protocol::kind::ProtocolKind::OpenAiChat
        )
    {
        if let Some(body) = std::str::from_utf8(&upstream_body).ok() {
            upstream_body = Bytes::from(openai_body_with_cache_identity(
                body,
                request.cache_identity.as_deref(),
            )?);
        }
    }
    if cross_protocol
        && channel.source_driver() == crate::source_driver::SourceDriverId::AnthropicApi
        && target.protocol == crate::protocol::kind::ProtocolKind::AnthropicMessages
    {
        if let Some(body) = std::str::from_utf8(&upstream_body).ok() {
            upstream_body = Bytes::from(anthropic_body_with_automatic_cache(body)?);
        }
    }

    // A native Gemini caller owns the response format, including the REST default.
    // The original query is forwarded separately. Converted streams need SSE upstream.
    if native_passthrough
        && target.protocol == crate::protocol::kind::ProtocolKind::GeminiNative
        && upstream_path.ends_with("?alt=sse")
    {
        upstream_path.truncate(upstream_path.len() - "?alt=sse".len());
    }
    let chat_inference = matches!(
        route.operation,
        ApiOperation::ChatCompletions
            | ApiOperation::Responses
            | ApiOperation::Messages
            | ApiOperation::GenerateContent
            | ApiOperation::StreamGenerateContent
    );
    let opencode_free_inference = chat_inference
        && channel.source_driver() == crate::source_driver::SourceDriverId::OpencodeConsole
        && crate::opencode_client::is_free_model(channel, &upstream_model);
    if opencode_free_inference {
        // Console free models require environment, streaming and bash/read declarations.
        // The adapter preserves caller tools and disables compatibility-only
        // tools for ordinary chat; the executor buffers forced streams for JSON.
        if let Some(body) = crate::opencode_client::apply_free_tier_body_contract(
            target.protocol,
            &upstream_body,
        )
        .map_err(|error| execution_error(ChannelExecutionErrorCode::ConversionFailed, error))?
        {
            upstream_body = Bytes::from(body);
        }
    }
    if route.protocol.is_some() && upstream_body != request.body {
        // Conversion may change output budgets or add tool declarations.
        // Unchanged native requests do not need another parse.
        check_request_context_capacity(channel, &request.path, &upstream_body, &upstream_model)?;
    }
    let url = resolve_target_url(
        channel,
        &target,
        &route,
        &request.method,
        &upstream_path,
        &upstream_model,
    )
    .map_err(|error| {
        execution_error(
            ChannelExecutionErrorCode::SurfaceOperationNotSupported,
            error,
        )
    })?;
    let url = crate::surface_wire::merge_raw_query(&url, &request.raw_query, request.has_query);
    validate_target_url(&url).map_err(|error| {
        execution_error(
            ChannelExecutionErrorCode::SurfaceOperationNotSupported,
            error,
        )
    })?;

    let target_host = Url::parse(&url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_string));
    if channel.source_driver() == crate::source_driver::SourceDriverId::OpenAiApi
        && target_host
            .as_deref()
            .is_some_and(|host| host.eq_ignore_ascii_case("api.openai.com"))
        && matches!(
            target.protocol,
            crate::protocol::kind::ProtocolKind::OpenAiResponses
                | crate::protocol::kind::ProtocolKind::OpenAiChat
        )
    {
        if let Some(identifier) = request.safety_identifier.as_deref() {
            upstream_body = Bytes::from(openai_body_with_safety_identifier(
                &upstream_body,
                identifier,
            ));
        }
    }
    if channel.source_driver() == crate::source_driver::SourceDriverId::AnthropicApi
        && target_host
            .as_deref()
            .is_some_and(|host| host.eq_ignore_ascii_case("api.anthropic.com"))
        && target.protocol == crate::protocol::kind::ProtocolKind::AnthropicMessages
    {
        if let Some(identifier) = request.safety_identifier.as_deref() {
            upstream_body = Bytes::from(anthropic_body_with_safety_identifier(
                &upstream_body,
                identifier,
            ));
        }
    }

    let mut headers = request.headers;
    strip_http_request_headers_for_channel(&mut headers, channel);
    if route
        .protocol
        .is_some_and(|source| source != target.protocol)
    {
        headers.remove("anthropic-version");
        headers.remove("anthropic-beta");
    }
    if target.protocol == crate::protocol::kind::ProtocolKind::OpenAiResponses && !opaque {
        crate::codex_identity::apply_response_exclusions(&mut headers, None);
    }
    crate::coding_gateway::prepare_headers(
        channel,
        route.operation,
        target.protocol,
        &mut headers,
        request.cache_identity.as_deref(),
    );
    crate::openrouter::prepare_headers(
        channel,
        route.operation,
        &mut headers,
        &upstream_body,
        request.cache_identity.as_deref(),
    );
    if !opaque {
        if !headers.contains_key(reqwest::header::CONTENT_TYPE)
            && !native_passthrough
            && (route.protocol.is_some() || !request.body.is_empty())
        {
            headers.insert(
                reqwest::header::CONTENT_TYPE,
                reqwest::header::HeaderValue::from_static("application/json"),
            );
        }
    }
    let siliconflow_images = channel.source_driver()
        == crate::source_driver::SourceDriverId::SiliconflowApi
        && route.operation == ApiOperation::ImagesGenerations;
    if openrouter_images {
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        );
    }
    if (!opaque && !native_passthrough) || siliconflow_images || openrouter_images {
        headers.insert(
            reqwest::header::ACCEPT_ENCODING,
            reqwest::header::HeaderValue::from_static("identity"),
        );
    }
    let managed_auth_channel = prepare_managed_http_auth(client, channel, &mut headers)
        .await
        .map_err(managed_http_auth_error)?;
    let auth_channel = managed_auth_channel.as_ref().unwrap_or(channel);
    if channel.source_driver() != crate::source_driver::SourceDriverId::CopilotSubscription {
        apply_upstream_auth(&mut headers, auth_channel, &target, !opaque).map_err(|error| {
            execution_error(ChannelExecutionErrorCode::AuthenticationFailed, error)
        })?;
    }

    if !opaque && !openrouter_images {
        if let Ok(text) = std::str::from_utf8(&upstream_body) {
            let media_model = matches!(
                route.operation,
                ApiOperation::VideosCreate
                    | ApiOperation::AudioSpeech
                    | ApiOperation::AudioTranscriptions
            )
            .then_some(upstream_model.as_str());
            if let std::borrow::Cow::Owned(body) =
                crate::openrouter::request_body_for_model(Some(channel), text, media_model)
            {
                upstream_body = Bytes::from(body);
            }
        }
    }

    if let Some(response) = crate::coding_plan::quota_rejection(channel, route.operation)? {
        return Ok(ChannelExecution {
            response,
            inbound_protocol,
            target_protocol,
            upstream_model,
            inbound_stream_requested,
            native_passthrough,
            opaque,
            improvement_faults,
            tool_mapping,
        });
    }
    let capacity_guard = enter_channel_capacity(channel, route.operation)?;
    let call = crate::supplier::http_usage::Call::start(
        channel,
        &request.path,
        requested_model.as_deref().unwrap_or(""),
        &upstream_model,
        &target_protocol,
        Some(inbound_bytes),
        Some(upstream_body.len()),
        inbound_stream_requested,
        native_passthrough
            && !siliconflow_images
            && !openrouter_images
            && upstream_stream_requested == inbound_stream_requested,
    );
    let use_opencode_free_transport =
        opencode_free_inference && target_host.as_deref() == Some("opencode.ai");
    let map_transport_error = |error: crate::upstream_transport::UpstreamTransportError| {
        let code = if error.is_ambiguous() {
            ChannelExecutionErrorCode::AmbiguousTransport
        } else if error.is_timeout() {
            ChannelExecutionErrorCode::UpstreamTimeout
        } else {
            ChannelExecutionErrorCode::UpstreamRejected
        };
        execution_error_with_source(code, error)
    };
    let mut capacity =
        crate::upstream_transport::capacity_retry::CapacityRetry::for_inference(chat_inference);
    let (response, copilot_generation) = if use_opencode_free_transport {
        (
            Box::pin(capacity.run(|| {
                crate::opencode_client::transport::send(
                    request.method.clone(),
                    Url::parse(&url).expect("target URL was validated"),
                    headers.clone(),
                    upstream_body.clone(),
                    channel.v2.use_system_proxy,
                )
            }))
            .await
            .map_err(map_transport_error),
            None,
        )
    } else {
        let request = client
            .request(request.method, url)
            .headers(headers)
            .body(upstream_body.clone());
        // Token-endpoint network/5xx failures are not invalid credentials.
        match crate::copilot::prepare_request_with_generation(channel, request).await {
            Ok((request, generation)) => {
                let response = Box::pin(capacity.send(request, Some(channel)))
                    .await
                    .map_err(map_transport_error);
                (response, generation)
            }
            Err(error) => (Err(error), None),
        }
    };
    let mut response = crate::supplier::http_usage::Call::response(call, response)?;
    strip_http_response_headers(response.headers_mut());
    if siliconflow_images || openrouter_images {
        response = Box::pin(normalize_image_response(response, channel.source_driver()))
            .await
            .map_err(response_conversion_error)?;
    }
    crate::upstream_failure::log_reasoning_rejection(
        &channel.id,
        target.protocol.as_str(),
        response.status().as_u16(),
        &upstream_body,
    );
    crate::copilot::observe_response(channel, response.status(), copilot_generation).await;
    let response = capacity_guard.hold_response(response);
    let response = crate::openrouter::observe_response(channel, response);
    Ok(ChannelExecution {
        response,
        inbound_protocol,
        target_protocol,
        upstream_model,
        inbound_stream_requested,
        native_passthrough,
        opaque,
        improvement_faults,
        tool_mapping,
    })
}

async fn normalize_image_response(
    mut response: Response,
    driver: crate::source_driver::SourceDriverId,
) -> Result<Response> {
    use reqwest::ResponseBuilderExt;
    use serde::de::IgnoredAny;

    #[derive(serde::Deserialize)]
    struct Generation {
        images: Vec<serde_json::Value>,
        data: Option<IgnoredAny>,
        error: Option<IgnoredAny>,
        created: Option<IgnoredAny>,
    }

    if !response.status().is_success()
        || !crate::supplier::response_content_type(&response)
            .split(';')
            .next()
            .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("application/json"))
    {
        return Ok(response);
    }
    let mut reply = http::Response::builder()
        .status(response.status())
        .version(response.version())
        .url(response.url().clone())
        .body(())?;
    *reply.headers_mut() = std::mem::take(response.headers_mut());
    reply
        .extensions_mut()
        .extend(std::mem::take(response.extensions_mut()));
    let bytes = crate::media_request::bounded_response(response).await?;
    let body = if driver == crate::source_driver::SourceDriverId::Openrouter {
        // Gateway tokens can be cost equivalents. Keep only the actual USD
        // receipt; successful data[] outputs are counted separately.
        let raw = std::str::from_utf8(&bytes)?;
        let Some(usage) = crate::supplier::top_level_json_raw_token(&bytes, "usage") else {
            return Ok(reply.map(|_| bytes).into());
        };
        let usage: serde_json::Value = serde_json::from_str(usage)?;
        if let Some(cost) = openrouter_image_cost(&usage) {
            crate::supplier::rewrite_top_level_json_field(
                raw,
                "usage",
                &serde_json::json!({"cost": cost}).to_string(),
                false,
            )?
        } else {
            crate::supplier::remove_top_level_json_field(raw, "usage")?
        }
    } else if let Ok(generation) = serde_json::from_slice::<Generation>(&bytes)
        && generation.data.is_none()
        && generation.error.is_none()
    {
        // Retain the provider's images, timings, seed and extension fields. The
        // standard data list contains only successful URL outputs and is metered once.
        let data = siliconflow_image_outputs(&generation.images);
        let mut body = crate::supplier::rewrite_top_level_json_field(
            std::str::from_utf8(&bytes)?,
            "data",
            &serde_json::to_string(&data)?,
            true,
        )?;
        if generation.created.is_none() {
            body = crate::supplier::rewrite_top_level_json_field(
                &body,
                "created",
                &crate::supplier::now_unix().to_string(),
                true,
            )?;
        }
        body
    } else {
        return Ok(reply.map(|_| bytes).into());
    };
    anyhow::ensure!(
        body.len() <= crate::MODEL_MESSAGE_MAX_BYTES,
        "response exceeds the gateway message limit"
    );
    let headers = reply.headers_mut();
    for name in [
        "content-encoding",
        "etag",
        "content-md5",
        "digest",
        "content-digest",
        "repr-digest",
    ] {
        headers.remove(name);
    }
    headers.insert(reqwest::header::CONTENT_LENGTH, body.len().into());
    Ok(reply.map(|_| body).into())
}

pub(crate) fn openrouter_image_cost(usage: &serde_json::Value) -> Option<&serde_json::Number> {
    usage["cost"].as_number().filter(|cost| {
        cost.as_f64().is_some_and(|v| v >= 0.0) && usage.get("is_byok").is_none_or(|v| v == false)
    })
}

pub(crate) fn siliconflow_image_outputs(images: &[serde_json::Value]) -> Vec<serde_json::Value> {
    images
        .iter()
        .filter(|image| image["error"].is_null())
        .filter_map(|image| image["url"].as_str())
        .filter(|url| !url.trim().is_empty())
        .map(|url| serde_json::json!({"url": url}))
        .collect()
}

pub(crate) fn openai_body_with_safety_identifier(body: &[u8], identifier: &str) -> Vec<u8> {
    let identifier = identifier.trim();
    if identifier.is_empty() || identifier.len() > 64 {
        return body.to_vec();
    }
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return body.to_vec();
    };
    let Some(object) = value.as_object_mut() else {
        return body.to_vec();
    };
    object.insert(
        "safety_identifier".to_string(),
        serde_json::Value::String(identifier.to_string()),
    );
    serde_json::to_vec(&value).unwrap_or_else(|_| body.to_vec())
}

fn anthropic_body_with_safety_identifier(body: &[u8], identifier: &str) -> Vec<u8> {
    let identifier = identifier.trim();
    if identifier.is_empty() || identifier.len() > 512 {
        return body.to_vec();
    }
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return body.to_vec();
    };
    let Some(object) = value.as_object_mut() else {
        return body.to_vec();
    };
    let metadata = object
        .entry("metadata")
        .or_insert_with(|| serde_json::json!({}));
    let Some(metadata) = metadata.as_object_mut() else {
        return body.to_vec();
    };
    metadata.insert(
        "user_id".to_string(),
        serde_json::Value::String(identifier.to_string()),
    );
    serde_json::to_vec(&value).unwrap_or_else(|_| body.to_vec())
}

pub(crate) async fn execute_native_streaming_channel_request(
    client: &Client,
    channel: &ChannelConfig,
    method: Method,
    path: &str,
    raw_query: &str,
    has_query: bool,
    mut headers: HeaderMap,
    body: reqwest::Body,
) -> Result<Response> {
    let route = resolve_api_route(method.as_str(), path, false).ok_or_else(|| {
        execution_error(
            ChannelExecutionErrorCode::SurfaceOperationNotSupported,
            "request path is outside the configured API surfaces",
        )
    })?;
    let typed_native_upload = crate::surface::api_operation_uses_streaming_upload(route.operation);
    let opaque_native_upload = route.operation == ApiOperation::Opaque
        && crate::surface::native_opaque_streaming_upload_family(path).is_some();
    if !typed_native_upload && !opaque_native_upload {
        return Err(execution_error(
            ChannelExecutionErrorCode::SurfaceOperationNotSupported,
            "operation is not admitted by the native streaming-upload pipeline",
        ));
    }
    if channel.source_driver() == crate::source_driver::SourceDriverId::CopilotSubscription {
        return Err(execution_error(
            ChannelExecutionErrorCode::SurfaceOperationNotSupported,
            "Copilot subscriptions do not expose resource upload operations",
        ));
    }
    validate_channel_v2(channel).map_err(|error| {
        execution_error(
            ChannelExecutionErrorCode::SurfaceOperationNotSupported,
            error,
        )
    })?;
    let target =
        channel_surface_target(channel, route.surface, route.protocol, true).ok_or_else(|| {
            execution_error(
                ChannelExecutionErrorCode::SurfaceOperationNotSupported,
                format!(
                    "channel has no verified native {} surface",
                    route.surface.as_str()
                ),
            )
        })?;
    if target.surface != route.surface {
        return Err(execution_error(
            ChannelExecutionErrorCode::SurfaceOperationNotSupported,
            "streaming resource uploads require a native matching API surface",
        ));
    }
    let url = resolve_target_url(channel, &target, &route, &method, &route.relative_path, "")
        .and_then(|url| {
            let url = crate::surface_wire::merge_raw_query(&url, raw_query, has_query);
            validate_target_url(&url)?;
            Ok(url)
        })
        .map_err(|error| {
            execution_error(
                ChannelExecutionErrorCode::SurfaceOperationNotSupported,
                error,
            )
        })?;

    let content_length = headers.get(reqwest::header::CONTENT_LENGTH).cloned();
    let byte_count = content_length
        .as_ref()
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok());
    strip_http_request_headers_for_channel(&mut headers, channel);
    if let Some(content_length) = content_length {
        headers.insert(reqwest::header::CONTENT_LENGTH, content_length);
    }
    headers.insert(
        reqwest::header::ACCEPT_ENCODING,
        reqwest::header::HeaderValue::from_static("identity"),
    );
    let managed_auth_channel = prepare_managed_http_auth(client, channel, &mut headers)
        .await
        .map_err(managed_http_auth_error)?;
    let auth_channel = managed_auth_channel.as_ref().unwrap_or(channel);
    apply_upstream_auth(&mut headers, auth_channel, &target, true)
        .map_err(|error| execution_error(ChannelExecutionErrorCode::AuthenticationFailed, error))?;

    let capacity_guard = enter_channel_capacity(channel, route.operation)?;
    let request = client.request(method, url).headers(headers).body(body);
    let call = crate::supplier::http_usage::Call::start(
        channel,
        path,
        "",
        "",
        target.protocol.as_str(),
        byte_count,
        byte_count,
        false,
        true,
    );
    let result = crate::upstream_transport::send_for_channel(request, channel)
        .await
        .map_err(|error| {
            let code = if error.is_ambiguous() {
                ChannelExecutionErrorCode::AmbiguousTransport
            } else if error.is_timeout() {
                ChannelExecutionErrorCode::UpstreamTimeout
            } else {
                ChannelExecutionErrorCode::UpstreamRejected
            };
            execution_error_with_source(code, error)
        });
    let mut response = crate::supplier::http_usage::Call::response(call, result)?;
    strip_http_response_headers(response.headers_mut());
    Ok(capacity_guard.hold_response(response))
}

pub(crate) fn enter_channel_capacity(
    channel: &ChannelConfig,
    operation: ApiOperation,
) -> Result<crate::channel_concurrency::Guard> {
    if matches!(
        operation,
        ApiOperation::CountTokens | ApiOperation::ResponsesInputTokens
    ) {
        return Ok(crate::channel_concurrency::Guard::default());
    }
    crate::channel_concurrency::Guard::acquire(&channel.id, channel.max_concurrency())
        .map_err(|()| crate::supplier::channel_concurrency_failure())
}

pub(crate) fn resolve_target_url(
    channel: &ChannelConfig,
    target: &ChannelSurfaceTarget,
    route: &ApiRoute,
    method: &Method,
    upstream_path: &str,
    upstream_model: &str,
) -> Result<String> {
    if route.operation == ApiOperation::Opaque {
        parse_http_surface_base(&target.base_url)?;
        validate_opaque_provider_relative_path(upstream_path)?;
        if target.surface == crate::surface::ApiSurface::Gemini
            && (upstream_path.starts_with("/v1/")
                || upstream_path.starts_with("/v1beta/")
                || upstream_path.starts_with("/upload/"))
        {
            return crate::coding_gateway::gemini_url(
                channel.source_driver(),
                &target.base_url,
                upstream_path,
            );
        }
        return Ok(join_upstream_url(&target.base_url, upstream_path));
    }
    // URL parsers may normalize encoded dot segments while joining. Apply the
    // same origin-form path safety gate before that happens, while retaining
    // protocol-owned query parameters such as Gemini's `?alt=sse`.
    validate_typed_provider_relative_target(upstream_path)?;

    if let Some(endpoint) = channel.surface_bindings.iter().find_map(|binding| {
        (binding.surface == target.surface).then(|| {
            binding.operation_overrides.iter().find(|endpoint| {
                endpoint.operation.trim() == route.operation.as_str()
                    && endpoint.method.trim().eq_ignore_ascii_case(method.as_str())
            })
        })?
    }) {
        let url = endpoint
            .url
            .trim()
            .replace("{model}", &urlencoding::encode(upstream_model));
        validate_target_url(&url)?;
        let base = parse_http_surface_base(&target.base_url)?;
        let override_url = Url::parse(&url).context("invalid operation endpoint override URL")?;
        if override_url.scheme() != base.scheme()
            || override_url.host_str() != base.host_str()
            || override_url.port_or_known_default() != base.port_or_known_default()
        {
            return Err(anyhow!(
                "operation endpoint override cannot replace the configured authority"
            ));
        }
        return Ok(url);
    }

    let base_url = match target.endpoint_profile.as_str() {
        "google_openai" => gemini_openai_base(&target.base_url),
        "bedrock_mantle_anthropic" => bedrock_anthropic_base(&target.base_url),
        _ => target.base_url.clone(),
    };
    if target.protocol == crate::protocol::kind::ProtocolKind::GeminiNative {
        crate::coding_gateway::gemini_url(channel.source_driver(), &base_url, upstream_path)
    } else {
        Ok(join_upstream_url(&base_url, upstream_path))
    }
}

fn validate_typed_provider_relative_target(target: &str) -> Result<()> {
    if target.contains('#') {
        return Err(anyhow!(
            "typed provider-relative target must not contain a fragment"
        ));
    }
    let path = target
        .split_once('?')
        .map(|(path, _query)| path)
        .unwrap_or(target);
    validate_provider_relative_path_component(path)
}

fn validate_opaque_provider_relative_path(path: &str) -> Result<()> {
    if path.contains('?') || path.contains('#') {
        return Err(anyhow!(
            "opaque provider-relative path must not contain a query or fragment"
        ));
    }
    validate_provider_relative_path_component(path)
}

fn validate_provider_relative_path_component(path: &str) -> Result<()> {
    if !path.starts_with('/') || path.starts_with("//") {
        return Err(anyhow!(
            "provider-relative path must use origin-form and must not replace authority"
        ));
    }
    if path.contains('\\') {
        return Err(anyhow!(
            "provider-relative path must not contain backslashes"
        ));
    }

    let (decoded, _) = decode_percent_layer(path.as_bytes(), true)?;
    validate_decoded_opaque_path(&decoded)?;
    if contains_percent_escape(&decoded) {
        return Err(anyhow!(
            "provider-relative path contains recursive percent encoding"
        ));
    }
    Ok(())
}

fn decode_percent_layer(bytes: &[u8], reject_invalid: bool) -> Result<(Vec<u8>, bool)> {
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut changed = false;
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'%' {
            decoded.push(bytes[index]);
            index += 1;
            continue;
        }
        let value = bytes
            .get(index + 1)
            .and_then(|high| hex_value(*high))
            .zip(bytes.get(index + 2).and_then(|low| hex_value(*low)))
            .map(|(high, low)| (high << 4) | low);
        if let Some(value) = value {
            decoded.push(value);
            changed = true;
            index += 3;
        } else if reject_invalid {
            return Err(anyhow!(
                "provider-relative path contains an invalid percent escape"
            ));
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    Ok((decoded, changed))
}

fn validate_decoded_opaque_path(path: &[u8]) -> Result<()> {
    if path.starts_with(b"//") {
        return Err(anyhow!(
            "provider-relative path must use origin-form and must not replace authority"
        ));
    }
    if path.contains(&b'\\') {
        return Err(anyhow!(
            "provider-relative path must not contain encoded backslashes"
        ));
    }
    if path
        .split(|byte| *byte == b'/')
        .any(|segment| segment == b"." || segment == b"..")
    {
        return Err(anyhow!(
            "provider-relative path must not contain path traversal"
        ));
    }
    Ok(())
}

fn contains_percent_escape(bytes: &[u8]) -> bool {
    bytes.windows(3).any(|escape| {
        escape[0] == b'%' && hex_value(escape[1]).is_some() && hex_value(escape[2]).is_some()
    })
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn apply_upstream_auth(
    headers: &mut HeaderMap,
    channel: &ChannelConfig,
    target: &ChannelSurfaceTarget,
    add_protocol_defaults: bool,
) -> Result<()> {
    anyhow::ensure!(
        channel.source_driver() != crate::source_driver::SourceDriverId::CopilotSubscription,
        "Copilot requires the subscription token exchange; raw GitHub credentials cannot authenticate this operation"
    );
    if add_protocol_defaults
        && target.protocol == crate::protocol::kind::ProtocolKind::AnthropicMessages
    {
        headers
            .entry("anthropic-version")
            .or_insert(reqwest::header::HeaderValue::from_static("2023-06-01"));
    }
    let key = channel.upstream_api_key.trim();
    if key.is_empty() || target.auth_scheme == "none" || target.auth_scheme == "subscription" {
        return Ok(());
    }
    let value = reqwest::header::HeaderValue::from_str(key)?;
    match target.auth_scheme.as_str() {
        "api_key" => {
            headers.insert("api-key", value);
        }
        "x_api_key" => {
            headers.insert("x-api-key", value);
        }
        "x_goog_api_key" => {
            headers.insert("x-goog-api-key", value);
        }
        _ => {
            headers.insert(
                reqwest::header::AUTHORIZATION,
                reqwest::header::HeaderValue::from_str(&format!("Bearer {key}"))?,
            );
        }
    }
    Ok(())
}

async fn prepare_managed_http_auth(
    client: &Client,
    channel: &ChannelConfig,
    headers: &mut HeaderMap,
) -> Result<Option<ChannelConfig>> {
    if channel.source_driver() == crate::source_driver::SourceDriverId::OpenDesignSubscription {
        return crate::opendesign::prepare_auth(channel, headers).map(Some);
    }
    if channel.source_driver() != crate::source_driver::SourceDriverId::OpencodeConsole {
        return Ok(None);
    }
    let (access_token, credential, _) =
        crate::detection::ensure_opencode_subscription_access_token(client, channel).await?;
    if let Some(org_id) = crate::detection::json_string(&credential, &["org_id"])
        .filter(|value| !value.trim().is_empty())
    {
        headers.insert("x-org-id", reqwest::header::HeaderValue::from_str(&org_id)?);
    }
    let mut authenticated = channel.clone();
    authenticated.upstream_api_key = access_token;
    Ok(Some(authenticated))
}

// Token-endpoint network/429/5xx failures are not invalid credentials.
fn managed_http_auth_error(error: anyhow::Error) -> anyhow::Error {
    let unavailable = error
        .chain()
        .any(|cause| cause.is::<crate::upstream_transport::UpstreamTransportError>())
        || crate::subscription_oauth_error::oauth_wire_error_from_anyhow(&error)
            .is_some_and(|wire| wire.status == 429 || wire.status >= 500);
    if unavailable {
        crate::supplier::credential_refresh_unavailable_failure(error)
    } else {
        execution_error(ChannelExecutionErrorCode::AuthenticationFailed, error)
    }
}

fn strip_http_hop_by_hop_headers(headers: &mut HeaderMap) {
    let connection_headers = headers
        .get_all(reqwest::header::CONNECTION)
        .iter()
        .flat_map(|value| value.as_bytes().split(|byte| *byte == b','))
        .filter_map(|name| {
            let start = name.iter().position(|byte| !matches!(byte, b' ' | b'\t'))?;
            let end = name
                .iter()
                .rposition(|byte| !matches!(byte, b' ' | b'\t'))?
                + 1;
            reqwest::header::HeaderName::from_bytes(&name[start..end]).ok()
        })
        .collect::<Vec<_>>();

    for name in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
        "proxy-connection",
    ] {
        headers.remove(name);
    }
    for name in connection_headers {
        headers.remove(name);
    }
}

pub(crate) fn strip_http_request_headers(headers: &mut HeaderMap) {
    strip_http_hop_by_hop_headers(headers);
    for name in [
        "authorization",
        "host",
        "content-length",
        "proxy-authorization",
        "api-key",
        "x-api-key",
        "x-goog-api-key",
        "cookie",
        "set-cookie",
        SKIP_LOCAL_SHORT_CIRCUIT_HEADER,
        USE_LOCAL_SHORT_CIRCUIT_HEADER,
        crate::lan_share::LAN_SHARE_PATH_HEADER,
        crate::lan_share::LAN_SHARE_INTERNAL_PATH_HEADER,
        crate::local_pricing::MAX_INPUT_PRICE_USD_HEADER,
        crate::proxy::MARKET_OWN_UNITS_HEADER,
        crate::proxy::MARKET_TRIED_UNITS_HEADER,
        "x-const-search",
        crate::proxy::agent_search::PUBLIC_SEARCH_MISS,
        "x-const-api-allow-model-substitution",
        "x-const-api-allow-model-equivalence",
        "x-const-api-model-route-mode",
        "x-const-api-upstream-attempt-budget",
    ] {
        headers.remove(name);
    }
}

fn strip_http_request_headers_for_channel(headers: &mut HeaderMap, channel: &ChannelConfig) {
    let lan_share_path = headers
        .remove(crate::lan_share::LAN_SHARE_INTERNAL_PATH_HEADER)
        .filter(|_| crate::source_driver::channel_is_lan_share(channel));
    strip_http_request_headers(headers);
    // An intermediate CONST hop still needs the caller's format preference.
    if !crate::source_driver::channel_is_lan_share(channel) {
        headers.remove(IMAGE_RESPONSE_FORMAT_HEADER);
    }
    if let Some(path) = lan_share_path {
        headers.insert(crate::lan_share::LAN_SHARE_PATH_HEADER, path);
    }
    crate::channel_user_agent::apply_to_headers(channel, headers);
}

pub(crate) fn strip_http_response_headers(headers: &mut HeaderMap) {
    headers.remove("x-const-search");
    headers.remove(crate::proxy::agent_search::PUBLIC_SEARCH_MISS);
    headers.remove(crate::proxy::MARKET_OWN_UNITS_HEADER);
    headers.remove(crate::proxy::MARKET_TRIED_UNITS_HEADER);
    strip_http_hop_by_hop_headers(headers);
    for name in [
        "authorization",
        "proxy-authorization",
        "api-key",
        "x-api-key",
        "x-goog-api-key",
        crate::lan_share::LAN_SHARE_PATH_HEADER,
        crate::lan_share::LAN_SHARE_INTERNAL_PATH_HEADER,
    ] {
        headers.remove(name);
    }
}

fn validate_target_url(url: &str) -> Result<()> {
    let parsed = Url::parse(url.trim()).context("invalid configured upstream URL")?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(anyhow!("configured upstream URL must use HTTP or HTTPS"));
    }
    if parsed.username() != "" || parsed.password().is_some() {
        return Err(anyhow!(
            "configured upstream URL must not contain user info"
        ));
    }
    if parsed.fragment().is_some() {
        return Err(anyhow!(
            "configured upstream URL must not contain a fragment"
        ));
    }
    Ok(())
}

fn request_is_websocket(headers: &HeaderMap) -> bool {
    headers
        .get(reqwest::header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
}

fn requested_model_from_path(path: &str) -> Option<String> {
    crate::supplier::gemini_model_from_path(path).map(|id| id.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        ChannelProtocolBinding, ChannelSurfaceBinding, ProtocolVerification, SurfaceVerification,
    };
    use crate::surface::ApiSurface;
    use crate::{OperationEndpointOverride, channel_from_supplier, default_supplier_config};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::oneshot;

    #[derive(Debug)]
    struct CapturedRequest {
        method: String,
        target: String,
        headers: String,
        body: Vec<u8>,
    }

    async fn capture_server() -> (
        String,
        oneshot::Receiver<CapturedRequest>,
        tokio::task::JoinHandle<()>,
    ) {
        capture_server_with_response(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_vec(),
        )
        .await
    }

    async fn capture_server_with_response(
        response: Vec<u8>,
    ) -> (
        String,
        oneshot::Receiver<CapturedRequest>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, receiver) = oneshot::channel();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let header_end = loop {
                let mut chunk = [0_u8; 1024];
                let read = stream.read(&mut chunk).await.unwrap();
                assert!(read > 0, "connection closed before request headers");
                request.extend_from_slice(&chunk[..read]);
                if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let headers = std::str::from_utf8(&request[..header_end])
                .unwrap()
                .to_string();
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            while request.len() < header_end + content_length {
                let mut chunk = [0_u8; 1024];
                let read = stream.read(&mut chunk).await.unwrap();
                assert!(read > 0, "connection closed before request body");
                request.extend_from_slice(&chunk[..read]);
            }
            let mut request_line = headers.lines().next().unwrap().split_whitespace();
            let captured = CapturedRequest {
                method: request_line.next().unwrap().to_string(),
                target: request_line.next().unwrap().to_string(),
                headers,
                body: request[header_end..header_end + content_length].to_vec(),
            };
            sender.send(captured).unwrap();
            stream.write_all(&response).await.unwrap();
        });
        (format!("http://{address}"), receiver, task)
    }

    fn channel_for_surface(
        base_url: &str,
        surface: ApiSurface,
        verification_state: &str,
    ) -> ChannelConfig {
        // Admission is process-wide and keyed by channel ID. Independent
        // protocol fixtures must not consume one another's concurrency slots.
        let mut channel = channel_from_supplier(
            format!("executor-fixture-{:032x}", rand::random::<u128>()),
            &default_supplier_config(),
        );
        let protocol = match surface {
            ApiSurface::OpenAi => "openai_chat",
            ApiSurface::Anthropic => "anthropic_messages",
            ApiSurface::Gemini => "gemini_native",
        };
        channel.set_source_driver(crate::source_driver::SourceDriverId::CustomEndpoint);
        channel.v2.default_target = crate::model::ChannelTarget {
            surface,
            protocol: crate::protocol::kind::ProtocolKind::parse(protocol).expect("test protocol"),
        };
        channel.v2.credential_ref.clear();
        channel.kind = "custom_endpoint".to_string();
        channel.api_format = protocol.to_string();
        channel.upstream_base_url = base_url.to_string();
        channel.upstream_api_key.clear();
        channel.surface_bindings = vec![ChannelSurfaceBinding {
            surface,
            base_url: base_url.to_string(),
            endpoint_profile: format!("{}_compatible", surface.as_str()),
            auth_scheme: "none".to_string(),
            protocols: vec![ChannelProtocolBinding {
                protocol: protocol.to_string(),
                preferred: true,
                verification: ProtocolVerification {
                    state: "verified".to_string(),
                    checked_at_unix: 1,
                    summary: String::new(),
                },
            }],
            operation_overrides: Vec::new(),
            verification: SurfaceVerification {
                state: verification_state.to_string(),
                checked_at_unix: 1,
                summary: String::new(),
            },
        }];
        channel
    }

    fn request(method: Method, path: &str, raw_query: &str, body: Bytes) -> ChannelRequest {
        ChannelRequest {
            method,
            path: path.to_string(),
            raw_query: raw_query.to_string(),
            has_query: !raw_query.is_empty(),
            headers: HeaderMap::new(),
            body,
            stream_requested: None,
            selected_upstream_model: Some("selected-target-model".to_string()),
            selected_target_protocol: None,
            cache_identity: None,
            safety_identifier: None,
        }
    }

    #[tokio::test]
    async fn api_channel_concurrency_is_held_until_http_body_finishes() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let (finish, finished) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut input = vec![0_u8; 4096];
            let _ = socket.read(&mut input).await.unwrap();
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n").await.unwrap();
            finished.await.unwrap();
            socket.write_all(b"{}").await.unwrap();
        });
        let mut channel =
            channel_for_surface(&format!("http://{address}"), ApiSurface::OpenAi, "verified");
        channel.id = "api-capacity-http-body".into();
        channel.v2.max_concurrency = 1;
        let make_request = || {
            request(
                Method::POST,
                "/v1/chat/completions",
                "",
                Bytes::from_static(br#"{"model":"model-a","messages":[]}"#),
            )
        };
        let client = Client::builder().no_proxy().build().unwrap();
        let execution = execute_channel_request(&client, &channel, make_request())
            .await
            .unwrap();
        assert_eq!(crate::channel_concurrency::current(&channel.id), 1);
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            execute_channel_request(&client, &channel, make_request()),
        )
        .await
        .expect("full channel must be rejected before network dispatch")
        .unwrap_err();
        let evidence = crate::supplier::execution_evidence_for_error(&error);
        assert_eq!(evidence.error_code, "concurrency_full");
        assert!(!evidence.upstream_attempted);
        assert_eq!(evidence.recommendation.retry, "other_channel");
        assert_eq!(evidence.recommendation.supplier_penalty, "ineligible");
        finish.send(()).unwrap();
        assert_eq!(execution.response.text().await.unwrap(), "{}");
        server.await.unwrap();
        assert_eq!(crate::channel_concurrency::current(&channel.id), 0);
        assert!(enter_channel_capacity(&channel, ApiOperation::ChatCompletions).is_ok());
    }

    #[test]
    fn opencode_token_endpoint_outage_is_not_an_authentication_failure() {
        let oauth = |status, body| {
            managed_http_auth_error(
                crate::subscription_oauth_error::SubscriptionOAuthError::from_response(
                    "opencode", status, &body,
                )
                .into(),
            )
        };
        let unavailable =
            crate::supplier::execution_evidence_for_error(&oauth(503, serde_json::Value::Null));
        assert_eq!(unavailable.error_code, "credential_refresh_unavailable");
        assert_eq!(unavailable.fault_domain_hint, "upstream_provider");
        assert!(!unavailable.upstream_attempted);
        assert_eq!(unavailable.recommendation.retry, "other_channel");
        let expired = oauth(400, serde_json::json!({"error": "invalid_grant"}));
        assert_eq!(
            channel_execution_error_code(&expired),
            Some("authentication_failed")
        );
    }

    #[test]
    fn api_channel_token_count_does_not_compete_for_generation_slots() {
        let mut channel = channel_for_surface("http://127.0.0.1:1", ApiSurface::OpenAi, "verified");
        channel.id = "api-capacity-count-tokens".into();
        channel.v2.max_concurrency = 1;
        let _held = enter_channel_capacity(&channel, ApiOperation::ChatCompletions).unwrap();
        assert!(enter_channel_capacity(&channel, ApiOperation::ChatCompletions).is_err());
        assert!(enter_channel_capacity(&channel, ApiOperation::CountTokens).is_ok());
        assert!(enter_channel_capacity(&channel, ApiOperation::ResponsesInputTokens).is_ok());
        assert_eq!(crate::channel_concurrency::current(&channel.id), 1);
    }

    #[test]
    fn openai_safety_identifier_is_overridden_without_touching_invalid_input() {
        let body = br#"{"model":"gpt-5.6","safety_identifier":"caller"}"#;
        let updated = openai_body_with_safety_identifier(body, "const_stable_user");
        let value: serde_json::Value = serde_json::from_slice(&updated).expect("updated JSON");
        assert_eq!(value["safety_identifier"], "const_stable_user");

        let invalid = b"not-json";
        assert_eq!(
            openai_body_with_safety_identifier(invalid, "const_stable_user"),
            invalid
        );
        assert_eq!(
            openai_body_with_safety_identifier(body, &"x".repeat(65)),
            body
        );
    }

    #[tokio::test]
    async fn opendesign_and_opencode_api_presets_preserve_real_path_prefixes() {
        use crate::protocol::kind::ProtocolKind;
        use crate::source_driver::SourceDriverId;

        // Keep the shipped per-protocol paths; replacing every base with /v1
        // would miss an incorrect preset prefix or a duplicated version segment.
        for (driver, protocol, expected) in [
            (
                SourceDriverId::OpenDesignApi,
                ProtocolKind::OpenAiChat,
                "/v1/chat/completions",
            ),
            (
                SourceDriverId::OpenDesignApi,
                ProtocolKind::OpenAiResponses,
                "/v1/responses",
            ),
            (
                SourceDriverId::OpenDesignApi,
                ProtocolKind::AnthropicMessages,
                "/v1/messages",
            ),
            (
                SourceDriverId::OpencodeGo,
                ProtocolKind::OpenAiChat,
                "/zen/go/v1/chat/completions",
            ),
            (
                SourceDriverId::OpencodeGo,
                ProtocolKind::OpenAiResponses,
                "/zen/go/v1/responses",
            ),
            (
                SourceDriverId::OpencodeGo,
                ProtocolKind::AnthropicMessages,
                "/zen/go/v1/messages",
            ),
            (
                SourceDriverId::OpencodeGo,
                ProtocolKind::GeminiNative,
                "/inference/go/google/v1beta/models/gemini-4-argon:generateContent",
            ),
            (
                SourceDriverId::OpencodeZen,
                ProtocolKind::OpenAiChat,
                "/zen/v1/chat/completions",
            ),
            (
                SourceDriverId::OpencodeZen,
                ProtocolKind::OpenAiResponses,
                "/zen/v1/responses",
            ),
            (
                SourceDriverId::OpencodeZen,
                ProtocolKind::AnthropicMessages,
                "/zen/v1/messages",
            ),
            (
                SourceDriverId::OpencodeZen,
                ProtocolKind::GeminiNative,
                "/zen/v1/models/gemini-4-argon:generateContent",
            ),
        ] {
            let (base, captured, server) = capture_server().await;
            let mut channel = crate::coding_gateway::tests::channel(driver, &base);
            channel.surface_bindings = crate::source_driver_surface_bindings(driver, "");
            for binding in &mut channel.surface_bindings {
                let official = Url::parse(&binding.base_url).unwrap();
                assert_eq!(official.scheme(), "https");
                assert_eq!(
                    official.host_str(),
                    Some(if driver == SourceDriverId::OpenDesignApi {
                        "amr-link.open-design.ai"
                    } else {
                        "opencode.ai"
                    })
                );
                binding.base_url = format!("{base}{}", official.path().trim_end_matches('/'));
            }
            channel = crate::project_channel_legacy_fields(channel);
            let (model, path, body) = match protocol {
                ProtocolKind::OpenAiChat => (
                    "glm-5.3",
                    "/v1/chat/completions",
                    serde_json::json!({"model":"glm-5.3","messages":[{"role":"user","content":"OK"}]}),
                ),
                ProtocolKind::OpenAiResponses => (
                    "gpt-6-luna",
                    "/v1/responses",
                    serde_json::json!({"model":"gpt-6-luna","input":"OK"}),
                ),
                ProtocolKind::AnthropicMessages => (
                    "claude-haiku-5-5",
                    "/anthropic/v1/messages",
                    serde_json::json!({"model":"claude-haiku-5-5","max_tokens":8,"messages":[{"role":"user","content":"OK"}]}),
                ),
                ProtocolKind::GeminiNative => (
                    "gemini-4-argon",
                    "/gemini/v1beta/models/gemini-4-argon:generateContent",
                    serde_json::json!({"contents":[{"role":"user","parts":[{"text":"OK"}]}]}),
                ),
            };
            let body = body.to_string();
            let mut req = request(Method::POST, path, "", Bytes::from(body.clone()));
            req.selected_upstream_model = Some(model.into());
            req.selected_target_protocol = Some(protocol.as_str().into());
            req.cache_identity = Some("api-path-review-session".into());
            req.headers
                .insert("authorization", "Bearer downstream-secret".parse().unwrap());
            if protocol == ProtocolKind::OpenAiResponses {
                req.headers
                    .insert("x-codex-exclude", "tools, usage".parse().unwrap());
                req.headers.insert(
                    "x-codex-exclude-stream-fields",
                    "reasoning.done.encrypted_content".parse().unwrap(),
                );
            }
            let client = Client::builder()
                .no_proxy()
                .timeout(std::time::Duration::from_secs(5))
                .build()
                .unwrap();
            let execution = execute_channel_request(&client, &channel, req)
                .await
                .unwrap();
            assert!(execution.native_passthrough, "{driver:?} {protocol:?}");
            assert_eq!(execution.response.status(), 200);
            let captured = captured.await.unwrap();
            assert_eq!(captured.target, expected, "{driver:?} {protocol:?}");
            assert_eq!(captured.body, body.as_bytes());
            if protocol == ProtocolKind::OpenAiResponses {
                assert_eq!(captured_header(&captured, "x-codex-exclude"), Some("tools"));
                assert_eq!(
                    captured_header(&captured, "x-codex-exclude-stream-fields"),
                    None
                );
            }
            let auth = if driver == SourceDriverId::OpenDesignApi {
                ("authorization", "Bearer test-key")
            } else {
                match protocol {
                    ProtocolKind::AnthropicMessages => ("x-api-key", "test-key"),
                    ProtocolKind::GeminiNative => ("x-goog-api-key", "test-key"),
                    _ => ("authorization", "Bearer test-key"),
                }
            };
            assert_eq!(captured_header(&captured, auth.0), Some(auth.1));
            assert!(!captured.headers.contains("downstream-secret"));
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn coding_gateways_preserve_native_tools_headers_and_streams() {
        use crate::source_driver::SourceDriverId;
        use reqwest::header::HeaderValue;
        for (driver, model, protocol, path) in [
            (
                SourceDriverId::OpenDesignApi,
                "deepseek-v4.1-flash",
                "openai_chat",
                "/v1/chat/completions",
            ),
            (
                SourceDriverId::OpenDesignApi,
                "gpt-6-astra",
                "openai_responses",
                "/v1/responses",
            ),
            (
                SourceDriverId::OpenDesignApi,
                "claude-sonnet-5-5",
                "anthropic_messages",
                "/v1/messages",
            ),
            (
                SourceDriverId::OpenDesignSubscription,
                "deepseek-v4.1-flash",
                "openai_chat",
                "/v1/chat/completions",
            ),
            (
                SourceDriverId::OpencodeGo,
                "gpt-5.6-luna",
                "openai_responses",
                "/v1/responses",
            ),
            (
                SourceDriverId::OpencodeGo,
                "qwen3.8-max",
                "anthropic_messages",
                "/v1/messages",
            ),
            (
                SourceDriverId::OpencodeZen,
                "minimax-m3",
                "openai_chat",
                "/v1/chat/completions",
            ),
            (
                SourceDriverId::KiloGateway,
                "openai/gpt-5.6-luna",
                "openai_chat",
                "/v1/chat/completions",
            ),
            (
                SourceDriverId::ClineApi,
                "anthropic/claude-sonnet-5",
                "openai_chat",
                "/v1/chat/completions",
            ),
            (
                SourceDriverId::CommandCode,
                "openai/gpt-5.6-luna",
                "openai_responses",
                "/v1/responses",
            ),
            (
                SourceDriverId::CommandCode,
                "anthropic/claude-sonnet-5",
                "anthropic_messages",
                "/v1/messages",
            ),
            (
                SourceDriverId::KimiCode,
                "k3",
                "openai_responses",
                "/v1/responses",
            ),
            (
                SourceDriverId::KimiCode,
                "k3",
                "anthropic_messages",
                "/v1/messages",
            ),
            (
                SourceDriverId::GlmCodingPlan,
                "glm-5.3",
                "anthropic_messages",
                "/v1/messages",
            ),
            (
                SourceDriverId::MinimaxTokenPlan,
                "MiniMax-M3",
                "anthropic_messages",
                "/v1/messages",
            ),
            (
                SourceDriverId::OllamaCloud,
                "gpt-oss:120b",
                "openai_chat",
                "/v1/chat/completions",
            ),
            (
                SourceDriverId::OllamaCloud,
                "gpt-oss:120b",
                "anthropic_messages",
                "/v1/messages",
            ),
            (
                SourceDriverId::MuseCode,
                "muse-spark-1.3",
                "openai_responses",
                "/v1/responses",
            ),
            (
                SourceDriverId::MuseCode,
                "muse-spark-1.3",
                "openai_chat",
                "/v1/chat/completions",
            ),
            (
                SourceDriverId::MuseCode,
                "muse-spark-1.3",
                "anthropic_messages",
                "/v1/messages",
            ),
        ] {
            for stream in [false, true] {
                let response_body = if stream {
                    "data: {\"future_event\":\"keep\"}\n\ndata: [DONE]\n\n"
                } else {
                    "{\"future_result\":\"keep\"}"
                };
                let content_type = if stream {
                    "text/event-stream"
                } else {
                    "application/json"
                };
                let (base, captured, server) = capture_server_with_response(format!("HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}", response_body.len()).into_bytes()).await;
                let mut channel =
                    crate::coding_gateway::tests::channel(driver, &format!("{base}/v1"));
                let credentials = tempfile::tempdir().unwrap();
                if driver == SourceDriverId::OpenDesignSubscription {
                    crate::opendesign::tests::attach_credential(&mut channel, credentials.path());
                }
                let expected_key = if driver == SourceDriverId::OpenDesignSubscription {
                    "runtime-test"
                } else {
                    channel.v2.credential_ref.as_str()
                };
                let body = format!(
                    r#"{{ "model":"{model}","stream":{stream},"tools":[{{"type":"custom","name":"edit","format":{{"type":"text"}}}}],"future_option":{{"keep":true}},"input":[{{"additional_tools":[]}}] }}"#
                );
                let inbound_path = if protocol == "anthropic_messages" {
                    format!("/anthropic{path}")
                } else {
                    path.into()
                };
                let mut req = request(Method::POST, &inbound_path, "", Bytes::from(body.clone()));
                req.selected_upstream_model = Some(model.into());
                req.selected_target_protocol = Some(protocol.into());
                req.cache_identity = Some("user-model-session".into());
                req.headers.insert(
                    "user-agent",
                    HeaderValue::from_static("real-coding-agent/2.0"),
                );
                req.headers.insert(
                    "editor-plugin-version",
                    HeaderValue::from_static("caller-extension/1"),
                );
                req.headers.insert(
                    "authorization",
                    HeaderValue::from_static("Bearer downstream-secret"),
                );
                req.headers.insert(
                    "x-vela-workspace-id",
                    HeaderValue::from_static("downstream-workspace"),
                );
                req.headers.insert(
                    "x-amr-client-source",
                    HeaderValue::from_static("downstream-client"),
                );
                req.headers
                    .insert("anthropic-beta", HeaderValue::from_static("future-beta"));
                if stream {
                    req.headers
                        .insert("anthropic-version", HeaderValue::from_static("2026-10-21"));
                }
                let execution = execute_channel_request(&Client::new(), &channel, req)
                    .await
                    .unwrap();
                assert!(execution.native_passthrough);
                assert_eq!(execution.target_protocol, protocol);
                assert_eq!(execution.response.bytes().await.unwrap(), response_body);
                let captured = captured.await.unwrap();
                assert_eq!(captured.target, path);
                assert_eq!(captured.body, body.as_bytes());
                if driver == SourceDriverId::OpenDesignSubscription {
                    assert_eq!(
                        captured_header(&captured, "x-vela-workspace-id"),
                        Some("workspace-a")
                    );
                    assert_eq!(
                        captured_header(&captured, "x-amr-client-source"),
                        Some("standalone")
                    );
                    assert_eq!(
                        captured_header(&captured, "x-amr-request-role"),
                        Some("primary")
                    );
                    assert!(!format!("{:?}", captured.headers).contains("control-test"));
                }
                let forwards_editor = !matches!(
                    driver,
                    SourceDriverId::OpenDesignSubscription | SourceDriverId::MuseCode
                );
                assert_eq!(
                    captured_header(&captured, "editor-plugin-version"),
                    forwards_editor.then_some("caller-extension/1")
                );
                if driver == SourceDriverId::MuseCode {
                    assert_eq!(captured_header(&captured, "x-vela-workspace-id"), None);
                }
                if protocol == "anthropic_messages"
                    && matches!(
                        driver,
                        SourceDriverId::OpencodeGo | SourceDriverId::OpencodeZen
                    )
                {
                    assert_eq!(
                        captured_header(&captured, "x-api-key"),
                        Some(channel.v2.credential_ref.as_str())
                    );
                } else {
                    assert_eq!(
                        captured_header(&captured, "authorization"),
                        Some(format!("Bearer {expected_key}").as_str())
                    );
                }
                if protocol == "anthropic_messages" {
                    assert_eq!(
                        captured_header(&captured, "anthropic-version"),
                        Some(if stream { "2026-10-21" } else { "2023-06-01" })
                    );
                }
                assert_eq!(
                    captured_header(&captured, "user-agent"),
                    Some(match driver {
                        SourceDriverId::OpenDesignSubscription => crate::opendesign::USER_AGENT,
                        SourceDriverId::MuseCode => crate::muse_code_auth::USER_AGENT,
                        _ => "real-coding-agent/2.0",
                    })
                );
                assert_eq!(
                    captured_header(&captured, "anthropic-beta"),
                    Some("future-beta")
                );
                if matches!(
                    driver,
                    SourceDriverId::OpencodeGo | SourceDriverId::OpencodeZen
                ) {
                    assert_eq!(
                        captured_header(&captured, "x-opencode-session"),
                        Some("user-model-session")
                    );
                }
                server.await.unwrap();
            }
        }
    }

    #[test]
    fn anthropic_safety_identifier_preserves_other_metadata() {
        let body = br#"{"model":"claude-opus-5","metadata":{"trace":"keep","user_id":"caller"}}"#;
        let updated = anthropic_body_with_safety_identifier(body, "const_stable_user");
        let value: serde_json::Value = serde_json::from_slice(&updated).expect("updated JSON");
        assert_eq!(value["metadata"]["user_id"], "const_stable_user");
        assert_eq!(value["metadata"]["trace"], "keep");
    }

    #[tokio::test]
    async fn coding_gateway_zen_gemini_preserves_native_body_query_auth_and_sse() {
        use crate::source_driver::SourceDriverId;
        use reqwest::header::HeaderValue;
        // Whitespace and unknown extensions must survive same-protocol forwarding.
        let body = r#"{ "contents":[{"role":"user","parts":[{"text":"look"},{"inlineData":{"mimeType":"image/png","data":"aW1hZ2U="}}]},{"role":"model","parts":[{"functionCall":{"name":"lookup","args":{}},"thoughtSignature":"keep-signature"}]}],"tools":[{"functionDeclarations":[{"name":"lookup","parameters":{"type":"OBJECT"}}]}],"cachedContent":"cachedContents/kept","generationConfig":{"thinkingConfig":{"includeThoughts":true}},"futureOption":{"keep":true} }"#;
        for stream in [false, true] {
            let action = if stream {
                "streamGenerateContent"
            } else {
                "generateContent"
            };
            let query = if stream {
                "alt=sse&future=keep%2Bvalue"
            } else {
                "future=keep%2Bvalue"
            };
            let response_body = if stream {
                "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"lookup\",\"args\":{}},\"thoughtSignature\":\"keep\"}]}}],\"futureEvent\":true}\n\n"
            } else {
                "{\"futureResult\":true}"
            };
            let content_type = if stream {
                "text/event-stream"
            } else {
                "application/json"
            };
            let (base, captured, server) = capture_server_with_response(format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}", response_body.len(),
            ).into_bytes()).await;
            let channel = crate::coding_gateway::tests::channel(
                SourceDriverId::OpencodeZen,
                &format!("{base}/zen/v1"),
            );
            let mut req = request(
                Method::POST,
                &format!("/gemini/v1beta/models/gemini-3.8-flash:{action}"),
                query,
                Bytes::from_static(body.as_bytes()),
            );
            req.selected_upstream_model = Some("gemini-3.8-flash".into());
            req.cache_identity = Some("stable-user-session".into());
            req.headers.insert(
                "authorization",
                HeaderValue::from_static("Bearer downstream-secret"),
            );
            req.headers.insert(
                "x-goog-api-key",
                HeaderValue::from_static("downstream-secret"),
            );
            req.headers
                .insert("user-agent", HeaderValue::from_static("actual-caller/1.0"));
            if stream {
                req.headers.insert(
                    "x-opencode-session",
                    HeaderValue::from_static("caller-session"),
                );
            }
            let execution = execute_channel_request(&Client::new(), &channel, req)
                .await
                .unwrap();
            assert!(execution.native_passthrough);
            assert_eq!(execution.target_protocol, "gemini_native");
            assert_eq!(execution.response.bytes().await.unwrap(), response_body);
            let captured = captured.await.unwrap();
            assert_eq!(
                captured.target,
                format!("/zen/v1/models/gemini-3.8-flash:{action}?{query}")
            );
            assert_eq!(captured.body, body.as_bytes());
            assert_eq!(
                captured_header(&captured, "x-goog-api-key"),
                Some("test-key")
            );
            assert_eq!(captured_header(&captured, "authorization"), None);
            assert_eq!(
                captured_header(&captured, "user-agent"),
                Some("actual-caller/1.0")
            );
            assert_eq!(
                captured_header(&captured, "x-opencode-session"),
                Some(if stream {
                    "caller-session"
                } else {
                    "stable-user-session"
                })
            );
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn coding_gateway_token_count_preflight_does_not_call_upstream() {
        let channel = crate::coding_gateway::tests::channel(
            crate::source_driver::SourceDriverId::OpencodeZen,
            "http://127.0.0.1:1/zen/v1",
        );
        let req = request(
            Method::POST,
            "/gemini/v1beta/models/gemini-3.8-flash:countTokens",
            "",
            Bytes::from_static(br#"{"contents":[{"parts":[{"text":"hello"}]}]}"#),
        );
        let execution = execute_channel_request(&Client::new(), &channel, req)
            .await
            .unwrap();
        assert_eq!(execution.response.status(), http::StatusCode::OK);
        assert_eq!(
            execution.response.headers()[TOKEN_COUNT_ESTIMATED_HEADER],
            "true"
        );
        let value: serde_json::Value = execution.response.json().await.unwrap();
        assert!(value["totalTokens"].as_u64().unwrap() > 0);
    }

    fn captured_header<'a>(captured: &'a CapturedRequest, name: &str) -> Option<&'a str> {
        captured.headers.lines().find_map(|line| {
            let (candidate, value) = line.split_once(':')?;
            candidate.eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }

    #[test]
    fn execution_backend_uses_only_typed_source_driver_and_keeps_opaque_on_surface_guard() {
        let cases = [
            (
                crate::source_driver::SourceDriverId::OpenAiSubscription,
                ChannelExecutionBackend::RetainedSubscription { provider: "openai" },
            ),
            (
                crate::source_driver::SourceDriverId::ClaudeSubscription,
                ChannelExecutionBackend::RetainedSubscription { provider: "claude" },
            ),
            (
                crate::source_driver::SourceDriverId::GeminiSubscription,
                ChannelExecutionBackend::RetainedSubscription {
                    provider: "antigravity",
                },
            ),
            (
                crate::source_driver::SourceDriverId::GrokSubscription,
                ChannelExecutionBackend::RetainedSubscription { provider: "grok" },
            ),
            (
                crate::source_driver::SourceDriverId::CustomEndpoint,
                ChannelExecutionBackend::HttpSurface,
            ),
        ];

        for (source_driver, expected) in cases {
            let mut channel =
                channel_from_supplier("channel-backend".to_string(), &default_supplier_config());
            channel.set_source_driver(source_driver);
            channel.kind = "conflicting-legacy-kind".to_string();
            channel.api_format = "gemini_native".to_string();
            channel.subscription.platform = "conflicting-legacy-provider".to_string();

            assert_eq!(
                channel_execution_backend(
                    &channel,
                    &resolve_api_route("POST", "/v1/chat/completions", false).unwrap(),
                )
                .unwrap(),
                expected
            );
            assert_eq!(
                channel_execution_backend(
                    &channel,
                    &resolve_api_route("POST", "/v1/future-operation", false).unwrap(),
                )
                .unwrap(),
                ChannelExecutionBackend::HttpSurface
            );
        }
    }

    #[test]
    fn retained_subscription_admission_blocks_unsupported_and_approximate_operations() {
        let mut channel = channel_from_supplier(
            "subscription-admission".to_string(),
            &default_supplier_config(),
        );

        channel.set_source_driver(crate::source_driver::SourceDriverId::OpenAiSubscription);
        let responses = resolve_api_route("POST", "/v1/responses", false).unwrap();
        admit_retained_subscription_operation(&channel, &responses, true)
            .expect("OpenAI subscription Responses SSE");
        let embeddings = resolve_api_route("POST", "/v1/embeddings", false).unwrap();
        let unsupported =
            admit_retained_subscription_operation(&channel, &embeddings, false).unwrap_err();
        assert_eq!(
            channel_execution_error_code(&unsupported),
            Some("surface_operation_not_supported")
        );
        let response_get = resolve_api_route("GET", "/v1/responses/resp_123", false).unwrap();
        let lifecycle =
            admit_retained_subscription_operation(&channel, &response_get, false).unwrap_err();
        assert_eq!(
            channel_execution_error_code(&lifecycle),
            Some("surface_operation_not_supported")
        );

        channel.set_source_driver(crate::source_driver::SourceDriverId::GeminiSubscription);
        let count = resolve_api_route(
            "POST",
            "/gemini/v1beta/models/gemini-test:countTokens",
            false,
        )
        .unwrap();
        admit_retained_subscription_operation(&channel, &count, false)
            .expect("Antigravity countTokens");
        let embed = resolve_api_route(
            "POST",
            "/gemini/v1beta/models/gemini-test:embedContent",
            false,
        )
        .unwrap();
        let approximate =
            admit_retained_subscription_operation(&channel, &embed, false).unwrap_err();
        assert_eq!(
            channel_execution_error_code(&approximate),
            Some("surface_operation_not_supported")
        );
        assert!(approximate.to_string().contains("disabled"));
    }

    #[tokio::test]
    async fn resource_and_media_requests_keep_their_surface_despite_global_default() {
        for selected_protocol in [None, Some("anthropic_messages")] {
            for (method, path, body) in [
                (Method::GET, "/v1/files", Bytes::new()),
                (
                    Method::POST,
                    "/v1/embeddings",
                    Bytes::from_static(br#"{"model":"selected-target-model","input":"hello"}"#),
                ),
            ] {
                let (base_url, receiver, server) = capture_server().await;
                let mut channel = channel_for_surface(&base_url, ApiSurface::OpenAi, "verified");
                let anthropic =
                    channel_for_surface("http://127.0.0.1:1", ApiSurface::Anthropic, "verified");
                channel.surface_bindings.extend(anthropic.surface_bindings);
                channel.v2.default_target = anthropic.v2.default_target;
                let mut inbound = request(method.clone(), path, "", body.clone());
                inbound.selected_target_protocol = selected_protocol.map(str::to_string);
                execute_channel_request(&Client::new(), &channel, inbound)
                    .await
                    .unwrap();
                let captured = receiver.await.unwrap();
                server.await.unwrap();
                assert_eq!(captured.method, method.as_str());
                assert_eq!(captured.target, path);
                assert_eq!(captured.body, body);
            }
        }
    }

    #[tokio::test]
    async fn response_lifecycle_preserves_native_api_method_path_and_query() {
        let (base_url, receiver, server) = capture_server().await;
        let mut channel = channel_for_surface(&base_url, ApiSurface::OpenAi, "verified");
        channel.set_source_driver(crate::source_driver::SourceDriverId::OpenAiApi);
        channel.kind = "openai".to_string();
        channel.api_format = "openai_responses".to_string();
        channel.upstream_api_key = "sk-test".to_string();
        channel.surface_bindings = crate::source_driver_surface_bindings(
            crate::source_driver::SourceDriverId::OpenAiApi,
            &base_url,
        );
        for binding in &mut channel.surface_bindings {
            binding.verification = SurfaceVerification {
                state: "verified".to_string(),
                checked_at_unix: 1,
                summary: String::new(),
            };
            for protocol in &mut binding.protocols {
                protocol.verification = ProtocolVerification {
                    state: "verified".to_string(),
                    checked_at_unix: 1,
                    summary: String::new(),
                };
            }
        }
        channel.v2.default_target.protocol = crate::protocol::kind::ProtocolKind::OpenAiResponses;

        let mut lifecycle_request = request(
            Method::GET,
            "/v1/responses/resp_123",
            "include=input_items&include=output",
            Bytes::new(),
        );
        lifecycle_request.selected_target_protocol = Some("openai_responses".to_string());
        execute_channel_request(&Client::new(), &channel, lifecycle_request)
            .await
            .unwrap();
        let captured = receiver.await.unwrap();
        server.await.unwrap();
        assert_eq!(captured.method, "GET");
        assert_eq!(
            captured.target,
            "/v1/responses/resp_123?include=input_items&include=output"
        );
        assert!(captured.body.is_empty());
    }

    #[tokio::test]
    async fn gemini_resources_and_native_stream_preserve_the_http_contract() {
        let generation = br#"{"contents":[{"parts":[{"text":"hello"}]}]}"#.as_slice();
        let cases = [
            (Method::POST, "/gemini/v1beta/cachedContents", "", br#"{"model":"models/upstream","ttl":"60s"}"#.as_slice(), "/v1beta/cachedContents"),
            (Method::GET, "/gemini/v1beta/cachedContents", "pageSize=2", b"".as_slice(), "/v1beta/cachedContents?pageSize=2"),
            (Method::GET, "/gemini/v1beta/cachedContents/owned", "", b"".as_slice(), "/v1beta/cachedContents/owned"),
            (Method::PATCH, "/gemini/v1beta/cachedContents/owned", "updateMask=ttl", br#"{"ttl":"90s"}"#.as_slice(), "/v1beta/cachedContents/owned?updateMask=ttl"),
            (Method::DELETE, "/gemini/v1beta/cachedContents/owned", "", b"".as_slice(), "/v1beta/cachedContents/owned"),
            (Method::POST, "/gemini/v1beta/models/alias:streamGenerateContent", "", generation, "/v1beta/models/selected-target-model:streamGenerateContent"),
            (Method::POST, "/gemini/v1beta/models/alias:streamGenerateContent", "alt=json", generation, "/v1beta/models/selected-target-model:streamGenerateContent?alt=json"),
            (Method::POST, "/gemini/v1beta/models/alias:streamGenerateContent", "alt=sse", generation, "/v1beta/models/selected-target-model:streamGenerateContent?alt=sse"),
            (Method::POST, "/gemini/v1/models/alias:generateContent", "key1=a&key1=b", generation, "/v1/models/selected-target-model:generateContent?key1=a&key1=b"),
            (Method::POST, "/gemini/v1/models/alias:streamGenerateContent", "key1=a&key1=b", generation, "/v1/models/selected-target-model:streamGenerateContent?key1=a&key1=b"),
            (Method::POST, "/gemini/v1/models/alias:countTokens", "key1=a&key1=b", generation, "/v1/models/selected-target-model:countTokens?key1=a&key1=b"),
            (Method::POST, "/gemini/v1/models/alias:embedContent", "key1=a&key1=b", br#"{"content":{"parts":[{"text":"embed"}]}}"#.as_slice(), "/v1/models/selected-target-model:embedContent?key1=a&key1=b"),
            (Method::POST, "/gemini/v1/models/alias:batchEmbedContents", "", br#"{"requests":[{"model":"models/alias","content":{"parts":[{"text":"embed"}]}}]}"#.as_slice(), "/v1/models/alias:batchEmbedContents"),
            (
                Method::POST,
                "/gemini/v1beta/interactions",
                "alt=sse",
                br#"{"model":"gemini-test","input":"hello","stream":true,"store":true,"background":false}"#
                    .as_slice(),
                "/v1beta/interactions?alt=sse",
            ),
            (
                Method::GET,
                "/gemini/v1beta/interactions/interaction_1",
                "stream=true&last_event_id=evt_7",
                b"".as_slice(),
                "/v1beta/interactions/interaction_1?stream=true&last_event_id=evt_7",
            ),
            (
                Method::POST,
                "/gemini/v1beta/interactions/interaction_1/cancel",
                "",
                b"".as_slice(),
                "/v1beta/interactions/interaction_1/cancel",
            ),
            (
                Method::DELETE,
                "/gemini/v1beta/interactions/interaction_1",
                "",
                b"".as_slice(),
                "/v1beta/interactions/interaction_1",
            ),
        ];

        for (method, path, query, body, expected_target) in cases {
            let (base_url, receiver, server) = capture_server().await;
            let mut channel = channel_for_surface(&base_url, ApiSurface::Gemini, "verified");
            channel.set_source_driver(crate::source_driver::SourceDriverId::GeminiApi);
            channel.surface_bindings = crate::source_driver_surface_bindings(
                crate::source_driver::SourceDriverId::GeminiApi,
                &base_url,
            );
            channel.surface_bindings[0].verification.state = "verified".to_string();
            channel.surface_bindings[0].protocols[0].verification.state = "verified".to_string();
            channel.upstream_api_key = "gemini-api-key".to_string();

            let execution = execute_channel_request(
                &Client::new(),
                &channel,
                request(method.clone(), path, query, Bytes::copy_from_slice(body)),
            )
            .await
            .expect("native Gemini request");
            let captured = receiver.await.expect("captured native request");
            server.await.expect("capture server");

            assert!(execution.native_passthrough);
            assert_eq!(
                execution.opaque,
                path.ends_with(":batchEmbedContents"),
                "{path}"
            );
            assert_eq!(captured.method, method.as_str());
            assert_eq!(captured.target, expected_target);
            if path == "/gemini/v1beta/cachedContents" && method == Method::POST {
                assert_eq!(
                    captured.body,
                    br#"{"model":"models/selected-target-model","ttl":"60s"}"#
                );
            } else {
                assert_eq!(captured.body, body);
            }
            assert_eq!(
                captured_header(&captured, "x-goog-api-key"),
                Some("gemini-api-key")
            );
        }
    }

    #[tokio::test]
    async fn opaque_json_preserves_method_path_query_and_body_when_model_is_selected() {
        let (base_url, receiver, server) = capture_server().await;
        let mut channel = channel_for_surface(&base_url, ApiSurface::Gemini, "verified");
        channel.surface_bindings[0].operation_overrides = vec![OperationEndpointOverride {
            operation: "opaque".to_string(),
            method: "PATCH".to_string(),
            url: format!("{base_url}/rewritten/{{model}}"),
        }];
        let body = Bytes::from_static(
            br#"{ "model" : "body-model", "contents" : [{"text":"keep formatting"}] }"#,
        );

        let execution = execute_channel_request(
            &Client::new(),
            &channel,
            request(
                Method::PATCH,
                "/gemini/v1beta/models/path-model:futureAction",
                "alt=json&key=value%2Fpart",
                body.clone(),
            ),
        )
        .await
        .unwrap();
        let captured = receiver.await.unwrap();
        server.await.unwrap();

        assert!(execution.opaque);
        assert_eq!(execution.upstream_model, "selected-target-model");
        assert_eq!(captured.method, "PATCH");
        assert_eq!(
            captured.target,
            "/v1beta/models/path-model:futureAction?alt=json&key=value%2Fpart"
        );
        assert_eq!(captured.body, body.as_ref());
    }

    #[tokio::test]
    async fn declarative_native_api_route_preserves_official_wire_shape() {
        let (base_url, receiver, server) = capture_server().await;
        let channel = channel_for_surface(&base_url, ApiSurface::OpenAi, "verified");
        let body = Bytes::from_static(
            br#"{"model":"omni-moderation-latest","input":[{"type":"text","text":"safe"}],"future":{"keep":true}}"#,
        );

        let execution = execute_channel_request(
            &Client::new(),
            &channel,
            request(
                Method::POST,
                "/v1/moderations",
                "future_mode=strict",
                body.clone(),
            ),
        )
        .await
        .expect("native moderation request");
        let captured = receiver.await.expect("captured moderation request");
        server.await.expect("capture server");

        assert!(execution.opaque);
        assert!(execution.native_passthrough);
        assert_eq!(captured.method, "POST");
        assert_eq!(captured.target, "/v1/moderations?future_mode=strict");
        assert_eq!(captured.body, body.as_ref());
    }

    #[tokio::test]
    async fn opaque_binary_body_is_forwarded_byte_for_byte() {
        let (base_url, receiver, server) = capture_server().await;
        let channel = channel_for_surface(&base_url, ApiSurface::OpenAi, "verified");
        let body = Bytes::from_static(&[0, 255, 16, 128, b'{', b'}']);

        execute_channel_request(
            &Client::new(),
            &channel,
            request(Method::PUT, "/v1/files/raw", "upload=1", body.clone()),
        )
        .await
        .unwrap();
        let captured = receiver.await.unwrap();
        server.await.unwrap();

        assert_eq!(captured.method, "PUT");
        assert_eq!(captured.target, "/v1/files/raw?upload=1");
        assert_eq!(captured_header(&captured, "content-type"), None);
        assert_eq!(captured.body, body.as_ref());
    }

    #[tokio::test]
    async fn official_openai_review_routes_tools_through_responses() {
        for stream in [false, true] {
            let output = serde_json::json!({
                "id":"resp-review", "object":"response", "status":"completed", "model":"gpt-6-astra",
                "output":[{"type":"function_call","id":"fc_review","call_id":"call_review","name":"read_file","arguments":"{\"path\":\"src.rs\"}","status":"completed"}],
                "usage":{"input_tokens":10,"output_tokens":3,"total_tokens":13}
            });
            let (content_type, wire) = if stream {
                (
                    "text/event-stream",
                    format!(
                        "event: response.completed\ndata: {}\n\n",
                        serde_json::json!({"type":"response.completed","response":output})
                    ),
                )
            } else {
                ("application/json", output.to_string())
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{wire}",
                wire.len()
            );
            let (base, receiver, server) =
                capture_server_with_response(response.into_bytes()).await;
            let mut channel = channel_for_surface(&base, ApiSurface::OpenAi, "verified");
            channel.set_source_driver(crate::source_driver::SourceDriverId::OpenAiApi);
            channel.v2.default_target.protocol = crate::protocol::kind::ProtocolKind::OpenAiChat;
            let mut responses = channel.surface_bindings[0].protocols[0].clone();
            responses.protocol = "openai_responses".into();
            responses.preferred = false;
            channel.surface_bindings[0].protocols.push(responses);
            let body = serde_json::json!({
                "model":"gpt-6-astra", "stream":stream, "reasoning_effort":"high", "max_tokens":8192,
                "messages":[
                    {"role":"user","content":"Review src.rs"},
                    {"role":"assistant","tool_calls":[{"id":"call_earlier","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"src.rs\"}"}}]},
                    {"role":"tool","tool_call_id":"call_earlier","content":"fn main() {}"}
                ],
                "tools":[{"type":"function","function":{"name":"read_file","parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}}}]
            });
            let mut req = request(
                Method::POST,
                "/v1/chat/completions",
                "",
                Bytes::from(body.to_string()),
            );
            req.selected_upstream_model = Some("gpt-6-astra".into());
            // An older platform may still supply the pre-fix Chat target.
            req.selected_target_protocol = Some("openai_chat".into());
            let execution = execute_channel_request(&Client::new(), &channel, req)
                .await
                .unwrap();
            let captured = receiver.await.unwrap();
            server.await.unwrap();
            assert_eq!(captured.target, "/v1/responses");
            assert_eq!(execution.target_protocol, "openai_responses");
            assert!(!execution.native_passthrough);
            let sent: serde_json::Value = serde_json::from_slice(&captured.body).unwrap();
            assert_eq!(sent["reasoning"]["effort"], "high");
            assert_eq!(sent["max_output_tokens"], 8192);
            assert_eq!(sent["tools"][0]["name"], "read_file");
            assert!(
                sent["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|item| item["type"] == "function_call_output"
                        && item["call_id"] == "call_earlier")
            );
            assert_eq!(sent["stream"], stream);
            let raw = execution.response.text().await.unwrap();
            let chat = if stream {
                crate::proxy::responses_sse_to_chat_body(&raw, "gpt-6-astra").unwrap()
            } else {
                crate::proxy::responses_body_to_chat_body(&raw, "gpt-6-astra").unwrap()
            };
            let chat: serde_json::Value = serde_json::from_str(&chat).unwrap();
            assert_eq!(
                chat["choices"][0]["message"]["tool_calls"][0]["id"],
                "call_review"
            );
            assert_eq!(
                chat["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
                "read_file"
            );
            assert_eq!(chat["usage"]["prompt_tokens"], 10);
            assert_eq!(chat["usage"]["completion_tokens"], 3);
        }
    }

    #[tokio::test]
    async fn official_openai_chat_fixes_legacy_limit_without_changing_gateways() {
        for official in [true, false] {
            let (base, receiver, server) = capture_server().await;
            let mut channel = channel_for_surface(&base, ApiSurface::OpenAi, "verified");
            if official {
                channel.set_source_driver(crate::source_driver::SourceDriverId::OpenAiApi);
                channel.v2.default_target.protocol =
                    crate::protocol::kind::ProtocolKind::OpenAiChat;
            }
            let body = br#"{ "model":"gpt-6.1-sol", "messages":[{"role":"user","content":"hi"}], "max_tokens":4096, "extra":{"keep":1} }"#;
            let mut req = request(
                Method::POST,
                "/v1/chat/completions",
                "",
                Bytes::from_static(body),
            );
            req.selected_upstream_model = Some("gpt-6.1-sol".into());
            execute_channel_request(&Client::new(), &channel, req)
                .await
                .unwrap();
            let captured = receiver.await.unwrap();
            server.await.unwrap();
            assert_eq!(captured.target, "/v1/chat/completions");
            if official {
                let sent: serde_json::Value = serde_json::from_slice(&captured.body).unwrap();
                assert_eq!(sent["max_completion_tokens"], 4096);
                assert!(sent.get("max_tokens").is_none());
                assert_eq!(sent["extra"]["keep"], 1);
            } else {
                assert_eq!(captured.body, body);
            }
        }
    }

    #[tokio::test]
    async fn native_same_protocol_stream_detection_preserves_unknown_body_bytes() {
        let (base_url, receiver, server) = capture_server().await;
        let channel = channel_for_surface(&base_url, ApiSurface::OpenAi, "verified");
        let body = Bytes::from_static(
            br#"{
  "model" : "same-model",
  "future": {"stream": false, "nested": [1, {"keep": true}]},
  "truncation": "disabled",
  "previous_response_id": "resp-api-channel",
  "parallel_tool_calls": true,
  "stream" : true,
  "messages" : []
}"#,
        );
        let mut channel_request = request(Method::POST, "/v1/chat/completions", "", body.clone());
        channel_request.selected_upstream_model = Some("same-model".to_string());
        channel_request.cache_identity = Some("c1_gateway_must_not_mutate_native".to_string());

        let execution = execute_channel_request(&Client::new(), &channel, channel_request)
            .await
            .unwrap();
        let captured = receiver.await.unwrap();
        server.await.unwrap();

        assert!(execution.inbound_stream_requested);
        assert!(execution.native_passthrough);
        assert_eq!(captured_header(&captured, "content-type"), None);
        assert_eq!(captured.body, body.as_ref());
    }

    #[tokio::test]
    async fn official_openai_api_cross_protocol_request_gets_stable_cache_identity() {
        let (base_url, receiver, server) = capture_server().await;
        let mut channel = channel_for_surface(&base_url, ApiSurface::OpenAi, "verified");
        channel.set_source_driver(crate::source_driver::SourceDriverId::OpenAiApi);
        channel.api_format = "openai_responses".to_string();
        channel.v2.default_target.protocol = crate::protocol::kind::ProtocolKind::OpenAiResponses;
        channel.upstream_api_key = "public-api-key".to_string();
        channel.surface_bindings[0].auth_scheme = "bearer".to_string();
        channel.surface_bindings[0].protocols[0].protocol = "openai_responses".to_string();
        let body = Bytes::from_static(
            br#"{"model":"selected-target-model","messages":[{"role":"system","content":"stable system"},{"role":"user","content":"first"}]}"#,
        );
        let mut channel_request = request(Method::POST, "/v1/chat/completions", "", body);
        channel_request.cache_identity = Some("c1_platform_or_local".to_string());

        let execution = execute_channel_request(&Client::new(), &channel, channel_request)
            .await
            .expect("cross-protocol OpenAI API request");
        let captured = receiver.await.expect("captured OpenAI API request");
        server.await.expect("capture server");
        let upstream: serde_json::Value = serde_json::from_slice(&captured.body).unwrap();

        assert!(!execution.native_passthrough);
        assert_eq!(upstream["prompt_cache_key"], "c1_platform_or_local");
        assert_eq!(upstream["input"][0]["role"], "system");
        assert_eq!(upstream["input"][0]["content"][0]["text"], "stable system");
    }

    #[tokio::test]
    async fn official_anthropic_api_cross_protocol_request_gets_automatic_cache() {
        let (base_url, receiver, server) = capture_server().await;
        let mut channel = channel_for_surface(&base_url, ApiSurface::Anthropic, "verified");
        channel.set_source_driver(crate::source_driver::SourceDriverId::AnthropicApi);
        channel.upstream_api_key = "anthropic-api-key".to_string();
        channel.surface_bindings[0].auth_scheme = "x_api_key".to_string();
        let body = Bytes::from_static(
            br#"{"model":"selected-target-model","messages":[{"role":"system","content":"stable system"},{"role":"user","content":"first"},{"role":"assistant","content":"one"},{"role":"user","content":"second"},{"role":"assistant","content":"two"},{"role":"user","content":"latest"}],"tools":[{"type":"function","function":{"name":"lookup","description":"look up","parameters":{"type":"object"}}}]}"#,
        );

        let execution = execute_channel_request(
            &Client::new(),
            &channel,
            request(Method::POST, "/v1/chat/completions", "", body),
        )
        .await
        .expect("cross-protocol Anthropic API request");
        let captured = receiver.await.expect("captured Anthropic API request");
        server.await.expect("capture server");
        let upstream: serde_json::Value = serde_json::from_slice(&captured.body).unwrap();

        assert!(!execution.native_passthrough);
        assert_eq!(upstream["cache_control"]["type"], "ephemeral");
        assert!(upstream["tools"][0].get("cache_control").is_none());
        assert!(upstream["system"][0].get("cache_control").is_none());
    }

    #[tokio::test]
    async fn typed_public_openai_images_keep_native_wire_shape_and_bearer_auth() {
        for (path, content_type, body, streaming) in [
            (
                "/v1/images/generations",
                "application/json",
                Bytes::from_static(br#"{ "model" : "gpt-image-2", "prompt" : "tiny test card", "future_image_option" : {"keep":true} }"#),
                false,
            ),
            (
                "/v1/images/edits",
                "multipart/form-data; boundary=image-test",
                Bytes::from_static(b"--image-test\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ngpt-image-2\r\n--image-test\r\nContent-Disposition: form-data; name=\"stream\"\r\n\r\ntrue\r\n--image-test\r\nContent-Disposition: form-data; name=\"image\"; filename=\"test.png\"\r\nContent-Type: image/png\r\n\r\n\0\xffimage\r\n--image-test--\r\n"),
                true,
            ),
        ] {
            let (base_url, receiver, server) = capture_server().await;
            let mut channel = channel_for_surface(&base_url, ApiSurface::OpenAi, "verified");
            channel.set_source_driver(crate::source_driver::SourceDriverId::OpenAiApi);
            channel.surface_bindings = crate::source_driver_surface_bindings(
                crate::source_driver::SourceDriverId::OpenAiApi,
                &base_url,
            );
            channel.surface_bindings[0].verification.state = "verified".to_string();
            channel.upstream_api_key = "public-image-api-key".to_string();

            let mut image_request = request(Method::POST, path, "", body.clone());
            // Exercise local model extraction rather than the shared fixture's
            // forced platform route to "selected-target-model".
            image_request.selected_upstream_model = None;
            image_request.headers.insert(
                reqwest::header::CONTENT_TYPE,
                reqwest::header::HeaderValue::from_static(content_type),
            );
            image_request.headers.insert(
                IMAGE_RESPONSE_FORMAT_HEADER,
                reqwest::header::HeaderValue::from_static("b64_json"),
            );

            let execution = execute_channel_request(&Client::new(), &channel, image_request)
                .await
                .expect("public OpenAI image API request");
            let captured = receiver.await.expect("captured public image API request");
            server.await.expect("capture server");

            assert!(!execution.opaque);
            assert!(execution.native_passthrough);
            assert_eq!(execution.inbound_stream_requested, streaming);
            assert_eq!(execution.upstream_model, "gpt-image-2");
            assert_eq!(captured.method, "POST");
            assert_eq!(captured.target, path);
            assert_eq!(
                captured_header(&captured, "authorization"),
                Some("Bearer public-image-api-key")
            );
            assert_eq!(captured_header(&captured, "content-type"), Some(content_type));
            assert_eq!(captured_header(&captured, IMAGE_RESPONSE_FORMAT_HEADER), None);
            assert_eq!(captured.body, body.as_ref());
        }
    }

    #[tokio::test]
    async fn image_response_format_preserves_native_json_and_uses_only_documented_dialects() {
        use crate::source_driver::SourceDriverId::*;
        const GENERATE: &str =
            r#"{ "model":"fixture", "prompt":"fixture", "future":9007199254740993"#;
        const EDIT: &str = r#"{ "model":"fixture", "prompt":"fixture", "image":{"url":"https://media.invalid/a","other":3}"#;
        // One real 1x1 JPEG. A portable WebP preference can legitimately receive JPEG.
        const JPEG: &str = "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAgGBgcGBQgHBwcJCQgKDBQNDAsLDBkSEw8UHRofHh0aHBwgJC4nICIsIxwcKDcpLDAxNDQ0Hyc5PTgyPC4zNDL/wAALCAABAAEBAREA/8QAFAABAAAAAAAAAAAAAAAAAAAABv/EABQQAQAAAAAAAAAAAAAAAAAAAAD/2gAIAQEAAD8AHv/Z";
        for (driver, path, preference, suffix, expected_suffix) in [
            (XaiApi, "edits", false, "}", "}"),
            (
                XaiApi,
                "edits",
                true,
                r#", "response_format" : "url" }"#,
                r#", "response_format" : "url" }"#,
            ),
            (
                XaiApi,
                "generations",
                true,
                r#", "deferred":true }"#,
                r#", "deferred":true }"#,
            ),
            (
                XaiApi,
                "generations",
                true,
                " }",
                r#","response_format":"b64_json" }"#,
            ),
            (
                VolcengineArkApi,
                "generations",
                true,
                " }",
                r#","response_format":"b64_json" }"#,
            ),
            (
                TogetherApi,
                "generations",
                true,
                " }",
                r#","response_format":"base64" }"#,
            ),
            (
                TogetherApi,
                "generations",
                false,
                r#", "response_format" : "b64_json" }"#,
                r#", "response_format" : "base64" }"#,
            ),
            (
                TogetherApi,
                "generations",
                true,
                r#", "response_format" : "url" }"#,
                r#", "response_format" : "url" }"#,
            ),
            (CustomEndpoint, "generations", true, "}", "}"),
            (
                XaiApi,
                "generations",
                false,
                r#", "output_format":"webp" }"#,
                r#", "output_format":"webp" }"#,
            ),
            (
                XaiApi,
                "generations",
                true,
                r#", "output_format":"jpeg" }"#,
                r#","response_format":"b64_json" }"#,
            ),
            (
                XaiApi,
                "generations",
                true,
                r#", "output_format":"webp", "response_format":null }"#,
                r#", "response_format":"b64_json" }"#,
            ),
            (
                TogetherApi,
                "generations",
                true,
                r#", "output_format":"jpeg" }"#,
                r#", "output_format":"jpeg","response_format":"base64" }"#,
            ),
            (
                TogetherApi,
                "generations",
                true,
                r#", "output_format":"webp" }"#,
                r#","response_format":"base64" }"#,
            ),
            (
                SiliconflowApi,
                "generations",
                true,
                r#", "output_format":"jpeg" }"#,
                " }",
            ),
        ] {
            let prefix = if path == "edits" { EDIT } else { GENERATE };
            let response_body = if driver == SiliconflowApi {
                r#"{"images":[{"url":"https://media.invalid/result.jpg"}],"timings":{"inference":2},"created":1700000000}"#.to_owned()
            } else if expected_suffix.contains("b64_json") || expected_suffix.contains("base64") {
                format!(
                    r#"{{"data":[{{"b64_json":"{JPEG}","mime_type":"image/jpeg"}}],"future":1}}"#
                )
            } else {
                r#"{"data":[{"url":"https://media.invalid/result.jpg"}],"future":1}"#.to_owned()
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                response_body.len()
            );
            let (base_url, receiver, server) =
                capture_server_with_response(response.into_bytes()).await;
            let mut channel = channel_for_surface(&base_url, ApiSurface::OpenAi, "verified");
            if driver != CustomEndpoint {
                channel.set_source_driver(driver);
                channel.surface_bindings = crate::source_driver_surface_bindings(driver, &base_url);
                channel.surface_bindings[0].verification.state = "verified".into();
            }
            let mut req = request(
                Method::POST,
                &format!("/v1/images/{path}"),
                "",
                Bytes::from(format!("{prefix}{suffix}")),
            );
            req.selected_upstream_model = None;
            if preference {
                req.headers
                    .insert(IMAGE_RESPONSE_FORMAT_HEADER, "b64_json".parse().unwrap());
            }
            let execution = execute_channel_request(&Client::new(), &channel, req)
                .await
                .unwrap();
            let captured = receiver.await.unwrap();
            server.await.unwrap();
            assert!(execution.native_passthrough);
            let expected_response = if driver == SiliconflowApi {
                r#"{"images":[{"url":"https://media.invalid/result.jpg"}],"timings":{"inference":2},"created":1700000000,"data":[{"url":"https://media.invalid/result.jpg"}]}"#
            } else {
                &response_body
            };
            assert_eq!(
                execution.response.bytes().await.unwrap().as_ref(),
                expected_response.as_bytes()
            );
            assert_eq!(
                captured.body,
                format!("{prefix}{expected_suffix}").as_bytes(),
                "{driver:?}"
            );
            assert_eq!(
                captured_header(&captured, IMAGE_RESPONSE_FORMAT_HEADER),
                None
            );
        }
    }

    #[tokio::test]
    async fn xai_image_edits_reject_unsupported_multipart_before_dispatch() {
        let (base_url, mut receiver, server) = capture_server().await;
        let mut channel = channel_for_surface(&base_url, ApiSurface::OpenAi, "verified");
        channel.set_source_driver(crate::source_driver::SourceDriverId::XaiApi);
        let text = |name: &str, value: &str| {
            format!("--edit\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
        };
        let file = |name: &str, mime: &str, value: &str| {
            format!(
                "--edit\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"fixture\"\r\nContent-Type: {mime}\r\n\r\n{value}\r\n"
            )
        };
        let image = file("image", "image/jpeg", "fixture");
        for fields in [
            String::new(),
            image.clone() + &image,
            image.clone() + &file("mask", "image/png", "mask"),
            image.clone() + &text("mask[file_id]", "file-private"),
            text("image", "https://private.invalid/ref"),
            text("images", r#"[{"file_id":"file-private"}]"#),
            file("image", "image/gif", "fixture"),
            file("image", "image/png", ""),
            image.clone() + &text("stream", "true"),
            image.clone() + &text("response_format", "url") + &text("response_format", "b64_json"),
        ] {
            let body = text("model", "fixture")
                + &text("prompt", "private prompt")
                + &fields
                + "--edit--\r\n";
            let mut req = request(Method::POST, "/v1/images/edits", "", Bytes::from(body));
            req.headers.insert(
                "content-type",
                "multipart/form-data; boundary=edit".parse().unwrap(),
            );
            let error = execute_channel_request(&Client::new(), &channel, req)
                .await
                .unwrap_err();
            assert_eq!(
                channel_execution_error_code(&error),
                Some("conversion_failed")
            );
            assert!(!error.to_string().contains("private"));
        }
        assert!(matches!(
            receiver.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        server.abort();
    }

    #[tokio::test]
    async fn native_video_api_preserves_job_lifecycle_and_binary_download() {
        // This proves the native transport contract, not access to a live
        // video provider or support for asynchronous platform settlement.
        for (method, path, body, response_type, response_body) in [
            (
                Method::POST,
                "/v1/videos",
                br#"{"model":"video-fixture","prompt":"one dot","seconds":"4"}"#.as_slice(),
                "application/json",
                br#"{"id":"video_1","status":"queued"}"#.as_slice(),
            ),
            (
                Method::GET,
                "/v1/videos/video_1",
                b"".as_slice(),
                "application/json",
                br#"{"id":"video_1","status":"completed"}"#.as_slice(),
            ),
            (
                Method::GET,
                "/v1/videos/video_1/content",
                b"".as_slice(),
                "video/mp4",
                b"\x00\x00\x00\x18ftypmp42\xff\x00".as_slice(),
            ),
            (
                Method::DELETE,
                "/v1/videos/video_1",
                b"".as_slice(),
                "application/json",
                br#"{"id":"video_1","deleted":true}"#.as_slice(),
            ),
        ] {
            let mut response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {response_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response_body.len()
            )
            .into_bytes();
            response.extend_from_slice(response_body);
            let (base_url, receiver, server) = capture_server_with_response(response).await;
            let mut channel = channel_for_surface(&base_url, ApiSurface::OpenAi, "verified");
            channel.upstream_api_key = "video-fixture-key".into();
            channel.surface_bindings[0].auth_scheme = "bearer".into();
            let mut request = request(method.clone(), path, "", Bytes::copy_from_slice(body));
            request.headers.insert(
                reqwest::header::CONTENT_TYPE,
                "application/json".parse().unwrap(),
            );
            let execution = execute_channel_request(&Client::new(), &channel, request)
                .await
                .unwrap();
            let captured = receiver.await.unwrap();
            server.await.unwrap();
            assert!(execution.native_passthrough);
            assert_eq!(captured.method, method.as_str());
            assert_eq!(captured.target, path);
            assert_eq!(captured.body, body);
            assert_eq!(
                captured_header(&captured, "authorization"),
                Some("Bearer video-fixture-key"),
            );
            assert_eq!(execution.response.headers()["content-type"], response_type);
            assert_eq!(
                execution.response.bytes().await.unwrap().as_ref(),
                response_body,
            );
        }
    }

    #[tokio::test]
    async fn public_responses_api_preserves_native_continuation_for_stream_and_buffered_requests() {
        for stream in [false, true] {
            let (base_url, receiver, server) = capture_server().await;
            let mut channel = channel_for_surface(&base_url, ApiSurface::OpenAi, "verified");
            channel.set_source_driver(crate::source_driver::SourceDriverId::OpenAiApi);
            channel.api_format = "openai_responses".to_string();
            channel.v2.default_target.protocol =
                crate::protocol::kind::ProtocolKind::OpenAiResponses;
            channel.upstream_api_key = "public-api-key".to_string();
            channel.surface_bindings[0].auth_scheme = "bearer".to_string();
            channel.surface_bindings[0].protocols[0].protocol = "openai_responses".to_string();

            let body = serde_json::json!({
                "model": "selected-target-model",
                "previous_response_id": "resp_public_api_parent",
                "prompt_cache_key": "caller-cache-domain",
                "prompt_cache_options": {"mode": "implicit", "ttl": "30m"},
                "prompt_cache_retention": "24h",
                "input": [{
                    "type": "function_call_output",
                    "call_id": "call_public_api",
                    "output": "ok"
                }],
                "stream": stream
            })
            .to_string();
            let execution = execute_channel_request(
                &Client::new(),
                &channel,
                request(Method::POST, "/v1/responses", "", Bytes::from(body.clone())),
            )
            .await
            .expect("public Responses API request");
            let captured = receiver.await.expect("captured public API request");
            server.await.expect("capture server");

            assert!(execution.native_passthrough);
            let upstream: serde_json::Value =
                serde_json::from_slice(&captured.body).expect("upstream Responses body");
            assert_eq!(upstream["previous_response_id"], "resp_public_api_parent");
            assert_eq!(upstream["prompt_cache_key"], "caller-cache-domain");
            assert_eq!(upstream["prompt_cache_options"]["mode"], "implicit");
            assert_eq!(upstream["prompt_cache_options"]["ttl"], "30m");
            assert_eq!(upstream["prompt_cache_retention"], "24h");
            assert_eq!(upstream["input"][0]["call_id"], "call_public_api");
            assert_eq!(upstream["stream"], stream);
        }
    }

    #[tokio::test]
    async fn registered_operation_merges_fixed_and_inbound_raw_queries_lexically() {
        let (base_url, receiver, server) = capture_server().await;
        let mut channel = channel_for_surface(&base_url, ApiSurface::OpenAi, "verified");
        channel.surface_bindings[0].operation_overrides = vec![OperationEndpointOverride {
            operation: "chat_completions".to_string(),
            method: "POST".to_string(),
            url: format!("{base_url}/fixed?alt=sse&fixed=%2f"),
        }];

        execute_channel_request(
            &Client::new(),
            &channel,
            request(
                Method::POST,
                "/v1/chat/completions",
                "tag=one&tag=two%2Fthree&empty=&bare",
                Bytes::from_static(br#"{"model":"public-model","messages":[]}"#),
            ),
        )
        .await
        .unwrap();
        let captured = receiver.await.unwrap();
        server.await.unwrap();

        assert_eq!(
            captured.target,
            "/fixed?alt=sse&fixed=%2f&tag=one&tag=two%2Fthree&empty=&bare"
        );
    }

    #[tokio::test]
    async fn opaque_request_preserves_accept_encoding() {
        let (base_url, receiver, server) = capture_server().await;
        let channel = channel_for_surface(&base_url, ApiSurface::OpenAi, "verified");
        let mut request = request(Method::GET, "/v1/files/raw", "", Bytes::new());
        request.headers.insert(
            reqwest::header::ACCEPT_ENCODING,
            reqwest::header::HeaderValue::from_static("br, gzip"),
        );
        request.headers.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/octet-stream"),
        );
        request.headers.insert(
            reqwest::header::ACCEPT,
            reqwest::header::HeaderValue::from_static("application/vnd.future+json"),
        );
        request.headers.insert(
            "x-end-to-end",
            reqwest::header::HeaderValue::from_static("preserve exactly"),
        );

        execute_channel_request(&Client::new(), &channel, request)
            .await
            .unwrap();
        let captured = receiver.await.unwrap();
        server.await.unwrap();

        assert_eq!(
            captured_header(&captured, "accept-encoding"),
            Some("br, gzip")
        );
        assert_eq!(
            captured_header(&captured, "content-type"),
            Some("application/octet-stream")
        );
        assert_eq!(
            captured_header(&captured, "accept"),
            Some("application/vnd.future+json")
        );
        assert_eq!(
            captured_header(&captured, "x-end-to-end"),
            Some("preserve exactly")
        );
    }

    #[tokio::test]
    async fn opaque_request_strips_standard_and_connection_named_hop_headers() {
        let (base_url, receiver, server) = capture_server().await;
        let channel = channel_for_surface(&base_url, ApiSurface::OpenAi, "verified");
        let mut request = request(Method::GET, "/v1/files/raw", "", Bytes::new());
        for (name, value) in [
            ("connection", "x-remove-one, X-Remove-Two"),
            ("keep-alive", "timeout=5"),
            ("proxy-authenticate", "Basic realm=proxy"),
            ("proxy-authorization", "Basic secret"),
            ("te", "trailers"),
            ("trailer", "x-checksum"),
            ("transfer-encoding", "chunked"),
            ("upgrade", "h2c"),
            ("proxy-connection", "keep-alive"),
            ("x-remove-one", "connection scoped"),
            ("x-remove-two", "connection scoped too"),
            ("authorization", "Bearer inbound-secret"),
            ("api-key", "inbound-secret"),
            ("x-api-key", "inbound-secret"),
            ("x-goog-api-key", "inbound-secret"),
            ("cookie", "provider-session=inbound-secret"),
            ("set-cookie", "provider-session=inbound-secret"),
            (SKIP_LOCAL_SHORT_CIRCUIT_HEADER, "1"),
            (USE_LOCAL_SHORT_CIRCUIT_HEADER, "1"),
            ("x-end-to-end", "preserve exactly"),
        ] {
            request.headers.insert(
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                reqwest::header::HeaderValue::from_str(value).unwrap(),
            );
        }

        execute_channel_request(&Client::new(), &channel, request)
            .await
            .unwrap();
        let captured = receiver.await.unwrap();
        server.await.unwrap();

        for name in [
            "connection",
            "keep-alive",
            "proxy-authenticate",
            "proxy-authorization",
            "te",
            "trailer",
            "transfer-encoding",
            "upgrade",
            "proxy-connection",
            "x-remove-one",
            "x-remove-two",
            "authorization",
            "api-key",
            "x-api-key",
            "x-goog-api-key",
            "cookie",
            "set-cookie",
            SKIP_LOCAL_SHORT_CIRCUIT_HEADER,
            USE_LOCAL_SHORT_CIRCUIT_HEADER,
        ] {
            assert_eq!(captured_header(&captured, name), None, "header {name}");
        }
        assert_eq!(
            captured_header(&captured, "x-end-to-end"),
            Some("preserve exactly")
        );
    }

    #[tokio::test]
    async fn opaque_response_strips_hop_and_credentials_but_preserves_ordered_cookies() {
        let body = [0_u8, 255, 16, 128];
        let mut response = concat!(
            "HTTP/1.1 200 OK\r\n",
            "Content-Length: 4\r\n",
            "Connection: X-Remove-Response\r\n",
            "Keep-Alive: timeout=5\r\n",
            "Proxy-Authenticate: Basic realm=upstream\r\n",
            "Proxy-Authorization: Basic upstream-secret\r\n",
            "TE: trailers\r\n",
            "Trailer: X-Trailer\r\n",
            "Upgrade: h2c\r\n",
            "Proxy-Connection: keep-alive\r\n",
            "X-Remove-Response: connection-secret\r\n",
            "Authorization: Bearer upstream-secret\r\n",
            "Api-Key: upstream-secret\r\n",
            "X-Api-Key: upstream-secret\r\n",
            "X-Goog-Api-Key: upstream-secret\r\n",
            "Cookie: upstream-session=secret\r\n",
            "Set-Cookie: upstream-session=secret\r\n",
            "X-End-To-End: first\r\n",
            "X-End-To-End: second\r\n",
            "\r\n"
        )
        .as_bytes()
        .to_vec();
        response.extend_from_slice(&body);
        let (base_url, _receiver, server) = capture_server_with_response(response).await;
        let channel = channel_for_surface(&base_url, ApiSurface::OpenAi, "verified");

        let execution = execute_channel_request(
            &Client::new(),
            &channel,
            request(Method::GET, "/v1/files/raw", "", Bytes::new()),
        )
        .await
        .unwrap();
        for name in [
            "connection",
            "keep-alive",
            "proxy-authenticate",
            "proxy-authorization",
            "te",
            "trailer",
            "transfer-encoding",
            "upgrade",
            "proxy-connection",
            "x-remove-response",
            "authorization",
            "api-key",
            "x-api-key",
            "x-goog-api-key",
        ] {
            assert!(
                !execution.response.headers().contains_key(name),
                "response header {name} reached the tool boundary"
            );
        }
        assert_eq!(
            execution
                .response
                .headers()
                .get("content-length")
                .and_then(|value| value.to_str().ok()),
            Some("4")
        );
        assert_eq!(
            execution
                .response
                .headers()
                .get_all("cookie")
                .iter()
                .map(|value| value.to_str().unwrap())
                .collect::<Vec<_>>(),
            ["upstream-session=secret"]
        );
        assert_eq!(
            execution
                .response
                .headers()
                .get_all("set-cookie")
                .iter()
                .map(|value| value.to_str().unwrap())
                .collect::<Vec<_>>(),
            ["upstream-session=secret"]
        );
        assert_eq!(
            execution
                .response
                .headers()
                .get_all("x-end-to-end")
                .iter()
                .map(|value| value.to_str().unwrap())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );

        let tool_response = crate::proxy::response_from_reqwest(execution.response, false)
            .await
            .unwrap();
        assert!(!tool_response.headers().contains_key("content-type"));
        assert_eq!(
            tool_response
                .headers()
                .get("content-length")
                .and_then(|value| value.to_str().ok()),
            Some("4")
        );
        assert_eq!(
            tool_response
                .headers()
                .get_all("x-end-to-end")
                .iter()
                .map(|value| value.to_str().unwrap())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );
        let tool_body = crate::test_body_bytes(tool_response.into_body())
            .await
            .unwrap();
        assert_eq!(tool_body.as_ref(), body);
        server.await.unwrap();
    }

    #[test]
    fn header_sanitizer_removes_nominated_header_alongside_close_token() {
        let mut headers = HeaderMap::new();
        headers.insert(
            reqwest::header::CONNECTION,
            reqwest::header::HeaderValue::from_static("close, X-Remove-Me"),
        );
        headers.insert(
            "x-remove-me",
            reqwest::header::HeaderValue::from_static("connection-scoped"),
        );
        headers.append(
            "x-end-to-end",
            reqwest::header::HeaderValue::from_static("first"),
        );
        headers.append(
            "x-end-to-end",
            reqwest::header::HeaderValue::from_static("second"),
        );

        strip_http_request_headers(&mut headers);

        assert!(!headers.contains_key("connection"));
        assert!(!headers.contains_key("x-remove-me"));
        assert_eq!(
            headers
                .get_all("x-end-to-end")
                .iter()
                .map(|value| value.to_str().unwrap())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );
    }

    #[test]
    fn header_sanitizer_keeps_valid_nominations_when_connection_contains_obs_text() {
        let mut headers = HeaderMap::new();
        headers.insert(
            reqwest::header::CONNECTION,
            reqwest::header::HeaderValue::from_bytes(b"X-Remove-Me, \x80invalid")
                .expect("opaque Connection value"),
        );
        headers.insert(
            "x-remove-me",
            reqwest::header::HeaderValue::from_static("connection-scoped"),
        );

        strip_http_request_headers(&mut headers);

        assert!(!headers.contains_key("connection"));
        assert!(!headers.contains_key("x-remove-me"));
    }

    #[test]
    fn lan_share_path_is_forwarded_only_to_another_lan_share_channel() {
        let ordinary = channel_for_surface("http://127.0.0.1:9/v1", ApiSurface::OpenAi, "verified");
        let mut lan_share = ordinary.clone();
        lan_share.set_source_driver(crate::source_driver::SourceDriverId::LanShare);

        let headers = || {
            let mut headers = HeaderMap::new();
            headers.insert(
                crate::lan_share::LAN_SHARE_PATH_HEADER,
                reqwest::header::HeaderValue::from_static("spoofed-public-path"),
            );
            headers.insert(
                crate::lan_share::LAN_SHARE_INTERNAL_PATH_HEADER,
                reqwest::header::HeaderValue::from_static("node-a,node-b"),
            );
            headers
        };

        let mut ordinary_headers = headers();
        strip_http_request_headers_for_channel(&mut ordinary_headers, &ordinary);
        assert!(!ordinary_headers.contains_key(crate::lan_share::LAN_SHARE_PATH_HEADER));
        assert!(!ordinary_headers.contains_key(crate::lan_share::LAN_SHARE_INTERNAL_PATH_HEADER));

        let mut lan_headers = headers();
        strip_http_request_headers_for_channel(&mut lan_headers, &lan_share);
        assert_eq!(
            lan_headers
                .get(crate::lan_share::LAN_SHARE_PATH_HEADER)
                .and_then(|value| value.to_str().ok()),
            Some("node-a,node-b"),
        );
        assert!(!lan_headers.contains_key(crate::lan_share::LAN_SHARE_INTERNAL_PATH_HEADER));

        let mut response_headers = headers();
        strip_http_response_headers(&mut response_headers);
        assert!(!response_headers.contains_key(crate::lan_share::LAN_SHARE_PATH_HEADER));
        assert!(!response_headers.contains_key(crate::lan_share::LAN_SHARE_INTERNAL_PATH_HEADER));
    }

    #[tokio::test]
    async fn keyless_anthropic_uses_caller_version_only_for_native_messages() {
        for (path, native) in [
            ("/anthropic/v1/messages", true),
            ("/v1/chat/completions", false),
        ] {
            let (base, receiver, server) = capture_server().await;
            let channel = channel_for_surface(&base, ApiSurface::Anthropic, "verified");
            let body = serde_json::json!({"model":"model-a","max_tokens":64,"messages":[{"role":"user","content":"test"}]});
            let mut req = request(Method::POST, path, "", Bytes::from(body.to_string()));
            req.headers
                .insert("anthropic-version", "2026-10-21".parse().unwrap());
            req.headers
                .insert("anthropic-beta", "native-feature".parse().unwrap());
            execute_channel_request(&Client::new(), &channel, req)
                .await
                .unwrap();
            let sent = receiver.await.unwrap();
            assert_eq!(
                captured_header(&sent, "anthropic-version"),
                Some(if native { "2026-10-21" } else { "2023-06-01" })
            );
            assert_eq!(
                captured_header(&sent, "anthropic-beta"),
                native.then_some("native-feature")
            );
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn opaque_request_does_not_add_anthropic_version_header() {
        let (base_url, receiver, server) = capture_server().await;
        let mut channel = channel_for_surface(&base_url, ApiSurface::Anthropic, "verified");
        channel.upstream_api_key = "upstream-secret".to_string();
        channel.surface_bindings[0].auth_scheme = "x_api_key".to_string();

        execute_channel_request(
            &Client::new(),
            &channel,
            request(
                Method::POST,
                "/anthropic/v1/future-operation",
                "",
                Bytes::new(),
            ),
        )
        .await
        .unwrap();
        let captured = receiver.await.unwrap();
        server.await.unwrap();

        assert_eq!(
            captured_header(&captured, "x-api-key"),
            Some("upstream-secret")
        );
        assert_eq!(captured_header(&captured, "anthropic-version"), None);
    }

    #[tokio::test]
    async fn opaque_request_preserves_valid_percent_encoded_slash_spelling() {
        let (base_url, receiver, server) = capture_server().await;
        let channel = channel_for_surface(&base_url, ApiSurface::OpenAi, "verified");

        execute_channel_request(
            &Client::new(),
            &channel,
            request(
                Method::GET,
                "/v1/files/part%2Fname%2fname",
                "",
                Bytes::new(),
            ),
        )
        .await
        .unwrap();
        let captured = receiver.await.unwrap();
        server.await.unwrap();

        assert_eq!(captured.target, "/v1/files/part%2Fname%2fname");
    }

    #[tokio::test]
    async fn opaque_request_appends_repeated_raw_query_exactly_once() {
        let (base_url, receiver, server) = capture_server().await;
        let channel = channel_for_surface(&base_url, ApiSurface::OpenAi, "verified");
        let mut request = request(
            Method::GET,
            "/v1/files/raw",
            "tag=one&tag=two%2Fthree&tag=one",
            Bytes::new(),
        );
        request.has_query = false;

        execute_channel_request(&Client::new(), &channel, request)
            .await
            .unwrap();
        let captured = receiver.await.unwrap();
        server.await.unwrap();

        assert_eq!(
            captured.target,
            "/v1/files/raw?tag=one&tag=two%2Fthree&tag=one"
        );
    }

    #[tokio::test]
    async fn opaque_request_preserves_bare_trailing_query_delimiter() {
        let (base_url, receiver, server) = capture_server().await;
        let channel = channel_for_surface(&base_url, ApiSurface::OpenAi, "verified");
        let mut request = request(Method::GET, "/v1/files/raw", "", Bytes::new());
        request.has_query = true;

        execute_channel_request(&Client::new(), &channel, request)
            .await
            .unwrap();
        let captured = receiver.await.unwrap();
        server.await.unwrap();

        assert_eq!(captured.target, "/v1/files/raw?");
    }

    #[tokio::test]
    async fn opaque_request_rejects_authority_replacing_relative_path() {
        let (base_url, mut receiver, server) = capture_server().await;
        let channel = channel_for_surface(&base_url, ApiSurface::Anthropic, "verified");

        let error = match execute_channel_request(
            &Client::new(),
            &channel,
            request(Method::GET, "/anthropic//evil.example/x", "", Bytes::new()),
        )
        .await
        {
            Ok(_) => panic!("authority-replacing opaque path unexpectedly executed"),
            Err(error) => error,
        };

        assert!(error.to_string().contains("provider-relative path"));
        assert!(matches!(
            receiver.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        server.abort();
    }

    #[tokio::test]
    async fn opaque_request_rejects_encoded_traversal() {
        let (base_url, mut receiver, server) = capture_server().await;
        let channel = channel_for_surface(&base_url, ApiSurface::OpenAi, "verified");

        let error = match execute_channel_request(
            &Client::new(),
            &channel,
            request(Method::GET, "/v1/files/%2e%2E%2fsecret", "", Bytes::new()),
        )
        .await
        {
            Ok(_) => panic!("encoded opaque traversal unexpectedly executed"),
            Err(error) => error,
        };

        assert!(error.to_string().contains("path traversal"));
        assert!(matches!(
            receiver.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        server.abort();
    }

    #[tokio::test]
    async fn opaque_request_rejects_invalid_percent_escape() {
        let (base_url, mut receiver, server) = capture_server().await;
        let channel = channel_for_surface(&base_url, ApiSurface::OpenAi, "verified");

        let error = match execute_channel_request(
            &Client::new(),
            &channel,
            request(Method::GET, "/v1/files/bad%2", "", Bytes::new()),
        )
        .await
        {
            Ok(_) => panic!("invalid opaque percent escape unexpectedly executed"),
            Err(error) => error,
        };

        assert!(error.to_string().contains("percent escape"));
        assert!(matches!(
            receiver.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        server.abort();
    }

    #[tokio::test]
    async fn opaque_request_rejects_configured_base_query() {
        let (base_url, mut receiver, server) = capture_server().await;
        let queried_base = format!("{base_url}/prefix?configured=1");
        let validation_error = parse_http_surface_base(&queried_base).expect_err("queried base");
        assert!(
            validation_error
                .to_string()
                .contains("must not contain a query")
        );
        let channel = channel_for_surface(&queried_base, ApiSurface::OpenAi, "verified");

        let error = match execute_channel_request(
            &Client::new(),
            &channel,
            request(Method::GET, "/v1/files/raw", "inbound=kept", Bytes::new()),
        )
        .await
        {
            Ok(_) => panic!("opaque request with queried base unexpectedly executed"),
            Err(error) => error,
        };

        assert_eq!(
            channel_execution_error_code(&error),
            Some("surface_operation_not_supported")
        );
        assert!(matches!(
            receiver.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        server.abort();
    }

    #[tokio::test]
    async fn openrouter_images_without_an_exact_declaration_are_rejected_before_execution() {
        let (base_url, mut receiver, server) = capture_server().await;
        let mut channel = channel_for_surface(&base_url, ApiSurface::OpenAi, "verified");
        channel.set_source_driver(crate::source_driver::SourceDriverId::Openrouter);
        for path in [
            "/v1/images/generations",
            "/v1/images/edits",
            "/v1/images/variations",
        ] {
            let result = execute_channel_request(
                &Client::new(),
                &channel,
                request(
                    Method::POST,
                    path,
                    "",
                    Bytes::from_static(br#"{"model":"vendor/image","prompt":"test"}"#),
                ),
            )
            .await;
            let Err(error) = result else {
                panic!("incompatible image endpoint executed")
            };
            assert_eq!(
                channel_execution_error_code(&error),
                Some("surface_operation_not_supported")
            );
        }
        assert!(matches!(
            receiver.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        server.abort();
        for driver in crate::source_driver::ALL_SOURCE_DRIVER_IDS {
            if driver != crate::source_driver::SourceDriverId::Openrouter {
                assert!(crate::openrouter::supports_operation(
                    driver,
                    ApiOperation::ImagesGenerations
                ));
            }
        }
    }

    #[tokio::test]
    async fn console_images_reject_explicitly_unsupported_operations_before_dispatch() {
        let (base, mut receiver, server) = capture_server().await;
        let mut channel = channel_for_surface(&base, ApiSurface::OpenAi, "verified");
        channel.set_source_driver(crate::source_driver::SourceDriverId::OpencodeConsole);
        // A new dialect, or a reference-only model on a known endpoint.
        for api in [None, Some(crate::coding_gateway::ConsoleImageApi::Openai)] {
            channel.capability_profiles = vec![crate::model::ChannelCapabilityProfile {
                model_pattern: "canvas".into(),
                verification_state: "declared".into(),
                catalog_metadata: true,
                opencode_image_api: api,
                catalog_image_operations: Some(crate::image_models::ImageOperations {
                    generate: false,
                    edit: api.is_some(),
                }),
                ..Default::default()
            }];
            let mut req = request(
                Method::POST,
                "/v1/images/generations",
                "",
                Bytes::from_static(br#"{"model":"canvas","prompt":"sea"}"#),
            );
            req.selected_upstream_model = Some("canvas".into());
            let Err(error) = execute_channel_request(&Client::new(), &channel, req).await else {
                panic!("explicitly unsupported operation was dispatched");
            };
            assert_eq!(
                channel_execution_error_code(&error),
                Some("surface_operation_not_supported")
            );
        }
        assert!(matches!(
            receiver.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        server.abort();
    }

    #[tokio::test]
    async fn console_image_edit_uses_the_declared_xai_path_and_json_on_the_configured_origin() {
        let (base, captured, server) = capture_server().await;
        let mut channel = channel_for_surface(
            &format!("{base}/inference/openai/v1"),
            ApiSurface::OpenAi,
            "verified",
        );
        channel.set_source_driver(crate::source_driver::SourceDriverId::OpencodeConsole);
        let dir = tempfile::tempdir().unwrap();
        let credential = dir.path().join("console.json");
        std::fs::write(
            &credential,
            serde_json::json!({"access_token":"fixture","expires_at":crate::now_unix()+3600})
                .to_string(),
        )
        .unwrap();
        channel.subscription.credential_ref = credential.display().to_string();
        channel
            .capability_profiles
            .push(crate::model::ChannelCapabilityProfile {
                model_pattern: "canvas".into(),
                verification_state: "declared".into(),
                catalog_metadata: true,
                opencode_image_api: Some(crate::coding_gateway::ConsoleImageApi::Xai),
                ..Default::default()
            });
        let mut req = request(Method::POST, "/v1/images/edits", "", Bytes::from_static(
            b"--ref\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ncanvas\r\n--ref\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nsea\r\n--ref\r\nContent-Disposition: form-data; name=\"image\"; filename=\"a.png\"\r\nContent-Type: image/png\r\n\r\ni\r\n--ref--\r\n"));
        req.selected_upstream_model = Some("canvas".into());
        req.headers.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("multipart/form-data; boundary=ref"),
        );
        execute_channel_request(&Client::new(), &channel, req)
            .await
            .unwrap();
        let sent = captured.await.unwrap();
        server.await.unwrap();
        assert_eq!(sent.target, "/inference/xai/v1/images/edits");
        let wire: serde_json::Value = serde_json::from_slice(&sent.body).unwrap();
        assert_eq!(wire["model"], "canvas");
        assert_eq!(wire["prompt"], "sea");
        assert!(
            sent.body
                .windows(b"data:image/png;base64,aQ==".len())
                .any(|w| w == b"data:image/png;base64,aQ==")
        );
    }

    #[tokio::test]
    async fn openrouter_images_generate_and_edit_through_the_native_endpoint() {
        use crate::image_models::ImageOperations;
        for edit in [false, true] {
            let reply = r#"{"data":[{"b64_json":"aQ=="}],"usage":{"prompt_tokens":0,"completion_tokens":4175,"cost":0.04}}"#;
            let (base, captured, server) = capture_server_with_response(format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()).into_bytes()).await;
            let mut channel =
                channel_for_surface(&format!("{base}/api/v1"), ApiSurface::OpenAi, "verified");
            channel.set_source_driver(crate::source_driver::SourceDriverId::Openrouter);
            channel
                .capability_profiles
                .push(crate::model::ChannelCapabilityProfile {
                    model_pattern: "vendor/canvas".into(),
                    verification_state: "declared".into(),
                    capability_layer: "model_wire".into(),
                    catalog_image_operations: Some(ImageOperations {
                        generate: true,
                        edit: true,
                    }),
                    ..Default::default()
                });
            let (path, body, content_type) = if edit {
                (
                    "/v1/images/edits",
                    "--ref\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nvendor/canvas\r\n--ref\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nsea\r\n--ref\r\nContent-Disposition: form-data; name=\"image\"; filename=\"a.png\"\r\nContent-Type: image/png\r\n\r\ni\r\n--ref--\r\n",
                    "multipart/form-data; boundary=ref",
                )
            } else {
                (
                    "/v1/images/generations",
                    r#"{"prompt":"sea","model":"canvas","size":"1024x1024","response_format":"b64_json"}"#,
                    "application/json",
                )
            };
            let mut req = request(Method::POST, path, "", Bytes::from_static(body.as_bytes()));
            req.selected_upstream_model = Some("vendor/canvas".into());
            req.headers.insert(
                reqwest::header::CONTENT_TYPE,
                reqwest::header::HeaderValue::from_static(content_type),
            );
            let result = execute_channel_request(&Client::new(), &channel, req)
                .await
                .unwrap();
            let response: serde_json::Value = result.response.json().await.unwrap();
            let sent = captured.await.unwrap();
            server.await.unwrap();
            assert_eq!(sent.target, "/api/v1/images");
            let wire: serde_json::Value = serde_json::from_slice(&sent.body).unwrap();
            assert_eq!(wire["model"], "vendor/canvas");
            assert_eq!(wire["prompt"], "sea");
            if edit {
                assert_eq!(
                    wire["input_references"],
                    serde_json::json!([{"type":"image_url","image_url":{"url":"data:image/png;base64,aQ=="}}])
                );
                assert!(wire.get("images").is_none());
            } else {
                assert_eq!(wire["size"], "1024x1024");
                assert_eq!(wire["response_format"], "b64_json");
            }
            assert_eq!(response["data"][0]["b64_json"], "aQ==");
            assert_eq!(response["usage"], serde_json::json!({"cost": 0.04}));
        }
    }

    #[test]
    fn opaque_target_rejects_unsafe_provider_relative_forms() {
        let mut channel =
            channel_from_supplier("channel-1".to_string(), &default_supplier_config());
        channel.upstream_base_url = "https://api.example.com/root".to_string();
        channel.surface_bindings =
            crate::channel_surface::normalize_channel_surface_bindings(&channel);
        let target = crate::channel_surface::preferred_channel_surface_target(&channel).unwrap();
        let mut route = resolve_api_route("GET", "/v1/future-operation", false).unwrap();
        assert_eq!(route.operation, ApiOperation::Opaque);

        for unsafe_path in [
            "https://evil.example/x",
            "//evil.example/x",
            "/v1/../secret",
            "/v1/./secret",
            "/v1\\..\\secret",
            "/v1/%5c..%5Csecret",
        ] {
            route.relative_path = unsafe_path.to_string();
            assert!(
                resolve_target_url(
                    &channel,
                    &target,
                    &route,
                    &Method::GET,
                    unsafe_path,
                    "model",
                )
                .is_err(),
                "unsafe path was accepted: {unsafe_path}"
            );
        }
    }

    #[test]
    fn typed_target_retains_protocol_owned_query_but_rejects_unsafe_path_or_fragment() {
        assert!(
            validate_typed_provider_relative_target(
                "/v1beta/models/gemini:streamGenerateContent?alt=sse"
            )
            .is_ok()
        );
        assert!(
            validate_typed_provider_relative_target(
                "/v1beta/models/%2e%2e%2fsecret:streamGenerateContent?alt=sse"
            )
            .is_err()
        );
        assert!(
            validate_typed_provider_relative_target(
                "/v1beta/models/gemini:streamGenerateContent?alt=sse#fragment"
            )
            .is_err()
        );
    }

    #[test]
    fn opaque_target_rejects_recursively_encoded_unsafe_paths() {
        for unsafe_path in [
            "/%252f%252fevil.example/x",
            "/v1/%252e%252e%252fsecret",
            "/v1/%25255c..%25255csecret",
        ] {
            assert!(
                validate_opaque_provider_relative_path(unsafe_path).is_err(),
                "recursively encoded unsafe path was accepted: {unsafe_path}"
            );
        }

        let mut unstable = "/v1/%2e%2e%2fsecret".to_string();
        for _ in 0..8 {
            unstable = unstable.replace('%', "%25");
        }
        assert!(
            validate_opaque_provider_relative_path(&unstable).is_err(),
            "unstable recursive encoding was accepted: {unstable}"
        );
    }

    #[test]
    fn opaque_target_rejects_recursive_encoding_even_when_decoded_value_is_safe() {
        for recursive_path in [
            "/v1/files/name%2520with%2520spaces",
            "/v1/files/part%252Fname",
            "/v1/files/literal%2525value",
        ] {
            assert!(
                validate_opaque_provider_relative_path(recursive_path).is_err(),
                "recursive encoding was accepted: {recursive_path}"
            );
        }
    }

    #[test]
    fn opaque_target_accepts_single_encoded_non_traversal_characters() {
        for safe_path in [
            "/v1/files/name%20with%20spaces",
            "/v1/files/literal%25value",
            "/v1/files/part%2Fname%2fname",
        ] {
            validate_opaque_provider_relative_path(safe_path)
                .unwrap_or_else(|error| panic!("safe path {safe_path} was rejected: {error}"));
        }
    }

    #[test]
    fn opaque_target_validates_configured_http_surface_base() {
        let channel = channel_from_supplier("channel-1".to_string(), &default_supplier_config());
        let mut target = ChannelSurfaceTarget {
            surface: ApiSurface::OpenAi,
            base_url: String::new(),
            endpoint_profile: "openai_compatible".to_string(),
            auth_scheme: "none".to_string(),
            protocol: crate::protocol::kind::ProtocolKind::OpenAiChat,
        };
        let route = resolve_api_route("GET", "/v1/future-operation", false).unwrap();

        for invalid_base in [
            "ftp://api.example.com/root",
            "https:///root",
            "https://user@api.example.com/root",
            "https://@api.example.com/root",
            "https://api.example.com/root?configured=1",
            "https://api.example.com/root#fragment",
        ] {
            target.base_url = invalid_base.to_string();
            assert!(
                resolve_target_url(
                    &channel,
                    &target,
                    &route,
                    &Method::GET,
                    "/v1/future-operation",
                    "model",
                )
                .is_err(),
                "invalid base was accepted: {invalid_base}"
            );
        }

        target.base_url = "https://api.example.com:8443/root".to_string();
        let url = resolve_target_url(
            &channel,
            &target,
            &route,
            &Method::GET,
            "/v1/files/part%2Fname%2fname",
            "model",
        )
        .unwrap();
        assert_eq!(
            url,
            "https://api.example.com:8443/root/v1/files/part%2Fname%2fname"
        );
    }

    #[tokio::test]
    async fn opaque_request_rejects_cross_surface_target_before_http_send() {
        let (base_url, mut receiver, server) = capture_server().await;
        let channel = channel_for_surface(&base_url, ApiSurface::Anthropic, "verified");

        let error = match execute_channel_request(
            &Client::new(),
            &channel,
            request(Method::POST, "/v1/future-operation", "", Bytes::new()),
        )
        .await
        {
            Ok(_) => panic!("cross-surface opaque request unexpectedly executed"),
            Err(error) => error,
        };

        assert!(error.to_string().contains("matching openai surface"));
        assert!(matches!(
            receiver.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        server.abort();
    }

    #[tokio::test]
    async fn opaque_request_rejects_unverified_surface_before_http_send() {
        let (base_url, mut receiver, server) = capture_server().await;
        let channel = channel_for_surface(&base_url, ApiSurface::OpenAi, "declared");

        let error = match execute_channel_request(
            &Client::new(),
            &channel,
            request(Method::POST, "/v1/future-operation", "", Bytes::new()),
        )
        .await
        {
            Ok(_) => panic!("unverified opaque request unexpectedly executed"),
            Err(error) => error,
        };

        assert!(error.to_string().contains("matching openai surface"));
        assert!(matches!(
            receiver.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        server.abort();
    }

    #[tokio::test]
    async fn registered_operation_retains_existing_model_rewrite() {
        let (base_url, receiver, server) = capture_server().await;
        let channel = channel_for_surface(&base_url, ApiSurface::OpenAi, "verified");

        let execution = execute_channel_request(
            &Client::new(),
            &channel,
            request(
                Method::POST,
                "/v1/chat/completions",
                "",
                Bytes::from_static(br#"{"model":"public-model","messages":[]}"#),
            ),
        )
        .await
        .unwrap();
        let captured = receiver.await.unwrap();
        server.await.unwrap();

        assert!(!execution.opaque);
        assert_eq!(captured.target, "/v1/chat/completions");
        assert_eq!(
            captured.body,
            br#"{"model":"selected-target-model","messages":[]}"#
        );
    }

    #[tokio::test]
    async fn registered_operation_preserves_bare_trailing_query_delimiter() {
        let (base_url, receiver, server) = capture_server().await;
        let channel = channel_for_surface(&base_url, ApiSurface::OpenAi, "verified");
        let mut request = request(
            Method::POST,
            "/v1/chat/completions",
            "",
            Bytes::from_static(br#"{"model":"public-model","messages":[]}"#),
        );
        request.has_query = true;

        execute_channel_request(&Client::new(), &channel, request)
            .await
            .unwrap();
        let captured = receiver.await.unwrap();
        server.await.unwrap();

        assert_eq!(captured.target, "/v1/chat/completions?");
    }

    #[tokio::test]
    async fn registered_operation_override_preserves_its_bare_fixed_query_delimiter() {
        let (base_url, receiver, server) = capture_server().await;
        let mut channel = channel_for_surface(&base_url, ApiSurface::OpenAi, "verified");
        channel.surface_bindings[0].operation_overrides = vec![OperationEndpointOverride {
            operation: "chat_completions".to_string(),
            method: "POST".to_string(),
            url: format!("{base_url}/fixed?"),
        }];

        execute_channel_request(
            &Client::new(),
            &channel,
            request(
                Method::POST,
                "/v1/chat/completions",
                "",
                Bytes::from_static(br#"{"model":"public-model","messages":[]}"#),
            ),
        )
        .await
        .unwrap();
        let captured = receiver.await.unwrap();
        server.await.unwrap();

        assert_eq!(captured.target, "/fixed?");
    }

    #[tokio::test]
    async fn registered_protocol_less_operation_retains_existing_model_rewrite() {
        let (base_url, receiver, server) = capture_server().await;
        let channel = channel_for_surface(&base_url, ApiSurface::OpenAi, "verified");

        let execution = execute_channel_request(
            &Client::new(),
            &channel,
            request(
                Method::POST,
                "/v1/embeddings",
                "",
                Bytes::from_static(br#"{"model":"public-model","input":"hello"}"#),
            ),
        )
        .await
        .unwrap();
        let captured = receiver.await.unwrap();
        server.await.unwrap();

        assert!(!execution.opaque);
        assert_eq!(captured.target, "/v1/embeddings");
        assert_eq!(
            captured.body,
            br#"{"model":"selected-target-model","input":"hello"}"#
        );
    }

    #[tokio::test]
    async fn embedding_operations_reject_cross_surface_before_upstream_execution() {
        for (path, body, targets) in [
            (
                "/v1/embeddings",
                br#"{"model":"public-model","input":"hello"}"#.as_slice(),
                [ApiSurface::Gemini, ApiSurface::Anthropic],
            ),
            (
                "/gemini/v1beta/models/public-model:embedContent",
                br#"{"content":{"parts":[{"text":"hello"}]}}"#.as_slice(),
                [ApiSurface::OpenAi, ApiSurface::Anthropic],
            ),
        ] {
            for target in targets {
                let channel = channel_for_surface("http://127.0.0.1:1", target, "verified");
                let error = execute_channel_request(
                    &Client::new(),
                    &channel,
                    request(Method::POST, path, "", Bytes::copy_from_slice(body)),
                )
                .await
                .expect_err("embedding requires its native surface");
                assert_eq!(
                    channel_execution_error_code(&error),
                    Some("surface_operation_not_supported"),
                    "{path} to {target:?}: {error}"
                );
            }
        }
    }

    #[tokio::test]
    async fn native_embedding_keeps_its_operation_and_fields_despite_generation_hint() {
        for selected_protocol in [None, Some("openai_chat")] {
            let (base_url, receiver, server) = capture_server().await;
            let mut channel = channel_for_surface(&base_url, ApiSurface::Gemini, "verified");
            let openai = channel_for_surface("http://127.0.0.1:1", ApiSurface::OpenAi, "verified");
            channel.surface_bindings.extend(openai.surface_bindings);
            channel.v2.default_target = openai.v2.default_target;
            let body = Bytes::from_static(br#"{ "content": {"parts":[{"text":"hello"}]}, "taskType":"RETRIEVAL_DOCUMENT", "outputDimensionality":512, "future_option":{"keep":true} }"#);
            let mut inbound = request(
                Method::POST,
                "/gemini/v1beta/models/public-model:embedContent",
                "trace=kept",
                body.clone(),
            );
            inbound.selected_target_protocol = selected_protocol.map(str::to_string);
            let execution = execute_channel_request(&Client::new(), &channel, inbound)
                .await
                .unwrap();
            let captured = receiver.await.unwrap();
            server.await.unwrap();
            assert!(execution.native_passthrough);
            assert!(execution.improvement_faults.is_empty());
            assert_eq!(
                captured.target,
                "/v1beta/models/selected-target-model:embedContent?trace=kept"
            );
            assert_eq!(captured.body, body);
        }
    }

    #[test]
    fn foreign_resource_references_are_blocked_before_a_cross_protocol_send() {
        use serde_json::json;
        let moderation =
            json!({"model":"omni-moderation-latest","policy":{"input":{"mode":"block"}}});
        for (source, key, value) in [
            (
                "gemini_native",
                "cached_content",
                json!("cachedContents/private"),
            ),
            (
                "openai_responses",
                "previous_response_id",
                json!("resp_private"),
            ),
            ("openai_responses", "conversation", json!("conv_owned")),
            (
                "openai_responses",
                "conversation",
                json!({"id":"conv_owned"}),
            ),
            (
                "openai_responses",
                "prompt",
                json!({"id":"pmpt_owned","version":"2"}),
            ),
            ("openai_responses", "background", json!(true)),
            (
                "openai_responses",
                "background_options",
                json!({"continuation_id":"job_1"}),
            ),
            (
                "openai_responses",
                "storage_routing",
                json!({"routing_key":"tenant-a"}),
            ),
            ("openai_responses", "moderation", moderation.clone()),
            ("openai_chat", "moderation", moderation),
            ("anthropic_messages", "container", json!("container-owned")),
            (
                "anthropic_messages",
                "container",
                json!({"id":"container-owned"}),
            ),
            ("anthropic_messages", "inference_geo", json!("us")),
        ] {
            let (path, mut body) = match source {
                "gemini_native" => (
                    "/gemini/v1/models/m:generateContent",
                    json!({"contents":[{"role":"user","parts":[{"text":"go"}]}]}),
                ),
                "anthropic_messages" => (
                    "/anthropic/v1/messages",
                    json!({"model":"m","max_tokens":32,"messages":[{"role":"user","content":"go"}]}),
                ),
                "openai_chat" => (
                    "/v1/chat/completions",
                    json!({"model":"m","messages":[{"role":"user","content":"go"}]}),
                ),
                _ => ("/v1/responses", json!({"model":"m","input":"go"})),
            };
            body[key] = value.clone();
            let body = body.to_string();
            for target in [
                "openai_chat",
                "openai_responses",
                "anthropic_messages",
                "gemini_native",
            ] {
                let result = crate::proxy::upstream_request_for_api_format_with_profiles_report(
                    target,
                    path,
                    &body,
                    "m",
                    &[],
                );
                if source == target {
                    let forwarded: serde_json::Value =
                        serde_json::from_str(&result.unwrap().body).unwrap();
                    assert_eq!(forwarded[key], value);
                } else {
                    let error = result.err().expect("required upstream state must survive");
                    let payload: serde_json::Value =
                        serde_json::from_str(&error.to_string()).unwrap();
                    assert_eq!(payload["protocol"], source);
                    assert!(
                        matches!(
                            payload["error_kind"].as_str(),
                            Some("capability_mismatch" | "conversation_state_incompatible")
                        ),
                        "{source} -> {target}, {key}: {payload}"
                    );
                }
            }
        }
        for target in ["openai_chat", "anthropic_messages", "gemini_native"] {
            let body = r#"{"model":"m","conversation":null,"previous_response_id":null,"background":false,"input":"go"}"#;
            crate::proxy::upstream_request_for_api_format_with_profiles_report(
                target,
                "/v1/responses",
                body,
                "m",
                &[],
            )
            .expect("a fresh foreground request needs no stored state");
        }
    }

    #[test]
    fn gemini_carrier_preserves_native_options_and_nested_count_operation() {
        use crate::protocol::continuation::{encode_carrier, stream_artifact, tool_call_entries};
        use crate::protocol::ir::{ArtifactKind, ContentBlockKind};
        use serde_json::json;
        let artifact = stream_artifact(
            ArtifactKind::GeminiThoughtSignature,
            json!("native-signature"),
            ContentBlockKind::ToolCall,
            Some("gemini-test"),
        );
        let carrier = encode_carrier(tool_call_entries("c1", &[artifact])).unwrap();
        let generation = json!({"model":"models/gemini-test","contents":[
            {"role":"user","parts":[{"text":"run"}]},
            {"role":"model","parts":[{"functionCall":{"name":"run","id":"c1","args":{}},"thoughtSignature":carrier}]},
            {"role":"user","parts":[{"functionResponse":{"name":"run","id":"c1","response":{"ok":true}}}]}
        ], "generationConfig":{"futureOption":42}, "tools":[{"retrieval":{"future":true}}],
        "toolConfig":{"retrievalConfig":{"languageCode":"en"}}, "cachedContent":"cachedContents/owned"});
        for (action, nested) in [
            ("generateContent", None),
            ("countTokens", None),
            ("countTokens", Some("generateContentRequest")),
            ("countTokens", Some("generate_content_request")),
        ] {
            let input = nested.map_or_else(
                || generation.clone(),
                |key| json!({(key):generation,"extension":7}),
            );
            let path = format!("/gemini/v1beta/models/gemini-test:{action}");
            let result = crate::proxy::upstream_request_for_api_format_with_profiles_report(
                "gemini_native",
                &path,
                &input.to_string(),
                "gemini-test",
                &[],
            )
            .unwrap();
            assert!(result.path.ends_with(action));
            let body: serde_json::Value = serde_json::from_str(&result.body).unwrap();
            let actual = nested.map_or(&body, |key| &body[key]);
            if nested.is_some() {
                assert_eq!(body["extension"], 7);
                assert_eq!(actual["model"], "models/gemini-test");
            }
            for key in ["generationConfig", "tools", "toolConfig", "cachedContent"] {
                assert_eq!(actual[key], generation[key]);
            }
            assert_eq!(
                actual.pointer("/contents/1/parts/0/thoughtSignature"),
                Some(&json!("native-signature"))
            );
        }
    }

    #[tokio::test]
    async fn native_gemini_count_tokens_keeps_the_count_tokens_operation() {
        let (base_url, receiver, server) = capture_server().await;
        let channel = channel_for_surface(&base_url, ApiSurface::Gemini, "verified");
        let original = r#"{ "generateContentRequest" : { "model" : "models/public-model", "cachedContent" : "cachedContents/cache_owned", "contents" : [{"role":"user","parts":[{"text":"count me"}]}], "future" : 1.2300e+09 }, "extension" : [1,2,3] }"#;

        let execution = execute_channel_request(
            &Client::new(),
            &channel,
            request(
                Method::POST,
                "/gemini/v1beta/models/public-model:countTokens",
                "",
                Bytes::from_static(original.as_bytes()),
            ),
        )
        .await
        .unwrap();
        let captured = receiver.await.unwrap();
        server.await.unwrap();

        assert!(execution.native_passthrough);
        assert!(execution.improvement_faults.is_empty());
        assert_eq!(
            captured.target,
            "/v1beta/models/selected-target-model:countTokens"
        );
        let body: serde_json::Value = serde_json::from_slice(&captured.body).unwrap();
        assert_eq!(
            body["generateContentRequest"]["cachedContent"],
            "cachedContents/cache_owned"
        );
        assert_eq!(
            body["generateContentRequest"]["model"],
            "models/selected-target-model"
        );
        assert_eq!(
            captured.body.as_slice(),
            original
                .replace("models/public-model", "models/selected-target-model")
                .as_bytes()
        );
    }

    #[tokio::test]
    async fn cached_content_count_is_never_estimated_from_only_visible_text() {
        let (base_url, receiver, server) = capture_server().await;
        let channel = channel_for_surface(&base_url, ApiSurface::OpenAi, "verified");
        for body in [
            br#"{"cachedContent":"cachedContents/owned","contents":[]}"#.as_slice(),
            br#"{"generateContentRequest":{"cachedContent":"cachedContents/owned","contents":[]}}"#,
            br#"{"generate_content_request":{"cached_content":"cachedContents/owned"}}"#,
        ] {
            let error = execute_channel_request(
                &Client::new(),
                &channel,
                request(
                    Method::POST,
                    "/gemini/v1beta/models/gemini-public:countTokens",
                    "",
                    Bytes::copy_from_slice(body),
                ),
            )
            .await
            .unwrap_err();
            assert_eq!(
                channel_execution_error_code(&error),
                Some("surface_operation_not_supported")
            );
            assert!(error.to_string().contains("cachedContent"));
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), receiver)
                .await
                .is_err()
        );
        server.abort();
    }

    #[tokio::test]
    async fn openrouter_wire_model_wrapper_covers_chat_responses_and_messages() {
        for (surface, protocol, path, tail) in [
            (
                ApiSurface::OpenAi,
                "openai_chat",
                "/v1/chat/completions",
                r#""messages":[{"role":"user","content":"ping"}]"#,
            ),
            (
                ApiSurface::OpenAi,
                "openai_responses",
                "/v1/responses",
                r#""input":[{"type":"custom_tool_call_output","call_id":"call_unchanged","output":"ok"},{"type":"reasoning","encrypted_content":"opaque"}],"store":false"#,
            ),
            (
                ApiSurface::Anthropic,
                "anthropic_messages",
                "/anthropic/v1/messages",
                r#""messages":[{"role":"user","content":"ping"}],"max_tokens":32"#,
            ),
        ] {
            let (base, receiver, server) = capture_server().await;
            let mut channel = channel_for_surface(&base, surface, "verified");
            channel.set_source_driver(crate::source_driver::SourceDriverId::Openrouter);
            channel.v2.default_target.surface = surface;
            channel.v2.default_target.protocol =
                crate::protocol::kind::ProtocolKind::parse(protocol).unwrap();
            channel.surface_bindings[0].protocols[0].protocol = protocol.into();
            channel.models = vec!["gpt-5.6-luna".into()];
            let body = format!("{{ \"model\": \"gpt-5.6-luna\", {tail} }}");
            let mut inbound = request(Method::POST, path, "", Bytes::from(body.clone()));
            inbound.selected_upstream_model = Some("gpt-5.6-luna".into());
            inbound.cache_identity = Some("c1_user_model_session".into());
            let execution = execute_channel_request(&Client::new(), &channel, inbound)
                .await
                .unwrap();
            let captured = receiver.await.unwrap();
            server.await.unwrap();
            assert_eq!(execution.upstream_model, "gpt-5.6-luna");
            assert_eq!(
                captured_header(&captured, "x-session-id"),
                Some("c1_user_model_session")
            );
            assert_eq!(
                captured_header(&captured, "x-openrouter-metadata"),
                Some("enabled")
            );
            assert_eq!(
                String::from_utf8(captured.body).unwrap(),
                body.replacen("gpt-5.6-luna", "openai/gpt-5.6-luna", 1)
            );
        }
    }

    #[tokio::test]
    async fn openrouter_transcription_forwards_selected_wire_and_preserves_audio() {
        let (base, receiver, server) = capture_server().await;
        let mut channel = channel_for_surface(&base, ApiSurface::OpenAi, "verified");
        channel.set_source_driver(crate::source_driver::SourceDriverId::Openrouter);
        let wire = "microsoft/azure-llm-speech";
        channel.models = vec![wire.into()];
        let body =
            r#"{ "model":"azure-llm-speech", "input_audio":{"data":"AA==","format":"wav"} }"#;
        let mut inbound = request(
            Method::POST,
            "/v1/audio/transcriptions",
            "",
            Bytes::from_static(body.as_bytes()),
        );
        inbound.selected_upstream_model = Some(wire.into());
        execute_channel_request(&Client::new(), &channel, inbound)
            .await
            .unwrap();
        let captured = receiver.await.unwrap();
        server.await.unwrap();
        assert_eq!(captured.target, "/v1/audio/transcriptions");
        assert_eq!(
            String::from_utf8(captured.body).unwrap(),
            body.replacen("azure-llm-speech", wire, 1)
        );
    }

    #[tokio::test]
    async fn openrouter_preserves_native_streams_and_upstream_error_details() {
        for (surface, protocol, path, tail) in [
            (
                ApiSurface::OpenAi,
                "openai_chat",
                "/v1/chat/completions",
                r#""messages":[{"role":"user","content":"exact cache prefix"}]"#,
            ),
            (
                ApiSurface::OpenAi,
                "openai_responses",
                "/v1/responses",
                r#""input":[{"type":"custom_tool_call_output","call_id":"call_keep","output":"unchanged"}],"store":false"#,
            ),
            (
                ApiSurface::Anthropic,
                "anthropic_messages",
                "/anthropic/v1/messages",
                r#""messages":[],"max_tokens":16"#,
            ),
        ] {
            for (status, stream, content_type, response_body) in [
                (
                    200,
                    true,
                    "text/event-stream",
                    "event: provider_specific\ndata: {\"usage\":{\"cache_read_input_tokens\":2816},\"encrypted_content\":\"opaque\"}\n\ndata: [DONE]\n\n",
                ),
                (
                    200,
                    true,
                    "text/event-stream",
                    "event: error\ndata: {\"error\":{\"code\":\"provider_unavailable\",\"message\":\"original supplier detail\"}}\n\n",
                ),
                (
                    402,
                    false,
                    "application/json",
                    r#"{"error":{"code":402,"message":"Insufficient credits","metadata":{"provider_name":"fixture"}}}"#,
                ),
                (
                    429,
                    true,
                    "application/json",
                    r#"{"error":{"code":429,"message":"upstream rate limit","metadata":{"raw":"original supplier detail"}}}"#,
                ),
                (
                    503,
                    false,
                    "application/json",
                    r#"{"error":{"code":503,"message":"temporarily unavailable"}}"#,
                ),
            ] {
                let response = format!(
                    "HTTP/1.1 {status} Test\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nRetry-After: 7\r\nX-Request-Id: upstream-fixture\r\nConnection: close\r\n\r\n{response_body}",
                    response_body.len()
                );
                let (base, receiver, server) =
                    capture_server_with_response(response.into_bytes()).await;
                let mut channel = channel_for_surface(&base, surface, "verified");
                channel.set_source_driver(crate::source_driver::SourceDriverId::Openrouter);
                channel.v2.default_target = crate::model::ChannelTarget {
                    surface,
                    protocol: crate::protocol::kind::ProtocolKind::parse(protocol).unwrap(),
                };
                channel.surface_bindings[0].protocols[0].protocol = protocol.into();
                channel.models = vec!["Vendor/Branch/model:free".into()];
                let body = format!("{{ \"model\": \"model:free\", \"stream\":{stream}, {tail} }}");
                let mut inbound = request(Method::POST, path, "", Bytes::from(body.clone()));
                inbound.selected_upstream_model = None;
                inbound.stream_requested = Some(stream);
                let execution = execute_channel_request(&Client::new(), &channel, inbound)
                    .await
                    .unwrap();
                let captured = receiver.await.unwrap();
                server.await.unwrap();
                assert!(
                    execution.native_passthrough,
                    "{protocol} was unexpectedly converted"
                );
                assert_eq!(execution.response.status().as_u16(), status);
                assert_eq!(execution.response.headers()["retry-after"], "7");
                assert_eq!(
                    execution.response.headers()["x-request-id"],
                    "upstream-fixture"
                );
                assert_eq!(execution.response.text().await.unwrap(), response_body);
                assert_eq!(
                    String::from_utf8(captured.body).unwrap(),
                    body.replacen("model:free", "Vendor/Branch/model:free", 1)
                );
            }
        }
    }

    #[tokio::test]
    async fn caller_context_hint_survives_selection_of_an_unhinted_upstream_id() {
        for (surface, protocol, path, driver, wire, tail) in [
            (
                ApiSurface::Anthropic,
                "anthropic_messages",
                "/anthropic/v1/messages",
                crate::source_driver::SourceDriverId::AnthropicApi,
                "claude-sonnet-4-6",
                r#""messages":[],"max_tokens":16"#,
            ),
            (
                ApiSurface::OpenAi,
                "openai_chat",
                "/v1/chat/completions",
                crate::source_driver::SourceDriverId::Openrouter,
                "anthropic/claude-sonnet-4.6",
                r#""messages":[]"#,
            ),
            (
                ApiSurface::OpenAi,
                "openai_responses",
                "/v1/responses",
                crate::source_driver::SourceDriverId::Openrouter,
                "anthropic/claude-sonnet-4.6",
                r#""input":[],"store":false"#,
            ),
            (
                ApiSurface::Anthropic,
                "anthropic_messages",
                "/anthropic/v1/messages",
                crate::source_driver::SourceDriverId::CustomEndpoint,
                "Vendor/claude-custom[1m]",
                r#""messages":[],"max_tokens":16"#,
            ),
        ] {
            let (base, receiver, server) = capture_server().await;
            let mut channel = channel_for_surface(&base, surface, "verified");
            channel.set_source_driver(driver);
            channel.v2.default_target = crate::model::ChannelTarget {
                surface,
                protocol: crate::protocol::kind::ProtocolKind::parse(protocol).unwrap(),
            };
            channel.surface_bindings[0].protocols[0].protocol = protocol.into();
            channel.models = vec![wire.into()];
            let body = format!("{{ \"model\": \"claude-sonnet-4-6[1m]\", {tail} }}");
            let mut inbound = request(Method::POST, path, "", Bytes::from(body.clone()));
            inbound.selected_upstream_model = Some(wire.into());
            inbound
                .headers
                .insert("anthropic-beta", "compact-2026-01-12".parse().unwrap());
            execute_channel_request(&Client::new(), &channel, inbound)
                .await
                .unwrap();
            let captured = receiver.await.unwrap();
            server.await.unwrap();
            // Current native 1M Claude models need no legacy beta. Do not
            // manufacture an extra header from the tool-only context hint.
            assert_eq!(
                captured_header(&captured, "anthropic-beta"),
                Some("compact-2026-01-12")
            );
            assert_eq!(
                String::from_utf8(captured.body).unwrap(),
                body.replacen("claude-sonnet-4-6[1m]", wire, 1)
            );
        }
    }

    #[tokio::test]
    async fn priced_variants_keep_wire_identity_and_context_hints_are_not_upstream_skus() {
        for (driver, wire) in [
            (
                crate::source_driver::SourceDriverId::Openrouter,
                "nex-agi/nex-n2.5-mini:free",
            ),
            (
                crate::source_driver::SourceDriverId::Openrouter,
                "anthropic/claude-sonnet-4.6[1m]",
            ),
            (
                crate::source_driver::SourceDriverId::OpenAiApi,
                "Vendor/Model:extended",
            ),
        ] {
            for (protocol, path, tail) in [
                (
                    "openai_chat",
                    "/v1/chat/completions",
                    r#""messages":[{"role":"user","content":"exact cache prefix"}]"#,
                ),
                (
                    "openai_responses",
                    "/v1/responses",
                    r#""input":[{"type":"custom_tool_call_output","call_id":"call_keep","output":"exact cache prefix"},{"type":"reasoning","encrypted_content":"opaque state"}],"store":false"#,
                ),
            ] {
                let (base, receiver, server) = capture_server().await;
                let mut channel = channel_for_surface(&base, ApiSurface::OpenAi, "verified");
                channel.set_source_driver(driver);
                channel.v2.default_target.protocol =
                    crate::protocol::kind::ProtocolKind::parse(protocol).unwrap();
                channel.surface_bindings[0].protocols[0].protocol = protocol.into();
                channel.models = vec![wire.into()];
                let public = crate::config::short_model_name(wire).to_ascii_lowercase();
                let body = format!("{{ \"model\": \"{public}\", {tail} }}");
                let mut inbound = request(Method::POST, path, "", Bytes::from(body.clone()));
                // Resolve the tool's public short ID through the real channel
                // mapping, rather than supplying the answer in the test.
                inbound.selected_upstream_model = None;
                let result = execute_channel_request(&Client::new(), &channel, inbound)
                    .await
                    .unwrap();
                let captured = receiver.await.unwrap();
                server.await.unwrap();
                assert_eq!(result.upstream_model, wire);
                let expected = if driver == crate::source_driver::SourceDriverId::Openrouter {
                    crate::config::without_context_hint(wire)
                } else {
                    wire
                };
                assert_eq!(
                    String::from_utf8(captured.body).unwrap(),
                    body.replacen(&public, expected, 1)
                );
            }
        }
    }

    #[tokio::test]
    async fn qwen_catalog_billing_names_do_not_rewrite_upstream_requests_to_short_ids() {
        for (driver, requested) in [
            (
                crate::source_driver::SourceDriverId::GroqApi,
                "qwen/qwen3.8-27b",
            ),
            (
                crate::source_driver::SourceDriverId::Openrouter,
                "qwen/qwen3.8-27b",
            ),
            (
                crate::source_driver::SourceDriverId::Openrouter,
                "qwen3.8-27b",
            ),
        ] {
            let (base, receiver, server) = capture_server().await;
            let mut channel = channel_for_surface(&base, ApiSurface::OpenAi, "verified");
            channel.set_source_driver(driver);
            channel.v2.default_target.protocol = crate::protocol::kind::ProtocolKind::OpenAiChat;
            channel.models = vec!["qwen/qwen3.8-27b".into()];
            let body = format!(
                r#"{{"model":"{requested}","messages":[{{"role":"user","content":"qwen3.8-27b"}}]}}"#
            );
            let mut inbound = request(Method::POST, "/v1/chat/completions", "", Bytes::from(body));
            inbound.selected_upstream_model = Some(requested.into());
            execute_channel_request(&Client::new(), &channel, inbound)
                .await
                .unwrap();
            let captured = receiver.await.unwrap();
            server.await.unwrap();
            let wire: serde_json::Value = serde_json::from_slice(&captured.body).unwrap();
            assert_eq!(wire["model"], "qwen/qwen3.8-27b");
            assert_eq!(wire["messages"][0]["content"], "qwen3.8-27b");
        }
    }

    #[tokio::test]
    async fn absent_native_responses_extensions_do_not_send_generation_requests() {
        let mut channel = channel_for_surface("http://127.0.0.1:1", ApiSurface::OpenAi, "verified");
        channel.v2.default_target.protocol = crate::protocol::kind::ProtocolKind::OpenAiResponses;
        channel.surface_bindings[0].protocols[0].protocol = "openai_responses".into();
        for operation in ["openai.responses_compact", "openai.responses_input_tokens"] {
            channel
                .detection_checks
                .push(crate::model::ChannelDetectionCheck {
                    name: "responses_operation".into(),
                    capability: operation.into(),
                    status: "unsupported".into(),
                    ..Default::default()
                });
        }
        let body = Bytes::from_static(br#"{"model":"selected-target-model","input":"count me"}"#);
        let result = execute_channel_request(
            &Client::new(),
            &channel,
            request(Method::POST, "/v1/responses/input_tokens", "", body.clone()),
        )
        .await
        .unwrap();
        assert_eq!(
            result.response.headers()[TOKEN_COUNT_ESTIMATED_HEADER],
            "true"
        );
        assert!(
            result.response.json::<serde_json::Value>().await.unwrap()["input_tokens"]
                .as_i64()
                .unwrap()
                > 0
        );
        let error = execute_channel_request(
            &Client::new(),
            &channel,
            request(Method::POST, "/v1/responses/compact", "", body),
        )
        .await
        .unwrap_err();
        assert_eq!(
            channel_execution_error_code(&error),
            Some("surface_operation_not_supported")
        );
    }

    #[tokio::test]
    async fn cross_protocol_count_tokens_remains_available_but_reports_approximation() {
        let cases = [
            (
                ApiSurface::OpenAi,
                "/anthropic/v1/messages/count_tokens",
                br#"{"model":"claude-public","messages":[{"role":"user","content":"count me"}]}"#
                    .as_slice(),
                "/input_tokens",
            ),
            (
                ApiSurface::OpenAi,
                "/gemini/v1beta/models/gemini-public:countTokens",
                br#"{"contents":[{"role":"user","parts":[{"text":"count me"}]}]}"#.as_slice(),
                "/totalTokens",
            ),
            (
                ApiSurface::Anthropic,
                "/v1/responses/input_tokens",
                br#"{"model":"gpt-public","input":"count me"}"#.as_slice(),
                "/input_tokens",
            ),
        ];
        for (target_surface, path, body, token_pointer) in cases {
            let (base_url, receiver, server) = capture_server().await;
            let channel = channel_for_surface(&base_url, target_surface, "verified");
            let execution = execute_channel_request(
                &Client::new(),
                &channel,
                request(Method::POST, path, "", Bytes::copy_from_slice(body)),
            )
            .await
            .expect("availability-first compatibility attempt");
            assert_eq!(
                execution
                    .response
                    .headers()
                    .get(TOKEN_COUNT_ESTIMATED_HEADER)
                    .and_then(|value| value.to_str().ok()),
                Some("true")
            );
            let response_body = execution.response.bytes().await.unwrap();
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(50), receiver)
                    .await
                    .is_err(),
                "{path} must not send a paid upstream request"
            );
            server.abort();

            let response: serde_json::Value = serde_json::from_slice(&response_body).unwrap();
            assert!(
                response
                    .pointer(token_pointer)
                    .and_then(serde_json::Value::as_u64)
                    .is_some_and(|value| value > 0)
            );
            let faults = serde_json::to_value(execution.improvement_faults).unwrap();
            assert!(faults.as_array().is_some_and(|faults| {
                faults
                    .iter()
                    .any(|fault| fault["code"] == "token_count_locally_estimated")
            }));
        }
    }

    #[test]
    fn target_url_uses_v2_surface_binding_base() {
        let mut channel =
            channel_from_supplier("channel-1".to_string(), &default_supplier_config());
        channel.surface_bindings =
            crate::channel_surface::normalize_channel_surface_bindings(&channel);
        channel
            .surface_bindings
            .iter_mut()
            .find(|binding| binding.surface == ApiSurface::OpenAi)
            .expect("OpenAI surface binding")
            .base_url = "https://api.example.com/v1".to_string();
        let target = crate::channel_surface::preferred_channel_surface_target(&channel).unwrap();
        let route = resolve_api_route("POST", "/v1/chat/completions", false).unwrap();
        let url = resolve_target_url(
            &channel,
            &target,
            &route,
            &Method::POST,
            "/v1/chat/completions",
            "gpt-test",
        )
        .unwrap();
        assert_eq!(url, "https://api.example.com/v1/chat/completions");
    }

    #[test]
    fn operation_override_expands_encoded_model_placeholder() {
        let mut channel =
            channel_from_supplier("channel-1".to_string(), &default_supplier_config());
        channel.surface_bindings =
            crate::channel_surface::normalize_channel_surface_bindings(&channel);
        channel.surface_bindings[0].base_url = "https://api.example.com/v1".to_string();
        channel.surface_bindings[0].operation_overrides = vec![OperationEndpointOverride {
            operation: "chat_completions".to_string(),
            method: "POST".to_string(),
            url: "https://api.example.com/models/{model}/chat".to_string(),
        }];
        let target = crate::channel_surface::preferred_channel_surface_target(&channel).unwrap();
        let route = resolve_api_route("POST", "/v1/chat/completions", false).unwrap();
        let url = resolve_target_url(
            &channel,
            &target,
            &route,
            &Method::POST,
            "/v1/chat/completions",
            "Model With Space",
        )
        .unwrap();

        assert_eq!(
            url,
            "https://api.example.com/models/Model%20With%20Space/chat"
        );
    }

    #[test]
    fn operation_override_cannot_replace_authority_at_execution_time() {
        let mut channel =
            channel_from_supplier("channel-1".to_string(), &default_supplier_config());
        channel.surface_bindings =
            crate::channel_surface::normalize_channel_surface_bindings(&channel);
        channel.surface_bindings[0].base_url = "https://api.example.com/v1".to_string();
        let target = crate::channel_surface::preferred_channel_surface_target(&channel).unwrap();
        channel.surface_bindings[0].operation_overrides = vec![OperationEndpointOverride {
            operation: "chat_completions".to_string(),
            method: "POST".to_string(),
            url: "https://evil.example/v1/chat/completions?fixed=1".to_string(),
        }];
        let route = resolve_api_route("POST", "/v1/chat/completions", false).unwrap();

        let error = resolve_target_url(
            &channel,
            &target,
            &route,
            &Method::POST,
            "/v1/chat/completions",
            "model",
        )
        .expect_err("authority-replacing override must be rejected during execution");

        assert!(error.to_string().contains("configured authority"));
    }

    #[tokio::test]
    async fn stable_execution_error_codes_cover_surface_conversion_and_authentication() {
        let unsupported_surface =
            channel_for_surface("http://127.0.0.1:9", ApiSurface::Anthropic, "verified");
        let error = execute_channel_request(
            &Client::new(),
            &unsupported_surface,
            request(Method::GET, "/v1/files/file-1", "", Bytes::new()),
        )
        .await
        .expect_err("opaque operation must not cross API surfaces");
        assert_eq!(
            channel_execution_error_code(&error),
            Some("surface_operation_not_supported")
        );

        let conversion = channel_for_surface("http://127.0.0.1:9", ApiSurface::OpenAi, "verified");
        let error = execute_channel_request(
            &Client::new(),
            &conversion,
            request(
                Method::POST,
                "/v1/responses",
                "",
                Bytes::from_static(b"not-json"),
            ),
        )
        .await
        .expect_err("invalid cross-protocol body must fail conversion");
        assert_eq!(
            channel_execution_error_code(&error),
            Some("conversion_failed")
        );

        let mut authentication =
            channel_for_surface("http://127.0.0.1:9", ApiSurface::OpenAi, "verified");
        authentication.surface_bindings[0].auth_scheme = "bearer".to_string();
        authentication.upstream_api_key = "invalid\ncredential".to_string();
        let error = execute_channel_request(
            &Client::new(),
            &authentication,
            request(
                Method::POST,
                "/v1/chat/completions",
                "",
                Bytes::from_static(br#"{"model":"test","messages":[]}"#),
            ),
        )
        .await
        .expect_err("invalid credential header must fail authentication setup");
        assert_eq!(
            channel_execution_error_code(&error),
            Some("authentication_failed")
        );
    }

    #[tokio::test]
    async fn stable_execution_error_codes_classify_upstream_http_rejections() {
        use warp::Filter;

        for (status, expected, attempts) in [
            (401, "authentication_failed", 1),
            (429, "upstream_rejected", 2),
        ] {
            let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen = calls.clone();
            let route = warp::post()
                .and(warp::body::bytes())
                .map(move |body: Bytes| {
                    let mut requests = seen.lock().unwrap();
                    requests.push(body);
                    warp::reply::with_status(
                        warp::reply::json(&serde_json::json!({"attempt": requests.len()})),
                        http::StatusCode::from_u16(status).unwrap(),
                    )
                });
            let (address, server) = crate::bind_ephemeral!(route, ([127, 0, 0, 1], 0));
            let task = tokio::spawn(server);
            let channel =
                channel_for_surface(&format!("http://{address}"), ApiSurface::OpenAi, "verified");
            let execution = execute_channel_request(
                &Client::new(),
                &channel,
                request(
                    Method::POST,
                    "/v1/chat/completions",
                    "",
                    Bytes::from_static(br#"{"model":"test","messages":[]}"#),
                ),
            )
            .await
            .expect("HTTP rejection remains a relayable response");
            assert_eq!(
                execution.error_code().map(|code| code.as_str()),
                Some(expected)
            );
            assert_eq!(execution.response.status().as_u16(), status);
            assert_eq!(
                execution
                    .response
                    .json::<serde_json::Value>()
                    .await
                    .unwrap()["attempt"],
                attempts
            );
            let requests = calls.lock().unwrap();
            assert_eq!(requests.len(), attempts);
            assert!(requests.iter().all(|request| request == &requests[0]));
            task.abort();
        }
    }

    #[tokio::test]
    async fn post_response_timeout_is_ambiguous_and_keeps_timeout_diagnostics() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("timeout listener");
        let address = listener.local_addr().expect("timeout address");
        let (received_tx, received_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("timeout accept");
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(stream.read_u8().await.expect("request header"));
                assert!(head.len() < 16_384);
            }
            let head = String::from_utf8(head).unwrap();
            let length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .expect("request length");
            assert!(length > 0 && length < 16_384);
            let mut body = vec![0; length];
            stream
                .read_exact(&mut body)
                .await
                .expect("complete request body");
            received_tx.send(()).unwrap();
            // The complete POST arrived, but its response never does.
            std::future::pending::<()>().await;
            drop(stream);
        });
        let channel =
            channel_for_surface(&format!("http://{address}"), ApiSurface::OpenAi, "verified");
        let client = Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(1))
            .build()
            .expect("timeout client");
        let error = execute_channel_request(
            &client,
            &channel,
            request(
                Method::POST,
                "/v1/chat/completions",
                "",
                Bytes::from_static(br#"{"model":"test","messages":[]}"#),
            ),
        )
        .await
        .expect_err("stalled upstream must time out");
        server.abort();
        received_rx
            .await
            .expect("upstream received the complete POST");

        assert_eq!(
            channel_execution_error_code(&error),
            Some("ambiguous_transport")
        );
        let evidence = crate::supplier::execution_evidence_for_error(&error);
        assert_eq!(evidence.recommendation.retry, "none");
        assert_eq!(evidence.diagnostics.unwrap().error_class, "request_timeout");
    }
}
