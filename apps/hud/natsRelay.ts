/**
 * Who may reach the HUD's Gateway bridge. The HUD calls the Gateway as its host's WireGuard peer, so every `/api/*`
 * and `/realtime` request must name this HUD in `Host` (DNS rebinding sends an attacker's name) and, from a browser,
 * come from this HUD's own origin. Nothing here is derived from the request itself.
 */
export interface HudAccess {
  /** `Host` header values that name this HUD, lowercase. */
  hosts: ReadonlySet<string>;
  /** `Origin` header values of this HUD's own pages. */
  origins: ReadonlySet<string>;
}

const WILDCARD_BINDS = new Set(["", "0.0.0.0", "::", "[::]"]);

function hostLiteral(host: string): string {
  return host.includes(":") && !host.startsWith("[") ? `[${host}]` : host;
}

/**
 * The hosts and origins that name this HUD: `publicOrigin` (`ORBIT_HUD_ORIGIN`) when a reverse proxy fronts it, the
 * loopback names at `port`, and `bindHost` when the server listens on one specific address.
 */
export function hudAccess(port: number, bindHost: string, publicOrigin?: string): HudAccess {
  const local = ["127.0.0.1", "localhost", "[::1]"];
  const bind = bindHost.trim().toLowerCase();
  if (!WILDCARD_BINDS.has(bind)) local.push(hostLiteral(bind));
  const hosts = new Set(local.map((host) => `${host}:${port}`));
  let origins: Set<string>;
  if (publicOrigin) {
    const url = new URL(publicOrigin);
    hosts.add(url.host.toLowerCase());
    origins = new Set([url.origin]);
  } else {
    origins = new Set([...hosts].map((host) => `http://${host}`));
  }
  return { hosts, origins };
}

/** Whether the request carries exactly one `Host` header that names this HUD. */
export function allowHost(request: Request, access: HudAccess): boolean {
  const host = request.headers.get("host");
  // Fetch joins repeated headers with ", "; a valid Host never contains a comma or whitespace.
  if (!host || /[\s,]/.test(host)) return false;
  return access.hosts.has(host.toLowerCase());
}

/** A browser read must not come from another site; a non-browser caller sends neither header. */
export function allowApiRead(request: Request, access: HudAccess): boolean {
  const site = request.headers.get("sec-fetch-site");
  if (site !== null && site !== "same-origin" && site !== "none") return false;
  const origin = request.headers.get("origin");
  return origin === null || access.origins.has(origin);
}

/** Only the HUD page's own origin may mint a realtime grant or open the relay. */
export function allowRealtimeAuth(request: Request, access: HudAccess): boolean {
  const origin = request.headers.get("origin");
  const site = request.headers.get("sec-fetch-site");
  return origin !== null && access.origins.has(origin) && (site === null || site === "same-origin");
}

/** The relay preserves the WebSocket transport so NATS can enforce WebSocket grant admission. */
export function relayUpstream(target: string): string {
  const url = new URL(target);
  if (url.protocol !== "ws:" && url.protocol !== "wss:") {
    throw new Error("A NATS WebSocket URL is required");
  }
  return url.toString();
}
