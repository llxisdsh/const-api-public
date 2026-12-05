//! Local channel history for upstream HTTP exchanges. Probes and the retained
//! subscription adapters have separate entry points and accounting.
use super::{
    SupplierUpstreamUsageAccumulator, append_subscription_usage_record, provider_kind_for_driver,
    set_record_cache_usage, upstream_image_usage_from_value, upstream_usage_from_value,
};
use crate::model::ChannelConfig;
use crate::source_driver::SourceDriverId;
use bytes::Bytes;
use http_body::{Body, Frame, SizeHint};
use reqwest::{Response, ResponseBuilderExt};
use serde_json::{Value, json};
use std::{
    pin::Pin,
    task::{Context, Poll},
    time::Instant,
};

tokio::task_local! {
    pub(crate) static INGRESS: &'static str;
}

pub(crate) struct Call {
    record: Value,
    started: Instant,
    usage_protocol: String,
    driver: SourceDriverId,
    content: Content,
    status: u16,
    bytes: u64,
    first_byte_ms: Option<u128>,
    passthrough: bool,
}

enum Content {
    BytesOnly,
    Json(Vec<u8>),
    LargeJson(ReceiptJson),
    Stream(Box<SupplierUpstreamUsageAccumulator>),
}

// Keep the JSON structure and usage fields when an answer or base64 image is
// larger than the observation window. Elide whole long strings, including escape
// sequences split across frames. Only this local diagnostic projection is changed.
#[derive(Default)]
pub(super) struct ReceiptJson {
    bytes: Vec<u8>,
    string_start: Option<usize>,
    escaped: bool,
    elided: bool,
}

impl ReceiptJson {
    pub(super) fn push(&mut self, mut chunk: &[u8]) -> bool {
        const MAX_STRING: usize = 4096;
        let limit = crate::upstream_failure::MAX_OBSERVATION_BYTES;
        while !chunk.is_empty() {
            if self.escaped {
                if !self.elided {
                    self.bytes.push(chunk[0]);
                }
                self.escaped = false;
                chunk = &chunk[1..];
                continue;
            }
            let n = chunk
                .iter()
                .position(|&b| b == b'"' || (self.string_start.is_some() && b == b'\\'))
                .unwrap_or(chunk.len());
            if let Some(start) = self.string_start
                && !self.elided
                && self.bytes.len() - start + n > MAX_STRING
            {
                self.bytes.truncate(start);
                self.bytes.extend_from_slice(b"...");
                self.elided = true;
            }
            if !self.elided {
                if n > limit.saturating_sub(self.bytes.len()) {
                    return false;
                }
                self.bytes.extend_from_slice(&chunk[..n]);
            }
            let Some((&delimiter, rest)) = chunk[n..].split_first() else {
                break;
            };
            if delimiter == b'"' {
                self.bytes.push(delimiter);
                self.string_start = if self.string_start.is_some() {
                    None
                } else {
                    Some(self.bytes.len())
                };
                self.elided = false;
            } else {
                if !self.elided {
                    self.bytes.push(delimiter);
                }
                self.escaped = true;
            }
            if self.bytes.len() > limit {
                return false;
            }
            chunk = rest;
        }
        self.bytes.len() <= limit
    }

    pub(super) fn value(&self) -> Option<Value> {
        serde_json::from_slice(&self.bytes).ok()
    }
}

