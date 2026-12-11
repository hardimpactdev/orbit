import { formatSeconds, secondsSince } from "@/lib/format";
import type { NodeDriftItem, OrbitNode } from "@/types";

// Gateway compares state by when it received the report (STATE_FRESH_SECS).
const REPORT_FRESH_MS = 75_000;
const HEARTBEAT_FRESH_MS = 15_000;

export function nodeSummary(node: OrbitNode): Omit<OrbitNode, "drift"> {
  const { name, host, roles, online, last_seen, version, created_at, health, agent, reboot_required, platform } = node;
  return { name, host, roles: roles ?? [], online, last_seen, version, created_at, health, agent, reboot_required, platform };
}

/** Keep only the node fields that the HUD consumes. */
export function nodeFromList(node: OrbitNode): OrbitNode {
  return { ...nodeSummary(node), drift: node.drift };
}

const roleStates: Record<string, string> = {
  in_sync: "applied and in sync",
  absent: "absent",
  not_applied: "not applied",
  changed: "configuration or planned steps changed",
  drifted: "applied steps differ",
};

function describeDifference(item: NodeDriftItem) {
  const { family, resource, expected, observed, drift } = item;
  const label = family === "role" ? `Role · ${resource}`
    : family === "tool" ? `Tool · ${resource}`
    : family === "firewall" ? "Host firewall"
    : resource === "apt_auto_upgrades" ? "Automatic apt upgrades"
    : resource === "fleet_root_ca" ? "Fleet root CA" : resource;

  let detail = `Expected ${expected} · Observed ${observed}`;
  if (family === "role" && observed !== null) {
    detail = `Expected ${roleStates[expected] ?? expected} · Observed ${roleStates[observed] ?? observed}`;
  } else if (family === "tool") {
    if (drift?.includes("tool.agent_binary_mismatch")) {
      detail = `Installed binary differs from the expected build · Reported version ${observed}`;
    } else {
      const wanted = expected === "any" ? "tool installed" : `version ${expected}`;
      const actual = observed === "absent" ? "tool missing" : `version ${observed}`;
      detail = `Expected ${wanted} · Observed ${actual}`;
      if (observed === expected || (expected === "any" && observed !== "absent")) {
        detail = `Tool differs from the desired state · Reported version ${observed}`;
      }
    }
  } else if (family === "firewall") {
    const differences = [
      drift?.includes("firewall.mode_mismatch") && detail,
      drift?.includes("firewall.table_drifted") && "Live rules differ from the expected rules",
      drift?.includes("firewall.transport_ports_mismatch") && "Reported transport ports differ from Gateway configuration",
    ].filter(Boolean);
    detail = differences.length ? differences.join(" · ") : "Firewall differs from the expected configuration";
  } else if (resource === "apt_auto_upgrades" && observed === "drifted") {
    detail = "Expected disabled · Observed automatic upgrades enabled";
  }

  return { key: `${family}/${resource}`, label, detail };
}

export function nodeHealth(
  node: OrbitNode,
  now: number,
  { readFailed = false, listReadAt = null }: { readFailed?: boolean; listReadAt?: number | null } = {},
) {
  const agentless = node.agent?.state === "agentless" || node.health === "agentless";
  const presence = agentless ? "agentless" : node.online === true ? "online" : node.online === false ? "offline" : undefined;
  const heartbeatAge = secondsSince(node.last_seen, now);
  const heartbeat = heartbeatAge !== null ? `${formatSeconds(heartbeatAge)} ago`
    : node.agent?.state === "not_seen" ? "Never received" : "Unavailable";

  const drift = readFailed ? undefined : node.drift;
  const reportedAt = drift?.reported_at;
  const reportAge = secondsSince(reportedAt, now);
  const reportTime = Date.parse(reportedAt ?? "");
  // Only explain the Gateway's assessment using the report age when the list was requested.
  const expiredAtRead = node.health === "unverified" && listReadAt !== null &&
    listReadAt - reportTime >= REPORT_FRESH_MS;
  const report = reportAge !== null ? `${formatSeconds(reportAge)} ago${expiredAtRead ? " (expired)" : ""}`
    : reportedAt === null ? "None available" : "Unavailable";
  // Age can limit how long we show old item details without changing the Gateway's health word.
  const reportFresh = reportAge !== null && now - reportTime < REPORT_FRESH_MS;
  const heartbeatFresh = heartbeatAge !== null && now - Date.parse(node.last_seen ?? "") < HEARTBEAT_FRESH_MS;
  const items = drift?.items ?? [];
  const differences = presence === "online" && node.health === "drifted"
    ? items.filter((item) => item.matches === false && item.unverifiable === false &&
        typeof item.observed === "string" &&
        (item.family === "tool" && item.resource.startsWith("agent/") ? heartbeatFresh : reportFresh))
      .map(describeDifference)
    : [];

  let reason: string | null = null;
  if (readFailed) {
    reason = "Could not refresh node status. Showing the last known status.";
  } else if (presence === "offline") {
    reason = node.agent?.state === "not_seen" ? "The Gateway has yet to receive a heartbeat from this agent."
      : "The Gateway has no current heartbeat from this agent.";
  } else if (presence === "online") {
    if (node.health === "unverified") {
      reason = expiredAtRead ? "The state report had expired when the HUD last checked."
        : reportedAt === null ? "The Gateway had no state report when the HUD last checked."
        : reportAge !== null && items.some((item) => item.unverifiable === true)
          ? "The state report and heartbeat did not cover every check at the last refresh."
          : "The Gateway could not verify all checks. Details are unavailable.";
    } else if (node.health === "drifted") {
      if (differences.length === 0) {
        reason = "The Gateway reported differences. Item details are unavailable.";
      } else if (items.some((item) => item.unverifiable === true)) {
        reason = "Some checks were unverified at the last refresh.";
      }
    }
  }

  return {
    presence, heartbeat, report, reason, differences, agentless,
    healthLabel: readFailed ? "Last known health" : "Health",
    showReboot: !readFailed && !expiredAtRead && !agentless && node.reboot_required === true,
  };
}
