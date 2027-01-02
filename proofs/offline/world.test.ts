import "./env";
import { builtCandidates, hash, testStamp, verifiedBuild } from "../lib/candidates";
import { withAgentPaused } from "../lib/traffic";
import { test, expect } from "bun:test";
import { statSync, readFileSync, readdirSync, existsSync, mkdirSync, mkdtempSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { parse } from "../world";
import { members, readWorld, command, volumePool, type World } from "../lib/incus";
import { bus, busUsable, verifyProcess, disks, down, enroll, losetup, manage, runnerForwarding, warm } from "../lib/world";

import { diagnostic, serialize } from "../lib/diagnostics";
import { natsServer, pinnedNats, runtimeNats } from "../lib/nats";
import { apps, spec, subnet, topologies, worlds, type Topology } from "../lib/topology";
import { allVolumes, createPool, idsMapped, nestedSetting, volumeConfig } from "../lib/apps";
import { checkHost, complete, digestFiles, inputs, publish, recipe, stale, connServers, superseded, templateName, type Inventory } from "../lib/golden";
import { catalog, everyProof, leaks, parse as parseRun, runLane, shard, SLOTS, spread, type Lane, type Selection } from "../run";
import { buildEnv } from "../build";
const w = { id: "op0123456789ab", topology: "control" } as World;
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
  expect(parse(["up", "--topology", "app", "--slot", "3"]).slot).toBe(3);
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
    ["down", "--topology", "control"],
    ["up", "--topology", "control", "--topology", "app"],
    ["up", "--state"],
    ["up", "--x", "a"],
    ["reset", "--state", "--bad"],
    ["down", "a"],
    ["up", "--topology", "app", "--slot", "10"],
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
    const plain = { ...w, topology: "app" };
    writeFileSync(path, JSON.stringify(plain));
    expect(readWorld(path)).toEqual(plain as World);
    await expect(manage("reset", path)).rejects.toThrow("incomplete");
    writeFileSync(path, JSON.stringify({ ...plain, project: "elsewhere" }));
    expect(() => readWorld(path)).toThrow("ORBIT_PROOF_PROJECT");
    writeFileSync(path, '{"id":"default"}');
    expect(() => readWorld(path)).toThrow();
  } finally {
    rmSync(dir, { recursive: true });
  }
});

const nestedWorlds = (Object.keys(topologies) as Topology[]).filter((t) => spec({ topology: t }).pools);

// What the daemon says about a guest that is up.
const upState = (address: string) => JSON.stringify({ processes: 9, network: { eth0: { addresses: [{ address }] } } });
const addressed = (world: World) => ({ ...world, ips: Object.fromEntries(members(world).map((g) => [g, "at-" + g])) }) as World;
const answer = (path: string) => upState("at-" + path.split("/")[3].slice(w.id.length + 1));

