import { expect, test } from "bun:test";
import { nodeHealth } from "@/lib/nodeHealth";
import type { NodeDriftItem, OrbitNode } from "@/types";

const now = Date.parse("2026-12-11T12:00:00Z");
const before = (seconds: number) => new Date(now - seconds * 1000).toISOString();
const mac: OrbitNode = {
  name: "mac", host: "mac.lan", platform: "macos", roles: [], online: true,
  last_seen: before(2), version: "1.0", created_at: before(90), health: "unverified", agent: { state: "online" },
};
const tool: NodeDriftItem = {
  family: "tool", resource: "brew/bun", expected: "1.4", observed: "absent", matches: false, unverifiable: false,
};

test("a current heartbeat and expired report explain unverified state without a missing tool diagnosis", () => {
  const expired = nodeHealth({
    ...mac, drift: { reported_at: before(75), items: [{ ...tool, observed: null, unverifiable: true }] },
  }, now, { listReadAt: now });
  expect(expired).toMatchObject({
    presence: "online", heartbeat: "2s ago", report: "1m 15s ago (expired)",
    reason: "The state report had expired when the HUD last checked.", differences: [],
  });

  // Even a previously verified difference ages out while the drawer stays open.
  expect(nodeHealth({
    ...mac, health: "drifted", drift: { reported_at: before(5), items: [tool] },
  }, now + 82_000, { listReadAt: now })).toMatchObject({
    report: "1m 27s ago", differences: [], reason: "The Gateway reported differences. Item details are unavailable.",
  });
});

test("only verified differences from the fresh report are described", () => {
  const health = nodeHealth({
    ...mac, health: "drifted", drift: { reported_at: before(5), items: [
      tool,
      { ...tool, resource: "brew/php", expected: "8.5", observed: "8.4" },
      { ...tool, resource: "brew/git", unverifiable: true },
      { ...tool, family: "role", resource: "app-dev", expected: "in_sync", observed: "changed" },
    ] },
  }, now);
  expect(health.differences.map(({ label, detail }) => [label, detail])).toEqual([
    ["Tool · brew/bun", "Expected version 1.4 · Observed tool missing"],
    ["Tool · brew/php", "Expected version 8.5 · Observed version 8.4"],
    ["Role · app-dev", "Expected applied and in sync · Observed configuration or planned steps changed"],
  ]);
});

test("explains absent, incomplete and undisclosed reports separately", () => {
  expect(nodeHealth({ ...mac, drift: { reported_at: null, items: [] } }, now).reason).toContain("no state report");
  expect(nodeHealth({ ...mac, drift: { reported_at: before(3), items: [{ ...tool, unverifiable: true }] } }, now).reason).toContain("did not cover every check");
  expect(nodeHealth(mac, now).reason).toContain("Details are unavailable");
});

test("offline uses heartbeat information while healthy and agentless nodes stay quiet", () => {
  expect(nodeHealth({
    ...mac, online: false, health: "offline", agent: { state: "not_seen" }, last_seen: null,
  }, now)).toMatchObject({ heartbeat: "Never received", reason: "The Gateway has yet to receive a heartbeat from this agent." });
  expect(nodeHealth({ ...mac, online: false, health: "offline" }, now).reason).toContain("no current heartbeat");
  expect(nodeHealth({ ...mac, health: "healthy" }, now).reason).toBeNull();
  expect(nodeHealth({ ...mac, online: false, health: "agentless" }, now)).toMatchObject({ presence: "agentless", reason: null });
});

test("a healthy drawer stays quiet and keeps its reboot notice after an old snapshot ages past 75s", () => {
  const mini: OrbitNode = {
    ...mac, name: "mini", health: "healthy", reboot_required: true,
    drift: { reported_at: before(19), items: [] },
  };
  expect(nodeHealth(mini, now + 82_000, { listReadAt: now })).toMatchObject({
    presence: "online", healthLabel: "Health", report: "1m 41s ago", reason: null, showReboot: true,
  });
});

test("an incomplete report keeps the reason from the last read as the drawer ages", () => {
  const incomplete: OrbitNode = {
    ...mac, drift: { reported_at: before(5), items: [{ ...tool, observed: null, unverifiable: true }] },
  };
  expect(nodeHealth(incomplete, now + 82_000, { listReadAt: now })).toMatchObject({
    report: "1m 27s ago", reason: "The state report and heartbeat did not cover every check at the last refresh.",
  });
});

test("a verified agent binary difference uses heartbeat freshness independently", () => {
  const agent: OrbitNode = { ...mac, health: "drifted", drift: { reported_at: null, items: [
    { ...tool, resource: "agent/orbit-agent", observed: "1.0", drift: ["tool.agent_binary_mismatch"] },
  ] } };
  expect(nodeHealth(agent, now).differences[0]?.detail).toContain("binary differs");
  expect(nodeHealth(agent, now + 15_000).differences).toEqual([]);
});
