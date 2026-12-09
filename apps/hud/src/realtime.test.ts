import { describe, expect, test } from "bun:test";
import {
  applyRealtimeEvent,
  createRealtimeClient,
  decodeEvent,
  MAX_ACTIVITIES,
  relayUrl,
  type FleetCollections,
} from "@/lib/realtime";
import { setFetcherForTest } from "@/lib/hudClient";
import { fakeConnection } from "./fakeNats";
import type { HudRealtimeEvent, OrbitNode, OrbitProcess, RealtimeLiveness } from "@/types";

const node = (name: string, online = true): OrbitNode => ({
  name,
  host: `${name}.lan`,
  roles: [{ role: "app-dev", status: "active", created_at: "2026-12-07T10:00:00Z" }],
  online,
  last_seen: "2026-12-07T10:00:00Z",
  version: "0.1.0",
  created_at: "2026-12-07T09:00:00Z",
  health: "healthy",
  platform: "linux",
});

const proc = (id: number, runtime_status: string): OrbitProcess => ({
  id,
  node: "app-dev",
  instance_id: null,
  name: `p${id}`,
  runtime: "systemd",
  desired_state: "running",
  status: "active",
  runtime_status,
});

const empty = (): FleetCollections => ({
  nodes: [],
  instances: [],
  routes: [],
  processes: [],
  operations: [],
  activities: [],
});

const ev = (type: string, id: number | string | null, data: Record<string, unknown>): HudRealtimeEvent => ({
  type,
  id,
  at: "2026-12-07T15:00:00.123Z",
  data,
});

describe("applyRealtimeEvent", () => {
  test("node events are keyed by name: create, replace, delete", () => {
    let s = empty();
    s = { ...s, ...applyRealtimeEvent(s, ev("node.created", "app-dev", { ...node("app-dev") })) };
    expect(s.nodes.map((n) => n.name)).toEqual(["app-dev"]);
    s = { ...s, ...applyRealtimeEvent(s, ev("node.updated", "app-dev", { ...node("app-dev", false) })) };
    expect(s.nodes).toHaveLength(1);
    expect(s.nodes[0]!.online).toBe(false);
    s = { ...s, ...applyRealtimeEvent(s, ev("node.updated", "app-dev", { ...node("app-dev"), reboot_required: true })) };
    expect(s.nodes[0]!.reboot_required).toBe(true);
    s = { ...s, ...applyRealtimeEvent(s, ev("node.updated", "app-dev", { ...node("app-dev"), reboot_required: false })) };
    expect(s.nodes[0]!.reboot_required).toBe(false);
    s = { ...s, ...applyRealtimeEvent(s, ev("node.deleted", "app-dev", { name: "app-dev" })) };
    expect(s.nodes).toEqual([]);
  });

  test("an update replaces the record instead of merging it", () => {
    const s = { ...empty(), processes: [{ ...proc(42, "running"), runtime_status: "running" }] };
    const patch = applyRealtimeEvent(s, ev("process.updated", 42, { id: 42, name: "p42", runtime_status: "failed" }));
    expect(patch.processes).toEqual([{ id: 42, name: "p42", runtime_status: "failed" } as never]);
  });

  test("the id falls back to data when the envelope has none", () => {
    const patch = applyRealtimeEvent(empty(), ev("instance.created", null, { id: 7, name: "feature" }));
    expect(patch.instances?.map((i) => i.id)).toEqual([7]);
  });

  test("operations keep their UUID and the newest comes first", () => {
    let s: FleetCollections = {
      ...empty(),
      operations: [{ id: "old", node: "n", kind: "k", status: "succeeded", error: null, created_at: "", finished_at: "" }],
    };
    s = { ...s, ...applyRealtimeEvent(s, ev("operation.created", "new-uuid", { id: "new-uuid", status: "running" })) };
    expect(s.operations.map((o) => o.id)).toEqual(["new-uuid", "old"]);
    const progress = [{ phase: "unit", state: "done", seconds: 0.4 }];
    s = { ...s, ...applyRealtimeEvent(s, ev("operation.updated", "new-uuid", { id: "new-uuid", status: "running", progress })) };
    expect(s.operations[0]!.progress).toEqual(progress);
  });

  test("activity is prepended and capped", () => {
    let s = empty();
    for (let i = 1; i <= MAX_ACTIVITIES + 5; i++) {
      s = { ...s, ...applyRealtimeEvent(s, ev("activity.created", i, { id: i, command: "process:restart" })) };
    }
    expect(s.activities).toHaveLength(MAX_ACTIVITIES);
    expect(s.activities[0]!.id).toBe(MAX_ACTIVITIES + 5);
  });

  test("deleting an unknown record and unknown families change nothing", () => {
    expect(applyRealtimeEvent(empty(), ev("route.deleted", 3, { id: 3 }))).toEqual({});
    expect(applyRealtimeEvent(empty(), ev("cluster.updated", 1, { id: 1 }))).toEqual({});
    expect(applyRealtimeEvent(empty(), ev("process.usage", 1, { id: 1 }))).toEqual({});
  });
});

describe("decodeEvent", () => {
  const enc = (v: unknown) => new TextEncoder().encode(typeof v === "string" ? v : JSON.stringify(v));
  test("reads the envelope", () => {
    expect(decodeEvent(enc({ type: "process.updated", id: 42, at: "t", data: { id: 42 } }))).toEqual({
      type: "process.updated",
      id: 42,
      at: "t",
      data: { id: 42 },
    });
  });
  test("refuses what is not an event", () => {
    expect(decodeEvent(enc("not json"))).toBeNull();
    expect(decodeEvent(enc({ type: "x" }))).toBeNull();
    expect(decodeEvent(enc({ data: {} }))).toBeNull();
  });
});

