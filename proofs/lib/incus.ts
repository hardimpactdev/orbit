import { execFile } from "node:child_process";
import { readFileSync } from "node:fs";

import { spec, type Guest, type Topology } from "./topology";
import { scrub } from "./diagnostics";
export type { Guest };
export const nested = (w: World) => !!spec(w).pools;
export const members = (w: World) => Object.keys(spec(w).memory) as Guest[];
export const isMachine = (w: World, guest: Guest) => !!spec(w).machines?.includes(guest);
// A machine is made, cloned and reset with its world, but only a proof ever starts it.
export const running = (w: World) => members(w).filter((g) => !isMachine(w, g));
export type World = {
  id: string;
  build_sha: string;
  image_fingerprint: string;
  machine_fingerprint?: string;
  candidates: Record<string, string>;
  topology: Topology;
  commits?: Record<import("../instance/fixtures").Revision, string>;
  connServer?: { commit: string; sha256: string };
  release?: import("./candidates").Release;
  ips: Record<Guest, string>;
  WORLD_API_URL: string;
  attestation_digest?: string;
  runner_forwarding?: boolean;
  // Where the guests live. Absent fields mean Incus's default project and a
  // disposable pool named after the world.
  project?: string;
  pool?: string;
  // Fixed bridge address and recipe key of the golden template, when there is one.
  cidr?: string;
  slot?: number;
  golden?: string;
  phases?: Record<string, number>;
};

export const project = process.env.ORBIT_PROOF_PROJECT || "default";
export const sharedPool = process.env.ORBIT_PROOF_POOL || undefined;
// A host that is itself an Incus container has no loop devices, cannot shift a volume's owners and has fewer IDs to give.
// It names a folder of its Btrfs filesystem for the pools instead.
export const poolFolder = process.env.ORBIT_PROOF_POOL_FOLDER || undefined;
export const poolOf = (w: World) => w.pool ?? w.id;
// App volumes always live on Btrfs, as subvolumes. A golden topology keeps one
// such pool per slot, which only one world at a time can use. Block volumes on the
// shared ZFS pool would do too, but removing a zvol that is still open blocks every
// other zvol change on that zpool, including those of unrelated Incus projects.
export const volumePool = (w: Pick<World, "id" | "topology" | "slot" | "cidr">) =>
  w.cidr ? `golden-${w.topology}-${w.slot ?? 0}` : w.id;
// Every client call names its project. The host's active project is never read or
// changed. Only `query` refuses the flag, so its paths carry the project instead.
export const client = (...args: string[]) =>
  args[0] === "query" ? ["incus", ...args] : ["incus", "--project", project, ...args];
export const scoped = (path: string) => path + (path.includes("?") ? "&" : "?") + "project=" + project;

export const statePath = process.env.WORLD_STATE || "/tmp/orbit-proof.json";
export function readWorld(path = statePath): World {
  const w = JSON.parse(readFileSync(path, "utf8"));
  if (!/^op[0-9a-f]{12}$/.test(w.id)) throw Error("invalid world identifier");
  if (!!w.release !== !!spec(w).managed) throw Error("invalid world build");
  if ((w.project ?? "default") !== project)
    throw Error(`world belongs to Incus project ${w.project ?? "default"}, set ORBIT_PROOF_PROJECT`);
  return w;
}

type Step = { guest: Guest; phase: string };
function failure(label: string, code: unknown, stderr: string) {
  return Error(`${label} failed (${code}): ${scrub(stderr).trim().slice(-4096)}`);
}

// Independent work that may overlap. Never propagate execFile's error, which
// includes the command line and unredacted stderr.
export function commandAsync(args: string[], label: string, seconds = 240, input = "") {
  return new Promise<string>((resolve, reject) => {
    const child = execFile(
      "timeout",
      ["-k", "5", String(seconds), ...args],
      { maxBuffer: 8 * 1024 * 1024 },
      (error, stdout, stderr) => {
        if (error) reject(failure(label, error.code, stderr));
        else resolve(stdout.trim());
      },
    );
    // A child that exits before reading its input reports through its own status.
    child.stdin?.on("error", () => {});
    child.stdin?.end(input);
  });
}
export const incusAsync = (...args: string[]) => commandAsync(client(...args), "incus " + args[0]);
export async function guestStep(guest: Guest, phase: string, args: string[], seconds: number) {
  await commandAsync(args, guest + " " + phase, seconds);
}
export async function post(path: string, body: object) {
  await incusAsync("query", "-X", "POST", "--wait", "-d", JSON.stringify(body), scoped(path));
}

// Let every sibling finish before a failure can start teardown.
export async function settle<T>(work: Promise<T>[], errors: unknown[] = [], message = "world setup failed") {
  const values: T[] = [];
  for (const result of await Promise.allSettled(work))
    if (result.status === "rejected") errors.push(result.reason);
    else values.push(result.value);
  if (errors.length) throw new AggregateError(errors, message);
  return values;
}

