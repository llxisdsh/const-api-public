//! One short retry at the provider boundary, before forwarding or accounting.
//! A transport error, a generic 5xx or a stream that has started is not proof
//! that the provider rejected execution.
use super::{UpstreamTransportError, probe_budget_active};
use crate::upstream_failure::{self, MAX_OBSERVATION_BYTES};
use futures_util::StreamExt;
use http_body_util::{BodyExt, BodyStream, StreamBody};
use reqwest::{RequestBuilder, Response, ResponseBuilderExt};
use serde_json::Value;
use std::time::Duration;

const MAX_WAIT: Duration = Duration::from_secs(1);

fn delay(status: u16, raw: &str, mut wait: Duration) -> Option<Duration> {
    if raw.len() > MAX_OBSERVATION_BYTES
        || probe_budget_active()
        || !matches!(status, 200 | 429 | 500..=599)
    {
        return None;
    }
    let failure = if let Ok(value) = serde_json::from_str::<Value>(raw) {
        let (envelope, error) = upstream_failure::error_object(&value).unwrap_or((&value, &value));
        if status < 400 && !matches!(value["type"].as_str(), Some("error" | "response.failed")) {
            return None;
        }
        // A numeric wrapper (notably 429) must not hide the more specific
        // account, policy, or authentication error in the other field.
        if ["code", "type"]
            .iter()
            .filter_map(|key| error[*key].as_str())
            .any(|kind| {
                let kind = kind.to_ascii_lowercase();
                crate::upstream_failure::responses_spend_limit_code(&kind)
                    || [
                        "quota",
                        "billing",
                        "usage_limit",
                        "usagelimit",
                        "credit",
                        "budget",
                        "captcha",
                        "authentication",
                        "invalid_api_key",
                        "invalid_request",
                        "permission_denied",
                        "policy_violation",
                        "websocket_connection_limit",
                    ]
                    .iter()
                    .any(|word| kind.contains(word))
            })
        {
            return None;
        }
        for object in [&value, envelope, error] {
            if status < 400
                && ["status", "status_code", "code"]
                    .iter()
                    .filter_map(|key| object[*key].as_u64())
                    .any(|code| (400..500).contains(&code) && code != 429)
            {
                return None;
            }
            if [
                "usage",
                "usageMetadata",
                "output",
                "choices",
                "candidates",
                "content",
            ]
            .iter()
            .any(|key| {
                object
                    .get(*key)
                    .is_some_and(|v| !v.is_null() && v.as_array().is_none_or(|a| !a.is_empty()))
            }) {
                return None;
            }
            for key in ["retry_after", "retry_after_seconds"] {
                if let Some(v) = object.get(key) {
                    let seconds = v.as_f64().or_else(|| v.as_str()?.parse().ok())?;
                    wait = wait.max(Duration::try_from_secs_f64(seconds).ok()?);
                }
            }
        }
        if error["details"].as_array().is_some_and(|list| {
            list.iter().any(|item| {
                item["@type"]
                    .as_str()
                    .is_some_and(|ty| ty.ends_with("/google.rpc.QuotaFailure"))
            })
        }) {
            return None;
        }
        upstream_failure::observe_value(status, &value, None)?
    } else {
        upstream_failure::observe(status, raw, &[], None)?
    };
    let message = failure.message.to_ascii_lowercase();
    if !matches!(failure.cause.as_str(), "rate_limited" | "model_capacity")
        && !matches!(
            failure.rule_id.as_str(),
            "availability.overload_rejection.v1" | "availability.policy_capacity.v1"
        )
        && !(matches!(failure.cause.as_str(), "provider_overload" | "unknown")
            && message.trim().trim_end_matches('.')
                == "selected model is at capacity. please try a different model")
    {
        return None;
    }
    if [
        "quota",
        "usage limit",
        "credit balance",
        "billing",
        "captcha",
        "配额",
        "额度",
        "余额",
        "风控",
    ]
    .iter()
    .any(|term| message.contains(term))
    {
        return None;
    }
    if let Some(seconds) = failure.retry_after_seconds {
        wait = wait.max(Duration::from_secs(seconds.try_into().ok()?));
    }
    (wait <= MAX_WAIT).then(|| wait.max(Duration::from_millis(rand::random_range(250..=450))))
}

