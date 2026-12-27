// The iPhone WebKit transport (`window.webkit.messageHandlers.connPanel`, `3L-2`): every PR read
// and write goes through Hub `api.send`, Conn Server-only extras degrade, and the page never holds or
// sends a credential. The desktop loopback transport is checked alongside so it stays unchanged.
import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import { createElement } from "react";
import {
  bootstrapConnPanel,
  bridgeCapabilities,
  bridgeConfigsEqual,
  connPullRequestDiffPage,
  connRpc,
  decodeBase64Utf8,
  dispatchHostAction,
  hubListPullRequests,
  hubLookupPullRequest,
  hubPullRequestWrite,
  hubShowPullRequestView,
  orbitHubRequest,
  resolveHubProjectSlug,
  subscribeConnEvents,
  WEBKIT_MAX_CONCURRENT,
  webkitBridgeConfig,
  webkitRequestsInFlight,
  webkitSend,
} from "../src/bridge";
import { DetailView } from "../src/components/DetailView";
import type { ConnPanelBridgeConfig, WebKitPanelRequest } from "../src/types";
import { detailProps } from "./fixtures";

// ─── Harness ────────────────────────────────────────────────────────────────

type Responder = (request: WebKitPanelRequest) => unknown | Promise<unknown>;

interface Harness {
  posted: WebKitPanelRequest[];
  respond: Responder;
}

const g = globalThis as unknown as {
  window?: unknown;
  fetch: typeof fetch;
};
const realFetch = globalThis.fetch;
let harness: Harness;
let fetchCalls: Array<{ url: string; init?: RequestInit }>;
let opened: string[];

function encode(text: string): string {
  const bytes = new TextEncoder().encode(text);
  let binary = "";
  for (const b of bytes) binary += String.fromCharCode(b);
  return btoa(binary);
}

/** A reply as `PanelBridge.reply` builds it. `withText: false` sends only `bodyBase64`. */
function reply(
  status: number,
  body: unknown,
  opts: { withText?: boolean; truncated?: boolean } = {},
): Record<string, unknown> {
  const text = typeof body === "string" ? body : JSON.stringify(body);
  return {
    status,
    statusText: status === 200 ? "OK" : "Error",
    headers: { "content-type": "application/json" },
    bodyBase64: encode(text),
    ...(opts.withText === false ? {} : { text }),
    truncated: opts.truncated ?? false,
  };
}

function installWebKit(search = ""): void {
  harness = { posted: [], respond: () => reply(200, { data: {} }) };
  opened = [];
  g.window = {
    location: { search, origin: "https://pull-request-panel.test" },
    webkit: {
      messageHandlers: {
        connPanel: {
          postMessage: (message: WebKitPanelRequest) => {
            harness.posted.push(message);
            return Promise.resolve().then(() => harness.respond(message));
          },
        },
      },
    },
    open: (url: string) => {
      opened.push(url);
      return null;
    },
  };
}

const WEBKIT: ConnPanelBridgeConfig = webkitBridgeConfig();
const LOOPBACK: ConnPanelBridgeConfig = { url: "http://127.0.0.1:4100", token: "conn-server-secret" };

beforeEach(() => {
  installWebKit();
  fetchCalls = [];
  g.fetch = ((url: string, init?: RequestInit) => {
    fetchCalls.push({ url, init });
    return Promise.reject(new Error("fetch must not run on the iPhone transport"));
  }) as unknown as typeof fetch;
});

afterEach(() => {
  delete g.window;
  g.fetch = realFetch;
});

const ENTRY = {
  projectId: "proj-1",
  projectSlug: "hauzer",
  repository: "hardimpactdev/hauzer",
  number: 140,
  title: "Add price changes",
  state: "open",
  isDraft: false,
};

function pathOf(request: WebKitPanelRequest): string {
  return new URL(request.url).pathname;
}

// ─── Transport ──────────────────────────────────────────────────────────────

