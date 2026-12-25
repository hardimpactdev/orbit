import { exec, execAsync, script, settle, type Guest, type World } from "./incus";

export type Protocol = "tcp" | "udp";
export type Family = 4 | 6;

// IPv4 goes over the proof bridge as it is. IPv6 needs addresses of its own, which
// `addressIPv6` gives the guests for as long as they run.
export const address6 = (w: World, guest: Guest) => "fd42:0f:0f::" + w.ips[guest].split(".")[3];
export async function addressIPv6(w: World, guests: readonly Guest[]) {
  await settle(
    guests.map((g) =>
      execAsync(w, g, [
        "bash",
        "-ec",
        'sysctl -qw net.ipv6.conf.eth0.disable_ipv6=0; ip -6 addr add "$1/64" dev eth0 nodad',
        "address",
        address6(w, g),
      ]),
    ),
  );
}

export function listen(w: World, port: number, protocol: Protocol = "tcp", family: Family = 4) {
  const address = protocol === "tcp" ? `TCP${family}-LISTEN:${port},reuseaddr` : `UDP${family}-RECVFROM:${port},reuseaddr`;
  exec(w, "node-a", [
    "systemd-run",
    "--unit=listener-" + port + (protocol === "tcp" && family === 4 ? "" : `-${protocol}${family}`),
    "--property=Type=exec",
    "/usr/bin/socat",
    address + (family === 6 ? ",ipv6only=1" : "") + ",fork",
    "EXEC:/bin/cat",
  ]);
}

// Only a connect timeout is a candidate drop. ECONNREFUSED, bad routes,
// missing tools and failures of the outer Incus command stay errors.
// UDP has no connection, so a datagram has to come back from the echo instead.
export type Peer = "allowed" | "denied" | "node-a";
export type Target = readonly [peer: Peer, port: number, protocol?: Protocol, family?: Family];
function connection(w: World, [peer, port, protocol = "tcp", family = 4]: Target) {
  const host =
    peer === "node-a" ? (family === 6 ? "::1" : "127.0.0.1") : family === 6 ? address6(w, "node-a") : w.ips["node-a"];
  const input =
    protocol === "tcp"
      ? `
timeout 2 bash -c 'exec 3<>/dev/tcp/$1/$2' connect "$1" "$2" 2>&1
printf 'connect=%s' "$?"
`
      : `
timeout 2 bash -c 'exec 3<>/dev/udp/$1/$2; printf proof >&3; read -r -N5 -u3 reply; test "$reply" = proof' connect "$1" "$2" 2>&1
printf 'connect=%s' "$?"
`;
  return { peer, host, port, protocol, family, args: ["bash", "-s", "--", host, String(port)], input };
}

export function probe(w: World, ...target: Target) {
  const { args, input, ...where } = connection(w, target);
  return { ...where, output: exec(w, where.peer, args, input, 10) };
}

// Rules do not change within one stage, so its connections can wait out their
// drop timeouts together. Each is still a fresh connection with its own result.
export function probeAll(w: World, targets: readonly Target[]) {
  return settle(
    targets.map(async (target) => {
      const { args, input, ...where } = connection(w, target);
      return { ...where, output: await execAsync(w, where.peer, args, input, 10) };
    }),
    [],
    "probe failed",
  );
}

// A plain peer keeps opening SSH on the Node and reading the Gateway's health while the
// rules change. Neither may ever fail, whatever the proof does to other ports.
export function startHealth(w: World) {
  exec(
    w,
    "allowed",
    ["tee", "/run/proof-health.sh"],
    `
: >/run/proof-health
while ! test -f /run/proof-health.stop; do
  rc=0; timeout 2 bash -c 'exec 3<>/dev/tcp/${w.ips["node-a"]}/22' 2>/dev/null || rc=$?
  hub=0; timeout 2 bash -c 'exec 3<>/dev/tcp/${w.ips.gateway}/8080; printf "GET /health HTTP/1.0\\r\\n\\r\\n" >&3; read -r _ code _ <&3; test "$code" = 200' 2>/dev/null || hub=$?
  echo "$EPOCHREALTIME $rc $hub" >>/run/proof-health
  sleep 0.2
done
`,
  );
  exec(w, "allowed", ["systemd-run", "--quiet", "--unit=proof-health", "bash", "/run/proof-health.sh"]);
  return () => {
    script(
      w,
      "allowed",
      "touch /run/proof-health.stop; timeout 10 bash -c 'while systemctl is-active --quiet proof-health; do sleep 0.1; done'",
    );
    const samples = exec(w, "allowed", ["cat", "/run/proof-health"]).split("\n");
    return { samples: samples.length, failed: samples.filter((line) => !line.endsWith(" 0 0")) };
  };
}

export function inputRules(w: World) {
  const raw = exec(w, "node-a", ["nft", "-j", "-a", "list", "chain", "inet", "orbit_firewall", "input"]);
  return JSON.parse(raw).nftables.flatMap((row: any) => (row.rule ? [row.rule] : []));
}

export function removeHandle(w: World, handle: number) {
  if (!Number.isSafeInteger(handle) || handle <= 0) throw Error("invalid handle");
  exec(w, "node-a", ["nft", "delete", "rule", "inet", "orbit_firewall", "input", "handle", String(handle)]);
}

// Hold only the attested Agent process. The listener and kernel keep running.
// SIGSTOP is asynchronous, so wait for the whole thread group before changing
// nftables. The callback is synchronous, like the Incus exec calls it wraps.
export function withAgentPaused<T>(w: World, pid: number, measure: () => T, run = script): T {
  if (!Number.isSafeInteger(pid) || pid <= 1) throw Error("missing attested Agent PID");
  const check = `test "$(systemctl show orbit-agent -p MainPID --value)" = "${pid}"`;
  let primary;
  try {
    run(
      w,
      "node-a",
      `${check}
kill -STOP ${pid}
for i in {1..100}; do
  if awk '/^State:/ { count++; if ($2 != "T") running++ } END { exit !(count && !running) }' /proc/${pid}/task/*/status; then
    exit 0
  fi
  sleep 0.02
done
exit 1`,
      6,
    );
    return measure();
  } catch (error) {
    primary = error;
    throw error;
  } finally {
    try {
      run(
        w,
        "node-a",
        `${check}
kill -CONT ${pid}`,
        6,
      );
    } catch (error) {
      if (!primary) throw error;
      throw new AggregateError([primary, error], "probe and SIGCONT failed");
    }
  }
}
