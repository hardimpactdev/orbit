import { isIPv4 } from "node:net";
import { createHash } from "node:crypto";
import { testStamp, type Release } from "../lib/candidates";
import type { gatewaySample, processSample, brokerSample } from "../lib/probes";
import type { attest } from "../lib/world";
import type { timings } from "../lib/evidence";
import type { Update } from "../lib/api";

export const chartName = "gateway/release-deploy";
export const paths = ["manual-deploy", "explicit-rollback", "unhealthy-switch-back"];
export const collection = "/gateway/releases";
export const firewall = "/nodes/app-dev/firewall-rules";
export const firstPort = 19420;
const switched = "gateway.release_switched_back";
const hex = /^[a-f0-9]{64}$/;
export const uuid = /^[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/;
const positive = (n: number) => Number.isSafeInteger(n) && n > 0;
const same = (a: unknown, b: unknown) => Bun.deepEquals(a, b, true);

// Errors never interpolate wire data, configuration or guest output.
export function requireFact(ok: boolean, label: string): asserts ok {
  if (!ok) throw Error("missing or inconsistent " + label);
}

// Project the public GETs, including repeat reads, before retaining any evidence.
export function releaseFact(record: any, op: any) {
  return {
    id: record.id,
    previous: record.previous,
    sha: record.sha,
    trigger: record.trigger,
    finished: record.finished,
    outcome: record.outcome,
    error_code: record.error_code,
    run: { id: record.phases.run.operation_id, status: record.phases.run.status },
    health_timeout:
      typeof record.message === "string" &&
      record.message.includes("Gateway did not serve /health at commit " + record.sha),
    operation: {
      id: op.id,
      node: op.node,
      kind: op.kind,
      status: op.status,
      error_code: op.error_code,
      commit: op.input.commit,
      trigger: op.input.trigger,
      restore_database: op.input.restore_database,
      outcome: op.result.outcome,
      result_code: op.result.error_code,
    },
  };
}

export function agentFact(op: any) {
  return {
    id: op.id,
    node: op.node,
    kind: op.kind,
    status: op.status,
    rule_id: op.result.rule_id,
    outcome: op.result.outcome,
  };
}

export function ruleFact(rule: any) {
  const { id, action, port, source, protocol, status, label } = rule;
  return { id, action, port, source, protocol, status, label };
}

type Gateway = ReturnType<typeof gatewaySample>;
type Times = ReturnType<typeof timings>;
type RecordFact = ReturnType<typeof releaseFact>;
export type Transition = {
  post: { path: string; body: object; status: number; id: number; operation: string };
  record: RecordFact;
  unhealthy?: Gateway;
  times: Times;
};
export type Stage = {
  gateway: Gateway;
  broker: ReturnType<typeof brokerSample>;
  api: { version: string; database_ok: boolean; nats_connected: boolean; current_sha: string };
  pause: { reason: string; record: number } | null;
  agent: ReturnType<typeof processSample>;
  online: boolean;
  transition?: Transition;
  prior: RecordFact[];
  action: {
    post: { path: string; body: object; status: number; id: string; rule_id: number };
    operation: ReturnType<typeof agentFact>;
    pong: boolean;
    transport: string;
    event?: Update;
    before: string;
    after: string;
    listener: string;
    denied: string;
    times: Times;
  };
  rules: ReturnType<typeof ruleFact>[];
  operations: ReturnType<typeof agentFact>[];
};

export type Cycle = {
  chart: string;
  build_sha: string;
  candidates: Record<string, string>;
  release: Release;
  identity: ReturnType<typeof attest>;
  allowed: string;
  wrong_digest_rejected: boolean;
  stages: Stage[];
};

export function checkGateway(sample: Gateway, expected: Release, unhealthy = false) {
  const { pid } = sample;
  const serving = { exit: 0, status: "ok", version: expected.commit };
  requireFact(
    positive(pid) &&
      hex.test(expected.sha256) &&
      same(sample, {
        pid,
        process: { pid, after: pid, sha256: expected.sha256 },
        current: expected.commit.slice(0, 12),
        bridge: serving,
        // curl 7 is a failed connection. A timeout, malformed response or missing tool cannot count.
        loopback: unhealthy ? { exit: 7 } : serving,
      }),
    "serving Gateway",
  );
}

function checkTimes(t: Times, agent: boolean) {
  const { admission_ms: a, effect_ms: e, terminal_ms: f, verify_ms: v } = t;
  requireFact(
    [a, e, f, v].every(Number.isFinite) &&
      a > 0 &&
      (agent ? a <= f && f < e && e < v : a < e && e < f && f < v),
    "timings",
  );
}

export function checkIdentity(c: Cycle) {
  const { identity, build_sha, candidates, release } = c;
  const [gateway, agent] = identity.processes;
  requireFact(
    c.chart === chartName &&
      isIPv4(c.allowed) &&
      c.wrong_digest_rejected === true &&
      release.commit === testStamp(build_sha) &&
      release.sha256 !== gateway.sha256 &&
      [release.sha256, gateway.sha256, agent.sha256].every((v) => hex.test(v)) &&
      identity.build_sha === build_sha &&
      identity.processes.length === 2 &&
      gateway.service === "orbit-gateway" &&
      agent.service === "orbit-agent" &&
      candidates[gateway.service] === gateway.sha256 &&
      candidates[agent.service] === agent.sha256 &&
      ["gateway", "app-dev", "allowed", "denied"].every((g) =>
        positive(identity.memory_bytes[g]),
      ) &&
      identity.digest ===
        createHash("sha256")
          .update(JSON.stringify([build_sha, identity.processes]))
          .digest("hex"),
    "locked build and enrollment",
  );
}

// Re-evaluate the chain from the observations, independent of the reported chart rows.
export function checkStage(c: Cycle, s: Stage, i: number) {
  const a = { commit: c.build_sha, sha256: c.candidates["orbit-gateway"] };
  const b = c.release;
  const serving = i === 1 ? b : a;
  const earlier = c.stages.slice(0, i);
  const base = earlier[0] ?? s;
  const [gateway, agent] = c.identity.processes;
  checkGateway(s.gateway, serving);
  const pids = earlier.map((stage) => stage.gateway.pid);
  requireFact(
    i ? !pids.includes(s.gateway.pid) : s.gateway.pid === gateway.pid,
    "fresh Gateway PID",
  );
  requireFact(
    same(s.api, {
      version: serving.commit,
      current_sha: serving.commit,
      database_ok: true,
      nats_connected: true,
    }),
    "Gateway API",
  );
  const { pid, sha256 } = s.broker;
  requireFact(
    positive(pid) &&
      pid === base.broker.pid &&
      hex.test(sha256) &&
      s.broker.owner_mode === "0:0:640" &&
      s.broker.stale === (i ? 0 : 1) &&
      s.broker.reloaded === (i ? "yes" : "no") &&
      (!i || sha256 !== base.broker.sha256) &&
      (i < 2 || sha256 === earlier[1].broker.sha256),
    "broker reload and retention",
  );
  requireFact(
    s.online === true &&
      positive(agent.pid) &&
      same(s.agent, { pid: agent.pid, after: agent.pid, sha256: agent.sha256 }),
    "enrolled Agent",
  );
  requireFact(
    same(
      s.prior,
      earlier.slice(1).map((stage) => stage.transition!.record),
    ),
    "release history",
  );

  const ids = earlier.flatMap((stage) => [
    stage.action.operation.id,
    stage.transition?.post.operation,
  ]);
  if (i === 0) requireFact(!s.transition, "baseline");
  else {
    const { post, record, unhealthy, times } = s.transition!;
    const rollback = i === 2;
    const failed = i === 3;
    const sha = rollback ? a.commit : b.commit;
    const previous = (rollback ? b : a).commit.slice(0, 12);
    const trigger = rollback ? "rollback" : "deploy";
    const status = failed ? "failed" : "succeeded";
    const outcome = failed ? "switched_back" : "verified";
    const error_code = failed ? switched : null;
    const { id, operation } = post;
    requireFact(
      positive(id) &&
        !earlier.some((stage) => stage.transition?.post.id === id) &&
        uuid.test(operation) &&
        !ids.includes(operation) &&
        same(post, {
          path: rollback
            ? collection + "/" + earlier[1].transition!.record.previous + "/rollback"
            : collection,
          body: rollback ? {} : { commit: sha },
          status: 202,
          id,
          operation,
        }),
      "release admission",
    );
    ids.push(operation);
    requireFact(
      same(record, {
        id,
        sha,
        previous,
        trigger,
        finished: true,
        outcome,
        error_code,
        health_timeout: failed,
        run: { id: operation, status },
        operation: {
          id: operation,
          node: "gateway",
          kind: "gateway.release",
          status,
          error_code,
          commit: sha,
          trigger,
          restore_database: false,
          outcome,
          result_code: error_code,
        },
      }),
      "release record and Operation",
    );
    if (failed) {
      checkGateway(unhealthy!, b, true);
      requireFact(![...pids, s.gateway.pid].includes(unhealthy!.pid), "unhealthy B restart");
    } else requireFact(!unhealthy, "healthy switch");
    if (i >= 2)
      requireFact(
        same(s.pause, {
          reason: failed ? "release_failed" : "rollback",
          record: id,
        }),
        "automation pause",
      );
    checkTimes(times, false);
  }

  const { action } = s;
  const { id, rule_id } = action.post;
  const port = String(firstPort + i);
  const label = i === 1 ? "sentinel-on-b" : "release-" + i;
  const rule = { port, label, action: "allow", protocol: "tcp", source: c.allowed };
  const terminal = { id, node: "app-dev", kind: "firewall.allow", status: "succeeded" };
  requireFact(
    uuid.test(id) &&
      !ids.includes(id) &&
      positive(rule_id) &&
      !earlier.some((stage) => stage.action.post.rule_id === rule_id) &&
      same(action.post, {
        path: firewall,
        body: { ...rule, source: c.allowed + "/32" },
        status: 202,
        id,
        rule_id,
      }) &&
      same(action.operation, { ...terminal, rule_id, outcome: "applied" }),
    "fresh Agent Operation",
  );
  requireFact(
    action.pong === true &&
      action.transport === "operation.updated" &&
      same(action.event, { ...terminal, subject: "orbit.events.operation.updated", operation: id }),
    "terminal WebSocket event",
  );
  requireFact(
    action.before === "connect=124" &&
      action.after === "connect=0" &&
      action.listener === "connect=0" &&
      action.denied === "connect=124",
    "traffic",
  );
  checkTimes(action.times, true);
  requireFact(
    same(s.rules, [...(earlier.at(-1)?.rules ?? []), { ...rule, id: rule_id, status: "active" }]) &&
      same(s.operations, [...earlier.map((stage) => stage.action.operation), action.operation]),
    "retained rules and Operations",
  );
}

export function outcomeRows(c: Cycle) {
  checkIdentity(c);
  requireFact(c.stages.length === 4, "release cycle");
  c.stages.forEach((s, i) => checkStage(c, s, i));
  return paths.map((id, i) => {
    const { operation } = c.stages[i + 1].transition!.record;
    return {
      id,
      operation: operation.id,
      status: operation.status,
      code: operation.error_code ?? operation.outcome,
    };
  });
}
