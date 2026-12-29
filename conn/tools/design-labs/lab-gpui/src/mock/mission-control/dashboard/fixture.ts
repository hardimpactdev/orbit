// The Dashboard has no records of its own: it shows the other pages', so a count, a state and a link here are what
// their page says. Only what the Hub tells about itself is invented here.
import { useMemo } from "react";
import { PROVIDERS } from "../ai-router/fixture";
import { RULES, ruleTitle, type FirewallRule } from "../firewall/fixture";
import { RECORDS } from "../instances/fixture";
import { DOCTOR_ISSUES, needsAttention, NODE_RECORDS, nodeStatus, type NodeRecord } from "../nodes/fixture";
import { isFailed, isTurn, OPERATIONS, targetName } from "../operations/fixture";
import { isProblem, PROCESSES, processState } from "../processes/fixture";
import { ago, now, ownerName } from "../processes/workload";
import { PROJECT_RECORDS } from "../projects/fixture";
import { ROUTES } from "../routes/fixture";
import { SCHEDULES } from "../schedules/fixture";
import { instanceName, type Place, type StateName } from "../shared";

/** A state in words. An ordinary one has no `state`. */
export interface State {
  readonly words: string;
  readonly state?: StateName | undefined;
}
const plain = (word: string) => word.charAt(0).toUpperCase() + word.slice(1);

export interface NodeRow {
  readonly id: string;
  readonly name: string;
  readonly state: State;
  readonly address: string;
  /** Shares of what it has. A node that nothing measures has none. */
  readonly metrics?: { readonly cpu: number; readonly memory: number; readonly disk: number; readonly uptime: string } | undefined;
}
const nodeRow = (node: NodeRecord): NodeRow => {
  const { label, state } = nodeStatus(node);
  const { metrics } = node;
  return {
    id: node.id,
    name: node.name,
    state: { words: label, state },
    address: node.wireguard,
    metrics: metrics && {
      cpu: metrics.cores.reduce((sum, core) => sum + core, 0) / metrics.cores.length,
      memory: metrics.memory[0] / metrics.memory[1],
      disk: metrics.disk[0] / metrics.disk[1],
      uptime: metrics.uptime,
    },
  };
};

export interface ProjectRow {
  readonly id: string;
  readonly slug: string;
  readonly branch: string;
  readonly instances: number;
}
const PROJECT_ROWS: readonly ProjectRow[] = PROJECT_RECORDS.map((project) => ({
  id: project.id,
  slug: project.slug,
  branch: project.branch,
  instances: RECORDS.filter((record) => record.projectId === project.id).length,
})).sort((a, b) => a.slug.localeCompare(b.slug));

export interface InstanceRow {
  readonly id: string;
  readonly name: string;
  readonly project: string;
  readonly node: string;
  readonly state: State;
}
const INSTANCE_ROWS: readonly InstanceRow[] = RECORDS.map((record) => ({
  id: record.id,
  name: record.name,
  project: record.projectId,
  node: record.nodeId,
  state: { words: record.status, state: record.status === "Active" ? undefined : record.status === "Failed" ? "failed" : "running" },
}));

export interface ProcessRow {
  readonly id: string;
  readonly name: string;
  readonly where: string;
  readonly state: State;
  readonly desired: string;
  readonly cpu?: number | undefined;
  readonly memory?: number | undefined;
}
const PROCESS_ROWS: readonly ProcessRow[] = PROCESSES.map((process) => ({
  id: process.id,
  name: process.name,
  where: ownerName(process.owner),
  state: processState(process),
  desired: process.desired,
  cpu: process.cpu,
  memory: process.memory,
}));

export interface ScheduleRow {
  readonly id: string;
  readonly name: string;
  readonly where: string;
  readonly calendar: string;
  readonly lastRun: State;
  /** Why it does not run when it should. */
  readonly problem?: State | undefined;
  readonly ran?: number | undefined;
}
const SCHEDULE_ROWS: readonly ScheduleRow[] = SCHEDULES.map((schedule) => ({
  id: schedule.id,
  name: schedule.name,
  where: ownerName(schedule.owner),
  calendar: schedule.calendar,
  lastRun: { words: plain(schedule.lastResult ?? "never"), state: schedule.lastResult === "failed" ? "failed" : undefined },
  problem:
    schedule.status === "failed"
      ? { words: "Failed", state: "failed" }
      : schedule.enabled
        ? undefined
        : { words: "Disabled" },
  ran: schedule.lastRun,
}));

