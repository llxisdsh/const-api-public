use std::collections::{BTreeMap, HashMap, HashSet};

use bytes::Bytes;
use serde_json::{Map, Value, json};

use crate::protocol::adapters::{
    encode_anthropic_stop, encode_chat_finish, responses_finish_fields, terminal_error,
};
use crate::protocol::continuation::{
    encode_carrier, previous_part_entries, reasoning_entries, stream_artifact, tool_call_entries,
};
use crate::protocol::ir::{
    ArtifactKind, BlockHeader, CanonicalError, CanonicalStreamEvent, ContentBlockKind,
    FinishDetail, FinishReason, ResponseMeta, ResponseStatus, ToolKind, Usage, UsageValue,
};
use crate::protocol::kind::ProtocolKind;

use super::{StreamError, merge_usage};

pub(crate) struct StreamRenderer {
    protocol: ProtocolKind,
    source_protocol: Option<ProtocolKind>,
    model: String,
    response_id: String,
    started: bool,
    done: bool,
    interrupted: bool,
    anthropic_active_block: Option<u32>,
    anthropic_pending: BTreeMap<u32, (usize, Vec<CanonicalStreamEvent>)>,
    anthropic_pending_bytes: usize,
    blocks: HashMap<u32, BlockHeader>,
    chat_tool_indices: HashMap<u32, u32>,
    next_chat_tool_index: u32,
    tool_arguments: BTreeMap<u32, String>,
    block_text: BTreeMap<u32, String>,
    reasoning_summaries: BTreeMap<u32, BTreeMap<u32, String>>,
    started_reasoning_summaries: HashSet<(u32, u32)>,
    block_artifacts: BTreeMap<u32, Vec<(ArtifactKind, Value)>>,
    done_blocks: HashSet<u32>,
    response_output: BTreeMap<u32, Value>,
    wire_indices: HashMap<u32, u32>,
    next_wire_index: u32,
    usage: Usage,
    estimated_token_usage: bool,
}

impl StreamRenderer {
    pub(crate) fn new(protocol: ProtocolKind, model: impl Into<String>) -> Self {
        Self {
            protocol,
            source_protocol: None,
            model: model.into(),
            response_id: String::new(),
            started: false,
            done: false,
            interrupted: false,
            anthropic_active_block: None,
            anthropic_pending: BTreeMap::new(),
            anthropic_pending_bytes: 0,
            blocks: HashMap::new(),
            chat_tool_indices: HashMap::new(),
            next_chat_tool_index: 0,
            tool_arguments: BTreeMap::new(),
            block_text: BTreeMap::new(),
            reasoning_summaries: BTreeMap::new(),
            started_reasoning_summaries: HashSet::new(),
            block_artifacts: BTreeMap::new(),
            done_blocks: HashSet::new(),
            response_output: BTreeMap::new(),
            wire_indices: HashMap::new(),
            next_wire_index: 0,
            usage: Usage::default(),
            estimated_token_usage: false,
        }
    }

    /// Dedicated credit-metered bridges supply derived counts for SDK compatibility.
    /// Keep their provenance explicit; ordinary conversions remain unchanged.
    pub(crate) fn with_estimated_token_usage(mut self) -> Self {
        self.estimated_token_usage = true;
        self
    }

    pub(crate) fn with_source_protocol(mut self, source: ProtocolKind) -> Self {
        self.source_protocol = Some(source);
        self
    }

    pub(super) fn block_kind(&self, index: u32) -> Option<ContentBlockKind> {
        self.blocks.get(&index).map(|block| block.kind)
    }

    pub(crate) fn set_estimated_token_usage(&mut self, estimated: bool) {
        self.estimated_token_usage = estimated;
    }

    fn wire_usage(&self, mut value: Value) -> Value {
        if self.estimated_token_usage {
            value["const_api_usage_source"] = json!("estimated");
        }
        value
    }

    fn target_usage(&self) -> Usage {
        self.source_protocol
            .map(|source| self.usage.translated_for_protocol(source, self.protocol))
            .unwrap_or_else(|| self.usage.clone())
    }

    pub(crate) fn push(&mut self, event: &CanonicalStreamEvent) -> Result<Bytes, StreamError> {
        if self.done {
            return Ok(Bytes::new());
        }
        let mut output = Vec::new();
        if self.protocol == ProtocolKind::AnthropicMessages
            && let Some(index) = block_event_index(event)
        {
            // Chat may interleave tool arguments. Messages requires one open block at a time.
            if self.anthropic_active_block.get_or_insert(index) != &index {
                let bytes = super::accumulator::event_size(event)
                    .saturating_add(std::mem::size_of_val(event));
                if self.anthropic_pending_bytes.saturating_add(bytes) > super::MAX_STREAM_BYTES {
                    return Err(StreamError::new(
                        "stream_buffer_limit",
                        "interleaved Messages blocks exceeded the stream buffer limit",
                    ));
                }
                // BlockDone's optional snapshot is unused by the wire renderer.
                let buffered = match event {
                    CanonicalStreamEvent::BlockDone { .. } => {
                        CanonicalStreamEvent::BlockDone { index, block: None }
                    }
                    event => event.clone(),
                };
                self.anthropic_pending_bytes += bytes;
                let (size, queue) = self.anthropic_pending.entry(index).or_default();
                *size += bytes;
                queue.push(buffered);
                return Ok(Bytes::new());
            }
            self.render_event(event, &mut output);
            if matches!(event, CanonicalStreamEvent::BlockDone { .. }) {
                self.anthropic_active_block = None;
                while let Some((next, (size, queue))) = self.anthropic_pending.pop_first() {
                    self.anthropic_pending_bytes -= size;
                    let closed =
                        matches!(queue.last(), Some(CanonicalStreamEvent::BlockDone { .. }));
                    for deferred in &queue {
                        self.render_event(deferred, &mut output);
                    }
                    if !closed {
                        self.anthropic_active_block = Some(next);
                        break;
                    }
                }
            }
        } else {
            self.render_event(event, &mut output);
        }
        Ok(Bytes::from(output))
    }

