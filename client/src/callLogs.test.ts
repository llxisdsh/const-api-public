import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { createElement } from "react";
import { describe, expect, test, vi } from "vitest";

import { changeAppLanguage } from "./i18n";
import {
  CallLogModal,
  type ActiveCallLog,
  callLogRefreshErrorText,
  callLogStatsForRefresh,
  callLogCursorForRefresh,
  callSyncState,
  callSyncIsIncremental,
  callRecordCacheRate,
  callRecordOutputUsage,
  callRecordID,
  callStatsTotals,
  mergeCallRecords,
  formatCacheRate,
  formatCallMoney,
  formatCallTime,
} from "./callLogs";

describe("call log cursor compatibility", () => {
  test("local row IDs preserve simultaneous calls and only replace the matching refreshed row", () => {
    const common = { ts: 1794473110, ts_ms: 1794473110000, channel_id: "channel-1", path: "/v1/messages" };
    const first = { ...common, id: "local-call-1", status: 200 };
    const second = { ...common, id: "local-call-2", status: 500 };
    const refreshed = { ...second, status: 200 };
    expect(callRecordID(first)).not.toBe(callRecordID(second));
    const records = mergeCallRecords([first, second], [refreshed]);
    expect(records).toHaveLength(2);
    expect(records.find((record) => record.id === first.id)).toBe(first);
    expect(records.find((record) => record.id === second.id)).toBe(refreshed);
  });

  test("full resync resets the legacy timestamp while incremental polls retain it", () => {
    expect(callLogCursorForRefresh(2000, 1000, false)).toBe(1000);
    expect(callLogCursorForRefresh(2000, 0, false)).toBe(0);
    expect(callLogCursorForRefresh(2000, 1000, true)).toBe(2000);
    expect(callLogCursorForRefresh(2000, 3000, true)).toBe(3000);
  });
  test("old servers retain after_ms polling without inventing history metadata", () => {
    expect(callSyncIsIncremental({ data: [] }, true)).toBe(true);
    expect(callSyncState({ cursor_ms: 123 })).toEqual({ cursor: undefined, history: undefined, hasMore: undefined });
  });

  test("retention gaps replace the recent page, normal polls merge it", () => {
    expect(callSyncIsIncremental({ incremental: true }, true)).toBe(true);
    expect(callSyncIsIncremental({ incremental: false }, true)).toBe(false);
    expect(callSyncIsIncremental({ incremental: true, resync_required: true }, true)).toBe(false);
    expect(callSyncIsIncremental({ incremental: true }, false)).toBe(false);
    expect(callSyncState({ cursor: "opaque", history: { older_records_removed: true }, has_more: false }))
      .toEqual({ cursor: "opaque", history: { older_records_removed: true }, hasMore: false });
  });
});

describe("CallLogModal model visibility", () => {
  test("keeps the complete model name available when the row is visually truncated", () => {
    const model = "provider/claude-sonnet-5.5:extended[1m]";
    render(createElement(CallLogModal, {
      log: {
        source: "platform",
        title: "Calls",
        subtitle: "Recent",
        records: [{ id: "call-1", model, status: "success", created_at: "2026-10-19T00:00:00Z" }],
        stats: [],
        cursorMs: 0,
        refreshedAt: 0,
      },
      localChannels: [],
      onClose: () => undefined,
    }));

    expect(within(screen.getByRole("option")).getByText(model)).toHaveAttribute("title", model);
    expect(screen.getByRole("heading", { name: model })).toHaveAttribute("title", model);
  });
});

test("platform call details explain a channel switch beside the executed price when recorded", async () => {
  await changeAppLanguage("en-US");
  const log: ActiveCallLog = { source: "platform", title: "Calls", subtitle: "", records: [], stats: [], cursorMs: 0, refreshedAt: 0 };
  const detail = (reason?: string) => createElement(CallLogModal, {
    log: { ...log, records: [{ id: "call", pricing_evidence: { price_ratio: 1.8, route_switch_reason: reason } }] },
    localChannels: [],
    onClose: () => undefined,
  });
  const { rerender } = render(detail("temporary_higher_price"));
  expect(screen.getByText("Used a higher-priced channel while the previous one was temporarily unavailable")).toBeInTheDocument();
  expect(screen.getByText("1.8×")).toBeInTheDocument();
  rerender(detail("market_redraw_after_bypass"));
  expect(screen.getByText(/A lower offer was available/)).toBeInTheDocument();
  for (const reason of [undefined, "sticky_route", "unknown-future-reason"]) {
    rerender(detail(reason));
    expect(screen.queryByText("Channel selection")).toBeNull();
  }
});

