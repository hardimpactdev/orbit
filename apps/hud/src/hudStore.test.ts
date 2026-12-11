import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { createMemoryFleetStorage, normalizeCacheKey, saveCachedFleet, setFleetCacheStorageForTest } from "@/lib/fleetCache";
import { setFetcherForTest } from "@/lib/hudClient";
import { nodeHealth } from "@/lib/nodeHealth";
import { handleToolCall } from "@/bridge";
import { refreshLiveNodeInspector, resetHudStoreInternalsForTest, useHudStore } from "@/store/hudStore";
import type { HudRealtimeEvent } from "@/types";
import { fakeConnection } from "./fakeNats";

const tick = () => new Promise((r) => setTimeout(r, 0));

const initial = useHudStore.getState();

type Routes = Record<string, unknown[] | Record<string, unknown> | ((url: URL) => unknown)>;

/** A fake Gateway: answers `/api/v1/<path>` from `routes`, list pages through `next_cursor` when given pages. */
function gateway(routes: Routes) {
  const calls: string[] = [];
  setFetcherForTest(async (input) => {
    const url = new URL(input, "http://hud.test");
    calls.push(`${url.pathname}${url.search}`);
    const key = url.pathname.replace(/^\/api\/v1/, "");
    const entry = routes[key];
    if (entry === undefined) return new Response(JSON.stringify({ data: [], meta: { next_cursor: null } }));
    const body = typeof entry === "function" ? entry(url) : Array.isArray(entry) ? { data: entry, meta: { next_cursor: null } } : { data: entry };
    return new Response(JSON.stringify(body), { status: 200 });
  });
  return calls;
}

const status = { version: "0.1.0", started_at: "", uptime_secs: 60, nats_connected: true, database_ok: true, nodes: { total: 2, online: 1 } };
const node = (name: string, online: boolean) => ({ name, host: name, roles: [], online, last_seen: null, version: null, created_at: "", health: online ? "healthy" : "offline", platform: "linux" });
const proc = (id: number, runtime_status: string) => ({ id, node: "app-dev", instance_id: null, name: `p${id}`, runtime: "systemd", desired_state: "running", status: "active", runtime_status });
const event = (type: string, id: number | string, data: Record<string, unknown>): HudRealtimeEvent => ({ type, id, at: "t", data });

beforeEach(() => {
  resetHudStoreInternalsForTest();
  setFleetCacheStorageForTest(createMemoryFleetStorage());
  useHudStore.setState(initial, true);
});

afterEach(() => {
  resetHudStoreInternalsForTest();
  setFetcherForTest(null);
  setFleetCacheStorageForTest(null);
});

describe("refresh", () => {
  test("loads every list and follows list cursors", async () => {
    const calls = gateway({
      "/gateway/status": status,
      "/nodes": [node("gateway", true), node("app-prod", false)],
      "/processes": (url: URL) =>
        url.searchParams.get("cursor") === "p2"
          ? { data: [proc(2, "failed")], meta: { next_cursor: null } }
          : { data: [proc(1, "running")], meta: { next_cursor: "p2" } },
      "/operations": [{ id: "u1", node: "app-dev", kind: "process.restart", status: "running", error: null, created_at: "", finished_at: null }],
    });
    await useHudStore.getState().refresh();
    const s = useHudStore.getState();
    expect(s.loading).toBe(false);
    expect(s.errors).toEqual([]);
    expect(s.nodes.map((n) => n.name)).toEqual(["gateway", "app-prod"]);
    expect(s.processes.map((p) => p.id)).toEqual([1, 2]);
    expect(s.operations[0]!.id).toBe("u1");
    expect(calls).toContain("/api/v1/processes?limit=200&cursor=p2");
  });

  test("a failing list keeps its previous rows and names the error", async () => {
    useHudStore.setState({ instances: [{ id: 9 } as never] });
    gateway({ "/gateway/status": status });
    setFetcherForTest(async (input) => {
      if (String(input).startsWith("/api/v1/instances")) {
        return new Response(JSON.stringify({ error: { code: "db.locked", message: "busy" } }), { status: 503 });
      }
      return new Response(JSON.stringify({ data: [], meta: { next_cursor: null } }));
    });
    await useHudStore.getState().refresh(true);
    const s = useHudStore.getState();
    expect(s.instances.map((i) => i.id)).toEqual([9]);
    expect(s.errors).toEqual(["instances: db.locked: busy"]);
  });

  test("events that arrive while the lists load are applied on top of them", async () => {
    let release: () => void = () => {};
    const gate = new Promise<void>((r) => (release = r));
    setFetcherForTest(async (input) => {
      if (String(input).startsWith("/api/v1/processes")) {
        await gate;
        return new Response(JSON.stringify({ data: [proc(1, "running")], meta: { next_cursor: null } }));
      }
      return new Response(JSON.stringify({ data: [], meta: { next_cursor: null } }));
    });
    const loading = useHudStore.getState().refresh(true);
    useHudStore.getState().applyEvent(event("process.updated", 1, proc(1, "failed")));
    expect(useHudStore.getState().processes).toEqual([]);
    release();
    await loading;
    expect(useHudStore.getState().processes[0]!.runtime_status).toBe("failed");
    expect(useHudStore.getState().realtimeEventCount).toBe(1);
  });
});

