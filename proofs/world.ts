import { manage } from "./lib/world";
import { statePath } from "./lib/incus";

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
  console.log(JSON.stringify(await manage(action, path)));
}
