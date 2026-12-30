const RESPONSES_WEBSOCKET_FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(30);
const RESPONSES_WEBSOCKET_MAX_MESSAGE_BYTES: usize = MODEL_MESSAGE_MAX_BYTES;
const RESPONSES_WEBSOCKET_BETA: &str = "responses_websockets=2026-02-06";
const DUPLEX_WEBSOCKET_FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(30);
const DUPLEX_WEBSOCKET_MAX_MESSAGE_BYTES: usize = MODEL_MESSAGE_MAX_BYTES;
const WEBSOCKET_UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const WEBSOCKET_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Default)]
struct UpstreamWebsocketCounts {
    total: usize,
    active_total: usize,
    by_route: HashMap<String, usize>,
    active_by_route: HashMap<String, usize>,
}

fn upstream_websocket_counts() -> &'static std::sync::Mutex<UpstreamWebsocketCounts> {
    static COUNTS: std::sync::OnceLock<std::sync::Mutex<UpstreamWebsocketCounts>> =
        std::sync::OnceLock::new();
    COUNTS.get_or_init(|| std::sync::Mutex::new(UpstreamWebsocketCounts::default()))
}

fn websocket_request_source(headers: &warp::http::HeaderMap) -> String {
    for name in ["originator", "user-agent"] {
        let Some(value) = headers.get(name).and_then(|value| value.to_str().ok()) else {
            continue;
        };
        let candidate = if name == "user-agent" {
            value
                .trim()
                .split(|character: char| character.is_ascii_whitespace() || character == '(')
                .next()
                .unwrap_or_default()
        } else {
            value.trim()
        };
        if !candidate.is_empty()
            && candidate.len() <= 120
            && candidate.chars().all(|character| {
                character.is_ascii_alphanumeric()
                    || character.is_ascii_whitespace()
                    || "._:/-".contains(character)
            })
        {
            return candidate
                .split_whitespace()
                .collect::<Vec<_>>()
                .join("_");
        }
    }
    "unknown".to_string()
}

struct UpstreamWebsocketLease {
    id: String,
    route_key: String,
    operation: String,
    channel_id: String,
    request_source: String,
    opened_at: std::time::Instant,
    turns: u64,
    active_turns: usize,
    close_reason: &'static str,
    closed_age_ms: Option<u64>,
}

impl UpstreamWebsocketLease {
    fn open(
        operation: impl Into<String>,
        channel_id: impl Into<String>,
        request_source: impl Into<String>,
    ) -> Self {
        let operation = operation.into();
        let channel_id = channel_id.into();
        let request_source = request_source.into();
        let route_key = format!("{operation}:{channel_id}");
        let (route_open, total_open) = {
            let mut counts = upstream_websocket_counts()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            counts.total = counts.total.saturating_add(1);
            let route_open = {
                let value = counts.by_route.entry(route_key.clone()).or_default();
                *value = value.saturating_add(1);
                *value
            };
            (route_open, counts.total)
        };
        let lease = Self {
            id: format!("uws-{:032x}", rand::random::<u128>()),
            route_key,
            operation,
            channel_id,
            request_source,
            opened_at: std::time::Instant::now(),
            turns: 0,
            active_turns: 0,
            close_reason: "scope_ended",
            closed_age_ms: None,
        };
        log::debug!(
            "[const-api][upstream-ws] opened connection_id={} operation={} channel_id={} request_source={} route_open={} total_open={}",
            lease.id,
            lease.operation,
            lease.channel_id,
            lease.request_source,
            route_open,
            total_open,
        );
        lease
    }

    fn mark_turn(&mut self) {
        if self.closed_age_ms.is_some() {
            return;
        }
        self.turns = self.turns.saturating_add(1);
        self.active_turns = self.active_turns.saturating_add(1);
        let mut counts = upstream_websocket_counts()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        counts.active_total = counts.active_total.saturating_add(1);
        let value = counts
            .active_by_route
            .entry(self.route_key.clone())
            .or_default();
        *value = value.saturating_add(1);
    }

    fn finish_turn(&mut self) {
        if self.active_turns == 0 {
            return;
        }
        self.active_turns = self.active_turns.saturating_sub(1);
        let mut counts = upstream_websocket_counts()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        counts.active_total = counts.active_total.saturating_sub(1);
        let mut remove = false;
        if let Some(value) = counts.active_by_route.get_mut(&self.route_key) {
            *value = value.saturating_sub(1);
            remove = *value == 0;
        }
        if remove {
            counts.active_by_route.remove(&self.route_key);
        }
    }

    fn set_close_reason(&mut self, reason: &'static str) {
        if self.closed_age_ms.is_none() {
            self.close_reason = reason;
        }
    }

    fn attach(&self, payload: &mut serde_json::Map<String, serde_json::Value>) {
        attach_upstream_websocket_count_snapshot(payload, &self.route_key);
        if payload.get("failure_stage").and_then(serde_json::Value::as_str) == Some("upstream_connect") {
            // A failed replacement dial has no new lease. Do not attribute it
            // to the previous connection's normal pool-retirement reason.
            payload.insert("request_source".into(), self.request_source.clone().into());
            return;
        }
        payload.insert("upstream_connection_id".to_string(), self.id.clone().into());
        payload.insert(
            "upstream_connection_age_ms".to_string(),
            serde_json::json!(self.opened_at.elapsed().as_millis().min(u128::from(u64::MAX)) as u64),
        );
        payload.insert(
            "upstream_connection_turns".to_string(),
            serde_json::json!(self.turns),
        );
        if let Some(age_ms) = self.closed_age_ms {
            payload.insert("upstream_connection_closed".to_string(), true.into());
            payload.insert("upstream_connection_closed_age_ms".to_string(), age_ms.into());
            payload.insert("upstream_close_reason".to_string(), self.close_reason.into());
        }
        payload.insert(
            "request_source".to_string(),
            self.request_source.clone().into(),
        );
    }

    fn log_terminal(&self, metadata: &ResponsesWebsocketTerminalMetadata) {
        if (200..300).contains(&metadata.status) {
            return;
        }
        log::warn!(
            "[const-api][upstream-ws] terminal connection_id={} operation={} channel_id={} request_source={} status={} event_type={} error_type={} error_code={} error_param={} provider_request_id={} retry_after_seconds={} turns={} age_ms={}",
            self.id,
            self.operation,
            self.channel_id,
            self.request_source,
            metadata.status,
            metadata.event_type,
            metadata.error_type.as_deref().unwrap_or("-"),
            metadata.error_code.as_deref().unwrap_or("-"),
            metadata.error_param.as_deref().unwrap_or("-"),
            metadata.provider_request_id.as_deref().unwrap_or("-"),
            metadata
                .retry_after_seconds
                .map(|value| value.to_string())
                .as_deref()
                .unwrap_or("-"),
            self.turns,
            self.opened_at.elapsed().as_millis(),
        );
    }
}

impl UpstreamWebsocketLease {
    fn close(&mut self) {
        if self.closed_age_ms.is_some() {
            return;
        }
        self.closed_age_ms = Some(duration_millis_u64(self.opened_at.elapsed()));
        while self.active_turns > 0 {
            self.finish_turn();
        }
        let (route_open, total_open) = {
            let mut counts = upstream_websocket_counts()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            counts.total = counts.total.saturating_sub(1);
            let mut remove = false;
            let route_open = if let Some(value) = counts.by_route.get_mut(&self.route_key) {
                *value = value.saturating_sub(1);
                remove = *value == 0;
                *value
            } else {
                0
            };
            if remove {
                counts.by_route.remove(&self.route_key);
            }
            (route_open, counts.total)
        };
        log::info!(
            "[const-api][upstream-ws] closed connection_id={} operation={} channel_id={} request_source={} reason={} turns={} age_ms={} route_open={} total_open={}",
            self.id,
            self.operation,
            self.channel_id,
            self.request_source,
            self.close_reason,
            self.turns,
            self.opened_at.elapsed().as_millis(),
            route_open,
            total_open,
        );
    }
}

impl Drop for UpstreamWebsocketLease {
    fn drop(&mut self) {
        self.close();
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ResponsesWebsocketTerminalMetadata {
    status: u16,
    event_type: String,
    error_type: Option<String>,
    error_code: Option<String>,
    error_param: Option<String>,
    provider_request_id: Option<String>,
    retry_after_seconds: Option<u64>,
}

fn bounded_websocket_diagnostic_value(value: Option<&serde_json::Value>) -> Option<String> {
    value
        .and_then(serde_json::Value::as_str)
        .and_then(bounded_websocket_diagnostic_string)
}

fn bounded_websocket_diagnostic_string(value: &str) -> Option<String> {
    let value = value.trim();
    if !value.is_empty()
        && value.len() <= 256
        && value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "._:-/".contains(character))
    {
        Some(value.to_string())
    } else {
        None
    }
}

fn websocket_json_header_value<'a>(
    event: &'a serde_json::Value,
    names: &[&str],
) -> Option<&'a serde_json::Value> {
    let headers = event.get("headers")?.as_object()?;
    headers.iter().find_map(|(name, value)| {
        names
            .iter()
            .any(|candidate| name.eq_ignore_ascii_case(candidate))
            .then_some(value)
    })
}

fn websocket_retry_after_seconds(value: Option<&serde_json::Value>) -> Option<u64> {
    let value = value?;
    value
        .as_u64()
        .or_else(|| {
            value
                .as_f64()
                .filter(|value| value.is_finite() && *value > 0.0)
                .map(|value| value.ceil() as u64)
        })
        .or_else(|| {
            value
                .as_str()
                .and_then(|value| value.trim().parse::<f64>().ok())
                .filter(|value| value.is_finite() && *value > 0.0)
                .map(|value| value.ceil() as u64)
        })
}

fn responses_websocket_connect_error_metadata(
    error: &anyhow::Error,
) -> ResponsesWebsocketTerminalMetadata {
    let mut metadata = ResponsesWebsocketTerminalMetadata {
        status: responses_websocket_error_status(error).unwrap_or(502),
        event_type: "websocket.handshake_error".to_string(),
        error_type: None,
        error_code: None,
        error_param: None,
        provider_request_id: None,
        retry_after_seconds: None,
    };
    for source in error.chain() {
        let Some(tokio_tungstenite::tungstenite::Error::Http(response)) = source
            .downcast_ref::<tokio_tungstenite::tungstenite::Error>()
        else {
            continue;
        };
        if let Some(value) = response
            .body()
            .as_ref()
            .and_then(|body| serde_json::from_slice::<serde_json::Value>(body).ok())
        {
            let provider_error = value
                .get("error")
                .or_else(|| value.pointer("/body/error"))
                .unwrap_or(&value);
            metadata.error_type = bounded_websocket_diagnostic_value(provider_error.get("type"));
            metadata.error_code = bounded_websocket_diagnostic_value(provider_error.get("code"));
            metadata.error_param = bounded_websocket_diagnostic_value(provider_error.get("param"));
            metadata.provider_request_id = bounded_websocket_diagnostic_value(
                value
                    .get("request_id")
                    .or_else(|| value.pointer("/body/request_id"))
                    .or_else(|| provider_error.get("request_id")),
            );
            metadata.retry_after_seconds = websocket_retry_after_seconds(
                value
                    .get("retry_after_seconds")
                    .or_else(|| value.pointer("/body/retry_after_seconds"))
                    .or_else(|| provider_error.get("retry_after_seconds")),
            );
        }
        if metadata.provider_request_id.is_none() {
            metadata.provider_request_id = ["x-request-id", "request-id", "cf-ray"]
                .into_iter()
                .find_map(|name| {
                    response
                        .headers()
                        .get(name)
                        .and_then(|value| value.to_str().ok())
                        .and_then(bounded_websocket_diagnostic_string)
                });
        }
        if metadata.retry_after_seconds.is_none() {
            metadata.retry_after_seconds = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<f64>().ok())
                .filter(|value| value.is_finite() && *value > 0.0)
                .map(|value| value.ceil() as u64);
        }
        break;
    }
    metadata
}

fn responses_websocket_connect_error_kind(
    metadata: &ResponsesWebsocketTerminalMetadata,
) -> String {
    metadata
        .error_code
        .as_ref()
        .or(metadata.error_type.as_ref())
        .cloned()
        .unwrap_or_else(|| match metadata.status {
            401 => "upstream_websocket_unauthorized".to_string(),
            403 => "upstream_websocket_forbidden".to_string(),
            404 | 405 | 426 => "upstream_websocket_unsupported".to_string(),
            429 => "upstream_websocket_rate_limited".to_string(),
            _ => "upstream_websocket_connect_failed".to_string(),
        })
}

fn attach_upstream_websocket_count_snapshot(
    payload: &mut serde_json::Map<String, serde_json::Value>,
    route_key: &str,
) {
    let (route_open, route_active, total_open, total_active) = {
        let counts = upstream_websocket_counts()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (
            counts.by_route.get(route_key).copied().unwrap_or_default(),
            counts
                .active_by_route
                .get(route_key)
                .copied()
                .unwrap_or_default(),
            counts.total,
            counts.active_total,
        )
    };
    for (key, value) in [
        ("upstream_open_connections", route_open),
        ("upstream_active_turns", route_active),
        ("upstream_process_open_connections", total_open),
        ("upstream_process_active_turns", total_active),
    ] {
        payload.insert(key.to_string(), serde_json::json!(value));
    }
}

fn responses_websocket_terminal_metadata_from_value(
    event: &serde_json::Value,
    receipt_status: Option<u16>,
) -> Option<ResponsesWebsocketTerminalMetadata> {
    let event_type = event.get("type").and_then(serde_json::Value::as_str)?;
    let default_status = match event_type {
        "response.completed" | "response.incomplete" => 200,
        "response.cancelled" => 499,
        "response.failed" | "error" => 502,
        _ => return None,
    };
    let error = event
        .get("error")
        .or_else(|| event.pointer("/body/error"))
        .or_else(|| event.pointer("/response/error"))
        .or_else(|| event.pointer("/response/status_details/error"));
    let error_code = bounded_websocket_diagnostic_value(
        error
            .and_then(|value| value.get("code"))
            .or_else(|| event.get("code")),
    );
    let error_type = bounded_websocket_diagnostic_value(
        error
            .and_then(|value| value.get("type"))
            .or_else(|| event.get("error_type")),
    );
    let error_param = bounded_websocket_diagnostic_value(
        error
            .and_then(|value| value.get("param"))
            .or_else(|| event.get("param")),
    );
    let status = event
        .get("status")
        .or_else(|| event.get("status_code"))
        .or_else(|| event.pointer("/body/status"))
        .or_else(|| event.pointer("/body/status_code"))
        .or_else(|| error.and_then(|value| value.get("status")))
        .or_else(|| error.and_then(|value| value.get("status_code")))
        .and_then(serde_json::Value::as_u64)
        .and_then(|status| u16::try_from(status).ok())
        .or(receipt_status)
        .or_else(|| {
            error_code
                .as_deref()
                .and_then(crate::upstream_failure::responses_terminal_request_status)
        })
        .unwrap_or_else(|| match error_code.as_deref() {
            Some("rate_limit_exceeded" | "slow_down") => 429,
            Some(code) if crate::upstream_failure::responses_spend_limit_code(code) => 429,
            Some("bio_policy" | "misalignment_policy_violation" | "cyber_policy") => 403,
            Some("server_is_overloaded" | "policy_capacity_unavailable" | "websocket_connection_limit_reached") => 503,
            Some("context_length_exceeded" | "output_limit_exceeded" | "invalid_request_error" | "previous_response_not_found" | "content_policy_violation") => 400,
            _ => default_status,
        });
    let provider_request_id = bounded_websocket_diagnostic_value(
        event
            .get("request_id")
            .or_else(|| event.get("requestId"))
            .or_else(|| event.pointer("/body/request_id"))
            .or_else(|| error.and_then(|value| value.get("request_id")))
            .or_else(|| event.pointer("/response/request_id"))
            .or_else(|| {
                websocket_json_header_value(
                    event,
                    &["x-request-id", "request-id", "cf-ray"],
                )
            }),
    );
    let retry_after_seconds = websocket_retry_after_seconds(
        event
            .get("retry_after_seconds")
            .or_else(|| event.pointer("/body/retry_after_seconds"))
            .or_else(|| error.and_then(|value| value.get("retry_after_seconds")))
            .or_else(|| websocket_json_header_value(event, &["retry-after"])),
    );
    Some(ResponsesWebsocketTerminalMetadata {
        status,
        event_type: event_type.to_string(),
        error_type,
        error_code,
        error_param,
        provider_request_id,
        retry_after_seconds,
    })
}

fn responses_websocket_terminal_metadata(
    text: &str,
) -> Option<ResponsesWebsocketTerminalMetadata> {
    let event = serde_json::from_str::<serde_json::Value>(text).ok()?;
    responses_websocket_terminal_metadata_from_value(&event, None)
}

