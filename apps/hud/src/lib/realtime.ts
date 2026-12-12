import { nodeSummary } from "@/lib/nodeHealth";
import { wsconnect } from "@nats-io/nats-core";
import { fetchRealtimeConfig, fetchRealtimeGrant } from "@/lib/hudClient";
import type {
  HudRealtimeEvent,
  OrbitActivity,
  OrbitInstance,
  OrbitNode,
  OrbitOperation,
  OrbitProcess,
  OrbitRoute,
  RealtimeConfig,
  RealtimeGrant,
  RealtimeLiveness,
} from "@/types";

export interface FleetCollections {
  nodes: OrbitNode[];
  instances: OrbitInstance[];
  routes: OrbitRoute[];
  processes: OrbitProcess[];
  operations: OrbitOperation[];
  activities: OrbitActivity[];
}

export const MAX_ACTIVITIES = 200;
export const MAX_OPERATIONS = 200;

type Keyed<T> = { rows: T[]; key: (row: T) => string | number };

/**
 * Replaces the record with the event's id by `data` (`*.created`, `*.updated`), or removes it (`*.deleted`).
 * Returns null when nothing changed.
 */
function applyTo<T>(
  { rows, key }: Keyed<T>,
  verb: string,
  id: string | number,
  data: Record<string, unknown>,
  newestFirst: boolean,
): T[] | null {
  const idx = rows.findIndex((row) => key(row) === id);
  if (verb === "deleted") {
    if (idx < 0) return null;
    return rows.filter((_, i) => i !== idx);
  }
  if (verb !== "created" && verb !== "updated") return null;
  const record = data as unknown as T;
  if (idx >= 0) {
    const next = rows.slice();
    next[idx] = record;
    return next;
  }
  return newestFirst ? [record, ...rows] : [...rows, record];
}

/** The event's record id: the envelope's `id`, else the id (or a node's name) inside `data`. */
function eventId(event: HudRealtimeEvent, family: string): string | number | null {
  if (event.id !== null && event.id !== undefined) return event.id;
  const own = family === "node" ? event.data.name : event.data.id;
  return typeof own === "string" || typeof own === "number" ? own : null;
}

/** Pure reducer: the collections patch one record event makes. An empty patch means the event changed nothing. */
export function applyRealtimeEvent(
  state: FleetCollections,
  event: HudRealtimeEvent,
): Partial<FleetCollections> {
  if (!event.data || typeof event.data !== "object") return {};
  const [family = "", verb = ""] = event.type.split(".", 2);
  const id = eventId(event, family);
  if (id === null) return {};

  switch (family) {
    case "node": {
      const name = String(id);
      const summary = nodeSummary({ ...event.data, name } as unknown as OrbitNode);
      const next = applyTo({ rows: state.nodes, key: (n) => n.name }, verb, name, { ...summary }, false);
      return next ? { nodes: next } : {};
    }
    case "instance": {
      const next = applyTo({ rows: state.instances, key: (i) => i.id }, verb, id, event.data, false);
      return next ? { instances: next } : {};
    }
    case "route": {
      const next = applyTo({ rows: state.routes, key: (r) => r.id }, verb, id, event.data, true);
      return next ? { routes: next } : {};
    }
    case "process": {
      const next = applyTo({ rows: state.processes, key: (p) => p.id }, verb, id, event.data, false);
      return next ? { processes: next } : {};
    }
    case "operation": {
      const next = applyTo({ rows: state.operations, key: (o) => o.id }, verb, id, event.data, true);
      return next ? { operations: next.slice(0, MAX_OPERATIONS) } : {};
    }
    case "activity": {
      const next = applyTo({ rows: state.activities, key: (a) => a.id }, verb, id, event.data, true);
      return next ? { activities: next.slice(0, MAX_ACTIVITIES) } : {};
    }
    default:
      return {};
  }
}

/** Decodes one NATS message body into an event; null for anything that is not `{type, at, data}`. */
export function decodeEvent(body: Uint8Array): HudRealtimeEvent | null {
  let parsed: unknown;
  try {
    parsed = JSON.parse(new TextDecoder().decode(body));
  } catch {
    return null;
  }
  if (!parsed || typeof parsed !== "object") return null;
  const raw = parsed as Partial<HudRealtimeEvent>;
  if (typeof raw.type !== "string" || !raw.data || typeof raw.data !== "object") return null;
  return {
    type: raw.type,
    id: typeof raw.id === "number" || typeof raw.id === "string" ? raw.id : null,
    at: typeof raw.at === "string" ? raw.at : new Date().toISOString(),
    data: raw.data as Record<string, unknown>,
  };
}

/** The HUD server's NATS WebSocket relay, next to the page: `ws(s)://<host>/<base>/realtime`. */
export function relayUrl(href: string): string {
  const url = new URL("./realtime", href);
  url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
  url.hash = "";
  url.search = "";
  return url.toString();
}

/** The part of a NATS connection the controller uses; tests pass a fake. */
export interface HudNatsConnection {
  subscribe(subject: string): AsyncIterable<{ data: Uint8Array }>;
  closed(): Promise<void | Error>;
  close(): Promise<void>;
}

