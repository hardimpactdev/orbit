// The native Code handoff (`openPullRequestCode`, 6F-6). Each host's strict parser refuses
// unknown keys, so each payload is checked byte for byte against a fixture: Mac against
// `HostPanelAction::OpenPullRequestCode` (`web_host_bridge.rs`, `pull_request_code_body`), iPhone
// against `PullRequestCodeHandoff.swift` (`keys`). The action is offered only to a host that
// declared it, and the web review editors it replaces are gone.
import { afterEach, describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { DetailView } from "./components/DetailView";
import {
  CodeHandoffError,
  canHandOff,
  codeHandoffHost,
  IPHONE_UNSUPPORTED_MESSAGE,
  iphoneOpenPullRequestCode,
  macOpenPullRequestCode,
  openPullRequestCode,
  type PageEnvironment,
  type PullRequestCodeIdentity,
  type PullRequestCodePosition,
} from "./handoff";
import type { ConnPanelBridgeConfig, WebKitMessageHandler } from "./types";
import { detailProps } from "../tests/fixtures";

const BASE = "a".repeat(40);
const HEAD = "b".repeat(64);

const IDENTITY: PullRequestCodeIdentity = {
  projectId: "proj-1",
  host: "github.com",
  expectedAccountId: "acct-1",
  repository: "nckrtl/conn",
  number: 715,
  baseSha: BASE,
  headSha: HEAD,
};

const RENAME: PullRequestCodePosition = {
  file: { changeType: "rename-changed", oldPath: "src/old.rs", path: "src/new.rs", binary: false },
  line: 12,
  side: "right",
  scrollTop: 480,
};

/** The Rust test's `pull_request_code_body()`, with `binary` explicit and a lowercase head. */
const MAC_FIXTURE =
  `{"action":"openPullRequestCode","environmentId":"env-a","projectId":"proj-1","host":"github.com",` +
  `"expectedAccountId":"acct-1","repository":"nckrtl/conn","number":715,"baseSha":"${BASE}",` +
  `"headSha":"${HEAD}","file":{"changeType":"rename-changed","oldPath":"src/old.rs",` +
  `"newPath":"src/new.rs","binary":false},"line":12,"scrollTop":480}`;

const IPHONE_FIXTURE =
  `{"action":"openPullRequestCode","repository":"nckrtl/conn","number":715,"baseSha":"${BASE}",` +
  `"headSha":"${HEAD}","host":"github.com","expectedAccountId":"acct-1","path":"src/new.rs",` +
  `"oldPath":"src/old.rs","line":12,"side":"right","scrollTop":480}`;

/** `PullRequestCodeTarget` and `PullRequestCodeFile` fields (`deny_unknown_fields`). */
const MAC_KEYS = [
  "action",
  "environmentId",
  "projectId",
  "host",
  "expectedAccountId",
  "repository",
  "number",
  "baseSha",
  "headSha",
  "file",
  "line",
  "scrollTop",
];
const MAC_FILE_KEYS = ["changeType", "oldPath", "newPath", "binary"];
/** `PullRequestCodeHandoff.keys`. */
const IPHONE_KEYS = [
  "action",
  "repository",
  "number",
  "baseSha",
  "headSha",
  "environmentId",
  "host",
  "expectedAccountId",
  "path",
  "oldPath",
  "line",
  "side",
  "scrollTop",
];

const LOOPBACK: ConnPanelBridgeConfig = { url: "http://127.0.0.1:4100", token: "conn-server-secret" };
const WEBKIT: ConnPanelBridgeConfig = { url: "", token: "", transport: "webkit" };

function handler(reply: (message: unknown) => unknown): WebKitMessageHandler & { posted: unknown[] } {
  const posted: unknown[] = [];
  return {
    posted,
    postMessage: (message: unknown) => {
      posted.push(message);
      return Promise.resolve().then(() => reply(message));
    },
  };
}

function iphonePage(overrides: Partial<PageEnvironment> = {}): PageEnvironment {
  return {
    origin: "https://pull-request-panel.test",
    protocol: "https:",
    topLevel: true,
    webkitHandler: handler(() => ({ opened: true })),
    ...overrides,
  };
}

const DESKTOP_PAGE: PageEnvironment = {
  origin: "http://127.0.0.1:4100",
  protocol: "http:",
  topLevel: true,
  webkitHandler: null,
};

describe("Mac serializer (HostPanelAction::OpenPullRequestCode)", () => {
  test("matches the Rust wire fixture byte for byte, with no unknown fields", () => {
    const action = macOpenPullRequestCode("env-a", IDENTITY, RENAME);
    expect(JSON.stringify(action)).toBe(MAC_FIXTURE);
    expect(Object.keys(action ?? {})).toEqual(MAC_KEYS);
    expect(Object.keys(action?.file ?? {})).toEqual(MAC_FILE_KEYS);
    // Never an iPhone field.
    for (const key of ["path", "side"]) expect(action).not.toHaveProperty(key);
  });

  test("leaves optional fields out instead of guessing them", () => {
    const action = macOpenPullRequestCode(
      "env-a",
      { ...IDENTITY, expectedAccountId: null },
      { file: { changeType: "change", oldPath: "src/a.rs", path: "src/a.rs", binary: false } },
    );
    expect(JSON.stringify(action)).toBe(
      `{"action":"openPullRequestCode","environmentId":"env-a","projectId":"proj-1","host":"github.com",` +
        `"repository":"nckrtl/conn","number":715,"baseSha":"${BASE}","headSha":"${HEAD}",` +
        `"file":{"changeType":"change","oldPath":"src/a.rs","newPath":"src/a.rs","binary":false}}`,
    );
  });

  test("fills paths by change type and sends a line only on the side Mac reads", () => {
    const added = macOpenPullRequestCode("env-a", IDENTITY, {
      file: { changeType: "new", oldPath: "src/n.rs", path: "src/n.rs", binary: false },
      line: 3,
      side: "right",
    });
    expect(added?.file).toEqual({ changeType: "new", oldPath: "", newPath: "src/n.rs", binary: false });
    expect(added?.line).toBe(3);

    const deleted = macOpenPullRequestCode("env-a", IDENTITY, {
      file: { changeType: "deleted", oldPath: "src/d.rs", path: "src/d.rs", binary: true },
      line: 7,
      side: "left",
    });
    expect(deleted?.file).toEqual({ changeType: "deleted", oldPath: "src/d.rs", newPath: "", binary: true });
    expect(deleted?.line).toBe(7);

    // A line on the base side of a modified file is not a line in the new file.
    const leftOfChange = macOpenPullRequestCode("env-a", IDENTITY, {
      file: { changeType: "change", oldPath: "src/a.rs", path: "src/a.rs", binary: false },
      line: 9,
      side: "left",
      scrollTop: 10.6,
    });
    expect(leftOfChange).not.toHaveProperty("line");
    expect(leftOfChange?.scrollTop).toBe(11);
  });

  test("refuses what the strict parser would refuse", () => {
    const refuse = (identity: Partial<PullRequestCodeIdentity>, env = "env-a", position = RENAME) =>
      macOpenPullRequestCode(env, { ...IDENTITY, ...identity }, position);
    expect(refuse({ baseSha: "abc1234" })).toBeNull();
    expect(refuse({ headSha: "B".repeat(64) })).toBeNull();
    expect(refuse({ baseSha: null })).toBeNull();
    expect(refuse({ repository: "nckrtl" })).toBeNull();
    expect(refuse({ number: 0 })).toBeNull();
    expect(refuse({ host: null })).toBeNull();
    expect(refuse({ projectId: " " })).toBeNull();
    expect(refuse({}, "")).toBeNull();
    expect(refuse({}, "env a")).toBeNull();
    expect(
      refuse({}, "env-a", { file: { changeType: "change", oldPath: "a", path: "b", binary: false } }),
    ).toBeNull();
    expect(
      refuse({}, "env-a", { file: { changeType: "change", oldPath: "../x", path: "../x", binary: false } }),
    ).toBeNull();
  });
});

describe("iPhone serializer (PullRequestCodeHandoff)", () => {
  test("matches the Swift parser's keys byte for byte, with no unknown fields", () => {
    const message = iphoneOpenPullRequestCode(IDENTITY, RENAME);
    expect(JSON.stringify(message)).toBe(IPHONE_FIXTURE);
    for (const key of Object.keys(message ?? {})) expect(IPHONE_KEYS).toContain(key);
    // Never a Mac field.
    for (const key of ["projectId", "file", "newPath"]) expect(message).not.toHaveProperty(key);
  });

  test("sends oldPath only for a rename, and side only with a line", () => {
    const changed = iphoneOpenPullRequestCode(
      { ...IDENTITY, host: null, expectedAccountId: null },
      {
        file: { changeType: "change", oldPath: "src/a.rs", path: "src/a.rs", binary: false },
        side: "left",
      },
    );
    expect(JSON.stringify(changed)).toBe(
      `{"action":"openPullRequestCode","repository":"nckrtl/conn","number":715,"baseSha":"${BASE}",` +
        `"headSha":"${HEAD}","path":"src/a.rs"}`,
    );
    const leftLine = iphoneOpenPullRequestCode(IDENTITY, {
      file: { changeType: "deleted", oldPath: "src/d.rs", path: "src/d.rs", binary: false },
      line: 4,
      side: "left",
    });
    expect(leftLine).toMatchObject({ path: "src/d.rs", line: 4, side: "left" });
    expect(leftLine).not.toHaveProperty("oldPath");
  });

  test("refuses partial or upper-case revisions and malformed identities", () => {
    expect(iphoneOpenPullRequestCode({ ...IDENTITY, headSha: HEAD.slice(0, 12) }, RENAME)).toBeNull();
    expect(iphoneOpenPullRequestCode({ ...IDENTITY, baseSha: "A".repeat(40) }, RENAME)).toBeNull();
    expect(iphoneOpenPullRequestCode({ ...IDENTITY, repository: "a/b/c" }, RENAME)).toBeNull();
    expect(iphoneOpenPullRequestCode({ ...IDENTITY, number: 1.5 }, RENAME)).toBeNull();
  });
});

describe("host capability gating and origins", () => {
  test("Mac declares support with an explicit environmentId over a trusted bridge", () => {
    const host = codeHandoffHost(LOOPBACK, { ownerKey: "env-a:thread", environmentId: "env-a" }, DESKTOP_PAGE);
    expect(host).toEqual({ kind: "mac", bridge: LOOPBACK, environmentId: "env-a" });
    expect(canHandOff(host, IDENTITY)).toBe(true);
    expect(canHandOff(host, { ...IDENTITY, baseSha: null })).toBe(false);
  });

  test("hidden when the Mac host does not declare it; the owner key is never parsed", () => {
    for (const environmentId of [undefined, null, "", "  ", "env a"]) {
      const context = { ownerKey: "env-a:thread", environmentId };
      expect(codeHandoffHost(LOOPBACK, context, DESKTOP_PAGE)).toBeNull();
    }
    expect(codeHandoffHost(LOOPBACK, null, DESKTOP_PAGE)).toBeNull();
    expect(codeHandoffHost(null, { ownerKey: "k", environmentId: "env-a" }, DESKTOP_PAGE)).toBeNull();
    expect(canHandOff(null, IDENTITY)).toBe(false);
  });

  test("rejects a bridge at a foreign origin", () => {
    const context = { ownerKey: "k", environmentId: "env-a" };
    for (const url of ["https://evil.example", "http://127.0.0.1:4100/?x=1", "file:///tmp", "http://u:p@127.0.0.1:1"]) {
      expect(codeHandoffHost({ url, token: "t" }, context, DESKTOP_PAGE)).toBeNull();
    }
  });

  test("iPhone declares support with its handler, only to a top-level HTTPS document", () => {
    const page = iphonePage();
    expect(codeHandoffHost(WEBKIT, null, page)).toEqual({ kind: "iphone", handler: page.webkitHandler! });
    expect(codeHandoffHost(WEBKIT, null, iphonePage({ webkitHandler: null }))).toBeNull();
    expect(codeHandoffHost(WEBKIT, null, iphonePage({ topLevel: false }))).toBeNull();
    expect(codeHandoffHost(WEBKIT, null, iphonePage({ protocol: "http:", origin: "http://x.test" }))).toBeNull();
    expect(codeHandoffHost(WEBKIT, null, iphonePage({ origin: "null" }))).toBeNull();
    expect(codeHandoffHost(WEBKIT, null, iphonePage({ origin: null }))).toBeNull();
  });
});

describe("dispatch", () => {
  const realFetch = globalThis.fetch;
  afterEach(() => {
    globalThis.fetch = realFetch;
  });

  test("Mac posts the exact fixture to /conn/host-action with the loopback token", async () => {
    const calls: Array<{ url: string; init?: RequestInit }> = [];
    globalThis.fetch = ((url: string, init?: RequestInit) => {
      calls.push({ url, init });
      return Promise.resolve(new Response("{}", { status: 200 }));
    }) as unknown as typeof fetch;
    await openPullRequestCode({ kind: "mac", bridge: LOOPBACK, environmentId: "env-a" }, IDENTITY, RENAME);
    expect(calls).toHaveLength(1);
    expect(calls[0].url).toBe("http://127.0.0.1:4100/conn/host-action");
    expect((calls[0].init?.headers as Record<string, string>).Authorization).toBe("Bearer conn-server-secret");
    expect(calls[0].init?.body).toBe(MAC_FIXTURE);
  });

  test("Mac surfaces the host's refusal", async () => {
    globalThis.fetch = (() =>
      Promise.resolve(new Response(JSON.stringify({ error: "environment mismatch" }), { status: 403 }))) as unknown as typeof fetch;
    await expect(
      openPullRequestCode({ kind: "mac", bridge: LOOPBACK, environmentId: "env-a" }, IDENTITY, RENAME),
    ).rejects.toThrow("environment mismatch");
  });

  test("iPhone posts the exact fixture and accepts { opened: true }", async () => {
    const h = handler(() => ({ opened: true }));
    await openPullRequestCode({ kind: "iphone", handler: h }, IDENTITY, RENAME);
    expect(h.posted).toHaveLength(1);
    expect(JSON.stringify(h.posted[0])).toBe(IPHONE_FIXTURE);
  });

  test("iPhone treats any other reply as a failure and marks an unsupported host", async () => {
    await expect(
      openPullRequestCode({ kind: "iphone", handler: handler(() => ({ ok: true })) }, IDENTITY, RENAME),
    ).rejects.toThrow("unreadable reply");
    const refusing = handler(() => Promise.reject(IPHONE_UNSUPPORTED_MESSAGE));
    const err = await openPullRequestCode({ kind: "iphone", handler: refusing }, IDENTITY, RENAME).catch((e) => e);
    expect(err).toBeInstanceOf(CodeHandoffError);
    expect((err as CodeHandoffError).unsupported).toBe(true);
    const malformed = handler(() => Promise.reject(new Error("Invalid Conn bridge request: unknown action.")));
    const other = await openPullRequestCode({ kind: "iphone", handler: malformed }, IDENTITY, RENAME).catch((e) => e);
    expect((other as CodeHandoffError).unsupported).toBe(false);
  });

  test("nothing is sent when a payload cannot be expressed", async () => {
    const h = handler(() => ({ opened: true }));
    await expect(
      openPullRequestCode({ kind: "iphone", handler: h }, { ...IDENTITY, headSha: null }, RENAME),
    ).rejects.toThrow("cannot open this file natively");
    expect(h.posted).toHaveLength(0);
  });
});

describe("panel UI", () => {
  const render = (tab: "code" | "timeline", extra: Parameters<typeof detailProps>[1] = {}) =>
    renderToStaticMarkup(createElement(DetailView, detailProps(tab, extra)));

  test("Open in Code shows only when the host supports the handoff", () => {
    const supported = render("code", { onOpenInCode: () => {} });
    expect(supported).toContain("Open in Code");
    expect(supported).toContain('aria-label="Open src/price.ts:1 in Code"');
    const unsupported = render("code");
    expect(unsupported).not.toContain("Open in Code");
    // Changed-file metadata and read-only review activity stay.
    for (const html of [supported, unsupported]) {
      expect(html).toContain("1 changed file");
      expect(html).toContain("src/price.ts");
      expect(html).toContain("Rename this");
    }
  });

  test("no web diff renderer, reply or resolve editor in Code", () => {
    const html = render("code", { onOpenInCode: () => {} });
    expect(html).not.toContain("pr-detail-line");
    expect(html).not.toContain("Load full file contents");
    expect(html).not.toContain("Reply to");
    expect(html).not.toContain(">Resolve<");
    expect(html).not.toContain("Wrap diff lines");
  });

  test("Timeline keeps comments and read-only review threads, without the verdict composer", () => {
    const html = render("timeline");
    expect(html).toContain("Rename this");
    expect(html).toContain('aria-label="Comment"');
    expect(html).not.toContain("Submit review");
    expect(html).not.toContain('aria-label="Review summary"');
    expect(html).not.toContain('aria-label="Review verdict"');
    expect(html).not.toContain("Reply to");
    expect(html).not.toContain(">Resolve<");
  });

  test("web review submission, full-file loading and diff reconstruction are gone", () => {
    const root = resolve(import.meta.dir);
    const app = readFileSync(resolve(root, "App.tsx"), "utf8");
    const bridge = readFileSync(resolve(root, "bridge.ts"), "utf8");
    const diff = readFileSync(resolve(root, "lib/diff.ts"), "utf8");
    for (const gone of ["handleSubmitReview", "handleReplyThread", "handleResolveThread", "file_contents", "fetchFullFileContents"]) {
      expect(app).not.toContain(gone);
    }
    expect(bridge).not.toMatch(/"review"|"reply"|"resolution"|file_contents/);
    expect(diff).not.toContain("buildUnifiedDiffFromContents");
  });
});
