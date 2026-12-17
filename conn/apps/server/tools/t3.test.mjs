import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";

import { t3Export } from "./t3-exports.mjs";
import {
  t3AdapterModule,
  t3OptionalServerModule,
  t3ServerFixtureFile,
  t3ServerRelativeImport,
  t3ServerTestkitDir,
  t3ServerTestkitFixturesDir,
  t3VpBin,
} from "./t3.mjs";

function makeUpstreamCheckout(t, files = {}) {
  const checkout = mkdtempSync(join(tmpdir(), "conn-audit-checkout-"));
  t.after(() => rmSync(checkout, { recursive: true, force: true }));
  const env = {
    PATH: process.env.PATH,
    HOME: checkout,
    GIT_CONFIG_GLOBAL: "/dev/null",
    GIT_CONFIG_NOSYSTEM: "1",
    CONN_T3_CHECKOUT: checkout,
  };
  const git = (...args) => execFileSync("git", args, { cwd: checkout, env });
  git("init", "--quiet");
  git("config", "user.name", "Audit fixture");
  git("config", "user.email", "audit@example.test");
  git("remote", "add", "origin", "https://github.com/pingdotgg/t3code.git");
  const allFiles = { "packages/contracts/package.json": "{}\n", ...files };
  for (const [rel, content] of Object.entries(allFiles)) {
    const full = join(checkout, rel);
    mkdirSync(join(full, ".."), { recursive: true });
    writeFileSync(full, content);
  }
  git("add", ".");
  git("commit", "--quiet", "-m", "upstream");
  git("update-ref", "refs/remotes/origin/main", "HEAD");
  return { checkout, env, git };
}

test("provider comparisons require a clean revision from upstream main", (t) => {
  const { checkout, env, git } = makeUpstreamCheckout(t);
  const select = () => spawnSync(process.execPath, [join(import.meta.dirname, "t3.mjs")], { env, encoding: "utf8" });
  const contract = join(checkout, "packages/contracts/package.json");
  assert.equal(select().status, 0);

  writeFileSync(contract, '{"modified":true}\n');
  assert.match(select().stderr, /tracked changes/i);
  git("commit", "--quiet", "-am", "local commit");
  assert.match(select().stderr, /upstream main/i);
  git("checkout", "--quiet", "--detach", "origin/main");
  git("remote", "set-url", "origin", "https://github.com/nckrtl/conn.git");
  assert.match(select().stderr, /pingdotgg\/t3code/);
});

