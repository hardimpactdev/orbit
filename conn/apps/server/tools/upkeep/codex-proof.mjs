// Manual Linux proof. The caller supplies two official archives and trusted release digests.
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

const args = process.argv.slice(2);
const objectOptions = args[0] === "--object-options";
if (objectOptions) args.shift();
if (args.length !== 7 || args.includes("--help")) {
  console.log(`Run from conn/apps/server on Linux x86_64 with Node 24+, git, tar and a real conn-server.
Supply two different stable codex-package-x86_64-unknown-linux-musl.tar.gz files.
Use the core.yaml version and SHA-256 for the control and the official release asset
version and SHA-256 for the candidate. If equal, label the run as a historical pair
and use the previous stable release as control. This proof never fetches packages.
By default each release must send gpt-6-astra at high effort using the option array,
fall back to medium when the option is omitted, then send high again.
Insert --object-options before SERVER to test the MCP object form once per release.
Both must send high. Each turn must complete exactly once in either mode.
Exit 0 means success. Exit 1 reports observed effort mismatches after both releases.
Exit 2 means setup or another proof check failed and the comparison is incomplete.

Start with private mounts, process tree and loopback only. Drop privileges before Node.
sudo -n unshare --net --mount --pid --fork --mount-proc sh -ec '
  ip link set lo up
  if test -d /etc/codex; then mount -t tmpfs tmpfs /etc/codex; fi
  exec setpriv --reuid="$SUDO_UID" --regid="$SUDO_GID" --clear-groups env -i HOME=/nonexistent PATH=/usr/bin:/bin "$@"
' proof "$(command -v node)" tools/upkeep/codex-proof.mjs SERVER \\
  CONTROL_VERSION SHA256 ARCHIVE CANDIDATE_VERSION SHA256 ARCHIVE`);
  process.exit(args.includes("--help") ? 0 : 2);
}

const station = resolve(args[0]);
const host = "127.0.0.1";
const model = "gpt-6-astra";
const effort = "high";
const answer = "synthetic proof complete";
const root = fs.mkdtempSync("/tmp/conn-codex-proof-");
process.on("exit", () => fs.rmSync(root, { recursive: true, force: true }));
for (const signal of ["SIGINT", "SIGTERM"]) process.on(signal, () => process.exit(2));

