use crate::protocol::convert_non_stream;
use crate::protocol::ir::{
    ArtifactAffinity, ArtifactKind, BlockMetadata, CanonicalError, CanonicalResponseV2,
    CanonicalStreamEvent, ContentBlock, FinishDetail, FinishReason, MediaBlock, MediaSource,
    ResponseStatus, TextBlock, Usage,
};
use crate::protocol::kind::ProtocolKind;
use crate::protocol::stream::{
    CanonicalAccumulator, MAX_STREAM_BYTES, StreamParser, StreamRenderer, Utf8ChunkDecoder,
    decode_sse_frames, events_from_response_with_notices, stream_converter,
    stream_rendering_notices,
};

const PROTOCOLS: [ProtocolKind; 4] = [
    ProtocolKind::OpenAiResponses,
    ProtocolKind::OpenAiChat,
    ProtocolKind::AnthropicMessages,
    ProtocolKind::GeminiNative,
];

fn stream_fixture(protocol: ProtocolKind) -> Vec<u8> {
    let bytes: &[u8] = match protocol {
        ProtocolKind::OpenAiResponses => {
            include_bytes!("../../../tests/fixtures/protocol-v2/openai-responses/basic-tools.sse")
        }
        ProtocolKind::OpenAiChat => {
            include_bytes!("../../../tests/fixtures/protocol-v2/openai-chat/basic-tools.sse")
        }
        ProtocolKind::AnthropicMessages => {
            include_bytes!("../../../tests/fixtures/protocol-v2/anthropic-messages/basic-tools.sse")
        }
        ProtocolKind::GeminiNative => {
            include_bytes!("../../../tests/fixtures/protocol-v2/gemini-native/basic-tools.sse")
        }
    };
    bytes.to_vec()
}
fn parse_chunks(protocol: ProtocolKind, input: &[u8], cuts: &[usize]) -> Vec<CanonicalStreamEvent> {
    let mut parser = StreamParser::new(protocol, "source-model");
    let mut events = Vec::new();
    let mut start = 0;
    for &end in cuts {
        events.extend(parser.push(&input[start..end]).expect("stream chunk"));
        start = end;
    }
    events.extend(parser.push(&input[start..]).expect("stream tail"));
    events.extend(parser.finish().expect("stream finish"));
    events
}

fn every_boundary(length: usize) -> Vec<usize> {
    (1..length).collect()
}

fn randomized_boundaries(length: usize) -> Vec<usize> {
    let mut state = 0x9e37_79b9_u32;
    let mut offset = 0usize;
    let mut cuts = Vec::new();
    while offset < length {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        offset = (offset + 1 + (state as usize % 17)).min(length);
        if offset < length {
            cuts.push(offset);
        }
    }
    cuts
}

fn final_response(events: &[CanonicalStreamEvent]) -> CanonicalResponseV2 {
    let mut accumulator = CanonicalAccumulator::new();
    for event in events {
        accumulator.push(event).expect("accumulate event");
    }
    accumulator.finish().expect("final response")
}

fn response_text(events: &[CanonicalStreamEvent]) -> String {
    final_response(events)
        .blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn all_protocol_streams_are_independent_of_utf8_and_sse_chunk_boundaries() {
    for protocol in PROTOCOLS {
        let input = stream_fixture(protocol);
        let expected = parse_chunks(protocol, &input, &[]);
        assert_eq!(response_text(&expected), "Hello 世界", "{protocol}");
        assert_eq!(
            parse_chunks(protocol, &input, &every_boundary(input.len())),
            expected,
            "{protocol} every boundary"
        );
        assert_eq!(
            parse_chunks(protocol, &input, &randomized_boundaries(input.len())),
            expected,
            "{protocol} randomized boundaries"
        );
    }
}

#[test]
fn multiline_sse_data_crlf_and_duplicate_terminal_produce_one_done_event() {
    let input = concat!(
        "data: {\"id\":\"chat-1\",\n",
        "data: \"model\":\"source-model\",\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\r\n\r\n",
        "data: [DONE]\r\n\r\n",
        "data: [DONE]\r\n\r\n"
    );
    let events = parse_chunks(
        ProtocolKind::OpenAiChat,
        input.as_bytes(),
        &every_boundary(input.len()),
    );
    assert_eq!(response_text(&events), "ok");
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, CanonicalStreamEvent::ResponseDone(_)))
            .count(),
        1
    );
}

#[test]
fn four_by_four_stream_rendering_roundtrips_final_text_and_terminal_reason() {
    for source in PROTOCOLS {
        let source_events = parse_chunks(source, &stream_fixture(source), &[]);
        for target in PROTOCOLS {
            let mut renderer = StreamRenderer::new(target, "target-model");
            let mut wire = Vec::new();
            for event in &source_events {
                wire.extend_from_slice(&renderer.push(event).expect("render event"));
            }
            wire.extend_from_slice(&renderer.finish().expect("render finish"));
            let target_events = parse_chunks(target, &wire, &randomized_boundaries(wire.len()));
            assert_eq!(
                response_text(&target_events),
                "Hello 世界",
                "{source} -> {target}"
            );
            assert!(target_events.iter().any(|event| matches!(
                event,
                CanonicalStreamEvent::ResponseDone(done) if done.reason == FinishReason::Stop
            )));
        }
    }
}

#[test]
fn responses_renderer_emits_complete_content_lifecycle_and_final_output() {
    let source = parse_chunks(
        ProtocolKind::OpenAiChat,
        concat!(
            "data: {\"id\":\"chat-1\",\"model\":\"source\",\"choices\":[{\"delta\":{\"content\":\"hello\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chat-1\",\"model\":\"source\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        )
        .as_bytes(),
        &[],
    );
    let mut renderer = StreamRenderer::new(ProtocolKind::OpenAiResponses, "target");
    let mut wire = Vec::new();
    for event in &source {
        wire.extend_from_slice(&renderer.push(event).expect("render responses event"));
    }
    wire.extend_from_slice(&renderer.finish().expect("finish responses stream"));
    let wire = String::from_utf8(wire).expect("utf8 responses stream");

    for event in [
        "response.output_item.added",
        "response.content_part.added",
        "response.output_text.delta",
        "response.output_text.done",
        "response.content_part.done",
        "response.output_item.done",
        "response.completed",
    ] {
        assert!(
            wire.contains(&format!("event: {event}\n")),
            "missing {event}"
        );
    }
    assert!(wire.contains("\"output\":[{\"content\":[{\"annotations\":[],\"text\":\"hello\",\"type\":\"output_text\"}]"));
    assert_eq!(
        response_text(&parse_chunks(
            ProtocolKind::OpenAiResponses,
            wire.as_bytes(),
            &randomized_boundaries(wire.len()),
        )),
        "hello"
    );
}

#[test]
fn malformed_json_is_a_stable_stream_error() {
    let mut parser = StreamParser::new(ProtocolKind::OpenAiChat, "model");
    let error = parser
        .push(b"data: {not-json}\n\n")
        .expect_err("malformed stream event");
    assert_eq!(error.code(), "stream_event_json_invalid");
}

#[test]
fn unknown_stream_metadata_and_semantic_payloads_do_not_abort_cross_protocol_streams() {
    let cases = [
        (
            ProtocolKind::OpenAiChat,
            "data: {\"choices\":[{\"delta\":{\"future_content\":\"important\"}}]}\n\n",
        ),
        (
            ProtocolKind::OpenAiResponses,
            "event: response.future.delta\ndata: {\"type\":\"response.future.delta\",\"delta\":\"important\"}\n\n",
        ),
        (
            ProtocolKind::AnthropicMessages,
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"future_delta\",\"value\":\"important\"}}\n\n",
        ),
        (
            ProtocolKind::GeminiNative,
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"futurePart\":\"important\"}]}}]}\n\n",
        ),
    ];

    for (protocol, input) in cases {
        let mut parser = StreamParser::new(protocol, "model");
        parser
            .push(input.as_bytes())
            .unwrap_or_else(|error| panic!("{protocol} aborted on future stream data: {error}"));
    }

    let mut parser = StreamParser::new(ProtocolKind::OpenAiResponses, "model");
    parser
        .push(
            b"event: rate_limits.updated\ndata: {\"type\":\"rate_limits.updated\",\"remaining\":10}\n\n"
        )
        .expect("metadata event");
}

#[test]
fn anthropic_unknown_content_block_stop_is_reported_without_aborting() {
    let mut parser = StreamParser::new(ProtocolKind::AnthropicMessages, "model");
    parser
        .push(b"event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":9}\n\n")
        .expect("unknown block stop should remain recoverable");
    parser.finish().expect("stream finish");

    let notices = parser.take_notices();
    assert!(notices.iter().any(|notice| {
        notice.code == "stream_block_stop_unknown"
            && notice.path == "$.stream.content_block_stop[9]"
    }));
}

#[test]
fn tool_call_identity_and_partial_arguments_roundtrip_across_every_target() {
    let raw = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg-tools\",\"model\":\"claude\",\"usage\":{\"input_tokens\":7,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read_file\",\"input\":{}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"README.md\\\"}\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":3}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    );
    let source_events = parse_chunks(
        ProtocolKind::AnthropicMessages,
        raw.as_bytes(),
        &randomized_boundaries(raw.len()),
    );

    for target in PROTOCOLS {
        let mut renderer = StreamRenderer::new(target, "target-model");
        let mut wire = Vec::new();
        for event in &source_events {
            wire.extend_from_slice(&renderer.push(event).unwrap());
        }
        wire.extend_from_slice(&renderer.finish().unwrap());
        let target_events = parse_chunks(target, &wire, &every_boundary(wire.len()));
        let response = final_response(&target_events);
        let call = response
            .blocks
            .iter()
            .find_map(|block| match block {
                ContentBlock::ToolCall(call) => Some(call),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{target} tool call"));
        assert_eq!(call.id, "toolu_1", "{target}");
        assert_eq!(call.name, "read_file", "{target}");
        assert_eq!(
            call.arguments.as_ref().unwrap()["path"],
            "README.md",
            "{target}"
        );
        assert_eq!(response.finish.reason, FinishReason::ToolCalls, "{target}");
        assert_eq!(response.usage.input_tokens.value, Some(7), "{target}");
        assert_eq!(response.usage.output_tokens.value, Some(3), "{target}");
    }
}

#[test]
fn chat_custom_tool_input_roundtrips_through_responses_stream_without_json_coercion() {
    let raw = concat!(
        "data: {\"id\":\"chatcmpl-custom\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_patch\",\"type\":\"custom\",\"custom\":{\"name\":\"apply_patch\",\"input\":\"\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"custom\":{\"input\":\"*** Begin Patch\\n\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"custom\":{\"input\":\"世界\\n*** End Patch\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let mut events = parse_chunks(
        ProtocolKind::OpenAiChat,
        raw.as_bytes(),
        &every_boundary(raw.len()),
    );
    for target in [ProtocolKind::OpenAiResponses, ProtocolKind::OpenAiChat] {
        let mut renderer = StreamRenderer::new(target, "target-model");
        let mut wire = Vec::new();
        for event in &events {
            wire.extend(renderer.push(event).unwrap());
        }
        wire.extend(renderer.finish().unwrap());
        events = parse_chunks(target, &wire, &every_boundary(wire.len()));
        let response = final_response(&events);
        let calls = response
            .blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolCall(call) => Some(call),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].kind, crate::protocol::ir::ToolKind::Custom);
        assert_eq!(calls[0].id, "call_patch");
        assert_eq!(calls[0].name, "apply_patch");
        assert_eq!(
            calls[0].raw_arguments.as_deref(),
            Some("*** Begin Patch\n世界\n*** End Patch")
        );
    }
}

