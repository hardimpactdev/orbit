// The read-only Hub history viewer (slice 4D-4): which agents open it instead of their live
// conversation, the targeted attempt read (`GET /tasks/{task}/history?attempt={id}`), a transient
// decoder for the export's messages and tool activity, and the in-memory session that holds them.
//
// Content decoded here lives only in a `HistoryViewerSession` the viewer owns: it is never written
// to localStorage, the board snapshot WebMCP reads, logs, a composer or a live Station fallback,
// and it is dropped on invalidation, archive, access loss, navigation and close. The availability
// decoder in `omega.ts` keeps stripping content; this one is the only place that reads it.

import type { HistoryAttempt, HistoryStatus, TaskAgent, TaskDetail, TaskHistoryState, TaskStatus } from "@/types";
import { agentHistory } from "./detail";
import type { GatewayAnswer } from "./loading";

const ENDED: ReadonlySet<TaskStatus> = new Set(["completed", "failed", "cancelled"]);
const STATUSES: ReadonlySet<string> = new Set(["complete", "incomplete", "unavailable", "archived"]);

type Json = Record<string, unknown>;

function isObject(value: unknown): value is Json {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function text(value: unknown): string | null {
  return typeof value === "string" && value.trim() ? value : null;
}

function positiveInt(value: unknown): number | null {
  return typeof value === "number" && Number.isSafeInteger(value) && value > 0 ? value : null;
}

// ── Which agents open the viewer ──────────────────────────────────────────────────────────────

/**
 * Whether the task's instance is removed, so its agents' conversations can only be read from Hub's
 * kept history. Hub's `hub.instance_state` decides: `missing` (gone from Hub) and `removing` (being
 * torn down) are removed, and so is an ended task, which Hub reports `unknown` or `unassigned` once
 * its binding is removed (`wake.rs` `observe`, `lifecycle.rs` end). An archived task is removed too.
 * Live and sleeping instances are not, and neither is an open task Hub reports `unknown` or a read
 * without `hub` (no inventory or access): not knowing never counts as removed.
 */
export function instanceRemoved(task: Pick<TaskDetail, "status" | "hub" | "archived_at">): boolean {
  if (typeof task.archived_at === "string" && task.archived_at.trim()) return true;
  const hub = task.hub ?? null;
  if (!hub) return false;
  switch (hub.instance_state) {
    case "missing":
    case "removing":
      return true;
    case "unknown":
    case "unassigned":
      return ENDED.has(task.status);
    default:
      return false;
  }
}

/** What clicking an agent row opens. */
export type AgentRoute =
  | { kind: "history"; agentId: number }
  | { kind: "native"; environmentId: string; threadId: string }
  | { kind: "none" };

/** The agent the row names, and its Conn conversation when it has one. */
export interface AgentPick {
  agentId: number;
  environmentId: string | null;
  threadId: string | null;
  /** What the row offered; a history row never falls back to the live conversation. */
  via?: "native" | "history";
}

/**
 * Where an agent click goes: an agent on a removed instance opens the read-only Hub history in the
 * panel, never `openTaskAgent`; a live or sleeping one opens its native conversation.
 */
export function agentRoute(task: TaskDetail | null, pick: AgentPick): AgentRoute {
  if (task && instanceRemoved(task)) return { kind: "history", agentId: pick.agentId };
  if (!task && pick.via === "history") return { kind: "none" };
  if (pick.environmentId && pick.threadId) {
    return { kind: "native", environmentId: pick.environmentId, threadId: pick.threadId };
  }
  return { kind: "none" };
}

/**
 * The attempts the viewer offers for an agent, from the task's history availability: matched by
 * `agent_id` first and by environment and thread only when Hub names no `agent_id`.
 */
export function viewerAttempts(agent: Pick<TaskAgent, "id" | "conn">, state: TaskHistoryState | null): HistoryAttempt[] {
  if (!state || state.status !== "loaded") return [];
  return agentHistory(agent as TaskAgent, state.history.attempts);
}

// ── Transient content ─────────────────────────────────────────────────────────────────────────

export type ViewerRole = "user" | "assistant" | "unknown";

/** One exported message, as text only. */
export interface ViewerMessage {
  key: string;
  role: ViewerRole;
  /** `user_message`, `assistant_message`, `proposed_plan` or Station's own word. */
  kind: string | null;
  text: string | null;
  /** Conn dropped the text from its store. */
  textOmitted: boolean;
}

/** One entry of the export's tool activity. */
export interface ViewerTool {
  key: string;
  name: string;
  status: string | null;
  detail: string | null;
}

/** One export (an attempt's own thread or a child thread) with its content. */
export interface ViewerExport {
  status: HistoryStatus;
  raw_status?: string;
  reason: string | null;
  omitted: string | null;
  exported_at: string | null;
  messages: ViewerMessage[];
  tools: ViewerTool[];
  /** Hub sent content this version cannot read; it is not shown. */
  unreadable: boolean;
}

export interface ViewerChild {
  conn: { environment_id: string; thread_id: string } | null;
  export: ViewerExport;
}

export interface ViewerAttempt {
  id: number;
  agent_id: number | null;
  role: string | null;
  provider: string | null;
  model: string | null;
  accepted_at: string | null;
  main: ViewerExport;
  children: ViewerChild[];
}

function omittedText(value: unknown): string | null {
  if (value == null) return null;
  if (typeof value === "string") return value.trim() ? value : null;
  try {
    return JSON.stringify(value);
  } catch {
    return null;
  }
}

function roleOf(raw: Json): ViewerRole {
  if (raw.role === "user" || raw.role === "assistant") return raw.role;
  const kind = text(raw.type) ?? text(raw.kind);
  if (kind === "user_message") return "user";
  if (kind === "assistant_message" || kind === "proposed_plan") return "assistant";
  return "unknown";
}

function decodeMessages(raw: unknown): { list: ViewerMessage[]; unreadable: boolean } {
  if (raw == null) return { list: [], unreadable: false };
  // Hub shows stored text that is not JSON as the text it is.
  if (typeof raw === "string") {
    return { list: raw.trim() ? [{ key: "m0", role: "unknown", kind: null, text: raw, textOmitted: false }] : [], unreadable: false };
  }
  if (!Array.isArray(raw)) return { list: [], unreadable: true };
  let unreadable = false;
  const list: ViewerMessage[] = [];
  raw.forEach((item, index) => {
    if (typeof item === "string") {
      list.push({ key: `m${index}`, role: "unknown", kind: null, text: item, textOmitted: false });
      return;
    }
    if (!isObject(item)) {
      unreadable = true;
      return;
    }
    const omitted = item.textOmitted === true || item.text_omitted === true;
    const body = typeof item.text === "string" ? item.text : null;
    const id = text(item.itemId) ?? text(item.item_id) ?? text(item.id);
    list.push({
      key: id ? `${id}#${index}` : `m${index}`,
      role: roleOf(item),
      kind: text(item.type) ?? text(item.kind),
      text: omitted ? null : body,
      textOmitted: omitted || body === null,
    });
  });
  return { list, unreadable };
}

function decodeTools(raw: unknown): { list: ViewerTool[]; unreadable: boolean } {
  if (raw == null) return { list: [], unreadable: false };
  if (typeof raw === "string") {
    return { list: raw.trim() ? [{ key: "t0", name: raw, status: null, detail: null }] : [], unreadable: false };
  }
  if (!Array.isArray(raw)) return { list: [], unreadable: true };
  let unreadable = false;
  const list: ViewerTool[] = [];
  raw.forEach((item, index) => {
    if (!isObject(item)) {
      if (typeof item === "string" && item.trim()) list.push({ key: `t${index}`, name: item, status: null, detail: null });
      else unreadable = true;
      return;
    }
    list.push({
      key: `t${index}`,
      name: text(item.tool) ?? text(item.name) ?? text(item.title) ?? text(item.kind) ?? "Tool",
      status: text(item.status),
      detail: text(item.summary) ?? text(item.command) ?? text(item.description),
    });
  });
  return { list, unreadable };
}

/** One export with its content; everything off the contract is left out, never guessed. */
export function decodeViewerExport(raw: unknown): ViewerExport {
  const history = isObject(raw) ? raw : {};
  const word = typeof history.status === "string" ? history.status : null;
  const known = word !== null && STATUSES.has(word);
  const empty = !known || word === "archived" || word === "unavailable";
  const messages = empty ? { list: [], unreadable: false } : decodeMessages(history.messages);
  const tools = empty ? { list: [], unreadable: false } : decodeTools(history.tool_activity);
  return {
    status: known ? (word as HistoryStatus) : "unknown",
    ...(known || word === null ? {} : { raw_status: word }),
    reason: text(history.reason),
    omitted: omittedText(history.omitted),
    exported_at: text(history.exported_at),
    messages: messages.list,
    tools: tools.list,
    unreadable: messages.unreadable || tools.unreadable,
  };
}

function connOf(raw: unknown): ViewerChild["conn"] {
  if (!isObject(raw)) return null;
  const env = text(raw.environment_id);
  const thread = text(raw.thread_id);
  return env && thread ? { environment_id: env, thread_id: thread } : null;
}

/**
 * The attempt `attemptId` of one targeted history page, with its content, and the task's
 * `archived_at`. `null` when the page is off the contract.
 */
export function decodeHistoryContentPage(
  body: unknown,
  attemptId: number,
): { archivedAt: string | null; attempt: ViewerAttempt | null } | null {
  if (!isObject(body) || !isObject(body.data) || !Array.isArray(body.data.attempts)) return null;
  const raw = body.data.attempts.find((row) => isObject(row) && row.id === attemptId);
  const attempt: ViewerAttempt | null = isObject(raw)
    ? {
        id: attemptId,
        agent_id: positiveInt(raw.agent_id),
        role: text(raw.role),
        provider: text(raw.provider),
        model: text(raw.model),
        accepted_at: text(raw.accepted_at),
        main: decodeViewerExport(raw.history),
        children: Array.isArray(raw.children)
          ? raw.children.filter(isObject).map((child) => ({ conn: connOf(child.conn), export: decodeViewerExport(child.history) }))
          : [],
      }
    : null;
  return { archivedAt: text(body.data.archived_at), attempt };
}

// ── The targeted read ─────────────────────────────────────────────────────────────────────────

/** What one targeted read ends in. */
export type ViewerRead =
  | { status: "loaded"; attempt: ViewerAttempt }
  | { status: "archived" }
  | { status: "denied"; message: string }
  | { status: "unavailable"; message: string }
  | { status: "failed"; message: string };

const UNKNOWN_ATTEMPT = "Orbit has no kept conversation for this attempt.";

/** The path of one attempt's history: `attempt` is the conversation row ID (`attempts[].id`). */
export function historyAttemptPath(taskId: number, attemptId: number): string {
  return `/tasks/${taskId}/history?attempt=${attemptId}`;
}

/**
 * Reads one attempt's history with its content. `403 node_access.required` is an access denial and
 * `404 not_found` (an unknown attempt, or one of another task) reads as unavailable; neither is an
 * unexpected error. Never throws.
 */
export async function readHistoryAttempt(
  get: (path: string) => Promise<GatewayAnswer>,
  taskId: number,
  attemptId: number,
): Promise<ViewerRead> {
  if (positiveInt(taskId) === null || positiveInt(attemptId) === null) {
    return { status: "unavailable", message: UNKNOWN_ATTEMPT };
  }
  let res: GatewayAnswer;
  try {
    res = await get(historyAttemptPath(taskId, attemptId));
  } catch (err) {
    return { status: "failed", message: `The Orbit Gateway did not answer: ${err instanceof Error ? err.message : String(err)}` };
  }
  if (res.error) {
    if (res.status === 403 || res.code === "node_access.required") {
      return { status: "denied", message: "Reading this conversation history needs Gateway access." };
    }
    if (res.status === 404 || res.code === "not_found") return { status: "unavailable", message: UNKNOWN_ATTEMPT };
    return { status: "failed", message: `Conversation history could not be read: ${res.error}` };
  }
  const page = decodeHistoryContentPage(res.body, attemptId);
  if (!page) return { status: "failed", message: `The Orbit Gateway sent an unexpected /tasks/${taskId}/history response.` };
  if (page.archivedAt || page.attempt?.main.status === "archived") return { status: "archived" };
  if (!page.attempt) return { status: "unavailable", message: UNKNOWN_ATTEMPT };
  return { status: "loaded", attempt: page.attempt };
}

// ── The session ───────────────────────────────────────────────────────────────────────────────

export type ViewerState =
  | { phase: "idle" }
  | { phase: "loading"; attemptId: number }
  | { phase: "loaded"; attempt: ViewerAttempt }
  | { phase: "archived" }
  | { phase: "denied"; message: string }
  | { phase: "unavailable"; message: string }
  | { phase: "failed"; message: string };

/**
 * The viewer's content, in memory only. Each read carries a sequence number; `invalidate`,
 * `archive` and `dispose` bump it, clearing the content at once and dropping any read in flight.
 */
export class HistoryViewerSession {
  private seq = 0;
  private disposed = false;
  private state: ViewerState = { phase: "idle" };
  private readonly listeners = new Set<() => void>();

  constructor(
    private readonly get: (path: string) => Promise<GatewayAnswer>,
    readonly taskId: number,
  ) {}

  snapshot = (): ViewerState => this.state;

  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  };

  get isDisposed(): boolean {
    return this.disposed;
  }

  private set(next: ViewerState): void {
    this.state = next;
    for (const listener of [...this.listeners]) listener();
  }

  /** Reads attempt `attemptId`; an answer overtaken by a newer read or an invalidation is dropped. */
  async load(attemptId: number): Promise<void> {
    if (this.disposed) return;
    const seq = ++this.seq;
    this.set({ phase: "loading", attemptId });
    const read = await readHistoryAttempt(this.get, this.taskId, attemptId);
    if (this.disposed || seq !== this.seq) return;
    switch (read.status) {
      case "loaded":
        this.set({ phase: "loaded", attempt: read.attempt });
        break;
      case "archived":
        this.set({ phase: "archived" });
        break;
      default:
        this.set({ phase: read.status, message: read.message });
    }
  }

  /** Shows a state without reading (an archived or unavailable attempt): the content goes. */
  show(next: Exclude<ViewerState, { phase: "loading" } | { phase: "loaded" }>): void {
    if (this.disposed) return;
    this.seq += 1;
    if (this.state.phase === next.phase && next.phase === "idle") return;
    this.set(next);
  }

  /** Clears the content and drops the read in flight (an SSE invalidation or access loss). */
  invalidate(): void {
    this.show({ phase: "idle" });
  }

  /** The task was archived: its history is gone from Hub, so it goes here too. */
  archive(): void {
    this.show({ phase: "archived" });
  }

  /** Closes the session for good: nothing it read stays reachable. */
  dispose(): void {
    if (this.disposed) return;
    this.seq += 1;
    this.state = { phase: "idle" };
    this.disposed = true;
    for (const listener of [...this.listeners]) listener();
    this.listeners.clear();
  }
}

