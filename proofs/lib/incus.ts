import { readFileSync } from "node:fs";

export const memory = { gateway: 768, "app-dev": 1024, allowed: 512, denied: 512 };
export type Guest = keyof typeof memory;
export const guests = Object.keys(memory) as Guest[];
export type World = {
  id: string;
  build_sha: string;
  candidates: Record<string, string>;
  ips: Record<Guest, string>;
  WORLD_API_URL: string;
  attestation_digest?: string;
};

export const statePath = process.env.WORLD_STATE || "/tmp/orbit-proof.json";
export function readWorld(path = statePath): World {
  const w = JSON.parse(readFileSync(path, "utf8"));
  if (!/^op[0-9a-f]{12}$/.test(w.id)) throw Error("invalid world identifier");
  return w;
}

// Never echo arguments, stdin or child output on error (including curl grants).
export function command(args: string[], input = "", seconds = 30) {
  const p = Bun.spawnSync(["timeout", "-k", "5", String(seconds), ...args], {
    stdin: Buffer.from(input),
    stderr: "pipe",
    stdout: "pipe",
  });
  if (!p.success) {
    const label = args[0] === "incus" ? "incus " + args[1] : args[0];
    throw Error(`${label} failed (${p.exitCode})`);
  }
  return p.stdout.toString().trim();
}
export const incus = (...args: string[]) => command(["incus", ...args], "", 240);
export function exec(w: World, guest: Guest, args: string[], input = "", seconds = 30) {
  return command(["incus", "exec", w.id + "-" + guest, "-T", "--", ...args], input, seconds);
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
