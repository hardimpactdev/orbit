// PORT=47931 bun apps/ios/scripts/queued-messages-fixture.mjs .   (from the repo root)
// A disposable Conn server for the queued-messages proof. Based on the header-evidence fixture.
// Threads: "qbusy" (a running turn and four queued messages) and "qidle" (stopped, one held
// queued message), "qasync" (a completed turn with a pending Codex question), plus filler.
// It serves runtime-request.respond, queued-run.cancel / .edit / .start and
// queued-message.promote-to-steer by changing the projection and pushing a new snapshot.
// GET /commands lists every dispatched command and GET /reset starts over. An edit whose text
// contains "[fail]" is refused.
// The details sheet: "qdetails" has four linked PRs and child threads (two running, nine
// finished), its folder a Git repo with changes; "qplain" is in a plain folder until `vcs.init`.
// "qolder" is an older settled thread the shell leaves out: only its own stream serves it, so it
// opens from a `conn://thread/primary/qolder` link.
// GET /drop?ms=N closes every socket and refuses new ones for N ms, so the app reconnects.
// The header and voice calls: "qlong" has a long title, "qbare" nothing but one, "qcall" runs on a
// Codex instance with a name of its own, "qfake" on a Claude instance named like Codex, "qmystery" on
// an instance the server does not list, "qworking" has a running turn and "qgoal" an active goal. A
// second environment, "twin", has its own "qcall": it opens from `conn://thread/twin/qcall`.
// GET /provider?env=E&thread=T&instance=I moves a thread to another provider instance.
// GET /voice lists the starts, stops and interrupts each environment received, never their SDP.
// GET /voice/mode?value=hold|busy|unsupported says what the next starts get: no answer, or a refusal.
// GET /voice/offer has the held start's offer for a test that is Codex's peer, which answers with
// POST /voice/answer. GET /voice/say?user=..&assistant=.. adds finished speech to that thread.
// GET /voice/end?ms=N makes the server take N ms to end a call after the hang-up or a lost connection:
// until then it refuses messages on the thread, as Conn Server does while Codex closes the call.
// GET /accepted lists the messages it took, with their thread, and the ones it refused for a call.
import { readFileSync } from "node:fs";
import { createHub, toResponse } from "./thread-inventory-hub.mjs";

const root = process.argv[2];
const read = (p) => JSON.parse(readFileSync(root + "/crates/conn-state/tests/fixtures/" + p, "utf8"));
const base = read("shell_thread_updates.json")[0].thread;
const stream = read("thread_turn_stream.json")[0];
const marker = { kind: "synchronized" };

const projects = ["conn", "orbit", "mealou"].map((name) => ({
  id: "project-" + name, title: name, workspaceRoot: "/tmp/" + name, scripts: [],
  createdAt: "2026-11-01T00:00:00Z", updatedAt: "2026-11-01T00:00:00Z",
}));
projects.push(
  { id: "project-apps", title: "apps", workspaceRoot: "/Users/nick/apps/conn", scripts: [],
    createdAt: "2026-11-01T00:00:00Z", updatedAt: "2026-11-01T00:00:00Z" },
  { id: "project-notes", title: "notes", workspaceRoot: "/Users/nick/notes", scripts: [],
    createdAt: "2026-11-01T00:00:00Z", updatedAt: "2026-11-01T00:00:00Z" },
);
const now = Date.now();
const iso = (ms) => new Date(ms).toISOString();
const threadDefs = [
  { id: "qbusy", title: "Queued: running turn", running: true, queued: 4 },
  { id: "qidle", title: "Queued: stopped thread", running: false, queued: 1 },
  ...Array.from({ length: 6 }, (_, i) => ({ id: "t" + i, title: "Filler thread " + i, running: false, queued: 0 })),
];
const threads = threadDefs.map((def, i) => {
  const at = iso(now - i * 7 * 60_000);
  return {
    ...base, id: def.id, title: def.title, projectId: projects[i % projects.length].id, branch: "feat/queue-" + i,
    lineage: { parentThreadId: null, relationshipToParent: null, rootThreadId: def.id },
    createdAt: at, updatedAt: at, latestRunCompletedAt: at, settledAt: null,
    status: def.running ? "running" : "idle",
  };
});

