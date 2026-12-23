import { isIPv4 } from "node:net";
import { command, exec, script, type World } from "./incus";
import { domain } from "./https";

type ProductionNode = "app-prod" | "app-a" | "app-b";
const project = ["--project", "orbit-releases"];

export type Container = {
  name: string;
  status: string;
  address: string | null;
  operation?: string;
  commit?: string;
  artifact?: string;
};
export function containers(w: World, node: ProductionNode = "app-prod"): Container[] {
  const list = exec(w, node, ["incus", "list", ...project, "--format=json"]);
  return JSON.parse(list).map((c: any) => ({
    name: c.name,
    status: c.status,
    operation: c.config["user.orbit.release.operation"],
    commit: c.config["user.orbit.release.commit"],
    artifact: c.config["user.orbit.release.artifact"],
    address:
      c.state?.network?.eth0?.addresses.find((ip: any) => ip.family === "inet")?.address ?? null,
  }));
}

export function snapshots(w: World, id: number): string[] {
  const list = exec(w, "app-prod", [
    "incus",
    "snapshot",
    "list",
    ...project,
    "prepare-instance-" + id,
    "--columns=n",
    "--format=csv",
  ]);
  return list ? list.split("\n") : [];
}

export function backend(w: World, container: Container, path: "/" | "/up") {
  const { address, name } = container;
  if (!address || !isIPv4(address) || !/^instance-\d+-[0-9a-f]{12}$/.test(name))
    throw Error("invalid container address or name");
  const head = exec(w, "app-prod", [
    "incus",
    "exec",
    ...project,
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
    "app-prod",
    `
body=$(mktemp)
trap 'rm -f "$body"' EXIT
curl -qs --noproxy '*' -H 'Host: ${domain}' --max-time 3 --max-filesize 4096 \
  -w '%{http_code} ' -o "$body" http://${address}:8080${path}
sha256sum "$body"
`,
  );
  const [status, body_sha256] = response.split(" ");
  return { ...container, head, path, status_code: +status, body_sha256, at: Date.now() };
}

function charge(w: World, node: ProductionNode, c?: Container) {
  if (!c || c.status === "Stopped") return null;
  if (!/^(prepare-)?instance-\d+(-[a-f0-9]{12})?$/.test(c.name)) throw Error("bad cgroup name");
  const [current, active, inactive, swap] = script(
    w,
    node,
    `
cd /sys/fs/cgroup/lxc.payload.orbit-releases_${c.name}
cat memory.current
awk '$1 == "active_file" {print $2}' memory.stat
awk '$1 == "inactive_file" {print $2}' memory.stat
cat memory.swap.current
`,
  )
    .split("\n")
    .map(Number);
  return { name: c.name, current, active, inactive, swap };
}

export function capacity(
  w: World,
  id: number,
  live: string | null,
  node: ProductionNode = "app-prod",
) {
  const list = containers(w, node);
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
  return {
    available: available * 1024,
    size,
    free,
    backing: Number(command(["df", "-B1", "--output=avail", "/var/lib/incus"]).split("\n").at(-1)),
    preparation: charge(
      w,
      node,
      list.find((c) => c.name === "prepare-instance-" + id),
    ),
    live: charge(
      w,
      node,
      list.find((c) => c.name === live),
    ),
  };
}
