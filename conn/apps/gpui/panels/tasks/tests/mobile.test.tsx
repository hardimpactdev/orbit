// The iPhone host (slice 3L-5): the panel speaks to `window.webkit.messageHandlers.connPanel`
// without any loopback URL or token, bounds its requests to the host's eight, never adds a
// credential, reads the host's base64 replies and refusals, sends `openTaskAgent` in its
// `hostAction` envelope, and lays the board out one lane at a time on a narrow phone. The Mac
// loopback bridge, its SSE stream and the desktop lanes stay as they were.
import { afterEach, describe, expect, test } from "bun:test";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import {
  HostActionError,
  WEBKIT_MAX_IN_FLIGHT,
  decodeWebKitReply,
  detectWebKitHost,
  dispatchHostAction,
  orbitGatewaySend,
  sameHost,
  subscribeConnEvents,
  webKitReplyText,
} from "../src/bridge";
import { panelPlatform } from "../src/App";
import { Board, type BoardProps, boardLayout, singleLaneFor } from "../src/components/Board";
import { DEFAULT_BOARD_SETTINGS, tasksBoardLanes } from "../src/lib/board";
import { type OpenTaskAgentAction, openAgent } from "../src/lib/historyViewer";
import type { ConnPanelHost, ConnWebKitMessageHandler, TaskSummary } from "../src/types";

const URL_TASKS = "https://gateway.orbit/api/v1/tasks";

function b64(text: string): string {
  const bytes = new TextEncoder().encode(text);
  let binary = "";
  for (const byte of bytes) binary += String.fromCharCode(byte);
  return btoa(binary);
}

function reply(status: number, body: string, extra: Record<string, unknown> = {}) {
  return { status, statusText: "", headers: { "content-type": "application/json" }, bodyBase64: b64(body), truncated: false, ...extra };
}

/** A recording WebKit handler answering with `answer`. */
function handler(answer: (message: unknown) => unknown | Promise<unknown>) {
  const sent: unknown[] = [];
  const h: ConnWebKitMessageHandler = {
    postMessage: (message) => {
      sent.push(structuredClone(message));
      return Promise.resolve().then(() => answer(message));
    },
  };
  return { sent, host: { kind: "webkit", handler: h } as ConnPanelHost, h };
}

const realFetch = globalThis.fetch;
afterEach(() => {
  globalThis.fetch = realFetch;
});

describe("iPhone WebKit detection", () => {
  test("finds the connPanel handler and nothing else", () => {
    const h: ConnWebKitMessageHandler = { postMessage: () => null };
    expect(detectWebKitHost({ webkit: { messageHandlers: { connPanel: h } } })).toEqual({ kind: "webkit", handler: h });
    expect(detectWebKitHost({})).toBeNull();
    expect(detectWebKitHost({ webkit: { messageHandlers: {} } })).toBeNull();
    expect(detectWebKitHost(undefined)).toBeNull();
  });

  test("same host compares the handler or the loopback url and token", () => {
    const h: ConnWebKitMessageHandler = { postMessage: () => null };
    expect(sameHost({ kind: "webkit", handler: h }, { kind: "webkit", handler: h })).toBe(true);
    expect(sameHost({ kind: "webkit", handler: h }, { kind: "webkit", handler: { postMessage: () => null } })).toBe(false);
    expect(sameHost({ kind: "loopback", url: "http://127.0.0.1:1", token: "t" }, { kind: "loopback", url: "http://127.0.0.1:1", token: "t" })).toBe(true);
    expect(sameHost({ kind: "loopback", url: "http://127.0.0.1:1", token: "t" }, { kind: "webkit", handler: h })).toBe(false);
    expect(sameHost(null, { kind: "webkit", handler: h })).toBe(false);
  });

  test("an iPhone host lays out for mobile; the Mac and no host for desktop", () => {
    expect(panelPlatform({ kind: "webkit", handler: { postMessage: () => null } })).toBe("mobile");
    expect(panelPlatform({ kind: "loopback", url: "http://127.0.0.1:1", token: "" })).toBe("desktop");
    expect(panelPlatform(null)).toBe("desktop");
  });
});

