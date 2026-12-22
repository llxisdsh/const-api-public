// @vitest-environment jsdom

import { TOOL_CATALOG } from "../toolCatalog";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { Circle } from "lucide-react";
import { useState } from "react";
import { describe, expect, test, vi } from "vitest";
import { claudeModelListStatus, claudeModelSettingsEqual, DEFAULT_CLAUDE_MODEL_SETTINGS, normalizeClaudeModelSettings } from "../claudeModelSettings";
import { ToolDockMenuProvider } from "../ToolDockMenu";
import kimiIconUrl from "../assets/tool-icons/kimi-code.svg";
import kimiIconSource from "../assets/tool-icons/kimi-code.svg?raw";
import mimoCodeIconUrl from "../assets/tool-icons/mimocode.svg";
import miniMaxCodeIconUrl from "../assets/tool-icons/minimax-code.svg";
import miniMaxCodeIconSource from "../assets/tool-icons/minimax-code.svg?raw";
import { installWebviewShortcutGuard } from "../webviewShortcutGuard";
import {
  BlockingConfirmDialog,
  ClaudeModelSettingsPanel,
  CompactChoiceMenu,
  customBrandIconUrl,
  HiddenToolMenu,
  ModelInput,
  QuickCard,
  TrackSwitch,
  VsCodeExtensionLinkage,
} from "./AppControls";

test("track switches expose a named keyboard control and leave their status and hint passive", async () => {
  const user = userEvent.setup();
  const onChange = vi.fn();
  render(<><TrackSwitch label="Preview" checked={false} describedBy="preview-hint" onChange={onChange}>Off</TrackSwitch>
    <small id="preview-hint">Preview this session</small></>);
  const control = screen.getByRole("switch", { name: "Preview", description: "Preview this session" });
  await user.click(screen.getByText("Off"));
  await user.click(screen.getByText("Preview this session"));
  expect(onChange).not.toHaveBeenCalled();
  await user.tab();
  expect(control).toHaveFocus();
  await user.keyboard("[Space]");
  await user.click(control);
  expect(onChange.mock.calls).toEqual([[true], [true]]);
});