describe("iPhone WebKit transport detection", () => {
  test("bootstrap selects the connPanel handler with no URL or token when no loopback bridge is given", () => {
    const bridges: ConnPanelBridgeConfig[] = [];
    const stop = bootstrapConnPanel({
      onBridge: (b) => bridges.push(b),
      onContext: () => {},
      tools: () => [],
    });
    stop();
    expect(bridges).toEqual([{ url: "", token: "", transport: "webkit" }]);
    expect(bridgeCapabilities(bridges[0])).toEqual({
      transport: "webkit",
      connServerRpc: false,
      hostActions: false,
      liveEvents: false,
    });
  });

  test("bootstrap keeps the desktop loopback bridge when the host passes one", () => {
    installWebKit("?bridge=http%3A%2F%2F127.0.0.1%3A4100&token=t0k");
    const bridges: ConnPanelBridgeConfig[] = [];
    bootstrapConnPanel({ onBridge: (b) => bridges.push(b), onContext: () => {}, tools: () => [] })();
    expect(bridges).toEqual([{ url: "http://127.0.0.1:4100", token: "t0k" }]);
    expect(bridgeCapabilities(bridges[0]).connServerRpc).toBe(true);
  });

  test("bridge configs compare by transport as well as URL and token", () => {
    expect(bridgeConfigsEqual(WEBKIT, webkitBridgeConfig())).toBe(true);
    expect(bridgeConfigsEqual({ url: "", token: "" }, WEBKIT)).toBe(false);
    expect(bridgeConfigsEqual(null, WEBKIT)).toBe(false);
  });
});

describe("Hub reads over the iPhone handler", () => {
  test("inbox list goes to GET /api/v1/pull-requests with its filters", async () => {
    harness.respond = () =>
      reply(200, { data: { entries: [ENTRY], nextCursor: null, observedAt: 1 } });
    const res = await hubListPullRequests(WEBKIT, { state: "open", q: "price", limit: 50 });
    expect(res.entries[0].provider).toBe("github");
    expect(res.entries[0].mergeability).toBe("unknown");
    const [req] = harness.posted;
    expect(req.method).toBe("GET");
    expect(pathOf(req)).toBe("/api/v1/pull-requests");
    expect(new URL(req.url).origin).toBe("https://gateway.orbit");
    expect(new URL(req.url).searchParams.get("state")).toBe("open");
    expect(new URL(req.url).searchParams.get("q")).toBe("price");
    expect(fetchCalls).toHaveLength(0);
  });

  test("lookup goes to GET /api/v1/pull-requests/lookup and resolves the project slug", async () => {
    harness.respond = () => reply(200, { data: { entry: ENTRY } });
    const entry = await hubLookupPullRequest(WEBKIT, "hardimpactdev/hauzer", 140, "github.com");
    expect(entry.projectSlug).toBe("hauzer");
    const url = new URL(harness.posted[0].url);
    expect(url.pathname).toBe("/api/v1/pull-requests/lookup");
    expect(url.searchParams.get("repository")).toBe("hardimpactdev/hauzer");
    expect(url.searchParams.get("number")).toBe("140");
    expect(url.searchParams.get("host")).toBe("github.com");

    const slug = await resolveHubProjectSlug(WEBKIT, {
      projectId: "",
      repository: "hardimpactdev/hauzer",
      number: 140,
    });
    expect(slug).toBe("hauzer");
  });

  test("detail with checks, and activity for the timeline, go to GET /api/v1/pull-requests/{project}/{number}", async () => {
    harness.respond = (req) => {
      const view = new URL(req.url).searchParams.get("view");
      if (view === "detail") {
        return reply(200, {
          data: {
            data: {
              number: 140,
              title: "Add price changes",
              checks: [{ name: "Unit tests", status: "failure" }],
            },
          },
        });
      }
      return reply(200, {
        data: { data: { comments: [{ id: "c1", body: "Looks good" }], reviewThreads: [] } },
      });
    };
    const detail = await hubShowPullRequestView<{ checks: Array<{ status: string }> }>(
      WEBKIT,
      "hauzer",
      140,
      "detail",
    );
    expect(detail.data.checks[0].status).toBe("failure");
    const activity = await hubShowPullRequestView<{ comments: Array<{ body: string }> }>(
      WEBKIT,
      "hauzer",
      140,
      "activity",
    );
    expect(activity.data.comments[0].body).toBe("Looks good");
    expect(harness.posted.map(pathOf)).toEqual([
      "/api/v1/pull-requests/hauzer/140",
      "/api/v1/pull-requests/hauzer/140",
    ]);
    expect(harness.posted.map((r) => new URL(r.url).searchParams.get("view"))).toEqual([
      "detail",
      "activity",
    ]);
  });

  test("diff pages stay on the Hub view, not Conn Server's /conn/pull-requests/diff", async () => {
    harness.respond = () =>
      reply(200, { data: { data: { patch: "", truncated: false, nextCursor: null } } });
    await hubShowPullRequestView(WEBKIT, "hauzer", 140, "diff", { cursor: "c2" });
    expect(new URL(harness.posted[0].url).searchParams.get("cursor")).toBe("c2");
    await expect(
      connPullRequestDiffPage(WEBKIT, { projectId: "p", repository: "o/r", number: 1 }),
    ).rejects.toMatchObject({ kind: "unsupported" });
    expect(fetchCalls).toHaveLength(0);
  });

  test("review writes POST JSON to the Hub write route", async () => {
    harness.respond = () => reply(200, { data: { ok: true } });
    await hubPullRequestWrite(WEBKIT, "hauzer", 140, "comment", { body: "Thanks" });
    const [req] = harness.posted;
    expect(req.method).toBe("POST");
    expect(pathOf(req)).toBe("/api/v1/pull-requests/hauzer/140/comment");
    expect(req.headers?.["Content-Type"]).toBe("application/json");
    expect(JSON.parse(req.body ?? "")).toEqual({ body: "Thanks" });
  });
});

