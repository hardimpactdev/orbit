import { expect, test } from "bun:test";
import { randomUUID } from "node:crypto";
import { chart, compareDeploy } from "../diff";
import {
  chartName,
  checkStage,
  digest,
  evidence,
  marker,
  name,
  operationFact,
  paths,
  preflight,
  records,
  type Cycle,
  type Stage,
} from "../instance/evidence";
import { Events, observe } from "../lib/api";
import { revisions, station } from "../lib/apps";
import { domain, parseSamples } from "../lib/https";
import { down } from "../lib/world";
import type { World } from "../lib/incus";

const exported = chart(chartName);
const world = "opabcdef012345";
const build_sha = "b".repeat(40);
const candidates = { "orbit-agent": digest("Agent"), "orbit-gateway": digest("Gateway") };
const commits = {
  A: "1".repeat(40),
  F: "2".repeat(40),
  B: "3".repeat(40),
  C: "4".repeat(40),
  D: "5".repeat(40),
};
const processes: Cycle["identity"]["processes"] = (["gateway", "app-dev", "app-prod"] as const).map(
  (guest, pid) => {
    const service = pid ? "orbit-agent" : "orbit-gateway";
    return { guest, pid: pid + 10, service, sha256: candidates[service] };
  },
);
const identity = {
  processes,
  build_sha,
  digest: digest(JSON.stringify([build_sha, processes, world, commits])),
  memory_bytes: { gateway: 70000000, "app-dev": 80000000, "app-prod": 90000000, allowed: 20000000 },
};
const peer = "192.0.2.3";
const prod = "192.0.2.4";
const binding = {
  id: world,
  build_sha,
  candidates,
  commits,
  attestation_digest: identity.digest,
  ips: { allowed: peer, "app-prod": prod, gateway: "192.0.2.1", "app-dev": "192.0.2.2", denied: "" },
};
const instance = 7;

const operations = revisions.map(() => randomUUID());
function stage(revision: keyof typeof commits, i: number): Stage {
  const id = operations[i];
  const started = (i + 1) * 4000;
  const commit = commits[revision];
  const serving = revision === "F" ? "A" : revision;
  const live = commits[serving];
  const from = [null, commits.A, commits.A, commits.B, commits.C][i];
  const old = i < 2 ? null : from;
  const artifact = "sha256:" + digest(live);
  const address = "192.0.2." + (10 + revisions.indexOf(serving));
  const container = name(instance, live);
  const running = {
    name: container,
    status: "Running",
    address,
    operation: operations[revisions.indexOf(serving)],
    commit: live,
    artifact,
  };
  const error_code = [null, "deployment.not_ready", null, "deployment.step_failed", null][i];
  const status = error_code ? "failed" : "succeeded";
  const warnings = revision === "D" ? ["post-check"] : [];
  const node = "app-prod";
  const kind = "instance.deploy";
  const instance_id = instance;
  const input = { instance_id, commit };
  return {
    revision,
    started,
    post: { path: "/instances/7/deploy", status: 202, id, ...input },
    stored: { id, status: "running" },
    transport: "operation.updated",
    event: { id, status, node, kind, subject: "orbit.events.operation.updated", operation: id },
    operation: operationFact({
      id,
      status,
      node,
      kind,
      error_code,
      input,
      result: { commit, live, old, artifact, address, best_effort_failed: warnings },
    }),
    hook:
      i < 3 ? null : { name: "post-check", phase: "after_activation", required: i === 3, exits42: true },
    capacity: {
      available: 4e9,
      free: 8e9,
      size: 12e9,
      backing: 10e9,
      preparation: null,
      live: from
        ? { name: name(instance, from), current: 4e8, active: 3e7, inactive: 1e7, swap: 2e7 }
        : null,
    },
    candidate:
      revision === "F"
        ? {
            name: name(instance, commit),
            address: "192.0.2.11",
            status: "Running",
            operation: id,
            commit,
            artifact: "sha256:" + digest(commit),
            path: "/up",
            status_code: 500,
            body_sha256: marker(world, "F"),
            head: commit,
            at: started + 1000,
          }
        : null,
    active: {
      ...running,
      head: live,
      path: "/",
      body_sha256: marker(world, serving),
      status_code: 200,
      at: started + 2200,
    },
    containers: [
      running,
      { name: "prepare-instance-7", address: null, status: "Stopped" },
      ...(old
        ? [
            {
              name: name(instance, old),
              status: "Stopped",
              address: null,
              commit: old,
              artifact: "sha256:" + digest(old),
              operation: operations[i === 2 ? 0 : i - 1],
            },
          ]
        : []),
    ],
    snapshots: [],
    records: records(
      { id: instance, node, status: "active", release: { live, old, artifact }, container, address },
      {
        selected_release: live.slice(0, 12),
        releases: [live, ...(old ? [old] : [])].map((commit, i) => ({
          commit,
          release: commit.slice(0, 12),
          selected: i === 0,
        })),
      },
      {
        operation: id,
        instance_id,
        kind: "deploy",
        commit,
        from_commit: from,
        status,
        error_code,
        failed_step: [null, "ready", null, "after", null][i],
        selected_release: error_code ? null : live.slice(0, 12),
        best_effort_steps: error_code ? null : warnings.map((name) => ({ name, exit_code: null })),
      },
      [{ domain, node, status: "active", instance_id, targets: [instance] }],
    ),
    times: { admission_ms: 100, terminal_ms: 2000, effect_ms: i ? 1000 : 2200, verify_ms: 3000 },
  };
}

