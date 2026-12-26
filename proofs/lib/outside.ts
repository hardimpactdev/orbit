import { readFileSync } from "node:fs";
import { client, commandAsync, exec, script, settle, type World } from "./incus";
import { appNodes } from "./topology";

export const dir = "/run/proof-outside";
export const front = (w: World) => `https://${w.ips.gateway}:8445`;
// The Hub refuses a storage endpoint on a private name, so the guest maps a public one.
export const storage = "https://storage.proof.example:8446";
// The key pair the buckets check every signature with (proofs/fixtures/outside.py).
export const keys = { access_key_id: "proof-access", secret_access_key: "proof-storage-value" };

type Build = { name: string; from: string };

// Start the services a Gateway uses outside its fleet, with one published build each.
// Their certificate comes from a CA that only this world's guests trust.
export async function outside(w: World, commits: string[], builds: Build[] = []) {
  script(
    w,
    "gateway",
    `
install -d -m700 ${dir} ${dir}/bucket ${dir}/documents ${dir}/assets
cd ${dir}
umask 077
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -noenc -days 2 -subj /CN=proof-outside \\
  -addext basicConstraints=critical,CA:TRUE -keyout ca.key -out ca.crt 2>/dev/null
openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -noenc -subj /CN=outside -keyout host.key -out host.csr 2>/dev/null
printf 'subjectAltName=IP:%s,DNS:storage.proof.example\\nextendedKeyUsage=serverAuth\\n' ${w.ips.gateway} >san
openssl x509 -req -in host.csr -CA ca.crt -CAkey ca.key -days 2 -extfile san -out host.crt 2>/dev/null
install -m644 ca.crt /usr/local/share/ca-certificates/proof-outside.crt
update-ca-certificates >/dev/null 2>&1
grep -q storage.proof.example /etc/hosts || echo '127.0.0.1 storage.proof.example' >>/etc/hosts
openssl genrsa -traditional -out app.pem 2048 2>/dev/null
`,
    60,
  );
  const ca = exec(w, "gateway", ["cat", dir + "/ca.crt"]);
  await settle<unknown>([
    ...appNodes(w).map(async (node) => {
      exec(w, node, ["tee", "/usr/local/share/ca-certificates/proof-outside.crt"], ca + "\n");
      exec(w, node, ["update-ca-certificates"]);
    }),
    ...builds.map(({ name, from }) =>
      commandAsync(
        client("file", "push", "--quiet", "--mode", "0600", from, `${w.id}-gateway${dir}/assets/${name}`),
        "publish build",
      ),
    ),
  ]);
  publish(w, commits, builds.map((b) => b.name));
  exec(w, "gateway", ["tee", dir + "/outside.py"], readFileSync("proofs/fixtures/outside.py", "utf8"));
  script(
    w,
    "gateway",
    `systemd-run --quiet --unit=proof-outside --property=Type=notify --property=TimeoutStartSec=15 \\
  python3 -I ${dir}/outside.py ${dir}`,
    20,
  );
}

// GitHub's view: the builds on `builds-main`, each beside its checksum, and main's
// history from the newest commit to the oldest.
export function publish(w: World, commits: string[], names: string[]) {
  const history = commits.map((sha, i) => ({ sha, parents: commits[i + 1] ? [{ sha: commits[i + 1] }] : [] }));
  const assets = Object.fromEntries(
    names.flatMap((name) => [
      [name, `${dir}/assets/${name}`],
      [name + ".sha256", `${dir}/assets/${name}.sha256`],
    ]),
  );
  script(w, "gateway", `cd ${dir}/assets; for name in ${names.join(" ")}; do sha256sum "$name" >"$name.sha256"; done`);
  // Replaced whole, since the fixture reads it for every request.
  exec(w, "gateway", ["tee", dir + "/state.next"], JSON.stringify({ commits: history, assets, hub: `http://${w.ips.gateway}:8080` }));
  exec(w, "gateway", ["mv", dir + "/state.next", dir + "/state.json"]);
}

// The App's key stays inside the guest: the request body never passes through this process.
export function adoptApp(w: World) {
  const reply = script(
    w,
    "gateway",
    `cd ${dir}
jq -n --rawfile key app.pem '{app_id: 77, private_key: $key}' |
  curl -sS --max-time 10 --noproxy '*' --interface ${w.ips.gateway} -H 'Content-Type: application/json' \\
    --data-binary @- -w '\\n%{http_code}' ${w.WORLD_API_URL}/github/app/adopt`,
  );
  const status = Number(reply.slice(reply.lastIndexOf("\n") + 1));
  if (status !== 200) throw Error("GitHub App adoption returned " + status);
}

export const requests = (w: World) =>
  exec(w, "gateway", ["cat", dir + "/requests"]).split("\n").filter(Boolean);
