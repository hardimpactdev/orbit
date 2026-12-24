#!/usr/bin/env node
// Repeatable end-to-end Antigravity (ACP / `agy`) cold-resume & streaming proof benchmark.
// Measures on a single host monotonic clock (process.hrtime.bigint):
//   Phase 1 (New Thread, Server Boot #1):
//     - session/new count == 1, session/resume count == 0
//     - first-token latency, per-token p50/p95/max, max visual freeze gap, Live vs Legacy parity
//   Phase 2 (True Cold Resume across Server Restart, Server Boot #2 on same --state-dir):
//     - session/new count == 0 (lazy open skips wasted throwaway session/new!)
//     - session/resume count == 1
//     - cold-resume send -> session/prompt latency
//     - first-token latency, per-token p50/p95/max, max visual freeze gap, Live vs Legacy parity
//
// Usage: node tools/bench/acp-resume-latency.mjs <path-to-conn-server-binary>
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
if (!NodeFS.existsSync(binary)) {
  throw new Error("usage: node tools/bench/acp-resume-latency.mjs <conn-server-binary>");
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

async function findFreePort() {
  return await new Promise((resolve) => {
    const probe = NodeNet.createServer();
    probe.listen(0, "127.0.0.1", () => {
      const { port } = probe.address();
      probe.close(() => resolve(port));
    });
  });
}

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

function makeTracker(name) {
  return {
    name,
    overlays: new Map(),
    current: null,
    onTurnDone: null,
    resetTurn() {
      this.overlays.clear();
      this.current = {
        updateTimesNs: [],
        byteArrivals: [],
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
  };
}

function handleThreadValues(tracker, values, rxNs, rawBytes) {
  for (const item of values) {
    if (item.kind === "livePreview") {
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
        const text = p.text ?? "";
        if (p.streaming === false) {
          tracker.overlays.delete(p.id);
          tracker.recordVisible(text, rxNs, false, rawBytes);
          if (tracker.current) tracker.current.finalText = text;
        } else {
          const ov = tracker.overlays.get(p.id);
          if (!ov || !ov.text.startsWith(text)) {
            tracker.recordVisible(text, rxNs, false, rawBytes);
          }
        }
      }
    }

    if (item.kind === "event" && item.event?.type === "run.updated") {
      const status = item.event.payload?.status;
      if ((status === "completed" || status === "failed" || status === "interrupted") && tracker.onTurnDone) {
        const done = tracker.onTurnDone;
        tracker.onTurnDone = null;
        done(item.event.payload);
      }
    }
  }
}

function readStubEvents(eventsLog) {
  if (!NodeFS.existsSync(eventsLog)) return [];
  return NodeFS.readFileSync(eventsLog, "utf8")
    .trim()
    .split("\n")
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}

function summarizeTurn(stubEvents, sendNs, fast, legacy) {
  const promptEvt = stubEvents.find((e) => e.kind === "prompt_received");
  const tokenEmits = stubEvents.filter((e) => e.kind === "token_emit");
  const sessionNews = stubEvents.filter((e) => e.kind === "session_new");
  const sessionResumes = stubEvents.filter((e) => e.kind === "session_resume");

  const measure = (cur) => {
    const tokenLatencies = [];
    for (const emit of tokenEmits) {
      const emitNs = BigInt(emit.ns);
      const arrival = cur.byteArrivals.find((b) => b.byteLen >= emit.byteOffset);
      if (arrival) {
        tokenLatencies.push(Math.max(0, nsToMs(arrival.rxNs - emitNs)));
      }
    }
    let maxGapMs = 0;
    for (let i = 1; i < cur.updateTimesNs.length; i++) {
      const gap = nsToMs(cur.updateTimesNs[i] - cur.updateTimesNs[i - 1]);
      if (gap > maxGapMs) maxGapMs = gap;
    }
    return {
      firstTokenMs: tokenLatencies[0] != null ? Number(tokenLatencies[0].toFixed(2)) : null,
      tokenLatency: stats(tokenLatencies),
      maxFreezeGapMs: Number(maxGapMs.toFixed(2)),
      liveFrames: cur.liveFrames,
      durableFrames: cur.durableFrames,
      wireBytes: cur.wireBytes,
      finalText: cur.finalText,
    };
  };

  const fastMetrics = measure(fast.current);
  const legacyMetrics = measure(legacy.current);
  const parityOk =
    fastMetrics.finalText !== null &&
    fastMetrics.finalText === legacyMetrics.finalText &&
    legacyMetrics.liveFrames === 0;

  const initCount = stubEvents.filter((e) => e.kind === "initialize").length;
  return {
    sendToPromptMs: promptEvt ? Number(nsToMs(BigInt(promptEvt.ns) - sendNs).toFixed(2)) : null,
    initCount,
    sessionNewCount: sessionNews.length,
    sessionResumeCount: sessionResumes.length,
    parityOk,
    fast: {
      firstTokenMs: fastMetrics.firstTokenMs,
      tokenLatency: fastMetrics.tokenLatency,
      maxFreezeGapMs: fastMetrics.maxFreezeGapMs,
      liveFrames: fastMetrics.liveFrames,
      durableFrames: fastMetrics.durableFrames,
      wireBytes: fastMetrics.wireBytes,
    },
    legacy: {
      firstTokenMs: legacyMetrics.firstTokenMs,
      tokenLatency: legacyMetrics.tokenLatency,
      maxFreezeGapMs: legacyMetrics.maxFreezeGapMs,
      liveFrames: legacyMetrics.liveFrames,
      durableFrames: legacyMetrics.durableFrames,
      wireBytes: legacyMetrics.wireBytes,
    },
  };
}

const root = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "conn-acp-resume-proof-"));
const home = NodePath.join(root, ".t3");
const state = NodePath.join(home, "userdata");
const workspace = NodePath.join(root, "workspace");
const eventsLog = NodePath.join(root, "agy-events.ndjson");
const binDir = NodePath.join(root, "bin");

