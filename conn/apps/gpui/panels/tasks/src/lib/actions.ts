// Hub's offered task actions (`hub.available_actions`, `TaskAction` in
// contracts/gateway-operations/src/task.rs): which ones the panel shows, what each asks for, and
// the request it sends. The panel never decides what a caller may do: it shows only what Hub
// offers in its last read, and the Gateway still accepts or refuses each request.

import type { HubTaskState, TaskDetail, TaskStatus } from "@/types";
import type { GatewayAnswer } from "./loading";

/** The six transitions Hub offers. `resolve_conflicts` and the other task routes are not offered here. */
export type HubActionName = "move_to_todo" | "start" | "complete" | "cancel" | "request_changes" | "wake";

/**
 * Every action the panel can send: Hub's six offers, and `archive` (`task:archive`), which Hub's
 * `available_actions` never names. The panel offers `archive` from the task's own detail
 * (`archiveEligible`), and the Gateway still accepts or refuses it.
 */
export type TaskActionName = HubActionName | "archive";

export interface TaskActionSpec {
  label: string;
  /** Shown while the request runs. */
  pending: string;
  /** Asks the person to confirm before it sends. */
  destructive: boolean;
  /** The confirmation question for a destructive action. */
  confirm?: string;
  /** Asks for feedback text before it sends. */
  needsFeedback: boolean;
  /** The label of the prompt's button that sends nothing; "Not now" when unset. */
  dismiss?: string;
}

/** The confirmation `Archive task` asks, before anything is sent. */
export const ARCHIVE_CONFIRM =
  "Archive this task? All of its conversations and tool activity are permanently deleted and cannot be restored. " +
  "Its retained results, findings and usage remain.";

export const TASK_ACTIONS: Record<TaskActionName, TaskActionSpec> = {
  move_to_todo: { label: "Move to To do", pending: "Moving to To do…", destructive: false, needsFeedback: false },
  start: { label: "Start", pending: "Starting…", destructive: false, needsFeedback: false },
  wake: { label: "Wake", pending: "Waking…", destructive: false, needsFeedback: false },
  request_changes: { label: "Request changes", pending: "Requesting changes…", destructive: false, needsFeedback: true },
  complete: {
    label: "Complete",
    pending: "Completing…",
    destructive: true,
    confirm: "Complete this task? Its work ends and the task moves to Done.",
    needsFeedback: false,
  },
  cancel: {
    label: "Cancel task",
    pending: "Cancelling…",
    destructive: true,
    confirm: "Cancel this task? Its work stops and cannot be resumed.",
    needsFeedback: false,
  },
  archive: {
    label: "Archive task",
    pending: "Archiving…",
    destructive: true,
    confirm: ARCHIVE_CONFIRM,
    needsFeedback: false,
    dismiss: "Cancel",
  },
};

function isHubAction(value: string): value is HubActionName {
  return value !== "archive" && Object.hasOwn(TASK_ACTIONS, value);
}

/**
 * The actions to show, in Hub's order: only names Hub sent in `available_actions` that this
 * panel knows. `wake` needs Hub's `instance_id` and `request_changes` Hub's `review_approval_id`,
 * because each request must carry them; without one the action is not shown.
 */
export function offeredActions(hub: HubTaskState | null | undefined): HubActionName[] {
  if (!hub) return [];
  const out: HubActionName[] = [];
  for (const name of hub.available_actions) {
    if (!isHubAction(name) || out.includes(name)) continue;
    if (name === "wake" && hub.instance_id == null) continue;
    if (name === "request_changes" && !hub.review_approval_id) continue;
    out.push(name);
  }
  return out;
}

const ENDED: ReadonlySet<TaskStatus> = new Set(["completed", "failed", "cancelled"]);

/**
 * Whether the task may be archived, from its authoritative detail: a top-level task (Hub sent
 * `parent_id` null; a subtask is archived with its task, and a read without `parent_id` proves
 * nothing) that has ended (`completed`, `failed` or `cancelled`) and has no `archived_at` yet.
 */
export function archiveEligible(
  task: Pick<TaskDetail, "status" | "archived_at" | "parent_id"> | null | undefined,
): boolean {
  if (!task) return false;
  if (task.parent_id !== null) return false;
  if (typeof task.archived_at === "string" && task.archived_at.trim()) return false;
  return ENDED.has(task.status);
}

/** Everything the open task's actions toolbar shows: Hub's offers, then `archive` when eligible. */
export function taskActions(task: TaskDetail | null | undefined): TaskActionName[] {
  if (!task) return [];
  const out: TaskActionName[] = offeredActions(task.hub);
  if (archiveEligible(task)) out.push("archive");
  return out;
}

/** One request for one action, with everything its body needs taken from Hub's read. */
export type TaskActionRequest =
  | { action: "move_to_todo" | "start" | "complete" | "cancel" | "archive"; taskId: number }
  | { action: "wake"; taskId: number; requestId: string; instanceId: number }
  | { action: "request_changes"; taskId: number; requestId: string; reviewApprovalId: string; feedback: string };

/**
 * One person's attempt at an action. Its `requestId` is reused when the same attempt is retried
 * (same task, action and inputs), so the Gateway can recognize a repeat of a request whose answer
 * was lost. A new attempt gets a new ID.
 */
