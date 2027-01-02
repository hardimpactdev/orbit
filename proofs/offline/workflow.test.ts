import "./env";
import { expect, test } from "bun:test";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { resolve } from "node:path";
import { parseConnServerSidecar, resolveConnServer, selectLatestConnServer, validateConnServerPin } from "../lib/apps";
import { hash, manifest, sha, testStamp, verifiedBuild } from "../lib/candidates";
import { sources, verifiedConnServer } from "../lib/conn-server";
import { verifiedLive } from "../lib/live";
import { everyProof, parse } from "../run";

const workflow = Bun.YAML.parse(readFileSync(".github/workflows/proofs-spike.yml", "utf8")) as any;
const { jobs } = workflow;

const position = (job: string, name: string) => jobs[job].steps.findIndex((s: any) => s.name === name);
const source = (name: string) => jobs.proof.steps[position("proof", name)].run as string;

test("the shards together run every proof and the Rust tests once, against one build", () => {
  const { proof } = jobs;
  expect(proof.needs).toBe("build");
  expect(proof.steps.some((s: any) => /proofs\/build\.ts|lib\/(live|conn-server)\.ts/.test(s.run ?? ""))).toBe(false);
  const { env } = proof.steps[position("proof", "Run the live proofs")];
  expect(env).toMatchObject({ SHARD: "${{ matrix.shard }}", RUST_LIVE: "${{ matrix.shard == 1 && '--rust-live' || '' }}" });
  // Take the arguments as the step's own shell passes them.
  const dir = mkdtempSync(tmpdir() + "/shards-");
  try {
    writeFileSync(dir + "/bun", '#!/bin/sh\nshift\nprintf "%s\\n" "$@"\n', { mode: 0o755 });
    const runs = proof.strategy.matrix.shard.map((shard: number) => {
      const RUST_LIVE = shard === 1 ? "--rust-live" : "";
      const run = Bun.spawnSync(["bash", "-e", "-c", source("Run the live proofs")], {
        env: { PATH: dir + ":" + process.env.PATH, SHARD: String(shard), RUST_LIVE, PROOF_OUT: dir + "/out" },
      });
      return parse(run.stdout.toString().trim().split("\n"));
    });
    expect(runs.map((run: any) => [run.rustLive, run.slots, run.out])).toEqual([[true, 3, dir + "/out"], [false, 3, dir + "/out"]]);
    const names = runs.flatMap(({ selected }: any) => Object.values<any>(selected).flat().map((proof) => proof.test));
    expect(names.toSorted()).toEqual(everyProof().map(({ proof }) => proof.test).toSorted());
  } finally {
    rmSync(dir, { recursive: true });
  }
});

test("worlds an interrupted run left go before the next run and after this one, whatever failed", () => {
  const { steps } = jobs.proof;
  const name = "Remove the worlds an interrupted run left";
  const before = position("proof", "Remove the worlds an earlier run left");
  const proof = position("proof", "Run the live proofs");
  expect(before).toBeGreaterThan(-1);
  expect(before).toBeLessThan(proof);
  expect(position("proof", name)).toBeGreaterThan(proof);
  expect(source("Remove the worlds an earlier run left")).toBe(source(name));
  // GitHub runs an always() step even in a job that the runner's hook refused, where no proof ever started.
  expect(steps[proof].id).toBe("proof");
  const conditions = steps.flatMap((s: any, i: number) => (s.if === undefined ? [] : [[i > proof, s.if]]));
  const started = "always() && steps.proof.outcome != '' && steps.proof.outcome != 'skipped'";
  expect(conditions).toEqual([[true, started], [true, started]]);
  const dir = mkdtempSync(tmpdir() + "/left-");
  try {
    writeFileSync(dir + "/bun", `#!/bin/sh\necho "$*" >>"${dir}/calls"\ncase "$*" in *app-1*) exit 1;; *app-2*) rm "$4"; exit 1;; esac\n`, { mode: 0o755 });
    const teardown = () => {
      const env = { PATH: dir + ":" + process.env.PATH, PROOF_OUT: dir };
      const { exitCode } = Bun.spawnSync(["bash", "-e", "-c", source(name)], { env });
      const calls = existsSync(dir + "/calls") ? readFileSync(dir + "/calls", "utf8").trim().split("\n") : [];
      rmSync(dir + "/calls", { force: true });
      return { exitCode, calls };
    };
    expect(teardown()).toEqual({ exitCode: 0, calls: [] });
    const down = (world: string) => `proofs/world.ts down --state ${dir}/${world}-world.json`;
    for (const world of ["control", "app-1", "app-2"]) writeFileSync(`${dir}/${world}-world.json`, "{}");
    // One that fails does not keep the others.
    expect(teardown()).toEqual({ exitCode: 1, calls: [down("app-1"), down("app-2"), down("control")] });
    // The cut-off run removed app-2 at the same moment, so that failure is none.
    rmSync(dir + "/app-1-world.json");
    writeFileSync(dir + "/app-2-world.json", "{}");
    expect(teardown()).toEqual({ exitCode: 0, calls: [down("app-2"), down("control")] });
  } finally {
    rmSync(dir, { recursive: true });
  }
});

