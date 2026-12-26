import { existsSync, readFileSync } from "node:fs";
import { command } from "./incus";

// The release every Orbit broker runs, from the one place that pins it.
export function pinnedNats(source = readFileSync("crates/proto/src/nats.rs", "utf8")) {
  const version = /^pub const NATS_SERVER_VERSION: &str = "(\d+\.\d+\.\d+)";$/m.exec(source)?.[1];
  if (!version) throw Error("crates/proto/src/nats.rs pins no nats-server version");
  return version;
}

// A named binary decides, then the host's Orbit runtime, then PATH. The first one found must be
// the pinned release: an older one elsewhere on PATH would put another broker into every world.
export const runtimeNats = "/opt/orbit-runtime/bin/nats-server";
export function natsServer(
  env: Record<string, string | undefined> = process.env,
  exists = existsSync,
  which: (name: string) => string | null = Bun.which,
  run = command,
) {
  const path = env.ORBIT_TEST_NATS_SERVER || (exists(runtimeNats) ? runtimeNats : which("nats-server"));
  const pinned = pinnedNats();
  if (!path) throw Error(`no nats-server found, install ${pinned} or set ORBIT_TEST_NATS_SERVER`);
  const found = run([path, "-v"]);
  if (found !== "nats-server: v" + pinned)
    throw Error(`${path} is "${found}", but Orbit pins nats-server ${pinned}. Set ORBIT_TEST_NATS_SERVER to that release`);
  return path;
}
