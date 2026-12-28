// A comment typed on this Mac while another Mac moves the same tab: the page refuses to follow while
// it holds a draft, and tells Conn when it no longer does, so that Conn asks again.

import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, test } from "bun:test";
import { GlobalRegistrator } from "@happy-dom/global-registrator";
import type { Root } from "react-dom/client";

const DRAFT = "synthetic-draft-marker";
const BRIDGE = "http://127.0.0.1:4100";

interface Call {
  path: string;
  body: string;
}

let calls: Call[] = [];
/** Whether the panel service is too busy for the page's next reports. */
let busy = false;
let root: Root;
let unregistered: () => Promise<void>;

const detail = (number: number) => ({
  provider: "github",
  capabilities: {
    comment: true,
    edit: { changeRequest: true },
    reviewers: { request: false },
    labels: false,
    actions: [],
    mergeMethods: [],
    updateMethods: [],
    review: { inlineComment: false, reply: false, resolve: false, verdicts: [] },
  },
  viewerPermissions: { comment: true, actions: [], verdicts: [], updateMethods: [] },
  mergeCapabilities: { merge: false, squash: false, rebase: false },
  projectId: "app",
  projectTitle: "App",
  workspaceRoot: "",
  repository: "acme/app",
  number,
  title: `Change ${number}`,
  body: "",
  url: `https://github.com/acme/app/pull/${number}`,
  state: "open",
  isDraft: false,
  mergeability: "unknown",
  additions: 0,
  deletions: 0,
  changedFiles: 0,
  headBranch: "head",
  baseBranch: "main",
  createdAt: "2026-01-01T00:00:00Z",
  updatedAt: "2026-01-01T00:00:00Z",
  reviewers: [],
  labels: [],
  checks: [],
});
const entry = { ...detail(7), host: "github.com", viewerReviewRequested: false };
const activity = { comments: [], commits: [], reviewThreads: [], reactions: [] };

function answer(call: Call): unknown {
  if (call.path === "/conn/host-action") return { ok: true };
  if (call.path !== "/api/send") return { ok: true, result: {} };
  const url = new URL((JSON.parse(call.body) as { url: string }).url);
  const number = Number(url.pathname.split("/").at(5));
  const view = url.searchParams.get("view");
  const data = view === "detail" ? detail(number) : view === "activity" ? activity : null;
  return { status: 200, body: JSON.stringify({ data: { data, entry, entries: [entry], host: "github.com" } }) };
}

/** What the page told Conn, in order. */
const reports = () =>
  calls
    .filter((call) => call.path === "/conn/host-action")
    .map((call) => JSON.parse(call.body) as Record<string, unknown>);

const wait = (ms = 0) => new Promise((resolve) => setTimeout(resolve, ms));

async function find<T extends Element>(selector: string, text?: string): Promise<T> {
  for (let i = 0; i < 100; i += 1) {
    const found = [...document.querySelectorAll<T>(selector)].find(
      (element) => text === undefined || element.textContent?.startsWith(text),
    );
    if (found) return found;
    await wait(5);
  }
  throw new Error(`no ${selector} ${text ?? ""}: ${document.body.textContent}`);
}

/** Changes a field as typing, a native paste or a cut does. No key event says so. */
async function type(field: HTMLTextAreaElement | HTMLInputElement, value: string) {
  // React watches the element's own property; the prototype's setter is what a browser uses.
  const proto = Object.getPrototypeOf(field) as object;
  Object.getOwnPropertyDescriptor(proto, "value")?.set?.call(field, value);
  field.dispatchEvent(new Event("input", { bubbles: true }));
  await wait(20);
}

const tool = (name: string, args: Record<string, unknown> = {}) => {
  const page = (window as unknown as { __connPanel: { handleToolCall: Function } }).__connPanel;
  return page.handleToolCall(name, args) as Promise<unknown>;
};

/** Conn asks the page to follow its tab to a pull request, or to the inbox. */
const follow = (number: number | null) =>
  tool("follow_tab", {
    pullRequest: number && { projectId: "app", host: "github.com", repository: "acme/app", number },
  });

/** What the page shows: a pull request's number, or the inbox. */
async function shown(): Promise<number | null> {
  await wait(30);
  const label = document.querySelector(".pr-detail")?.getAttribute("aria-label");
  return label ? Number(label.split("#")[1]) : null;
}

const open = (number: number) =>
  tool("open_pull_request", {
    repository: "acme/app",
    number,
    projectSlug: "app",
    host: "github.com",
  });

async function commentField() {
  (await find<HTMLButtonElement>(".detail-tabs button", "Timeline")).click();
  return find<HTMLTextAreaElement>("textarea[aria-label=Comment]");
}

beforeAll(() => {
  GlobalRegistrator.register({ url: `${BRIDGE}/panel?bridge=${BRIDGE}&token=t&ownerKey=o` });
  unregistered = () => GlobalRegistrator.unregister();
  globalThis.fetch = (async (input: unknown, init?: { body?: string }) => {
    const call = { path: new URL(String(input)).pathname, body: init?.body ?? "" };
    if (call.path === "/conn/events") return new Response(null, { status: 404 });
    if (busy && call.path === "/conn/host-action") {
      return new Response(JSON.stringify({ error: "busy" }), { status: 503 });
    }
    calls.push(call);
    return new Response(JSON.stringify(answer(call)), { status: 200 });
  }) as typeof fetch;
});

