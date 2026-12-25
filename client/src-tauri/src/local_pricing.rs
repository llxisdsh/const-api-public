use crate::{
    model::{ChannelCapabilityProfile, ChannelConfig},
    source_driver::SourceDriverId,
};
use anyhow::{Context, Result, anyhow};
use serde::Deserialize;
use std::{
    collections::HashMap,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use warp::{Reply, http::StatusCode};

pub(crate) const DEFAULT_DISPLAY_CNY_PER_USD: f64 = 7.0;
pub(crate) const MAX_INPUT_PRICE_USD_LIMIT: f64 = 1_000_000.0;
pub(crate) const INPUT_PRICE_LIMIT_EPSILON: f64 = 1e-9;

pub(crate) const PRICED_PLATFORM_PREFIX: &str = "/_const/priced";
pub(crate) const MAX_INPUT_PRICE_USD_HEADER: &str = "x-const-api-max-input-price-usd";
pub(crate) const PLATFORM_LOWEST_INPUT_PRICE_USD_HEADER: &str = "x-const-lowest-input-price-usd";
pub(crate) const PLATFORM_LOWEST_INPUT_PRICE_MODEL_HEADER: &str =
    "x-const-lowest-input-price-model";

static DISPLAY_CNY_PER_USD_BITS: AtomicU64 = AtomicU64::new(DEFAULT_DISPLAY_CNY_PER_USD.to_bits());

// Read the signed price document and the packaged fallback with the same parser.
// Keep only rules with a real USD price per million input tokens.
#[derive(Deserialize)]
struct PricingDocument {
    schema_version: u32,
    version_id: String,
    currency: String,
    #[serde(default)]
    aliases: Vec<PriceAlias>,
    #[serde(default)]
    variant_rules: Vec<VariantRule>,
    text_prices: Vec<PriceRule>,
}

#[derive(Deserialize)]
struct PriceAlias {
    public_model: String,
    billing_model: String,
    #[serde(default)]
    provider_hint: String,
    enabled: bool,
}

#[derive(Debug, Deserialize)]
struct VariantRule {
    suffix: String,
    mode: String,
    enabled: bool,
    #[serde(default)]
    input_usd: f64,
    #[serde(default)]
    multiplier: f64,
}

#[derive(Deserialize)]
struct PriceComponent {
    meter_kind: String,
    unit: String,
    #[serde(default)]
    qualifier: String,
    price_usd: Option<f64>,
}

fn input_component(components: &[PriceComponent], endpoint: &str) -> Option<f64> {
    components
        .iter()
        .find(|price| {
            (price.meter_kind == "input_tokens"
                || (endpoint == "embedding" && price.meter_kind == "embedding_tokens"))
                && price.unit == "per_1m_tokens"
                && price.qualifier.is_empty()
        })
        .and_then(|price| price.price_usd)
}

#[derive(Deserialize)]
struct PriceRule {
    provider: String,
    model: String,
    #[serde(default)]
    endpoint_kind: String,
    #[serde(default)]
    service_mode: String,
    #[serde(default)]
    region: String,
    #[serde(default)]
    context_min_tokens: u64,
    #[serde(default)]
    context_max_tokens: u64,
    #[serde(default)]
    components: Vec<PriceComponent>,
    input_usd: Option<f64>,
    daily_pricing: Option<DailyPricing>,
}

#[derive(Deserialize)]
struct DailyPricing {
    effective_from: String,
    timezone: String,
    default_period: String,
    periods: Vec<DailyPeriod>,
    windows: Vec<DailyWindow>,
}

#[derive(Deserialize)]
struct DailyPeriod {
    id: String,
    prices: Vec<PriceComponent>,
}

#[derive(Deserialize)]
struct DailyWindow {
    start: String,
    end: String,
    #[serde(default)]
    weekdays: Vec<String>,
    period: String,
}

#[derive(Debug, Clone)]
struct DailyPricingWindow {
    start_minute: u16,
    end_minute: u16,
    weekdays: [bool; 7],
    input_usd: f64,
}

#[derive(Debug, Clone)]
struct DailyPricingSchedule {
    effective_from: Option<OffsetDateTime>,
    default_input_usd: f64,
    windows: Vec<DailyPricingWindow>,
}

#[derive(Debug, Clone)]
struct InputPriceRule {
    provider: String,
    model_pattern: String,
    endpoint_kind: String,
    service_mode: String,
    region: String,
    min_context_tokens: u64,
    max_context_tokens: u64,
    input_usd: f64,
    daily_pricing: Option<DailyPricingSchedule>,
}

#[derive(Debug, Default)]
pub(crate) struct InputPriceCatalog {
    aliases: HashMap<String, Vec<(String, String)>>,
    variant_rules: Vec<VariantRule>,
    exact: HashMap<String, Vec<usize>>,
    prefixes: Vec<(String, usize)>,
    rules: Vec<InputPriceRule>,
}

impl InputPriceCatalog {
    pub(crate) fn parse(raw: &[u8], version_id: &str) -> Result<Arc<Self>> {
        let doc: PricingDocument =
            serde_json::from_slice(raw).context("parse input price catalog")?;
        anyhow::ensure!(
            doc.schema_version == 1 && doc.currency == "USD" && doc.version_id == version_id,
            "input price catalog schema, currency or version mismatch"
        );
        let mut catalog = Self::default();
        for alias in doc.aliases.into_iter().filter(|alias| alias.enabled) {
            let public_key = alias.public_model.trim().to_ascii_lowercase();
            let billing = alias.billing_model.trim().to_string();
            let provider = alias.provider_hint.trim().to_ascii_lowercase();
            if public_key.is_empty() || billing.is_empty() {
                continue;
            }
            catalog
                .aliases
                .entry(public_key)
                .or_default()
                .push((billing, provider));
        }
        catalog.variant_rules = doc.variant_rules;
        for rule in doc.text_prices {
            let Some(input_usd) =
                input_component(&rule.components, &rule.endpoint_kind).or(rule.input_usd)
            else {
                continue;
            };
            anyhow::ensure!(input_usd >= 0.0, "invalid catalog input price");
            let pattern = rule.model.trim();
            if pattern.is_empty() {
                continue;
            }
            let index = catalog.rules.len();
            let lower_pattern = pattern.to_ascii_lowercase();
            if let Some(prefix) = lower_pattern.strip_suffix('*') {
                catalog.prefixes.push((prefix.to_string(), index));
            } else {
                catalog
                    .exact
                    .entry(lower_pattern.clone())
                    .or_default()
                    .push(index);
            }
            let daily_pricing = rule
                .daily_pricing
                .as_ref()
                .map(|schedule| compile_daily_pricing_schedule(schedule, &rule.endpoint_kind))
                .transpose()?;
            catalog.rules.push(InputPriceRule {
                provider: rule.provider.trim().to_ascii_lowercase(),
                model_pattern: lower_pattern,
                endpoint_kind: if rule.endpoint_kind.is_empty() {
                    "text".into()
                } else {
                    rule.endpoint_kind
                },
                service_mode: normalize_service_mode(&rule.service_mode),
                region: rule.region.trim().to_ascii_lowercase(),
                min_context_tokens: rule.context_min_tokens,
                max_context_tokens: rule.context_max_tokens,
                input_usd,
                daily_pricing,
            });
        }
        Ok(Arc::new(catalog))
    }

    fn resolve_alias(&self, model: &str, provider_hint: &str) -> Option<String> {
        self.aliases
            .get(&model.trim().to_ascii_lowercase())?
            .iter()
            .find(|(_, provider)| {
                provider_hint.is_empty() || provider.is_empty() || provider == provider_hint
            })
            .map(|(billing, _)| billing.clone())
    }

    fn legacy_fast_model(&self, model: &str) -> Option<String> {
        let lower = model.trim().to_ascii_lowercase();
        let base = lower.strip_suffix("-fast")?;
        if self.exact.contains_key(&lower) {
            return None;
        }
        let base_indices = self.exact.get(base)?;
        if base_indices.iter().any(|&idx| {
            let mode = self.rules[idx].service_mode.as_str();
            mode == "fast" || mode == "priority"
        }) {
            return Some(base.to_string());
        }
        None
    }

    #[cfg(test)]
    fn lookup_model(
        &self,
        model: &str,
        provider_hint: &str,
        endpoint_kind: &str,
        service_mode: &str,
        context_tokens: u64,
    ) -> Option<f64> {
        self.lookup_model_at(
            model,
            provider_hint,
            endpoint_kind,
            service_mode,
            context_tokens,
            OffsetDateTime::now_utc(),
        )
    }

    fn lookup_model_at(
        &self,
        model: &str,
        provider_hint: &str,
        endpoint_kind: &str,
        service_mode: &str,
        context_tokens: u64,
        at: OffsetDateTime,
    ) -> Option<f64> {
        let mut model = model.trim().to_string();
        if model.is_empty() {
            return None;
        }
        let mut mode = normalize_service_mode(service_mode);
        if let Some(aliased) = self.resolve_alias(&model, provider_hint) {
            model = aliased;
        }
        if let Some(base) = self.legacy_fast_model(&model) {
            model = self.resolve_alias(&base, provider_hint).unwrap_or(base);
            if mode == "standard" {
                mode = "fast".to_string();
            }
        }
        let identity_model = model.trim().to_ascii_lowercase();
        if identity_model.is_empty() {
            return None;
        }
        if let Some(variant_outcome) = self.match_variant_rule(
            &identity_model,
            provider_hint,
            endpoint_kind,
            &mode,
            context_tokens,
            at,
        ) {
            return variant_outcome;
        }
        self.lookup_standard(
            &identity_model,
            provider_hint,
            endpoint_kind,
            &mode,
            context_tokens,
            false,
            at,
        )
    }

    /// Returns `Some(price_option)` when a variant suffix rule claimed the model
    /// (including `Some(None)` for disabled or invalid variants so they never
    /// fall through to family wildcards). Returns `None` when no variant suffix matched.
    fn match_variant_rule(
        &self,
        identity_model: &str,
        provider_hint: &str,
        endpoint_kind: &str,
        mode: &str,
        context_tokens: u64,
        at: OffsetDateTime,
    ) -> Option<Option<f64>> {
        let billing_key = if identity_model.ends_with("-free") {
            format!("{identity_model}:free")
        } else {
            identity_model.to_string()
        };
        let policy = self
            .variant_rules
            .iter()
            .find(|rule| billing_key.ends_with(&rule.suffix))?;
        if !policy.enabled {
            return Some(None);
        }
        let base = billing_key.strip_suffix(&policy.suffix)?.trim();
        let context_alias = policy.suffix == "[1m]"
            && policy.mode == "multiplier"
            && (policy.multiplier - 1.0).abs() < 1e-12;
        let invalid_base = base
            .chars()
            .any(|c| matches!(c, '[' | ']' | '*' | '?' | '\\'))
            || (!context_alias && base.contains(':'));
        if base.is_empty() || invalid_base {
            return Some(None);
        }

        let exact_price = self.lookup_standard(
            identity_model,
            provider_hint,
            endpoint_kind,
            mode,
            context_tokens,
            true,
            at,
        );
        let non_text = !endpoint_kind.is_empty() && !endpoint_kind.eq_ignore_ascii_case("text");
        if non_text && (policy.mode == "minimum" || exact_price.is_none()) {
            return Some(None);
        }
        match policy.mode.as_str() {
            "free" => {
                if exact_price.is_none() && mode != "standard" {
                    return Some(None);
                }
                Some(Some(0.0))
            }
            "minimum" => {
                if let Some(exact) = exact_price {
                    return Some(Some(exact.max(policy.input_usd)));
                }
                if mode != "standard" {
                    return Some(None);
                }
                Some(Some(policy.input_usd))
            }
            "multiplier" => {
                if let Some(exact) = exact_price {
                    return Some(Some(exact));
                }
                if context_alias {
                    return Some(self.lookup_model_at(
                        base,
                        provider_hint,
                        endpoint_kind,
                        mode,
                        context_tokens,
                        at,
                    ));
                }
                let resolved_base = self
                    .resolve_alias(base, provider_hint)
                    .unwrap_or_else(|| base.to_string())
                    .trim()
                    .to_ascii_lowercase();
                let Some(base_price) = self
                    .lookup_standard(
                        &resolved_base,
                        provider_hint,
                        endpoint_kind,
                        mode,
                        context_tokens,
                        true,
                        at,
                    )
                    .or_else(|| {
                        self.lookup_standard(
                            &resolved_base,
                            provider_hint,
                            endpoint_kind,
                            mode,
                            context_tokens,
                            false,
                            at,
                        )
                    })
                else {
                    return Some(None);
                };
                let multiplied = base_price * policy.multiplier;
                if multiplied.is_finite() && multiplied >= 0.0 {
                    Some(Some(multiplied))
                } else {
                    Some(None)
                }
            }
            _ => Some(None),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn lookup_standard(
        &self,
        key: &str,
        provider_hint: &str,
        endpoint_kind: &str,
        mode: &str,
        context_tokens: u64,
        exact_only: bool,
        at: OffsetDateTime,
    ) -> Option<f64> {
        let modes = match mode {
            "fast" => ["fast", "priority"],
            "priority" => ["priority", "fast"],
            other => [other, ""],
        };
        let match_prefix = !exact_only
            && !key.ends_with("-fast")
            && !key.ends_with("-highspeed")
            && !key.ends_with(":nitro");
        // Prefer the requested service mode, then its fast/priority synonym.
        // Exact rules outrank family prefixes. Within a rule, prefer the
        // global region and the applicable context tier.
        let indices = self.exact.get(key).into_iter().flatten().copied().chain(
            self.prefixes.iter().filter_map(|(prefix, idx)| {
                (match_prefix && key.starts_with(prefix)).then_some(*idx)
            }),
        );
        let mut best = None;
        for idx in indices {
            let rule = &self.rules[idx];
            if rule.endpoint_kind != endpoint_kind
                || !modes.contains(&rule.service_mode.as_str())
                || context_tokens < rule.min_context_tokens
                || (rule.max_context_tokens > 0 && context_tokens > rule.max_context_tokens)
            {
                continue;
            }
            let rank = (
                rule.service_mode == mode,
                !provider_hint.is_empty() && rule.provider == provider_hint,
                rule.model_pattern == key,
                rule.model_pattern.len(),
                rule.region == "global",
                rule.min_context_tokens > 0 || rule.max_context_tokens > 0,
                rule.min_context_tokens,
            );
            if best.is_none_or(|(previous, _)| rank > previous) {
                best = Some((rank, rule));
            }
        }
        best.map(|(_, rule)| rule_input_usd_at(rule, at))
    }
}

fn parse_daily_pricing_clock(value: &str, allow_end_of_day: bool) -> Option<u16> {
    let trimmed = value.trim();
    let (h, m) = trimmed.split_once(':')?;
    if h.len() != 2 || m.len() != 2 {
        return None;
    }
    let hour: u16 = h.parse().ok()?;
    let minute: u16 = m.parse().ok()?;
    if minute > 59 {
        return None;
    }
    if hour == 24 && minute == 0 && allow_end_of_day {
        return Some(24 * 60);
    }
    if hour > 23 {
        return None;
    }
    Some(hour * 60 + minute)
}

fn parse_daily_pricing_weekdays(values: &[String]) -> [bool; 7] {
    if values.is_empty() {
        return [true; 7];
    }
    let mut days = [false; 7];
    for value in values {
        let idx = match value.trim().to_ascii_lowercase().as_str() {
            "sunday" => 0,
            "monday" => 1,
            "tuesday" => 2,
            "wednesday" => 3,
            "thursday" => 4,
            "friday" => 5,
            "saturday" => 6,
            _ => continue,
        };
        days[idx] = true;
    }
    days
}

fn compile_daily_pricing_schedule(
    schedule: &DailyPricing,
    endpoint: &str,
) -> Result<DailyPricingSchedule> {
    anyhow::ensure!(
        schedule.timezone == "UTC",
        "unsupported daily price timezone"
    );
    let price = |id: &str| {
        schedule
            .periods
            .iter()
            .find(|period| period.id == id)
            .and_then(|period| input_component(&period.prices, endpoint))
            .filter(|price| *price >= 0.0)
            .context("missing daily input price")
    };
    let mut windows = Vec::new();
    for window in &schedule.windows {
        windows.push(DailyPricingWindow {
            start_minute: parse_daily_pricing_clock(&window.start, false)
                .context("invalid daily price start")?,
            end_minute: parse_daily_pricing_clock(&window.end, true)
                .context("invalid daily price end")?,
            weekdays: parse_daily_pricing_weekdays(&window.weekdays),
            input_usd: price(&window.period)?,
        });
    }
    Ok(DailyPricingSchedule {
        effective_from: if schedule.effective_from.is_empty() {
            None
        } else {
            Some(OffsetDateTime::parse(&schedule.effective_from, &Rfc3339)?)
        },
        default_input_usd: price(&schedule.default_period)?,
        windows,
    })
}

fn rule_input_usd_at(rule: &InputPriceRule, at: OffsetDateTime) -> f64 {
    let Some(schedule) = rule.daily_pricing.as_ref() else {
        return rule.input_usd;
    };
    let utc = at.to_offset(time::UtcOffset::UTC);
    if let Some(effective_from) = schedule.effective_from {
        if utc < effective_from {
            return rule.input_usd;
        }
    }
    let minute = u16::from(utc.hour()) * 60 + u16::from(utc.minute());
    let day = usize::from(utc.weekday().number_days_from_sunday());
    for window in &schedule.windows {
        if minute >= window.start_minute && minute < window.end_minute && window.weekdays[day] {
            return window.input_usd;
        }
    }
    schedule.default_input_usd
}

fn normalize_service_mode(mode: &str) -> String {
    let trimmed = mode.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        "standard".to_string()
    } else {
        trimmed
    }
}

pub(crate) fn embedded_catalog() -> Arc<InputPriceCatalog> {
    static PACKAGED: OnceLock<Arc<InputPriceCatalog>> = OnceLock::new();
    Arc::clone(PACKAGED.get_or_init(|| {
        InputPriceCatalog::parse(
            include_bytes!("../../../shared/bundled-input-prices.json"),
            env!("CONST_API_PACKAGED_PRICING_VERSION_ID"),
        )
        .expect("packaged input prices must match the bundled catalog")
    }))
}

pub(crate) fn current_display_cny_per_usd() -> f64 {
    let rate = f64::from_bits(DISPLAY_CNY_PER_USD_BITS.load(Ordering::Relaxed));
    if rate.is_finite() && rate > 0.0 {
        rate
    } else {
        DEFAULT_DISPLAY_CNY_PER_USD
    }
}

pub(crate) fn set_display_cny_per_usd(rate: f64) {
    if rate.is_finite() && rate > 0.0 {
        DISPLAY_CNY_PER_USD_BITS.store(rate.to_bits(), Ordering::Relaxed);
    }
}

pub(crate) fn normalize_max_input_price_usd(value: Option<f64>) -> Result<Option<f64>> {
    let Some(raw) = value else {
        return Ok(None);
    };
    if !raw.is_finite() || raw < 0.0 || raw > MAX_INPUT_PRICE_USD_LIMIT {
        return Err(anyhow!(
            "max input price must be between 0 and {MAX_INPUT_PRICE_USD_LIMIT} USD per 1M input tokens"
        ));
    }
    let rounded = (raw * 1_000_000.0).round() / 1_000_000.0;
    Ok(Some(if rounded == 0.0 { 0.0 } else { rounded }))
}

pub(crate) fn input_price_exceeds_limit(price_usd: f64, limit_usd: f64) -> bool {
    price_usd.is_finite()
        && limit_usd.is_finite()
        && price_usd >= 0.0
        && limit_usd >= 0.0
        && price_usd > limit_usd + INPUT_PRICE_LIMIT_EPSILON
}

fn channel_provider_hint(source: SourceDriverId) -> &'static str {
    match source {
        SourceDriverId::CursorSubscription => "cursor",
        SourceDriverId::OpenAiApi | SourceDriverId::OpenAiSubscription => "openai",
        SourceDriverId::AnthropicApi | SourceDriverId::ClaudeSubscription => "anthropic",
        SourceDriverId::GeminiApi | SourceDriverId::GeminiSubscription => "google",
        SourceDriverId::DeepseekApi => "deepseek",
        SourceDriverId::XaiApi | SourceDriverId::GrokSubscription => "xai",
        SourceDriverId::Openrouter => "openrouter",
        _ => "",
    }
}

fn profile_matches_model(profile: &ChannelCapabilityProfile, model: &str) -> bool {
    let model = model.trim();
    if model.is_empty() {
        return false;
    }
    let bare = crate::config::without_context_hint(model);
    let matches_str = |target: &str| {
        let target = target.trim();
        !target.is_empty()
            && (target.eq_ignore_ascii_case(model)
                || target.eq_ignore_ascii_case(bare)
                || crate::config::without_context_hint(target).eq_ignore_ascii_case(bare))
    };
    if matches_str(&profile.model_pattern) {
        return true;
    }
    profile
        .catalog_source_model
        .as_deref()
        .is_some_and(matches_str)
}

fn channel_declared_input_price_usd_per_1m(
    channel: &ChannelConfig,
    route_model: &str,
    upstream_model: &str,
) -> Option<f64> {
    let mut best: Option<f64> = None;
    for candidate in [upstream_model, route_model] {
        let candidate = candidate.trim();
        if candidate.is_empty() {
            continue;
        }
        for profile in &channel.capability_profiles {
            if matches!(
                profile.release_status.trim().to_ascii_lowercase().as_str(),
                "prepared" | "suspended"
            ) {
                continue;
            }
            let Some(price) = profile
                .catalog_input_usd_per_1m
                .filter(|price| price.is_finite() && *price >= 0.0)
            else {
                continue;
            };
            if profile_matches_model(profile, candidate) {
                best = Some(best.map_or(price, |current| current.min(price)));
            }
        }
        if best.is_some() {
            return best;
        }
    }
    None
}

/// Estimated for self-use routing only. The supplier's configured multiplier
/// applies even when the channel is not shared. This is never a settlement quote.
pub(crate) struct LocalInputPrices {
    catalog: Option<Arc<InputPriceCatalog>>,
    at: OffsetDateTime,
    endpoint: &'static str,
    mode: &'static str,
    context_tokens: u64,
}

impl LocalInputPrices {
    pub(crate) fn new(endpoint: &'static str, mode: &'static str, context_tokens: u64) -> Self {
        Self {
            catalog: crate::tool_model_metadata::active_input_prices(),
            at: OffsetDateTime::now_utc(),
            endpoint,
            mode,
            context_tokens,
        }
    }

    pub(crate) fn price(
        &self,
        channel: &ChannelConfig,
        route_model: &str,
        upstream_model: &str,
    ) -> Option<f64> {
        if channel.price_ratio == 0.0 {
            return Some(0.0);
        }
        let base = self
            .catalog
            .as_ref()
            .and_then(|catalog| {
                let provider = channel_provider_hint(channel.source_driver());
                let mode = if provider == "cursor" && self.mode == "priority" {
                    "fast"
                } else {
                    self.mode
                };
                let lookup = |model: &str| {
                    catalog.lookup_model_at(
                        model,
                        provider,
                        self.endpoint,
                        mode,
                        self.context_tokens,
                        self.at,
                    )
                };
                // Use the actual wire model first. A public mapping or a verified
                // identity may supply a catalog name, never infer it from a vendor suffix.
                let resolve = |model: &str| {
                    lookup(model).or_else(|| {
                        let identity = crate::tool_model_metadata::model_identity(model);
                        if model.eq_ignore_ascii_case(&identity) {
                            None
                        } else {
                            lookup(&identity)
                        }
                    })
                };
                resolve(upstream_model).or_else(|| {
                    if route_model == upstream_model {
                        None
                    } else {
                        resolve(route_model)
                    }
                })
            })
            .or_else(|| {
                // A channel's generic prompt quote has no tier or media unit.
                // Audio/video providers can quote hours, characters or seconds here.
                if self.mode != "standard" || matches!(self.endpoint, "audio" | "video" | "image") {
                    return None;
                }
                channel_declared_input_price_usd_per_1m(channel, route_model, upstream_model)
            })?;
        Some(base * channel.price_ratio)
    }
}

pub(crate) fn format_input_price_value(value: f64) -> String {
    if !value.is_finite() || value <= 0.0 {
        return "0".to_string();
    }
    let formatted = format!("{value:.9}");
    let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "-0" {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

pub(crate) fn format_input_price_limit_message(
    requested_model: &str,
    limit_usd: f64,
    lowest_usd: f64,
    lowest_model: &str,
    display_cny_per_usd: f64,
) -> String {
    format_input_price_limit_message_for_locale(
        crate::native_i18n::is_simplified_chinese(),
        requested_model,
        limit_usd,
        lowest_usd,
        lowest_model,
        display_cny_per_usd,
    )
}

pub(crate) fn format_input_price_limit_message_for_locale(
    is_simplified_chinese: bool,
    requested_model: &str,
    limit_usd: f64,
    lowest_usd: f64,
    lowest_model: &str,
    display_cny_per_usd: f64,
) -> String {
    let requested = requested_model.trim();
    let lowest = lowest_model.trim();
    let same_model = lowest.is_empty()
        || lowest.eq_ignore_ascii_case(requested)
        || crate::tool_model_metadata::same_model_identity(lowest, requested);
    if is_simplified_chinese {
        let rate = if display_cny_per_usd.is_finite() && display_cny_per_usd > 0.0 {
            display_cny_per_usd
        } else {
            DEFAULT_DISPLAY_CNY_PER_USD
        };
        // Recover e.g. ¥1 from the six-decimal USD setting, but never make
        // an over-limit quote look equal to (or below) the displayed cap.
        let cny = limit_usd * rate;
        let cents = (cny * 100.0).round() / 100.0;
        let round_trip = normalize_max_input_price_usd(Some(cents / rate))
            .ok()
            .flatten();
        let limit_cny = format_input_price_value(
            if cents < lowest_usd * rate && round_trip == Some(limit_usd) {
                cents
            } else {
                cny
            },
        );
        let lowest_cny = format_input_price_value(lowest_usd * rate);
        if same_model {
            return format!(
                "已停止请求。{requested} 每百万输入 Token 最低 ¥{lowest_cny}，超过你设置的上限 ¥{limit_cny}。请等待低价渠道恢复，或在“使用设置”中调高上限。"
            );
        }
        return format!(
            "已停止请求。{requested} 没有符合限价的渠道。最便宜的可选模型 {lowest} 每百万输入 Token 需 ¥{lowest_cny}，超过你设置的上限 ¥{limit_cny}。请等待低价渠道恢复，或在“使用设置”中调高上限。"
        );
    }
    let limit_usd_text = format_input_price_value(limit_usd);
    let lowest_usd_text = format_input_price_value(lowest_usd);
    if same_model {
        return format!(
            "Request stopped. The lowest price for {requested} is ${lowest_usd_text} per 1M input tokens, above your ${limit_usd_text} limit. Wait for a cheaper channel or raise the limit in Usage Settings."
        );
    }
    format!(
        "Request stopped. No channel for {requested} is within your limit. The cheapest available model, {lowest}, costs ${lowest_usd_text} per 1M input tokens, above your ${limit_usd_text} limit. Wait for a cheaper channel or raise the limit in Usage Settings."
    )
}

pub(crate) fn input_price_limit_unsupported_message() -> &'static str {
    crate::native_i18n::text(
        "当前市场服务器不支持输入限价，已停止请求。请等待服务器升级，或使用符合限价的本机渠道。",
        "This market server does not support input price limits. Wait for a server upgrade or use a local channel within your limit.",
    )
}

pub(crate) fn build_input_price_limit_response(
    path: &str,
    requested_model: &str,
    limit_usd: f64,
    lowest_usd: f64,
    lowest_model: &str,
    display_cny_per_usd: f64,
) -> warp::reply::Response {
    let message = format_input_price_limit_message(
        requested_model,
        limit_usd,
        lowest_usd,
        lowest_model,
        display_cny_per_usd,
    );
    let mut response = input_price_error_response(path, "input_price_limit_exceeded", &message);
    let headers = response.headers_mut();
    if let Ok(value) = warp::http::header::HeaderValue::from_str(&limit_usd.to_string()) {
        headers.insert(
            warp::http::header::HeaderName::from_static("x-const-input-price-limit-usd"),
            value,
        );
    }
    if let Ok(value) = warp::http::header::HeaderValue::from_str(&lowest_usd.to_string()) {
        headers.insert(
            warp::http::header::HeaderName::from_static(PLATFORM_LOWEST_INPUT_PRICE_USD_HEADER),
            value,
        );
    }
    if !lowest_model.trim().is_empty() {
        if let Ok(value) = warp::http::header::HeaderValue::from_str(lowest_model.trim()) {
            headers.insert(
                warp::http::header::HeaderName::from_static(
                    PLATFORM_LOWEST_INPUT_PRICE_MODEL_HEADER,
                ),
                value,
            );
        }
    }
    response
}

pub(crate) fn input_price_error_response(
    path: &str,
    code: &'static str,
    message: &str,
) -> warp::reply::Response {
    let surface = crate::surface::resolve_api_route("POST", path, false)
        .map(|route| route.surface)
        .unwrap_or(crate::surface::ApiSurface::OpenAi);
    let body = match surface {
        crate::surface::ApiSurface::Anthropic => serde_json::json!({
            "type": "error",
            "error": {
                "type": "invalid_request_error",
                "message": format!("{code}: {message}")
            }
        }),
        crate::surface::ApiSurface::Gemini => serde_json::json!({
            "error": {
                "code": StatusCode::UNPROCESSABLE_ENTITY.as_u16(),
                "message": format!("{code}: {message}"),
                "status": "INVALID_ARGUMENT"
            }
        }),
        crate::surface::ApiSurface::OpenAi => serde_json::json!({
            "error": {
                "message": message,
                "type": "invalid_request_error",
                "param": serde_json::Value::Null,
                "code": code
            }
        }),
    };
    let mut response =
        warp::reply::with_status(warp::reply::json(&body), StatusCode::UNPROCESSABLE_ENTITY)
            .into_response();
    let headers = response.headers_mut();
    headers.insert(
        warp::http::header::HeaderName::from_static("x-const-error-code"),
        warp::http::header::HeaderValue::from_static(code),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::model::ChannelCapabilityProfile;

    #[test]
    fn bundled_input_prices_contain_reviewed_models_global_region_wildcards_and_variants() {
        let catalog = embedded_catalog();
        assert!(
            !catalog.rules.is_empty(),
            "bundled input price fallback should load pricing-v2 rules"
        );
        assert!(
            !catalog.prefixes.is_empty(),
            "bundled input price catalog must retain wildcard prefix rules"
        );
        assert!(
            !catalog.variant_rules.is_empty(),
            "bundled input price catalog must retain variant rules"
        );

        let channel = crate::config::default_config().channels.remove(0);
        let opus_price =
            catalog.lookup_model("claude-opus-5-5", "anthropic", "text", "standard", 0);
        assert!(
            opus_price.is_some_and(|price| price > 0.0),
            "expected reviewed catalog input price for claude-opus-5-5, got {opus_price:?}"
        );

        // Global region ($1.75) must win over fedramp (+10% = $1.925).
        let codex_price = catalog
            .lookup_model("gpt-5.2-codex", "openai", "text", "standard", 0)
            .expect("gpt-5.2-codex price");
        assert!(
            (codex_price - 1.75).abs() < 1e-6,
            "expected global gpt-5.2-codex price $1.75, got {codex_price}"
        );

        // Family wildcard rule (`gpt-5.2-codex-*`) must resolve dated snapshots,
        // while rejecting `-fast` speed variants from matching family wildcards.
        let codex_dated = catalog
            .lookup_model("gpt-5.2-codex-2026-04-01", "openai", "text", "standard", 0)
            .expect("gpt-5.2-codex dated wildcard price");
        assert!((codex_dated - 1.75).abs() < 1e-6);

        // Priority/fast mode resolves the accelerated price ($3.50), never silently falling back to standard.
        let codex_priority = catalog
            .lookup_model("gpt-5.2-codex", "openai", "text", "priority", 0)
            .expect("gpt-5.2-codex priority price");
        assert!((codex_priority - 3.5).abs() < 1e-6);
        let codex_legacy_fast = catalog
            .lookup_model("gpt-5.2-codex-fast", "openai", "text", "standard", 0)
            .expect("gpt-5.2-codex-fast legacy accelerated price");
        assert!((codex_legacy_fast - 3.5).abs() < 1e-6);

        // Variant rules: :free / -free => $0, [1m] => base price, disabled :extended => None.
        assert_eq!(
            catalog.lookup_model("gpt-5.2-codex:free", "", "text", "standard", 0),
            Some(0.0)
        );
        assert_eq!(
            catalog.lookup_model("gpt-5.2-codex-free", "", "text", "standard", 0),
            Some(0.0)
        );
        let with_1m = catalog
            .lookup_model("gpt-5.2-codex[1m]", "openai", "text", "standard", 0)
            .expect("[1m] variant price");
        assert!((with_1m - 1.75).abs() < 1e-6);
        assert_eq!(
            catalog.lookup_model("gpt-5.2-codex:extended", "openai", "text", "standard", 0),
            None
        );

        // text_prices entries without explicit endpoint_kind default to "text",
        // so long-context rules beat cursor rules without context bounds and
        // non-text endpoints never fall back to text pricing.
        let grok_long = catalog
            .lookup_model("grok-4.5", "", "text", "standard", 300_000)
            .expect("grok-4.5 long-context price");
        assert!(
            (grok_long - 4.0).abs() < 1e-6,
            "expected grok-4.5 300k context input price $4.0, got {grok_long}"
        );
        assert_eq!(
            LocalInputPrices::new("image", "standard", 0).price(
                &channel,
                "gpt-5.2-codex",
                "gpt-5.2-codex"
            ),
            None,
            "non-text endpoint must not fall back to text token price"
        );
    }

    #[test]
    fn accelerated_service_modes_never_fallback_to_standard() {
        let raw = serde_json::json!({
            "schema_version": 1, "currency": "USD", "version_id": "fixture", "text_prices": [
                {
                    "provider": "openai",
                    "model": "std-only-model",
                    "billing_model": "std-only-model",
                    "endpoint_kind": "text",
                    "service_mode": "standard",
                    "input_usd": 1.0
                }
            ]
        });
        let catalog =
            InputPriceCatalog::parse(&serde_json::to_vec(&raw).unwrap(), "fixture").unwrap();
        assert_eq!(
            catalog.lookup_model("std-only-model", "openai", "text", "standard", 0),
            Some(1.0)
        );
        assert_eq!(
            catalog.lookup_model("std-only-model", "openai", "text", "priority", 0),
            None
        );
        assert_eq!(
            catalog.lookup_model("std-only-model", "openai", "text", "fast", 0),
            None
        );
        assert_eq!(
            catalog.lookup_model("std-only-model", "openai", "text", "ultrafast", 0),
            None
        );
    }

    #[test]
    fn daily_pricing_schedule_selects_time_window_rate() {
        let raw = serde_json::json!({
            "schema_version": 1, "currency": "USD", "version_id": "fixture", "text_prices": [
                {
                    "provider": "deepseek",
                    "model": "deepseek-flash",
                    "input_usd": 0.3,
                    "region": "global",
                    "daily_pricing": {
                        "effective_from": "2026-09-11T16:00:00Z",
                        "timezone": "UTC",
                        "default_period": "off_peak",
                        "periods": [
                            {
                                "id": "off_peak",
                                "prices": [
                                    { "meter_kind": "input_tokens", "unit": "per_1m_tokens", "price_usd": 0.15 }
                                ]
                            },
                            {
                                "id": "peak",
                                "prices": [
                                    { "meter_kind": "input_tokens", "unit": "per_1m_tokens", "price_usd": 0.30 }
                                ]
                            }
                        ],
                        "windows": [
                            {
                                "period": "peak",
                                "start": "01:00",
                                "end": "04:00",
                                "weekdays": ["monday", "tuesday", "wednesday", "thursday", "friday"]
                            }
                        ]
                    }
                }
            ]
        });
        let catalog =
            InputPriceCatalog::parse(&serde_json::to_vec(&raw).unwrap(), "fixture").unwrap();
        let weekday_peak = OffsetDateTime::parse("2026-12-21T02:00:00Z", &Rfc3339).unwrap(); // Monday
        let weekday_off = OffsetDateTime::parse("2026-12-21T10:00:00Z", &Rfc3339).unwrap();
        let weekend_same_hour = OffsetDateTime::parse("2026-12-19T02:00:00Z", &Rfc3339).unwrap(); // Saturday

        assert_eq!(
            catalog.lookup_model_at(
                "deepseek-flash",
                "deepseek",
                "text",
                "standard",
                0,
                weekday_peak
            ),
            Some(0.30)
        );
        assert_eq!(
            catalog.lookup_model_at(
                "deepseek-flash",
                "deepseek",
                "text",
                "standard",
                0,
                weekday_off
            ),
            Some(0.15)
        );
        assert_eq!(
            catalog.lookup_model_at(
                "deepseek-flash",
                "deepseek",
                "text",
                "standard",
                0,
                weekend_same_hour
            ),
            Some(0.15)
        );
    }

    #[test]
    fn embedding_tokens_are_input_only_for_embedding_requests() {
        let catalog = embedded_catalog();
        for (mode, price) in [("standard", 0.15), ("batch", 0.075)] {
            assert_eq!(
                catalog.lookup_model("codestral-embed", "mistral", "embedding", mode, 0),
                Some(price)
            );
            assert_eq!(
                catalog.lookup_model("codestral-embed", "mistral", "text", mode, 0),
                None
            );
        }
    }

    #[test]
    fn local_input_prices_respect_unshared_multiplier_catalog_tiers_and_unknown_models() {
        let mut channel = crate::config::default_config().channels.remove(0);
        channel.share_enabled = false;
        channel.price_ratio = 2.0;
        let prices = LocalInputPrices::new("text", "standard", 0);
        assert_eq!(
            prices.price(&channel, "gemini-4-neon", "gemini/gemini-4-neon"),
            Some(6.0)
        );
        assert_eq!(
            prices.price(&channel, "claude-opus-5.5", "claude-opus-5-5"),
            Some(8.0)
        );
        assert_eq!(
            prices.price(&channel, "private", "gpt-5.2-codex"),
            Some(3.5)
        );
        let accelerated = LocalInputPrices::new("text", "priority", 0);
        assert_eq!(
            accelerated.price(&channel, "private", "gpt-5.2-codex"),
            Some(7.0)
        );
        assert_eq!(prices.price(&channel, "custom", "custom"), None);
        channel.capability_profiles.push(ChannelCapabilityProfile {
            model_pattern: "custom".to_string(),
            catalog_input_usd_per_1m: Some(1.25),
            ..Default::default()
        });
        assert_eq!(prices.price(&channel, "private", "custom"), Some(2.5));
        assert_eq!(accelerated.price(&channel, "private", "custom"), None);
        for endpoint in ["audio", "video", "image"] {
            assert_eq!(
                LocalInputPrices::new(endpoint, "standard", 0).price(&channel, "private", "custom"),
                None
            );
        }
        // An explicit token-denominated audio rule is still applicable.
        assert_eq!(
            LocalInputPrices::new("audio", "standard", 0).price(
                &channel,
                "qwen-audio-3.1-tts-next",
                "qwen-audio-3.1-tts-next"
            ),
            Some(1.86)
        );
        channel.share_enabled = true;
        assert_eq!(prices.price(&channel, "private", "custom"), Some(2.5));
        channel
            .capability_profiles
            .last_mut()
            .unwrap()
            .release_status = "suspended".into();
        assert_eq!(prices.price(&channel, "private", "custom"), None);
        channel.price_ratio = 0.0;
        assert_eq!(
            prices.price(&channel, "private", "gpt-5.2-codex"),
            Some(0.0)
        );
    }

    #[test]
    fn normalize_rejects_negative_and_infinite_limits() {
        assert_eq!(normalize_max_input_price_usd(None).unwrap(), None);
        assert_eq!(normalize_max_input_price_usd(Some(0.0)).unwrap(), Some(0.0));
        assert_eq!(
            normalize_max_input_price_usd(Some(1.4285714285)).unwrap(),
            Some(1.428571)
        );
        assert!(normalize_max_input_price_usd(Some(-0.1)).is_err());
        assert!(normalize_max_input_price_usd(Some(f64::NAN)).is_err());
        assert!(normalize_max_input_price_usd(Some(f64::INFINITY)).is_err());
    }

    #[test]
    fn legacy_allow_model_equivalence_is_ignored_and_defaults_substitution_false() {
        let defaults = crate::config::default_config();
        assert!(!defaults.allow_model_substitution);
        assert_eq!(defaults.max_input_price_usd_per_1m, None);

        let mut raw = serde_json::to_value(&defaults).expect("serialize default config");
        let object = raw.as_object_mut().expect("config object");
        object.remove("allow_model_substitution");
        object.remove("platform_supply_enabled");
        object.insert(
            "allow_model_equivalence".to_string(),
            serde_json::Value::Bool(true),
        );
        let loaded: crate::model::ClientConfig =
            serde_json::from_value(raw).expect("deserialize legacy config");
        assert!(
            !loaded.allow_model_substitution,
            "legacy allow_model_equivalence=true must be ignored and default to false"
        );
        assert!(
            loaded.platform_supply_enabled,
            "legacy configs without platform_supply_enabled must default to true"
        );
    }

    #[test]
    fn formatted_input_prices_preserve_small_differences() {
        assert_eq!(format_input_price_value(0.000001), "0.000001");
        assert_eq!(format_input_price_value(1.000001), "1.000001");
    }

    #[test]
    fn localized_price_limit_messages_respect_language_and_cny_rate() {
        let zh = format_input_price_limit_message_for_locale(
            true,
            "claude-opus-5-5",
            2.0,
            5.0,
            "claude-opus-5-5",
            7.0,
        );
        assert!(zh.contains("已停止请求"), "zh={zh}");
        assert!(zh.contains("¥14"), "zh={zh}");
        assert!(zh.contains("¥35"), "zh={zh}");
        assert!(!zh.contains('$'), "zh={zh}");
        let neon = format_input_price_limit_message_for_locale(
            true,
            "gemini-4-neon",
            0.142857,
            3.6,
            "gemini-4-neon",
            7.0,
        );
        assert!(
            neon.contains("¥25.2") && neon.contains("上限 ¥1。"),
            "{neon}"
        );
        let close = format_input_price_limit_message_for_locale(
            true,
            "same",
            0.142857,
            1.0 / 7.0,
            "same",
            7.0,
        );
        assert!(close.contains("¥0.999999"), "{close}");
        let zh_alt = format_input_price_limit_message_for_locale(
            true,
            "claude-opus-5-5",
            1.0,
            3.0,
            "claude-sonnet-5-5",
            7.0,
        );
        assert!(
            zh_alt.contains("最便宜的可选模型 claude-sonnet-5-5") && !zh_alt.contains('$'),
            "zh_alt={zh_alt}"
        );
        assert!(zh_alt.contains("¥21"), "zh_alt={zh_alt}");

        let en = format_input_price_limit_message_for_locale(
            false,
            "claude-opus-5-5",
            2.0,
            5.0,
            "claude-opus-5-5",
            7.0,
        );
        assert!(en.contains("Request stopped"), "en={en}");
        assert!(en.contains("$2"), "en={en}");
        assert!(en.contains("$5"), "en={en}");
        assert!(!en.contains('¥'), "en={en}");
        let en_alt = format_input_price_limit_message_for_locale(
            false,
            "claude-opus-5-5",
            1.0,
            3.0,
            "claude-sonnet-5-5",
            7.0,
        );
        assert!(
            en_alt.contains("cheapest available model, claude-sonnet-5-5")
                && en_alt.contains("$3")
                && en_alt.contains("$1")
                && !en_alt.contains('¥'),
            "en_alt={en_alt}"
        );
    }
}
