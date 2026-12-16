// What a task, subtask or agent shows as its status indicator: one display state, mapped once
// here and drawn by `StatusIndicator`. The glyphs and colours are Conn Desktop's thread-list
// badges (`conn-app/src/sidebar/row_status.rs`, `status_badge`), shared by threads, subagents and
// tasks (Nick, 2026-12-03), plus purple "Waiting for merge" for tasks (Nick, 2026-12-16).
// Nothing animates.

import type { Subtask, TaskAgent, TaskAttention, TaskDetail, TaskSummary } from "@/types";
import type { IconName } from "@/components/Icon";

export type DisplayState =
  /** An agent works on it now. */
  | "working"
  /** Queued, or waiting on something that is not the user. */
  | "waiting"
  /** Waiting on the user's answer or approval. */
  | "question"
  /** Something broke and needs a person. */
  | "attention"
  /** Work done and approved, its pull request open, waiting for CI and the merge. */
  | "waiting_for_merge"
  | "done"
  | "cancelled"
  /** Not started: backlog, to do, or a state this version does not know. */
  | "idle";

export const DISPLAY_STATES: readonly DisplayState[] = [
  "working",
  "waiting",
  "question",
  "attention",
  "waiting_for_merge",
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
  /** The state's default plain-words name. */
  label: string;
}

/** Glyph and colour per state; tokens follow `status_badge` (info, muted, warning, destructive). */
export const DISPLAY_STYLE: Record<DisplayState, DisplayStyle> = {
  working: { glyph: "circle-dot", color: "var(--info)", label: "Working" },
  waiting: { glyph: "clock", color: "var(--muted-foreground)", label: "Waiting" },
  question: { glyph: "help", color: "var(--warning)", label: "Needs answer" },
  attention: { glyph: "error-circle", color: "var(--destructive)", label: "Needs attention" },
  waiting_for_merge: { glyph: "merge", color: "var(--tasks-purple)", label: "Waiting for merge" },
  done: { glyph: null, color: "var(--muted-foreground)", label: "Done" },
  cancelled: { glyph: "clear-circle", color: "var(--muted-foreground)", label: "Cancelled" },
  idle: { glyph: null, color: "var(--muted-foreground)", label: "Not started" },
};

/** Plain words for each attention reason Orbit sets (`ext-tasks` `AttentionReason`). */
const ATTENTION_REASON_TEXT: Record<string, string> = {
  check_failed: "checks failed",
  ci_failed: "CI failed",
  publish_failed: "publishing failed",
  cleanup_failed: "cleanup failed",
  turn_failed: "agent turn failed",
  start_failed: "start failed",
  missing_receipt: "agent handoff missing",
};

/** An attention the user has to answer: an agent's question or an approval request. */
function asksUser(attention: TaskAttention | null | undefined): boolean {
  return attention?.kind === "question" || attention?.kind === "direction";
}

/** An attention that means something broke. Observations are notes, not alarms. */
function broke(attention: TaskAttention | null | undefined): boolean {
  return attention?.kind === "failure" || attention?.kind === "removal_failure";
}

function questionLabel(attention: TaskAttention): string {
  return attention.kind === "direction" ? "Needs approval" : "Needs answer";
}

function attentionLabel(attention: TaskAttention): string {
  if (attention.kind === "removal_failure") return "Needs attention: removal failed";
  const reason = typeof attention.reason === "string" ? ATTENTION_REASON_TEXT[attention.reason] : undefined;
  return reason ? `Needs attention: ${reason}` : "Needs attention";
}

/**
 * Whether the task's pull request may still merge: one is linked and not closed. Orbit's Hub
 * read sends `{ number, url, commit }` without a state, so an unstated state counts as open.
 */
export function hasOpenPullRequest(task: TaskSummary): boolean {
  const pr = task.pull_request;
  return pr != null && pr.state !== "closed";
}

/**
 * The display state of a task. Order: what the user owes, a failure, the end states, then the
 * lifecycle. A finished task waiting on its open pull request is "Waiting for merge".
 */
export function taskDisplayStatus(task: TaskSummary): DisplayStatus {
  const attention = task.attention ?? null;
  if (attention && asksUser(attention)) return { state: "question", label: questionLabel(attention) };
  if (task.status === "failed") return { state: "attention", label: "Failed" };
  if (task.status === "cancelled") return { state: "cancelled", label: "Cancelled" };
  if (attention && broke(attention)) return { state: "attention", label: attentionLabel(attention) };
  switch (task.status) {
    case "completed":
      return { state: "done", label: "Done" };
    case "waiting_for_review":
      return hasOpenPullRequest(task)
        ? { state: "waiting_for_merge", label: "Waiting for merge" }
        : { state: "waiting", label: "Waiting for review" };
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
      return { state: "idle", label: "Unknown state" };
  }
}

/**
 * The display state of a subtask. `implementerAsks` is whether its implementer asks for input.
 * A reviewed subtask of a task that waits for review shares the task's wait.
 */
export function subtaskDisplayStatus(task: TaskDetail, subtask: Subtask, implementerAsks: boolean): DisplayStatus {
  const attention = subtask.attention ?? null;
  if (attention && asksUser(attention)) return { state: "question", label: questionLabel(attention) };
  if (implementerAsks) return { state: "question", label: "Needs answer" };
  if (task.status === "waiting_for_review" && subtask.status === "reviewing") {
    return hasOpenPullRequest(task)
      ? { state: "waiting_for_merge", label: "Waiting for merge" }
      : { state: "waiting", label: "Waiting for review" };
  }
  if (subtask.status === "failed") return { state: "attention", label: "Failed" };
  if (attention && broke(attention)) return { state: "attention", label: attentionLabel(attention) };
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

/** The display state of an agent from its observed state. */
export function agentDisplayStatus(agent: TaskAgent): DisplayStatus {
  if (agent.needs_input === true || agent.state === "asking_for_input") return { state: "question", label: "Needs answer" };
  switch (agent.state) {
    case "working":
      return { state: "working", label: "Working" };
    case "failed":
      return { state: "attention", label: "Failed" };
    case "done":
      return { state: "done", label: "Done" };
    case "idle":
      return { state: "idle", label: "Idle" };
    default:
      return { state: "idle", label: "Not observed yet" };
  }
}
