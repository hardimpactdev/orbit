// Orbit Omega's task views, adapted to the board and detail models. Port of
// `crates/conn-orbit/src/tasks.rs` (`normalise_omega_task`, `normalise_detail`,
// `decode_tasks_page`, `decode_omega_insights`) and `client.rs` (`hydrate_workspaces`).

import type {
  AttentionKind,
  Deliverable,
  HubTaskState,
  HubUnrecognized,
  InsightsPeriod,
  ProjectTaskInsights,
  Subtask,
  SubtaskCounts,
  SubtaskStatus,
  TaskAgent,
  TaskAttention,
  TaskDetail,
  TaskMetrics,
  TaskInsights,
  TaskStatus,
  TaskSummary,
  TaskWorkspace,
  TodoReadiness,
} from "@/types";

const TASK_STATUSES: ReadonlySet<string> = new Set<TaskStatus>([
  "backlog",
  "todo",
  "reserved",
  "running",
  "reviewing",
  "settling",
  "waiting_for_review",
  "completed",
  "failed",
  "cancelled",
]);
const ATTENTION_KINDS: ReadonlySet<string> = new Set<AttentionKind>([
  "question",
  "direction",
  "failure",
  "removal_failure",
  "blocked",
  "waiting",
  "observation",
  "unknown",
]);

/**
 * The kind of each attention reason Hub sets (`ext-tasks` `AttentionReason`). Only real
 * breakage is a failure: a reason that holds the task for a person's decision is `blocked`, and
 * one that waits on a machine is `waiting`. A reason missing here reads as `unknown`.
 */
export const ATTENTION_REASON_KIND: Readonly<Record<string, AttentionKind>> = {
  agent_question: "question",
  approval: "direction",
  missing_receipt: "failure",
  turn_failed: "failure",
  check_failed: "failure",
  publish_failed: "failure",
  start_failed: "failure",
  cleanup_failed: "removal_failure",
  wake_failed: "blocked",
  review_limit: "blocked",
  review_blocked: "blocked",
  pull_request_merged: "blocked",
  node_offline: "waiting",
};

const HUB_POWER: ReadonlySet<string> = new Set(["unknown", "awake", "asleep"]);
const HUB_SETUP: ReadonlySet<string> = new Set(["unknown", "ready", "not_ready"]);
const HUB_STATION: ReadonlySet<string> = new Set(["unknown", "unavailable", "usable"]);
const HUB_INSTANCE_STATES: ReadonlySet<string> = new Set([
  "unassigned",
  "creating",
  "asleep",
  "waking",
  "awake",
  "failed",
  "removing",
  "missing",
  "unknown",
]);
const HUB_ACTIONS: ReadonlySet<string> = new Set(["move_to_todo", "start", "complete", "cancel", "request_changes", "wake"]);
const PR_STATES: ReadonlySet<string> = new Set(["open", "merged", "closed"]);
const POWER_STATES: ReadonlySet<string> = new Set(["running", "stopped"]);

type Json = Record<string, unknown>;

function isObject(value: unknown): value is Json {
  return !!value && typeof value === "object" && !Array.isArray(value);
}

function isInteger(value: unknown): value is number {
  return typeof value === "number" && Number.isInteger(value);
}

/** Adapts the Omega task view to the established board and detail models. */
export function normaliseOmegaTask(row: unknown): unknown {
  if (!isObject(row)) return row;
  const value: Json = { ...row };
  if (isObject(value.attention)) value.attention = decodeAttention(value.attention);
  // A status this version does not name stays on the board as `unknown`, its word kept.
  if (typeof value.status === "string" && !TASK_STATUSES.has(value.status)) {
    value.raw_status = value.status;
    value.status = "unknown";
  }
  if ("todo_readiness" in value) value.todo_readiness = decodeTodoReadiness(value.todo_readiness);
  if ("last_admission_refusal" in value) {
    value.last_admission_refusal = typeof value.last_admission_refusal === "string" ? value.last_admission_refusal : null;
  }
  if ("hub" in value) value.hub = decodeHubState(value.hub);
  // Omega embeds subtasks instead of counting them.
  if (!("subtask_counts" in value) && Array.isArray(value.subtasks)) {
    const counts: SubtaskCounts = { total: 0, todo: 0, running: 0, completed: 0, failed: 0, cancelled: 0 };
    for (const sub of value.subtasks) {
      counts.total += 1;
      const status = isObject(sub) ? sub.status : undefined;
      if (status === "todo") counts.todo += 1;
      else if (status === "running" || status === "reviewing") counts.running += 1;
      else if (status === "completed") counts.completed += 1;
      else if (status === "failed") counts.failed += 1;
      else if (status === "cancelled") counts.cancelled += 1;
    }
    value.subtask_counts = counts;
  }
  if (isObject(value.project)) {
    const project: Json = { ...value.project };
    for (const key of ["name", "slug"]) if (project[key] == null) project[key] = "";
    value.project = project;
  }
  return value;
}

