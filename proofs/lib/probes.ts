import { exec, script, type World } from "./incus";
import { root } from "./world";

// Keep both PID samples. A restart during hashing invalidates the observation.
export function processSample(w: World, service: "orbit-agent" | "orbit-gateway") {
  const guest = service === "orbit-agent" ? "app-dev" : "gateway";
  const [pid, sha256, after] = script(
    w,
    guest,
    `
pid=$(systemctl show ${service} -p MainPID --value)
echo "$pid"
sha256sum "/proc/$pid/exe" | cut -d' ' -f1
systemctl show ${service} -p MainPID --value
`,
  ).split("\n");
  return { pid: Number(pid), sha256, after: Number(after) };
}

export function health(w: World, host: string) {
  const raw = exec(w, "gateway", [
    "bash",
    "-c",
    'curl -fsS --noproxy "*" --max-time 2 "http://$1:8080/health"; printf "\\n%s" "$?"',
    "health",
    host,
  ]);
  const end = raw.lastIndexOf("\n");
  const exit = Number(raw.slice(end + 1));
  if (exit !== 0) return { exit };
  try {
    const { status, version } = JSON.parse(raw.slice(0, end));
    return { exit, status, version };
  } catch {
    throw Error("invalid health response");
  }
}

export function gatewaySample(w: World) {
  const process = processSample(w, "orbit-gateway");
  const current = exec(w, "gateway", ["readlink", root + "/current"]);
  const bridge = health(w, w.ips.gateway);
  const loopback = health(w, "127.0.0.1");
  const pid = exec(w, "gateway", [
    "systemctl",
    "show",
    "orbit-gateway",
    "-p",
    "MainPID",
    "--value",
  ]);
  return { process, current, bridge, loopback, pid: Number(pid) };
}

export function brokerSample(w: World) {
  const [pid, owner_mode, sha256, stale, reloaded] = script(
    w,
    "gateway",
    `
file=/etc/nats/nats-auth.conf
systemctl show nats-server -p MainPID --value
stat -c '%u:%g:%a' "$file"
sha256sum "$file" | cut -d' ' -f1
grep -Fxc '# proof-stale' "$file" || test $? = 1
if test -f /run/proof-nats-reloaded; then echo yes; else echo no; fi
`,
  ).split("\n");
  return { pid: Number(pid), owner_mode, sha256, stale: Number(stale), reloaded };
}
