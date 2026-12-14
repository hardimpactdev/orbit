// Manual Linux proof. The caller supplies two official archives and trusted release digests,
// or replays saved release history through codex-proof.sh --from-state.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { once } from "node:events";
import * as fs from "node:fs";
import { createServer } from "node:http";
import { networkInterfaces } from "node:os";
import { join, resolve } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { McpSession } from "../../crates/conn-mcp/tools/mcp-client.mjs";
import { sealedRunEnv } from "../sealed-env.mjs";

const host = "127.0.0.1";
const explicitModel = "gpt-6-astra";
const explicitEffort = "high";
const candidateModel = "gpt-6.3-astra";
const minCandidateModelVersion = "0.177.3";
const answer = "synthetic proof complete";
const KNOWN_EFFORTS = new Set([
  "disabled", "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra", "persistent",
]);

function usage() {
  console.log(`Run from conn/apps/server on Linux x86_64 with Node 24+, git, tar and a real conn-server.
Supply two different stable codex-package-x86_64-unknown-linux-musl.tar.gz files, or pass
--from-state STATE_JSON to replay saved scanner history without querying moving latest.
Use the core.yaml version and SHA-256 for the control and the official release asset
version and SHA-256 for the candidate. If equal, label the run as a historical pair
and use the previous stable release as control. This script never fetches packages.

Modes:
  (default)          Each release sends gpt-6-astra at high effort using the option array,
                     falls back to medium when omitted, then sends high again.
  --object-options   Each release sends gpt-6-astra at high effort using the MCP object form.
  --catalog          Probes ready catalog, minVersion advice (< 0.177.3), T3-preferred default
                     vs actual implicit MCP turn on synthetic HTTP, capability non-regression,
                     and Persistent at the app-server request boundary + disabled Responses map.
  --release-check    Runs --catalog plus explicit array, omitted/restored and object-options.
  --self-test        Verifies isolation, archive safety, outcome checks, and seeded failure cases.

Exit 0 means success. Exit 1 reports observed proof mismatches after both releases.
Exit 2 means setup or another proof check failed and the comparison is incomplete.

Run on a Linux x86_64 Orbit feature instance with sudo and a Station binary.
tools/upkeep/codex-proof.sh --self-test
tools/upkeep/codex-proof.sh [--object-options|--catalog|--release-check] SERVER \\
  CONTROL_VERSION SHA256 ARCHIVE CANDIDATE_VERSION SHA256 ARCHIVE
tools/upkeep/codex-proof.sh [--object-options|--catalog|--release-check] \\
  --from-state STATE_JSON [--cache-dir DIR] SERVER`);
}

function compareSemver(a, b) {
  const pa = a.split(".").map(Number);
  const pb = b.split(".").map(Number);
  assert.ok(pa.length === 3 && pb.length === 3 && [...pa, ...pb].every(Number.isInteger), "semver");
  for (let i = 0; i < 3; i++) {
    if (pa[i] !== pb[i]) return pa[i] < pb[i] ? -1 : 1;
  }
  return 0;
}

function safeToken(value) {
  if (value === undefined || value === null) return "missing";
  return typeof value === "string" && /^[A-Za-z0-9._:/+-]{1,80}$/.test(value) ? value : "unknown";
}

function formatEffort(effort) {
  return KNOWN_EFFORTS.has(effort) ? effort : "missing or unknown";
}

function expectedCodexUrl(version) {
  return `https://github.com/openai/codex/releases/download/rust-v${version}/codex-package-x86_64-unknown-linux-musl.tar.gz`;
}

function parseScannerState(filePath) {
  const stat = fs.lstatSync(filePath);
  assert.ok(stat.isFile() && stat.size > 0 && stat.size <= 65536, "small regular state file");
  const parsed = JSON.parse(fs.readFileSync(filePath, "utf8"));
  assert.ok(parsed && typeof parsed === "object" && !Array.isArray(parsed), "state object");
  assert.ok(parsed.linux_x86_64 && typeof parsed.linux_x86_64 === "object", "linux_x86_64 state");
  assert.match(parsed.checksum ?? "", /^[a-f0-9]{64}$/, "state checksum format");
  const digest = createHash("sha256").update(JSON.stringify(parsed.linux_x86_64)).digest("hex");
  assert.equal(parsed.checksum, digest, "state checksum mismatch");
  const codex = parsed.linux_x86_64.codex;
  assert.ok(codex && typeof codex === "object", "missing codex state");
  const parseEntry = (label, entry) => {
    assert.ok(entry && typeof entry === "object", `missing codex ${label}`);
    assert.match(entry.version ?? "", /^\d+\.\d+\.\d+$/, `invalid codex ${label} version`);
    assert.equal(entry.url, expectedCodexUrl(entry.version), `non-official or moving codex ${label} URL`);
    const match = /^sha256:([a-f0-9]{64})$/.exec(entry.integrity ?? "");
    assert.ok(match, `invalid codex ${label} sha256 integrity`);
    return { version: entry.version, sha256: match[1], url: entry.url };
  };
  const control = parseEntry("last_good", codex.last_good);
  const candidate = parseEntry("seen", codex.seen);
  assert.ok(compareSemver(candidate.version, control.version) > 0, "candidate must be newer than control");
  return { control, candidate };
}

const args = process.argv.slice(2);
if (args.length === 1 && args[0] === "--help") {
  usage();
  process.exit(0);
}
if (args.length === 2 && args[0] === "--read-state") {
  try {
    const { control, candidate } = parseScannerState(resolve(args[1]));
    process.stdout.write(
      `${control.version}\t${control.sha256}\t${control.url}\t${candidate.version}\t${candidate.sha256}\t${candidate.url}\n`,
    );
    process.exit(0);
  } catch (error) {
    const label = error instanceof assert.AssertionError ? error.message.split("\n")[0] : error.name;
    console.error(`Invalid scanner state: ${label}`);
    process.exit(2);
  }
}

let mode = "array";
if (["--self-test", "--object-options", "--catalog", "--release-check"].includes(args[0])) {
  mode = args.shift().slice(2);
}
const selfTest = mode === "self-test";
if ((!selfTest && args.length !== 7) || (selfTest && args.length !== 0)) {
  usage();
  process.exit(2);
}

const station = selfTest ? "" : resolve(args[0]);
const root = fs.mkdtempSync("/tmp/conn-codex-proof-");
process.on("exit", () => fs.rmSync(root, { recursive: true, force: true }));
for (const signal of ["SIGINT", "SIGTERM"]) process.on(signal, () => process.exit(2));

function profile(dir, extraEnv = {}) {
  const temp = join(dir, "tmp");
  fs.mkdirSync(temp, { recursive: true });
  return {
    ...sealedRunEnv(dir, { PATH: "/usr/bin:/bin", TMPDIR: temp }),
    T3CODE_HOME: join(dir, "t3"),
    CODEX_HOME: join(dir, "codex-home"),
    ...extraEnv,
  };
}

function run(binary, argv, options) {
  return execFileSync(binary, argv, {
    ...options, encoding: "utf8", stdio: ["ignore", "pipe", "ignore"], timeout: 30000,
  }).trim();
}

async function sha256(file) {
  const hash = createHash("sha256");
  for await (const chunk of fs.createReadStream(file)) hash.update(chunk);
  return hash.digest("hex");
}

