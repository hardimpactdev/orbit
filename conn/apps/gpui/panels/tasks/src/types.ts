export interface ConnPanelTheme {
  appearance: "light" | "dark";
  vars: Record<string, string>;
}

export interface ConnPanelBridgeConfig {
  url: string;
  token: string;
}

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

export interface TaskAgent {
  id: number;
  role: "implementer" | "reviewer" | string;
  scope?: "per_subtask" | "shared" | "task" | string | null;
  subtask_id?: number | null;
  subtask_ids?: number[];
  current?: boolean;
  attempt?: number;
  provider?: string | null;
  model?: string | null;
  effort?: string | null;
  state?: "idle" | "working" | "asking_for_input" | "awaiting_approval" | "done" | "failed" | string | null;
  needs_input?: boolean;
  created_at?: string;
  observed_at?: string | null;
  conn?: { environment_id: string; thread_id: string; link?: string } | null;
}

export interface TaskDetail extends TaskSummary {
  brief: string;
  execution?: { implementer_mode?: "per_subtask" | "shared" | "task" | string } | null;
  metrics?: TaskMetrics | null;
  subtasks: Subtask[];
  agents: TaskAgent[];
}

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

export type TasksDetailTab = "brief" | "subtasks" | "agents";
