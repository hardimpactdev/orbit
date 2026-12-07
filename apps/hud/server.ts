/**
 * Orbit HUD's server: serves `dist/`, forwards `GET /api/v1/*` to the Gateway with the bearer token, and relays the
 * page's NATS WebSocket at `/realtime` to the Gateway's NATS listener, adding the token to the CONNECT line. The
 * token stays in this process; the page holds none.
 *
 * Environment:
 *   ORBIT_GATEWAY_URL   the Gateway, e.g. https://gateway.example:8080 (required)
 *   ORBIT_TOKEN         the Gateway's API bearer token (required; never logged)
 *   ORBIT_HUD_NATS_URL  the NATS WebSocket the relay connects to; default the Gateway's `realtime:show` url
 *   HOST, PORT          where to listen; default 127.0.0.1:5207
 */
import { existsSync, readFileSync } from "node:fs";
import { extname, join, resolve } from "node:path";
import type { ServerWebSocket } from "bun";
import { ConnectInjector, natsWebSocketUrl } from "./natsRelay";

const PORT = Number(process.env.PORT ?? "5207");
const HOST = process.env.HOST ?? "127.0.0.1";
const GATEWAY_URL = (process.env.ORBIT_GATEWAY_URL ?? "").replace(/\/+$/, "");
const TOKEN = process.env.ORBIT_TOKEN ?? "";
const NATS_OVERRIDE = process.env.ORBIT_HUD_NATS_URL ?? "";
const DIST_DIR = resolve(import.meta.dir, "dist");

if (!GATEWAY_URL || !TOKEN) {
  console.error("ORBIT_GATEWAY_URL and ORBIT_TOKEN must be set.");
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

async function proxyApi(req: Request, url: URL): Promise<Response> {
  if (req.method !== "GET" && req.method !== "HEAD") {
    return Response.json({ error: { code: "hud.read_only", message: "Orbit HUD only reads" } }, { status: 405 });
  }
  const upstream = await fetch(`${GATEWAY_URL}${url.pathname}${url.search}`, {
    method: req.method,
    headers: { accept: "application/json", authorization: `Bearer ${TOKEN}` },
  });
  const headers = new Headers({ "cache-control": "no-store" });
  const type = upstream.headers.get("content-type");
  if (type) headers.set("content-type", type);
  return new Response(upstream.body, { status: upstream.status, headers });
}

async function relayTarget(): Promise<string> {
  if (NATS_OVERRIDE) return natsWebSocketUrl(NATS_OVERRIDE);
  const res = await fetch(`${GATEWAY_URL}/api/v1/realtime`, {
    headers: { accept: "application/json", authorization: `Bearer ${TOKEN}` },
  });
  const body = (await res.json()) as { data?: { url?: string | null } };
  if (!body.data?.url) throw new Error("the Gateway has no ORBIT_REALTIME_URL");
  return natsWebSocketUrl(body.data.url);
}

interface RelayData {
  upstream: WebSocket | null;
  backlog: Uint8Array[];
  injector: ConnectInjector;
}

const decoder = new TextDecoder();
const encoder = new TextEncoder();

function forward(ws: ServerWebSocket<RelayData>, message: string | Uint8Array): void {
  const bytes = typeof message === "string" ? encoder.encode(message) : message;
  let out: Uint8Array = bytes;
  if (!ws.data.injector.injected) {
    const text = ws.data.injector.push(decoder.decode(bytes));
    if (!text) return;
    out = encoder.encode(text);
  }
  const up = ws.data.upstream;
  if (up && up.readyState === WebSocket.OPEN) up.send(out);
  else ws.data.backlog.push(out);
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
    if (url.pathname === "/realtime") {
      const data: RelayData = { upstream: null, backlog: [], injector: new ConnectInjector(TOKEN) };
      if (srv.upgrade(req, { data })) return undefined;
      return new Response("WebSocket upgrade expected", { status: 426 });
    }
    if (url.pathname === "/health") {
      return Response.json({ ok: true, gateway: GATEWAY_URL, build: readBuildMeta() });
    }
    if (url.pathname.startsWith("/api/")) {
      try {
        return await proxyApi(req, url);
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
      let target: string;
      try {
        target = await relayTarget();
      } catch (err) {
        ws.close(1011, err instanceof Error ? err.message.slice(0, 100) : "relay target");
        return;
      }
      if (ws.readyState !== WebSocket.OPEN) return;
      const up = new WebSocket(target);
      up.binaryType = "arraybuffer";
      ws.data.upstream = up;
      up.onopen = () => {
        for (const chunk of ws.data.backlog.splice(0)) up.send(chunk);
      };
      up.onmessage = (ev) => {
        ws.send(typeof ev.data === "string" ? ev.data : new Uint8Array(ev.data as ArrayBuffer));
      };
      up.onclose = (ev) => ws.close(ev.code === 1005 ? 1000 : ev.code, ev.reason);
      up.onerror = () => ws.close(1011, "upstream error");
    },
    message(ws, message) {
      try {
        forward(ws, message);
      } catch (err) {
        ws.close(1008, err instanceof Error ? err.message.slice(0, 100) : "protocol");
      }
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
