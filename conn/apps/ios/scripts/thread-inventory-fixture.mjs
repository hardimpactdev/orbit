// bun apps/ios/scripts/thread-inventory-fixture.mjs <task simulator UDID> [scenario]   (from conn/)
// Scenarios: inventory (default), child-project, archived-child-project, sleeping, session-open.
// session-open (testHeldSessionOpensLinkedThread) opens a linked Instance thread through the shared
// client's held session: the Gateway refuses it, then cancels its hold, then holds it after a
// pending read; the linked server accepts only that held bearer and reports what it served. Then a
// cold saved launch: the Gateway refuses again, the app relaunches with its saved sessions, and the
// saved held bearer must open nothing until the Gateway holds the session again.
// Every environment connects through the Gateway's held sessions, as the app has no other way in:
// the primary Node is the fleet's primary agent, and the linked server is a Node that discovery
// connects (inventory) or an Instance that thread links open (sleeping, session-open).
// The Orbit Gateway it serves is thread-inventory-gateway.mjs. CONN_FIXTURE_GATEWAY selects its
// version: orbit-held-session-v1 (default, the current contract) or legacy-pairing-v0 (the
// retired environment list and pairing links, only to replay old builds).
import { readFileSync, readdirSync } from "node:fs";
import { randomBytes } from "node:crypto";
import { Database } from "bun:sqlite";
import { spawn, execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { CURRENT, NODE, createGateway, toResponse } from "./thread-inventory-gateway.mjs";

const root = fileURLToPath(new URL("../../..", import.meta.url));
const read = (path) => JSON.parse(readFileSync(new URL(path, import.meta.url), "utf8"));
const fixture = read("../../../crates/conn-state/tests/fixtures/sidebar_inventory.json");
const base = read("../../../crates/conn-state/tests/fixtures/shell_thread_updates.json")[0].thread;
const marker = { kind: "synchronized" };
const scenario = process.argv[3] ?? "inventory";
const archivedChild = scenario === "archived-child-project";
const childProjectTest = scenario === "child-project" || archivedChild;
const sleepingTest = scenario === "sleeping";
const sessionTest = scenario === "session-open";
// What the linked server saw in session-open. Bearers are compared, never stored or printed.
const linkedSeen = { heldRequests: 0, refusedRequests: 0, heldSockets: 0, threads: [] };
let linkedMode = "deny"; // session-open: deny, then cancel, then allow, then revoke and allow again
// session-open: what the linked server had seen when the Gateway revoked the session.
let revokedAt = null;
const heldSockets = new Set();
const releaseDiscovery = Promise.withResolvers();
let sleepingServerAttempts = 0;
let wakeCount = 0;
let sleepingDriver;
const driverClosed = Promise.withResolvers();
const followUp = Promise.withResolvers();
const row = (fields) => ({
  ...base, title: fields.id, lineage: { rootThreadId: fields.id }, ...fields,
});

// The child deliberately belongs to a different project from its parent.
function childProjectRequest(ws, frame) {
  if (frame._tag !== "Request") return false;
  const parent = row({ id: "parent", projectId: "parent-project" });
  const child = row({
    id: "child", projectId: "child-project", title: "Artifact child", branch: "child-only-branch",
    delegatedFrom: { threadId: parent.id, environmentId: "primary", title: parent.title },
    lineage: { parentThreadId: parent.id, rootThreadId: parent.id, relationshipToParent: "subagent" },
  });
  const chunk = (value) => ws.send(JSON.stringify({ _tag: "Chunk", requestId: frame.id, values: [value, marker] }));
  const reply = (value) => ws.send(JSON.stringify({ _tag: "Exit", requestId: frame.id, exit: { _tag: "Success", value } }));
  switch (frame.tag) {
    case "orchestration.subscribeShell": {
      const projects = [parent, child].map((t) => ({
        id: t.projectId, title: t === child ? "Child workspace" : "Parent workspace",
        workspaceRoot: "/tmp/" + t.projectId, scripts: [], createdAt: t.createdAt, updatedAt: t.updatedAt,
      }));
      chunk({ kind: "snapshot", snapshot: {
        schemaVersion: 1, snapshotSequence: 1, projects, threads: archivedChild ? [parent] : [parent, child], archivedThreads: [],
      } });
      return true;
    }
    case "orchestration.subscribeThread": {
      const id = frame.payload.threadId;
      if (id !== parent.id && id !== child.id) return false;
      const snap = read("../../../crates/conn-state/tests/fixtures/thread_turn_stream.json")[0];
      const projection = snap.projection;
      const thread = id === child.id ? child : parent;
      Object.assign(projection.thread, { id, title: thread.title, projectId: thread.projectId });
      if (archivedChild && id === child.id) projection.thread.archivedAt = thread.updatedAt;
      const common = { id: "item-" + id, threadId: id, ordinal: 1, updatedAt: thread.updatedAt, status: "completed" };
      const item = id === parent.id ? {
        ...common, type: "subagent", subagentId: "worker", title: child.title, origin: "app_owned",
        driver: "codex", providerInstanceId: "codex", childThreadId: child.id, prompt: "Prepare a template",
      } : {
        ...common, type: "assistant_message", messageId: "template", streaming: false,
        text: '::artifact-template{skill_name="artifact-template-report" display_name="Report" skill_directory="/tmp/report" artifact_kind="document"}',
      };
      projection.messages = [];
      projection.turnItems = [item];
      projection.visibleTurnItems = [];
      chunk(snap);
      return true;
    }
    case "projects.ensureScratch": reply({ projectId: "general-project" }); return true;
    case "orchestration.launchThread":
      followUp.resolve(frame.payload.projectId);
      reply({ threadId: frame.payload.threadId });
      return true;
    default: return false;
  }
}

function environment(name) {
  let socket, requestId, receiveSubscription, receiveAck;
  const threads = new Map();
  let pageRequest, expectedCursor, pageRequests = 0;
  const pageReady = Promise.withResolvers();
  let replay = false, seq = 0, socketId = 0;
  const rows = (fixture[name] ?? []).map(row);
  const ready = () => new Promise((resolve) => { receiveSubscription = resolve; });
  function send(values) {
    socket.send(JSON.stringify({ _tag: "Chunk", requestId, values }));
  }
  function snapshot(threads) {
    return { kind: "snapshot", snapshot: {
      schemaVersion: 1, snapshotSequence: ++seq, projects: [], threads, archivedThreads: [],
    } };
  }
  const server = Bun.serve({
    hostname: "127.0.0.1", port: 0,
    fetch(req, server) {
      const path = new URL(req.url).pathname;
      const fleetState = gateway.state.fleetState;
      if (name === "linked" && sleepingTest && fleetState !== "running") {
        sleepingServerAttempts++;
        return new Response(null, { status: 503 });
      }
      if (sleepingTest && name === "witness" && fleetState === "removed" && path === "/.well-known/conn/environment") {
        return new Response(null, { status: 503 });
      }
      if (sessionTest && name === "linked" && path !== "/.well-known/conn/environment") {
        // The held bearer is the only credential this server accepts, so a connection proves the
        // shared client used the Gateway's held session and nothing else. The descriptor is public.
        if (req.headers.get("authorization") !== "Bearer " + heldToken("linked")) {
          linkedSeen.refusedRequests++;
          return new Response(null, { status: 401 });
        }
        linkedSeen.heldRequests++;
      }
      if (path === "/ws" && server.upgrade(req, { data: { id: ++socketId, held: sessionTest && name === "linked" } })) return;
      if (path.endsWith("/outline")) return Response.json({ snapshotSequence: seq, markers: [] });
      if (path === "/api/auth/session") return Response.json({ authenticated: true });
      if (path === "/oauth/token") return Response.json({ access_token: "fixture" });
      if (path === "/.well-known/conn/environment") return Response.json({ environmentId: name });
      return new Response(null, { status: 404 });
    },
    websocket: {
      close(ws) {
        if (name === "linked" && ws.data.id === sleepingDriver) driverClosed.resolve();
      },
      open(ws) {
        if (ws.data.held) { heldSockets.add(ws.data.id); linkedSeen.heldSockets++; }
      },
      message(ws, text) {
        for (const frame of [JSON.parse(text)].flat()) {
          if (childProjectTest && childProjectRequest(ws, frame)) continue;
          if (frame._tag === "Ping") ws.send(JSON.stringify({ _tag: "Pong" }));
          if (frame._tag === "Request" && frame.tag === "orchestration.subscribeShell") {
            console.log(name, replay ? "replay subscribed" : "initial subscription");
            socket = ws;
            requestId = frame.id;
            if (replay) {
              send([snapshot([row({ id: "transient-" + name })])]);
              receiveAck = receiveSubscription;
            } else {
              const id = name === "witness" ? "witness-" + gateway.state.fleetState : "old-" + name;
              const title = name === "linked" && wakeCount ? "Linked machine resumed " + wakeCount : id;
              send([snapshot([row({ id, title })]), marker]);
            }
          }
          if (frame.tag === "orchestration.getOlderSettledThreads") {
            pageRequest = { ws, id: frame.id, cursor: frame.payload.before.settledAt };
            pageRequests++;
            pageReady.resolve();
          }
          if (frame.tag === "orchestration.subscribeThread") {
            threads.set(frame.payload.threadId, { ws, id: frame.id });
            if (ws.data.held && heldSockets.has(ws.data.id)) linkedSeen.threads.push(frame.payload.threadId);
            if ((sleepingTest || sessionTest) && name === "linked" && frame.payload.threadId === "old-linked") {
              const snap = read("../../../crates/conn-state/tests/fixtures/thread_turn_stream.json")[0];
              const data = JSON.stringify(snap).replaceAll(snap.projection.thread.id, "old-linked")
                .replaceAll(snap.projection.messages[0].text, "Saved linked message");
              ws.send(JSON.stringify({ _tag: "Chunk", requestId: frame.id, values: [JSON.parse(data), marker] }));
            }
          }
          if (frame._tag === "Ack" && frame.requestId === requestId && ws.data.id === socket?.data.id) {
            receiveAck?.();
            receiveAck = undefined;
          }
        }
      },
    },
  });
  return {
    url: server.url.href,
    closeSocket() { socket.close(); },
    socketId() { return socket.data.id; },
    hold() { replay = true; return ready(); },
    interrupt() { const next = ready(); socket.close(); return next; },
    commit() { send([snapshot(rows), marker]); },
    startPaging(before = "2026-11-24T00:00:00Z") {
      expectedCursor = before;
      const item = snapshot(rows.filter((t) => t.id === "b"));
      item.snapshot.olderSettled = {
        before, asOfSequence: seq,
        counts: [{ projectId: base.projectId, count: 2 }],
      };
      send([item, marker]);
    },
    async finishPage() {
      await pageReady.promise;
      if (pageRequests !== 1) throw new Error(name + " received " + pageRequests + " page requests");
      if (pageRequest.cursor !== expectedCursor) throw new Error(name + " paged from stale cursor " + pageRequest.cursor);
      const hours = name === "primary" ? ["10", "08"] : ["11", "09"];
      const threads = hours.map((hour) => row({
        id: "page-" + hour, settledAt: "2026-11-23T" + hour + ":00:00Z",
      }));
      pageRequest.ws.send(JSON.stringify({
        _tag: "Exit", requestId: pageRequest.id,
        exit: { _tag: "Success", value: { snapshotSequence: seq, threads, counts: [] } },
      }));
    },
    backfill(id) {
      const sub = threads.get(id);
      if (!sub) throw new Error("No background subscription for " + id);
      const snapshot = read("../../../crates/conn-state/tests/fixtures/thread_turn_stream.json")[0];
      snapshot.projection.thread.id = id;
      sub.ws.send(JSON.stringify({ _tag: "Chunk", requestId: sub.id, values: [snapshot, marker] }));
    },
    update(id, patch) {
      const thread = rows.find((t) => t.id === id);
      Object.assign(thread, patch);
      send([{ kind: "thread.updated", sequence: ++seq, location: "active", thread }]);
    },
  };
}

const primary = environment("primary"), linked = environment("linked");
const witness = sleepingTest ? environment("witness") : null;
// Synthetic held bearers, new each run. They are never printed.
const heldSecret = randomBytes(16).toString("hex");
const heldToken = (id) => "synthetic-held-" + id + "-" + heldSecret;
const DENIED = ["node_access.required", "Node access is required.",
  { consumer_node: { name: "phone" }, serving_node: { name: NODE } }];
// The child-project scenario serves only the primary's threads.
const linkedServer = childProjectTest ? {}
  : sleepingTest || sessionTest
    ? { linked: { kind: "instance", instanceId: 19, label: "Linked instance", url: linked.url } }
    : { linked: { kind: "node", label: "Linked machine", url: linked.url } };
const gateway = createGateway({
  version: process.env.CONN_FIXTURE_GATEWAY || CURRENT,
  servers: {
    primary: { kind: "node", primary: true, url: primary.url },
    ...(witness ? { witness: { kind: "node", url: witness.url },
      "witness-alias": { kind: "node", url: witness.url } } : {}),
    ...linkedServer,
  },
  token: heldToken,
  // Two operation:show reads per hold, so the app polls a running hold before it ends.
  polls: sessionTest ? 2 : 1,
  beforeList: async () => { if (gateway.state.fleetState === "stopped") await releaseDiscovery.promise; },
  log: (line) => console.log(line),
});
if (sessionTest) gateway.refuse("linked", 403, ...DENIED);
const SESSION_PATH = "/api/v1/conn/environments/linked/session";
const holds = () => gateway.operations().filter((op) => op.kind === "conn.session_hold");

// session-open: whether the steps so far hold, as redacted counts and states.
function sessionProof() {
  const reads = gateway.state.requests.filter((r) => r.path === SESSION_PATH).map((r) => r.status);
  const shows = new Set(holds().map((op) => "/api/v1/operations/" + op.id));
  return {
    mode: linkedMode,
    sessionReads: reads,
    holds: holds().map((op) => ({ status: op.status, error_code: op.error_code, node: op.node,
      input: op.input, result: op.result })),
    operationShows: gateway.state.requests.filter((r) => r.method === "GET" && shows.has(r.path)).length,
    wakeCalls: gateway.state.requests.filter((r) => r.method === "POST" && r.path.endsWith("/wake")).length,
    retiredCalls: gateway.state.retiredCalls.length,
    sleepingConnectionAttempts: sleepingServerAttempts + gateway.state.sleepingConnectionAttempts,
    fleetState: gateway.state.fleetState,
    linked: { ...linkedSeen, threads: [...linkedSeen.threads] },
    // After the revoke: the session reads since, and what the linked server served since.
    revoked: revokedAt && {
      sessionReads: reads.slice(revokedAt.reads),
      heldSockets: linkedSeen.heldSockets - revokedAt.heldSockets,
      heldRequests: linkedSeen.heldRequests - revokedAt.heldRequests,
    },
  };
}
// Waits until `ready(proof)` holds, then answers the proof; a timeout answers 504 with it.
async function awaitProof(ready, seconds = 30) {
  const deadline = Date.now() + seconds * 1000;
  while (!ready(sessionProof())) {
    if (Date.now() >= deadline) return Response.json(sessionProof(), { status: 504 });
    await Bun.sleep(50);
  }
  return Response.json(sessionProof());
}
let held;
function simulatorSupportDirectory() {
  const dir = execFileSync("xcrun", ["simctl", "get_app_container", device, "com.nckrtl.conn.ios", "data"], { encoding: "utf8" }).trim();
  return dir + "/Library/Application Support";
}

async function waitForSavedInventories() {
  const dir = simulatorSupportDirectory();
  const expected = new Set(["old-primary", "old-linked"]);
  const deadline = Date.now() + 10000;
  while (expected.size) {
    for (const name of readdirSync(dir).filter((name) => name === "thread-cache" || name.startsWith("thread-cache-"))) {
      try {
        const saved = JSON.parse(readFileSync(dir + "/" + name + "/shell.json", "utf8"));
        if (!saved.threads.some((t) => t.id === "old-" + saved.environmentId)) continue;
        if (sleepingTest && saved.environmentId === "linked") {
          const db = new Database(dir + "/" + name + "/messages.sqlite3", { readonly: true });
          try {
            if (!db.query("SELECT 1 FROM messages WHERE environment = 'linked' AND thread = 'old-linked' LIMIT 1").get()) continue;
          } finally { db.close(); }
        }
        expected.delete("old-" + saved.environmentId);
      } catch (err) { if (err.code !== "ENOENT") throw err; }
    }
    if (!expected.size) return;
    if (Date.now() >= deadline) throw new Error("Missing cached rows: " + [...expected].join(", "));
    await Bun.sleep(25);
  }
}

const control = Bun.serve({
  hostname: "127.0.0.1", port: 0, idleTimeout: 60,
  async fetch(req) {
    const url = new URL(req.url);
    if (url.pathname.startsWith("/api/v1/")) {
      const answer = await gateway.handle(req.method, url.pathname + url.search);
      // In the cancel step an operator cancels each new hold as soon as it starts.
      if (sessionTest && linkedMode === "cancel" && url.pathname === SESSION_PATH && answer.status === 202) {
        await gateway.handle("POST", `/api/v1/operations/${answer.body.data.id}/cancel`);
      }
      return toResponse(answer);
    }
    const step = url.pathname.slice(1);
    switch (step) {
      case "saved": await waitForSavedInventories(); break;
      case "sleep": gateway.setFleetState("stopped"); break;
      case "discover-sleeping": releaseDiscovery.resolve(); break;
      case "wake-machine":
        wakeCount++;
        gateway.setFleetState("running");
        primary.closeSocket();
        break;
      case "sleep-live":
        sleepingDriver = linked.socketId();
        gateway.setFleetState("stopped");
        primary.closeSocket();
        break;
      case "driver-stopped": await driverClosed.promise; break;
      case "remove-machine":
        gateway.setFleetState("removed");
        primary.closeSocket();
        break;
      case "sleeping-connection-attempts":
        return new Response(String(sleepingServerAttempts + gateway.state.sleepingConnectionAttempts));
      case "retired-gateway-calls": return new Response(String(gateway.state.retiredCalls.length));
      case "session-proof": return Response.json(sessionProof());
      case "session-denied":
        return awaitProof((p) => p.sessionReads.includes(403));
      case "session-cancel":
        linkedMode = "cancel";
        gateway.allow("linked");
        break;
      case "session-cancelled":
        return awaitProof((p) => p.holds.some((h) => h.status === "cancelled")
          && p.operationShows >= 1);
      case "session-allow":
        // One pending refusal first, which the shared client reads again after a pause.
        linkedMode = "allow";
        gateway.inject("GET", SESSION_PATH, 409, "conn.session_pending", "Node access is changing. Read again.");
        break;
      case "session-opened":
        return awaitProof((p) => p.linked.threads.includes("old-linked"), 50);
      case "session-revoke":
        // The app is closed. The Gateway no longer holds the session; the app keeps its bearer.
        linkedMode = "revoked";
        gateway.refuse("linked", 403, ...DENIED);
        revokedAt = {
          reads: gateway.state.requests.filter((r) => r.path === SESSION_PATH).length,
          heldSockets: linkedSeen.heldSockets,
          heldRequests: linkedSeen.heldRequests,
        };
        break;
      case "session-restore-refused": {
        // The relaunched app asked the Gateway and was refused. A bearer fallback would follow
        // the refusal at once, so wait a little longer before answering what it served.
        const refused = await awaitProof((p) => p.revoked?.sessionReads.includes(403));
        if (refused.status !== 200) return refused;
        await Bun.sleep(3000);
        return Response.json(sessionProof());
      }
      case "session-reallow":
        linkedMode = "allow";
        gateway.allow("linked");
        break;
      case "session-reopened":
        return awaitProof((p) => p.revoked?.heldSockets > 0, 50);
      case "follow-up-project": return new Response(await followUp.promise);
      case "hold": held = Promise.all([primary.hold(), linked.hold()]); break;
      case "staged": await held; break;
      case "primary": primary.commit(); break;
      case "interrupt": await linked.interrupt(); break;
      case "linked": linked.commit(); break;
      case "start-pages": primary.startPaging(); linked.startPaging(); break;
      case "interrupt-paging": await primary.interrupt(); break;
      case "resume-paging": primary.startPaging("2026-11-24T01:00:00Z"); break;
      case "primary-page": await primary.finishPage(); break;
      case "linked-page": await linked.finishPage(); break;
      case "backfill": {
        primary.backfill("d");
        const db = new Database(simulatorSupportDirectory() + "/thread-cache/messages.sqlite3", { readonly: true });
        try {
          const deadline = Date.now() + 10000;
          const query = db.query("SELECT count(*) AS n FROM messages WHERE environment = 'primary' AND thread = 'd'");
          while (!query.get().n) {
            if (Date.now() >= deadline) throw new Error("Background message never reached the cache");
            await Bun.sleep(25);
          }
        } finally { db.close(); }
        break;
      }
      case "approval": primary.update("b", { title: "Primary b approval", updatedAt: "2026-11-25T11:00:00Z",
        pendingRuntimeRequest: { id: "approve", kind: "command", createdAt: "2026-11-25T11:00:00Z" } }); break;
      case "complete": primary.update("b", { title: "Primary b complete", status: "completed", pendingRuntimeRequest: null,
        updatedAt: "2026-11-25T11:01:00Z", latestRunCompletedAt: "2026-11-25T11:01:00Z" }); break;
      case "settle": linked.update("a", { settledAt: "2026-11-25T11:05:00Z" }); break;
      case "unsettle": primary.update("s", { settledAt: null, unsettledAt: "2026-11-25T11:06:00Z" }); break;
      default: return new Response(null, { status: 404 });
    }
    console.log(step);
    return new Response("ok");
  },
});

const device = process.argv[2];
if (!device) throw new Error("Pass the task simulator UDID");
const test = { inventory: "testAtomicThreadInventory", "child-project": "testChildArtifactFollowUpProject",
  "archived-child-project": "testChildArtifactFollowUpProject", sleeping: "testSavedSleepingMachineInventory",
  "session-open": "testHeldSessionOpensLinkedThread" }[scenario];
if (!test) throw new Error("Unknown inventory scenario " + scenario);
const child = spawn("xcodebuild", ["test", "-project", "apps/ios/Conn.xcodeproj", "-scheme", "Conn",
  "-destination", "id=" + device, "-derivedDataPath", "apps/ios/build/DerivedData",
  "-parallel-testing-enabled", "NO",
  "-only-testing:ConnUITests/ConnSpikeUITests/" + test,
  "CODE_SIGN_IDENTITY=-"], { cwd: root, stdio: "inherit", env: { ...process.env,
    TEST_RUNNER_CONN_ARCHIVED_CHILD: archivedChild ? "1" : "0",
    TEST_RUNNER_CONN_INVENTORY_FIXTURE: control.url.href,
  } });
child.on("exit", (code) => {
  if (gateway.state.retiredCalls.length) {
    console.error("The app called retired Gateway routes: " + [...new Set(gateway.state.retiredCalls)].join(", "));
    if (gateway.version === CURRENT) process.exit(code || 1);
  }
  process.exit(code ?? 1);
});