describe("iPhone reply decoding", () => {
  test("decodes a UTF-8 bodyBase64 when the handler sends no text", async () => {
    harness.respond = () =>
      reply(200, { data: { entry: { ...ENTRY, title: "Café ✓ 価格" } } }, { withText: false });
    const entry = await hubLookupPullRequest(WEBKIT, "hardimpactdev/hauzer", 140);
    expect(entry.title).toBe("Café ✓ 価格");
    expect(decodeBase64Utf8(encode("naïve"))).toBe("naïve");
  });

  test("a truncated reply is an error, not a partial PR", async () => {
    harness.respond = () => reply(200, '{"data":{"entries":[', { truncated: true });
    await expect(hubListPullRequests(WEBKIT)).rejects.toThrow(/too large/);
  });

  test("an unreadable reply or invalid base64 is an error", async () => {
    harness.respond = () => "nope";
    await expect(hubListPullRequests(WEBKIT)).rejects.toThrow(/unreadable reply/);
    harness.respond = () => ({ status: 200, bodyBase64: "%%%", truncated: false, headers: {} });
    await expect(hubListPullRequests(WEBKIT)).rejects.toThrow(/not base64/);
  });

  test("a Hub error status surfaces the Hub's message", async () => {
    harness.respond = () =>
      reply(404, { error: { code: "not_found", message: "Pull request not found" } });
    await expect(hubShowPullRequestView(WEBKIT, "hauzer", 9, "detail")).rejects.toThrow(
      "Pull request not found",
    );
  });
});

