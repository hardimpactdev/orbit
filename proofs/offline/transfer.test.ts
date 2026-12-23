import { expect, test } from "bun:test";
import { mkdtempSync, writeFileSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { randomUUID } from "node:crypto";
import { chart, compareTransfer } from "../diff";
import { digest, marker, name } from "../instance/evidence";
import {
  awakeSource,
  chartName,
  dataMarker,
  evidence,
  operationFact,
  paths,
  records,
  type Cycle,
  type Snapshot,
  type Stage,
} from "../instance/transfer-evidence";
import { station, transferApps, volumes } from "../lib/apps";
import { markerPath, transferDomain, type Visit } from "../lib/https";
import { command, ExecFailure, limitsFor, members, type World } from "../lib/incus";
import { parseInventory } from "../lib/transfer";
import { down } from "../lib/world";

const world = "op0123456789ab",
  build_sha = "a".repeat(40);
const [source, destination] = transferApps;
const ips = {
  gateway: "192.0.2.1",
  "app-a": "192.0.2.2",
  "app-b": "192.0.2.3",
  allowed: "192.0.2.4",
} as World["ips"];
const candidates = { "orbit-gateway": digest("gw"), "orbit-agent": digest("agent") };
const commits = {
  A: "a".repeat(40),
  F: "f".repeat(40),
  B: "b".repeat(40),
  C: "c".repeat(40),
  D: "d".repeat(40),
};
const processes: Cycle["identity"]["processes"] = (["gateway", source, destination] as const).map(
  (guest, i) => {
    const service = i ? "orbit-agent" : "orbit-gateway";
    return { guest, service, pid: 100 + i, sha256: candidates[service] };
  },
);
const memory_bytes = Object.fromEntries(Object.keys(ips).map((g) => [g, 1234567]));
const identity = {
  processes,
  build_sha,
  memory_bytes,
  digest: digest(JSON.stringify([build_sha, processes, world, commits])),
};
const binding = {
  id: world,
  build_sha,
  commits,
  candidates,
  ips,
  attestation_digest: identity.digest,
};
const development = 3,
  production = 4;
const deploys = [commits.A, commits.B].map((commit, i) => ({
  id: randomUUID(),
  commit,
  artifact: "sha256:" + digest(commit),
  capacity: {
    available: 4e9,
    size: 32e9,
    free: 16e9,
    backing: 20e9,
    preparation: null,
    live: i
      ? { name: name(production, commits.A), current: 1e8, active: 0, inactive: 0, swap: 4000 }
      : null,
  },
}));

function snapshot(prod: boolean, onSource: boolean): Snapshot {
  const node = onSource ? source : destination;
  const id = prod ? production : development;
  const address = onSource ? "198.51.100.1" : "198.51.100.2";
  const domain = transferDomain(prod);
  const container = prod ? name(id, commits.B) : "instance-" + id;
  const shared = prod ? "instance-4-shared" : null;
  const release = prod
    ? { live: commits.B, old: onSource ? commits.A : null, artifact: deploys[1].artifact }
    : null;
  const selection = prod
    ? {
        selected_release: commits.B.slice(0, 12),
        releases: [commits.B, ...(onSource ? [commits.A] : [])].map((commit, j) => ({
          release: commit.slice(0, 12),
          commit,
          selected: j === 0,
        })),
      }
    : null;
  const api = records(
    {
      id,
      node,
      status: "active",
      purpose: prod ? "production" : "default",
      worker_node: null,
      container,
      address,
      domain,
      release,
    },
    [
      {
        id: 9,
        instance_id: id,
        node,
        status: "active",
        targets: [id],
        domain,
        publication: "private",
      },
    ],
    selection,
  );
  const running = {
    name: container,
    address,
    status: "Running",
    shared,
    autostart: prod ? "true" : null,
    deployment: prod ? deploys[1].id : null,
    commit: prod ? commits.B : null,
    artifact: release?.artifact ?? null,
  };
  const old = {
    ...running,
    name: name(id, commits.A),
    status: "Stopped",
    address: null,
    autostart: "false",
    deployment: deploys[0].id,
    commit: commits.A,
    artifact: deploys[0].artifact,
  };
  const prep = { ...old, name: "prepare-instance-" + id };
  return {
    api,
    guests: transferApps.map((guest, i) => {
      const active = guest === node;
      const sites = [];
      if (!prod)
        sites.push({
          id: i + 1,
          domain: `mailpit.${guest}.test`,
          publication: "private",
          instance: null,
          upstream: "http://127.0.0.1:8025",
          release: null,
        });
      if (active)
        sites.push({
          id: 9,
          domain,
          publication: "private",
          instance: prod ? null : id,
          upstream: prod ? null : "http://" + address + ":8080",
          release: prod ? id : null,
        });
      return {
        node: guest,
        project: prod ? "orbit-releases" : "orbit-instances",
        list: active ? [running, ...(prod && onSource ? [old, prep] : [])] : [],
        acl: active,
        volume: active && prod,
        folder: active && prod,
        mirror: active && onSource,
        link: active && prod ? container : null,
        upstream: active && prod ? address + ":8080" : null,
        sites,
        workspace: active
          ? {
              head: prod ? commits.B : commits.A,
              digest: digest(dataMarker(world, id)),
              untracked: prod ? null : "public" + markerPath({ id: world }),
            }
          : null,
      };
    }),
  };
}

function stage(i: number): Stage {
  const prod = i > 0,
    abort = i === 1;
  const before = snapshot(prod, true),
    after = snapshot(prod, abort);
  const instance_id = before.api.id;
  const started = 10000 * (i + 1);
  const trace: Visit[] = [];
  for (let n = 0; n < 15; n++) {
    for (const [side, node] of transferApps.entries()) {
      for (const path of prod ? ["/"] : ["/", markerPath({ id: world })]) {
        const start = started - 800 + n * 200 + side * 50 + (path === "/" ? 0 : 20);
        const serves = side ? n >= 10 && !abort : n < 6 || (abort && n >= 10);
        const drain = !side && n >= 6 && n < 10;
        const body =
          path === "/" ? marker(world, prod ? "B" : "A") : digest(dataMarker(world, development));
        trace.push({
          start,
          end: start + 10,
          target: ips[node],
          remote: serves || drain ? ips[node] : "",
          path,
          domain: transferDomain(prod),
          sequence: n + 1,
          status: serves ? 200 : drain ? (prod ? 503 : 502) : 0,
          exit: serves || drain ? 0 : 35,
          body_sha256: serves ? body : digest(prod && drain ? "Orbit Route unavailable" : ""),
        });
      }
    }
  }
  const id = randomUUID(),
    kind = "instance.transfer",
    status = abort ? "failed" : "succeeded";
  const common = {
    instance_id,
    source,
    destination,
    container: before.api.container,
    ...(prod ? { flavor: "production", artifact: deploys[1].artifact } : {}),
  };
  const original = before.guests[0].list[0];
  return {
    before,
    after,
    trace,
    started,
    times: { admission_ms: 80, terminal_ms: 1400, effect_ms: abort ? 1210 : 1260, verify_ms: 2200 },
    post: {
      path: `/instances/${instance_id}/transfer`,
      id,
      node: destination,
      status: 202,
      key: randomUUID(),
    },
    stored: { id, status: "running" },
    transport: "operation.updated",
    event: {
      subject: "orbit.events.operation.updated",
      id,
      operation: id,
      kind,
      node: source,
      status,
    },
    operation: operationFact({
      id,
      kind,
      node: source,
      status,
      error_code: abort ? "deployment.not_ready" : null,
      input: {
        ...common,
        address: before.api.address,
        commit: prod ? commits.B : null,
        transfer: randomUUID().replaceAll("-", ""),
      },
      result: abort
        ? null
        : { ...common, address: after.api.address, bytes: 500000, live: prod ? commits.B : null },
    }),
    fault: abort
      ? {
          node: destination,
          armed: started - 50,
          initial: 0,
          drain: {
            at: started + 500,
            hits: 0,
            container: { ...original, status: "Stopped", address: null, autostart: "false" },
          },
          hit: {
            at: started + 750,
            hits: 10,
            api: structuredClone(before.api),
            local: { status: 200, path: "/up", body_sha256: marker(world, "B") },
            container: { ...original, address: "198.51.100.2", autostart: "false" },
          },
          final: 500,
          removed: started + 1450,
        }
      : null,
    payload: 1e9,
    disk: { used: 16e9, free: 16e9, backing: 20e9 },
    peak: { used: 17e9, free: 15e9, backing: 19e9 },
    usage: Object.keys(ips).map((guest) => ({
      guest: guest as keyof typeof ips,
      memory: 50000,
      memory_peak: 60000,
      disk: 100000,
    })),
  };
}

const cycle: Cycle = {
  chart: chartName,
  world,
  build_sha,
  candidates,
  commits,
  ips,
  identity,
  station: [station.sha256, station.sha256],
  development,
  production,
  deploys,
  stages: [0, 1, 2].map(stage),
};
const sample = { ...cycle, passed: true, outcomes: evidence(cycle) };
const exported = chart(chartName);

test("transfer diff uses the actual chart and lists every untested outcome", () => {
  const report = compareTransfer(JSON.parse(JSON.stringify(sample)), binding);
  expect(report.errors).toEqual([]);
  expect(report.covered).toEqual(paths);
  expect(report.unexercised).toEqual(exported.map((r) => r.id).filter((id) => !paths.includes(id)));
  expect(report.unexercised).toContain("split-transfer");
  expect(report.unexercised).toContain("production-cleanup");
  for (const change of [{ code: "wrong" }, { lane: "S" }, { status: "failed" }])
    expect(
      compareTransfer(
        sample,
        binding,
        exported.map((r) => (r.id === paths[0] ? { ...r, ...change } : r)),
      ).errors.length,
    ).toBeGreaterThan(0);
  expect(
    compareTransfer(sample, { ...binding, id: "op999999999999" }, exported).errors.length,
  ).toBeGreaterThan(0);
  expect(
    compareTransfer(sample, { ...binding, ips: { ...ips, allowed: ips.gateway } }, exported).errors
      .length,
  ).toBeGreaterThan(0);
});

const changes: Record<string, (r: typeof sample) => unknown> = {
  "lost marker": (r) => (r.stages[0].after.guests[1].workspace!.digest = digest("")),
  "tracked marker": (r) => (r.stages[0].before.guests[0].workspace!.untracked = null),
  "wrong HEAD": (r) => (r.stages[2].after.guests[1].workspace!.head = commits.A),
  "lost shared data": (r) => (r.stages[1].after.guests[0].workspace!.digest = digest("")),
  "stale source": (r) =>
    r.stages[0].after.guests[0].list.push(r.stages[0].before.guests[0].list[0]),
  "stale mirror": (r) => (r.stages[2].after.guests[0].mirror = true),
  "stale ACL": (r) => (r.stages[0].after.guests[0].acl = true),
  "stale Route": (r) => (r.stages[2].after.api.routes[0].node = source),
  "stale Caddy site": (r) =>
    r.stages[0].after.guests[0].sites.push(r.stages[0].before.guests[0].sites[1]),
  "missing development app site": (r) => r.stages[0].after.guests[1].sites.pop(),
  "missing Mailpit": (r) => r.stages[0].before.guests[1].sites.pop(),
  "changed Mailpit Route ID": (r) => (r.stages[0].after.guests[0].sites[0].id = 7),
  "unrelated development site": (r) =>
    r.stages[0].before.guests[1].sites.push(r.stages[0].before.guests[0].sites[0]),
  "Mailpit pointing to the app": (r) => {
    const [mailpit, app] = r.stages[0].before.guests[0].sites;
    mailpit.upstream = app.upstream;
  },
  "Mailpit left on production": (r) =>
    r.stages[2].after.guests[0].sites.push(r.stages[0].after.guests[0].sites[0]),
  "dual serving": (r) =>
    Object.assign(r.stages[0].trace[22], {
      remote: ips[destination],
      exit: 0,
      status: 200,
      body_sha256: marker(world, "A"),
    }),
  "wrong peer": (r) => (r.stages[0].trace[0].remote = ips[destination]),
  "unknown serving address": (r) => (r.stages[0].trace[0].remote = ""),
  "wrong hostname": (r) => (r.stages[0].trace[0].domain = "other.test"),
  "wrong body": (r) => (r.stages[0].trace[1].body_sha256 = marker(world, "B")),
  "probe gap": (r) => r.stages[1].trace.splice(10, 2),
  "missing drain": (r) => (r.stages[1].fault!.drain.container.status = "Running"),
  "missing 503": (r) =>
    r.stages[1].trace
      .filter((p) => p.status === 503)
      .forEach((p) => Object.assign(p, { status: 0, exit: 35, body_sha256: digest("") })),
  "ineffective reject": (r) => (r.stages[1].fault!.hit.hits = 0),
  "fault before stop": (r) => (r.stages[1].fault!.drain.hits = 2),
  "unhealthy imported backend": (r) => (r.stages[1].fault!.hit.local.status = 500),
  "cutover during abort": (r) => (r.stages[1].fault!.hit.api.node = destination),
  "wrong hit": (r) => (r.stages[1].fault!.hit.container.commit = commits.A),
  "missing recovery": (r) => r.stages[1].trace.splice(20),
  "wrong restored address": (r) => (r.stages[1].after.api.address = "192.0.2.50"),
  "autostart off": (r) => (r.stages[1].after.guests[0].list[0].autostart = "false"),
  orphan: (r) => (r.stages[1].after.guests[1].volume = true),
  "orphan folder": (r) => (r.stages[1].after.guests[1].folder = true),
  "wrong retention": (r) => (r.stages[2].after.api.release!.old = commits.A),
  "wrong artifact": (r) => (r.stages[2].after.guests[1].list[0].artifact = deploys[0].artifact),
  "wrong link": (r) => (r.stages[2].after.guests[1].link = name(production, commits.A)),
  "bad build hash": (r) => (r.identity.processes[2].sha256 = digest("other")),
  "bad Station": (r) => r.station.pop(),
  "stale UUID": (r) => (r.stages[1].event!.operation = randomUUID()),
  "wrong input": (r) => (r.stages[0].operation.input.destination = source),
  "unexpected outcome": (r) => (r.stages[0].operation.result!.has_outcome = true),
  "missing bytes": (r) => (r.stages[0].operation.result!.bytes = 0),
  "result on abort": (r) => (r.stages[1].operation.result = r.stages[2].operation.result),
  "HTTP-only": (r) => (r.stages[2].transport = "http"),
  "reused key": (r) => (r.stages[2].post.key = r.stages[1].post.key),
  "unverified stored state": (r) => (r.stages[2].stored.status = "succeeded"),
  "no peak": (r) => (r.stages[2].usage[0].memory_peak = 0),
  "missing disk headroom": (r) => (r.stages[0].disk.backing = 1e9),
  "no deploy headroom": (r) => (r.deploys[1].capacity.available = 0),
  "invented timing": (r) => r.stages[0].times.effect_ms++,
  "synthetic provenance": (r) => Object.assign(r, { synthetic: true }),
  "missing stages": (r) => r.stages.splice(0),
  "missing ID": (r) => r.outcomes.pop(),
  "unknown ID": (r) => (r.outcomes[0].id = "invented"),
  "forged ID": (r) => (r.outcomes[0].id = "split-transfer"),
  "duplicate ID": (r) => r.outcomes.push(r.outcomes[1]),
  "wrong code": (r) => (r.outcomes[1].code = "verified"),
  "wrong instance": (r) => (r.outcomes[0].instance_id = production),
  "wrong Operation": (r) => (r.outcomes[1].operation = randomUUID()),
};
for (const [label, change] of Object.entries(changes))
  test("transfer rejects " + label, () => {
    const r = structuredClone(sample);
    change(r);
    expect(compareTransfer(r, binding, exported).errors.length).toBeGreaterThan(0);
  });

test("partial Incus rows during abort prove neither a release state nor an empty project", () => {
  const { drain, hit } = sample.stages[1].fault!;
  const stopped = drain.container;
  const release = {
    name: stopped.name,
    status: "Stopped",
    config: {
      "boot.autostart": "false",
      "user.orbit.release.commit": stopped.commit,
      "user.orbit.release.artifact": stopped.artifact,
      "user.orbit.release.operation": stopped.deployment,
    },
    expanded_devices: { shared: { path: "/srv/shared", source: stopped.shared } },
    state: null,
  };
  const partial = {
    name: "prepare-instance-" + production,
    status: "Error",
    config: null,
    expanded_devices: null,
  };
  expect(parseInventory("[]")).toEqual([]);
  expect(parseInventory(JSON.stringify([release, partial]))).toBeNull();
  expect(parseInventory(JSON.stringify([{ ...release, config: null }]))).toBeNull();
  expect(parseInventory(JSON.stringify([{ ...release, expanded_devices: null }]))).toBeNull();
  expect(parseInventory(JSON.stringify([release]))).toEqual([stopped]);
  const addresses = [{ family: "inet", address: hit.container.address }];
  const running = { ...release, status: "Running", state: { network: { eth0: { addresses } } } };
  expect(parseInventory(JSON.stringify([running]))).toEqual([hit.container]);
});

test("the development marker requires a matching wake and a running source", () => {
  const { api, guests } = snapshot(false, true);
  const instance = { ...api, power: "awake" };
  const wake = {
    kind: "instance.wake",
    node: source,
    input: { instance_id: development },
    result: { instance_id: development, power: "awake" },
  };
  const list = guests[0].list;
  expect(awakeSource(development, wake, instance, list)).toBe(api.container);
  expect(() => awakeSource(development, wake, { ...instance, power: "asleep" }, list)).toThrow();
  for (const status of ["Frozen", "Stopped"])
    expect(() => awakeSource(development, wake, instance, [{ ...list[0], status }])).toThrow();
  wake.result.instance_id = production;
  expect(() => awakeSource(development, wake, instance, list)).toThrow();
});

test("bounded exec diagnostics never expose arguments, input, stdout or stderr", () => {
  for (const [reason, issue] of [
    ["Error: Instance is frozen", "inactive"],
    ["Error: Instance is not running", "inactive"],
    ["no space left", "disk"],
    ["permission denied", "permission"],
    ["unknown", "unclassified"],
    ["x".repeat(4096) + "permission denied", "unclassified"],
  ]) {
    try {
      command(
        ["sh", "-c", 'cat >&2; echo "$1"; echo "$1" >&2; exit 17', "sh", "synthetic-arg"],
        reason + " synthetic-input",
        5,
        { guest: source, phase: "script" },
      );
      throw Error("did not fail");
    } catch (e) {
      expect(e).toBeInstanceOf(ExecFailure);
      expect(String(e)).toBe(`Error: app-a exec script failed (17, ${issue})`);
      expect(JSON.stringify(e)).not.toContain("synthetic");
    }
  }
});

test("partial transfer cleanup deletes the four owned volumes before the loop pool", () => {
  const w = { id: world, transfer: true } as World;
  expect(members(w)).toEqual(["gateway", source, destination, "allowed"]);
  expect(limitsFor(w)[source]).toBe(6144);
  const owned = { name: world, config: { "user.proof": world } };
  const names = transferApps.flatMap((n) => volumes(n).map((v) => v.volume));
  expect(new Set(names).size).toBe(4);
  const calls: string[][] = [];
  down(w, (...args) => {
    if (args[0] !== "query") {
      calls.push(args);
      return "";
    }
    if (args[1].includes("volumes/custom"))
      return JSON.stringify([
        ...names.map((name) => ({ ...owned, name })),
        { name: names[0], config: {} },
        { ...owned, name: "unrelated" },
      ]);
    return JSON.stringify(args[1].includes("storage-pools") ? [owned] : []);
  });
  expect(calls).toEqual([
    ...names.map((n) => ["storage", "volume", "delete", world, n]),
    ["storage", "delete", world],
  ]);
});

test("partial transfer worlds reject leaked loops or mounts after Incus teardown", () => {
  const w = { id: world, transfer: true, runner_forwarding: true } as World;
  for (const leak of ["losetup", "findmnt"]) {
    expect(() =>
      down(
        w,
        () => "[]",
        (args) => {
          if (args.includes("losetup") && leak === "losetup")
            return "/var/lib/incus/disks/" + world + ".img";
          if (args.includes("findmnt") && leak === "findmnt")
            return "/var/lib/incus/storage-pools/" + world;
          return "";
        },
      ),
    ).toThrow("cleanup incomplete");
  }
});

test("transfer projections exclude raw grants, environment and Operation errors", () => {
  const secret = "synthetic-confidential";
  const op = operationFact({ input: { key: secret }, error: secret, result: { details: secret } });
  const facts = records({ release: null, env: secret }, [{ secret }], null);
  expect(JSON.stringify({ op, facts })).not.toContain(secret);
});

test("the CLI refuses a self-consistent synthetic transfer receipt without the running build", () => {
  const dir = mkdtempSync(tmpdir() + "/transfer-");
  try {
    const path = dir + "/receipt";
    writeFileSync(path, JSON.stringify(sample));
    writeFileSync(dir + "/state", JSON.stringify({ ...binding, transfer: true }));
    const result = Bun.spawnSync([process.execPath, "proofs/diff.ts"], {
      env: {
        ...process.env,
        WORLD_STATE: dir + "/state",
        WORLD_BIN: dir,
        WORLD_TRANSFER: "1",
        WORLD_RECEIPT: path,
      },
      timeout: 4000,
    });
    expect(result.exitCode).toBe(1);
    const receipt = JSON.parse(readFileSync(path, "utf8"));
    expect(receipt.passed).toBe(false);
    expect(receipt.coverage.covered).toEqual([]);
    expect(receipt.coverage.unexercised).toEqual(exported.map((o) => o.id));
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
