// node --test apps/ios/scripts/thread-inventory-gateway.test.mjs   (from conn/)
// Checks the Gateway that thread-inventory-fixture.mjs serves against the current Orbit contract
// (dev/conn-client.md at the Orbit root) and the shared client's rules (crates/conn-orbit).
import { readFileSync } from "node:fs";
import { test } from "node:test";
import assert from "node:assert/strict";
import {
  ASLEEP_CODE, CANCELLED_CODE, CANCELLED_ERROR, CURRENT, INTERRUPTED_CODE, INTERRUPTED_ERROR,
  LEGACY_PAIRING_V0, NODE, createGateway, toResponse,
} from "./thread-inventory-gateway.mjs";

const TOKEN = (id) => "synthetic-held-" + id + "-0f0f";
const SERVERS = {
  primary: { kind: "node", primary: true, url: "http://127.0.0.1:41001/" },
  witness: { kind: "node", url: "http://127.0.0.1:41002/" },
  "witness-alias": { kind: "node", url: "http://127.0.0.1:41002/" },
  linked: { kind: "instance", instanceId: 19, label: "Linked instance", url: "http://127.0.0.1:41003/" },
};
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
// Every field the shared client's decode_operation and the documented Operation carry.
const OPERATION_FIELDS = ["created_at", "error", "error_code", "finished_at", "id", "input", "kind",
  "node", "poll_after_seconds", "result", "status"];

function gateway(options = {}) {
  const lines = [];
  const g = createGateway({ servers: SERVERS, token: TOKEN, log: (l) => lines.push(l), ...options });
  return { g, lines };
}
const session = (g, id) => g.handle("GET", `/api/v1/conn/environments/${id}/session`);
const show = (g, id) => g.handle("GET", `/api/v1/operations/${id}`);

function assertNoSecrets({ g, lines }) {
  const seen = JSON.stringify([lines, g.state.requests]);
  for (const id of Object.keys(SERVERS)) assert.ok(!seen.includes(TOKEN(id)), "a held bearer was logged");
  assert.ok(!seen.includes("access_token"));
}

test("the current version is the default", () => {
  assert.equal(gateway().g.version, CURRENT);
  assert.throws(() => createGateway({ servers: SERVERS, token: TOKEN, version: "v9" }), /Unknown/);
  assert.throws(() => createGateway({ servers: SERVERS }), /token/);
});

test("me answers the current {name, profile} shape", async () => {
  const { g } = gateway();
  const me = await g.handle("GET", "/api/v1/conn/me");
  assert.deepEqual(me, { status: 200, body: { data: { name: "phone", profile: null } }, headers: {} });
});

test("fleet lists are core pages the shared client decodes", async () => {
  const { g } = gateway();
  // list_rows adds limit=200 and follows meta.next_cursor.
  const nodes = await g.handle("GET", "/api/v1/nodes?limit=200");
  const instances = await g.handle("GET", "/api/v1/instances?limit=200");
  const projects = await g.handle("GET", "/api/v1/projects?limit=200");
  for (const list of [nodes, instances, projects]) {
    assert.equal(list.status, 200);
    assert.deepEqual(list.body.meta, { next_cursor: null });
  }
  // decode_node_target: no `id`, a string `host`, a `conn` with environment_id and url.
  assert.deepEqual(nodes.body.data.map((n) => n.conn.environment_id), ["primary", "witness"]);
  // The app finds its primary agent only through is_primary_agent: the fixture has no other way in.
  assert.deepEqual(nodes.body.data.map((n) => n.conn.is_primary_agent), [true, false]);
  for (const n of nodes.body.data) {
    assert.equal(n.id, undefined);
    assert.equal(typeof n.host, "string");
    assert.ok(!n.conn.url.endsWith("/"));
  }
  // decode_instance_target: active, numeric id, power awake|asleep, conn.
  const [row] = instances.body.data;
  assert.equal(instances.body.data.length, 1);
  assert.equal(row.id, 19);
  assert.equal(row.status, "active");
  assert.equal(row.power, "awake");
  assert.deepEqual(row.conn, { environment_id: "linked", url: "http://127.0.0.1:41003" });
  assert.equal(row.project_id, projects.body.data[0].id);
  const realtime = await g.handle("GET", "/api/v1/realtime");
  assert.equal(realtime.body.data.url, null, "no live event listener in the fixture");
  assert.equal(realtime.body.data.auth_endpoint, "/api/v1/realtime/auth");
});

