// Compares what web panels show with the colours Conn sends now with what they showed with the
// colours it sent before the page had the card's colour. Every text, icon and line of the panels'
// own components, at rest, hovered, focused and both, with toggles as they are and switched on, in
// every bundled theme with and without Reduce Transparency, keeps the contrast it had.
//
// The colours are the CSS in `fixtures/web-panel-themes.json`, which a Rust test in `web_panel.rs`
// keeps equal to what is sent. This test knows nothing of how they were chosen: it reads computed
// styles of the real stylesheets and composites them itself.
//
// Run from `apps/gpui`, after `bun install --frozen-lockfile` in the four panels:
//   crates/conn-panel-browser/run-overlay-browser-tests.sh <browser> \
//     crates/conn-panel-browser/src/web_panel_contrast.test.mjs
import assert from "node:assert/strict";
import { existsSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test, { after, before } from "node:test";
import { fileURLToPath } from "node:url";
import { launchChrome, skip as noBrowser } from "./browser_chrome.mjs";
import { PAGES } from "./web_panel_contrast_pages.mjs";
import { installProbe } from "./web_panel_contrast_probe.mjs";

const panels = new URL("../../../panels/", import.meta.url);
const vite = (panel) => new URL(`${panel}/node_modules/vite/dist/node/index.js`, panels);
const themes = JSON.parse(readFileSync(new URL("./fixtures/web-panel-themes.json", import.meta.url), "utf8"));

const missing = Object.keys(PAGES).filter((panel) => !existsSync(vite(panel)));
if (missing.length && process.env.CONN_OVERLAY_TEST_REQUIRE === "1") {
  throw new Error(`CONN_OVERLAY_TEST_REQUIRE=1: run \`bun install --frozen-lockfile\` in ${missing.join(", ")} first`);
}
const skip = noBrowser || (missing.length ? `needs the packages of ${missing.join(", ")}` : false);

let browser;
const profiles = [];
before(async () => {
  if (!skip) browser = await launchChrome({ width: 900, height: 1200 });
});
after(async () => {
  await browser?.close();
  for (const dir of profiles) rmSync(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
});

/** Opens a page of a panel, with the scratch module of `PAGES` mounted beside the panel itself. */
async function open(panel, { query, ready, mount }, t) {
  const cacheDir = mkdtempSync(join(tmpdir(), "conn-panel-contrast-"));
  profiles.push(cacheDir);
  const { createServer } = await import(vite(panel));
  const root = fileURLToPath(new URL(`${panel}/`, panels));
  const server = await createServer({
    root,
    configFile: join(root, "vite.config.ts"),
    cacheDir,
    logLevel: "error",
    server: { host: "127.0.0.1", port: 0, strictPort: false, hmr: false },
    plugins: [
      {
        name: "contrast-page",
        resolveId: (id) => (id === "/@contrast.js" ? id : null),
        load: (id) => (id === "/@contrast.js" ? mount : null),
      },
    ],
  });
  t.after(() => server.close());
  await server.listen();
  const { targetId } = await browser.cdp.send("Target.createTarget", { url: "about:blank" });
  const { sessionId } = await browser.cdp.send("Target.attachToTarget", { targetId, flatten: true });
  const evaluate = async (expression) => {
    const result = await browser.cdp.send("Runtime.evaluate", { expression, returnByValue: true, awaitPromise: true }, sessionId);
    if (result.exceptionDetails) {
      throw new Error(result.exceptionDetails.exception?.description ?? result.exceptionDetails.text);
    }
    return result.result.value;
  };
  await browser.cdp.send("Page.enable", {}, sessionId);
  await browser.cdp.send("Page.addScriptToEvaluateOnNewDocument", { source: `window.__errors = []; addEventListener("error", (e) => window.__errors.push(String(e.error?.stack ?? e.message)));` }, sessionId);
  const until = async (expression) => {
    const deadline = Date.now() + 15_000;
    while (!(await evaluate(`Boolean(${expression})`))) {
      if (Date.now() > deadline) throw new Error(`${panel}${query}: never ${expression}\n${(await evaluate("window.__errors")).join("\n").slice(0, 600)}`);
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
  };
  const size = { width: 900, height: 1200, deviceScaleFactor: 1, mobile: false };
  await browser.cdp.send("Emulation.setDeviceMetricsOverride", size, sessionId);
  await browser.cdp.send("Page.navigate", { url: `http://127.0.0.1:${server.httpServer.address().port}/${query}` }, sessionId);
  await until(`document.querySelector("#root *")`);
  for (const step of ready) {
    if (step.until) await until(step.until);
    if (step.run) await evaluate(`${step.run};1`);
  }
  await evaluate(`import("/@contrast.js").then(() => 1)`);
  await until(`window.__mounted && window.__mounted.querySelectorAll("*").length > 20`);
  await evaluate(`(${installProbe})();1`);
  return evaluate;
}

for (const [panel, pages] of Object.entries(PAGES)) {
  test(`${panel}: text, icons and lines keep their contrast`, { skip, timeout: 120_000 }, async (t) => {
    const lost = new Map();
    const limit = new Map();
    let compared = 0;
    await Promise.all(
      pages.map(async (page) => {
        const evaluate = await open(panel, page, t);
        for (const state of ["rest", "hover", "focus", "hover focus"]) {
          for (const on of [false, true]) {
            const found = await evaluate(`window.__probe(${JSON.stringify({ themes, state, on })})`);
            compared += found.compared;
            for (const [to, from] of [
              [lost, found.lost],
              [limit, found.limit],
            ]) {
              for (const [key, entry] of from) if (!to.has(key) || to.get(key).share > entry.share) to.set(key, entry);
            }
          }
        }
      }),
    );
    t.diagnostic(`${compared} comparisons`);
    assert.ok(compared > 10_000, "the page was compared");
    for (const [key, { text }] of limit) t.diagnostic(`at the limit: ${key} ${text}`);
    const list = [...lost].sort((a, b) => a[1].share - b[1].share).map(([key, { text }]) => `${key} ${text}`);
    assert.deepEqual(list, []);
  });
}