describe("iPhone WebKit HTTP transport", () => {
  test("sends the host's request shape and never a credential", async () => {
    globalThis.fetch = (() => {
      throw new Error("the iPhone transport must not fetch");
    }) as unknown as typeof fetch;
    const { sent, host } = handler(() => reply(200, "{}"));
    await orbitGatewaySend(host, "GET", URL_TASKS);
    await orbitGatewaySend(host, "POST", `${URL_TASKS}/5/wake`, { request_id: "r1" });
    expect(sent[0]).toEqual({ method: "GET", url: URL_TASKS, headers: { Accept: "application/json" }, timeoutMs: 30_000 });
    expect(sent[1]).toEqual({
      method: "POST",
      url: `${URL_TASKS}/5/wake`,
      headers: { Accept: "application/json", "Content-Type": "application/json" },
      body: JSON.stringify({ request_id: "r1" }),
      timeoutMs: 30_000,
    });
    for (const message of sent) {
      const text = JSON.stringify(message).toLowerCase();
      for (const word of ["authorization", "bearer", "cookie", "token"]) expect([word, text.includes(word)]).toEqual([word, false]);
    }
  });

  test("decodes the base64 body, preferring the host's text", async () => {
    const fromBase64 = handler(() => reply(200, JSON.stringify({ tasks: [{ id: 1, title: "Ünïcode ✓" }] })));
    expect((await orbitGatewaySend(fromBase64.host, "GET", URL_TASKS)).body).toEqual({ tasks: [{ id: 1, title: "Ünïcode ✓" }] });
    const fromText = handler(() => reply(200, "not json", { text: '{"ok":1}' }));
    expect(await orbitGatewaySend(fromText.host, "GET", URL_TASKS)).toEqual({ status: 200, body: { ok: 1 }, error: null, code: null });
    const empty = handler(() => reply(204, ""));
    expect(await orbitGatewaySend(empty.host, "POST", URL_TASKS)).toEqual({ status: 204, body: null, error: null, code: null });
  });

  test("reads the Gateway's error envelope", async () => {
    const { host } = handler(() => reply(403, JSON.stringify({ error: { code: "peer.identity_unknown", message: "Who are you?" } })));
    expect(await orbitGatewaySend(host, "GET", URL_TASKS)).toEqual({
      status: 403,
      body: { error: { code: "peer.identity_unknown", message: "Who are you?" } },
      error: "Who are you?",
      code: "peer.identity_unknown",
    });
  });

  test("a truncated answer is an error, never a partial board", async () => {
    const { host } = handler(() => reply(200, '{"tasks":[{"id":1', { truncated: true }));
    const res = await orbitGatewaySend(host, "GET", URL_TASKS);
    expect(res.body).toBeNull();
    expect(res.error).toContain("too large");
  });

  test("a host refusal or unreadable reply reads as unavailable (status 0)", async () => {
    const refused = handler(() => {
      throw new Error("Too many Conn bridge requests are in flight.");
    });
    expect(await orbitGatewaySend(refused.host, "GET", URL_TASKS)).toEqual({
      status: 0,
      body: null,
      error: "Too many Conn bridge requests are in flight.",
      code: null,
    });
    const odd = handler(() => "nope");
    expect((await orbitGatewaySend(odd.host, "GET", URL_TASKS)).status).toBe(0);
    expect(decodeWebKitReply({ status: 200 })).toBeNull();
    expect(webKitReplyText({ status: 200, statusText: "", headers: {}, bodyBase64: "%%%", truncated: false })).toBeNull();
  });

  test("keeps at most eight requests in flight and sends the rest as earlier ones settle", async () => {
    let active = 0;
    let peak = 0;
    const release: Array<() => void> = [];
    const { host } = handler(
      () =>
        new Promise((done) => {
          active += 1;
          peak = Math.max(peak, active);
          release.push(() => {
            active -= 1;
            done(reply(200, "{}"));
          });
        }),
    );
    const all = Promise.all(Array.from({ length: 20 }, () => orbitGatewaySend(host, "GET", URL_TASKS)));
    for (let settled = 0; settled < 20; ) {
      await new Promise((r) => setTimeout(r, 0));
      expect(active).toBeLessThanOrEqual(WEBKIT_MAX_IN_FLIGHT);
      const batch = release.splice(0);
      settled += batch.length;
      for (const go of batch) go();
    }
    const results = await all;
    expect(peak).toBe(WEBKIT_MAX_IN_FLIGHT);
    expect(results.every((r) => r.status === 200 && r.error === null)).toBe(true);
  });

  test("the iPhone host has no event stream: it reports polling and opens nothing", () => {
    globalThis.fetch = (() => {
      throw new Error("no SSE on the iPhone");
    }) as unknown as typeof fetch;
    const { sent, host } = handler(() => null);
    const events: unknown[] = [];
    const stop = subscribeConnEvents(host, (e) => events.push(e));
    stop();
    expect(events).toEqual([{ event: "orbit.tasks.status", data: { status: "polling" } }]);
    expect(sent).toEqual([]);
  });
});

