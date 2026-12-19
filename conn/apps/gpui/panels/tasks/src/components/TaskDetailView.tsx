// The Task detail view: breadcrumb bar, title, key-value metadata, line tabs (Brief, Subtasks,
// Agents), the Markdown brief, subtask rows and agent rows (native `panels/tasks/detail.rs`,
// `TaskDetail.tsx`).

import { type ReactNode, useId, useMemo, useState } from "react";
import Markdown, { type Components } from "react-markdown";
import remarkGfm from "remark-gfm";
import { type ActionOutcome, type ActionPrompt, TASK_ACTIONS, type TaskActionName } from "@/lib/actions";
import { type TasksError, tasksErrorNotice } from "@/lib/board";
import { taskFleetLink } from "@/lib/fleet";
import {
  type AgentRow,
  type AttentionItem,
  type FindingRow,
  type SubtaskLead,
  type UsageSum,
  FINDING_STATE_TEXT,
  agentAttentionText,
  agentHistoryText,
  agentRowText,
  agentUsageById,
  agentsFor,
  attentionItems,
  attentionText,
  detailDisplayStatus,
  checkKindText,
  checkStatusText,
  evidenceFor,
  findingRows,
  historyStateText,
  historyStatusText,
  reviewVerdictText,
  revisionRows,
  shortCommit,
  sumUsage,
  taskRecordedUsage,
  usageSumText,
  subtaskLead,
  subtaskMetaText,
  subtaskRowMeta,
  subtaskStatusText,
  taskUsage,
  taskWorkspaceRow,
} from "@/lib/detail";
import { DASH, formatDiffCount, formatRelativeTimeLabel } from "@/lib/format";
import { instanceRemoved, viewerAttempts } from "@/lib/historyViewer";
import { hubEvidenceText, taskBlockers } from "@/lib/hub";
import type {
  EvidenceCheck,
  HistoryAttempt,
  Subtask,
  TaskAgent,
  TaskDetail,
  TaskEvidence,
  TaskHistoryState,
  TaskMetrics,
  TasksDetailTab,
  TasksLiveStatus,
} from "@/types";
import { liveStatusLabel, pullRequestPresentation } from "@/lib/presentation";
import { type DisplayStatus, agentDisplayStatus, agentObservedStatus } from "@/lib/status";
import { AttentionBadges, LoadingState, StatusIndicator, Tooltip } from "./chrome";
import { Icon, type IconName, ProviderMark } from "./Icon";

const DETAIL_PAD_X_PX = 18;
const NAV_HEIGHT_PX = 49;
const META_LABEL_WIDTH_PX = 120;

export interface DetailNavigation {
  taskId: number;
  subtaskId: number | null;
  tab: TasksDetailTab;
}

export interface AgentOpen {
  /** The agent the row names (`TaskAgent.id`): what the read-only history matches first. */
  agentId: number;
  /** Its Conn conversation, or `null` when only Hub's kept history can show it. */
  environmentId: string | null;
  threadId: string | null;
  /**
   * `history` when the task instance is removed: the panel opens Hub's read-only history and never
   * sends `openTaskAgent`. `native` opens the live (or sleeping) conversation.
   */
  via: "native" | "history";
  /** The agent's assignment (its subtask's title, else the task's). */
  title: string;
  /** Its role and model, as the row shows them. */
  detail: string;
}

/**
 * Hub's offered lifecycle actions for the open task. `offered` comes only from
 * `hub.available_actions` (`offeredActions`), plus `archive` when the task's detail makes it
 * eligible (`taskActions`); without `actions` the view is read-only.
 */
export interface TaskActionsProps {
  offered: TaskActionName[];
  /** The action whose request is in flight; every action waits while one runs. */
  pending: TaskActionName | null;
  /** The open confirmation or feedback prompt. */
  prompt: ActionPrompt | null;
  /** The last action's answer: done, refused (or stale), or failed. */
  result: ActionOutcome | null;
  onPress: (action: TaskActionName) => void;
  onConfirm: (action: TaskActionName, feedback: string) => void;
  onDismissPrompt: () => void;
  onDismissResult: () => void;
}

export interface TaskDetailViewProps {
  navigation: DetailNavigation;
  detail: TaskDetail | null;
  error: TasksError | null;
  listTitle: string | null;
  liveStatus: TasksLiveStatus;
  notice: string | null;
  expandedSubtasks: ReadonlySet<number>;
  onBack: () => void;
  onRetry: () => void;
  onOpenSubtask: (subtaskId: number | null, tab: TasksDetailTab | null) => void;
  onSetTab: (tab: TasksDetailTab) => void;
  onToggleSubtask: (subtaskId: number) => void;
  onOpenPullRequest: (url: string) => void;
  onOpenAgent: (open: AgentOpen) => void;
  /**
   * Shows Hub Instance `instanceId` in Mission Control's Fleet. Without it the Fleet row is text
   * only; the view never offers Fleet for an Instance `taskFleetLink` does not name.
   */
  onOpenFleetInstance?: (instanceId: number) => void;
  actions?: TaskActionsProps;
  /**
   * The availability of the task's attempt history, read independently of the task: a slow,
   * refused or failed read never hides the retained evidence.
   */
  history?: TaskHistoryState | null;
}

function parseHttpUrl(href: string | undefined): string | null {
  if (!href) return null;
  try {
    const parsed = new URL(href.trim());
    return parsed.protocol === "http:" || parsed.protocol === "https:" ? parsed.toString() : null;
  } catch {
    // Relative or malformed URLs never navigate the panel away from its bundle.
    return null;
  }
}

/** A brief as text: the decoder already defaults it, and the view never trusts that blindly. */
function briefText(value: unknown): string {
  return typeof value === "string" ? value : "";
}

function MarkdownBrief({ source, onOpenLink }: { source: string; onOpenLink: (url: string) => void }) {
  const components = useMemo<Components>(
    () => ({
      a({ href, children }) {
        const safe = parseHttpUrl(href);
        if (!safe) return <span>{children}</span>;
        return (
          <a
            href={safe}
            onClick={(event) => {
              event.preventDefault();
              onOpenLink(safe);
            }}
          >
            {children}
          </a>
        );
      },
      img({ alt }) {
        return (
          <span className="rounded bg-shell-highlight px-1.5 py-0.5 text-xs text-muted-foreground">
            {alt?.trim() ? `[image: ${alt.trim()}]` : "[image]"}
          </span>
        );
      },
    }),
    [onOpenLink],
  );
  return (
    <div className="markdown-brief w-full min-w-0">
      <Markdown remarkPlugins={[remarkGfm]} components={components}>
        {source}
      </Markdown>
    </div>
  );
}

