import { exec, execAsync, script, settle, type World } from "./incus";

export function listen(w: World, port: number) {
  exec(w, "app-dev", [
    "systemd-run",
    "--unit=listener-" + port,
    "--property=Type=exec",
    "/usr/bin/socat",
    `TCP4-LISTEN:${port},reuseaddr,fork`,
    "EXEC:/bin/cat",
  ]);
}

// Only a connect timeout is a candidate drop. ECONNREFUSED, bad routes,
// missing tools and failures of the outer Incus command stay errors.
type Peer = "allowed" | "denied" | "app-dev";
function connection(w: World, peer: Peer, port: number) {
  const host = peer === "app-dev" ? "127.0.0.1" : w.ips["app-dev"];
  const input = `
timeout 2 bash -c 'exec 3<>/dev/tcp/$1/$2' connect "$1" "$2" 2>&1
printf 'connect=%s' "$?"
`;
  return { host, args: ["bash", "-s", "--", host, String(port)], input };
}

export function probe(w: World, peer: Peer, port: number) {
  const { host, args, input } = connection(w, peer, port);
  return { peer, host, port, output: exec(w, peer, args, input, 10) };
}

// Rules do not change within one stage, so its connections can wait out their
// drop timeouts together. Each is still a fresh connection with its own result.
export function probeAll(w: World, targets: readonly (readonly [Peer, number])[]) {
  return settle(
    targets.map(async ([peer, port]) => {
      const { host, args, input } = connection(w, peer, port);
      return { peer, host, port, output: await execAsync(w, peer, args, input, 10) };
    }),
    [],
    "probe failed",
  );
}

export function inputRules(w: World) {
  const raw = exec(w, "app-dev", ["nft", "-j", "-a", "list", "chain", "inet", "orbit_firewall", "input"]);
  return JSON.parse(raw).nftables.flatMap((row: any) => (row.rule ? [row.rule] : []));
}

export function removeHandle(w: World, handle: number) {
  if (!Number.isSafeInteger(handle) || handle <= 0) throw Error("invalid handle");
  exec(w, "app-dev", ["nft", "delete", "rule", "inet", "orbit_firewall", "input", "handle", String(handle)]);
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
      "app-dev",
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
        "app-dev",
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
