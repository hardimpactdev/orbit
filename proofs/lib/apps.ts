import { existsSync, writeFileSync } from "node:fs";
import { command, incus, incusAsync, script, volumePool, type World } from "./incus";

import { appNodes, spec, type Node } from "./topology";
export const volumes = (w: Pick<World, "id" | "topology">, node: Node) =>
  (spec(w).pools?.[node] ?? []).map((path) => ({ path, volume: `${w.id}-${node}-${path}` }));
export const allVolumes = (w: Pick<World, "id" | "topology">) =>
  appNodes(w).flatMap((node) => volumes(w, node).map((v) => ({ ...v, node })));

export type ConnServerPin = { commit: string; sha256: string };

const COMMIT_RE = /^[0-9a-f]{40}$/;
const SHA256_RE = /^[0-9a-f]{64}$/;
const CONN_SERVER_ASSET_RE = /^conn-server-([0-9a-f]{40})-linux-x86_64\.tar\.gz$/;
const MAX_CONN_SERVER_BYTES = 256 * 1024 * 1024;
const MAX_SIDECAR_BYTES = 512;

export function validateConnServerPin(commit: string, sha256: string): ConnServerPin {
  if (!COMMIT_RE.test(commit)) throw Error(`invalid Conn Server commit: ${commit}`);
  if (!SHA256_RE.test(sha256)) throw Error(`invalid Conn Server sha256: ${sha256}`);
  return { commit, sha256 };
}

export function parseConnServerSidecar(text: string, expectedFilename: string): string {
  const lines = text.trim().split(/\r?\n/).filter(Boolean);
  if (lines.length !== 1) throw Error(`unexpected Conn Server sidecar lines (${lines.length})`);
  const match = /^([0-9a-f]{64})  (\S+)$/.exec(lines[0]);
  if (!match || match[2] !== expectedFilename) {
    throw Error(`Conn Server sidecar does not match ${expectedFilename}`);
  }
  return match[1];
}

export type ReleaseAsset = {
  name: string;
  state?: string;
  size?: number;
  updated_at?: string;
  created_at?: string;
  browser_download_url?: string;
};

export function selectLatestConnServer(assets: ReleaseAsset[]): {
  commit: string;
  filename: string;
  sha256Url: string;
} {
  const byName = new Map(assets.filter((a) => a.state === "uploaded").map((a) => [a.name, a]));
  const candidates: { commit: string; filename: string; sha256Url: string; stamp: string }[] = [];
  for (const [name, archive] of byName) {
    const match = CONN_SERVER_ASSET_RE.exec(name);
    if (!match) continue;
    const size = archive.size ?? 0;
    if (!(size > 0 && size <= MAX_CONN_SERVER_BYTES)) continue;
    const sidecar = byName.get(`${name}.sha256`);
    const sidecarSize = sidecar?.size ?? 0;
    if (!sidecar?.browser_download_url || !(sidecarSize > 0 && sidecarSize <= MAX_SIDECAR_BYTES)) continue;
    candidates.push({
      commit: match[1],
      filename: name,
      sha256Url: sidecar.browser_download_url,
      stamp: archive.updated_at || archive.created_at || "",
    });
  }
  candidates.sort((a, b) => b.stamp.localeCompare(a.stamp) || b.commit.localeCompare(a.commit));
  if (!candidates.length) throw Error("no complete conn-server pair published on builds-main");
  const { commit, filename, sha256Url } = candidates[0];
  return { commit, filename, sha256Url };
}

let cachedConnServer: ConnServerPin | undefined;