export function TaskDetailView(props: TaskDetailViewProps) {
  const { navigation, detail } = props;
  const title = detail?.title ?? props.listTitle;
  const subtask =
    detail && navigation.subtaskId !== null ? detail.subtasks.find((s) => s.id === navigation.subtaskId) ?? null : null;

  let body: ReactNode;
  if (detail) {
    body = <DetailBody {...props} detail={detail} subtask={subtask} />;
  } else if (props.error) {
    const notice = tasksErrorNotice(props.error);
    body = (
      <div className="flex min-h-0 w-full flex-1 flex-col items-center justify-center gap-3 p-6 text-center">
        <Icon name="unplug" size={20} className="text-muted-foreground" />
        <div className="flex flex-col items-center gap-1 text-ui">
          <div className="font-medium text-foreground">{notice.title}</div>
          <div className="text-muted-foreground">{props.error.message}</div>
        </div>
        <button
          type="button"
          onClick={props.onRetry}
          className="flex h-7 cursor-pointer items-center justify-center rounded-md border border-shell-divider-header bg-shell-control px-3 text-ui font-medium text-foreground hover:bg-shell-highlight"
        >
          Retry
        </button>
      </div>
    );
  } else {
    body = <LoadingState label="Loading task" />;
  }

  return (
    <div className="flex h-full min-h-0 w-full flex-1 flex-col overflow-hidden">
      <nav
        aria-label="Task breadcrumbs"
        className="flex w-full shrink-0 items-center gap-2 border-b border-shell-divider px-2 text-ui"
        style={{ height: NAV_HEIGHT_PX }}
      >
        <button
          type="button"
          onClick={props.onBack}
          className="flex h-8 shrink-0 cursor-pointer items-center gap-1 rounded-full border border-shell-divider bg-shell-control pr-2.5 pl-2 text-foreground hover:bg-shell-highlight"
        >
          <Icon name="chevron-left" size={16} className="text-muted-foreground" />
          Tasks
        </button>
        <span className="text-muted-foreground/60">/</span>
        {subtask ? (
          <>
            <button
              type="button"
              aria-label={title ?? "Task"}
              onClick={() => props.onOpenSubtask(null, null)}
              className="max-w-[45%] min-w-0 shrink cursor-pointer truncate text-muted-foreground hover:text-foreground"
            >
              #{navigation.taskId}
            </button>
            <span className="text-muted-foreground/60">/</span>
            <span className="min-w-0 truncate" style={{ color: "color-mix(in srgb, var(--foreground) 85%, transparent)" }}>
              {subtask.title}
            </span>
          </>
        ) : (
          <span className="min-w-0 truncate" style={{ color: "color-mix(in srgb, var(--foreground) 85%, transparent)" }}>
            #{navigation.taskId}
          </span>
        )}
        <span
          role="status"
          className="ml-auto shrink-0"
          style={{ color: "color-mix(in srgb, var(--muted-foreground) 70%, transparent)" }}
        >
          {liveStatusLabel(props.liveStatus)}
        </span>
      </nav>
      {props.notice ? (
        <div className="m-[4px] flex items-center gap-[8px] rounded-[8px] bg-warning/10 px-[12px] py-[8px] text-[13px] leading-[20px] text-warning">
          <Icon name="error-circle" size={16} />
          <div className="min-w-0">{props.notice}</div>
        </div>
      ) : null}
      {body}
    </div>
  );
}

function DetailBody(props: TaskDetailViewProps & { detail: TaskDetail; subtask: Subtask | null }) {
  const { detail: task, subtask, navigation } = props;
  const showSubtasks = !subtask && task.subtasks.length > 0;
  const tab: TasksDetailTab = !showSubtasks && navigation.tab === "subtasks" ? "brief" : navigation.tab;
  const agents = agentsFor(task, subtask?.id ?? null);
  const agentsCount = agents.current.length + agents.earlier.length;
  const titleText = subtask?.title ?? task.title;
  const history = props.history && props.history.taskId === task.id ? props.history : null;
  const evidence = evidenceFor(task, subtask?.id ?? null);
  const attention = useMemo(() => attentionItems(task, subtask?.id ?? null), [task, subtask?.id]);

  let tabBody: ReactNode;
  if (tab === "agents") tabBody = <AgentsList {...props} task={task} subtask={subtask} agents={agents} history={history} />;
  else if (tab === "evidence") tabBody = <EvidenceView evidence={evidence} history={history} subtaskId={subtask?.id ?? null} />;
  else if (tab === "subtasks" && showSubtasks) tabBody = <SubtasksList {...props} task={task} />;
  else tabBody = <Brief task={task} subtask={subtask} attention={attention} onOpenLink={props.onOpenPullRequest} />;

  return (
    <div role="region" aria-label="Task detail" className="flex min-h-0 w-full flex-1 flex-col overflow-hidden">
      {/* The title stays fixed under the breadcrumbs; only the content below it scrolls. */}
      <div className="w-full shrink-0 py-[14px]" style={{ paddingInline: DETAIL_PAD_X_PX }}>
        <h1 className="m-0 text-[18px] leading-[24px] font-medium text-foreground [overflow-wrap:anywhere]">{titleText}</h1>
        <AttentionBadges items={attention} label={subtask ? "Subtask attention" : "Task attention"} />
        {subtask || !props.actions ? null : <TaskActions {...props.actions} />}
      </div>
      <div className="min-h-0 w-full flex-1 overflow-x-hidden overflow-y-auto">
        {subtask ? null : (
          <div className="w-full py-[16px]" style={{ paddingInline: DETAIL_PAD_X_PX }}>
            <KeyValues
              task={task}
              attention={attention}
              onOpenPullRequest={props.onOpenPullRequest}
              onOpenFleetInstance={props.onOpenFleetInstance}
            />
          </div>
        )}
        <TaskTabs
          task={task}
          isSubtask={subtask !== null}
          active={tab}
          agentsCount={agentsCount}
          evidenceCount={evidence ? evidence.checks.length + evidence.reviews.length : null}
          onSelect={props.onSetTab}
        />
        <div className="w-full pt-[18px] pb-[32px]" style={{ paddingInline: DETAIL_PAD_X_PX }}>
          {tabBody}
        </div>
      </div>
    </div>
  );
}

