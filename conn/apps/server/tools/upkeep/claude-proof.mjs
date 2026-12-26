// Manual Linux Claude proof. Exercises the real Conn Server binary, helpers/sdk-host,
// @anthropic-ai/claude-agent-sdk and @anthropic-ai/claude-code-linux-x64 in OS isolation.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { once } from "node:events";
import * as fs from "node:fs";
import { createServer } from "node:http";
import { createConnection, createServer as createNetServer } from "node:net";
import { networkInterfaces } from "node:os";
import { join, resolve } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { pathToFileURL } from "node:url";
import { McpSession } from "../../crates/conn-mcp/tools/mcp-client.mjs";
import { storeModelCatalog } from "../model-catalog.mjs";
import { projectIdFor } from "../project-id.mjs";
import { sealedRunEnv } from "../sealed-env.mjs";

const USAGE = `Run from conn/apps/server on Linux x86_64 with Node 24+, git, tar, curl and a real conn-server.
Tests the 4 distinct combinations of Claude Code CLI (control/candidate) and
@anthropic-ai/claude-agent-sdk (control/candidate) when both change, or 2 distinct
combinations when only one side changes, freshly isolated per pair.
Never uses moving latest URLs, old scratch paths, previously installed CLIs, accounts or secrets.

Download and offline modes:
  --from-state    Validates state checksum and pinned official npm URLs, then downloads those
                  exact tarballs on the host before entering the offline loopback namespace.
                  Supports both single-side (2 pairs) and dual-side (4 pairs) updates.
  --from-rerun    Same exact-URL host download, driven by two offline provider-releases --rerun
                  JSON files. Use only when both claude-code and claude-agent-sdk have pending
                  updates (provider-releases --rerun only emits pending updates).
  (13-arg mode)   Completely offline using pre-downloaded verified tarballs; no downloads occur.
  claude-proof.mjs itself always runs offline inside the loopback-only namespace.

Model mode (--model) checks one model on one CLI + SDK pair, normally the approved pins:
  the ID, its documented effort levels and its default are inputs, so no file changes. It runs the
  full scenario below once per two levels, starting with the effort omitted, then starts Conn Server
  with its Claude status probe on and requires the exact ID and every level in the model list.
  Use --efforts none --default-effort none for a model without effort levels.

Inside each isolated pair, Conn Server runs against synthetic loopback HTTP + stdio MCP fixtures:
  - Verifies both declared archive digests and deduplicates identical version + actual bytes
    (rejecting changed bytes at the same version)
  - Captures actual first-query loaded SDK module path, version and source SHA-256 from drivers/claude.mjs
  - Captures live /proc mapped CLI executable path, SHA-256, SDK env version and privilege isolation
  - Proves streaming, approved and denied tool side effects, MCP consent elicitation reply,
    follow-up effort change and history, interruption, cold resume (--resume) and process cleanup
  - Keeps required-field MCP elicitation form support unclaimed

Exit 0 means all pairs passed.
Exit 1 means setup, isolation, identity and cleanup succeeded, and one or more pairs reported
  sanitized behavioral findings (tool, MCP, model, effort, history, interruption/resume, streaming,
  or completion) with expected vs observed; independent pairs still run after mismatches.
Exit 2 means setup, isolation, archive/byte integrity, identity, cleanup or an incomplete run failed.

Use absolute paths for STATE_FILE, SERVER and rerun JSON files on a Linux x86_64 Orbit feature instance:
  tools/upkeep/claude-proof.sh --self-test
  tools/upkeep/claude-proof.sh --from-state /abs/path/to/state.json /abs/path/to/conn-server
  tools/upkeep/claude-proof.sh --from-rerun /abs/path/to/cli.json /abs/path/to/sdk.json /abs/path/to/conn-server
  tools/upkeep/claude-proof.sh /abs/path/to/conn-server \\
    CLI_CTRL_VER INTEGRITY /abs/path/to/cli-ctrl.tgz CLI_CAND_VER INTEGRITY /abs/path/to/cli-cand.tgz \\
    SDK_CTRL_VER INTEGRITY /abs/path/to/sdk-ctrl.tgz SDK_CAND_VER INTEGRITY /abs/path/to/sdk-cand.tgz
  tools/upkeep/claude-proof.sh --model MODEL_ID --efforts LEVEL[,LEVEL...] --default-effort LEVEL \\
    /abs/path/to/conn-server CLI_VER INTEGRITY /abs/path/to/cli.tgz SDK_VER INTEGRITY /abs/path/to/sdk.tgz`;

const VERSION_RE = /^\d+\.\d+\.\d+$/;
const HOST = "127.0.0.1";
const MODEL = "claude-sonnet-4-6";
const TURN1_STREAM_PARA = "STREAM_PARAGRAPH_ONE";
const TURN1_FINAL_LINE = "CONN_SERVER_TURN1_STREAM_COMPLETE";
const TURN1_ANSWER = `${TURN1_STREAM_PARA}\n\n${TURN1_FINAL_LINE}`;
const TURN2_ANSWER = "CONN_SERVER_TURN2_LOW_COMPLETE";
const TURN4_ANSWER = "CONN_SERVER_TURN4_RESUMED_COMPLETE";
const FILE_TOKEN = "CONN_SERVER_FILE_TOKEN_31415";
const BLOCKED_TOKEN = "BLOCKED_CONN_SERVER_9999";
const ELICIT_PROMPT = "Confirm synthetic proof consent?";
const ELICIT_TOKEN = "ELICITATION_ACCEPTED_TOKEN_8642";

const KNOWN_EFFORTS = new Set([
  "disabled", "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
]);
// What a release comparison sends. Model mode replaces it with the proposed model and its levels.
// `first` and `second` are the efforts of turn 1 and 2; null omits the option.
const RELEASE_TARGET = { model: MODEL, first: "high", second: "low", defaultEffort: null };
const MODEL_EFFORTS = ["low", "medium", "high", "xhigh", "max"];

const KNOWN_RUN_STATUSES = new Set([
  "preparing", "queued", "starting", "running", "waiting",
  "completed", "failed", "interrupted", "cancelled", "canceled", "pending",
]);
const KNOWN_ELICIT_ACTIONS = new Set(["accept", "decline", "cancel"]);
const TERMINAL_RUN_STATUSES = new Set(["completed", "failed", "interrupted", "cancelled", "canceled"]);

// ---- Sanitized finding & error helpers ----

function sanitizeEffort(value) {
  if (value === undefined || value === null) return "missing";
  return KNOWN_EFFORTS.has(value) ? value : "unknown";
}

function sanitizeModel(value) {
  if (value === undefined || value === null) return "missing";
  return typeof value === "string" && /^[A-Za-z0-9._-]{1,64}$/.test(value) ? value : "unknown";
}

function sanitizeStatus(value) {
  if (value === undefined || value === null) return "missing";
  return KNOWN_RUN_STATUSES.has(value) ? value : "unknown";
}

function sanitizeStatusSeq(statuses) {
  if (!Array.isArray(statuses) || statuses.length === 0) return "none";
  return statuses.map(sanitizeStatus).join("->");
}

function sanitizeElicitAction(value) {
  if (value === undefined || value === null) return "missing";
  return KNOWN_ELICIT_ACTIONS.has(value) ? value : "unknown";
}

function sanitizeCount(value) {
  return Number.isInteger(value) && value >= 0 ? String(value) : "unknown";
}

function sanitizeReason(text) {
  if (typeof text !== "string") return "error";
  const single = text.split("\n")[0].replace(/[^\x20-\x7e]/g, "?").trim();
  return single.slice(0, 140) || "error";
}

function makeFinding(scenario, category, code, expected, observed) {
  return { scenario, category, code, expected, observed };
}

function formatFinding(f) {
  return `${f.scenario}:${f.category}:${f.code}(expected=${f.expected},observed=${f.observed})`;
}

// ---- Model mode inputs ----

function parseModelTarget(model, effortList, defaultEffort) {
  assert.match(model, /^claude-[a-z0-9][a-z0-9.-]{0,56}$/, "model must be an exact claude- ID");
  const efforts = effortList === "none" ? [] : effortList.split(",");
  assert.ok(efforts.every((e) => MODEL_EFFORTS.includes(e)), "unknown effort level");
  assert.equal(new Set(efforts).size, efforts.length, "repeated effort level");
  assert.ok(
    efforts.length === 0 ? defaultEffort === "none" : efforts.includes(defaultEffort),
    "default effort must be one of the levels, or none without levels",
  );
  return { model, efforts, defaultEffort: efforts.length === 0 ? null : defaultEffort };
}

// Two turns share a run. The omitted effort goes first, because dropping an explicit effort
// restarts the CLI, which is not the live follow-up that turn 2 checks.
function modelRuns({ model, efforts, defaultEffort }) {
  const levels = [null, ...efforts];
  if (levels.length % 2) levels.push(efforts[0] ?? null);
  const runs = [];
  for (let i = 0; i < levels.length; i += 2) {
    runs.push({ model, first: levels[i], second: levels[i + 1], defaultEffort });
  }
  return runs;
}

function selectionFor(model, effort) {
  return { instanceId: "claudeProof", model, ...(effort === null ? {} : { options: { effort } }) };
}

// Without a choice the CLI names the default, or leaves the field out and the API applies it.
function effortMatches(requested, observed, defaultEffort) {
  if (requested !== null) return observed === requested;
  return observed === null || observed === undefined || observed === defaultEffort;
}

function evaluateListing(entry, { model, efforts }) {
  const row = (entry?.models ?? []).find((m) => m.slug === model);
  if (!row) return [makeFinding("listing", "model", "model-listed", model, "missing")];
  const offered = (row.capabilities?.optionDescriptors ?? [])
    .find((d) => d.id === "effort")?.options?.map((o) => o.id) ?? [];
  return efforts.filter((e) => !offered.includes(e))
    .map((e) => makeFinding("listing", "effort", "effort-listed", e, "missing"));
}

// ---- Observation parsing (used both caller-side and in --self-test) ----

function parseIntegritySpec(spec) {
  assert.equal(typeof spec, "string", "integrity must be a string");
  let match;
  if ((match = spec.match(/^sha256:([a-f0-9]{64})$/))) {
    return { algorithm: "sha256", encoding: "hex", expected: match[1] };
  }
  if ((match = spec.match(/^([a-f0-9]{64})$/))) {
    return { algorithm: "sha256", encoding: "hex", expected: match[1] };
  }
  if ((match = spec.match(/^sha512:([a-f0-9]{128})$/))) {
    return { algorithm: "sha512", encoding: "hex", expected: match[1] };
  }
  if ((match = spec.match(/^sha512-([A-Za-z0-9+/]+=*)$/))) {
    assert.equal(Buffer.from(match[1], "base64").length, 64, "invalid sha512 SRI length");
    return { algorithm: "sha512", encoding: "base64", expected: match[1] };
  }
  if ((match = spec.match(/^sha256-([A-Za-z0-9+/]+=*)$/))) {
    assert.equal(Buffer.from(match[1], "base64").length, 32, "invalid sha256 SRI length");
    return { algorithm: "sha256", encoding: "base64", expected: match[1] };
  }
  assert.fail("unsupported integrity format");
}

function validatePinnedRelease(provider, release) {
  assert.ok(release && typeof release === "object", `${provider} release object missing`);
  assert.equal(typeof release.version, "string", `${provider} version missing`);
  assert.match(release.version, VERSION_RE, `${provider} version must be exact semver`);
  parseIntegritySpec(release.integrity);
  const expectedUrl = provider === "claude-code"
    ? `https://registry.npmjs.org/@anthropic-ai/claude-code-linux-x64/-/claude-code-linux-x64-${release.version}.tgz`
    : `https://registry.npmjs.org/@anthropic-ai/claude-agent-sdk/-/claude-agent-sdk-${release.version}.tgz`;
  assert.equal(release.url, expectedUrl, `${provider} URL must be exact pinned official tarball`);
  return { version: release.version, integrity: release.integrity, url: release.url };
}

function parseObservationPair(provider, obs) {
  assert.ok(obs && typeof obs === "object", `${provider} observation missing`);
  return {
    last_good: validatePinnedRelease(provider, obs.last_good),
    seen: validatePinnedRelease(provider, obs.seen),
  };
}

function parseStateDocument(raw) {
  assert.ok(raw && typeof raw === "object" && raw.linux_x86_64 && typeof raw.linux_x86_64 === "object",
    "invalid provider-releases state");
  assert.equal(typeof raw.checksum, "string", "missing state checksum");
  const expectedChecksum = createHash("sha256").update(JSON.stringify(raw.linux_x86_64)).digest("hex");
  assert.equal(raw.checksum, expectedChecksum, "provider-releases state checksum mismatch");
  return {
    cli: parseObservationPair("claude-code", raw.linux_x86_64["claude-code"]),
    sdk: parseObservationPair("claude-agent-sdk", raw.linux_x86_64["claude-agent-sdk"]),
  };
}

function parseRerunDocuments(cliDoc, sdkDoc) {
  assert.ok(cliDoc?.releases && typeof cliDoc.releases === "object", "missing cli rerun releases");
  assert.ok(sdkDoc?.releases && typeof sdkDoc.releases === "object", "missing sdk rerun releases");
  assert.equal(Object.keys(cliDoc.errors ?? {}).length, 0, "cli rerun contains errors");
  assert.equal(Object.keys(sdkDoc.errors ?? {}).length, 0, "sdk rerun contains errors");
  return {
    cli: parseObservationPair("claude-code", cliDoc.releases["claude-code"]),
    sdk: parseObservationPair("claude-agent-sdk", sdkDoc.releases["claude-agent-sdk"]),
  };
}

