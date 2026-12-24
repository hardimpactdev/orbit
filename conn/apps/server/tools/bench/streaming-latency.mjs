#!/usr/bin/env node
// Repeatable end-to-end latency proof benchmark for Conn Server.
// Measures on a single host monotonic clock (process.hrtime.bigint):
//   1. Unary RPC + WS stream delivery latency (thread.visit -> subscribeThread + subscribeShell)
//   2. Cold turn 1 & warm turn 2..N send-to-provider latency (WS dispatch -> stub receives turn/start)
//   3. Token-by-token streaming latency (stub stdout emit -> WS client sees byte offset)
//      across 40 tokens including a continuous 24-token fenced Rust code block
//   4. Max visual freeze gap between visible updates while streaming
//   5. Simultaneous Legacy vs Live-Preview subscriber parity & wire byte efficiency
//   6. Server RSS before & after load
//
// Usage: node tools/bench/streaming-latency.mjs <path-to-conn-server-binary> [turns=5]
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeURL from "node:url";
import { randomUUID } from "node:crypto";
import { storeModelCatalog } from "../model-catalog.mjs";
import { gitEnv, sealedEnv } from "../sealed-env.mjs";
import { sessionToken } from "./workload.mjs";

const here = NodePath.dirname(NodeURL.fileURLToPath(import.meta.url));
const binary = NodePath.resolve(process.argv[2] ?? "");
const turnCount = Number(process.argv[3] ?? 5);
if (!NodeFS.existsSync(binary)) {
  throw new Error("usage: node tools/bench/streaming-latency.mjs <conn-server-binary> [turns=5]");
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const nsToMs = (ns) => Number(ns) / 1e6;
const quantile = (sorted, p) => {
  if (sorted.length === 0) return null;
  const idx = Math.min(sorted.length - 1, Math.max(0, Math.ceil(sorted.length * p) - 1));
  return Number(sorted[idx].toFixed(2));
};
const stats = (arr) => {
  const s = [...arr].sort((a, b) => a - b);
  return {
    count: s.length,
    p50Ms: quantile(s, 0.5),
    p95Ms: quantile(s, 0.95),
    maxMs: s.length ? Number(s[s.length - 1].toFixed(2)) : null,
  };
};

function rssMiB(pid) {
  try {
    const kb = Number(
      NodeChildProcess.execFileSync("ps", ["-o", "rss=", "-p", String(pid)], { encoding: "utf8" }).trim(),
    );
    return Number((kb / 1024).toFixed(2));
  } catch {
    return null;
  }
}

const port = await new Promise((resolve) => {
  const probe = NodeNet.createServer();
  probe.listen(0, "127.0.0.1", () => {
    const { port } = probe.address();
    probe.close(() => resolve(port));
  });
});

const root = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "conn-latency-proof-"));
const home = NodePath.join(root, ".t3");
const state = NodePath.join(home, "userdata");
const workspace = NodePath.join(root, "workspace");
const eventsLog = NodePath.join(root, "stub-events.ndjson");
const binDir = NodePath.join(root, "bin");
const origin = `http://127.0.0.1:${port}`;

NodeFS.mkdirSync(state, { recursive: true });
storeModelCatalog(state, "codex", "gpt-6-luna");
NodeFS.mkdirSync(workspace, { recursive: true });
NodeFS.mkdirSync(binDir, { recursive: true });
const stubSrc = NodePath.resolve(here, "codex-streaming-stub.mjs");
NodeFS.chmodSync(stubSrc, 0o755);
NodeFS.symlinkSync(stubSrc, NodePath.join(binDir, "codex"));

NodeChildProcess.execFileSync("git", ["init", "-q", "-b", "main"], { cwd: workspace, env: gitEnv() });
NodeFS.writeFileSync(NodePath.join(workspace, "README.md"), "# benchmark\n");
NodeChildProcess.execFileSync("git", ["add", "."], { cwd: workspace, env: gitEnv() });
NodeChildProcess.execFileSync(
  "git",
  ["-c", "user.name=bench", "-c", "user.email=bench@local", "-c", "commit.gpgsign=false", "commit", "-qm", "init"],
  { cwd: workspace, env: gitEnv() },
);