const ACTION_BUTTON =
  "flex h-7 cursor-pointer items-center justify-center gap-1.5 rounded-md border border-shell-divider-header bg-shell-control px-3 text-ui font-medium text-foreground hover:bg-shell-highlight disabled:cursor-default disabled:opacity-50";
const DESTRUCTIVE_BUTTON =
  "flex h-7 cursor-pointer items-center justify-center gap-1.5 rounded-md bg-destructive px-3 text-ui font-medium text-destructive-foreground hover:opacity-90 disabled:cursor-default disabled:opacity-50";

/** The actions Hub offers, their prompts and the last answer. */
function TaskActions(props: TaskActionsProps) {
  const { offered, pending, prompt, result } = props;
  if (offered.length === 0 && !pending && !result) return null;
  return (
    <div className="mt-[12px] flex w-full flex-col gap-[8px]">
      {offered.length > 0 || pending ? (
        <div role="toolbar" aria-label="Task actions" className="flex flex-wrap items-center gap-[8px]">
          {offered.map((action) => {
            const spec = TASK_ACTIONS[action];
            const running = pending === action;
            return (
              <button
                key={action}
                type="button"
                data-action={action}
                aria-busy={running || undefined}
                disabled={pending !== null}
                onClick={() => props.onPress(action)}
                className={ACTION_BUTTON}
              >
                {running ? <Icon name="spinner" size={14} className="text-muted-foreground" /> : null}
                {running ? spec.pending : spec.label}
              </button>
            );
          })}
        </div>
      ) : null}
      {prompt && offered.includes(prompt.action) ? (
        <ActionPromptView prompt={prompt} disabled={pending !== null} onConfirm={props.onConfirm} onDismiss={props.onDismissPrompt} />
      ) : null}
      {result ? (
        <div
          role={result.kind === "done" ? "status" : "alert"}
          data-action-result={result.kind}
          className={`flex items-center gap-[8px] rounded-[8px] px-[12px] py-[8px] text-ui ${
            result.kind === "done" ? "bg-shell-control text-muted-foreground" : "bg-destructive/10 text-destructive-foreground"
          }`}
        >
          <Icon name={result.kind === "done" ? "check" : "error-circle"} size={16} />
          <span className="min-w-0 flex-1 [overflow-wrap:anywhere]">{result.message}</span>
          <button
            type="button"
            aria-label="Dismiss"
            onClick={props.onDismissResult}
            className="flex size-6 shrink-0 cursor-pointer items-center justify-center rounded hover:bg-shell-highlight"
          >
            <Icon name="close" size={14} />
          </button>
        </div>
      ) : null}
    </div>
  );
}

function ActionPromptView({
  prompt,
  disabled,
  onConfirm,
  onDismiss,
}: {
  prompt: ActionPrompt;
  disabled: boolean;
  onConfirm: (action: TaskActionName, feedback: string) => void;
  onDismiss: () => void;
}) {
  const spec = TASK_ACTIONS[prompt.action];
  const [feedback, setFeedback] = useState("");
  const fieldId = useId();
  const destructive = spec.destructive;
  return (
    <div
      role={destructive ? "alertdialog" : "dialog"}
      aria-label={spec.label}
      data-action-prompt={prompt.action}
      className="flex flex-col gap-[8px] rounded-[8px] border border-shell-divider bg-shell-control px-[12px] py-[10px] text-ui"
    >
      {prompt.kind === "feedback" ? (
        <>
          <label htmlFor={fieldId} className="text-foreground">
            What should change?
          </label>
          <textarea
            id={fieldId}
            value={feedback}
            rows={3}
            onChange={(event) => setFeedback(event.target.value)}
            className="w-full resize-y rounded-md border border-shell-divider bg-background px-2 py-1 text-ui text-foreground"
          />
        </>
      ) : (
        <p className="m-0 text-foreground">{spec.confirm}</p>
      )}
      <div className="flex items-center gap-[8px]">
        <button
          type="button"
          data-confirm={prompt.action}
          disabled={disabled || (prompt.kind === "feedback" && !feedback.trim())}
          onClick={() => onConfirm(prompt.action, feedback)}
          className={destructive ? DESTRUCTIVE_BUTTON : ACTION_BUTTON}
        >
          {spec.label}
        </button>
        <button type="button" data-dismiss={prompt.action} onClick={onDismiss} className={ACTION_BUTTON}>
          {spec.dismiss ?? "Not now"}
        </button>
      </div>
    </div>
  );
}

function MetaRow({ icon, label, children }: { icon: IconName; label: string; children: ReactNode }) {
  return (
    <div className="flex min-h-[28px] w-full items-center gap-[8px] text-[14px] leading-[20px]">
      <div className="flex shrink-0 items-center gap-[6px] text-muted-foreground" style={{ width: META_LABEL_WIDTH_PX }}>
        <Icon name={icon} size={14} />
        <span className="truncate">{label}</span>
      </div>
      <div className="flex min-w-0 flex-1 items-center gap-[6px] text-foreground">{children}</div>
    </div>
  );
}

function DiffStat({ added, deleted }: { added: number; deleted: number }) {
  return (
    <span className="flex shrink-0 items-baseline gap-1">
      <span className="text-diff-added">+{formatDiffCount(added)}</span>
      <span className="text-diff-removed">-{formatDiffCount(deleted)}</span>
    </span>
  );
}

const REVISION_ICON: Record<"reviewed" | "merged" | "deployed" | "archived", IconName> = {
  reviewed: "check",
  merged: "merge",
  deployed: "server",
  archived: "clock",
};

