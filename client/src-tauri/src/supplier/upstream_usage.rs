const SUPPLIER_UPSTREAM_USAGE_FIELD: &str = "upstream_usage";
const MAX_UPSTREAM_USAGE_LINE_BYTES: usize = 1 << 20;

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct SupplierUsageMeter {
    meter_kind: String,
    unit: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    qualifier: String,
    quantity: u64,
    #[serde(default = "one")]
    quantity_scale: u64,
    included_in_total: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct AnthropicUsageTotals {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    thinking_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    cache_write_5m_tokens: Option<u64>,
    cache_write_1h_tokens: Option<u64>,
    search_queries: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct AnthropicUsageState {
    top_level: AnthropicUsageTotals,
    compaction: AnthropicUsageTotals,
    iterations: AnthropicUsageTotals,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub(crate) struct SupplierUpstreamUsage {
    source_protocol: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    service_tier: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    speed: String,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    cache_write_5m_tokens: Option<u64>,
    cache_write_1h_tokens: Option<u64>,
    // Optional wire fields keep older servers on aggregate billing. Sending
    // these as additional usage_meters would double-charge on those servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cache_write_30m_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cache_write_12h_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    image_cost_usd: Option<serde_json::Number>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    image_output_pixels: Vec<u64>,
    input_tokens_include_cache_read: bool,
    input_tokens_include_cache_write: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    usage_meters: Vec<SupplierUsageMeter>,
    // Anthropic SSE reports compaction iterations before later cumulative top-level
    // usage deltas. Keep both components privately so a later message_delta cannot
    // overwrite already observed, separately billed compaction work.
    #[serde(skip)]
    anthropic_usage: AnthropicUsageState,
    #[serde(skip)]
    terminal_error: Option<serde_json::Value>,
    #[serde(skip)]
    openrouter_service_tier: bool,
    #[serde(skip)]
    image_operation: bool,
}

impl SupplierUpstreamUsage {
    pub(super) fn cursor_service_mode(fast: bool) -> Self {
        // Cursor exposes speed through the executed SKU, not an echoed API
        // service_tier. Missing counters must not become reported zeroes.
        Self {
            source_protocol: "cursor_agent".into(),
            speed: if fast { "fast" } else { "standard" }.into(),
            ..Default::default()
        }
    }
    fn cursor_reported_usage(fast: bool, usage: &crate::protocol::ir::Usage) -> Self {
        use crate::protocol::ir::{UsageProvenance, UsageValue};
        let reported = |value: &UsageValue| {
            (value.source == UsageProvenance::Reported)
                .then_some(value.value)
                .flatten()
        };
        Self {
            input_tokens: reported(&usage.input_tokens),
            output_tokens: reported(&usage.output_tokens),
            cache_read_tokens: reported(&usage.cache_read_tokens),
            cache_write_tokens: reported(&usage.cache_write_tokens),
            // AgentService input includes both caches (unlike Dashboard usage).
            input_tokens_include_cache_read: true,
            input_tokens_include_cache_write: true,
            ..Self::cursor_service_mode(fast)
        }
    }
    fn new(protocol: &str) -> Self {
        let openrouter_service_tier = protocol == "openrouter_messages";
        let image_operation = protocol == "openai_images";
        let protocol = if image_operation {
            "openai_responses"
        } else if openrouter_service_tier {
            "anthropic_messages"
        } else {
            protocol
        };
        Self {
            source_protocol: protocol.trim().to_string(),
            input_tokens_include_cache_read: protocol != "anthropic_messages",
            input_tokens_include_cache_write: protocol != "anthropic_messages",
            openrouter_service_tier,
            image_operation,
            ..Default::default()
        }
    }

    fn from_json(protocol: &str, value: &serde_json::Value) -> Self {
        let mut usage = Self::new(protocol);
        usage.absorb_json(value);
        usage
    }

    fn absorb_json(&mut self, value: &serde_json::Value) {
        if self.terminal_error.is_none() {
            self.terminal_error = terminal_error_receipt(value);
        }
        let protocol = self.source_protocol.clone();
        let usage_value = match protocol.as_str() {
            "openai_chat" => value
                .get("usage")
                .or_else(|| value.pointer("/response/usage"))
                .unwrap_or(value),
            "openai_responses" => value
                .pointer("/response/usage")
                .or_else(|| value.get("usage"))
                .unwrap_or(value),
            "anthropic_messages" => value
                .pointer("/message/usage")
                .or_else(|| value.get("usage"))
                .unwrap_or(value),
            "gemini_native" => value
                .pointer("/response/usageMetadata")
                .or_else(|| value.get("usageMetadata"))
                .or_else(|| value.pointer("/interaction/usage"))
                .or_else(|| value.get("usage"))
                .unwrap_or(value),
            _ => value,
        };
        if usage_value
            .get("const_api_usage_source")
            .and_then(serde_json::Value::as_str)
            == Some("estimated")
        {
            // Bridge-generated counts are useful to tools but are not upstream evidence.
            return;
        }
        // Capture only provider response evidence, before conversion can drop
        // fields or translate them into a different provider's vocabulary.
        let service_tier = value
            .pointer("/response/service_tier")
            .or_else(|| value.pointer("/interaction/service_tier"))
            .or_else(|| value.get("service_tier"))
            .or_else(|| usage_value.get("service_tier"))
            .or_else(|| usage_value.get("serviceTier"));
        if let Some(tier) = service_tier
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
        {
            self.service_tier = tier.to_string();
            if self.openrouter_service_tier {
                self.speed = match tier {
                    "priority" | "fast" => "fast",
                    "default" | "standard" => "standard",
                    _ => "",
                }
                .into();
            }
        }
        if protocol == "anthropic_messages"
            && let Some(speed) = usage_value
                .get("speed")
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
        {
            self.speed = speed.to_string();
        }
        match protocol.as_str() {
            "openai_chat" => {
                replace(&mut self.input_tokens, usage_value.get("prompt_tokens"));
                replace(
                    &mut self.output_tokens,
                    usage_value.get("completion_tokens"),
                );
                replace(
                    &mut self.cache_read_tokens,
                    usage_value.pointer("/prompt_tokens_details/cached_tokens"),
                );
                replace(
                    &mut self.cache_write_tokens,
                    usage_value.pointer("/prompt_tokens_details/cache_write_tokens"),
                );
            }
            "openai_responses" => {
                replace(
                    &mut self.input_tokens,
                    usage_value
                        .get("input_tokens")
                        .or_else(|| usage_value.get("prompt_tokens")),
                );
                replace(
                    &mut self.output_tokens,
                    usage_value
                        .get("output_tokens")
                        .or_else(|| usage_value.get("completion_tokens")),
                );
                replace(
                    &mut self.cache_read_tokens,
                    usage_value
                        .pointer("/input_tokens_details/cached_tokens")
                        .or_else(|| usage_value.pointer("/input_token_details/cached_tokens"))
                        .or_else(|| usage_value.pointer("/prompt_tokens_details/cached_tokens")),
                );
                replace(
                    &mut self.cache_write_tokens,
                    usage_value
                        .pointer("/input_tokens_details/cache_write_tokens")
                        .or_else(|| usage_value.pointer("/input_token_details/cache_write_tokens"))
                        .or_else(|| {
                            usage_value.pointer("/prompt_tokens_details/cache_write_tokens")
                        }),
                );
            }
            "anthropic_messages" => {
                self.anthropic_usage.top_level.absorb(usage_value);
                if let Some((iterations, compaction)) = anthropic_iteration_usage(usage_value) {
                    // `iterations` is a request-level snapshot. Replace instead of adding so
                    // cumulative SSE events never double count the same sampling iteration.
                    self.anthropic_usage.iterations = iterations;
                    // A later message_delta may omit compaction entries (or the entire array).
                    // Retain the most recent explicit compaction snapshot in that case.
                    if let Some(compaction) = compaction {
                        self.anthropic_usage.compaction = compaction;
                    }
                }
                let top_level = self.anthropic_usage.top_level;
                let compaction = self.anthropic_usage.compaction;
                let iterations = self.anthropic_usage.iterations;
                self.input_tokens = optional_max([
                    optional_saturating_sum([top_level.input_tokens, compaction.input_tokens]),
                    iterations.input_tokens,
                ]);
                self.output_tokens = optional_max([
                    optional_saturating_sum([top_level.output_tokens, compaction.output_tokens]),
                    iterations.output_tokens,
                ]);
                let top_level_thinking = if compaction.output_tokens.unwrap_or(0) > 0 {
                    top_level
                        .thinking_tokens
                        .zip(compaction.thinking_tokens)
                        .map(|(main, compact)| main.saturating_add(compact))
                } else {
                    top_level.thinking_tokens
                };
                // A breakdown must describe the same output snapshot. Older
                // iteration totals cannot fill in a missing final breakdown.
                let thinking = optional_max([
                    top_level_thinking.filter(|_| {
                        optional_saturating_sum([top_level.output_tokens, compaction.output_tokens])
                            == self.output_tokens
                    }),
                    iterations
                        .thinking_tokens
                        .filter(|_| iterations.output_tokens == self.output_tokens),
                ])
                .filter(|quantity| self.output_tokens.is_some_and(|output| *quantity <= output));
                if let Some(quantity) = thinking {
                    self.replace_meter("reasoning_tokens", "per_1m_tokens", quantity, 1, true);
                } else {
                    self.usage_meters
                        .retain(|meter| meter.meter_kind != "reasoning_tokens");
                }
                self.cache_read_tokens = optional_max([
                    optional_saturating_sum([
                        top_level.cache_read_tokens,
                        compaction.cache_read_tokens,
                    ]),
                    iterations.cache_read_tokens,
                ]);
                self.cache_write_tokens = optional_max([
                    optional_saturating_sum([
                        top_level.cache_write_tokens,
                        compaction.cache_write_tokens,
                    ]),
                    iterations.cache_write_tokens,
                ]);
                self.cache_write_5m_tokens = optional_max([
                    optional_saturating_sum([
                        top_level.cache_write_5m_tokens,
                        compaction.cache_write_5m_tokens,
                    ]),
                    iterations.cache_write_5m_tokens,
                ]);
                self.cache_write_1h_tokens = optional_max([
                    optional_saturating_sum([
                        top_level.cache_write_1h_tokens,
                        compaction.cache_write_1h_tokens,
                    ]),
                    iterations.cache_write_1h_tokens,
                ]);
                if let Some(quantity) = optional_max([
                    optional_saturating_sum([top_level.search_queries, compaction.search_queries]),
                    iterations.search_queries,
                ]) {
                    self.replace_meter("search_query", "per_1k_queries", quantity, 1, false);
                }
            }
            "gemini_native" => {
                replace(
                    &mut self.input_tokens,
                    usage_value
                        .get("promptTokenCount")
                        .or_else(|| usage_value.get("total_input_tokens")),
                );
                replace(
                    &mut self.output_tokens,
                    usage_value
                        .get("candidatesTokenCount")
                        .or_else(|| usage_value.get("responseTokenCount"))
                        .or_else(|| usage_value.get("total_output_tokens")),
                );
                replace(
                    &mut self.cache_read_tokens,
                    usage_value
                        .get("cachedContentTokenCount")
                        .or_else(|| usage_value.get("total_cached_tokens")),
                );
            }
            _ => {}
        }
        self.absorb_usage_meters(&protocol, usage_value);
        if matches!(protocol.as_str(), "openai_chat" | "openai_responses") {
            self.output_tokens = crate::protocol::ir::output_tokens_with_reasoning(
                self.input_tokens,
                self.output_tokens,
                usage_value
                    .get("total_tokens")
                    .and_then(serde_json::Value::as_u64),
                first_u64_pointer(
                    usage_value,
                    &[
                        "/completion_tokens_details/reasoning_tokens",
                        "/output_tokens_details/reasoning_tokens",
                        "/output_token_details/reasoning_tokens",
                    ],
                ),
            );
        }
    }

    fn absorb_usage_meters(&mut self, protocol: &str, usage: &serde_json::Value) {
        match protocol {
            "openai_chat" | "openai_responses" => {
                if let Some(details) = usage
                    .pointer("/input_tokens_details/cache_write_tokens_details")
                    .or_else(|| usage.pointer("/input_token_details/cache_write_tokens_details"))
                    .or_else(|| usage.pointer("/prompt_tokens_details/cache_write_tokens_details"))
                {
                    replace(
                        &mut self.cache_write_30m_tokens,
                        details.get("ttl_30m_tokens"),
                    );
                    replace(
                        &mut self.cache_write_12h_tokens,
                        details.get("ttl_12h_tokens"),
                    );
                }
                for (meter_kind, included_in_total, pointers) in [
                    (
                        "audio_input_tokens",
                        true,
                        &[
                            "/prompt_tokens_details/audio_tokens",
                            "/input_tokens_details/audio_tokens",
                            "/input_token_details/audio_tokens",
                        ][..],
                    ),
                    (
                        "image_input_tokens",
                        true,
                        &[
                            "/prompt_tokens_details/image_tokens",
                            "/input_tokens_details/image_tokens",
                            "/input_token_details/image_tokens",
                        ][..],
                    ),
                    (
                        "audio_output_tokens",
                        true,
                        &[
                            "/completion_tokens_details/audio_tokens",
                            "/output_tokens_details/audio_tokens",
                            "/output_token_details/audio_tokens",
                        ][..],
                    ),
                    (
                        "image_output_tokens",
                        true,
                        &[
                            "/completion_tokens_details/image_tokens",
                            "/output_tokens_details/image_tokens",
                            "/output_token_details/image_tokens",
                        ][..],
                    ),
                    (
                        "reasoning_tokens",
                        true,
                        &[
                            "/completion_tokens_details/reasoning_tokens",
                            "/output_tokens_details/reasoning_tokens",
                            "/output_token_details/reasoning_tokens",
                        ][..],
                    ),
                    (
                        "cached_audio_input_tokens",
                        true,
                        &[
                            "/prompt_tokens_details/cached_tokens_details/audio_tokens",
                            "/input_tokens_details/cached_tokens_details/audio_tokens",
                            "/input_token_details/cached_tokens_details/audio_tokens",
                        ][..],
                    ),
                    (
                        "cached_image_input_tokens",
                        true,
                        &[
                            "/prompt_tokens_details/cached_tokens_details/image_tokens",
                            "/input_tokens_details/cached_tokens_details/image_tokens",
                            "/input_token_details/cached_tokens_details/image_tokens",
                        ][..],
                    ),
                ] {
                    if let Some(quantity) = first_u64_pointer(usage, pointers) {
                        self.replace_meter(
                            meter_kind,
                            "per_1m_tokens",
                            quantity,
                            1,
                            included_in_total,
                        );
                    }
                }
            }
            "gemini_native" => {
                for (details, output) in [
                    (
                        // EmbeddingUsageMetadata uses the singular Token spelling.
                        // Keep generation's field authoritative when both exist.
                        usage
                            .get("promptTokensDetails")
                            .or_else(|| usage.get("promptTokenDetails")),
                        false,
                    ),
                    (
                        usage
                            .get("candidatesTokensDetails")
                            .or_else(|| usage.get("responseTokensDetails")),
                        true,
                    ),
                ] {
                    for (modality, stem) in [
                        ("IMAGE", "image"),
                        ("AUDIO", "audio"),
                        ("VIDEO", "video"),
                        ("DOCUMENT", "document"),
                    ] {
                        if let Some(quantity) = gemini_modality_tokens(details, modality) {
                            self.replace_meter(
                                &format!(
                                    "{stem}_{}_tokens",
                                    if output { "output" } else { "input" }
                                ),
                                "per_1m_tokens",
                                quantity,
                                1,
                                true,
                            );
                        }
                    }
                }
                for (modality, stem) in [
                    ("IMAGE", "image"),
                    ("AUDIO", "audio"),
                    ("VIDEO", "video"),
                    ("DOCUMENT", "document"),
                ] {
                    if let Some(quantity) =
                        gemini_modality_tokens(usage.get("cacheTokensDetails"), modality)
                    {
                        self.replace_meter(
                            &format!("cached_{stem}_input_tokens"),
                            "per_1m_tokens",
                            quantity,
                            1,
                            true,
                        );
                    }
                    if let Some(quantity) =
                        gemini_modality_tokens(usage.get("toolUsePromptTokensDetails"), modality)
                    {
                        self.replace_meter(
                            &format!("tool_{stem}_input_tokens"),
                            "per_1m_tokens",
                            quantity,
                            1,
                            true,
                        );
                    }
                }
                if let Some(quantity) = usage
                    .get("toolUsePromptTokenCount")
                    .or_else(|| usage.get("total_tool_use_tokens"))
                    .and_then(serde_json::Value::as_u64)
                {
                    self.replace_meter("tool_input_tokens", "per_1m_tokens", quantity, 1, false);
                }
                if let Some(quantity) = usage
                    .get("thoughtsTokenCount")
                    .or_else(|| usage.get("total_thought_tokens"))
                    .and_then(serde_json::Value::as_u64)
                {
                    self.replace_meter("reasoning_tokens", "per_1m_tokens", quantity, 1, false);
                }
                for (details_key, prefix, included_in_total) in [
                    ("input_tokens_by_modality", "", true),
                    ("output_tokens_by_modality", "", true),
                    ("cached_tokens_by_modality", "cached_", true),
                    ("tool_use_tokens_by_modality", "tool_", true),
                ] {
                    let output = details_key.starts_with("output_");
                    for (modality, stem) in [
                        ("image", "image"),
                        ("audio", "audio"),
                        ("video", "video"),
                        ("document", "document"),
                    ] {
                        let Some(quantity) =
                            interaction_modality_tokens(usage.get(details_key), modality)
                        else {
                            continue;
                        };
                        let meter_kind = match (prefix, output) {
                            ("cached_", _) => format!("cached_{stem}_input_tokens"),
                            ("tool_", _) => format!("tool_{stem}_input_tokens"),
                            (_, true) => format!("{stem}_output_tokens"),
                            _ => format!("{stem}_input_tokens"),
                        };
                        self.replace_meter(
                            &meter_kind,
                            "per_1m_tokens",
                            quantity,
                            1,
                            included_in_total,
                        );
                    }
                }
                if let Some(items) = usage
                    .get("grounding_tool_count")
                    .and_then(serde_json::Value::as_array)
                {
                    for item in items {
                        let Some(qualifier) = item
                            .get("type")
                            .and_then(serde_json::Value::as_str)
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                        else {
                            continue;
                        };
                        let Some(quantity) = item.get("count").and_then(serde_json::Value::as_u64)
                        else {
                            continue;
                        };
                        self.replace_qualified_meter(
                            "search_query",
                            "per_1k_queries",
                            qualifier,
                            quantity,
                            1,
                            false,
                        );
                    }
                }
            }
            _ => {}
        }
        self.absorb_common_usage_meters(usage);
        // The Images contract reports output_tokens as image output when no
        // modality breakdown is present. This must never apply to chat/Responses.
        if self.image_operation
            && first_u64_pointer(usage, &["/output_tokens_details/image_tokens", "/output_token_details/image_tokens", "/completion_tokens_details/image_tokens"]).is_none()
            && let Some(total) = usage.get("output_tokens").and_then(serde_json::Value::as_u64)
        {
            let text = usage.pointer("/output_tokens_details/text_tokens")
                .and_then(serde_json::Value::as_u64).unwrap_or(0);
            if let Some(images) = total.checked_sub(text) {
                self.replace_meter("image_output_tokens", "per_1m_tokens", images, 1, true);
            }
        }
    }

    fn absorb_common_usage_meters(&mut self, usage: &serde_json::Value) {
        if usage.get("type").and_then(serde_json::Value::as_str) == Some("duration") {
            if let Some(seconds) = usage.get("seconds").and_then(serde_json::Value::as_f64) {
                if seconds.is_finite() && seconds > 0.0 && seconds < u64::MAX as f64 / 1000.0 {
                    self.replace_meter(
                        "audio_input_second",
                        "per_second",
                        (seconds * 1000.0).ceil() as u64,
                        1000,
                        false,
                    );
                }
            }
        }
        for (meter_kind, pointer) in [
            ("image_input_unit", "/input_images"),
            ("image_output_unit", "/output_images"),
            ("page", "/pages"),
        ] {
            if let Some(quantity) = usage.pointer(pointer).and_then(serde_json::Value::as_u64) {
                self.replace_meter(
                    meter_kind,
                    match meter_kind {
                        "page" => "per_page",
                        _ => "per_image",
                    },
                    quantity,
                    1,
                    false,
                );
            }
        }
        for (meter_kind, pointer) in [
            ("audio_input_second", "/input_audio_seconds"),
            ("audio_output_second", "/output_audio_seconds"),
            ("video_input_second", "/input_video_seconds"),
            ("video_output_second", "/output_video_seconds"),
        ] {
            if let Some(seconds) = usage.pointer(pointer).and_then(serde_json::Value::as_f64) {
                if seconds.is_finite() && seconds > 0.0 {
                    self.replace_meter(
                        meter_kind,
                        "per_second",
                        (seconds * 1000.0).ceil() as u64,
                        1000,
                        false,
                    );
                }
            }
        }
    }

    fn replace_meter(
        &mut self,
        meter_kind: &str,
        unit: &str,
        quantity: u64,
        quantity_scale: u64,
        included_in_total: bool,
    ) {
        self.replace_qualified_meter(
            meter_kind,
            unit,
            "",
            quantity,
            quantity_scale,
            included_in_total,
        );
    }

    fn replace_qualified_meter(
        &mut self,
        meter_kind: &str,
        unit: &str,
        qualifier: &str,
        quantity: u64,
        quantity_scale: u64,
        included_in_total: bool,
    ) {
        if quantity == 0 && meter_kind != "reasoning_tokens" {
            return;
        }
        let meter = SupplierUsageMeter {
            meter_kind: meter_kind.to_string(),
            unit: unit.to_string(),
            qualifier: qualifier.trim().to_ascii_lowercase(),
            quantity,
            quantity_scale,
            included_in_total,
        };
        if let Some(existing) = self.usage_meters.iter_mut().find(|existing| {
            existing.meter_kind == meter.meter_kind
                && existing.unit == meter.unit
                && existing.qualifier == meter.qualifier
        }) {
            *existing = meter;
        } else {
            self.usage_meters.push(meter);
        }
    }

    fn has_usage_counters(&self) -> bool {
        self.input_tokens.is_some()
            || self.output_tokens.is_some()
            || self.cache_read_tokens.is_some()
            || self.cache_write_tokens.is_some()
            || self.cache_write_5m_tokens.is_some()
            || self.cache_write_1h_tokens.is_some()
            || self.cache_write_30m_tokens.is_some()
            || self.cache_write_12h_tokens.is_some()
            || !self.usage_meters.is_empty()
    }

    fn observed(&self) -> bool {
        self.has_usage_counters() || !self.service_tier.is_empty() || !self.speed.is_empty()
    }

    pub(crate) fn lan_share_token_counts(&self) -> UsageTokenCounts {
        let cache_write_tokens = self.cache_write_tokens.or_else(|| {
            match (self.cache_write_5m_tokens, self.cache_write_1h_tokens) {
                (Some(five_minutes), Some(one_hour)) => Some(five_minutes.saturating_add(one_hour)),
                (Some(value), None) | (None, Some(value)) => Some(value),
                (None, None) => None,
            }
        });
        let input_tokens = optional_saturating_sum([
            self.input_tokens,
            (!self.input_tokens_include_cache_read)
                .then_some(self.cache_read_tokens)
                .flatten(),
            (!self.input_tokens_include_cache_write)
                .then_some(cache_write_tokens)
                .flatten(),
        ]);
        let extra_output_tokens = self
            .usage_meters
            .iter()
            .filter(|meter| meter.meter_kind == "reasoning_tokens" && !meter.included_in_total)
            .map(|meter| meter.quantity.div_ceil(meter.quantity_scale.max(1)))
            .reduce(u64::saturating_add);
        UsageTokenCounts {
            input_tokens,
            output_tokens: optional_saturating_sum([self.output_tokens, extra_output_tokens]),
        }
    }
}

impl AnthropicUsageTotals {
    fn absorb(&mut self, usage: &serde_json::Value) {
        if let Some(output) = usage
            .get("output_tokens")
            .and_then(serde_json::Value::as_u64)
        {
            if Some(output) != self.output_tokens {
                self.thinking_tokens = None;
            }
        }
        replace(&mut self.input_tokens, usage.get("input_tokens"));
        replace(&mut self.output_tokens, usage.get("output_tokens"));
        replace(
            &mut self.thinking_tokens,
            usage.pointer("/output_tokens_details/thinking_tokens"),
        );
        replace(
            &mut self.cache_read_tokens,
            usage.get("cache_read_input_tokens"),
        );
        replace(
            &mut self.cache_write_tokens,
            usage.get("cache_creation_input_tokens"),
        );
        replace(
            &mut self.cache_write_5m_tokens,
            usage.pointer("/cache_creation/ephemeral_5m_input_tokens"),
        );
        replace(
            &mut self.cache_write_1h_tokens,
            usage.pointer("/cache_creation/ephemeral_1h_input_tokens"),
        );
        replace(
            &mut self.search_queries,
            usage.pointer("/server_tool_use/web_search_requests"),
        );
    }

    fn add_iteration(&mut self, iteration: &serde_json::Value) {
        add_optional_u64(&mut self.input_tokens, iteration.get("input_tokens"));
        add_optional_u64(&mut self.output_tokens, iteration.get("output_tokens"));
        add_optional_u64(
            &mut self.cache_read_tokens,
            iteration.get("cache_read_input_tokens"),
        );
        add_optional_u64(
            &mut self.cache_write_tokens,
            iteration.get("cache_creation_input_tokens"),
        );
        add_optional_u64(
            &mut self.cache_write_5m_tokens,
            iteration.pointer("/cache_creation/ephemeral_5m_input_tokens"),
        );
        add_optional_u64(
            &mut self.cache_write_1h_tokens,
            iteration.pointer("/cache_creation/ephemeral_1h_input_tokens"),
        );
        add_optional_u64(
            &mut self.search_queries,
            iteration.pointer("/server_tool_use/web_search_requests"),
        );
    }
}

fn anthropic_iteration_usage(
    usage: &serde_json::Value,
) -> Option<(AnthropicUsageTotals, Option<AnthropicUsageTotals>)> {
    let iterations = usage.get("iterations")?.as_array()?;
    if iterations.is_empty() {
        return None;
    }
    let mut all = AnthropicUsageTotals::default();
    let mut compaction = AnthropicUsageTotals::default();
    let mut observed_compaction = false;
    for iteration in iterations {
        all.add_iteration(iteration);
        if iteration.get("type").and_then(serde_json::Value::as_str) == Some("compaction") {
            observed_compaction = true;
            compaction.add_iteration(iteration);
        }
    }
    all.thinking_tokens = sum_anthropic_thinking_tokens(iterations.iter());
    compaction.thinking_tokens =
        sum_anthropic_thinking_tokens(iterations.iter().filter(|iteration| {
            iteration.get("type").and_then(serde_json::Value::as_str) == Some("compaction")
        }));
    Some((all, observed_compaction.then_some(compaction)))
}

fn sum_anthropic_thinking_tokens<'a>(
    mut iterations: impl Iterator<Item = &'a serde_json::Value>,
) -> Option<u64> {
    iterations.try_fold(0_u64, |sum, iteration| {
        sum.checked_add(
            iteration
                .pointer("/output_tokens_details/thinking_tokens")?
                .as_u64()?,
        )
    })
}

fn add_optional_u64(target: &mut Option<u64>, value: Option<&serde_json::Value>) {
    let Some(value) = value.and_then(serde_json::Value::as_u64) else {
        return;
    };
    *target = Some(target.unwrap_or_default().saturating_add(value));
}

fn optional_saturating_sum<const N: usize>(values: [Option<u64>; N]) -> Option<u64> {
    let mut observed = false;
    let mut total = 0_u64;
    for value in values.into_iter().flatten() {
        observed = true;
        total = total.saturating_add(value);
    }
    observed.then_some(total)
}

fn optional_max<const N: usize>(values: [Option<u64>; N]) -> Option<u64> {
    values.into_iter().flatten().max()
}

fn first_u64_pointer(value: &serde_json::Value, pointers: &[&str]) -> Option<u64> {
    pointers
        .iter()
        .find_map(|pointer| value.pointer(pointer).and_then(serde_json::Value::as_u64))
}

fn gemini_modality_tokens(
    details: Option<&serde_json::Value>,
    expected_modality: &str,
) -> Option<u64> {
    details?
        .as_array()?
        .iter()
        .filter(|item| {
            item.get("modality")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|modality| modality.eq_ignore_ascii_case(expected_modality))
        })
        .filter_map(|item| {
            item.get("tokenCount")
                .or_else(|| item.get("token_count"))
                .and_then(serde_json::Value::as_u64)
        })
        .reduce(u64::saturating_add)
}

fn interaction_modality_tokens(
    details: Option<&serde_json::Value>,
    expected_modality: &str,
) -> Option<u64> {
    details?
        .as_array()?
        .iter()
        .filter(|item| {
            item.get("modality")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|modality| modality.eq_ignore_ascii_case(expected_modality))
        })
        .filter_map(|item| item.get("tokens").and_then(serde_json::Value::as_u64))
        .reduce(u64::saturating_add)
}

