type ChannelWithCreationTime = {
  created_at_unix_ms?: number;
};

type ModelMarketChannel = ChannelWithCreationTime & {
  id?: string;
  name?: string;
  source_driver?: string;
  enabled?: boolean;
  share_enabled?: boolean;
};

export function isLegacyLocalSupplierPlaceholder(channel: ModelMarketChannel): boolean {
  return channel.id === "channel-1"
    && channel.name?.trim().toLowerCase() === "local supplier"
    && channel.source_driver === "custom_endpoint"
    && channel.created_at_unix_ms === 0
    && channel.enabled !== true;
}

export function channelsVisibleInModelMarket<T extends ModelMarketChannel>(
  channels: readonly T[],
  development: boolean,
): T[] {
  return development
    ? [...channels]
    : channels.filter((channel) => !isLegacyLocalSupplierPlaceholder(channel));
}

export function configuredModelMarketChannelCount<T extends ModelMarketChannel>(
  channels: readonly T[],
): number {
  return channels.filter((channel) => !isLegacyLocalSupplierPlaceholder(channel)).length;
}

export const MAX_LOCAL_PRIORITY = 0xffff_ffff;
export const PLATFORM_MARKET_PRIORITY_ID = "__const_platform_market__";

export type PlatformMarketPriorityItem = {
  id: typeof PLATFORM_MARKET_PRIORITY_ID;
  local_priority: number;
  enabled: boolean;
  isPlatformMarket: true;
  solo: true;
};

export type ModelMarketPriorityRow<T extends { id: string; local_priority: number; enabled: boolean }> =
  | (T & { isPlatformMarket?: false; solo?: false })
  | PlatformMarketPriorityItem;

export function isValidLocalPriority(value: number): boolean {
  return Number.isInteger(value) && value >= 1 && value <= MAX_LOCAL_PRIORITY;
}

/** Preserve legacy order; newly discovered channels join after the existing tiers. */
export function withLocalPriorities<T extends { id: string; local_priority?: number }>(channels: readonly T[]): (T & { local_priority: number })[] {
  let last = channels.reduce((max, channel) => Math.max(max, channel.local_priority ?? 0), 0);
  return channels.map((channel) => {
    if (channel.local_priority !== undefined) return { ...channel, local_priority: channel.local_priority };
    last = Math.min(last + 1, MAX_LOCAL_PRIORITY);
    return { ...channel, local_priority: last };
  });
}

export function channelsByLocalPriority<T extends { id: string; local_priority?: number }>(channels: readonly T[]) {
  return withLocalPriorities(channels).sort((a, b) => a.local_priority - b.local_priority);
}

/** Patch the latest channels, not a stale UI snapshot of credentials or observations. */
export function applyLocalPriorities<T extends { id: string; local_priority?: number }>(
  channels: readonly T[], priorities: Readonly<Record<string, number>>,
) {
  if (Object.values(priorities).some((value) => !isValidLocalPriority(value))) {
    throw new Error("Local priority must be a positive 32-bit integer");
  }
  return withLocalPriorities(channels)
    .map((channel) => ({ ...channel, local_priority: priorities[channel.id] ?? channel.local_priority }))
    // Also retain a sensible fallback order for adjacent older clients.
    .sort((a, b) => a.local_priority - b.local_priority);
}

export type PriorityDropTarget =
  | { kind: "join"; channelId: string }
  | { kind: "insert"; beforeChannelId: string | null };

/** Plan a row move within the table, keeping all peers in each tier together. */
export function prioritiesForChannelDrop(
  channels: readonly { id: string; local_priority?: number; solo?: boolean }[],
  channelId: string,
  target: PriorityDropTarget,
): Record<string, number> {
  const ordered = channelsByLocalPriority(channels);
  const source = ordered.find((channel) => channel.id === channelId);
  if (!source) return {};
  if (target.kind === "join") {
    const peer = ordered.find((channel) => channel.id === target.channelId);
    if (!peer || peer.local_priority === source.local_priority || source.solo || peer.solo) return {};
  }
  const groups: { priority: number; ids: string[] }[] = [];
  for (const channel of ordered) {
    const last = groups[groups.length - 1];
    if (last?.priority === channel.local_priority) last.ids.push(channel.id);
    else groups.push({ priority: channel.local_priority, ids: [channel.id] });
  }
  const sourceIndex = groups.findIndex((group) => group.ids.includes(channelId));
  const sourceWasAlone = groups[sourceIndex].ids.length === 1;
  const remaining = groups.map((group) => ({ ...group, ids: group.ids.filter((id) => id !== channelId) }))
    .filter((group) => group.ids.length > 0);
  if (target.kind === "join") {
    remaining.find((group) => group.ids.includes(target.channelId))!.ids.push(channelId);
  } else {
    const index = target.beforeChannelId === null ? remaining.length
      : remaining.findIndex((group) => group.ids.includes(target.beforeChannelId!));
    if (index < 0 || (sourceWasAlone && index === sourceIndex)) return {};
    remaining.splice(index, 0, { priority: 0, ids: [channelId] });
  }
  // These numbers describe ordered tiers. Close the vacated tier as well as
  // opening the new one, so moving four channels never creates a fifth number.
  const previous = new Map(ordered.map((channel) => [channel.id, channel.local_priority]));
  return Object.fromEntries(remaining.flatMap((group, index) => group.ids
    .filter((id) => previous.get(id) !== index + 1)
    .map((id) => [id, index + 1])));
}

