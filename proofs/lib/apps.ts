import { existsSync, writeFileSync } from "node:fs";
import { command, exec, incus, script, type World } from "./incus";

import { spec, type App } from "./topology";
export const volumes = (w: World, node: App) =>
  spec(w).pools![node].map((path) => ({ path, volume: node + "-" + path }));

export type StationPin = { commit: string; sha256: string };

const COMMIT_RE = /^[0-9a-f]{40}$/;
const SHA256_RE = /^[0-9a-f]{64}$/;
const STATION_ASSET_RE = /^orbit-station-([0-9a-f]{40})-linux-x86_64\.tar\.gz$/;
const MAX_STATION_BYTES = 256 * 1024 * 1024;
const MAX_SIDECAR_BYTES = 512;

export function validateStationPin(commit: string, sha256: string): StationPin {
  if (!COMMIT_RE.test(commit)) throw Error(`invalid Station commit: ${commit}`);
  if (!SHA256_RE.test(sha256)) throw Error(`invalid Station sha256: ${sha256}`);
  return { commit, sha256 };
}

export function parseStationSidecar(text: string, expectedFilename: string): string {
  const lines = text.trim().split(/\r?\n/).filter(Boolean);
  if (lines.length !== 1) throw Error(`unexpected Station sidecar lines (${lines.length})`);
  const match = /^([0-9a-f]{64})  (\S+)$/.exec(lines[0]);
  if (!match || match[2] !== expectedFilename) {
    throw Error(`Station sidecar does not match ${expectedFilename}`);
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

export function selectLatestStation(assets: ReleaseAsset[]): {
  commit: string;
  filename: string;
  sha256Url: string;
} {
  const byName = new Map(assets.filter((a) => a.state === "uploaded").map((a) => [a.name, a]));
  const candidates: { commit: string; filename: string; sha256Url: string; stamp: string }[] = [];
  for (const [name, archive] of byName) {
    const match = STATION_ASSET_RE.exec(name);
    if (!match) continue;
    const size = archive.size ?? 0;
    if (!(size > 0 && size <= MAX_STATION_BYTES)) continue;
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
  if (!candidates.length) throw Error("no complete orbit-station pair published on builds-main");
  const { commit, filename, sha256Url } = candidates[0];
  return { commit, filename, sha256Url };
}

let cachedStation: StationPin | undefined;

export function resolveStation(env: Record<string, string | undefined> = process.env): StationPin {
  const envCommit = env.WORLD_STATION_COMMIT?.trim();
  const envSha = env.WORLD_STATION_SHA256?.trim();
  if (envCommit || envSha) {
    if (!envCommit || !envSha) {
      throw Error("WORLD_STATION_COMMIT and WORLD_STATION_SHA256 must both be set");
    }
    return validateStationPin(envCommit, envSha);
  }
  if (cachedStation) return cachedStation;
  const repo = "hardimpactdev/orbit";
  const release = JSON.parse(
    command(["curl", "-fsSL", "-H", "Accept: application/vnd.github+json", `https://api.github.com/repos/${repo}/releases/tags/builds-main`]),
  ) as { id: number };
  const assets: ReleaseAsset[] = [];
  for (let page = 1; page <= 10; page++) {
    const batch = JSON.parse(
      command([
        "curl",
        "-fsSL",
        "-H",
        "Accept: application/vnd.github+json",
        `https://api.github.com/repos/${repo}/releases/${release.id}/assets?per_page=100&page=${page}`,
      ]),
    ) as ReleaseAsset[];
    assets.push(...batch);
    if (batch.length < 100) break;
  }
  const latest = selectLatestStation(assets);
  const sidecar = command(["curl", "-fsSL", "--proto", "=https", "--max-time", "30", latest.sha256Url]);
  const sha256 = parseStationSidecar(sidecar, latest.filename);
  cachedStation = validateStationPin(latest.commit, sha256);
  return cachedStation;
}

// Match the nested fan-out guests. Only the guest sees this setting. The
// runner's AppArmor policy and the outer container profiles stay in force.
export const nestedSetting = (w: World) => "/var/tmp/" + w.id + "-nested-apparmor";

export function createPool(w: World) {
  // Incus owns the sparse loop file, mount and loop device for this tagged pool.
  // Check backing space too, since df on the loop cannot see host exhaustion.
  const available = command(["df", "-B1", "--output=avail", "/var/lib/incus"]).split("\n").at(-1);
  const required = spec(w).poolGiB! + 2;
  if (!(Number(available) >= required * 2 ** 30)) throw Error(`need ${required} GiB free for nested world`);
  if (existsSync("/sys/module/apparmor/parameters/enabled"))
    writeFileSync(nestedSetting(w), "N\n", { flag: "wx", mode: 0o444 });
  incus("storage", "create", w.id, "btrfs", `size=${spec(w).poolGiB}GiB`, "user.proof=" + w.id);
}

export function attachPool(w: World, node: App) {
  const name = w.id + "-" + node;
  incus(
    "config",
    "set",
    name,
    "security.syscalls.intercept.mknod=true",
    "security.syscalls.intercept.setxattr=true",
  );
  if (existsSync(nestedSetting(w)))
    incus(
      "config",
      "device",
      "add",
      name,
      "nested-apparmor",
      "disk",
      "source=" + nestedSetting(w),
      "path=/sys/module/apparmor/parameters/enabled",
      "readonly=true",
    );
  for (const { volume, path } of volumes(w, node)) {
    incus("storage", "volume", "create", w.id, volume, "user.proof=" + w.id);
    incus(
      "config",
      "device",
      "add",
      name,
      volume,
      "disk",
      "pool=" + w.id,
      "source=" + volume,
      "path=/var/lib/orbit/" + path,
    );
  }
}

export function prepareApp(w: World, node: App) {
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
  awk '$1 == 0 && $3 >= 10000000 { ok=1 } END { exit !ok }' /proc/self/\${kind}_map
  echo root:1000000:9000000 >>/etc/sub$kind
done
sysctl -qw net.ipv4.ip_forward=1
mkdir -p /etc/apparmor.d/disable
for profile in wg wg-quick; do
  ln -sf /etc/apparmor.d/$profile /etc/apparmor.d/disable/$profile
done
`,
  );
}

// Seed only the content-addressed download cache. The normal app-dev converge
// checks length and digest, unpacks, smoke-tests and activates Station.
export function stageStation(w: World, node: App) {
  const { commit, sha256 } = w.station ? validateStationPin(w.station.commit, w.station.sha256) : resolveStation();
  script(
    w,
    node,
    `
umask 077
install -d /var/cache/orbit/runtime-parts /var/lib/orbit/agent
cd /var/cache/orbit/runtime-parts
test ! -e /opt/orbit-runtime/conn-server/current
curl -fsSL --proto '=https' --max-time 180 --max-filesize 536870912 \
  https://github.com/hardimpactdev/orbit/releases/download/builds-main/orbit-station-${commit}-linux-x86_64.tar.gz -o ${sha256}
echo "${sha256}  ${sha256}" | sha256sum -c -
printf '{"commit":"${commit}","sha256":"${sha256}","bytes":%s}' "$(stat -c %s ${sha256})" >/var/lib/orbit/agent/conn-server.json
`,
    200,
  );
}

export function installedStation(w: World, node: App) {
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