test("fleet states change power and registrations", async () => {
  const { g } = gateway();
  g.setFleetState("stopped");
  assert.equal((await g.handle("GET", "/api/v1/instances")).body.data[0].power, "asleep");
  g.setFleetState("removed");
  assert.deepEqual((await g.handle("GET", "/api/v1/instances")).body.data, []);
  assert.deepEqual((await g.handle("GET", "/api/v1/nodes")).body.data.map((n) => n.conn.environment_id),
    ["primary", "witness", "witness-alias"]);
  assert.throws(() => g.setFleetState("frozen"));
});

test("discovery can be held until released", async () => {
  let release;
  const held = new Promise((resolve) => { release = resolve; });
  const { g } = gateway({ beforeList: () => held });
  let done = false;
  const list = g.handle("GET", "/api/v1/instances").then((r) => { done = true; return r; });
  await new Promise((r) => setImmediate(r));
  assert.equal(done, false);
  release();
  assert.equal((await list).status, 200);
});

test("a node's server answers its held session at once, with no-store", async () => {
  const t = gateway();
  const answer = await session(t.g, "primary");
  assert.equal(answer.status, 200);
  assert.equal(answer.headers["cache-control"], "no-store");
  assert.deepEqual(answer.body, { data: {
    environment_id: "primary", url: "http://127.0.0.1:41001", token_type: "Bearer",
    access_token: TOKEN("primary"), expires_at: null,
  } });
  assertNoSecrets(t);
});

test("an Instance hold is pending, then held after its Operation succeeds", async () => {
  const t = gateway({ polls: 2 });
  const { g } = t;
  const started = await session(g, "linked");
  assert.equal(started.status, 202);
  const op = started.body.data;
  assert.deepEqual(Object.keys(op).sort(), OPERATION_FIELDS);
  assert.match(op.id, UUID);
  assert.equal(op.kind, "conn.session_hold");
  assert.equal(op.status, "running");
  assert.equal(op.poll_after_seconds, 2);
  assert.deepEqual(op.input, { held_id: 1, instance_id: 19, consumer: "phone" });
  assert.deepEqual(await session(g, "linked"), started, "a repeated GET follows the same hold");

  const running = await show(g, op.id);
  assert.equal(running.status, 200);
  assert.equal(running.body.data.status, "running");
  assert.deepEqual(running.body.data.progress, []);
  assert.equal((await session(g, "linked")).status, 202);

  const succeeded = (await show(g, op.id)).body.data;
  assert.equal(succeeded.status, "succeeded");
  assert.equal(succeeded.poll_after_seconds, null);
  assert.equal(succeeded.error_code, null);
  assert.deepEqual(succeeded.result, {
    instance_id: 19, consumer: "phone", session_id: "00000000-0000-4000-9000-000000000001",
  });
  assert.ok(succeeded.finished_at);

  const held = await session(g, "linked");
  assert.equal(held.status, 200);
  assert.equal(held.headers["cache-control"], "no-store");
  assert.equal(held.body.data.access_token, TOKEN("linked"));
  assert.equal(held.body.data.url, "http://127.0.0.1:41003");
  assert.equal(g.state.sleepingConnectionAttempts, 0);
  assertNoSecrets(t);
});

test("an asleep Instance's hold fails with conn.environment_asleep, and a new read starts again", async () => {
  const t = gateway();
  const { g } = t;
  g.setFleetState("stopped");
  const first = (await session(g, "linked")).body.data;
  const failed = (await show(g, first.id)).body.data;
  assert.equal(failed.status, "failed");
  assert.equal(failed.error_code, ASLEEP_CODE);
  assert.equal(failed.error, `${ASLEEP_CODE}: instance 19 is asleep; wake it first`);
  assert.equal(failed.result, null);
  assert.equal(failed.poll_after_seconds, null);
  assert.equal(g.state.sleepingConnectionAttempts, 1);

  const second = await session(g, "linked");
  assert.equal(second.status, 202);
  assert.notEqual(second.body.data.id, first.id, "a failed hold is not replayed");
  assert.equal(g.state.sleepingConnectionAttempts, 2);
  assertNoSecrets(t);
});

