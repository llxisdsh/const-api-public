import type { ModelCompatibilityPolicyState } from "./appTypes";

export const CLAUDE_MODEL_AUTO = "";
const LEGACY_CLAUDE_MODEL_FOLLOW_MAIN = "__const_follow_main__";

export type ClaudeModelSettings = {
  main: string;
  opus: string;
  fable: string;
  sonnet: string;
  haiku: string;
};

export const DEFAULT_CLAUDE_MODEL_SETTINGS: ClaudeModelSettings = {
  main: CLAUDE_MODEL_AUTO,
  opus: CLAUDE_MODEL_AUTO,
  fable: CLAUDE_MODEL_AUTO,
  sonnet: CLAUDE_MODEL_AUTO,
  haiku: CLAUDE_MODEL_AUTO,
};

export const CLAUDE_MODEL_SETTINGS_KEY = "const-api:claude-model-settings:v1";
export const CLAUDE_DESKTOP_MODEL_MAPPING_KEY = "const-api:claude-desktop-model-mapping:v1";

export function claudeModelListStatus(
  policy: Pick<ModelCompatibilityPolicyState, "status" | "syncError" | "platformSyncAvailable" | "localModelReadinessPending">,
  expectsPlatform: boolean,
  accountReady = true,
): ModelCompatibilityPolicyState["status"] {
  if (!accountReady) return "loading";
  // A usable local policy may still be returned when the platform read failed.
  if (policy.status === "ready" && (policy.syncError || (expectsPlatform && policy.platformSyncAvailable === false))) {
    return "error";
  }
  if (policy.status === "ready" && policy.localModelReadinessPending) return "loading";
  return policy.status;
}

function normalizedChoice(value: unknown) {
  const model = typeof value === "string" ? value.trim() : CLAUDE_MODEL_AUTO;
  return model === LEGACY_CLAUDE_MODEL_FOLLOW_MAIN ? CLAUDE_MODEL_AUTO : model;
}

export function normalizeClaudeModelSettings(value: unknown): ClaudeModelSettings {
  if (!value || typeof value !== "object" || Array.isArray(value)) {
    return { ...DEFAULT_CLAUDE_MODEL_SETTINGS };
  }
  const candidate = value as Partial<Record<keyof ClaudeModelSettings, unknown>>;
  return {
    main: normalizedChoice(candidate.main),
    opus: normalizedChoice(candidate.opus),
    fable: normalizedChoice(candidate.fable),
    sonnet: normalizedChoice(candidate.sonnet),
    haiku: normalizedChoice(candidate.haiku),
  };
}

export function desktopMappingFromStatus(encoded?: string): ClaudeModelSettings {
  if (encoded) {
    try { return normalizeClaudeModelSettings(JSON.parse(encoded)); } catch { /* Older or incomplete status. */ }
  }
  return { ...DEFAULT_CLAUDE_MODEL_SETTINGS };
}

export function readClaudeModelSettings(): ClaudeModelSettings {
  if (typeof window === "undefined") return { ...DEFAULT_CLAUDE_MODEL_SETTINGS };
  try {
    const stored = window.localStorage.getItem(CLAUDE_MODEL_SETTINGS_KEY);
    return normalizeClaudeModelSettings(stored ? JSON.parse(stored) : null);
  } catch {
    return { ...DEFAULT_CLAUDE_MODEL_SETTINGS };
  }
}

export function writeClaudeModelSettings(settings: ClaudeModelSettings) {
  if (typeof window === "undefined") return;
  try {
    window.localStorage.setItem(
      CLAUDE_MODEL_SETTINGS_KEY,
      JSON.stringify(normalizeClaudeModelSettings(settings)),
    );
  } catch {
    // UI preferences are best-effort; tool configuration remains authoritative.
  }
}

export function readClaudeDesktopModelMapping(): ClaudeModelSettings | null {
  if (typeof window === "undefined") return null;
  try {
    const stored = window.localStorage.getItem(CLAUDE_DESKTOP_MODEL_MAPPING_KEY);
    return stored ? normalizeClaudeModelSettings(JSON.parse(stored)) : null;
  } catch {
    return null;
  }
}

export function writeClaudeDesktopModelMapping(settings: ClaudeModelSettings) {
  if (typeof window === "undefined") return;
  try {
    window.localStorage.setItem(
      CLAUDE_DESKTOP_MODEL_MAPPING_KEY,
      JSON.stringify(normalizeClaudeModelSettings(settings)),
    );
  } catch {
    // UI preferences are best-effort; tool configuration remains authoritative.
  }
}

export function claudeModelSettingsEqual(
  left: ClaudeModelSettings,
  right: ClaudeModelSettings,
) {
  return left.main === right.main
    && left.opus === right.opus
    && left.fable === right.fable
    && left.sonnet === right.sonnet
    && left.haiku === right.haiku;
}
