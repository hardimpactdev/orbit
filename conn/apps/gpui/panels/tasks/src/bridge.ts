import type {
  ConnPanelBridgeConfig,
  ConnPanelContext,
  ConnPanelHost,
  ConnWebKitMessageHandler,
  ConnPanelTheme,
  WebMcpTool,
} from "@/types";

export interface SseEvent {
  event: string;
  data: unknown;
}

export function normalizeTrustedBridgeConfig(
  candidate: unknown,
): ConnPanelBridgeConfig | null {
  if (!candidate || typeof candidate !== "object") return null;
  const obj = candidate as { url?: unknown; token?: unknown };
  if (typeof obj.url !== "string" || !obj.url.trim()) return null;
  try {
    const parsed = new URL(obj.url.trim());
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
    if (parsed.username || parsed.password) return null;
    if (parsed.search || parsed.hash) return null;
    const host = parsed.hostname.toLowerCase();
    const isLoopback = host === "127.0.0.1" || host === "localhost" || host === "::1" || host === "[::1]";
    const sameOrigin =
      typeof window !== "undefined" &&
      window.location?.origin &&
      window.location.origin !== "null" &&
      parsed.origin === window.location.origin;
    if (!isLoopback && !sameOrigin) return null;
    const normalizedPath = parsed.pathname.replace(/\/+$/, "");
    const normalizedUrl = `${parsed.origin}${normalizedPath}`;
    const token = typeof obj.token === "string" ? obj.token : "";
    return { url: normalizedUrl, token };
  } catch {
    return null;
  }
}

export function applyTheme(theme: ConnPanelTheme): void {
  const root = document.documentElement;
  root.dataset.appearance = theme.appearance;
  root.classList.toggle("dark", theme.appearance === "dark");
  root.style.colorScheme = theme.appearance;
  for (const [rawKey, value] of Object.entries(theme.vars)) {
    const key = rawKey.startsWith("--") ? rawKey : `--${rawKey}`;
    root.style.setProperty(key, value);
  }
}

export function extractOrbitErrorMessage(parsed: unknown, status: number): string {
  if (parsed && typeof parsed === "object") {
    const obj = parsed as { message?: unknown; error?: unknown };
    if (typeof obj.message === "string" && obj.message.trim()) {
      return obj.message;
    }
    if (typeof obj.error === "string" && obj.error.trim()) {
      return obj.error;
    }
    if (obj.error && typeof obj.error === "object") {
      const nested = obj.error as { message?: unknown; code?: unknown };
      if (typeof nested.message === "string" && nested.message.trim()) {
        return nested.message;
      }
      if (typeof nested.code === "string" && nested.code.trim()) {
        return nested.code;
      }
    }
  }
  return `Orbit Gateway returned ${status}`;
}

/** The Gateway error envelope's `error.code`, such as `peer.identity_unknown`, or `null`. */
export function extractOrbitErrorCode(parsed: unknown): string | null {
  if (!parsed || typeof parsed !== "object") return null;
  const error = (parsed as { error?: unknown }).error;
  if (!error || typeof error !== "object") return null;
  const code = (error as { code?: unknown }).code;
  return typeof code === "string" && code.trim() ? code : null;
}

export interface OrbitGatewayResult<T> {
  status: number;
  body: T | null;
  error: string | null;
  /** The Gateway error code of a failed answer, when it sent one. */
  code: string | null;
}

/** The methods the panel sends to the Gateway: reads, and Hub's offered task actions. */
export type OrbitGatewayMethod = "GET" | "POST" | "PATCH";

/** Requests one iPhone panel document may have in flight (`PanelBridge.maxPending`). */
export const WEBKIT_MAX_IN_FLIGHT = 8;
/** How long the iPhone host may take over one Gateway request before it gives up. */
export const WEBKIT_REQUEST_TIMEOUT_MS = 30_000;

