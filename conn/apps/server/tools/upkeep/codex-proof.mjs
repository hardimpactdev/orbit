// Manual Linux proof. Runs offline inside the loopback-only namespace via codex-proof.sh
// using either pre-downloaded archives or caller-staged exact pinned release assets.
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
const explicitOmittedEffort = "medium";
const candidateModel = "gpt-6.3-astra";
const minCandidateModelVersion = "0.177.3";
const answer = "synthetic proof complete";
const KNOWN_EFFORTS = new Set([
  "disabled", "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra", "persistent",
]);

// What Codex puts on the wire for the levels it does not send by name.
const WIRE_EFFORTS = { ultra: "max", persistent: "disabled" };

function parseModelTarget(model, effortList, defaultEffort) {
  assert.match(model, /^gpt-[a-z0-9][a-z0-9.-]{0,59}$/, "model must be an exact gpt- ID");
  const efforts = effortList.split(",");
  assert.ok(efforts.every((e) => KNOWN_EFFORTS.has(e) && e !== "disabled"), "unknown effort level");
  assert.equal(new Set(efforts).size, efforts.length, "repeated effort level");
  assert.ok(efforts.includes(defaultEffort), "default effort must be one of the levels");
  return { model, efforts, defaultEffort };
}

// The catalogue the AI Router would serve Codex for the proposed model (`models[].slug`).
function modelCatalogue({ model, efforts, defaultEffort }) {
  return { models: [{
    slug: model, display_name: model, visibility: "list", supported_in_api: true, priority: 1,
    shell_type: "shell_command", support_verbosity: false, truncation_policy: { mode: "tokens", limit: 10000 },
    default_reasoning_level: defaultEffort,
    supported_reasoning_levels: efforts.map((effort) => ({ effort, description: effort })),
    experimental_supported_tools: [],
    model_messages: { instructions_template: "Proof model.", instructions_variables: null },
  }] };
}

function evaluateModelListing(summary, { model, efforts, defaultEffort }) {
  const failures = [];
  for (const [code, row, offered] of [
    ["listed", summary.models.find((m) => m.slug === model), (row) => row.efforts.map((e) => e.id)],
    ["capabilities", summary.capabilities?.models?.find((m) => m.id === model), (row) => row.efforts],
  ]) {
    if (!row) {
      failures.push(finding("invariant", `${code}-model`, model, "missing"));
      continue;
    }
    for (const effort of efforts.filter((e) => !offered(row).includes(e))) {
      failures.push(finding("invariant", `${code}-effort`, effort, "missing"));
    }
    if (row.defaultEffort !== defaultEffort) {
      failures.push(finding("invariant", `${code}-default-effort`, defaultEffort, formatEffort(row.defaultEffort)));
    }
  }
  return failures;
}

function evaluateModelTurn(request, { model, defaultEffort }, effort) {
  const failures = [];
  const expected = effort ?? defaultEffort;
  const wire = WIRE_EFFORTS[expected] ?? expected;
  if (request?.model !== model) {
    failures.push(finding("invariant", "request-model", model, safeToken(request?.model)));
  }
  if (request?.effort !== wire) {
    failures.push(finding("invariant", `request-effort:${effort ?? "omitted"}`, wire, formatEffort(request?.effort)));
  }
  return failures;
}

function usage() {
  console.log(`Run from conn/apps/server on Linux x86_64 with Node 24+, git, tar and a real conn-server.
Use the core.yaml version and SHA-256 for the control and the official release asset
version and SHA-256 for the candidate. If equal, label the run as a historical pair
and use the previous stable release as control.

Download and offline modes:
  --from-state STATE_JSON  codex-proof.sh verifies the state checksum, exact pinned
                           rust-v<version> GitHub asset URLs and SHA-256 digests, and
                           downloads those exact URLs on the host before entering the
                           offline loopback-only namespace (never queries releases/latest).
  --cache-dir DIR          With --from-state, reuses verified <version>.tar.gz archives
                           offline when present and downloads only missing ones.
  (7-argument mode)        Completely offline using two pre-downloaded verified
                           codex-package-x86_64-unknown-linux-musl.tar.gz archives;
                           no downloads occur.
  codex-proof.mjs itself always runs offline inside the loopback-only namespace and
  never fetches packages.

Modes:
  (default)          Each release sends gpt-6-astra at high effort using the option array,
                     checks the current catalog expectation of medium when omitted, then
                     sends high again.
  --object-options   Each release sends gpt-6-astra at high effort using the MCP object form.
  --catalog          Probes ready catalog, minVersion advice (< 0.177.3), T3-preferred default
                     vs actual implicit MCP turn on synthetic HTTP, capability non-regression,
                     and Persistent at the app-server request boundary + disabled Responses map.
  --release-check    Runs --catalog plus explicit array, omitted/restored and object-options.
  --self-test        Verifies isolation, archive safety, outcome checks, and seeded failure cases.

Model mode:
  --model ID --efforts LEVEL[,LEVEL...] --default-effort LEVEL
                     Checks one model on one release, normally the approved pin. The ID, its
                     documented levels and its default are inputs, so no file changes. Codex uses
                     Orbit's provider shape (auth.command) and reads the model from the stand-in's
                     /v1/models?client_version= catalogue, as it does through the AI Router.
                     Requires the exact ID, levels and default in Station's list, then one full
                     turn per level and one with the effort omitted.

Failure classification:
  [invariant]           Permanent runtime, catalog-health, dispatch, parity or protocol truth.
  [catalog-expectation] Sensitive expectation for current Codex catalog baselines
                        (gpt-6.3-astra/low since 0.177.3, explicit gpt-6-astra/medium);
                        kept sensitive so upstream catalog shifts are caught and reviewed.

Exit 0 means success.
Exit 1 reports sanitized observed proof mismatches (with scenario, kind, expected vs observed)
  after both releases complete setup, isolation, identity and cleanup.
Exit 2 means setup, isolation, archive/binary integrity, identity, cleanup or an incomplete run failed.

Use absolute paths for STATE_JSON, DIR, SERVER and ARCHIVE on a Linux x86_64 Orbit feature instance:
tools/upkeep/codex-proof.sh --self-test
tools/upkeep/codex-proof.sh [--object-options|--catalog|--release-check] /abs/path/to/conn-server \\
  CONTROL_VERSION SHA256 /abs/path/to/control.tar.gz CANDIDATE_VERSION SHA256 /abs/path/to/candidate.tar.gz
tools/upkeep/codex-proof.sh [--object-options|--catalog|--release-check] \\
  --from-state /abs/path/to/state.json [--cache-dir /abs/path/to/cache] /abs/path/to/conn-server
tools/upkeep/codex-proof.sh --model ID --efforts LEVEL[,LEVEL...] --default-effort LEVEL \\
  /abs/path/to/conn-server VERSION SHA256 /abs/path/to/codex.tar.gz`);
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
  if (effort === undefined || effort === null) return "missing";
  return KNOWN_EFFORTS.has(effort) ? effort : "unknown";
}

