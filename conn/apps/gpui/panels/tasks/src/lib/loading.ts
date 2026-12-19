// Reading the board from the Gateway, and what a failed read does to what the panel shows.

import type { HistoryFailure, TaskDetail, TaskHistory, TaskHistoryState, TaskSummary } from "@/types";
import { type ActionOutcome, type TaskActionRequest, actionOutcome } from "./actions";
import { type TasksError, isPermanentTasksError } from "./board";
import {
  decodeTaskAgents,
  decodeTaskDetail,
  decodeTaskHistoryPage,
  decodeTasksPage,
  hydrateTaskWorkspaces,
  mergeTaskDetailAgents,
} from "./omega";

/** A Gateway answer, as `orbitGatewaySend` returns it. */
export interface GatewayAnswer {
  status: number;
  body: unknown;
  error: string | null;
  code: string | null;
}

/** A method-aware Gateway send below `/api/v1`; `body` `null` (or left out) sends no body. */
export type GatewaySend = (method: "GET" | "POST" | "PATCH", path: string, body?: unknown) => Promise<GatewayAnswer>;

export type TaskListResult = { ok: true; tasks: TaskSummary[] } | { ok: false; error: TasksError };

/** Most pages the board follows (100 tasks each). */
export const MAX_LIST_PAGES = 8;

/** A thrown read (no answer at all) as an unreachable-Gateway error. */
export function unreachableError(err: unknown): TasksError {
  return {
    message: `The Orbit Gateway did not answer: ${err instanceof Error ? err.message : String(err)}`,
    status: 0,
    code: null,
  };
}

/**
 * Every page of `GET /api/v1/tasks` (at most `maxPages`), following `meta.next_cursor`. A cursor
 * the Gateway already sent stops the read with the tasks so far, so a repeating cursor can never
 * duplicate cards or loop.
 */
export async function readTaskList(
  get: (path: string) => Promise<GatewayAnswer>,
  maxPages = MAX_LIST_PAGES,
): Promise<TaskListResult> {
  const tasks: TaskSummary[] = [];
  const seenCursors = new Set<string>();
  let cursor: string | null = null;
  try {
    for (let page = 0; page < maxPages; page++) {
      const qs = new URLSearchParams({ limit: "100" });
      if (cursor) qs.set("cursor", cursor);
      const res = await get(`/tasks?${qs.toString()}`);
      if (res.error) return { ok: false, error: { message: res.error, status: res.status, code: res.code } };
      const decoded = decodeTasksPage(res.body);
      if (!decoded) {
        return {
          ok: false,
          error: { message: "The Orbit Gateway sent an unexpected /tasks response.", status: res.status, code: null },
        };
      }
      tasks.push(...decoded.rows);
      cursor = decoded.nextCursor;
      if (!cursor || seenCursors.has(cursor)) break;
      seenCursors.add(cursor);
    }
  } catch (err) {
    return { ok: false, error: unreachableError(err) };
  }
  return { ok: true, tasks };
}

export type TaskDetailResult = { ok: true; detail: TaskDetail } | { ok: false; error: TasksError };

/**
 * Opens or refreshes a task: `GET /tasks/{id}`, its agents (`GET /tasks/{id}/agents`), and
 * best-effort its Instance's descriptive workspace. Only reads: opening, refreshing or reopening a
 * task never starts, wakes or changes anything, even when Hub reports the task instance asleep and
 * offers `wake`.
 *
 * A successful `/agents` read is authoritative, an empty list included. When it fails, the agents
 * the detail embedded stand, else the agents of `previous` (the same task as the panel shows it),
 * so a failed read never clears an agent's attention from view.
 */
export async function readTaskDetail(
  get: (path: string) => Promise<GatewayAnswer>,
  taskId: number,
  previous: TaskDetail | null = null,
): Promise<TaskDetailResult> {
  let res: GatewayAnswer;
  let agentsRes: GatewayAnswer | null;
  try {
    [res, agentsRes] = await Promise.all([get(`/tasks/${taskId}`), get(`/tasks/${taskId}/agents`).catch(() => null)]);
  } catch (err) {
    return { ok: false, error: unreachableError(err) };
  }
  if (res.error || !res.body) {
    return { ok: false, error: { message: res.error ?? "Could not load the task.", status: res.status, code: res.code } };
  }
  const decoded = decodeTaskDetail(res.body);
  if (!decoded) {
    return {
      ok: false,
      error: { message: `The Orbit Gateway sent an unexpected /tasks/${taskId} response.`, status: res.status, code: null },
    };
  }
  const read = agentsRes && !agentsRes.error && agentsRes.body ? decodeTaskAgents(agentsRes.body) : null;
  const kept = decoded.agents.length === 0 && previous?.id === taskId && previous.agents.length > 0 ? previous.agents : null;
  const withAgents = mergeTaskDetailAgents(decoded, read ?? kept);
  const [hydrated] = await hydrateTaskWorkspaces([withAgents], async (path) => {
    const answer = await get(path);
    if (answer.error) throw new Error(answer.error);
    return answer.body;
  });
  return { ok: true, detail: hydrated ?? withAgents };
}