// The details sheet's thread, its PRs and children.
const prLink = (number, title, state, isDraft, minutes) => ({
  host: "github.com", repository: "nckrtl/conn", number, url: "https://github.com/nckrtl/conn/pull/" + number,
  source: "agent", linkedAt: iso(now - minutes * 60_000), stack: null,
  snapshot: { state, title, headBranch: "feat/" + number, baseBranch: "main", isDraft,
    updatedAt: iso(now - minutes * 60_000), syncedAt: iso(now) },
});
const detailsThreads = [
  { id: "qdetails", projectId: "project-apps", title: "Map Stalled Orbit Threads and PRs", branch: "main",
    pullRequests: [
      prLink(1929, "Keep the thread header fixed while scrolling", "merged", false, 40),
      prLink(1934, "Restore the last open thread on launch", "open", true, 30),
      prLink(1936, "merge: integrate/ios-lab into main", "merged", false, 20),
      prLink(1931, "Attach images in the composer", "open", false, 10),
    ] },
  { id: "qplain", projectId: "project-notes", title: "Sort the meeting notes", branch: null, pullRequests: [] },
  { id: "qasync", projectId: "project-apps", title: "Answer an async question", branch: null, pullRequests: [] },
];
const claude = (model, effort) => ({ instanceId: "claudeAgent", model, options: [{ id: "effort", value: effort }] });
const codex = (model, effort) => ({ instanceId: "codex", model, options: [{ id: "reasoningEffort", value: effort }] });
const childDefs = [
  ["Check stalled Orbit task PRs", "claudeAgent", claude("claude-opus-5-5", "high"), "running", 252],
  ["List threads idle for a day", "codex", codex("gpt-6.2-astra", "medium"), "running", 160],
  ["Read CI logs for #1931", "claudeAgent", claude("claude-sonnet-5-5", "high"), "completed", 68],
  ["Find threads waiting on a question", "claudeAgent", claude("claude-opus-5-5", "high"), "completed", 231],
  ["Map PRs to their Orbit tasks", "codex", codex("gpt-6.2-astra", "high"), "completed", 302],
  ["Rebase #4812 onto main", "claudeAgent", claude("claude-opus-5-5", "medium"), "failed", 48],
  ["Check review state on hauzer#140", "claudeAgent", claude("claude-sonnet-5-5", "high"), "completed", 94],
  ["Summarise the ingress thread", "codex", codex("gpt-6.2-sol", "low"), "completed", 39],
  ["Look for duplicate dependency PRs", "claudeAgent", claude("claude-haiku-5-5", "medium"), "interrupted", 12],
  ["Check which branches are behind main", "codex", codex("gpt-6.2-astra", "medium"), "completed", 137],
  ["Draft the list of what needs Nick", "claudeAgent", claude("claude-opus-5-5", "high"), "completed", 363],
];
const children = childDefs.map(([title, provider, modelSelection, status, seconds], i) => {
  const running = status === "running";
  const end = now - (i + 1) * 5 * 60_000;
  const start = running ? now - seconds * 1000 : end - seconds * 1000;
  return {
    ...base, id: "qchild" + i, title, projectId: "project-apps", providerInstanceId: provider, modelSelection,
    lineage: { parentThreadId: "qdetails", relationshipToParent: "subagent", rootThreadId: "qdetails" },
    createdAt: iso(start), updatedAt: iso(running ? now : end), settledAt: null, status,
    activityRunStatus: running ? "running" : null, activityRunStartedAt: running ? iso(start) : null,
    latestRunStartedAt: iso(start), latestRunCompletedAt: running ? null : iso(end),
  };
});
const gitInitialized = new Set();
const config = read("server-config-snapshot.json");
config.config.environment.environmentId = "primary";
// Names say nothing about the driver: only this list does.
for (const [instanceId, driver, displayName] of [["team-review", "codex", "Team review"], ["codex-notes", "claudeAgent", "Notes"]]) {
  const provider = config.config.providers.find((p) => p.instanceId === driver);
  config.config.providers.push({ ...structuredClone(provider), instanceId, displayName });
}
const on = (instanceId) => ({ providerInstanceId: instanceId, modelSelection: { instanceId, model: "gpt-6.1-sol" } });
const headerThreads = [
  { id: "qlong", projectId: "project-apps", branch: "feat/a-branch-name-that-is-much-longer-than-any-phone-is-wide",
    title: "Move every scheduled worker to the new queue without losing a single message on the way", ...on("team-review") },
  { id: "qbare", projectId: "project-gone", branch: null, title: "Bare thread" },
  { id: "qcall", projectId: "project-apps", branch: "feat/voice", title: "Call Codex here", ...on("team-review") },
  { id: "qfake", projectId: "project-apps", branch: "main", title: "Claude in disguise", ...on("codex-notes") },
  { id: "qmystery", projectId: "project-apps", branch: "main", title: "Unknown provider", ...on("codex-unlisted") },
  { id: "qworking", projectId: "project-apps", branch: "main", title: "Codex at work", running: true, ...on("team-review") },
  { id: "qgoal", projectId: "project-apps", branch: "main", title: "Codex with a goal", ...on("team-review"),
    goal: { objective: "Ship the header", status: "active" } },
];