function sanitizeReason(text) {
  if (typeof text !== "string") return "error";
  const single = text.split("\n")[0].replace(/[^\x20-\x7e]/g, "?").trim();
  return single.slice(0, 140) || "error";
}

function finding(kind, code, expected, observed) {
  return { kind, code, expected, observed };
}

function formatFinding(scope, f) {
  return `${scope} [${f.kind}] ${f.code}(expected=${f.expected},observed=${f.observed})`;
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
    const label = error instanceof assert.AssertionError && !error.generatedMessage
      ? sanitizeReason(error.message)
      : (error?.name ?? "Error");
    console.error(`Invalid scanner state: ${label}`);
    process.exit(2);
  }
}

let mode = "array";
let modelInputs = null;
if (args[0] === "--model" && args.length === 8) {
  mode = "model";
  modelInputs = args.splice(0, 4).slice(1);
} else if (["--self-test", "--object-options", "--catalog", "--release-check"].includes(args[0])) {
  mode = args.shift().slice(2);
}
const selfTest = mode === "self-test";
if (args.length !== ({ "self-test": 0, model: 4 }[mode] ?? 7)) {
  usage();
  process.exit(2);
}

const station = selfTest ? "" : resolve(args[0]);
const root = fs.mkdtempSync("/tmp/conn-codex-proof-");
process.on("exit", () => fs.rmSync(root, { recursive: true, force: true }));
for (const signal of ["SIGINT", "SIGTERM"]) process.on(signal, () => process.exit(2));

const activeContext = { pair: "none", scenario: "init" };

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
  assert.match(version, /^\d+\.\d+\.\d+$/, `${label} version`);
  assert.match(digest, /^[a-f0-9]{64}$/, `${label} sha256 format`);
  const dir = join(root, version);
  const options = { cwd: root, env: profile(join(root, label)) };
  assert.equal(await sha256(archive), digest, "archive SHA-256");
  extract(resolve(archive), dir, options);
  const manifest = JSON.parse(fs.readFileSync(join(dir, "codex-package.json")));
  assert.equal(manifest.target, "x86_64-unknown-linux-musl", "manifest target");
  assert.equal(manifest.version, version, "manifest version");
  assert.equal(manifest.entrypoint, "bin/codex", "manifest entrypoint");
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

