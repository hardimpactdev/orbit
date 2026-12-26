// The Rust tests that need a real nats-server. Their binaries read nothing from the checkout, so
// they are built once and run where there is no Rust.
import { existsSync, mkdirSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { resolve } from "node:path";
import { candidateNames, hash, sha, target } from "./candidates";
import { command } from "./incus";
import { natsServer } from "./nats";

// Beside the other candidates when somebody else built them.
export const folder = resolve(process.env.WORLD_BIN || target, "live");
const manifest = "build.json";
export const filter = ["live_nats_", "--ignored"];
export type Live = { build_sha: string; binaries: Record<string, { sha256: string; tests: number }> };

// The build also records how many tests each binary holds, so none can go missing later.
export function verifiedLive(dir = folder, head = sha): Live {
  if (!existsSync(dir + "/" + manifest)) throw Error("missing Rust live tests, run bun proofs/lib/live.ts first");
  const build: Live = JSON.parse(readFileSync(dir + "/" + manifest, "utf8"));
  if (build.build_sha !== head()) throw Error("the Rust live tests are not for HEAD");
  const binaries = Object.entries(build.binaries);
  if (!binaries.length || binaries.some(([, { tests }]) => !(tests > 0))) throw Error("no Rust live tests were built");
  for (const [name, { sha256 }] of binaries)
    if (hash(dir + "/" + name) !== sha256) throw Error(name + " does not match its build");
  return build;
}

export const listed = (output: string) => output.split("\n").filter((line) => line.endsWith(": test")).length;

// Cargo names every test binary it made. A library and a program of one crate share a name.
export function testBinaries(cargoOutput: string) {
  return cargoOutput.split("\n").flatMap((line) => {
    if (!line.startsWith("{")) return [];
    const { reason, profile, executable, target } = JSON.parse(line);
    if (reason !== "compiler-artifact" || !profile.test || !executable) return [];
    return [{ name: `${target.name}.${target.kind[0]}`, path: executable as string }];
  });
}

// Cargo builds the plain programs too, for the tests that start them, and puts them where the candidates are.
export function beside<T>(dir: string, build: () => T) {
  const candidates = candidateNames.map((name) => dir + "/" + name).filter((file) => existsSync(file));
  for (const file of candidates) renameSync(file, file + ".candidate");
  try {
    return build();
  } finally {
    for (const file of candidates) renameSync(file + ".candidate", file);
  }
}

export function buildLive() {
  try {
    return verifiedLive();
  } catch (error) {
    if (process.env.WORLD_BIN) throw error;
  }
  command(["git", "diff", "--quiet", "HEAD"]);
  const build: Live = { build_sha: sha(), binaries: {} };
  const packages = command(["python3", "-c", "import sys; sys.path.insert(0, 'tools/ci-plan'); import plan; print(*sorted(plan.NATS_PACKAGES))"]);
  const args = [
    ...["timeout", "-k", "15", "60m", "dev/cargo.sh", "test", "--locked", "--no-run", "--target-dir", target],
    ...["--message-format=json-render-diagnostics", ...packages.split(" ").flatMap((name) => ["-p", name])],
  ];
  const cargo = beside(target + "/debug", () =>
    Bun.spawnSync(args, { stdio: ["ignore", "pipe", "inherit"], maxBuffer: 64 * 1024 * 1024 }),
  );
  if (!cargo.success) throw Error("the Rust live tests did not build");
  rmSync(folder, { recursive: true, force: true });
  mkdirSync(folder, { recursive: true });
  for (const { name, path } of testBinaries(cargo.stdout.toString())) {
    const tests = listed(command([path, ...filter, "--list"]));
    if (!tests) continue;
    if (build.binaries[name]) throw Error("two test binaries are named " + name);
    command(["strip", "-o", `${folder}/${name}`, path], "", 120);
    build.binaries[name] = { sha256: hash(`${folder}/${name}`), tests };
  }
  if (sha() !== build.build_sha) throw Error("checkout changed during build");
  writeFileSync(`${folder}/${manifest}.next`, JSON.stringify(build));
  renameSync(`${folder}/${manifest}.next`, `${folder}/${manifest}`);
  return verifiedLive();
}

// A binary passes only when every test it was built with ran and passed.
export const passed = (output: string, tests: number) =>
  new RegExp(`^test result: ok\\. ${tests} passed; 0 failed; 0 ignored;`, "m").test(output);

type Spawn = (name: string, args: string[], env: Record<string, string>) => Promise<{ ok: boolean; output: string }>;
// One binary at a time, since the worlds beside them want the CPU too.
export async function runLive(build: Live, spawn: Spawn, dir = folder, server = natsServer()) {
  const phases = [];
  for (const [name, { tests }] of Object.entries(build.binaries)) {
    const began = performance.now();
    const args = ["timeout", "-k", "5", "300", `${dir}/${name}`, ...filter, "--test-threads=4"];
    const { ok, output } = await spawn(name, args, { ORBIT_TEST_NATS_SERVER: server });
    phases.push({ name: `${name} (${tests})`, ms: Math.round(performance.now() - began), ok: ok && passed(output, tests) });
  }
  return phases;
}

if (import.meta.main) console.log(JSON.stringify(buildLive()));
