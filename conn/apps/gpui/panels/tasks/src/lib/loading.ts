// Reading the board from the Gateway, and what a failed read does to what the panel shows.

import type { TaskDetail, TaskSummary } from "@/types";
import { type ActionOutcome, type TaskActionRequest, actionOutcome } from "./actions";
import { type TasksError, isPermanentTasksError } from "./board";
import { decodeTaskAgents, decodeTaskDetail, decodeTasksPage, hydrateTaskWorkspaces, mergeTaskDetailAgents } from "./omega";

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
 * Opens a task: `GET /tasks/{id}`, its agents, and best-effort its Instance's descriptive
 * workspace. Only reads: opening a task never starts, wakes or changes anything, even when Hub
 * reports the task instance asleep and offers `wake`.
 */
export async function readTaskDetail(get: (path: string) => Promise<GatewayAnswer>, taskId: number): Promise<TaskDetailResult> {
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
  const agents = agentsRes && !agentsRes.error && agentsRes.body ? decodeTaskAgents(agentsRes.body) : null;
  const withAgents = agents ? mergeTaskDetailAgents(decoded, agents) : decoded;
  const [hydrated] = await hydrateTaskWorkspaces([withAgents], async (path) => {
    const answer = await get(path);
    if (answer.error) throw new Error(answer.error);
    return answer.body;
  });
  return { ok: true, detail: hydrated ?? withAgents };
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
 * `complete` and `cancel` send no body (never `force`); `wake` and `request_changes` send only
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
): Promise<TaskActionRun> {
  let answer: GatewayAnswer;
  try {
    answer = await sendTaskAction(send, request);
  } catch (err) {
    answer = { status: 0, body: null, error: unreachableError(err).message, code: null };
  }
  const outcome = actionOutcome(request.action, answer);
  const refreshed = await readTaskDetail((path) => send("GET", path), request.taskId);
  return { outcome, refreshed };
}