describe("ClaudeModelSettingsPanel", () => {
  test("marks a saved model missing only after a successful check, without opening its dropdown", () => {
    const onChange = vi.fn();
    const onWatchModels = vi.fn(() => () => {});
    const panel = (modelStatus: "idle" | "loading" | "error" | "ready", models: string[]) => (
      <ClaudeModelSettingsPanel
        settings={{ ...DEFAULT_CLAUDE_MODEL_SETTINGS, main: "gemini-4-neon", opus: "gpt-6.2-astra" }}
        models={models}
        modelStatus={modelStatus}
        onWatchModels={onWatchModels}
        changed={false}
        disabled={false}
        onChange={onChange}
      />
    );
    const { rerender } = render(panel("idle", []));
    const main = screen.getByRole("combobox", { name: "选择 Claude Code 主模型" });
    const opus = screen.getByRole("combobox", { name: "选择 Opus 模型" });
    for (const state of ["idle", "loading", "error"] as const) {
      rerender(panel(state, []));
      expect(main).toHaveValue("gemini-4-neon");
      expect(opus).toHaveValue("gpt-6.2-astra");
      expect(screen.queryByText("当前未发现可用模型。")).not.toBeInTheDocument();
    }
    // A local policy can load successfully even when its platform model list did not.
    const localOnly = { status: "ready", platformSyncAvailable: false } as const;
    for (const incomplete of [
      claudeModelListStatus(localOnly, false, false),
      claudeModelListStatus({ ...localOnly, localModelReadinessPending: true }, false),
    ]) {
      rerender(panel(incomplete, []));
      expect(main).toHaveValue("gemini-4-neon");
      expect(incomplete).toBe("loading");
    }
    for (const policy of [localOnly, { status: "ready", syncError: "offline" } as const]) {
      rerender(panel(claudeModelListStatus(policy, true), ["local-model"]));
      expect(main).toHaveValue("gemini-4-neon");
      expect(opus).toHaveValue("gpt-6.2-astra");
      expect(screen.getByText("暂时无法确认完整的模型列表，已保留当前选择。")).toBeInTheDocument();
    }
    rerender(panel(claudeModelListStatus(localOnly, false), []));
    expect(main).toHaveValue("gemini-4-neon（当前不可用）");
    expect(screen.getByText("当前未发现可用模型。")).toBeInTheDocument();
    rerender(panel("ready", ["Gemini-4-Neon"]));
    expect(main).toHaveValue("Gemini-4-Neon");
    expect(opus).toHaveValue("gpt-6.2-astra（当前不可用）");
    expect(onWatchModels).toHaveBeenCalledOnce();
    expect(onChange).not.toHaveBeenCalled();
  });

  test("filters desktop models without overwriting a mapping on refresh, blur, or Escape", async () => {
    const user = userEvent.setup();
    const onChange = vi.fn();
    const onEscape = vi.fn();
    const settings = { ...DEFAULT_CLAUDE_MODEL_SETTINGS, main: "old-model" };
    const panel = (models: string[]) => (
      <div onKeyDown={(event) => { if (event.key === "Escape") onEscape(); }}>
        <ClaudeModelSettingsPanel desktop settings={settings} models={models}
          onWatchModels={() => () => {}} modelStatus="ready" changed={false}
          disabled={false} onChange={onChange} />
      </div>
    );
    const { rerender } = render(panel(["other"]));
    expect(screen.getAllByRole("combobox")).toHaveLength(5);
    expect(screen.getByText("Main")).toBeInTheDocument();
    expect(screen.getByText(/「不映射」.*更贵/)).toBeInTheDocument();
    const main = screen.getByRole("combobox", { name: "选择 Claude Desktop 主模型" });
    await user.click(main);
    expect(main).toHaveAttribute("placeholder", "搜索模型");
    expect(screen.getByRole("option", { name: "old-model（当前不可用）" })).toBeDisabled();
    await user.keyboard("old{Enter}");
    expect(onChange).not.toHaveBeenCalled();
    await user.clear(main);
    await user.keyboard("NEON{Enter}");
    expect(screen.getByRole("status")).toHaveTextContent("没有匹配的模型");
    rerender(panel(["other", "gemini-4-neon-fast", "Gemini-4-Neon"]));
    expect(main).toHaveValue("NEON");
    expect(screen.getAllByRole("option")).toHaveLength(2);
    await user.keyboard("{Escape}");
    expect(onEscape).not.toHaveBeenCalled();
    expect(main).toHaveValue("old-model（当前不可用）");
    expect(screen.queryByRole("listbox")).toBeNull();
    await user.click(main);
    await user.keyboard("other{Tab}");
    expect(main).toHaveValue("old-model（当前不可用）");
    expect(onChange).not.toHaveBeenCalled();
    await user.type(main, "gemini-4-neon{Enter}");
    expect(onChange).toHaveBeenLastCalledWith({ ...settings, main: "Gemini-4-Neon" });
    await user.type(main, "NeOn");
    await user.click(screen.getByRole("option", { name: "gemini-4-neon-fast" }));
    expect(onChange).toHaveBeenLastCalledWith({ ...settings, main: "gemini-4-neon-fast" });
    await user.click(main);
    await user.click(screen.getByRole("option", { name: "不映射" }));
    expect(onChange).toHaveBeenLastCalledWith(DEFAULT_CLAUDE_MODEL_SETTINGS);
  });

  test("keeps focus while filtering a role and confirms only an enabled model after IME composition", async () => {
    const user = userEvent.setup();
    const onChange = vi.fn();
    render(<ClaudeModelSettingsPanel settings={DEFAULT_CLAUDE_MODEL_SETTINGS}
      models={["other", "gemini-4-carbon", "Gemini-4-Neon"]}
      onWatchModels={() => () => {}} modelStatus="ready" changed={false} disabled={false} onChange={onChange} />);
    const opus = screen.getByRole("combobox", { name: "选择 Opus 模型" });
    await user.type(opus, "mini-4{ArrowDown}");
    expect(opus).toHaveFocus();
    expect(opus).toHaveAttribute("aria-activedescendant", screen.getByRole("option", { name: "Gemini-4-Neon" }).id);
    fireEvent.keyDown(opus, { key: "Enter", isComposing: true });
    expect(onChange).not.toHaveBeenCalled();
    await user.keyboard("{Enter}");
    expect(onChange).toHaveBeenCalledWith({ ...DEFAULT_CLAUDE_MODEL_SETTINGS, opus: "Gemini-4-Neon" });
    expect(screen.queryByRole("listbox")).toBeNull();
  });

  test("edits the main model and each role independently", async () => {
    const user = userEvent.setup();
    const onWatchModels = () => () => {};
    function Panel() {
      const [settings, setSettings] = useState(DEFAULT_CLAUDE_MODEL_SETTINGS);
      return (
        <ClaudeModelSettingsPanel
          settings={settings}
          models={["gemini-4-neon", "gemini-4-carbon", "claude-fable-5-2"]}
          onWatchModels={onWatchModels}
          modelStatus="ready"
          changed={!claudeModelSettingsEqual(settings, DEFAULT_CLAUDE_MODEL_SETTINGS)}
          disabled={false}
          onChange={setSettings}
        />
      );
    }
    render(<Panel />);
    expect(screen.getAllByRole("combobox")).toHaveLength(5);
    expect(screen.getByText(/「不指定」.*更贵/)).toBeInTheDocument();
    const main = screen.getByRole("combobox", { name: "选择 Claude Code 主模型" });
    const opus = screen.getByRole("combobox", { name: "选择 Opus 模型" });
    const fable = screen.getByRole("combobox", { name: "选择 Fable 模型" });
    const sonnet = screen.getByRole("combobox", { name: "选择 Sonnet 模型" });
    const haiku = screen.getByRole("combobox", { name: "选择 Haiku 模型" });
    const choose = async (field: HTMLElement, name: string) => {
      await user.click(field);
      await user.click(screen.getByRole("option", { name }));
    };

    await choose(fable, "claude-fable-5-2");
    expect(screen.getByText("待配置")).toBeInTheDocument();
    expect(main).toHaveValue("不指定");
    await choose(fable, "不指定");
    expect(screen.queryByText("待配置")).toBeNull();
    await choose(main, "gemini-4-neon");
    for (const role of [opus, fable, sonnet, haiku]) expect(role).toHaveValue("不指定");
    await choose(sonnet, "gemini-4-neon");
    await choose(fable, "claude-fable-5-2");
    await choose(main, "gemini-4-carbon");
    expect(sonnet).toHaveValue("gemini-4-neon");
    expect(fable).toHaveValue("claude-fable-5-2");
    expect(opus).toHaveValue("不指定");
    expect(haiku).toHaveValue("不指定");
    await choose(main, "不指定");
    expect(sonnet).toHaveValue("gemini-4-neon");
    await choose(sonnet, "不指定");
    expect(sonnet).toHaveValue("不指定");
  });

  test("reads missing and legacy follow-main roles as unspecified and keeps explicit model IDs", () => {
    expect(normalizeClaudeModelSettings({
      main: "gemini-4-neon",
      opus: "__const_follow_main__",
      sonnet: "gemini-4-neon",
    })).toEqual({ main: "gemini-4-neon", opus: "", fable: "", sonnet: "gemini-4-neon", haiku: "" });
    expect(normalizeClaudeModelSettings({ fable: " gemini-4-carbon " }).fable).toBe("gemini-4-carbon");
  });

  test("keeps model choices as a draft for the shared Configure action", () => {
    const stopWatching = vi.fn();
    const onWatchModels = vi.fn(() => stopWatching);
    const { unmount } = render(
      <ClaudeModelSettingsPanel
        onWatchModels={onWatchModels}
        settings={{
          main: "gpt-5.6-sol",
          opus: "gpt-5.6-sol",
          fable: "gpt-5.6-sol",
          sonnet: "gpt-5.6-sol",
          haiku: "gpt-5.6-sol",
        }}
        models={["gpt-5.6-sol"]}
        modelStatus="ready"
        changed
        disabled={false}
        onChange={vi.fn()}
      />,
    );

    expect(screen.getByText("待配置")).toBeInTheDocument();
    expect(screen.queryByText(/更贵/)).toBeNull();
    expect(screen.queryByRole("button", { name: "应用并重启 Claude Code" })).toBeNull();
    expect(onWatchModels).toHaveBeenCalledOnce();
    unmount();
    expect(stopWatching).toHaveBeenCalledOnce();
  });
});

describe("VsCodeExtensionLinkage", () => {
  test("refreshes dependencies only when the detail panel opens, not on status rerenders", () => {
    const onRefresh = vi.fn();
    const content = (checking: boolean) => (
      <ToolDockMenuProvider>
        <QuickCard
          id="vscode"
          title="VS Code"
          icon={null}
          fallback={Circle}
          tone="#111827"
          actionLabel="配置"
          onAction={vi.fn()}
          panels={[{ id: "details", label: "更多", content: (
            <VsCodeExtensionLinkage checking={checking} onRefresh={() => onRefresh()} />
          ) }]}
        />
        <HiddenToolMenu cards={[]} onShow={vi.fn()} onResetOrder={vi.fn()} />
      </ToolDockMenuProvider>
    );
    const { rerender } = render(content(false));
    fireEvent.click(screen.getByRole("button", { name: "显示更多工具" }));
    expect(onRefresh).not.toHaveBeenCalled();
    fireEvent.contextMenu(screen.getByRole("button", { name: "VS Code" }), { button: 2 });
    expect(onRefresh).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "VS Code 更多" }));
    expect(onRefresh).toHaveBeenCalledTimes(1);
    rerender(content(true));
    rerender(content(false));
    expect(onRefresh).toHaveBeenCalledTimes(1);
    fireEvent.pointerDown(document.body);
    fireEvent.contextMenu(screen.getByRole("button", { name: "VS Code" }), { button: 2 });
    fireEvent.click(screen.getByRole("button", { name: "VS Code 更多" }));
    expect(onRefresh).toHaveBeenCalledTimes(2);
  });
});

