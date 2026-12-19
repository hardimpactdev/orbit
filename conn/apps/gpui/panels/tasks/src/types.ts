export interface ConnPanelTheme {
  appearance: "light" | "dark";
  vars: Record<string, string>;
}

export interface ConnPanelBridgeConfig {
  url: string;
  token: string;
}

/**
 * The iPhone host's `window.webkit.messageHandlers.connPanel` handler (`PanelBridge.swift`). The
 * page posts a request object and WebKit settles the promise with the host's reply, or rejects it
 * with the host's refusal text.
 */
export interface ConnWebKitMessageHandler {
  postMessage: (message: unknown) => Promise<unknown> | unknown;
}

/**
 * How this page reaches its Conn host: the Mac loopback bridge (`/api/send`, `/conn/host-action`,
 * `/conn/events`), or the iPhone WebKit message handler. The iPhone carries no URL or token: the
 * host binds every message to the panel's registration, origin and grant generation itself.
 */
export type ConnPanelHost =
  | ({ kind: "loopback" } & ConnPanelBridgeConfig)
  | { kind: "webkit"; handler: ConnWebKitMessageHandler };

export interface ConnPanelContext {
  ownerKey: string;
  threadId: string | null;
  projectId: string | null;
  workspaceRoot: string | null;
  settings?: Record<string, unknown>;
}

export interface WebMcpToolAnnotations {
  readOnlyHint?: boolean;
  destructiveHint?: boolean;
  idempotentHint?: boolean;
  openWorldHint?: boolean;
}

export interface WebMcpTool {
  name: string;
  description: string;
  inputSchema: Record<string, unknown>;
  annotations?: WebMcpToolAnnotations;
  execute: (input: Record<string, unknown>) => Promise<unknown> | unknown;
}

declare global {
  interface Navigator {
    modelContext?: {
      provideContext?: (context: { tools: WebMcpTool[] }) => void;
    };
  }
  interface Window {
    webkit?: { messageHandlers?: { connPanel?: ConnWebKitMessageHandler } };
    __connPanel?: {
      setBridge: (bridge: ConnPanelBridgeConfig) => void;
      setTheme: (theme: ConnPanelTheme) => void;
      setContext: (context: ConnPanelContext) => void;
      handleToolCall: (tool: string, args: unknown) => Promise<unknown>;
    };
    __connPanelPending?: Array<
      | { type: "bridge"; payload: ConnPanelBridgeConfig }
      | { type: "theme"; payload: ConnPanelTheme }
      | { type: "context"; payload: ConnPanelContext }
    >;
  }
}

export type TaskStatus =
  | "backlog"
  | "todo"
  | "reserved"
  | "running"
  | "reviewing"
  | "settling"
  | "waiting_for_review"
  | "completed"
  | "failed"
  | "cancelled"
  /** A status this version does not name; the Gateway's word is kept in `raw_status`. */
  | "unknown";

/** Board lanes, in board order (native `TaskLane::ALL`): a view over Orbit statuses. */
export type TaskLane = "backlog" | "todo" | "in_progress" | "done";

export type SubtaskStatus =
  | "todo"
  | "reserved"
  | "running"
  | "reviewing"
  | "completed"
  | "failed"
  | "cancelled"
  | "unknown";

export type AttentionKind =
  /** An agent asked a question (`agent_question`). */
  | "question"
  /** An agent asks for an approval (`approval`). */
  | "direction"
  /** The work broke: a failed turn, check, publish or start, or a missing receipt. */
  | "failure"
  /** The task instance could not be removed (`cleanup_failed`). */
  | "removal_failure"
  /** Nothing broke, but the task holds until a person decides (`review_limit`, `review_blocked`,
   * `wake_failed`, `pull_request_merged`). */
  | "blocked"
  /** The task waits on something that is not the user (`node_offline`). */
  | "waiting"
  | "observation"
  /** A reason this version does not name; it stays visible as-is. */
  | "unknown";

/** Every attention reason Hub sets (`ext-tasks` `AttentionReason`). */
export type HubAttentionReason =
  | "agent_question"
  | "approval"
  | "missing_receipt"
  | "turn_failed"
  | "check_failed"
  | "publish_failed"
  | "start_failed"
  | "wake_failed"
  | "review_limit"
  | "review_blocked"
  | "cleanup_failed"
  | "pull_request_merged"
  | "node_offline";

export interface TaskAttention {
  kind: AttentionKind;
  question?: string | null;
  /** Hub's attention reason (`HubAttentionReason`), or a word this version does not name. */
  reason?: string | null;
  message?: string | null;
  /** When the task started to need attention (RFC 3339). */
  since?: string | null;
}

/** Why a started task still waits for its Instance (Hub `start_waiting`). */
export interface TaskStartWaiting {
  code?: string | null;
  message?: string | null;
  since?: string | null;
  position?: number | null;
}