export interface RealtimeOptions {
  onStatus: (status: RealtimeLiveness, detail?: string | null) => void;
  /** The subscription is live. `reconnected` is true after a gap: the lists must load again. */
  onSubscribed: (reconnected: boolean) => void;
  onEvent: (event: HudRealtimeEvent) => void;
  fetchConfig?: () => Promise<RealtimeConfig>;
  fetchGrant?: () => Promise<RealtimeGrant>;
  connect?: (server: string, token: string) => Promise<HudNatsConnection>;
  server?: () => string;
  now?: () => number;
  retryDelaysMs?: number[];
  setTimer?: (fn: () => void, ms: number) => unknown;
  clearTimer?: (handle: unknown) => void;
}

export interface RealtimeController {
  start(): void;
  reconnectNow(): void;
  stop(): void;
}

const RETRY_DELAYS_MS = [1_000, 2_000, 4_000, 8_000, 15_000, 30_000];
const NOT_CONFIGURED_RETRY_MS = 30_000;
const REFRESH_LEAD_MS = 60_000;

function defaultConnect(server: string, token: string): Promise<HudNatsConnection> {
  return wsconnect({
    servers: server,
    name: "orbit-hud",
    token,
    reconnect: false, // Each new connection gets a fresh grant from the Gateway.
  });
}

/**
 * Subscribes to the Gateway's record events over NATS (dev/hud-api.md). Reconnects on its own; every time the
 * subscription comes back after a gap it calls `onSubscribed(true)` so the store loads the lists again.
 */
export function createRealtimeClient(options: RealtimeOptions): RealtimeController {
  const loadConfig = options.fetchConfig ?? fetchRealtimeConfig;
  const mint = options.fetchGrant ?? fetchRealtimeGrant;
  const connect = options.connect ?? defaultConnect;
  const server = options.server ?? (() => relayUrl(window.location.href));
  const delays = options.retryDelaysMs ?? RETRY_DELAYS_MS;
  const setTimer = options.setTimer ?? ((fn, ms) => setTimeout(fn, ms));
  const clearTimer = options.clearTimer ?? ((h) => clearTimeout(h as ReturnType<typeof setTimeout>));
  const now = options.now ?? Date.now;

  let stopped = true;
  let generation = 0;
  let attempts = 0;
  let everLive = false;
  let timer: unknown = null;
  let conn: HudNatsConnection | null = null;

  const closeConn = () => {
    const c = conn;
    conn = null;
    if (c) void c.close().catch(() => {});
  };

  const cancelTimer = () => {
    if (timer !== null) clearTimer(timer);
    timer = null;
  };

  const schedule = (wait: number) => {
    cancelTimer();
    timer = setTimer(() => {
      timer = null;
      void run();
    }, wait);
  };

  const retry = (detail: string, ms?: number) => {
    if (stopped) return;
    schedule(ms ?? delays[Math.min(attempts, delays.length - 1)]!);
    attempts++;
    options.onStatus("polling", detail);
  };

  const run = async (): Promise<void> => {
    if (stopped) return;
    const gen = ++generation;
    closeConn();
    options.onStatus(everLive ? "reconnecting" : "connecting", null);

    let config: RealtimeConfig;
    try {
      config = await loadConfig();
    } catch (err) {
      if (gen !== generation) return;
      retry(err instanceof Error ? err.message : String(err));
      return;
    }
    if (gen !== generation || stopped) return;

    let c: HudNatsConnection;
    let expiresAt: number;
    try {
      const grant = await mint();
      if (gen !== generation || stopped) return;
      expiresAt = grant.expires_at * 1000;
      if (expiresAt <= now()) throw new Error("Realtime grant already expired");
      c = await connect(server(), grant.token);
    } catch {
      if (gen !== generation) return;
      retry(config.url ? "Realtime connection failed" : "Realtime is not set up",
        config.url ? undefined : NOT_CONFIGURED_RETRY_MS);
      return;
    }
    if (gen !== generation || stopped) {
      void c.close().catch(() => {});
      return;
    }
    conn = c;
    attempts = 0;

    const sub = c.subscribe(config.subject);
    const wasLive = everLive;
    everLive = true;
    schedule(Math.max(0, expiresAt - now() - REFRESH_LEAD_MS));
    options.onStatus("live", config.subject);
    options.onSubscribed(wasLive);

    void (async () => {
      for await (const m of sub) {
        if (gen !== generation) return;
        const event = decodeEvent(m.data);
        if (event) options.onEvent(event);
      }
    })().catch(() => {});

    void c.closed().then(() => {
      if (gen !== generation || stopped) return;
      conn = null;
      retry("Connection closed");
    });
  };

  return {
    start() {
      if (!stopped) return;
      stopped = false;
      void run();
    },
    reconnectNow() {
      if (stopped) return;
      attempts = 0;
      cancelTimer();
      void run();
    },
    stop() {
      if (stopped) return;
      stopped = true;
      generation++;
      cancelTimer();
      closeConn();
    },
  };
}
