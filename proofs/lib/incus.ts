import { readFileSync } from "node:fs";

export const memory = { gateway: 768, "app-dev": 1024, allowed: 512, denied: 512 };
export const deployMemory = { gateway: 1024, "app-dev": 4096, "app-prod": 6144, allowed: 512 };
export type Guest = keyof typeof memory | keyof typeof deployMemory;
export const members = (w: World) => w.deploy ? Object.keys(deployMemory) as Guest[] : guests;
export const guests = Object.keys(memory) as Guest[];
export type World = {
  id: string;
  build_sha: string;
  candidates: Record<string, string>;
  deploy?: boolean;
  commits?: Record<import("./apps").Revision, string>;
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
  return w;
}

// APT exits 100 for unrelated failures. Emit only a fixed category, never
// the failing URL, proxy credentials, package output or guest environment.
function aptIssue(output: string) {
  if (/resolving|could not resolve/i.test(output)) return "DNS";
  if (/could not get lock|unable to acquire.*lock/i.test(output)) return "lock";
  if (/does not have a Release file/i.test(output)) return "missing release";
  if (/not signed|signature|NO_PUBKEY/i.test(output)) return "signature";
  if (/unable to locate package|no installation candidate/i.test(output))
    return "package unavailable";
  if (/failed to fetch|could not connect|connection (failed|timed out)/i.test(output))
    return "download";
  if (/dpkg: error/i.test(output)) return "dpkg";
  return "unclassified";
}

type AptStep = { guest: Guest; phase: "update" | "install" };

export class AptFailure extends Error {
  constructor(readonly fact: AptStep & { exit_code: number | null; issue: string }) {
    super(`${fact.guest} apt ${fact.phase} failed (${fact.exit_code}, ${fact.issue})`);
  }
}

// Never echo arguments, stdin or child output on error (including curl grants).
export function command(args: string[], input = "", seconds = 30, apt?: AptStep) {
  const p = Bun.spawnSync(["timeout", "-k", "5", String(seconds), ...args], {
    stdin: Buffer.from(input),
    maxBuffer: 8 * 1024 * 1024,
    stderr: "pipe",
    stdout: "pipe",
  });
  if (!p.success) {
    if (apt) {
      const issue = aptIssue(p.stderr.toString() + "\n" + p.stdout.toString());
      throw new AptFailure({ guest: apt.guest, phase: apt.phase, exit_code: p.exitCode, issue });
    }
    const label = args[0] === "incus" ? "incus " + args[1] : args[0];
    throw Error(`${label} failed (${p.exitCode})`);
  }
  return p.stdout.toString().trim();
}
export const incus = (...args: string[]) => command(["incus", ...args], "", 240);
function guestCommand(w: World, guest: Guest, args: string[]) {
  return ["incus", "exec", w.id + "-" + guest, "-T", "--", ...args];
}
export function exec(w: World, guest: Guest, args: string[], input = "", seconds = 30) {
  return command(guestCommand(w, guest, args), input, seconds);
}
export function installPackages(w: World, guest: Guest, packages: string[]) {
  const apt = [
    "env", "DEBIAN_FRONTEND=noninteractive", "LC_ALL=C", "apt-get",
    "-o", "Acquire::ForceIPv4=true",
    "-o", "Acquire::http::Timeout=15",
    "-o", "DPkg::Lock::Timeout=120",
  ];
  const update = [...apt, "-o", "APT::Update::Error-Mode=any", "update"];
  const install = [...apt, "install", "-y", "--no-install-recommends", ...packages];
  command(guestCommand(w, guest, update), "", 180, { guest, phase: "update" });
  command(guestCommand(w, guest, install), "", 360, { guest, phase: "install" });
}
export function script(w: World, guest: Guest, source: string, seconds = 30) {
  return exec(w, guest, ["bash", "-eu", "-o", "pipefail", "-s"], source, seconds);
}

export async function until(label: string, seconds: number, check: () => boolean) {
  const deadline = performance.now() + seconds * 1000;
  do {
    if (check()) return;
    await Bun.sleep(500);
  } while (performance.now() < deadline);
  throw Error(label + " timed out");
}