/** The iPhone host, when this page runs in Conn's WebKit panel view; `null` anywhere else. */
export function detectWebKitHost(
  win: { webkit?: Window["webkit"] } | undefined = typeof window === "undefined" ? undefined : window,
): ConnPanelHost | null {
  const handler = win?.webkit?.messageHandlers?.connPanel;
  if (!handler || typeof handler.postMessage !== "function") return null;
  return { kind: "webkit", handler };
}

/** Whether two hosts are the same transport (so a re-delivery does not reload the board). */
export function sameHost(a: ConnPanelHost | null, b: ConnPanelHost): boolean {
  if (!a || a.kind !== b.kind) return false;
  if (a.kind === "webkit" && b.kind === "webkit") return a.handler === b.handler;
  if (a.kind === "loopback" && b.kind === "loopback") return a.url === b.url && a.token === b.token;
  return false;
}

/** The text of a rejection, as WebKit hands the host's refusal to the page. */
function refusalText(err: unknown, fallback: string): string {
  if (err instanceof Error && err.message.trim()) return err.message;
  if (typeof err === "string" && err.trim()) return err;
  return fallback;
}

/**
 * Bounds the requests one handler has in flight. The iPhone host refuses a ninth request outright,
 * so the panel queues it here instead and sends it when an earlier one settles.
 */
class RequestGate {
  private active = 0;
  private readonly waiting: Array<() => void> = [];

  constructor(private readonly limit: number) {}

  get inFlight(): number {
    return this.active;
  }

  async run<T>(task: () => Promise<T>): Promise<T> {
    if (this.active >= this.limit) await new Promise<void>((go) => this.waiting.push(go));
    this.active += 1;
    try {
      return await task();
    } finally {
      this.active -= 1;
      this.waiting.shift()?.();
    }
  }
}

const webKitGates = new WeakMap<ConnWebKitMessageHandler, RequestGate>();

function gateFor(handler: ConnWebKitMessageHandler): RequestGate {
  let gate = webKitGates.get(handler);
  if (!gate) {
    gate = new RequestGate(WEBKIT_MAX_IN_FLIGHT);
    webKitGates.set(handler, gate);
  }
  return gate;
}

/** The HTTP reply the iPhone host sends (`PanelBridge.reply`). */
export interface WebKitHttpReply {
  status: number;
  statusText: string;
  headers: Record<string, string>;
  bodyBase64: string;
  text?: string;
  truncated: boolean;
}

/** Reads the iPhone host's HTTP reply, or `null` when it is not one. */
export function decodeWebKitReply(raw: unknown): WebKitHttpReply | null {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return null;
  const obj = raw as Record<string, unknown>;
  if (typeof obj.status !== "number" || !Number.isFinite(obj.status)) return null;
  if (typeof obj.bodyBase64 !== "string") return null;
  const headers: Record<string, string> = {};
  if (obj.headers && typeof obj.headers === "object" && !Array.isArray(obj.headers)) {
    for (const [name, value] of Object.entries(obj.headers as Record<string, unknown>)) {
      if (typeof value === "string") headers[name.toLowerCase()] = value;
    }
  }
  return {
    status: obj.status,
    statusText: typeof obj.statusText === "string" ? obj.statusText : "",
    headers,
    bodyBase64: obj.bodyBase64,
    text: typeof obj.text === "string" ? obj.text : undefined,
    truncated: obj.truncated === true,
  };
}

/** The reply body as text: `text` when the host decoded it, else the base64 body as UTF-8. */
export function webKitReplyText(reply: WebKitHttpReply): string | null {
  if (reply.text !== undefined) return reply.text;
  if (!reply.bodyBase64) return "";
  try {
    const binary = atob(reply.bodyBase64);
    const bytes = new Uint8Array(binary.length);
    for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
    return new TextDecoder("utf-8", { fatal: false }).decode(bytes);
  } catch {
    return null;
  }
}

/** Turns one Gateway answer's status and body text into the panel's result. */
function gatewayResult<T>(status: number, text: string | null): OrbitGatewayResult<T> {
  let parsed: T | null = null;
  if (text !== null && text !== "") {
    try {
      parsed = JSON.parse(text) as T;
    } catch {
      parsed = null;
    }
  }
  if (status < 200 || status >= 300) {
    return {
      status,
      body: parsed,
      error: extractOrbitErrorMessage(parsed, status),
      code: extractOrbitErrorCode(parsed),
    };
  }
  return { status, body: parsed, error: null, code: null };
}