/**
 * Hub's attention `{ reason, message, since }` with its kind named from the reason, and its
 * question when it asks one. A legacy `{ kind }` keeps a kind this version names; anything else
 * reads as `unknown`, never as a failure.
 */
export function decodeAttention(raw: Json): TaskAttention {
  const reason = typeof raw.reason === "string" ? raw.reason : null;
  const message = typeof raw.message === "string" ? raw.message : null;
  const since = typeof raw.since === "string" ? raw.since : null;
  let kind: AttentionKind;
  if (reason !== null) kind = ATTENTION_REASON_KIND[reason] ?? "unknown";
  else if (typeof raw.kind === "string" && ATTENTION_KINDS.has(raw.kind)) kind = raw.kind as AttentionKind;
  else kind = "unknown";
  const question =
    kind === "question" ? (typeof raw.question === "string" ? raw.question : message) : typeof raw.question === "string" ? raw.question : undefined;
  return {
    kind,
    reason,
    message,
    since,
    ...(question !== undefined ? { question } : {}),
  };
}

/** Hub's `todo_readiness`, or `null` when absent or off the contract. */
export function decodeTodoReadiness(raw: unknown): TodoReadiness | null {
  if (!isObject(raw) || typeof raw.ready !== "boolean") return null;
  const issues = Array.isArray(raw.issues)
    ? raw.issues.flatMap((issue) =>
        isObject(issue) && typeof issue.code === "string" && typeof issue.message === "string"
          ? [{ code: issue.code, message: issue.message }]
          : [],
      )
    : [];
  return { ready: raw.ready, issues };
}

/**
 * Hub's `hub` evidence (`HubTaskState`). Absent or missing fields read as `unknown`; a value
 * this version does not name reads as `unknown` too and is kept in `unrecognized`, so the view
 * can say what Hub sent. `null` when Hub sent no evidence at all.
 */
export function decodeHubState(raw: unknown): HubTaskState | null {
  if (!isObject(raw)) return null;
  const fields: Json = raw;
  // Decoding twice (a detail is normalised, then read as a row) keeps what the first pass found.
  const unrecognized: HubUnrecognized[] = Array.isArray(raw.unrecognized)
    ? raw.unrecognized.filter(
        (u): u is HubUnrecognized => isObject(u) && typeof u.field === "string" && typeof u.value === "string",
      )
    : [];
  const note = (field: HubUnrecognized["field"], value: string) => {
    if (!unrecognized.some((u) => u.field === field && u.value === value)) unrecognized.push({ field, value });
  };
  function literal<T extends string>(field: HubUnrecognized["field"], known: ReadonlySet<string>): T {
    const value = fields[field];
    if (typeof value === "string" && known.has(value)) return value as T;
    if (value != null) note(field, typeof value === "string" ? value : JSON.stringify(value));
    return "unknown" as T;
  }
  const power = literal<HubTaskState["power"]>("power", HUB_POWER);
  const setup = literal<HubTaskState["setup"]>("setup", HUB_SETUP);
  const station = literal<HubTaskState["station"]>("station", HUB_STATION);
  const instance_state = literal<HubTaskState["instance_state"]>("instance_state", HUB_INSTANCE_STATES);
  const available_actions: string[] = [];
  if (Array.isArray(raw.available_actions)) {
    for (const action of raw.available_actions) {
      if (typeof action !== "string") continue;
      available_actions.push(action);
      if (!HUB_ACTIONS.has(action)) note("available_actions", action);
    }
  }
  return {
    power,
    setup,
    station,
    instance_state,
    instance_id: isInteger(raw.instance_id) ? raw.instance_id : null,
    available_actions,
    review_approval_id: typeof raw.review_approval_id === "string" ? raw.review_approval_id : null,
    unrecognized,
  };
}