afterAll(() => unregistered());

beforeEach(async () => {
  calls = [];
  document.body.innerHTML = '<div id="root"></div>';
  const { createRoot } = await import("react-dom/client");
  const { App } = await import("../src/App");
  root = createRoot(document.getElementById("root") as HTMLElement);
  root.render(<App />);
  await wait(20);
  await open(7);
});

afterEach(async () => {
  root.unmount();
  await wait();
});

const says = (unsent: boolean) => ({ action: "pullRequestDraft", unsent });

describe("a page follows its tab unless it holds a draft", () => {
  test("a comment stays through Back and another pull request, until it is removed or sent", async () => {
    const field = await commentField();
    for (const leave of ["remove", "send"]) {
      await type(field, DRAFT);
      expect(reports().at(-1)).toEqual(says(true));
      expect(await follow(null)).toEqual({ followed: false });
      expect(await follow(8)).toEqual({ followed: false });
      expect(await follow(7)).toEqual({ followed: true });
      expect(await shown()).toBe(7);
      expect(field.isConnected && field.value).toBe(DRAFT);
      if (leave === "remove") await type(field, "");
      else (await find<HTMLButtonElement>(".pr-composer button")).click();
      await wait(50);
      expect(reports().at(-1)).toEqual(says(false));
    }
    expect(JSON.stringify(reports())).not.toContain(DRAFT);
    expect(await follow(8)).toEqual({ followed: true });
    expect(await shown()).toBe(8);
    expect(await follow(null)).toEqual({ followed: true });
    expect(await shown()).toBeNull();
  });

  test("a tab closed elsewhere waits for a comment that Conn never heard of", async () => {
    const mayClose = () => tool("follow_tab", { closed: true });
    expect(await mayClose()).toEqual({ followed: true });
    const field = await commentField();
    busy = true;
    await type(field, DRAFT);
    busy = false;
    await type(field, `${DRAFT}, and more`);
    expect(reports()).toEqual([says(false)]);
    expect(await mayClose()).toEqual({ followed: false });
    expect(await shown()).toBe(7);
    expect(field.isConnected && field.value).toBe(`${DRAFT}, and more`);
    await type(field, "");
    expect(reports()).toEqual([says(false), says(false)]);
    expect(await mayClose()).toEqual({ followed: true });
    expect(await shown()).toBe(7);
    expect(JSON.stringify(reports())).not.toContain(DRAFT);
  });

  test("text pasted into or cut from the inbox search is no draft", async () => {
    await follow(null);
    for (const text of ["42", ""]) {
      const search = await find<HTMLInputElement>("input[type=search]");
      await type(search, text);
      expect(search.value).toBe(text);
      expect(await follow(8)).toEqual({ followed: true });
      expect(await shown()).toBe(8);
      expect(await follow(null)).toEqual({ followed: true });
      expect(await shown()).toBeNull();
    }
    expect(reports()).toEqual([says(false)]);
  });

  test("an edited title or description is a draft, an unchanged one is not", async () => {
    (await find<HTMLButtonElement>("button[aria-label='Pull request actions']")).click();
    (await find<HTMLButtonElement>("button[role=menuitem]", "Edit title")).click();
    const title = await find<HTMLInputElement>("input[aria-label='Pull request title']");
    expect(reports()).toEqual([says(false)]);
    await type(title, DRAFT);
    expect(await follow(8)).toEqual({ followed: false });
    title.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    await wait(20);
    expect(await follow(8)).toEqual({ followed: true });
  });

  test("a Conn that takes the page over is told what it holds", async () => {
    const page = (window as unknown as { __connPanel: { setContext: Function } }).__connPanel;
    const context = { ownerKey: "o", threadId: null, projectId: null, workspaceRoot: null };
    const field = await commentField();
    page.setContext(context);
    await type(field, DRAFT);
    page.setContext(context);
    await wait(20);
    expect(reports()).toEqual([says(false), says(false), says(true), says(true)]);
    expect(field.value).toBe(DRAFT);
  });

  test("the user's own way out is told before the draft it took along", async () => {
    await type(await commentField(), DRAFT);
    (await find<HTMLButtonElement>(".pr-detail-back")).click();
    await wait(20);
    const moved = { action: "openPullRequestsInbox" };
    expect(reports()).toEqual([says(false), says(true), moved, says(false)]);
  });

  test("agents do not see Conn's own call", async () => {
    const names: string[] = [];
    const nav = navigator as unknown as { modelContext?: unknown };
    nav.modelContext = {
      provideContext: ({ tools }: { tools: Array<{ name: string }> }) =>
        names.push(...tools.map((tool) => tool.name)),
    };
    const { bootstrapConnPanel } = await import("../src/bridge");
    const followTab = async () => ({ followed: true });
    const tools = () => [{ name: "open_inbox", execute: async () => null }] as never;
    bootstrapConnPanel({ onBridge: () => {}, onContext: () => {}, tools, followTab })();
    nav.modelContext = undefined;
    expect(names).toEqual(["open_inbox"]);
    expect(await follow(null)).toEqual({ followed: true });
  });
});