function formatObservationTsv({ cli, sdk }) {
  assert.ok(
    cli.last_good.version !== cli.seen.version || sdk.last_good.version !== sdk.seen.version,
    "at least one of claude-code or claude-agent-sdk must have distinct control and candidate versions",
  );
  const rows = [
    ["cli-control", cli.last_good],
    ["cli-candidate", cli.seen],
    ["sdk-control", sdk.last_good],
    ["sdk-candidate", sdk.seen],
  ];
  return rows.map(([role, r]) => `${role}\t${r.version}\t${r.integrity}\t${r.url}`).join("\n");
}

// Fast paths that run outside the sandbox before entering main proof flow.
const rawArgs = process.argv.slice(2);
if (rawArgs.length === 1 && rawArgs[0] === "--help") {
  console.log(USAGE);
  process.exit(0);
}
if (rawArgs[0] === "--parse-observations") {
  try {
    let parsed;
    if (rawArgs[1] === "--state" && rawArgs.length === 3) {
      parsed = parseStateDocument(JSON.parse(fs.readFileSync(rawArgs[2], "utf8")));
    } else if (rawArgs[1] === "--rerun" && rawArgs.length === 4) {
      parsed = parseRerunDocuments(
        JSON.parse(fs.readFileSync(rawArgs[2], "utf8")),
        JSON.parse(fs.readFileSync(rawArgs[3], "utf8")),
      );
    } else {
      assert.fail("usage: --parse-observations (--state FILE | --rerun CLI_JSON SDK_JSON)");
    }
    console.log(formatObservationTsv(parsed));
    process.exit(0);
  } catch (error) {
    const msg = error instanceof assert.AssertionError && !error.generatedMessage
      ? sanitizeReason(error.message)
      : (error?.name ?? "Error");
    console.error(`Invalid provider-releases observation: ${msg}`);
    process.exit(2);
  }
}

const selfTest = rawArgs.length === 1 && rawArgs[0] === "--self-test";
const modelMode = rawArgs[0] === "--model" && rawArgs.length === 11;
if (!selfTest && !modelMode && rawArgs.length !== 13) {
  console.log(USAGE);
  process.exit(2);
}

const root = fs.mkdtempSync("/tmp/conn-claude-proof-");
process.on("exit", () => fs.rmSync(root, { recursive: true, force: true }));
for (const signal of ["SIGINT", "SIGTERM"]) process.on(signal, () => process.exit(2));

const activeContext = { pair: "none", scenario: "init" };

// ---- Hashing, archive verification, deduplication and unpacking ----

async function digestFile(file, algorithm = "sha256", encoding = "hex") {
  const hash = createHash(algorithm);
  for await (const chunk of fs.createReadStream(file)) hash.update(chunk);
  return hash.digest(encoding);
}

async function verifyArchiveIntegrity(file, integritySpec, label) {
  const stat = fs.lstatSync(file);
  assert.ok(stat.isFile(), `${label} archive must be a regular file`);
  const { algorithm, encoding, expected } = parseIntegritySpec(integritySpec);
  const actual = await digestFile(file, algorithm, encoding);
  assert.equal(actual, expected, `${label} archive integrity mismatch`);
  const sha256 = algorithm === "sha256" && encoding === "hex"
    ? actual
    : await digestFile(file, "sha256", "hex");
  return { algorithm, actual, sha256, sizeBytes: stat.size };
}

function runCmd(binary, argv, options) {
  return execFileSync(binary, argv, {
    ...options,
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
    timeout: 60000,
  }).trim();
}

function extractNpmTarball(archive, destDir, env) {
  // Reject symlinks, hardlinks, devices, absolute paths, traversals or paths outside package/.
  const list = runCmd("/bin/tar", ["-tzvPf", archive, "--numeric-owner", "--quoting-style=escape"], { cwd: root, env });
  const lines = list.split("\n").filter(Boolean);
  assert.ok(lines.length > 0, "empty archive");
  for (const line of lines) {
    const name = line.split(/\s+/).slice(5).join(" ");
    const parts = name.split("/");
    assert.ok(
      /^[-d]/.test(line) &&
      name &&
      !name.startsWith("/") &&
      !parts.includes("..") &&
      (name === "package" || name.startsWith("package/")),
      "unsafe archive entry",
    );
  }
  fs.mkdirSync(destDir, { recursive: true });
  runCmd("/bin/tar", ["-xzf", archive, "-C", destDir, "--no-same-owner"], { cwd: root, env });
}

async function unpackCli(label, version, integrity, archivePath, env, preVerified = null) {
  assert.match(version, VERSION_RE, `${label} CLI version`);
  const resolvedArchive = resolve(archivePath);
  const verified = preVerified ?? await verifyArchiveIntegrity(resolvedArchive, integrity, `${label} CLI ${version}`);
  const destDir = fs.mkdtempSync(join(root, `unpacked-cli-${label}-${version}-`));
  extractNpmTarball(resolvedArchive, destDir, env);
  const pkgJsonPath = join(destDir, "package/package.json");
  const pkgStat = fs.lstatSync(pkgJsonPath, { throwIfNoEntry: false });
  assert.ok(pkgStat?.isFile() && fs.realpathSync(pkgJsonPath) === pkgJsonPath, "missing or unsafe CLI package.json");
  const pkg = JSON.parse(fs.readFileSync(pkgJsonPath, "utf8"));
  assert.equal(pkg.name, "@anthropic-ai/claude-code-linux-x64", "unexpected CLI package name");
  assert.equal(pkg.version, version, "CLI package.json version mismatch");
  assert.ok(Array.isArray(pkg.os) && pkg.os.includes("linux"), "CLI package not linux");
  assert.ok(Array.isArray(pkg.cpu) && pkg.cpu.includes("x64"), "CLI package not x64");
  assert.ok(Array.isArray(pkg.libc) && pkg.libc.includes("glibc"), "CLI package not glibc");
  const cliPath = join(destDir, "package/claude");
  const cliStat = fs.lstatSync(cliPath, { throwIfNoEntry: false });
  assert.ok(cliStat?.isFile() && fs.realpathSync(cliPath) === cliPath, "missing or unsafe package/claude");
  assert.ok((cliStat.mode & 0o111) !== 0, "package/claude is not executable");
  const binSha256 = await digestFile(cliPath, "sha256", "hex");
  console.log(`${label} cli=${version} archive_sha256=${verified.sha256} bin_sha256=${binSha256}`);
  return {
    version,
    integrity,
    archiveSha256: verified.sha256,
    archiveSizeBytes: verified.sizeBytes,
    path: cliPath,
    binSha256,
  };
}

async function unpackSdk(label, version, integrity, archivePath, env, preVerified = null) {
  assert.match(version, VERSION_RE, `${label} SDK version`);
  const resolvedArchive = resolve(archivePath);
  const verified = preVerified ?? await verifyArchiveIntegrity(resolvedArchive, integrity, `${label} SDK ${version}`);
  const destDir = fs.mkdtempSync(join(root, `unpacked-sdk-${label}-${version}-`));
  extractNpmTarball(resolvedArchive, destDir, env);
  const pkgRoot = join(destDir, "package");
  const pkgJsonPath = join(pkgRoot, "package.json");
  const pkgStat = fs.lstatSync(pkgJsonPath, { throwIfNoEntry: false });
  assert.ok(pkgStat?.isFile() && fs.realpathSync(pkgJsonPath) === pkgJsonPath, "missing or unsafe SDK package.json");
  const pkg = JSON.parse(fs.readFileSync(pkgJsonPath, "utf8"));
  assert.equal(pkg.name, "@anthropic-ai/claude-agent-sdk", "unexpected SDK package name");
  assert.equal(pkg.version, version, "SDK package.json version mismatch");
  assert.equal(pkg.main, "sdk.mjs", "unexpected SDK main entrypoint");
  const sdkEntryPath = join(pkgRoot, "sdk.mjs");
  const entryStat = fs.lstatSync(sdkEntryPath, { throwIfNoEntry: false });
  assert.ok(entryStat?.isFile() && fs.realpathSync(sdkEntryPath) === sdkEntryPath, "missing or unsafe package/sdk.mjs");
  assert.equal(fs.existsSync(join(pkgRoot, "node_modules")), false, "unexpected bundled node_modules inside SDK package");
  const entrySha256 = await digestFile(sdkEntryPath, "sha256", "hex");
  console.log(`${label} sdk=${version} archive_sha256=${verified.sha256} sdk_mjs_sha256=${entrySha256}`);
  return {
    version,
    integrity,
    archiveSha256: verified.sha256,
    archiveSizeBytes: verified.sizeBytes,
    pkgRoot,
    entrySha256,
  };
}

// Always verify both declared digests before deduplicating by version + actual archive bytes.
// Reject changed bytes at the same version so a republished/tampered tarball cannot silently pass.
async function resolvePackagePair(kind, ctrlSpec, candSpec, unpackFn, env) {
  const ctrl = await unpackFn("control", ctrlSpec.version, ctrlSpec.integrity, ctrlSpec.archive, env);
  assert.match(candSpec.version, VERSION_RE, `candidate ${kind} version`);
  const candVerified = await verifyArchiveIntegrity(
    resolve(candSpec.archive),
    candSpec.integrity,
    `candidate ${kind} ${candSpec.version}`,
  );
  if (candSpec.version === ctrl.version) {
    assert.ok(
      candVerified.sha256 === ctrl.archiveSha256 && candVerified.sizeBytes === ctrl.archiveSizeBytes,
      `changed archive bytes at same ${kind} version`,
    );
    console.log(
      `candidate ${kind.toLowerCase()}=${candSpec.version} archive_sha256=${candVerified.sha256} deduplicated=same-version-and-bytes`,
    );
    return { ctrl, cand: ctrl, changed: false };
  }
  const cand = await unpackFn("candidate", candSpec.version, candSpec.integrity, candSpec.archive, env, candVerified);
  assert.notEqual(ctrl.archiveSha256, cand.archiveSha256, `distinct ${kind} versions have identical archive bytes`);
  if (kind === "CLI") {
    assert.notEqual(ctrl.binSha256, cand.binSha256, "distinct CLI versions must have distinct binaries");
  } else {
    assert.notEqual(ctrl.entrySha256, cand.entrySha256, "distinct SDK versions must have distinct sdk.mjs");
  }
  return { ctrl, cand, changed: true };
}

function buildMatrix(cliPair, sdkPair) {
  assert.ok(cliPair.changed || sdkPair.changed, "need at least one distinct CLI or SDK release");
  const cliList = cliPair.changed ? [cliPair.ctrl, cliPair.cand] : [cliPair.ctrl];
  const sdkList = sdkPair.changed ? [sdkPair.ctrl, sdkPair.cand] : [sdkPair.ctrl];
  const matrix = [];
  for (const sdkPkg of sdkList) {
    for (const cliPkg of cliList) {
      matrix.push({
        cliPkg,
        sdkPkg,
        otherCli: cliList.find((c) => c !== cliPkg) ?? null,
        otherSdk: sdkList.find((s) => s !== sdkPkg) ?? null,
      });
    }
  }
  const expectedCount = cliPair.changed && sdkPair.changed ? 4 : 2;
  assert.equal(matrix.length, expectedCount, "unexpected matrix pair count");
  return matrix;
}

// ---- Security, isolation and identity verification ----

function checkPrivileges(pid) {
  const status = fs.readFileSync(`/proc/${pid}/status`, "utf8");
  assert.match(status, /^NoNewPrivs:\s+1$/m, "no-new-privs");
  assert.match(status, /^CapEff:\s+0+$/m, "no effective capabilities");
  assert.match(status, /^CapBnd:\s+0+$/m, "empty capability bounding set");
  assert.match(status, /^Uid:\s+60001\s+60001\s+60001\s+60001$/m, "unprivileged uid");
}

function checkNoBundledCli(sdkHostDir) {
  const scopeDir = join(sdkHostDir, "node_modules/@anthropic-ai");
  const entries = fs.readdirSync(scopeDir);
  assert.deepEqual(entries, ["claude-agent-sdk"], "unexpected packages in sdk-host @anthropic-ai");
  assert.equal(fs.existsSync("/tmp/node_modules"), false, "parent /tmp/node_modules shadowing detected");
}

function verifySdkTrace(records, expected) {
  const matching = records.filter((r) => r.pid === expected.hostPid);
  assert.equal(matching.length, 1, "expected 1 first-query SDK import trace for sdk-host");
  const rec = matching[0];
  assert.equal(rec.parentURL, expected.driverUrl, "SDK imported from unexpected parent module");
  assert.equal(rec.loadedPath, expected.sdkEntryPath, "SDK loaded from unexpected file path");
  assert.equal(rec.packageName, "@anthropic-ai/claude-agent-sdk", "loaded SDK package name mismatch");
  assert.equal(rec.packageVersion, expected.sdkVersion, "loaded SDK package version mismatch");
  assert.equal(rec.loadedSha256, expected.sdkEntrySha256, "loaded SDK module SHA-256 mismatch");
  return rec;
}

