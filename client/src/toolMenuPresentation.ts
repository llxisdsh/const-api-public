import { tr } from "./i18n";
import {
  TOOL_CATALOG,
  toolCatalogEntry,
  type ToolModelSyncPolicy,
  type ToolProtocolId,
} from "./toolCatalog";

export type ToolConfigTone = "ready" | "pending" | "error" | "missing" | "unknown";
export const TOOL_PROTOCOL_SELECTIONS_STORAGE_KEY = "const-api:tool-protocol-selections:v1";

const nativeResetNotes: Partial<Record<string, string>> = {
  codex: "toolOperations.cleanup.codex",
  claude: "toolOperations.cleanup.claude",
  "claude-desktop": "toolOperations.cleanup.claudeDesktop",
  gemini: "toolOperations.cleanup.gemini",
};

export function toolRemovalCopy(tool?: string) {
  const note = tool ? nativeResetNotes[tool] : undefined;
  return {
    note,
    action: note ? "toolOperations.actions.restoreDefaults" : "toolOperations.actions.removeConfiguration",
    title: note ? "toolOperations.dialogs.restoreDefaultsTitle" : "toolOperations.dialogs.removeTitle",
  };
}

export type { ToolModelSyncPolicy, ToolProtocolId } from "./toolCatalog";

export const TOOL_PROTOCOL_OPTIONS: Record<ToolProtocolId, { label: string; surface: string }> = {
  openai_responses: { label: "Responses", surface: "/v1" },
  openai_chat: { label: "Chat", surface: "/v1" },
  anthropic_messages: { label: "Messages", surface: "/anthropic" },
  gemini_native: { label: "Gemini", surface: "/gemini" },
};

export const TOOL_PROTOCOLS_BY_TOOL: Record<string, readonly ToolProtocolId[]> =
  Object.fromEntries(Object.values(TOOL_CATALOG).map((tool) => [tool.tool, tool.protocols]));

export const DEFAULT_TOOL_PROTOCOLS: Record<string, ToolProtocolId> =
  Object.fromEntries(Object.values(TOOL_CATALOG).map((tool) => [tool.tool, tool.defaultProtocol]));

export function toolProtocolId(value: string | undefined): ToolProtocolId | null {
  if (value && Object.prototype.hasOwnProperty.call(TOOL_PROTOCOL_OPTIONS, value)) {
    return value as ToolProtocolId;
  }
  return null;
}

export function readToolProtocolSelections(): Record<string, ToolProtocolId> {
  const selections: Record<string, ToolProtocolId> = { ...DEFAULT_TOOL_PROTOCOLS };
  if (typeof window === "undefined") return selections;
  try {
    const raw = window.localStorage.getItem(TOOL_PROTOCOL_SELECTIONS_STORAGE_KEY);
    if (!raw) return selections;
    const parsed = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return selections;
    for (const [tool, value] of Object.entries(parsed as Record<string, unknown>)) {
      const protocol = typeof value === "string" ? toolProtocolId(value) : null;
      if (protocol && TOOL_PROTOCOLS_BY_TOOL[tool]?.includes(protocol)) {
        selections[tool] = protocol;
      }
    }
  } catch {
    // Fall back to catalog defaults on malformed preference storage.
  }
  return selections;
}

export function writeToolProtocolSelections(selections: Record<string, ToolProtocolId>) {
  if (typeof window === "undefined") return;
  try {
    const normalized: Record<string, ToolProtocolId> = {};
    for (const [tool, value] of Object.entries(selections)) {
      const protocol = toolProtocolId(value);
      if (protocol && TOOL_PROTOCOLS_BY_TOOL[tool]?.includes(protocol)) {
        normalized[tool] = protocol;
      }
    }
    window.localStorage.setItem(TOOL_PROTOCOL_SELECTIONS_STORAGE_KEY, JSON.stringify(normalized));
  } catch {
    // UI preferences are best-effort; tool configuration remains authoritative.
  }
}

export function toolProtocolMenuState(
  tool: string,
  selectedProtocol?: ToolProtocolId | null,
  configuredProtocol?: ToolProtocolId | null,
) {
  const protocols = TOOL_PROTOCOLS_BY_TOOL[tool] ?? [DEFAULT_TOOL_PROTOCOLS[tool] ?? "openai_chat"];
  const selected = selectedProtocol && protocols.includes(selectedProtocol)
    ? selectedProtocol
    : DEFAULT_TOOL_PROTOCOLS[tool] ?? protocols[0];
  const configured = configuredProtocol && protocols.includes(configuredProtocol)
    ? configuredProtocol
    : null;
  const fixed = protocols.length <= 1;
  const perModel = toolCatalogEntry(tool)?.protocolScope === "model";
  const changed = Boolean(configured && configured !== selected);
  const suffix = changed
    ? ` · ${tr("labels.toolMenu.pendingApply")}`
    : fixed
      ? ` · ${tr("labels.toolMenu.fixed")}`
      : "";
  return {
    protocols,
    selected,
    configured,
    fixed,
    perModel,
    changed,
    summary: `${TOOL_PROTOCOL_OPTIONS[selected].label}${suffix}`,
  };
}

