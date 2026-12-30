//! Representative checks and their admission projection. The source catalog is never edited.
use super::{ChannelConfig, ChannelUpstreamTestResult, ProbeError, test_channel_upstream_attempt};
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

const GROUPS: [&str; 4] = [
    "anthropic_closed",
    "google_closed",
    "openai_closed",
    "other",
];
const CHECK_PROMPT: &str = "Reply with the single word OK.";
const RECHECK_SECONDS: i64 = 30 * 60;
const HOURLY_PROBE_BUDGET: usize = 8;
const ATTEMPTS_PER_GROUP: usize = 2;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct GroupResult {
    pub group: String,
    pub representative: String,
    pub upstream_model: String,
    // A successful second sample does not prove access to the rejected first one.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub rejected_model: String,
    // Absent on old snapshots, which retain their original channel-wide pause.
    pub model_rejections_only: bool,
    pub status: String,
    pub cause: String,
    pub rule_id: String,
    pub message: String,
    pub attempts: usize,
    pub checked_at: i64,
    pub next_probe_at: i64,
    pub scope_inferred: bool,
    pub automatic_confirmed: bool,
    // A replacement can be deferred without losing its next demand-driven check.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub replacement_pending: bool,
}

impl GroupResult {
    fn automatic_check_due(&self, now: i64, demand: i64) -> bool {
        let demand_since = if self.replacement_pending {
            self.next_probe_at
        } else if self.status == "suspended" && !self.automatic_confirmed {
            self.checked_at
        } else {
            return false;
        };
        self.next_probe_at <= now && demand > 0 && demand >= demand_since
    }

