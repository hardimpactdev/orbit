import "./env";
import { expect, test } from "bun:test";
import { chmodSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { hash, sha } from "../lib/candidates";
import { beside, filter, listed, passed, testBinaries, verifiedLive } from "../lib/live";
import { pinnedNats } from "../lib/nats";
import { parse } from "../run";

test("the Rust live tests are the ones check.py runs", () => {
  expect(readFileSync("monorepo/check.py", "utf8")).toContain('LIVE_NATS_ARGS = ("live_nats_", "--", "--ignored", "--test-threads=4")');
  expect(filter).toEqual(["live_nats_", "--ignored"]);
});

test("only Cargo's test binaries count, and only those with live tests", () => {
  const artifact = (name: string, kind: string, test: boolean, executable: string | null) =>
    JSON.stringify({ reason: "compiler-artifact", profile: { test }, target: { name, kind: [kind] }, executable });
  const output = [
    "   Compiling orbit-hub",
    artifact("orbit_hub", "lib", false, null),
    artifact("orbit_hub", "lib", true, "/t/a"),
    artifact("orbit_hub", "bin", true, "/t/b"),
    artifact("orbit-hub", "bin", false, "/t/c"),
    '{"reason":"build-finished","success":true}',
  ].join("\n");
  expect(testBinaries(output)).toEqual([
    { name: "orbit_hub.lib", path: "/t/a" },
    { name: "orbit_hub.bin", path: "/t/b" },
  ]);
  expect(listed("live_nats_a: test\nlive_nats_b: test\n\n2 tests, 0 benchmarks\n")).toBe(2);
  expect(listed("\n0 tests, 0 benchmarks\n")).toBe(0);
});

test("the candidates outlive the build of the tests beside them", () => {
  const dir = mkdtempSync(tmpdir() + "/live-");
  try {
    const hub = dir + "/orbit-hub";
    const agent = dir + "/orbit-agent";
    writeFileSync(hub, "candidate");
    writeFileSync(agent, "candidate");
    const build = () => (writeFileSync(hub, "from the tests"), 7);
    expect(beside(dir, build)).toBe(7);
    expect(() =>
      beside(dir, () => {
        build();
        throw Error("stopped");
      }),
    ).toThrow("stopped");
    expect(readdirSync(dir).sort()).toEqual(["orbit-agent", "orbit-hub"]);
    for (const file of [hub, agent]) expect(readFileSync(file, "utf8")).toBe("candidate");
  } finally {
    rmSync(dir, { recursive: true });
  }
});

test("a binary passes only when all of its tests ran", () => {
  const result = (ran: number, failed = 0, ignored = 0) =>
    `noise\ntest result: ${failed ? "FAILED" : "ok"}. ${ran} passed; ${failed} failed; ${ignored} ignored; 0 measured; 9 filtered out\n`;
  expect(passed(result(4), 4)).toBe(true);
  for (const output of [result(0), result(3), result(14), result(4, 1), result(4, 0, 1), "", "4 passed"]) expect(passed(output, 4)).toBe(false);
});

const only = { selected: {}, rustLive: true };
test("--rust-live adds to a filtered run, and alone it needs no world", () => {
  expect(parse(["--rust-live"])).toMatchObject(only);
  expect(parse(["--rust-live", "--out", "/x"])).toMatchObject({ ...only, out: "/x" });
  const shard = ["--world", "all", "--shard", "1/2"];
  expect(parse([...shard, "--rust-live"])).toEqual({ ...parse(shard), rustLive: true });
  expect(parse(shard).rustLive).toBe(false);
  expect(() => parse(["--rust-live", "--rust-live"])).toThrow("usage");
});

// The whole command, with shell scripts for the binaries.
function run(change: { nats?: string; tests?: number; ran?: number; exit?: number; head?: string; tamper?: boolean } = {}) {
  const dir = mkdtempSync(tmpdir() + "/live-");
  try {
    const program = (path: string, source: string) => (writeFileSync(path, "#!/bin/sh\n" + source), chmodSync(path, 0o755));
    mkdirSync(dir + "/live");
    program(dir + "/nats", `echo "nats-server: v${change.nats ?? pinnedNats()}"\n`);
    const tests = change.tests ?? 2;
    const file = dir + "/live/orbit_hub.lib";
    program(
      file,
      `echo "$* $ORBIT_TEST_NATS_SERVER" >>${dir}/calls
echo "test result: ok. ${change.ran ?? tests} passed; 0 failed; 0 ignored; 0 measured; 1 filtered out"
exit ${change.exit ?? 0}\n`,
    );
    writeFileSync(dir + "/live/build.json", JSON.stringify({ build_sha: change.head ?? sha(), binaries: { "orbit_hub.lib": { sha256: hash(file), tests } } }));
    if (change.tamper) writeFileSync(file, "#!/bin/sh\n");
    const { ORBIT_PROOF_GOLDEN: _, ...env } = process.env;
    const result = Bun.spawnSync([process.execPath, "proofs/run.ts", "--rust-live", "--out", dir + "/out"], {
      env: { ...env, WORLD_BIN: dir, ORBIT_TEST_NATS_SERVER: dir + "/nats" },
    });
    const read = (path: string) => { try { return readFileSync(dir + path, "utf8"); } catch { return ""; } };
    return { code: result.exitCode, error: result.stderr.toString(), calls: read("/calls").replaceAll(dir, ""), summary: JSON.parse(read("/out/summary.json") || "{}") };
  } finally {
    rmSync(dir, { recursive: true });
  }
}

test("the prebuilt tests run against the pinned nats-server and are counted", () => {
  const { code, calls, summary } = run();
  expect(calls).toBe("live_nats_ --ignored --test-threads=4 /nats\n");
  expect(summary).toMatchObject({ passed: true, leaked: [], lanes: [{ name: "rust-live", ok: true, phases: [{ name: "orbit_hub.lib (2)", ok: true }] }] });
  expect(code).toBe(0);
});

test("a wrong nats-server, another build or no tests at all fail before a test starts", () => {
  for (const [change, message] of [
    [{ nats: "2.15.1" }, "but Orbit pins nats-server " + pinnedNats()],
    [{ head: "0".repeat(40) }, "not for HEAD"],
    [{ tests: 0 }, "no Rust live tests"],
    [{ tamper: true }, "does not match its build"],
  ] as const) {
    const { code, error, calls } = run(change);
    expect(error).toContain(message);
    expect(calls).toBe("");
    expect(code).not.toBe(0);
  }
  expect(() => verifiedLive("/nonexistent")).toThrow("missing Rust live tests");
});

test("a failed test, or one that did not run, fails the command", () => {
  for (const change of [{ ran: 0 }, { ran: 1 }, { exit: 101 }]) {
    const { code, summary } = run(change);
    expect(summary).toMatchObject({ passed: false, lanes: [{ ok: false }] });
    expect(code).toBe(1);
  }
});
