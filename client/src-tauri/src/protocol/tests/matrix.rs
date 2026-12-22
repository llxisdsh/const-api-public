use serde_json::{Value, json};

use crate::protocol::adapters::{AdapterContext, ProviderDialect};
use crate::protocol::capability::{CapabilityProfile, Feature, protocol_wire_supports};
use crate::protocol::conversion::{ConversionLevel, ConversionPolicy, IssuerIdentity};
use crate::protocol::ir::{
    ArtifactKind, BlockMetadata, CachePolicy, CanonicalRequestV2, ContentBlock, FileBlock,
    FinishReason, FunctionTool, ItemStatus, MediaBlock, MediaSource, OutputVerbosity,
    ReasoningBlock, ReasoningEffort, ReasoningMode, RefusalBlock, ResponseFormat, ResponseStatus,
    TextBlock, ToolCall, ToolDefinition, ToolResult, Turn, TurnRole,
};
use crate::protocol::kind::ProtocolKind;
use crate::protocol::{
    ProtocolFacadeError, convert_non_stream, convert_response_non_stream, decode_request,
    decode_response, encode_request, encode_response, plan_request,
};

use super::fixtures::load_fixture;

const PROTOCOLS: [ProtocolKind; 4] = [
    ProtocolKind::OpenAiResponses,
    ProtocolKind::OpenAiChat,
    ProtocolKind::AnthropicMessages,
    ProtocolKind::GeminiNative,
];

fn additional_tools_body(tools: Value) -> Value {
    json!({
        "model":"source-model", "stream":true,
        "input":[
            {"type":"additional_tools", "id":"at_stable", "role":"developer", "tools":tools},
            {"role":"user", "content":"Use a tool."}
        ]
    })
}

fn responses_function(name: &str) -> Value {
    json!({"type":"function", "name":name, "parameters":{
        "type":"object", "properties":{"query":{"type":"string"}}, "required":["query"]
    }})
}

fn anthropic_function(name: &str) -> Value {
    json!({"name":name,"input_schema":{"type":"object","properties":{}}})
}

#[test]
fn repeated_developer_instructions_reach_each_target_in_order() {
    for source in [ProtocolKind::OpenAiResponses, ProtocolKind::OpenAiChat] {
        for stream in [false, true] {
            let messages = json!([
                {"role":"developer","content":"First developer instruction."},
                {"role":"system","content":"System instruction."},
                {"role":"developer","content":"Second developer instruction."},
                {"role":"user","content":"Answer briefly."}
            ]);
            let mut body = json!({"model":"source-model","stream":stream});
            if source == ProtocolKind::OpenAiResponses {
                body["instructions"] = json!("Request instruction.");
                body["input"] = messages;
            } else {
                body["messages"] = messages;
            }
            for target in PROTOCOLS {
                let converted = converted_request_body(source, target, &body);
                let decoded =
                    decode_request(target, &converted, &target_context(source, target)).unwrap();
                let instructions = decoded
                    .instructions
                    .iter()
                    .map(|instruction| visible_text(&instruction.blocks))
                    .collect::<String>();
                let prefix = if source == ProtocolKind::OpenAiResponses {
                    "Request instruction."
                } else {
                    ""
                };
                assert_eq!(
                    instructions,
                    format!(
                        "{prefix}First developer instruction.System instruction.Second developer instruction."
                    ),
                    "{source} -> {target}, stream={stream}"
                );
                assert_eq!(visible_text(&decoded.turns[0].blocks), "Answer briefly.");
                if source == target {
                    assert_eq!(converted, body);
                }
            }
        }
    }
}