#[test]
fn chat_usage_after_finish_reason_survives_all_stream_targets_and_eof() {
    for terminator in ["", "data: [DONE]\n\n"] {
        let raw = format!(
            "{}{}",
            concat!(
                "data: {\"id\":\"chatcmpl-usage\",\"choices\":[{\"delta\":{\"content\":\"partial\"},\"finish_reason\":\"length\"}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":17,\"completion_tokens\":11,\"total_tokens\":28,\"prompt_tokens_details\":{\"cached_tokens\":8},\"completion_tokens_details\":{\"reasoning_tokens\":6}}}\n\n"
            ),
            terminator
        );
        let events = parse_chunks(
            ProtocolKind::OpenAiChat,
            raw.as_bytes(),
            &every_boundary(raw.len()),
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, CanonicalStreamEvent::ResponseDone(_)))
                .count(),
            1
        );
        for target in PROTOCOLS {
            let mut renderer = StreamRenderer::new(target, "target-model")
                .with_source_protocol(ProtocolKind::OpenAiChat);
            let mut wire = Vec::new();
            for event in &events {
                wire.extend(renderer.push(event).unwrap());
            }
            wire.extend(renderer.finish().unwrap());
            let response = final_response(&parse_chunks(
                target,
                &wire,
                &randomized_boundaries(wire.len()),
            ));
            assert_eq!(response.finish.reason, FinishReason::Length, "{target}");
            let usage = response
                .usage
                .translated_for_protocol(target, ProtocolKind::OpenAiChat);
            assert_eq!(usage.input_tokens.value, Some(17), "{target}");
            assert_eq!(usage.output_tokens.value, Some(11), "{target}");
            assert_eq!(usage.cache_read_tokens.value, Some(8), "{target}");
            assert_eq!(usage.reasoning_tokens.value, Some(6), "{target}");
        }
    }
}

#[test]
fn gemini_terminal_waits_for_real_finish_and_late_usage() {
    let raw = concat!(
        "data: {\"candidates\":[{\"finishReason\":\"FINISH_REASON_UNSPECIFIED\",\"content\":{\"parts\":[{\"text\":\"first\"}]}}]}\n\n",
        "data: {\"candidates\":[{\"finishReason\":\"STOP\",\"content\":{\"parts\":[{\"text\":\" second\"}]}}]}\n\n",
        "data: {\"usageMetadata\":{\"promptTokenCount\":5,\"candidatesTokenCount\":3,\"thoughtsTokenCount\":2,\"totalTokenCount\":10}}\n\n",
    );
    let events = parse_chunks(
        ProtocolKind::GeminiNative,
        raw.as_bytes(),
        &every_boundary(raw.len()),
    );
    let response = final_response(&events);
    assert_eq!(response.finish.reason, FinishReason::Stop);
    assert!(matches!(&response.blocks[0], ContentBlock::Text(text) if text.text == "first second"));
    assert_eq!(response.usage.output_tokens.value, Some(5));
    assert_eq!(response.usage.reasoning_tokens.value, Some(2));

    for (payload, finish) in [
        (
            r#"{"promptFeedback":{"blockReason":"SAFETY"}}"#,
            FinishReason::ContentFilter,
        ),
        (
            r#"{"candidates":[{"finishReason":"MALFORMED_FUNCTION_CALL"}]}"#,
            FinishReason::Error,
        ),
    ] {
        let data = format!("data: {payload}\n\n");
        let events = parse_chunks(ProtocolKind::GeminiNative, data.as_bytes(), &[]);
        let result = final_response(&events);
        assert_eq!(result.finish.reason, finish);
        assert_eq!(result.error.is_some(), finish == FinishReason::Error);
    }
}

#[test]
fn signed_gemini_parts_remain_separate_and_public_summaries_keep_their_item() {
    let raw = concat!(
        r#"data: {"candidates":[{"content":{"parts":["#,
        r#"{"thought":true,"text":"one","thoughtSignature":"sig-one"},"#,
        r#"{"thought":true,"text":"two","thoughtSignature":"sig-two"}]},"finishReason":"STOP"}]}"#,
        "\n\n"
    );
    let result = final_response(&parse_chunks(
        ProtocolKind::GeminiNative,
        raw.as_bytes(),
        &[],
    ));
    let signatures: Vec<_> = result
        .blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Reasoning(reason) => reason.artifacts.first()?.payload.as_str(),
            _ => None,
        })
        .collect();
    assert_eq!(signatures, ["sig-one", "sig-two"]);
    let raw = concat!(
        "data: {\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":0,\"summary_index\":0,\"delta\":\"public one\"}\n\n",
        "data: {\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":1,\"summary_index\":0,\"delta\":\"public two\"}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"status\":\"completed\",\"output\":[]}}\n\n"
    );
    let events = parse_chunks(ProtocolKind::OpenAiResponses, raw.as_bytes(), &[]);
    for target in PROTOCOLS {
        let mut renderer = StreamRenderer::new(target, "m");
        let mut wire = Vec::new();
        for event in &events {
            wire.extend(renderer.push(event).unwrap());
        }
        wire.extend(renderer.finish().unwrap());
        let frames = decode_sse_frames(&wire).unwrap();
        let messages: Vec<serde_json::Value> = frames
            .iter()
            .filter_map(|(_, s)| serde_json::from_str(s).ok())
            .collect();
        if target == ProtocolKind::OpenAiResponses {
            let terminal = messages
                .iter()
                .find(|v| v["type"] == "response.completed")
                .unwrap();
            assert_eq!(
                terminal
                    .pointer("/response/output/0/summary/0/text")
                    .unwrap(),
                "public one"
            );
            assert_eq!(
                terminal
                    .pointer("/response/output/1/summary/0/text")
                    .unwrap(),
                "public two"
            );
        } else {
            let field = match target {
                ProtocolKind::OpenAiChat => "/choices/0/delta/reasoning_content",
                ProtocolKind::GeminiNative => "/candidates/0/content/parts/0/text",
                _ => "/delta/thinking",
            };
            let text: String = messages
                .iter()
                .filter_map(|v| v.pointer(field)?.as_str())
                .collect();
            assert_eq!(text, "public onepublic two", "{target}");
        }
    }
}

#[test]
fn interleaved_tool_deltas_render_as_sequential_anthropic_blocks() {
    let raw = concat!(
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"a\",\"type\":\"function\",\"function\":{\"name\":\"one\",\"arguments\":\"{\"}},{\"index\":1,\"id\":\"b\",\"type\":\"function\",\"function\":{\"name\":\"two\",\"arguments\":\"{\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"function\":{\"arguments\":\"}\"}},{\"index\":0,\"function\":{\"arguments\":\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n"
    );
    let events = parse_chunks(ProtocolKind::OpenAiChat, raw.as_bytes(), &[]);
    let mut renderer = StreamRenderer::new(ProtocolKind::AnthropicMessages, "m");
    let mut wire = Vec::new();
    for event in &events {
        wire.extend(renderer.push(event).unwrap());
    }
    wire.extend(renderer.finish().unwrap());
    let mut active = None;
    let mut ids = Vec::new();
    for (_, data) in decode_sse_frames(&wire).unwrap() {
        let event: serde_json::Value = serde_json::from_str(&data).unwrap();
        let index = event["index"].as_u64();
        match event["type"].as_str() {
            Some("content_block_start") => {
                assert!(active.is_none());
                active = index;
                ids.push(event["content_block"]["id"].as_str().unwrap().to_owned());
            }
            Some("content_block_delta") => assert_eq!(active, index),
            Some("content_block_stop") => assert_eq!(active.take(), index),
            _ => {}
        }
    }
    assert!(active.is_none());
    assert_eq!(ids, ["a", "b"]);
}

#[test]
fn chat_tool_waits_for_its_name_and_retains_early_arguments() {
    let prefix = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"arguments\":\"{\\\"ok\\\":\"}}]}}]}\n\n";
    let named = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"lookup\",\"arguments\":\"true}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n";
    let mut parser = StreamParser::new(ProtocolKind::OpenAiChat, "m");
    let mut events = parser.push(prefix.as_bytes()).unwrap();
    assert!(
        events
            .iter()
            .all(|e| !matches!(e, CanonicalStreamEvent::BlockStart { .. }))
    );
    events.extend(parser.push(named.as_bytes()).unwrap());
    events.extend(parser.finish().unwrap());
    assert!(
        matches!(&final_response(&events).blocks[..], [ContentBlock::ToolCall(call)] if call.id == "c1" && call.name == "lookup" && call.arguments.as_ref().unwrap()["ok"] == true)
    );
    let raw = format!("{prefix}data: [DONE]\n\n");
    let events = parse_chunks(ProtocolKind::OpenAiChat, raw.as_bytes(), &[]);
    assert!(events.iter().any(
        |e| matches!(e, CanonicalStreamEvent::Error(error) if error.code == "tool_name_missing")
    ));
}

#[test]
fn chat_and_gemini_forward_text_to_messages_before_the_stream_ends() {
    for (source, frames) in [
        (
            ProtocolKind::OpenAiChat,
            [
                r#"{"choices":[{"delta":{"reasoning_content":"thinking"}}]}"#,
                r#"{"choices":[{"delta":{"content":"first answer"}}]}"#,
            ],
        ),
        (
            ProtocolKind::GeminiNative,
            [
                r#"{"candidates":[{"content":{"parts":[{"thought":true,"text":"thinking"}]}}]}"#,
                r#"{"candidates":[{"content":{"parts":[{"text":"first answer"}]}}]}"#,
            ],
        ),
    ] {
        let mut parser = StreamParser::new(source, "m");
        let mut renderer = StreamRenderer::new(ProtocolKind::AnthropicMessages, "m");
        let mut output = Vec::new();
        for frame in frames {
            for event in parser
                .push(format!("data: {frame}\n\n").as_bytes())
                .unwrap()
            {
                output.extend(renderer.push(&event).unwrap());
            }
        }
        let wire = String::from_utf8(output).unwrap();
        assert!(
            wire.contains("content_block_stop") && wire.contains("first answer"),
            "{source}"
        );
    }
}

#[test]
fn responses_item_done_recovers_summary_and_ciphertext_once() {
    let raw = concat!(
        "data: {\"type\":\"response.reasoning_text.delta\",\"output_index\":0,\"delta\":\"reason\"}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"summary\":[{\"text\":\"summary\"}],\"encrypted_content\":\"opaque\"}}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"reasoning\",\"summary\":[{\"text\":\"summary\"}],\"encrypted_content\":\"opaque\"}]}}\n\n",
    );
    let events = parse_chunks(
        ProtocolKind::OpenAiResponses,
        raw.as_bytes(),
        &every_boundary(raw.len()),
    );
    assert_eq!(events.iter().filter(|e| matches!(e, CanonicalStreamEvent::ReasoningSummaryDelta { text, .. } if text == "summary")).count(), 1);
    assert_eq!(events.iter().filter(|e| matches!(e, CanonicalStreamEvent::ArtifactDelta { data, .. } if data == "opaque")).count(), 1);
    assert_eq!(final_response(&events).blocks.len(), 1);
}