/** Whether a field holds a value this version does not name (absent and null are fine). */
function unknownLiteral(field: unknown, known: ReadonlySet<string>): boolean {
  return field != null && !(typeof field === "string" && known.has(field));
}

/** An attention the board cannot name: present, but not an object with a known kind. */
function unknownAttention(attention: unknown): boolean {
  if (attention == null) return false;
  return !(isObject(attention) && typeof attention.kind === "string" && ATTENTION_KINDS.has(attention.kind));
}

/**
 * A list row the board can show, or `null` when it is off the contract (an attention that is
 * not an object, an unknown pull request state or power state, or a missing id, title or
 * project). A row off the contract is left out, not the page. An unknown status stays as
 * `unknown`, an unknown attention reason as an `unknown` attention, and unknown Hub evidence as
 * `unknown` with its word kept.
 */
export function decodeTaskRow(row: unknown): TaskSummary | null {
  const value = normaliseOmegaTask(row);
  if (!isObject(value)) return null;
  if (!isInteger(value.id) || typeof value.title !== "string") return null;
  if (typeof value.status !== "string") return null;
  const project = value.project;
  if (!isObject(project) || !isInteger(project.id) || typeof project.slug !== "string" || typeof project.name !== "string") {
    return null;
  }
  if (unknownAttention(value.attention)) return null;
  if (isObject(value.pull_request) && unknownLiteral(value.pull_request.state, PR_STATES)) return null;
  if (value.pull_request != null && !isObject(value.pull_request)) return null;
  if (isObject(value.workspace) && unknownLiteral(value.workspace.power_state, POWER_STATES)) return null;
  if (value.instance_id != null && !isInteger(value.instance_id)) return null;
  // `created_at` / `updated_at` are `null_default` strings and `last_activity_at` an optional
  // string: absent or null is fine, any other type puts the row off the contract.
  for (const key of ["created_at", "updated_at", "last_activity_at"]) {
    if (value[key] != null && typeof value[key] !== "string") return null;
  }
  return value as unknown as TaskSummary;
}

const SUBTASK_STATUSES: ReadonlySet<string> = new Set([
  "todo",
  "reserved",
  "running",
  "reviewing",
  "completed",
  "failed",
  "cancelled",
]);

/** A Rust `null_default` string: absent or null reads as empty; other types read as empty too. */
function textOrEmpty(value: unknown): string {
  return typeof value === "string" ? value : "";
}

/** One deliverable (`id`, `type`, `description` required), or `null` when it is off the contract. */
function decodeDeliverable(raw: unknown): Deliverable | null {
  if (!isObject(raw)) return null;
  if (typeof raw.id !== "string" || typeof raw.type !== "string" || typeof raw.description !== "string") return null;
  return raw as unknown as Deliverable;
}

/** `null_default` deliverables: absent or null is empty; one off the contract fails the list. */
function decodeDeliverables(raw: unknown): Deliverable[] | null {
  if (raw == null) return [];
  if (!Array.isArray(raw)) return null;
  const out: Deliverable[] = [];
  for (const item of raw) {
    const decoded = decodeDeliverable(item);
    if (!decoded) return null;
    out.push(decoded);
  }
  return out;
}

/**
 * One subtask, as `RawSubtask` reads it: `id`, `position` and `title` are required; the brief,
 * deliverables and metrics default when absent or null; an unknown status reads as an unknown
 * state and an unknown attention reason as an `unknown` attention. Orbit records no per-subtask line delta, so line counts are dropped. `null`
 * when it is off the contract.
 */
export function decodeSubtask(raw: unknown): Subtask | null {
  if (!isObject(raw)) return null;
  if (!isInteger(raw.id) || !isInteger(raw.position) || typeof raw.title !== "string") return null;
  const deliverables = decodeDeliverables(raw.deliverables);
  if (!deliverables) return null;
  // Hub's `{ reason }` attention is named the same way as a task's.
  const attention = isObject(raw.attention) ? decodeAttention(raw.attention) : null;
  const status =
    typeof raw.status === "string" && SUBTASK_STATUSES.has(raw.status) ? (raw.status as SubtaskStatus) : "unknown";
  const metrics = isObject(raw.metrics) ? (raw.metrics as TaskMetrics) : {};
  return {
    id: raw.id,
    position: raw.position,
    title: raw.title,
    brief: textOrEmpty(raw.brief),
    deliverables,
    status,
    attention,
    current_implementer_agent_id: isInteger(raw.current_implementer_agent_id) ? raw.current_implementer_agent_id : null,
    metrics: { ...metrics, lines_added: null, lines_deleted: null },
  };
}