    fn render_event(&mut self, event: &CanonicalStreamEvent, output: &mut Vec<u8>) {
        match event {
            CanonicalStreamEvent::ResponseStart(meta) => self.start(meta, output),
            CanonicalStreamEvent::BlockStart { index, block } => {
                self.ensure_started(output);
                self.blocks.insert(*index, block.clone());
                self.block_start(*index, block, output);
            }
            CanonicalStreamEvent::TextDelta { index, text } => {
                self.ensure_block(*index, ContentBlockKind::Text, output);
                self.text_delta(*index, text, output);
            }
            CanonicalStreamEvent::ReasoningDelta { index, text } => {
                self.ensure_block(*index, ContentBlockKind::Reasoning, output);
                self.reasoning_delta(*index, text, output);
            }
            CanonicalStreamEvent::ReasoningSummaryDelta { index, part, text } => {
                self.ensure_block(*index, ContentBlockKind::Reasoning, output);
                self.reasoning_summary_delta(*index, *part, text, output);
            }
            CanonicalStreamEvent::ArtifactDelta { index, kind, data } => {
                if !self.blocks.contains_key(index) {
                    self.ensure_block(*index, ContentBlockKind::Reasoning, output);
                }
                self.artifact_delta(*index, kind, data, output);
            }
            CanonicalStreamEvent::ToolArgumentsDelta { index, data } => {
                self.ensure_block(*index, ContentBlockKind::ToolCall, output);
                self.tool_arguments
                    .entry(*index)
                    .or_default()
                    .push_str(data);
                self.tool_delta(*index, data, output);
            }
            CanonicalStreamEvent::RefusalDelta { index, text } => {
                self.ensure_block(*index, ContentBlockKind::Refusal, output);
                self.refusal_delta(*index, text, output);
            }
            CanonicalStreamEvent::BlockDone { index, block } => {
                // A buffered Responses snapshot can explicitly complete an item before a later cutoff.
                let completed = matches!(block, Some(crate::protocol::ir::ContentBlock::ToolCall(call))
                    if call.metadata.status == Some(crate::protocol::ir::ItemStatus::Completed));
                self.block_done(*index, self.interrupted && !completed, output);
            }
            CanonicalStreamEvent::UsageUpdate(usage) => merge_usage(&mut self.usage, usage),
            CanonicalStreamEvent::StatusUpdate(status) => {
                self.interrupted = status.is_interrupted();
            }
            CanonicalStreamEvent::Error(error) => {
                self.ensure_started(output);
                self.render_error(error, output);
                self.done = true;
            }
            CanonicalStreamEvent::ResponseDone(finish) => self.response_done(finish, output),
        }
    }

    pub(crate) fn finish(&mut self) -> Result<Bytes, StreamError> {
        if self.done {
            Ok(Bytes::new())
        } else {
            Err(StreamError::new(
                "stream_incomplete",
                "renderer finished before a canonical terminal event",
            ))
        }
    }

    fn start(&mut self, meta: &ResponseMeta, output: &mut Vec<u8>) {
        if let Some(id) = &meta.id {
            self.response_id = id.clone();
        }
        if let Some(model) = &meta.model {
            self.model = model.clone();
        }
        self.ensure_started(output);
    }

