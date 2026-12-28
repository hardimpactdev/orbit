import type {
  ConnPanelBridgeConfig,
  ConnPanelContext,
  ConnPanelTheme,
  HubPullRequestListResponse,
  HubPullRequestLookupResponse,
  HubPullRequestRefreshResponse,
  HubPullRequestViewResponse,
  PullRequestDiffResult,
  PullRequestListEntry,
  PullRequestRef,
  WebKitMessageHandler,
  WebKitPanelRequest,
  WebKitPanelResponse,
  WebMcpTool,
} from "@/types";

/** The Hub a panel uses when its host names none (`ConnPanelBridgeConfig.hubUrl`). */
export const DEFAULT_ORBIT_HUB_URL = "https://hub.orbit";

export interface SseEvent {
  event: string;
  data: unknown;
}

export interface HostBridgeRpcError extends Error {
  kind: "rpc" | "connection" | "no_connection" | "http" | "unsupported";
  details?: unknown;
}

function bridgeError(
  kind: HostBridgeRpcError["kind"],
  message: string,
  details?: unknown,
): HostBridgeRpcError {
  const err = new Error(message) as HostBridgeRpcError;
  err.kind = kind;
  if (details !== undefined) err.details = details;
  return err;
}

// ─── Transport capabilities ─────────────────────────────────────────────────

/** Name of the iPhone `WKScriptMessageHandlerWithReply` (`PanelBridge.handlerName`). */
export const WEBKIT_HANDLER_NAME = "connPanel";
/** Requests one document may have in flight on iPhone (`PanelBridge.maxPending`). */
export const WEBKIT_MAX_CONCURRENT = 8;
/** Per-request timeout the panel asks the iPhone relay for. */
export const WEBKIT_REQUEST_TIMEOUT_MS = 30_000;

/** What the current host bridge can do. Hub `api.send` is available on every transport. */
export interface BridgeCapabilities {
  transport: "loopback" | "webkit";
  /** Conn Server `/conn/rpc`: thread context, reviewers, labels, viewed-file state. */
  connServerRpc: boolean;
  /** Conn Server `/conn/host-action`: open links natively and send prompts to the active thread. */
  hostActions: boolean;
  /** Conn Server `/conn/events` SSE. */
  liveEvents: boolean;
}

export function isWebKitBridge(bridge: ConnPanelBridgeConfig | null | undefined): boolean {
  return bridge?.transport === "webkit";
}

export function bridgeCapabilities(bridge: ConnPanelBridgeConfig): BridgeCapabilities {
  const webkit = isWebKitBridge(bridge);
  return {
    transport: webkit ? "webkit" : "loopback",
    connServerRpc: !webkit,
    hostActions: !webkit,
    liveEvents: !webkit,
  };
}

/** The iPhone panel handler, when this page runs inside Conn for iPhone. */
export function webkitPanelHandler(): WebKitMessageHandler | null {
  if (typeof window === "undefined") return null;
  const handler = window.webkit?.messageHandlers?.[WEBKIT_HANDLER_NAME];
  return handler && typeof handler.postMessage === "function" ? handler : null;
}

/** The bridge config for the iPhone handler: no URL, no token. */
export function webkitBridgeConfig(): ConnPanelBridgeConfig {
  return { url: "", token: "", transport: "webkit" };
}

export function bridgeConfigsEqual(
  a: ConnPanelBridgeConfig | null,
  b: ConnPanelBridgeConfig,
): boolean {
  return (
    a !== null &&
    a.url === b.url &&
    a.token === b.token &&
    a.hubUrl === b.hubUrl &&
    (a.transport ?? "loopback") === (b.transport ?? "loopback")
  );
}

// ─── iPhone WebKit transport ────────────────────────────────────────────────

let webkitInFlight = 0;
const webkitWaiters: Array<() => void> = [];

async function acquireWebKitSlot(): Promise<void> {
  if (webkitInFlight < WEBKIT_MAX_CONCURRENT) {
    webkitInFlight += 1;
    return;
  }
  await new Promise<void>((resolve) => webkitWaiters.push(resolve));
}

