import { act, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { useState } from "react";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import {
  MarketPricesModal,
  marketModelAvailability,
  type MarketPriceSnapshot,
} from "./MarketPricesModal";
import { changeAppLanguage } from "./i18n";
import { useEscapeDismiss } from "./useEscapeDismiss";
import { MARKET_PRICE_CACHE_TTL_MS, createMarketPriceCache } from "./marketPriceCache";

const invoke = vi.hoisted(() => vi.fn());
const directory = vi.hoisted(() => vi.fn());

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (command: string, args: unknown) =>
    command === "get_available_model_directory" ? directory(args) : invoke(command, args),
}));

afterEach(() => vi.restoreAllMocks());

const snapshot: MarketPriceSnapshot = {
  currency: "USD",
  observed_at: "2026-07-28T00:00:00Z",
  history_window_seconds: 86_400,
  history_record_limit: 5000,
  routing_policy: "inverse_square",
  price_exponent: 2,
  max_price_ratio: 3,
  models: [{
    model: "gpt-market",
    currency: "USD",
    price_version_id: "price-v1",
    pricing_rule_id: "rule-1",
    reference_components: [
      { meter_kind: "input_tokens", unit: "per_1m_tokens", price_usd: 2 },
      { meter_kind: "output_tokens", unit: "per_1m_tokens", price_usd: 10 },
    ],
    ready_supplier_count: 2,
    routable_supplier_count: 3,
    best_ratio: 0.8,
    indicative_ratio: 0.83,
    recent: {
      transaction_count: 3,
      supplier_count: 2,
      weighted_median_ratio: 0.85,
    },
  }],
  my_offers: [{
    channel_id: "channel-a",
    supplier_unit_id: "supplier-a",
    name: "My supplier",
    model: "gpt-market",
    offer_version: "offer-v1",
    posted_ratio: 0.9,
    ready: true,
    has_comparison_market: true,
    relative_price_weight: 0.79,
    suggested_ratio: 0.8,
    position: "weighted_price",
  }, {
    channel_id: "channel-a",
    supplier_unit_id: "supplier-a",
    name: "My supplier",
    model: "gpt-market-mini",
    offer_version: "offer-v2",
    posted_ratio: 0.82,
    ready: true,
    has_comparison_market: true,
    relative_price_weight: 0.95,
    suggested_ratio: 0.82,
    position: "weighted_price",
  }],
};