describe("call log channel identity and selection", () => {
  const channels = [{ id: "channel-1", source_driver: "openai_subscription", name: "My subscription" }] as const;
  function modal(source: ActiveCallLog["source"], records: ActiveCallLog["records"]) {
    return createElement(CallLogModal, {
      log: { source, records, title: "Calls", subtitle: "", stats: [], cursorMs: 0, refreshedAt: 0 },
      localChannels: channels,
      localClientId: "this-device",
      onClose: () => undefined,
    });
  }

  test("agy session reuse is visible independently of the reported cache rate", async () => {
    await changeAppLanguage("en-US");
    const record = { id: "agy", direction: "local_supplier", status: 200,
      cache_read_tokens: 0, cache_base_input_tokens: 100 };
    const { rerender } = render(modal("local_supplier", [{ ...record, agy_reused_turns: 4 }]));
    expect(screen.getByText("agy session").parentElement).toHaveTextContent("Resumed with 4 prior messages");
    expect(screen.getAllByText(formatCacheRate(0)).length).toBeGreaterThan(0);
    rerender(modal("local_supplier", [{ ...record, agy_reused_turns: 4, agy_session_mode: "live", agy_prepare_ms: 0, agy_first_text_ms: 170 }]));
    expect(screen.getByText("agy session").parentElement).toHaveTextContent("Same process with 4 prior messages");
    expect(screen.getByText("Time to submit the agy prompt").parentElement).toHaveTextContent("0ms");
    expect(screen.getByText("Time to first agy answer text").parentElement).toHaveTextContent("170ms");
    rerender(modal("local_supplier", [{ ...record, agy_reused_turns: 0 }]));
    expect(screen.getByText("agy session").parentElement).toHaveTextContent("New");
    rerender(modal("local_supplier", [record]));
    expect(screen.queryByText("agy session")).toBeNull();
    expect(screen.queryByText("Time to first agy answer text")).toBeNull();
  });

  test("channel logs use the current configured name and keep the recorded name for deleted channels", async () => {
    await changeAppLanguage("en-US");
    const user = userEvent.setup();
    render(modal("local_supplier", [
      { id: "a", channel_id: "channel-1", channel: "Old name" },
      { id: "b", channel_id: "deleted-2", channel: "Archived channel" },
    ]));
    expect(screen.getByRole("option", { selected: true })).toHaveTextContent("My subscription");
    expect(screen.getByText("Channel").parentElement).toHaveTextContent("My subscription");
    await user.click(screen.getByRole("option", { name: /Archived channel/ }));
    expect(screen.getByText("Channel").parentElement).toHaveTextContent("Archived channel");
    expect(screen.getByText("Channel ID").parentElement).toHaveTextContent("deleted-2");
  });

  test("usage logs distinguish identical channel IDs on different suppliers and tolerate older records", async () => {
    await changeAppLanguage("en-US");
    const user = userEvent.setup();
    const common = { channel_id: "channel-1" };
    render(modal("platform", [
      { ...common, id: "own", client_id: "this-device" },
      { ...common, id: "other", client_id: "another-device" },
      { ...common, id: "legacy", model: "Legacy call" },
    ]));
    expect(screen.getByRole("option", { selected: true })).toHaveTextContent("My subscription");
    expect(screen.getByText("Channel").parentElement).toHaveTextContent("My subscription");
    await user.click(screen.getByRole("option", { name: /another device/ }));
    expect(screen.getByText("Channel").parentElement).toHaveTextContent("Channel on another device");
    await user.click(screen.getByRole("option", { name: /Legacy call/ }));
    expect(screen.queryByText("Channel")).toBeNull();
    expect(screen.getByText("Channel ID").parentElement).toHaveTextContent("channel-1");
  });

  test.each(["local_supplier", "platform"] as const)("%s keeps keyboard focus and selection through a refresh", async (source) => {
    await changeAppLanguage("en-US");
    const user = userEvent.setup();
    const first = { id: "first", model: "First" };
    const second = { id: "second", model: "Second" };
    const newest = { id: "newest", model: "Newest" };
    const opener = render(createElement("button", null, "Open logs")).getByRole("button", { name: "Open logs" });
    opener.focus();
    const { rerender, unmount } = render(modal(source, []));
    const list = screen.getByRole("listbox");
    expect(list).toHaveFocus();
    expect(list).not.toHaveAttribute("aria-activedescendant");
    rerender(modal(source, [first, second]));
    const firstRow = screen.getByRole("option", { name: /First/ });
    const secondRow = screen.getByRole("option", { name: /Second/ });
    firstRow.scrollIntoView = vi.fn();
    secondRow.scrollIntoView = vi.fn();
    await user.keyboard("{ArrowUp}{ArrowDown}{ArrowDown}");
    expect(secondRow.scrollIntoView).toHaveBeenCalledTimes(1);
    expect(secondRow.scrollIntoView).toHaveBeenCalledWith({ block: "nearest" });
    expect(screen.getByRole("heading", { level: 3 })).toHaveTextContent("Second");
    rerender(modal(source, [newest, first, { ...second, upstream_model: "Refreshed upstream" }]));
    expect(list).toHaveFocus();
    expect(list).toHaveAttribute("aria-activedescendant", secondRow.id);
    expect(screen.getByRole("option", { selected: true })).toBe(secondRow);
    expect(screen.getByText("Refreshed upstream")).toBeInTheDocument();
    await user.keyboard("{ArrowUp}");
    expect(screen.getByRole("option", { selected: true })).toBe(firstRow);
    await user.click(secondRow);
    expect(list).toHaveFocus();
    screen.getByRole("button", { name: "Close" }).focus();
    await user.keyboard("{ArrowUp}");
    expect(screen.getByRole("option", { selected: true })).toBe(secondRow);
    rerender(modal(source, [newest, first]));
    expect(screen.getByRole("heading", { level: 3 })).toHaveTextContent("Newest");
    unmount();
    expect(opener).toHaveFocus();
  });
});