/** Attempts per history page: Hub's maximum (`evidence/history.rs` `PAGE_MAX`). */
export const HISTORY_PAGE_LIMIT = 20;
/** Most history pages the panel follows; further attempts read as `truncated`. */
export const MAX_HISTORY_PAGES = 5;

/** A failed history read, named for the view: never a reason to hide the task's evidence. */
export function historyFailure(error: { status: number; code: string | null }): HistoryFailure {
  if (error.status === 403 || error.code === "node_access.required") return "access";
  if (error.status === 404) return "not_found";
  if (error.status === 0 || error.status === 502 || error.status === 503 || error.status === 504) return "unavailable";
  if (error.code && /unavailable|offline|station/i.test(error.code)) return "unavailable";
  return "other";
}

/** The settled states a history read can end in (everything but `loading`). */
export type SettledHistory = Exclude<TaskHistoryState, { status: "loading" }>;

/**
 * Reads the availability of the task's attempt history (`GET /tasks/{id}/history`), following
 * `meta.next_cursor`, each cursor once. A task whose detail already names `archived_at` is
 * archived without a download: Hub answers every attempt `archived` with no content then. Only
 * identity and availability are kept; messages and tool activity are dropped while decoding.
 */
export async function readTaskHistory(
  get: (path: string) => Promise<GatewayAnswer>,
  taskId: number,
  archivedAt: string | null | undefined,
  maxPages = MAX_HISTORY_PAGES,
): Promise<SettledHistory> {
  if (archivedAt) return { taskId, status: "archived", archived_at: archivedAt };
  const history: TaskHistory = { task_id: taskId, archived_at: null, attempts: [], truncated: false };
  const seen = new Set<string>();
  let cursor: string | null = null;
  try {
    for (let page = 0; ; page++) {
      if (page >= maxPages) {
        history.truncated = true;
        break;
      }
      const qs = new URLSearchParams({ limit: String(HISTORY_PAGE_LIMIT) });
      if (cursor) qs.set("cursor", cursor);
      const res = await get(`/tasks/${taskId}/history?${qs.toString()}`);
      if (res.error) {
        return { taskId, status: "failed", failure: historyFailure(res), message: res.error };
      }
      const decoded = decodeTaskHistoryPage(res.body);
      if (!decoded) {
        return {
          taskId,
          status: "failed",
          failure: "unexpected",
          message: `The Orbit Gateway sent an unexpected /tasks/${taskId}/history response.`,
        };
      }
      if (decoded.history.archived_at) {
        return { taskId, status: "archived", archived_at: decoded.history.archived_at };
      }
      history.attempts.push(...decoded.history.attempts);
      cursor = decoded.nextCursor;
      if (!cursor || seen.has(cursor)) break;
      seen.add(cursor);
    }
  } catch (err) {
    return { taskId, status: "failed", failure: "unavailable", message: unreachableError(err).message };
  }
  return { taskId, status: "loaded", history };
}

/** The history read in flight: its sequence number, task and the `archived_at` it started with. */
export interface HistoryRequest {
  seq: number;
  taskId: number;
}

/** What the panel shows now, when a history answer arrives. */
export interface HistoryCurrent {
  seq: number;
  selectedTaskId: number | null;
  /** The open task's `archived_at`, when its detail is shown. */
  archivedAt: string | null | undefined;
}

/**
 * Whether a history answer still applies. An answer for a task no longer open, or overtaken by a
 * newer read, is dropped. A task archived while the read ran shows as archived, never with the
 * availability read before the archive.
 */
export function settleHistory(request: HistoryRequest, current: HistoryCurrent, answer: SettledHistory): SettledHistory | null {
  if (request.seq !== current.seq || current.selectedTaskId !== request.taskId || answer.taskId !== request.taskId) {
    return null;
  }
  if (current.archivedAt && answer.status !== "archived") {
    return { taskId: request.taskId, status: "archived", archived_at: current.archivedAt };
  }
  return answer;
}

/**
 * The `archived_at` a newly read detail reveals: set when `next` names one and the task as the
 * panel showed it (`previous`, the same task) did not, whether this panel archived it or someone
 * else did. Then the open history viewer closes, history reads in flight are dropped and the
 * history shows as archived, so no purged conversation or tool activity stays on screen or comes
 * back with a late answer. Retained results, findings and usage stay: they are in `next`.
 */
export function newlyArchived(previous: TaskDetail | null | undefined, next: TaskDetail): string | null {
  const archivedAt = typeof next.archived_at === "string" && next.archived_at.trim() ? next.archived_at : null;
  if (!archivedAt) return null;
  if (previous && previous.id === next.id && typeof previous.archived_at === "string" && previous.archived_at.trim()) {
    return null;
  }
  return archivedAt;
}

