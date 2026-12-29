import { afterEach, beforeEach, describe, expect, test } from "bun:test";

import { handleToolCall, installSendShortcut, sendActiveDraft } from "../src/bridge";
import { formatRequestBody, prettyJson } from "../src/lib/jsonFormat";
import { formBody, formRows } from "../src/lib/requestBody";
import { formatResponseBody } from "../src/lib/responseView";
import { COLOUR_LIMIT, highlight, type Language, textLanguage } from "../src/lib/syntax";
import { createDraft, DEFAULT_OWNER_KEY, useApiPanelStore } from "../src/store/apiStore";
import type { ApiRequestDraft, ApiRequestPayload, ApiResponsePayload } from "../src/types";

const originalFetch = globalThis.fetch;
const LOSSY = '{"z":9007199254740993,"b":-9007199254740993,"10":1e400,"a":[1.50,"\\u00e9"],"1":{}}';

function reset() {
  const initial = createDraft();
  useApiPanelStore.setState({
    activeOwnerKey: DEFAULT_OWNER_KEY,
    context: { ownerKey: DEFAULT_OWNER_KEY },
    bridge: { url: "http://127.0.0.1:49999", token: "t" },
    byOwner: { [DEFAULT_OWNER_KEY]: { tabs: [initial], activeTabId: initial.id } },
    results: {},
  });
}

/** Mocks the bridge; each send waits for `release()` so in-flight state can be observed. */
function mockBridge() {
  const sent: ApiRequestPayload[] = [];
  const pending: Array<() => void> = [];
  globalThis.fetch = (async (_input: RequestInfo | URL, init?: RequestInit) => {
    sent.push(JSON.parse(String(init?.body)) as ApiRequestPayload);
    await new Promise<void>((resolve) => pending.push(resolve));
    const response: ApiResponsePayload = {
      error: null,
      status: 200,
      statusText: "OK",
      url: "https://app.test/",
      headers: [],
      body: "",
      bodyEncoding: "text",
      size: 0,
      truncated: false,
      durationMs: 1,
    };
    return new Response(JSON.stringify(response), { status: 200 });
  }) as typeof fetch;
  return { sent, release: () => pending.splice(0).forEach((resolve) => resolve()) };
}

/** The open request, changed as its editor changes it. */
function edit(patch: Partial<ApiRequestDraft>): ApiRequestDraft {
  const store = useApiPanelStore.getState();
  const id = store.byOwner[DEFAULT_OWNER_KEY]!.activeTabId!;
  store.updateTab(DEFAULT_OWNER_KEY, id, patch);
  return useApiPanelStore.getState().byOwner[DEFAULT_OWNER_KEY]!.tabs.find((t) => t.id === id)!;
}

/** What went out for the open request. */
async function send(bridge: ReturnType<typeof mockBridge>): Promise<ApiRequestPayload> {
  const sending = sendActiveDraft();
  await Bun.sleep(0);
  bridge.release();
  await sending;
  return bridge.sent.at(-1)!;
}

function keydown(target: EventTarget, init: Record<string, unknown>) {
  const event = new Event("keydown", { cancelable: true });
  Object.assign(event, {
    key: "Enter",
    metaKey: false,
    ctrlKey: false,
    repeat: false,
    isComposing: false,
    ...init,
  });
  target.dispatchEvent(event);
  return event;
}