describe("callLogStatsForRefresh", () => {
  test("a server summary without observed cache input stays unknown, not zero percent", () => {
    const totals = callStatsTotals([{ scope: "retained_history", requests: 4, input_tokens: 1000,
      cache_read_tokens: 0, cache_base_input_tokens: 0 }], []);
    expect(totals.requests).toBe(4);
    expect(totals.cacheRate).toBeUndefined();
  });

  test("local summary excludes estimated tokens even in buckets with no measured cache base", () => {
    const estimated = { status: "success", requests: 91, input_tokens: 12_000, cache_base_input_tokens: 0 };
    const measured = { status: "success", requests: 3, input_tokens: 100, cache_base_input_tokens: 100, cache_read_tokens: 63 };
    expect(callStatsTotals([estimated], [], "local_supplier").cacheRate).toBeUndefined();
    expect(callStatsTotals([estimated, measured], [], "local_supplier").cacheRate).toBe(0.63);
  });

  test("local cache rates require a reported read and input from the same request", () => {
    const common = { direction: "local_supplier", ok: true, usage_source: "upstream" };
    const noRead = { ...common, input_tokens: 581, cache_read_tokens: null, cache_base_input_tokens: 581 };
    const noInput = { ...common, input_tokens: null, cache_read_tokens: 27, cache_base_input_tokens: null };
    const zero = { ...common, input_tokens: 20, cache_read_tokens: 0, cache_base_input_tokens: 20 };
    const hit = { ...common, input_tokens: 80, cache_read_tokens: 60, cache_base_input_tokens: 80 };
    expect(callRecordCacheRate(noRead)).toBeUndefined();
    expect(callRecordCacheRate(noInput)).toBeUndefined();
    expect(callRecordCacheRate(zero)).toBe(0);
    const expected = { cacheRate: 0.6, cacheReadTokens: 87, cacheBaseInputTokens: 100 };
    expect(callStatsTotals([], [noRead, noInput, zero, hit], "local_supplier")).toMatchObject(expected);
    expect(callStatsTotals([{ status: "success", cache_base_input_tokens: 100,
      cache_rate_read_tokens: 60, cache_read_tokens: 87 }], [], "local_supplier")).toMatchObject(expected);
  });

  test("incremental pages never replace the retained summary with recent records", () => {
    const current = [{ requests: 9000, input_tokens: 1000, cache_read_tokens: 700, cache_base_input_tokens: 1000 }];
    const selected = callLogStatsForRefresh(current, [], true);
    expect(selected).toBe(current);
    expect(callStatsTotals(selected, [{ status: "success", input_tokens: 2 }])).toMatchObject({ requests: 9000, cacheRate: 0.7 });
  });

  test("full refresh replaces old and empty summaries without stale accumulation", () => {
    const current = [{ requests: 9000 }];
    const updated = [{ requests: 9001 }];
    expect(callLogStatsForRefresh(current, updated, false)).toBe(updated);
    expect(callLogStatsForRefresh(current, [], false)).toEqual([]);
  });
});

