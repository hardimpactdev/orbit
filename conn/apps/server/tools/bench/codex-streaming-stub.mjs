#!/usr/bin/env node
// Deterministic Codex app-server stub for end-to-end streaming latency proofs.
// Logs exact monotonic nanosecond timestamps (process.hrtime.bigint) to CONN_BENCH_EVENTS_LOG
// for prompt receipt and every emitted text delta so the benchmark measures true server+wire
// overhead on the same host clock without subtracting unrelated timestamps.
import { appendFileSync } from "node:fs";
import { randomUUID } from "node:crypto";
import * as readline from "node:readline";

if (process.argv.includes("--version")) {
  process.stdout.write("codex-cli 0.156.1\n");
  process.exit(0);
}

if (!process.argv.includes("app-server")) {
  // Health / login / probe fallback
  process.stdout.write("{}\n");
  process.exit(0);
}

const logPath = process.env.CONN_BENCH_EVENTS_LOG;
const tokenIntervalMs = Number(process.env.CONN_BENCH_TOKEN_INTERVAL_MS ?? 25);

function logEvent(record) {
  if (!logPath) return;
  appendFileSync(logPath, JSON.stringify({ ...record, ns: process.hrtime.bigint().toString() }) + "\n");
}

function send(frame) {
  process.stdout.write(JSON.stringify(frame) + "\n");
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

// 40 realistic tokens including a 24-token continuous fenced code block with NO blank lines
// (exercises the exact AssistantStreaming 400-800 ms paragraph-boundary hold).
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

let turnCounter = 0;
let activeCwd = "/tmp";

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
    send({
      id,
      result: {
        userAgent: "conn-bench/0.156.1",
        codexHome: process.env.HOME ?? "/tmp",
        platformFamily: "unix",
        platformOs: process.platform,
      },
    });
    return;
  }
  if (method === "initialized") return;

  if (method === "config/read") {
    send({ id, result: { config: {}, origins: {} } });
    return;
  }

  if (method === "thread/name/set") {
    send({ id, result: {} });
    return;
  }

  if (method === "thread/start" || method === "thread/resume") {
    activeCwd = params?.cwd ?? activeCwd;
    const threadId = params?.threadId ?? randomUUID();
    const nowSec = Math.floor(Date.now() / 1000);
    const thread = {
      id: threadId,
      environments: [{ environmentId: "local", cwd: activeCwd, runtimeWorkspaceRoots: [activeCwd] }],
      extra: null,
      sessionId: threadId,
      forkedFromId: null,
      parentThreadId: null,
      preview: "",
      ephemeral: false,
      section: null,
      sectionEnteredAt: null,
      projectId: null,
      historyMode: "paginated",
      modelProvider: "openai",
      model: params?.model ?? "gpt-6-luna",
      reasoningEffort: null,
      createdAt: nowSec,
      updatedAt: nowSec,
      recencyAt: nowSec,
      status: { type: "idle" },
      path: `/tmp/rollout-${threadId}.jsonl`,
      cwd: activeCwd,
      cliVersion: "0.156.1",
      originator: "t3code_desktop",
      source: "vscode",
      canAcceptDirectInput: true,
      threadSource: null,
      agentNickname: null,
      agentRole: null,
      gitInfo: null,
      name: null,
      daybreakEnabled: null,
      turns: [],
    };
    send({
      id,
      result: {
        thread,
        model: params?.model ?? "gpt-6-luna",
        modelProvider: "openai",
        serviceTier: null,
        disabledPluginIds: [],
        cwd: activeCwd,
        runtimeWorkspaceRoots: [activeCwd],
        instructionSources: [],
        approvalPolicy: "never",
        approvalsReviewer: "user",
        sandbox: { type: "dangerFullAccess" },
        activePermissionProfile: { id: ":workspace", extends: null },
        reasoningEffort: null,
        multiAgentMode: "explicitRequestOnly",
      },
    });
    if (method === "thread/start") {
      send({ method: "thread/started", params: { thread }, emittedAtMs: Date.now() });
    }
    return;
  }

  if (method === "turn/start") {
    turnCounter += 1;
    const turnIndex = turnCounter;
    const threadId = params.threadId;
    const turnId = `turn_${turnIndex}_${randomUUID().slice(0, 8)}`;
    const userItemId = `user_${turnIndex}_${randomUUID().slice(0, 8)}`;
    const msgItemId = `msg_${turnIndex}_${randomUUID().slice(0, 8)}`;
    const promptText = params?.input?.[0]?.text ?? "";
    logEvent({ kind: "prompt_received", turnIndex, threadId, turnId, promptText });

    const nowSec = Math.floor(Date.now() / 1000);
    send({
      id,
      result: {
        turn: {
          id: turnId,
          items: [],
          itemsView: "notLoaded",
          status: "inProgress",
          error: null,
          startedAt: nowSec,
          completedAt: null,
          durationMs: null,
        },
      },
    });

    (async () => {
      const now = Date.now();
      send({
        method: "thread/status/changed",
        params: { threadId, status: { type: "active", activeFlags: [] } },
        emittedAtMs: now,
      });
      send({
        method: "turn/started",
        params: {
          threadId,
          turn: {
            id: turnId,
            items: [],
            itemsView: "notLoaded",
            status: "inProgress",
            error: null,
            startedAt: nowSec,
            completedAt: null,
            durationMs: null,
          },
        },
        emittedAtMs: now,
      });
      send({
        method: "item/started",
        params: {
          threadId,
          turnId,
          item: {
            type: "userMessage",
            id: userItemId,
            clientId: null,
            content: [{ type: "text", text: promptText, text_elements: [] }],
          },
          startedAtMs: now,
        },
        emittedAtMs: now,
      });
      send({
        method: "item/completed",
        params: {
          threadId,
          turnId,
          item: {
            type: "userMessage",
            id: userItemId,
            clientId: null,
            content: [{ type: "text", text: promptText, text_elements: [] }],
          },
          completedAtMs: now,
        },
        emittedAtMs: now,
      });
      send({
        method: "item/started",
        params: {
          threadId,
          turnId,
          item: {
            type: "agentMessage",
            id: msgItemId,
            text: "",
            phase: "final_answer",
            memoryCitation: null,
            delivery: null,
            questions: null,
          },
          startedAtMs: Date.now(),
        },
        emittedAtMs: Date.now(),
      });

      let fullText = "";
      for (let i = 0; i < TOKENS.length; i++) {
        const delta = TOKENS[i];
        fullText += delta;
        logEvent({
          kind: "token_emitted",
          turnIndex,
          tokenIndex: i,
          byteLen: Buffer.byteLength(fullText, "utf8"),
          delta,
        });
        send({
          method: "item/agentMessage/delta",
          params: { threadId, turnId, itemId: msgItemId, delta },
          emittedAtMs: Date.now(),
        });
        await sleep(tokenIntervalMs);
      }

      const endMs = Date.now();
      send({
        method: "item/completed",
        params: {
          threadId,
          turnId,
          item: {
            type: "agentMessage",
            id: msgItemId,
            text: fullText,
            phase: "final_answer",
            memoryCitation: null,
            delivery: null,
            questions: null,
          },
          completedAtMs: endMs,
        },
        emittedAtMs: endMs,
      });
      send({
        method: "thread/status/changed",
        params: { threadId, status: { type: "idle" } },
        emittedAtMs: endMs,
      });
      send({
        method: "turn/completed",
        params: {
          threadId,
          turn: {
            id: turnId,
            items: [
              {
                type: "agentMessage",
                id: msgItemId,
                text: fullText,
                phase: "final_answer",
                memoryCitation: null,
                delivery: null,
                questions: null,
              },
            ],
            itemsView: "summary",
            status: "completed",
            error: null,
            startedAt: nowSec,
            completedAt: Math.floor(endMs / 1000),
            durationMs: endMs - now,
          },
        },
        emittedAtMs: endMs,
      });
      logEvent({ kind: "turn_completed", turnIndex, byteLen: Buffer.byteLength(fullText, "utf8") });
    })();
    return;
  }

  if (id !== undefined) {
    send({ id, result: {} });
  }
});