const env = {
  ...sealedEnv(root),
  T3CODE_HOME: home,
  DISABLE_AUTOUPDATER: "1",
  PATH: `${binDir}:${sealedEnv(root).PATH}`,
  CONN_BENCH_EVENTS_LOG: eventsLog,
  CONN_BENCH_TOKEN_INTERVAL_MS: process.env.CONN_BENCH_TOKEN_INTERVAL_MS ?? "25",
  ...(process.env.CONN_DIRTY_WATCH !== undefined
    ? { CONN_DIRTY_WATCH: process.env.CONN_DIRTY_WATCH }
    : {}),
  ...(process.env.CONN_WARM_POOL !== undefined
    ? { CONN_WARM_POOL: process.env.CONN_WARM_POOL }
    : {}),
};
delete env.T3CODE_PORT;
delete env.T3CODE_HOST;

const server = NodeChildProcess.spawn(
  binary,
  ["serve", "--state-dir", state, "--host", "127.0.0.1", "--port", String(port), "--no-browser"],
  { env, cwd: root, stdio: ["ignore", "pipe", "pipe"] },
);
let serverOutput = "";
server.stdout.on("data", (d) => (serverOutput += d));
server.stderr.on("data", (d) => (serverOutput += d));

class RpcSocket {
  constructor(url) {
    this.ws = new WebSocket(url);
    this.nextId = 0;
    this.pending = new Map();
    this.listeners = new Map();
    this.ready = new Promise((resolve, reject) => {
      this.ws.addEventListener("open", resolve, { once: true });
      this.ws.addEventListener("error", reject, { once: true });
    });
    this.ws.addEventListener("message", (ev) => {
      const rxNs = process.hrtime.bigint();
      const rawBytes = Buffer.byteLength(typeof ev.data === "string" ? ev.data : "", "utf8");
      const parsed = JSON.parse(ev.data);
      for (const frame of Array.isArray(parsed) ? parsed : [parsed]) {
        if (frame._tag === "Exit") {
          const entry = this.pending.get(String(frame.requestId));
          if (entry) {
            this.pending.delete(String(frame.requestId));
            entry(frame.exit, rxNs);
          }
        } else if (frame._tag === "Chunk") {
          this.ws.send(JSON.stringify({ _tag: "Ack", requestId: frame.requestId }));
          const fn = this.listeners.get(String(frame.requestId));
          if (fn) fn(frame.values, rxNs, rawBytes);
        }
      }
    });
  }

  rpc(tag, payload) {
    const id = String(++this.nextId);
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error(`RPC timeout: ${tag}`));
      }, 30_000);
      this.pending.set(id, (exit, rxNs) => {
        clearTimeout(timer);
        if (exit._tag !== "Success") {
          reject(new Error(`RPC ${tag} failed: ${JSON.stringify(exit)}`));
        } else {
          resolve({ value: exit.value, rxNs });
        }
      });
      this.ws.send(JSON.stringify({ _tag: "Request", id, tag, payload, headers: [] }));
    });
  }

  subscribe(tag, payload, onValues) {
    const id = String(++this.nextId);
    this.listeners.set(id, onValues);
    this.ws.send(JSON.stringify({ _tag: "Request", id, tag, payload, headers: [] }));
    return id;
  }

  close() {
    this.ws.close();
  }
}

async function openWs(token) {
  const res = await fetch(`${origin}/api/auth/websocket-ticket/rpc`, {
    method: "POST",
    headers: { authorization: `Bearer ${token}` },
  });
  const { ticket } = await res.json();
  const sock = new RpcSocket(
    `ws://127.0.0.1:${port}/ws?wsTicket=${encodeURIComponent(ticket)}&orchestrationProtocol=2`,
  );
  await sock.ready;
  return sock;
}

let legacySock = null;
let fastSock = null;

