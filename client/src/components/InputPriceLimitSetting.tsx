import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import {
  accountDisplayAmountFromUSD,
  accountDisplayAmountToUSD,
  accountDisplayCurrency,
} from "../account/accountFormat";
import { localizedError } from "../i18n";

const MAX_INPUT_PRICE_USD_LIMIT = 1_000_000;
const STRICT_DECIMAL_PATTERN = /^(?:\d+(?:\.\d*)?|\.\d+)$/;

function isEditableDecimalDraft(value: string): boolean {
  return value === "" || /^(?:\d+(?:\.\d*)?|\.\d*)$/.test(value);
}

type Props = {
  valueUSD: number | null | undefined;
  cnyPerUSD?: number;
  disabled?: boolean;
  onSave: (limitUSD: number | null) => Promise<number | null>;
};

function formatDecimal(value: number): string {
  if (!Number.isFinite(value) || value < 0) return "";
  if (value === 0) return "0";
  const formatted = value.toFixed(6).replace(/\.?0+$/, "");
  return formatted === "-0" || formatted === "" ? "0" : formatted;
}

function roundedUSD(usd: number): number {
  return Math.round(usd * 1_000_000) / 1_000_000;
}

function displayTextFromUSD(valueUSD: number | null | undefined, cnyPerUSD?: number): string {
  if (typeof valueUSD !== "number" || !Number.isFinite(valueUSD) || valueUSD < 0) {
    return "";
  }
  const amount = accountDisplayAmountFromUSD(valueUSD, cnyPerUSD);
  // Keep whole cents (e.g. ¥1) only when saving would reproduce the exact cap.
  if (accountDisplayCurrency(cnyPerUSD) === "CNY") {
    const cents = Math.round(amount * 100) / 100;
    if (roundedUSD(accountDisplayAmountToUSD(cents, cnyPerUSD)) === valueUSD) {
      return formatDecimal(cents);
    }
  }
  return formatDecimal(amount);
}

