import { afterEach, beforeEach, describe, expect, test } from "bun:test";

import { bootstrapConnPanel, handleToolCall } from "../src/bridge";
import { formRows } from "../src/lib/requestBody";
import { createDraft, DEFAULT_OWNER_KEY, useApiPanelStore } from "../src/store/apiStore";
import type { ApiRequestPayload, ApiResponsePayload } from "../src/types";

const originalFetch = globalThis.fetch;

function resetStore() {
  const initial = createDraft();
  useApiPanelStore.setState({
    activeOwnerKey: DEFAULT_OWNER_KEY,
    context: { ownerKey: DEFAULT_OWNER_KEY },
    bridge: null,
    byOwner: {
      [DEFAULT_OWNER_KEY]: {
        tabs: [initial],
        activeTabId: initial.id,
      },
    },
    results: {},
  });
}

describe("window.__connPanel.handleToolCall", () => {
  beforeEach(() => {
    resetStore();
  });

  afterEach(() => {
    globalThis.fetch = originalFetch;
    if ("window" in globalThis) {
      delete (globalThis as { window?: unknown }).window;
    }
  });

  test("api_request populates Zustand draft, sends through bridge, stores response, and resolves result", async () => {
    useApiPanelStore.getState().setContext({
      ownerKey: "env-1:thread-7",
      threadId: "thread-7",
      projectId: "proj-1",
    });
    useApiPanelStore.getState().setBridge({
      url: "http://127.0.0.1:49999",
      token: "secret-bridge-token",
    });

    const bridgeResponse: ApiResponsePayload = {
      error: null,
      status: 201,
      statusText: "Created",
      url: "https://api.example.test/v1/items?active=1",
      headers: [{ name: "content-type", value: "application/json" }],
      body: JSON.stringify({ id: 42, ok: true }),
      bodyEncoding: "text",
      size: 19,
      truncated: false,
      durationMs: 12.5,
    };

    let capturedUrl = "";
    let capturedAuth = "";
    let capturedPayload: ApiRequestPayload | null = null;

    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      capturedUrl = String(input);
      const headers = new Headers(init?.headers);
      capturedAuth = headers.get("authorization") ?? "";
      capturedPayload = JSON.parse(String(init?.body ?? "{}")) as ApiRequestPayload;
      return new Response(JSON.stringify(bridgeResponse), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    }) as typeof fetch;

    const result = await handleToolCall("api_request", {
      method: "post",
      url: "https://api.example.test/v1/items?active=1",
      headers: { "X-Agent": "conn" },
      body: '{"name":"widget"}',
      bodyMode: "json",
    });

    expect(capturedUrl).toBe("http://127.0.0.1:49999/api/send");
    expect(capturedAuth).toBe("Bearer secret-bridge-token");
    expect(capturedPayload).toEqual({
      method: "POST",
      url: "https://api.example.test/v1/items?active=1",
      headers: [
        { name: "X-Agent", value: "conn" },
        { name: "Content-Type", value: "application/json" },
      ],
      body: '{"name":"widget"}',
    });

    expect(result).toEqual({
      status: 201,
      statusText: "Created",
      url: "https://api.example.test/v1/items?active=1",
      headers: [{ name: "content-type", value: "application/json" }],
      body: JSON.stringify({ id: 42, ok: true }),
      durationMs: 12.5,
      size: 19,
      error: null,
    });

    const state = useApiPanelStore.getState();
    const bucket = state.byOwner["env-1:thread-7"];
    expect(bucket).toBeDefined();
    const activeTab = bucket.tabs.find((tab) => tab.id === bucket.activeTabId);
    expect(activeTab).toBeDefined();
    expect(activeTab?.method).toBe("POST");
    expect(activeTab?.url).toBe("https://api.example.test/v1/items?active=1");
    expect(activeTab?.params.map((p) => [p.name, p.value])).toEqual([["active", "1"]]);
    expect(activeTab?.body).toBe('{"name":"widget"}');
    expect(activeTab?.bodyMode).toBe("json");

    const storedResult = state.results[activeTab!.id];
    expect(storedResult?.sending).toBe(false);
    expect(storedResult?.via).toBe("bridge");
    expect(storedResult?.response?.status).toBe(201);
    expect(storedResult?.response?.body).toBe(JSON.stringify({ id: 42, ok: true }));
  });

  test("api_request with send: false only populates the draft without fetching", async () => {
    let fetchCalled = false;
    globalThis.fetch = (async () => {
      fetchCalled = true;
      return new Response("", { status: 200 });
    }) as typeof fetch;

    const result = await handleToolCall("api_request", {
      method: "PUT",
      url: "https://api.example.test/v1/profile",
      body: '{"name":"Nick"}',
      send: false,
    });

    expect(fetchCalled).toBe(false);
    expect(result).toEqual({
      populated: true,
      url: "https://api.example.test/v1/profile",
      method: "PUT",
    });

    const state = useApiPanelStore.getState();
    const bucket = state.byOwner[DEFAULT_OWNER_KEY];
    const activeTab = bucket.tabs.find((tab) => tab.id === bucket.activeTabId);
    expect(activeTab?.method).toBe("PUT");
    expect(activeTab?.url).toBe("https://api.example.test/v1/profile");
    expect(activeTab?.body).toBe('{"name":"Nick"}');
  });

  test("rejects unknown tools and registers on window.__connPanel via bootstrapConnPanel", async () => {
    await expect(handleToolCall("not_a_tool", {})).rejects.toThrow("Unknown tool: not_a_tool");

    (globalThis as { window?: unknown }).window = {
      location: { search: "?bridge=http://127.0.0.1:41234&token=abc" },
    };
    bootstrapConnPanel();

    expect(typeof window.__connPanel?.handleToolCall).toBe("function");
    const populated = await window.__connPanel!.handleToolCall("api_request", {
      url: "https://example.test/ping",
      send: false,
    });
    expect(populated).toEqual({
      populated: true,
      url: "https://example.test/ping",
      method: "GET",
    });
  });
  test("a cold embedded tool prepares the first host owner's visible draft", async () => {
    (globalThis as { window?: unknown }).window = {
      location: {
        pathname: "/panels/api-addon/dist/index.html",
        search: "?bridge=http://127.0.0.1:41234",
      },
    };
    bootstrapConnPanel();
    const host = window.__connPanel!;
    const url = "https://example.test/items";
    const pending = host.handleToolCall("api_request", { url, send: false });
    host.setContext({ ownerKey: "env:thread" });
    await pending;
    const state = useApiPanelStore.getState();
    const owner = state.byOwner[state.activeOwnerKey];
    expect(owner.tabs.find((tab) => tab.id === owner.activeTabId)?.url).toBe(url);
    expect(state.byOwner[DEFAULT_OWNER_KEY].tabs[0]?.url).toBe("");
  });

  /** Every send waits for its own `answer`, which arrives as the body. */
  function heldSends() {
    const held: Array<(body: string) => void> = [];
    globalThis.fetch = (async () => {
      const body = await new Promise<string>((resolve) => held.push(resolve));
      const response: ApiResponsePayload = {
        error: null,
        status: 200,
        statusText: "OK",
        url: "",
        headers: [],
        body,
        bodyEncoding: "text",
        size: body.length,
        truncated: false,
        durationMs: 1,
      };
      return new Response(JSON.stringify(response));
    }) as typeof fetch;
    useApiPanelStore.getState().setBridge({ url: "http://127.0.0.1:49999", token: "t" });
    return { answer: (index: number, body: string) => held[index]!(body) };
  }
  const activeId = () => useApiPanelStore.getState().byOwner[DEFAULT_OWNER_KEY].activeTabId!;
  const shownBody = (id: string) => useApiPanelStore.getState().results[id]?.response?.body;

  test("answers in any order stay with their own request", async () => {
    const sends = heldSends();
    const store = useApiPanelStore.getState();
    const first = activeId();
    const one = handleToolCall("api_request", { url: "https://a.test/1" });
    store.addTab(DEFAULT_OWNER_KEY);
    const second = activeId();
    expect(second).not.toBe(first);
    expect(useApiPanelStore.getState().results[second]).toBeUndefined();
    const two = handleToolCall("api_request", { url: "https://a.test/2" });
    sends.answer(1, "two");
    await two;
    expect([shownBody(first), shownBody(second)]).toEqual([undefined, "two"]);
    store.selectTab(DEFAULT_OWNER_KEY, first);
    sends.answer(0, "one");
    await one;
    expect([shownBody(first), shownBody(second)]).toEqual(["one", "two"]);
    expect(useApiPanelStore.getState().byOwner[DEFAULT_OWNER_KEY].tabs.map((t) => t.url)).toEqual([
      "https://a.test/1",
      "https://a.test/2",
    ]);
  });

  test("a late answer never replaces that of a newer send, nor returns to a deleted request", async () => {
    const sends = heldSends();
    const id = activeId();
    const old = handleToolCall("api_request", { url: "https://a.test/old" });
    const newer = handleToolCall("api_request", { url: "https://a.test/new" });
    sends.answer(1, "new");
    await newer;
    sends.answer(0, "old");
    // The agent still gets the answer to its own call.
    expect(await old).toMatchObject({ body: "old" });
    expect(shownBody(id)).toBe("new");
    expect(useApiPanelStore.getState().results[id].sending).toBe(false);

    const last = handleToolCall("api_request", { url: "https://a.test/gone" });
    useApiPanelStore.getState().closeTab(DEFAULT_OWNER_KEY, id);
    sends.answer(2, "gone");
    await last;
    expect(useApiPanelStore.getState().results).toEqual({});
  });

  test("an agent's draft replaces the rows of the form before it", async () => {
    const store = useApiPanelStore.getState();
    store.updateTab(DEFAULT_OWNER_KEY, activeId(), {
      bodyMode: "form",
      body: "a=1",
      form: [{ id: "off", name: "b", value: "2", enabled: false }],
    });
    await handleToolCall("api_request", {
      method: "POST",
      url: "https://a.test/form",
      body: "team=R%26D",
      bodyMode: "form",
      send: false,
    });
    const draft = useApiPanelStore.getState().byOwner[DEFAULT_OWNER_KEY].tabs[0]!;
    expect(formRows(draft).map((row) => [row.name, row.value])).toEqual([["team", "R&D"]]);
  });
});