function extract(archive, dir, options) {
  // GNU tar normally strips a leading slash. Preserve it for listing only.
  // These releases need no links. Reject them before extracting any entries.
  const list = run("/bin/tar", ["-tzvPf", archive, "--numeric-owner", "--quoting-style=escape"], options);
  for (const line of list.split("\n")) {
    const name = line.split(/\s+/).slice(5).join(" ");
    assert.ok(/^[-d]/.test(line) && name && !name.startsWith("/") && !name.split("/").includes(".."),
      "unsafe archive entry");
  }
  fs.mkdirSync(dir);
  run("/bin/tar", ["-xzf", archive, "-C", dir, "--no-same-owner"], options);
  for (const part of ["codex-package.json", "bin/codex", "bin/codex-code-mode-host"]) {
    const path = join(dir, part);
    const stat = fs.lstatSync(path, { throwIfNoEntry: false });
    assert.ok(stat?.isFile() && fs.realpathSync(path) === path, `missing or unsafe ${part}`);
    if (part.startsWith("bin/")) assert.ok(stat.mode & 0o111, `not executable ${part}`);
  }
}

async function unpack(label, [version, digest, archive]) {
  assert.match(version, /^\d+\.\d+\.\d+$/);
  assert.match(digest, /^[a-f0-9]{64}$/);
  const dir = join(root, version);
  const options = { cwd: root, env: profile(join(root, label)) };
  assert.equal(await sha256(archive), digest, "archive SHA-256");
  extract(resolve(archive), dir, options);
  const manifest = JSON.parse(fs.readFileSync(join(dir, "codex-package.json")));
  assert.equal(manifest.target, "x86_64-unknown-linux-musl");
  assert.equal(manifest.version, version);
  assert.equal(manifest.entrypoint, "bin/codex");
  const path = join(dir, manifest.entrypoint);
  console.log(`${label} codex ${version} archive=${digest}`);
  return { version, path, digest: await sha256(path) };
}

function childProcesses(pid) {
  const task = `/proc/${pid}/task`;
  return fs.readdirSync(task).flatMap((tid) => {
    try {
      return fs.readFileSync(join(task, tid, "children"), "utf8").split(" ").filter(Boolean);
    } catch (error) {
      if (error.code !== "ENOENT") throw error;
      return [];
    }
  });
}

function readCmdline(pid) {
  return fs.readFileSync(`/proc/${pid}/cmdline`, "utf8").split("\0");
}

// While the HTTP request is pending, inspect Station's own child, including the
// executable mapped by the kernel. A configured path or a PATH probe alone can lie.
async function childIdentity(pid) {
  const servers = childProcesses(pid).filter((child) => readCmdline(child)[1] === "app-server");
  assert.equal(servers.length, 1, "one Station app-server child");
  checkPrivileges(servers[0]);
  const exe = `/proc/${servers[0]}/exe`;
  return { exe, path: fs.readlinkSync(exe), digest: await sha256(exe) };
}

async function tapChildIdentity(pid, tapPath) {
  const taps = childProcesses(pid).filter((child) => {
    const argv = readCmdline(child);
    return argv[1] === tapPath && argv[2] === "app-server";
  });
  assert.equal(taps.length, 1, "one Station tap child");
  checkPrivileges(taps[0]);
  return childIdentity(taps[0]);
}

function checkChild(actual, expected) {
  assert.equal(actual.path, expected.path, "wrong executable");
  assert.equal(actual.digest, expected.digest, "wrong child SHA-256");
}

function checkExplicitEffort(actual, expected) {
  const observed = formatEffort(actual);
  assert.equal(actual, expected, `reasoning effort expected ${expected}, observed ${observed}`);
}

function respond(res) {
  const item = { type: "message", id: "msg_1", role: "assistant", status: "completed",
    content: [{ type: "output_text", text: answer, annotations: [] }] };
  const events = [
    { type: "response.created", response: { id: "resp_1" } },
    { type: "response.output_item.done", output_index: 0, item },
    { type: "response.completed", response: { id: "resp_1", status: "completed", output: [item] } },
  ];
  res.writeHead(200, { "content-type": "text/event-stream" });
  res.end(events.map((e) => `event: ${e.type}\ndata: ${JSON.stringify(e)}\n\n`).join(""));
}

async function listen(server) {
  server.listen(0, host);
  await once(server, "listening");
  return server.address().port;
}

async function waitForStation(origin) {
  for (let i = 0; i < 100; i++) {
    if (await fetch(`${origin}/.well-known/t3/environment`).then((r) => r.ok, () => false)) return;
    await sleep(100);
  }
  assert.fail("Station startup");
}

async function fetchEffectiveCatalog(origin, port, token) {
  const ticketResp = await fetch(`${origin}/api/auth/websocket-ticket`, {
    method: "POST",
    headers: { authorization: `Bearer ${token}` },
  });
  assert.ok(ticketResp.ok, "websocket ticket");
  const { ticket } = await ticketResp.json();
  assert.ok(typeof ticket === "string" && ticket, "websocket ticket token");
  const ws = new WebSocket(`ws://${host}:${port}/ws?orchestrationProtocol=2&wsTicket=${ticket}`);
  await new Promise((resolveOpen, rejectOpen) => {
    const timer = setTimeout(() => rejectOpen(new Error("websocket open timeout")), 10000);
    ws.onopen = () => { clearTimeout(timer); resolveOpen(); };
    ws.onerror = () => { clearTimeout(timer); rejectOpen(new Error("websocket open failed")); };
  });
  const pending = new Map();
  ws.onmessage = (event) => {
    for (const line of String(event.data).split("\n").filter(Boolean)) {
      const parsed = JSON.parse(line);
      for (const message of Array.isArray(parsed) ? parsed : [parsed]) {
        if (message._tag === "Exit") {
          const waiter = pending.get(String(message.requestId));
          if (waiter) {
            pending.delete(String(message.requestId));
            waiter(message.exit);
          }
        } else if (message._tag === "Ping") {
          ws.send(JSON.stringify({ _tag: "Pong" }));
        }
      }
    }
  };
  let nextId = 1;
  const rpc = (tag, payload) => new Promise((resolveRpc, rejectRpc) => {
    const id = String(nextId++);
    const timer = setTimeout(() => {
      pending.delete(id);
      rejectRpc(new Error(`ws rpc timeout ${tag}`));
    }, 15000);
    pending.set(id, (exit) => {
      clearTimeout(timer);
      assert.equal(exit?._tag, "Success", `ws rpc ${tag}`);
      resolveRpc(exit.value);
    });
    ws.send(JSON.stringify({ _tag: "Request", id, tag, payload, headers: [] }));
  });
  try {
    await rpc("server.refreshProviders", {});
    const config = await rpc("server.getConfig", {});
    const entry = (config?.providers ?? []).find((p) => p.instanceId === "proof");
    assert.ok(entry, "proof provider in server.getConfig");
    return entry;
  } finally {
    ws.close();
  }
}

