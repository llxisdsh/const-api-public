import { invoke } from "@tauri-apps/api/core";
import { useEffect, useState } from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import { DialogBackdrop } from "../DialogBackdrop";
import { ModalCloseButton } from "../ModalCloseButton";
import { useEscapeDismiss } from "../useEscapeDismiss";

type Status = Record<string, boolean>;
type Changes = Record<string, string | null>;

export function SearchSourcesDialog({ onClose }: { onClose: () => void }) {
  const { t } = useTranslation();
  const [status, setStatus] = useState<Status>();
  const [changes, setChanges] = useState<Changes>({});
  const [error, setError] = useState("");
  const [saving, setSaving] = useState(false);
  useEscapeDismiss(onClose, !saving);
  useEffect(() => {
    let closed = false;
    invoke<Status>("search_key_status").then(
      (values) => { if (!closed) setStatus(values); },
      () => { if (!closed) setError(t("access.searchSources.readFailed")); },
    );
    return () => { closed = true; };
  }, [t]);

  function edit(id: string, value: string | null) {
    setChanges((previous) => {
      const next = { ...previous };
      if (value === "") delete next[id];
      else next[id] = value;
      return next;
    });
  }
  async function save() {
    setSaving(true);
    setError("");
    try {
      await invoke("save_search_keys", { changes });
      onClose();
    } catch {
      setError(t("access.searchSources.saveFailed"));
      setSaving(false);
    }
  }

  return createPortal(<DialogBackdrop aria-labelledby="search-sources-title" aria-describedby="search-sources-hint">
    <div className="modal-panel model-alias-modal builtin-skill-tools-modal search-sources-modal">
      <div className="section-title-row">
        <div>
          <h2 id="search-sources-title">{t("access.searchSources.title")}</h2>
          <p className="section-hint" id="search-sources-hint">{t("access.searchSources.hint")}</p>
        </div>
        <ModalCloseButton onClick={onClose} disabled={saving} />
      </div>
      <div className="builtin-skill-tool-list search-sources">
        <dl>
          <dt>{t("access.searchSources.web")}</dt>
          <dd>Exa · Keenable · Mwmbl · Bing · DuckDuckGo · Startpage · Wiby · {t("access.searchSources.chineseEngines")}</dd>
          <dt>{t("access.searchSources.tech")}</dt>
          <dd>MDN · GitHub · Stack Overflow · Hacker News · CSDN · {t("access.searchSources.chineseSites")} · Linux.do</dd>
          <dt>{t("access.searchSources.reference")}</dt>
          <dd>Wikipedia · Wikidata · arXiv</dd>
        </dl>
        <h3>{t("access.searchSources.keys")}</h3>
        <p className="section-hint">{t("access.searchSources.privacy")}</p>
        {!status && !error && <p role="status">{t("common.loading")}</p>}
        {status && Object.entries(status).map(([id, saved]) => {
          const removed = changes[id] === null;
          const label = id === "GitHubCode" ? "GitHub Code" : id;
          const action = removed ? t("common.cancel") : t("common.remove");
          return <div className="search-key-row" key={id}>
            <label htmlFor={"search-key-" + id}>{label}</label>
            <input type="password" autoComplete="off" spellCheck={false} maxLength={4096}
              placeholder={removed ? t("access.searchSources.removing") : saved ? t("access.searchSources.replace") :
                id === "GitHubCode" ? t("access.searchSources.token") : "API Key"}
              id={"search-key-" + id} value={changes[id] ?? ""} disabled={saving || removed}
              onChange={(event) => edit(id, event.currentTarget.value)} />
            {saved && <button type="button" className="inline-text-link" disabled={saving} aria-label={action + " · " + label}
              onClick={() => edit(id, removed ? "" : null)}>{action}</button>}
          </div>;
        })}
      </div>
      {error && <p className="test-result error" role="alert">{error}</p>}
      <div className="confirm-actions">
        <button type="button" className="primary" disabled={saving || !Object.keys(changes).length}
          onClick={() => void save()}>{t("common.save")}</button>
      </div>
    </div>
  </DialogBackdrop>, document.body);
}