#[test]
fn hosted_anthropic_arguments_never_become_downstream_tool_calls() {
    let raw = concat!(
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"server_tool_use\",\"name\":\"web_search\",\"id\":\"srv1\",\"input\":{}}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"query\\\":\\\"demo\\\"}\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"name\":\"local\",\"id\":\"c1\",\"input\":{\"ok\":true}}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n"
    );
    let events = parse_chunks(ProtocolKind::AnthropicMessages, raw.as_bytes(), &[]);
    let response = final_response(&events);
    assert_eq!(response.blocks.len(), 1);
    assert!(
        matches!(&response.blocks[0], ContentBlock::ToolCall(call) if call.name == "local" && call.arguments.as_ref().unwrap()["ok"] == true)
    );
}

#[test]
fn anthropic_split_usage_counts_both_sides_without_closing_a_usage_only_delta() {
    let raw = concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":8,\"output_tokens\":0}}}\n\n",
        "data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":1},\"delta\":{}}\n\n",
        "data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":3},\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    let response = final_response(&parse_chunks(
        ProtocolKind::AnthropicMessages,
        raw.as_bytes(),
        &every_boundary(raw.len()),
    ));
    assert_eq!(response.usage.input_tokens.value, Some(8));
    assert_eq!(response.usage.output_tokens.value, Some(3));
    assert_eq!(response.usage.total_tokens.value, Some(11));
}