NodeFS.mkdirSync(state, { recursive: true });
storeModelCatalog(state, "antigravity", "gemini-4-neon");
NodeFS.writeFileSync(
  NodePath.join(state, "settings.json"),
  JSON.stringify(
    {
      providerInstances: {
        antigravity: {
          driver: "antigravity",
          enabled: true,
          config: {},
        },
      },
    },
    null,
    2,
  ) + "\n",
);
NodeFS.mkdirSync(workspace, { recursive: true });
NodeFS.mkdirSync(binDir, { recursive: true });
const stubSrc = NodePath.resolve(here, "agy-streaming-stub.mjs");
NodeFS.chmodSync(stubSrc, 0o755);
NodeFS.symlinkSync(stubSrc, NodePath.join(binDir, "agy"));

NodeChildProcess.execFileSync("git", ["init", "-q", "-b", "main"], { cwd: workspace, env: gitEnv() });
NodeFS.writeFileSync(NodePath.join(workspace, "README.md"), "# acp benchmark\n");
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
  CONN_BENCH_INIT_DELAY_MS: process.env.CONN_BENCH_INIT_DELAY_MS ?? "0",
  CONN_BENCH_SESSION_NEW_MS: process.env.CONN_BENCH_SESSION_NEW_MS ?? "150",
  CONN_BENCH_SESSION_RESUME_MS: process.env.CONN_BENCH_SESSION_RESUME_MS ?? "40",
  CONN_WARM_POOL: process.env.CONN_WARM_POOL ?? "1",
  ...(process.env.CONN_WARM_POOL_IDLE_MS
    ? { CONN_WARM_POOL_IDLE_MS: process.env.CONN_WARM_POOL_IDLE_MS }
    : {}),
};
delete env.T3CODE_PORT;
delete env.T3CODE_HOST;

const debug = (...args) => {
  if (process.env.CONN_BENCH_DEBUG) console.error("[bench]", ...args);
};

async function startServer() {
  const port = await findFreePort();
  const origin = `http://127.0.0.1:${port}`;
  const proc = NodeChildProcess.spawn(
    binary,
    ["serve", "--state-dir", state, "--host", "127.0.0.1", "--port", String(port), "--no-browser"],
    { env, cwd: root, stdio: ["ignore", "pipe", "pipe"] },
  );
  let output = "";
  proc.stdout.on("data", (d) => (output += d));
  proc.stderr.on("data", (d) => (output += d));

  let ready = false;
  for (let i = 0; i < 40 && !ready; i++) {
    ready = await fetch(`${origin}/.well-known/t3/environment`, { signal: AbortSignal.timeout(1000) })
      .then((r) => r.ok)
      .catch(() => false);
    if (!ready) await sleep(200);
  }
  if (!ready) throw new Error(`server failed to boot:\n${output}`);
  await sleep(300);

  return {
    proc,
    port,
    origin,
    getOutput: () => output,
    async stop() {
      if (proc.exitCode === null) {
        proc.kill("SIGTERM");
        await Promise.race([
          new Promise((resolve) => proc.once("exit", resolve)),
          sleep(5000).then(() => proc.kill("SIGKILL")),
        ]);
      }
    },
  };
}

