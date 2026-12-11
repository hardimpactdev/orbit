import { describe, expect, test } from "bun:test";
import { mkdir, mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { allowApiRead, allowHost, allowRealtimeAuth, hudAccess, relayUpstream } from "./natsRelay";

describe("HUD realtime grant proxy", () => {
  const local = hudAccess(5207, "127.0.0.1");
  const proxied = hudAccess(5207, "127.0.0.1", "https://hud.test");
  const request = (origin?: string, site?: string, url = "http://127.0.0.1:5207/api/v1/realtime/auth") => {
    const headers = new Headers();
    if (origin) headers.set("origin", origin);
    if (site) headers.set("sec-fetch-site", site);
    return new Request(url, { method: "POST", headers });
  };

  test("accepts a loopback same-origin POST and the configured public origin behind a proxy", () => {
    for (const origin of ["http://127.0.0.1:5207", "http://localhost:5207", "http://[::1]:5207"]) {
      expect(allowRealtimeAuth(request(origin, "same-origin"), local)).toBe(true);
    }
    expect(allowRealtimeAuth(request("https://hud.test", "same-origin"), proxied)).toBe(true);
  });

  test("refuses a cross-site POST, a sibling origin and a missing Origin", () => {
    expect(allowRealtimeAuth(request("https://other.test", "cross-site"), local)).toBe(false);
    expect(allowRealtimeAuth(request("http://127.0.0.1:5208"), local)).toBe(false);
    expect(allowRealtimeAuth(request("http://127.0.0.1:5207", "cross-site"), local)).toBe(false);
    expect(allowRealtimeAuth(request(), local)).toBe(false);
    expect(allowRealtimeAuth(request("http://127.0.0.1:5207", "same-origin"), proxied)).toBe(false);
  });

  test("never trusts the origin the request URL claims (DNS rebinding)", () => {
    const rebound = request("http://rebind.evil.test:5207", "same-origin", "http://rebind.evil.test:5207/api/v1/realtime/auth");
    expect(allowRealtimeAuth(rebound, local)).toBe(false);
  });

  test("names only loopback hosts, a specific bind address and the public origin", () => {
    expect([...local.hosts].sort()).toEqual(["127.0.0.1:5207", "[::1]:5207", "localhost:5207"]);
    expect(hudAccess(5207, "0.0.0.0").hosts.has("0.0.0.0:5207")).toBe(false);
    expect(hudAccess(5207, "10.6.0.4").origins.has("http://10.6.0.4:5207")).toBe(true);
    expect(hudAccess(5207, "fd00::4").hosts.has("[fd00::4]:5207")).toBe(true);
    expect(proxied.hosts.has("hud.test")).toBe(true);
    expect([...proxied.origins]).toEqual(["https://hud.test"]);
  });

  test("refuses a foreign, missing or repeated Host", () => {
    const withHost = (host?: string) => {
      const headers = new Headers();
      if (host !== undefined) headers.set("host", host);
      return new Request("http://127.0.0.1:5207/api/v1/nodes", { headers });
    };
    expect(allowHost(withHost("127.0.0.1:5207"), local)).toBe(true);
    expect(allowHost(withHost("LOCALHOST:5207"), local)).toBe(true);
    expect(allowHost(withHost("rebind.evil.test:5207"), local)).toBe(false);
    expect(allowHost(withHost("127.0.0.1"), local)).toBe(false);
    expect(allowHost(withHost("127.0.0.1:5207, rebind.evil.test:5207"), local)).toBe(false);
    expect(allowHost(withHost(""), local)).toBe(false);
    expect(allowHost(withHost("hud.test"), proxied)).toBe(true);
  });

  test("refuses cross-site browser reads", () => {
    const read = (origin?: string, site?: string) => {
      const headers = new Headers();
      if (origin) headers.set("origin", origin);
      if (site) headers.set("sec-fetch-site", site);
      return new Request("http://127.0.0.1:5207/api/v1/processes/1/logs", { headers });
    };
    expect(allowApiRead(read(), local)).toBe(true);
    expect(allowApiRead(read(undefined, "same-origin"), local)).toBe(true);
    expect(allowApiRead(read(undefined, "none"), local)).toBe(true);
    expect(allowApiRead(read("http://127.0.0.1:5207", "same-origin"), local)).toBe(true);
    expect(allowApiRead(read(undefined, "cross-site"), local)).toBe(false);
    expect(allowApiRead(read(undefined, "same-site"), local)).toBe(false);
    expect(allowApiRead(read("https://evil.test"), local)).toBe(false);
  });

  test("only relays to a NATS WebSocket listener", () => {
    expect(relayUpstream("wss://gateway:4223")).toBe("wss://gateway:4223/");
    expect(relayUpstream("ws://gateway:4223")).toBe("ws://gateway:4223/");
    expect(() => relayUpstream("nats://gateway")).toThrow("WebSocket");
  });
});

async function withRelay(
  check: (url: URL, upstreamRequests: () => number) => Promise<void>,
) {
  const dir = await mkdtemp(join(tmpdir(), "orbit-hud-relay-"));
  let requests = 0;
  const upstream = Bun.serve({
    hostname: "127.0.0.1",
    port: 0,
    fetch(request, server) {
      requests++;
      const { pathname } = new URL(request.url);
      if (pathname.startsWith("/api/")) return Response.json({ data: pathname });
      if (server.upgrade(request)) return;
      return new Response("WebSocket upgrade expected", { status: 426 });
    },
    websocket: {
      open(ws) { ws.send("INFO {}\r\n"); },
      message(ws, frame) { ws.send(frame); },
    },
  });
  try {
    await mkdir(join(dir, "dist"));
    await Bun.write(join(dir, "dist", "index.html"), "Orbit HUD");
    for (const file of ["server.ts", "natsRelay.ts", "apiAllowlist.ts"]) {
      await Bun.write(join(dir, file), Bun.file(join(import.meta.dir, file)));
    }
    const hud = Bun.spawn([process.execPath, "run", "server.ts"], {
      cwd: dir,
      env: {
        ...process.env,
        HOST: "127.0.0.1",
        PORT: "0",
        ORBIT_GATEWAY_URL: upstream.url.origin,
        ORBIT_HUD_NATS_URL: `ws://127.0.0.1:${upstream.port}`,
        ORBIT_HUD_ORIGIN: "https://hud.test",
      },
      stdout: "pipe",
      stderr: "inherit",
    });
    try {
      const output = hud.stdout.getReader();
      const { value } = await output.read();
      const address = new TextDecoder().decode(value).match(/Orbit HUD at (\S+)/)?.[1];
      expect(address).toBeDefined();
      await check(new URL("/realtime", address), () => requests);
    } finally {
      hud.kill();
      await hud.exited;
    }
  } finally {
    await upstream.stop(true);
    await rm(dir, { recursive: true, force: true });
  }
}

test("the HUD refuses foreign WebSocket upgrades before reaching NATS", async () => {
  await withRelay(async (url, upstreamRequests) => {
    for (const [origin, site] of [
      ["https://other.test", "same-origin"],
      ["https://hud.test", "cross-site"],
    ]) {
      const res = await fetch(url, {
        headers: {
          origin,
          "sec-fetch-site": site,
          connection: "Upgrade",
          upgrade: "websocket",
          "sec-websocket-version": "13",
          "sec-websocket-key": "dGhlIHNhbXBsZSBub25jZQ==",
        },
      });
      expect(res.status).toBe(403);
      expect(await res.json()).toMatchObject({ error: { code: "hud.origin_forbidden" } });
      expect(upstreamRequests()).toBe(0);
    }
  });
});

test("the HUD relays a same-origin WebSocket upgrade to NATS", async () => {
  await withRelay(async (url, upstreamRequests) => {
    // The HUD's DOM types omit Bun's WebSocket constructor overload for request headers.
    const BunWebSocket = WebSocket as typeof WebSocket & {
      new (url: string, options: Bun.WebSocketOptions): WebSocket;
    };
    const ws = new BunWebSocket(url.href.replace(/^http:/, "ws:"), {
      headers: { origin: "https://hud.test", "sec-fetch-site": "same-origin" },
    });
    try {
      const info = await new Promise<string>((resolve, reject) => {
        ws.addEventListener("message", (event) => resolve(event.data), { once: true });
        ws.addEventListener("error", () => reject(new Error("HUD upgrade failed")), { once: true });
      });
      expect(info).toBe("INFO {}\r\n");
      expect(upstreamRequests()).toBe(1);
    } finally {
      ws.close();
    }
  });
});

test("the HUD proxies only its allowlisted Gateway reads", async () => {
  await withRelay(async (url, upstreamRequests) => {
    const allowed = await fetch(new URL("/api/v1/nodes?limit=200", url));
    expect(allowed.status).toBe(200);
    expect(await allowed.json()).toEqual({ data: "/api/v1/nodes" });
    expect(upstreamRequests()).toBe(1);

    for (const path of [
      "/api/v1/github/token",
      "/api/v1/metrics/credentials",
      "/api/v1/nodes/web/credentials",
      "/api/v1/nodes/../github/token",
      "/api/v1/realtime/auth",
    ]) {
      for (const method of ["GET", "HEAD"]) {
        const res = await fetch(new URL(path, url), { method });
        expect(res.status).toBe(403);
        if (method === "GET") {
          expect(await res.json()).toMatchObject({ error: { code: "hud.path_forbidden" } });
        }
      }
    }
    const write = await fetch(new URL("/api/v1/nodes", url), { method: "POST" });
    expect(write.status).toBe(405);
    expect(upstreamRequests()).toBe(1);
  });
});

test("the HUD refuses a rebound Host and cross-site reads before reaching the Gateway", async () => {
  await withRelay(async (url, upstreamRequests) => {
    const logs = new URL("/api/v1/processes/1/logs", url);
    for (const host of ["rebind.evil.test:5207", "hud.test.evil.test"]) {
      const res = await fetch(logs, { headers: { host } });
      expect(res.status).toBe(403);
      expect(await res.json()).toMatchObject({ error: { code: "hud.host_forbidden" } });
    }
    const realtime = await fetch(url, {
      headers: { host: "rebind.evil.test:5207", origin: "https://hud.test", "sec-fetch-site": "same-origin" },
    });
    expect(realtime.status).toBe(403);
    expect(await realtime.json()).toMatchObject({ error: { code: "hud.host_forbidden" } });
    for (const headers of [{ "sec-fetch-site": "cross-site" }, { origin: "https://evil.test" }] as Record<string, string>[]) {
      const res = await fetch(logs, { headers });
      expect(res.status).toBe(403);
      expect(await res.json()).toMatchObject({ error: { code: "hud.origin_forbidden" } });
    }
    expect(upstreamRequests()).toBe(0);

    const proxied = await fetch(logs, { headers: { host: "hud.test", "sec-fetch-site": "same-origin" } });
    expect(proxied.status).toBe(200);
    expect(upstreamRequests()).toBe(1);
  });
});