function FleetRow({ task, onOpen }: { task: TaskDetail; onOpen?: (instanceId: number) => void }) {
  const fleet = taskFleetLink(task);
  const instanceId = onOpen ? fleet.instanceId : null;
  return (
    <MetaRow icon="server" label="Fleet">
      <span
        data-fleet-state={fleet.state}
        data-record-task={fleet.recordTaskId}
        className={`shrink-0 ${fleet.alarming ? "text-destructive-foreground" : ""}`}
      >
        {fleet.label}
      </span>
      {instanceId !== null && onOpen ? (
        <button
          type="button"
          data-fleet-instance={instanceId}
          aria-label={`Show instance #${instanceId} in Fleet`}
          title={fleet.note}
          onClick={() => onOpen(instanceId)}
          className="-ml-1 flex min-w-0 cursor-pointer items-center gap-1.5 rounded px-1 text-muted-foreground hover:bg-shell-highlight"
        >
          <span className="min-w-0 truncate">Show in Fleet</span>
          <span className="shrink-0">#{instanceId}</span>
        </button>
      ) : (
        <span className="min-w-0 text-muted-foreground [overflow-wrap:anywhere]" aria-label="Fleet record">
          {fleet.note}
        </span>
      )}
    </MetaRow>
  );
}

function KeyValues({
  task,
  attention,
  onOpenPullRequest,
  onOpenFleetInstance,
}: {
  task: TaskDetail;
  attention: AttentionItem[];
  onOpenPullRequest: (url: string) => void;
  onOpenFleetInstance?: (instanceId: number) => void;
}) {
  const usage = taskUsage(task.metrics);
  const status = detailDisplayStatus(task, attention);
  const workspace = task.workspace;
  const workspaceRow = taskWorkspaceRow(task);
  const evidence = hubEvidenceText(task.hub);
  const blockers = taskBlockers(task);
  const pr = task.pull_request ?? null;
  const prLook = pr ? pullRequestPresentation(pr.state) : null;
  const prLabel = pr?.state === "open" ? "Open" : pr?.state === "merged" ? "Merged" : pr?.state === "closed" ? "Closed" : "Pull request";
  const revisions = revisionRows(task);
  const recorded = taskRecordedUsage(task);
  return (
    <div className="flex w-full flex-col gap-1.5">
      <MetaRow icon="circle" label="Status">
        <StatusIndicator status={status} size={14} />
        <span className="truncate">{status.label}</span>
      </MetaRow>
      {attention.length > 0 ? (
        <MetaRow icon="help" label="Attention">
          <ul className="m-0 flex min-w-0 list-none flex-col p-0" aria-label="Attention">
            {attention.map((item) => (
              <li
                key={item.key}
                aria-label={item.label}
                data-attention-row={item.indicator.state}
                className="flex min-w-0 items-center gap-[6px]"
              >
                <StatusIndicator status={item.indicator} size={14} />
                <span className="shrink-0">{item.indicator.title}</span>
                <span className="min-w-0 truncate text-muted-foreground">
                  {item.who}
                  {item.reason ? ` · ${item.reason}` : ""}
                </span>
              </li>
            ))}
          </ul>
        </MetaRow>
      ) : null}
      <MetaRow icon="server" label="Workspace">
        {workspaceRow.name ? <span className="min-w-0 truncate">{workspaceRow.name}</span> : null}
        <span
          className={`shrink-0 ${workspaceRow.alarming ? "text-destructive-foreground" : workspaceRow.name ? "text-muted-foreground" : ""}`}
        >
          {workspaceRow.state}
        </span>
      </MetaRow>
      <FleetRow task={task} onOpen={onOpenFleetInstance} />
      {evidence ? (
        <MetaRow icon="adjust" label="Instance">
          <span className="min-w-0 truncate text-muted-foreground" aria-label="Hub instance evidence">
            {evidence.facts}
          </span>
          {evidence.unrecognized ? (
            <Tooltip text={`Hub sent values this panel does not know: ${evidence.unrecognized}`}>
              <span className="shrink-0 text-warning-foreground">Unrecognized: {evidence.unrecognized}</span>
            </Tooltip>
          ) : null}
        </MetaRow>
      ) : null}
      {blockers.length > 0 ? (
        <MetaRow icon="lock" label="Blocked by">
          <ul className="m-0 flex min-w-0 list-none flex-col p-0" aria-label="Blockers">
            {blockers.map((blocker, index) => (
              <li key={`${blocker.kind}-${index}`} data-blocker={blocker.kind} className="[overflow-wrap:anywhere]">
                {blocker.text}
              </li>
            ))}
          </ul>
        </MetaRow>
      ) : null}
      {workspace?.branch ? (
        <MetaRow icon="branch" label="Branch">
          <span className="min-w-0 truncate text-muted-foreground">{workspace.branch}</span>
        </MetaRow>
      ) : null}
      {pr && prLook ? (
        <MetaRow icon="pull-request" label="Pull request">
          <button
            type="button"
            aria-label="Linked pull request"
            onClick={() => onOpenPullRequest(pr.url)}
            className="-ml-1 flex min-w-0 cursor-pointer items-center gap-1.5 rounded px-1 hover:bg-shell-highlight"
          >
            <Icon name={prLook.icon} size={14} style={{ color: prLook.color }} />
            <span className="min-w-0 truncate">{prLabel}</span>
            <span className="shrink-0 text-muted-foreground">#{pr.number}</span>
          </button>
        </MetaRow>
      ) : null}
      {revisions.map((row) => (
        <MetaRow key={row.key} icon={REVISION_ICON[row.key]} label={row.label}>
          <span data-revision={row.key} className="min-w-0 truncate font-mono text-muted-foreground tabular-nums" title={row.detail ?? undefined}>
            {row.value}
          </span>
        </MetaRow>
      ))}
      <MetaRow icon="usage" label="Usage">
        <Tooltip text={usage.description}>
          <span className="min-w-0 truncate">{usage.text}</span>
        </Tooltip>
      </MetaRow>
      {recorded ? (
        <MetaRow icon="usage" label="Recorded usage">
          <Tooltip text={recorded.description}>
            <span data-recorded-usage className="min-w-0 truncate">
              {recorded.text}
            </span>
          </Tooltip>
        </MetaRow>
      ) : null}
      <MetaRow icon="file-diff" label="Changes">
        {usage.lines === null ? (
          <span className="text-muted-foreground">Not reported yet</span>
        ) : usage.lines[0] === 0 && usage.lines[1] === 0 ? (
          <span className="text-muted-foreground">No changes</span>
        ) : (
          <DiffStat added={usage.lines[0]} deleted={usage.lines[1]} />
        )}
      </MetaRow>
    </div>
  );
}

