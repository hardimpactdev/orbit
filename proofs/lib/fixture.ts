import { readFileSync } from "node:fs";
import { client, commandAsync, exec, execAsync, script, type Guest, type World } from "./incus";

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

// The PHP applications and the tool that serves them from an Instance. A golden world keeps
// both, and every package their locks name, so no proof downloads one.
export const phpApps = "/var/lib/proof-php";
const phpTool = (args: string[]) => ["python3", "-I", phpApps + "/php-bridge/php_bridge_http_fixture.py", ...args];
export async function phpPackages(w: World, node: Guest) {
  script(w, node, "install -d -m755 " + phpApps);
  const target = `${w.id}-${node}${phpApps}/`;
  await commandAsync(client("file", "push", "--quiet", "--recursive", "proofs/fixtures/php-bridge", target), "PHP applications");
  await execAsync(w, node, phpTool(["cache", phpApps + "/cache"]), "", 600);
}

// One command of the tool against an Instance's container. It answers facts and digests only,
// and names what is wrong instead of failing, so that the receipt holds both.
export async function php(w: World, node: Guest, command: "stage" | "check" | "stop", app: "laravel" | "symfony", container: string) {
  const args = phpTool([command, app, container, ...(command === "stage" ? [phpApps + "/cache"] : [])]);
  return JSON.parse(await execAsync(w, node, ["sh", "-c", '"$@" || test $? = 1', "php", ...args], "", 420));
}