test("Conn Server pin resolution validates strict hex tuples and sidecars offline", () => {
  const commit = "e712ee31b697fc56600b5f6d84b1e03faf39647e";
  const digest = "2f27e65b5acecc20124d32c1827d2037018a36af1695d4e2e16a922f1a2b36b6";
  const filename = `conn-server-${commit}-linux-x86_64.tar.gz`;
  expect(resolveConnServer({ WORLD_CONN_SERVER_COMMIT: commit, WORLD_CONN_SERVER_SHA256: digest })).toEqual({
    commit,
    sha256: digest,
  });
  expect(() => resolveConnServer({ WORLD_CONN_SERVER_COMMIT: commit })).toThrow();
  const fallback = { WORLD_CONN_SERVER_FALLBACK_COMMIT: "f".repeat(40), WORLD_CONN_SERVER_FALLBACK_SHA256: "e".repeat(64) };
  expect(resolveConnServer(fallback)).toEqual({ commit: "f".repeat(40), sha256: "e".repeat(64) });
  expect(resolveConnServer({ ...fallback, WORLD_CONN_SERVER_COMMIT: commit, WORLD_CONN_SERVER_SHA256: digest }).commit).toBe(commit);
  expect(() => resolveConnServer({ ...fallback, WORLD_CONN_SERVER_FALLBACK_SHA256: "" })).toThrow("FALLBACK_COMMIT and");
  expect(() => validateConnServerPin("not-a-sha", digest)).toThrow();
  expect(() => validateConnServerPin(commit, "bad;rm -rf /")).toThrow();
  expect(parseConnServerSidecar(`${digest}  ${filename}\n`, filename)).toBe(digest);
  expect(() => parseConnServerSidecar(`${digest}  wrong.tar.gz`, filename)).toThrow();
  const picked = selectLatestConnServer([
    {
      name: `conn-server-${"a".repeat(40)}-linux-x86_64.tar.gz`,
      state: "uploaded",
      size: 1000,
      updated_at: "2026-12-20T00:00:00Z",
    },
    {
      name: `conn-server-${"a".repeat(40)}-linux-x86_64.tar.gz.sha256`,
      state: "uploaded",
      size: 120,
      browser_download_url: "https://example.invalid/old.sha256",
    },
    {
      name: filename,
      state: "uploaded",
      size: 20_000_000,
      updated_at: "2026-12-24T05:54:00Z",
    },
    {
      name: `${filename}.sha256`,
      state: "uploaded",
      size: 120,
      browser_download_url: "https://example.invalid/new.sha256",
    },
  ]);
  expect(picked).toEqual({ commit, filename, sha256Url: "https://example.invalid/new.sha256" });
});

test("every checkout and the candidate build use the workflow commit", () => {
  expect(workflow.env.ORBIT_HUB_BUILD_COMMIT).toBe("${{ github.sha }}");
  for (const { steps } of Object.values<any>(jobs)) {
    const checkout = steps.find((s: any) => s.uses?.startsWith("actions/checkout@"));
    expect(checkout.with.ref).toBe("${{ github.sha }}");
  }
});