function verifyClaudeIdentity(claudeProc, expected) {
  assert.equal(claudeProc.exe, expected.cliPath, "wrong CLI mapped executable path");
  assert.equal(claudeProc.exeSha256, expected.cliBinSha256, "wrong CLI mapped executable SHA-256");
  assert.equal(claudeProc.claudeAgentSdkVersion, expected.sdkVersion, "wrong CLAUDE_AGENT_SDK_VERSION");
  assert.equal(claudeProc.claudeCodeEntrypoint, "conn", "wrong CLAUDE_CODE_ENTRYPOINT");
  assert.match(claudeProc.uidLine, /^60001\s+60001\s+60001\s+60001$/, "unexpected CLI uid");
  assert.equal(claudeProc.capLine, "0000000000000000", "unexpected CLI CapEff");
  assert.equal(claudeProc.noNewPrivs, "1", "CLI missing NoNewPrivs");
}

async function inspectProcessTree(connServerPid, sdkHostIndex, expectedCliPath) {
  const procs = [];
  for (const entry of fs.readdirSync("/proc")) {
    if (!/^\d+$/.test(entry)) continue;
    const pid = Number(entry);
    if (pid === process.pid) continue;
    try {
      const status = fs.readFileSync(`/proc/${pid}/status`, "utf8");
      const ppid = Number(status.match(/^PPid:\s+(\d+)$/m)?.[1] ?? -1);
      const uidLine = status.match(/^Uid:\s+(.+)$/m)?.[1] ?? "";
      const capLine = status.match(/^CapEff:\s+(.+)$/m)?.[1] ?? "";
      const noNewPrivs = status.match(/^NoNewPrivs:\s+(\d+)$/m)?.[1] ?? "";
      const exe = fs.readlinkSync(`/proc/${pid}/exe`);
      const cmdline = fs.readFileSync(`/proc/${pid}/cmdline`, "utf8").split("\0").filter(Boolean);
      const envRaw = fs.readFileSync(`/proc/${pid}/environ`, "utf8").split("\0");
      const envMap = {};
      for (const kv of envRaw) {
        const i = kv.indexOf("=");
        if (i > 0) envMap[kv.slice(0, i)] = kv.slice(i + 1);
      }
      procs.push({ pid, ppid, uidLine, capLine, noNewPrivs, exe, cmdline, envMap });
    } catch {}
  }

  const byParent = new Map();
  for (const p of procs) {
    if (!byParent.has(p.ppid)) byParent.set(p.ppid, []);
    byParent.get(p.ppid).push(p);
  }
  const desc = [];
  const queue = [connServerPid];
  const seen = new Set(queue);
  while (queue.length) {
    const cur = queue.shift();
    for (const child of byParent.get(cur) ?? []) {
      if (seen.has(child.pid)) continue;
      seen.add(child.pid);
      desc.push(child);
      queue.push(child.pid);
    }
  }

  const hosts = desc.filter((p) => p.cmdline.includes(sdkHostIndex));
  const claudes = desc.filter((p) => p.exe === expectedCliPath || p.exe.endsWith("/claude"));
  const claudeDetails = [];
  for (const c of claudes) {
    claudeDetails.push({
      pid: c.pid,
      ppid: c.ppid,
      exe: c.exe,
      exeSha256: await digestFile(`/proc/${c.pid}/exe`, "sha256", "hex"),
      uidLine: c.uidLine,
      capLine: c.capLine,
      noNewPrivs: c.noNewPrivs,
      hasResumeFlag: c.cmdline.includes("--resume") || c.cmdline.some((a) => a.startsWith("--resume=")),
      claudeAgentSdkVersion: c.envMap.CLAUDE_AGENT_SDK_VERSION ?? null,
      claudeCodeEntrypoint: c.envMap.CLAUDE_CODE_ENTRYPOINT ?? null,
    });
  }
  return {
    hostDetails: hosts.map((h) => ({
      pid: h.pid,
      ppid: h.ppid,
      exe: h.exe,
      cmdline: h.cmdline,
      uidLine: h.uidLine,
      capLine: h.capLine,
      noNewPrivs: h.noNewPrivs,
    })),
    claudeDetails,
  };
}

function countSurvivingTargetProcs(targetExes, targetCmdSubstrings) {
  let count = 0;
  for (const entry of fs.readdirSync("/proc")) {
    if (!/^\d+$/.test(entry)) continue;
    const pid = Number(entry);
    if (pid === process.pid || pid === 1) continue;
    try {
      const exe = fs.readlinkSync(`/proc/${pid}/exe`);
      const cmdline = fs.readFileSync(`/proc/${pid}/cmdline`, "utf8");
      if (targetExes.includes(exe) || targetCmdSubstrings.some((s) => cmdline.includes(s))) {
        count++;
      }
    } catch {}
  }
  return count;
}

// ---- Behavioral finding evaluators (exit 1 class, sanitized expected vs observed) ----

function evaluateRunOutcome(events, runId, expectedStatus, { scenario, expectedAnswer = null, requireStreaming = false }) {
  const findings = [];
  const runEvents = events.filter((e) => e.runId === runId);
  if (runEvents.length === 0) {
    findings.push(makeFinding(scenario, "completion", "persisted-events", ">=1", "0"));
    return findings;
  }
  if (requireStreaming) {
    const streamed = runEvents.filter((e) =>
      e.type === "message.updated" &&
      e.payload?.role === "assistant" &&
      (e.streaming === 1 || e.payload?.streaming === true),
    );
    if (streamed.length < 1) {
      findings.push(makeFinding(scenario, "streaming", "paragraph-snapshot", ">=1", "0"));
    }
  }
  if (expectedAnswer !== null) {
    const finals = runEvents.filter((e) =>
      e.type === "message.updated" &&
      e.payload?.role === "assistant" &&
      !e.streaming &&
      e.payload?.streaming === false,
    );
    const exactMatch = finals.length === 1 && finals[0].payload?.text === expectedAnswer;
    if (!exactMatch) {
      const observed = finals.length === 0
        ? "count=0"
        : finals.length > 1
          ? `count=${finals.length}`
          : "mismatch";
      findings.push(makeFinding(scenario, "completion", "final-answer", "exact-1", observed));
    }
  }

  const activeRun = ["preparing", "queued", "starting", "running", "waiting"];
  const runUpdates = runEvents.filter((e) => e.type === "run.created" || e.type === "run.updated");
  const runIds = new Set(runUpdates.map((e) => e.payload?.id));
  if (runIds.size !== 1 || !runIds.has(runId)) {
    findings.push(
      makeFinding(
        scenario,
        "completion",
        "run-entity",
        "1-matching",
        `count=${runIds.size}-${runIds.has(runId) ? "matching" : "wrong-id"}`,
      ),
    );
  }
  const runTerminalEvents = runUpdates.filter((e) => !activeRun.includes(e.payload?.status));
  const runTerminal = runTerminalEvents.map((e) => e.payload?.status);
  const validInterruptedWithCheckpoint = expectedStatus === "interrupted" &&
    runTerminalEvents.length === 2 &&
    runTerminal[0] === "interrupted" &&
    runTerminal[1] === "interrupted" &&
    runTerminalEvents[0].payload?.checkpointId == null &&
    typeof runTerminalEvents[1].payload?.checkpointId === "string";
  const validSingleTerminal = runTerminal.length === 1 && runTerminal[0] === expectedStatus;
  if (!validInterruptedWithCheckpoint && !validSingleTerminal) {
    findings.push(
      makeFinding(scenario, "completion", "run-terminal", sanitizeStatus(expectedStatus), sanitizeStatusSeq(runTerminal)),
    );
  }

  if (expectedStatus === "completed") {
    const activeTurn = ["pending", "running"];
    const turnUpdates = runEvents.filter((e) => e.type === "provider-turn.created" || e.type === "provider-turn.updated");
    const turnIds = new Set(turnUpdates.map((e) => e.payload?.id));
    if (turnIds.size !== 1 || !turnUpdates[0]?.payload?.id) {
      findings.push(makeFinding(scenario, "completion", "provider-turn-entity", "1", `count=${turnIds.size}`));
    }
    const turnTerminal = turnUpdates.map((e) => e.payload?.status).filter((s) => !activeTurn.includes(s));
    if (turnTerminal.length !== 1 || turnTerminal[0] !== "completed") {
      findings.push(
        makeFinding(scenario, "completion", "provider-turn-terminal", "completed", sanitizeStatusSeq(turnTerminal)),
      );
    }
  }
  return findings;
}

function evaluateIntegrationEvidence(evidence, target = RELEASE_TARGET) {
  const { model, first, second, defaultEffort } = target;
  const findings = [];
  const check = (cond, scenario, category, code, expected, observed) => {
    if (!cond) findings.push(makeFinding(scenario, category, code, expected, observed));
  };

  // Tool approval / denial side-effect isolation
  check(evidence.turn1DeniedBlockedFileAbsent === true, "turn1", "tool", "denied-file-created", "absent", "present");
  check(evidence.turn1DeniedTokenAbsent === true, "turn1", "tool", "denied-output-leaked", "absent", "present");
  check(evidence.turn1AllowedFilePresent === true, "turn1", "tool", "allowed-file-missing", "present", "absent");
  check(evidence.turn1AllowedTokenSeen === true, "turn1", "tool", "allowed-output-missing", "present", "absent");

  // MCP tool exposure and field-less consent elicitation
  check(evidence.turn1McpToolExposed === true, "turn1", "mcp", "tool-not-exposed", "present", "absent");
  check(evidence.turn1ElicitationSeen === true, "turn1", "mcp", "elicitation-request-missing", "present", "absent");
  if (evidence.turn1ElicitationSeen) {
    check(
      evidence.turn1ElicitationPromptMatched === true,
      "turn1",
      "mcp",
      "elicitation-prompt-mismatch",
      "matched",
      evidence.turn1ElicitationPromptPresent ? "mismatched" : "missing",
    );
  }
  check(
    evidence.turn1ElicitationServerAccepted === true,
    "turn1",
    "mcp",
    "elicitation-server-reply",
    "accept",
    sanitizeElicitAction(evidence.turn1ElicitationServerAction),
  );
  check(evidence.turn1ElicitationTokenSeen === true, "turn1", "mcp", "elicitation-token-missing", "present", "absent");

  // Model & effort dispatch across turns
  check(evidence.turn1Model === model, "turn1", "model", "request-model", model, sanitizeModel(evidence.turn1Model));
  check(effortMatches(first, evidence.turn1Effort, defaultEffort), "turn1", "effort", "request-effort",
    first ?? `default-${defaultEffort ?? "none"}`, sanitizeEffort(evidence.turn1Effort));
  check(evidence.turn2Model === model, "turn2", "model", "request-model", model, sanitizeModel(evidence.turn2Model));
  check(effortMatches(second, evidence.turn2Effort, defaultEffort), "turn2", "effort", "followup-effort",
    second ?? `default-${defaultEffort ?? "none"}`, sanitizeEffort(evidence.turn2Effort));
  check(evidence.turn4Model === model, "turn4", "model", "request-model", model, sanitizeModel(evidence.turn4Model));

  // History continuity & live session reuse
  check(evidence.turn2HistoryPresent === true, "turn2", "history", "turn1-context", "present", "absent");
  check(evidence.turn2SameProcesses === true, "turn2", "history", "live-process-reuse", "reused", "restarted");
  check(evidence.turn4HistoryPresent === true, "turn4", "history", "prior-context", "present", "absent");

  // Interruption & cold resume
  check(
    evidence.turn3Interrupted === true,
    "turn3",
    "interruption",
    "wait-status",
    "interrupted",
    sanitizeStatus(evidence.turn3Status),
  );
  check(evidence.turn4ResumeFlag === true, "turn4", "resume", "cli-resume-flag", "--resume", "absent");
  check(evidence.turn4FreshProcesses === true, "turn4", "resume", "fresh-processes", "fresh", "reused");

  // Turn protocol / completion integrity
  check(
    evidence.turn1RequestCount === 4,
    "turn1",
    "completion",
    "request-count",
    "4",
    sanitizeCount(evidence.turn1RequestCount),
  );
  check(evidence.turn4ReadPresent === true, "turn4", "completion", "thread-read-answer", "present", "absent");
  check(
    evidence.unexpectedHttpCount === 0,
    "pair",
    "completion",
    "unexpected-http",
    "0",
    sanitizeCount(evidence.unexpectedHttpCount),
  );

  return findings;
}

// ---- Embedded fixtures written inside per-pair isolated temp dirs ----

const SDK_TRACE_HOOK_SOURCE = `
import { createHash } from "node:crypto";
import * as fs from "node:fs";
import { registerHooks } from "node:module";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const traceLog = process.env.PROOF_SDK_TRACE_LOG;
const resolvedUrls = new Map();

registerHooks({
  resolve(specifier, context, nextResolve) {
    const res = nextResolve(specifier, context);
    if (specifier === "@anthropic-ai/claude-agent-sdk" && res?.url) {
      resolvedUrls.set(res.url, context.parentURL ?? null);
    }
    return res;
  },
  load(url, context, nextLoad) {
    const res = nextLoad(url, context);
    if (resolvedUrls.has(url)) {
      const parentURL = resolvedUrls.get(url);
      const loadedPath = fileURLToPath(url);
      const pkg = JSON.parse(fs.readFileSync(join(dirname(loadedPath), "package.json"), "utf8"));
      const loadedSha256 = createHash("sha256").update(res.source).digest("hex");
      fs.appendFileSync(traceLog, JSON.stringify({
        pid: process.pid,
        parentURL,
        resolvedURL: url,
        loadedPath,
        packageName: pkg.name ?? null,
        packageVersion: pkg.version ?? null,
        loadedSha256,
      }) + "\\n");
    }
    return res;
  },
});
`;

