import { expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { parseStationSidecar, resolveStation, selectLatestStation, validateStationPin } from "../lib/apps";
import { hash, manifest, sha, testStamp, verifiedBuild } from "../lib/candidates";
import { isChart } from "../lib/evidence";

const workflow = Bun.YAML.parse(readFileSync(".github/workflows/proofs-spike.yml", "utf8")) as any;
const { jobs } = workflow;

test("scheduled main sweep and PR proofs share a single hosted build, image and Station pin", () => {
  const events = workflow.on;
  expect(events.schedule).toEqual([{ cron: "0 */6 * * *" }]);
  expect(events).toHaveProperty("workflow_dispatch");
  expect(events).not.toHaveProperty("push");
  expect(events).not.toHaveProperty("merge_group");
  for (const job of Object.values<any>(jobs)) expect(job["runs-on"]).toBe("ubuntu-24.04");
  for (const [name, { needs, steps }] of Object.entries<any>(jobs)) {
    if (name === "build" || name === "image") continue;
    expect(needs).toEqual(["build", "image"]);
    expect(steps.some((s: any) => s.run?.includes("proofs/build.ts"))).toBe(false);
    expect(steps.filter((s: any) => s.uses?.startsWith("actions/download-artifact@"))).toHaveLength(2);
  }
  expect(jobs.build.outputs.station_commit).toBe("${{ steps.station.outputs.commit }}");
  expect(jobs.build.outputs.station_sha256).toBe("${{ steps.station.outputs.sha256 }}");
  for (const name of ["deploy", "transfer"]) {
    expect(jobs[name].env.WORLD_STATION_COMMIT).toBe("${{ needs.build.outputs.station_commit }}");
    expect(jobs[name].env.WORLD_STATION_SHA256).toBe("${{ needs.build.outputs.station_sha256 }}");
  }
  const cache = jobs.build.steps.find((s: any) => s.uses?.startsWith("Swatinem/rust-cache@"));
  expect(cache.with["save-if"]).toBe(
    "${{ (github.event_name == 'schedule' || github.event_name == 'workflow_dispatch') && github.ref == 'refs/heads/main' }}",
  );
});

test("Station pin resolution validates strict hex tuples and sidecars offline", () => {
  const commit = "e712ee31b697fc56600b5f6d84b1e03faf39647e";
  const digest = "2f27e65b5acecc20124d32c1827d2037018a36af1695d4e2e16a922f1a2b36b6";
  const filename = `orbit-station-${commit}-linux-x86_64.tar.gz`;
  expect(resolveStation({ WORLD_STATION_COMMIT: commit, WORLD_STATION_SHA256: digest })).toEqual({
    commit,
    sha256: digest,
  });
  expect(() => resolveStation({ WORLD_STATION_COMMIT: commit })).toThrow();
  expect(() => validateStationPin("not-a-sha", digest)).toThrow();
  expect(() => validateStationPin(commit, "bad;rm -rf /")).toThrow();
  expect(parseStationSidecar(`${digest}  ${filename}\n`, filename)).toBe(digest);
  expect(() => parseStationSidecar(`${digest}  wrong.tar.gz`, filename)).toThrow();
  const picked = selectLatestStation([
    {
      name: `orbit-station-${"a".repeat(40)}-linux-x86_64.tar.gz`,
      state: "uploaded",
      size: 1000,
      updated_at: "2026-12-20T00:00:00Z",
    },
    {
      name: `orbit-station-${"a".repeat(40)}-linux-x86_64.tar.gz.sha256`,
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

test("pull requests select proof inputs without triggering on unrelated changes", () => {
  const paths = workflow.on.pull_request.paths.map((path: string) => new Bun.Glob(path));
  const matches = (file: string) => paths.some((path: Bun.Glob) => path.match(file));
  for (const file of [
    "proofs/lib/world.ts",
    ".github/workflows/proofs-spike.yml",
    "crates/firewall/src/rules.rs",
    "crates/gateway-nodes/src/operations/firewall.rs",
    "crates/gateway-instances/src/operations/production.rs",
    "crates/gateway-instances/src/operations/transfer.rs",
    "crates/agent/src/executor/firewall.rs",
    "crates/agent/src/executor/instance/release/flow.rs",
    "crates/agent/src/executor/instance/transfer.rs",
    "crates/gateway/src/api/gateway_releases.rs",
    "crates/gateway/src/gateway_release/swap.rs",
    "dev/fanout/fanout-slots.sh",
    "docs/flows/firewall-rule/create.mmd",
    "docs/flows/firewall-rule/destroy.mmd",
    "docs/flows/gateway/release-deploy.mmd",
    "docs/flows/instance/deploy-production.mmd",
    "docs/flows/instance/transfer.mmd",
  ]) expect(matches(file), file).toBe(true);
  for (const file of ["crates/ext-tasks/src/lib.rs", "crates/ext-conn/src/lib.rs", "Cargo.toml", "Cargo.lock", "docs/index.mdx"])
    expect(matches(file), file).toBe(false);
});

test("every checkout and the candidate build use the workflow commit", () => {
  expect(workflow.env.ORBIT_GATEWAY_BUILD_COMMIT).toBe("${{ github.sha }}");
  for (const { steps } of Object.values<any>(jobs)) {
    const checkout = steps.find((s: any) => s.uses?.startsWith("actions/checkout@"));
    expect(checkout.with.ref).toBe("${{ github.sha }}");
  }
});

test("each proof compares its receipt with the chart declared in record", () => {
  for (const { steps } of Object.values<any>(jobs)) {
    let chart: string | undefined;
    for (const { run } of steps) {
      const proof = run?.match(/bun test (?:\.\/)?(proofs\/[^'\s]+\.test\.ts)/);
      if (proof) {
        expect(chart).toBeUndefined();
        chart = readFileSync(proof[1], "utf8").match(/\brecord\("[^"]+",\s*"([^"]+)"/)?.[1];
        expect(isChart(chart)).toBe(true);
      }
      if (run?.includes("bun proofs/diff.ts")) {
        expect(chart).toBeDefined();
        expect(run).toBe(`time sg incus-admin -c 'bun proofs/diff.ts --chart ${chart}'`);
        chart = undefined;
      }
    }
    expect(chart).toBeUndefined();
  }
});

// Run the actual producer and consumer shell steps, with only Incus stubbed.
function step(job: string, name: string, cwd: string, env: Record<string, string>, stub = "") {
  const { run } = jobs[job].steps.find((s: any) => s.name === name);
  return Bun.spawnSync(["bash", "-eo", "pipefail", "-c", stub + "\n" + run], {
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
      writeFileSync(source + "/" + name, "#!/bin/sh\necho orbit-gateway " + stamp + "\n", { mode: 0o755 });
      return hash(source + "/" + name);
    }
    const candidates = {
      "orbit-gateway": stage("orbit-gateway", build_sha),
      "orbit-agent": stage("orbit-agent", "agent"),
    };
    const release = { commit, sha256: stage("orbit-gateway-b", commit) };
    const locked = JSON.stringify({ build_sha, candidates, release });
    writeFileSync(source + "/" + manifest, locked);
    writeFileSync(source + "/unrelated", "do not upload");
    expect(step("build", "Pack locked candidates", dir, env)).toBe(0);
    rmSync(source, { recursive: true });
    const digest = readFileSync(dir + "/output", "utf8").trim().split("=")[1];
    const restore = () => step("traffic", "Restore locked candidates", dir, { ...env, DIGEST: digest });
    expect(restore()).toBe(0);
    const dest = env.WORLD_BIN;
    expect(readdirSync(dest).sort()).toEqual(["orbit-agent", "orbit-gateway", "orbit-gateway-b", manifest]);
    for (const name of [...Object.keys(candidates), "orbit-gateway-b"])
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

test("split image checks both files before import and pins the resulting alias to the exported bytes", () => {
  const dir = mkdtempSync(tmpdir() + "/image-");
  try {
    const stub = `sg() {
      case "$3" in
        "incus image export images:ubuntu/26.04 proof-base")
          printf meta > proof-base
          printf root > proof-base.root ;;
        "incus image import proof-base proof-base.root --alias proof-base") touch imported ;;
        "incus query /1.0/images/aliases/proof-base") echo "{\\"target\\":\\"$TARGET\\"}" ;;
        *) exit 2 ;;
      esac
    }`;
    expect(step("image", "Export Ubuntu 26.04 once", dir, {}, stub)).toBe(0);
    const fingerprint = new Bun.CryptoHasher("sha256").update("metaroot").digest("hex");
    expect(readFileSync(dir + "/output", "utf8").trim()).toBe("fingerprint=" + fingerprint);
    const restore = (target = fingerprint) =>
      step("traffic", "Verify and import the shared image", dir, {
        WORLD_IMAGE_FINGERPRINT: fingerprint,
        TARGET: target,
      }, stub);
    expect(restore()).toBe(0);
    expect(restore("a".repeat(64))).not.toBe(0);
    rmSync(dir + "/imported");
    for (const name of ["proof-base", "proof-base.root", "SHA256SUMS"]) {
      const file = dir + "/" + name;
      const original = readFileSync(file);
      writeFileSync(file, "bad");
      expect(restore()).not.toBe(0);
      rmSync(file);
      expect(restore()).not.toBe(0);
      writeFileSync(file, original);
    }
    expect(readdirSync(dir)).not.toContain("imported");
  } finally {
    rmSync(dir, { recursive: true });
  }
});
