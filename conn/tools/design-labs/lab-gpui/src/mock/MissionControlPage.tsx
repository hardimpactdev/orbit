// What Mission Control's task and pull request pages have in common: the breadcrumbs with the live
// status, the title with its actions, what needs saying under it, the properties and the tabs.
import { useId, useState, type ReactNode } from "react";
import { Icon } from "./Icon";
import { MissionControlBreadcrumb } from "./MissionControlBreadcrumb";
import { PillButton } from "./PillButton";
import { StateIcon } from "./StateIcon";
import "./DetailTabs.css";
import "./MissionControlPage.css";

export function DetailPage({
  list,
  current,
  onBack,
  title,
  actions,
  notices,
  properties,
  tabs,
  children,
}: {
  list: string;
  current: string;
  onBack: () => void;
  title: ReactNode;
  actions?: ReactNode;
  notices?: ReactNode;
  properties?: ReactNode;
  tabs?: ReactNode;
  children: ReactNode;
}) {
  return (
    <article className="mc-detail" aria-label={current}>
      <div className="mc-detail-scroll">
        <MissionControlBreadcrumb list={list} current={current} onBack={onBack}>
          <span className="mc-detail-live" role="status">
            Live
          </span>
        </MissionControlBreadcrumb>
        <div className="mc-detail-head">
          <div className="mc-detail-title">
            {title}
            {actions && <div className="mc-detail-actions">{actions}</div>}
          </div>
          {notices}
        </div>
        {properties}
        {tabs}
        <div className="mc-detail-content">{children}</div>
      </div>
    </article>
  );
}

export interface DetailTab {
  readonly id: string;
  readonly label: string;
  readonly count?: string | undefined;
  /** Colours the count when it asks for something. */
  readonly tone?: "warning";
}
export function DetailTabs({
  label,
  tabs,
  active,
  onSelect,
}: {
  label: string;
  tabs: readonly DetailTab[];
  active: string;
  onSelect: (id: string) => void;
}) {
  return (
    <div className="detail-tabs" role="tablist" aria-label={label}>
      {tabs.map((tab) => (
        <button
          key={tab.id}
          type="button"
          role="tab"
          aria-selected={tab.id === active}
          onClick={() => onSelect(tab.id)}
        >
          {tab.label}
          {tab.count && (
            <span className="detail-tab-count" data-tone={tab.tone}>
              {tab.count}
            </span>
          )}
        </button>
      ))}
    </div>
  );
}

/** What a page says under its title: what stopped it, or what it asks a person. */
export function DetailNotice({ tone, lead, children }: { tone: "error" | "question"; lead: string; children?: ReactNode }) {
  return (
    <p className="mc-detail-notice" data-tone={tone}>
      <strong>{lead}</strong> {children}
    </p>
  );
}

export interface Prompt {
  readonly text: string;
  readonly confirm: string;
  readonly danger?: boolean;
  /** Asks for words before it can be sent. */
  readonly field?: boolean;
  /** What the page says once it is confirmed. */
  readonly done: string;
}
/** A confirmation under the title, then its result; one at a time. */
export function usePrompt() {
  const [prompt, setPrompt] = useState<Prompt | null>(null);
  const [result, setResult] = useState<string | null>(null);
  const [words, setWords] = useState("");
  const field = useId();
  return {
    ask(next: Prompt) {
      setResult(null);
      setWords("");
      setPrompt(next);
    },
    tell(text: string) {
      setPrompt(null);
      setResult(text);
    },
    view: prompt ? (
      <form
        className="mc-prompt"
        role="dialog"
        aria-label={prompt.confirm}
        onSubmit={(event) => {
          event.preventDefault();
          setPrompt(null);
          setResult(prompt.done);
        }}
        onKeyDown={(event) => {
          if (event.key === "Escape") setPrompt(null);
        }}
      >
        <label htmlFor={field}>{prompt.text}</label>
        {prompt.field && (
          <textarea id={field} rows={3} autoFocus value={words} onChange={(event) => setWords(event.target.value)} />
        )}
        <div>
          <PillButton
            type="submit"
            {...(prompt.danger ? { variant: "danger" as const } : {})}
            autoFocus={!prompt.field}
            disabled={prompt.field && !words.trim()}
          >
            {prompt.confirm}
          </PillButton>
          <PillButton onClick={() => setPrompt(null)}>Not now</PillButton>
        </div>
      </form>
    ) : result ? (
      <p className="mc-prompt-result" role="status">
        <StateIcon state="passed" />
        <span>{result}</span>
        <PillButton variant="ghost" size="mini" round aria-label="Dismiss" onClick={() => setResult(null)}>
          <Icon name="close" />
        </PillButton>
      </p>
    ) : null,
  };
}