describe("ModelInput", () => {
  test("hides context hints in labels without changing wire IDs or priced variants", () => {
    const onChange = vi.fn();
    const models = [
      "gpt-5.6-luna",
      "qwen/qwen3.8-27b",
      "anthropic/vendor/model:free",
      "anthropic/claude-sonnet-5[1m]",
    ];
    render(<ModelInput value={models[1]} models={models} onChange={onChange} />);

    const select = screen.getByRole("combobox");
    expect(select).toHaveDisplayValue("qwen3.8-27b");
    expect(select).toHaveValue("qwen/qwen3.8-27b");
    expect(screen.getAllByRole("option").map((option) => option.textContent)).toEqual([
      "claude-sonnet-5", "gpt-5.6-luna", "model:free", "qwen3.8-27b",
    ]);
    expect(screen.getAllByRole("option").map((option) => (option as HTMLOptionElement).value)).toEqual([models[3], models[0], models[2], models[1]]);

    fireEvent.change(select, { target: { value: models[2] } });
    expect(onChange).toHaveBeenCalledWith("anthropic/vendor/model:free");
  });

  test("keeps the first short-name source and updates a colliding saved selection", () => {
    const models = ["model", "vendor-a/model", "gateway/vendor-b/Model", "vendor-a/model:free"];
    const onChange = vi.fn();
    render(<ModelInput value={models[1]} models={models} onChange={onChange} />);

    expect(screen.getAllByRole("option").map((option) => option.textContent)).toEqual([
      "model", "model:free",
    ]);
    expect(screen.getByRole("combobox")).toHaveValue("model");
    expect(onChange).toHaveBeenCalledWith("model");
    fireEvent.change(screen.getByRole("combobox"), { target: { value: models[3] } });
    expect(onChange).toHaveBeenCalledWith("vendor-a/model:free");
  });

  test("uses the first refreshed full name for a colliding missing selection", () => {
    const onChange = vi.fn();
    render(<ModelInput value="old/model" models={["new/model"]} onChange={onChange} />);

    expect(screen.getByRole("combobox")).toHaveValue("new/model");
    expect(screen.getByRole("combobox")).toHaveDisplayValue("model");
    expect(screen.getAllByRole("option").map((option) => option.textContent)).toEqual([
      "model",
    ]);
    expect(onChange).toHaveBeenCalledWith("new/model");
  });

  test("keeps manual entry unchanged when no model list is available", () => {
    const onChange = vi.fn();
    render(<ModelInput value="vendor/model" models={[]} onChange={onChange} />);

    const input = screen.getByRole("textbox");
    expect(input).toHaveValue("vendor/model");
    fireEvent.change(input, { target: { value: "other/model" } });
    expect(onChange).toHaveBeenCalledWith("other/model");
  });

  test("keeps the native model menu on the shared select styling path", () => {
    const onChange = vi.fn();
    const { container } = render(
      <ModelInput
        value="gpt-5.6-sol"
        models={["gpt-5.6-sol", "gpt-5.6-terra"]}
        onChange={onChange}
      />,
    );

    const select = screen.getByRole("combobox");
    expect(select).toHaveClass("model-input-select");
    expect(select.closest(".model-input-select-shell")).toBeNull();
    expect(container.querySelector(".model-input-select-shell")).toBeNull();

    fireEvent.change(select, { target: { value: "gpt-5.6-terra" } });
    expect(onChange).toHaveBeenCalledWith("gpt-5.6-terra");
  });
});

describe("BlockingConfirmDialog", () => {
  test("keeps backdrop clicks inert and maps Escape to the cancel path", () => {
    const onResolve = vi.fn();
    render(
      <BlockingConfirmDialog
        dialog={{ title: "取消 Hermes 配置？", message: "请确认下一步。", confirmText: "取消配置" }}
        onResolve={onResolve}
      />,
    );

    const dialog = screen.getByRole("dialog", { name: "取消 Hermes 配置？" });
    expect(screen.getByRole("button", { name: "取消配置" })).toHaveClass("primary");
    expect(dialog).toHaveAttribute("data-backdrop-dismissible", "false");
    fireEvent.click(dialog);
    expect(onResolve).not.toHaveBeenCalled();

    fireEvent.keyDown(document, { key: "Escape" });
    expect(onResolve).toHaveBeenCalledWith(false);
  });

  test("renders notice results with one acknowledgement action", () => {
    const onResolve = vi.fn();
    render(
      <BlockingConfirmDialog
        dialog={{
          title: "取消配置完成",
          message: "已恢复配置。\n\n请重新启动工具。",
          confirmText: "我知道了",
          mode: "notice",
        }}
        onResolve={onResolve}
      />,
    );

    expect(screen.queryByRole("button", { name: "取消" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "我知道了" }));
    expect(onResolve).toHaveBeenCalledWith(true);
  });

  test("renders an optional notice hint separately from the main message", () => {
    render(
      <BlockingConfirmDialog
        dialog={{
          title: "OpenCode 已配置并启动",
          message: "以后可以直接打开 OpenCode。",
          hint: "使用工具时请保持 CONST API 运行。",
          confirmText: "我知道了",
          mode: "notice",
        }}
        onResolve={vi.fn()}
      />,
    );

    expect(screen.getByText("使用工具时请保持 CONST API 运行。"))
      .toHaveClass("confirm-modal-hint");
  });
});

