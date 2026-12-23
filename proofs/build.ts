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
} from "./lib/candidates";
import { scrub } from "./lib/diagnostics";
import { command } from "./lib/incus";

const RELEASE_PACKAGES = {
  "orbit-gateway": "orbit-gateway",
  "orbit-agent": "orbit-agent",
};
type Binary = keyof typeof RELEASE_PACKAGES;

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
      env: { ...process.env, CARGO_INCREMENTAL: "0", ORBIT_GATEWAY_BUILD_COMMIT: commit },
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
  const build_sha = sha();
  if (process.env.ORBIT_GATEWAY_BUILD_COMMIT && process.env.ORBIT_GATEWAY_BUILD_COMMIT !== build_sha)
    throw Error("checkout does not match requested commit");
  command(["git", "diff", "--quiet", "HEAD", "--"]);
  const dir = target + "/debug";
  const path = dir + "/" + manifest;
  rmSync(path, { force: true });

  const candidates = builtCandidates(dir, build(build_sha, ["orbit-gateway", "orbit-agent"]));
  // Cargo uses the same output name for both builds. Keep A and Agent at the
  // paths used by the firewall proof. Only B has a synthetic version stamp.
  const gateway = dir + "/orbit-gateway";
  const commit = testStamp(build_sha);
  renameSync(gateway, gateway + "-a");
  let release;
  try {
    const sha256 = builtGateway(dir, build(commit, ["orbit-gateway"]));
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
