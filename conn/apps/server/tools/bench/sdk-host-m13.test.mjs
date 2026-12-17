// Unit tests and same-clock serialization proof for M1.3:
//   - Claude sdk-host compact delta pipe (`extractFastDelta`)
//   - Linux `cgroup.procs` process tracking (`parseCgroupV2Path`, `resolveDedicatedCgroupProcsPath`, `killCgroupStragglers`)
import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import test from "node:test";

// Stub @anthropic-ai/claude-agent-sdk so pure helpers in drivers/claude.mjs can be imported
// and tested in sealed checkouts without `npm ci`.
registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier === "@anthropic-ai/claude-agent-sdk") {
      return { url: "data:text/javascript,export const forkSession=()=>{};export const getSessionMessages=()=>{};export const getSubagentMessages=()=>{};export const query=()=>{};export const resolveSettings=()=>{};", shortCircuit: true };
    }
    return nextResolve(specifier, context);
  },
});

const {
  extractFastDelta,
  parseCgroupV2Path,
  resolveDedicatedCgroupProcsPath,
  killCgroupStragglers,
} = await import("../../helpers/sdk-host/drivers/claude.mjs");

test("extractFastDelta extracts root text_delta and thinking_delta and skips non-root/other frames", () => {
  const textMsg = {
    type: "stream_event",
    uuid: "u1",
    session_id: "s1",
    parent_tool_use_id: null,
    event: {
      type: "content_block_delta",
      index: 0,
      delta: { type: "text_delta", text: "hello world" },
    },
  };
  assert.deepEqual(extractFastDelta(textMsg, {}), { index: 0, kind: "t", delta: "hello world" });
  assert.equal(extractFastDelta(textMsg, { CONN_SDK_DELTA_PIPE: "0" }), null);

  const thinkingMsg = {
    type: "stream_event",
    parent_tool_use_id: null,
    event: {
      type: "content_block_delta",
      index: 1,
      delta: { type: "thinking_delta", thinking: "step 1" },
    },
  };
  assert.deepEqual(extractFastDelta(thinkingMsg, {}), { index: 1, kind: "r", delta: "step 1" });

  // Subagent delta must stay on full msg path
  assert.equal(
    extractFastDelta({ ...textMsg, parent_tool_use_id: "toolu_123" }, {}),
    null,
  );
  // User message echo uuid must stay on full msg path
  assert.equal(
    extractFastDelta({ ...textMsg, user_message_uuid: "msg_1" }, {}),
    null,
  );
  // Tool input JSON delta must stay on full msg path
  assert.equal(
    extractFastDelta(
      {
        type: "stream_event",
        parent_tool_use_id: null,
        event: {
          type: "content_block_delta",
          index: 0,
          delta: { type: "input_json_delta", partial_json: "{\"a\":1}" },
        },
      },
      {},
    ),
    null,
  );
});

test("Linux cgroup v2 path parsing, dedicated scope resolution, and straggler cleanup", async () => {
  assert.equal(
    parseCgroupV2Path("0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-t3code-agents-abc123.slice/t3code-claude-t1.scope\n"),
    "/user.slice/user-1000.slice/user@1000.service/app.slice/app-t3code-agents-abc123.slice/t3code-claude-t1.scope",
  );
  assert.equal(parseCgroupV2Path("1:name=systemd:/foo\n"), null);

  const fsMap = new Map([
    [
      "/proc/4200/cgroup",
      "0::/user.slice/app-t3code-agents-abc.slice/t3code-claude-1.scope\n",
    ],
    [
      "/proc/self/cgroup",
      "0::/user.slice/conn-server.service\n",
    ],
    [
      "/sys/fs/cgroup/user.slice/app-t3code-agents-abc.slice/t3code-claude-1.scope/cgroup.procs",
      "4200\n4201\n4202\n",
    ],
  ]);
  const readText = async (p) => {
    const v = fsMap.get(p);
    if (v === undefined) throw new Error(`ENOENT: ${p}`);
    return v;
  };

  // Dedicated .scope distinct from sdk-host -> resolves cgroup.procs
  const procsPath = await resolveDedicatedCgroupProcsPath(4200, {
    platform: "linux",
    env: {},
    readText,
  });
  assert.equal(
    procsPath,
    "/sys/fs/cgroup/user.slice/app-t3code-agents-abc.slice/t3code-claude-1.scope/cgroup.procs",
  );

  // Disabled via toggle -> null (falls back to ps)
  assert.equal(
    await resolveDedicatedCgroupProcsPath(4200, {
      platform: "linux",
      env: { CONN_CGROUP_TRACKER: "0" },
      readText,
    }),
    null,
  );

  // Non-Linux host -> null (falls back to ps)
  assert.equal(
    await resolveDedicatedCgroupProcsPath(4200, {
      platform: "darwin",
      env: {},
      readText,
    }),
    null,
  );

  // Shared cgroup with sdk-host -> refuses to return cgroup.procs (safety invariant)
  fsMap.set("/proc/4200/cgroup", "0::/user.slice/conn-server.service\n");
  assert.equal(
    await resolveDedicatedCgroupProcsPath(4200, {
      platform: "linux",
      env: {},
      readText,
    }),
    null,
  );

  // Straggler killer kills only non-excluded PIDs
  const killed = [];
  const count = await killCgroupStragglers(procsPath, {
    excludePids: [process.pid, 4200],
    readText,
    killPid: (pid, sig) => killed.push([pid, sig]),
  });
  assert.equal(count, 2);
  assert.deepEqual(killed, [
    [4201, "SIGKILL"],
    [4202, "SIGKILL"],
  ]);
});

test("M1.3 Node-side serialization benchmark: compact delta pipe vs legacy msg envelope", () => {
  const N = 2000;
  const sample = {
    type: "stream_event",
    uuid: "00000000-0000-4000-8000-000000000001",
    session_id: "sess-bench-1",
    parent_tool_use_id: null,
    event: {
      type: "content_block_delta",
      index: 0,
      delta: { type: "text_delta", text: "fn demo() {}" },
    },
  };

  let compactBytes = 0;
  const t0 = process.hrtime.bigint();
  for (let i = 0; i < N; i++) {
    const fd = extractFastDelta(sample, {});
    const line = JSON.stringify({ ch: "sdk", t: "d", s: "q1", i: fd.index, k: fd.kind, d: fd.delta });
    compactBytes += Buffer.byteLength(line);
  }
  const compactMs = Number(process.hrtime.bigint() - t0) / 1e6;

  let legacyBytes = 0;
  const t1 = process.hrtime.bigint();
  for (let i = 0; i < N; i++) {
    const line = JSON.stringify({
      ch: "sdk",
      t: "msg",
      driver: "claude",
      instanceId: "claudeAgent",
      sessionId: "q1",
      m: sample,
    });
    legacyBytes += Buffer.byteLength(line);
  }
  const legacyMs = Number(process.hrtime.bigint() - t1) / 1e6;

  console.log(
    `M1.3_NODE_SERIALIZE_BENCH tokens=${N} compact_ms=${compactMs.toFixed(2)} legacy_ms=${legacyMs.toFixed(2)} speedup=${(legacyMs / Math.max(compactMs, 0.001)).toFixed(2)}x compact_bytes=${compactBytes} legacy_bytes=${legacyBytes} byte_reduction=${(legacyBytes / compactBytes).toFixed(2)}x`,
  );
  assert.ok(compactBytes * 4 < legacyBytes);
});