test("the selected node uses the latest list through switching, read failure and recovery", async () => {
  const at = Date.now();
  const reportedAt = new Date(at).toISOString();
  const mac = {
    ...node("mac", true), health: "drifted", platform: "macos",
    settings: { unrelated: "private" },
    drift: { reported_at: reportedAt, items: [
      { family: "tool", resource: "brew/bun", expected: "1.4", observed: "absent", matches: false, unverifiable: false },
    ] },
  };
  const shark = node("shark", true);
  const storage = createMemoryFleetStorage();
  const cachedOnce = new Promise<void>((resolve) => {
    setFleetCacheStorageForTest({
      ...storage,
      async put(record) {
        await storage.put(record);
        resolve();
      },
    });
  });
  const calls = gateway({ "/nodes": [mac, shark] });
  await useHudStore.getState().refresh();
  await cachedOnce;

  const selected = () => {
    const { nodes, inspector, nodeReadFailed, nodeListReadAt } = useHudStore.getState();
    const row = nodes.find((n) => n.name === inspector?.id)!;
    return nodeHealth(row, at, { readFailed: nodeReadFailed, listReadAt: nodeListReadAt });
  };
  const { openInspector, refresh, applyEvent, cacheKey } = useHudStore.getState();
  const refreshFinished = () => new Promise<void>((resolve) => {
    const unsubscribe = useHudStore.subscribe((state) => {
      if (!state.refreshing) {
        unsubscribe();
        resolve();
      }
    });
  });

  calls.length = 0;
  openInspector({ kind: "node", id: "mac" });
  expect(selected().differences[0]?.label).toBe("Tool · brew/bun");
  openInspector({ kind: "node", id: "shark" });
  expect(selected().differences).toEqual([]);
  await refreshFinished();
  expect(selected().differences).toEqual([]);
  expect(calls).toEqual(["/api/v1/nodes?limit=200"]);

  const cached = await storage.get(normalizeCacheKey(cacheKey));
  expect(cached?.nodes[0]).toMatchObject({ name: "mac" });
  expect(cached?.nodes[0]).not.toHaveProperty("settings");
  expect(cached?.nodes[0]).not.toHaveProperty("drift");

  openInspector({ kind: "node", id: "mac" });
  applyEvent(event("node.updated", "mac", { online: true, health: "drifted" }));
  await refreshFinished();
  expect(selected().differences).toEqual([]);
  expect(selected().reason).toContain("Item details are unavailable");

  await refresh();
  expect(selected().differences).toHaveLength(1);
  setFetcherForTest(async (input) => input.startsWith("/api/v1/nodes")
    ? new Response("", { status: 503 })
    : Response.json({ data: [] }));
  await refresh();
  expect(selected().differences).toEqual([]);
  expect(selected().reason).toContain("Could not refresh node status");
  expect(useHudStore.getState().nodes[0]).not.toHaveProperty("drift");

  gateway({ "/nodes": [{ ...mac, health: "healthy", drift: { reported_at: reportedAt, items: [] } }, shark] });
  await refresh();
  expect(selected()).toMatchObject({ reason: null, differences: [], report: "0s ago" });
});