#[test]
fn gemini_tools_in_separate_chunks_have_distinct_identity_and_arguments() {
    for include_ids in [false, true] {
        let mut raw = String::new();
        for (name, id) in [("read_a", "call_a"), ("read_b", "call_b")] {
            let mut call = serde_json::json!({"name":name,"args":{"path":name}});
            if include_ids {
                call["id"] = serde_json::json!(id);
            }
            raw.push_str(&format!("data: {}\n\n", serde_json::json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":call}]}}]})));
        }
        raw.push_str("data: {\"candidates\":[],\"usageMetadata\":{\"promptTokenCount\":13,\"candidatesTokenCount\":5,\"totalTokenCount\":18}}\n\n");
        raw.push_str("data: {\"candidates\":[{\"finishReason\":\"STOP\"}]}\n\n");
        let source_events = parse_chunks(
            ProtocolKind::GeminiNative,
            raw.as_bytes(),
            &every_boundary(raw.len()),
        );
        if !include_ids {
            let later = final_response(&parse_chunks(
                ProtocolKind::GeminiNative,
                raw.as_bytes(),
                &[],
            ));
            let first = final_response(&source_events);
            let ContentBlock::ToolCall(a) = &first.blocks[0] else {
                panic!("tool call");
            };
            let ContentBlock::ToolCall(b) = &later.blocks[0] else {
                panic!("tool call");
            };
            assert_ne!(a.id, b.id);
        }
        for target in PROTOCOLS {
            let mut renderer = StreamRenderer::new(target, "target-model");
            let mut wire = Vec::new();
            for event in &source_events {
                wire.extend(renderer.push(event).unwrap());
            }
            wire.extend(renderer.finish().unwrap());
            let response = final_response(&parse_chunks(
                target,
                &wire,
                &randomized_boundaries(wire.len()),
            ));
            let calls = response
                .blocks
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolCall(call) => Some(call),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(calls.len(), 2, "{target}");
            assert_ne!(calls[0].id, calls[1].id, "{target}");
            for (call, (name, id)) in calls
                .iter()
                .zip([("read_a", "call_a"), ("read_b", "call_b")])
            {
                assert_eq!(call.name, name, "{target}");
                assert_eq!(call.arguments.as_ref().unwrap()["path"], name, "{target}");
                if include_ids {
                    assert_eq!(call.id, id);
                }
            }
            assert_eq!(response.usage.input_tokens.value, Some(13), "{target}");
            assert_eq!(response.usage.output_tokens.value, Some(5), "{target}");
        }
    }
}

#[test]
fn gemini_long_decode_stream_does_not_discard_the_continuation_as_a_success() {
    let raw = "data: {\"candidates\":[{\"finishReason\":\"CONTINUATION\",\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Partial\"}]}}],\"continuationToken\":\"opaque-test-token\",\"usageMetadata\":{\"promptTokenCount\":2,\"candidatesTokenCount\":3,\"totalTokenCount\":5}}\n\n";
    let events = parse_chunks(
        ProtocolKind::GeminiNative,
        raw.as_bytes(),
        &every_boundary(raw.len()),
    );
    assert!(events.iter().any(|event| matches!(event, CanonicalStreamEvent::Error(error) if error.code == "unsupported_gemini_continuation")));
    let response = final_response(&events);
    assert_eq!(response.status, ResponseStatus::Failed);
    assert_eq!(response.usage.output_tokens.value, Some(3));
}

#[test]
fn anthropic_reasoning_signature_stays_ordered_and_uses_validated_cross_protocol_carrier() {
    let raw = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg-thinking\",\"model\":\"claude\"}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Check first.\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig-1\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    );
    let source = parse_chunks(ProtocolKind::AnthropicMessages, raw.as_bytes(), &[]);
    for target in PROTOCOLS {
        let mut renderer = StreamRenderer::new(target, "target-model");
        let mut wire = Vec::new();
        for event in &source {
            wire.extend_from_slice(&renderer.push(event).unwrap());
        }
        wire.extend_from_slice(&renderer.finish().unwrap());
        let wire_text = String::from_utf8_lossy(&wire);
        let response = final_response(&parse_chunks(target, &wire, &[]));
        let reasoning = response
            .blocks
            .iter()
            .find_map(|block| match block {
                ContentBlock::Reasoning(reasoning) => Some(reasoning),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{target} reasoning"));
        assert_eq!(
            reasoning.display_text().as_deref(),
            Some("Check first."),
            "{target}"
        );
        if target == ProtocolKind::OpenAiResponses {
            assert!(
                reasoning.text.is_none(),
                "cross-protocol Responses should not duplicate summary into raw content"
            );
            assert_eq!(reasoning.summary.len(), 1);
            assert_eq!(reasoning.summary[0].text, "Check first.");
            assert!(wire_text.contains("event: response.reasoning_summary_part.added"));
            assert!(wire_text.contains("event: response.reasoning_summary_text.delta"));
            assert!(wire_text.contains("event: response.reasoning_summary_text.done"));
            assert!(wire_text.contains("event: response.reasoning_summary_part.done"));
        } else {
            assert_eq!(reasoning.text.as_deref(), Some("Check first."), "{target}");
        }
        if target == ProtocolKind::AnthropicMessages {
            assert!(reasoning.artifacts.iter().any(|artifact| {
                artifact.kind == ArtifactKind::AnthropicThinkingSignature
                    && artifact.payload == "sig-1"
            }));
        } else {
            assert!(wire_text.contains("const-api-continuation-v1:"), "{target}");
            assert!(!wire_text.contains("sig-1"), "{target}");
        }
    }
}

#[test]
fn gemini_empty_text_delta_does_not_create_an_anthropic_history_block() {
    let raw = concat!(
        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"\"}]}}]}\n\n",
        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"id\":\"call-1\",\"name\":\"read_file\",\"args\":{\"path\":\"README.md\"}}}]}}]}\n\n",
        "data: {\"candidates\":[{\"finishReason\":\"STOP\"}]}\n\n"
    );
    let events = parse_chunks(
        ProtocolKind::GeminiNative,
        raw.as_bytes(),
        &every_boundary(raw.len()),
    );
    let mut renderer = StreamRenderer::new(ProtocolKind::AnthropicMessages, "claude-opus-4-6");
    let mut wire = Vec::new();
    for event in &events {
        wire.extend_from_slice(&renderer.push(event).unwrap());
    }
    wire.extend_from_slice(&renderer.finish().unwrap());
    let blocks = decode_sse_frames(&wire)
        .unwrap()
        .into_iter()
        .filter(|(event, _)| event.as_deref() == Some("content_block_start"))
        .map(|(_, data)| {
            serde_json::from_str::<serde_json::Value>(&data).unwrap()["content_block"].clone()
        })
        .collect::<Vec<_>>();
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert_eq!(blocks[0]["type"], "tool_use");
    assert_eq!(blocks[0]["id"], "call-1");
    assert!(events.iter().any(|event| matches!(event,
        CanonicalStreamEvent::ResponseDone(done) if done.reason == FinishReason::ToolCalls
    )));
}

#[test]
fn gemini_empty_text_handling_preserves_signatures_and_whitespace() {
    for part in [
        serde_json::json!({"text": " "}),
        serde_json::json!({"text": "", "thoughtSignature": "text-signature"}),
        serde_json::json!({"text": "", "thought": true, "thoughtSignature": "thinking-signature"}),
    ] {
        let raw = format!(
            "data: {}\n\ndata: {{\"candidates\":[{{\"finishReason\":\"STOP\"}}]}}\n\n",
            serde_json::json!({"candidates": [{"content": {"parts": [part.clone()]}}]})
        );
        let events = parse_chunks(ProtocolKind::GeminiNative, raw.as_bytes(), &[]);
        if let Some(signature) = part
            .get("thoughtSignature")
            .and_then(serde_json::Value::as_str)
        {
            assert!(events.iter().any(|event| matches!(event,
                CanonicalStreamEvent::ArtifactDelta { kind: ArtifactKind::GeminiThoughtSignature, data, .. }
                    if data == signature
            )), "{part}");
        } else {
            assert!(events.iter().any(|event| matches!(event,
                CanonicalStreamEvent::TextDelta { text, .. } if text == " "
            )));
        }
    }
}

#[test]
fn streamed_gemini_tool_signature_survives_responses_client_continuation() {
    let raw = concat!(
        "data: {\"modelVersion\":\"gemini-3.6-flash\",\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"thoughtSignature\":\"real-gemini-signature\",\"functionCall\":{\"id\":\"call-stream\",\"name\":\"glob\",\"args\":{\"pattern\":\"**/*.rs\"}}}]}}]}\n\n",
        "data: {\"modelVersion\":\"gemini-3.6-flash\",\"candidates\":[{\"finishReason\":\"STOP\"}]}\n\n"
    );
    let source_events = parse_chunks(ProtocolKind::GeminiNative, raw.as_bytes(), &[]);
    let mut renderer = StreamRenderer::new(ProtocolKind::OpenAiResponses, "client-model");
    let mut wire = Vec::new();
    for event in &source_events {
        wire.extend_from_slice(&renderer.push(event).unwrap());
    }
    wire.extend_from_slice(&renderer.finish().unwrap());

    let mut input = decode_sse_frames(&wire)
        .unwrap()
        .into_iter()
        .filter(|(event, _)| event.as_deref() == Some("response.output_item.done"))
        .map(|(_, data)| serde_json::from_str::<serde_json::Value>(&data).unwrap()["item"].clone())
        .collect::<Vec<_>>();
    assert_eq!(
        input.len(),
        2,
        "carrier item must precede the function call"
    );
    assert_eq!(input[0]["type"], "reasoning");
    assert_eq!(input[1]["type"], "function_call");
    assert!(
        input[0]["encrypted_content"]
            .as_str()
            .is_some_and(|value| value.starts_with("const-api-continuation-v1:"))
    );
    input.insert(0, json!({"role":"user","content":"Run glob."}));
    input.push(json!({
        "type":"function_call_output","call_id":"call-stream","output":"src/main.rs"
    }));

    let client_context = AdapterContext {
        dialect: ProviderDialect::Compatible {
            provider: "openai".to_string(),
        },
        issuer: IssuerIdentity {
            provider: "openai".to_string(),
            endpoint_fingerprint: "client-endpoint".to_string(),
            account_fingerprint: Some("client-account".to_string()),
            model_family: Some("client-model".to_string()),
        },
    };
    let gemini_context = AdapterContext {
        dialect: ProviderDialect::Compatible {
            provider: "google".to_string(),
        },
        issuer: IssuerIdentity {
            provider: "google".to_string(),
            endpoint_fingerprint: "google-endpoint".to_string(),
            account_fingerprint: None,
            model_family: Some("gemini-3.6-flash".to_string()),
        },
    };
    let converted = convert_non_stream(
        ProtocolKind::OpenAiResponses,
        ProtocolKind::GeminiNative,
        &json!({"model":"client-model","input":input}),
        &client_context,
        &gemini_context,
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .unwrap();
    let function_part = converted.body["contents"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|content| content["parts"].as_array().into_iter().flatten())
        .find(|part| part.get("functionCall").is_some())
        .unwrap();
    assert_eq!(function_part["thoughtSignature"], "real-gemini-signature");
    let function_response = converted.body["contents"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|content| content["parts"].as_array().into_iter().flatten())
        .find_map(|part| part.get("functionResponse"))
        .unwrap();
    assert_eq!(function_response["name"], "glob");
    assert!(
        !serde_json::to_string(&converted.body)
            .unwrap()
            .contains("const-api-continuation-v1:")
    );
}

#[test]
fn signed_gemini_text_finishes_as_visible_text_in_messages_streams() {
    let mut converter = stream_converter(
        ProtocolKind::GeminiNative,
        ProtocolKind::AnthropicMessages,
        "model",
    );
    let answer = br#"data: {"candidates":[{"content":{"parts":[{"text":"visible answer"}]}}]}

"#;
    let mut wire = converter.push(answer).to_vec();
    assert!(
        std::str::from_utf8(&wire)
            .unwrap()
            .contains("visible answer")
    );
    let signed_end = br#"data: {"candidates":[{"content":{"parts":[{"text":"","thoughtSignature":"text-signature"}]},"finishReason":"STOP"}]}

"#;
    wire.extend(converter.push(signed_end));
    wire.extend(converter.finish());
    let events = decode_sse_frames(&wire).unwrap();
    let blocks: Vec<_> = events
        .iter()
        .filter(|(event, _)| event.as_deref() == Some("content_block_start"))
        .map(|(_, data)| {
            serde_json::from_str::<serde_json::Value>(data).unwrap()["content_block"]["type"]
                .clone()
        })
        .collect();
    assert_eq!(blocks, [serde_json::json!("text")]);
    assert_eq!(events.last().unwrap().0.as_deref(), Some("message_stop"));
    assert!(
        converter
            .take_notices()
            .iter()
            .any(|notice| notice.code == "stream_artifact_approximated")
    );
}

#[test]
fn streamed_gemini_text_signature_survives_responses_client_continuation() {
    let raw = concat!(
        "data: {\"modelVersion\":\"gemini-3.6-flash\",\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"answer\",\"thoughtSignature\":\"real-text-signature\"}]}}]}\n\n",
        "data: {\"modelVersion\":\"gemini-3.6-flash\",\"candidates\":[{\"finishReason\":\"STOP\"}]}\n\n"
    );
    let source_events = parse_chunks(ProtocolKind::GeminiNative, raw.as_bytes(), &[]);
    assert!(source_events.iter().any(|event| matches!(
        event,
        CanonicalStreamEvent::ArtifactDelta {
            kind: ArtifactKind::GeminiThoughtSignature,
            data,
            ..
        } if data == "real-text-signature"
    )));

    let mut renderer = StreamRenderer::new(ProtocolKind::OpenAiResponses, "client-model");
    let mut wire = Vec::new();
    for event in &source_events {
        wire.extend_from_slice(&renderer.push(event).unwrap());
    }
    wire.extend_from_slice(&renderer.finish().unwrap());
    let mut input = decode_sse_frames(&wire)
        .unwrap()
        .into_iter()
        .filter(|(event, _)| event.as_deref() == Some("response.output_item.done"))
        .map(|(_, data)| serde_json::from_str::<serde_json::Value>(&data).unwrap()["item"].clone())
        .collect::<Vec<_>>();
    assert_eq!(
        input.len(),
        2,
        "text item and its carrier must both survive"
    );
    assert_eq!(input[0]["type"], "message");
    assert_eq!(input[1]["type"], "reasoning");
    input.push(json!({"role":"user","content":"continue"}));

    let client_context = AdapterContext {
        dialect: ProviderDialect::Compatible {
            provider: "openai".to_string(),
        },
        issuer: IssuerIdentity {
            provider: "openai".to_string(),
            endpoint_fingerprint: "client-endpoint".to_string(),
            account_fingerprint: Some("client-account".to_string()),
            model_family: Some("client-model".to_string()),
        },
    };
    let gemini_context = AdapterContext {
        dialect: ProviderDialect::Compatible {
            provider: "google".to_string(),
        },
        issuer: IssuerIdentity {
            provider: "google".to_string(),
            endpoint_fingerprint: "google-endpoint".to_string(),
            account_fingerprint: None,
            model_family: Some("gemini-3.6-flash".to_string()),
        },
    };
    let converted = convert_non_stream(
        ProtocolKind::OpenAiResponses,
        ProtocolKind::GeminiNative,
        &json!({"model":"client-model","input":input}),
        &client_context,
        &gemini_context,
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .unwrap();
    let text_part = converted.body["contents"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|content| content["parts"].as_array().into_iter().flatten())
        .find(|part| part["text"] == "answer")
        .unwrap();
    assert_eq!(text_part["thoughtSignature"], "real-text-signature");

    let mut accumulator = CanonicalAccumulator::new();
    for event in &source_events {
        accumulator.push(event).unwrap();
    }
    let buffered = accumulator.finish().unwrap();
    assert!(matches!(buffered.blocks[0], ContentBlock::Text(_)));
    let ContentBlock::ProviderArtifact(artifact) = &buffered.blocks[1] else {
        panic!("text signature must remain adjacent after SSE buffering");
    };
    assert_eq!(artifact.payload, "real-text-signature");
    assert!(matches!(
        &artifact.affinity,
        ArtifactAffinity::ProtocolModel { protocol, model }
            if *protocol == ProtocolKind::GeminiNative && model == "gemini-3.6-flash"
    ));
}

#[test]
fn recovery_errors_use_the_callers_protocol_in_json_and_sse() {
    use ProtocolKind::*;
    let ctx = AdapterContext::legacy_bridge("model");
    for source in PROTOCOLS {
        let native = match source {
            AnthropicMessages => {
                json!({"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 1001 tokens > 1000 maximum"}})
            }
            GeminiNative => {
                json!({"error":{"code":400,"status":"INVALID_ARGUMENT","message":"The input token count (1001) exceeds the maximum number of tokens allowed (1000)."}})
            }
            _ => {
                json!({"error":{"type":"invalid_request_error","code":"context_length_exceeded","message":"Your input exceeds the context window of this model."}})
            }
        };
        for target in PROTOCOLS {
            let converted =
                crate::protocol::convert_response_non_stream(source, target, &native, &ctx, &ctx)
                    .unwrap();
            if source == target {
                assert_eq!(converted.body, native);
                continue;
            }
            let mut converter = stream_converter(source, target, "model");
            let wire = format!("data: {native}\n\n");
            let mut out = converter.push(wire.as_bytes()).to_vec();
            out.extend_from_slice(&converter.finish());
            let frames = parse_sse_json_events(&out);
            let terminal = frames.last().unwrap();
            for body in [&converted.body, terminal] {
                let error = &body["error"];
                match target {
                    OpenAiChat | OpenAiResponses => assert_eq!(
                        error["code"], "context_length_exceeded",
                        "{source} -> {target}"
                    ),
                    AnthropicMessages => {
                        assert_eq!(error["type"], "invalid_request_error");
                        assert!(
                            error["message"]
                                .as_str()
                                .unwrap()
                                .starts_with("prompt is too long: ")
                        );
                    }
                    GeminiNative => {
                        assert_eq!(error["code"], 400);
                        assert_eq!(error["status"], "INVALID_ARGUMENT");
                        assert!(error.get("details").is_none());
                    }
                }
            }
        }
    }
}

#[test]
fn recovery_errors_keep_rate_overload_and_invalid_output_distinct() {
    use ProtocolKind::*;
    let ctx = AdapterContext::legacy_bridge("model");
    let stream = |source, target, body: &serde_json::Value| {
        let mut converter = stream_converter(source, target, "model");
        let wire = format!("data: {body}\n\n");
        let mut out = converter.push(wire.as_bytes()).to_vec();
        out.extend_from_slice(&converter.finish());
        parse_sse_json_events(&out).pop().unwrap()
    };
    for (kind, code, status, google) in [
        (
            "rate_limit_error",
            "rate_limit_exceeded",
            429,
            "RESOURCE_EXHAUSTED",
        ),
        (
            "overloaded_error",
            "server_is_overloaded",
            503,
            "UNAVAILABLE",
        ),
        (
            "request_too_large",
            "request_too_large",
            413,
            "INVALID_ARGUMENT",
        ),
    ] {
        let native = json!({"type":"error","error":{"type":kind,"message":"fixture"}});
        let body = crate::protocol::convert_response_non_stream(
            AnthropicMessages,
            OpenAiResponses,
            &native,
            &ctx,
            &ctx,
        )
        .unwrap()
        .body;
        assert_eq!(body["error"]["code"], code);
        let last = stream(AnthropicMessages, OpenAiResponses, &native);
        if status == 429 {
            assert_eq!(last["type"], "response.failed");
            assert_eq!(last["response"]["status"], "failed");
            assert_eq!(last["response"]["error"]["code"], code);
        } else {
            assert_eq!(last["error"]["code"], code);
        }
        let gemini = stream(AnthropicMessages, GeminiNative, &native);
        assert_eq!(gemini["error"]["code"], status);
        assert_eq!(gemini["error"]["status"], google);
    }
    for (reason, expected) in [
        ("RATE_LIMIT_EXCEEDED", Some("rate_limit_exceeded")),
        ("MODEL_CAPACITY_EXHAUSTED", Some("server_is_overloaded")),
        ("QUOTA_EXHAUSTED", None),
        ("INSUFFICIENT_G1_CREDITS_BALANCE", None),
        ("UNKNOWN_REASON", None),
    ] {
        let native = json!({"error":{"code":429, "status":"RESOURCE_EXHAUSTED", "message":"quota",
            "details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo", "reason":reason}]}});
        let converted = crate::protocol::convert_response_non_stream(
            GeminiNative,
            OpenAiResponses,
            &native,
            &ctx,
            &ctx,
        )
        .unwrap();
        let chat = crate::protocol::convert_response_non_stream(
            GeminiNative,
            OpenAiChat,
            &native,
            &ctx,
            &ctx,
        )
        .unwrap();
        for body in [&converted.body, &chat.body] {
            assert_eq!(body["error"]["retryable"], expected.is_some(), "{reason}");
            if expected.is_none() {
                assert_eq!(body["error"]["code"], "RESOURCE_EXHAUSTED");
                assert_eq!(
                    body["error"]["details"]["details"],
                    native["error"]["details"]
                );
            }
        }
        let last = stream(GeminiNative, OpenAiResponses, &native);
        let terminal = last.get("response").unwrap_or(&last);
        for body in [&converted.body, terminal] {
            let actual = body["error"]["code"].as_str();
            if let Some(expected) = expected {
                assert_eq!(actual, Some(expected), "{reason}");
            } else {
                assert!(
                    !matches!(actual, Some("rate_limit_exceeded" | "server_is_overloaded")),
                    "{reason}"
                );
            }
        }
    }
    for (code, message) in [
        (
            "output_limit_exceeded",
            "the requested output exceeds the available output token limit",
        ),
        ("invalid_request_error", "max_tokens is too large"),
        ("rate_limit_exceeded", "too many tokens per minute"),
        ("request_too_large", "attachment too large"),
        ("invalid_encrypted_content", "ciphertext rejected"),
    ] {
        let native =
            json!({"error":{"type":"invalid_request_error","code":code,"message":message}});
        let body = crate::protocol::convert_response_non_stream(
            OpenAiChat,
            AnthropicMessages,
            &native,
            &ctx,
            &ctx,
        )
        .unwrap()
        .body;
        assert_eq!(body["error"]["message"], message);
        assert_eq!(
            stream(OpenAiChat, AnthropicMessages, &native)["error"]["message"],
            message
        );
    }
}

#[test]
fn provider_stream_error_never_turns_into_a_synthetic_success() {
    let raw = concat!(
        "event: error\n",
        "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"busy\"}}\n\n"
    );
    let source = parse_chunks(ProtocolKind::AnthropicMessages, raw.as_bytes(), &[]);
    assert!(
        source
            .iter()
            .any(|event| matches!(event, CanonicalStreamEvent::Error(_)))
    );
    assert!(!source.iter().any(|event| matches!(
        event,
        CanonicalStreamEvent::ResponseDone(done) if done.reason == FinishReason::Stop
    )));

    for target in PROTOCOLS {
        let mut renderer = StreamRenderer::new(target, "target-model");
        let mut wire = Vec::new();
        for event in &source {
            wire.extend_from_slice(&renderer.push(event).unwrap());
        }
        wire.extend_from_slice(&renderer.finish().unwrap());
        let target_events = parse_chunks(target, &wire, &[]);
        assert!(
            target_events
                .iter()
                .any(|event| matches!(event, CanonicalStreamEvent::Error(_))),
            "{target}"
        );
        assert!(
            !target_events.iter().any(|event| matches!(
                event,
                CanonicalStreamEvent::ResponseDone(done) if done.reason == FinishReason::Stop
            )),
            "{target}"
        );
    }
}

#[test]
fn responses_failed_preserves_nested_provider_errors_and_metadata() {
    let error = serde_json::json!({
        "code": "rate_limit_exceeded",
        "message": "Temporary limit. Please try again in 1s.",
        "retry_after_seconds": 1,
        "future_details": {"resumable": true}
    });
    for event in [
        serde_json::json!({"type": "response.failed", "response": {"error": error}}),
        serde_json::json!({"type": "response.failed", "response": {"status_details": {"error": error}}}),
        serde_json::json!({"type": "error", "error": error}),
    ] {
        let wire = format!("data: {event}\n\n");
        let source = parse_chunks(
            ProtocolKind::OpenAiResponses,
            wire.as_bytes(),
            &every_boundary(wire.len()),
        );
        let response = final_response(&source);
        let actual = response.error.as_ref().expect("terminal error");
        assert_eq!(actual.code, "rate_limit_exceeded");
        assert_eq!(actual.provider_code.as_deref(), Some("rate_limit_exceeded"));
        assert_eq!(actual.message, error["message"]);
        assert_eq!(actual.details.as_ref(), Some(&error));
        // Parsing a stream error does not authorize replaying a started request.
        assert!(!actual.retryable);
        assert!(!source.iter().any(|event| matches!(
            event,
            CanonicalStreamEvent::ResponseDone(done) if done.reason == FinishReason::Stop
        )));
    }
}

#[test]
fn partial_sse_event_and_canonical_accumulator_are_bounded() {
    let mut parser = StreamParser::new(ProtocolKind::OpenAiChat, "model");
    let oversized = vec![b'x'; MAX_STREAM_BYTES + 1];
    assert_eq!(
        parser.push(&oversized).unwrap_err().code(),
        "stream_event_too_large"
    );

    let mut accumulator = CanonicalAccumulator::new();
    let event = CanonicalStreamEvent::TextDelta {
        index: 0,
        text: "x".repeat(MAX_STREAM_BYTES + 1),
    };
    assert_eq!(
        accumulator.push(&event).unwrap_err().code(),
        "stream_buffer_exceeded"
    );
}

#[test]
fn unrecognized_semantic_stream_payloads_are_reportable_without_stopping_output() {
    let mut parser = StreamParser::new(ProtocolKind::OpenAiChat, "model");
    let raw = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"hello\",\"future_semantic\":{\"x\":1}}}]}\n\n",
        "data: [DONE]\n\n"
    );
    let mut events = parser.push(raw.as_bytes()).unwrap();
    events.extend(parser.finish().unwrap());
    let notices = parser.take_notices();

    assert!(events.iter().any(
        |event| matches!(event, CanonicalStreamEvent::TextDelta { text, .. } if text == "hello")
    ));
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].code, "stream_payload_approximated");
    assert!(notices[0].summary.contains("future_semantic"));
}

