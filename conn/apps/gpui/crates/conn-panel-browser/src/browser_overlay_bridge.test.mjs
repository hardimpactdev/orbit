// Pure-Node unit tests for `browser_overlay_bridge.js` and `annotator_hit_test.js` (no Chrome needed).
// Run with `node --test crates/conn-panel-browser/src/browser_overlay_bridge.test.mjs` from `apps/gpui`.
import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

const PREFIX = "__CONN_OVERLAY_RPC__:";
const bridgeSource = readFileSync(new URL("./browser_overlay_bridge.js", import.meta.url), "utf8");
const hitTestSource = readFileSync(new URL("./annotator_hit_test.js", import.meta.url), "utf8");

function runBridge({ origin = "https://app.test", toolbarData = null } = {}) {
  const messages = [];
  const listeners = new Map();
  const elementsById = new Map();

  class HTMLInputElement {
    constructor({ id = "", type = "text", autocomplete = "", name = "" } = {}) {
      this.id = id;
      this.type = type;
      this.autocomplete = autocomplete;
      this.name = name;
      this.disabled = false;
      this.readOnly = false;
      this.isConnected = true;
      this.value = "";
      this.focused = false;
      this.events = [];
    }
    focus() {
      this.focused = true;
    }
    dispatchEvent(ev) {
      this.events.push(ev.type);
    }
    getBoundingClientRect() {
      return { x: 10, y: 20, width: 200, height: 32, left: 10, right: 210, top: 20, bottom: 52 };
    }
    getAttribute(attr) {
      return this[attr] ?? null;
    }
  }
  class HTMLTextAreaElement extends HTMLInputElement {}
  class Event {
    constructor(type, init = {}) {
      this.type = type;
      Object.assign(this, init);
    }
  }

  const emailInput = new HTMLInputElement({ id: "email", type: "email", autocomplete: "username" });
  const headChildren = [];
  const document = {
    readyState: "complete",
    activeElement: null,
    head: { appendChild: (el) => headChildren.push(el) },
    documentElement: { appendChild: (el) => headChildren.push(el) },
    body: { innerText: "Sign in page" },
    title: "Sign in",
    getElementById: (id) => elementsById.get(id) ?? null,
    createElement: (tag) => {
      const el = { tagName: tag.toUpperCase(), textContent: "", _id: "" };
      Object.defineProperty(el, "id", {
        get: () => el._id,
        set: (v) => {
          el._id = v;
          elementsById.set(v, el);
        },
      });
      return el;
    },
    querySelectorAll: (selector) => {
      if (selector.includes("input")) return [emailInput];
      return [];
    },
    querySelector: (selector) => (selector === "#email" ? emailInput : null),
    addEventListener: (type, fn) => {
      const list = listeners.get(type) ?? [];
      list.push(fn);
      listeners.set(type, list);
    },
  };

  const sandbox = {
    HTMLInputElement,
    HTMLTextAreaElement,
    Event,
    CSS: { escape: (s) => s },
    console: { debug: (line) => messages.push(line) },
    location: { origin, href: `${origin}/login`, protocol: new URL(origin).protocol },
    innerWidth: 900,
    innerHeight: 700,
    document,
    ResizeObserver: class {
      observe() {}
      disconnect() {}
    },
    MutationObserver: class {
      observe() {}
      disconnect() {}
    },
    AbortController,
    queueMicrotask,
    requestAnimationFrame: () => 1,
    cancelAnimationFrame: () => {},
    getComputedStyle: () => ({ display: "block", visibility: "visible", opacity: "1", borderLeftWidth: "0", boxShadow: "none", backgroundColor: "transparent" }),
    addEventListener: (type, fn) => {
      const list = listeners.get(`window:${type}`) ?? [];
      list.push(fn);
      listeners.set(`window:${type}`, list);
    },
  };
  if (toolbarData) sandbox.__LARAVEL_TOOLBAR_DATA__ = toolbarData;
  sandbox.window = sandbox;
  vm.createContext(sandbox);
  vm.runInContext(bridgeSource, sandbox);

  const emitted = () =>
    messages
      .filter((line) => line.startsWith(PREFIX))
      .map((line) => JSON.parse(line.slice(PREFIX.length)));
  return { sandbox, emitted, emailInput, headChildren, listeners };
}

test("deleted overlay bundle files are absent from disk", () => {
  for (const rel of [
    "../assets/annotation-overlay/inject.js",
    "../assets/annotation-overlay/PROVENANCE.md",
    "./web-anchors.json",
  ]) {
    assert.equal(existsSync(new URL(rel, import.meta.url)), false, `expected removed: ${rel}`);
  }
});

