// A comment typed on this Mac while another Mac moves the same tab: the page tells Conn that it holds
// a draft, and when it no longer does. Conn keeps the page in place meanwhile.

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
const activity = { comments: [], commits: [], reviewThreads: [], reactions: [] };

function answer(call: Call): unknown {
  if (call.path === "/conn/host-action") return { ok: true };
  if (call.path !== "/api/send") return { ok: true, result: {} };
  const url = new URL((JSON.parse(call.body) as { url: string }).url);
  const number = Number(url.pathname.split("/").at(4));
  const view = url.searchParams.get("view");
  const data = view === "detail" ? detail(number) : view === "activity" ? activity : null;
  return { status: 200, body: JSON.stringify({ data: { data, entries: [], host: "github.com" } }) };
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

async function type(field: HTMLTextAreaElement | HTMLInputElement, value: string) {
  field.dispatchEvent(new KeyboardEvent("keydown", { key: "a", bubbles: true }));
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

describe("a draft is told to Conn", () => {
  test("a comment, until it is removed or sent, and never its text", async () => {
    const field = await commentField();
    await type(field, DRAFT);
    expect(reports()).toEqual([{ action: "pullRequestDraft", unsent: true }]);
    await type(field, `${DRAFT} and more`);
    await wait(350);
    expect(reports()).toHaveLength(1);
    expect(field.value).toContain(DRAFT);

    await type(field, "");
    expect(reports().at(-1)).toEqual({ action: "pullRequestDraft", unsent: false });

    await type(field, DRAFT);
    expect(reports().at(-1)).toEqual({ action: "pullRequestDraft", unsent: true });
    expect(JSON.stringify(reports())).not.toContain(DRAFT);
    (await find<HTMLButtonElement>(".pr-composer button")).click();
    await wait(50);
    expect(reports().at(-1)).toEqual({ action: "pullRequestDraft", unsent: false });
  });

  test("a Conn that takes the page over is told of its draft", async () => {
    const page = (window as unknown as { __connPanel: { setContext: Function } }).__connPanel;
    const context = { ownerKey: "o", threadId: null, projectId: null, workspaceRoot: null };
    const field = await commentField();
    page.setContext(context);
    await wait(20);
    expect(reports()).toEqual([]);
    await type(field, DRAFT);
    page.setContext(context);
    await wait(20);
    const held = { action: "pullRequestDraft", unsent: true };
    expect(reports()).toEqual([held, held]);
    expect(field.value).toBe(DRAFT);
  });

  test("the user's own way out is told before the draft it took along", async () => {
    await type(await commentField(), DRAFT);
    (await find<HTMLButtonElement>(".pr-detail-back")).click();
    await wait(20);
    expect(reports()).toEqual([
      { action: "pullRequestDraft", unsent: true },
      { action: "openPullRequestsInbox" },
      { action: "pullRequestDraft", unsent: false },
    ]);
  });

  test("keys that drafted nothing do not hold the page", async () => {
    await commentField();
    document.body.dispatchEvent(new KeyboardEvent("keydown", { key: "j", bubbles: true }));
    await wait(350);
    expect(reports()).toEqual([{ action: "pullRequestDraft", unsent: false }]);
  });
});