export function command(args: string[], input = "", seconds = 30, step?: Step) {
  const p = Bun.spawnSync(["timeout", "-k", "5", String(seconds), ...args], {
    stdin: Buffer.from(input),
    maxBuffer: 8 * 1024 * 1024,
    stderr: "pipe",
    stdout: "pipe",
  });
  if (!p.success) {
    const label = step ? step.guest + " " + step.phase : args[0] === "incus" ? "incus " + args[args[1] === "--project" ? 3 : 1] : args[0];
    throw failure(label, p.exitCode, p.stderr.toString());
  }
  return p.stdout.toString().trim();
}
export const incus = (...args: string[]) => command(client(...args), "", 240);
// Incus 7.0.2 panics, and takes every other project's sessions with it, when a command
// ends before the client's control socket is connected. The daemon starts the command
// without waiting for that socket, so a quick one on a busy host can win. The client sends
// input only once all its sockets are up. So no command starts before a first line arrives.
export const gate = ["sh", "-c", 'IFS= read -r _ && exec "$@"', "proof"];
function guestCommand(w: World, guest: Guest, args: string[]) {
  return client("exec", w.id + "-" + guest, "-T", "--", ...gate, ...args);
}
export const opened = (input: string) => "\n" + input;
// The gate cannot help when the daemon fails to start the command at all, which also ends
// the operation at once. A machine does that until its agent runs. So ask the daemon, which
// knows its processes only through the agent, and never try a command to find out.
type State = { processes?: number; network?: Record<string, { addresses?: { address: string }[] }> | null };
// The agent also names the machine's interface as the machine does, which is not eth0.
export const awake = (state: State, address: string) =>
  (state.processes ?? -1) > 0 &&
  Object.values(state.network ?? {}).some((nic) => nic.addresses?.some((a) => a.address === address));
// The only way a proof starts a guest: it returns once the guest can take a command.
export async function boot(
  w: World,
  guest: Guest,
  seconds = 90,
  run = (...args: string[]) => commandAsync(client(...args), guest + " " + args[0]),
) {
  const name = w.id + "-" + guest;
  await run("start", name);
  const state = async () => JSON.parse(await run("query", scoped(`/1.0/instances/${name}/state`)));
  await until(guest + " address", seconds, async () => awake(await state(), w.ips[guest]), true);
}
export function exec(w: World, guest: Guest, args: string[], input = "", seconds = 30) {
  const tool = args[0];
  const phase =
    tool === "bash"
      ? "script"
      : tool === "curl" || tool === "incus" || tool === "systemctl" || tool === "nft"
        ? tool
        : "command";
  return command(guestCommand(w, guest, args), opened(input), seconds, { guest, phase });
}
export async function installPackages(w: World, guest: Guest, packages: string[]) {
  const apt = [
    "env",
    "DEBIAN_FRONTEND=noninteractive",
    "LC_ALL=C",
    "apt-get",
    "-o",
    "Acquire::ForceIPv4=true",
    "-o",
    "Acquire::http::Timeout=15",
    "-o",
    "DPkg::Lock::Timeout=120",
  ];
  const update = [...apt, "-o", "APT::Update::Error-Mode=any", "update"];
  const install = [...apt, "install", "-y", "--no-install-recommends", ...packages];
  await commandAsync(guestCommand(w, guest, update), guest + " apt update", 180, opened(""));
  await commandAsync(guestCommand(w, guest, install), guest + " apt install", 360, opened(""));
}
export function execAsync(w: World, guest: Guest, args: string[], input = "", seconds = 30) {
  return commandAsync(guestCommand(w, guest, args), guest + " command", seconds, opened(input));
}
export function script(w: World, guest: Guest, source: string, seconds = 30) {
  return exec(w, guest, ["bash", "-eu", "-o", "pipefail", "-s"], source, seconds);
}

export async function until(label: string, seconds: number, check: () => boolean | Promise<boolean>, retryErrors = false) {
  let cause;
  const deadline = performance.now() + seconds * 1000;
  do {
    try {
      if (await check()) return;
    } catch (error) {
      if (!retryErrors) throw error;
      cause = error;
    }
    await Bun.sleep(100);
  } while (performance.now() < deadline);
  throw Error(label + " timed out", { cause });
}

// Free bytes behind the guests' disks: the filesystem that holds directories and
// loop files, and the shared pool when there is one.
export function backingFree(w: World) {
  const host = Number(command(["df", "-B1", "--output=avail", "/var/lib/incus"]).split("\n").at(-1));
  if (!w.pool) return host;
  const { space } = JSON.parse(incus("query", "/1.0/storage-pools/" + w.pool + "/resources"));
  return Math.min(host, Number(space.total) - Number(space.used ?? 0));
}