function summarizeCatalog(configEntry, capabilitiesProvider) {
  const models = (configEntry?.models ?? []).map((m) => {
    const descriptors = m?.capabilities?.optionDescriptors ?? [];
    const reasoning = descriptors.find((d) => d.id === "reasoningEffort");
    const tier = descriptors.find((d) => d.id === "serviceTier");
    return {
      slug: m.slug,
      isDefault: m.isDefault === true,
      isLegacy: m.isLegacy === true,
      defaultEffort: reasoning?.currentValue ?? null,
      efforts: (reasoning?.options ?? []).map((o) => ({
        id: o.id, label: o.label, isDefault: o.isDefault === true,
      })),
      serviceTiers: (tier?.options ?? []).map((o) => o.id),
    };
  });
  const preferredDefaults = models.filter((m) => m.isDefault);
  const capModels = (capabilitiesProvider?.models ?? []).map((m) => {
    const reasoning = (m.options ?? []).find((o) => o.id === "reasoningEffort");
    const tier = (m.options ?? []).find((o) => o.id === "serviceTier");
    return {
      id: m.id,
      defaultEffort: reasoning?.default ?? null,
      efforts: reasoning?.values ?? [],
      serviceTiers: tier?.values ?? [],
    };
  });
  return {
    status: configEntry?.status ?? null,
    installed: configEntry?.installed === true,
    version: configEntry?.version ?? null,
    models,
    firstModel: models[0] ?? null,
    preferredDefaults,
    preferredDefault: preferredDefaults[0] ?? null,
    updateRequiredModels: (configEntry?.updateRequiredModels ?? []).map((m) => ({
      slug: m.slug, name: m.name, minVersion: m.minVersion,
    })),
    capabilities: capabilitiesProvider ? {
      canRunChildTask: capabilitiesProvider.canRunChildTask === true,
      canRunCrossProviderChildTask: capabilitiesProvider.canRunCrossProviderChildTask === true,
      constraints: capabilitiesProvider.constraints ?? [],
      models: capModels,
    } : null,
  };
}

function validateCatalogAndImplicit({ version, summary, implicitSelection, implicitHttp }) {
  const failures = [];
  const check = (cond, reason) => { if (!cond) failures.push(reason); };

  check(summary.status === "ready", `status=${safeToken(summary.status)}`);
  check(summary.installed === true, "not-installed");
  check(summary.version === version, `catalog-version=${safeToken(summary.version)}`);
  check(summary.models.length > 0, "empty-catalog");
  check(summary.capabilities?.canRunChildTask === true, "cannot-run-child-task");
  check(summary.capabilities?.canRunCrossProviderChildTask === true, "cannot-run-cross-provider-child");
  check((summary.capabilities?.constraints?.length ?? 1) === 0, "non-empty-constraints");
  check(summary.preferredDefaults.length === 1, `preferred-default-count=${summary.preferredDefaults.length}`);

  const astra = summary.models.find((m) => m.slug === explicitModel);
  check(Boolean(astra), `missing-model:${explicitModel}`);
  if (astra) {
    check(astra.defaultEffort === "medium", `${explicitModel}-default-effort=${safeToken(astra.defaultEffort)}`);
    for (const level of ["low", "medium", "high"]) {
      check(astra.efforts.some((e) => e.id === level), `${explicitModel}-missing-effort:${level}`);
    }
  }
  const capAstra = summary.capabilities?.models?.find((m) => m.id === explicitModel);
  check(Boolean(capAstra), `capabilities-missing-model:${explicitModel}`);
  if (capAstra) {
    check(capAstra.defaultEffort === "medium", `capabilities-${explicitModel}-default=${safeToken(capAstra.defaultEffort)}`);
  }

  check(implicitSelection?.instanceId === "proof", "implicit-wrong-instance");
  check(implicitHttp?.model === implicitSelection?.model,
    `implicit-http-model=${safeToken(implicitHttp?.model)}!=selection=${safeToken(implicitSelection?.model)}`);

  let agreement = "mismatch";
  const hasCandidateModel = compareSemver(version, minCandidateModelVersion) >= 0;
  if (!hasCandidateModel) {
    check(!summary.models.some((m) => m.slug === candidateModel), `unexpected-model-before-${minCandidateModelVersion}:${candidateModel}`);
    const hint = summary.updateRequiredModels.find((m) => m.slug === candidateModel);
    check(hint?.minVersion === minCandidateModelVersion,
      `missing-minVersion-advice:${candidateModel}>=${minCandidateModelVersion}`);
    check(summary.preferredDefault?.slug === explicitModel,
      `preferred-default-model=${safeToken(summary.preferredDefault?.slug)}!=expected:${explicitModel}`);
    check(summary.preferredDefault?.defaultEffort === "medium",
      `preferred-default-effort=${safeToken(summary.preferredDefault?.defaultEffort)}!=expected:medium`);
    check(implicitSelection?.model === summary.firstModel?.slug,
      `implicit-selection=${safeToken(implicitSelection?.model)}!=first-model=${safeToken(summary.firstModel?.slug)}`);
    check(implicitHttp?.effort === summary.firstModel?.defaultEffort,
      `implicit-http-effort=${formatEffort(implicitHttp?.effort)}!=first-effort=${safeToken(summary.firstModel?.defaultEffort)}`);
    if (version === "0.177.1") {
      check(implicitHttp?.model === "gpt-6.2-sol", `0.177.1-implicit-model=${safeToken(implicitHttp?.model)}!=gpt-6.2-sol`);
      check(implicitHttp?.effort === "low", `0.177.1-implicit-effort=${formatEffort(implicitHttp?.effort)}!=low`);
    }
    const agreed = implicitHttp?.model === summary.preferredDefault?.slug
      && implicitHttp?.effort === summary.preferredDefault?.defaultEffort;
    agreement = agreed ? "agreed" : "preexisting-discrepancy";
  } else {
    const newAstra = summary.models.find((m) => m.slug === candidateModel);
    check(Boolean(newAstra), `missing-model:${candidateModel}`);
    check(newAstra?.isLegacy !== true, `${candidateModel}-marked-legacy`);
    check(summary.updateRequiredModels.length === 0,
      `unexpected-upgrade-hint:${summary.updateRequiredModels.map((m) => safeToken(m.slug)).join(",")}`);
    check(summary.preferredDefault?.slug === candidateModel,
      `preferred-default-model=${safeToken(summary.preferredDefault?.slug)}!=expected:${candidateModel}`);
    check(summary.preferredDefault?.defaultEffort === "low",
      `preferred-default-effort=${safeToken(summary.preferredDefault?.defaultEffort)}!=expected:low`);
    const persistentOpt = newAstra?.efforts?.find((e) => e.id === "persistent");
    check(Boolean(persistentOpt), `${candidateModel}-missing-effort:persistent`);
    check(persistentOpt?.label === "Persistent", `persistent-label=${safeToken(persistentOpt?.label)}!=Persistent`);
    const capNewAstra = summary.capabilities?.models?.find((m) => m.id === candidateModel);
    check(Boolean(capNewAstra), `capabilities-missing-model:${candidateModel}`);
    check(capNewAstra?.defaultEffort === "low", `capabilities-${candidateModel}-default=${safeToken(capNewAstra?.defaultEffort)}`);
    check(capNewAstra?.efforts?.includes("persistent") === true, `capabilities-${candidateModel}-missing:persistent`);
    check(summary.firstModel?.slug === candidateModel,
      `first-model=${safeToken(summary.firstModel?.slug)}!=expected:${candidateModel}`);
    check(implicitSelection?.model === candidateModel,
      `implicit-selection=${safeToken(implicitSelection?.model)}!=expected:${candidateModel}`);
    check(implicitHttp?.model === candidateModel,
      `implicit-http-model=${safeToken(implicitHttp?.model)}!=expected:${candidateModel}`);
    check(implicitHttp?.effort === "low",
      `implicit-http-effort=${formatEffort(implicitHttp?.effort)}!=expected:low`);
    const agreed = implicitHttp?.model === summary.preferredDefault?.slug
      && implicitHttp?.effort === summary.preferredDefault?.defaultEffort;
    check(agreed, "catalog-and-implicit-disagree");
    agreement = agreed ? "agreed" : "mismatch";
  }

  return { failures, agreement };
}