test("relayUrl follows the page's scheme and path", () => {
  expect(relayUrl("http://127.0.0.1:5207/#/nodes")).toBe("ws://127.0.0.1:5207/realtime");
  expect(relayUrl("https://hud.example/orbit/index.html?x=1")).toBe("wss://hud.example/orbit/realtime");
});

const tick = () => new Promise((r) => setTimeout(r, 0));

describe("createRealtimeClient", () => {
  const now = 1_000_000;
  const config = { url: "ws://gw:4223", subject: "orbit.events.>", events: [] };

  function timers() {
    const callbacks = new Map<number, () => void>();
    return {
      callbacks,
      setTimer(fn: () => void, ms: number) {
        callbacks.set(ms, fn);
        return ms;
      },
      clearTimer(handle: unknown) {
        callbacks.delete(handle as number);
      },
      fire(ms: number) {
        const callback = callbacks.get(ms);
        expect(callback).toBeDefined();
        callbacks.delete(ms);
        callback!();
      },
    };
  }

  test("mints on connect, subscribes, and renews one minute before expiry", async () => {
    const first = fakeConnection();
    const next = fakeConnection();
    const sockets = [first.conn, next.conn];
    const requests: Array<[string, string | undefined, RequestCache | undefined]> = [];
    const connections: Array<[string, string]> = [];
    const subscribed: boolean[] = [];
    const events: HudRealtimeEvent[] = [];
    const clock = timers();
    let time = now;
    setFetcherForTest(async (path, init) => {
      requests.push([path, init?.method, init?.cache]);
      return Response.json({
        data: { token: `grant-${requests.length}`, expires_at: time / 1000 + 900 },
      });
    });
    const client = createRealtimeClient({
      ...clock,
      now: () => time,
      fetchConfig: async () => config,
      connect: async (server, token) => {
        connections.push([server, token]);
        return sockets.shift()!;
      },
      server: () => "ws://hud/realtime",
      onStatus: () => {},
      onSubscribed: (reconnected) => subscribed.push(reconnected),
      onEvent: (event) => events.push(event),
    });
    try {
      client.start();
      await tick();
      expect(requests).toEqual([["/api/v1/realtime/auth", "POST", "no-store"]]);
      expect(connections).toEqual([["ws://hud/realtime", "grant-1"]]);
      expect(first.subjects).toEqual(["orbit.events.>"]);
      first.message({ type: "process.updated", id: 42, at: "t", data: { id: 42 } });
      await tick();

      time += 840_000;
      clock.fire(840_000);
      await tick();
      expect(requests).toHaveLength(2);
      expect(connections.at(-1)).toEqual(["ws://hud/realtime", "grant-2"]);
      expect(next.subjects).toEqual(["orbit.events.>"]);
      expect(subscribed).toEqual([false, true]);
      next.message({ type: "process.updated", id: 43, at: "t", data: { id: 43 } });
      await tick();
      expect(events.map((event) => event.id)).toEqual([42, 43]);
      expect([...clock.callbacks.keys()]).toEqual([840_000]);
    } finally {
      client.stop();
      setFetcherForTest(null);
    }
    expect(clock.callbacks.size).toBe(0);
  });

  test("polls when the relay refuses, and retries every 30 s when the Gateway names no realtime URL", async () => {
    const clock = timers();
    const statuses: Array<[RealtimeLiveness, string | null | undefined]> = [];
    let connects = 0;
    const client = createRealtimeClient({
      ...clock,
      now: () => now,
      fetchConfig: async () => ({ ...config, url: null }),
      fetchGrant: async () => ({ token: "grant", expires_at: now / 1000 + 900 }),
      connect: async () => {
        connects++;
        throw new Error("CONNECTION_REFUSED");
      },
      server: () => "ws://hud/realtime",
      onStatus: (status, detail) => statuses.push([status, detail]),
      onSubscribed: () => {},
      onEvent: () => {},
    });
    client.start();
    await tick();
    expect(connects).toBe(1);
    expect(statuses.at(-1)).toEqual(["polling", "Realtime is not set up"]);
    expect([...clock.callbacks.keys()]).toEqual([30_000]);
    client.stop();
  });

  test("a closed connection cancels its renewal and mints a fresh grant after backoff", async () => {
    const first = fakeConnection();
    const next = fakeConnection();
    const sockets = [first.conn, next.conn];
    const clock = timers();
    const subscribed: boolean[] = [];
    const tokens: string[] = [];
    let minted = 0;
    const client = createRealtimeClient({
      ...clock,
      now: () => now,
      fetchConfig: async () => config,
      fetchGrant: async () => ({ token: `grant-${++minted}`, expires_at: now / 1000 + 900 }),
      connect: async (_server, token) => {
        tokens.push(token);
        return sockets.shift()!;
      },
      server: () => "ws://hud/realtime",
      onStatus: () => {},
      onSubscribed: (reconnected) => subscribed.push(reconnected),
      onEvent: () => {},
      retryDelaysMs: [5],
    });
    client.start();
    await tick();
    first.drop(new Error("Authorization Violation"));
    await tick();
    expect([...clock.callbacks.keys()]).toEqual([5]);
    clock.fire(5);
    await tick();
    expect(tokens).toEqual(["grant-1", "grant-2"]);
    expect(subscribed).toEqual([false, true]);
    expect([...clock.callbacks.keys()]).toEqual([840_000]);
    client.stop();
  });
});