function TaskTabs({
  task,
  isSubtask,
  active,
  agentsCount,
  evidenceCount,
  onSelect,
}: {
  task: TaskDetail;
  isSubtask: boolean;
  active: TasksDetailTab;
  agentsCount: number;
  evidenceCount: number | null;
  onSelect: (tab: TasksDetailTab) => void;
}) {
  const showSubtasks = !isSubtask && task.subtasks.length > 0;
  const done = task.subtasks.filter((s) => s.status === "completed").length;
  const tabs: Array<{ id: TasksDetailTab; label: string; count: string | null }> = [
    { id: "brief", label: "Brief", count: null },
    ...(showSubtasks ? [{ id: "subtasks" as const, label: "Subtasks", count: `${done}/${task.subtasks.length}` }] : []),
    { id: "agents", label: "Agents", count: String(agentsCount) },
    { id: "evidence", label: "Evidence", count: evidenceCount === null ? null : String(evidenceCount) },
  ];
  return (
    <div role="tablist" className="flex w-full shrink-0 items-center gap-5 overflow-x-auto border-b border-shell-divider" style={{ paddingInline: DETAIL_PAD_X_PX }}>
      {tabs.map((tab) => {
        const selected = tab.id === active;
        return (
          <button
            key={tab.id}
            type="button"
            role="tab"
            aria-selected={selected}
            onClick={() => onSelect(tab.id)}
            className={`relative flex h-12 cursor-pointer items-center gap-1.5 text-sm font-medium ${
              tab.id === "brief" ? "pr-0.5" : "px-0.5"
            } ${selected ? "text-foreground" : "text-muted-foreground hover:text-foreground/85"}`}
          >
            {tab.label}
            {tab.count !== null ? <span className="font-normal text-muted-foreground">{tab.count}</span> : null}
            {selected ? (
              <span className="absolute right-0 -bottom-px left-0 h-0.5" style={{ background: "color-mix(in srgb, var(--foreground) 80%, transparent)" }} />
            ) : null}
          </button>
        );
      })}
    </div>
  );
}

function Deliverables({ subtask }: { subtask: Subtask }) {
  if (subtask.deliverables.length === 0) return null;
  return (
    <section className="flex flex-col gap-1">
      <h3 className="m-0 text-sm font-medium text-foreground">Deliverables</h3>
      <ul className="m-0 flex list-none flex-col gap-1 pl-4">
        {subtask.deliverables.map((item) => (
          <li key={item.id} className="flex items-start gap-2 text-sm" style={{ color: "color-mix(in srgb, var(--foreground) 85%, transparent)" }}>
            <span className="text-muted-foreground">•</span>
            <span className="min-w-0 flex-1">{item.description}</span>
          </li>
        ))}
      </ul>
    </section>
  );
}

function attentionTone(item: AttentionItem): string {
  const state = item.indicator.state;
  if (state === "question" || state === "approval") return "bg-warning/10 text-warning-foreground";
  if (state === "waiting") return "bg-shell-control text-muted-foreground";
  return "bg-destructive/10 text-destructive-foreground";
}

/** Each attention, held by its agent (or the task), in plain words: never a raw provider error. */
function AttentionList({ items }: { items: AttentionItem[] }) {
  if (items.length === 0) return null;
  const now = Date.now();
  return (
    <ul aria-label="What needs attention" className="m-0 flex list-none flex-col gap-2 p-0">
      {items.map((item) => {
        const since = item.since ? formatRelativeTimeLabel(item.since, now) : "";
        const text = attentionText(item);
        return (
          <li
            key={item.key}
            aria-label={item.label}
            data-attention={item.kind}
            data-attention-state={item.indicator.state}
            data-attention-source={item.source}
            className={`flex items-start gap-2 rounded-lg px-3 py-2 text-ui ${attentionTone(item)}`}
          >
            <span className="mt-0.5 flex shrink-0">
              <StatusIndicator status={item.indicator} size={14} />
            </span>
            <span className="min-w-0 flex-1 [overflow-wrap:anywhere]">
              <span className="font-medium">{item.indicator.title}</span>
              <span className="text-muted-foreground"> · {item.who}</span>
              {text ? <span className="block">{text}</span> : null}
            </span>
            {since ? <span className="shrink-0 text-muted-foreground">{since}</span> : null}
          </li>
        );
      })}
    </ul>
  );
}

function Brief({
  task,
  subtask,
  attention,
  onOpenLink,
}: {
  task: TaskDetail;
  subtask: Subtask | null;
  attention: AttentionItem[];
  onOpenLink: (url: string) => void;
}) {
  const brief = briefText(subtask ? subtask.brief : task.brief);
  return (
    <div className="flex w-full flex-col gap-5">
      {subtask ? <SubtaskSummary task={task} subtask={subtask} /> : null}
      <AttentionList items={attention} />
      {brief.trim() ? (
        <div className={subtask ? "mt-2.5" : undefined}>
          <MarkdownBrief source={brief} onOpenLink={onOpenLink} />
        </div>
      ) : (
        <p className="m-0 text-ui text-muted-foreground">No brief.</p>
      )}
      {subtask ? <Deliverables subtask={subtask} /> : null}
    </div>
  );
}

function SubtaskDiff({ metrics }: { metrics: TaskMetrics | null | undefined }) {
  const added = metrics?.lines_added;
  const deleted = metrics?.lines_deleted;
  if (typeof added !== "number" || typeof deleted !== "number") {
    return <span className="text-muted-foreground/50">{DASH}</span>;
  }
  if (added === 0 && deleted === 0) return <span className="text-muted-foreground">No changes</span>;
  return <DiffStat added={added} deleted={deleted} />;
}

function SubtaskSummary({ task, subtask }: { task: TaskDetail; subtask: Subtask }) {
  return (
    <div className="flex w-full flex-col gap-1 text-ui">
      <div className="flex min-h-7 w-full items-center gap-2">
        <LeadIcon lead={subtaskLead(task, subtask)} />
        <span className="min-w-0 flex-1 truncate font-medium" style={{ color: "color-mix(in srgb, var(--foreground) 90%, transparent)" }}>
          {subtaskStatusText(subtask, task)}
        </span>
        <span className="shrink-0 text-muted-foreground">
          {subtask.position} of {task.subtasks.length}
        </span>
      </div>
      <div className="flex min-h-7 w-full items-center gap-2 text-muted-foreground">
        <Icon name="usage" size={14} />
        <span className="min-w-0 flex-1 truncate">{subtaskMetaText(subtask.metrics)}</span>
        <span className="shrink-0">
          <SubtaskDiff metrics={subtask.metrics} />
        </span>
      </div>
    </div>
  );
}