fn responses_websocket_rejected_continuation(
    metadata: &ResponsesWebsocketTerminalMetadata,
    text: &str,
) -> bool {
    if metadata.status != 400 || metadata.event_type != "error" {
        return false;
    }
    if metadata.error_code.as_deref() == Some("previous_response_not_found") {
        return true;
    }
    if metadata.error_type.as_deref() != Some("invalid_request_error")
        || metadata.error_code.is_some()
        || metadata
            .error_param
            .as_deref()
            .is_some_and(|param| param != "previous_response_id")
    {
        return false;
    }

    // The subscription upstream also rejects references with this exact message
    // and no code. Inspect it without retaining raw provider text in diagnostics.
    let Ok(event) = serde_json::from_str::<serde_json::Value>(text) else {
        return false;
    };
    let error = event
        .get("error")
        .or_else(|| event.pointer("/body/error"))
        .or_else(|| event.pointer("/response/error"))
        .or_else(|| event.pointer("/response/status_details/error"));
    matches!(
        error
            .and_then(|value| value.get("message"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim),
        Some("Invalid `previous_response_id`.")
    )
}

/// When local replay is unavailable, let Codex request its own full history.
/// Only normalize an explicit pre-output reference rejection; never convert an
/// ambiguous send failure, a partial response, or an unrelated 400 into a retry.
fn normalize_unreplayable_codex_continuation_rejection(
    text: &str,
    request_body: &str,
    response_started: bool,
) -> Option<String> {
    if response_started {
        return None;
    }
    let metadata = responses_websocket_terminal_metadata(text)?;
    if metadata.error_code.is_some() || !responses_websocket_rejected_continuation(&metadata, text) {
        return None;
    }
    let request: serde_json::Value = serde_json::from_str(request_body).ok()?;
    if request.get("previous_response_id").and_then(serde_json::Value::as_str)
        .is_none_or(|id| id.trim().is_empty())
    {
        return None;
    }
    let mut event: serde_json::Value = serde_json::from_str(text).ok()?;
    for path in ["/error", "/body/error", "/response/error", "/response/status_details/error"] {
        if let Some(error) = event.pointer_mut(path).and_then(serde_json::Value::as_object_mut) {
            error.insert("code".into(), "previous_response_not_found".into());
            return serde_json::to_string(&event).ok();
        }
    }
    None
}

fn attach_responses_websocket_terminal_metadata(
    payload: &mut serde_json::Map<String, serde_json::Value>,
    metadata: &ResponsesWebsocketTerminalMetadata,
    interrupt_forwarded: bool,
) {
    payload.insert(
        "provider_event_type".to_string(),
        serde_json::Value::String(metadata.event_type.clone()),
    );
    if let Some(value) = metadata.error_type.as_ref() {
        payload.insert("error_type".to_string(), value.clone().into());
    }
    if let Some(value) = metadata.error_code.as_ref() {
        payload.insert("error_code".to_string(), value.clone().into());
        if value == "previous_response_not_found" {
            payload
                .entry("failure_stage".to_string())
                .or_insert_with(|| "continuation_reference".into());
        }
    }
    if let Some(value) = metadata.error_param.as_ref() {
        payload.insert("error_param".to_string(), value.clone().into());
    }
    if let Some(value) = metadata.provider_request_id.as_ref() {
        payload.insert("provider_request_id".to_string(), value.clone().into());
    }
    if let Some(value) = metadata.retry_after_seconds {
        payload.insert("retry_after_seconds".to_string(), value.into());
    }
    if !(200..300).contains(&metadata.status) {
        let kind = if metadata.status == 499 && metadata.event_type == "response.cancelled" {
            if interrupt_forwarded { "downstream_cancelled" } else { "upstream_cancelled" }
        } else {
            metadata.error_code.as_deref().or(metadata.error_type.as_deref()).unwrap_or(&metadata.event_type)
        };
        payload.insert("error_kind".into(), kind.into());
        payload
            .entry("failure_scope".to_string())
            .or_insert_with(|| "request".into());
    }
}

fn attach_responses_websocket_failure_observation(
    payload: &mut serde_json::Map<String, serde_json::Value>,
    text: &str,
    model: Option<&str>,
) {
    if let Some(mut failure) = crate::upstream_failure::observe(200, text, &[], model) {
        if failure.retry_after_seconds.is_none() {
            failure.retry_after_seconds = payload.get("retry_after_seconds").and_then(serde_json::Value::as_i64);
            if failure.retry_after_seconds.is_some() { failure.retry_source = "provider_event".into(); }
        }
        failure.attach(payload);
    }
}

fn supplier_responses_websocket_connect_error_payload(
    error: &anyhow::Error,
    channel_id: &str,
    request_source: &str,
) -> serde_json::Map<String, serde_json::Value> {
    let metadata = responses_websocket_connect_error_metadata(error);
    let error_kind = responses_websocket_connect_error_kind(&metadata);
    let mut payload = serde_json::json!({
        "status": metadata.status,
        "turn_terminal": true,
        "failure_scope": if metadata.status == 401 { "channel" } else { "operation" },
        "error_kind": error_kind.clone(),
        "error_code": error_kind.clone(),
        "message": "Responses WebSocket upstream handshake failed",
        "request_source": request_source,
    })
    .as_object()
    .cloned()
    .unwrap_or_default();
    attach_responses_websocket_terminal_metadata(&mut payload, &metadata, false);
    payload.insert(
        "failure_scope".to_string(),
        if metadata.status == 401 {
            "channel".into()
        } else {
            "operation".into()
        },
    );
    payload.insert("error_kind".to_string(), error_kind.clone().into());
    payload.insert("error_code".to_string(), error_kind.into());
    attach_upstream_websocket_count_snapshot(
        &mut payload,
        &format!("openai_responses:{channel_id}"),
    );
    payload
}

async fn bounded_websocket_connect<F, T, E>(
    connect: F,
    timeout: Duration,
) -> Option<std::result::Result<T, E>>
where
    F: std::future::Future<Output = std::result::Result<T, E>>,
{
    tokio::time::timeout(timeout, connect).await.ok()
}

// The registry socket stays inline; only the Codex compression state is boxed.
#[allow(clippy::large_enum_variant)]
enum ResponsesRelayConnection {
    WebSocket(ResponsesUpstreamSocket),
    Platform(crate::supplier::PlatformDuplexSession),
}

enum ResponsesRelaySender {
    WebSocket(
        futures_util::stream::SplitSink<
            ResponsesUpstreamSocket,
            tokio_tungstenite::tungstenite::Message,
        >,
    ),
    Platform(crate::supplier::PlatformDuplexSender),
}

enum ResponsesRelayReceiver {
    WebSocket(futures_util::stream::SplitStream<ResponsesUpstreamSocket>),
    Platform(crate::supplier::PlatformDuplexReceiver),
}

impl ResponsesRelayConnection {
    fn split(self) -> (ResponsesRelaySender, ResponsesRelayReceiver) {
        match self {
            Self::WebSocket(socket) => {
                let (sender, receiver) = socket.split();
                (
                    ResponsesRelaySender::WebSocket(sender),
                    ResponsesRelayReceiver::WebSocket(receiver),
                )
            }
            Self::Platform(session) => {
                let (sender, receiver) = session.split();
                (
                    ResponsesRelaySender::Platform(sender),
                    ResponsesRelayReceiver::Platform(receiver),
                )
            }
        }
    }
}

impl ResponsesRelaySender {
    async fn send_create(
        &mut self,
        text: tokio_tungstenite::tungstenite::Utf8Bytes,
        shared: &ProxyShared,
    ) -> Result<()> {
        match self {
            Self::Platform(sender) => {
                let limit = shared.config_snapshot().max_input_price_usd_per_1m;
                sender.send_response_create(text.to_string(), limit).await
            }
            Self::WebSocket(sender) => sender
                .send(tokio_tungstenite::tungstenite::Message::Text(text))
                .await
                .map_err(Into::into),
        }
    }

    async fn send(&mut self, message: tokio_tungstenite::tungstenite::Message) -> Result<()> {
        match self {
            Self::WebSocket(sender) => sender.send(message).await.map_err(Into::into),
            Self::Platform(sender) => {
                use crate::supplier::PlatformDuplexFrame;
                let frame = match message {
                    tokio_tungstenite::tungstenite::Message::Text(text) => {
                        PlatformDuplexFrame::Text(text.to_string())
                    }
                    tokio_tungstenite::tungstenite::Message::Binary(bytes) => {
                        PlatformDuplexFrame::Binary(bytes.to_vec())
                    }
                    tokio_tungstenite::tungstenite::Message::Close(frame) => {
                        let (code, reason) = frame
                            .map(|frame| (u16::from(frame.code), frame.reason.to_string()))
                            .unwrap_or((1000, String::new()));
                        PlatformDuplexFrame::Close { code, reason }
                    }
                    tokio_tungstenite::tungstenite::Message::Ping(_)
                    | tokio_tungstenite::tungstenite::Message::Pong(_) => return Ok(()),
                    tokio_tungstenite::tungstenite::Message::Frame(_) => {
                        return Err(anyhow!("raw WebSocket frames cannot enter a logical duplex session"));
                    }
                };
                sender.send(frame).await
            }
        }
    }

    async fn close(&mut self) -> Result<()> {
        match self {
            Self::WebSocket(sender) => sender.close().await.map_err(Into::into),
            Self::Platform(sender) => {
                sender
                    .send(crate::supplier::PlatformDuplexFrame::Close {
                        code: 1000,
                        reason: String::new(),
                    })
                    .await
            }
        }
    }

    async fn close_bounded(&mut self) {
        let _ = tokio::time::timeout(WEBSOCKET_CLOSE_TIMEOUT, self.close()).await;
    }
}

async fn close_upstream_websocket_sender(
    sender: &mut futures_util::stream::SplitSink<
        ResponsesUpstreamSocket,
        tokio_tungstenite::tungstenite::Message,
    >,
) {
    let _ = tokio::time::timeout(WEBSOCKET_CLOSE_TIMEOUT, sender.close()).await;
}

async fn close_client_websocket_sender(
    sender: &mut futures_util::stream::SplitSink<warp::ws::WebSocket, warp::ws::Message>,
) {
    let _ = tokio::time::timeout(WEBSOCKET_CLOSE_TIMEOUT, sender.close()).await;
}

async fn report_responses_relay_failure(
    sender: &mut futures_util::stream::SplitSink<warp::ws::WebSocket, warp::ws::Message>,
    code: &str,
    message: &str,
    error: Option<&anyhow::Error>,
) {
    let diagnostics = error
        .and_then(|error| crate::supplier::execution_evidence_for_error(error).diagnostics);
    // Only typed diagnostics and a fingerprint enter logs. The original error
    // can contain a URL, credential, or provider response body.
    log::warn!(
        "[const-api][websocket] relay_failed code={} diagnostics={}",
        code,
        serde_json::to_string(&diagnostics).unwrap_or_default(),
    );
    let detail = error
        .map(|error| format!("{message}: {}", crate::upstream_failure::safe_excerpt(&format!("{error:#}"))))
        .unwrap_or_else(|| message.to_string());
    let _ = tokio::time::timeout(
        WEBSOCKET_CLOSE_TIMEOUT,
        send_responses_websocket_status_error(sender, 502, code, &detail),
    )
    .await;
}

impl ResponsesRelayReceiver {
    async fn next(
        &mut self,
    ) -> Option<Result<tokio_tungstenite::tungstenite::Message>> {
        match self {
            Self::WebSocket(receiver) => receiver.next().await.map(|message| message.map_err(Into::into)),
            Self::Platform(receiver) => receiver.next().await.map(|frame| {
                use crate::supplier::PlatformDuplexFrame;
                match frame? {
                    PlatformDuplexFrame::Text(text) => Ok(
                        tokio_tungstenite::tungstenite::Message::Text(text.into()),
                    ),
                    PlatformDuplexFrame::Binary(bytes) => Ok(
                        tokio_tungstenite::tungstenite::Message::Binary(bytes.into()),
                    ),
                    PlatformDuplexFrame::Close { code, reason } => Ok(
                        tokio_tungstenite::tungstenite::Message::Close(Some(
                            tokio_tungstenite::tungstenite::protocol::CloseFrame {
                                code: code.into(),
                                reason: reason.into(),
                            },
                        )),
                    ),
                }
            }),
        }
    }
}

#[derive(Clone)]
enum ResponsesWebsocketNativeRoute {
    HttpSurface {
        channel: Box<ChannelConfig>,
        target: crate::channel_surface::ChannelSurfaceTarget,
    },
    OpenAiSubscription {
        channel: Box<ChannelConfig>,
    },
}

enum ResponsesWebsocketLocalRoute {
    Native(ResponsesWebsocketNativeRoute),
    HttpBridge(&'static str),
    Compatible,
    Unavailable,
}

enum ResponsesWebsocketRoute {
    Native(ResponsesWebsocketNativeRoute),
    Platform(PlatformModelRouteMode),
    HttpBridge(&'static str),
}

impl ResponsesWebsocketNativeRoute {
    fn channel(&self) -> &ChannelConfig {
        match self {
            Self::HttpSurface { channel, .. } | Self::OpenAiSubscription { channel } => channel,
        }
    }

    fn subscription_config(&self) -> Option<SupplierConfig> {
        match self {
            Self::OpenAiSubscription { channel } => Some(supplier_from_channel(channel)),
            Self::HttpSurface { .. } => None,
        }
    }
}

/// An HTTP-surface Responses turn shares its channel's request admission with
/// HTTP calls. Only an in-flight turn holds a slot, never an idle or pooled
/// socket; subscription turns are admitted by `NativeSubscriptionWebsocketRequest`.
fn http_surface_turn_admission(
    channel: Option<&ChannelConfig>,
    subscription: Option<&SupplierConfig>,
    frame: &str,
    known_model: Option<&str>,
) -> Result<Option<crate::channel_concurrency::Guard>> {
    if let Some(channel) = channel {
        if let Some(model) = requested_model_from_body_or_path(frame, "/v1/responses")
            .or_else(|| known_model.map(str::to_string))
        {
            let model = channel_upstream_model_for_request(channel, Some(&model));
            crate::channel_executor::check_request_context_capacity(
                channel,
                "/v1/responses",
                frame.as_bytes(),
                &model,
            )?;
        }
    }
    let Some(channel) = channel.filter(|_| subscription.is_none()) else {
        return Ok(None);
    };
    if crate::supplier::top_level_json_raw_token(frame.as_bytes(), "generate") == Some("false") {
        return Ok(None);
    }
    crate::channel_executor::enter_channel_capacity(
        channel,
        crate::surface::ApiOperation::ResponsesWebSocket,
    )
    .map(Some)
}

enum SubscriptionWebsocketEnd<'a> {
    Provider { status: u16, interrupt_forwarded: bool },
    DownstreamCancelled,
    Interrupted { stage: &'static str, cause: &'static str },
    Classified(&'a serde_json::Map<String, serde_json::Value>),
}

struct NativeSubscriptionWebsocketRequest {
    config: SupplierConfig,
    request_body: tokio_tungstenite::tungstenite::Utf8Bytes,
    model: String,
    started_at: std::time::Instant,
    raw_sse: String,
    upstream_bytes: usize,
    delivered_bytes: usize,
    output: crate::protocol::stream::DeliveredStreamOutput,
    delivered_output: bool,
    upstream_send_ms: Option<u64>,
    first_sse_event_ms: Option<u64>,
    first_meaningful_event_ms: Option<u64>,
    upstream_usage: Option<SupplierUpstreamUsageAccumulator>,
    terminal_metadata: Option<ResponsesWebsocketTerminalMetadata>,
    safety_guard: Option<crate::channel_concurrency::Guard>,
    billable: bool,
    local_model_observation: Option<LocalModelOutcomeGuard>,
}

impl NativeSubscriptionWebsocketRequest {
    fn start_at(
        config: &SupplierConfig,
        request_body: &str,
        started_at: std::time::Instant,
    ) -> std::result::Result<Self, serde_json::Map<String, serde_json::Value>> {
        let value = serde_json::from_str::<serde_json::Value>(request_body).unwrap_or_default();
        let billable = value.get("generate").and_then(serde_json::Value::as_bool) != Some(false);
        let safety_guard = if billable {
            Some(subscription_safety_enter(config, request_body)?)
        } else {
            None
        };
        let requested_model = value
            .get("model")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let channel = channel_from_supplier("subscription-runtime".to_string(), config);
        let model = channel_upstream_model_for_request(&channel, Some(requested_model));
        Ok(Self {
            config: config.clone(),
            request_body: request_body.into(),
            model,
            started_at,
            raw_sse: String::new(),
            upstream_bytes: 0,
            delivered_bytes: 0,
            output: crate::protocol::stream::DeliveredStreamOutput::new("openai_responses"),
            delivered_output: false,
            upstream_send_ms: None,
            first_sse_event_ms: None,
            first_meaningful_event_ms: None,
            upstream_usage: Some(SupplierUpstreamUsageAccumulator::new("openai_responses")),
            terminal_metadata: None,
            safety_guard,
            billable,
            local_model_observation: None,
        })
    }

    fn mark_sent(&mut self) {
        crate::supplier::availability::note_activity(&channel_from_supplier(self.config.channel_id.clone(), &self.config));
        self.upstream_send_ms = Some(
            self.started_at
                .elapsed()
                .as_millis()
                .min(u128::from(u64::MAX)) as u64,
        );
    }

    fn mark_delivered(&mut self, bytes: usize) {
        self.delivered_bytes += bytes;
        self.delivered_output = self.output.produced;
    }

    fn observe(&mut self, text: &str) -> Option<u16> {
        self.upstream_bytes += text.len();
        let Ok(event) = serde_json::from_str::<serde_json::Value>(text) else {
            return None;
        };
        self.output.observe_responses_frame(&event);
        let elapsed_ms = self
            .started_at
            .elapsed()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        self.first_sse_event_ms.get_or_insert(elapsed_ms);
        if self.first_meaningful_event_ms.is_none()
            && responses_sse_event_is_meaningful(text)
        {
            self.first_meaningful_event_ms = Some(elapsed_ms);
        }
        if self.raw_sse.len().saturating_add(text.len()).saturating_add(32)
            <= crate::protocol::stream::MAX_STREAM_BYTES
        {
            let event_name = event
                .get("type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("message");
            self.raw_sse.push_str("event: ");
            self.raw_sse.push_str(event_name);
            self.raw_sse.push_str("\ndata: ");
            self.raw_sse.push_str(text);
            self.raw_sse.push_str("\n\n");
        }
        if let Some(usage) = self.upstream_usage.as_mut() {
            usage.observe_json(&event);
        }
        let terminal = responses_websocket_terminal_metadata_from_value(&event, None);
        if let Some(terminal) = terminal.as_ref() {
            self.terminal_metadata = Some(terminal.clone());
        }
        terminal.map(|terminal| terminal.status)
    }

    fn finalize(
        mut self,
        end: SubscriptionWebsocketEnd<'_>,
        shared: Option<&ProxyShared>,
        channel: &ChannelConfig,
    ) {
        let (status, failure_scope) = match end {
            SubscriptionWebsocketEnd::Provider { status, .. } => (status, (status == 499).then_some("request")),
            SubscriptionWebsocketEnd::DownstreamCancelled => (499, Some("request")),
            SubscriptionWebsocketEnd::Interrupted { .. } => (502, Some("channel")),
            SubscriptionWebsocketEnd::Classified(failure) => (
                failure.get("status").and_then(serde_json::Value::as_u64).unwrap_or(502) as u16,
                failure.get("failure_scope").and_then(serde_json::Value::as_str),
            ),
        };
        if !self.billable {
            if let Some(shared) = shared {
                if (200..300).contains(&status) {
                    shared.set_local_channel_ready(&channel.id, true);
                } else if failure_scope == Some("channel") {
                    shared.set_local_channel_ready(&channel.id, false);
                }
            }
            return;
        }
        let provider_terminal = matches!(end, SubscriptionWebsocketEnd::Provider { .. });
        let raw = if provider_terminal { self.raw_sse.clone() } else { String::new() };
        let mut payload = http_response_payload(status, "text/event-stream", raw);
        payload.insert("stream".to_string(), serde_json::Value::Bool(true));
        payload.insert(
            "upstream_stream".to_string(),
            serde_json::Value::Bool(true),
        );
        payload.insert(
            "upstream_model".to_string(),
            serde_json::Value::String(self.model.clone()),
        );
        payload.insert(
            "inbound_request_bytes".to_string(),
            serde_json::json!(self.request_body.len()),
        );
        payload.insert(
            "upstream_request_bytes".to_string(),
            serde_json::json!(self.request_body.len()),
        );
        payload.insert(
            "response_wire_bytes".to_string(),
            serde_json::json!(self.upstream_bytes),
        );
        payload.insert(
            "upstream_response_bytes".to_string(),
            serde_json::json!(self.upstream_bytes),
        );
        payload.insert(
            "upstream_send_ms".to_string(),
            serde_json::json!(self.upstream_send_ms),
        );
        payload.insert("upstream_transport".to_string(), serde_json::json!("websocket"));
        payload.insert(
            "upstream_ws_sent_ms".to_string(),
            serde_json::json!(self.upstream_send_ms),
        );
        payload.insert(
            "first_body_chunk_ms".to_string(),
            serde_json::json!(self.first_sse_event_ms),
        );
        payload.insert(
            "first_sse_event_ms".to_string(),
            serde_json::json!(self.first_sse_event_ms),
        );
        payload.insert(
            "first_meaningful_event_ms".to_string(),
            serde_json::json!(self.first_meaningful_event_ms),
        );
        payload.insert(
            "routing_latency_ms".to_string(),
            serde_json::json!(
                self.first_meaningful_event_ms
                    .or(self.first_sse_event_ms)
            ),
        );
        if let Some(scope) = failure_scope {
            payload.insert(
                "failure_scope".to_string(),
                serde_json::Value::String(scope.to_string()),
            );
        }
        payload.insert("response_body_bytes".into(), self.delivered_bytes.into());
        if !(200..300).contains(&status) {
            payload.insert("upstream_response_received".into(), (self.upstream_bytes > 0).into());
            payload.insert("response_started".into(), (self.delivered_bytes > 0).into());
            payload.insert("usable_output_produced".into(), self.delivered_output.into());
        }
        match end {
            SubscriptionWebsocketEnd::Provider { interrupt_forwarded, .. } => {
                if let Some(metadata) = self.terminal_metadata.as_ref() {
                    attach_responses_websocket_terminal_metadata(&mut payload, metadata, interrupt_forwarded);
                }
                if status >= 400 && status != 499 {
                    insert_subscription_route_model_failure_evidence(&mut payload, status, &self.raw_sse, Some(&self.model));
                }
            }
            SubscriptionWebsocketEnd::DownstreamCancelled => {
                payload.insert("error_kind".into(), "downstream_cancelled".into());
            }
            SubscriptionWebsocketEnd::Interrupted { stage, cause } => {
                payload.insert("error_kind".into(), "upstream_websocket_interrupted".into());
                payload.insert("failure_stage".into(), stage.into());
                payload.insert("transport_cause".into(), cause.into());
            }
            SubscriptionWebsocketEnd::Classified(failure) => {
                for field in ["error_kind", "error_code", "failure_stage", "transport_cause", "request_sent"] {
                    if let Some(value) = failure.get(field) {
                        payload.insert(field.into(), value.clone());
                    }
                }
            }
        }
        let (upstream_usage, terminal_failure) = self
            .upstream_usage.take()
            .map(|usage| usage.finish_observed(Some(&self.model)))
            .unwrap_or_default();
        let mut observed_status = status;
        if provider_terminal && status != 499 && let Some(failure) = terminal_failure {
            observed_status = failure.effective_status();
            failure.attach(&mut payload);
        }
        attach_upstream_usage(&mut payload, upstream_usage.as_ref());
        let elapsed = self.started_at.elapsed();
        let ingress = if shared.is_some() { "local_proxy" } else { "supplier_agent" };
        let _ = crate::supplier::http_usage::INGRESS.sync_scope(ingress, || {
            append_subscription_audit(
                &self.config,
                "/v1/responses",
                &self.request_body,
                &payload,
                elapsed,
            )
        });
        self.safety_guard.take();

        let status_code = StatusCode::from_u16(observed_status).unwrap_or(StatusCode::BAD_GATEWAY);
        if status_code.is_success() {
            if let Some(observation) = &self.local_model_observation {
                observation.success();
            }
        }
        let evidence = local_model_failure_evidence_from_payload(&payload);
        if let Some(shared) = shared {
            crate::supplier::local_failure::record_payload(channel, &payload);
            let model_scoped = shared.record_local_model_response(
                &channel.id,
                &self.model,
                status_code,
                &warp::http::HeaderMap::new(),
                evidence.as_ref(),
            );
            let channel_scoped = payload
                .get("failure_scope")
                .and_then(serde_json::Value::as_str)
                == Some("channel");
            if let Some(ready) =
                local_channel_readiness_observation(status_code, model_scoped, channel_scoped)
            {
                shared.set_local_channel_ready(&channel.id, ready);
            }
        }
    }

    fn upstream_usage_snapshot(&self) -> Option<SupplierUpstreamUsage> {
        self.upstream_usage.as_ref().and_then(SupplierUpstreamUsageAccumulator::observed_usage)
    }
}

fn select_responses_websocket_local_route(
    shared: &ProxyShared,
    config: &ClientConfig,
    client_headers: &warp::http::HeaderMap,
    first_body: &[u8],
) -> ResponsesWebsocketLocalRoute {
    if request_skips_local(client_headers) {
        return ResponsesWebsocketLocalRoute::Unavailable;
    }
    let platform_authenticated = platform_responses_websocket_allowed(shared, config, client_headers);
    let priority_band = if !platform_authenticated {
        LocalPriorityBand::All
    } else {
        LocalPriorityBand::BeforePlatform
    };

    let ready_channel_ids = shared.ready_local_channel_ids();
    let Some(http_route) = crate::surface::resolve_api_route("POST", "/v1/responses", false)
    else {
        return ResponsesWebsocketLocalRoute::HttpBridge("unsupported_local_surface");
    };
    if priority_band == LocalPriorityBand::BeforePlatform
        && !config_has_enabled_local_in_band(config, LocalPriorityBand::BeforePlatform)
        && !shared
            .local_resource_owners
            .owns_request_resource(&http_route, "/v1/responses", first_body)
    {
        return ResponsesWebsocketLocalRoute::Unavailable;
    }
    let mut prices = RouteBlockTracker::for_request(
        config, &warp::http::Method::POST, "/v1/responses", first_body,
    );
    let owned = match select_resource_owned_local_channel(
        &shared.local_resource_owners,
        config,
        &http_route,
        "/v1/responses",
        first_body,
        &ready_channel_ids,
    ) {
        Ok(Some(selection)) if !prices.allows_local(selection.channel, &selection.route_model) => {
            return ResponsesWebsocketLocalRoute::HttpBridge("input_price_limit_exceeded");
        }
        Ok(Some(selection)) => Some(selection),
        Ok(None) => None,
        // The normal HTTP router owns the structured affinity error path. Do
        // not silently switch a stateful request to another native channel.
        Err(_) => {
            return ResponsesWebsocketLocalRoute::HttpBridge(
                "local_resource_owner_constraint",
            );
        }
    };
    let resource_owned = owned.is_some();
    let affinity_key =
        local_model_route_affinity_key("/v1/responses", client_headers, first_body).unwrap_or_default();
    let preference_context =
        local_model_route_preference_context(config, platform_authenticated, true);
    let preferred_route = if resource_owned {
        None
    } else {
        shared.preferred_local_model_route(&affinity_key, preference_context, now_unix())
    };
    let excluded = HashSet::new();
    let Ok(model_quota_routes) = shared.local_model_quota_routes.lock() else {
        return ResponsesWebsocketLocalRoute::HttpBridge("local_route_state_unavailable");
    };
    let exact = owned.or_else(|| {
        let mut select = |required_route| select_ready_local_channel_with_model_route_policy_in_band(
            config, &warp::http::Method::POST, "/v1/responses", first_body,
            &ready_channel_ids, &model_quota_routes, now_unix(), ModelMatchMode::ExactOnly,
            priority_band, required_route, &excluded, &excluded, &mut prices,
        );
        preferred_route.as_deref().and_then(|key| select(Some(key)))
            .or_else(|| select(None))
    });

    let Some(selection) = exact else {
        let compatible = select_ready_local_channel_with_model_route_policy_in_band(
            config, &warp::http::Method::POST, "/v1/responses", first_body,
            &ready_channel_ids, &model_quota_routes, now_unix(), ModelMatchMode::CompatibleOnly,
            priority_band, None, &excluded, &excluded, &mut prices,
        );
        // The HTTP router merges local and market price misses, honors resource
        // ownership and checks every exact route before a compatible model.
        return if prices.lowest.is_some() {
            ResponsesWebsocketLocalRoute::HttpBridge("input_price_limit_exceeded")
        } else if compatible.is_some() {
            ResponsesWebsocketLocalRoute::Compatible
        } else {
            ResponsesWebsocketLocalRoute::Unavailable
        };
    };
    drop(model_quota_routes);
    let selection = if !resource_owned && preferred_route.as_deref().is_some_and(|key| {
        key == local_model_route_key(selection.channel, &selection.route_model)
    }) {
        reselect_preferred_local_channel(
            shared, config, selection, &affinity_key, &warp::http::Method::POST,
            "/v1/responses", first_body, &ready_channel_ids, ModelMatchMode::ExactOnly,
            priority_band, &excluded, &excluded, &mut prices,
        )
    } else {
        selection
    };
    match responses_channel_route(selection.channel, None, client_headers) {
        Ok(ResponsesChannelRoute::Native(route)) => ResponsesWebsocketLocalRoute::Native(route),
        Ok(ResponsesChannelRoute::Adapted { local_reason, .. }) => ResponsesWebsocketLocalRoute::HttpBridge(local_reason),
        Err(_) => ResponsesWebsocketLocalRoute::HttpBridge("local_http_route"),
    }
}

fn local_responses_websocket_promotion(
    shared: &ProxyShared,
    client_headers: &warp::http::HeaderMap,
    body: &[u8],
    selected_at: std::time::Instant,
) -> Option<LocalRoutePromotion> {
    let route = crate::surface::resolve_api_route("POST", "/v1/responses", false)?;
    if shared.local_resource_owners.owns_request_resource(&route, "/v1/responses", body) {
        // Continuing an existing resource is not a free choice of stable route.
        return None;
    }
    let config = shared.config_snapshot();
    let platform_authenticated = platform_responses_websocket_allowed(shared, &config, client_headers);
    Some(LocalRoutePromotion {
        affinity_key: local_model_route_affinity_key("/v1/responses", client_headers, body)?,
        context: local_model_route_preference_context(&config, platform_authenticated, true),
        selected_at,
    })
}

fn platform_responses_websocket_allowed(
    shared: &ProxyShared,
    config: &ClientConfig,
    client_headers: &warp::http::HeaderMap,
) -> bool {
    if request_uses_local(client_headers) || !config.platform_supply_enabled {
        return false;
    }
    shared
        .platform_api_key
        .lock()
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
}

fn responses_websocket_has_after_platform_exact_local_route(
    shared: &ProxyShared,
    config: &ClientConfig,
    client_headers: &warp::http::HeaderMap,
    first_body: &[u8],
) -> bool {
    if !config.allow_model_substitution
        || request_skips_local(client_headers)
        || !config_has_enabled_local_in_band(config, LocalPriorityBand::AfterPlatform)
    {
        return false;
    }
    let ready_channel_ids = shared.ready_local_channel_ids();
    let Ok(model_quota_routes) = shared.local_model_quota_routes.lock() else {
        return false;
    };
    let excluded = HashSet::new();
    select_ready_local_channel_with_model_route_policy_in_band(
        config,
        &warp::http::Method::POST,
        "/v1/responses",
        first_body,
        &ready_channel_ids,
        &model_quota_routes,
        now_unix(),
        ModelMatchMode::ExactOnly,
        LocalPriorityBand::AfterPlatform,
        None,
        &excluded,
        &excluded,
        &mut RouteBlockTracker::for_request(
            config, &warp::http::Method::POST, "/v1/responses", first_body,
        ),
    )
    .is_some()
}

fn select_responses_websocket_route(
    shared: &ProxyShared,
    config: &ClientConfig,
    client_headers: &warp::http::HeaderMap,
    first_body: &[u8],
) -> ResponsesWebsocketRoute {
    match select_responses_websocket_local_route(shared, config, client_headers, first_body) {
        ResponsesWebsocketLocalRoute::Native(route) => ResponsesWebsocketRoute::Native(route),
        ResponsesWebsocketLocalRoute::HttpBridge(reason) => {
            ResponsesWebsocketRoute::HttpBridge(reason)
        }
        ResponsesWebsocketLocalRoute::Compatible => {
            if platform_responses_websocket_allowed(shared, config, client_headers) {
                ResponsesWebsocketRoute::Platform(PlatformModelRouteMode::ExactOnly)
            } else {
                ResponsesWebsocketRoute::HttpBridge("local_compatible_route")
            }
        }
        ResponsesWebsocketLocalRoute::Unavailable
            if platform_responses_websocket_allowed(shared, config, client_headers) =>
        {
            let mode = if responses_websocket_has_after_platform_exact_local_route(
                shared,
                config,
                client_headers,
                first_body,
            ) {
                PlatformModelRouteMode::ExactOnly
            } else {
                PlatformModelRouteMode::Configured
            };
            ResponsesWebsocketRoute::Platform(mode)
        }
        ResponsesWebsocketLocalRoute::Unavailable => {
            ResponsesWebsocketRoute::HttpBridge("platform_duplex_unavailable")
        }
    }
}

async fn connect_platform_duplex(
    shared: &ProxyShared,
    client_headers: &warp::http::HeaderMap,
    native: Option<(&str, &str)>,
) -> Result<(crate::supplier::PlatformDuplexSession, Endpoint, String)> {
    connect_platform_duplex_with_call(shared, client_headers, native, None, PlatformModelRouteMode::Configured).await
}

async fn connect_platform_duplex_with_call(
    shared: &ProxyShared,
    client_headers: &warp::http::HeaderMap,
    native: Option<(&str, &str)>,
    call_body: Option<&[u8]>,
    model_route_mode: PlatformModelRouteMode,
) -> Result<(crate::supplier::PlatformDuplexSession, Endpoint, String)> {
    let config = shared.config_snapshot();
    let endpoints: Vec<_> = config
        .endpoints
        .iter()
        .filter(|endpoint| endpoint.enabled && !endpoint.base_url.trim().is_empty())
        .cloned()
        .collect();
    if endpoints.is_empty() {
        return Err(anyhow!("no enabled platform endpoint"));
    }
    let platform_api_key = shared
        .platform_api_key
        .lock()
        .map(|value| value.trim().to_string())
        .unwrap_or_default();
    if platform_api_key.is_empty() {
        return Err(anyhow!("platform credential is unavailable"));
    }
    let start = *shared.active_index.lock().await % endpoints.len();
    let mut last_error = None;
    for offset in 0..endpoints.len() {
        let index = (start + offset) % endpoints.len();
        let endpoint = &endpoints[index];
        let headers = match platform_request_headers(
            client_headers,
            &config,
            &platform_api_key,
            model_route_mode,
            MODEL_REQUEST_MAX_UPSTREAM_ATTEMPTS,
        ) {
            Ok(headers) => headers,
            Err(error) => {
                last_error = Some(error);
                continue;
            }
        };
        let opened = if let Some((path, query)) = native {
            crate::supplier::open_platform_native_session(
                &shared.platform_duplex_pool, endpoint, shared.platform_access_token.clone(),
                shared.account_refresh_notify.clone(), headers, path, query, call_body,
            ).await
        } else {
            crate::supplier::open_platform_responses_duplex(
            &shared.platform_duplex_pool,
            endpoint,
            shared.platform_access_token.clone(),
            shared.account_refresh_notify.clone(),
            headers,
        )
            .await
        };
        match opened {
            Ok((session, transport)) => {
                *shared.active_index.lock().await = index;
                return Ok((session, endpoint.clone(), transport));
            }
            Err(error)
                if crate::supplier::platform_duplex_error_is_safe_to_replay(&error) =>
            {
                last_error = Some(error);
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow!("all platform duplex endpoints failed")))
}

fn responses_websocket_allows_http_bridge(text: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|event| {
            (event.get("type").and_then(serde_json::Value::as_str) == Some("error"))
                .then(|| {
                    event
                        .get("safe_to_retry_http_bridge")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false)
                })
        })
        .unwrap_or(false)
}

/// OpenAI subscription HTTP/Responses WS/Live share an explicit aws-lc-rs
/// provider and platform trust augmented by the configured custom CA bundle.
pub(crate) fn responses_websocket_tls_config() -> Result<Arc<rustls::ClientConfig>> {
    crate::openai_transport::tls_config()
}

async fn connect_registry_channel_websocket(
    mut request: http::Request<()>,
    config: tokio_tungstenite::tungstenite::protocol::WebSocketConfig,
) -> Result<ResponsesUpstreamSocket> {
    if request.extensions_mut().remove::<crate::http_client::ChannelProxy>().is_some_and(|policy| policy.0) {
        let (socket, _) = crate::http_client::connect_channel_websocket(request, config).await?;
        Ok(ResponsesUpstreamSocket::ProxiedRegistry(socket))
    } else {
        let (socket, _) = tokio_tungstenite::connect_async_tls_with_config(
            request,
            Some(config),
            false,
            Some(tokio_tungstenite::Connector::Rustls(crate::http_client::websocket_tls_config())),
        ).await?;
        Ok(socket.into())
    }
}

pub(crate) async fn connect_responses_websocket_request(
    request: tokio_tungstenite::tungstenite::http::Request<()>,
) -> Result<ResponsesUpstreamSocket> {
    let websocket_config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(RESPONSES_WEBSOCKET_MAX_MESSAGE_BYTES))
        .max_frame_size(Some(RESPONSES_WEBSOCKET_MAX_MESSAGE_BYTES));
    let result = bounded_websocket_connect(
        connect_registry_channel_websocket(request, websocket_config),
        WEBSOCKET_UPSTREAM_CONNECT_TIMEOUT,
    )
    .await;
    finish_responses_websocket_connect(result.map(|result| {
        result
    }))
}

pub(crate) async fn connect_codex_responses_websocket_request(
    request: tokio_tungstenite::tungstenite::http::Request<()>,
) -> Result<ResponsesUpstreamSocket> {
    responses_ws_transport::CodexSubscriptionWebSocketConnector::new(
        responses_websocket_tls_config()?,
    )
    .connect(request, RESPONSES_WEBSOCKET_MAX_MESSAGE_BYTES, true, true)
    .await
}

async fn connect_codex_live_websocket_request(
    request: tokio_tungstenite::tungstenite::http::Request<()>,
) -> Result<ResponsesUpstreamSocket> {
    responses_ws_transport::CodexSubscriptionWebSocketConnector::new(
        responses_websocket_tls_config()?,
    )
    .connect(request, DUPLEX_WEBSOCKET_MAX_MESSAGE_BYTES, false, false)
    .await
}

fn finish_responses_websocket_connect(
    result: Option<Result<ResponsesUpstreamSocket>>,
) -> Result<ResponsesUpstreamSocket> {
    match result {
        Some(Ok(socket)) => Ok(socket),
        Some(Err(error)) => {
            use tokio_tungstenite::tungstenite::Error;
            match error.downcast_ref::<Error>() {
                Some(cause @ (Error::Io(_) | Error::Tls(_))) => {
                    let cause = responses_ws_io_cause(cause);
                    Err(error.context(ResponsesWsConnectFailure { cause, timeout_ms: 0 }))
                }
                // HTTP/protocol errors must retain their original classification.
                _ => Err(error),
            }
        }
        None => Err(anyhow!(ResponsesWsConnectFailure {
            cause: "connect_timeout",
            timeout_ms: duration_millis_u64(WEBSOCKET_UPSTREAM_CONNECT_TIMEOUT),
        })),
    }
}

async fn connect_responses_websocket_native_route(
    client: &Client,
    route: &ResponsesWebsocketNativeRoute,
    client_headers: &warp::http::HeaderMap,
) -> Result<ResponsesUpstreamSocket> {
    let dial = || connect_responses_websocket_native_once(client, route, client_headers);
    let result = dial().await;
    if let Err(error) = &result
        && let Some(tokio_tungstenite::tungstenite::Error::Http(rejection)) =
            error.downcast_ref::<tokio_tungstenite::tungstenite::Error>()
        && let Some(wait) = crate::upstream_transport::capacity_retry::handshake_delay(rejection)
    {
        // The upgrade was refused. No response.create has been sent. Rebuild
        // the handshake so that the WebSocket key is fresh.
        tokio::time::sleep(wait).await;
        return dial().await;
    }
    result
}

async fn connect_responses_websocket_native_once(
    client: &Client,
    route: &ResponsesWebsocketNativeRoute,
    client_headers: &warp::http::HeaderMap,
) -> Result<ResponsesUpstreamSocket> {
    let mut result = match route {
        ResponsesWebsocketNativeRoute::HttpSurface { channel, target } => {
            let request = responses_websocket_upstream_request(channel, target, client_headers)?;
            connect_responses_websocket_request(request).await
        }
        ResponsesWebsocketNativeRoute::OpenAiSubscription { channel } => {
            let (token, credential, _) =
                ensure_openai_subscription_access_token(client, channel).await?;
            let request = openai_subscription_websocket_request_for_channel(
                &codex_responses_url(),
                &token,
                &credential,
                client_headers,
                channel,
            )?;
            match connect_codex_responses_websocket_request(request).await {
                Ok(socket) => Ok(socket),
                Err(error) if responses_websocket_error_status(&error) == Some(401) => {
                    let (token, credential, _) =
                        ensure_openai_subscription_access_token_with_options(
                            client,
                            channel,
                            Some(&token),
                            OPENAI_OAUTH_TOKEN_URL,
                        )
                        .await?;
                    let request = openai_subscription_websocket_request_for_channel(
                        &codex_responses_url(),
                        &token,
                        &credential,
                        client_headers,
                        channel,
                    )?;
                    connect_codex_responses_websocket_request(request).await
                }
                Err(error) => Err(error),
            }
        }
    };
    if let (ResponsesWebsocketNativeRoute::OpenAiSubscription { channel }, Ok(socket)) = (route, &mut result) {
        if let Some(headers) = socket.take_handshake_headers() {
            crate::detection::observe_openai_subscription_response_headers(channel, &headers);
        }
    }
    result
}

async fn connect_openai_subscription_live(
    client: &Client,
    channel: &ChannelConfig,
    call_id: Option<&str>,
    raw_query: &str,
    client_headers: &warp::http::HeaderMap,
) -> Result<ResponsesUpstreamSocket> {
    let (token, credential, _) = ensure_openai_subscription_access_token(client, channel).await?;
    let request = openai_subscription_live_websocket_request(
        call_id,
        raw_query,
        &token,
        &credential,
        client_headers, crate::openai_transport::TransportOptions::for_channel(channel),
    )?;
    // Official Realtime/Live uses the default, uncompressed WS configuration.
    let mut result = match connect_codex_live_websocket_request(request).await {
        Ok(socket) => Ok(socket),
        Err(error) if responses_websocket_error_status(&error) == Some(401) => {
            let (token, credential, _) = ensure_openai_subscription_access_token_with_options(
                client,
                channel,
                Some(&token),
                OPENAI_OAUTH_TOKEN_URL,
            )
            .await?;
            let request = openai_subscription_live_websocket_request(
                call_id,
                raw_query,
                &token,
                &credential,
                client_headers, crate::openai_transport::TransportOptions::for_channel(channel),
            )?;
            connect_codex_live_websocket_request(request).await
        }
        Err(error) => Err(error),
    };
    if let Ok(socket) = &mut result {
        if let Some(headers) = socket.take_handshake_headers() {
            crate::detection::observe_openai_subscription_response_headers(channel, &headers);
        }
    }
    result
}

fn responses_websocket_error_status(error: &anyhow::Error) -> Option<u16> {
    error.chain().find_map(|source| {
        source
            .downcast_ref::<tokio_tungstenite::tungstenite::Error>()
            .and_then(|error| match error {
                tokio_tungstenite::tungstenite::Error::Http(response) => {
                    Some(response.status().as_u16())
                }
                _ => None,
            })
    })
}

fn responses_websocket_terminal_status(text: &str) -> Option<u16> {
    responses_websocket_terminal_metadata(text).map(|metadata| metadata.status)
}

// Hold the exact provider frame only until the first non-metadata event.
// Keep the rejected terminal across select! cancellation so that a client
// interrupt, disconnect or stopped channel can preempt the retry timer.
#[derive(Default)]
struct ResponsesCapacityRetry {
    request: Option<tokio_tungstenite::tungstenite::Utf8Bytes>,
    pending: Option<(tokio::time::Instant, tokio_tungstenite::tungstenite::Message)>,
}

impl ResponsesCapacityRetry {
    fn arm(&mut self, body: tokio_tungstenite::tungstenite::Utf8Bytes, generate: bool) {
        self.request = generate.then_some(body);
    }

    fn interrupt(&mut self) -> bool {
        self.request = None;
        self.pending.is_some()
    }

    async fn next(
        &mut self,
        upstream: impl Future<Output = Option<Result<tokio_tungstenite::tungstenite::Message>>>,
    ) -> (
        Option<Result<tokio_tungstenite::tungstenite::Message>>,
        Option<tokio_tungstenite::tungstenite::Utf8Bytes>,
    ) {
        use tokio_tungstenite::tungstenite::Message;

        if self.pending.is_none() {
            let incoming = upstream.await;
            if self.request.is_none() {
                return (incoming, None);
            }
            match incoming {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => return (incoming, None),
                Some(Ok(Message::Text(ref text))) if text.len() <= crate::upstream_failure::MAX_OBSERVATION_BYTES
                    && is_responses_metadata_frame(text) => {
                    return (incoming, None);
                }
                Some(Ok(Message::Text(text))) => {
                    if let Some(wait) = crate::upstream_transport::capacity_retry::event_delay(&text) {
                        self.pending = Some((tokio::time::Instant::now() + wait, Message::Text(text)));
                    } else {
                        self.request = None;
                        return (Some(Ok(Message::Text(text))), None);
                    }
                }
                _ => {
                    self.request = None;
                    return (incoming, None);
                }
            }
        }
        if self.request.is_some() {
            tokio::time::sleep_until(self.pending.as_ref().unwrap().0).await;
        }
        (Some(Ok(self.pending.take().unwrap().1)), self.request.take())
    }
}

fn is_responses_metadata_frame(text: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(text).ok().is_some_and(|event| {
        matches!(event.get("type").and_then(serde_json::Value::as_str),
            Some("response.metadata" | "codex.response.metadata" | "codex.rate_limits"))
    })
}

fn channel_has_native_responses_websocket(channel: &ChannelConfig) -> bool {
    channel.source_driver() != crate::source_driver::SourceDriverId::CopilotSubscription
        && crate::detection::responses_features::operation_support(
            &channel.detection_checks, "openai.responses_websocket",
        ) == Some(true)
}

const SUPPLIER_DUPLEX_TURN_ID_FIELD: &str = "_const_duplex_turn_id";
const SUPPLIER_DUPLEX_TURN_SEQUENCE_FIELD: &str = "_const_duplex_turn_seq";

fn attach_supplier_duplex_turn(
    payload: &mut serde_json::Map<String, serde_json::Value>,
    turn_id: Option<&str>,
    sequence: &mut u64,
) {
    let Some(turn_id) = turn_id.map(str::trim).filter(|value| !value.is_empty()) else {
        return;
    };
    *sequence = sequence.saturating_add(1);
    payload.insert(
        SUPPLIER_DUPLEX_TURN_ID_FIELD.to_string(),
        serde_json::Value::String(turn_id.to_string()),
    );
    payload.insert(
        SUPPLIER_DUPLEX_TURN_SEQUENCE_FIELD.to_string(),
        serde_json::Value::from(*sequence),
    );
}

fn supplier_duplex_terminal_error_payload(
    message: &str,
    status: u16,
) -> serde_json::Map<String, serde_json::Value> {
    let (code, scope, wire_type, error_type) = if status == 499 {
        ("downstream_cancelled", "request", "downstream_cancelled", "downstream_cancelled")
    } else {
        ("upstream_websocket_interrupted", "channel", "upstream_error", "transport_error")
    };
    let data = serde_json::json!({
        "type": "error",
        "status": status,
        "error": {
            "type": wire_type,
            "code": code,
            "message": message,
        }
    })
    .to_string();
    serde_json::json!({
        "frame_type": "text",
        "data": data,
        "turn_terminal": true,
        "status": status,
        "failure_scope": scope,
        "error_kind": code,
        "error_type": error_type,
        "error_code": code,
        "message": message,
    })
    .as_object()
    .cloned()
    .unwrap_or_default()
}

fn supplier_responses_send_error_payload(
    error: &anyhow::Error,
) -> serde_json::Map<String, serde_json::Value> {
    if let Some(payload) = responses_websocket_connect_error_payload(error) {
        return payload;
    }
    if responses_ws_pool_error_requires_full_replay(error) {
        // Codex recognizes this code and retries with the complete input. The
        // frame has not been handed to the upstream writer; a missing local
        // replay is not evidence that the subscription channel is unhealthy.
        let message = "Previous response is no longer available and its replay context is missing. Retry with complete input without previous_response_id.";
        let data = serde_json::json!({
            "type": "error", "status": 400,
            "error": {"type": "invalid_request_error", "code": "previous_response_not_found", "param": "previous_response_id", "message": message}
        }).to_string();
        return serde_json::json!({
            "frame_type": "text", "data": data, "turn_terminal": true, "status": 400,
            "failure_scope": "request", "error_kind": "request_error",
            "error_type": "invalid_request_error", "error_code": "previous_response_not_found",
            "failure_stage": "continuation_replay", "request_sent": false,
            "message": message
        }).as_object().cloned().unwrap_or_default();
    }
    let mut payload = supplier_duplex_terminal_error_payload(
        "Responses WebSocket upstream send failed",
        502,
    );
    attach_responses_transport_failure(&mut payload, "upstream_send", "write_error");
    payload
}

enum SupplierResponsesUpstreamSender {
    Dedicated {
        sender: futures_util::stream::SplitSink<
            ResponsesUpstreamSocket,
            tokio_tungstenite::tungstenite::Message,
        >,
        diagnostics: UpstreamWebsocketLease,
    },
    Pooled(ResponsesWsPoolSession),
}

enum SupplierResponsesUpstreamReceiver {
    Dedicated(futures_util::stream::SplitStream<ResponsesUpstreamSocket>),
    Pooled(Option<ResponsesWsPoolTurn>),
}

impl SupplierResponsesUpstreamSender {
    // Interrupt the current turn on its existing socket/lane. Never acquire a
    // new connection or replay a control frame after a transport failure.
    async fn interrupt(
        &mut self,
        receiver: &mut SupplierResponsesUpstreamReceiver,
        text: &str,
    ) -> Result<()> {
        match (self, receiver) {
            (Self::Dedicated { sender, .. }, SupplierResponsesUpstreamReceiver::Dedicated(_)) => {
                sender
                    .send(tokio_tungstenite::tungstenite::Message::Text(text.to_owned().into()))
                    .await
                    .map_err(Into::into)
            }
            (Self::Pooled(_), SupplierResponsesUpstreamReceiver::Pooled(Some(turn))) => {
                turn.interrupt(text).await
            }
            _ => Err(anyhow!("Responses WebSocket has no active turn to interrupt")),
        }
    }

    fn attach(&self, payload: &mut serde_json::Map<String, serde_json::Value>) {
        match self {
            Self::Dedicated { diagnostics, .. } => diagnostics.attach(payload),
            Self::Pooled(session) => session.attach(payload),
        }
    }

    fn log_terminal(&self, metadata: &ResponsesWebsocketTerminalMetadata) {
        match self {
            Self::Dedicated { diagnostics, .. } => diagnostics.log_terminal(metadata),
            Self::Pooled(session) => session.log_terminal(metadata),
        }
    }

    fn set_close_reason(&mut self, reason: &'static str) {
        if let Self::Dedicated { diagnostics, .. } = self {
            diagnostics.set_close_reason(reason);
        }
    }

    async fn send_text(
        &mut self,
        receiver: &mut SupplierResponsesUpstreamReceiver,
        text: &str,
    ) -> Result<()> {
        match (self, receiver) {
            (
                Self::Dedicated {
                    sender,
                    diagnostics,
                },
                SupplierResponsesUpstreamReceiver::Dedicated(_),
            ) => {
                diagnostics.mark_turn();
                sender
                    .send(tokio_tungstenite::tungstenite::Message::Text(
                        text.to_string().into(),
                    ))
                    .await
                    .map_err(Into::into)
            }
            (
                Self::Pooled(session),
                SupplierResponsesUpstreamReceiver::Pooled(turn),
            ) => {
                if turn.is_some() {
                    return Err(anyhow!("Responses WebSocket pooled turn already in progress"));
                }
                *turn = Some(session.start_turn(text).await?);
                Ok(())
            }
            _ => Err(anyhow!("Responses WebSocket upstream state is inconsistent")),
        }
    }

    /// Returns a replacement body only when a store-disabled subscription
    /// continuation was safely replayed on a new physical connection. The
    /// recovery branch is reachable solely for an affinity loss detected
    /// before the current frame was handed to the pool writer.
    async fn send_text_with_subscription_replay(
        &mut self,
        receiver: &mut SupplierResponsesUpstreamReceiver,
        subscription_config: Option<&SupplierConfig>,
        text: &str,
    ) -> Result<Option<String>> {
        match self.send_text(receiver, text).await {
            Ok(()) => Ok(None),
            Err(error)
                if subscription_config.is_some()
                    && responses_ws_pool_error_requires_full_replay(&error) =>
            {
                let config = subscription_config.expect("guarded subscription config");
                let Some(replay) = prepare_codex_websocket_subscription_replay(config, text)? else {
                    return Err(error.context(
                        "Responses WebSocket continuation replay context is unavailable",
                    ));
                };
                validate_response_create_frame(&replay)
                    .map_err(|(_, message)| anyhow!(message))?;
                self.send_text(receiver, &replay)
                    .await
                    .context("Responses WebSocket continuation replay send failed")?;
                if let Self::Pooled(session) = self {
                    session.mark_continuation_replay();
                }
                log::info!(
                    "[const-api][upstream-ws] continuation_replayed channel_id={} retry=1 safety=pre_send_only",
                    config.channel_id,
                );
                Ok(Some(replay))
            }
            Err(error) => Err(error),
        }
    }

    // A reference rejected before any response frame is not an ambiguous network
    // failure. Reuse the bounded, validated history and leave normal turns alone.
    // The returned body has no previous_response_id, so it cannot be retried here again.
    async fn replay_rejected_subscription_continuation(
        &mut self,
        receiver: &mut SupplierResponsesUpstreamReceiver,
        config: &SupplierConfig,
        request_body: &str,
        metadata: Option<&ResponsesWebsocketTerminalMetadata>,
        response_text: &str,
        response_started: bool,
    ) -> Result<Option<String>> {
        if response_started
            || !metadata.is_some_and(|event| {
                responses_websocket_rejected_continuation(event, response_text)
            })
        {
            return Ok(None);
        }
        let Some(replay) = prepare_codex_websocket_subscription_replay(config, request_body)? else {
            return Ok(None);
        };
        validate_response_create_frame(&replay).map_err(|(_, message)| anyhow!(message))?;
        self.finish_turn(receiver);
        self.send_text(receiver, &replay)
            .await
            .context("Responses WebSocket rejected continuation replay send failed")?;
        if let Self::Pooled(session) = self {
            session.mark_continuation_replay();
        }
        log::info!(
            "[const-api][upstream-ws] continuation_replayed channel_id={} retry=1 safety=explicit_reference_rejection",
            config.channel_id,
        );
        Ok(Some(replay))
    }

    fn finish_turn(&mut self, receiver: &mut SupplierResponsesUpstreamReceiver) {
        match (self, receiver) {
            (
                Self::Dedicated { diagnostics, .. },
                SupplierResponsesUpstreamReceiver::Dedicated(_),
            ) => diagnostics.finish_turn(),
            (Self::Pooled(_), SupplierResponsesUpstreamReceiver::Pooled(turn)) => {
                if let Some(turn) = turn.take() {
                    turn.finish();
                }
            }
            _ => {}
        }
    }

    async fn send_pong(
        &mut self,
        bytes: tokio_tungstenite::tungstenite::Bytes,
    ) -> Result<()> {
        match self {
            Self::Dedicated { sender, .. } => sender
                .send(tokio_tungstenite::tungstenite::Message::Pong(bytes))
                .await
                .map_err(Into::into),
            // The pooled physical connection actor consumes control frames.
            Self::Pooled(_) => Ok(()),
        }
    }

    async fn close(
        &mut self,
        receiver: &mut SupplierResponsesUpstreamReceiver,
        reason: &'static str,
    ) {
        match (self, receiver) {
            (
                Self::Dedicated { sender, .. },
                SupplierResponsesUpstreamReceiver::Dedicated(_),
            ) => close_upstream_websocket_sender(sender).await,
            (Self::Pooled(_), SupplierResponsesUpstreamReceiver::Pooled(turn)) => {
                if let Some(turn) = turn.take() {
                    turn.cancel(reason);
                }
            }
            _ => {}
        }
    }
}

impl SupplierResponsesUpstreamReceiver {
    async fn next(&mut self) -> Option<Result<tokio_tungstenite::tungstenite::Message>> {
        match self {
            Self::Dedicated(receiver) => receiver.next().await.map(|result| result.map_err(Into::into)),
            Self::Pooled(Some(turn)) => turn.next().await,
            Self::Pooled(None) => std::future::pending().await,
        }
    }
}

async fn open_supplier_responses_upstream(
    client: &Client,
    route: &ResponsesWebsocketNativeRoute,
    channel: &ChannelConfig,
    client_headers: &warp::http::HeaderMap,
    request_source: &str,
    pool: ResponsesWsPool,
) -> Result<(SupplierResponsesUpstreamSender, SupplierResponsesUpstreamReceiver)> {
    let pool_supported = matches!(route, ResponsesWebsocketNativeRoute::OpenAiSubscription { .. })
        || responses_websocket_route_is_official_openai_api(route);
    if pool_supported && channel.subscription.responses_ws_pool_enabled
    {
        let session = pool
            .prepare_session(
                client,
                route,
                channel,
                client_headers,
                request_source,
            )
            .await?;
        return Ok((
            SupplierResponsesUpstreamSender::Pooled(session),
            SupplierResponsesUpstreamReceiver::Pooled(None),
        ));
    }

    let socket = connect_responses_websocket_native_route(client, route, client_headers).await?;
    let diagnostics = UpstreamWebsocketLease::open(
        "openai_responses",
        channel.id.clone(),
        request_source.to_string(),
    );
    let (sender, receiver) = socket.split();
    Ok((
        SupplierResponsesUpstreamSender::Dedicated {
            sender,
            diagnostics,
        },
        SupplierResponsesUpstreamReceiver::Dedicated(receiver),
    ))
}

pub(crate) async fn run_supplier_responses_duplex(
    client: &Client,
    config: &SupplierConfig,
    open: SupplierMessage,
    mut commands: tokio::sync::mpsc::Receiver<SupplierMessage>,
    outbound: &SupplierOutbound,
    responses_ws_pool: ResponsesWsPool,
    mut admission: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let session_kind = open
        .payload
        .get("session_kind")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if session_kind == "native_realtime" {
        return run_supplier_native_duplex(client, config, open, commands, outbound).await;
    }
    if session_kind == "native_realtime_call" {
        return run_supplier_voice_call(client, config, open, commands, outbound).await;
    }
    if session_kind != "openai_responses" {
        return Err(anyhow!("unsupported supplier duplex session kind"));
    }
    let wire = crate::surface_wire::SurfaceEnvelope::from_payload(&open.payload)?;
    if wire.surface != Some(crate::surface::ApiSurface::OpenAi)
        || wire.operation != Some(crate::surface::ApiOperation::ResponsesWebSocket)
    {
        return Err(anyhow!("invalid Responses WebSocket surface envelope"));
    }
    let client_headers = wire.header_map()?;
    let channel_id = if config.channel_id.is_empty() { &config.node_id } else { &config.channel_id };
    let channel = channel_from_supplier(channel_id.clone(), config);
    let route = match responses_channel_route(&channel, wire.selected_target_protocol.as_deref(), &client_headers)? {
        ResponsesChannelRoute::Native(route) => route,
        ResponsesChannelRoute::Adapted { upstream_owns_responses, .. } => {
            return Box::pin(run_adapted_supplier_responses(
                client, config, open, wire, upstream_owns_responses, commands, outbound, admission,
            )).await;
        }
    };
    let subscription_cache_identity = wire.cache_identity.clone()
        .or_else(|| Some(uuid::Uuid::new_v4().to_string()));
    let mut upstream_client_headers = codex_subscription_websocket_headers(
        &route,
        &client_headers,
        wire.selected_upstream_model
            .as_deref()
            .or(wire.requested_model.as_deref()),
        wire.body
            .utf8()
            .ok()
            .and_then(|body| {
                serde_json::from_str::<serde_json::Value>(body)
                    .ok()
                    .and_then(|value| value.get("service_tier").and_then(serde_json::Value::as_str).map(str::to_string))
            })
            .as_deref(),
    );
    if matches!(route, ResponsesWebsocketNativeRoute::OpenAiSubscription { .. }) {
        // Duplex opens before its first response.create frame. Use the same
        // scoped fallback as later frames when no caller handshake ID exists.
        let identity = crate::supplier::prepare_codex_subscription_body(
            &config.channel_id, &config.user_agent_profile, "{}",
            subscription_cache_identity.as_deref(), Some(&client_headers),
        )?;
        crate::supplier::complete_codex_conversation_headers(&mut upstream_client_headers, &identity);
    }
    let safety_identifier = open
        .payload
        .get("_const_safety_identifier")
        .and_then(serde_json::Value::as_str)
        .filter(|_| responses_websocket_route_is_official_openai_api(&route))
        .map(str::to_string);
    let request_source = websocket_request_source(&client_headers);
    let (mut upstream_sender, mut upstream_receiver) = match open_supplier_responses_upstream(
        client,
        &route,
        &channel,
        &upstream_client_headers,
        &request_source,
        responses_ws_pool,
    )
    .await
    {
        Ok(upstream) => upstream,
        Err(error) => {
            let payload = supplier_responses_websocket_connect_error_payload(
                &error,
                &channel.id,
                &request_source,
            );
            log::warn!(
                "[const-api][upstream-ws] handshake_failed operation=openai_responses channel_id={} request_source={} status={} error_kind={} provider_request_id={} upstream_open_connections={} upstream_active_turns={}",
                channel.id,
                request_source,
                payload
                    .get("status")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(502),
                payload
                    .get("error_kind")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("upstream_websocket_connect_failed"),
                payload
                    .get("provider_request_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("-"),
                payload
                    .get("upstream_open_connections")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or_default(),
                payload
                    .get("upstream_active_turns")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or_default(),
            );
            send_supplier_message(
                outbound,
                SupplierMessage {
                    output_credit: None,
                    id: open.id.clone(),
                    kind: "duplex_error".to_string(),
                    payload,
                },
            )
            .await?;
            return Ok(());
        }
    };
    let mut opened_payload = serde_json::json!({
        "session_kind": session_kind,
        "transport": "websocket"
    })
    .as_object()
    .cloned()
    .unwrap_or_default();
    upstream_sender.attach(&mut opened_payload);
    send_supplier_message(
        outbound,
        SupplierMessage {
            output_credit: None,
            id: open.id.clone(),
            kind: "duplex_opened".to_string(),
            payload: opened_payload,
        },
    )
    .await?;

    let subscription_config = route.subscription_config();
    let mut active_request: Option<NativeSubscriptionWebsocketRequest> = None;
    let mut active_continuation: Option<CodexHttpContinuationCollector> = None;
    let continuation_pin = CodexWebsocketContinuationPin::new();
    // The update guard and an HTTP-surface admission slot both last one turn.
    let mut active_update_guard: Option<(
        crate::update_activity::UpdateActivityGuard,
        Option<crate::channel_concurrency::Guard>,
    )> = None;
    let mut active_turn_id: Option<String> = None;
    let mut active_turn_sequence = 0u64;
    let mut active_response_started = false;
    let mut capacity = ResponsesCapacityRetry::default();
    let mut interrupt_forwarded = false;
    let mut turn_active = false;

    loop {
        tokio::select! {
            biased;
            _ = async { let _ = admission.wait_for(|accepting| !*accepting).await; }, if !turn_active => {
                upstream_sender.close(&mut upstream_receiver, "channel_stopped").await;
                upstream_sender.set_close_reason("channel_stopped");
                send_supplier_message(outbound, SupplierMessage {
                    output_credit: None,
                    id: open.id.clone(), kind: "duplex_close".into(),
                    payload: serde_json::json!({"code":1001,"reason":"channel stopped"})
                        .as_object().unwrap().clone(),
                }).await?;
                return Ok(());
            }
            command = commands.recv() => {
                let Some(command) = command else {
                    if let Some(request) = active_request.take() {
                        request.finalize(SubscriptionWebsocketEnd::DownstreamCancelled, None, &channel);
                    }
                    upstream_sender
                        .close(&mut upstream_receiver, "downstream_closed")
                        .await;
                    upstream_sender.set_close_reason("downstream_closed");
                    return Ok(());
                };
                match command.kind.as_str() {
                    "duplex_client_frame" => {
                        if command.payload.get("frame_type").and_then(serde_json::Value::as_str) != Some("text") {
                            return Err(anyhow!("Responses WebSocket currently accepts text frames only"));
                        }
                        let text = command
                            .payload
                            .get("data")
                            .and_then(serde_json::Value::as_str)
                            .ok_or_else(|| anyhow!("supplier duplex text frame is missing data"))?;
                        if turn_active && is_responses_interrupt_frame(text) {
                            interrupt_forwarded = true;
                            if !capacity.interrupt() {
                                upstream_sender.interrupt(&mut upstream_receiver, text).await?;
                            }
                            continue;
                        }
                        if turn_active {
                            return Err(anyhow!("supplier duplex turn already in progress"));
                        }
                        let outbound_text = safety_identifier.as_deref().map_or_else(
                            || text.to_string(),
                            |identifier| String::from_utf8_lossy(
                                &crate::channel_executor::openai_body_with_safety_identifier(
                                    text.as_bytes(),
                                    identifier,
                                ),
                            ).into_owned(),
                        );
                        let outbound_text = crate::openrouter::request_body(Some(route.channel()), &outbound_text).into_owned();
                        let outbound_text = if subscription_config.is_some() {
                            crate::supplier::prepare_codex_subscription_body(
                                &config.channel_id, &config.user_agent_profile, &outbound_text,
                                subscription_cache_identity.as_deref(),
                                Some(&client_headers),
                            )?
                        } else {
                            outbound_text
                        };
                        let generate = validate_response_create_frame(&outbound_text)
                            .map_err(|(_, message)| anyhow!(message))?["generate"] != false;
                        let request_started_at = std::time::Instant::now();
                        active_turn_id = command
                            .payload
                            .get(SUPPLIER_DUPLEX_TURN_ID_FIELD)
                            .and_then(serde_json::Value::as_str)
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                            .map(str::to_string);
                        active_turn_sequence = 0;
                        active_response_started = false;
                        interrupt_forwarded = false;
                        let mut pending = match subscription_config.as_ref() {
                            Some(subscription) => Some(
                                NativeSubscriptionWebsocketRequest::start_at(
                                    subscription,
                                    &outbound_text,
                                    request_started_at,
                                )
                                .map_err(|payload| anyhow!(serde_json::Value::Object(payload).to_string()))?,
                            ),
                            None => None,
                        };
                        let turn_capacity = http_surface_turn_admission(
                            Some(route.channel()),
                            subscription_config.as_ref(),
                            &outbound_text,
                            wire.selected_upstream_model.as_deref().or(wire.requested_model.as_deref()),
                        )?;
                        let Some(next_update_guard) =
                            crate::update_activity::try_begin_supplier_request(&open.id)
                        else {
                            return Err(anyhow!("client update is starting; retry in 2 seconds"));
                        };
                        // Pin/capture the parent before attempting a reconnect,
                        // including when this logical session was just opened.
                        let mut pending_continuation = subscription_config.as_ref().map(|subscription| {
                            CodexHttpContinuationCollector::new_for_pinned_websocket(
                                subscription,
                                &outbound_text,
                                &continuation_pin,
                            )
                        });
                        let replay_body = match upstream_sender
                            .send_text_with_subscription_replay(
                                &mut upstream_receiver,
                                subscription_config.as_ref(),
                                &outbound_text,
                            )
                            .await
                        {
                            Ok(replay_body) => replay_body,
                            Err(error) => {
                                log::warn!(
                                    "[const-api][upstream-ws] request_send_failed channel_id={} error={error:#}",
                                    channel.id,
                                );
                                let mut payload = supplier_responses_send_error_payload(&error);
                                if let Some(request) = pending {
                                    request.finalize(SubscriptionWebsocketEnd::Classified(&payload), None, &channel);
                                }
                                upstream_sender.attach(&mut payload);
                                attach_supplier_duplex_turn(
                                    &mut payload,
                                    active_turn_id.as_deref(),
                                    &mut active_turn_sequence,
                                );
                                send_supplier_message(outbound, SupplierMessage {
                                    output_credit: None,
                                    id: open.id.clone(),
                                    kind: "duplex_server_frame".to_string(),
                                    payload,
                                }).await?;
                                send_supplier_message(outbound, SupplierMessage {
                                    output_credit: None,
                                    id: open.id.clone(),
                                    kind: "duplex_close".to_string(),
                                    payload: serde_json::Map::new(),
                                }).await?;
                                drop(active_update_guard.take());
                                upstream_sender.set_close_reason("upstream_send_failed");
                                return Ok(());
                            }
                        };
                        if let Some(replay) = replay_body.as_deref() {
                            pending_continuation = subscription_config.as_ref().map(|subscription| {
                                CodexHttpContinuationCollector::new_for_pinned_websocket(
                                    subscription,
                                    replay,
                                    &continuation_pin,
                                )
                            });
                        }
                        let actual_outbound_text = tokio_tungstenite::tungstenite::Utf8Bytes::from(
                            replay_body.unwrap_or(outbound_text),
                        );
                        if let Some(request) = pending.as_mut() {
                            request.request_body = actual_outbound_text.clone();
                        }
                        capacity.arm(actual_outbound_text, generate);
                        active_update_guard = Some((next_update_guard, turn_capacity));
                        if let Some(request) = pending.as_mut() {
                            request.mark_sent();
                        }
                        active_continuation = pending_continuation;
                        active_request = pending;
                        turn_active = true;
                    }
                    "duplex_close" => {
                        if let Some(request) = active_request.take() {
                            request.finalize(SubscriptionWebsocketEnd::DownstreamCancelled, None, &channel);
                        }
                        if active_turn_id.is_some() {
                            let mut payload = supplier_duplex_terminal_error_payload(
                                "downstream request canceled",
                                499,
                            );
                            upstream_sender.attach(&mut payload);
                            attach_supplier_duplex_turn(
                                &mut payload,
                                active_turn_id.as_deref(),
                                &mut active_turn_sequence,
                            );
                            send_supplier_message(outbound, SupplierMessage {
                                output_credit: None,
                                id: open.id.clone(),
                                kind: "duplex_server_frame".to_string(),
                                payload,
                            }).await?;
                        }
                        upstream_sender
                            .close(&mut upstream_receiver, "downstream_close")
                            .await;
                        send_supplier_message(outbound, SupplierMessage {
                            output_credit: None,
                            id: open.id.clone(),
                            kind: "duplex_close".to_string(),
                            payload: serde_json::Map::new(),
                        }).await?;
                        upstream_sender.set_close_reason("downstream_close");
                        return Ok(());
                    }
                    _ => return Err(anyhow!("unsupported supplier duplex command")),
                }
            }
            (mut upstream, retry) = capacity.next(upstream_receiver.next()) => {
                let mut retry_write_failed = false;
                if let Some(body) = retry && *admission.borrow() {
                    let sent = match &mut upstream_receiver {
                        SupplierResponsesUpstreamReceiver::Pooled(Some(turn)) => turn.retry_rejected(&body).await,
                        _ => {
                            upstream_sender.finish_turn(&mut upstream_receiver);
                            upstream_sender.send_text(&mut upstream_receiver, &body).await.map(|()| true)
                        }
                    };
                    match sent {
                        Ok(true) => continue,
                        Ok(false) => {} // Retired connection. Forward the provider rejection.
                        Err(error) => {
                            retry_write_failed = true;
                            upstream = Some(Err(error));
                        }
                    }
                }
                let Some(upstream) = upstream else {
                    if active_turn_id.is_some() {
                        let mut payload = supplier_duplex_terminal_error_payload(
                            "Responses WebSocket upstream closed unexpectedly",
                            502,
                        );
                        upstream_sender.set_close_reason("upstream_eof");
                        upstream_sender.attach(&mut payload);
                        payload.entry("upstream_close_reason".to_string()).or_insert("upstream_eof".into());
                        attach_responses_transport_failure(&mut payload, "upstream_read", "read_error");
                        if let Some(request) = active_request.take() {
                            request.finalize(SubscriptionWebsocketEnd::Classified(&payload), None, &channel);
                        }
                        attach_supplier_duplex_turn(
                            &mut payload,
                            active_turn_id.as_deref(),
                            &mut active_turn_sequence,
                        );
                        send_supplier_message(outbound, SupplierMessage {
                            output_credit: None,
                            id: open.id.clone(),
                            kind: "duplex_server_frame".to_string(),
                            payload,
                        }).await?;
                        send_supplier_message(outbound, SupplierMessage {
                            output_credit: None,
                            id: open.id.clone(),
                            kind: "duplex_close".to_string(),
                            payload: serde_json::Map::new(),
                        }).await?;
                        drop(active_update_guard.take());
                        upstream_sender.set_close_reason("upstream_eof");
                        return Ok(());
                    }
                    upstream_sender.set_close_reason("upstream_eof");
                    return Err(anyhow!("Responses WebSocket upstream closed unexpectedly"));
                };
                let failure_reason = |error: &anyhow::Error| {
                    if retry_write_failed { "upstream_send_failed" } else { responses_ws_read_close_reason(error) }
                };
                let upstream = match upstream {
                    Ok(upstream) => upstream,
                    Err(error) if active_turn_id.is_some() => {
                        let mut payload = if retry_write_failed {
                            supplier_responses_send_error_payload(&error)
                        } else {
                            supplier_duplex_terminal_error_payload(&format!("{error:#}"), 502)
                        };
                        let failure_reason = failure_reason(&error);
                        upstream_sender.set_close_reason(failure_reason);
                        upstream_sender.attach(&mut payload);
                        payload.entry("upstream_close_reason".to_string()).or_insert(failure_reason.into());
                        if !retry_write_failed {
                            let cause = if payload.get("upstream_close_reason").and_then(serde_json::Value::as_str) == Some("pool_event_queue_full") {
                                "backpressure"
                            } else { "read_error" };
                            attach_responses_transport_failure(&mut payload, "upstream_read", cause);
                        }
                        if let Some(request) = active_request.take() {
                            request.finalize(SubscriptionWebsocketEnd::Classified(&payload), None, &channel);
                        }
                        attach_supplier_duplex_turn(
                            &mut payload,
                            active_turn_id.as_deref(),
                            &mut active_turn_sequence,
                        );
                        send_supplier_message(outbound, SupplierMessage {
                            output_credit: None,
                            id: open.id.clone(),
                            kind: "duplex_server_frame".to_string(),
                            payload,
                        }).await?;
                        send_supplier_message(outbound, SupplierMessage {
                            output_credit: None,
                            id: open.id.clone(),
                            kind: "duplex_close".to_string(),
                            payload: serde_json::Map::new(),
                        }).await?;
                        drop(active_update_guard.take());
                        return Ok(());
                    }
                    Err(error) => {
                        upstream_sender.set_close_reason(failure_reason(&error));
                        return Err(error.into());
                    }
                };
                match upstream {
                    tokio_tungstenite::tungstenite::Message::Text(text) => {
                        let mut text = text.to_string();
                        let mut terminal_metadata = responses_websocket_terminal_metadata(&text);
                        if let (Some(subscription), Some(request)) =
                            (subscription_config.as_ref(), active_request.as_ref())
                        {
                            match upstream_sender.replay_rejected_subscription_continuation(
                                &mut upstream_receiver, subscription, &request.request_body,
                                terminal_metadata.as_ref(), &text, active_response_started,
                            ).await {
                                Ok(Some(replay)) => {
                                    active_continuation = Some(CodexHttpContinuationCollector::new_for_pinned_websocket(
                                        subscription, &replay, &continuation_pin,
                                    ));
                                    if let Some(request) = active_request.as_mut() {
                                        request.request_body = replay.into();
                                    }
                                    continue;
                                }
                                Ok(None) => {
                                    if let Some(normalized) = normalize_unreplayable_codex_continuation_rejection(
                                        &text, &request.request_body, active_response_started,
                                    ) {
                                        text = normalized;
                                        terminal_metadata = responses_websocket_terminal_metadata(&text);
                                        log::info!("[const-api][upstream-ws] continuation_recovery_delegated channel_id={} reason=local_replay_unavailable code=previous_response_not_found", subscription.channel_id);
                                    }
                                }
                                Err(error) => {
                                    // Do not expose the earlier, recoverable rejection when
                                    // the actual final failure was sending its replacement.
                                    let mut payload = supplier_responses_send_error_payload(&error);
                                    if let Some(request) = active_request.take() {
                                        request.finalize(SubscriptionWebsocketEnd::Classified(&payload), None, &channel);
                                    }
                                    upstream_sender.attach(&mut payload);
                                    attach_supplier_duplex_turn(&mut payload, active_turn_id.as_deref(), &mut active_turn_sequence);
                                    send_supplier_message(outbound, SupplierMessage {
                                        output_credit: None, id: open.id.clone(), kind: "duplex_server_frame".into(), payload,
                                    }).await?;
                                    upstream_sender.close(&mut upstream_receiver, "continuation_replay_send_failed").await;
                                    send_supplier_message(outbound, SupplierMessage {
                                        output_credit: None, id: open.id.clone(), kind: "duplex_close".into(), payload: serde_json::Map::new(),
                                    }).await?;
                                    return Ok(());
                                }
                            }
                        }
                        if subscription_config.is_some() {
                            crate::detection::observe_openai_subscription_response_event(
                                &channel,
                                &text,
                            );
                        }
                        if let (Some(subscription), Some(continuation)) =
                            (subscription_config.as_ref(), active_continuation.as_mut())
                        {
                            let _ = continuation.push_websocket_text(subscription, &text);
                        }
                        let terminal_status = active_request
                            .as_mut()
                            .and_then(|request| request.observe(&text))
                            .or_else(|| responses_websocket_terminal_status(&text));
                        let usage = terminal_status
                            .and_then(|_| active_request.as_ref())
                            .and_then(NativeSubscriptionWebsocketRequest::upstream_usage_snapshot);
                        let mut payload = serde_json::json!({
                            "frame_type": "text",
                            "data": text,
                            "turn_terminal": terminal_status.is_some(),
                            "status": terminal_status.unwrap_or_default()
                        })
                        .as_object()
                        .cloned()
                        .unwrap_or_default();
                        if let Some(metadata) = terminal_metadata.as_ref() {
                            attach_responses_websocket_terminal_metadata(&mut payload, metadata, interrupt_forwarded);
                            upstream_sender.log_terminal(metadata);
                        }
                        if let Some(status) = terminal_status {
                            if status != 499 {
                                attach_responses_websocket_failure_observation(
                                    &mut payload, &text, active_request.as_ref().map(|request| request.model.as_str()),
                                );
                            }
                            upstream_sender.attach(&mut payload);
                        }
                        attach_upstream_usage(&mut payload, usage.as_ref());
                        attach_supplier_duplex_turn(
                            &mut payload,
                            active_turn_id.as_deref(),
                            &mut active_turn_sequence,
                        );
                        send_supplier_message(outbound, SupplierMessage {
                            output_credit: None,
                            id: open.id.clone(),
                            kind: "duplex_server_frame".to_string(),
                            payload,
                        }).await?;
                        if let Some(request) = active_request.as_mut() {
                            request.mark_delivered(text.len());
                        }
                        active_response_started = active_response_started || !is_responses_metadata_frame(&text);
                        if let Some(status) = terminal_status {
                            active_continuation = None;
                            if let Some(request) = active_request.take() {
                                request.finalize(
                                    SubscriptionWebsocketEnd::Provider { status, interrupt_forwarded },
                                    None,
                                    &channel,
                                );
                            }
                            upstream_sender.finish_turn(&mut upstream_receiver);
                            turn_active = false;
                            active_turn_id = None;
                            drop(active_update_guard.take());
                        }
                    }
                    tokio_tungstenite::tungstenite::Message::Binary(bytes) => {
                        active_response_started = true;
                        let size = bytes.len();
                        let mut payload = serde_json::json!({
                            "frame_type": "binary",
                            "encoding": "base64",
                            "data": base64::engine::general_purpose::STANDARD.encode(bytes),
                            "turn_terminal": false
                        })
                        .as_object()
                        .cloned()
                        .unwrap_or_default();
                        attach_supplier_duplex_turn(
                            &mut payload,
                            active_turn_id.as_deref(),
                            &mut active_turn_sequence,
                        );
                        send_supplier_message(outbound, SupplierMessage {
                            output_credit: None,
                            id: open.id.clone(),
                            kind: "duplex_server_frame".to_string(),
                            payload,
                        }).await?;
                        if let Some(request) = active_request.as_mut() {
                            request.upstream_bytes += size;
                            request.mark_delivered(size);
                        }
                    }
                    tokio_tungstenite::tungstenite::Message::Ping(bytes) => {
                        upstream_sender.send_pong(bytes).await?;
                    }
                    tokio_tungstenite::tungstenite::Message::Pong(_) => {}
                    tokio_tungstenite::tungstenite::Message::Close(frame) => {
                        let (code, reason) = frame
                            .map(|frame| (u16::from(frame.code), frame.reason.to_string()))
                            .unwrap_or((1000, String::new()));
                        if active_turn_id.is_some() {
                            let message = if reason.trim().is_empty() {
                                "Responses WebSocket upstream closed unexpectedly".to_string()
                            } else {
                                reason.clone()
                            };
                            let mut payload = supplier_duplex_terminal_error_payload(&message, 502);
                            payload.insert("upstream_close_code".to_string(), code.into());
                            upstream_sender.attach(&mut payload);
                            payload.insert("upstream_close_reason".into(), "upstream_close_frame".into());
                            attach_responses_transport_failure(&mut payload, "upstream_read", "peer_close");
                            if let Some(request) = active_request.take() {
                                request.finalize(SubscriptionWebsocketEnd::Classified(&payload), None, &channel);
                            }
                            attach_supplier_duplex_turn(
                                &mut payload,
                                active_turn_id.as_deref(),
                                &mut active_turn_sequence,
                            );
                            send_supplier_message(outbound, SupplierMessage {
                                output_credit: None,
                                id: open.id.clone(),
                                kind: "duplex_server_frame".to_string(),
                                payload,
                            }).await?;
                            drop(active_update_guard.take());
                        }
                        send_supplier_message(outbound, SupplierMessage {
                            output_credit: None,
                            id: open.id.clone(),
                            kind: "duplex_close".to_string(),
                            payload: serde_json::json!({"code": code, "reason": reason})
                                .as_object().cloned().unwrap_or_default(),
                        }).await?;
                        // Receiving a Close queues the peer reply inside
                        // tungstenite. Flush it before dropping the split sink
                        // so the upstream also observes a complete handshake.
                        upstream_sender
                            .close(&mut upstream_receiver, "upstream_close_frame")
                            .await;
                        upstream_sender.set_close_reason("upstream_close_frame");
                        return Ok(());
                    }
                    tokio_tungstenite::tungstenite::Message::Frame(_) => {}
                }
            }
        }
    }
}

fn responses_websocket_route_is_official_openai_api(
    route: &ResponsesWebsocketNativeRoute,
) -> bool {
    let ResponsesWebsocketNativeRoute::HttpSurface { channel, target } = route else {
        return false;
    };
    channel.source_driver() == crate::source_driver::SourceDriverId::OpenAiApi
        && reqwest::Url::parse(&target.base_url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_string))
            .is_some_and(|host| host.eq_ignore_ascii_case("api.openai.com"))
}

pub(crate) async fn proxy_websocket_request(
    path: warp::path::FullPath,
    raw_query: Option<String>,
    headers: warp::http::HeaderMap,
    websocket: warp::ws::Ws,
    shared: Arc<ProxyShared>,
) -> Result<warp::reply::Response, Infallible> {
    let path = path.as_str();
    let raw_query = raw_query.unwrap_or_default();
    let Some(route) = crate::surface::resolve_api_route("GET", path, true) else {
        return Ok(crate::surface::surface_from_path(path)
            .and_then(|surface| {
                local_surface_error_response(
                    surface,
                    StatusCode::NOT_FOUND,
                    "websocket surface route not found",
                )
                .ok()
            })
            .unwrap_or_else(|| error_response(StatusCode::NOT_FOUND, "not found")));
    };
    if !matches!(
        route.operation,
        crate::surface::ApiOperation::ResponsesWebSocket
            | crate::surface::ApiOperation::RealtimeWebSocket
            | crate::surface::ApiOperation::RealtimeLiveConnect
            | crate::surface::ApiOperation::RealtimeLiveWebSocket
            | crate::surface::ApiOperation::RealtimeTranslationWebSocket
            | crate::surface::ApiOperation::LiveWebSocket
    ) {
        return Ok(local_surface_error_response(
            route.surface,
            StatusCode::NOT_IMPLEMENTED,
            "websocket operation is not implemented",
        )
        .unwrap_or_else(|_| {
            error_response(
                StatusCode::NOT_IMPLEMENTED,
                "websocket operation is not implemented",
            )
        }));
    }
    let config = shared.config_snapshot();
    if !local_proxy_request_authorized(path, &raw_query, &headers, &config) {
        return Ok(local_surface_error_response(
            route.surface,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
        )
        .unwrap_or_else(|_| error_response(StatusCode::UNAUTHORIZED, "unauthorized")));
    }
    if request_skips_local(&headers) {
        if !config.platform_supply_enabled || request_uses_local(&headers) {
            return Ok(error_response(StatusCode::SERVICE_UNAVAILABLE, "the Model Marketplace is disabled for this request"));
        }
        if !platform_responses_websocket_allowed(&shared, &config, &headers) {
            return Ok(error_response(StatusCode::UNAUTHORIZED, "sign in to use the platform-only request route"));
        }
    }
    let Some(activity_guard) = crate::update_activity::try_begin_proxy_request() else {
        let mut response = local_surface_error_response(
            route.surface,
            StatusCode::SERVICE_UNAVAILABLE,
            "client update is starting; retry in 2 seconds",
        )
        .unwrap_or_else(|_| {
            error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "client update is starting; retry in 2 seconds",
            )
        });
        response
            .headers_mut()
            .insert("retry-after", warp::http::HeaderValue::from_static("2"));
        return Ok(response);
    };
    let raw_query = strip_local_auth_query(path, &raw_query, &headers, &config);
    let operation = route.operation;
    let websocket_path = path.to_string();
    let message_limit = if operation == crate::surface::ApiOperation::ResponsesWebSocket {
        RESPONSES_WEBSOCKET_MAX_MESSAGE_BYTES
    } else {
        DUPLEX_WEBSOCKET_MAX_MESSAGE_BYTES
    };
    let websocket = websocket
        .max_message_size(message_limit)
        .max_frame_size(message_limit);
    let mut response = websocket
        .on_upgrade(move |socket| async move {
            if operation == crate::surface::ApiOperation::ResponsesWebSocket {
                // Responses drains an admitted turn, then closes before the next one.
                run_responses_websocket_proxy(socket, headers, shared, activity_guard).await;
                return;
            }
            let stopping = shared.clone();
            let relay = async move {
                match operation {
                    crate::surface::ApiOperation::RealtimeWebSocket => {
                        run_openai_realtime_websocket_proxy(
                            socket,
                            raw_query,
                            headers,
                            shared,
                            activity_guard,
                        )
                        .await;
                    }
                    crate::surface::ApiOperation::RealtimeLiveConnect
                    | crate::surface::ApiOperation::RealtimeLiveWebSocket => {
                        run_openai_live_websocket_proxy(
                            socket,
                            websocket_path,
                            raw_query,
                            headers,
                            shared,
                            activity_guard,
                        )
                        .await;
                    }
                    crate::surface::ApiOperation::RealtimeTranslationWebSocket => {
                        run_openai_realtime_translation_websocket_proxy(
                            socket,
                            raw_query,
                            headers,
                            shared,
                            activity_guard,
                        )
                        .await;
                    }
                    crate::surface::ApiOperation::LiveWebSocket => {
                        run_gemini_live_websocket_proxy(
                            socket,
                            raw_query,
                            headers,
                            shared,
                            activity_guard,
                        )
                        .await;
                    }
                    _ => {}
                }
            };
            tokio::select! {
                biased;
                _ = stopping.wait_for_websocket_shutdown() => {}
                _ = relay => {}
            }
        })
        .into_response();
    if operation == crate::surface::ApiOperation::ResponsesWebSocket {
        response.headers_mut().insert(
            "x-codex-websocket-max-message-bytes",
            message_limit.into(),
        );
    }
    Ok(response)
}

enum ResponsesClientFrame {
    Forward(warp::ws::Message),
    Reply(warp::ws::Message),
}

struct ResponsesClientInput {
    socket: futures_util::stream::SplitStream<warp::ws::WebSocket>,
    shared: Arc<ProxyShared>,
    headers: warp::http::HeaderMap,
    protection_session: Option<String>,
    rejected_steers: u64,
    stream_id: Option<String>,
    response_id: Option<String>,
}

impl ResponsesClientInput {
    fn requested_stream_id(request: &serde_json::Value) -> Option<String> {
        // The official SDK accepts named lanes of up to 256 ASCII characters.
        request["stream_id"].as_str().filter(|id| !id.is_empty() && id.len() <= 256).map(str::to_owned)
    }

    fn bind_stream(&mut self, stream_id: Option<String>) {
        self.stream_id = stream_id;
        self.response_id = None;
    }

    fn observe_response_id(&mut self, id: Option<&str>) {
        if self.stream_id.is_some() && self.response_id.is_none() {
            self.response_id = id.filter(|id| !id.is_empty() && id.len() <= 1024).map(str::to_owned);
        }
    }

    async fn next(&mut self) -> Option<Result<ResponsesClientFrame, warp::Error>> {
        let event = self.socket.next().await?;
        Some(event.map(|message| {
            let lane = self.response_id.as_deref().zip(self.stream_id.as_deref());
            if let Some(reply) = responses_steer_rejection(&message, self.rejected_steers, lane) {
                self.rejected_steers += 1;
                return ResponsesClientFrame::Reply(reply);
            }
            let config = self.shared.config_snapshot();
            let message = if config.protect_outgoing_secrets {
                crate::outgoing_secrets::protect_ws(message, &config.api_key, &self.headers, &mut self.protection_session)
            } else {
                message
            };
            ResponsesClientFrame::Forward(message)
        }))
    }
}

// A pre-acceptance rejection belongs to the submitting socket. Never send its
// input to a supplier, mutate it during prompt protection, or end the parent.
fn responses_steer_rejection(
    message: &warp::ws::Message,
    sequence: u64,
    lane: Option<(&str, &str)>,
) -> Option<warp::ws::Message> {
    use serde_json::value::RawValue;
    #[derive(serde::Deserialize, serde::Serialize)]
    struct Submission<'a> {
        #[serde(rename = "type", borrow, skip_serializing)]
        kind: std::borrow::Cow<'a, str>,
        #[serde(borrow)]
        previous_response_id: Option<&'a RawValue>,
        #[serde(borrow)]
        input: Option<&'a RawValue>,
    }
    #[derive(serde::Serialize)]
    struct Rejection<'a> {
        #[serde(rename = "type")]
        event_type: &'static str,
        sequence_number: u64,
        steer: Submission<'a>,
        #[serde(skip_serializing_if = "Option::is_none")]
        stream_id: Option<&'a str>,
        error: serde_json::Value,
    }
    let text = client_response_create_text(message).ok()?;
    if !text.contains("steer") && !text.contains("\\u") {
        return None;
    }
    let submission: Submission<'_> = serde_json::from_str(text).ok()?;
    if submission.kind != "response.steer" {
        return None;
    }
    let stream_id = lane.and_then(|(parent, stream)| {
        let target: String = serde_json::from_str(submission.previous_response_id?.get()).ok()?;
        (target == parent).then_some(stream)
    });
    let reply = Rejection {
        event_type: "response.steer.failed",
        sequence_number: sequence,
        steer: submission,
        stream_id,
        error: serde_json::json!({
            "type": "invalid_request_error",
            "code": "steering_not_supported",
            "message": "Send the additional input in a response.create after the current response ends."
        }),
    };
    Some(warp::ws::Message::text(serde_json::to_string(&reply).expect("validated JSON fields serialize")))
}

