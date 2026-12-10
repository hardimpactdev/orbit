import { describe, expect, test } from "bun:test";
import { mkdir, mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { allowRealtimeAuth, relayUpstream } from "./natsRelay";

describe("HUD realtime grant proxy", () => {
  const request = (origin?: string, site?: string) => {
    const headers = new Headers();
    if (origin) headers.set("origin", origin);
    if (site) headers.set("sec-fetch-site", site);
    return new Request("http://hud.test/api/v1/realtime/auth", { method: "POST", headers });
  };

  test("accepts a same-origin POST and the configured public origin behind a proxy", () => {
    expect(allowRealtimeAuth(request("http://hud.test", "same-origin"))).toBe(true);
    expect(allowRealtimeAuth(request("https://hud.test", "same-origin"), "https://hud.test")).toBe(true);
  });

  test("refuses a cross-site POST, a sibling origin and a missing Origin", () => {
    expect(allowRealtimeAuth(request("https://other.test", "cross-site"))).toBe(false);
    expect(allowRealtimeAuth(request("http://hud.test:5208"))).toBe(false);
    expect(allowRealtimeAuth(request("http://hud.test", "cross-site"))).toBe(false);
    expect(allowRealtimeAuth(request())).toBe(false);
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
