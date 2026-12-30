// The Nodes page's invented records. Names, roles and platforms come from `../shared/fleet`, the operators'
// firewall rules from `../firewall/fixture`. Addresses are from the ranges for documentation.
import { NODES, type StateName } from "../shared";
import { store, type LiveMatch } from "../firewall/fixture";
import type { History, Scene } from "../recording/history";

export interface Metrics {
  /** The load of each core, from 0 to 1. */
  readonly cores: readonly number[];
  /** Used and total, in GiB. */
  readonly memory: readonly [number, number];
  readonly disk: readonly [number, number];
  readonly swap: readonly [number, number];
  readonly uptime: string;
}

/** From which share of its processor or memory a node is amber, and red. */
export const FULL = { warn: 0.8, bad: 0.9 } as const;
/** The same of its disk, which is amber too where it is full before long. */
export const DISK_FULL = { warn: 0.9, bad: 0.95 } as const;

/** One thing Doctor compares: what Orbit expects with what the node reports. */
export interface Check {
  readonly family: string;
  readonly name: string;
  readonly status: "ok" | "drift" | "unverifiable";
  readonly message?: string;
}

export interface NodeRecord {
  readonly id: string;
  readonly name: string;
  readonly platform: "linux" | "macos";
  readonly roles: readonly string[];
  readonly connection: "Online" | "Offline" | "Agentless" | "Not seen";
  readonly health: "Healthy" | "Drifted" | "Unverified" | "Offline" | "Not applicable";
  /** Why its health is not known, or not good. */
  readonly reason?: string;
  readonly updating?: string;
  readonly heartbeat: string;
  readonly report: string;
  readonly reportExpired?: boolean;
  readonly architecture: string;
  readonly version?: string;
  readonly tld?: string;
  readonly wireguard: string;
  readonly lan?: string;
  readonly ssh: string;
  readonly reboot?: boolean;
  readonly failure?: { readonly step: string; readonly code: string };
  /** An exporter measures it. */
  readonly tracked: boolean;
  readonly metrics?: Metrics;
  readonly checks: readonly Check[];
}

const fleet = (id: string) => {
  const { name, platform, roles } = NODES.find((node) => node.id === id)!;
  return { id, name, platform, roles };
};
const ok = (family: string, ...names: string[]): Check[] => names.map((name) => ({ family, name, status: "ok" }));

export const NODE_RECORDS = store<readonly NodeRecord[]>([
  {
    ...fleet("node-1"),
    connection: "Online",
    health: "Healthy",
    heartbeat: "3s ago",
    report: "21s ago",
    architecture: "x86_64",
    version: "1.42.0",
    tld: "example.com",
    wireguard: "192.0.2.11",
    ssh: "orbit@192.0.2.11:22",
    tracked: true,
    metrics: {
      cores: [0.21, 0.14, 0.32, 0.08, 0.17, 0.26, 0.12, 0.14],
      memory: [34.6, 64],
      disk: [451, 960],
      swap: [0.2, 8],
      uptime: "41d 6h",
    },
    checks: [
      ...ok("role", "hub", "app-prod", "app-dev", "database"),
      ...ok("tool", "agent/orbit-agent", "frankenphp", "postgresql-17"),
      ...ok("firewall", "ufw"),
      ...ok("system", "apt_auto_upgrades", "time_sync"),
    ],
  },
  {
    ...fleet("node-2"),
    connection: "Online",
    health: "Healthy",
    updating: "Hub release",
    heartbeat: "5s ago",
    report: "34s ago",
    architecture: "arm64",
    version: "1.41.3",
    tld: "example.test",
    wireguard: "192.0.2.12",
    lan: "198.51.100.12",
    ssh: "orbit@192.0.2.12:22",
    tracked: true,
    metrics: {
      cores: [0.68, 0.57, 0.74, 0.51, 0.33, 0.29, 0.22, 0.18, 0.12, 0.06],
      memory: [18.6, 32],
      disk: [616, 994],
      swap: [1.4, 4],
      uptime: "9d 2h",
    },
    checks: [...ok("role", "app-dev", "runner"), ...ok("tool", "agent/orbit-agent", "bun", "uv"), ...ok("system", "sleep")],
  },
  {
    ...fleet("node-3"),
    connection: "Online",
    health: "Drifted",
    heartbeat: "2s ago",
    report: "48s ago",
    architecture: "x86_64",
    version: "1.42.0",
    tld: "example.test",
    wireguard: "192.0.2.13",
    lan: "198.51.100.13",
    ssh: "orbit@192.0.2.13:22",
    reboot: true,
    tracked: true,
    metrics: {
      cores: [0.66, 0.31, 0.18, 0.12, 0.09, 0.11, 0.04, 0.07, 0.05, 0.08, 0.03, 0.06, 0.02, 0.05, 0.03, 0.04],
      memory: [27.5, 64],
      disk: [1577, 1900],
      swap: [2.6, 8],
      uptime: "12d 3h",
    },
    checks: [
      ...ok("role", "app-dev", "runner"),
      ...ok("tool", "agent/orbit-agent"),
      { family: "tool", name: "frankenphp", status: "drift", message: "Expected version 1.11.1 · Observed version 1.11.0" },
      { family: "firewall", name: "ufw", status: "drift", message: "Live rules differ from the expected rules" },
      ...ok("system", "apt_auto_upgrades"),
      { family: "system", name: "time_sync", status: "unverifiable", message: "No current observation" },
    ],
  },
  {
    ...fleet("node-4"),
    connection: "Offline",
    health: "Offline",
    reason: "The Hub has no current heartbeat from this agent.",
    heartbeat: "2h ago",
    report: "2h ago",
    reportExpired: true,
    architecture: "arm64",
    version: "1.41.3",
    tld: "example.test",
    wireguard: "192.0.2.14",
    ssh: "orbit@192.0.2.14:22",
    tracked: false,
    checks: [
      { family: "role", name: "app-dev", status: "unverifiable", message: "No current observation" },
      { family: "tool", name: "agent/orbit-agent", status: "unverifiable", message: "No current observation" },
    ],
  },
]);