describe("MarketPricesModal", () => {
  test("scopes the source, context and price to the selected capability of a shared model", async () => {
    const user = userEvent.setup();
    const id = snapshot.models[0].model;
    invoke.mockResolvedValue({ data: {
      ...snapshot, model_index: [id], models: [snapshot.models[0]],
      model_directory: [{ id, operations: ["openai.audio_speech"], imageInput: true, outputs: ["audio"], contextTokens: 128000 }],
    } });
    directory.mockResolvedValue([{
      id, local: ["openai.images_edits"], platform: null, imageInput: false, outputs: ["image"], contextTokens: 64000,
    }]);
    render(<MarketPricesModal platformAvailable onClose={vi.fn()} />);
    const filter = screen.getByRole("combobox", { name: "筛选模型用途" });
    const modelRow = async () => within((await screen.findByRole("heading", { name: id })).closest("article")!);
    const all = await modelRow();
    expect(all.getByLabelText("所属")).toHaveTextContent("本机 / 平台");
    expect(all.getByText(/128K 上下文/)).toBeInTheDocument();
    expect(all.queryByText("目录声明的输出类型")).not.toBeInTheDocument();
    await user.click(all.getByRole("button", { name: `展开 ${id} 的详情` }));
    expect(all.getByText("图片 · 音频")).toBeInTheDocument();
    await user.click(all.getByRole("button", { name: `收起 ${id} 的详情` }));
    await user.selectOptions(filter, "speech");
    const platformRow = await modelRow();
    expect(platformRow.getByLabelText("所属")).toHaveTextContent(/^平台$/);
    expect(platformRow.getByText("文字配音 · 128K 上下文")).toBeInTheDocument();
    await user.click(platformRow.getByRole("button", { name: `展开 ${id} 的详情` }));
    expect(platformRow.getByText("音频")).toBeInTheDocument();
    expect(platformRow.queryByText("图片")).not.toBeInTheDocument();
    await user.click(platformRow.getByRole("button", { name: `收起 ${id} 的详情` }));
    await user.selectOptions(filter, "edit");
    const localRow = await modelRow();
    expect(localRow.getByLabelText("所属")).toHaveTextContent(/^本机$/);
    expect(localRow.getByText("改图 · 64K 上下文")).toBeInTheDocument();
    expect(localRow.getByLabelText("输入")).toHaveTextContent("—");
    expect(localRow.getByLabelText("所属")).not.toHaveAttribute("title", expect.stringContaining("平台渠道"));
    await user.click(localRow.getByRole("button", { name: `展开 ${id} 的详情` }));
    expect(localRow.getByText("图片")).toBeInTheDocument();
    expect(localRow.queryByText("音频")).not.toBeInTheDocument();
    expect(localRow.queryByText(/目录 ¥/)).not.toBeInTheDocument();
  });

  test("filters the entire live directory by operation and keeps local and platform evidence separate", async () => {
    const user = userEvent.setup();
    const generate = "openai.images_generations", edit = "openai.images_edits";
    const listed = Array.from({ length: 11 }, (_, i) => ({ id: `text-${i}` }));
    invoke.mockResolvedValue({ data: { ...snapshot, model_index: listed.map((m) => m.id), models: [],
      model_directory: [...listed, { id: "qwen-image" }, { id: "platform-canvas", operations: [generate] },
        { id: "image-auto", outputs: ["image"] }, { id: "k3-edit", operations: [edit], outputs: ["image"] },
        { id: "voice", operations: ["openai.audio_speech"] }, { id: "audio-chat", outputs: ["audio"] }] } });
    directory.mockResolvedValue([
      { id: "qwen-image", local: [generate, edit], platform: null, outputs: ["image"] },
      { id: "titan-embed-image", local: [], platform: null, imageInput: true, outputs: [] },
      { id: "video", local: ["openai.videos_create"], platform: null },
      { id: "native-canvas", local: ["gemini.generate_content.image"], platform: null, outputs: ["image"] },
      { id: "soundtrack", local: ["openai.chat_completions.music"], platform: null, outputs: ["audio"] },
    ]);
    const { container } = render(<MarketPricesModal platformAvailable onClose={vi.fn()} />);
    const content = container.querySelector<HTMLElement>(".market-snapshot-content")!;
    const filter = await screen.findByRole("combobox", { name: "筛选模型用途" });
    expect(within(filter).getAllByRole("option").map((o) => o.textContent)).toEqual([
      "全部用途", "文生图", "改图", "生成或处理视频", "文字配音", "生成音乐",
    ]);
    content.scrollTop = 200;
    await user.selectOptions(filter, "generate");
    expect(content.scrollTop).toBe(0);
    const qwen = (await screen.findByRole("heading", { name: "qwen-image" })).closest("article")!;
    expect(within(qwen).getByLabelText("所属")).toHaveTextContent(/^本机$/);
    expect(within(qwen).getByText("文生图 · 改图")).toBeInTheDocument();
    expect(screen.getByRole("heading", { name: "platform-canvas" })).toBeInTheDocument();
    expect(screen.getByRole("heading", { name: "native-canvas" })).toBeInTheDocument();
    expect(screen.queryByRole("heading", { name: "image-auto" })).not.toBeInTheDocument();
    expect(screen.queryByRole("heading", { name: "k3-edit" })).not.toBeInTheDocument();
    expect(screen.queryByText("titan-embed-image")).not.toBeInTheDocument();
    const tasks = {
      edit: ["k3-edit", "qwen-image"], video: ["video"], speech: ["voice"],
      music: ["soundtrack"],
    };
    for (const [task, models] of Object.entries(tasks)) {
      await user.selectOptions(filter, task);
      await waitFor(() => expect(screen.getAllByRole("heading", { level: 3 }).map((c) => c.textContent).sort()).toEqual(models));
    }
    await user.selectOptions(filter, "all");
    const search = screen.getByRole("searchbox", { name: "搜索模型 ID" });
    content.scrollTop = 200;
    await user.type(search, "titan-embed-image");
    expect(await screen.findByRole("heading", { name: "titan-embed-image" })).toBeInTheDocument();
    expect(content.scrollTop).toBe(0);
    expect(search).toHaveFocus();
    expect(screen.queryByText("支持图片输入")).not.toBeInTheDocument();
    await user.clear(search);
    await user.type(search, "audio-chat");
    const chat = within((await screen.findByRole("heading", { name: "audio-chat" })).closest("article")!);
    expect(chat.queryByText("音频")).not.toBeInTheDocument();
    await user.click(chat.getByRole("button", { name: "展开 audio-chat 的详情" }));
    expect(chat.getByText("音频")).toBeInTheDocument();
    expect(chat.getByText("当前渠道未列出可用的媒体生成操作。")).toBeInTheDocument();
    expect(chat.queryByText("当前价格目录没有可展示的计费项。")).not.toBeInTheDocument();
    expect(directory).toHaveBeenCalledExactlyOnceWith({ localOnly: true });
  });

  test("keeps unattributed outputs in the all-tasks view on older combined directories", async () => {
    const user = userEvent.setup();
    const id = "legacy-canvas";
    invoke.mockResolvedValue({ data: { ...snapshot, model_index: [], models: [] } });
    directory.mockResolvedValue([{ id, local: ["openai.images_edits"], platform: [], imageInput: true, outputs: ["audio"] }]);
    render(<MarketPricesModal platformAvailable onClose={vi.fn()} />);
    await user.click(await screen.findByRole("button", { name: `展开 ${id} 的详情` }));
    expect(screen.getByText("音频")).toBeInTheDocument();
    const filter = screen.getByRole("combobox", { name: "筛选模型用途" });
    await user.selectOptions(filter, "edit");
    await waitFor(() => expect(screen.getByLabelText("所属")).toHaveTextContent(/^本机$/));
    expect(screen.queryByText("音频")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: `展开 ${id} 的详情` })).toBeDisabled();
    expect(directory).toHaveBeenCalledExactlyOnceWith({ localOnly: false });
  });

  test.each([
    {
      example: "qualified image rates",
      rates: [
        { meter_kind: "image_output_unit", qualifier: "1k", unit: "per_image", price_usd: 0.03 },
        { meter_kind: "image_output_unit", qualifier: "4k", unit: "per_image", price_usd: 0.08 },
      ],
      label: "目录 ¥0.21–¥0.56 · 图像输出 · 每张图像",
    },
    {
      example: "byte-priced speech",
      rates: [{ meter_kind: "input_utf8_bytes", unit: "per_1m_bytes", price_usd: 15 }],
      label: "目录 ¥105 · 输入文本字节 · 每百万 UTF-8 字节",
    },
    {
      example: "completed music track",
      rates: [{ meter_kind: "request", qualifier: "completed_music_track", unit: "per_request", price_usd: 0.04 }],
      label: "目录 ¥0.28 · 每首",
    },
    {
      example: "video output tokens",
      rates: [{ meter_kind: "video_output_tokens", unit: "per_1m_tokens", price_usd: 7 }],
      label: "目录 ¥49 · 视频输出 · 每百万 Token",
    },
  ])("previews $example with its billing unit", async ({ rates, label }) => {
    invoke.mockResolvedValue({ data: { ...snapshot, models: [{ ...snapshot.models[0], reference_components: rates }] } });
    render(<MarketPricesModal platformAvailable cnyPerUSD={7} onClose={vi.fn()} />);
    expect(await screen.findByText(label)).toBeInTheDocument();
  });

  test.each([
    { context_tokens: 1000000 },
    { context_tokens: 200000, max_context_tokens: 1000000, input_tokens: 900000 },
    { context_tokens: 200000, input_tokens: 1000000 },
  ])("shows the largest available quote capacity once for %j", async (limits) => {
    invoke.mockResolvedValue({data:{...snapshot, models:[{...snapshot.models[0], model:"claude-sonnet-4-6", ...limits}], variant_rules:[{id:"const-1m-v2",suffix:"[1m]",mode:"multiplier",enabled:true,multiplier:1}]}});
    render(<MarketPricesModal platformAvailable onClose={vi.fn()} />);
    await screen.findByRole("heading", {name:"claude-sonnet-4-6"});
    expect(screen.getByText("1M 上下文")).toBeInTheDocument();
    expect(screen.queryByTestId("market-variant-rules")).not.toBeInTheDocument();
    expect(screen.queryByRole("heading", {name:/\[1m\]/})).not.toBeInTheDocument();
  });
  beforeEach(() => {
    invoke.mockReset();
    directory.mockReset().mockResolvedValue([]);
    invoke.mockResolvedValue({ data: snapshot });
  });

  test("hides catalog-owned variant rules while preserving free prices from older servers", async () => {
    const user = userEvent.setup();
    const { unmount } = render(<MarketPricesModal platformAvailable onClose={vi.fn()} />);
    await screen.findByRole("heading", { name: "gpt-market" });
    expect(screen.queryByTestId("market-variant-rules")).not.toBeInTheDocument();
    unmount();
    invoke.mockResolvedValue({ data: { ...snapshot, variant_rules: [
      { id: "free-v1", suffix: ":free", mode: "free", enabled: true },
      { id: "minimum-v1", suffix: ":minimum", mode: "minimum", enabled: true, input_usd: .1, output_usd: .3, cached_input_usd: .01 },
      { id: "1m-v1", suffix: "[1m]", mode: "multiplier", enabled: true, multiplier: 1.25 },
      { id: "off", suffix: ":disabled", mode: "multiplier", enabled: false, multiplier: 2 },
    ], models: [{ ...snapshot.models[0], model: "gpt-market:free", pricing_confidence: "variant_fallback",
      indicative_ratio: 3,
      reference_components: [
        { meter_kind: "input_tokens", unit: "per_1m_tokens", price_usd: 0 },
        { meter_kind: "output_tokens", unit: "per_1m_tokens", price_usd: 0 },
        { meter_kind: "cached_input_tokens", unit: "per_1m_tokens", price_usd: 0 },
        { meter_kind: "cache_write_tokens", unit: "per_1m_tokens", price_usd: 0 },
      ],
    }] } });
    const { container } = render(<MarketPricesModal platformAvailable onClose={vi.fn()} />);
    await screen.findByRole("heading", { name: "gpt-market:free" });
    expect(screen.queryByTestId("market-variant-rules")).not.toBeInTheDocument();
    expect(screen.queryByText("通用变体计价规则")).not.toBeInTheDocument();
    const prices = container.querySelectorAll(".market-row-token-price");
    expect(prices).toHaveLength(2);
    for (const price of prices) {
      expect(price).toHaveTextContent("¥0");
      expect(price).not.toHaveTextContent("—");
    }
    await user.click(container.querySelector<HTMLButtonElement>(".market-expand-button")!);
    expect(await screen.findByText(/此模型使用通用变体参考价/)).toBeInTheDocument();
  });

  test("shows short price and offer names while retaining full request identities", async () => {
    invoke.mockResolvedValue({ data: {
      ...snapshot,
      models: [{ ...snapshot.models[0], model: "qwen/qwen3.8-27b" }],
      my_offers: [{ ...snapshot.my_offers[0], model: "qwen/qwen3.8-27b" }],
    } });
    const user = userEvent.setup();
    const { container, unmount } = render(<MarketPricesModal platformAvailable onClose={vi.fn()} />);
    const heading = await screen.findByRole("heading", { name: "qwen3.8-27b" });
    expect(heading).toHaveAttribute("title", "qwen/qwen3.8-27b");
    await user.click(container.querySelector<HTMLButtonElement>(".market-expand-button")!);
    expect(container.querySelector(".market-component-list")).toBeInTheDocument();
    unmount();
    render(<MarketPricesModal platformAvailable initialView="offers" onClose={vi.fn()} />);
    await user.click(await screen.findByRole("button", { name: /My supplier/ }));
    expect(await screen.findByText("qwen3.8-27b")).toHaveAttribute("title", "qwen/qwen3.8-27b");
  });

  test("keeps catalog and channel rows compact until details are requested", async () => {
    const user = userEvent.setup();
    const { container } = render(
      <MarketPricesModal platformAvailable onClose={vi.fn()} />,
    );

    expect(await screen.findByRole("heading", { name: "gpt-market" })).toBeInTheDocument();
    expect(container.querySelector(".market-component-list")).not.toBeInTheDocument();
    expect(screen.queryByRole("table")).not.toBeInTheDocument();
    expect(container.querySelector(".market-search")).toBeInTheDocument();
    expect(container.querySelector(".market-disclaimer")).not.toHaveTextContent("24 小时");
    expect(screen.getByText("当前预计倍率")).toBeInTheDocument();
    expect(screen.getByText("当前状态")).toBeInTheDocument();
    expect(screen.getByText("可用")).toBeInTheDocument();
    expect(screen.getByText("2 可用 · 1 受限")).toBeInTheDocument();
    expect(screen.getByText("0.83\u00d7")).toBeInTheDocument();
    expect(screen.queryByText("24 小时成交")).not.toBeInTheDocument();
    const tokenPrices = container.querySelectorAll(".market-row-token-price");
    expect(tokenPrices).toHaveLength(2);
    expect(tokenPrices[0]).toHaveTextContent("\u00a511.62");
    expect(tokenPrices[1]).toHaveTextContent("\u00a558.1");
    expect(tokenPrices[0]).not.toHaveTextContent("$");
    expect(tokenPrices[1]).not.toHaveTextContent("$");

    const modelExpand = container.querySelector<HTMLButtonElement>(".market-expand-button");
    expect(modelExpand).not.toBeNull();
    await user.click(modelExpand!);
    expect(container.querySelector(".market-component-list")).toBeInTheDocument();

    const content = container.querySelector<HTMLElement>(".market-snapshot-content")!;
    content.scrollTop = 200;
    await user.click(screen.getByTestId("market-offers-tab"));
    expect(await screen.findByText("My supplier")).toBeInTheDocument();
    expect(content.scrollTop).toBe(0);
    await waitFor(() => {
      expect(invoke).toHaveBeenNthCalledWith(2, "fetch_market_prices", {
        view: "offers",
        query: null,
        channelId: null,
        sort: "channel",
        order: "asc",
        page: 1,
        pageSize: 10,
      });
      expect(screen.getByRole("button", { name: "刷新" })).not.toBeDisabled();
    });
    expect(screen.queryByRole("table")).not.toBeInTheDocument();

    const offerGroupHeading = container.querySelector<HTMLElement>(
      ".market-offer-group-heading",
    );
    expect(offerGroupHeading).not.toBeNull();
    await user.click(offerGroupHeading!);
    expect(screen.queryByRole("table")).not.toBeInTheDocument();

    const channelExpand = container.querySelector<HTMLButtonElement>(
      ".market-offer-group .market-expand-button",
    );
    expect(channelExpand).not.toBeNull();
    await user.click(channelExpand!);
    expect(screen.getByRole("table")).toBeInTheDocument();
    expect(screen.getByText("gpt-market-mini")).toBeInTheDocument();

    expect(invoke).toHaveBeenNthCalledWith(1, "fetch_market_prices", {
      view: "catalog_index",
      query: null,
      channelId: null,
      sort: "model",
      order: "default",
      page: 1,
      pageSize: 10,
    });
  });

  test("shows only converted CNY prices for the Chinese interface", async () => {
    await changeAppLanguage("zh-CN");
    const { container } = render(
      <MarketPricesModal
        platformAvailable
        cnyPerUSD={7.2}
        onClose={vi.fn()}
      />,
    );

    expect(await screen.findByRole("heading", { name: "gpt-market" })).toBeInTheDocument();
    const tokenPrices = container.querySelectorAll(".market-row-token-price");
    expect(tokenPrices[0]).toHaveTextContent("\u00a511.952");
    expect(tokenPrices[1]).toHaveTextContent("\u00a559.76");
    expect(tokenPrices[0]).not.toHaveTextContent("$");
    expect(tokenPrices[1]).not.toHaveTextContent("$");
  });

  test("shows ready, temporarily limited, and unavailable model states", async () => {
    const baseModel = snapshot.models[0];
    invoke.mockResolvedValue({
      data: {
        ...snapshot,
        models: [
          {
            ...baseModel,
            model: "model-ready",
            ready_supplier_count: 2,
            routable_supplier_count: 3,
          },
          {
            ...baseModel,
            model: "model-limited",
            ready_supplier_count: 0,
            routable_supplier_count: 2,
          },
          {
            ...baseModel,
            model: "model-unavailable",
            ready_supplier_count: 0,
            routable_supplier_count: 0,
          },
        ],
      },
    });

    const { container } = render(
      <MarketPricesModal platformAvailable onClose={vi.fn()} />,
    );

    expect(await screen.findByRole("heading", { name: "model-ready" })).toBeInTheDocument();
    expect(container.querySelector(".market-model-status-available"))
      .toHaveTextContent("可用2 可用 · 1 受限");
    expect(container.querySelector(".market-model-status-limited"))
      .toHaveTextContent("暂时受限0 可用 · 2 受限");
    expect(container.querySelector(".market-model-status-unavailable"))
      .toHaveTextContent("不可用0 可用");
  });

  test.each([
    ["zh-CN", "2 可用 (含自定义1) · 1 受限", "2 可用", "0 可用 · 2 受限", "1 可用 (含自定义1)"],
    ["en-US", "2 ready (including 1 custom) · 1 limited", "2 ready", "0 ready · 2 limited", "1 ready (including 1 custom)"],
  ] as const)("shows positive custom counts and hides zero counts in %s", async (language, mixed, zero, limited, ready) => {
    await changeAppLanguage(language);
    invoke.mockResolvedValue({ data: {
      ...snapshot,
      models: [
        { ...snapshot.models[0], model: "mixed", ready_custom_supplier_count: 1 },
        { ...snapshot.models[0], model: "non-custom", routable_supplier_count: 2, ready_custom_supplier_count: 0 },
        { ...snapshot.models[0], model: "limited", ready_supplier_count: 0, routable_supplier_count: 2, ready_custom_supplier_count: 0 },
        { ...snapshot.models[0], model: "custom-only", ready_supplier_count: 1, routable_supplier_count: 1, ready_custom_supplier_count: 1 },
      ],
    } });
    try {
      render(<MarketPricesModal platformAvailable onClose={vi.fn()} />);
      expect(await screen.findByText(mixed)).toBeInTheDocument();
      expect(screen.getByText(zero)).toBeInTheDocument();
      expect(screen.getByText(limited)).toBeInTheDocument();
      expect(screen.getByText(ready)).toBeInTheDocument();
      expect(screen.getByText(mixed).parentElement).toHaveAttribute("aria-label", expect.stringContaining(mixed));
    } finally {
      await changeAppLanguage("zh-CN");
    }
  });

  test("Escape closes only the market modal when its search input is focused", async () => {
    const user = userEvent.setup();
    const dismissParent = vi.fn();
    function Harness() {
      const [open, setOpen] = useState(false);
      useEscapeDismiss(dismissParent);
      return <>
        <button type="button" onClick={() => setOpen(true)}>Open market</button>
        {open && <MarketPricesModal platformAvailable onClose={() => setOpen(false)} />}
      </>;
    }
    render(<Harness />);
    await user.click(screen.getByRole("button", { name: "Open market" }));
    await screen.findByRole("heading", { name: "gpt-market" });
    await user.type(screen.getByRole("searchbox"), "market");
    await user.keyboard("{Escape}");
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(dismissParent).not.toHaveBeenCalled();
    await user.keyboard("{Escape}");
    expect(dismissParent).toHaveBeenCalledTimes(1);
  });

  test.each(["loading", "error", "standalone"])("Escape remains available in the %s state", async (state) => {
    const user = userEvent.setup();
    const onClose = vi.fn();
    if (state === "loading") invoke.mockReturnValue(new Promise(() => {}));
    if (state === "error") invoke.mockRejectedValue(new Error("unavailable"));
    const { container } = render(
      <MarketPricesModal platformAvailable={state !== "standalone"} onClose={onClose} />,
    );
    if (state === "error") {
      await waitFor(() => expect(container.querySelector(".market-inline-notice")).toBeInTheDocument());
    }
    await user.keyboard("{Escape}");
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  test("revalidates both early empty snapshots on supplier registration, then follows a stale revision", async () => {
    const timers = vi.spyOn(window, "setTimeout");
    invoke.mockResolvedValueOnce({ data: { ...snapshot, model_index: [], model_directory: [], models: [], model_total: 0 }, revision: "cold" })
      .mockResolvedValueOnce({ not_modified: true, revision: "cold", refresh_pending: true })
      .mockResolvedValueOnce({ data: snapshot, revision: "ready" });
    directory.mockResolvedValueOnce([]).mockResolvedValue([{ id: "gpt-market", local: [], platform: null, outputs: [] }]);
    const view = render(<MarketPricesModal platformAvailable starting supplyKey="offline" onClose={vi.fn()} />);
    await screen.findByText("正在获取可用模型和价格…");
    view.rerender(<MarketPricesModal platformAvailable supplyKey="registered" onClose={vi.fn()} />);
    await screen.findByRole("heading", { name: "gpt-market" });
    const follow = timers.mock.calls.find(([, ms]) => ms === 1500)?.[0];
    expect(typeof follow).toBe("function");
    act(() => { if (typeof follow === "function") follow(); });
    await screen.findByText("0.83×");
    expect(invoke).toHaveBeenCalledTimes(3);
    expect(invoke).toHaveBeenLastCalledWith("fetch_market_prices", expect.objectContaining({ ifRevision: "cold" }));
  });

  test("throttles repeated clicks but revalidates before the automatic cache TTL", async () => {
    const now = vi.spyOn(Date, "now").mockReturnValue(1_000);
    const user = userEvent.setup();
    const { container } = render(
      <MarketPricesModal platformAvailable onClose={vi.fn()} />,
    );
    await screen.findByRole("heading", { name: "gpt-market" });

    const refresh = container.querySelector<HTMLButtonElement>(".market-overview-refresh");
    expect(refresh).not.toBeNull();
    await user.click(refresh!);
    expect(invoke).toHaveBeenCalledTimes(1);

    now.mockReturnValue(11_000);
    await user.click(refresh!);
    await waitFor(() => expect(refresh).not.toBeDisabled());
    expect(invoke).toHaveBeenCalledTimes(2);
    now.mockReturnValue(31_000);
    await user.click(refresh!);
    await waitFor(() => expect(invoke).toHaveBeenCalledTimes(3));
    now.mockRestore();
  });

  test("updates the visible indicative price at the market snapshot cadence", async () => {
    const now = vi.spyOn(Date, "now").mockReturnValue(1_000);
    const intervals = vi.spyOn(window, "setInterval");
    invoke.mockResolvedValueOnce({ data: snapshot, revision: "official-price" });
    invoke.mockResolvedValueOnce({
      data: { ...snapshot, models: [{ ...snapshot.models[0], indicative_ratio: 0.05 }] },
      revision: "fallback-price",
    });

    const { container } = render(<MarketPricesModal platformAvailable onClose={vi.fn()} />);
    await screen.findByText("0.83×");
    const content = container.querySelector<HTMLElement>(".market-snapshot-content")!;
    content.scrollTop = 200;
    const priceTimer = intervals.mock.calls.find(([, delay]) => delay === MARKET_PRICE_CACHE_TTL_MS)?.[0];
    expect(typeof priceTimer).toBe("function");

    now.mockReturnValue(31_001);
    act(() => {
      if (typeof priceTimer === "function") priceTimer();
    });
    await screen.findByText("0.05×");
    expect(content.scrollTop).toBe(200);
    expect(invoke).toHaveBeenCalledTimes(2);
  });

  test("reopens immediately from the app cache without refetching a fresh page", async () => {
    const cache = createMarketPriceCache();
    const first = render(<MarketPricesModal platformAvailable cache={cache} cacheScope="account-a" onClose={vi.fn()} />);
    await screen.findByRole("heading", { name: "gpt-market" });
    first.unmount();
    render(<MarketPricesModal platformAvailable cache={cache} cacheScope="account-a" onClose={vi.fn()} />);
    expect(screen.getByRole("heading", { name: "gpt-market" })).toBeInTheDocument();
    await waitFor(() => expect(screen.getByRole("button", { name: "刷新" })).not.toBeDisabled());
    expect(invoke).toHaveBeenCalledTimes(1);
  });

  test("paints unseen page IDs before quotes, then reopens page one and permits paging during a slow revalidation", async () => {
    let now = 1_000;
    const cache = createMarketPriceCache(() => now);
    const models = Array.from({ length: 24 }, (_, i) => ({ ...snapshot.models[0], model: `model-${String(i).padStart(2, "0")}` }));
    const index = { ...snapshot, model_index: models.map((m) => m.model),
      model_directory: models.map((m) => ({ id: m.model, imageInput: true })), models: models.slice(0, 10) };
    let sendQuotes!: () => void, sendIndex!: () => void;
    invoke.mockImplementation(async (_command, args) => {
      if (args.view === "catalog_index") {
        if (args.ifRevision) await new Promise<void>((resolve) => { sendIndex = resolve; });
        return { data: index, revision: "catalog" };
      }
      expect(args.view).toBe("selection");
      if (!args.ifRevision) await new Promise<void>((resolve) => { sendQuotes = resolve; });
      return { data: { ...snapshot, models: models.filter((m) => args.modelIds.includes(m.model)) }, revision: "page" };
    });
    const modal = <MarketPricesModal platformAvailable cache={cache} cacheScope="owner" onClose={vi.fn()} />;
    const first = render(modal);
    const user = userEvent.setup();
    const row = (id: string) => screen.getByRole("heading", { name: id }).closest("article")!;
    await screen.findByRole("heading", { name: "model-00" });
    expect(invoke).toHaveBeenCalledTimes(1);
    await user.click(screen.getByRole("button", { name: "下一页" }));
    expect(row("model-10")).toHaveAttribute("aria-busy", "true");
    expect(within(row("model-10")).getByLabelText("输入")).toHaveTextContent("…");
    expect(within(row("model-10")).queryByText("不可用")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "上一页" })).toBeEnabled();
    expect(invoke).toHaveBeenCalledTimes(2);
    await act(async () => sendQuotes());
    expect(within(row("model-10")).getByText("0.83×")).toBeInTheDocument();
    first.unmount(); // Last shown was page two.

    now += MARKET_PRICE_CACHE_TTL_MS;
    render(modal);
    expect(within(row("model-00")).getByText("0.83×")).toBeInTheDocument();
    await waitFor(() => expect(sendIndex).toBeTypeOf("function"));
    await user.click(screen.getByRole("button", { name: "下一页" }));
    expect(within(row("model-10")).getByText("0.83×")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "下一页" }));
    expect(row("model-20")).toHaveAttribute("aria-busy", "true");
    await user.click(screen.getByRole("button", { name: "上一页" }));
    expect(invoke).toHaveBeenCalledTimes(3); // Only the shared index revalidation is in flight.
    await act(async () => sendIndex());
    await waitFor(() => expect(screen.getByRole("button", { name: "刷新" })).toBeEnabled());
    expect(screen.getByLabelText("第 2 / 3 页 · 24 项")).toBeInTheDocument();
    expect(invoke).toHaveBeenCalledTimes(4);
    expect(invoke.mock.lastCall?.[1]).toMatchObject({ view: "selection", ifRevision: "page",
      modelIds: models.slice(10, 20).map((m) => m.model) });

    await user.click(screen.getByRole("button", { name: "上一页" }));
    await user.click(screen.getByRole("button", { name: "下一页" }));
    expect(within(row("model-10")).getByText("0.83×")).toBeInTheDocument();
    expect(invoke).toHaveBeenCalledTimes(4);
  });

  test("keeps cached prices and expanded rows during an unchanged background update", async () => {
    let now = 0;
    const cache = createMarketPriceCache(() => now);
    const user = userEvent.setup();
    invoke.mockResolvedValueOnce({ data: snapshot, revision: "price-rev" });
    const first = render(<MarketPricesModal platformAvailable cache={cache} cacheScope="account-a" onClose={vi.fn()} />);
    await screen.findByRole("heading", { name: "gpt-market" });
    first.unmount();
    now = 31_000;
    let complete!: (value: unknown) => void;
    invoke.mockImplementationOnce(() => new Promise((resolve) => { complete = resolve; }));
    const { container } = render(<MarketPricesModal platformAvailable cache={cache} cacheScope="account-a" onClose={vi.fn()} />);
    expect(screen.getByRole("heading", { name: "gpt-market" })).toBeInTheDocument();
    await user.click(container.querySelector<HTMLButtonElement>(".market-expand-button")!);
    await waitFor(() => expect(invoke).toHaveBeenCalledTimes(2));
    expect(invoke.mock.calls[1][1].ifRevision).toBe("price-rev");
    complete({ not_modified: true, revision: "price-rev", observed_at: "2026-09-10T12:00:00Z" });
    await waitFor(() => expect(screen.getByRole("button", { name: "刷新" })).not.toBeDisabled());
    expect(container.querySelector(".market-component-list")).toBeInTheDocument();
  });

  test("does not display another account's cached prices during an identity change", async () => {
    const cache = createMarketPriceCache();
    const view = render(<MarketPricesModal platformAvailable cache={cache} cacheScope="account-a" onClose={vi.fn()} />);
    await screen.findByRole("heading", { name: "gpt-market" });
    invoke.mockResolvedValueOnce({ data: { ...snapshot, models: [], my_offers: [] } });
    view.rerender(<MarketPricesModal platformAvailable cache={cache} cacheScope="account-b" onClose={vi.fn()} />);
    expect(screen.queryByRole("heading", { name: "gpt-market" })).not.toBeInTheDocument();
    await waitFor(() => expect(invoke).toHaveBeenCalledTimes(2));
  });

  test("defers a hidden price page until visible and reuses cache on quick visibility changes", async () => {
    const visibility = vi.spyOn(document, "visibilityState", "get").mockReturnValue("hidden");
    render(<MarketPricesModal platformAvailable onClose={vi.fn()} />);
    await new Promise((resolve) => setTimeout(resolve, 100));
    expect(invoke).not.toHaveBeenCalled();
    visibility.mockReturnValue("visible");
    document.dispatchEvent(new Event("visibilitychange"));
    await screen.findByRole("heading", { name: "gpt-market" });
    visibility.mockReturnValue("hidden");
    document.dispatchEvent(new Event("visibilitychange"));
    visibility.mockReturnValue("visible");
    document.dispatchEvent(new Event("visibilitychange"));
    await waitFor(() => expect(screen.getByRole("button", { name: "刷新" })).not.toBeDisabled());
    expect(invoke).toHaveBeenCalledTimes(1);
  });

  test("requests a new server page after using the pager", async () => {
    const user = userEvent.setup();
    invoke.mockResolvedValueOnce({
      data: {
        ...snapshot,
        view: "catalog",
        pagination: {
          page: 1,
          page_size: 10,
          total: 13,
          total_pages: 2,
        },
      },
    }).mockResolvedValue({
      data: {
        ...snapshot,
        view: "catalog",
        pagination: {
          page: 2,
          page_size: 10,
          total: 13,
          total_pages: 2,
        },
      },
    });
    render(
      <MarketPricesModal platformAvailable onClose={vi.fn()} />,
    );
    await screen.findByRole("heading", { name: "gpt-market" });

    expect(screen.getByRole("button", { name: "上一页" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "下一页" })).toBeEnabled();
    expect(screen.getByLabelText("第 1 / 2 页 · 13 项")).toHaveTextContent("1");
    expect(screen.getByText("13 项")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "下一页" }));

    await waitFor(() => expect(invoke).toHaveBeenNthCalledWith(2, "fetch_market_prices", {
      view: "catalog",
      query: null,
      channelId: null,
      sort: "model",
      order: "default",
      page: 2,
      pageSize: 10,
    }));
    expect(await screen.findByLabelText("第 2 / 2 页 · 13 项")).toHaveTextContent("2");
    expect(screen.getByText("13 项")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "上一页" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "下一页" })).toBeDisabled();
  });

  test("requests server-side sorting for displayed input and output prices", async () => {
    const user = userEvent.setup();
    const { container } = render(
      <MarketPricesModal platformAvailable onClose={vi.fn()} />,
    );
    await screen.findByRole("heading", { name: "gpt-market" });

    let sortButtons = container.querySelectorAll<HTMLButtonElement>(
      ".market-list-header.market-model-grid .market-sort-button",
    );
    expect(sortButtons).toHaveLength(4);
    await user.click(sortButtons[1]);

    await waitFor(() => expect(invoke).toHaveBeenNthCalledWith(2, "fetch_market_prices", {
      view: "catalog_index",
      query: null,
      channelId: null,
      sort: "input",
      order: "desc",
      page: 1,
      pageSize: 10,
    }));

    sortButtons = container.querySelectorAll<HTMLButtonElement>(
      ".market-list-header.market-model-grid .market-sort-button",
    );
    await user.click(sortButtons[2]);

    await waitFor(() => expect(invoke).toHaveBeenNthCalledWith(3, "fetch_market_prices", {
      view: "catalog_index",
      query: null,
      channelId: null,
      sort: "output",
      order: "desc",
      page: 1,
      pageSize: 10,
    }));
  });

  test("cycles default and alphabetical model order while reusing the default page cache", async () => {
    const models = ["aaa-model", "gpt-market", "zzz-model"].map((model) => ({ ...snapshot.models[0], model }));
    invoke.mockImplementation((_command, request) => Promise.resolve({ data: {
      ...snapshot,
      models: request.order === "default" ? [models[1], models[0], models[2]]
        : request.order === "desc" ? [...models].reverse() : models,
    } }));
    const user = userEvent.setup();
    const { container } = render(<MarketPricesModal platformAvailable onClose={vi.fn()} />);
    const names = () => [...container.querySelectorAll(".market-model-identity h3")].map((node) => node.textContent);
    await screen.findByRole("button", { name: "模型（默认）" });
    expect(names()).toEqual(["gpt-market", "aaa-model", "zzz-model"]);
    expect(invoke).toHaveBeenLastCalledWith("fetch_market_prices", expect.objectContaining({sort:"model",order:"default",page:1}));
    await user.click(screen.getByRole("button", { name: "模型（默认）" }));
    await waitFor(() => expect(names()).toEqual(["aaa-model", "gpt-market", "zzz-model"]));
    expect(invoke).toHaveBeenLastCalledWith("fetch_market_prices", expect.objectContaining({order:"asc",page:1}));
    await user.click(screen.getByRole("button", { name: "模型" }));
    await waitFor(() => expect(names()).toEqual(["zzz-model", "gpt-market", "aaa-model"]));
    expect(invoke).toHaveBeenLastCalledWith("fetch_market_prices", expect.objectContaining({order:"desc",page:1}));
    await user.click(screen.getByRole("button", { name: "模型" }));
    await screen.findByRole("button", { name: "模型（默认）" });
    await waitFor(() => expect(screen.getByRole("button", {name:"刷新"})).not.toBeDisabled());
    expect(names()).toEqual(["gpt-market", "aaa-model", "zzz-model"]);
    expect(invoke).toHaveBeenCalledTimes(3);
  });

  test("shows local models and context without requesting platform prices when signed out", async () => {
    directory.mockResolvedValue([{ id: "private-canvas", local: ["openai.images_generations"], platform: null, outputs: [], contextTokens: 32000 }]);
    render(
      <MarketPricesModal platformAvailable={false} onClose={vi.fn()} />,
    );
    const row = (await screen.findByRole("heading", { name: "private-canvas" })).closest("article")!;
    expect(within(row).getByText("文生图 · 32K 上下文")).toBeInTheDocument();
    expect(within(row).getByLabelText("所属")).toHaveTextContent(/^本机$/);
    expect(within(row).getByLabelText("输入")).toHaveTextContent("—");
    expect(directory).toHaveBeenCalledExactlyOnceWith({ localOnly: true });
    expect(invoke).not.toHaveBeenCalled();
  });

  test("shows a legacy null empty page and refreshes successfully when supply returns", async () => {
    let now = Date.now();
    vi.spyOn(Date, "now").mockImplementation(() => now);
    const user = userEvent.setup();
    invoke.mockResolvedValueOnce({ data: {
      ...snapshot, models: null, my_offers: [], model_total: 0, offer_group_total: 0,
    }, revision: "empty" });
    const { container } = render(<MarketPricesModal platformAvailable onClose={vi.fn()} />);
    expect(await screen.findByText("当前没有可用模型")).toBeInTheDocument();
    expect(container.querySelector(".market-inline-notice")).not.toBeInTheDocument();
    expect(screen.getByRole("tab", { name: /可用模型\s*0$/ })).toBeInTheDocument();
    now += 30_001;
    invoke.mockResolvedValueOnce({ data: snapshot, revision: "supply-returned" });
    await user.click(screen.getByRole("button", { name: "刷新" }));
    expect(await screen.findByRole("heading", { name: "gpt-market" })).toBeInTheDocument();
    expect(invoke).toHaveBeenLastCalledWith("fetch_market_prices", expect.objectContaining({ ifRevision: "empty" }));
    expect(container.querySelector(".market-inline-notice")).not.toBeInTheDocument();
  });

  test("does not expose raw platform errors in the dialog", async () => {
    invoke.mockRejectedValue("local proxy returned HTTP 404 Not Found: 404 page not found");

    const { container } = render(
      <MarketPricesModal platformAvailable onClose={vi.fn()} />,
    );

    await waitFor(() => {
      expect(container.querySelector(".market-inline-notice")).toBeInTheDocument();
    });
    expect(screen.queryByText(/local proxy returned/)).not.toBeInTheDocument();
  });

  test("does not surface unavailable history when the client no longer presents history", async () => {
    invoke.mockResolvedValue({
      data: {
        ...snapshot,
        warnings: ["history_unavailable"],
      },
    });

    const { container } = render(
      <MarketPricesModal platformAvailable onClose={vi.fn()} />,
    );

    expect(await screen.findByRole("heading", { name: "gpt-market" })).toBeInTheDocument();
    expect(container.querySelector(".market-inline-notice")).not.toBeInTheDocument();
  });

  test("opens a supplier reference on the exact channel with price-weight evidence", async () => {
    render(
      <MarketPricesModal
        platformAvailable
        initialView="offers"
        channelContext={{
          channelId: "channel-a",
          channelName: "My supplier",
        }}
        onClose={vi.fn()}
      />,
    );

    expect(await screen.findByText("价格优势")).toBeInTheDocument();
    expect(screen.getByRole("table")).toBeInTheDocument();
    expect(screen.getByText("当前渠道：My supplier")).toBeInTheDocument();
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("fetch_market_prices", {
      view: "offers",
      query: null,
      channelId: "channel-a",
      sort: "channel",
      order: "asc",
      page: 1,
      pageSize: 10,
    }));
  });

  test("uses the same indicative ratio in expanded price details", async () => {
    const user = userEvent.setup();
    const { container } = render(
      <MarketPricesModal platformAvailable onClose={vi.fn()} />,
    );

    expect(await screen.findByText("0.83×")).toBeInTheDocument();
    const modelExpand = container.querySelector<HTMLButtonElement>(".market-expand-button");
    expect(modelExpand).not.toBeNull();
    await user.click(modelExpand!);
    expect(screen.getAllByText("\u00a511.62").length).toBeGreaterThanOrEqual(1);
  });
});

