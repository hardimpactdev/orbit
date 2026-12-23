import { isIPv4 } from "node:net";
import { station, transferApps, revisions } from "../lib/apps";
import type { Update } from "../lib/api";
import type { capacity } from "../lib/containers";
import type { timings } from "../lib/evidence";
import { markerPath, transferDomain, type Visit } from "../lib/https";
import type { World } from "../lib/incus";
import type { freeDisk, guestFacts, inventory, readiness, usage } from "../lib/transfer";
import type { attest } from "../lib/world";
import { digest, marker, name, preflight, uuid } from "./evidence";

export const chartName = "instance/transfer";
export const paths = ["development-transfer", "production-abort", "production-transfer"];
const [source, destination] = transferApps;
const positive = (n: number) => Number.isSafeInteger(n) && n > 0;
const same = (a: unknown, b: unknown) => Bun.deepEquals(a, b, true);
const hash = /^[a-f0-9]{64}$/;
export function check(value: unknown, label: string): asserts value {
  if (!value) throw Error("invalid transfer evidence for " + label);
}

// Project public replies, excluding credentials, error messages and unrelated fields.
export function operationFact({ id, kind, node, status, error_code, input, result }: any) {
  function placement(p: any) {
    const { instance_id, source, destination, container, address } = p;
    return {
      instance_id,
      source,
      destination,
      container,
      address,
      flavor: p.flavor ?? null,
      artifact: p.artifact ?? null,
      worker_node: p.worker_node ?? null,
    };
  }
  return {
    id,
    kind,
    node,
    status,
    error_code,
    input: { ...placement(input), transfer: input.transfer, commit: input.commit ?? null },
    result:
      result === null
        ? null
        : {
            ...placement(result),
            bytes: result.bytes,
            live: result.live ?? null,
            has_outcome: Object.hasOwn(result, "outcome"),
          },
  };
}

export function records(instance: any, routes: any[], selection: any) {
  const { id, node, status, purpose, domain, worker_node, container, address, release } = instance;
  return {
    id,
    node,
    status,
    domain,
    purpose,
    worker_node,
    container,
    address,
    release:
      release === null
        ? null
        : { live: release.live, old: release.old, artifact: release.artifact },
    routes: routes.map(({ id, instance_id, domain, publication, node, status, targets }) => ({
      id,
      instance_id,
      domain,
      publication,
      node,
      status,
      targets,
    })),
    selected: selection?.selected_release ?? null,
    releases:
      selection?.releases.map(({ release, commit, selected }: any) => ({
        release,
        commit,
        selected,
      })) ?? [],
  };
}

type Disk = ReturnType<typeof freeDisk>;
type Container = ReturnType<typeof inventory>[number];
export type Snapshot = { api: ReturnType<typeof records>; guests: ReturnType<typeof guestFacts>[] };
export type Fault = {
  node: string;
  armed: number;
  initial: number;
  drain: { at: number; hits: number; container: Container };
  hit: {
    at: number;
    hits: number;
    container: Container;
    api: Snapshot["api"];
    local: ReturnType<typeof readiness>;
  };
  final: number;
  removed: number;
};
export type Stage = {
  before: Snapshot;
  after: Snapshot;
  started: number;
  times: ReturnType<typeof timings>;
  post: { path: string; node: string; status: number; id: string; key: string };
  stored: { id: string; status: string };
  operation: ReturnType<typeof operationFact>;
  transport: string;
  event?: Update;
  fault: Fault | null;
  payload: number;
  disk: Disk;
  peak: Disk;
  usage: ReturnType<typeof usage>;
  trace: Visit[];
};
export type Cycle = {
  chart: string;
  world: string;
  build_sha: string;
  candidates: World["candidates"];
  commits: NonNullable<World["commits"]>;
  ips: World["ips"];
  identity: ReturnType<typeof attest>;
  station: string[];
  development: number;
  production: number;
  deploys: {
    id: string;
    commit: string;
    artifact: string;
    capacity: ReturnType<typeof capacity>;
  }[];
  stages: Stage[];
};

export const dataMarker = (world: string, id: number) => digest(world + "-" + id + "-untracked");