/**
 * The panel's one way to the Gateway. On the Mac it is one request through the loopback bridge's
 * `/api/send` (the panel's `api.send` grant); on the iPhone it is one `connPanel` message. `body`
 * is sent as JSON; leave it out (or `null`) to send no body at all, as `task:complete` and
 * `task:cancel` expect. The panel never adds a credential: the host binds the request to the
 * panel's registration, and the Gateway decides what the caller may do.
 */
export async function orbitGatewaySend<T = unknown>(
  host: ConnPanelHost,
  method: OrbitGatewayMethod,
  url: string,
  body: unknown = null,
): Promise<OrbitGatewayResult<T>> {
  if (host.kind === "webkit") return webKitGatewaySend<T>(host.handler, method, url, body);
  const headers = [{ name: "Accept", value: "application/json" }];
  if (body !== null) headers.push({ name: "Content-Type", value: "application/json" });
  const res = await fetch(`${host.url}/api/send`, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      Authorization: `Bearer ${host.token}`,
    },
    body: JSON.stringify({
      method,
      url,
      headers,
      body: body === null ? null : JSON.stringify(body),
    }),
  });
  if (!res.ok) {
    return { status: res.status, body: null, error: `Bridge error (${res.status})`, code: null };
  }
  const reply = (await res.json()) as {
    error?: string | null;
    status: number;
    body: string;
  };
  if (reply.error) {
    return { status: reply.status || 0, body: null, error: reply.error, code: null };
  }
  return gatewayResult<T>(reply.status, reply.body);
}

/** The iPhone request `PanelBridge.request(from:)` reads. */
export interface WebKitHttpRequest {
  method: OrbitGatewayMethod;
  url: string;
  headers: Record<string, string>;
  body?: string;
  timeoutMs: number;
}

/** Builds the iPhone request: JSON headers only, never a credential. */
export function webKitHttpRequest(method: OrbitGatewayMethod, url: string, body: unknown = null): WebKitHttpRequest {
  const headers: Record<string, string> = { Accept: "application/json" };
  const request: WebKitHttpRequest = { method, url, headers, timeoutMs: WEBKIT_REQUEST_TIMEOUT_MS };
  if (body !== null) {
    headers["Content-Type"] = "application/json";
    request.body = JSON.stringify(body);
  }
  return request;
}

async function webKitGatewaySend<T>(
  handler: ConnWebKitMessageHandler,
  method: OrbitGatewayMethod,
  url: string,
  body: unknown,
): Promise<OrbitGatewayResult<T>> {
  const request = webKitHttpRequest(method, url, body);
  let raw: unknown;
  try {
    raw = await gateFor(handler).run(async () => await handler.postMessage(request));
  } catch (err) {
    // A host refusal (busy, revoked, unreachable): status 0, so it reads as unavailable.
    return { status: 0, body: null, error: refusalText(err, "The Conn bridge request failed."), code: null };
  }
  const reply = decodeWebKitReply(raw);
  if (!reply) return { status: 0, body: null, error: "The Conn host sent an unreadable reply.", code: null };
  const text = webKitReplyText(reply);
  const result = gatewayResult<T>(reply.status, text);
  if (reply.truncated && !result.error) {
    // A cut-off body is never shown as a complete answer.
    return { status: reply.status, body: null, error: "The answer was too large for the Conn bridge.", code: null };
  }
  if (text === null && !result.error) {
    return { status: reply.status, body: null, error: "The Conn host sent an unreadable body.", code: null };
  }
  return result;
}

/** A host action the host refused, with its reason code when it sent one. */
export class HostActionError extends Error {
  readonly code: string | null;

  constructor(message: string, code: string | null = null) {
    super(message);
    this.name = "HostActionError";
    this.code = code;
  }
}