/** One reason a `backlog` task cannot move to `todo` yet (Hub `brief::Issue`). */
export interface TodoReadinessIssue {
  code: string;
  message: string;
}

/** Whether a `backlog` task can move to `todo` now, and what stops it (Hub `todo_readiness`). */
export interface TodoReadiness {
  ready: boolean;
  issues: TodoReadinessIssue[];
}

export type HubPower = "unknown" | "awake" | "asleep";
export type HubSetup = "unknown" | "ready" | "not_ready";
export type HubStation = "unknown" | "unavailable" | "usable";
export type HubInstanceState =
  | "unassigned"
  | "creating"
  | "asleep"
  | "waking"
  | "awake"
  | "failed"
  | "removing"
  | "missing"
  | "unknown";

/** A `hub` evidence value this version does not name, kept as the Gateway sent it. */
export interface HubUnrecognized {
  field: "power" | "setup" | "station" | "instance_state" | "available_actions";
  value: string;
}

/**
 * Hub's read-only snapshot of the task's instance (`HubTaskState`): the authoritative power,
 * setup, Station and instance evidence. Reading it never wakes anything. The detail view offers
 * exactly the actions in `available_actions` (lib/actions.ts `offeredActions`), and only when a
 * person presses one.
 */
export interface HubTaskState {
  power: HubPower;
  setup: HubSetup;
  station: HubStation;
  instance_state: HubInstanceState;
  instance_id: number | null;
  available_actions: string[];
  review_approval_id: string | null;
  /** Values Hub sent that this version does not name; each reads as `unknown` above. */
  unrecognized: HubUnrecognized[];
}

export interface TaskMetrics {
  duration_ms?: number | null;
  tokens?: number | null;
  lines_added?: number | null;
  lines_deleted?: number | null;
}

export interface TaskProject {
  id: number;
  slug: string;
  name: string;
  code?: string | null;
}

/**
 * Descriptive facts about the task's Instance (name, machine, branch). Never lifecycle evidence:
 * power, setup and Station come from `TaskSummary.hub`.
 */
export interface TaskWorkspace {
  instance_id: number;
  name: string;
  /** Legacy embedded workspaces only; the Instance inventory join leaves it empty. */
  status: string;
  /** Legacy embedded workspaces only; the Instance inventory join leaves it null. */
  power_state?: "running" | "stopped" | null;
  node?: { id: number; name: string } | null;
  branch?: string | null;
  conn_environment_id?: string | null;
}

export type PullRequestState = "open" | "merged" | "closed";

export interface TaskPullRequest {
  number: number;
  url: string;
  state?: PullRequestState | null;
  /** The reviewed commit Hub published on the pull request (`TaskPullRequest.commit`). */
  commit?: string | null;
}

export interface SubtaskCounts {
  total: number;
  todo: number;
  running: number;
  completed: number;
  failed: number;
  cancelled: number;
}

export interface TaskSummary {
  id: number;
  title: string;
  status: TaskStatus;
  /** The Gateway's status word when `status` is `unknown`. */
  raw_status?: string | null;
  /** Hub links the task's Instance by ID; its descriptive workspace is read from `GET /api/v1/instances`. */
  instance_id?: number | null;
  attention?: TaskAttention | null;
  /** Set on `backlog` tasks only. */
  todo_readiness?: TodoReadiness | null;
  /** Why the last start was refused, in Hub's words. */
  last_admission_refusal?: string | null;
  /** Hub's instance evidence; absent from older Gateways and callers without Gateway access. */
  hub?: HubTaskState | null;
  project: TaskProject;
  workspace?: TaskWorkspace | null;
  pull_request?: TaskPullRequest | null;
  start_waiting?: TaskStartWaiting | null;
  subtask_counts?: SubtaskCounts | null;
  created_at?: string;
  updated_at?: string;
  last_activity_at?: string | null;
}

export interface Deliverable {
  id: string;
  type: string;
  description: string;
}

export interface Subtask {
  id: number;
  position: number;
  title: string;
  brief: string;
  deliverables: Deliverable[];
  status: SubtaskStatus;
  attention?: TaskAttention | null;
  current_implementer_agent_id?: number | null;
  metrics?: TaskMetrics | null;
}

/** An agent's observed state (`task-agent-list` `state`). */
export type TaskAgentState =
  | "idle"
  | "working"
  | "asking_for_input"
  | "awaiting_approval"
  | "done"
  | "failed"
  | "stopped";

/** Where Hub starts and stops an agent (`AgentScope`); `shared` and `task` are legacy words. */
export type TaskAgentScope = "per_subtask" | "per_task_group" | "shared" | "task";