/** Merge the marketplace into the sorted, visible local tiers and number them from one. */
export function buildModelMarketPriorityItems<T extends { id: string; local_priority: number; enabled: boolean }>({
  visibleLocal,
  includePlatformMarket,
  platformEnabled,
  persistedPlatformPriority,
  preferLocalSupply,
  pendingPlatformPriority,
}: {
  visibleLocal: readonly T[];
  includePlatformMarket: boolean;
  platformEnabled: boolean;
  persistedPlatformPriority: number | undefined;
  preferLocalSupply: boolean;
  pendingPlatformPriority?: number;
}): {
  displayItems: ModelMarketPriorityRow<T>[];
  platformPriority: number | undefined;
} {
  const rawRank = pendingPlatformPriority !== undefined && isValidLocalPriority(pendingPlatformPriority)
    ? pendingPlatformPriority
    : persistedPlatformPriority !== undefined && isValidLocalPriority(persistedPlatformPriority)
      ? persistedPlatformPriority
      : preferLocalSupply
        ? Number.POSITIVE_INFINITY
        : 0;

  // Compare the saved ranks before compacting. Only visible tiers count, and
  // the marketplace precedes local channels at the same saved rank.
  const displayItems: ModelMarketPriorityRow<T>[] = [];
  let platformPriority: number | undefined;
  let tier = 0;
  let previousLocal: number | undefined;
  const insertMarket = () => {
    platformPriority = ++tier;
    displayItems.push({
      id: PLATFORM_MARKET_PRIORITY_ID,
      local_priority: platformPriority,
      enabled: platformEnabled,
      isPlatformMarket: true,
      solo: true,
    });
  };
  for (const item of visibleLocal) {
    if (includePlatformMarket && platformPriority === undefined && item.local_priority >= rawRank) insertMarket();
    if (item.local_priority !== previousLocal) tier++;
    previousLocal = item.local_priority;
    displayItems.push(item.local_priority === tier ? item : { ...item, local_priority: tier });
  }
  if (includePlatformMarket && platformPriority === undefined) insertMarket();
  return { displayItems, platformPriority };
}

/** Reconcile a drop patch against persisted and in-flight priorities so concurrent drags stay collision-free. */
export function finalizePrioritySavePatch(
  displayItems: readonly { id: string; local_priority: number }[],
  persistedLocalChannels: readonly { id: string; local_priority?: number }[],
  persistedPlatformPriority: number | undefined,
  dropPatch: Readonly<Record<string, number>>,
  includePlatformMarket: boolean,
  pendingPriorities?: Readonly<Record<string, number>> | null,
): Record<string, number> {
  if (Object.keys(dropPatch).length === 0) return {};
  const desired = new Map<string, number>();
  for (const item of displayItems) {
    desired.set(item.id, dropPatch[item.id] ?? item.local_priority);
  }
  // Signing out hides the marketplace, but must not let compacted local ranks
  // move it past unrelated channels. Count tiers after merges and splits.
  const market = pendingPriorities?.[PLATFORM_MARKET_PRIORITY_ID] ?? persistedPlatformPriority;
  if (!includePlatformMarket && market !== undefined) {
    const beforeMarket = new Set<number>();
    for (const channel of persistedLocalChannels) {
      const tier = desired.get(channel.id);
      const rank = pendingPriorities?.[channel.id] ?? channel.local_priority;
      if (tier !== undefined && rank !== undefined && rank < market) beforeMarket.add(tier);
    }
    const slot = beforeMarket.size + 1;
    for (const [id, tier] of desired) {
      if (tier >= slot) desired.set(id, tier + 1);
    }
    desired.set(PLATFORM_MARKET_PRIORITY_ID, slot);
  }
  const result: Record<string, number> = {};
  function reconcile(id: string, persisted: number | undefined) {
    const next = desired.get(id);
    const pending = pendingPriorities?.[id];
    if (next !== undefined && (next !== persisted || (pending !== undefined && next !== pending))) {
      result[id] = next;
    }
  }
  for (const channel of persistedLocalChannels) reconcile(channel.id, channel.local_priority);
  reconcile(PLATFORM_MARKET_PRIORITY_ID, persistedPlatformPriority);
  return result;
}