function checkCapabilityParity(controlSummary, candidateSummary) {
  const failures = [];
  if (!candidateSummary.capabilities?.canRunChildTask || !candidateSummary.capabilities?.canRunCrossProviderChildTask
      || (candidateSummary.capabilities?.constraints?.length ?? 1) !== 0) {
    failures.push("candidate-lost-readiness");
  }
  const candBySlug = new Map(candidateSummary.models.map((m) => [m.slug, m]));
  const ctrlSlugs = new Set(controlSummary.models.map((m) => m.slug));
  for (const ctrlModel of controlSummary.models) {
    const candModel = candBySlug.get(ctrlModel.slug);
    if (!candModel) {
      failures.push(`dropped-model:${safeToken(ctrlModel.slug)}`);
      continue;
    }
    for (const effort of ctrlModel.efforts) {
      const match = candModel.efforts.find((e) => e.id === effort.id);
      if (!match) {
        failures.push(`dropped-effort:${safeToken(ctrlModel.slug)}:${safeToken(effort.id)}`);
      } else if (effort.id === "persistent" && match.label !== "Persistent") {
        failures.push(`regressed-persistent-label:${safeToken(ctrlModel.slug)}`);
      }
    }
    for (const tier of ctrlModel.serviceTiers) {
      if (!candModel.serviceTiers.includes(tier)) {
        failures.push(`dropped-serviceTier:${safeToken(ctrlModel.slug)}:${safeToken(tier)}`);
      }
    }
  }
  const addedModels = candidateSummary.models.map((m) => m.slug).filter((slug) => !ctrlSlugs.has(slug));
  return { failures, addedModels };
}

function validatePersistent(boundaryFrames, httpRequest, expectedModel) {
  const failures = [];
  const check = (cond, reason) => { if (!cond) failures.push(reason); };
  const threadStarts = boundaryFrames.filter((f) => f.method === "thread/start");
  const turnStarts = boundaryFrames.filter((f) => f.method === "turn/start");
  check(threadStarts.length === 1, `thread-start-count=${threadStarts.length}`);
  check(turnStarts.length === 1, `turn-start-count=${turnStarts.length}`);
  const ts = threadStarts[0];
  const turn = turnStarts[0];
  check(ts?.model === expectedModel, `thread-start-model=${safeToken(ts?.model)}`);
  check(ts?.modelReasoningEffort === "persistent",
    `thread-start-effort=${formatEffort(ts?.modelReasoningEffort)}`);
  check(turn?.model === expectedModel, `turn-start-model=${safeToken(turn?.model)}`);
  check(turn?.effort === "persistent", `turn-start-effort=${formatEffort(turn?.effort)}`);
  check(turn?.collaborationEffort === "persistent",
    `turn-start-collab-effort=${formatEffort(turn?.collaborationEffort)}`);
  check(httpRequest?.model === expectedModel, `responses-model=${safeToken(httpRequest?.model)}`);
  check(httpRequest?.effort === "disabled", `responses-effort=${formatEffort(httpRequest?.effort)}`);
  return failures;
}

function writeTapWrapper(dir, realCodexPath, logPath) {
  const tapPath = join(dir, "tap-codex");
  const script = `#!/bin/node
import { spawn } from "node:child_process";
import * as fs from "node:fs";
const child = spawn(${JSON.stringify(realCodexPath)}, process.argv.slice(2), {
  stdio: ["pipe", "inherit", "inherit"],
});
let buffer = "";
process.stdin.on("data", (chunk) => {
  buffer += chunk.toString("utf8");
  const lines = buffer.split("\\n");
  buffer = lines.pop() ?? "";
  for (const line of lines) {
    if (!line.trim()) continue;
    try {
      const msg = JSON.parse(line);
      if (msg.method === "thread/start" || msg.method === "turn/start") {
        const p = msg.params ?? {};
        fs.appendFileSync(${JSON.stringify(logPath)}, JSON.stringify({
          method: msg.method,
          model: p.model ?? null,
          modelReasoningEffort: p.config?.model_reasoning_effort ?? null,
          effort: p.effort ?? null,
          collaborationEffort: p.collaborationMode?.settings?.reasoning_effort ?? null,
        }) + "\\n");
      }
    } catch {}
  }
  child.stdin.write(chunk);
});
process.stdin.on("end", () => child.stdin.end());
child.on("exit", (code, signal) => {
  if (signal) process.kill(process.pid, signal);
  process.exit(code ?? 1);
});
`;
  fs.writeFileSync(tapPath, script, { mode: 0o700 });
  return tapPath;
}

async function launch(origin, options, state, selection, { fetchCapabilities = false } = {}) {
  await waitForStation(origin);
  const token = run(station, ["auth", "session", "issue", "--token-only", "--label", "proof", "--state-dir", state], options);
  const mcp = new McpSession(origin, `Bearer ${token}`);
  await mcp.initialize();
  const tool = async (name, toolArgs) => {
    const { result } = await mcp.callTool(name, toolArgs);
    assert.equal(result?.isError, false, name);
    return result.structuredContent;
  };
  let capabilities = null;
  if (fetchCapabilities) {
    const caps = await tool("orchestrator_capabilities", {});
    capabilities = (caps?.providers ?? []).find((p) => p.providerInstanceId === "proof") ?? null;
  }
  const project = await tool("conn_project_create", { title: "Proof", workspaceRoot: options.cwd });
  const launchArgs = {
    projectId: project.id, title: "Proof", message: "Return the synthetic result.",
    runtimeMode: "approval-required", interactionMode: "default",
    workspaceStrategy: { type: "root" },
  };
  if (selection !== undefined) launchArgs.modelSelection = selection;
  const launched = await tool("conn_thread_launch", launchArgs);
  const { threadId, runId } = launched;
  assert.ok(typeof runId === "string" && runId, "launched run ID");
  const result = await tool("conn_thread_wait", { threadId, runId, timeoutMs: 20000 });
  await mcp.close();
  assert.equal(result.status, "completed", "Station run");
  return { threadId, runId, modelSelection: launched.modelSelection, capabilities, token };
}

function checkOutcomes(events, runId) {
  const runEvents = events.filter((event) => event.runId === runId);
  const replies = runEvents.filter((e) => e.type === "message.updated" && e.payload.role === "assistant" && !e.streaming);
  assert.deepEqual(replies.map((e) => e.payload.text), [answer], "one synthetic assistant answer");
  for (const [kind, active] of [
    ["provider-turn", ["pending", "running"]],
    ["run", ["preparing", "queued", "starting", "running", "waiting"]],
  ]) {
    const updates = runEvents.filter((e) => e.type === `${kind}.updated` || e.type === `${kind}.created`);
    const ids = new Set(updates.map((e) => e.payload.id));
    assert.ok(ids.size === 1 && (kind === "run" ? ids.has(runId) : Boolean(updates[0].payload.id)), `one ${kind}`);
    const terminal = updates.map((e) => e.payload.status).filter((status) => !active.includes(status));
    assert.deepEqual(terminal, ["completed"], `one completed ${kind} outcome`);
  }
}

async function checkCompletion(state, { threadId, runId }) {
  const { DatabaseSync } = await import("node:sqlite");
  const db = new DatabaseSync(join(state, "engine.sqlite"), { readOnly: true });
  try {
    const rows = db.prepare("SELECT event, streaming FROM events WHERE thread_id = ? ORDER BY seq").all(threadId);
    checkOutcomes(rows.map(({ event, streaming }) => ({ ...JSON.parse(event), streaming })), runId);
  } finally {
    db.close();
  }
}