    fn applies_to_catalog(&self, channel: &ChannelConfig) -> bool {
        match crate::config::resolve_model_name(&channel.models, &self.representative) {
            Some(model) => {
                catalog_identity(channel, model)
                    == canonical_catalog_source(channel, &self.upstream_model)
            }
            // Suspension belongs to the group, not to the sampled model. Catalog
            // retirement is not recovery; a later check selects a current sample.
            None => self.status == "suspended",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct Report {
    pub groups: Vec<GroupResult>,
    pub attempts: usize,
    #[serde(skip)]
    pub test: Option<ChannelUpstreamTestResult>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Snapshot {
    fingerprint: String,
    revision: u64,
    groups: BTreeMap<String, GroupResult>,
    model_groups: BTreeMap<String, String>,
    admission_pending: bool,
    // One-time compatibility with subscriptions checked before grouped admission.
    // Do not reuse account history after an endpoint/credential identity change.
    legacy_admission_checked: bool,
    // None is an older snapshot. Grandfather only the groups present at the
    // legacy upgrade; a later catalog group still needs its own successful check.
    #[serde(skip_serializing_if = "Option::is_none")]
    legacy_admitted_groups: Option<BTreeSet<String>>,
    automatic_window_at: i64,
    automatic_attempts: usize,
    #[serde(skip)]
    last_demand_at: i64,
}

impl Snapshot {
    fn allows(&self, model: &str) -> bool {
        if self.admission_pending {
            return false;
        }
        let name = crate::config::short_model_name(model).to_ascii_lowercase();
        let group = self
            .model_groups
            .get(&name)
            .map(String::as_str)
            .unwrap_or_else(|| group(model));
        if self
            .groups
            .get("other")
            .is_some_and(|g| g.status == "suspended" && !g.model_rejections_only)
        {
            return false;
        }
        match self.groups.get(group) {
            Some(g) if g.status == "available" => g.rejected_model != name,
            Some(g) if g.status == "suspended" => false,
            _ => self.legacy_admitted_groups.as_ref().map_or_else(
                // Older inconclusive-only snapshots may have retained real
                // legacy admission. A success in another group is not such proof.
                || !self.groups.values().any(|g| g.status == "available"),
                |groups| groups.contains(group),
            ),
        }
    }

    fn merge(&mut self, groups: &[GroupResult]) {
        for result in groups {
            // A cancelled/limited/inconclusive check cannot erase an earlier conclusion.
            if let Some(old) = self.groups.get_mut(&result.group)
                && !matches!(result.status.as_str(), "available" | "suspended")
            {
                let not_before = old.next_probe_at.max(result.next_probe_at);
                if old.replacement_pending {
                    old.clone_from(result);
                    // An attempted probe can end without a usable response or a
                    // classified upstream error. Keep its demand-driven recheck.
                    old.replacement_pending = result.status == "deferred"
                        || (result.status == "inconclusive"
                            && match result.cause.as_str() {
                                "" => result.attempts > 0,
                                "rate_limited" | "model_capacity" | "provider_overload"
                                | "network_error" | "timeout" => true,
                                _ => false,
                            });
                }
                old.next_probe_at = not_before;
            } else {
                self.groups.insert(result.group.clone(), result.clone());
            }
        }
        self.revision = self.revision.saturating_add(1);
    }

    fn merge_check(
        &mut self,
        channel: &ChannelConfig,
        groups: &[GroupResult],
        legacy_admitted: bool,
    ) {
        self.upgrade_legacy_admission(channel, legacy_admitted);
        self.merge(groups);
        self.legacy_admission_checked = true;
        self.admission_pending = self
            .legacy_admitted_groups
            .as_ref()
            .is_none_or(BTreeSet::is_empty)
            && !self.groups.values().any(|g| g.status == "available");
        // Suspended groups still gate their own scope in allows(), even when the
        // channel had previously been admitted. Only a successful check clears them.
    }

    fn upgrade_legacy_admission(&mut self, channel: &ChannelConfig, legacy_admitted: bool) {
        if self.legacy_admitted_groups.is_some() {
            return;
        }
        // A directory GET is not admission evidence. A saved execution check is:
        // legacy verified channels must not lose supply because a new check could
        // not run. This also repairs snapshots saved by the earlier fail-closed bug.
        let previously_admitted = (!self.admission_pending && self.revision > 0)
            || (!self.legacy_admission_checked && legacy_admitted)
            || channel.surface_bindings.iter().any(|binding| {
                binding
                    .protocols
                    .iter()
                    .any(|protocol| protocol.verification.state.trim() == "verified")
            })
            || channel.capability_profiles.iter().any(|profile| {
                !profile.catalog_metadata
                    && profile.non_stream_json
                    && profile.verification_state.trim() == "verified"
            });
        self.legacy_admitted_groups = Some(
            if previously_admitted && !self.groups.values().any(|g| g.status == "available") {
                channel
                    .models
                    .iter()
                    .map(|model| group(&catalog_identity(channel, model)).to_string())
                    .collect()
            } else {
                BTreeSet::new()
            },
        );
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Store {
    version: u8,
    channels: BTreeMap<String, Snapshot>,
    // Successful probe timing is display data, never admission evidence.
    probe_observations: BTreeMap<String, ProbeObservation>,
    #[serde(skip)]
    health_observations: BTreeMap<(String, String), super::health_recovery::HealthObservation>,
    #[serde(skip)]
    checking: HashSet<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct ProbeObservation {
    fingerprint: String,
    latency_ms: u128,
    checked_at_unix: i64,
    upstream_http_version: String,
}

fn decode(bytes: &[u8]) -> Option<Store> {
    if bytes.len() > 2 * 1024 * 1024 {
        return None;
    }
    let mut store: Store = serde_json::from_slice(bytes).ok()?;
    if store.version != 1 || store.channels.len() > 256 || store.probe_observations.len() > 256 {
        return None;
    }
    store.probe_observations.retain(|_, observation| {
        observation.checked_at_unix > 0
            && observation.fingerprint.len() == 64
            && matches!(
                observation.upstream_http_version.as_str(),
                "" | "http" | "http1" | "http2" | "http3"
            )
    });
    for snapshot in store.channels.values_mut() {
        // Future groups/states are observations, not new hard gates.
        snapshot.groups.retain(|key, value| {
            GROUPS.contains(&key.as_str())
                && value.representative.len() <= 256
                && value.rejected_model.len() <= 256
                && value.message.len() <= 1024
        });
        if !snapshot.groups.values().any(|g| {
            matches!(
                g.status.as_str(),
                "available" | "suspended" | "inconclusive" | "deferred"
            )
        }) {
            snapshot.admission_pending = false;
        }
    }
    Some(store)
}

fn store() -> &'static Mutex<Store> {
    static STATE: OnceLock<Mutex<Store>> = OnceLock::new();
    STATE.get_or_init(|| {
        let initial = Store {
            version: 1,
            ..Default::default()
        };
        #[cfg(not(test))]
        let initial = {
            let path = crate::config::client_data_root().join("channel-availability.json");
            match std::fs::read(&path) {
                Ok(bytes) => decode(&bytes).unwrap_or_else(|| {
                    log::warn!(
                        "channel_availability_snapshot_unreadable; retaining legacy admission"
                    );
                    initial
                }),
                Err(_) => initial,
            }
        };
        Mutex::new(initial)
    })
}

fn persist() {
    #[cfg(not(test))]
    {
        use std::io::Write;
        // Serialize writers, then take the latest committed state. A slow earlier
        // channel must never overwrite a newer channel's completed snapshot.
        static WRITER: Mutex<()> = Mutex::new(());
        let _writer = WRITER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let latest = store()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let save = || -> anyhow::Result<()> {
            let root = crate::config::client_data_root();
            std::fs::create_dir_all(&root)?;
            let mut file = tempfile::NamedTempFile::new_in(&root)?;
            serde_json::to_writer(&mut file, &latest)?;
            file.flush()?;
            file.as_file().sync_all()?;
            file.persist(root.join("channel-availability.json"))?;
            Ok(())
        };
        if let Err(error) = save() {
            log::warn!("channel_availability_snapshot_save_failed: {error}");
        }
    }
}

pub(crate) fn record_probe_observation(
    channel: &ChannelConfig,
    result: &ChannelUpstreamTestResult,
) {
    let mut state = store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let fingerprint = fingerprint(channel);
    if state
        .probe_observations
        .get(&channel.id)
        .is_some_and(|previous| {
            previous.fingerprint == fingerprint && previous.checked_at_unix > result.checked_at_unix
        })
    {
        return;
    }
    if state.probe_observations.len() >= 256 && !state.probe_observations.contains_key(&channel.id)
    {
        // Timing is a bounded cache; replacing its oldest entry must not change admission.
        if let Some(oldest) = state
            .probe_observations
            .iter()
            .min_by_key(|(_, observation)| observation.checked_at_unix)
            .map(|(id, _)| id.clone())
        {
            state.probe_observations.remove(&oldest);
        }
    }
    state.probe_observations.insert(
        channel.id.clone(),
        ProbeObservation {
            fingerprint,
            latency_ms: result.latency_ms,
            checked_at_unix: result.checked_at_unix,
            upstream_http_version: result.upstream_http_version.clone(),
        },
    );
    drop(state);
    persist();
}

pub(crate) fn channel_metrics(channel: &ChannelConfig) -> crate::model::SupplierChannelMetrics {
    let mut metrics = crate::model::SupplierChannelMetrics {
        current_concurrency: crate::channel_concurrency::current(&channel.id),
        ..Default::default()
    };
    let state = store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(observation) = state
        .probe_observations
        .get(&channel.id)
        .filter(|observation| observation.fingerprint == fingerprint(channel))
    {
        metrics.latency_ms = observation.latency_ms;
        metrics.latency_checked_at_unix = observation.checked_at_unix;
        metrics.upstream_http_version = observation.upstream_http_version.clone();
    }
    metrics
}

pub(super) fn record_health_observation(
    channel: &ChannelConfig,
    observation: super::health_recovery::HealthObservation,
) {
    let identity = fingerprint(channel);
    let key = (channel.id.clone(), identity);
    let mut state = store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // A scheduled quota read may finish while a user check is waiting to be
    // registered. Keep that check's model and connectivity proof for this fault.
    if !observation.reachable
        && observation.models.is_empty()
        && let Some(previous) = state.health_observations.get_mut(&key)
        && previous.token == observation.token
    {
        super::merge_official_quota_windows(
            &mut previous.quota_windows,
            &observation.quota_windows,
        );
        return;
    }
    // Same bound as the existing per-channel observation cache; nothing is persisted.
    if state.health_observations.len() >= 256 && !state.health_observations.contains_key(&key) {
        state.health_observations.pop_first();
    }
    state.health_observations.insert(key, observation);
}

pub(super) fn health_observation(
    channel: &ChannelConfig,
) -> Option<super::health_recovery::HealthObservation> {
    let key = (channel.id.clone(), fingerprint(channel));
    store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .health_observations
        .get(&key)
        .cloned()
        .filter(|observation| !observation.token.is_empty())
}

pub(super) fn clear_health_observations_for_channel(channel_id: &str) {
    let channel_id = channel_id.trim();
    if channel_id.is_empty() {
        return;
    }
    store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .health_observations
        .retain(|(id, _), _| id != channel_id);
}

// This is deliberately independent of access tokens, display names, prices and model sorting.
// It is never logged or exported. Endpoints, credential binding and execution policy invalidate it.
pub(super) fn fingerprint(channel: &ChannelConfig) -> String {
    let bindings = channel
        .surface_bindings
        .iter()
        .map(|b| (&b.surface, &b.base_url))
        .collect::<Vec<_>>();
    let bytes = serde_json::to_vec(&(
        &channel.v2.source_driver,
        &channel.v2.credential_ref,
        &channel.v2.executor,
        &channel.v2.default_target,
        &bindings,
        &channel.upstream_api_key,
    ))
    .unwrap_or_default();
    let mut hash = Sha256::new();
    hash.update(bytes);
    // An empty override preserves existing channels' persisted fingerprints.
    hash.update(channel.v2.user_agent_profile.as_bytes());
    if channel.v2.use_system_proxy {
        hash.update(b"\0use-system-proxy");
    }
    hex::encode(hash.finalize())
}

fn legacy_subscription_success(
    channel: &ChannelConfig,
    state: Option<&crate::model::SubscriptionSafetyState>,
) -> bool {
    channel.kind == "subscription_adapter"
        && !channel.id.is_empty()
        && state.is_some_and(|state| {
            state.channel_id == channel.id
                && state.provider
                    == super::subscription_provider_from_config(&crate::supplier_from_channel(
                        channel,
                    ))
                && (200..300).contains(&state.last_status)
        })
}

fn legacy_subscription_admitted(channel: &ChannelConfig, revision: &str) -> bool {
    if channel.kind != "subscription_adapter" {
        return false;
    }
    let eligible = store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .channels
        .get(&channel.id)
        .is_none_or(|snapshot| {
            snapshot.fingerprint == revision && !snapshot.legacy_admission_checked
        });
    if !eligible {
        return false;
    }
    // Read the existing cached observation, without hydrating it into a different
    // provider or synthesizing a default active state. Never add I/O to routing.
    let saved = super::cached_subscription_safety_state(&channel.id)
        .ok()
        .flatten();
    legacy_subscription_success(channel, saved.as_ref())
}

/// Bounded name rules, not API protocol or execution-provider identity. Unknown developers
/// remain other; open weights from OpenAI/Google do not enter their closed-model group.
pub(crate) fn group(model: &str) -> &'static str {
    let full = model.trim().to_ascii_lowercase();
    let name = crate::config::short_model_name(&full);
    if let Some((vendor, _)) = full.rsplit_once('/') {
        if !matches!(vendor, "anthropic" | "google" | "openai" | "models") {
            return "other";
        }
    }
    if name.starts_with("claude-") {
        "anthropic_closed"
    } else if name.starts_with("gemini-") {
        "google_closed"
    } else if !name.starts_with("gpt-oss")
        && (name.starts_with("gpt-")
            || name.starts_with("chatgpt-")
            || name.starts_with("codex-")
            || name.as_bytes().first() == Some(&b'o')
                && name.as_bytes().get(1).is_some_and(u8::is_ascii_digit))
    {
        "openai_closed"
    } else {
        "other"
    }
}

pub(crate) struct ProbeModelOrder {
    positions: HashMap<String, (usize, usize)>,
}

tokio::task_local! {
    static PROBE_MODEL_ORDER: Arc<ProbeModelOrder>;
}

impl ProbeModelOrder {
    pub(crate) fn from_config(config: Option<&crate::model::ClientConfig>) -> Arc<Self> {
        let groups = crate::model_compatibility::effective_compatibility_groups(config);
        let mut positions = HashMap::new();
        // Groups and their members are maintained highest/most preferred first.
        // Only ordered members carry a position. A request-only match or a tier
        // selector does not become a preferred probe by appearing in the catalog.
        for (tier, group) in groups
            .iter()
            .rev()
            .filter(|group| !group.disabled)
            .enumerate()
        {
            for (position, member) in group.models.iter().rev().enumerate() {
                positions
                    .entry(crate::tool_model_metadata::model_identity(member))
                    .or_insert((tier, position));
            }
        }
        Arc::new(Self { positions })
    }

    pub(crate) fn scope<F: std::future::Future>(
        self: Arc<Self>,
        future: F,
    ) -> impl std::future::Future<Output = F::Output> {
        PROBE_MODEL_ORDER.scope(self, future)
    }

    fn current() -> Arc<Self> {
        PROBE_MODEL_ORDER
            .try_with(Arc::clone)
            .unwrap_or_else(|_| Self::from_config(None))
    }

    fn position(&self, model: &str) -> Option<(usize, usize)> {
        self.positions
            .get(&crate::tool_model_metadata::model_identity(model))
            .copied()
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct ProbeRank {
    cost_nanos: u64,
    compatibility: (usize, usize),
    unstable: bool,
    family: u8,
    effort: u8,
    name: String,
}

fn candidate_rank(
    model: &str,
    cost_nanos: Option<u64>,
    position: Option<(usize, usize)>,
) -> ProbeRank {
    let name = model.to_ascii_lowercase();
    let short = crate::config::short_model_name(&name);
    // Match a size or product tier at a boundary: "mini" is also part of
    // every Gemini ID and "8b" is a suffix of 128b.
    let words = short.split(|c: char| !c.is_ascii_alphanumeric());
    let has = |word| words.clone().any(|part| part == word);
    let unstable = name.contains(":free")
        || name.ends_with("-free")
        || name.contains("preview")
        || name.contains("experimental")
        || has("exp")
        || name.contains("thinking")
        || name.contains("reasoning");
    // Last resort for unpriced text models outside the compatibility list.
    let flash = has("flash");
    let family = if words.clone().any(|part| {
        matches!(
            part,
            "haiku" | "luna" | "nano" | "mini" | "instant" | "fast" | "8b" | "20b" | "27b"
        )
    }) || (flash && has("lite"))
    {
        0
    } else if flash {
        1
    } else if has("sonnet")
        || has("sol")
        || ["qwen", "llama", "mistral", "gemma"]
            .iter()
            .any(|s| short.starts_with(s))
    {
        2
    } else if words
        .clone()
        .any(|part| matches!(part, "opus" | "fable" | "mythos" | "pro" | "astra"))
    {
        4
    } else {
        3
    };
    let effort = match short.rsplit_once('-').map(|(_, suffix)| suffix) {
        Some("minimal" | "low") => 1,
        Some("medium") => 2,
        Some("high") => 3,
        Some("xhigh" | "max" | "ultra") => 4,
        _ => 0,
    };
    ProbeRank {
        cost_nanos: cost_nanos.unwrap_or(u64::MAX),
        compatibility: position.unwrap_or((usize::MAX, usize::MAX)),
        unstable,
        family,
        effort,
        name,
    }
}

fn probe_candidates<'a>(
    channel: &ChannelConfig,
    models: &'a [String],
) -> Vec<(ProbeRank, &'static str, &'a String)> {
    let order = ProbeModelOrder::current();
    let mut candidates = Vec::new();
    let mut metadata = HashMap::new();
    for profile in channel
        .capability_profiles
        .iter()
        .filter(|p| p.catalog_metadata)
    {
        let source = profile.catalog_source_model.as_deref();
        let (wire, cost, generator) = metadata
            .entry(profile.model_pattern.to_ascii_lowercase())
            .or_insert((source, None, false));
        // Several protocols can describe one route. Keep the first wire ID, as
        // catalog_identity does, and only combine quotes for that same route.
        if *wire == source {
            if let Some(quote) = profile.probe_cost_nanos {
                *cost = Some(cost.map_or(quote, |previous: u64| previous.min(quote)));
            }
            *generator |= profile.catalog_text_output == Some(false)
                || crate::media_models::catalog_native_operation(channel.source_driver(), profile)
                    .is_some();
        }
    }
    for model in models {
        let lower = model.to_ascii_lowercase();
        let short = crate::config::short_model_name(&lower);
        if crate::coding_gateway::is_non_conversational_model(model) {
            continue;
        }
        if matches!(short, "auto" | "router" | "bodybuilder")
            || lower == "openrouter/free"
            || short.ends_with(":batch")
        {
            continue;
        }
        if [
            "audio",
            "embedding",
            "guard",
            "realtime",
            "speech",
            "transcribe",
            "whisper",
            "tts",
            "image",
            "dall-e",
            "video",
            "moderation",
            "rerank",
        ]
        .iter()
        .any(|s| short.contains(s))
        {
            continue;
        }
        let (source, cost, generator) = metadata.get(&lower).copied().unwrap_or_default();
        if generator
            || crate::media_models::is_music_generator(model)
            || source.is_some_and(crate::media_models::is_music_generator)
        {
            continue;
        }
        let identity = catalog_identity_from_source(channel, model, source);
        let mut position = order.position(&identity);
        if position.is_none() && identity != *model {
            position = order.position(model);
        }
        if position.is_none()
            && channel.source_driver() == crate::source_driver::SourceDriverId::GeminiSubscription
        {
            position = order.position(&crate::antigravity_models::canonical_model_id(&identity));
        }
        let rank = candidate_rank(&identity, cost, position);
        candidates.push((rank, group(&identity), model));
    }
    candidates
}

pub(crate) fn preferred_probe_model(channel: &ChannelConfig, models: &[String]) -> Option<String> {
    probe_candidates(channel, models)
        .into_iter()
        .min()
        .map(|(_, _, model)| model.clone())
}

#[derive(Debug)]
struct ProbeTarget {
    group: &'static str,
    model: String,
    alternate: Option<String>,
}

fn representatives(channel: &ChannelConfig) -> Vec<ProbeTarget> {
    let mut candidates = probe_candidates(channel, &channel.models);
    candidates.sort_unstable();
    // The same configured model used by Test leads its group and, on success,
    // protocol verification. Never add an absent or non-chat model to the plan.
    if let Some(selected) = crate::detection::configured_probe_model(&channel.models, channel)
        && let Some(index) = candidates
            .iter()
            .position(|(_, _, model)| *model == selected)
    {
        candidates[..=index].rotate_right(1);
    }
    let mut seen = HashSet::new();
    candidates
        .iter()
        .filter(|(_, group, _)| seen.insert(*group))
        .map(|(rank, group, model)| {
            let vendor = rank.name.split_once('/').map(|(vendor, _)| vendor);
            let alternate = candidates
                .iter()
                .filter(|(other, family, _)| {
                    family == group
                        && crate::config::short_model_name(&other.name)
                            != crate::config::short_model_name(&rank.name)
                })
                // Prefer a second developer in the heterogeneous "other" group.
                // Equal preferences keep the existing cost and compatibility order.
                .min_by_key(|(other, _, _)| {
                    vendor.is_some_and(|v| other.name.split_once('/').is_none_or(|(w, _)| v == w))
                })
                .map(|(_, _, alternate)| (*alternate).clone());
            ProbeTarget {
                group,
                model: (*model).clone(),
                alternate,
            }
        })
        .collect()
}

fn driver_supply_enabled(channel: &ChannelConfig) -> bool {
    crate::source_driver::source_driver(channel.source_driver())
        .expect("configured source drivers come from the validated manifest")
        .subscription_contract()
        .is_none_or(|contract| contract.generation.default_enabled)
}

pub(crate) fn allows(channel: &ChannelConfig, model: &str) -> bool {
    if !driver_supply_enabled(channel) {
        return false;
    }
    let mut state = store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(snapshot) = state
        .channels
        .get_mut(&channel.id)
        .filter(|s| s.fingerprint == fingerprint(channel))
    else {
        return true;
    };
    let allowed = snapshot.allows(model);
    if !allowed {
        snapshot.last_demand_at = crate::now_unix();
    }
    allowed
}

pub(crate) fn effective_models(channel: &ChannelConfig, models: Vec<String>) -> Vec<String> {
    if !driver_supply_enabled(channel) {
        return Vec::new();
    }
    let state = store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(snapshot) = state
        .channels
        .get(&channel.id)
        .filter(|s| s.fingerprint == fingerprint(channel))
    else {
        return models
            .into_iter()
            .filter(|model| !crate::coding_gateway::is_non_conversational_model(model))
            .collect();
    };
    models
        .into_iter()
        .filter(|model| !crate::coding_gateway::is_non_conversational_model(model))
        .filter(|model| snapshot.allows(model))
        .collect()
}

// An active channel can re-evaluate a paused sibling group after its cooldown.
// Catalog reads, heartbeats and our own checks are not business demand.
pub(crate) fn note_activity(channel: &ChannelConfig) {
    if crate::upstream_transport::probe_budget_active() {
        return;
    }
    let mut state = store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(snapshot) = state
        .channels
        .get_mut(&channel.id)
        .filter(|s| s.fingerprint == fingerprint(channel))
    {
        snapshot.last_demand_at = crate::now_unix();
    }
}

fn catalog_identity(channel: &ChannelConfig, model: &str) -> String {
    let source = channel
        .capability_profiles
        .iter()
        .find(|p| p.catalog_metadata && p.model_pattern.eq_ignore_ascii_case(model))
        .and_then(|p| p.catalog_source_model.as_deref());
    catalog_identity_from_source(channel, model, source)
}

fn catalog_identity_from_source(
    channel: &ChannelConfig,
    model: &str,
    source: Option<&str>,
) -> String {
    match source {
        Some(source) => canonical_catalog_source(channel, source),
        None => crate::openrouter::upstream_model(channel, model),
    }
}

fn canonical_catalog_source(channel: &ChannelConfig, source: &str) -> String {
    // Compatibility with snapshots written before refresh preserved source IDs.
    // Only reconstruct known pathless OpenRouter aliases. A real namespace change
    // remains a different identity and must still invalidate the old conclusion.
    if channel.source_driver() == crate::source_driver::SourceDriverId::Openrouter
        && !source.contains('/')
    {
        crate::openrouter::upstream_model(channel, source)
    } else {
        source.to_string()
    }
}

/// Read the effective conclusions, not an incomplete later attempt or stale config copy.
/// Removed samples retain group suspensions; changed identities invalidate conclusions.
pub(crate) fn groups_for_channel(channel: &ChannelConfig) -> Vec<GroupResult> {
    let identity = fingerprint(channel);
    let state = store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    state
        .channels
        .get(&channel.id)
        .filter(|snapshot| snapshot.fingerprint == identity)
        .map(|snapshot| {
            snapshot
                .groups
                .values()
                .filter(|result| result.applies_to_catalog(channel))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

// Catalog reconciliation is off the per-request path. Changed upstream mappings
// do not inherit old hard gates; ordinary token refresh does not invalidate them.
pub(crate) fn reconcile_catalog(channel: &ChannelConfig) {
    let identity = fingerprint(channel);
    let state = store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(snapshot) = state
        .channels
        .get(&channel.id)
        .filter(|s| s.fingerprint == identity)
    else {
        return;
    };
    let revision = snapshot.revision;
    let had_verified_group = snapshot.groups.values().any(|g| g.status == "available");
    let retired: BTreeSet<_> = snapshot
        .groups
        .iter()
        .filter(|(_, result)| !result.applies_to_catalog(channel))
        .map(|(name, _)| name.clone())
        .collect();
    // Older clients already removed the conclusion when its sample retired.
    // The last real check still records which families were present. Queue a
    // replacement only for such a family, never for metadata-only discovery.
    let missing: Vec<_> = GROUPS
        .into_iter()
        .filter(|group| {
            (!snapshot.groups.contains_key(*group) || retired.contains(*group))
                && snapshot
                    .legacy_admitted_groups
                    .as_ref()
                    .map_or(had_verified_group, |legacy| !legacy.contains(*group))
                && snapshot.model_groups.values().any(|known| known == *group)
        })
        .collect();
    drop(state);
    // Ranking candidates can scan a large catalog. Request admission shares this lock.
    let mut replacements = BTreeMap::new();
    if !missing.is_empty() {
        for target in representatives(channel) {
            if missing.contains(&target.group) {
                replacements.insert(
                    target.group.to_owned(),
                    GroupResult {
                        group: target.group.to_owned(),
                        representative: crate::config::short_model_name(&target.model)
                            .to_ascii_lowercase(),
                        upstream_model: catalog_identity(channel, &target.model),
                        status: "deferred".into(),
                        cause: "representative_changed".into(),
                        replacement_pending: true,
                        next_probe_at: crate::now_unix(),
                        ..Default::default()
                    },
                );
            }
        }
    }
    if retired.is_empty() && replacements.is_empty() {
        return;
    }
    let mut state = store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(snapshot) = state
        .channels
        .get_mut(&channel.id)
        .filter(|s| s.fingerprint == identity && s.revision == revision)
    else {
        // A newer check or catalog reconciliation owns the conclusions.
        return;
    };
    snapshot.groups.retain(|name, _| !retired.contains(name));
    snapshot.groups.extend(replacements);
    snapshot.revision = snapshot.revision.saturating_add(1);
    if had_verified_group && snapshot.legacy_admitted_groups.is_none() {
        snapshot.legacy_admitted_groups = Some(BTreeSet::new());
    }
    snapshot.admission_pending = snapshot
        .legacy_admitted_groups
        .as_ref()
        .is_some_and(BTreeSet::is_empty)
        && !snapshot.groups.values().any(|g| g.status == "available");
    drop(state);
    persist();
}

pub(crate) fn admission_pending(channel: &ChannelConfig) -> bool {
    let state = store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    state
        .channels
        .get(&channel.id)
        .filter(|s| s.fingerprint == fingerprint(channel))
        .is_some_and(|s| s.admission_pending)
}

pub(crate) fn has_check_snapshot(channel: &ChannelConfig) -> bool {
    let identity = fingerprint(channel);
    store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .channels
        .get(&channel.id)
        .is_some_and(|snapshot| {
            snapshot.fingerprint == identity
                && snapshot.revision > 0
                && snapshot.groups.values().any(|result| {
                    matches!(
                        result.status.as_str(),
                        "available" | "suspended" | "inconclusive" | "deferred"
                    ) && !result.replacement_pending
                        && result.applies_to_catalog(channel)
                })
        })
}

pub(crate) fn recheck_due(channel: &ChannelConfig, now: i64) -> bool {
    let state = store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    !state.checking.contains(&channel.id)
        && state
            .channels
            .get(&channel.id)
            .filter(|s| s.fingerprint == fingerprint(channel))
            .is_some_and(|s| {
                s.groups
                    .values()
                    .any(|g| g.automatic_check_due(now, s.last_demand_at))
                    && (s.automatic_window_at <= now - 3600
                        || HOURLY_PROBE_BUDGET.saturating_sub(s.automatic_attempts)
                            >= ATTEMPTS_PER_GROUP)
            })
}

// Existing offline full recovery shares the same hourly envelope as due-group
// recovery. Reserve before awaiting, so cancellation/restarts cannot multiply spend.
pub(crate) fn reserve_offline_recovery_budget(channel: &ChannelConfig) -> usize {
    let mut state = store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if state.channels.len() >= 256 && !state.channels.contains_key(&channel.id) {
        return 0;
    }
    let snapshot = state.channels.entry(channel.id.clone()).or_default();
    let revision = fingerprint(channel);
    if snapshot.fingerprint != revision {
        *snapshot = Snapshot {
            legacy_admission_checked: !snapshot.fingerprint.is_empty(),
            fingerprint: revision,
            ..Default::default()
        };
    }
    let now = crate::now_unix();
    if snapshot.automatic_window_at <= now - 3600 {
        snapshot.automatic_window_at = now;
        snapshot.automatic_attempts = 0;
    }
    let reserved = HOURLY_PROBE_BUDGET.saturating_sub(snapshot.automatic_attempts);
    snapshot.automatic_attempts += reserved;
    drop(state);
    if reserved > 0 {
        persist();
    }
    reserved
}

tokio::task_local! { static AUTOMATIC_RECHECK: bool; }
pub(crate) fn is_automatic_recheck() -> bool {
    AUTOMATIC_RECHECK.try_with(|v| *v).unwrap_or(false)
}
pub(crate) async fn automatic_recheck<F: std::future::Future>(future: F) -> F::Output {
    AUTOMATIC_RECHECK.scope(true, future).await
}

struct CheckGuard(String);
impl Drop for CheckGuard {
    fn drop(&mut self) {
        store()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .checking
            .remove(&self.0);
    }
}

pub(crate) async fn check(channel: &ChannelConfig) -> Report {
    let mut targets = representatives(channel);
    if targets.is_empty() {
        return Report::default();
    }
    let revision = fingerprint(channel);
    let legacy_admitted = legacy_subscription_admitted(channel, &revision);
    {
        let mut state = store()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.checking.insert(channel.id.clone()) {
            return Report {
                groups: targets
                    .into_iter()
                    .map(|target| GroupResult {
                        group: target.group.into(),
                        representative: target.model,
                        status: "deferred".into(),
                        message: "channel check already running".into(),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            };
        }
        if is_automatic_recheck() {
            if let Some(snapshot) = state
                .channels
                .get_mut(&channel.id)
                .filter(|s| s.fingerprint == fingerprint(channel))
            {
                let now = crate::now_unix();
                targets.retain(|target| {
                    snapshot
                        .groups
                        .get(target.group)
                        .is_some_and(|g| g.automatic_check_due(now, snapshot.last_demand_at))
                });
                if snapshot.automatic_window_at <= now - 3600 {
                    snapshot.automatic_window_at = now;
                    snapshot.automatic_attempts = 0;
                }
                targets.truncate(
                    HOURLY_PROBE_BUDGET.saturating_sub(snapshot.automatic_attempts)
                        / ATTEMPTS_PER_GROUP,
                );
                snapshot.automatic_attempts += targets.len() * ATTEMPTS_PER_GROUP;
            } else {
                targets.clear();
            }
        }
        // Reserve the automatic recheck window before awaiting. Cancellation cannot
        // turn an expired suspended group into a 30-second paid polling loop.
        if let Some(snapshot) = state.channels.get_mut(&channel.id) {
            for group in snapshot.groups.values_mut().filter(|g| {
                (g.status == "suspended" || g.replacement_pending)
                    && targets.iter().any(|target| target.group == g.group)
            }) {
                group.next_probe_at = group.next_probe_at.max(crate::now_unix() + RECHECK_SECONDS);
            }
        }
        drop(state);
        persist();
    }
    let _guard = CheckGuard(channel.id.clone());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(45);
    let deadline = crate::detection::channel_check_deadline()
        .map(|parent| deadline.min(parent))
        .unwrap_or(deadline);
    let parallel = if channel.max_concurrency() == 0 {
        4
    } else {
        (channel.max_concurrency() as usize).min(4)
    };
    let mut results = stream::iter(targets.into_iter().enumerate().map(
        |(rank, target)| async move {
            // Scoped task-local accounting includes transport and adapter retries; it does not
            // affect ordinary traffic or credential/catalog POSTs.
            let ((result, test), used) = crate::upstream_transport::with_probe_budget(
                ATTEMPTS_PER_GROUP,
                check_group(channel, target, deadline),
            )
            .await;
            (
                rank,
                GroupResult {
                    attempts: used,
                    ..result
                },
                test,
            )
        },
    ))
    .buffer_unordered(parallel)
    .collect::<Vec<_>>()
    .await;
    // Protocol verification can issue further requests. Reuse the best
    // successful representative independently of completion or UI group order.
    let test = results
        .iter_mut()
        .filter(|(_, _, test)| test.is_some())
        .min_by_key(|(rank, _, _)| *rank)
        .and_then(|(_, _, test)| test.take());
    let mut groups: Vec<_> = results.into_iter().map(|(_, group, _)| group).collect();
    groups.sort_by(|a, b| a.group.cmp(&b.group));
    let report = Report {
        attempts: groups.iter().map(|group| group.attempts).sum(),
        test,
        groups,
    };
    let mut state = store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if state.channels.len() < 256 || state.channels.contains_key(&channel.id) {
        let snapshot = state.channels.entry(channel.id.clone()).or_default();
        if snapshot.fingerprint != revision {
            *snapshot = Snapshot {
                fingerprint: revision,
                ..Default::default()
            };
        }
        snapshot.model_groups = channel
            .models
            .iter()
            .map(|model| {
                (
                    crate::config::short_model_name(model).to_ascii_lowercase(),
                    group(&catalog_identity(channel, model)).into(),
                )
            })
            .collect();
        snapshot.merge_check(channel, &report.groups, legacy_admitted);
        drop(state);
        persist();
    }
    report
}

async fn check_group(
    channel: &ChannelConfig,
    target: ProbeTarget,
    deadline: tokio::time::Instant,
) -> (GroupResult, Option<ChannelUpstreamTestResult>) {
    let now = crate::now_unix();
    let mut model = target.model.as_str();
    let mut result = GroupResult {
        group: target.group.into(),
        upstream_model: catalog_identity(channel, model),
        representative: crate::config::short_model_name(model).to_ascii_lowercase(),
        status: "deferred".into(),
        checked_at: now,
        next_probe_at: now + RECHECK_SECONDS,
        ..Default::default()
    };
    let mut first_group_failure = None;
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let Ok(Ok(_slot)) = tokio::time::timeout_at(deadline, SLOTS.acquire()).await else {
        result.message = "waiting for local check capacity; no upstream failure".into();
        return (result, None);
    };
    for attempt_index in 0..ATTEMPTS_PER_GROUP {
        let attempt_deadline = deadline.min(tokio::time::Instant::now() + Duration::from_secs(22));
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        let attempt = tokio::time::timeout_at(
            attempt_deadline,
            test_channel_upstream_attempt(
                channel.clone(),
                Some(model.to_owned()),
                CHECK_PROMPT.into(),
            ),
        )
        .await;
        let error = match attempt {
            Ok(Ok(test)) => {
                result.status = "available".into();
                result.message.clear();
                result.cause.clear();
                result.rule_id.clear();
                result.next_probe_at = 0;
                return (result, Some(test));
            }
            Ok(Err(error)) => error,
            Err(_) => ProbeError {
                failure: None,
                message: "check deadline reached; availability not established".into(),
                deferred: true,
            },
        };
        let mut message = error.message.clone();
        for secret in [&channel.upstream_api_key, &channel.v2.credential_ref] {
            if !secret.is_empty() {
                message = message.replace(secret, "[redacted]");
            }
        }
        result.message = crate::upstream_failure::safe_excerpt(&message);
        let Some(failure) = error.failure.as_ref().filter(|_| !error.deferred) else {
            // A deferred or unclassified second attempt has no cause of its own.
            // Never attribute the first model's rejection to its replacement.
            result.cause.clear();
            result.rule_id.clear();
            if !error.deferred {
                result.status = "inconclusive".into();
            }
            break;
        };
        result.cause = failure.cause.clone();
        result.rule_id = failure.rule_id.clone();
        let delay = failure.retry_after_seconds.unwrap_or(0).max(0);
        result.next_probe_at = result
            .next_probe_at
            .max(crate::now_unix().saturating_add(delay));
        let model_rejected = failure.scope == "model"
            && failure.rejects_execution()
            && matches!(
                failure.cause.as_str(),
                "provider_eligibility_restricted"
                    | "location_unsupported"
                    | "model_unavailable"
                    | "model_entitlement"
            );
        if attempt_index == 0 && failure.group_failure() {
            first_group_failure = Some(model_rejected);
        }
        // Reuse the second attempt, never a third. Only an explicit pre-execution
        // refusal for this model can justify trying a different group member.
        if attempt_index == 0
            && model_rejected
            && delay == 0
            && let Some(alternate) = target.alternate.as_deref()
        {
            model = alternate;
            result.rejected_model = std::mem::take(&mut result.representative);
            result.representative = crate::config::short_model_name(model).to_ascii_lowercase();
            result.upstream_model = catalog_identity(channel, model);
            continue;
        }
        // A refusal for one model plus a transport failure on the next is
        // neither a confirmed outage nor two model-level refusals.
        if !failure.group_failure() || first_group_failure != Some(model_rejected) {
            result.status = "inconclusive".into();
            break;
        }
        if attempt_index + 1 == ATTEMPTS_PER_GROUP {
            result.status = "suspended".into();
            result.scope_inferred = true;
            result.model_rejections_only = model_rejected;
            result.automatic_confirmed = is_automatic_recheck()
                && matches!(
                    failure.cause.as_str(),
                    "location_unsupported" | "provider_eligibility_restricted"
                );
            break;
        }
        // Respect upstream not-before without spending the whole interactive deadline asleep.
        if delay > 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis((delay as u64 * 1000).max(250))).await;
    }
    (result, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe_result(latency_ms: u128, checked_at_unix: i64) -> ChannelUpstreamTestResult {
        ChannelUpstreamTestResult {
            http_status: 200,
            latency_ms,
            checked_at_unix,
            upstream_http_version: "http2".into(),
            model: "fixture-model".into(),
            content: "private-probe-output".into(),
            raw: "private-probe-body".into(),
            input_tokens: 1,
            output_tokens: 1,
        }
    }

    #[test]
    fn probe_metrics_survive_snapshot_reads_without_changing_admission() {
        let mut channel = crate::default_config().channels.remove(0);
        channel.id = "metrics-probe-roundtrip".into();
        let admission = has_check_snapshot(&channel);
        record_probe_observation(&channel, &probe_result(42, 123));
        assert_eq!(has_check_snapshot(&channel), admission);
        let request = crate::channel_concurrency::Guard::acquire(&channel.id, 1).unwrap();
        let measured = channel_metrics(&channel);
        assert_eq!(measured.latency_ms, 42);
        assert_eq!(measured.latency_checked_at_unix, 123);
        assert_eq!(measured.current_concurrency, 1);
        drop(request);
        assert_eq!(channel_metrics(&channel).current_concurrency, 0);
        assert_eq!(channel_metrics(&channel).latency_ms, 42);

        let observation = store()
            .lock()
            .unwrap()
            .probe_observations
            .get(&channel.id)
            .unwrap()
            .clone();
        let isolated = Store {
            version: 1,
            probe_observations: BTreeMap::from([(channel.id.clone(), observation)]),
            ..Default::default()
        };
        let bytes = serde_json::to_vec(&isolated).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("private-probe"));
        let restored = decode(&bytes).unwrap();
        assert!(restored.channels.is_empty());
        assert_eq!(restored.probe_observations[&channel.id].latency_ms, 42);
        assert_eq!(
            restored.probe_observations[&channel.id].checked_at_unix,
            123
        );
        assert!(
            decode(br#"{"version":1,"channels":{}}"#)
                .unwrap()
                .probe_observations
                .is_empty()
        );
        store()
            .lock()
            .unwrap()
            .probe_observations
            .remove(&channel.id);
    }

    #[test]
    fn probe_metrics_keep_the_latest_success_and_invalidate_changed_identity() {
        let mut channel = crate::default_config().channels.remove(0);
        channel.id = "metrics-probe-identity".into();
        record_probe_observation(&channel, &probe_result(80, 200));
        record_probe_observation(&channel, &probe_result(99, 100));
        assert_eq!(channel_metrics(&channel).latency_ms, 80);
        record_probe_observation(&channel, &probe_result(0, 300));
        assert_eq!(channel_metrics(&channel).latency_ms, 0);
        assert_eq!(channel_metrics(&channel).latency_checked_at_unix, 300);
        channel.name = "renamed".into();
        assert_eq!(channel_metrics(&channel).latency_checked_at_unix, 300);
        for change in ["credential", "proxy", "endpoint", "channel"] {
            let mut changed = channel.clone();
            match change {
                "credential" => changed.v2.credential_ref = "different-credential".into(),
                "proxy" => changed.v2.use_system_proxy = !changed.v2.use_system_proxy,
                "endpoint" => changed.surface_bindings[0].base_url = "http://127.0.0.1:1".into(),
                _ => changed.id = "unmeasured-channel".into(),
            }
            assert_eq!(
                channel_metrics(&changed).latency_checked_at_unix,
                0,
                "{change}"
            );
        }
        store()
            .lock()
            .unwrap()
            .probe_observations
            .remove(&channel.id);
    }

    #[tokio::test]
    async fn probe_metrics_use_completed_http_tests_and_survive_cached_refresh_and_failure() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        use warp::Filter;
        let fail = Arc::new(AtomicBool::new(false));
        let next_fail = fail.clone();
        let route = warp::any().map(move || {
            let (status, body) = if next_fail.load(Ordering::SeqCst) {
                (warp::http::StatusCode::BAD_REQUEST, serde_json::json!({"error":{"message":"fixture rejected"}}))
            } else {
                (warp::http::StatusCode::OK, serde_json::json!({"choices":[{"message":{"role":"assistant","content":"OK"},"finish_reason":"stop"}]}))
            };
            warp::reply::with_status(warp::reply::json(&body), status)
        });
        let (addr, server) = crate::bind_ephemeral!(route, ([127, 0, 0, 1], 0));
        let server = tokio::spawn(server);
        let mut channel = crate::coding_gateway::tests::channel(
            crate::source_driver::SourceDriverId::OpenAiApi,
            &format!("http://{addr}/v1"),
        );
        channel.id = "metrics-probe-http-roundtrip".into();
        channel.models = vec!["gpt-4o-mini".into()];
        channel.public_model = "gpt-4o-mini".into();
        channel.upstream_model = "gpt-4o-mini".into();
        let result = super::super::test_channel_upstream_model_inner(
            channel.clone(),
            "gpt-4o-mini".into(),
            "OK".into(),
        )
        .await
        .unwrap();
        assert!(result.checked_at_unix > 0);
        let measured = channel_metrics(&channel);
        assert_eq!(measured.latency_ms, result.latency_ms);
        assert_eq!(measured.latency_checked_at_unix, result.checked_at_unix);
        let ((_, health), attempts) = {
            let (refreshed, attempts) = crate::upstream_transport::with_probe_budget(
                0,
                super::super::validate_supplier_channel(
                    channel.clone(),
                    super::super::SupplierCheckMode::Cached,
                ),
            )
            .await;
            (refreshed.unwrap(), attempts)
        };
        assert_eq!(attempts, 0);
        assert_eq!(health.latency_ms, result.latency_ms);
        fail.store(true, Ordering::SeqCst);
        assert!(
            super::super::test_channel_upstream_model_inner(
                channel.clone(),
                "gpt-4o-mini".into(),
                "OK".into()
            )
            .await
            .is_err()
        );
        assert_eq!(
            channel_metrics(&channel).latency_checked_at_unix,
            result.checked_at_unix
        );
        assert_eq!(channel_metrics(&channel).latency_ms, result.latency_ms);
        store()
            .lock()
            .unwrap()
            .probe_observations
            .remove(&channel.id);
        server.abort();
    }

    #[tokio::test]
    async fn probe_metrics_refresh_activity_even_when_health_is_missing_or_channel_stopped() {
        let mut config = crate::default_config();
        let channel = &mut config.channels[0];
        channel.id = "metrics-stopped-api".into();
        channel.enabled = false;
        record_probe_observation(channel, &probe_result(30, 123));
        let channel_id = channel.id.clone();
        let request = crate::channel_concurrency::Guard::acquire(&channel_id, 1).unwrap();
        let state = crate::runtime::create_runtime_state(std::path::PathBuf::new(), config);
        let status = super::super::supplier_status_inner(&state).await.unwrap();
        assert!(status.channels.is_empty());
        let metrics = &status.channel_metrics.unwrap()[&channel_id];
        assert_eq!(metrics.current_concurrency, 1);
        assert_eq!(metrics.latency_ms, 30);
        drop(request);
        let status = super::super::supplier_status_inner(&state).await.unwrap();
        assert_eq!(
            status.channel_metrics.unwrap()[&channel_id].current_concurrency,
            0
        );
        store()
            .lock()
            .unwrap()
            .probe_observations
            .remove(&channel_id);
    }

    #[test]
    fn default_user_agent_preserves_the_legacy_check_fingerprint() {
        let channel = crate::default_config().channels.remove(0);
        let bindings = channel
            .surface_bindings
            .iter()
            .map(|binding| (&binding.surface, &binding.base_url))
            .collect::<Vec<_>>();
        let legacy_bytes = serde_json::to_vec(&(
            &channel.v2.source_driver,
            &channel.v2.credential_ref,
            &channel.v2.executor,
            &channel.v2.default_target,
            &bindings,
            &channel.upstream_api_key,
        ))
        .unwrap();
        assert_eq!(
            fingerprint(&channel),
            hex::encode(Sha256::digest(legacy_bytes))
        );
    }

    #[test]
    fn cached_check_requires_an_observation_for_the_current_identity_and_catalog() {
        let mut channel = crate::default_config().channels.remove(0);
        channel.id = "cached-check-snapshot-identity".into();
        channel.models = vec!["qwen-fixture".into()];
        let mut snapshot = Snapshot {
            fingerprint: fingerprint(&channel),
            revision: 1,
            ..Default::default()
        };
        store()
            .lock()
            .unwrap()
            .channels
            .insert(channel.id.clone(), snapshot.clone());
        assert!(
            !has_check_snapshot(&channel),
            "a budget reservation is not a check"
        );
        snapshot.merge(&[GroupResult {
            group: "other".into(),
            representative: "qwen-fixture".into(),
            upstream_model: "qwen-fixture".into(),
            status: "inconclusive".into(),
            ..Default::default()
        }]);
        store()
            .lock()
            .unwrap()
            .channels
            .insert(channel.id.clone(), snapshot);
        assert!(has_check_snapshot(&channel));
        let mut changed = channel.clone();
        changed.v2.credential_ref = "new-credential".into();
        assert!(!has_check_snapshot(&changed));
        changed = channel.clone();
        changed.v2.user_agent_profile = crate::channel_user_agent::PROFILE_OPENCODE.into();
        assert!(!has_check_snapshot(&changed));
        assert!(has_check_snapshot(&channel));
        changed = channel.clone();
        changed.models = vec!["unrelated-model".into()];
        assert!(!has_check_snapshot(&changed));
        reconcile_catalog(&changed);
        assert!(!has_check_snapshot(&changed));
        store().lock().unwrap().channels.remove(&channel.id);
    }

    #[tokio::test]
    async fn cached_activation_and_hot_registration_keep_admission_gates() {
        for pending in [false, true] {
            let mut channel = crate::default_config().channels.remove(0);
            channel.id = format!("cached-activation-admission-{pending}");
            channel.enabled = true;
            channel.models = vec!["qwen-fixture".into()];
            channel.surface_bindings[0].verification = crate::model::SurfaceVerification {
                state: "verified".into(),
                checked_at_unix: 1,
                summary: "old verification".into(),
            };
            let mut snapshot = Snapshot {
                fingerprint: fingerprint(&channel),
                admission_pending: pending,
                ..Default::default()
            };
            snapshot.merge(&[GroupResult {
                group: "other".into(),
                representative: "qwen-fixture".into(),
                upstream_model: "qwen-fixture".into(),
                status: if pending { "inconclusive" } else { "suspended" }.into(),
                ..Default::default()
            }]);
            store()
                .lock()
                .unwrap()
                .channels
                .insert(channel.id.clone(), snapshot);
            let (outcome, attempts) = crate::upstream_transport::with_probe_budget(
                0,
                super::super::validate_supplier_channel(
                    channel.clone(),
                    super::super::SupplierCheckMode::Activation,
                ),
            )
            .await;
            let (_, mut health) = outcome.unwrap();
            assert_eq!(attempts, 0);
            assert_eq!(health.status, "unavailable");
            assert_eq!(health.model_count, 0);
            // A prior failed/unverified admission must not be paid for again on restart.
            channel.surface_bindings[0].verification = Default::default();
            assert!(has_check_snapshot(&channel));
            let (again, attempts) = crate::upstream_transport::with_probe_budget(
                0,
                super::super::validate_supplier_channel(
                    channel.clone(),
                    super::super::SupplierCheckMode::Activation,
                ),
            )
            .await;
            assert_eq!(again.unwrap().1.status, "unavailable");
            assert_eq!(attempts, 0);
            // Even an older healthy runtime observation cannot override a model gate.
            health.status = "available".into();
            channel.enabled = true;
            channel.share_enabled = true;
            let mut cfg = crate::default_config();
            cfg.channels = vec![channel.clone()];
            let payload = super::super::supplier_registration_snapshot(
                &cfg,
                &[channel.id.clone()],
                &[health],
            );
            assert!(payload[0].models.is_empty());
            assert_eq!(
                payload[0].registration_health_status.as_deref(),
                Some("blocked")
            );
            store().lock().unwrap().channels.remove(&channel.id);
        }
    }

    #[test]
    fn legacy_subscription_admission_requires_real_matching_success_and_upgrades_once() {
        for source in [
            crate::source_driver::SourceDriverId::OpenAiSubscription,
            crate::source_driver::SourceDriverId::ClaudeSubscription,
            crate::source_driver::SourceDriverId::GeminiSubscription,
            crate::source_driver::SourceDriverId::GrokSubscription,
        ] {
            let mut channel = crate::default_config().channels.remove(0);
            channel.set_source_driver(source);
            channel.id = format!("legacy-admission-{source:?}");
            channel.models = vec!["gpt-luna".into()];
            channel.capability_profiles.clear();
            channel.surface_bindings = crate::source_driver_surface_bindings(source, "");
            channel = crate::project_channel_legacy_fields(channel);
            let config = crate::supplier_from_channel(&channel);
            let mut saved = super::super::default_subscription_safety_state(&config);
            let deferred = GroupResult {
                group: "openai_closed".into(),
                status: "deferred".into(),
                ..Default::default()
            };
            assert!(!legacy_subscription_success(&channel, None));
            assert!(
                !legacy_subscription_success(&channel, Some(&saved)),
                "default active state is not proof"
            );
            saved.last_status = 200;
            let admitted = legacy_subscription_success(&channel, Some(&saved));
            assert!(admitted, "{source:?}");
            // Reproduce a snapshot saved by the earlier false-negative bug.
            let mut snapshot = Snapshot {
                admission_pending: true,
                revision: 1,
                ..Default::default()
            };
            snapshot.merge_check(&channel, &[deferred.clone()], admitted);
            assert!(snapshot.allows("gpt-luna"));
            snapshot.merge_check(
                &channel,
                &[GroupResult {
                    group: "other".into(),
                    status: "suspended".into(),
                    ..Default::default()
                }],
                admitted,
            );
            assert!(!snapshot.allows("gpt-luna"), "a real suspension still wins");
            let mut new_identity = Snapshot {
                legacy_admission_checked: true,
                ..Default::default()
            };
            new_identity.merge_check(&channel, &[deferred], admitted);
            assert!(
                new_identity.admission_pending,
                "do not replay legacy success after identity changes"
            );
            saved.provider = "different-provider".into();
            assert!(!legacy_subscription_success(&channel, Some(&saved)));
            saved.provider = super::super::subscription_provider_from_config(&config);
            saved.channel_id = "different-channel".into();
            assert!(!legacy_subscription_success(&channel, Some(&saved)));
            saved.channel_id = channel.id.clone();
            saved.last_status = 429;
            assert!(!legacy_subscription_success(&channel, Some(&saved)));
        }
    }

    #[test]
    fn legacy_admission_marker_survives_serialization_and_identity_reset() {
        let mut channel = crate::default_config().channels.remove(0);
        channel.id = "legacy-admission-marker".into();
        store().lock().unwrap().channels.insert(
            channel.id.clone(),
            Snapshot {
                fingerprint: "old-identity".into(),
                ..Default::default()
            },
        );
        reserve_offline_recovery_budget(&channel);
        let mut state = store().lock().unwrap();
        let snapshot = state.channels.remove(&channel.id).unwrap();
        assert!(snapshot.legacy_admission_checked);
        let mut isolated = Store {
            version: 1,
            ..Default::default()
        };
        isolated.channels.insert(channel.id.clone(), snapshot);
        let decoded = decode(&serde_json::to_vec(&isolated).unwrap()).unwrap();
        assert!(decoded.channels[&channel.id].legacy_admission_checked);
        assert!(
            !serde_json::from_str::<Snapshot>("{}")
                .unwrap()
                .legacy_admission_checked
        );
    }

    #[tokio::test]
    async fn zero_attempt_check_preserves_legacy_execution_but_not_new_admission() {
        for verified in [false, true] {
            let mut channel = crate::default_config().channels.remove(0);
            channel.id = format!("availability-zero-budget-{verified}");
            channel.models = vec!["gpt-luna".into()];
            channel.public_model = channel.models[0].clone();
            channel.upstream_model = channel.public_model.clone();
            channel.capability_profiles.clear();
            for binding in &mut channel.surface_bindings {
                binding.verification.state = "verified".into(); // catalog only
                for protocol in &mut binding.protocols {
                    protocol.verification.state =
                        if verified { "verified" } else { "unknown" }.into();
                }
            }
            assert!(allows(&channel, "gpt-luna"));
            let (report, attempts) =
                crate::upstream_transport::with_probe_budget(0, check(&channel)).await;
            assert_eq!(attempts, 0);
            assert_eq!(report.attempts, 0);
            assert!(
                report
                    .groups
                    .iter()
                    .all(|g| matches!(g.status.as_str(), "inconclusive" | "deferred")),
                "{report:?}"
            );
            assert_eq!(
                effective_models(&channel, channel.models.clone()).len(),
                usize::from(verified)
            );
            store().lock().unwrap().channels.remove(&channel.id);
        }
    }

    #[test]
    fn inconclusive_checks_preserve_admission_and_effective_failure_scope() {
        let mut channel = crate::default_config().channels.remove(0);
        channel.models = vec!["gpt-luna".into(), "claude-haiku-4-5".into()];
        channel.capability_profiles.clear();
        channel.surface_bindings.clear();
        let mut snapshot = Snapshot::default();
        let result = |group: &str, status: &str| GroupResult {
            group: group.into(),
            status: status.into(),
            ..Default::default()
        };
        snapshot.merge_check(&channel, &[result("openai_closed", "deferred")], false);
        assert!(
            !snapshot.allows("gpt-luna"),
            "new channels still await admission"
        );
        snapshot.merge_check(&channel, &[result("openai_closed", "available")], false);
        snapshot.merge_check(&channel, &[result("anthropic_closed", "suspended")], false);
        snapshot.merge_check(
            &channel,
            &[
                result("openai_closed", "inconclusive"),
                result("anthropic_closed", "deferred"),
            ],
            false,
        );
        assert!(snapshot.allows("gpt-luna"));
        assert!(!snapshot.allows("claude-haiku-4-5"));
        snapshot.merge_check(&channel, &[result("other", "suspended")], false);
        assert!(
            !snapshot.allows("gpt-luna"),
            "confirmed other-group failure still blocks the channel"
        );

        channel
            .capability_profiles
            .push(crate::model::ChannelCapabilityProfile {
                non_stream_json: true,
                verification_state: "verified".into(),
                ..Default::default()
            });
        let mut poisoned = Snapshot {
            admission_pending: true,
            ..Default::default()
        };
        poisoned.merge_check(&channel, &[result("openai_closed", "deferred")], false);
        assert!(
            poisoned.allows("gpt-luna"),
            "repair a previously persisted inconclusive-only snapshot"
        );
    }

    #[test]
    fn a_successful_group_never_admits_an_unverified_group_including_old_snapshots() {
        let mut channel = crate::default_config().channels.remove(0);
        channel.capability_profiles.clear();
        channel.surface_bindings.clear();
        channel.models = vec!["claude-haiku-4.5".into(), "minimax-m2.1".into()];
        let inconclusive = GroupResult {
            group: "anthropic_closed".into(),
            representative: channel.models[0].clone(),
            upstream_model: channel.models[0].clone(),
            status: "inconclusive".into(),
            cause: "request_invalid".into(),
            ..Default::default()
        };
        let available = GroupResult {
            group: "other".into(),
            representative: channel.models[1].clone(),
            upstream_model: channel.models[1].clone(),
            status: "available".into(),
            ..Default::default()
        };
        // A snapshot written by the old channel-wide admission rule.
        let mut old = Snapshot {
            revision: 2,
            admission_pending: false,
            groups: [
                (inconclusive.group.clone(), inconclusive.clone()),
                (available.group.clone(), available.clone()),
            ]
            .into(),
            ..Default::default()
        };
        assert!(old.allows("minimax-m2.1"));
        assert!(!old.allows("claude-haiku-4.5"));
        assert!(!old.allows("gemini-new"));
        old.merge_check(&channel, &[inconclusive.clone()], false);
        assert!(!old.allows("claude-haiku-4.5"));
        let mut fresh = Snapshot::default();
        fresh.merge_check(&channel, &[inconclusive.clone(), available], false);
        assert!(fresh.allows("minimax-m2.1"));
        assert!(!fresh.allows("claude-haiku-4.5"));
        let saved: Snapshot = serde_json::from_slice(&serde_json::to_vec(&fresh).unwrap()).unwrap();
        assert!(!saved.allows("claude-haiku-4.5"));
        fresh.merge_check(
            &channel,
            &[GroupResult {
                status: "available".into(),
                ..inconclusive.clone()
            }],
            false,
        );
        fresh.merge_check(&channel, &[inconclusive], false);
        assert!(
            fresh.allows("claude-haiku-4.5"),
            "later uncertainty preserves that group's success"
        );
    }

    #[test]
    fn tool_catalog_excludes_suspended_local_groups_without_hiding_other_routes() {
        let mut config = crate::default_config();
        let mut channel = config.channels.remove(0);
        channel.id = "availability-tool-catalog".into();
        channel.enabled = true;
        channel.models = vec!["claude-fable-5".into(), "qwen-27b".into()];
        channel.public_model = "claude-fable-5".into();
        channel.upstream_model = channel.public_model.clone();
        store().lock().unwrap().channels.insert(
            channel.id.clone(),
            Snapshot {
                fingerprint: fingerprint(&channel),
                groups: BTreeMap::from([
                    (
                        "anthropic_closed".into(),
                        GroupResult {
                            group: "anthropic_closed".into(),
                            status: "suspended".into(),
                            ..Default::default()
                        },
                    ),
                    (
                        "other".into(),
                        GroupResult {
                            group: "other".into(),
                            status: "available".into(),
                            ..Default::default()
                        },
                    ),
                ]),
                ..Default::default()
            },
        );
        config.channels = vec![channel.clone()];
        let mut ready = HashSet::from([channel.id.clone()]);
        let ids = |config: &crate::model::ClientConfig, ready: &HashSet<String>| {
            let entries = crate::proxy::local_model_entries(config, ready);
            crate::tool_model_metadata::tool_models_from_response(
                &serde_json::json!({"data":entries}),
            )
            .into_iter()
            .map(|model| model.id)
            .collect::<Vec<_>>()
        };
        assert_eq!(ids(&config, &ready), ["qwen-27b"]);
        assert_eq!(
            config.channels[0].models, channel.models,
            "the source catalog remains intact"
        );

        let mut healthy = channel.clone();
        healthy.id = "availability-tool-catalog-healthy".into();
        ready.insert(healthy.id.clone());
        config.channels.push(healthy);
        assert_eq!(ids(&config, &ready), ["claude-fable-5", "qwen-27b"]);

        config.channels.pop();
        store()
            .lock()
            .unwrap()
            .channels
            .get_mut(&channel.id)
            .unwrap()
            .groups
            .get_mut("anthropic_closed")
            .unwrap()
            .status = "available".into();
        assert_eq!(
            ids(&config, &ready),
            ["claude-fable-5", "qwen-27b"],
            "recovery is visible on the next catalog read"
        );
        store().lock().unwrap().channels.remove(&channel.id);
    }

    #[test]
    fn ui_groups_read_effective_snapshot_without_config_evidence() {
        let mut channel = crate::default_config().channels.remove(0);
        channel.id = "availability-ui-snapshot".into();
        channel.models = vec!["gemini-flash-lite".into()];
        channel.detection_checks.clear();
        assert!(groups_for_channel(&channel).is_empty());
        let result = GroupResult {
            group: "google_closed".into(),
            representative: channel.models[0].clone(),
            upstream_model: catalog_identity(&channel, &channel.models[0]),
            status: "suspended".into(),
            checked_at: 123,
            attempts: 2,
            message: "User location is not supported".into(),
            ..Default::default()
        };
        let mut snapshot = Snapshot {
            fingerprint: fingerprint(&channel),
            ..Default::default()
        };
        snapshot.merge(&[result.clone()]);
        snapshot.merge(&[GroupResult {
            status: "inconclusive".into(),
            checked_at: 456,
            ..result
        }]);
        store()
            .lock()
            .unwrap()
            .channels
            .insert(channel.id.clone(), snapshot);
        let groups = groups_for_channel(&channel);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].status, "suspended");
        assert_eq!(groups[0].checked_at, 123);
        assert_eq!(groups[0].attempts, 2);
        let exported = serde_json::to_value(&groups).unwrap();
        assert!(exported[0].get("fingerprint").is_none());
        assert!(
            channel.detection_checks.is_empty(),
            "UI read must not mutate config"
        );
        channel.name = "renamed".into();
        channel.price_ratio = 0.5;
        assert_eq!(groups_for_channel(&channel).len(), 1);
        channel.v2.credential_ref.push_str("changed");
        assert!(groups_for_channel(&channel).is_empty());
        store().lock().unwrap().channels.remove(&channel.id);
    }

    #[tokio::test]
    async fn openrouter_refresh_and_snapshot_preserve_all_group_identities_and_gates() {
        use warp::Filter;
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        let ids = [
            "google/gemini-2.5-flash-lite",
            "google/gemini-3.8-flash",
            "anthropic/claude-3-haiku",
            "openai/gpt-5-nano",
            "mistralai/mistral-nemo",
        ];
        let route = warp::method().map(move |method: warp::http::Method| {
            assert_eq!(
                method,
                warp::http::Method::GET,
                "refresh must not run paid probes"
            );
            let refresh = seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let models = ids.map(|id| {
                // Catalog turnover must not heal the previously suspended family.
                let id = if refresh > 0 && id == "anthropic/claude-3-haiku" {
                    "anthropic/claude-sonnet-5.5"
                } else {
                    id
                };
                serde_json::json!({
                "id":id, "context_length":1000000, "supported_parameters":["tools"],
                "architecture":{"input_modalities":["text"],"output_modalities":["text"]}
                })
            });
            warp::reply::json(&serde_json::json!({"data": models}))
        });
        let (addr, server) = crate::bind_ephemeral!(route, ([127, 0, 0, 1], 0));
        let server = tokio::spawn(server);
        let mut channel = crate::default_config().channels.remove(0);
        channel.id = "availability-openrouter-refresh-roundtrip".into();
        channel.set_source_driver(crate::source_driver::SourceDriverId::Openrouter);
        channel.surface_bindings = crate::source_driver_surface_bindings(
            channel.source_driver(),
            &format!("http://{addr}"),
        );
        for surface in &mut channel.surface_bindings {
            surface.verification.state = "verified".into();
            for protocol in &mut surface.protocols {
                protocol.verification.state = "verified".into();
            }
        }
        channel.models = ids.map(str::to_string).to_vec();
        channel.public_model = ids[0].into();
        channel.upstream_model = ids[0].into();
        channel.capability_profiles.clear();
        let results = [ids[0], ids[2], ids[3], ids[4]].map(|source| GroupResult {
            group: group(source).into(),
            representative: crate::config::short_model_name(source).into(),
            upstream_model: source.into(),
            status: if group(source) == "other" {
                "available"
            } else {
                "suspended"
            }
            .into(),
            checked_at: 42,
            attempts: 2,
            ..Default::default()
        });
        let mut snapshot = Snapshot {
            fingerprint: fingerprint(&channel),
            ..Default::default()
        };
        snapshot.merge(&results);
        store()
            .lock()
            .unwrap()
            .channels
            .insert(channel.id.clone(), snapshot);
        for periodic in [false, true, false] {
            let report = if periodic {
                crate::detection::snapshot_channel(channel.clone()).await
            } else {
                crate::detection::refresh_channel(channel.clone()).await
            }
            .unwrap();
            let google: Vec<_> = report
                .model_capability_evidence
                .iter()
                .filter(|p| p.catalog_metadata && p.model_pattern == "gemini-2.5-flash-lite")
                .collect();
            assert_eq!(
                google.len(),
                3,
                "all native protocol catalogs retain the same source"
            );
            for profile in google {
                assert_eq!(profile.catalog_source_model.as_deref(), Some(ids[0]));
                assert_eq!(profile.context_tokens, Some(1000000));
            }
            crate::supplier::merge_channel_detection_result(&mut channel, &report);
            crate::openrouter::normalize_channel(&mut channel);
            reconcile_catalog(&channel);
            assert_eq!(
                groups_for_channel(&channel).len(),
                4,
                "group conclusions must survive representative retirement"
            );
            let permitted = effective_models(&channel, channel.models.clone());
            assert_eq!(
                permitted.len(),
                1,
                "closed-provider restrictions must survive refresh"
            );
            assert!(permitted[0].ends_with("mistral-nemo"));
            let config = crate::supplier_from_channel(&channel);
            let agent = crate::supplier::SupplierAgentConfig {
                client_id: "roundtrip-client".into(),
                session_id: "roundtrip-session".into(),
                suppliers: vec![config.clone()],
                server_ws_url: "ws://127.0.0.1:1".into(),
                server_quic_url: String::new(),
                access_token: std::sync::Arc::new(std::sync::Mutex::new(String::new())),
                account_refresh_notify: std::sync::Arc::new(tokio::sync::Notify::new()),
            };
            let payload = crate::supplier::supplier_register_payload(&agent, &config);
            assert_eq!(
                payload["models"],
                serde_json::json!(permitted),
                "platform registration uses the same gates"
            );
        }
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::Relaxed),
            2,
            "one free catalog GET per explicit refresh; periodic snapshots reuse the cache"
        );
        server.abort();
        store().lock().unwrap().channels.remove(&channel.id);
    }

    #[test]
    fn deferred_replacement_keeps_diagnostics_and_requires_fresh_demand_after_cooldown() {
        let group = "anthropic_closed";
        let model = "claude-sonnet-5-5";
        let mut snapshot = Snapshot {
            legacy_admitted_groups: Some(BTreeSet::new()),
            ..Default::default()
        };
        let sample = GroupResult {
            group: group.into(),
            representative: model.into(),
            upstream_model: model.into(),
            status: "deferred".into(),
            ..Default::default()
        };
        snapshot.merge(&[GroupResult {
            replacement_pending: true,
            next_probe_at: 100,
            ..sample.clone()
        }]);
        for (status, attempts, cause, retry_at, expected) in [
            ("deferred", 0, "", 90, 100),
            ("deferred", 1, "provider_overload", 250, 250),
            ("inconclusive", 1, "rate_limited", 330, 330),
            ("inconclusive", 1, "model_capacity", 400, 400),
            ("inconclusive", 1, "", 420, 420),
            ("inconclusive", 1, "network_error", 440, 440),
            ("inconclusive", 1, "timeout", 450, 450),
            ("inconclusive", 1, "provider_overload", 460, 460),
        ] {
            snapshot.merge(&[GroupResult {
                status: status.into(),
                attempts,
                cause: cause.into(),
                next_probe_at: retry_at,
                ..sample.clone()
            }]);
            let group_state = &snapshot.groups[group];
            assert_eq!(group_state.cause, cause);
            assert_eq!(group_state.attempts, attempts);
            assert_eq!(group_state.next_probe_at, expected);
            assert!(!group_state.automatic_check_due(expected - 1, expected - 1));
            assert!(!group_state.automatic_check_due(expected, expected - 1));
            assert!(group_state.automatic_check_due(expected, expected));
            assert!(!snapshot.allows(model));
            snapshot = serde_json::from_slice(&serde_json::to_vec(&snapshot).unwrap()).unwrap();
            assert!(snapshot.groups[group].replacement_pending);
        }
        for (status, cause, admitted) in [
            ("inconclusive", "", false),
            ("inconclusive", "request_invalid", false),
            ("inconclusive", "model_entitlement", false),
            ("available", "", true),
        ] {
            let mut finished = snapshot.clone();
            finished.merge(&[GroupResult {
                status: status.into(),
                cause: cause.into(),
                ..sample.clone()
            }]);
            assert!(!finished.groups[group].replacement_pending);
            assert!(!finished.groups[group].automatic_check_due(500, 500));
            assert_eq!(finished.allows(model), admitted);
        }
    }

    #[test]
    fn suspended_group_survives_catalog_gap_and_restart_until_successful_check() {
        let mut channel = crate::default_config().channels.remove(0);
        channel.id = "availability-retired-representative".into();
        channel.models = vec!["claude-3-haiku".into()];
        let result = GroupResult {
            group: "anthropic_closed".into(),
            representative: channel.models[0].clone(),
            upstream_model: catalog_identity(&channel, &channel.models[0]),
            status: "suspended".into(),
            checked_at: 42,
            ..Default::default()
        };
        let mut snapshot = Snapshot {
            fingerprint: fingerprint(&channel),
            ..Default::default()
        };
        snapshot.merge(&[result]);
        store()
            .lock()
            .unwrap()
            .channels
            .insert(channel.id.clone(), snapshot);
        channel.models.clear();
        reconcile_catalog(&channel);
        channel.models = vec!["claude-sonnet-5.5".into()];
        reconcile_catalog(&channel);
        assert!(has_check_snapshot(&channel));
        assert_eq!(
            groups_for_channel(&channel)[0].representative,
            "claude-3-haiku"
        );
        assert!(effective_models(&channel, channel.models.clone()).is_empty());
        assert_eq!(representatives(&channel)[0].model, "claude-sonnet-5.5");
        let mut state = store().lock().unwrap();
        let saved = serde_json::to_vec(&*state).unwrap();
        let mut restored = decode(&saved)
            .unwrap()
            .channels
            .remove(&channel.id)
            .unwrap();
        assert!(!restored.allows("claude-sonnet-5.5"));
        restored.merge(&[GroupResult {
            group: "anthropic_closed".into(),
            representative: channel.models[0].clone(),
            upstream_model: catalog_identity(&channel, &channel.models[0]),
            status: "available".into(),
            ..Default::default()
        }]);
        assert!(restored.allows("claude-sonnet-5.5"));
        state.channels.remove(&channel.id);
    }

    #[tokio::test]
    async fn confirming_failure_honors_the_upstreams_latest_retry_after() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use warp::Filter;
        let attempts = std::sync::Arc::new(AtomicUsize::new(0));
        let route = warp::post().map(move || {
            let retry_after = if attempts.fetch_add(1, Ordering::Relaxed) == 0 { "0" } else { "7200" };
            let body = warp::reply::json(&serde_json::json!({"error":{"message":"User location is not supported for the API use."}}));
            warp::reply::with_header(warp::reply::with_status(body, warp::http::StatusCode::BAD_REQUEST), "Retry-After", retry_after)
        });
        let (addr, server) = crate::bind_ephemeral!(route, ([127, 0, 0, 1], 0));
        let server = tokio::spawn(server);
        let mut channel = crate::channel_from_supplier(
            "confirming-retry-after".into(),
            &crate::default_supplier_config(),
        );
        channel.set_source_driver(crate::source_driver::SourceDriverId::CustomEndpoint);
        channel.surface_bindings = crate::source_driver_surface_bindings(
            channel.source_driver(),
            &format!("http://{addr}"),
        );
        channel.models = vec!["gemini-flash-lite".into()];
        let started = crate::now_unix();
        let report = check(&channel).await;
        assert_eq!(report.attempts, 2, "{report:?}");
        assert_eq!(report.groups[0].status, "suspended");
        assert!(
            report.groups[0].next_probe_at >= started + 7200,
            "{report:?}"
        );
        server.abort();
        store().lock().unwrap().channels.remove(&channel.id);
    }

    #[tokio::test]
    async fn retired_representative_recovers_only_its_family_on_demand() {
        use warp::Filter;
        let route = warp::post().and(warp::body::json()).map(|body: serde_json::Value| {
            assert_eq!(body["model"], "claude-sonnet-5-5");
            warp::reply::json(&serde_json::json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"OK"}}]}))
        });
        let (addr, server) = crate::bind_ephemeral!(route, ([127, 0, 0, 1], 0));
        let server = tokio::spawn(server);
        let mut channel = crate::channel_from_supplier(
            "retired-group-recovery".into(),
            &crate::default_supplier_config(),
        );
        channel.set_source_driver(crate::source_driver::SourceDriverId::CustomEndpoint);
        channel.surface_bindings = crate::source_driver_surface_bindings(
            channel.source_driver(),
            &format!("http://{addr}"),
        );
        let gemini = "gemini-4-hydrogen";
        let old = "claude-sonnet-4-6";
        let new = "claude-sonnet-5-5";
        channel.models = vec![gemini.into(), new.into()];
        // The previous release may already have discarded the retired sample.
        for already_removed in [false, true] {
            let mut snapshot = Snapshot {
                fingerprint: fingerprint(&channel),
                model_groups: [old, gemini]
                    .into_iter()
                    .map(|m| (m.into(), group(m).into()))
                    .collect(),
                legacy_admitted_groups: Some(BTreeSet::new()),
                ..Default::default()
            };
            for model in [old, gemini] {
                if model == old && already_removed {
                    continue;
                }
                snapshot.merge(&[GroupResult {
                    group: group(model).into(),
                    representative: model.into(),
                    upstream_model: model.into(),
                    status: "available".into(),
                    ..Default::default()
                }]);
            }
            store()
                .lock()
                .unwrap()
                .channels
                .insert(channel.id.clone(), snapshot);
            reconcile_catalog(&channel);
            assert_eq!(effective_models(&channel, channel.models.clone()), [gemini]);
            assert!(!recheck_due(&channel, crate::now_unix()));
            note_activity(&channel);
            assert!(recheck_due(&channel, crate::now_unix()));
            reconcile_catalog(&channel);
            let result = automatic_recheck(check(&channel)).await;
            assert_eq!(result.attempts, 1, "{result:?}");
            assert_eq!(result.groups.len(), 1);
            assert_eq!(result.groups[0].status, "available");
            assert_eq!(result.groups[0].representative, new);
            assert_eq!(
                effective_models(&channel, channel.models.clone()),
                [gemini, new]
            );
            assert!(!recheck_due(&channel, crate::now_unix() + RECHECK_SECONDS));
        }
        server.abort();
        store().lock().unwrap().channels.remove(&channel.id);
    }

