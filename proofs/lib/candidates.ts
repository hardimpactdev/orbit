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
export function builtCandidates(dir: string, cargoOutput: string) {
  const binaries = new Set<string>();
  for (const line of cargoOutput.trim().split("\n")) {
    if (!line.startsWith("{")) continue;
    const event = JSON.parse(line);
    if (event.reason === "compiler-artifact" && event.executable) binaries.add(event.executable);
  }
  const candidates = binaryHashes(dir);
  for (const name of Object.keys(candidates))
    if (!binaries.has(resolve(dir, name))) throw Error("missing build output for " + name);
  return candidates;
}

// The build is the only producer of expected hashes. Never learn them from
// the files present at provisioning time, even if Gateway reports HEAD.
export function verifiedBuild(dir = bin) {
  if (!existsSync(dir + "/" + manifest))
    throw Error("missing candidate manifest, run bun proofs/build.ts first");
  const { build_sha, candidates } = JSON.parse(readFileSync(dir + "/" + manifest, "utf8"));
  if (build_sha !== sha()) throw Error("candidate build is not for HEAD");
  const actual = binaryHashes(dir);
  for (const [name, digest] of Object.entries(actual)) {
    if (digest !== candidates?.[name]) throw Error(name + " does not match the locked build");
  }
  if (command([dir + "/orbit-gateway", "--version"]) !== "orbit-gateway " + build_sha)
    throw Error("Gateway version does not match HEAD");
  return { build_sha, candidates: actual };
}