async function runIsolatedStation({ pkg, other, stationHash, probeOn = false, useTap = false, runTurn }) {
  const dir = fs.mkdtempSync(join(root, "scenario-"));
  const env = profile(dir, probeOn ? { CONN_CODEX_STATUS_PROBE: "on" } : {});
  const state = join(dir, "state");
  const options = { env, cwd: join(dir, "project") };
  for (const path of [env.CODEX_HOME, state, options.cwd]) fs.mkdirSync(path);
  run("/bin/git", ["init", "-q", "-b", "main"], options);
  const logPath = join(dir, "app-server-requests.jsonl");
  const binaryPath = useTap ? writeTapWrapper(dir, pkg.path, logPath) : pkg.path;

  let request;
  let received = false;
  let server;
  let failure;
  const endpoint = createServer(async (req, res) => {
    try {
      assert.ok(!received, "duplicate HTTP request");
      received = true;
      assert.equal(req.method, "POST", "HTTP method");
      assert.equal(req.url, "/v1/responses", "Responses endpoint");
      assert.ok(req.headers.authorization === "Bearer dummy", "dummy credential");
      req.setEncoding("utf8");
      let body = "";
      for await (const chunk of req) {
        body += chunk;
        assert.ok(body.length < 2 ** 20, "unexpected request size");
      }
      const data = JSON.parse(body);
      request = { model: data.model, effort: data.reasoning?.effort };
      const child = useTap ? await tapChildIdentity(server.pid, binaryPath) : await childIdentity(server.pid);
      checkChild(child, pkg);
      assert.equal(run(child.exe, ["--version"], options), `codex-cli ${pkg.version}`, "wrong child version");
      assert.throws(() => checkChild(child, other), /wrong executable/);
      assert.throws(() => checkChild(child, { ...pkg, digest: other.digest }), /wrong child SHA-256/);
      respond(res);
    } catch (error) {
      failure = error;
      res.writeHead(400).end();
    }
  });
  const api = await listen(endpoint);
  const probe = createServer();
  const port = await listen(probe);
  probe.close();
  fs.writeFileSync(join(env.CODEX_HOME, "config.toml"), `model_provider = "proof"
model = "gpt-5.5"
check_for_update_on_startup = false
[model_providers.proof]
name = "Proof"
base_url = "http://127.0.0.1:${api}/v1"
wire_api = "responses"
env_key = "PROOF_KEY"
`);
  fs.writeFileSync(join(state, "settings.json"), JSON.stringify({
    providerInstances: {
      claudeAgent: { driver: "claudeAgent", enabled: false },
      codex: { driver: "codex", enabled: false },
      proof: { driver: "codex", config: { binaryPath, homePath: env.CODEX_HOME },
        environment: [{ name: "PROOF_KEY", value: "dummy" }] },
    },
  }));
  server = spawn(station, ["serve", "--state-dir", state, "--host", host, "--port", String(port), "--no-browser"],
    { ...options, stdio: "ignore" });
  const exited = once(server, "exit");
  let turnResult;
  try {
    assert.equal(await sha256(`/proc/${server.pid}/exe`), stationHash, "Station binary changed");
    turnResult = await runTurn({ origin: `http://${host}:${port}`, port, options, state });
  } finally {
    server.kill("SIGTERM");
    const force = setTimeout(() => server.kill("SIGKILL"), 5000);
    const [code] = await exited;
    clearTimeout(force);
    endpoint.close();
    if (failure) throw failure;
    assert.equal(code, 0, "graceful Station shutdown");
  }
  assert.ok(request, "missing HTTP request");
  await checkCompletion(state, turnResult.launched);
  const boundaryFrames = useTap && fs.existsSync(logPath)
    ? fs.readFileSync(logPath, "utf8").split("\n").filter(Boolean).map((line) => JSON.parse(line))
    : [];
  return { request, boundaryFrames, ...turnResult };
}

async function explicitScenario(pkg, other, phase, stationHash) {
  const selection = { instanceId: "proof", model: explicitModel };
  if (phase === "object-options") {
    selection.options = { reasoningEffort: explicitEffort };
  } else if (phase !== "omitted") {
    selection.options = [{ id: "reasoningEffort", value: explicitEffort }];
  }
  const { request } = await runIsolatedStation({
    pkg, other, stationHash,
    runTurn: async ({ origin, options, state }) => ({
      launched: await launch(origin, options, state, selection),
    }),
  });
  assert.equal(request.model, explicitModel, "model");
  const observed = formatEffort(request.effort);
  const checkEffort = () => checkExplicitEffort(request.effort, explicitEffort);
  let assertion = "passed";
  if (phase === "omitted") {
    assert.equal(request.effort, "medium", "known Astra default");
    assert.throws(checkEffort, /reasoning effort/);
    assertion = "failed-as-expected";
  } else {
    try {
      checkEffort();
    } catch (error) {
      if (!(error instanceof assert.AssertionError)) throw error;
      assertion = "mismatch";
    }
  }
  console.log(`${pkg.version} ${phase} child=${pkg.path} sha256=${pkg.digest} wrong-child=rejected`,
    `request=1 model=${safeToken(request.model)} expected=${explicitEffort} observed=${observed}`,
    `assertion=${assertion} answer=1 provider-completion=1 run-completion=1`);
  return assertion;
}

async function catalogScenario(pkg, other, stationHash) {
  const { request, launched, configEntry } = await runIsolatedStation({
    pkg, other, stationHash, probeOn: true,
    runTurn: async ({ origin, port, options, state }) => {
      await waitForStation(origin);
      const token = run(station, ["auth", "session", "issue", "--token-only", "--label", "proof", "--state-dir", state], options);
      const configEntry = await fetchEffectiveCatalog(origin, port, token);
      const launched = await launch(origin, options, state, undefined, { fetchCapabilities: true });
      return { configEntry, launched };
    },
  });
  const summary = summarizeCatalog(configEntry, launched.capabilities);
  const { failures, agreement } = validateCatalogAndImplicit({
    version: pkg.version,
    summary,
    implicitSelection: launched.modelSelection,
    implicitHttp: request,
  });
  const hints = summary.updateRequiredModels.length
    ? summary.updateRequiredModels.map((m) => `${safeToken(m.slug)}>=${safeToken(m.minVersion)}`).join(",")
    : "none";
  const pref = summary.preferredDefault
    ? `${safeToken(summary.preferredDefault.slug)}/${safeToken(summary.preferredDefault.defaultEffort)}`
    : "none";
  const first = summary.firstModel
    ? `${safeToken(summary.firstModel.slug)}/${safeToken(summary.firstModel.defaultEffort)}`
    : "none";
  const persistentModels = summary.models
    .filter((m) => m.efforts.some((e) => e.id === "persistent"))
    .map((m) => `${safeToken(m.slug)}:${safeToken(m.efforts.find((e) => e.id === "persistent")?.label)}`);
  const mcpReady = summary.capabilities?.canRunChildTask === true
    && summary.capabilities?.canRunCrossProviderChildTask === true
    && (summary.capabilities?.constraints?.length ?? 1) === 0;
  console.log(
    `${pkg.version} catalog status=${safeToken(summary.status)} mcp-ready=${mcpReady} models=${summary.models.length}`,
    `upgrade-hint=${hints} preferred-default=${pref} first-model=${first}`,
    `persistent=${persistentModels.length ? persistentModels.join(",") : "none"}`,
  );
  console.log(
    `${pkg.version} implicit child=${pkg.path} sha256=${pkg.digest} wrong-child=rejected`,
    `request=1 selection=${safeToken(launched.modelSelection?.model)}`,
    `http-model=${safeToken(request.model)} http-effort=${formatEffort(request.effort)}`,
    `agreement=${agreement} assertion=${failures.length ? "mismatch" : "passed"}`,
    `answer=1 provider-completion=1 run-completion=1`,
  );
  return { summary, failures };
}