    #[test]
    fn openrouter_legacy_short_source_identity_is_compatible_but_namespace_changes_are_not() {
        let mut channel = crate::default_config().channels.remove(0);
        channel.id = "availability-legacy-source".into();
        channel.set_source_driver(crate::source_driver::SourceDriverId::Openrouter);
        channel.models = vec!["gemini-2.5-flash-lite".into()];
        channel.capability_profiles = vec![crate::model::ChannelCapabilityProfile {
            model_pattern: channel.models[0].clone(),
            catalog_metadata: true,
            catalog_source_model: Some(channel.models[0].clone()),
            ..Default::default()
        }];
        for saved_source in ["gemini-2.5-flash-lite", "google/gemini-2.5-flash-lite"] {
            let result = GroupResult {
                group: "google_closed".into(),
                representative: channel.models[0].clone(),
                upstream_model: saved_source.into(),
                status: "suspended".into(),
                ..Default::default()
            };
            let mut snapshot = Snapshot {
                fingerprint: fingerprint(&channel),
                ..Default::default()
            };
            snapshot.merge(&[result]);
            store()
                .lock()
                .unwrap()
                .channels
                .insert(channel.id.clone(), snapshot);
            reconcile_catalog(&channel);
            assert_eq!(groups_for_channel(&channel).len(), 1);
            assert!(effective_models(&channel, channel.models.clone()).is_empty());
        }
        channel.capability_profiles[0].catalog_source_model =
            Some("different/gemini-2.5-flash-lite".into());
        reconcile_catalog(&channel);
        assert!(groups_for_channel(&channel).is_empty());
        store().lock().unwrap().channels.remove(&channel.id);
    }