test("a Gateway restart interrupts a running hold", async () => {
  const { g } = gateway();
  const op = (await session(g, "linked")).body.data;
  g.restart();
  const ended = (await show(g, op.id)).body.data;
  assert.equal(ended.status, "failed");
  assert.equal(ended.error_code, INTERRUPTED_CODE);
  assert.equal(ended.error, INTERRUPTED_ERROR);
  assert.equal((await session(g, "linked")).status, 202, "repeat the session GET to hold again");
});

// The producer's identity fields: Uuid::new_v4 ids, the Instance's node, the public input without
// consumer_identity, held_id from the held row (not the Operation sequence) and its result.
test("hold Operations carry the producer's identity fields", async () => {
  const { g } = gateway({ servers: { ...SERVERS,
    other: { kind: "instance", instanceId: 23, label: "Other", url: "http://127.0.0.1:41004/", node: "second-node" } } });
  g.setFleetState("stopped");
  const wake = (await g.handle("POST", "/api/v1/instances/19/wake")).body.data;
  await show(g, wake.id);
  const first = (await session(g, "linked")).body.data;
  const second = (await session(g, "other")).body.data;
  for (const op of [wake, first, second]) {
    assert.match(op.id, /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/, "a v4 UUID");
    assert.ok(!Number.isNaN(Date.parse(op.created_at)));
    assert.match(op.created_at, /\+00:00$/, "chrono's RFC 3339 offset");
  }
  assert.equal(new Set([wake.id, first.id, second.id]).size, 3);
  assert.deepEqual([wake.node, first.node, second.node], [NODE, NODE, "second-node"]);
  assert.deepEqual(first.input, { held_id: 1, instance_id: 19, consumer: "phone" },
    "a wake Operation does not advance held_id");
  assert.deepEqual(second.input, { held_id: 2, instance_id: 23, consumer: "phone" });
  for (const op of [first, second]) assert.equal(op.input.consumer_identity, undefined);
  const instances = (await g.handle("GET", "/api/v1/instances")).body.data;
  assert.deepEqual(instances.map((i) => i.node), [NODE, "second-node"], "rows and Operations agree");

  const done = (await show(g, first.id)).body.data;
  assert.equal(done.status, "succeeded");
  assert.deepEqual(Object.keys(done.result).sort(), ["consumer", "instance_id", "session_id"]);
  assert.equal(done.result.instance_id, done.input.instance_id);
  assert.equal(done.result.consumer, done.input.consumer);
  assert.match(done.result.session_id, UUID);
  assert.deepEqual(g.operations().map((op) => op.id), [wake.id, first.id, second.id]);
});

test("a cancelled hold reads cancelled, cannot be cancelled again, and a new read starts again", async () => {
  const t = gateway({ polls: 3 });
  const { g } = t;
  const op = (await session(g, "linked")).body.data;
  const cancel = (id) => g.handle("POST", `/api/v1/operations/${id}/cancel`);
  const accepted = await cancel(op.id);
  assert.equal(accepted.status, 202);
  assert.equal(accepted.body.data.status, "running", "the run stops at its next step");
  const ended = (await show(g, op.id)).body.data;
  assert.equal(ended.status, "cancelled");
  assert.equal(ended.error_code, CANCELLED_CODE);
  assert.equal(ended.error, CANCELLED_ERROR);
  assert.equal(ended.result, null);
  assert.equal(ended.poll_after_seconds, null);
  assert.deepEqual(ended.progress.map((p) => p.state), ["cancelled"]);
  const again = await cancel(op.id);
  assert.deepEqual([again.status, again.body.error.code], [409, "operation.already_finished"]);
  const unknown = await cancel("00000000-0000-4000-8000-000000000099");
  assert.deepEqual([unknown.status, unknown.body.error.code], [404, "not_found"]);
  const next = (await session(g, "linked")).body.data;
  assert.notEqual(next.id, op.id, "a cancelled hold is not replayed");
  assert.equal(next.input.held_id, 2);
  assert.equal(g.state.sleepingConnectionAttempts, 0);
  assertNoSecrets(t);
});

test("a refused environment answers every read until allowed, and starts no Operation", async () => {
  const t = gateway();
  const { g } = t;
  const details = { consumer_node: { name: "phone" }, serving_node: { name: NODE } };
  g.refuse("linked", 403, "node_access.required", "Node access is required.", details);
  for (let i = 0; i < 3; i++) {
    const answer = await session(g, "linked");
    assert.equal(answer.status, 403);
    assert.deepEqual(answer.body.error, { code: "node_access.required", message: "Node access is required.", details });
  }
  assert.deepEqual(g.operations(), [], "a refusal starts no hold");
  assert.equal((await session(g, "primary")).status, 200, "only that environment is refused");
  g.allow("linked");
  assert.equal((await session(g, "linked")).status, 202);
  assertNoSecrets(t);
});

