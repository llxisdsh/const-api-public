import { invoke } from "@tauri-apps/api/core";
import { useState } from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import builtinSkillTools from "../../builtin-skill-tools.json";
import sources from "../../session-sources.json";
import type { BuiltinSkill } from "../appTypes";
import { skillTitles } from "./BuiltinSkillSetting";
import { DialogBackdrop } from "../DialogBackdrop";
import { ModalCloseButton } from "../ModalCloseButton";
import { localizedError } from "../i18n";
import { TOOL_CATALOG, TOOL_CATALOG_ORDER, toolCatalogEntry } from "../toolCatalog";
import { useEscapeDismiss } from "../useEscapeDismiss";

const sourceNames = sources.map((id) => id === "antigravity" ? "Antigravity (App / IDE / CLI)" : toolCatalogEntry(id)?.title ?? id);
const configurableTools = TOOL_CATALOG_ORDER.filter((id) => id in builtinSkillTools);
const otherTools = TOOL_CATALOG_ORDER.filter((id) => !(id in builtinSkillTools));

export function SkillToolsDialog({ skill, selected, onSave, onClose }: {
  skill: BuiltinSkill;
  selected: string[];
  onSave: (tools: string[]) => Promise<void>;
  onClose: () => void;
}) {
  const { t } = useTranslation();
  const [edits, setEdits] = useState(() => new Map<string, boolean>());
  const [saving, setSaving] = useState(false);
  const [copied, setCopied] = useState<"skill" | "prompt" | null>(null);
  const folder = `const-api-${skill === "media" ? "image" : skill}`;
  const [error, setError] = useState("");
  // Settings can finish loading after this dialog opens. Only override explicit edits.
  const draft = new Set(selected);
  for (const [id, checked] of edits) {
    if (checked) draft.add(id);
    else draft.delete(id);
  }
  const changed = selected.length !== draft.size || selected.some((id) => !draft.has(id));
  useEscapeDismiss(() => { if (!saving) onClose(); });
  function toggle(id: string, checked: boolean) {
    setEdits((current) => {
      const next = new Map(current);
      if (checked === selected.includes(id)) next.delete(id);
      else next.set(id, checked);
      return next;
    });
  }
  async function copy(kind: "skill" | "prompt") {
    setError("");
    setCopied(null);
    try {
      const content = kind === "skill" ? await invoke<string>("builtin_skill_content", { skill }) : t("access.handoffPrompt");
      await navigator.clipboard.writeText(content);
      setCopied(kind);
    } catch (reason) {
      setError(t("clipboard.copyFailed", { error: localizedError(reason) }));
    }
  }
  async function save() {
    setSaving(true);
    setError("");
    try {
      await onSave([...draft]);
      onClose();
    } catch (reason) {
      setError(localizedError(reason));
      setSaving(false);
    }
  }
  return createPortal(<DialogBackdrop aria-labelledby="builtin-skill-tools-title" aria-describedby="builtin-skill-tools-hint">
    <div className="modal-panel model-alias-modal builtin-skill-tools-modal">
      <div className="section-title-row">
        <div><h2 id="builtin-skill-tools-title">{t(skillTitles[skill])}</h2>
          <p className="section-hint" id="builtin-skill-tools-hint">{t(`access.${skill}SkillToolsHint`)}</p></div>
        <ModalCloseButton onClick={onClose} disabled={saving} />
      </div>
      <div className="builtin-skill-tool-list">
        <div className="builtin-skill-tool-grid">
          {configurableTools.map((id) => (
            <div className="model-equivalence-check" key={id}>
              <input type="checkbox" aria-labelledby={`builtin-skill-${id}`} checked={draft.has(id)} disabled={saving}
                onChange={(event) => toggle(id, event.currentTarget.checked)} />
              <span id={`builtin-skill-${id}`}>{TOOL_CATALOG[id].title}</span>
            </div>
          ))}
        </div>
        {skill === "session" && <details className="builtin-skill-manual">
          <summary>{t("access.sessionSources", { total: sources.length })}</summary>
          <p>{sourceNames.join(t("access.sourceSeparator"))}</p>
          <p>{t("access.sessionSourcesHint")}</p>
        </details>}
        <details className="builtin-skill-manual">
          <summary>{t("access.manualSkill")}</summary>
          <p>{t("access.manualSkillHint", { folder })}</p>
          <p>{t("access.manualSkillAntigravity", { folder })}</p>
          <button type="button" className="quiet" onClick={() => void copy("skill")}>
            {copied === "skill" ? t("common.copied") : t("access.copySkill")}
          </button>
          {skill === "session" && <>
            <p>{t("access.manualSkillSession")}</p>
            <button type="button" className="quiet" onClick={() => void copy("prompt")}>
              {copied === "prompt" ? t("common.copied") : t("access.copyHandoffPrompt")}
            </button>
          </>}
        </details>
        {otherTools.length > 0 && <section className="builtin-skill-other-tools" aria-labelledby="builtin-skill-other-title">
          <h3 id="builtin-skill-other-title">{t("access.mediaSkillOtherTools")}</h3>
          <ul className="builtin-skill-tool-grid">
            {otherTools.map((id) => <li key={id}>{TOOL_CATALOG[id].title}</li>)}
          </ul>
        </section>}
      </div>
      {error && <p className="test-result error" role="alert">{error}</p>}
      <div className="confirm-actions">
        <button type="button" className="primary" disabled={saving || !changed} onClick={() => void save()}>{t("common.save")}</button>
      </div>
    </div>
  </DialogBackdrop>, document.body);
}
