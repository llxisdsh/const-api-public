use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::Value;

use crate::protocol::adapters::{
    decode_anthropic_stop, decode_chat_finish, responses_incomplete_reason,
};
use crate::protocol::ir::{
    ArtifactAffinity, ArtifactCriticality, ArtifactKind, BlockHeader, CanonicalError,
    CanonicalStreamEvent, ContentBlockKind, FinishDetail, FinishReason, OpaqueArtifact,
    ReplayPolicy, ResponseMeta, ResponseStatus, ToolKind, Usage, UsageProvenance, UsageValue,
};
use crate::protocol::kind::ProtocolKind;

use super::sse::{SseDecoder, SseFrame};
use super::{StreamConversionNotice, StreamError};

#[derive(Default)]
struct PendingChatTool {
    id: Option<String>,
    signature: Option<String>,
    custom: bool,
    arguments: String,
}

impl PendingChatTool {
    fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.arguments.len()
            + self.id.as_ref().map_or(0, String::len)
            + self.signature.as_ref().map_or(0, String::len)
    }
}

pub(crate) struct StreamParser {
    protocol: ProtocolKind,
    model: String,
    decoder: SseDecoder,
    started: bool,
    done: bool,
    pending_finish: Option<(FinishReason, String)>,
    responses_reasoning_text: HashSet<u32>,
    responses_summary_parts: HashSet<(u32, u32)>,
    responses_tool_delta_bytes: HashMap<u32, usize>,
    retain_partial_tools: bool,
    anthropic_input_tokens: Option<u64>,
    anthropic_hosted_blocks: HashSet<u64>,
    next_index: u32,
    blocks: HashMap<String, u32>,
    active_part: Option<(&'static str, u32)>,
    open_blocks: BTreeMap<u32, ContentBlockKind>,
    tool_headers: HashMap<u32, BlockHeader>,
    pending_chat_tools: HashMap<u64, PendingChatTool>,
    pending_chat_bytes: usize,
    has_refusal: bool,
    notices: Vec<StreamConversionNotice>,
}

impl StreamParser {
    pub(crate) fn retaining_partial_tools(mut self) -> Self {
        self.retain_partial_tools = true;
        self
    }

