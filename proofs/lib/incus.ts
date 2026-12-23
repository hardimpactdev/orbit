import { readFileSync } from "node:fs";

import { spec, type Guest, type Topology } from "./topology";
import { scrub } from "./diagnostics";
export type { Guest };
export const nested = (w: World) => !!spec(w).pools;
export const members = (w: World) => Object.keys(spec(w).memory) as Guest[];
export type World = {
  id: string;
  build_sha: string;
  candidates: Record<string, string>;
  topology: Topology;
  commits?: Record<import("../instance/fixtures").Revision, string>;
  release?: import("./candidates").Release;
  ips: Record<Guest, string>;
  WORLD_API_URL: string;
  attestation_digest?: string;
  runner_forwarding?: boolean;
};

export const statePath = process.env.WORLD_STATE || "/tmp/orbit-proof.json";
export function readWorld(path = statePath): World {
  const w = JSON.parse(readFileSync(path, "utf8"));
  if (!/^op[0-9a-f]{12}$/.test(w.id)) throw Error("invalid world identifier");
  if (!!w.release !== !!spec(w).managed) throw Error("invalid world build");
  return w;
}

type Step = { guest: Guest; phase: string };
export function command(args: string[], input = "", seconds = 30, step?: Step) {
  const p = Bun.spawnSync(["timeout", "-k", "5", String(seconds), ...args], {
    stdin: Buffer.from(input),
    maxBuffer: 8 * 1024 * 1024,
    stderr: "pipe",
    stdout: "pipe",
  });
  if (!p.success) {
    const label = step ? step.guest + " " + step.phase : args[0] === "incus" ? "incus " + args[1] : args[0];
    const stderr = scrub(p.stderr.toString()).trim().slice(-4096);
    throw Error(`${label} failed (${p.exitCode}): ${stderr}`);
  }
  return p.stdout.toString().trim();
}
export const incus = (...args: string[]) => command(["incus", ...args], "", 240);
function guestCommand(w: World, guest: Guest, args: string[]) {
  return ["incus", "exec", w.id + "-" + guest, "-T", "--", ...args];
}
export function exec(w: World, guest: Guest, args: string[], input = "", seconds = 30) {
  const tool = args[0];
  const phase =
    tool === "bash"
      ? "script"
      : tool === "curl" || tool === "incus" || tool === "systemctl" || tool === "nft"
        ? tool
        : "command";
  return command(guestCommand(w, guest, args), input, seconds, { guest, phase });
}
export function installPackages(w: World, guest: Guest, packages: string[]) {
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
  command(guestCommand(w, guest, update), "", 180, { guest, phase: "apt update" });
  command(guestCommand(w, guest, install), "", 360, { guest, phase: "apt install" });
}
export function script(w: World, guest: Guest, source: string, seconds = 30) {
  return exec(w, guest, ["bash", "-eu", "-o", "pipefail", "-s"], source, seconds);
}

export async function until(label: string, seconds: number, check: () => boolean, retryErrors = false) {
  let cause;
  const deadline = performance.now() + seconds * 1000;
  do {
    try {
      if (check()) return;
    } catch (error) {
      if (!retryErrors) throw error;
      cause = error;
    }
    await Bun.sleep(500);
  } while (performance.now() < deadline);
  throw Error(label + " timed out", { cause });
}
