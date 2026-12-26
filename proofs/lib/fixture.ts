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

// Read, or change, the JetStream store of the world's own broker.
export const broker = (w: World, ...args: string[]) =>
  JSON.parse(exec(w, "gateway", ["python3", "-I", fixture(w, "gateway", "nats_observations.py"), ...args], "", 60));

// A service that answers what a proof tells it to and lists what it was asked.
export type Routes = Record<string, { status?: number; body?: unknown; headers?: Record<string, string> }>;
export function stub(w: World, guest: Guest, name: string, port: number, routes: Routes) {
  const file = `${fixtures}/${name}.json`;
  const script = fixture(w, guest, "stub.py");
  // Replaced whole, since the service reads it for every request.
  const answer = (next: Routes) => {
    exec(w, guest, ["tee", file + ".next"], JSON.stringify(next));
    exec(w, guest, ["mv", file + ".next", file]);
  };
  answer(routes);
  daemon(w, guest, "proof-" + name, port, `python3 -I ${script} ${port} ${file}`);
  const requests = (): { method: string; path: string }[] => ask(w, guest, `http://127.0.0.1:${port}/__stub/requests`).requests;
  return { url: `http://${w.ips[guest]}:${port}`, port, answer, requests };
}

// A unit that listens on `port` when this returns. For a script that cannot tell systemd so itself.
export function daemon(w: World, guest: Guest, unit: string, port: number, command: string) {
  script(
    w,
    guest,
    `systemd-run --quiet --collect --unit=${unit} ${command}
for i in {1..100}; do
  if (exec 3<>/dev/tcp/127.0.0.1/${port}) 2>/dev/null; then exit 0; fi
  sleep 0.1
done
journalctl -u ${unit} -o cat --no-pager | tail -5 >&2
exit 1`,
    20,
  );
}
export const ask = (w: World, guest: Guest, url: string) =>
  JSON.parse(exec(w, guest, ["curl", "-qfsS", "--noproxy", "*", "--max-time", "10", url]));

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
