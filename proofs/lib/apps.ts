import { existsSync, writeFileSync } from "node:fs";
import { command, exec, incus, script, type World } from "./incus";

export const apps = ["app-dev", "app-prod"] as const;
export const transferApps = ["app-a", "app-b"] as const;
export type TransferApp = (typeof transferApps)[number];
export type App = (typeof apps)[number] | TransferApp;
export const volumes = (node: App) =>
  node === "app-a" || node === "app-b"
    ? ["instance-pool", "release-pool"].map((path) => ({ path, volume: node + "-" + path }))
    : [{ path: pool(node), volume: pool(node) }];
export const pool = (node: (typeof apps)[number]) =>
  node === "app-dev" ? "instance-pool" : "release-pool";
export const revisions = ["A", "F", "B", "C", "D"] as const;
export type Revision = (typeof revisions)[number];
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
  const required = w.transfer ? 34 : 20;
  if (!(Number(available) >= required * 2 ** 30))
    throw Error(`need ${required} GiB free for nested world`);
  if (existsSync("/sys/module/apparmor/parameters/enabled"))
    writeFileSync(nestedSetting(w), "N\n", { flag: "wx", mode: 0o444 });
  incus(
    "storage",
    "create",
    w.id,
    "btrfs",
    w.transfer ? "size=32GiB" : "size=18GiB",
    "user.proof=" + w.id,
  );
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
  for (const { volume, path } of volumes(node)) {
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
test "$(stat -fc %T /sys/fs/cgroup)" = cgroup2fs
test -r /sys/fs/cgroup/memory.swap.current
for pool in ${volumes(node)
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
export function stageStation(w: World, node: App = "app-dev") {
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

export function installedStation(w: World, node: App = "app-dev") {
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

// Apache's CGI endpoint speaks smart HTTP directly to Git. Only main is
// advertised, so each deploy fetches the actual branch tip from this bridge.
export function origin(w: World) {
  const ip = w.ips.gateway;
  const commits = script(
    w,
    "gateway",
    `
install -d -m700 /root/origin
cd /root/origin
openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj /CN=proof-origin-ca \
  -addext basicConstraints=critical,CA:TRUE -keyout ca.key -out ca.crt
# Ubuntu's apache2.service hides /root. Keep the CA key there and put only
# the server credentials where Apache's root process can read them.
tls=/etc/ssl/private/proof-origin
openssl req -new -newkey rsa:2048 -nodes -subj /CN=${ip} -keyout "$tls.key" -out host.csr
echo 'subjectAltName=IP:${ip}' >san
openssl x509 -req -in host.csr -CA ca.crt -CAkey ca.key -CAcreateserial -days 2 -extfile san -out "$tls.crt"
git init -q -b main work
cd work
mkdir public
printf '%s\\n' /.env /storage /public/storage >.gitignore
git add .gitignore
for rev in ${revisions.join(" ")}; do
  cat > public/index.php <<PHP
<?php
header('Cache-Control: no-store');
if ('$rev' === 'F' && \\$_SERVER['REQUEST_URI'] === '/up') http_response_code(500);
echo '${w.id}-$rev';
PHP
  git add public
  git -c user.name=proof -c user.email=proof@example.test commit -qm "$rev"
  git rev-parse HEAD
done
git clone -q --bare . /srv/origin.git
git --git-dir=/srv/origin.git update-ref refs/heads/main HEAD~4
chown -R www-data:www-data /srv/origin.git
a2enmod ssl cgid >/dev/null
echo 'Listen ${ip}:443' >/etc/apache2/ports.conf
cat >/etc/apache2/sites-enabled/origin.conf <<SITE
<VirtualHost ${ip}:443>
  SSLEngine on
  SSLCertificateFile $tls.crt
  SSLCertificateKeyFile $tls.key
  SetEnv GIT_PROJECT_ROOT /srv
  SetEnv GIT_HTTP_EXPORT_ALL
  ScriptAlias /origin.git/ /usr/lib/git-core/git-http-backend/origin.git/
  <Directory /usr/lib/git-core>
    Options +ExecCGI
    Require ip ${ip.slice(0, ip.lastIndexOf("."))}.0/24
  </Directory>
</VirtualHost>
SITE
systemctl restart apache2
`,
    90,
  ).split("\n");
  if (commits.length !== revisions.length || commits.some((c) => !/^[0-9a-f]{40}$/.test(c)))
    throw Error("invalid Git fixture");
  const ca = exec(w, "gateway", ["cat", "/root/origin/ca.crt"]);
  for (const node of w.transfer ? transferApps : apps) {
    exec(w, node, ["tee", "/usr/local/share/ca-certificates/proof-origin.crt"], ca + "\n");
    exec(w, node, ["update-ca-certificates"]);
    const head = exec(w, node, [
      "git",
      "ls-remote",
      "https://" + ip + "/origin.git",
      "refs/heads/main",
    ]);
    if (head.split("\t")[0] !== commits[0]) throw Error("HTTPS Git main mismatch");
  }
  return Object.fromEntries(revisions.map((rev, i) => [rev, commits[i]])) as Record<
    Revision,
    string
  >;
}

export function publish(w: World, commit: string) {
  if (!/^[0-9a-f]{40}$/.test(commit)) throw Error("invalid Git commit");
  exec(w, "gateway", [
    "runuser",
    "-u",
    "www-data",
    "--",
    "git",
    "--git-dir=/srv/origin.git",
    "update-ref",
    "refs/heads/main",
    commit,
  ]);
}