/** An agent's provider mark with its status as the thread-list badge. */
function AgentIcon({ agent, status }: { agent: TaskAgent; status: DisplayStatus }) {
  return (
    <span className="flex size-4 shrink-0 items-center justify-center">
      <StatusIndicator status={status} ring="var(--background)">
        <ProviderMark provider={agent.provider} size={14} color="var(--muted-foreground)" />
      </StatusIndicator>
    </span>
  );
}

function LeadIcon({ lead }: { lead: SubtaskLead }) {
  return lead.kind === "agent" ? <AgentIcon agent={lead.agent} status={lead.status} /> : <StatusIndicator status={lead.status} />;
}

function SubtasksList(props: TaskDetailViewProps & { task: TaskDetail }) {
  const { task } = props;
  if (task.subtasks.length === 0) return <p className="m-0 text-ui text-muted-foreground">No subtasks yet.</p>;
  return (
    <ul role="list" className="m-0 flex w-full list-none flex-col p-0">
      {task.subtasks.map((subtask, index) => {
        const lead = subtaskLead(task, subtask);
        const expanded = props.expandedSubtasks.has(subtask.id);
        const done = subtask.status === "completed";
        const added = subtask.metrics?.lines_added;
        const deleted = subtask.metrics?.lines_deleted;
        return (
          <li key={subtask.id} className="flex w-full flex-col">
            <div
              role="button"
              tabIndex={0}
              aria-expanded={expanded}
              onClick={() => props.onToggleSubtask(subtask.id)}
              onKeyDown={(event) => {
                if (event.key === "Enter" || event.key === " ") {
                  event.preventDefault();
                  props.onToggleSubtask(subtask.id);
                }
              }}
              className={`flex min-h-[46px] w-full cursor-pointer items-start gap-2 pb-2 ${index === 0 ? "" : "pt-2"}`}
            >
              {lead.kind === "agent" ? (
                <button
                  type="button"
                  aria-label="Open agents"
                  onClick={(event) => {
                    event.stopPropagation();
                    props.onOpenSubtask(subtask.id, "agents");
                  }}
                  className="flex h-[21px] w-[18px] shrink-0 cursor-pointer items-center justify-center rounded hover:bg-shell-highlight"
                >
                  <LeadIcon lead={lead} />
                </button>
              ) : (
                <span className="flex h-[21px] w-[18px] shrink-0 items-center justify-center">
                  <LeadIcon lead={lead} />
                </span>
              )}
              <div className="flex min-w-0 flex-1 flex-col">
                <div className="flex w-full items-start gap-2">
                  <span className="min-w-0 flex-1 text-sm leading-[21px] font-medium text-foreground [overflow-wrap:anywhere]">
                    {subtask.title}
                  </span>
                  {done && typeof added === "number" && typeof deleted === "number" ? (
                    <span className="text-ui leading-[21px]">
                      <DiffStat added={added} deleted={deleted} />
                    </span>
                  ) : null}
                </div>
                <div className="text-ui leading-[19px] text-muted-foreground">{subtaskRowMeta(subtask, task)}</div>
              </div>
            </div>
            {expanded ? (
              <div role="group" aria-label="Subtask preview" className="flex flex-col gap-2 pt-[3px] pb-2.5 pl-[26px]">
                {briefText(subtask.brief).trim() ? (
                  <MarkdownBrief source={briefText(subtask.brief)} onOpenLink={props.onOpenPullRequest} />
                ) : null}
                <Deliverables subtask={subtask} />
                <button
                  type="button"
                  onClick={() => props.onOpenSubtask(subtask.id, null)}
                  className="flex cursor-pointer items-center gap-1 self-start text-ui text-muted-foreground hover:text-foreground"
                >
                  Open subtask
                  <Icon name="chevron-right" size={14} />
                </button>
              </div>
            ) : null}
          </li>
        );
      })}
    </ul>
  );
}

/** The agent's state at the row's end: what it asks, its failure, or its observed state. */
function AgentState({ status }: { status: DisplayStatus }) {
  if (status.state === "question" || status.state === "approval") {
    return (
      <span data-agent-state={status.state} className="flex shrink-0 items-center gap-1 text-ui font-medium text-warning-foreground">
        <StatusIndicator status={status} size={14} />
        {status.state === "approval" ? "Needs approval" : "Needs answer"}
      </span>
    );
  }
  if (status.state === "working") {
    return (
      <span data-agent-state={status.state} className="flex shrink-0 items-center">
        <StatusIndicator status={status} size={14} />
      </span>
    );
  }
  const alarming = status.state === "attention";
  const text = alarming ? (status.label.startsWith("Blocked") ? "Blocked" : "Failed") : status.label;
  return (
    <span
      data-agent-state={status.state}
      className={`shrink-0 text-ui ${alarming ? "text-destructive-foreground" : "text-muted-foreground"}`}
    >
      {text}
    </span>
  );
}