const fn one() -> u64 {
    1
}

fn replace(target: &mut Option<u64>, value: Option<&serde_json::Value>) {
    if let Some(value) = value.and_then(serde_json::Value::as_u64) {
        *target = Some(value);
    }
}

fn upstream_usage_from_body(protocol: &str, body: &[u8]) -> Option<SupplierUpstreamUsage> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    upstream_usage_from_value(protocol, &value)
}

fn upstream_usage_from_value(protocol: &str, value: &serde_json::Value) -> Option<SupplierUpstreamUsage> {
    let usage = if protocol == "gemini_native"
        && let Some(chunks) = value.as_array()
    {
        // Without alt=sse streamGenerateContent sends a JSON array of the same chunks.
        // Counters are cumulative; observe each envelope just as the SSE path does.
        let mut usage = SupplierUpstreamUsage::new(protocol);
        for chunk in chunks {
            if chunk.get("usageMetadata").is_some()
                || chunk.pointer("/response/usageMetadata").is_some()
                || crate::upstream_failure::error_object(chunk).is_some()
            {
                usage.absorb_json(chunk);
            }
        }
        usage
    } else {
        SupplierUpstreamUsage::from_json(protocol, value)
    };
    usage.observed().then_some(usage)
}

// Only native Images operations use this count fallback. Never infer billable
// images from requested n, previews, or unrelated JSON arrays in a chat response.
fn upstream_image_usage_from_body(body: &[u8]) -> Option<SupplierUpstreamUsage> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    upstream_image_usage_from_value(&value)
}

