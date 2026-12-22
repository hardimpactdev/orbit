import { resolve } from "node:path";
import { existsSync, readFileSync } from "node:fs";
import { command } from "./incus";

export const target = process.env.CARGO_TARGET_DIR || "target";
export const bin = process.env.WORLD_BIN || target + "/debug";
export const manifest = "proof-build.json";
export const sha = () => command(["git", "rev-parse", "HEAD"]);
export const hash = (file: string) => command(["sha256sum", file]).split(" ")[0];

function binaryHashes(dir: string) {
  return {
    "orbit-gateway": hash(dir + "/orbit-gateway"),
    "orbit-agent": hash(dir + "/orbit-agent"),
  };
}

// Only stamp executables Cargo identified in this invocation. An existing
// binary in target/debug is insufficient if Cargo wrote somewhere else.
function artifacts(dir: string, cargoOutput: string, names: string[]) {
  const binaries = new Set<string>();
  for (const line of cargoOutput.trim().split("\n")) {
    if (!line.startsWith("{")) continue;
    const event = JSON.parse(line);
    if (event.reason === "compiler-artifact" && event.executable) binaries.add(event.executable);
  }
  for (const name of names)
    if (!binaries.has(resolve(dir, name))) throw Error("missing build output for " + name);
}

export function builtCandidates(dir: string, cargoOutput: string) {
  artifacts(dir, cargoOutput, ["orbit-gateway", "orbit-agent"]);
  return binaryHashes(dir);
}

export function builtGateway(dir: string, cargoOutput: string) {
  artifacts(dir, cargoOutput, ["orbit-gateway"]);
  return hash(dir + "/orbit-gateway");
}

export function testStamp(head: string) {
  if (!/^[a-f0-9]{40}$/.test(head)) throw Error("invalid source SHA");
  return head.replace(/./g, (digit) => (15 - parseInt(digit, 16)).toString(16));
}

export type Release = { commit: string; sha256: string };
export function checkRelease(
  dir: string,
  build: {
    build_sha: string;
    candidates: Record<string, string>;
    release?: Release;
  },
) {
  const { build_sha, candidates, release } = build;
  const gateway = dir + "/orbit-gateway";
  if (
    release?.commit !== testStamp(build_sha) ||
    release.sha256 === candidates["orbit-gateway"] ||
    hash(gateway + "-b") !== release.sha256 ||
    hash(gateway) !== candidates["orbit-gateway"] ||
    command([gateway, "--version"]) !== "orbit-gateway " + build_sha ||
    command([gateway + "-b", "--version"]) !== "orbit-gateway " + release.commit
  )
    throw Error("invalid Gateway release pair");
  return release;
}

// The build is the only producer of expected hashes. Never learn them from
// the files present at provisioning time, even if Gateway reports HEAD.
export function verifiedBuild(dir = bin, managed = false) {
  if (!existsSync(dir + "/" + manifest))
    throw Error("missing candidate manifest, run bun proofs/build.ts first");
  const { build_sha, candidates, release } = JSON.parse(readFileSync(dir + "/" + manifest, "utf8"));
  if (build_sha !== sha()) throw Error("candidate build is not for HEAD");
  const actual = binaryHashes(dir);
  for (const [name, digest] of Object.entries(actual)) {
    if (digest !== candidates?.[name]) throw Error(name + " does not match the locked build");
  }
  if (managed)
    return {
      build_sha,
      candidates: actual,
      release: checkRelease(dir, { build_sha, candidates, release }),
    };
  if (command([dir + "/orbit-gateway", "--version"]) !== "orbit-gateway " + build_sha)
    throw Error("Gateway version does not match HEAD");
  return { build_sha, candidates: actual };
}