function AgentRowView({
  task,
  subtask,
  row,
  first,
  superseded,
  usage,
  history,
  removed,
  onOpenAgent,
}: {
  task: TaskDetail;
  subtask: Subtask | null;
  row: AgentRow;
  first: boolean;
  /** An earlier attempt: its old attention no longer flags anything. */
  superseded: boolean;
  /** This agent's usage summed over its own conversations, when Hub kept any. */
  usage: UsageSum | null;
  history: TaskHistoryState | null;
  /** The task instance is removed: the row opens Hub's read-only history instead. */
  removed: boolean;
  onOpenAgent: (open: AgentOpen) => void;
}) {
  const { title, detail } = agentRowText(task, subtask, row);
  const conversation = row.conversation;
  const historyText = agentHistoryText(row.agent, history);
  const extra = [usage ? usageSumText(usage) : null, historyText].filter(Boolean).join(" · ");
  const status = superseded ? agentObservedStatus(row.agent) : agentDisplayStatus(row.agent);
  const attention = superseded ? null : agentAttentionText(row.agent);
  const content = (
    <>
      <span className="mt-0.5">
        <AgentIcon agent={row.agent} status={status} />
      </span>
      <span className="flex min-w-0 flex-1 flex-col text-left">
        <span className="text-sm leading-[21px] font-medium text-foreground [overflow-wrap:anywhere]">{title}</span>
        {detail ? <span className="truncate text-ui leading-[19px] text-muted-foreground">{detail}</span> : null}
        {extra ? (
          <span data-agent-usage={row.agent.id} className="truncate text-ui leading-[19px] text-muted-foreground tabular-nums">
            {extra}
          </span>
        ) : null}
        {attention ? (
          <span
            data-agent-attention={row.agent.id}
            aria-label={`${status.label}: ${attention}`}
            className={`text-ui leading-[19px] [overflow-wrap:anywhere] ${
              status.state === "attention" ? "text-destructive-foreground" : status.state === "waiting" ? "text-muted-foreground" : "text-warning-foreground"
            }`}
          >
            {attention}
          </span>
        ) : null}
      </span>
      <AgentState status={status} />
    </>
  );
  const className = `flex min-h-[46px] w-full items-start gap-2 rounded-lg pb-2 ${first ? "" : "pt-2"}`;
  // A removed instance's agent opens its kept history when Hub kept any (or names its thread);
  // otherwise only an agent with a live or sleeping conversation opens.
  const opensHistory =
    removed && (conversation !== null || history?.status === "archived" || viewerAttempts(row.agent, history).length > 0);
  if (!conversation && !opensHistory) {
    return <li className={className}>{content}</li>;
  }
  return (
    <li className="w-full">
      <button
        type="button"
        data-agent-opens={opensHistory ? "history" : "native"}
        aria-description={opensHistory ? "Opens the kept conversation, read-only" : undefined}
        onClick={() =>
          onOpenAgent({
            agentId: row.agent.id,
            environmentId: conversation?.environment_id ?? null,
            threadId: conversation?.thread_id ?? null,
            via: opensHistory ? "history" : "native",
            title,
            detail,
          })
        }
        className={`${className} cursor-pointer hover:bg-shell-highlight`}
      >
        {content}
      </button>
    </li>
  );
}

function AgentsList(
  props: TaskDetailViewProps & {
    task: TaskDetail;
    subtask: Subtask | null;
    agents: ReturnType<typeof agentsFor>;
    history: TaskHistoryState | null;
  },
) {
  const { task, subtask, agents, history } = props;
  const usageById = useMemo(() => agentUsageById(task.evidence), [task.evidence]);
  const removed = instanceRemoved(task);
  return (
    <div className="flex w-full flex-col gap-6">
      {agents.current.length === 0 ? (
        <p className="m-0 text-ui text-muted-foreground">No agent has started.</p>
      ) : (
        <ul className="m-0 flex w-full list-none flex-col p-0">
          {agents.current.map((row, index) => (
            <AgentRowView
              key={row.agent.id}
              task={task}
              subtask={subtask}
              row={row}
              first={index === 0}
              superseded={false}
              usage={usageById.get(row.agent.id) ?? null}
              history={history}
              removed={removed}
              onOpenAgent={props.onOpenAgent}
            />
          ))}
        </ul>
      )}
      {agents.earlier.length > 0 ? (
        <section className="flex flex-col gap-2">
          <h3 className="m-0 text-sm font-medium text-muted-foreground">Earlier attempts</h3>
          <ul className="m-0 flex w-full list-none flex-col p-0">
            {agents.earlier.map((row) => (
              <AgentRowView
                key={row.agent.id}
                task={task}
                subtask={subtask}
                row={row}
                first={false}
                superseded
                usage={usageById.get(row.agent.id) ?? null}
                history={history}
                removed={removed}
                onOpenAgent={props.onOpenAgent}
              />
            ))}
          </ul>
        </section>
      ) : null}
    </div>
  );
}

// ── Evidence ──────────────────────────────────────────────────────────────────────────────────

function Section({ title, label, children }: { title: string; label: string; children: ReactNode }) {
  return (
    <section aria-label={label} className="flex flex-col gap-2">
      <h3 className="m-0 text-sm font-medium text-foreground">{title}</h3>
      {children}
    </section>
  );
}

function Quiet({ children }: { children: ReactNode }) {
  return <p className="m-0 text-ui text-muted-foreground">{children}</p>;
}

function checkTone(check: EvidenceCheck): string {
  if (check.status === "passed") return "text-foreground";
  if (check.status === "failed" || check.status === "error") return "text-destructive-foreground";
  return "text-warning-foreground";
}

/**
 * Hub's retained records: the checks the Gateway ran, review verdicts and their findings, and the
 * history availability. Read from `evidence` on the task, so they stay after the task ends, its
 * workspace is removed or its history is archived. No conversation text is shown here.
 */