function profile(dir) {
  const temp = join(dir, "tmp");
  fs.mkdirSync(temp, { recursive: true });
  return {
    ...sealedRunEnv(dir, { PATH: "/usr/bin:/bin", TMPDIR: temp }),
    T3CODE_HOME: join(dir, "t3"),
    CODEX_HOME: join(dir, "codex-home"),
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

async function unpack(label, [version, digest, archive]) {
  assert.match(version, /^\d+\.\d+\.\d+$/);
  assert.match(digest, /^[a-f0-9]{64}$/);
  const dir = join(root, version);
  const options = { cwd: dir, env: profile(dir) };
  const copy = join(dir, "package.tar.gz");
  fs.copyFileSync(archive, copy);
  assert.equal(await sha256(copy), digest, "archive SHA-256");
  run("tar", ["-xzf", copy, "--no-same-owner"], options);
  const manifest = JSON.parse(fs.readFileSync(join(dir, "codex-package.json")));
  assert.equal(manifest.target, "x86_64-unknown-linux-musl");
  assert.equal(manifest.version, version);
  assert.equal(manifest.entrypoint, "bin/codex");
  const path = join(dir, manifest.entrypoint);
  console.log(`${label} codex ${version} archive=${digest}`);
  return { version, path, digest: await sha256(path) };
}

// While the HTTP request is pending, inspect Station's own child, including the
// executable mapped by the kernel. A configured path or a PATH probe alone can lie.
async function childIdentity(pid) {
  const task = `/proc/${pid}/task`;
  const children = fs.readdirSync(task).flatMap((tid) => {
    try {
      return fs.readFileSync(join(task, tid, "children"), "utf8").split(" ").filter(Boolean);
    } catch (error) {
      if (error.code !== "ENOENT") throw error;
      return [];
    }
  });
  const servers = children.filter((child) =>
    fs.readFileSync(`/proc/${child}/cmdline`, "utf8").split("\0")[1] === "app-server");
  assert.equal(servers.length, 1, "one Station app-server child");
  const exe = `/proc/${servers[0]}/exe`;
  return { exe, path: fs.readlinkSync(exe), digest: await sha256(exe) };
}

function checkChild(actual, expected) {
  assert.equal(actual.path, expected.path, "wrong executable");
  assert.equal(actual.digest, expected.digest, "wrong child SHA-256");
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

async function launch(origin, options, state, omit) {
  for (let i = 0; i < 100; i++) {
    if (await fetch(`${origin}/.well-known/t3/environment`).then((r) => r.ok, () => false)) break;
    await sleep(100);
    assert.ok(i < 99, "Station startup");
  }
  const token = run(station, ["auth", "session", "issue", "--token-only", "--label", "proof", "--state-dir", state], options);
  const mcp = new McpSession(origin, `Bearer ${token}`);
  await mcp.initialize();
  const tool = async (name, args) => {
    const { result } = await mcp.callTool(name, args);
    assert.equal(result?.isError, false, name);
    return result.structuredContent;
  };
  const selection = { instanceId: "proof", model };
  if (!omit) {
    selection.options = objectOptions
      ? { reasoningEffort: effort }
      : [{ id: "reasoningEffort", value: effort }];
  }
  const project = await tool("conn_project_create", { title: "Proof", workspaceRoot: options.cwd });
  const { threadId, runId } = await tool("conn_thread_launch", {
    projectId: project.id, title: "Proof", message: "Return the synthetic result.",
    modelSelection: selection, runtimeMode: "approval-required", interactionMode: "default",
    workspaceStrategy: { type: "root" },
  });
  const result = await tool("conn_thread_wait", { threadId, runId, timeoutMs: 20000 });
  await mcp.close();
  assert.equal(result.status, "completed", "Station run");
  return threadId;
}

async function checkCompletion(state, threadId) {
  const { DatabaseSync } = await import("node:sqlite");
  const db = new DatabaseSync(join(state, "engine.sqlite"), { readOnly: true });
  try {
    const events = db.prepare("SELECT type, event FROM events WHERE thread_id = ? AND streaming = 0").all(threadId)
      .map(({ type, event }) => ({ ...JSON.parse(event).payload, type }));
    assert.deepEqual(events.filter((e) => e.type === "message.updated" && e.role === "assistant")
      .map((e) => e.text), [answer], "one synthetic assistant answer");
    for (const type of ["provider-turn.updated", "run.updated"]) {
      assert.equal(events.filter((e) => e.type === type && e.status === "completed").length, 1, type);
    }
  } finally {
    db.close();
  }
}

async function scenario(pkg, other, phase, stationHash) {
  const dir = fs.mkdtempSync(join(root, "scenario-"));
  const env = profile(dir);
  const state = join(dir, "state");
  const options = { env, cwd: join(dir, "project") };
  for (const path of [env.CODEX_HOME, state, options.cwd]) fs.mkdirSync(path);
  run("git", ["init", "-q", "-b", "main"], options);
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
      const child = await childIdentity(server.pid);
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
      proof: { driver: "codex", config: { binaryPath: pkg.path, homePath: env.CODEX_HOME },
        environment: [{ name: "PROOF_KEY", value: "dummy" }] },
    },
  }));
  server = spawn(station, ["serve", "--state-dir", state, "--host", host, "--port", String(port), "--no-browser"],
    { ...options, stdio: "ignore" });
  const exited = once(server, "exit");
  let threadId;
  try {
    assert.equal(await sha256(`/proc/${server.pid}/exe`), stationHash, "Station binary changed");
    threadId = await launch(`http://${host}:${port}`, options, state, phase === "omitted");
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
  await checkCompletion(state, threadId);
  assert.equal(request.model, model, "model");
  const observed = ["none", "minimal", "low", "medium", "high", "xhigh"].includes(request.effort)
    ? request.effort : "missing or unknown";
  const checkEffort = () => assert.equal(request.effort, effort, `reasoning effort expected ${effort}, observed ${observed}`);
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
    `request=1 model=${request.model} expected=${effort} observed=${observed}`,
    `assertion=${assertion} answer=1 provider-completion=1 run-completion=1`);
  return assertion;
}

async function main() {
  assert.equal(process.platform, "linux");
  assert.equal(process.arch, "x64");
  assert.equal(process.pid, 1, "start in a private PID namespace");
  assert.notEqual(process.getuid(), 0, "drop privileges first");
  assert.deepEqual(Object.keys(networkInterfaces()), ["lo"], "isolate network first");
  assert.ok(!fs.existsSync("/etc/codex") || !fs.readdirSync("/etc/codex").length, "mask /etc/codex first");
  assert.notEqual(args[1], args[4], "need distinct releases");
  const control = await unpack("control", args.slice(1, 4));
  const candidate = await unpack("candidate", args.slice(4));
  assert.notEqual(control.digest, candidate.digest, "need distinct executables");
  const stationHash = await sha256(station);
  console.log(`Station ${station} sha256=${stationHash}`);
  const phases = objectOptions ? ["object-options"] : ["selected", "omitted", "restored"];
  const mismatches = [];
  for (const pkg of [control, candidate]) {
    for (const phase of phases) {
      const deadline = setTimeout(() => {
        console.error(`Proof incomplete, timeout on ${pkg.version} ${phase}`);
        process.exit(2);
      }, 45000);
      const result = await scenario(pkg, pkg === control ? candidate : control, phase, stationHash);
      clearTimeout(deadline);
      if (result === "mismatch") mismatches.push(`${pkg.version} ${phase}`);
    }
  }
  if (mismatches.length) {
    console.error(`Effort mismatches (${mismatches.length}) ${mismatches.join(", ")}`);
    process.exitCode = 1;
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
