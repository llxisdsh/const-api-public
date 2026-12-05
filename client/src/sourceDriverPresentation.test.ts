import { beforeAll, describe, expect, it } from "vitest";

import { subscriptionProviderLabel } from "./appHelpers";
import { changeAppLanguage, initializeI18n } from "./i18n";
import { sourceDriverById } from "./sourceDrivers";
import {
  channelDisplayName,
  sourceDriverActionLabel,
  sourceDriverDescription,
  sourceDriverDisplayName,
  sourceDriverTitle,
} from "./sourceDriverPresentation";

beforeAll(async () => {
  await initializeI18n();
});

describe("source driver presentation", () => {
  const driver = sourceDriverById("openai_subscription");

  it("localizes manifest copy without changing the manifest", async () => {
    await changeAppLanguage("en-US");
    expect(sourceDriverTitle(driver)).toBe("OpenAI Account Subscription");
    expect(sourceDriverTitle(sourceDriverById("xai_api"))).toBe("xAI Official API");
    expect(sourceDriverTitle(sourceDriverById("vllm"))).toBe("vLLM Local Runtime");
    expect(sourceDriverDescription(driver)).toContain("ChatGPT");
    expect(sourceDriverActionLabel(driver)).toBe("Connect");
    expect(driver.title).toBe("OpenAI 账号订阅");
  });

  it("keeps custom channel names and localizes only the manifest default", async () => {
    await changeAppLanguage("en-US");
    expect(sourceDriverDisplayName(driver, driver.title)).toBe("OpenAI Account Subscription");
    expect(sourceDriverDisplayName(driver, "My subscription")).toBe("My subscription");
  });

  it("recognizes existing Cursor defaults without renaming a user's channel or the Grok CLI driver", async () => {
    const build = sourceDriverById("cursor_subscription");
    const cli = sourceDriverById("grok_subscription");
    for (const language of ["zh-CN", "en-US"] as const) {
      await changeAppLanguage(language);
      for (const stored of ["Cursor 账号订阅", "Cursor Account Subscription", "Grok Build Account Subscription"]) {
        expect(sourceDriverDisplayName(build, stored)).toBe(sourceDriverTitle(build));
      }
      expect(sourceDriverDisplayName(build, "Cursor Team A")).toBe("Cursor Team A");
      expect(sourceDriverTitle(build)).toContain("Grok Build");
      expect(sourceDriverTitle(cli)).not.toContain("Build");
      expect(sourceDriverDescription(cli)).toContain("Grok CLI");
    }
  });

  it("shows the localized title for names the importer stored, not a user's own name", async () => {
    const stored = [
      ["openai_subscription", "OpenAI Account Subscription"],
      ["claude_subscription", "Claude Account Subscription"],
      ["gemini_subscription", "Antigravity Account Subscription"],
      ["grok_subscription", "Grok Account Subscription"],
      ["kiro_subscription", "Kiro Account Subscription"],
      ["cursor_subscription", "Grok Build Account Subscription"],
      ["opencode_console", "OpenCode Console Subscription"],
      ["opendesign_subscription", "OpenDesign Account Subscription"],
    ] as const;
    for (const language of ["zh-CN", "en-US"] as const) {
      await changeAppLanguage(language);
      for (const [id, name] of stored) {
        const channelDriver = sourceDriverById(id);
        const displayName = channelDisplayName({ id: "local", source_driver: id, name });
        expect(displayName).toBe(sourceDriverTitle(channelDriver));
        expect(subscriptionProviderLabel(channelDriver.subscriptionProvider!)).toBe(displayName);
      }
      // A default name belongs to its own driver only.
      expect(sourceDriverDisplayName(sourceDriverById("grok_subscription"), "OpenAI Account Subscription"))
        .toBe("OpenAI Account Subscription");
      expect(sourceDriverDisplayName(driver, "OpenAI Account Subscription · work"))
        .toBe("OpenAI Account Subscription · work");
    }
  });
});
