// Records as the Orbit Gateway's API answers them (docs/openapi.json; dev/hud-api.md).

export interface ConnPanelTheme {
  appearance: "light" | "dark";
  vars: Record<string, string>;
}

export interface ConnPanelContext {
  ownerKey: string;
  threadId: string | null;
  projectId: string | null;
  workspaceRoot: string | null;
}

export type HudTab =
  | "overview"
  | "nodes"
  | "instances"
  | "routes"
  | "processes"
  | "operations"
  | "activity";

export interface GatewayStatus {
  version: string;
  started_at: string;
  uptime_secs: number;
  nats_connected: boolean;
  database_ok: boolean;
  nodes: { total: number; online: number } | null;
}

export interface NodeRole {
  role: string;
  status: "pending" | "active" | "removing" | "failed" | string;
  created_at: string;
}

export interface NodeDriftItem {
  family: string;
  resource: string;
  expected: string;
  observed: string | null;
  matches: boolean;
  unverifiable: boolean;
  drift?: string[];
}

export interface OrbitNode {
  name: string;
  host: string;
  roles: NodeRole[];
  online: boolean;
  last_seen: string | null;
  version: string | null;
  created_at: string;
  health: "healthy" | "drifted" | "unverified" | "offline" | string;
  agent?: { state: "online" | "offline" | "not_seen" | "agentless" };
  drift?: { reported_at?: string | null; items?: NodeDriftItem[] };
  reboot_required?: boolean | null;
  platform: string;
}

export interface OrbitInstance {
  id: number;
  project: string;
  project_id: number;
  node: string;
  name: string;
  default?: boolean;
  status: "creating" | "active" | "failed" | "destroying" | string;
  branch: string | null;
  domain: string | null;
  url: string | null;
  container: string | null;
  kind?: "development" | "production" | string;
  starting_commit?: string | null;
  created_at?: string;
  updated_at: string;
}

export interface OrbitRoute {
  id: number;
  domain: string;
  publication: "private" | "public" | string;
  node: string;
  instance_id: number | null;
  upstream: string | null;
  web_root?: string | null;
  status: "pending" | "active" | "removing" | "failed" | string;
  targets: number[];
  updated_at?: string;
}

export interface OrbitProcess {
  id: number;
  node: string;
  instance_id: number | null;
  name: string;
  runtime: string;
  desired_state: "running" | "stopped" | string;
  status: "creating" | "active" | "removing" | "failed" | string;
  runtime_status: string | null;
  updated_at?: string;
}

export interface OperationPhase {
  phase: string;
  state: "running" | "done" | "skipped" | "failed" | string;
  seconds: number | null;
}

export interface OrbitOperation {
  id: string;
  node: string;
  kind: string;
  status: "running" | "succeeded" | "failed" | string;
  error: string | null;
  created_at: string;
  finished_at: string | null;
  poll_after_seconds?: number | null;
  progress?: OperationPhase[];
}

export interface OrbitActivity {
  id: number;
  request_id?: string;
  command: string;
  status: "running" | "succeeded" | "failed" | string;
  error_code: string | null;
  message: string | null;
  caller_node: string | null;
  target_node: string | null;
  target_type: string | null;
  target_id: string | null;
  operation_id: string | null;
  duration_ms: number | null;
  created_at: string;
}

export type InspectorTarget =
  | { kind: "node"; id: string }
  | { kind: "instance"; id: number }
  | { kind: "route"; id: number }
  | { kind: "process"; id: number }
  | { kind: "operation"; id: string };

export interface RealtimeConfig {
  url: string | null;
  subject: string;
  events: string[];
}

export interface RealtimeGrant {
  token: string;
  /** Unix expiry in seconds. */
  expires_at: number;
}

/** One record event, `{type, id, at, data}` on `<prefix>.events.<type>`. */
export interface HudRealtimeEvent {
  type: string;
  id: number | string | null;
  at: string;
  data: Record<string, unknown>;
}

export type RealtimeLiveness = "idle" | "connecting" | "live" | "reconnecting" | "polling" | "offline";

export type SwCacheState = "unsupported" | "dev" | "registering" | "cached" | "update-ready" | "error";

export interface ConnPanelHostApi {
  setContext(context: ConnPanelContext): void;
  setTheme(theme: ConnPanelTheme): void;
  handleToolCall(tool: string, args: unknown): Promise<unknown> | unknown;
}

export type ConnPanelPendingItem =
  | { type: "theme"; payload: ConnPanelTheme }
  | { type: "context"; payload: ConnPanelContext };

declare global {
  const __ORBIT_HUD_BUILD__: string;
  interface Window {
    __connPanel?: ConnPanelHostApi;
    __connPanelPending?: ConnPanelPendingItem[];
  }
}