describe("denied and stale iPhone requests", () => {
  test("a refused request (foreign origin, Hub credential endpoint) rejects with the native message", async () => {
    harness.respond = () => {
      throw "This page is not at its panel's registered origin.";
    };
    await expect(hubListPullRequests(WEBKIT)).rejects.toThrow(
      "This page is not at its panel's registered origin.",
    );
    expect(webkitRequestsInFlight()).toBe(0);
  });

  test("a reply dropped after the grant was revoked rejects and frees its slot", async () => {
    harness.respond = () => Promise.reject(new Error("The Conn bridge was revoked for this document."));
    await expect(hubLookupPullRequest(WEBKIT, "o/r", 1)).rejects.toMatchObject({
      kind: "connection",
      message: "The Conn bridge was revoked for this document.",
    });
    expect(webkitRequestsInFlight()).toBe(0);
  });

  test("a missing handler is a no_connection error", async () => {
    delete (g.window as { webkit?: unknown }).webkit;
    await expect(webkitSend({ method: "GET", url: "https://gateway.orbit/api/v1/pull-requests" }))
      .rejects.toMatchObject({ kind: "no_connection" });
  });
});

describe("iPhone concurrency and credentials", () => {
  test(`at most ${WEBKIT_MAX_CONCURRENT} requests are in flight; the rest queue and all complete`, async () => {
    expect(WEBKIT_MAX_CONCURRENT).toBe(8);
    let active = 0;
    let peak = 0;
    const releases: Array<() => void> = [];
    harness.respond = () => {
      active += 1;
      peak = Math.max(peak, active);
      return new Promise((resolve) => {
        releases.push(() => {
          active -= 1;
          resolve(reply(200, { data: { entry: ENTRY } }));
        });
      });
    };
    const all = Array.from({ length: 20 }, (_, i) => hubLookupPullRequest(WEBKIT, "o/r", i + 1));
    await Bun.sleep(0);
    expect(harness.posted).toHaveLength(8);
    expect(webkitRequestsInFlight()).toBe(8);
    while (harness.posted.length < 20 || releases.length > 0) {
      const next = releases.shift();
      if (next) next();
      await Bun.sleep(0);
    }
    const results = await Promise.all(all);
    expect(results).toHaveLength(20);
    expect(peak).toBeLessThanOrEqual(8);
    expect(webkitRequestsInFlight()).toBe(0);
  });

  test("requests carry no credential: no Authorization, cookie or token, only the bridge fields", async () => {
    harness.respond = () => reply(200, { data: { ok: true } });
    await hubListPullRequests(WEBKIT, { state: "all" });
    await hubPullRequestWrite(WEBKIT, "hauzer", 140, "comment", { body: "Thanks" });
    for (const req of harness.posted) {
      expect(Object.keys(req).every((k) => ["method", "url", "headers", "body", "bodyBase64", "timeoutMs"].includes(k))).toBe(true);
      const headerNames = Object.keys(req.headers ?? {}).map((h) => h.toLowerCase());
      expect(headerNames.some((h) => ["authorization", "cookie", "proxy-authorization", "x-api-key"].includes(h))).toBe(false);
      expect(req.url).not.toMatch(/token|access_token|auth=/i);
      expect(JSON.stringify(req)).not.toMatch(/Bearer|conn-server-secret/);
      expect(typeof req.timeoutMs).toBe("number");
    }
  });
});

// ─── Conn Server-only extras ────────────────────────────────────────────────────