impl std::io::Write for ReceiptJson {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.push(bytes) {
            Ok(bytes.len())
        } else {
            Err(std::io::Error::other(
                "diagnostic JSON exceeds observation limit",
            ))
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// Serde can buffer a whole string while deciding that a provider's optional
// field is not an object. Clip strings before decoding a disk-backed receipt.
// Only the unfinished string must stay here between reads.
pub(super) struct ReceiptReader<R> {
    source: R,
    json: ReceiptJson,
    ready: std::ops::Range<usize>,
}

impl<R: std::io::BufRead> ReceiptReader<R> {
    pub(super) fn new(source: R) -> Self {
        Self {
            source,
            json: ReceiptJson::default(),
            ready: 0..0,
        }
    }
}

impl<R: std::io::BufRead> std::io::Read for ReceiptReader<R> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        while self.ready.is_empty() && !out.is_empty() {
            let consumed = self.ready.end;
            self.json.bytes.drain(..consumed);
            if let Some(start) = &mut self.json.string_start {
                *start -= consumed;
            }
            let chunk = self.source.fill_buf()?;
            let n = chunk.len().min(64 * 1024);
            if !self.json.push(&chunk[..n]) {
                return Err(std::io::Error::other("invalid diagnostic JSON buffer size"));
            }
            self.source.consume(n);
            self.ready = 0..if n == 0 {
                self.json.bytes.len()
            } else {
                self.json.string_start.unwrap_or(self.json.bytes.len())
            };
            if n == 0 {
                // Let the JSON decoder report an unterminated final string.
                self.json.string_start = None;
                break;
            }
        }
        let n = self.ready.len().min(out.len());
        out[..n].copy_from_slice(&self.json.bytes[self.ready.start..self.ready.start + n]);
        self.ready.start += n;
        Ok(n)
    }
}

impl Call {
    pub(crate) fn start(
        channel: &ChannelConfig,
        path: &str,
        model: &str,
        upstream_model: &str,
        protocol: &str,
        inbound_bytes: Option<usize>,
        sent_bytes: Option<usize>,
        stream: bool,
        passthrough: bool,
    ) -> Option<Self> {
        let ingress = INGRESS.try_with(|value| *value).ok()?;
        let inbound_protocol = super::protocol_for_path(path);
        let usage_protocol = if super::openai_subscription_image_operation(path).is_some() {
            "openai_images"
        } else {
            crate::openrouter::usage_protocol(channel, protocol)
        };
        Some(Self {
            record: json!({
                "direction": "local_supplier", "ingress": ingress,
                "provider": provider_kind_for_driver(channel.source_driver()),
                "channel_id": channel.id, "channel": channel.name, "supplier_unit_id": channel.node_id,
                "path": path.split('?').next(), "model": model, "upstream_model": upstream_model,
                "inbound_protocol": inbound_protocol, "target_protocol": inbound_protocol,
                "upstream_protocol": protocol, "upstream_transport": "http", "stream": stream,
                "inbound_request_bytes": inbound_bytes, "upstream_request_bytes": sent_bytes,
                "request_bytes": sent_bytes,
            }),
            started: Instant::now(),
            usage_protocol: usage_protocol.to_owned(),
            driver: channel.source_driver(),
            content: Content::BytesOnly,
            status: 0,
            bytes: 0,
            first_byte_ms: None,
            passthrough,
        })
    }

    pub(crate) fn response(
        call: Option<Self>,
        result: anyhow::Result<Response>,
    ) -> anyhow::Result<Response> {
        let Some(mut call) = call else { return result };
        let response = match result {
            Ok(response) => response,
            Err(error) => {
                let timeout = error.chain().any(|cause| {
                    cause
                        .downcast_ref::<crate::upstream_transport::UpstreamTransportError>()
                        .is_some_and(|error| error.is_timeout())
                });
                call.finish(if timeout { 504 } else { 502 }, "upstream_request_failed");
                return Err(error);
            }
        };
        call.observe_headers(response.status().as_u16(), response.headers());
        let mut builder = http::Response::builder().url(response.url().clone());
        let original: http::Response<reqwest::Body> = response.into();
        let (mut parts, inner) = original.into_parts();
        if let Some(extensions) = builder.extensions_mut() {
            parts.extensions.extend(std::mem::take(extensions));
        }
        let mut body = ObservedBody {
            inner: Box::pin(inner),
            call: Some(call),
        };
        if body.inner.is_end_stream() {
            body.finish(0, "");
        }
        Ok(http::Response::from_parts(parts, reqwest::Body::wrap(body)).into())
    }