pub(crate) fn event_delay(raw: &str) -> Option<Duration> {
    delay(200, raw, Duration::ZERO)
}

pub(crate) fn handshake_delay(response: &http::Response<Option<Vec<u8>>>) -> Option<Duration> {
    let status = response.status().as_u16();
    let raw = std::str::from_utf8(response.body().as_deref().unwrap_or_default()).ok()?;
    delay(status, raw, header_wait(response.headers())?)
}

fn header_wait(headers: &http::HeaderMap) -> Option<Duration> {
    let mut wait = Duration::ZERO;
    for value in headers.get_all("retry-after") {
        let value = value.to_str().ok()?;
        let seconds = upstream_failure::retry_after(&[("retry-after", value)], crate::now_unix())?;
        wait = wait.max(Duration::from_secs(seconds.try_into().ok()?));
    }
    for value in headers.get_all("retry-after-ms") {
        wait = wait.max(Duration::from_millis(value.to_str().ok()?.parse().ok()?));
    }
    (wait <= MAX_WAIT).then_some(wait)
}

// Peek only through the first SSE event or a small HTTP error. On every
// non-retry path put back the original frames, including errors and trailers.
async fn inspect(response: Response) -> Result<Response, Duration> {
    let status = response.status().as_u16();
    let sse = status == 200
        && response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("text/event-stream"));
    if !sse
        && (!matches!(status, 429 | 500..=599)
            || response
                .content_length()
                .is_some_and(|n| n > MAX_OBSERVATION_BYTES as u64))
    {
        return Ok(response);
    }
    let Some(wait) = header_wait(response.headers()) else {
        return Ok(response);
    };
    let mut builder = http::Response::builder().url(response.url().clone());
    let original: http::Response<reqwest::Body> = response.into();
    let (mut parts, mut body) = original.into_parts();
    parts
        .extensions
        .extend(std::mem::take(builder.extensions_mut().unwrap()));
    let mut prefix = Vec::new();
    let mut bytes = Vec::new();
    let mut decoder = crate::protocol::stream::SseDecoder::default();
    let peek = async {
        let mut size = 0usize;
        while let Some(frame) = body.frame().await {
            prefix.push(frame);
            if prefix.len() > 256 {
                return None;
            }
            let frame = prefix.last()?.as_ref().ok()?;
            let Some(data) = frame.data_ref() else {
                continue;
            };
            size = size.checked_add(data.len())?;
            if size > MAX_OBSERVATION_BYTES {
                return None;
            }
            if sse {
                let events = decoder.push(data).ok()?;
                if let Some(first) = events.first() {
                    if events.iter().skip(1).any(|event| event.data != "[DONE]") {
                        return None;
                    }
                    if first.event.as_deref().is_some_and(|name| {
                        !matches!(name, "error" | "response.failed" | "message")
                    }) {
                        return None;
                    }
                    // Gemini and Chat Completions can omit the event type.
                    if let Ok(mut value) = serde_json::from_str::<Value>(&first.data)
                        && value.get("type").is_none()
                        && value["error"].is_object()
                    {
                        value["type"] = "error".into();
                        return delay(status, &value.to_string(), wait);
                    }
                    return delay(status, &first.data, wait);
                }
            } else {
                bytes.extend_from_slice(data);
            }
        }
        if sse {
            return None;
        }
        delay(status, std::str::from_utf8(&bytes).ok()?, wait)
    };
    if let Ok(Some(delay)) = tokio::time::timeout(Duration::from_millis(250), peek).await {
        return Err(delay);
    }
    let frames = futures_util::stream::iter(prefix).chain(BodyStream::new(body));
    Ok(http::Response::from_parts(parts, reqwest::Body::wrap(StreamBody::new(frames))).into())
}