    fn ensure_started(&mut self, output: &mut Vec<u8>) {
        if self.started {
            return;
        }
        if self.response_id.is_empty() {
            self.response_id = crate::protocol::new_response_id();
        }
        self.started = true;
        match self.protocol {
            ProtocolKind::OpenAiChat => data_event(
                output,
                json!({
                    "id":chat_id(&self.response_id),"object":"chat.completion.chunk","model":self.model,
                    "choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":Value::Null}]
                }),
            ),
            ProtocolKind::OpenAiResponses => named_event(
                output,
                "response.created",
                json!({
                    "type":"response.created",
                    "response":self.responses_response("in_progress")
                }),
            ),
            ProtocolKind::AnthropicMessages => named_event(
                output,
                "message_start",
                json!({
                    "type":"message_start",
                    "message":{
                        "id":anthropic_id(&self.response_id),"type":"message","role":"assistant",
                        "model":self.model,"content":[],"stop_reason":Value::Null,
                        "stop_sequence":Value::Null,
                        "usage":self.wire_usage(anthropic_start_usage(&self.target_usage()))
                    }
                }),
            ),
            ProtocolKind::GeminiNative => {}
        }
    }

    fn ensure_block(&mut self, index: u32, kind: ContentBlockKind, output: &mut Vec<u8>) {
        if self.blocks.contains_key(&index) {
            return;
        }
        let header = BlockHeader {
            tool_kind: None,
            tool_namespace: None,
            kind,
            source_item_id: None,
            call_id: (kind == ContentBlockKind::ToolCall).then(|| format!("call_{index}")),
            name: (kind == ContentBlockKind::ToolCall).then(|| "tool".to_string()),
            artifacts: Vec::new(),
        };
        self.blocks.insert(index, header.clone());
        self.block_start(index, &header, output);
    }

    fn block_start(&mut self, index: u32, block: &BlockHeader, output: &mut Vec<u8>) {
        if !block.artifacts.is_empty() {
            self.block_artifacts.insert(
                index,
                block
                    .artifacts
                    .iter()
                    .map(|artifact| (artifact.kind.clone(), artifact.payload.clone()))
                    .collect(),
            );
        }
        self.emit_tool_continuation_carrier(index, block, output);
        let wire_index = self.allocate_wire_index(index);
        match self.protocol {
            ProtocolKind::OpenAiChat if block.kind == ContentBlockKind::ToolCall => {
                let tool_index = self.chat_tool_index(index);
                let signature = chat_tool_signature(block);
                let mut tool_call = if block.tool_kind == Some(ToolKind::Custom) {
                    json!({"index":tool_index,"id":block.call_id,"type":"custom", "custom":{"name":block.name,"input":""}})
                } else {
                    json!({"index":tool_index,"id":block.call_id,"type":"function", "function":{"name":block.name,"arguments":""}})
                };
                let mut delta = json!({"tool_calls":[tool_call.clone()]});
                if let Some(signature) = signature {
                    tool_call["extra_content"] =
                        json!({"google":{"thought_signature":signature.clone()}});
                    delta["tool_calls"] = json!([tool_call]);
                    delta["extra_fields"] = json!({"google":{"thought_signature":signature}});
                }
                if let Some(carrier) = encode_carrier(tool_call_entries(
                    block.call_id.as_deref().unwrap_or("call_stream"),
                    &block.artifacts,
                )) {
                    // Keep the native per-tool compatibility field for generic clients, while
                    // CONST-aware clients retain the model-bound continuation envelope here.
                    delta["extra_fields"]["const_api"]["continuation"] = json!(carrier);
                }
                data_event(
                    output,
                    json!({
                        "id":chat_id(&self.response_id),"object":"chat.completion.chunk","model":self.model,
                        "choices":[{"index":0,"delta":delta,"finish_reason":Value::Null}]
                    }),
                )
            }
            ProtocolKind::OpenAiResponses => {
                let item_id = response_item_id(index, block);
                let mut item = match block.kind {
                    ContentBlockKind::ToolCall => json!({
                        "id":item_id,
                        "type":"function_call","status":"in_progress","call_id":block.call_id,
                        "name":block.name,"arguments":""
                    }),
                    ContentBlockKind::Reasoning => json!({
                        "id":item_id,
                        "type":"reasoning","status":"in_progress","summary":[]
                    }),
                    _ => json!({
                        "id":item_id,
                        "type":"message","status":"in_progress","role":"assistant","content":[]
                    }),
                };
                if block.kind == ContentBlockKind::ToolCall {
                    if let Some(namespace) = &block.tool_namespace {
                        item["namespace"] = json!(namespace);
                    }
                    if block.tool_kind == Some(ToolKind::Custom) {
                        item["type"] = json!("custom_tool_call");
                        item.as_object_mut()
                            .map(|object| object.remove("arguments"));
                        item["input"] = json!("");
                    }
                }
                named_event(
                    output,
                    "response.output_item.added",
                    json!({"type":"response.output_item.added","output_index":wire_index,"item":item}),
                );
                let part = match block.kind {
                    ContentBlockKind::Text => Some(json!({
                        "type":"output_text","text":"","annotations":[]
                    })),
                    ContentBlockKind::Refusal => Some(json!({
                        "type":"refusal","refusal":""
                    })),
                    _ => None,
                };
                if let Some(part) = part {
                    named_event(
                        output,
                        "response.content_part.added",
                        json!({
                            "type":"response.content_part.added","output_index":wire_index,
                            "content_index":0,"item_id":response_item_id(index, block),"part":part
                        }),
                    );
                }
            }
            ProtocolKind::AnthropicMessages => {
                let content_block = match block.kind {
                    ContentBlockKind::ToolCall => json!({
                        "type":"tool_use","id":block.call_id,"name":block.name,"input":{}
                    }),
                    ContentBlockKind::Reasoning => block
                        .artifacts
                        .iter()
                        .find(|artifact| artifact.kind == ArtifactKind::AnthropicRedactedThinking)
                        .map(|artifact| json!({"type":"redacted_thinking","data":artifact.payload}))
                        .unwrap_or_else(|| json!({"type":"thinking","thinking":"","signature":""})),
                    ContentBlockKind::Refusal | ContentBlockKind::Text => {
                        json!({"type":"text","text":""})
                    }
                    _ => return,
                };
                named_event(
                    output,
                    "content_block_start",
                    json!({"type":"content_block_start","index":wire_index,"content_block":content_block}),
                );
            }
            ProtocolKind::GeminiNative | ProtocolKind::OpenAiChat => {}
        }
    }

    fn allocate_wire_index(&mut self, canonical_index: u32) -> u32 {
        if !matches!(
            self.protocol,
            ProtocolKind::OpenAiResponses | ProtocolKind::AnthropicMessages
        ) {
            self.wire_indices.insert(canonical_index, canonical_index);
            return canonical_index;
        }
        let wire_index = self.next_wire_index;
        self.next_wire_index = self.next_wire_index.saturating_add(1);
        self.wire_indices.insert(canonical_index, wire_index);
        wire_index
    }

    fn wire_index(&self, canonical_index: u32) -> u32 {
        self.wire_indices
            .get(&canonical_index)
            .copied()
            .unwrap_or(canonical_index)
    }

    fn next_synthetic_wire_index(&mut self) -> u32 {
        let index = self.next_wire_index;
        self.next_wire_index = self.next_wire_index.saturating_add(1);
        index
    }

    fn emit_tool_continuation_carrier(
        &mut self,
        canonical_index: u32,
        block: &BlockHeader,
        output: &mut Vec<u8>,
    ) {
        if block.kind != ContentBlockKind::ToolCall
            || !matches!(
                self.protocol,
                ProtocolKind::OpenAiResponses | ProtocolKind::AnthropicMessages
            )
        {
            return;
        }
        let call_id = block.call_id.as_deref().unwrap_or("call_stream");
        let Some(carrier) = encode_carrier(tool_call_entries(call_id, &block.artifacts)) else {
            return;
        };
        let wire_index = self.next_synthetic_wire_index();
        match self.protocol {
            ProtocolKind::OpenAiResponses => {
                let item = json!({
                    "id":format!("rs_const_carrier_{canonical_index}"),
                    "type":"reasoning",
                    "status":"completed",
                    "summary":[],
                    "encrypted_content":carrier,
                });
                named_event(
                    output,
                    "response.output_item.added",
                    json!({"type":"response.output_item.added","output_index":wire_index,"item":item}),
                );
                named_event(
                    output,
                    "response.output_item.done",
                    json!({"type":"response.output_item.done","output_index":wire_index,"item":item}),
                );
                self.response_output.insert(wire_index, item);
            }
            ProtocolKind::AnthropicMessages => {
                named_event(
                    output,
                    "content_block_start",
                    json!({
                        "type":"content_block_start",
                        "index":wire_index,
                        "content_block":{"type":"thinking","thinking":"","signature":""}
                    }),
                );
                named_event(
                    output,
                    "content_block_delta",
                    json!({
                        "type":"content_block_delta",
                        "index":wire_index,
                        "delta":{"type":"signature_delta","signature":carrier}
                    }),
                );
                named_event(
                    output,
                    "content_block_stop",
                    json!({"type":"content_block_stop","index":wire_index}),
                );
            }
            _ => {}
        }
    }

    fn text_delta(&mut self, index: u32, text: &str, output: &mut Vec<u8>) {
        self.block_text.entry(index).or_default().push_str(text);
        let wire_index = self.wire_index(index);
        match self.protocol {
            ProtocolKind::OpenAiChat => data_event(
                output,
                json!({
                    "id":chat_id(&self.response_id),"object":"chat.completion.chunk","model":self.model,
                    "choices":[{"index":0,"delta":{"content":text},"finish_reason":Value::Null}]
                }),
            ),
            ProtocolKind::OpenAiResponses => named_event(
                output,
                "response.output_text.delta",
                json!({
                    "type":"response.output_text.delta","output_index":wire_index,"content_index":0,
                    "item_id":self.responses_item_id(index),"delta":text
                }),
            ),
            ProtocolKind::AnthropicMessages => named_event(
                output,
                "content_block_delta",
                json!({"type":"content_block_delta","index":wire_index,"delta":{"type":"text_delta","text":text}}),
            ),
            ProtocolKind::GeminiNative => data_event(
                output,
                json!({"modelVersion":self.model,"candidates":[{"content":{"role":"model","parts":[{"text":text}]}}]}),
            ),
        }
    }

    fn reasoning_delta(&mut self, index: u32, text: &str, output: &mut Vec<u8>) {
        // Responses clients (including Codex) display reasoning from summary
        // parts by default and only expose raw reasoning_text under an opt-in
        // flag. Map foreign single-stream reasoning into summary_index 0 while
        // keeping same-protocol Responses raw reasoning faithful.
        if self.protocol == ProtocolKind::OpenAiResponses
            && self.source_protocol != Some(ProtocolKind::OpenAiResponses)
        {
            if !text.is_empty() {
                self.reasoning_summary_delta(index, 0, text, output);
            }
            return;
        }
        self.block_text.entry(index).or_default().push_str(text);
        let wire_index = self.wire_index(index);
        if self.protocol == ProtocolKind::AnthropicMessages
            && self.blocks.get(&index).is_some_and(|block| {
                block
                    .artifacts
                    .iter()
                    .any(|artifact| artifact.kind == ArtifactKind::AnthropicRedactedThinking)
            })
        {
            return;
        }
        match self.protocol {
            ProtocolKind::OpenAiChat => data_event(
                output,
                json!({
                    "id":chat_id(&self.response_id),"object":"chat.completion.chunk","model":self.model,
                    "choices":[{"index":0,"delta":{"reasoning_content":text},"finish_reason":Value::Null}]
                }),
            ),
            ProtocolKind::OpenAiResponses => named_event(
                output,
                "response.reasoning_text.delta",
                json!({
                    "type":"response.reasoning_text.delta",
                    "item_id":self.responses_item_id(index),
                    "output_index":wire_index,
                    "content_index":0,
                    "delta":text
                }),
            ),
            ProtocolKind::AnthropicMessages => named_event(
                output,
                "content_block_delta",
                json!({"type":"content_block_delta","index":wire_index,"delta":{"type":"thinking_delta","thinking":text}}),
            ),
            ProtocolKind::GeminiNative => data_event(
                output,
                json!({"modelVersion":self.model,"candidates":[{"content":{"role":"model","parts":[{"thought":true,"text":text}]}}]}),
            ),
        }
    }

    fn reasoning_summary_delta(&mut self, index: u32, part: u32, text: &str, output: &mut Vec<u8>) {
        if self.protocol == ProtocolKind::OpenAiResponses {
            let wire_index = self.wire_index(index);
            let item_id = self.responses_item_id(index);
            if self.started_reasoning_summaries.insert((index, part)) {
                named_event(
                    output,
                    "response.reasoning_summary_part.added",
                    json!({
                        "type":"response.reasoning_summary_part.added",
                        "item_id":item_id,
                        "output_index":wire_index,
                        "summary_index":part,
                        "part":{"type":"summary_text","text":""}
                    }),
                );
            }
            self.reasoning_summaries
                .entry(index)
                .or_default()
                .entry(part)
                .or_default()
                .push_str(text);
            named_event(
                output,
                "response.reasoning_summary_text.delta",
                json!({
                    "type":"response.reasoning_summary_text.delta",
                    "item_id":item_id,
                    "output_index":wire_index,
                    "summary_index":part,
                    "delta":text
                }),
            );
        } else {
            self.reasoning_delta(index, text, output);
        }
    }

    fn artifact_delta(
        &mut self,
        index: u32,
        kind: &ArtifactKind,
        data: &str,
        output: &mut Vec<u8>,
    ) {
        append_artifact_delta(&mut self.block_artifacts, index, kind, data);
        let owner = self.block_kind(index);
        let wire_index = self.wire_index(index);
        match self.protocol {
            ProtocolKind::AnthropicMessages
                if matches!(kind, ArtifactKind::AnthropicThinkingSignature) =>
            {
                named_event(
                    output,
                    "content_block_delta",
                    json!({"type":"content_block_delta","index":wire_index,"delta":{"type":"signature_delta","signature":data}}),
                )
            }
            ProtocolKind::GeminiNative
                if matches!(kind, ArtifactKind::GeminiThoughtSignature)
                    && owner != Some(ContentBlockKind::ToolCall) =>
            {
                let part = if owner == Some(ContentBlockKind::Reasoning) {
                    json!({"thought":true,"thoughtSignature":data})
                } else {
                    json!({"text":"","thoughtSignature":data})
                };
                data_event(
                    output,
                    json!({"modelVersion":self.model,"candidates":[{"content":{"role":"model","parts":[part]}}]}),
                )
            }
            ProtocolKind::OpenAiChat
                if matches!(kind, ArtifactKind::GeminiThoughtSignature)
                    && owner == Some(ContentBlockKind::ToolCall) =>
            {
                let tool_index = self.chat_tool_index(index);
                data_event(
                    output,
                    json!({
                        "id":chat_id(&self.response_id),"object":"chat.completion.chunk","model":self.model,
                        "choices":[{"index":0,"delta":{
                            "tool_calls":[{"index":tool_index,"extra_content":{"google":{"thought_signature":data}}}],
                            "extra_fields":{"google":{"thought_signature":data}}
                        },"finish_reason":Value::Null}]
                    }),
                )
            }
            _ => {}
        }
    }

    fn tool_delta(&mut self, index: u32, data: &str, output: &mut Vec<u8>) {
        let wire_index = self.wire_index(index);
        match self.protocol {
            ProtocolKind::OpenAiChat => {
                let tool_index = self.chat_tool_index(index);
                let tool = if self
                    .blocks
                    .get(&index)
                    .is_some_and(|header| header.tool_kind == Some(ToolKind::Custom))
                {
                    json!({"index":tool_index,"custom":{"input":data}})
                } else {
                    json!({"index":tool_index,"function":{"arguments":data}})
                };
                data_event(
                    output,
                    json!({
                        "id":chat_id(&self.response_id),"object":"chat.completion.chunk","model":self.model,
                        "choices":[{"index":0,"delta":{"tool_calls":[tool]},"finish_reason":Value::Null}]
                    }),
                )
            }
            ProtocolKind::OpenAiResponses => {
                let header = self.blocks.get(&index);
                let event =
                    if header.is_some_and(|header| header.tool_kind == Some(ToolKind::Custom)) {
                        "response.custom_tool_call_input.delta"
                    } else {
                        "response.function_call_arguments.delta"
                    };
                named_event(
                    output,
                    event,
                    json!({
                        "type":event,"output_index":wire_index,
                        "item_id":header.and_then(|header| header.source_item_id.clone()),
                        "call_id":header.and_then(|header| header.call_id.clone()),"delta":data
                    }),
                )
            }
            ProtocolKind::AnthropicMessages => named_event(
                output,
                "content_block_delta",
                json!({"type":"content_block_delta","index":wire_index,"delta":{"type":"input_json_delta","partial_json":data}}),
            ),
            ProtocolKind::GeminiNative => {}
        }
    }

    fn chat_tool_index(&mut self, canonical_index: u32) -> u32 {
        if let Some(index) = self.chat_tool_indices.get(&canonical_index) {
            return *index;
        }
        let index = self.next_chat_tool_index;
        self.next_chat_tool_index += 1;
        self.chat_tool_indices.insert(canonical_index, index);
        index
    }

    fn refusal_delta(&mut self, index: u32, text: &str, output: &mut Vec<u8>) {
        self.block_text.entry(index).or_default().push_str(text);
        let wire_index = self.wire_index(index);
        match self.protocol {
            ProtocolKind::OpenAiChat => data_event(
                output,
                json!({
                    "id":chat_id(&self.response_id),"object":"chat.completion.chunk","model":self.model,
                    "choices":[{"index":0,"delta":{"refusal":text},"finish_reason":Value::Null}]
                }),
            ),
            ProtocolKind::OpenAiResponses => named_event(
                output,
                "response.refusal.delta",
                json!({
                    "type":"response.refusal.delta","output_index":wire_index,"content_index":0,
                    "item_id":self.responses_item_id(index),"delta":text
                }),
            ),
            ProtocolKind::AnthropicMessages | ProtocolKind::GeminiNative => {
                self.text_delta(index, text, output)
            }
        }
    }

    fn block_done(&mut self, index: u32, interrupted: bool, output: &mut Vec<u8>) {
        if !self.done_blocks.insert(index) {
            return;
        }
        let wire_index = self.wire_index(index);
        if self.protocol == ProtocolKind::GeminiNative {
            self.flush_gemini_reasoning_carrier(index, output);
            if !interrupted {
                self.flush_gemini_tool(index, output);
            }
            self.flush_previous_part_carrier(index, output);
        } else if self.protocol == ProtocolKind::AnthropicMessages {
            self.flush_anthropic_reasoning_carrier(index, wire_index, output);
            named_event(
                output,
                "content_block_stop",
                json!({"type":"content_block_stop","index":wire_index}),
            );
            self.flush_previous_part_carrier(index, output);
        } else if self.protocol == ProtocolKind::OpenAiChat {
            self.flush_chat_reasoning_carrier(index, output);
            self.flush_previous_part_carrier(index, output);
        } else if self.protocol == ProtocolKind::OpenAiResponses {
            let Some(header) = self.blocks.get(&index).cloned() else {
                return;
            };
            let item_id = response_item_id(index, &header);
            let text = self.block_text.get(&index).cloned().unwrap_or_default();
            let item = match header.kind {
                ContentBlockKind::ToolCall => {
                    let arguments = self.tool_arguments.get(&index).cloned().unwrap_or_default();
                    let custom = header.tool_kind == Some(ToolKind::Custom);
                    let event = if custom {
                        "response.custom_tool_call_input.done"
                    } else {
                        "response.function_call_arguments.done"
                    };
                    let field = if custom { "input" } else { "arguments" };
                    if !interrupted {
                        named_event(
                            output,
                            event,
                            json!({
                                "type":event,"output_index":wire_index,
                                "item_id":item_id,"call_id":header.call_id,field:arguments
                            }),
                        );
                    }
                    let mut item = json!({
                        "id":item_id,"type":if custom {"custom_tool_call"} else {"function_call"},
                        "status":if interrupted {"incomplete"} else {"completed"},
                        "call_id":header.call_id,"name":header.name,field:arguments
                    });
                    if let Some(namespace) = &header.tool_namespace {
                        item["namespace"] = json!(namespace);
                    }
                    item
                }
                ContentBlockKind::Text => {
                    let part = json!({"type":"output_text","text":text,"annotations":[]});
                    named_event(
                        output,
                        "response.output_text.done",
                        json!({
                            "type":"response.output_text.done","output_index":wire_index,
                            "content_index":0,"item_id":item_id,"text":text
                        }),
                    );
                    named_event(
                        output,
                        "response.content_part.done",
                        json!({
                            "type":"response.content_part.done","output_index":wire_index,
                            "content_index":0,"item_id":item_id,"part":part
                        }),
                    );
                    json!({
                        "id":item_id,"type":"message","status":"completed",
                        "role":"assistant","content":[part]
                    })
                }
                ContentBlockKind::Refusal => {
                    let part = json!({"type":"refusal","refusal":text});
                    named_event(
                        output,
                        "response.refusal.done",
                        json!({
                            "type":"response.refusal.done","output_index":wire_index,
                            "content_index":0,"item_id":item_id,"refusal":text
                        }),
                    );
                    named_event(
                        output,
                        "response.content_part.done",
                        json!({
                            "type":"response.content_part.done","output_index":wire_index,
                            "content_index":0,"item_id":item_id,"part":part
                        }),
                    );
                    json!({
                        "id":item_id,"type":"message","status":"completed",
                        "role":"assistant","content":[part]
                    })
                }
                ContentBlockKind::Reasoning => {
                    let summaries = self.reasoning_summaries.remove(&index).unwrap_or_default();
                    let mut summary = Vec::with_capacity(summaries.len());
                    for (part_index, summary_text) in summaries {
                        self.started_reasoning_summaries
                            .remove(&(index, part_index));
                        let part = json!({"type":"summary_text","text":summary_text});
                        named_event(
                            output,
                            "response.reasoning_summary_text.done",
                            json!({
                                "type":"response.reasoning_summary_text.done",
                                "item_id":item_id,
                                "output_index":wire_index,
                                "summary_index":part_index,
                                "text":summary_text
                            }),
                        );
                        named_event(
                            output,
                            "response.reasoning_summary_part.done",
                            json!({
                                "type":"response.reasoning_summary_part.done",
                                "item_id":item_id,
                                "output_index":wire_index,
                                "summary_index":part_index,
                                "part":part
                            }),
                        );
                        summary.push(part);
                    }
                    if !text.is_empty() {
                        named_event(
                            output,
                            "response.reasoning_text.done",
                            json!({
                                "type":"response.reasoning_text.done",
                                "item_id":item_id,
                                "output_index":wire_index,
                                "content_index":0,
                                "text":text
                            }),
                        );
                    }
                    let mut item = json!({
                        "id":item_id,"type":"reasoning","status":"completed",
                        "summary":summary
                    });
                    if !text.is_empty() {
                        item["content"] = json!([{"type":"reasoning_text","text":text}]);
                    }
                    let artifacts = self.stream_artifacts(index, ContentBlockKind::Reasoning);
                    let native = artifacts
                        .iter()
                        .find(|artifact| artifact.kind == ArtifactKind::OpenAiEncryptedReasoning);
                    if artifacts.len() == 1 {
                        if let Some(native) = native {
                            item["encrypted_content"] = native.payload.clone();
                        } else if let Some(carrier) = encode_carrier(reasoning_entries(&artifacts))
                        {
                            item["encrypted_content"] = json!(carrier);
                        }
                    } else if let Some(carrier) = encode_carrier(reasoning_entries(&artifacts)) {
                        item["encrypted_content"] = json!(carrier);
                    }
                    item
                }
                _ => json!({
                    "id":item_id,"type":"message","status":"completed",
                    "role":"assistant","content":[]
                }),
            };
            if !(interrupted && header.kind == ContentBlockKind::ToolCall) {
                named_event(
                    output,
                    "response.output_item.done",
                    json!({"type":"response.output_item.done","output_index":wire_index,"item":item}),
                );
            }
            self.response_output.insert(wire_index, item);
            self.flush_previous_part_carrier(index, output);
        }
    }

    fn responses_item_id(&self, index: u32) -> String {
        self.blocks
            .get(&index)
            .map(|header| response_item_id(index, header))
            .unwrap_or_else(|| format!("msg_{index}"))
    }

    fn flush_gemini_tool(&mut self, index: u32, output: &mut Vec<u8>) {
        let Some(header) = self.blocks.get(&index) else {
            return;
        };
        if header.kind != ContentBlockKind::ToolCall {
            return;
        }
        let raw = self.tool_arguments.remove(&index).unwrap_or_default();
        let args = serde_json::from_str::<Value>(&raw).unwrap_or_else(|_| json!({}));
        let mut part = json!({"functionCall":{
            "id":header.call_id,"name":header.name,"args":args
        }});
        let artifacts = self.stream_artifacts(index, ContentBlockKind::ToolCall);
        let native = artifacts
            .iter()
            .find(|artifact| artifact.kind == ArtifactKind::GeminiThoughtSignature);
        if artifacts.len() == 1 {
            if let Some(native) = native {
                part["thoughtSignature"] = native.payload.clone();
            } else if let Some(carrier) = encode_carrier(tool_call_entries(
                header.call_id.as_deref().unwrap_or("call_stream"),
                &artifacts,
            )) {
                part["thoughtSignature"] = json!(carrier);
            }
        } else if let Some(carrier) = encode_carrier(tool_call_entries(
            header.call_id.as_deref().unwrap_or("call_stream"),
            &artifacts,
        )) {
            part["thoughtSignature"] = json!(carrier);
        }
        data_event(
            output,
            json!({
                "modelVersion":self.model,
                "candidates":[{"content":{"role":"model","parts":[part]}}]
            }),
        );
    }

    fn stream_artifacts(
        &self,
        index: u32,
        owner: ContentBlockKind,
    ) -> Vec<crate::protocol::ir::OpaqueArtifact> {
        self.block_artifacts
            .get(&index)
            .into_iter()
            .flatten()
            .filter(|(kind, _)| super::stream_target_supports_artifact(self.protocol, owner, kind))
            .map(|(kind, payload)| {
                stream_artifact(kind.clone(), payload.clone(), owner, Some(&self.model))
            })
            .collect()
    }

    fn flush_anthropic_reasoning_carrier(&self, index: u32, wire_index: u32, output: &mut Vec<u8>) {
        if self.blocks.get(&index).map(|block| block.kind) != Some(ContentBlockKind::Reasoning) {
            return;
        }
        let artifacts = self.stream_artifacts(index, ContentBlockKind::Reasoning);
        if artifacts.iter().any(|artifact| {
            matches!(
                artifact.kind,
                ArtifactKind::AnthropicThinkingSignature | ArtifactKind::AnthropicRedactedThinking
            )
        }) {
            return;
        }
        if let Some(carrier) = encode_carrier(reasoning_entries(&artifacts)) {
            named_event(
                output,
                "content_block_delta",
                json!({
                    "type":"content_block_delta",
                    "index":wire_index,
                    "delta":{"type":"signature_delta","signature":carrier}
                }),
            );
        }
    }

    fn flush_gemini_reasoning_carrier(&self, index: u32, output: &mut Vec<u8>) {
        if self.blocks.get(&index).map(|block| block.kind) != Some(ContentBlockKind::Reasoning) {
            return;
        }
        let artifacts = self.stream_artifacts(index, ContentBlockKind::Reasoning);
        if artifacts
            .iter()
            .any(|artifact| artifact.kind == ArtifactKind::GeminiThoughtSignature)
        {
            return;
        }
        if let Some(carrier) = encode_carrier(reasoning_entries(&artifacts)) {
            data_event(
                output,
                json!({
                    "modelVersion":self.model,
                    "candidates":[{"content":{"role":"model","parts":[{
                        "thought":true,"text":"","thoughtSignature":carrier
                    }]}}]
                }),
            );
        }
    }

    fn flush_chat_reasoning_carrier(&self, index: u32, output: &mut Vec<u8>) {
        if self.blocks.get(&index).map(|block| block.kind) != Some(ContentBlockKind::Reasoning) {
            return;
        }
        let artifacts = self.stream_artifacts(index, ContentBlockKind::Reasoning);
        if let Some(carrier) = encode_carrier(reasoning_entries(&artifacts)) {
            data_event(
                output,
                json!({
                    "id":chat_id(&self.response_id),"object":"chat.completion.chunk","model":self.model,
                    "choices":[{"index":0,"delta":{
                        "extra_fields":{"google":{"thought_signature":carrier}}
                    },"finish_reason":Value::Null}]
                }),
            );
        }
    }

    fn flush_previous_part_carrier(&mut self, index: u32, output: &mut Vec<u8>) {
        let Some(owner) = self.block_kind(index) else {
            return;
        };
        if matches!(
            owner,
            ContentBlockKind::Reasoning | ContentBlockKind::ToolCall
        ) {
            return;
        }
        let artifacts = self.stream_artifacts(index, owner);
        if artifacts.is_empty()
            || (self.protocol == ProtocolKind::GeminiNative
                && artifacts
                    .iter()
                    .any(|artifact| artifact.kind == ArtifactKind::GeminiThoughtSignature))
        {
            return;
        }
        let Some(carrier) = encode_carrier(previous_part_entries(&artifacts)) else {
            return;
        };
        match self.protocol {
            ProtocolKind::OpenAiResponses => {
                let wire_index = self.next_synthetic_wire_index();
                let item = json!({
                    "id":format!("rs_const_part_carrier_{index}"),
                    "type":"reasoning","status":"completed","summary":[],
                    "encrypted_content":carrier,
                });
                named_event(
                    output,
                    "response.output_item.added",
                    json!({"type":"response.output_item.added","output_index":wire_index,"item":item}),
                );
                named_event(
                    output,
                    "response.output_item.done",
                    json!({"type":"response.output_item.done","output_index":wire_index,"item":item}),
                );
                self.response_output.insert(wire_index, item);
            }
            ProtocolKind::AnthropicMessages => {
                let wire_index = self.next_synthetic_wire_index();
                named_event(
                    output,
                    "content_block_start",
                    json!({
                        "type":"content_block_start","index":wire_index,
                        "content_block":{"type":"thinking","thinking":"","signature":""}
                    }),
                );
                named_event(
                    output,
                    "content_block_delta",
                    json!({
                        "type":"content_block_delta","index":wire_index,
                        "delta":{"type":"signature_delta","signature":carrier}
                    }),
                );
                named_event(
                    output,
                    "content_block_stop",
                    json!({"type":"content_block_stop","index":wire_index}),
                );
            }
            ProtocolKind::OpenAiChat => data_event(
                output,
                json!({
                    "id":chat_id(&self.response_id),"object":"chat.completion.chunk","model":self.model,
                    "choices":[{"index":0,"delta":{
                        "extra_fields":{"google":{"thought_signature":carrier}}
                    },"finish_reason":Value::Null}]
                }),
            ),
            ProtocolKind::GeminiNative => data_event(
                output,
                json!({
                    "modelVersion":self.model,
                    "candidates":[{"content":{"role":"model","parts":[{
                        "text":"","thoughtSignature":carrier
                    }]}}]
                }),
            ),
        }
    }

    fn render_error(&mut self, error: &CanonicalError, output: &mut Vec<u8>) {
        // After content or a tool call starts, preserve the original terminal
        // error. Adding a new recovery signal could cause a duplicate action.
        let projected = self
            .source_protocol
            .filter(|&source| source != self.protocol && self.blocks.is_empty())
            .and_then(|_| crate::protocol::error::project_recovery_error(error, self.protocol));
        let error = projected.as_ref().unwrap_or(error);
        // A parser-level error can arrive after content_block_start but before
        // the provider's terminal event. A stop on an interrupted tool would
        // incorrectly authorize SDK consumers to finalize its arguments.
        if self.protocol == ProtocolKind::AnthropicMessages {
            for index in self
                .blocks
                .keys()
                .copied()
                .filter(|index| {
                    !self.done_blocks.contains(index)
                        && !(error.code == "response_interrupted"
                            && self.block_kind(*index) == Some(ContentBlockKind::ToolCall))
                })
                .collect::<Vec<_>>()
            {
                self.block_done(index, self.interrupted, output);
            }
        }
        let payload = json!({
            "error":{"type":error.code,"message":error.message,"code":error.provider_code}
        });
        match self.protocol {
            ProtocolKind::OpenAiResponses => {
                // Codex reads throttling from response.failed, not a statusless
                // error event. Do not invite a retry after publishing content.
                if projected.is_some()
                    && error.provider_code.as_deref() == Some("rate_limit_exceeded")
                {
                    let mut response = self.responses_response("failed");
                    response["error"] = payload["error"].clone();
                    named_event(
                        output,
                        "response.failed",
                        json!({"type":"response.failed","response":response}),
                    );
                    return;
                }
                // Public Responses uses top-level fields; Codex also reads the
                // nested provider error. Both require the JSON event type.
                let mut payload = payload;
                payload["type"] = json!("error");
                payload["code"] = json!(error.provider_code.as_ref().unwrap_or(&error.code));
                payload["message"] = json!(error.message);
                payload["param"] = Value::Null;
                named_event(output, "error", payload);
            }
            ProtocolKind::AnthropicMessages => named_event(
                output,
                "error",
                json!({"type":"error","error":{"type":error.code,"message":error.message}}),
            ),
            ProtocolKind::OpenAiChat => data_event(output, payload),
            ProtocolKind::GeminiNative => data_event(
                output,
                json!({"error":{
                    "code":error.details.as_ref().and_then(|v| v.get("http_code")).and_then(Value::as_u64).unwrap_or(500),
                    "status":error.provider_code.as_ref().unwrap_or(&error.code),
                    "message":error.message
                }}),
            ),
        }
    }

    fn response_done(&mut self, finish: &FinishDetail, output: &mut Vec<u8>) {
        if self.done {
            return;
        }
        self.ensure_started(output);
        if let Some((code, message)) = terminal_error(self.protocol, finish) {
            let cancelled = finish.reason == FinishReason::Cancelled;
            let gemini_cancelled = cancelled && self.protocol == ProtocolKind::GeminiNative;
            let error = CanonicalError {
                code: code.into(),
                message: message.into(),
                provider_code: if gemini_cancelled {
                    Some("CANCELLED".into())
                } else if cancelled {
                    Some(code.into())
                } else {
                    finish.original_reason.clone()
                },
                details: gemini_cancelled.then(|| json!({"http_code":499})),
                retryable: false,
            };
            self.render_error(&error, output);
            self.done = true;
            return;
        }
        if self.protocol == ProtocolKind::GeminiNative && !self.interrupted {
            for index in self.tool_arguments.keys().copied().collect::<Vec<_>>() {
                self.flush_gemini_tool(index, output);
            }
        }
        if self.protocol == ProtocolKind::OpenAiResponses {
            for index in self.blocks.keys().copied().collect::<Vec<_>>() {
                self.block_done(index, self.interrupted, output);
            }
        }
        let usage = self.target_usage();
        match self.protocol {
            ProtocolKind::OpenAiChat => {
                let has_refusal = self
                    .blocks
                    .values()
                    .any(|block| block.kind == ContentBlockKind::Refusal);
                data_event(
                    output,
                    json!({
                        "id":chat_id(&self.response_id),"object":"chat.completion.chunk","model":self.model,
                        "choices":[{"index":0,"delta":{},"finish_reason":encode_chat_finish(finish.reason, has_refusal)}],
                        "usage":self.wire_usage(crate::protocol::adapters::encode_chat_usage(&usage))
                    }),
                );
                output.extend_from_slice(b"data: [DONE]\n\n");
            }
            ProtocolKind::OpenAiResponses => {
                let (status, incomplete_details) =
                    responses_finish_fields(ResponseStatus::Completed, finish);
                let event = match status {
                    "incomplete" => "response.incomplete",
                    "cancelled" => "response.cancelled",
                    _ => "response.completed",
                };
                let mut response = self.responses_response(status);
                if let Some(details) = incomplete_details {
                    response["incomplete_details"] = details;
                }
                named_event(output, event, json!({"type":event,"response":response}));
            }
            ProtocolKind::AnthropicMessages => {
                named_event(
                    output,
                    "message_delta",
                    json!({
                        "type":"message_delta","delta":{"stop_reason":encode_anthropic_stop(finish),
                            "stop_sequence":finish.incomplete_details.as_ref().and_then(|details| details.get("stop_sequence"))},
                        "usage":self.wire_usage(anthropic_delta_usage(&usage))
                    }),
                );
                named_event(output, "message_stop", json!({"type":"message_stop"}));
            }
            ProtocolKind::GeminiNative => data_event(
                output,
                json!({
                    "modelVersion":self.model,
                    "candidates":[{"finishReason":gemini_finish(finish.reason)}],
                    "usageMetadata":self.wire_usage(crate::protocol::adapters::encode_gemini_usage(&usage))
                }),
            ),
        }
        self.done = true;
    }

    fn responses_response(&self, status: &str) -> Value {
        let output = self.response_output.values().cloned().collect::<Vec<_>>();
        let usage = self.target_usage();
        json!({
            "id":responses_id(&self.response_id),"object":"response","created_at":0,
            "status":status,"model":self.model,"output":output,"usage":self.wire_usage(responses_usage(&usage))
        })
    }
}

