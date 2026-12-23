import { test, expect } from "bun:test";
import { createHash } from "node:crypto";
import { mkdtempSync, readFileSync, readlinkSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { cargoArgs } from "../build";
import { builtGateway, hash, manifest, sha, testStamp, verifiedBuild } from "../lib/candidates";
import { command } from "../lib/incus";
import { layout, root } from "../lib/world";
const digest = (s: string) => createHash("sha256").update(s).digest("hex");
const build_sha = sha();
const binary = (commit: string) => "#!/bin/sh\necho orbit-gateway " + commit + "\n";
const stamp = testStamp(build_sha);
const a = { commit: build_sha, sha256: digest(binary(build_sha)) };
const b = { commit: stamp, sha256: digest(binary(stamp)) };
const candidates = { "orbit-gateway": a.sha256, "orbit-agent": digest("Agent") };

test("proof builds select Cargo packages independently of emitted binaries", () => {
  const packages = { "orbit-gateway": "orbit-hub", "orbit-agent": "orbit-agent" };
  expect(cargoArgs(["orbit-gateway", "orbit-agent"], packages)).toEqual([
    "-p",
    "orbit-hub",
    "--bin",
    "orbit-gateway",
    "-p",
    "orbit-agent",
    "--bin",
    "orbit-agent",
  ]);
});

test("candidate package selectors match both Cargo manifests", () => {
  for (const [crate, binary] of [
    ["gateway", "orbit-gateway"],
    ["agent", "orbit-agent"],
  ] as const) {
    const manifest = readFileSync(`crates/${crate}/Cargo.toml`, "utf8");
    const { package: pkg } = Bun.TOML.parse(manifest) as { package: { name: string } };
    expect(cargoArgs([binary])).toEqual(["-p", pkg.name, "--bin", binary]);
  }
});

test("managed staging keeps A selected and B raw with a bare digest and distinct verified stamp", () => {
  const dir = mkdtempSync(tmpdir() + "/release-");
  try {
    const gateway = dir + "/orbit-gateway";
    writeFileSync(gateway, binary(build_sha), { mode: 0o755 });
    writeFileSync(gateway + "-b", binary(b.commit), { mode: 0o755 });
    writeFileSync(dir + "/orbit-agent", "Agent");
    const release = { commit: b.commit, sha256: hash(gateway + "-b") };
    const locked = { ...candidates, "orbit-gateway": hash(gateway) };
    const build = { build_sha, candidates: locked, release };
    writeFileSync(dir + "/" + manifest, JSON.stringify(build));
    expect(verifiedBuild(dir, true)).toEqual(build);
    expect(() => builtGateway(dir, "{}")).toThrow("missing build output");
    expect(b.commit.slice(0, 12)).not.toBe(build_sha.slice(0, 12));
    const { upload, setup } = layout(build);
    expect(upload).toBe(root + "/artifacts/" + b.commit);
    command(["bash", "-eu"], setup.replaceAll(root, dir));
    expect(readlinkSync(dir + "/current")).toBe(build_sha.slice(0, 12));
    expect(JSON.parse(readFileSync(dir + "/current/release.json", "utf8"))).toEqual({
      commit: build_sha,
      sha256: locked["orbit-gateway"],
    });
    expect(readFileSync(dir + "/artifacts/" + b.commit + "/sha256", "utf8")).toBe(release.sha256);
    writeFileSync(gateway + "-b", binary(build_sha));
    expect(() => verifiedBuild(dir, true)).toThrow("invalid Gateway release pair");
    release.sha256 = hash(gateway);
    writeFileSync(dir + "/" + manifest, JSON.stringify(build));
    expect(() => verifiedBuild(dir, true)).toThrow("invalid Gateway release pair");
  } finally {
    rmSync(dir, { recursive: true });
  }
});
