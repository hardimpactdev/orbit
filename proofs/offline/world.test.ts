import { builtCandidates, verifiedBuild } from "../lib/candidates";
import { withAgentPaused } from "../lib/traffic";
import { test, expect } from "bun:test";
import { statSync, readFileSync, existsSync, mkdtempSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { parse } from "../world";
import { members, readWorld, command, type World } from "../lib/incus";
import { verifyProcess, disks, down, enroll, manage, runnerForwarding } from "../lib/world";

import { diagnostic } from "../lib/diagnostics";
import { apps, spec } from "../lib/topology";
import { volumes } from "../lib/apps";
const w = { id: "op0123456789ab", topology: "firewall" } as World;
const guests = members(w);

test("world commands use an explicit state and reject ambiguous arguments", () => {
  for (const topology of ["firewall", "release", "deploy", "transfer"] as const) {
    expect(spec({ topology })).not.toHaveProperty("chart");
    expect(parse(["up", "--topology", topology, "--state", "a.json"])).toEqual({
      action: "up",
      topology,
      path: "a.json",
    });
  }
  for (const action of ["reset", "attest", "down"])
    expect(parse([action, "--state", "a.json"])).toEqual({ action, path: "a.json", topology: undefined });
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
    writeFileSync(path, '{"id":"default"}');
    expect(() => readWorld(path)).toThrow();
  } finally {
    rmSync(dir, { recursive: true });
  }
});

test("all disks stop before any snapshot or restore and restart only after the last", () => {
  for (const restore of [false, true]) {
    const calls: string[][] = [];
    disks(w, restore, (...args) => {
      calls.push(args);
      return w.id;
    });
    const names = guests.map((g) => w.id + "-" + g);
    expect(calls).toEqual([
      ...names.map((n) => ["config", "get", n, "user.proof"]),
      ...names.map((n) => ["stop", n, "--timeout", "60"]),
      ...names.map((n) => ["snapshot", restore ? "restore" : "create", n, "enrolled"]),
      ...names.map((n) => ["start", n]),
    ]);
  }
});

test("partial cleanup requires ownership, attempts remaining resources and reports failure", () => {
  const owned = { name: w.id, config: { "user.proof": w.id } };
  const calls: string[][] = [];
  function run(...args: string[]) {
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
  expect(() => down(w, run)).toThrow("incomplete");
  expect(calls).toEqual([
    ["delete", w.id + "-gateway", "--force"],
    ["network", "delete", w.id],
    ["storage", "delete", w.id],
  ]);
});

test("runner forwarding is scoped to the new bridge and unwinds a partial up", () => {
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
  down(
    { ...w, runner_forwarding: true },
    (...args) => {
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

test("a stale world cannot reset a replacement peer", () => {
  const calls: string[] = [];
  expect(() =>
    disks(w, true, (...args) => {
      calls.push(args[0]);
      return args[2].endsWith("-denied") ? "other" : w.id;
    }),
  ).toThrow("ownership mismatch");
  expect(calls).toEqual(guests.map(() => "config"));
});

function stageCandidates(dir: string) {
  const build_sha = command(["git", "rev-parse", "HEAD"]);
  const gateway = "#!/bin/sh\necho orbit-gateway " + build_sha + "\n";
  writeFileSync(dir + "/orbit-gateway", gateway, { mode: 0o755 });
  writeFileSync(dir + "/orbit-agent", "candidate agent", { mode: 0o755 });
  const output = (name: string) =>
    JSON.stringify({ reason: "compiler-artifact", executable: dir + "/" + name });
  const candidates = builtCandidates(dir, output("orbit-gateway") + "\n" + output("orbit-agent"));
  writeFileSync(dir + "/proof-build.json", JSON.stringify({ build_sha, candidates }));
  return { build_sha, candidates, gatewayOnly: output("orbit-gateway") };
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

test("both nested worlds remove only owned volumes before the pool and check partial setup for leaks", () => {
  for (const topology of ["deploy", "transfer"] as const) {
    const world = { ...w, topology };
    expect(members(world)).toEqual(["gateway", ...apps, "allowed"]);
    expect(spec(world).roles["app-b"]).toBe(topology === "transfer" ? "app-dev" : "app-prod");
    const names = apps.flatMap((n) => volumes(world, n).map((v) => v.volume));
    expect(new Set(names).size).toBe(topology === "transfer" ? 4 : 2);
    const owned = { name: w.id, config: { "user.proof": w.id } };
    const calls: string[][] = [];
    down(
      world,
      (...args) => {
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
      },
      () => "",
    );
    expect(calls).toEqual([
      ...names.map((n) => ["storage", "volume", "delete", w.id, n]),
      ["storage", "delete", w.id],
    ]);
    for (const leak of ["losetup", "findmnt"]) {
      expect(() =>
        down(
          world,
          () => "[]",
          (args) => {
            if (!args.includes(leak)) return "";
            return leak === "losetup"
              ? "/var/lib/incus/disks/" + w.id + ".img"
              : "/var/lib/incus/storage-pools/" + w.id;
          },
        ),
      ).toThrow("cleanup incomplete");
    }
  }
});

test("both admissions precede waits and a sibling settles before failed setup returns", async () => {
  const ids = apps.map(() => crypto.randomUUID());
  for (const failure of ["admission", "operation", "duplicate", "none"]) {
    const calls: string[] = [];
    const gate = Promise.withResolvers<void>();
    const result = enroll(
      { ...w, topology: "transfer" },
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