fn upstream_image_usage_from_value(value: &serde_json::Value) -> Option<SupplierUpstreamUsage> {
    if value.get("error").is_some_and(|error| !error.is_null()) {
        return None;
    }
    let mut usage = SupplierUpstreamUsage::from_json("openai_images", value);
    if usage.output_tokens.is_none()
        && !usage.usage_meters.iter().any(|meter| {
            matches!(meter.meter_kind.as_str(), "image_output_tokens" | "image_output_unit")
        })
    {
        let count = returned_image_count(value);
        if count > 0 {
            usage.replace_meter("image_output_unit", "per_image", count, 1, false);
            usage.image_cost_usd = value.pointer("/usage/cost")
                .and_then(serde_json::Value::as_number)
                .cloned();
            if usage.image_cost_usd.is_some() && count <= 64 && let Some(images) = value["data"].as_array() {
                usage.image_output_pixels = images.iter()
                    .filter(|image| returned_image(image))
                    .map(returned_image_pixels)
                    .collect::<Option<Vec<_>>>()
                    .unwrap_or_default();
            }
        }
    }
    usage.observed().then_some(usage)
}

fn returned_image_pixels(image: &serde_json::Value) -> Option<u64> {
    let b64 = image["b64_json"].as_str()?.as_bytes();
    // PNG/WebP usually declare dimensions in the first few bytes. JPEG may
    // have several APP segments (EXIF/ICC) before the frame dimensions.
    const SHORT_PREFIX: usize = 4096;
    const MAX_ENCODED_HEADER: usize = (1024 * 1024 / 3) * 4;
    let decode_header = |limit: usize| {
        base64::engine::general_purpose::STANDARD
            .decode(&b64[..b64.len().min(limit)])
            .ok()
    };
    let header = decode_header(SHORT_PREFIX)?;
    let size = imagesize::blob_size(&header).ok().or_else(|| {
        if b64.len() <= SHORT_PREFIX || !header.starts_with(&[0xff, 0xd8, 0xff]) {
            return None;
        }
        imagesize::blob_size(&decode_header(MAX_ENCODED_HEADER)?).ok()
    })?;
    if !(1..=16384).contains(&size.width) || !(1..=16384).contains(&size.height) {
        return None;
    }
    Some((size.width * size.height) as u64)
}

fn returned_image_count(value: &serde_json::Value) -> u64 {
    value.get("data").and_then(serde_json::Value::as_array).into_iter().flatten()
        .filter(|image| returned_image(image))
        .count() as u64
}

fn returned_image(image: &serde_json::Value) -> bool {
    !image.get("error").is_some_and(|error| !error.is_null())
        && ["url", "b64_json"].iter().any(|key| image.get(key)
            .and_then(serde_json::Value::as_str).is_some_and(|text| !text.trim().is_empty()))
}

fn upstream_usage_from_response(protocol: &str, body: &[u8]) -> Option<SupplierUpstreamUsage> {
    upstream_usage_from_body(protocol, body).or_else(|| {
        let mut accumulator = SupplierUpstreamUsageAccumulator::new(protocol);
        accumulator.push(body);
        accumulator.finish()
    })
}

pub(crate) fn attach_upstream_usage(
    payload: &mut serde_json::Map<String, serde_json::Value>,
    usage: Option<&SupplierUpstreamUsage>,
) {
    let Some(usage) = usage.filter(|usage| usage.observed()) else {
        return;
    };
    if let Ok(value) = serde_json::to_value(usage) {
        payload.insert(SUPPLIER_UPSTREAM_USAGE_FIELD.to_string(), value);
    }
}

// Never retain or return a provider's generated output as part of the error.
// Retry headers and status can live on the outer event or its nested error envelope.
fn terminal_error_receipt(value: &serde_json::Value) -> Option<serde_json::Value> {
    let (envelope, error) = crate::upstream_failure::error_object(value)?;
    let mut fields = std::collections::BTreeMap::from([("error", error)]);
    if let Some(status) = [value, envelope].into_iter()
        .flat_map(|v| [v.get("status"), v.get("status_code")]).flatten()
        .find(|v| v.as_u64().is_some_and(|n| (400..600).contains(&n)))
    {
        fields.insert("status_code", status);
    }
    for key in ["headers", "error_type", "detail"] {
        if let Some(field) = envelope.get(key).or_else(|| value.get(key)) {
            fields.insert(key, field);
        }
    }
    let mut bounded = http_usage::ReceiptJson::default();
    if serde_json::to_writer(&mut bounded, &fields).is_ok() {
        return bounded.value();
    }
    Some(serde_json::json!({"error":{"message":"upstream error details exceeded the observation limit"}}))
}