#[test]
fn complete_response_to_sse_omits_only_unrepresentable_blocks_and_reports_them() {
    let response = CanonicalResponseV2 {
        id: Some("response-1".to_string()),
        model: Some("model".to_string()),
        blocks: vec![
            ContentBlock::Text(TextBlock::new("still available")),
            ContentBlock::Image(MediaBlock {
                source: MediaSource::RemoteUrl {
                    url: "https://example.invalid/image.png".to_string(),
                },
                detail: None,
                metadata: BlockMetadata::default(),
            }),
        ],
        status: ResponseStatus::Completed,
        finish: FinishDetail::stop(),
        usage: Usage::default(),
        error: None,
        extensions: Vec::new(),
    };

    let (events, notices) =
        events_from_response_with_notices(&response).expect("best-effort SSE adaptation");

    assert!(events.iter().any(
        |event| matches!(event, CanonicalStreamEvent::TextDelta { text, .. } if text == "still available")
    ));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, CanonicalStreamEvent::ResponseDone(_)))
    );
    assert!(notices.iter().any(|notice| {
        notice.code == "response_block_omitted_in_stream_adaptation" && notice.path == "$.blocks[1]"
    }));
}

#[test]
fn target_stream_limitations_are_reported_without_suppressing_events() {
    let events = vec![CanonicalStreamEvent::ReasoningSummaryDelta {
        index: 0,
        part: 0,
        text: "summary".to_string(),
    }];

    let notices = stream_rendering_notices(&events, ProtocolKind::OpenAiChat, None);

    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].code, "stream_reasoning_summary_approximated");
    assert_eq!(notices[0].path, "$.stream.blocks[0].summary[0]");
}

#[test]
fn complete_json_error_requested_as_sse_remains_a_terminal_error() {
    let response = CanonicalResponseV2 {
        id: Some("response-error".to_string()),
        model: Some("model".to_string()),
        blocks: Vec::new(),
        status: ResponseStatus::Failed,
        finish: FinishDetail {
            reason: FinishReason::Error,
            original_reason: Some("service_unavailable".to_string()),
            incomplete_details: None,
        },
        usage: Usage::default(),
        error: Some(CanonicalError {
            code: "service_unavailable".to_string(),
            message: "temporarily unavailable".to_string(),
            retryable: true,
            provider_code: Some("upstream_503".to_string()),
            details: None,
        }),
        extensions: Vec::new(),
    };

    let (events, _) = events_from_response_with_notices(&response).expect("error event adaptation");

    assert!(events.iter().any(|event| matches!(
        event,
        CanonicalStreamEvent::Error(error) if error.code == "service_unavailable"
    )));
    assert!(!events.iter().any(|event| matches!(
        event,
        CanonicalStreamEvent::ResponseDone(done) if done.reason == FinishReason::Stop
    )));
}

#[test]
fn supplier_utf8_bridge_keeps_split_code_points_without_lossy_replacement() {
    let input = "data: 世界\n\n".as_bytes();
    for boundary in 0..=input.len() {
        let mut decoder = Utf8ChunkDecoder::new();
        let mut output = decoder.push(&input[..boundary]).unwrap();
        output.push_str(&decoder.push(&input[boundary..]).unwrap());
        output.push_str(&decoder.finish().unwrap());
        assert_eq!(output, "data: 世界\n\n", "boundary {boundary}");
        assert!(!output.contains('\u{fffd}'));
    }
}