// The session route's refusals the iPhone app must handle; the first four are in conn-session.json.
const REFUSALS = [
  [409, "conn.session_pending", "Node access is changing. Read again."],
  [409, "conn.environment_unavailable", "instance 19 is stopped"],
  [409, "conn.admin_session_expired", "Orbit Gateway's admin session was rejected"],
  [502, "conn.session_failed", "the node answered no session"],
  [403, "node_access.required", "Node access is required."],
  [403, "peer.identity_unknown", "Active WireGuard peer identity required."],
];

test("terminal session refusals keep their wire codes", async () => {
  const { g } = gateway();
  const path = "/api/v1/conn/environments/linked/session";
  const cases = REFUSALS;
  for (const [status, code, message] of cases) {
    g.inject("GET", path, status, code, message,
      code === "node_access.required"
        ? { consumer_node: { name: "phone" }, serving_node: { name: "fixture-node" } } : undefined);
  }
  for (const [status, code, message] of cases) {
    const answer = await g.handle("GET", path);
    assert.equal(answer.status, status);
    assert.equal(answer.body.error.code, code);
    assert.equal(answer.body.error.message, message);
  }
  assert.equal((await g.handle("GET", path)).status, 202, "injections are used once each");
  const missing = await session(g, "nowhere");
  assert.deepEqual([missing.status, missing.body.error.code], [404, "not_found"]);
  g.setFleetState("removed");
  assert.equal((await session(g, "linked")).status, 404, "a removed Instance has no environment");
});

test("operation:show refuses unknown and malformed ids with 404 not_found", async () => {
  const { g } = gateway();
  for (const id of ["00000000-0000-4000-8000-000000000099", "42", "not-a-uuid"]) {
    const answer = await show(g, id);
    assert.deepEqual([answer.status, answer.body.error.code], [404, "not_found"]);
  }
});

test("wake records an instance.wake Operation that wakes the Instance", async () => {
  const { g } = gateway();
  g.setFleetState("stopped");
  const started = await g.handle("POST", "/api/v1/instances/19/wake");
  assert.equal(started.status, 202);
  assert.equal(started.body.data.kind, "instance.wake");
  assert.deepEqual(started.body.data.input, { instance_id: 19 });
  assert.equal(g.state.sleepingConnectionAttempts, 1);
  assert.equal((await show(g, started.body.data.id)).body.data.status, "succeeded");
  assert.equal(g.state.fleetState, "running");
  for (const id of ["20", "019", "x"]) {
    const answer = await g.handle("POST", `/api/v1/instances/${id}/wake`);
    assert.deepEqual([answer.status, answer.body.error.code], [404, "not_found"]);
  }
});

test("retired discovery and pairing routes answer 404 and are counted", async () => {
  const { g } = gateway();
  for (const [method, path] of [
    ["GET", "/api/v1/conn/environments"],
    ["POST", "/api/v1/conn/environments/linked/pairings"],
    ["GET", "/api/v1/conn/projects/7/branches"],
  ]) {
    const answer = await g.handle(method, path);
    assert.deepEqual([answer.status, answer.body.error.code], [404, "not_found"]);
  }
  assert.equal(g.state.retiredCalls.length, 3);
  assert.equal((await g.handle("GET", "/api/v1/unknown")).status, 404);
  assert.equal(g.state.retiredCalls.length, 3, "an unknown route is not a retired one");
});

test("toResponse keeps status, headers and JSON", async () => {
  const response = toResponse({ status: 200, body: { data: 1 }, headers: { "cache-control": "no-store" } });
  assert.equal(response.status, 200);
  assert.equal(response.headers.get("cache-control"), "no-store");
  assert.deepEqual(await response.json(), { data: 1 });
  assert.equal(await toResponse({ status: 403, body: null, headers: {} }).text(), "");
});

