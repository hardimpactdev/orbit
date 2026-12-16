#!/usr/bin/env node
// Deterministic Antigravity (agy) ACP CLI stub for end-to-end cold-resume and streaming proofs.
// Logs exact monotonic nanosecond timestamps (process.hrtime.bigint) to CONN_BENCH_EVENTS_LOG
// for session/new, session/resume, prompt receipt, and every emitted text chunk.
import { appendFileSync } from "node:fs";
import * as readline from "node:readline";

if (process.argv.includes("--version")) {
  process.stdout.write("1.5.26\n");
  process.exit(0);
}

if (!process.argv.includes("acp")) {
  process.stdout.write("{}\n");
  process.exit(0);
}

const logPath = process.env.CONN_BENCH_EVENTS_LOG;
const tokenIntervalMs = Number(process.env.CONN_BENCH_TOKEN_INTERVAL_MS ?? 25);
const initDelayMs = Number(process.env.CONN_BENCH_INIT_DELAY_MS ?? 0);
const sessionNewDelayMs = Number(process.env.CONN_BENCH_SESSION_NEW_MS ?? 150);
const sessionResumeDelayMs = Number(process.env.CONN_BENCH_SESSION_RESUME_MS ?? 40);

function logEvent(record) {
  if (!logPath) return;
  appendFileSync(
    logPath,
    JSON.stringify({ ...record, pid: process.pid, ns: process.hrtime.bigint().toString() }) + "\n",
  );
}

function send(frame) {
  process.stdout.write(JSON.stringify({ jsonrpc: "2.0", ...frame }) + "\n");
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

const TOKENS = [
  "Here ",
  "is ",
  "the ",
  "fast ",
  "live ",
  "streaming ",
  "handler:\n\n",
  "```rust\n",
  "pub ",
  "struct ",
  "LivePreview ",
  "{\n",
  "    pub ",
  "item_id: ",
  "String,\n",
  "    pub ",
  "epoch: ",
  "u64,\n",
  "    pub ",
  "text: ",
  "String,\n",
  "}\n",
  "impl ",
  "LivePreview ",
  "{\n",
  "    pub ",
  "fn ",
  "append(&mut ",
  "self, ",
  "chunk: ",
  "&str) ",
  "{\n",
  "        self.text.push_str(chunk);\n",
  "    }\n",
  "}\n",
  "```\n\n",
  "All ",
  "tokens ",
  "delivered ",
  "cleanly.",
];

const CONFIG_OPTIONS = [
  {
    id: "model",
    name: "Model",
    category: "model",
    type: "select",
    currentValue: "gemini-4-neon",
    options: [
      { value: "gemini-4-neon", name: "Gemini 4 Neon" },
      { value: "gemini-3-flash", name: "Gemini 3 Flash" },
    ],
  },
];

let turnCounter = 0;
let sessionCounter = 0;

const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on("line", (line) => {
  const trimmed = line.trim();
  if (!trimmed) return;
  let req;
  try {
    req = JSON.parse(trimmed);
  } catch {
    return;
  }

  const { id, method, params } = req;

  if (method === "initialize") {
    logEvent({ kind: "initialize" });
    void (async () => {
      if (initDelayMs > 0) await sleep(initDelayMs);
      send({
        id,
        result: {
          protocolVersion: 2,
          agentInfo: { name: "antigravity", version: "1.5.26" },
          agentCapabilities: {
            loadSession: true,
            sessionCapabilities: { resume: {} },
          },
          authMethods: [{ id: "google", name: "Google", type: "agent" }],
        },
      });
    })();
    return;
  }

  if (method === "authenticate") {
    logEvent({ kind: "authenticate" });
    send({ id, result: {} });
    return;
  }

  if (method === "session/new") {
    sessionCounter += 1;
    const sessionId = `agy-native-${process.pid}-${sessionCounter}`;
    logEvent({ kind: "session_new", sessionId });
    void (async () => {
      if (sessionNewDelayMs > 0) await sleep(sessionNewDelayMs);
      send({
        id,
        result: {
          sessionId,
          configOptions: CONFIG_OPTIONS,
        },
      });
    })();
    return;
  }

  if (method === "session/resume" || method === "session/load") {
    const sessionId = params?.sessionId ?? "agy-resumed";
    logEvent({ kind: "session_resume", method, sessionId });
    void (async () => {
      if (sessionResumeDelayMs > 0) await sleep(sessionResumeDelayMs);
      send({
        id,
        result: {
          sessionId,
          configOptions: CONFIG_OPTIONS,
        },
      });
    })();
    return;
  }

  if (method === "session/set_config_option") {
    send({ id, result: { configOptions: CONFIG_OPTIONS } });
    return;
  }

  if (method === "session/prompt") {
    turnCounter += 1;
    const turnIndex = turnCounter;
    const sessionId = params?.sessionId ?? "agy-session";
    const messageId = `agy-msg-${process.pid}-${turnIndex}`;
    logEvent({ kind: "prompt_received", turnIndex, sessionId });
    void (async () => {
      let byteOffset = 0;
      for (let i = 0; i < TOKENS.length; i++) {
        const delta = TOKENS[i];
        byteOffset += Buffer.byteLength(delta, "utf8");
        logEvent({ kind: "token_emit", turnIndex, tokenIndex: i, byteOffset });
        send({
          method: "session/update",
          params: {
            sessionId,
            update: {
              sessionUpdate: "agent_message_chunk",
              messageId,
              content: { type: "text", text: delta },
            },
          },
        });
        if (i + 1 < TOKENS.length && tokenIntervalMs > 0) {
          await sleep(tokenIntervalMs);
        }
      }
      send({ id, result: { stopReason: "end_turn" } });
      logEvent({ kind: "turn_completed", turnIndex, sessionId });
    })();
    return;
  }

  if (method === "session/cancel") {
    if (id !== undefined) send({ id, result: {} });
    return;
  }

  if (id !== undefined) {
    send({ id, result: {} });
  }
});