    fn observe_headers(&mut self, status: u16, headers: &reqwest::header::HeaderMap) {
        self.status = status;
        let content_type = headers
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let stream = content_type.contains("event-stream") || content_type.contains("ndjson");
        self.record["upstream_stream"] = json!(stream);
        self.record["upstream_http_headers_ms"] = json!(self.started.elapsed().as_millis());
        let encoded = headers
            .get_all(reqwest::header::CONTENT_ENCODING)
            .iter()
            .any(|v| {
                v.to_str().map_or(true, |s| {
                    s.split(',')
                        .any(|s| !s.trim().eq_ignore_ascii_case("identity"))
                })
            });
        self.content = if encoded {
            // A decoder removes Content-Encoding when it actually decodes the entity.
            Content::BytesOnly
        } else if stream {
            Content::Stream(Box::new(SupplierUpstreamUsageAccumulator::new(
                &self.usage_protocol,
            )))
        } else if content_type.contains("json") || status >= 400 {
            Content::Json(Vec::new())
        } else {
            Content::BytesOnly
        };
    }

    fn push(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.first_byte_ms
            .get_or_insert_with(|| self.started.elapsed().as_millis());
        self.bytes += bytes.len() as u64;
        match &mut self.content {
            Content::Stream(acc) => acc.push(bytes),
            Content::Json(body)
                if self.bytes <= crate::upstream_failure::MAX_OBSERVATION_BYTES as u64 =>
            {
                body.extend_from_slice(bytes)
            }
            Content::Json(body) => {
                let mut receipt = ReceiptJson::default();
                self.content = if receipt.push(body) && receipt.push(bytes) {
                    Content::LargeJson(receipt)
                } else {
                    Content::BytesOnly
                };
            }
            Content::LargeJson(receipt) => {
                if !receipt.push(bytes) {
                    self.content = Content::BytesOnly;
                }
            }
            Content::BytesOnly => {}
        }
    }