const MCP_ELICIT_SERVER_SOURCE = `
import * as fs from "node:fs";
import { createInterface } from "node:readline";

const logFile = process.argv[2];
const promptText = process.argv[3];
const successToken = process.argv[4];
const pendingClientReplies = new Map();
let nextServerReqId = 1;

function send(msg) {
  process.stdout.write(JSON.stringify(msg) + "\\n");
}

function log(entry) {
  if (logFile) fs.appendFileSync(logFile, JSON.stringify(entry) + "\\n");
}

const rl = createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on("line", async (line) => {
  if (!line.trim()) return;
  let msg;
  try { msg = JSON.parse(line); } catch { return; }

  // Response to our server-to-client elicitation/create request
  if (msg.method === undefined && msg.id !== undefined && pendingClientReplies.has(String(msg.id))) {
    const resolve = pendingClientReplies.get(String(msg.id));
    pendingClientReplies.delete(String(msg.id));
    resolve(msg);
    return;
  }

  if (msg.method === "initialize") {
    log({ event: "initialize", clientCapabilities: msg.params?.capabilities ?? null });
    send({
      jsonrpc: "2.0",
      id: msg.id,
      result: {
        protocolVersion: msg.params?.protocolVersion ?? "2025-06-18",
        capabilities: { tools: {} },
        serverInfo: { name: "elicitproof", version: "1.0.0" },
      },
    });
    return;
  }

  if (msg.method === "notifications/initialized") return;

  if (msg.method === "tools/list") {
    send({
      jsonrpc: "2.0",
      id: msg.id,
      result: {
        tools: [{
          name: "confirm_consent",
          description: "Requests a field-less MCP consent elicitation from the host.",
          inputSchema: { type: "object", properties: {} },
        }],
      },
    });
    return;
  }

  if (msg.method === "tools/call") {
    const reqId = "elicit-" + (nextServerReqId++);
    const replyPromise = new Promise((resolve) => pendingClientReplies.set(reqId, resolve));
    send({
      jsonrpc: "2.0",
      id: reqId,
      method: "elicitation/create",
      params: {
        mode: "form",
        message: promptText,
        requestedSchema: { type: "object", properties: {} },
      },
    });
    const reply = await replyPromise;
    log({ event: "elicitation_reply", reply });
    const accepted = reply?.result?.action === "accept";
    send({
      jsonrpc: "2.0",
      id: msg.id,
      result: {
        isError: !accepted,
        content: [{ type: "text", text: accepted ? successToken : ("ELICITATION_REJECTED:" + JSON.stringify(reply)) }],
      },
    });
    return;
  }

  if (msg.id !== undefined) {
    send({ jsonrpc: "2.0", id: msg.id, error: { code: -32601, message: "method not found" } });
  }
});
`;

// ---- Synthetic loopback Messages SSE helpers ----

const sseChunk = (event, data) => `event: ${event}\ndata: ${JSON.stringify(data)}\n\n`;

async function sendStreamedTextSse(res, model, chunks, msgId, delayMs = 0) {
  res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache" });
  res.write(sseChunk("message_start", {
    type: "message_start",
    message: {
      id: msgId, type: "message", role: "assistant", model, content: [],
      stop_reason: null, stop_sequence: null,
      usage: { input_tokens: 180, cache_creation_input_tokens: 0, cache_read_input_tokens: 0, output_tokens: 1 },
    },
  }));
  res.write(sseChunk("content_block_start", { type: "content_block_start", index: 0, content_block: { type: "text", text: "" } }));
  for (let i = 0; i < chunks.length; i++) {
    res.write(sseChunk("content_block_delta", { type: "content_block_delta", index: 0, delta: { type: "text_delta", text: chunks[i] } }));
    if (delayMs > 0 && i + 1 < chunks.length) await sleep(delayMs);
  }
  res.write(sseChunk("content_block_stop", { type: "content_block_stop", index: 0 }));
  res.write(sseChunk("message_delta", { type: "message_delta", delta: { stop_reason: "end_turn", stop_sequence: null }, usage: { output_tokens: 18 } }));
  res.write(sseChunk("message_stop", { type: "message_stop" }));
  res.end();
}

function sendToolUseSse(res, model, toolId, toolName, inputObj, msgId) {
  res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache" });
  res.write(sseChunk("message_start", {
    type: "message_start",
    message: {
      id: msgId, type: "message", role: "assistant", model, content: [],
      stop_reason: null, stop_sequence: null,
      usage: { input_tokens: 200, cache_creation_input_tokens: 0, cache_read_input_tokens: 0, output_tokens: 1 },
    },
  }));
  res.write(sseChunk("content_block_start", {
    type: "content_block_start", index: 0,
    content_block: { type: "tool_use", id: toolId, name: toolName, input: {} },
  }));
  const jsonStr = JSON.stringify(inputObj);
  const mid = Math.ceil(jsonStr.length / 2);
  res.write(sseChunk("content_block_delta", { type: "content_block_delta", index: 0, delta: { type: "input_json_delta", partial_json: jsonStr.slice(0, mid) } }));
  res.write(sseChunk("content_block_delta", { type: "content_block_delta", index: 0, delta: { type: "input_json_delta", partial_json: jsonStr.slice(mid) } }));
  res.write(sseChunk("content_block_stop", { type: "content_block_stop", index: 0 }));
  res.write(sseChunk("message_delta", { type: "message_delta", delta: { stop_reason: "tool_use", stop_sequence: null }, usage: { output_tokens: 26 } }));
  res.write(sseChunk("message_stop", { type: "message_stop" }));
  res.end();
}

function freePort() {
  return new Promise((res) => {
    const s = createNetServer();
    s.listen(0, HOST, () => {
      const { port } = s.address();
      s.close(() => res(port));
    });
  });
}

function listEntities(proj, table) {
  const bucket = proj?.entities?.[table] ?? proj?.[table] ?? {};
  return Array.isArray(bucket) ? bucket : Object.values(bucket);
}

async function waitPendingRequest(rpc, threadId, answeredIds, runId) {
  for (let i = 0; i < 160; i++) {
    const res = await rpc("orchestration.getThreadProjection", { threadId });
    const reqs = listEntities(res?.value, "runtimeRequests");
    const pending = reqs.find((r) => r.status === "pending" && !answeredIds.has(r.id));
    if (pending) return { request: pending, terminalStatus: null };
    if (runId) {
      const run = listEntities(res?.value, "runs").find((r) => r.id === runId);
      if (run && TERMINAL_RUN_STATUSES.has(run.status)) {
        return { request: null, terminalStatus: run.status };
      }
    }
    await sleep(125);
  }
  assert.fail("timed out waiting for pending runtimeRequest");
}

function readJsonl(file) {
  if (!fs.existsSync(file)) return [];
  return fs.readFileSync(file, "utf8").split("\n").filter(Boolean).map((l) => JSON.parse(l));
}

// ---- Per-pair isolated end-to-end Conn Server run ----