// The Conn Server the environment chooses, else its fallback for a world that must be baked, else the newest one.
export function resolveConnServer(env: Record<string, string | undefined> = process.env): ConnServerPin {
  for (const name of ["WORLD_CONN_SERVER", "WORLD_CONN_SERVER_FALLBACK"]) {
    const commit = env[name + "_COMMIT"]?.trim();
    const sha256 = env[name + "_SHA256"]?.trim();
    if (!commit && !sha256) continue;
    if (!commit || !sha256) throw Error(`${name}_COMMIT and ${name}_SHA256 must both be set`);
    return validateConnServerPin(commit, sha256);
  }
  if (cachedConnServer) return cachedConnServer;
  const token = env.GH_TOKEN?.trim() || env.GITHUB_TOKEN?.trim();
  // Every user can read the arguments of a process, so the token goes in as input.
  const api = (path: string) =>
    JSON.parse(
      command(
        ["curl", "-fsSL", "-H", "Accept: application/vnd.github+json", "-H", "@-", "https://api.github.com/repos/hardimpactdev/orbit/" + path],
        token ? `Authorization: Bearer ${token}\n` : "",
      ),
    );
  const release = api("releases/tags/builds-main") as { id: number };
  const assets: ReleaseAsset[] = [];
  for (let page = 1; page <= 10; page++) {
    const batch = api(`releases/${release.id}/assets?per_page=100&page=${page}`) as ReleaseAsset[];
    assets.push(...batch);
    if (batch.length < 100) break;
  }
  const latest = selectLatestConnServer(assets);
  const sidecar = command(["curl", "-fsSL", "--proto", "=https", "--max-time", "30", latest.sha256Url]);
  const sha256 = parseConnServerSidecar(sidecar, latest.filename);
  cachedConnServer = validateConnServerPin(latest.commit, sha256);
  return cachedConnServer;
}

// Match the nested fan-out guests. Only the guest sees this setting. The
// runner's AppArmor policy and the outer container profiles stay in force.
export const nestedSetting = (w: World) => "/var/tmp/" + w.id + "-nested-apparmor";

export function maskApparmor(w: World) {
  if (existsSync("/sys/module/apparmor/parameters/enabled"))
    writeFileSync(nestedSetting(w), "N\n", { flag: "wx", mode: 0o444 });
}

// A package installer syncs after every step. Nothing here outlives a host crash usefully,
// so no write has to wait for the disk.
const mountOptions = "btrfs.mount_options=user_subvol_rm_allowed,nobarrier";

export function createPool(w: World, run = incus, host = command) {
  const name = volumePool(w);
  const kept = name !== w.id;
  if (kept) {
    const pools = JSON.parse(run("query", "/1.0/storage-pools?recursion=1"));
    const pool = pools.find((p: any) => p.name === name);
    if (pool && (pool.driver !== "btrfs" || pool.config["user.proof-golden"] !== "pool"))
      throw Error(name + " is not a proof pool");
    // Incus remounts a pool that was made without them.
    if (pool) return void run("storage", "set", name, mountOptions);
  }
  // Incus owns the sparse loop file, mount and loop device for this tagged pool.
  // Check backing space too, since df on the loop cannot see host exhaustion.
  const available = host(["df", "-B1", "--output=avail", "/var/lib/incus"]).split("\n").at(-1);
  // A kept pool also holds the template and the one that replaces it.
  const size = spec(w).poolGiB! * (kept ? 2 : 1);
  const required = size + 2;
  if (!(Number(available) >= required * 2 ** 30)) throw Error(`need ${required} GiB free for nested world`);
  run("storage", "create", name, "btrfs", `size=${size}GiB`, mountOptions, kept ? "user.proof-golden=pool" : "user.proof=" + w.id);
}

// Shifted volumes keep plain owners on disk, so a clone fits any guest. That takes an idmapped mount of each, which the kernel
// refuses on a pool that is one already, as in a container whose own disk is shifted. Incus gives all guests there the same ids,
// so a clone fits them as it is.
export function volumeConfig(w: Pick<World, "id" | "topology" | "slot" | "cidr">, host = command) {
  const pool = "/var/lib/incus/storage-pools/" + volumePool(w);
  const mounts = host(["findmnt", "--raw", "--noheadings", "--output", "TARGET,OPTIONS"]).split("\n").map((line) => line.split(" "));
  const mapped = mounts.some(([target, options]) => target === pool && options?.split(",").includes("idmapped"));
  return { "security.shifted": String(!mapped), "user.proof": w.id };
}