for (const [i, def] of [...detailsThreads, ...headerThreads].entries()) {
  const at = iso(now + (2 - i) * 60_000);
  const { running = false, ...rest } = def;
  threads.push({
    ...base, pullRequests: [], ...rest,
    lineage: { parentThreadId: null, relationshipToParent: null, rootThreadId: def.id },
    createdAt: at, updatedAt: at, latestRunCompletedAt: at, settledAt: null, status: running ? "running" : "idle",
  });
  threadDefs.push({ id: def.id, title: def.title, running, queued: 0 });
}
threads.push(...children);

// Served by subscribeThread only, never by the shell.
const unlisted = [{
  ...base, id: "qolder", title: "Trace the stale inbox badge", projectId: "project-apps", branch: "fix/older",
  worktreePath: "/Users/nick/apps/conn-older",
  pullRequests: [prLink(1920, "Clear the inbox badge on read", "merged", false, 3000)],
  lineage: { parentThreadId: null, relationshipToParent: null, rootThreadId: "qolder" },
  createdAt: iso(now - 3 * 86_400_000), updatedAt: iso(now - 3 * 86_400_000),
  settledOverride: "settled", settledAt: iso(now - 3 * 86_400_000), status: "idle",
}];
// The other machine: the same thread id, another conversation. Its rows go by "twin/<id>" here.
const twin = { ...threads.find((t) => t.id === "qcall"), title: "Twin on another machine", branch: "twin/main",
  projectId: "project-notes", ...on("codex-notes") };
threadDefs.push({ id: "twin/qcall", running: false, queued: 0 });
const keyOf = (env, id) => (env === "primary" ? id : env + "/" + id);
const threadOf = (key) => (key === "twin/qcall" ? twin : threads.find((t) => t.id === key) ?? unlisted.find((t) => t.id === key));
threadDefs.push({ id: "qolder", title: unlisted[0].title, running: false, queued: 0 });

const queuedTexts = [
  "Check dark mode on Polar.",
  "Then run the simulator UI test and attach the screenshots.",
  "Rebase onto integrate when it's green.",
  "Push the branch and report the head SHA.",
];

const projections = new Map();
const sequences = new Map();
const subscribers = new Map(); // threadId -> [{ ws, requestId }]
const commands = [];
const shells = new Map(); // environment -> [{ ws, requestId }]
const voice = { mode: "hold", log: [], calls: new Map(), endDelay: 0 };
const accepted = [], refusedInCall = [];

function message(p, run, id, role, text, at, threadId) {
  return { attachments: [], createdAt: at, createdBy: role === "user" ? "user" : "agent",
    creationSource: role === "user" ? "web" : "provider", id, nodeId: run.rootNodeId, role, runId: run.id,
    streaming: false, text, threadId, updatedAt: at };
}

