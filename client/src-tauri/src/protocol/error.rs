use std::fmt;

use super::{ir::CanonicalError, kind::ProtocolKind};

// Only translate failures whose meaning is known. In particular, a 400 or
// "too many tokens" by itself might be about output, rate or request bytes.
pub(super) fn project_recovery_error(
    error: &CanonicalError,
    target: ProtocolKind,
) -> Option<CanonicalError> {
    let code = error
        .provider_code
        .as_deref()
        .filter(|s| !s.is_empty() && !s.bytes().all(|b| b.is_ascii_digit()))
        .unwrap_or(&error.code);
    // Google uses RESOURCE_EXHAUSTED for both throttles and exhausted plans.
    // A shared status alone does not authorize a rate-limit retry.
    let code = if code == "RESOURCE_EXHAUSTED" {
        let reason = error
            .details
            .as_ref()
            .and_then(|v| v.get("details")?.as_array())
            .into_iter()
            .flatten()
            .take(16)
            .find(|detail| detail["@type"] == "type.googleapis.com/google.rpc.ErrorInfo")
            .and_then(|v| v.get("reason")?.as_str());
        match reason {
            Some("RATE_LIMIT_EXCEEDED") => "rate_limit_exceeded",
            Some("MODEL_CAPACITY_EXCEEDED" | "MODEL_CAPACITY_EXHAUSTED") => "server_is_overloaded",
            // The Gemini decoder infers retryability from 429 alone. Do not
            // export that guess for exhausted plans or unspecified quotas.
            _ => {
                return error.retryable.then(|| CanonicalError {
                    retryable: false,
                    ..error.clone()
                });
            }
        }
    } else {
        code
    };
    let message = error.message.trim_start().to_ascii_lowercase();
    let (status, openai, anthropic, gemini) = match code {
        "request_too_large" | "payload_too_large" => (
            413,
            "request_too_large",
            "request_too_large",
            "INVALID_ARGUMENT",
        ),
        "rate_limit_error" | "rate_limit_exceeded" => (
            429,
            "rate_limit_exceeded",
            "rate_limit_error",
            "RESOURCE_EXHAUSTED",
        ),
        "overloaded_error" | "server_is_overloaded" => (
            503,
            "server_is_overloaded",
            "overloaded_error",
            "UNAVAILABLE",
        ),
        "output_limit_exceeded" => (
            400,
            "output_limit_exceeded",
            "invalid_request_error",
            "INVALID_ARGUMENT",
        ),
        "context_length_exceeded" | "context_window_exceeded" | "model_context_window_exceeded" => {
            (
                400,
                "context_length_exceeded",
                "invalid_request_error",
                "INVALID_ARGUMENT",
            )
        }
        "invalid_request_error" | "invalid_argument" | "INVALID_ARGUMENT" | "provider_error"
            if message.starts_with("prompt is too long")
                || message.starts_with("this model's maximum context length is ")
                || message.starts_with("your input exceeds the context window")
                || ((message.starts_with("the input token count")
                    || message.starts_with("input token count"))
                    && message.contains("exceeds the maximum")) =>
        {
            (
                400,
                "context_length_exceeded",
                "invalid_request_error",
                "INVALID_ARGUMENT",
            )
        }
        _ => return None,
    };
    let mut projected = error.clone();
    projected.retryable = matches!(status, 429 | 503);
    match target {
        ProtocolKind::OpenAiChat | ProtocolKind::OpenAiResponses => {
            projected.code = match status {
                429 => "rate_limit_error",
                503 => "server_is_overloaded",
                _ => "invalid_request_error",
            }
            .into();
            projected.provider_code = Some(openai.into());
        }
        ProtocolKind::AnthropicMessages => {
            projected.code = anthropic.into();
            projected.provider_code = None;
            if openai == "context_length_exceeded" && !message.starts_with("prompt is too long") {
                projected.message = format!("prompt is too long: {}", error.message);
            }
        }
        ProtocolKind::GeminiNative => {
            projected.provider_code = Some(gemini.into());
            projected.details = Some(serde_json::json!({"http_code":status}));
        }
    }
    Some(projected)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProtocolError {
    code: &'static str,
    value: String,
}

impl ProtocolError {
    pub(crate) fn invalid(value: impl Into<String>) -> Self {
        Self {
            code: "invalid_protocol",
            value: value.into(),
        }
    }

    pub(crate) fn unsupported(value: impl Into<String>) -> Self {
        Self {
            code: "unsupported_protocol",
            value: value.into(),
        }
    }

    #[cfg(test)]
    pub(crate) fn code(&self) -> &'static str {
        self.code
    }

    #[cfg(test)]
    pub(crate) fn action_message(&self) -> String {
        if matches!(
            self.value.as_str(),
            "bedrock" | "bedrock_converse" | "aws_bedrock"
        ) {
            return "该渠道使用已移除的 Bedrock Converse，请通过 Amazon Bedrock Mantle 重新配置。"
                .to_string();
        }
        self.to_string()
    }
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.value.is_empty() {
            write!(formatter, "{}: protocol is empty", self.code)
        } else if self.code == "unsupported_protocol" {
            write!(
                formatter,
                "{}: unsupported protocol: {}",
                self.code, self.value
            )
        } else {
            write!(formatter, "{}: {}", self.code, self.value)
        }
    }
}

impl std::error::Error for ProtocolError {}
