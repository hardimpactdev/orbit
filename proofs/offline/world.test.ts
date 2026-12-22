import { builtCandidates, verifiedBuild } from "../lib/candidates";
import { withAgentPaused } from "../lib/traffic";
import { test, expect } from "bun:test";
import { readFileSync, existsSync, mkdtempSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { parse } from "../world";
import { guests, readWorld, command, type World } from "../lib/incus";
import { verifyProcess, disks, down, manage } from "../lib/world";

const w = { id: "op0123456789ab" } as World;

test("world commands use an explicit state and reject ambiguous arguments", () => {
  for (const action of ["up", "reset", "attest", "down"])
    expect(parse([action, "--state", "a.json"])).toEqual({ action, path: "a.json" });
  for (const invalid of [
    [],
    ["delete"],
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

test("attestation rejects absent or changing PID and stale host, staged or running binary", () => {
  const h = "a".repeat(64);
  verifyProcess(h, "19", "19", [h, h, h]);
  for (const pid of ["0", "", "NaN", "-1"])
    expect(() => verifyProcess(h, pid, pid, [h, h, h])).toThrow();
  expect(() => verifyProcess(h, "19", "20", [h, h, h])).toThrow();
  for (let i = 0; i < 3; i++) {
    const hashes = [h, h, h];
    hashes[i] = "b".repeat(64);
    expect(() => verifyProcess(h, "19", "19", hashes)).toThrow();
  }
});

test("failed children do not expose stdin, stderr or output", () => {
  try {
    command(["sh", "-c", "tee /dev/stderr; exit 1"], "synthetic-confidential");
    throw Error("child unexpectedly succeeded");
  } catch (e) {
    expect(String(e)).toBe("Error: sh failed (1)");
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

test("up rejects an Agent replaced before provisioning even when Gateway reports HEAD", () => {
  const dir = mkdtempSync(tmpdir() + "/proof-");
  try {
    const build_sha = command(["git", "rev-parse", "HEAD"]);
    const gateway = "#!/bin/sh\necho orbit-gateway " + build_sha + "\n";
    writeFileSync(dir + "/orbit-gateway", gateway, { mode: 0o755 });
    writeFileSync(dir + "/orbit-agent", "candidate agent", { mode: 0o755 });
    const output = (name: string) =>
      JSON.stringify({ reason: "compiler-artifact", executable: dir + "/" + name });
    const gatewayOnly = output("orbit-gateway");
    expect(() => builtCandidates(dir, gatewayOnly)).toThrow("missing build output for orbit-agent");
    const candidates = builtCandidates(dir, gatewayOnly + "\n" + output("orbit-agent"));
    const manifest = dir + "/proof-build.json";
    writeFileSync(manifest, JSON.stringify({ build_sha: "0".repeat(40), candidates }));
    expect(() => verifiedBuild(dir)).toThrow("not for HEAD");
    writeFileSync(manifest, JSON.stringify({ build_sha, candidates }));
    expect(verifiedBuild(dir)).toEqual({ build_sha, candidates });
    writeFileSync(dir + "/orbit-agent", "older, unrelated agent");
    // A regression must never reach a real daemon.
    writeFileSync(dir + "/incus", '#!/bin/sh\ntouch "$WORLD_BIN/contacted"\nexit 1\n', {
      mode: 0o755,
    });
    const result = Bun.spawnSync(
      [process.execPath, "proofs/world.ts", "up", "--state", dir + "/state"],
      {
        env: { ...process.env, WORLD_BIN: dir, PATH: dir + ":" + process.env.PATH },
      },
    );
    expect(result.exitCode).not.toBe(0);
    expect(existsSync(dir + "/state")).toBe(false);
    expect(existsSync(dir + "/contacted")).toBe(false);
    expect(result.stderr.toString()).toContain("orbit-agent does not match");
  } finally {
    rmSync(dir, { recursive: true });
  }
});

test("sabotage stops the attested process and resumes it even if the probe throws", async () => {
  const child = Bun.spawn(["sleep", "20"]);
  try {
    const state = () =>
      readFileSync("/proc/" + child.pid + "/status", "utf8").match(/^State:\s+(\w)/m)?.[1];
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