function evaluateExplicitRequest(phase, request) {
  const failures = [];
  if (request?.model !== explicitModel) {
    failures.push(finding("invariant", "explicit-model", explicitModel, safeToken(request?.model)));
  }
  if (phase === "omitted") {
    if (request?.effort !== explicitOmittedEffort) {
      failures.push(
        finding("catalog-expectation", "omitted-effort", explicitOmittedEffort, formatEffort(request?.effort)),
      );
    } else {
      assert.throws(() => checkExplicitEffort(request.effort, explicitEffort), /reasoning effort/);
    }
    return { failures, assertion: failures.length ? "mismatch" : "failed-as-expected" };
  }
  if (request?.effort !== explicitEffort) {
    failures.push(finding("invariant", "explicit-effort", explicitEffort, formatEffort(request?.effort)));
  }
  return { failures, assertion: failures.length ? "mismatch" : "passed" };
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
  const check = (cond, kind, code, expected, observed) => {
    if (!cond) failures.push(finding(kind, code, expected, observed));
  };

  // Permanent runtime & catalog-health invariants
  check(summary.status === "ready", "invariant", "status", "ready", safeToken(summary.status));
  check(summary.installed === true, "invariant", "installed", "true", "false");
  check(summary.version === version, "invariant", "catalog-version", version, safeToken(summary.version));
  check(summary.models.length > 0, "invariant", "catalog-models", ">=1", "0");
  check(summary.capabilities?.canRunChildTask === true, "invariant", "mcp-can-run-child-task", "true", "false");
  check(
    summary.capabilities?.canRunCrossProviderChildTask === true,
    "invariant",
    "mcp-can-run-cross-provider-child",
    "true",
    "false",
  );
  check(
    (summary.capabilities?.constraints?.length ?? 1) === 0,
    "invariant",
    "mcp-constraints",
    "0",
    String(summary.capabilities?.constraints?.length ?? "missing"),
  );
  check(
    summary.preferredDefaults.length === 1,
    "invariant",
    "preferred-default-count",
    "1",
    String(summary.preferredDefaults.length),
  );
  check(
    implicitSelection?.instanceId === "proof",
    "invariant",
    "implicit-instance",
    "proof",
    safeToken(implicitSelection?.instanceId),
  );
  check(
    implicitHttp?.model === implicitSelection?.model,
    "invariant",
    "implicit-http-model-matches-selection",
    safeToken(implicitSelection?.model),
    safeToken(implicitHttp?.model),
  );

  // Current catalog expectation: explicit model gpt-6-astra with medium default & low/medium/high efforts
  const astra = summary.models.find((m) => m.slug === explicitModel);
  check(Boolean(astra), "catalog-expectation", "explicit-model-present", explicitModel, "missing");
  if (astra) {
    check(
      astra.defaultEffort === explicitOmittedEffort,
      "catalog-expectation",
      "explicit-model-default-effort",
      explicitOmittedEffort,
      safeToken(astra.defaultEffort),
    );
    for (const level of ["low", "medium", "high"]) {
      check(
        astra.efforts.some((e) => e.id === level),
        "catalog-expectation",
        `explicit-model-effort:${level}`,
        level,
        "missing",
      );
    }
  }
  const capAstra = summary.capabilities?.models?.find((m) => m.id === explicitModel);
  check(Boolean(capAstra), "catalog-expectation", "capabilities-explicit-model-present", explicitModel, "missing");
  if (capAstra) {
    check(
      capAstra.defaultEffort === explicitOmittedEffort,
      "catalog-expectation",
      "capabilities-explicit-model-default",
      explicitOmittedEffort,
      safeToken(capAstra.defaultEffort),
    );
  }

  let agreement = "mismatch";
  const hasCandidateModel = compareSemver(version, minCandidateModelVersion) >= 0;
  if (!hasCandidateModel) {
    check(
      !summary.models.some((m) => m.slug === candidateModel),
      "catalog-expectation",
      "candidate-model-absent-before-min-version",
      "absent",
      candidateModel,
    );
    const hint = summary.updateRequiredModels.find((m) => m.slug === candidateModel);
    check(
      hint?.minVersion === minCandidateModelVersion,
      "catalog-expectation",
      "upgrade-hint-min-version",
      `${candidateModel}>=${minCandidateModelVersion}`,
      hint ? `${safeToken(hint.slug)}>=${safeToken(hint.minVersion)}` : "none",
    );
    check(
      summary.preferredDefault?.slug === explicitModel,
      "catalog-expectation",
      "preferred-default-model",
      explicitModel,
      safeToken(summary.preferredDefault?.slug),
    );
    check(
      summary.preferredDefault?.defaultEffort === explicitOmittedEffort,
      "catalog-expectation",
      "preferred-default-effort",
      explicitOmittedEffort,
      safeToken(summary.preferredDefault?.defaultEffort),
    );
    check(
      implicitSelection?.model === summary.firstModel?.slug,
      "invariant",
      "implicit-selection-matches-first-model",
      safeToken(summary.firstModel?.slug),
      safeToken(implicitSelection?.model),
    );
    check(
      implicitHttp?.effort === summary.firstModel?.defaultEffort,
      "invariant",
      "implicit-http-effort-matches-first-model",
      safeToken(summary.firstModel?.defaultEffort),
      formatEffort(implicitHttp?.effort),
    );
    if (version === "0.177.1") {
      check(
        implicitHttp?.model === "gpt-6.2-sol",
        "catalog-expectation",
        "baseline-0.177.1-implicit-model",
        "gpt-6.2-sol",
        safeToken(implicitHttp?.model),
      );
      check(
        implicitHttp?.effort === "low",
        "catalog-expectation",
        "baseline-0.177.1-implicit-effort",
        "low",
        formatEffort(implicitHttp?.effort),
      );
    }
    const agreed = implicitHttp?.model === summary.preferredDefault?.slug
      && implicitHttp?.effort === summary.preferredDefault?.defaultEffort;
    agreement = agreed ? "agreed" : "preexisting-discrepancy";
  } else {
    // Current catalog expectations since 0.177.3: gpt-6.3-astra/low default + Persistent advertised
    const newAstra = summary.models.find((m) => m.slug === candidateModel);
    check(Boolean(newAstra), "catalog-expectation", "candidate-model-present", candidateModel, "missing");
    check(newAstra?.isLegacy !== true, "catalog-expectation", "candidate-model-not-legacy", "active", "legacy");
    check(
      summary.updateRequiredModels.length === 0,
      "catalog-expectation",
      "upgrade-hint-cleared",
      "none",
      summary.updateRequiredModels.map((m) => safeToken(m.slug)).join(",") || "none",
    );
    check(
      summary.preferredDefault?.slug === candidateModel,
      "catalog-expectation",
      "preferred-default-model",
      candidateModel,
      safeToken(summary.preferredDefault?.slug),
    );
    check(
      summary.preferredDefault?.defaultEffort === "low",
      "catalog-expectation",
      "preferred-default-effort",
      "low",
      safeToken(summary.preferredDefault?.defaultEffort),
    );
    const persistentOpt = newAstra?.efforts?.find((e) => e.id === "persistent");
    check(
      Boolean(persistentOpt),
      "catalog-expectation",
      "candidate-model-persistent-effort",
      "persistent",
      "missing",
    );
    if (persistentOpt) {
      check(
        persistentOpt.label === "Persistent",
        "invariant",
        "persistent-label",
        "Persistent",
        safeToken(persistentOpt.label),
      );
    }
    const capNewAstra = summary.capabilities?.models?.find((m) => m.id === candidateModel);
    check(Boolean(capNewAstra), "catalog-expectation", "capabilities-candidate-model-present", candidateModel, "missing");
    check(
      capNewAstra?.defaultEffort === "low",
      "catalog-expectation",
      "capabilities-candidate-model-default",
      "low",
      safeToken(capNewAstra?.defaultEffort),
    );
    check(
      capNewAstra?.efforts?.includes("persistent") === true,
      "catalog-expectation",
      "capabilities-candidate-model-persistent",
      "persistent",
      "missing",
    );
    check(
      summary.firstModel?.slug === candidateModel,
      "catalog-expectation",
      "first-model",
      candidateModel,
      safeToken(summary.firstModel?.slug),
    );
    check(
      implicitSelection?.model === candidateModel,
      "catalog-expectation",
      "implicit-selection-model",
      candidateModel,
      safeToken(implicitSelection?.model),
    );
    check(
      implicitHttp?.model === candidateModel,
      "catalog-expectation",
      "implicit-http-model",
      candidateModel,
      safeToken(implicitHttp?.model),
    );
    check(
      implicitHttp?.effort === "low",
      "catalog-expectation",
      "implicit-http-effort",
      "low",
      formatEffort(implicitHttp?.effort),
    );
    const agreed = implicitHttp?.model === summary.preferredDefault?.slug
      && implicitHttp?.effort === summary.preferredDefault?.defaultEffort;
    check(
      agreed,
      "invariant",
      "catalog-implicit-agreement",
      `${safeToken(summary.preferredDefault?.slug)}/${safeToken(summary.preferredDefault?.defaultEffort)}`,
      `${safeToken(implicitHttp?.model)}/${formatEffort(implicitHttp?.effort)}`,
    );
    agreement = agreed ? "agreed" : "mismatch";
  }

  return { failures, agreement };
}

