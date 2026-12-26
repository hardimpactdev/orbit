import { isIPv4 } from "node:net";
import { exec, script, type Guest, type World } from "./incus";
import type { Node } from "./topology";

export type Sample = {
  sequence: number;
  start: number;
  end: number;
  exit: number;
  status: number;
  body_sha256: string;
  target: string;
  remote: string;
  domain: string;
  path: string;
};

export function parseSamples(content: string, width = 1): Sample[] {
  if (!content) return [];
  let previous = 0;
  return content.split("\n").map((line, i) => {
    const fields = line.split(" ");
    const [seq, from, to, rc, code, body_sha256, target, remote, domain, path] = fields;
    const start = Number(from) * 1000,
      end = Number(to) * 1000;
    if (
      fields.length !== 10 ||
      seq !== String(1 + Math.floor(i / width)) ||
      !/^\d+\.\d{6}$/.test(from) ||
      !/^\d+\.\d{6}$/.test(to) ||
      !Number.isFinite(end) ||
      start <= 0 ||
      start < previous ||
      end < start ||
      !/^\d{1,3}$/.test(rc) ||
      +rc > 255 ||
      !/^\d{3}$/.test(code) ||
      !/^[0-9a-f]{64}$/.test(body_sha256) ||
      !isIPv4(target) ||
      (remote !== target && !(remote === "" && +code === 0 && +rc !== 0)) ||
      !domain ||
      !path.startsWith("/")
    )
      throw Error("malformed or reversed HTTPS sample at line " + (i + 1));
    previous = end;
    return {
      sequence: +seq,
      start,
      end,
      exit: +rc,
      status: +code,
      body_sha256,
      target,
      remote,
      domain,
      path,
    };
  });
}

// A gap in sampling says nothing about availability. Report intervals of
// failed rounds separately, from first failure through last observed failure.
export function summarize(trace: Sample[], width: number) {
  let max_gap_ms = 0;
  const outages: { start: number; end: number; rounds: number }[] = [];
  let down = false;
  for (let i = 0; i < trace.length; i += width) {
    const round = trace.slice(i, i + width);
    for (const [j, p] of round.entries()) {
      const prior = trace[i + j - width];
      if (prior) max_gap_ms = Math.max(max_gap_ms, p.start - prior.end);
    }
    const root = round.filter((p) => p.path === "/");
    if (root.some((p) => !p.exit && p.status === 200)) down = false;
    else if (root.length) {
      if (!down) outages.push({ start: root[0].start, end: 0, rounds: 0 });
      const interval = outages.at(-1)!;
      interval.end = root.at(-1)!.end;
      interval.rounds++;
      down = true;
    }
  }
  return {
    requests: trace.length,
    max_gap_ms,
    outages: outages.map((o) => ({ ...o, duration_ms: o.end - o.start })),
  };
}

// The failed requests of a trace, by the change each belongs to. One belongs to a change that was
// under way while it ran, or had ended less than `slack` before. Whatever belongs to none is a
// stray. `ms` is how long a change kept visitors out, from its first failure to its last.
export function interruptions(trace: Sample[], changes: { start: number; end: number }[], slack = 2000) {
  const missed = trace.filter((p) => p.exit || p.status !== 200);
  const during = changes.map(({ start, end }) => missed.filter((p) => p.end >= start && p.start <= end + slack));
  return {
    stray: missed.filter((p) => !during.some((own) => own.includes(p))),
    changes: during.map((own, i) => ({
      after: own.map((p) => Math.round(p.start - changes[i].start)),
      statuses: own.map((p) => p.status),
      ms: own.length ? Math.round(own.at(-1)!.end - own[0].start) : 0,
    })),
  };
}

// The peer keeps making fresh TLS connections while Bun blocks in Incus.
// Append complete rounds so a reader never mistakes a partial move for downtime.
// `from` is the guest that asks, `address` where it finds a Node, and `pause` the seconds
// between two rounds.
export function startPeer(
  w: World,
  domain: string,
  nodes: readonly Node[],
  paths: string[],
  run: number,
  facts: unknown[],
  { from = "allowed" as Guest, address = (node: Node) => w.ips[node], pause = 0.15 } = {},
) {
  const width = nodes.length * paths.length;
  const unit = "proof-https-" + run;
  const dir = "/run/" + unit;
  const ca = exec(w, nodes[0], ["cat", "/var/lib/orbit/caddy/orbit-ca/root.crt"]);
  exec(w, from, ["tee", dir + ".crt"], ca + "\n");
  script(
    w,
    from,
    `
mkdir ${dir}
cd ${dir}
: >trace
cat >sample <<'SAMPLE'
set -eu
export LC_ALL=C
i=0
while ! test -f stop; do
  i=$((i+1))
  : >round
  for ip in "$@"; do
    for path in ${paths.join(" ")}; do
      : >body
      start=$EPOCHREALTIME
      rc=0
      response=$(curl -qsS --noproxy '*' --cacert ${dir}.crt \\
        --resolve "${domain}:443:$ip" -H 'Cache-Control: no-cache' \\
        --max-time ${nodes.length === 1 ? 2 : 0.7} --max-filesize 4096 -o body -w '%{http_code} %{remote_ip}' \\
        "https://${domain}$path" 2>>errors) || rc=$?
      end=$EPOCHREALTIME
      sha=$(sha256sum body)
      echo "$i $start $end $rc \${response%% *} \${sha%% *} $ip \${response#* } ${domain} $path" >>round
    done
  done
  if test "$1" = 127.0.0.1; then mv round broken; exit; fi
  cat round >>trace
  sleep ${pause}
done
SAMPLE
bash sample 127.0.0.1
systemd-run --unit=${unit} --property=RuntimeMaxSec=2500 --working-directory="$PWD" /bin/bash sample ${nodes.map(address).join(" ")}
`,
  );
  const evidence = { domain, nodes, paths, trace: [] as Sample[] };
  facts.push(evidence);
  function read(file = "trace") {
    const text = exec(w, from, ["cat", dir + "/" + file]);
    try {
      return parseSamples(text, width);
    } catch (error) {
      Object.assign(evidence, { raw: text });
      throw error;
    }
  }
  return {
    broken: () => read("broken")[0],
    samples() {
      evidence.trace = read();
      return evidence.trace;
    },
    stop() {
      try {
        script(
          w,
          from,
          `
systemctl is-active --quiet ${unit}
touch ${dir}/stop
timeout 15 bash -c 'while systemctl is-active --quiet ${unit}; do sleep 0.1; done'
! systemctl is-failed --quiet ${unit}
`,
        );
      } finally {
        evidence.trace = read();
        Object.assign(evidence, summarize(evidence.trace, width), {
          stderr: exec(w, from, ["tail", "-c", "2048", dir + "/errors"]),
        });
      }
      return evidence.trace;
    },
  };
}