/** Eleven more, for a fleet of fifteen: its disk, the share of it that is used, its memory and what runs on it. */
const MORE = [
  ["node-5", "linux", ["app-prod"], 900, 0.38, 64, 0.17],
  ["node-6", "macos", ["app-dev"], 500, 0.52, 16, 0.08],
  ["node-7", "linux", ["app-prod", "database"], 994, 0.71, 128, 0.31],
  ["node-8", "linux", ["runner"], 1900, 0.44, 64, 0.22],
  ["node-9", "linux", ["app-dev"], 240, 0.3, 16, 0.05],
  ["node-10", "macos", ["app-dev", "runner"], 480, 0.66, 24, 0.19],
  ["node-11", "macos", ["runner"], 994, 0.57, 32, 0.14],
  ["node-12", "linux", ["app-prod"], 1900, 0.49, 128, 0.24],
  ["node-13", "linux", ["hub"], 120, 0.75, 8, 0.04],
  ["node-14", "linux", ["app-dev", "runner"], 3800, 0.35, 256, 0.18],
  ["node-15", "macos", ["app-dev"], 960, 0.27, 32, 0.09],
] as const;
export const MORE_NODES: readonly NodeRecord[] = MORE.map(([id, platform, roles, size, used, memory, load], index) => ({
  id,
  name: id,
  platform,
  roles,
  connection: "Online",
  health: "Healthy",
  heartbeat: `${2 + (index % 4)}s ago`,
  report: `${18 + index * 3}s ago`,
  architecture: platform === "macos" ? "arm64" : "x86_64",
  version: "1.42.0",
  tld: roles.some((role) => role === "app-prod") ? "example.com" : "example.test",
  wireguard: `192.0.2.${15 + index}`,
  ssh: `orbit@192.0.2.${15 + index}:22`,
  tracked: true,
  metrics: {
    cores: Array.from({ length: 8 }, (_, core) => Math.min(1, load * (0.6 + ((core * 5 + index) % 8) / 8.75))),
    memory: [memory * (0.34 + ((index * 7) % 11) / 32), memory],
    disk: [size * used, size],
    swap: [0, 8],
    uptime: `${4 + ((index * 17) % 60)}d ${(index * 5) % 24}h`,
  },
  checks: [...ok("role", ...roles), ...ok("tool", "agent/orbit-agent")],
}));

/** The nodes as the state of the fleet has them. What they do now is where their lines in the recording end. */
export function nodesIn(nodes: readonly NodeRecord[], { calm = false, fresh = false, large = false }: Scene, { machines, safety: { restarts } }: Pick<History, "machines" | "safety">): readonly NodeRecord[] {
  const shown = fresh ? nodes.slice(0, 1) : large ? [...nodes, ...MORE_NODES] : nodes;
  return shown.map((node): NodeRecord => {
    const { reboot: _, ...plain } = calm ? inState(node, "healthy") : node;
    const now = machines.find(({ id }) => id === node.id)?.now;
    return {
      ...plain,
      ...(restarts.includes(node.id) && { reboot: true }),
      ...(now && plain.metrics && { metrics: { ...measuredAt(plain.metrics, now), ...(fresh && { uptime: "1h 4m" }) } }),
    };
  });
}

/** Its cores keep their differences, and are together as busy as it is. */
function measuredAt({ cores, memory: [, size], ...metrics }: Metrics, now: { readonly cpu: number; readonly memory: number }): Metrics {
  const more = now.cpu - cores.reduce((sum, core) => sum + core, 0) / cores.length;
  return { ...metrics, cores: cores.map((core) => Math.min(1, Math.max(0.01, core + more))), memory: [now.memory * size, size] };
}

