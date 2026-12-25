// Run live proofs side by side, one disposable world per topology.
import { mkdirSync, mkdtempSync, openSync, closeSync, readFileSync, writeFileSync, existsSync } from "node:fs";
import { tmpdir } from "node:os";
import { resolveStation } from "./lib/apps";
import { checkHost, enabled as golden } from "./lib/golden";
import { bin, sha, verifiedBuild } from "./lib/candidates";
import { diagnostic, serialize } from "./lib/diagnostics";
import { command, incus, project, scoped, sharedPool, type World } from "./lib/incus";
import { hosts, spec, worlds, type Topology } from "./lib/topology";

// A lifecycle proof covers several operations. It names their charts in `covers`.
export type Proof = { test: string; chart: string; covers?: string[]; seconds: number };
// One lane is one world. Its proofs run in order with a reset between them.
// Longest first, so the table starts with the lane that sets the total.
// `seconds` is a warm run's length, which only balances shards.
export const lanes: Record<Topology, Proof[]> = {
  control: [
    {
      test: "node/converge",
      chart: "node/converge",
      covers: [
        "node/role-list",
        "node/role-add",
        "node/role-remove",
        "node/maintenance",
        "node/maintenance-receipts",
        "operation/list",
        "operation/show",
      ],
      seconds: 215,
    },
    {
      test: "node/lifecycle",
      chart: "node/show",
      covers: [
        "node/add",
        "node/self-enroll",
        "node/list",
        "node/update",
        "node/access-add",
        "node/access-remove",
        "node/action",
        "node/doctor",
        "node/agent-remove",
        "node/remove",
      ],
      seconds: 120,
    },
    {
      test: "gateway/release-deploy",
      chart: "gateway/release-deploy",
      covers: ["gateway/status"],
      seconds: 110,
    },
    { test: "vpn/lifecycle", chart: "vpn/manage", covers: ["node/update"], seconds: 90 },
    {
      test: "firewall-rule/lifecycle",
      chart: "firewall-rule/create",
      covers: ["firewall-rule/destroy", "firewall-rule/list"],
      seconds: 80,
    },
  ],
  "transfer-prod": [{ test: "instance/transfer-prod", chart: "instance/transfer", seconds: 220 }],
  deploy: [{ test: "instance/deploy", chart: "instance/deploy-production", seconds: 175 }],
  "transfer-dev": [{ test: "instance/transfer-dev", chart: "instance/transfer", seconds: 115 }],
};

export type Pick = { topology: Topology; proof: Proof };
export const everyProof = () =>
  (Object.keys(lanes) as Topology[]).flatMap((topology) => lanes[topology].map((proof) => ({ topology, proof })));

// Lanes of one shard run side by side, so its longest lane decides how long it takes.
// A world costs a clone and a teardown, and each further proof on it a reset.
const WORLD = 30;
const RESET = 10;
export function shard(picks: Pick[], index: number, total: number): Pick[] {
  if (total > picks.length) throw Error(`only ${picks.length} proofs to split into ${total} shards`);
  const shards = Array.from({ length: total }, () => ({ lanes: new Map<Topology, number>(), picks: [] as Pick[] }));
  const heaviest = [...picks].sort(
    (a, b) => b.proof.seconds - a.proof.seconds || (a.proof.test < b.proof.test ? -1 : 1),
  );
  for (const pick of heaviest) {
    const options = shards.map((to) => {
      const lane = to.lanes.get(pick.topology);
      const length = pick.proof.seconds + (lane === undefined ? WORLD : lane + RESET);
      const others = [...to.lanes.values()];
      return { to, length, longest: Math.max(length, ...others), work: others.reduce((sum, n) => sum + n, length) };
    });
    const [best] = options.sort((a, b) => a.longest - b.longest || a.work - b.work);
    best.to.lanes.set(pick.topology, best.length);
    best.to.picks.push(pick);
  }
  const mine = new Set(shards[index - 1].picks);
  return picks.filter((pick) => mine.has(pick));
}

export type Phase = { name: string; ms: number; ok: boolean };
export type Lane = { name: Topology; ok: boolean; ms: number; phases: Phase[]; up?: World["phases"] };

const usage =
  "usage: bun proofs/run.ts [TOPOLOGY ...] [--world a|b|c|all] [--only NAME[,NAME...]] [--shard INDEX/TOTAL] [--slot 0-9] [--out DIR]";
export function parse(args: string[]) {
  const topologies = new Set<Topology>();
  const flags: Record<string, string> = {};
  const isTopology = (name: string): name is Topology => Object.hasOwn(lanes, name);
  for (args = [...args]; args.length; ) {
    const arg = args.shift()!;
    if (isTopology(arg) && !topologies.has(arg)) {
      topologies.add(arg);
      continue;
    }
    const value = args.shift();
    if (!/^--(world|only|shard|slot|out)$/.test(arg) || flags[arg] || !value || value.startsWith("-"))
      throw Error(usage);
    flags[arg] = value;
  }
  const { "--world": world, "--only": only, "--shard": part, "--slot": slot = "0", "--out": out } = flags;
  if (!/^\d$/.test(slot)) throw Error(usage);
  if (world) {
    if (topologies.size) throw Error(usage);
    const named = isTopology(world) ? [world] : Object.hasOwn(worlds, world) ? worlds[world as keyof typeof worlds] : [];
    if (!named.length && world !== "all") throw Error(usage);
    for (const name of named) topologies.add(name);
  }
  let picks = everyProof().filter(({ topology }) => !topologies.size || topologies.has(topology));
  if (only) {
    const wanted = only.split(",");
    for (const name of wanted)
      if (!name || !picks.some(({ proof }) => proof.test.includes(name))) throw Error(`no proof matches "${name}"`);
    picks = picks.filter(({ proof }) => wanted.some((name) => proof.test.includes(name)));
  }
  if (part) {
    const [, index, total] = /^([1-9]\d*)\/([1-9]\d*)$/.exec(part) ?? [];
    if (!total || +index > +total) throw Error(usage);
    picks = shard(picks, +index, +total);
  }
  const selected: Partial<Record<Topology, Proof[]>> = {};
  for (const { topology, proof } of picks) (selected[topology] ??= []).push(proof);
  return { selected, names: Object.keys(selected) as Topology[], slot, out };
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

function ensureImage(alias: string, ...kind: string[]) {
  const read = () => JSON.parse(incus("query", scoped("/1.0/images/aliases/" + alias))).target as string;
  try {
    return read();
  } catch {
    console.error("Importing images:ubuntu/26.04 as " + alias);
    incus("image", "copy", "images:ubuntu/26.04", "local:", ...kind, "--alias", alias, "--target-project", project);
    return read();
  }
}

if (import.meta.main) {
  const { selected, names, slot, out: requested } = parse(Bun.argv.slice(2));
  checkHost();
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
    WORLD_IMAGE_FINGERPRINT: process.env.WORLD_IMAGE_FINGERPRINT || ensureImage("proof-base"),
  };
  if (names.some((topology) => spec({ topology }).machines))
    env.WORLD_MACHINE_FINGERPRINT ||= ensureImage("proof-machine", "--vm");
  // One pin for every lane, even if a newer Station is published meanwhile. Golden
  // worlds bring their own.
  if (!golden && names.some((topology) => hosts({ topology }))) {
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
        selected[name]!,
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
