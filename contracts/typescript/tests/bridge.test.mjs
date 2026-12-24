// `node --test tests/` (Node 24 strips the imported modules' types). No network: the bridge is a
// fake `fetch`, so these prove what a panel sends and what it accepts, not a live Gateway.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { BridgeError, call, document, scope } from "./harness.mjs";

const fixture = JSON.parse(readFileSync(new URL("../../conn-session.json", import.meta.url), "utf8"));
// What the Gateway answers for `node.action` Operations whose input or result is not an object
// (orbit-gateway-core `operation_show_answers_the_shared_node_action_fixtures`).
const nodeActions = JSON.parse(
  readFileSync(new URL("../../hub-shared-operations/tests/operation-show-node-action.json", import.meta.url), "utf8"),
);
const bridge = { url: "http://127.0.0.1:43123", token: "f".repeat(64) };
const id = "00000000-0000-4000-8000-000000000001";

/** A fake bridge answering one Gateway status and body; records each `/api/send` body. */
function fakeBridge(status, body, { bridgeStatus = 200, truncated = false } = {}) {
  const sent = [];
  const fetch = async (url, init) => {
    sent.push({ url: String(url), init, request: JSON.parse(init.body) });
    const answer = {
      error: null,
      status,
      statusText: "",
      url: "",
      headers: [],
      body: typeof body === "string" ? body : JSON.stringify(body),
      bodyEncoding: "text",
      size: 0,
      truncated,
      durationMs: 1,
    };
    return new Response(JSON.stringify(answer), { status: bridgeStatus });
  };
  return { fetch, sent };
}

const rejectsWith = (promise, code, pattern) =>
  assert.rejects(promise, (error) => {
    assert.ok(error instanceof BridgeError, String(error));
    assert.equal(error.code, code);
    if (pattern) assert.match(error.message, pattern);
    return true;
  });

test("operation-show goes through /api/send to the Gateway URL with the bridge bearer", async () => {
  const { fetch, sent } = fakeBridge(200, fixture.succeeded.answer);
  const answer = await call(bridge, "operation-show", { id }, { fetch });
  assert.equal(answer.status, 200);
  assert.deepEqual(answer.body, fixture.succeeded.answer);
  assert.equal(sent.length, 1);
  assert.equal(sent[0].url, "http://127.0.0.1:43123/api/send");
  assert.equal(sent[0].init.method, "POST");
  assert.equal(sent[0].init.headers.Authorization, `Bearer ${bridge.token}`);
  assert.equal(sent[0].init.redirect, "error");
  assert.equal(sent[0].init.credentials, "omit");
  assert.deepEqual(sent[0].request, {
    method: "GET",
    url: `https://gateway.orbit/api/v1/operations/${id}`,
    headers: [{ name: "Accept", value: "application/json" }],
    body: null,
    timeoutMs: 15000,
  });
});

test("the shared conn.session_hold answers decode: succeeded and failed with error_code", async () => {
  for (const key of ["succeeded", "failed"]) {
    const { fetch } = fakeBridge(fixture[key].status, fixture[key].answer);
    const answer = await call(bridge, "operation-show", { id }, { fetch });
    assert.deepEqual(answer.body, fixture[key].answer);
  }
});

test("node.action answers decode: an array result, a scalar input and an unlisted phase state", async () => {
  for (const key of ["teardown", "scalar_input"]) {
    const { fetch } = fakeBridge(nodeActions[key].status, nodeActions[key].answer);
    const answer = await call(bridge, "operation-show", { id }, { fetch });
    assert.deepEqual(answer.body, nodeActions[key].answer, key);
  }
  const teardown = nodeActions.teardown.answer.data;
  assert.ok(Array.isArray(teardown.result));
  assert.equal(teardown.progress[0].state, "paused");
});

test("documented refusals 403 and 404 decode as the error envelope", async () => {
  for (const [status, code] of [[403, "node_access.required"], [404, "not_found"]]) {
    const { fetch } = fakeBridge(status, { error: { code, message: "refused" } });
    const answer = await call(bridge, "operation-show", { id }, { fetch });
    assert.equal(answer.status, status);
    assert.equal(answer.body.error.code, code);
  }
});