#[test]
fn responses_terminal_event_and_json_agree_on_truncation_and_refusal() {
    let context = AdapterContext::legacy_bridge("model");
    for (source, stop, reason) in [
        (ProtocolKind::OpenAiChat, "stop", None),
        (
            ProtocolKind::OpenAiChat,
            "length",
            Some("max_output_tokens"),
        ),
        (
            ProtocolKind::OpenAiChat,
            "content_filter",
            Some("content_filter"),
        ),
        (
            ProtocolKind::AnthropicMessages,
            "max_tokens",
            Some("max_output_tokens"),
        ),
        (
            ProtocolKind::AnthropicMessages,
            "model_context_window_exceeded",
            Some("max_output_tokens"),
        ),
        (ProtocolKind::AnthropicMessages, "refusal", None),
        (ProtocolKind::AnthropicMessages, "stop_sequence", None),
        (
            ProtocolKind::GeminiNative,
            "MAX_TOKENS",
            Some("max_output_tokens"),
        ),
        (ProtocolKind::GeminiNative, "SAFETY", Some("content_filter")),
    ] {
        let (body, raw) = match source {
            ProtocolKind::OpenAiChat => (
                json!({"id":"chat-1","model":"model","choices":[{
                    "message":{"role":"assistant","content":"partial"},"finish_reason":stop
                }]}),
                format!("data: {}\n\ndata: [DONE]\n\n", json!({"id":"chat-1","choices":[{
                    "delta":{"content":"partial"},"finish_reason":stop
                }]})),
            ),
            ProtocolKind::AnthropicMessages => (
                json!({"id":"msg-1","model":"model","role":"assistant",
                    "content":[{"type":"text","text":"partial"}],"stop_reason":stop,
                    "stop_sequence":(stop == "stop_sequence").then_some("<end>")}),
                [
                    ("message_start", json!({"type":"message_start","message":{"id":"msg-1","model":"model"}})),
                    ("content_block_start", json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"partial"}})),
                    ("content_block_stop", json!({"type":"content_block_stop","index":0})),
                    ("message_delta", json!({"type":"message_delta","delta":{"stop_reason":stop,
                        "stop_sequence":(stop == "stop_sequence").then_some("<end>")}})),
                    ("message_stop", json!({"type":"message_stop"})),
                ].into_iter().map(|(event, data)| format!("event: {event}\ndata: {data}\n\n")).collect::<String>(),
            ),
            ProtocolKind::GeminiNative => {
                let body = json!({"modelVersion":"model","candidates":[{
                    "content":{"role":"model","parts":[{"text":"partial"}]},
                    "finishReason":stop,"finishMessage":"generation stopped"
                }]});
                let raw = format!("data: {body}\n\n");
                (body, raw)
            }
            ProtocolKind::OpenAiResponses => unreachable!(),
        };
        if stop == "model_context_window_exceeded" {
            for (target, field, expected) in [
                (
                    ProtocolKind::OpenAiChat,
                    "/choices/0/finish_reason",
                    "length",
                ),
                (
                    ProtocolKind::GeminiNative,
                    "/candidates/0/finishReason",
                    "MAX_TOKENS",
                ),
            ] {
                let converted = crate::protocol::convert_response_non_stream(
                    source, target, &body, &context, &context,
                )
                .unwrap();
                assert_eq!(
                    converted
                        .body
                        .pointer(field)
                        .and_then(serde_json::Value::as_str),
                    Some(expected)
                );
                let mut converter = stream_converter(source, target, "model");
                let mut wire = converter.push(raw.as_bytes()).to_vec();
                wire.extend(converter.finish());
                assert!(decode_sse_frames(&wire).unwrap().iter().any(|(_, data)| {
                    serde_json::from_str::<serde_json::Value>(data)
                        .ok()
                        .is_some_and(|v| {
                            v.pointer(field).and_then(serde_json::Value::as_str) == Some(expected)
                        })
                }));
            }
        }
        if source == ProtocolKind::AnthropicMessages {
            let events = parse_chunks(source, raw.as_bytes(), &[]);
            let buffered = crate::protocol::decode_response(source, &body, &context).unwrap();
            let from_stream = final_response(&events);
            assert_eq!(from_stream.finish, buffered.finish);
            let mut renderer = StreamRenderer::new(source, "model");
            let mut wire = Vec::new();
            for item in &events {
                wire.extend(renderer.push(item).unwrap());
            }
            let frames = decode_sse_frames(&wire).unwrap();
            let delta = frames
                .iter()
                .find(|(name, _)| name.as_deref() == Some("message_delta"))
                .unwrap();
            let value: serde_json::Value = serde_json::from_str(&delta.1).unwrap();
            assert_eq!(value["delta"]["stop_reason"], stop);
            assert_eq!(value["delta"]["stop_sequence"], body["stop_sequence"]);
        }
        let converted = crate::protocol::convert_response_non_stream(
            source,
            ProtocolKind::OpenAiResponses,
            &body,
            &context,
            &context,
        )
        .unwrap();
        let mut converter = stream_converter(source, ProtocolKind::OpenAiResponses, "model");
        let mut wire = Vec::new();
        for byte in raw.as_bytes() {
            wire.extend(converter.push(std::slice::from_ref(byte)));
        }
        wire.extend(converter.finish());
        assert!(converter.failure().is_none(), "{source} {stop}");
        let frames = decode_sse_frames(&wire).unwrap();
        let terminal = frames.last().unwrap();
        let event = if reason.is_some() {
            "response.incomplete"
        } else {
            "response.completed"
        };
        let status = if reason.is_some() {
            "incomplete"
        } else {
            "completed"
        };
        assert_eq!(terminal.0.as_deref(), Some(event), "{source} {stop}");
        let terminal: serde_json::Value = serde_json::from_str(&terminal.1).unwrap();
        assert_eq!(terminal["type"], event, "{source} {stop}");
        for response in [&converted.body, &terminal["response"]] {
            assert_eq!(response["status"], status, "{source} {stop}");
            assert_eq!(
                response["incomplete_details"]["reason"].as_str(),
                reason,
                "{source} {stop}"
            );
        }
    }
}

#[test]
fn responses_refusal_and_incomplete_reasons_survive_json_and_sse() {
    let protocol = ProtocolKind::OpenAiResponses;
    let context = AdapterContext::legacy_bridge("model");
    for (detail, reason, status) in [
        (
            Some("max_output_tokens"),
            FinishReason::Length,
            ResponseStatus::Incomplete,
        ),
        (
            Some("content_filter"),
            FinishReason::ContentFilter,
            ResponseStatus::Refused,
        ),
        (
            Some("interrupted"),
            FinishReason::Cancelled,
            ResponseStatus::Cancelled,
        ),
        (
            Some("steered"),
            FinishReason::Cancelled,
            ResponseStatus::Cancelled,
        ),
        (
            Some("max_messages"),
            FinishReason::Length,
            ResponseStatus::Incomplete,
        ),
        (None, FinishReason::Refusal, ResponseStatus::Refused),
    ] {
        let wire_status = if detail.is_some() {
            "incomplete"
        } else {
            "completed"
        };
        let event = format!("response.{wire_status}");
        let body = json!({"id":"resp-1","model":"model","status":wire_status,
            "incomplete_details":detail.map(|reason| json!({"reason":reason})),
            "output":if detail.is_some() { json!([]) } else {
                json!([{"id":"msg-1","type":"message","role":"assistant","content":[{
                    "type":"refusal","refusal":"Request refused"
                }]}])
            }
        });
        let decoded = crate::protocol::decode_response(protocol, &body, &context).unwrap();
        assert_eq!(decoded.finish.reason, reason, "{detail:?}");
        assert_eq!(decoded.status, status, "{detail:?}");
        let encoded = crate::protocol::encode_response(
            protocol,
            &decoded,
            &crate::protocol::conversion::ConversionPlan::native_passthrough(protocol),
            &context,
        )
        .unwrap();
        assert_eq!(encoded["status"], wire_status, "{detail:?}");
        assert_eq!(encoded["incomplete_details"]["reason"].as_str(), detail);
        let raw = format!(
            "event: {event}\ndata: {}\n\n",
            json!({"type":event,"response":body})
        );
        let events = parse_chunks(protocol, raw.as_bytes(), &every_boundary(raw.len()));
        let response = final_response(&events);
        assert_eq!(response.finish.reason, reason, "{detail:?}");
        assert_eq!(response.status, status, "{detail:?}");
        let mut renderer = StreamRenderer::new(protocol, "model");
        let mut wire = Vec::new();
        for item in &events {
            wire.extend(renderer.push(item).unwrap());
        }
        wire.extend(renderer.finish().unwrap());
        let frames = decode_sse_frames(&wire).unwrap();
        let terminal = frames.last().unwrap();
        assert_eq!(terminal.0.as_deref(), Some(event.as_str()));
        let terminal: serde_json::Value = serde_json::from_str(&terminal.1).unwrap();
        assert_eq!(terminal["response"]["status"], wire_status);
        assert_eq!(
            terminal["response"]["incomplete_details"]["reason"].as_str(),
            detail
        );
    }
}

#[test]
fn chat_refusal_content_and_finish_reason_agree_in_both_directions() {
    let chat = ProtocolKind::OpenAiChat;
    let responses = ProtocolKind::OpenAiResponses;
    let context = AdapterContext::legacy_bridge("model");
    for (stop, expected) in [
        ("stop", FinishReason::Refusal),
        ("length", FinishReason::Length),
        ("content_filter", FinishReason::ContentFilter),
    ] {
        let message = json!({"role":"assistant","refusal":"Declined."});
        let body = json!({"model":"model","choices":[{"message":message,"finish_reason":stop}]});
        let raw = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"delta":message,"finish_reason":stop}]})
        );
        let events = parse_chunks(chat, raw.as_bytes(), &every_boundary(raw.len()));
        assert_eq!(final_response(&events).finish.reason, expected);
        assert_eq!(
            crate::protocol::decode_response(chat, &body, &context)
                .unwrap()
                .finish
                .reason,
            expected
        );

        let to_responses = crate::protocol::convert_response_non_stream(
            chat, responses, &body, &context, &context,
        )
        .unwrap();
        let back = crate::protocol::convert_response_non_stream(
            responses,
            chat,
            &to_responses.body,
            &context,
            &context,
        )
        .unwrap();
        assert_eq!(back.body["choices"][0]["message"]["refusal"], "Declined.");
        assert_eq!(back.body["choices"][0]["finish_reason"], stop);
        let event = format!("response.{}", to_responses.body["status"].as_str().unwrap());
        let raw = format!(
            "event: {event}\ndata: {}\n\n",
            json!({"type":event,"response":to_responses.body})
        );
        let mut converter = stream_converter(responses, chat, "model");
        let mut wire = converter.push(raw.as_bytes()).to_vec();
        wire.extend(converter.finish());
        let frames = decode_sse_frames(&wire).unwrap();
        let chunks: Vec<serde_json::Value> = frames
            .iter()
            .filter(|(_, data)| data != "[DONE]")
            .map(|(_, data)| serde_json::from_str(data).unwrap())
            .collect();
        assert!(
            chunks
                .iter()
                .any(|chunk| chunk["choices"][0]["delta"]["refusal"] == "Declined.")
        );
        assert_eq!(chunks.last().unwrap()["choices"][0]["finish_reason"], stop);
    }
}

#[test]
fn interrupted_responses_do_not_complete_a_partial_tool_on_foreign_protocols() {
    let source = ProtocolKind::OpenAiResponses;
    let context = AdapterContext::legacy_bridge("model");
    let partial = json!({"type":"function_call","id":"fc-1","call_id":"call-1",
        "name":"partial_lookup","arguments":"{","status":"incomplete"});
    let complete = json!({"type":"function_call","id":"fc-2","call_id":"call-2",
        "name":"valid_lookup","arguments":"{}","status":"completed"});
    let failed = json!({"status":"failed","output":[partial],
        "error":{"code":"server_is_overloaded","message":"interrupted"}});
    let converted = crate::protocol::convert_response_non_stream(
        source,
        ProtocolKind::OpenAiChat,
        &failed,
        &context,
        &context,
    )
    .unwrap()
    .body;
    assert_eq!(converted["error"]["code"], "server_is_overloaded");
    assert_eq!(converted["error"]["retryable"], false);
    let prefix = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({"type":"response.output_item.added","output_index":0,"item":partial}),
        json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{"})
    );
    for (status, reason) in [
        ("incomplete", Some("max_output_tokens")),
        ("incomplete", Some("steered")),
        ("cancelled", None),
    ] {
        let event = format!("response.{status}");
        let truncated = reason == Some("max_output_tokens");
        let body = json!({"id":"resp-partial","model":"model","status":status,
            "incomplete_details":reason.map(|r| json!({"reason":r})),
            "output": if truncated { json!([partial,complete]) } else { json!([partial]) }});
        let terminal = format!(
            "event: {event}\ndata: {}\n\n",
            json!({"type":event,"response":body})
        );
        for target in [
            ProtocolKind::OpenAiChat,
            ProtocolKind::AnthropicMessages,
            ProtocolKind::GeminiNative,
        ] {
            let buffered = crate::protocol::convert_response_non_stream(
                source, target, &body, &context, &context,
            );
            if truncated {
                let json = buffered.unwrap().body.to_string();
                assert!(
                    json.contains("valid_lookup") && !json.contains("partial_lookup"),
                    "{target}: {json}"
                );
            } else {
                assert_eq!(buffered.unwrap_err().code(), "response_interrupted");
            }
            for before in ["", &prefix] {
                let mut converter = stream_converter(source, target, "model");
                let mut wire = converter.push(before.as_bytes()).to_vec();
                wire.extend(converter.push(terminal.as_bytes()));
                wire.extend(converter.finish());
                assert!(converter.failure().is_none());
                let text = String::from_utf8(wire).unwrap();
                if before.is_empty() || target == ProtocolKind::GeminiNative {
                    assert!(!text.contains("partial_lookup"), "{target}: {text}");
                }
                if truncated {
                    assert!(text.contains("valid_lookup"), "{target}: {text}");
                } else {
                    let frames = decode_sse_frames(text.as_bytes()).unwrap();
                    let last: serde_json::Value =
                        serde_json::from_str(&frames.last().unwrap().1).unwrap();
                    assert_eq!(
                        last["error"]["message"],
                        "Upstream generation was interrupted before completion"
                    );
                    assert!(!text.contains("content_block_stop"), "{text}");
                    if target == ProtocolKind::GeminiNative {
                        assert_eq!(last["error"]["status"], "CANCELLED");
                        assert_eq!(last["error"]["code"], 499);
                    } else {
                        assert_eq!(last["error"]["type"], "response_interrupted");
                    }
                }
            }
        }
        let mut renderer = StreamRenderer::new(source, "model");
        let mut wire = Vec::new();
        for item in parse_chunks(source, terminal.as_bytes(), &[]) {
            wire.extend(renderer.push(&item).unwrap());
        }
        let frames = decode_sse_frames(&wire).unwrap();
        assert_eq!(frames.last().unwrap().0.as_deref(), Some(event.as_str()));
    }
}