test("t3.mjs runs as CLI entry point when invoked through a symlinked path", (t) => {
  const dir = mkdtempSync(join(tmpdir(), "conn-audit-symlink-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const link = join(dir, "tools-link");
  symlinkSync(import.meta.dirname, link);
  const run = spawnSync(process.execPath, [join(link, "t3.mjs")], {
    env: { PATH: process.env.PATH },
    encoding: "utf8",
  });
  assert.equal(run.status, 2);
  assert.match(run.stderr, /CONN_T3_CHECKOUT/);
});

test("resolves current (#55708) and historical testkit fixture layouts and relative imports", (t) => {
  const current = makeUpstreamCheckout(t, {
    "apps/server/testkit/ProviderReplayFixtures.ts": "export {};\n",
    "apps/server/testkit/fixtures/index.ts": "export const ORCHESTRATOR_REPLAY_FIXTURES = [];\n",
    "apps/server/testkit/fixtures/simple/codex_transcript.ndjson": "{}\n",
  });
  const currentTestkit = t3ServerTestkitDir(current.checkout);
  assert.equal(currentTestkit, join(current.checkout, "apps/server/testkit"));
  assert.equal(t3ServerTestkitFixturesDir(current.checkout), join(current.checkout, "apps/server/testkit/fixtures"));
  assert.equal(
    t3ServerFixtureFile("simple/codex_transcript.ndjson", current.checkout),
    join(current.checkout, "apps/server/testkit/fixtures/simple/codex_transcript.ndjson"),
  );
  assert.equal(
    t3ServerRelativeImport(currentTestkit, "src/orchestration-v2/Adapters/CodexAdapterV2.ts", current.checkout),
    "../src/orchestration-v2/Adapters/CodexAdapterV2.ts",
  );
  assert.equal(t3ServerRelativeImport(currentTestkit, "src/config.ts", current.checkout), "../src/config.ts");

  const historical = makeUpstreamCheckout(t, {
    "apps/server/src/orchestration-v2/testkit/ProviderReplayFixtures.ts": "export {};\n",
    "apps/server/src/orchestration-v2/testkit/fixtures/index.ts": "export const ORCHESTRATOR_REPLAY_FIXTURES = [];\n",
    "apps/server/src/orchestration-v2/testkit/fixtures/simple/codex_transcript.ndjson": "{}\n",
  });
  const historicalTestkit = t3ServerTestkitDir(historical.checkout);
  assert.equal(historicalTestkit, join(historical.checkout, "apps/server/src/orchestration-v2/testkit"));
  assert.equal(
    t3ServerTestkitFixturesDir(historical.checkout),
    join(historical.checkout, "apps/server/src/orchestration-v2/testkit/fixtures"),
  );
  assert.equal(
    t3ServerRelativeImport(historicalTestkit, "src/orchestration-v2/Adapters/CodexAdapterV2.ts", historical.checkout),
    "../Adapters/CodexAdapterV2.ts",
  );
  assert.equal(t3ServerRelativeImport(historicalTestkit, "src/config.ts", historical.checkout), "../../config.ts");

  const cliCurrent = spawnSync(process.execPath, [join(import.meta.dirname, "t3.mjs"), "--testkit-fixtures"], {
    env: current.env,
    encoding: "utf8",
  });
  assert.equal(cliCurrent.status, 0);
  assert.equal(cliCurrent.stdout.trim(), join(current.checkout, "apps/server/testkit/fixtures"));

  const cliHistorical = spawnSync(process.execPath, [join(import.meta.dirname, "t3.mjs"), "--testkit-fixtures"], {
    env: historical.env,
    encoding: "utf8",
  });
  assert.equal(cliHistorical.status, 0);
  assert.equal(
    cliHistorical.stdout.trim(),
    join(historical.checkout, "apps/server/src/orchestration-v2/testkit/fixtures"),
  );
});

test("fails meaningfully on missing fixtures, ambiguous layouts, and uninstalled dependencies", (t) => {
  const missing = makeUpstreamCheckout(t);
  assert.throws(
    () => t3ServerTestkitDir(missing.checkout),
    /apps\/server\/testkit\/ProviderReplayFixtures\.ts and apps\/server\/src\/orchestration-v2\/testkit\/ProviderReplayFixtures\.ts/,
  );
  assert.throws(
    () => t3ServerTestkitFixturesDir(missing.checkout),
    /apps\/server\/testkit\/fixtures\/index\.ts and apps\/server\/src\/orchestration-v2\/testkit\/fixtures\/index\.ts/,
  );
  assert.throws(() => t3VpBin(missing.checkout), /tools\/t3-checkout\.sh --install/);

  const missingFixtureCli = spawnSync(
    process.execPath,
    [join(import.meta.dirname, "t3.mjs"), "--testkit-fixtures"],
    { env: missing.env, encoding: "utf8" },
  );
  assert.equal(missingFixtureCli.status, 2);
  assert.match(missingFixtureCli.stderr, /No upstream T3 testkit fixtures found/);

  const policiesRun = spawnSync(
    process.execPath,
    [join(import.meta.dirname, "../crates/conn-provider-claude/tools/t3-replay/policies.mjs"), missing.checkout],
    { env: { PATH: process.env.PATH }, encoding: "utf8" },
  );
  assert.notEqual(policiesRun.status, 0);
  assert.match(policiesRun.stderr, /No upstream T3 testkit fixtures found/);

  const partial = makeUpstreamCheckout(t, {
    "apps/server/testkit/fixtures/index.ts": "export const ORCHESTRATOR_REPLAY_FIXTURES = [];\n",
  });
  assert.throws(
    () => t3ServerFixtureFile("simple/codex_transcript.ndjson", partial.checkout),
    /Missing upstream T3 fixture file "simple\/codex_transcript\.ndjson"/,
  );

  const ambiguous = makeUpstreamCheckout(t, {
    "apps/server/testkit/ProviderReplayFixtures.ts": "export {};\n",
    "apps/server/testkit/fixtures/index.ts": "export {};\n",
    "apps/server/src/orchestration-v2/testkit/ProviderReplayFixtures.ts": "export {};\n",
    "apps/server/src/orchestration-v2/testkit/fixtures/index.ts": "export {};\n",
  });
  assert.throws(() => t3ServerTestkitDir(ambiguous.checkout), /Ambiguous upstream T3 server testkit layout/);
  assert.throws(() => t3ServerTestkitFixturesDir(ambiguous.checkout), /Ambiguous upstream T3 testkit fixture layout/);

  mkdirSync(join(missing.checkout, "node_modules/vite-plus/bin"), { recursive: true });
  writeFileSync(join(missing.checkout, "node_modules/vite-plus/bin/vp"), "#!/usr/bin/env node\n");
  assert.equal(t3VpBin(missing.checkout), join(missing.checkout, "node_modules/vite-plus/bin/vp"));
});

test("resolves adapter modules before and after upstream dropped the V2 suffix (#55591)", (t) => {
  const adapters = "apps/server/src/orchestration-v2/Adapters";
  const legacy = makeUpstreamCheckout(t, {
    [`${adapters}/ClaudeAdapterV2.ts`]: "export {};\n",
    [`${adapters}/CodexAdapterV2.testkit.ts`]: "export {};\n",
  });
  assert.equal(t3AdapterModule("ClaudeAdapter.ts", legacy.checkout), "src/orchestration-v2/Adapters/ClaudeAdapterV2.ts");
  assert.equal(
    t3AdapterModule("CodexAdapter.testkit.ts", legacy.checkout),
    "src/orchestration-v2/Adapters/CodexAdapterV2.testkit.ts",
  );
  assert.equal(t3OptionalServerModule("src/orchestration-v2/Adapters/CodexAdapterSupport.ts", legacy.checkout), null);

  const current = makeUpstreamCheckout(t, {
    [`${adapters}/ClaudeAdapter.ts`]: "export {};\n",
    [`${adapters}/CodexAdapter.testkit.ts`]: "export {};\n",
    [`${adapters}/CodexAdapterSupport.ts`]: "export {};\n",
  });
  assert.equal(t3AdapterModule("ClaudeAdapter.ts", current.checkout), "src/orchestration-v2/Adapters/ClaudeAdapter.ts");
  assert.equal(
    t3AdapterModule("CodexAdapter.testkit.ts", current.checkout),
    "src/orchestration-v2/Adapters/CodexAdapter.testkit.ts",
  );
  assert.equal(
    t3OptionalServerModule("src/orchestration-v2/Adapters/CodexAdapterSupport.ts", current.checkout),
    "src/orchestration-v2/Adapters/CodexAdapterSupport.ts",
  );
  const cli = spawnSync(process.execPath, [join(import.meta.dirname, "t3.mjs"), "--adapter", "ClaudeAdapter.ts"], {
    env: current.env,
    encoding: "utf8",
  });
  assert.equal(cli.status, 0);
  assert.equal(cli.stdout.trim(), "src/orchestration-v2/Adapters/ClaudeAdapter.ts");

  // Neither or both spellings is a setup gap, never a guess. Only an optional module may be absent.
  assert.throws(
    () => t3AdapterModule("AntigravityAdapter.ts", current.checkout),
    /No upstream T3 adapter module .*AntigravityAdapter\.ts and AntigravityAdapterV2\.ts/,
  );
  assert.equal(t3AdapterModule("GrokAdapter.testkit.ts", current.checkout, { optional: true }), null);
  const both = makeUpstreamCheckout(t, {
    [`${adapters}/ClaudeAdapter.ts`]: "export {};\n",
    [`${adapters}/ClaudeAdapterV2.ts`]: "export {};\n",
  });
  assert.throws(() => t3AdapterModule("ClaudeAdapter.ts", both.checkout), /Ambiguous upstream T3 adapter/);
  assert.throws(
    () => t3AdapterModule("ClaudeAdapter.ts", both.checkout, { optional: true }),
    /Ambiguous upstream T3 adapter/,
  );
  assert.throws(() => t3AdapterModule("../ClaudeAdapter.ts", current.checkout), /Not an adapter module name/);
  const missingCli = spawnSync(process.execPath, [join(import.meta.dirname, "t3.mjs"), "--adapter", "AntigravityAdapter.ts"], {
    env: current.env,
    encoding: "utf8",
  });
  assert.equal(missingCli.status, 2);
  assert.match(missingCli.stderr, /No upstream T3 adapter module/);
});

test("t3Export takes one export under its current or legacy name from any module", () => {
  const make = () => {};
  const factory = {};
  assert.equal(t3Export([{ makeClaudeAdapterV2: make }], "makeClaudeAdapter", "makeClaudeAdapterV2"), make);
  assert.equal(t3Export([{ makeClaudeAdapter: make }], "makeClaudeAdapter", "makeClaudeAdapterV2"), make);
  // A re-export of the same binding (adapter and *AdapterSupport.ts) is one export.
  assert.equal(t3Export([{ layer: factory }, { layer: factory }], "layer"), factory);
  assert.equal(t3Export([{}, { layer: factory }], "layer"), factory);
  assert.throws(() => t3Export([{}, {}], "makeClaudeAdapter", "makeClaudeAdapterV2"), /no export makeClaudeAdapter or makeClaudeAdapterV2/);
  assert.throws(
    () => t3Export([{ makeClaudeAdapter: make, makeClaudeAdapterV2: () => {} }], "makeClaudeAdapter", "makeClaudeAdapterV2"),
    /different values/,
  );
  assert.throws(() => t3Export([{ layer: factory }, { layer: {} }], "layer"), /different values/);
});

test("t3-checkout.sh validates --rev before touching the network", () => {
  const run = spawnSync("bash", [join(import.meta.dirname, "t3-checkout.sh"), "--rev", "not-a-sha"], {
    encoding: "utf8",
  });
  assert.equal(run.status, 2);
  assert.match(run.stderr, /Expected a full upstream commit SHA/);
});

test("t3-checkout.sh uses private fallback stores only for unusable paths", (t) => {
  const dir = mkdtempSync(join(tmpdir(), "conn-t3-install-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const blocked = join(dir, "file");
  writeFileSync(blocked, "");
  for (const name of ["pnpm-store", "vp-home"]) {
    symlinkSync(dir, join(dir, `conn-t3-${name}-${process.getuid()}`));
  }
  writeFileSync(join(dir, "git"), "#!/bin/sh\nexit 0\n", { mode: 0o700 });
  writeFileSync(join(dir, "vp"), `#!/bin/bash
set -eu
[[ "$*" == "i --frozen-lockfile" ]]
for store in "$pnpm_config_store_dir" "$VP_HOME"; do
  [[ $store == "$TMPDIR"/* && -d $store && ! -L $store && -O $store ]]
  [[ $(stat -c %a "$store") == 700 ]]
done
[[ "$pnpm_config_store_dir" != "$VP_HOME" ]]
printf '%s\\n' "$pnpm_config_store_dir" "$VP_HOME" > "$TMPDIR/stores"
`, { mode: 0o700 });
  const install = (pnpm, vp) => {
    execFileSync("bash", [join(import.meta.dirname, "t3-checkout.sh"), "--install"], {
      env: { HOME: dir, TMPDIR: dir, PATH: `${dir}:/usr/bin:/bin`, pnpm_config_store_dir: pnpm, VP_HOME: vp },
      stdio: "pipe",
    });
    return readFileSync(join(dir, "stores"), "utf8").trim().split("\n");
  };
  const stores = [...install(blocked, blocked), ...install(blocked, blocked)];
  assert.equal(new Set(stores).size, 4);
  assert.ok(!stores.some(existsSync));
  const configured = ["pnpm", "vp-home"].map((name) => mkdtempSync(join(dir, name)));
  assert.deepEqual(install(...configured), configured);
  assert.ok(configured.every(existsSync));
});