/**
 * One task detail (`{ data: task }`), as `try_decode_task_detail` reads it: the list row rules,
 * then the brief, subtasks (in position order), deliverables and agents. `null` when the task or
 * one of its subtasks is off the contract; an agent row off the contract is left out.
 */
export function decodeTaskDetail(body: unknown): TaskDetail | null {
  if (!isObject(body) || !("data" in body || "task" in body)) return null;
  const raw = "data" in body ? body.data : body.task;
  const value = normaliseOmegaDetail(raw);
  const summary = decodeTaskRow(value);
  if (!summary || !isObject(value)) return null;
  const subtasks: Subtask[] = [];
  if (value.subtasks != null) {
    if (!Array.isArray(value.subtasks)) return null;
    for (const item of value.subtasks) {
      const decoded = decodeSubtask(item);
      if (!decoded) return null;
      subtasks.push(decoded);
    }
  }
  subtasks.sort((a, b) => a.position - b.position);
  const agents = Array.isArray(value.agents) ? normalizeTaskAgents(value.agents) : [];
  return {
    ...(summary as TaskSummary),
    brief: textOrEmpty(value.brief),
    execution: isObject(value.execution) ? (value.execution as TaskDetail["execution"]) : null,
    metrics: isObject(value.metrics) ? (value.metrics as TaskMetrics) : null,
    subtasks,
    agents,
  };
}

const ACTIVE_AGENT_STATES = new Set(["working", "asking_for_input", "awaiting_approval"]);

function normalizeTaskAgents(rawList: unknown[]): TaskAgent[] {
  const rows: Array<{ agent: TaskAgent; hasExplicitCurrent: boolean; hasExplicitAttempt: boolean }> = [];
  for (const item of rawList) {
    if (!isObject(item) || !isInteger(item.id)) continue;
    const role = typeof item.role === "string" ? item.role : "agent";
    const subtaskIds = Array.isArray(item.subtask_ids)
      ? item.subtask_ids.filter(isInteger)
      : isInteger(item.subtask_id)
        ? [item.subtask_id]
        : [];
    const rawConn = isObject(item.conn) ? item.conn : null;
    const conn =
      rawConn &&
      typeof rawConn.environment_id === "string" &&
      rawConn.environment_id.length > 0 &&
      typeof rawConn.thread_id === "string" &&
      rawConn.thread_id.length > 0
        ? {
            environment_id: rawConn.environment_id,
            thread_id: rawConn.thread_id,
            ...(typeof rawConn.link === "string" ? { link: rawConn.link } : {}),
          }
        : null;
    const hasExplicitCurrent = typeof item.current === "boolean";
    const hasExplicitAttempt = typeof item.attempt === "number" && item.attempt >= 1;
    rows.push({
      hasExplicitCurrent,
      hasExplicitAttempt,
      agent: {
        ...(item as unknown as TaskAgent),
        id: item.id,
        role,
        scope: typeof item.scope === "string" ? item.scope : null,
        subtask_id: isInteger(item.subtask_id) ? item.subtask_id : null,
        subtask_ids: subtaskIds,
        provider: typeof item.provider === "string" ? item.provider : null,
        model: typeof item.model === "string" ? item.model : null,
        effort: typeof item.effort === "string" ? item.effort : null,
        state: typeof item.state === "string" ? item.state : null,
        conn,
      },
    });
  }

  // Orbit Hub's `GET /api/v1/tasks/{task}/agents` returns oldest-first agent records without
  // explicit `current` / `attempt` booleans. Derive them per (role, scope) group: active agents
  // and the latest agent in each group are current; earlier superseded attempts land below.
  const lastIndexByGroup = new Map<string, number>();
  const countByGroup = new Map<string, number>();
  const groupKeys: string[] = [];
  for (let i = 0; i < rows.length; i++) {
    const a = rows[i]!.agent;
    const scopeKey = a.subtask_ids && a.subtask_ids.length > 0 ? a.subtask_ids.join(",") : "task";
    const key = `${a.role}:${scopeKey}`;
    groupKeys.push(key);
    lastIndexByGroup.set(key, i);
  }
  return rows.map((entry, i) => {
    const key = groupKeys[i]!;
    const attempt = (countByGroup.get(key) ?? 0) + 1;
    countByGroup.set(key, attempt);
    const active = typeof entry.agent.state === "string" && ACTIVE_AGENT_STATES.has(entry.agent.state);
    const derivedCurrent = active || lastIndexByGroup.get(key) === i;
    return {
      ...entry.agent,
      current: entry.hasExplicitCurrent ? entry.agent.current : derivedCurrent,
      attempt: entry.hasExplicitAttempt ? entry.agent.attempt : attempt,
    };
  });
}

