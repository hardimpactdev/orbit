import { readFileSync } from "node:fs";
import { exec, script, type Guest, type World } from "./incus";

export const fixtures = "/run/proof-fixtures";

// Put one of proofs/fixtures' scripts into a guest. /run goes away with the next reset.
export function fixture(w: World, guest: Guest, name: string) {
  script(w, guest, `install -d -m700 ${fixtures}`);
  exec(w, guest, ["tee", `${fixtures}/${name}`], readFileSync("proofs/fixtures/" + name, "utf8"));
  return `${fixtures}/${name}`;
}

// Run a script as a unit that tells systemd once it serves.
export function serve(w: World, guest: Guest, unit: string, command: string, properties: string[] = []) {
  const more = properties.map((p) => ` -p ${p}`).join("");
  script(w, guest, `systemd-run --quiet --collect --unit=${unit} -p Type=notify -p TimeoutStartSec=15${more} ${command}`, 20);
}
