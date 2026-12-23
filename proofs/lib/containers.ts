import { isIPv4 } from "node:net";
import { command, exec, script, type World } from "./incus";
import type { App } from "./topology";

export const project = (prod: boolean) => (prod ? "orbit-releases" : "orbit-instances");
const releases = ["--project", project(true)];

export function inventory(w: World, node: App, prod: boolean) {
  const list = sampleInventory(w, node, prod);
  if (list === null) throw Error(node + " incomplete Incus inventory");
  return list;
}

export function sampleInventory(w: World, node: App, prod: boolean) {
  const list = exec(w, node, ["incus", "list", "--project", project(prod), "--format=json"]);
  return parseInventory(list);
}

export function parseInventory(list: string) {
  const rows = JSON.parse(list) as any[];
  // During a power transition Incus can return a row without its maps.
  // Only the bounded observer can wait for another sample. Never drop a
  // partial row, which could make a project look empty during cleanup.
  if (
    !Array.isArray(rows) ||
    rows.some(
      (c) =>
        !c?.name || !c.status || c.status === "Unknown" || c.config == null || c.expanded_devices == null,
    )
  )
    return null;
  return rows
    .map((c) => ({
      name: c.name as string,
      status: c.status as string,
      address: (c.state?.network?.eth0?.addresses?.find((ip: any) => ip.family === "inet")?.address ??
        null) as string | null,
      autostart: c.config["boot.autostart"] ?? null,
      commit: c.config["user.orbit.release.commit"] ?? null,
      artifact: c.config["user.orbit.release.artifact"] ?? null,
      deployment: c.config["user.orbit.release.operation"] ?? null,
      shared: c.expanded_devices.shared?.path === "/srv/shared" ? c.expanded_devices.shared.source : null,
    }))
    .sort((a, b) => a.name.localeCompare(b.name));
}

export type Container = ReturnType<typeof inventory>[number];

export function snapshots(w: World, node: App, id: number): string[] {
  const list = exec(w, node, [
    "incus",
    "snapshot",
    "list",
    ...releases,
    "prepare-instance-" + id,
    "--columns=n",
    "--format=csv",
  ]);
  return list ? list.split("\n") : [];
}

export function backend(w: World, node: App, container: Container, domain: string, path: "/" | "/up") {
  const { address, name } = container;
  if (!address || !isIPv4(address) || !/^instance-\d+-[0-9a-f]{12}$/.test(name))
    throw Error("invalid container address or name");
  const head = exec(w, node, [
    "incus",
    "exec",
    ...releases,
    name,
    "--",
    "git",
    "-c",
    "safe.directory=/srv/workspace",
    "-C",
    "/srv/workspace",
    "rev-parse",
    "HEAD",
  ]);
  const response = script(
    w,
    node,
    `
body=$(mktemp)
trap 'rm -f "$body"' EXIT
curl -qsS --noproxy '*' -H 'Host: ${domain}' --max-time 3 --max-filesize 4096 \
  -w '%{http_code} ' -o "$body" http://${address}:8080${path}
sha256sum "$body"
`,
  );
  const [status, body_sha256] = response.split(" ");
  return { ...container, head, path, status_code: +status, body_sha256, at: Date.now() };
}

export function capacity(w: World, node: App) {
  const [available, size, free] = script(
    w,
    node,
    `
awk '$1 == "MemAvailable:" {print $2}' /proc/meminfo
df -B1 --output=size,avail /var/lib/orbit/release-pool | tail -1
`,
  )
    .split(/\s+/)
    .map(Number);
  const backing = Number(command(["df", "-B1", "--output=avail", "/var/lib/incus"]).split("\n").at(-1));
  const resources = { available: available * 1024, size, free, backing };
  // The product owns build memory admission. Check the actual pool and its backing filesystem.
  if (!(available > 0 && size >= free && free >= Math.max(2 ** 30, size / 10) && backing >= 2 ** 30))
    throw Error("insufficient release capacity " + JSON.stringify(resources));
  return resources;
}