// A native socket remains bound to its original resource owner. Recheck the
// current cap and multiplier before every new turn, never during generation.
fn bound_responses_price_rejection(
    config: &ClientConfig,
    bound: &ChannelConfig,
    model: &str,
    body: &[u8],
) -> Option<String> {
    config.max_input_price_usd_per_1m?;
    let channel = config.channels.iter().find(|channel| channel.id == bound.id).unwrap_or(bound);
    let mut prices = RouteBlockTracker::for_request(
        config, &warp::http::Method::POST, "/v1/responses", body,
    );
    prices.allows_local(channel, model);
    prices.rejection_message(model)
}

async fn run_responses_websocket_proxy(
    client_socket: warp::ws::WebSocket,
    client_headers: warp::http::HeaderMap,
    shared: Arc<ProxyShared>,
    first_activity_guard: crate::update_activity::UpdateActivityGuard,
) {
    let (mut client_sender, client_receiver) = client_socket.split();
    let mut client_receiver = ResponsesClientInput {
        socket: client_receiver,
        shared: shared.clone(),
        headers: client_headers.clone(),
        protection_session: None,
        rejected_steers: 0,
        stream_id: None,
        response_id: None,
    };
    // The upgrade is finished. An idle socket waiting for its first turn is not
    // an executing request; reacquire the update admission after reading it.
    drop(first_activity_guard);
    let first = match tokio::select! {
        biased;
        _ = shared.wait_for_websocket_shutdown() => {
            let _ = client_sender.send(warp::ws::Message::close_with(1012u16, "proxy stopped")).await;
            return;
        }
        first = tokio::time::timeout(
            RESPONSES_WEBSOCKET_FIRST_FRAME_TIMEOUT,
            async {
                loop {
                    match client_receiver.next().await {
                        // Tungstenite answers Ping when polled again. Control
                        // frames are not response.create and do not reset the
                        // first-message deadline.
                        Some(Ok(ResponsesClientFrame::Reply(reply))) => {
                            if client_sender.send(reply).await.is_err() { return None; }
                        }
                        Some(Ok(ResponsesClientFrame::Forward(message))) => {
                            if message.is_ping() || message.is_pong() { continue; }
                            if message.is_close() { return None; }
                            return Some(Ok(message));
                        }
                        Some(Err(error)) => return Some(Err(error)),
                        None => return None,
                    }
                }
            },
        ) => first,
        _ = crate::update_activity::wait_for_update_drain() => {
            let _ = client_sender
                .send(warp::ws::Message::close_with(1012u16, "client update"))
                .await;
            return;
        }
    } {
        Ok(Some(Ok(message))) => message,
        Ok(Some(Err(error))) => {
            report_responses_websocket_read_error(&mut client_sender, &error).await;
            return;
        }
        Ok(None) => return,
        Err(_) => {
            let _ = send_responses_websocket_error(
                &mut client_sender,
                "first_frame_timeout",
                "the first response.create frame was not received within 30 seconds",
            )
            .await;
            return;
        }
    };
    let mut first_text = match client_response_create_text(&first) {
        Ok(text) => text.to_string(),
        Err((code, message)) => {
            let _ = send_responses_websocket_error(&mut client_sender, code, message).await;
            return;
        }
    };
    let mut first_value = match validate_response_create_frame(&first_text) {
        Ok(value) => value,
        Err((code, message)) => {
            let _ = send_responses_websocket_error(&mut client_sender, code, message).await;
            return;
        }
    };
    if crate::codex_identity::codex_request_is_native(Some(&client_headers))
        && first_value
            .get("model")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .is_some_and(|model| !crate::tool_model_metadata::catalog_model_is_openai(model))
        && strip_codex_implicit_web_search_value(&mut first_value)
        && let Ok(encoded) = serde_json::to_string(&first_value)
    {
        first_text = encoded;
    }
    let Some(first_activity_guard) = crate::update_activity::try_begin_proxy_request() else {
        let _ = client_sender.send(warp::ws::Message::close_with(1012u16, "client update")).await;
        return;
    };
    let first_request_started_at = std::time::Instant::now();
    let config = shared.config_snapshot();
    if request_skips_local(&client_headers)
        && crate::surface::resolve_api_route("POST", "/v1/responses", false).is_some_and(|route| {
            shared.local_resource_owners.owns_request_resource(&route, "/v1/responses", first_text.as_bytes())
        })
    {
        let _ = send_responses_websocket_error(&mut client_sender, "resource_owner_unavailable",
            "the referenced resource belongs to a local channel").await;
        return;
    }
    let mut active_activity_guard = Some(first_activity_guard);
    let (native_route, platform_mode) =
        match select_responses_websocket_route(&shared, &config, &client_headers, first_text.as_bytes()) {
            ResponsesWebsocketRoute::Native(route) => (Some(route), PlatformModelRouteMode::Configured),
            // On a confirmed pre-execution miss, the HTTP bridge can still
            // try this same model without optional search before substitution.
            ResponsesWebsocketRoute::Platform(PlatformModelRouteMode::Configured)
                if config.allow_model_substitution
                    && crate::codex_identity::codex_request_is_native(Some(&client_headers))
                    && has_codex_implicit_web_search(&first_value) =>
            {
                (None, PlatformModelRouteMode::ExactOnly)
            }
            ResponsesWebsocketRoute::Platform(mode) => (None, mode),
            ResponsesWebsocketRoute::HttpBridge(reason) => {
                log::debug!(
                    "[const-api][websocket] using HTTP bridge request_source={} reason={}",
                    websocket_request_source(&client_headers),
                    reason,
                );
                run_responses_websocket_http_bridge(
                    client_sender,
                    client_receiver,
                    client_headers,
                    shared,
                    first_value,
                    active_activity_guard.take(),
                )
                .await;
                return;
            }
        };
    let mut platform_first_response_pending = native_route.is_none();
    let native_cache_identity = native_route.as_ref().and_then(|route| {
        let ResponsesWebsocketNativeRoute::OpenAiSubscription { channel } = route else {
            return None;
        };
        let requested_model = first_value
            .get("model")
            .and_then(serde_json::Value::as_str);
        let upstream_model = channel_upstream_model_for_request(channel, requested_model);
        let config = shared.config_snapshot();
        crate::supplier::scoped_subscription_cache_identity(
            &config.account_user_id,
            &upstream_model,
            &client_headers,
            &first_text,
        ).or_else(|| Some(uuid::Uuid::new_v4().to_string()))
    });
    let wire_first_text = match responses_websocket_wire_body(
        native_route.as_ref().map(ResponsesWebsocketNativeRoute::channel),
        &first_text, native_cache_identity.as_deref(), &client_headers,
    ) {
        Ok(body) => body.into_owned(),
        Err(error) => {
            let _ = send_responses_websocket_status_error(&mut client_sender, 500,
                "subscription_request_preparation_failed", &format!("Could not prepare the subscription request: {error}")).await;
            return;
        }
    };
    let mut native_request_headers = native_route
        .as_ref()
        .map(|route| {
            let channel = route.channel();
            let requested_model = first_value
                .get("model")
                .and_then(serde_json::Value::as_str);
            let upstream_model = channel_upstream_model_for_request(channel, requested_model);
            codex_subscription_websocket_headers(
                route,
                &client_headers,
                Some(&upstream_model),
                first_value
                    .get("service_tier")
                    .and_then(serde_json::Value::as_str),
            )
        })
        .unwrap_or_else(|| client_headers.clone());
    if matches!(native_route, Some(ResponsesWebsocketNativeRoute::OpenAiSubscription { .. })) {
        crate::supplier::complete_codex_conversation_headers(&mut native_request_headers, &wire_first_text);
    }
    let connect_started_at = std::time::Instant::now();
    let mut search_agent = search_route::Agent::from_request(&client_headers, first_text.as_bytes());
    let mut search_endpoint = None;
    let (upstream_connection, channel, subscription_config, route_label, first_frame_sent) =
        if let Some(native_route) = native_route {
            let channel = native_route.channel().clone();
            let native_transport = match &native_route {
                ResponsesWebsocketNativeRoute::HttpSurface { .. } => "http_surface_websocket",
                ResponsesWebsocketNativeRoute::OpenAiSubscription { .. } => {
                    "openai_subscription_websocket"
                }
            };
            let connection = match connect_responses_websocket_native_route(
                &shared.client.snapshot(),
                &native_route,
                &native_request_headers,
            )
            .await
            {
                Ok(connection) => connection,
                Err(error) => {
                    // No inference frame has been sent yet, so falling back to
                    // the existing HTTP router is replay-safe.
                    let metadata = responses_websocket_connect_error_metadata(&error);
                    let error_kind = responses_websocket_connect_error_kind(&metadata);
                    let mut counts = serde_json::Map::new();
                    attach_upstream_websocket_count_snapshot(
                        &mut counts,
                        &format!("openai_responses:{}", channel.id),
                    );
                    log::warn!(
                        "[const-api][websocket] native connect failed; using HTTP bridge channel_id={} request_source={} status={} error_kind={} provider_request_id={} upstream_open_connections={} upstream_active_turns={}",
                        channel.id,
                        websocket_request_source(&client_headers),
                        metadata.status,
                        error_kind,
                        metadata.provider_request_id.as_deref().unwrap_or("-"),
                        counts
                            .get("upstream_open_connections")
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or_default(),
                        counts
                            .get("upstream_active_turns")
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or_default(),
                    );
                    run_responses_websocket_http_bridge(
                        client_sender,
                        client_receiver,
                        client_headers,
                        shared,
                        first_value,
                        active_activity_guard.take(),
                    )
                    .await;
                    return;
                }
            };
            let subscription_config = native_route.subscription_config();
            (
                ResponsesRelayConnection::WebSocket(connection),
                Some(channel.clone()),
                subscription_config,
                format!("channel_id={} transport={native_transport}", channel.id),
                false,
            )
        } else {
            let (connection, endpoint, transport) = match connect_platform_duplex_with_call(
                &shared, &client_headers, None, None, platform_mode,
            )
            .await
            {
                    Ok(connection) => connection,
                    Err(error)
                        if crate::supplier::platform_duplex_error_is_safe_to_replay(
                            &error,
                        ) =>
                    {
                        log::warn!(
                            "[const-api][websocket] platform duplex was unavailable before inference; using HTTP bridge error={error}"
                        );
                        run_responses_websocket_http_bridge(
                            client_sender,
                            client_receiver,
                            client_headers,
                            shared,
                            first_value,
                            active_activity_guard.take(),
                        )
                        .await;
                        return;
                    }
                    Err(error) => {
                        log::warn!(
                            "[const-api][websocket] platform duplex outcome is ambiguous; refusing replay error={error}"
                        );
                        let _ = send_responses_websocket_status_error(
                            &mut client_sender,
                            502,
                            "platform_duplex_interrupted",
                            "the platform duplex connection was interrupted after the request may have started",
                        )
                        .await;
                        return;
                    }
                };
            search_endpoint = Some(endpoint.base_url.clone());
            (
                ResponsesRelayConnection::Platform(connection),
                None,
                None,
                format!("endpoint={} transport={} logical=platform_duplex", endpoint.name, transport),
                false,
            )
        };
    log::debug!(
        "[const-api][websocket] native connected {} duration_ms={}",
        route_label,
        connect_started_at.elapsed().as_millis(),
    );
    let mut upstream_diagnostics = channel.as_ref().map(|channel| {
        UpstreamWebsocketLease::open(
            "openai_responses",
            channel.id.clone(),
            websocket_request_source(&client_headers),
        )
    });
    if let Some(diagnostics) = upstream_diagnostics.as_mut() {
        diagnostics.mark_turn();
    }
    let mut active_local_promotion = channel.as_ref().and_then(|_| {
        local_responses_websocket_promotion(
            &shared, &client_headers, first_text.as_bytes(), first_request_started_at,
        )
    });
    let mut active_subscription_request = match subscription_config.as_ref() {
        Some(config) => match NativeSubscriptionWebsocketRequest::start_at(
            config,
            &first_text,
            first_request_started_at,
        ) {
            Ok(mut request) => {
                request.local_model_observation = channel.as_ref().map(|channel| {
                    LocalModelOutcomeGuard::new(shared.clone(), &channel.id, &request.model).with_channel(channel)
                });
                Some(request)
            }
            Err(_) => {
                run_responses_websocket_http_bridge(
                    client_sender,
                    client_receiver,
                    client_headers,
                    shared,
                    first_value,
                    active_activity_guard.take(),
                )
                .await;
                return;
            }
        },
        None => None,
    };
    // Nothing was sent yet: a channel filled since routing hands the turn to
    // the HTTP router, which fails over like the subscription path above.
    let mut active_turn_capacity =
        match http_surface_turn_admission(channel.as_ref(), subscription_config.as_ref(), &first_text, None) {
            Ok(capacity) => capacity,
            Err(_) => {
                run_responses_websocket_http_bridge(
                    client_sender,
                    client_receiver,
                    client_headers,
                    shared,
                    first_value,
                    active_activity_guard.take(),
                )
                .await;
                return;
            }
        };
    let (mut upstream_sender, mut upstream_receiver) = upstream_connection.split();
    let mut capacity = ResponsesCapacityRetry::default();
    let wire_first_text = tokio_tungstenite::tungstenite::Utf8Bytes::from(wire_first_text);
    // The marketplace relay already retries at its supplier.
    if channel.is_some() {
        capacity.arm(wire_first_text.clone(), first_value["generate"] != false);
    }
    if !first_frame_sent
        && let Err(error) = upstream_sender
        .send_create(wire_first_text, &shared)
        .await
    {
        if let (Some(request), Some(channel)) =
            (active_subscription_request.take(), channel.as_ref())
        {
            request.finalize(SubscriptionWebsocketEnd::Interrupted { stage: "upstream_send", cause: "write_error" }, Some(&shared), channel);
        }
        report_responses_relay_failure(
            &mut client_sender,
            "upstream_connection_failed",
            "the first response.create frame could not be sent upstream",
            Some(&error),
        )
        .await;
        if let Some(diagnostics) = upstream_diagnostics.as_mut() {
            diagnostics.set_close_reason("first_frame_send_failed");
        }
        upstream_sender.close_bounded().await;
        return;
    }
    if let Some(request) = active_subscription_request.as_mut() {
        request.mark_sent();
    }

    let mut active_model = first_value
        .get("model")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    client_receiver.bind_stream(ResponsesClientInput::requested_stream_id(&first_value));
    let mut turn_active = true;
    let mut interrupt_forwarded = false;
    let mut bridge_handoff = None;
    loop {
        tokio::select! {
            biased;
            _ = shared.wait_for_websocket_shutdown(), if !turn_active => {
                let _ = client_sender.send(warp::ws::Message::close_with(1012u16, "proxy stopped")).await;
                if let Some(diagnostics) = upstream_diagnostics.as_mut() {
                    diagnostics.set_close_reason("proxy_stopped");
                }
                break;
            }
            _ = crate::update_activity::wait_for_update_drain(), if !turn_active => {
                let _ = client_sender
                    .send(warp::ws::Message::close_with(1012u16, "client update"))
                    .await;
                let _ = upstream_sender
                    .send(tokio_tungstenite::tungstenite::Message::Close(Some(
                        tokio_tungstenite::tungstenite::protocol::CloseFrame {
                            code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Restart,
                            reason: "client update".into(),
                        },
                    )))
                    .await;
                if let Some(diagnostics) = upstream_diagnostics.as_mut() {
                    diagnostics.set_close_reason("client_update");
                }
                break;
            }
            client_message = client_receiver.next() => {
                let incoming = match client_message {
                    Some(Ok(ResponsesClientFrame::Forward(message))) => Ok(message),
                    Some(Ok(ResponsesClientFrame::Reply(reply))) => {
                        if client_sender.send(reply).await.is_ok() { continue; }
                        Err("downstream_send_failed")
                    }
                    Some(Err(error)) => {
                        report_responses_websocket_read_error(&mut client_sender, &error).await;
                        Err("downstream_read_error")
                    }
                    None => Err("downstream_closed"),
                };
                let client_message = match incoming {
                    Ok(message) => message,
                    Err(reason) => {
                        if let (Some(request), Some(channel)) =
                            (active_subscription_request.take(), channel.as_ref())
                        {
                            request.finalize(SubscriptionWebsocketEnd::DownstreamCancelled, Some(&shared), channel);
                        }
                        if let Some(diagnostics) = upstream_diagnostics.as_mut() {
                            diagnostics.set_close_reason(reason);
                        }
                        break;
                    }
                };
                if client_message.is_text() || client_message.is_binary() {
                    if turn_active
                        && let Ok(text) = client_response_create_text(&client_message)
                        && is_responses_interrupt_frame(text)
                    {
                        if capacity.interrupt() {
                            interrupt_forwarded = true;
                            continue;
                        }
                        if let Err(error) = upstream_sender
                            .send(tokio_tungstenite::tungstenite::Message::Text(text.into()))
                            .await
                        {
                            if let Some(diagnostics) = upstream_diagnostics.as_mut() {
                                diagnostics.set_close_reason("upstream_send_failed");
                            }
                            report_responses_relay_failure(&mut client_sender, "upstream_send_failed",
                                "the response control frame could not be sent upstream", Some(&error)).await;
                            break;
                        }
                        // Keep the active request and its usage until the
                        // upstream's terminal response, just like Codex itself.
                        interrupt_forwarded = true;
                        continue;
                    }
                    if turn_active {
                        if send_responses_websocket_error(
                            &mut client_sender,
                            "request_in_progress",
                            "only one response.create request may run at a time",
                        )
                        .await
                        .is_err()
                        {
                            if let Some(diagnostics) = upstream_diagnostics.as_mut() {
                                diagnostics.set_close_reason("downstream_send_failed");
                            }
                            break;
                        }
                        continue;
                    }
                    let request_started_at = std::time::Instant::now();
                    let text = match client_response_create_text(&client_message) {
                        Ok(text) => text,
                        Err((code, message)) => {
                            if send_responses_websocket_error(&mut client_sender, code, message).await.is_err() {
                                if let Some(diagnostics) = upstream_diagnostics.as_mut() {
                                    diagnostics.set_close_reason("downstream_send_failed");
                                }
                                break;
                            }
                            continue;
                        }
                    };
                    let value = match validate_response_create_frame(text) {
                        Ok(value) => value,
                        Err((code, message)) => {
                            if send_responses_websocket_error(&mut client_sender, code, message).await.is_err() {
                                if let Some(diagnostics) = upstream_diagnostics.as_mut() {
                                    diagnostics.set_close_reason("downstream_send_failed");
                                }
                                break;
                            }
                            continue;
                        }
                    };
                    let mut turn_model = active_model.clone();
                    if let Some(model) = value
                        .get("model")
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|model| !model.is_empty())
                    {
                        if channel
                            .as_ref()
                            .is_some_and(|channel| !channel_supports_model(channel, model))
                        {
                            if send_responses_websocket_error(
                                &mut client_sender,
                                "resource_owner_conflict",
                                "a persistent Responses WebSocket cannot switch to a model outside its bound channel",
                            )
                            .await
                            .is_err()
                            {
                                if let Some(diagnostics) = upstream_diagnostics.as_mut() {
                                    diagnostics.set_close_reason("downstream_send_failed");
                                }
                                break;
                            }
                            continue;
                        }
                        turn_model = model.to_string();
                    }
                    if let (Some(channel), Some(previous)) = (channel.as_ref(), value
                        .get("previous_response_id")
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|id| !id.is_empty())
                    ) {
                        if shared
                            .local_resource_owners
                            .get(crate::surface::ApiSurface::OpenAi, "response", previous)
                            .is_some_and(|owner| owner.channel_id != channel.id)
                        {
                            if send_responses_websocket_error(
                                &mut client_sender,
                                "resource_owner_conflict",
                                "previous_response_id belongs to another channel",
                            )
                            .await
                            .is_err()
                            {
                                if let Some(diagnostics) = upstream_diagnostics.as_mut() {
                                    diagnostics.set_close_reason("downstream_send_failed");
                                }
                                break;
                            }
                            continue;
                        }
                    }
                    // A bound socket may outlive its channel's admission. Do this only
                    // between turns: stopping the channel must not interrupt generation.
                    if channel.as_ref().is_some_and(|channel| {
                        !shared.local_channel_accepts_new_requests(&channel.id)
                    }) {
                        let _ = send_responses_websocket_status_error(
                            &mut client_sender,
                            503,
                            "supplier_unavailable",
                            "The bound channel has stopped accepting new requests. Reconnect to select another channel.",
                        ).await;
                        break;
                    }
                    if let Some(bound) = channel.as_ref() {
                        let current = shared.config_snapshot();
                        if let Some(message) = bound_responses_price_rejection(&current, bound, &turn_model, text.as_bytes()) {
                            if send_responses_websocket_status_error(
                                &mut client_sender, 422, "input_price_limit_exceeded", &message,
                            ).await.is_err() { break; }
                            continue;
                        }
                    }
                    active_model = turn_model;
                    let mut value = value;
                    let stripped_text = if crate::codex_identity::codex_request_is_native(Some(&client_headers))
                        && !active_model.trim().is_empty()
                        && !crate::tool_model_metadata::catalog_model_is_openai(&active_model)
                        && strip_codex_implicit_web_search_value(&mut value)
                    {
                        serde_json::to_string(&value).ok()
                    } else {
                        None
                    };
                    let text = stripped_text.as_deref().unwrap_or(text);
                    let wire_text = match responses_websocket_wire_body(
                        channel.as_ref(), text, native_cache_identity.as_deref(), &client_headers,
                    ) {
                        Ok(body) => body.into_owned(),
                        Err(error) => {
                            let _ = send_responses_websocket_status_error(&mut client_sender, 500,
                                "subscription_request_preparation_failed", &format!("Could not prepare the subscription request: {error}")).await;
                            continue;
                        }
                    };
                    let mut pending_subscription_request = match subscription_config.as_ref() {
                        Some(config) => match NativeSubscriptionWebsocketRequest::start_at(config, text, request_started_at) {
                            Ok(mut request) => {
                                request.local_model_observation = channel.as_ref().map(|channel| LocalModelOutcomeGuard::new(shared.clone(), &channel.id, &request.model).with_channel(channel));
                                Some(request)
                            }
                            Err(_) => {
                                bridge_handoff = Some(value);
                                if let Some(diagnostics) = upstream_diagnostics.as_mut() {
                                    diagnostics.set_close_reason("http_bridge_handoff");
                                }
                                break;
                            }
                        },
                        None => None,
                    };
                    let pending_turn_capacity = match http_surface_turn_admission(
                        channel.as_ref(),
                        subscription_config.as_ref(),
                        text,
                        Some(&active_model),
                    ) {
                        Ok(capacity) => capacity,
                        Err(_) => {
                            bridge_handoff = Some(value);
                            if let Some(diagnostics) = upstream_diagnostics.as_mut() {
                                diagnostics.set_close_reason("http_bridge_handoff");
                            }
                            break;
                        }
                    };
                    let Some(next_activity_guard) = crate::update_activity::try_begin_proxy_request() else {
                        let _ = client_sender
                            .send(warp::ws::Message::close_with(1012u16, "client update"))
                            .await;
                        if let Some(diagnostics) = upstream_diagnostics.as_mut() {
                            diagnostics.set_close_reason("client_update");
                        }
                        break;
                    };
                    if let Some(diagnostics) = upstream_diagnostics.as_mut() {
                        diagnostics.mark_turn();
                    }
                    // This socket is still bound to the original selection.
                    // Later turns must not drag back a session that succeeded
                    // on a newly selected connection in the meantime.
                    let pending_local_promotion = channel.as_ref().and_then(|_| {
                        local_responses_websocket_promotion(
                            &shared, &client_headers, text.as_bytes(), first_request_started_at,
                        )
                    });
                    search_agent = search_route::Agent::from_request(&client_headers, text.as_bytes());
                    let wire_text = tokio_tungstenite::tungstenite::Utf8Bytes::from(wire_text);
                    if channel.is_some() {
                        capacity.arm(wire_text.clone(), value["generate"] != false);
                    }
                    if let Err(error) = upstream_sender
                        .send_create(wire_text, &shared)
                        .await
                    {
                        if let (Some(request), Some(channel)) =
                            (pending_subscription_request, channel.as_ref())
                        {
                            request.finalize(SubscriptionWebsocketEnd::Interrupted { stage: "upstream_send", cause: "write_error" }, Some(&shared), channel);
                        }
                        if let Some(diagnostics) = upstream_diagnostics.as_mut() {
                            diagnostics.set_close_reason("upstream_send_failed");
                        }
                        report_responses_relay_failure(&mut client_sender, "upstream_send_failed",
                            "the response.create frame could not be sent upstream", Some(&error)).await;
                        break;
                    }
                    active_activity_guard = Some(next_activity_guard);
                    interrupt_forwarded = false;
                    if let Some(request) = pending_subscription_request.as_mut() {
                        request.mark_sent();
                    }
                    active_subscription_request = pending_subscription_request;
                    active_local_promotion = pending_local_promotion;
                    active_turn_capacity = pending_turn_capacity;
                    client_receiver.bind_stream(ResponsesClientInput::requested_stream_id(&value));
                    turn_active = true;
                } else if client_message.is_ping() {
                    if let Err(error) = upstream_sender
                        .send(tokio_tungstenite::tungstenite::Message::Ping(
                            client_message.as_bytes().to_vec().into(),
                        ))
                        .await
                    {
                        if let Some(diagnostics) = upstream_diagnostics.as_mut() {
                            diagnostics.set_close_reason("upstream_send_failed");
                        }
                        if turn_active {
                            report_responses_relay_failure(&mut client_sender, "upstream_send_failed",
                                "the response connection could not send a ping", Some(&error)).await;
                        }
                        break;
                    }
                } else if client_message.is_pong() {
                    if let Err(error) = upstream_sender
                        .send(tokio_tungstenite::tungstenite::Message::Pong(
                            client_message.as_bytes().to_vec().into(),
                        ))
                        .await
                    {
                        if let Some(diagnostics) = upstream_diagnostics.as_mut() {
                            diagnostics.set_close_reason("upstream_send_failed");
                        }
                        if turn_active {
                            report_responses_relay_failure(&mut client_sender, "upstream_send_failed",
                                "the response connection could not send a pong", Some(&error)).await;
                        }
                        break;
                    }
                } else if client_message.is_close() {
                    if let (Some(request), Some(channel)) =
                        (active_subscription_request.take(), channel.as_ref())
                    {
                        request.finalize(SubscriptionWebsocketEnd::DownstreamCancelled, Some(&shared), channel);
                    }
                    let upstream_close = client_message.close_frame().map(|frame| {
                        tokio_tungstenite::tungstenite::protocol::CloseFrame {
                            code: frame.0.into(),
                            reason: frame.1.to_string().into(),
                        }
                    });
                    // Warp/tokio-tungstenite queues the peer's close reply while
                    // reading the frame. Closing the sink flushes that queued
                    // reply; dropping the split sink here would reset TCP before
                    // the WebSocket close handshake reaches the caller.
                    close_client_websocket_sender(&mut client_sender).await;
                    let _ = upstream_sender
                        .send(tokio_tungstenite::tungstenite::Message::Close(
                            upstream_close,
                        ))
                        .await;
                    if let Some(diagnostics) = upstream_diagnostics.as_mut() {
                        diagnostics.set_close_reason("downstream_close");
                    }
                    break;
                }
            }
            (upstream_message, retry) = capacity.next(upstream_receiver.next()) => {
                if let Some(body) = retry
                    && channel.as_ref().is_some_and(|c| shared.local_channel_accepts_new_requests(&c.id))
                {
                    if let Err(error) = upstream_sender.send(tokio_tungstenite::tungstenite::Message::Text(body)).await {
                        if let (Some(request), Some(channel)) = (active_subscription_request.take(), channel.as_ref()) {
                            request.finalize(SubscriptionWebsocketEnd::Interrupted { stage: "upstream_send", cause: "write_error" }, Some(&shared), channel);
                        }
                        if let Some(diagnostics) = upstream_diagnostics.as_mut() {
                            diagnostics.set_close_reason("upstream_send_failed");
                        }
                        report_responses_relay_failure(&mut client_sender, "upstream_send_failed",
                            "the response.create frame could not be sent upstream", Some(&error)).await;
                        break;
                    }
                    continue;
                }
                let Some(upstream_message) = upstream_message else {
                    if let (Some(request), Some(channel)) =
                        (active_subscription_request.take(), channel.as_ref())
                    {
                        request.finalize(SubscriptionWebsocketEnd::Interrupted { stage: "upstream_read", cause: "read_error" }, Some(&shared), channel);
                    }
                    if turn_active {
                        report_responses_relay_failure(&mut client_sender, "upstream_eof",
                            "the response ended before a terminal event was received", None).await;
                    }
                    close_client_websocket_sender(&mut client_sender).await;
                    if let Some(diagnostics) = upstream_diagnostics.as_mut() {
                        diagnostics.set_close_reason("upstream_eof");
                    }
                    break;
                };
                let upstream_message = match upstream_message {
                    Ok(message) => message,
                    Err(error) => {
                        if let (Some(request), Some(channel)) =
                            (active_subscription_request.take(), channel.as_ref())
                        {
                            request.finalize(SubscriptionWebsocketEnd::Interrupted { stage: "upstream_read", cause: "read_error" }, Some(&shared), channel);
                        }
                        if turn_active {
                            report_responses_relay_failure(&mut client_sender, "upstream_read_error",
                                "the response stream could not be read", Some(&error)).await;
                        }
                        close_client_websocket_sender(&mut client_sender).await;
                        if let Some(diagnostics) = upstream_diagnostics.as_mut() {
                            diagnostics.set_close_reason("upstream_read_error");
                        }
                        break;
                    }
                };
                let (client_message, terminal_status) = match upstream_message {
                    tokio_tungstenite::tungstenite::Message::Text(text) => {
                        let text = text.to_string();
                        let terminal_metadata = serde_json::from_str::<serde_json::Value>(&text).ok().and_then(|event| {
                            client_receiver.observe_response_id(responses_websocket_response_id(&event));
                            responses_websocket_terminal_metadata_from_value(&event, None)
                        });
                        if platform_first_response_pending
                            && responses_websocket_allows_http_bridge(&text)
                        {
                            bridge_handoff = Some(first_value.clone());
                            if let Some(diagnostics) = upstream_diagnostics.as_mut() {
                                diagnostics.set_close_reason("http_bridge_handoff");
                            }
                            break;
                        }
                        platform_first_response_pending = false;
                        if subscription_config.is_some() {
                            if let Some(channel) = channel.as_ref() {
                                crate::detection::observe_openai_subscription_response_event(
                                    channel,
                                    &text,
                                );
                            }
                        }
                        let terminal_status = active_subscription_request
                            .as_mut()
                            .and_then(|request| request.observe(&text))
                            .or_else(|| responses_websocket_terminal_status(&text));
                        if let (Some(metadata), Some(diagnostics)) =
                            (terminal_metadata.as_ref(), upstream_diagnostics.as_ref())
                        {
                            diagnostics.log_terminal(metadata);
                        }
                        if let Some(channel) = channel.as_ref() {
                            let owners = responses_websocket_resource_owners(
                                &text,
                                &channel.id,
                                &active_model,
                            );
                            if !owners.is_empty() {
                                if let Err(error) = shared.local_resource_owners.bind_many(owners).await {
                                    log::warn!(
                                        "[const-api][resource-owner] websocket bind failed code=local_resource_owner_websocket_bind_failed error={error}"
                                    );
                                }
                            }
                        }
                        (warp::ws::Message::text(text), terminal_status)
                    }
                    tokio_tungstenite::tungstenite::Message::Binary(bytes) => {
                        platform_first_response_pending = false;
                        if let Some(request) = active_subscription_request.as_mut() {
                            request.upstream_bytes += bytes.len();
                        }
                        (warp::ws::Message::binary(bytes), None)
                    }
                    tokio_tungstenite::tungstenite::Message::Ping(bytes) => {
                        (warp::ws::Message::ping(bytes), None)
                    }
                    tokio_tungstenite::tungstenite::Message::Pong(bytes) => {
                        (warp::ws::Message::pong(bytes), None)
                    }
                    tokio_tungstenite::tungstenite::Message::Close(frame) => {
                        if let (Some(request), Some(channel)) =
                            (active_subscription_request.take(), channel.as_ref())
                        {
                            request.finalize(SubscriptionWebsocketEnd::Interrupted { stage: "upstream_read", cause: "peer_close" }, Some(&shared), channel);
                        }
                        if turn_active {
                            let detail = frame.as_ref().map(|frame| anyhow!(
                                "WebSocket close code {}: {}", u16::from(frame.code), frame.reason));
                            report_responses_relay_failure(&mut client_sender, "upstream_closed",
                                "the upstream closed before completing the response", detail.as_ref()).await;
                        }
                        let message = frame
                            .map(|frame| {
                                warp::ws::Message::close_with(
                                    u16::from(frame.code),
                                    frame.reason.to_string(),
                                )
                            })
                            .unwrap_or_else(warp::ws::Message::close);
                        let _ = client_sender.send(message).await;
                        upstream_sender.close_bounded().await;
                        if let Some(diagnostics) = upstream_diagnostics.as_mut() {
                            diagnostics.set_close_reason("upstream_close_frame");
                        }
                        break;
                    }
                    tokio_tungstenite::tungstenite::Message::Frame(_) => continue,
                };
                let data_bytes = (client_message.is_text() || client_message.is_binary()).then(|| client_message.as_bytes().len());
                if client_sender.send(client_message).await.is_err() {
                    if let (Some(request), Some(channel)) =
                        (active_subscription_request.take(), channel.as_ref())
                    {
                        request.finalize(SubscriptionWebsocketEnd::DownstreamCancelled, Some(&shared), channel);
                    }
                    if let Some(diagnostics) = upstream_diagnostics.as_mut() {
                        diagnostics.set_close_reason("downstream_send_failed");
                    }
                    break;
                }
                if let (Some(request), Some(size)) = (active_subscription_request.as_mut(), data_bytes) {
                    request.mark_delivered(size);
                }
                if let Some(status) = terminal_status {
                    if (200..300).contains(&status) && let Some(agent) = &search_agent {
                        let grant = match (&upstream_receiver, &search_endpoint) {
                            (ResponsesRelayReceiver::Platform(rx), Some(endpoint)) => {
                                rx.take_search_ticket().and_then(|ticket| {
                                    let key = shared.platform_api_key.lock().ok()?;
                                    search_route::Grant::new(endpoint, &key, &ticket)
                                })
                            }
                            _ => None,
                        };
                        shared.search_routes.observe(agent.clone(), grant);
                    }
                    if let Some(diagnostics) = upstream_diagnostics.as_mut() {
                        diagnostics.finish_turn();
                    }
                    turn_active = false;
                    if let (Some(promotion), Some(channel)) =
                        (active_local_promotion.take(), channel.as_ref())
                    {
                        if (200..300).contains(&status) {
                            shared.promote_local_model_route(
                                &promotion.affinity_key,
                                &local_model_route_key(channel, &active_model),
                                promotion.context, now_unix(), promotion.selected_at,
                            );
                        }
                    }
                    if let (Some(request), Some(channel)) =
                        (active_subscription_request.take(), channel.as_ref())
                    {
                        request.finalize(
                            SubscriptionWebsocketEnd::Provider { status, interrupt_forwarded },
                            Some(&shared),
                            channel,
                        );
                    }
                    drop(active_turn_capacity.take());
                    drop(active_activity_guard.take());
                }
            }
        }
    }
    upstream_sender.close_bounded().await;
    if let Some(first_value) = bridge_handoff {
        run_responses_websocket_http_bridge(
            client_sender,
            client_receiver,
            client_headers,
            shared,
            first_value,
            active_activity_guard.take(),
        )
        .await;
    }
}