describe("QuickCard", () => {
  test.each(["jcode", "prime-agent", "continue", "openclaude", "droid", "kilo-code", "omp", "crush"] as const)(
    "uses a standalone vector mark for %s without a raster or background tile",
    async (icon) => {
      const asset = await import(`../assets/tool-icons/${icon}.svg`);
      const source = await import(`../assets/tool-icons/${icon}.svg?raw`);
      expect(customBrandIconUrl(icon)).toBe(asset.default);

      const svg = new DOMParser().parseFromString(source.default, "image/svg+xml");
      expect(svg.querySelector("parsererror, image")).toBeNull();
      const [, , width, height] = svg.documentElement.getAttribute("viewBox")!.split(/\s+/);
      expect(svg.querySelector(`rect[width="${width}"][height="${height}"], rect[width="100%"][height="100%"]`)).toBeNull();
    },
  );

  test("renders the MiniMax mascot as a color vector without an opaque tile", () => {
    const svg = new DOMParser().parseFromString(miniMaxCodeIconSource, "image/svg+xml");
    expect(svg.querySelector("parsererror, image")).toBeNull();
    expect(svg.querySelector("radialGradient")).not.toBeNull();
    for (const layer of svg.querySelectorAll("rect")) {
      expect(layer.closest("[clip-path]")).not.toBeNull();
    }
  });

  test("keeps Kimi artwork vector-only so dark mode has no white raster matte", () => {
    expect(kimiIconSource).not.toMatch(/<image\b|data:image|<clipPath\b/);
    expect(kimiIconSource).toContain("<radialGradient");
  });

  test.each([
    ["mimocode", "mimocode", mimoCodeIconUrl],
    ["minimax-code", "minimax-code", miniMaxCodeIconUrl],
    ["kimicode", "kimi", kimiIconUrl],
  ] as const)("uses the Windows desktop artwork for %s", (id, customIcon, assetUrl) => {
    const { container } = render(<ToolDockMenuProvider><QuickCard
      id={id} title={id} icon={null} customIcon={customIcon}
      fallback={Circle} tone="#2787f5" actionLabel="配置" onAction={vi.fn()}
    /></ToolDockMenuProvider>);
    expect(container.querySelector(".brand-badge img")?.getAttribute("src")).toBe(assetUrl);
  });

  test("uses a native tooltip for the tool explanation", () => {
    render(<ToolDockMenuProvider><QuickCard
      id="tip-tool"
      title="Tip Tool"
      description="A short explanation of what this tool does."
      icon={null}
      fallback={Circle}
      tone="#111827"
      actionLabel="Configure"
      onAction={vi.fn()}
    /></ToolDockMenuProvider>);

    expect(screen.getByRole("button", { name: "Tip Tool" })).toHaveAttribute(
      "title",
      "A short explanation of what this tool does.",
    );
  });

  test.each([
    ["copilot", "GitHub Copilot CLI", "copilot", "CLI"],
    ["trae-cn", "TRAE CN", "trae", "CN"],
    ["workbuddy-ai", "WorkBuddy AI", "workbuddy", "AI"],
  ] as const)("places the %s edition badge in the logo layer", (id, title, customIcon, badge) => {
    const { container } = render(<ToolDockMenuProvider><QuickCard
      id={id} title={title} icon={null} customIcon={customIcon}
      badge={badge} fallback={Circle} tone="#171717" actionLabel="配置"
      onAction={vi.fn()}
    /></ToolDockMenuProvider>);
    expect(container.querySelector(".tool-dock-button .brand-badge .tool-edition-badge")).toHaveTextContent(badge);
    expect(container.querySelector(".tool-dock-icon-wrap > .tool-edition-badge")).toBeNull();
    expect(container.querySelector(".brand-badge img")?.getAttribute("src")).toBe(customBrandIconUrl(customIcon));
    expect(customBrandIconUrl("trae-work")).toBe(customBrandIconUrl("trae"));
  });

  test("hides cancel configuration when the caller provides no removal action", () => {
    const onConfigure = vi.fn();
    render(<ToolDockMenuProvider><QuickCard
      id="test-tool" title="Test Tool" icon={null} fallback={Circle}
      tone="#111827" actionLabel="配置" statusText="需写入配置"
      onAction={vi.fn()} onConfigure={onConfigure} onLocate={vi.fn()}
    /></ToolDockMenuProvider>);
    fireEvent.contextMenu(screen.getByRole("button", { name: "Test Tool" }));
    expect(screen.queryByRole("button", { name: "取消配置" })).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "配置" }));
    expect(onConfigure).toHaveBeenCalledOnce();
  });

  test("shows the green marker only for an already configured tool", () => {
    render(
      <ToolDockMenuProvider>
        <>
          <QuickCard
            id="configured-tool"
            title="Configured Tool"
            icon={null}
            fallback={Circle}
            tone="#111827"
            configured
            actionLabel="Configure"
            onAction={vi.fn()}
          />
          <QuickCard
            id="unconfigured-tool"
            title="Unconfigured Tool"
            icon={null}
            fallback={Circle}
            tone="#111827"
            actionLabel="Configure"
            onAction={vi.fn()}
          />
        </>
      </ToolDockMenuProvider>,
    );

    const configuredCard = screen.getByRole("button", { name: "Configured Tool" }).closest(".tool-dock");
    const unconfiguredCard = screen.getByRole("button", { name: "Unconfigured Tool" }).closest(".tool-dock");
    expect(configuredCard?.querySelector(".tool-dock-configured-dot")).toBeInTheDocument();
    expect(configuredCard?.querySelector(".tool-dock-hover-name-label")).toHaveTextContent("Configured Tool");
    expect(unconfiguredCard?.querySelector(".tool-dock-configured-dot")).toBeNull();
    expect(unconfiguredCard?.querySelector(".tool-dock-hover-name-label")).toHaveTextContent("Unconfigured Tool");
  });

  test("does not claim a colored status before the first config check completes", () => {
    const { container } = render(
      <ToolDockMenuProvider>
        <QuickCard
          id="codex-checking"
          title="Codex"
          icon={null}
          fallback={Circle}
          tone="#111827"
          statusText="检查中"
          statusTone="unknown"
          actionLabel="配置"
          onAction={vi.fn()}
          onConfigure={vi.fn()}
          onRemoveConfig={vi.fn()}
          onLocate={vi.fn()}
        />
      </ToolDockMenuProvider>,
    );

    expect(screen.getByRole("button", { name: "Codex" })).toBeInTheDocument();
    expect(container.querySelector(".tool-dock-status")).toBeNull();
  });

  test("keeps the app-owned tool menu under the packaged WebView guard", () => {
    const uninstallGuard = installWebviewShortcutGuard(window);
    try {
      render(
        <ToolDockMenuProvider>
          <QuickCard
            id="guarded-tool"
            title="Guarded Tool"
            icon={null}
            fallback={Circle}
            tone="#111827"
            statusText="Needs setup"
            statusTone="missing"
            actionLabel="Configure"
            onAction={vi.fn()}
            onConfigure={vi.fn()}
          />
        </ToolDockMenuProvider>,
      );

      const tool = screen.getByRole("button", { name: "Guarded Tool" });
      const nativeMenuAllowed = fireEvent.contextMenu(tool, { button: 2 });

      expect(nativeMenuAllowed).toBe(false);
      expect(screen.getByRole("button", { name: "Configure" })).toBeInTheDocument();
    } finally {
      uninstallGuard();
    }
  });

  test("launches from a tool logo click and opens its menu from the context gesture", () => {
    const onAction = vi.fn();
    const onConfigure = vi.fn();
    const onHide = vi.fn();
    const onLocate = vi.fn();
    const { container } = render(
      <ToolDockMenuProvider>
        <QuickCard
          id="codex"
          title="Codex"
          description="OpenAI Codex，兼容新版 ChatGPT 与旧版 Codex 桌面应用"
          icon={null}
          fallback={Circle}
          tone="#111827"
          statusText="需写入配置"
          statusTone="missing"
          actionLabel="配置"
          onAction={onAction}
          onConfigure={onConfigure}
          onRemoveConfig={vi.fn()}
          onLocate={onLocate}
          onHide={onHide}
        />
      </ToolDockMenuProvider>,
    );

    const logo = screen.getByRole("button", { name: "Codex" });
    const reservedStatusArea = container.querySelector(".tool-dock-status-text");
    expect(reservedStatusArea).toBeInTheDocument();
    expect(reservedStatusArea?.querySelector(".tool-dock-hover-name")).toHaveTextContent("Codex");
    expect(reservedStatusArea).toHaveAttribute("aria-hidden", "true");
    expect(screen.queryByText("需写入配置")).toBeNull();
    expect(document.querySelector(".tool-dock-status")).toBeNull();
    expect(logo).toHaveAttribute("title", "OpenAI Codex，兼容新版 ChatGPT 与旧版 Codex 桌面应用");
    fireEvent.pointerEnter(reservedStatusArea as Element);
    expect(container.querySelector(".quick-card-menu-panel")).toBeNull();
    fireEvent.click(logo);

    expect(onAction).toHaveBeenCalledTimes(1);
    expect(container.querySelector(".quick-card-menu-panel")).toBeNull();
    fireEvent.contextMenu(logo, { button: 2 });

    expect(onAction).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("button", { name: "启动" })).toBeNull();
    expect(screen.getAllByText("Codex").find((element) => element.tagName === "STRONG"))
      .toHaveAttribute("title", "OpenAI Codex，兼容新版 ChatGPT 与旧版 Codex 桌面应用");
    expect(screen.queryByText("OpenAI 桌面应用")).toBeNull();
    const configure = screen.getByRole("button", { name: "配置" });
    expect(configure.querySelector("svg")).toBeNull();
    expect(screen.queryByRole("button", { name: "仅配置" })).not.toBeInTheDocument();
    expect(onConfigure).not.toHaveBeenCalled();
    const configureAction = container.querySelector(".primary-menu-action");
    expect(configureAction).toBeInTheDocument();
    expect(configureAction?.querySelector(".tool-dock-menu-status-dot")).toBeNull();
    expect(container.querySelector(".tool-dock-menu-title-status.missing")).toBeInTheDocument();
    fireEvent.click(configureAction as Element);
    expect(onConfigure).toHaveBeenCalledTimes(1);
    expect(onAction).toHaveBeenCalledTimes(1);

    fireEvent.contextMenu(logo, { button: 2 });
    const locate = screen.getByRole("button", { name: "定位程序" });
    const hide = screen.getByRole("button", { name: "隐藏工具" });
    expect(hide).toHaveAttribute("title", "隐藏工具");
    expect(hide.closest(".tool-dock-menu-header")).toBeInTheDocument();
    expect(hide).not.toHaveTextContent("隐藏");
    fireEvent.click(locate);
    expect(onLocate).toHaveBeenCalledTimes(1);
    expect(onHide).not.toHaveBeenCalled();
    fireEvent.contextMenu(logo, { button: 2 });
    fireEvent.click(screen.getByRole("button", { name: "隐藏工具" }));
    expect(onHide).toHaveBeenCalledTimes(1);
    expect(onLocate).toHaveBeenCalledTimes(1);
  });

  test("keeps the active tool or add menu stable while the pointer crosses other icons", () => {
    render(
      <ToolDockMenuProvider>
        {["Codex", "Claude"].map((title) => (
          <QuickCard
            key={title}
            id={title}
            title={title}
            icon={null}
            fallback={Circle}
            tone="#111827"
            actionLabel="Configure"
            onAction={vi.fn()}
            panels={[{ id: "details", label: "More", content: <span>{title} settings</span> }]}
          />
        ))}
        <HiddenToolMenu cards={[]} onShow={vi.fn()} onResetOrder={vi.fn()} />
      </ToolDockMenuProvider>,
    );

    const codex = screen.getByRole("button", { name: "Codex" });
    const claude = screen.getByRole("button", { name: "Claude" });
    const add = screen.getByRole("button", { name: "显示更多工具" });
    fireEvent.contextMenu(claude, { button: 2 });
    fireEvent.click(screen.getByRole("button", { name: "Claude More" }));

    for (const otherIcon of [codex, add]) {
      fireEvent.pointerEnter(otherIcon);
      fireEvent.pointerLeave(otherIcon);
      expect(claude).toHaveAttribute("aria-expanded", "true");
      expect(otherIcon).toHaveAttribute("aria-expanded", "false");
      expect(screen.getByText("Claude settings")).toBeInTheDocument();
    }

    fireEvent.contextMenu(codex, { button: 2 });
    expect(codex).toHaveAttribute("aria-expanded", "true");
    expect(claude).toHaveAttribute("aria-expanded", "false");
    fireEvent.click(add);
    fireEvent.pointerEnter(codex);
    expect(add).toHaveAttribute("aria-expanded", "true");
    expect(codex).toHaveAttribute("aria-expanded", "false");

    fireEvent.keyDown(document, { key: "Escape" });
    expect(add).toHaveAttribute("aria-expanded", "false");
    fireEvent.contextMenu(claude, { button: 2 });
    fireEvent.pointerDown(document.body);
    expect(claude).toHaveAttribute("aria-expanded", "false");
  });

  test("opens the tool menu after a long press without launching", () => {
    vi.useFakeTimers();
    try {
      const onAction = vi.fn();
      const { container } = render(
        <ToolDockMenuProvider>
          <QuickCard
            id="hermes"
            title="Hermes"
            icon={null}
            fallback={Circle}
            tone="#111827"
            statusText="Ready"
            statusTone="ready"
            actionLabel="Configure"
            onAction={onAction}
            onConfigure={vi.fn()}
            onRemoveConfig={vi.fn()}
            onLocate={vi.fn()}
          />
        </ToolDockMenuProvider>,
      );

      const logo = screen.getByRole("button", { name: "Hermes" });
      fireEvent.pointerDown(logo, { button: 0, pointerId: 1, clientX: 12, clientY: 12 });
      act(() => vi.advanceTimersByTime(499));
      expect(container.querySelector(".quick-card-menu-panel")).toBeNull();

      act(() => vi.advanceTimersByTime(1));
      expect(container.querySelector(".quick-card-menu-panel")).toBeInTheDocument();
      fireEvent.pointerUp(logo, { button: 0, pointerId: 1, clientX: 12, clientY: 12 });
      fireEvent.click(logo);
      expect(onAction).not.toHaveBeenCalled();

      fireEvent.pointerDown(logo, { button: 0, pointerId: 2, clientX: 12, clientY: 12 });
      fireEvent.pointerUp(logo, { button: 0, pointerId: 2, clientX: 12, clientY: 12 });
      fireEvent.click(logo);
      expect(onAction).toHaveBeenCalledTimes(1);
    } finally {
      // Flush jsdom's pending focus/render work before restoring real timers.
      act(() => vi.runOnlyPendingTimers());
      vi.useRealTimers();
    }
  });

  test("keeps the parent tool menu open after a nested choice closes", () => {
    vi.useFakeTimers();
    try {
      const { container } = render(
        <ToolDockMenuProvider>
          <QuickCard
            id="vscode"
            title="VS Code"
            icon={null}
            fallback={Circle}
            tone="#111827"
            statusText="已配置"
            statusTone="ready"
            actionLabel="配置"
            onAction={vi.fn()}
            onConfigure={vi.fn()}
            onRemoveConfig={vi.fn()}
            onLocate={vi.fn()}
            panels={[{
              id: "tool-info",
              label: "更多",
              content: (
                <CompactChoiceMenu
                  ariaLabel="VS Code 接入协议"
                  value="responses"
                  options={[
                    { value: "responses", label: "Responses" },
                    { value: "chat", label: "Chat" },
                  ]}
                  onChange={vi.fn()}
                />
              ),
            }]}
          />
        </ToolDockMenuProvider>,
      );

      const dock = container.querySelector(".tool-dock") as Element;
      fireEvent.contextMenu(screen.getByRole("button", { name: "VS Code" }), { button: 2 });
      const more = screen.getByRole("button", { name: "VS Code 更多" });
      more.focus();
      fireEvent.click(more);

      expect(container.querySelector(".tool-dock-menu-title-status.ready")).toBeInTheDocument();
      expect(container.querySelector(".primary-menu-action .tool-dock-menu-status-dot")).toBeNull();
      expect(container.querySelector(".tool-dock-context-status")).toBeNull();
      expect(screen.queryByText("更多")).not.toBeInTheDocument();
      expect(more).not.toBeInTheDocument();
      expect(container.querySelector(".tool-dock-context-toggle")).toBeNull();
      expect(screen.getByRole("group", { name: "VS Code 更多" })).toHaveFocus();
      expect(container.querySelector(".tool-dock-context-header")).toBeNull();
      expect(container.querySelector(".quick-card-status")).toBeNull();

      fireEvent.click(screen.getByRole("button", { name: "VS Code 接入协议" }));

      const chatOption = screen.getByRole("option", { name: "Chat" });
      fireEvent.pointerDown(chatOption);
      fireEvent.click(chatOption);
      fireEvent.pointerLeave(dock);
      vi.advanceTimersByTime(400);

      expect(screen.queryByRole("listbox")).toBeNull();
      expect(screen.getByRole("button", { name: "配置" })).toBeInTheDocument();
      expect(screen.queryByRole("button", { name: "启动" })).toBeNull();

      fireEvent.pointerDown(document.body);
      expect(screen.queryByRole("button", { name: "配置" })).toBeNull();

      fireEvent.contextMenu(screen.getByRole("button", { name: "VS Code" }), { button: 2 });
      expect(container.querySelector(".tool-dock-context")).toBeNull();
      expect(screen.getByRole("button", { name: "VS Code 更多" })).toBeInTheDocument();
    } finally {
      act(() => vi.runOnlyPendingTimers());
      vi.useRealTimers();
    }
  });

  test("clamps regular and expanded menus with the shared content-boundary placement", async () => {
    const originalInnerWidth = Object.getOwnPropertyDescriptor(window, "innerWidth");
    Object.defineProperty(window, "innerWidth", {
      configurable: true,
      value: 502,
    });
    const rect = (left: number, right: number): DOMRect => ({
      bottom: 80,
      height: 80,
      left,
      right,
      top: 0,
      width: right - left,
      x: left,
      y: 0,
      toJSON: () => ({}),
    });

    try {
      const { container } = render(
        <main>
          <ToolDockMenuProvider>
            <QuickCard
              id="raven-placement"
              title="Raven"
              description="Raven agent"
              icon={null}
              fallback={Circle}
              tone="#0153e5"
              actionLabel="配置"
              onAction={vi.fn()}
              panels={[{
                id: "details",
                label: "更多",
                content: <div>Raven details</div>,
              }]}
            />
          </ToolDockMenuProvider>
        </main>,
      );

      const main = container.querySelector("main") as HTMLElement;
      const dock = container.querySelector(".tool-dock") as HTMLDivElement;
      const toolButton = screen.getByRole("button", { name: "Raven" });
      vi.spyOn(main, "getBoundingClientRect").mockReturnValue(rect(150, 502));
      vi.spyOn(dock, "getBoundingClientRect").mockReturnValue(rect(372, 436));
      vi.spyOn(toolButton, "getBoundingClientRect").mockReturnValue(rect(380, 428));

      fireEvent.contextMenu(toolButton, { button: 2 });
      const menu = container.querySelector("#raven-placement-tool-menu") as HTMLDivElement;
      expect(menu).toHaveStyle({ left: "-54px", width: "172px" });

      fireEvent.click(screen.getByRole("button", { name: "Raven 更多" }));
      await waitFor(() => expect(menu).toHaveStyle({ left: "-182px", width: "300px" }));
    } finally {
      if (originalInnerWidth) {
        Object.defineProperty(window, "innerWidth", originalInnerWidth);
      }
    }
  });

  test.each([
    ["copilot", "GitHub Copilot CLI", "CLI"],
    ["trae-cn", "TRAE CN", "CN"],
    ["workbuddy-ai", "WorkBuddy AI", "AI"],
  ] as const)("restores hidden %s without repeating its edition badge", (tool, title, badge) => {
    const onShow = vi.fn();
    render(
      <ToolDockMenuProvider>
        <HiddenToolMenu
          cards={[{
            tool,
            title,
            description: "A short explanation of this hidden tool.",
            badge,
            icon: null,
            fallback: Circle,
            tone: "#0153e5",
          }]}
          onShow={onShow}
          onResetOrder={vi.fn()}
        />
      </ToolDockMenuProvider>,
    );

    fireEvent.click(screen.getByRole("button", { name: "显示更多工具" }));
    expect(screen.getByRole("searchbox", { name: "搜索隐藏的工具" })).toHaveAttribute(
      "placeholder",
      "搜索隐藏的工具",
    );
    const item = screen.getByRole("menuitem", { name: `显示 ${title}` });
    expect(item.textContent).toBe(title);
    expect(item.querySelector("small")).toBeNull();
    expect(item).toHaveAttribute("title");
    fireEvent.click(item);

    expect(onShow).toHaveBeenCalledWith(tool);
    expect(screen.queryByRole("menu")).toBeNull();
  });

  test("filters hidden tools by title, tool id or CLI alias and keeps order recovery available", () => {
    const onShow = vi.fn();
    const onResetOrder = vi.fn();
    render(
      <ToolDockMenuProvider>
        <HiddenToolMenu
          cards={[
            { tool: "raven", title: "Raven", icon: null, fallback: Circle, tone: "#0153e5" },
            { ...TOOL_CATALOG.opencode, icon: null, fallback: Circle, tone: "#0153e5" },
            { tool: "kimicode", title: "Kimi Code", icon: null, fallback: Circle, tone: "#0153e5" },
          ]}
          onShow={onShow}
          onResetOrder={onResetOrder}
        />
      </ToolDockMenuProvider>,
    );

    fireEvent.click(screen.getByRole("button", { name: "显示更多工具" }));
    const search = screen.getByRole("searchbox", { name: "搜索隐藏的工具" });
    fireEvent.change(search, { target: { value: "OpenCode2" } });
    expect(screen.getByRole("menuitem", { name: "显示 OpenCode" })).toBeInTheDocument();
    fireEvent.change(search, { target: { value: "kimicode" } });
    expect(screen.queryByRole("menuitem", { name: "显示 Raven" })).toBeNull();
    const kimi = screen.getByRole("menuitem", { name: "显示 Kimi Code" });
    expect(kimi).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "清空搜索" }));
    expect(search).toHaveValue("");
    expect(screen.getByRole("menuitem", { name: "显示 Raven" })).toBeInTheDocument();
    fireEvent.change(search, { target: { value: "kimicode" } });
    fireEvent.click(kimi);
    expect(onShow).toHaveBeenCalledWith("kimicode");

    fireEvent.click(screen.getByRole("button", { name: "显示更多工具" }));
    fireEvent.change(screen.getByRole("searchbox", { name: "搜索隐藏的工具" }), {
      target: { value: "does-not-exist" },
    });
    expect(screen.getByRole("status")).toHaveTextContent("没有匹配的工具");
    fireEvent.click(screen.getByRole("menuitem", { name: "恢复默认顺序" }));
    expect(onResetOrder).toHaveBeenCalledTimes(1);
  });

  test("keeps add and default-order recovery available when no tools are hidden", () => {
    const onResetOrder = vi.fn();
    render(
      <ToolDockMenuProvider>
        <HiddenToolMenu
          cards={[]}
          onShow={vi.fn()}
          onResetOrder={onResetOrder}
        />
      </ToolDockMenuProvider>,
    );

    const addButton = screen.getByRole("button", { name: "显示更多工具" });
    expect(addButton).toBeEnabled();
    fireEvent.click(addButton);
    expect(screen.queryByRole("searchbox")).toBeNull();
    fireEvent.click(screen.getByRole("menuitem", { name: "恢复默认顺序" }));
    expect(onResetOrder).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("menu")).toBeNull();
  });

  test("keeps the wide add menu inside the main content at narrow window widths", async () => {
    const originalInnerWidth = Object.getOwnPropertyDescriptor(window, "innerWidth");
    let viewportWidth = 502;
    let mainRight = 502;
    Object.defineProperty(window, "innerWidth", {
      configurable: true,
      get: () => viewportWidth,
    });
    const rect = (left: number, right: number): DOMRect => ({
      bottom: 80,
      height: 80,
      left,
      right,
      top: 0,
      width: right - left,
      x: left,
      y: 0,
      toJSON: () => ({}),
    });

    try {
      const { container } = render(
        <main>
          <ToolDockMenuProvider>
            <HiddenToolMenu
              cards={[{
                tool: "raven",
                title: "Raven",
                icon: null,
                fallback: Circle,
                tone: "#0153e5",
              }]}
              onShow={vi.fn()}
              onResetOrder={vi.fn()}
            />
          </ToolDockMenuProvider>
        </main>,
      );

      const main = container.querySelector("main") as HTMLElement;
      const dock = container.querySelector(".tool-dock-add") as HTMLDivElement;
      const addButton = screen.getByRole("button", { name: "显示更多工具" });
      vi.spyOn(main, "getBoundingClientRect").mockImplementation(() => rect(150, mainRight));
      vi.spyOn(dock, "getBoundingClientRect").mockReturnValue(rect(268, 332));
      vi.spyOn(addButton, "getBoundingClientRect").mockReturnValue(rect(276, 324));

      fireEvent.click(addButton);
      const menu = screen.getByRole("menu") as HTMLDivElement;
      expect(menu).toHaveStyle({ left: "6px", width: "216px" });

      viewportWidth = 700;
      mainRight = 700;
      fireEvent(window, new Event("resize"));
      await waitFor(() => expect(menu).toHaveStyle({ left: "8px", width: "216px" }));
    } finally {
      if (originalInnerWidth) {
        Object.defineProperty(window, "innerWidth", originalInnerWidth);
      }
    }
  });

  test("keeps a long add menu inside the viewport and puts order recovery last", () => {
    const originalInnerHeight = Object.getOwnPropertyDescriptor(window, "innerHeight");
    Object.defineProperty(window, "innerHeight", {
      configurable: true,
      value: 160,
    });
    const rect = ({
      top,
      bottom,
      left,
      right,
    }: {
      top: number;
      bottom: number;
      left: number;
      right: number;
    }): DOMRect => ({
      top,
      bottom,
      left,
      right,
      height: bottom - top,
      width: right - left,
      x: left,
      y: top,
      toJSON: () => ({}),
    });

    try {
      const { container } = render(
        <ToolDockMenuProvider>
          <HiddenToolMenu
            cards={[{
              tool: "raven",
              title: "Raven",
              icon: null,
              fallback: Circle,
              tone: "#0153e5",
            }]}
            onShow={vi.fn()}
            onResetOrder={vi.fn()}
          />
        </ToolDockMenuProvider>,
      );

      const dock = container.querySelector(".tool-dock-add") as HTMLDivElement;
      const addButton = screen.getByRole("button", { name: "显示更多工具" });
      vi.spyOn(dock, "getBoundingClientRect").mockReturnValue(rect({
        top: 100,
        bottom: 148,
        left: 100,
        right: 164,
      }));
      vi.spyOn(addButton, "getBoundingClientRect").mockReturnValue(rect({
        top: 104,
        bottom: 144,
        left: 108,
        right: 156,
      }));

      fireEvent.click(addButton);
      const menu = screen.getByRole("menu");
      expect(menu).toHaveStyle({ top: "auto", bottom: "50px", maxHeight: "86px" });
      const menuItems = screen.getAllByRole("menuitem");
      expect(menuItems[menuItems.length - 1]).toHaveTextContent("恢复默认顺序");
    } finally {
      if (originalInnerHeight) {
        Object.defineProperty(window, "innerHeight", originalInnerHeight);
      }
    }
  });

  test("keeps the search header below the visible content boundary when opening above", () => {
    const originalInnerHeight = Object.getOwnPropertyDescriptor(window, "innerHeight");
    Object.defineProperty(window, "innerHeight", {
      configurable: true,
      value: 900,
    });
    const rect = ({
      top,
      bottom,
      left = 0,
      right = 0,
    }: {
      top: number;
      bottom: number;
      left?: number;
      right?: number;
    }): DOMRect => ({
      top,
      bottom,
      left,
      right,
      height: bottom - top,
      width: right - left,
      x: left,
      y: top,
      toJSON: () => ({}),
    });
    const hiddenTools = [
      "raven", "kimicode", "mimocode", "qwencode", "mistral-vibe", "open-interpreter",
      "anythingllm", "openscience", "open-design", "vibe-trading", "grok-build", "minimax-code",
    ] as const;

    try {
      const { container } = render(
        <main>
          <section>
            <ToolDockMenuProvider>
              <HiddenToolMenu
                cards={hiddenTools.map((tool) => ({
                  tool,
                  title: tool,
                  icon: null,
                  fallback: Circle,
                  tone: "#0153e5",
                }))}
                onShow={vi.fn()}
                onResetOrder={vi.fn()}
              />
            </ToolDockMenuProvider>
          </section>
        </main>,
      );

      const section = container.querySelector("main > section") as HTMLElement;
      const dock = container.querySelector(".tool-dock-add") as HTMLDivElement;
      const addButton = screen.getByRole("button", { name: "显示更多工具" });
      vi.spyOn(section, "getBoundingClientRect").mockReturnValue(rect({ top: 54, bottom: 900 }));
      vi.spyOn(dock, "getBoundingClientRect").mockReturnValue(rect({ top: 480, bottom: 528, left: 100, right: 164 }));
      vi.spyOn(addButton, "getBoundingClientRect").mockReturnValue(rect({ top: 484, bottom: 524, left: 108, right: 156 }));

      fireEvent.click(addButton);
      expect(screen.getByRole("menu")).toHaveStyle({ top: "auto", bottom: "50px", maxHeight: "424px" });
    } finally {
      if (originalInnerHeight) {
        Object.defineProperty(window, "innerHeight", originalInnerHeight);
      }
    }
  });

  test("opens the dock-end add menu from right click and long press", () => {
    vi.useFakeTimers();
    try {
      render(
        <ToolDockMenuProvider>
          <HiddenToolMenu
            cards={[{
              tool: "raven",
              title: "Raven",
              icon: null,
              fallback: Circle,
              tone: "#0153e5",
            }]}
            onShow={vi.fn()}
            onResetOrder={vi.fn()}
          />
        </ToolDockMenuProvider>,
      );

      const addButton = screen.getByRole("button", { name: "显示更多工具" });
      fireEvent.contextMenu(addButton, { button: 2 });
      expect(screen.getByRole("menu")).toBeInTheDocument();

      fireEvent.pointerDown(document.body);
      expect(screen.queryByRole("menu")).toBeNull();

      fireEvent.pointerDown(addButton, {
        button: 0,
        pointerId: 7,
        clientX: 20,
        clientY: 20,
      });
      act(() => vi.advanceTimersByTime(500));
      expect(screen.getByRole("menu")).toBeInTheDocument();

      fireEvent.click(addButton);
      expect(screen.getByRole("menu")).toBeInTheDocument();
    } finally {
      act(() => vi.runOnlyPendingTimers());
      vi.useRealTimers();
    }
  });

  test("reveals the icon with a bounded sector and shows operation text below it", () => {
    render(
      <ToolDockMenuProvider>
        <QuickCard
          id="codex-progress"
          title="Codex"
          icon={null}
          fallback={Circle}
          tone="#111827"
          statusText={"迁移会话\n12/48"}
          statusTone="pending"
          actionLabel="配置"
          busy
          disabled
          progress={0.25}
          onAction={vi.fn()}
          onConfigure={vi.fn()}
          onRemoveConfig={vi.fn()}
          onLocate={vi.fn()}
        />
      </ToolDockMenuProvider>,
    );

    const progress = screen.getByRole("progressbar", { name: /Codex 迁移会话\s+12\/48/ });
    expect(progress).toHaveAttribute("aria-valuenow", "25");
    expect(progress).toHaveClass("tool-dock-progress-reveal");
    expect(progress.tagName).toBe("svg");
    expect(progress).toHaveAttribute("viewBox", "0 0 48 48");
    const toolButton = screen.getByRole("button", { name: "Codex" });
    expect(toolButton).toHaveStyle("--tool-accent: #111827");
    expect(toolButton).toContainElement(progress);
    expect(progress.querySelector("mask rect")).toHaveAttribute("fill", "white");
    expect(progress.querySelector("mask rect")).toHaveAttribute("rx", "9");
    expect(progress.querySelector(".tool-dock-progress-sector"))
      .toHaveAttribute("stroke", "black");
    expect(progress.querySelector(".tool-dock-progress-sector"))
      .toHaveAttribute("stroke-dasharray", "0.25 0.75");
    expect(progress.querySelector(".tool-dock-progress-glass-rim"))
      .toHaveAttribute("rx", "8.25");
    expect(progress.querySelector(".tool-dock-progress-edge"))
      .toHaveStyle("transform: rotate(90deg)");
    const liveStatus = screen.getByLabelText(/迁移会话\s+12\/48/, { selector: "span" });
    expect(liveStatus).toHaveClass("tool-dock-status-copy");
    expect(liveStatus.closest(".tool-dock-status-text")).toHaveClass("is-live");
    expect(liveStatus.querySelector(".tool-dock-status-label")).toHaveTextContent("迁移会话");
    expect(liveStatus.querySelector(".tool-dock-status-count")).toHaveTextContent("12/48");
    expect(document.querySelector(".tool-dock-hover-name")).toBeNull();
    expect(document.querySelector(".tool-dock-center-spinner")).toBeNull();
    expect(document.querySelector(".tool-dock-progress-ring")).toBeNull();
  });
});

