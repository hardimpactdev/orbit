import { api, Events, get, observe, uuid, operationFact } from "../lib/api";

import { exec, execAsync, script, settle, type World } from "../lib/incus";
import { appNodes } from "../lib/topology";
import { createHash } from "node:crypto";

export const domain = "proof-release.test";
export const transferDomain = (prod: boolean) => (prod ? "prod-transfer.test" : "dev-transfer.test");
export const markerPath = (w: World) => "/proof-" + w.id + ".txt";
export const digest = (s: string) => createHash("sha256").update(s).digest("hex");
export const name = (id: number, commit: string) => `instance-${id}-${commit.slice(0, 12)}`;
export const marker = (w: World, rev: Revision) => digest(w.id + "-" + rev);
export const dataMarker = (w: World, id: number) => digest(w.id + "-" + id + "-untracked");
export const revisions = ["A", "F", "B", "C", "D"] as const;
export type Revision = (typeof revisions)[number];

// Apache's CGI endpoint speaks smart HTTP directly to Git. Only main is
// advertised, so each deploy fetches the actual branch tip from this bridge.
// The server and its CA depend only on the address, so a golden world keeps them.
export async function originServer(w: World) {
  const ip = w.ips.gateway;
  script(
    w,
    "gateway",
    `
install -d -m700 /root/origin
cd /root/origin
openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj /CN=proof-origin-ca \
  -addext basicConstraints=critical,CA:TRUE -keyout ca.key -out ca.crt
# Ubuntu's apache2.service hides /root. Keep the CA key there and put only
# the server credentials where Apache's root process can read them.
tls=/etc/ssl/private/proof-origin
openssl req -new -newkey rsa:2048 -nodes -subj /CN=${ip} -keyout "$tls.key" -out host.csr
echo 'subjectAltName=IP:${ip}' >san
openssl x509 -req -in host.csr -CA ca.crt -CAkey ca.key -CAcreateserial -days 30 -extfile san -out "$tls.crt"
a2enmod ssl cgid >/dev/null
echo 'Listen ${ip}:443' >/etc/apache2/ports.conf
cat >/etc/apache2/sites-enabled/origin.conf <<SITE
<VirtualHost ${ip}:443>
  SSLEngine on
  SSLCertificateFile $tls.crt
  SSLCertificateKeyFile $tls.key
  SetEnv GIT_PROJECT_ROOT /srv
  SetEnv GIT_HTTP_EXPORT_ALL
  ScriptAlias / /usr/lib/git-core/git-http-backend/
  <Directory /usr/lib/git-core>
    Options +ExecCGI
    Require ip ${ip.slice(0, ip.lastIndexOf("."))}.0/24
  </Directory>
</VirtualHost>
SITE
systemctl restart apache2
`,
    90,
  );
  const ca = exec(w, "gateway", ["cat", "/root/origin/ca.crt"]);
  await settle(
    appNodes(w).map(async (node) => {
      await execAsync(w, node, ["tee", "/usr/local/share/ca-certificates/proof-origin.crt"], ca + "\n");
      await execAsync(w, node, ["update-ca-certificates"]);
    }),
  );
}

// In World B, B's second readiness answer fails, between two that do not. Only a deploy that
// wants three good ones in a row gets past it.
const flaky = (w: World) => w.topology === "app";

// The pages name their world, so every world gets its own commits.
export async function originRepository(w: World) {
  const commits = script(
    w,
    "gateway",
    `
cd /root/origin
rm -rf work /srv/origin.git
git init -q -b main work
cd work
mkdir public
printf '%s\\n' /.env /storage /public/storage >.gitignore
git add .gitignore
for rev in ${revisions.join(" ")}; do
  cat > public/index.php <<PHP
<?php
header('Cache-Control: no-store');
if (\\$_SERVER['REQUEST_URI'] === '/up') {
  // Each probe leaves a line in the shared volume that production releases have.
  \\$log = '/srv/shared/storage/proof-up';
  \\$seen = substr_count((string) @file_get_contents(\\$log), '$rev direct');
  \\$status = '$rev' === 'F' || (${flaky(w) ? "true" : "false"} && '$rev' === 'B' && \\$seen === 1) ? 500 : 200;
  \\$from = isset(\\$_SERVER['HTTP_X_FORWARDED_FOR']) ? 'public' : 'direct';
  @file_put_contents(\\$log, "$rev \\$from \\$status\\n", FILE_APPEND | LOCK_EX);
  http_response_code(\\$status);
}
echo '${w.id}-$rev';
PHP
  git add public
  git -c user.name=proof -c user.email=proof@example.test commit -qm "$rev"
  git rev-parse HEAD
done
git clone -q --bare . /srv/origin.git
git --git-dir=/srv/origin.git update-ref refs/heads/main HEAD~4
chown -R www-data:www-data /srv/origin.git
`,
  ).split("\n");
  if (commits.length !== revisions.length || commits.some((c) => !/^[0-9a-f]{40}$/.test(c)))
    throw Error("invalid Git fixture");
  await settle(
    appNodes(w).map(async (node) => {
      const url = "https://" + w.ips.gateway + "/origin.git";
      const head = await execAsync(w, node, ["git", "ls-remote", url, "refs/heads/main"]);
      if (head.split("\t")[0] !== commits[0]) throw Error("HTTPS Git main mismatch");
    }),
  );
  return Object.fromEntries(revisions.map((rev, i) => [rev, commits[i]])) as Record<Revision, string>;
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

export function project(w: World, slug: string, facts: unknown[]) {
  const { status, code } = api(w, "/projects", "POST", {
    slug,
    type: "laravel-app",
    repository_url: `https://${w.ips.gateway}/origin.git`,
    default_branch: "main",
    root: "public",
  });
  facts.push({ slug, status, code });
  if (status !== 201) throw Error(`create project: ${status} ${code}`);
}

export async function setup(w: World, facts: unknown[], path: string, body?: object, method = "POST") {
  const { status, code, data } = api(w, path, method, body);
  facts.push({ path, method, status, code, id: data?.id });
  if (status !== 202 || !uuid.test(data?.id)) throw Error(`${path}: ${status} ${code}`);
  const { op } = await observe(data.id, new Events(), () => get(w, "/operations/" + data.id), 1200000, 0, 250);
  facts.push(operationFact(op));
  if (op.status !== "succeeded") throw Error(`${path}: ${op.status} ${op.error_code}`);
  return op;
}

export async function create(w: World, facts: unknown[], path: string, body: object) {
  const op = await setup(w, facts, path, body);
  const id = op.input.instance_id;
  if (!Number.isSafeInteger(id) || id < 1 || get(w, "/instances/" + id).status !== "active")
    throw Error("missing active Instance");
  return id as number;
}