export function awakeSource(id: number, wake: any, instance: any, containers: Container[]) {
  const name = "instance-" + id;
  const guest = containers.find((c) => c.name === name);
  check(
    wake.kind === "instance.wake" &&
      wake.node === source &&
      wake.input?.instance_id === id &&
      wake.result?.instance_id === id &&
      wake.result.power === "awake" &&
      instance.id === id &&
      instance.node === source &&
      instance.status === "active" &&
      instance.container === name &&
      instance.power === "awake" &&
      isIPv4(instance.address) &&
      guest?.status === "Running" &&
      guest.address === instance.address,
    "awake development source",
  );
  return name;
}

export function diskCheck(disk: Disk, payload: number) {
  // Budget an export, two simultaneous JetStream copies, import staging and
  // an expanded destination, plus a GiB for Btrfs metadata and other writes.
  const reserve = 5 * Math.max(payload, 256 * 2 ** 20) + 2 ** 30;
  check(
    [payload, disk.used, disk.free, disk.backing].every(positive) &&
      Math.min(disk.free, disk.backing) >= reserve,
    "export, copy and import space",
  );
}

export function placement(c: Cycle, facts: Snapshot, prod: boolean, onSource: boolean) {
  const id = prod ? c.production : c.development;
  const node = onSource ? source : destination;
  const domain = transferDomain(prod);
  const live = prod ? c.commits.B : c.commits.A;
  const container = prod ? name(id, live) : "instance-" + id;
  const old = prod && onSource ? c.commits.A : null;
  const artifact = prod ? c.deploys[1].artifact : null;
  const { address, routes } = facts.api;
  const route = routes[0].id;
  check(
    isIPv4(address) &&
      positive(route) &&
      same(facts.api, {
        id,
        node,
        domain,
        status: "active",
        purpose: prod ? "production" : "default",
        worker_node: null,
        container,
        address,
        release: prod ? { live, old, artifact } : null,
        routes: [
          {
            id: route,
            instance_id: id,
            domain,
            publication: "private",
            node,
            status: "active",
            targets: [id],
          },
        ],
        selected: prod ? live.slice(0, 12) : null,
        releases: prod
          ? [live, ...(old ? [old] : [])].map((commit, i) => ({
              commit,
              release: commit.slice(0, 12),
              selected: i === 0,
            }))
          : [],
      }),
    "Instance, Route and release selection",
  );
  check(facts.guests.length === 2, "both guests");
  const appSite = {
    id: route,
    domain,
    publication: "private",
    instance: prod ? null : id,
    upstream: prod ? null : "http://" + address + ":8080",
    release: prod ? id : null,
  };
  const routeIds = new Set([route]);
  for (const [i, g] of facts.guests.entries()) {
    const guest = transferApps[i];
    const owner = g.node === node;
    check(
      g.node === guest && g.project === (prod ? "orbit-releases" : "orbit-instances"),
      guest + " project",
    );
    check(g.acl === owner, guest + " ACL");
    check(g.mirror === (owner && onSource), guest + " mirror");
    check(g.volume === (owner && prod) && g.folder === (owner && prod), guest + " release storage");
    check(g.link === (owner && prod ? container : null), guest + " live link");
    check(g.upstream === (owner && prod ? address + ":8080" : null), guest + " release upstream");

    // Each app-dev role publishes its own private Mailpit proxy. It stays
    // on that node when the application moves and leaves with the role.
    const app = g.sites.filter((s) => s.id === route);
    check(same(app, owner ? [appSite] : []), guest + " application site");
    const other = g.sites.filter((s) => s.id !== route);
    if (prod) check(other.length === 0, guest + " production site inventory");
    else {
      const mailpit = other[0]?.id;
      check(
        positive(mailpit) &&
          !routeIds.has(mailpit) &&
          same(other, [
            {
              id: mailpit,
              domain: `mailpit.${guest}.test`,
              publication: "private",
              instance: null,
              upstream: "http://127.0.0.1:8025",
              release: null,
            },
          ]),
        guest + " Mailpit site",
      );
      routeIds.add(mailpit);
    }
    if (!owner) {
      check(same(g.list, []) && g.workspace === null, "empty non-owner");
      continue;
    }
    const running = g.list.find((x) => x.name === container);
    check(
      running?.status === "Running" &&
        running.address === address &&
        same(g.workspace, {
          head: live,
          digest: digest(dataMarker(c.world, id)),
          untracked: prod ? null : "public" + markerPath({ id: c.world }),
        }),
      "HEAD and data",
    );
    check(g.list.length === (old ? 3 : 1), "container count");
    if (prod) {
      check(
        running.autostart === "true" &&
          running.artifact === artifact &&
          running.commit === live &&
          running.deployment === c.deploys[1].id &&
          running.shared === "instance-" + id + "-shared",
        "live release",
      );
      if (old) {
        const previous = g.list.find((x) => x.name === name(id, old));
        const prep = g.list.find((x) => x.name === "prepare-instance-" + id);
        check(
          previous?.status === "Stopped" &&
            previous.commit === old &&
            previous.autostart === "false" &&
            previous.artifact === c.deploys[0].artifact &&
            previous.deployment === c.deploys[0].id &&
            prep &&
            ["Stopped", "Frozen"].includes(prep.status),
          "retained release and preparation",
        );
      }
    }
  }
  // Application first, followed by each development node's Mailpit in guest order.
  return [...routeIds];
}