function turnItem(run, mid, role, text, at, threadId, ordinal, status = "completed") {
  return { attachments: [], completedAt: status === "completed" ? at : null, createdBy: role === "user" ? "user" : "agent",
    creationSource: role === "user" ? "web" : "provider", id: "turn-item:" + mid,
    inputIntent: role === "user" ? "turn_start" : undefined, messageId: mid, nativeItemRef: null,
    nodeId: run.rootNodeId, ordinal, parentItemId: null, providerThreadId: null,
    providerTurnId: null, runId: run.id, startedAt: at, status, streaming: false, text, threadId,
    title: null, type: role + "_message", updatedAt: at };
}

function buildProjection(id) {
  const def = threadDefs.find((t) => t.id === id) ?? threadDefs[2];
  const thread = threadOf(def.id);
  const p = structuredClone(stream.projection);
  const template = p.runs[0];
  const { pullRequests } = thread;
  id = thread.id;
  Object.assign(p.thread, { id, title: thread.title, projectId: thread.projectId, branch: thread.branch,
    providerInstanceId: thread.providerInstanceId, modelSelection: thread.modelSelection, goal: thread.goal ?? null,
    worktreePath: thread.worktreePath ?? null, pullRequests: pullRequests ?? [] });
  p.turnItems = [];
  p.messages = [];
  p.runs = [];
  p.subagents = [];
  const pairs = 3;
  let ordinal = 0;
  for (let n = 0; n < pairs; n++) {
    ordinal++;
    const runId = "run:" + id + ":" + n;
    const at = iso(now - (pairs - n) * 3 * 60_000);
    const last = n === pairs - 1;
    const running = last && def.running;
    const run = { ...template, id: runId, ordinal, status: running ? "running" : "completed",
      completedAt: running ? null : at, threadId: id, userMessageId: "u" + n, requestedAt: at, startedAt: at,
      queuePosition: null, rootNodeId: "node:" + runId + ":root" };
    p.runs.push(run);
    const user = n === 0 ? "Make queued messages on mobile look like desktop." : "Step " + (n + 1) + ": keep going.";
    p.messages.push(message(p, run, "u" + n, "user", user, at, id));
    p.turnItems.push(turnItem(run, "u" + n, "user", user, at, id, ordinal * 1000000 + 1));
    if (!running) {
      const reply = "Done with step " + (n + 1) + ". The queued rows now follow the desktop layout.";
      p.messages.push(message(p, run, "a" + n, "assistant", reply, at, id));
      p.turnItems.push(turnItem(run, "a" + n, "assistant", reply, at, id, ordinal * 1000000 + 2));
    }
  }
  for (let q = 0; q < def.queued; q++) {
    ordinal++;
    const runId = "run:" + id + ":q" + q;
    const at = iso(now - (def.queued - q) * 20_000);
    const run = { ...template, id: runId, ordinal, status: "queued", completedAt: null, startedAt: null,
      activeAttemptId: null, threadId: id, userMessageId: "qm" + q, requestedAt: at, queuePosition: q,
      queueHeld: def.running ? false : true, rootNodeId: "node:" + runId + ":root" };
    p.runs.push(run);
    p.messages.push(message(p, run, "qm" + q, "user", queuedTexts[q % queuedTexts.length], at, id));
  }
  p.visibleTurnItems = [];
  if (id === "qasync") {
    // Codex request_user_input_async after the turn has completed.
    const run = p.runs.at(-1);
    const at = run.completedAt;
    p.runtimeRequests.push({ id: "req-async", kind: "user_input", nodeId: "node-async",
      status: "pending", responseCapability: { type: "message" }, createdAt: at });
    p.turnItems.push({ id: "item-async", threadId: id, runId: run.id, nodeId: "node-async",
      ordinal: ordinal * 1000000 + 3, type: "user_input_request", status: "waiting", updatedAt: at,
      requestId: "req-async", responseMode: "message", questions: [{ id: "0", header: "Question",
        question: "Proceed?", options: ["Yes", "No"].map(label => ({ label, description: label })) }] });
    p.visibleTurnItems = p.turnItems.map((item, position) => ({
      item, position, sourceItemId: item.id, sourceThreadId: id, visibility: "local",
    }));
  }
  return p;
}