export interface TaskActionAttempt {
  taskId: number;
  action: TaskActionName;
  /** What the request depends on: the instance for `wake`; the approval and feedback for `request_changes`. */
  key: string;
  requestId: string;
}

const NIL_UUID = "00000000-0000-0000-0000-000000000000";
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

/** A fresh non-nil UUID. */
export function newRequestId(random: () => string = () => crypto.randomUUID()): string {
  for (let i = 0; i < 4; i++) {
    const id = random();
    if (UUID.test(id) && id !== NIL_UUID) return id.toLowerCase();
  }
  throw new Error("Could not make a request ID.");
}

/** The attempt for this action: `prev` again when it is the same attempt, else a new one. */
export function attemptFor(
  prev: TaskActionAttempt | null,
  taskId: number,
  action: TaskActionName,
  key: string,
  makeId: () => string = newRequestId,
): TaskActionAttempt {
  if (prev && prev.taskId === taskId && prev.action === action && prev.key === key) return prev;
  return { taskId, action, key, requestId: makeId() };
}

/** What an attempt depends on (see `TaskActionAttempt.key`). */
export function attemptKey(action: TaskActionName, hub: HubTaskState, feedback = ""): string {
  if (action === "wake") return `instance:${hub.instance_id ?? ""}`;
  if (action === "request_changes") return `approval:${hub.review_approval_id ?? ""}\n${feedback.trim()}`;
  return "";
}

export type ActionBuild = { ok: true; request: TaskActionRequest } | { ok: false; message: string };

/**
 * The request for `action` on the task Hub last described, or why it cannot be sent. Hub's
 * `instance_id` and `review_approval_id` come from the read, never from the person.
 */
export function buildActionRequest(
  taskId: number,
  hub: HubTaskState | null | undefined,
  action: HubActionName,
  attempt: TaskActionAttempt | null,
  feedback = "",
): ActionBuild {
  if (!offeredActions(hub).includes(action)) {
    return { ok: false, message: `${TASK_ACTIONS[action].label} is no longer offered for this task.` };
  }
  const state = hub!;
  if (action === "wake" || action === "request_changes") {
    if (!attempt || attempt.taskId !== taskId || attempt.action !== action) {
      return { ok: false, message: "The request has no request ID." };
    }
    if (action === "wake") {
      return { ok: true, request: { action, taskId, requestId: attempt.requestId, instanceId: state.instance_id! } };
    }
    const text = feedback.trim();
    if (!text) return { ok: false, message: "Write what should change before you request changes." };
    return {
      ok: true,
      request: { action, taskId, requestId: attempt.requestId, reviewApprovalId: state.review_approval_id!, feedback: text },
    };
  }
  return { ok: true, request: { action, taskId } };
}

/**
 * The `archive` request for the task the panel shows, or why it cannot be sent: only for the open
 * task, and only while its detail still makes it eligible.
 */
export function buildArchiveRequest(taskId: number, task: TaskDetail | null | undefined): ActionBuild {
  if (!task || task.id !== taskId || !archiveEligible(task)) {
    return { ok: false, message: `${TASK_ACTIONS.archive.label} is no longer offered for this task.` };
  }
  return { ok: true, request: { action: "archive", taskId } };
}

/** How an action's answer reads to the person. */
export type ActionOutcome =
  | { kind: "done"; message: string }
  /** The Gateway refused it: stale, not allowed, or invalid. Retrying the same request will not help. */
  | { kind: "refused"; message: string }
  /** No answer, or a server failure: the outcome is unknown, and a retry reuses the request ID. */
  | { kind: "failed"; message: string };

/** Gateway answers that mean the task changed since the panel read it. */
const STALE_STATUSES = new Set([404, 409]);

export function actionOutcome(action: TaskActionName, answer: GatewayAnswer): ActionOutcome {
  const label = TASK_ACTIONS[action].label;
  const reason = (answer.error ?? "").trim().replace(/[.\s]+$/, "");
  if (!answer.error) {
    if (action === "archive") {
      return {
        kind: "done",
        message: "Task archived: its conversations and tool activity were deleted. Its results, findings and usage remain.",
      };
    }
    const accepted = answer.status === 202 ? " The Gateway accepted it; the task updates when it finishes." : "";
    return { kind: "done", message: `${label}: sent.${accepted}` };
  }
  if (answer.status >= 400 && answer.status < 500) {
    const stale = STALE_STATUSES.has(answer.status)
      ? " The task changed since it was shown; it has been refreshed."
      : "";
    return { kind: "refused", message: `${label} was refused: ${reason}.${stale}` };
  }
  return { kind: "failed", message: `${label} did not finish: ${reason}. Try again to resend the same request.` };
}

/** Whether a retry should keep the attempt's request ID. */
export function keepsAttempt(outcome: ActionOutcome): boolean {
  return outcome.kind === "failed";
}

/** What pressing an action asks first: a confirmation for a destructive one, feedback for `request_changes`. */
export interface ActionPrompt {
  action: TaskActionName;
  kind: "confirm" | "feedback";
}

/** The prompt pressing `action` opens, or `null` when it sends right away. */
export function promptFor(action: TaskActionName): ActionPrompt | null {
  const spec = TASK_ACTIONS[action];
  if (spec.needsFeedback) return { action, kind: "feedback" };
  if (spec.destructive) return { action, kind: "confirm" };
  return null;
}