try {
  let ready = false;
  for (let i = 0; i < 40 && !ready; i++) {
    ready = await fetch(`${origin}/.well-known/t3/environment`, { signal: AbortSignal.timeout(1000) })
      .then((r) => r.ok)
      .catch(() => false);
    if (!ready) await sleep(250);
  }
  if (!ready) throw new Error(`server failed to boot:\n${serverOutput}`);
  await sleep(500);

  const rssIdleBefore = rssMiB(server.pid);
  const token = sessionToken(binary, state, env, "Bench");

  legacySock = await openWs(token);
  fastSock = await openWs(token);

  // Register the workspace as the web client does, then find it in the initial snapshot.
  const realWorkspace = NodeFS.realpathSync(workspace);
  await fastSock.rpc("projects.mutate", {
    type: "project.create",
    commandId: randomUUID(),
    projectId: randomUUID(),
    title: "Bench",
    workspaceRoot: realWorkspace,
  });
  const threadId = `bench-thread-${randomUUID().slice(0, 8)}`;
  let visitWait = null;
  let shellVisitSeq = new Set();
  let resolveProject;
  const projectPromise = new Promise((r) => (resolveProject = r));

  fastSock.subscribe("orchestration.subscribeShell", {}, (values, rxNs) => {
    for (const item of values) {
      if (item.kind === "snapshot" && resolveProject) {
        const proj = item.snapshot?.projects?.find((p) => p.workspaceRoot === realWorkspace);
        if (proj) {
          const r = resolveProject;
          resolveProject = null;
          r(proj);
        }
      }
      if (visitWait && item.kind === "thread.updated" && item.thread?.id === threadId) {
        shellVisitSeq.add(item.sequence);
        if (visitWait.threadSeq !== null && shellVisitSeq.has(visitWait.threadSeq)) {
          visitWait.resolve(nsToMs(rxNs - visitWait.startNs));
          visitWait = null;
        }
      }
    }
  });

  const project = await projectPromise;

  // Create one thread to benchmark visit + streaming turns
  await fastSock.rpc("orchestration.dispatchCommand", {
    type: "thread.create",
    commandId: randomUUID(),
    threadId,
    projectId: project.id,
    title: "Latency Proof",
    modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
    runtimeMode: "full-access",
    interactionMode: "default",
    createdBy: "user",
    creationSource: "web",
    createdAt: new Date().toISOString(),
  });

  // Track both subscribers' visible state
  const makeTracker = (name) => ({
    name,
    livePreviewFrames: 0,
    durableAssistantFrames: 0,
    wireBytesThisTurn: 0,
    turnSamples: [],
    current: null,
    overlays: new Map(), // itemId -> { epoch, text }
    durableText: new Map(), // itemId -> text
    onTurnDone: null,
    resetTurn(turnIndex) {
      this.wireBytesThisTurn = 0;
      this.overlays.clear();
      this.current = {
        turnIndex,
        updateTimesNs: [],
        byteArrivals: [], // [{ byteLen, rxNs }]
        finalText: null,
        liveFrames: 0,
        durableFrames: 0,
        wireBytes: 0,
      };
    },
    recordVisible(text, rxNs, isLive, rawBytes) {
      if (!this.current) return;
      this.current.wireBytes += rawBytes;
      if (isLive) this.current.liveFrames += 1;
      else this.current.durableFrames += 1;
      const byteLen = Buffer.byteLength(text, "utf8");
      const prevLen = this.current.byteArrivals.at(-1)?.byteLen ?? 0;
      if (byteLen > prevLen) {
        this.current.updateTimesNs.push(rxNs);
        this.current.byteArrivals.push({ byteLen, rxNs });
      }
    },
  });

  const legacy = makeTracker("legacy");
  const fast = makeTracker("fast");

  const handleThreadValues = (tracker, values, rxNs, rawBytes) => {
    for (const item of values) {
      if (tracker === fast && visitWait && item.kind === "event" && item.event?.type === "thread.visit-recorded") {
        if (item.event.payload?.lastVisitedAt === visitWait.stamp) {
          visitWait.threadSeq = item.sequence;
          if (shellVisitSeq.has(item.sequence)) {
            visitWait.resolve(nsToMs(rxNs - visitWait.startNs));
            visitWait = null;
          }
        }
      }

      if (item.kind === "livePreview") {
        tracker.livePreviewFrames += 1;
        const id = item.itemId;
        if (item.action === "replace") {
          const text = item.text ?? "";
          tracker.overlays.set(id, { epoch: item.epoch, text });
          tracker.recordVisible(text, rxNs, true, rawBytes);
        } else if (item.action === "append") {
          const cur = tracker.overlays.get(id);
          if (cur && cur.epoch === item.epoch && Buffer.byteLength(cur.text, "utf8") === item.offset) {
            cur.text += item.delta ?? "";
            tracker.recordVisible(cur.text, rxNs, true, rawBytes);
          }
        } else if (item.action === "clear") {
          tracker.overlays.delete(id);
        }
        continue;
      }

      if (item.kind === "event" && item.event?.type === "turn-item.updated") {
        const p = item.event.payload;
        if (p?.type === "assistant_message") {
          tracker.durableAssistantFrames += 1;
          const text = p.text ?? "";
          tracker.durableText.set(p.id, text);
          if (p.streaming === false) {
            tracker.overlays.delete(p.id);
            tracker.recordVisible(text, rxNs, false, rawBytes);
            if (tracker.current) {
              tracker.current.finalText = text;
            }
          } else {
            // Only record durable streaming if overlay isn't already ahead
            const ov = tracker.overlays.get(p.id);
            if (!ov || !ov.text.startsWith(text)) {
              tracker.recordVisible(text, rxNs, false, rawBytes);
            }
          }
        }
      }

      if (item.kind === "event" && item.event?.type === "run.updated") {
        if (item.event.payload?.status === "completed" && tracker.onTurnDone) {
          const done = tracker.onTurnDone;
          tracker.onTurnDone = null;
          done();
        }
      }
    }
  };

  let legacySync, fastSync;
  const legacySynced = new Promise((r) => (legacySync = r));
  const fastSynced = new Promise((r) => (fastSync = r));

  legacySock.subscribe(
    "orchestration.subscribeThread",
    { threadId, requestCompletionMarker: true, acceptBoundedSnapshot: true },
    (values, rxNs, rawBytes) => {
      if (values.some((v) => v.kind === "synchronized")) legacySync();
      handleThreadValues(legacy, values, rxNs, rawBytes);
    },
  );
  fastSock.subscribe(
    "orchestration.subscribeThread",
    { threadId, requestCompletionMarker: true, acceptBoundedSnapshot: true, acceptLivePreviews: true },
    (values, rxNs, rawBytes) => {
      if (values.some((v) => v.kind === "synchronized")) fastSync();
      handleThreadValues(fast, values, rxNs, rawBytes);
    },
  );
  await Promise.all([legacySynced, fastSynced]);

  // --- Benchmark 1: 40x thread.visit RPC + delivery on both streams (TCP_NODELAY proof) ---
  const visitRpcMs = [];
  const visitDeliverMs = [];
  for (let i = 0; i < 40; i++) {
    const stamp = new Date(Date.now() + i).toISOString();
    shellVisitSeq = new Set();
    const startNs = process.hrtime.bigint();
    const delivered = new Promise((resolve, reject) => {
      const t = setTimeout(() => reject(new Error("visit delivery timeout")), 10_000);
      visitWait = {
        stamp,
        startNs,
        threadSeq: null,
        resolve: (ms) => {
          clearTimeout(t);
          resolve(ms);
        },
      };
    });
    const [{ rxNs }, deliverMs] = await Promise.all([
      fastSock.rpc("orchestration.dispatchCommand", {
        type: "thread.visit",
        commandId: randomUUID(),
        threadId,
        visitedAt: stamp,
        opened: true,
      }),
      delivered,
    ]);
    visitRpcMs.push(nsToMs(rxNs - startNs));
    visitDeliverMs.push(deliverMs);
  }

  // --- Benchmark 2: N streaming turns ---
  const sendTimestampsNs = new Map();
  for (let t = 1; t <= turnCount; t++) {
    legacy.resetTurn(t);
    fast.resetTurn(t);
    const legDone = new Promise((r) => (legacy.onTurnDone = r));
    const fastDone = new Promise((r) => (fast.onTurnDone = r));
    const sendNs = process.hrtime.bigint();
    sendTimestampsNs.set(t, sendNs);
    await fastSock.rpc("orchestration.dispatchCommand", {
      type: "message.dispatch",
      commandId: randomUUID(),
      threadId,
      messageId: randomUUID(),
      text: `Benchmark turn ${t}`,
      attachments: [],
      modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
      dispatchMode: { type: "start_immediately" },
      createdBy: "user",
      creationSource: "web",
    });
    await Promise.all([legDone, fastDone]);
    if (legacy.current.finalText !== fast.current.finalText || !fast.current.finalText) {
      throw new Error(`Final text mismatch on turn ${t}`);
    }
    legacy.turnSamples.push(legacy.current);
    fast.turnSamples.push(fast.current);
  }

  await sleep(300);
  const rssAfter = rssMiB(server.pid);

  // Parse stub monotonic timestamps
  const stubRecords = NodeFS.readFileSync(eventsLog, "utf8")
    .trimEnd()
    .split("\n")
    .map((l) => JSON.parse(l));

  const analyze = (tracker) => {
    const firstTokenMs = [];
    const allTokenMs = [];
    const maxFreezeGapsMs = [];
    let totalWireBytes = 0;
    let totalLiveFrames = 0;
    let totalDurableFrames = 0;

    for (const sample of tracker.turnSamples) {
      totalWireBytes += sample.wireBytes;
      totalLiveFrames += sample.liveFrames;
      totalDurableFrames += sample.durableFrames;
      const emitted = stubRecords.filter((r) => r.kind === "token_emitted" && r.turnIndex === sample.turnIndex);
      for (const tok of emitted) {
        const emitNs = BigInt(tok.ns);
        const arrival = sample.byteArrivals.find((a) => a.byteLen >= tok.byteLen);
        if (arrival) {
          const deltaMs = nsToMs(arrival.rxNs - emitNs);
          if (tok.tokenIndex === 0) firstTokenMs.push(deltaMs);
          allTokenMs.push(deltaMs);
        }
      }
      let maxGap = 0;
      for (let i = 1; i < sample.updateTimesNs.length; i++) {
        const gap = nsToMs(sample.updateTimesNs[i] - sample.updateTimesNs[i - 1]);
        if (gap > maxGap) maxGap = gap;
      }
      maxFreezeGapsMs.push(maxGap);
    }
    return {
      livePreviewFrames: tracker.livePreviewFrames,
      durableAssistantFrames: tracker.durableAssistantFrames,
      firstTokenMs: stats(firstTokenMs),
      perTokenLatencyMs: stats(allTokenMs),
      maxVisualFreezeGapMs: stats(maxFreezeGapsMs),
      avgWireBytesPerTurn: Math.round(totalWireBytes / tracker.turnSamples.length),
      avgLiveFramesPerTurn: Number((totalLiveFrames / tracker.turnSamples.length).toFixed(1)),
      avgDurableFramesPerTurn: Number((totalDurableFrames / tracker.turnSamples.length).toFixed(1)),
    };
  };

  const coldSendToPromptMs = [];
  const warmSendToPromptMs = [];
  for (const r of stubRecords.filter((r) => r.kind === "prompt_received")) {
    const sendNs = sendTimestampsNs.get(r.turnIndex);
    if (sendNs !== undefined) {
      const ms = nsToMs(BigInt(r.ns) - sendNs);
      if (r.turnIndex === 1) coldSendToPromptMs.push(ms);
      else warmSendToPromptMs.push(ms);
    }
  }

  if (legacy.livePreviewFrames !== 0) {
    throw new Error(`Legacy subscriber unexpectedly received ${legacy.livePreviewFrames} livePreview frames`);
  }

  const report = {
    turns: turnCount,
    rssIdleBeforeMiB: rssIdleBefore,
    rssAfterMiB: rssAfter,
    visitRpcMs: stats(visitRpcMs),
    visitDeliverBothStreamsMs: stats(visitDeliverMs),
    coldTurn1SendToPromptMs: stats(coldSendToPromptMs),
    warmTurnsSendToPromptMs: stats(warmSendToPromptMs),
    legacySubscriber: analyze(legacy),
    fastLaneSubscriber: analyze(fast),
    parityVerified: true,
  };
  console.log(JSON.stringify(report, null, 2));
} finally {
  legacySock?.close();
  fastSock?.close();
  server.kill("SIGTERM");
  await sleep(300);
  if (server.exitCode === null) server.kill("SIGKILL");
  NodeFS.rmSync(root, { recursive: true, force: true });
}