const unavailable = digest("Orbit Route unavailable");
const empty = digest("");
export function traffic(c: Pick<Cycle, "world" | "ips" | "development">, s: Stage, i: number) {
  const prod = i > 0,
    abort = i === 1;
  const { trace, started, times } = s;
  const terminal = started + times.terminal_ms;
  const paths = prod ? ["/"] : ["/", markerPath({ id: c.world })];
  const width = 2 * paths.length;
  const baseline = [],
    tail = [];
  let effect = 0,
    drained = false,
    switched = false,
    max_gap_ms = 0;
  check(trace.length % width === 0 && trace.length >= 7 * width, "complete peer rounds");
  for (let k = 0; k < trace.length; k += width) {
    const round = trace.slice(k, k + width);
    const serving = [0, 0];
    for (const [j, p] of round.entries()) {
      const side = Math.floor(j / paths.length);
      const target = c.ips[transferApps[side]];
      const path = paths[j % paths.length];
      const prev = trace[k + j - 1];
      const prior = trace[k + j - width];
      const gap = prior ? Math.max(p.start - prior.start, p.end - prior.end) : p.end - p.start;
      max_gap_ms = Math.max(max_gap_ms, gap);
      check(
        p.target === target &&
          (p.remote === target ||
            (p.remote === "" && p.status === 0 && [7, 28, 35].includes(p.exit))) &&
          p.domain === transferDomain(prod) &&
          p.path === path &&
          p.sequence === k / width + 1 &&
          positive(p.start) &&
          positive(p.end) &&
          p.end >= p.start &&
          p.end - p.start <= 1500 &&
          (!prev || p.start >= prev.end) &&
          gap >= 0 &&
          gap <= 2000,
        "peer, sequence and probe gaps",
      );
      if (p.status === 200) {
        const body =
          path === "/"
            ? marker(c.world, prod ? "B" : "A")
            : digest(dataMarker(c.world, c.development));
        check(p.exit === 0 && p.body_sha256 === body, "served body");
        serving[side]++;
        if (side) {
          check(
            !abort && p.start > started + times.admission_ms && (!prod || drained),
            "destination cutover",
          );
          switched = true;
          effect ||= p.end;
        } else {
          check(!switched && (!drained || abort), "source after drain or cutover");
          if (drained && abort) effect ||= p.end;
        }
      } else {
        const drain = p.exit === 0 && p.status === 503 && p.body_sha256 === unavailable;
        const absent =
          !(abort && !side) &&
          !(switched && side) &&
          p.body_sha256 === empty &&
          ((p.status === 0 && [7, 35].includes(p.exit)) || (p.exit === 0 && p.status === 404));
        const downtime =
          !prod &&
          p.start >= started &&
          p.start < terminal &&
          !side &&
          (drain ||
            (p.exit === 0 && [502, 503, 504].includes(p.status) && p.body_sha256 === empty) ||
            (p.status === 0 && p.exit === 28 && p.body_sha256 === empty));
        check(
          absent || downtime || (prod && !side && drain && p.start > started && p.start < terminal),
          "unexpected HTTPS failure",
        );
        if (drain && !side && prod) {
          check(p.start > started + times.admission_ms && (!abort || !effect), "drain window");
          drained = true;
        }
      }
    }
    check(!serving[0] || !serving[1], "dual service");
    if (round.at(-1)!.end <= started) baseline.push(serving);
    if (round[0].start >= terminal) tail.push(serving);
  }
  check(
    baseline.length >= 3 &&
      baseline.every((r) => same(r, [paths.length, 0])) &&
      tail.length >= 3 &&
      tail.every((r) => same(r, abort ? [1, 0] : [0, paths.length])) &&
      trace.at(-1)!.end <= started + times.verify_ms &&
      started + times.verify_ms - trace.at(-1)!.end < 2500 &&
      trace.some((p) => p.start > started + times.admission_ms && p.end < terminal) &&
      (!prod || drained) &&
      effect === started + times.effect_ms,
    "sustained baseline, effect and final service",
  );
  return { rounds: trace.length / width, max_gap_ms };
}