// For exceptionally large terminal events, deserialize only the receipt. Serde
// skips output arrays, tool arguments and media without materializing them.
#[derive(Default, serde::Deserialize, serde::Serialize)]
struct LargeUsageEnvelope {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<serde_json::Value>,
    #[serde(rename = "usageMetadata", skip_serializing_if = "Option::is_none")]
    usage_metadata: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    service_tier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    speed: Option<String>,
    #[serde(default, deserialize_with = "receipt_object", skip_serializing_if = "Option::is_none")]
    error: Option<LargeErrorMarker>,
    #[serde(default, deserialize_with = "large_error_choices", skip_serializing_if = "Vec::is_empty")]
    choices: Vec<LargeChoice>,
    #[serde(default, deserialize_with = "receipt_object", skip_serializing_if = "Option::is_none")]
    status_details: Option<Box<LargeUsageEnvelope>>,
    #[serde(default, deserialize_with = "receipt_object", skip_serializing_if = "Option::is_none")]
    body: Option<Box<LargeUsageEnvelope>>,
    #[serde(default, deserialize_with = "receipt_object", skip_serializing_if = "Option::is_none")]
    response: Option<Box<LargeUsageEnvelope>>,
    #[serde(default, deserialize_with = "receipt_object", skip_serializing_if = "Option::is_none")]
    message: Option<Box<LargeUsageEnvelope>>,
    #[serde(default, deserialize_with = "receipt_object", skip_serializing_if = "Option::is_none")]
    interaction: Option<Box<LargeUsageEnvelope>>,
}

// Only objects at these paths can contain a protocol receipt. Other JSON types
// carry no evidence, and must not hide a sibling usage or terminal event.
fn receipt_object<'de, T: serde::Deserialize<'de>, D: serde::Deserializer<'de>>(d: D) -> Result<Option<T>, D::Error> {
    use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor, value::MapAccessDeserializer};
    struct Object<T>(std::marker::PhantomData<T>);
    impl<'de, T: serde::Deserialize<'de>> Visitor<'de> for Object<T> {
        type Value = Option<T>;
        fn expecting(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { fmt.write_str("optional receipt object") }
        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
            T::deserialize(MapAccessDeserializer::new(map)).map(Some)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(None)
        }
        fn visit_unit<E>(self) -> Result<Self::Value, E> { Ok(None) }
        fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> { Ok(None) }
        fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> { Ok(None) }
        fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> { Ok(None) }
        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> { Ok(None) }
        fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> { Ok(None) }
    }
    d.deserialize_any(Object(std::marker::PhantomData))
}

// Skip arbitrarily large error details on the receipt pass. Even if the
// diagnostic projection exceeds its budget, keep the provider failure.
#[derive(serde::Deserialize, serde::Serialize)]
struct LargeErrorMarker {}

fn large_terminal_error(event: &mut SupplierMessageBuffer) -> Option<serde_json::Value> {
    let mut detail = http_usage::ReceiptJson::default();
    for offset in (0..event.len()).step_by(SUPPLIER_MESSAGE_CHUNK_BYTES) {
        let size = SUPPLIER_MESSAGE_CHUNK_BYTES.min(event.len() - offset);
        if !detail.push(&event.read_at(offset, size).ok()?) {
            return None;
        }
    }
    terminal_error_receipt(&detail.value()?)
}

#[derive(serde::Deserialize, serde::Serialize)]
struct LargeChoice {
    finish_reason: Option<String>,
    #[serde(default, deserialize_with = "receipt_object")]
    error: Option<LargeErrorMarker>,
}

// OpenAI-compatible Chat also puts errors on individual choices. Keep at most
// the first failing choice, regardless of the number of deltas in the event.
fn large_error_choices<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<LargeChoice>, D::Error> {
    struct Choices;
    impl<'de> serde::de::Visitor<'de> for Choices {
        type Value = Vec<LargeChoice>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an array of chat choices")
        }
        fn visit_unit<E>(self) -> Result<Self::Value, E> { Ok(Vec::new()) }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            while let Some(choice) = seq.next_element::<LargeChoice>()? {
                if choice.finish_reason.as_deref() == Some("error") && choice.error.is_some() {
                    while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                    return Ok(vec![choice]);
                }
            }
            Ok(Vec::new())
        }
    }
    deserializer.deserialize_any(Choices)
}

#[derive(Clone, Copy, Default)]
enum UsageLine {
    #[default]
    Prefix,
    Data,
    Json,
    Ignore,
}

pub(crate) struct SupplierUpstreamUsageAccumulator {
    usage: SupplierUpstreamUsage,
    event: Option<SupplierMessageBuffer>,
    line: UsageLine,
    prefix_len: usize,
    multiline: bool,
    terminal_seen: bool,
}

impl SupplierUpstreamUsageAccumulator {
    pub(crate) fn new(protocol: &str) -> Self {
        Self {
            usage: SupplierUpstreamUsage::new(protocol),
            event: Some(SupplierMessageBuffer::with_limit(crate::MODEL_MESSAGE_MAX_BYTES)),
            line: UsageLine::Prefix,
            prefix_len: 0,
            multiline: false,
            terminal_seen: false,
        }
    }

    pub(crate) fn observe_json(&mut self, value: &serde_json::Value) {
        self.terminal_seen |= matches!(
            value.get("type").and_then(serde_json::Value::as_str),
            Some("response.completed" | "response.incomplete" | "response.cancelled" | "response.failed")
        );
        self.usage.absorb_json(value);
    }

    pub(crate) fn push(&mut self, chunk: &[u8]) {
        for part in chunk.split_inclusive(|byte| *byte == b'\n') {
            let line = part.strip_suffix(b"\n");
            self.push_line_part(line.unwrap_or(part));
            if line.is_some() {
                match self.line {
                    UsageLine::Prefix if self.prefix_len == 0 => self.finish_event(),
                    UsageLine::Json => self.finish_event(),
                    UsageLine::Data => {
                        // Some providers omit blank event separators between complete JSON lines.
                        // Once a line is incomplete, parse its continuation only at the boundary.
                        if self.multiline || !self.observe_event() {
                            self.multiline = true;
                            self.write_data(b"\n");
                        }
                    }
                    _ => {}
                }
                self.line = UsageLine::Prefix;
                self.prefix_len = 0;
            }
        }
    }

    fn push_line_part(&mut self, mut part: &[u8]) {
        if matches!(self.line, UsageLine::Prefix) {
            if self.prefix_len == 0 {
                part = part.trim_ascii_start();
                if part.is_empty() {
                    return;
                }
            }
            if self.prefix_len == 0 && part.starts_with(b"{") {
                self.line = UsageLine::Json; // NDJSON
            } else {
                let prefix = &b"data:"[self.prefix_len..];
                let n = prefix.len().min(part.len());
                if prefix[..n] != part[..n] {
                    self.line = UsageLine::Ignore;
                    return;
                }
                self.prefix_len += n;
                if n < prefix.len() {
                    return;
                }
                part = &part[n..];
                self.line = UsageLine::Data;
            }
        }
        if matches!(self.line, UsageLine::Data | UsageLine::Json) {
            self.write_data(part);
        }
    }

    fn write_data(&mut self, data: &[u8]) {
        use std::io::Write;
        if let Some(event) = self.event.as_mut()
            && let Err(error) = event.write_all(data)
        {
            // Discard the whole receipt on I/O or size failure. Its suffix is
            // never a second event. Forwarding remains independent of auditing.
            self.event = None;
            log::warn!("[const-api][supplier] upstream usage event unavailable: {error}");
        }
    }

    fn observe_event(&mut self) -> bool {
        let Some(event) = self.event.as_mut() else { return false };
        if event.len() == 0 {
            return false;
        }
        if event.len() > MAX_UPSTREAM_USAGE_LINE_BYTES {
            let Ok(receipt) = event.read_usage_receipt() else { return false };
            let Ok(value) = serde_json::to_value(receipt) else { return false };
            if self.usage.terminal_error.is_none() && crate::upstream_failure::error_object(&value).is_some() {
                self.usage.terminal_error = large_terminal_error(event);
            }
            self.event = Some(SupplierMessageBuffer::with_limit(crate::MODEL_MESSAGE_MAX_BYTES));
            self.observe_json(&value);
            return true;
        }
        let tempfile::SpooledData::InMemory(cursor) = &mut event.storage else { return false };
        let Ok(value) = serde_json::from_slice(cursor.get_ref()) else { return false };
        cursor.get_mut().clear();
        event.len = 0;
        self.observe_json(&value);
        true
    }

    fn finish_event(&mut self) {
        self.multiline = false;
        if self.event.as_ref().is_some_and(|event| event.len() == 0) || self.observe_event() {
            return;
        }
        self.event = Some(SupplierMessageBuffer::with_limit(crate::MODEL_MESSAGE_MAX_BYTES));
    }

    // Native WebSocket frames are observed as complete JSON values.
    pub(crate) fn observed_usage(&self) -> Option<SupplierUpstreamUsage> {
        self.usage.observed().then(|| self.usage.clone())
    }

    fn finish_parts(mut self) -> (Option<SupplierUpstreamUsage>, Option<serde_json::Value>, bool) {
        self.finish_event();
        let error = self.usage.terminal_error.take();
        (self.usage.observed().then_some(self.usage), error, self.terminal_seen)
    }

    pub(crate) fn finish(self) -> Option<SupplierUpstreamUsage> {
        self.finish_parts().0
    }

    pub(crate) fn finish_observed(
        self,
        model: Option<&str>,
    ) -> (Option<SupplierUpstreamUsage>, Option<crate::upstream_failure::Failure>) {
        let (usage, error, _) = self.finish_parts();
        (usage, error.and_then(|value| crate::upstream_failure::observe_value(200, &value, model)))
    }

    pub(crate) fn finish_subscription(self) -> (
        Option<SupplierUpstreamUsage>, Option<serde_json::Map<String, serde_json::Value>>, bool,
    ) {
        let (usage, error, terminal_seen) = self.finish_parts();
        let payload = error.and_then(|value| {
            let failure = crate::upstream_failure::observe_value(200, &value, None)?;
            Some(subscription_http_response_payload(
                failure.effective_status(), "text/event-stream", value.to_string(),
            ))
        });
        (usage, payload, terminal_seen)
    }
}

#[cfg(test)]
mod fast_mode_tests {
    use super::*;

    #[test]
    fn cursor_mode_evidence_does_not_claim_estimated_tokens_as_upstream() {
        for fast in [false, true] {
            let mut payload = serde_json::Map::new();
            attach_upstream_usage(
                &mut payload,
                Some(&SupplierUpstreamUsage::cursor_service_mode(fast)),
            );
            let usage = &payload["upstream_usage"];
            assert_eq!(usage["speed"], if fast { "fast" } else { "standard" });
            assert!(usage["input_tokens"].is_null() && usage["output_tokens"].is_null());
        }
    }

    #[test]
    fn openrouter_messages_tier_is_not_confused_with_anthropic_capacity() {
        for (protocol, expected) in [("openrouter_messages", "fast"), ("anthropic_messages", "")] {
            let body =
                br#"{"usage":{"input_tokens":12,"output_tokens":3,"service_tier":"priority"}}"#;
            let usage = upstream_usage_from_body(protocol, body).unwrap();
            assert_eq!(usage.source_protocol, "anthropic_messages");
            assert_eq!(usage.speed, expected);
            assert_eq!(usage.input_tokens, Some(12));
            assert!(!usage.input_tokens_include_cache_read);
            let mut acc = SupplierUpstreamUsageAccumulator::new(protocol);
            acc.push(b"data: ");
            acc.push(body);
            acc.push(b"\n\n");
            assert_eq!(acc.finish().unwrap().speed, expected);
        }
    }
}

fn trim_ascii(mut value: &[u8]) -> &[u8] {
    while value.first().is_some_and(u8::is_ascii_whitespace) {
        value = &value[1..];
    }
    while value.last().is_some_and(u8::is_ascii_whitespace) {
        value = &value[..value.len() - 1];
    }
    value
}

#[cfg(test)]
mod upstream_usage_tests {
    use super::*;