fn chat_tool_signature(block: &BlockHeader) -> Option<Value> {
    let native = block
        .artifacts
        .iter()
        .find(|artifact| artifact.kind == ArtifactKind::GeminiThoughtSignature);
    if block.artifacts.len() == 1 && native.is_some() {
        return native.map(|artifact| artifact.payload.clone());
    }
    let call_id = block.call_id.as_deref().unwrap_or("call_stream");
    encode_carrier(tool_call_entries(call_id, &block.artifacts)).map(Value::String)
}

fn append_artifact_delta(
    artifacts: &mut BTreeMap<u32, Vec<(ArtifactKind, Value)>>,
    index: u32,
    kind: &ArtifactKind,
    data: &str,
) {
    let values = artifacts.entry(index).or_default();
    if let Some((_, payload)) = values.iter_mut().find(|(existing, _)| existing == kind) {
        if let Some(existing) = payload.as_str() {
            *payload = Value::String(format!("{existing}{data}"));
        }
        return;
    }
    values.push((kind.clone(), Value::String(data.to_string())));
}

fn response_item_id(index: u32, header: &BlockHeader) -> String {
    if header.tool_kind == Some(ToolKind::Custom) {
        return header
            .source_item_id
            .as_deref()
            .filter(|id| id.starts_with("ctc_"))
            .map(str::to_owned)
            .unwrap_or_else(|| format!("ctc_{index}"));
    }
    header
        .source_item_id
        .clone()
        .unwrap_or_else(|| match header.kind {
            ContentBlockKind::ToolCall => format!("fc_{index}"),
            ContentBlockKind::Reasoning => format!("rs_{index}"),
            _ => format!("msg_{index}"),
        })
}