function projection(id) {
  if (!projections.has(id)) {
    projections.set(id, buildProjection(id));
    sequences.set(id, 1);
  }
  return projections.get(id);
}

function snapshot(id) {
  return { kind: "snapshot", snapshotSequence: sequences.get(id) ?? 1, projection: projection(id) };
}

function push(id) {
  sequences.set(id, (sequences.get(id) ?? 1) + 1);
  for (const sub of subscribers.get(id) ?? []) {
    try {
      sub.ws.send(JSON.stringify({ _tag: "Chunk", requestId: sub.requestId, values: [snapshot(id)] }));
    } catch {}
  }
}

function shell(env) {
  const rows = env === "twin" ? [twin] : threads;
  return { kind: "snapshot", snapshot: { schemaVersion: 1, snapshotSequence: ++shellSequence, projects, threads: rows, archivedThreads: [] } };
}
let shellSequence = 0;

function send(sub, message) {
  try { sub.ws.send(JSON.stringify({ requestId: sub.requestId, ...message })); } catch {}
}

/// Switches a thread's provider as Conn Server does: the row and the open thread both say so.
function switchProvider(env, id, instance) {
  const key = keyOf(env, id);
  Object.assign(threadOf(key), on(instance));
  Object.assign(projection(key).thread, on(instance));
  push(key);
  for (const sub of shells.get(env) ?? []) send(sub, { _tag: "Chunk", values: [shell(env)] });
}

/// Ends the call on `key` and its stream. `reason` is the contract's end reason.
function endCall(key, reason) {
  const call = voice.calls.get(key);
  if (!call) return;
  voice.calls.delete(key);
  console.log("call ended", key, reason);
  send(call, { _tag: "Chunk", values: [{ kind: "ended", callId: call.callId, reason }] });
  send(call, { _tag: "Exit", exit: { _tag: "Success", value: null } });
}

/// The owner is done with the call. The thread is free, and `ended` goes out, once the server is too.
function leaveCall(key) {
  const call = voice.calls.get(key);
  if (!call || call.leaving) return;
  call.leaving = true;
  setTimeout(() => { if (voice.calls.get(key) === call) endCall(key, "stopped"); }, voice.endDelay);
}

function startCall(ws, requestId, { threadId, callId, sdp }) {
  const env = ws.data.env, key = keyOf(env, threadId), call = { ws, requestId, callId, sdp };
  const media = [...sdp.matchAll(/^m=(\w+)/gm)].map((m) => m[1]);
  voice.log.push({ type: "start", env, socket: ws.data.id, threadId, media, answered: voice.mode === "hold" });
  const fail = (cause) => send(call, { _tag: "Exit", exit: { _tag: "Failure", cause: [cause] } });
  if (voice.mode === "unsupported") {
    fail({ _tag: "Die", defect: { name: "ConnServerNotSupported", message: "conn-server does not support it yet" } });
  } else if (voice.mode === "busy" || voice.calls.has(key)) {
    fail({ _tag: "Fail", error: { _tag: "OrchestrationVoiceCallError", threadId, reason: "busy", retryable: true,
      message: "This thread is working or in another call. Try again when it is idle." } });
  } else {
    voice.calls.set(key, call);
  }
}

/// Finished speech, as Conn Server stores it: messages of the thread without a run.
function say(key, words) {
  const p = projection(key), at = iso(Date.now());
  for (const [role, text] of words) {
    const id = "voice-" + p.messages.length;
    const run = { id: null, rootNodeId: null };
    p.messages.push(message(p, run, id, role, text, at, p.thread.id));
    p.turnItems.push(turnItem(run, id, role, text, at, p.thread.id, Math.max(0, ...p.turnItems.map((t) => t.ordinal)) + 1));
  }
  push(key);
}