function releaseWebKitSlot(): void {
  const next = webkitWaiters.shift();
  if (next) {
    // Hand the slot straight to the next waiter; the in-flight count is unchanged.
    next();
  } else {
    webkitInFlight = Math.max(0, webkitInFlight - 1);
  }
}

/** Requests currently in flight on the iPhone handler (for tests and diagnostics). */
export function webkitRequestsInFlight(): number {
  return webkitInFlight;
}

/** Decodes standard base64 as UTF-8 text. Invalid input throws. */
export function decodeBase64Utf8(encoded: string): string {
  const binary = atob(encoded);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
  return new TextDecoder("utf-8").decode(bytes);
}

function parseWebKitReply(raw: unknown): WebKitPanelResponse {
  if (!raw || typeof raw !== "object") {
    throw bridgeError("connection", "The Conn bridge returned an unreadable reply.");
  }
  const obj = raw as Record<string, unknown>;
  if (typeof obj.status !== "number" || typeof obj.bodyBase64 !== "string") {
    throw bridgeError("connection", "The Conn bridge returned an unreadable reply.");
  }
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
    ...(typeof obj.text === "string" ? { text: obj.text } : {}),
    truncated: obj.truncated === true,
  };
}

/** The reply body as text: `text` when the handler sent it, else the decoded `bodyBase64`. */
export function webkitReplyText(reply: WebKitPanelResponse): string {
  if (typeof reply.text === "string") return reply.text;
  if (!reply.bodyBase64) return "";
  try {
    return decodeBase64Utf8(reply.bodyBase64);
  } catch {
    throw bridgeError("connection", "The Conn bridge returned a body that is not base64.");
  }
}

/**
 * Sends one request through `window.webkit.messageHandlers.connPanel`. At most
 * `WEBKIT_MAX_CONCURRENT` requests are in flight; later ones wait for a slot. The page adds no
 * credentials: the native relay binds the request to the panel registration itself. A refusal
 * (foreign origin, revoked grant, busy, Hub endpoint refused) rejects with its message.
 */
export async function webkitSend(request: WebKitPanelRequest): Promise<WebKitPanelResponse> {
  const handler = webkitPanelHandler();
  if (!handler) {
    throw bridgeError("no_connection", "The Conn bridge is not available on this page.");
  }
  await acquireWebKitSlot();
  try {
    let raw: unknown;
    try {
      raw = await handler.postMessage(request);
    } catch (err) {
      const message =
        typeof err === "string" && err.trim()
          ? err.trim()
          : err instanceof Error && err.message.trim()
            ? err.message.trim()
            : "The Conn bridge request failed.";
      throw bridgeError("connection", message, err);
    }
    return parseWebKitReply(raw);
  } finally {
    releaseWebKitSlot();
  }
}

function connServerUnavailable(feature: string): HostBridgeRpcError {
  return bridgeError("unsupported", `${feature} is not available on this device.`);
}

function isLoopbackHost(hostname: string): boolean {
  const lower = hostname.toLowerCase();
  return lower === "127.0.0.1" || lower === "localhost" || lower === "::1" || lower === "[::1]";
}

/** The origin of an http(s) Hub address without credentials, else `null`. */
function hubOrigin(candidate: unknown): string | null {
  if (typeof candidate !== "string") return null;
  try {
    const parsed = new URL(candidate.trim());
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
    if (parsed.username || parsed.password) return null;
    return parsed.origin;
  } catch {
    return null;
  }
}

