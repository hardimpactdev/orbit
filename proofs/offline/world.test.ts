import { builtCandidates, verifiedBuild } from "../lib/candidates";
import { withAgentPaused } from "../lib/traffic";
import { test, expect } from "bun:test";
import { statSync, readFileSync, existsSync, mkdirSync, mkdtempSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { parse } from "../world";
import { members, readWorld, command, volumePool, type World } from "../lib/incus";
import { verifyProcess, disks, down, enroll, manage, runnerForwarding } from "../lib/world";

import { diagnostic, serialize } from "../lib/diagnostics";
import { apps, spec, subnet, topologies, type Topology } from "../lib/topology";
import { allVolumes, volumeConfig } from "../lib/apps";
import { complete, digestFiles, inputs, recipe, stale, stations, templateName, type Inventory } from "../lib/golden";
import { lanes, leaks, parse as parseRun, runLane } from "../run";
import { buildEnv } from "../build";
const w = { id: "op0123456789ab", topology: "firewall" } as World;
const guests = members(w);

test("world commands use an explicit state and reject ambiguous arguments", () => {
  for (const topology of Object.keys(topologies) as Topology[]) {
    expect(spec({ topology })).not.toHaveProperty("chart");
    expect(parse(["up", "--topology", topology, "--state", "a.json"])).toEqual({
      action: "up",
      topology,
      path: "a.json",
      slot: 0,
    });
  }
  expect(parse(["up", "--topology", "deploy", "--slot", "3"]).slot).toBe(3);
  expect(parse(["prune-golden"]).action).toBe("prune-golden");
  for (const action of ["reset", "attest", "down"])
    expect(parse([action, "--state", "a.json"])).toEqual({ action, path: "a.json", topology: undefined, slot: 0 });
  for (const invalid of [
    [],
    ["delete"],
    ["up"],
    ["up", "--topology"],
    ["up", "--topology", "unknown"],
    ["up", "--topology", "constructor"],
    ["down", "--topology", "release"],
    ["up", "--topology", "release", "--topology", "deploy"],
    ["up", "--state"],
    ["up", "--x", "a"],
    ["reset", "--state", "--bad"],
    ["down", "a"],
    ["up", "--topology", "deploy", "--slot", "10"],
    ["reset", "--slot", "1"],
    ["prune-golden", "--all"],
  ])
    expect(() => parse(invalid)).toThrow();
});

test("incomplete state is cleanup-only and down is idempotent on a missing file", async () => {
  const dir = mkdtempSync(tmpdir() + "/proof-");
  try {
    const path = dir + "/state";
    expect(await manage("down", path)).toEqual({ removed: false });
    writeFileSync(path, JSON.stringify(w));
    expect(readWorld(path)).toEqual(w);
    await expect(manage("reset", path)).rejects.toThrow("incomplete");
    writeFileSync(path, JSON.stringify({ ...w, project: "elsewhere" }));
    expect(() => readWorld(path)).toThrow("ORBIT_PROOF_PROJECT");
    writeFileSync(path, '{"id":"default"}');
    expect(() => readWorld(path)).toThrow();
  } finally {
    rmSync(dir, { recursive: true });
  }
});

const nestedWorlds = (Object.keys(topologies) as Topology[]).filter((t) => spec({ topology: t }).pools);

test("guests and their volumes stop, snapshot or restore, and start as one paired state", async () => {
  for (const topology of ["firewall", ...nestedWorlds] as Topology[])
    for (const kept of [{}, { pool: "shared", slot: 0, cidr: subnet(topology) }])
      for (const restore of [false, true]) {
        const world = { ...w, topology, ...kept } as World;
        const names = members(world).map((g) => w.id + "-" + g);
        const disk = allVolumes(world).map((v) => v.volume);
        expect(disk.length > 0).toBe(topology !== "firewall");
        const phases: Record<string, string[]> = { get: [], stop: [], snapshot: [], start: [] };
        const order: string[] = [];
        let busy = "";
        await disks(world, restore, async (...args) => {
          const phase = Object.keys(phases).find((p) => args.includes(p))!;
          order.push(phase);
          phases[phase].push(args.join(" "));
          // Siblings of one phase overlap. No other phase may start meanwhile.
          expect(busy === "" || busy === phase).toBe(true);
          busy = phase;
          await Bun.sleep(1);
          busy = "";
          return w.id;
        });
        expect(order).toEqual(order.toSorted((a, b) => Object.keys(phases).indexOf(a) - Object.keys(phases).indexOf(b)));
        const verb = restore ? "restore" : "create";
        expect(phases.stop).toEqual(names.map((n) => `stop ${n} ` + (restore ? "--force" : "--timeout 60")));
        expect(phases.snapshot).toEqual([
          ...names.map((n) => `snapshot ${verb} ${n} enrolled`),
          ...disk.map((v) => `storage volume snapshot ${verb} ${volumePool(world)} ${v} enrolled`),
        ]);
        expect(phases.start).toEqual(names.map((n) => "start " + n));
      }
});

test("a clone is snapshotted before its first start", async () => {
  const verbs: string[] = [];
  await disks(w, false, async (...args) => (verbs.push(args[0]), w.id), false);
  expect(verbs).not.toContain("stop");
  expect(verbs.lastIndexOf("snapshot")).toBeLessThan(verbs.indexOf("start"));
});

test("a failed snapshot lets its siblings finish and starts nothing", async () => {
  const calls: string[] = [];
  const work = disks(w, false, async (...args) => {
    calls.push(args[0]);
    if (args[0] === "snapshot" && args[2].endsWith("-gateway")) throw Error("busy");
    return w.id;
  });
  await expect(work).rejects.toThrow("snapshot failed");
  expect(calls.filter((c) => c === "snapshot")).toHaveLength(guests.length);
  expect(calls).not.toContain("start");
});

test("app volumes are named and tagged for one world, and never block volumes on a shared zpool", () => {
  const world = { ...w, topology: "transfer-prod", pool: "shared" } as World;
  expect(volumeConfig(world)).toEqual({ "security.shifted": "true", "user.proof": w.id });
  expect(volumePool(world)).toBe(w.id);
  expect(volumePool({ ...world, slot: 2, cidr: subnet("transfer-prod", 2) })).toBe("golden-transfer-prod-2");
  expect(allVolumes(world).map((v) => v.volume)).toEqual([
    w.id + "-app-a-release-pool",
    w.id + "-app-b-release-pool",
    w.id + "-app-dev-instance-pool",
  ]);
});

test("partial cleanup requires ownership, attempts remaining resources and reports failure", async () => {
  const owned = { name: w.id, config: { "user.proof": w.id } };
  const calls: string[][] = [];
  async function run(...args: string[]) {
    if (args[0] === "query")
      return JSON.stringify([
        owned,
        { ...owned, name: w.id + "-gateway" },
        { name: w.id + "-allowed", config: {} },
        { ...owned, name: "unrelated" },
      ]);
    calls.push(args);
    if (args[0] === "delete") throw Error("busy");
    return "";
  }
  await expect(down(w, run)).rejects.toThrow("incomplete");
  expect(calls[0]).toEqual(["delete", w.id + "-gateway", "--force"]);
  expect(calls.slice(1).toSorted()).toEqual([
    ["network", "delete", w.id],
    ["storage", "delete", w.id],
  ]);
});

test("runner forwarding is scoped to the new bridge and unwinds a partial up", async () => {
  const changes: string[][] = [];
  let policy = "-P FORWARD ACCEPT";
  const run = (args: string[]) => {
    expect(args.slice(0, 5)).toEqual(["sudo", "-n", "iptables", "-w", "5"]);
    if (args[5] === "-S") return policy;
    changes.push(args.slice(5));
    return "";
  };
  runnerForwarding(w.id, true, run);
  expect(changes).toEqual([]);
  policy = "-P FORWARD DROP";
  runnerForwarding(w.id, true, run);
  expect(changes.map((args) => args.slice(0, args.indexOf("comment") - 1))).toEqual([
    ["-I", "FORWARD", "-i", w.id, "-o", w.id],
    ["-I", "FORWARD", "-i", w.id, "-p", "tcp", "-m", "multiport", "--dports", "80,443"],
    ["-I", "FORWARD", "-o", w.id, "-m", "conntrack", "--ctstate", "ESTABLISHED,RELATED"],
  ]);
  // Only the first two rules were installed before provisioning failed.
  policy += '\n-A FORWARD -i other -m comment --comment "other-apt" -j ACCEPT';
  for (const rule of changes.slice(0, 2)) policy += "\n-A " + rule.slice(1).join(" ");
  const owned = { name: w.id, config: { "user.proof": w.id } };
  const calls: string[][] = [];
  await down(
    { ...w, runner_forwarding: true },
    async (...args) => {
      if (args[0] === "query") return JSON.stringify(args[1].includes("/networks") ? [owned] : []);
      calls.push(args);
      return "";
    },
    run,
  );
  expect(changes.slice(3)).toEqual(changes.slice(0, 2).map((args) => ["-D", ...args.slice(1)]));
  expect(calls).toEqual([["network", "delete", w.id]]);
});

test("attestation rejects absent or changing PID and stale host, staged or running binary", () => {
  const h = "a".repeat(64);
  verifyProcess(h, "19", "19", [h, h, h]);
  for (const pid of ["0", "", "NaN", "-1"]) expect(() => verifyProcess(h, pid, pid, [h, h, h])).toThrow();
  expect(() => verifyProcess(h, "19", "20", [h, h, h])).toThrow();
  for (let i = 0; i < 3; i++) {
    const hashes = [h, h, h];
    hashes[i] = "b".repeat(64);
    expect(() => verifyProcess(h, "19", "19", hashes)).toThrow();
  }
});

test("a stale world cannot reset a replacement peer", async () => {
  const calls: string[] = [];
  await expect(
    disks(w, true, async (...args) => {
      calls.push(args[0]);
      return args[2].endsWith("-denied") ? "other" : w.id;
    }),
  ).rejects.toThrow("ownership mismatch");
  expect(calls).toEqual(guests.map(() => "config"));
});

function stageCandidates(dir: string) {
  const build_sha = command(["git", "rev-parse", "HEAD"]);
  const gateway = "#!/bin/sh\necho orbit-hub " + build_sha + "\n";
  writeFileSync(dir + "/orbit-hub", gateway, { mode: 0o755 });
  writeFileSync(dir + "/orbit-agent", "candidate agent", { mode: 0o755 });
  const output = (name: string) =>
    JSON.stringify({ reason: "compiler-artifact", executable: dir + "/" + name });
  const candidates = builtCandidates(dir, output("orbit-hub") + "\n" + output("orbit-agent"));
  writeFileSync(dir + "/proof-build.json", JSON.stringify({ build_sha, candidates }));
  return { build_sha, candidates, gatewayOnly: output("orbit-hub") };
}

function up(dir: string, incus: string) {
  writeFileSync(dir + "/incus", "#!/bin/sh\n" + incus, { mode: 0o755 });
  return Bun.spawnSync(
    [process.execPath, "proofs/world.ts", "up", "--topology", "firewall", "--state", dir + "/state"],
    {
      env: {
        PATH: dir + ":" + process.env.PATH,
        WORLD_BIN: dir,
        WORLD_IMAGE_FINGERPRINT: "e".repeat(64),
        WORLD_RUNNER_FORWARDING: "0",
        WORLD_RECEIPT: dir + "/receipt",
      },
      timeout: 4000,
    },
  );
}

test("up rejects an Agent replaced before provisioning even when Gateway reports HEAD", () => {
  const dir = mkdtempSync(tmpdir() + "/proof-");
  try {
    const { build_sha, candidates, gatewayOnly } = stageCandidates(dir);
    expect(() => builtCandidates(dir, gatewayOnly)).toThrow("missing build output for orbit-agent");
    const manifest = dir + "/proof-build.json";
    writeFileSync(manifest, JSON.stringify({ build_sha: "0".repeat(40), candidates }));
    expect(() => verifiedBuild(dir)).toThrow("not for HEAD");
    writeFileSync(manifest, JSON.stringify({ build_sha, candidates }));
    expect(verifiedBuild(dir)).toEqual({ build_sha, candidates });
    writeFileSync(dir + "/orbit-agent", "older, unrelated agent");
    const result = up(dir, 'touch "$WORLD_BIN/contacted"\nexit 1\n');
    expect(result.exitCode).not.toBe(0);
    expect(existsSync(dir + "/state")).toBe(false);
    expect(existsSync(dir + "/contacted")).toBe(false);
    expect(result.stderr.toString()).toContain("orbit-agent does not match");
  } finally {
    rmSync(dir, { recursive: true });
  }
});

test("APT exit 100 fails up and leaves only sanitized setup evidence for upload", () => {
  const dir = mkdtempSync(tmpdir() + "/proof-");
  try {
    const { build_sha } = stageCandidates(dir);
    const result = up(
      dir,
      `
test "$1 $2" = "--project default" || exit 9
shift 2
case "$*" in
  "network get "*) echo 10.1.2.1/24 ;;
  "config get "*' volatile.base_image') echo "$WORLD_IMAGE_FINGERPRINT" ;;
  "exec "*' ip -4 addr show eth0') echo 'inet 10.1.2.11/24 inet 10.1.2.12/24 inet 10.1.2.13/24 inet 10.1.2.14/24' ;;
  "exec "*' apt-get '*' APT::Update::Error-Mode=any update')
    echo 'Failed to fetch http://synthetic:secret@example.invalid' >&2
    exit 100 ;;
esac`,
    );
    expect(result.exitCode).not.toBe(0);
    expect(result.stderr.toString()).toContain("gateway apt update failed (100)");
    expect(result.stderr.toString()).toContain("app-dev apt update failed (100)");
    expect(result.stderr.toString()).not.toContain("synthetic:secret");
    const receipt = JSON.parse(readFileSync(dir + "/receipt", "utf8"));
    expect(receipt.build_sha).toBe(build_sha);
    expect(receipt.passed).toBe(false);
    expect(receipt.error).toContain("Failed to fetch");
    expect(receipt.error).not.toContain("synthetic:secret");
    expect(statSync(dir + "/state").mode & 0o777).toBe(0o600);
    expect(readWorld(dir + "/state").attestation_digest).toBeUndefined();
  } finally {
    rmSync(dir, { recursive: true });
  }
});

test("sabotage stops the attested process and resumes it even if the probe throws", async () => {
  const child = Bun.spawn(["sleep", "20"]);
  try {
    const state = () => readFileSync("/proc/" + child.pid + "/status", "utf8").match(/^State:\s+(\w)/m)?.[1];
    // Use a disposable process for the Agent and stub only the PID lookup.
    const run = (_world: World, guest: string, script: string) => {
      expect(guest).toBe("app-dev");
      return command(
        ["bash", "-eu", "-o", "pipefail", "-s"],
        `systemctl() { echo ${child.pid}; }\n${script}`,
        4,
      );
    };
    for (const fail of [false, true]) {
      const measure = () =>
        withAgentPaused(
          w,
          child.pid,
          () => {
            expect(state()).toBe("T");
            if (fail) throw Error("broken probe");
            return "connect=124";
          },
          run,
        );
      if (fail) expect(measure).toThrow("broken probe");
      else expect(measure()).toBe("connect=124");
      expect(state()).not.toBe("T");
    }
  } finally {
    child.kill("SIGKILL");
    await child.exited;
  }
});

test("nested worlds remove only owned volumes before a disposable pool and check partial setup for leaks", async () => {
  for (const topology of nestedWorlds)
    for (const kept of [undefined, { pool: "shared", slot: 0, cidr: subnet(topology) }]) {
      const world = { ...w, topology, ...kept } as World;
      const pool = { name: volumePool(world), config: { "user.proof-golden": "pool" } };
      const names = allVolumes(world).map((v) => v.volume);
      const owned = { name: w.id, config: { "user.proof": w.id } };
      const calls: string[][] = [];
      await down(
        world,
        async (...args) => {
          if (args[0] !== "query") {
            calls.push(args);
            return "";
          }
          if (args[1].includes("volumes/custom"))
            return JSON.stringify([
              ...names.map((name) => ({ ...owned, name })),
              { ...owned, name: "unrelated" },
              { name: "golden-deploy-0-" + "a".repeat(12) + "-app-a-instance-pool", config: {} },
            ]);
          return JSON.stringify(args[1].includes("storage-pools") ? [kept ? pool : owned] : []);
        },
        () => "",
      );
      // A golden topology's pool always survives.
      expect(calls).toEqual([
        ...names.map((n) => ["storage", "volume", "delete", pool.name, n]),
        ...(kept ? [] : [["storage", "delete", w.id]]),
      ]);
      // Before the pool exists there is nothing to list or remove.
      await down(world, async (...args) => {
        if (args[1].includes("volumes/custom")) throw Error("missing pool");
        return "[]";
      }, () => "");
      for (const leak of ["losetup", "findmnt"])
        await expect(
          down(
            world,
            async () => "[]",
            (args) => {
              if (!args.includes(leak)) return "";
              return leak === "losetup"
                ? "/var/lib/incus/disks/" + w.id + ".img"
                : "/var/lib/incus/storage-pools/" + w.id;
            },
          ),
        ).rejects.toThrow("cleanup incomplete");
    }
});

test("a receipt keeps every guest address, since binding recomputes the identity from it", () => {
  for (const topology of Object.keys(topologies) as Topology[]) {
    const ips = Object.fromEntries(members({ ...w, topology }).map((g, i) => [g, "10.241.10." + (11 + i)]));
    expect(JSON.parse(serialize({ ips }))).toEqual({ ips });
  }
});

test("every topology and slot has its own subnet inside 10.241.0.0/16", () => {
  const all = (Object.keys(topologies) as Topology[]).flatMap((t) => Array.from({ length: 10 }, (_, i) => subnet(t, i)));
  expect(new Set(all).size).toBe(all.length);
  for (const cidr of all) expect(cidr).toMatch(/^10\.241\.[1-9]\d\.1\/24$/);
  for (const slot of [-1, 10, 1.5]) expect(() => subnet("deploy", slot)).toThrow("slot");
});

test("the recipe is deterministic and changes with every baked input", () => {
  const base = {
    topology: "deploy" as Topology,
    image_fingerprint: "e".repeat(64),
    station: { commit: "c".repeat(40), sha256: "d".repeat(64) },
    cidr: subnet("deploy"),
  };
  const key = recipe(base, spec(base), "source");
  expect(key).toMatch(/^[0-9a-f]{64}$/);
  expect(recipe({ ...base }, spec(base), "source")).toBe(key);
  const others = [
    recipe({ ...base, topology: "transfer-dev" }, spec(base), "source"),
    recipe(base, { ...spec(base), poolGiB: 99 }, "source"),
    recipe({ ...base, image_fingerprint: "f".repeat(64) }, spec(base), "source"),
    recipe({ ...base, station: { ...base.station, sha256: "a".repeat(64) } }, spec(base), "source"),
    recipe({ ...base, cidr: subnet("deploy", 1) }, spec(base), "source"),
    recipe(base, spec(base), "changed"),
  ];
  expect(new Set([key, ...others]).size).toBe(others.length + 1);
  expect(() => recipe({ ...base, cidr: undefined }, spec(base), "source")).toThrow("subnet");

  const dir = mkdtempSync(tmpdir() + "/recipe-");
  try {
    mkdirSync(dir + "/a/b", { recursive: true });
    writeFileSync(dir + "/a/one", "1");
    const first = digestFiles(["a/**"], dir);
    expect(digestFiles(["a/**"], dir)).toBe(first);
    writeFileSync(dir + "/a/b/two", "2");
    const second = digestFiles(["a/**"], dir);
    writeFileSync(dir + "/a/one", "2");
    expect(new Set([first, second, digestFiles(["a/**"], dir)]).size).toBe(3);
    expect(() => digestFiles(["missing/**"], dir)).toThrow("missing");
  } finally {
    rmSync(dir, { recursive: true });
  }
  // Every real input must resolve, or a rename would silently freeze old worlds.
  expect(digestFiles(inputs)).toMatch(/^[0-9a-f]{64}$/);
});

const goldenWorld = { ...w, topology: "deploy", pool: "shared", slot: 0, golden: "b".repeat(64) } as World;
function template(world: World, bakedAt: string, created = bakedAt): Inventory {
  const base = templateName(world);
  const config = { "user.proof-golden": world.golden! };
  return {
    instances: members(world).map((g) => ({
      name: base + "-" + g,
      created_at: created,
      config: g === "gateway" && bakedAt ? { ...config, "user.proof-golden-baked": bakedAt } : config,
    })),
    volumes: allVolumes(world).map((v) => ({ name: `${base}-${v.node}-${v.path}`, created_at: created, config })),
  } as Inventory;
}

test("only a complete, current and recent golden world is cloned", () => {
  const now = Date.parse("2026-01-10T00:00:00Z");
  const good = template(goldenWorld, "2026-01-09T00:00:00Z");
  expect(complete(goldenWorld, good, now)).toBe(true);
  expect(complete({ ...goldenWorld, golden: "c".repeat(64) }, good, now)).toBe(false);
  expect(complete(goldenWorld, template(goldenWorld, "", "2026-01-09T00:00:00Z"), now)).toBe(false);
  expect(complete(goldenWorld, template(goldenWorld, "2026-01-01T00:00:00Z"), now)).toBe(false);
  for (const kind of ["instances", "volumes"] as const)
    for (let i = 0; i < good[kind].length; i++) {
      expect(complete(goldenWorld, { ...good, [kind]: good[kind].toSpliced(i, 1) }, now)).toBe(false);
      // The name holds only part of the key, so the full tag decides.
      const other = { ...good[kind][i], config: { ...good[kind][i].config, "user.proof-golden": "b".repeat(63) + "c" } };
      expect(complete(goldenWorld, { ...good, [kind]: good[kind].with(i, other) }, now)).toBe(false);
    }
});

test("a template keeps its own Station pin and only its own slot offers one", () => {
  const pin = (c: string) => ({ commit: c.repeat(40), sha256: c.repeat(64) });
  const found: Inventory = { instances: [], volumes: [] };
  for (const [key, slot, day, c] of [["1", 0, "08", "a"], ["2", 0, "09", "b"], ["3", 1, "09", "c"]] as const) {
    const set = template({ ...goldenWorld, golden: key.repeat(64), slot } as World, `2026-01-${day}T00:00:00Z`);
    set.instances[0].config["user.proof-golden-station"] = pin(c).commit + ":" + pin(c).sha256;
    found.instances.push(...set.instances);
  }
  expect(stations(goldenWorld, found)).toEqual([pin("b"), pin("a")]);
  expect(stations({ ...goldenWorld, topology: "transfer-dev" }, found)).toEqual([]);
});

test("prune removes superseded, expired and abandoned templates but never a current or running bake", () => {
  const now = Date.parse("2026-01-10T00:00:00Z");
  const world = (golden: string, slot = 0) => ({ ...goldenWorld, golden: golden.repeat(64), slot }) as World;
  const sets = {
    current: template(world("1"), "2026-01-09T00:00:00Z"),
    superseded: template(world("2"), "2026-01-08T00:00:00Z"),
    otherSlot: template(world("3", 1), "2026-01-08T00:00:00Z"),
    expired: template(world("4", 2), "2026-01-01T00:00:00Z"),
    baking: template(world("5"), "", "2026-01-09T23:50:00Z"),
    abandoned: template(world("6"), "", "2026-01-09T12:00:00Z"),
  };
  const foreign = { name: "golden-deploy-0-" + "7".repeat(12) + "-gateway", config: {} };
  const found = {
    instances: [...Object.values(sets).flatMap((s) => s.instances), foreign],
    volumes: Object.values(sets).flatMap((s) => s.volumes),
  };
  const removed = stale(found, now);
  expect(removed.map((s) => s.base).toSorted()).toEqual(["2", "4", "6"].map((k) => templateName(world(k, k === "4" ? 2 : 0))).toSorted());
  for (const set of removed) {
    expect(set.instances).toHaveLength(members(goldenWorld).length);
    expect(set.volumes).toHaveLength(allVolumes(goldenWorld).length);
  }
});

test("a lane always tears down, resets between proofs and fails closed", async () => {
  const run = async (fail?: string) => {
    const calls: string[] = [];
    const lane = await runLane("firewall", lanes.firewall, async (phase) => {
      calls.push(phase);
      if (phase === fail) throw Error("synthetic");
      return true;
    });
    return { calls, ok: lane.ok };
  };
  const all = [
    "up",
    "test firewall-rule/create",
    "bind firewall-rule/create",
    "reset",
    "test firewall-rule/destroy",
    "bind firewall-rule/destroy",
    "down",
  ];
  expect(await run()).toEqual({ calls: all, ok: true });
  expect(await run("up")).toEqual({ calls: ["up", "down"], ok: false });
  expect(await run(all[1])).toEqual({ calls: [...all.slice(0, 3), "down"], ok: false });
  expect(await run("reset")).toEqual({ calls: [...all.slice(0, 4), "down"], ok: false });
  expect(await run("down")).toEqual({ calls: all, ok: false });
});

test("the orchestrator covers every live proof and reports only its own leaks", () => {
  const files = Object.values(lanes).flatMap((proofs) => proofs.map((p) => `proofs/${p.test}.test.ts`));
  const live = [...new Bun.Glob("proofs/*/*.test.ts").scanSync()].filter((f) => !f.startsWith("proofs/offline/"));
  expect(files.toSorted()).toEqual(live.toSorted());
  for (const [topology, proofs] of Object.entries(lanes))
    for (const { test: file, chart } of proofs) {
      expect(readFileSync(`proofs/${file}.test.ts`, "utf8")).toContain(`record("${topology}", "${chart}"`);
      expect(existsSync(`docs/flows/${chart}.mmd`)).toBe(true);
    }
  expect(parseRun([]).names).toEqual(Object.keys(lanes) as Topology[]);
  expect(parseRun(["deploy", "--slot", "2", "--out", "/x"])).toEqual({ names: ["deploy"], slot: "2", out: "/x" });
  for (const bad of [["nope"], ["deploy", "deploy"], ["--slot", "10"], ["--out"]]) expect(() => parseRun(bad)).toThrow();
  const inventory = () => JSON.stringify([{ name: w.id + "-gateway" }, { name: "opffffffffffff" }]);
  expect(leaks([w.id], inventory, () => "")).toHaveLength(3);
  const kept = (...args: string[]) =>
    JSON.stringify(
      args[1].includes("volumes/custom")
        ? [{ name: w.id + "-app-a-instance-pool" }]
        : args[1].includes("storage-pools") ? [{ name: "golden-deploy-0" }, { name: "default" }] : [],
    );
  expect(leaks([w.id], kept, () => "")).toEqual([w.id + "-app-a-instance-pool"]);
  expect(leaks([w.id], () => "[]", () => `-A FORWARD -i ${w.id} -j ACCEPT`)).toHaveLength(2);
  expect(leaks([], inventory, () => "")).toEqual([]);
});

test("incremental candidate builds are opt-in and keep sccache for dependencies", () => {
  expect(buildEnv("c", {})).toEqual({ CARGO_INCREMENTAL: "0", ORBIT_HUB_BUILD_COMMIT: "c" });
  expect(buildEnv("c", { ORBIT_PROOF_INCREMENTAL: "1" })).toMatchObject({
    CARGO_INCREMENTAL: "1",
    SCCACHE_ALLOW_INCREMENTAL: "1",
  });
});

test("both admissions precede waits and a sibling settles before failed setup returns", async () => {
  const ids = apps.map(() => crypto.randomUUID());
  for (const failure of ["admission", "operation", "duplicate", "none"]) {
    const calls: string[] = [];
    const gate = Promise.withResolvers<void>();
    const result = enroll(
      { ...w, topology: "transfer-dev" },
      (_, node) => {
        calls.push("admit " + node);
        if (node === "app-b" && failure === "admission") throw Error("refused");
        return node === "app-a" || failure === "duplicate" ? ids[0] : ids[1];
      },
      async (_, id, remaining) => {
        const node = apps[ids.indexOf(id)];
        calls.push("wait " + node);
        expect(remaining).toBeGreaterThan(0);
        expect(remaining).toBeLessThanOrEqual(1200000);
        if (node === "app-a") await gate.promise;
        calls.push("done " + node);
        const failed = node === "app-b" && failure === "operation";
        return { node, kind: "node.add", status: failed ? "failed" : "succeeded", error: "token=synthetic" };
      },
    ).catch(diagnostic).finally(() => calls.push("teardown"));
    const both = failure === "operation" || failure === "none";
    const started = ["admit app-a", "admit app-b", "wait app-a"];
    if (both) started.push("wait app-b", "done app-b");
    // Let an early rejection reach teardown if setup failed to drain its sibling.
    await new Promise<void>((done) => setImmediate(done));
    expect(calls).toEqual(started);
    gate.resolve();
    const error = await result;
    expect(calls).toEqual([...started, "done app-a", "teardown"]);
    if (failure === "none") expect(error).toBeUndefined();
    else {
      expect(error).toContain(
        failure === "admission" ? "refused" : failure === "duplicate" ? "invalid enrollment ID" : ids[1],
      );
      expect(error).not.toContain("synthetic");
    }
  }
});
