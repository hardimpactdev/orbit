import { resolve } from "node:path";
import { existsSync, readFileSync } from "node:fs";
import { command } from "./incus";

export const target = process.env.CARGO_TARGET_DIR || "target";
export const bin = process.env.WORLD_BIN || target + "/debug";
export const manifest = "proof-build.json";
export const sha = () => command(["git", "rev-parse", "HEAD"]);
export const hash = (file: string) => command(["sha256sum", file]).split(" ")[0];

// The proof itself is no part of a build, so a receipt names it apart: the tree of `proofs/` in HEAD, and every file of the
// checkout that is not the commit's, with files under `proofs/` that Git does not know.
export function proofSources() {
  const lines = (...args: string[]) => command(["git", ...args]).split("\n").filter(Boolean);
  const changed = [...lines("diff", "--name-only", "HEAD", "--"), ...lines("ls-files", "--others", "--exclude-standard", "--full-name", "--", "proofs")];
  return { tree: command(["git", "rev-parse", "HEAD:proofs"]), changed };
}

export const candidateNames = ["orbit-hub", "orbit-agent", "orbit-dns", "orbit-bus"];
const binaryHashes = (dir: string) => Object.fromEntries(candidateNames.map((name) => [name, hash(dir + "/" + name)]));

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
  artifacts(dir, cargoOutput, candidateNames);
  return binaryHashes(dir);
}

export function builtHub(dir: string, cargoOutput: string) {
  artifacts(dir, cargoOutput, ["orbit-hub"]);
  return hash(dir + "/orbit-hub");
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
  const hub = dir + "/orbit-hub";
  if (
    release?.commit !== testStamp(build_sha) ||
    release.sha256 === candidates["orbit-hub"] ||
    hash(hub + "-b") !== release.sha256 ||
    hash(hub) !== candidates["orbit-hub"] ||
    command([hub, "--version"]) !== "orbit-hub " + build_sha ||
    command([hub + "-b", "--version"]) !== "orbit-hub " + release.commit
  )
    throw Error("invalid Hub release pair");
  return release;
}

// The build is the only producer of expected hashes. Never learn them from
// the files present at provisioning time, even if Hub reports HEAD.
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
  if (command([dir + "/orbit-hub", "--version"]) !== "orbit-hub " + build_sha)
    throw Error("Hub version does not match HEAD");
  return { build_sha, candidates: actual };
}