#[derive(Clone, Copy)]
enum NativeDuplexKind {
    OpenAiRealtime,
    OpenAiLiveConnect,
    OpenAiLive,
    OpenAiRealtimeTranslation,
    GeminiLive,
}

impl NativeDuplexKind {
    const fn surface(self) -> crate::surface::ApiSurface {
        match self {
            Self::OpenAiRealtime
            | Self::OpenAiLiveConnect
            | Self::OpenAiLive
            | Self::OpenAiRealtimeTranslation => {
                crate::surface::ApiSurface::OpenAi
            }
            Self::GeminiLive => crate::surface::ApiSurface::Gemini,
        }
    }

    const fn operation(self) -> crate::surface::ApiOperation {
        match self {
            Self::OpenAiRealtime => crate::surface::ApiOperation::RealtimeWebSocket,
            Self::OpenAiLiveConnect => crate::surface::ApiOperation::RealtimeLiveConnect,
            Self::OpenAiLive => crate::surface::ApiOperation::RealtimeLiveWebSocket,
            Self::OpenAiRealtimeTranslation => {
                crate::surface::ApiOperation::RealtimeTranslationWebSocket
            }
            Self::GeminiLive => crate::surface::ApiOperation::LiveWebSocket,
        }
    }

    const fn route_path(self) -> &'static str {
        match self {
            Self::OpenAiRealtime => "/v1/realtime",
            Self::OpenAiLiveConnect => "/v1/live",
            Self::OpenAiLive => "/v1/live/rtc_placeholder",
            Self::OpenAiRealtimeTranslation => "/v1/realtime/translations",
            Self::GeminiLive => {
                "/gemini/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"
            }
        }
    }

    const fn openai_call_resource_type(self) -> Option<&'static str> {
        match self {
            Self::OpenAiRealtime => Some("realtime_call"),
            Self::OpenAiLiveConnect => None,
            Self::OpenAiLive => Some("realtime_call"),
            Self::OpenAiRealtimeTranslation => Some("realtime_translation_call"),
            Self::GeminiLive => None,
        }
    }
}

async fn run_openai_realtime_websocket_proxy(
    client_socket: warp::ws::WebSocket,
    raw_query: String,
    client_headers: warp::http::HeaderMap,
    shared: Arc<ProxyShared>,
    activity_guard: crate::update_activity::UpdateActivityGuard,
) {
    run_openai_native_duplex_websocket_proxy(
        client_socket,
        raw_query,
        client_headers,
        shared,
        activity_guard,
        NativeDuplexKind::OpenAiRealtime,
    )
    .await;
}

async fn run_openai_realtime_translation_websocket_proxy(
    client_socket: warp::ws::WebSocket,
    raw_query: String,
    client_headers: warp::http::HeaderMap,
    shared: Arc<ProxyShared>,
    activity_guard: crate::update_activity::UpdateActivityGuard,
) {
    run_openai_native_duplex_websocket_proxy(
        client_socket,
        raw_query,
        client_headers,
        shared,
        activity_guard,
        NativeDuplexKind::OpenAiRealtimeTranslation,
    )
    .await;
}

async fn run_openai_live_websocket_proxy(
    client_socket: warp::ws::WebSocket,
    path: String,
    raw_query: String,
    client_headers: warp::http::HeaderMap,
    shared: Arc<ProxyShared>,
    _activity_guard: crate::update_activity::UpdateActivityGuard,
) {
    let standalone = path == "/v1/live";
    let kind = if standalone {
        NativeDuplexKind::OpenAiLiveConnect
    } else {
        NativeDuplexKind::OpenAiLive
    };
    let (mut client_sender, mut client_receiver) = client_socket.split();
    let request_source = websocket_request_source(&client_headers);
    let reference = local_native_resource_reference(
        crate::surface::ApiSurface::OpenAi,
        &path,
    );
    if let Some(id) = reference.as_ref().map(|reference| reference.resource_id.as_str())
        .filter(|id| id.starts_with(PLATFORM_VOICE_CALL_PREFIX)) {
        relay_platform_voice_sideband(id, true, &client_headers, &shared, client_sender, client_receiver).await;
        return;
    }
    if !standalone && reference.is_none() {
        let _ = send_native_duplex_error(
            &mut client_sender,
            kind,
            "invalid_call_id",
            "the Codex realtime sideband path does not contain a valid call id",
        )
        .await;
        return;
    };
    let owner_channel_id = reference.as_ref().and_then(|reference| {
        shared.local_resource_owners.get(
            crate::surface::ApiSurface::OpenAi,
            "realtime_call",
            &reference.resource_id,
        )
        .map(|owner| owner.channel_id)
    });
    if !standalone && owner_channel_id.is_none() {
        let _ = send_native_duplex_error(
            &mut client_sender,
            kind,
            "resource_owner_not_found",
            "the realtime call owner is unknown; the sideband cannot be rebalanced",
        )
        .await;
        return;
    };
    let model = if standalone {
        websocket_query_parameter(&raw_query, "model")
            .filter(|model| !model.trim().is_empty())
            .unwrap_or_else(|| OPENAI_SUBSCRIPTION_REALTIME_MODEL.to_string())
    } else {
        String::new()
    };
    let config = shared.config_snapshot();
    let local = select_native_duplex_channel(
        &shared,
        &config,
        &client_headers,
        kind,
        &path,
        &model,
        owner_channel_id.as_deref(),
    );
    let allow_local_fallback = local.is_ok();
    if standalone && should_use_platform_native(&shared, &config, &client_headers, local.as_ref().ok()) {
        match connect_platform_duplex(&shared, &client_headers, Some((&path, &raw_query))).await {
            Ok((session, _, _)) => {
                if !relay_platform_native(&mut client_sender, &mut client_receiver, session,
                    allow_local_fallback).await {
                    return;
                }
            }
            Err(error) if allow_local_fallback && crate::supplier::platform_duplex_error_is_safe_to_replay(&error) => {}
            Err(_) => {
                let _ = send_native_duplex_error(&mut client_sender, kind, "platform_realtime_unavailable", "the platform realtime session could not be opened").await;
                return;
            }
        }
    }
    let (channel, _capacity) = match local.and_then(|channel| native_duplex_admission(channel, kind)) {
        Ok(admitted) => admitted,
        Err((code, message)) => {
            let _ = send_native_duplex_error(&mut client_sender, kind, code, &message).await;
            return;
        }
    };
    let execution = crate::channel_executor::execution_kind_for_source(channel.source_driver());
    let upstream_socket = if execution
        .is_ok_and(|execution| execution == crate::source_driver::ExecutionKind::OpenAiSubscription)
    {
        match connect_openai_subscription_live(
            &shared.client.snapshot(),
            &channel,
            reference
                .as_ref()
                .map(|reference| reference.resource_id.as_str()),
            &raw_query,
            &client_headers,
        )
        .await
        {
            Ok(socket) => Some(socket),
            Err(error) => {
                let metadata = responses_websocket_connect_error_metadata(&error);
                log::warn!(
                    "[const-api][websocket] upstream connect failed code=upstream_connection_failed operation={} channel_id={} request_source={} status={} error_kind={} provider_request_id={}",
                    kind.operation().as_str(),
                    channel.id,
                    request_source,
                    metadata.status,
                    responses_websocket_connect_error_kind(&metadata),
                    metadata.provider_request_id.as_deref().unwrap_or("-"),
                );
                let _ = send_native_duplex_error(
                    &mut client_sender,
                    kind,
                    "upstream_connection_failed",
                    "the OpenAI subscription Live session could not be reached",
                )
                .await;
                None
            }
        }
    } else {
        match native_duplex_upstream_request(
            &channel,
            kind,
            &path,
            &raw_query,
            &client_headers,
        ) {
            Ok(request) => {
                connect_native_duplex_upstream(
                    request,
                    &mut client_sender,
                    kind,
                    &channel.id,
                    &request_source,
                )
                .await
            }
            Err(_) => {
                let _ = send_native_duplex_error(
                    &mut client_sender,
                    kind,
                    "upstream_configuration_invalid",
                    "the realtime call owner has an invalid sideband target",
                )
                .await;
                None
            }
        }
    };
    let Some(upstream_socket) = upstream_socket else {
        return;
    };
    relay_native_duplex(
        client_sender,
        client_receiver,
        upstream_socket,
        None,
        kind,
        channel,
        model,
        shared,
        request_source,
    )
    .await;
}