// The shared contract fixture at the monorepo root, which Orbit's handlers and conn-gateway-api
// also check. Ids, timestamps, row ids, consumer names and messages are minted or worded per run,
// so those compare by type; every key, status, kind, code and fixed value compares exactly.
const CONTRACT = JSON.parse(readFileSync(
  new URL("../../../../contracts/conn-session.json", import.meta.url), "utf8"));
const EXACT = new Set(["kind", "status", "error_code", "token_type", "expires_at", "poll_after_seconds", "code"]);
const kind = (v) => (v === null ? "null" : Array.isArray(v) ? "array" : typeof v);

function sameShape(actual, expected, where) {
  assert.equal(kind(actual), kind(expected), `${where}: type`);
  if (kind(expected) !== "object") return;
  assert.deepEqual(Object.keys(actual).sort(), Object.keys(expected).sort(), `${where}: keys`);
  for (const key of Object.keys(expected)) {
    const at = `${where}.${key}`;
    if (EXACT.has(key)) assert.deepEqual(actual[key], expected[key], at);
    // progress lists live phases; the contract shows none, the fixture one per finished Operation.
    else if (key === "progress") assert.ok(Array.isArray(actual[key]), at);
    else sameShape(actual[key], expected[key], at);
  }
}
function matches(answer, name) {
  const { status, answer: body } = CONTRACT[name];
  assert.equal(answer.status, status, `${name}: HTTP status`);
  sameShape(answer.body, body, name);
}

test("held-session answers match the shared contract fixture (contracts/conn-session.json)", async () => {
  const unserved = Object.keys(CONTRACT).filter((name) => name.startsWith("unregister_"));
  const checked = ["held", "pending", "succeeded", "failed"];
  const refusals = Object.keys(CONTRACT).filter((name) => !checked.includes(name) && !unserved.includes(name));
  assert.deepEqual(refusals.sort(),
    ["admin_session_expired", "environment_unavailable", "session_failed", "session_pending"],
    "a new contract case needs a decision here");

  const { g } = gateway();
  matches(await session(g, "primary"), "held");
  const pending = await session(g, "linked");
  matches(pending, "pending");
  matches(await show(g, pending.body.data.id), "succeeded");
  const heldInstance = await session(g, "linked");
  matches(heldInstance, "held");

  const asleep = gateway();
  asleep.g.setFleetState("stopped");
  const failed = await show(asleep.g, (await session(asleep.g, "linked")).body.data.id);
  matches(failed, "failed");
  assert.match(failed.body.data.error, new RegExp("^" + CONTRACT.failed.answer.data.error_code + ": "));

  const path = "/api/v1/conn/environments/linked/session";
  for (const name of refusals) {
    const { status, answer } = CONTRACT[name];
    const listed = REFUSALS.find(([s, code]) => s === status && code === answer.error.code);
    assert.ok(listed, `${name}: ${status} ${answer.error.code} is not among the fixture's refusals`);
    g.inject("GET", path, ...listed);
    matches(await g.handle("GET", path), name);
  }
});

// The pre-cutover Gateway, kept for replaying old builds only.
test(`${LEGACY_PAIRING_V0}: environment list, pairing links and refused sleeping calls`, async () => {
  const { g } = gateway({ version: LEGACY_PAIRING_V0 });
  assert.deepEqual((await g.handle("GET", "/api/v1/conn/me")).body.data,
    { id: 1, name: "phone", wireguard_ip: "127.0.0.1" });
  const list = (await g.handle("GET", "/api/v1/conn/environments")).body.data;
  assert.deepEqual(list.map((r) => r.environment_id), ["primary", "witness", "linked"]);
  assert.equal(list[2].power_state, "running");
  const pairing = await g.handle("POST", "/api/v1/conn/environments/linked/pairings");
  assert.equal(pairing.body.data.pairing_url, SERVERS.linked.url + "#token=test");
  g.setFleetState("stopped");
  assert.equal((await g.handle("POST", "/api/v1/conn/environments/linked/pairings")).status, 403);
  assert.equal((await g.handle("POST", "/api/v1/instances/19/wake")).status, 403);
  assert.equal(g.state.sleepingConnectionAttempts, 2);
  g.setFleetState("removed");
  assert.deepEqual((await g.handle("GET", "/api/v1/conn/environments")).body.data.map((r) => r.environment_id),
    ["primary", "witness", "witness-alias"]);
  assert.equal((await session(g, "primary")).status, 404, "no held sessions before the cutover");
  assert.equal(g.state.retiredCalls.length, 0);
});