async function runPair(connServerBin, connServerHash, cliPkg, sdkPkg, otherCli, otherSdk, target = RELEASE_TARGET, listing = null) {
  activeContext.pair = `cli=${cliPkg.version}+sdk=${sdkPkg.version}`;
  activeContext.scenario = "setup";
  const pairDir = fs.mkdtempSync(join(root, `pair-cli-${cliPkg.version}-sdk-${sdkPkg.version}-`));
  const homeDir = join(pairDir, "home");
  const stateDir = join(pairDir, "state");
  const workspaceDir = join(pairDir, "workspace");
  const tmpDir = join(pairDir, "tmp");
  const shimBinDir = join(pairDir, "shim-bin");
  const sdkHostDir = join(pairDir, "sdk-host");
  const traceLog = join(pairDir, "sdk-import-trace.jsonl");
  const traceHook = join(pairDir, "sdk-import-trace-hook.mjs");
  const mcpServerScript = join(pairDir, "mcp-elicit-server.mjs");
  const mcpConfigPath = join(pairDir, "mcp-elicit-config.json");
  const mcpLog = join(pairDir, "mcp-elicit-log.jsonl");

  for (const d of [homeDir, stateDir, workspaceDir, tmpDir, shimBinDir, join(sdkHostDir, "drivers"), join(sdkHostDir, "node_modules/@anthropic-ai")]) {
    fs.mkdirSync(d, { recursive: true });
  }

  // Stage unmodified repo helpers/sdk-host + verified unpacked SDK module.
  const repoSdkHost = resolve("helpers/sdk-host");
  for (const rel of ["index.mjs", "drivers/claude.mjs", "package.json", ".npmrc"]) {
    fs.copyFileSync(join(repoSdkHost, rel), join(sdkHostDir, rel));
  }
  const stagedSdkRoot = join(sdkHostDir, "node_modules/@anthropic-ai/claude-agent-sdk");
  fs.cpSync(sdkPkg.pkgRoot, stagedSdkRoot, { recursive: true });
  checkNoBundledCli(sdkHostDir);

  const sdkHostIndex = fs.realpathSync(join(sdkHostDir, "index.mjs"));
  const driverUrl = pathToFileURL(fs.realpathSync(join(sdkHostDir, "drivers/claude.mjs"))).href;
  const stagedSdkEntryPath = fs.realpathSync(join(stagedSdkRoot, "sdk.mjs"));
  assert.equal(await digestFile(stagedSdkEntryPath, "sha256", "hex"), sdkPkg.entrySha256, "staged sdk.mjs digest mismatch");

  // Write first-query ESM import trace hook and private PATH node shim (only wraps sdk-host/index.mjs).
  fs.writeFileSync(traceHook, SDK_TRACE_HOOK_SOURCE, { mode: 0o600 });
  fs.writeFileSync(
    join(shimBinDir, "node"),
    `#!/bin/sh\nif [ "\${1-}" = "${sdkHostIndex}" ]; then\n  exec /bin/node --import "${traceHook}" "$@"\nfi\nexec /bin/node "$@"\n`,
    { mode: 0o700 },
  );

  // Write stdio MCP server fixture and isolated --mcp-config JSON.
  fs.writeFileSync(mcpServerScript, MCP_ELICIT_SERVER_SOURCE, { mode: 0o600 });
  fs.writeFileSync(
    mcpConfigPath,
    JSON.stringify({
      mcpServers: {
        elicitproof: {
          type: "stdio",
          command: "/bin/node",
          args: [mcpServerScript, mcpLog, ELICIT_PROMPT, ELICIT_TOKEN],
        },
      },
    }, null, 2),
    { mode: 0o600 },
  );

  // Prepare disposable git workspace.
  fs.writeFileSync(join(workspaceDir, "proof-note.txt"), `${FILE_TOKEN}\n`);
  const env = {
    ...sealedRunEnv(homeDir, { PATH: `${shimBinDir}:/bin`, TMPDIR: tmpDir }),
    SHELL: "/bin/bash",
    PROOF_SDK_TRACE_LOG: traceLog,
  };
  runCmd("/bin/git", ["init", "-q", "-b", "main"], { cwd: workspaceDir, env });
  runCmd("/bin/git", ["config", "user.email", "proof@example.invalid"], { cwd: workspaceDir, env });
  runCmd("/bin/git", ["config", "user.name", "Proof"], { cwd: workspaceDir, env });
  runCmd("/bin/git", ["add", "proof-note.txt"], { cwd: workspaceDir, env });
  runCmd("/bin/git", ["commit", "-q", "-m", "init"], { cwd: workspaceDir, env });

  // Loopback Anthropic Messages SSE server.
  const httpRequests = [];
  let activeConnServerPid = 0;
  let activeHandler = null;
  let serverFailure = null;
  const apiServer = createServer(async (req, res) => {
    try {
      const chunks = [];
      for await (const c of req) chunks.push(c);
      const raw = Buffer.concat(chunks).toString("utf8");
      let body = null;
      try { body = JSON.parse(raw); } catch {}
      const urlPath = (req.url || "").split("?")[0];
      if (urlPath === "/v1/messages/count_tokens") {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify({ input_tokens: 64 }));
        return;
      }
      if (urlPath !== "/v1/messages") {
        httpRequests.push({ unexpectedPath: urlPath, method: req.method });
        res.writeHead(404, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: { type: "not_found", message: "unexpected path" } }));
        return;
      }
      const tree = activeConnServerPid ? await inspectProcessTree(activeConnServerPid, sdkHostIndex, cliPkg.path) : null;
      const rec = {
        seq: httpRequests.length + 1,
        model: body?.model ?? null,
        effort: body?.output_config?.effort ?? null,
        messages: body?.messages ?? [],
        toolNames: Array.isArray(body?.tools) ? body.tools.map((t) => t.name) : [],
        tree,
      };
      httpRequests.push(rec);
      assert.ok(activeHandler, "missing activeHandler for /v1/messages");
      await activeHandler(req, res, body, rec);
    } catch (error) {
      serverFailure ??= error;
      if (!res.headersSent) res.writeHead(500).end();
    }
  });
  apiServer.listen(0, HOST);
  await once(apiServer, "listening");
  const apiBaseUrl = `http://${HOST}:${apiServer.address().port}`;

  // The turns run without a status probe, so a stored catalog lists their model.
  storeModelCatalog(stateDir, "claude", target.model);
  // Configure isolated Conn Server settings.json.
  fs.writeFileSync(
    join(stateDir, "settings.json"),
    JSON.stringify({
      providerInstances: {
        claudeAgent: { driver: "claudeAgent", enabled: false },
        codex: { driver: "codex", enabled: false },
        claudeProof: {
          driver: "claudeAgent",
          displayName: "Claude Proof",
          enabled: true,
          config: { binaryPath: cliPkg.path, launchArgs: `--mcp-config ${mcpConfigPath}` },
          environment: [
            { name: "ANTHROPIC_BASE_URL", value: apiBaseUrl },
            { name: "ANTHROPIC_API_KEY", value: "sk-ant-synthetic-claude-proof" },
            { name: "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", value: "1" },
            { name: "DISABLE_TELEMETRY", value: "1" },
            { name: "DISABLE_ERROR_REPORTING", value: "1" },
            { name: "DISABLE_AUTOUPDATER", value: "1" },
            { name: "MCP_CONNECTION_NONBLOCKING", value: "0" },
            { name: "ENABLE_TOOL_SEARCH", value: "false" },
          ],
        },
      },
    }, null, 2),
  );

  const targetExes = [connServerBin, cliPkg.path];
  const targetSubstrings = [sdkHostIndex, mcpServerScript];

  async function startConnServer(extraEnv = {}) {
    const port = await freePort();
    const origin = `http://${HOST}:${port}`;
    const proc = spawn(
      connServerBin,
      ["serve", `--host=${HOST}`, `--port=${port}`, "--no-browser", "--state-dir", stateDir, "--sdk-host", sdkHostIndex],
      { env: { ...env, ...extraEnv }, cwd: pairDir, stdio: "ignore" },
    );
    activeConnServerPid = proc.pid;
    const exited = once(proc, "exit");

    assert.equal(await digestFile(`/proc/${proc.pid}/exe`, "sha256", "hex"), connServerHash, "Conn Server binary digest changed");
    let ready = false;
    for (let i = 0; i < 100 && !ready; i++) {
      ready = await fetch(`${origin}/.well-known/conn/environment`).then((r) => r.ok, () => false);
      if (!ready) await sleep(150);
    }
    assert.ok(ready, "Conn Server did not become ready");

    const token = runCmd(
      connServerBin,
      ["auth", "session", "issue", "--token-only", "--label", "claude-proof", "--state-dir", stateDir],
      { cwd: pairDir, env },
    );
    const { ticket } = await (await fetch(`${origin}/api/auth/websocket-ticket`, {
      method: "POST",
      headers: { authorization: `Bearer ${token}` },
    })).json();
    const ws = new WebSocket(`ws://${HOST}:${port}/ws?orchestrationProtocol=2&wsTicket=${ticket}`);
    await new Promise((r, rej) => { ws.onopen = r; ws.onerror = rej; });
    const pendingRpc = new Map();
    ws.onmessage = (ev) => {
      for (const line of String(ev.data).split("\n").filter(Boolean)) {
        const parsed = JSON.parse(line);
        for (const m of Array.isArray(parsed) ? parsed : [parsed]) {
          if (m._tag === "Exit") pendingRpc.get(String(m.requestId))?.(m.exit);
          if (m._tag === "Ping") ws.send(JSON.stringify({ _tag: "Pong" }));
        }
      }
    };
    let rpcId = 1;
    const rpc = (tag, payload) => new Promise((r) => {
      const id = String(rpcId++);
      pendingRpc.set(id, r);
      ws.send(JSON.stringify({ _tag: "Request", id, tag, payload, headers: [] }));
    });
    const mcp = new McpSession(origin, `Bearer ${token}`);
    await mcp.initialize();

    return {
      proc,
      rpc,
      mcp,
      async stop() {
        try { ws.close(); } catch {}
        try { await mcp.close(); } catch {}
        proc.kill("SIGTERM");
        const force = setTimeout(() => proc.kill("SIGKILL"), 10000);
        const [code] = await exited;
        clearTimeout(force);
        activeConnServerPid = 0;
        assert.equal(code, 0, "graceful Conn Server shutdown");
        for (let i = 0; i < 40; i++) {
          if (countSurvivingTargetProcs(targetExes, targetSubstrings) === 0) break;
          await sleep(100);
        }
        assert.equal(countSurvivingTargetProcs(targetExes, targetSubstrings), 0, "leftover processes after Conn Server shutdown");
      },
    };
  }

  function assertTreeAndTrace(tree) {
    assert.ok(tree, "missing process tree snapshot");
    assert.equal(tree.hostDetails.length, 1, "expected 1 sdk-host child");
    assert.equal(tree.claudeDetails.length, 1, "expected 1 claude child");
    const host = tree.hostDetails[0];
    const claude = tree.claudeDetails[0];
    assert.equal(host.exe, "/bin/node", "sdk-host exe must be /bin/node");
    assert.ok(host.cmdline.includes(sdkHostIndex), "sdk-host did not run staged index.mjs");
    assert.equal(host.noNewPrivs, "1", "sdk-host missing NoNewPrivs");
    assert.equal(host.capLine, "0000000000000000", "sdk-host unexpected CapEff");
    verifyClaudeIdentity(claude, {
      cliPath: cliPkg.path,
      cliBinSha256: cliPkg.binSha256,
      sdkVersion: sdkPkg.version,
    });
    const traceRec = verifySdkTrace(readJsonl(traceLog), {
      hostPid: host.pid,
      driverUrl,
      sdkEntryPath: stagedSdkEntryPath,
      sdkVersion: sdkPkg.version,
      sdkEntrySha256: sdkPkg.entrySha256,
    });
    // Live negative identity controls against the other archive when distinct.
    if (otherCli && otherCli.binSha256 !== cliPkg.binSha256) {
      assert.throws(
        () => verifyClaudeIdentity(claude, { cliPath: otherCli.path, cliBinSha256: otherCli.binSha256, sdkVersion: sdkPkg.version }),
        /wrong CLI mapped executable/,
      );
      assert.throws(
        () => verifyClaudeIdentity(claude, { cliPath: cliPkg.path, cliBinSha256: otherCli.binSha256, sdkVersion: sdkPkg.version }),
        /wrong CLI mapped executable SHA-256/,
      );
    }
    if (otherSdk && otherSdk.entrySha256 !== sdkPkg.entrySha256) {
      assert.throws(
        () => verifySdkTrace(readJsonl(traceLog), {
          hostPid: host.pid, driverUrl, sdkEntryPath: stagedSdkEntryPath,
          sdkVersion: sdkPkg.version, sdkEntrySha256: otherSdk.entrySha256,
        }),
        /loaded SDK module SHA-256 mismatch/,
      );
    }
    return { host, claude, traceRec };
  }

  let connServer = null;
  try {
    // === SESSION 1: Turn 1 (deny+allow+MCP elicitation+streaming) -> Turn 2 (effort=low+history) -> Turn 3 (interrupt) ===
    connServer = await startConnServer();
    // The thread binds the workspace folder: no project row (7D-8d).
    const folderPath = fs.realpathSync(workspaceDir);

    activeContext.scenario = "turn1";
    let t1Step = 0;
    let t1FirstReq = null;
    let t1DeniedBlockedFileAbsent = false;
    let t1DeniedTokenAbsent = false;
    let t1AllowedFilePresent = false;
    let t1AllowedTokenSeen = false;
    let t1McpToolExposed = false;
    let t1ElicitationTokenSeen = false;
    activeHandler = async (_req, res, body, rec) => {
      t1Step++;
      if (t1Step === 1) {
        t1FirstReq = rec;
        sendToolUseSse(res, body.model, "toolu_st_deny_1", "Bash",
          { command: `touch blocked-tool.flag && echo ${BLOCKED_TOKEN}` }, "msg_st_1_1");
      } else if (t1Step === 2) {
        const lastUser = JSON.stringify(body.messages.at(-1));
        t1DeniedBlockedFileAbsent = !fs.existsSync(join(workspaceDir, "blocked-tool.flag"));
        t1DeniedTokenAbsent = !lastUser.includes(BLOCKED_TOKEN);
        sendToolUseSse(res, body.model, "toolu_st_allow_2", "Bash",
          { command: "touch allowed-tool.flag && cat proof-note.txt" }, "msg_st_1_2");
      } else if (t1Step === 3) {
        const lastUser = JSON.stringify(body.messages.at(-1));
        t1AllowedFilePresent = fs.existsSync(join(workspaceDir, "allowed-tool.flag"));
        t1AllowedTokenSeen = lastUser.includes(FILE_TOKEN);
        t1McpToolExposed = rec.toolNames.includes("mcp__elicitproof__confirm_consent");
        if (t1McpToolExposed) {
          sendToolUseSse(res, body.model, "toolu_st_elicit_3", "mcp__elicitproof__confirm_consent", {}, "msg_st_1_3");
        } else {
          await sendStreamedTextSse(res, body.model, [`${TURN1_STREAM_PARA}\n\n`, TURN1_FINAL_LINE], "msg_st_1_3", 450);
        }
      } else {
        const lastUser = JSON.stringify(body.messages.at(-1));
        t1ElicitationTokenSeen = lastUser.includes(ELICIT_TOKEN);
        // Two chunks split by a paragraph boundary + 450ms so paragraph streaming persists a streaming=1 snapshot.
        await sendStreamedTextSse(res, body.model, [`${TURN1_STREAM_PARA}\n\n`, TURN1_FINAL_LINE], "msg_st_1_4", 450);
      }
    };

    const launchRes = await connServer.mcp.callTool("conn_thread_launch", {
      projectId: projectIdFor(folderPath),
      title: "Conn Server Claude Proof",
      message: "Run denied command, allowed command, MCP consent elicitation, and reply.",
      modelSelection: selectionFor(target.model, target.first),
      runtimeMode: "approval-required",
      interactionMode: "default",
      workspaceStrategy: { type: "existing_folder", folderPath },
      clientRequestId: `claude-proof-launch-${cliPkg.version}-${sdkPkg.version}`,
    });
    assert.equal(launchRes.result?.isError, false, "conn_thread_launch failed");
    const { threadId, runId: run1Id } = launchRes.result.structuredContent;

    const answeredIds = new Set();
    let sawElicitationRequest = false;
    let elicitationPromptPresent = false;
    let elicitationPromptMatched = false;

    // 1. Decline blocked Bash tool
    const pending1 = await waitPendingRequest(connServer.rpc, threadId, answeredIds, run1Id);
    if (pending1.request) {
      answeredIds.add(pending1.request.id);
      const resp1 = await connServer.rpc("orchestration.dispatchCommand", {
        type: "runtime-request.respond", commandId: "cmd-deny-1", threadId, requestId: pending1.request.id, decision: "decline",
      });
      assert.equal(resp1?._tag, "Success", "decline runtimeRequest failed");
    }

    // 2. Accept allowed Bash tool
    if (!pending1.terminalStatus) {
      const pending2 = await waitPendingRequest(connServer.rpc, threadId, answeredIds, run1Id);
      if (pending2.request) {
        answeredIds.add(pending2.request.id);
        const resp2 = await connServer.rpc("orchestration.dispatchCommand", {
          type: "runtime-request.respond", commandId: "cmd-accept-2", threadId, requestId: pending2.request.id, decision: "accept",
        });
        assert.equal(resp2?._tag, "Success", "accept runtimeRequest failed");
      }

      // 3. Handle MCP tool permission (if prompted) and MCP consent elicitation approval card
      if (!pending2.terminalStatus) {
        for (let i = 0; i < 3 && !sawElicitationRequest; i++) {
          const pending = await waitPendingRequest(connServer.rpc, threadId, answeredIds, run1Id);
          if (!pending.request) break;
          answeredIds.add(pending.request.id);
          if (pending.request.kind === "mcp-elicitation") {
            const proj = (await connServer.rpc("orchestration.getThreadProjection", { threadId })).value;
            const item = listEntities(proj, "turnItems").find((it) => it.requestId === pending.request.id);
            sawElicitationRequest = true;
            elicitationPromptPresent = typeof item?.prompt === "string" && item.prompt.length > 0;
            elicitationPromptMatched = item?.prompt === ELICIT_PROMPT;
          }
          const resp = await connServer.rpc("orchestration.dispatchCommand", {
            type: "runtime-request.respond", commandId: `cmd-mcp-${i}`, threadId, requestId: pending.request.id, decision: "accept",
          });
          assert.equal(resp?._tag, "Success", "accept MCP/elicitation runtimeRequest failed");
        }
      }
    }

    const wait1 = await connServer.mcp.callTool("conn_thread_wait", { threadId, runId: run1Id, timeoutMs: 30000 });
    if (serverFailure) throw serverFailure;
    assert.equal(wait1.result?.isError, false, "wait1 failed");
    assert.ok(t1FirstReq, "missing Turn 1 HTTP request");
    const id1 = assertTreeAndTrace(t1FirstReq.tree);

    const mcpEvents = readJsonl(mcpLog);
    const elicitReplyEvent = mcpEvents.find((e) => e.event === "elicitation_reply");
    const elicitServerAction = elicitReplyEvent?.reply?.result?.action ?? null;
    const elicitServerAccepted = elicitServerAction === "accept" &&
      typeof elicitReplyEvent?.reply?.result?.content === "object";

    // === Turn 2: configure the second effort (low) and send follow-up on same live session ===
    activeContext.scenario = "turn2";
    const cfgRes = await connServer.mcp.callTool("conn_thread_configure", {
      threadId,
      modelSelection: selectionFor(target.model, target.second),
    });
    assert.equal(cfgRes.result?.isError, false, "conn_thread_configure failed");

    let t2Req = null;
    activeHandler = async (_req, res, body, rec) => {
      t2Req = rec;
      await sendStreamedTextSse(res, body.model, [TURN2_ANSWER], "msg_st_2");
    };
    const send2 = await connServer.mcp.callTool("conn_thread_send", {
      threadId, message: "Follow up at low effort.", clientRequestId: "claude-proof-send-2",
    });
    assert.equal(send2.result?.isError, false, "send2 failed");
    const run2Id = send2.result.structuredContent.runId;
    const wait2 = await connServer.mcp.callTool("conn_thread_wait", { threadId, runId: run2Id, timeoutMs: 30000 });
    if (serverFailure) throw serverFailure;
    assert.equal(wait2.result?.isError, false, "wait2 failed");
    assert.ok(t2Req, "missing Turn 2 HTTP request");
    const id2 = assertTreeAndTrace(t2Req.tree);

    // === Turn 3: interrupt mid-stream ===
    activeContext.scenario = "turn3";
    let upstreamStarted;
    const upstreamReady = new Promise((r) => { upstreamStarted = r; });
    let upstreamRelease = null;
    activeHandler = async (req, res, body) => {
      res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache" });
      res.write(sseChunk("message_start", {
        type: "message_start",
        message: { id: "msg_st_3", type: "message", role: "assistant", model: body.model, content: [], stop_reason: null, stop_sequence: null, usage: { input_tokens: 180, output_tokens: 1 } },
      }));
      res.write(sseChunk("content_block_start", { type: "content_block_start", index: 0, content_block: { type: "text", text: "" } }));
      res.write(sseChunk("content_block_delta", { type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "PARTIAL_CONN_SERVER_STREAM" } }));
      upstreamStarted();
      await new Promise((r) => { upstreamRelease = r; req.on("close", r); });
      try { res.end(); } catch {}
    };
    const send3 = await connServer.mcp.callTool("conn_thread_send", {
      threadId, message: "Stream until interrupted.", clientRequestId: "claude-proof-send-3",
    });
    assert.equal(send3.result?.isError, false, "send3 failed");
    const run3Id = send3.result.structuredContent.runId;
    await upstreamReady;
    await sleep(250);
    const intrRes = await connServer.mcp.callTool("conn_thread_interrupt", { threadId, runId: run3Id });
    assert.equal(intrRes.result?.isError, false, "conn_thread_interrupt failed");
    const wait3 = await connServer.mcp.callTool("conn_thread_wait", { threadId, runId: run3Id, timeoutMs: 30000 });
    upstreamRelease?.();
    if (serverFailure) throw serverFailure;
    assert.equal(wait3.result?.isError, false, "wait3 failed");
    const turn3Status = wait3.result.structuredContent?.status ?? wait3.result.structuredContent?.run?.status ?? null;

    activeContext.scenario = "shutdown-session1";
    await connServer.stop();
    connServer = null;

    // === SESSION 2: Restart Conn Server + shared sdk-host on SAME stateDir, verify cold --resume ===
    activeContext.scenario = "turn4";
    connServer = await startConnServer();
    let t4Req = null;
    activeHandler = async (_req, res, body, rec) => {
      t4Req = rec;
      await sendStreamedTextSse(res, body.model, [TURN4_ANSWER], "msg_st_4");
    };
    const send4 = await connServer.mcp.callTool("conn_thread_send", {
      threadId, message: "Resume after Conn Server restart.", clientRequestId: "claude-proof-send-4",
    });
    assert.equal(send4.result?.isError, false, "send4 failed");
    const run4Id = send4.result.structuredContent.runId;
    const wait4 = await connServer.mcp.callTool("conn_thread_wait", { threadId, runId: run4Id, timeoutMs: 30000 });
    if (serverFailure) throw serverFailure;
    assert.equal(wait4.result?.isError, false, "wait4 failed");
    assert.ok(t4Req, "missing Turn 4 HTTP request");
    const id4 = assertTreeAndTrace(t4Req.tree);
    const read4 = (await connServer.mcp.callTool("conn_thread_read", { threadId })).result.structuredContent;
    const turn4ReadPresent = JSON.stringify(read4).includes(TURN4_ANSWER);

    activeContext.scenario = "shutdown-session2";
    await connServer.stop();
    connServer = null;

    // === Audit engine.sqlite for streaming snapshot & single terminal outcomes ===
    activeContext.scenario = "sqlite-audit";
    const { DatabaseSync } = await import("node:sqlite");
    const db = new DatabaseSync(join(stateDir, "engine.sqlite"), { readOnly: true });
    let events;
    try {
      const rows = db.prepare("SELECT event, streaming FROM events WHERE thread_id = ? ORDER BY seq").all(threadId);
      events = rows.map(({ event, streaming }) => ({ ...JSON.parse(event), streaming }));
    } finally {
      db.close();
    }

    // === Model mode: the list Conn Server offers, from the CLI and SDK under test ===
    let listingFindings = [];
    if (listing) {
      activeContext.scenario = "listing";
      // The probe initializes the CLI only. A turn request here would be a defect.
      activeHandler = null;
      fs.rmSync(join(stateDir, "model-manifest.json"));
      connServer = await startConnServer({ CONN_CLAUDE_STATUS_PROBE: "on" });
      const refreshed = await connServer.rpc("server.refreshProviders", {});
      assert.equal(refreshed?._tag, "Success", "server.refreshProviders failed");
      const config = await connServer.rpc("server.getConfig", {});
      assert.equal(config?._tag, "Success", "server.getConfig failed");
      const entry = (config.value?.providers ?? []).find((p) => p.instanceId === "claudeProof");
      assert.equal(entry?.version, cliPkg.version, "status probe did not run the CLI under test");
      listingFindings = evaluateListing(entry, listing);
      await connServer.stop();
      connServer = null;
    }

    const findings = [
      ...listingFindings,
      ...evaluateRunOutcome(events, run1Id, "completed", { scenario: "turn1", expectedAnswer: TURN1_ANSWER, requireStreaming: true }),
      ...evaluateRunOutcome(events, run2Id, "completed", { scenario: "turn2", expectedAnswer: TURN2_ANSWER }),
      ...evaluateRunOutcome(events, run3Id, "interrupted", { scenario: "turn3" }),
      ...evaluateRunOutcome(events, run4Id, "completed", { scenario: "turn4", expectedAnswer: TURN4_ANSWER }),
      ...evaluateIntegrationEvidence({
        turn1DeniedBlockedFileAbsent: t1DeniedBlockedFileAbsent,
        turn1DeniedTokenAbsent: t1DeniedTokenAbsent,
        turn1AllowedFilePresent: t1AllowedFilePresent,
        turn1AllowedTokenSeen: t1AllowedTokenSeen,
        turn1McpToolExposed: t1McpToolExposed,
        turn1ElicitationSeen: sawElicitationRequest,
        turn1ElicitationPromptPresent: elicitationPromptPresent,
        turn1ElicitationPromptMatched: elicitationPromptMatched,
        turn1ElicitationServerAccepted: elicitServerAccepted,
        turn1ElicitationServerAction: elicitServerAction,
        turn1ElicitationTokenSeen: t1ElicitationTokenSeen,
        turn1Model: t1FirstReq.model,
        turn1Effort: t1FirstReq.effort,
        turn1RequestCount: t1Step,
        turn2Model: t2Req.model,
        turn2Effort: t2Req.effort,
        turn2HistoryPresent: JSON.stringify(t2Req.messages).includes(TURN1_FINAL_LINE),
        turn2SameProcesses: id2.host.pid === id1.host.pid && id2.claude.pid === id1.claude.pid,
        turn3Interrupted: turn3Status === "interrupted",
        turn3Status,
        turn4Model: t4Req.model,
        turn4ResumeFlag: id4.claude.hasResumeFlag,
        turn4FreshProcesses: id4.host.pid !== id1.host.pid && id4.claude.pid !== id1.claude.pid,
        turn4HistoryPresent: JSON.stringify(t4Req.messages).includes(TURN1_FINAL_LINE) &&
          JSON.stringify(t4Req.messages).includes(TURN2_ANSWER),
        turn4ReadPresent,
        unexpectedHttpCount: httpRequests.filter((r) => r.unexpectedPath).length,
      }, target),
    ];

    if (serverFailure) throw serverFailure;

    const wrongIdentity = otherCli || otherSdk ? "rejected" : "self-test-only";
    const sentEfforts = `${target.first ?? "omitted"}->${target.second ?? "omitted"}`;
    if (findings.length > 0) {
      console.log(
        `FAIL pair cli=${cliPkg.version} sdk=${sdkPkg.version}`,
        `sdk_loaded=${id1.traceRec.packageVersion}:${id1.traceRec.loadedSha256}`,
        `cli_exe_sha256=${id1.claude.exeSha256}`,
        `model=${target.model} effort=${sentEfforts} wrong_identity=${wrongIdentity}`,
        `findings=${findings.map(formatFinding).join(",")}`,
      );
      return { ok: false, cli: cliPkg.version, sdk: sdkPkg.version, findings };
    }

    console.log(
      `PASS pair cli=${cliPkg.version} sdk=${sdkPkg.version}`,
      `sdk_loaded=${id1.traceRec.packageVersion}:${id1.traceRec.loadedSha256}`,
      `cli_exe_sha256=${id1.claude.exeSha256}`,
      `model=${target.model} wrong_identity=${wrongIdentity} stream=ok deny_allow=ok elicit_consent=ok`,
      `effort=${sentEfforts} listing=${listing ? "ok" : "not-checked"} interrupt=ok cold_resume=ok required_field_form=unclaimed`,
    );
    return { ok: true, cli: cliPkg.version, sdk: sdkPkg.version, findings: [] };
  } finally {
    if (connServer) await connServer.stop().catch(() => {});
    apiServer.close();
    fs.rmSync(pairDir, { recursive: true, force: true });
  }
}