export function checkStage(c: Cycle, s: Stage, i: number) {
  const prod = i > 0,
    abort = i === 1;
  const { before, after, operation, post, started, stored, times, fault } = s;
  const beforeRoutes = placement(c, before, prod, true);
  const afterRoutes = placement(c, after, prod, abort);
  check(same(beforeRoutes, afterRoutes), "stable Route IDs");
  check(
    (!abort || same(before, after)) && (i !== 2 || same(c.stages[1].after, before)),
    "ownership and recovery",
  );
  const { admission_ms: a, terminal_ms: t, effect_ms: e, verify_ms: v } = times;
  check(
    [started, a, t, e, v].every(positive) &&
      a < t &&
      a < e &&
      e <= v &&
      t < v &&
      (!i || started > c.stages[i - 1].started + c.stages[i - 1].times.verify_ms),
    "timings",
  );
  const { id: instance_id, container, address } = before.api;
  const expected = {
    instance_id,
    source,
    destination,
    container,
    worker_node: null,
    flavor: prod ? "production" : null,
    artifact: before.api.release?.artifact ?? null,
  };
  const id = post.id,
    kind = "instance.transfer";
  const status = abort ? "failed" : "succeeded";
  const error_code = abort ? "deployment.not_ready" : null;
  const transfer = operation.input.transfer;
  const live = prod ? c.commits.B : null;
  const bytes = operation.result?.bytes;
  check(
    uuid.test(id) &&
      uuid.test(post.key) &&
      /^[a-f0-9]{32}$/.test(transfer) &&
      same(post, {
        id,
        key: post.key,
        path: `/instances/${instance_id}/transfer`,
        status: 202,
        node: destination,
      }) &&
      stored.id === id &&
      ["queued", "running"].includes(stored.status) &&
      (abort || (positive(bytes) && bytes <= 16 * 2 ** 30)) &&
      same(operation, {
        id,
        kind,
        node: source,
        status,
        error_code,
        input: { ...expected, address, transfer, commit: live },
        result: abort
          ? null
          : { ...expected, address: after.api.address, live, bytes, has_outcome: false },
      }),
    "transfer admission, input and stored terminal result",
  );
  check(
    s.transport === "operation.updated" &&
      same(s.event, {
        subject: "orbit.events.operation.updated",
        id,
        operation: id,
        kind,
        node: source,
        status,
      }),
    "terminal WebSocket event",
  );
  if (abort) {
    check(
      fault &&
        fault.node === destination &&
        positive(fault.armed) &&
        fault.armed < started &&
        fault.initial === 0,
      "prearmed destination fault",
    );
    const { drain, hit, final, removed } = fault;
    const candidate = hit.container;
    const original = before.guests[0].list.find((x) => x.name === container)!;
    check(
      drain.at > started + a &&
        drain.at < hit.at &&
        hit.at < started + e &&
        hit.at < started + t &&
        removed >= started + t &&
        removed <= started + v &&
        drain.hits === 0 &&
        same(hit.api, before.api) &&
        same(hit.local, { path: "/up", status: 200, body_sha256: marker(c.world, "B") }) &&
        positive(hit.hits) &&
        positive(final) &&
        final > hit.hits &&
        same(drain.container, {
          ...original,
          status: "Stopped",
          address: null,
          autostart: "false",
        }) &&
        isIPv4(candidate.address ?? "") &&
        same(candidate, { ...original, address: candidate.address, autostart: "false" }) &&
        s.trace.some(
          (p) =>
            p.target === c.ips[source] &&
            p.status === 503 &&
            p.start > started + a &&
            p.end <= drain.at,
        ) &&
        s.trace.some((p) => p.target === c.ips[source] && p.status === 503 && p.start >= hit.at),
      "stopped source, drain before hits, running import and recovery",
    );
  } else check(fault === null, "clean transfer");
  diskCheck(s.disk, s.payload);
  check(
    s.peak.used >= s.disk.used &&
      positive(s.peak.used) &&
      positive(s.peak.free) &&
      positive(s.peak.backing) &&
      s.peak.free <= s.disk.free &&
      s.peak.backing <= s.disk.backing &&
      s.usage.length === 4 &&
      s.usage.every(
        (u, j) =>
          u.guest === ["gateway", source, destination, "allowed"][j] &&
          [u.memory, u.memory_peak, u.disk].every(positive) &&
          u.memory_peak >= u.memory,
      ),
    "resource observations",
  );
  const https = traffic(c, s, i);
  return {
    id: paths[i],
    lane: abort ? "D" : "GW",
    status,
    code: error_code ?? "verified",
    derived: !abort,
    operation: id,
    instance_id,
    world: c.world,
    build_sha: c.build_sha,
    https,
  };
}

