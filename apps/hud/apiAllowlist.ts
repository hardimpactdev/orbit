/**
 * The Gateway reads the HUD proxies. The HUD calls the Gateway as its host's WireGuard peer, so a path that is not
 * listed here never reaches the Gateway: a browser cannot use the HUD to read tokens, credentials or any other record
 * the fleet panel does not show.
 */

/** The same-origin `POST` that mints a realtime grant. It is the only request the HUD proxies that is not a read. */
export const REALTIME_AUTH_PATH = "/api/v1/realtime/auth";

const READ_PATHS: ReadonlySet<string> = new Set([
  "/api/v1/gateway/status",
  "/api/v1/nodes",
  "/api/v1/instances",
  "/api/v1/routes",
  "/api/v1/processes",
  "/api/v1/operations",
  "/api/v1/activities",
  "/api/v1/realtime",
]);

const READ_PATTERNS: readonly RegExp[] = [
  /^\/api\/v1\/operations\/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i,
  /^\/api\/v1\/processes\/[1-9][0-9]{0,17}\/logs$/,
];

/** Whether the HUD proxies a `GET` or `HEAD` of `pathname`. The match is exact: no prefix, no encoded segment. */
export function isHudReadPath(pathname: string): boolean {
  return READ_PATHS.has(pathname) || READ_PATTERNS.some((pattern) => pattern.test(pathname));
}