describe("CompactChoiceMenu", () => {
  test("uses an app-rendered popup and changes selection explicitly", () => {
    const onChange = vi.fn();
    render(
      <CompactChoiceMenu
        ariaLabel="本地 API 公开面"
        value="openai"
        options={[
          { value: "openai", label: "OpenAI" },
          { value: "anthropic", label: "Anthropic" },
          { value: "gemini", label: "Gemini" },
        ]}
        onChange={onChange}
      />,
    );

    const trigger = screen.getByRole("button", { name: "本地 API 公开面" });
    expect(document.querySelector("select")).toBeNull();
    fireEvent.click(trigger);
    expect(screen.getByRole("listbox", { name: "本地 API 公开面" })).toBeInTheDocument();
    fireEvent.click(screen.getByRole("option", { name: "Anthropic" }));

    expect(onChange).toHaveBeenCalledWith("anthropic");
    expect(screen.queryByRole("listbox")).toBeNull();
  });

  test("supports keyboard opening, navigation, and explicit dismissal", async () => {
    render(
      <CompactChoiceMenu
        ariaLabel="协议"
        value="responses"
        options={[
          { value: "responses", label: "Responses" },
          { value: "chat", label: "Chat" },
        ]}
        onChange={vi.fn()}
      />,
    );

    const trigger = screen.getByRole("button", { name: "协议" });
    fireEvent.keyDown(trigger, { key: "ArrowDown" });
    const firstOption = screen.getByRole("option", { name: "Responses" });
    fireEvent.keyDown(firstOption, { key: "ArrowDown" });
    fireEvent.keyDown(screen.getByRole("option", { name: "Chat" }), { key: "Escape" });

    expect(screen.queryByRole("listbox")).toBeNull();
    await waitFor(() => expect(trigger).toHaveFocus());
  });

  test("closes from an outside click even when a parent menu stops bubbling", () => {
    render(
      <div onPointerDown={(event) => event.stopPropagation()}>
        <CompactChoiceMenu
          ariaLabel="协议"
          value="responses"
          options={[
            { value: "responses", label: "Responses" },
            { value: "chat", label: "Chat" },
          ]}
          onChange={vi.fn()}
        />
        <div data-testid="parent-menu-blank">菜单空白区域</div>
      </div>,
    );

    fireEvent.click(screen.getByRole("button", { name: "协议" }));
    expect(screen.getByRole("listbox")).toBeInTheDocument();
    fireEvent.pointerDown(screen.getByTestId("parent-menu-blank"));

    expect(screen.queryByRole("listbox")).toBeNull();
  });
});