/**
 * Decodes `GET /api/v1/tasks/{task}/agents` (`{ data: [...] }`). Returns `null` when the body is
 * not an array envelope; individual malformed rows are skipped.
 */
export function decodeTaskAgents(body: unknown): TaskAgent[] | null {
  if (!isObject(body) || !Array.isArray(body.data)) return null;
  return normalizeTaskAgents(body.data);
}

/**
 * Merges agents fetched from `GET /api/v1/tasks/{task}/agents` into a decoded task detail when
 * `GET /api/v1/tasks/{task}` did not embed them.
 */
export function mergeTaskDetailAgents(detail: TaskDetail, agents: TaskAgent[]): TaskDetail {
  if (detail.agents.length > 0 || agents.length === 0) return detail;
  let execution = detail.execution ?? null;
  if (!execution?.implementer_mode) {
    const hasShared = agents.some((a) => a.role === "implementer" && a.scope === "shared");
    const hasPerSubtask = agents.some((a) => a.role === "implementer" && a.scope === "per_subtask");
    if (hasShared) execution = { ...execution, implementer_mode: "shared" };
    else if (hasPerSubtask && detail.subtasks.length > 0) execution = { ...execution, implementer_mode: "per_subtask" };
  }
  return { ...detail, execution, agents };
}

/**
 * The task of a detail read, with the literals this version does not name set aside: an
 * attention that is not an object, an unknown pull request state or power state reads as absent.
 */
export function normaliseOmegaDetail(row: unknown): unknown {
  const value = normaliseOmegaTask(row);
  if (!isObject(value)) return value;
  const out: Json = { ...value };
  if (unknownAttention(out.attention)) out.attention = null;
  if (isObject(out.pull_request) && unknownLiteral(out.pull_request.state, PR_STATES)) {
    out.pull_request = { ...out.pull_request, state: null };
  }
  if (isObject(out.workspace) && unknownLiteral(out.workspace.power_state, POWER_STATES)) {
    out.workspace = { ...out.workspace, power_state: null };
  }
  return out;
}

/** The `{ data, meta: { next_cursor } }` list envelope of `GET /api/v1/tasks`. */
export function decodeTasksPage(body: unknown): { rows: TaskSummary[]; skipped: number; nextCursor: string | null } | null {
  if (!isObject(body) || !Array.isArray(body.data)) return null;
  const meta = body.meta;
  let nextCursor: string | null = null;
  if (meta !== undefined && meta !== null) {
    if (!isObject(meta)) return null;
    const cursor = meta.next_cursor;
    if (typeof cursor === "string") nextCursor = cursor.trim() ? cursor : null;
    else if (cursor != null) return null;
  }
  const rows = body.data.map(decodeTaskRow).filter((row): row is TaskSummary => row !== null);
  return { rows, skipped: body.data.length - rows.length, nextCursor };
}

/** The Instance a task links: Hub's verified one first, else the task's binding. */
function linkedInstance(task: TaskSummary): number | null {
  return task.hub?.instance_id ?? task.instance_id ?? null;
}

/** Tasks the board should read an Instance for: no workspace yet, but an Instance linked. */
function needsInstance(task: TaskSummary): boolean {
  return task.workspace == null && linkedInstance(task) != null;
}

/**
 * The `GET /api/v1/instances` query to hydrate these tasks, or `null` when none needs it. A lone
 * task narrows the list to its project.
 */
export function instancesQueryFor(tasks: readonly TaskSummary[]): URLSearchParams | null {
  const first = tasks.find(needsInstance);
  if (!first) return null;
  const qs = new URLSearchParams({ limit: "200" });
  if (tasks.length === 1 && first.project?.slug) qs.set("project", first.project.slug);
  return qs;
}

/**
 * One core Instance row as a task workspace: its name, machine, branch and Conn environment only.
 * The inventory's status and power are not lifecycle evidence (Hub's `hub` evidence is), so they
 * are left out.
 */
