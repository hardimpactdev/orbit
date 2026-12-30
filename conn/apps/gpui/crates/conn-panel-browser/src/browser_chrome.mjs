// Finds and starts headless Chrome for the browser tests, and speaks the DevTools protocol to it.
//
// `CONN_OVERLAY_TEST_CHROME` names the binary. Without a browser `skip` says why. With
// `CONN_OVERLAY_TEST_REQUIRE=1` (CI, through `run-overlay-browser-tests.sh`) this module throws instead.
import { spawn } from "node:child_process";
import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { forwardSignals, signalGroup, stopGroup } from "./browser_process.mjs";

const chromePath = [
  process.env.CONN_OVERLAY_TEST_CHROME,
  process.env.CHROME_PATH,
  "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
  "/Applications/Chromium.app/Contents/MacOS/Chromium",
  "/usr/bin/google-chrome",
  "/usr/bin/chromium",
  "/usr/bin/chromium-browser",
].find((path) => path && existsSync(path));
export const skip =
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

/** Starts Chrome with a profile of its own. `close` stops it and removes the profile. */
export async function launchChrome(view) {
  const profile = mkdtempSync(join(tmpdir(), "conn-browser-hit-test-"));
  const chrome = spawn(
    chromePath,
    [
      // A Linux container has no user namespaces for Chrome's sandbox (an Orbit Instance turns them
      // off). The browser only loads the tests' own pages from 127.0.0.1.
      ...(process.platform === "linux" ? ["--no-sandbox"] : []),
      "--headless=new",
      "--remote-debugging-port=0",
      `--user-data-dir=${profile}`,
      "--no-first-run",
      "--no-default-browser-check",
      "--disable-extensions",
      "--hide-scrollbars",
      `--window-size=${view.width},${view.height}`,
      "about:blank",
    ],
    { stdio: ["ignore", "ignore", "pipe"], detached: true },
  );
  const kill = () => signalGroup(chrome, "SIGKILL");
  if (chrome.pid) process.once("exit", kill);
  const unforward = forwardSignals(chrome);
  const discard = async () => {
    await stopGroup(chrome);
    process.removeListener("exit", kill);
    unforward();
    rmSync(profile, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
  };
  let socket;
  try {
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
    socket = new WebSocket(endpoint);
    await new Promise((resolve, reject) => {
      socket.addEventListener("open", resolve, { once: true });
      socket.addEventListener("error", () => reject(new Error("No DevTools connection")), { once: true });
    });
  } catch (error) {
    await discard();
    throw error;
  }
  const cdp = new Cdp(socket);
  return {
    cdp,
    async close() {
      cdp.socket.close();
      await discard();
    },
  };
}
