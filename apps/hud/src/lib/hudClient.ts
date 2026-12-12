import { nodeFromList } from "@/lib/nodeHealth";
import type {
  GatewayStatus,
  OrbitActivity,
  OrbitInstance,
  OrbitNode,
  OrbitOperation,
  OrbitProcess,
  OrbitRoute,
  RealtimeConfig,
  RealtimeGrant,
} from "@/types";

/**
 * The HUD's same-origin proxy forwards `/api/v1` to the Gateway over WireGuard.
 */
export type Fetcher = (input: string, init?: RequestInit) => Promise<Response>;

let fetcher: Fetcher = (input, init) => fetch(input, init);

export function setFetcherForTest(next: Fetcher | null): void {
  fetcher = next ?? ((input, init) => fetch(input, init));
}

interface Envelope<T> {
  data: T;
  meta?: { next_cursor?: string | null };
}

async function request<T>(path: string): Promise<Envelope<T>> {
  const res = await fetcher(`/api/v1${path}`, { headers: { Accept: "application/json" } });
  const text = await res.text();
  let parsed: unknown = null;
  try {
    parsed = text ? JSON.parse(text) : null;
  } catch {
    throw new Error(`Gateway HTTP ${res.status}: ${text.slice(0, 160)}`);
  }
  if (!res.ok) {
    const err = (parsed as { error?: { code?: string; message?: string } } | null)?.error;
    throw new Error(err?.message ? `${err.code ?? res.status}: ${err.message}` : `Gateway HTTP ${res.status}`);
  }
  return parsed as Envelope<T>;
}

export async function getOne<T>(path: string): Promise<T> {
  return (await request<T>(path)).data;
}

/** Every page of a list, following `meta.next_cursor`, up to `maxRows`. */
export async function listAll<T>(path: string, maxRows = 2000): Promise<T[]> {
  const rows: T[] = [];
  let cursor: string | null = null;
  do {
    const sep = path.includes("?") ? "&" : "?";
    const page: Envelope<T[]> = await request<T[]>(
      `${path}${sep}limit=200${cursor ? `&cursor=${encodeURIComponent(cursor)}` : ""}`,
    );
    rows.push(...page.data);
    cursor = page.meta?.next_cursor ?? null;
  } while (cursor && rows.length < maxRows);
  return rows;
}

export interface FleetSnapshot {
  status: GatewayStatus | null;
  nodes: OrbitNode[] | null;
  instances: OrbitInstance[] | null;
  routes: OrbitRoute[] | null;
  processes: OrbitProcess[] | null;
  operations: OrbitOperation[] | null;
  activities: OrbitActivity[] | null;
  errors: string[];
}

/** Loads every list the HUD shows. A list that fails is null and named in `errors`; the rest still load. */
export async function fetchFleetSnapshot(scope: "fleet" | "nodes" = "fleet"): Promise<FleetSnapshot> {
  const fleetOnly = <T,>(read: () => Promise<T>) => scope === "fleet" ? read() : null;
  const results = await Promise.allSettled([
    fleetOnly(() => getOne<GatewayStatus>("/gateway/status")),
    listAll<OrbitNode>("/nodes").then((nodes) => nodes.map(nodeFromList)),
    fleetOnly(() => listAll<OrbitInstance>("/instances")),
    fleetOnly(() => listAll<OrbitRoute>("/routes")),
    fleetOnly(() => listAll<OrbitProcess>("/processes")),
    fleetOnly(() => listAll<OrbitOperation>("/operations", 200)),
    fleetOnly(() => listAll<OrbitActivity>("/activities", 200)),
  ]);
  const errors: string[] = [];
  const labels = ["gateway", "nodes", "instances", "routes", "processes", "operations", "activity"];
  const pick = <T,>(i: number): T | null => {
    const r = results[i]!;
    if (r.status === "fulfilled") return r.value as T | null;
    errors.push(`${labels[i]}: ${r.reason instanceof Error ? r.reason.message : String(r.reason)}`);
    return null;
  };
  return {
    status: pick<GatewayStatus>(0),
    nodes: pick<OrbitNode[]>(1),
    instances: pick<OrbitInstance[]>(2),
    routes: pick<OrbitRoute[]>(3),
    processes: pick<OrbitProcess[]>(4),
    operations: pick<OrbitOperation[]>(5),
    activities: pick<OrbitActivity[]>(6),
    errors,
  };
}

export function fetchRealtimeConfig(): Promise<RealtimeConfig> {
  return getOne<RealtimeConfig>("/realtime");
}

export async function fetchRealtimeGrant(): Promise<RealtimeGrant> {
  const res = await fetcher("/api/v1/realtime/auth", {
    method: "POST",
    cache: "no-store",
    headers: { Accept: "application/json" },
  });
  if (!res.ok) throw new Error(`Realtime grant request failed (HTTP ${res.status})`);
  try {
    const body = await res.json() as Partial<Envelope<Partial<RealtimeGrant>>>;
    const grant = body.data;
    if (typeof grant?.token === "string" && grant.token && typeof grant.expires_at === "number" &&
        Number.isSafeInteger(grant.expires_at)) {
      return { token: grant.token, expires_at: grant.expires_at };
    }
  } catch {
    // Keep the response body out of errors, including errors from JSON parsing.
  }
  throw new Error("Invalid realtime grant response");
}

export function fetchOperation(id: string): Promise<OrbitOperation> {
  return getOne<OrbitOperation>(`/operations/${encodeURIComponent(id)}`);
}

export async function fetchProcessLogs(id: number, lines = 140): Promise<string> {
  const data = await getOne<{ logs: string }>(`/processes/${id}/logs?lines=${lines}`);
  return data.logs;
}
