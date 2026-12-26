// Runs a built Conn Server against the installed Codex, Claude Code and Grok (ACP) CLIs and prints
// what each was told about its client and what it did with that: a live check, so by hand only.
//
//   node tools/upkeep/client-identity.mjs --server target/debug/conn-server
//
// It uses one short turn per CLI on the account the environment signs in. Home and state are
// temporary, so the first start finds no model cache and the second finds what the first left. A
// shim in front of each CLI records the client name it receives and how the CLI answers its first
// message, and nothing else: no prompt, token or address is kept or printed.
//
// Which model cache a CLI uses is read from what it wrote, by content: a file that names two of the
// models it lists. Codex keeps one, `models_cache.json`. Between the starts one model in it gets a
// marked name, and only a CLI that reads that very file can list the mark: Conn's must, and so must
// Codex under another client name, or the caches are apart. Claude Code and Grok keep none, so no
// name can have its own. A CLI that differs from this fails the check until someone looks at it.
//
// It exits 1 when a CLI refuses the name, lists no model, does not finish its turn, or keeps its
// model cache by client name.
import { execFileSync, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";

const flag = process.argv.indexOf("--server");
if (flag < 0 || !process.argv[flag + 1]) {
  console.error("Usage: client-identity.mjs --server <conn-server>");
  process.exit(2);
}
const server = path.resolve(process.argv[flag + 1]);
const CLIS = [
  { provider: "codex", cli: "codex", model: "gpt-6.3-astra", expected: { env: "Conn", initialize: "Conn" }, folders: [".codex"], cache: ".codex/models_cache.json" },
  { provider: "claudeAgent", cli: "claude", model: "claude-opus-5-6", expected: { env: "conn" }, folders: [".claude", ".claude.json"], cache: null },
  { provider: "grok", cli: "grok", model: "gpt-6.3-astra", expected: { initialize: "conn" }, folders: [".grok"], cache: null },
];
const IDENTITY_ENV = { codex: "CODEX_INTERNAL_ORIGINATOR_OVERRIDE", claude: "CLAUDE_CODE_ENTRYPOINT" };

const root = fs.mkdtempSync(path.join(os.tmpdir(), "conn-client-identity-"));
const at = (...parts) => path.join(root, ...parts);
for (const dir of ["home", "base/userdata", "repo", "bin", "seen"]) fs.mkdirSync(at(dir), { recursive: true });
execFileSync("git", ["init", "-q", "-b", "main", at("repo")]);

// The names a parent Conn or Claude session sets would hide what this server sets itself.
const env = { ...process.env, HOME: at("home"), CONN_QUIC: "0", CONN_SDK_HOST: process.env.CONN_SDK_HOST };
for (const name of Object.keys(env)) {
  if (/^(CONN_(?!QUIC|SDK_HOST)|CLAUDE_CODE_|CLAUDECODE|CODEX_)/.test(name)) delete env[name];
}
const which = (cli) => execFileSync("which", [cli], { encoding: "utf8" }).trim();
const providers = {};
for (const { provider, cli } of CLIS) {
  const seen = at("seen", cli);
  // The first line of an app server or ACP agent is `initialize`, which names the client.
  fs.writeFileSync(
    at("bin", cli),
    `#!/usr/bin/env node
const { spawn } = require("node:child_process"), fs = require("node:fs");
const child = spawn(${JSON.stringify(which(cli))}, process.argv.slice(2), { stdio: ["pipe", "pipe", "inherit"] });
const note = (kind, name) => name && fs.appendFileSync(${JSON.stringify(seen)}, kind + " " + name + "\\n");
note("env", process.env[${JSON.stringify(IDENTITY_ENV[cli] ?? "")}]);
let answer = "";
child.stdout.on("data", (chunk) => {
  process.stdout.write(chunk);
  if (answer === null) return;
  answer += chunk;
  const lines = answer.split("\\n");
  for (const line of lines.slice(0, -1)) {
    let message;
    try { message = JSON.parse(line); } catch { continue; }
    if (message.type === "control_response") note("answered", "control " + message.response?.subtype);
    else if (message.id !== undefined && !message.method)
      note("answered", message.error ? "error" : message.result?.userAgent?.split("/")[0] ?? "protocol " + message.result?.protocolVersion);
    else continue;
    answer = null;
    return;
  }
  answer = lines.at(-1);
});
let head = "";
process.stdin.on("data", (chunk) => {
  if (head !== null) {
    head += chunk;
    if (head.includes("\\n")) {
      try { note("initialize", JSON.parse(head.split("\\n")[0]).params?.clientInfo?.name); } catch {}
      head = null;
    }
  }
  child.stdin.write(chunk);
});
process.stdin.on("end", () => child.stdin.end());
child.stdin.on("error", () => {});
for (const signal of ["SIGTERM", "SIGINT"]) process.on(signal, () => child.kill(signal));
child.on("exit", (code, signal) => process.exit(signal ? 1 : code));
`,
    { mode: 0o755 },
  );
  providers[provider] = { enabled: true, binaryPath: at("bin", cli) };
}
fs.writeFileSync(at("base/userdata/settings.json"), JSON.stringify({ providers }), { mode: 0o600 });

const port = await new Promise((resolve) => {
  const probe = net.createServer().listen(0, "127.0.0.1", () => {
    const { port } = probe.address();
    probe.close(() => resolve(port));
  });
});
const origin = `http://127.0.0.1:${port}`;
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const run = (...args) =>
  new Promise((resolve) => {
    const child = spawn(server, [...args, "--base-dir", at("base")], { env, stdio: ["ignore", "pipe", "ignore"] });
    let out = "";
    child.stdout.on("data", (chunk) => (out += chunk));
    const late = setTimeout(() => child.kill(), 120_000);
    child.on("exit", (code) => (clearTimeout(late), resolve({ code, out })));
  });

async function serve(work) {
  const child = spawn(
    server,
    ["serve", "--host", "127.0.0.1", "--port", String(port), "--base-dir", at("base"), "--no-browser"],
    { env, stdio: "ignore" },
  );
  const ended = new Promise((resolve) => child.on("exit", resolve));
  try {
    for (let i = 0; !(await fetch(`${origin}/health`).then((r) => r.ok, () => false)); i++) {
      if (i > 100) throw new Error("the server did not start");
      await sleep(200);
    }
    return await work();
  } finally {
    child.kill();
    await ended;
  }
}

/** `server.refreshProviders`: each provider with its version and models. */
async function catalog(refreshModels = true) {
  const token = (await run("auth", "session", "issue", "--label", "identity", "--token-only")).out.trim();
  const headers = { authorization: `Bearer ${token}`, "content-type": "application/json" };
  await fetch(`${origin}/api/projects/mutate`, {
    method: "POST",
    headers,
    body: JSON.stringify({
      type: "project.create", commandId: "add", projectId: "project:identity", title: "Identity", workspaceRoot: at("repo"),
    }),
  });
  const { ticket } = await (await fetch(`${origin}/api/auth/websocket-ticket`, { method: "POST", headers })).json();
  const socket = new WebSocket(`ws://127.0.0.1:${port}/ws?orchestrationProtocol=2&wsTicket=${encodeURIComponent(ticket)}`);
  const answer = await new Promise((resolve, reject) => {
    const late = setTimeout(() => reject(new Error("the providers did not answer")), 90_000);
    socket.onopen = () =>
      socket.send(JSON.stringify({ _tag: "Request", id: "1", tag: "server.refreshProviders", payload: refreshModels ? { refreshModels } : {}, headers: [] }));
    socket.onmessage = (event) => {
      for (const message of [JSON.parse(event.data)].flat()) {
        if (message._tag === "Exit") (clearTimeout(late), resolve(message.exit.value));
      }
    };
  });
  socket.close();
  return new Map((answer.providers ?? answer).map((entry) => [entry.instanceId, entry]));
}

// What a CLI ships or writes as a record, not to read models from: manuals, skills, plugins and
// the program itself, then logs and transcripts.
const NOT_CACHES = /^(docs|bundled|runtime|skills|plugins|\.tmp|tmp|installed-plugins|logs|projects|sessions|agent-host\/(sessions|daemon-logs|data\.sqlite.*)|(logs|state|thread_history)_\d+\.sqlite.*)(\/|$)/;

/** The files of a CLI that name two of `models`, and how many files were looked at. */
function catalogs(folders, models) {
  const found = [];
  let read = 0;
  for (const folder of folders) {
    if (!fs.existsSync(at("home", folder))) continue;
    const whole = fs.statSync(at("home", folder)).isFile();
    for (const file of whole ? [""] : fs.readdirSync(at("home", folder), { recursive: true })) {
      const full = path.join(at("home", folder), file);
      if (NOT_CACHES.test(file) || !fs.lstatSync(full).isFile()) continue;
      read++;
      const text = fs.readFileSync(full, "latin1");
      if (models.filter((model) => text.includes(model)).length > 1) found.push(path.join(folder, file));
    }
  }
  return { read, found: found.sort() };
}

const MARK = " (marked by client-identity)";
/** Marks one listed model in Codex's cache, and answers its slug. */
function markCache(file, models) {
  const cache = JSON.parse(fs.readFileSync(file, "utf8"));
  const model = cache.models.find((entry) => models.includes(entry.slug));
  model.display_name += MARK;
  fs.writeFileSync(file, JSON.stringify(cache));
  return model.slug;
}

/** What Codex lists for a client of another name in the same home: the slugs that carry the mark. */
function markedForAnotherClient() {
  const child = spawn(which("codex"), ["app-server"], {
    env: { ...env, CODEX_INTERNAL_ORIGINATOR_OVERRIDE: "another-client" },
    stdio: ["pipe", "pipe", "ignore"],
  });
  const send = (message) => child.stdin.write(JSON.stringify(message) + "\n");
  return new Promise((resolve) => {
    let text = "";
    const late = setTimeout(() => (child.kill(), resolve([])), 30_000);
    child.stdout.on("data", (chunk) => {
      text += chunk;
      for (const line of text.split("\n").slice(0, -1)) {
        const message = JSON.parse(line);
        if (message.id !== 2) continue;
        clearTimeout(late);
        child.kill();
        resolve((message.result?.data ?? []).filter((m) => m.displayName?.endsWith(MARK)).map((m) => m.model ?? m.id));
        return;
      }
    });
    send({ id: 1, method: "initialize", params: { clientInfo: { name: "another-client", title: "Another", version: "0" } } });
    send({ method: "initialized" });
    send({ id: 2, method: "model/list", params: {} });
  });
}

const report = [];
try {
  const cold = await serve(async () => {
    const listed = await catalog();
    const turns = await Promise.all(
      CLIS.map(({ provider, model }) =>
        run("thread", "start", "--provider", provider, "--model", model, "--wait", "--json", at("repo"), "Reply with exactly: ok"),
      ),
    );
    return { listed, turns };
  });
  const entry = (from, provider) => from.listed.get(provider)?.models ?? [];
  const slugs = (from, provider) => entry(from, provider).map((model) => model.slug);
  const coldFiles = CLIS.map(({ provider, folders }) => catalogs(folders, slugs(cold, provider)));
  const codex = CLIS[0];
  const marked = markCache(at("home", codex.cache), slugs(cold, codex.provider));
  // Without `refreshModels`: what the CLI answers from its own cache.
  const warm = await serve(async () => ({ listed: await catalog(false) }));
  const elsewhere = await markedForAnotherClient();
  CLIS.forEach(({ provider, cli, expected, folders, cache }, i) => {
    const models = slugs(cold, provider);
    const received = {};
    for (const line of fs.readFileSync(at("seen", cli), "utf8").trim().split("\n")) {
      const [kind, ...name] = line.split(" ");
      (received[kind] ??= new Set()).add(name.join(" "));
    }
    // Conn's own probes and text generation name themselves `conn-…`.
    const { answered = [], ...names } = Object.fromEntries(
      Object.entries(received).map(([kind, set]) => [kind, [...set]]),
    );
    const turn = cold.turns[i];
    const after = catalogs(folders, models);
    const files = [...new Set([...coldFiles[i].found, ...after.found])];
    const modelCache = { filesRead: after.read, catalogFiles: files };
    let cacheOk = after.read > 0 && JSON.stringify(files) === JSON.stringify(cache ? [cache] : []);
    if (cache) {
      const seen = entry(warm, provider).filter((model) => JSON.stringify(model).includes(MARK)).map((model) => model.slug);
      Object.assign(modelCache, { markedModel: marked, listsMark: { conn: seen, "another-client": elsewhere } });
      cacheOk &&= seen.includes(marked) && elsewhere.includes(marked);
    }
    report.push({
      cli,
      version: cold.listed.get(provider)?.version ?? null,
      received: names,
      firstAnswer: answered,
      turn: turn.code === 0 && JSON.parse(turn.out).status === "completed" ? "completed" : "failed",
      models,
      sameModelsWarm: JSON.stringify(models) === JSON.stringify(slugs(warm, provider)),
      modelCache,
      identityOk:
        Object.entries(expected).every(([kind, name]) => names[kind]?.includes(name)) &&
        !JSON.stringify(names).toLowerCase().includes("t3") &&
        answered.length > 0 &&
        !answered.includes("error"),
      cacheOk,
    });
  });
  const passed = report.every(
    (r) => r.identityOk && r.cacheOk && r.version && r.turn === "completed" && r.models.length > 0 && r.sameModelsWarm,
  );
  const git = (...args) => execFileSync("git", args, { cwd: path.dirname(server), encoding: "utf8" }).trim();
  console.log(
    JSON.stringify(
      {
        commit: git("rev-parse", "HEAD"),
        cleanCheckout: git("status", "--porcelain") === "",
        // The same in every later commit that leaves the server's code as it is.
        cratesTree: git("rev-parse", "HEAD:conn/apps/server/crates"),
        serverSha256: createHash("sha256").update(fs.readFileSync(server)).digest("hex"),
        passed,
        clis: report,
      },
      null,
      1,
    ),
  );
  process.exitCode = passed ? 0 : 1;
} finally {
  fs.rmSync(root, { recursive: true, force: true });
}