    #[test]
    fn gemini_json_stream_uses_the_same_cumulative_counters_as_sse() {
        let chunks = serde_json::json!([
            {"candidates":[{"content":{"parts":[{"text":"a"}]}}],"usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":1}},
            {"candidates":[{"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":3,"thoughtsTokenCount":2,"totalTokenCount":12}}
        ]);
        let json_usage =
            upstream_usage_from_body("gemini_native", &serde_json::to_vec(&chunks).unwrap())
                .unwrap();
        let mut sse_usage = SupplierUpstreamUsage::new("gemini_native");
        for chunk in chunks.as_array().unwrap() {
            sse_usage.absorb_json(chunk);
        }
        assert_eq!(json_usage, sse_usage);
        assert_eq!(json_usage.input_tokens, Some(7));
        assert!(upstream_usage_from_body("gemini_native", br#"[{"candidates":[]}]"#).is_none());
    }

    #[test]
    fn openai_cache_write_lifetimes_preserve_aggregate_for_older_servers() {
        let value = serde_json::json!({"response": {"usage": {
            "input_tokens": 12000, "output_tokens": 0,
            "input_tokens_details": {"cached_tokens": 4000, "cache_write_tokens": 7000,
                "cache_write_tokens_details": {"ttl_30m_tokens": 3000, "ttl_12h_tokens": 4000}}
        }}});
        let mut usage = SupplierUpstreamUsage::from_json("openai_responses", &value);
        usage.absorb_json(&value);
        assert_eq!(usage.cache_write_tokens, Some(7000));
        assert_eq!(usage.cache_write_30m_tokens, Some(3000));
        assert_eq!(usage.cache_write_12h_tokens, Some(4000));
        assert!(
            usage
                .usage_meters
                .iter()
                .all(|m| m.meter_kind != "cache_write_tokens")
        );
        let wire = serde_json::to_value(&usage).unwrap();
        assert_eq!(wire["cache_write_30m_tokens"], 3000);
        assert_eq!(wire["cache_write_12h_tokens"], 4000);
        usage.absorb_json(&serde_json::json!({"response":{"usage":{
            "input_tokens_details":{"cache_write_tokens":7000,
                "cache_write_tokens_details":{"ttl_30m_tokens":7000,"ttl_12h_tokens":0}}
        }}}));
        assert_eq!(usage.cache_write_30m_tokens, Some(7000));
        assert_eq!(usage.cache_write_12h_tokens, Some(0));
    }

    #[test]
    fn actual_service_mode_survives_fragmented_streams_and_missing_later_fields() {
        for (protocol, body, field, expected) in [
            (
                "anthropic_messages",
                "data: {\"message\":{\"usage\":{\"input_tokens\":10,\"speed\":\"fast\"}}}\n\ndata: {\"usage\":{\"output_tokens\":2}}\n\n",
                "speed",
                "fast",
            ),
            (
                "openai_responses",
                "data: {\"response\":{\"service_tier\":\"ultrafast\"}}\n\ndata: {\"response\":{\"service_tier\":\"default\",\"usage\":{\"input_tokens\":10,\"output_tokens\":2}}}\n\n",
                "service_tier",
                "default",
            ),
            (
                "openai_chat",
                "data: {\"service_tier\":\"priority\",\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2}}\n\n",
                "service_tier",
                "priority",
            ),
        ] {
            let mut accumulator = SupplierUpstreamUsageAccumulator::new(protocol);
            for chunk in body.as_bytes().chunks(3) {
                accumulator.push(chunk);
            }
            let value = serde_json::to_value(accumulator.finish().unwrap()).unwrap();
            assert_eq!(value[field], expected);
            assert_eq!(value["input_tokens"], 10);
            assert_eq!(value["output_tokens"], 2);
        }
        let legacy = upstream_usage_from_body(
            "anthropic_messages",
            br#"{"usage":{"input_tokens":10,"output_tokens":2}}"#,
        )
        .unwrap();
        let value = serde_json::to_value(legacy).unwrap();
        assert!(value.get("speed").is_none());
        assert!(value.get("service_tier").is_none());
    }

    #[test]
    fn multiline_terminal_error_preserves_usage_and_reports_semantic_failure() {
        // The provider omits the blank separator after the first complete event.
        let raw = b"data: {\"usage\":{\"prompt_tokens\":17,\"completion_tokens\":3}}\r\ndata: {\"error\":\r\ndata: {\"code\":\"rate_limit_exceeded\",\"message\":\"slow down\"}}\r\n\r\n";
        let mut accumulator = SupplierUpstreamUsageAccumulator::new("openai_chat");
        for chunk in raw.chunks(3) {
            accumulator.push(chunk);
        }
        let (usage, failure) = accumulator.finish_observed(Some("model-a"));
        let usage = usage.unwrap();
        assert_eq!(usage.input_tokens, Some(17));
        assert_eq!(usage.output_tokens, Some(3));
        assert_eq!(failure.unwrap().cause, "rate_limited");
    }

    #[test]
    fn reasoning_usage_normalizes_exclusive_totals_without_double_counting() {
        for (protocol, raw, output) in [
            (
                "openai_chat",
                r#"{"prompt_tokens":32,"completion_tokens":9,"total_tokens":135,"completion_tokens_details":{"reasoning_tokens":94}}"#,
                103,
            ),
            (
                "openai_chat",
                r#"{"prompt_tokens":32,"completion_tokens":103,"total_tokens":135,"completion_tokens_details":{"reasoning_tokens":94}}"#,
                103,
            ),
            (
                "openai_responses",
                r#"{"input_tokens":32,"output_tokens":9,"total_tokens":135,"output_tokens_details":{"reasoning_tokens":94}}"#,
                103,
            ),
            (
                "openai_responses",
                r#"{"prompt_tokens":32,"completion_tokens":9,"total_tokens":135,"completion_tokens_details":{"reasoning_tokens":94}}"#,
                103,
            ),
            (
                "openai_chat",
                r#"{"prompt_tokens":32,"completion_tokens":100,"completion_tokens_details":{"reasoning_tokens":94}}"#,
                100,
            ),
            (
                "openai_chat",
                r#"{"prompt_tokens":32,"completion_tokens":100,"total_tokens":999,"completion_tokens_details":{"reasoning_tokens":94}}"#,
                100,
            ),
        ] {
            let body = format!(r#"{{"usage":{raw}}}"#);
            let usage = upstream_usage_from_body(protocol, body.as_bytes()).unwrap();
            assert_eq!(usage.output_tokens, Some(output), "{body}");
            assert_eq!(usage.lan_share_token_counts().output_tokens, Some(output));
            let stream = format!("data: {body}\n\ndata: {body}\n\n");
            for chunk_size in [1, 7, stream.len()] {
                let mut acc = SupplierUpstreamUsageAccumulator::new(protocol);
                for chunk in stream.as_bytes().chunks(chunk_size) {
                    acc.push(chunk);
                }
                assert_eq!(
                    acc.finish().unwrap(),
                    usage,
                    "{protocol}, chunk size {chunk_size}"
                );
            }
        }
    }

    #[test]
    fn anthropic_reasoning_uses_reported_details_and_preserves_unknown() {
        for thinking in [0, 94] {
            let body = format!(
                r#"{{"usage":{{"input_tokens":32,"output_tokens":103,"output_tokens_details":{{"thinking_tokens":{thinking}}}}}}}"#
            );
            let usage = upstream_usage_from_body("anthropic_messages", body.as_bytes()).unwrap();
            assert_eq!(usage.output_tokens, Some(103));
            let meter = usage
                .usage_meters
                .iter()
                .find(|m| m.meter_kind == "reasoning_tokens")
                .unwrap();
            assert_eq!(meter.quantity, thinking);
            assert!(meter.included_in_total);
        }
        let usage = upstream_usage_from_body("anthropic_messages", br#"{"usage":{"input_tokens":32,"output_tokens":103},"content":[{"type":"thinking","thinking":"A visible summary is not the billable reasoning."}]}"#).unwrap();
        assert!(
            usage
                .usage_meters
                .iter()
                .all(|m| m.meter_kind != "reasoning_tokens")
        );
    }

    #[test]
    fn anthropic_reasoning_compaction_and_final_deltas_are_not_counted_twice() {
        let start = br#"data: {"type":"message_start","message":{"usage":{"input_tokens":32,"output_tokens":20,"output_tokens_details":{"thinking_tokens":10},"iterations":[{"type":"compaction","input_tokens":1000,"output_tokens":100,"output_tokens_details":{"thinking_tokens":70}},{"type":"message","input_tokens":32,"output_tokens":20,"output_tokens_details":{"thinking_tokens":10}}]}}}

"#;
        let end = br#"data: {"type":"message_delta","usage":{"output_tokens":40,"output_tokens_details":{"thinking_tokens":30}}}

"#;
        let mut acc = SupplierUpstreamUsageAccumulator::new("anthropic_messages");
        acc.push(start);
        acc.push(end);
        acc.push(end);
        let usage = acc.finish().unwrap();
        assert_eq!(usage.output_tokens, Some(140));
        assert_eq!(usage.input_tokens, Some(1032));
        let meter = usage
            .usage_meters
            .iter()
            .find(|m| m.meter_kind == "reasoning_tokens")
            .unwrap();
        assert_eq!(meter.quantity, 100);
        assert!(meter.included_in_total);

        let mut acc = SupplierUpstreamUsageAccumulator::new("anthropic_messages");
        acc.push(start);
        acc.push(b"data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":40}}\n\n");
        let usage = acc.finish().unwrap();
        assert_eq!(usage.output_tokens, Some(140));
        assert!(
            usage
                .usage_meters
                .iter()
                .all(|meter| meter.meter_kind != "reasoning_tokens"),
            "a missing final breakdown must not reuse an earlier partial count"
        );
    }

    #[test]
    fn extracts_non_stream_usage_with_provider_inclusion_semantics() {
        let openai = upstream_usage_from_body(
            "openai_responses",
            br#"{"usage":{"input_tokens":30,"output_tokens":4,"input_tokens_details":{"cached_tokens":12,"cache_write_tokens":8}}}"#,
        )
        .unwrap();
        assert_eq!(openai.cache_read_tokens, Some(12));
        assert_eq!(openai.cache_write_tokens, Some(8));
        assert!(openai.input_tokens_include_cache_read);

        let anthropic = upstream_usage_from_body(
            "anthropic_messages",
            br#"{"usage":{"input_tokens":10,"output_tokens":2,"cache_read_input_tokens":7,"cache_creation_input_tokens":5}}"#,
        )
        .unwrap();
        assert_eq!(anthropic.cache_read_tokens, Some(7));
        assert_eq!(anthropic.cache_write_tokens, Some(5));
        assert!(!anthropic.input_tokens_include_cache_read);
        assert!(!anthropic.input_tokens_include_cache_write);
    }

    #[test]
    fn granular_anthropic_cache_write_usage_is_observed_without_total() {
        let usage = upstream_usage_from_body(
            "anthropic_messages",
            br#"{"usage":{"cache_creation":{"ephemeral_5m_input_tokens":5,"ephemeral_1h_input_tokens":7}}}"#,
        )
        .unwrap();
        assert_eq!(usage.cache_write_5m_tokens, Some(5));
        assert_eq!(usage.cache_write_1h_tokens, Some(7));
    }

    #[test]
    fn anthropic_compaction_iterations_are_aggregated_for_marketplace_usage() {
        let usage = upstream_usage_from_body(
            "anthropic_messages",
            br#"{"usage":{"input_tokens":500,"output_tokens":20,"cache_read_input_tokens":4,"iterations":[{"type":"compaction","input_tokens":60000,"output_tokens":1000,"cache_read_input_tokens":100,"cache_creation_input_tokens":12,"cache_creation":{"ephemeral_5m_input_tokens":7,"ephemeral_1h_input_tokens":5}},{"type":"message","input_tokens":500,"output_tokens":20,"cache_read_input_tokens":4,"server_tool_use":{"web_search_requests":2}}]}}"#,
        )
        .unwrap();

        assert_eq!(usage.input_tokens, Some(60_500));
        assert_eq!(usage.output_tokens, Some(1_020));
        assert_eq!(usage.cache_read_tokens, Some(104));
        assert_eq!(usage.cache_write_tokens, Some(12));
        assert_eq!(usage.cache_write_5m_tokens, Some(7));
        assert_eq!(usage.cache_write_1h_tokens, Some(5));
        assert!(usage.usage_meters.iter().any(|meter| {
            meter.meter_kind == "search_query" && meter.quantity == 2 && !meter.included_in_total
        }));
    }

    #[test]
    fn anthropic_stream_terminal_usage_keeps_compaction_iterations() {
        let mut accumulator = SupplierUpstreamUsageAccumulator::new("anthropic_messages");
        accumulator.push(br#"event: message_start
data: {"type":"message_start","message":{"usage":{"input_tokens":500,"output_tokens":1,"cache_read_input_tokens":4,"cache_creation_input_tokens":3,"cache_creation":{"ephemeral_5m_input_tokens":3,"ephemeral_1h_input_tokens":0},"iterations":[{"type":"compaction","input_tokens":60000,"output_tokens":1000,"cache_read_input_tokens":100,"cache_creation_input_tokens":12,"cache_creation":{"ephemeral_5m_input_tokens":7,"ephemeral_1h_input_tokens":5}},{"type":"message","input_tokens":500,"output_tokens":1,"cache_read_input_tokens":4,"cache_creation_input_tokens":3,"cache_creation":{"ephemeral_5m_input_tokens":3,"ephemeral_1h_input_tokens":0},"server_tool_use":{"web_search_requests":2}}]}}}

"#);
        accumulator.push(
            br#"event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":20}}

"#,
        );

        let usage = accumulator.finish().expect("stream usage");
        assert_eq!(usage.input_tokens, Some(60_500));
        assert_eq!(usage.output_tokens, Some(1_020));
        assert_eq!(usage.cache_read_tokens, Some(104));
        assert_eq!(usage.cache_write_tokens, Some(15));
        assert_eq!(usage.cache_write_5m_tokens, Some(10));
        assert_eq!(usage.cache_write_1h_tokens, Some(5));
        assert!(usage.usage_meters.iter().any(|meter| {
            meter.meter_kind == "search_query" && meter.quantity == 2 && !meter.included_in_total
        }));
    }

    #[test]
    fn preserves_anthropic_paid_web_search_across_protocol_conversion() {
        let usage = upstream_usage_from_body(
            "anthropic_messages",
            br#"{"usage":{"input_tokens":105,"output_tokens":20,"server_tool_use":{"web_search_requests":3}}}"#,
        )
        .unwrap();

        let meter = usage
            .usage_meters
            .iter()
            .find(|meter| meter.meter_kind == "search_query")
            .expect("search query meter");
        assert_eq!(meter.unit, "per_1k_queries");
        assert_eq!(meter.quantity, 3);
        assert!(!meter.included_in_total);
    }

    #[test]
    fn fragmented_stream_usage_keeps_terminal_cache_counters() {
        let mut accumulator = SupplierUpstreamUsageAccumulator::new("openai_chat");
        accumulator.push(b"data: {\"choices\":[]}\n\nda");
        accumulator.push(b"ta: {\"usage\":{\"prompt_tokens\":20,\"completion_tokens\":3,\"prompt_tokens_details\":{\"cached_tokens\":8,\"cache_write_tokens\":4}}}\n\n");
        let usage = accumulator.finish().unwrap();
        assert_eq!(usage.input_tokens, Some(20));
        assert_eq!(usage.output_tokens, Some(3));
        assert_eq!(usage.cache_read_tokens, Some(8));
        assert_eq!(usage.cache_write_tokens, Some(4));
    }

    #[test]
    fn long_subscription_keeps_first_failure_and_only_the_current_event() {
        let mut stream = SupplierUpstreamUsageAccumulator::new("openai_responses");
        let error = b"data: {\"type\":\"error\",\"error\":{\"code\":\"server_is_overloaded\",\"message\":\"busy\"}}\r\n\r\n";
        for byte in error.chunks(1) {
            stream.push(byte);
        }
        let delta = format!("data: {{\"type\":\"response.output_text.delta\",\"delta\":\"{}\"}}\n\n", "x".repeat(4096));
        for _ in 0..1024 {
            stream.push(delta.as_bytes());
        }
        let event = stream.event.as_ref().unwrap();
        assert_eq!(event.len(), 0);
        assert!(event.memory_capacity() <= 2 * delta.len());
        stream.push(b"data: {\"type\":\"error\",\"error\":{\"code\":\"invalid_api_key\"}}\n\ndata: {\"response\":{\"usage\":{\"input_tokens\":11,\"output_tokens\":0}}}");
        let (usage, error, terminal) = stream.finish_subscription();
        let usage = usage.unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens), (Some(11), Some(0)));
        assert_eq!(error.unwrap()["error_kind"], "provider_overload");
        assert!(!terminal);
    }

    #[test]
    fn large_terminal_event_spools_output_and_reads_only_provider_usage() {
        let mut stream = SupplierUpstreamUsageAccumulator::new("openai_responses");
        stream.push(br#"data: {"type":"response.completed","response":{"output":["#);
        let item = br#"{"usage":{"input_tokens":999999,"output_tokens":444},"text":"ignore"}, "#;
        for _ in 0..(SUPPLIER_MESSAGE_MEMORY_BYTES / item.len() + 1) {
            stream.push(item);
        }
        assert!(matches!(stream.event.as_ref().unwrap().storage, tempfile::SpooledData::OnDisk(_)));
        stream.push(br#"{}],"usage":{"input_tokens":11,"output_tokens":0,"input_tokens_details":{"cached_tokens":7}}}}"#);
        let (usage, error, terminal) = stream.finish_subscription();
        let usage = usage.unwrap();
        assert!(terminal && error.is_none());
        assert_eq!((usage.input_tokens, usage.output_tokens, usage.cache_read_tokens), (Some(11), Some(0), Some(7)));
    }

    #[test]
    fn large_failed_event_keeps_the_provider_error_and_the_following_usage_line() {
        let filler = "x".repeat(SUPPLIER_MESSAGE_MEMORY_BYTES + 1);
        for (protocol, failed) in [
            ("openai_responses", serde_json::json!({"type":"response.failed","response":{
                "output":[{"text":&filler}],"error":{"code":"rate_limit_exceeded","message":"fixture quota"}
            }})),
            ("openai_chat", serde_json::json!({"choices":[{"delta":{"content":&filler}},{
                "finish_reason":"error","error":{"code":"rate_limit_exceeded","message":"fixture quota"}
            }]})),
        ] {
            let mut stream = SupplierUpstreamUsageAccumulator::new(protocol);
            let event = format!("data: {failed}\ndata: {{\"usage\":{{\"input_tokens\":19,\"prompt_tokens\":19}}}}\n\n");
            for chunk in event.as_bytes().chunks(8191) {
                stream.push(chunk);
            }
            let (usage, error, seen) = stream.finish_subscription();
            assert_eq!(usage.unwrap().input_tokens, Some(19));
            assert_eq!(seen, protocol == "openai_responses");
            let error = error.unwrap();
            assert_eq!(error["error_kind"], "rate_limited");
            assert!(serde_json::to_vec(&error).unwrap().len() < 4096);
        }
    }

    #[test]
    fn irregular_optional_fields_do_not_hide_large_receipts() {
        for size in [MAX_UPSTREAM_USAGE_LINE_BYTES + 1, SUPPLIER_MESSAGE_MEMORY_BYTES + 1] {
            let event = serde_json::json!({"type":"response.completed", "choices":null,
                "body":{"error":"plain provider detail"}, "status_details":[], "error":false,
                "message":"x".repeat(size), "response":{"usage":{"input_tokens":27,"output_tokens":3}}});
            let mut stream = SupplierUpstreamUsageAccumulator::new("openai_responses");
            for part in format!("data: {event}\n\n").as_bytes().chunks(8191) { stream.push(part); }
            let (usage, error, terminal) = stream.finish_subscription();
            assert!(terminal && error.is_none());
            let usage = usage.unwrap();
            assert_eq!((usage.input_tokens, usage.output_tokens), (Some(27), Some(3)));
        }
    }

    #[test]
    fn fragmented_long_event_keeps_terminal_usage_without_final_newline() {
        let body = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{}\"}}}}]}}\r\n\r\ndata: {{\"usage\":{{\"prompt_tokens\":20,\"completion_tokens\":3,\"prompt_tokens_details\":{{\"cached_tokens\":8,\"cache_write_tokens\":4}}}}}}",
            "x".repeat(512 * 1024)
        );
        for chunk_size in [127, 1024, body.len()] {
            let mut accumulator = SupplierUpstreamUsageAccumulator::new("openai_chat");
            for chunk in body.as_bytes().chunks(chunk_size) {
                accumulator.push(chunk);
            }
            let usage = accumulator.finish().unwrap();
            assert_eq!(usage.input_tokens, Some(20));
            assert_eq!(usage.output_tokens, Some(3));
            assert_eq!(usage.cache_read_tokens, Some(8));
            assert_eq!(usage.cache_write_tokens, Some(4));
        }
    }

    #[test]
    fn extracts_wrapped_gemini_usage_from_sse() {
        let usage = upstream_usage_from_response(
            "gemini_native",
            b"data: {\"response\":{\"usageMetadata\":{\"promptTokenCount\":30,\"candidatesTokenCount\":4,\"cachedContentTokenCount\":12}}}\n\n",
        )
        .unwrap();
        assert_eq!(usage.input_tokens, Some(30));
        assert_eq!(usage.output_tokens, Some(4));
        assert_eq!(usage.cache_read_tokens, Some(12));
    }

    #[test]
    fn preserves_multimodal_usage_across_protocol_conversion() {
        let usage = upstream_usage_from_body(
            "gemini_native",
            br#"{"usageMetadata":{"promptTokenCount":100,"cachedContentTokenCount":20,"candidatesTokenCount":12,"toolUsePromptTokenCount":12,"promptTokensDetails":[{"modality":"TEXT","tokenCount":10},{"modality":"IMAGE","tokenCount":20},{"modality":"AUDIO","tokenCount":15},{"modality":"VIDEO","tokenCount":25},{"modality":"DOCUMENT","tokenCount":30}],"cacheTokensDetails":[{"modality":"TEXT","tokenCount":2},{"modality":"IMAGE","tokenCount":4},{"modality":"AUDIO","tokenCount":6},{"modality":"VIDEO","tokenCount":5},{"modality":"DOCUMENT","tokenCount":3}],"toolUsePromptTokensDetails":[{"modality":"TEXT","tokenCount":5},{"modality":"IMAGE","tokenCount":7}],"candidatesTokensDetails":[{"modality":"AUDIO","tokenCount":7},{"modality":"IMAGE","tokenCount":5}]}}"#,
        )
        .unwrap();

        let meters = usage
            .usage_meters
            .iter()
            .map(|meter| (meter.meter_kind.as_str(), meter.quantity))
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(meters.get("image_input_tokens"), Some(&20));
        assert_eq!(meters.get("audio_input_tokens"), Some(&15));
        assert_eq!(meters.get("video_input_tokens"), Some(&25));
        assert_eq!(meters.get("document_input_tokens"), Some(&30));
        assert_eq!(meters.get("audio_output_tokens"), Some(&7));
        assert_eq!(meters.get("image_output_tokens"), Some(&5));
        assert_eq!(meters.get("cached_audio_input_tokens"), Some(&6));
        assert_eq!(meters.get("cached_image_input_tokens"), Some(&4));
        assert_eq!(meters.get("cached_video_input_tokens"), Some(&5));
        assert_eq!(meters.get("cached_document_input_tokens"), Some(&3));
        assert_eq!(meters.get("tool_input_tokens"), Some(&12));
        assert_eq!(meters.get("tool_image_input_tokens"), Some(&7));
    }

    #[test]
    fn preserves_gemini_embedding_input_details_without_combining_aliases() {
        let singular = serde_json::json!([
            {"modality":"IMAGE","tokenCount":20},
            {"modality":"AUDIO","tokenCount":15},
            {"modality":"VIDEO","tokenCount":25},
            {"modality":"DOCUMENT","tokenCount":30}
        ]);
        for (name, plural, expected) in [
            ("singular", None, [20, 15, 25, 30]),
            (
                "plural_precedence",
                Some(serde_json::json!([{"modality":"IMAGE","tokenCount":7}])),
                [7, 0, 0, 0],
            ),
            ("empty_plural_precedence", Some(serde_json::json!([])), [0; 4]),
            (
                "zero_plural_precedence",
                Some(serde_json::json!([{"modality":"IMAGE","tokenCount":0}])),
                [0; 4],
            ),
        ] {
            let mut metadata = serde_json::json!({
                "promptTokenCount":100,
                "promptTokenDetails":singular
            });
            if let Some(plural) = plural {
                metadata["promptTokensDetails"] = plural;
            }
            for wrapped in [false, true] {
                let body = serde_json::json!({
                    "embedding":{"values":[0.1]},
                    "usageMetadata":metadata
                });
                let body = if wrapped {
                    serde_json::json!({"response":body})
                } else {
                    body
                };
                let usage = upstream_usage_from_body(
                    "gemini_native",
                    &serde_json::to_vec(&body).unwrap(),
                )
                .unwrap();
                assert_eq!(usage.input_tokens, Some(100), "{name} wrapped={wrapped}");
                let mut expected_count = 0;
                for (kind, quantity) in [
                    "image_input_tokens",
                    "audio_input_tokens",
                    "video_input_tokens",
                    "document_input_tokens",
                ]
                .into_iter()
                .zip(expected)
                {
                    let meter = usage
                        .usage_meters
                        .iter()
                        .find(|meter| meter.meter_kind == kind);
                    if quantity == 0 {
                        assert!(meter.is_none(), "{name} wrapped={wrapped}: {kind}");
                        continue;
                    }
                    expected_count += 1;
                    let meter = meter.expect("input modality meter");
                    assert_eq!(meter.quantity, quantity, "{name} wrapped={wrapped}: {kind}");
                    assert_eq!(meter.unit, "per_1m_tokens");
                    assert_eq!(meter.quantity_scale, 1);
                    assert!(meter.included_in_total);
                }
                assert_eq!(
                    usage.usage_meters.len(),
                    expected_count,
                    "{name} wrapped={wrapped}"
                );
            }
        }
    }

    #[test]
    fn preserves_gemini_live_audio_video_and_reasoning_usage() {
        let usage = upstream_usage_from_body(
            "gemini_native",
            br#"{"usageMetadata":{"promptTokenCount":90,"responseTokenCount":30,"cachedContentTokenCount":10,"thoughtsTokenCount":4,"promptTokensDetails":[{"modality":"AUDIO","tokenCount":50},{"modality":"VIDEO","tokenCount":20}],"cacheTokensDetails":[{"modality":"AUDIO","tokenCount":8},{"modality":"VIDEO","tokenCount":2}],"responseTokensDetails":[{"modality":"AUDIO","tokenCount":25}]}}"#,
        )
        .unwrap();

        assert_eq!(usage.input_tokens, Some(90));
        assert_eq!(usage.output_tokens, Some(30));
        assert_eq!(usage.cache_read_tokens, Some(10));
        for (kind, quantity, included) in [
            ("audio_input_tokens", 50, true),
            ("video_input_tokens", 20, true),
            ("cached_audio_input_tokens", 8, true),
            ("cached_video_input_tokens", 2, true),
            ("audio_output_tokens", 25, true),
            ("reasoning_tokens", 4, false),
        ] {
            let meter = usage
                .usage_meters
                .iter()
                .find(|meter| meter.meter_kind == kind)
                .unwrap_or_else(|| panic!("missing {kind}"));
            assert_eq!(meter.quantity, quantity);
            assert_eq!(meter.included_in_total, included);
        }
    }

    #[test]
    fn preserves_gemini_interactions_usage_and_grounding_across_conversion() {
        let usage = upstream_usage_from_body(
            "gemini_native",
            br#"{"interaction":{"usage":{"total_input_tokens":50,"total_output_tokens":11,"total_cached_tokens":12,"total_thought_tokens":7,"total_tool_use_tokens":7,"input_tokens_by_modality":[{"modality":"image","tokens":4},{"modality":"audio","tokens":6},{"modality":"video","tokens":5},{"modality":"document","tokens":5}],"cached_tokens_by_modality":[{"modality":"audio","tokens":2},{"modality":"document","tokens":2}],"tool_use_tokens_by_modality":[{"modality":"image","tokens":2},{"modality":"document","tokens":1}],"output_tokens_by_modality":[{"modality":"audio","tokens":2},{"modality":"image","tokens":2}],"grounding_tool_count":[{"type":"google_search","count":3},{"type":"google_maps","count":2}]}}}"#,
        )
        .unwrap();

        assert_eq!(usage.input_tokens, Some(50));
        assert_eq!(usage.output_tokens, Some(11));
        assert_eq!(usage.cache_read_tokens, Some(12));
        for (kind, qualifier, quantity) in [
            ("image_input_tokens", "", 4),
            ("audio_input_tokens", "", 6),
            ("video_input_tokens", "", 5),
            ("document_input_tokens", "", 5),
            ("audio_output_tokens", "", 2),
            ("image_output_tokens", "", 2),
            ("cached_audio_input_tokens", "", 2),
            ("cached_document_input_tokens", "", 2),
            ("tool_input_tokens", "", 7),
            ("tool_image_input_tokens", "", 2),
            ("tool_document_input_tokens", "", 1),
            ("reasoning_tokens", "", 7),
            ("search_query", "google_search", 3),
            ("search_query", "google_maps", 2),
        ] {
            let meter = usage
                .usage_meters
                .iter()
                .find(|meter| meter.meter_kind == kind && meter.qualifier == qualifier)
                .unwrap_or_else(|| panic!("missing {kind}:{qualifier}"));
            assert_eq!(meter.quantity, quantity);
        }
    }

    #[test]
    fn preserves_realtime_singular_details_and_cached_modalities() {
        let usage = upstream_usage_from_body(
            "openai_responses",
            br#"{"response":{"usage":{"input_tokens":80,"output_tokens":20,"input_token_details":{"cached_tokens":12,"audio_tokens":30,"image_tokens":10,"cached_tokens_details":{"audio_tokens":8,"image_tokens":4}},"output_token_details":{"audio_tokens":15}}}}"#,
        )
        .unwrap();

        assert_eq!(usage.cache_read_tokens, Some(12));
        let meters = usage
            .usage_meters
            .iter()
            .map(|meter| (meter.meter_kind.as_str(), meter.quantity))
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(meters.get("audio_input_tokens"), Some(&30));
        assert_eq!(meters.get("image_input_tokens"), Some(&10));
        assert_eq!(meters.get("audio_output_tokens"), Some(&15));
        assert_eq!(meters.get("cached_audio_input_tokens"), Some(&8));
        assert_eq!(meters.get("cached_image_input_tokens"), Some(&4));
    }

    #[tokio::test]
    #[ignore = "defaults to a bounded live request budget; an explicit env override permits at most four"]
    async fn live_cache_usage_bounded_request_budget() -> Result<()> {
        super::require_manual_cache_probe()?;
        let Some(provider) = std::env::var("CONST_API_LIVE_CACHE_PROVIDER")
            .ok()
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| {
                matches!(
                    value.as_str(),
                    "openai"
                        | "antigravity"
                        | "claude"
                        | "grok"
                        | "cursor"
                        | "kiro"
                        | "copilot"
                        | "openrouter"
                )
            })
        else {
            eprintln!("live cache test skipped: CONST_API_LIVE_CACHE_PROVIDER is not set");
            return Ok(());
        };
        let config_path = std::env::var_os("CONST_API_LIVE_CACHE_CONFIG_PATH")
            .map(std::path::PathBuf::from)
            .context("CONST_API_LIVE_CACHE_CONFIG_PATH is required")?;
        let config = crate::config::load_config_from_path(&config_path)?;
        let channel = config
            .channels
            .iter()
            .find(|channel| {
                matches!(
                    &channel.v2.executor,
                    ChannelExecutorLocator::RetainedSubscription {
                        provider: candidate
                    } if candidate.trim().eq_ignore_ascii_case(&provider)
                ) || (provider == "copilot"
                    && channel.source_driver()
                        == crate::source_driver::SourceDriverId::CopilotSubscription)
                    || (provider == "openrouter"
                        && channel.source_driver()
                            == crate::source_driver::SourceDriverId::Openrouter)
            })
            .with_context(|| format!("no configured {provider} channel"))?;
        let model = std::env::var("CONST_API_LIVE_CACHE_MODEL")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .or_else(|| {
                (!channel.upstream_model.trim().is_empty())
                    .then(|| channel.upstream_model.trim().to_string())
            })
            .or_else(|| channel.models.first().cloned())
            .context("live cache model is unavailable")?;
        if !channel.models.iter().any(|candidate| candidate == &model) {
            anyhow::bail!("model {model} is not declared by the selected {provider} channel");
        }
        let minimum_attempts = 2;
        let attempt_budget = match std::env::var("CONST_API_LIVE_CACHE_ATTEMPTS") {
            Ok(value) => {
                let parsed = value
                    .trim()
                    .parse::<usize>()
                    .with_context(|| {
                        format!(
                            "CONST_API_LIVE_CACHE_ATTEMPTS must be an integer from {minimum_attempts} to 4 for {provider}"
                        )
                    })?;
                if !(minimum_attempts..=4).contains(&parsed) {
                    anyhow::bail!(
                        "CONST_API_LIVE_CACHE_ATTEMPTS must be from {minimum_attempts} to 4 for {provider}"
                    );
                }
                parsed
            }
            // Gemini implicit caching can need one request to populate the cache and
            // another before the cached prefix becomes visible in usage metadata.
            // Three attempts avoids treating that normal warm-up as unsupported.
            Err(_) if provider == "antigravity" => 3,
            Err(_) => 2,
        };
        let openai_identity_profile = std::env::var("CONST_API_LIVE_CACHE_OPENAI_IDENTITY")
            .ok()
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "current".to_string());
        if provider != "openai" && openai_identity_profile != "current" {
            anyhow::bail!(
                "CONST_API_LIVE_CACHE_OPENAI_IDENTITY only applies to the openai provider"
            );
        }
        if !matches!(
            openai_identity_profile.as_str(),
            "current" | "legacy-2026-03"
        ) {
            anyhow::bail!("CONST_API_LIVE_CACHE_OPENAI_IDENTITY must be current or legacy-2026-03");
        }
        let case_id = std::env::var("CONST_API_LIVE_CACHE_CASE_ID")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "baseline".to_string());
        if case_id.len() > 64
            || !case_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            anyhow::bail!(
                "CONST_API_LIVE_CACHE_CASE_ID must contain at most 64 ASCII letters, digits, '-' or '_'"
            );
        }