/// Moves the queued run's message into `targetRun` as a started user message.
function startMessage(p, queued, targetRun, at) {
  const msg = p.messages.find((m) => m.id === queued.userMessageId);
  const maxOrdinal = Math.max(0, ...p.turnItems.map((t) => t.ordinal));
  msg.runId = targetRun.id;
  p.turnItems.push(turnItem(targetRun, msg.id, "user", msg.text, at, p.thread.id, maxOrdinal + 1, "completed"));
}

function apply(cmd, id) {
  const p = projection(id);
  const at = iso(Date.now());
  switch (cmd.type) {
    case "runtime-request.respond": {
      const request = p.runtimeRequests.find(r => r.id === cmd.requestId && r.status === "pending");
      const item = p.turnItems.find(i => i.type === "user_input_request" && i.requestId === cmd.requestId);
      if (!request || !item) return "No pending question for this request.";
      request.status = "resolved";
      request.resolvedAt = at;
      item.status = "completed";
      item.completedAt = item.updatedAt = at;
      item.questionAnswer = { requestId: cmd.requestId, answers: cmd.answers, attachmentsByQuestionId: {} };
      return null;
    }
    case "queued-run.cancel": {
      const run = p.runs.find((r) => r.id === cmd.runId && r.status === "queued");
      if (!run) return "Queued run " + cmd.runId + " does not exist.";
      run.status = "cancelled";
      run.completedAt = at;
      p.messages = p.messages.filter((m) => m.id !== run.userMessageId);
      return null;
    }
    case "queued-run.edit": {
      if (String(cmd.text).includes("[fail]")) return "Fixture refused the edit.";
      const run = p.runs.find((r) => r.id === cmd.runId && r.status === "queued");
      if (!run) return "Queued run " + cmd.runId + " does not exist.";
      const msg = p.messages.find((m) => m.id === run.userMessageId);
      msg.text = cmd.text;
      if (cmd.attachments) msg.attachments = cmd.attachments;
      msg.updatedAt = at;
      return null;
    }
    case "queued-run.start": {
      const run = p.runs.find((r) => r.id === cmd.runId && r.status === "queued");
      if (!run) return "Queued run " + cmd.runId + " does not exist.";
      run.status = "running";
      run.startedAt = at;
      run.queuePosition = null;
      run.queueHeld = false;
      startMessage(p, run, run, at);
      return null;
    }
    case "queued-message.promote-to-steer": {
      const queued = p.runs.find((r) => r.id === cmd.queuedRunId && r.status === "queued");
      const target = p.runs.find((r) => r.id === cmd.targetRunId && r.status === "running");
      if (!queued || !target) return "Nothing to promote.";
      queued.status = "cancelled";
      queued.completedAt = at;
      startMessage(p, queued, target, at);
      return null;
    }
    case "message.dispatch": {
      // The thread shows what it took, so the app's own row for the message goes.
      const run = { id: null, rootNodeId: null };
      p.messages.push(message(p, run, cmd.messageId, "user", cmd.text, at, p.thread.id));
      p.turnItems.push(turnItem(run, cmd.messageId, "user", cmd.text, at, p.thread.id,
        Math.max(0, ...p.turnItems.map((t) => t.ordinal)) + 1));
      accepted.push({ thread: id, commandId: cmd.commandId, text: cmd.text });
      return null;
    }
    default:
      return null;
  }
}

const sockets = new Set();
let refuseUntil = 0, socketId = 0;

// The Hub names both machines, and which Orbit Project each thread is filed under. The twin's thread
// is unfiled, so it keeps its folder's name.
const projectSync = { data: {
  environments: ["primary", "twin"],
  projects: [
    { id: 7, slug: "relay", name: "Relay", icon: { kind: "lucide", name: "rocket", color: "sky" }, icon_revision: 1 },
    { id: 8, slug: "field-notes", name: "Field Notes", icon: { kind: "emoji", emoji: "📚" }, icon_revision: 1 },
    { id: 9, slug: "harbor", name: "Harbor", icon: null, icon_revision: 0 },
  ],
  filings: [["qdetails", 7], ["qcall", 8], ["qlong", 9]].map(([thread_id, project_id]) => ({
    environment_id: "primary", thread_id, project_id, updated_at: "2026-12-01T00:00:00Z" })),
  limits: { projects: 100, filings: 100 },
} };