async function persistentScenario(pkg, other, modelSlug, stationHash) {
  const selection = {
    instanceId: "proof",
    model: modelSlug,
    options: [{ id: "reasoningEffort", value: "persistent" }],
  };
  const { request, boundaryFrames } = await runIsolatedStation({
    pkg, other, stationHash, probeOn: true, useTap: true,
    runTurn: async ({ origin, port, options, state }) => {
      await waitForStation(origin);
      const token = run(station, ["auth", "session", "issue", "--token-only", "--label", "proof", "--state-dir", state], options);
      await fetchEffectiveCatalog(origin, port, token);
      const launched = await launch(origin, options, state, selection);
      return { launched };
    },
  });
  const failures = validatePersistent(boundaryFrames, request, modelSlug);
  const ts = boundaryFrames.find((f) => f.method === "thread/start");
  const turn = boundaryFrames.find((f) => f.method === "turn/start");
  console.log(
    `${pkg.version} persistent child=${pkg.path} sha256=${pkg.digest} wrong-child=rejected`,
    `model=${safeToken(modelSlug)} app-server-thread=${formatEffort(ts?.modelReasoningEffort)}`,
    `app-server-turn=${formatEffort(turn?.effort)} app-server-collab=${formatEffort(turn?.collaborationEffort)}`,
    `responses-effort=${formatEffort(request.effort)} assertion=${failures.length ? "mismatch" : "passed"}`,
    `answer=1 provider-completion=1 run-completion=1`,
  );
  return failures;
}

function checkPrivileges(pid) {
  const status = fs.readFileSync(`/proc/${pid}/status`, "utf8");
  assert.match(status, /^NoNewPrivs:\s+1$/m, "no-new-privs");
  assert.match(status, /^CapEff:\s+0+$/m, "no effective capabilities");
  assert.match(status, /^CapBnd:\s+0+$/m, "empty capability bounding set");
  assert.match(status, /^Uid:\s+60001\s+60001\s+60001\s+60001$/m, "unprivileged uid");
}

function fixtureCatalog(version, {
  models, updateRequiredModels = [], canRunChildTask = true, constraints = [],
}) {
  const configEntry = {
    instanceId: "proof",
    status: "ready",
    installed: true,
    version,
    models: models.map((m) => ({
      slug: m.slug,
      ...(m.isDefault ? { isDefault: true } : {}),
      ...(m.isLegacy ? { isLegacy: true } : {}),
      capabilities: {
        optionDescriptors: [
          {
            id: "reasoningEffort",
            type: "select",
            currentValue: m.defaultEffort,
            options: m.efforts.map((e) => typeof e === "string"
              ? { id: e, label: e[0].toUpperCase() + e.slice(1), ...(e === m.defaultEffort ? { isDefault: true } : {}) }
              : e),
          },
          {
            id: "serviceTier",
            type: "select",
            currentValue: "default",
            options: (m.serviceTiers ?? ["default", "priority"]).map((id) => ({ id, label: id })),
          },
        ],
      },
    })),
    ...(updateRequiredModels.length ? { updateRequiredModels } : {}),
  };
  const capabilitiesProvider = {
    providerInstanceId: "proof",
    canRunChildTask,
    canRunCrossProviderChildTask: canRunChildTask,
    constraints,
    models: models.map((m) => ({
      id: m.slug,
      options: [
        {
          id: "reasoningEffort",
          values: m.efforts.map((e) => typeof e === "string" ? e : e.id),
          default: m.defaultEffort,
        },
        {
          id: "serviceTier",
          values: m.serviceTiers ?? ["default", "priority"],
          default: "default",
        },
      ],
    })),
  };
  return summarizeCatalog(configEntry, capabilitiesProvider);
}

