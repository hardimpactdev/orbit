import { exec, script, type World } from "./incus";

export const domain = "proof-release.test";
export type Sample = {
  sequence: number;
  start: number;
  end: number;
  exit: number;
  status: number;
  body_sha256: string;
};

// No response text crosses the guest boundary. A separate transient unit keeps
// sampling while Bun blocks in Incus, HTTP readback or receipt processing.
export function startPeer(w: World) {
  const ca = exec(w, "app-prod", ["cat", "/var/lib/orbit/caddy/orbit-ca/root.crt"]);
  exec(w, "allowed", ["tee", "/run/production.crt"], ca + "\n");
  script(
    w,
    "allowed",
    `
mkdir /run/https
cd /run/https
cat >sample <<'SAMPLE'
set -eu
cd /run/https
i=0
while true; do
  i=$((i+1))
  : >body
  start=$(date +%s%3N)
  rc=0
  status=$(curl -q -s --noproxy '*' --resolve ${domain}:443:"$1" --cacert /run/production.crt \
    -H 'Cache-Control: no-cache' --connect-timeout 1 --max-time 2 --max-filesize 4096 \
    -o body -w '%{http_code}' https://${domain}/) || rc=$?
  end=$(date +%s%3N)
  sha=$(sha256sum body)
  echo "$i $start $end $rc $status \${sha%% *}" >>"$2"
  if test "$2" = broken || test -f stop; then break; fi
  sleep 0.1
done
SAMPLE
bash sample 127.0.0.1 broken
: >trace
systemd-run --unit=proof-https --property=RuntimeMaxSec=2400 /bin/bash /run/https/sample ${w.ips["app-prod"]} trace
`,
  );
}

export function samples(w: World, file: "broken" | "trace"): Sample[] {
  const content = exec(w, "allowed", ["cat", "/run/https/" + file]);
  if (!content) return [];
  return content.split("\n").map((line) => {
    const [sequence, start, end, exit, status, body_sha256] = line.split(" ");
    if (!/^[0-9a-f]{64}$/.test(body_sha256)) throw Error("invalid peer digest");
    return {
      sequence: +sequence,
      start: +start,
      end: +end,
      exit: +exit,
      status: +status,
      body_sha256,
    };
  });
}

export function stopPeer(w: World) {
  script(
    w,
    "allowed",
    `
cd /run/https
systemctl is-active --quiet proof-https
touch stop
timeout 5 bash -c 'while systemctl is-active --quiet proof-https; do sleep 0.1; done'
`,
  );
  return samples(w, "trace");
}