/**
 * The iPhone form of a host action, inside its `hostAction` envelope. `openTaskAgent` carries
 * exactly the fields the native handler reads (`environmentId`, `threadId`, `taskId?`,
 * `agentLabel?`); other actions go as the page wrote them, and the host refuses what it does not
 * offer.
 */
export function webKitHostAction(action: Record<string, unknown>): { hostAction: Record<string, unknown> } {
  if (action.action !== "openTaskAgent") return { hostAction: { ...action } };
  const out: Record<string, unknown> = {
    action: "openTaskAgent",
    environmentId: action.environmentId,
    threadId: action.threadId,
  };
  if (typeof action.taskId === "number") out.taskId = action.taskId;
  if (typeof action.agentLabel === "string" && action.agentLabel.trim()) out.agentLabel = action.agentLabel;
  return { hostAction: out };
}

/** Reads the iPhone host's answer to a host action: `{ ok: true }` or `{ ok: false, error }`. */
export function readHostActionReply(raw: unknown): void {
  if (raw && typeof raw === "object" && !Array.isArray(raw)) {
    const obj = raw as { ok?: unknown; error?: unknown };
    if (obj.ok === true) return;
    if (obj.ok === false) {
      const error = obj.error && typeof obj.error === "object" ? (obj.error as { code?: unknown; message?: unknown }) : {};
      const code = typeof error.code === "string" && error.code.trim() ? error.code : null;
      const message =
        typeof error.message === "string" && error.message.trim() ? error.message : "Conn could not do that here.";
      throw new HostActionError(message, code);
    }
  }
  throw new HostActionError("The Conn host sent an unreadable reply.");
}

export async function dispatchHostAction(
  host: ConnPanelHost,
  action: Record<string, unknown>,
): Promise<void> {
  if (host.kind === "webkit") {
    let raw: unknown;
    try {
      raw = await host.handler.postMessage(webKitHostAction(action));
    } catch (err) {
      throw new HostActionError(refusalText(err, "Conn could not do that here."));
    }
    readHostActionReply(raw);
    return;
  }
  const res = await fetch(`${host.url}/conn/host-action`, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      Authorization: `Bearer ${host.token}`,
    },
    body: JSON.stringify(action),
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(text || `Host action failed (${res.status})`);
  }
}

/**
 * Conn's realtime invalidations. The Mac loopback bridge streams them over SSE; the iPhone host
 * has no event stream, so the panel says it is polling and relies on its list poll and
 * foreground refresh.
 */
export function subscribeConnEvents(
  host: ConnPanelHost,
  onEvent: (event: SseEvent) => void,
): () => void {
  if (host.kind === "webkit") {
    onEvent({ event: "orbit.tasks.status", data: { status: "polling" } });
    return () => {};
  }
  const bridge = host;
  let stopped = false;
  let controller: AbortController | null = null;
  let activeReader: ReadableStreamDefaultReader<Uint8Array> | null = null;
  let retryDelayMs = 500;
  let retryTimer: ReturnType<typeof setTimeout> | null = null;

  const connect = async (): Promise<void> => {
    if (stopped) return;
    controller = new AbortController();
    try {
      const res = await fetch(`${bridge.url}/conn/events`, {
        method: "GET",
        headers: {
          Accept: "text/event-stream",
          Authorization: `Bearer ${bridge.token}`,
        },
        signal: controller.signal,
      });
      if (res.status === 401 || res.status === 403) {
        try {
          await res.body?.cancel();
        } catch {
          // ignore
        }
        stopped = true;
        return;
      }
      if (!res.ok || !res.body) throw new Error(`SSE failed (${res.status})`);
      retryDelayMs = 500;
      const reader = res.body.getReader();
      activeReader = reader;
      const decoder = new TextDecoder();
      let buffer = "";
      let eventName = "message";
      let dataLines: string[] = [];

      const flush = (): void => {
        if (dataLines.length === 0) {
          eventName = "message";
          return;
        }
        const raw = dataLines.join("\n");
        let parsed: unknown = raw;
        try {
          parsed = JSON.parse(raw);
        } catch {
          // keep raw
        }
        onEvent({ event: eventName, data: parsed });
        eventName = "message";
        dataLines = [];
      };

      try {
        while (!stopped) {
          const { done, value } = await reader.read();
          if (done) break;
          buffer += decoder.decode(value, { stream: true });
          let nl = buffer.indexOf("\n");
          while (nl >= 0) {
            const line = buffer.slice(0, nl).replace(/\r$/, "");
            buffer = buffer.slice(nl + 1);
            if (line === "") flush();
            else if (line.startsWith(":")) {
              // keepalive
            } else if (line.startsWith("event:")) eventName = line.slice(6).trim();
            else if (line.startsWith("data:")) dataLines.push(line.slice(5).trimStart());
            nl = buffer.indexOf("\n");
          }
        }
      } finally {
        if (activeReader === reader) activeReader = null;
        try {
          await reader.cancel();
        } catch {
          // ignore
        }
        try {
          reader.releaseLock();
        } catch {
          // ignore
        }
      }
    } catch {
      // retry below
    }
    if (!stopped) {
      retryTimer = setTimeout(() => void connect(), retryDelayMs);
      retryDelayMs = Math.min(retryDelayMs * 2, 10_000);
    }
  };

  void connect();

  return () => {
    stopped = true;
    if (retryTimer !== null) clearTimeout(retryTimer);
    controller?.abort();
    const readerToCancel = activeReader;
    activeReader = null;
    if (readerToCancel) {
      void readerToCancel.cancel().catch(() => {});
    }
  };
}

