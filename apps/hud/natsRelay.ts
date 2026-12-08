/** Only the HUD page's own origin may ask its server to mint a realtime grant. */
export function allowRealtimeAuth(request: Request, publicOrigin?: string): boolean {
  const origin = request.headers.get("origin");
  const site = request.headers.get("sec-fetch-site");
  return origin === (publicOrigin ?? new URL(request.url).origin) &&
    (site === null || site === "same-origin");
}

/** The relay preserves the WebSocket transport so NATS can enforce WebSocket grant admission. */
export function relayUpstream(target: string): string {
  const url = new URL(target);
  if (url.protocol !== "ws:" && url.protocol !== "wss:") {
    throw new Error("A NATS WebSocket URL is required");
  }
  return url.toString();
}