/** What is not as it should be, and the page that says more. */
export interface AttentionRow {
  readonly id: string;
  readonly kind: string;
  readonly name: string;
  readonly where: string;
  readonly state: State;
  readonly to: Place;
  readonly since?: string | undefined;
}

const since = (time: number | undefined) => (time === undefined ? undefined : ago(time, now()));
/** Nodes, instances, processes, schedules and the firewall, in this order, then what the Hub's Doctor found. */
function attentionOf(nodes: readonly NodeRecord[], rules: readonly FirewallRule[]): readonly AttentionRow[] {
  return [
    ...nodes.filter(needsAttention).map((node): AttentionRow => {
      const { state } = nodeRow(node);
      return { id: `node-${node.id}`, kind: "Node", name: node.name, where: "—", state, to: { view: "nodes", item: node.id }, since: node.connection === "Offline" ? node.heartbeat : undefined };
    }),
    ...RECORDS.filter((record) => record.status !== "Active").map(
      (record): AttentionRow => ({
        id: `instance-${record.id}`,
        kind: "Instance",
        name: instanceName(record),
        where: record.nodeId,
        state: INSTANCE_ROWS.find((row) => row.id === record.id)!.state,
        to: { view: "instances", item: record.id },
      }),
    ),
    ...PROCESS_ROWS.filter((row) => isProblem(PROCESSES.find((process) => process.id === row.id)!)).map(
      (row): AttentionRow => ({
        id: `process-${row.id}`,
        kind: "Process",
        name: row.name,
        where: row.where,
        state: row.state,
        to: { view: "processes", item: row.id },
      }),
    ),
    ...SCHEDULE_ROWS.filter((row) => row.problem).map(
      (row): AttentionRow => ({
        id: `schedule-${row.id}`,
        kind: "Schedule",
        name: row.name,
        where: row.where,
        state: row.problem!,
        to: { view: "schedules", item: row.id },
        since: since(row.ran),
      }),
    ),
    ...rules
      .filter((rule) => rule.status !== "active")
      .map(
        (rule): AttentionRow => ({
          id: `firewall-${rule.id}`,
          kind: "Firewall",
          name: ruleTitle(rule),
          where: rule.nodeId,
          state: { words: plain(rule.status), state: "failed" },
          to: { view: "firewall", item: rule.id },
        }),
      ),
    ...DOCTOR_ISSUES.map(
      (issue): AttentionRow => ({
        id: `doctor-${issue.code}`,
        kind: "Doctor",
        name: issue.code,
        where: `node-3 · ${issue.resource}`,
        state: { words: issue.findings > 1 ? `${issue.findings}x drift` : "Drift", state: "attention" },
        to: { view: "nodes", item: "node-3" },
        since: issue.since,
      }),
    ),
  ];
}

/** Everything the page shows, as the other pages have it now. */
export function useFleet() {
  const nodes = NODE_RECORDS.use();
  const rules = RULES.use();
  return useMemo(() => {
    const attention = attentionOf(nodes, rules);
    const rows = nodes.map(nodeRow);
    return {
      workers: rows.filter((_, index) => nodes[index]!.tracked),
      clients: rows.filter((_, index) => !nodes[index]!.tracked),
      projects: PROJECT_ROWS,
      instances: INSTANCE_ROWS,
      processes: PROCESS_ROWS,
      schedules: SCHEDULE_ROWS,
      attention,
      issues: issuesOf(attention),
    };
  }, [nodes, rules]);
}
export type Fleet = ReturnType<typeof useFleet>;

/** The operations that started in the past 24 hours, without the agents' turns, as the Operations page lists them. */
export const startedToday = () =>
  OPERATIONS.filter((operation) => !isTurn(operation) && operation.started !== undefined && now() - operation.started < DAY).length;