test("the live node drawer refreshes both timestamps without node events or overlapping reads", async () => {
  const openedAt = Date.now() - 82_000;
  const displayAt = openedAt + 82_000;
  const earlier = (at: number, seconds: number) => new Date(at - seconds * 1000).toISOString();
  const mini = (at: number, reportAge: number) => ({
    ...node("mini", true),
    last_seen: earlier(at, 2),
    drift: { reported_at: earlier(at, reportAge), items: [] },
  });
  const calls = gateway({ "/nodes": [mini(openedAt, 19)] });
  await useHudStore.getState().refresh();
  const display = (at: number) => {
    const { nodes, nodeListReadAt } = useHudStore.getState();
    return nodeHealth(nodes[0]!, at, { listReadAt: nodeListReadAt });
  };
  expect(display(openedAt)).toMatchObject({ heartbeat: "2s ago", report: "19s ago", reason: null });

  let release!: () => void;
  const gate = new Promise<void>((resolve) => { release = resolve; });
  calls.length = 0;
  setFetcherForTest(async (path) => {
    calls.push(path);
    await gate;
    return Response.json({ data: [mini(displayAt, 12)] });
  });
  useHudStore.setState({ realtimeStatus: "live", inspector: { kind: "node", id: "mini" } });
  const refresh = refreshLiveNodeInspector();
  await refreshLiveNodeInspector();
  expect(calls).toEqual(["/api/v1/nodes?limit=200"]);
  release();
  await refresh;

  expect(display(displayAt)).toMatchObject({ heartbeat: "2s ago", report: "12s ago", reason: null });
  expect(useHudStore.getState().realtimeEventCount).toBe(0);
  useHudStore.getState().openInspector(null);
  await refreshLiveNodeInspector();
  expect(calls).toHaveLength(1);
});

describe("live events", () => {
  test("apply to the store and record the last event", () => {
    useHudStore.setState({ processes: [proc(1, "running") as never] });
    useHudStore.getState().applyEvent(event("process.updated", 1, proc(1, "activating")));
    useHudStore.getState().applyEvent(event("instance.created", 5, { id: 5, project: "web", name: "feature", node: "app-dev", status: "creating" }));
    const s = useHudStore.getState();
    expect(s.processes[0]!.runtime_status).toBe("activating");
    expect(s.instances.map((i) => i.status)).toEqual(["creating"]);
    expect(s.lastRealtimeEvent).toEqual({ type: "instance.created", at: "t" });
    expect(s.realtimeEventCount).toBe(2);
  });

  test("a reconnect loads the lists again and polling stops while live", async () => {
    const first = fakeConnection();
    const fake = fakeConnection();
    const conns = [first.conn, fake.conn];
    const calls = gateway({ "/nodes": [node("gateway", true)] });
    useHudStore.getState().startRealtime({
      fetchConfig: async () => ({ url: "ws://gw:4223", subject: "orbit.events.>", events: [] }),
      fetchGrant: async () => ({ token: "grant", expires_at: Math.floor(Date.now() / 1000) + 900 }),
      connect: async () => conns.shift()!,
      retryDelaysMs: [0],
      server: () => "ws://hud/realtime",
    });
    await tick();
    expect(useHudStore.getState().realtimeStatus).toBe("live");
    expect(calls).toEqual([]);

    first.drop();
    await tick();
    await tick();
    expect(useHudStore.getState().realtimeStatus).toBe("live");
    expect(calls.some((c) => c.startsWith("/api/v1/nodes"))).toBe(true);
    expect(useHudStore.getState().nodes.map((n) => n.name)).toEqual(["gateway"]);

    fake.message({ type: "node.updated", id: "gateway", at: "t", data: node("gateway", false) });
    await tick();
    expect(useHudStore.getState().nodes[0]!.online).toBe(false);
  });
});

describe("cache", () => {
  test("hydrates from the cached lists before the network answers", async () => {
    await saveCachedFleet(useHudStore.getState().cacheKey, {
      status,
      nodes: [node("gateway", true) as never],
      instances: [],
      routes: [],
      processes: [],
      operations: [],
      activities: [],
    }, 1000);
    expect(await useHudStore.getState().hydrateFromCache()).toBe(true);
    const s = useHudStore.getState();
    expect(s.loading).toBe(false);
    expect(s.cacheHydrated).toBe(true);
    expect(s.nodes.map((n) => n.name)).toEqual(["gateway"]);
  });
});

describe("panel tools", () => {
  test("orbit_navigate switches section and filters", async () => {
    const out = (await handleToolCall("orbit_navigate", { tab: "processes", node: "app-dev", status: "failed" })) as Record<string, unknown>;
    expect(out).toMatchObject({ ok: true, tab: "processes", nodeFilter: "app-dev", statusFilter: "failed" });
  });

  test("orbit_inspect opens a node by name and an unknown one fails", async () => {
    gateway({ "/nodes": [node("app-dev", true)] });
  useHudStore.setState({ nodes: [node("app-dev", true)], lastUpdatedAt: 1 });
    expect(await handleToolCall("orbit_inspect", { kind: "node", name: "app-dev" })).toMatchObject({ ok: true, kind: "node", id: "app-dev" });
    expect(useHudStore.getState().tab).toBe("nodes");
    await expect(handleToolCall("orbit_inspect", { kind: "node", name: "nope" })).rejects.toThrow("not found");
  });
});