test("bridge installs no in-page annotation UI or RPC hooks while preserving toolbar, Vault fill, and preview helpers", async () => {
  const { sandbox, emitted, emailInput, headChildren, listeners } = runBridge({
    origin: "https://app.test",
    toolbarData: { requestId: "req-1" },
  });

  assert.deepEqual(Object.keys(sandbox.__CONN_GPUI_OVERLAY_BRIDGE__).sort(), [
    "dismissCredentialInline",
    "fillCredential",
    "previewCall",
    "previewEval",
  ]);
  for (const removed of [
    "__CONN_ANNOTATIONS__",
    "__ANNOTATOR_HOST__",
    "__CONN_CAPTURE_HOOK__",
    "__connAnnotationsChanged",
    "__CONN_OVERLAY_REPLY__",
    "ConnAnnotationOverlay",
  ]) {
    assert.equal(removed in sandbox, false, `${removed} must not be installed`);
  }

  assert.equal(sandbox.__LARAVEL_TOOLBAR_HOST__, "Conn");
  assert.ok(headChildren.some((el) => el.id === "conn-laravel-toolbar-hide"));
  assert.ok(emitted().some((m) => m.type === "laravelToolbar" && m.kind === "page" && m.data.requestId === "req-1"));

  // Update listener still emits laravelToolbar updates.
  for (const fn of listeners.get("window:laravel-toolbar:update") ?? []) {
    fn({ detail: { data: { requestId: "req-2" } } });
  }
  assert.ok(emitted().some((m) => m.type === "laravelToolbar" && m.kind === "update" && m.data.requestId === "req-2"));

  // Vault credential fill checks origin and sets native value.
  assert.deepEqual(
    { ...sandbox.__CONN_GPUI_OVERLAY_BRIDGE__.fillCredential("username", "https://evil.test", "secret") },
    { ok: false, status: "origin_mismatch" },
  );
  assert.equal(emailInput.value, "");
  assert.deepEqual(
    { ...sandbox.__CONN_GPUI_OVERLAY_BRIDGE__.fillCredential("username", "https://app.test", "nick@app.test") },
    { ok: true, status: "filled" },
  );
  assert.equal(emailInput.value, "nick@app.test");
  assert.deepEqual(emailInput.events, ["input", "change"]);

  // previewEval resolves over the suppressed console channel.
  sandbox.__CONN_GPUI_OVERLAY_BRIDGE__.previewEval("p1", "2 + 2");
  await new Promise((resolve) => setTimeout(resolve, 10));
  assert.ok(emitted().some((m) => m.type === "previewResult" && m.requestId === "p1" && m.ok === true && m.value === 4));
  assert.equal(
    emitted().some((m) => m.type === "rpc" || m.type === "mode"),
    false,
    "no removed overlay rpc/mode messages",
  );
});

test("annotator_hit_test.js computes per-element bounds, webAnchor geometry, and stale-node guard in isolation", () => {
  const button = {
    nodeType: 1,
    localName: "button",
    tagName: "BUTTON",
    id: "save-btn",
    classList: ["btn", "primary"],
    innerText: "Save changes",
    textContent: "Save changes",
    parentElement: null,
    shadowRoot: null,
    assignedSlot: null,
    getBoundingClientRect: () => ({ x: 100, y: 200, width: 120, height: 40 }),
    getAttribute: (name) => (name === "aria-label" ? "Save changes" : null),
    matches: () => false,
    getRootNode: () => doc,
    ownerDocument: null,
  };
  const other = { ...button, id: "other-btn" };
  let activeHit = button;
  const doc = {
    nodeType: 9,
    // Simulate `<form name="host">` exposing `document.host`.
    host: { nodeType: 1, localName: "form" },
    elementFromPoint: () => activeHit,
    querySelectorAll: (sel) => (sel === "#save-btn" ? [button] : []),
    children: [button],
  };
  button.ownerDocument = doc;
  other.ownerDocument = doc;
  other.getRootNode = () => doc;

  const sandbox = {
    document: doc,
    location: { pathname: "/settings", href: "https://app.test/settings?token=PRIVATE#frag" },
    window: null,
    innerWidth: 1000,
    innerHeight: 600,
    scrollX: 0,
    scrollY: 50,
    CSS: { escape: (s) => s },
    getComputedStyle: () => ({ position: "static" }),
  };
  sandbox.window = sandbox;
  vm.createContext(sandbox);
  const hitTest = vm.runInContext(`(${hitTestSource})`, sandbox);

  // Round 1 locates the node.
  const located = hitTest(130, 210);
  assert.equal(located, button);

  // Round 2 describes it when `this === el`.
  const described = hitTest.call(located, 130, 210, true);
  assert.equal(described.tag, "button");
  assert.equal(described.selector, "#save-btn");
  assert.equal(described.a11yId, "Save changes");
  assert.equal(described.frameCoordinateSpace, "surface");
  assert.deepEqual({ ...described.frame }, { x: 100, y: 200, width: 120, height: 40 });
  assert.equal(described.webAnchor.version, 1);
  assert.equal(described.webAnchor.pathname, "/settings");
  assert.equal(described.webAnchor.selector, "#save-btn");
  assert.equal(described.webAnchor.fx, 0.25);
  assert.equal(described.webAnchor.fy, 0.25);
  assert.equal(described.webAnchor.y, 260);
  assert.equal(described.webAnchor.isFixed, false);

  // Stale guard: if hit target changed before round 2, return null.
  activeHit = other;
  assert.equal(hitTest.call(located, 130, 210, true), null);
});
