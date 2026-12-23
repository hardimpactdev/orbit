import { existsSync, writeFileSync } from "node:fs";
import { command, exec, incus, script, type World } from "./incus";

import { spec, type App } from "./topology";
export const volumes = (w: World, node: App) =>
  spec(w).pools![node].map((path) => ({ path, volume: node + "-" + path }));
export const station = {
  commit: "5add58514c31278a1d958a620f43163dcbc57975",
  sha256: "86cb5113f3feb23693bb02653155c34e63b9f99e84a638bbb833711b5434707c",
};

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
  const { commit, sha256 } = station;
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
printf '{"commit":"${commit}","sha256":"${sha256}","bytes":%s}' "$(stat -c %s ${sha256})" >/var/lib/orbit/agent/station.json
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
