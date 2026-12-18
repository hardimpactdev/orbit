import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

const login = "claude_result_is_error/claudeAgent";
const usage = "usage_limit/claudeAgent";
const unsupported = ["kiro", "acpRegistry", "fx", "cursor", "opencode", "muse", "pi"].map((d) => "example/" + d);
const variants = [login, usage, ...unsupported];
const result = (variant, status = "passed") => ({
  title: "runs " + variant + " through OrchestratorV2 using deterministic replay",
  status,
  failureMessages: status === "failed" ? ["actual assertion failure"] : [],
});
const report = (...assertionResults) => ({ testResults: [{ assertionResults }] });

// Exercise the CLI and the real expected-failure list without Cargo or an upstream install.
// The stand-in writes the same three files as Vitest and the generated replay test, and keeps
// a copy of the generated test as `apps/server/generated.test.ts`. `harnesses` are the replay
// harness files in the adapters folder: current names by default (upstream #55591).
const ADAPTERS = "apps/server/src/orchestration-v2/Adapters";
function runner(t, harnesses = ["ClaudeAdapter.testkit.ts", "CodexAdapter.testkit.ts"]) {
  const root = mkdtempSync(join(tmpdir(), "conn-replay-test-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  for (const dir of ["packages/contracts", "apps/server/testkit", ADAPTERS, "node_modules/vite-plus/bin", "conn-server"]) {
    mkdirSync(join(root, dir), { recursive: true });
  }
  writeFileSync(join(root, "packages/contracts/package.json"), "{}");
  writeFileSync(join(root, "apps/server/testkit/ProviderReplayFixtures.ts"), "");
  for (const file of harnesses) writeFileSync(join(root, ADAPTERS, file), "");
  writeFileSync(join(root, "conn-server/t3_fixture_replay"), "", { mode: 0o700 });
  writeFileSync(join(root, "node_modules/vite-plus/bin/vp"), `
    const fs = require("node:fs");
    const dir = require("node:path").dirname(process.argv.find(arg => arg.startsWith("--outputFile=")).split("=")[1]);
    fs.copyFileSync(process.argv.find(arg => arg.endsWith(".tmp.test.ts")), "generated.test.ts");
    const data = JSON.parse(fs.readFileSync("input.json"));
    for (const [file, value] of Object.entries(data.files)) {
      fs.writeFileSync(dir + "/" + file, typeof value === "string" ? value : JSON.stringify(value));
    }
    process.exitCode = data.status;
  `);
  const env = {
    PATH: process.env.PATH, HOME: root, TMPDIR: root, CONN_CHECK_BINARIES: root,
    CONN_T3_CHECKOUT: root, GIT_CONFIG_GLOBAL: "/dev/null", GIT_CONFIG_NOSYSTEM: "1",
  };
  const git = (...args) => execFileSync("git", args, { cwd: root, env });
  git("init", "--quiet");
  git("remote", "add", "origin", "https://github.com/pingdotgg/t3code.git");
  git("add", "packages", "apps");
  git("-c", "user.name=Test", "-c", "user.email=replay@example.test", "commit", "-qm", "testkit");
  git("update-ref", "refs/remotes/origin/main", "HEAD");
  const run = (only, evidence = {}) => {
    const files = {
      "variants.json": variants,
      "report.json": report(result(usage)),
      ...evidence.files,
    };
    writeFileSync(join(root, "apps/server/input.json"), JSON.stringify({ files, status: evidence.status ?? 0 }));
    const args = Array.isArray(only) ? only : only === null ? [] : ["--only", only];
    const run = spawnSync(process.execPath, [join(import.meta.dirname, "check.mjs"), ...args], {
      encoding: "utf8",
      env,
    });
    assert.ifError(run.error);
    return run;
  };
  run.generated = () => readFileSync(join(root, "apps/server/generated.test.ts"), "utf8");
  return run;
}

function missing(run, reason) {
  assert.equal(run.status, 2, run.stdout + run.stderr);
  assert.match(run.stderr, /MISSING COVERAGE/);
  assert.match(run.stderr, reason);
  assert.doesNotMatch(run.stdout, /ok:|0 of 0/);
}

test("exact, wildcard and default selections require actual coverage", (t) => {
  const run = runner(t);
  const pass = run(usage);
  assert.equal(pass.status, 0, pass.stderr);
  assert.match(pass.stdout, /1 of 1/);
  assert.match(pass.stderr, /ThreadMergeBack/);
  missing(run("usage_limit/claudeagent"), /usage_limit\/claudeagent/);
  missing(run("*/absent"), /\*\/absent/);
  missing(run(["--only"]), /--only/);
  missing(run(["--only", usage, "--only", login]), /--only/);
  missing(run(""), /--only/);
  missing(run(["--only", "--keep"]), /--only/);
  missing(run("thread_merge_back_siblings/codex"), /thread_merge_back_siblings\/codex/);
  missing(run("*/claudeAgent"), /claude_result_is_error/);
  missing(run(null, { files: { "variants.json": [] } }), /variants|claude_result_is_error/);
  missing(run(null, { files: { "variants.json": [usage] } }), /claude_result_is_error/);
});

test("incomplete or malformed runs retain the work path and identify the gap", (t) => {
  const run = runner(t);
  for (const value of [
    undefined, "{", null, {}, { testResults: {} }, { testResults: [null] },
    report(), report(null), report(result(usage, "skipped")), report(result(usage), result(usage)),
    report({ ...result(usage), failureMessages: 1 }), report(result("other/codex")),
    { ...report(result(usage)), numTotalTests: 0 }, { ...report(result(usage)), success: false },
    { testResults: [{ status: "failed", assertionResults: [result(usage)] }] },
  ]) {
    const gap = run(usage, { files: { "report.json": value } });
    missing(gap, /report.json|Vitest|usage_limit/);
    assert.match(gap.stderr, /work folder:/);
  }
  for (const value of [undefined, "{", {}, [null], [usage, usage]]) {
    missing(run(usage, { files: { "variants.json": value } }), /variants.json/);
  }
  missing(run(usage, { status: 1 }), /Vitest/);
  missing(run(usage, { status: 2 }), /Vitest/);
});

test("only a passing 401 needs exact comparison evidence", (t) => {
  const run = runner(t);
  for (const value of [undefined, "{", null, {}, { actual: "other", expected: "other" }]) {
    missing(run(login, { files: { "report.json": report(result(login)), "claude-401.json": value } }), /claude-401.json/);
  }
  const failure = run(login, { status: 1, files: { "report.json": report(result(login, "failed")) } });
  assert.equal(failure.status, 1, failure.stderr);
  assert.match(failure.stdout, /FAILS, NOT LISTED.*actual assertion failure/);
});

test("expected failures, unexpected passes and stale entries stay visible", (t) => {
  const run = runner(t);
  const failed = { status: 1, files: { "report.json": report(result(unsupported[0], "failed")) } };
  assert.equal(run("*/kiro", failed).status, 0);
  const passed = run("*/kiro", { files: { "report.json": report(result(unsupported[0])) } });
  assert.equal(passed.status, 1);
  assert.match(passed.stdout, /PASSES BUT LISTED/);
  const stale = run(usage, { files: { "variants.json": [usage] } });
  assert.equal(stale.status, 1);
  assert.match(stale.stdout, /LISTED, NO SUCH VARIANT/);
});

test("default and driver runs count only the selected variants and accept exact 401 evidence", (t) => {
  const run = runner(t);
  const actual = "Claude could not authenticate. For subscription login, run `claude auth login` on this environment's machine, then start a new thread. For API-key authentication, check this instance's configured credentials.";
  const files = {
    "report.json": report(result(login), result(usage), ...unsupported.map((name) => result(name, "failed"))),
    "claude-401.json": { actual, expected: actual },
  };
  const all = run(null, { files, status: 1 });
  assert.equal(all.status, 0, all.stderr);
  assert.match(all.stdout, /2 of 9/);
  assert.doesNotMatch(all.stdout, /INTENTIONAL DIFF/);
  files["claude-401.json"].expected = actual.replace("For subscription login, run", "Sign in to Claude Code in this provider's settings, or run");
  const driver = run("*/claudeAgent", { files, status: 1 });
  assert.equal(driver.status, 0, driver.stderr);
  assert.match(driver.stdout, /2 of 2/);
  assert.match(driver.stdout, /INTENTIONAL DIFF/);
});

test("the replay harnesses resolve with or without the V2 suffix (upstream #55591)", (t) => {
  const current = runner(t);
  assert.equal(current(usage).status, 0);
  assert.match(current.generated(), /from "\.\.\/src\/orchestration-v2\/Adapters\/ClaudeAdapter\.testkit\.ts"/);
  assert.match(current.generated(), /from "\.\.\/src\/orchestration-v2\/Adapters\/CodexAdapter\.testkit\.ts"/);

  const legacy = runner(t, ["ClaudeAdapterV2.testkit.ts", "CodexAdapterV2.testkit.ts"]);
  assert.equal(legacy(usage).status, 0);
  assert.match(legacy.generated(), /Adapters\/ClaudeAdapterV2\.testkit\.ts"/);
  assert.match(legacy.generated(), /Adapters\/CodexAdapterV2\.testkit\.ts"/);
  // Grok's harness is optional: T3 retired it (#46363).
  assert.doesNotMatch(legacy.generated(), /GrokOrchestratorReplayHarness }/);

  missing(runner(t, ["CodexAdapter.testkit.ts"])(usage), /No upstream T3 adapter module .*ClaudeAdapter\.testkit\.ts/);
  missing(
    runner(t, ["ClaudeAdapter.testkit.ts", "ClaudeAdapterV2.testkit.ts", "CodexAdapter.testkit.ts"])(usage),
    /Ambiguous upstream T3 adapter/,
  );
});