export function normalizeTrustedBridgeConfig(
  candidate: unknown,
): ConnPanelBridgeConfig | null {
  if (!candidate || typeof candidate !== "object") return null;
  const obj = candidate as { url?: unknown; token?: unknown; hubUrl?: unknown };
  if (typeof obj.url !== "string" || !obj.url.trim()) return null;
  try {
    const parsed = new URL(obj.url.trim());
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
    if (parsed.username || parsed.password) return null;
    if (parsed.search || parsed.hash) return null;
    const sameOrigin =
      typeof window !== "undefined" &&
      Boolean(window.location?.origin) &&
      window.location.origin !== "null" &&
      parsed.origin === window.location.origin;
    if (!isLoopbackHost(parsed.hostname) && !sameOrigin) return null;
    const normalizedPath = parsed.pathname.replace(/\/+$/, "");
    const hubUrl = hubOrigin(obj.hubUrl);
    return {
      url: `${parsed.origin}${normalizedPath}`,
      token: typeof obj.token === "string" ? obj.token : "",
      ...(hubUrl ? { hubUrl } : {}),
    };
  } catch {
    return null;
  }
}

function isValidTheme(theme: unknown): theme is ConnPanelTheme {
  if (!theme || typeof theme !== "object") return false;
  const obj = theme as { appearance?: unknown; vars?: unknown };
  return (
    (obj.appearance === "light" || obj.appearance === "dark") &&
    Boolean(obj.vars) &&
    typeof obj.vars === "object" &&
    !Array.isArray(obj.vars)
  );
}

function isValidContext(context: unknown): context is ConnPanelContext {
  if (!context || typeof context !== "object") return false;
  return typeof (context as { ownerKey?: unknown }).ownerKey === "string";
}

export function applyTheme(theme: ConnPanelTheme): void {
  if (typeof document === "undefined" || !isValidTheme(theme)) return;
  const root = document.documentElement;
  root.dataset.appearance = theme.appearance;
  root.classList.toggle("dark", theme.appearance === "dark");
  root.style.colorScheme = theme.appearance;
  for (const [rawKey, value] of Object.entries(theme.vars)) {
    if (typeof value !== "string") continue;
    const key = rawKey.startsWith("--") ? rawKey : `--${rawKey}`;
    root.style.setProperty(key, value);
  }
}

function parseRpcFailure(
  text: string,
  parsed: { ok?: boolean; error?: unknown; kind?: string } | null,
  fallback: string,
): HostBridgeRpcError {
  const rawErr = parsed?.error;
  let message = fallback;
  if (typeof rawErr === "string") {
    message = rawErr;
  } else if (rawErr && typeof rawErr === "object") {
    const obj = rawErr as Record<string, unknown>;
    if (typeof obj.detail === "string" && obj.detail.trim()) {
      message = obj.detail;
    } else if (typeof obj.message === "string" && obj.message.trim()) {
      message = obj.message;
    } else if (typeof obj.reason === "string" && obj.reason.trim()) {
      message = obj.reason;
    }
  } else if (text.trim()) {
    message = text.trim();
  }
  const err = new Error(message) as HostBridgeRpcError;
  err.kind =
    parsed?.kind === "rpc" ||
    parsed?.kind === "connection" ||
    parsed?.kind === "no_connection"
      ? parsed.kind
      : "http";
  err.details = rawErr;
  return err;
}

export async function connRpc<T = unknown>(
  bridge: ConnPanelBridgeConfig,
  method: string,
  payload: Record<string, unknown> = {},
): Promise<T> {
  if (!bridgeCapabilities(bridge).connServerRpc) {
    throw connServerUnavailable(`Conn ${method}`);
  }
  const baseUrl = bridge.url.replace(/\/+$/, "");
  const res = await fetch(`${baseUrl}/conn/rpc`, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      Authorization: `Bearer ${bridge.token}`,
    },
    body: JSON.stringify({ method, payload }),
  });
  const text = await res.text();
  let parsed: { ok?: boolean; result?: T; error?: unknown; kind?: string } | null = null;
  try {
    parsed = JSON.parse(text) as { ok?: boolean; result?: T; error?: unknown; kind?: string };
  } catch {
    parsed = null;
  }
  if (!res.ok || !parsed?.ok) {
    throw parseRpcFailure(text, parsed, `RPC ${method} failed (${res.status})`);
  }
  return parsed.result as T;
}