function checkCapabilityParity(controlSummary, candidateSummary) {
  const failures = [];
  if (!candidateSummary.capabilities?.canRunChildTask || !candidateSummary.capabilities?.canRunCrossProviderChildTask
      || (candidateSummary.capabilities?.constraints?.length ?? 1) !== 0) {
    failures.push(finding("invariant", "candidate-readiness", "ready", "not-ready"));
  }
  const candBySlug = new Map(candidateSummary.models.map((m) => [m.slug, m]));
  const ctrlSlugs = new Set(controlSummary.models.map((m) => m.slug));
  for (const ctrlModel of controlSummary.models) {
    const candModel = candBySlug.get(ctrlModel.slug);
    if (!candModel) {
      failures.push(finding("invariant", "dropped-model", safeToken(ctrlModel.slug), "missing"));
      continue;
    }
    for (const effort of ctrlModel.efforts) {
      const match = candModel.efforts.find((e) => e.id === effort.id);
      if (!match) {
        failures.push(finding("invariant", "dropped-effort", `${safeToken(ctrlModel.slug)}:${safeToken(effort.id)}`, "missing"));
      } else if (effort.id === "persistent" && match.label !== "Persistent") {
        failures.push(finding("invariant", "regressed-persistent-label", "Persistent", safeToken(match.label)));
      }
    }
    for (const tier of ctrlModel.serviceTiers) {
      if (!candModel.serviceTiers.includes(tier)) {
        failures.push(finding("invariant", "dropped-service-tier", `${safeToken(ctrlModel.slug)}:${safeToken(tier)}`, "missing"));
      }
    }
  }
  const addedModels = candidateSummary.models.map((m) => m.slug).filter((slug) => !ctrlSlugs.has(slug));
  return { failures, addedModels };
}