export function evidence(c: Cycle) {
  const { world, identity, build_sha, commits, ips } = c;
  const nodes = ["gateway", source, destination, "allowed"] as const;
  check(
    !Object.hasOwn(c, "synthetic") &&
      c.chart === chartName &&
      /^op[0-9a-f]{12}$/.test(world) &&
      positive(c.development) &&
      positive(c.production) &&
      c.production !== c.development &&
      nodes.every((g) => isIPv4(ips[g]) && positive(identity.memory_bytes[g])) &&
      new Set(nodes.map((g) => ips[g])).size === 4 &&
      same(c.station, [station.sha256, station.sha256]) &&
      /^[0-9a-f]{40}$/.test(build_sha) &&
      identity.build_sha === build_sha &&
      identity.processes.length === 3 &&
      identity.processes.every(
        (p, i) =>
          p.guest === nodes[i] &&
          positive(p.pid) &&
          p.service === (i ? "orbit-agent" : "orbit-gateway") &&
          hash.test(p.sha256) &&
          c.candidates[p.service] === p.sha256,
      ) &&
      identity.digest === digest(JSON.stringify([build_sha, identity.processes, world, commits])) &&
      revisions.every((r) => /^[0-9a-f]{40}$/.test(commits[r])) &&
      new Set(revisions.map((r) => commits[r].slice(0, 12))).size === revisions.length,
    "world, Station, Git and process identity",
  );
  check(
    c.deploys.length === 2 &&
      c.stages.length === 3 &&
      new Set([...c.deploys.map((d) => d.id), ...c.stages.map((s) => s.post.id)]).size === 5 &&
      new Set(c.stages.map((s) => s.post.key)).size === 3 &&
      new Set(c.stages.map((s) => s.operation.input.transfer)).size === 3,
    "unique transfers and deploys",
  );
  for (const [i, d] of c.deploys.entries()) {
    check(
      uuid.test(d.id) &&
        d.commit === (i ? commits.B : commits.A) &&
        /^sha256:[a-f0-9]{64}$/.test(d.artifact),
      "deployment",
    );
    preflight(d.capacity, i ? name(c.production, commits.A) : null);
  }
  return c.stages.map((s, i) => checkStage(c, s, i));
}