    pub(crate) fn new(protocol: ProtocolKind, model: impl Into<String>) -> Self {
        Self {
            protocol,
            model: model.into(),
            decoder: SseDecoder::default(),
            started: false,
            done: false,
            pending_finish: None,
            responses_reasoning_text: HashSet::new(),
            responses_summary_parts: HashSet::new(),
            responses_tool_delta_bytes: HashMap::new(),
            retain_partial_tools: false,
            anthropic_input_tokens: None,
            anthropic_hosted_blocks: HashSet::new(),
            next_index: 0,
            blocks: HashMap::new(),
            active_part: None,
            open_blocks: BTreeMap::new(),
            tool_headers: HashMap::new(),
            pending_chat_tools: HashMap::new(),
            pending_chat_bytes: 0,
            has_refusal: false,
            notices: Vec::new(),
        }
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<Vec<CanonicalStreamEvent>, StreamError> {
        let frames = self.decoder.push(bytes)?;
        self.parse_frames(frames)
    }

    pub(crate) fn finish(&mut self) -> Result<Vec<CanonicalStreamEvent>, StreamError> {
        let frames = self.decoder.finish()?;
        let mut events = self.parse_frames(frames)?;
        if let Some((reason, original)) = self.pending_finish.take() {
            self.finish_events(reason, Some(original), Usage::default(), &mut events);
        }
        Ok(events)
    }

    pub(crate) fn take_notices(&mut self) -> Vec<StreamConversionNotice> {
        std::mem::take(&mut self.notices)
    }

    fn parse_frames(
        &mut self,
        frames: Vec<SseFrame>,
    ) -> Result<Vec<CanonicalStreamEvent>, StreamError> {
        let mut events = Vec::new();
        for frame in frames {
            if self.done {
                continue;
            }
            if frame.data.trim() == "[DONE]" {
                if let Some((reason, original)) = self.pending_finish.take() {
                    self.finish_events(reason, Some(original), Usage::default(), &mut events);
                    continue;
                }
                if self.protocol == ProtocolKind::GeminiNative {
                    // GenerateContent uses its candidate or prompt feedback to signal completion.
                    continue;
                }
                let reason = if self.tool_headers.is_empty() {
                    FinishReason::Stop
                } else {
                    FinishReason::ToolCalls
                };
                self.finish_events(reason, None, Usage::default(), &mut events);
                continue;
            }
            let value = serde_json::from_str::<Value>(&frame.data).map_err(|error| {
                StreamError::new(
                    "stream_event_json_invalid",
                    format!("invalid SSE JSON payload: {error}"),
                )
            })?;
            if let Some((envelope, error)) = crate::upstream_failure::error_object(&value) {
                // Preserve precise skin error types before a protocol projection loses
                // its outer envelope (Responses) or choices error (Chat).
                let mut error = error.clone();
                let canonical = crate::openrouter::canonical_error_type(envelope, &error);
                if !canonical.is_empty() {
                    if let Some(object) = error.as_object_mut() {
                        object.insert("error_type".into(), canonical.into());
                    }
                }
                self.provider_error(&error, &mut events);
                continue;
            }
            if let Some(notice) =
                unknown_semantic_payload_notice(self.protocol, frame.event.as_deref(), &value)
            {
                if !self.notices.iter().any(|existing| {
                    existing.path == notice.path && existing.summary == notice.summary
                }) {
                    self.notices.push(notice);
                }
            }
            match self.protocol {
                ProtocolKind::OpenAiChat => self.parse_chat(&value, &mut events)?,
                ProtocolKind::OpenAiResponses => {
                    self.parse_responses(frame.event.as_deref(), &value, &mut events)
                }
                ProtocolKind::AnthropicMessages => self.parse_anthropic(&value, &mut events),
                ProtocolKind::GeminiNative => self.parse_gemini(&value, &mut events)?,
            }
        }
        Ok(events)
    }

    fn ensure_start(
        &mut self,
        id: Option<String>,
        model: Option<String>,
        provider_event_id: Option<String>,
        events: &mut Vec<CanonicalStreamEvent>,
    ) {
        if let Some(model) = model.filter(|model| !model.trim().is_empty()) {
            self.model = model;
        }
        if self.started {
            return;
        }
        self.started = true;
        events.push(CanonicalStreamEvent::ResponseStart(ResponseMeta {
            id,
            model: Some(self.model.clone()),
            status: ResponseStatus::InProgress,
            provider_event_id,
        }));
    }

    fn ensure_block(
        &mut self,
        key: impl Into<String>,
        header: BlockHeader,
        events: &mut Vec<CanonicalStreamEvent>,
    ) -> u32 {
        let key = key.into();
        if let Some(index) = self.blocks.get(&key).copied() {
            if header.kind == ContentBlockKind::ToolCall && !header.artifacts.is_empty() {
                if let Some(existing_header) = self.tool_headers.get_mut(&index) {
                    for artifact in header.artifacts {
                        if existing_header.artifacts.iter().any(|existing| {
                            existing.kind == artifact.kind && existing.payload == artifact.payload
                        }) {
                            continue;
                        }
                        if let Some(data) = artifact.payload.as_str() {
                            events.push(CanonicalStreamEvent::ArtifactDelta {
                                index,
                                kind: artifact.kind.clone(),
                                data: data.to_string(),
                            });
                            existing_header.artifacts.push(artifact);
                        } else {
                            self.notices.push(StreamConversionNotice {
                                code: "response_artifact_omitted_in_stream_adaptation",
                                path: format!("$.stream.blocks[{index}].artifacts"),
                                summary: "A late non-text tool-call artifact could not be represented by the canonical SSE bridge".to_string(),
                            });
                        }
                    }
                }
            }
            return index;
        }
        let index = self.next_index;
        self.next_index += 1;
        self.blocks.insert(key, index);
        self.open_blocks.insert(index, header.kind);
        self.has_refusal |= header.kind == ContentBlockKind::Refusal;
        if header.kind == ContentBlockKind::ToolCall {
            self.tool_headers.insert(index, header.clone());
        }
        events.push(CanonicalStreamEvent::BlockStart {
            index,
            block: header,
        });
        index
    }

    fn close_block(&mut self, index: u32, events: &mut Vec<CanonicalStreamEvent>) {
        if self.open_blocks.remove(&index).is_some() {
            events.push(CanonicalStreamEvent::BlockDone { index, block: None });
        }
    }

    // Chat and Gemini text/thought parts have no wire index. Finish each run before
    // its successor so Messages can stream the next part immediately.
    fn ensure_part(
        &mut self,
        key: &'static str,
        header: BlockHeader,
        events: &mut Vec<CanonicalStreamEvent>,
    ) -> u32 {
        if let Some((active, index)) = self.active_part
            && active == key
        {
            return index;
        }
        self.close_part(events);
        let index = self.ensure_block(key, header, events);
        self.active_part = Some((key, index));
        index
    }

    fn close_part(&mut self, events: &mut Vec<CanonicalStreamEvent>) {
        if let Some((key, index)) = self.active_part.take() {
            self.blocks.remove(key);
            self.close_block(index, events);
        }
    }

    fn finish_events(
        &mut self,
        reason: FinishReason,
        original_reason: Option<String>,
        usage: Usage,
        events: &mut Vec<CanonicalStreamEvent>,
    ) {
        self.finish_events_with_details(reason, original_reason, None, usage, events);
    }

    fn finish_events_with_details(
        &mut self,
        reason: FinishReason,
        original_reason: Option<String>,
        incomplete_details: Option<Value>,
        usage: Usage,
        events: &mut Vec<CanonicalStreamEvent>,
    ) {
        if self.done {
            return;
        }
        if !self.pending_chat_tools.is_empty()
            && matches!(reason, FinishReason::Stop | FinishReason::ToolCalls)
        {
            self.provider_error(
                &serde_json::json!({
                    "type":"tool_name_missing",
                    "message":"The upstream chat stream completed a tool call without its name."
                }),
                events,
            );
            return;
        }
        self.ensure_start(None, None, None, events);
        let reason = if reason == FinishReason::Stop && self.has_refusal {
            FinishReason::Refusal
        } else {
            reason
        };
        // Consumers must know why generation stopped before closing unfinished tools.
        events.push(CanonicalStreamEvent::StatusUpdate(status_from_finish(
            reason,
        )));
        let open = self.open_blocks.keys().copied().collect::<Vec<_>>();
        for index in open {
            if matches!(reason, FinishReason::Cancelled | FinishReason::Error)
                && self.open_blocks.get(&index) == Some(&ContentBlockKind::ToolCall)
            {
                continue;
            }
            self.close_block(index, events);
        }
        if usage != Usage::default() {
            events.push(CanonicalStreamEvent::UsageUpdate(Box::new(usage)));
        }
        events.push(CanonicalStreamEvent::ResponseDone(FinishDetail {
            reason,
            original_reason,
            incomplete_details,
        }));
        self.done = true;
    }

    fn parse_chat(
        &mut self,
        value: &Value,
        events: &mut Vec<CanonicalStreamEvent>,
    ) -> Result<(), StreamError> {
        if let Some(error) = value.get("error") {
            self.provider_error(error, events);
            return Ok(());
        }
        self.ensure_start(
            value.get("id").and_then(Value::as_str).map(str::to_string),
            value
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string),
            None,
            events,
        );
        // With include_usage the final chunk has no choices and arrives after
        // finish_reason. Keep that usage before completing on [DONE] or EOF.
        let usage = usage_from_chat(value.get("usage"));
        if usage != Usage::default() {
            events.push(CanonicalStreamEvent::UsageUpdate(Box::new(usage)));
        }
        let Some(choice) = value
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
        else {
            return Ok(());
        };
        let delta = choice.get("delta").unwrap_or(&Value::Null);
        if let Some(text) = delta
            .get("content")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            let index = self.ensure_part("chat:text", text_header(), events);
            events.push(CanonicalStreamEvent::TextDelta {
                index,
                text: text.to_string(),
            });
        }
        if let Some(text) = ["reasoning_content", "reasoning", "reasoning_text"]
            .into_iter()
            .find_map(|field| {
                delta
                    .get(field)
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
            })
        {
            let index = self.ensure_part("chat:reasoning", reasoning_header(), events);
            events.push(CanonicalStreamEvent::ReasoningDelta {
                index,
                text: text.to_string(),
            });
        }
        if let Some(text) = delta
            .get("refusal")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            let index = self.ensure_part("chat:refusal", refusal_header(), events);
            events.push(CanonicalStreamEvent::RefusalDelta {
                index,
                text: text.to_string(),
            });
        }
        let shared_gemini_signature = delta
            .pointer("/extra_fields/google/thought_signature")
            .or_else(|| delta.pointer("/extra_fields/google/thoughtSignature"));
        for (tool_position, tool) in delta
            .get("tool_calls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
        {
            let wire_index = tool
                .get("index")
                .and_then(Value::as_u64)
                .unwrap_or(tool_position as u64);
            self.close_part(events);
            let key = format!("chat:tool:{wire_index}");
            let existing = self
                .blocks
                .get(&key)
                .and_then(|index| self.tool_headers.get(index));
            let mut prefix = self.pending_chat_tools.remove(&wire_index);
            if let Some(prefix) = &prefix {
                self.pending_chat_bytes -= prefix.retained_bytes();
            }
            let custom = tool.get("type").and_then(Value::as_str) == Some("custom")
                || tool.get("custom").is_some()
                || prefix.as_ref().is_some_and(|prefix| prefix.custom)
                || existing.is_some_and(|header| header.tool_kind == Some(ToolKind::Custom));
            let function = tool
                .get(if custom { "custom" } else { "function" })
                .unwrap_or(&Value::Null);
            let signature = tool
                .pointer("/extra_content/google/thought_signature")
                .or_else(|| tool.pointer("/extra_content/google/thoughtSignature"))
                .or_else(|| {
                    (tool_position == 0)
                        .then_some(shared_gemini_signature)
                        .flatten()
                });
            let id = tool
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty());
            let arguments = function
                .get(if custom { "input" } else { "arguments" })
                .and_then(Value::as_str)
                .unwrap_or_default();
            let name = function
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| existing.and_then(|header| header.name.as_deref()));
            let Some(name) = name else {
                // A Chat delta may carry the ID or start the arguments before naming the tool.
                let mut prefix = prefix.unwrap_or_default();
                if let Some(id) = id {
                    prefix.id = Some(id.to_owned());
                }
                if let Some(sig) = signature.and_then(Value::as_str) {
                    prefix.signature = Some(sig.to_owned());
                }
                prefix.custom = custom;
                let total = self
                    .pending_chat_bytes
                    .saturating_add(prefix.retained_bytes())
                    .saturating_add(arguments.len());
                if total > super::MAX_STREAM_BYTES {
                    return Err(StreamError::new(
                        "stream_buffer_limit",
                        "unnamed Chat tool calls exceeded the stream buffer limit",
                    ));
                }
                prefix.arguments.push_str(arguments);
                self.pending_chat_bytes = total;
                self.pending_chat_tools.insert(wire_index, prefix);
                continue;
            };
            let mut header = tool_header(
                id.or_else(|| prefix.as_ref().and_then(|p| p.id.as_deref()))
                    .or_else(|| existing.and_then(|header| header.call_id.as_deref()))
                    .unwrap_or("call_stream"),
                name,
                None,
            );
            header.tool_kind = Some(if custom {
                ToolKind::Custom
            } else {
                ToolKind::Function
            });
            if let Some(signature) = signature.cloned().or_else(|| {
                prefix
                    .as_mut()
                    .and_then(|p| p.signature.take())
                    .map(Value::String)
            }) {
                header
                    .artifacts
                    .push(gemini_signature_artifact(signature, true, &self.model));
            }
            let index = self.ensure_block(key, header, events);
            if let Some(prefix) = prefix.filter(|p| !p.arguments.is_empty()) {
                events.push(CanonicalStreamEvent::ToolArgumentsDelta {
                    index,
                    data: prefix.arguments,
                });
            }
            if !arguments.is_empty() {
                events.push(CanonicalStreamEvent::ToolArgumentsDelta {
                    index,
                    data: arguments.to_string(),
                });
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.pending_finish = Some((
                decode_chat_finish(Some(reason), self.has_refusal),
                reason.to_string(),
            ));
        }
        Ok(())
    }

    pub(super) fn parse_responses(
        &mut self,
        event_name: Option<&str>,
        value: &Value,
        events: &mut Vec<CanonicalStreamEvent>,
    ) {
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .or(event_name)
            .unwrap_or_default();
        if kind == "error" || kind == "response.failed" {
            let error = value
                .get("error")
                .filter(|error| error.is_object())
                .or_else(|| {
                    value
                        .pointer("/response/error")
                        .filter(|error| error.is_object())
                })
                .or_else(|| value.pointer("/response/status_details/error"))
                .unwrap_or(value);
            self.provider_error(error, events);
            return;
        }
        if let Some(response) = value.get("response") {
            self.ensure_start(
                response
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                response
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                value
                    .get("event_id")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                events,
            );
        } else {
            self.ensure_start(None, None, None, events);
        }
        match kind {
            "response.output_text.delta" => {
                if let Some(text) = value.get("delta").and_then(Value::as_str) {
                    let wire_index = value
                        .get("output_index")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let index = self.ensure_block(
                        format!("responses:text:{wire_index}"),
                        text_header(),
                        events,
                    );
                    events.push(CanonicalStreamEvent::TextDelta {
                        index,
                        text: text.to_string(),
                    });
                }
            }
            "response.refusal.delta" => {
                if let Some(text) = value.get("delta").and_then(Value::as_str) {
                    let wire_index = value
                        .get("output_index")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let index = self.ensure_block(
                        format!("responses:refusal:{wire_index}"),
                        refusal_header(),
                        events,
                    );
                    events.push(CanonicalStreamEvent::RefusalDelta {
                        index,
                        text: text.to_string(),
                    });
                }
            }
            "response.reasoning_text.delta" => {
                if let Some(text) = value.get("delta").and_then(Value::as_str) {
                    let item = value
                        .get("output_index")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let index = self.ensure_block(
                        format!("responses:reasoning:{item}"),
                        reasoning_header(),
                        events,
                    );
                    self.responses_reasoning_text.insert(index);
                    events.push(CanonicalStreamEvent::ReasoningDelta {
                        index,
                        text: text.to_string(),
                    });
                }
            }
            "response.reasoning_summary_text.delta" => {
                if let Some(text) = value.get("delta").and_then(Value::as_str) {
                    let item = value
                        .get("output_index")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let index = self.ensure_block(
                        format!("responses:reasoning:{item}"),
                        reasoning_header(),
                        events,
                    );
                    let part = value
                        .get("summary_index")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as u32;
                    self.responses_summary_parts.insert((index, part));
                    events.push(CanonicalStreamEvent::ReasoningSummaryDelta {
                        index,
                        part,
                        text: text.to_string(),
                    });
                }
            }
            "response.output_item.done" => {
                let item = &value["item"];
                let index = value["output_index"].as_u64().unwrap_or(0);
                match item["type"].as_str() {
                    Some("reasoning") => {
                        self.parse_responses_reasoning_snapshot(index, item, events)
                    }
                    Some("function_call" | "custom_tool_call") if item["status"] == "completed" => {
                        self.parse_responses_tool_snapshot(index, item, true, events);
                    }
                    _ => {}
                }
            }
            "response.output_item.added" => {
                let item = value.get("item").unwrap_or(&Value::Null);
                if matches!(
                    item.get("type").and_then(Value::as_str),
                    Some("function_call" | "custom_tool_call")
                ) {
                    let wire_index = value
                        .get("output_index")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    self.ensure_block(
                        format!("responses:tool:{wire_index}"),
                        responses_tool_header(item),
                        events,
                    );
                }
            }
            "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta" => {
                let wire_index = value
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let index = self.ensure_block(
                    format!("responses:tool:{wire_index}"),
                    tool_header(
                        value
                            .get("call_id")
                            .or_else(|| value.get("item_id"))
                            .and_then(Value::as_str)
                            .unwrap_or("call_stream"),
                        value.get("name").and_then(Value::as_str).unwrap_or("tool"),
                        value
                            .get("item_id")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    ),
                    events,
                );
                if let Some(data) = value.get("delta").and_then(Value::as_str) {
                    *self.responses_tool_delta_bytes.entry(index).or_default() += data.len();
                    events.push(CanonicalStreamEvent::ToolArgumentsDelta {
                        index,
                        data: data.to_string(),
                    });
                }
            }
            "response.completed" | "response.incomplete" | "response.cancelled" => {
                let response = value.get("response").unwrap_or(&Value::Null);
                let status = response
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or(kind.strip_prefix("response.").unwrap_or("completed"));
                self.parse_responses_completed_output(response, status, events);
                let incomplete_details = response.get("incomplete_details").cloned();
                let reason = match status {
                    "incomplete" => responses_incomplete_reason(
                        response
                            .pointer("/incomplete_details/reason")
                            .and_then(Value::as_str),
                    ),
                    "cancelled" => FinishReason::Cancelled,
                    "failed" => FinishReason::Error,
                    _ if !self.tool_headers.is_empty() => FinishReason::ToolCalls,
                    _ => FinishReason::Stop,
                };
                self.finish_events_with_details(
                    reason,
                    Some(status.to_string()),
                    incomplete_details,
                    usage_from_responses(response.get("usage")),
                    events,
                );
            }
            _ => {}
        }
    }

    fn parse_responses_reasoning_snapshot(
        &mut self,
        wire_index: u64,
        item: &Value,
        events: &mut Vec<CanonicalStreamEvent>,
    ) {
        let key = format!("responses:reasoning:{wire_index}");
        if self
            .blocks
            .get(&key)
            .is_some_and(|index| !self.open_blocks.contains_key(index))
        {
            return;
        }
        let index = self.ensure_block(key, reasoning_header(), events);
        if let Some(parts) = item.get("content").and_then(Value::as_array)
            && !self.responses_reasoning_text.contains(&index)
        {
            let text = parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<String>();
            if !text.is_empty() {
                self.responses_reasoning_text.insert(index);
                events.push(CanonicalStreamEvent::ReasoningDelta { index, text });
            }
        }
        if let Some(parts) = item.get("summary").and_then(Value::as_array) {
            for (part, summary) in parts.iter().enumerate() {
                let part = part as u32;
                if let Some(text) = summary.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                    && self.responses_summary_parts.insert((index, part))
                {
                    events.push(CanonicalStreamEvent::ReasoningSummaryDelta {
                        index,
                        part,
                        text: text.to_owned(),
                    });
                }
            }
        }
        match item.get("encrypted_content") {
            Some(Value::String(data)) if !data.is_empty() => {
                events.push(CanonicalStreamEvent::ArtifactDelta {
                    index, kind: ArtifactKind::OpenAiEncryptedReasoning, data: data.clone(),
                });
                // The completed response can repeat this entire finished item.
                self.close_block(index, events);
            }
            Some(value) if !value.is_string() && !value.is_null() => self.notices.push(StreamConversionNotice {
                code: "response_artifact_omitted_in_stream_adaptation",
                path: format!("$.response.output[{wire_index}].encrypted_content"),
                summary: "Non-text encrypted reasoning could not be represented by the canonical SSE bridge".to_string(),
            }),
            _ => {}
        }
    }

    fn parse_responses_completed_output(
        &mut self,
        response: &Value,
        status: &str,
        events: &mut Vec<CanonicalStreamEvent>,
    ) {
        for (wire_index, item) in response
            .get("output")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
        {
            match item.get("type").and_then(Value::as_str) {
                Some("message") => {
                    for (refusal, header) in [(false, text_header()), (true, refusal_header())] {
                        let kind = if refusal { "refusal" } else { "text" };
                        let key = format!("responses:{kind}:{wire_index}");
                        if self.blocks.contains_key(&key) {
                            continue;
                        }
                        let text = item
                            .get("content")
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter_map(|part| {
                                if refusal {
                                    part.get("refusal")
                                } else {
                                    part.get("text").or_else(|| part.get("output_text"))
                                }
                                .and_then(Value::as_str)
                            })
                            .collect::<String>();
                        if !text.is_empty() {
                            let index = self.ensure_block(key, header, events);
                            events.push(if refusal {
                                CanonicalStreamEvent::RefusalDelta { index, text }
                            } else {
                                CanonicalStreamEvent::TextDelta { index, text }
                            });
                        }
                    }
                }
                Some("reasoning") => {
                    self.parse_responses_reasoning_snapshot(wire_index as u64, item, events)
                }
                Some("function_call" | "custom_tool_call") => {
                    let stopped = matches!(status, "incomplete" | "cancelled" | "failed");
                    self.parse_responses_tool_snapshot(wire_index as u64, item, stopped, events);
                }
                _ => {}
            }
        }
    }

    fn parse_responses_tool_snapshot(
        &mut self,
        wire_index: u64,
        item: &Value,
        require_completed: bool,
        events: &mut Vec<CanonicalStreamEvent>,
    ) {
        let key = format!("responses:tool:{wire_index}");
        if self
            .blocks
            .get(&key)
            .is_some_and(|index| !self.open_blocks.contains_key(index))
        {
            return;
        }
        let custom = item["type"] == "custom_tool_call";
        let field = &item[if custom { "input" } else { "arguments" }];
        let raw = match field {
            Value::String(text) => std::borrow::Cow::Borrowed(text.as_str()),
            Value::Object(_) => std::borrow::Cow::Owned(field.to_string()),
            _ if require_completed => return,
            _ => std::borrow::Cow::Borrowed("{}"),
        };
        let valid_arguments = || {
            custom
                || (raw.trim_start().starts_with('{')
                    && serde_json::from_str::<serde::de::IgnoredAny>(&raw).is_ok())
        };
        let partial = require_completed && (item["status"] != "completed" || !valid_arguments());
        if partial && !self.retain_partial_tools {
            return;
        }
        let index = self.ensure_block(key, responses_tool_header(item), events);
        // A final item can carry arguments even when the provider sent only its header.
        let sent = self.responses_tool_delta_bytes.remove(&index).unwrap_or(0);
        if let Some(rest) = raw.get(sent..).filter(|rest| !rest.is_empty()) {
            events.push(CanonicalStreamEvent::ToolArgumentsDelta {
                index,
                data: rest.to_owned(),
            });
        }
        if !partial {
            self.close_block(index, events);
        }
    }

    fn parse_anthropic(&mut self, value: &Value, events: &mut Vec<CanonicalStreamEvent>) {
        match value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
        {
            "error" => self.provider_error(value.get("error").unwrap_or(value), events),
            "message_start" => {
                let message = value.get("message").unwrap_or(&Value::Null);
                self.anthropic_input_tokens = message
                    .pointer("/usage/input_tokens")
                    .and_then(Value::as_u64);
                let usage = usage_from_anthropic(message.get("usage"), self.anthropic_input_tokens);
                if usage != Usage::default() {
                    events.push(CanonicalStreamEvent::UsageUpdate(Box::new(usage)));
                }
                self.ensure_start(
                    message
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    message
                        .get("model")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    None,
                    events,
                );
            }
            "content_block_start" => {
                self.ensure_start(None, None, None, events);
                let wire_index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                let block = value.get("content_block").unwrap_or(&Value::Null);
                let kind = block.get("type").and_then(Value::as_str);
                // Provider-executed tools are not calls for the downstream agent to run.
                // The parser already records a conversion notice for these private blocks.
                if kind.is_some_and(|k| {
                    matches!(k, "server_tool_use" | "mcp_tool_use") || k.ends_with("_tool_result")
                }) {
                    self.anthropic_hosted_blocks.insert(wire_index);
                    return;
                }
                let (key, header) = match kind {
                    Some("thinking") => (format!("anthropic:{wire_index}"), reasoning_header()),
                    Some("redacted_thinking") => {
                        let mut header = reasoning_header();
                        if let Some(data) =
                            block.get("data").filter(|data| !data.is_null()).cloned()
                        {
                            header.artifacts.push(anthropic_artifact(
                                ArtifactKind::AnthropicRedactedThinking,
                                data,
                                &self.model,
                            ));
                        }
                        (format!("anthropic:{wire_index}"), header)
                    }
                    Some("tool_use") => (
                        format!("anthropic:{wire_index}"),
                        tool_header(
                            block
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or("call_stream"),
                            block.get("name").and_then(Value::as_str).unwrap_or("tool"),
                            None,
                        ),
                    ),
                    _ => (format!("anthropic:{wire_index}"), text_header()),
                };
                let index = self.ensure_block(key, header, events);
                if kind == Some("tool_use")
                    && let Some(input) = block
                        .get("input")
                        .filter(|value| value.as_object().is_some_and(|o| !o.is_empty()))
                {
                    events.push(CanonicalStreamEvent::ToolArgumentsDelta {
                        index,
                        data: input.to_string(),
                    });
                }
                if let Some(text) = block
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|v| !v.is_empty())
                {
                    events.push(CanonicalStreamEvent::TextDelta {
                        index,
                        text: text.to_string(),
                    });
                }
                if let Some(thinking) = block
                    .get("thinking")
                    .and_then(Value::as_str)
                    .filter(|v| !v.is_empty())
                {
                    events.push(CanonicalStreamEvent::ReasoningDelta {
                        index,
                        text: thinking.to_string(),
                    });
                }
                if block.get("type").and_then(Value::as_str) == Some("thinking") {
                    if let Some(signature) = block
                        .get("signature")
                        .and_then(Value::as_str)
                        .filter(|signature| !signature.is_empty())
                    {
                        events.push(CanonicalStreamEvent::ArtifactDelta {
                            index,
                            kind: ArtifactKind::AnthropicThinkingSignature,
                            data: signature.to_string(),
                        });
                    }
                }
            }
            "content_block_delta" => {
                let wire_index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                if self.anthropic_hosted_blocks.contains(&wire_index) {
                    return;
                }
                let key = format!("anthropic:{wire_index}");
                let delta = value.get("delta").unwrap_or(&Value::Null);
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        let index = self.ensure_block(key, text_header(), events);
                        if let Some(text) = delta.get("text").and_then(Value::as_str) {
                            events.push(CanonicalStreamEvent::TextDelta {
                                index,
                                text: text.to_string(),
                            });
                        }
                    }
                    Some("thinking_delta") => {
                        let index = self.ensure_block(key, reasoning_header(), events);
                        if let Some(text) = delta.get("thinking").and_then(Value::as_str) {
                            events.push(CanonicalStreamEvent::ReasoningDelta {
                                index,
                                text: text.to_string(),
                            });
                        }
                    }
                    Some("signature_delta") => {
                        let index = self.ensure_block(key, reasoning_header(), events);
                        if let Some(data) = delta.get("signature").and_then(Value::as_str) {
                            events.push(CanonicalStreamEvent::ArtifactDelta {
                                index,
                                kind: ArtifactKind::AnthropicThinkingSignature,
                                data: data.to_string(),
                            });
                        }
                    }
                    Some("input_json_delta") => {
                        let index = self.ensure_block(
                            key,
                            tool_header("call_stream", "tool", None),
                            events,
                        );
                        if let Some(data) = delta.get("partial_json").and_then(Value::as_str) {
                            events.push(CanonicalStreamEvent::ToolArgumentsDelta {
                                index,
                                data: data.to_string(),
                            });
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let wire_index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                if self.anthropic_hosted_blocks.remove(&wire_index) {
                    return;
                }
                if let Some(index) = self.blocks.get(&format!("anthropic:{wire_index}")).copied() {
                    self.close_block(index, events);
                } else {
                    let path = format!("$.stream.content_block_stop[{wire_index}]");
                    if !self.notices.iter().any(|notice| {
                        notice.code == "stream_block_stop_unknown" && notice.path == path
                    }) {
                        self.notices.push(StreamConversionNotice {
                            code: "stream_block_stop_unknown",
                            path,
                            summary: "Anthropic content_block_stop referenced an unknown block; it was ignored so the response could continue".to_string(),
                        });
                    }
                }
            }
            "message_delta" => {
                let original = value.pointer("/delta/stop_reason").and_then(Value::as_str);
                let usage = usage_from_anthropic(value.get("usage"), self.anthropic_input_tokens);
                if let Some(reason) = original {
                    let details = value
                        .pointer("/delta/stop_sequence")
                        .and_then(Value::as_str)
                        .map(|sequence| serde_json::json!({"stop_sequence": sequence}));
                    self.finish_events_with_details(
                        decode_anthropic_stop(original),
                        Some(reason.to_owned()),
                        details,
                        usage,
                        events,
                    );
                } else if value.get("usage").is_some() {
                    events.push(CanonicalStreamEvent::UsageUpdate(Box::new(usage)));
                }
            }
            "message_stop" => self.finish_events(
                if self.tool_headers.is_empty() {
                    FinishReason::Stop
                } else {
                    FinishReason::ToolCalls
                },
                None,
                Usage::default(),
                events,
            ),
            _ => {}
        }
    }

    fn parse_gemini(
        &mut self,
        value: &Value,
        events: &mut Vec<CanonicalStreamEvent>,
    ) -> Result<(), StreamError> {
        let response = value.get("response").unwrap_or(value);
        if let Some(error) = response.get("error") {
            self.provider_error(error, events);
            return Ok(());
        }
        self.ensure_start(
            response
                .get("responseId")
                .and_then(Value::as_str)
                .map(str::to_string),
            response
                .get("modelVersion")
                .and_then(Value::as_str)
                .map(str::to_string),
            None,
            events,
        );
        let usage = crate::protocol::adapters::decode_gemini_usage(response.get("usageMetadata"))
            .map_err(|error| StreamError::new(error.code(), error.to_string()))?;
        if usage != Usage::default() {
            events.push(CanonicalStreamEvent::UsageUpdate(Box::new(usage)));
        }
        if self.pending_finish.is_some() {
            // A final usage-only chunk may follow the actual finish reason.
            return Ok(());
        }
        let Some(candidate) = response
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|candidates| candidates.first())
        else {
            if let Some(reason) = response
                .pointer("/promptFeedback/blockReason")
                .and_then(Value::as_str)
                .filter(|reason| !reason.is_empty() && *reason != "BLOCK_REASON_UNSPECIFIED")
            {
                self.pending_finish = Some((FinishReason::ContentFilter, reason.to_owned()));
            }
            return Ok(());
        };
        if response
            .get("continuationToken")
            .and_then(Value::as_str)
            .is_some_and(|token| !token.is_empty())
            || candidate.get("finishReason").and_then(Value::as_str) == Some("CONTINUATION")
        {
            self.provider_error(&serde_json::json!({
                "type":"unsupported_gemini_continuation",
                "message":"Gemini long-decode continuation requires native GenerateContent with unchanged contents; cross-protocol streaming cannot resume this response."
            }), events);
            return Ok(());
        }
        for part in candidate
            .pointer("/content/parts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let signature = part
                .get("thoughtSignature")
                .or_else(|| part.get("thought_signature"))
                .cloned();
            if part.get("thought").and_then(Value::as_bool) == Some(true) {
                let text = part.get("text").and_then(Value::as_str).unwrap_or("");
                if text.is_empty() && signature.is_none() {
                    continue;
                }
                let index = self.ensure_part("gemini:reasoning", reasoning_header(), events);
                if !text.is_empty() {
                    events.push(CanonicalStreamEvent::ReasoningDelta {
                        index,
                        text: text.to_string(),
                    });
                }
                if let Some(data) = signature.as_ref().and_then(Value::as_str) {
                    events.push(CanonicalStreamEvent::ArtifactDelta {
                        index,
                        kind: ArtifactKind::GeminiThoughtSignature,
                        data: data.to_string(),
                    });
                    self.close_part(events);
                }
                continue;
            }
            if let Some(call) = part
                .get("functionCall")
                .or_else(|| part.get("function_call"))
            {
                // GenerateContent sends complete FunctionCall parts. A new
                // chunk's part 0 is not a continuation of the previous part 0.
                self.close_part(events);
                let key = format!("gemini:tool:{}", self.next_index);
                let call_id = call
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.trim().is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("call_gemini_{}", uuid::Uuid::new_v4().simple()));
                let mut header = tool_header(
                    &call_id,
                    call.get("name").and_then(Value::as_str).unwrap_or("tool"),
                    None,
                );
                if let Some(signature) = signature.clone() {
                    header
                        .artifacts
                        .push(gemini_signature_artifact(signature, true, &self.model));
                }
                let index = self.ensure_block(key, header, events);
                let arguments = call
                    .get("args")
                    .or_else(|| call.get("arguments"))
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({}));
                events.push(CanonicalStreamEvent::ToolArgumentsDelta {
                    index,
                    data: serde_json::to_string(&arguments).unwrap_or_else(|_| "{}".to_string()),
                });
                self.close_block(index, events);
            } else if let Some(text) = part.get("text").and_then(Value::as_str) {
                // Empty deltas are placeholders, not assistant history. Gemini
                // may also stream a signature with empty text; keep that state.
                if text.is_empty() && signature.is_none() {
                    continue;
                }
                let index = self.ensure_part("gemini:text", text_header(), events);
                events.push(CanonicalStreamEvent::TextDelta {
                    index,
                    text: text.to_string(),
                });
                if let Some(data) = signature.as_ref().and_then(Value::as_str) {
                    events.push(CanonicalStreamEvent::ArtifactDelta {
                        index,
                        kind: ArtifactKind::GeminiThoughtSignature,
                        data: data.to_string(),
                    });
                    self.close_part(events);
                }
            }
        }
        let finish = crate::protocol::adapters::decode_gemini_finish(candidate);
        if let Some(original) = finish
            .original_reason
            .filter(|reason| !reason.is_empty() && reason != "FINISH_REASON_UNSPECIFIED")
        {
            let reason = if finish.reason == FinishReason::Stop && !self.tool_headers.is_empty() {
                FinishReason::ToolCalls
            } else {
                finish.reason
            };
            if reason == FinishReason::Error {
                self.provider_error(&serde_json::json!({
                    "status": original,
                    "message": candidate.get("finishMessage").and_then(Value::as_str).unwrap_or(&original),
                }), events);
            } else {
                self.pending_finish = Some((reason, original));
            }
        }
        Ok(())
    }

    fn provider_error(&mut self, value: &Value, events: &mut Vec<CanonicalStreamEvent>) {
        self.ensure_start(None, None, None, events);
        events.push(CanonicalStreamEvent::Error(CanonicalError {
            code: ["type", "status", "code"]
                .into_iter()
                .find_map(|key| value.get(key).and_then(Value::as_str))
                .unwrap_or("provider_error")
                .to_string(),
            message: value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("upstream stream error")
                .to_string(),
            retryable: false,
            provider_code: value
                .get("code")
                .filter(|code| !code.is_null())
                .map(|code| {
                    code.as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| code.to_string())
                }),
            details: Some(value.clone()),
        }));
        self.finish_events(
            FinishReason::Error,
            Some("provider_error".to_string()),
            Usage::default(),
            events,
        );
    }
}

