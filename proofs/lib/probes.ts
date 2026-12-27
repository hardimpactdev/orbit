import { exec, script, type Guest, type World } from "./incus";
import { busConfig, root } from "./world";

// The guest that runs the Hub, whose Node has the same name.
export const hubGuest = "gateway";

// Keep both PID samples. A restart during hashing invalidates the observation.
export function processSample(w: World, service: "orbit-agent" | "orbit-hub") {
  const guest = service === "orbit-agent" ? "node-a" : "gateway";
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

export function hubSample(w: World) {
  const process = processSample(w, "orbit-hub");
  const current = exec(w, "gateway", ["readlink", root + "/current"]);
  const staged = exec(w, "gateway", ["sha256sum", root + "/current/bin/orbit-hub"]).split(" ")[0];
  const bridge = health(w, w.ips.gateway);
  const loopback = health(w, "127.0.0.1");
  const pid = exec(w, "gateway", ["systemctl", "show", "orbit-hub", "-p", "MainPID", "--value"]);
  return { process, current, staged, bridge, loopback, pid: Number(pid) };
}

// The message bus as it runs on `guest`. The digest stands for its config, which holds its key.
export function busSample(w: World, guest: Guest = hubGuest) {
  const [pid, exe, mode, config, after] = script(
    w,
    guest,
    `
pid=$(systemctl show orbit-bus -p MainPID --value)
echo "$pid"
sha256sum "/proc/$pid/exe" | cut -d' ' -f1
stat -c '%U:%G:%a' ${busConfig}
sha256sum ${busConfig} | cut -d' ' -f1
systemctl show orbit-bus -p MainPID --value
`,
  ).split("\n");
  return { pid: +pid, after: +after, exe, mode, config };
}

// What a running bus says about itself: who is connected, and how many the Hub's list names.
export type BusReport = {
  directory: { version: number; principals: number } | null;
  connections: { principal: string; remote: string }[];
  nodes_online: string[];
  counters: Record<"delivered" | "missed" | "quota_refused" | "forbidden" | "refused_connections" | "revoked_connections", number>;
};
export function inspectBus(w: World, guest: Guest = hubGuest): BusReport {
  const { directory, connections, nodes_online, counters } = JSON.parse(
    script(
      w,
      guest,
      `ORBIT_BUS_CONFIG=${busConfig} "$(readlink "/proc/$(systemctl show orbit-bus -p MainPID --value)/exe")" inspect quic://${w.ips[guest]}:4470`,
    ),
  );
  return {
    directory: directory && { version: directory.version, principals: directory.principals },
    connections: connections.map(({ principal, remote }: any) => ({ principal, remote })),
    nodes_online,
    counters,
  };
}