async fn run_openai_native_duplex_websocket_proxy(
    client_socket: warp::ws::WebSocket,
    raw_query: String,
    client_headers: warp::http::HeaderMap,
    shared: Arc<ProxyShared>,
    _activity_guard: crate::update_activity::UpdateActivityGuard,
    kind: NativeDuplexKind,
) {
    let (mut client_sender, mut client_receiver) = client_socket.split();
    let request_source = websocket_request_source(&client_headers);
    let model = websocket_query_parameter(&raw_query, "model")
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or_default()
        .to_string();
    let call_id = websocket_query_parameter(&raw_query, "call_id")
        .filter(|value| !value.trim().is_empty());
    if let Some(id) = call_id.as_deref().filter(|id| id.starts_with(PLATFORM_VOICE_CALL_PREFIX)) {
        relay_platform_voice_sideband(id, false, &client_headers, &shared, client_sender, client_receiver).await;
        return;
    }
    let Some(call_resource_type) = kind.openai_call_resource_type() else {
        let _ = send_native_duplex_error(
            &mut client_sender,
            kind,
            "internal_route_mismatch",
            "the selected duplex handler does not match the OpenAI Realtime route",
        )
        .await;
        return;
    };
    let owner_channel_id = call_id.as_deref().and_then(|id| {
        shared
            .local_resource_owners
            .get(crate::surface::ApiSurface::OpenAi, call_resource_type, id)
            .map(|owner| owner.channel_id)
    });
    if call_id.is_some() && owner_channel_id.is_none() {
        let _ = send_native_duplex_error(
            &mut client_sender,
            kind,
            "resource_owner_not_found",
            "the realtime call owner is unknown; create a new call before attaching a sideband",
        )
        .await;
        return;
    }
    let config = shared.config_snapshot();
    let local = select_native_duplex_channel(
        &shared,
        &config,
        &client_headers,
        kind,
        kind.route_path(),
        &model,
        owner_channel_id.as_deref(),
    );
    let allow_local_fallback = local.is_ok();
    if matches!(kind, NativeDuplexKind::OpenAiRealtime) && call_id.is_none()
        && should_use_platform_native(&shared, &config, &client_headers, local.as_ref().ok())
    {
        match connect_platform_duplex(&shared, &client_headers, Some((kind.route_path(), &raw_query))).await {
            Ok((session, _, _)) => {
                if !relay_platform_native(&mut client_sender, &mut client_receiver, session,
                    allow_local_fallback).await {
                    return;
                }
            }
            Err(error) if allow_local_fallback && crate::supplier::platform_duplex_error_is_safe_to_replay(&error) => {}
            Err(_) => {
                let _ = send_native_duplex_error(&mut client_sender, kind, "platform_realtime_unavailable", "the platform realtime session could not be opened").await;
                return;
            }
        }
    }
    let (channel, _capacity) = match local.and_then(|channel| native_duplex_admission(channel, kind)) {
        Ok(admitted) => admitted,
        Err((code, message)) => {
            let _ = send_native_duplex_error(
                &mut client_sender,
                kind,
                code,
                &message,
            )
            .await;
            return;
        }
    };
    let upstream_request = match native_duplex_upstream_request(
        &channel,
        kind,
        kind.route_path(),
        &raw_query,
        &client_headers,
    ) {
        Ok(request) => request,
        Err(_) => {
            let _ = send_native_duplex_error(
                &mut client_sender,
                kind,
                "upstream_configuration_invalid",
                "the selected channel has an invalid OpenAI Realtime WebSocket target",
            )
            .await;
            return;
        }
    };
    let Some(upstream_socket) = connect_native_duplex_upstream(
        upstream_request,
        &mut client_sender,
        kind,
        &channel.id,
        &request_source,
    )
    .await
    else {
        return;
    };
    relay_native_duplex(
        client_sender,
        client_receiver,
        upstream_socket,
        None,
        kind,
        channel,
        model,
        shared,
        request_source,
    )
    .await;
}

async fn run_gemini_live_websocket_proxy(
    client_socket: warp::ws::WebSocket,
    raw_query: String,
    client_headers: warp::http::HeaderMap,
    shared: Arc<ProxyShared>,
    _activity_guard: crate::update_activity::UpdateActivityGuard,
) {
    let (mut client_sender, mut client_receiver) = client_socket.split();
    let request_source = websocket_request_source(&client_headers);
    let first = match tokio::time::timeout(
        DUPLEX_WEBSOCKET_FIRST_FRAME_TIMEOUT,
        client_receiver.next(),
    )
    .await
    {
        Ok(Some(Ok(message))) => message,
        Ok(Some(Err(_))) | Ok(None) => return,
        Err(_) => {
            let _ = send_native_duplex_error(
                &mut client_sender,
                NativeDuplexKind::GeminiLive,
                "first_frame_timeout",
                "the first Live API setup frame was not received within 30 seconds",
            )
            .await;
            return;
        }
    };
    let (model, resumption_handle) = match parse_gemini_live_setup(&first) {
        Ok(setup) => setup,
        Err((code, message)) => {
            let _ = send_native_duplex_error(
                &mut client_sender,
                NativeDuplexKind::GeminiLive,
                code,
                message,
            )
            .await;
            return;
        }
    };
    let owner_channel_id = resumption_handle.as_deref().and_then(|handle| {
        shared
            .local_resource_owners
            .get(
                crate::surface::ApiSurface::Gemini,
                "live_session",
                handle,
            )
            .map(|owner| owner.channel_id)
    });
    if resumption_handle.is_some() && owner_channel_id.is_none() {
        let _ = send_native_duplex_error(
            &mut client_sender,
            NativeDuplexKind::GeminiLive,
            "resource_owner_not_found",
            "the Live session owner is unknown; start a new session without a resumption handle",
        )
        .await;
        return;
    }
    let config = shared.config_snapshot();
    let local = select_native_duplex_channel(
        &shared,
        &config,
        &client_headers,
        NativeDuplexKind::GeminiLive,
        NativeDuplexKind::GeminiLive.route_path(),
        &model,
        owner_channel_id.as_deref(),
    );
    let allow_local_fallback = local.is_ok();
    if resumption_handle.is_none() && should_use_platform_native(&shared, &config, &client_headers, local.as_ref().ok()) {
        let mut query_url = reqwest::Url::parse("http://localhost/").ok();
        if let Some(url) = query_url.as_mut() {
            let query = remove_websocket_query_parameter(&raw_query, "key");
            url.set_query((!query.is_empty()).then_some(query.as_str()));
            url.query_pairs_mut().append_pair("model", &model);
            match connect_platform_duplex(&shared, &client_headers, Some((NativeDuplexKind::GeminiLive.route_path(), url.query().unwrap_or_default()))).await {
                Ok((session, _, _)) => {
                    if !relay_platform_native_with_first(&mut client_sender, &mut client_receiver, session, Some(&first),
                        allow_local_fallback).await {
                        return;
                    }
                }
                Err(error) if allow_local_fallback && crate::supplier::platform_duplex_error_is_safe_to_replay(&error) => {}
                Err(_) => {
                    let _ = send_native_duplex_error(&mut client_sender, NativeDuplexKind::GeminiLive, "platform_realtime_unavailable", "the platform Live session could not be opened").await;
                    return;
                }
            }
        }
    }
    let (channel, _capacity) = match local.and_then(|channel| native_duplex_admission(channel, NativeDuplexKind::GeminiLive)) {
        Ok(admitted) => admitted,
        Err((code, message)) => {
            let _ = send_native_duplex_error(
                &mut client_sender,
                NativeDuplexKind::GeminiLive,
                code,
                &message,
            )
            .await;
            return;
        }
    };
    let upstream_request = match native_duplex_upstream_request(
        &channel,
        NativeDuplexKind::GeminiLive,
        NativeDuplexKind::GeminiLive.route_path(),
        &raw_query,
        &client_headers,
    ) {
        Ok(request) => request,
        Err(_) => {
            let _ = send_native_duplex_error(
                &mut client_sender,
                NativeDuplexKind::GeminiLive,
                "upstream_configuration_invalid",
                "the selected channel has an invalid Gemini Live WebSocket target",
            )
            .await;
            return;
        }
    };
    let Some(upstream_socket) = connect_native_duplex_upstream(
        upstream_request,
        &mut client_sender,
        NativeDuplexKind::GeminiLive,
        &channel.id,
        &request_source,
    )
    .await
    else {
        return;
    };
    relay_native_duplex(
        client_sender,
        client_receiver,
        upstream_socket,
        Some(warp_message_to_tungstenite(first)),
        NativeDuplexKind::GeminiLive,
        channel,
        model,
        shared,
        request_source,
    )
    .await;
}

fn parse_gemini_live_setup(
    message: &warp::ws::Message,
) -> std::result::Result<(String, Option<String>), (&'static str, &'static str)> {
    let text = if message.is_text() || message.is_binary() {
        std::str::from_utf8(message.as_bytes()).map_err(|_| {
            (
                "invalid_websocket_event",
                "the Live API setup frame must contain UTF-8 JSON",
            )
        })?
    } else {
        return Err((
            "invalid_websocket_event",
            "the first Live API frame must be setup JSON",
        ));
    };
    let value = serde_json::from_str::<serde_json::Value>(text).map_err(|_| {
        (
            "invalid_websocket_event",
            "the Live API setup frame must contain valid JSON",
        )
    })?;
    let setup = value.get("setup").and_then(serde_json::Value::as_object).ok_or((
        "invalid_websocket_event",
        "the first Live API frame must contain exactly one setup message",
    ))?;
    if value.as_object().is_none_or(|object| object.len() != 1) {
        return Err((
            "invalid_websocket_event",
            "the first Live API frame must contain exactly one setup message",
        ));
    }
    let model = setup
        .get("model")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or((
            "model_required",
            "the Live API setup message must include a model",
        ))?
        .strip_prefix("models/")
        .unwrap_or_else(|| {
            setup
                .get("model")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .trim()
        })
        .to_string();
    let resumption_handle = setup
        .get("sessionResumption")
        .or_else(|| setup.get("session_resumption"))
        .and_then(|value| value.get("handle"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    Ok((model, resumption_handle))
}

/// A live duplex session is one active request on its channel for its whole
/// lifetime. Admit it only after a platform session was ruled out.
fn native_duplex_admission(
    channel: ChannelConfig,
    kind: NativeDuplexKind,
) -> std::result::Result<
    (ChannelConfig, crate::channel_concurrency::Guard),
    (&'static str, std::borrow::Cow<'static, str>),
> {
    let guard = crate::channel_executor::enter_channel_capacity(&channel, kind.operation())
        .map_err(|_| {
            (
                "concurrency_full",
                std::borrow::Cow::Borrowed("channel concurrency limit reached locally"),
            )
        })?;
    Ok((channel, guard))
}

fn select_native_duplex_channel(
    shared: &ProxyShared,
    config: &ClientConfig,
    headers: &warp::http::HeaderMap,
    kind: NativeDuplexKind,
    route_path: &str,
    model: &str,
    owner_channel_id: Option<&str>,
) -> std::result::Result<ChannelConfig, (&'static str, std::borrow::Cow<'static, str>)> {
    use std::borrow::Cow;

    // Sidebands, resumptions and translations can go straight to local
    // admission without ever opening a platform session.
    if request_skips_local(headers) {
        return Err((
            "local_route_excluded",
            Cow::Borrowed("this request excludes local channels"),
        ));
    }
    let ready_channel_ids = shared.ready_local_channel_ids();
    let route = crate::surface::resolve_api_route(
        "GET",
        route_path,
        true,
    )
    .ok_or((
        "native_duplex_route_unavailable",
        Cow::Borrowed("the native duplex route is not available in this client build"),
    ))?;

    let mut prices = RouteBlockTracker::new(config, "realtime");
    let price_error = |message| ("input_price_limit_exceeded", Cow::Owned(message));
    if let Some(owner_channel_id) = owner_channel_id {
        let selected = local_channels(config).find(|channel| {
            if channel.id != owner_channel_id
                || !ready_channel_ids.contains(&channel.id)
                || (!model.is_empty() && !channel_supports_model(channel, model))
            {
                return false;
            }
            match crate::channel_executor::execution_kind_for_source(channel.source_driver()) {
                Ok(crate::source_driver::ExecutionKind::OpenAiSubscription)
                    if matches!(kind, NativeDuplexKind::OpenAiLiveConnect | NativeDuplexKind::OpenAiLive) =>
                {
                    true
                }
                Ok(crate::source_driver::ExecutionKind::HttpSurface) => {
                    crate::channel_surface::channel_surface_target(
                        channel,
                        route.surface,
                        route.protocol,
                        true,
                    )
                    .is_some_and(|target| target.surface == route.surface)
                }
                _ => false,
            }
        });
        if let Some(channel) = selected
            && !prices.allows_local(channel, model)
            && let Some(message) = prices.rejection_message(model)
        {
            return Err(price_error(message));
        }
        return selected.cloned().ok_or((
            "resource_owner_unavailable",
            Cow::Borrowed("the channel that owns this resumable session is unavailable"),
        ));
    }

    let selection_body = if model.is_empty() {
        Vec::new()
    } else {
        serde_json::to_vec(&serde_json::json!({"model": model})).unwrap_or_default()
    };
    let mut eligible = |channel: &ChannelConfig| {
        ready_channel_ids.contains(&channel.id) && prices.allows_local(channel, model)
    };
    let live = matches!(kind, NativeDuplexKind::OpenAiLiveConnect);
    let channel = if live {
        // GPT-Live entitlement is separate from the subscription's Responses list.
        select_openai_realtime_call_channel_where(config, model, &mut eligible)
    } else {
        select_direct_http_surface_channel_where(
            config, kind.surface(), route_path, &selection_body, true, &mut eligible,
        )
    };
    if let Some(channel) = channel {
        return Ok(channel.clone());
    }
    if let Some(message) = prices.rejection_message(model) {
        return Err(price_error(message));
    }
    Err(("no_local_api_channel", Cow::Borrowed(if live {
        "no ready channel can execute this Codex Live session"
    } else {
        "no ready verified native API-credential channel can execute this WebSocket operation"
    })))
}

fn native_duplex_upstream_request(
    channel: &ChannelConfig,
    kind: NativeDuplexKind,
    route_path: &str,
    raw_query: &str,
    client_headers: &warp::http::HeaderMap,
) -> Result<tokio_tungstenite::tungstenite::http::Request<()>> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let route = crate::surface::resolve_api_route(
        "GET",
        route_path,
        true,
    )
    .ok_or_else(|| anyhow!("native duplex route is unavailable in this client build"))?;
    let target = crate::channel_surface::channel_surface_target(
        channel,
        route.surface,
        route.protocol,
        true,
    )
    .ok_or_else(|| anyhow!("channel has no verified native WebSocket surface"))?;
    let http_url = match kind {
        NativeDuplexKind::OpenAiRealtime
        | NativeDuplexKind::OpenAiLiveConnect
        | NativeDuplexKind::OpenAiLive
        | NativeDuplexKind::OpenAiRealtimeTranslation => {
            crate::supplier::join_upstream_url(&target.base_url, route_path)
        }
        NativeDuplexKind::GeminiLive => {
            let base = reqwest::Url::parse(target.base_url.trim())?;
            let host = base
                .host_str()
                .ok_or_else(|| anyhow!("Gemini Live upstream has no host"))?;
            let mut authority = host.to_string();
            if let Some(port) = base.port() {
                authority.push(':');
                authority.push_str(&port.to_string());
            }
            format!(
                "{}://{authority}/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent",
                base.scheme()
            )
        }
    };
    let mut url = reqwest::Url::parse(&http_url)?;
    let websocket_scheme = match url.scheme() {
        "http" => "ws",
        "https" => "wss",
        _ => return Err(anyhow!("native WebSocket requires an HTTP(S) API base URL")),
    };
    url.set_scheme(websocket_scheme)
        .map_err(|_| anyhow!("cannot convert API base URL to WebSocket"))?;
    let query = match kind {
        NativeDuplexKind::OpenAiRealtime
        | NativeDuplexKind::OpenAiLiveConnect
        | NativeDuplexKind::OpenAiLive
        | NativeDuplexKind::OpenAiRealtimeTranslation => {
            raw_query.to_string()
        }
        NativeDuplexKind::GeminiLive => remove_websocket_query_parameter(raw_query, "key"),
    };
    url.set_query((!query.is_empty()).then_some(query.as_str()));
    if matches!(kind, NativeDuplexKind::GeminiLive)
        && target.auth_scheme == "x_goog_api_key"
        && !channel.upstream_api_key.trim().is_empty()
    {
        url.query_pairs_mut()
            .append_pair("key", channel.upstream_api_key.trim());
    }
    let mut request = url.as_str().into_client_request()?;
    request.extensions_mut().insert(crate::http_client::ChannelProxy(channel.v2.use_system_proxy));
    copy_safe_websocket_headers(request.headers_mut(), client_headers);
    if !(matches!(kind, NativeDuplexKind::GeminiLive)
        && target.auth_scheme == "x_goog_api_key")
    {
        let mut auth_headers = reqwest::header::HeaderMap::new();
        crate::channel_executor::apply_upstream_auth(
            &mut auth_headers,
            channel,
            &target,
            true,
        )?;
        for (name, value) in auth_headers {
            if let Some(name) = name {
                request.headers_mut().insert(name, value);
            }
        }
    }
    Ok(request)
}

fn copy_safe_websocket_headers(
    destination: &mut tokio_tungstenite::tungstenite::http::HeaderMap,
    source: &warp::http::HeaderMap,
) {
    for (name, value) in source {
        let lower = name.as_str().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "authorization"
                | "host"
                | "connection"
                | "upgrade"
                | "proxy-authorization"
                | "api-key"
                | "x-api-key"
                | "x-goog-api-key"
                | "cookie"
                | "sec-websocket-key"
                | "sec-websocket-version"
                | "sec-websocket-extensions"
                | "sec-websocket-protocol"
        ) || lower.starts_with("x-const-")
        {
            continue;
        }
        destination.append(name, value.clone());
    }
}

async fn connect_native_duplex_upstream(
    request: tokio_tungstenite::tungstenite::http::Request<()>,
    client_sender: &mut futures_util::stream::SplitSink<warp::ws::WebSocket, warp::ws::Message>,
    kind: NativeDuplexKind,
    channel_id: &str,
    request_source: &str,
) -> Option<ResponsesUpstreamSocket> {
    let websocket_config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(DUPLEX_WEBSOCKET_MAX_MESSAGE_BYTES))
        .max_frame_size(Some(DUPLEX_WEBSOCKET_MAX_MESSAGE_BYTES));
    match bounded_websocket_connect(
        connect_registry_channel_websocket(request, websocket_config),
        WEBSOCKET_UPSTREAM_CONNECT_TIMEOUT,
    )
    .await
    {
        Some(Ok(connection)) => Some(connection),
        result => {
            let (code, message, status, error_kind, provider_request_id) = match result {
                None => (
                    "upstream_connection_timeout",
                    "the selected WebSocket upstream did not connect within 20 seconds",
                    504,
                    "upstream_websocket_connect_timeout".to_string(),
                    None,
                ),
                Some(Err(error)) => {
                    let metadata = responses_websocket_connect_error_metadata(&anyhow!(error));
                    let error_kind = responses_websocket_connect_error_kind(&metadata).to_string();
                    (
                        "upstream_connection_failed",
                        "the selected WebSocket upstream could not be reached",
                        metadata.status,
                        error_kind,
                        metadata.provider_request_id,
                    )
                }
                Some(Ok(_)) => unreachable!("successful WebSocket connection handled above"),
            };
            log::warn!(
                "[const-api][websocket] upstream connect failed code={} operation={} channel_id={} request_source={} status={} error_kind={} provider_request_id={}",
                code,
                kind.operation().as_str(),
                channel_id,
                request_source,
                status,
                error_kind,
                provider_request_id.as_deref().unwrap_or("-"),
            );
            let _ = send_native_duplex_error(client_sender, kind, code, message).await;
            None
        }
    }
}

async fn relay_native_duplex(
    mut client_sender: futures_util::stream::SplitSink<warp::ws::WebSocket, warp::ws::Message>,
    mut client_receiver: futures_util::stream::SplitStream<warp::ws::WebSocket>,
    upstream_socket: ResponsesUpstreamSocket,
    first_message: Option<tokio_tungstenite::tungstenite::Message>,
    kind: NativeDuplexKind,
    channel: ChannelConfig,
    route_model: String,
    shared: Arc<ProxyShared>,
    request_source: String,
) {
    let mut upstream_diagnostics = UpstreamWebsocketLease::open(
        kind.operation().as_str(),
        channel.id.clone(),
        request_source,
    );
    upstream_diagnostics.mark_turn();
    let (mut upstream_sender, mut upstream_receiver) = upstream_socket.split();
    if let Some(first_message) = first_message {
        if upstream_sender.send(first_message).await.is_err() {
            let _ = send_native_duplex_error(
                &mut client_sender,
                kind,
                "upstream_connection_failed",
                "the first WebSocket frame could not be sent upstream",
            )
            .await;
            upstream_diagnostics.set_close_reason("first_frame_send_failed");
            close_upstream_websocket_sender(&mut upstream_sender).await;
            return;
        }
    }

    loop {
        tokio::select! {
            _ = crate::update_activity::wait_for_update_drain() => {
                let _ = client_sender
                    .send(warp::ws::Message::close_with(1012u16, "client update"))
                    .await;
                let _ = upstream_sender
                    .send(tokio_tungstenite::tungstenite::Message::Close(Some(
                        tokio_tungstenite::tungstenite::protocol::CloseFrame {
                            code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Restart,
                            reason: "client update".into(),
                        },
                    )))
                    .await;
                upstream_diagnostics.set_close_reason("client_update");
                break;
            }
            client_message = client_receiver.next() => {
                let Some(client_message) = client_message else {
                    close_upstream_websocket_sender(&mut upstream_sender).await;
                    upstream_diagnostics.set_close_reason("downstream_closed");
                    break;
                };
                let Ok(client_message) = client_message else {
                    close_upstream_websocket_sender(&mut upstream_sender).await;
                    upstream_diagnostics.set_close_reason("downstream_read_error");
                    break;
                };
                let closes = client_message.is_close();
                if upstream_sender
                    .send(warp_message_to_tungstenite(client_message))
                    .await
                    .is_err()
                {
                    upstream_diagnostics.set_close_reason("upstream_send_failed");
                    break;
                }
                if closes {
                    close_client_websocket_sender(&mut client_sender).await;
                    upstream_diagnostics.set_close_reason("downstream_close");
                    break;
                }
            }
            upstream_message = upstream_receiver.next() => {
                let Some(upstream_message) = upstream_message else {
                    close_client_websocket_sender(&mut client_sender).await;
                    upstream_diagnostics.set_close_reason("upstream_eof");
                    break;
                };
                let Ok(upstream_message) = upstream_message else {
                    close_client_websocket_sender(&mut client_sender).await;
                    upstream_diagnostics.set_close_reason("upstream_read_error");
                    break;
                };
                if let tokio_tungstenite::tungstenite::Message::Text(text) = &upstream_message {
                    if matches!(kind, NativeDuplexKind::OpenAiLiveConnect | NativeDuplexKind::OpenAiLive)
                        && crate::channel_executor::execution_kind_for_source(
                            channel.source_driver(),
                        )
                        .is_ok_and(|execution| {
                            execution == crate::source_driver::ExecutionKind::OpenAiSubscription
                        })
                    {
                        crate::detection::observe_openai_subscription_response_event(
                            &channel,
                            text.as_ref(),
                        );
                    }
                    let owners = native_duplex_resource_owners(
                        kind,
                        text.as_ref(),
                        &channel.id,
                        &route_model,
                    );
                    if !owners.is_empty() {
                        if let Err(error) = shared.local_resource_owners.bind_many(owners).await {
                            log::warn!(
                                "[const-api][resource-owner] duplex bind failed code=local_resource_owner_duplex_bind_failed operation={} error={error}",
                                kind.operation().as_str()
                            );
                        }
                    }
                }
                let closes = upstream_message.is_close();
                if let Some(client_message) = tungstenite_message_to_warp(upstream_message) {
                    if client_sender.send(client_message).await.is_err() {
                        close_upstream_websocket_sender(&mut upstream_sender).await;
                        upstream_diagnostics.set_close_reason("downstream_send_failed");
                        break;
                    }
                }
                if closes {
                    close_upstream_websocket_sender(&mut upstream_sender).await;
                    upstream_diagnostics.set_close_reason("upstream_close_frame");
                    break;
                }
            }
        }
    }
    close_upstream_websocket_sender(&mut upstream_sender).await;
}

fn warp_message_to_tungstenite(
    message: warp::ws::Message,
) -> tokio_tungstenite::tungstenite::Message {
    if message.is_text() {
        tokio_tungstenite::tungstenite::Message::Text(
            message.to_str().unwrap_or_default().to_string().into(),
        )
    } else if message.is_binary() {
        tokio_tungstenite::tungstenite::Message::Binary(message.as_bytes().to_vec().into())
    } else if message.is_ping() {
        tokio_tungstenite::tungstenite::Message::Ping(message.as_bytes().to_vec().into())
    } else if message.is_pong() {
        tokio_tungstenite::tungstenite::Message::Pong(message.as_bytes().to_vec().into())
    } else {
        tokio_tungstenite::tungstenite::Message::Close(message.close_frame().map(|frame| {
            tokio_tungstenite::tungstenite::protocol::CloseFrame {
                code: frame.0.into(),
                reason: frame.1.to_string().into(),
            }
        }))
    }
}

fn tungstenite_message_to_warp(
    message: tokio_tungstenite::tungstenite::Message,
) -> Option<warp::ws::Message> {
    match message {
        tokio_tungstenite::tungstenite::Message::Text(text) => {
            Some(warp::ws::Message::text(text.to_string()))
        }
        tokio_tungstenite::tungstenite::Message::Binary(bytes) => {
            Some(warp::ws::Message::binary(bytes))
        }
        tokio_tungstenite::tungstenite::Message::Ping(bytes) => {
            Some(warp::ws::Message::ping(bytes))
        }
        tokio_tungstenite::tungstenite::Message::Pong(bytes) => {
            Some(warp::ws::Message::pong(bytes))
        }
        tokio_tungstenite::tungstenite::Message::Close(frame) => Some(
            frame
                .map(|frame| {
                    warp::ws::Message::close_with(
                        u16::from(frame.code),
                        frame.reason.to_string(),
                    )
                })
                .unwrap_or_else(warp::ws::Message::close),
        ),
        tokio_tungstenite::tungstenite::Message::Frame(_) => None,
    }
}

fn native_duplex_resource_owners(
    kind: NativeDuplexKind,
    text: &str,
    channel_id: &str,
    route_model: &str,
) -> Vec<LocalResourceOwner> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return Vec::new();
    };
    let resources = match kind {
        NativeDuplexKind::OpenAiRealtime
        | NativeDuplexKind::OpenAiLiveConnect
        | NativeDuplexKind::OpenAiLive
        | NativeDuplexKind::OpenAiRealtimeTranslation => value
            .pointer("/session/id")
            .and_then(local_resource_id_from_json)
            .map(|id| {
                let resource_type = if matches!(kind, NativeDuplexKind::OpenAiRealtimeTranslation)
                {
                    "realtime_translation_session"
                } else {
                    "realtime_session"
                };
                vec![(resource_type, id)]
            })
            .unwrap_or_default(),
        NativeDuplexKind::GeminiLive => value
            .pointer("/sessionResumptionUpdate/newHandle")
            .or_else(|| value.pointer("/session_resumption_update/new_handle"))
            .and_then(local_resource_id_from_json)
            .map(|id| vec![("live_session", id)])
            .unwrap_or_default(),
    };
    resources
        .into_iter()
        .filter_map(|(resource_type, resource_id)| {
            local_resource_owner_from_identity(
                kind.surface(),
                resource_type,
                resource_id,
                channel_id,
                route_model,
            )
        })
        .collect()
}

async fn send_native_duplex_error(
    sender: &mut futures_util::stream::SplitSink<warp::ws::WebSocket, warp::ws::Message>,
    kind: NativeDuplexKind,
    code: &str,
    message: &str,
) -> std::result::Result<(), warp::Error> {
    let value = match kind {
        NativeDuplexKind::OpenAiRealtime
        | NativeDuplexKind::OpenAiLiveConnect
        | NativeDuplexKind::OpenAiLive
        | NativeDuplexKind::OpenAiRealtimeTranslation => serde_json::json!({
            "type": "error",
            "error": {
                "type": "invalid_request_error",
                "code": code,
                "message": message
            }
        }),
        NativeDuplexKind::GeminiLive => serde_json::json!({
            "error": {
                "code": 400,
                "status": "INVALID_ARGUMENT",
                "message": message,
                "details": [{"reason": code}]
            }
        }),
    };
    sender
        .send(warp::ws::Message::text(value.to_string()))
        .await
}

fn websocket_query_parameter(raw_query: &str, name: &str) -> Option<String> {
    reqwest::Url::parse(&format!("http://localhost/?{raw_query}"))
        .ok()?
        .query_pairs()
        .find_map(|(candidate, value)| (candidate == name).then(|| value.into_owned()))
}

fn remove_websocket_query_parameter(raw_query: &str, name: &str) -> String {
    raw_query
        .split('&')
        .filter(|segment| segment.split_once('=').map_or(*segment, |pair| pair.0) != name)
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>()
        .join("&")
}

fn client_response_create_text(
    message: &warp::ws::Message,
) -> std::result::Result<&str, (&'static str, &'static str)> {
    if message.is_text() {
        return message.to_str().map_err(|_| {
            (
                "invalid_websocket_event",
                "response.create frames must contain UTF-8 JSON",
            )
        });
    }
    if message.is_binary() {
        return std::str::from_utf8(message.as_bytes()).map_err(|_| {
            (
                "invalid_websocket_event",
                "response.create frames must contain UTF-8 JSON",
            )
        });
    }
    Err((
        "invalid_websocket_event",
        "the first WebSocket frame must be response.create JSON",
    ))
}

fn is_responses_interrupt_frame(text: &str) -> bool {
    #[derive(serde::Deserialize)]
    struct Event<'a> {
        #[serde(rename = "type")]
        kind: &'a str,
    }
    serde_json::from_str::<Event<'_>>(text)
        .is_ok_and(|event| event.kind == "response.interrupt")
}

fn validate_response_create_frame(
    text: &str,
) -> std::result::Result<serde_json::Value, (&'static str, &'static str)> {
    let value = serde_json::from_str::<serde_json::Value>(text).map_err(|_| {
        (
            "invalid_websocket_event",
            "response.create frames must contain valid JSON",
        )
    })?;
    if value.get("type").and_then(serde_json::Value::as_str) != Some("response.create") {
        return Err((
            "invalid_websocket_event",
            "the client event type must be response.create",
        ));
    }
    if value
        .get("stream")
        .is_some_and(|stream| stream.as_bool() != Some(true))
    {
        return Err((
            "transport_field_not_supported",
            "Responses WebSocket requests must stream",
        ));
    }
    if value
        .get("background")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        return Err((
            "transport_field_not_supported",
            "background is not supported in WebSocket mode",
        ));
    }
    Ok(value)
}

#[derive(Default)]
struct ResponsesWebsocketBridgeState {
    history: Vec<serde_json::Value>,
    last_response_id: Option<String>,
}

enum ResponsesWebsocketBridgeRequest {
    Warmup { response_id: String },
    Http {
        body: bytes::Bytes,
        submitted_input: Vec<serde_json::Value>,
        reusable_history: bool,
    },
}

