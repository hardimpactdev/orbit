import { wsconnect, type NatsConnection } from "@nats-io/nats-core";
import { fetchRealtimeConfig } from "@/lib/hudClient";
import type {
  HudRealtimeEvent,
  OrbitActivity,
  OrbitInstance,
  OrbitNode,
  OrbitOperation,
  OrbitProcess,
  OrbitRoute,
  RealtimeConfig,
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
      const next = applyTo({ rows: state.nodes, key: (n) => n.name }, verb, id, event.data, false);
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
  status(): AsyncIterable<{ type: string }>;
  closed(): Promise<void | Error>;
  close(): Promise<void>;
}

export interface RealtimeOptions {
  onStatus: (status: RealtimeLiveness, detail?: string | null) => void;
  /** The subscription is live. `reconnected` is true after a gap: the lists must load again. */
  onSubscribed: (reconnected: boolean) => void;
  onEvent: (event: HudRealtimeEvent) => void;
  fetchConfig?: () => Promise<RealtimeConfig>;
  connect?: (server: string) => Promise<HudNatsConnection>;
  server?: () => string;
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

function defaultConnect(server: string): Promise<HudNatsConnection> {
  // No token here: the HUD server's relay adds the Gateway's bearer token to the NATS CONNECT.
  return wsconnect({
    servers: server,
    name: "orbit-hud",
    maxReconnectAttempts: -1,
    reconnectTimeWait: 2_000,
  }) as Promise<NatsConnection> as Promise<HudNatsConnection>;
}

/**
 * Subscribes to the Gateway's record events over NATS (dev/hud-api.md). Reconnects on its own; every time the
 * subscription comes back after a gap it calls `onSubscribed(true)` so the store loads the lists again.
 */
export function createRealtimeClient(options: RealtimeOptions): RealtimeController {
  const loadConfig = options.fetchConfig ?? fetchRealtimeConfig;
  const connect = options.connect ?? defaultConnect;
  const server = options.server ?? (() => relayUrl(window.location.href));
  const delays = options.retryDelaysMs ?? RETRY_DELAYS_MS;
  const setTimer = options.setTimer ?? ((fn, ms) => setTimeout(fn, ms));
  const clearTimer = options.clearTimer ?? ((h) => clearTimeout(h as ReturnType<typeof setTimeout>));

  let stopped = true;
  let generation = 0;
  let attempts = 0;
  let everLive = false;
  let retry: unknown = null;
  let conn: HudNatsConnection | null = null;

  const closeConn = () => {
    const c = conn;
    conn = null;
    if (c) void c.close().catch(() => {});
  };

  const schedule = (status: RealtimeLiveness, detail: string | null, ms?: number) => {
    if (stopped) return;
    options.onStatus(status, detail);
    if (retry !== null) clearTimer(retry);
    const wait = ms ?? delays[Math.min(attempts, delays.length - 1)]!;
    attempts++;
    retry = setTimer(() => {
      retry = null;
      void run();
    }, wait);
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
      schedule("polling", err instanceof Error ? err.message : String(err));
      return;
    }
    if (gen !== generation || stopped) return;

    let c: HudNatsConnection;
    try {
      c = await connect(server());
    } catch (err) {
      if (gen !== generation) return;
      // The HUD server's relay refuses when it has no NATS to reach (no ORBIT_REALTIME_URL, no ORBIT_HUD_NATS_URL).
      const detail = config.url ? (err instanceof Error ? err.message : String(err)) : "Realtime is not set up";
      schedule("polling", detail, config.url ? undefined : NOT_CONFIGURED_RETRY_MS);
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
    options.onStatus("live", config.subject);
    options.onSubscribed(wasLive);

    void (async () => {
      for await (const s of c.status()) {
        if (gen !== generation) return;
        if (s.type === "disconnect" || s.type === "reconnecting" || s.type === "staleConnection") {
          options.onStatus("reconnecting", s.type);
        } else if (s.type === "reconnect") {
          options.onStatus("live", config.subject);
          options.onSubscribed(true);
        }
      }
    })().catch(() => {});

    void (async () => {
      for await (const m of sub) {
        if (gen !== generation) return;
        const event = decodeEvent(m.data);
        if (event) options.onEvent(event);
      }
    })().catch(() => {});

    void c.closed().then((err) => {
      if (gen !== generation || stopped) return;
      conn = null;
      schedule("polling", err instanceof Error ? err.message : "Connection closed");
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
      if (retry !== null) clearTimer(retry);
      retry = null;
      void run();
    },
    stop() {
      if (stopped) return;
      stopped = true;
      generation++;
      if (retry !== null) clearTimer(retry);
      retry = null;
      closeConn();
    },
  };
}
