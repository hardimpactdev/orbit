import { writeFileSync } from "node:fs";
import { sha } from "./lib/candidates";
import { manage } from "./lib/world";
import { AptFailure, ExecFailure, statePath } from "./lib/incus";

export function parse(args: string[]) {
  const [action, flag, path] = args;
  if (
    !["up", "reset", "attest", "down"].includes(action) ||
    !(
      args.length === 1 ||
      (args.length === 3 && flag === "--state" && path && !path.startsWith("-"))
    )
  )
    throw Error("usage: bun proofs/world.ts up|reset|attest|down [--state FILE]");
  return { action, path: path ?? statePath };
}

if (import.meta.main) {
  const { action, path } = parse(Bun.argv.slice(2));
  try {
    console.log(JSON.stringify(await manage(action, path)));
  } catch (error) {
    // The test never starts after failed setup. Preserve the observed failure
    // for the artifact step without claiming any traffic or chart outcomes.
    if (action !== "down" && process.env.WORLD_RECEIPT) {
      const failure = {
        passed: false,
        build_sha: sha(),
        failed_stage: action,
        facts:
          error instanceof AptFailure
            ? [{ apt: error.fact }]
            : error instanceof ExecFailure
              ? [{ exec: error.fact }]
              : [],
        outcomes: [],
      };
      writeFileSync(process.env.WORLD_RECEIPT, JSON.stringify(failure, null, 2), { flag: "wx" });
    }
    throw error;
  }
}