function validatePersistent(boundaryFrames, httpRequest, expectedModel) {
  const failures = [];
  const check = (cond, code, expected, observed) => {
    if (!cond) failures.push(finding("invariant", code, expected, observed));
  };
  const threadStarts = boundaryFrames.filter((f) => f.method === "thread/start");
  const turnStarts = boundaryFrames.filter((f) => f.method === "turn/start");
  check(threadStarts.length === 1, "thread-start-count", "1", String(threadStarts.length));
  check(turnStarts.length === 1, "turn-start-count", "1", String(turnStarts.length));
  const ts = threadStarts[0];
  const turn = turnStarts[0];
  check(ts?.model === expectedModel, "thread-start-model", expectedModel, safeToken(ts?.model));
  check(ts?.modelReasoningEffort === "persistent", "thread-start-effort", "persistent", formatEffort(ts?.modelReasoningEffort));
  check(turn?.model === expectedModel, "turn-start-model", expectedModel, safeToken(turn?.model));
  check(turn?.effort === "persistent", "turn-start-effort", "persistent", formatEffort(turn?.effort));
  check(
    turn?.collaborationEffort === "persistent",
    "turn-start-collab-effort",
    "persistent",
    formatEffort(turn?.collaborationEffort),
  );
  check(httpRequest?.model === expectedModel, "responses-model", expectedModel, safeToken(httpRequest?.model));
  check(httpRequest?.effort === "disabled", "responses-effort", "disabled", formatEffort(httpRequest?.effort));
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

async function runIsolatedStation({ pkg, other, stationHash, probeOn = false, useTap = false, catalogue = null, runTurn }) {
  const dir = fs.mkdtempSync(join(root, "scenario-"));
  try {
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
        if (catalogue && req.method === "GET") {
          assert.equal(req.url, `/v1/models?client_version=${pkg.version}`, "catalogue endpoint");
          assert.ok(req.headers.authorization === "Bearer dummy", "dummy credential");
          res.writeHead(200, { "content-type": "application/json" });
          res.end(JSON.stringify(catalogue));
          return;
        }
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
    // Codex fetches a catalogue only for a provider with an auth command, the shape Orbit writes
    // (crates/ai-forwarder/src/files.rs). With env_key it lists its bundled models alone.
    const auth = catalogue
      ? `[model_providers.proof.auth]\ncommand = "/bin/sh"\nargs = ["-c", 'printf %s "$PROOF_KEY"']\n`
      : `env_key = "PROOF_KEY"\n`;
    fs.writeFileSync(join(env.CODEX_HOME, "config.toml"), `model_provider = "proof"
model = "gpt-5.5"
check_for_update_on_startup = false
[model_providers.proof]
name = "Proof"
base_url = "http://127.0.0.1:${api}/v1"
wire_api = "responses"
${auth}`);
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
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

async function explicitScenario(pkg, other, phase, stationHash) {
  activeContext.scenario = `${pkg.version}:${phase}`;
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
  const { failures, assertion } = evaluateExplicitRequest(phase, request);
  const expectedEffort = phase === "omitted" ? explicitOmittedEffort : explicitEffort;
  const observedEffort = formatEffort(request.effort);
  console.log(
    `${pkg.version} ${phase} child=${pkg.path} sha256=${pkg.digest} wrong-child=rejected`,
    `request=1 model-expected=${explicitModel} model-observed=${safeToken(request.model)}`,
    `effort-expected=${expectedEffort} effort-observed=${observedEffort}`,
    `assertion=${assertion} answer=1 provider-completion=1 run-completion=1`,
  );
  for (const f of failures) console.log(`MISMATCH ${formatFinding(`${pkg.version} ${phase}`, f)}`);
  return failures;
}

async function catalogScenario(pkg, other, stationHash) {
  activeContext.scenario = `${pkg.version}:catalog`;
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
  for (const f of failures) console.log(`MISMATCH ${formatFinding(`${pkg.version} catalog`, f)}`);
  return { summary, failures };
}

async function persistentScenario(pkg, other, modelSlug, stationHash) {
  activeContext.scenario = `${pkg.version}:persistent`;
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
  for (const f of failures) console.log(`MISMATCH ${formatFinding(`${pkg.version} persistent`, f)}`);
  return failures;
}

async function modelScenario(pkg, target, effort, stationHash) {
  const phase = effort ?? "omitted";
  activeContext.scenario = `${pkg.version}:model:${phase}`;
  const selection = { instanceId: "proof", model: target.model };
  if (effort !== null) selection.options = [{ id: "reasoningEffort", value: effort }];
  const { request, launched, configEntry } = await runIsolatedStation({
    // One release has no other package, so the wrong-child control uses an identity nothing has.
    pkg, other: { path: `${pkg.path}.other`, digest: "0".repeat(64) },
    stationHash, probeOn: true, catalogue: modelCatalogue(target),
    runTurn: async ({ origin, port, options, state }) => {
      await waitForStation(origin);
      const token = run(station, ["auth", "session", "issue", "--token-only", "--label", "proof", "--state-dir", state], options);
      const configEntry = await fetchEffectiveCatalog(origin, port, token);
      const launched = await launch(origin, options, state, selection, { fetchCapabilities: true });
      return { configEntry, launched };
    },
  });
  // Every run lists the model. One report of it is enough.
  const listing = effort === null ? evaluateModelListing(summarizeCatalog(configEntry, launched.capabilities), target) : [];
  const failures = [...listing, ...evaluateModelTurn(request, target, effort)];
  console.log(
    `${pkg.version} model=${target.model} effort=${phase} child=${pkg.path} sha256=${pkg.digest} wrong-child=rejected`,
    `http-model=${safeToken(request.model)} http-effort=${formatEffort(request.effort)}`,
    `listing=${effort === null ? (listing.length ? "mismatch" : "passed") : "not-reported"}`,
    `assertion=${failures.length ? "mismatch" : "passed"} answer=1 provider-completion=1 run-completion=1`,
  );
  for (const f of failures) console.log(`MISMATCH ${formatFinding(`${pkg.version} model:${phase}`, f)}`);
  return failures.map((f) => formatFinding(`${pkg.version} model:${phase}`, f));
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
  activeContext.pair = "self-test";
  activeContext.scenario = "archives";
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

  activeContext.scenario = "outcomes";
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

  // Seeded wrong child (exit 2) vs explicit model/effort mismatches (exit 1 class, never uncaught setup throw).
  activeContext.scenario = "explicit-and-identity";
  const expectedChild = { path: "/tmp/0.177.4/bin/codex", digest: "a".repeat(64) };
  checkChild(expectedChild, expectedChild);
  assert.throws(() => checkChild({ ...expectedChild, path: "/tmp/0.177.1/bin/codex" }, expectedChild), /wrong executable/);
  assert.throws(() => checkChild({ ...expectedChild, digest: "b".repeat(64) }, expectedChild), /wrong child SHA-256/);
  checkExplicitEffort("high", "high");
  assert.throws(() => checkExplicitEffort("medium", "high"), /reasoning effort expected high, observed medium/);
  assert.throws(() => checkExplicitEffort(undefined, "high"), /reasoning effort expected high, observed missing/);

  assert.deepEqual(evaluateExplicitRequest("selected", { model: "gpt-6-astra", effort: "high" }), {
    failures: [], assertion: "passed",
  });
  assert.deepEqual(evaluateExplicitRequest("omitted", { model: "gpt-6-astra", effort: "medium" }), {
    failures: [], assertion: "failed-as-expected",
  });
  // Model mismatch and omitted-effort mismatch MUST return structured findings (exit 1 class), never throw exit 2.
  const wrongExplicitModel = evaluateExplicitRequest("selected", { model: "gpt-6.3-astra", effort: "high" });
  assert.equal(wrongExplicitModel.assertion, "mismatch");
  assert.deepEqual(wrongExplicitModel.failures, [
    finding("invariant", "explicit-model", "gpt-6-astra", "gpt-6.3-astra"),
  ]);
  const wrongOmittedEffort = evaluateExplicitRequest("omitted", { model: "gpt-6-astra", effort: "low" });
  assert.equal(wrongOmittedEffort.assertion, "mismatch");
  assert.deepEqual(wrongOmittedEffort.failures, [
    finding("catalog-expectation", "omitted-effort", "medium", "low"),
  ]);
  const wrongOmittedHigh = evaluateExplicitRequest("omitted", { model: "gpt-6-astra", effort: "high" });
  assert.equal(wrongOmittedHigh.assertion, "mismatch");
  assert.deepEqual(wrongOmittedHigh.failures, [
    finding("catalog-expectation", "omitted-effort", "medium", "high"),
  ]);
  const wrongObjectEffort = evaluateExplicitRequest("object-options", { model: "gpt-6-astra", effort: "medium" });
  assert.equal(wrongObjectEffort.assertion, "mismatch");
  assert.deepEqual(wrongObjectEffort.failures, [
    finding("invariant", "explicit-effort", "high", "medium"),
  ]);
  // Untrusted raw strings sanitize to "unknown"
  const rawExplicit = evaluateExplicitRequest("selected", { model: "raw secret\nmodel", effort: "raw effort" });
  assert.deepEqual(rawExplicit.failures, [
    finding("invariant", "explicit-model", "gpt-6-astra", "unknown"),
    finding("invariant", "explicit-effort", "high", "unknown"),
  ]);
  console.log("Verified wrong child rejection (exit 2) and explicit model/effort classification (exit 1) with sanitization");

  // Model mode: disposable ID and levels, exact listing, wire effort and the omitted default.
  activeContext.scenario = "model-mode";
  const proposed = parseModelTarget("gpt-9.9-astra", "low,medium,ultra,persistent", "medium");
  for (const bad of [
    ["claude-opus-9-9", "low", "low"], ["gpt-9.9-astra x", "low", "low"], ["gpt-9.9-astra", "huge", "huge"],
    ["gpt-9.9-astra", "low,low", "low"], ["gpt-9.9-astra", "low", "high"], ["gpt-9.9-astra", "disabled", "disabled"],
  ]) assert.throws(() => parseModelTarget(...bad), assert.AssertionError);
  assert.equal(modelCatalogue(proposed).models[0].slug, "gpt-9.9-astra");
  const offering = (slug, efforts, defaultEffort) => fixtureCatalog("0.179.0", { models: [{ slug, defaultEffort, efforts }] });
  assert.deepEqual(evaluateModelListing(offering("gpt-9.9-astra", proposed.efforts, "medium"), proposed), []);
  assert.deepEqual(
    evaluateModelListing(offering("gpt-9.9-astra", ["low", "medium", "ultra"], "low"), proposed).map((f) => f.code),
    ["listed-effort", "listed-default-effort", "capabilities-effort", "capabilities-default-effort"],
  );
  assert.deepEqual(
    evaluateModelListing(offering("gpt-9.9-sol", proposed.efforts, "medium"), proposed).map((f) => f.code),
    ["listed-model", "capabilities-model"],
  );
  for (const [effort, wire] of [[null, "medium"], ["low", "low"], ["ultra", "max"], ["persistent", "disabled"]]) {
    assert.deepEqual(evaluateModelTurn({ model: "gpt-9.9-astra", effort: wire }, proposed, effort), []);
  }
  assert.deepEqual(evaluateModelTurn({ model: "gpt-6-astra" }, proposed, "low"), [
    finding("invariant", "request-model", "gpt-9.9-astra", "gpt-6-astra"),
    finding("invariant", "request-effort:low", "low", "missing"),
  ]);
  console.log("Verified model mode inputs, exact listing, wire efforts and the omitted default");

  // Seeded catalog, default, minVersion, implicit agreement, and capability-drop checks.
  activeContext.scenario = "catalog-and-parity";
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

  // Seeded pre-0.177.3 missing minVersion advice or wrong preferred default -> catalog-expectation.
  const oldNoHint = fixtureCatalog("0.177.1", { models: baseModels, updateRequiredModels: [] });
  assert.ok(validateCatalogAndImplicit({
    version: "0.177.1", summary: oldNoHint,
    implicitSelection: { instanceId: "proof", model: "gpt-6.2-sol" },
    implicitHttp: { model: "gpt-6.2-sol", effort: "low" },
  }).failures.some((f) => f.kind === "catalog-expectation" && f.code === "upgrade-hint-min-version"));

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
  }).failures.some((f) => f.kind === "catalog-expectation" && f.code === "preferred-default-model"));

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
  }).failures.some((f) => f.kind === "catalog-expectation" && f.code === "candidate-model-present"));

  const candWrongDefault = fixtureCatalog("0.177.4", {
    models: newModels.map((m) => ({ ...m, isDefault: m.slug === "gpt-6-astra" })),
  });
  assert.ok(validateCatalogAndImplicit({
    version: "0.177.4", summary: candWrongDefault,
    implicitSelection: { instanceId: "proof", model: "gpt-6.3-astra" },
    implicitHttp: { model: "gpt-6.3-astra", effort: "low" },
  }).failures.some((f) => f.kind === "catalog-expectation" && f.code === "preferred-default-model"));

  const candBadHint = fixtureCatalog("0.177.4", {
    models: newModels,
    updateRequiredModels: [{ slug: "gpt-6.3-astra", name: "GPT-6.3 Astra", minVersion: "0.177.3" }],
  });
  assert.ok(validateCatalogAndImplicit({
    version: "0.177.4", summary: candBadHint,
    implicitSelection: { instanceId: "proof", model: "gpt-6.3-astra" },
    implicitHttp: { model: "gpt-6.3-astra", effort: "low" },
  }).failures.some((f) => f.kind === "catalog-expectation" && f.code === "upgrade-hint-cleared"));

  const candWrongImplicit = validateCatalogAndImplicit({
    version: "0.177.4", summary: newGood,
    implicitSelection: { instanceId: "proof", model: "gpt-6.2-sol" },
    implicitHttp: { model: "gpt-6.2-sol", effort: "low" },
  });
  assert.ok(candWrongImplicit.failures.some((f) => f.kind === "invariant" && f.code === "catalog-implicit-agreement"));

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
  }).failures.some((f) => f.kind === "invariant" && f.code === "persistent-label" && f.observed === "persistent"));

  // No automatic baseline acceptance when candidate drops a model, effort, serviceTier or readiness (all invariants).
  const candDroppedModel = fixtureCatalog("0.177.4", { models: [newModels[0], newModels[2]] });
  assert.ok(checkCapabilityParity(oldGood, candDroppedModel).failures.some(
    (f) => f.kind === "invariant" && f.code === "dropped-model" && f.expected === "gpt-6.2-sol",
  ));

  const candDroppedEffort = fixtureCatalog("0.177.4", {
    models: [
      newModels[0],
      newModels[1],
      { slug: "gpt-6-astra", defaultEffort: "medium", efforts: ["low", "medium"] },
    ],
  });
  assert.ok(checkCapabilityParity(oldGood, candDroppedEffort).failures.some(
    (f) => f.kind === "invariant" && f.code === "dropped-effort" && f.expected === "gpt-6-astra:high",
  ));

  const candDroppedPersistent = fixtureCatalog("0.177.5", {
    models: [
      { slug: "gpt-6.3-astra", isDefault: true, defaultEffort: "low", efforts: ["low", "medium", "high"] },
      ...newModels.slice(1),
    ],
  });
  assert.ok(checkCapabilityParity(newGood, candDroppedPersistent).failures.some(
    (f) => f.kind === "invariant" && f.code === "dropped-effort" && f.expected === "gpt-6.3-astra:persistent",
  ));

  const candDroppedTier = fixtureCatalog("0.177.4", {
    models: [newModels[0], { ...newModels[1], serviceTiers: ["default"] }, newModels[2]],
  });
  assert.ok(checkCapabilityParity(oldGood, candDroppedTier).failures.some(
    (f) => f.kind === "invariant" && f.code === "dropped-service-tier" && f.expected === "gpt-6.2-sol:priority",
  ));

  const candNotReady = fixtureCatalog("0.177.4", { models: newModels, canRunChildTask: false });
  assert.ok(checkCapabilityParity(oldGood, candNotReady).failures.some(
    (f) => f.kind === "invariant" && f.code === "candidate-readiness",
  ));
  console.log("Rejected seeded catalog expectations and permanent invariants distinctly across catalog, implicit and parity checks");

  // Seeded Persistent boundary & Responses mapping rejections (all invariants).
  activeContext.scenario = "persistent";
  const goodBoundary = [
    { method: "thread/start", model: "gpt-6.3-astra", modelReasoningEffort: "persistent" },
    { method: "turn/start", model: "gpt-6.3-astra", effort: "persistent", collaborationEffort: "persistent" },
  ];
  assert.deepEqual(validatePersistent(goodBoundary, { model: "gpt-6.3-astra", effort: "disabled" }, "gpt-6.3-astra"), []);
  assert.ok(validatePersistent(
    [{ ...goodBoundary[0], modelReasoningEffort: "low" }, goodBoundary[1]],
    { model: "gpt-6.3-astra", effort: "disabled" }, "gpt-6.3-astra",
  ).some((f) => f.kind === "invariant" && f.code === "thread-start-effort" && f.observed === "low"));
  assert.ok(validatePersistent(
    [goodBoundary[0], { ...goodBoundary[1], effort: "high" }],
    { model: "gpt-6.3-astra", effort: "disabled" }, "gpt-6.3-astra",
  ).some((f) => f.kind === "invariant" && f.code === "turn-start-effort" && f.observed === "high"));
  assert.ok(validatePersistent(
    [goodBoundary[0], { ...goodBoundary[1], collaborationEffort: "low" }],
    { model: "gpt-6.3-astra", effort: "disabled" }, "gpt-6.3-astra",
  ).some((f) => f.kind === "invariant" && f.code === "turn-start-collab-effort" && f.observed === "low"));
  assert.ok(validatePersistent(
    goodBoundary, { model: "gpt-6.3-astra", effort: "low" }, "gpt-6.3-astra",
  ).some((f) => f.kind === "invariant" && f.code === "responses-effort" && f.observed === "low"));
  console.log("Rejected seeded Persistent app-server boundary and Responses mapping mismatches");

  // Seeded saved scanner state validation rejections (never accept moving latest or tampered checksum).
  activeContext.scenario = "scanner-state";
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
    console.error(`Proof incomplete pair=${activeContext.pair} scenario=${label} timeout`);
    process.exit(2);
  }, 45000);
  try {
    return await fn();
  } finally {
    clearTimeout(deadline);
  }
}