#[test]
fn anthropic_deferred_function_preserves_its_callable_schema_across_protocols() {
    let source = ProtocolKind::AnthropicMessages;
    let schema =
        json!({"type":"object", "properties":{"city":{"type":"string"}}, "required":["city"]});
    let mut body = json!({
        "model":"source-model", "max_tokens":64,
        "tools":[{"name":"lookup", "description":"Look up a city", "input_schema":schema}],
        "tool_choice":{"type":"tool","name":"lookup"},
        "messages":[{"role":"user","content":"Use lookup."}]
    });
    for deferred in [true, false] {
        body["tools"][0]["defer_loading"] = json!(deferred);
        for target in PROTOCOLS {
            let converted = converted_request_body(source, target, &body);
            let decoded =
                decode_request(target, &converted, &target_context(source, target)).unwrap();
            let [ToolDefinition::Function(tool)] = decoded.tools.as_slice() else {
                panic!("{target} lost the function declaration");
            };
            assert_eq!(tool.name, "lookup");
            assert_eq!(tool.description.as_deref(), Some("Look up a city"));
            assert_eq!(tool.input_schema, schema, "{target}");
            let supports_delay = matches!(
                target,
                ProtocolKind::AnthropicMessages | ProtocolKind::OpenAiResponses
            );
            assert_eq!(
                tool.defer_loading,
                supports_delay.then_some(deferred),
                "{target}"
            );
        }
    }

    body["tools"][0]["defer_loading"] = json!(true);
    body["tools"][0]["allowed_callers"] = json!(["code_execution_20250825"]);
    let target = ProtocolKind::GeminiNative;
    let error = convert_non_stream(
        source,
        target,
        &body,
        &context(source, "source-model", "source-account"),
        &target_context(source, target),
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .unwrap_err();
    assert!(
        error
            .report()
            .unwrap()
            .issues
            .iter()
            .any(|issue| issue.feature == Some(Feature::ToolAllowedCallers)
                && issue.code == "unsupported_required_feature")
    );
}

#[test]
fn anthropic_inline_tools_reach_all_targets_with_latest_active_definitions() {
    let schema =
        json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]});
    let mut body = json!({
        "model":"source-model", "max_tokens":100,
        "tools":[anthropic_function("first"),
            {"name":"deferred","defer_loading":true,"input_schema":{"type":"object"}},
            {"name":"withheld","defer_loading":true,"input_schema":{"type":"object"}},
            anthropic_function("removed")],
        "messages":[
            {"role":"user","content":"Use a tool."},
            {"role":"system","content":[
                {"type":"tool_removal","tool":{"type":"tool_reference","name":"removed"}},
                {"type":"tool_addition","tool":{"type":"tool_reference","name":"deferred"}},
                {"type":"tool_addition","tool":{"type":"tool_definition","definition":anthropic_function("search")}}
            ]},
            {"role":"assistant","content":[{"type":"tool_use","id":"call_search","name":"search","input":{}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_search","content":"Found it."}]},
            {"role":"system","content":[
                {"type":"tool_addition","tool":{"type":"tool_definition","definition":{"name":"search","input_schema":schema}}},
                {"type":"tool_removal","tool":{"type":"tool_reference","name":"first"}},
                {"type":"tool_addition","tool":{"type":"tool_reference","name":"first"}}
            ]}
        ]
    });
    for streaming in [false, true] {
        body["stream"] = json!(streaming);
        for target in PROTOCOLS {
            let converted = converted_request_body(ProtocolKind::AnthropicMessages, target, &body);
            if target == ProtocolKind::AnthropicMessages {
                assert_eq!(
                    converted, body,
                    "native declarations and cache placement must not change"
                );
            }
            let decoded = decode_request(
                target,
                &converted,
                &target_context(ProtocolKind::AnthropicMessages, target),
            )
            .unwrap();
            let functions = decoded
                .tools
                .iter()
                .map(|tool| match tool {
                    ToolDefinition::Function(tool) => tool,
                    _ => panic!("function expected"),
                })
                .collect::<Vec<_>>();
            assert_eq!(
                functions
                    .iter()
                    .map(|tool| tool.name.as_str())
                    .collect::<Vec<_>>(),
                ["first", "deferred", "search"],
                "{target}: {converted}"
            );
            assert_eq!(functions[2].input_schema, schema, "{target}");
            assert_ne!(functions[1].defer_loading, Some(true));
            assert_eq!(
                decoded.turns.len(),
                3,
                "control-only messages must not create empty turns: {target}"
            );
            assert!(
                matches!(&decoded.turns[2].blocks[0], ContentBlock::ToolResult(result) if result.call_id == "call_search")
            );
            if target != ProtocolKind::GeminiNative {
                assert_eq!(decoded.stream, streaming);
            }
        }
    }
}

#[test]
fn anthropic_inline_tool_changes_do_not_disappear_on_invalid_or_foreign_references() {
    for (role, change, expected) in [
        (
            "system",
            json!({"type":"tool_addition","tool":{"type":"tool_reference","name":"missing"}}),
            "tool_reference_unresolved",
        ),
        (
            "user",
            json!({"type":"tool_addition","tool":{"type":"tool_definition","definition":anthropic_function("search")}}),
            "inline_tools_invalid",
        ),
        (
            "system",
            json!({"type":"tool_removal","tool":{"type":"tool_definition","definition":anthropic_function("search")}}),
            "inline_tools_invalid",
        ),
        (
            "system",
            json!({"type":"tool_addition","tool":{"type":"mcp_toolset_reference","server_name":"calendar"}}),
            "capability_mismatch",
        ),
        (
            "system",
            json!({"type":"tool_addition","tool":{"type":"tool_definition","definition":{"type":"mcp_toolset","mcp_server_name":"calendar"}}}),
            "capability_mismatch",
        ),
    ] {
        let body = json!({"model":"source-model","max_tokens":100,"messages":[
            {"role":"user","content":"Use a tool."}, {"role":role,"content":[change]}
        ]});
        assert_eq!(
            converted_request_body(
                ProtocolKind::AnthropicMessages,
                ProtocolKind::AnthropicMessages,
                &body
            ),
            body
        );
        for target in PROTOCOLS
            .into_iter()
            .filter(|target| *target != ProtocolKind::AnthropicMessages)
        {
            let error = convert_non_stream(
                ProtocolKind::AnthropicMessages,
                target,
                &body,
                &context(
                    ProtocolKind::AnthropicMessages,
                    "source-model",
                    "source-account",
                ),
                &target_context(ProtocolKind::AnthropicMessages, target),
                &CapabilityProfile::default(),
                ConversionPolicy::Production,
            )
            .unwrap_err();
            assert_eq!(error.code(), expected, "{target}: {error}");
        }
    }
}

#[test]
fn anthropic_inline_tool_removal_can_leave_no_active_tools() {
    let body = json!({"model":"source-model","max_tokens":100,"tools":[anthropic_function("search")],
        "messages":[{"role":"user","content":"Answer without tools."},
            {"role":"system","content":[{"type":"tool_removal","tool":{"type":"tool_reference","name":"search"}}]}]});
    for target in PROTOCOLS {
        let converted = converted_request_body(ProtocolKind::AnthropicMessages, target, &body);
        let decoded = decode_request(
            target,
            &converted,
            &target_context(ProtocolKind::AnthropicMessages, target),
        )
        .unwrap();
        assert!(decoded.tools.is_empty(), "{target}");
        assert_eq!(decoded.turns.len(), 1, "{target}");
    }
}

#[test]
fn anthropic_mid_conversation_effort_uses_the_latest_system_setting() {
    let body = json!({"model":"source-model","max_tokens":100,"thinking":{"type":"adaptive"},
    "output_config":{"effort":"low"}, "messages":[
        {"role":"user","content":"Think about this."},
        {"role":"system","content":[],"output_config":{"effort":"medium"}},
        {"role":"system","content":[],"output_config":{"effort":"high"}}
    ]});
    for target in PROTOCOLS {
        let converted = converted_request_body(ProtocolKind::AnthropicMessages, target, &body);
        if target == ProtocolKind::AnthropicMessages {
            assert_eq!(converted, body);
        }
        let decoded = decode_request(
            target,
            &converted,
            &target_context(ProtocolKind::AnthropicMessages, target),
        )
        .unwrap();
        assert_eq!(
            decoded.reasoning.effort,
            Some(ReasoningEffort::High),
            "{target}: {converted}"
        );
        assert_eq!(decoded.turns.len(), 1, "{target}");
    }
}

#[test]
fn gemini_multimodal_tool_results_keep_media_across_protocols() {
    let source = ProtocolKind::GeminiNative;
    let body = json!({"model":"source-model", "contents":[
        {"role":"user","parts":[{"text":"Show the image."}]},
        {"role":"model","parts":[{"functionCall":{"id":"call_image","name":"get_image","args":{}}}]},
        {"role":"user","parts":[{"functionResponse":{
            "id":"call_image","name":"get_image","response":{"image_ref":{"$ref":"sample.png"}},
            "parts":[{"inlineData":{"mimeType":"image/png","data":"aW1hZ2U=","displayName":"sample.png"}}]
        }}]}
    ]});
    for target in PROTOCOLS {
        let converted = converted_request_body(source, target, &body);
        if target == source {
            assert_eq!(
                converted, body,
                "native functionResponse.parts and $ref remain untouched"
            );
        }
        let decoded = decode_request(target, &converted, &target_context(source, target)).unwrap();
        let result = decoded
            .turns
            .iter()
            .flat_map(|turn| &turn.blocks)
            .find_map(|block| match block {
                ContentBlock::ToolResult(result) => Some(result),
                _ => None,
            })
            .expect("tool result");
        assert_eq!(result.call_id, "call_image");
        let image_present = result
            .content
            .iter()
            .chain(decoded.turns.iter().flat_map(|turn| &turn.blocks))
            .any(|block| matches!(block, ContentBlock::Image(_)));
        assert!(image_present, "{target}: {converted}");
        assert!(result.content.iter().any(|block| matches!(block, ContentBlock::Text(text) if text.text.contains("Attachment: sample.png"))), "{target}");
        if target != source {
            let returned = converted_request_body(target, source, &converted);
            let parts = returned["contents"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|turn| turn["parts"].as_array().unwrap())
                .collect::<Vec<_>>();
            assert!(
                parts
                    .iter()
                    .any(|part| part.pointer("/inlineData/data") == Some(&json!("aW1hZ2U="))),
                "{target}: {returned}"
            );
            assert!(
                parts
                    .iter()
                    .any(|part| part.pointer("/functionResponse/id") == Some(&json!("call_image"))),
                "{target}: {returned}"
            );
        }
    }
}

#[test]
fn gemini_unsupported_tool_result_parts_are_not_silently_discarded() {
    let body = json!({"model":"source-model", "contents":[
        {"role":"model","parts":[{"functionCall":{"id":"c1","name":"get_file","args":{}}}]},
        {"role":"user","parts":[{"functionResponse":{"id":"c1","name":"get_file","response":{},
            "parts":[{"futureMedia":{"id":"private-file-id"}}]}}]}
    ]});
    assert_eq!(
        converted_request_body(
            ProtocolKind::GeminiNative,
            ProtocolKind::GeminiNative,
            &body
        ),
        body
    );
    let error = convert_non_stream(
        ProtocolKind::GeminiNative,
        ProtocolKind::AnthropicMessages,
        &body,
        &context(ProtocolKind::GeminiNative, "source-model", "source-account"),
        &target_context(ProtocolKind::GeminiNative, ProtocolKind::AnthropicMessages),
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .unwrap_err();
    assert_eq!(error.code(), "capability_mismatch");
}

#[test]
fn chat_moves_tool_result_images_after_all_parallel_results() {
    let body = json!({"model":"source-model","max_tokens":100,"messages":[
        {"role":"user","content":"Compare both images."},
        {"role":"assistant","content":[
            {"type":"tool_use","id":"c1","name":"read_image","input":{}},
            {"type":"tool_use","id":"c2","name":"read_image","input":{}}
        ]},
        {"role":"user","content":[
            {"type":"tool_result","tool_use_id":"c1","content":[
                {"type":"image","source":{"type":"base64","media_type":"image/png","data":"Zmlyc3Q="}}
            ]},
            {"type":"tool_result","tool_use_id":"c2","content":[
                {"type":"text","text":"Second image"},
                {"type":"image","source":{"type":"base64","media_type":"image/png","data":"c2Vjb25k"}}
            ]}
        ]}
    ]});
    let converted = converted_request_body(
        ProtocolKind::AnthropicMessages,
        ProtocolKind::OpenAiChat,
        &body,
    );
    let messages = converted["messages"].as_array().unwrap();
    assert_eq!(
        messages
            .iter()
            .map(|message| message["role"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["user", "assistant", "tool", "tool", "user"]
    );
    assert_eq!(messages[2]["tool_call_id"], "c1");
    assert_eq!(messages[2]["content"], "");
    assert_eq!(messages[3]["tool_call_id"], "c2");
    assert!(
        messages[3]["content"]
            .as_array()
            .unwrap()
            .iter()
            .all(|part| part["type"] == "text")
    );
    assert_eq!(messages[4]["content"].as_array().unwrap().len(), 2);
    assert!(
        messages[4]["content"]
            .as_array()
            .unwrap()
            .iter()
            .all(|part| part["type"] == "image_url")
    );
}

#[test]
fn responses_additional_tools_reach_all_conversion_targets_without_empty_messages() {
    let mut body = additional_tools_body(json!([responses_function("search")]));
    body["tools"] = json!([responses_function("first")]);
    body["input"].as_array_mut().unwrap().insert(1, json!({
        "type":"additional_tools", "role":"developer", "tools":[responses_function("search"), responses_function("last")]
    }));
    for target in PROTOCOLS {
        let converted = converted_request_body(ProtocolKind::OpenAiResponses, target, &body);
        let decoded = decode_request(
            target,
            &converted,
            &target_context(ProtocolKind::OpenAiResponses, target),
        )
        .unwrap();
        let names = decoded
            .tools
            .iter()
            .map(|tool| match tool {
                ToolDefinition::Function(tool) => tool.name.as_str(),
                _ => panic!("function expected"),
            })
            .collect::<Vec<_>>();
        assert_eq!(names, ["first", "search", "last"], "{target}: {converted}");
        if target != ProtocolKind::OpenAiResponses {
            assert_eq!(decoded.turns.len(), 1, "{target}: {converted}");
            assert_eq!(decoded.turns[0].role, TurnRole::User);
        }
        // Gemini selects streaming in the URL, not in the JSON request body.
        if target != ProtocolKind::GeminiNative {
            assert!(decoded.stream);
        }
    }
}

#[test]
fn responses_additional_tools_native_position_and_top_level_are_preserved() {
    let mut body = additional_tools_body(json!([responses_function("search")]));
    body["tools"] = json!([responses_function("first")]);
    body["input"].as_array_mut().unwrap().insert(
        1,
        json!({"role":"developer","content":"Stable instructions"}),
    );
    let converted = converted_request_body(
        ProtocolKind::OpenAiResponses,
        ProtocolKind::OpenAiResponses,
        &body,
    );
    assert_eq!(converted, body);

    // Exercise the IR encoder as well as the normal raw passthrough path.
    let context = context(
        ProtocolKind::OpenAiResponses,
        "source-model",
        "source-account",
    );
    let request = decode_request(ProtocolKind::OpenAiResponses, &body, &context).unwrap();
    let request: CanonicalRequestV2 =
        serde_json::from_value(serde_json::to_value(request).unwrap()).unwrap();
    let plan = plan_request(
        &request,
        ProtocolKind::OpenAiResponses,
        ProtocolKind::OpenAiResponses,
        &context,
        &context,
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .unwrap();
    let encoded = encode_request(ProtocolKind::OpenAiResponses, &request, &plan, &context).unwrap();
    assert_eq!(encoded["input"][0], body["input"][0]);
    assert_eq!(encoded["tools"], body["tools"]);

    body.as_object_mut().unwrap().remove("tools");
    let request = decode_request(ProtocolKind::OpenAiResponses, &body, &context).unwrap();
    let request: CanonicalRequestV2 =
        serde_json::from_value(serde_json::to_value(request).unwrap()).unwrap();
    let plan = plan_request(
        &request,
        ProtocolKind::OpenAiResponses,
        ProtocolKind::OpenAiResponses,
        &context,
        &context,
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .unwrap();
    let encoded = encode_request(ProtocolKind::OpenAiResponses, &request, &plan, &context).unwrap();
    assert!(encoded.get("tools").is_none());
    assert_eq!(encoded["input"][0], body["input"][0]);
}

#[test]
fn responses_additional_tools_invalid_declarations_are_explicit_errors() {
    let base = additional_tools_body(json!([responses_function("search")]));
    for (body, expected) in [
        (
            {
                let mut body = base.clone();
                body["input"][0]["role"] = json!("user");
                body
            },
            "additional_tools_invalid",
        ),
        (
            {
                let mut body = base.clone();
                body["input"][0]["tools"] = json!({});
                body
            },
            "additional_tools_invalid",
        ),
    ] {
        let error = convert_non_stream(
            ProtocolKind::OpenAiResponses,
            ProtocolKind::OpenAiChat,
            &body,
            &context(
                ProtocolKind::OpenAiResponses,
                "source-model",
                "source-account",
            ),
            &target_context(ProtocolKind::OpenAiResponses, ProtocolKind::OpenAiChat),
            &CapabilityProfile::default(),
            ConversionPolicy::Production,
        )
        .unwrap_err();
        assert_eq!(error.code(), expected);
    }
}

#[test]
fn responses_additional_tools_updates_replace_definitions_without_reordering() {
    let mut body = additional_tools_body(json!([responses_function("search")]));
    body["tools"] = json!([
        responses_function("first"), {"type":"custom","name":"search"}
    ]);
    let schema =
        json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]});
    body["input"].as_array_mut().unwrap().insert(
        1,
        json!({
            "type":"additional_tools", "role":"developer", "tools":[
                {"type":"function","name":"search","parameters":schema},
                responses_function("last")
            ]
        }),
    );
    for target in PROTOCOLS {
        let converted = converted_request_body(ProtocolKind::OpenAiResponses, target, &body);
        if target == ProtocolKind::OpenAiResponses {
            assert_eq!(converted, body, "native declarations remain untouched");
        }
        let decoded = decode_request(
            target,
            &converted,
            &target_context(ProtocolKind::OpenAiResponses, target),
        )
        .unwrap();
        let functions = decoded
            .tools
            .iter()
            .map(|tool| match tool {
                ToolDefinition::Function(tool) => tool,
                _ => panic!("latest declarations are functions"),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            functions
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            ["first", "search", "last"]
        );
        assert_eq!(functions[1].input_schema, schema, "{target}: {converted}");
    }
}

#[test]
fn responses_additional_tools_namespace_updates_preserve_unmentioned_members() {
    let mut body = additional_tools_body(json!([{
        "type":"namespace", "name":"functions", "description":"original", "tools":[
            responses_function("keep"), {"type":"custom","name":"search"}
        ]
    }]));
    let schema =
        json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]});
    body["input"].as_array_mut().unwrap().insert(1, json!({
        "type":"additional_tools", "role":"developer", "tools":[{
            "type":"namespace", "name":"functions", "description":"updated namespace instructions", "tools":[
                {"type":"function","name":"search","parameters":schema}, responses_function("last")
            ]
        }]
    }));
    let decoded = decode_request(
        ProtocolKind::OpenAiResponses,
        &body,
        &context(
            ProtocolKind::OpenAiResponses,
            "source-model",
            "source-account",
        ),
    )
    .unwrap();
    let ToolDefinition::Namespace(namespace) = &decoded.tools[0] else {
        panic!("namespace")
    };
    assert_eq!(
        namespace.description.as_deref(),
        Some("updated namespace instructions")
    );
    assert_eq!(
        namespace
            .tools
            .iter()
            .map(|tool| tool.name())
            .collect::<Vec<_>>(),
        ["keep", "search", "last"]
    );
    for target in PROTOCOLS {
        let converted = converted_request_body(ProtocolKind::OpenAiResponses, target, &body);
        if target == ProtocolKind::OpenAiResponses {
            assert_eq!(converted, body);
        } else {
            let decoded = decode_request(
                target,
                &converted,
                &target_context(ProtocolKind::OpenAiResponses, target),
            )
            .unwrap();
            assert_eq!(decoded.tools.len(), 3, "{target}: {converted}");
            let ToolDefinition::Function(search) = &decoded.tools[1] else {
                panic!("function")
            };
            assert_eq!(search.input_schema, schema, "{target}: {converted}");
        }
    }
}

#[test]
fn responses_namespace_custom_tools_keep_type_grammar_and_bridge_targets() {
    let grammar = json!({"type":"grammar","syntax":"lark","definition":"start: /.+/"});
    let body = additional_tools_body(json!([{
        "type":"namespace", "name":"functions", "tools":[
            responses_function("search"), {"type":"custom","name":"apply_patch","format":grammar}
        ]
    }]));
    let context = context(
        ProtocolKind::OpenAiResponses,
        "source-model",
        "source-account",
    );
    let mut request = decode_request(ProtocolKind::OpenAiResponses, &body, &context).unwrap();
    let ToolDefinition::Namespace(namespace) = &request.tools[0] else {
        panic!("namespace");
    };
    let crate::protocol::ir::NamespaceToolDefinition::Custom(custom) = &namespace.tools[1] else {
        panic!("custom tool");
    };
    assert_eq!(custom.grammar, grammar);
    assert!(
        crate::protocol::capability::extract_required_features(&request)
            .iter()
            .any(|usage| usage.feature == Feature::CustomTools)
    );

    // Force top-level IR encoding to check the actual nested wire types too.
    request.metadata.responses_tool_placement = None;
    request.turns.remove(0);
    let plan = plan_request(
        &request,
        ProtocolKind::OpenAiResponses,
        ProtocolKind::OpenAiResponses,
        &context,
        &context,
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .unwrap();
    let encoded = encode_request(ProtocolKind::OpenAiResponses, &request, &plan, &context).unwrap();
    assert_eq!(encoded["tools"][0]["tools"][0]["type"], "function");
    assert_eq!(encoded["tools"][0]["tools"][1]["type"], "custom");
    assert_eq!(encoded["tools"][0]["tools"][1]["format"], grammar);
    for target in PROTOCOLS
        .into_iter()
        .filter(|target| *target != ProtocolKind::OpenAiResponses)
    {
        let converted = convert_non_stream(
            ProtocolKind::OpenAiResponses,
            target,
            &body,
            &context,
            &target_context(ProtocolKind::OpenAiResponses, target),
            &CapabilityProfile::default(),
            ConversionPolicy::Production,
        )
        .unwrap();
        assert!(
            converted
                .body
                .to_string()
                .contains("ns9_functions_apply_patch")
        );
        assert!(converted.body.to_string().contains("start: /.+/"));
        assert!(!converted.plan.tool_mapping.is_empty());
    }
}

#[test]
fn responses_additional_tools_merge_namespace_children_in_stable_order() {
    let mut body = additional_tools_body(
        json!([{"type":"namespace","name":"functions","tools":[responses_function("b"),responses_function("a")]}]),
    );
    body["tools"] =
        json!([{"type":"namespace","name":"functions","tools":[responses_function("a")]}]);
    let context = context(
        ProtocolKind::OpenAiResponses,
        "source-model",
        "source-account",
    );
    let request = decode_request(ProtocolKind::OpenAiResponses, &body, &context).unwrap();
    let ToolDefinition::Namespace(namespace) = &request.tools[0] else {
        panic!("namespace");
    };
    assert_eq!(
        namespace
            .tools
            .iter()
            .map(|tool| tool.name())
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
    let restored: CanonicalRequestV2 =
        serde_json::from_value(serde_json::to_value(&request).unwrap()).unwrap();
    assert_eq!(restored, request);
}

#[test]
fn responses_custom_history_is_not_misreported_as_invalid_json() {
    let body = json!({"model":"source-model","input":[
        {"type":"custom_tool_call","call_id":"call_patch","name":"apply_patch","input":"*** Begin Patch\n*** End Patch"},
        {"type":"custom_tool_call_output","call_id":"call_patch","output":"Done"}
    ]});
    let converted = convert_non_stream(
        ProtocolKind::OpenAiResponses,
        ProtocolKind::OpenAiChat,
        &body,
        &context(
            ProtocolKind::OpenAiResponses,
            "source-model",
            "source-account",
        ),
        &target_context(ProtocolKind::OpenAiResponses, ProtocolKind::OpenAiChat),
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .unwrap();
    let arguments = converted.body["messages"][0]["tool_calls"][0]["function"]["arguments"]
        .as_str()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(arguments).unwrap()["input"],
        "*** Begin Patch\n*** End Patch"
    );
}

#[test]
fn chat_custom_tools_and_choices_preserve_raw_input_in_responses() {
    let raw = "*** Begin Patch\n世界\n*** End Patch";
    let grammar = json!({"type":"grammar","grammar":{"syntax":"lark","definition":"start: /.+/"}});
    for choice in [
        json!({"type":"custom","custom":{"name":"apply_patch"}}),
        json!({"type":"allowed_tools","allowed_tools":{"mode":"required","tools":[
            {"type":"custom","custom":{"name":"apply_patch"}},
            {"type":"function","function":{"name":"read_file"}}
        ]}}),
    ] {
        let body = json!({"model":"source-model","messages":[
            {"role":"user","content":"Edit the file"},
            {"role":"assistant","tool_calls":[{"id":"call_patch","type":"custom","custom":{"name":"apply_patch","input":raw}}]},
            {"role":"tool","tool_call_id":"call_patch","content":"Done"}
        ],"tools":[
            {"type":"custom","custom":{"name":"apply_patch","format":grammar}},
            {"type":"function","function":{"name":"read_file","parameters":{"type":"object","properties":{}}}}
        ],"tool_choice":choice});
        let ctx = context(ProtocolKind::OpenAiChat, "source-model", "source-account");
        let request = decode_request(ProtocolKind::OpenAiChat, &body, &ctx).unwrap();
        assert!(request.extensions.is_empty());
        let plan = plan_request(
            &request,
            ProtocolKind::OpenAiChat,
            ProtocolKind::OpenAiChat,
            &ctx,
            &ctx,
            &CapabilityProfile::default(),
            ConversionPolicy::Production,
        )
        .unwrap();
        let encoded = encode_request(ProtocolKind::OpenAiChat, &request, &plan, &ctx).unwrap();
        assert_eq!(encoded["tools"][0], body["tools"][0]);
        assert_eq!(encoded["tool_choice"], choice);
        assert_eq!(
            encoded["messages"][1]["tool_calls"][0]["custom"]["input"],
            raw
        );

        let converted = converted_request_body(
            ProtocolKind::OpenAiChat,
            ProtocolKind::OpenAiResponses,
            &body,
        );
        assert_eq!(converted["tools"][0]["type"], "custom");
        assert_eq!(converted["tools"][0]["format"], grammar);
        assert_eq!(converted["input"][1]["type"], "custom_tool_call");
        assert_eq!(converted["input"][1]["input"], raw);
        assert_eq!(converted["input"][2]["type"], "custom_tool_call_output");
        if choice["type"] == "custom" {
            assert_eq!(
                converted["tool_choice"],
                json!({"type":"custom","name":"apply_patch"})
            );
        } else {
            assert_eq!(
                converted["tool_choice"],
                json!({"type":"allowed_tools","mode":"required","tools":[
                    {"type":"custom","name":"apply_patch"}, {"type":"function","name":"read_file"}
                ]})
            );
        }
    }
}

#[test]
fn chat_custom_tools_use_managed_function_bridge_for_claude_and_gemini() {
    let body = json!({"model":"source-model","messages":[{"role":"user","content":"Apply a patch"}],
        "tools":[{"type":"custom","custom":{"name":"apply_patch","format":{"type":"text"}}}],
        "tool_choice":{"type":"custom","custom":{"name":"apply_patch"}}
    });
    for target in [ProtocolKind::AnthropicMessages, ProtocolKind::GeminiNative] {
        let source_ctx = context(ProtocolKind::OpenAiChat, "source-model", "source-account");
        let target_ctx = target_context(ProtocolKind::OpenAiChat, target);
        let converted = convert_non_stream(
            ProtocolKind::OpenAiChat,
            target,
            &body,
            &source_ctx,
            &target_ctx,
            &CapabilityProfile::default(),
            ConversionPolicy::Production,
        )
        .unwrap();
        assert!(!converted.plan.tool_mapping.is_empty());
        let request = decode_request(target, &converted.body, &target_ctx).unwrap();
        let ToolDefinition::Function(tool) = &request.tools[0] else {
            panic!("wrapped function");
        };
        assert_eq!(tool.input_schema["properties"]["input"]["type"], "string");
        let upstream = match target {
            ProtocolKind::AnthropicMessages => {
                json!({"id":"msg_1","type":"message","role":"assistant","model":"target-model","content":[{"type":"tool_use","id":"call_patch","name":"apply_patch","input":{"input":"raw patch"}}],"stop_reason":"tool_use"})
            }
            ProtocolKind::GeminiNative => {
                json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"id":"call_patch","name":"apply_patch","args":{"input":"raw patch"}}}]},"finishReason":"STOP"}]})
            }
            _ => unreachable!(),
        };
        let mut response = decode_response(target, &upstream, &target_ctx).unwrap();
        converted
            .plan
            .tool_mapping
            .restore_response(&mut response)
            .unwrap();
        let restored = crate::protocol::convert_canonical_response(
            target,
            ProtocolKind::OpenAiChat,
            response,
            &upstream,
            &target_ctx,
            &source_ctx,
        )
        .unwrap();
        assert_eq!(
            restored.body["choices"][0]["message"]["tool_calls"][0],
            json!({"id":"call_patch","type":"custom","custom":{"name":"apply_patch","input":"raw patch"}})
        );
    }
}

#[test]
fn chat_allowed_tools_rejects_unrepresentable_members_instead_of_dropping_them() {
    let body = json!({"model":"source-model","messages":[{"role":"user","content":"search"}],
        "tool_choice":{"type":"allowed_tools","allowed_tools":{"mode":"auto","tools":[{"type":"web_search"}]}}
    });
    let ctx = context(ProtocolKind::OpenAiChat, "source-model", "source-account");
    assert!(decode_request(ProtocolKind::OpenAiChat, &body, &ctx).is_err());
    // Same-protocol dispatch does not impose the cross-protocol IR on extensions.
    assert_eq!(
        converted_request_body(ProtocolKind::OpenAiChat, ProtocolKind::OpenAiChat, &body),
        body
    );
}

#[test]
fn allowed_function_choices_cross_between_openai_protocols() {
    let responses = json!({"model":"source-model","input":"Read the file", "tools":[responses_function("read_file")],
        "tool_choice":{"type":"allowed_tools","mode":"auto","tools":[{"type":"function","name":"read_file"}]}});
    let chat = converted_request_body(
        ProtocolKind::OpenAiResponses,
        ProtocolKind::OpenAiChat,
        &responses,
    );
    assert_eq!(
        chat["tool_choice"],
        json!({"type":"allowed_tools","allowed_tools":{"mode":"auto","tools":[{"type":"function","function":{"name":"read_file"}}]}})
    );
    let roundtrip = converted_request_body(
        ProtocolKind::OpenAiChat,
        ProtocolKind::OpenAiResponses,
        &chat,
    );
    assert_eq!(roundtrip["tool_choice"], responses["tool_choice"]);
}

#[test]
fn responses_hosted_allowlist_is_never_silently_reduced_to_function_names() {
    let body = json!({"model":"source-model","input":"Search then read", "tools":[responses_function("read_file"),{"type":"web_search"}],
        "tool_choice":{"type":"allowed_tools","mode":"auto","tools":[{"type":"function","name":"read_file"},{"type":"web_search"}]}});
    let ctx = context(
        ProtocolKind::OpenAiResponses,
        "source-model",
        "source-account",
    );
    let error = decode_request(ProtocolKind::OpenAiResponses, &body, &ctx).unwrap_err();
    assert_eq!(error.code(), "unsupported_tool_choice_member");
    assert_eq!(
        converted_request_body(
            ProtocolKind::OpenAiResponses,
            ProtocolKind::OpenAiResponses,
            &body
        ),
        body
    );
}