function negativeFixtures() {
  const cwd = join(root, "fixture");
  const options = { cwd, env: profile(root) };
  const archive = join(root, "fixture.tar.gz");
  const binary = join(cwd, "bin/codex");
  const helper = join(cwd, "bin/codex-code-mode-host");
  fs.mkdirSync(join(cwd, "bin"), { recursive: true });
  fs.writeFileSync(join(cwd, "codex-package.json"), "{}");
  fs.writeFileSync(binary, "", { mode: 0o700 });
  function rejectPackage(name, reason) {
    run("/bin/tar", ["-czf", archive, "."], options);
    assert.throws(() => extract(archive, join(root, name), options), reason);
  }
  rejectPackage("missing", /missing or unsafe bin\/codex-code-mode-host/);
  fs.writeFileSync(helper, "", { mode: 0o600 });
  rejectPackage("mode", /not executable bin\/codex-code-mode-host/);
  fs.chmodSync(helper, 0o700);
  fs.unlinkSync(binary);
  fs.symlinkSync("/bin/sh", binary);
  rejectPackage("escape", /unsafe archive entry/);
  fs.unlinkSync(binary);
  fs.mkdirSync(binary);
  rejectPackage("directory", /missing or unsafe bin\/codex/);
  console.log("Rejected missing and non-executable helper, external symlink and directory entrypoint");

  const runId = "run-1";
  const update = (kind, status) => ({
    runId, type: `${kind}.updated`, payload: { id: kind === "run" ? runId : "turn-1", status },
  });
  const events = [
    { runId, type: "message.updated", payload: { role: "assistant", text: answer } },
    update("provider-turn", "completed"), update("run", "completed"),
  ];
  checkOutcomes(events, runId);
  for (const kind of ["provider-turn", "run"]) {
    const reason = new RegExp(`one completed ${kind} outcome`);
    for (const status of ["failed", "interrupted", "cancelled", "completed"]) {
      assert.throws(() => checkOutcomes([update(kind, status), ...events], runId), reason);
    }
    const wrongRun = events.map((e) => e.type === `${kind}.updated` ? { ...e, runId: "other" } : e);
    assert.throws(() => checkOutcomes(wrongRun, runId), new RegExp(`one ${kind}`));
  }
  console.log("Rejected wrong run IDs and duplicate terminal outcomes including failed then completed");

  // Seeded wrong child and wrong explicit effort.
  const expectedChild = { path: "/tmp/0.177.4/bin/codex", digest: "a".repeat(64) };
  checkChild(expectedChild, expectedChild);
  assert.throws(() => checkChild({ ...expectedChild, path: "/tmp/0.177.1/bin/codex" }, expectedChild), /wrong executable/);
  assert.throws(() => checkChild({ ...expectedChild, digest: "b".repeat(64) }, expectedChild), /wrong child SHA-256/);
  checkExplicitEffort("high", "high");
  assert.throws(() => checkExplicitEffort("medium", "high"), /reasoning effort expected high, observed medium/);
  assert.throws(() => checkExplicitEffort(undefined, "high"), /reasoning effort expected high, observed missing or unknown/);
  console.log("Rejected seeded wrong child path/SHA-256 and wrong explicit effort");

  // Seeded catalog, default, minVersion, implicit agreement, and capability-drop checks.
  const baseModels = [
    { slug: "gpt-6.2-sol", defaultEffort: "low", efforts: ["low", "medium", "high"] },
    { slug: "gpt-6-astra", isDefault: true, defaultEffort: "medium", efforts: ["low", "medium", "high"] },
  ];
  const oldGood = fixtureCatalog("0.177.1", {
    models: baseModels,
    updateRequiredModels: [{ slug: "gpt-6.3-astra", name: "GPT-6.3 Astra", minVersion: "0.177.3" }],
  });
  const oldCheck = validateCatalogAndImplicit({
    version: "0.177.1",
    summary: oldGood,
    implicitSelection: { instanceId: "proof", model: "gpt-6.2-sol" },
    implicitHttp: { model: "gpt-6.2-sol", effort: "low" },
  });
  assert.deepEqual(oldCheck, { failures: [], agreement: "preexisting-discrepancy" });

  // Seeded pre-0.177.3 missing minVersion advice or wrong preferred default.
  const oldNoHint = fixtureCatalog("0.177.1", { models: baseModels, updateRequiredModels: [] });
  assert.ok(validateCatalogAndImplicit({
    version: "0.177.1", summary: oldNoHint,
    implicitSelection: { instanceId: "proof", model: "gpt-6.2-sol" },
    implicitHttp: { model: "gpt-6.2-sol", effort: "low" },
  }).failures.includes("missing-minVersion-advice:gpt-6.3-astra>=0.177.3"));

  const oldWrongDefault = fixtureCatalog("0.177.1", {
    models: [
      { slug: "gpt-6.2-sol", isDefault: true, defaultEffort: "low", efforts: ["low", "medium", "high"] },
      { slug: "gpt-6-astra", defaultEffort: "medium", efforts: ["low", "medium", "high"] },
    ],
    updateRequiredModels: [{ slug: "gpt-6.3-astra", name: "GPT-6.3 Astra", minVersion: "0.177.3" }],
  });
  assert.ok(validateCatalogAndImplicit({
    version: "0.177.1", summary: oldWrongDefault,
    implicitSelection: { instanceId: "proof", model: "gpt-6.2-sol" },
    implicitHttp: { model: "gpt-6.2-sol", effort: "low" },
  }).failures.some((f) => f.startsWith("preferred-default-model=")));

  const newModels = [
    {
      slug: "gpt-6.3-astra",
      isDefault: true,
      defaultEffort: "low",
      efforts: [
        "low", "medium", "high",
        { id: "persistent", label: "Persistent" },
      ],
    },
    { slug: "gpt-6.2-sol", defaultEffort: "low", efforts: ["low", "medium", "high"] },
    { slug: "gpt-6-astra", defaultEffort: "medium", efforts: ["low", "medium", "high"] },
  ];
  const newGood = fixtureCatalog("0.177.4", { models: newModels });
  const newCheck = validateCatalogAndImplicit({
    version: "0.177.4",
    summary: newGood,
    implicitSelection: { instanceId: "proof", model: "gpt-6.3-astra" },
    implicitHttp: { model: "gpt-6.3-astra", effort: "low" },
  });
  assert.deepEqual(newCheck, { failures: [], agreement: "agreed" });
  assert.deepEqual(checkCapabilityParity(oldGood, newGood), { failures: [], addedModels: ["gpt-6.3-astra"] });

  // Seeded candidate missing gpt-6.3-astra, wrong default, lingering upgrade hint, implicit mismatch, bad Persistent label.
  const candMissingModel = fixtureCatalog("0.177.4", { models: baseModels });
  assert.ok(validateCatalogAndImplicit({
    version: "0.177.4", summary: candMissingModel,
    implicitSelection: { instanceId: "proof", model: "gpt-6.2-sol" },
    implicitHttp: { model: "gpt-6.2-sol", effort: "low" },
  }).failures.includes("missing-model:gpt-6.3-astra"));

  const candWrongDefault = fixtureCatalog("0.177.4", {
    models: newModels.map((m) => ({ ...m, isDefault: m.slug === "gpt-6-astra" })),
  });
  assert.ok(validateCatalogAndImplicit({
    version: "0.177.4", summary: candWrongDefault,
    implicitSelection: { instanceId: "proof", model: "gpt-6.3-astra" },
    implicitHttp: { model: "gpt-6.3-astra", effort: "low" },
  }).failures.some((f) => f.startsWith("preferred-default-model=")));

  const candBadHint = fixtureCatalog("0.177.4", {
    models: newModels,
    updateRequiredModels: [{ slug: "gpt-6.3-astra", name: "GPT-6.3 Astra", minVersion: "0.177.3" }],
  });
  assert.ok(validateCatalogAndImplicit({
    version: "0.177.4", summary: candBadHint,
    implicitSelection: { instanceId: "proof", model: "gpt-6.3-astra" },
    implicitHttp: { model: "gpt-6.3-astra", effort: "low" },
  }).failures.some((f) => f.startsWith("unexpected-upgrade-hint:")));

  const candWrongImplicit = validateCatalogAndImplicit({
    version: "0.177.4", summary: newGood,
    implicitSelection: { instanceId: "proof", model: "gpt-6.2-sol" },
    implicitHttp: { model: "gpt-6.2-sol", effort: "low" },
  });
  assert.ok(candWrongImplicit.failures.includes("catalog-and-implicit-disagree"));

  const candBadLabel = fixtureCatalog("0.177.4", {
    models: [
      { ...newModels[0], efforts: ["low", "medium", "high", { id: "persistent", label: "persistent" }] },
      ...newModels.slice(1),
    ],
  });
  assert.ok(validateCatalogAndImplicit({
    version: "0.177.4", summary: candBadLabel,
    implicitSelection: { instanceId: "proof", model: "gpt-6.3-astra" },
    implicitHttp: { model: "gpt-6.3-astra", effort: "low" },
  }).failures.includes("persistent-label=persistent!=Persistent"));

  // No automatic baseline acceptance when candidate drops a model, effort, serviceTier or readiness.
  const candDroppedModel = fixtureCatalog("0.177.4", { models: [newModels[0], newModels[2]] });
  assert.ok(checkCapabilityParity(oldGood, candDroppedModel).failures.includes("dropped-model:gpt-6.2-sol"));

  const candDroppedEffort = fixtureCatalog("0.177.4", {
    models: [
      newModels[0],
      newModels[1],
      { slug: "gpt-6-astra", defaultEffort: "medium", efforts: ["low", "medium"] },
    ],
  });
  assert.ok(checkCapabilityParity(oldGood, candDroppedEffort).failures.includes("dropped-effort:gpt-6-astra:high"));

  const candDroppedPersistent = fixtureCatalog("0.177.5", {
    models: [
      { slug: "gpt-6.3-astra", isDefault: true, defaultEffort: "low", efforts: ["low", "medium", "high"] },
      ...newModels.slice(1),
    ],
  });
  assert.ok(checkCapabilityParity(newGood, candDroppedPersistent).failures.includes("dropped-effort:gpt-6.3-astra:persistent"));

  const candDroppedTier = fixtureCatalog("0.177.4", {
    models: [newModels[0], { ...newModels[1], serviceTiers: ["default"] }, newModels[2]],
  });
  assert.ok(checkCapabilityParity(oldGood, candDroppedTier).failures.includes("dropped-serviceTier:gpt-6.2-sol:priority"));

  const candNotReady = fixtureCatalog("0.177.4", { models: newModels, canRunChildTask: false });
  assert.ok(checkCapabilityParity(oldGood, candNotReady).failures.includes("candidate-lost-readiness"));
  console.log("Rejected seeded wrong defaults, missing models, lingering hints, implicit drift and dropped capabilities");

  // Seeded Persistent boundary & Responses mapping rejections.
  const goodBoundary = [
    { method: "thread/start", model: "gpt-6.3-astra", modelReasoningEffort: "persistent" },
    { method: "turn/start", model: "gpt-6.3-astra", effort: "persistent", collaborationEffort: "persistent" },
  ];
  assert.deepEqual(validatePersistent(goodBoundary, { model: "gpt-6.3-astra", effort: "disabled" }, "gpt-6.3-astra"), []);
  assert.ok(validatePersistent(
    [{ ...goodBoundary[0], modelReasoningEffort: "low" }, goodBoundary[1]],
    { model: "gpt-6.3-astra", effort: "disabled" }, "gpt-6.3-astra",
  ).includes("thread-start-effort=low"));
  assert.ok(validatePersistent(
    [goodBoundary[0], { ...goodBoundary[1], effort: "high" }],
    { model: "gpt-6.3-astra", effort: "disabled" }, "gpt-6.3-astra",
  ).includes("turn-start-effort=high"));
  assert.ok(validatePersistent(
    [goodBoundary[0], { ...goodBoundary[1], collaborationEffort: "low" }],
    { model: "gpt-6.3-astra", effort: "disabled" }, "gpt-6.3-astra",
  ).includes("turn-start-collab-effort=low"));
  assert.ok(validatePersistent(
    goodBoundary, { model: "gpt-6.3-astra", effort: "low" }, "gpt-6.3-astra",
  ).includes("responses-effort=low"));
  console.log("Rejected seeded Persistent app-server boundary and Responses mapping mismatches");

  // Seeded saved scanner state validation rejections (never accept moving latest or tampered checksum).
  const writeState = (name, linuxObj, checksumOverride) => {
    const file = join(root, `${name}.json`);
    const checksum = checksumOverride ?? createHash("sha256").update(JSON.stringify(linuxObj)).digest("hex");
    fs.writeFileSync(file, JSON.stringify({ linux_x86_64: linuxObj, checksum }));
    return file;
  };
  const validLinux = {
    codex: {
      last_good: { version: "0.177.1", url: expectedCodexUrl("0.177.1"), integrity: `sha256:${"1".repeat(64)}` },
      seen: { version: "0.177.4", url: expectedCodexUrl("0.177.4"), integrity: `sha256:${"2".repeat(64)}` },
    },
  };
  const parsedValid = parseScannerState(writeState("state-valid", validLinux));
  assert.equal(parsedValid.control.version, "0.177.1");
  assert.equal(parsedValid.candidate.version, "0.177.4");
  assert.throws(() => parseScannerState(writeState("state-bad-sum", validLinux, "0".repeat(64))), /state checksum mismatch/);
  assert.throws(() => parseScannerState(writeState("state-latest", {
    codex: {
      last_good: validLinux.codex.last_good,
      seen: {
        version: "0.177.4",
        url: "https://github.com/openai/codex/releases/latest/download/codex-package-x86_64-unknown-linux-musl.tar.gz",
        integrity: `sha256:${"2".repeat(64)}`,
      },
    },
  })), /non-official or moving/);
  assert.throws(() => parseScannerState(writeState("state-equal", {
    codex: { last_good: validLinux.codex.last_good, seen: validLinux.codex.last_good },
  })), /candidate must be newer/);
  console.log("Rejected tampered scanner state, moving latest URL and non-advancing versions");
}

