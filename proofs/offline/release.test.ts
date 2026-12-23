import { test, expect } from "bun:test";
import { createHash, randomUUID } from "node:crypto";
import { mkdtempSync, readFileSync, readlinkSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { cargoArgs } from "../build";
import { chart, compareRelease } from "../diff";
import {
  agentFact,
  chartName,
  checkGateway,
  collection,
  firewall,
  firstPort,
  paths,
  releaseFact,
  ruleFact,
  type Cycle,
  type Stage,
  type Transition,
} from "../gateway/release";
import { builtGateway, hash, manifest, sha, testStamp, verifiedBuild } from "../lib/candidates";
import { command } from "../lib/incus";
import { layout, root } from "../lib/world";
import { Events } from "../lib/api";

const exported = chart(chartName);
const digest = (s: string) => createHash("sha256").update(s).digest("hex");
const build_sha = sha();
const binary = (commit: string) => "#!/bin/sh\necho orbit-gateway " + commit + "\n";
const stamp = testStamp(build_sha);
const a = { commit: build_sha, sha256: digest(binary(build_sha)) };
const b = { commit: stamp, sha256: digest(binary(stamp)) };
const candidates = { "orbit-gateway": a.sha256, "orbit-agent": digest("Agent") };
const allowed = "192.0.2.3";

function gateway(pid: number, version: typeof a, bad = false) {
  const ok = { status: "ok", version: version.commit, exit: 0 };
  return {
    pid,
    process: { pid, after: pid, sha256: version.sha256 },
    current: version.commit.slice(0, 12),
    bridge: ok,
    loopback: bad ? { exit: 7 } : ok,
  };
}

function transition(id: number): Transition {
  const rollback = id === 2;
  const failed = id === 3;
  const operation = randomUUID();
  const sha = rollback ? a.commit : b.commit;
  const trigger = rollback ? "rollback" : "deploy";
  const status = failed ? "failed" : "succeeded";
  const outcome = failed ? "switched_back" : "verified";
  const error_code = failed ? "gateway.release_switched_back" : null;
  return {
    post: {
      path: rollback ? collection + "/" + a.commit.slice(0, 12) + "/rollback" : collection,
      body: rollback ? {} : { commit: sha },
      id,
      operation,
      status: 202,
    },
    record: releaseFact(
      {
        id,
        sha,
        previous: (rollback ? b : a).commit.slice(0, 12),
        trigger,
        finished: true,
        outcome,
        error_code,
        phases: { run: { operation_id: operation, status } },
        message: failed
          ? "The previous Gateway is serving again. Gateway did not serve /health at commit " + sha
          : null,
      },
      {
        id: operation,
        kind: "gateway.release",
        node: "gateway",
        status,
        error_code,
        result: { outcome, error_code },
        input: { commit: sha, trigger, restore_database: false },
      },
    ),
    unhealthy: failed ? gateway(104, b, true) : undefined,
    times: { admission_ms: 2, effect_ms: 15, terminal_ms: 50, verify_ms: 60 },
  };
}

function fixture() {
  const processes: Cycle["identity"]["processes"] = [
    { service: "orbit-gateway", pid: 100, sha256: a.sha256 },
    { service: "orbit-agent", pid: 200, sha256: candidates["orbit-agent"] },
  ];
  const cycle: Cycle = {
    chart: chartName,
    build_sha,
    candidates: { ...candidates },
    release: { ...b },
    allowed,
    wrong_digest_rejected: true,
    stages: [],
    identity: {
      build_sha,
      processes,
      digest: digest(JSON.stringify([build_sha, processes])),
      memory_bytes: { gateway: 1, "app-dev": 2, allowed: 3, denied: 4 },
    },
  };
  for (let i = 0; i <= 3; i++) {
    const id = randomUUID();
    const rule_id = 10 + i;
    const port = String(firstPort + i);
    const label = i === 1 ? "sentinel-on-b" : "release-" + i;
    const rule = { port, label, action: "allow", protocol: "tcp", source: allowed };
    const serving = i === 1 ? b : a;
    const terminal = { id, kind: "firewall.allow", node: "app-dev", status: "succeeded" };
    const operation = { ...terminal, rule_id, outcome: "applied" };
    const stage: Stage = {
      gateway: gateway(100 + i, serving),
      broker: {
        pid: 77,
        owner_mode: "0:0:640",
        stale: i ? 0 : 1,
        reloaded: i ? "yes" : "no",
        sha256: digest(i ? "rendered" : "stale"),
      },
      api: {
        version: serving.commit,
        current_sha: serving.commit,
        database_ok: true,
        nats_connected: true,
      },
      agent: { pid: 200, after: 200, sha256: candidates["orbit-agent"] },
      online: true,
      pause: i < 2 ? null : { reason: i === 2 ? "rollback" : "release_failed", record: i },
      transition: i ? transition(i) : undefined,
      prior: cycle.stages.slice(1).map((s) => s.transition!.record),
      action: {
        post: {
          path: firewall,
          status: 202,
          body: { ...rule, source: allowed + "/32" },
          id,
          rule_id,
        },
        operation,
        pong: true,
        transport: "operation.updated",
        event: { ...terminal, subject: "orbit.events.operation.updated", operation: id },
        listener: "connect=0",
        before: "connect=124",
        after: "connect=0",
        denied: "connect=124",
        times: { admission_ms: 1, terminal_ms: 3, effect_ms: 5, verify_ms: 9 },
      },
      rules: [...(cycle.stages.at(-1)?.rules ?? []), { ...rule, id: rule_id, status: "active" }],
      operations: [...(cycle.stages.at(-1)?.operations ?? []), operation],
    };
    cycle.stages.push(stage);
  }
  const outcomes = paths.map((id, i) => ({
    id,
    operation: cycle.stages[i + 1].transition!.post.operation,
    status: i === 2 ? "failed" : "succeeded",
    code: i === 2 ? "gateway.release_switched_back" : "verified",
  }));
  return { ...cycle, outcomes, passed: true };
}

test("release diff accounts for all exported IDs and requires three different executions", () => {
  const receipt = fixture();
  const result = compareRelease(receipt);
  expect(result.errors).toEqual([]);
  expect(result.covered).toEqual(paths);
  expect(result.unexercised).toContain("prepare-failed");
  expect([...result.covered, ...result.unexercised].sort()).toEqual(
    exported.map((o) => o.id).sort(),
  );
  const rows = receipt.outcomes;
  for (const outcomes of [
    rows.slice(0, 2),
    [...rows, rows[1]],
    [...rows, { ...rows[0], id: "fake" }],
    [{ ...rows[0], status: "failed" }, ...rows.slice(1)],
    [{ ...rows[0], code: "switched_back" }, ...rows.slice(1)],
    [{ ...rows[0], operation: rows[1].operation }, ...rows.slice(1)],
  ])
    expect(compareRelease({ ...receipt, outcomes }, exported).errors.length).toBeGreaterThan(0);
  expect(
    compareRelease(
      receipt,
      exported.map((o) => ({ ...o, code: "other" })),
    ).covered,
  ).toEqual([]);
});

test("copied chart rows have no CLI coverage without real execution evidence", () => {
  const dir = mkdtempSync(tmpdir() + "/release-");
  try {
    const path = dir + "/receipt.json";
    writeFileSync(
      path,
      JSON.stringify({ chart: chartName, passed: true, outcomes: exported, stages: [] }),
    );
    const result = Bun.spawnSync([process.execPath, "proofs/diff.ts"], {
      env: { ...process.env, WORLD_RECEIPT: path },
    });
    expect(result.exitCode).toBe(1);
    const coverage = JSON.parse(readFileSync(path, "utf8")).coverage;
    expect(coverage.covered).toEqual([]);
    expect(coverage.unexercised).toEqual(exported.map((o) => o.id));
    for (const id of paths) expect(coverage.errors).toContain("missing " + id);
  } finally {
    rmSync(dir, { recursive: true });
  }
});

test("stale builds, wrong or unobserved switches and lost state never earn coverage", () => {
  expect(() => checkGateway(gateway(100, a), { ...a, sha256: b.sha256 })).toThrow();
  for (const mutate of [
    (s: Stage[]) => (s[1].gateway = gateway(100, b)),
    (s: Stage[]) => (s[1].gateway.process.sha256 = a.sha256),
    (s: Stage[]) => (s[1].gateway.bridge.version = a.commit),
    (s: Stage[]) => s[2].gateway.process.after++,
    (s: Stage[]) => (s[2].api.current_sha = b.commit),
    (s: Stage[]) => (s[1].api.database_ok = false),
    (s: Stage[]) => (s[2].api.nats_connected = false),
    (s: Stage[]) => (s[2].transition!.post.body = { restore_database: true }),
    (s: Stage[]) => (s[2].transition!.record.trigger = "deploy"),
    (s: Stage[]) => (s[2].pause = null),
    (s: Stage[]) => (s[3].transition!.unhealthy = undefined),
    (s: Stage[]) => (s[3].transition!.unhealthy = gateway(104, b)),
    (s: Stage[]) => (s[3].transition!.unhealthy = gateway(102, b, true)),
    (s: Stage[]) => (s[3].transition!.unhealthy = gateway(104, a, true)),
    (s: Stage[]) => (s[3].transition!.record.health_timeout = false),
    (s: Stage[]) => (s[3].transition!.record.error_code = "gateway.release_prepare_failed"),
    (s: Stage[]) => (s[3].transition!.record.operation.id = randomUUID()),
    (s: Stage[]) => s[3].prior.pop(),
    (s: Stage[]) => s[2].rules.splice(1, 1),
    (s: Stage[]) => s[3].operations.splice(1, 1),
    (s: Stage[]) => (s[1].broker.stale = 1),
    (s: Stage[]) => (s[1].broker.reloaded = "no"),
    (s: Stage[]) => (s[2].broker.sha256 = digest("other")),
    (s: Stage[]) => (s[3].broker.owner_mode = "0:0:644"),
    (s: Stage[]) => s[3].broker.pid++,
    (s: Stage[]) => s[2].agent.pid++,
    (s: Stage[]) => (s[1].action.event!.operation = randomUUID()),
    (s: Stage[]) => (s[1].action.event!.id = randomUUID()),
    (s: Stage[]) => (s[2].action.pong = false),
    (s: Stage[]) => (s[3].action.transport = "http"),
    (s: Stage[]) => (s[3].action.before = "connect=0"),
    (s: Stage[]) => (s[2].action.times.effect_ms = NaN),
  ]) {
    const receipt = fixture();
    mutate(receipt.stages);
    expect(compareRelease(receipt, exported).covered).toEqual([]);
  }
});

test("only a PONG and terminal MSG carry realtime evidence, without raw sensitive fields", () => {
  const secret = "synthetic-confidential";
  const events = new Events();
  const id = randomUUID();
  const raw = {
    id,
    kind: "firewall.allow",
    status: "succeeded",
    node: "app-dev",
    error: secret,
    result: { token: secret },
    input: { key: secret },
    message: secret,
    phases: { run: {} },
  };
  const msg = JSON.stringify({ type: "operation.updated", id, data: raw });
  const feed = (s: string) =>
    events.feed(
      Buffer.from(s),
      () => {},
      () => {},
    );
  feed("PING\r\n");
  expect(events.pong).toBe(false);
  feed(
    "PONG\r\nMSG orbit.events.operation.updated 1 " +
      Buffer.byteLength(msg) +
      "\r\n" +
      msg +
      "\r\n",
  );
  expect(events.pong).toBe(true);
  expect(events.updates.get(id)?.operation).toBe(id);
  expect(
    JSON.stringify([events.updates.get(id), agentFact(raw), ruleFact(raw), releaseFact(raw, raw)]),
  ).not.toContain(secret);
});

test("proof builds select Cargo packages independently of emitted binaries", () => {
  const packages = { "orbit-gateway": "orbit-hub", "orbit-agent": "orbit-agent" };
  expect(cargoArgs(["orbit-gateway", "orbit-agent"], packages)).toEqual([
    "-p", "orbit-hub", "--bin", "orbit-gateway",
    "-p", "orbit-agent", "--bin", "orbit-agent",
  ]);
  expect(cargoArgs(["orbit-gateway"])).toEqual(["-p", "orbit-gateway", "--bin", "orbit-gateway"]);
});

test("managed staging keeps A selected and B raw with a bare digest and distinct verified stamp", () => {
  const dir = mkdtempSync(tmpdir() + "/release-");
  try {
    const gateway = dir + "/orbit-gateway";
    writeFileSync(gateway, binary(build_sha), { mode: 0o755 });
    writeFileSync(gateway + "-b", binary(b.commit), { mode: 0o755 });
    writeFileSync(dir + "/orbit-agent", "Agent");
    const release = { commit: b.commit, sha256: hash(gateway + "-b") };
    const locked = { ...candidates, "orbit-gateway": hash(gateway) };
    const build = { build_sha, candidates: locked, release };
    writeFileSync(dir + "/" + manifest, JSON.stringify(build));
    expect(verifiedBuild(dir, true)).toEqual(build);
    expect(() => builtGateway(dir, "{}")).toThrow("missing build output");
    expect(b.commit.slice(0, 12)).not.toBe(build_sha.slice(0, 12));
    const { upload, setup } = layout(build);
    expect(upload).toBe(root + "/artifacts/" + b.commit);
    command(["bash", "-eu"], setup.replaceAll(root, dir));
    expect(readlinkSync(dir + "/current")).toBe(build_sha.slice(0, 12));
    expect(JSON.parse(readFileSync(dir + "/current/release.json", "utf8"))).toEqual({
      commit: build_sha,
      sha256: locked["orbit-gateway"],
    });
    expect(readFileSync(dir + "/artifacts/" + b.commit + "/sha256", "utf8")).toBe(release.sha256);
    // Round-trip a complete receipt through the actual CLI and bind it to this world.
    const receipt = fixture();
    const state = dir + "/world";
    const path = dir + "/receipt";
    const diff = (attestation_digest: string) => {
      writeFileSync(
        state,
        JSON.stringify({
          id: "op0123456789ab",
          ...build,
          ips: { allowed },
          attestation_digest,
        }),
      );
      writeFileSync(path, JSON.stringify(receipt));
      return Bun.spawnSync([process.execPath, "proofs/diff.ts"], {
        env: { ...process.env, WORLD_BIN: dir, WORLD_RECEIPT: path, WORLD_STATE: state },
      }).exitCode;
    };
    expect(diff(receipt.identity.digest)).toBe(0);
    expect(JSON.parse(readFileSync(path, "utf8")).coverage.covered).toEqual(paths);
    expect(diff(digest("different world"))).toBe(1);
    writeFileSync(gateway + "-b", binary(build_sha));
    expect(() => verifiedBuild(dir, true)).toThrow("invalid Gateway release pair");
    release.sha256 = hash(gateway);
    writeFileSync(dir + "/" + manifest, JSON.stringify(build));
    expect(() => verifiedBuild(dir, true)).toThrow("invalid Gateway release pair");
  } finally {
    rmSync(dir, { recursive: true });
  }
});