describe("Conn Server-only extras degrade on iPhone", () => {
  test("Conn Server RPC (thread context, reviewers, labels, viewed files) rejects as unsupported without a request", async () => {
    for (const method of [
      "orchestration.getThreadProjection",
      "pullRequests.reviewerCandidates",
      "pullRequests.setLabels",
      "pullRequests.setFilesViewed",
    ]) {
      await expect(connRpc(WEBKIT, method, {})).rejects.toMatchObject({ kind: "unsupported" });
    }
    expect(fetchCalls).toHaveLength(0);
    expect(harness.posted).toHaveLength(0);
  });

  test("no Conn Server SSE stream is opened", () => {
    const stop = subscribeConnEvents(WEBKIT, () => {});
    stop();
    expect(fetchCalls).toHaveLength(0);
  });

  test("open-in-browser falls back to window.open; sending a prompt is unsupported", async () => {
    await dispatchHostAction(WEBKIT, { action: "openExternal", url: "https://github.com/o/r/pull/1" });
    expect(opened).toEqual(["https://github.com/o/r/pull/1"]);
    await expect(dispatchHostAction(WEBKIT, { action: "sendPrompt", prompt: "fix" })).rejects.toMatchObject({
      kind: "unsupported",
    });
    expect(fetchCalls).toHaveLength(0);
  });

  test("DetailView hides reviewer and label pickers, viewed toggles and prompt actions without Conn Server", () => {
    const render = (extras: boolean, tab: "description" | "checks" | "timeline" | "code") =>
      renderToStaticMarkup(
        createElement(DetailView, detailProps(tab, { connServerExtras: extras, canSendPrompt: extras })),
      );
    const desktop = render(true, "description");
    expect(desktop).toContain('aria-label="Edit labels"');
    expect(desktop).toContain('aria-label="Request reviewers"');
    const mobile = render(false, "description");
    expect(mobile).not.toContain('aria-label="Edit labels"');
    expect(mobile).not.toContain('aria-label="Request reviewers"');
    // Labels themselves still show.
    expect(mobile).toContain("expenses");

    expect(render(true, "checks")).toContain("Fix failing checks");
    expect(render(false, "checks")).not.toContain("Fix failing checks");
    expect(render(false, "checks")).toContain("Unit tests");

    expect(render(true, "timeline")).toContain("Fix comments");
    expect(render(false, "timeline")).not.toContain("Fix comments");

    expect(render(true, "code")).toContain("Viewed");
    const mobileCode = render(false, "code");
    expect(mobileCode).not.toMatch(/type="checkbox"/);
    // The Code tab keeps the changed-file list; code review itself opens natively (6F-6).
    expect(mobileCode).toContain("changed file");
    expect(mobileCode).toContain("src/price.ts");
  });
});

// ─── Desktop regression ─────────────────────────────────────────────────────