async function withDeadline(label, fn) {
  const deadline = setTimeout(() => {
    console.error(`Proof incomplete, timeout on ${label}`);
    process.exit(2);
  }, 45000);
  try {
    return await fn();
  } finally {
    clearTimeout(deadline);
  }
}

async function main() {
  assert.equal(process.platform, "linux");
  assert.equal(process.arch, "x64");
  assert.equal(process.pid, 1, "start in a private PID namespace");
  checkPrivileges("self");
  assert.throws(() => process.setuid(0), { code: "EPERM" });
  assert.match(process.env.PROOF_CANARY ?? "", /^\/tmp\/conn-proof-stage\.\w+\/canary$/, "use codex-proof.sh");
  for (const path of [process.env.PROOF_CANARY, "/etc", "/srv", "/home", "/run", "/usr", "/bin/sudo"]) {
    assert.throws(() => fs.lstatSync(path), { code: "ENOENT" }, "host path visible");
  }
  assert.deepEqual(Object.keys(networkInterfaces()), ["lo"], "isolate network first");
  console.log("Isolation verified, external canary inaccessible, uid=60001, no-new-privs, setuid(0) denied, loopback only");
  if (selfTest) return negativeFixtures();
  assert.notEqual(args[1], args[4], "need distinct releases");
  const control = await unpack("control", args.slice(1, 4));
  const candidate = await unpack("candidate", args.slice(4));
  assert.notEqual(control.digest, candidate.digest, "need distinct executables");
  const stationHash = await sha256(station);
  console.log(`Station ${station} sha256=${stationHash}`);

  const failures = [];
  if (mode === "catalog" || mode === "release-check") {
    const summaries = new Map();
    for (const pkg of [control, candidate]) {
      const other = pkg === control ? candidate : control;
      const { summary, failures: catFailures } = await withDeadline(
        `${pkg.version} catalog`, () => catalogScenario(pkg, other, stationHash),
      );
      summaries.set(pkg.version, summary);
      for (const reason of catFailures) failures.push(`${pkg.version} catalog:${reason}`);

      const persistentModel = summary.models.find((m) => m.slug === candidateModel && m.efforts.some((e) => e.id === "persistent"))
        ?? summary.models.find((m) => m.efforts.some((e) => e.id === "persistent"));
      if (persistentModel) {
        const persFailures = await withDeadline(
          `${pkg.version} persistent`, () => persistentScenario(pkg, other, persistentModel.slug, stationHash),
        );
        for (const reason of persFailures) failures.push(`${pkg.version} persistent:${reason}`);
      } else if (compareSemver(pkg.version, minCandidateModelVersion) >= 0) {
        console.log(`${pkg.version} persistent missing=required-from-${minCandidateModelVersion} assertion=mismatch`);
        failures.push(`${pkg.version} persistent:not-advertised`);
      } else {
        console.log(`${pkg.version} persistent unsupported=not-advertised`);
      }
    }
    const parity = checkCapabilityParity(summaries.get(control.version), summaries.get(candidate.version));
    console.log(
      `parity control=${control.version} candidate=${candidate.version}`,
      `added-models=${parity.addedModels.length ? parity.addedModels.map(safeToken).join(",") : "none"}`,
      `dropped=${parity.failures.length ? parity.failures.join(",") : "none"}`,
      `assertion=${parity.failures.length ? "mismatch" : "passed"}`,
    );
    for (const reason of parity.failures) failures.push(`parity:${reason}`);
  }

  if (mode === "array" || mode === "object-options" || mode === "release-check") {
    const phases = mode === "object-options"
      ? ["object-options"]
      : mode === "release-check"
        ? ["selected", "omitted", "restored", "object-options"]
        : ["selected", "omitted", "restored"];
    for (const pkg of [control, candidate]) {
      const other = pkg === control ? candidate : control;
      for (const phase of phases) {
        const result = await withDeadline(
          `${pkg.version} ${phase}`, () => explicitScenario(pkg, other, phase, stationHash),
        );
        if (result === "mismatch") failures.push(`${pkg.version} ${phase}`);
      }
    }
  }

  if (failures.length) {
    console.error(`Proof mismatches (${failures.length}) ${failures.join(", ")}`);
    // The launcher reserves 1 for a measured mismatch. Setup tools can also return 1.
    process.exitCode = 10;
  }
}

try {
  await main();
} catch (error) {
  // Never print CLI output, credentials, request bodies or provider errors.
  const label = error instanceof assert.AssertionError ? error.message.split("\n")[0] : error.name;
  const line = error.stack.match(/codex-proof\.mjs:(\d+)/)?.[1];
  console.error(`Proof incomplete at line ${line} (${error.code ?? "error"}) ${label}`);
  process.exit(2);
}
