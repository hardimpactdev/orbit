import { writeFileSync } from "node:fs";
import { sha } from "./lib/candidates";
import { manage } from "./lib/world";
import { statePath } from "./lib/incus";
import { topology, type Topology } from "./lib/topology";
import { diagnostic, serialize } from "./lib/diagnostics";

export function parse([action, ...args]: string[]) {
  const usage = "usage: bun proofs/world.ts up --topology NAME | reset | attest | down [--state FILE]";
  if (!["up", "reset", "attest", "down"].includes(action)) throw Error(usage);
  let name: Topology | undefined, path: string | undefined;
  while (args.length) {
    const flag = args.shift(),
      value = args.shift();
    if (!value || value.startsWith("-")) throw Error(usage);
    if (flag === "--topology" && action === "up" && !name) name = topology(value);
    else if (flag === "--state" && !path) path = value;
    else throw Error(usage);
  }
  if (action === "up" && !name) throw Error(usage);
  return { action, path: path ?? statePath, topology: name };
}

if (import.meta.main) {
  const { action, path, topology } = parse(Bun.argv.slice(2));
  try {
    console.log(serialize(await manage(action, path, topology)));
  } catch (error) {
    console.error(diagnostic(error));
    if (action !== "down" && process.env.WORLD_RECEIPT) {
      writeFileSync(
        process.env.WORLD_RECEIPT,
        serialize({
          passed: false,
          build_sha: sha(),
          action,
          topology,
          error,
          outcomes: [],
        }),
        { flag: "wx", mode: 0o600 },
      );
    }
    process.exitCode = 1;
  }
}
