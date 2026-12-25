// Run live proofs side by side, one disposable world per topology.
import { mkdirSync, mkdtempSync, openSync, closeSync, readFileSync, writeFileSync, existsSync } from "node:fs";
import { tmpdir } from "node:os";
import { resolveStation } from "./lib/apps";
import { enabled as golden } from "./lib/golden";
import { bin, sha, verifiedBuild } from "./lib/candidates";
import { diagnostic, serialize } from "./lib/diagnostics";
import { command, incus, project, scoped, sharedPool, type World } from "./lib/incus";
import { spec, type Topology } from "./lib/topology";

type Proof = { test: string; chart: string };
// One lane is one world. Its proofs run in order with a reset between them.
// Longest first, so the table starts with the lane that sets the total.
export const lanes: Record<Topology, Proof[]> = {
  "transfer-prod": [{ test: "instance/transfer-prod", chart: "instance/transfer" }],
  deploy: [{ test: "instance/deploy", chart: "instance/deploy-production" }],
  "transfer-dev": [{ test: "instance/transfer-dev", chart: "instance/transfer" }],
  release: [{ test: "gateway/release-deploy", chart: "gateway/release-deploy" }],
  firewall: [
    { test: "firewall-rule/create", chart: "firewall-rule/create" },
    { test: "firewall-rule/destroy", chart: "firewall-rule/destroy" },
  ],
};

export type Phase = { name: string; ms: number; ok: boolean };
export type Lane = { name: Topology; ok: boolean; ms: number; phases: Phase[]; up?: World["phases"] };

const usage = "usage: bun proofs/run.ts [TOPOLOGY ...] [--slot 0-9] [--out DIR]";
export function parse(args: string[]) {
  const names: Topology[] = [];
  let slot: string | undefined, out: string | undefined;
  for (args = [...args]; args.length; ) {
    const arg = args.shift()!;
    if (arg === "--slot" && slot === undefined && /^\d$/.test(args[0] ?? "")) slot = args.shift()!;
    else if (arg === "--out" && !out && args[0] && !args[0].startsWith("-")) out = args.shift()!;
    else if (Object.hasOwn(lanes, arg) && !names.includes(arg as Topology)) names.push(arg as Topology);
    else throw Error(usage);
  }
  return { names: names.length ? names : (Object.keys(lanes) as Topology[]), slot: slot ?? "0", out };
}

// `up` already attests, and each proof attests before and after itself, so a
// separate attest step would only repeat the same comparison.
export async function runLane(
  name: Topology,
  proofs: Proof[],
  step: (phase: string, args: string[], receipt?: string) => Promise<boolean>,
  world: () => World | undefined = () => undefined,
): Promise<Lane> {
  const start = performance.now();
  const phases: Phase[] = [];
  async function phase(label: string, args: string[], receipt?: string) {
    const began = performance.now();
    const ok = await step(label, args, receipt).catch((error) => {
      console.error(diagnostic(error));
      return false;
    });
    phases.push({ name: label, ms: Math.round(performance.now() - began), ok });
    return ok;
  }
  let up: World["phases"];
  try {
    if (await phase("up", ["proofs/world.ts", "up", "--topology", name])) {
      up = world()?.phases;
      for (const [i, { test, chart }] of proofs.entries()) {
        if (i && !(await phase("reset", ["proofs/world.ts", "reset"]))) break;
        const passed = await phase("test " + test, ["test", `./proofs/${test}.test.ts`], test);
        // Bind even a failed receipt, so it can never be read as a pass.
        if (!(await phase("bind " + test, ["proofs/diff.ts", "--chart", chart], test)) || !passed) break;
      }
    }
  } finally {
    await phase("down", ["proofs/world.ts", "down"]);
  }
  const complete = phases.filter((p) => p.name.startsWith("bind ")).length === proofs.length;
  return { name, ok: complete && phases.every((p) => p.ok), ms: Math.round(performance.now() - start), phases, up };
}

// Ask Incus and the firewall what is left instead of trusting each teardown.
export function leaks(ids: string[], run = incus, host = command) {
  const mine = (name: string) => ids.some((id) => name.includes(id));
  const names = (path: string) =>
    (JSON.parse(run("query", scoped(path + "?recursion=1"))) as { name: string }[]).map((r) => r.name);
  const pools = names("/1.0/storage-pools");
  const found = [
    ...names("/1.0/instances"),
    ...names("/1.0/networks"),
    ...pools,
    ...pools.filter((p) => p.startsWith("golden-")).flatMap((p) => names(`/1.0/storage-pools/${p}/volumes/custom`)),
    ...host(["findmnt", "--raw", "--noheadings", "--output", "TARGET"]).split("\n"),
  ];
  try {
    found.push(...host(["sudo", "-n", "iptables", "-w", "5", "-S", "FORWARD"]).split("\n"));
  } catch {
    // Without sudo no world could have added a rule either.
  }
  return ids.length ? found.filter(mine) : [];
}