export interface TaskAgent {
  id: number;
  role: "implementer" | "reviewer" | string;
  scope?: TaskAgentScope | string | null;
  subtask_id?: number | null;
  subtask_ids?: number[];
  current?: boolean;
  attempt?: number;
  provider?: string | null;
  model?: string | null;
  effort?: string | null;
  /** A state this version does not name stays as Hub's word and reads as unknown. */
  state?: TaskAgentState | string | null;
  needs_input?: boolean;
  /**
   * Why this agent needs attention or failed, while it does (`GET /tasks/{id}/agents`); null when
   * it needs none. A reason this version does not name is null here, its word in
   * `raw_attention_reason`.
   */
  attention_reason?: HubAttentionReason | null;
  /** Hub's word when it sent an attention reason this version does not name. */
  raw_attention_reason?: string | null;
  /**
   * Hub's plain-language text for the attention, the same safe text the task's attention shows:
   * never a raw provider error. Null when the agent needs no attention.
   */
  attention_message?: string | null;
  created_at?: string;
  observed_at?: string | null;
  conn?: { environment_id: string; thread_id: string; link?: string } | null;
}

export interface TaskDetail extends TaskSummary {
  /** The task group a subtask belongs to; `null` for a top-level task, absent when Hub sent none. */
  parent_id?: number | null;
  brief: string;
  execution?: { implementer_mode?: "per_subtask" | "shared" | "task" | string } | null;
  metrics?: TaskMetrics | null;
  subtasks: Subtask[];
  agents: TaskAgent[];
  /** The commit GitHub merged the pull request as (`merge_commit_sha`). */
  merge_commit_sha?: string | null;
  /** The commit the last recorded release deployed or rolled back to (`deploy_commit`). */
  deploy_commit?: string | null;
  deploy_release_id?: string | null;
  /** Hub's word for the last release: `verified`, `failed` or `rolled_back`. */
  deploy_outcome?: string | null;
  deployed_at?: string | null;
  /** When `task:archive` deleted the task's conversation history (RFC 3339), or null. */
  archived_at?: string | null;
  /** Hub's retained records of the task (`evidence`); null when the Gateway sent none. */
  evidence?: TaskEvidence | null;
}

export type EvidenceCheckKind = "command" | "verification" | "unknown";
export type EvidenceCheckStatus = "passed" | "failed" | "refused" | "unverified" | "error" | "unknown";

/** One check the Gateway itself ran (`task_checks`), never an agent's report. */
export interface EvidenceCheck {
  id: number | null;
  subtask_id: number | null;
  handoff_id: number | null;
  kind: EvidenceCheckKind;
  status: EvidenceCheckStatus;
  /** Hub's word when `kind` or `status` is one this version does not name. */
  raw_kind?: string | null;
  raw_status?: string | null;
  commit: string | null;
  exit_code: number | null;
  summary: string;
  created_at: string | null;
}

/** A check an implementer reports it ran in its delivery receipt. */
export interface EvidenceReportedCheck {
  command: string;
  status: string;
}

export interface EvidenceDelivery {
  handoff_id: number | null;
  subtask_id: number | null;
  agent_id: number | null;
  commit: string | null;
  reported_checks: EvidenceReportedCheck[];
  verification_summary: string | null;
  created_at: string | null;
}

export type EvidenceVerdict = "approved" | "changes_requested" | "blocked" | "unknown";

export interface EvidenceReview {
  handoff_id: number | null;
  subtask_id: number | null;
  agent_id: number | null;
  commit: string | null;
  verdict: EvidenceVerdict;
  raw_verdict?: string | null;
  /** `approved` only. */
  title: string | null;
  /** `blocked` only: the missing capability and why the commit could not be verified. */
  capability: string | null;
  reason: string | null;
  created_at: string | null;
}

/** A blocking finding a reviewer raised in a `changes_requested` review. */
export interface EvidenceFinding {
  handoff_id: number | null;
  subtask_id: number | null;
  commit: string | null;
  category: string;
  description: string;
  created_at: string | null;
}

/** Token counts as Conn reports them (`conversations::Tokens`, camelCase). */
export interface UsageTokens {
  inputTokens: number;
  cachedInputTokens: number;
  cacheCreationTokens: number;
  outputTokens: number;
  reasoningTokens: number;
  otherInputTokens: number;
  otherOutputTokens: number;
  turns: number;
}

export type CostSource = "provider_reported" | "estimated" | "unreported" | "unknown";

/** One conversation's latest cumulative usage snapshot. */
export interface ConversationUsage {
  totals: UsageTokens;
  turnsWithoutUsage: number;
  /** Null when no cost is known; never read as zero. */
  costUsd: number | null;
  costSource: CostSource;
}

/** One kept conversation of an agent, with its usage: never its messages. */
export interface EvidenceConversation {
  agent_id: number;
  role: string | null;
  subtask_id: number | null;
  conn: { environment_id: string; thread_id: string } | null;
  provider: string | null;
  model: string | null;
  accepted_at: string | null;
  usage: ConversationUsage | null;
}

