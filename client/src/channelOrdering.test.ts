import { describe, expect, test } from "vitest";
import {
  channelsVisibleInModelMarket,
  configuredModelMarketChannelCount,
  isLegacyLocalSupplierPlaceholder,
  applyLocalPriorities,
  channelsByLocalPriority,
  isValidLocalPriority,
  withLocalPriorities,
  prioritiesForChannelDrop,
  buildModelMarketPriorityItems,
  finalizePrioritySavePatch,
  PLATFORM_MARKET_PRIORITY_ID,
  MAX_LOCAL_PRIORITY,
} from "./channelOrdering";

describe("channelsVisibleInModelMarket", () => {
  const placeholder = {
    id: "channel-1",
    name: "Local Supplier",
    source_driver: "custom_endpoint",
    created_at_unix_ms: 0,
    enabled: false,
    share_enabled: false,
  };
  const userChannel = {
    id: "channel-user",
    name: "My endpoint",
    source_driver: "custom_endpoint",
    created_at_unix_ms: 100,
    enabled: false,
    share_enabled: false,
  };

  test("hides only the untouched legacy placeholder in production", () => {
    expect(isLegacyLocalSupplierPlaceholder(placeholder)).toBe(true);
    expect(channelsVisibleInModelMarket([placeholder, userChannel], false)).toEqual([
      userChannel,
    ]);
  });

  test("keeps the placeholder in development and never hides real channels", () => {
    expect(channelsVisibleInModelMarket([placeholder, userChannel], true)).toEqual([
      placeholder,
      userChannel,
    ]);
    expect(isLegacyLocalSupplierPlaceholder({ ...placeholder, enabled: true })).toBe(false);
    expect(isLegacyLocalSupplierPlaceholder({ ...placeholder, id: "channel-user" })).toBe(false);
  });

  test("does not count the development placeholder as a configured channel", () => {
    expect(configuredModelMarketChannelCount([placeholder])).toBe(0);
    expect(configuredModelMarketChannelCount([placeholder, userChannel])).toBe(1);
  });
});

describe("dragging local priority groups", () => {
  const channels = [
    { id: "a", local_priority: 1 }, { id: "b", local_priority: 1 },
    { id: "c", local_priority: 2 }, { id: "d", local_priority: 8 },
  ];
  test("joining keeps existing groups and same-group drops are unchanged", () => {
    expect(prioritiesForChannelDrop(channels, "d", { kind: "join", channelId: "b" })).toEqual({ d: 1 });
    expect(prioritiesForChannelDrop(channels, "b", { kind: "join", channelId: "a" })).toEqual({});
  });
  test("inserts a new tier while preserving every existing group", () => {
    const edits = prioritiesForChannelDrop(channels, "d", { kind: "insert", beforeChannelId: "a" });
    expect(edits).toEqual({ d: 1, a: 2, b: 2, c: 3 });
    expect(applyLocalPriorities(channels, edits).map((channel) => [channel.id, channel.local_priority]))
      .toEqual([["d", 1], ["a", 2], ["b", 2], ["c", 3]]);
  });
  test("splits one member into a separate tier and keeps numbers consecutive", () => {
    expect(prioritiesForChannelDrop(channels, "b", { kind: "insert", beforeChannelId: "d" })).toEqual({ b: 3, d: 4 });
    expect(prioritiesForChannelDrop(channels, "b", { kind: "insert", beforeChannelId: null })).toEqual({ d: 3, b: 4 });
  });
  test("moving down closes the old tier instead of creating a fifth number", () => {
    const four = ["a", "b", "c", "d"].map((id, index) => ({ id, local_priority: index + 1 }));
    const moved = prioritiesForChannelDrop(four, "a", { kind: "insert", beforeChannelId: null });
    expect(applyLocalPriorities(four, moved).map(channel => [channel.id, channel.local_priority]))
      .toEqual([["b", 1], ["c", 2], ["d", 3], ["a", 4]]);
    const joined = prioritiesForChannelDrop(four, "a", { kind: "join", channelId: "c" });
    expect(applyLocalPriorities(four, joined).map(channel => [channel.id, channel.local_priority]))
      .toEqual([["b", 1], ["a", 2], ["c", 2], ["d", 3]]);
  });
  test("does not renumber unchanged moves or persist missing drag targets", () => {
    expect(prioritiesForChannelDrop(channels, "c", { kind: "insert", beforeChannelId: "d" })).toEqual({});
    expect(prioritiesForChannelDrop(channels, "d", { kind: "insert", beforeChannelId: null })).toEqual({});
    expect(prioritiesForChannelDrop(channels, "deleted", { kind: "join", channelId: "a" })).toEqual({});
    expect(prioritiesForChannelDrop(channels, "d", { kind: "insert", beforeChannelId: "deleted" })).toEqual({});
  });
  test("moves the whole peer tier and normalizes large valid priorities", () => {
    const all = [...channels, { id: "peer", local_priority: 2 }];
    expect(prioritiesForChannelDrop(all, "d", { kind: "insert", beforeChannelId: "c" }))
      .toEqual({ d: 2, c: 3, peer: 3 });
    const extreme = [{ id: "a", local_priority: 1 }, { id: "b", local_priority: MAX_LOCAL_PRIORITY }, { id: "c", local_priority: MAX_LOCAL_PRIORITY }];
    const edits = prioritiesForChannelDrop(extreme, "a", { kind: "insert", beforeChannelId: null });
    expect(edits).toEqual({ b: 1, c: 1, a: 2 });
    expect(Object.values(edits).every(isValidLocalPriority)).toBe(true);
  });
});