function EvidenceView({
  evidence,
  history,
  subtaskId,
}: {
  evidence: TaskEvidence | null;
  history: TaskHistoryState | null;
  subtaskId: number | null;
}) {
  const findings = useMemo(() => (evidence ? findingRows(evidence) : []), [evidence]);
  const active = findings.filter((row) => row.state === "active");
  const historical = findings.filter((row) => row.state !== "active");
  const ownUsage = useMemo(
    () => (evidence && subtaskId !== null && evidence.conversations.length > 0 ? sumUsage(evidence.conversations) : null),
    [evidence, subtaskId],
  );
  return (
    <div className="flex w-full flex-col gap-6" data-evidence>
      {!evidence ? (
        <Quiet>Orbit sent no retained records for this task.</Quiet>
      ) : (
        <>
          <Section title="Checks" label="Checks">
            {evidence.checks.length === 0 ? (
              <Quiet>The Gateway ran no check.</Quiet>
            ) : (
              <ul className="m-0 flex list-none flex-col gap-1.5 p-0">
                {evidence.checks.map((check, index) => (
                  <li key={check.id ?? `c${index}`} data-check={check.status} className="flex flex-col text-ui">
                    <span className="flex items-baseline gap-2">
                      <span className={`shrink-0 font-medium ${checkTone(check)}`}>{checkStatusText(check)}</span>
                      <span className="min-w-0 truncate text-muted-foreground">
                        {[
                          checkKindText(check),
                          shortCommit(check.commit),
                          check.exit_code !== null ? `exit ${check.exit_code}` : null,
                          check.created_at,
                        ]
                          .filter(Boolean)
                          .join(" · ")}
                      </span>
                    </span>
                    {check.summary ? <span className="text-muted-foreground [overflow-wrap:anywhere]">{check.summary}</span> : null}
                  </li>
                ))}
              </ul>
            )}
          </Section>
          {evidence.deliveries.length > 0 ? (
            <Section title="Deliveries" label="Deliveries">
              <ul className="m-0 flex list-none flex-col gap-1.5 p-0">
                {evidence.deliveries.map((delivery, index) => (
                  <li key={delivery.handoff_id ?? `d${index}`} data-delivery className="flex flex-col text-ui">
                    <span className="text-muted-foreground">
                      {[`Delivered ${shortCommit(delivery.commit)}`, delivery.created_at].filter(Boolean).join(" · ")}
                    </span>
                    {delivery.verification_summary ? (
                      <span className="[overflow-wrap:anywhere]">{delivery.verification_summary}</span>
                    ) : null}
                    {delivery.reported_checks.length > 0 ? (
                      <span className="text-muted-foreground [overflow-wrap:anywhere]">
                        Reported by the agent: {delivery.reported_checks.map((c) => `${c.command} ${c.status}`).join(", ")}
                      </span>
                    ) : null}
                  </li>
                ))}
              </ul>
            </Section>
          ) : null}
          <Section title="Reviews" label="Reviews">
            {evidence.reviews.length === 0 ? (
              <Quiet>No review was recorded.</Quiet>
            ) : (
              <ul className="m-0 flex list-none flex-col gap-1.5 p-0">
                {evidence.reviews.map((review, index) => (
                  <li key={review.handoff_id ?? `r${index}`} data-review={review.verdict} className="flex flex-col text-ui">
                    <span className="flex items-baseline gap-2">
                      <span className="shrink-0 font-medium">{reviewVerdictText(review)}</span>
                      <span className="min-w-0 truncate text-muted-foreground">
                        {[shortCommit(review.commit), review.created_at].filter(Boolean).join(" · ")}
                      </span>
                    </span>
                    {review.verdict === "approved" && review.title ? (
                      <span className="[overflow-wrap:anywhere]">{review.title}</span>
                    ) : null}
                    {review.verdict === "blocked" ? (
                      <span className="text-muted-foreground [overflow-wrap:anywhere]">
                        {[review.capability, review.reason].filter(Boolean).join(": ")}
                      </span>
                    ) : null}
                  </li>
                ))}
              </ul>
            )}
          </Section>
          <Section title="Findings" label="Findings">
            {findings.length === 0 ? (
              <Quiet>No reviewer raised a blocking finding.</Quiet>
            ) : (
              <>
                {active.length > 0 ? <FindingList rows={active} label="Open findings" /> : <Quiet>No finding is open.</Quiet>}
                {historical.length > 0 ? (
                  <>
                    <h4 className="m-0 text-ui font-medium text-muted-foreground">Earlier findings</h4>
                    <FindingList rows={historical} label="Earlier findings" />
                  </>
                ) : null}
              </>
            )}
          </Section>
          {ownUsage ? (
            <Section title="Usage" label="Subtask usage">
              <span data-subtask-usage className="text-ui tabular-nums">
                {usageSumText(ownUsage)}
              </span>
            </Section>
          ) : null}
        </>
      )}
      <HistorySection history={history} subtaskId={subtaskId} />
    </div>
  );
}

function FindingList({ rows, label }: { rows: FindingRow[]; label: string }) {
  return (
    <ul aria-label={label} className="m-0 flex list-none flex-col gap-1.5 p-0">
      {rows.map(({ finding, state }, index) => (
        <li
          key={`${finding.handoff_id ?? "f"}-${index}`}
          data-finding={state}
          className={`flex flex-col rounded-lg px-3 py-2 text-ui ${
            state === "active" ? "bg-destructive/10 text-destructive-foreground" : "bg-shell-control text-muted-foreground"
          }`}
        >
          <span className="font-medium">
            {finding.category.replace(/_/g, " ")} · {FINDING_STATE_TEXT[state]}
          </span>
          <span className="[overflow-wrap:anywhere]">{finding.description}</span>
          <span className="text-muted-foreground">
            {[shortCommit(finding.commit), finding.created_at].filter(Boolean).join(" · ")}
          </span>
        </li>
      ))}
    </ul>
  );
}

function attemptLabel(attempt: HistoryAttempt): string {
  const role = attempt.role === "implementer" ? "Implementer" : attempt.role === "reviewer" ? "Reviewer" : "Agent";
  return attempt.agent_id !== null ? `${role} · agent ${attempt.agent_id}` : role;
}

/** Availability of each kept conversation: its status, reason and what the capture omitted. */
function HistorySection({ history, subtaskId }: { history: TaskHistoryState | null; subtaskId: number | null }) {
  const attempts =
    history?.status === "loaded"
      ? history.history.attempts.filter((attempt) => subtaskId === null || attempt.subtask_id === subtaskId)
      : [];
  return (
    <Section title="Conversation history" label="Conversation history">
      <p
        data-history={history?.status ?? "loading"}
        {...(history?.status === "failed" ? { "data-history-failure": history.failure } : {})}
        className="m-0 text-ui text-muted-foreground"
        role="status"
      >
        {historyStateText(history)}
      </p>
      {attempts.length > 0 ? (
        <ul className="m-0 flex list-none flex-col gap-1.5 p-0">
          {attempts.map((attempt) => (
            <li key={attempt.id} data-attempt-history={attempt.history.status} className="flex flex-col text-ui">
              <span className="flex items-baseline gap-2">
                <span className="shrink-0 font-medium">{historyStatusText(attempt.history)}</span>
                <span className="min-w-0 truncate text-muted-foreground">{attemptLabel(attempt)}</span>
              </span>
              {attempt.history.reason ? (
                <span className="text-muted-foreground [overflow-wrap:anywhere]">{attempt.history.reason}</span>
              ) : null}
              {attempt.history.omitted ? (
                <span className="text-muted-foreground [overflow-wrap:anywhere]">Omitted: {attempt.history.omitted}</span>
              ) : null}
              {attempt.children.length > 0 ? (
                <span className="text-muted-foreground">
                  {attempt.children.length} child thread{attempt.children.length === 1 ? "" : "s"}:{" "}
                  {attempt.children.map(historyStatusText).join(", ").toLowerCase()}
                </span>
              ) : null}
            </li>
          ))}
        </ul>
      ) : null}
    </Section>
  );
}