    #[test]
    fn ui_groups_reject_removed_representatives_and_changed_upstream_mappings() {
        let mut channel = crate::default_config().channels.remove(0);
        channel.id = "availability-ui-catalog".into();
        channel.models = vec!["qwen-mini".into()];
        let result = GroupResult {
            group: "other".into(),
            representative: channel.models[0].clone(),
            upstream_model: catalog_identity(&channel, &channel.models[0]),
            status: "available".into(),
            ..Default::default()
        };
        let mut snapshot = Snapshot {
            fingerprint: fingerprint(&channel),
            ..Default::default()
        };
        snapshot.merge(&[result]);
        store()
            .lock()
            .unwrap()
            .channels
            .insert(channel.id.clone(), snapshot);
        assert_eq!(groups_for_channel(&channel).len(), 1);
        channel.models.clear();
        assert!(groups_for_channel(&channel).is_empty());
        channel.models = vec!["qwen-mini".into()];
        channel
            .capability_profiles
            .push(crate::model::ChannelCapabilityProfile {
                model_pattern: "qwen-mini".into(),
                catalog_metadata: true,
                catalog_source_model: Some("different/qwen-mini".into()),
                ..Default::default()
            });
        assert!(groups_for_channel(&channel).is_empty());
        store().lock().unwrap().channels.remove(&channel.id);
    }