/** Hub's sum of the task's conversations (`UsageTotal`), each counted once. */
export interface EvidenceUsageTotal {
  conversations: number;
  conversationsWithoutUsage: number;
  totals: UsageTokens;
  turnsWithoutUsage: number;
  costUsd: number | null;
  costSource: CostSource;
}

/** Hub's retained records of a task (`ext-tasks` `evidence::of`), readable after it ends. */
export interface TaskEvidence {
  checks: EvidenceCheck[];
  deliveries: EvidenceDelivery[];
  reviews: EvidenceReview[];
  findings: EvidenceFinding[];
  conversations: EvidenceConversation[];
  usage: EvidenceUsageTotal | null;
}

export type HistoryStatus = "complete" | "incomplete" | "unavailable" | "archived" | "unknown";

/** Whether an attempt's conversation history can be read: availability only, never content. */
export interface HistoryAvailability {
  status: HistoryStatus;
  raw_status?: string | null;
  reason: string | null;
  /** Hub's description of what the capture left out, as text. */
  omitted: string | null;
}

/** One attempt of `GET /api/v1/tasks/{task}/history`, without its messages or tool activity. */
export interface HistoryAttempt {
  /** The attempt's (conversation row's) ID: not an agent ID and not an attempt ordinal. */
  id: number;
  agent_id: number | null;
  role: string | null;
  subtask_id: number | null;
  conn: { environment_id: string; thread_id: string } | null;
  history: HistoryAvailability;
  children: HistoryAvailability[];
}

export interface TaskHistory {
  task_id: number;
  archived_at: string | null;
  attempts: HistoryAttempt[];
  /** More attempts exist than the panel read. */
  truncated: boolean;
}

/** Why the history could not be read. */
export type HistoryFailure = "access" | "unavailable" | "not_found" | "unexpected" | "other";

/** The history availability the detail view shows, read independently of the task. */
export type TaskHistoryState =
  | { taskId: number; status: "loading" }
  | { taskId: number; status: "loaded"; history: TaskHistory }
  | { taskId: number; status: "archived"; archived_at: string }
  | { taskId: number; status: "failed"; failure: HistoryFailure; message: string };

export type InsightsPeriod = "24h" | "7d" | "30d";

export type InsightId =
  | "completed"
  | "spent"
  | "tokens"
  | "wasted"
  | "delivery"
  | "firstPass"
  | "mergeWait"
  | "reviewRounds";

export interface InsightsSummary {
  tasks?: number | null;
  /** Omega: tasks that completed in the period. */
  completed?: number | null;
  merged?: number | null;
  tokens?: number | null;
  tokens_per_merged_pr?: number | null;
  lead_time_ms?: number | null;
  delivery_time_ms?: number | null;
  deploy_wait_ms?: number | null;
  pr_merge_wait_ms?: number | null;
  pr_first_pass?: number | null;
  wasted_share?: number | null;
  review_rounds?: number | null;
}

export interface InsightsBucket {
  /** `YYYY-MM-DD` for a day, the ISO start of the hour for an hour. */
  date: string;
  merged: number;
  values: InsightsSummary;
}

export interface InsightsWeek {
  week_start: string;
  tokens_per_merged_pr?: number | null;
}

export interface InsightsBreakdownRow {
  key: string;
  label: string;
  tasks?: number | null;
  merged?: number | null;
  /** Orbit Omega: completed tasks, merged or not. Absent on older Orbits. */
  completed?: number | null;
  tokens_per_merged_pr?: number | null;
  lead_time_ms?: number | null;
}

export interface TaskInsights {
  period: InsightsPeriod;
  current: InsightsSummary;
  previous: InsightsSummary;
  /** The last 12 weeks, oldest first, whatever the period. */
  weekly: InsightsWeek[];
  daily: InsightsBucket[];
  hourly: InsightsBucket[];
  by_model: InsightsBreakdownRow[];
  /** Omega's per-Project factory insights, when the answer came from Omega. */
  projects?: ProjectTaskInsights[];
}

/** Factory insights Omega returns for one Project. */
export interface ProjectTaskInsights {
  project_id: number;
  throughput: { completed: number; failed: number; merged: number };
  cycle_time_seconds: { samples: number; p50?: number | null; p90?: number | null; p95?: number | null };
  review_rounds: number;
  failure_causes: Record<string, number>;
}

export interface BoardSettings {
  hiddenLanes: TaskLane[];
  hiddenInsights: InsightId[];
  insightPeriod: InsightsPeriod;
}

export type TasksLiveStatus = "connecting" | "live" | "polling";

export type TasksDetailTab = "brief" | "subtasks" | "agents" | "evidence";
