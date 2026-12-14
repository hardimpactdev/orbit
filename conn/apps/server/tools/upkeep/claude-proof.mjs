// Manual Linux Claude proof. Exercises the real Station binary, helpers/sdk-host,
// @anthropic-ai/claude-agent-sdk and @anthropic-ai/claude-code-linux-x64 in OS isolation.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { once } from "node:events";
import * as fs from "node:fs";
import { createServer } from "node:http";
import { createConnection, createServer as createNetServer } from "node:net";
import { networkInterfaces } from "node:os";
import { dirname, join, resolve } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { pathToFileURL } from "node:url";
import { McpSession } from "../../crates/conn-mcp/tools/mcp-client.mjs";
import { sealedRunEnv } from "../sealed-env.mjs";

const USAGE = `Run from conn/apps/server on Linux x86_64 with Node 24+, git, tar, curl and a real conn-server.
Tests the 4 combinations of Claude Code CLI (control/candidate) and @anthropic-ai/claude-agent-sdk
(control/candidate) — or 2 combinations when only one side changed — freshly isolated per pair.
Never uses moving latest URLs, old scratch paths, previously installed CLIs, accounts or secrets.

Inside each isolated pair, Station runs against synthetic loopback HTTP + stdio MCP fixtures:
  - Captures actual first-query loaded SDK module path, version and source SHA-256 from drivers/claude.mjs
  - Captures live /proc mapped CLI executable path, SHA-256, SDK env version and privilege isolation
  - Proves streaming, approved and denied tool side effects, MCP consent elicitation reply,
    follow-up effort change and history, interruption, cold resume (--resume) and process cleanup
  - Keeps required-field MCP elicitation form support unclaimed

Exit 0 means all pairs passed. Exit 1 reports completed runs with assertion mismatches.
Exit 2 means setup, isolation, identity or another proof check failed.

Run on a Linux x86_64 Orbit feature instance with sudo:
  tools/upkeep/claude-proof.sh --self-test
  tools/upkeep/claude-proof.sh --from-state STATE_FILE SERVER
  tools/upkeep/claude-proof.sh --from-rerun CLI_RERUN_JSON SDK_RERUN_JSON SERVER
  tools/upkeep/claude-proof.sh SERVER \\
    CLI_CTRL_VER INTEGRITY CLI_CTRL_TGZ CLI_CAND_VER INTEGRITY CLI_CAND_TGZ \\
    SDK_CTRL_VER INTEGRITY SDK_CTRL_TGZ SDK_CAND_VER INTEGRITY SDK_CAND_TGZ`;

const VERSION_RE = /^\d+\.\d+\.\d+$/;
const HOST = "127.0.0.1";
const MODEL = "claude-sonnet-4-6";
const TURN1_STREAM_PARA = "STREAM_PARAGRAPH_ONE";
const TURN1_FINAL_LINE = "STATION_TURN1_STREAM_COMPLETE";
const TURN1_ANSWER = `${TURN1_STREAM_PARA}\n\n${TURN1_FINAL_LINE}`;
const TURN2_ANSWER = "STATION_TURN2_LOW_COMPLETE";
const TURN4_ANSWER = "STATION_TURN4_RESUMED_COMPLETE";
const FILE_TOKEN = "STATION_FILE_TOKEN_31415";
const BLOCKED_TOKEN = "BLOCKED_STATION_9999";
const ELICIT_PROMPT = "Confirm synthetic proof consent?";
const ELICIT_TOKEN = "ELICITATION_ACCEPTED_TOKEN_8642";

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
  assert.fail(`unsupported integrity format: ${spec}`);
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
    const msg = error instanceof assert.AssertionError ? error.message.split("\n")[0] : error.message;
    console.error(`Invalid provider-releases observation: ${msg}`);
    process.exit(2);
  }
}

const selfTest = rawArgs.length === 1 && rawArgs[0] === "--self-test";
if (!selfTest && rawArgs.length !== 13) {
  console.log(USAGE);
  process.exit(2);
}

const root = fs.mkdtempSync("/tmp/conn-claude-proof-");
process.on("exit", () => fs.rmSync(root, { recursive: true, force: true }));
for (const signal of ["SIGINT", "SIGTERM"]) process.on(signal, () => process.exit(2));

// ---- Hashing, archive verification and unpacking ----

async function digestFile(file, algorithm = "sha256", encoding = "hex") {
  const hash = createHash(algorithm);
  for await (const chunk of fs.createReadStream(file)) hash.update(chunk);
  return hash.digest(encoding);
}

async function verifyArchiveIntegrity(file, integritySpec, label) {
  const { algorithm, encoding, expected } = parseIntegritySpec(integritySpec);
  const actual = await digestFile(file, algorithm, encoding);
  assert.equal(actual, expected, `${label} archive integrity mismatch`);
  return { algorithm, actual, sha256: algorithm === "sha256" && encoding === "hex" ? actual : await digestFile(file, "sha256", "hex") };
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
      `unsafe archive entry: ${name}`,
    );
  }
  fs.mkdirSync(destDir, { recursive: true });
  runCmd("/bin/tar", ["-xzf", archive, "-C", destDir, "--no-same-owner"], { cwd: root, env });
}