impl ResponsesWebsocketBridgeState {
    fn prepare(
        &mut self,
        mut frame: serde_json::Value,
    ) -> std::result::Result<ResponsesWebsocketBridgeRequest, (&'static str, &'static str)> {
        let input = responses_websocket_input_items(frame.get_mut("input").map(serde_json::Value::take))?;
        if frame.get("generate").and_then(serde_json::Value::as_bool) == Some(false) {
            let response_id = format!("resp_const_warmup_{:032x}", rand::random::<u128>());
            self.history = input;
            self.last_response_id = Some(response_id.clone());
            return Ok(ResponsesWebsocketBridgeRequest::Warmup { response_id });
        }

        let object = frame.as_object_mut().ok_or((
            "invalid_websocket_event",
            "response.create frames must contain a JSON object",
        ))?;
        object.remove("type");
        object.remove("generate");
        object.remove("stream_id");
        object.insert("stream".to_string(), serde_json::Value::Bool(true));

        let previous = object
            .get("previous_response_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        // A server-side conversation may contain tool calls we have never seen.
        // Do not validate or later replay its partial local history as complete.
        let has_conversation = object
            .get("conversation")
            .is_some_and(|value| !value.is_null());
        let expands_previous = !has_conversation
            && previous.is_some()
            && previous == self.last_response_id.as_deref();
        let self_contained = !has_conversation && (previous.is_none() || expands_previous);
        let submitted_input = if expands_previous {
            object.remove("previous_response_id");
            let mut merged = self.history.clone();
            merged.extend(input);
            merged
        } else {
            input
        };
        if self_contained && responses_websocket_has_orphaned_tool_output(&submitted_input) {
            return Err((
                "invalid_websocket_continuation",
                "the Responses WebSocket HTTP bridge cannot send a tool output without its preceding tool call",
            ));
        }
        object.insert(
            "input".to_string(),
            serde_json::Value::Array(submitted_input),
        );
        let body = serde_json::to_vec(&frame).map_err(|_| {
            (
                "invalid_websocket_event",
                "response.create could not be encoded for the HTTP fallback",
            )
        })?;
        if body.len() > RESPONSES_WEBSOCKET_MAX_MESSAGE_BYTES {
            return Err(("payload_too_large", "The expanded Responses request exceeds the message limit."));
        }
        let serde_json::Value::Array(submitted_input) = frame["input"].take() else { unreachable!() };
        Ok(ResponsesWebsocketBridgeRequest::Http {
            body: bytes::Bytes::from(body),
            submitted_input,
            reusable_history: self_contained,
        })
    }

    fn commit(
        &mut self,
        submitted_input: Vec<serde_json::Value>,
        reusable_history: bool,
        capture: ResponsesWebsocketBridgeCapture,
    ) {
        if !capture.completed {
            // A failed follow-up did not replace the last completed turn.
            return;
        }
        if !reusable_history || capture.stored {
            self.history.clear();
            self.last_response_id = None;
            return;
        }
        let Some(response_id) = capture.response_id.clone() else {
            self.history.clear();
            self.last_response_id = None;
            return;
        };
        self.history = submitted_input;
        self.history.extend(capture.into_output());
        self.last_response_id = Some(response_id);
    }
}

fn responses_websocket_has_orphaned_tool_output(input: &[serde_json::Value]) -> bool {
    let mut calls = std::collections::HashSet::new();
    for item in input {
        let (family, is_call) = match item.get("type").and_then(serde_json::Value::as_str) {
            Some("function_call" | "local_shell_call") => ("function", true),
            Some("function_call_output") => ("function", false),
            Some("custom_tool_call") => ("custom", true),
            Some("custom_tool_call_output") => ("custom", false),
            Some("shell_call") => ("shell", true),
            Some("shell_call_output") => ("shell", false),
            Some("computer_call") => ("computer", true),
            Some("computer_call_output") => ("computer", false),
            Some("apply_patch_call") => ("apply_patch", true),
            Some("apply_patch_call_output") => ("apply_patch", false),
            Some("tool_search_call") => ("tool_search", true),
            Some("tool_search_output")
                if item.get("execution").and_then(serde_json::Value::as_str) != Some("server") =>
            {
                ("tool_search", false)
            }
            // Future extension items belong to the upstream protocol, not the
            // Codex-specific continuation validator used by subscription replay.
            _ => continue,
        };
        let call_id = item
            .get("call_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        match (is_call, call_id) {
            (true, Some(call_id)) => {
                calls.insert((family, call_id));
            }
            (false, Some(call_id)) if !calls.contains(&(family, call_id)) => return true,
            (false, None) => {
                // Retain the existing legacy named-function-output allowance.
                if family != "function"
                    || !item
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|name| !name.trim().is_empty())
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn responses_websocket_input_items(
    input: Option<serde_json::Value>,
) -> std::result::Result<Vec<serde_json::Value>, (&'static str, &'static str)> {
    match input {
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        Some(serde_json::Value::Array(items)) => Ok(items),
        Some(serde_json::Value::String(text)) => Ok(vec![serde_json::json!({
            "role": "user",
            "content": text,
        })]),
        Some(_) => Err((
            "invalid_websocket_event",
            "Responses WebSocket input must be a string or an array",
        )),
    }
}

fn responses_websocket_bridge_output_items_match(
    left: &serde_json::Value,
    right: &serde_json::Value,
) -> bool {
    if left == right {
        return true;
    }
    if left.get("type").and_then(serde_json::Value::as_str)
        != right.get("type").and_then(serde_json::Value::as_str)
    {
        return false;
    }
    ["id", "call_id"].into_iter().any(|field| {
        let left = left
            .get(field)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let right = right
            .get(field)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        left.is_some() && left == right
    })
}

#[derive(Default)]
struct ResponsesWebsocketBridgeCapture {
    response_id: Option<String>,
    indexed_output: std::collections::BTreeMap<u64, serde_json::Value>,
    unindexed_output: Vec<serde_json::Value>,
    completed: bool,
    stored: bool,
    terminal: bool,
}

impl ResponsesWebsocketBridgeCapture {
    fn observe(&mut self, event: &serde_json::Value) {
        let event_type = event.get("type").and_then(serde_json::Value::as_str);
        self.terminal |= matches!(
            event_type,
            Some(
                "response.completed"
                    | "response.incomplete"
                    | "response.failed"
                    | "response.cancelled"
                    | "error"
            )
        );
        match event_type {
            Some("response.created") => {
                if let Some(response_id) = responses_websocket_response_id(event) {
                    self.response_id = Some(response_id.to_string());
                }
            }
            Some("response.output_item.done") => {
                if let Some(item) = event.get("item").cloned() {
                    if let Some(index) = event
                        .get("output_index")
                        .and_then(serde_json::Value::as_u64)
                    {
                        self.indexed_output.insert(index, item);
                    } else if !self.unindexed_output.iter().any(|existing| {
                        responses_websocket_bridge_output_items_match(existing, &item)
                    }) {
                        self.unindexed_output.push(item);
                    }
                }
            }
            Some("response.completed") => {
                self.completed = true;
                self.stored = event.pointer("/response/store").and_then(serde_json::Value::as_bool) == Some(true);
                if let Some(response_id) = responses_websocket_response_id(event) {
                    self.response_id = Some(response_id.to_string());
                }
                if let Some(output) = event
                    .pointer("/response/output")
                    .and_then(serde_json::Value::as_array)
                    .filter(|output| !output.is_empty())
                {
                    for (index, item) in output.iter().cloned().enumerate() {
                        if let Ok(index) = u64::try_from(index) {
                            self.indexed_output.insert(index, item);
                        } else if !self.unindexed_output.iter().any(|existing| {
                            responses_websocket_bridge_output_items_match(existing, &item)
                        }) {
                            self.unindexed_output.push(item);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn into_output(self) -> Vec<serde_json::Value> {
        let mut output = self.indexed_output.into_values().collect::<Vec<_>>();
        for item in self.unindexed_output {
            if !output.iter().any(|existing| {
                responses_websocket_bridge_output_items_match(existing, &item)
            }) {
                output.push(item);
            }
        }
        output
    }
}

fn responses_websocket_response_id(event: &serde_json::Value) -> Option<&str> {
    event
        .pointer("/response/id")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn responses_websocket_warmup_events(id: &str) -> [serde_json::Value; 2] {
    [
        serde_json::json!({"type":"response.created","response":{"id":id,"status":"in_progress","output":[]}}),
        serde_json::json!({"type":"response.completed","response":{"id":id,"status":"completed","output":[]}}),
    ]
}

struct ResponsesWebsocketBridgeEvent {
    value: serde_json::Value,
    text: String,
}

impl From<serde_json::Value> for ResponsesWebsocketBridgeEvent {
    fn from(value: serde_json::Value) -> Self {
        Self { text: value.to_string(), value }
    }
}

impl ResponsesWebsocketBridgeEvent {
    fn from_sse(frame: crate::protocol::stream::SseFrame) -> Result<Option<Self>> {
        if matches!(frame.data.trim(), "" | "[DONE]") {
            return Ok(None);
        }
        let mut value: serde_json::Value = serde_json::from_str(&frame.data)?;
        if value.get("type").is_none()
            && let Some(name) = frame.event.as_deref().map(str::trim).filter(|name| !name.is_empty())
            && let Some(object) = value.as_object_mut()
        {
            // WebSocket clients only receive the JSON, not the SSE event line.
            object.insert("type".into(), name.into());
            return Ok(Some(value.into()));
        }
        anyhow::ensure!(value["type"].is_string(), "upstream Responses event has no type");
        Ok(Some(Self { value, text: frame.data }))
    }
}

fn responses_websocket_buffered_terminal(mut response: serde_json::Value) -> Result<serde_json::Value> {
    let kind = match response["status"].as_str() {
        Some("completed") => "response.completed",
        Some("incomplete") => "response.incomplete",
        Some("failed") => "response.failed",
        Some("cancelled") => "response.cancelled",
        None if response["output"].is_array() => "response.completed",
        _ => anyhow::bail!("upstream returned an invalid buffered Responses result"),
    };
    if response["id"].as_str().is_none_or(str::is_empty) {
        response["id"] = crate::protocol::new_response_id().into();
    }
    Ok(serde_json::json!({"type":kind,"response":response}))
}

async fn run_responses_websocket_http_bridge(
    mut client_sender: futures_util::stream::SplitSink<warp::ws::WebSocket, warp::ws::Message>,
    mut client_receiver: ResponsesClientInput,
    client_headers: warp::http::HeaderMap,
    shared: Arc<ProxyShared>,
    first_value: serde_json::Value,
    first_activity_guard: Option<crate::update_activity::UpdateActivityGuard>,
) {
    let mut bridge = ResponsesWebsocketBridgeState::default();
    let mut bound_model: Option<String> = None;
    let mut next_request = Some(first_value);
    let mut first_activity_guard = first_activity_guard;
    loop {
        let mut value = if let Some(value) = next_request.take() {
            value
        } else {
            let message = tokio::select! {
                biased;
                _ = shared.wait_for_websocket_shutdown() => {
                    let _ = client_sender.send(warp::ws::Message::close_with(1012u16, "proxy stopped")).await;
                    return;
                }
                _ = crate::update_activity::wait_for_update_drain() => {
                    let _ = client_sender
                        .send(warp::ws::Message::close_with(1012u16, "client update"))
                        .await;
                    return;
                }
                message = client_receiver.next() => message,
            };
            let message = match message {
                Some(Ok(ResponsesClientFrame::Reply(reply))) => {
                    if client_sender.send(reply).await.is_err() { return; }
                    continue;
                }
                Some(Ok(ResponsesClientFrame::Forward(message))) => message,
                Some(Err(error)) => {
                    report_responses_websocket_read_error(&mut client_sender, &error).await;
                    return;
                }
                None => return,
            };
            if message.is_ping() {
                if client_sender
                    .send(warp::ws::Message::pong(message.as_bytes().to_vec()))
                    .await
                    .is_err()
                {
                    return;
                }
                continue;
            }
            if message.is_pong() {
                continue;
            }
            if message.is_close() {
                close_client_websocket_sender(&mut client_sender).await;
                return;
            }
            let text = match client_response_create_text(&message) {
                Ok(text) => text,
                Err((code, message)) => {
                    if send_responses_websocket_error(&mut client_sender, code, message)
                        .await
                        .is_err()
                    {
                        return;
                    }
                    continue;
                }
            };
            match validate_response_create_frame(text) {
                Ok(value) => value,
                Err((code, message)) => {
                    if send_responses_websocket_error(&mut client_sender, code, message)
                        .await
                        .is_err()
                    {
                        return;
                    }
                    continue;
                }
            }
        };

        let _turn_activity_guard = match first_activity_guard.take() {
            Some(activity_guard) => activity_guard,
            None => {
                let Some(activity_guard) = crate::update_activity::try_begin_proxy_request() else {
                    let _ = client_sender
                        .send(warp::ws::Message::close_with(1012u16, "client update"))
                        .await;
                    return;
                };
                activity_guard
            }
        };

        // Each bridged turn becomes an independent request. Inherit the
        // caller's selection, including when an upstream reports a model alias.
        let explicit_model = value["model"]
            .as_str()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(str::to_owned);
        if explicit_model.is_none() {
            let Some(model) = bound_model.as_deref() else {
                if send_responses_websocket_error(
                    &mut client_sender,
                    "model_required",
                    "response.create requires a model",
                )
                .await
                .is_err()
                {
                    return;
                }
                continue;
            };
            value["model"] = model.into();
        }
        let stream_id = ResponsesClientInput::requested_stream_id(&value);
        let request = match bridge.prepare(value) {
            Ok(request) => request,
            Err((code, message)) => {
                log::warn!(
                    "[const-api][websocket] HTTP bridge rejected response.create request_source={} code={} reason={}",
                    websocket_request_source(&client_headers),
                    code,
                    message,
                );
                if send_responses_websocket_error(&mut client_sender, code, message)
                    .await
                    .is_err()
                {
                    return;
                }
                continue;
            }
        };
        client_receiver.bind_stream(stream_id);
        let completed = match request {
            ResponsesWebsocketBridgeRequest::Warmup { response_id } => {
                client_receiver.observe_response_id(Some(&response_id));
                for event in responses_websocket_warmup_events(&response_id) {
                    if client_sender
                        .send(warp::ws::Message::text(event.to_string()))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                true
            }
            ResponsesWebsocketBridgeRequest::Http {
                body,
                submitted_input,
                reusable_history,
            } => {
                let config = shared.config_snapshot();
                let response = forward_with_failover_with_query_presence(
                    warp::http::Method::POST,
                    "/v1/responses",
                    "",
                    false,
                    responses_websocket_bridge_headers(&client_headers),
                    body,
                    &config,
                    &shared,
                    true,
                )
                .await;
                let response = match response {
                    Ok(response) => response,
                    Err(error) if matches!(
                        crate::channel_executor::channel_execution_error_code(&error),
                        Some("context_length_exceeded" | "output_limit_exceeded")
                    ) => {
                        proxy_execution_error_response(&error)
                    }
                    Err(error) => {
                        if send_responses_websocket_status_error(
                            &mut client_sender,
                            StatusCode::BAD_GATEWAY.as_u16(),
                            "http_bridge_failed",
                            &error.to_string(),
                        )
                        .await
                        .is_err()
                        {
                            return;
                        }
                        continue;
                    }
                };
                let Some((capture, pending_request)) = forward_responses_websocket_bridge_response(
                    response,
                    &mut client_sender,
                    &mut client_receiver,
                )
                .await
                else {
                    return;
                };
                let completed = capture.completed;
                client_receiver.observe_response_id(capture.response_id.as_deref());
                bridge.commit(submitted_input, reusable_history, capture);
                next_request = pending_request;
                completed
            }
        };
        if completed && explicit_model.is_some() {
            bound_model = explicit_model;
        }
    }
}

fn responses_websocket_bridge_headers(
    client_headers: &warp::http::HeaderMap,
) -> warp::http::HeaderMap {
    let mut headers = client_headers.clone();
    for name in [
        "connection",
        "upgrade",
        "sec-websocket-key",
        "sec-websocket-version",
        "sec-websocket-extensions",
        "sec-websocket-protocol",
        "openai-beta",
        "content-length",
    ] {
        headers.remove(name);
    }
    headers.insert(
        reqwest::header::ACCEPT,
        reqwest::header::HeaderValue::from_static("text/event-stream"),
    );
    // The bridge consumes SSE itself before emitting WebSocket text frames.
    headers.insert(
        reqwest::header::ACCEPT_ENCODING,
        reqwest::header::HeaderValue::from_static("identity"),
    );
    headers.insert(
        reqwest::header::CONTENT_TYPE,
        reqwest::header::HeaderValue::from_static("application/json"),
    );
    headers
}

// Codex looks at the nested code before deciding whether to compact or
// resubmit full history. Only carry structured error fields and Retry-After.
fn responses_bridge_error_frame(status: StatusCode, headers: &warp::http::HeaderMap, body: &[u8]) -> serde_json::Value {
    let value = serde_json::from_slice::<serde_json::Value>(body).unwrap_or_default();
    let error = &value["error"];
    let code = bounded_websocket_diagnostic_value(error.get("code"))
        .or_else(|| headers.get("x-const-error-code")?.to_str().ok().and_then(bounded_websocket_diagnostic_string))
        .unwrap_or_else(|| "http_bridge_upstream_error".into());
    let message = error.get("message").or_else(|| value.get("detail"))
        .and_then(serde_json::Value::as_str)
        .map(std::borrow::Cow::Borrowed)
        .unwrap_or_else(|| String::from_utf8_lossy(body));
    let mut frame = serde_json::json!({
        "type": "error", "status":status.as_u16(),
        "error": {
            "type": bounded_websocket_diagnostic_value(error.get("type")).as_deref()
                .unwrap_or(if status.is_server_error() { "server_error" } else { "invalid_request_error" }),
            "code":code, "message":message
        }
    });
    if let Some(param) = bounded_websocket_diagnostic_value(error.get("param")) {
        frame["error"]["param"] = param.into();
    }
    attach_bridge_retry_after(&mut frame, headers.get("retry-after").and_then(|v| v.to_str().ok()));
    frame
}

fn attach_bridge_retry_after(frame: &mut serde_json::Value, delay: Option<&str>) {
    if let Some(delay) = delay.filter(|s| !s.is_empty() && s.len() <= 64) {
        frame["headers"] = serde_json::json!({"retry-after":delay});
    }
}

async fn forward_responses_websocket_bridge_response(
    response: warp::reply::Response,
    client_sender: &mut futures_util::stream::SplitSink<warp::ws::WebSocket, warp::ws::Message>,
    client_receiver: &mut ResponsesClientInput,
) -> Option<(ResponsesWebsocketBridgeCapture, Option<serde_json::Value>)> {
    let status = response.status();
    if !status.is_success() {
        let (parts, body) = response.into_parts();
        let bytes = body.collect().await.ok()?.to_bytes();
        let frame = responses_bridge_error_frame(status, &parts.headers, &bytes);
        client_sender.send(warp::ws::Message::text(frame.to_string())).await.ok()?;
        return Some((ResponsesWebsocketBridgeCapture::default(), None));
    }

    let mut stream = response.into_body().into_data_stream();
    let mut decoder = crate::protocol::stream::SseDecoder::default();
    let mut capture = ResponsesWebsocketBridgeCapture::default();
    let mut saw_event = false;
    let mut buffered = Vec::new();
    loop {
        client_receiver.observe_response_id(capture.response_id.as_deref());
        let next = tokio::select! {
            message = client_receiver.next() => {
                match message {
                    Some(Ok(ResponsesClientFrame::Reply(reply))) => {
                        client_sender.send(reply).await.ok()?;
                        continue;
                    }
                    Some(Ok(ResponsesClientFrame::Forward(message))) if message.is_ping() => {
                        if client_sender
                            .send(warp::ws::Message::pong(message.as_bytes().to_vec()))
                            .await
                            .is_err()
                        {
                            return None;
                        }
                        continue;
                    }
                    Some(Ok(ResponsesClientFrame::Forward(message))) if message.is_pong() => continue,
                    Some(Ok(ResponsesClientFrame::Forward(message))) if message.is_close() => return None,
                    Some(Err(error)) => {
                        report_responses_websocket_read_error(client_sender, &error).await;
                        return None;
                    }
                    None => return None,
                    Some(Ok(_)) if !capture.terminal => {
                        if send_responses_websocket_error(
                            client_sender,
                            "request_in_progress",
                            "only one bridged response.create request may run at a time",
                        )
                        .await
                        .is_err()
                        {
                            return None;
                        }
                        continue;
                    }
                    Some(Ok(ResponsesClientFrame::Forward(message))) => {
                        let text = match client_response_create_text(&message) {
                            Ok(text) => text,
                            Err((code, message)) => {
                                if send_responses_websocket_error(client_sender, code, message)
                                    .await
                                    .is_err()
                                {
                                    return None;
                                }
                                continue;
                            }
                        };
                        let value = match validate_response_create_frame(text) {
                            Ok(value) => value,
                            Err((code, message)) => {
                                if send_responses_websocket_error(client_sender, code, message)
                                    .await
                                    .is_err()
                                {
                                    return None;
                                }
                                continue;
                            }
                        };
                        return Some((capture, Some(value)));
                    }
                }
            }
            chunk = stream.next() => chunk,
        };
        let Some(chunk) = next else {
            break;
        };
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => {
                let _ = send_responses_websocket_status_error(
                    client_sender,
                    StatusCode::BAD_GATEWAY.as_u16(),
                    "http_bridge_stream_failed",
                    &error.to_string(),
                )
                .await;
                return Some((ResponsesWebsocketBridgeCapture::default(), None));
            }
        };
        if !saw_event && buffered.len().saturating_add(chunk.len()) <= RESPONSES_WEBSOCKET_MAX_MESSAGE_BYTES {
            buffered.extend_from_slice(&chunk);
        } else if !saw_event {
            let _ = send_responses_websocket_status_error(
                client_sender,
                StatusCode::BAD_GATEWAY.as_u16(),
                "http_bridge_response_too_large",
                "the buffered HTTP response exceeded the WebSocket message limit",
            )
            .await;
            return Some((ResponsesWebsocketBridgeCapture::default(), None));
        }
        let frames = match decoder.push(&chunk) {
            Ok(frames) => frames,
            Err(error) => {
                let _ = send_responses_websocket_status_error(
                    client_sender,
                    StatusCode::BAD_GATEWAY.as_u16(),
                    error.code(),
                    &error.to_string(),
                )
                .await;
                return Some((ResponsesWebsocketBridgeCapture::default(), None));
            }
        };
        if !frames.is_empty() {
            saw_event = true;
            buffered.clear();
        }
        for frame in frames {
            if !forward_responses_websocket_sse_frame(frame, client_sender, &mut capture).await.ok()? {
                return Some((ResponsesWebsocketBridgeCapture::default(), None));
            }
        }
    }
    let tail = match decoder.finish() {
        Ok(frames) => frames,
        Err(error) => {
            let _ = send_responses_websocket_status_error(
                client_sender,
                StatusCode::BAD_GATEWAY.as_u16(),
                error.code(),
                &error.to_string(),
            )
            .await;
            return Some((ResponsesWebsocketBridgeCapture::default(), None));
        }
    };
    if !tail.is_empty() {
        saw_event = true;
    }
    for frame in tail {
        if !forward_responses_websocket_sse_frame(frame, client_sender, &mut capture).await.ok()? {
            return Some((ResponsesWebsocketBridgeCapture::default(), None));
        }
    }
    if !saw_event && !buffered.is_empty() {
        let terminal = serde_json::from_slice(&buffered).map_err(anyhow::Error::from)
            .and_then(responses_websocket_buffered_terminal);
        let terminal = match terminal {
            Ok(event) => event,
            Err(error) => {
                send_responses_websocket_status_error(client_sender, 502, "supplier_stream_error", &error.to_string()).await.ok()?;
                return Some((ResponsesWebsocketBridgeCapture::default(), None));
            }
        };
        for event in [
            serde_json::json!({"type":"response.created","response":{"id":terminal["response"]["id"]}}),
            terminal,
        ] {
            capture.observe(&event);
            if client_sender
                .send(warp::ws::Message::text(event.to_string()))
                .await
                .is_err()
            {
                return None;
            }
        }
    }
    if !capture.terminal {
        send_responses_websocket_status_error(client_sender, 502, "supplier_stream_error",
            "upstream stream ended without a terminal Responses event").await.ok()?;
    }
    Some((capture, None))
}

async fn forward_responses_websocket_sse_frame(
    frame: crate::protocol::stream::SseFrame,
    client_sender: &mut futures_util::stream::SplitSink<warp::ws::WebSocket, warp::ws::Message>,
    capture: &mut ResponsesWebsocketBridgeCapture,
) -> std::result::Result<bool, warp::Error> {
    if capture.terminal {
        return Ok(true);
    }
    match ResponsesWebsocketBridgeEvent::from_sse(frame) {
        Ok(Some(event)) => {
            capture.observe(&event.value);
            client_sender.send(warp::ws::Message::text(event.text)).await?;
        }
        Ok(None) => {}
        Err(error) => {
            send_responses_websocket_status_error(client_sender, 502, "supplier_stream_error", &error.to_string()).await?;
            return Ok(false);
        }
    }
    Ok(true)
}

async fn report_responses_websocket_read_error(
    sender: &mut futures_util::stream::SplitSink<warp::ws::WebSocket, warp::ws::Message>,
    error: &warp::Error,
) {
    use std::error::Error;
    // Warp wraps its own Tungstenite version. Match its typed capacity error,
    // not the registry/fork transport or a substring in a network error.
    let Some(warp_tungstenite::Error::Capacity(
        warp_tungstenite::error::CapacityError::MessageTooLong { size, max_size },
    )) = error.source().and_then(|source| source.downcast_ref::<warp_tungstenite::Error>()) else {
        return;
    };
    let message = format!(
        "Responses WebSocket message exceeds the receive limit ({size} > {max_size} bytes); reduce attachments or conversation size"
    );
    let _ = tokio::time::timeout(WEBSOCKET_CLOSE_TIMEOUT, async {
        send_responses_websocket_status_error(sender, 413, "payload_too_large", &message).await?;
        sender.send(warp::ws::Message::close_with(1009u16, "message too large")).await
    }).await;
}

async fn send_responses_websocket_error(
    sender: &mut futures_util::stream::SplitSink<warp::ws::WebSocket, warp::ws::Message>,
    code: &str,
    message: &str,
) -> std::result::Result<(), warp::Error> {
    send_responses_websocket_status_error(sender, responses_websocket_validation_status(code), code, message).await
}

fn responses_websocket_validation_status(code: &str) -> u16 {
    if code == "payload_too_large" { 413 } else { 400 }
}

async fn send_responses_websocket_status_error(
    sender: &mut futures_util::stream::SplitSink<warp::ws::WebSocket, warp::ws::Message>,
    status: u16,
    code: &str,
    message: &str,
) -> std::result::Result<(), warp::Error> {
    sender
        .send(warp::ws::Message::text(
            serde_json::json!({
                "type": "error",
                "status": status,
                "error": {
                    "type": if status >= 500 { "server_error" } else { "invalid_request_error" },
                    "code": code,
                    "message": message
                }
            })
            .to_string(),
        ))
        .await
}

fn responses_websocket_wire_body<'a>(
    channel: Option<&ChannelConfig>,
    body: &'a str,
    cache_identity: Option<&str>,
    headers: &warp::http::HeaderMap,
) -> Result<std::borrow::Cow<'a, str>> {
    use std::borrow::Cow;
    let Some(channel) = channel else {
        return Ok(Cow::Borrowed(body));
    };
    let rewritten = if let Some(model) =
        crate::supplier::top_level_json_string(body.as_bytes(), "model")
    {
        let upstream = channel_upstream_model_for_request(channel, Some(&model));
        let upstream = crate::openrouter::upstream_model(channel, &upstream);
        if upstream == model {
            Cow::Borrowed(body)
        } else {
            // Only the top-level model changes: continuation IDs, tool state
            // and cache prefixes retain their logical values on every turn.
            Cow::Owned(crate::supplier::rewrite_supplier_body_model(body, &upstream))
        }
    } else {
        Cow::Borrowed(body)
    };
    if channel.source_driver() != crate::source_driver::SourceDriverId::OpenAiSubscription {
        return Ok(rewritten);
    }
    let scoped = crate::supplier::prepare_codex_subscription_body(
        &channel.id, &channel.v2.user_agent_profile, rewritten.as_ref(),
        cache_identity,
        Some(headers),
    )?;
    if scoped == body {
        Ok(Cow::Borrowed(body))
    } else {
        Ok(Cow::Owned(scoped))
    }
}

fn codex_subscription_websocket_headers(
    route: &ResponsesWebsocketNativeRoute,
    headers: &warp::http::HeaderMap,
    model: Option<&str>,
    service_tier: Option<&str>,
) -> warp::http::HeaderMap {
    let mut headers = headers.clone();
    if matches!(route, ResponsesWebsocketNativeRoute::OpenAiSubscription { .. }) {
        crate::codex_identity::set_codex_routing_hint(&mut headers, model, service_tier);
    }
    headers
}

fn responses_websocket_url(http_url: &str) -> Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(http_url)?;
    let websocket_scheme = match url.scheme() {
        "http" => "ws",
        "https" => "wss",
        _ => return Err(anyhow!("Responses WebSocket requires an HTTP(S) URL")),
    };
    url.set_scheme(websocket_scheme)
        .map_err(|_| anyhow!("cannot convert Responses URL to WebSocket"))?;
    Ok(url)
}

pub(crate) fn responses_websocket_upstream_request(
    channel: &ChannelConfig,
    target: &crate::channel_surface::ChannelSurfaceTarget,
    client_headers: &warp::http::HeaderMap,
) -> Result<tokio_tungstenite::tungstenite::http::Request<()>> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let http_url = crate::supplier::join_upstream_url(&target.base_url, "/v1/responses");
    let url = responses_websocket_url(&http_url)?;
    let mut request = url.as_str().into_client_request()?;
    request.extensions_mut().insert(crate::http_client::ChannelProxy(channel.v2.use_system_proxy));
    for (name, value) in client_headers {
        let lower = name.as_str().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "authorization"
                | "host"
                | "connection"
                | "upgrade"
                | "proxy-authorization"
                | "api-key"
                | "x-api-key"
                | "x-goog-api-key"
                | "cookie"
                | "sec-websocket-key"
                | "sec-websocket-version"
                | "sec-websocket-extensions"
                | "sec-websocket-protocol"
        ) || lower.starts_with("x-const-")
        {
            continue;
        }
        request.headers_mut().append(name, value.clone());
    }
    crate::codex_identity::apply_response_exclusions(request.headers_mut(), None);
    crate::channel_user_agent::apply_to_headers(channel, request.headers_mut());
    let mut auth_headers = reqwest::header::HeaderMap::new();
    crate::channel_executor::apply_upstream_auth(&mut auth_headers, channel, target, true)?;
    for (name, value) in auth_headers {
        if let Some(name) = name {
            request.headers_mut().insert(name, value);
        }
    }
    if channel.source_driver() == crate::source_driver::SourceDriverId::OpenAiApi
        && !request.headers().contains_key("openai-beta")
    {
        request.headers_mut().insert(
            "openai-beta",
            reqwest::header::HeaderValue::from_static(RESPONSES_WEBSOCKET_BETA),
        );
    }
    Ok(request)
}

#[cfg(test)]
fn openai_subscription_websocket_request(
    responses_url: &str,
    token: &str,
    credential: &serde_json::Value,
    client_headers: &warp::http::HeaderMap,
) -> Result<tokio_tungstenite::tungstenite::http::Request<()>> {
    let config = crate::default_supplier_config();
    openai_subscription_websocket_request_for_channel(
        responses_url, token, credential, client_headers,
        &channel_from_supplier(config.channel_id.clone(), &config),
    )
}

fn openai_subscription_websocket_request_for_channel(
    responses_url: &str,
    token: &str,
    credential: &serde_json::Value,
    client_headers: &warp::http::HeaderMap,
    channel: &ChannelConfig,
) -> Result<tokio_tungstenite::tungstenite::http::Request<()>> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let url = responses_websocket_url(responses_url)?;
    let mut request = url.as_str().into_client_request()?;
    request.headers_mut().extend(crate::codex_identity::subscription_responses_headers(
        channel, responses_url, Some(client_headers),
    )?);
    request.headers_mut().insert(
        reqwest::header::AUTHORIZATION,
        reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))?,
    );
    // The native context above keeps a first-party caller's negotiation; any
    // other caller uses the official Codex handshake, as over HTTP.
    if !request.headers().contains_key("openai-beta") {
        request.headers_mut().insert(
            "openai-beta",
            reqwest::header::HeaderValue::from_static(RESPONSES_WEBSOCKET_BETA),
        );
    }
    if let Some(account_id) = json_string(credential, &["account_id"])
        .or_else(|| json_string(credential, &["accountID"]))
        .or_else(|| json_string(credential, &["chatgpt_account_id"]))
        .filter(|value| !value.trim().is_empty())
    {
        request.headers_mut().insert(
            "chatgpt-account-id",
            reqwest::header::HeaderValue::from_str(&account_id)?,
        );
    }
    crate::subscription_transport_policy::apply_to_headers(
        crate::source_driver::SourceDriverId::OpenAiSubscription,
        crate::subscription_transport_policy::HeaderOperation::ResponsesWebsocket,
        request.headers_mut(),
    );
    let options = crate::openai_transport::TransportOptions::for_channel(channel);
    crate::openai_transport::attach_websocket_cookies(&mut request, credential, options);
    Ok(request)
}

fn openai_subscription_live_websocket_request(
    call_id: Option<&str>,
    raw_query: &str,
    token: &str,
    credential: &serde_json::Value,
    client_headers: &warp::http::HeaderMap,
    options: crate::openai_transport::TransportOptions,
) -> Result<tokio_tungstenite::tungstenite::http::Request<()>> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let mut url = reqwest::Url::parse(OPENAI_REALTIME_LIVE_BASE_URL)?;
    if let Some(call_id) = call_id {
        if call_id.trim().is_empty() || matches!(call_id, "." | "..") || call_id.contains('/') {
            return Err(anyhow!("invalid Codex realtime call id"));
        }
        url.path_segments_mut()
            .map_err(|_| anyhow!("invalid OpenAI realtime sideband base URL"))?
            .pop_if_empty()
            .push(call_id);
    }
    url.set_query((!raw_query.is_empty()).then_some(raw_query));
    if call_id.is_none() && websocket_query_parameter(raw_query, "model").is_none() {
        url.query_pairs_mut()
            .append_pair("model", OPENAI_SUBSCRIPTION_REALTIME_MODEL);
    }
    url.set_scheme("wss")
        .map_err(|_| anyhow!("cannot convert OpenAI realtime URL to WebSocket"))?;
    let mut request = url.as_str().into_client_request()?;
    let context_headers = codex_realtime_request_context_headers(client_headers, options);
    for (name, value) in context_headers {
        if let Some(name) = name {
            request.headers_mut().insert(name, value);
        }
    }
    request.headers_mut().insert(
        reqwest::header::AUTHORIZATION,
        reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))?,
    );
    if let Some(account_id) = json_string(credential, &["account_id"])
        .or_else(|| json_string(credential, &["accountID"]))
        .or_else(|| json_string(credential, &["chatgpt_account_id"]))
        .filter(|value| !value.trim().is_empty())
    {
        request.headers_mut().insert(
            "chatgpt-account-id",
            reqwest::header::HeaderValue::from_str(&account_id)?,
        );
    }
	crate::subscription_transport_policy::apply_to_headers(
		crate::source_driver::SourceDriverId::OpenAiSubscription,
		crate::subscription_transport_policy::HeaderOperation::OpenAiRealtimeWebsocket,
		request.headers_mut(),
	);
    crate::openai_transport::attach_websocket_cookies(&mut request, credential, options);
    Ok(request)
}

fn responses_websocket_resource_owners(
    text: &str,
    channel_id: &str,
    route_model: &str,
) -> Vec<LocalResourceOwner> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return Vec::new();
    };
    let mut resources = Vec::new();
    if let Some(id) = value
        .pointer("/response/id")
        .and_then(local_resource_id_from_json)
    {
        resources.push(("response", id));
    }
    if let Some(id) = value
        .pointer("/response/conversation")
        .and_then(local_resource_id_from_json)
    {
        resources.push(("conversation", id));
    }
    resources
        .into_iter()
        .filter_map(|(resource_type, resource_id)| {
            local_resource_owner_from_identity(
                crate::surface::ApiSurface::OpenAi,
                resource_type,
                resource_id,
                channel_id,
                route_model,
            )
        })
        .collect()
}

#[cfg(test)]
mod responses_websocket_tests {
    use super::*;