const serve = (env, port) => Bun.serve({
  hostname: "127.0.0.1", port,
  async fetch(req, server) {
    const url = new URL(req.url);
    const path = url.pathname;
    const query = (name) => url.searchParams.get(name);
    if (path === "/provider") {
      switchProvider(query("env"), query("thread"), query("instance"));
      return Response.json({ ok: true });
    }
    if (path === "/voice") return Response.json(voice.log);
    if (path === "/voice/mode") {
      voice.mode = query("value");
      return Response.json({ ok: true });
    }
    if (path === "/voice/end") {
      voice.endDelay = Number(query("ms"));
      return Response.json({ ok: true });
    }
    if (path === "/accepted") return Response.json({ accepted, refused: refusedInCall });
    if (path === "/voice/offer") {
      const [key, call] = [...voice.calls][0] ?? [];
      return call ? Response.json({ key, sdp: call.sdp }) : new Response(null, { status: 404 });
    }
    if (path === "/voice/answer" && req.method === "POST") {
      const [, call] = [...voice.calls][0] ?? [];
      if (call) send(call, { _tag: "Chunk", values: [{ kind: "answer", callId: call.callId, sdp: await req.text() }] });
      return Response.json({ ok: Boolean(call) });
    }
    if (path === "/voice/say") {
      say(query("key"), [["user", query("user")], ["assistant", query("assistant")]]);
      return Response.json({ ok: true });
    }
    if (path === "/drop") {
      refuseUntil = Date.now() + Number(url.searchParams.get("ms") ?? 0);
      for (const ws of sockets) ws.close();
      return Response.json({ ok: true });
    }
    if (path === "/ws" && Date.now() < refuseUntil) { console.log("refused ws"); return new Response(null, { status: 503 }); }
    if (path === "/ws" && server.upgrade(req, { data: { env, id: ++socketId } })) return;
    if (path === "/commands") return Response.json(commands);
    if (path === "/reset") {
      gitInitialized.clear();
      projections.clear();
      sequences.clear();
      commands.length = 0;
      for (const key of [...voice.calls.keys()]) endCall(key, "closed");
      Object.assign(voice, { mode: "hold", log: [], endDelay: 0 });
      accepted.length = refusedInCall.length = 0;
      Object.assign(threadOf("qcall"), on("team-review"));
      Object.assign(twin, on("codex-notes"));
      return Response.json({ ok: true });
    }
    if (path.endsWith("/outline")) return Response.json({ snapshotSequence: 1, markers: [] });
    if (path === "/api/auth/session") return Response.json({ authenticated: true });
    if (path === "/oauth/token") return Response.json({ access_token: "fixture" });
    if (path === "/.well-known/conn/environment") return Response.json({ environmentId: env });
    if (path === "/api/v1/conn/me") return Response.json({ data: { id: 1, name: "phone", wireguard_ip: "127.0.0.1", profile: null } });
    if (path === "/api/v1/project-sync") return Response.json(projectSync);
    if (path.startsWith("/api/v1/")) return toResponse(await hub.handle(req.method, path + url.search));
    console.log("404", path);
    return new Response(null, { status: 404 });
  },
  websocket: {
    open(ws) { sockets.add(ws); },
    message(ws, text) {
      for (const frame of [JSON.parse(text)].flat()) {
        if (frame._tag === "Ping") { ws.send(JSON.stringify({ _tag: "Pong" })); continue; }
        if (frame._tag === "Interrupt") {
          const [key] = [...voice.calls].find(([, call]) => call.ws === ws && call.requestId === frame.requestId) ?? [];
          if (key) {
            voice.log.push({ type: "interrupt", env: ws.data.env, socket: ws.data.id });
            leaveCall(key);
          }
          continue;
        }
        if (frame._tag !== "Request") continue;
        const chunk = (value) => ws.send(JSON.stringify({ _tag: "Chunk", requestId: frame.id, values: [value, marker] }));
        const exit = (exit) => ws.send(JSON.stringify({ _tag: "Exit", requestId: frame.id, exit }));
        if (frame.tag === "orchestration.subscribeShell") {
          shells.set(ws.data.env, [...(shells.get(ws.data.env) ?? []).filter((s) => s.ws !== ws), { ws, requestId: frame.id }]);
          chunk(shell(ws.data.env));
        } else if (frame.tag === "subscribeServerConfig") {
          chunk(config);
        } else if (frame.tag === "orchestration.startVoiceCall") {
          startCall(ws, frame.id, frame.payload);
        } else if (frame.tag === "orchestration.stopVoiceCall") {
          const key = keyOf(ws.data.env, frame.payload.threadId);
          voice.log.push({ type: "stop", env: ws.data.env, socket: ws.data.id, threadId: frame.payload.threadId });
          exit({ _tag: "Success", value: null });
          if (voice.calls.get(key)?.callId === frame.payload.callId) leaveCall(key);
        } else if (frame.tag === "orchestration.subscribeThread") {
          const id = keyOf(ws.data.env, frame.payload.threadId);
          const list = (subscribers.get(id) ?? []).filter((s) => s.ws !== ws);
          list.push({ ws, requestId: frame.id });
          subscribers.set(id, list);
          chunk(snapshot(id));
        } else if (frame.tag === "vcs.refreshStatus") {
          const cwd = frame.payload.cwd;
          const isRepo = !cwd.endsWith("/notes") || gitInitialized.has(cwd);
          const changes = cwd.endsWith("/notes") ? [0, 0] : [764, 137];
          exit({ _tag: "Success", value: {
            isRepo, hasPrimaryRemote: isRepo, isDefaultRef: true, refName: isRepo ? "main" : null,
            hasWorkingTreeChanges: changes[0] > 0,
            workingTree: { files: [], insertions: changes[0], deletions: changes[1] },
            hasUpstream: false, aheadCount: 0, behindCount: 0, pr: null,
          } });
        } else if (frame.tag === "vcs.init") {
          commands.push({ type: "vcs.init", cwd: frame.payload.cwd });
          gitInitialized.add(frame.payload.cwd);
          exit({ _tag: "Success", value: {} });
        } else if (frame.tag === "orchestration.dispatchCommand") {
          const cmd = frame.payload;
          const key = keyOf(ws.data.env, cmd.threadId);
          commands.push(cmd);
          console.log("command", cmd.type, JSON.stringify(cmd));
          const refused = voice.calls.has(key) ? null : apply(cmd, key);
          if (voice.calls.has(key)) {
            refusedInCall.push({ thread: key, commandId: cmd.commandId, text: cmd.text });
            exit({ _tag: "Failure", cause: [{ _tag: "Fail", error: { _tag: "OrchestrationV2DispatchCommandError",
              message: "This thread is in a voice call.",
              cause: { _tag: "OrchestrationThreadInVoiceCallError", threadId: cmd.threadId, retryable: true } } }] });
          } else if (refused) {
            exit({ _tag: "Failure", cause: [{ _tag: "Fail", error: { _tag: "OrchestrationDispatchCommandError", message: refused } }] });
          } else {
            exit({ _tag: "Success", value: { sequence: (sequences.get(key) ?? 1) + 1 } });
            push(key);
          }
        } else {
          console.log("unhandled", frame.tag);
        }
      }
    },
    close(ws) {
      sockets.delete(ws);
      for (const [key, call] of voice.calls) if (call.ws === ws) leaveCall(key);
      for (const [env, list] of shells) shells.set(env, list.filter((s) => s.ws !== ws));
      for (const [id, list] of subscribers) subscribers.set(id, list.filter((s) => s.ws !== ws));
    },
  },
});
const server = serve("primary", Number(process.env.PORT ?? 0));
const twinServer = serve("twin", 0);
const hub = createHub({
  servers: {
    primary: { kind: "node", primary: true, url: server.url.href },
    twin: { kind: "node", label: "Twin machine", url: twinServer.url.href },
  },
  token: () => "fixture",
});
console.log("fixture", server.url.href);