export async function connPullRequestDiffPage(
  bridge: ConnPanelBridgeConfig,
  reference: PullRequestRef,
  options?: { cursor?: string | null; path?: string | null; commit?: string | null },
): Promise<PullRequestDiffResult> {
  if (!bridgeCapabilities(bridge).connServerRpc) {
    throw connServerUnavailable("The Conn pull request diff");
  }
  const baseUrl = bridge.url.replace(/\/+$/, "");
  const body: Record<string, unknown> = {
    projectId: reference.projectId,
    repository: reference.repository,
    number: reference.number,
  };
  if (reference.host) body.host = reference.host;
  if (reference.expectedAccountId) body.expectedAccountId = reference.expectedAccountId;
  if (reference.allowStale !== undefined && reference.allowStale !== null) {
    body.allowStale = reference.allowStale;
  }
  if (options?.cursor) body.cursor = options.cursor;
  if (options?.path) body.path = options.path;
  if (options?.commit) body.commit = options.commit;

  const res = await fetch(`${baseUrl}/conn/pull-requests/diff`, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      Authorization: `Bearer ${bridge.token}`,
    },
    body: JSON.stringify(body),
  });
  const text = await res.text();
  let parsed: {
    ok?: boolean;
    result?: PullRequestDiffResult;
    error?: unknown;
    kind?: string;
  } | null = null;
  try {
    parsed = JSON.parse(text) as {
      ok?: boolean;
      result?: PullRequestDiffResult;
      error?: unknown;
      kind?: string;
    };
  } catch {
    parsed = null;
  }
  if (!res.ok || !parsed?.ok || !parsed.result) {
    throw parseRpcFailure(text, parsed, `PR diff request failed (${res.status})`);
  }
  return parsed.result;
}

function parseHubReply<T>(status: number, bodyText: string, path: string): T {
  let parsed: { data?: T; message?: unknown; error?: unknown } | null = null;
  try {
    parsed = JSON.parse(bodyText) as { data?: T; message?: unknown; error?: unknown };
  } catch {
    parsed = null;
  }
  if (status < 200 || status >= 300) {
    const errObj =
      parsed?.error && typeof parsed.error === "object"
        ? (parsed.error as { message?: unknown; code?: unknown })
        : null;
    const message =
      (typeof errObj?.message === "string" && errObj.message.trim()) ||
      (typeof parsed?.message === "string" && parsed.message.trim()) ||
      (typeof parsed?.error === "string" && parsed.error.trim()) ||
      `Orbit Hub returned ${status}`;
    throw new Error(message);
  }
  if (!parsed || parsed.data === undefined) {
    throw new Error(`Unexpected Orbit Hub response for ${path}`);
  }
  return parsed.data;
}

export async function orbitHubRequest<T = unknown>(
  bridge: ConnPanelBridgeConfig,
  method: "GET" | "POST" | "PUT" | "DELETE",
  path: string,
  body?: unknown,
): Promise<T> {
  const url = `${bridge.hubUrl ?? DEFAULT_ORBIT_HUB_URL}${path}`;
  const encodedBody = body !== undefined ? JSON.stringify(body) : null;

  if (isWebKitBridge(bridge)) {
    const headers: Record<string, string> = { Accept: "application/json" };
    if (encodedBody !== null) headers["Content-Type"] = "application/json";
    const reply = await webkitSend({
      method,
      url,
      headers,
      ...(encodedBody !== null ? { body: encodedBody } : {}),
      timeoutMs: WEBKIT_REQUEST_TIMEOUT_MS,
    });
    if (reply.truncated) {
      throw bridgeError("http", `The Orbit Hub response for ${path} was too large to load.`);
    }
    return parseHubReply<T>(reply.status, webkitReplyText(reply), path);
  }

  const baseUrl = bridge.url.replace(/\/+$/, "");
  const headers = [{ name: "Accept", value: "application/json" }];
  if (encodedBody !== null) {
    headers.push({ name: "Content-Type", value: "application/json" });
  }
  const res = await fetch(`${baseUrl}/api/send`, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      Authorization: `Bearer ${bridge.token}`,
    },
    body: JSON.stringify({
      method,
      url,
      headers,
      body: encodedBody,
    }),
  });
  if (!res.ok) {
    throw new Error(`Orbit bridge error (${res.status})`);
  }
  const reply = (await res.json()) as {
    error?: string | null;
    status: number;
    body: string;
  };
  if (reply.error) {
    throw new Error(reply.error);
  }
  return parseHubReply<T>(reply.status, reply.body, path);
}