    fn into_record(mut self, failure_status: u16, error_kind: &str) -> Value {
        let model = self.record["upstream_model"].as_str();
        let (usage, failure) = match self.content {
            Content::Stream(acc) => acc.finish_observed(model),
            Content::Json(bytes) | Content::LargeJson(ReceiptJson { bytes, .. }) => {
                // Extract only a structured remote error. Never log arbitrary body text.
                serde_json::from_slice(&bytes)
                    .ok()
                    .map_or((None, None), |mut value: Value| {
                        let usage = if self.usage_protocol == "openai_images" {
                            // Match the image adapter's public receipt while keeping raw
                            // wire size and timing. OpenRouter's equivalent tokens are not usage.
                            if let Some(fields) = value.as_object_mut() {
                                if self.driver == SourceDriverId::Openrouter {
                                    if let Some(raw) = fields.remove("usage")
                                        && let Some(cost) =
                                            crate::channel_executor::openrouter_image_cost(&raw)
                                    {
                                        fields.insert("usage".into(), json!({"cost":cost}));
                                    }
                                } else if self.driver == SourceDriverId::SiliconflowApi
                                    && fields.get("data").is_none_or(Value::is_null)
                                    && let Some(images) =
                                        fields.get("images").and_then(Value::as_array)
                                {
                                    let data =
                                        crate::channel_executor::siliconflow_image_outputs(images);
                                    fields.insert("data".into(), Value::Array(data));
                                }
                            }
                            upstream_image_usage_from_value(&value)
                        } else {
                            upstream_usage_from_value(&self.usage_protocol, &value)
                        };
                        (
                            usage,
                            crate::upstream_failure::observe_value(self.status, &value, model),
                        )
                    })
            }
            Content::BytesOnly => (None, None),
        };
        let failure = failure.or_else(|| {
            (self.status >= 400)
                .then(|| crate::upstream_failure::observe_value(self.status, &Value::Null, model))
                .flatten()
        });
        let status = if self.status >= 400 {
            self.status
        } else if let Some(failure) = &failure {
            failure.effective_status()
        } else if failure_status > 0 {
            failure_status
        } else {
            self.status
        };
        let ok = (200..300).contains(&status);
        let ts_ms = crate::now_unix_millis();
        let row = &mut self.record;
        row["ts"] = json!(ts_ms / 1000);
        row["ts_ms"] = json!(ts_ms);
        row["status"] = json!(status);
        row["ok"] = json!(ok);
        if !ok {
            row["upstream_response_received"] = json!(self.status != 0);
        }
        let fallback = if !ok && error_kind.is_empty() {
            "upstream_http_error"
        } else {
            error_kind
        };
        row["error_kind"] = json!(failure.as_ref().map_or(fallback, |f| f.cause.as_str()));
        row["error"] = json!(
            failure
                .as_ref()
                .map(|f| f.message.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(fallback)
        );
        row["latency_ms"] = json!(self.started.elapsed().as_millis());
        row["first_body_chunk_ms"] = json!(self.first_byte_ms);
        row["response_wire_bytes"] = json!(self.bytes);
        if self.passthrough && ok {
            row["response_body_bytes"] = json!(self.bytes);
        }
        let input = usage.as_ref().and_then(|u| u.input_tokens);
        row["input_tokens"] = json!(input);
        row["output_tokens"] = json!(usage.as_ref().and_then(|u| u.output_tokens));
        row["usage_source"] = json!(if usage.as_ref().is_some_and(|u| u.has_usage_counters()) {
            "upstream"
        } else {
            "unavailable"
        });
        set_record_cache_usage(
            row,
            usage.as_ref(),
            input.map(|n| i64::try_from(n).unwrap_or(i64::MAX)),
            ok,
        );
        self.record
    }

    fn finish(self, failure_status: u16, error_kind: &str) {
        if let Err(error) =
            append_subscription_usage_record(&self.into_record(failure_status, error_kind))
        {
            log::warn!("could not save local channel call: {error}");
        }
    }
}

struct ObservedBody {
    inner: Pin<Box<reqwest::Body>>,
    call: Option<Call>,
}

impl ObservedBody {
    fn finish(&mut self, status: u16, reason: &str) {
        if let Some(call) = self.call.take() {
            call.finish(status, reason);
        }
    }
}

impl Body for ObservedBody {
    type Data = Bytes;
    type Error = reqwest::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let frame = self.inner.as_mut().poll_frame(cx);
        if let Poll::Ready(Some(Ok(frame))) = &frame
            && let (Some(data), Some(call)) = (frame.data_ref(), self.call.as_mut())
        {
            call.push(data);
        }
        if matches!(frame, Poll::Ready(Some(Err(_)))) {
            let kind = if self
                .call
                .as_ref()
                .is_some_and(|call| matches!(call.content, Content::Stream(_)))
            {
                "upstream_stream_read_failed"
            } else {
                "upstream_body_read_failed"
            };
            self.finish(502, kind);
        } else if matches!(frame, Poll::Ready(None)) || self.inner.is_end_stream() {
            self.finish(0, "");
        }
        frame
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }
    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

impl Drop for ObservedBody {
    fn drop(&mut self) {
        self.finish(499, "response_body_dropped");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_call(protocol: &str, driver: SourceDriverId) -> Call {
        Call {
            record: json!({}),
            started: Instant::now(),
            usage_protocol: protocol.into(),
            driver,
            content: Content::BytesOnly,
            status: 0,
            bytes: 0,
            first_byte_ms: None,
            passthrough: true,
        }
    }

    #[test]
    fn opaque_encoding_never_becomes_an_error_or_usage_receipt() {
        use reqwest::header::{CONTENT_ENCODING, CONTENT_TYPE, HeaderMap};
        let mut call = test_call("openai_responses", SourceDriverId::Openrouter);
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, "Application/JSON".parse().unwrap());
        headers.append(CONTENT_ENCODING, "Identity".parse().unwrap());
        call.observe_headers(200, &headers);
        assert!(matches!(call.content, Content::Json(_)));
        headers.append(CONTENT_ENCODING, "gzip, br".parse().unwrap());
        call.observe_headers(200, &headers);
        assert!(matches!(call.content, Content::BytesOnly));
        let body = br#"{"error":{"code":"rate_limit_exceeded"},"usage":{"input_tokens":8}}"#;
        call.push(body);
        let row = call.into_record(0, "");
        assert_eq!(row["status"], 200);
        assert_eq!(row["response_wire_bytes"], body.len());
        assert_eq!(row["usage_source"], "unavailable");
    }

