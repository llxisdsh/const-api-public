import { tr } from "./i18n";
import { sourceDriverById, type ChannelConfigV5, type SourceDriver } from "./sourceDrivers";

export function sourceDriverTitle(driver: SourceDriver) {
  return tr(`sourceDrivers.${driver.id}.title`, { defaultValue: driver.title });
}

export function sourceDriverDescription(driver: SourceDriver) {
  return tr(`sourceDrivers.${driver.id}.description`, { defaultValue: driver.description });
}

export function sourceDriverActionLabel(driver: SourceDriver) {
  const action = driver.actionLabel === "连接向导"
    ? "connect"
    : driver.actionLabel === "检测并添加"
      ? "detectAndAdd"
      : "add";
  return tr(`sourceDrivers.actions.${action}`, { defaultValue: driver.actionLabel });
}

// Names the client itself stored when it created these channels (the Rust
// importer's default names and earlier Cursor presets). They are not a user's
// choice, so the list shows the localized title instead. Any other name wins.
const STORED_DEFAULT_NAMES: Readonly<Partial<Record<SourceDriver["id"], readonly string[]>>> = {
  openai_subscription: ["OpenAI Account Subscription"],
  claude_subscription: ["Claude Account Subscription"],
  gemini_subscription: ["Antigravity Account Subscription"],
  grok_subscription: ["Grok Account Subscription"],
  kiro_subscription: ["Kiro Account Subscription"],
  cursor_subscription: ["Cursor 账号订阅", "Cursor Account Subscription", "Grok Build Account Subscription"],
  opencode_console: ["OpenCode Console Subscription"],
  opendesign_subscription: ["OpenDesign Account Subscription"],
};

export function sourceDriverDisplayName(
  driver: SourceDriver,
  configuredName: string | null | undefined,
  fallback = "",
) {
  const name = configuredName?.trim();
  const storedDefault = !!name && (STORED_DEFAULT_NAMES[driver.id]?.includes(name) ?? false);
  return !name || name === driver.title || storedDefault ? sourceDriverTitle(driver) || fallback : name;
}

export function channelDisplayName(channel: Pick<ChannelConfigV5, "id" | "name" | "source_driver">) {
  return sourceDriverDisplayName(sourceDriverById(channel.source_driver), channel.name, channel.id);
}
