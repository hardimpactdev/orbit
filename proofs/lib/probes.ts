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
    'curl -fsS --noproxy "*" --max-time 2 "http://$1:8080/health" 2>&1; printf "\\n%s" "$?"',
    "health",
    host,
  ]);
  const end = raw.lastIndexOf("\n");
  const exit = Number(raw.slice(end + 1));
  if (exit !== 0) return { exit, stderr: raw.slice(0, end) };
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
  const staged = exec(w, "gateway", ["sha256sum", root + "/current/bin/orbit-gateway"]).split(" ")[0];
  const bridge = health(w, w.ips.gateway);
  const loopback = health(w, "127.0.0.1");
  const pid = exec(w, "gateway", ["systemctl", "show", "orbit-gateway", "-p", "MainPID", "--value"]);
  return { process, current, staged, bridge, loopback, pid: Number(pid) };
}

export function brokerSample(w: World) {
  // Project inside the guest. Neither the authorization file nor /varz
  // (which includes connection details) belongs in command output.
  const [pid, uid, gid, dir, store, config, auth, pem_mode, sha256, clean, limits, after] = script(
    w,
    "gateway",
    `
systemctl show nats-server -p MainPID --value
id -u nats
getent group nats | cut -d: -f3
stat -c '%u:%g:%a' /etc/nats /var/lib/nats /etc/nats/{nats.conf,nats-auth.conf,ws.pem}
sha256sum /etc/nats/nats-auth.conf | cut -d' ' -f1
sed '/^max_connections: 43210$/d' /etc/nats/nats-auth.conf | sha256sum | cut -d' ' -f1
curl -qfsS --noproxy '*' --max-time 2 http://127.0.0.1:8222/varz |
  jq -er '[.max_connections, .config_load_time] | @tsv'
systemctl show nats-server -p MainPID --value
`,
  ).split("\n");
  const [max, config_load_time] = limits.split("\t");
  return {
    pid: +pid,
    after: +after,
    uid,
    gid,
    dir,
    store,
    config,
    auth,
    pem_mode,
    sha256,
    clean,
    max_connections: +max,
    config_load_time,
  };
}