/// Shared across token refresh, dialect adjustments and alternate endpoints.
#[derive(Default)]
pub(crate) struct CapacityRetry {
    pub(crate) used: bool,
    disabled: bool,
}

impl CapacityRetry {
    pub(crate) fn for_inference(enabled: bool) -> Self {
        Self {
            used: false,
            disabled: !enabled,
        }
    }

    async fn check(&mut self, response: Response) -> Option<Response> {
        if self.disabled || self.used || probe_budget_active() {
            return Some(response);
        }
        match inspect(response).await {
            Ok(response) => Some(response),
            Err(delay) => {
                self.used = true;
                tokio::time::sleep(delay).await;
                None
            }
        }
    }

    pub(crate) async fn run<E, F: Future<Output = Result<Response, E>>>(
        &mut self,
        send: impl Fn() -> F,
    ) -> Result<Response, E> {
        let response = send().await?;
        match self.check(response).await {
            Some(response) => Ok(response),
            None => send().await,
        }
    }

    pub(crate) async fn send(
        &mut self,
        request: RequestBuilder,
        channel: Option<&crate::model::ChannelConfig>,
    ) -> Result<Response, UpstreamTransportError> {
        let send = |request| async move {
            match channel {
                Some(channel) => super::send_for_channel(request, channel).await,
                None => super::send(request).await,
            }
        };
        if self.disabled || self.used || probe_budget_active() {
            return send(request).await;
        }
        let Some(replay) = request.try_clone() else {
            return send(request).await;
        };
        let response = send(request).await?;
        match self.check(response).await {
            Some(response) => Ok(response),
            None => send(replay).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn response(status: u16, content: &'static str, body: impl Into<reqwest::Body>) -> Response {
        http::Response::builder()
            .status(status)
            .url("https://example.test/v1/responses".parse().unwrap())
            .header("content-type", content)
            .header("x-test", "a")
            .header("x-test", "b")
            .extension(42u32)
            .body(body.into())
            .unwrap()
            .into()
    }

    #[test]
    fn only_explicit_transient_rejections_are_eligible() {
        for (status, raw) in [
            (429, "too many requests"),
            (429, r#"{"error":{"code":"rate_limit_exceeded"}}"#),
            (503, r#"{"error":{"code":"server_is_overloaded"}}"#),
            (529, r#"{"error":{"type":"overloaded_error"}}"#),
            (
                200,
                r#"{"type":"error","error":{"code":"server_is_overloaded"}}"#,
            ),
            (
                200,
                r#"{"type":"error","status":429,"body":{"error":{"code":"rate_limit_exceeded"}}}"#,
            ),
            (
                200,
                r#"{"type":"response.failed","response":{"output":[],"status_details":{"error":{"code":"server_is_overloaded"}}}}"#,
            ),
        ] {
            let pause = delay(status, raw, Duration::ZERO).unwrap();
            assert!((250..=450).contains(&pause.as_millis()));
        }
        for (status, raw) in [
            (429, r#"{"error":{"code":"insufficient_quota"}}"#),
            (
                429,
                r#"{"error":{"code":429,"type":"usage_limit_reached"}}"#,
            ),
            (429, r#"{"error":{"type":"FreeUsageLimitError"}}"#),
            (
                429,
                r#"{"error":{"code":"rate_limit_exceeded","retry_after_seconds":3}}"#,
            ),
            (
                429,
                r#"{"error":{"type":"rate_limit_error","resets_in_seconds":300}}"#,
            ),
            (
                429,
                r#"{"error":{"code":429,"details":[{"@type":"type.googleapis.com/google.rpc.QuotaFailure"}]}}"#,
            ),
            (429, "Insufficient quota"),
            (401, "invalid credential"),
            (403, "captcha verification required"),
            (500, r#"{"error":{"type":"server_error"}}"#),
            (502, "Bad Gateway"),
            (503, "unavailable"),
            (
                200,
                r#"{"type":"error","status":403,"error":{"code":"server_is_overloaded"}}"#,
            ),
            (
                200,
                r#"{"type":"error","error":{"code":"server_is_overloaded","headers":{"Retry-After":"21"}}}"#,
            ),
            (
                200,
                r#"{"type":"error","error":{"code":"websocket_connection_limit_reached"}}"#,
            ),
            (
                200,
                r#"{"type":"response.output_text.delta","error":{"code":"server_is_overloaded"}}"#,
            ),
            (
                200,
                r#"{"type":"response.failed","response":{"output":[{}],"error":{"code":"server_is_overloaded"}}}"#,
            ),
            (
                200,
                r#"{"type":"response.failed","response":{"usage":{"output_tokens":9},"error":{"code":"server_is_overloaded"}}}"#,
            ),
        ] {
            assert!(
                delay(status, raw, Duration::ZERO).is_none(),
                "{status} {raw}"
            );
        }
    }

    #[tokio::test]
    async fn limits_and_probes_bypass_retry_and_keep_the_original_response() {
        let mut upgrade = http::Response::builder().status(429).body(None).unwrap();
        assert!(handshake_delay(&upgrade).is_some());
        upgrade
            .headers_mut()
            .insert("retry-after", "5".parse().unwrap());
        assert!(handshake_delay(&upgrade).is_none());
        for (name, value) in [("retry-after", "20"), ("retry-after-ms", "1500")] {
            let mut original = response(429, "application/json", "rate limited");
            original.headers_mut().insert(name, value.parse().unwrap());
            let kept = inspect(original).await.unwrap();
            assert_eq!(kept.headers()[name], value);
            assert_eq!(kept.text().await.unwrap(), "rate limited");
        }
        let mut original = response(429, "application/json", "rate limited");
        original
            .headers_mut()
            .insert("retry-after", "1".parse().unwrap());
        assert_eq!(inspect(original).await.unwrap_err(), MAX_WAIT);
        let calls = AtomicUsize::new(0);
        let send = || async {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok::<_, ()>(response(429, "application/json", "rate limited"))
        };
        let mut retry = CapacityRetry::default();
        let (result, _) = super::super::with_probe_budget(2, retry.run(send)).await;
        assert_eq!(result.unwrap().status(), 429);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!retry.used);
    }

    #[tokio::test]
    async fn early_sse_failure_can_retry_once_but_output_is_never_replayed() {
        let calls = AtomicUsize::new(0);
        let mut retry = CapacityRetry::default();
        let source = || async {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            let frames = futures_util::stream::iter([
                Ok::<_, std::io::Error>("data: {\"type\":\"error\","),
                Ok("\"error\":{\"code\":\"server_is_overloaded\"}}\n\n"),
            ]);
            if n == 0 {
                Ok::<_, ()>(response(
                    200,
                    "text/event-stream",
                    reqwest::Body::wrap_stream(frames),
                ))
            } else {
                Ok(response(429, "text/plain", "final rejection"))
            }
        };
        let last = retry.run(source).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(last.status(), 429);
        assert_eq!(last.text().await.unwrap(), "final rejection");

        let stream = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\ndata: {\"type\":\"error\",\"error\":{\"code\":429}}\n\n";
        let kept = inspect(response(200, "text/event-stream", stream))
            .await
            .unwrap();
        assert_eq!(kept.url().path(), "/v1/responses");
        assert_eq!(kept.headers().get_all("x-test").iter().count(), 2);
        assert_eq!(kept.extensions().get::<u32>(), Some(&42));
        assert_eq!(kept.text().await.unwrap(), stream);
    }
}
