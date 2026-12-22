pub(crate) const PLATFORM_MARKET_PRIORITY_ID: &str = "__const_platform_market__";
pub(crate) const MARKET_OWN_UNITS_HEADER: &str = "x-const-api-market-own-units";
pub(crate) const MARKET_TRIED_UNITS_HEADER: &str = "x-const-api-market-tried-units";

// The server knows which units are online and who owns them. Only the
// requesting desktop knows where the market sits relative to its channels.
fn market_own_units(cfg: &ClientConfig) -> impl Iterator<Item = (&str, String)> {
    cfg.channels
        .iter()
        .filter(|channel| {
            cfg.platform_supply_enabled
                && crate::source_driver::channel_shares_to_market(channel)
                && !local_channel_beats_platform(cfg, channel)
        })
        .map(|channel| {
            (
                channel.id.as_str(),
                supplier_unit_id(&cfg.client_id, &channel.id),
            )
        })
}

#[derive(Clone)]
struct MarketTriedChannels(Vec<String>);

impl MarketTriedChannels {
    fn read(cfg: &ClientConfig, value: &reqwest::header::HeaderValue) -> Option<Self> {
        let tried = value
            .to_str()
            .ok()?
            .split(',')
            .map(str::trim)
            .collect::<HashSet<_>>();
        let channels = market_own_units(cfg)
            .filter(|(_, unit)| tried.contains(unit.as_str()))
            .map(|(id, _)| id.to_owned())
            .collect::<Vec<_>>();
        (!channels.is_empty()).then_some(Self(channels))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LocalPriorityBand {
    All,
    BeforePlatform,
    AfterPlatform,
}

/// Platform rank in unified priority space (`u64` avoids boundary ties at `u32::MAX`).
/// Explicit `platform_priority >= 1` places the Model Marketplace at that tier;
/// legacy `None` falls back to `prefer_local_supply` (`true` => after all local
/// channels, `false` => before all local channels).
pub(crate) fn effective_platform_priority_rank(cfg: &ClientConfig) -> u64 {
    if let Some(priority) = cfg.platform_priority.filter(|&value| value >= 1) {
        u64::from(priority)
    } else if cfg.prefer_local_supply {
        u64::from(u32::MAX) + 1
    } else {
        0
    }
}

pub(crate) fn local_channel_in_priority_band(
    cfg: &ClientConfig,
    channel: &ChannelConfig,
    band: LocalPriorityBand,
) -> bool {
    match band {
        LocalPriorityBand::All => true,
        LocalPriorityBand::BeforePlatform => {
            u64::from(local_channel_priority(cfg, channel)) < effective_platform_priority_rank(cfg)
        }
        LocalPriorityBand::AfterPlatform => {
            u64::from(local_channel_priority(cfg, channel)) >= effective_platform_priority_rank(cfg)
        }
    }
}

pub(crate) fn local_channel_beats_platform(cfg: &ClientConfig, channel: &ChannelConfig) -> bool {
    local_channel_in_priority_band(cfg, channel, LocalPriorityBand::BeforePlatform)
}

pub(crate) fn config_has_enabled_local_in_band(
    cfg: &ClientConfig,
    band: LocalPriorityBand,
) -> bool {
    local_channels(cfg).any(|channel| local_channel_in_priority_band(cfg, channel, band))
}

// All local selectors share tier and load semantics, after their own model,
// capability, protocol and ownership filters. No marketplace weights change.
fn local_channel_priority(cfg: &ClientConfig, channel: &ChannelConfig) -> u32 {
    if let Some(priority) = channel.v2.local_priority {
        return priority;
    }
    // Raw legacy configurations can also reach selectors in tests / previews.
    let mut last = cfg
        .channels
        .iter()
        .filter_map(|item| item.v2.local_priority)
        .chain(
            cfg.platform_priority
                .into_iter()
                .filter(|&value| value >= 1),
        )
        .max()
        .unwrap_or(0);
    for item in &cfg.channels {
        if item.v2.local_priority.is_none() {
            last = last.saturating_add(1);
        }
        if item.id == channel.id {
            return last;
        }
    }
    unreachable!("local routing candidate must belong to the current config")
}

fn local_priority_candidates<'a>(
    cfg: &ClientConfig,
    candidates: impl Iterator<Item = (&'a ChannelConfig, u8, u8)>,
) -> Vec<&'a ChannelConfig> {
    let mut best = None;
    let mut tied = Vec::new();
    for (channel, evidence_rank, protocol_rank) in candidates {
        let load = crate::channel_concurrency::current(&channel.id);
        let limit = channel.max_concurrency();
        let rank = (
            evidence_rank,
            protocol_rank,
            // A full channel cannot admit the request: every tier with headroom goes first.
            limit > 0 && load >= limit,
            local_channel_priority(cfg, channel),
            load,
        );
        if best.is_none_or(|previous| rank < previous) {
            best = Some(rank);
            tied.clear();
        }
        if best == Some(rank) {
            tied.push(channel);
        }
    }
    tied
}

fn select_local_priority_channel<'a>(
    cfg: &ClientConfig,
    candidates: impl Iterator<Item = (&'a ChannelConfig, u8, u8)>,
) -> Option<&'a ChannelConfig> {
    let tied = local_priority_candidates(cfg, candidates);
    if tied.is_empty() {
        return None;
    }
    // Random ties avoid an idle first account monopolizing sequential sessions,
    // without per-model cursors or another unbounded process-global state map.
    Some(tied[rand::random_range(0..tied.len())])
}