fn unknown_semantic_payload_notice(
    protocol: ProtocolKind,
    event_name: Option<&str>,
    value: &Value,
) -> Option<StreamConversionNotice> {
    let unsupported = match protocol {
        ProtocolKind::OpenAiChat => value
            .pointer("/choices/0/delta")
            .and_then(Value::as_object)
            .and_then(|delta| {
                delta.keys().find(|name| {
                    !matches!(
                        name.as_str(),
                        "role"
                            | "content"
                            | "reasoning_content"
                            | "reasoning"
                            | "reasoning_text"
                            | "refusal"
                            | "tool_calls"
                    ) && delta
                        .get(name.as_str())
                        .is_some_and(|value| !value.is_null())
                })
            })
            .map(|name| format!("OpenAI Chat delta field {name}")),
        ProtocolKind::OpenAiResponses => {
            let kind = value
                .get("type")
                .and_then(Value::as_str)
                .or(event_name)
                .unwrap_or_default();
            let known = matches!(
                kind,
                "error"
                    | "response.created"
                    | "response.in_progress"
                    | "response.output_item.added"
                    | "response.output_item.done"
                    | "response.content_part.added"
                    | "response.content_part.done"
                    | "response.output_text.delta"
                    | "response.output_text.done"
                    | "response.refusal.delta"
                    | "response.refusal.done"
                    | "response.reasoning_text.delta"
                    | "response.reasoning_text.done"
                    | "response.reasoning_summary_part.added"
                    | "response.reasoning_summary_part.done"
                    | "response.reasoning_summary_text.delta"
                    | "response.reasoning_summary_text.done"
                    | "response.function_call_arguments.delta"
                    | "response.function_call_arguments.done"
                    | "response.custom_tool_call_input.delta"
                    | "response.custom_tool_call_input.done"
                    | "response.completed"
                    | "response.incomplete"
                    | "response.cancelled"
                    | "response.failed"
            );
            (!known
                && has_semantic_member(
                    value,
                    &["delta", "item", "part", "content", "output", "response"],
                ))
            .then(|| format!("OpenAI Responses event {kind}"))
        }
        ProtocolKind::AnthropicMessages => {
            let kind = value
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if kind == "content_block_delta" {
                let delta_kind = value.pointer("/delta/type").and_then(Value::as_str);
                (!matches!(
                    delta_kind,
                    Some("text_delta" | "thinking_delta" | "signature_delta" | "input_json_delta")
                ))
                .then(|| {
                    format!(
                        "Anthropic content delta {}",
                        delta_kind.unwrap_or("<missing>")
                    )
                })
            } else if kind == "content_block_start" {
                let block_kind = value.pointer("/content_block/type").and_then(Value::as_str);
                (!matches!(
                    block_kind,
                    Some("text" | "thinking" | "redacted_thinking" | "tool_use")
                ))
                .then(|| {
                    format!(
                        "Anthropic content block {}",
                        block_kind.unwrap_or("<missing>")
                    )
                })
            } else {
                let known = matches!(
                    kind,
                    "error"
                        | "message_start"
                        | "content_block_stop"
                        | "message_delta"
                        | "message_stop"
                        | "ping"
                );
                (!known
                    && has_semantic_member(
                        value,
                        &["delta", "content_block", "message", "content"],
                    ))
                .then(|| format!("Anthropic event {kind}"))
            }
        }
        ProtocolKind::GeminiNative => value
            .pointer("/response/candidates/0/content/parts")
            .or_else(|| value.pointer("/candidates/0/content/parts"))
            .and_then(Value::as_array)
            .and_then(|parts| {
                parts.iter().find(|part| {
                    part.as_object().is_some_and(|part| {
                        !part.contains_key("text")
                            && !part.contains_key("functionCall")
                            && !part.contains_key("function_call")
                            && part.get("thought").and_then(Value::as_bool) != Some(true)
                    })
                })
            })
            .map(|_| "Gemini response part".to_string()),
    };

    let kind = unsupported?;
    let event = event_name
        .or_else(|| value.get("type").and_then(Value::as_str))
        .unwrap_or("<none>");
    eprintln!(
        "[const-api][protocol] omitted unknown stream payload during adaptation protocol={} event={} detail={}",
        protocol.as_str(),
        event,
        kind
    );
    Some(StreamConversionNotice {
        code: "stream_payload_approximated",
        path: format!("$.stream[{event}]"),
        summary: format!(
            "Unrecognized {kind} could not be represented during stream adaptation and was omitted so the response could continue"
        ),
    })
}