async function main() {
  activeContext.pair = "isolation";
  activeContext.scenario = "isolation";
  assert.equal(process.platform, "linux", "linux required");
  assert.equal(process.arch, "x64", "x64 required");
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

  activeContext.pair = "setup";
  activeContext.scenario = "unpack";
  if (mode === "model") {
    const target = parseModelTarget(...modelInputs);
    const pkg = await unpack("pinned", args.slice(1, 4));
    const stationHash = await sha256(station);
    console.log(`Station ${station} sha256=${stationHash}`);
    activeContext.pair = `${pkg.version}+${target.model}`;
    const failures = [];
    for (const effort of [null, ...target.efforts]) {
      failures.push(...await withDeadline(
        `${pkg.version}:model:${effort ?? "omitted"}`, () => modelScenario(pkg, target, effort, stationHash),
      ));
    }
    reportFailures(failures);
    return;
  }
  assert.notEqual(args[1], args[4], "need distinct releases");
  const control = await unpack("control", args.slice(1, 4));
  const candidate = await unpack("candidate", args.slice(4));
  assert.notEqual(control.digest, candidate.digest, "need distinct executables");
  const stationHash = await sha256(station);
  console.log(`Station ${station} sha256=${stationHash}`);
  activeContext.pair = `${control.version}->${candidate.version}`;

  const failures = [];
  if (mode === "catalog" || mode === "release-check") {
    const summaries = new Map();
    for (const pkg of [control, candidate]) {
      const other = pkg === control ? candidate : control;
      const { summary, failures: catFailures } = await withDeadline(
        `${pkg.version}:catalog`, () => catalogScenario(pkg, other, stationHash),
      );
      summaries.set(pkg.version, summary);
      for (const f of catFailures) failures.push(formatFinding(`${pkg.version} catalog`, f));

      const persistentModel = summary.models.find((m) => m.slug === candidateModel && m.efforts.some((e) => e.id === "persistent"))
        ?? summary.models.find((m) => m.efforts.some((e) => e.id === "persistent"));
      if (persistentModel) {
        const persFailures = await withDeadline(
          `${pkg.version}:persistent`, () => persistentScenario(pkg, other, persistentModel.slug, stationHash),
        );
        for (const f of persFailures) failures.push(formatFinding(`${pkg.version} persistent`, f));
      } else if (compareSemver(pkg.version, minCandidateModelVersion) >= 0) {
        const f = finding("catalog-expectation", "persistent-advertised", `from-${minCandidateModelVersion}`, "not-advertised");
        console.log(`${pkg.version} persistent missing=required-from-${minCandidateModelVersion} assertion=mismatch`);
        console.log(`MISMATCH ${formatFinding(`${pkg.version} persistent`, f)}`);
        failures.push(formatFinding(`${pkg.version} persistent`, f));
      } else {
        console.log(`${pkg.version} persistent unsupported=not-advertised`);
      }
    }
    activeContext.scenario = "parity";
    const parity = checkCapabilityParity(summaries.get(control.version), summaries.get(candidate.version));
    console.log(
      `parity control=${control.version} candidate=${candidate.version}`,
      `added-models=${parity.addedModels.length ? parity.addedModels.map(safeToken).join(",") : "none"}`,
      `dropped=${parity.failures.length ? parity.failures.map((f) => `${f.code}:${f.expected}`).join(",") : "none"}`,
      `assertion=${parity.failures.length ? "mismatch" : "passed"}`,
    );
    for (const f of parity.failures) {
      console.log(`MISMATCH ${formatFinding("parity", f)}`);
      failures.push(formatFinding("parity", f));
    }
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
        const phaseFailures = await withDeadline(
          `${pkg.version}:${phase}`, () => explicitScenario(pkg, other, phase, stationHash),
        );
        for (const f of phaseFailures) failures.push(formatFinding(`${pkg.version} ${phase}`, f));
      }
    }
  }

  reportFailures(failures);
}

function reportFailures(failures) {
  if (!failures.length) return;
  console.error(`Proof mismatches (${failures.length}) pair=${activeContext.pair}: ${failures.join("; ")}`);
  // The launcher reserves 1 for a measured mismatch. Setup tools can also return 1.
  process.exitCode = 10;
}

try {
  await main();
} catch (error) {
  // Never print CLI output, credentials, request bodies or provider errors.
  const label = error instanceof assert.AssertionError && !error.generatedMessage
    ? sanitizeReason(error.message)
    : (error?.name ?? "Error");
  const line = error?.stack?.match(/codex-proof\.mjs:(\d+)/)?.[1] ?? "?";
  console.error(
    `Proof incomplete pair=${activeContext.pair} scenario=${activeContext.scenario} at line ${line} (${error?.code ?? "error"}) ${label}`,
  );
  process.exit(2);
}
