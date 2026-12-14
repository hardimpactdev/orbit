import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";

import { reportConformance } from "./conformance.mjs";

const start = { kind: "start", pid: 1, argv: ["app-server"], env: {} };
const request = (method, params) => ({ kind: "in", pid: 1, frame: { method, params } });
const frame = (model) => request("turn/start", { model });
const match = [start, frame("one")];

function capture(t, name, { ok = true, ts = match, rust = match, title = false } = {}) {
  const dir = mkdtempSync(join(tmpdir(), "conn-codex-test-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  for (const [side, entries] of [["ts", ts], ["rust", rust]]) {
    mkdirSync(join(dir, side));
    writeFileSync(join(dir, side, "env.json"), "{}");
    if (entries) writeFileSync(join(dir, side, "stub.ndjson"), entries.map((e) => JSON.stringify(e)).join("\n"));
  }
  const log = title ? [{ kind: "result", output: "Stub title" }] : [{ kind: "call", method: "openSession" }];
  writeFileSync(join(dir, "ts/calls.json"), JSON.stringify({ ok, failure: ok ? null : "fixture crashed", log }));
  writeFileSync(join(dir, "rust/events.json"), "[]");
  writeFileSync(join(dir, "rust/results.json"), JSON.stringify(title ? log : []));
  return { dir, name, title, covers: name };
}

function check(plan, expected, rustStatus = 0) {
  const lines = [];
  const status = reportConformance(plan, rustStatus, (line) => lines.push(line));
  const output = lines.join("\n");
  assert.equal(status, expected, output);
  assert.match(output, [/^ok:/m, /^FAIL:/m, /^INCOMPLETE:/m][expected]);
  return output;
}

test("a failed fixture cannot pass with empty or matching stub logs", (t) => {
  for (const entries of [[], match]) {
    const broken = capture(t, "mcp", { ok: false, ts: entries, rust: entries });
    assert.match(check([broken], 2), /mcp.*fixture crashed/);
  }
});

test("Rust capture failure overrides matching frames", (t) => {
  assert.match(check([capture(t, "simple")], 2, 1), /Rust capture failed/);
});

test("empty selection and missing process or frame evidence are incomplete", (t) => {
  assert.match(check([], 2), /no scenarios/i);
  for (const entries of [null, [], [start], [start, { kind: "in", pid: 1, frame: {} }]]) {
    check([capture(t, "simple", { ts: entries, rust: entries })], 2);
  }
  check([capture(t, "simple", { rust: [] })], 2);
});

test("a frame difference stays visible alongside a missing requested capture", (t) => {
  const different = capture(t, "simple", { rust: [start, frame("two")] });
  const missing = capture(t, "device");
  rmSync(join(missing.dir, "ts/calls.json"));
  const diff = /OPEN +frame turn\/start model: ts="one" rust="two"/;
  assert.match(check([different], 1), diff);
  const mixed = check([missing, different], 2);
  assert.match(mixed, /INCOMPLETE: device: .*calls.json/);
  assert.match(mixed, diff);
  rmSync(join(different.dir, "rust/results.json"));
  assert.match(check([different], 2, 1), diff);
});

function mcpFrames(name, wait, marker = true) {
  const pair = [wait, "delegate_task"];
  const server = { http_headers: { Authorization: "fixture-private" }, tool_timeout_sec: 3900 };
  const config = {
    [`mcp_servers.${name}`]: { ...server, disabled_tools: pair },
    [`mcp_servers.${name}-direct`]: {
      ...server,
      http_headers: { ...server.http_headers, ...(marker && { "t3-direct-tools": "1" }) },
      enabled_tools: pair,
      omit_tools_from: ["code_mode", "deferred"],
    },
  };
  return [start, request("thread/start", { config })];
}

test("renamed MCP servers retain raw identity, context and nested differences", (t) => {
  const ts = mcpFrames("t3-code", "t3_thread_wait");
  const rust = mcpFrames("conn", "conn_thread_wait", false);
  ts.push(request("turn/start", { additionalContext: { t3_code_tools: "tools" } }));
  rust.push(request("turn/start", { additionalContext: { conn_tools: "tools" } }));
  const scenario = capture(t, "device", { ts, rust });
  const output = check([scenario], 1);
  assert.doesNotMatch(output, /fixture-private/);
  for (const key of ["t3-code", "conn", "t3-code-direct", "conn-direct"]) {
    assert.ok(output.includes(`OPEN  frame thread/start config.mcp_servers.${key}:`));
  }
  assert.match(output, /disabled_tools\[0\]: ts="t3_thread_wait" rust="conn_thread_wait"/);
  assert.match(output, /enabled_tools\[0\]: ts="t3_thread_wait" rust="conn_thread_wait"/);
  assert.match(output, /http_headers\.t3-direct-tools: .*rust=<absent>/);
  assert.match(output, /additionalContext\.t3_code_tools/);
  assert.match(output, /additionalContext\.conn_tools/);
  assert.match(output, /0 known, 9 open/);
  const missing = capture(t, "mcp", { ts: null });
  assert.match(check([scenario, missing], 2), /http_headers\.t3-direct-tools/);
});

test("changing, clearing, removing or expanding the direct pair is visible under the rename", (t) => {
  const ts = mcpFrames("t3-code", "t3_thread_wait");
  const rust = mcpFrames("conn", "conn_thread_wait");
  const direct = rust[1].frame.params.config["mcp_servers.conn-direct"];
  const report = () => check([capture(t, "mcp", { ts, rust })], 1);
  assert.match(report(), /0 known, 6 open/);
  direct.enabled_tools.push("unexpected");
  assert.match(report(), /enabled_tools\[2\]: ts=<absent> rust="unexpected"/);
  direct.enabled_tools = ["conn_thread_wait", "unexpected"];
  assert.match(report(), /enabled_tools\[1\]: ts="delegate_task" rust="unexpected"/);
  direct.enabled_tools = [];
  const cleared = report();
  assert.match(cleared, /enabled_tools\[1\]: ts="delegate_task" rust=<absent>/);
  assert.match(cleared, /0 known, 7 open/);
  delete direct.enabled_tools;
  assert.match(report(), /enabled_tools\[1\]: ts="delegate_task" rust=<absent>/);
  direct.permissions = { allow: true };
  assert.match(report(), /\.permissions:/);
});

test("MCP header changes compare exactly without printing values or missing frame contents", (t) => {
  const ts = mcpFrames("t3-code", "t3_thread_wait");
  const rust = mcpFrames("conn", "conn_thread_wait");
  rust[1].frame.params.config["mcp_servers.conn-direct"].http_headers.Authorization = "other-private";
  const output = check([capture(t, "mcp", { ts, rust })], 1);
  assert.match(output, /http_headers\.Authorization: ts=<redacted> rust=<redacted>/);
  assert.doesNotMatch(output, /fixture-private|other-private/);
  assert.doesNotMatch(check([capture(t, "device", { ts, rust: match })], 1), /fixture-private/);
});

test("only unmatched, corresponding MCP names get an extra comparison", (t) => {
  const ts = mcpFrames("t3-code", "t3_thread_wait");
  const rust = mcpFrames("conn", "t3_thread_wait");
  const report = () => check([capture(t, "mcp", { ts, rust })], 1);
  check([capture(t, "mcp", { ts, rust: ts })], 0);
  assert.match(report(), /0 known, 4 open/);
  const config = rust[1].frame.params.config;
  config["mcp_servers.other-direct"] = { enabled_tools: [] };
  delete config["mcp_servers.conn-direct"];
  assert.match(report(), /0 known, 4 open/);
  config["mcp_servers.t3-code-direct"] = ts[1].frame.params.config["mcp_servers.t3-code-direct"];
  config["mcp_servers.conn-direct"] = { enabled_tools: [] };
  assert.match(report(), /0 known, 4 open/);
});

test("a recording needs expected frames even when both captures match", (t) => {
  const scenario = capture(t, "rec-simple");
  scenario.recording = true;
  const transcript = join(scenario.dir, "transcript.json");
  writeFileSync(transcript, JSON.stringify({ entries: [] }));
  assert.match(check([scenario], 2), /recording has no expected frames/);
  writeFileSync(transcript, JSON.stringify({ entries: [{ type: "expect_outbound", frame: frame("one").frame }] }));
  assert.match(check([scenario], 0), /recorded frames matched: 1\/1 TS, 1\/1 Rust/);
});

test("matching captures can include an expected protocol error", (t) => {
  const entries = [...match, { kind: "in", pid: 1, frame: { id: 2, error: { code: -32601 } } }];
  check([capture(t, "simple", { ts: entries, rust: entries })], 0);
});

test("title generation uses CLI evidence instead of app-server frames", (t) => {
  const entries = [
    { ...start, argv: ["mcp", "list"] }, { kind: "mcp-list" },
    { ...start, argv: ["exec", "-"] }, { kind: "exec", stdin: "prompt", schema: "{}" },
  ];
  check([capture(t, "titleListed", { title: true, ts: entries, rust: entries })], 0);
  check([capture(t, "titleListed", { title: true, ts: [start], rust: [start] })], 2);
});