describe("iPhone host actions", () => {
  const action: OpenTaskAgentAction = {
    action: "openTaskAgent",
    environmentId: "env-1",
    threadId: "thread-9",
    taskId: 624,
    agentLabel: "Implementer",
    agentRole: "Codex · high",
  };

  test("openTaskAgent goes in its hostAction envelope with exactly the native fields", async () => {
    const { sent, host } = handler(() => ({ ok: true }));
    await dispatchHostAction(host, { ...action });
    expect(sent).toEqual([
      { hostAction: { action: "openTaskAgent", environmentId: "env-1", threadId: "thread-9", taskId: 624, agentLabel: "Implementer" } },
    ]);
  });

  test("a live agent opened from the detail dispatches once through the iPhone host", async () => {
    const { sent, host } = handler(() => ({ ok: true }));
    const task = {
      id: 624,
      agents: [{ id: 3, conn: { environment_id: "env-1", thread_id: "thread-9" }, instance: { state: "running" } }],
    } as unknown as Parameters<typeof openAgent>[0];
    const kind = await openAgent(task, 624, { agentId: 3, environmentId: "env-1", threadId: "thread-9", title: "Implementer", detail: "Codex" }, {
      dispatch: (a) => dispatchHostAction(host, { ...a }),
      showHistory: () => {
        throw new Error("a live agent opens natively");
      },
    });
    expect(kind).toBe("native");
    expect(sent).toHaveLength(1);
    expect((sent[0] as { hostAction: { threadId: string } }).hostAction.threadId).toBe("thread-9");
  });

  test("a refusal throws the host's code and message", async () => {
    const { host } = handler(() => ({ ok: false, error: { code: "thread.not_found", message: "That conversation is gone." } }));
    const err = await dispatchHostAction(host, { ...action }).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(HostActionError);
    expect((err as HostActionError).code).toBe("thread.not_found");
    expect((err as HostActionError).message).toBe("That conversation is gone.");
  });

  test("a rejected or unreadable reply throws too", async () => {
    const rejected = handler(() => {
      throw new Error("The Conn bridge was revoked for this document.");
    });
    expect(await dispatchHostAction(rejected.host, { ...action }).catch((e: Error) => e.message)).toBe(
      "The Conn bridge was revoked for this document.",
    );
    const odd = handler(() => ({ opened: true }));
    expect(await dispatchHostAction(odd.host, { ...action }).catch((e: unknown) => e)).toBeInstanceOf(HostActionError);
  });
});

describe("Mac loopback bridge (unchanged)", () => {
  test("sends through /api/send with the bridge token and streams /conn/events", async () => {
    const calls: Array<{ url: string; init: RequestInit }> = [];
    globalThis.fetch = (async (url: string, init: RequestInit) => {
      calls.push({ url, init });
      if (url.endsWith("/api/send")) return new Response(JSON.stringify({ status: 200, body: '{"tasks":[]}' }));
      return new Response(null, { status: 401 });
    }) as unknown as typeof fetch;
    const host: ConnPanelHost = { kind: "loopback", url: "http://127.0.0.1:4321", token: "loop-token" };
    expect(await orbitGatewaySend(host, "GET", URL_TASKS)).toEqual({ status: 200, body: { tasks: [] }, error: null, code: null });
    expect(calls[0].url).toBe("http://127.0.0.1:4321/api/send");
    expect((calls[0].init.headers as Record<string, string>).Authorization).toBe("Bearer loop-token");
    const stop = subscribeConnEvents(host, () => {});
    await new Promise((r) => setTimeout(r, 0));
    stop();
    expect(calls[1].url).toBe("http://127.0.0.1:4321/conn/events");
  });
});

