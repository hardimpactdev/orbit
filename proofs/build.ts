// Only stamp Cargo's output directory, never a consumer-supplied WORLD_BIN.
import { renameSync, rmSync, writeFileSync } from "node:fs";
import {
  builtCandidates,
  builtGateway,
  checkRelease,
  manifest,
  sha,
  target,
  testStamp,
  verifiedBuild,
} from "./lib/candidates";
import { scrub } from "./lib/diagnostics";
import { command } from "./lib/incus";

const RELEASE_PACKAGES = {
  "orbit-hub": "orbit-hub",
  "orbit-agent": "orbit-agent",
  "orbit-dns": "orbit-dns",
};
type Binary = keyof typeof RELEASE_PACKAGES;

// The second build only restamps the Gateway. Incremental compilation makes that
// cheap on a machine that keeps its target directory. sccache refuses to run
// beside it unless told to, and then still serves every dependency.
export function buildEnv(commit: string, env: Record<string, string | undefined> = process.env) {
  const incremental = env.ORBIT_PROOF_INCREMENTAL === "1";
  return {
    ...env,
    CARGO_INCREMENTAL: incremental ? "1" : "0",
    ...(incremental && { SCCACHE_ALLOW_INCREMENTAL: "1" }),
    ORBIT_HUB_BUILD_COMMIT: commit,
  };
}

export function cargoArgs(binaries: Binary[], packages = RELEASE_PACKAGES) {
  return binaries.flatMap((binary) => ["-p", packages[binary], "--bin", binary]);
}

function build(commit: string, binaries: Binary[]) {
  const result = Bun.spawnSync(
    [
      "timeout",
      "-k",
      "15",
      "40m",
      "dev/cargo.sh",
      "build",
      "--locked",
      "--message-format=json-render-diagnostics",
      "--target-dir",
      target,
      ...cargoArgs(binaries),
    ],
    {
      env: buildEnv(commit),
      stdout: "pipe",
      maxBuffer: 32 * 1024 * 1024,
      stderr: "pipe",
    },
  );
  process.stderr.write(scrub(result.stderr.toString()));
  if (!result.success) throw Error("locked candidate build failed");
  return result.stdout.toString();
}

if (import.meta.main) {
  const args = Bun.argv.slice(2);
  if (args.some((arg) => arg !== "--force")) throw Error("usage: bun proofs/build.ts [--force]");
  const build_sha = sha();
  if (process.env.ORBIT_HUB_BUILD_COMMIT && process.env.ORBIT_HUB_BUILD_COMMIT !== build_sha)
    throw Error("checkout does not match requested commit");
  command(["git", "diff", "--quiet", "HEAD", "--"]);
  const dir = target + "/debug";
  const path = dir + "/" + manifest;
  if (!args.length) {
    try {
      // Rehashes every binary and runs both Gateways' --version.
      verifiedBuild(dir, true);
      console.error("Candidates already match " + build_sha);
      process.exit(0);
    } catch {}
  }
  rmSync(path, { force: true });

  const candidates = builtCandidates(dir, build(build_sha, ["orbit-hub", "orbit-agent", "orbit-dns"]));
  // Cargo uses the same output name for both builds. Keep A and Agent at the
  // paths used by the firewall proof. Only B has a synthetic version stamp.
  const gateway = dir + "/orbit-hub";
  const commit = testStamp(build_sha);
  renameSync(gateway, gateway + "-a");
  let release;
  try {
    const sha256 = builtGateway(dir, build(commit, ["orbit-hub"]));
    renameSync(gateway, gateway + "-b");
    release = { commit, sha256 };
  } finally {
    renameSync(gateway + "-a", gateway);
  }
  checkRelease(dir, { build_sha, candidates, release });
  if (sha() !== build_sha) throw Error("checkout changed during build");
  command(["git", "diff", "--quiet", "HEAD", "--"]);
  const temp = path + "." + process.pid;
  writeFileSync(temp, JSON.stringify({ build_sha, candidates, release }), { flag: "wx" });
  renameSync(temp, path);
}
