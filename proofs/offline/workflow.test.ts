import "./env";
import { expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { resolve } from "node:path";
import { parseConnServerSidecar, resolveConnServer, selectLatestConnServer, validateConnServerPin } from "../lib/apps";
import { hash, manifest, sha, testStamp, verifiedBuild } from "../lib/candidates";
import { sources, verifiedConnServer } from "../lib/conn-server";
import { topologies } from "../lib/topology";

const workflow = Bun.YAML.parse(readFileSync(".github/workflows/proofs-spike.yml", "utf8")) as any;
const { jobs } = workflow;

test("the manual workflow proves every topology against one build, image and Conn Server pin", () => {
  const { proof } = jobs;
  expect(proof.strategy.matrix.topology).toEqual(Object.keys(topologies));
  expect(proof.needs).toEqual(["build", "image"]);
  expect(proof.env).toEqual({
    WORLD_IMAGE_FINGERPRINT: "${{ needs.image.outputs.fingerprint }}",
    WORLD_CONN_SERVER_COMMIT: "${{ needs.build.outputs.conn_server_commit }}",
    WORLD_CONN_SERVER_SHA256: "${{ needs.build.outputs.conn_server_sha256 }}",
  });
  expect(proof.steps.some((s: any) => s.run?.includes("proofs/build.ts"))).toBe(false);
  expect(proof.steps.some((s: any) => s.run?.includes("bun proofs/run.ts $TOPOLOGY"))).toBe(true);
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

test("the workflow runs only on manual dispatch", () => {
  expect(workflow.on).toHaveProperty("workflow_dispatch");
  for (const event of ["pull_request", "schedule", "push", "merge_group"])
    expect(workflow.on).not.toHaveProperty(event);
});

test("every checkout and the candidate build use the workflow commit", () => {
  expect(workflow.env.ORBIT_HUB_BUILD_COMMIT).toBe("${{ github.sha }}");
  for (const { steps } of Object.values<any>(jobs)) {
    const checkout = steps.find((s: any) => s.uses?.startsWith("actions/checkout@"));
    expect(checkout.with.ref).toBe("${{ github.sha }}");
  }
});

// WORLD_BIN stands for a finished build, which nobody may add to. The build job makes one, so its
// steps must see none. This imports the module as each step would, and asks where it builds.
test("the Conn Server is built where the next step packs it", () => {
  const { steps } = jobs.build;
  const at = (name: string) => steps.findIndex((s: any) => s.name === name);
  const build = steps[at("Build the Conn Server")];
  expect(build.run).toContain("bun proofs/lib/conn-server.ts");
  expect(at("Pack locked candidates")).toBeGreaterThan(at("Build the Conn Server"));
  const folder = (env: object) => {
    const { CARGO_TARGET_DIR: _, ...own } = process.env;
    const code = 'console.log((await import("./proofs/lib/conn-server.ts")).folder)';
    return Bun.spawnSync([process.execPath, "-e", code], { env: { ...own, ...env } }).stdout.toString().trim();
  };
  expect(folder({ ...workflow.env, ...jobs.build.env, ...build.env })).toBe(resolve("target/proof-conn-server"));
  expect(folder(workflow.env)).toBe("/tmp/proof-bin/proof-conn-server");
});

// Run the actual producer and consumer shell steps.
function step(job: string, name: string, cwd: string, env: Record<string, string>) {
  const { run } = jobs[job].steps.find((s: any) => s.name === name);
  return Bun.spawnSync(["bash", "-eo", "pipefail", "-c", run], {
    cwd,
    env: { PATH: process.env.PATH, GITHUB_OUTPUT: cwd + "/output", ...env },
  }).exitCode;
}

test("candidate transport preserves only the locked executable set and original manifest", () => {
  const dir = mkdtempSync(tmpdir() + "/transport-");
  try {
    const env = { CARGO_TARGET_DIR: dir + "/custom", RUNNER_TEMP: dir, WORLD_BIN: dir + "/restored" };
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
    expect(step("build", "Pack locked candidates", dir, env)).toBe(0);
    rmSync(env.CARGO_TARGET_DIR, { recursive: true });
    const digest = readFileSync(dir + "/output", "utf8").trim().split("=")[1];
    const restore = () => step("proof", "Restore locked candidates", dir, { ...env, DIGEST: digest });
    expect(restore()).toBe(0);
    const dest = env.WORLD_BIN;
    expect(readdirSync(dest).sort()).toEqual(["orbit-agent", "orbit-dns", "orbit-hub", "orbit-hub-b", manifest, "proof-conn-server"]);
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
    rmSync(dir + "/candidates.tar");
    expect(restore()).not.toBe(0);
  } finally {
    rmSync(dir, { recursive: true });
  }
});