        let repetitions = match provider.as_str() {
            "openai" => 110,
            // Keep the shared prefix comfortably above Gemini 3.7 Flash's 4K
            // eligibility floor. The previous near-threshold sample could produce
            // no reusable cache segment even when implicit caching was working.
            "antigravity" => 400,
            _ => 240,
        };
        let stable_prefix = format!(
            "CONST API cache acceptance context {case_id}. Keep this exact prefix unchanged. \
             Routing identity, provider account, actual model, and target protocol must remain stable. "
        )
        .repeat(repetitions);
        let identity_digest = hex::encode(Sha256::digest(
            format!("const-api-live-cache:{case_id}").as_bytes(),
        ));
        let history_marker = &identity_digest[..8];
        let system_marker = &identity_digest[8..16];
        let prompt = if provider == "cursor" {
            format!(
                "{stable_prefix}\nThe synthetic history marker is {history_marker}. Remember it for later. Reply with exactly: OK"
            )
        } else {
            format!("{stable_prefix}\nReply with exactly: OK")
        };
        let cache_session_id = format!(
            "{}-{}-{}-{}-{}",
            &identity_digest[0..8],
            &identity_digest[8..12],
            &identity_digest[12..16],
            &identity_digest[16..20],
            &identity_digest[20..32]
        );
        let cache_thread_id = format!(
            "{}-{}-{}-{}-{}",
            &identity_digest[32..40],
            &identity_digest[40..44],
            &identity_digest[44..48],
            &identity_digest[48..52],
            &identity_digest[52..64]
        );
        let installation_id = "019c050c-8cc0-7c31-a9c2-0c7d696f7d18";
        let openai_client_metadata = if openai_identity_profile == "legacy-2026-03" {
            serde_json::json!({
                "x-codex-installation-id": installation_id
            })
        } else {
            serde_json::json!({
                "session_id": cache_session_id,
                "thread_id": cache_thread_id,
                "x-codex-installation-id": installation_id,
                "x-codex-window-id": format!("{cache_thread_id}:0")
            })
        };
        let (path, bodies) = match provider.as_str() {
            "openai" | "grok" => {
                let mut input = vec![serde_json::json!({
                    // Exercise implicit-message ID normalization on the real
                    // endpoint while retaining the same prefix in later turns.
                    "id": "item_cache_acceptance",
                    "role": "user",
                    "content": [{"type": "input_text", "text": prompt}]
                })];
                let mut bodies = Vec::with_capacity(attempt_budget);
                for attempt in 1..=attempt_budget {
                    if attempt > 1 {
                        input.push(serde_json::json!({
                            "role": "assistant",
                            "content": [{"type": "output_text", "text": "OK"}]
                        }));
                        input.push(serde_json::json!({
                            "role": "user",
                            "content": [{
                                "type": "input_text",
                                "text": format!("cache follow-up {attempt}; reply exactly OK")
                            }]
                        }));
                    }
                    let mut body = serde_json::json!({
                        "model": model,
                        "input": input,
                        "max_output_tokens": 16,
                        "prompt_cache_key": cache_session_id,
                        "store": false,
                        "stream": false
                    });
                    if provider == "openai" {
                        body["client_metadata"] = openai_client_metadata.clone();
                    }
                    bodies.push(body.to_string());
                }
                ("/v1/responses", bodies)
            }
            "claude" => {
                let mut messages = vec![serde_json::json!({
                    "role": "user",
                    "content": [{"type": "text", "text": prompt}]
                })];
                let mut bodies = Vec::with_capacity(attempt_budget);
                for attempt in 1..=attempt_budget {
                    if attempt > 1 {
                        messages.push(serde_json::json!({"role": "assistant", "content": "OK"}));
                        messages.push(serde_json::json!({
                            "role": "user",
                            "content": format!("cache follow-up {attempt}; reply exactly OK")
                        }));
                    }
                    bodies.push(serde_json::json!({
                        "model": model,
                        "cache_control": {"type": "ephemeral"},
                        "messages": messages,
                        "metadata": {
                            "user_id": serde_json::json!({
                                "device_id": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                                "account_uuid": "",
                                "session_id": cache_session_id
                            }).to_string()
                        },
                        "max_tokens": 16,
                        "stream": false
                    }).to_string());
                }
                ("/v1/messages", bodies)
            }
            _ => {
                let mut messages = vec![serde_json::json!({"role": "user", "content": prompt})];
                let mut bodies = Vec::with_capacity(attempt_budget);
                for attempt in 1..=attempt_budget {
                    if attempt > 1 {
                        messages.push(serde_json::json!({"role": "assistant", "content": "OK"}));
                        messages.push(serde_json::json!({
                            "role": "user",
                            "content": if provider == "cursor" {
                                "Return only the synthetic history marker and the rule marker from the supplied context, separated by a space. Do not guess if either is unavailable.".to_string()
                            } else {
                                format!("cache follow-up {attempt}; reply exactly OK")
                            }
                        }));
                    }
                    bodies.push(
                        serde_json::json!({
                            "model": model,
                            "messages": messages,
                            "max_tokens": if provider == "cursor" { 64 } else { 16 },
                            "stream": false
                        })
                        .to_string(),
                    );
                }
                ("/v1/chat/completions", bodies)
            }
        };
        let supplier = crate::config::supplier_from_channel(channel);
        let client = crate::http_client::channel_client(channel.v2.use_system_proxy)?;
        let legacy_openai_auth =
            if provider == "openai" && openai_identity_profile == "legacy-2026-03" {
                let (token, credential, _) =
                    ensure_openai_subscription_access_token(&client, channel).await?;
                Some((token, credential))
            } else {
                None
            };
        let mut reports = Vec::with_capacity(attempt_budget);
        let mut cursor_replies = Vec::<String>::new();
        for attempt in 1..=attempt_budget {
            let body = if provider == "cursor" {
                let mut value: serde_json::Value = serde_json::from_str(&bodies[attempt - 1])?;
                let messages = value["messages"].as_array_mut().unwrap();
                for (message, reply) in messages
                    .iter_mut()
                    .filter(|m| m["role"] == "assistant")
                    .zip(&cursor_replies)
                {
                    message["content"] = serde_json::json!(reply);
                }
                messages.insert(0, serde_json::json!({"role":"system", "content":format!("The rule marker is {system_marker}. When asked for it, return that exact value.")}));
                value.to_string()
            } else {
                bodies[attempt - 1].clone()
            };
            let body = &body;
            let body_sha256 = hex::encode(Sha256::digest(body.as_bytes()));
            let started = std::time::Instant::now();
            if let Some((token, credential)) = legacy_openai_auth.as_ref() {
                let upstream_body = json_body_with_stream(body, true)?;
                let prepared = prepare_codex_subscription_endpoint_request(
                    &supplier,
                    &upstream_body,
                    false,
                    &model,
                    Some(&cache_session_id),
                    None,
                )?;
                let mut request = openai_subscription_response_request(
                    &client,
                    &codex_responses_url(),
                    token,
                    credential,
                    prepared.body,
                    None,
                )?
                .build()?;
                for name in ["session-id", "thread-id", "x-client-request-id"] {
                    request.headers_mut().remove(name);
                }
                request.headers_mut().insert(
                    reqwest::header::HeaderName::from_static("session_id"),
                    reqwest::header::HeaderValue::from_str(&cache_session_id)?,
                );
                let response = client.execute(request).await?;
                let status = response.status().as_u16();
                let raw = response.bytes().await?;
                if !(200..300).contains(&status) {
                    anyhow::bail!(
                        "{provider} live cache attempt {attempt} failed: status={status}"
                    );
                }
                let usage = upstream_usage_from_response("openai_responses", &raw)
                    .context("legacy OpenAI response did not expose upstream usage")?;
                println!(
                    "provider={provider} model={model} identity={openai_identity_profile} case={case_id} attempt={attempt} body_sha256={body_sha256} input_tokens={:?} output_tokens={:?} cache_read_tokens={:?} cache_write_tokens={:?} elapsed_ms={} fault_codes=[]",
                    usage.input_tokens,
                    usage.output_tokens,
                    usage.cache_read_tokens,
                    usage.cache_write_tokens,
                    started.elapsed().as_millis(),
                );
                reports.push(usage);
                continue;
            }
            let payload = if matches!(provider.as_str(), "copilot" | "openrouter") {
                use crate::channel_executor::{ChannelRequest, execute_channel_request};
                let execution = execute_channel_request(
                    &client,
                    channel,
                    ChannelRequest {
                        method: reqwest::Method::POST,
                        path: path.into(),
                        raw_query: String::new(),
                        has_query: false,
                        headers: reqwest::header::HeaderMap::new(),
                        body: body.clone().into(),
                        stream_requested: Some(false),
                        selected_upstream_model: Some(model.clone()),
                        selected_target_protocol: None,
                        cache_identity: Some(cache_session_id.clone()),
                        safety_identifier: None,
                    },
                )
                .await?;
                let status = execution.response.status().as_u16();
                let content_type = response_content_type(&execution.response);
                let raw = execution.response.text().await?;
                let usage =
                    upstream_usage_from_response(&execution.target_protocol, raw.as_bytes());
                let mut payload = http_response_payload(status, &content_type, raw);
                attach_upstream_usage(&mut payload, usage.as_ref());
                payload
            } else {
                // Exercise the same stable ingress identity as local/platform
                // requests, including native Cursor/Kiro tool conversation IDs.
                forward_subscription_supplier_request_with_capacity(
                    &client,
                    &supplier,
                    path,
                    body,
                    false,
                    None,
                    None,
                    Some(&cache_session_id),
                    None,
                )
                .await
            };
            let wire = crate::surface_wire::SurfaceEnvelope::from_payload(&payload)?;
            let status = wire.status.unwrap_or_default();
            if !(200..300).contains(&status) {
                let kind = payload
                    .get("error_kind")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown");
                let response_excerpt = wire
                    .body
                    .utf8()
                    .unwrap_or("<non-UTF-8 response>")
                    .chars()
                    .take(600)
                    .collect::<String>();
                anyhow::bail!(
                    "{provider} live cache attempt {attempt} failed: status={status} kind={kind} body={response_excerpt}"
                );
            }
            if provider == "cursor" {
                let response: serde_json::Value = serde_json::from_str(wire.body.utf8()?)?;
                let text = response["choices"][0]["message"]["content"]
                    .as_str()
                    .unwrap_or("");
                let history_verified = attempt == 1 || text.contains(history_marker);
                let rules_verified = attempt == 1 || text.contains(system_marker);
                println!(
                    "provider=cursor attempt={attempt} history_verified={history_verified} rules_verified={rules_verified} response_chars={}",
                    text.len()
                );
                if !history_verified || !rules_verified {
                    // This opt-in test sends only the synthetic cache fixture.
                    println!(
                        "Cursor synthetic history reply: {}",
                        text.chars().take(240).collect::<String>()
                    );
                    anyhow::bail!(
                        "Cursor did not retain the synthetic history/rule markers on attempt {attempt}"
                    );
                }
                cursor_replies.push(text.to_string());
            }
            if provider == "openrouter" {
                let response: serde_json::Value = serde_json::from_str(wire.body.utf8()?)?;
                println!(
                    "OpenRouter route: attempt={attempt} provider={} model={} response_id={}",
                    response["provider"].as_str().unwrap_or("not_reported"),
                    response["model"].as_str().unwrap_or("not_reported"),
                    response["id"].as_str().unwrap_or("not_reported")
                );
            }
            let usage: SupplierUpstreamUsage = match payload.get(SUPPLIER_UPSTREAM_USAGE_FIELD) {
                Some(value) => serde_json::from_value(value.clone())?,
                // Kiro reports credits rather than token counters. Do not read
                // the public response's estimates as real cache measurements.
                None if provider == "kiro" => SupplierUpstreamUsage::new("kiro"),
                None => anyhow::bail!("provider response did not expose upstream usage"),
            };
            let fault_codes = payload
                .get(IMPROVEMENT_FAULTS_FIELD)
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|fault| fault.get("code").and_then(serde_json::Value::as_str))
                .collect::<Vec<_>>();
            println!(
                "provider={provider} model={model} identity={openai_identity_profile} case={case_id} attempt={attempt} body_sha256={body_sha256} input_tokens={:?} output_tokens={:?} cache_read_tokens={:?} cache_write_tokens={:?} credits={:?} elapsed_ms={} fault_codes={fault_codes:?}",
                usage.input_tokens,
                usage.output_tokens,
                usage.cache_read_tokens,
                usage.cache_write_tokens,
                payload.get("kiro_usage_credits"),
                started.elapsed().as_millis(),
            );
            reports.push(usage);
        }
        if reports
            .iter()
            .all(|usage| usage.cache_read_tokens.is_none())
        {
            println!(
                "provider={provider} model={model} cache_read_tokens=not_reported; cache hit rate cannot be measured from these responses"
            );
            return Ok(());
        }
        if reports
            .iter()
            .skip(1)
            .all(|usage| usage.cache_read_tokens.unwrap_or_default() == 0)
        {
            anyhow::bail!(
                "{provider} attempts 2..={attempt_budget} observed no cache read in this run; implicit cache population is nondeterministic, so this does not prove that caching is unsupported"
            );
        }
        Ok(())
    }
}
