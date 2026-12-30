import "./env";
import { test, expect } from "bun:test";
import { createHash } from "node:crypto";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { cargoArgs } from "../build";
import { builtHub, hash, manifest, sha, testStamp, verifiedBuild } from "../lib/candidates";
import { layout, root } from "../lib/world";
const digest = (s: string) => createHash("sha256").update(s).digest("hex");
const build_sha = sha();
const binary = (commit: string) => "#!/bin/sh\necho orbit-hub " + commit + "\n";
const stamp = testStamp(build_sha);
const a = { commit: build_sha, sha256: digest(binary(build_sha)) };
const b = { commit: stamp, sha256: digest(binary(stamp)) };
const candidates = { "orbit-hub": a.sha256, "orbit-agent": digest("Agent"), "orbit-dns": digest("Resolver"), "orbit-bus": digest("Bus") };

test("proof builds select Cargo packages independently of emitted binaries", () => {
  const packages = { "orbit-hub": "orbit-hub", "orbit-agent": "orbit-agent", "orbit-dns": "orbit-dns", "orbit-bus": "orbit-bus" };
  expect(cargoArgs(["orbit-hub", "orbit-agent", "orbit-bus"], packages)).toEqual([
    "-p",
    "orbit-hub",
    "--bin",
    "orbit-hub",
    "-p",
    "orbit-agent",
    "--bin",
    "orbit-agent",
    "-p",
    "orbit-bus",
    "--bin",
    "orbit-bus",
  ]);
});

test("candidate package selectors match every Cargo manifest", () => {
  for (const [crate, binary] of [
    ["hub", "orbit-hub"],
    ["agent", "orbit-agent"],
    ["dns", "orbit-dns"],
    ["orbit-bus", "orbit-bus"],
  ] as const) {
    const manifest = readFileSync(`crates/${crate}/Cargo.toml`, "utf8");
    const { package: pkg } = Bun.TOML.parse(manifest) as { package: { name: string } };
    expect(cargoArgs([binary])).toEqual(["-p", pkg.name, "--bin", binary]);
  }
});

test("managed staging keeps A selected and B raw with a bare digest and distinct verified stamp", () => {
  const dir = mkdtempSync(tmpdir() + "/release-");
  try {
    const hub = dir + "/orbit-hub";
    writeFileSync(hub, binary(build_sha), { mode: 0o755 });
    writeFileSync(hub + "-b", binary(b.commit), { mode: 0o755 });
    writeFileSync(dir + "/orbit-agent", "Agent");
    writeFileSync(dir + "/orbit-dns", "Resolver");
    writeFileSync(dir + "/orbit-bus", "Bus");
    const release = { commit: b.commit, sha256: hash(hub + "-b") };
    const locked = { ...candidates, "orbit-hub": hash(hub) };
    const build = { build_sha, candidates: locked, release };
    writeFileSync(dir + "/" + manifest, JSON.stringify(build));
    expect(verifiedBuild(dir, true)).toEqual(build);
    expect(() => builtHub(dir, "{}")).toThrow("missing build output");
    expect(b.commit.slice(0, 12)).not.toBe(build_sha.slice(0, 12));
    const { upload, initial, current, texts } = layout(build);
    const short = build_sha.slice(0, 12);
    expect(upload).toBe(root + "/artifacts/" + b.commit);
    expect(initial).toBe(`${root}/${short}/bin/orbit-hub`);
    expect(current).toEqual({ path: root + "/current", target: short });
    expect(JSON.parse(texts[`${root}/${short}/release.json`])).toEqual({
      commit: build_sha,
      sha256: locked["orbit-hub"],
    });
    expect(texts[upload + "/sha256"]).toBe(release.sha256);
    writeFileSync(dir + "/orbit-bus", "another bus");
    expect(() => verifiedBuild(dir, true)).toThrow("orbit-bus does not match");
    writeFileSync(dir + "/orbit-bus", "Bus");
    writeFileSync(hub + "-b", binary(build_sha));
    expect(() => verifiedBuild(dir, true)).toThrow("invalid Hub release pair");
    release.sha256 = hash(hub);
    writeFileSync(dir + "/" + manifest, JSON.stringify(build));
    expect(() => verifiedBuild(dir, true)).toThrow("invalid Hub release pair");
  } finally {
    rmSync(dir, { recursive: true });
  }
});