fn named_event(output: &mut Vec<u8>, event: &str, value: Value) {
    output.extend_from_slice(format!("event: {event}\n").as_bytes());
    data_event(output, value);
}

fn data_event(output: &mut Vec<u8>, value: Value) {
    output.extend_from_slice(b"data: ");
    output.extend_from_slice(
        serde_json::to_string(&value)
            .unwrap_or_else(|_| "{}".to_string())
            .as_bytes(),
    );
    output.extend_from_slice(b"\n\n");
}

fn block_event_index(event: &CanonicalStreamEvent) -> Option<u32> {
    match event {
        CanonicalStreamEvent::BlockStart { index, .. }
        | CanonicalStreamEvent::TextDelta { index, .. }
        | CanonicalStreamEvent::ReasoningDelta { index, .. }
        | CanonicalStreamEvent::ReasoningSummaryDelta { index, .. }
        | CanonicalStreamEvent::RefusalDelta { index, .. }
        | CanonicalStreamEvent::ToolArgumentsDelta { index, .. }
        | CanonicalStreamEvent::ArtifactDelta { index, .. }
        | CanonicalStreamEvent::BlockDone { index, .. } => Some(*index),
        _ => None,
    }
}

fn usage_value(value: &UsageValue) -> u64 {
    value.value.unwrap_or(0)
}