describe("callRecordOutputUsage", () => {
  test("keeps inclusive OpenAI and Claude reasoning inside the output total", () => {
    for (const included of [{ included_in_total: true }, { metadata: { included_in_total: true } }]) {
      expect(callRecordOutputUsage({ output_tokens: 103, usage_meters: [
        { meter_kind: "reasoning_tokens", quantity: 94, ...included },
      ] })).toEqual({ outputTokens: 103, reasoningTokens: 94 });
    }
  });

  test("adds separate Gemini reasoning once for local and platform records", () => {
    for (const included of [{ included_in_total: false }, { metadata: { included_in_total: false } }]) {
      expect(callRecordOutputUsage({ output_tokens: 9, usage_meters: [
        { meter_kind: "reasoning_tokens", quantity: 94, ...included },
      ] })).toEqual({ outputTokens: 103, reasoningTokens: 94 });
    }
  });

  test("keeps missing old-client data distinct from a reported zero", () => {
    expect(callRecordOutputUsage({ output_tokens: 103 })).toEqual({ outputTokens: 103, reasoningTokens: undefined });
    expect(callRecordOutputUsage({ output_tokens: 103, usage_meters: [
      { meter_kind: "reasoning_tokens", quantity: 0, included_in_total: true },
    ] })).toEqual({ outputTokens: 103, reasoningTokens: 0 });
    expect(callRecordOutputUsage({ output_tokens: 9, usage_meters: [
      { meter_kind: "reasoning_tokens", quantity: 94, included_in_total: true },
    ] })).toEqual({ outputTokens: 9, reasoningTokens: undefined });
  });
});

function expectedLocalTime(value: string) {
  const date = new Date(value);
  const twoDigits = (part: number) => String(part).padStart(2, "0");
  return `${date.getFullYear()}-${twoDigits(date.getMonth() + 1)}-${twoDigits(date.getDate())} ${twoDigits(date.getHours())}:${twoDigits(date.getMinutes())}:${twoDigits(date.getSeconds())}`;
}

describe("formatCallTime", () => {
  test("converts an RFC3339 UTC timestamp to compact browser-local time", () => {
    const timestamp = "2026-07-18T19:07:52Z";
    const formatted = formatCallTime({ created_at: timestamp });

    expect(formatted).toBe(expectedLocalTime(timestamp));
    expect(formatted).not.toContain("T");
    expect(formatted).not.toContain("Z");
  });

  test("formats legacy Unix timestamps with the same local-time format", () => {
    const timestamp = "2026-07-18T19:07:52Z";
    expect(formatCallTime({ ts: Date.parse(timestamp) / 1000 })).toBe(expectedLocalTime(timestamp));
  });

  test("keeps invalid timestamps visible for diagnosis", () => {
    expect(formatCallTime({ created_at: "not-a-date" })).toBe("not-a-date");
    expect(formatCallTime({})).toBe("-");
  });
});

describe("formatCallMoney", () => {
  test("shows CNY for Chinese and USD for English without a parallel amount", async () => {
    await changeAppLanguage("zh-CN");
    expect(formatCallMoney(1, 7.2)).toBe("\u00a57.20");

    await changeAppLanguage("en-US");
    expect(formatCallMoney(1, 7.2)).toBe("$1.00");
    await changeAppLanguage("zh-CN");
  });
});

