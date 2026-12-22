import { Check, Copy } from "lucide-react";
import { useTranslation } from "react-i18next";
import type { CopyField } from "../appTypes";

export type GuideCopyProps = {
  copiedField: CopyField | null;
  onCopy: (field: CopyField, label: string, value: string) => void;
};

export function GuideCopyButton({ copiedField, onCopy, field, label, value, actionLabel }: GuideCopyProps & {
  field: CopyField;
  label: string;
  value: string;
  actionLabel: string;
}) {
  const { t } = useTranslation();
  const copied = copiedField === field;
  const title = copied ? t("common.copied") : actionLabel;
  return (
    <button
      type="button"
      className={`guide-copy-button copy-feedback-button${copied ? " copied" : ""}`}
      disabled={!value}
      title={title}
      aria-label={title}
      onClick={() => onCopy(field, label, value)}
    >
      {copied ? <Check size={15} aria-hidden="true" /> : <Copy size={15} aria-hidden="true" />}
    </button>
  );
}