fn insert_optional_usage(target: &mut Map<String, Value>, name: &str, value: Option<u64>) {
    if let Some(value) = value {
        target.insert(name.to_string(), json!(value));
    }
}

fn anthropic_start_usage(usage: &Usage) -> Value {
    let mut value = Map::new();
    value.insert(
        "input_tokens".to_string(),
        json!(usage_value(&usage.input_tokens)),
    );
    value.insert("output_tokens".to_string(), json!(0));
    insert_optional_usage(
        &mut value,
        "cache_read_input_tokens",
        usage.cache_read_tokens.value,
    );
    insert_optional_usage(
        &mut value,
        "cache_creation_input_tokens",
        usage
            .cache_write_tokens
            .value
            .or(usage.cache_creation_tokens.value),
    );
    Value::Object(value)
}

fn anthropic_delta_usage(usage: &Usage) -> Value {
    let mut value = Map::new();
    insert_optional_usage(&mut value, "input_tokens", usage.input_tokens.value);
    value.insert(
        "output_tokens".to_string(),
        json!(usage_value(&usage.output_tokens)),
    );
    insert_optional_usage(
        &mut value,
        "cache_read_input_tokens",
        usage.cache_read_tokens.value,
    );
    insert_optional_usage(
        &mut value,
        "cache_creation_input_tokens",
        usage
            .cache_write_tokens
            .value
            .or(usage.cache_creation_tokens.value),
    );
    if let Some(thinking_tokens) = usage.reasoning_tokens.value {
        value.insert(
            "output_tokens_details".to_string(),
            json!({"thinking_tokens":thinking_tokens}),
        );
    }
    Value::Object(value)
}

