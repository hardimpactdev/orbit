// Regression tests for run-overlay-browser-tests.sh, the required CI run of the annotation overlay
// browser tests. No browser needed: node --test crates/conn-panel-browser/src/overlay_browser_runner.test.mjs
// from apps/gpui. The runner must fail closed on a missing browser, a missing WebSocket, zero cases
// and skipped cases, and pass only when every case ran and passed.
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, rmSync, unlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test, { after } from "node:test";
import { fileURLToPath } from "node:url";
import { signalGroup, stopGroup } from "./browser_process.mjs";

const runner = fileURLToPath(new URL("../run-overlay-browser-tests.sh", import.meta.url));
const suite = fileURLToPath(new URL("./browser_annotation_overlay.test.mjs", import.meta.url));
const dir = mkdtempSync(join(tmpdir(), "overlay-runner-"));
after(() => rmSync(dir, { recursive: true, force: true }));

// An executable that is not a browser: the suite's required-mode checks run before any launch.
const notBrowser = join(dir, "not-a-browser");
writeFileSync(notBrowser, "#!/bin/sh\nexit 1\n", { mode: 0o755 });

function fixture(name, body) {
  const path = join(dir, name);
  writeFileSync(path, `import test from "node:test";\n${body}\n`);
  return path;
}

function run(args, env = {}) {
  const result = spawnSync("bash", [runner, ...args], {
    encoding: "utf8",
    env: { ...process.env, CONN_OVERLAY_TEST_CHROME: "", CONN_OVERLAY_TEST_REQUIRE: "", ...env },
  });
  return { status: result.status, output: result.stdout + result.stderr };
}

test("no browser: the runner refuses before running anything", () => {
  for (const browser of ["", join(dir, "missing"), dir]) {
    const { status, output } = run([browser]);
    assert.equal(status, 1, output);
    assert.match(output, /no browser at/);
  }
});

test("the real suite in required mode fails without WebSocket instead of skipping", () => {
  const { status, output } = run([notBrowser], { NODE_OPTIONS: "--no-experimental-websocket" });
  assert.equal(status, 1, output);
  assert.match(output, /this Node has no WebSocket/);
  assert.doesNotMatch(output, /# SKIP/);
});

test("the real suite in required mode accepts only the browser the runner names", () => {
  const code = `process.env.CONN_OVERLAY_TEST_REQUIRE = "1"; process.env.CONN_OVERLAY_TEST_CHROME = ${JSON.stringify(join(dir, "missing"))}; await import(${JSON.stringify(suite)});`;
  const result = spawnSync(process.execPath, ["--input-type=module", "-e", code], { encoding: "utf8" });
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /CONN_OVERLAY_TEST_CHROME must name a browser/);
});

test("zero cases, skipped cases, todo cases and failures fail the run", () => {
  const cases = {
    "empty.test.mjs": ["", /no test case ran/],
    "skipped.test.mjs": ['test("a", () => {});\ntest("b", { skip: "no browser" }, () => {});', /1 skipped and 0 todo of 2/],
    "todo.test.mjs": ['test("a", { todo: true }, () => {});', /0 skipped and 1 todo of 1/],
    "failing.test.mjs": ['test("a", () => { throw new Error("boom"); });', /the suite exited 1/],
  };
  for (const [name, [body, reason]] of Object.entries(cases)) {
    const { status, output } = run([notBrowser, fixture(name, body)]);
    assert.equal(status, 1, `${name}: ${output}`);
    assert.match(output, reason, name);
  }
});

test("every case ran and passed: the runner passes and names the browser", () => {
  const { status, output } = run([notBrowser, fixture("pass.test.mjs", 'test("a", () => {});\ntest("b", () => {});')]);
  assert.equal(status, 0, output);
  assert.match(output, /2 of 2 passed with .*not-a-browser/);
});

// The suite's Chrome teardown (browser_process.mjs), with a fake browser whose helper outlives the main
// process and keeps writing to the profile, as Chrome's helpers can.
const fakeBrowser = join(dir, "fake-browser");
writeFileSync(fakeBrowser, `#!/bin/bash
p="$1"
write() { mkdir -p "$p/Default" && : > "$p/Default/$1"; }
if [ "$2" = stubborn ]; then
  ( trap '' TERM; while :; do write s; sleep 0.01; done ) &
else
  ( trap 'for i in $(seq 30); do write late$i; sleep 0.01; done; exit 0' TERM; while :; do write w; sleep 0.01; done ) &
fi
trap 'exit 0' TERM
wait
`, { mode: 0o755 });

async function startFake(mode = "") {
  const profile = mkdtempSync(join(dir, "profile-"));
  const child = spawn(fakeBrowser, [profile, mode], { stdio: "ignore", detached: true });
  while (!existsSync(join(profile, "Default"))) await new Promise((resolve) => setTimeout(resolve, 10));
  return { child, profile };
}
const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