export function normalizeHubEntry(
  raw: HubPullRequestListResponse["entries"][number],
): PullRequestListEntry {
  return {
    ...raw,
    provider: raw.provider ?? "github",
    mergeability: raw.mergeability ?? "unknown",
  };
}

export async function hubListPullRequests(
  bridge: ConnPanelBridgeConfig,
  params: {
    state?: string;
    project?: string;
    q?: string;
    limit?: number;
    cursor?: string | null;
  } = {},
): Promise<Omit<HubPullRequestListResponse, "entries"> & { entries: PullRequestListEntry[] }> {
  const qs = new URLSearchParams();
  if (params.state) qs.set("state", params.state);
  if (params.project) qs.set("project", params.project);
  if (params.q) qs.set("q", params.q);
  if (params.limit) qs.set("limit", String(params.limit));
  if (params.cursor) qs.set("cursor", params.cursor);
  const suffix = qs.toString() ? `?${qs.toString()}` : "";
  const data = await orbitHubRequest<HubPullRequestListResponse>(
    bridge,
    "GET",
    `/api/v1/pull-requests${suffix}`,
  );
  return {
    ...data,
    entries: (data.entries ?? []).map(normalizeHubEntry),
  };
}

export async function hubLookupPullRequest(
  bridge: ConnPanelBridgeConfig,
  repository: string,
  number: number,
  host?: string | null,
): Promise<PullRequestListEntry> {
  const qs = new URLSearchParams({
    repository,
    number: String(number),
  });
  if (host && host.trim()) {
    qs.set("host", host.trim());
  }
  const data = await orbitHubRequest<HubPullRequestLookupResponse>(
    bridge,
    "GET",
    `/api/v1/pull-requests/lookup?${qs.toString()}`,
  );
  return normalizeHubEntry(data.entry);
}

export async function resolveHubProjectSlug(
  bridge: ConnPanelBridgeConfig,
  reference: PullRequestRef,
): Promise<string> {
  const slug = reference.projectSlug?.trim();
  if (slug) return slug;
  const entry = await hubLookupPullRequest(
    bridge,
    reference.repository,
    reference.number,
    reference.host,
  );
  return entry.projectSlug?.trim() || entry.projectId;
}

export async function hubShowPullRequestView<T = unknown>(
  bridge: ConnPanelBridgeConfig,
  projectSlug: string,
  number: number,
  view: "detail" | "activity" | "diff",
  query?: {
    commit?: string | null;
    cursor?: string | null;
  },
): Promise<HubPullRequestViewResponse<T>> {
  const qs = new URLSearchParams({ view });
  if (query?.commit) qs.set("commit", query.commit);
  if (query?.cursor) qs.set("cursor", query.cursor);
  return orbitHubRequest<HubPullRequestViewResponse<T>>(
    bridge,
    "GET",
    `/api/v1/pull-requests/${encodeURIComponent(projectSlug)}/${number}?${qs.toString()}`,
  );
}

export async function hubRefreshPullRequests(
  bridge: ConnPanelBridgeConfig,
  project?: string | null,
): Promise<HubPullRequestRefreshResponse> {
  return orbitHubRequest<HubPullRequestRefreshResponse>(
    bridge,
    "POST",
    "/api/v1/pull-requests/refresh",
    project ? { project } : {},
  );
}

export async function hubPullRequestWrite<T = unknown>(
  bridge: ConnPanelBridgeConfig,
  projectSlug: string,
  number: number,
  // Review replies, resolutions and verdicts are written from Conn's native Code view, not here.
  endpoint: "actions" | "comment" | "reaction" | "edit",
  payload: Record<string, unknown>,
): Promise<T> {
  return orbitHubRequest<T>(
    bridge,
    "POST",
    `/api/v1/pull-requests/${encodeURIComponent(projectSlug)}/${number}/${endpoint}`,
    payload,
  );
}