/**
 * Puts the first message of a loaded export at the top of the scroll area. `container` scrolls;
 * `first` is the first message's element, or `null` when the export has none.
 */
export function scrollToFirstMessage(
  container: { scrollTop: number } | null,
  first: { offsetTop: number } | null,
  containerOffsetTop = 0,
): void {
  if (!container) return;
  container.scrollTop = first ? Math.max(0, first.offsetTop - containerOffsetTop) : 0;
}

/** The native host action that opens an agent's live conversation. */
export interface OpenTaskAgentAction {
  action: "openTaskAgent";
  environmentId: string;
  threadId: string;
  taskId: number;
  agentLabel: string;
  agentRole: string;
}

/**
 * Opens a clicked agent: a removed instance's agent shows the read-only Hub history in the panel
 * (`showHistory`), and only a live or sleeping one sends `openTaskAgent` (`dispatch`).
 */
export async function openAgent(
  task: TaskDetail | null,
  taskId: number,
  open: AgentPick & { title: string; detail: string },
  deps: { dispatch: (action: OpenTaskAgentAction) => Promise<void>; showHistory: (agentId: number) => void },
): Promise<AgentRoute["kind"]> {
  const route = agentRoute(task && task.id === taskId ? task : null, open);
  if (route.kind === "history") deps.showHistory(route.agentId);
  else if (route.kind === "native") {
    await deps.dispatch({
      action: "openTaskAgent",
      environmentId: route.environmentId,
      threadId: route.threadId,
      taskId,
      agentLabel: open.title,
      agentRole: open.detail,
    });
  }
  return route.kind;
}
