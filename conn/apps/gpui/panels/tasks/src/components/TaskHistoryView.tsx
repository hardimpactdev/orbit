// The read-only Hub history viewer (slice 4D-4): an agent's kept conversation, read from
// `GET /tasks/{task}/history?attempt={id}` when its task instance is removed. It offers no input,
// opens no live conversation, and holds its content only in the `HistoryViewerSession` it is given.

import { type RefObject, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { HISTORY_STATUS_TEXT, historyStatusText } from "@/lib/detail";
import {
  type HistoryViewerSession,
  type ViewerAttempt,
  type ViewerExport,
  type ViewerMessage,
  type ViewerState,
  scrollToFirstMessage,
  viewerAttempts,
} from "@/lib/historyViewer";
import type { HistoryAttempt, TaskAgent, TaskHistoryState } from "@/types";
import { LoadingState } from "./chrome";
import { Icon } from "./Icon";

const NAV_HEIGHT_PX = 49;
const NO_KEPT = "Orbit kept no conversation for this agent.";

/** What the viewer may show before it reads any content. */
export type ViewerGate =
  | { kind: "archived" }
  | { kind: "checking" }
  | { kind: "denied" }
  | { kind: "blocked"; message: string }
  | { kind: "unavailable"; message: string }
  | { kind: "attempts"; attempts: HistoryAttempt[] };

/**
 * The gate in front of the content: an archive or an access loss hides it at once, whatever the
 * session still holds, and an agent without kept attempts has nothing to read.
 */
export function viewerGate(
  agent: Pick<TaskAgent, "id" | "conn">,
  history: TaskHistoryState | null,
  archivedAt: string | null,
): ViewerGate {
  if ((archivedAt && archivedAt.trim()) || history?.status === "archived") return { kind: "archived" };
  if (!history || history.status === "loading") return { kind: "checking" };
  if (history.status === "failed") {
    if (history.failure === "access") return { kind: "denied" };
    if (history.failure === "not_found") return { kind: "unavailable", message: NO_KEPT };
    return { kind: "blocked", message: "Conversation history could not be reached right now." };
  }
  const attempts = viewerAttempts(agent, history);
  return attempts.length === 0 ? { kind: "unavailable", message: NO_KEPT } : { kind: "attempts", attempts };
}

/** The attempt shown: the one picked, else the agent's latest. */
export function shownAttemptId(attempts: readonly HistoryAttempt[], picked: number | null): number | null {
  if (picked !== null && attempts.some((a) => a.id === picked)) return picked;
  return attempts.length > 0 ? attempts[attempts.length - 1]!.id : null;
}

export interface TaskHistoryViewProps {
  taskId: number;
  /** The agent's assignment and its role and model, as its row shows them. */
  title: string;
  detail: string;
  agent: Pick<TaskAgent, "id" | "conn">;
  history: TaskHistoryState | null;
  archivedAt: string | null;
  session: HistoryViewerSession;
  /** Bumped on every invalidation: the viewer reads its attempt again. */
  epoch: number;
  onClose: () => void;
}

export function TaskHistoryView(props: TaskHistoryViewProps) {
  const { session, epoch } = props;
  const state = useSyncExternalStore(session.subscribe, session.snapshot, session.snapshot);
  const gate = viewerGate(props.agent, props.history, props.archivedAt);
  const attempts = gate.kind === "attempts" ? gate.attempts : [];
  const [picked, setPicked] = useState<number | null>(null);
  const [child, setChild] = useState<number | null>(null);
  const attemptId = shownAttemptId(attempts, picked);
  const availability = attempts.find((a) => a.id === attemptId)?.history.status ?? null;

  useEffect(() => {
    if (gate.kind === "archived") session.archive();
    else if (gate.kind !== "attempts" || attemptId === null) session.invalidate();
    else if (availability === "archived") session.archive();
    else if (availability === "unavailable") session.show({ phase: "unavailable", message: "No export was kept for this attempt." });
    else void session.load(attemptId);
  }, [session, epoch, gate.kind, attemptId, availability]);

  const scrollRef = useRef<HTMLDivElement | null>(null);
  const firstRef = useRef<HTMLElement | null>(null);
  const loadedKey = state.phase === "loaded" ? `${state.attempt.id}:${child ?? "main"}` : null;
  useLayoutEffect(() => {
    if (loadedKey !== null) scrollToFirstMessage(scrollRef.current, firstRef.current);
  }, [loadedKey]);

  return (
    <div className="flex h-full min-h-0 w-full flex-1 flex-col overflow-hidden" data-history-viewer>
      <nav
        aria-label="History breadcrumbs"
        className="flex w-full shrink-0 items-center gap-2 border-b border-shell-divider px-2 text-ui"
        style={{ height: NAV_HEIGHT_PX }}
      >
        <button
          type="button"
          onClick={props.onClose}
          className="flex h-8 shrink-0 cursor-pointer items-center gap-1 rounded-full border border-shell-divider bg-shell-control pr-2.5 pl-2 text-foreground hover:bg-shell-highlight"
        >
          <Icon name="chevron-left" size={16} className="text-muted-foreground" />
          Agents
        </button>
        <span className="text-muted-foreground/60">/</span>
        <span className="min-w-0 truncate" style={{ color: "color-mix(in srgb, var(--foreground) 85%, transparent)" }}>
          #{props.taskId} history
        </span>
        <span className="ml-auto flex shrink-0 items-center gap-1 text-muted-foreground">
          <Icon name="lock" size={14} />
          Read-only
        </span>
      </nav>
      <TaskHistoryContent
        title={props.title}
        detail={props.detail}
        gate={gate}
        state={state}
        attemptId={attemptId}
        child={child}
        onPickAttempt={(id) => {
          setPicked(id);
          setChild(null);
        }}
        onPickChild={setChild}
        scrollRef={scrollRef}
        firstRef={firstRef}
      />
    </div>
  );
}

export interface TaskHistoryContentProps {
  title: string;
  detail: string;
  gate: ViewerGate;
  state: ViewerState;
  attemptId: number | null;
  /** The child thread shown, by index; `null` for the attempt's own thread. */
  child: number | null;
  onPickAttempt: (attemptId: number) => void;
  onPickChild: (index: number | null) => void;
  scrollRef?: RefObject<HTMLDivElement | null>;
  firstRef?: RefObject<HTMLElement | null>;
}

/** The viewer below its bar: the agent, the attempt and thread pickers, and the content. */
export function TaskHistoryContent(props: TaskHistoryContentProps) {
  const { gate } = props;
  const attempts = gate.kind === "attempts" ? gate.attempts : [];
  return (
    <div ref={props.scrollRef} className="relative min-h-0 w-full flex-1 overflow-y-auto px-[18px] py-4" data-history-scroll>
      <div className="flex w-full flex-col gap-4">
        <header className="flex flex-col">
          <h2 className="m-0 text-sm leading-[21px] font-medium text-foreground [overflow-wrap:anywhere]">{props.title}</h2>
          {props.detail ? <span className="text-ui text-muted-foreground">{props.detail}</span> : null}
          <span className="text-ui text-muted-foreground">
            This agent's instance was removed. Its kept conversation shows here, read-only, and is not kept after you leave.
          </span>
        </header>
        {attempts.length > 1 ? (
          <Picker
            label="Attempts"
            options={attempts.map((attempt, index) => ({
              key: String(attempt.id),
              text: `Attempt ${index + 1}`,
              hint: historyStatusText(attempt.history),
              selected: attempt.id === props.attemptId,
              onPick: () => props.onPickAttempt(attempt.id),
            }))}
          />
        ) : null}
        <GateOrContent {...props} />
      </div>
    </div>
  );
}

function GateOrContent(props: TaskHistoryContentProps) {
  const { gate, state } = props;
  switch (gate.kind) {
    case "archived":
      return <Notice tone="muted" kind="archived" text="Conversation history was archived. The task's retained checks, findings and usage stay." />;
    case "checking":
      return <LoadingState label="Checking conversation history" />;
    case "denied":
      return <Notice tone="warning" kind="denied" text="Reading this conversation history needs Gateway access." />;
    case "blocked":
      return <Notice tone="warning" kind="failed" text={gate.message} />;
    case "unavailable":
      return <Notice tone="muted" kind="unavailable" text={gate.message} />;
    case "attempts":
      break;
  }
  switch (state.phase) {
    case "idle":
    case "loading":
      return <LoadingState label="Loading conversation history" />;
    case "archived":
      return <Notice tone="muted" kind="archived" text="Conversation history was archived. The task's retained checks, findings and usage stay." />;
    case "denied":
      return <Notice tone="warning" kind="denied" text={state.message} />;
    case "unavailable":
      return <Notice tone="muted" kind="unavailable" text={state.message} />;
    case "failed":
      return <Notice tone="warning" kind="failed" text={state.message} />;
    case "loaded":
      return <LoadedAttempt {...props} attempt={state.attempt} />;
  }
}

function LoadedAttempt(props: TaskHistoryContentProps & { attempt: ViewerAttempt }) {
  const { attempt } = props;
  const child = props.child !== null && props.child < attempt.children.length ? props.child : null;
  const shown = child === null ? attempt.main : attempt.children[child]!.export;
  return (
    <div className="flex flex-col gap-4" data-history-attempt={attempt.id}>
      {attempt.children.length > 0 ? (
        <Picker
          label="Threads"
          options={[
            {
              key: "main",
              text: "Agent thread",
              hint: historyStatusText(attempt.main),
              selected: child === null,
              onPick: () => props.onPickChild(null),
            },
            ...attempt.children.map((c, index) => ({
              key: `child-${index}`,
              text: `Child ${index + 1}`,
              hint: historyStatusText(c.export),
              selected: child === index,
              onPick: () => props.onPickChild(index),
            })),
          ]}
        />
      ) : null}
      <ExportView export={shown} firstRef={props.firstRef} />
    </div>
  );
}

function omittedNotice(exp: ViewerExport): string | null {
  return exp.omitted ? `Left out: ${exp.omitted}` : null;
}

function ExportView({ export: exp, firstRef }: { export: ViewerExport; firstRef?: RefObject<HTMLElement | null> }) {
  const status = useMemo(() => (exp.status === "unknown" && exp.raw_status ? exp.raw_status : HISTORY_STATUS_TEXT[exp.status]), [exp]);
  if (exp.status === "archived") {
    return <Notice tone="muted" kind="archived" text="Conversation history was archived. The task's retained checks, findings and usage stay." />;
  }
  if (exp.status === "unavailable") return <Notice tone="muted" kind="unavailable" text="No export was kept for this conversation." />;
  return (
    <div className="flex flex-col gap-4" data-history-export={exp.status}>
      {exp.status === "incomplete" ? (
        <div data-history-incomplete className="flex flex-col gap-0.5 rounded-lg bg-warning/10 px-3 py-2 text-ui text-warning">
          <span className="font-medium">This history is incomplete; what was kept shows below.</span>
          {exp.reason ? <span className="[overflow-wrap:anywhere]">{exp.reason}</span> : null}
          {omittedNotice(exp) ? <span className="[overflow-wrap:anywhere]">{omittedNotice(exp)}</span> : null}
        </div>
      ) : exp.status === "unknown" ? (
        <div className="rounded-lg bg-warning/10 px-3 py-2 text-ui text-warning">History state “{status}” is not one this panel knows.</div>
      ) : null}
      {exp.unreadable ? <p className="m-0 text-ui text-muted-foreground">Some entries could not be read and are not shown.</p> : null}
      <section aria-label="Messages" className="flex flex-col gap-3">
        {exp.messages.length === 0 ? (
          <p className="m-0 text-ui text-muted-foreground">No messages were kept.</p>
        ) : (
          exp.messages.map((message, index) => (
            <MessageView key={message.key} message={message} first={index === 0} firstRef={index === 0 ? firstRef : undefined} />
          ))
        )}
      </section>
      {exp.tools.length > 0 ? (
        <section aria-label="Tool activity" className="flex flex-col gap-1.5">
          <h3 className="m-0 text-sm font-medium text-foreground">Tool activity</h3>
          <ul className="m-0 flex list-none flex-col gap-1 p-0">
            {exp.tools.map((tool) => (
              <li key={tool.key} data-history-tool className="flex flex-col text-ui">
                <span className="flex items-baseline gap-2">
                  <span className="font-medium text-foreground">{tool.name}</span>
                  {tool.status ? <span className="text-muted-foreground">{tool.status}</span> : null}
                </span>
                {tool.detail ? (
                  <span className="font-mono text-xs whitespace-pre-wrap text-muted-foreground [overflow-wrap:anywhere]">{tool.detail}</span>
                ) : null}
              </li>
            ))}
          </ul>
        </section>
      ) : null}
    </div>
  );
}

function speaker(message: ViewerMessage): string {
  if (message.kind === "proposed_plan") return "Plan";
  return message.role === "user" ? "User" : message.role === "assistant" ? "Agent" : "Message";
}

function MessageView({
  message,
  first,
  firstRef,
}: {
  message: ViewerMessage;
  first: boolean;
  firstRef?: RefObject<HTMLElement | null>;
}) {
  return (
    <article
      ref={firstRef}
      data-history-message={message.role}
      {...(first ? { "data-first-message": "" } : {})}
      className={`flex flex-col gap-1 rounded-lg px-3 py-2 ${message.role === "user" ? "bg-shell-highlight" : ""}`}
    >
      <span className="text-ui font-medium text-muted-foreground">{speaker(message)}</span>
      {message.textOmitted ? (
        <span className="text-ui text-muted-foreground italic">Text not kept.</span>
      ) : (
        <div className="text-sm whitespace-pre-wrap text-foreground [overflow-wrap:anywhere]">{message.text}</div>
      )}
    </article>
  );
}

function Notice({ tone, kind, text }: { tone: "muted" | "warning"; kind: string; text: string }) {
  return (
    <p
      data-history-state={kind}
      className={`m-0 rounded-lg px-3 py-2 text-ui ${tone === "warning" ? "bg-warning/10 text-warning" : "bg-shell-highlight text-muted-foreground"}`}
    >
      {text}
    </p>
  );
}

interface PickerOption {
  key: string;
  text: string;
  hint: string;
  selected: boolean;
  onPick: () => void;
}

function Picker({ label, options }: { label: string; options: PickerOption[] }) {
  return (
    <div role="tablist" aria-label={label} className="flex flex-wrap gap-1.5">
      {options.map((option) => (
        <button
          key={option.key}
          type="button"
          role="tab"
          aria-selected={option.selected}
          data-pick={option.key}
          onClick={option.onPick}
          className={`flex h-7 cursor-pointer items-center gap-1.5 rounded-full border px-3 text-ui ${
            option.selected
              ? "border-shell-divider-header bg-shell-control text-foreground"
              : "border-shell-divider text-muted-foreground hover:bg-shell-highlight"
          }`}
        >
          {option.text}
          <span className="text-muted-foreground">{option.hint}</span>
        </button>
      ))}
    </div>
  );
}