#[test]
fn wrapped_custom_stream_preserves_upstream_error_before_input_completion() {
    let mut request = crate::protocol::decode_request(
        ProtocolKind::OpenAiResponses,
        &json!({"model":"model","input":[],"tools":[{"type":"custom","name":"run"}]}),
        &AdapterContext::legacy_bridge("model"),
    )
    .unwrap();
    let mapping = crate::protocol::conversion::bridge_request_tools(&mut request).unwrap();
    let crate::protocol::ir::ToolDefinition::Function(tool) = &request.tools[0] else {
        panic!("custom tool must use its function envelope upstream");
    };
    let error = "data: {\"error\":{\"type\":\"server_is_overloaded\",\"message\":\"upstream capacity failure\"}}\n\n";
    for input in ["{\"input\":\"unfinished", "{\"input\":\"finished\"}"] {
        let prefix = format!(
            "data: {}\n\n",
            json!({"choices":[{"delta":{"tool_calls":[{
                "index":0,"id":"call-1","type":"function","function":{"name":tool.name,"arguments":input}
            }]}}]})
        );
        let raw = format!("{prefix}{error}");
        for target in [ProtocolKind::OpenAiResponses, ProtocolKind::OpenAiChat] {
            for chunk_size in [1, raw.len()] {
                let mut converter = stream_converter(ProtocolKind::OpenAiChat, target, "model")
                    .with_tool_mapping(mapping.clone());
                let mut wire = Vec::new();
                for chunk in raw.as_bytes().chunks(chunk_size) {
                    wire.extend(converter.push(chunk));
                }
                wire.extend(converter.finish());
                assert!(converter.failure().is_none(), "{target} {chunk_size}");
                let frames = decode_sse_frames(&wire).unwrap();
                let last: serde_json::Value =
                    serde_json::from_str(&frames.last().unwrap().1).unwrap();
                assert_eq!(last["error"]["message"], "upstream capacity failure");
                assert_eq!(last["error"]["type"], "server_is_overloaded");
                let events = parse_chunks(target, &wire, &[]);
                assert!(
                    !events.iter().any(|event| matches!(event,
                        CanonicalStreamEvent::ToolArgumentsDelta { data, .. } if !data.is_empty()
                    )),
                    "unfinished custom input must not be emitted"
                );
                let response = final_response(&events);
                assert_eq!(response.status, ResponseStatus::Failed);
                assert_eq!(response.error.as_ref().unwrap().provider_code, None);
            }
        }
    }
}

#[test]
fn truncated_tools_are_not_announced_as_completed() {
    for custom in [false, true] {
        let call = if custom {
            json!({"index":0,"id":"call-1","type":"custom","custom":{"name":"run","input":"unfinished"}})
        } else {
            json!({"index":0,"id":"call-1","type":"function","function":{"name":"run","arguments":"{\"path\":"}})
        };
        for (stop, reason) in [
            ("length", "max_output_tokens"),
            ("content_filter", "content_filter"),
        ] {
            let raw = format!(
                "data: {}\n\ndata: [DONE]\n\n",
                json!({"choices":[{"delta":{"tool_calls":[call]},"finish_reason":stop}]})
            );
            for chunks in [1, raw.len()] {
                let mut converter = stream_converter(
                    ProtocolKind::OpenAiChat,
                    ProtocolKind::OpenAiResponses,
                    "model",
                );
                let mut wire = Vec::new();
                for chunk in raw.as_bytes().chunks(chunks) {
                    wire.extend(converter.push(chunk));
                }
                wire.extend(converter.finish());
                assert!(converter.failure().is_none());
                let frames = decode_sse_frames(&wire).unwrap();
                assert!(!frames.iter().any(|(event, _)| matches!(
                    event.as_deref(),
                    Some(
                        "response.output_item.done"
                            | "response.function_call_arguments.done"
                            | "response.custom_tool_call_input.done"
                    )
                )));
                let terminal: serde_json::Value =
                    serde_json::from_str(&frames.last().unwrap().1).unwrap();
                assert_eq!(terminal["type"], "response.incomplete");
                assert_eq!(terminal["response"]["incomplete_details"]["reason"], reason);
                assert_eq!(terminal["response"]["output"][0]["status"], "incomplete");
            }
            // Complete JSON responses have parseable arguments even when the
            // overall generation was truncated. The partial SSE case is above.
            let mut complete_call = call.clone();
            complete_call.as_object_mut().unwrap().remove("index");
            if !custom {
                complete_call["function"]["arguments"] = json!("{\"path\":\"test.rs\"}");
            }
            let response = crate::protocol::decode_response(
                ProtocolKind::OpenAiChat,
                &json!({"model":"model","choices":[{"message":{"role":"assistant",
                    "tool_calls":[complete_call]},"finish_reason":stop}]}),
                &AdapterContext::legacy_bridge("model"),
            )
            .unwrap();
            let (events, _) = events_from_response_with_notices(&response).unwrap();
            for target in [ProtocolKind::OpenAiResponses, ProtocolKind::GeminiNative] {
                let mut renderer = StreamRenderer::new(target, "model");
                let mut wire = Vec::new();
                for event in &events {
                    wire.extend(renderer.push(event).unwrap());
                }
                wire.extend(renderer.finish().unwrap());
                let frames = decode_sse_frames(&wire).unwrap();
                if target == ProtocolKind::OpenAiResponses {
                    assert!(!frames.iter().any(|(event, _)| event.as_deref() == Some("response.output_item.done")));
                    assert_eq!(
                        frames.last().unwrap().0.as_deref(),
                        Some("response.incomplete")
                    );
                } else {
                    assert!(!String::from_utf8_lossy(&wire).contains("\"functionCall\""));
                    let terminal: serde_json::Value =
                        serde_json::from_str(&frames.last().unwrap().1).unwrap();
                    assert_eq!(
                        terminal["candidates"][0]["finishReason"],
                        if stop == "length" {
                            "MAX_TOKENS"
                        } else {
                            "SAFETY"
                        }
                    );
                }
            }
        }
    }
}

#[test]
fn truncated_custom_wrapper_preserves_length_without_parsing_partial_json() {
    let mut request = crate::protocol::decode_request(
        ProtocolKind::OpenAiResponses,
        &json!({"model":"model","input":[],"tools":[{"type":"custom","name":"run"}]}),
        &AdapterContext::legacy_bridge("model"),
    )
    .unwrap();
    let mapping = crate::protocol::conversion::bridge_request_tools(&mut request).unwrap();
    let raw = format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{
            "delta":{"tool_calls":[{"index":0,"id":"call-1","type":"function",
                "function":{"name":"run","arguments":"{\"input\":\"unfinished"}}]},"finish_reason":"length"
        }]})
    );
    let mut converter = stream_converter(
        ProtocolKind::OpenAiChat,
        ProtocolKind::OpenAiResponses,
        "model",
    )
    .with_tool_mapping(mapping);
    let mut wire = converter.push(raw.as_bytes()).to_vec();
    wire.extend(converter.finish());
    assert!(converter.failure().is_none());
    let frames = decode_sse_frames(&wire).unwrap();
    let terminal: serde_json::Value = serde_json::from_str(&frames.last().unwrap().1).unwrap();
    assert_eq!(terminal["type"], "response.incomplete");
    assert_eq!(
        terminal["response"]["incomplete_details"]["reason"],
        "max_output_tokens"
    );
    assert!(!frames.iter().any(|(event, _)| matches!(
        event.as_deref(),
        Some(
            "response.custom_tool_call_input.delta"
                | "response.custom_tool_call_input.done"
                | "response.output_item.done"
        )
    )));
}

#[test]
fn upstream_error_ends_the_stream_before_tool_completion() {
    let raw = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call-1","type":"function",
            "function":{"name":"read_file","arguments":"{\"path\":\"test.rs\"}"}}]}}]}),
        json!({"error":{"type":"server_is_overloaded","message":"upstream capacity failure"}}),
    );
    for target in PROTOCOLS {
        let mut converter = stream_converter(ProtocolKind::OpenAiChat, target, "model");
        let mut wire = converter.push(raw.as_bytes()).to_vec();
        wire.extend(converter.finish());
        assert!(converter.failure().is_none(), "{target}");
        let frames = decode_sse_frames(&wire).unwrap();
        let last: serde_json::Value = serde_json::from_str(&frames.last().unwrap().1).unwrap();
        assert_eq!(
            last["error"]["message"], "upstream capacity failure",
            "{target}"
        );
        if target == ProtocolKind::OpenAiResponses {
            assert_eq!(last["type"], "error");
            assert_eq!(last["code"], "server_is_overloaded");
            assert_eq!(last["message"], "upstream capacity failure");
        }
        assert!(converter.push(b"data: [DONE]\n\n").is_empty());
    }
}

#[test]
fn stream_converter_failure_is_structured_and_never_emits_success_afterward() {
    for target in PROTOCOLS {
        let mut converter = stream_converter(ProtocolKind::OpenAiChat, target, "model");
        let wire = converter.fail("stream_inactivity_timeout", "upstream stalled");
        let events = parse_chunks(target, &wire, &[]);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, CanonicalStreamEvent::Error(error)
            if error.code == "stream_inactivity_timeout")),
            "{target}"
        );
        assert!(
            events.iter().any(
                |event| matches!(event, CanonicalStreamEvent::ResponseDone(done)
            if done.reason == FinishReason::Error)
            ),
            "{target}"
        );
        assert!(
            !events.iter().any(
                |event| matches!(event, CanonicalStreamEvent::ResponseDone(done)
            if done.reason == FinishReason::Stop)
            ),
            "{target}"
        );
        assert!(converter.finish().is_empty(), "{target}");
        assert_eq!(
            converter.failure().map(|error| error.code()),
            Some("stream_inactivity_timeout"),
            "{target}"
        );
    }
}