export async function dispatchHostAction(
  bridge: ConnPanelBridgeConfig,
  action: Record<string, unknown>,
): Promise<void> {
  if (!bridgeCapabilities(bridge).hostActions) {
    if (action.action === "openExternal" && typeof action.url === "string") {
      if (typeof window === "undefined" || typeof window.open !== "function") {
        throw connServerUnavailable("Opening links");
      }
      // The iPhone web view hands new-window navigations to the system browser. `noopener`
      // makes `window.open` return null even when it opened, so its result is not checked.
      window.open(action.url, "_blank", "noopener,noreferrer");
      return;
    }
    throw connServerUnavailable("This action");
  }
  const baseUrl = bridge.url.replace(/\/+$/, "");
  const res = await fetch(`${baseUrl}/conn/host-action`, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      Authorization: `Bearer ${bridge.token}`,
    },
    body: JSON.stringify(action),
  });
  if (!res.ok) {
    const text = await res.text();
    let message = `Host action failed (${res.status})`;
    try {
      const parsed = JSON.parse(text) as { error?: string };
      if (parsed.error) message = parsed.error;
    } catch {
      if (text.trim()) message = text.trim();
    }
    throw new Error(message);
  }
}

export function subscribeConnEvents(
  bridge: ConnPanelBridgeConfig,
  onEvent: (event: SseEvent) => void,
): () => void {
  if (!bridgeCapabilities(bridge).liveEvents) {
    // The iPhone handler relays only Hub `api.send`; there is no Conn Server event stream.
    return () => {};
  }
  const baseUrl = bridge.url.replace(/\/+$/, "");
  let stopped = false;
  let controller: AbortController | null = null;
  let activeReader: ReadableStreamDefaultReader<Uint8Array> | null = null;
  let retryDelayMs = 500;
  let retryTimer: ReturnType<typeof setTimeout> | null = null;

  const connect = async (): Promise<void> => {
    if (stopped) return;
    controller = new AbortController();
    let reader: ReadableStreamDefaultReader<Uint8Array> | null = null;
    try {
      const res = await fetch(`${baseUrl}/conn/events`, {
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
          // Ignore cancel errors on terminal auth failure.
        }
        stopped = true;
        return;
      }
      if (!res.ok || !res.body) {
        throw new Error(`SSE failed (${res.status})`);
      }
      retryDelayMs = 500;
      reader = res.body.getReader();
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
          // Keep raw string when payload is not JSON.
        }
        onEvent({ event: eventName, data: parsed });
        eventName = "message";
        dataLines = [];
      };

      while (!stopped) {
        const { done, value } = await reader.read();
        if (done) break;
        buffer += decoder.decode(value, { stream: true });
        let newline = buffer.indexOf("\n");
        while (newline >= 0) {
          const line = buffer.slice(0, newline).replace(/\r$/, "");
          buffer = buffer.slice(newline + 1);
          if (line === "") {
            flush();
          } else if (line.startsWith(":")) {
            // Keepalive comment
          } else if (line.startsWith("event:")) {
            eventName = line.slice(6).trim();
          } else if (line.startsWith("data:")) {
            dataLines.push(line.slice(5).trimStart());
          }
          newline = buffer.indexOf("\n");
        }
      }
    } catch {
      // Reconnect below unless stopped.
    } finally {
      if (activeReader === reader) {
        activeReader = null;
      }
      if (reader) {
        try {
          await reader.cancel();
        } catch {
          // Ignore cancel errors during teardown.
        }
        try {
          reader.releaseLock();
        } catch {
          // Ignore lock release errors during teardown.
        }
      }
    }
    if (!stopped) {
      retryTimer = setTimeout(() => {
        void connect();
      }, retryDelayMs);
      retryDelayMs = Math.min(retryDelayMs * 2, 10_000);
    }
  };

  void connect();

  return () => {
    stopped = true;
    if (retryTimer !== null) {
      clearTimeout(retryTimer);
      retryTimer = null;
    }
    controller?.abort();
    const readerToCancel = activeReader;
    activeReader = null;
    if (readerToCancel) {
      void readerToCancel.cancel().catch(() => {});
    }
  };
}