// WORLD_BIN stands for a finished build, which nobody may add to. The build job makes one, so its
// steps must see none. This imports each module as its step would, and asks where it builds.
test("the Conn Server and the Rust tests are built where the next step packs them", () => {
  for (const [name, module, made] of [
    ["Build the Conn Server", "conn-server", "proof-conn-server"],
    ["Build the Rust live tests", "live", "live"],
  ]) {
    const build = jobs.build.steps[position("build", name)];
    expect(build.run).toContain(`bun proofs/lib/${module}.ts`);
    expect(position("build", "Pack locked candidates")).toBeGreaterThan(position("build", name));
    const folder = (env: object) => {
      const { CARGO_TARGET_DIR: _, ...own } = process.env;
      const code = `console.log((await import("./proofs/lib/${module}.ts")).folder)`;
      return Bun.spawnSync([process.execPath, "-e", code], { env: { ...own, ...env } }).stdout.toString().trim();
    };
    expect(folder({ ...workflow.env, ...jobs.build.env, ...build.env })).toBe(resolve("target", made));
    expect(folder({ WORLD_BIN: "/given" })).toBe("/given/" + made);
  }
});

test("one step with a token finds the Conn Server that every world without a template gets", () => {
  const name = "Find the newest Conn Server";
  const find = jobs.build.steps[position("build", name)];
  expect(find.env).toEqual({ GH_TOKEN: "${{ github.token }}" });
  const output = (key: string) => `\${{ steps.${find.id}.outputs.${key} }}`;
  expect(jobs.build.outputs).toMatchObject({ conn_server_commit: output("commit"), conn_server_sha256: output("sha256") });
  const { env } = jobs.proof.steps[position("proof", "Run the live proofs")];
  const pins = Object.entries({ ...workflow.env, ...jobs.proof.env, ...env }).filter(([key]) => key.startsWith("WORLD_"));
  // Not WORLD_CONN_SERVER_COMMIT, which would bake every template again.
  expect(pins).toEqual([
    ["WORLD_CONN_SERVER_FALLBACK_COMMIT", "${{ needs.build.outputs.conn_server_commit }}"],
    ["WORLD_CONN_SERVER_FALLBACK_SHA256", "${{ needs.build.outputs.conn_server_sha256 }}"],
  ]);

  const [commit, digest] = ["c".repeat(40), "d".repeat(64)];
  const file = `conn-server-${commit}-linux-x86_64.tar.gz`;
  const assets = [{ name: file, state: "uploaded", size: 9 }, { name: file + ".sha256", state: "uploaded", size: 9, browser_download_url: "https://example.invalid/sidecar" }];
  for (const [token, sent] of [[{ GH_TOKEN: "one" }, "one"], [{ GITHUB_TOKEN: "two" }, "two"], [{}, undefined]] as const) {
    const dir = mkdtempSync(tmpdir() + "/newest-");
    try {
      writeFileSync(dir + "/assets", JSON.stringify(assets));
      // It writes down each request with what came in as input.
      const curl = `#!/bin/sh\necho "$* <$(cat)>" >>"${dir}/calls"\ncase "$*" in *sidecar*) echo "${digest}  ${file}";; *assets*) cat "${dir}/assets";; *) echo '{"id":7}';; esac\n`;
      writeFileSync(dir + "/curl", curl, { mode: 0o755 });
      symlinkSync(process.execPath, dir + "/bun");
      const run = Bun.spawnSync(["bash", "-e", "-c", find.run], { env: { PATH: dir + ":/usr/bin:/bin", GITHUB_OUTPUT: dir + "/output", ...token } });
      expect(run.stderr.toString()).toBe("");
      expect(readFileSync(dir + "/output", "utf8")).toBe(`commit=${commit}\nsha256=${digest}\n`);
      const calls = readFileSync(dir + "/calls", "utf8").trim().split("\n");
      const input = sent ? `<Authorization: Bearer ${sent}>` : "<>";
      expect(calls.map((call) => [call.includes("api.github.com"), call.slice(call.lastIndexOf("<"))])).toEqual([[true, input], [true, input], [false, "<>"]]);
    } finally {
      rmSync(dir, { recursive: true });
    }
  }
});

// Run the actual producer and consumer shell steps.
function step(job: string, name: string, cwd: string, env: Record<string, string>) {
  const { run } = jobs[job].steps.find((s: any) => s.name === name);
  return Bun.spawnSync(["bash", "-eo", "pipefail", "-c", run], {
    cwd,
    env: { PATH: process.env.PATH, GITHUB_OUTPUT: cwd + "/output", GITHUB_ENV: cwd + "/env", ...env },
  }).exitCode;
}