test("teardown: the profile is removed only after every browser process is gone", async () => {
  const { child, profile } = await startFake();
  await stopGroup(child);
  assert.equal(signalGroup(child, 0), false);
  rmSync(profile, { recursive: true });
  await pause(100);
  assert.equal(existsSync(profile), false, "a browser process wrote to the profile after teardown");
});

async function appears(path, ms = 2_000) {
  for (const deadline = Date.now() + ms; Date.now() < deadline; await pause(10)) if (existsSync(path)) return true;
  return false;
}

test("teardown: stopping only the main process leaves a writer behind (the race this guards)", async () => {
  const { child, profile } = await startFake();
  const exited = new Promise((resolve) => child.once("exit", resolve));
  child.kill();
  await exited;
  // Removed after the main process exited, the helper's file comes back: it still writes.
  const marker = join(profile, "Default", "w");
  if (existsSync(marker)) unlinkSync(marker);
  assert.ok(await appears(marker), "the helper did not write after its parent exited");
  await stopGroup(child);
  rmSync(profile, { recursive: true, force: true });
});

// The suite's process interrupted by Ctrl-C or SIGTERM: forwardSignals stops only its own browser group,
// and the process still ends by that signal. Without it the detached group would outlive the run.
const interrupted = join(dir, "interrupted.mjs");
writeFileSync(interrupted, `import { spawn } from "node:child_process";
import { forwardSignals } from ${JSON.stringify(new URL("./browser_process.mjs", import.meta.url).href)};
const child = spawn(${JSON.stringify(fakeBrowser)}, [process.argv[2]], { stdio: "ignore", detached: true });
if (process.argv[3] === "forward") forwardSignals(child);
console.log(child.pid);
setInterval(() => {}, 1_000);
`);

async function interrupt(signal, mode) {
  const profile = mkdtempSync(join(dir, "profile-"));
  const run = spawn(process.execPath, [interrupted, profile, mode], { stdio: ["ignore", "pipe", "inherit"] });
  const pid = Number(await new Promise((resolve) => run.stdout.once("data", (data) => resolve(String(data).trim()))));
  while (!existsSync(join(profile, "Default"))) await pause(10);
  const ended = new Promise((resolve) => run.once("exit", (code, sig) => resolve({ code, sig })));
  run.kill(signal);
  return { ...(await ended), group: { pid }, profile };
}

test("interruption: SIGINT and SIGTERM stop the owned browser group and keep their exit", async () => {
  // A browser group this run does not own must survive.
  const bystander = spawn("sleep", ["30"], { stdio: "ignore", detached: true });
  for (const signal of ["SIGINT", "SIGTERM"]) {
    const { code, sig, group, profile } = await interrupt(signal, "forward");
    assert.deepEqual({ code, sig }, { code: null, sig: signal });
    let gone = false;
    for (const deadline = Date.now() + 2_000; !(gone = !signalGroup(group, 0)) && Date.now() < deadline; ) await pause(10);
    assert.ok(gone, `${signal}: the browser group outlived the interrupted run`);
    rmSync(profile, { recursive: true, force: true });
  }
  assert.equal(signalGroup(bystander, 0), true);
  await stopGroup(bystander);
});

test("interruption: without forwarding, the detached group outlives the run (the regression this guards)", async () => {
  const { sig, group, profile } = await interrupt("SIGTERM", "");
  assert.equal(sig, "SIGTERM");
  await pause(100);
  assert.equal(signalGroup(group, 0), true);
  signalGroup(group, "SIGKILL");
  rmSync(profile, { recursive: true, force: true });
});

test("teardown: a helper that ignores SIGTERM is killed within the bound", async () => {
  const { child, profile } = await startFake("stubborn");
  const start = Date.now();
  await stopGroup(child, { term: 200, grace: 2_000 });
  assert.equal(signalGroup(child, 0), false);
  assert.ok(Date.now() - start < 2_000, `took ${Date.now() - start} ms`);
  rmSync(profile, { recursive: true });
});

test("teardown: no wait when the browser stops at once or is already gone", async () => {
  const quick = spawn("sleep", ["30"], { stdio: "ignore", detached: true });
  let start = Date.now();
  await stopGroup(quick);
  assert.ok(Date.now() - start < 500, `took ${Date.now() - start} ms`);
  const gone = spawn("true", [], { stdio: "ignore", detached: true });
  await new Promise((resolve) => gone.once("exit", resolve));
  start = Date.now();
  await stopGroup(gone);
  assert.ok(Date.now() - start < 100, `took ${Date.now() - start} ms`);
  await stopGroup(undefined);
});