#[test]
fn malformed_stream_conversion_is_terminal_and_observable() {
    let mut converter = stream_converter(
        ProtocolKind::OpenAiChat,
        ProtocolKind::OpenAiResponses,
        "model",
    );
    let failure_wire = converter.push(b"data: {not-json}\n\n");
    assert!(!failure_wire.is_empty());
    assert!(converter.failure().is_some());
    assert!(converter.push(b"data: [DONE]\n\n").is_empty());
    assert!(converter.finish().is_empty());
}
use serde_json::json;

use crate::protocol::adapters::{AdapterContext, ProviderDialect};
use crate::protocol::capability::CapabilityProfile;
use crate::protocol::conversion::{ConversionPolicy, IssuerIdentity};

fn parse_sse_json_events(wire: &[u8]) -> Vec<serde_json::Value> {
    decode_sse_frames(wire)
        .expect("sse frames")
        .into_iter()
        .filter_map(|(_, data)| serde_json::from_str::<serde_json::Value>(&data).ok())
        .collect()
}

#[test]
fn cross_protocol_reasoning_streams_as_responses_summary_parts_and_same_protocol_keeps_raw_text() {
    let sources = [
        (
            ProtocolKind::GeminiNative,
            concat!(
                r#"data: {"candidates":[{"content":{"role":"model","parts":[{"thought":true,"text":"Step "}]}}]}"#,
                "\n\n",
                r#"data: {"candidates":[{"content":{"role":"model","parts":[{"thought":true,"text":"one."}]}}]}"#,
                "\n\n",
                r#"data: {"candidates":[{"content":{"role":"model","parts":[{"text":"Done."}]},"finishReason":"STOP"}]}"#,
                "\n\n",
            ),
        ),
        (
            ProtocolKind::AnthropicMessages,
            concat!(
                "event: message_start\n",
                r#"data: {"type":"message_start","message":{"id":"m1","model":"claude"}}"#,
                "\n\n",
                "event: content_block_start\n",
                r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
                "\n\n",
                "event: content_block_delta\n",
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Step "}}"#,
                "\n\n",
                "event: content_block_delta\n",
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"one."}}"#,
                "\n\n",
                "event: content_block_stop\n",
                r#"data: {"type":"content_block_stop","index":0}"#,
                "\n\n",
                "event: content_block_start\n",
                r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
                "\n\n",
                "event: content_block_delta\n",
                r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Done."}}"#,
                "\n\n",
                "event: content_block_stop\n",
                r#"data: {"type":"content_block_stop","index":1}"#,
                "\n\n",
                "event: message_delta\n",
                r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
                "\n\n",
                "event: message_stop\n",
                r#"data: {"type":"message_stop"}"#,
                "\n\n",
            ),
        ),
        (
            ProtocolKind::OpenAiChat,
            concat!(
                r#"data: {"id":"c1","object":"chat.completion.chunk","model":"m","choices":[{"index":0,"delta":{"reasoning_content":null,"reasoning_text":"Step "},"finish_reason":null}]}"#,
                "\n\n",
                r#"data: {"id":"c1","object":"chat.completion.chunk","model":"m","choices":[{"index":0,"delta":{"reasoning_content":"one."},"finish_reason":null}]}"#,
                "\n\n",
                r#"data: {"id":"c1","object":"chat.completion.chunk","model":"m","choices":[{"index":0,"delta":{"content":"Done."},"finish_reason":"stop"}]}"#,
                "\n\n",
                "data: [DONE]\n\n",
            ),
        ),
    ];
    for (source, raw) in sources {
        let mut converter = stream_converter(source, ProtocolKind::OpenAiResponses, "target-model");
        // The caller must see a summary while the upstream is still thinking.
        let first_step = raw.find("Step ").unwrap();
        let split = first_step + raw[first_step..].find("\n\n").unwrap() + 2;
        let mut wire = converter.push(&raw.as_bytes()[..split]).to_vec();
        assert!(
            parse_sse_json_events(&wire).iter().any(|event| {
                event["type"] == "response.reasoning_summary_text.delta"
                    && event["delta"] == "Step "
            }),
            "{source}"
        );
        wire.extend_from_slice(&converter.push(&raw.as_bytes()[split..]));
        wire.extend_from_slice(&converter.finish());
        let notices = converter.take_notices();
        assert!(
            notices.is_empty(),
            "{source}: unexpected stream notices {notices:?}"
        );
        let events = parse_sse_json_events(&wire);
        let added = events
            .iter()
            .find(|event| event["type"] == "response.reasoning_summary_part.added")
            .unwrap_or_else(|| panic!("{source}: missing summary_part.added"));
        let item_id = added["item_id"].as_str().expect("item_id");
        assert!(!item_id.is_empty(), "{source}");
        assert_eq!(added["summary_index"], 0, "{source}");
        let deltas: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "response.reasoning_summary_text.delta")
            .collect();
        assert_eq!(deltas.len(), 2, "{source}");
        assert!(
            deltas
                .iter()
                .all(|event| event["item_id"] == item_id && event["summary_index"] == 0)
        );
        let combined: String = deltas
            .iter()
            .filter_map(|event| event["delta"].as_str())
            .collect();
        assert_eq!(combined, "Step one.", "{source}");
        assert!(events.iter().any(|event| {
            event["type"] == "response.reasoning_summary_text.done"
                && event["item_id"] == item_id
                && event["text"] == "Step one."
        }));
        assert!(events.iter().any(|event| {
            event["type"] == "response.reasoning_summary_part.done"
                && event["item_id"] == item_id
                && event["part"]["text"] == "Step one."
        }));
        let item_done = events
            .iter()
            .find(|event| {
                event["type"] == "response.output_item.done" && event["item"]["type"] == "reasoning"
            })
            .unwrap_or_else(|| panic!("{source}: missing reasoning output_item.done"));
        assert_eq!(
            item_done["item"]["summary"][0]["text"], "Step one.",
            "{source}"
        );
        assert!(
            item_done["item"].get("content").is_none(),
            "{source}: must not duplicate into raw content"
        );
    }

    // Same-protocol Responses preserves raw reasoning_text.delta with item_id and content_index.
    let raw_responses = concat!(
        "event: response.created\n",
        r#"data: {"type":"response.created","response":{"id":"resp_raw","model":"m"}}"#,
        "\n\n",
        "event: response.reasoning_text.delta\n",
        r#"data: {"type":"response.reasoning_text.delta","output_index":0,"content_index":0,"delta":"raw thought"}"#,
        "\n\n",
        "event: response.completed\n",
        r#"data: {"type":"response.completed","response":{"id":"resp_raw","status":"completed","output":[{"id":"rs_0","type":"reasoning","status":"completed","summary":[],"content":[{"type":"reasoning_text","text":"raw thought"}]}]}}"#,
        "\n\n",
    );
    let mut same = stream_converter(
        ProtocolKind::OpenAiResponses,
        ProtocolKind::OpenAiResponses,
        "target-model",
    );
    let mut same_wire = same.push(raw_responses.as_bytes()).to_vec();
    same_wire.extend_from_slice(&same.finish());
    let same_events = parse_sse_json_events(&same_wire);
    let raw_delta = same_events
        .iter()
        .find(|event| event["type"] == "response.reasoning_text.delta")
        .expect("same-protocol reasoning_text.delta");
    assert_eq!(raw_delta["content_index"], 0);
    assert!(
        raw_delta["item_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );
    assert_eq!(raw_delta["delta"], "raw thought");
    assert!(
        same_events
            .iter()
            .any(|event| event["type"] == "response.reasoning_text.done")
    );

    // Gemini signature-only thought part does not emit an empty summary_text part.
    let sig_only = concat!(
        r#"data: {"candidates":[{"content":{"role":"model","parts":[{"thought":true,"text":"","thoughtSignature":"gem-sig-1"},{"text":"Hi"}]},"finishReason":"STOP"}]}"#,
        "\n\n",
    );
    let mut sig_conv = stream_converter(
        ProtocolKind::GeminiNative,
        ProtocolKind::OpenAiResponses,
        "target-model",
    );
    let mut sig_wire = sig_conv.push(sig_only.as_bytes()).to_vec();
    sig_wire.extend_from_slice(&sig_conv.finish());
    let sig_events = parse_sse_json_events(&sig_wire);
    assert!(
        !sig_events
            .iter()
            .any(|e| e["type"] == "response.reasoning_summary_part.added")
    );
    let sig_item = sig_events
        .iter()
        .find(|e| e["type"] == "response.output_item.done" && e["item"]["type"] == "reasoning")
        .expect("reasoning carrier item");
    assert_eq!(sig_item["item"]["summary"], json!([]));
    assert!(
        sig_item["item"]["encrypted_content"]
            .as_str()
            .is_some_and(|s| s.starts_with("const-api-continuation-v1:"))
    );
}

#[test]
fn anthropic_signed_thinking_round_trips_through_responses_summary_replay() {
    let raw = concat!(
        "event: message_start\n",
        r#"data: {"type":"message_start","message":{"id":"msg-rt","model":"claude-opus-4-6"}}"#,
        "\n\n",
        "event: content_block_start\n",
        r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
        "\n\n",
        "event: content_block_delta\n",
        r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Verify first."}}"#,
        "\n\n",
        "event: content_block_delta\n",
        r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-roundtrip"}}"#,
        "\n\n",
        "event: content_block_stop\n",
        r#"data: {"type":"content_block_stop","index":0}"#,
        "\n\n",
        "event: content_block_start\n",
        r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
        "\n\n",
        "event: content_block_delta\n",
        r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Ready."}}"#,
        "\n\n",
        "event: content_block_stop\n",
        r#"data: {"type":"content_block_stop","index":1}"#,
        "\n\n",
        "event: message_delta\n",
        r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
        "\n\n",
        "event: message_stop\n",
        r#"data: {"type":"message_stop"}"#,
        "\n\n",
    );
    let mut converter = stream_converter(
        ProtocolKind::AnthropicMessages,
        ProtocolKind::OpenAiResponses,
        "claude-opus-4-6",
    );
    let mut wire = converter.push(raw.as_bytes()).to_vec();
    wire.extend_from_slice(&converter.finish());
    let events = parse_sse_json_events(&wire);
    let reasoning_item = events
        .iter()
        .find(|e| e["type"] == "response.output_item.done" && e["item"]["type"] == "reasoning")
        .expect("reasoning output_item.done")["item"]
        .clone();
    assert_eq!(reasoning_item["summary"][0]["text"], "Verify first.");

    // Next turn: Responses caller replays the reasoning item (summary + encrypted_content).
    let next_turn = json!({
        "model": "claude-opus-4-6",
        "input": [
            {"role": "user", "content": "Check it."},
            reasoning_item,
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Ready."}]},
            {"role": "user", "content": "Continue."}
        ]
    });
    let source_ctx = AdapterContext::runtime(
        "openai",
        "client-endpoint",
        Some("client-account".to_string()),
        "claude-opus-4-6",
    );
    let target_ctx =
        AdapterContext::runtime("anthropic", "anthropic-endpoint", None, "claude-opus-4-6");
    let converted = convert_non_stream(
        ProtocolKind::OpenAiResponses,
        ProtocolKind::AnthropicMessages,
        &next_turn,
        &source_ctx,
        &target_ctx,
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .expect("replay conversion");
    let assistant_content = converted.body["messages"][1]["content"]
        .as_array()
        .expect("assistant blocks");
    assert_eq!(assistant_content[0]["type"], "thinking");
    assert_eq!(assistant_content[0]["thinking"], "Verify first.");
    assert_eq!(assistant_content[0]["signature"], "sig-roundtrip");
}
