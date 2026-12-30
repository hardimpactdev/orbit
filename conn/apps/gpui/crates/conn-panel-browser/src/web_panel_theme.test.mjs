// Renders a real web panel in Dark Ocean with the theme Conn sends, and reads the pixels: a raised
// box, an input and a hovered row have to stand out from the page.
//
// The panel is MCP (`panels/mcp`) on its own development fixture, served by its own Vite. The theme
// is in `fixtures/web-panel-themes.json`, which a Rust test in `web_panel.rs` keeps equal to
// `theme_payload`. It reaches the page as Conn sends it, through `window.__connPanel.setTheme`.
//
// Run from `apps/gpui`, after `bun install --frozen-lockfile` in `panels/mcp`:
//   crates/conn-panel-browser/run-overlay-browser-tests.sh <browser> \
//     crates/conn-panel-browser/src/web_panel_theme.test.mjs
// `CONN_PANEL_SHOT=<file.png>` keeps the capture. Without a browser or the panel's packages it is
// skipped, but never with `CONN_OVERLAY_TEST_REQUIRE=1` (`browser_chrome.mjs`).
import assert from "node:assert/strict";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { launchChrome, skip as noBrowser } from "./browser_chrome.mjs";

const VIEW = { width: 620, height: 760 };
const panel = fileURLToPath(new URL("../../../panels/mcp/", import.meta.url));
const vite = new URL("../../../panels/mcp/node_modules/vite/dist/node/index.js", import.meta.url);
const themes = JSON.parse(readFileSync(new URL("./fixtures/web-panel-themes.json", import.meta.url), "utf8"));
const theme = themes["dark-ocean"].now;

const installed = existsSync(vite);
if (!installed && process.env.CONN_OVERLAY_TEST_REQUIRE === "1") {
  throw new Error("CONN_OVERLAY_TEST_REQUIRE=1: run `bun install --frozen-lockfile` in panels/mcp first");
}
const skip = noBrowser || (installed ? false : "needs the packages of panels/mcp");

function contrast(a, b) {
  const luminance = (rgb) => {
    const [r, g, b] = rgb.map((byte) => {
      const c = byte / 255;
      return c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
    });
    return 0.2126 * r + 0.7152 * g + 0.0722 * b;
  };
  const [low, high] = [luminance(a), luminance(b)].sort((x, y) => x - y);
  return (high + 0.05) / (low + 0.05);
}
const hex = (rgb) => `#${rgb.map((byte) => byte.toString(16).padStart(2, "0")).join("")}`;

test("a raised box, an input and a hovered row stand out from a dark panel's page", { skip, timeout: 90_000 }, async (t) => {
  const cacheDir = mkdtempSync(join(tmpdir(), "conn-panel-theme-"));
  const { createServer } = await import(vite);
  const server = await createServer({
    root: panel,
    configFile: join(panel, "vite.config.ts"),
    cacheDir,
    logLevel: "error",
    server: { host: "127.0.0.1", port: 0, strictPort: false, hmr: false },
  });
  t.after(async () => {
    await server.close();
    rmSync(cacheDir, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
  });
  await server.listen();
  const browser = await launchChrome(VIEW);
  t.after(() => browser.close());

  const { targetId } = await browser.cdp.send("Target.createTarget", { url: "about:blank" });
  const { sessionId } = await browser.cdp.send("Target.attachToTarget", { targetId, flatten: true });
  const send = (method, params) => browser.cdp.send(method, params, sessionId);
  const evaluate = async (expression) => {
    const result = await send("Runtime.evaluate", { expression, returnByValue: true, awaitPromise: true });
    if (result.exceptionDetails) {
      throw new Error(result.exceptionDetails.exception?.description ?? result.exceptionDetails.text);
    }
    return result.result.value;
  };
  const until = async (what, expression) => {
    const deadline = Date.now() + 30_000;
    while (!(await evaluate(`Boolean(${expression})`))) {
      if (Date.now() > deadline) throw new Error(`the panel never showed ${what}`);
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
  };
  await send("Page.enable");
  await send("Emulation.setDeviceMetricsOverride", { ...VIEW, deviceScaleFactor: 1, mobile: false });
  await send("Page.navigate", { url: `http://127.0.0.1:${server.httpServer.address().port}/?fixture=1` });

  // The panel connects to its fixture server and shows a tool's form.
  await until("its bar", `window.__connPanel && document.querySelector(".mcp-connect")`);
  await evaluate(`window.__connPanel.setTheme(${JSON.stringify(theme)})`);
  await evaluate(`document.querySelector(".mcp-connect").click()`);
  const playground = `[...document.querySelectorAll("button")].find((b) => b.textContent.trim() === "Playground" && b.offsetWidth)`;
  await until("a tool", playground);
  await evaluate(`${playground}.click()`);
  await until("an input", `[...document.querySelectorAll(".text-line")].some((e) => e.offsetWidth)`);

  // A point in the fill of each: beside its text, inside its line.
  const at = await evaluate(`(() => {
    const seen = (selector) => [...document.querySelectorAll(selector)].filter((e) => e.offsetWidth);
    const row = seen('.mcp-items-list button:not([aria-pressed="true"])')[0].getBoundingClientRect();
    const last = seen(".mcp-items-list button").at(-1).getBoundingClientRect();
    const box = seen(".panel-bar-field")[0].getBoundingClientRect();
    const input = seen(".text-line")[0].getBoundingClientRect();
    return {
      page: [last.left + 20, last.bottom + 40],
      "raised box": [box.left + 12, box.top + 4],
      input: [input.left + 4, input.top + input.height / 2],
      "hovered row": [row.left + 5, row.top + row.height / 2],
    };
  })()`);
  const [x, y] = at["hovered row"];
  await send("Input.dispatchMouseEvent", { type: "mouseMoved", x, y });
  await until("a hovered row", `document.querySelector('.mcp-items-list button:hover')`);

  const { data } = await send("Page.captureScreenshot", { format: "png" });
  if (process.env.CONN_PANEL_SHOT) writeFileSync(process.env.CONN_PANEL_SHOT, Buffer.from(data, "base64"));
  const pixels = await evaluate(`(async () => {
    const image = new Image();
    image.src = "data:image/png;base64,${data}";
    await image.decode();
    const canvas = Object.assign(document.createElement("canvas"), { width: image.width, height: image.height });
    const context = canvas.getContext("2d", { colorSpace: "srgb" });
    context.drawImage(image, 0, 0);
    return Object.entries(${JSON.stringify(at)}).map(([name, [x, y]]) =>
      [name, [...context.getImageData(Math.floor(x), Math.floor(y), 1, 1).data].slice(0, 3)]);
  })()`);
  const { page, ...shapes } = Object.fromEntries(pixels);
  t.diagnostic(`page ${hex(page)}`);
  assert.equal(hex(page), theme.vars["--background"], "the page is the colour that was sent");
  for (const [name, fill] of Object.entries(shapes)) {
    const shown = contrast(fill, page);
    t.diagnostic(`${name} ${hex(fill)} ${shown.toFixed(2)}:1`);
    assert.ok(shown >= 1.1, `${name} ${hex(fill)} on ${hex(page)}: ${shown.toFixed(2)}:1`);
  }
});