async function openWs(origin, port, token) {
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

async function subscribePair(origin, port, token, threadId) {
  const fastSock = await openWs(origin, port, token);
  const legacySock = await openWs(origin, port, token);
  const fast = makeTracker("fast");
  const legacy = makeTracker("legacy");

  let fastSyncResolve, legacySyncResolve;
  const fastSynced = new Promise((r) => (fastSyncResolve = r));
  const legacySynced = new Promise((r) => (legacySyncResolve = r));

  fastSock.subscribe(
    "orchestration.subscribeThread",
    { threadId, requestCompletionMarker: true, acceptBoundedSnapshot: true, acceptLivePreviews: true },
    (values, rxNs, rawBytes) => {
      for (const item of values) {
        if (item.kind === "synchronized" && fastSyncResolve) {
          fastSyncResolve();
          fastSyncResolve = null;
        }
      }
      handleThreadValues(fast, values, rxNs, rawBytes);
    },
  );
  legacySock.subscribe(
    "orchestration.subscribeThread",
    { threadId, requestCompletionMarker: true, acceptBoundedSnapshot: true },
    (values, rxNs, rawBytes) => {
      for (const item of values) {
        if (item.kind === "synchronized" && legacySyncResolve) {
          legacySyncResolve();
          legacySyncResolve = null;
        }
      }
      handleThreadValues(legacy, values, rxNs, rawBytes);
    },
  );

  await Promise.all([fastSynced, legacySynced]);
  return { fastSock, legacySock, fast, legacy };
}

let activeServer = null;
let openSockets = [];

try {
  // ---- Server Boot #1: New Thread Turn 1 ----
  debug("booting server 1");
  activeServer = await startServer();
  debug("server 1 ready");
  debug("issuing a session");
  const token = sessionToken(binary, state, env, "ACP Bench");
  debug("session issued; opening shell ws");

  const shellSock = await openWs(activeServer.origin, activeServer.port, token);
  openSockets.push(shellSock);
  const realWorkspace = NodeFS.realpathSync(workspace);
  // Register the workspace as the web client does, then find it in the initial snapshot.
  await shellSock.rpc("projects.mutate", {
    type: "project.create",
    commandId: randomUUID(),
    projectId: randomUUID(),
    title: "ACP Bench",
    workspaceRoot: realWorkspace,
  });
  let resolveProject;
  const projectPromise = new Promise((r) => (resolveProject = r));
  shellSock.subscribe("orchestration.subscribeShell", {}, (values) => {
    for (const item of values) {
      if (item.kind === "snapshot" && resolveProject) {
        const proj = item.snapshot?.projects?.find((p) => p.workspaceRoot === realWorkspace);
        if (proj) {
          const r = resolveProject;
          resolveProject = null;
          r(proj);
        }
      }
    }
  });
  const project = await projectPromise;
  debug("got project", project.id);

  const threadId = `acp-bench-${randomUUID().slice(0, 8)}`;
  await shellSock.rpc("orchestration.dispatchCommand", {
    type: "thread.create",
    commandId: randomUUID(),
    threadId,
    projectId: project.id,
    title: "ACP Cold Resume Proof",
    modelSelection: { instanceId: "antigravity", model: "gemini-4-neon" },
    runtimeMode: "full-access",
    interactionMode: "default",
    createdBy: "user",
    creationSource: "web",
    createdAt: new Date().toISOString(),
  });

  const sub1 = await subscribePair(activeServer.origin, activeServer.port, token, threadId);
  debug("subscribed phase 1; starting turn 1");
  openSockets.push(sub1.fastSock, sub1.legacySock);

  const phase1StartCount = readStubEvents(eventsLog).length;
  sub1.fast.resetTurn();
  sub1.legacy.resetTurn();
  const phase1Done = Promise.all([
    new Promise((r) => (sub1.fast.onTurnDone = r)),
    new Promise((r) => (sub1.legacy.onTurnDone = r)),
  ]);
  const phase1SendNs = process.hrtime.bigint();
  await sub1.fastSock.rpc("orchestration.dispatchCommand", {
    type: "message.dispatch",
    commandId: randomUUID(),
    threadId,
    messageId: randomUUID(),
    text: "Turn 1 on new antigravity thread",
    attachments: [],
    modelSelection: { instanceId: "antigravity", model: "gemini-4-neon" },
    dispatchMode: { type: "start_immediately" },
    createdBy: "user",
    creationSource: "web",
  });
  const [p1FastRun, p1LegacyRun] = await Promise.race([
    phase1Done,
    sleep(20_000).then(() => {
      throw new Error(
        `Phase 1 timeout.\nStub events: ${JSON.stringify(readStubEvents(eventsLog))}\nServer:\n${activeServer.getOutput()}`,
      );
    }),
  ]);
  if (p1FastRun?.status !== "completed" || p1LegacyRun?.status !== "completed") {
    throw new Error(
      `Phase 1 did not complete: fast=${JSON.stringify(p1FastRun)} legacy=${JSON.stringify(p1LegacyRun)}\nStub events: ${JSON.stringify(readStubEvents(eventsLog))}\nServer:\n${activeServer.getOutput()}`,
    );
  }
  await sleep(100);
  const phase1Events = readStubEvents(eventsLog).slice(phase1StartCount);
  const phase1 = summarizeTurn(phase1Events, phase1SendNs, sub1.fast, sub1.legacy);
  debug("phase 1 done; stopping server 1");

  // Close all sockets and gracefully restart conn-server on the exact same --state-dir
  for (const s of openSockets) s.close();
  openSockets = [];
  await activeServer.stop();
  activeServer = null;
  debug("server 1 stopped; booting server 2");

  // ---- Server Boot #2: True Cold Resume Turn 2 ----
  activeServer = await startServer();
  debug("server 2 ready; subscribing phase 2");
  const sub2 = await subscribePair(activeServer.origin, activeServer.port, token, threadId);
  // Keep a shell stream open on Server #2 so presence-driven WarmPool sees a connected client.
  const shellSock2 = await openWs(activeServer.origin, activeServer.port, token);
  openSockets.push(shellSock2, sub2.fastSock, sub2.legacySock);
  let shell2Synced;
  const shell2Ready = new Promise((r) => (shell2Synced = r));
  shellSock2.subscribe(
    "orchestration.subscribeShell",
    { requestCompletionMarker: true },
    (values) => {
      if (values.some((v) => v.kind === "synchronized") && shell2Synced) {
        shell2Synced();
        shell2Synced = null;
      }
    },
  );
  await shell2Ready;
  // Re-subscribe fast thread AFTER shell presence is active so pre-warm triggers identically to desktop.
  const preSendWaitMs = Number(process.env.CONN_BENCH_PRE_SEND_WAIT_MS ?? 0);
  if (preSendWaitMs > 0) {
    const sub2Warm = await subscribePair(activeServer.origin, activeServer.port, token, threadId);
    openSockets.push(sub2Warm.fastSock, sub2Warm.legacySock);
    await sleep(preSendWaitMs);
  }
  debug("subscribed phase 2; starting turn 2");

  const phase2StartCount = readStubEvents(eventsLog).length;
  sub2.fast.resetTurn();
  sub2.legacy.resetTurn();
  const phase2Done = Promise.all([
    new Promise((r) => (sub2.fast.onTurnDone = r)),
    new Promise((r) => (sub2.legacy.onTurnDone = r)),
  ]);
  const phase2SendNs = process.hrtime.bigint();
  await sub2.fastSock.rpc("orchestration.dispatchCommand", {
    type: "message.dispatch",
    commandId: randomUUID(),
    threadId,
    messageId: randomUUID(),
    text: "Turn 2 after server restart (true cold resume)",
    attachments: [],
    modelSelection: { instanceId: "antigravity", model: "gemini-4-neon" },
    dispatchMode: { type: "start_immediately" },
    createdBy: "user",
    creationSource: "web",
  });
  const [p2FastRun, p2LegacyRun] = await Promise.race([
    phase2Done,
    sleep(20_000).then(() => {
      throw new Error(
        `Phase 2 timeout.\nStub events: ${JSON.stringify(readStubEvents(eventsLog))}\nServer:\n${activeServer.getOutput()}`,
      );
    }),
  ]);
  if (p2FastRun?.status !== "completed" || p2LegacyRun?.status !== "completed") {
    throw new Error(
      `Phase 2 did not complete: fast=${JSON.stringify(p2FastRun)} legacy=${JSON.stringify(p2LegacyRun)}\nStub events: ${JSON.stringify(readStubEvents(eventsLog))}\nServer:\n${activeServer.getOutput()}`,
    );
  }
  await sleep(100);
  const phase2Events = readStubEvents(eventsLog).slice(phase2StartCount);
  const phase2 = summarizeTurn(phase2Events, phase2SendNs, sub2.fast, sub2.legacy);

  console.log(
    JSON.stringify(
      {
        binary: NodePath.basename(binary),
        stubConfig: {
          sessionNewDelayMs: Number(env.CONN_BENCH_SESSION_NEW_MS),
          sessionResumeDelayMs: Number(env.CONN_BENCH_SESSION_RESUME_MS),
          tokenIntervalMs: Number(env.CONN_BENCH_TOKEN_INTERVAL_MS),
        },
        phase1NewThread: phase1,
        phase2ColdResume: phase2,
      },
      null,
      2,
    ),
  );
} finally {
  for (const s of openSockets) {
    try {
      s.close();
    } catch {}
  }
  if (activeServer) {
    await activeServer.stop();
  }
  NodeFS.rmSync(root, { recursive: true, force: true });
}