fn responses_usage(usage: &Usage) -> Value {
    json!({
        "input_tokens":usage_value(&usage.input_tokens),
        "output_tokens":usage_value(&usage.output_tokens),
        "total_tokens":usage_value(&usage.total_tokens),
        "input_tokens_details":{
            "cached_tokens":usage_value(&usage.cache_read_tokens),
            "cache_write_tokens":usage_value(&usage.cache_write_tokens)
        },
        "output_tokens_details":{"reasoning_tokens":usage_value(&usage.reasoning_tokens)}
    })
}

fn gemini_finish(reason: FinishReason) -> &'static str {
    match reason {
        FinishReason::Length => "MAX_TOKENS",
        FinishReason::PauseTurn => "FINISH_REASON_UNSPECIFIED",
        FinishReason::Refusal | FinishReason::ContentFilter => "SAFETY",
        _ => "STOP",
    }
}

fn chat_id(id: &str) -> String {
    if id.starts_with("chatcmpl_") {
        id.to_string()
    } else {
        format!("chatcmpl_{id}")
    }
}

fn responses_id(id: &str) -> String {
    if id.starts_with("resp_") {
        id.to_string()
    } else {
        format!("resp_{id}")
    }
}

fn anthropic_id(id: &str) -> String {
    if id.starts_with("msg_") {
        id.to_string()
    } else {
        format!("msg_{id}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool_header(tool_kind: ToolKind, source_item_id: Option<&str>) -> BlockHeader {
        BlockHeader {
            tool_kind: Some(tool_kind),
            tool_namespace: None,
            kind: ContentBlockKind::ToolCall,
            source_item_id: source_item_id.map(str::to_owned),
            call_id: Some("call_test".to_string()),
            name: Some("test_tool".to_string()),
            artifacts: Vec::new(),
        }
    }

    #[test]
    fn custom_responses_items_use_the_custom_tool_id_prefix() {
        assert_eq!(
            response_item_id(3, &tool_header(ToolKind::Custom, Some("fc_3"))),
            "ctc_3"
        );
        assert_eq!(
            response_item_id(3, &tool_header(ToolKind::Custom, Some("ctc_upstream"))),
            "ctc_upstream"
        );
        assert_eq!(
            response_item_id(3, &tool_header(ToolKind::Function, Some("fc_upstream"))),
            "fc_upstream"
        );
    }

    #[test]
    fn responses_usage_details_are_always_numeric() {
        let value = responses_usage(&Usage::default());
        assert_eq!(value["input_tokens_details"]["cached_tokens"], 0);
        assert_eq!(value["input_tokens_details"]["cache_write_tokens"], 0);
        assert_eq!(value["output_tokens_details"]["reasoning_tokens"], 0);
    }

    #[test]
    fn stream_usage_uses_the_target_protocol_cache_convention() {
        let usage = Usage {
            input_tokens: UsageValue::reported(60).unwrap(),
            output_tokens: UsageValue::reported(20).unwrap(),
            total_tokens: UsageValue::reported(80).unwrap(),
            cache_read_tokens: UsageValue::reported(30).unwrap(),
            cache_write_tokens: UsageValue::reported(10).unwrap(),
            ..Usage::default()
        };
        let mut renderer = StreamRenderer::new(ProtocolKind::OpenAiChat, "target")
            .with_source_protocol(ProtocolKind::AnthropicMessages);
        renderer
            .push(&CanonicalStreamEvent::UsageUpdate(Box::new(usage)))
            .unwrap();
        let wire = String::from_utf8(
            renderer
                .push(&CanonicalStreamEvent::ResponseDone(FinishDetail::stop()))
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(wire.contains("\"prompt_tokens\":100"));
        assert!(wire.contains("\"total_tokens\":120"));
    }

    #[test]
    fn anthropic_stream_usage_omits_unavailable_optional_fields() {
        let start = anthropic_start_usage(&Usage::default());
        assert_eq!(start["input_tokens"], 0);
        assert_eq!(start["output_tokens"], 0);
        assert!(start.get("cache_read_input_tokens").is_none());
        assert!(start.get("cache_creation_input_tokens").is_none());

        let delta = anthropic_delta_usage(&Usage::default());
        assert!(delta.get("input_tokens").is_none());
        assert_eq!(delta["output_tokens"], 0);
        assert!(delta.get("output_tokens_details").is_none());
    }

    #[test]
    fn anthropic_error_closes_open_content_blocks() {
        let mut renderer = StreamRenderer::new(ProtocolKind::AnthropicMessages, "claude");
        renderer
            .push(&CanonicalStreamEvent::ResponseStart(ResponseMeta {
                id: Some("msg_error".to_string()),
                model: Some("claude".to_string()),
                status: crate::protocol::ir::ResponseStatus::InProgress,
                provider_event_id: None,
            }))
            .unwrap();
        renderer
            .push(&CanonicalStreamEvent::BlockStart {
                index: 0,
                block: BlockHeader {
                    tool_kind: None,
                    tool_namespace: None,
                    kind: ContentBlockKind::Text,
                    source_item_id: None,
                    call_id: None,
                    name: None,
                    artifacts: Vec::new(),
                },
            })
            .unwrap();
        renderer
            .push(&CanonicalStreamEvent::TextDelta {
                index: 0,
                text: "partial".to_string(),
            })
            .unwrap();
        let error = renderer
            .push(&CanonicalStreamEvent::Error(CanonicalError {
                code: "upstream_error".to_string(),
                message: "failed".to_string(),
                retryable: false,
                provider_code: None,
                details: None,
            }))
            .unwrap();
        let wire = String::from_utf8(error.to_vec()).unwrap();
        assert!(wire.contains("content_block_stop"));
        assert!(wire.contains("event: error"));
        assert!(wire.find("content_block_stop") < wire.find("event: error"));
    }
}
