// What a task, subtask or agent shows as its status indicator: one display state, mapped once
// here and drawn by `StatusIndicator`. The glyphs and colours are Conn Desktop's thread-list
// badges (`conn-app/src/sidebar/row_status.rs`, `status_badge`), shared by threads, subagents and
// tasks (Nick, 2026-12-03), plus the green open pull request for tasks (Nick, 2026-12-16).
// Working turns, as native's (`RowStatus::turns`); nothing else moves.

import type { Subtask, TaskAgent, TaskAttention, TaskDetail, TaskPullRequest, TaskSummary } from "@/types";
import type { IconName } from "@/components/Icon";
import { ATTENTION_REASON_KIND } from "./omega";

export type DisplayState =
  /** An agent works on it now. */
  | "working"
  /** Queued, or waiting on something that is not the user. */
  | "waiting"
  /** Waiting on the user's answer to an agent's question. */
  | "question"
  /** Waiting on the user's approval of something an agent asks to do. */
  | "approval"
  /** Something broke and needs a person. */
  | "attention"
  /** Work done and approved, its pull request open: checks run, then it merges. */
  | "pr_open"
  | "done"
  | "cancelled"
  /** Not started: backlog, to do, or a state this version does not know. */
  | "idle";

export const DISPLAY_STATES: readonly DisplayState[] = [
  "working",
  "waiting",
  "question",
  "approval",
  "attention",
  "pr_open",
  "done",
  "cancelled",
  "idle",
];

export interface DisplayStatus {
  state: DisplayState;
  /** The state in plain words, for the tooltip and accessible label. */
  label: string;
}

export interface DisplayStyle {
  /** The badge glyph; `null` draws no badge (Done and not started, as the native list). */
  glyph: IconName | null;
  color: string;
  /** The glyph turns once every 8s (native `RowStatus::turns`: Working). */
  turns: boolean;
  /** The state's default plain-words name. */
  label: string;
}

/**
 * Glyph, colour and motion per state, as `status_badge` (`row_status.rs:92`) draws them: Working
 * the dashed dot in info, turning; Waiting the clock in muted; Question the help mark in warning;
 * Failed the error circle in destructive; Done no badge. Approval is the lock in warning, so an
 * approval request never reads as a question (the native list draws a clock for it). Open pull request is the open-PR green of
 * native's PR chips (`tokens.success`, `link_preview.rs` `tone_color`, `hover_card.rs`).
 */
export const DISPLAY_STYLE: Record<DisplayState, DisplayStyle> = {
  working: { glyph: "circle-dashed-dot", color: "var(--info)", turns: true, label: "Working" },
  waiting: { glyph: "clock", color: "var(--muted-foreground)", turns: false, label: "Waiting" },
  question: { glyph: "help", color: "var(--warning)", turns: false, label: "Needs answer" },
  approval: { glyph: "lock", color: "var(--warning)", turns: false, label: "Needs approval" },
  attention: { glyph: "error-circle", color: "var(--destructive)", turns: false, label: "Needs attention" },
  pr_open: { glyph: "merge", color: "var(--success)", turns: false, label: "Pull request open" },
  done: { glyph: null, color: "var(--muted-foreground)", turns: false, label: "Done" },
  cancelled: { glyph: "clear-circle", color: "var(--muted-foreground)", turns: false, label: "Cancelled" },
  idle: { glyph: null, color: "var(--muted-foreground)", turns: false, label: "Not started" },
};

/** Plain words for each attention reason Hub sets (`ext-tasks` `AttentionReason`), plus legacy ones. */
export const ATTENTION_REASON_TEXT: Readonly<Record<string, string>> = {
  agent_question: "agent asks a question",
  approval: "agent asks for approval",
  missing_receipt: "agent handoff missing",
  turn_failed: "agent turn failed",
  check_failed: "checks failed",
  publish_failed: "publishing failed",
  start_failed: "start failed",
  wake_failed: "instance could not wake",
  review_limit: "review limit reached",
  review_blocked: "review blocked",
  cleanup_failed: "cleanup failed",
  pull_request_merged: "pull request merged",
  node_offline: "node offline",
  ci_failed: "CI failed",
};

/** An attention reason in plain words; a reason this version does not name reads as Hub wrote it. */
export function attentionReasonText(reason: string | null | undefined): string | null {
  if (typeof reason !== "string" || reason === "") return null;
  return ATTENTION_REASON_TEXT[reason] ?? reason.replaceAll("_", " ");
}

/** An attention the user has to answer: an agent's question or an approval request. */
function asksUser(attention: TaskAttention | null | undefined): boolean {
  return attention?.kind === "question" || attention?.kind === "direction";
}