describe("desktop loopback transport is unchanged", () => {
  test("Hub requests still go through Conn Server /api/send with the loopback bearer token", async () => {
    delete g.window;
    g.fetch = ((url: string, init?: RequestInit) => {
      fetchCalls.push({ url, init });
      return Promise.resolve(
        new Response(JSON.stringify({ status: 200, body: JSON.stringify({ data: { entry: ENTRY } }) })),
      );
    }) as unknown as typeof fetch;
    const entry = await hubLookupPullRequest(LOOPBACK, "hardimpactdev/hauzer", 140);
    expect(entry.projectSlug).toBe("hauzer");
    expect(fetchCalls[0].url).toBe("http://127.0.0.1:4100/api/send");
    const headers = fetchCalls[0].init?.headers as Record<string, string>;
    expect(headers.Authorization).toBe("Bearer conn-server-secret");
    const sent = JSON.parse(String(fetchCalls[0].init?.body));
    expect(sent.method).toBe("GET");
    expect(sent.url).toBe(
      "https://gateway.orbit/api/v1/pull-requests/lookup?repository=hardimpactdev%2Fhauzer&number=140",
    );
  });

  // The host resolves the settings (`hub_origin_from` in conn-orbit, `ORBIT_HUB_URL` first) and
  // names the result with the bridge, in the page's address and in `setBridge`.
  test.each([
    ["both settings", "https://hub.example.com"],
    ["only the legacy setting", "http://10.44.0.1:8080"],
    ["neither setting", undefined],
  ])("reads and writes are relayed to the Hub of %s", async (_, hubUrl) => {
    const expected = hubUrl ?? "https://gateway.orbit";
    const query = new URLSearchParams({ bridge: LOOPBACK.url, token: LOOPBACK.token });
    if (hubUrl) query.set("bridge_hub", hubUrl);
    installWebKit(`?${query}`);
    const bridges: ConnPanelBridgeConfig[] = [];
    bootstrapConnPanel({ onBridge: (b) => bridges.push(b), onContext: () => {}, tools: () => [] })();
    const page = g.window as { __connPanel: { setBridge(bridge: ConnPanelBridgeConfig): void } };
    page.__connPanel.setBridge({ ...LOOPBACK, ...(hubUrl ? { hubUrl } : {}) });
    expect(bridges).toHaveLength(2);
    expect(bridgeConfigsEqual(bridges[0], bridges[1])).toBe(true);

    g.fetch = ((url: string, init?: RequestInit) => {
      fetchCalls.push({ url, init });
      return Promise.resolve(new Response(JSON.stringify({ status: 200, body: '{"data":{}}' })));
    }) as unknown as typeof fetch;
    for (const bridge of bridges) {
      await orbitHubRequest(bridge, "GET", "/api/v1/pull-requests?state=open");
      await orbitHubRequest(bridge, "POST", "/api/v1/pull-requests/refresh", {});
    }
    expect(fetchCalls.map((c) => c.url)).toEqual(Array(4).fill("http://127.0.0.1:4100/api/send"));
    expect(fetchCalls.map((c) => JSON.parse(String(c.init?.body)).url)).toEqual(
      bridges.flatMap(() => [
        `${expected}/api/v1/pull-requests?state=open`,
        `${expected}/api/v1/pull-requests/refresh`,
      ]),
    );
  });

  test("a malformed Hub address is dropped and a changed one is a new bridge", () => {
    const bridges: ConnPanelBridgeConfig[] = [];
    bootstrapConnPanel({ onBridge: (b) => bridges.push(b), onContext: () => {}, tools: () => [] })();
    const page = g.window as { __connPanel: { setBridge(bridge: ConnPanelBridgeConfig): void } };
    for (const hubUrl of ["javascript:alert(1)", "https://user:pw@hub.example.com", "hub"]) {
      page.__connPanel.setBridge({ ...LOOPBACK, hubUrl });
      expect(bridges.at(-1)).toEqual(LOOPBACK);
    }
    expect(bridgeConfigsEqual(LOOPBACK, { ...LOOPBACK, hubUrl: "https://hub.example.com" })).toBe(false);
  });

  test("Conn Server RPC and host actions still reach /conn/rpc and /conn/host-action", async () => {
    g.fetch = ((url: string, init?: RequestInit) => {
      fetchCalls.push({ url, init });
      return Promise.resolve(new Response(JSON.stringify({ ok: true, result: { candidates: [] } })));
    }) as unknown as typeof fetch;
    const res = await connRpc<{ candidates: unknown[] }>(LOOPBACK, "pullRequests.labelCandidates", {});
    expect(res.candidates).toEqual([]);
    await dispatchHostAction(LOOPBACK, { action: "sendPrompt", prompt: "fix" });
    expect(fetchCalls.map((c) => c.url)).toEqual([
      "http://127.0.0.1:4100/conn/rpc",
      "http://127.0.0.1:4100/conn/host-action",
    ]);
    expect(harness.posted).toHaveLength(0);
    expect(bridgeCapabilities(LOOPBACK)).toEqual({
      transport: "loopback",
      connServerRpc: true,
      hostActions: true,
      liveEvents: true,
    });
  });

  test("orbitHubRequest surfaces Conn Server bridge failures as before", async () => {
    g.fetch = (() => Promise.resolve(new Response("", { status: 502 }))) as unknown as typeof fetch;
    await expect(orbitHubRequest(LOOPBACK, "GET", "/api/v1/pull-requests")).rejects.toThrow(
      "Orbit bridge error (502)",
    );
  });
});
