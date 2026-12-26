// Runs a built Conn Server against the installed Codex, Claude Code and Grok (ACP) CLIs and prints
// what each was told about its client and what it did with that: a live check, so by hand only.
//
//   node tools/upkeep/client-identity.mjs --server target/debug/conn-server
//
// It uses one short turn per CLI on the account the environment signs in. Home and state are
// temporary, so the first start finds no model cache and the second finds what the first left. A
// shim in front of each CLI records the client name it receives and nothing else: no prompt, token
// or address is kept or printed. It exits 1 when a CLI refuses the name, lists no model, does not
// finish its turn, or keeps a model cache per client name.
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
  { provider: "codex", cli: "codex", model: "gpt-6.3-astra", expected: { env: "Conn", initialize: "Conn" } },
  { provider: "claudeAgent", cli: "claude", model: "claude-opus-5-6", expected: { env: "conn" } },
  { provider: "grok", cli: "grok", model: "gpt-6.3-astra", expected: { initialize: "conn" } },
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
const child = spawn(${JSON.stringify(which(cli))}, process.argv.slice(2), { stdio: ["pipe", "inherit", "inherit"] });
const note = (kind, name) => name && fs.appendFileSync(${JSON.stringify(seen)}, kind + " " + name + "\\n");
note("env", process.env[${JSON.stringify(IDENTITY_ENV[cli] ?? "")}]);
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
async function catalog() {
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
      socket.send(JSON.stringify({ _tag: "Request", id: "1", tag: "server.refreshProviders", payload: { refreshModels: true }, headers: [] }));
    socket.onmessage = (event) => {
      for (const message of [JSON.parse(event.data)].flat()) {
        if (message._tag === "Exit") (clearTimeout(late), resolve(message.exit.value));
      }
    };
  });
  socket.close();
  return new Map((answer.providers ?? answer).map((entry) => [entry.instanceId, entry]));
}

/** Model cache files the CLIs keep in the temporary home, by name and content. */
function caches() {
  return fs
    .readdirSync(at("home"), { recursive: true })
    .filter((file) => /model[^/]*cache[^/]*$|cache[^/]*model[^/]*$/i.test(file) && fs.statSync(at("home", file)).isFile())
    .sort();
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
    return { listed, turns, caches: caches() };
  });
  const warm = await serve(async () => ({ listed: await catalog(), caches: caches() }));
  CLIS.forEach(({ provider, cli, expected }, i) => {
    const models = (from) => (from.listed.get(provider)?.models ?? []).map((model) => model.slug);
    const received = {};
    for (const line of fs.readFileSync(at("seen", cli), "utf8").trim().split("\n")) {
      const [kind, ...name] = line.split(" ");
      (received[kind] ??= new Set()).add(name.join(" "));
    }
    // Conn's own probes and text generation name themselves `conn-…`.
    const names = Object.fromEntries(Object.entries(received).map(([kind, set]) => [kind, [...set]]));
    const turn = cold.turns[i];
    const identityOk =
      Object.entries(expected).every(([kind, name]) => names[kind]?.includes(name)) &&
      !JSON.stringify(names).toLowerCase().includes("t3");
    report.push({
      cli,
      version: cold.listed.get(provider)?.version ?? null,
      received: names,
      turn: turn.code === 0 && JSON.parse(turn.out).status === "completed" ? "completed" : "failed",
      models: models(cold),
      sameModelsWarm: JSON.stringify(models(cold)) === JSON.stringify(models(warm)),
      identityOk,
    });
  });
  const partitioned = [...cold.caches, ...warm.caches].filter((file) => /conn|t3/i.test(path.basename(file)));
  const passed =
    partitioned.length === 0 &&
    report.every((r) => r.identityOk && r.version && r.turn === "completed" && r.models.length > 0 && r.sameModelsWarm);
  const git = (...args) => execFileSync("git", args, { cwd: path.dirname(server), encoding: "utf8" }).trim();
  console.log(
    JSON.stringify(
      {
        commit: git("rev-parse", "HEAD"),
        cleanCheckout: git("status", "--porcelain") === "",
        serverSha256: createHash("sha256").update(fs.readFileSync(server)).digest("hex"),
        passed,
        modelCaches: { cold: cold.caches, warm: warm.caches, perClientName: partitioned },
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