test("guests and their volumes stop, snapshot or restore, and start as one paired state", async () => {
  for (const topology of nestedWorlds)
    for (const kept of [{}, { pool: "shared", slot: 0, cidr: subnet(topology) }])
      for (const restore of [false, true]) {
        const world = addressed({ ...w, topology, ...kept } as World);
        const names = members(world).map((g) => w.id + "-" + g);
        // The machine is off, so it is only snapshotted and restored.
        const booted = names.filter((n) => !n.endsWith("-machine"));
        const disk = allVolumes(world).map((v) => v.volume);
        expect(booted.length).toBe(names.length - (topology === "control" ? 1 : 0));
        expect(disk.length).toBeGreaterThan(0);
        const phases: Record<string, string[]> = { get: [], stop: [], snapshot: [], start: [] };
        const order: string[] = [];
        let busy = "";
        const asked: string[] = [];
        await disks(world, restore, async (...args) => {
          if (args[0] === "query") {
            const name = args[1].split("/")[3];
            expect(phases.start).toContain("start " + name);
            asked.push(name);
            return answer(args[1]);
          }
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
        expect(phases.stop).toEqual(booted.map((n) => `stop ${n} ` + (restore ? "--force" : "--timeout 60")));
        expect(phases.snapshot).toEqual([
          ...names.map((n) => `snapshot ${verb} ${n} enrolled`),
          ...disk.map((v) => `storage volume snapshot ${verb} ${volumePool(world)} ${v} enrolled`),
        ]);
        expect(phases.start).toEqual(booted.map((n) => "start " + n));
        // Nothing talks to a guest before the daemon has seen it awake.
        expect(asked.toSorted()).toEqual(booted.toSorted());
      }
});

test("a clone is snapshotted before its first start", async () => {
  const verbs: string[] = [];
  await disks(addressed(w), false, async (...args) => (verbs.push(args[0]), args[0] === "query" ? answer(args[1]) : w.id), false);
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
  const mounts = (options: string) => () => `/ rw,relatime\n/var/lib/incus/storage-pools/${w.id} rw,relatime,${options}space_cache=v2`;
  expect(volumeConfig(world, mounts(""))).toEqual({ "security.shifted": "true", "user.proof": w.id });
  // Inside a container the pool can be an idmapped mount already, and the kernel maps none twice.
  expect(volumeConfig(world, mounts("idmapped,"))).toEqual({ "security.shifted": "false", "user.proof": w.id });
  expect(volumeConfig({ ...world, id: "op9876543210ab" }, mounts("idmapped,"))["security.shifted"]).toBe("true");
  expect(volumePool(world)).toBe(w.id);
  expect(volumePool({ ...world, slot: 2, cidr: subnet("transfer-prod", 2) })).toBe("golden-transfer-prod-2");
  expect(allVolumes(world).map((v) => v.volume)).toEqual([
    w.id + "-app-a-release-pool",
    w.id + "-app-b-release-pool",
    w.id + "-app-dev-instance-pool",
  ]);
});

test("a Node needs the ids of a nested fleet, not those of a single container", () => {
  const checked = (map: string) => Bun.spawnSync(["bash", "-eu", "-c", idsMapped("/dev/stdin")], { stdin: Buffer.from(map) }).success;
  expect(["0 1000000 1000000000", "0 1000000 10000000", "0 1000000 1000000"].map(checked)).toEqual([true, true, true]);
  expect(["0 1000000 65536", "0 1000000 999999", "1 1000000 1000000000", ""].map(checked)).toEqual([false, false, false, false]);
});

test("partial cleanup requires ownership, attempts remaining resources and reports failure", async () => {
  const owned = { name: w.id, config: { "user.proof": w.id } };
  const calls: string[][] = [];
  const [volume] = allVolumes(w).map((v) => v.volume);
  async function run(...args: string[]) {
    // What the client prints on an idle host.
    if (args[1]?.startsWith("/1.0/operations")) return "";
    if (args[0] === "query")
      return JSON.stringify([
        owned,
        { ...owned, name: w.id + "-gateway" },
        { ...owned, name: volume },
        { name: w.id + "-allowed", config: {} },
        { ...owned, name: "unrelated" },
      ]);
    calls.push(args);
    if (args[0] === "delete") throw Error("busy");
    return "";
  }
  await expect(down(w, run, () => "")).rejects.toThrow("incomplete");
  // Both attempts go past the guest that stays.
  expect(calls).toHaveLength(8);
  for (const attempt of [calls.slice(0, 4), calls.slice(4)]) {
    expect(attempt[0]).toEqual(["delete", w.id + "-gateway", "--force"]);
    expect(attempt.slice(1).toSorted()).toEqual([
      ["network", "delete", w.id],
      ["storage", "delete", w.id],
      ["storage", "volume", "delete", w.id, volume],
    ]);
  }
});

test("teardown waits for what an interrupted client left running in Incus", async () => {
  const guest = w.id + "-gateway";
  const task = (id: string) => ({ class: "task", resources: { instances: ["/1.0/instances/" + id] } });
  // The clone still runs, then its start, and other work never matters.
  const others = [task(guest.replace(w.id, "opffffffffffff")), { ...task(guest), class: "websocket" }];
  const answers = [{ running: [task(guest), ...others] }, { pending: [task(guest)] }, { running: others, success: [task(guest)] }];
  const calls: string[] = [];
  await down(
    w,
    async (...args) => {
      if (args[1]?.startsWith("/1.0/operations")) return JSON.stringify(answers.shift());
      if (args[0] === "query")
        return JSON.stringify(args[1].startsWith("/1.0/instances") ? [{ name: guest, config: { "user.proof": w.id } }] : []);
      expect(answers).toEqual([]);
      calls.push(args.join(" "));
      return "";
    },
    () => "",
  );
  expect(calls).toEqual([`delete ${guest} --force`]);
});

test("runner forwarding is scoped to the new bridge and unwinds a partial up", async () => {
  const changes: string[][] = [];
  let policy = "-P FORWARD ACCEPT";
  const run = (args: string[]) => {
    // Looking for leaked loops and mounts needs no root.
    if (args[0].endsWith("losetup") || args[0] === "findmnt") return "";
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
  expect(calls).toEqual([...guests.map(() => "config"), ...allVolumes(w).map(() => "storage")]);
});

function stageCandidates(dir: string) {
  const build_sha = command(["git", "rev-parse", "HEAD"]);
  const hub = "#!/bin/sh\necho orbit-hub " + build_sha + "\n";
  writeFileSync(dir + "/orbit-hub", hub, { mode: 0o755 });
  writeFileSync(dir + "/orbit-agent", "candidate agent", { mode: 0o755 });
  writeFileSync(dir + "/orbit-dns", "candidate resolver", { mode: 0o755 });
  writeFileSync(dir + "/orbit-bus", "candidate bus", { mode: 0o755 });
  const output = (name: string) =>
    JSON.stringify({ reason: "compiler-artifact", executable: dir + "/" + name });
  const commit = testStamp(build_sha);
  writeFileSync(dir + "/orbit-hub-b", hub.replace(build_sha, commit), { mode: 0o755 });
  const release = { commit, sha256: hash(dir + "/orbit-hub-b") };
  const candidates = builtCandidates(dir, ["orbit-hub", "orbit-agent", "orbit-dns", "orbit-bus"].map(output).join("\n"));
  writeFileSync(dir + "/proof-build.json", JSON.stringify({ build_sha, candidates, release }));
  return { build_sha, candidates, release, hubOnly: output("orbit-hub") };
}

function up(dir: string, incus: string, settings: Record<string, string> = {}, topology = "control") {
  writeFileSync(dir + "/incus", "#!/bin/sh\n" + incus, { mode: 0o755 });
  writeFileSync(dir + "/nats-server", `#!/bin/sh\necho "nats-server: v${pinnedNats()}"\n`, { mode: 0o755 });
  return Bun.spawnSync(
    [process.execPath, "proofs/world.ts", "up", "--topology", topology, "--state", dir + "/state"],
    {
      env: {
        PATH: dir + ":" + process.env.PATH,
        WORLD_BIN: dir,
        WORLD_IMAGE_FINGERPRINT: "e".repeat(64),
        WORLD_MACHINE_FINGERPRINT: "f".repeat(64),
        WORLD_RUNNER_FORWARDING: "0",
        WORLD_RECEIPT: dir + "/receipt",
        ORBIT_TEST_NATS_SERVER: dir + "/nats-server",
        ...settings,
      },
      timeout: 4000,
    },
  );
}

test("up rejects an Agent replaced before provisioning even when Hub reports HEAD", () => {
  const dir = mkdtempSync(tmpdir() + "/proof-");
  try {
    const { build_sha, candidates, release, hubOnly } = stageCandidates(dir);
    expect(() => builtCandidates(dir, hubOnly)).toThrow("missing build output for orbit-agent");
    const manifest = dir + "/proof-build.json";
    writeFileSync(manifest, JSON.stringify({ build_sha: "0".repeat(40), candidates }));
    expect(() => verifiedBuild(dir)).toThrow("not for HEAD");
    writeFileSync(manifest, JSON.stringify({ build_sha, candidates, release }));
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

test("a world takes the pinned nats-server only: the named one, the runtime's, then PATH's", () => {
  const pinned = pinnedNats();
  expect(pinned).toMatch(/^\d+\.\d+\.\d+$/);
  expect(() => pinnedNats("pub const OTHER: u8 = 1;")).toThrow("pins no nats-server");
  const asked: string[][] = [];
  const pick = (named: string | undefined, runtime: boolean, path: string | null, version = "nats-server: v" + pinned) =>
    natsServer({ ORBIT_TEST_NATS_SERVER: named }, (file) => runtime && file === runtimeNats, () => path, (args) => (asked.push(args), version));
  expect(pick("/named", true, "/path")).toBe("/named");
  expect(pick(undefined, true, "/path")).toBe(runtimeNats);
  expect(pick("", false, "/path")).toBe("/path");
  expect(asked).toEqual([["/named", "-v"], [runtimeNats, "-v"], ["/path", "-v"]]);
  expect(() => pick(undefined, false, null)).toThrow("no nats-server found");
  // An older one is refused by name and version, wherever it was found, and never replaced by the next.
  for (const [named, runtime] of [["/named", true], [undefined, true], [undefined, false]] as const)
    for (const version of ["nats-server: v2.14.10", `nats-server: v${pinned}-beta.1`, ""])
      expect(() => pick(named, runtime, "/path", version)).toThrow(`Orbit pins nats-server ${pinned}`);
});

test("up refuses another nats-server before it makes anything", () => {
  const dir = mkdtempSync(tmpdir() + "/proof-");
  try {
    stageCandidates(dir);
    writeFileSync(dir + "/old-nats", "#!/bin/sh\necho 'nats-server: v2.14.10'\n", { mode: 0o755 });
    const result = up(dir, 'touch "$WORLD_BIN/contacted"\nexit 1\n', { ORBIT_TEST_NATS_SERVER: dir + "/old-nats" });
    expect(result.exitCode).not.toBe(0);
    expect(result.stderr.toString()).toContain('old-nats is "nats-server: v2.14.10"');
    expect([existsSync(dir + "/state"), existsSync(dir + "/contacted")]).toEqual([false, false]);
  } finally {
    rmSync(dir, { recursive: true });
  }
});

test("APT exit 100 fails up and leaves only sanitized setup evidence for upload", () => {
  const dir = mkdtempSync(tmpdir() + "/proof-");
  try {
    const { build_sha } = stageCandidates(dir);
    // The world's own pool needs room on the host, which this test must not depend on.
    writeFileSync(dir + "/df", "#!/bin/sh\necho Avail\necho 1099511627776\n", { mode: 0o755 });
    const result = up(
      dir,
      `
if test "$1" = query; then
  guest=$(expr "$2" : '/1.0/instances/op[0-9a-f]*-\\(.*\\)/state?project=default$') || exit 9
  if test -e "$WORLD_BIN/asked-$guest"; then touch "$WORLD_BIN/awake-$guest"; processes=9; else processes=-1; fi
  touch "$WORLD_BIN/asked-$guest"
  addresses=$(for n in 11 12 13 14 15 16; do printf '{"address":"10.1.2.%s"},' $n; done)
  echo "{\\"processes\\":$processes,\\"network\\":{\\"eth0\\":{\\"addresses\\":[\${addresses%,}]}}}"
  exit 0
fi
test "$1 $2" = "--project default" || exit 9
shift 2
if test "$1" = exec && ! test -e "$WORLD_BIN/awake-\${2#op????????????-}"; then touch "$WORLD_BIN/early"; fi
case "$*" in
  "init "*) echo "$*" >>"$WORLD_BIN/inits" ;;
  "network get "*) echo 10.1.2.1/24 ;;
  "config get "*'-machine volatile.base_image') echo "$WORLD_MACHINE_FINGERPRINT" ;;
  "config get "*' volatile.base_image') echo "$WORLD_IMAGE_FINGERPRINT" ;;
  "exec "*' apt-get '*' APT::Update::Error-Mode=any update')
    echo 'Failed to fetch http://synthetic:secret@example.invalid' >&2
    exit 100 ;;
esac`,
    );
    expect(result.exitCode).not.toBe(0);
    expect(result.stderr.toString()).toContain("gateway apt update failed (100)");
    expect(result.stderr.toString()).toContain("node-a apt update failed (100)");
    // Only the machine is virtual, and Incus takes each option of its disk as a flag of its own.
    const inits = readFileSync(dir + "/inits", "utf8").trim().split("\n");
    expect(inits).toHaveLength(guests.length);
    for (const init of inits)
      expect(init.includes(" --vm -d root,size=8GiB -d root,io.cache=unsafe ")).toBe(init.includes("proof-machine"));
    expect(inits.filter((init) => /--vm|io\.cache/.test(init))).toHaveLength(1);
    // A command sent to a machine whose agent is not up yet can crash the Incus daemon.
    expect(existsSync(dir + "/awake-machine")).toBe(true);
    expect(existsSync(dir + "/early")).toBe(false);
    expect(result.stderr.toString()).not.toContain("synthetic:secret");
    const receipt = JSON.parse(readFileSync(dir + "/receipt", "utf8"));
    expect(receipt.build_sha).toBe(build_sha);
    expect(receipt.passed).toBe(false);
    expect(receipt.error).toContain("Failed to fetch");
    expect(receipt.error).not.toContain("synthetic:secret");
    expect(statSync(dir + "/state").mode & 0o777).toBe(0o600);
    expect(readWorld(dir + "/state").attestation_digest).toBeUndefined();
  } finally {
    if (existsSync(dir + "/state")) rmSync(nestedSetting(readWorld(dir + "/state")), { force: true });
    rmSync(dir, { recursive: true });
  }
});

// The setup runs for real here, over one folder: only what reaches the machine is replaced.
test("a world starts the message bus beside NATS, with its key only in a private file in memory", () => {
  const dir = mkdtempSync(tmpdir() + "/proof-");
  const secret = "synthetic-key";
  const inside = (text: string) => text.replace(/\/(etc|run|opt)\//g, `${dir}/$1/`);
  const sh = (source: string) =>
    Bun.spawnSync(["bash", "-eu", "-o", "pipefail", "-s"], {
      stdin: Buffer.from(inside(source)),
      env: { PATH: dir + "/bin:" + process.env.PATH, DIR: dir },
    });
  try {
    for (const path of ["bin", "etc/orbit", "etc/systemd/system", "run/orbit-bus", "opt/hub"]) mkdirSync(dir + "/" + path, { recursive: true });
    writeFileSync(dir + "/etc/orbit/hub.env", "ORBIT_DB=known\n", { mode: 0o600 });
    // It prints the key, and refuses while the database does not know the role. What it says then is a secret too.
    writeFileSync(
      dir + "/opt/hub/orbit-hub",
      `#!/bin/sh\n[ "$1 $ORBIT_DB" = "bus-config known" ] || exit 1\necho ${secret}\ntest -e "$DIR/migrated" || { echo ${secret} >&2; exit 1; }\n`,
      { mode: 0o755 },
    );
    // As systemd: what the unit runs first, then the server. Two units are up already.
    writeFileSync(
      dir + "/bin/systemctl",
      `#!/bin/sh\necho "$*" >>"$DIR/calls"\ncase "$1" in daemon-reload) exit 0 ;; esac\n$(sed -n 's/^ExecStartPre=+//p' "$DIR/etc/systemd/system/orbit-bus.service")\n`,
      { mode: 0o755 },
    );
    const early = sh(bus.start("/opt/hub"));
    expect(early.exitCode).not.toBe(0);
    expect(early.stderr.toString()).toBe("orbit-hub bus-config failed (exit 1)\n");
    expect(readdirSync(dir + "/run/orbit-bus")).toEqual([]);
    writeFileSync(dir + "/migrated", "");
    const started = sh(bus.start("/opt/hub"));
    expect([started.exitCode, started.stdout.toString(), started.stderr.toString()]).toEqual([0, "", ""]);
    expect(readFileSync(dir + "/run/orbit-bus/bus.json", "utf8")).toBe(secret + "\n");
    expect(statSync(dir + "/run/orbit-bus/bus.json").mode & 0o777).toBe(0o600);
    expect(readFileSync(dir + "/calls", "utf8").trim().split("\n").slice(-2)).toEqual(["daemon-reload", "enable --now orbit-bus"]);
    const unit = readFileSync(dir + "/etc/systemd/system/orbit-bus.service", "utf8");
    expect(unit).not.toContain("{{");
    expect(unit).toContain(inside("\nExecStart=/opt/orbit-runtime/current/bin/orbit-bus\n"));
    expect(unit).toContain(inside("\nEnvironment=ORBIT_BUS_CONFIG=/run/orbit-bus/bus.json\n"));
    // Neither unit may start or stop with the other.
    expect(unit).not.toMatch(/^(Wants|Requires|BindsTo|PartOf)=.*(nats|orbit-hub)/m);
    for (const file of ["bus-config", "hub.env"]) expect(readFileSync(dir + "/etc/orbit/" + file, "utf8")).not.toContain(secret);
  } finally {
    rmSync(dir, { recursive: true });
  }
});

test("a world is ready on a usable message bus, whatever its Hub says of NATS", () => {
  const usable = { endpoints: ["quic://10.241.10.11:4470"], root: "synthetic root" };
  expect(busUsable({ bus: usable })).toBe(true);
  for (const bus of [null, undefined, {}, { ...usable, endpoints: [] }, { ...usable, root: null }]) expect(busUsable({ bus, nats_connected: true })).toBe(false);
});

test("sabotage stops the attested process and resumes it even if the probe throws", async () => {
  const child = Bun.spawn(["sleep", "20"]);
  try {
    const state = () => readFileSync("/proc/" + child.pid + "/status", "utf8").match(/^State:\s+(\w)/m)?.[1];
    // Use a disposable process for the Agent and stub only the PID lookup.
    const run = (_world: World, guest: string, script: string) => {
      expect(guest).toBe("node-a");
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
              { name: "golden-app-0-" + "a".repeat(12) + "-app-a-instance-pool", config: {} },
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
              if (!args[0].endsWith(leak)) return "";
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
  for (const slot of [-1, 10, 1.5]) expect(() => subnet("app", slot)).toThrow("slot");
});

test("the recipe is deterministic and changes with every baked input", () => {
  const base = {
    topology: "app" as Topology,
    image_fingerprint: "e".repeat(64),
    connServer: { commit: "c".repeat(40), sha256: "d".repeat(64) },
    cidr: subnet("app"),
  };
  const key = recipe(base, spec(base), "source");
  expect(key).toMatch(/^[0-9a-f]{64}$/);
  expect(recipe({ ...base }, spec(base), "source")).toBe(key);
  const others = [
    recipe({ ...base, topology: "transfer-dev" }, spec(base), "source"),
    recipe(base, { ...spec(base), poolGiB: 99 }, "source"),
    recipe({ ...base, image_fingerprint: "f".repeat(64) }, spec(base), "source"),
    recipe({ ...base, connServer: { ...base.connServer, sha256: "a".repeat(64) } }, spec(base), "source"),
    recipe({ ...base, cidr: subnet("app", 1) }, spec(base), "source"),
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

const goldenWorld = { ...w, topology: "app", pool: "shared", slot: 0, golden: "b".repeat(64) } as World;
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

test("a template keeps its own Conn Server pin and only its own slot offers one", () => {
  const pin = (c: string) => ({ commit: c.repeat(40), sha256: c.repeat(64) });
  const found: Inventory = { instances: [], volumes: [] };
  for (const [key, slot, day, c] of [["1", 0, "08", "a"], ["2", 0, "09", "b"], ["3", 1, "09", "c"]] as const) {
    const set = template({ ...goldenWorld, golden: key.repeat(64), slot } as World, `2026-01-${day}T00:00:00Z`);
    set.instances[0].config["user.proof-golden-conn-server"] = pin(c).commit + ":" + pin(c).sha256;
    found.instances.push(...set.instances);
  }
  expect(connServers(goldenWorld, found)).toEqual([pin("b"), pin("a")]);
  expect(connServers({ ...goldenWorld, topology: "transfer-dev" }, found)).toEqual([]);
});

test("a fallback Conn Server is for a world that must be baked and never replaces a template's own", () => {
  const pin = (c: string) => ({ commit: c.repeat(40), sha256: c.repeat(64) });
  const world = { ...goldenWorld, golden: undefined, image_fingerprint: "e".repeat(64), cidr: subnet("app") } as World;
  const own = { ...world, connServer: pin("a") };
  const found = template({ ...own, golden: recipe(own, spec(own)) } as World, new Date().toISOString());
  found.instances[0].config["user.proof-golden-conn-server"] = pin("a").commit + ":" + pin("a").sha256;
  const empty = { instances: [], volumes: [] };
  const env = (name: string, c: string) => ({ [name + "_COMMIT"]: pin(c).commit, [name + "_SHA256"]: pin(c).sha256 });
  const fallback = env("WORLD_CONN_SERVER_FALLBACK", "b");
  for (const [inventory, given, isWarm, connServer] of [
    [found, fallback, true, "a"],
    [empty, fallback, false, "b"],
    // A template of another recipe is no use, so its pin is not either.
    [{ ...found, volumes: [] }, fallback, false, "b"],
    [found, { ...fallback, ...env("WORLD_CONN_SERVER", "c") }, false, "c"],
    [found, env("WORLD_CONN_SERVER", "a"), true, "a"],
  ] as const) {
    const w = { ...world };
    expect(warm(w, inventory as Inventory, given)).toBe(isWarm);
    expect(w.connServer).toEqual(pin(connServer));
    expect(w.golden).toBe(recipe(w, spec(w)));
  }
  // A world without the Conn Server asks for none.
  const plain = { ...w, topology: "control", image_fingerprint: "e".repeat(64), cidr: subnet("control") } as World;
  expect(warm(plain, empty, {})).toBe(false);
  expect(plain.connServer).toBeUndefined();
});

test("prune removes superseded, expired, abandoned and retired templates but never a current or running bake", () => {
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
  const retired = structuredClone(template(world("8"), "2026-01-09T00:00:00Z"));
  for (const item of [...retired.instances, ...retired.volumes]) item.name = item.name.replace("golden-app-", "golden-retired-");
  const foreign = { name: "golden-app-0-" + "7".repeat(12) + "-gateway", config: {} };
  const found = {
    instances: [...Object.values(sets).flatMap((s) => s.instances), foreign, ...retired.instances],
    volumes: [...Object.values(sets).flatMap((s) => s.volumes), ...retired.volumes],
  };
  const removed = stale(found, now);
  expect(removed.map((s) => s.base).toSorted()).toEqual(
    [
      ...["2", "4", "6"].map((k) => templateName(world(k, k === "4" ? 2 : 0))),
      "golden-retired-0-" + "8".repeat(12),
    ].toSorted(),
  );
  for (const set of removed) {
    expect(set.instances).toHaveLength(members(goldenWorld).length);
    expect(set.volumes).toHaveLength(allVolumes(goldenWorld).length);
  }
});

test("a lane always tears down, resets between proofs and fails closed", async () => {
  const first: Lane = { name: "control-4", topology: "control", slot: 4, proofs: catalog.control.filter((p) => ["node/converge", "node/lifecycle"].includes(p.test)) };
  const run = async (fail?: string) => {
    const calls: string[] = [];
    const lane = await runLane(first, async (phase, args) => {
      calls.push(phase);
      if (phase === "up") expect(args).toEqual(["proofs/world.ts", "up", "--topology", "control", "--slot", "4"]);
      if (phase === fail) throw Error("synthetic");
      return true;
    });
    return { calls, ok: lane.ok };
  };
  const all = [
    "up",
    "test node/converge",
    "bind node/converge",
    "reset",
    "test node/lifecycle",
    "bind node/lifecycle",
    "down",
  ];
  expect(await run()).toEqual({ calls: all, ok: true });
  expect(await run("up")).toEqual({ calls: ["up", "down"], ok: false });
  expect(await run(all[1])).toEqual({ calls: [...all.slice(0, 3), "down"], ok: false });
  expect(await run("reset")).toEqual({ calls: [...all.slice(0, 4), "down"], ok: false });
  expect(await run("down")).toEqual({ calls: all, ok: false });
});

test("the orchestrator covers every live proof and reports only its own leaks", () => {
  const files = Object.values(catalog).flatMap((proofs) => proofs.map((p) => `proofs/${p.test}.test.ts`));
  const live = [...new Bun.Glob("proofs/*/*.test.ts").scanSync()].filter((f) => !f.startsWith("proofs/offline/"));
  expect(files.toSorted()).toEqual(live.toSorted());
  // A few families have no chart yet. The list of those is the one the charts' own check keeps.
  const uncharted = readFileSync("docs/flows/uncharted.txt", "utf8").split("\n");
  for (const [topology, proofs] of Object.entries(catalog))
    for (const { test: file, chart, covers = [], seconds } of proofs) {
      expect(readFileSync(`proofs/${file}.test.ts`, "utf8")).toContain(`record("${topology}", "${chart}"`);
      for (const name of [chart, ...covers])
        expect([name, existsSync(`docs/flows/${name}.mmd`) || uncharted.includes(name)]).toEqual([name, true]);
      expect(seconds).toBeGreaterThan(0);
    }
  const inventory = () => JSON.stringify([{ name: w.id + "-gateway" }, { name: "opffffffffffff" }]);
  expect(leaks([w.id], inventory, () => "")).toHaveLength(3);
  const kept = (...args: string[]) =>
    JSON.stringify(
      args[1].includes("volumes/custom")
        ? [{ name: w.id + "-app-a-instance-pool" }]
        : args[1].includes("storage-pools") ? [{ name: "golden-app-0" }, { name: "default" }] : [],
    );
  expect(leaks([w.id], kept, () => "")).toEqual([w.id + "-app-a-instance-pool"]);
  expect(leaks([w.id], () => "[]", () => `-A FORWARD -i ${w.id} -j ACCEPT`)).toHaveLength(2);
  expect(leaks([], inventory, () => "")).toEqual([]);
});

const picked = (...args: string[]) =>
  Object.values(parseRun(args).selected).flatMap((proofs) => proofs.map((p) => p.test));

test("a run selects proofs by topology, world and name", () => {
  const all = everyProof().map(({ proof }) => proof.test);
  const control = catalog.control.map((p) => p.test);
  expect(picked()).toEqual(all);
  expect(picked("--world", "all")).toEqual(all);
  expect(Object.keys(parseRun([]).selected)).toEqual(Object.keys(catalog));
  expect(parseRun(["app", "--slot", "2", "--out", "/x"])).toEqual({
    selected: { app: catalog.app },
    base: 2,
    slots: undefined,
    rustLive: false,
    out: "/x",
  });
  for (const name of ["a", "control"]) expect(picked("--world", name)).toEqual(control);
  expect(picked("control")).toEqual(control);
  // The three worlds share out every topology once.
  expect(Object.values(worlds).flat().toSorted()).toEqual(Object.keys(topologies).toSorted() as Topology[]);
  expect(["a", "b", "c"].flatMap((name) => picked("--world", name)).toSorted()).toEqual(all.toSorted());
  expect(picked("--only", "vpn/lifecycle")).toEqual(["vpn/lifecycle"]);
  expect(picked("--only", "transfer-,vpn").toSorted()).toEqual(["instance/transfer-dev", "instance/transfer-prod", "vpn/lifecycle"]);
  expect(picked("--world", "a", "--only", "node/")).toEqual(["node/converge", "node/add", "node/lifecycle"]);
  expect(() => parseRun(["--world", "b", "--only", "vpn"])).toThrow('no proof matches "vpn"');
  expect(() => parseRun(["--only", "vpn,nope"])).toThrow('no proof matches "nope"');
  for (const bad of [
    ["nope"],
    ["app", "app"],
    ["--slot", "10"],
    ["--slot", "1", "--slot", "2"],
    ["--world-slots", "0"],
    ["--world-slots", "11"],
    ["--world-slots", "two"],
    ["--slot", "8", "--world-slots", "3"],
    ["--out"],
    ["--world"],
    ["--world", "d"],
    ["--world", "constructor"],
    ["app", "--world", "a"],
    ["--only", "vpn,"],
    ["--shard", "0/2"],
    ["--shard", "3/2"],
    ["--shard", "1"],
    ["--shard", "1/99"],
  ])
    expect(() => parseRun(bad)).toThrow();
});

test("shards split the proofs deterministically, completely and evenly", () => {
  const all = everyProof();
  const names = (picks: typeof all) => picks.map(({ proof }) => proof.test);
  for (let total = 1; total <= all.length; total++) {
    const parts = Array.from({ length: total }, (_, i) => shard(all, i + 1, total));
    expect(parts.every((part) => part.length > 0)).toBe(true);
    // Every proof lands in exactly one shard, whatever order the lanes are written in.
    expect(parts.flatMap(names).toSorted()).toEqual(names(all).toSorted());
    expect(Array.from({ length: total }, (_, i) => names(shard(all.toReversed(), i + 1, total)).toSorted())).toEqual(
      parts.map((part) => names(part).toSorted()),
    );
  }
  // No half takes longer than the whole, and neither gets most of the work.
  const work = (part: typeof all) => part.reduce((sum, p) => sum + p.proof.seconds, 0);
  for (const half of [1, 2].map((i) => shard(all, i, 2))) {
    expect(longest(spread(select(half)))).toBeLessThanOrEqual(longest(spread(select(all))));
    expect(work(half)).toBeLessThan(work(all) * 0.7);
  }
  expect(picked("--world", "a", "--shard", "1/2").length + picked("--world", "a", "--shard", "2/2").length).toBe(catalog.control.length);
  expect(() => shard(all, 1, all.length + 1)).toThrow("shards");
});

const select = (picks: ReturnType<typeof everyProof>) => {
  const selected: Selection = {};
  for (const { topology, proof } of picks) (selected[topology] ??= []).push(proof);
  return selected;
};
const longest = (plan: ReturnType<typeof spread>) =>
  Math.max(...plan.map((lane) => lane.proofs.reduce((sum, p) => sum + p.seconds, 0)));

test("a topology's proofs fan out over slots that share nothing", () => {
  const selected = select(everyProof());
  for (const base of [0, 1, 4, 8, 9])
    for (const slots of [undefined, 1, 2, 3, 5, 10]) {
      const plan = spread(selected, base, slots);
      for (const topology of Object.keys(catalog) as Topology[]) {
        const mine = plan.filter((lane) => lane.topology === topology);
        const wanted = Math.min(slots ?? SLOTS[topology] ?? 1, catalog[topology].length, 10 - base);
        expect(mine.map((lane) => lane.slot)).toEqual(Array.from({ length: wanted }, (_, i) => base + i));
        // Every proof runs exactly once, the longest of a lane first.
        const tests = mine.flatMap((lane) => lane.proofs.map((p) => p.test));
        expect(tests.toSorted()).toEqual(catalog[topology].map((p) => p.test).toSorted());
        for (const { proofs } of mine) {
          expect(proofs.length).toBeGreaterThan(0);
          expect(proofs.map((p) => p.seconds)).toEqual(proofs.map((p) => p.seconds).toSorted((a, b) => b - a));
        }
      }
      // Names carry the state and log files. Subnets, templates and pools carry the worlds.
      const worlds = plan.map((lane) => {
        const cidr = subnet(lane.topology, lane.slot);
        const world = { ...w, topology: lane.topology, slot: lane.slot, cidr, golden: "a".repeat(64) } as World;
        return [lane.name, cidr, volumePool(world), templateName(world)];
      });
      for (const column of [0, 1, 2, 3]) expect(new Set(worlds.map((row) => row[column])).size).toBe(plan.length);
    }
});

test("slots shorten a run, and one slot keeps a topology's plain name", () => {
  const { selected } = parseRun(["--world", "a"]);
  const total = (slots: number) => longest(spread(selected, 0, slots));
  expect(total(2)).toBeLessThan(total(1) * 0.65);
  expect(total(3)).toBeLessThan(total(2));
  expect(total(3)).toBeGreaterThanOrEqual(Math.max(...catalog.control.map((p) => p.seconds)));
  expect(spread(selected, 2, 1)).toMatchObject([{ name: "control", topology: "control", slot: 2 }]);
  expect(spread(selected, 2, 2).map((lane) => lane.name)).toEqual(["control-2", "control-3"]);
  // A topology with one proof keeps its plain name however many slots there are.
  const lone = catalog["transfer-dev"];
  expect(spread({ "transfer-dev": lone }, 0, 3)).toEqual([{ name: "transfer-dev", topology: "transfer-dev", slot: 0, proofs: lone }]);
});

test("a run takes its slots from the command line and keeps shards whole", () => {
  expect(parseRun(["--world", "a", "--slot", "3", "--world-slots", "7"])).toMatchObject({ base: 3, slots: 7 });
  expect(() => parseRun(["--slot", "9", "--world-slots", "2"])).toThrow("leaves 1 slots");
  // One machine may run its shard on other slots than the next, but both agree on what is in it.
  const parts = [1, 2].map((i) => parseRun(["--world", "a", "--shard", i + "/2", "--world-slots", String(i)]));
  const tests = parts.map(({ selected, base, slots }) =>
    spread(selected, base, slots).flatMap((lane) => lane.proofs.map((p) => p.test)),
  );
  expect(tests.flat().toSorted()).toEqual(catalog.control.map((p) => p.test).toSorted());
  expect(tests.map((part) => part.toSorted())).toEqual([1, 2].map((i) => picked("--world", "a", "--shard", i + "/2").toSorted()));
  for (const { selected, base, slots } of parts) expect(spread(selected, base, slots).length).toBeLessThanOrEqual(slots!);
});

test("a slot's Btrfs pool is made once, kept without write barriers and never taken from anyone else", () => {
  const world = { ...goldenWorld, topology: "control", slot: 3, cidr: subnet("control", 3) } as World;
  const made = (pools: object[], free = 100) => {
    const calls: string[][] = [];
    createPool(world, (...args) => (calls.push(args), args[0] === "query" ? JSON.stringify(pools) : ""), () => `Avail\n${free * 2 ** 30}`);
    return calls.slice(1);
  };
  const options = "btrfs.mount_options=user_subvol_rm_allowed,nobarrier";
  expect(made([])).toEqual([["storage", "create", "golden-control-3", "btrfs", "size=48GiB", options, "user.proof-golden=pool"]]);
  const mine = { name: "golden-control-3", driver: "btrfs", config: { "user.proof-golden": "pool" } };
  expect(made([mine])).toEqual([["storage", "set", "golden-control-3", options]]);
  for (const other of [{ ...mine, driver: "zfs" }, { ...mine, config: {} }]) expect(() => made([other])).toThrow("not a proof pool");
  expect(() => made([], 49)).toThrow("need 50 GiB");
});

test("golden worlds never land in the host's default project", () => {
  expect(() => checkHost(true, "default", "pool")).toThrow("ORBIT_PROOF_PROJECT");
  expect(() => checkHost(true, "orbit-proofs", undefined)).toThrow("ORBIT_PROOF_POOL");
  checkHost(true, "orbit-proofs", "pool");
  checkHost(false, "default", undefined);
  // The command refuses before it writes a state file or talks to Incus.
  const dir = mkdtempSync(tmpdir() + "/proof-");
  try {
    stageCandidates(dir);
    const result = up(dir, 'touch "$WORLD_BIN/contacted"\nexit 1\n', { ORBIT_PROOF_GOLDEN: "1", ORBIT_PROOF_POOL: "pool" });
    expect(result.exitCode).not.toBe(0);
    expect(result.stderr.toString()).toContain("set ORBIT_PROOF_PROJECT");
    expect(existsSync(dir + "/state")).toBe(false);
    expect(existsSync(dir + "/contacted")).toBe(false);
  } finally {
    rmSync(dir, { recursive: true });
  }
});

test("pruning refuses the default project whatever else is set, and needs no pool", () => {
  const dir = mkdtempSync(tmpdir() + "/proof-");
  try {
    writeFileSync(dir + "/incus", '#!/bin/sh\necho "$*" >>"$CALLS"\necho "[]"\n', { mode: 0o755 });
    const prune = (settings: Record<string, string>) =>
      Bun.spawnSync([process.execPath, "proofs/world.ts", "prune-golden"], {
        env: { PATH: dir + ":" + process.env.PATH, CALLS: dir + "/calls", ...settings },
        timeout: 4000,
      });
    const wrong: Record<string, string>[] = [
      {},
      { ORBIT_PROOF_PROJECT: "default" },
      { ORBIT_PROOF_GOLDEN: "1", ORBIT_PROOF_POOL: "pool" },
    ];
    for (const settings of wrong) {
      const refused = prune(settings);
      expect(refused.exitCode).not.toBe(0);
      expect(refused.stderr.toString()).toContain("set ORBIT_PROOF_PROJECT");
      expect(existsSync(dir + "/calls")).toBe(false);
    }
    const pruned = prune({ ORBIT_PROOF_PROJECT: "orbit-proofs" });
    expect(pruned.stderr.toString()).toBe("");
    expect(JSON.parse(pruned.stdout.toString())).toEqual({ removed: [] });
    expect(readFileSync(dir + "/calls", "utf8")).toContain("project=orbit-proofs");
  } finally {
    rmSync(dir, { recursive: true });
  }
});

test("teardown finds losetup without sbin on PATH", () => {
  const nowhere = () => null;
  expect(losetup(() => "/opt/bin/losetup", () => true)).toBe("/opt/bin/losetup");
  expect(losetup(nowhere, () => true)).toBe("/usr/sbin/losetup");
  expect(losetup(nowhere, (path) => path === "/sbin/losetup")).toBe("/sbin/losetup");
  expect(losetup(nowhere, () => false)).toBe("losetup");
});

test("a template is never out of reach of both teardown and pruning while it is published", async () => {
  const world = { ...goldenWorld, topology: "control", release: { commit: "a", sha256: "b" } } as World;
  const base = templateName(world);
  const none: Inventory = { instances: [], volumes: [] };
  const guest = w.id + "-node-a";
  // Follow one guest's name and tags through every call, and fail at each in turn.
  for (const fail of [undefined, "stop", "snapshot", "rename", "clear"]) {
    let name = guest;
    const tags: Record<string, string> = { "user.proof": w.id };
    const seen: string[] = [];
    const work = publish(
      world,
      async (...args) => {
        const step = args[0] === "config" && args.at(-1) === "user.proof=" ? "clear" : args[0];
        const mine = args.includes(guest) || args.includes(base + "-node-a");
        if (mine && step === fail) throw Error("synthetic " + step);
        if (mine) seen.push(step);
        if (mine && args[0] === "rename") name = args[2];
        if (mine && args[0] === "config" && args[1] === "set")
          for (const pair of args.slice(3)) tags[pair.slice(0, pair.indexOf("="))] = pair.slice(pair.indexOf("=") + 1);
        // Teardown looks for the world's own names and owner, pruning for golden ones.
        const down = name === guest && tags["user.proof"] === w.id;
        const prune = name.startsWith("golden-") && tags["user.proof-golden"] === world.golden;
        expect(down || prune).toBe(true);
        return "";
      },
      none,
    );
    if (fail) await expect(work).rejects.toThrow();
    else {
      await work;
      expect(seen.indexOf("rename")).toBeLessThan(seen.indexOf("clear"));
      expect(name).toBe(base + "-node-a");
      expect(tags["user.proof"]).toBe("");
    }
  }
});

test("a rename that only lost another world's bridge still publishes, and no other failure does", async () => {
  const world = { ...goldenWorld, topology: "control", release: { commit: "a", sha256: "b" } } as World;
  const lost = 'incus rename failed (1): Error: Failed to load network "default" in project "op00000000000a" for dnsmasq update: Network not found';
  const attempt = async (message: string, renamed: boolean) => {
    const cleared: string[] = [];
    await publish(
      world,
      async (...args) => {
        if (args[0] === "rename") throw Error(message);
        if (args[1] === "show" && !renamed) throw Error("Instance not found");
        if (args[0] === "config" && args.at(-1) === "user.proof=") cleared.push(args[2]);
        return "";
      },
      { instances: [], volumes: [] },
    );
    return cleared;
  };
  expect((await attempt(lost, true)).toSorted()).toEqual(members(world).map((g) => templateName(world) + "-" + g).toSorted());
  await expect(attempt(lost, false)).rejects.toThrow();
  await expect(attempt("incus rename failed (1): Error: Network not found", true)).rejects.toThrow();
});

test("publishing removes what it replaces in its own slot, and only after it is complete", async () => {
  const world = (golden: string, more: object = {}) => ({ ...goldenWorld, golden: golden.repeat(64), ...more }) as World;
  const day = "2026-01-08T00:00:00Z";
  const old = template(world("1"), day);
  const interrupted = template(world("2"), "", day);
  const kept = [template(world("3", { slot: 1 }), day), template(world("4", { topology: "transfer-dev" }), day)];
  const foreign = { name: "golden-app-0-" + "7".repeat(12) + "-gateway", config: {} };
  const found = {
    instances: [...[old, interrupted, ...kept].flatMap((s) => s.instances), foreign],
    volumes: [old, interrupted, ...kept].flatMap((s) => s.volumes.map((v) => ({ ...v, pool: "pool" }))),
  };
  const fresh = world("5");
  const gone = superseded(found, templateName(fresh));
  const names = (items: { name: string }[]) => items.map((i) => i.name).toSorted();
  expect(names(gone.instances)).toEqual(names([...old.instances, ...interrupted.instances]));
  expect(names(gone.volumes)).toEqual(names([...old.volumes, ...interrupted.volumes]));

  const calls: string[][] = [];
  await publish(fresh, async (...args) => (calls.push(args), ""), found);
  const marked = calls.findIndex((args) => args.some((a) => a.startsWith("user.proof-golden-baked=")));
  const deleted = calls.flatMap((args, i) => (args.includes("delete") ? [{ i, name: args.at(args[0] === "delete" ? 1 : -1)! }] : []));
  expect(deleted.map((d) => d.name).toSorted()).toEqual([...names(gone.instances), ...names(gone.volumes)].toSorted());
  expect(Math.min(...deleted.map((d) => d.i))).toBeGreaterThan(marked);
  // Baking the same recipe again replaces its own earlier attempt first.
  const again: string[][] = [];
  await publish(world("1"), async (...args) => (again.push(args), ""), found);
  expect(again[0][0]).toBe("delete");
  expect(again[0][1]).toStartWith(templateName(world("1")));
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