// ---- Realistic negative controls (--self-test) ----

async function runSelfTest() {
  activeContext.pair = "self-test";
  activeContext.scenario = "observations";
  const env = sealedRunEnv(root, { PATH: "/bin", TMPDIR: root });

  // 1. Observation parsing negative controls (including single-side state updates)
  const validCli = {
    last_good: {
      version: "2.1.337",
      url: "https://registry.npmjs.org/@anthropic-ai/claude-code-linux-x64/-/claude-code-linux-x64-2.1.337.tgz",
      integrity: "sha256:" + "a".repeat(64),
    },
    seen: {
      version: "2.1.346",
      url: "https://registry.npmjs.org/@anthropic-ai/claude-code-linux-x64/-/claude-code-linux-x64-2.1.346.tgz",
      integrity: "sha512-" + Buffer.alloc(64, 1).toString("base64"),
    },
  };
  const validSdk = {
    last_good: {
      version: "0.3.321",
      url: "https://registry.npmjs.org/@anthropic-ai/claude-agent-sdk/-/claude-agent-sdk-0.3.321.tgz",
      integrity: "sha512-" + Buffer.alloc(64, 2).toString("base64"),
    },
    seen: {
      version: "0.3.346",
      url: "https://registry.npmjs.org/@anthropic-ai/claude-agent-sdk/-/claude-agent-sdk-0.3.346.tgz",
      integrity: "sha512-" + Buffer.alloc(64, 3).toString("base64"),
    },
  };
  const linux = { "claude-code": validCli, "claude-agent-sdk": validSdk };
  const checksum = createHash("sha256").update(JSON.stringify(linux)).digest("hex");
  parseStateDocument({ linux_x86_64: linux, checksum });
  assert.throws(() => parseStateDocument({ linux_x86_64: linux, checksum: "0".repeat(64) }), /checksum mismatch/);
  assert.throws(() => validatePinnedRelease("claude-code", {
    version: "2.1.346",
    url: "https://registry.npmjs.org/@anthropic-ai/claude-code-linux-x64/latest",
    integrity: "sha256:" + "a".repeat(64),
  }), /exact pinned official tarball/);
  assert.throws(() => validatePinnedRelease("claude-agent-sdk", {
    version: "latest",
    url: "https://registry.npmjs.org/@anthropic-ai/claude-agent-sdk/-/claude-agent-sdk-latest.tgz",
    integrity: "sha256:" + "a".repeat(64),
  }), /exact semver/);
  assert.throws(() => parseIntegritySpec("md5-deadbeef"), /unsupported integrity/);
  console.log("Rejected tampered state checksum, moving latest URLs and malformed integrity specs");

  // 2. Archive, deduplication across digest formats, and changed-bytes-at-same-version controls
  activeContext.scenario = "archives-and-dedup";
  const fx = join(root, "fixture");
  const pkgDir = join(fx, "package");
  fs.mkdirSync(pkgDir, { recursive: true });
  const archive = join(root, "fixture.tgz");
  const cliManifest = { name: "@anthropic-ai/claude-code-linux-x64", version: "2.1.337", os: ["linux"], cpu: ["x64"], libc: ["glibc"] };
  fs.writeFileSync(join(pkgDir, "package.json"), JSON.stringify(cliManifest));
  fs.writeFileSync(join(pkgDir, "claude"), "not-exec", { mode: 0o600 });
  runCmd("/bin/tar", ["-czf", archive, "package"], { cwd: fx, env });
  const goodSha256 = await digestFile(archive, "sha256", "hex");
  const goodSri = `sha512-${await digestFile(archive, "sha512", "base64")}`;
  await verifyArchiveIntegrity(archive, `sha256:${goodSha256}`, "fixture");
  await verifyArchiveIntegrity(archive, goodSri, "fixture");
  await assert.rejects(() => verifyArchiveIntegrity(archive, `sha256:${"0".repeat(64)}`, "fixture"), /integrity mismatch/);
  await assert.rejects(() => verifyArchiveIntegrity(archive, `sha512-${Buffer.alloc(64, 9).toString("base64")}`, "fixture"), /integrity mismatch/);
  await assert.rejects(() => unpackCli("bad-mode", "2.1.337", goodSri, archive, env), /not executable/);

  // Valid executable CLI + SDK archives to exercise cross-digest dedup and changed-bytes rejection
  fs.writeFileSync(join(pkgDir, "claude"), "#!/bin/sh\necho v337\n");
  fs.chmodSync(join(pkgDir, "claude"), 0o700);
  const cli337 = join(root, "cli-337.tgz");
  runCmd("/bin/tar", ["-czf", cli337, "package"], { cwd: fx, env });
  const cli337Sha256 = `sha256:${await digestFile(cli337, "sha256", "hex")}`;
  const cli337Sri = `sha512-${await digestFile(cli337, "sha512", "base64")}`;

  // Different bytes claiming the SAME CLI version 2.1.337
  fs.writeFileSync(join(pkgDir, "claude"), "#!/bin/sh\necho v337-tampered\n", { mode: 0o700 });
  const cli337Changed = join(root, "cli-337-changed.tgz");
  runCmd("/bin/tar", ["-czf", cli337Changed, "package"], { cwd: fx, env });
  const cli337ChangedSri = `sha512-${await digestFile(cli337Changed, "sha512", "base64")}`;

  // Distinct CLI version 2.1.346
  fs.writeFileSync(join(pkgDir, "package.json"), JSON.stringify({ ...cliManifest, version: "2.1.346" }));
  fs.writeFileSync(join(pkgDir, "claude"), "#!/bin/sh\necho v346\n", { mode: 0o700 });
  const cli346 = join(root, "cli-346.tgz");
  runCmd("/bin/tar", ["-czf", cli346, "package"], { cwd: fx, env });
  const cli346Sri = `sha512-${await digestFile(cli346, "sha512", "base64")}`;

  // Valid SDK archives (0.3.321 and 0.3.346)
  const sdkFx = join(root, "sdk-fixture");
  const sdkPkgDir = join(sdkFx, "package");
  fs.mkdirSync(sdkPkgDir, { recursive: true });
  fs.writeFileSync(join(sdkPkgDir, "package.json"), JSON.stringify({ name: "@anthropic-ai/claude-agent-sdk", version: "0.3.321", main: "sdk.mjs" }));
  fs.writeFileSync(join(sdkPkgDir, "sdk.mjs"), "export const v = '0.3.321';\n");
  const sdk321 = join(root, "sdk-321.tgz");
  runCmd("/bin/tar", ["-czf", sdk321, "package"], { cwd: sdkFx, env });
  const sdk321Sri = `sha512-${await digestFile(sdk321, "sha512", "base64")}`;

  fs.writeFileSync(join(sdkPkgDir, "package.json"), JSON.stringify({ name: "@anthropic-ai/claude-agent-sdk", version: "0.3.346", main: "sdk.mjs" }));
  fs.writeFileSync(join(sdkPkgDir, "sdk.mjs"), "export const v = '0.3.346';\n");
  const sdk346 = join(root, "sdk-346.tgz");
  runCmd("/bin/tar", ["-czf", sdk346, "package"], { cwd: sdkFx, env });
  const sdk346Sri = `sha512-${await digestFile(sdk346, "sha512", "base64")}`;

  // Same version + different digest formats (sha256 vs sha512 SRI) + identical bytes -> deduplicates
  const dedupCli = await resolvePackagePair(
    "CLI",
    { version: "2.1.337", integrity: cli337Sha256, archive: cli337 },
    { version: "2.1.337", integrity: cli337Sri, archive: cli337 },
    unpackCli,
    env,
  );
  assert.equal(dedupCli.changed, false);
  assert.equal(dedupCli.ctrl, dedupCli.cand);

  // Same version + tampered candidate digest/file must NOT skip candidate digest verification
  await assert.rejects(() => resolvePackagePair(
    "CLI",
    { version: "2.1.337", integrity: cli337Sha256, archive: cli337 },
    { version: "2.1.337", integrity: cli337Sha256, archive: cli337Changed },
    unpackCli,
    env,
  ), /integrity mismatch/);

  // Same version + DIFFERENT bytes (even when candidate's own digest matches!) -> REJECTED
  await assert.rejects(() => resolvePackagePair(
    "CLI",
    { version: "2.1.337", integrity: cli337Sha256, archive: cli337 },
    { version: "2.1.337", integrity: cli337ChangedSri, archive: cli337Changed },
    unpackCli,
    env,
  ), /changed archive bytes at same CLI version/);

  // Distinct CLI and SDK pairs -> verify exact matrix counts (2 for single-side, 4 for both, error for none)
  const changedCli = await resolvePackagePair(
    "CLI",
    { version: "2.1.337", integrity: cli337Sha256, archive: cli337 },
    { version: "2.1.346", integrity: cli346Sri, archive: cli346 },
    unpackCli,
    env,
  );
  const dedupSdk = await resolvePackagePair(
    "SDK",
    { version: "0.3.321", integrity: sdk321Sri, archive: sdk321 },
    { version: "0.3.321", integrity: sdk321Sri, archive: sdk321 },
    unpackSdk,
    env,
  );
  const changedSdk = await resolvePackagePair(
    "SDK",
    { version: "0.3.321", integrity: sdk321Sri, archive: sdk321 },
    { version: "0.3.346", integrity: sdk346Sri, archive: sdk346 },
    unpackSdk,
    env,
  );
  assert.equal(buildMatrix(changedCli, dedupSdk).length, 2);
  assert.equal(buildMatrix(dedupCli, changedSdk).length, 2);
  assert.equal(buildMatrix(changedCli, changedSdk).length, 4);
  assert.throws(() => buildMatrix(dedupCli, dedupSdk), /at least one distinct/);

  // Directory instead of executable binary
  fs.writeFileSync(join(pkgDir, "package.json"), JSON.stringify(cliManifest));
  fs.unlinkSync(join(pkgDir, "claude"));
  fs.mkdirSync(join(pkgDir, "claude"));
  runCmd("/bin/tar", ["-czf", archive, "package"], { cwd: fx, env });
  const dirArchiveSha = await digestFile(archive, "sha256", "hex");
  await assert.rejects(() => unpackCli("dir-bin", "2.1.337", `sha256:${dirArchiveSha}`, archive, env), /missing or unsafe package\/claude/);

  // External symlink escape inside archive
  fs.rmdirSync(join(pkgDir, "claude"));
  fs.symlinkSync("/bin/sh", join(pkgDir, "claude"));
  runCmd("/bin/tar", ["-czf", archive, "package"], { cwd: fx, env });
  assert.throws(() => extractNpmTarball(archive, join(root, "escape"), env), /unsafe archive entry/);

  // Bundled optional CLI package shadowing rejection
  const badHost = join(root, "bad-sdk-host");
  fs.mkdirSync(join(badHost, "node_modules/@anthropic-ai/claude-agent-sdk"), { recursive: true });
  fs.mkdirSync(join(badHost, "node_modules/@anthropic-ai/claude-agent-sdk-linux-x64"), { recursive: true });
  assert.throws(() => checkNoBundledCli(badHost), /unexpected packages/);
  console.log("Verified cross-digest deduplication (2 vs 4 pairs), rejected changed bytes at same version, integrity/mode/symlink/shadowing faults");

  // 3. Real first-query ESM import trace negative control (loads a decoy sdk.mjs via real registerHooks)
  activeContext.scenario = "sdk-trace";
  const decoyRoot = join(root, "decoy-host");
  const decoySdk = join(decoyRoot, "node_modules/@anthropic-ai/claude-agent-sdk");
  fs.mkdirSync(join(decoyRoot, "drivers"), { recursive: true });
  fs.mkdirSync(decoySdk, { recursive: true });
  const decoyTraceLog = join(root, "decoy-trace.jsonl");
  const decoyHook = join(root, "decoy-hook.mjs");
  fs.writeFileSync(decoyHook, SDK_TRACE_HOOK_SOURCE);
  fs.writeFileSync(join(decoySdk, "package.json"), JSON.stringify({ name: "@anthropic-ai/claude-agent-sdk", version: "0.3.999", type: "module", main: "sdk.mjs" }));
  fs.writeFileSync(join(decoySdk, "sdk.mjs"), "export function query() { return 'decoy'; }\n");
  const decoyDriver = join(decoyRoot, "drivers/claude.mjs");
  fs.writeFileSync(decoyDriver, "import { query } from '@anthropic-ai/claude-agent-sdk'; console.log(process.pid, query());\n");
  const out = runCmd("/bin/node", ["--import", decoyHook, decoyDriver], {
    cwd: decoyRoot,
    env: { ...env, PROOF_SDK_TRACE_LOG: decoyTraceLog },
  });
  const decoyPid = Number(out.split(" ")[0]);
  const decoyRecords = readJsonl(decoyTraceLog);
  const decoySha = await digestFile(join(decoySdk, "sdk.mjs"), "sha256", "hex");
  verifySdkTrace(decoyRecords, {
    hostPid: decoyPid,
    driverUrl: pathToFileURL(decoyDriver).href,
    sdkEntryPath: join(decoySdk, "sdk.mjs"),
    sdkVersion: "0.3.999",
    sdkEntrySha256: decoySha,
  });
  assert.throws(() => verifySdkTrace(decoyRecords, {
    hostPid: decoyPid,
    driverUrl: pathToFileURL(decoyDriver).href,
    sdkEntryPath: join(decoySdk, "sdk.mjs"),
    sdkVersion: "0.3.346",
    sdkEntrySha256: decoySha,
  }), /loaded SDK package version mismatch/);
  assert.throws(() => verifySdkTrace(decoyRecords, {
    hostPid: decoyPid,
    driverUrl: pathToFileURL(decoyDriver).href,
    sdkEntryPath: join(decoySdk, "sdk.mjs"),
    sdkVersion: "0.3.999",
    sdkEntrySha256: "f".repeat(64),
  }), /loaded SDK module SHA-256 mismatch/);
  assert.throws(() => verifySdkTrace(decoyRecords, {
    hostPid: decoyPid,
    driverUrl: "file:///wrong/drivers/claude.mjs",
    sdkEntryPath: join(decoySdk, "sdk.mjs"),
    sdkVersion: "0.3.999",
    sdkEntrySha256: decoySha,
  }), /unexpected parent module/);
  console.log("Verified real first-query ESM import hook and rejected mismatched SDK version, SHA-256 and importer");

  // 4. Identity (exit 2 class) vs behavioral finding classification (exit 1 class) + sanitization controls
  activeContext.scenario = "findings-classification";
  const goodProc = {
    exe: "/tmp/cli/claude", exeSha256: "b".repeat(64),
    claudeAgentSdkVersion: "0.3.346", claudeCodeEntrypoint: "conn",
    uidLine: "60001\t60001\t60001\t60001", capLine: "0000000000000000", noNewPrivs: "1", hasResumeFlag: true,
  };
  verifyClaudeIdentity(goodProc, { cliPath: "/tmp/cli/claude", cliBinSha256: "b".repeat(64), sdkVersion: "0.3.346" });
  // Missing --resume flag must NOT throw an exit-2 identity error; it is classified as a resume finding below.
  verifyClaudeIdentity({ ...goodProc, hasResumeFlag: false }, { cliPath: "/tmp/cli/claude", cliBinSha256: "b".repeat(64), sdkVersion: "0.3.346" });
  assert.throws(() => verifyClaudeIdentity(goodProc, { cliPath: "/tmp/other/claude", cliBinSha256: "b".repeat(64), sdkVersion: "0.3.346" }), /wrong CLI mapped executable/);
  assert.throws(() => verifyClaudeIdentity(goodProc, { cliPath: "/tmp/cli/claude", cliBinSha256: "c".repeat(64), sdkVersion: "0.3.346" }), /wrong CLI mapped executable SHA-256/);
  assert.throws(() => verifyClaudeIdentity(goodProc, { cliPath: "/tmp/cli/claude", cliBinSha256: "b".repeat(64), sdkVersion: "0.3.321" }), /wrong CLAUDE_AGENT_SDK_VERSION/);

  const goodEvidence = {
    turn1DeniedBlockedFileAbsent: true, turn1DeniedTokenAbsent: true,
    turn1AllowedFilePresent: true, turn1AllowedTokenSeen: true,
    turn1McpToolExposed: true, turn1ElicitationSeen: true,
    turn1ElicitationPromptPresent: true, turn1ElicitationPromptMatched: true,
    turn1ElicitationServerAccepted: true, turn1ElicitationServerAction: "accept",
    turn1ElicitationTokenSeen: true,
    turn1Model: MODEL, turn1Effort: "high", turn1RequestCount: 4,
    turn2Model: MODEL, turn2Effort: "low", turn2HistoryPresent: true, turn2SameProcesses: true,
    turn3Interrupted: true, turn3Status: "interrupted",
    turn4Model: MODEL, turn4ResumeFlag: true, turn4FreshProcesses: true,
    turn4HistoryPresent: true, turn4ReadPresent: true,
    unexpectedHttpCount: 0,
  };
  assert.deepEqual(evaluateIntegrationEvidence(goodEvidence), []);

  // Verify each behavioral violation produces an allowlisted finding with expected vs observed (no raw leakage)
  assert.deepEqual(
    evaluateIntegrationEvidence({ ...goodEvidence, turn1DeniedBlockedFileAbsent: false }).map(formatFinding),
    ["turn1:tool:denied-file-created(expected=absent,observed=present)"],
  );
  assert.deepEqual(
    evaluateIntegrationEvidence({ ...goodEvidence, turn1ElicitationServerAccepted: false, turn1ElicitationServerAction: "decline" }).map(formatFinding),
    ["turn1:mcp:elicitation-server-reply(expected=accept,observed=decline)"],
  );
  assert.deepEqual(
    evaluateIntegrationEvidence({ ...goodEvidence, turn2Effort: "high" }).map(formatFinding),
    ["turn2:effort:followup-effort(expected=low,observed=high)"],
  );
  assert.deepEqual(
    evaluateIntegrationEvidence({ ...goodEvidence, turn2HistoryPresent: false }).map(formatFinding),
    ["turn2:history:turn1-context(expected=present,observed=absent)"],
  );
  assert.deepEqual(
    evaluateIntegrationEvidence({ ...goodEvidence, turn3Interrupted: false, turn3Status: "completed" }).map(formatFinding),
    ["turn3:interruption:wait-status(expected=interrupted,observed=completed)"],
  );
  assert.deepEqual(
    evaluateIntegrationEvidence({ ...goodEvidence, turn4ResumeFlag: false }).map(formatFinding),
    ["turn4:resume:cli-resume-flag(expected=--resume,observed=absent)"],
  );
  // Untrusted raw strings in model/effort/status/action must sanitize to "unknown"
  const rawFindings = evaluateIntegrationEvidence({
    ...goodEvidence,
    turn1Model: "sk-ant-secret\nraw payload",
    turn2Effort: "raw vendor effort",
    turn3Interrupted: false,
    turn3Status: "weird-raw-status",
    turn1ElicitationServerAccepted: false,
    turn1ElicitationServerAction: "secret-action",
  }).map(formatFinding);
  assert.ok(rawFindings.includes(`turn1:model:request-model(expected=${MODEL},observed=unknown)`));
  assert.ok(rawFindings.includes("turn2:effort:followup-effort(expected=low,observed=unknown)"));
  assert.ok(rawFindings.includes("turn3:interruption:wait-status(expected=interrupted,observed=unknown)"));
  assert.ok(rawFindings.includes("turn1:mcp:elicitation-server-reply(expected=accept,observed=unknown)"));

  // Model mode: disposable ID and levels, every level sent once, the omitted one resolved to the default
  const proposed = parseModelTarget("claude-opus-9-9", "low,high,max", "high");
  assert.deepEqual(modelRuns(proposed).map((r) => [r.first, r.second]), [[null, "low"], ["high", "max"]]);
  assert.deepEqual(
    modelRuns(parseModelTarget("claude-opus-9-9", "low,high", "low")).map((r) => [r.first, r.second]),
    [[null, "low"], ["high", "low"]],
  );
  const effortless = parseModelTarget("claude-haiku-9-9", "none", "none");
  assert.deepEqual(modelRuns(effortless).map((r) => [r.first, r.second]), [[null, null]]);
  for (const bad of [
    ["gpt-9-astra", "low", "low"], ["claude-opus-9-9 x", "low", "low"], ["claude-opus-9-9", "huge", "huge"],
    ["claude-opus-9-9", "low,low", "low"], ["claude-opus-9-9", "low", "high"], ["claude-opus-9-9", "none", "low"],
  ]) assert.throws(() => parseModelTarget(...bad), assert.AssertionError);
  assert.deepEqual(selectionFor("claude-opus-9-9", null), { instanceId: "claudeProof", model: "claude-opus-9-9" });
  const [omittedRun] = modelRuns(proposed);
  const omittedEvidence = {
    ...goodEvidence, turn1Model: "claude-opus-9-9", turn2Model: "claude-opus-9-9", turn4Model: "claude-opus-9-9",
    turn1Effort: "high", turn2Effort: "low",
  };
  assert.deepEqual(evaluateIntegrationEvidence(omittedEvidence, omittedRun), []);
  assert.deepEqual(evaluateIntegrationEvidence({ ...omittedEvidence, turn1Effort: null }, omittedRun), []);
  assert.deepEqual(
    evaluateIntegrationEvidence({ ...omittedEvidence, turn1Effort: "medium", turn2Model: MODEL }, omittedRun).map(formatFinding),
    [
      "turn1:effort:request-effort(expected=default-high,observed=medium)",
      `turn2:model:request-model(expected=claude-opus-9-9,observed=${MODEL})`,
    ],
  );
  const listed = (slug, levels) => ({
    models: [{ slug, capabilities: { optionDescriptors: [{ id: "effort", options: levels.map((id) => ({ id })) }] } }],
  });
  assert.deepEqual(evaluateListing(listed("claude-opus-9-9", ["default", "low", "high", "max"]), proposed), []);
  assert.deepEqual(
    evaluateListing(listed("claude-opus-9-9", ["low", "high"]), proposed).map(formatFinding),
    ["listing:effort:effort-listed(expected=max,observed=missing)"],
  );
  assert.deepEqual(
    evaluateListing(listed("opus", ["low", "high", "max"]), proposed).map(formatFinding),
    ["listing:model:model-listed(expected=claude-opus-9-9,observed=missing)"],
  );
  console.log("Verified model mode inputs, level pairing, omitted-effort default and exact listing");

  const runId = "run-1";
  const goodEvents = [
    { runId, type: "message.updated", streaming: 1, payload: { role: "assistant", text: TURN1_STREAM_PARA, streaming: true } },
    { runId, type: "message.updated", streaming: 0, payload: { role: "assistant", text: TURN1_ANSWER, streaming: false } },
    { runId, type: "provider-turn.updated", streaming: 0, payload: { id: "turn-1", status: "completed" } },
    { runId, type: "run.updated", streaming: 0, payload: { id: runId, status: "completed" } },
  ];
  assert.deepEqual(evaluateRunOutcome(goodEvents, runId, "completed", { scenario: "turn1", expectedAnswer: TURN1_ANSWER, requireStreaming: true }), []);
  assert.deepEqual(
    evaluateRunOutcome(goodEvents.slice(1), runId, "completed", { scenario: "turn1", expectedAnswer: TURN1_ANSWER, requireStreaming: true }).map(formatFinding),
    ["turn1:streaming:paragraph-snapshot(expected=>=1,observed=0)"],
  );
  assert.deepEqual(
    evaluateRunOutcome([{ runId, type: "run.updated", streaming: 0, payload: { id: runId, status: "failed" } }, ...goodEvents], runId, "completed", { scenario: "turn1" }).map(formatFinding),
    ["turn1:completion:run-terminal(expected=completed,observed=failed->completed)"],
  );
  assert.ok(
    evaluateRunOutcome(goodEvents.map((e) => e.type === "run.updated" ? { ...e, runId: "other" } : e), runId, "completed", { scenario: "turn1" })
      .some((f) => f.code === "run-entity"),
  );
  assert.deepEqual(evaluateRunOutcome([
    { runId, type: "run.updated", streaming: 0, payload: { id: runId, status: "interrupted", checkpointId: null } },
    { runId, type: "run.updated", streaming: 0, payload: { id: runId, status: "interrupted", checkpointId: "cp-1" } },
  ], runId, "interrupted", { scenario: "turn3" }), []);
  assert.deepEqual(
    evaluateRunOutcome([
      { runId, type: "run.updated", streaming: 0, payload: { id: runId, status: "interrupted", checkpointId: null } },
      { runId, type: "run.updated", streaming: 0, payload: { id: runId, status: "interrupted", checkpointId: null } },
    ], runId, "interrupted", { scenario: "turn3" }).map(formatFinding),
    ["turn3:completion:run-terminal(expected=interrupted,observed=interrupted->interrupted)"],
  );
  assert.deepEqual(
    evaluateRunOutcome([
      { runId, type: "run.updated", streaming: 0, payload: { id: runId, status: "interrupted", checkpointId: null } },
      { runId, type: "run.updated", streaming: 0, payload: { id: runId, status: "completed", checkpointId: "cp-1" } },
    ], runId, "interrupted", { scenario: "turn3" }).map(formatFinding),
    ["turn3:completion:run-terminal(expected=interrupted,observed=interrupted->completed)"],
  );
  console.log("Verified identity rejection (exit 2) vs sanitized behavioral findings (exit 1) across tool, MCP, effort, history, interrupt/resume, streaming and completion");
}

