/**
 * The browser's NATS connection goes through the HUD server, which adds the Gateway's bearer token to the client's
 * first protocol line, `CONNECT {...}`. The NATS auth callout admits that token with subscribe-only access to
 * `<prefix>.events.>` (dev/hud-api.md). The page never holds the token.
 */

const CRLF = "\r\n";

export class ConnectInjector {
  private pending = "";
  private done = false;

  constructor(private readonly token: string) {}

  /** True once the CONNECT line went out; later bytes pass through untouched. */
  get injected(): boolean {
    return this.done;
  }

  /**
   * Feeds bytes from the browser. Returns what to send upstream: nothing until the CONNECT line is complete, then that
   * line with the token and everything after it unchanged. Throws when the first line is not a CONNECT.
   */
  push(chunk: string): string {
    if (this.done) return chunk;
    this.pending += chunk;
    const end = this.pending.indexOf(CRLF);
    if (end < 0) {
      if (this.pending.length > 64 * 1024) throw new Error("NATS CONNECT line too long");
      return "";
    }
    const line = this.pending.slice(0, end);
    const rest = this.pending.slice(end + CRLF.length);
    this.pending = "";
    this.done = true;
    const match = /^CONNECT\s+(\{.*\})\s*$/i.exec(line);
    if (!match) throw new Error("expected NATS CONNECT as the first client line");
    const options = JSON.parse(match[1]!) as Record<string, unknown>;
    for (const key of ["user", "pass", "jwt", "sig", "nkey", "auth_token"]) delete options[key];
    options.auth_token = this.token;
    return `CONNECT ${JSON.stringify(options)}${CRLF}${rest}`;
  }
}

/** The relay's upstream: the Gateway's NATS WebSocket listener. */
export function natsWebSocketUrl(realtimeUrl: string): string {
  const url = new URL(realtimeUrl);
  if (url.protocol === "nats:" || url.protocol === "tls:") {
    throw new Error(`${realtimeUrl} is not a WebSocket URL; set ORBIT_HUD_NATS_URL to the ws(s):// listener`);
  }
  if (url.protocol !== "ws:" && url.protocol !== "wss:") throw new Error(`unsupported realtime URL ${realtimeUrl}`);
  return url.toString();
}