#[test]
fn gemini_continuation_and_storage_policy_are_preserved_or_explicitly_blocked() {
    let ctx = context(ProtocolKind::GeminiNative, "source-model", "source-account");
    for (key, value) in [
        ("continuationToken", json!("opaque-test-token")),
        ("store", json!(false)),
    ] {
        let mut body = json!({"model":"source-model","contents":[{"role":"user","parts":[{"text":"Continue"}]}]});
        body[key] = value;
        assert_eq!(
            converted_request_body(
                ProtocolKind::GeminiNative,
                ProtocolKind::GeminiNative,
                &body
            ),
            body
        );
        for target in PROTOCOLS
            .into_iter()
            .filter(|target| *target != ProtocolKind::GeminiNative)
        {
            let error = convert_non_stream(
                ProtocolKind::GeminiNative,
                target,
                &body,
                &ctx,
                &target_context(ProtocolKind::GeminiNative, target),
                &CapabilityProfile::default(),
                ConversionPolicy::Production,
            )
            .unwrap_err();
            assert_eq!(error.code(), "conversion_blocked", "{key} -> {target}");
        }
    }
    let body = json!({"modelVersion":"source-model","continuationToken":"opaque-test-token", "candidates":[{
        "content":{"role":"model","parts":[{"text":"Partial answer"}]},"finishReason":"CONTINUATION"
    }]});
    assert_eq!(
        convert_response_non_stream(
            ProtocolKind::GeminiNative,
            ProtocolKind::GeminiNative,
            &body,
            &ctx,
            &ctx
        )
        .unwrap()
        .body,
        body
    );
    let error = convert_response_non_stream(
        ProtocolKind::GeminiNative,
        ProtocolKind::OpenAiResponses,
        &body,
        &ctx,
        &target_context(ProtocolKind::GeminiNative, ProtocolKind::OpenAiResponses),
    )
    .unwrap_err();
    assert_eq!(error.code(), "conversion_blocked");
}

#[test]
fn gemini_generated_response_tool_ids_do_not_collide_across_turns() {
    let body = json!({"candidates":[{"content":{"role":"model","parts":[{
        "functionCall":{"name":"read_file","args":{"path":"README.md"}}
    }]},"finishReason":"STOP"}]});
    let ctx = context(ProtocolKind::GeminiNative, "source-model", "source-account");
    let first = decode_response(ProtocolKind::GeminiNative, &body, &ctx).unwrap();
    let second = decode_response(ProtocolKind::GeminiNative, &body, &ctx).unwrap();
    let ContentBlock::ToolCall(a) = &first.blocks[0] else {
        panic!("tool call");
    };
    let ContentBlock::ToolCall(b) = &second.blocks[0] else {
        panic!("tool call");
    };
    assert_ne!(a.id, b.id);
    let mut explicit = body;
    explicit["candidates"][0]["content"]["parts"][0]["functionCall"]["id"] = json!("upstream-id");
    let response = decode_response(ProtocolKind::GeminiNative, &explicit, &ctx).unwrap();
    let ContentBlock::ToolCall(call) = &response.blocks[0] else {
        panic!("tool call");
    };
    assert_eq!(call.id, "upstream-id");
}

fn fixture(protocol: ProtocolKind) -> super::fixtures::FixtureCase {
    load_fixture(
        match protocol {
            ProtocolKind::OpenAiResponses => "openai-responses",
            ProtocolKind::OpenAiChat => "openai-chat",
            ProtocolKind::AnthropicMessages => "anthropic-messages",
            ProtocolKind::GeminiNative => "gemini-native",
        },
        "basic-tools",
    )
}

fn context(protocol: ProtocolKind, model: &str, account: &str) -> AdapterContext {
    let provider = match protocol {
        ProtocolKind::OpenAiResponses | ProtocolKind::OpenAiChat => "openai",
        ProtocolKind::AnthropicMessages => "anthropic",
        ProtocolKind::GeminiNative => "google",
    };
    AdapterContext {
        dialect: ProviderDialect::Compatible {
            provider: provider.to_string(),
        },
        issuer: IssuerIdentity {
            provider: provider.to_string(),
            endpoint_fingerprint: format!("{provider}-endpoint"),
            account_fingerprint: Some(account.to_string()),
            model_family: Some(model.to_string()),
        },
    }
}

