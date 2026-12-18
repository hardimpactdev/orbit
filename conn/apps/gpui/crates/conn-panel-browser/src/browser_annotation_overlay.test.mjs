// Tests for Conn Desktop's embedded browser page bridge (`browser_overlay_bridge.js`) and
// nonvisual Annotator CDP hit-testing (`annotator_hit_test.js`) in real headless Chrome.
// Run with `node --test crates/conn-panel-browser/src/browser_annotation_overlay.test.mjs` from `apps/gpui`.
//
// Conn Desktop no longer injects an in-page annotation creation overlay or persistent page pins;
// standalone macOS Annotator captures Browser and Web Panel surfaces through `annotator_surfaces.rs`
// and `annotator_hit_test.js`. These tests verify:
// 1. The legacy overlay bundle is deleted and `browser_overlay_bridge.js` creates no in-page
//    annotation UI or annotation RPC globals while keeping Laravel Toolbar, Vault autofill, and
//    `preview_*` helpers working.
// 2. `annotator_hit_test.js` returns accurate per-element bounds, web anchors, shadow/frame paths,
//    closed-shadow CDP visibility, and stale-node guards over the same two-round CDP protocol as CEF.
//
// Needs Node 22 or later and Chrome or Chromium. `CONN_OVERLAY_TEST_CHROME` names the binary.
// Without a browser the Chrome tests are skipped. With `CONN_OVERLAY_TEST_REQUIRE=1` (CI, through
// `run-overlay-browser-tests.sh`) nothing is skipped: the browser must be the executable
// `CONN_OVERLAY_TEST_CHROME` names, Node must have `WebSocket`, and the file fails otherwise.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test, { after, before } from "node:test";
import { forwardSignals, signalGroup, stopGroup } from "./browser_process.mjs";

const PREFIX = "__CONN_OVERLAY_RPC__:";
const bridgeSource = readFileSync(new URL("./browser_overlay_bridge.js", import.meta.url), "utf8");
const hitScript = readFileSync(new URL("./annotator_hit_test.js", import.meta.url), "utf8");
const VIEW = { width: 900, height: 700 };

const chromePath = [
  process.env.CONN_OVERLAY_TEST_CHROME,
  process.env.CHROME_PATH,
  "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
  "/Applications/Chromium.app/Contents/MacOS/Chromium",
  "/usr/bin/google-chrome",
  "/usr/bin/chromium",
  "/usr/bin/chromium-browser",
].find((path) => path && existsSync(path));
const skip =
  !chromePath || typeof WebSocket !== "function"
    ? "needs Chrome or Chromium (set CONN_OVERLAY_TEST_CHROME) and Node 22 or later"
    : false;
if (process.env.CONN_OVERLAY_TEST_REQUIRE === "1") {
  const named = process.env.CONN_OVERLAY_TEST_CHROME;
  if (!named || !existsSync(named) || chromePath !== named) {
    throw new Error(
      `CONN_OVERLAY_TEST_REQUIRE=1: CONN_OVERLAY_TEST_CHROME must name a browser (got ${JSON.stringify(named ?? null)})`,
    );
  }
  if (typeof WebSocket !== "function") {
    throw new Error("CONN_OVERLAY_TEST_REQUIRE=1: this Node has no WebSocket");
  }
}

const FIXTURE = `<!doctype html>
<html>
<head>
<meta charset="utf-8">
<style>
  body { margin: 0; font: 14px sans-serif; background: #fff; }
  button { font: inherit; }
  .target { display: block; width: 160px; height: 40px; margin: 40px; padding: 0; border: 0; background: #eee; }
  #fixed-bar { position: fixed; top: 10px; right: 20px; width: 120px; height: 32px; }
  #spacer { height: 1800px; }
  dialog { padding: 0; border: 0; background: #fff; width: 400px; height: 240px; }
</style>
</head>
<body>
<button id="page-target" class="target" aria-label="Page target">Page target</button>
<button id="fixed-bar">Fixed action</button>
<form id="login-form">
  <input id="email" type="email" autocomplete="username" />
  <input id="password" type="password" autocomplete="current-password" />
</form>
<dialog id="native-modal"><button id="in-dialog" class="target">In dialog</button></dialog>
<div id="spacer"></div>
</body>
</html>`;