    #[test]
    fn interrupt_is_a_control_event_not_a_create_request() {
        let frame = r#"{"type":"response.interrupt","response_id":"resp-1","mode":"discard_partial_items","future":true}"#;
        assert!(is_responses_interrupt_frame(frame));
        assert!(validate_response_create_frame(frame).is_err(), "first frame must still be create");
        assert!(!is_responses_interrupt_frame(r#"{"type":"response.create","input":[]}"#));
        assert!(!is_responses_interrupt_frame("not JSON"));
    }

    #[test]
    fn steer_rejection_uses_only_the_top_level_event_type() {
        let create = warp::ws::Message::text(r#"{"input":"explain response.steer","type":"response.create"}"#);
        assert!(responses_steer_rejection(&create, 0, None).is_none());
        let steer = warp::ws::Message::text(r#"{"input":"a\u0020b","previous_response_id":"r","type":"response.st\u0065er"}"#);
        let reply = responses_steer_rejection(&steer, 2, Some(("other", "another-lane"))).unwrap();
        let event: serde_json::Value = serde_json::from_slice(reply.as_bytes()).unwrap();
        assert_eq!(event["steer"], serde_json::json!({"input":"a b", "previous_response_id":"r"}));
        assert_eq!(event["sequence_number"], 2);
        assert!(event.get("stream_id").is_none());
    }

    #[tokio::test]
    async fn websocket_upstream_connects_have_a_hard_deadline() {
        let pending = std::future::pending::<std::result::Result<(), ()>>();
        let started = std::time::Instant::now();
        let result = bounded_websocket_connect(pending, Duration::from_millis(5)).await;
        assert!(result.is_none());
        assert!(started.elapsed() < Duration::from_secs(1));

        let connected = bounded_websocket_connect(
            std::future::ready(Ok::<_, ()>("connected")),
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(connected, Some(Ok("connected")));
    }

    #[tokio::test]
    async fn subscription_websocket_mock_preserves_response_create_frames() {
        const FRAME: &str = r#"{ "type":"response.create","model":"gpt-test","input":[{"type":"additional_tools","role":"developer","tools":[{"type":"future_tool","opaque":true}]}],"stream":true,"future":{"keep":9007199254740993123456789} }"#;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("mock listener");
        let address = listener.local_addr().expect("mock address");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("mock accept");
            let mut socket = tokio_tungstenite::accept_async(stream)
                .await
                .expect("mock WebSocket upgrade");
            let message = socket
                .next()
                .await
                .expect("request frame")
                .expect("valid request frame");
            assert_eq!(
                message.into_text().expect("text frame"),
                FRAME
            );
            socket
                .send(tokio_tungstenite::tungstenite::Message::Text(
                    r#"{"type":"response.completed","response":{"id":"resp-mock"}}"#
                        .into(),
                ))
                .await
                .expect("mock response");
        });

        let request = openai_subscription_websocket_request(
            &format!("http://{address}/backend-api/codex/responses"),
            "subscription-token",
            &serde_json::json!({}),
            &warp::http::HeaderMap::new(),
        )
        .expect("mock request");
        let (mut socket, _) = tokio_tungstenite::connect_async(request)
            .await
            .expect("mock connect");
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                FRAME.into(),
            ))
            .await
            .expect("send request");
        let response = socket
            .next()
            .await
            .expect("response frame")
            .expect("valid response frame");
        assert!(response
            .into_text()
            .expect("text response")
            .contains("resp-mock"));
        server.await.expect("mock server");
    }

    #[test]
    fn websocket_frame_validation_preserves_unknown_fields_and_rejects_http_flags() {
        let raw = r#"{"type":"response.create","model":"gpt-test","input":[],"future":{"x":1}}"#;
        let value = validate_response_create_frame(raw).expect("valid response.create");
        assert_eq!(value["future"]["x"], 1);
        assert!(validate_response_create_frame(
            r#"{"type":"response.create","model":"gpt-test","input":[],"stream":true}"#
        )
        .is_ok());
        assert!(validate_response_create_frame(
            r#"{"type":"response.create","model":"gpt-test","input":[],"stream":false}"#
        )
        .is_err());
        assert!(validate_response_create_frame(
            r#"{"type":"response.create","model":"gpt-test","background":false}"#
        )
        .is_ok());
    }

    #[test]
    fn native_subscription_websocket_large_completed_frame_retains_reported_usage() {
        let mut request = NativeSubscriptionWebsocketRequest::start_at(
            &default_supplier_config(),
            r#"{"type":"response.create","model":"gpt-test","input":[]}"#,
            std::time::Instant::now(),
        ).unwrap();
        let terminal = serde_json::json!({"type":"response.completed","response":{
            "output":[{"type":"message","content":[{"type":"output_text","text":"x".repeat(1 << 20)}]}],
            "usage":{"input_tokens":408556,"output_tokens":224,"input_tokens_details":{"cached_tokens":123}}
        }});
        assert_eq!(request.observe(&terminal.to_string()), Some(200));
        let report = serde_json::to_value(request.upstream_usage_snapshot().unwrap()).unwrap();
        assert_eq!(report["input_tokens"], 408556);
        assert_eq!(report["output_tokens"], 224);
        assert_eq!(report["cache_read_tokens"], 123);
    }

    #[test]
    fn native_subscription_websocket_terminal_events_preserve_health_semantics() {
        let config = default_supplier_config();
        let request = || {
            NativeSubscriptionWebsocketRequest::start_at(
                &config,
                r#"{"type":"response.create","model":"gpt-test","input":[],"stream":true}"#,
                std::time::Instant::now(),
            )
            .expect("request state")
        };

        let mut completed = request();
        assert_eq!(
            completed.observe(r#"{"type":"response.completed","response":{"id":"resp-1"}}"#),
            Some(200)
        );

        let mut incomplete = request();
        assert_eq!(
            incomplete.observe(
                r#"{"type":"response.incomplete","response":{"id":"resp-2","status":"incomplete"}}"#
            ),
            Some(200)
        );

        let mut cancelled = request();
        assert_eq!(
            cancelled.observe(r#"{"type":"response.cancelled","response":{"id":"resp-3"}}"#),
            Some(499)
        );

        let mut failed = request();
        assert_eq!(
            failed.observe(r#"{"type":"response.failed","response":{"id":"resp-4"}}"#),
            Some(502)
        );
    }

    #[tokio::test]
    async fn websocket_capacity_retry_is_per_turn_and_interruptible() {
        use tokio_tungstenite::tungstenite::Message;
        let failure = r#"{"type":"error","error":{"code":"server_is_overloaded"}}"#;
        let wire = r#"{"type":"response.create","previous_response_id":"resp-stable","input":[]}"#;
        let incoming = |text: &'static str| std::future::ready(Some(Ok(Message::Text(text.into()))));
        let mut retry = ResponsesCapacityRetry::default();
        retry.arm(wire.into(), true);
        let (_, request) = retry.next(incoming(r#"{"type":"codex.rate_limits"}"#)).await;
        assert!(request.is_none());
        let (_, request) = retry.next(incoming(failure)).await;
        assert_eq!(request.unwrap().as_str(), wire);
        let (last, request) = retry.next(incoming(failure)).await;
        assert!(request.is_none(), "a second refusal must reach the client");
        assert_eq!(last.unwrap().unwrap().into_text().unwrap().as_str(), failure);

        for started in [
            r#"{"type":"response.created","response":{"id":"resp-busy"}}"#,
            r#"{"type":"response.output_text.delta","delta":"partial"}"#,
            r#"{"type":"response.output_item.added","item":{"type":"function_call"}}"#,
        ] {
            retry.arm(wire.into(), true);
            assert!(retry.next(incoming(started)).await.1.is_none());
            assert!(retry.next(incoming(failure)).await.1.is_none());
        }
        retry.arm(wire.into(), false);
        assert!(retry.next(incoming(failure)).await.1.is_none(), "warmup");

        retry.arm(wire.into(), true);
        assert!(futures_util::FutureExt::now_or_never(retry.next(incoming(failure))).is_none());
        assert!(retry.interrupt());
        let (last, request) = retry.next(std::future::pending()).await;
        assert!(request.is_none());
        assert_eq!(last.unwrap().unwrap().into_text().unwrap().as_str(), failure);
    }

    #[test]
    fn websocket_terminal_errors_preserve_provider_diagnostics_without_raw_text() {
        let terminal = responses_websocket_terminal_metadata(
            r#"{"type":"error","request_id":"req_test_123456789","retry_after_seconds":2.2,"error":{"type":"server_error","code":"server_is_overloaded","param":"model"}}"#,
        )
        .expect("terminal metadata");
        assert_eq!(terminal.status, 503);
        assert_eq!(terminal.event_type, "error");
        assert_eq!(terminal.error_type.as_deref(), Some("server_error"));
        assert_eq!(terminal.error_code.as_deref(), Some("server_is_overloaded"));
        assert_eq!(terminal.error_param.as_deref(), Some("model"));
        assert_eq!(
            terminal.provider_request_id.as_deref(),
            Some("req_test_123456789")
        );
        assert_eq!(terminal.retry_after_seconds, Some(3));

        let mut payload = serde_json::Map::new();
        attach_responses_websocket_terminal_metadata(&mut payload, &terminal, false);
        assert_eq!(payload["error_kind"], "server_is_overloaded");
        assert_eq!(payload["failure_scope"], "request");
        assert_eq!(payload["provider_event_type"], "error");
        assert!(payload.get("message").is_none());
    }

    #[test]
    fn websocket_unreplayable_reference_is_recoverable_without_changing_other_errors() {
        let request = r#"{"previous_response_id":"parent","store":false,"input":[]}"#;
        for path in ["/error", "/body/error", "/response/error", "/response/status_details/error"] {
            let error = serde_json::json!({"type":"invalid_request_error", "message":"Invalid `previous_response_id`.", "code":null});
            let mut event = match path {
                "/error" => serde_json::json!({"error":error}),
                "/body/error" => serde_json::json!({"body":{"error":error}}),
                "/response/error" => serde_json::json!({"response":{"error":error}}),
                _ => serde_json::json!({"response":{"status_details":{"error":error}}}),
            };
            event["type"] = "error".into();
            event["status"] = 400.into();
            event["request_id"] = "upstream-request".into();
            let original = event.to_string();
            let normalized = normalize_unreplayable_codex_continuation_rejection(&original, request, false).unwrap();
            event.pointer_mut(path).unwrap()["code"] = "previous_response_not_found".into();
            assert_eq!(serde_json::from_str::<serde_json::Value>(&normalized).unwrap(), event);
            let metadata = responses_websocket_terminal_metadata(&normalized).unwrap();
            assert_eq!(metadata.error_code.as_deref(), Some("previous_response_not_found"));
            assert!(normalize_unreplayable_codex_continuation_rejection(&original, request, true).is_none());
            assert!(normalize_unreplayable_codex_continuation_rejection(&original, "{}", false).is_none());
            assert!(normalize_unreplayable_codex_continuation_rejection(&normalized, request, false).is_none());
            for message in ["Invalid input.", "Selected model is at capacity."] {
                event.pointer_mut(path).unwrap()["code"] = serde_json::Value::Null;
                event.pointer_mut(path).unwrap()["message"] = message.into();
                assert!(normalize_unreplayable_codex_continuation_rejection(&event.to_string(), request, false).is_none());
            }
        }
    }

    #[test]
    fn websocket_rejected_continuation_recognizes_provider_message_without_code() {
        let text =
            r#"{"type":"error","status":400,"error":{"type":"invalid_request_error","message":"Invalid `previous_response_id`."}}"#;
        let terminal = responses_websocket_terminal_metadata(text).expect("terminal metadata");
        assert_eq!(terminal.status, 400);
        assert!(responses_websocket_rejected_continuation(&terminal, text));

        let ordinary =
            r#"{"type":"error","status":400,"error":{"type":"invalid_request_error","message":"Invalid input."}}"#;
        let ordinary_terminal =
            responses_websocket_terminal_metadata(ordinary).expect("terminal metadata");
        assert!(!responses_websocket_rejected_continuation(
            &ordinary_terminal,
            ordinary
        ));
    }

    #[test]
    fn websocket_rejected_continuation_message_does_not_override_other_failures() {
        let rejection = serde_json::json!({
            "type": "error", "status": 400,
            "error": {
                "type": "invalid_request_error", "code": null, "param": null,
                "message": "Invalid `previous_response_id`."
            }
        });
        let terminal = responses_websocket_terminal_metadata_from_value(&rejection, None).unwrap();
        assert!(responses_websocket_rejected_continuation(&terminal, &rejection.to_string()));

        for (path, value) in [
            ("/status", serde_json::json!(500)),
            ("/type", serde_json::json!("response.failed")),
            ("/error/type", serde_json::json!("server_error")),
            ("/error/code", serde_json::json!("rate_limit_exceeded")),
            ("/error/param", serde_json::json!("input")),
            ("/error/message", serde_json::json!("Invalid `previous_response_id`. Another error follows.")),
        ] {
            let mut event = rejection.clone();
            *event.pointer_mut(path).unwrap() = value;
            let terminal = responses_websocket_terminal_metadata_from_value(&event, None).unwrap();
            assert!(!responses_websocket_rejected_continuation(&terminal, &event.to_string()), "{path}");
        }

        let mut no_status = rejection;
        no_status.as_object_mut().unwrap().remove("status");
        let terminal = responses_websocket_terminal_metadata_from_value(&no_status, None).unwrap();
        assert!(!responses_websocket_rejected_continuation(&terminal, &no_status.to_string()));
    }

    #[test]
    fn websocket_rejected_continuation_keeps_structured_reference_code() {
        let text = r#"{"type":"error","error":{"type":"invalid_request_error","code":"previous_response_not_found","message":"previous response expired"}}"#;
        let terminal = responses_websocket_terminal_metadata(text).expect("terminal metadata");
        assert!(responses_websocket_rejected_continuation(&terminal, text));
    }

    #[test]
    fn websocket_terminal_observation_keeps_wire_bytes_and_retry_hint() {
        let text = r#"{"type":"response.failed","response":{"error":{"type":"server_error","code":"rate_limit_exceeded","message":"slow down"}}}"#;
        let mut payload = serde_json::json!({"data":text,"retry_after_seconds":3}).as_object().unwrap().clone();
        attach_responses_websocket_failure_observation(&mut payload, text, Some("gpt-5.6-luna"));
        assert_eq!(payload["data"], text);
        assert_eq!(payload["failure_observation_v1"]["cause"], "rate_limited");
        assert_eq!(payload["failure_observation_v1"]["retry_after_seconds"], 3);
        assert_eq!(payload["failure_scope"], "request");
        assert_eq!(payload["retry_hint_source"], "provider_event");
        assert_eq!(payload["model_failure_soft"], true);
    }

    #[test]
    fn missing_replay_uses_codex_full_request_recovery_without_channel_penalty() {
        let error = anyhow::Error::new(ResponsesWsContinuationConnectionLost)
            .context("Responses WebSocket continuation replay context is unavailable");
        let payload = supplier_responses_send_error_payload(&error);
        assert_eq!(payload["status"], 400);
        assert_eq!(payload["failure_scope"], "request");
        assert_eq!(payload["request_sent"], false);
        assert_eq!(payload["failure_stage"], "continuation_replay");
        let wire: serde_json::Value = serde_json::from_str(payload["data"].as_str().unwrap()).unwrap();
        assert_eq!(wire["error"]["code"], "previous_response_not_found");
        assert_eq!(wire["error"]["param"], "previous_response_id");
        // A failed write can be ambiguous; never turn it into an automatic
        // full-request retry merely because its message resembles a cache miss.
        let network = supplier_responses_send_error_payload(&anyhow!("connection reset without closing handshake"));
        assert_eq!(network["status"], 502);
        assert_eq!(network["failure_scope"], "channel");
        assert!(network.get("request_sent").is_none());
    }

    #[test]
    fn closed_physical_websocket_does_not_count_while_session_keeps_diagnostics() {
        let route = "pool:test-closed-snapshot";
        let mut lease = UpstreamWebsocketLease::open("pool", "test-closed-snapshot", "codex");
        lease.mark_turn();
        lease.set_close_reason("pool_retired_idle");
        lease.close();
        lease.set_close_reason("later_session_error");
        lease.mark_turn(); // a stale session cannot reopen physical counters
        let mut payload = serde_json::Map::new();
        lease.attach(&mut payload);
        assert_eq!(payload["upstream_connection_closed"], true);
        assert_eq!(payload["upstream_close_reason"], "pool_retired_idle");
        let counts = upstream_websocket_counts().lock().unwrap();
        assert_eq!(counts.by_route.get(route).copied().unwrap_or(0), 0);
        drop(counts);
        lease.close(); // also safe when Drop runs after the socket actor
    }

    #[test]
    fn websocket_http_bridge_preserves_recovery_codes_and_only_retry_after() {
        let mut headers = warp::http::HeaderMap::new();
        headers.insert("retry-after", "12".parse().unwrap());
        headers.insert("set-cookie", "fixture".parse().unwrap());
        for code in ["context_length_exceeded", "output_limit_exceeded", "previous_response_not_found", "invalid_encrypted_content", "rate_limit_exceeded"] {
            let status = if code == "rate_limit_exceeded" { StatusCode::TOO_MANY_REQUESTS } else { StatusCode::BAD_REQUEST };
            let body = serde_json::json!({"error":{"code":code,"param":"input","message":"test","type":"invalid_request_error"}});
            let frame = responses_bridge_error_frame(status, &headers, body.to_string().as_bytes());
            assert_eq!(frame["status"], status.as_u16());
            assert_eq!(frame["error"], body["error"]);
            assert_eq!(frame["headers"], serde_json::json!({"retry-after":"12"}));
        }
        let raw = responses_bridge_error_frame(StatusCode::BAD_GATEWAY, &headers, b"failure");
        assert_eq!(raw["error"]["code"], "http_bridge_upstream_error");
        assert_eq!(raw["error"]["message"], "failure");
    }

    #[test]
    fn websocket_slow_down_and_context_errors_are_not_generic_502s() {
        let slow_down = responses_websocket_terminal_metadata(
            r#"{"type":"error","error":{"code":"slow_down"}}"#,
        )
        .expect("slow down terminal");
        assert_eq!(slow_down.status, 429);

        let context = responses_websocket_terminal_metadata(
            r#"{"type":"error","error":{"code":"context_length_exceeded"}}"#,
        )
        .expect("context terminal");
        assert_eq!(context.status, 400);
    }

    #[test]
    fn websocket_responses_terminal_codes_preserve_status_and_retry_semantics() {
        for (code, status, retry, scope) in [
            ("budget_reached", 400, false, "request"),
            ("invalid_access_program", 400, false, "request"),
            ("unsupported_access_program", 400, false, "request"),
            ("inference_hook_denied", 403, false, "request"),
            ("daybreak_red_strong_session_required", 403, false, "request"),
            ("access_program_not_enabled", 403, false, "request"),
            ("content_policy_violation", 400, false, "request"),
            ("bio_policy", 403, false, "request"),
            ("misalignment_policy_violation", 403, false, "request"),
            ("api_key_spend_limit_exceeded", 429, true, "channel"),
            ("project_spend_limit_exceeded", 429, true, "channel"),
            ("organization_spend_limit_exceeded", 429, true, "channel"),
            ("audio_too_large", 400, false, "request"),
            ("audio_too_short", 400, false, "request"),
            ("invalid_audio", 400, false, "request"),
            ("invalid_audio_data", 400, false, "request"),
            ("invalid_audio_format", 400, false, "request"),
            ("missing_audio_sample_rate", 400, false, "request"),
            ("policy_capacity_unavailable", 503, true, "request"),
        ] {
            for event in [
                serde_json::json!({"type":"error", "error":{"code":code}}),
                serde_json::json!({"type":"error", "body":{"error":{"code":code}}}),
                serde_json::json!({"type":"response.failed", "response":{"error":{"code":code}}}),
            ] {
                let text = event.to_string();
                let metadata = responses_websocket_terminal_metadata(&text).unwrap();
                assert_eq!(metadata.status, status, "{code}");
                let mut payload = serde_json::json!({"data":text}).as_object().unwrap().clone();
                attach_responses_websocket_terminal_metadata(&mut payload, &metadata, false);
                attach_responses_websocket_failure_observation(&mut payload, &text, Some("model-a"));
                assert_eq!(payload["data"], text);
                assert_eq!(payload["error_code"], code);
                assert_eq!(payload["safe_to_retry_other_channel"], retry);
                assert_eq!(payload["failure_scope"], scope);
            }
        }
    }

    #[test]
    fn websocket_error_observation_respects_wrapped_request_status() {
        let text = r#"{"type":"error","status_code":400,"body":{"error":{"code":"future_invalid_parameter","message":"Invalid parameter"}},"headers":{"Retry-After":"17"}}"#;
        let metadata = responses_websocket_terminal_metadata(text).unwrap();
        let mut payload = serde_json::json!({"status":metadata.status,"data":text})
            .as_object().unwrap().clone();
        attach_responses_websocket_terminal_metadata(&mut payload, &metadata, false);
        attach_responses_websocket_failure_observation(&mut payload, text, Some("model-a"));
        assert_eq!(payload["data"], text);
        assert_eq!(payload["status"], 400);
        assert_eq!(payload["error_code"], "future_invalid_parameter");
        assert_eq!(payload["error_kind"], "request_error");
        assert_eq!(payload["failure_scope"], "request");
        assert_eq!(payload["safe_to_retry_other_channel"], false);
        assert_eq!(payload["retry_after_seconds"], 17);
        assert!(payload.get("model_failure_soft").is_none());
    }

    #[test]
    fn websocket_wrapped_error_headers_preserve_request_id_and_retry_after() {
        let terminal = responses_websocket_terminal_metadata(
            r#"{"type":"error","status_code":429,"headers":{"X-Request-Id":"req_header_123","Retry-After":"1.2"},"error":{"type":"rate_limit_error","code":"slow_down"}}"#,
        )
        .expect("wrapped terminal metadata");
        assert_eq!(terminal.status, 429);
        assert_eq!(terminal.provider_request_id.as_deref(), Some("req_header_123"));
        assert_eq!(terminal.retry_after_seconds, Some(2));
    }

    #[test]
    fn websocket_wrapped_body_error_preserves_connection_limit_diagnostics() {
        let terminal = responses_websocket_terminal_metadata(
            r#"{"type":"error","status":429,"body":{"request_id":"req_body_123","error":{"type":"server_error","code":"websocket_connection_limit_reached"}},"headers":{"Retry-After":"1"}}"#,
        )
        .expect("wrapped body terminal metadata");
        assert_eq!(terminal.status, 429);
        assert_eq!(terminal.error_type.as_deref(), Some("server_error"));
        assert_eq!(
            terminal.error_code.as_deref(),
            Some("websocket_connection_limit_reached")
        );
        assert_eq!(terminal.provider_request_id.as_deref(), Some("req_body_123"));
        assert_eq!(terminal.retry_after_seconds, Some(1));
    }

    #[test]
    fn websocket_handshake_error_preserves_safe_http_diagnostics() {
        let response = tokio_tungstenite::tungstenite::http::Response::builder()
            .status(429)
            .header("x-request-id", "req_handshake_123")
            .header("retry-after", "3")
            .body(Some(
                br#"{"error":{"type":"rate_limit_error","code":"rate_limit_exceeded","message":"not persisted"}}"#
                    .to_vec(),
            ))
            .expect("handshake response");
        let error = anyhow!(tokio_tungstenite::tungstenite::Error::Http(Box::new(
            response
        )));
        let metadata = responses_websocket_connect_error_metadata(&error);
        assert_eq!(metadata.status, 429);
        assert_eq!(metadata.error_type.as_deref(), Some("rate_limit_error"));
        assert_eq!(metadata.error_code.as_deref(), Some("rate_limit_exceeded"));
        assert_eq!(metadata.provider_request_id.as_deref(), Some("req_handshake_123"));
        assert_eq!(metadata.retry_after_seconds, Some(3));
    }

    #[test]
    fn websocket_connection_counts_distinguish_idle_from_active_turns() {
        let route_key = "openai_responses:test-counts-channel";
        let mut lease = UpstreamWebsocketLease::open(
            "openai_responses",
            "test-counts-channel",
            "test_source",
        );
        let mut payload = serde_json::Map::new();
        lease.attach(&mut payload);
        assert_eq!(payload["upstream_open_connections"], 1);
        assert_eq!(payload["upstream_active_turns"], 0);

        lease.mark_turn();
        lease.attach(&mut payload);
        assert_eq!(payload["upstream_active_turns"], 1);
        lease.finish_turn();
        lease.attach(&mut payload);
        assert_eq!(payload["upstream_active_turns"], 0);
        drop(lease);

        let mut closed = serde_json::Map::new();
        attach_upstream_websocket_count_snapshot(&mut closed, route_key);
        assert_eq!(closed["upstream_open_connections"], 0);
    }

    #[test]
    fn http_bridge_can_accept_the_next_turn_after_a_terminal_event() {
        let mut capture = ResponsesWebsocketBridgeCapture::default();
        capture.observe(&serde_json::json!({
            "type": "response.completed",
            "response": {"id": "resp-1", "output": []}
        }));
        assert!(capture.terminal);
        assert!(capture.completed);
        assert_eq!(capture.response_id.as_deref(), Some("resp-1"));
    }

    #[test]
    fn http_bridge_keeps_the_created_id_when_completed_is_minimal() {
        let mut capture = ResponsesWebsocketBridgeCapture::default();
        capture.observe(&serde_json::json!({
            "type": "response.created",
            "response": {"id": "resp-created"}
        }));
        capture.observe(&serde_json::json!({
            "type": "response.completed",
            "response": {"status": "completed", "output": []}
        }));

        assert!(capture.completed);
        assert_eq!(capture.response_id.as_deref(), Some("resp-created"));
    }

    #[test]
    fn websocket_resource_capture_finds_response_and_conversation() {
        let owners = responses_websocket_resource_owners(
            r#"{"type":"response.created","response":{"id":"resp_ws","conversation":{"id":"conv_ws"}}}"#,
            "channel-ws",
            "gpt-test",
        );
        assert_eq!(owners.len(), 2);
        assert!(owners.iter().all(|owner| owner.channel_id == "channel-ws"));
    }

    #[test]
    fn websocket_http_bridge_preserves_native_event_text_and_buffered_terminal_status() {
        let raw = r#"{ "type":"response.output_text.delta", "delta":"x", "vendor":{"price":1.2500} }"#;
        let frame = crate::protocol::stream::SseFrame {
            event: Some("message".into()),
            data: raw.into(),
        };
        let event = ResponsesWebsocketBridgeEvent::from_sse(frame).unwrap().unwrap();
        assert_eq!(event.text, raw);
        for status in ["completed", "incomplete", "failed", "cancelled"] {
            let response = serde_json::json!({"id":"resp-upstream","status":status,"error":{"code":"test"}});
            let terminal = responses_websocket_buffered_terminal(response.clone()).unwrap();
            assert_eq!(terminal["type"], format!("response.{status}"));
            assert_eq!(terminal["response"], response);
        }
        let buffered = serde_json::json!({"output":[]});
        let first = responses_websocket_buffered_terminal(buffered.clone()).unwrap();
        let second = responses_websocket_buffered_terminal(buffered).unwrap();
        assert_eq!(first["type"], "response.completed");
        assert!(first["response"]["id"].as_str().is_some_and(|id| !id.is_empty()));
        assert_ne!(first["response"]["id"], second["response"]["id"]);
        assert!(responses_websocket_buffered_terminal(serde_json::json!({"status":"in_progress"})).is_err());
    }

    #[test]
    fn websocket_http_bridge_expands_warmup_and_follow_up_history() {
        assert_eq!(
            responses_websocket_input_items(Some(serde_json::json!("hello"))).unwrap(),
            vec![serde_json::json!({"role":"user","content":"hello"})]
        );
        let mut state = ResponsesWebsocketBridgeState::default();
        let warmup = state
            .prepare(serde_json::json!({
                "type": "response.create",
                "model": "gpt-test",
                "input": [{"role":"user","content":"initial"}],
                "stream": true,
                "generate": false
            }))
            .expect("warmup request");
        let response_id = match warmup {
            ResponsesWebsocketBridgeRequest::Warmup { response_id } => response_id,
            _ => panic!("expected warmup"),
        };

        let first = state
            .prepare(serde_json::json!({
                "type": "response.create",
                "model": "gpt-test",
                "previous_response_id": response_id,
                "input": [{"role":"user","content":"question"}],
                "stream": true
            }))
            .expect("first bridged request");
        let (first_body, submitted, reusable) = match first {
            ResponsesWebsocketBridgeRequest::Http {
                body,
                submitted_input,
                reusable_history,
            } => (body, submitted_input, reusable_history),
            _ => panic!("expected HTTP bridge"),
        };
        let first_body: serde_json::Value = serde_json::from_slice(&first_body).unwrap();
        assert!(first_body.get("type").is_none());
        assert!(first_body.get("generate").is_none());
        assert!(first_body.get("previous_response_id").is_none());
        assert_eq!(first_body["input"].as_array().unwrap().len(), 2);
        assert!(reusable);

        let mut capture = ResponsesWebsocketBridgeCapture::default();
        capture.observe(&serde_json::json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                    "type":"message",
                    "role":"assistant",
                    "content":[{"type":"output_text","text":"answer"}]
            }
        }));
        capture.observe(&serde_json::json!({
            "type": "response.completed",
            "response": {"id": "resp-real-1", "output": []}
        }));
        state.commit(submitted, reusable, capture);
        let mut failure = ResponsesWebsocketBridgeCapture::default();
        failure.observe(&serde_json::json!({"type":"error","status":429}));
        state.commit(Vec::new(), false, failure);
        let follow_up = state
            .prepare(serde_json::json!({
                "type": "response.create",
                "model": "gpt-test",
                "previous_response_id": "resp-real-1",
                "input": [{"role":"user","content":"follow up"}],
                "stream": true
            }))
            .expect("follow-up request");
        let ResponsesWebsocketBridgeRequest::Http { body, .. } = follow_up else {
            panic!("expected HTTP bridge")
        };
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["input"].as_array().unwrap().len(), 4);
        assert!(body.get("previous_response_id").is_none());
    }

    #[test]
    fn websocket_http_bridge_preserves_custom_tool_call_when_terminal_output_is_empty() {
        let mut state = ResponsesWebsocketBridgeState::default();
        let first = state
            .prepare(serde_json::json!({
                "type": "response.create",
                "model": "gpt-test",
                "input": [{"role":"user","content":"inspect the workspace"}],
                "stream": true
            }))
            .expect("first bridged request");
        let (submitted, reusable) = match first {
            ResponsesWebsocketBridgeRequest::Http {
                submitted_input,
                reusable_history,
                ..
            } => (submitted_input, reusable_history),
            _ => panic!("expected HTTP bridge"),
        };

        let mut capture = ResponsesWebsocketBridgeCapture::default();
        capture.observe(&serde_json::json!({
            "type": "response.output_item.done",
            "item": {
                "type": "custom_tool_call",
                "call_id": "call-bridge",
                "name": "exec",
                "input": "text('ok')"
            }
        }));
        capture.observe(&serde_json::json!({
            "type": "response.completed",
            "response": {"id": "resp-tool", "output": []}
        }));
        state.commit(submitted, reusable, capture);

        let follow_up = state
            .prepare(serde_json::json!({
                "type": "response.create",
                "model": "gpt-test",
                "previous_response_id": "resp-tool",
                "input": [{
                    "type": "custom_tool_call_output",
                    "call_id": "call-bridge",
                    "output": "ok"
                }],
                "stream": true
            }))
            .expect("paired custom tool continuation");
        let ResponsesWebsocketBridgeRequest::Http { body, .. } = follow_up else {
            panic!("expected HTTP bridge")
        };
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let input = body["input"].as_array().expect("expanded input");
        assert_eq!(input.len(), 3);
        assert_eq!(input[1]["type"], "custom_tool_call");
        assert_eq!(input[1]["call_id"], "call-bridge");
        assert_eq!(input[2]["type"], "custom_tool_call_output");
        assert_eq!(input[2]["call_id"], "call-bridge");
    }

    #[test]
    fn websocket_http_bridge_accepts_standard_tool_pairs_without_rewriting_them() {
        for (call_type, output_type) in [
            ("function_call", "function_call_output"),
            ("local_shell_call", "function_call_output"),
            ("custom_tool_call", "custom_tool_call_output"),
            ("shell_call", "shell_call_output"),
            ("computer_call", "computer_call_output"),
            ("apply_patch_call", "apply_patch_call_output"),
            ("tool_search_call", "tool_search_output"),
        ] {
            let input = serde_json::json!([
                {"type": call_type, "call_id": "call-standard", "action": {"commands": ["pwd"]}},
                {"type": output_type, "call_id": "call-standard", "output": [{"stdout": "ok"}]}
            ]);
            let mut state = ResponsesWebsocketBridgeState::default();
            let request = state
                .prepare(serde_json::json!({
                    "type": "response.create", "model": "gpt-test", "input": input
                }))
                .expect("standard Responses tool pair");
            let ResponsesWebsocketBridgeRequest::Http { body, .. } = request else {
                panic!("expected HTTP bridge");
            };
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["input"], input, "{call_type}");
            let items = input.as_array().unwrap();
            assert!(responses_websocket_has_orphaned_tool_output(&items[1..]));
            assert!(responses_websocket_has_orphaned_tool_output(&[
                items[1].clone(),
                items[0].clone()
            ]));
        }
        assert!(responses_websocket_has_orphaned_tool_output(&[
            serde_json::json!({"type":"shell_call","call_id":"same-id"}),
            serde_json::json!({"type":"computer_call_output","call_id":"same-id"})
        ]));
    }

    #[test]
    fn websocket_http_bridge_defers_unknown_tool_extensions_to_upstream() {
        let mut state = ResponsesWebsocketBridgeState::default();
        assert!(state
            .prepare(serde_json::json!({
                "type": "response.create", "model": "gpt-test", "input": [
                    {"type": "future_call_output", "call_id": "call-future", "output": "ok"},
                    {"type": "tool_search_output", "execution": "server", "tools": []}
                ]
            }))
            .is_ok());
    }

    #[test]
    fn websocket_http_bridge_leaves_server_side_tool_context_to_upstream() {
        for context in [
            serde_json::json!({"conversation": "conv-existing"}),
            serde_json::json!({"conversation": {"id": "conv-existing"}}),
            serde_json::json!({"previous_response_id": "resp-unseen"}),
        ] {
            let mut frame = serde_json::json!({
                "type": "response.create", "model": "gpt-test", "input": [{
                    "type": "shell_call_output", "call_id": "call-server", "output": []
                }]
            });
            frame
                .as_object_mut()
                .unwrap()
                .extend(context.as_object().unwrap().clone());
            let mut state = ResponsesWebsocketBridgeState::default();
            let request = state.prepare(frame).expect("upstream-owned history");
            let ResponsesWebsocketBridgeRequest::Http {
                body,
                reusable_history,
                ..
            } = request else {
                panic!("expected HTTP bridge");
            };
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert!(
                !reusable_history,
                "partial server history must not be locally replayed"
            );
            for (key, value) in context.as_object().unwrap() {
                assert_eq!(&body[key], value);
            }
        }
    }

    #[test]
    fn websocket_http_bridge_rejects_an_orphaned_self_contained_tool_output() {
        let mut state = ResponsesWebsocketBridgeState {
            history: vec![serde_json::json!({"role":"user","content":"question"})],
            last_response_id: Some("resp-missing-call".to_string()),
        };
        let result = state.prepare(serde_json::json!({
                "type": "response.create",
                "model": "gpt-test",
                "previous_response_id": "resp-missing-call",
                "input": [{
                    "type": "custom_tool_call_output",
                    "call_id": "call-missing",
                    "output": "result"
                }],
                "stream": true
            }));
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("orphaned tool output must fail before the upstream request"),
        };
        assert_eq!(error.0, "invalid_websocket_continuation");
    }

    #[test]
    fn websocket_route_uses_platform_when_local_priority_has_no_ready_route() {
        let mut config = default_config();
        config.account_device_api_key = "platform-device-key".to_string();
        config.prefer_local_supply = true;
        config.channels.clear();
        let shared = ProxyShared::from_config(normalize_config(config), Client::new());

        assert!(matches!(
            select_responses_websocket_route(
                &shared,
                &shared.config_snapshot(),
                &warp::http::HeaderMap::new(),
                br#"{"model":"gpt-test","input":[]}"#,
            ),
            ResponsesWebsocketRoute::Platform(PlatformModelRouteMode::Configured)
        ));
    }

    #[test]
    fn stopped_local_channel_rejects_new_turns_without_mutating_the_active_snapshot() {
        let mut config = default_config();
        config.channels[0].enabled = true;
        let active_channel = config.channels[0].clone();
        let shared = ProxyShared::from_config(config, Client::new());
        assert!(shared.local_channel_accepts_new_requests(&active_channel.id));
        shared.live_config.lock().unwrap().channels[0].enabled = false;
        assert!(!shared.local_channel_accepts_new_requests(&active_channel.id));
        assert!(active_channel.enabled, "an in-flight call keeps its admitted snapshot");
        shared.live_config.lock().unwrap().channels[0].enabled = true;
        assert!(shared.local_channel_accepts_new_requests(&active_channel.id));
    }

    #[test]
    fn websocket_route_keeps_http_bridge_for_a_convertible_local_channel() {
        let mut channel =
            channel_from_supplier("local-claude".to_string(), &default_supplier_config());
        channel.set_source_driver(crate::source_driver::SourceDriverId::ClaudeSubscription);
        channel.surface_bindings = crate::source_driver_surface_bindings(
            crate::source_driver::SourceDriverId::ClaudeSubscription,
            "",
        );
        channel.enabled = true;
        channel.models = vec!["gpt-test".to_string()];
        channel.public_model = "gpt-test".to_string();
        channel.upstream_model = "claude-test".to_string();

        let mut config = default_config();
        config.account_device_api_key = "platform-device-key".to_string();
        config.prefer_local_supply = true;
        config.channels = vec![channel];
        let shared = ProxyShared::from_config(normalize_config(config), Client::new());

        match select_responses_websocket_route(
            &shared,
            &shared.config_snapshot(),
            &warp::http::HeaderMap::new(),
            br#"{"model":"gpt-test","input":[]}"#,
        ) {
            ResponsesWebsocketRoute::HttpBridge("local_subscription_adapter") => {}
            ResponsesWebsocketRoute::HttpBridge(reason) => {
                panic!("unexpected HTTP bridge reason: {reason}")
            }
            ResponsesWebsocketRoute::Platform(_) => panic!("expected a local HTTP bridge route"),
            ResponsesWebsocketRoute::Native(_) => panic!("expected a converted local route"),
        }
    }

    #[test]
    fn websocket_route_keeps_a_native_local_subscription_when_available() {
        let mut channel =
            channel_from_supplier("local-openai".to_string(), &default_supplier_config());
        channel.set_source_driver(crate::source_driver::SourceDriverId::OpenAiSubscription);
        channel.surface_bindings = crate::source_driver_surface_bindings(
            crate::source_driver::SourceDriverId::OpenAiSubscription,
            "",
        );
        channel.enabled = true;
        channel.models = vec!["gpt-test".to_string()];
        channel.public_model = "gpt-test".to_string();
        channel.upstream_model = "gpt-test".to_string();

        let mut config = default_config();
        config.account_device_api_key = "platform-device-key".to_string();
        config.prefer_local_supply = true;
        config.channels = vec![channel];
        let shared = ProxyShared::from_config(normalize_config(config), Client::new());
        let mut headers = warp::http::HeaderMap::new();
        headers.insert("originator", "codex_vscode".parse().unwrap());
        headers.insert("user-agent", "codex_vscode/1.2.3".parse().unwrap());

        match select_responses_websocket_route(
            &shared,
            &shared.config_snapshot(),
            &headers,
            br#"{"model":"gpt-test","input":[]}"#,
        ) {
            ResponsesWebsocketRoute::Native(
                ResponsesWebsocketNativeRoute::OpenAiSubscription { .. },
            ) => {}
            ResponsesWebsocketRoute::Native(_) => panic!("expected an OpenAI subscription route"),
            ResponsesWebsocketRoute::HttpBridge(reason) => {
                panic!("unexpected HTTP bridge route: {reason}")
            }
            ResponsesWebsocketRoute::Platform(_) => panic!("expected a native local route"),
        }
    }

    fn many_subscription_routes(higher_priority: bool) -> (Arc<ProxyShared>, warp::http::HeaderMap) {
        let mut config = default_config();
        config.account_device_api_key = "platform-device-key".into();
        config.prefer_local_supply = true;
        config.channels = (0..128).map(|index| {
            let mut channel = channel_from_supplier(format!("ws-sticky-{index}"), &default_supplier_config());
            channel.set_source_driver(crate::source_driver::SourceDriverId::OpenAiSubscription);
            channel.surface_bindings = crate::source_driver_surface_bindings(
                crate::source_driver::SourceDriverId::OpenAiSubscription, "",
            );
            channel.enabled = true;
            channel.models = vec!["gpt-test".into()];
            channel.public_model = "gpt-test".into();
            channel.upstream_model = "gpt-test".into();
            channel.v2.local_priority = Some(if higher_priority && index == 0 { 1 } else { 2 });
            channel
        }).collect();
        let shared = Arc::new(ProxyShared::from_config(normalize_config(config), Client::new()));
        let mut headers = warp::http::HeaderMap::new();
        headers.insert("originator", "codex_vscode".parse().unwrap());
        headers.insert("user-agent", "codex_vscode/1.2.3".parse().unwrap());
        headers.insert("session_id", "ws-sticky-session".parse().unwrap());
        (shared, headers)
    }

    #[test]
    fn websocket_reconnect_reuses_sticky_route_and_reselects_only_healthy_higher_priority() {
        let body = br#"{"model":"gpt-test","input":[]}"#;
        for (higher_priority, recovering) in [(false, false), (true, false), (true, true)] {
            let (shared, headers) = many_subscription_routes(higher_priority);
            let promotion = local_responses_websocket_promotion(&shared, &headers, body, std::time::Instant::now()).unwrap();
            let stable_key = model_quota_route_key("ws-sticky-127", "gpt-test");
            shared.promote_local_model_route(
                &promotion.affinity_key, &stable_key, promotion.context, now_unix(), promotion.selected_at,
            );
            let select = || match select_responses_websocket_route(&shared, &shared.config_snapshot(), &headers, body) {
                ResponsesWebsocketRoute::Native(route) => route.channel().id.clone(),
                ResponsesWebsocketRoute::HttpBridge(reason) => panic!("unexpected bridge: {reason}"),
                ResponsesWebsocketRoute::Platform(_) => panic!("expected a native subscription route"),
            };
            assert_eq!(select(), "ws-sticky-127", "keep the stable route during cooldown");
            if recovering {
                let mut state = LocalModelQuotaRouteState::default();
                state.record_runtime_failure(now_unix(), 10, true);
                state.runtime_cooldown_until_unix = 0;
                shared.local_model_quota_routes.lock().unwrap()
                    .insert(model_quota_route_key("ws-sticky-0", "gpt-test"), state);
            }
            for _ in 0..128 {
                shared.local_model_route_preferences.lock().unwrap()
                    .get_mut(&promotion.affinity_key).unwrap().last_reselection_at_unix -= LOCAL_MODEL_RESELECTION_SECONDS;
                assert_eq!(select(), if higher_priority && !recovering { "ws-sticky-0" } else { "ws-sticky-127" });
                assert_eq!(
                    shared.preferred_local_model_route(&promotion.affinity_key, promotion.context, now_unix()),
                    Some(stable_key.clone()), "selection alone must not promote a route",
                );
            }
            let mut other_headers = headers.clone();
            other_headers.insert("session_id", "another-ws-session".parse().unwrap());
            let other = local_responses_websocket_promotion(&shared, &other_headers, body, std::time::Instant::now()).unwrap();
            assert!(shared.preferred_local_model_route(&other.affinity_key, other.context, now_unix()).is_none());
        }
    }

    #[tokio::test]
    async fn websocket_owner_constraint_does_not_replace_general_sticky_route() {
        let (shared, headers) = many_subscription_routes(false);
        let body = br#"{"model":"gpt-test","input":[]}"#;
        let promotion = local_responses_websocket_promotion(&shared, &headers, body, std::time::Instant::now()).unwrap();
        shared.promote_local_model_route(
            &promotion.affinity_key, &model_quota_route_key("ws-sticky-127", "gpt-test"),
            promotion.context, now_unix(), promotion.selected_at,
        );
        shared.local_resource_owners.bind_many(vec![LocalResourceOwner {
            key: LocalResourceOwnerKey {
                surface: crate::surface::ApiSurface::OpenAi,
                resource_type: "response".into(), resource_id: "resp_ws_sticky_owner".into(),
            },
            channel_id: "ws-sticky-0".into(), route_model: "gpt-test".into(), updated_at_unix: now_unix(),
        }]).await.unwrap();
        let owned_body = br#"{"model":"gpt-test","previous_response_id":"resp_ws_sticky_owner","input":[]}"#;
        match select_responses_websocket_route(&shared, &shared.config_snapshot(), &headers, owned_body) {
            ResponsesWebsocketRoute::Native(route) => assert_eq!(route.channel().id, "ws-sticky-0"),
            ResponsesWebsocketRoute::HttpBridge(reason) => panic!("unexpected owner bridge: {reason}"),
            ResponsesWebsocketRoute::Platform(_) => panic!("owner route should remain native"),
        }
        assert!(local_responses_websocket_promotion(&shared, &headers, owned_body, std::time::Instant::now()).is_none());
        assert_eq!(shared.preferred_local_model_route(&promotion.affinity_key, promotion.context, now_unix()),
            Some(model_quota_route_key("ws-sticky-127", "gpt-test")));
    }

    #[test]
    fn websocket_route_bridges_an_unverified_openai_api_channel() {
        let mut channel =
            channel_from_supplier("local-openai-api".to_string(), &default_supplier_config());
        channel.set_source_driver(crate::source_driver::SourceDriverId::OpenAiApi);
        channel.surface_bindings = crate::source_driver_surface_bindings(
            crate::source_driver::SourceDriverId::OpenAiApi,
            "https://api.openai.com/v1",
        );
        channel.enabled = true;
        channel.models = vec!["gpt-test".to_string()];
        channel.public_model = "gpt-test".to_string();
        channel.upstream_model = "gpt-test".to_string();

        let mut config = default_config();
        config.account_device_api_key = "platform-device-key".to_string();
        config.prefer_local_supply = true;
        config.channels = vec![channel];
        let shared = ProxyShared::from_config(normalize_config(config), Client::new());

        match select_responses_websocket_route(
            &shared,
            &shared.config_snapshot(),
            &warp::http::HeaderMap::new(),
            br#"{"model":"gpt-test","input":[]}"#,
        ) {
            ResponsesWebsocketRoute::HttpBridge("local_websocket_unverified") => {}
            ResponsesWebsocketRoute::HttpBridge(reason) => {
                panic!("unexpected HTTP bridge reason: {reason}")
            }
            ResponsesWebsocketRoute::Native(_) => panic!("unverified route must not use native WebSocket"),
            ResponsesWebsocketRoute::Platform(_) => panic!("expected a local HTTP bridge route"),
        }
    }