fn visible_text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            ContentBlock::Refusal(refusal) => Some(refusal.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn text_request() -> CanonicalRequestV2 {
    let mut request = CanonicalRequestV2::new("source-model");
    request.turns.push(Turn {
        id: None,
        role: TurnRole::User,
        blocks: vec![ContentBlock::Text(TextBlock::new("Describe the input."))],
        status: None,
    });
    request
}

fn source_body(protocol: ProtocolKind, request: &CanonicalRequestV2) -> Value {
    let source_context = context(protocol, "source-model", "source-account");
    let plan = plan_request(
        request,
        protocol,
        protocol,
        &source_context,
        &source_context,
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .expect("native source plan");
    encode_request(protocol, request, &plan, &source_context).expect("source request encoding")
}

fn target_context(source: ProtocolKind, target: ProtocolKind) -> AdapterContext {
    if source == target {
        context(target, "source-model", "source-account")
    } else {
        context(target, "target-model", "target-account")
    }
}

fn converted_request_body(source: ProtocolKind, target: ProtocolKind, body: &Value) -> Value {
    convert_non_stream(
        source,
        target,
        body,
        &context(source, "source-model", "source-account"),
        &target_context(source, target),
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .unwrap_or_else(|error| panic!("{source} -> {target} failed: {error}"))
    .body
}

#[test]
fn gemini_function_results_are_objects_without_losing_json_types() {
    for (content, expected) in [
        ("[1,2]", json!({"output":[1,2]})),
        ("23", json!({"output":23})),
        ("null", json!({"output":null})),
        ("false", json!({"output":false})),
        (r#"{"ok":true}"#, json!({"ok":true})),
        ("ok", json!({"content":"ok"})),
    ] {
        let body = json!({"model":"source-model","messages":[
            {"role":"user","content":"run"},
            {"role":"assistant","tool_calls":[{"id":"c1","type":"function","function":{"name":"run","arguments":"{}"}}]},
            {"role":"tool","tool_call_id":"c1","content":content}
        ]});
        let gemini =
            converted_request_body(ProtocolKind::OpenAiChat, ProtocolKind::GeminiNative, &body);
        assert_eq!(
            gemini.pointer("/contents/2/parts/0/functionResponse/response"),
            Some(&expected),
            "{content}"
        );
    }
}

#[test]
fn gemini_request_spellings_retain_system_sampling_and_response_schema() {
    let schema = json!({"type":"object","properties":{"required":{"type":"string"}}});
    let contents = json!([{"role":"user","parts":[{"text":"hello"}]}]);
    let system = json!({"parts":[{"text":"be concise"}]});
    let camel = json!({"contents":contents,"systemInstruction":system,"generationConfig":{
        "topP":0.75,"maxOutputTokens":99,"responseMimeType":"application/json","responseJsonSchema":schema}});
    let snake = json!({"contents":contents,"system_instruction":system,"generation_config":{
        "top_p":0.75,"max_output_tokens":99,"response_mime_type":"application/json","response_json_schema":schema}});
    for target in [
        ProtocolKind::OpenAiResponses,
        ProtocolKind::OpenAiChat,
        ProtocolKind::AnthropicMessages,
    ] {
        let body = converted_request_body(ProtocolKind::GeminiNative, target, &snake);
        assert_eq!(
            body,
            converted_request_body(ProtocolKind::GeminiNative, target, &camel),
            "{target}"
        );
        assert!(
            body.to_string().contains("be concise") && body.to_string().contains("0.75"),
            "{target}"
        );
    }
}

#[test]
fn inline_pdf_survives_openai_files_and_provider_scoped_ids_do_not_cross_vendors() {
    let data = "data:application/pdf;base64,JVBERg==";
    let request = json!({"model":"source-model","input":[{"role":"user","content":[
        {"type":"input_file","file_data":data,"filename":"doc.pdf"}
    ]}]});
    let chat = converted_request_body(
        ProtocolKind::OpenAiResponses,
        ProtocolKind::OpenAiChat,
        &request,
    );
    let file = &chat["messages"][0]["content"][0];
    assert_eq!(
        file,
        &json!({"type":"file","file":{"file_data":data,"filename":"doc.pdf"}})
    );
    let roundtrip = converted_request_body(
        ProtocolKind::OpenAiChat,
        ProtocolKind::OpenAiResponses,
        &chat,
    );
    assert_eq!(roundtrip["input"][0]["content"][0]["file_data"], data);
    let gemini = json!({"contents":[{"role":"user","parts":[{"fileData":{"fileUri":"files/only-google"}}]}]});
    for target in [
        ProtocolKind::OpenAiChat,
        ProtocolKind::OpenAiResponses,
        ProtocolKind::AnthropicMessages,
    ] {
        let error = convert_non_stream(
            ProtocolKind::GeminiNative,
            target,
            &gemini,
            &context(ProtocolKind::GeminiNative, "m", "a"),
            &target_context(ProtocolKind::GeminiNative, target),
            &CapabilityProfile::default(),
            ConversionPolicy::Production,
        )
        .unwrap_err();
        assert_eq!(
            error.code(),
            "provider_file_incompatible",
            "{target}: {error}"
        );
    }
}

#[test]
fn responses_parallel_calls_share_one_chat_turn_and_keep_result_ids() {
    let request = json!({"model":"source-model","input":[{"role":"user","content":"run both"},
        {"type":"function_call","call_id":"a","name":"one","arguments":"{}"},
        {"type":"function_call","call_id":"b","name":"two","arguments":"{}"},
        {"type":"function_call_output","call_id":"a","output":"first"},
        {"type":"function_call_output","call_id":"b","output":"second"}
    ]});
    let chat = converted_request_body(
        ProtocolKind::OpenAiResponses,
        ProtocolKind::OpenAiChat,
        &request,
    );
    let messages = chat["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[1]["tool_calls"][0]["id"], "a");
    assert_eq!(messages[1]["tool_calls"][1]["id"], "b");
    assert_eq!(messages[2]["tool_call_id"], "a");
    assert_eq!(messages[3]["tool_call_id"], "b");
}

fn assert_unsupported_feature(
    error: &ProtocolFacadeError,
    feature: Feature,
    source: ProtocolKind,
    target: ProtocolKind,
) {
    assert_eq!(error.code(), "conversion_blocked", "{source} -> {target}");
    assert!(
        error
            .report()
            .is_some_and(|report| report.issues.iter().any(|issue| {
                issue.code == "unsupported_required_feature" && issue.feature == Some(feature)
            })),
        "{source} -> {target} should report unsupported {feature:?}: {error}"
    );
}

#[test]
fn reasoning_usage_crosses_all_response_pairs_without_changing_native_bodies() {
    for source in PROTOCOLS {
        for reasoning in [None, Some(0), Some(94)] {
            let mut body = fixture(source).response;
            let separate_output = 103 - reasoning.unwrap_or(0);
            let (field, usage) = match source {
                ProtocolKind::OpenAiChat => (
                    "usage",
                    json!({
                        "prompt_tokens":32, "completion_tokens":separate_output, "total_tokens":135,
                        "completion_tokens_details":{"reasoning_tokens":reasoning}
                    }),
                ),
                ProtocolKind::OpenAiResponses => (
                    "usage",
                    json!({
                        "input_tokens":32, "output_tokens":103, "total_tokens":135,
                        "output_tokens_details":{"reasoning_tokens":reasoning}
                    }),
                ),
                ProtocolKind::AnthropicMessages => (
                    "usage",
                    json!({
                        "input_tokens":32, "output_tokens":103,
                        "output_tokens_details":{"thinking_tokens":reasoning}
                    }),
                ),
                ProtocolKind::GeminiNative => (
                    "usageMetadata",
                    json!({
                        "promptTokenCount":32, "candidatesTokenCount":separate_output,
                        "totalTokenCount":135, "thoughtsTokenCount":reasoning
                    }),
                ),
            };
            body[field] = usage;
            for target in PROTOCOLS {
                let target_context = target_context(source, target);
                let converted = convert_response_non_stream(
                    source,
                    target,
                    &body,
                    &context(source, "source-model", "source-account"),
                    &target_context,
                )
                .unwrap();
                if source == target {
                    assert_eq!(converted.body, body, "native body must remain unchanged");
                }
                let decoded = decode_response(target, &converted.body, &target_context).unwrap();
                assert_eq!(
                    decoded.usage.output_tokens.value,
                    Some(103),
                    "{source} -> {target}"
                );
                assert_eq!(
                    decoded.usage.reasoning_tokens.value,
                    reasoning.map(|value| value as u64),
                    "{source} -> {target}"
                );
            }
        }
    }
}

#[test]
fn request_and_response_text_tools_status_and_usage_cross_all_sixteen_pairs() {
    for source in PROTOCOLS {
        for target in PROTOCOLS {
            let source_fixture = fixture(source);
            let source_context = context(source, "source-model", "source-account");
            let target_model = if source == target {
                "source-model"
            } else {
                "target-model"
            };
            let target_account = if source == target {
                "source-account"
            } else {
                "target-account"
            };
            let target_context = context(target, target_model, target_account);
            let converted = convert_non_stream(
                source,
                target,
                &source_fixture.request,
                &source_context,
                &target_context,
                &CapabilityProfile::default(),
                ConversionPolicy::Production,
            )
            .unwrap_or_else(|error| panic!("{source} -> {target} request failed: {error}"));
            let decoded = decode_request(target, &converted.body, &target_context)
                .unwrap_or_else(|error| panic!("{source} -> {target} decode failed: {error}"));

            assert!(decoded.instructions.iter().any(|instruction| {
                visible_text(&instruction.blocks) == "Use tools carefully."
            }));
            assert!(decoded.turns.iter().any(|turn| {
                turn.role == TurnRole::User && visible_text(&turn.blocks) == "Read README.md"
            }));
            let call = decoded
                .turns
                .iter()
                .flat_map(|turn| turn.blocks.iter())
                .find_map(|block| match block {
                    ContentBlock::ToolCall(call) => Some(call),
                    _ => None,
                })
                .expect("tool call");
            assert_eq!(call.name, "read_file");
            assert_eq!(call.arguments.as_ref().unwrap()["path"], "README.md");
            assert!(decoded.turns.iter().flat_map(|turn| turn.blocks.iter()).any(
                |block| matches!(block, ContentBlock::ToolResult(result) if result.call_id == call.id)
            ));

            let mut response = decode_response(source, &source_fixture.response, &source_context)
                .unwrap_or_else(|error| panic!("{source} response decode failed: {error}"));
            response.model = Some(target_model.to_string());
            let encoded = encode_response(target, &response, &converted.plan, &target_context)
                .unwrap_or_else(|error| panic!("{source} -> {target} response failed: {error}"));
            let decoded_response = decode_response(target, &encoded, &target_context)
                .unwrap_or_else(|error| panic!("{target} response decode failed: {error}"));
            assert_eq!(visible_text(&decoded_response.blocks), "Reading");
            assert!(decoded_response.blocks.iter().any(
                |block| matches!(block, ContentBlock::ToolCall(call) if call.name == "read_file")
            ));
            assert_eq!(
                decoded_response.finish.reason, response.finish.reason,
                "{source} -> {target} finish reason"
            );
            let expected_usage = response.usage.translated_for_protocol(source, target);
            assert_eq!(
                decoded_response.usage.input_tokens.value, expected_usage.input_tokens.value,
                "{source} -> {target} input token convention"
            );
            assert_eq!(
                decoded_response.usage.output_tokens.value, expected_usage.output_tokens.value,
                "{source} -> {target} output tokens"
            );
            assert_eq!(
                decoded_response.usage.total_tokens.value, expected_usage.total_tokens.value,
                "{source} -> {target} total tokens"
            );

            if source == target {
                assert_eq!(converted.plan.level(), ConversionLevel::Native);
            }
        }
    }
}

#[test]
fn native_conversion_validates_but_preserves_unknown_wire_fields() {
    for protocol in PROTOCOLS {
        let mut body = fixture(protocol).request;
        body["x_const_api_unknown"] = Value::String("keep-me".to_string());
        let context = context(protocol, "source-model", "source-account");

        let converted = convert_non_stream(
            protocol,
            protocol,
            &body,
            &context,
            &context,
            &CapabilityProfile::default(),
            ConversionPolicy::Production,
        )
        .unwrap();

        assert_eq!(converted.body["x_const_api_unknown"], "keep-me");
        assert_eq!(converted.plan.level(), ConversionLevel::Native);
    }
}

#[test]
fn hermes_chat_reasoning_maps_to_all_other_protocols() {
    let source = ProtocolKind::OpenAiChat;
    let source_context = context(source, "source-model", "source-account");
    let body = serde_json::json!({
        "model": "source-model",
        "messages": [{"role": "user", "content": "hello"}],
        "reasoning": {"enabled": true, "effort": "high"}
    });

    for target in [
        ProtocolKind::OpenAiResponses,
        ProtocolKind::AnthropicMessages,
        ProtocolKind::GeminiNative,
    ] {
        let converted = convert_non_stream(
            source,
            target,
            &body,
            &source_context,
            &target_context(source, target),
            &CapabilityProfile::default(),
            ConversionPolicy::Production,
        )
        .unwrap_or_else(|error| panic!("Chat -> {target} failed: {error}"));

        assert!(
            converted
                .plan
                .report()
                .issues
                .iter()
                .all(|issue| issue.code != "provider_extension_omitted")
        );
        match target {
            ProtocolKind::OpenAiResponses => {
                assert_eq!(
                    converted.body.pointer("/reasoning/effort"),
                    Some(&serde_json::json!("high"))
                );
            }
            ProtocolKind::AnthropicMessages => {
                assert_eq!(
                    converted.body.pointer("/thinking/type"),
                    Some(&serde_json::json!("adaptive"))
                );
                assert_eq!(
                    converted.body.pointer("/output_config/effort"),
                    Some(&serde_json::json!("high"))
                );
            }
            ProtocolKind::GeminiNative => {
                assert_eq!(
                    converted
                        .body
                        .pointer("/generationConfig/thinkingConfig/thinkingLevel"),
                    Some(&serde_json::json!("HIGH"))
                );
            }
            ProtocolKind::OpenAiChat => unreachable!(),
        }
    }
}

#[test]
fn unknown_chat_reasoning_member_reports_its_real_extension_name() {
    let source = ProtocolKind::OpenAiChat;
    let target = ProtocolKind::OpenAiResponses;
    let source_context = context(source, "source-model", "source-account");
    let body = serde_json::json!({
        "model": "source-model",
        "messages": [{"role": "user", "content": "hello"}],
        "reasoning": {
            "enabled": true,
            "effort": "high",
            "future_reasoning_option": "diagnose-me"
        }
    });

    let converted = convert_non_stream(
        source,
        target,
        &body,
        &source_context,
        &target_context(source, target),
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .expect("advisory reasoning extension should be omitted without blocking");
    let issue = converted
        .plan
        .report()
        .issues
        .iter()
        .find(|issue| issue.code == "provider_extension_omitted")
        .expect("extension warning");

    assert_eq!(issue.path, "$.reasoning.future_reasoning_option");
    assert!(
        issue
            .summary
            .contains("openai_chat.future_reasoning_option")
    );
}

#[test]
fn opencode_stream_usage_option_is_satisfied_without_hiding_other_options() {
    let source = ProtocolKind::OpenAiChat;
    let target = ProtocolKind::OpenAiResponses;
    let source_context = context(source, "source-model", "source-account");
    let mut body = serde_json::json!({
        "model": "source-model",
        "messages": [{"role": "user", "content": "hello"}],
        "stream": true,
        "stream_options": {"include_usage": true}
    });

    let converted = convert_non_stream(
        source,
        target,
        &body,
        &source_context,
        &target_context(source, target),
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .expect("OpenCode usage request is fulfilled by the local Chat stream renderer");
    assert!(
        converted
            .plan
            .report()
            .issues
            .iter()
            .all(|issue| issue.code != "provider_extension_omitted")
    );

    body["stream_options"]["include_obfuscation"] = serde_json::json!(false);
    let converted = convert_non_stream(
        source,
        target,
        &body,
        &source_context,
        &target_context(source, target),
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .expect("unsupported advisory stream options remain non-blocking");
    let warning = converted
        .plan
        .report()
        .issues
        .iter()
        .find(|issue| issue.code == "provider_extension_omitted")
        .expect("unsupported stream option warning");
    assert_eq!(warning.path, "$.stream_options");
    assert!(warning.summary.contains("openai_chat.stream_options"));
}

#[test]
fn same_protocol_cross_issuer_preserves_deep_wire_fields_and_rewrites_model() {
    for protocol in PROTOCOLS {
        let mut body = fixture(protocol).request;
        let future_path = match protocol {
            ProtocolKind::OpenAiResponses => {
                body["input"][0]["future_metadata"] = serde_json::json!({"trace":{"depth":2}});
                "/input/0/future_metadata/trace/depth"
            }
            ProtocolKind::OpenAiChat => {
                body["messages"][1]["future_metadata"] = serde_json::json!({"trace":{"depth":2}});
                "/messages/1/future_metadata/trace/depth"
            }
            ProtocolKind::AnthropicMessages => {
                body["messages"][0]["future_metadata"] = serde_json::json!({"trace":{"depth":2}});
                "/messages/0/future_metadata/trace/depth"
            }
            ProtocolKind::GeminiNative => {
                body["contents"][0]["futureMetadata"] = serde_json::json!({"trace":{"depth":2}});
                "/contents/0/futureMetadata/trace/depth"
            }
        };
        let source_context = context(protocol, "source-model", "source-account");
        let target_context = context(protocol, "target-model", "target-account");

        let converted = convert_non_stream(
            protocol,
            protocol,
            &body,
            &source_context,
            &target_context,
            &CapabilityProfile::default(),
            ConversionPolicy::Production,
        )
        .unwrap();

        assert_eq!(
            converted.body.pointer(future_path),
            Some(&serde_json::json!(2))
        );
        if protocol == ProtocolKind::GeminiNative {
            assert!(converted.body.get("model").is_none());
        } else {
            assert_eq!(converted.body["model"], "target-model");
        }
    }
}

#[test]
fn same_protocol_passthrough_does_not_require_request_or_response_ir_decoding() {
    for protocol in PROTOCOLS {
        let invalid_for_adapter = Value::Null;
        let source_context = context(protocol, "source-model", "source-account");
        let target_context = context(protocol, "target-model", "target-account");

        assert!(decode_request(protocol, &invalid_for_adapter, &source_context).is_err());
        let request = convert_non_stream(
            protocol,
            protocol,
            &invalid_for_adapter,
            &source_context,
            &target_context,
            &CapabilityProfile::default(),
            ConversionPolicy::Production,
        )
        .expect("same-protocol request must bypass the IR adapter");
        assert_eq!(request.body, invalid_for_adapter);
        assert_eq!(request.plan.level(), ConversionLevel::Native);

        assert!(decode_response(protocol, &invalid_for_adapter, &source_context).is_err());
        let response = convert_response_non_stream(
            protocol,
            protocol,
            &invalid_for_adapter,
            &source_context,
            &target_context,
        )
        .expect("same-protocol response must bypass the IR adapter");
        assert_eq!(response.body, invalid_for_adapter);
        assert_eq!(response.plan.level(), ConversionLevel::Native);
    }
}

#[test]
fn cross_protocol_response_unknown_fields_are_reported_before_omission() {
    let source = ProtocolKind::OpenAiResponses;
    let target = ProtocolKind::AnthropicMessages;
    let source_context = context(source, "source-model", "source-account");
    let target_context = context(target, "target-model", "target-account");
    let mut body = fixture(source).response;
    body["future_response_field"] = serde_json::json!({"semantic": true});

    let converted =
        convert_response_non_stream(source, target, &body, &source_context, &target_context)
            .expect("production response conversion remains availability-first");

    assert_eq!(converted.plan.level(), ConversionLevel::Lossy);
    assert!(converted.plan.report().issues.iter().any(|issue| {
        issue.code == "provider_extension_omitted"
            && issue.path == "$.future_response_field"
            && issue.severity == crate::protocol::conversion::IssueSeverity::Warning
    }));
    assert!(converted.body.get("future_response_field").is_none());
}

#[test]
fn cross_protocol_response_nested_unknown_fields_are_reported_at_their_source_path() {
    let source = ProtocolKind::OpenAiChat;
    let target = ProtocolKind::AnthropicMessages;
    let source_context = context(source, "source-model", "source-account");
    let target_context = context(target, "target-model", "target-account");
    let mut body = fixture(source).response;
    body["choices"][0]["message"]["future_semantic"] =
        serde_json::json!({"media_policy": "preserve"});

    let converted =
        convert_response_non_stream(source, target, &body, &source_context, &target_context)
            .expect("nested response metadata must not discard the usable response");

    assert!(converted.plan.report().issues.iter().any(|issue| {
        issue.code == "provider_extension_omitted"
            && issue.path == "$.choices[0].message.future_semantic"
            && issue.severity == crate::protocol::conversion::IssueSeverity::Warning
    }));
    assert!(converted.body.to_string().contains("assistant"));
}

#[test]
fn cross_protocol_unknown_response_items_are_omitted_with_an_artifact_warning() {
    let source = ProtocolKind::OpenAiResponses;
    let target = ProtocolKind::AnthropicMessages;
    let source_context = context(source, "source-model", "source-account");
    let target_context = context(target, "target-model", "target-account");
    let mut body = fixture(source).response;
    body["output"]
        .as_array_mut()
        .expect("Responses fixture output")
        .push(serde_json::json!({
            "type": "future_media_result",
            "payload": {"url": "provider://opaque"}
        }));

    let converted =
        convert_response_non_stream(source, target, &body, &source_context, &target_context)
            .expect("unknown response item must not replace the remaining response");

    assert!(converted.plan.report().issues.iter().any(|issue| {
        issue.code == "response_artifact_approximated"
            && issue.path.starts_with("$.blocks[")
            && issue.severity == crate::protocol::conversion::IssueSeverity::Warning
    }));
    assert!(!converted.body.to_string().contains("future_media_result"));
}

#[test]
fn cross_protocol_error_envelopes_keep_the_error_and_report_unknown_metadata() {
    let source = ProtocolKind::OpenAiChat;
    let target = ProtocolKind::AnthropicMessages;
    let source_context = context(source, "source-model", "source-account");
    let target_context = context(target, "target-model", "target-account");
    let body = serde_json::json!({
        "error": {
            "message": "temporarily unavailable",
            "type": "service_unavailable",
            "code": "upstream_503",
            "retryable": true,
            "details": {"region": "test"},
            "future_diagnostic": {"trace": "opaque"}
        }
    });

    let converted =
        convert_response_non_stream(source, target, &body, &source_context, &target_context)
            .expect("structured provider errors should remain usable cross-protocol");

    assert_eq!(converted.body["type"], "error");
    assert_eq!(
        converted.body["error"]["message"],
        "temporarily unavailable"
    );
    assert!(converted.plan.report().issues.iter().any(|issue| {
        issue.code == "provider_extension_omitted" && issue.path == "$.error.future_diagnostic"
    }));
    assert!(
        converted
            .plan
            .report()
            .issues
            .iter()
            .any(|issue| issue.code == "response_error_metadata_approximated")
    );
}

#[test]
fn unknown_semantic_blocks_are_preserved_natively_and_logged_when_omitted_cross_protocol() {
    for source in PROTOCOLS {
        let mut body = fixture(source).request;
        match source {
            ProtocolKind::OpenAiResponses => {
                body["input"][0]["content"][0] =
                    serde_json::json!({"type":"future_input","payload":{"x":1}});
            }
            ProtocolKind::OpenAiChat => {
                body["messages"][1]["content"] = serde_json::json!([{
                    "type":"future_content","payload":{"x":1}
                }]);
            }
            ProtocolKind::AnthropicMessages => {
                body["messages"][0]["content"][0] = serde_json::json!({
                    "type":"future_content","payload":{"x":1}
                });
            }
            ProtocolKind::GeminiNative => {
                body["contents"][0]["parts"][0] = serde_json::json!({"futurePart":{"x":1}});
            }
        }
        let source_context = context(source, "source-model", "source-account");
        let native_target = context(source, "target-model", "target-account");
        let native = convert_non_stream(
            source,
            source,
            &body,
            &source_context,
            &native_target,
            &CapabilityProfile::default(),
            ConversionPolicy::Production,
        )
        .unwrap();
        assert!(native.body.to_string().contains("\"x\":1"));

        let target = match source {
            ProtocolKind::OpenAiChat => ProtocolKind::AnthropicMessages,
            _ => ProtocolKind::OpenAiChat,
        };
        let converted = convert_non_stream(
            source,
            target,
            &body,
            &source_context,
            &context(target, "target-model", "target-account"),
            &CapabilityProfile::default(),
            ConversionPolicy::Production,
        )
        .unwrap();
        assert!(
            converted
                .plan
                .report()
                .issues
                .iter()
                .any(|issue| issue.code == "artifact_filtered")
        );
    }
}

#[test]
fn anthropic_deprecated_output_format_and_max_effort_decode_without_loss() {
    let mut body = fixture(ProtocolKind::AnthropicMessages).request;
    body["output_format"] = serde_json::json!({
        "type":"json_schema",
        "name":"answer",
        "schema":{
            "type":"object",
            "properties":{"answer":{"type":"string"}},
            "required":["answer"]
        }
    });
    body["output_config"] = serde_json::json!({"effort":"max"});
    let source_context = context(
        ProtocolKind::AnthropicMessages,
        "source-model",
        "source-account",
    );

    let decoded = decode_request(ProtocolKind::AnthropicMessages, &body, &source_context).unwrap();
    assert_eq!(decoded.reasoning.effort, Some(ReasoningEffort::Max));
    assert!(matches!(
        decoded.response_format,
        ResponseFormat::JsonSchema { ref name, .. } if name == "answer"
    ));
}

#[test]
fn openai_responses_preserves_max_reasoning_effort() {
    let mut body = fixture(ProtocolKind::OpenAiResponses).request;
    body["reasoning"] = serde_json::json!({"effort": "max"});
    let source_context = context(
        ProtocolKind::OpenAiResponses,
        "source-model",
        "source-account",
    );

    let decoded = decode_request(ProtocolKind::OpenAiResponses, &body, &source_context).unwrap();
    assert_eq!(decoded.reasoning.effort, Some(ReasoningEffort::Max));
}

#[test]
fn openai_protocols_encode_max_and_ultra_without_collapsing_them() {
    for (effort, wire_value) in [
        (ReasoningEffort::Max, "max"),
        (ReasoningEffort::Ultra, "ultra"),
    ] {
        let mut request = text_request();
        request.reasoning.mode = ReasoningMode::Enabled;
        request.reasoning.effort = Some(effort);

        let responses = source_body(ProtocolKind::OpenAiResponses, &request);
        assert_eq!(
            responses.pointer("/reasoning/effort"),
            Some(&serde_json::json!(wire_value))
        );
        let chat = source_body(ProtocolKind::OpenAiChat, &request);
        assert_eq!(
            chat.get("reasoning_effort"),
            Some(&serde_json::json!(wire_value))
        );
    }
}

#[test]
fn cross_protocol_reasoning_efforts_use_the_target_protocol_vocabulary() {
    let mut openai = fixture(ProtocolKind::OpenAiChat).request;
    openai["reasoning_effort"] = serde_json::json!("minimal");
    let anthropic = converted_request_body(
        ProtocolKind::OpenAiChat,
        ProtocolKind::AnthropicMessages,
        &openai,
    );
    assert_eq!(
        anthropic.pointer("/output_config/effort"),
        Some(&serde_json::json!("low"))
    );

    openai["reasoning_effort"] = serde_json::json!("ultra");
    let anthropic = converted_request_body(
        ProtocolKind::OpenAiChat,
        ProtocolKind::AnthropicMessages,
        &openai,
    );
    assert_eq!(
        anthropic.pointer("/output_config/effort"),
        Some(&serde_json::json!("max"))
    );
    let gemini = converted_request_body(
        ProtocolKind::OpenAiChat,
        ProtocolKind::GeminiNative,
        &openai,
    );
    assert_eq!(
        gemini.pointer("/generationConfig/thinkingConfig/thinkingLevel"),
        Some(&serde_json::json!("HIGH"))
    );

    let mut anthropic = fixture(ProtocolKind::AnthropicMessages).request;
    anthropic["thinking"] = serde_json::json!({"type": "adaptive"});
    anthropic["output_config"] = serde_json::json!({"effort": "max"});
    let chat = converted_request_body(
        ProtocolKind::AnthropicMessages,
        ProtocolKind::OpenAiChat,
        &anthropic,
    );
    assert_eq!(
        chat.get("reasoning_effort"),
        Some(&serde_json::json!("max"))
    );
    let responses = converted_request_body(
        ProtocolKind::AnthropicMessages,
        ProtocolKind::OpenAiResponses,
        &anthropic,
    );
    assert_eq!(
        responses.pointer("/reasoning/effort"),
        Some(&serde_json::json!("max"))
    );
    let gemini = converted_request_body(
        ProtocolKind::AnthropicMessages,
        ProtocolKind::GeminiNative,
        &anthropic,
    );
    assert_eq!(
        gemini.pointer("/generationConfig/thinkingConfig/thinkingLevel"),
        Some(&serde_json::json!("HIGH"))
    );

    let mut gemini = fixture(ProtocolKind::GeminiNative).request;
    gemini["generationConfig"]["thinkingConfig"] = serde_json::json!({"thinkingLevel": "HIGH"});
    let chat = converted_request_body(
        ProtocolKind::GeminiNative,
        ProtocolKind::OpenAiChat,
        &gemini,
    );
    assert_eq!(
        chat.get("reasoning_effort"),
        Some(&serde_json::json!("high"))
    );
}

#[test]
fn explicit_reasoning_disable_survives_cross_protocol_conversion() {
    let mut responses = fixture(ProtocolKind::OpenAiResponses).request;
    responses["reasoning"] = serde_json::json!({"effort": "none"});

    let chat = converted_request_body(
        ProtocolKind::OpenAiResponses,
        ProtocolKind::OpenAiChat,
        &responses,
    );
    assert_eq!(
        chat.get("reasoning_effort"),
        Some(&serde_json::json!("none"))
    );
    let anthropic = converted_request_body(
        ProtocolKind::OpenAiResponses,
        ProtocolKind::AnthropicMessages,
        &responses,
    );
    assert_eq!(
        anthropic.pointer("/thinking/type"),
        Some(&serde_json::json!("disabled"))
    );
    assert!(anthropic.pointer("/output_config/effort").is_none());
    let gemini = converted_request_body(
        ProtocolKind::OpenAiResponses,
        ProtocolKind::GeminiNative,
        &responses,
    );
    assert_eq!(
        gemini.pointer("/generationConfig/thinkingConfig/thinkingBudget"),
        Some(&serde_json::json!(0))
    );
    assert!(
        gemini
            .pointer("/generationConfig/thinkingConfig/thinkingLevel")
            .is_none()
    );

    let mut anthropic = fixture(ProtocolKind::AnthropicMessages).request;
    anthropic["thinking"] = serde_json::json!({"type": "disabled"});
    anthropic
        .as_object_mut()
        .expect("Anthropic request object")
        .remove("output_config");
    let responses = converted_request_body(
        ProtocolKind::AnthropicMessages,
        ProtocolKind::OpenAiResponses,
        &anthropic,
    );
    assert_eq!(
        responses.pointer("/reasoning/effort"),
        Some(&serde_json::json!("none"))
    );

    let mut gemini = fixture(ProtocolKind::GeminiNative).request;
    gemini["generationConfig"]["thinkingConfig"] = serde_json::json!({"thinkingBudget": 0});
    let chat = converted_request_body(
        ProtocolKind::GeminiNative,
        ProtocolKind::OpenAiChat,
        &gemini,
    );
    assert_eq!(
        chat.get("reasoning_effort"),
        Some(&serde_json::json!("none"))
    );
}

#[test]
fn explicit_reasoning_off_overrides_stale_budget_and_output_effort() {
    for source in PROTOCOLS {
        let mut body = fixture(source).request;
        match source {
            ProtocolKind::OpenAiChat => {
                body["reasoning_effort"] = json!("high");
                body["reasoning"] = json!({"enabled":false,"max_tokens":4096,"summary":"auto"});
            }
            ProtocolKind::OpenAiResponses => {
                body["reasoning"] = json!({"effort":"none","max_tokens":4096,"summary":"auto"});
            }
            ProtocolKind::AnthropicMessages => {
                body["thinking"] = json!({"type":"disabled","budget_tokens":4096});
                body["output_config"] = json!({"effort":"high"});
            }
            ProtocolKind::GeminiNative => {
                body["generationConfig"]["thinkingConfig"] = json!({"thinkingBudget":0});
            }
        }
        for stream in [false, true] {
            body["stream"] = json!(stream);
            for target in PROTOCOLS {
                let converted = converted_request_body(source, target, &body);
                if target == source {
                    assert_eq!(converted, body, "native settings must remain untouched");
                    continue;
                }
                match target {
                    ProtocolKind::OpenAiChat => assert_eq!(converted["reasoning_effort"], "none"),
                    ProtocolKind::OpenAiResponses => {
                        assert_eq!(converted["reasoning"], json!({"effort":"none"}));
                    }
                    ProtocolKind::AnthropicMessages => {
                        assert_eq!(converted["thinking"], json!({"type":"disabled"}));
                        assert!(converted.pointer("/output_config/effort").is_none());
                    }
                    ProtocolKind::GeminiNative => {
                        assert_eq!(
                            converted["generationConfig"]["thinkingConfig"],
                            json!({"thinkingBudget":0})
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn anthropic_effort_without_thinking_reaches_both_openai_protocols() {
    for effort in ["low", "medium", "high", "xhigh", "max"] {
        let body = json!({
            "model":"claude-opus-5-5", "max_tokens":4096,
            "messages":[{"role":"user","content":"Review the patch"}],
            "output_config":{"effort":effort}
        });
        for target in [ProtocolKind::OpenAiChat, ProtocolKind::OpenAiResponses] {
            let converted = converted_request_body(ProtocolKind::AnthropicMessages, target, &body);
            let value = if target == ProtocolKind::OpenAiChat {
                &converted["reasoning_effort"]
            } else {
                &converted["reasoning"]["effort"]
            };
            assert_eq!(value, effort, "target={target:?}");
        }
    }
}

#[test]
fn gemini_conversion_does_not_combine_budget_and_level() {
    for source in [
        ProtocolKind::OpenAiChat,
        ProtocolKind::OpenAiResponses,
        ProtocolKind::AnthropicMessages,
    ] {
        let mut body = fixture(source).request;
        match source {
            ProtocolKind::OpenAiChat => {
                body["reasoning"] = json!({"effort":"high","max_tokens":4096})
            }
            ProtocolKind::OpenAiResponses => {
                body["reasoning"] = json!({"effort":"high","max_tokens":4096})
            }
            ProtocolKind::AnthropicMessages => {
                body["thinking"] = json!({"type":"enabled","budget_tokens":4096});
                body["output_config"] = json!({"effort":"high"});
            }
            _ => unreachable!(),
        }
        let converted = converted_request_body(source, ProtocolKind::GeminiNative, &body);
        assert_eq!(
            converted.pointer("/generationConfig/thinkingConfig/thinkingBudget"),
            Some(&json!(4096))
        );
        assert!(
            converted
                .pointer("/generationConfig/thinkingConfig/thinkingLevel")
                .is_none()
        );
    }
}

#[test]
fn openai_conversion_omits_unsupported_thinking_budget_with_a_warning() {
    let body = json!({"model":"claude-source", "max_tokens":8192,
        "thinking":{"type":"enabled","budget_tokens":4096},
        "output_config":{"effort":"high"},
        "messages":[{"role":"user","content":"Review the code"}]});
    for target in [ProtocolKind::OpenAiChat, ProtocolKind::OpenAiResponses] {
        let converted = convert_non_stream(
            ProtocolKind::AnthropicMessages,
            target,
            &body,
            &context(
                ProtocolKind::AnthropicMessages,
                "claude-source",
                "source-account",
            ),
            &context(target, "gpt-5.6-luna", "target-account"),
            &CapabilityProfile::default(),
            ConversionPolicy::Production,
        )
        .unwrap();
        assert!(
            converted
                .plan
                .report()
                .issues
                .iter()
                .any(|issue| issue.code == "reasoning_budget_omitted")
        );
        assert!(converted.body.pointer("/reasoning/max_tokens").is_none());
        if target == ProtocolKind::OpenAiResponses {
            assert_eq!(converted.body["reasoning"]["effort"], "high");
            assert_eq!(converted.body["max_output_tokens"], 8192);
        } else {
            assert_eq!(converted.body["reasoning_effort"], "high");
            assert_eq!(converted.body["max_tokens"], 8192);
        }
    }
}

#[test]
fn gemini_xhigh_uses_the_target_models_supported_level_across_protocols() {
    for source in [
        ProtocolKind::OpenAiChat,
        ProtocolKind::OpenAiResponses,
        ProtocolKind::AnthropicMessages,
    ] {
        let mut body = fixture(source).request;
        match source {
            ProtocolKind::OpenAiChat => body["reasoning_effort"] = json!("xhigh"),
            ProtocolKind::OpenAiResponses => body["reasoning"] = json!({"effort":"xhigh"}),
            ProtocolKind::AnthropicMessages => body["output_config"] = json!({"effort":"xhigh"}),
            _ => unreachable!(),
        }
        for (model, expected) in [
            ("gemini-4-neon", "XHIGH"),
            ("google/gemini-4-hydrogen", "XHIGH"),
            ("gemini-4-neon-cyber-permissive", "XHIGH"),
            ("gemini-4-carbon", "HIGH"),
            ("gemini-4-argon", "HIGH"),
            ("gemini-4-hydrogen-sonar", "HIGH"),
        ] {
            let result = convert_non_stream(
                source,
                ProtocolKind::GeminiNative,
                &body,
                &context(source, "source-model", "source-account"),
                &context(ProtocolKind::GeminiNative, model, "target-account"),
                &CapabilityProfile::default(),
                ConversionPolicy::Production,
            )
            .unwrap();
            assert_eq!(
                result.body["generationConfig"]["thinkingConfig"]["thinkingLevel"], expected,
                "{source:?} -> {model}"
            );
            let approximated = result
                .plan
                .report()
                .issues
                .iter()
                .any(|issue| issue.code == "reasoning_effort_approximated");
            assert_eq!(approximated, expected == "HIGH", "{source:?} -> {model}");
        }
    }
}

#[test]
fn gemini_thinking_conversion_respects_documented_model_generations() {
    let convert = |model: &str, reasoning: Value| {
        let body = json!({"model":"source-model", "reasoning":reasoning,
            "messages":[{"role":"user","content":"Review this code"}],
            "tools":[{"type":"function","function":{"name":"read_file","parameters":{"type":"object","properties":{}}}}]});
        let converted = convert_non_stream(
            ProtocolKind::OpenAiChat,
            ProtocolKind::GeminiNative,
            &body,
            &context(ProtocolKind::OpenAiChat, "source-model", "source-account"),
            &context(ProtocolKind::GeminiNative, model, "target-account"),
            &CapabilityProfile::default(),
            ConversionPolicy::Production,
        );
        if let Ok(converted) = &converted {
            assert_eq!(
                converted.body["contents"][0]["parts"][0]["text"],
                "Review this code"
            );
            assert_eq!(
                converted.body["tools"][0]["functionDeclarations"][0]["name"],
                "read_file"
            );
        }
        converted
    };
    for model in ["gemini-4-argon", "google/gemini-4.0-argon"] {
        let converted = convert(model, json!({"effort":"high","max_tokens":4096}))
            .unwrap()
            .body;
        assert_eq!(
            converted["generationConfig"]["thinkingConfig"],
            json!({"thinkingLevel":"HIGH"})
        );
        let default = convert(model, json!({"max_tokens":4096})).unwrap();
        assert!(
            default
                .body
                .pointer("/generationConfig/thinkingConfig/thinkingBudget")
                .is_none()
        );
        assert!(
            default
                .body
                .pointer("/generationConfig/thinkingConfig/thinkingLevel")
                .is_none()
        );
        assert!(
            default
                .plan
                .report()
                .issues
                .iter()
                .any(|issue| issue.code == "reasoning_budget_omitted")
        );
        assert_eq!(
            convert(model, json!({"effort":"minimal"})).unwrap().body["generationConfig"]["thinkingConfig"]
                ["thinkingLevel"],
            "LOW"
        );
    }
    for model in ["gemini-3.7-flash", "gemini-3.8-flash"] {
        assert_eq!(
            convert(model, json!({"effort":"minimal"})).unwrap().body["generationConfig"]["thinkingConfig"],
            json!({"thinkingLevel":"LOW"})
        );
    }
    for effort in ["max", "ultra"] {
        let result = convert("gemini-4-neon", json!({"effort":effort})).unwrap();
        assert_eq!(
            result.body["generationConfig"]["thinkingConfig"],
            json!({"thinkingLevel":"XHIGH"})
        );
        assert!(
            result
                .plan
                .report()
                .issues
                .iter()
                .any(|issue| issue.code == "reasoning_effort_approximated")
        );
    }
    for model in [
        "gemini-3-pro-preview",
        "gemini-3.1-pro",
        "gemini-4-argon",
        "gemini-2.5-pro",
    ] {
        let off = convert(model, json!({"enabled":false})).unwrap();
        let expected = if model == "gemini-2.5-pro" {
            json!({"thinkingBudget":128})
        } else {
            json!({"thinkingLevel":"LOW"})
        };
        assert_eq!(off.body["generationConfig"]["thinkingConfig"], expected);
        assert!(
            off.plan
                .report()
                .issues
                .iter()
                .any(|issue| issue.code == "reasoning_disable_approximated")
        );
    }
    for model in [
        "gemini-2.5-pro",
        "gemini-2.5-flash",
        "gemini-2.5-flash-lite",
    ] {
        let effort = convert(model, json!({"effort":"high"})).unwrap();
        assert_eq!(
            effort.body["generationConfig"]["thinkingConfig"],
            json!({"thinkingBudget":-1})
        );
        assert!(
            effort
                .plan
                .report()
                .issues
                .iter()
                .any(|issue| issue.code == "reasoning_effort_approximated")
        );
        assert_eq!(
            convert(model, json!({"enabled":true})).unwrap().body["generationConfig"]["thinkingConfig"],
            json!({"thinkingBudget":-1})
        );
        assert_eq!(
            convert(model, json!({"max_tokens":4096,"effort":"high"}))
                .unwrap()
                .body["generationConfig"]["thinkingConfig"],
            json!({"thinkingBudget":4096})
        );
    }
    assert_eq!(
        convert("gemini-2.5-flash", json!({"enabled":false}))
            .unwrap()
            .body["generationConfig"]["thinkingConfig"],
        json!({"thinkingBudget":0})
    );
    let body = json!({"model":"gemini-4-argon", "contents":[{"role":"user","parts":[{"text":"Review"}]}],
        "generationConfig":{"thinkingConfig":{"thinkingBudget":4096,"vendorOption":"keep"}}});
    assert_eq!(
        converted_request_body(
            ProtocolKind::GeminiNative,
            ProtocolKind::GeminiNative,
            &body
        ),
        body
    );
}

#[test]
fn cross_protocol_gemini_budgets_stay_in_documented_ranges() {
    for source in [
        ProtocolKind::OpenAiChat,
        ProtocolKind::OpenAiResponses,
        ProtocolKind::AnthropicMessages,
    ] {
        for stream in [false, true] {
            for (model, budget, expected) in [
                ("gemini-2.5-pro", 0, 128),
                ("gemini-2.5-pro", 64, 128),
                ("google/gemini-2.5-pro", 65_536, 32_768),
                ("gemini-2.5-flash", 32_768, 24_576),
                ("gemini-2.5-flash-lite", 256, 512),
                ("gemini-2.5-flash-lite", 32_768, 24_576),
                ("gemini-2.5-flash-lite", 0, 0),
                ("gemini-2.5-flash", 0, 0),
                ("gemini-2.5-flash", 4_096, 4_096),
                ("compatible-gemini-model", 65_536, 65_536),
            ] {
                let mut body = fixture(source).request;
                body["stream"] = json!(stream);
                if source == ProtocolKind::AnthropicMessages {
                    body["thinking"] = json!({"type":"enabled","budget_tokens":budget});
                } else {
                    body["reasoning"] = json!({"max_tokens":budget});
                }
                let converted = convert_non_stream(
                    source,
                    ProtocolKind::GeminiNative,
                    &body,
                    &context(source, "source-model", "source-account"),
                    &context(ProtocolKind::GeminiNative, model, "target-account"),
                    &CapabilityProfile::default(),
                    ConversionPolicy::Production,
                )
                .unwrap();
                assert_eq!(
                    converted.body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
                    expected,
                    "{source:?} -> {model} budget={budget}"
                );
                assert_eq!(
                    converted
                        .plan
                        .report()
                        .issues
                        .iter()
                        .any(|issue| issue.code == "reasoning_budget_clamped"),
                    budget != expected
                );
            }
        }
    }
    let native = json!({"model":"gemini-2.5-pro", "contents":[{"role":"user","parts":[{"text":"Review"}]}],
        "generationConfig":{"thinkingConfig":{"thinkingBudget":65536}}});
    assert_eq!(
        converted_request_body(
            ProtocolKind::GeminiNative,
            ProtocolKind::GeminiNative,
            &native
        ),
        native
    );
}

#[test]
fn missing_chat_reasoning_uses_gemini_model_default_but_explicit_disable_does_not() {
    let mut chat = fixture(ProtocolKind::OpenAiChat).request;
    let gemini =
        converted_request_body(ProtocolKind::OpenAiChat, ProtocolKind::GeminiNative, &chat);
    assert!(gemini.pointer("/generationConfig/thinkingConfig").is_none());

    chat["reasoning"] = serde_json::json!({"enabled": false});
    let gemini =
        converted_request_body(ProtocolKind::OpenAiChat, ProtocolKind::GeminiNative, &chat);
    assert_eq!(
        gemini.pointer("/generationConfig/thinkingConfig/thinkingBudget"),
        Some(&serde_json::json!(0))
    );
}

#[test]
fn anthropic_hosted_tool_calls_and_results_keep_portable_semantics_across_protocols() {
    let body = serde_json::json!({
        "model": "claude-source",
        "max_tokens": 128,
        "messages": [
            {"role":"user","content":"Find the release notes."},
            {"role":"assistant","content":[
                {
                    "type":"server_tool_use",
                    "id":"srv_1",
                    "name":"web_search",
                    "input":{"query":"CONST API release notes"},
                    "caller":{"type":"direct"}
                },
                {
                    "type":"web_search_tool_result",
                    "tool_use_id":"srv_1",
                    "content":[{
                        "type":"web_search_result",
                        "title":"Release notes",
                        "url":"https://example.test/releases",
                        "encrypted_content":"provider-bound"
                    }]
                }
            ]}
        ]
    });
    let source = ProtocolKind::AnthropicMessages;
    let source_context = context(source, "claude-source", "source-account");

    for target in PROTOCOLS {
        let target_context = context(target, "target-model", "target-account");
        let converted = convert_non_stream(
            source,
            target,
            &body,
            &source_context,
            &target_context,
            &CapabilityProfile::default(),
            ConversionPolicy::Production,
        )
        .unwrap_or_else(|error| panic!("Anthropic -> {target}: {error}"));
        let decoded = decode_request(target, &converted.body, &target_context)
            .unwrap_or_else(|error| panic!("decode Anthropic -> {target}: {error}"));
        let blocks = decoded
            .turns
            .iter()
            .flat_map(|turn| turn.blocks.iter())
            .collect::<Vec<_>>();

        assert!(
            blocks.iter().any(|block| matches!(
                block,
                ContentBlock::ToolCall(call)
                    if call.id == "srv_1"
                        && call.name == "web_search"
                        && call.arguments.as_ref().and_then(|value| value.get("query"))
                            == Some(&serde_json::json!("CONST API release notes"))
            )),
            "Anthropic -> {target} lost the hosted tool call"
        );
        assert!(
            blocks.iter().any(|block| matches!(
                block,
                ContentBlock::ToolResult(result)
                    if result.call_id == "srv_1"
                        && visible_text(&result.content).contains("Release notes")
                        && visible_text(&result.content).contains("https://example.test/releases")
            )),
            "Anthropic -> {target} lost the hosted tool result"
        );

        if target != source {
            assert!(
                converted
                    .plan
                    .report()
                    .issues
                    .iter()
                    .any(|issue| issue.code == "artifact_filtered")
            );
        }
    }
}

#[test]
fn structured_output_schema_crosses_every_protocol_pair_without_semantic_loss() {
    let mut request = text_request();
    request.response_format = ResponseFormat::JsonSchema {
        name: "answer".to_string(),
        description: Some("A short answer".to_string()),
        schema: serde_json::json!({
            "type":"object",
            "properties":{
                "steps":{
                    "type":"array",
                    "items":{
                        "type":"object",
                        "properties":{
                            "action":{"type":"string","enum":["read","write"]},
                            "payload":{
                                "oneOf":[
                                    {
                                        "type":"object",
                                        "properties":{"path":{"type":"string","minLength":1}},
                                        "required":["path"],
                                        "additionalProperties":false
                                    },
                                    {"type":"array","items":{"type":"integer","minimum":0}}
                                ]
                            }
                        },
                        "required":["action","payload"],
                        "additionalProperties":false
                    }
                }
            },
            "required":["steps"],
            "additionalProperties":false
        }),
        strict: Some(true),
    };

    for source in PROTOCOLS {
        let body = source_body(source, &request);
        let source_context = context(source, "source-model", "source-account");
        for target in PROTOCOLS {
            let target_context = target_context(source, target);
            let converted = convert_non_stream(
                source,
                target,
                &body,
                &source_context,
                &target_context,
                &CapabilityProfile::default(),
                ConversionPolicy::Production,
            )
            .unwrap_or_else(|error| panic!("{source} -> {target}: {error}"));
            let decoded = decode_request(target, &converted.body, &target_context).unwrap();
            let ResponseFormat::JsonSchema {
                name,
                schema,
                strict,
                ..
            } = decoded.response_format
            else {
                panic!("{source} -> {target} lost JSON schema");
            };
            // Gemini and Anthropic accept a schema without a transport-level name.
            let expected_name = match (source, target) {
                (_, ProtocolKind::GeminiNative) => "gemini_response",
                (_, ProtocolKind::AnthropicMessages) => "response",
                (ProtocolKind::GeminiNative, _) => "gemini_response",
                (ProtocolKind::AnthropicMessages, _) => "response",
                _ => "answer",
            };
            assert_eq!(name, expected_name, "{source} -> {target}");
            if target == ProtocolKind::AnthropicMessages {
                let format = &converted.body["output_config"]["format"];
                assert!(format.get("name").is_none() && format.get("description").is_none());
            }
            assert_eq!(schema["required"][0], "steps", "{source} -> {target}");
            assert_eq!(
                schema.pointer("/properties/steps/items/properties/action/enum/1"),
                Some(&serde_json::json!("write")),
                "{source} -> {target}"
            );
            assert_eq!(
                schema.pointer(
                    "/properties/steps/items/properties/payload/oneOf/0/properties/path/minLength"
                ),
                Some(&serde_json::json!(1)),
                "{source} -> {target}"
            );
            assert_eq!(
                schema.pointer("/properties/steps/items/properties/payload/oneOf/1/items/minimum"),
                Some(&serde_json::json!(0)),
                "{source} -> {target}"
            );
            // Gemini enforces responseJsonSchema directly and has no separate wire-level
            // name/strict flags to reconstruct on decode.
            if target == ProtocolKind::GeminiNative {
                assert_eq!(strict, None, "{source} -> {target}");
            } else if source != ProtocolKind::GeminiNative {
                assert_eq!(strict, Some(true), "{source} -> {target}");
            }
        }
    }
}

#[test]
fn deep_tool_schemas_arguments_and_results_cross_all_sixteen_pairs() {
    let schema = serde_json::json!({
        "type":"object",
        "properties":{
            "task":{
                "type":"object",
                "properties":{
                    "steps":{
                        "type":"array",
                        "items":{
                            "type":"object",
                            "properties":{
                                "action":{"type":"string"},
                                "payload":{
                                    "oneOf":[
                                        {"type":"object","additionalProperties":{"type":"string"}},
                                        {"type":"array","items":{"type":"integer"}}
                                    ]
                                }
                            },
                            "required":["action","payload"]
                        }
                    }
                },
                "required":["steps"]
            }
        },
        "required":["task"],
        "additionalProperties":false
    });
    let arguments = serde_json::json!({
        "task":{
            "steps":[
                {"action":"read","payload":{"path":"README.md","encoding":"utf-8"}},
                {"action":"write","payload":[1,2,3]}
            ]
        }
    });
    let mut request = text_request();
    request.tools.push(ToolDefinition::Function(FunctionTool {
        name: "run_steps".to_string(),
        description: Some("Execute nested steps".to_string()),
        input_schema: schema,
        strict: Some(true),
        cache_policy: None,
        defer_loading: None,
        allowed_callers: Vec::new(),
        input_examples: Vec::new(),
        eager_input_streaming: None,
    }));
    request.turns.push(Turn {
        id: None,
        role: TurnRole::Assistant,
        blocks: vec![ContentBlock::ToolCall(ToolCall::function(
            "call-deep",
            "run_steps",
            arguments.clone(),
        ))],
        status: Some(ItemStatus::Completed),
    });
    request.turns.push(Turn {
        id: None,
        role: TurnRole::User,
        blocks: vec![ContentBlock::ToolResult(ToolResult {
            call_id: "call-deep".to_string(),
            name: Some("run_steps".to_string()),
            content: vec![ContentBlock::Text(TextBlock::new(
                r#"{"ok":true,"written":[1,2,3]}"#,
            ))],
            status: ItemStatus::Completed,
            is_error: false,
            metadata: BlockMetadata::default(),
        })],
        status: Some(ItemStatus::Completed),
    });

    for source in PROTOCOLS {
        let body = source_body(source, &request);
        let source_context = context(source, "source-model", "source-account");
        for target in PROTOCOLS {
            let target_context = target_context(source, target);
            let converted = convert_non_stream(
                source,
                target,
                &body,
                &source_context,
                &target_context,
                &CapabilityProfile::default(),
                ConversionPolicy::Production,
            )
            .unwrap_or_else(|error| panic!("{source} -> {target}: {error}"));
            let decoded = decode_request(target, &converted.body, &target_context).unwrap();
            let ToolDefinition::Function(tool) = &decoded.tools[0] else {
                panic!("{source} -> {target} lost function tool");
            };
            assert_eq!(
                tool.input_schema.pointer(
                    "/properties/task/properties/steps/items/properties/payload/oneOf/0/additionalProperties/type"
                ),
                Some(&serde_json::json!("string")),
                "{source} -> {target}"
            );
            let call = decoded
                .turns
                .iter()
                .flat_map(|turn| &turn.blocks)
                .find_map(|block| match block {
                    ContentBlock::ToolCall(call) => Some(call),
                    _ => None,
                })
                .expect("deep tool call");
            assert_eq!(
                call.arguments.as_ref(),
                Some(&arguments),
                "{source} -> {target}"
            );
            assert!(decoded.turns.iter().flat_map(|turn| &turn.blocks).any(|block| {
                matches!(block, ContentBlock::ToolResult(result) if visible_text(&result.content).contains("written"))
            }));
        }
    }
}

#[test]
fn nested_future_fields_are_native_passthrough_and_cross_protocol_diagnostics() {
    let source = ProtocolKind::OpenAiChat;
    let mut body = fixture(source).request;
    body["messages"][1]["content"] = serde_json::json!([{
        "type":"text",
        "text":"Read README.md",
        "future_metadata":{"trace":{"levels":[{"depth":1},{"depth":2}]}}
    }]);
    let source_context = context(source, "source-model", "source-account");
    let native = convert_non_stream(
        source,
        source,
        &body,
        &source_context,
        &source_context,
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .unwrap();
    assert_eq!(
        native
            .body
            .pointer("/messages/1/content/0/future_metadata/trace/levels/1/depth"),
        Some(&serde_json::json!(2))
    );

    let decoded_source = decode_request(source, &body, &source_context).unwrap();
    let extension = decoded_source
        .extensions
        .iter()
        .find(|extension| {
            extension.nested_path() == Some("$.messages[1].content[0].future_metadata")
        })
        .expect("nested future field");
    assert_eq!(extension.value["trace"]["levels"][1]["depth"], 2);

    let target = ProtocolKind::AnthropicMessages;
    let target_context = target_context(source, target);
    let converted = convert_non_stream(
        source,
        target,
        &body,
        &source_context,
        &target_context,
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .unwrap();
    assert_eq!(converted.plan.level(), ConversionLevel::Lossy);
    assert!(converted.plan.report().issues.iter().any(|issue| {
        issue.code == "provider_extension_omitted"
            && issue.path == "$.messages[1].content[0].future_metadata"
    }));
    assert!(
        !serde_json::to_string(&converted.body)
            .unwrap()
            .contains("future_metadata")
    );
}

#[test]
fn gemini_advisory_extensions_are_omitted_but_context_references_still_block() {
    let source = ProtocolKind::GeminiNative;
    let target = ProtocolKind::OpenAiChat;
    let source_context = context(source, "source-model", "source-account");
    let target_context = target_context(source, target);
    let mut body = fixture(source).request;
    body["safetySettings"] = serde_json::json!([{
        "category":"HARM_CATEGORY_DANGEROUS_CONTENT",
        "threshold":"BLOCK_ONLY_HIGH"
    }]);
    body["labels"] = serde_json::json!({"test":"advisory"});
    body["generationConfig"]["thinkingConfig"] = serde_json::json!({
        "thinkingBudget": 256,
        "futureThinkingOption": {"mode":"balanced"}
    });

    let converted = convert_non_stream(
        source,
        target,
        &body,
        &source_context,
        &target_context,
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .expect("advisory Gemini extensions should not make a request unusable");
    assert_eq!(converted.plan.level(), ConversionLevel::Lossy);
    assert!(
        converted
            .plan
            .report()
            .issues
            .iter()
            .filter(|issue| issue.code == "provider_extension_omitted")
            .count()
            >= 3
    );

    body["cachedContent"] = serde_json::json!("cachedContents/context-1");
    let error = convert_non_stream(
        source,
        target,
        &body,
        &source_context,
        &target_context,
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .expect_err("referenced cached context cannot be discarded in production");
    assert!(
        error
            .report()
            .unwrap()
            .issues
            .iter()
            .any(|issue| issue.code == "provider_extension_not_portable"
                && issue.path == "$.cachedContent")
    );
}

#[test]
fn output_verbosity_maps_between_openai_protocols_and_is_safely_omitted_elsewhere() {
    let sources = [ProtocolKind::OpenAiChat, ProtocolKind::OpenAiResponses];
    let mut request = text_request();
    request.generation.verbosity = Some(OutputVerbosity::High);

    for source in sources {
        let body = source_body(source, &request);
        let source_context = context(source, "source-model", "source-account");
        for target in PROTOCOLS {
            let target_context = target_context(source, target);
            let converted = convert_non_stream(
                source,
                target,
                &body,
                &source_context,
                &target_context,
                &CapabilityProfile::default(),
                ConversionPolicy::Production,
            )
            .unwrap_or_else(|error| panic!("{source} -> {target}: {error}"));
            let decoded = decode_request(target, &converted.body, &target_context).unwrap();
            if matches!(
                target,
                ProtocolKind::OpenAiChat | ProtocolKind::OpenAiResponses
            ) {
                assert_eq!(
                    decoded.generation.verbosity,
                    Some(OutputVerbosity::High),
                    "{source} -> {target}"
                );
            } else {
                assert_eq!(decoded.generation.verbosity, None, "{source} -> {target}");
                assert!(converted.plan.report().issues.iter().any(|issue| {
                    issue.code == "unsupported_feature_omitted"
                        && issue.feature == Some(Feature::OutputVerbosity)
                }));
            }
        }
    }
}

#[test]
fn prompt_cache_options_map_between_openai_protocols_and_are_safely_omitted_elsewhere() {
    let source = ProtocolKind::OpenAiResponses;
    let mut request = text_request();
    request.metadata.prompt_cache.key = Some("session-cache-key".to_string());
    let body = source_body(source, &request);
    let source_context = context(source, "source-model", "source-account");

    for target in PROTOCOLS {
        let target_context = target_context(source, target);
        let converted = convert_non_stream(
            source,
            target,
            &body,
            &source_context,
            &target_context,
            &CapabilityProfile::default(),
            ConversionPolicy::Production,
        )
        .unwrap_or_else(|error| panic!("{source} -> {target}: {error}"));
        let decoded = decode_request(target, &converted.body, &target_context).unwrap();
        if matches!(
            target,
            ProtocolKind::OpenAiChat | ProtocolKind::OpenAiResponses
        ) {
            assert_eq!(
                decoded.metadata.prompt_cache.key.as_deref(),
                Some("session-cache-key"),
                "{source} -> {target}"
            );
        } else {
            assert_eq!(
                decoded.metadata.prompt_cache.key, None,
                "{source} -> {target}"
            );
            assert!(converted.plan.report().issues.iter().any(|issue| {
                issue.code == "unsupported_feature_omitted"
                    && issue.feature == Some(Feature::PromptCacheOptions)
            }));
        }
    }
}

#[test]
fn gemini_thought_signature_maps_through_openai_compatibility_shape() {
    let source = ProtocolKind::OpenAiChat;
    let target = ProtocolKind::GeminiNative;
    let mut body = fixture(source).request;
    body["messages"][2]["tool_calls"][0]["extra_content"] =
        serde_json::json!({"google":{"thought_signature":"signature-1"}});
    let google_context = AdapterContext {
        dialect: ProviderDialect::Compatible {
            provider: "google".to_string(),
        },
        issuer: IssuerIdentity {
            provider: "google".to_string(),
            endpoint_fingerprint: "google-endpoint".to_string(),
            account_fingerprint: Some("google-account".to_string()),
            model_family: Some("source-model".to_string()),
        },
    };
    let converted = convert_non_stream(
        source,
        target,
        &body,
        &google_context,
        &google_context,
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .unwrap();
    assert!(
        serde_json::to_string(&converted.body)
            .unwrap()
            .contains("signature-1")
    );
    let decoded = decode_request(target, &converted.body, &google_context).unwrap();
    assert!(decoded.turns.iter().flat_map(|turn| &turn.blocks).any(|block| {
        matches!(block, ContentBlock::ToolCall(call) if call.artifacts.iter().any(|artifact| artifact.kind == ArtifactKind::GeminiThoughtSignature && artifact.payload == "signature-1"))
    }));
}

fn continuation_source_response(protocol: ProtocolKind) -> Value {
    match protocol {
        ProtocolKind::OpenAiResponses => json!({
            "id":"resp-state","object":"response","status":"completed","model":"source-model",
            "output":[
                {"type":"reasoning","id":"rs-state","status":"completed","summary":[],"encrypted_content":"openai-state"},
                {"type":"function_call","id":"fc-state","status":"completed","call_id":"call-state","name":"read_file","arguments":"{\"path\":\"README.md\"}"}
            ],
            "usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}
        }),
        ProtocolKind::AnthropicMessages => json!({
            "id":"msg-state","type":"message","role":"assistant","model":"source-model",
            "content":[
                {"type":"thinking","thinking":"check the file","signature":"anthropic-state"},
                {"type":"tool_use","id":"call-state","name":"read_file","input":{"path":"README.md"}}
            ],
            "stop_reason":"tool_use","usage":{"input_tokens":1,"output_tokens":1}
        }),
        ProtocolKind::GeminiNative => json!({
            "responseId":"gemini-state","modelVersion":"source-model",
            "candidates":[{"content":{"role":"model","parts":[{
                "thoughtSignature":"gemini-state",
                "functionCall":{"id":"call-state","name":"read_file","args":{"path":"README.md"}}
            }]},"finishReason":"STOP"}],
            "usageMetadata":{"promptTokenCount":1,"candidatesTokenCount":1,"totalTokenCount":2}
        }),
        ProtocolKind::OpenAiChat => unreachable!("Chat is a carrier target, not an opaque source"),
    }
}

fn next_request_from_converted_response(protocol: ProtocolKind, response: &Value) -> Value {
    match protocol {
        ProtocolKind::OpenAiResponses => {
            let mut input = response["output"]
                .as_array()
                .cloned()
                .expect("Responses output");
            input.push(json!({
                "type":"function_call_output","call_id":"call-state","output":"file contents"
            }));
            json!({"model":"client-model","input":input})
        }
        ProtocolKind::OpenAiChat => json!({
            "model":"client-model",
            "messages":[
                response["choices"][0]["message"].clone(),
                {"role":"tool","tool_call_id":"call-state","name":"read_file","content":"file contents"}
            ]
        }),
        ProtocolKind::AnthropicMessages => json!({
            "model":"client-model","max_tokens":64,
            "messages":[
                {"role":"assistant","content":response["content"].clone()},
                {"role":"user","content":[{
                    "type":"tool_result","tool_use_id":"call-state","content":"file contents"
                }]}
            ]
        }),
        ProtocolKind::GeminiNative => json!({
            "model":"client-model",
            "contents":[
                {"role":"model","parts":response["candidates"][0]["content"]["parts"].clone()},
                {"role":"user","parts":[{"functionResponse":{
                    "id":"call-state","name":"read_file","response":{"output":"file contents"}
                }}]}
            ]
        }),
    }
}

fn assert_original_continuation_reaches_origin(protocol: ProtocolKind, request: &Value) {
    match protocol {
        ProtocolKind::OpenAiResponses => {
            assert!(
                request["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|item| item["type"] == "reasoning"
                        && item["encrypted_content"] == "openai-state")
            )
        }
        ProtocolKind::AnthropicMessages => assert!(request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|message| message["content"].as_array().into_iter().flatten())
            .any(|block| block["type"] == "thinking" && block["signature"] == "anthropic-state")),
        ProtocolKind::GeminiNative => assert!(
            request["contents"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|content| content["parts"].as_array().into_iter().flatten())
                .any(|part| part.get("functionCall").is_some()
                    && part["thoughtSignature"] == "gemini-state")
        ),
        ProtocolKind::OpenAiChat => unreachable!(),
    }
    assert!(
        !serde_json::to_string(request)
            .unwrap()
            .contains("const-api-continuation-v1:")
    );
}

#[test]
fn opaque_continuation_round_trips_through_every_foreign_client_protocol() {
    for origin in [
        ProtocolKind::OpenAiResponses,
        ProtocolKind::AnthropicMessages,
        ProtocolKind::GeminiNative,
    ] {
        let origin_context = context(origin, "source-model", "source-account");
        for client in PROTOCOLS.into_iter().filter(|client| *client != origin) {
            let client_context = context(client, "client-model", "client-account");
            let response = convert_response_non_stream(
                origin,
                client,
                &continuation_source_response(origin),
                &origin_context,
                &client_context,
            )
            .unwrap_or_else(|error| panic!("{origin} -> {client} response: {error}"));
            let next_request = next_request_from_converted_response(client, &response.body);
            let restored = convert_non_stream(
                client,
                origin,
                &next_request,
                &client_context,
                &origin_context,
                &CapabilityProfile::default(),
                ConversionPolicy::Production,
            )
            .unwrap_or_else(|error| panic!("{client} -> {origin} continuation: {error}"));
            assert_original_continuation_reaches_origin(origin, &restored.body);
        }
    }
}

#[test]
fn anthropic_redacted_thinking_round_trips_through_every_foreign_client_protocol() {
    let origin = ProtocolKind::AnthropicMessages;
    let origin_context = context(origin, "source-model", "source-account");
    let source = json!({
        "id":"msg-redacted","type":"message","role":"assistant","model":"source-model",
        "content":[
            {"type":"redacted_thinking","data":"anthropic-redacted-state"},
            {"type":"tool_use","id":"call-state","name":"read_file","input":{"path":"README.md"}}
        ],
        "stop_reason":"tool_use","usage":{"input_tokens":1,"output_tokens":1}
    });

    for client in PROTOCOLS.into_iter().filter(|client| *client != origin) {
        let client_context = context(client, "client-model", "client-account");
        let response =
            convert_response_non_stream(origin, client, &source, &origin_context, &client_context)
                .unwrap_or_else(|error| panic!("Anthropic redacted -> {client} response: {error}"));
        let next_request = next_request_from_converted_response(client, &response.body);
        let restored = convert_non_stream(
            client,
            origin,
            &next_request,
            &client_context,
            &origin_context,
            &CapabilityProfile::default(),
            ConversionPolicy::Production,
        )
        .unwrap_or_else(|error| panic!("{client} -> Anthropic redacted continuation: {error}"));
        assert!(
            restored.body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|message| message["content"].as_array().into_iter().flatten())
                .any(|block| block["type"] == "redacted_thinking"
                    && block["data"] == "anthropic-redacted-state"),
            "{client}: {}",
            restored.body
        );
        assert!(
            !serde_json::to_string(&restored.body)
                .unwrap()
                .contains("const-api-continuation-v1:")
        );
    }
}

#[test]
fn response_bridge_continuation_is_bound_to_protocol_and_upstream_model() {
    let source_context = AdapterContext::runtime(
        "response:gemini_native",
        "response-upstream",
        None,
        "source-model",
    );
    let client_context = context(
        ProtocolKind::OpenAiResponses,
        "client-model",
        "client-account",
    );
    let response = convert_response_non_stream(
        ProtocolKind::GeminiNative,
        ProtocolKind::OpenAiResponses,
        &continuation_source_response(ProtocolKind::GeminiNative),
        &source_context,
        &client_context,
    )
    .unwrap();
    let next_request =
        next_request_from_converted_response(ProtocolKind::OpenAiResponses, &response.body);
    let responses_target = AdapterContext::runtime(
        "channel:openai_responses",
        "runtime-target:openai_responses",
        None,
        "gpt-target",
    );
    let rerouted = convert_non_stream(
        ProtocolKind::OpenAiResponses,
        ProtocolKind::OpenAiResponses,
        &next_request,
        &client_context,
        &responses_target,
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .unwrap();
    let rerouted_text = serde_json::to_string(&rerouted.body).unwrap();
    assert!(!rerouted_text.contains("const-api-continuation-v1:"));
    assert!(rerouted_text.contains("call-state"));

    let same_model_context = AdapterContext::runtime(
        "channel:gemini_native",
        "runtime-target:gemini_native",
        None,
        "source-model",
    );
    let restored = convert_non_stream(
        ProtocolKind::OpenAiResponses,
        ProtocolKind::GeminiNative,
        &next_request,
        &client_context,
        &same_model_context,
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .unwrap();
    assert_original_continuation_reaches_origin(ProtocolKind::GeminiNative, &restored.body);

    let switched_model_context = AdapterContext::runtime(
        "channel:gemini_native",
        "runtime-target:gemini_native",
        None,
        "different-model",
    );
    let switched = convert_non_stream(
        ProtocolKind::OpenAiResponses,
        ProtocolKind::GeminiNative,
        &next_request,
        &client_context,
        &switched_model_context,
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .unwrap();
    let function_part = switched.body["contents"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|content| content["parts"].as_array().into_iter().flatten())
        .find(|part| part.get("functionCall").is_some())
        .unwrap();
    assert_eq!(
        function_part["thoughtSignature"],
        "skip_thought_signature_validator"
    );
    assert_ne!(function_part["thoughtSignature"], "gemini-state");
}

#[test]
fn gemini_text_signature_round_trips_through_every_foreign_client_protocol() {
    let gemini_context = context(
        ProtocolKind::GeminiNative,
        "gemini-3.6-flash",
        "google-account",
    );
    let source = json!({
        "responseId":"gemini-text-state","modelVersion":"gemini-3.6-flash",
        "candidates":[{"content":{"role":"model","parts":[{
            "text":"answer","thoughtSignature":"gemini-text-signature"
        }]} ,"finishReason":"STOP"}],
        "usageMetadata":{"promptTokenCount":1,"candidatesTokenCount":1,"totalTokenCount":2}
    });

    for client in [
        ProtocolKind::OpenAiResponses,
        ProtocolKind::OpenAiChat,
        ProtocolKind::AnthropicMessages,
    ] {
        let client_context = context(client, "client-model", "client-account");
        let response = convert_response_non_stream(
            ProtocolKind::GeminiNative,
            client,
            &source,
            &gemini_context,
            &client_context,
        )
        .unwrap_or_else(|error| panic!("Gemini -> {client} response: {error}"));
        let next_request = match client {
            ProtocolKind::OpenAiResponses => json!({
                "model":"client-model",
                "input":response.body["output"].as_array().unwrap().iter().cloned()
                    .chain(std::iter::once(json!({"role":"user","content":"continue"})))
                    .collect::<Vec<_>>()
            }),
            ProtocolKind::OpenAiChat => json!({
                "model":"client-model",
                "messages":[
                    response.body["choices"][0]["message"].clone(),
                    {"role":"user","content":"continue"}
                ]
            }),
            ProtocolKind::AnthropicMessages => json!({
                "model":"client-model","max_tokens":64,
                "messages":[
                    {"role":"assistant","content":response.body["content"].clone()},
                    {"role":"user","content":"continue"}
                ]
            }),
            ProtocolKind::GeminiNative => unreachable!(),
        };
        let restored = convert_non_stream(
            client,
            ProtocolKind::GeminiNative,
            &next_request,
            &client_context,
            &gemini_context,
            &CapabilityProfile::default(),
            ConversionPolicy::Production,
        )
        .unwrap_or_else(|error| panic!("{client} -> Gemini continuation: {error}"));
        let text_part = restored.body["contents"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|content| content["parts"].as_array().into_iter().flatten())
            .find(|part| part["text"] == "answer")
            .unwrap_or_else(|| panic!("{client} restored text part"));
        assert_eq!(
            text_part["thoughtSignature"], "gemini-text-signature",
            "{client}"
        );
        assert!(
            !serde_json::to_string(&restored.body)
                .unwrap()
                .contains("const-api-continuation-v1:"),
            "{client} carrier leaked upstream"
        );
    }
}

#[test]
fn gemini_external_tool_history_gets_one_bypass_signature_per_parallel_step() {
    let body = json!({
        "model":"client-model",
        "input":[
            {"role":"user","content":"Run both tools."},
            {"type":"function_call","call_id":"call-a","name":"first","arguments":"{}"},
            {"type":"function_call","call_id":"call-b","name":"second","arguments":"{}"},
            {"type":"function_call_output","call_id":"call-a","output":"a"},
            {"type":"function_call_output","call_id":"call-b","output":"b"}
        ]
    });
    let converted = convert_non_stream(
        ProtocolKind::OpenAiResponses,
        ProtocolKind::GeminiNative,
        &body,
        &context(
            ProtocolKind::OpenAiResponses,
            "client-model",
            "client-account",
        ),
        &context(
            ProtocolKind::GeminiNative,
            "gemini-3.6-flash",
            "target-account",
        ),
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .unwrap();
    let calls = converted.body["contents"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|content| content["parts"].as_array().into_iter().flatten())
        .filter(|part| part.get("functionCall").is_some())
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls[0]["thoughtSignature"],
        "skip_thought_signature_validator"
    );
    assert!(calls[1].get("thoughtSignature").is_none());
    let results = converted.body["contents"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|content| content["parts"].as_array().into_iter().flatten())
        .filter_map(|part| part.get("functionResponse"))
        .collect::<Vec<_>>();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["name"], "first");
    assert_eq!(results[1]["name"], "second");
}

#[test]
fn media_matrix_preserves_supported_classes_and_blocks_unsupported_targets() {
    let cases = [
        (
            Feature::ImageInput,
            ContentBlock::Image(MediaBlock {
                source: MediaSource::InlineBase64 {
                    media_type: "image/png".to_string(),
                    data: "AA==".to_string(),
                },
                detail: None,
                metadata: BlockMetadata::default(),
            }),
            vec![
                ProtocolKind::OpenAiResponses,
                ProtocolKind::OpenAiChat,
                ProtocolKind::AnthropicMessages,
                ProtocolKind::GeminiNative,
            ],
        ),
        (
            Feature::AudioInput,
            ContentBlock::Audio(MediaBlock {
                source: MediaSource::InlineBase64 {
                    media_type: "audio/wav".to_string(),
                    data: "AA==".to_string(),
                },
                detail: None,
                metadata: BlockMetadata::default(),
            }),
            vec![ProtocolKind::OpenAiChat, ProtocolKind::GeminiNative],
        ),
        (
            Feature::VideoInput,
            ContentBlock::Video(MediaBlock {
                source: MediaSource::InlineBase64 {
                    media_type: "video/mp4".to_string(),
                    data: "AA==".to_string(),
                },
                detail: None,
                metadata: BlockMetadata::default(),
            }),
            vec![ProtocolKind::GeminiNative],
        ),
        (
            Feature::FileInput,
            ContentBlock::File(FileBlock {
                source: MediaSource::InlineBase64 {
                    media_type: "application/pdf".to_string(),
                    data: "AA==".to_string(),
                },
                filename: Some("sample.pdf".to_string()),
                metadata: BlockMetadata::default(),
            }),
            vec![
                ProtocolKind::OpenAiResponses,
                ProtocolKind::AnthropicMessages,
                ProtocolKind::GeminiNative,
            ],
        ),
    ];

    for (feature, block, sources) in cases {
        for source in sources {
            let mut request = text_request();
            request.turns[0].blocks.push(block.clone());
            let body = source_body(source, &request);
            let source_context = context(source, "source-model", "source-account");
            for target in PROTOCOLS {
                let target_context = target_context(source, target);
                let result = convert_non_stream(
                    source,
                    target,
                    &body,
                    &source_context,
                    &target_context,
                    &CapabilityProfile::default(),
                    ConversionPolicy::Production,
                );
                if protocol_wire_supports(target, feature) {
                    let converted =
                        result.unwrap_or_else(|error| panic!("{source} -> {target}: {error}"));
                    let decoded = decode_request(target, &converted.body, &target_context).unwrap();
                    assert!(
                        decoded.turns[0]
                            .blocks
                            .iter()
                            .any(|candidate| std::mem::discriminant(candidate)
                                == std::mem::discriminant(&block)),
                        "{source} -> {target} lost {feature:?}"
                    );
                } else {
                    assert_unsupported_feature(
                        &result.expect_err("unsupported media must be blocked"),
                        feature,
                        source,
                        target,
                    );
                }
            }
        }
    }
}

#[test]
fn anthropic_cache_control_is_preserved_or_safely_omitted() {
    let source = ProtocolKind::AnthropicMessages;
    let mut request = text_request();
    let ContentBlock::Text(text) = &mut request.turns[0].blocks[0] else {
        unreachable!()
    };
    text.metadata.cache_policy = Some(CachePolicy::Ephemeral5m);
    let body = source_body(source, &request);
    let source_context = context(source, "source-model", "source-account");

    for target in PROTOCOLS {
        let target_context = target_context(source, target);
        let result = convert_non_stream(
            source,
            target,
            &body,
            &source_context,
            &target_context,
            &CapabilityProfile::default(),
            ConversionPolicy::Production,
        );
        if protocol_wire_supports(target, Feature::CacheControl) {
            let converted = result.unwrap_or_else(|error| panic!("{target}: {error}"));
            let decoded = decode_request(target, &converted.body, &target_context).unwrap();
            let ContentBlock::Text(text) = &decoded.turns[0].blocks[0] else {
                panic!("{target} text block");
            };
            assert_eq!(
                text.metadata.cache_policy,
                Some(CachePolicy::Ephemeral5m),
                "Anthropic -> {target}"
            );
        } else {
            let converted = result.unwrap_or_else(|error| panic!("{target}: {error}"));
            let decoded = decode_request(target, &converted.body, &target_context).unwrap();
            let ContentBlock::Text(text) = &decoded.turns[0].blocks[0] else {
                panic!("{target} text block");
            };
            assert_eq!(text.metadata.cache_policy, None, "Anthropic -> {target}");
            assert!(converted.plan.report().issues.iter().any(|issue| {
                issue.code == "unsupported_feature_omitted"
                    && issue.feature == Some(Feature::CacheControl)
                    && issue.summary.contains("CacheControl")
                    && issue.summary.contains(target.as_str())
            }));
        }
    }
}

#[test]
fn refusal_and_content_filter_status_cross_every_response_target() {
    for source in PROTOCOLS {
        let source_context = context(source, "source-model", "source-account");
        for target in PROTOCOLS {
            let target_context = target_context(source, target);
            let request = convert_non_stream(
                source,
                target,
                &fixture(source).request,
                &source_context,
                &target_context,
                &CapabilityProfile::default(),
                ConversionPolicy::Production,
            )
            .unwrap();
            let mut response =
                decode_response(source, &fixture(source).response, &source_context).unwrap();
            response.blocks = vec![ContentBlock::Refusal(RefusalBlock::new("Request blocked"))];
            response.status = ResponseStatus::Refused;
            response.finish.reason = FinishReason::ContentFilter;
            response.finish.original_reason = Some("policy".to_string());
            let encoded = encode_response(target, &response, &request.plan, &target_context)
                .unwrap_or_else(|error| panic!("{source} -> {target}: {error}"));
            let decoded = decode_response(target, &encoded, &target_context).unwrap();
            assert_eq!(
                decoded.status,
                ResponseStatus::Refused,
                "{source} -> {target}"
            );
            assert!(
                matches!(
                    decoded.finish.reason,
                    FinishReason::ContentFilter | FinishReason::Refusal
                ),
                "{source} -> {target}: {:?}",
                decoded.finish.reason
            );
            assert_eq!(
                visible_text(&decoded.blocks),
                "Request blocked",
                "{source} -> {target}"
            );
        }
    }
}

#[test]
fn unsigned_reasoning_history_is_omitted_across_protocols_without_losing_visible_content() {
    let source = ProtocolKind::OpenAiChat;
    let mut request = text_request();
    request.turns.push(Turn {
        id: None,
        role: TurnRole::Assistant,
        blocks: vec![
            ContentBlock::Reasoning(ReasoningBlock {
                text: Some("Check the constraints.".to_string()),
                summary: Vec::new(),
                artifacts: Vec::new(),
                encrypted: false,
                metadata: BlockMetadata::default(),
            }),
            ContentBlock::Text(TextBlock::new("Visible answer.")),
        ],
        status: None,
    });
    let body = source_body(source, &request);
    let source_context = context(source, "source-model", "source-account");

    for target in PROTOCOLS {
        let target_context = target_context(source, target);
        let result = convert_non_stream(
            source,
            target,
            &body,
            &source_context,
            &target_context,
            &CapabilityProfile::default(),
            ConversionPolicy::Production,
        );
        let converted = result.unwrap_or_else(|error| panic!("{source} -> {target}: {error}"));
        let decoded = decode_request(target, &converted.body, &target_context).unwrap();
        assert!(
            visible_text(
                &decoded
                    .turns
                    .iter()
                    .flat_map(|turn| turn.blocks.clone())
                    .collect::<Vec<_>>()
            )
            .contains("Visible answer.")
        );
        if target == source {
            assert!(decoded.turns.iter().flat_map(|turn| &turn.blocks).any(|block| {
                matches!(block, ContentBlock::Reasoning(reasoning) if reasoning.text.as_deref() == Some("Check the constraints."))
            }));
        } else {
            assert!(
                !decoded
                    .turns
                    .iter()
                    .flat_map(|turn| &turn.blocks)
                    .any(|block| matches!(block, ContentBlock::Reasoning(_)))
            );
            assert!(converted.plan.report().issues.iter().any(|issue| {
                issue.code == "reasoning_history_omitted"
                    && issue.feature == Some(Feature::Reasoning)
            }));
        }
    }
}

#[test]
fn responses_standalone_outputs_preserve_context_and_real_tool_pairs_for_all_targets() {
    let source = ProtocolKind::OpenAiResponses;
    for stream in [false, true] {
        let body = json!({
            "model":"source-model", "stream":stream,
            "tools":[responses_function("lookup")],
            "input":[
                {"role":"user","content":"Look up the page."},
                {"type":"function_call","call_id":"call_lookup","name":"lookup","arguments":"{\"query\":\"page\"}"},
                {"type":"function_call_output","call_id":"call_lookup","output":"Lookup complete."},
                {"type":"function_call_output","id":"notification_open","name":"codex_apps_open_page",
                    "namespace":"pages","output":"Page opened.","future_metadata":{"keep":true}},
                {"type":"function_call_output","call_id":null,"name":"codex_apps_selected_page_part_1_of_1",
                    "output":[{"type":"input_text","text":"Selected page content."},
                        {"type":"input_image","image_url":"data:image/png;base64,aGk="}]},
                {"role":"user","content":"Review this page."}
            ]
        });
        for target in PROTOCOLS {
            let target_context = target_context(source, target);
            let converted = convert_non_stream(
                source,
                target,
                &body,
                &context(source, "source-model", "source-account"),
                &target_context,
                &CapabilityProfile::default(),
                ConversionPolicy::Production,
            )
            .unwrap_or_else(|error| {
                panic!("standalone output -> {target}, stream={stream}: {error}")
            });
            if target == source {
                assert_eq!(converted.body, body);
                assert!(converted.plan.repairs().is_empty());
                continue;
            }
            assert_eq!(
                converted
                    .plan
                    .repairs()
                    .iter()
                    .filter(|repair| repair.code == "standalone_tool_output_projected")
                    .count(),
                2,
            );
            let decoded = decode_request(target, &converted.body, &target_context).unwrap();
            let blocks = decoded
                .turns
                .iter()
                .flat_map(|turn| &turn.blocks)
                .collect::<Vec<_>>();
            let calls = blocks
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolCall(call) => Some(call),
                    _ => None,
                })
                .collect::<Vec<_>>();
            let results = blocks
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolResult(result) => Some(result),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(calls.len(), 1, "{target}");
            assert_eq!(calls[0].id, "call_lookup");
            assert_eq!(calls[0].name, "lookup");
            assert_eq!(results.len(), 1, "{target}");
            assert_eq!(results[0].call_id, "call_lookup");
            let result_text = visible_text(&results[0].content);
            if target == ProtocolKind::GeminiNative {
                // Gemini functionResponse always carries a JSON object.
                assert_eq!(
                    serde_json::from_str::<Value>(&result_text).unwrap(),
                    json!({"content":"Lookup complete."})
                );
            } else {
                assert_eq!(result_text, "Lookup complete.");
            }
            assert_eq!(
                decoded.tools.len(),
                1,
                "notifications are not callable tools"
            );

            let text = blocks
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text(text) => Some(text.text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert!(text.contains("codex_apps_open_page"));
            assert!(text.contains("\"namespace\":\"pages\""));
            assert!(text.contains("codex_apps_selected_page_part_1_of_1"));
            assert!(
                text.find("Page opened.").unwrap() < text.find("Selected page content.").unwrap()
            );
            assert!(
                text.find("Selected page content.").unwrap()
                    < text.find("Review this page.").unwrap()
            );
            assert!(blocks.iter().any(|block| matches!(block,
                ContentBlock::Image(MediaBlock { source: MediaSource::InlineBase64 { media_type, data }, .. })
                    if media_type == "image/png" && data == "aGk=")));
            assert!(
                !blocks
                    .iter()
                    .any(|block| matches!(block, ContentBlock::ProviderArtifact(_)))
            );
        }
    }
}

#[test]
fn responses_standalone_output_support_keeps_invalid_tool_results_rejected() {
    let source = ProtocolKind::OpenAiResponses;
    for (item, expected_code) in [
        (
            json!({"type":"function_call_output","output":"bad"}),
            "tool_call_id_missing",
        ),
        (
            json!({"type":"function_call_output","name":" ","output":"bad"}),
            "tool_call_id_missing",
        ),
        (
            json!({"type":"function_call_output","name":9,"output":"bad"}),
            "tool_call_id_missing",
        ),
        (
            json!({"type":"function_call_output","name":"notification","call_id":"","output":"bad"}),
            "tool_call_id_missing",
        ),
        (
            json!({"type":"function_call_output","name":"notification","call_id":9,"output":"bad"}),
            "tool_call_id_missing",
        ),
        (
            json!({"type":"custom_tool_call_output","name":"notification","output":"bad"}),
            "tool_call_id_missing",
        ),
        (
            json!({"type":"function_call_output","name":"notification","call_id":"missing-call","output":"bad"}),
            "tool_result_orphaned",
        ),
        (
            json!({"type":"function_call_output","name":"notification","namespace":9,"output":"bad"}),
            "tool_namespace_invalid",
        ),
        (
            json!({"type":"function_call_output","name":"notification","output":{"text":"bad"}}),
            "content_invalid",
        ),
    ] {
        for target in [
            ProtocolKind::GeminiNative,
            ProtocolKind::OpenAiChat,
            ProtocolKind::AnthropicMessages,
        ] {
            let error = convert_non_stream(
                source,
                target,
                &json!({"model":"source-model","input":[item.clone()]}),
                &context(source, "source-model", "source-account"),
                &target_context(source, target),
                &CapabilityProfile::default(),
                ConversionPolicy::Production,
            )
            .expect_err("standalone notifications must not relax paired tool validation");
            assert_eq!(error.code(), expected_code, "{target}: {item}");
        }
    }
}

#[test]
fn runtime_conversion_rejects_an_orphaned_tool_result_before_encoding() {
    let source = ProtocolKind::OpenAiChat;
    let target = ProtocolKind::AnthropicMessages;
    let body = serde_json::json!({
        "model": "source-model",
        "messages": [{
            "role": "tool",
            "tool_call_id": "missing-call",
            "content": "orphaned result"
        }]
    });
    let error = convert_non_stream(
        source,
        target,
        &body,
        &context(source, "source-model", "source-account"),
        &context(target, "target-model", "target-account"),
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .expect_err("orphaned tool results must not reach the target adapter");

    assert_eq!(error.code(), "tool_result_orphaned");
    assert!(error.report().is_some_and(|report| {
        report
            .issues
            .iter()
            .any(|issue| issue.code == "tool_result_orphaned")
    }));
}

#[test]
fn runtime_conversion_reports_allowlisted_transcript_repairs() {
    let source = ProtocolKind::OpenAiChat;
    let target = ProtocolKind::AnthropicMessages;
    let body = serde_json::json!({
        "model": "source-model",
        "messages": [
            {"role": "user", "content": "first"},
            {"role": "user", "content": "second"}
        ]
    });
    let converted = convert_non_stream(
        source,
        target,
        &body,
        &context(source, "source-model", "source-account"),
        &context(target, "target-model", "target-account"),
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .expect("adjacent user messages have a deterministic Anthropic representation");

    assert_eq!(converted.plan.level(), ConversionLevel::Compatible);
    assert_eq!(converted.plan.repairs().len(), 1);
    assert_eq!(converted.plan.repairs()[0].code, "adjacent_roles_coalesced");
    assert_eq!(converted.plan.report().repairs, converted.plan.repairs());
    assert_eq!(converted.body["messages"].as_array().unwrap().len(), 1);
}

#[test]
fn buffered_reasoning_summary_and_anthropic_include_thoughts_round_trip() {
    // Buffered Gemini/Chat(reasoning_text)/Anthropic -> Responses populates summary.
    let gemini_resp = json!({
        "modelVersion": "gemini-4-neon",
        "candidates": [{
            "content": {"role": "model", "parts": [
                {"thought": true, "text": "Check layout."},
                {"text": "Answer."}
            ]},
            "finishReason": "STOP"
        }]
    });
    let to_responses = convert_response_non_stream(
        ProtocolKind::GeminiNative,
        ProtocolKind::OpenAiResponses,
        &gemini_resp,
        &context(
            ProtocolKind::GeminiNative,
            "gemini-4-neon",
            "source-account",
        ),
        &context(
            ProtocolKind::OpenAiResponses,
            "gemini-4-neon",
            "target-account",
        ),
    )
    .expect("gemini -> responses");
    assert_eq!(to_responses.body["output"][0]["type"], "reasoning");
    assert_eq!(
        to_responses.body["output"][0]["summary"][0]["text"],
        "Check layout."
    );
    assert!(to_responses.body["output"][0].get("content").is_none());

    // Chat response with reasoning_text (e.g. Copilot Gemini) alongside null reasoning_content
    // decodes without short-circuiting and without spurious unknown-field extension issues.
    let chat_resp = json!({
        "id": "chatcmpl_1",
        "object": "chat.completion",
        "model": "gemini-4-neon",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "reasoning_content": null,
                "reasoning_text": "Chat thought.",
                "content": "Answer."
            },
            "finish_reason": "stop"
        }]
    });
    let chat_to_responses = convert_response_non_stream(
        ProtocolKind::OpenAiChat,
        ProtocolKind::OpenAiResponses,
        &chat_resp,
        &context(ProtocolKind::OpenAiChat, "gemini-4-neon", "source-account"),
        &context(
            ProtocolKind::OpenAiResponses,
            "gemini-4-neon",
            "target-account",
        ),
    )
    .expect("chat -> responses");
    assert_eq!(
        chat_to_responses.body["output"][0]["summary"][0]["text"],
        "Chat thought."
    );
    assert!(
        !chat_to_responses
            .plan
            .report()
            .issues
            .iter()
            .any(|issue| issue.code == "provider_extension_omitted"),
        "reasoning_text should be recognized, not reported as an unknown extension"
    );

    // Buffered Gemini signature-only thought part omits empty reasoning_text content in Responses.
    let gemini_sig_only = json!({
        "modelVersion": "gemini-4-neon",
        "candidates": [{
            "content": {"role": "model", "parts": [
                {"thought": true, "text": "", "thoughtSignature": "gem-sig-buffered"},
                {"text": "Answer."}
            ]},
            "finishReason": "STOP"
        }]
    });
    let sig_to_responses = convert_response_non_stream(
        ProtocolKind::GeminiNative,
        ProtocolKind::OpenAiResponses,
        &gemini_sig_only,
        &context(
            ProtocolKind::GeminiNative,
            "gemini-4-neon",
            "source-account",
        ),
        &context(
            ProtocolKind::OpenAiResponses,
            "gemini-4-neon",
            "target-account",
        ),
    )
    .expect("gemini signature-only -> responses");
    assert_eq!(sig_to_responses.body["output"][0]["type"], "reasoning");
    assert_eq!(sig_to_responses.body["output"][0]["summary"], json!([]));
    assert!(sig_to_responses.body["output"][0].get("content").is_none());
    assert!(
        sig_to_responses.body["output"][0]["encrypted_content"]
            .as_str()
            .is_some_and(|s| s.starts_with("const-api-continuation-v1:"))
    );

    // Gemini and Chat have dedicated fields for a public summary. Messages
    // cannot round-trip unsigned thinking and must keep the answer separate.
    let responses_summary_only = json!({
        "id": "resp_1",
        "object": "response",
        "status": "completed",
        "model": "gpt-5",
        "output": [
            {"id": "rs_1", "type": "reasoning", "status": "completed", "summary": [{"type": "summary_text", "text": "Summary line."}]},
            {"id": "msg_1", "type": "message", "status": "completed", "role": "assistant", "content": [{"type": "output_text", "text": "Final.", "annotations": []}]}
        ]
    });
    let to_gemini = convert_response_non_stream(
        ProtocolKind::OpenAiResponses,
        ProtocolKind::GeminiNative,
        &responses_summary_only,
        &context(ProtocolKind::OpenAiResponses, "gpt-5", "source-account"),
        &context(ProtocolKind::GeminiNative, "gpt-5", "target-account"),
    )
    .expect("responses -> gemini");
    assert_eq!(
        to_gemini.body["candidates"][0]["content"]["parts"][0]["thought"],
        true
    );
    assert_eq!(
        to_gemini.body["candidates"][0]["content"]["parts"][0]["text"],
        "Summary line."
    );

    let to_chat = convert_response_non_stream(
        ProtocolKind::OpenAiResponses,
        ProtocolKind::OpenAiChat,
        &responses_summary_only,
        &context(ProtocolKind::OpenAiResponses, "gpt-5", "source-account"),
        &context(ProtocolKind::OpenAiChat, "gpt-5", "target-account"),
    )
    .expect("responses -> chat");
    assert_eq!(
        to_chat.body["choices"][0]["message"]["reasoning_content"],
        "Summary line."
    );

    let to_anthropic = convert_response_non_stream(
        ProtocolKind::OpenAiResponses,
        ProtocolKind::AnthropicMessages,
        &responses_summary_only,
        &context(ProtocolKind::OpenAiResponses, "gpt-5", "source-account"),
        &context(ProtocolKind::AnthropicMessages, "gpt-5", "target-account"),
    )
    .expect("responses -> anthropic");
    assert_eq!(to_anthropic.body["content"].as_array().unwrap().len(), 1);
    assert_eq!(to_anthropic.body["content"][0]["text"], "Final.");

    // Anthropic thinking: enabled/adaptive requests includeThoughts on Gemini unless display=omitted or budget=0.
    let enabled = json!({
        "model": "claude-source", "max_tokens": 4096,
        "thinking": {"type": "enabled", "budget_tokens": 2048},
        "messages": [{"role": "user", "content": "Think."}]
    });
    let gemini_enabled = convert_non_stream(
        ProtocolKind::AnthropicMessages,
        ProtocolKind::GeminiNative,
        &enabled,
        &context(
            ProtocolKind::AnthropicMessages,
            "claude-source",
            "source-account",
        ),
        &context(
            ProtocolKind::GeminiNative,
            "gemini-2.5-pro",
            "target-account",
        ),
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .expect("anthropic enabled -> gemini");
    assert_eq!(
        gemini_enabled.body["generationConfig"]["thinkingConfig"]["includeThoughts"],
        true
    );

    let omitted = json!({
        "model": "claude-source", "max_tokens": 4096,
        "thinking": {"type": "adaptive", "display": "omitted"},
        "output_config": {"effort": "high"},
        "messages": [{"role": "user", "content": "Think."}]
    });
    let gemini_omitted = convert_non_stream(
        ProtocolKind::AnthropicMessages,
        ProtocolKind::GeminiNative,
        &omitted,
        &context(
            ProtocolKind::AnthropicMessages,
            "claude-source",
            "source-account",
        ),
        &context(
            ProtocolKind::GeminiNative,
            "gemini-4-neon",
            "target-account",
        ),
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .expect("anthropic omitted -> gemini");
    assert!(
        gemini_omitted
            .body
            .pointer("/generationConfig/thinkingConfig/includeThoughts")
            .is_none()
    );
    assert!(
        !gemini_omitted
            .plan
            .report()
            .issues
            .iter()
            .any(|issue| issue.code == "provider_extension_omitted"),
        "thinking.display should be recognized, not reported as an unknown extension"
    );

    let zero_budget = json!({
        "model": "claude-source", "max_tokens": 4096,
        "thinking": {"type": "enabled", "budget_tokens": 0},
        "messages": [{"role": "user", "content": "No thinking."}]
    });
    let gemini_zero = convert_non_stream(
        ProtocolKind::AnthropicMessages,
        ProtocolKind::GeminiNative,
        &zero_budget,
        &context(
            ProtocolKind::AnthropicMessages,
            "claude-source",
            "source-account",
        ),
        &context(
            ProtocolKind::GeminiNative,
            "gemini-2.5-flash",
            "target-account",
        ),
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .expect("anthropic zero budget -> gemini");
    assert_eq!(
        gemini_zero.body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
        0
    );
    assert!(
        gemini_zero
            .body
            .pointer("/generationConfig/thinkingConfig/includeThoughts")
            .is_none()
    );

    // Non-thinking Gemini 2.0 models must not receive thinkingConfig from Anthropic adaptive thinking.
    let adaptive = json!({
        "model": "claude-source", "max_tokens": 4096,
        "thinking": {"type": "adaptive"},
        "messages": [{"role": "user", "content": "Answer."}]
    });
    let gemini_20 = convert_non_stream(
        ProtocolKind::AnthropicMessages,
        ProtocolKind::GeminiNative,
        &adaptive,
        &context(
            ProtocolKind::AnthropicMessages,
            "claude-source",
            "source-account",
        ),
        &context(
            ProtocolKind::GeminiNative,
            "gemini-2.0-flash",
            "target-account",
        ),
        &CapabilityProfile::default(),
        ConversionPolicy::Production,
    )
    .expect("anthropic adaptive -> gemini 2.0 flash");
    assert!(
        gemini_20
            .body
            .pointer("/generationConfig/thinkingConfig")
            .is_none()
    );

    // Anthropic thinking does not inject OpenAI's org-gated reasoning.summary parameter.
    for anthropic_req in [&enabled, &adaptive] {
        let to_openai = convert_non_stream(
            ProtocolKind::AnthropicMessages,
            ProtocolKind::OpenAiResponses,
            anthropic_req,
            &context(
                ProtocolKind::AnthropicMessages,
                "claude-source",
                "source-account",
            ),
            &context(ProtocolKind::OpenAiResponses, "gpt-5", "target-account"),
            &CapabilityProfile::default(),
            ConversionPolicy::Production,
        )
        .expect("anthropic -> openai responses");
        assert!(to_openai.body.pointer("/reasoning/summary").is_none());
    }
}