describe("local priority tiers", () => {
  test("preserves legacy order and appends new channels after existing tiers", () => {
    const original = [{ id: "first" }, { id: "second" }];
    expect(withLocalPriorities(original).map((c) => c.local_priority)).toEqual([1, 2]);
    expect(original).toEqual([{ id: "first" }, { id: "second" }]);
    expect(withLocalPriorities([
      { id: "first", local_priority: 7 }, { id: "second", local_priority: 7 }, { id: "new" },
    ]).map((c) => c.local_priority)).toEqual([7, 7, 8]);
  });

  test("jumps directly to the first tier and groups accounts without changing their content", () => {
    const current = [
      { id: "hidden", local_priority: 3, name: "Hidden" },
      { id: "first", local_priority: 2, name: "Freshly refreshed name" },
      { id: "last", local_priority: 80, name: "Last" },
      { id: "new", name: "Discovered while dialog was open" },
    ];
    const result = applyLocalPriorities(current, { first: 1, last: 1, deleted: 1 });
    expect(result.map((c) => [c.id, c.local_priority])).toEqual([["first", 1], ["last", 1], ["hidden", 3], ["new", 81]]);
    expect(result[0].name).toBe("Freshly refreshed name");
    expect(current[1].local_priority).toBe(2);
    expect(channelsByLocalPriority(result).map((c) => c.id)).toEqual(result.map((c) => c.id));
  });

  test("rejects malformed input and keeps the wire integer boundary", () => {
    for (const value of [0, -1, 1.5, NaN, Infinity, 0x1_0000_0000]) {
      expect(isValidLocalPriority(value)).toBe(false);
      expect(() => applyLocalPriorities([{ id: "a" }], { a: value })).toThrow();
    }
    expect(withLocalPriorities([{ id: "a", local_priority: 0xffff_ffff }, { id: "b" }])
      .map((c) => c.local_priority)).toEqual([0xffff_ffff, 0xffff_ffff]);
  });
});