async function unpackCli(label, version, integrity, archivePath, env) {
  assert.match(version, VERSION_RE, `${label} CLI version`);
  const resolvedArchive = resolve(archivePath);
  const verified = await verifyArchiveIntegrity(resolvedArchive, integrity, `${label} CLI ${version}`);
  const destDir = join(root, `unpacked-cli-${label}-${version}`);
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
  return { version, integrity, archiveSha256: verified.sha256, path: cliPath, binSha256 };
}

async function unpackSdk(label, version, integrity, archivePath, env) {
  assert.match(version, VERSION_RE, `${label} SDK version`);
  const resolvedArchive = resolve(archivePath);
  const verified = await verifyArchiveIntegrity(resolvedArchive, integrity, `${label} SDK ${version}`);
  const destDir = join(root, `unpacked-sdk-${label}-${version}`);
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
  return { version, integrity, archiveSha256: verified.sha256, pkgRoot, entrySha256 };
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
  assert.deepEqual(entries, ["claude-agent-sdk"], `unexpected packages in sdk-host @anthropic-ai: ${entries.join(",")}`);
  assert.equal(fs.existsSync("/tmp/node_modules"), false, "parent /tmp/node_modules shadowing detected");
}

function verifySdkTrace(records, expected) {
  const matching = records.filter((r) => r.pid === expected.hostPid);
  assert.equal(matching.length, 1, `expected 1 first-query SDK import trace for sdk-host pid=${expected.hostPid}, got ${matching.length}`);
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
  assert.equal(claudeProc.claudeCodeEntrypoint, "t3-code", "wrong CLAUDE_CODE_ENTRYPOINT");
  assert.match(claudeProc.uidLine, /^60001\s+60001\s+60001\s+60001$/, "unexpected CLI uid");
  assert.equal(claudeProc.capLine, "0000000000000000", "unexpected CLI CapEff");
  assert.equal(claudeProc.noNewPrivs, "1", "CLI missing NoNewPrivs");
  if (expected.expectResume !== undefined) {
    assert.equal(claudeProc.hasResumeFlag, expected.expectResume, `expected hasResumeFlag=${expected.expectResume}`);
  }
}