fn has_semantic_member(value: &Value, names: &[&str]) -> bool {
    names
        .iter()
        .any(|name| value.get(*name).is_some_and(|value| !value.is_null()))
}

fn text_header() -> BlockHeader {
    BlockHeader {
        tool_kind: None,
        tool_namespace: None,
        kind: ContentBlockKind::Text,
        source_item_id: None,
        call_id: None,
        name: None,
        artifacts: Vec::new(),
    }
}

fn reasoning_header() -> BlockHeader {
    BlockHeader {
        tool_kind: None,
        tool_namespace: None,
        kind: ContentBlockKind::Reasoning,
        source_item_id: None,
        call_id: None,
        name: None,
        artifacts: Vec::new(),
    }
}

fn refusal_header() -> BlockHeader {
    BlockHeader {
        tool_kind: None,
        tool_namespace: None,
        kind: ContentBlockKind::Refusal,
        source_item_id: None,
        call_id: None,
        name: None,
        artifacts: Vec::new(),
    }
}

fn tool_header(id: &str, name: &str, source_item_id: Option<String>) -> BlockHeader {
    BlockHeader {
        tool_kind: None,
        tool_namespace: None,
        kind: ContentBlockKind::ToolCall,
        source_item_id,
        call_id: Some(id.to_string()),
        name: Some(name.to_string()),
        artifacts: Vec::new(),
    }
}