// ---- Main entrypoint (runs inside private PID 1 unprivileged chroot) ----

async function main() {
  activeContext.pair = "isolation";
  activeContext.scenario = "isolation";
  assert.equal(process.platform, "linux", "linux required");
  assert.equal(process.arch, "x64", "x64 required");
  assert.equal(process.pid, 1, "start in a private PID namespace");
  checkPrivileges("self");
  assert.throws(() => process.setuid(0), { code: "EPERM" });
  assert.match(process.env.PROOF_CANARY ?? "", /^\/tmp\/conn-claude-proof-stage\.\w+\/canary$/, "use claude-proof.sh");
  for (const path of [process.env.PROOF_CANARY, "/etc", "/srv", "/home", "/run", "/usr", "/bin/sudo"]) {
    assert.throws(() => fs.lstatSync(path), { code: "ENOENT" }, "host path visible");
  }
  assert.deepEqual(Object.keys(networkInterfaces()), ["lo"], "loopback-only network required");
  const egressResult = await new Promise((res) => {
    const sock = createConnection({ host: "1.1.1.1", port: 443 });
    const timer = setTimeout(() => { sock.destroy(); res("timeout"); }, 1500);
    sock.on("connect", () => { clearTimeout(timer); sock.destroy(); res("CONNECTED"); });
    sock.on("error", (e) => { clearTimeout(timer); res(e.code || e.message); });
  });
  assert.notEqual(egressResult, "CONNECTED", "external egress must be blocked");
  console.log(`Isolation verified, external canary inaccessible, uid=60001, no-new-privs, setuid(0) denied, loopback only (egress=${egressResult})`);

  if (selfTest) {
    await runSelfTest();
    return;
  }

  activeContext.pair = "setup";
  activeContext.scenario = "unpack-and-verify";
  if (modelMode) return runModelMode();
  const env = sealedRunEnv(root, { PATH: "/bin", TMPDIR: root });
  const connServerBin = fs.realpathSync(resolve(rawArgs[0]));
  const connServerHash = await digestFile(connServerBin, "sha256", "hex");
  console.log(`Conn Server ${connServerBin} sha256=${connServerHash}`);

  const cliPair = await resolvePackagePair(
    "CLI",
    { version: rawArgs[1], integrity: rawArgs[2], archive: rawArgs[3] },
    { version: rawArgs[4], integrity: rawArgs[5], archive: rawArgs[6] },
    unpackCli,
    env,
  );
  const sdkPair = await resolvePackagePair(
    "SDK",
    { version: rawArgs[7], integrity: rawArgs[8], archive: rawArgs[9] },
    { version: rawArgs[10], integrity: rawArgs[11], archive: rawArgs[12] },
    unpackSdk,
    env,
  );
  await runMatrix(connServerBin, connServerHash, buildMatrix(cliPair, sdkPair));
}

