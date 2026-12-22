// Run from the checkout before world.ts up. Only stamp Cargo's output
// directory, never an arbitrary WORLD_BIN supplied by a proof consumer.
import { renameSync, rmSync, writeFileSync } from "node:fs";
import { builtCandidates, manifest, sha, target } from "./lib/candidates";
import { command } from "./lib/incus";

const build_sha = sha();
if (process.env.ORBIT_GATEWAY_BUILD_COMMIT && process.env.ORBIT_GATEWAY_BUILD_COMMIT !== build_sha)
  throw Error("checkout does not match requested commit");
command(["git", "diff", "--quiet", "HEAD", "--"]);
const dir = target + "/debug";
const path = dir + "/" + manifest;
rmSync(path, { force: true });
const build = Bun.spawnSync(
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
    "-p",
    "orbit-gateway",
    "-p",
    "orbit-agent",
    "--bin",
    "orbit-gateway",
    "--bin",
    "orbit-agent",
  ],
  {
    env: { ...process.env, CARGO_INCREMENTAL: "0", ORBIT_GATEWAY_BUILD_COMMIT: build_sha },
    stdout: "pipe",
    maxBuffer: 32 * 1024 * 1024,
    stderr: "inherit",
  },
);
if (!build.success) throw Error("locked candidate build failed");
const candidates = builtCandidates(dir, build.stdout.toString());
if (sha() !== build_sha) throw Error("checkout changed during build");
command(["git", "diff", "--quiet", "HEAD", "--"]);
const temp = path + "." + process.pid;
writeFileSync(temp, JSON.stringify({ build_sha, candidates }), { flag: "wx" });
renameSync(temp, path);