const DAY = 24 * 3600 * 1000;
/** Machines first, then what serves, then what runs on them, then what happened. */
const RANK = ["Node", "Route", "Instance", "Process", "Firewall", "Schedule", "AI account", "Operation", "Doctor"];
/** What is left of a quota, in percent, when it is nearly gone. */
const QUOTA = 5;
/** The pages behind a direct link know more kinds of problems: routes, last runs, the AI router's accounts and
 *  the day's operations. An operation whose target already is a problem is not told twice. */
function issuesOf(attention: readonly AttentionRow[]) {
  const known = new Set(attention.map((row) => row.id));
  const all: AttentionRow[] = [
    ...attention.filter((row) => row.state.state !== "running"),
    ...ROUTES.filter((route) => route.status === "failed").map((route) => ({
      id: `route-${route.id}`,
      kind: "Route",
      name: route.domain,
      where: route.nodeId,
      state: { words: route.errorCode ?? "Failed", state: "failed" as const },
      to: { view: "routes", item: route.id },
    })),
    ...SCHEDULE_ROWS.filter((row) => !row.problem && row.lastRun.state).map((row) => ({
      id: `schedule-${row.id}`,
      kind: "Schedule",
      name: row.name,
      where: row.where,
      state: { words: "Last run failed", state: "failed" as const },
      to: { view: "schedules", item: row.id },
      since: since(row.ran),
    })),
    // An account that was switched off is out of the pool on purpose
    ...PROVIDERS.flatMap((provider) =>
      provider.accounts
        .filter((account) => !account.disabled)
        .flatMap((account): AttentionRow[] => {
          const full = account.windows.find((window) => window.remaining <= QUOTA);
          if (!account.error && !full) return [];
          return [
            {
              id: `ai-${account.id}`,
              kind: "AI account",
              name: account.label,
              where: provider.name,
              state: account.error
                ? { words: account.error, state: "failed" }
                : { words: `${full!.label} window ${100 - full!.remaining}% used`, state: "attention" },
              to: { view: "ai-router", item: provider.id },
            },
          ];
        }),
    ),
    ...OPERATIONS.filter(
      (operation) =>
        isFailed(operation) && !isTurn(operation) && now() - operation.created < DAY && !known.has(`${operation.target.type}-${operation.target.id}`),
    ).map((operation) => ({
      id: `operation-${operation.id}`,
      kind: "Operation",
      name: `${operation.kind} #${operation.id}`,
      where: targetName(operation.target),
      state: { words: operation.failedStep ? `Failed at ${operation.failedStep}` : plain(operation.status), state: "failed" as const },
      to: { view: "operations", item: String(operation.id) },
      since: since(operation.finished ?? operation.created),
    })),
  ];
  const sorted = all.sort((a, b) => RANK.indexOf(a.kind) - RANK.indexOf(b.kind));
  return {
    critical: sorted.filter((row) => row.state.state === "failed"),
    warnings: sorted.filter((row) => row.state.state !== "failed"),
  };
}

export interface Fact {
  readonly icon: string;
  readonly label: string;
  readonly value: string;
  /** Quiet words after it. */
  readonly more?: string;
}
export const HUB = {
  name: "orbit-hub",
  release: "2026.12.29-1",
  commit: "4c1f09a7be21d8836f0e5b7a94c2d1e6f3087ab5",
  facts: [
    { icon: "code", label: "Runtime", value: "Rust Hub 2.14.0", more: "up 6d 4h · NATS connected · DB ok" },
    { icon: "server", label: "Fleet nodes", value: "3/4 online" },
    { icon: "package", label: "Fleet target", value: "CLI 2.14.0", more: "agent 2.14.0" },
    { icon: "refresh", label: "Reconcile", value: "840ms pass", more: "1 unsettled record" },
    { icon: "tool", label: "Doctor", value: `${DOCTOR_ISSUES.length} issues`, more: "ran 3m ago" },
    { icon: "rocket", label: "Auto release", value: "On", more: "last succeeded · branch main" },
    { icon: "layers", label: "Cluster", value: "Healthy", more: "node-1, node-3" },
  ] satisfies readonly Fact[] as readonly Fact[],
};