describe("callLogRefreshErrorText", () => {
  test("distinguishes signed-out platform logs from an empty result", () => {
    expect(callLogRefreshErrorText("platform", undefined, "signed_out"))
      .toBe("未登录，平台日志不可用");
  });

  test("uses a concise availability message for platform transport failures", () => {
    expect(callLogRefreshErrorText("platform", new Error("The operation has timed out"), "signed_in"))
      .toBe("平台暂时不可达");
  });

  test("does not misreport a platform device-key rejection as an expired account session", () => {
    expect(callLogRefreshErrorText("platform", new Error("local proxy returned HTTP 401"), "signed_in"))
      .toBe("平台设备凭证不可用，请重新登录");
  });

  test("keeps local supplier read failures source-specific", () => {
    expect(callLogRefreshErrorText("local_supplier", new Error("database is locked"), "signed_in"))
      .toBe("本机日志读取失败");
  });
});

describe("callStatsTotals", () => {
  test("uses provider cache totals from complete platform statistics", () => {
    const totals = callStatsTotals([{
      requests: 2,
      successes: 2,
      input_tokens: 100,
      output_tokens: 10,
      cache_read_tokens: 60,
      cache_write_tokens: 5,
      cache_base_input_tokens: 100,
    }], [{
      input_tokens: 999,
      cache_read_tokens: 999,
      cache_base_input_tokens: 999,
    }]);

    expect(totals.cacheReadTokens).toBe(60);
    expect(totals.cacheWriteTokens).toBe(5);
    expect(totals.cacheBaseInputTokens).toBe(100);
    expect(totals.cacheRate).toBe(0.6);
  });

  test("normalizes Anthropic cache writes when only 5-minute and 1-hour counters exist", () => {
    const totals = callStatsTotals([], [{
      status: "success",
      input_tokens: 10,
      output_tokens: 2,
      cache_read_tokens: 7,
      cache_write_5m_tokens: 5,
      cache_write_1h_tokens: 3,
      upstream_protocol: "anthropic_messages",
    }]);

    expect(totals.cacheReadTokens).toBe(7);
    expect(totals.cacheWriteTokens).toBe(8);
    expect(totals.cacheBaseInputTokens).toBe(25);
    expect(totals.cacheRate).toBe(7 / 25);
  });

  test("does not add cache-read tokens twice for inclusive OpenAI usage", () => {
    const totals = callStatsTotals([], [{
      status: "success",
      input_tokens: 100,
      output_tokens: 4,
      cache_read_tokens: 60,
      upstream_protocol: "openai_responses",
    }]);

    expect(totals.cacheBaseInputTokens).toBe(100);
    expect(totals.cacheRate).toBe(0.6);
  });

  test("excludes failed and unobserved records from the cache-rate denominator", () => {
    const totals = callStatsTotals([], [{
      status: "success",
      input_tokens: 100,
      usage_source: "upstream",
    }, {
      status: "failed",
      input_tokens: 900,
      cache_read_tokens: 900,
      usage_source: "upstream",
    }, {
      status: "success",
      input_tokens: 800,
      usage_source: "estimated",
    }]);

    expect(totals.cacheReadTokens).toBe(0);
    expect(totals.cacheBaseInputTokens).toBe(100);
    expect(totals.cacheRate).toBe(0);
  });

  test("excludes failed statistic buckets even when an older producer populated a cache base", () => {
    const totals = callStatsTotals([{
      status: "success",
      input_tokens: 100,
      cache_read_tokens: 60,
      cache_base_input_tokens: 100,
    }, {
      status: "failed",
      input_tokens: 900,
      cache_read_tokens: 900,
      cache_base_input_tokens: 900,
    }], []);

    expect(totals.cacheReadTokens).toBe(60);
    expect(totals.cacheBaseInputTokens).toBe(100);
    expect(totals.cacheRate).toBe(0.6);
  });
});

describe("formatCacheRate", () => {
  test("formats a token-weighted ratio and keeps unavailable data distinct from zero", () => {
    expect(formatCacheRate(0.125)).toBe("12.5%");
    expect(formatCacheRate(0)).toBe("0.0%");
    expect(formatCacheRate(undefined)).toBe("-");
  });

  test("distinguishes an authoritative zero cache result from unavailable metrics", () => {
    expect(callRecordCacheRate({
      status: "success",
      input_tokens: 100,
      usage_source: "upstream",
    })).toBe(0);
    expect(callRecordCacheRate({
      status: "success",
      input_tokens: 100,
      usage_source: "estimated",
    })).toBeUndefined();
    expect(callRecordCacheRate({
      status: "success",
      input_tokens: 100,
      usage_source: "upstream_usage",
    })).toBe(0);
  });
});
