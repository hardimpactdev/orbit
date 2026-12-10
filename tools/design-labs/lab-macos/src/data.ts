export type ScenarioId =
  | "enroll-on-net"
  | "enroll-unknown-ip"
  | "enroll-off-net"
  | "healthy"
  | "maintenance"
  | "offline";

export interface ScenarioMeta {
  id: ScenarioId;
  label: string;
  short: string;
  description: string;
}

export const SCENARIOS: ScenarioMeta[] = [
  {
    id: "enroll-on-net",
    label: "Enroll (On Orbit Network)",
    short: "On-Net Enroll",
    description: "First launch from .dmg when gateway.orbit recognizes this Mac's IP.",
  },
  {
    id: "enroll-unknown-ip",
    label: "Enroll (Unknown IP)",
    short: "Unknown IP",
    description: "On Orbit network, but this Mac's IP is not registered on the Gateway yet.",
  },
  {
    id: "enroll-off-net",
    label: "Enroll (Off Orbit Network)",
    short: "Off-Net Enroll",
    description: "Fresh/roaming Mac that must join the Orbit network before NATS connects.",
  },
  {
    id: "healthy",
    label: "Connected (Healthy)",
    short: "Healthy",
    description: "Steady-state LaunchDaemon connected to NATS with pending Brew updates.",
  },
  {
    id: "maintenance",
    label: "Maintenance Running",
    short: "Maintenance",
    description: "Active brew.upgrade operation with one cask waiting for an app to quit.",
  },
  {
    id: "offline",
    label: "Offline / Reconnecting",
    short: "Offline",
    description: "Roaming or waking from sleep while NATS reconnects.",
  },
];

export interface ManagedTool {
  name: string;
  kind: "formula" | "cask" | "system";
  current: string;
  latest: string;
  outdated: boolean;
  needsQuit?: boolean;
  /** The name people know the tool by, as shown in the panel. */
  title: string;
}

export const MOCK_TOOLS: ManagedTool[] = [
  { name: "git", title: "Git", kind: "formula", current: "2.48.1", latest: "2.49.0", outdated: true },
  { name: "gh", title: "GitHub CLI", kind: "formula", current: "2.67.0", latest: "2.68.1", outdated: true },
  { name: "ghostty", title: "Ghostty", kind: "cask", current: "1.1.2", latest: "1.1.3", outdated: true, needsQuit: true },
  { name: "1password", title: "1Password", kind: "cask", current: "8.10.64", latest: "8.10.66", outdated: true },
  { name: "orbit-agent", title: "Orbit Agent", kind: "system", current: "0.4.2", latest: "0.4.2", outdated: false },
  { name: "composer", title: "Composer", kind: "formula", current: "2.8.12", latest: "2.8.12", outdated: false },
  { name: "docker", title: "Docker", kind: "cask", current: "4.50.0", latest: "4.50.0", outdated: false },
  { name: "jq", title: "jq", kind: "formula", current: "1.7.1", latest: "1.7.1", outdated: false },
  { name: "node", title: "Node.js", kind: "formula", current: "24.11.1", latest: "24.11.1", outdated: false },
  { name: "php", title: "PHP", kind: "formula", current: "8.4.14", latest: "8.4.14", outdated: false },
  { name: "pnpm", title: "pnpm", kind: "formula", current: "10.20.0", latest: "10.20.0", outdated: false },
  { name: "raycast", title: "Raycast", kind: "cask", current: "1.94.0", latest: "1.94.0", outdated: false },
  { name: "ripgrep", title: "ripgrep", kind: "formula", current: "14.1.1", latest: "14.1.1", outdated: false },
];

export interface ManagedProcess {
  /** launchd label. */
  label: string;
  name: string;
  scope: "system" | "brew";
  status: "running" | "stopped";
  pid?: number;
}

export const MOCK_PROCESSES: ManagedProcess[] = [
  { label: "homebrew.mxcl.postgresql@17", name: "postgresql@17", scope: "brew", status: "running", pid: 891 },
  { label: "homebrew.mxcl.redis", name: "redis", scope: "brew", status: "running", pid: 904 },
  { label: "homebrew.mxcl.php", name: "php-fpm", scope: "brew", status: "running", pid: 913 },
  { label: "homebrew.mxcl.caddy", name: "caddy", scope: "brew", status: "stopped" },
  { label: "dev.hardimpact.orbit-agent", name: "orbit-agent", scope: "system", status: "running", pid: 412 },
  { label: "com.tailscale.ipn.macsys", name: "tailscaled", scope: "system", status: "running", pid: 318 },
];

export interface OrbitNetwork {
  id: string;
  name: string;
  endpoint: string;
  ip: string;
}

export const MOCK_NETWORKS: OrbitNetwork[] = [
  { id: "home", name: "Home Orbit", endpoint: "vpn.hardimpact.dev:51820", ip: "10.20.0.42" },
  { id: "staging", name: "Staging Orbit", endpoint: "staging.hardimpact.dev:51820", ip: "10.30.0.18" },
];

export interface ActivityItem {
  id: string;
  kind: "scan" | "update" | "restart" | "reconnect" | "enroll";
  /** Plain-language line for the panel. */
  title: string;
  detail?: string;
  day: "Today" | "Yesterday" | "Earlier";
  time: string;
  status: "ok" | "error";
}

export const MOCK_ACTIVITY: ActivityItem[] = [
  { id: "1", kind: "scan", title: "Checked for updates", detail: "4 updates available", day: "Today", time: "15:58", status: "ok" },
  { id: "2", kind: "restart", title: "Restarted redis", day: "Today", time: "11:20", status: "ok" },
  { id: "3", kind: "reconnect", title: "Reconnected after sleep", detail: "Asleep for 14 min", day: "Today", time: "08:42", status: "ok" },
  { id: "4", kind: "update", title: "Updated Node.js, pnpm and jq", day: "Yesterday", time: "17:05", status: "ok" },
  { id: "5", kind: "update", title: "Docker update failed", detail: "Docker was running", day: "Yesterday", time: "17:04", status: "error" },
  { id: "6", kind: "scan", title: "Checked for updates", detail: "7 updates available", day: "Yesterday", time: "09:00", status: "ok" },
  { id: "7", kind: "restart", title: "Restarted postgresql@17", day: "Earlier", time: "Mon", status: "ok" },
  { id: "8", kind: "enroll", title: "Enrolled in Orbit", detail: "As nicks-macbook", day: "Earlier", time: "2 Dec", status: "ok" },
];