/**
 * An attention a person has to act on: something broke, the task holds for a decision, or Hub
 * sent a reason this version does not name. Observations are notes, not alarms, and `waiting`
 * waits on a machine.
 */
function needsPerson(attention: TaskAttention | null | undefined): boolean {
  const kind = attention?.kind;
  return kind === "failure" || kind === "removal_failure" || kind === "blocked" || kind === "unknown";
}

const NEEDS_ANSWER: DisplayStatus = { state: "question", label: "Needs answer" };
const NEEDS_APPROVAL: DisplayStatus = { state: "approval", label: "Needs approval" };

/** What an attention that asks the user shows: an approval request or a question. */
function askStatus(attention: TaskAttention): DisplayStatus {
  return attention.kind === "direction" ? NEEDS_APPROVAL : NEEDS_ANSWER;
}

function attentionLabel(attention: TaskAttention): string {
  const reason = attentionReasonText(attention.reason);
  if (attention.kind === "removal_failure" && !reason) return "Needs attention: removal failed";
  if (attention.kind === "blocked") return reason ? `Blocked: ${reason}` : "Blocked";
  return reason ? `Needs attention: ${reason}` : "Needs attention";
}

function waitingLabel(attention: TaskAttention): string {
  const reason = attentionReasonText(attention.reason);
  return reason ? `Waiting: ${reason}` : "Waiting";
}

/**
 * What a reviewed task's pull request shows, or `null` when it has none that is open (the task
 * then reads "Waiting for review"). The only place that reads the pull request's state.
 *
 * Orbit's Hub read sends `{ number, url, commit }` today: no state, so a linked pull request
 * counts as open, and no check status, so the label says only "Pull request open". Failed checks
 * reach the panel as the `check_failed` attention, which wins before this runs. Once the read
 * carries them, this reads the pull request's `state` (`open` | `merged` | `closed`, already
 * decoded) and its checks' status (pending / passing / failing).
 */
export function pullRequestDisplayStatus(pr: TaskPullRequest | null | undefined): DisplayStatus | null {
  if (pr == null) return null;
  // Merged moves the task to Done; closed leaves it waiting for review.
  if (pr.state === "merged" || pr.state === "closed") return null;
  // No check status in the read yet: once it carries one, running checks read
  // "Pull request open, checks running" and failing ones the `attention` badge.
  return { state: "pr_open", label: "Pull request open" };
}

const WAITING_FOR_REVIEW: DisplayStatus = { state: "waiting", label: "Waiting for review" };

/**
 * The display state of a task. Order: what the user owes, a failure, the end states, then the
 * lifecycle. A finished task with an open pull request shows the pull request.
 */
export function taskDisplayStatus(task: TaskSummary): DisplayStatus {
  const attention = task.attention ?? null;
  if (attention && asksUser(attention)) return askStatus(attention);
  if (task.status === "failed") return { state: "attention", label: "Failed" };
  if (task.status === "cancelled") return { state: "cancelled", label: "Cancelled" };
  if (attention && needsPerson(attention)) return { state: "attention", label: attentionLabel(attention) };
  if (attention?.kind === "waiting" && task.status !== "completed") return { state: "waiting", label: waitingLabel(attention) };
  switch (task.status) {
    case "completed":
      return { state: "done", label: "Done" };
    case "waiting_for_review":
      return pullRequestDisplayStatus(task.pull_request) ?? WAITING_FOR_REVIEW;
    case "running":
      return { state: "working", label: "Working" };
    case "reviewing":
      return { state: "working", label: "Reviewing" };
    case "settling":
      return { state: "working", label: "Settling" };
    case "reserved":
      return { state: "waiting", label: "Starting" };
    case "todo":
      return task.start_waiting ? { state: "waiting", label: "Waiting to start" } : { state: "idle", label: "To do" };
    case "backlog":
      return { state: "idle", label: "Backlog" };
    default:
      return { state: "idle", label: task.raw_status ? `Unknown state: ${task.raw_status}` : "Unknown state" };
  }
}

/**
 * The display state of a subtask. `implementer` is its implementer's own display state (or, as
 * before, whether it asks for input): an implementer that asks for an answer or an approval, or
 * holds an attention Hub reported, shows on its subtask. A reviewed subtask of a task that waits
 * for review shares the task's wait.
 */