describe("send shortcut", () => {
  beforeEach(reset);
  afterEach(() => {
    globalThis.fetch = originalFetch;
  });

  test("⌘↵ right after send:false sends that draft once and the focused Delete row never acts", async () => {
    const bridge = mockBridge();
    await handleToolCall("api_request", { url: "https://app.test/api/users", send: false });
    expect(bridge.sent).toHaveLength(0);

    const panel = new EventTarget();
    const dispose = installSendShortcut(panel, sendActiveDraft);
    let deleted = 0;
    // A focused menu row would act on Enter after the captured shortcut.
    panel.addEventListener("keydown", () => {
      deleted += 1;
    });

    const first = keydown(panel, { metaKey: true });
    keydown(panel, { metaKey: true, repeat: true }); // held key
    keydown(panel, { ctrlKey: true }); // second press while in flight
    expect(first.defaultPrevented).toBe(true);
    expect(deleted).toBe(0);
    expect(bridge.sent.map((payload) => payload.url)).toEqual(["https://app.test/api/users"]);

    bridge.release();
    await Bun.sleep(0);
    const state = useApiPanelStore.getState();
    const bucket = state.byOwner[DEFAULT_OWNER_KEY]!;
    expect(bucket.tabs).toHaveLength(1);
    expect(state.results[bucket.activeTabId!]?.sending).toBe(false);

    dispose();
    keydown(panel, { metaKey: true });
    expect(bridge.sent).toHaveLength(1);
    expect(deleted).toBe(1);
  });

  test("plain Enter passes through and an empty URL sends nothing", () => {
    const bridge = mockBridge();
    const panel = new EventTarget();
    const dispose = installSendShortcut(panel, sendActiveDraft);
    expect(keydown(panel, {}).defaultPrevented).toBe(false);
    expect(keydown(panel, { metaKey: true }).defaultPrevented).toBe(true);
    expect(bridge.sent).toHaveLength(0);
    dispose();
  });
});

describe("the body as it is typed and sent", () => {
  const POST = { method: "POST", url: "https://app.test/items" } as const;
  const TEXTS = [
    LOSSY,
    '{"a":1,"a":2, "b" : [true,null,-0.0] }\n',
    '{"open": "never closed, \\u00g1 <b>&amp;</b>',
    '{\r\n\t"line": "caf\u00e9 \ud83d\ude80"\r\n}  ',
    "// not JSON {]}",
    '<?xml version="1.0"?><a b="1 &lt; 2"><!-- c --><script>let x = "</b>"</script></a',
    "",
  ];

  beforeEach(reset);
  afterEach(() => {
    globalThis.fetch = originalFetch;
  });

  test("colours show every text as it is, and it goes out byte for byte", async () => {
    type Piece = { readonly type: string; readonly value?: string; readonly children?: Piece[] };
    const joined = (pieces: Piece[]): string =>
      pieces.map((piece) => piece.value ?? joined(piece.children ?? [])).join("");
    const bridge = mockBridge();
    for (const body of TEXTS) {
      for (const language of ["json", "xml"] satisfies Language[]) {
        expect(joined(highlight(language, body) as Piece[])).toBe(body);
      }
      for (const bodyMode of ["json", "raw", "form"] as const) {
        edit({ ...POST, body, bodyMode });
        expect((await send(bridge)).body).toBe(body === "" ? null : body);
      }
    }
  });

  test("a body is coloured by its format or its content type, up to a length", () => {
    expect(textLanguage("application/problem+json", "{}")).toBe("json");
    expect(textLanguage("application/xml", "<a/>")).toBe("xml");
    expect(textLanguage("text/html; charset=utf-8", "<a>")).toBe("xml");
    expect(textLanguage("text/csv", "{}")).toBeNull();
    expect(textLanguage("json", " ".repeat(COLOUR_LIMIT))).toBe("json");
    expect(textLanguage("json", " ".repeat(COLOUR_LIMIT + 1))).toBeNull();
  });

  test("GET, HEAD and None send no body and keep its text", async () => {
    const bridge = mockBridge();
    const body = '{"kept":true}';
    for (const patch of [{ method: "GET" }, { method: "HEAD" }, { bodyMode: "none" }] as const) {
      const draft = edit({ ...POST, body, bodyMode: "json", ...patch });
      const payload = await send(bridge);
      expect(payload.body).toBeNull();
      expect(payload.headers.some((header) => header.name === "Content-Type")).toBe(false);
      expect(draft.body).toBe(body);
    }
    edit({ ...POST, bodyMode: "json" });
    expect((await send(bridge)).body).toBe(body);
  });

  test("Enter in the body sends nothing; ⌘↵, Ctrl+↵ and play send once each", async () => {
    const bridge = mockBridge();
    edit({ ...POST, body: '{"a":' });
    const body = new EventTarget();
    const dispose = installSendShortcut(body, sendActiveDraft);
    expect(keydown(body, {}).defaultPrevented).toBe(false);
    expect(keydown(body, { shiftKey: true }).defaultPrevented).toBe(false);
    expect(keydown(body, { metaKey: true, isComposing: true }).defaultPrevented).toBe(false);
    expect(bridge.sent).toHaveLength(0);
    for (const [index, press] of [
      () => keydown(body, { metaKey: true }),
      () => keydown(body, { ctrlKey: true }),
      () => void sendActiveDraft(),
    ].entries()) {
      press();
      press();
      expect(await sendActiveDraft()).toBe(false);
      expect(bridge.sent).toHaveLength(index + 1);
      bridge.release();
      await Bun.sleep(0);
    }
    expect(new Set(bridge.sent.map((payload) => payload.body))).toEqual(new Set(['{"a":']));
    dispose();
  });
});