fn responses_tool_header(item: &Value) -> BlockHeader {
    let mut header = tool_header(
        item.get("call_id")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("call_stream"),
        item.get("name").and_then(Value::as_str).unwrap_or("tool"),
        item.get("id").and_then(Value::as_str).map(str::to_string),
    );
    header.tool_kind = Some(
        if item.get("type").and_then(Value::as_str) == Some("custom_tool_call") {
            crate::protocol::ir::ToolKind::Custom
        } else {
            crate::protocol::ir::ToolKind::Function
        },
    );
    header.tool_namespace = item
        .get("namespace")
        .and_then(Value::as_str)
        .map(str::to_string);
    header
}

fn gemini_signature_artifact(payload: Value, required: bool, model: &str) -> OpaqueArtifact {
    OpaqueArtifact {
        kind: ArtifactKind::GeminiThoughtSignature,
        payload,
        affinity: ArtifactAffinity::ProtocolModel {
            protocol: ProtocolKind::GeminiNative,
            model: model.to_string(),
        },
        replay: if required {
            ReplayPolicy::Required
        } else {
            ReplayPolicy::ExactWhenCompatible
        },
        criticality: if required {
            ArtifactCriticality::Required
        } else {
            ArtifactCriticality::Supplemental
        },
    }
}

fn anthropic_artifact(kind: ArtifactKind, payload: Value, model: &str) -> OpaqueArtifact {
    OpaqueArtifact {
        kind,
        payload,
        affinity: ArtifactAffinity::ProtocolModel {
            protocol: ProtocolKind::AnthropicMessages,
            model: model.to_string(),
        },
        replay: ReplayPolicy::Required,
        criticality: ArtifactCriticality::Required,
    }
}