export function bootstrapConnPanel(callbacks: {
  onBridge: (host: ConnPanelHost) => void;
  onContext: (context: ConnPanelContext) => void;
  tools: () => WebMcpTool[];
}): void {
  const deliverBridge = (raw: unknown): void => {
    const normalized = normalizeTrustedBridgeConfig(raw);
    if (normalized) callbacks.onBridge({ kind: "loopback", ...normalized });
  };

  const params = new URLSearchParams(window.location.search);
  const bridgeUrl = params.get("bridge");
  const bridgeToken = params.get("token");
  if (bridgeUrl) {
    deliverBridge({ url: bridgeUrl, token: bridgeToken ?? "" });
  } else {
    // The iPhone host needs no URL or token: its message handler is the whole bridge.
    const webkit = detectWebKitHost(window);
    if (webkit) callbacks.onBridge(webkit);
  }
  const ownerKey = params.get("ownerKey");
  if (ownerKey) {
    callbacks.onContext({
      ownerKey,
      threadId: params.get("threadId"),
      projectId: params.get("projectId"),
      workspaceRoot: params.get("workspaceRoot"),
    });
  }

  const api = {
    setBridge(bridge: ConnPanelBridgeConfig) {
      deliverBridge(bridge);
    },
    setTheme(theme: ConnPanelTheme) {
      if (theme && typeof theme === "object" && theme.vars && typeof theme.vars === "object") {
        applyTheme(theme);
      }
    },
    setContext(context: ConnPanelContext) {
      if (context && typeof context === "object") {
        callbacks.onContext(context);
      }
    },
    async handleToolCall(toolName: string, args: unknown) {
      const tool = callbacks.tools().find((t) => t.name === toolName);
      if (!tool) throw new Error(`Unknown tool: ${toolName}`);
      const input =
        args && typeof args === "object" && !Array.isArray(args)
          ? (args as Record<string, unknown>)
          : {};
      return await tool.execute(input);
    },
  };
  window.__connPanel = api;

  const pending = window.__connPanelPending;
  if (Array.isArray(pending) && pending.length > 0) {
    window.__connPanelPending = [];
    for (const item of pending) {
      if (item.type === "bridge") api.setBridge(item.payload);
      else if (item.type === "theme") api.setTheme(item.payload);
      else if (item.type === "context") api.setContext(item.payload);
    }
  }

  if (navigator.modelContext?.provideContext) {
    try {
      navigator.modelContext.provideContext({ tools: callbacks.tools() });
    } catch {
      // Keep window.__connPanel.handleToolCall fallback active even if provideContext throws.
    }
  }
}
