import { Fragment, lazy, Suspense, useEffect, useId, useRef, useState, type Ref } from "react";
import { ChevronDown, ChevronRight } from "lucide-react";
import { useTranslation } from "react-i18next";
import type { BuiltinSkill } from "../appTypes";
import { GuideCopyButton, type GuideCopyProps } from "./GuideCopyButton";

export const skillTitles = {
  media: "access.toolImageSkill",
  session: "access.toolSessionSkill",
  search: "access.toolSearchSkill",
} as const;

const SearchSourcesDialog = lazy(() => import("./SearchSourcesDialog").then((m) => ({ default: m.SearchSourcesDialog })));

const examples = {
  media: ["discover", "generate", "edit", "video", "speech", "music"],
  session: ["resume", "byTitle", "partialTitle", "recent", "search", "handoff"],
  search: ["webSearch"],
} as const;

function SkillExamples({ skill, copiedField, onCopy }: GuideCopyProps & { skill: BuiltinSkill }) {
  const { t } = useTranslation();
  return (
    <dl className="skill-examples">
      {examples[skill].map((kind) => {
        const prompt = kind === "handoff" ? t("access.handoffPrompt") : t(`access.guide.prompts.${kind}`);
        const label = t(`access.guide.promptLabels.${kind}`);
        return (
          <Fragment key={kind}>
            <dt>{label}</dt>
            <dd>
              <span>{prompt}</span>
              <GuideCopyButton copiedField={copiedField} onCopy={onCopy} field={`guide-prompt-${kind}`}
                label={label} value={prompt} actionLabel={t("access.guide.copyPrompt", { label })} />
            </dd>
          </Fragment>
        );
      })}
    </dl>
  );
}

type BuiltinSkillSettingProps = GuideCopyProps & {
  skill: BuiltinSkill;
  inputRef?: Ref<HTMLInputElement>;
  checked: boolean;
  disabled?: boolean;
  onChange: (checked: boolean) => void | Promise<void>;
  onOpenTools: () => void;
};

export function BuiltinSkillSetting({
  skill, inputRef, checked, disabled, onChange, onOpenTools, copiedField, onCopy,
}: BuiltinSkillSettingProps) {
  const { t } = useTranslation();
  const title = t(skillTitles[skill]);
  const [pending, setPending] = useState<boolean>();
  const [expanded, setExpanded] = useState(false);
  const [sourcesOpen, setSourcesOpen] = useState(false);
  const id = useId();
  const row = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (expanded) row.current?.scrollIntoView?.({ block: "nearest" });
  }, [expanded]);

  return (
    <div className="model-equivalence-toggle advanced-strategy-toggle" ref={row}>
      {sourcesOpen && <Suspense fallback={null}><SearchSourcesDialog onClose={() => setSourcesOpen(false)} /></Suspense>}
      <div className="model-equivalence-check">
        <input type="checkbox" ref={inputRef} checked={pending ?? checked} disabled={disabled || pending !== undefined}
          onChange={async (event) => {
            const next = event.currentTarget.checked;
            setPending(next);
            try {
              await onChange(next);
            } finally {
              setPending(undefined);
            }
          }}
          aria-label={title} aria-describedby={id + "-hint"} />
        <div>
          <div className="model-equivalence-heading">
            <strong>{title}</strong>
            <div className="builtin-skill-actions">
              {skill === "search" && <button type="button" className="inline-text-link model-alias-preview-button"
                aria-haspopup="dialog" onClick={() => setSourcesOpen(true)}>{t("access.searchSources.title")}</button>}
              <button type="button" className="inline-text-link model-alias-preview-button"
                aria-label={title + " · " + t("access.mediaSkillTools")} aria-haspopup="dialog"
                onClick={onOpenTools}>{t("access.mediaSkillTools")}</button>
              <button type="button" className="inline-text-link model-alias-preview-button"
                aria-label={title + " · " + t("access.skillExamples")}
                aria-expanded={expanded} aria-controls={id} onClick={() => setExpanded(!expanded)}>
                {t("access.skillExamples")}
                {expanded ? <ChevronDown size={13} aria-hidden="true" /> : <ChevronRight size={13} aria-hidden="true" />}
              </button>
            </div>
          </div>
          <small id={id + "-hint"}>{t(`${skillTitles[skill]}Hint`)}</small>
          <div id={id} hidden={!expanded}>
            {expanded && <SkillExamples skill={skill} copiedField={copiedField} onCopy={onCopy} />}
          </div>
        </div>
      </div>
    </div>
  );
}