fn reported(value: Option<u64>) -> UsageValue {
    UsageValue {
        value,
        source: if value.is_some() {
            UsageProvenance::Reported
        } else {
            UsageProvenance::Unavailable
        },
    }
}

fn usage_from_chat(value: Option<&Value>) -> Usage {
    let value = value.unwrap_or(&Value::Null);
    Usage {
        input_tokens: reported(value.get("prompt_tokens").and_then(Value::as_u64)),
        output_tokens: reported(value.get("completion_tokens").and_then(Value::as_u64)),
        total_tokens: reported(value.get("total_tokens").and_then(Value::as_u64)),
        cache_read_tokens: reported(
            value
                .pointer("/prompt_tokens_details/cached_tokens")
                .and_then(Value::as_u64),
        ),
        cache_write_tokens: reported(
            value
                .pointer("/prompt_tokens_details/cache_write_tokens")
                .and_then(Value::as_u64),
        ),
        reasoning_tokens: reported(
            value
                .pointer("/completion_tokens_details/reasoning_tokens")
                .and_then(Value::as_u64),
        ),
        ..Usage::default()
    }
    .with_inclusive_reasoning_output()
}

fn usage_from_responses(value: Option<&Value>) -> Usage {
    let value = value.unwrap_or(&Value::Null);
    Usage {
        input_tokens: reported(
            value
                .get("input_tokens")
                .or_else(|| value.get("prompt_tokens"))
                .and_then(Value::as_u64),
        ),
        output_tokens: reported(
            value
                .get("output_tokens")
                .or_else(|| value.get("completion_tokens"))
                .and_then(Value::as_u64),
        ),
        total_tokens: reported(value.get("total_tokens").and_then(Value::as_u64)),
        cache_read_tokens: reported(
            value
                .pointer("/input_tokens_details/cached_tokens")
                .or_else(|| value.pointer("/prompt_tokens_details/cached_tokens"))
                .and_then(Value::as_u64),
        ),
        cache_write_tokens: reported(
            value
                .pointer("/input_tokens_details/cache_write_tokens")
                .or_else(|| value.pointer("/prompt_tokens_details/cache_write_tokens"))
                .and_then(Value::as_u64),
        ),
        reasoning_tokens: reported(
            value
                .pointer("/output_tokens_details/reasoning_tokens")
                .or_else(|| value.pointer("/completion_tokens_details/reasoning_tokens"))
                .and_then(Value::as_u64),
        ),
        ..Usage::default()
    }
    .with_inclusive_reasoning_output()
}