export function subtaskDisplayStatus(
  task: TaskDetail,
  subtask: Subtask,
  implementer: boolean | DisplayStatus | null,
): DisplayStatus {
  const attention = subtask.attention ?? null;
  const own = typeof implementer === "object" ? implementer : implementer ? NEEDS_ANSWER : null;
  if (own?.state === "approval") return own;
  if (attention && asksUser(attention)) return askStatus(attention);
  if (own?.state === "question") return own;
  if (task.status === "waiting_for_review" && subtask.status === "reviewing") {
    return pullRequestDisplayStatus(task.pull_request) ?? WAITING_FOR_REVIEW;
  }
  if (subtask.status === "failed") return { state: "attention", label: "Failed" };
  if (attention && needsPerson(attention)) return { state: "attention", label: attentionLabel(attention) };
  const open = subtask.status !== "completed" && subtask.status !== "cancelled";
  if (own?.state === "attention" && open) return own;
  if (attention?.kind === "waiting" && subtask.status !== "completed") return { state: "waiting", label: waitingLabel(attention) };
  switch (subtask.status) {
    case "completed":
      return { state: "done", label: "Done" };
    case "running":
      return { state: "working", label: "Working" };
    case "reviewing":
      return { state: "working", label: "Reviewing" };
    case "reserved":
      return { state: "waiting", label: "Starting" };
    case "cancelled":
      return { state: "cancelled", label: "Cancelled" };
    case "todo":
      return { state: "idle", label: "Not started" };
    default:
      return { state: "idle", label: "Unknown state" };
  }
}

/**
 * The attention an agent holds, from Hub's `attention_reason` and `attention_message`: its kind is
 * named from the reason, as a task's is. An agent that asks (`asking_for_input`,
 * `awaiting_approval`, legacy `needs_input`) holds a question or an approval request even before
 * Hub names a reason. A `failed` state alone is no attention: Hub names the reason while the
 * failure needs a person, and clears it when the agent moves on. `null` when it needs none.
 */
export function agentAttention(agent: TaskAgent): TaskAttention | null {
  const reason = agent.attention_reason ?? agent.raw_attention_reason ?? null;
  const message = agent.attention_message ?? null;
  if (agent.state === "awaiting_approval" && reason !== "approval") {
    return { kind: "direction", reason: "approval", message: reason === null ? message : null };
  }
  if (reason !== null) {
    const kind = ATTENTION_REASON_KIND[reason] ?? "unknown";
    return { kind, reason, message, ...(kind === "question" && message ? { question: message } : {}) };
  }
  if (agent.state === "asking_for_input" || agent.needs_input === true) {
    return { kind: "question", reason: "agent_question", message: null };
  }
  return null;
}

/**
 * What an attention shows as its own indicator, or `null` for an observation: an approval request
 * ("Needs approval"), a question ("Needs answer"), a failure, a hold for a decision, or a wait on a
 * machine. `title` is the indicator's short name; `label` names it with its reason.
 */
export function attentionIndicator(attention: TaskAttention): (DisplayStatus & { title: string }) | null {
  switch (attention.kind) {
    case "direction":
      return { ...NEEDS_APPROVAL, title: NEEDS_APPROVAL.label };
    case "question":
      return { ...NEEDS_ANSWER, title: NEEDS_ANSWER.label };
    case "failure":
      return { state: "attention", label: attentionLabel(attention), title: "Failed" };
    case "removal_failure":
      return { state: "attention", label: attentionLabel(attention), title: "Removal failed" };
    case "blocked":
      return { state: "attention", label: attentionLabel(attention), title: "Blocked" };
    case "unknown":
      return { state: "attention", label: attentionLabel(attention), title: "Needs attention" };
    case "waiting":
      return { state: "waiting", label: waitingLabel(attention), title: "Waiting" };
    default:
      return null;
  }
}

/**
 * The display state of an agent: an approval request before a question (as native's ladder), then
 * the attention Hub reported, then its observed state.
 */
export function agentDisplayStatus(agent: TaskAgent): DisplayStatus {
  const attention = agentAttention(agent);
  const shown = attention ? attentionIndicator(attention) : null;
  if (shown) return { state: shown.state, label: shown.label };
  return agentObservedStatus(agent);
}

/**
 * An agent's observed state alone, without the attention it holds: what an earlier attempt shows,
 * so a superseded agent never flags anything.
 */
export function agentObservedStatus(agent: TaskAgent): DisplayStatus {
  switch (agent.state) {
    case "working":
      return { state: "working", label: "Working" };
    case "failed":
      return { state: "attention", label: "Failed" };
    case "done":
      return { state: "done", label: "Done" };
    case "stopped":
      return { state: "cancelled", label: "Stopped" };
    case "idle":
      return { state: "idle", label: "Idle" };
    default:
      return { state: "idle", label: "Not observed yet" };
  }
}