describe("a form's rows", () => {
  const names = (rows: ReturnType<typeof formRows>) =>
    rows.map((row) => [row.name, row.value, row.enabled]);
  const draft = (body: string, form: ApiRequestDraft["form"] = []) => ({ body, form });

  test("show values as they are and send them whole", () => {
    const body = "team=R%26D&q=foo?bar&?x=1&note=a+b%3Dc&flag";
    const rows = formRows(draft(body));
    expect(names(rows)).toEqual([
      ["team", "R&D", true],
      ["q", "foo?bar", true],
      ["?x", "1", true],
      ["note", "a b=c", true],
      ["flag", "", true],
    ]);
    expect(formBody(draft(body), rows)).toBe(body);
    const added = [...rows, { id: "new", name: "to", value: "R&D #1", enabled: true }];
    expect(formBody(draft(body), added)).toBe(`${body}&to=R%26D+%231`);
  });

  test("an edit leaves the bytes of the other fields alone", () => {
    // Latin-1, a space as %20 and a name without "=" would all come out different.
    const body = "city=Orl%E9ans&name=a%20b&flag&last=1";
    const rows = formRows(draft(body));
    const edited = rows.map((row) => (row.name === "last" ? { ...row, value: "2" } : row));
    expect(formBody(draft(body), edited)).toBe("city=Orl%E9ans&name=a%20b&flag&last=2");
    expect(formBody(draft(body), rows.slice(1))).toBe("name=a%20b&flag&last=1");
  });

  test("rows that are off or empty stay, and are not sent", () => {
    const off = formRows(draft("a=1&b=2")).map((row) =>
      row.name === "a" ? { ...row, enabled: false } : row,
    );
    const rows = [...off, { id: "new", name: "", value: "", enabled: true }];
    const body = formBody(draft("a=1&b=2"), rows);
    expect(body).toBe("b=2");
    expect(formRows(draft(body, rows))).toBe(rows);
    // Changed elsewhere, the body decides; what is off is kept.
    expect(names(formRows(draft("c=3", rows)))).toEqual([
      ["c", "3", true],
      ["a", "1", false],
    ]);
  });
});

