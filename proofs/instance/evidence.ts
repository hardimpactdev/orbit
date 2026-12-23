import { createHash } from "node:crypto";
import { isIPv4 } from "node:net";
import { revisions, station, type Revision } from "../lib/apps";
import type { Update } from "../lib/api";
import type { backend, capacity, Container } from "../lib/containers";
import { domain, type Sample } from "../lib/https";
import type { attest } from "../lib/world";
import type { timings } from "../lib/evidence";

export const chartName = "instance/deploy-production";
export const paths = ["initial-release", "not-ready", "cutover", "after-required", "after-warning"];
export const uuid = /^[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/;
const sha = /^[a-f0-9]{64}$/;
export const digest = (s: string) => createHash("sha256").update(s).digest("hex");
export const marker = (id: string, rev: Revision) => digest(id + "-" + rev);
export const name = (id: number, commit: string) => `instance-${id}-${commit.slice(0, 12)}`;
const same = (a: unknown, b: unknown) => Bun.deepEquals(a, b, true);
const positive = (n: number) => Number.isSafeInteger(n) && n > 0;
export function check(ok: unknown, label: string): asserts ok {
  if (!ok) throw Error("invalid deploy evidence for " + label);
}

// Only project fields that the proof checks. In particular never copy errors,
// commands, environment, request headers, or the rest of an Operation input.
export function operationFact(op: any) {
  const { id, kind, node, status, error_code, input, result } = op;
  const output =
    status === "succeeded"
      ? {
          commit: result.commit,
          live: result.live,
          old: result.old,
          address: result.address,
          artifact: result.artifact,
          best_effort_failed: result.best_effort_failed,
        }
      : null;
  return {
    id,
    kind,
    node,
    status,
    error_code,
    commit: input.commit,
    instance_id: input.instance_id,
    output,
  };
}

export function records(instance: any, selection: any, history: any, routes: any[]) {
  const { id, node, status, release, container, address } = instance;
  const { live, old, artifact } = release;
  const {
    operation,
    instance_id,
    kind,
    commit,
    from_commit,
    failed_step,
    error_code,
    selected_release,
    best_effort_steps,
  } = history;
  return {
    instance: { id, node, status, live, old, artifact, container, address },
    selected: selection.selected_release,
    releases: selection.releases.map(({ commit, release, selected }: any) => ({
      commit,
      release,
      selected,
    })),
    history: {
      operation,
      instance_id,
      kind,
      commit,
      from_commit,
      failed_step,
      error_code,
      selected_release,
      best_effort_steps,
      status: history.status,
    },
    routes: routes.map(({ domain, node, status, instance_id, targets }: any) => ({
      domain,
      node,
      status,
      instance_id,
      targets,
    })),
  };
}

type Capacity = ReturnType<typeof capacity>;
export function preflight(c: Capacity, previous: string | null) {
  const gib = 2 ** 30;
  function held(m: Capacity["live"]) {
    if (!m) return 0;
    check(
      [m.current, m.active, m.inactive, m.swap].every((n) => Number.isSafeInteger(n) && n >= 0),
      "memory counters",
    );
    const bytes = Math.max(0, m.current - m.active - m.inactive) + m.swap;
    check(positive(bytes), "resident and swap");
    return bytes;
  }
  check(
    (c.live?.name ?? null) === previous &&
      [c.available, c.size, c.free, c.backing].every(positive) &&
      c.free <= c.size &&
      c.free >= Math.max(gib, c.size / 10) &&
      c.backing >= gib,
    "release disk or live cgroup",
  );
  const working = Math.max(held(c.live), held(c.preparation));
  check(c.available >= 2 * working + (c.live?.swap ?? 0) + gib, "build headroom");
}

export type Stage = {
  revision: Revision;
  started: number;
  post: { path: string; status: number; id: string; commit: string; instance_id: number };
  stored: { id: string; status: string };
  operation: ReturnType<typeof operationFact>;
  transport: string;
  event?: Update;
  hook: { name: string; phase: string; required: boolean; exits42: boolean } | null;
  capacity: Capacity;
  candidate: ReturnType<typeof backend> | null;
  active: ReturnType<typeof backend>;
  containers: Container[];
  snapshots: string[];
  records: ReturnType<typeof records>;
  times: ReturnType<typeof timings>;
};

export type Cycle = {
  chart: string;
  world: string;
  build_sha: string;
  candidates: Record<string, string>;
  commits: Record<Revision, string>;
  identity: ReturnType<typeof attest>;
  station: string;
  instance: number;
  peer: string;
  prod: string;
  broken: Sample;
  trace: Sample[];
  stages: Stage[];
};

export function checkIdentity(c: Cycle) {
  const { identity, world, build_sha, commits } = c;
  const guests = ["gateway", "app-dev", "app-prod"];
  check(
    c.chart === chartName &&
      /^op[0-9a-f]{12}$/.test(world) &&
      positive(c.instance) &&
      isIPv4(c.peer) &&
      isIPv4(c.prod) &&
      c.peer !== c.prod &&
      c.station === station.sha256 &&
      /^[a-f0-9]{40}$/.test(build_sha) &&
      identity.build_sha === build_sha &&
      identity.processes.length === guests.length &&
      [...guests, "allowed"].every((g) => positive(identity.memory_bytes[g])) &&
      identity.processes.every(
        (p, i) =>
          p.guest === guests[i] &&
          positive(p.pid) &&
          p.service === (i ? "orbit-agent" : "orbit-gateway") &&
          sha.test(p.sha256) &&
          c.candidates[p.service] === p.sha256,
      ) &&
      identity.digest === digest(JSON.stringify([build_sha, identity.processes, world, commits])),
    "world and process identity",
  );
  check(
    revisions.every((r) => /^[0-9a-f]{40}$/.test(commits[r])) &&
      new Set(revisions.map((r) => commits[r].slice(0, 12))).size === revisions.length,
    "Git commits",
  );
}

export function checkStage(
  c: Pick<Cycle, "commits" | "world" | "instance" | "stages">,
  stage: Stage,
  i: number,
) {
  const { instance: id, commits, world } = c;
  const { post, stored, operation, records, hook, times, started, active, candidate } = stage;
  const rev = revisions[i];
  const commit = commits[rev];
  const liveRev = rev === "F" ? "A" : rev;
  const live = commits[liveRev];
  const from = i ? commits[i === 2 ? "A" : revisions[i - 1]] : null;
  const old = i < 2 ? null : from;
  const error_code =
    rev === "F" ? "deployment.not_ready" : rev === "C" ? "deployment.step_failed" : null;
  const status = error_code ? "failed" : "succeeded";
  const warnings = rev === "D" ? ["post-check"] : [];
  const node = "app-prod";
  const kind = "instance.deploy";
  const { address, artifact } = records.instance;
  const container = name(id, live);
  const op = post.id;
  check(
    stage.revision === rev &&
      uuid.test(op) &&
      same(post, { id: op, instance_id: id, status: 202, path: `/instances/${id}/deploy`, commit }) &&
      stored.id === op &&
      ["queued", "running"].includes(stored.status) &&
      same(operation, {
        id: op,
        instance_id: id,
        kind,
        node,
        commit,
        status,
        error_code,
        output: error_code
          ? null
          : { commit, live, old, address, artifact, best_effort_failed: warnings },
      }),
    "admission and stored Operation",
  );
  check(
    stage.transport === "operation.updated" &&
      same(stage.event, {
        subject: "orbit.events.operation.updated",
        id: op,
        operation: op,
        node,
        kind,
        status,
      }),
    "terminal WebSocket event",
  );
  check(
    same(
      hook,
      i < 3
        ? null
        : { name: "post-check", phase: "after_activation", required: rev === "C", exits42: true },
    ),
    "after-activation step",
  );
  preflight(stage.capacity, from && name(id, from));
  check(
    isIPv4(address) &&
      /^sha256:[a-f0-9]{64}$/.test(artifact) &&
      (rev !== "F" || artifact === c.stages[0].records.instance.artifact) &&
      same(records, {
        instance: { id, node, status: "active", live, old, address, artifact, container },
        selected: live.slice(0, 12),
        releases: [live, ...(old ? [old] : [])].map((commit, i) => ({
          commit,
          release: commit.slice(0, 12),
          selected: i === 0,
        })),
        history: {
          operation: op,
          instance_id: id,
          kind: "deploy",
          commit,
          from_commit: from,
          status,
          failed_step: rev === "F" ? "ready" : rev === "C" ? "after" : null,
          error_code,
          selected_release: error_code ? null : live.slice(0, 12),
          best_effort_steps: error_code ? null : warnings.map((name) => ({ name, exit_code: null })),
        },
        routes: [{ domain, node, status: "active", instance_id: id, targets: [id] }],
      }),
    "public release, history and Route",
  );
  const { admission_ms: a, terminal_ms: t, effect_ms: e, verify_ms: v } = times;
  check(
    [started, a, t, e, v].every(positive) &&
      a < t &&
      t < v &&
      a < e &&
      e <= v &&
      active.at >= started + t &&
      active.at <= started + v &&
      (!i || started > c.stages[i - 1].started + c.stages[i - 1].times.verify_ms),
    "timings",
  );
  const running = {
    name: container,
    status: "Running",
    address,
    commit: live,
    artifact,
    operation: rev === "F" ? c.stages[0].post.id : op,
  };
  const releases = stage.containers.filter((c) => c.name.startsWith("instance-"));
  const prep = stage.containers.find((c) => c.name === "prepare-instance-" + id);
  check(
    prep &&
      (rev !== "F" || ["Stopped", "Frozen"].includes(prep.status)) &&
      stage.containers.length === releases.length + 1 &&
      releases.length === (old ? 2 : 1) &&
      (!old ||
        releases.some(
          (retained) =>
            retained.name === name(id, old) &&
            retained.status === "Stopped" &&
            retained.commit === old &&
            retained.operation === c.stages[i - 1].active.operation &&
            retained.artifact === c.stages[i - 1].active.artifact,
        )) &&
      same(
        releases.find((c) => c.name === container),
        running,
      ) &&
      same(active, {
        ...running,
        head: live,
        path: "/",
        body_sha256: marker(world, liveRev),
        status_code: 200,
        at: active.at,
      }) &&
      // No built-<operation> seal (including one stranded by an earlier deploy).
      same(stage.snapshots, []),
    "active container and release cleanup",
  );
  if (rev === "F") {
    check(
      candidate &&
        isIPv4(candidate.address ?? "") &&
        candidate.address !== address &&
        e < t &&
        /^sha256:[a-f0-9]{64}$/.test(candidate.artifact ?? "") &&
        same(candidate, {
          name: name(id, commit),
          status: "Running",
          address: candidate.address,
          operation: op,
          artifact: candidate.artifact,
          commit,
          head: commit,
          path: "/up",
          status_code: 500,
          body_sha256: marker(world, rev),
          at: started + e,
        }) &&
        !stage.containers.some((c) => c.name === candidate.name),
      "failed candidate lifecycle",
    );
  } else check(candidate === null && (i || e === active.at - started), "candidate observations");
}

export function successful(s: Sample) {
  return s.exit === 0 && s.status === 200;
}

// The same stream spans the entire experiment, including the intervals between
// Operations. A transition belongs to the deploy only if observed before terminal.
export function traffic(c: Cycle) {
  const { trace, stages, world, broken } = c;
  check(
    broken.sequence === 1 &&
      broken.start >= stages[0].started + stages[0].times.verify_ms &&
      broken.end >= broken.start &&
      broken.exit === 7 &&
      broken.status === 0 &&
      !successful(broken) &&
      broken.body_sha256 === digest("") &&
      broken.end < trace[0].start,
    "broken target",
  );
  let max_gap_ms = 0;
  const transitions: {
    revision: Revision;
    status: number;
    count: number;
    first: number;
    last: number;
  }[] = [];
  for (const [i, s] of trace.entries()) {
    const gap = i ? Math.max(s.start - trace[i - 1].start, s.end - trace[i - 1].end) : s.end - s.start;
    const rev = revisions.find((r) => marker(world, r) === s.body_sha256);
    check(
      rev &&
        successful(s) &&
        positive(s.start) &&
        positive(s.end) &&
        s.sequence === i + 1 &&
        s.end >= s.start &&
        gap >= 0 &&
        gap <= 1000 &&
        (!i || s.start > trace[i - 1].end),
      "continuous serial HTTPS",
    );
    max_gap_ms = Math.max(max_gap_ms, gap);
    const last = transitions.at(-1);
    if (last?.revision === rev) {
      last.count++;
      last.last = s.end;
    } else transitions.push({ revision: rev, status: s.status, count: 1, first: s.end, last: s.end });
  }
  check(
    same(
      transitions.map((t) => t.revision),
      ["A", "B", "C", "D"],
    ),
    "HTTPS order",
  );
  for (const [i, s] of stages.entries()) {
    if (!i) continue;
    const before = marker(world, i <= 2 ? "A" : revisions[i - 1]);
    const after = marker(world, i === 1 ? "A" : revisions[i]);
    const terminal = s.started + s.times.terminal_ms;
    const verified = s.started + s.times.verify_ms;
    const baseline = trace.filter((p) => p.end <= s.started).slice(-5);
    const tail = trace.filter((p) => p.start >= terminal && p.end <= verified).slice(-5);
    check(
      baseline.length === 5 &&
        baseline[4].end - baseline[0].start >= 400 &&
        baseline.every((p) => p.body_sha256 === before) &&
        tail.length === 5 &&
        tail[4].end - tail[0].start >= 400 &&
        tail.every((p) => p.body_sha256 === after) &&
        trace.some((p) => p.start >= s.started && p.end < terminal && p.body_sha256 === before) &&
        trace.at(-1)!.end >= verified,
      "HTTPS coverage",
    );
    if (i > 1) {
      const first = trace.find((p) => p.body_sha256 === after)!;
      check(
        first.start > s.started && first.end === s.started + s.times.effect_ms && first.end < terminal,
        "HTTPS switch timing",
      );
    }
  }
  return {
    count: trace.length,
    first: trace[0].start,
    last: trace.at(-1)!.end,
    max_gap_ms,
    transitions,
  };
}

export function evidence(c: Cycle) {
  checkIdentity(c);
  check(
    c.stages.length === revisions.length &&
      new Set(c.stages.map((s) => s.post.id)).size === revisions.length,
    "unique Operations",
  );
  const outcomes = c.stages.map((s, i) => {
    checkStage(c, s, i);
    const { id, status, error_code } = s.operation;
    return {
      id: paths[i],
      lane: "A",
      status,
      operation: id,
      derived: !error_code,
      code: error_code ?? (s.revision === "D" ? "verified_with_warning" : "verified"),
    };
  });
  return { outcomes, https: traffic(c) };
}
