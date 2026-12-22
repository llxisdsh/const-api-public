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

/** Plan a row move using every channel, including channels hidden by the view. */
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

/** Merge the built-in CONST Model Marketplace row into the channel priority order without collisions. */
export function buildModelMarketPriorityItems<T extends { id: string; local_priority: number; enabled: boolean }>({
  allLocal,
  visibleLocal,
  includePlatformMarket,
  platformEnabled,
  persistedPlatformPriority,
  preferLocalSupply,
  pendingPlatformPriority,
}: {
  allLocal: readonly T[];
  visibleLocal: readonly T[];
  includePlatformMarket: boolean;
  platformEnabled: boolean;
  persistedPlatformPriority: number | undefined;
  preferLocalSupply: boolean;
  pendingPlatformPriority?: number;
}): {
  allItems: ModelMarketPriorityRow<T>[];
  displayItems: ModelMarketPriorityRow<T>[];
  platformPriority: number | undefined;
} {
  if (!includePlatformMarket) {
    return {
      allItems: [...allLocal],
      displayItems: [...visibleLocal],
      platformPriority: undefined,
    };
  }
  const rawRank = pendingPlatformPriority !== undefined && isValidLocalPriority(pendingPlatformPriority)
    ? pendingPlatformPriority
    : persistedPlatformPriority !== undefined && isValidLocalPriority(persistedPlatformPriority)
      ? persistedPlatformPriority
      : preferLocalSupply
        ? Number.POSITIVE_INFINITY
        : 0;

  let marketPriority: number;
  let priorityOverrides: Map<string, number> | null = null;
  const rankSource = visibleLocal.length > 0 ? allLocal : visibleLocal;
  if (rawRank === Number.POSITIVE_INFINITY) {
    const maxLocal = rankSource.reduce((max, item) => Math.max(max, item.local_priority), 0);
    const candidate = Math.min(maxLocal + 1, MAX_LOCAL_PRIORITY);
    if (!rankSource.some((item) => item.local_priority === candidate)) {
      marketPriority = candidate;
    } else {
      priorityOverrides = new Map();
      marketPriority = 1;
    }
  } else if (rawRank >= 1 && !rankSource.some((item) => item.local_priority === rawRank)) {
    marketPriority = rawRank;
  } else {
    priorityOverrides = new Map();
    marketPriority = 1;
  }

  if (priorityOverrides) {
    const groups: string[][] = [];
    const pushLocalGroups = (items: readonly T[]) => {
      let lastPriority: number | null = null;
      for (const item of items) {
        if (lastPriority === item.local_priority && groups.length > 0) {
          groups[groups.length - 1].push(item.id);
        } else {
          groups.push([item.id]);
          lastPriority = item.local_priority;
        }
      }
    };
    const before = allLocal.filter((item) => item.local_priority < rawRank);
    const after = allLocal.filter((item) => item.local_priority >= rawRank);
    pushLocalGroups(before);
    groups.push([PLATFORM_MARKET_PRIORITY_ID]);
    pushLocalGroups(after);
    groups.forEach((ids, index) => {
      const tier = Math.min(index + 1, MAX_LOCAL_PRIORITY);
      for (const id of ids) {
        if (id === PLATFORM_MARKET_PRIORITY_ID) marketPriority = tier;
        else priorityOverrides!.set(id, tier);
      }
    });
  }

  const platformRow: PlatformMarketPriorityItem = {
    id: PLATFORM_MARKET_PRIORITY_ID,
    local_priority: marketPriority,
    enabled: platformEnabled,
    isPlatformMarket: true,
    solo: true,
  };
  const projectLocal = (items: readonly T[]): ModelMarketPriorityRow<T>[] => items.map((item) => {
    const nextPriority = priorityOverrides?.get(item.id);
    return nextPriority !== undefined ? { ...item, local_priority: nextPriority } : item;
  });
  const allItems = [...projectLocal(allLocal), platformRow].sort((a, b) => a.local_priority - b.local_priority);
  const displayItems = [...projectLocal(visibleLocal), platformRow].sort((a, b) => a.local_priority - b.local_priority);
  return { allItems, displayItems, platformPriority: marketPriority };
}

/** Reconcile a drop patch against persisted and in-flight priorities so concurrent drags stay collision-free. */
export function finalizePrioritySavePatch(
  displayedAllItems: readonly { id: string; local_priority: number }[],
  persistedLocalChannels: readonly { id: string; local_priority?: number }[],
  persistedPlatformPriority: number | undefined,
  dropPatch: Readonly<Record<string, number>>,
  includePlatformMarket: boolean,
  pendingPriorities?: Readonly<Record<string, number>> | null,
): Record<string, number> {
  if (Object.keys(dropPatch).length === 0) return {};
  const desired = new Map<string, number>();
  for (const item of displayedAllItems) {
    desired.set(item.id, dropPatch[item.id] ?? item.local_priority);
  }
  const result: Record<string, number> = {};
  for (const channel of persistedLocalChannels) {
    const next = desired.get(channel.id);
    const overridesPending = pendingPriorities != null
      && Object.prototype.hasOwnProperty.call(pendingPriorities, channel.id)
      && next !== pendingPriorities[channel.id];
    if (next !== undefined && (next !== channel.local_priority || overridesPending)) {
      result[channel.id] = next;
    }
  }
  if (includePlatformMarket) {
    const nextPlatform = desired.get(PLATFORM_MARKET_PRIORITY_ID);
    const overridesPendingPlatform = pendingPriorities != null
      && Object.prototype.hasOwnProperty.call(pendingPriorities, PLATFORM_MARKET_PRIORITY_ID)
      && nextPlatform !== pendingPriorities[PLATFORM_MARKET_PRIORITY_ID];
    if (
      nextPlatform !== undefined
      && (
        persistedPlatformPriority === undefined
        || nextPlatform !== persistedPlatformPriority
        || overridesPendingPlatform
      )
    ) {
      result[PLATFORM_MARKET_PRIORITY_ID] = nextPlatform;
    }
  }
  return result;
}