export function table(results: Lane[], total: number) {
  const s = (ms: number) => (ms / 1000).toFixed(1).padStart(7) + "s";
  const rows = results.flatMap(({ name, ok, ms, phases, up }) => [
    ...phases.flatMap((p) => [
      `${name.padEnd(14)} ${p.name.padEnd(30)} ${s(p.ms)}  ${p.ok ? "ok" : "FAILED"}`,
      ...(p.name === "up" ? Object.entries(up ?? {}) : []).map(
        ([part, took]) => `${"".padEnd(14)}   ${part.padEnd(28)} ${s(took)}`,
      ),
    ]),
    `${name.padEnd(14)} ${"= lane".padEnd(30)} ${s(ms)}  ${ok ? "PASSED" : "FAILED"}`,
  ]);
  return [...rows, `${"TOTAL".padEnd(14)} ${"wall clock".padEnd(30)} ${s(total)}`].join("\n");
}

function ensureImage() {
  const read = () => JSON.parse(incus("query", scoped("/1.0/images/aliases/proof-base"))).target as string;
  try {
    return read();
  } catch {
    console.error("Importing images:ubuntu/26.04 as proof-base");
    incus("image", "copy", "images:ubuntu/26.04", "local:", "--alias", "proof-base", "--target-project", project);
    return read();
  }
}

if (import.meta.main) {
  const { names, slot, out: requested } = parse(Bun.argv.slice(2));
  const out = requested ?? mkdtempSync(tmpdir() + "/orbit-proofs-");
  mkdirSync(out, { recursive: true });
  const began = performance.now();

  let built = 0;
  try {
    verifiedBuild(bin, true);
  } catch {
    if (process.env.WORLD_BIN) throw Error("WORLD_BIN does not hold a verified build of HEAD");
    const result = Bun.spawnSync([process.execPath, "proofs/build.ts"], { stdio: ["ignore", "inherit", "inherit"] });
    if (!result.success) process.exit(1);
    verifiedBuild(bin, true);
    built = Math.round(performance.now() - began);
  }

  const env: Record<string, string | undefined> = {
    ...process.env,
    WORLD_IMAGE_FINGERPRINT: process.env.WORLD_IMAGE_FINGERPRINT || ensureImage(),
  };
  // One pin for every lane, even if a newer Station is published meanwhile. Golden
  // worlds bring their own.
  if (!golden && names.some((topology) => spec({ topology }).pools)) {
    const { commit, sha256 } = resolveStation();
    Object.assign(env, { WORLD_STATION_COMMIT: commit, WORLD_STATION_SHA256: sha256 });
  }

  const state = (name: string) => `${out}/${name}-world.json`;
  const world = (name: string) =>
    existsSync(state(name)) ? (JSON.parse(readFileSync(state(name), "utf8")) as World) : undefined;
  const ids = new Set<string>();
  const children = new Set<Bun.Subprocess>();
  let stopping = false;
  // Teardown must still run after an interrupt, so stop only the work before it.
  for (const signal of ["SIGINT", "SIGTERM"] as const)
    process.on(signal, () => {
      if (!stopping) console.error("Stopping. Tearing down every world first.");
      stopping = true;
      // Each step leads its own group, which includes the Incus clients it started.
      for (const child of children)
        try {
          process.kill(-child.pid, "SIGTERM");
        } catch {}
    });

  const results = await Promise.all(
    names.map((name) =>
      runLane(
        name,
        lanes[name],
        async (phase, args, receipt) => {
          const down = phase === "down";
          if (stopping && !down) return false;
          if (down && world(name)) ids.add(world(name)!.id);
          const log = openSync(`${out}/${name}.log`, "a");
          const child = Bun.spawn(
            [
              process.execPath,
              ...args,
              ...(args[0] === "proofs/world.ts" ? ["--state", state(name)] : []),
              ...(phase === "up" ? ["--slot", slot] : []),
            ],
            {
              env: {
                ...env,
                WORLD_STATE: state(name),
                WORLD_RECEIPT: `${out}/${(receipt ?? name + "/" + phase).replaceAll("/", "-")}-receipt.json`,
              },
              stdio: ["ignore", log, log],
              // A terminal's interrupt must not reach a teardown.
              detached: true,
            },
          );
          if (!down) children.add(child);
          const code = await child.exited;
          children.delete(child);
          closeSync(log);
          console.error(`${name.padEnd(14)} ${phase} ${code ? `FAILED, see ${out}/${name}.log` : "ok"}`);
          return code === 0;
        },
        () => world(name),
      ),
    ),
  );
  const total_ms = Math.round(performance.now() - began);
  const leaked = leaks([...ids]);
  const passed = results.every((r) => r.ok) && !leaked.length && !stopping;
  console.log(table(results, total_ms));
  if (leaked.length) console.error("Leaked resources:\n" + leaked.join("\n"));
  const summary = { passed, build_sha: sha(), project, pool: sharedPool, slot: +slot, build_ms: built, total_ms, lanes: results, leaked };
  writeFileSync(out + "/summary.json", serialize(summary) + "\n");
  console.log(`Summary: ${out}/summary.json`);
  process.exitCode = passed ? 0 : 1;
}
