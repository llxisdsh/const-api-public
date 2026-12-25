import { invoke } from "@tauri-apps/api/core";
import { ExternalLink, RefreshCw } from "lucide-react";
import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { localizedError } from "../i18n";

export function AntigravityCliSetup({ onOpenUrl }: { onOpenUrl: (url: string) => void }) {
  const { t } = useTranslation();
  const [check, setCheck] = useState(0);
  const [result, setResult] = useState<{ version: string } | { error: string } | null>(null);
  useEffect(() => {
    let active = true;
    invoke<string>("check_antigravity_cli").then(
      (version) => { if (active) setResult({ version }); },
      (error) => {
        if (!active) return;
        const message = localizedError(error);
        setResult({ error: /command .*check_antigravity_cli.*not found/i.test(message) ? "" : message });
      },
    );
    return () => { active = false; };
  }, [check]);

  return <div>
    <p className="section-hint">{t("supplier.agySetup.requirement")}</p>
    <p className={result && "error" in result ? "field-hint field-hint-warning" : "field-hint"} role="status">
      {!result ? t("supplier.agySetup.checking") : "error" in result ? result.error || t("supplier.agySetup.manualCheck")
        : t("supplier.agySetup.ready", { version: result.version })}
    </p>
    <div className="wizard-actions">
      <button type="button" className="quiet" disabled={!result} onClick={() => {
        setResult(null);
        setCheck((previous) => previous + 1);
      }}>
        <RefreshCw className={!result ? "spin-icon" : undefined} size={16} aria-hidden="true" />{t("supplier.agySetup.recheck")}
      </button>
      <button type="button" className="quiet" onClick={() => onOpenUrl("https://antigravity.google/docs/getting-started/?tab=cli#download-and-install")}>
        <ExternalLink size={16} aria-hidden="true" />{t("supplier.agySetup.installGuide")}
      </button>
    </div>
  </div>;
}