test("candidate transport preserves only the locked executable set and original manifest", () => {
  const dir = mkdtempSync(tmpdir() + "/transport-");
  try {
    const env = { CARGO_TARGET_DIR: dir + "/custom", RUNNER_TEMP: dir };
    const source = env.CARGO_TARGET_DIR + "/debug";
    mkdirSync(source, { recursive: true });
    const build_sha = sha();
    const commit = testStamp(build_sha);
    function stage(name: string, stamp: string) {
      writeFileSync(source + "/" + name, "#!/bin/sh\necho orbit-hub " + stamp + "\n", { mode: 0o755 });
      return hash(source + "/" + name);
    }
    const candidates = {
      "orbit-hub": stage("orbit-hub", build_sha),
      "orbit-agent": stage("orbit-agent", "agent"),
      "orbit-dns": stage("orbit-dns", "resolver"),
      "orbit-bus": stage("orbit-bus", "bus"),
    };
    const release = { commit, sha256: stage("orbit-hub-b", commit) };
    const locked = JSON.stringify({ build_sha, candidates, release });
    writeFileSync(source + "/" + manifest, locked);
    writeFileSync(source + "/unrelated", "do not upload");
    mkdirSync(env.CARGO_TARGET_DIR + "/proof-conn-server");
    const archive = env.CARGO_TARGET_DIR + "/proof-conn-server/conn-server.tar.gz";
    writeFileSync(archive, "conn");
    const conn = { sources: sources(), archive: "conn-server.tar.gz", sha256: hash(archive), binary: "b" };
    writeFileSync(env.CARGO_TARGET_DIR + "/proof-conn-server/build.json", JSON.stringify(conn));
    mkdirSync(env.CARGO_TARGET_DIR + "/live");
    const live = env.CARGO_TARGET_DIR + "/live/orbit_hub.lib";
    writeFileSync(live, "tests", { mode: 0o755 });
    const rust = { build_sha, binaries: { "orbit_hub.lib": { sha256: hash(live), tests: 3 } } };
    writeFileSync(env.CARGO_TARGET_DIR + "/live/build.json", JSON.stringify(rust));
    expect(step("build", "Pack locked candidates", dir, env)).toBe(0);
    rmSync(env.CARGO_TARGET_DIR, { recursive: true });
    const digest = readFileSync(dir + "/output", "utf8").trim().split("=")[1];
    const restore = () => step("proof", "Restore locked candidates", dir, { ...env, DIGEST: digest });
    expect(restore()).toBe(0);
    const dest = dir + "/proof-bin";
    expect(readFileSync(dir + "/env", "utf8")).toBe(`WORLD_BIN=${dest}\n`);
    expect(verifiedLive(dest + "/live")).toEqual(rust);
    expect(readdirSync(dest).sort()).toEqual(["live", "orbit-agent", "orbit-bus", "orbit-dns", "orbit-hub", "orbit-hub-b", manifest, "proof-conn-server"]);
    expect(verifiedConnServer(dest + "/proof-conn-server/build.json")).toEqual({ ...conn, archive: dest + "/proof-conn-server/conn-server.tar.gz" });
    for (const name of [...Object.keys(candidates), "orbit-hub-b"])
      expect(statSync(dest + "/" + name).mode & 0o777).toBe(0o755);
    expect(readFileSync(dest + "/" + manifest, "utf8")).toBe(locked);
    expect(verifiedBuild(dest)).toEqual({ build_sha, candidates });
    expect(verifiedBuild(dest, true)).toEqual({ build_sha, candidates, release });
    writeFileSync(dest + "/" + manifest, locked.replace(build_sha, commit));
    expect(() => verifiedBuild(dest)).toThrow("not for HEAD");
    writeFileSync(dest + "/" + manifest, locked);
    writeFileSync(dest + "/orbit-agent", "tampered");
    expect(() => verifiedBuild(dest)).toThrow("does not match");
    rmSync(dest + "/orbit-agent");
    expect(() => verifiedBuild(dest)).toThrow();
    rmSync(dest, { recursive: true });
    rmSync(dir + "/candidates.tar.zst");
    expect(restore()).not.toBe(0);
  } finally {
    rmSync(dir, { recursive: true });
  }
});
