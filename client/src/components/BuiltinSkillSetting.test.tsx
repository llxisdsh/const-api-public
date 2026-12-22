import { invoke } from "@tauri-apps/api/core";
import { act, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { CopyField } from "../appTypes";
import { changeAppLanguage, tr } from "../i18n";
import { BuiltinSkillSetting } from "./BuiltinSkillSetting";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

afterEach(async () => {
  await changeAppLanguage("zh-CN");
});

describe("BuiltinSkillSetting", () => {
  it("only submits changed search credentials and allows undo before saving", async () => {
    const user = userEvent.setup();
    const onChange = vi.fn();
    vi.mocked(invoke).mockResolvedValueOnce({ Brave: true, Jina: false, Tavily: true }).mockResolvedValueOnce({});
    render(<BuiltinSkillSetting skill="search" checked={false} onChange={onChange} onOpenTools={vi.fn()} copiedField={null} onCopy={vi.fn()} />);
    await user.click(screen.getByRole("button", { name: tr("access.searchSources.title") }));
    const dialog = within(await screen.findByRole("dialog"));
    expect(dialog.getByText(/供应方和搜索服务可以看到搜索词/)).toBeInTheDocument();
    expect(dialog.queryByText(/Antigravity|本机订阅/)).not.toBeInTheDocument();
    const saved = await dialog.findByLabelText("Brave");
    expect(saved).toHaveValue("");
    expect(saved).toHaveAttribute("type", "password");
    const save = dialog.getByRole("button", { name: tr("common.save") });
    expect(save).toBeDisabled();
    const remove = () => dialog.getByRole("button", { name: tr("common.remove") + " · Brave" });
    await user.click(remove());
    expect(saved).toBeDisabled();
    await user.click(dialog.getByRole("button", { name: tr("common.cancel") + " · Brave" }));
    expect(save).toBeDisabled();
    await user.click(remove());
    await user.type(dialog.getByLabelText("Jina"), "fixture");
    await user.click(save);
    expect(invoke).toHaveBeenLastCalledWith("save_search_keys", { changes: { Brave: null, Jina: "fixture" } });
    expect(onChange).not.toHaveBeenCalled();
  });

  it("explains when to use search and changes only skill installation", async () => {
    const user = userEvent.setup();
    const onChange = vi.fn();
    render(<BuiltinSkillSetting skill="search" checked onChange={onChange} onOpenTools={vi.fn()} copiedField={null} onCopy={vi.fn()} />);
    const box = screen.getByRole("checkbox");
    expect(box).toBeChecked();
    expect(box).toHaveAccessibleDescription("工具自带的联网搜索不可用时，用 CONST 继续搜索。");
    await user.click(screen.getByText(tr("access.toolSearchSkill")));
    expect(onChange).not.toHaveBeenCalled();
    await user.click(box);
    expect(onChange).toHaveBeenCalledWith(false);
  });
  it("shows a pending change immediately and reverts if the saved setting stays unchanged", async () => {
    const user = userEvent.setup();
    let finish!: () => void;
    const saving = new Promise<void>((resolve) => { finish = resolve; });
    render(<BuiltinSkillSetting skill="session" checked onChange={() => saving}
      onOpenTools={vi.fn()} copiedField={null} onCopy={vi.fn()} />);
    const box = screen.getByRole("checkbox");
    await user.click(box);
    expect(box).not.toBeChecked();
    expect(box).toBeDisabled();
    await act(async () => { finish(); });
    expect(box).toBeChecked();
    expect(box).toBeEnabled();
  });

  it.each(["zh-CN", "en-US"] as const)("previews and copies examples without enabling a skill in %s", async (language) => {
    await changeAppLanguage(language);
    const user = userEvent.setup();
    const props = { checked: false, onChange: vi.fn(), onOpenTools: vi.fn(), onCopy: vi.fn() };
    const settings = (copiedField: CopyField | null) => <>
      <BuiltinSkillSetting {...props} skill="media" copiedField={copiedField} />
      <BuiltinSkillSetting {...props} skill="session" copiedField={copiedField} />
      <BuiltinSkillSetting {...props} skill="search" copiedField={copiedField} />
    </>;
    const { rerender } = render(settings(null));
    expect(screen.getByRole("checkbox", { name: tr("access.toolSessionSkill") })).toHaveAccessibleDescription(
      language === "zh-CN" ? /这台电脑.*标题或关键词.*接着聊/ : /this computer.*title or keyword.*another tool/,
    );
    const media = screen.getByRole("button", { name: tr("access.toolImageSkill") + " · " + tr("access.skillExamples") });
    const session = screen.getByRole("button", { name: tr("access.toolSessionSkill") + " · " + tr("access.skillExamples") });
    expect(media).toHaveAttribute("aria-expanded", "false");
    expect(session).toHaveAttribute("aria-expanded", "false");
    await user.click(media);
    expect(screen.getAllByRole("definition")).toHaveLength(6);
    expect(screen.queryByText(tr("access.guide.mediaApiTitle"))).not.toBeInTheDocument();
    for (const kind of ["discover", "generate", "edit", "video", "speech", "music"] as const) {
      const label = tr(`access.guide.promptLabels.${kind}`);
      const prompt = tr(`access.guide.prompts.${kind}`);
      const field = `guide-prompt-${kind}` as const;
      const row = screen.getByText(prompt).closest("dd")!;
      const button = within(row).getByRole("button", { name: tr("access.guide.copyPrompt", { label }) });
      await user.click(button);
      expect(props.onCopy).toHaveBeenLastCalledWith(field, label, prompt);
      rerender(settings(field));
      expect(screen.getByRole("button", { name: tr("common.copied") })).toBe(button);
    }
    expect(props.onCopy).toHaveBeenCalledTimes(6);
    await user.click(session);
    expect(screen.getAllByRole("definition")).toHaveLength(12);
    await user.click(media);
    expect(media).toHaveAttribute("aria-expanded", "false");
    expect(session).toHaveAttribute("aria-expanded", "true");
    expect(screen.getAllByRole("definition")).toHaveLength(6);
    for (const kind of ["resume", "byTitle", "partialTitle", "recent", "search", "handoff"] as const) {
      const text = kind === "handoff" ? tr("access.handoffPrompt") : tr(`access.guide.prompts.${kind}`);
      const label = tr(`access.guide.promptLabels.${kind}`);
      const row = screen.getByText(text).closest("dd")!;
      const button = within(row).getByRole("button", { name: tr("access.guide.copyPrompt", { label }) });
      await user.click(button);
      expect(props.onCopy).toHaveBeenLastCalledWith(`guide-prompt-${kind}`, label, text);
    }
    const web = tr("access.toolSearchSkill");
    await user.click(screen.getByText(web));
    expect(screen.getByRole("checkbox", { name: web })).toHaveAccessibleDescription(language === "zh-CN" ? /联网搜索不可用时.*CONST/ : /CONST.*own search is unavailable/);
    await user.click(screen.getByRole("button", { name: web + " · " + tr("access.skillExamples") }));
    const webPrompt = tr("access.guide.prompts.webSearch");
    const webLabel = tr("access.guide.promptLabels.webSearch");
    await user.click(within(screen.getByText(webPrompt).closest("dd")!).getByRole("button"));
    expect(props.onCopy).toHaveBeenLastCalledWith("guide-prompt-webSearch", webLabel, webPrompt);
    expect(props.onOpenTools).not.toHaveBeenCalled();
    expect(props.onChange).not.toHaveBeenCalled();
    rerender(settings("guide-prompt-search"));
    expect(screen.getByRole("button", { name: tr("common.copied") })).toBeVisible();
    await user.click(screen.getByRole("button", { name: tr("access.toolSessionSkill") + " · " + tr("access.mediaSkillTools") }));
    expect(props.onOpenTools).toHaveBeenCalledOnce();
    await user.click(screen.getByRole("checkbox", { name: tr("access.toolSessionSkill") }));
    expect(props.onChange).toHaveBeenCalledWith(true);
  });
});