test("the held session is denied before any request, and so is an unknown operation", async () => {
  const { fetch, sent } = fakeBridge(200, fixture.held.answer);
  await rejectsWith(
    call(bridge, "conn-environment-session", { environment: "env-default" }, { fetch }),
    "operation_denied",
    /HTTP-only/,
  );
  await rejectsWith(call(bridge, "conn-me", {}, { fetch }), "operation_unknown");
  await rejectsWith(call(bridge, "__proto__", {}, { fetch }), "operation_unknown");
  assert.equal(sent.length, 0);
});

test("the wake, a write the document publishes with x-orbit-http-only false, is never sent", async () => {
  const { fetch, sent } = fakeBridge(202, { data: {} });
  await rejectsWith(call(bridge, "instance-wake", { instance: "12" }, { fetch }), "operation_unknown");
  assert.equal(sent.length, 0);
  assert.deepEqual(Object.keys(scope.eligible), ["operation-show"]);
  for (const route of Object.values(scope.eligible)) assert.equal(route.method, "GET");
  assert.ok(!JSON.stringify(document).includes("/wake"));
});

test("the export holds no schema or example of a denied operation", () => {
  const text = JSON.stringify(document);
  assert.ok(!text.includes("ConnHeldSession"));
  assert.ok(!text.includes("access_token"));
  assert.ok(!Object.keys(document.paths).includes(scope.denied["conn-environment-session"].path));
});

test("path parameters are encoded into one segment and must be non-empty strings", async () => {
  const { fetch, sent } = fakeBridge(404, { error: { code: "not_found", message: "x" } });
  await call(bridge, "operation-show", { id: "../../conn/me" }, { fetch });
  assert.equal(sent[0].request.url, "https://gateway.orbit/api/v1/operations/..%2F..%2Fconn%2Fme");
  await rejectsWith(call(bridge, "operation-show", { id: "" }, { fetch }), "invalid_parameter");
  await rejectsWith(call(bridge, "operation-show", {}, { fetch }), "invalid_parameter");
});

test("incompatible shapes are refused without echoing the answer", async () => {
  const secret = "held-bearer-should-not-appear";
  // Each wrong shape is refused at the field that breaks the schema, by the schema itself: never
  // by an unsupported keyword or an untyped schema, whatever the wording of the expectation.
  const cases = [
    [{ ...fixture.succeeded.answer.data, status: "done", error: secret }, "/data/status"],
    [{ ...fixture.succeeded.answer.data, poll_after_seconds: "2", error: secret }, "/data/poll_after_seconds"],
    [omit(fixture.failed.answer.data, "error_code"), "/data/error_code"],
    // `input` and `result` take any JSON value, but stay required.
    [omit(fixture.succeeded.answer.data, "result"), "/data/result"],
    [omit(nodeActions.teardown.answer.data, "input"), "/data/input"],
    [{ ...nodeActions.teardown.answer.data, progress: [{ phase: "drain", state: 7, seconds: null }], error: secret }, "/data/progress/0/state"],
  ];
  for (const [data, pointer] of cases) {
    const { fetch } = fakeBridge(200, { data });
    await assert.rejects(call(bridge, "operation-show", { id }, { fetch }), (error) => {
      assert.equal(error.code, "contract_mismatch");
      assert.ok(error.message.startsWith(`operation-show 200: ${pointer}: `), error.message);
      assert.doesNotMatch(error.message, /unsupported|has no type|without items/);
      assert.ok(!error.message.includes(secret));
      return true;
    });
  }
  await rejectsWith(call(bridge, "operation-show", { id }, { fetch: fakeBridge(200, "not json").fetch }), "contract_mismatch");
});

test("undocumented statuses and bridge failures are refused", async () => {
  await rejectsWith(call(bridge, "operation-show", { id }, { fetch: fakeBridge(202, fixture.pending.answer).fetch }), "undocumented_status", /202/);
  await rejectsWith(call(bridge, "operation-show", { id }, { fetch: fakeBridge(500, {}).fetch }), "undocumented_status", /500/);
  await rejectsWith(call(bridge, "operation-show", { id }, { fetch: fakeBridge(200, {}, { bridgeStatus: 403 }).fetch }), "bridge_denied");
  await rejectsWith(call(bridge, "operation-show", { id }, { fetch: fakeBridge(200, fixture.succeeded.answer, { truncated: true }).fetch }), "bridge_failed");
});

function omit(object, key) {
  const { [key]: _, ...rest } = object;
  return rest;
}