class Cdp {
  constructor(socket) {
    this.socket = socket;
    this.nextId = 0;
    this.pending = new Map();
    this.listeners = new Set();
    const fail = (reason) => {
      this.closed = reason;
      for (const entry of this.pending.values()) entry.reject(new Error(`${entry.method}: ${reason}`));
      this.pending.clear();
    };
    socket.addEventListener("close", () => fail("the DevTools connection closed"));
    socket.addEventListener("error", () => fail("the DevTools connection failed"));
    socket.addEventListener("message", (event) => {
      const message = JSON.parse(event.data);
      if (message.id === undefined) {
        for (const listener of this.listeners) listener(message);
        return;
      }
      const entry = this.pending.get(message.id);
      this.pending.delete(message.id);
      if (!entry) return;
      if (message.error) entry.reject(new Error(`${entry.method}: ${message.error.message}`));
      else entry.resolve(message.result);
    });
  }

  send(method, params = {}, sessionId) {
    if (this.closed) return Promise.reject(new Error(`${method}: ${this.closed}`));
    const id = ++this.nextId;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject, method });
      this.socket.send(JSON.stringify({ id, method, params, sessionId }));
    });
  }
}

let chrome;
let cdp;
let server;
let origin;
let profile;
let unforward = () => {};

process.on("exit", () => {
  if (chrome?.pid) signalGroup(chrome, "SIGKILL");
});

