import { act, renderHook, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import { useAppController } from "./appController";
import { emptyConfig } from "./appHelpers";
import { emptyAccountStatus } from "./account/accountTypes";
import { sourceDriverById, sourceDriverInitialChannelV5 } from "./sourceDrivers";
import type { ToolApplyResult } from "./appTypes";
import {
  TOOL_PROTOCOL_SELECTIONS_STORAGE_KEY,
  toolHasManagedConfig,
} from "./toolMenuPresentation";
import {
  CLAUDE_DESKTOP_MODEL_MAPPING_KEY,
  CLAUDE_MODEL_SETTINGS_KEY,
  DEFAULT_CLAUDE_MODEL_SETTINGS,
} from "./claudeModelSettings";
import { DEFAULT_VISIBLE_TOOL_IDS, type ToolCatalogId } from "./toolCatalog";
import { LEGACY_TOOL_VISIBILITY_STORAGE_KEY, TOOL_ORDER_STORAGE_KEY, TOOL_VISIBILITY_STORAGE_KEY } from "./toolVisibility";
import { i18n } from "./i18n";

function configStatus(tool: string, ready: boolean, details: Record<string, string> = {}): ToolApplyResult {
  return { tool, already_configured: ready, files: [], file_statuses: [], backups: [], details };
}

function setVisibleTools(tools: readonly ToolCatalogId[]) {
  localStorage.setItem(TOOL_VISIBILITY_STORAGE_KEY, JSON.stringify({ visible: tools }));
}

function checkedTools() {
  return vi.mocked(invoke).mock.calls
    .filter(([command]) => command === "check_tool_config")
    .map(([, args]) => (args as { tool: string }).tool);
}

vi.mock("./runtimeProfile", async (importOriginal) => ({
  ...await importOriginal<typeof import("./runtimeProfile")>(),
  RELEASE_UPDATES_ENABLED: false,
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));

describe("shared tool program selection", () => {
  let selected: string;
  const desktop = "D:/apps/Xiaomi MiMo.exe";
  beforeEach(() => {
    selected = "";
    localStorage.removeItem(TOOL_VISIBILITY_STORAGE_KEY);
    localStorage.removeItem(LEGACY_TOOL_VISIBILITY_STORAGE_KEY);
    localStorage.removeItem(TOOL_ORDER_STORAGE_KEY);
    localStorage.removeItem(CLAUDE_MODEL_SETTINGS_KEY);
    localStorage.removeItem(CLAUDE_DESKTOP_MODEL_MAPPING_KEY);
    localStorage.removeItem(TOOL_PROTOCOL_SELECTIONS_STORAGE_KEY);
    vi.stubGlobal("__TAURI_INTERNALS__", {});
    vi.mocked(invoke).mockReset().mockImplementation(async (command, args) => {
      if (command === "get_config") return {
        ...emptyConfig, config_version: 5, proxy_auto_start: false, supplier_auto_start: false,
        channels: [sourceDriverInitialChannelV5(sourceDriverById("openrouter"), {
          id: "program-fixture", name: "Fixture", credentialRef: "fixture",
        })],
      };
      if (command === "proxy_status") return { running: false, listen: emptyConfig.listen };
      if (command === "supplier_status") return { running: false, starting: false, channels: [], route_statuses: [] };
      if (command === "account_status") return emptyAccountStatus();
      if (command === "get_release_source_status") return { updateSources: [], endpointSources: [] };
      if (command === "autostart_status") return false;
      if (command === "startup_log_from_ui" || command === "sync_native_theme") return null;
      if (command.startsWith("fetch_")) return { data: [] };
      if (command === "check_tool_config") return { already_configured: true, files: [], details: {} };
      if (command === "save_tool_program") selected = (args as { path: string }).path;
      if (command === "locate_tool_program" || command === "save_tool_program") return {
        tool: "mimocode", selected_path: selected,
        candidates: [desktop, "D:/apps/Xiaomi MiMo AI.exe"].map((path) => ({
          path, kind: "windows_exe", exists: true, launchable: true, selected: path === selected,
        })),
      };
      if (command === "begin_tool_config_operation") return { operation_id: "choose-model-program" };
      if (command === "wait_tool_config_operation_update") return {
        operation_id: "choose-model-program", state: "completed", terminal: true,
        progress_version: 1, progress_stage: "completed",
      };
      if (command === "execute_tool_config_operation" || command === "start_tool_program") {
        if (!selected) throw new Error("TOOL_PROGRAM_SELECTION_REQUIRED: multiple desktop editions");
        if (command === "start_tool_program") return selected;
        return { result: { tool: "mimocode", already_configured: true, files: [], file_statuses: [], backups: [],
          details: { restart_command: "launched", restart_launcher_path: selected } } };
      }
      throw new Error(`Unexpected fixture command: ${command}`);
    });
  });
  afterEach(() => {
    vi.unstubAllGlobals();
    localStorage.removeItem(TOOL_VISIBILITY_STORAGE_KEY);
    localStorage.removeItem(TOOL_ORDER_STORAGE_KEY);
    localStorage.removeItem(CLAUDE_MODEL_SETTINGS_KEY);
    localStorage.removeItem(CLAUDE_DESKTOP_MODEL_MAPPING_KEY);
    localStorage.removeItem("const-api:codex-model-source:v1");
    localStorage.removeItem(TOOL_PROTOCOL_SELECTIONS_STORAGE_KEY);
  });

  it("shares an on-demand model snapshot between the guide, tool settings and compatibility editor", async () => {
    const base = vi.mocked(invoke).getMockImplementation()!;
    const readModels = vi.fn(async () => ({ aliases: {}, local_available_models: ["local-model"] }));
    vi.mocked(invoke).mockImplementation((command, args) =>
      command === "fetch_model_compatibility" ? readModels() : base(command, args));
    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(result.current.toolConfigChecking).toBe(false));
    act(() => result.current.setAccessGuideOpen(true));
    expect(readModels).not.toHaveBeenCalled();

    act(() => {
      result.current.setAccessGuideOpen(false);
      result.current.setModelAliasPreviewOpen(true);
    });
    await waitFor(() => expect(result.current.modelCompatibilityPolicy.localAvailableModels).toEqual(["local-model"]));
    expect(readModels).toHaveBeenCalledTimes(1);
    act(() => {
      result.current.setModelAliasPreviewOpen(false);
      result.current.setAccessGuideOpen(true);
    });
    const stopWatching = result.current.watchModelCompatibilityPolicy();
    expect(readModels).toHaveBeenCalledTimes(1);
    await act(() => result.current.refreshModelCompatibilityPolicy({ force: true }));
    expect(readModels).toHaveBeenCalledTimes(2);
    stopWatching();
  });

  it("finishes a pending model read before loading a different account's models", async () => {
    const base = vi.mocked(invoke).getMockImplementation()!;
    let accountId = "first";
    let finishFirst!: () => void;
    const readModels = vi.fn(async () => {
      const id = accountId;
      if (id === "first") await new Promise<void>(resolve => { finishFirst = resolve; });
      return { aliases: {}, platform_available_models: [id] };
    });
    vi.mocked(invoke).mockImplementation(async (command, args) => {
      if (command === "fetch_model_compatibility") return readModels();
      if (command === "account_status") return { ...emptyAccountStatus(), state: "signed_in", user_id: accountId };
      return base(command, args);
    });
    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(result.current.account.status.user_id).toBe("first"));
    act(() => result.current.setModelAliasPreviewOpen(true));
    expect(readModels).toHaveBeenCalledTimes(1);
    accountId = "second";
    await act(async () => { await result.current.account.actions.readStatus(); });
    expect(readModels).toHaveBeenCalledTimes(1);
    await act(async () => { finishFirst(); });
    expect(readModels).toHaveBeenCalledTimes(2);
    expect(result.current.modelCompatibilityPolicy.platformAvailableModels).toEqual(["second"]);
  });

  it("checks only visible tools on startup and connection changes without clearing hidden state", async () => {
    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(result.current.toolConfigChecking).toBe(false));
    expect(checkedTools()).toEqual(DEFAULT_VISIBLE_TOOL_IDS);
    expect(result.current.toolConfigStatuses.mimocode).toBeUndefined();
    const workbuddyStatus = result.current.toolConfigStatuses.workbuddy;
    vi.mocked(invoke).mockClear();
    act(() => {
      result.current.hideToolCard("workbuddy");
      result.current.resetToolOrder();
    });
    expect(checkedTools()).toEqual([]);
    expect(result.current.toolConfigStatuses.workbuddy).toBe(workbuddyStatus);
    act(() => result.current.setConfig((config) => ({ ...config, api_key: "changed-fixture-key" })));
    await waitFor(() => expect(result.current.toolConfigChecking).toBe(false));
    expect(checkedTools()).toEqual(DEFAULT_VISIBLE_TOOL_IDS.filter((tool) => tool !== "workbuddy"));
    expect(result.current.toolConfigStatuses.workbuddy).toBe(workbuddyStatus);
  });

  it("checks only a restored tool and preserves its known residue and unapplied selection on failure", async () => {
    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(result.current.toolConfigChecking).toBe(false));
    const codexStatus = result.current.toolConfigStatuses.codex;
    const base = vi.mocked(invoke).getMockImplementation()!;
    let fail = false;
    vi.mocked(invoke).mockClear().mockImplementation(async (command, args) => {
      if (command === "check_tool_config") {
        if (fail) throw new Error("temporarily unreadable config");
        return configStatus("mimocode", false, { has_managed_config: "true", tool_protocol: "openai_responses" });
      }
      return base(command, args);
    });
    act(() => result.current.showToolCard("mimocode"));
    await waitFor(() => expect(result.current.toolConfigChecking).toBe(false));
    expect(checkedTools()).toEqual(["mimocode"]);
    expect(toolHasManagedConfig(result.current.toolConfigStatuses.mimocode)).toBe(true);
    expect(result.current.toolProtocolSelections.mimocode).toBe("openai_responses");
    expect(result.current.toolConfigStatuses.codex).toBe(codexStatus);
    act(() => {
      result.current.toolProtocolDraftTouchedRef.current.mimocode = true;
      result.current.setToolProtocolSelections((current) => ({ ...current, mimocode: "anthropic_messages" }));
      result.current.hideToolCard("mimocode");
    });
    fail = true;
    act(() => result.current.showToolCard("mimocode"));
    await waitFor(() => expect(result.current.toolConfigChecking).toBe(false));
    expect(checkedTools()).toEqual(["mimocode", "mimocode"]);
    expect(toolHasManagedConfig(result.current.toolConfigStatuses.mimocode)).toBe(true);
    expect(result.current.toolConfigStatuses.mimocode?.details?.config_check_failed).toBe("true");
    expect(result.current.toolProtocolSelections.mimocode).toBe("anthropic_messages");
    expect(vi.mocked(invoke).mock.calls.some(([command]) => [
      "scan_codex_session_history", "begin_tool_config_operation", "execute_tool_config_operation", "start_tool_program",
    ].includes(command))).toBe(false);
  });

  it("does no status or session scan with an empty dock and initializes Codex when shown", async () => {
    setVisibleTools([]);
    const base = vi.mocked(invoke).getMockImplementation()!;
    vi.mocked(invoke).mockImplementation(async (command, args) => {
      if (command === "check_tool_config") return configStatus("codex", true, { model_sync_policy: "catalog" });
      return base(command, args);
    });
    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(result.current.selectedChannel.id).toBe("program-fixture"));
    expect(checkedTools()).toEqual([]);
    expect(invoke).not.toHaveBeenCalledWith("scan_codex_session_history");
    act(() => result.current.showToolCard("codex"));
    await waitFor(() => expect(result.current.toolConfigChecking).toBe(false));
    expect(checkedTools()).toEqual(["codex"]);
    expect(result.current.toolConfigStatuses.codex?.already_configured).toBe(true);
  });

  it.each([false, true])("launch refreshes Codex without a source choice (catalog installed: %s)", async (installed) => {
    setVisibleTools(["codex"]);
    localStorage.setItem("const-api:codex-model-source:v1", "codex");
    const base = vi.mocked(invoke).getMockImplementation()!;
    let injected = installed;
    const status = () => configStatus("codex", injected, {
      model_sync_policy: "catalog", has_managed_config: "true", program_located: "true",
      codex_model_source: injected ? "const" : "codex",
    });
    vi.mocked(invoke).mockImplementation(async (command, args) => {
      if (command === "check_tool_config") return status();
      if (command === "execute_tool_config_operation") {
        injected = true;
        return { result: configStatus("codex", installed, {
          ...status().details,
          configuration_changed: String(!installed),
          restart_command: "launched",
          restart_launcher_path: "Codex",
        }) };
      }
      return base(command, args);
    });
    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(result.current.toolConfigStatuses.codex?.already_configured).toBe(installed));
    expect(vi.mocked(invoke).mock.calls.some(([command]) => command === "execute_tool_config_operation")).toBe(false);
    await act(() => result.current.useTool("codex", "Codex"));
    const applies = vi.mocked(invoke).mock.calls.filter(([cmd]) => cmd === "execute_tool_config_operation");
    expect(applies).toHaveLength(1);
    expect(applies[0][1]).toMatchObject({ tool: "codex", action: "apply", restart: true, protocol: "openai_responses" });
    expect(applies[0][1]).not.toHaveProperty("codexModelSource");
    expect(result.current.toolConfigStatuses.codex?.already_configured).toBe(true);
    expect(result.current.confirmDialog).toBeNull();
    expect(result.current.toast?.tone).toBe("success");
  });

  it.each([
    ["TOOL_CONFIG_MODEL_REFRESH_USE_EXISTING: Codex", true],
    ["TOOL_MODEL_INJECTION_EMPTY", false],
  ] as const)("respects the Codex launch recovery decision for %s", async (error, canStart) => {
    setVisibleTools(["codex"]);
    const base = vi.mocked(invoke).getMockImplementation()!;
    vi.mocked(invoke).mockImplementation(async (command, args) => {
      if (command === "check_tool_config") return configStatus("codex", false, {
        model_sync_policy: "catalog", has_managed_config: "true", program_located: "true",
      });
      if (command === "execute_tool_config_operation") throw new Error(error);
      if (command === "start_tool_program") return "Codex";
      return base(command, args);
    });
    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(result.current.toolConfigStatuses.codex).toBeDefined());
    await act(() => result.current.useTool("codex", "Codex"));
    const starts = vi.mocked(invoke).mock.calls.filter(([cmd]) => cmd === "start_tool_program");
    expect(starts).toHaveLength(canStart ? 1 : 0);
    expect(result.current.toast?.tone).toBe(canStart ? "info" : "error");
    if (!canStart) expect(result.current.toast?.text).toContain(i18n.t("errors.codes.tool_model_injection_empty"));
  });

  it.each([
    "CODEX_SESSION_INDEX_CHANGED",
    "CODEX_SESSION_INDEX_UNAVAILABLE",
  ])("reports %s even when the Codex configuration is current", async (code) => {
    setVisibleTools(["codex"]);
    const base = vi.mocked(invoke).getMockImplementation()!;
    vi.mocked(invoke).mockImplementation(async (command, args) => {
      if (command === "check_tool_config") return configStatus("codex", true);
      if (command === "execute_tool_config_operation") {
        return { result: configStatus("codex", true, {
          session_migrated_sqlite_error: `${code}: fixture`,
        }) };
      }
      return base(command, args);
    });
    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(result.current.toolConfigStatuses.codex?.already_configured).toBe(true));
    await act(() => result.current.applyToolConfig("codex", "Codex"));
    expect(result.current.toast).toMatchObject({
      tone: "error",
      text: expect.stringContaining(i18n.t(`errors.codes.${code.toLowerCase()}`)),
    });
    expect(result.current.toast?.text).toContain(i18n.t("toolOperations.configurationSaved", { tool: "Codex" }));
    expect(result.current.toolConfigStatuses.codex?.already_configured).toBe(true);
  });

  it("continues batch configuration after one located tool fails", async () => {
    setVisibleTools([]);
    const base = vi.mocked(invoke).getMockImplementation()!;
    vi.mocked(invoke).mockImplementation(async (command, args) => {
      if (command === "check_tool_config") {
        const tool = (args as { tool: string }).tool;
        return configStatus(tool, false, {
          program_located: String(tool === "mimocode" || tool === "cline"),
          tool_protocol: "openai_chat",
        });
      }
      if (command === "execute_tool_config_operation") {
        const tool = (args as { tool: string }).tool;
        if (tool === "cline") throw new Error("first tool failed");
        return { result: configStatus(tool, false, { has_managed_config: "true" }) };
      }
      return base(command, args);
    });
    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(result.current.selectedChannel.id).toBe("program-fixture"));
    vi.mocked(invoke).mockClear();

    let batchPromise!: Promise<void>;
    act(() => { batchPromise = result.current.configureLocatedTools(); });
    await waitFor(() => expect(checkedTools()).toHaveLength(result.current.toolCards.length));
    act(() => result.current.resolveConfirmDialog(true));
    await act(async () => { await batchPromise; });

    const operations = vi.mocked(invoke).mock.calls
      .filter(([command]) => command === "execute_tool_config_operation")
      .map(([, args]) => (args as { tool: string }).tool);
    expect(operations).toEqual(["cline", "mimocode"]);
    expect(result.current.visibleToolCards.map(({ tool }) => tool)).toEqual(["cline", "mimocode"]);
  });

  it("reports session-index warnings and continues batch removal after a tool fails", async () => {
    setVisibleTools(["gemini"]);
    let geminiUnavailable = false;
    const removed = new Set<string>();
    const configured = new Set(["codex", "claude", "cline", "mimocode"]);
    const base = vi.mocked(invoke).getMockImplementation()!;
    vi.mocked(invoke).mockImplementation(async (command, args) => {
      if (command === "check_tool_config") {
        const tool = (args as { tool: string }).tool;
        if (tool === "gemini") {
          if (geminiUnavailable) throw new Error("current status unavailable");
          return configStatus(tool, true, { program_located: "true" });
        }
        return configStatus(tool, false, {
          program_located: String(configured.has(tool)),
          has_managed_config: String(configured.has(tool) && !removed.has(tool)),
          tool_protocol: "openai_chat",
        });
      }
      if (command === "execute_tool_config_operation") {
        const tool = (args as { tool: string }).tool;
        if (tool === "cline") throw new Error("first tool failed");
        removed.add(tool);
        if (tool === "codex") return { result: configStatus(tool, false, { session_migrated_sqlite_invalid_rows: "2" }) };
        return { result: configStatus(tool, false) };
      }
      return base(command, args);
    });
    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(result.current.toolConfigStatuses.gemini?.already_configured).toBe(true));
    geminiUnavailable = true;
    vi.mocked(invoke).mockClear();

    let batchPromise!: Promise<void>;
    act(() => { batchPromise = result.current.removeConfiguredTools(); });
    await waitFor(() => expect(result.current.confirmDialog?.hint).toContain("Claude Code"));
    expect(result.current.confirmDialog?.tone).not.toBe("danger");
    expect(checkedTools()).toHaveLength(result.current.toolCards.length);
    expect(vi.mocked(invoke).mock.calls.some(([command]) => command === "execute_tool_config_operation")).toBe(false);
    act(() => result.current.resolveConfirmDialog(true));
    await act(async () => { await batchPromise; });

    const operations = vi.mocked(invoke).mock.calls
      .filter(([command]) => command === "execute_tool_config_operation")
      .map(([, args]) => (args as { tool: string }).tool);
    expect(operations).toEqual(["codex", "claude", "cline", "mimocode"]);
    expect(result.current.toast).toMatchObject({
      tone: "error",
      text: i18n.t("access.batchRemoveSummary", { succeeded: 2, skipped: result.current.toolCards.length - configured.size, failed: 2 }),
    });
  });

  it("keeps a pending visible batch busy when a newly shown tool finishes first", async () => {
    const base = vi.mocked(invoke).getMockImplementation()!;
    let releaseCodex!: (status: ToolApplyResult) => void;
    vi.mocked(invoke).mockImplementation(async (command, args) => {
      if (command === "check_tool_config" && (args as { tool: string }).tool === "codex") {
        return new Promise<ToolApplyResult>((resolve) => { releaseCodex = resolve; });
      }
      return base(command, args);
    });
    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(releaseCodex).toBeTypeOf("function"));
    act(() => result.current.showToolCard("mimocode"));
    await waitFor(() => expect(result.current.toolConfigStatuses.mimocode?.already_configured).toBe(true));
    expect(result.current.toolConfigChecking).toBe(true);
    act(() => window.dispatchEvent(new Event("focus")));
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 250)); });
    expect(checkedTools()).toEqual([...DEFAULT_VISIBLE_TOOL_IDS, "mimocode"]);
    await act(async () => releaseCodex(configStatus("codex", true)));
    expect(result.current.toolConfigChecking).toBe(false);
    expect(result.current.toolConfigStatuses.mimocode?.already_configured).toBe(true);
  });

  it.each([
    { visible: ["vscode"], dependencies: ["codex", "claude"] },
    { visible: ["vscode", "codex"], dependencies: ["claude"] },
  ] satisfies { visible: ToolCatalogId[]; dependencies: ToolCatalogId[] }[])(
    "checks only hidden VS Code dependencies on demand for $visible and coalesces pending reads",
    async ({ visible, dependencies }) => {
      setVisibleTools(visible);
      const { result } = renderHook(() => useAppController());
      await waitFor(() => expect(result.current.toolConfigChecking).toBe(false));
      expect(new Set(checkedTools())).toEqual(new Set(visible));
      const base = vi.mocked(invoke).getMockImplementation()!;
      const releases: Record<string, (status: ToolApplyResult) => void> = {};
      vi.mocked(invoke).mockClear().mockImplementation(async (command, args) => {
        if (command === "check_tool_config") {
          return new Promise<ToolApplyResult>((resolve) => { releases[(args as { tool: string }).tool] = resolve; });
        }
        return base(command, args);
      });
      let refresh!: Promise<void>;
      act(() => { refresh = result.current.refreshVsCodeExtensionConfigStatuses(); });
      await act(() => result.current.refreshVsCodeExtensionConfigStatuses());
      expect(checkedTools()).toEqual(dependencies);
      expect(result.current.toolConfigChecking).toBe(true);
      await act(async () => {
        for (const tool of dependencies) releases[tool](configStatus(tool, true));
        await refresh;
      });
      expect(result.current.toolConfigChecking).toBe(false);
      expect(vi.mocked(invoke).mock.calls.every(([command]) => command === "check_tool_config")).toBe(true);
    },
  );

  it.each([
    ["zh-CN", "WorkBuddy", "WorkBuddy AI"],
    ["en-US", "WorkBuddy", "WorkBuddy AI"],
  ])("keeps concise WorkBuddy names in the %s dock and picker", async (language, chinaTitle, internationalTitle) => {
    const previousLanguage = i18n.language;
    await i18n.changeLanguage(language);
    const { result, unmount } = renderHook(() => useAppController());
    try {
      await waitFor(() => expect(result.current.selectedChannel.id).toBe("program-fixture"));
      for (const cards of [result.current.toolCards, [...result.current.visibleToolCards, ...result.current.hiddenToolCards]]) {
        expect(cards.find(({ tool }) => tool === "workbuddy")?.title).toBe(chinaTitle);
        expect(cards.find(({ tool }) => tool === "workbuddy-ai")?.title).toBe(internationalTitle);
      }
    } finally {
      unmount();
      await i18n.changeLanguage(previousLanguage);
    }
  });

  it.each([null, "[]"])("excludes retired tools from the dock and picker with stored visibility %s", async (hidden) => {
    const previousHidden = localStorage.getItem(TOOL_VISIBILITY_STORAGE_KEY);
    const previousOrder = localStorage.getItem(TOOL_ORDER_STORAGE_KEY);
    const restore = (key: string, value: string | null) => {
      if (value === null) localStorage.removeItem(key);
      else localStorage.setItem(key, value);
    };
    restore(TOOL_VISIBILITY_STORAGE_KEY, hidden);
    localStorage.setItem(TOOL_ORDER_STORAGE_KEY, JSON.stringify(["trae-work", "trae", "trae-cn"]));
    const { result, unmount } = renderHook(() => useAppController());
    try {
      await waitFor(() => expect(result.current.selectedChannel.id).toBe("program-fixture"));
      expect(result.current.visibleToolCards.some(({ tool }) => tool === "trae-work")).toBe(false);
      expect(result.current.hiddenToolCards.some(({ tool }) => tool === "trae-work")).toBe(false);
      const offered = [...result.current.visibleToolCards, ...result.current.hiddenToolCards].map(({ tool }) => tool);
      expect(offered).toContain("trae");
      expect(offered).toContain("trae-cn");
      expect(invoke).not.toHaveBeenCalledWith("check_tool_config", expect.objectContaining({ tool: "trae-work" }));
    } finally {
      unmount();
      restore(TOOL_VISIBILITY_STORAGE_KEY, previousHidden);
      restore(TOOL_ORDER_STORAGE_KEY, previousOrder);
    }
  });

  it("asks then resumes opening, even after rescan, without configuring", async () => {
    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(result.current.selectedChannel.id).toBe("program-fixture"));
    await act(() => result.current.startToolProgram("mimocode", "MiMo Code", false));
    expect(result.current.toolLocator?.result?.candidates).toHaveLength(2);
    expect(result.current.toolLocator?.continueWithLaunch).toBe(true);
    await act(() => result.current.openToolLocator("mimocode", "MiMo Code", true));
    await act(() => result.current.saveToolProgram("mimocode", "MiMo Code", desktop, true));
    expect(result.current.toolLocator).toBeNull();
    expect(invoke).toHaveBeenLastCalledWith("start_tool_program", { tool: "mimocode", useConfiguredEnvironment: false });
    expect(vi.mocked(invoke).mock.calls.some(([command]) => command === "execute_tool_config_operation")).toBe(false);
  });

  it("applies and clears the Desktop mapping independently of Claude Code", async () => {
    const base = vi.mocked(invoke).getMockImplementation()!;
    let saved: Record<string, string> = { opus: "gpt-6.2-astra" };
    const writes: Array<Record<string, string> | undefined> = [];
    vi.mocked(invoke).mockImplementation(async (command, args) => {
      if (command === "check_tool_config" && (args as {tool: string}).tool === "claude-desktop") {
        return configStatus("claude-desktop", true, { tool_model_mapping: JSON.stringify(saved) });
      }
      if (command === "execute_tool_config_operation") {
        const input = args as { tool: string; toolModelMapping?: Record<string, string> };
        writes.push(input.toolModelMapping);
        if (input.toolModelMapping) saved = input.toolModelMapping;
        return {result: configStatus(input.tool, true)};
      }
      return base(command, args);
    });
    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(result.current.savedDesktopMapping.opus).toBe("gpt-6.2-astra"));
    act(() => result.current.setDesktopMappingDraft({ ...result.current.savedDesktopMapping, main: "gemini-4-neon" }));
    await act(() => result.current.applyToolConfig("claude", "Claude Code"));
    expect(writes).toEqual([undefined]);
    await act(() => result.current.applyToolConfig("claude-desktop", "Claude Desktop"));
    expect(writes[1]).toEqual({ main: "gemini-4-neon", opus: "gpt-6.2-astra" });
    expect(result.current.desktopMappingDraft).toBeNull();
    expect(result.current.savedDesktopMapping.main).toBe("gemini-4-neon");
    act(() => result.current.setDesktopMappingDraft({ ...result.current.savedDesktopMapping, main: "", opus: "" }));
    await act(() => result.current.applyToolConfig("claude-desktop", "Claude Desktop"));
    expect(writes[2]).toEqual({});
    expect(result.current.savedDesktopMapping.main).toBe("");
  });

  it("explicit reconfiguration can clear an unreadable Desktop mapping without a draft", async () => {
    const base = vi.mocked(invoke).getMockImplementation()!;
    const writes: unknown[] = [];
    vi.mocked(invoke).mockImplementation(async (command, args) => {
      if (command === "check_tool_config" && (args as {tool: string}).tool === "claude-desktop") {
        return configStatus("claude-desktop", false, { tool_model_mapping_needs_repair: "true" });
      }
      if (command === "execute_tool_config_operation") {
        writes.push((args as {toolModelMapping?: unknown}).toolModelMapping);
        return { result: configStatus("claude-desktop", true) };
      }
      return base(command, args);
    });
    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(result.current.toolConfigStatuses["claude-desktop"]?.details?.tool_model_mapping_needs_repair).toBe("true"));
    await act(() => result.current.applyToolConfig("claude-desktop", "Claude Desktop"));
    expect(writes).toEqual([{}]);
  });

  it("saves injection preferences alone and syncs owned catalogs using applied, not draft, selections", async () => {
    const base = vi.mocked(invoke).getMockImplementation()!;
    const settings = { all_models: false, extra_models: ["extra-model"] };
    let codexMigrated = false;
    vi.mocked(invoke).mockImplementation(async (command, args) => {
      if (command === "save_tool_model_injection_settings") {
        const config = await base("get_config", undefined) as object;
        return { ...config, tool_model_injection: settings };
      }
      if (command === "check_tool_config") {
        const tool = (args as { tool: string }).tool;
        if (tool === "codex") return configStatus(tool, codexMigrated, {
          has_managed_config: "true", model_sync_policy: "catalog", tool_protocol: "openai_responses",
          codex_model_source: codexMigrated ? "const" : "codex",
        });
        return configStatus(tool, tool === "opencode", {
          has_managed_config: String(["opencode", "workbuddy-ai", "codex", "claude", "claude-desktop", "gemini", "hermes", "copilot"].includes(tool)),
          tool_protocol: "openai_chat",
        });
      }
      if (command === "execute_tool_config_operation") {
        if ((args as { tool: string }).tool === "workbuddy-ai") throw new Error("fixture sync failure");
        const tool = (args as { tool: string }).tool;
        if (tool === "codex") codexMigrated = true;
        return { result: configStatus(tool, true, { has_managed_config: "true" }) };
      }
      return base(command, args);
    });
    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(result.current.selectedChannel.id).toBe("program-fixture"));
    expect(result.current.hiddenToolCards.some(({ tool }) => tool === "workbuddy-ai")).toBe(true);
    expect(checkedTools()).not.toContain("workbuddy-ai");
    await act(() => {
      result.current.setConfig((config) => ({ ...config, api_key: "unsaved-local-key" }));
      result.current.toolProtocolDraftTouchedRef.current.opencode = true;
      result.current.setToolProtocolSelections((current) => ({ ...current, opencode: "anthropic_messages" }));
    });
    vi.mocked(invoke).mockClear();
    let syncResult;
    await act(async () => { syncResult = await result.current.saveToolModelInjectionSettings(settings, vi.fn()); });
    expect(syncResult).toEqual({ synced: 2, errors: ["WorkBuddy AI: fixture sync failure"] });
    expect(result.current.config.api_key).toBe("unsaved-local-key");
    expect(result.current.config.tool_model_injection).toEqual(settings);
    expect(result.current.toolProtocolSelections.opencode).toBe("anthropic_messages");
    expect(invoke).toHaveBeenCalledWith("save_tool_model_injection_settings", { settings });
    const executions = vi.mocked(invoke).mock.calls.filter(([command]) => command === "execute_tool_config_operation").map(([, args]) => args);
    expect(executions).toHaveLength(3);
    expect(executions[0]).toMatchObject({ tool: "codex", action: "apply", restart: false, protocol: "openai_responses" });
    expect(executions[0]).not.toHaveProperty("codexModelSource");
    expect(executions[1]).toMatchObject({ tool: "opencode", action: "apply", restart: false, protocol: "openai_chat" });
    expect(executions[2]).toMatchObject({ tool: "workbuddy-ai", action: "apply", restart: false });
    expect(vi.mocked(invoke).mock.calls.some(([command]) => ["save_config", "start_proxy", "stop_proxy", "refresh_supplier_registration", "start_tool_program"].includes(command))).toBe(false);
  });

  it("can persist the injection switch without discovering or rewriting tools", async () => {
    const base = vi.mocked(invoke).getMockImplementation()!;
    const settings = { all_models: false, extra_models: [] };
    vi.mocked(invoke).mockImplementation(async (command, args) => {
      if (command === "save_tool_model_injection_settings") {
        return { ...await base("get_config", undefined) as object, tool_model_injection: settings };
      }
      return base(command, args);
    });
    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(result.current.selectedChannel.id).toBe("program-fixture"));
    await waitFor(() => expect(result.current.toolConfigChecking).toBe(false));
    vi.mocked(invoke).mockClear();
    await act(async () => {
      expect(await result.current.saveToolModelInjectionSettings(settings, vi.fn(), false)).toEqual({ synced: 0, errors: [] });
    });
    expect(vi.mocked(invoke).mock.calls.map(([command]) => command)).toEqual(["save_tool_model_injection_settings"]);
    expect(result.current.config.tool_model_injection).toEqual(settings);
  });

  it.each([false, true])("carries the Hermes confirmation through IPC with restart=%s", async (restart) => {
    setVisibleTools(["hermes"]);
    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(result.current.toolConfigStatuses.hermes?.already_configured).toBe(true));
    const ipc = vi.mocked(invoke);
    const base = ipc.getMockImplementation()!;
    const token = "hermes-image-preview";
    ipc.mockClear().mockImplementation(async (command, args) => {
      const request = args as { confirmationToken?: string; operationId?: string };
      if (command === "begin_tool_config_operation") {
        return { operation_id: request.confirmationToken === token ? "confirmed" : "preview" };
      }
      if (command === "execute_tool_config_operation") {
        if (request.operationId === "preview") {
          return { confirmation_required: true, confirmation_token: token, running: true };
        }
        return {
          result: configStatus("hermes", true, {
            restart_command: "launched",
            restart_launcher_path: "Hermes",
          }),
        };
      }
      return base(command, args);
    });
    let pending!: Promise<void>;
    act(() => {
      pending = restart
        ? result.current.launchToolConfig("hermes", "Hermes")
        : result.current.applyToolConfig("hermes", "Hermes");
    });
    await waitFor(() => expect(result.current.confirmDialog).not.toBeNull());
    const lifecycle = () => ipc.mock.calls.filter(([command]) => [
      "begin_tool_config_operation",
      "wait_tool_config_operation_update",
      "execute_tool_config_operation",
      "start_tool_program",
      "check_tool_config",
    ].includes(command));
    const action = { tool: "hermes", action: "apply", restart };
    const round = (operationId: string, confirmationToken?: string) => [
      ["begin_tool_config_operation", expect.objectContaining({ ...action, confirmationToken })],
      ["wait_tool_config_operation_update", expect.objectContaining({ operationId })],
      ["execute_tool_config_operation", expect.objectContaining({
        ...action, operationId, confirmationToken, protocol: "openai_chat",
      })],
    ];
    expect(lifecycle()).toEqual(round("preview"));
    act(() => result.current.resolveConfirmDialog(true));
    await act(async () => pending);
    expect(lifecycle()).toEqual([
      ...round("preview"),
      ...round("confirmed", token),
      ["check_tool_config", expect.objectContaining({ tool: "hermes" })],
    ]);
  });

  it("reports incomplete injection readback instead of counting it as synced", async () => {
    const base = vi.mocked(invoke).getMockImplementation()!;
    const settings = { all_models: false, extra_models: ["extra-model"] };
    let applied = false;
    vi.mocked(invoke).mockImplementation(async (command, args) => {
      if (command === "save_tool_model_injection_settings") {
        return { ...await base("get_config", undefined) as object, tool_model_injection: settings };
      }
      if (command === "check_tool_config") {
        const tool = (args as { tool: string }).tool;
        return configStatus(tool, tool === "opencode" && !applied, {
          has_managed_config: String(tool === "opencode"),
        });
      }
      if (command === "execute_tool_config_operation") {
        applied = true;
        return { result: configStatus("opencode", true, { has_managed_config: "true" }) };
      }
      return base(command, args);
    });
    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(result.current.selectedChannel.id).toBe("program-fixture"));
    let syncResult;
    await act(async () => { syncResult = await result.current.saveToolModelInjectionSettings(settings, vi.fn()); });
    expect(syncResult).toMatchObject({ synced: 0, errors: [expect.stringContaining("配置仍不完整")] });
    expect(result.current.toolConfigStatuses.opencode?.already_configured).toBe(false);
    expect(toolHasManagedConfig(result.current.toolConfigStatuses.opencode)).toBe(true);
    expect(result.current.config.tool_model_injection).toEqual(settings);
  });

  it("asks before configuration, resumes configure-and-launch, then remembers the choice", async () => {
    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(result.current.selectedChannel.id).toBe("program-fixture"));
    await act(() => result.current.launchToolConfig("mimocode", "MiMo Code"));
    expect(result.current.toolLocator?.result?.candidates).toHaveLength(2);
    await act(() => result.current.saveToolProgram("mimocode", "MiMo Code", desktop, true));
    expect(result.current.toolLocator).toBeNull();
    const executions = vi.mocked(invoke).mock.calls.filter(([name]) => name === "execute_tool_config_operation");
    expect(executions).toHaveLength(2);
    expect(executions[1][1]).toMatchObject({ tool: "mimocode", action: "apply", restart: true });
    await act(() => result.current.startToolProgram("mimocode", "MiMo Code", true));
    expect(result.current.toolLocator).toBeNull();
  });

  it("rechecks on use and repairs incomplete configuration despite its green dot", async () => {
    setVisibleTools([...DEFAULT_VISIBLE_TOOL_IDS, "mimocode"]);
    selected = desktop;
    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(result.current.toolConfigStatuses.mimocode?.already_configured).toBe(true));
    const base = vi.mocked(invoke).getMockImplementation()!;
    let checked = false;
    vi.mocked(invoke).mockImplementation(async (command, args) => {
      if (command === "check_tool_config" && !checked) {
        checked = true;
        return configStatus("mimocode", false, { has_managed_config: "true" });
      }
      return base(command, args);
    });
    await act(() => result.current.useTool("mimocode", "MiMo Code"));
    expect(checked).toBe(true);
    expect(invoke).toHaveBeenCalledWith("execute_tool_config_operation", expect.objectContaining({ tool: "mimocode", action: "apply", restart: true }));
    expect(result.current.toolConfigStatuses.mimocode?.already_configured).toBe(true);
  });

  it("does not reconfigure a freshly checked ready tool without model synchronization", async () => {
    selected = desktop;
    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(result.current.toolConfigChecking).toBe(false));
    expect(result.current.toolConfigStatuses.mimocode).toBeUndefined();
    vi.mocked(invoke).mockClear();
    await act(() => result.current.useTool("mimocode", "MiMo Code"));
    const commands = vi.mocked(invoke).mock.calls.map(([command]) => command);
    expect(commands).toEqual(["check_tool_config", "start_tool_program"]);
  });

  it("keeps known configuration when a use-time check fails, without launching or rewriting", async () => {
    setVisibleTools([...DEFAULT_VISIBLE_TOOL_IDS, "mimocode"]);
    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(result.current.toolConfigStatuses.mimocode?.already_configured).toBe(true));
    vi.mocked(invoke).mockClear().mockRejectedValue(new Error("read temporarily unavailable"));
    await act(() => result.current.useTool("mimocode", "MiMo Code"));
    const status = result.current.toolConfigStatuses.mimocode;
    expect(toolHasManagedConfig(status)).toBe(true);
    expect(status?.already_configured).toBe(false);
    expect(status?.details?.config_check_failed).toBe("true");
    expect(vi.mocked(invoke).mock.calls.map(([command]) => command)).toEqual(["check_tool_config"]);
  });

  it("merges a bulk check with a newer single-tool check instead of discarding other cards", async () => {
    setVisibleTools([...DEFAULT_VISIBLE_TOOL_IDS, "mimocode", "cline", "trae"]);
    selected = desktop;
    const base = vi.mocked(invoke).getMockImplementation()!;
    let releaseBulk!: (status: ToolApplyResult) => void;
    let mimoChecks = 0;
    vi.mocked(invoke).mockImplementation(async (command, args) => {
      if (command === "check_tool_config") {
        const { tool } = args as { tool: string };
        if (tool === "trae") return new Promise<ToolApplyResult>((resolve) => { releaseBulk = resolve; });
        if (tool === "mimocode") return configStatus(tool, true, { revision: String(++mimoChecks) });
      }
      return base(command, args);
    });
    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(releaseBulk).toBeTypeOf("function"));
    await act(() => result.current.useTool("mimocode", "MiMo Code"));
    expect(result.current.toolConfigStatuses.mimocode?.details?.revision).toBe("2");
    await act(async () => releaseBulk(configStatus("trae", false)));
    await waitFor(() => expect(result.current.toolConfigChecking).toBe(false));
    expect(result.current.toolConfigStatuses.mimocode?.details?.revision).toBe("2");
    expect(result.current.toolConfigStatuses.cline?.already_configured).toBe(true);
    expect(result.current.toolConfigStatuses.trae?.already_configured).toBe(false);
  });

  it("refreshes external removals on window return without configuring or scanning sessions", async () => {
    const { result, unmount } = renderHook(() => useAppController());
    await waitFor(() => expect(result.current.toolConfigStatuses.codex?.already_configured).toBe(true));
    const base = vi.mocked(invoke).getMockImplementation()!;
    let fail = true;
    let releaseCheck: ((status: ToolApplyResult) => void) | undefined;
    vi.mocked(invoke).mockClear().mockImplementation(async (command, args) => {
      if (command === "check_tool_config") {
        const { tool } = args as { tool: string };
        if (tool === "codex") {
          if (fail) throw new Error("temporarily unreadable config");
          return new Promise<ToolApplyResult>((resolve) => { releaseCheck = resolve; });
        }
        return configStatus(tool, false);
      }
      return base(command, args);
    });
    try {
      act(() => {
        window.dispatchEvent(new Event("focus"));
        document.dispatchEvent(new Event("visibilitychange"));
      });
      await waitFor(() => expect(result.current.toolConfigStatuses.codex?.details?.config_check_failed).toBe("true"));
      expect(toolHasManagedConfig(result.current.toolConfigStatuses.codex)).toBe(true);
      const checks = () => vi.mocked(invoke).mock.calls.filter(([command]) => command === "check_tool_config");
      expect(checks()).toHaveLength(result.current.visibleToolCards.length);
      expect(checkedTools()).toEqual(DEFAULT_VISIBLE_TOOL_IDS);
      fail = false;
      act(() => window.dispatchEvent(new Event("focus")));
      await waitFor(() => {
        expect(releaseCheck).toBeTypeOf("function");
        expect(result.current.toolConfigChecking).toBe(true);
      });
      act(() => window.dispatchEvent(new Event("focus")));
      await act(async () => { await new Promise((resolve) => setTimeout(resolve, 250)); });
      expect(checks()).toHaveLength(result.current.visibleToolCards.length * 2);
      await act(async () => releaseCheck!(configStatus("codex", false, { has_managed_config: "false" })));
      expect(toolHasManagedConfig(result.current.toolConfigStatuses.codex)).toBe(false);
      expect(result.current.toolConfigStatuses.codex?.details?.config_check_failed).toBeUndefined();
      expect(vi.mocked(invoke).mock.calls.some(([command]) => [
        "scan_codex_session_history", "begin_tool_config_operation", "execute_tool_config_operation", "start_tool_program",
      ].includes(command))).toBe(false);
      vi.mocked(invoke).mockClear();
      act(() => window.dispatchEvent(new Event("focus")));
      unmount();
      await act(async () => { await new Promise((resolve) => setTimeout(resolve, 250)); });
      expect(checks()).toHaveLength(0);
    } finally {
      unmount();
    }
  });

  it("refreshes partial writes after failure and keeps concurrent tool checks independent", async () => {
    setVisibleTools([...DEFAULT_VISIBLE_TOOL_IDS, "mimocode"]);
    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(result.current.toolConfigStatuses.mimocode?.already_configured).toBe(true));
    const base = vi.mocked(invoke).getMockImplementation()!;
    const releases: Record<string, (status: ToolApplyResult) => void> = {};
    vi.mocked(invoke).mockImplementation(async (command, args) => {
      if (command === "execute_tool_config_operation") throw new Error("partial write failed");
      if (command === "check_tool_config") {
        const { tool } = args as { tool: string };
        return new Promise<ToolApplyResult>((resolve) => { releases[tool] = resolve; });
      }
      return base(command, args);
    });
    let first!: Promise<void>;
    let second!: Promise<void>;
    act(() => {
      first = result.current.applyToolConfig("mimocode", "MiMo Code");
      second = result.current.applyToolConfig("kimicode", "Kimi Code");
    });
    await waitFor(() => expect(Object.keys(releases)).toHaveLength(2));
    await act(async () => {
      releases.kimicode(configStatus("kimicode", false, { has_managed_config: "true" }));
      await second;
      releases.mimocode(configStatus("mimocode", false, { has_managed_config: "true" }));
      await first;
    });
    for (const tool of ["mimocode", "kimicode"]) {
      expect(result.current.toolConfigStatuses[tool]?.already_configured).toBe(false);
      expect(toolHasManagedConfig(result.current.toolConfigStatuses[tool])).toBe(true);
    }
  });

  it("does not use a pre-write apply result as verified readiness when refresh fails", async () => {
    setVisibleTools([...DEFAULT_VISIBLE_TOOL_IDS, "mimocode"]);
    selected = desktop;
    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(result.current.toolConfigStatuses.mimocode?.already_configured).toBe(true));
    const base = vi.mocked(invoke).getMockImplementation()!;
    vi.mocked(invoke).mockImplementation(async (command, args) => {
      if (command === "execute_tool_config_operation") return { result: {
        ...configStatus("mimocode", false), files: ["test/config.json"],
      } };
      if (command === "check_tool_config") throw new Error("status unavailable after apply");
      return base(command, args);
    });
    await act(() => result.current.applyToolConfig("mimocode", "MiMo Code"));
    const status = result.current.toolConfigStatuses.mimocode;
    expect(status?.already_configured).toBe(false);
    expect(status?.details?.config_check_failed).toBe("true");
    expect(toolHasManagedConfig(status)).toBe(true);
  });

  it.each(["codex", "claude", "claude-desktop", "gemini", "workbuddy"] as const)(
    "requires confirmation before removing %s and keeps the tool-specific guidance",
    async (tool) => {
      const { result } = renderHook(() => useAppController());
      let removal!: Promise<void>;
      act(() => { removal = result.current.removeToolConfig(tool, tool); });
      expect(result.current.confirmDialog?.confirmText).toBe(tool === "workbuddy" ? "取消配置" : "恢复官方默认");
      expect(result.current.confirmDialog?.message).toContain({
        codex: "OpenAI", claude: "角色映射", "claude-desktop": "档案", gemini: "Google", workbuddy: "其他模型",
      }[tool]);
      expect(result.current.confirmDialog?.hint).toContain("自动关闭相关进程");
      expect(result.current.confirmDialog?.tone).not.toBe("danger");
      await act(async () => {
        result.current.resolveConfirmDialog(false);
        await removal;
      });
      expect(vi.mocked(invoke).mock.calls.some(([cmd]) => cmd === "begin_tool_config_operation")).toBe(false);
    },
  );

  it("clears hidden-tool presence after verified removal and refreshes partial failed removal", async () => {
    setVisibleTools([...DEFAULT_VISIBLE_TOOL_IDS, "mimocode"]);
    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(result.current.toolConfigStatuses.mimocode?.already_configured).toBe(true));
    act(() => result.current.hideToolCard("mimocode"));
    const base = vi.mocked(invoke).getMockImplementation()!;
    let failed = true;
    vi.mocked(invoke).mockImplementation(async (command, args) => {
      if (command === "execute_tool_config_operation") {
        if (failed) throw new Error("partial removal failed");
        return { result: configStatus("mimocode", false, { manifest_entries_restored: "1" }) };
      }
      if (command === "check_tool_config") return configStatus("mimocode", false, { has_managed_config: String(failed) });
      return base(command, args);
    });
    for (const shouldFail of [true, false]) {
      failed = shouldFail;
      let removal!: Promise<void>;
      act(() => { removal = result.current.removeToolConfig("mimocode", "MiMo Code"); });
      await act(async () => result.current.resolveConfirmDialog(true));
      await waitFor(() => expect(result.current.confirmDialog).not.toBeNull());
      expect(toolHasManagedConfig(result.current.toolConfigStatuses.mimocode)).toBe(shouldFail);
      await act(async () => {
        result.current.resolveConfirmDialog(true);
        await removal;
      });
    }
  });

  it("identifies inherited overrides after restoring an official connection", async () => {
    setVisibleTools(["claude"]);
    const base = vi.mocked(invoke).getMockImplementation()!;
    vi.mocked(invoke).mockImplementation(async (command, args) => {
      if (command === "execute_tool_config_operation") return { result: configStatus("claude", false) };
      if (command === "check_tool_config") return configStatus("claude", false, {
        defined_environment_variables: "ANTHROPIC_BASE_URL,ANTHROPIC_AUTH_TOKEN",
      });
      return base(command, args);
    });
    const { result } = renderHook(() => useAppController());
    let removal!: Promise<void>;
    act(() => { removal = result.current.removeToolConfig("claude", "Claude Code"); });
    await act(async () => result.current.resolveConfirmDialog(true));
    await waitFor(() => expect(result.current.confirmDialog?.mode).toBe("notice"));
    expect(result.current.confirmDialog?.hint).toContain("ANTHROPIC_BASE_URL, ANTHROPIC_AUTH_TOKEN");
    await act(async () => {
      result.current.resolveConfirmDialog(true);
      await removal;
    });
  });

  it("preserves remaining menu preferences and refreshes Codex across removal, reload, and next apply", async () => {
    setVisibleTools(["codex", "claude", "claude-desktop", "opencode"]);
    const base = vi.mocked(invoke).getMockImplementation()!;
    const configured: Record<string, boolean> = {
      codex: true,
      claude: true,
      "claude-desktop": true,
      opencode: true,
    };
    let diskDesktopMapping: Record<string, string> | undefined = { main: "gemini-4-neon", opus: "gpt-6.2-astra" };
    let diskOpenCodeProtocol = "anthropic_messages";
    const appliedPayloads: Array<Record<string, unknown>> = [];

    vi.mocked(invoke).mockImplementation(async (command, args) => {
      if (command === "check_tool_config") {
        const tool = (args as { tool: string }).tool;
        if (tool === "codex") return configStatus("codex", configured.codex, { model_sync_policy: "catalog" });
        if (tool === "claude-desktop") {
          return configStatus("claude-desktop", configured["claude-desktop"], configured["claude-desktop"] && diskDesktopMapping
            ? { tool_model_mapping: JSON.stringify(diskDesktopMapping) }
            : {});
        }
        if (tool === "opencode") {
          return configStatus("opencode", configured.opencode, {
            tool_protocol: configured.opencode ? diskOpenCodeProtocol : "openai_responses",
          });
        }
        if (tool === "claude") {
          return configStatus("claude", configured.claude, {});
        }
      }
      if (command === "execute_tool_config_operation") {
        const input = args as {
          tool: string;
          action: "apply" | "remove";
          protocol?: string;
          claudeModelSettings?: Record<string, string>;
          toolModelMapping?: Record<string, string>;
        };
        if (input.action === "remove") {
          configured[input.tool] = false;
          if (input.tool === "claude-desktop") diskDesktopMapping = undefined;
          if (input.tool === "opencode") diskOpenCodeProtocol = "openai_responses";
          return { result: configStatus(input.tool, false) };
        }
        appliedPayloads.push(input);
        configured[input.tool] = true;
        if (input.tool === "claude-desktop") diskDesktopMapping = input.toolModelMapping ?? {};
        if (input.tool === "opencode" && input.protocol) diskOpenCodeProtocol = input.protocol;
        return { result: configStatus(input.tool, true) };
      }
      return base(command, args);
    });

    const first = renderHook(() => useAppController());
    await waitFor(() => expect(first.result.current.toolConfigChecking).toBe(false));
    expect(first.result.current.savedDesktopMapping).toMatchObject({ main: "gemini-4-neon", opus: "gpt-6.2-astra" });
    expect(first.result.current.toolProtocolSelections.opencode).toBe("anthropic_messages");

    // Configure Claude Code with custom model settings first.
    act(() => first.result.current.changeClaudeModelSettings({
      ...DEFAULT_CLAUDE_MODEL_SETTINGS,
      main: "claude-opus-4-6",
      haiku: "claude-haiku-4-5",
    }));
    await act(() => first.result.current.applyToolConfig("claude", "Claude Code"));
    expect(first.result.current.claudeModelSettings).toMatchObject({
      main: "claude-opus-4-6",
      haiku: "claude-haiku-4-5",
    });

    // Remove / restore defaults for all four tools one by one.
    for (const [tool, title] of [
      ["codex", "ChatGPT"],
      ["claude-desktop", "Claude Desktop"],
      ["claude", "Claude Code"],
      ["opencode", "OpenCode"],
    ] as const) {
      let removal!: Promise<void>;
      act(() => { removal = first.result.current.removeToolConfig(tool, title); });
      await act(async () => first.result.current.resolveConfirmDialog(true));
      await waitFor(() => expect(first.result.current.confirmDialog?.mode).toBe("notice"));
      await act(async () => {
        first.result.current.resolveConfirmDialog(true);
        await removal;
      });
    }

    // All CONST menu preferences remain intact immediately after removal.
    expect(first.result.current.savedDesktopMapping).toMatchObject({ main: "gemini-4-neon", opus: "gpt-6.2-astra" });
    expect(first.result.current.desktopMappingChanged).toBe(false);
    expect(first.result.current.claudeModelSettings).toMatchObject({ main: "claude-opus-4-6", haiku: "claude-haiku-4-5" });
    expect(first.result.current.claudeModelDraft).toMatchObject({ main: "claude-opus-4-6", haiku: "claude-haiku-4-5" });
    expect(first.result.current.toolProtocolSelections.opencode).toBe("anthropic_messages");

    // Unmount and remount (simulating CONST app restart while all tools remain unconfigured).
    first.unmount();
    const second = renderHook(() => useAppController());
    await waitFor(() => expect(second.result.current.toolConfigChecking).toBe(false));
    expect(second.result.current.savedDesktopMapping).toMatchObject({ main: "gemini-4-neon", opus: "gpt-6.2-astra" });
    expect(second.result.current.claudeModelSettings).toMatchObject({ main: "claude-opus-4-6", haiku: "claude-haiku-4-5" });
    expect(second.result.current.claudeModelDraft).toMatchObject({ main: "claude-opus-4-6", haiku: "claude-haiku-4-5" });
    expect(second.result.current.toolProtocolSelections.opencode).toBe("anthropic_messages");

    // Editing menu preferences while tools are unconfigured persists immediately without triggering
    // full-dock status refreshes or Codex session scans, and survives app restart.
    vi.mocked(invoke).mockClear();
    act(() => {
      second.result.current.changeDesktopMapping({
        ...DEFAULT_CLAUDE_MODEL_SETTINGS,
        sonnet: "claude-sonnet-4-6",
      });
      second.result.current.changeClaudeModelSettings({
        ...DEFAULT_CLAUDE_MODEL_SETTINGS,
        opus: "claude-opus-4-6",
      });
      second.result.current.changeToolProtocolSelection("opencode", "openai_chat");
    });
    expect(vi.mocked(invoke).mock.calls.some(([command]) => (
      command === "check_tool_config" || command === "scan_codex_session_history"
    ))).toBe(false);
    expect(second.result.current.desktopMappingChanged).toBe(false);
    expect(second.result.current.savedDesktopMapping.sonnet).toBe("claude-sonnet-4-6");
    expect(second.result.current.claudeModelSettings.opus).toBe("claude-opus-4-6");
    expect(second.result.current.claudeModelDraft.opus).toBe("claude-opus-4-6");
    expect(second.result.current.toolProtocolSelections.opencode).toBe("openai_chat");

    // Remount to prove unconfigured edits survive restart before ever being applied.
    second.unmount();
    const third = renderHook(() => useAppController());
    await waitFor(() => expect(third.result.current.toolConfigChecking).toBe(false));
    expect(third.result.current.savedDesktopMapping.sonnet).toBe("claude-sonnet-4-6");
    expect(third.result.current.claudeModelSettings.opus).toBe("claude-opus-4-6");
    expect(third.result.current.toolProtocolSelections.opencode).toBe("openai_chat");

    // Restore original custom preferences and verify left-click useTool re-applies them.
    act(() => {
      third.result.current.changeDesktopMapping({
        ...DEFAULT_CLAUDE_MODEL_SETTINGS,
        main: "gemini-4-neon",
        opus: "gpt-6.2-astra",
      });
      third.result.current.changeClaudeModelSettings({
        ...DEFAULT_CLAUDE_MODEL_SETTINGS,
        main: "claude-opus-4-6",
        haiku: "claude-haiku-4-5",
      });
      third.result.current.changeToolProtocolSelection("opencode", "anthropic_messages");
    });

    // Next configure re-applies all preserved menu choices (including via left-click useTool).
    appliedPayloads.length = 0;
    await act(() => third.result.current.useTool("codex", "ChatGPT", false));
    await act(() => third.result.current.useTool("claude-desktop", "Claude Desktop", false));
    await act(() => third.result.current.applyToolConfig("claude", "Claude Code"));
    await act(() => third.result.current.applyToolConfig("opencode", "OpenCode"));
    expect(appliedPayloads).toEqual([
      expect.objectContaining({ tool: "codex", protocol: "openai_responses", restart: true }),
      expect.objectContaining({ tool: "claude-desktop", toolModelMapping: { main: "gemini-4-neon", opus: "gpt-6.2-astra" }, restart: true }),
      expect.objectContaining({
        tool: "claude",
        claudeModelSettings: expect.objectContaining({ main: "claude-opus-4-6", haiku: "claude-haiku-4-5" }),
      }),
      expect.objectContaining({ tool: "opencode", protocol: "anthropic_messages" }),
    ]);
  });

  it("preserves CONST tool menu choices across batch removal and applies them on batch configure", async () => {
    setVisibleTools(["codex", "claude", "claude-desktop", "opencode"]);
    const base = vi.mocked(invoke).getMockImplementation()!;
    const configured: Record<string, boolean> = {
      codex: true,
      claude: true,
      "claude-desktop": true,
      opencode: true,
    };
    const batchApplied: Array<Record<string, unknown>> = [];

    vi.mocked(invoke).mockImplementation(async (command, args) => {
      if (command === "check_tool_config") {
        const tool = (args as { tool: string }).tool;
        const isManaged = Boolean(configured[tool]);
        const details: Record<string, string> = { program_located: String(tool in configured) };
        if (tool === "codex") details.model_sync_policy = "catalog";
        if (tool === "claude-desktop" && isManaged) details.tool_model_mapping = JSON.stringify({ opus: "gpt-6.2-astra" });
        if (tool === "opencode") details.tool_protocol = isManaged ? "anthropic_messages" : "openai_responses";
        return configStatus(tool, isManaged, details);
      }
      if (command === "execute_tool_config_operation") {
        const input = args as { tool: string; action: "apply" | "remove" };
        if (input.action === "remove") {
          configured[input.tool] = false;
          return { result: configStatus(input.tool, false) };
        }
        batchApplied.push(input as Record<string, unknown>);
        configured[input.tool] = true;
        return { result: configStatus(input.tool, true) };
      }
      return base(command, args);
    });

    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(result.current.toolConfigChecking).toBe(false));
    act(() => result.current.changeClaudeModelSettings({
      ...DEFAULT_CLAUDE_MODEL_SETTINGS,
      main: "claude-sonnet-4-6",
    }));
    await act(() => result.current.applyToolConfig("claude", "Claude Code"));
    batchApplied.length = 0;

    // Batch remove all configured tools.
    let batchRemove!: Promise<void>;
    act(() => { batchRemove = result.current.removeConfiguredTools(); });
    await waitFor(() => expect(result.current.confirmDialog).not.toBeNull());
    await act(async () => {
      result.current.resolveConfirmDialog(true);
      await batchRemove;
    });
    expect(result.current.savedDesktopMapping.opus).toBe("gpt-6.2-astra");
    expect(result.current.claudeModelSettings.main).toBe("claude-sonnet-4-6");
    expect(result.current.toolProtocolSelections.opencode).toBe("anthropic_messages");

    // Batch configure re-applies preserved preferences to the now-unconfigured tools.
    let batchConfigure!: Promise<void>;
    act(() => { batchConfigure = result.current.configureLocatedTools(); });
    await waitFor(() => expect(result.current.confirmDialog).not.toBeNull());
    await act(async () => {
      result.current.resolveConfirmDialog(true);
      await batchConfigure;
    });
    expect(batchApplied).toEqual(expect.arrayContaining([
      expect.objectContaining({ tool: "codex", protocol: "openai_responses" }),
      expect.objectContaining({ tool: "claude-desktop", toolModelMapping: { opus: "gpt-6.2-astra" } }),
      expect.objectContaining({ tool: "claude", claudeModelSettings: expect.objectContaining({ main: "claude-sonnet-4-6" }) }),
      expect.objectContaining({ tool: "opencode", protocol: "anthropic_messages" }),
    ]));
  });

  it("preserves stored Claude Desktop mapping across repair and incomplete managed state, and avoids stale-closure clobber during removal", async () => {
    // 1. Repair state with active=true + tool_model_mapping="{}" must NOT wipe storedDesktopMapping,
    //    and incomplete managed state (has_managed_config=true, omitted mapping) still sends it on apply.
    localStorage.setItem(CLAUDE_DESKTOP_MODEL_MAPPING_KEY, JSON.stringify({ main: "gemini-4-neon" }));
    setVisibleTools(["claude-desktop"]);
    const base = vi.mocked(invoke).getMockImplementation()!;
    let desktopDetails: Record<string, string> = {
      has_managed_config: "true",
      tool_model_mapping_needs_repair: "true",
      tool_model_mapping: "{}",
    };
    const desktopApplies: Array<Record<string, string> | undefined> = [];
    vi.mocked(invoke).mockImplementation(async (command, args) => {
      if (command === "check_tool_config" && (args as { tool: string }).tool === "claude-desktop") {
        return configStatus("claude-desktop", false, desktopDetails);
      }
      if (command === "execute_tool_config_operation") {
        desktopApplies.push((args as { toolModelMapping?: Record<string, string> }).toolModelMapping);
        return { result: configStatus("claude-desktop", true) };
      }
      return base(command, args);
    });
    const first = renderHook(() => useAppController());
    await waitFor(() => expect(first.result.current.toolConfigChecking).toBe(false));
    expect(first.result.current.savedDesktopMapping.main).toBe("gemini-4-neon");
    await act(() => first.result.current.applyToolConfig("claude-desktop", "Claude Desktop"));
    expect(desktopApplies[0]).toEqual({ main: "gemini-4-neon" });

    // Incomplete managed state (has_managed_config="true", omitted tool_model_mapping) still applies stored mapping.
    desktopDetails = { has_managed_config: "true" };
    first.unmount();
    const second = renderHook(() => useAppController());
    await waitFor(() => expect(second.result.current.toolConfigChecking).toBe(false));
    expect(second.result.current.savedDesktopMapping.main).toBe("gemini-4-neon");
    await act(() => second.result.current.applyToolConfig("claude-desktop", "Claude Desktop"));
    expect(desktopApplies[1]).toEqual({ main: "gemini-4-neon" });
    second.unmount();

    // 2. Stale-closure race: startup check resolves while removeToolConfig confirmation dialog is open.
    setVisibleTools(["codex"]);
    let releaseInitialCheck!: (status: ToolApplyResult) => void;
    let codexRemoved = false;
    vi.mocked(invoke).mockImplementation(async (command, args) => {
      if (command === "check_tool_config" && (args as { tool: string }).tool === "codex") {
        if (!codexRemoved && !releaseInitialCheck) {
          return new Promise<ToolApplyResult>((resolve) => { releaseInitialCheck = resolve; });
        }
        return configStatus("codex", !codexRemoved, { model_sync_policy: "catalog" });
      }
      if (command === "execute_tool_config_operation") {
        codexRemoved = true;
        return { result: configStatus("codex", false) };
      }
      return base(command, args);
    });
    const third = renderHook(() => useAppController());
    await waitFor(() => expect(releaseInitialCheck).toBeDefined());
    // User triggers removal BEFORE the initial startup check resolves.
    let removal!: Promise<void>;
    act(() => { removal = third.result.current.removeToolConfig("codex", "ChatGPT"); });
    await act(async () => releaseInitialCheck(configStatus("codex", true, { model_sync_policy: "catalog" })));
    await waitFor(() => expect(third.result.current.toolConfigStatuses.codex?.already_configured).toBe(true));
    await act(async () => third.result.current.resolveConfirmDialog(true));
    await waitFor(() => expect(third.result.current.confirmDialog?.mode).toBe("notice"));
    await act(async () => {
      third.result.current.resolveConfirmDialog(true);
      await removal;
    });
    expect(toolHasManagedConfig(third.result.current.toolConfigStatuses.codex)).toBe(false);
    expect(vi.mocked(invoke).mock.calls.filter(([cmd]) => cmd === "execute_tool_config_operation").pop()?.[1])
      .toMatchObject({ tool: "codex", action: "remove" });
  });

  it("keeps edited drafts on incomplete removal and preserves unapplied drafts during batch repair of partially configured tools", async () => {
    setVisibleTools(["claude", "claude-desktop", "opencode"]);
    const base = vi.mocked(invoke).getMockImplementation()!;
    let residualManaged = true;
    const batchApplies: Array<Record<string, unknown>> = [];
    vi.mocked(invoke).mockImplementation(async (command, args) => {
      if (command === "check_tool_config") {
        const tool = (args as { tool: string }).tool;
        if (tool === "claude-desktop") {
          return configStatus("claude-desktop", false, {
            program_located: "true",
            has_managed_config: String(residualManaged),
            tool_model_mapping: JSON.stringify({ main: "gemini-4-neon" }),
          });
        }
        if (tool === "claude") {
          return configStatus("claude", false, {
            program_located: "true",
            has_managed_config: String(residualManaged),
          });
        }
        if (tool === "opencode") {
          return configStatus("opencode", false, {
            program_located: "true",
            has_managed_config: String(residualManaged),
            tool_protocol: "openai_chat",
          });
        }
        return configStatus(tool, false, { program_located: "false" });
      }
      if (command === "execute_tool_config_operation") {
        const input = args as { tool: string; action: "apply" | "remove" };
        if (input.action === "remove") {
          return { result: configStatus(input.tool, false) };
        }
        batchApplies.push(input as Record<string, unknown>);
        return { result: configStatus(input.tool, true) };
      }
      return base(command, args);
    });

    const { result } = renderHook(() => useAppController());
    await waitFor(() => expect(result.current.toolConfigChecking).toBe(false));

    // Edit drafts while tools still have managed config on disk.
    act(() => {
      result.current.changeDesktopMapping({ ...DEFAULT_CLAUDE_MODEL_SETTINGS, main: "gpt-6.2-astra" });
      result.current.changeClaudeModelSettings({ ...DEFAULT_CLAUDE_MODEL_SETTINGS, main: "claude-opus-4-6" });
      result.current.changeToolProtocolSelection("opencode", "anthropic_messages");
    });
    expect(result.current.desktopMappingChanged).toBe(true);
    expect(result.current.claudeModelDraft.main).toBe("claude-opus-4-6");
    expect(result.current.claudeModelSettings.main).toBe("");

    // Incomplete removal (residual managed config still detected) keeps edited drafts & pending flags intact.
    let removal!: Promise<void>;
    act(() => { removal = result.current.removeToolConfig("claude-desktop", "Claude Desktop"); });
    await act(async () => result.current.resolveConfirmDialog(true));
    await waitFor(() => expect(result.current.confirmDialog?.mode).toBe("notice"));
    await act(async () => {
      result.current.resolveConfirmDialog(true);
      await removal;
    });
    expect(result.current.desktopMappingDraft?.main).toBe("gpt-6.2-astra");
    expect(result.current.desktopMappingChanged).toBe(true);

    // Batch configure on partially configured tools repairs disk using applied settings without wiping drafts.
    let batchConfigure!: Promise<void>;
    act(() => { batchConfigure = result.current.configureLocatedTools(); });
    await waitFor(() => expect(result.current.confirmDialog).not.toBeNull());
    await act(async () => {
      result.current.resolveConfirmDialog(true);
      await batchConfigure;
    });
    expect(batchApplies).toEqual(expect.arrayContaining([
      expect.objectContaining({ tool: "claude", claudeModelSettings: expect.objectContaining({ main: "" }) }),
      expect.objectContaining({ tool: "opencode", protocol: "openai_chat" }),
    ]));
    expect(result.current.claudeModelDraft.main).toBe("claude-opus-4-6");
    expect(result.current.desktopMappingDraft?.main).toBe("gpt-6.2-astra");
    expect(result.current.toolProtocolSelections.opencode).toBe("anthropic_messages");

    // Complete removal of Claude Desktop with an unapplied draft preserves the edited draft instead of reverting to the pre-removal disk mapping.
    residualManaged = false;
    let completeRemoval!: Promise<void>;
    act(() => { completeRemoval = result.current.removeToolConfig("claude-desktop", "Claude Desktop"); });
    await act(async () => result.current.resolveConfirmDialog(true));
    await waitFor(() => expect(result.current.confirmDialog?.mode).toBe("notice"));
    await act(async () => {
      result.current.resolveConfirmDialog(true);
      await completeRemoval;
    });
    expect(result.current.savedDesktopMapping.main).toBe("gpt-6.2-astra");
    expect(result.current.desktopMappingDraft).toBeNull();
    expect(JSON.parse(localStorage.getItem(CLAUDE_DESKTOP_MODEL_MAPPING_KEY) ?? "{}")).toMatchObject({ main: "gpt-6.2-astra" });
  });
});