fn usage_from_anthropic(value: Option<&Value>, initial_input: Option<u64>) -> Usage {
    let value = value.unwrap_or(&Value::Null);
    let counter = |key: &str| value.get(key).and_then(Value::as_u64);
    let input = counter("input_tokens").or(initial_input);
    let output = counter("output_tokens");
    let cache_creation = reported(counter("cache_creation_input_tokens"));
    Usage {
        input_tokens: reported(input),
        output_tokens: reported(output),
        total_tokens: input
            .zip(output)
            .map_or_else(UsageValue::default, |(input, output)| UsageValue {
                value: Some(input.saturating_add(output)),
                source: UsageProvenance::Derived,
            }),
        cache_read_tokens: reported(counter("cache_read_input_tokens")),
        cache_write_tokens: cache_creation.clone(),
        cache_creation_tokens: cache_creation,
        reasoning_tokens: reported(
            value
                .pointer("/output_tokens_details/thinking_tokens")
                .and_then(Value::as_u64),
        ),
        ..Usage::default()
    }
}

fn status_from_finish(reason: FinishReason) -> ResponseStatus {
    match reason {
        FinishReason::Stop | FinishReason::ToolCalls => ResponseStatus::Completed,
        FinishReason::PauseTurn => ResponseStatus::InProgress,
        FinishReason::Length => ResponseStatus::Incomplete,
        FinishReason::ContentFilter | FinishReason::Refusal => ResponseStatus::Refused,
        FinishReason::Error => ResponseStatus::Failed,
        FinishReason::Cancelled => ResponseStatus::Cancelled,
        FinishReason::Unknown => ResponseStatus::InProgress,
    }
}