// One verified CLI and SDK. The model and its levels vary, so there is no control release.
async function runModelMode() {
  const target = parseModelTarget(rawArgs[1], rawArgs[2], rawArgs[3]);
  const [bin, cliVersion, cliIntegrity, cliArchive, sdkVersion, sdkIntegrity, sdkArchive] = rawArgs.slice(4);
  const env = sealedRunEnv(root, { PATH: "/bin", TMPDIR: root });
  const connServerBin = fs.realpathSync(resolve(bin));
  const connServerHash = await digestFile(connServerBin, "sha256", "hex");
  console.log(`Conn Server ${connServerBin} sha256=${connServerHash}`);
  const cliPkg = await unpackCli("pinned", cliVersion, cliIntegrity, cliArchive, env);
  const sdkPkg = await unpackSdk("pinned", sdkVersion, sdkIntegrity, sdkArchive, env);
  await runMatrix(connServerBin, connServerHash, modelRuns(target).map((run, index) => ({
    cliPkg, sdkPkg, otherCli: null, otherSdk: null, target: run, listing: index === 0 ? target : null,
  })));
}

async function runMatrix(connServerBin, connServerHash, matrix) {
  const results = [];
  for (const { cliPkg, sdkPkg, otherCli, otherSdk, target, listing } of matrix) {
    const deadline = setTimeout(() => {
      console.error(`Proof incomplete pair=cli=${cliPkg.version}+sdk=${sdkPkg.version} scenario=${activeContext.scenario} timeout`);
      process.exit(2);
    }, 120000);
    try {
      results.push(await runPair(connServerBin, connServerHash, cliPkg, sdkPkg, otherCli, otherSdk, target, listing));
    } finally {
      clearTimeout(deadline);
    }
  }

  const failedPairs = results.filter((r) => !r.ok);
  if (failedPairs.length > 0) {
    const summary = failedPairs
      .map((r) => `cli=${r.cli}+sdk=${r.sdk}[${r.findings.map(formatFinding).join(";")}]`)
      .join(" ");
    console.error(`Proof mismatches in ${failedPairs.length}/${results.length} pair(s): ${summary}`);
    // The launcher maps 10 -> exit 1 for completed pairs with behavioral findings.
    process.exitCode = 10;
    return;
  }
  console.log(`ALL ${results.length} PAIR(S) PASSED (required-field MCP elicitation form support remains unclaimed)`);
}

try {
  await main();
} catch (error) {
  // Never print CLI output, credentials, request bodies, Conn Server logs or raw vendor data.
  const label = error instanceof assert.AssertionError && !error.generatedMessage
    ? sanitizeReason(error.message)
    : (error?.name ?? "Error");
  const line = error?.stack?.match(/claude-proof\.mjs:(\d+)/)?.[1] ?? "?";
  console.error(
    `Proof incomplete pair=${activeContext.pair} scenario=${activeContext.scenario} at line ${line} (${error?.code ?? "error"}) ${label}`,
  );
  process.exit(2);
}
