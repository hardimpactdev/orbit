import assert from "node:assert/strict";
import test from "node:test";

import { assertClaude401Frames, claude401Difference, compareClaude401 } from "./claude-401.mjs";

const station = "Claude could not authenticate. For subscription login, run `claude auth login` on this environment's machine, then start a new thread. For API-key authentication, check this instance's configured credentials.";
const settings = station.replace("For subscription login, run", "Sign in to Claude Code in this provider's settings, or run");
const recovered = "claude result is_error fixture recovered";

function replay() {
  const projection = {
    runs: [{ id: "first", ordinal: 1, status: "failed" }, { id: "next", ordinal: 2, status: "completed" }],
    turnItems: [
      { type: "error", runId: "first", failure: { code: "api_error_401", class: "provider_error", message: station } },
      { type: "assistant_message", runId: "next", text: recovered },
    ],
  };
  return { projections: new Map([["thread", projection]]) };
}

// Like T3, check the message before classification and recovery.
function upstream(expected) {
  return (result) => {
    const { runs, turnItems } = result.projections.get("thread");
    assert.deepEqual(runs.map((run) => run.status), ["failed", "completed"]);
    assert.equal(turnItems[0].failure.message, expected);
    assert.equal(turnItems[0].failure.code, "api_error_401");
    assert.equal(turnItems[0].failure.class, "provider_error");
    assert.equal(turnItems[1].text, recovered);
  };
}

test("the historical fixture passes exactly", () => {
  assert.equal(claude401Difference(compareClaude401(replay(), upstream(station))), null);
});

test("report both full messages and leave the original projection alone", () => {
  const result = replay();
  const diff = claude401Difference(compareClaude401(result, upstream(settings)));
  assert.equal(diff, `T3: ${settings}\n  Station: ${station}`);
  assert.deepEqual(result, replay());
});

test("a missing upstream comparison or incomplete report is not an exact match", () => {
  assert.throws(() => compareClaude401(replay(), () => {}), /Missing T3 assertion/);
  for (const report of [null, {}, { actual: station }, { expected: settings }, { actual: station, expected: "unknown" }]) {
    assert.throws(() => claude401Difference(report), /comparison evidence/);
  }
});

test("the approved difference cannot hide an earlier error or a new T3 expectation", () => {
  const earlier = new Error("failed projection integrity");
  assert.throws(() => compareClaude401(replay(), () => { throw earlier; }), (error) => error === earlier);
  assert.throws(() => compareClaude401(replay(), upstream(settings + " More advice.")));
});

test("require both supported actions and reject settings login even if T3 agrees", () => {
  for (const message of [
    station.split(" For API-key")[0],
    station.replace("run `claude auth login`", "try again"),
    settings,
    undefined,
  ]) {
    const result = replay();
    result.projections.get("thread").turnItems[0].failure.message = message;
    assert.throws(() => compareClaude401(result, upstream(settings)));
  }
});

test("wrong 401 classification, a missing error or bad recovery still fails", () => {
  for (const change of [
    (p) => { p.turnItems[0].failure.code = "api_error_403"; },
    (p) => { p.turnItems[0].failure.class = "usage_limit"; },
    (p) => { p.turnItems.shift(); },
    (p) => { p.runs[1].status = "failed"; },
    (p) => { p.turnItems[1].text = "wrong reply"; },
  ]) {
    const result = replay();
    change(result.projections.get("thread"));
    assert.throws(() => compareClaude401(result, upstream(settings)));
  }
});

test("require the complete, matching host report and the recorded 401", () => {
  const host = { done: true, mismatch: null, cursor: 9, total: 9 };
  const entries = Array.from({ length: 9 }, () => ({}));
  entries[0] = { type: "emit_inbound", frame: { type: "system", subtype: "init", apiKeySource: "none" } };
  entries[1] = { type: "emit_inbound", frame: { type: "result", is_error: true, api_error_status: 401 } };
  assertClaude401Frames(host, entries, {});
  assert.throws(() => assertClaude401Frames(host, entries, { CLAUDE_CONFIG_DIR: "/custom" }));
  for (const report of [
    null, {}, { ...host, done: false }, { ...host, cursor: 8 }, { ...host, total: 8 },
    { ...host, mismatch: {} }, { ...host, mismatch: undefined },
  ]) {
    assert.throws(() => assertClaude401Frames(report, entries, {}));
  }
  entries[0].frame.apiKeySource = "other";
  assert.throws(() => assertClaude401Frames(host, entries, {}));
  entries[0].frame.apiKeySource = "none";
  entries[1].frame.api_error_status = 403;
  assert.throws(() => assertClaude401Frames(host, entries, {}));
});