export function InputPriceLimitSetting({ valueUSD, cnyPerUSD, disabled = false, onSave }: Props) {
  const { t, i18n } = useTranslation();
  const displayCurrency = accountDisplayCurrency(cnyPerUSD);
  const isCNY = displayCurrency === "CNY";
  const savedText = displayTextFromUSD(valueUSD, cnyPerUSD);

  const [draft, setDraft] = useState(savedText);
  const [dirty, setDirty] = useState(false);
  const [saving, setSaving] = useState(false);
  const [errorText, setErrorText] = useState("");
  const containerRef = useRef<HTMLDivElement | null>(null);
  const prevCurrencyRef = useRef(displayCurrency);

  useEffect(() => {
    const currencyChanged = prevCurrencyRef.current !== displayCurrency;
    prevCurrencyRef.current = displayCurrency;
    if (currencyChanged || !dirty) {
      setDirty(false);
      setDraft(savedText);
      setErrorText("");
    }
  }, [savedText, dirty, displayCurrency, i18n.language]);

  function parseDraftToUSD(raw: string): { ok: true; usd: number | null } | { ok: false; error: string } {
    const trimmed = raw.trim();
    if (!trimmed) {
      return { ok: true, usd: null };
    }
    const parsed = Number(trimmed);
    const usd = accountDisplayAmountToUSD(parsed, cnyPerUSD);
    const rounded = roundedUSD(usd);
    if (!STRICT_DECIMAL_PATTERN.test(trimmed) || !Number.isFinite(usd) || usd < 0
      || usd > MAX_INPUT_PRICE_USD_LIMIT || (parsed > 0 && rounded === 0)) {
      const max = accountDisplayAmountFromUSD(MAX_INPUT_PRICE_USD_LIMIT, cnyPerUSD);
      return { ok: false, error: t("access.maxInputPriceInvalid", { max: max.toLocaleString(i18n.language) }) };
    }
    return { ok: true, usd: rounded === 0 ? 0 : rounded };
  }

  async function commit(raw: string) {
    if (saving || disabled) {
      return;
    }
    const parsed = parseDraftToUSD(raw);
    if (!parsed.ok) {
      setErrorText(parsed.error);
      return;
    }
    setErrorText("");
    setSaving(true);
    try {
      const saved = await onSave(parsed.usd);
      setDirty(false);
      setDraft(displayTextFromUSD(saved, cnyPerUSD));
    } catch (error) {
      setErrorText(localizedError(error));
    } finally {
      setSaving(false);
    }
  }

  const hasActiveLimit = typeof valueUSD === "number" && Number.isFinite(valueUSD) && valueUSD >= 0;
  const activeLimitUSD = hasActiveLimit ? valueUSD : null;
  const showActions = dirty || hasActiveLimit || draft.trim() !== "";
  const unitLabel = isCNY ? t("access.maxInputPriceUnitCny") : t("access.maxInputPriceUnitUsd");

  function handleBlur(relatedTarget: EventTarget | null) {
    if (!dirty || disabled || saving) {
      return;
    }
    if (relatedTarget instanceof Node && containerRef.current?.contains(relatedTarget)) {
      return;
    }
    const parsed = parseDraftToUSD(draft);
    if (!parsed.ok) {
      setErrorText(parsed.error);
      return;
    }
    if (parsed.usd === activeLimitUSD) {
      setDirty(false);
      setDraft(savedText);
      setErrorText("");
      return;
    }
    void commit(draft);
  }

  function handleClear() {
    if (disabled || saving) {
      return;
    }
    if (!hasActiveLimit) {
      setDraft("");
      setDirty(false);
      setErrorText("");
      return;
    }
    void commit("");
  }

  return (
    <div
      ref={containerRef}
      className="model-equivalence-toggle advanced-strategy-toggle input-price-limit-setting"
    >
      <div className="input-price-limit-body">
        <div className="model-equivalence-heading">
          <label htmlFor="access-max-input-price">
            <strong>{t("access.maxInputPrice")}</strong>
          </label>
          <span className="input-price-limit-unit">{unitLabel}</span>
        </div>
        <div
          className={
            showActions
              ? "supplier-market-control-row input-price-limit-row"
              : "supplier-market-control-row input-price-limit-row input-price-limit-row-single"
          }
        >
          <input
            id="access-max-input-price"
            type="text"
            inputMode="decimal"
            autoComplete="off"
            spellCheck={false}
            value={draft}
            placeholder={t("access.maxInputPricePlaceholder")}
            disabled={disabled || saving}
            aria-describedby="access-max-input-price-hint"
            onChange={(event) => {
              const next = event.currentTarget.value;
              if (!isEditableDecimalDraft(next)) {
                return;
              }
              setDraft(next);
              setDirty(next !== savedText);
              setErrorText("");
            }}
            onBlur={(event) => handleBlur(event.relatedTarget)}
            onKeyDown={(event) => {
              if (event.key === "Enter" && dirty && !disabled && !saving) {
                event.preventDefault();
                void commit(draft);
              }
            }}
          />
          {showActions && (
            <div className="input-price-limit-actions">
              {dirty && (
                <button
                  type="button"
                  className="primary access-field-action"
                  disabled={disabled || saving}
                  onMouseDown={(event) => event.preventDefault()}
                  onClick={() => void commit(draft)}
                >
                  {t("common.save")}
                </button>
              )}
              {(hasActiveLimit || draft.trim() !== "") && (
                <button
                  type="button"
                  className="quiet access-field-action"
                  disabled={disabled || saving}
                  onMouseDown={(event) => event.preventDefault()}
                  onClick={handleClear}
                >
                  {t("access.maxInputPriceClear")}
                </button>
              )}
            </div>
          )}
        </div>
        {errorText && (
          <small className="input-price-limit-error" role="alert">
            {errorText}
          </small>
        )}
        <div id="access-max-input-price-hint" className="input-price-limit-hints">
          <small className="input-price-limit-hint">
            {t("access.maxInputPriceHint")}
          </small>
          <small className="input-price-limit-hint">
            {t("access.maxInputPriceHintDetails")}
          </small>
        </div>
      </div>
    </div>
  );
}