function task(id: number, status: TaskSummary["status"], title = `Task ${id}`): TaskSummary {
  return { id, status, title, project: { id: 1, slug: "conn", name: "Conn" } };
}

const TASKS = [task(1, "todo", "Write docs"), task(2, "running", "Fix bug"), task(3, "completed", "Shipped")];

function boardProps(extra: Partial<BoardProps> = {}): BoardProps {
  return {
    tasks: TASKS,
    insights: null,
    query: "",
    settings: DEFAULT_BOARD_SETTINGS,
    settingsOpen: false,
    expandedInsight: null,
    nowMs: Date.parse("2026-12-19T00:00:00Z"),
    onQueryChange: () => {},
    onToggleSettings: () => {},
    onToggleLane: () => {},
    onToggleInsight: () => {},
    onSetPeriod: () => {},
    onExpandInsight: () => {},
    onOpenTask: () => {},
    onOpenPullRequest: () => {},
    ...extra,
  };
}

describe("mobile layout", () => {
  test("a phone held upright shows one lane; wide enough shows all; the desktop always lanes", () => {
    expect(boardLayout("mobile", 390, 4)).toBe("single");
    expect(boardLayout("mobile", 0, 4)).toBe("single");
    expect(boardLayout("mobile", 844, 4)).toBe("lanes");
    expect(boardLayout("mobile", 390, 1)).toBe("lanes");
    expect(boardLayout("desktop", 300, 4)).toBe("lanes");
    expect(boardLayout("desktop", 0, 4)).toBe("lanes");
  });

  test("the one-lane view keeps the picked lane, else In progress, else the first with tasks", () => {
    const lanes = tasksBoardLanes(TASKS, "", []);
    expect(singleLaneFor(lanes, null)?.id).toBe("in_progress");
    expect(singleLaneFor(lanes, "done")?.id).toBe("done");
    const noRunning = tasksBoardLanes([task(1, "todo")], "", []);
    expect(singleLaneFor(noRunning, null)?.id).toBe("todo");
    const hidden = tasksBoardLanes(TASKS, "", ["done"]);
    expect(singleLaneFor(hidden, "done")?.id).toBe("in_progress");
    expect(singleLaneFor([], null)).toBeNull();
  });

  test("the iPhone board renders a lane switcher, one full-width lane and touch-sized controls", () => {
    const html = renderToStaticMarkup(createElement(Board, boardProps({ platform: "mobile", onRefresh: () => {} })));
    expect(html).toContain('data-board-layout="single"');
    expect(html).toContain('role="tablist" aria-label="Lanes"');
    expect(html.match(/role="tab"/g)).toHaveLength(4);
    expect(html).toMatch(/id="lane-tab-in_progress"[^>]*aria-selected="true"/);
    expect(html.match(/bg-tasks-lane/g)).toHaveLength(1);
    expect(html).toContain("Fix bug");
    expect(html).not.toContain("Write docs");
    expect(html).not.toContain("min-width:192px");
    expect(html).toContain('aria-label="Refresh tasks"');
    expect(html).toContain("height:40px");
  });

  test("the desktop board is unchanged: four 192px lanes, no switcher, no refresh", () => {
    const html = renderToStaticMarkup(createElement(Board, boardProps()));
    expect(html).toContain('data-board-layout="lanes"');
    expect(html).not.toContain('aria-label="Lanes"');
    expect(html.match(/bg-tasks-lane/g)).toHaveLength(4);
    expect(html.match(/min-width:192px/g)).toHaveLength(4);
    expect(html).toContain("min-width:792px");
    expect(html).not.toContain("Refresh tasks");
    expect(html).toContain("height:32px");
  });
});
