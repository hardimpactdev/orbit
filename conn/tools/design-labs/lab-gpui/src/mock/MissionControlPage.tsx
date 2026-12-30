// What Mission Control's task and pull request pages have in common: the breadcrumbs with the live
// status, the title with its actions, what needs saying under it, the properties and the tabs.
import { useState, type FormEvent, type ReactNode } from "react";
import { Button, IconButton } from "./Button";
import { TextArea } from "./Field";
import { Menu, type MenuEntry } from "./Menu";
import { MissionControlBreadcrumb } from "./MissionControlBreadcrumb";
import { Nothing } from "./MissionControlRows";
import { PanelBar } from "./PanelBar";
import { StateIcon } from "./StateIcon";
import "./MissionControlPage.css";

interface Place {
  list: string;
  current: string;
  onBack: () => void;
}

export function DetailPage({
  title,
  actions,
  notices,
  properties,
  rows,
  tabs,
  children,
  ...place
}: Place & {
  title: ReactNode;
  /** A bar's parts: the main action, then the groups of icon buttons. */
  actions?: ReactNode;
  notices?: ReactNode;
  properties?: ReactNode;
  /** What stands between the properties and the tabs. */
  rows?: ReactNode;
  tabs?: ReactNode;
  children: ReactNode;
}) {
  return (
    <article className="mc-detail" aria-label={place.current}>
      <MissionControlBreadcrumb {...place} />
      <div className="mc-detail-head">
        <div className="mc-detail-title">
          {title}
          {actions && (
            <PanelBar label={`${place.current} actions`} className="mc-title-bar">
              {actions}
            </PanelBar>
          )}
        </div>
        {notices}
      </div>
      {properties}
      {rows}
      {tabs}
      <div className="mc-detail-content">{children}</div>
    </article>
  );
}

/** The page of an item that is not there. */
export function MissingPage({ children, ...place }: Place & { children: ReactNode }) {
  return (
    <article className="mc-detail" aria-label={place.current}>
      <MissionControlBreadcrumb {...place} />
      <Nothing>{children}</Nothing>
    </article>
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

/** A form's buttons: what it does, then the way out. */
export function FormActions({
  confirm,
  cancel = "Cancel",
  destructive = false,
  disabled = false,
  autoFocus = false,
  onCancel,
}: {
  confirm: string;
  cancel?: string;
  destructive?: boolean;
  disabled?: boolean;
  autoFocus?: boolean;
  onCancel: () => void;
}) {
  return (
    <div className="mc-form-actions">
      <Button type="submit" variant={destructive ? "destructive" : "primary"} disabled={disabled} autoFocus={autoFocus}>
        {confirm}
      </Button>
      <Button onClick={onCancel}>{cancel}</Button>
    </div>
  );
}

export interface Prompt {
  readonly text: string;
  readonly confirm: string;
  readonly destructive?: boolean;
  /** Asks for words before it can be sent. */
  readonly field?: boolean;
  /** How it is done, with the usual way chosen. */
  readonly choice?: { readonly label: string; readonly options: Readonly<Record<string, string>>; readonly usual: string };
  /** What the page says once it is confirmed. */
  readonly done: string | ((choice: string) => string);
}
/** A confirmation under the title, then its result; one at a time. */
export function usePrompt() {
  const [prompt, setPrompt] = useState<Prompt | null>(null);
  const [result, setResult] = useState<string | null>(null);
  const [words, setWords] = useState("");
  const [picked, setPicked] = useState("");
  const close = () => setPrompt(null);
  function submit(event: FormEvent) {
    event.preventDefault();
    if (!prompt) return;
    close();
    setResult(typeof prompt.done === "string" ? prompt.done : prompt.done(picked));
  }
  const { choice } = prompt ?? {};
  return {
    ask(next: Prompt) {
      setResult(null);
      setWords("");
      setPicked(next.choice?.usual ?? "");
      setPrompt(next);
    },
    tell(text: string) {
      close();
      setResult(text);
    },
    view: prompt ? (
      <form
        className="mc-prompt"
        role="dialog"
        aria-label={prompt.confirm}
        onSubmit={submit}
        onKeyDown={(event) => {
          if (event.key === "Escape" && !event.defaultPrevented) close();
        }}
      >
        <div className="mc-prompt-text">
          <p>{prompt.text}</p>
          {choice && (
            <Menu
              label={choice.label}
              align="start"
              entries={Object.entries(choice.options).map(
                ([id, label]): MenuEntry => ({ label, checked: id === picked, run: () => setPicked(id) }),
              )}
            >
              {(opener) => (
                <Button opens aria-label={`${choice.label}: ${choice.options[picked]}`} {...opener}>
                  {choice.options[picked]}
                </Button>
              )}
            </Menu>
          )}
        </div>
        {prompt.field && (
          <TextArea label={prompt.text} rows={3} autoFocus value={words} onChange={(event) => setWords(event.target.value)} />
        )}
        <FormActions
          confirm={prompt.confirm}
          cancel="Not now"
          destructive={prompt.destructive ?? false}
          disabled={prompt.field === true && !words.trim()}
          autoFocus={!prompt.field}
          onCancel={close}
        />
      </form>
    ) : result ? (
      <div className="mc-prompt-result" role="status">
        <StateIcon state="passed" />
        <span>{result}</span>
        <IconButton icon="close" label="Dismiss" onClick={() => setResult(null)} />
      </div>
    ) : null,
  };
}