export function appDevices(w: World, node: Node) {
  const devices: Record<string, Record<string, string>> = {};
  if (existsSync(nestedSetting(w)))
    devices["nested-apparmor"] = {
      type: "disk",
      source: nestedSetting(w),
      path: "/sys/module/apparmor/parameters/enabled",
      readonly: "true",
    };
  for (const { volume, path } of volumes(w, node))
    devices[path] = { type: "disk", pool: volumePool(w), source: volume, path: "/var/lib/orbit/" + path };
  return devices;
}

export async function attachPool(w: World, node: Node) {
  const name = w.id + "-" + node;
  const config = Object.entries(volumeConfig(w)).map(([key, value]) => key + "=" + value);
  await incusAsync(
    "config",
    "set",
    name,
    "security.syscalls.intercept.mknod=true",
    "security.syscalls.intercept.setxattr=true",
  );
  for (const { volume } of volumes(w, node))
    await incusAsync("storage", "volume", "create", volumePool(w), volume, ...config);
  for (const [device, { type, ...options }] of Object.entries(appDevices(w, node)))
    await incusAsync(
      "config",
      "device",
      "add",
      name,
      device,
      type,
      ...Object.entries(options).map(([key, value]) => key + "=" + value),
    );
}

// A Node maps ids into its Instances from its own. A nested fleet gives a Node a million, a single container only 65,536.
export const idsMapped = (map: string) => `awk '$1 == 0 && $3 >= 1000000 { ok=1 } END { exit !ok }' ${map}`;

export function prepareApp(w: World, node: Node) {
  script(
    w,
    node,
    `
for pool in ${volumes(w, node)
      .map((v) => v.path)
      .join(" ")}; do
  test "$(findmnt -no FSTYPE --mountpoint /var/lib/orbit/$pool)" = btrfs
done
for kind in uid gid; do
  ${idsMapped("/proc/self/${kind}_map")}
  echo root:1000000:9000000 >>/etc/sub$kind
done
# Guests restart between the enrolled snapshot and the test, so keep this on disk.
echo net.ipv4.ip_forward=1 >/etc/sysctl.d/90-proof.conf
sysctl -qp /etc/sysctl.d/90-proof.conf
mkdir -p /etc/apparmor.d/disable
for profile in wg wg-quick; do
  ln -sf /etc/apparmor.d/$profile /etc/apparmor.d/disable/$profile
done
`,
  );
}

// Seed only the content-addressed download cache. The normal app-dev converge
// checks length and digest, unpacks, smoke-tests and activates Conn Server.
export function stageConnServer(w: World, node: Node) {
  const { commit, sha256 } = w.connServer ? validateConnServerPin(w.connServer.commit, w.connServer.sha256) : resolveConnServer();
  script(
    w,
    node,
    `
umask 077
install -d /var/cache/orbit/runtime-parts /var/lib/orbit/agent
cd /var/cache/orbit/runtime-parts
test ! -e /opt/orbit-runtime/conn-server/current
curl -fsSL --proto '=https' --max-time 180 --max-filesize 536870912 \
  https://github.com/hardimpactdev/orbit/releases/download/builds-main/conn-server-${commit}-linux-x86_64.tar.gz -o ${sha256}
echo "${sha256}  ${sha256}" | sha256sum -c -
printf '{"commit":"${commit}","sha256":"${sha256}","bytes":%s}' "$(stat -c %s ${sha256})" >/var/lib/orbit/agent/conn-server.json
`,
    200,
  );
}

export function installedConnServer(w: World, node: Node) {
  return script(
    w,
    node,
    `
cd /opt/orbit-runtime/conn-server
timeout 30 current/conn-server --version >/dev/null
readlink current
`,
    40,
  );
}