    #[test]
    fn group_identity_is_bounded_and_open_weights_are_other() {
        for model in [
            "google/gemma-4",
            "openai/gpt-oss-120b",
            "unknown/gpt-8",
            "openrouter/auto",
            "qwen3.8-27b",
        ] {
            assert_eq!(group(model), "other");
        }
        assert_eq!(group("CLAUDE-new-model"), "anthropic_closed");
        assert_eq!(group("gemini-future:free"), "google_closed");
        assert_eq!(group("openai/gpt-6-mini"), "openai_closed");
        assert_eq!(group("codex-future-model"), "openai_closed");
    }
    #[test]
    fn admission_retains_source_and_does_not_resurrect_defaults() {
        let mut snapshot = Snapshot::default();
        snapshot.merge(&[GroupResult {
            group: "anthropic_closed".into(),
            status: "suspended".into(),
            ..Default::default()
        }]);
        assert!(!snapshot.allows("claude-opus-future"));
        assert!(snapshot.allows("qwen-future"));
        snapshot.merge(&[GroupResult {
            group: "anthropic_closed".into(),
            status: "deferred".into(),
            ..Default::default()
        }]);
        assert!(!snapshot.allows("claude-opus-future"));
        snapshot.merge(&[GroupResult {
            group: "other".into(),
            status: "suspended".into(),
            ..Default::default()
        }]);
        assert!(!snapshot.allows("gpt-next"));
        snapshot.merge(&[GroupResult {
            group: "other".into(),
            status: "available".into(),
            ..Default::default()
        }]);
        assert!(snapshot.allows("qwen-future"));
        assert!(
            !snapshot.allows("gpt-next"),
            "other-group recovery does not admit a new group"
        );
        assert!(!snapshot.allows("claude-opus-future"));
    }
    #[test]
    fn stored_evidence_tolerates_future_fields_but_not_future_versions() {
        assert!(decode(br#"{"version":2}"#).is_none());
        assert!(decode(b"broken").is_none());
        let state = decode(br#"{"version":1,"future":true,"channels":{"x":{"groups":{"other":{"status":"new-state"}}}}}"#).unwrap();
        assert!(state.channels["x"].allows("model"));
        let state = decode(br#"{"version":1,"channels":{"x":{"admission_pending":true,"groups":{"other":{"status":"future-state"}}}}}"#).unwrap();
        assert!(state.channels["x"].allows("model"));
    }

    #[test]
    fn offline_recovery_budget_is_shared_and_reserved_before_execution() {
        let mut channel = crate::default_config().channels.remove(0);
        channel.id = "availability-offline-budget".into();
        assert_eq!(reserve_offline_recovery_budget(&channel), 8);
        assert_eq!(reserve_offline_recovery_budget(&channel), 0);
        assert!(allows(&channel, "gpt-luna"));
        let mut state = store().lock().unwrap();
        state
            .channels
            .get_mut(&channel.id)
            .unwrap()
            .automatic_window_at -= 3601;
        drop(state);
        assert_eq!(reserve_offline_recovery_budget(&channel), 8);
    }
    #[test]
    fn absent_or_automatic_defaults_use_cheap_regular_representatives() {
        let mut channel = crate::default_config().channels.remove(0);
        channel.upstream_model = "auto".into();
        channel.public_model.clear();
        channel.models = [
            "claude-opus-5",
            "claude-haiku-4-5",
            "gemini-pro",
            "gemini-flash-lite",
            "gpt-large",
            "gpt-mini",
            "auto",
            "openrouter/free",
            "qwen-mini:free",
            "qwen-27b",
            "text-embedding-3",
        ]
        .map(str::to_string)
        .to_vec();
        let selected = representatives(&channel);
        assert_eq!(selected.len(), 4);
        for model in [
            "qwen-27b",
            "claude-haiku-4-5",
            "gemini-flash-lite",
            "gpt-mini",
        ] {
            assert!(selected.iter().any(|target| target.model == model));
        }
    }

    #[test]
    fn agy_representatives_follow_the_offered_models_and_catalog_quotes() {
        let mut channel = crate::default_config().channels.remove(0);
        channel.set_source_driver(crate::source_driver::SourceDriverId::GeminiSubscription);
        channel.subscription.antigravity_agy = true;
        channel.upstream_model.clear();
        channel.public_model.clear();
        channel.models = [
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "gemini-4-carbon",
            "gemini-4-hydrogen-high",
            "gemini-4-hydrogen-low",
            "gemini-4-hydrogen",
            "gemini-4-neon",
            "gemini-pro-orchestrator",
        ]
        .map(str::to_owned)
        .to_vec();
        channel.capability_profiles.clear();
        let google = |channel: &ChannelConfig| {
            representatives(channel)
                .into_iter()
                .find(|target| target.group == "google_closed")
                .unwrap()
                .model
        };
        assert_eq!(google(&channel), "gemini-4-hydrogen");
        // A new preference on its own does not retire the previous successful sample.
        let previous = GroupResult {
            representative: "gemini-4-carbon".into(),
            upstream_model: "gemini-4-carbon".into(),
            status: "available".into(),
            ..Default::default()
        };
        assert!(previous.applies_to_catalog(&channel));
        channel.models.retain(|model| model != "gemini-4-hydrogen");
        assert_eq!(google(&channel), "gemini-4-hydrogen-low");
        channel
            .models
            .retain(|model| !model.starts_with("gemini-4-hydrogen"));
        // Without quotes the lower tier is the cheaper probe estimate.
        assert_eq!(google(&channel), "gemini-4-carbon");
        channel.models.push("gemini-3.8-flash".into());
        assert_eq!(google(&channel), "gemini-3.8-flash");

        for (model, cost) in [("gemini-4-carbon", 5), ("gemini-3.8-flash", 10)] {
            channel
                .capability_profiles
                .push(crate::model::ChannelCapabilityProfile {
                    catalog_metadata: true,
                    model_pattern: model.into(),
                    probe_cost_nanos: Some(cost),
                    ..Default::default()
                });
        }
        assert_eq!(google(&channel), "gemini-4-carbon", "channel quote wins");
        let mut repeated = channel.capability_profiles.last().unwrap().clone();
        repeated.model_pattern = "gemini-4-carbon".into();
        repeated.probe_cost_nanos = None;
        channel.capability_profiles.push(repeated);
        assert_eq!(
            google(&channel),
            "gemini-4-carbon",
            "a second protocol can omit the quote"
        );
        channel.capability_profiles[0].probe_cost_nanos = Some(10);
        assert_eq!(
            google(&channel),
            "gemini-3.8-flash",
            "equal quotes use tier order"
        );
    }

    #[tokio::test]
    async fn automatic_probes_follow_the_effective_tiers_and_member_order() {
        use crate::model::{LocalModelCompatibilityProfile, ModelCompatibilityGroupConfig};
        let mut config = crate::default_config();
        config.allow_model_substitution = false;
        config.account_platform_id = "probe-platform".into();
        config.account_user_id = "probe-user".into();
        let profile_key = "probe-platform::probe-user";
        config.model_compatibility_profiles.insert(
            profile_key.into(),
            LocalModelCompatibilityProfile {
                model_groups: vec![
                    ModelCompatibilityGroupConfig {
                        models: vec!["gemini-a".into()],
                        ..Default::default()
                    },
                    ModelCompatibilityGroupConfig {
                        models: vec!["gemini-b".into(), "gemini-c".into(), "gemini-absent".into()],
                        match_models: vec!["gemini-selector".into()],
                        ..Default::default()
                    },
                    ModelCompatibilityGroupConfig {
                        models: vec!["gemini-disabled".into()],
                        disabled: true,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
        );
        let mut channel = crate::default_config().channels.remove(0);
        channel.upstream_model.clear();
        channel.public_model.clear();
        channel.models = [
            "gemini-a",
            "gemini-b",
            "GEMINI-C",
            "gemini-disabled",
            "gemini-selector",
        ]
        .map(str::to_owned)
        .to_vec();
        let selected = || async {
            let model = crate::detection::pick_primary_model(&channel.models, &channel);
            let targets = representatives(&channel);
            assert_eq!(targets.len(), 1);
            assert_eq!(targets[0].group, "google_closed");
            assert_eq!(targets[0].model, model);
            model
        };
        let original = ProbeModelOrder::from_config(Some(&config));
        let groups = &mut config
            .model_compatibility_profiles
            .get_mut(profile_key)
            .unwrap()
            .model_groups;
        groups[1].models.swap(0, 1);
        let reordered = ProbeModelOrder::from_config(Some(&config));
        // Concurrent checks see the list that was active when each began.
        let (first, second) = tokio::join!(original.scope(selected()), reordered.scope(selected()));
        assert_eq!(first, "GEMINI-C");
        assert_eq!(second, "gemini-b");

        channel.upstream_model = "gemini-a".into();
        ProbeModelOrder::from_config(Some(&config))
            .scope(async {
                assert_eq!(
                    crate::detection::pick_primary_model(&channel.models, &channel),
                    "gemini-a"
                );
                assert_eq!(representatives(&channel)[0].model, "gemini-a");
            })
            .await;
    }

    #[test]
    fn representative_skips_opencode_system_one_models_and_ranks_free_suffixes_as_unstable() {
        let mut channel = crate::default_config().channels.remove(0);
        channel.set_source_driver(crate::source_driver::SourceDriverId::OpencodeConsole);
        channel.models = [
            "jev-1.13",
            "jev-1.13-free",
            "big-pickle",
            "deepseek-v4.1-flash-free",
            "deepseek-v4.1-flash",
        ]
        .map(str::to_string)
        .to_vec();

        let selected = representatives(&channel);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].group, "other");
        assert_eq!(selected[0].model, "deepseek-v4.1-flash");
        assert!(
            candidate_rank("deepseek-v4.1-flash-free", None, None).unstable,
            "OpenCode's terminal -free marker should be treated like :free"
        );
        assert!(!candidate_rank("deepseek-v4.1-flash", None, None).unstable);
    }

    #[test]
    fn effective_models_excludes_opencode_system_one_models_without_a_snapshot() {
        let mut channel = crate::default_config().channels.remove(0);
        channel.id = "availability-opencode-system-one-filter".into();
        channel.set_source_driver(crate::source_driver::SourceDriverId::OpencodeConsole);
        let models = vec![
            "jev-1.13".to_string(),
            "jev-1.13-free".to_string(),
            "big-pickle".to_string(),
        ];
        assert_eq!(
            effective_models(&channel, models),
            vec!["big-pickle".to_string()]
        );
    }

    #[tokio::test]
    async fn openrouter_full_check_uses_the_selected_chat_model_and_never_buys_music() {
        use serde_json::json;
        use warp::Filter;
        const KIMI: &str = "moonshotai/kimi-k3.2-flash";
        let seen = Arc::new(Mutex::new(Vec::new()));
        let requests = seen.clone();
        let get = warp::get().map(|| {
            warp::reply::json(&json!({"data": [
                {"id": "aaa/costly-chat", "architecture":{"output_modalities":["text"]},
                    "pricing":{"prompt":"0","completion":"0","request":"0.5"}},
                {"id": "google/lyria-4", "architecture":{"output_modalities":["text","audio"]},
                    "pricing":{"prompt":"0","completion":"0","request":"0.1"}},
                {"id": "qwen/cheap-chat", "architecture":{"output_modalities":["text"]},
                    "pricing":{"prompt":"0.0000001","completion":"0"}},
                {"id": "qwen/another-chat", "architecture":{"output_modalities":["text"]},
                    "pricing":{"prompt":"0.0000002","completion":"0"}},
                {"id": KIMI, "architecture":{"output_modalities":["text"]},
                    "pricing":{"prompt":"0.000002","completion":"0.00001"}},
                {"id": "google/gemini-2.5-flash-lite"},
                {"id": "anthropic/claude-haiku-5.5"},
                {"id": "openai/gpt-5-nano"}
            ]}))
        });
        let reply = move |path: warp::path::FullPath, body: serde_json::Value| {
            use warp::http::StatusCode;
            // The Responses capability checks intentionally send null model/input.
            // Keep every actual inference request in the selection assertions.
            if (path.as_str().ends_with("/responses/compact")
                || path.as_str().ends_with("/responses/input_tokens"))
                && body["model"].is_null()
                && body["input"].is_null()
            {
                return warp::reply::with_status(
                    warp::reply::json(&json!({})),
                    StatusCode::BAD_REQUEST,
                );
            }
            let model = body["model"].as_str().unwrap_or_default();
            requests.lock().unwrap().push(model.to_owned());
            let (status, response) = if model == KIMI {
                (
                    StatusCode::OK,
                    json!({"choices":[{
                        "finish_reason":"stop","message":{"content":"OK"}
                    }]}),
                )
            } else {
                (
                    StatusCode::FORBIDDEN,
                    json!({"error":{
                        "code":403,
                        "message":"The request is prohibited due to a violation of provider Terms Of Service."
                    }}),
                )
            };
            warp::reply::with_status(warp::reply::json(&response), status)
        };
        let post = warp::post()
            .and(warp::path::full())
            .and(warp::body::json())
            .map(reply);
        let (addr, server) = crate::bind_ephemeral!(get.or(post), ([127, 0, 0, 1], 0));
        let server = tokio::spawn(server);
        let mut channel = crate::default_config().channels.remove(0);
        channel.id = "availability-openrouter-kimi".into();
        channel.set_source_driver(crate::source_driver::SourceDriverId::Openrouter);
        channel.surface_bindings = crate::source_driver_surface_bindings(
            channel.source_driver(),
            &format!("http://{addr}"),
        );
        channel.models = vec![KIMI.into()];
        channel.upstream_model = "kimi-k3.2-flash".into();
        channel.public_model = channel.upstream_model.clone();
        channel.capability_profiles.clear();
        let catalog = crate::detection::refresh_channel(channel.clone())
            .await
            .unwrap();
        // First discovery has no user choice yet. A fixed-fee model at the
        // front of the catalog must not be mistaken for the selected model.
        let mut fresh = channel.clone();
        fresh.models.clear();
        fresh.public_model.clear();
        fresh.upstream_model.clear();
        crate::supplier::merge_channel_detection_result(&mut fresh, &catalog);
        assert_eq!(fresh.upstream_model, "qwen/cheap-chat");
        assert_eq!(representatives(&fresh)[0].model, "qwen/cheap-chat");
        crate::supplier::merge_channel_detection_result(&mut channel, &catalog);
        assert!(seen.lock().unwrap().is_empty());
        let selected = crate::detection::pick_primary_model(&channel.models, &channel);
        crate::supplier::test_channel_upstream_model_manual(
            channel.clone(),
            selected,
            CHECK_PROMPT.into(),
        )
        .await
        .unwrap();
        assert_eq!(*seen.lock().unwrap(), [KIMI]);
        seen.lock().unwrap().clear();
        let detection = crate::detection::detect_channel(channel.clone())
            .await
            .unwrap();
        let report = detection.availability.unwrap();
        assert_eq!(report.attempts, 7, "{report:?}");
        assert_eq!(report.groups.len(), 4);
        assert_eq!(
            report
                .groups
                .iter()
                .filter(|g| g.status == "suspended")
                .count(),
            3
        );
        assert_eq!(
            crate::openrouter::upstream_model(&channel, &report.test.unwrap().model),
            KIMI
        );
        assert!(allows(&channel, "kimi-k3.2-flash"));
        assert!(!allows(&channel, "gpt-5-nano"));
        let other_requests = || {
            seen.lock()
                .unwrap()
                .iter()
                .filter(|id| group(id) == "other")
                .cloned()
                .collect::<Vec<_>>()
        };
        let other = other_requests();
        assert!(
            other.len() > 1 && other.iter().all(|model| model == KIMI),
            "{other:?}"
        );

        // A rejected first sample can use the remaining slot for a different
        // developer. The successful fallback must not re-admit the first model.
        channel.models.retain(|model| group(model) == "other");
        channel.upstream_model = "qwen/cheap-chat".into();
        channel.public_model = channel.upstream_model.clone();
        seen.lock().unwrap().clear();
        let report = check(&channel).await;
        assert_eq!(other_requests(), ["qwen/cheap-chat", KIMI]);
        assert_eq!(report.attempts, 2);
        assert_eq!(report.groups[0].rejected_model, "cheap-chat");
        assert_eq!(report.groups[0].upstream_model, KIMI);
        assert_eq!(report.groups[0].status, "available");
        assert!(!allows(&channel, "qwen/cheap-chat"));
        assert!(allows(&channel, KIMI));
        let saved = serde_json::to_vec(&*store().lock().unwrap()).unwrap();
        let restored = decode(&saved).unwrap();
        assert!(!restored.channels[&channel.id].allows("cheap-chat"));
        assert!(restored.channels[&channel.id].allows(KIMI));

        // A tighter outer budget may prevent the alternate from reaching the
        // upstream. Preserve its previous success, with no spurious 403 on it.
        seen.lock().unwrap().clear();
        let (limited, used) =
            crate::upstream_transport::with_probe_budget(1, check(&channel)).await;
        assert_eq!(used, 1);
        assert_eq!(other_requests(), ["qwen/cheap-chat"]);
        let deferred = &limited.groups[0];
        assert_eq!(deferred.status, "deferred");
        assert!(deferred.cause.is_empty() && deferred.rule_id.is_empty());
        assert!(allows(&channel, KIMI));
        assert!(!allows(&channel, "qwen/cheap-chat"));

        // A generator selected as default is never a fallback text sample either.
        channel.upstream_model = "lyria-4".into();
        channel.public_model = channel.upstream_model.clone();
        let targets = representatives(&channel);
        let other = targets
            .iter()
            .find(|target| target.group == "other")
            .unwrap();
        assert!(other.model.ends_with("cheap-chat"));
        assert!(
            other
                .alternate
                .as_deref()
                .unwrap()
                .ends_with("kimi-k3.2-flash")
        );
        seen.lock().unwrap().clear();
        let selected = crate::detection::pick_primary_model(&channel.models, &channel);
        assert!(selected.ends_with("lyria-4"));
        let error = crate::supplier::test_channel_upstream_model_manual(
            channel.clone(),
            selected,
            CHECK_PROMPT.into(),
        )
        .await
        .unwrap_err();
        assert!(error.contains("chat test was not sent"));
        assert!(seen.lock().unwrap().is_empty());
        store().lock().unwrap().channels.remove(&channel.id);
        server.abort();
    }

    #[tokio::test]
    async fn parallel_group_checks_retry_once_project_atomically_and_recover() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use warp::Filter;
        let calls = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mode = Arc::new(AtomicUsize::new(0));
        let (captured_calls, captured_active, captured_peak, captured_mode) =
            (calls.clone(), active.clone(), peak.clone(), mode.clone());
        let first_pair = Arc::new(tokio::sync::Barrier::new(2));
        let routes = warp::post().and(warp::body::json()).and_then(move |body: serde_json::Value| {
            let (calls, active, peak, mode) = (captured_calls.clone(), captured_active.clone(), captured_peak.clone(), captured_mode.clone());
            let first_pair = first_pair.clone();
            async move {
                let index = calls.fetch_add(1, Ordering::SeqCst);
                let in_flight = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(in_flight, Ordering::SeqCst);
                if index < 2 {
                    tokio::time::timeout(Duration::from_secs(10), first_pair.wait())
                        .await.expect("two groups can probe concurrently");
                }
                active.fetch_sub(1, Ordering::SeqCst);
                let model = body["model"].as_str().unwrap_or("");
                let other = group(model) == "other";
                let mode = mode.load(Ordering::SeqCst);
                let (status, value) = if (mode == 0 && !other) || (mode == 5 && other)
                    || (mode == 6 && model == "qwen-27b") {
                    (403, serde_json::json!({"error":{"code":403,"message":"The request is prohibited due to a violation of provider Terms Of Service."}}))
                } else if (mode == 2 || mode == 6) && other {
                    (503, serde_json::json!({"error":{"type":"overloaded_error"}}))
                } else if mode == 3 && other {
                    (429, serde_json::json!({"error":{"code":"usage_not_included","message":"Usage credits are required for this model."}}))
                } else if mode == 4 && group(model) == "anthropic_closed" {
                    (400, serde_json::json!({"error":{"message":"additionalModelRequestFields is not supported for this model"}}))
                } else {
                    (200, serde_json::json!({"choices":[{"finish_reason":"stop","message":{"content":"OK"}}],"usage":{"prompt_tokens":8,"completion_tokens":1}}))
                };
                Ok::<_, std::convert::Infallible>(warp::reply::with_status(warp::reply::json(&value), warp::http::StatusCode::from_u16(status).unwrap()))
            }
        });
        let (addr, server) = crate::bind_ephemeral!(routes, ([127, 0, 0, 1], 0));
        let server = tokio::spawn(server);
        let mut channel = crate::channel_from_supplier(
            "availability-mock".into(),
            &crate::default_supplier_config(),
        );
        channel.set_source_driver(crate::source_driver::SourceDriverId::CustomEndpoint);
        channel.surface_bindings = crate::source_driver_surface_bindings(
            channel.source_driver(),
            &format!("http://{addr}"),
        );
        channel.models = [
            "claude-haiku-future",
            "claude-opus-future",
            "gemini-flash-lite",
            "gpt-luna",
            "qwen-27b",
        ]
        .map(str::to_string)
        .to_vec();
        channel.public_model = "claude-opus-future".into();
        channel.upstream_model = channel.public_model.clone();
        channel.v2.max_concurrency = 2;
        channel
            .capability_profiles
            .push(crate::model::ChannelCapabilityProfile {
                catalog_metadata: true,
                model_pattern: "gpt-luna".into(),
                probe_cost_nanos: Some(1),
                ..Default::default()
            });
        let source = channel.models.clone();
        let report = check(&channel).await;
        assert_eq!(report.attempts, 7, "{report:?}");
        assert_eq!(report.test.as_ref().unwrap().model, "qwen-27b");
        assert_eq!(calls.load(Ordering::SeqCst), 7);
        assert_eq!(peak.load(Ordering::SeqCst), 2);
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert_eq!(
            report
                .groups
                .iter()
                .filter(|g| g.status == "suspended")
                .count(),
            3
        );
        assert_eq!(effective_models(&channel, source.clone()), ["qwen-27b"]);
        let supplier = crate::supplier_from_channel(&channel);
        assert_eq!(supplier.models, ["qwen-27b"]);
        assert_eq!(supplier.public_model, "qwen-27b");
        assert_eq!(channel.models, source);
        assert!(
            !recheck_due(&channel, crate::now_unix() + 1801),
            "idle channels do not trigger paid checks"
        );
        crate::upstream_transport::with_probe_budget(0, async {
            note_activity(&channel);
        })
        .await;
        assert!(
            !recheck_due(&channel, crate::now_unix() + 1801),
            "checks are not business demand"
        );
        note_activity(&channel);
        assert!(
            recheck_due(&channel, crate::now_unix() + 1801),
            "active remote supply can recover sibling groups"
        );
        assert!(!allows(&channel, "claude-opus-future"));
        assert!(recheck_due(&channel, crate::now_unix() + 1801));
        {
            let mut state = store().lock().unwrap();
            for group in state
                .channels
                .get_mut(&channel.id)
                .unwrap()
                .groups
                .values_mut()
            {
                if group.status == "suspended" {
                    group.next_probe_at = 0;
                }
            }
        }
        let confirmed = automatic_recheck(check(&channel)).await;
        assert_eq!(confirmed.attempts, 6);
        assert!(
            confirmed
                .groups
                .iter()
                .all(|group| group.automatic_confirmed)
        );
        note_activity(&channel);
        assert!(
            !recheck_due(&channel, crate::now_unix() + 7201),
            "unchanged eligibility restrictions do not trigger repeated paid challenges"
        );
        mode.store(1, Ordering::SeqCst);
        let report = check(&channel).await;
        assert_eq!(report.attempts, 4);
        assert_eq!(report.test.as_ref().unwrap().model, "claude-opus-future");
        assert!(
            report
                .groups
                .windows(2)
                .all(|pair| pair[0].group < pair[1].group)
        );
        assert_eq!(effective_models(&channel, source.clone()), source);
        mode.store(6, Ordering::SeqCst);
        channel.models.push("qwen-large".into());
        let report = check(&channel).await;
        let other = report.groups.iter().find(|g| g.group == "other").unwrap();
        assert_eq!(other.status, "inconclusive");
        assert_eq!(other.attempts, 2);
        assert!(allows(&channel, "gpt-luna"));
        mode.store(5, Ordering::SeqCst);
        let report = check(&channel).await;
        let other = report.groups.iter().find(|g| g.group == "other").unwrap();
        assert_eq!(other.status, "suspended");
        assert!(other.model_rejections_only);
        assert!(!allows(&channel, "qwen-27b"));
        assert!(allows(&channel, "gpt-luna"));
        channel.models.pop();
        mode.store(2, Ordering::SeqCst);
        let report = check(&channel).await;
        assert_eq!(report.attempts, 5);
        assert!(effective_models(&channel, source.clone()).is_empty());
        let supplier = crate::supplier_from_channel(&channel);
        assert!(supplier.public_model.is_empty() && supplier.upstream_model.is_empty());
        mode.store(3, Ordering::SeqCst);
        let report = check(&channel).await;
        assert_eq!(
            report
                .groups
                .iter()
                .find(|g| g.group == "other")
                .unwrap()
                .status,
            "inconclusive"
        );
        assert!(
            effective_models(&channel, source.clone()).is_empty(),
            "a narrow quota result cannot erase an older outage"
        );
        mode.store(1, Ordering::SeqCst);
        check(&channel).await;
        assert_eq!(effective_models(&channel, source.clone()), source);
        mode.store(4, Ordering::SeqCst);
        channel.id = "availability-mock-inconclusive-admission".into();
        let report = check(&channel).await;
        assert_eq!(report.attempts, 4);
        assert!(report.groups.iter().any(|g| g.group == "anthropic_closed"
            && g.status == "inconclusive"
            && g.attempts == 1));
        let supplier = crate::supplier_from_channel(&channel);
        assert_eq!(
            supplier.models,
            ["gemini-flash-lite", "gpt-luna", "qwen-27b"]
        );
        assert!(!allows(&channel, "claude-opus-future"));
        server.abort();
    }

    #[tokio::test]
    async fn cancellation_releases_single_flight_without_writing_failure() {
        let mut channel = crate::channel_from_supplier(
            "availability-cancel".into(),
            &crate::default_supplier_config(),
        );
        channel.models = vec!["gpt-luna".into()];
        {
            store().lock().unwrap().checking.insert(channel.id.clone());
        }
        let guard = CheckGuard(channel.id.clone());
        let report = check(&channel).await;
        assert_eq!(report.groups[0].status, "deferred");
        assert_eq!(report.attempts, 0);
        drop(guard);
        assert!(!store().lock().unwrap().checking.contains(&channel.id));
        assert!(allows(&channel, "gpt-luna"));
    }
}