    #[test]
    fn large_responses_keep_real_usage_across_escaped_and_split_strings() {
        let content = "large \"private\" answer\\\n".repeat(18000);
        let body = serde_json::to_vec(&json!({
            "output_text":content, "usage":{"input_tokens":23, "output_tokens":45}
        }))
        .unwrap();
        let mut call = test_call("openai_responses", SourceDriverId::Openrouter);
        call.status = 200;
        call.content = Content::Json(Vec::new());
        for chunk in body.chunks(59) {
            call.push(chunk);
        }
        let Content::LargeJson(receipt) = &call.content else {
            panic!("missing receipt")
        };
        assert!(receipt.bytes.len() < 128);
        let row = call.into_record(0, "");
        assert_eq!(row["input_tokens"], 23);
        assert_eq!(row["output_tokens"], 45);
        assert_eq!(row["response_body_bytes"], body.len());
        assert!(!row.to_string().contains("private"));
    }

    #[test]
    fn image_history_counts_delivered_outputs_without_gateway_equivalent_tokens() {
        let image = "A".repeat(crate::upstream_failure::MAX_OBSERVATION_BYTES * 3);
        for (driver, payload) in [
            (
                SourceDriverId::Openrouter,
                json!({
                    "data":[{"b64_json":image}],"usage":{"prompt_tokens":600,"completion_tokens":900,"cost":0.03}
                }),
            ),
            (
                SourceDriverId::SiliconflowApi,
                json!({"images":[{"url":"https://example.test/image"},{"error":"filtered"}]}),
            ),
        ] {
            let mut call = test_call("openai_images", driver);
            call.status = 200;
            call.content = Content::Json(Vec::new());
            let body = serde_json::to_vec(&payload).unwrap();
            for chunk in body.chunks(79_001) {
                call.push(chunk);
            }
            let row = call.into_record(0, "");
            assert_eq!(row["response_wire_bytes"], body.len());
            assert!(row["input_tokens"].is_null());
            assert!(row["output_tokens"].is_null());
            let meters = row["usage_meters"].as_array().unwrap();
            assert_eq!(meters.len(), 1);
            assert_eq!(meters[0]["meter_kind"], "image_output_unit");
            assert_eq!(meters[0]["quantity"], 1);
            assert_eq!(meters[0]["quantity_scale"], 1);
        }
    }

    #[tokio::test]
    async fn observation_only_covers_user_traffic_and_keeps_private_bytes_out_of_records() {
        let channel = crate::config::channel_from_supplier(
            "history-test".into(),
            &crate::config::default_supplier_config(),
        );
        let start = || {
            Call::start(
                &channel,
                "/v1/responses?private=query",
                "model",
                "model",
                "openai_responses",
                Some(10),
                Some(11),
                true,
                true,
            )
        };
        assert!(start().is_none());
        INGRESS.scope("local_proxy", async {
            let mut rejected = start().unwrap();
            rejected.status = 429;
            rejected.content = Content::Json(Vec::new());
            rejected.push(b"private unstructured error");
            let row = rejected.into_record(0, "");
            assert_eq!(row["status"], 429);
            assert_eq!(row["error_kind"], "rate_limited");
            assert_eq!(row["path"], "/v1/responses");
            assert!(!row.to_string().contains("private"));

            let mut sse = start().unwrap();
            sse.status = 200;
            sse.content = Content::Stream(Box::new(SupplierUpstreamUsageAccumulator::new("openai_responses")));
            sse.push(b"data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"rate_limit_exceeded\",\"message\":\"rate limited\"}}}\n\n");
            let row = sse.into_record(0, "");
            assert_eq!(row["ok"], false);
            assert_eq!(row["status"], 429);
            assert!(row["cache_base_input_tokens"].is_null());

            let mut partial = start().unwrap();
            partial.status = 200;
            partial.content = Content::Json(Vec::new());
            partial.push(&vec![b'x'; crate::upstream_failure::MAX_OBSERVATION_BYTES + 1]);
            assert!(matches!(partial.content, Content::BytesOnly));
            let row = partial.into_record(499, "response_body_dropped");
            assert_eq!(row["status"], 499);
            assert_eq!(row["ingress"], "local_proxy");
            assert!(row["response_body_bytes"].is_null());
            assert!(row["input_tokens"].is_null());
        }).await;
    }
}