type ToolConfigStatusLike = {
  already_configured?: boolean;
  files?: string[];
  details?: Record<string, string>;
  file_statuses?: Array<{
    path: string;
    already_configured?: boolean;
  }>;
};

// Presence drives the dot; readiness still drives configuration/launch.
// Older runtimes only return already_configured, so retain that fallback.
export function toolHasManagedConfig(status: ToolConfigStatusLike | null | undefined): boolean {
  return Boolean(status?.already_configured || status?.details?.has_managed_config === "true");
}

export function toolConfigCapabilityWarning(status: ToolConfigStatusLike | null | undefined): string | undefined {
  const skills = [
    status?.details?.image_skill === "user_managed" && tr("toolOperations.imageSkillUserManaged"),
    status?.details?.session_skill === "user_managed" && tr("toolOperations.sessionSkillUserManaged"),
    status?.details?.search_skill === "user_managed" && tr("toolOperations.searchSkillUserManaged"),
  ].filter(Boolean);
  if (skills.length) return skills.join(" ");
  const models = status?.details?.trae_image_input_limited?.trim();
  return models ? tr("toolOperations.traeImageInputLimited", { models }) : undefined;
}

export function toolConfigCheckFailed<T extends ToolConfigStatusLike>(status: T | null | undefined) {
  if (!status) return null;
  return {
    ...status,
    already_configured: false,
    details: {
      ...status.details,
      has_managed_config: String(toolHasManagedConfig(status)),
      config_check_failed: "true",
    },
  };
}

export type ToolPrimaryAction = "locate" | "configure_and_launch" | "launch";

export function toolPrimaryAction(
  configStatus: ToolConfigStatusLike | null | undefined,
  configurationChanged = false,
): ToolPrimaryAction {
  if (configStatus?.details?.program_located === "false") return "locate";
  if (!configStatus?.already_configured || configurationChanged) return "configure_and_launch";
  return "launch";
}

export function toolConfigurationActionKey(
  configStatus: ToolConfigStatusLike | null | undefined,
): "access.configure" | "access.reconfigure" {
  return toolHasManagedConfig(configStatus) ? "access.reconfigure" : "access.configure";
}

export function toolSyncsModelsOnLaunch(
  configStatus: ToolConfigStatusLike | null | undefined,
): boolean {
  const policy = configStatus?.details?.model_sync_policy as ToolModelSyncPolicy | undefined;
  return policy === "selected" || policy === "catalog";
}

export function toolConfigDetailState(
  configStatus: ToolConfigStatusLike | null | undefined,
  checking: boolean,
  configurationChanged = false,
) {
  const paths = Array.from(new Set([
    ...(configStatus?.file_statuses?.map((file) => file.path) ?? []),
    ...(configStatus?.files ?? []),
  ].filter(Boolean)));
  const programMissing = configStatus?.details?.program_located === "false";
  const checkFailed = configStatus === null || configStatus?.details?.config_check_failed === "true";
  const externalLaunchWarning = configStatus?.details?.external_launch_warning;
  const status = configStatus === undefined
    ? checking ? tr("labels.toolMenu.checking") : tr("labels.toolMenu.waitingCheck")
    : checkFailed
      ? tr("labels.toolMenu.checkFailed")
      : programMissing
        ? tr("labels.toolMenu.programMissing")
        : configurationChanged
          ? tr("labels.toolMenu.configurationPending")
          : configStatus?.already_configured
            ? externalLaunchWarning
              ? tr("labels.toolMenu.configuredRisk")
              : tr("labels.toolMenu.configured")
            : toolHasManagedConfig(configStatus)
              ? tr("labels.toolMenu.configurationIncomplete")
              : tr("labels.toolMenu.needsConfiguration");
  const tone: ToolConfigTone = configStatus === undefined
    ? "unknown"
    : checkFailed
      ? "error"
      : programMissing
      ? "missing"
      : configStatus?.already_configured && !configurationChanged
        ? "ready"
        : "pending";
  return {
    status,
    tone,
    primaryPath: paths[0] ?? tr("labels.toolMenu.fileMissing"),
    fileCount: paths.length,
    externalLaunchWarning,
    capabilityWarning: toolConfigCapabilityWarning(configStatus),
  };
}