describe("unified Model Marketplace priority row", () => {
  const local = [
    { id: "sub", local_priority: 1, enabled: true },
    { id: "openrouter", local_priority: 2, enabled: true },
  ];

  test("omits platform row when signed out or in Local edition", () => {
    const model = buildModelMarketPriorityItems({
      visibleLocal: local.map((channel) => ({ ...channel, local_priority: channel.local_priority + 1 })),
      includePlatformMarket: false,
      platformEnabled: true,
      persistedPlatformPriority: undefined,
      preferLocalSupply: true,
    });
    expect(model.platformPriority).toBeUndefined();
    expect(model.displayItems.map((item) => [item.id, item.local_priority])).toEqual([
      ["sub", 1],
      ["openrouter", 2],
    ]);
  });

  test("swapping local channels while signed out keeps the hidden marketplace in its slot", () => {
    const channels = [
      { id: "a", local_priority: 2, enabled: true },
      { id: "b", local_priority: 4, enabled: true },
      { id: "c", local_priority: 5, enabled: true },
    ];
    const options = { persistedPlatformPriority: 3, platformEnabled: true, preferLocalSupply: true };
    const { displayItems } = buildModelMarketPriorityItems({
      ...options, visibleLocal: channels, includePlatformMarket: false,
    });
    const move = prioritiesForChannelDrop(displayItems, "c", { kind: "insert", beforeChannelId: "b" });
    const patch = finalizePrioritySavePatch(displayItems, channels, 3, move, false);
    const reopened = buildModelMarketPriorityItems({
      ...options, visibleLocal: applyLocalPriorities(channels, patch), includePlatformMarket: true,
      persistedPlatformPriority: patch[PLATFORM_MARKET_PRIORITY_ID] ?? options.persistedPlatformPriority,
    });
    expect(reopened.displayItems.map((item) => item.id)).toEqual(["a", PLATFORM_MARKET_PRIORITY_ID, "c", "b"]);
  });

  test("a signed-out merge and immediate split preserve which tiers precede the marketplace", () => {
    const channels = [
      { id: "a", local_priority: 1, enabled: true },
      { id: "b", local_priority: 2, enabled: true },
      { id: "c", local_priority: 4, enabled: true },
    ];
    const options = {
      includePlatformMarket: false, platformEnabled: true, persistedPlatformPriority: 3, preferLocalSupply: true,
    };
    const { displayItems } = buildModelMarketPriorityItems({ ...options, visibleLocal: channels });
    const join = prioritiesForChannelDrop(displayItems, "b", { kind: "join", channelId: "a" });
    const pending = finalizePrioritySavePatch(displayItems, channels, 3, join, false);
    expect(pending).toEqual({ b: 1, [PLATFORM_MARKET_PRIORITY_ID]: 2, c: 3 });
    const merged = buildModelMarketPriorityItems({ ...options, visibleLocal: applyLocalPriorities(channels, pending) });
    const split = prioritiesForChannelDrop(merged.displayItems, "b", { kind: "insert", beforeChannelId: "c" });
    expect(finalizePrioritySavePatch(merged.displayItems, channels, 3, split, false, pending))
      .toEqual({ b: 2, [PLATFORM_MARKET_PRIORITY_ID]: 3, c: 4 });
  });

  test("compares saved and pending market ranks before compacting tied local priorities", () => {
    const options = {
      visibleLocal: [
        { id: "a", local_priority: 2, enabled: true },
        { id: "b", local_priority: 5, enabled: true },
        { id: "c", local_priority: 5, enabled: true },
      ],
      includePlatformMarket: true, platformEnabled: true, persistedPlatformPriority: 5, preferLocalSupply: true,
    };
    const saved = buildModelMarketPriorityItems(options);
    expect(saved.displayItems.map((item) => [item.id, item.local_priority])).toEqual([
      ["a", 1], [PLATFORM_MARKET_PRIORITY_ID, 2], ["b", 3], ["c", 3],
    ]);
    const pending = buildModelMarketPriorityItems({ ...options, pendingPlatformPriority: 2 });
    expect(pending.displayItems.map((item) => [item.id, item.local_priority])).toEqual([
      [PLATFORM_MARKET_PRIORITY_ID, 1], ["a", 2], ["b", 3], ["c", 3],
    ]);
  });

  test("places platform after local channels for legacy prefer_local_supply=true and before for false", () => {
    const localFirst = buildModelMarketPriorityItems({
      visibleLocal: local,
      includePlatformMarket: true,
      platformEnabled: true,
      persistedPlatformPriority: undefined,
      preferLocalSupply: true,
    });
    expect(localFirst.displayItems.map((item) => [item.id, item.local_priority])).toEqual([
      ["sub", 1],
      ["openrouter", 2],
      [PLATFORM_MARKET_PRIORITY_ID, 3],
    ]);

    const cloudFirst = buildModelMarketPriorityItems({
      visibleLocal: local,
      includePlatformMarket: true,
      platformEnabled: true,
      persistedPlatformPriority: undefined,
      preferLocalSupply: false,
    });
    expect(cloudFirst.displayItems.map((item) => [item.id, item.local_priority])).toEqual([
      [PLATFORM_MARKET_PRIORITY_ID, 1],
      ["sub", 2],
      ["openrouter", 3],
    ]);
  });

  test("forbids joining any local channel onto the solo Model Marketplace tier", () => {
    const items = [
      { id: "sub", local_priority: 1 },
      { id: PLATFORM_MARKET_PRIORITY_ID, local_priority: 2, solo: true },
      { id: "openrouter", local_priority: 3 },
    ];
    expect(prioritiesForChannelDrop(items, "sub", { kind: "join", channelId: PLATFORM_MARKET_PRIORITY_ID })).toEqual({});
    expect(prioritiesForChannelDrop(items, PLATFORM_MARKET_PRIORITY_ID, { kind: "join", channelId: "sub" })).toEqual({});
    expect(prioritiesForChannelDrop(items, PLATFORM_MARKET_PRIORITY_ID, { kind: "insert", beforeChannelId: "sub" })).toEqual({
      [PLATFORM_MARKET_PRIORITY_ID]: 1,
      sub: 2,
    });
  });

  test("finalizePrioritySavePatch persists platform_priority and resolves legacy visual shifts without collisions", () => {
    // Legacy cloud-first: persisted local [sub:1, openrouter:2], displayed [market:1, sub:2, openrouter:3].
    const cloudFirst = buildModelMarketPriorityItems({
      visibleLocal: local,
      includePlatformMarket: true,
      platformEnabled: true,
      persistedPlatformPriority: undefined,
      preferLocalSupply: false,
    });
    const dropPatch = prioritiesForChannelDrop(cloudFirst.displayItems, "sub", {
      kind: "insert",
      beforeChannelId: PLATFORM_MARKET_PRIORITY_ID,
    });
    expect(dropPatch).toEqual({ sub: 1, [PLATFORM_MARKET_PRIORITY_ID]: 2 });
    const finalized = finalizePrioritySavePatch(
      cloudFirst.displayItems,
      local,
      undefined,
      dropPatch,
      true,
    );
    // Persisted openrouter was 2 and must move to 3 so it does not collide with market=2.
    expect(finalized).toEqual({
      [PLATFORM_MARKET_PRIORITY_ID]: 2,
      openrouter: 3,
    });

    // Legacy local-first with tied tier [a:1, b:1], displayed market:2. Moving b below market leaves market at 2,
    // so finalizePrioritySavePatch must still persist platform_priority=2 explicitly.
    const tiedLocal = [
      { id: "a", local_priority: 1, enabled: true },
      { id: "b", local_priority: 1, enabled: true },
    ];
    const tiedModel = buildModelMarketPriorityItems({
      visibleLocal: tiedLocal,
      includePlatformMarket: true,
      platformEnabled: true,
      persistedPlatformPriority: undefined,
      preferLocalSupply: true,
    });
    const splitDrop = prioritiesForChannelDrop(tiedModel.displayItems, "b", {
      kind: "insert",
      beforeChannelId: null,
    });
    expect(splitDrop).toEqual({ b: 3 });
    expect(finalizePrioritySavePatch(tiedModel.displayItems, tiedLocal, undefined, splitDrop, true)).toEqual({
      b: 3,
      [PLATFORM_MARKET_PRIORITY_ID]: 2,
    });
  });

  test("displays the marketplace as priority 1 when no local channels are visible", () => {
    const fresh = buildModelMarketPriorityItems({
      visibleLocal: [],
      includePlatformMarket: true,
      platformEnabled: true,
      persistedPlatformPriority: 2,
      preferLocalSupply: true,
    });
    expect(fresh.platformPriority).toBe(1);
    expect(fresh.displayItems.map((item) => [item.id, item.local_priority])).toEqual([
      [PLATFORM_MARKET_PRIORITY_ID, 1],
    ]);
  });

  test("numbers visible tiers from one before and after moving the marketplace past a tied tier", () => {
    const placeholder = {
      id: "channel-1", name: "Local Supplier", source_driver: "custom_endpoint",
      created_at_unix_ms: 0, local_priority: 1, enabled: false,
    };
    const channels = [
      placeholder,
      { id: "agy", local_priority: 2, enabled: true },
      { id: "peer", local_priority: 2, enabled: true },
      { id: "backup", local_priority: 9, enabled: false },
    ];
    const model = buildModelMarketPriorityItems({
      visibleLocal: channelsVisibleInModelMarket(channels, false),
      includePlatformMarket: true,
      platformEnabled: true,
      persistedPlatformPriority: 3,
      preferLocalSupply: true,
    });
    expect(model.displayItems.map((item) => [item.id, item.local_priority])).toEqual([
      ["agy", 1], ["peer", 1], [PLATFORM_MARKET_PRIORITY_ID, 2], ["backup", 3],
    ]);
    expect(model.platformPriority).toBe(2);
    const move = prioritiesForChannelDrop(model.displayItems, PLATFORM_MARKET_PRIORITY_ID, {
      kind: "insert", beforeChannelId: "agy",
    });
    const patch = finalizePrioritySavePatch(model.displayItems, channels, 3, move, true);
    expect(patch).not.toHaveProperty(placeholder.id);
    const saved = applyLocalPriorities(channels, patch);
    const reopened = buildModelMarketPriorityItems({
      visibleLocal: channelsVisibleInModelMarket(saved, false),
      includePlatformMarket: true,
      platformEnabled: true,
      persistedPlatformPriority: patch[PLATFORM_MARKET_PRIORITY_ID],
      preferLocalSupply: true,
    });
    expect(reopened.displayItems.map((item) => [item.id, item.local_priority])).toEqual([
      [PLATFORM_MARKET_PRIORITY_ID, 1], ["agy", 2], ["peer", 2], ["backup", 3],
    ]);
    expect(reopened.platformPriority).toBe(1);
  });

  test("finalizePrioritySavePatch overwrites in-flight pending priorities to prevent collisions and dropped reverts", () => {
    const persisted = [
      { id: "a", local_priority: 1, enabled: true },
      { id: "b", local_priority: 2, enabled: true },
    ];
    // Drag 1 in flight: [b:1, market:2, a:3] while persisted is still [a:1, b:2, market:3].
    const pending = { b: 1, [PLATFORM_MARKET_PRIORITY_ID]: 2, a: 3 };
    const displayedAfterDrag1 = [
      { id: "b", local_priority: 1 },
      { id: PLATFORM_MARKET_PRIORITY_ID, local_priority: 2 },
      { id: "a", local_priority: 3 },
    ];
    // Drag 2 moves b below market: desired is [market:1, b:2, a:3].
    const drag2Patch = { [PLATFORM_MARKET_PRIORITY_ID]: 1, b: 2 };
    const finalizedDrag2 = finalizePrioritySavePatch(
      displayedAfterDrag1,
      persisted,
      3,
      drag2Patch,
      true,
      pending,
    );
    expect(finalizedDrag2).toEqual({
      a: 3,
      b: 2,
      [PLATFORM_MARKET_PRIORITY_ID]: 1,
    });
    expect({ ...pending, ...finalizedDrag2 }).toEqual({
      a: 3,
      b: 2,
      [PLATFORM_MARKET_PRIORITY_ID]: 1,
    });

    // Reverting back to [a:1, b:2, market:3] must not be dropped while pending is in flight.
    const revertPatch = { a: 1, b: 2, [PLATFORM_MARKET_PRIORITY_ID]: 3 };
    expect(finalizePrioritySavePatch(displayedAfterDrag1, persisted, 3, revertPatch, true, pending)).toEqual({
      a: 1,
      b: 2,
      [PLATFORM_MARKET_PRIORITY_ID]: 3,
    });
  });
});