function fixture() {
  const cycle: Cycle = {
    chart: chartName,
    world,
    build_sha,
    candidates,
    commits,
    identity,
    station: station.sha256,
    peer,
    prod,
    instance,
    stages: revisions.map(stage),
    broken: { sequence: 1, start: 7100, end: 7110, exit: 7, status: 0, body_sha256: digest("") },
    trace: Array.from({ length: 160 }, (_, i) => {
      const end = 7300 + i * 100;
      const rev = end < 13000 ? "A" : end < 17000 ? "B" : end < 21000 ? "C" : "D";
      return {
        sequence: i + 1,
        start: end - 10,
        end,
        exit: 0,
        status: 200,
        body_sha256: marker(world, rev),
      };
    }),
  };
  return { ...cycle, ...evidence(cycle), passed: true };
}

const sample = fixture();

test("peer timestamps preserve leading zeros across a second boundary", () => {
  const body = marker(world, "A");
  const trace = parseSamples(
    `1 1797984088.999999 1797984089.000009 0 200 ${body}\n` +
      `2 1797984089.064864 1797984089.170830 0 200 ${body}`,
  );
  expect(trace.map((p) => [p.start, p.end])).toEqual([
    [1797984088999, 1797984089000],
    [1797984089064, 1797984089170],
  ]);
  expect(() => parseSamples(`1 1797984089.064 1797984089.170830 0 200 ${body}`)).toThrow(
    "invalid peer timestamp",
  );
});

test("the continuity check rejects overlapping requests even with valid responses", () => {
  const cycle = structuredClone(sample);
  cycle.trace[10].start = cycle.trace[9].end - 1;
  expect(() => evidence(cycle)).toThrow("continuous serial HTTPS");
});

for (const delivered of [true, false]) {
  test(
    delivered
      ? "deploy accepts a terminal event queued during HTTP readback"
      : "deploy fails when only another Operation's event follows HTTP readback",
    async () => {
      const stage = structuredClone(sample.stages[1]);
      const { id, kind, node, status } = stage.operation;
      const events = new Events();
      const feed = (frame: string) =>
        events.feed(
          Buffer.from(frame),
          () => {},
          () => {},
        );
      feed("PONG\r\n");
      const eventId = delivered ? id : randomUUID();
      const body = JSON.stringify({
        type: "operation.updated",
        id: eventId,
        data: { id: eventId, kind, node, status },
      });
      let reads = 0;
      const result = await observe(
        id,
        events,
        () => {
          reads++;
          // The WebSocket callback cannot run until the synchronous GET returns.
          setImmediate(() =>
            feed(`MSG orbit.events.operation.updated 1 ${Buffer.byteLength(body)}\r\n${body}\r\n`),
          );
          return stage.operation;
        },
        delivered ? 1000 : 75,
        0,
      );
      expect(reads).toBe(1);
      expect(result.transport).toBe(delivered ? "operation.updated" : "http");
      stage.transport = result.transport;
      stage.event = result.update;
      if (delivered) {
        expect(result.terminalAt).toBeLessThanOrEqual(events.finished.get(id)!);
        checkStage(sample, stage, 1);
      } else {
        expect(result.update).toBeUndefined();
        expect(() => checkStage(sample, stage, 1)).toThrow("terminal WebSocket event");
      }
    },
  );
}

test("real production chart covers A, F, B, C and D and lists every gap", () => {
  const result = compareDeploy(sample, binding);
  expect(result.errors).toEqual([]);
  expect(result.covered).toEqual(paths);
  expect(result.unexercised).toContain("switch-failed");
  expect(result.unexercised).toEqual(exported.map((r) => r.id).filter((id) => !paths.includes(id)));
  expect(sample.https.transitions.map((t) => t.revision)).toEqual(["A", "B", "C", "D"]);
  expect(sample.https.max_gap_ms).toBe(100);
  expect(sample.outcomes.map((r) => r.derived)).toEqual([true, false, true, false, true]);
});