test("derives model availability from ready and fallback routes", () => {
  expect(marketModelAvailability({
    ready_supplier_count: 2,
    routable_supplier_count: 4,
  })).toEqual({ state: "available", ready: 2, limited: 2 });
  expect(marketModelAvailability({
    ready_supplier_count: 0,
    routable_supplier_count: 2,
  })).toEqual({ state: "limited", ready: 0, limited: 2 });
  expect(marketModelAvailability({
    ready_supplier_count: 0,
    routable_supplier_count: 0,
  })).toEqual({ state: "unavailable", ready: 0, limited: 0 });
  expect(marketModelAvailability({
    ready_supplier_count: 1,
  })).toEqual({ state: "available", ready: 1, limited: 0 });
});

test("normalizes custom counts without inventing a zero for older servers", () => {
  const counts = { ready_supplier_count: 2, routable_supplier_count: 3 };
  expect(marketModelAvailability({ ...counts, ready_custom_supplier_count: 1 }))
    .toEqual({ state: "available", ready: 2, limited: 1, customReady: 1 });
  expect(marketModelAvailability({ ...counts, ready_custom_supplier_count: 99 }).customReady).toBe(2);
  expect(marketModelAvailability({ ...counts, ready_custom_supplier_count: -1 }).customReady).toBe(0);
  expect(marketModelAvailability({ ...counts, ready_custom_supplier_count: 1.9 }).customReady).toBe(1);
  expect(marketModelAvailability(counts)).not.toHaveProperty("customReady");
  expect(marketModelAvailability({ ...counts, ready_custom_supplier_count: Number.NaN }))
    .not.toHaveProperty("customReady");
});