async function inspectProcessTree(stationPid, sdkHostIndex, expectedCliPath) {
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
  const queue = [stationPid];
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

// ---- SQLite outcome & streaming evidence verification ----

function checkRunOutcome(events, runId, expectedStatus, { expectedAnswer = null, requireStreaming = false } = {}) {
  const runEvents = events.filter((e) => e.runId === runId);
  assert.ok(runEvents.length > 0, `no persisted events for run ${runId}`);
  if (requireStreaming) {
    const streamed = runEvents.filter((e) =>
      e.type === "message.updated" &&
      e.payload?.role === "assistant" &&
      (e.streaming === 1 || e.payload?.streaming === true),
    );
    assert.ok(streamed.length >= 1, `missing streaming snapshot for run ${runId}`);
  }
  if (expectedAnswer !== null) {
    const finals = runEvents.filter((e) =>
      e.type === "message.updated" &&
      e.payload?.role === "assistant" &&
      !e.streaming &&
      e.payload?.streaming === false,
    );
    assert.deepEqual(finals.map((e) => e.payload.text), [expectedAnswer], `assistant final answer mismatch for ${runId}`);
  }
  const activeRun = ["preparing", "queued", "starting", "running", "waiting"];
  const runUpdates = runEvents.filter((e) => e.type === "run.created" || e.type === "run.updated");
  const runIds = new Set(runUpdates.map((e) => e.payload?.id));
  assert.ok(runIds.size === 1 && runIds.has(runId), `expected one run entity for ${runId}`);
  const runTerminalEvents = runUpdates.filter((e) => !activeRun.includes(e.payload?.status));
  const runTerminal = runTerminalEvents.map((e) => e.payload?.status);
  if (expectedStatus === "interrupted" && runTerminalEvents.length === 2 &&
      runTerminalEvents[0].payload?.checkpointId == null &&
      typeof runTerminalEvents[1].payload?.checkpointId === "string") {
    assert.deepEqual(runTerminal, ["interrupted", "interrupted"], `expected interrupted run outcome for ${runId}`);
  } else {
    assert.deepEqual(runTerminal, [expectedStatus], `expected single terminal run outcome ${expectedStatus} for ${runId} (got ${JSON.stringify(runTerminal)})`);
  }

  if (expectedStatus === "completed") {
    const activeTurn = ["pending", "running"];
    const turnUpdates = runEvents.filter((e) => e.type === "provider-turn.created" || e.type === "provider-turn.updated");
    const turnIds = new Set(turnUpdates.map((e) => e.payload?.id));
    assert.ok(turnIds.size === 1 && Boolean(turnUpdates[0]?.payload?.id), `expected one provider-turn entity for ${runId}`);
    const turnTerminal = turnUpdates.map((e) => e.payload?.status).filter((s) => !activeTurn.includes(s));
    assert.deepEqual(turnTerminal, ["completed"], `expected single completed provider-turn for ${runId}`);
  }
}

function checkIntegrationEvidence(evidence) {
  assert.equal(evidence.turn1DeniedBlockedFileAbsent, true, "denied tool created blocked file");
  assert.equal(evidence.turn1DeniedTokenAbsent, true, "denied tool output leaked into request");
  assert.equal(evidence.turn1AllowedFilePresent, true, "allowed tool did not create side-effect file");
  assert.equal(evidence.turn1AllowedTokenSeen, true, "allowed tool output missing from request");
  assert.equal(evidence.turn1ElicitationPromptSeen, true, "missing mcp-elicitation runtimeRequest in Station");
  assert.equal(evidence.turn1ElicitationServerAccepted, true, "MCP server did not receive elicitation accept reply");
  assert.equal(evidence.turn1ElicitationTokenSeen, true, "MCP elicitation tool result missing from request");
  assert.equal(evidence.turn1Effort, "high", "Turn 1 effort mismatch");
  assert.equal(evidence.turn2Effort, "low", "Turn 2 follow-up effort did not transition to low");
  assert.equal(evidence.turn2HistoryPresent, true, "Turn 2 missing Turn 1 history");
  assert.equal(evidence.turn2SameProcesses, true, "Turn 2 did not reuse live sdk-host/claude processes");
  assert.equal(evidence.turn3Interrupted, true, "Turn 3 did not reach interrupted status");
  assert.equal(evidence.turn4ResumeFlag, true, "Turn 4 cold resume missing --resume flag");
  assert.equal(evidence.turn4FreshProcesses, true, "Turn 4 did not launch fresh sdk-host/claude processes");
  assert.equal(evidence.turn4HistoryPresent, true, "Turn 4 cold resume missing prior history");
  assert.equal(evidence.unexpectedHttpCount, 0, "unexpected HTTP requests recorded");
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

async function waitPendingRequest(rpc, threadId, answeredIds) {
  for (let i = 0; i < 160; i++) {
    const res = await rpc("orchestration.getThreadProjection", { threadId });
    const reqs = listEntities(res?.value, "runtimeRequests");
    const pending = reqs.find((r) => r.status === "pending" && !answeredIds.has(r.id));
    if (pending) return pending;
    await sleep(125);
  }
  throw new Error("Timed out waiting for pending runtimeRequest in Station");
}

function readJsonl(file) {
  if (!fs.existsSync(file)) return [];
  return fs.readFileSync(file, "utf8").split("\n").filter(Boolean).map((l) => JSON.parse(l));
}

// ---- Per-pair isolated end-to-end Station run ----

async function runPair(stationBin, stationHash, cliPkg, sdkPkg, otherCli, otherSdk) {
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
  let activeStationPid = 0;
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
        res.end(JSON.stringify({ error: { type: "not_found", message: `unexpected ${urlPath}` } }));
        return;
      }
      const tree = activeStationPid ? await inspectProcessTree(activeStationPid, sdkHostIndex, cliPkg.path) : null;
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

  // Configure isolated Station settings.json.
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

  runCmd(stationBin, ["project", "add", workspaceDir, "--title", "ProofWorkspace", "--state-dir", stateDir], { cwd: pairDir, env });

  const targetExes = [stationBin, cliPkg.path];
  const targetSubstrings = [sdkHostIndex, mcpServerScript];

  async function startStation() {
    const port = await freePort();
    const origin = `http://${HOST}:${port}`;
    const proc = spawn(
      stationBin,
      ["serve", `--host=${HOST}`, `--port=${port}`, "--no-browser", "--state-dir", stateDir, "--sdk-host", sdkHostIndex],
      { env, cwd: pairDir, stdio: ["ignore", "pipe", "pipe"] },
    );
    activeStationPid = proc.pid;
    let logs = "";
    proc.stdout.on("data", (d) => { logs += d; });
    proc.stderr.on("data", (d) => { logs += d; });
    const exited = once(proc, "exit");

    assert.equal(await digestFile(`/proc/${proc.pid}/exe`, "sha256", "hex"), stationHash, "Station binary digest changed");
    let ready = false;
    for (let i = 0; i < 100 && !ready; i++) {
      ready = await fetch(`${origin}/.well-known/t3/environment`).then((r) => r.ok, () => false);
      if (!ready) await sleep(150);
    }
    assert.ok(ready, "Station did not become ready");

    const token = runCmd(
      stationBin,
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
      getLogs: () => logs,
      async stop() {
        try { ws.close(); } catch {}
        try { await mcp.close(); } catch {}
        proc.kill("SIGTERM");
        const force = setTimeout(() => proc.kill("SIGKILL"), 10000);
        const [code] = await exited;
        clearTimeout(force);
        activeStationPid = 0;
        assert.equal(code, 0, "graceful Station shutdown");
        for (let i = 0; i < 40; i++) {
          if (countSurvivingTargetProcs(targetExes, targetSubstrings) === 0) break;
          await sleep(100);
        }
        assert.equal(countSurvivingTargetProcs(targetExes, targetSubstrings), 0, "leftover processes after Station shutdown");
      },
    };
  }

  function assertTreeAndTrace(tree, expectResume) {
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
      expectResume,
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

  let station = null;
  try {
    // === SESSION 1: Turn 1 (deny+allow+MCP elicitation+streaming) -> Turn 2 (effort=low+history) -> Turn 3 (interrupt) ===
    station = await startStation();
    const projects = (await station.mcp.callTool("conn_project_list", {})).result.structuredContent;
    const project = projects.projects.find((p) => p.workspaceRoot === fs.realpathSync(workspaceDir));
    assert.ok(project, "registered project not found in Station");

    let t1Step = 0;
    let t1FirstReq = null;
    let t1DeniedBlockedFileAbsent = false;
    let t1DeniedTokenAbsent = false;
    let t1AllowedFilePresent = false;
    let t1AllowedTokenSeen = false;
    let t1ElicitationTokenSeen = false;
    activeHandler = async (_req, res, body, rec) => {
      t1Step++;
      if (t1Step === 1) {
        t1FirstReq = rec;
        sendToolUseSse(res, body.model, "toolu_st_deny_1", "Bash",
          { command: `touch blocked-station.flag && echo ${BLOCKED_TOKEN}` }, "msg_st_1_1");
      } else if (t1Step === 2) {
        const lastUser = JSON.stringify(body.messages.at(-1));
        t1DeniedBlockedFileAbsent = !fs.existsSync(join(workspaceDir, "blocked-station.flag"));
        t1DeniedTokenAbsent = !lastUser.includes(BLOCKED_TOKEN);
        sendToolUseSse(res, body.model, "toolu_st_allow_2", "Bash",
          { command: "touch allowed-station.flag && cat proof-note.txt" }, "msg_st_1_2");
      } else if (t1Step === 3) {
        const lastUser = JSON.stringify(body.messages.at(-1));
        t1AllowedFilePresent = fs.existsSync(join(workspaceDir, "allowed-station.flag"));
        t1AllowedTokenSeen = lastUser.includes(FILE_TOKEN);
        assert.ok(rec.toolNames.includes("mcp__elicitproof__confirm_consent"), "elicitproof MCP tool not exposed to Claude");
        sendToolUseSse(res, body.model, "toolu_st_elicit_3", "mcp__elicitproof__confirm_consent", {}, "msg_st_1_3");
      } else {
        const lastUser = JSON.stringify(body.messages.at(-1));
        t1ElicitationTokenSeen = lastUser.includes(ELICIT_TOKEN);
        // Two chunks split by a paragraph boundary + 450ms so paragraph streaming persists a streaming=1 snapshot.
        await sendStreamedTextSse(res, body.model, [`${TURN1_STREAM_PARA}\n\n`, TURN1_FINAL_LINE], "msg_st_1_4", 450);
      }
    };

    const launchRes = await station.mcp.callTool("conn_thread_launch", {
      projectId: project.id,
      title: "Station Claude Proof",
      message: "Run denied command, allowed command, MCP consent elicitation, and reply.",
      modelSelection: { instanceId: "claudeProof", model: MODEL, options: { effort: "high" } },
      runtimeMode: "approval-required",
      interactionMode: "default",
      workspaceStrategy: { type: "root" },
      clientRequestId: `claude-proof-launch-${cliPkg.version}-${sdkPkg.version}`,
    });
    assert.equal(launchRes.result?.isError, false, "conn_thread_launch failed");
    const { threadId, runId: run1Id } = launchRes.result.structuredContent;

    const answeredIds = new Set();
    // 1. Decline blocked Bash tool
    const req1 = await waitPendingRequest(station.rpc, threadId, answeredIds);
    answeredIds.add(req1.id);
    const resp1 = await station.rpc("orchestration.dispatchCommand", {
      type: "runtime-request.respond", commandId: "cmd-deny-1", threadId, requestId: req1.id, decision: "decline",
    });
    assert.equal(resp1?._tag, "Success", "decline runtimeRequest failed");

    // 2. Accept allowed Bash tool
    const req2 = await waitPendingRequest(station.rpc, threadId, answeredIds);
    answeredIds.add(req2.id);
    const resp2 = await station.rpc("orchestration.dispatchCommand", {
      type: "runtime-request.respond", commandId: "cmd-accept-2", threadId, requestId: req2.id, decision: "accept",
    });
    assert.equal(resp2?._tag, "Success", "accept runtimeRequest failed");

    // 3. Handle MCP tool permission (if prompted) and MCP consent elicitation approval card
    let sawElicitationPrompt = false;
    for (let i = 0; i < 3 && !sawElicitationPrompt; i++) {
      const req = await waitPendingRequest(station.rpc, threadId, answeredIds);
      answeredIds.add(req.id);
      if (req.kind === "mcp-elicitation") {
        const proj = (await station.rpc("orchestration.getThreadProjection", { threadId })).value;
        const item = listEntities(proj, "turnItems").find((it) => it.requestId === req.id);
        assert.equal(item?.prompt, ELICIT_PROMPT, "mcp-elicitation prompt mismatch");
        sawElicitationPrompt = true;
      }
      const resp = await station.rpc("orchestration.dispatchCommand", {
        type: "runtime-request.respond", commandId: `cmd-mcp-${i}`, threadId, requestId: req.id, decision: "accept",
      });
      assert.equal(resp?._tag, "Success", "accept MCP/elicitation runtimeRequest failed");
    }

    const wait1 = await station.mcp.callTool("conn_thread_wait", { threadId, runId: run1Id, timeoutMs: 30000 });
    if (serverFailure) throw serverFailure;
    assert.equal(wait1.result?.isError, false, "wait1 failed");
    assert.equal(t1Step, 4, `expected 4 API requests in Turn 1, got ${t1Step}`);
    assert.equal(t1FirstReq.model, MODEL, "Turn 1 model mismatch");
    const id1 = assertTreeAndTrace(t1FirstReq.tree, false);

    const mcpEvents = readJsonl(mcpLog);
    const elicitReplyEvent = mcpEvents.find((e) => e.event === "elicitation_reply");
    const elicitServerAccepted = elicitReplyEvent?.reply?.result?.action === "accept" &&
      typeof elicitReplyEvent?.reply?.result?.content === "object";

    // === Turn 2: configure effort=low and send follow-up on same live session ===
    const cfgRes = await station.mcp.callTool("conn_thread_configure", {
      threadId,
      modelSelection: { instanceId: "claudeProof", model: MODEL, options: { effort: "low" } },
    });
    assert.equal(cfgRes.result?.isError, false, "conn_thread_configure failed");

    let t2Req = null;
    activeHandler = async (_req, res, body, rec) => {
      t2Req = rec;
      await sendStreamedTextSse(res, body.model, [TURN2_ANSWER], "msg_st_2");
    };
    const send2 = await station.mcp.callTool("conn_thread_send", {
      threadId, message: "Follow up at low effort.", clientRequestId: "claude-proof-send-2",
    });
    assert.equal(send2.result?.isError, false, "send2 failed");
    const run2Id = send2.result.structuredContent.runId;
    const wait2 = await station.mcp.callTool("conn_thread_wait", { threadId, runId: run2Id, timeoutMs: 30000 });
    assert.equal(wait2.result?.isError, false, "wait2 failed");
    const id2 = assertTreeAndTrace(t2Req.tree, false);

    // === Turn 3: interrupt mid-stream ===
    let t3Started;
    const t3Ready = new Promise((r) => { t3Started = r; });
    let t3Release = null;
    activeHandler = async (req, res, body) => {
      res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache" });
      res.write(sseChunk("message_start", {
        type: "message_start",
        message: { id: "msg_st_3", type: "message", role: "assistant", model: body.model, content: [], stop_reason: null, stop_sequence: null, usage: { input_tokens: 180, output_tokens: 1 } },
      }));
      res.write(sseChunk("content_block_start", { type: "content_block_start", index: 0, content_block: { type: "text", text: "" } }));
      res.write(sseChunk("content_block_delta", { type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "PARTIAL_STATION_STREAM" } }));
      t3Started();
      await new Promise((r) => { t3Release = r; req.on("close", r); });
      try { res.end(); } catch {}
    };
    const send3 = await station.mcp.callTool("conn_thread_send", {
      threadId, message: "Stream until interrupted.", clientRequestId: "claude-proof-send-3",
    });
    assert.equal(send3.result?.isError, false, "send3 failed");
    const run3Id = send3.result.structuredContent.runId;
    await t3Ready;
    await sleep(250);
    const intrRes = await station.mcp.callTool("conn_thread_interrupt", { threadId, runId: run3Id });
    assert.equal(intrRes.result?.isError, false, "conn_thread_interrupt failed");
    const wait3 = await station.mcp.callTool("conn_thread_wait", { threadId, runId: run3Id, timeoutMs: 30000 });
    t3Release?.();
    assert.equal(wait3.result?.isError, false, "wait3 failed");
    const turn3Status = wait3.result.structuredContent?.status ?? wait3.result.structuredContent?.run?.status ?? null;

    await station.stop();
    station = null;

    // === SESSION 2: Restart Station + shared sdk-host on SAME stateDir, verify cold --resume ===
    station = await startStation();
    let t4Req = null;
    activeHandler = async (_req, res, body, rec) => {
      t4Req = rec;
      await sendStreamedTextSse(res, body.model, [TURN4_ANSWER], "msg_st_4");
    };
    const send4 = await station.mcp.callTool("conn_thread_send", {
      threadId, message: "Resume after Station restart.", clientRequestId: "claude-proof-send-4",
    });
    assert.equal(send4.result?.isError, false, "send4 failed");
    const run4Id = send4.result.structuredContent.runId;
    const wait4 = await station.mcp.callTool("conn_thread_wait", { threadId, runId: run4Id, timeoutMs: 30000 });
    assert.equal(wait4.result?.isError, false, "wait4 failed");
    const id4 = assertTreeAndTrace(t4Req.tree, true);
    const read4 = (await station.mcp.callTool("conn_thread_read", { threadId })).result.structuredContent;
    assert.ok(JSON.stringify(read4).includes(TURN4_ANSWER), "Turn 4 answer missing from conn_thread_read");

    await station.stop();
    station = null;

    // === Audit engine.sqlite for streaming snapshot & single terminal outcomes ===
    const { DatabaseSync } = await import("node:sqlite");
    const db = new DatabaseSync(join(stateDir, "engine.sqlite"), { readOnly: true });
    let events;
    try {
      const rows = db.prepare("SELECT event, streaming FROM events WHERE thread_id = ? ORDER BY seq").all(threadId);
      events = rows.map(({ event, streaming }) => ({ ...JSON.parse(event), streaming }));
    } finally {
      db.close();
    }
    checkRunOutcome(events, run1Id, "completed", { expectedAnswer: TURN1_ANSWER, requireStreaming: true });
    checkRunOutcome(events, run2Id, "completed", { expectedAnswer: TURN2_ANSWER });
    checkRunOutcome(events, run3Id, "interrupted");
    checkRunOutcome(events, run4Id, "completed", { expectedAnswer: TURN4_ANSWER });

    const evidence = {
      turn1DeniedBlockedFileAbsent: t1DeniedBlockedFileAbsent,
      turn1DeniedTokenAbsent: t1DeniedTokenAbsent,
      turn1AllowedFilePresent: t1AllowedFilePresent,
      turn1AllowedTokenSeen: t1AllowedTokenSeen,
      turn1ElicitationPromptSeen: sawElicitationPrompt,
      turn1ElicitationServerAccepted: elicitServerAccepted,
      turn1ElicitationTokenSeen: t1ElicitationTokenSeen,
      turn1Effort: t1FirstReq.effort,
      turn2Effort: t2Req.effort,
      turn2HistoryPresent: JSON.stringify(t2Req.messages).includes(TURN1_FINAL_LINE),
      turn2SameProcesses: id2.host.pid === id1.host.pid && id2.claude.pid === id1.claude.pid,
      turn3Interrupted: turn3Status === "interrupted",
      turn4ResumeFlag: id4.claude.hasResumeFlag,
      turn4FreshProcesses: id4.host.pid !== id1.host.pid && id4.claude.pid !== id1.claude.pid,
      turn4HistoryPresent: JSON.stringify(t4Req.messages).includes(TURN1_FINAL_LINE) &&
        JSON.stringify(t4Req.messages).includes(TURN2_ANSWER),
      unexpectedHttpCount: httpRequests.filter((r) => r.unexpectedPath).length,
    };
    checkIntegrationEvidence(evidence);

    if (serverFailure) throw serverFailure;
    console.log(
      `PASS pair cli=${cliPkg.version} sdk=${sdkPkg.version}`,
      `sdk_loaded=${id1.traceRec.packageVersion}:${id1.traceRec.loadedSha256}`,
      `cli_exe_sha256=${id1.claude.exeSha256}`,
      `wrong_identity=rejected stream=ok deny_allow=ok elicit_consent=ok`,
      `effort=high->low interrupt=ok cold_resume=ok required_field_form=unclaimed`,
    );
    return {
      ok: true,
      cli: cliPkg.version,
      sdk: sdkPkg.version,
      sdkTraceSession1: id1.traceRec,
      sdkTraceSession2: id4.traceRec,
      cliExeSha256: id1.claude.exeSha256,
      requiredFieldFormSupport: "unclaimed",
      evidence,
    };
  } finally {
    if (station) await station.stop().catch(() => {});
    apiServer.close();
    fs.rmSync(pairDir, { recursive: true, force: true });
  }
}

// ---- Realistic negative controls (--self-test) ----

async function runSelfTest() {
  const env = sealedRunEnv(root, { PATH: "/bin", TMPDIR: root });

  // 1. Observation parsing negative controls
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

  // 2. Archive and package negative controls
  const fx = join(root, "fixture");
  const pkgDir = join(fx, "package");
  fs.mkdirSync(pkgDir, { recursive: true });
  const archive = join(root, "fixture.tgz");
  const cliManifest = { name: "@anthropic-ai/claude-code-linux-x64", version: "2.1.346", os: ["linux"], cpu: ["x64"], libc: ["glibc"] };
  fs.writeFileSync(join(pkgDir, "package.json"), JSON.stringify(cliManifest));
  fs.writeFileSync(join(pkgDir, "claude"), "not-exec", { mode: 0o600 });
  runCmd("/bin/tar", ["-czf", archive, "package"], { cwd: fx, env });
  const goodSha256 = await digestFile(archive, "sha256", "hex");
  const goodSri = `sha512-${await digestFile(archive, "sha512", "base64")}`;
  await verifyArchiveIntegrity(archive, `sha256:${goodSha256}`, "fixture");
  await verifyArchiveIntegrity(archive, goodSri, "fixture");
  await assert.rejects(() => verifyArchiveIntegrity(archive, `sha256:${"0".repeat(64)}`, "fixture"), /integrity mismatch/);
  await assert.rejects(() => verifyArchiveIntegrity(archive, `sha512-${Buffer.alloc(64, 9).toString("base64")}`, "fixture"), /integrity mismatch/);
  await assert.rejects(() => unpackCli("bad-mode", "2.1.346", goodSri, archive, env), /not executable/);

  // Directory instead of executable binary
  fs.unlinkSync(join(pkgDir, "claude"));
  fs.mkdirSync(join(pkgDir, "claude"));
  runCmd("/bin/tar", ["-czf", archive, "package"], { cwd: fx, env });
  const dirArchiveSha = await digestFile(archive, "sha256", "hex");
  await assert.rejects(() => unpackCli("dir-bin", "2.1.346", `sha256:${dirArchiveSha}`, archive, env), /missing or unsafe package\/claude/);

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
  console.log("Rejected integrity mismatch, non-executable/dir binary, archive symlink escape and bundled CLI shadowing");

  // 3. Real first-query ESM import trace negative control (loads a decoy sdk.mjs via real registerHooks)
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

  // 4. Process identity, integration evidence and SQLite outcome negative controls
  const goodProc = {
    exe: "/tmp/cli/claude", exeSha256: "b".repeat(64),
    claudeAgentSdkVersion: "0.3.346", claudeCodeEntrypoint: "t3-code",
    uidLine: "60001\t60001\t60001\t60001", capLine: "0000000000000000", noNewPrivs: "1", hasResumeFlag: true,
  };
  verifyClaudeIdentity(goodProc, { cliPath: "/tmp/cli/claude", cliBinSha256: "b".repeat(64), sdkVersion: "0.3.346", expectResume: true });
  assert.throws(() => verifyClaudeIdentity(goodProc, { cliPath: "/tmp/other/claude", cliBinSha256: "b".repeat(64), sdkVersion: "0.3.346" }), /wrong CLI mapped executable/);
  assert.throws(() => verifyClaudeIdentity(goodProc, { cliPath: "/tmp/cli/claude", cliBinSha256: "c".repeat(64), sdkVersion: "0.3.346" }), /wrong CLI mapped executable SHA-256/);
  assert.throws(() => verifyClaudeIdentity(goodProc, { cliPath: "/tmp/cli/claude", cliBinSha256: "b".repeat(64), sdkVersion: "0.3.321" }), /wrong CLAUDE_AGENT_SDK_VERSION/);
  assert.throws(() => verifyClaudeIdentity({ ...goodProc, hasResumeFlag: false }, { cliPath: "/tmp/cli/claude", cliBinSha256: "b".repeat(64), sdkVersion: "0.3.346", expectResume: true }), /hasResumeFlag=true/);

  const goodEvidence = {
    turn1DeniedBlockedFileAbsent: true, turn1DeniedTokenAbsent: true,
    turn1AllowedFilePresent: true, turn1AllowedTokenSeen: true,
    turn1ElicitationPromptSeen: true, turn1ElicitationServerAccepted: true, turn1ElicitationTokenSeen: true,
    turn1Effort: "high", turn2Effort: "low", turn2HistoryPresent: true, turn2SameProcesses: true,
    turn3Interrupted: true, turn4ResumeFlag: true, turn4FreshProcesses: true, turn4HistoryPresent: true,
    unexpectedHttpCount: 0,
  };
  checkIntegrationEvidence(goodEvidence);
  assert.throws(() => checkIntegrationEvidence({ ...goodEvidence, turn1DeniedBlockedFileAbsent: false }), /denied tool created blocked file/);
  assert.throws(() => checkIntegrationEvidence({ ...goodEvidence, turn1ElicitationServerAccepted: false }), /did not receive elicitation accept/);
  assert.throws(() => checkIntegrationEvidence({ ...goodEvidence, turn2Effort: "high" }), /effort did not transition/);
  assert.throws(() => checkIntegrationEvidence({ ...goodEvidence, turn4ResumeFlag: false }), /missing --resume/);

  const runId = "run-1";
  const goodEvents = [
    { runId, type: "message.updated", streaming: 1, payload: { role: "assistant", text: TURN1_STREAM_PARA, streaming: true } },
    { runId, type: "message.updated", streaming: 0, payload: { role: "assistant", text: TURN1_ANSWER, streaming: false } },
    { runId, type: "provider-turn.updated", streaming: 0, payload: { id: "turn-1", status: "completed" } },
    { runId, type: "run.updated", streaming: 0, payload: { id: runId, status: "completed" } },
  ];
  checkRunOutcome(goodEvents, runId, "completed", { expectedAnswer: TURN1_ANSWER, requireStreaming: true });
  assert.throws(() => checkRunOutcome(goodEvents.slice(1), runId, "completed", { expectedAnswer: TURN1_ANSWER, requireStreaming: true }), /missing streaming snapshot/);
  assert.throws(() => checkRunOutcome([{ runId, type: "run.updated", streaming: 0, payload: { id: runId, status: "failed" } }, ...goodEvents], runId, "completed"), /single terminal run outcome/);
  assert.throws(() => checkRunOutcome(goodEvents.map((e) => e.type === "run.updated" ? { ...e, runId: "other" } : e), runId, "completed"), /one run entity/);
  checkRunOutcome([
    { runId, type: "run.updated", streaming: 0, payload: { id: runId, status: "interrupted", checkpointId: null } },
    { runId, type: "run.updated", streaming: 0, payload: { id: runId, status: "interrupted", checkpointId: "cp-1" } },
  ], runId, "interrupted");
  assert.throws(() => checkRunOutcome([
    { runId, type: "run.updated", streaming: 0, payload: { id: runId, status: "interrupted", checkpointId: null } },
    { runId, type: "run.updated", streaming: 0, payload: { id: runId, status: "interrupted", checkpointId: null } },
  ], runId, "interrupted"), /single terminal run outcome/);
  assert.throws(() => checkRunOutcome([
    { runId, type: "run.updated", streaming: 0, payload: { id: runId, status: "interrupted", checkpointId: null } },
    { runId, type: "run.updated", streaming: 0, payload: { id: runId, status: "completed", checkpointId: "cp-1" } },
  ], runId, "interrupted"), /interrupted run outcome/);
  console.log("Rejected mismatched CLI identity, missing integration evidence, missing streaming and duplicate run outcomes");
}

// ---- Main entrypoint (runs inside private PID 1 unprivileged chroot) ----

async function main() {
  assert.equal(process.platform, "linux", "linux required");
  assert.equal(process.arch, "x64", "x64 required");
  assert.equal(process.pid, 1, "start in a private PID namespace");
  checkPrivileges("self");
  assert.throws(() => process.setuid(0), { code: "EPERM" });
  assert.match(process.env.PROOF_CANARY ?? "", /^\/tmp\/conn-claude-proof-stage\.\w+\/canary$/, "use claude-proof.sh");
  for (const path of [process.env.PROOF_CANARY, "/etc", "/srv", "/home", "/run", "/usr", "/bin/sudo"]) {
    assert.throws(() => fs.lstatSync(path), { code: "ENOENT" }, `host path visible: ${path}`);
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

  const env = sealedRunEnv(root, { PATH: "/bin", TMPDIR: root });
  const stationBin = fs.realpathSync(resolve(rawArgs[0]));
  const stationHash = await digestFile(stationBin, "sha256", "hex");
  console.log(`Station ${stationBin} sha256=${stationHash}`);

  const cliCtrl = await unpackCli("control", rawArgs[1], rawArgs[2], rawArgs[3], env);
  const cliCand = rawArgs[4] === rawArgs[1] && rawArgs[5] === rawArgs[2]
    ? cliCtrl
    : await unpackCli("candidate", rawArgs[4], rawArgs[5], rawArgs[6], env);
  const sdkCtrl = await unpackSdk("control", rawArgs[7], rawArgs[8], rawArgs[9], env);
  const sdkCand = rawArgs[10] === rawArgs[7] && rawArgs[11] === rawArgs[8]
    ? sdkCtrl
    : await unpackSdk("candidate", rawArgs[10], rawArgs[11], rawArgs[12], env);

  assert.ok(cliCtrl.version !== cliCand.version || sdkCtrl.version !== sdkCand.version, "need at least one distinct CLI or SDK release");
  if (cliCtrl.version !== cliCand.version) assert.notEqual(cliCtrl.binSha256, cliCand.binSha256, "distinct CLI versions must have distinct binaries");
  if (sdkCtrl.version !== sdkCand.version) assert.notEqual(sdkCtrl.entrySha256, sdkCand.entrySha256, "distinct SDK versions must have distinct sdk.mjs");

  // Build ordered unique matrix: control pair -> single-side deltas -> candidate pair.
  const cliList = cliCtrl === cliCand ? [cliCtrl] : [cliCtrl, cliCand];
  const sdkList = sdkCtrl === sdkCand ? [sdkCtrl] : [sdkCtrl, sdkCand];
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

  const results = [];
  for (const { cliPkg, sdkPkg, otherCli, otherSdk } of matrix) {
    const deadline = setTimeout(() => {
      console.error(`Proof incomplete, timeout on cli=${cliPkg.version} sdk=${sdkPkg.version}`);
      process.exit(2);
    }, 120000);
    try {
      results.push(await runPair(stationBin, stationHash, cliPkg, sdkPkg, otherCli, otherSdk));
    } finally {
      clearTimeout(deadline);
    }
  }
  console.log(`ALL ${results.length} PAIR(S) PASSED (required-field MCP elicitation form support remains unclaimed)`);
}

try {
  await main();
} catch (error) {
  const label = error instanceof assert.AssertionError ? error.message.split("\n")[0] : (error?.name ?? "Error");
  const line = error?.stack?.match(/claude-proof\.mjs:(\d+)/)?.[1] ?? "?";
  console.error(`Proof incomplete at line ${line} (${error?.code ?? "error"}) ${label}`);
  process.exit(2);
}