/** The states of a node that the fleet has no example of. The inspector puts the open node in them. */
export const NODE_STATES = [
  "as it is",
  "healthy",
  "updating",
  "unverified",
  "report expired",
  "not seen",
  "offline",
  "setup failed",
  "agentless",
] as const;

const unverified = (checks: readonly Check[]) =>
  checks.map((check): Check => ({ ...check, status: "unverifiable", message: "No current observation" }));

/** Nothing measures a node that does not answer. */
const unmeasured = ({ metrics: _, ...node }: NodeRecord): NodeRecord => node;

export function inState(node: NodeRecord, state: string): NodeRecord {
  if (state === "as it is") return node;
  const { updating: _, reason: __, reboot: ___, failure: ____, reportExpired: _____, ...plain } = node;
  const online: NodeRecord = { ...plain, connection: "Online", health: "Healthy", heartbeat: "3s ago", report: "21s ago" };
  switch (state) {
    case "updating":
      return { ...online, updating: "Hub release" };
    case "unverified":
      return {
        ...online,
        health: "Unverified",
        reason: "The latest report did not cover every check.",
        checks: node.checks.map((check, index) =>
          index % 3 ? { family: check.family, name: check.name, status: "ok" } : { ...check, status: "unverifiable", message: "No current observation" },
        ),
      };
    case "report expired":
      return {
        ...online,
        health: "Unverified",
        reason: "State report expired. Orbit cannot verify the current configuration.",
        report: "4m ago",
        reportExpired: true,
        checks: unverified(node.checks),
      };
    case "not seen":
      return {
        ...unmeasured(online),
        connection: "Not seen",
        health: "Unverified",
        reason: "The Hub has never received a heartbeat from this agent.",
        heartbeat: "Never received",
        report: "None received",
        checks: [],
      };
    case "offline":
      return {
        ...unmeasured(online),
        connection: "Offline",
        health: "Offline",
        reason: "The Hub has no current heartbeat from this agent.",
        heartbeat: "2h ago",
        report: "2h ago",
        reportExpired: true,
        checks: unverified(node.checks),
      };
    case "setup failed":
      return { ...online, failure: { step: "configure_roles", code: "node.role_failed" } };
    case "agentless":
      return { ...online, connection: "Agentless", health: "Not applicable", checks: [] };
    default:
      return { ...online, checks: node.checks.map(({ family, name }) => ({ family, name, status: "ok" })) };
  }
}

/** One word for a node. */
export function nodeStatus(node: NodeRecord): { label: string; state?: StateName } {
  if (node.updating) return { label: "Updating", state: "running" };
  if (node.connection === "Offline") return { label: "Offline", state: "failed" };
  if (node.failure) return { label: "Failed", state: "failed" };
  if (node.health === "Drifted" || node.health === "Unverified") return { label: node.health, state: "attention" };
  return { label: node.connection };
}
export const needsAttention = (node: NodeRecord) =>
  node.connection === "Offline" || !!node.failure || node.health === "Drifted" || node.health === "Unverified";

/** Orbit's own rules on a node, and what the node reports that nobody asked for. */
export interface LiveRule {
  readonly name: string;
  readonly port: string;
  readonly protocol: string;
  readonly action: "allow" | "deny";
  readonly source: string;
  readonly match: LiveMatch;
}
export const ORBIT_RULES: Readonly<Record<string, readonly LiveRule[]>> = {
  "node-1": [
    { name: "orbit-wireguard", port: "51820", protocol: "udp", action: "allow", source: "any", match: "exact" },
    { name: "orbit-hub", port: "8443", protocol: "tcp", action: "allow", source: "192.0.2.0/24 on wg0", match: "exact" },
    { name: "orbit-ssh", port: "22", protocol: "tcp", action: "allow", source: "192.0.2.0/24 on wg0", match: "exact" },
  ],
  "node-3": [
    { name: "orbit-wireguard", port: "51820", protocol: "udp", action: "allow", source: "any", match: "exact" },
    { name: "orbit-ssh", port: "22", protocol: "tcp", action: "allow", source: "192.0.2.11 on wg0", match: "drift" },
    { name: "orbit-exporter", port: "9100", protocol: "tcp", action: "allow", source: "192.0.2.11 on wg0", match: "missing" },
  ],
};
export const UNKNOWN_RULES: Readonly<Record<string, readonly LiveRule[]>> = {
  "node-3": [{ name: "temporary web server", port: "8088", protocol: "tcp", action: "allow", source: "any", match: "drift" }],
};

/** What Doctor on an older Hub counts for a node, instead of the checks themselves. */
export const DOCTOR_ISSUES = [
  { code: "tool.version_mismatch", findings: 1, resource: "tool frankenphp", since: "3h ago" },
  { code: "firewall.table_drifted", findings: 3, resource: "firewall ufw", since: "26m ago" },
] as const;