export function workspaceFromInstance(id: number, row: Json): TaskWorkspace {
  const conn = isObject(row.conn) ? row.conn : null;
  return {
    instance_id: id,
    name: typeof row.name === "string" ? row.name : "",
    status: "",
    power_state: null,
    node: typeof row.node === "string" ? { id: 0, name: row.node } : null,
    branch: typeof row.branch === "string" ? row.branch : null,
    conn_environment_id: conn && typeof conn.environment_id === "string" ? conn.environment_id : null,
  };
}

/**
 * The tasks view links an Instance by ID; its name, machine and branch live in the core
 * inventory. Gives each task without a workspace the descriptive workspace of its listed Instance.
 */
export function hydrateWorkspaces<T extends TaskSummary>(tasks: readonly T[], instanceRows: readonly unknown[]): T[] {
  const instances = new Map<number, Json>();
  for (const row of instanceRows) {
    if (isObject(row) && isInteger(row.id)) instances.set(row.id, row);
  }
  return tasks.map((task) => {
    if (!needsInstance(task)) return task;
    const id = linkedInstance(task) as number;
    const row = instances.get(id);
    return row ? { ...task, workspace: workspaceFromInstance(id, row) } : task;
  });
}

/**
 * Reads every page of `GET /api/v1/instances` (following `meta.next_cursor`, each cursor once)
 * and hydrates the tasks. Best-effort: tasks stay readable when the Instances cannot be read.
 */
export async function hydrateTaskWorkspaces<T extends TaskSummary>(
  tasks: readonly T[],
  getJson: (path: string) => Promise<unknown>,
): Promise<T[]> {
  const qs = instancesQueryFor(tasks);
  if (!qs) return [...tasks];
  const rows: unknown[] = [];
  const seen = new Set<string>();
  try {
    for (let page = 0; page < 50; page++) {
      const body = await getJson(`/instances?${qs.toString()}`);
      if (!isObject(body) || !Array.isArray(body.data)) return [...tasks];
      rows.push(...body.data);
      const cursor = isObject(body.meta) ? body.meta.next_cursor : null;
      if (cursor == null) break;
      if (typeof cursor !== "string" || seen.has(cursor)) return [...tasks];
      seen.add(cursor);
      qs.set("cursor", cursor);
    }
  } catch {
    return [...tasks];
  }
  return hydrateWorkspaces(tasks, rows);
}

export function decodeProjectInsights(row: unknown): ProjectTaskInsights | null {
  if (!isObject(row) || !isInteger(row.project_id)) return null;
  const t = row.throughput;
  const c = row.cycle_time_seconds;
  const count = (v: unknown) => isInteger(v) && v >= 0;
  const optNum = (v: unknown) => v == null || typeof v === "number";
  if (!isObject(t) || !count(t.completed) || !count(t.failed) || !count(t.merged)) return null;
  if (!isObject(c) || !count(c.samples) || !optNum(c.p50) || !optNum(c.p90) || !optNum(c.p95)) return null;
  if (!count(row.review_rounds) || !isObject(row.failure_causes)) return null;
  if (!Object.values(row.failure_causes).every(count)) return null;
  return row as unknown as ProjectTaskInsights;
}

/**
 * Omega's `GET /api/v1/task-insights`: one row per Project. The board sums their throughput and
 * review rounds; Omega reports no earlier period, buckets or model breakdown. `null` when the
 * answer is not this shape, so the caller can fall back to the legacy decoder.
 */
export function decodeOmegaInsights(json: unknown, period: InsightsPeriod): TaskInsights | null {
  if (!isObject(json) || !Array.isArray(json.data)) return null;
  const projects: ProjectTaskInsights[] = [];
  for (const row of json.data) {
    const decoded = decodeProjectInsights(row);
    if (!decoded) return null;
    projects.push(decoded);
  }
  const sum = (read: (row: ProjectTaskInsights) => number) => projects.reduce((total, row) => total + read(row), 0);
  return {
    period,
    current: {
      tasks: sum((row) => row.throughput.completed + row.throughput.failed),
      completed: sum((row) => row.throughput.completed),
      merged: sum((row) => row.throughput.merged),
      review_rounds: sum((row) => row.review_rounds),
    },
    previous: {},
    weekly: [],
    daily: [],
    hourly: [],
    by_model: [],
    projects,
  };
}