#[cfg(test)]
mod usage_tests {
    use super::*;

    #[test]
    fn chat_stream_without_tool_indices_keeps_parallel_calls_and_terminal_reason() {
        let raw = concat!(
            "data: {\"id\":\"chatcmpl-tools\",\"model\":\"model\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[",
            "{\"id\":\"call_a\",\"type\":\"function\",\"function\":{\"name\":\"read_a\",\"arguments\":\"{}\"}},",
            "{\"id\":\"call_b\",\"type\":\"function\",\"function\":{\"name\":\"read_b\",\"arguments\":\"{}\"}}",
            "]},\"finish_reason\":null}]}\n\n",
            "data: [DONE]\n\n"
        );
        let mut parser = StreamParser::new(ProtocolKind::OpenAiChat, "model");
        let events = parser.push(raw.as_bytes()).unwrap();
        let calls = events
            .iter()
            .filter_map(|event| match event {
                CanonicalStreamEvent::BlockStart { index, block }
                    if block.kind == ContentBlockKind::ToolCall =>
                {
                    Some((*index, block.call_id.as_deref(), block.name.as_deref()))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            calls,
            vec![
                (0, Some("call_a"), Some("read_a")),
                (1, Some("call_b"), Some("read_b"))
            ]
        );
        assert!(events.iter().any(|event| matches!(
            event,
            CanonicalStreamEvent::ResponseDone(FinishDetail {
                reason: FinishReason::ToolCalls,
                ..
            })
        )));
    }

    #[test]
    fn openai_stream_usage_preserves_cache_write_tokens() {
        let chat = usage_from_chat(Some(&serde_json::json!({
            "prompt_tokens": 20,
            "completion_tokens": 2,
            "prompt_tokens_details": {
                "cached_tokens": 8,
                "cache_write_tokens": 6
            }
        })));
        assert_eq!(chat.cache_read_tokens.value, Some(8));
        assert_eq!(chat.cache_write_tokens.value, Some(6));

        let responses = usage_from_responses(Some(&serde_json::json!({
            "input_tokens": 30,
            "output_tokens": 3,
            "input_tokens_details": {
                "cached_tokens": 12,
                "cache_write_tokens": 9
            }
        })));
        assert_eq!(responses.cache_read_tokens.value, Some(12));
        assert_eq!(responses.cache_write_tokens.value, Some(9));
    }

    #[test]
    fn responses_incomplete_preserves_reason_and_details() {
        let raw = "data: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"resp-1\",\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"content_filter\"},\"output\":[],\"usage\":{\"input_tokens\":4,\"output_tokens\":2,\"total_tokens\":6}}}\n\n";
        let mut parser = StreamParser::new(ProtocolKind::OpenAiResponses, "model");
        let events = parser.push(raw.as_bytes()).unwrap();
        let finish = events.iter().find_map(|event| match event {
            CanonicalStreamEvent::ResponseDone(finish) => Some(finish),
            _ => None,
        });
        let finish = finish.expect("response.incomplete should finish the stream");
        assert_eq!(finish.reason, FinishReason::ContentFilter);
        assert_eq!(finish.original_reason.as_deref(), Some("incomplete"));
        assert_eq!(
            finish
                .incomplete_details
                .as_ref()
                .and_then(|details| details.get("reason"))
                .and_then(Value::as_str),
            Some("content_filter")
        );
        assert_eq!(
            responses_incomplete_reason(Some("interrupted")),
            FinishReason::Cancelled
        );
        assert_eq!(
            responses_incomplete_reason(Some("future_provider_reason")),
            FinishReason::Length
        );
    }
}