const corruptions: Record<string, (r: typeof sample) => void> = {
  gap: (r) => {
    for (const p of r.trace.slice(143)) {
      p.start += 1200;
      p.end += 1200;
    }
  },
  drop: (r) => r.trace.splice(10, 1),
  "late A": (r) => (r.trace[59].body_sha256 = marker(world, "A")),
  "brief F": (r) => (r.trace[18].body_sha256 = marker(world, "F")),
  "5xx": (r) => (r.trace[19].status = 503),
  timeout: (r) => (r.trace[20].exit = 28),
  "wrong marker": (r) => (r.trace[15].body_sha256 = digest("other")),
  "no sustained D": (r) => r.trace.splice(140),
  "missing baseline": (r) => r.trace.splice(0, 6),
  "working negative control": (r) => (r.broken = r.trace[0]),
  "forged summary": (r) => r.https.count++,
  "wrong live HEAD": (r) => (r.stages[2].active.head = commits.A),
  "wrong backend": (r) => (r.stages[2].active.body_sha256 = marker(world, "C")),
  "no failed candidate": (r) => (r.stages[1].candidate = null),
  "candidate from another deploy": (r) => (r.stages[1].candidate!.operation = randomUUID()),
  "candidate still present": (r) => r.stages[1].containers.push(r.stages[1].candidate!),
  "snapshot left behind": (r) => r.stages[1].snapshots.push("built-" + r.stages[1].post.id),
  "missing cleanup read": (r) => delete (r.stages[1] as any).snapshots,
  "rollback after hook": (r) => (r.stages[3].records.instance.live = commits.B),
  "wrong old": (r) => (r.stages[3].records.instance.old = commits.A),
  "warning omitted": (r) => (r.stages[4].operation.output!.best_effort_failed = []),
  "wrong step": (r) => (r.stages[3].records.history.failed_step = "ready"),
  "inactive route": (r) => (r.stages[2].records.routes[0].status = "failed"),
  "wrong release selection": (r) => (r.stages[3].records.selected = commits.B.slice(0, 12)),
  "stale Operation": (r) => (r.stages[3].records.history.operation = randomUUID()),
  "stale WS UUID": (r) => (r.stages[4].event!.operation = randomUUID()),
  "HTTP only": (r) => (r.stages[1].transport = "http"),
  "missing event": (r) => delete r.stages[2].event,
  "stale world": (r) => (r.world = "op111111111111"),
  "wrong build": (r) => (r.build_sha = "c".repeat(40)),
  "wrong Agent": (r) => (r.identity.processes[2].sha256 = digest("wrong")),
  "missing ID": (r) => r.outcomes.pop(),
  "forged ID": (r) => (r.outcomes[0].id = "switch-failed"),
  "duplicate ID": (r) => r.outcomes.push(r.outcomes[1]),
  "unknown ID": (r) => (r.outcomes[2].id = "invented"),
  "wrong code": (r) => (r.outcomes[1].code = "verified"),
  "invented evidence": (r) => (r.outcomes[2].operation = randomUUID()),
  "missing timings": (r) => (r.stages[2].times.effect_ms = 0),
};
for (const [label, change] of Object.entries(corruptions)) {
  test("deploy rejects " + label, () => {
    const bad = structuredClone(sample);
    change(bad);
    expect(compareDeploy(bad, binding, exported).errors.length).toBeGreaterThan(0);
  });
}

test("a self-consistent receipt must match this world and the exported contract", () => {
  expect(
    compareDeploy(sample, { ...binding, id: "op222222222222" }, exported).errors.length,
  ).toBeGreaterThan(0);
  const altered = exported.map((r) => (r.id === "cutover" ? { ...r, code: "wrong" } : r));
  expect(compareDeploy(sample, binding, altered).errors).toContain("mismatched or unwitnessed cutover");
});

test("capacity counts actual swap, excludes cache, requires free backing disk and headroom", () => {
  const c = structuredClone(sample.stages[2].capacity);
  const previous = c.live!.name;
  c.available = 2 ** 30 + 780000000;
  preflight(c, previous);
  c.live!.swap++;
  expect(() => preflight(c, previous)).toThrow();
  c.available = 6e9;
  c.backing = 0;
  expect(() => preflight(c, previous)).toThrow();
});

test("projection excludes synthetic credentials from success and failure evidence", () => {
  const secret = "Bearer synthetic-confidential";
  const op = operationFact({
    error: secret,
    input: { token: secret },
    result: { output: secret },
    status: "failed",
  });
  const result = records(
    { release: {}, env: secret },
    { releases: [], url: secret },
    { command: secret },
    [{ password: secret }],
  );
  expect(JSON.stringify({ op, result })).not.toContain(secret);
});

test("partial deploy cleanup removes owned nested volumes before the managed loop pool", () => {
  const calls: string[][] = [];
  const owned = { name: world, config: { "user.proof": world } };
  down({ id: world, deploy: true } as World, (...args) => {
    if (args[0] !== "query") {
      calls.push(args);
      return "";
    }
    if (args[1].includes("/volumes/custom"))
      return JSON.stringify([
        { ...owned, name: "instance-pool" },
        { name: "release-pool" },
        { ...owned, name: "unrelated" },
      ]);
    return JSON.stringify(args[1].includes("/storage-pools") ? [owned] : []);
  });
  expect(calls).toEqual([
    ["storage", "volume", "delete", world, "instance-pool"],
    ["storage", "delete", world],
  ]);
});