/**
 * What a failed read does. A first read, a visible reload or a read with nothing shown yet shows
 * the error. A quiet refresh keeps what the panel shows through a transient failure, but a
 * permanent one (revoked access, Tasks turned off, a deleted task) clears it and shows the error,
 * so nothing stale stays visible or readable through WebMCP.
 */
export function failedReadEffect(
  error: Pick<TasksError, "status" | "code">,
  read: { quiet: boolean; hasData: boolean },
): { showError: boolean; clearData: boolean } {
  const permanent = isPermanentTasksError(error);
  return { showError: !read.quiet || !read.hasData || permanent, clearData: permanent };
}

/**
 * What a failed board read does. On top of `failedReadEffect`, a permanent failure (revoked
 * access, Tasks turned off) also closes the open task, so none of its data stays on screen or
 * readable through WebMCP.
 */
export function failedListReadEffect(
  error: Pick<TasksError, "status" | "code">,
  read: { quiet: boolean; hasData: boolean },
): { showError: boolean; clearTasks: boolean; clearOpenTask: boolean } {
  const effect = failedReadEffect(error, read);
  return { showError: effect.showError, clearTasks: effect.clearData, clearOpenTask: effect.clearData };
}

/** The board state WebMCP tools read, kept current outside React's render cycle. */
export interface ListSnapshot {
  tasks: TaskSummary[];
  listLoaded: boolean;
}

/**
 * Publishes a finished board read to the snapshot the WebMCP tools read, then wakes whoever waits
 * for the first read. React renders the new state later, so a cold-boot `list_tasks` woken here
 * must find the tasks in the snapshot already. `tasks` is `null` when the read keeps what the
 * board shows (a transient failure during a quiet refresh).
 */
export function publishListRead(snapshot: ListSnapshot, tasks: TaskSummary[] | null, wake: () => void): void {
  if (tasks) snapshot.tasks = tasks;
  snapshot.listLoaded = true;
  wake();
}

/**
 * Sends one offered task action, exactly as Hub's routes take it (crates/ext-tasks/src/lib.rs):
 * `complete` and `cancel` send no body (never `force`), and neither does `archive`
 * (`task:archive`, which takes none); `wake` and `request_changes` send only
 * the fields their strict bodies accept.
 */
export function sendTaskAction(send: GatewaySend, request: TaskActionRequest): Promise<GatewayAnswer> {
  const id = request.taskId;
  switch (request.action) {
    case "move_to_todo":
      return send("PATCH", `/tasks/${id}`, { status: "todo" });
    case "start":
      return send("POST", `/tasks/${id}/start`, {});
    case "complete":
      return send("POST", `/tasks/${id}/complete`);
    case "cancel":
      return send("POST", `/tasks/${id}/cancel`);
    case "archive":
      return send("POST", `/tasks/${id}/archive`);
    case "wake":
      return send("POST", `/tasks/${id}/wake`, { request_id: request.requestId, instance_id: request.instanceId });
    case "request_changes":
      return send("POST", `/tasks/${id}/request-changes`, {
        review_approval_id: request.reviewApprovalId,
        feedback: request.feedback,
        request_id: request.requestId,
      });
  }
}

export interface TaskActionRun {
  outcome: ActionOutcome;
  /** The task as Hub describes it after the action, refused or not; what the panel shows next. */
  refreshed: TaskDetailResult;
}

/**
 * Runs an action, then re-reads the task with `readTaskDetail`, so the panel shows Hub's answer,
 * not a guess: an accepted action shows its new state and offers, and a refused or stale one
 * shows what Hub offers now.
 */
export async function runTaskAction(
  send: GatewaySend,
  request: TaskActionRequest,
  previous: TaskDetail | null = null,
): Promise<TaskActionRun> {
  let answer: GatewayAnswer;
  try {
    answer = await sendTaskAction(send, request);
  } catch (err) {
    answer = { status: 0, body: null, error: unreachableError(err).message, code: null };
  }
  const outcome = actionOutcome(request.action, answer);
  const refreshed = await readTaskDetail((path) => send("GET", path), request.taskId, previous);
  return { outcome, refreshed };
}

/** The Conn Project the panel shows (`context.projectId`), trimmed; `null` when none. */
export function projectKeyOf(context: { projectId?: string | null } | null | undefined): string | null {
  const raw = context?.projectId;
  return typeof raw === "string" && raw.trim() ? raw.trim() : null;
}

/** What a read was started for: its sequence number and the Project shown then. */
export interface ReadTicket {
  seq: number;
  project: string | null;
}

/**
 * Whether a reply may still be shown: no newer read started, and the panel still shows the
 * Project it was read for. A reply read before a Project switch never shows under the new one.
 */
export function isCurrentReply(ticket: ReadTicket, now: ReadTicket): boolean {
  return ticket.seq === now.seq && ticket.project === now.project;
}