describe("lossless JSON formatting", () => {
  afterEach(() => {
    globalThis.fetch = originalFetch;
  });

  test("keeps big integers, 1e400, literals and key order exactly", () => {
    expect(prettyJson(LOSSY)).toBe(
      [
        "{",
        '  "z": 9007199254740993,',
        '  "b": -9007199254740993,',
        '  "10": 1e400,',
        '  "a": [',
        "    1.50,",
        '    "\\u00e9"',
        "  ],",
        '  "1": {}',
        "}",
      ].join("\n"),
    );
  });

  test("an 8 MiB string field formats exactly in the response pane and Format JSON", () => {
    const blob = `${"a".repeat(8 * 1024 * 1024)}\\u00e9\\"`;
    const text = `{"id":9007199254740993,"blob":"${blob}","n":1e400}`;
    const expected = `{\n  "id": 9007199254740993,\n  "blob": "${blob}",\n  "n": 1e400\n}`;
    expect(formatRequestBody(text)).toBe(expected);
    expect(
      formatResponseBody({
        error: null,
        status: 200,
        statusText: "OK",
        url: "https://app.test/",
        headers: [{ name: "Content-Type", value: "application/json" }],
        body: text,
        bodyEncoding: "text",
        size: text.length,
        truncated: false,
        durationMs: 1,
      }),
    ).toBe(expected);
    const unterminated = text.slice(0, -12);
    expect(formatRequestBody(unterminated)).toBe(unterminated);
  });

  test("many short strings and dense escapes format exactly", () => {
    const records = Array.from(
      { length: 40000 },
      (_, i) => `{"id":${i + 1},"name":"user-${i + 1}","active":true}`,
    );
    const list = `[${records.join(",")}]`;
    expect(prettyJson(list)).toBe(JSON.stringify(JSON.parse(list), null, 2));
    const s = "\\n".repeat(200000);
    const t = '\\t\\u0041\\"'.repeat(50000);
    expect(prettyJson(`{"s":"${s}","t":"${t}"}`)).toBe(`{\n  "s": "${s}",\n  "t": "${t}"\n}`);
  });

  test("deeply nested or high-expansion JSON falls back to the original text", () => {
    const deep = `${"[".repeat(8000)}0${"]".repeat(8000)}`;
    expect(prettyJson(deep)).toBeNull();
    expect(formatRequestBody(deep)).toBe(deep);
    expect(
      formatResponseBody({
        error: null,
        status: 200,
        statusText: "OK",
        url: "https://app.test/",
        headers: [{ name: "Content-Type", value: "application/json" }],
        body: deep,
        bodyEncoding: "text",
        size: deep.length,
        truncated: false,
        durationMs: 1,
      }),
    ).toBe(deep);

    // Within MAX_DEPTH (256), but indentation would expand ~250x past the output budget.
    const wideAtDepth = `${"[".repeat(250)}${Array.from({ length: 3000 }, () => "0").join(",")}${"]".repeat(250)}`;
    expect(prettyJson(wideAtDepth)).toBeNull();
    expect(formatRequestBody(wideAtDepth)).toBe(wideAtDepth);
  });

  test("text that is not strict JSON stays exactly as typed", () => {
    for (const text of ['{"a":1,}', "{'a':1}", '{"a":01}', '{"a":1} x', "", "NaN"]) {
      expect(prettyJson(text)).toBeNull();
      expect(formatRequestBody(text)).toBe(text);
    }
  });

  test("Format JSON changes only whitespace in the outgoing body", async () => {
    reset();
    const bridge = mockBridge();
    await handleToolCall("api_request", {
      method: "POST",
      url: "https://app.test/api/items",
      body: LOSSY,
      bodyMode: "json",
      send: false,
    });
    const state = useApiPanelStore.getState();
    const id = state.byOwner[DEFAULT_OWNER_KEY]!.activeTabId!;
    const draft = state.byOwner[DEFAULT_OWNER_KEY]!.tabs.find((tab) => tab.id === id)!;
    state.updateTab(DEFAULT_OWNER_KEY, id, { body: formatRequestBody(draft.body) });

    const sending = sendActiveDraft();
    bridge.release();
    await Bun.sleep(0);
    bridge.release();
    await sending;
    const body = bridge.sent[0]!.body!;
    expect(body).toContain("9007199254740993");
    expect(body).toContain("-9007199254740993");
    expect(body).toContain("1e400");
    expect(body.replace(/\s/g, "")).toBe(LOSSY.replace(/\s/g, ""));
  });

  test("the response pane shows the received values and order", () => {
    const text = formatResponseBody({
      error: null,
      status: 200,
      statusText: "OK",
      url: "https://app.test/",
      headers: [{ name: "Content-Type", value: "application/json" }],
      body: LOSSY,
      bodyEncoding: "text",
      size: LOSSY.length,
      truncated: false,
      durationMs: 1,
    });
    expect(text).toBe(prettyJson(LOSSY)!);
    expect(
      formatResponseBody({
        error: null,
        status: 200,
        statusText: "OK",
        url: "",
        headers: [],
        body: '{"a":1,}',
        bodyEncoding: "text",
        size: 8,
        truncated: false,
        durationMs: 1,
      }),
    ).toBe('{"a":1,}');
  });
});