before(async () => {
  if (skip) return;
  server = createServer((_request, response) => {
    response.writeHead(200, { "content-type": "text/html; charset=utf-8" });
    response.end(FIXTURE);
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  origin = `http://127.0.0.1:${server.address().port}`;

  profile = mkdtempSync(join(tmpdir(), "conn-browser-hit-test-"));
  chrome = spawn(
    chromePath,
    [
      // A Linux container has no user namespaces for Chrome's sandbox (an Orbit Instance turns them
      // off). The browser only loads this file's own fixture from 127.0.0.1.
      ...(process.platform === "linux" ? ["--no-sandbox"] : []),
      "--headless=new",
      "--remote-debugging-port=0",
      `--user-data-dir=${profile}`,
      "--no-first-run",
      "--no-default-browser-check",
      "--disable-extensions",
      "--hide-scrollbars",
      `--window-size=${VIEW.width},${VIEW.height}`,
      "about:blank",
    ],
    { stdio: ["ignore", "ignore", "pipe"], detached: true },
  );
  unforward = forwardSignals(chrome);
  const endpoint = await new Promise((resolve, reject) => {
    let log = "";
    const timer = setTimeout(() => reject(new Error(`Chrome did not start: ${log}`)), 20_000);
    chrome.stderr.on("data", (chunk) => {
      log += chunk;
      const match = /DevTools listening on (ws:\/\/\S+)/.exec(log);
      if (!match) return;
      clearTimeout(timer);
      resolve(match[1]);
    });
    chrome.once("exit", (code) => {
      clearTimeout(timer);
      reject(new Error(`Chrome exited with ${code}: ${log}`));
    });
  });
  const socket = new WebSocket(endpoint);
  await new Promise((resolve, reject) => {
    socket.addEventListener("open", resolve, { once: true });
    socket.addEventListener("error", () => reject(new Error("No DevTools connection")), { once: true });
  });
  cdp = new Cdp(socket);
});

after(async () => {
  cdp?.socket.close();
  await stopGroup(chrome);
  unforward();
  await new Promise((resolve) => (server ? server.close(resolve) : resolve()));
  if (profile) rmSync(profile, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
});

async function openPage(path = "/") {
  const { targetId } = await cdp.send("Target.createTarget", { url: "about:blank" });
  const { sessionId } = await cdp.send("Target.attachToTarget", { targetId, flatten: true });
  const send = (method, params) => cdp.send(method, params, sessionId);
  const errors = [];
  const messages = [];

  const evaluate = async (expression) => {
    const result = await send("Runtime.evaluate", { expression, returnByValue: true, awaitPromise: true });
    if (result.exceptionDetails) {
      throw new Error(result.exceptionDetails.exception?.description ?? result.exceptionDetails.text);
    }
    return result.result.value;
  };

  const listener = (message) => {
    if (message.sessionId !== sessionId) return;
    if (message.method === "Runtime.exceptionThrown") {
      errors.push(
        message.params.exceptionDetails.exception?.description ?? message.params.exceptionDetails.text,
      );
    }
    if (message.method !== "Runtime.consoleAPICalled") return;
    const text = message.params.args?.[0]?.value;
    if (typeof text === "string" && text.startsWith(PREFIX)) {
      messages.push(JSON.parse(text.slice(PREFIX.length)));
    }
  };
  cdp.listeners.add(listener);

  await send("Page.enable");
  await send("Runtime.enable");
  await send("Emulation.setDeviceMetricsOverride", { ...VIEW, deviceScaleFactor: 1, mobile: false });
  await send("Emulation.setFocusEmulationEnabled", { enabled: true });

  const loaded = new Promise((resolve) => {
    const onLoad = (message) => {
      if (message.sessionId !== sessionId || message.method !== "Page.loadEventFired") return;
      cdp.listeners.delete(onLoad);
      resolve();
    };
    cdp.listeners.add(onLoad);
  });
  await send("Page.navigate", { url: `${origin}${path}` });
  await loaded;
  await send("Page.bringToFront");

  return {
    errors,
    messages,
    evaluate,
    send,
    rect: (selector) =>
      evaluate(`(() => {
        const el = document.querySelector(${JSON.stringify(selector)});
        if (!el) return null;
        const r = el.getBoundingClientRect();
        return { x: r.x, y: r.y, width: r.width, height: r.height, cx: r.x + r.width / 2, cy: r.y + r.height / 2 };
      })()`),
    async close() {
      cdp.listeners.delete(listener);
      await cdp.send("Target.closeTarget", { targetId });
    },
  };
}

async function withPage(run, path) {
  const page = await openPage(path);
  try {
    await run(page);
    assert.deepEqual(page.errors, [], "no page errors");
  } finally {
    await page.close();
  }
}

// Use the same two CDP rounds as CEF (`CdpHitTester` in `annotator_surfaces.rs`), including its
// view of closed shadow hosts.
async function surfaceHit(page, x, y) {
  const { result } = await page.send("Runtime.evaluate", { expression: `(${hitScript})(${x},${y})` });
  const { objectId } = result;
  assert.ok(objectId, "a DOM node was hit");
  try {
    const { node } = await page.send("DOM.describeNode", { objectId, depth: 0 });
    const reply = await page.send("Runtime.callFunctionOn", {
      objectId,
      functionDeclaration: hitScript,
      arguments: [{ value: x }, { value: y }, { value: true }],
      returnByValue: true,
    });
    return { hit: reply.result.value, roots: node.shadowRoots ?? [] };
  } finally {
    await page.send("Runtime.releaseObject", { objectId });
  }
}

const near = (actual, expected, what) =>
  assert.ok(Math.abs(actual - expected) <= 1.5, `${what}: expected about ${expected}, got ${actual}`);

test("legacy overlay bundle assets are deleted and bridge exposes no in-page annotation hooks", () => {
  for (const rel of [
    "../assets/annotation-overlay/inject.js",
    "../assets/annotation-overlay/PROVENANCE.md",
    "./web-anchors.json",
  ]) {
    assert.equal(existsSync(new URL(rel, import.meta.url)), false, `deleted asset must stay absent: ${rel}`);
  }
  for (const forbidden of [
    "__CONN_ANNOTATIONS__",
    "__ANNOTATOR_HOST__",
    "__CONN_CAPTURE_HOOK__",
    "__connAnnotationsChanged",
    "__CONN_OVERLAY_REPLY__",
    "ConnAnnotationOverlay",
    "conn-annotation-host",
    "attachModeSync",
  ]) {
    assert.equal(bridgeSource.includes(forbidden), false, `bridge must not contain ${forbidden}`);
  }
});

test("bridge loads cleanly with no in-page annotation UI while keeping toolbar, Vault autofill, and preview helpers", { skip }, () =>
  withPage(async (page) => {
    await page.evaluate(bridgeSource);
    const globals = await page.evaluate(`({
      hasBridge: Boolean(window.__CONN_GPUI_OVERLAY_BRIDGE__),
      bridgeKeys: Object.keys(window.__CONN_GPUI_OVERLAY_BRIDGE__ || {}).sort(),
      hasAnnotations: "__CONN_ANNOTATIONS__" in window,
      hasAnnotatorHost: "__ANNOTATOR_HOST__" in window,
      hasCaptureHook: "__CONN_CAPTURE_HOOK__" in window,
      hasOverlayGlobal: "ConnAnnotationOverlay" in window,
      hasChangedHook: "__connAnnotationsChanged" in window,
      hasReplyHook: "__CONN_OVERLAY_REPLY__" in window,
      hasOverlayHostEl: Boolean(document.getElementById("conn-annotation-host")),
      markerCount: document.querySelectorAll("[data-annotation-marker]").length,
      laravelHost: window.__LARAVEL_TOOLBAR_HOST__,
    })`);
    assert.equal(globals.hasBridge, true);
    assert.deepEqual(globals.bridgeKeys, [
      "dismissCredentialInline",
      "fillCredential",
      "previewCall",
      "previewEval",
    ]);
    assert.equal(globals.hasAnnotations, false);
    assert.equal(globals.hasAnnotatorHost, false);
    assert.equal(globals.hasCaptureHook, false);
    assert.equal(globals.hasOverlayGlobal, false);
    assert.equal(globals.hasChangedHook, false);
    assert.equal(globals.hasReplyHook, false);
    assert.equal(globals.hasOverlayHostEl, false);
    assert.equal(globals.markerCount, 0);
    assert.equal(globals.laravelHost, "Conn");

    // Vault autofill still works with origin check.
    const fill = await page.evaluate(
      `window.__CONN_GPUI_OVERLAY_BRIDGE__.fillCredential("username", ${JSON.stringify(origin)}, "nick@example.test")`,
    );
    assert.deepEqual(fill, { ok: true, status: "filled" });
    assert.equal(await page.evaluate('document.getElementById("email").value'), "nick@example.test");
    const wrongOrigin = await page.evaluate(
      `window.__CONN_GPUI_OVERLAY_BRIDGE__.fillCredential("username", "https://other.example", "bad")`,
    );
    assert.deepEqual(wrongOrigin, { ok: false, status: "origin_mismatch" });

    // previewCall snapshot still replies over the suppressed console channel.
    await page.evaluate('window.__CONN_GPUI_OVERLAY_BRIDGE__.previewCall("p1", "snapshot", {})');
    await new Promise((resolve) => setTimeout(resolve, 50));
    const reply = page.messages.find((m) => m.type === "previewResult" && m.requestId === "p1");
    assert.ok(reply?.ok, "previewCall snapshot succeeded");
    assert.ok(reply.value.elements.some((el) => el.tag === "button" && el.label === "Page target"));
    assert.equal(
      page.messages.some((m) => m.type === "rpc" || m.type === "mode"),
      false,
      "no removed overlay rpc or mode messages emitted",
    );
  }),
);

test("surface hit returns exact per-element bounds, fixed/modal metadata, and webAnchor geometry", { skip }, () =>
  withPage(async (page) => {
    const target = await page.rect("#page-target");
    const { hit } = await surfaceHit(page, target.cx, target.cy);
    assert.equal(hit.tag, "button");
    assert.equal(hit.selector, "#page-target");
    assert.equal(hit.a11yId, "Page target");
    assert.equal(hit.frameCoordinateSpace, "surface");
    near(hit.frame.x, target.x, "frame.x");
    near(hit.frame.y, target.y, "frame.y");
    near(hit.frame.width, target.width, "frame.width");
    near(hit.frame.height, target.height, "frame.height");
    assert.equal(hit.webAnchor.version, 1);
    assert.equal(hit.webAnchor.pathname, "/pricing");
    assert.equal(hit.webAnchor.selector, "#page-target");
    assert.equal(hit.webAnchor.isFixed, false);
    assert.equal(hit.webAnchor.modal, undefined);

    const fixed = await page.rect("#fixed-bar");
    const fixedHit = await surfaceHit(page, fixed.cx, fixed.cy);
    assert.equal(fixedHit.hit.selector, "#fixed-bar");
    assert.equal(fixedHit.hit.webAnchor.isFixed, true);

    await page.evaluate('document.getElementById("native-modal").showModal()');
    const modalBtn = await page.rect("#in-dialog");
    const modalHit = await surfaceHit(page, modalBtn.cx, modalBtn.cy);
    assert.equal(modalHit.hit.selector, "#in-dialog");
    assert.equal(modalHit.hit.webAnchor.modal, true);
  }, "/pricing"),
);

test("surface hits verify deep paths and keep closed roots identifiable to CDP", { skip }, () =>
  withPage(async (page) => {
    await page.evaluate(`{
      history.replaceState(null, "", "/pricing?token=PRIVATE#details");
      const row = '<section><div><div><div><div><button> Buy   Pro </button></div></div></div></div></section>';
      document.body.innerHTML = '<main>' + row + row + '</main><div id="closed"></div>';
      document.querySelector("#closed").attachShadow({mode:"closed"}).innerHTML = "<button>hidden</button>";
    }`);
    const target = await page.rect("section:nth-child(2) button");
    const { hit } = await surfaceHit(page, target.cx, target.cy);
    assert.equal(hit.webAnchor.pathname, "/pricing");
    assert.equal(hit.webAnchor.text, "Buy Pro");
    assert.match(hit.selector, /section:nth-of-type\(2\)/);
    assert.equal(await page.evaluate(`document.querySelectorAll(${JSON.stringify(hit.selector)}).length`), 1);
    const closed = await page.rect("#closed");
    const host = await surfaceHit(page, closed.x + 4, closed.cy);
    assert.equal(host.hit.selector, "#closed");
    assert.equal(host.roots[0].shadowRootType, "closed");
    // Make the structural selector ambiguous to exercise the final uniqueness check.
    await page.evaluate("document.querySelectorAll = () => [document.body, document.body]");
    const ambiguous = await surfaceHit(page, target.cx, target.cy);
    assert.ok(ambiguous.hit.selector);
    assert.equal(ambiguous.hit.webAnchor, undefined);
  }, "/pricing"),
);

for (const tag of ["form", "img", "iframe"]) {
  test(`surface hit ignores <${tag} name="host">`, { skip, timeout: 20_000 }, () =>
    withPage(async (page) => {
      const named = await page.evaluate(`(() => {
        const element = document.createElement("${tag}");
        element.name = "host";
        document.body.appendChild(element);
        return document.host === element || (element.localName === "iframe" && document.host === element.contentWindow);
      })()`);
      assert.equal(named, true, "the document exposes the named element");
      const target = await page.rect("#page-target");
      const { hit } = await surfaceHit(page, target.cx, target.cy);
      assert.equal(hit.webAnchor.selector, "#page-target");
      assert.equal(hit.webAnchor.isFixed, false);
    }, "/pricing"),
  );
}

test("surface hit follows a scaled iframe inside open shadow DOM", { skip }, () =>
  withPage(async (page) => {
    await page.evaluate(`{
      document.body.innerHTML = '<div id="root"><x-card></x-card><x-card></x-card></div>';
      const root = document.querySelector("x-card:last-child").attachShadow({mode:"open"});
      root.innerHTML = '<iframe style="position:fixed;left:100px;top:80px;transform-origin:0 0;transform:scale(1.5);border:2px solid"></iframe>';
      const doc = root.querySelector("iframe").contentDocument;
      doc.body.innerHTML = '<div id="inner"></div><div style="height:600px"></div>';
      doc.querySelector("#inner").attachShadow({mode:"open"}).innerHTML =
        '<button id="buy" style="position:absolute;left:20px;top:40px;width:100px;height:40px">Buy Pro</button>';
    }`);
    const { hit } = await surfaceHit(page, 170.5, 188);
    const a = hit.webAnchor;
    assert.deepEqual(a.framePath, ["#root > x-card:nth-of-type(2) >>> iframe"]);
    assert.deepEqual(a.shadowPath, ["#inner"]);
    assert.equal(a.text, "Buy Pro");
    assert.equal(a.isFixed, true);
    assert.deepEqual(a.boundingBox, { x: 133, y: 143, width: 150, height: 60 });
    assert.deepEqual([a.fx, a.fy], [0.25, 0.75]);
  }, "/pricing"),
);

test("surface hit rejects stale node when the hit target changes between CDP rounds", { skip }, () =>
  withPage(async (page) => {
    const target = await page.rect("#page-target");
    const { result } = await page.send("Runtime.evaluate", {
      expression: `(${hitScript})(${target.cx},${target.cy})`,
    });
    const { objectId } = result;
    assert.ok(objectId, "round 1 hit #page-target");
    try {
      // Remove the element before round 2 executes, simulating a layout/navigation change mid-hit.
      await page.evaluate('document.getElementById("page-target").remove()');
      const reply = await page.send("Runtime.callFunctionOn", {
        objectId,
        functionDeclaration: hitScript,
        arguments: [{ value: target.cx }, { value: target.cy }, { value: true }],
        returnByValue: true,
      });
      assert.equal(reply.result.value, null, "stale node mismatch must return null");
    } finally {
      await page.send("Runtime.releaseObject", { objectId });
    }
  }, "/pricing"),
);