    #[test]
    fn market_enable_switch_and_priority_select_the_responses_websocket_source() {
        let mut channel =
            channel_from_supplier("local-openai".to_string(), &default_supplier_config());
        channel.set_source_driver(crate::source_driver::SourceDriverId::OpenAiSubscription);
        channel.surface_bindings = crate::source_driver_surface_bindings(
            crate::source_driver::SourceDriverId::OpenAiSubscription,
            "",
        );
        channel.enabled = true;
        channel.models = vec!["gpt-test".to_string()];
        channel.public_model = "gpt-test".to_string();
        channel.upstream_model = "gpt-test".to_string();

        let mut config = default_config();
        config.account_device_api_key = "platform-device-key".to_string();
        config.prefer_local_supply = false;
        config.channels = vec![channel];
        let shared = ProxyShared::from_config(normalize_config(config), Client::new());
        let mut headers = warp::http::HeaderMap::new();
        headers.insert("originator", "codex_vscode".parse().unwrap());
        headers.insert("user-agent", "codex_vscode/1.2.3".parse().unwrap());

        let body = br#"{"model":"gpt-test","input":[]}"#;
        assert!(matches!(select_responses_websocket_route(&shared, &shared.config_snapshot(), &headers, body), ResponsesWebsocketRoute::Platform(PlatformModelRouteMode::Configured)));
        shared.live_config.lock().unwrap().platform_supply_enabled = false;
        let config = shared.config_snapshot();
        assert!(matches!(select_responses_websocket_route(&shared, &config, &headers, body), ResponsesWebsocketRoute::Native(_)));
        assert!(!should_use_platform_native(&shared, &config, &headers, config.channels.first()));
        headers.insert(SKIP_LOCAL_SHORT_CIRCUIT_HEADER, "1".parse().unwrap());
        assert!(!platform_responses_websocket_allowed(&shared, &config, &headers));
    }

    #[test]
    fn websocket_route_honors_skip_local_when_a_local_route_exists() {
        let mut channel =
            channel_from_supplier("local-openai".to_string(), &default_supplier_config());
        channel.set_source_driver(crate::source_driver::SourceDriverId::OpenAiSubscription);
        channel.surface_bindings = crate::source_driver_surface_bindings(
            crate::source_driver::SourceDriverId::OpenAiSubscription,
            "",
        );
        channel.enabled = true;
        channel.models = vec!["gpt-test".to_string()];
        channel.public_model = "gpt-test".to_string();
        channel.upstream_model = "gpt-test".to_string();

        let mut config = default_config();
        config.account_device_api_key = "platform-device-key".to_string();
        config.prefer_local_supply = true;
        config.channels = vec![channel];
        let shared = ProxyShared::from_config(normalize_config(config), Client::new());
        let mut headers = warp::http::HeaderMap::new();
        headers.insert(SKIP_LOCAL_SHORT_CIRCUIT_HEADER, "true".parse().unwrap());

        assert!(matches!(
            select_responses_websocket_route(
                &shared,
                &shared.config_snapshot(),
                &headers,
                br#"{"model":"gpt-test","input":[]}"#,
            ),
            ResponsesWebsocketRoute::Platform(PlatformModelRouteMode::Configured)
        ));
    }

    #[test]
    fn websocket_route_uses_platform_when_the_configured_local_route_is_not_ready() {
        let mut channel =
            channel_from_supplier("local-openai".to_string(), &default_supplier_config());
        channel.set_source_driver(crate::source_driver::SourceDriverId::OpenAiSubscription);
        channel.surface_bindings = crate::source_driver_surface_bindings(
            crate::source_driver::SourceDriverId::OpenAiSubscription,
            "",
        );
        channel.enabled = true;
        channel.models = vec!["gpt-test".to_string()];
        channel.public_model = "gpt-test".to_string();
        channel.upstream_model = "gpt-test".to_string();

        let mut config = default_config();
        config.account_device_api_key = "platform-device-key".to_string();
        config.prefer_local_supply = true;
        config.channels = vec![channel.clone()];
        let shared = ProxyShared::from_config(normalize_config(config), Client::new());
        shared
            .local_channel_readiness
            .lock()
            .expect("readiness")
            .insert(channel.id, false);

        assert!(matches!(
            select_responses_websocket_route(
                &shared,
                &shared.config_snapshot(),
                &warp::http::HeaderMap::new(),
                br#"{"model":"gpt-test","input":[]}"#,
            ),
            ResponsesWebsocketRoute::Platform(PlatformModelRouteMode::Configured)
        ));
    }

    #[test]
    fn websocket_route_keeps_http_bridge_without_platform_credentials_or_local_routes() {
        let mut config = default_config();
        config.account_device_api_key.clear();
        config.prefer_local_supply = true;
        config.channels.clear();
        let shared = ProxyShared::from_config(normalize_config(config), Client::new());

        assert!(matches!(
            select_responses_websocket_route(
                &shared,
                &shared.config_snapshot(),
                &warp::http::HeaderMap::new(),
                br#"{"model":"gpt-test","input":[]}"#,
            ),
            ResponsesWebsocketRoute::HttpBridge("platform_duplex_unavailable")
        ));
    }

    #[test]
    fn websocket_route_does_not_escape_an_explicit_force_local_request() {
        let mut config = default_config();
        config.account_device_api_key = "platform-device-key".to_string();
        config.channels.clear();
        let shared = ProxyShared::from_config(normalize_config(config), Client::new());
        let mut headers = warp::http::HeaderMap::new();
        headers.insert(USE_LOCAL_SHORT_CIRCUIT_HEADER, "true".parse().unwrap());

        assert!(matches!(
            select_responses_websocket_route(
                &shared,
                &shared.config_snapshot(),
                &headers,
                br#"{"model":"gpt-test","input":[]}"#,
            ),
            ResponsesWebsocketRoute::HttpBridge("platform_duplex_unavailable")
        ));
    }

    #[test]
    fn openai_subscription_websocket_request_uses_adapter_identity_and_native_context() {
        let mut headers = warp::http::HeaderMap::new();
        headers.insert("x-codex-installation-id", "caller-device".parse().unwrap());
        headers.insert("originator", "codex_vscode".parse().unwrap());
        headers.insert("user-agent", "codex_vscode/1.2.3".parse().unwrap());
        headers.insert("session-id", "session-1".parse().unwrap());
        headers.insert(
            "openai-beta",
            "responses_websockets=2026-02-06".parse().unwrap(),
        );
        let request = openai_subscription_websocket_request(
            "http://127.0.0.1:18080/backend-api/codex/responses",
            "subscription-token",
            &serde_json::json!({"account_id":"account-1"}),
            &headers,
        )
        .expect("subscription WebSocket request");

        assert_eq!(request.uri().scheme_str(), Some("ws"));
        assert!(!request.headers().contains_key("x-codex-installation-id"));
        assert_eq!(request.headers()["authorization"], "Bearer subscription-token");
        assert_eq!(request.headers()["chatgpt-account-id"], "account-1");
        let identity = active_codex_identity();
        assert_eq!(request.headers()["originator"], identity.originator);
        assert_eq!(request.headers()["user-agent"], identity.user_agent);
        assert_eq!(request.headers()["version"], identity.version);
        assert_eq!(request.headers()["session-id"], "session-1");
        assert_eq!(
            request.headers()["openai-beta"],
            "responses_websockets=2026-02-06"
        );
        for version in ["0.120.0", "0.154.0", "0.200.0"] {
            let user_agent = format!("codex_vscode/{version}");
            headers.insert("user-agent", user_agent.parse().unwrap());
            headers.insert("version", version.parse().unwrap());
            headers.insert("openai-beta", "responses=future-v9".parse().unwrap());
            let request = openai_subscription_websocket_request(
                "http://127.0.0.1:18080/backend-api/codex/responses",
                "subscription-token", &serde_json::json!({}), &headers,
            ).unwrap();
            assert_eq!(request.headers()["user-agent"], identity.user_agent);
            assert_eq!(request.headers()["version"], identity.version);
            assert_eq!(request.headers()["openai-beta"], "responses=future-v9");
        }
        headers.insert("originator", "custom_gateway".parse().unwrap());
        headers.insert("user-agent", "custom_gateway/1".parse().unwrap());
        let request = openai_subscription_websocket_request(
            "http://127.0.0.1:18080/backend-api/codex/responses",
            "subscription-token", &serde_json::json!({}), &headers,
        ).unwrap();
        assert_eq!(request.headers()["openai-beta"], RESPONSES_WEBSOCKET_BETA);
    }

    #[tokio::test]
    async fn subscription_identity_codex_websocket_wire_preserves_context_and_tool_calls() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::{Message, handshake::server::{Request, Response}};
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let call = r#"{"type":"response.function_call_arguments.done","name":"probe","arguments":"{}","call_id":"fixture-call"}"#;
        let input = r#"{"type":"response.create","input":"fixture","tools":[{"type":"function","name":"probe","parameters":{"type":"object","properties":{}}}],"tool_choice":"required"}"#;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_hdr_async(socket, move |request: &Request, response: Response| {
                tx.send(request.headers().clone()).unwrap();
                Ok(response)
            }).await.unwrap();
            assert_eq!(socket.next().await.unwrap().unwrap().into_text().unwrap(), input);
            socket.send(Message::Text(call.into())).await.unwrap();
        });
        let mut inbound = warp::http::HeaderMap::new();
        inbound.insert("originator", "codex_vscode".parse().unwrap());
        inbound.insert("user-agent", "codex_vscode/9.9.9".parse().unwrap());
        inbound.insert("session-id", "fixture-session".parse().unwrap());
        inbound.insert("x-codex-turn-state", "fixture-state".parse().unwrap());
        inbound.insert("x-codex-exclude", "tools".parse().unwrap());
        inbound.insert("x-codex-exclude-stream-fields", "reasoning.added.encrypted_content".parse().unwrap());
        inbound.insert("authorization", "Bearer must-not-forward".parse().unwrap());
        let request = openai_subscription_websocket_request(&format!("http://{address}/responses"),
            "fixture-token", &serde_json::json!({"account_id":"fixture-account"}), &inbound).unwrap();
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), tokio_tungstenite::connect_async(request)).await.unwrap().unwrap();
        socket.send(Message::Text(input.into())).await.unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(5), socket.next()).await.unwrap().unwrap().unwrap();
        assert_eq!(reply.into_text().unwrap(), call);
        let received = rx.await.unwrap();
        let identity = active_codex_identity();
        assert_eq!(received["originator"], identity.originator);
        assert_eq!(received["user-agent"], identity.user_agent);
        assert_eq!(received["version"], identity.version);
        assert_eq!(received["session-id"], "fixture-session");
        assert_eq!(received["x-codex-turn-state"], "fixture-state");
        assert_eq!(received["x-codex-exclude"], "tools");
        assert_eq!(received["x-codex-exclude-stream-fields"], "reasoning.added.encrypted_content");
        assert_eq!(received["authorization"], "Bearer fixture-token");
        server.await.unwrap();
    }

    #[tokio::test]
    #[ignore = "uses one short response on the existing Dev Codex subscription over WebSocket"]
    async fn live_dev_codex_subscription_identity_websocket_smoke() -> Result<()> {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        let root = crate::home_dir().join(".const-api-dev").canonicalize()?;
        let config: ClientConfig = serde_json::from_slice(&std::fs::read(root.join("client.json"))?)?;
        let channel = config.channels.into_iter().find(|channel| channel.source_driver() == crate::source_driver::SourceDriverId::OpenAiSubscription)
            .context("Dev Codex subscription missing")?;
        let path = std::path::PathBuf::from(&channel.subscription.credential_ref).canonicalize()?;
        anyhow::ensure!(path.starts_with(&root), "test only reads Dev credentials");
        let credential: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
        anyhow::ensure!(!crate::detection::credential_needs_refresh(&credential), "Dev credential needs refresh; test does not write credentials");
        let token = credential["access_token"].as_str().context("missing access token")?;
        let model = "gpt-6-luna";
        anyhow::ensure!(channel.models.iter().any(|id| id == model), "smoke model is not in Dev channel");
        let mut headers = warp::http::HeaderMap::new();
        headers.insert("originator", "codex_vscode".parse()?);
        headers.insert("user-agent", "codex_vscode/0.163.0".parse()?);
        headers.insert("session-id", format!("dev-identity-smoke-{}", crate::now_unix()).parse()?);
        let request = openai_subscription_websocket_request(crate::CODEX_RESPONSES_URL, token, &credential, &headers)?;
        tokio::time::timeout(Duration::from_secs(60), async {
            let (mut socket, handshake) = tokio_tungstenite::connect_async(request).await?;
            println!("Dev Codex WebSocket: handshake HTTP={}, model={model}", handshake.status());
            let body = serde_json::json!({"type":"response.create","model":model,"instructions":"Reply OK only.",
                "input":[{"role":"user","content":"Reply OK."}],"reasoning":{"effort":"low"},"tools":[],"store":false,"stream":true});
            socket.send(Message::Text(body.to_string().into())).await?;
            let mut output = String::new();
            while let Some(frame) = socket.next().await {
                let frame = frame?;
                let Message::Text(text) = frame else { continue; };
                let event: serde_json::Value = serde_json::from_str(&text)?;
                match event["type"].as_str() {
                    Some("response.output_text.delta") => output.push_str(event["delta"].as_str().unwrap_or_default()),
                    Some("response.completed") => {
                        println!("Dev Codex WebSocket: completed, output_tokens={}", event["response"]["usage"]["output_tokens"]);
                        socket.close(None).await?;
                        anyhow::ensure!(output.contains("OK"), "unexpected WebSocket smoke response");
                        return Ok(());
                    }
                    Some("error" | "response.failed") => {
                        let message = crate::upstream_failure::error_object(&event)
                            .and_then(|(_, error)| error.get("message"))
                            .and_then(serde_json::Value::as_str).unwrap_or("no upstream message");
                        anyhow::bail!("Dev Codex WebSocket error: {}; no retry", crate::upstream_failure::safe_excerpt(message));
                    }
                    _ => {}
                }
            }
            anyhow::bail!("Dev Codex WebSocket closed without completion")
        }).await.context("Dev Codex WebSocket smoke timed out")?
    }

    #[test]
    fn http_surface_websocket_request_applies_the_channel_user_agent_override() {
        let mut channel =
            channel_from_supplier("http-surface".to_string(), &default_supplier_config());
        channel.v2.user_agent_profile = crate::channel_user_agent::PROFILE_OPENCODE.into();
        let target = crate::channel_surface::preferred_channel_surface_target(&channel)
            .expect("HTTP surface target");
        let mut headers = warp::http::HeaderMap::new();
        headers.insert("user-agent", "caller/7".parse().unwrap());

        headers.insert("x-codex-exclude", "usage".parse().unwrap());
        headers.append("x-codex-exclude-stream-fields", "reasoning.done.encrypted_content".parse().unwrap());
        headers.append("x-codex-exclude-stream-fields", "delta.sequence_number".parse().unwrap());
        let request = responses_websocket_upstream_request(&channel, &target, &headers)
            .expect("HTTP surface WebSocket request");

        assert!(!request.headers().contains_key("x-codex-exclude"));
        assert_eq!(request.headers()["x-codex-exclude-stream-fields"], "delta.sequence_number");
        assert_eq!(request.headers()["user-agent"], "opencode/1.18.31");
    }

    #[test]
    fn openai_subscription_live_sideband_uses_codex_path_and_oauth_identity() {
        let mut headers = warp::http::HeaderMap::new();
        headers.insert("originator", "codex_vscode".parse().unwrap());
        headers.insert("user-agent", "codex_vscode/1.2.3".parse().unwrap());
        headers.insert("x-oai-attestation", "attestation".parse().unwrap());
        let request = openai_subscription_live_websocket_request(
            Some("rtc_live_1"),
            "",
            "subscription-token",
            &serde_json::json!({"account_id":"account-1"}),
            &headers, Default::default(),
        )
        .expect("subscription Live sideband request");

        assert_eq!(request.uri().scheme_str(), Some("wss"));
        assert_eq!(request.uri().path(), "/v1/live/rtc_live_1");
        assert_eq!(request.headers()["authorization"], "Bearer subscription-token");
        assert_eq!(request.headers()["chatgpt-account-id"], "account-1");
        assert_eq!(request.headers()["openai-alpha"], "quicksilver=v2");
        assert_eq!(request.headers()["originator"], active_codex_identity().originator);
        // A VS Code attestation is not paired with the adapter's TUI identity.
        assert!(!request.headers().contains_key("x-oai-attestation"));
        assert!(!request.headers().contains_key("openai-beta"));
    }

    #[test]
    fn openai_subscription_live_standalone_preserves_the_model_and_query() {
        let request = openai_subscription_live_websocket_request(
            None,
            "model=gpt-live-future-codex&future=1",
            "subscription-token",
            &serde_json::json!({"account_id":"account-1"}),
            &warp::http::HeaderMap::new(), Default::default(),
        ).expect("standalone Live request");
        assert_eq!(request.uri().path(), "/v1/live");
        assert_eq!(request.uri().query(), Some("model=gpt-live-future-codex&future=1"));
        assert_eq!(request.headers()["authorization"], "Bearer subscription-token");
        assert_eq!(request.headers()["openai-alpha"], "quicksilver=v2");
        let default = openai_subscription_live_websocket_request(
            None, "", "token", &serde_json::json!({}), &warp::http::HeaderMap::new(), Default::default(),
        ).expect("default Live request");
        assert_eq!(default.uri().query(), Some("model=gpt-live-1.1-codex"));
    }

    /// Opens and immediately closes a Voice socket. No audio, model request,
    /// token refresh, or credential write is performed.
    #[tokio::test]
    #[ignore = "requires CONST_API_LIVE_OPENAI_CREDENTIAL; real subscription Voice handshake only"]
    async fn live_codex_subscription_voice_handshake() -> Result<()> {
        let path = std::env::var("CONST_API_LIVE_OPENAI_CREDENTIAL")?;
        let credential: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
        let token = credential["access_token"].as_str()
            .ok_or_else(|| anyhow!("credential has no access token"))?;
        let request = openai_subscription_live_websocket_request(
            None, "", token, &credential, &warp::http::HeaderMap::new(), Default::default(),
        )?;
        let mut socket = match connect_codex_live_websocket_request(request).await {
            Ok(socket) => socket,
            Err(error) => return Err(anyhow!(
                "Voice handshake failed, HTTP status={:?}", responses_websocket_error_status(&error),
            )),
        };
        eprintln!("Codex Voice standalone WebSocket: HTTP 101; no audio or generation sent");
        let _ = tokio::time::timeout(WEBSOCKET_CLOSE_TIMEOUT, socket.close(None)).await;
        Ok(())
    }

    #[tokio::test]
    async fn codex_live_sideband_reuses_the_subscription_call_owner() {
        let mut config = default_config();
        config.endpoints.clear();
        let mut channel = channel_from_supplier(
            "live-subscription".to_string(),
            &default_supplier_config(),
        );
        channel.set_source_driver(crate::source_driver::SourceDriverId::OpenAiSubscription);
        channel.enabled = true;
        config.channels = vec![channel.clone()];
        let shared = ProxyShared::from_config(normalize_config(config), Client::new());
        shared
            .local_channel_readiness
            .lock()
            .expect("readiness")
            .insert(channel.id.clone(), true);
        shared
            .local_resource_owners
            .bind_many(vec![LocalResourceOwner {
                key: LocalResourceOwnerKey {
                    surface: crate::surface::ApiSurface::OpenAi,
                    resource_type: "realtime_call".to_string(),
                    resource_id: "rtc_owned".to_string(),
                },
                channel_id: channel.id.clone(),
                route_model: "gpt-live-1-codex".to_string(),
                updated_at_unix: now_unix(),
            }])
            .await
            .expect("bind Live owner");

        let selected = select_native_duplex_channel(
            &shared,
            &shared.config_snapshot(),
        &warp::http::HeaderMap::new(),
            NativeDuplexKind::OpenAiLive,
            "/v1/live/rtc_owned",
            "",
            Some(&channel.id),
        )
        .expect("select subscription owner");
        assert_eq!(selected.id, channel.id);
        assert_eq!(
            crate::channel_executor::execution_kind_for_source(selected.source_driver())
                .expect("execution kind"),
            crate::source_driver::ExecutionKind::OpenAiSubscription
        );

        let mut market_only = warp::http::HeaderMap::new();
        market_only.insert(SKIP_LOCAL_SHORT_CIRCUIT_HEADER, "1".parse().unwrap());
        let excluded = select_native_duplex_channel(
            &shared, &shared.config_snapshot(), &market_only, NativeDuplexKind::OpenAiLive,
            "/v1/live/rtc_owned", "", Some(&channel.id),
        );
        assert_eq!(excluded.unwrap_err().0, "local_route_excluded");
    }

    #[test]
    fn websocket_input_price_limit_uses_standard_reference_for_native_route_and_each_bound_turn() {
        let mut channel = channel_from_supplier("priced-openai".to_string(), &default_supplier_config());
        channel.set_source_driver(crate::source_driver::SourceDriverId::OpenAiSubscription);
        channel.surface_bindings = crate::source_driver_surface_bindings(
            crate::source_driver::SourceDriverId::OpenAiSubscription, "",
        );
        channel.enabled = true;
        channel.share_enabled = false;
        channel.models = vec!["gpt-5.2-codex".into()];
        channel.public_model = "gpt-5.2-codex".into();
        channel.upstream_model = channel.public_model.clone();
        channel.price_ratio = 1.0;
        let mut config = default_config();
        config.platform_supply_enabled = false;
        config.max_input_price_usd_per_1m = Some(1.75);
        config.channels = vec![channel.clone()];
        let shared = ProxyShared::from_config(normalize_config(config), Client::new());
        let mut config = (*shared.config_snapshot()).clone();
        let body = br#"{"model":"gpt-5.2-codex","input":[]}"#;
        let mut headers = warp::http::HeaderMap::new();
        headers.insert("originator", "codex_vscode".parse().unwrap());
        headers.insert("user-agent", "codex_vscode/1.2.3".parse().unwrap());
        assert!(matches!(select_responses_websocket_route(&shared, &config, &headers, body),
            ResponsesWebsocketRoute::Native(_)));
        assert!(bound_responses_price_rejection(&config, &channel, &channel.public_model, body).is_none());
        let fast = br#"{"service_tier":"priority","input":[]}"#;
        let expected = crate::local_pricing::format_input_price_limit_message(
            &channel.public_model, 1.75, 3.5, &channel.public_model,
            crate::local_pricing::current_display_cny_per_usd(),
        );
        // The priority tier may cost more at execution time, but the limit
        // uses the standard short-context reference tariff.
        assert!(bound_responses_price_rejection(&config, &channel, &channel.public_model, fast)
            .is_none());
        config.channels[0].price_ratio = 2.0;
        assert!(matches!(select_responses_websocket_route(&shared, &config, &headers, body),
            ResponsesWebsocketRoute::HttpBridge("input_price_limit_exceeded")));
        assert_eq!(bound_responses_price_rejection(&config, &channel, &channel.public_model, body)
            .as_deref(), Some(expected.as_str()));
        config.max_input_price_usd_per_1m = None;
        assert!(bound_responses_price_rejection(&config, &channel, &channel.public_model, fast).is_none());
    }

    #[test]
    fn select_native_duplex_channel_applies_local_max_input_price_limit_including_owner() {
        let mut channel =
            channel_from_supplier("local-realtime".to_string(), &default_supplier_config());
        channel.set_source_driver(crate::source_driver::SourceDriverId::OpenAiApi);
        channel.surface_bindings = crate::source_driver_surface_bindings(
            crate::source_driver::SourceDriverId::OpenAiApi,
            "https://api.openai.com/v1",
        );
        for binding in &mut channel.surface_bindings {
            binding.verification.state = "verified".to_string();
        }
        channel.enabled = true;
        channel.models = vec!["gpt-realtime-expensive".to_string()];
        channel.public_model = "gpt-realtime-expensive".to_string();
        channel.share_enabled = false;
        channel.price_ratio = 0.5;
        channel.upstream_model = "gpt-realtime-expensive".to_string();
        channel.capability_profiles.push(crate::model::ChannelCapabilityProfile {
            protocol: "openai_responses".to_string(),
            model_pattern: "gpt-realtime-expensive".to_string(),
            catalog_input_usd_per_1m: Some(8.0),
            catalog_metadata: true,
            ..Default::default()
        });

        let mut config = default_config();
        config.prefer_local_supply = true;
        config.max_input_price_usd_per_1m = Some(3.0);
        config.channels = vec![channel];
        let mut ready = HashMap::new();
        ready.insert("local-realtime".to_string(), true);
        let live = Arc::new(crate::config::LiveClientConfig::new(config.clone()));
        let shared = ProxyShared::with_platform_api_key(
            config.clone(),
            Client::new(),
            Arc::new(StdMutex::new(String::new())),
            live,
            Arc::new(StdMutex::new(ready)),
        );

        let selected = select_native_duplex_channel(
            &shared,
            &config,
        &warp::http::HeaderMap::new(),
            NativeDuplexKind::OpenAiRealtime,
            NativeDuplexKind::OpenAiRealtime.route_path(),
            "gpt-realtime-expensive",
            None,
        );
        let (code, message) = selected.expect_err("unshared realtime price exceeds cap");
        assert_eq!(code, "input_price_limit_exceeded");
        assert_eq!(message, crate::local_pricing::format_input_price_limit_message(
            "gpt-realtime-expensive", 3.0, 4.0, "gpt-realtime-expensive",
            crate::local_pricing::current_display_cny_per_usd(),
        ));
        let result = select_native_duplex_channel(
        &shared, &config, &warp::http::HeaderMap::new(), NativeDuplexKind::OpenAiRealtime,
            NativeDuplexKind::OpenAiRealtime.route_path(), "gpt-realtime-expensive", Some("local-realtime"),
        );
        assert_eq!(result.unwrap_err().0, "input_price_limit_exceeded");
        config.max_input_price_usd_per_1m = Some(4.0);
        assert!(select_native_duplex_channel(
        &shared, &config, &warp::http::HeaderMap::new(), NativeDuplexKind::OpenAiRealtime,
            NativeDuplexKind::OpenAiRealtime.route_path(), "gpt-realtime-expensive", None,
        ).is_ok());
    }

    #[test]
    fn rustls_handshake_failures_keep_the_tls_error_cause() {
        use tokio_tungstenite::tungstenite::Error;
        let rejected = std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer),
        );
        assert_eq!(responses_ws_io_cause(&Error::Io(rejected)), "tls_error");
        assert_eq!(
            responses_ws_io_cause(&Error::Io(std::io::ErrorKind::UnexpectedEof.into())),
            "connect_error"
        );
    }

    /// The fields of a TLS ClientHello that make up its JA3/JA4 fingerprint,
    /// minus per-connection randomness, key shares and the server name.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct ClientHelloShape {
        cipher_suites: Vec<u16>,
        extensions: Vec<u16>,
        groups: Vec<u16>,
        signature_algorithms: Vec<u16>,
        versions: Vec<u16>,
        alpn: Vec<String>,
    }

    fn parse_client_hello(record: &[u8]) -> ClientHelloShape {
        fn take<'a>(bytes: &mut &'a [u8], count: usize) -> &'a [u8] {
            let (head, tail) = bytes.split_at(count);
            *bytes = tail;
            head
        }
        fn prefixed<'a>(bytes: &mut &'a [u8], prefix: usize) -> &'a [u8] {
            let length = take(bytes, prefix)
                .iter()
                .fold(0usize, |acc, byte| (acc << 8) | usize::from(*byte));
            take(bytes, length)
        }
        fn u16s(bytes: &[u8]) -> Vec<u16> {
            bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
                // GREASE placeholders (0x?a?a) change per connection.
                .filter(|value| value & 0x0f0f != 0x0a0a)
                .collect()
        }

        assert_eq!(record[0], 22, "first record is a TLS handshake");
        let mut body = &record[5..];
        assert_eq!(take(&mut body, 1), [1], "handshake message is a ClientHello");
        let mut hello = prefixed(&mut body, 3);
        take(&mut hello, 2 + 32);
        prefixed(&mut hello, 1);
        let cipher_suites = u16s(prefixed(&mut hello, 2));
        prefixed(&mut hello, 1);
        let mut extensions_bytes = prefixed(&mut hello, 2);

        let mut shape = ClientHelloShape {
            cipher_suites,
            extensions: Vec::new(),
            groups: Vec::new(),
            signature_algorithms: Vec::new(),
            versions: Vec::new(),
            alpn: Vec::new(),
        };
        while !extensions_bytes.is_empty() {
            let kind = u16::from_be_bytes([extensions_bytes[0], extensions_bytes[1]]);
            take(&mut extensions_bytes, 2);
            let mut data = prefixed(&mut extensions_bytes, 2);
            if kind & 0x0f0f == 0x0a0a {
                continue;
            }
            shape.extensions.push(kind);
            match kind {
                10 => shape.groups = u16s(prefixed(&mut data, 2)),
                13 => shape.signature_algorithms = u16s(prefixed(&mut data, 2)),
                43 => shape.versions = u16s(prefixed(&mut data, 1)),
                16 => {
                    let mut names = prefixed(&mut data, 2);
                    while !names.is_empty() {
                        shape
                            .alpn
                            .push(String::from_utf8_lossy(prefixed(&mut names, 1)).into_owned());
                    }
                }
                _ => {}
            }
        }
        shape
    }

    /// Reads only the first TLS record, then drops the connection, so the
    /// client under test never completes a handshake or reaches a real server.
    async fn capture_client_hello(listener: tokio::net::TcpListener) -> Vec<u8> {
        use tokio::io::AsyncReadExt;
        let (mut stream, _) = listener.accept().await.expect("accept TLS client");
        let mut record = vec![0u8; 5];
        stream.read_exact(&mut record).await.expect("TLS record header");
        let length = usize::from(u16::from_be_bytes([record[3], record[4]]));
        record.resize(5 + length, 0);
        stream.read_exact(&mut record[5..]).await.expect("ClientHello body");
        record
    }

    async fn capture_with<F, Fut>(connect: F) -> ClientHelloShape
    where
        F: FnOnce(u16) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("TLS capture listener");
        let port = listener.local_addr().expect("capture address").port();
        let capture = tokio::spawn(capture_client_hello(listener));
        connect(port).await;
        let record = tokio::time::timeout(Duration::from_secs(5), capture)
            .await
            .expect("the client never sent a ClientHello")
            .expect("capture task");
        parse_client_hello(&record)
    }

    async fn upstream_websocket_client_hello(live: bool) -> ClientHelloShape {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        capture_with(|port| async move {
            let request = format!("wss://localhost:{port}/v1/responses")
                .into_client_request()
                .expect("capture request");
            // The capture closes the socket, so this fails after the ClientHello.
            if live {
                let _ = connect_codex_live_websocket_request(request).await;
            } else {
                let _ = connect_codex_responses_websocket_request(request).await;
            }
        })
        .await
    }

    async fn reqwest_client_hello() -> ClientHelloShape {
        capture_with(|port| async move {
            let client = reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("reqwest client");
            let _ = client.get(format!("https://localhost:{port}/")).send().await;
        })
        .await
    }

    async fn subscription_https_client_hello() -> ClientHelloShape {
        capture_with(|port| async move {
            let client = crate::openai_transport::http_client(
                &reqwest::Client::new(),
                "https://chatgpt.com/backend-api/codex/responses",
                &serde_json::json!({"account_id":"tls-capture-fixture"}),
            ).expect("production subscription HTTP client");
            let _ = client.get(format!("https://localhost:{port}/")).send().await;
        }).await
    }

    fn rustls_reference_client_hello(provider: rustls::crypto::CryptoProvider) -> ClientHelloShape {
        use rustls_platform_verifier::BuilderVerifierExt as _;
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .with_platform_verifier()
            .expect("platform verifier")
            .with_no_client_auth();
        let name = rustls::pki_types::ServerName::try_from("localhost")
            .expect("server name")
            .to_owned();
        let mut connection =
            rustls::ClientConnection::new(Arc::new(config), name).expect("client connection");
        let mut record = Vec::new();
        connection.write_tls(&mut record).expect("serialize ClientHello");
        parse_client_hello(&record)
    }

    fn describe_client_hello(label: &str, shape: &ClientHelloShape) {
        let hex = |values: &[u16]| {
            values
                .iter()
                .map(|value| format!("{value:04x}"))
                .collect::<Vec<_>>()
                .join(",")
        };
        println!(
            "[client-hello] {label}\n  ciphers[{}]={}\n  extensions[{}]={}\n  groups={}\n  sigalgs={}\n  versions={}\n  alpn={:?}",
            shape.cipher_suites.len(),
            hex(&shape.cipher_suites),
            shape.extensions.len(),
            hex(&shape.extensions),
            hex(&shape.groups),
            hex(&shape.signature_algorithms),
            hex(&shape.versions),
            shape.alpn,
        );
    }

    /// The Codex client family presents rustls (aws-lc-rs). The application also
    /// carries ring for QUIC, so the upstream WebSocket must name its provider
    /// instead of following an ambient process default.
    #[tokio::test]
    async fn upstream_websocket_handshake_uses_rustls_aws_lc_provider() {
        let websocket = upstream_websocket_client_hello(false).await;
        let live = upstream_websocket_client_hello(true).await;
        let mut provider = rustls::crypto::aws_lc_rs::default_provider();
        provider.kx_groups.sort_by_key(|group| group.name() != rustls::NamedGroup::X25519MLKEM768);
        let aws_lc = rustls_reference_client_hello(provider);
        assert_eq!(aws_lc.groups.first(), Some(&0x11ec), "Codex standard build prefers X25519MLKEM768");
        let ring = rustls_reference_client_hello(rustls::crypto::ring::default_provider());
        describe_client_hello("upstream websocket", &websocket);
        describe_client_hello("subscription Live websocket", &live);
        describe_client_hello("rustls + aws-lc-rs reference", &aws_lc);
        describe_client_hello("rustls + ring reference", &ring);

        assert_ne!(aws_lc, ring, "the two providers must be distinguishable here");
        assert_eq!(websocket.cipher_suites, aws_lc.cipher_suites);
        assert_eq!(websocket.groups, aws_lc.groups);
        assert_eq!(websocket.signature_algorithms, aws_lc.signature_algorithms);
        assert_eq!(websocket.versions, aws_lc.versions);
        // rustls may randomize extension order per ClientHello. Verify the
        // advertised extension set while keeping order in the diagnostic output.
        let sorted = |values: &[u16]| {
            let mut values = values.to_vec();
            values.sort_unstable();
            values
        };
        assert_eq!(sorted(&websocket.extensions), sorted(&aws_lc.extensions));
        // The upgrade is HTTP/1.1; offering h2 here would be a different client.
        assert!(websocket.alpn.is_empty());
        assert_eq!(live.cipher_suites, websocket.cipher_suites);
        assert_eq!(live.groups, websocket.groups);
        assert_eq!(live.signature_algorithms, websocket.signature_algorithms);
        assert_eq!(live.versions, websocket.versions);
        assert_eq!(sorted(&live.extensions), sorted(&websocket.extensions));
        assert!(live.alpn.is_empty());
    }

    // Called only by the isolated transport child; other tests may install a
    // process-wide provider for their own QUIC servers.
    pub(super) async fn subscription_https_provider_is_stable_after_quic_setup() {
        assert!(rustls::crypto::CryptoProvider::get_default().is_none());
        let registry_tls = crate::http_client::websocket_tls_config();
        assert!(registry_tls.alpn_protocols.is_empty(), "ordinary WS upgrades use HTTP/1.1");
        assert_eq!(
            registry_tls.crypto_provider().kx_groups.iter().map(|group| group.name()).collect::<Vec<_>>(),
            rustls::crypto::aws_lc_rs::default_provider().kx_groups.iter().map(|group| group.name()).collect::<Vec<_>>()
        );
        assert!(rustls::crypto::CryptoProvider::get_default().is_none());
        let before = subscription_https_client_hello().await;
        let mut pinned = crate::supplier::parse_supplier_quic_url("quic://pin.example:443").unwrap();
        pinned.cert_sha256 = Some([7; 32]);
        for target in [
            crate::supplier::parse_supplier_quic_url("quic://localhost:443").unwrap(),
            pinned,
            crate::supplier::parse_supplier_quic_url("quic://roots.example:443").unwrap(),
        ] {
            let config = crate::supplier::rustls_client_config_for_supplier_quic(&target);
            assert_eq!(config.alpn_protocols, [b"const-api-supplier/1".to_vec()]);
            let groups: Vec<_> = config.crypto_provider().kx_groups.iter()
                .map(|group| group.name()).collect();
            let ring_groups: Vec<_> = rustls::crypto::ring::default_provider().kx_groups.iter()
                .map(|group| group.name()).collect();
            assert_eq!(groups, ring_groups, "QUIC must retain its own ring provider");
            assert!(
                rustls::crypto::CryptoProvider::get_default().is_none(),
                "QUIC must not install a process-wide provider"
            );
        }
        let after = subscription_https_client_hello().await;
        let mut provider = rustls::crypto::aws_lc_rs::default_provider();
        provider.kx_groups.sort_by_key(|group| group.name() != rustls::NamedGroup::X25519MLKEM768);
        let aws_lc = rustls_reference_client_hello(provider);
        assert_eq!(aws_lc.groups.first(), Some(&0x11ec), "Codex standard build prefers X25519MLKEM768");
        for https in [before, after] {
            assert_eq!(https.cipher_suites, aws_lc.cipher_suites);
            assert_eq!(https.groups, aws_lc.groups);
            assert_eq!(https.signature_algorithms, aws_lc.signature_algorithms);
            assert_eq!(https.versions, aws_lc.versions);
            // HTTPS keeps HTTP/2 negotiation instead of inheriting the WS profile.
            assert_eq!(https.alpn, ["h2", "http/1.1"]);
        }
    }

    /// Prints the handshake of each client side by side for comparison.
    /// Run with `--ignored --nocapture`; it depends on process-global state.
    #[tokio::test]
    #[ignore = "diagnostic output, not an assertion"]
    async fn report_client_hello_shapes() {
        describe_client_hello("upstream websocket", &upstream_websocket_client_hello(false).await);
        describe_client_hello("reqwest", &reqwest_client_hello().await);
        describe_client_hello(
            "rustls + aws-lc-rs reference",
            &rustls_reference_client_hello(rustls::crypto::aws_lc_rs::default_provider()),
        );
        let _ = rustls::crypto::ring::default_provider().install_default();
        describe_client_hello("reqwest after ring is the default", &reqwest_client_hello().await);
        describe_client_hello(
            "rustls + ring reference",
            &rustls_reference_client_hello(rustls::crypto::ring::default_provider()),
        );
    }
}
