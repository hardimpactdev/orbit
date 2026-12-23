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
export LC_ALL=C
cd /run/https
i=0
while true; do
  i=$((i+1))
  : >body
  start=$EPOCHREALTIME
  rc=0
  status=$(curl -q -s --noproxy '*' --resolve ${domain}:443:"$1" --cacert /run/production.crt \
    -H 'Cache-Control: no-cache' --connect-timeout 1 --max-time 2 --max-filesize 4096 \
    -o body -w '%{http_code}' https://${domain}/) || rc=$?
  end=$EPOCHREALTIME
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
  return parseSamples(exec(w, "allowed", ["cat", "/run/https/" + file]));
}

// Ubuntu 26.04's date +%s%3N drops leading fractional zeros before truncating.
// Bash's EPOCHREALTIME gives six digits. Truncate to Date.now() precision.
function milliseconds(timestamp: string) {
  const parts = /^(\d+)\.(\d{3})\d{3}$/.exec(timestamp);
  if (!parts) throw Error("invalid peer timestamp");
  return Number(parts[1] + parts[2]);
}

export function parseSamples(content: string): Sample[] {
  if (!content) return [];
  return content.split("\n").map((line) => {
    const [sequence, start, end, exit, status, body_sha256] = line.split(" ");
    if (!/^[0-9a-f]{64}$/.test(body_sha256)) throw Error("invalid peer digest");
    return {
      sequence: +sequence,
      start: milliseconds(start),
      end: milliseconds(end),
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

// A fresh TLS connection to each bridge address in turn. All samples in a
// round have one sequence number. Only complete rounds enter the trace.
export type Visit = Sample & { target: string; remote: string; domain: string; path: string };
export const transferDomain = (prod: boolean) =>
  prod ? "prod-transfer.test" : "dev-transfer.test";
export const markerPath = (w: Pick<World, "id">) => "/proof-" + w.id + ".txt";

export function startVisits(w: World, run: number, prod: boolean) {
  const ca = exec(w, "app-a", ["cat", "/var/lib/orbit/caddy/orbit-ca/root.crt"]);
  exec(w, "allowed", ["tee", "/run/transfer.crt"], ca + "\n");
  script(
    w,
    "allowed",
    `
mkdir /run/visits-${run}
cd /run/visits-${run}
: >trace
cat >sample <<'SAMPLE'
set -eu
export LC_ALL=C
i=0
while ! test -f stop; do
  i=$((i+1))
  : >round
  for ip in ${w.ips["app-a"]} ${w.ips["app-b"]}; do
    for path in / ${prod ? "" : markerPath(w)}; do
      : >body
      start=$EPOCHREALTIME
      rc=0
      response=$(curl -qs --noproxy '*' --cacert /run/transfer.crt \
        --resolve "${transferDomain(prod)}:443:$ip" -H 'Cache-Control: no-cache' \
        --max-time 0.7 --max-filesize 4096 -o body -w '%{http_code} %{remote_ip}' \
        "https://${transferDomain(prod)}$path") || rc=$?
      end=$EPOCHREALTIME
      sha=$(sha256sum body)
      echo "$i $start $end $rc \${response%% *} \${sha%% *} $ip \${response#* } ${transferDomain(prod)} $path" >>round
    done
  done
  cat round >>trace
  sleep 0.15
done
SAMPLE
systemd-run --unit=visits-${run} --property=RuntimeMaxSec=1100 --working-directory="$PWD" /bin/bash sample
`,
  );
}

export function visits(w: World, run: number, stop = false): Visit[] {
  const text = script(
    w,
    "allowed",
    `
cd /run/visits-${run}
${
  stop
    ? `systemctl is-active --quiet visits-${run}
touch stop
timeout 8 bash -c 'while systemctl is-active --quiet visits-${run}; do sleep 0.1; done'
systemctl is-failed --quiet visits-${run} && exit 1`
    : ""
}
cat trace
`,
  );
  const lines = text.split("\n");
  return parseSamples(text).map((s, i) => {
    const [, , , , , , target, remote, domain, path] = lines[i].split(" ");
    return { ...s, target, remote, domain, path };
  });
}
