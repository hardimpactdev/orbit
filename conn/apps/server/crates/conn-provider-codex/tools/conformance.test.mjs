import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";

import reviewed from "../testdata/mcp-context.json" with { type: "json" };
import { reportConformance } from "./conformance.mjs";

const start = { kind: "start", pid: 1, argv: ["app-server"], env: {} };
const request = (method, params) => ({ kind: "in", pid: 1, frame: { method, params } });
const frame = (model) => request("turn/start", { model });
const match = [start, frame("one")];

const versions = { ts: "0.1.16", rust: "0.1.10" };
const parent = (side) => ({ HOME: `/private-${side}`, PATH: `/harness-${side}:/usr/bin` });

function capture(t, name, { ok = true, ts = match, rust = match, title = false } = {}) {
  const dir = mkdtempSync(join(tmpdir(), "conn-codex-test-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  for (const [side, entries] of [["ts", ts], ["rust", rust]]) {
    mkdirSync(join(dir, side));
    writeFileSync(join(dir, side, "env.json"), JSON.stringify(["mcp", "device"].includes(name) ? parent(side) : {}));
    if (entries) writeFileSync(join(dir, side, "stub.ndjson"), entries.map((e) => JSON.stringify(e)).join("\n"));
  }
  const log = title ? [{ kind: "result", output: "Stub title" }] : [{ kind: "call", method: "openSession" }];
  if (!title) {
    if (["mcp", "device"].includes(name) && ts?.[1]?.frame?.params?.clientInfo?.version !== "0.1.13") {
      log.push({ kind: "call", method: "supportsRestartSteerReceipts", input: null });
    }
    log.push({ kind: "call", method: "ensureThread" });
    log.push({ kind: "call", method: "normalizeThreadLoadModelSelection" });
    log.push({ kind: "call", method: "startTurn" });
    log.push({ kind: "event", event: { type: "turn.terminal", status: "completed" } });
    log.push({ kind: "call", method: "hasPendingBackgroundWorkForThread" });
  }
  writeFileSync(join(dir, "ts/calls.json"), JSON.stringify({ ok, failure: ok ? null : "fixture crashed", log }));
  writeFileSync(join(dir, "rust/events.json"), JSON.stringify([{ type: "turn.terminal", status: "completed" }]));
  writeFileSync(join(dir, "rust/results.json"), JSON.stringify(title ? log : []));
  return { dir, name, title, covers: name };
}

function check(plan, expected, rustStatus = 0, declared = versions) {
  const lines = [];
  const status = reportConformance(plan, rustStatus, (line) => lines.push(line), () => declared);
  const output = lines.join("\n");
  assert.equal(status, expected, output);
  assert.match(output, [/^ok:/m, /^FAIL:/m, /^INCOMPLETE:/m][expected]);
  return output;
}

test("a failed fixture cannot pass with empty or matching stub logs", (t) => {
  for (const entries of [[], match]) {
    const broken = capture(t, "mcp", { ok: false, ts: entries, rust: entries });
    assert.match(check([broken], 2), /mcp.*TS capture failed/);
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

function fixture(side, device) {
  const ts = side === "ts";
  const name = ts ? "t3-code" : "conn";
  const prefix = ts ? "t3_code_" : "conn_";
  const env = parent(side);
  env.PATH += `:${env.HOME}/.local/bin`;
  const clientInfo = { name: "T3 Code", title: "T3 Code", version: versions[side] };
  const pair = [ts ? "t3_thread_wait" : "conn_thread_wait", "delegate_task"];
  const server = { http_headers: { Authorization: "fixture-private" }, tool_timeout_sec: 3900 };
  const config = {
    [`mcp_servers.${name}`]: { ...server, disabled_tools: [...pair] },
    [`mcp_servers.${name}-direct`]: {
      ...server,
      http_headers: { ...server.http_headers, "t3-direct-tools": "1" },
      enabled_tools: pair,
      omit_tools_from: ["code_mode", "deferred"],
    },
  };
  // Supply the two literal sides of the hand-written fixture. Never use
  // a conversion from the other product or from the running provider.
  const text = (parts) => parts.map((p) => typeof p === "string" ? p : p[ts ? 0 : 1]).join("");
  const additionalContext = {};
  for (const key of ["orchestration_01", "orchestration_02", "orchestration_03", "runtime", "tools"]) {
    const suffix = device && key === "tools" ? text(reviewed.device) : "";
    additionalContext[prefix + key] = { kind: "application", value: text(reviewed[key]) + suffix };
  }
  const entries = [
    { ...start, env },
    request("initialize", { clientInfo, capabilities: { experimentalApi: true } }),
    request("initialized"),
    request("config/read", { includeLayers: false }),
    request("thread/start", { config, threadSource: "user" }),
    request("thread/name/set", { name: "test" }),
    request("config/read", { includeLayers: false }),
    request("turn/start", { additionalContext, model: "gpt-6-luna" }),
    { kind: "runtime_exit", pid: 1, status: "success" },
  ];
  return { entries, env, config, direct: config[`mcp_servers.${name}-direct`], clientInfo, additionalContext };
}

function comparison(t, name = "mcp") {
  const ts = fixture("ts", name === "device");
  const rust = fixture("rust", name === "device");
  const scenario = () => capture(t, name, { ts: ts.entries, rust: rust.entries });
  return { ts, rust, scenario, report: (exit = 1) => check([scenario()], exit) };
}

test("complete MCP fixtures separate the redacted raw pairs from failures", (t) => {
  for (const name of ["mcp", "device"]) {
    const { rust, report, scenario } = comparison(t, name);
    const ok = report(0);
    assert.match(ok, /7\/7 frames .*0 known, 0 open, 18 raw/);
    assert.match(ok, /RAW +env PATH/);
    assert.match(ok, /Orbit grants and destination threads/);
    assert.match(ok, /without a forge exception/);
    assert.equal(ok.includes("main-thread operation only"), name === "device");
    assert.match(ok, /RAW +frame initialize clientInfo.version: ts="0.1.16" rust="0.1.10"/);
    assert.equal(ok.match(/RAW +frame turn\/start additionalContext\./g).length, 10);
    for (const key of ["t3-code", "conn", "t3-code-direct", "conn-direct"]) {
      assert.ok(ok.includes(`RAW   frame thread/start config.mcp_servers.${key}:`));
    }
    for (const list of ["disabled_tools", "enabled_tools"]) {
      assert.ok(ok.includes(`${list}[0]: ts="t3_thread_wait" rust="conn_thread_wait"`));
    }
    delete rust.direct.http_headers["t3-direct-tools"];
    assert.match(report(), /OPEN .*http_headers\.t3-direct-tools: .*rust=<absent>/);
    assert.match(check([scenario(), capture(t, "mcp", { ts: null })], 2), /http_headers\.t3-direct-tools/);
  }
});

test("tool roles, order, omissions, permissions and server identities stay exact", (t) => {
  const { rust, ts, report } = comparison(t);
  const { direct, config } = rust;
  direct.enabled_tools.push("unexpected");
  assert.match(report(), /enabled_tools\[2\]: ts=<absent> rust="unexpected"/);
  direct.enabled_tools = ["conn_thread_wait", "unexpected"];
  assert.match(report(), /enabled_tools\[1\]: ts="delegate_task" rust="unexpected"/);
  direct.enabled_tools = [];
  assert.match(report(), /enabled_tools\[1\]: ts="delegate_task" rust=<absent>/);
  delete direct.enabled_tools;
  assert.match(report(), /enabled_tools\[1\]: ts="delegate_task" rust=<absent>/);
  direct.enabled_tools = ["delegate_task", "conn_thread_wait"];
  assert.match(report(), /OPEN .*enabled_tools\[0\]/);
  direct.enabled_tools = ["t3_thread_wait", "delegate_task"];
  assert.match(report(), /OPEN .*enabled_tools\[0\]/);
  direct.enabled_tools[0] = "conn_thread_wait";
  direct.permissions = { allow: true };
  assert.match(report(), /OPEN .*\.permissions:/);
  delete direct.permissions;
  direct.omit_tools_from.reverse();
  assert.match(report(), /OPEN .*omit_tools_from\[0\]/);
  direct.omit_tools_from.reverse();
  config["mcp_servers.t3-code-direct"] = ts.direct;
  assert.match(report(), /OPEN .*identity/);
  delete config["mcp_servers.conn-direct"];
  assert.match(report(), /OPEN .*identity/);
  delete config["mcp_servers.t3-code-direct"];
  config["mcp_servers.other-direct"] = direct;
  assert.match(report(), /OPEN .*mcp_servers.other-direct/);
});

test("header, body and private path values stay out of reports even with missing frames", (t) => {
  const { rust, report } = comparison(t);
  rust.direct.http_headers.Authorization = "other-private";
  rust.additionalContext.conn_tools.value = "private-instruction";
  rust.env.PATH = "/private-search";
  rust.env.API_KEY = "private-env";
  const output = report();
  assert.match(output, /http_headers\.Authorization: ts=<redacted> rust=<redacted>/);
  assert.doesNotMatch(output, /private|harness-rust|harness-ts/);
  rust.entries.splice(4, 1);
  assert.doesNotMatch(report(2), /private/);
});

test("PATH requires the exact parent order and only its own HOME suffix", (t) => {
  for (const bad of ["/usr/bin:/harness-rust:/private-rust/.local/bin", "/harness-rust:/usr/bin",
    "/harness-rust:/usr/bin:/private-ts/.local/bin", "/harness-rust:/usr/bin:/private-rust/.local/bin:/extra"]) {
    const { rust, report } = comparison(t);
    rust.env.PATH = bad;
    assert.match(report(), /OPEN +env PATH/);
  }
  const { ts, rust, report } = comparison(t);
  rust.env.PATH = ts.env.PATH;
  assert.match(report(), /OPEN +env PATH/);
});

test("each fresh initialization needs its own declared version even when both agree", (t) => {
  const { ts, rust, report, scenario } = comparison(t);
  ts.clientInfo.version = "0.1.13";
  check([scenario()], 0, 0, { ...versions, ts: "0.1.13" });
  ts.clientInfo.version = versions.ts;
  for (const value of [versions.ts, "0.1.99", "", 10, {}, null, undefined]) {
    rust.clientInfo.version = value;
    assert.match(report(), /OPEN +client-version initialize rust/);
  }
  ts.clientInfo.version = versions.rust;
  rust.clientInfo.version = versions.ts;
  assert.equal(report().match(/OPEN +client-version/g).length, 2);
  for (const declared of [{ ts: versions.ts }, { rust: versions.rust }, { ...versions, ts: "invalid" }]) {
    assert.match(check([scenario()], 2, 0, declared), /version declaration/);
  }
  rust.entries.splice(1, 1);
  assert.match(report(2), /missing initialize/);
});

test("a later process is checked independently and old recordings retain their rules", (t) => {
  const { ts, rust, report } = comparison(t);
  for (const side of [ts, rust]) side.entries.push(...structuredClone(side.entries).map((e) => ({ ...e, pid: 2 })));
  rust.entries[10].frame.params.clientInfo.version = versions.ts;
  assert.match(report(), /OPEN +client-version initialize rust/);
  const init = request("initialize", { clientInfo: { version: "0.0.1" } });
  const rec = capture(t, "rec-simple", { ts: [start, init], rust: [start, init] });
  rec.recording = true;
  writeFileSync(join(rec.dir, "transcript.json"), JSON.stringify({ entries: [{ type: "expect_outbound", frame: init.frame }] }));
  check([rec], 0, 0, {});
});

test("instruction changes, missing data, extra keys, wrong identity and order fail", (t) => {
  for (const change of [
    (c) => { c.conn_orchestration_01.value += " changed"; },
    (c) => { c.conn_orchestration_02.value = "Use `t3_thread_read`"; },
    (c) => { c.conn_orchestration_03.kind = "developer"; },
    (c) => { c.conn_runtime.value = c.conn_runtime.value.replace("gpt-6-luna", "model-b"); },
    (c) => { c.conn_tools.value = c.conn_tools.value.replace("device_open", "device_close"); },
    (c) => { delete c.conn_tools.value; },
    (c) => { delete c.conn_runtime; },
    (c) => { c.conn_tools.data = { permissions: true }; },
    (c) => { c.conn_other = c.conn_tools; },
    (c) => { const r = c.conn_runtime; delete c.conn_runtime; c.conn_runtime = r; },
  ]) {
    const { rust, report } = comparison(t, "device");
    change(rust.additionalContext);
    assert.match(report(), /OPEN .*additionalContext/);
  }
});

test("matching the wrong product or omitting both device sections is not equivalent", (t) => {
  const { ts, rust, report } = comparison(t, "device");
  const a = ts.additionalContext;
  const b = rust.additionalContext;
  a.t3_code_runtime.value = b.conn_runtime.value;
  assert.match(report(), /OPEN .*conn_runtime.value/);
  a.t3_code_tools.value = "## T3 Code browser";
  b.conn_tools.value = "## Conn browser";
  assert.match(report(), /OPEN .*conn_tools.value/);
});

test("capabilities, protocol data and frame order remain visible", (t) => {
  for (const change of [
    (e) => { e[1].frame.params.capabilities.experimentalApi = false; },
    (e) => { e[1].frame.params.clientInfo.name = "Conn"; },
    (e) => { e[1].frame.params["clientInfo.version"] = "0.1.10"; },
    (e) => { e[4].frame.params.threadSource = "subagent"; },
    (e) => { e[7].frame.params.model = "model-b"; },
    (e) => { e[2].frame.error = { code: -1 }; },
    (e) => { [e[2], e[3]] = [e[3], e[2]]; },
  ]) {
    const { rust, report } = comparison(t);
    change(rust.entries);
    assert.match(report(), /OPEN /);
  }
});

test("truncated, crashed and corrupt captures are incomplete and do not echo JSON", (t) => {
  const { rust, scenario, report } = comparison(t);
  rust.entries.at(-1).status = "crash";
  assert.match(report(2), /missing successful stub exit/);
  rust.entries.pop();
  assert.match(report(2), /missing successful stub exit/);
  const broken = scenario();
  writeFileSync(join(broken.dir, "rust/events.json"), "[]");
  assert.match(check([broken], 2), /missing single completed Rust turn/);
  writeFileSync(join(broken.dir, "rust/stub.ndjson"), "private-invalid-json");
  assert.doesNotMatch(check([broken], 2), /private/);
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

test("every reviewed difference is required, including lines present on only one side", (t) => {
  for (const [section, parts] of Object.entries(reviewed)) {
    const key = section === "device" ? "tools" : section;
    for (const pair of parts.filter(Array.isArray)) {
      const { ts, rust, report } = comparison(t, "device");
      for (const [entry, clause] of [
        [ts.additionalContext["t3_code_" + key], pair[0]],
        [rust.additionalContext["conn_" + key], pair[1]],
      ]) {
        if (clause) {
          assert.ok(entry.value.includes(clause));
          entry.value = entry.value.replace(clause, "");
        }
      }
      assert.match(report(), /OPEN .*additionalContext.*\.value: .*reviewed fragment/);
    }
  }
});

test("changes to delegation, routing, visuals, PR rules and device operation stay open", (t) => {
  for (const [key, from, to] of [
    ["conn_orchestration_01", "already-requested children", "new children"],
    ["t3_code_orchestration_01", "children past native slots", "all children"],
    ["conn_orchestration_02", "destination environment's", "local environment's"],
    ["conn_orchestration_02", "never fetch", "fetch"],
    ["t3_code_orchestration_02", "t3_thread_handoff", "t3_thread_send"],
    ["t3_code_orchestration_02", "t3_theme_read", "t3_theme_set"],
    ["t3_code_orchestration_02", "t3_mcp_server_update", "other_tool"],
    ["t3_code_orchestration_02", "sidebar thread rows", "sidebar menus"],
    ["conn_orchestration_03", "10 MiB", "15 MiB"],
    ["t3_code_orchestration_03", "unresized", "resized"],
    ["conn_runtime", "Call watch_pull_request", "Call mcp_conn_watch_pull_request"],
    ["conn_runtime", "not gh or cafe", "unless the user asks"],
    ["t3_code_runtime", "unless the user asks", "whenever possible"],
    ["conn_runtime", "gpt-6-luna", "gpt-6-luna with high reasoning effort"],
    ["conn_tools", "only when you intend to press Enter", "every time"],
    ["conn_tools", "main thread", "child thread"],
    ["conn_tools", "two delivered inputs", "three delivered inputs"],
    ["t3_code_tools", "tell the child", "tell the parent"],
    ["t3_code_tools", "device_screenshot", "device_close"],
  ]) {
    const { ts, rust, report } = comparison(t, "device");
    const entry = ts.additionalContext[key] ?? rust.additionalContext[key];
    assert.ok(entry.value.includes(from), key);
    entry.value = entry.value.replace(from, to);
    assert.match(report(), /OPEN .*additionalContext.*\.value:/);
  }
});

test("identical omissions, duplicates and extra wording cannot pass on either side", (t) => {
  for (const [key, change] of [
    ["orchestration_02", (s) => s.split("\n").filter((line) => !line.includes("request_secret")).join("\n")],
    ["orchestration_03", (s) => s.split("\n").slice(0, -1).join("\n")],
    ["runtime", (s) => s.replace("Call watch_pull_request", "")],
    ["tools", (s) => s.replace("device_screenshot", "device_screenshot device_screenshot")],
    ["tools", (s) => s + "\nprivate-extra-wording"],
    ["tools", (s) => s + "é".repeat(1200)],
  ]) {
    const { ts, rust, report } = comparison(t, "device");
    for (const entry of [ts.additionalContext["t3_code_" + key], rust.additionalContext["conn_" + key]]) {
      const original = entry.value;
      entry.value = change(original);
      assert.notEqual(entry.value, original);
    }
    const output = report();
    assert.match(output, /OPEN .*additionalContext.*\.value:/);
    assert.doesNotMatch(output, /private-extra-wording/);
  }
});

test("matched truncations and missing TS terminal evidence override visible differences", (t) => {
  for (const index of [2, 3, 5, 6, 7]) {
    const { ts, rust, report } = comparison(t);
    for (const side of [ts, rust]) side.entries.splice(index, 1);
    assert.match(report(2), /INCOMPLETE: mcp: ts missing/);
  }
  const { ts, rust, scenario } = comparison(t);
  ts.env.PATH = parent("ts").PATH;
  rust.env.PATH = parent("rust").PATH;
  assert.match(check([scenario()], 1), /OPEN +env PATH/);
  const missing = scenario();
  writeFileSync(join(missing.dir, "ts/calls.json"), JSON.stringify({
    ok: true, log: [{ kind: "call", method: "startTurn" }],
  }));
  const output = check([missing], 2);
  assert.match(output, /missing single completed TS turn/);
  assert.match(output, /OPEN +env PATH/);
});

test("unexpected adapter calls fail without printing their arguments or names", (t) => {
  const { scenario } = comparison(t);
  const plan = scenario();
  const path = join(plan.dir, "ts/calls.json");
  const calls = JSON.parse(readFileSync(path, "utf8"));
  const [read] = calls.log.splice(1, 1);
  writeFileSync(path, JSON.stringify(calls));
  assert.match(check([plan], 2), /missing or unreviewed TS adapter call/);
  calls.log.splice(1, 0, read);
  for (const change of [{ input: "private-input" }, { method: "private-method" }]) {
    calls.log[1] = { ...read, ...change };
    writeFileSync(path, JSON.stringify(calls));
    const output = check([plan], 2);
    assert.match(output, /unreviewed TS adapter call/);
    assert.doesNotMatch(output, /private-/);
  }
});

test("identical protocol or permission changes cannot hide behind product names", (t) => {
  for (const change of [
    (side) => side.direct.enabled_tools.pop(),
    (side) => side.direct.enabled_tools.push("new_tool"),
    (side) => { Object.values(side.additionalContext)[0].permissions = true; },
    (side) => side.entries.splice(3, 0, request("unexpected", {})),
  ]) {
    const { ts, rust, report } = comparison(t, "device");
    change(ts);
    change(rust);
    assert.match(report(), /OPEN /);
  }
});

function recorded(t, method, tsParams, rustParams = tsParams, model = "one") {
  const run = (params) => [start, request(method, params), frame(model)];
  const scenario = capture(t, "rec-simple", { ts: run(tsParams), rust: run(rustParams) });
  const entries = [request(method, {}), frame("one")].map(({ frame }) => ({ type: "expect_outbound", frame }));
  writeFileSync(join(scenario.dir, "transcript.json"), JSON.stringify({ entries }));
  return { ...scenario, recording: true };
}

test("ordinary thread starts match legacy recordings through the next frame", (t) => {
  const user = { threadSource: "user" };
  assert.match(check([recorded(t, "thread/start", user)], 0), /2\/2 TS, 2\/2 Rust/);
  const later = check([recorded(t, "thread/start", user, user, "changed")], 1);
  for (const side of ["ts", "rust"]) assert.match(later, new RegExp(`OPEN +recording-${side} turn/start`));
  const live = check([recorded(t, "thread/start", user, {})], 1);
  assert.match(live, /OPEN +frame thread\/start .*threadSource/);
  assert.match(live, /2\/2 TS, 2\/2 Rust/);
});

test("recordings retain delegated and unknown sources and non-start fields", (t) => {
  for (const [method, threadSource] of [
    ["thread/start", "subagent"],
    ["thread/start", "other"],
    ["thread/start", null],
    ["thread/resume", "user"],
    ["thread/fork", "user"],
  ]) {
    const output = check([recorded(t, method, { threadSource })], 1);
    assert.match(output, /OPEN +recording-ts thread\//);
    assert.match(output, /OPEN +recording-rust thread\//);
  }
});
