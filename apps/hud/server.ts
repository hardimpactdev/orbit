/**
 * Serves the HUD, proxies the Gateway reads of `apiAllowlist.ts` and same-origin realtime grant requests, and relays
 * NATS WebSocket frames.
 *
 * Environment:
 *   ORBIT_GATEWAY_URL   the Gateway, e.g. https://gateway.example:8080 (required)
 *   ORBIT_HUD_ORIGIN    the HUD's public origin when a reverse proxy changes the request scheme or host; without
 *                       it only loopback names (and HOST when bound to one address) may reach /api/* and /realtime
 *   ORBIT_HUD_NATS_URL  a ws(s):// NATS listener; defaults to the Gateway's realtime discovery URL
 *   HOST, PORT          where to listen; default 127.0.0.1:5207
 */
import { existsSync, readFileSync } from "node:fs";
import { extname, join, resolve } from "node:path";
import { REALTIME_AUTH_PATH, isHudReadPath } from "./apiAllowlist";
import { type HudAccess, allowApiRead, allowHost, allowRealtimeAuth, hudAccess, relayUpstream } from "./natsRelay";

const PORT = Number(process.env.PORT ?? "5207");
const HOST = process.env.HOST ?? "127.0.0.1";
const GATEWAY_URL = (process.env.ORBIT_GATEWAY_URL ?? "").replace(/\/+$/, "");
const PUBLIC_ORIGIN = process.env.ORBIT_HUD_ORIGIN ? new URL(process.env.ORBIT_HUD_ORIGIN).origin : undefined;
const NATS_OVERRIDE = process.env.ORBIT_HUD_NATS_URL ?? "";
const DIST_DIR = resolve(import.meta.dir, "dist");

if (!GATEWAY_URL) {
  console.error("ORBIT_GATEWAY_URL must be set.");
  process.exit(1);
}
if (!existsSync(join(DIST_DIR, "index.html"))) {
  console.error(`Missing ${join(DIST_DIR, "index.html")}: run \`bun run build\` first.`);
  process.exit(1);
}

const MIME: Record<string, string> = {
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".json": "application/json; charset=utf-8",
  ".svg": "image/svg+xml",
  ".png": "image/png",
  ".ico": "image/x-icon",
  ".woff2": "font/woff2",
};

function forbiddenOrigin(): Response {
  return Response.json({ error: { code: "hud.origin_forbidden", message: "Same-origin request required" } }, { status: 403 });
}

function forbiddenHost(): Response {
  return Response.json({ error: { code: "hud.host_forbidden", message: "Host does not name this HUD" } }, { status: 403 });
}

let hudNames: HudAccess | undefined;

async function proxyApi(req: Request, url: URL, access: HudAccess): Promise<Response> {
  const mint = req.method === "POST" && url.pathname === REALTIME_AUTH_PATH;
  if (mint) {
    if (!allowRealtimeAuth(req, access)) return forbiddenOrigin();
  } else if (!allowApiRead(req, access)) {
    return forbiddenOrigin();
  } else if (!isHudReadPath(url.pathname)) {
    return Response.json(
      { error: { code: "hud.path_forbidden", message: "Orbit HUD does not proxy this path" } },
      { status: 403 },
    );
  } else if (req.method !== "GET" && req.method !== "HEAD") {
    return Response.json({ error: { code: "hud.read_only", message: "Orbit HUD only reads" } }, { status: 405 });
  }
  const upstream = await fetch(`${GATEWAY_URL}${url.pathname}${url.search}`, {
    method: req.method,
    headers: { accept: "application/json" },
  });
  const headers = new Headers({ "cache-control": "no-store" });
  const type = upstream.headers.get("content-type");
  if (type) headers.set("content-type", type);
  return new Response(upstream.body, { status: upstream.status, headers });
}

async function relayTarget(): Promise<string> {
  if (NATS_OVERRIDE) return relayUpstream(NATS_OVERRIDE);
  const res = await fetch(`${GATEWAY_URL}/api/v1/realtime`, {
    headers: { accept: "application/json" },
  });
  const body = (await res.json()) as { data?: { url?: string | null } };
  if (!body.data?.url) throw new Error("the Gateway has no ORBIT_REALTIME_URL");
  return relayUpstream(body.data.url);
}

interface RelayData {
  upstream: WebSocket | null;
}

function resolveStatic(pathname: string): string | null {
  const clean = pathname === "/" ? "/index.html" : pathname;
  const candidate = resolve(DIST_DIR, `.${clean}`);
  if (!candidate.startsWith(DIST_DIR) || !existsSync(candidate)) return null;
  return candidate;
}

const server = Bun.serve<RelayData>({
  hostname: HOST,
  port: PORT,
  async fetch(req, srv) {
    const url = new URL(req.url);
    // The port is known only once the server listens (PORT=0 picks one).
    hudNames ??= hudAccess(srv.port ?? PORT, HOST, PUBLIC_ORIGIN);
    const access = hudNames;
    if ((url.pathname === "/realtime" || url.pathname.startsWith("/api/")) && !allowHost(req, access)) {
      return forbiddenHost();
    }
    if (url.pathname === "/realtime") {
      if (!allowRealtimeAuth(req, access)) return forbiddenOrigin();
      const data: RelayData = { upstream: null };
      if (srv.upgrade(req, { data })) return undefined;
      return new Response("WebSocket upgrade expected", { status: 426 });
    }
    if (url.pathname === "/health") {
      return Response.json({ ok: true, gateway: GATEWAY_URL, build: readBuildMeta() });
    }
    if (url.pathname.startsWith("/api/")) {
      try {
        return await proxyApi(req, url, access);
      } catch (err) {
        return Response.json(
          { error: { code: "hud.gateway_unreachable", message: err instanceof Error ? err.message : String(err) } },
          { status: 502 },
        );
      }
    }
    const file = resolveStatic(url.pathname) ?? join(DIST_DIR, "index.html");
    const headers: Record<string, string> = {
      "content-type": MIME[extname(file)] ?? "application/octet-stream",
      "cache-control": url.pathname.startsWith("/assets/") ? "public, max-age=31536000, immutable" : "no-cache",
    };
    return new Response(Bun.file(file), { headers });
  },
  websocket: {
    async open(ws) {
      try {
        const target = await relayTarget();
        if (ws.readyState !== WebSocket.OPEN) return;
        const up = new WebSocket(target);
        ws.data.upstream = up;
        up.binaryType = "arraybuffer";
        up.onmessage = (ev) => {
          ws.send(typeof ev.data === "string" ? ev.data : new Uint8Array(ev.data as ArrayBuffer));
        };
        up.onclose = () => ws.close(1000, "upstream closed");
        up.onerror = () => ws.close(1011, "upstream error");
      } catch {
        ws.close(1011, "upstream unavailable");
      }
    },
    message(ws, message) {
      // NATS sends INFO before the browser sends CONNECT.
      const up = ws.data.upstream;
      if (up?.readyState !== WebSocket.OPEN) {
        ws.close(1008, "upstream is not open");
        return;
      }
      up.send(message);
    },
    close(ws) {
      ws.data.upstream?.close();
    },
  },
});

function readBuildMeta(): unknown {
  try {
    return JSON.parse(readFileSync(join(DIST_DIR, "build-meta.json"), "utf8"));
  } catch {
    return null;
  }
}

console.log(`Orbit HUD at http://${server.hostname}:${server.port} (Gateway ${GATEWAY_URL})`);