export interface HostBootstrapCallbacks {
  onBridge: (bridge: ConnPanelBridgeConfig) => void;
  onContext: (context: ConnPanelContext) => void;
  tools: () => WebMcpTool[];
  /** Conn's own `follow_tab` call. It is no tool: agents do not see it. */
  followTab?: (args: Record<string, unknown>) => Promise<{ followed: boolean }>;
}

export function bootstrapConnPanel(callbacks: HostBootstrapCallbacks): () => void {
  const params = new URLSearchParams(window.location.search);
  const bridgeUrl = params.get("bridge");
  const bridgeToken = params.get("token");
  const queryBridge = bridgeUrl
    ? normalizeTrustedBridgeConfig({
        url: bridgeUrl,
        token: bridgeToken ?? "",
        hubUrl: params.get("bridge_hub"),
      })
    : null;
  if (queryBridge) {
    callbacks.onBridge(queryBridge);
  } else if (webkitPanelHandler()) {
    // Conn for iPhone: the page gets no URL or token, only the `connPanel` handler.
    callbacks.onBridge(webkitBridgeConfig());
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

  const executeTool = async (
    toolName: string,
    args: unknown,
    client?: Parameters<WebMcpTool["execute"]>[1],
  ): Promise<unknown> => {
    const tool = callbacks.tools().find((t) => t.name === toolName);
    if (!tool) {
      throw new Error(`Unknown tool: ${toolName}`);
    }
    const input =
      args && typeof args === "object" && !Array.isArray(args)
        ? (args as Record<string, unknown>)
        : {};
    return await tool.execute(input, client);
  };

  const api = {
    setBridge(bridge: ConnPanelBridgeConfig) {
      const normalized = normalizeTrustedBridgeConfig(bridge);
      if (!normalized) return;
      callbacks.onBridge(normalized);
    },
    setTheme(theme: ConnPanelTheme) {
      if (!isValidTheme(theme)) return;
      applyTheme(theme);
    },
    setContext(context: ConnPanelContext) {
      if (!isValidContext(context)) return;
      callbacks.onContext(context);
    },
    handleToolCall: (toolName: string, args: unknown) =>
      toolName === "follow_tab" && callbacks.followTab
        ? callbacks.followTab((args ?? {}) as Record<string, unknown>)
        : executeTool(toolName, args),
  };
  window.__connPanel = api;

  const pending = window.__connPanelPending;
  if (Array.isArray(pending) && pending.length > 0) {
    window.__connPanelPending = [];
    for (const item of pending) {
      if (!item || typeof item !== "object") continue;
      if (item.type === "bridge") api.setBridge(item.payload);
      else if (item.type === "theme") api.setTheme(item.payload);
      else if (item.type === "context") api.setContext(item.payload);
    }
  }

  let registerController: AbortController | null = null;
  const modelContext = typeof navigator !== "undefined" ? navigator.modelContext : undefined;
  if (modelContext) {
    const wrappedTools: WebMcpTool[] = callbacks.tools().map((tool) => ({
      name: tool.name,
      description: tool.description,
      inputSchema: tool.inputSchema,
      ...(tool.annotations ? { annotations: tool.annotations } : {}),
      execute: (input, client) => executeTool(tool.name, input, client),
    }));
    let provided = false;
    if (typeof modelContext.provideContext === "function") {
      try {
        modelContext.provideContext({ tools: wrappedTools });
        provided = true;
      } catch {
        // Fall through to registerTool or keep window.__connPanel fallback active.
      }
    }
    if (!provided && typeof modelContext.registerTool === "function") {
      registerController = new AbortController();
      for (const tool of wrappedTools) {
        try {
          modelContext.registerTool(tool, { signal: registerController.signal });
        } catch {
          // Keep window.__connPanel fallback active when WebMCP rejects registration.
        }
      }
    }
  }

  return () => {
    registerController?.abort();
  };
}
