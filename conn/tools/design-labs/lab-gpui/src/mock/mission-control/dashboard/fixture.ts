// What is not as it should be, as the other pages have it: a state, a name and a link here are what their page says.
// Only what the Hub tells about itself is invented here.
import { useMemo } from "react";
import { PROVIDERS } from "../ai-router/fixture";
import { RULES, ruleTitle, type FirewallRule } from "../firewall/fixture";
import { RECORDS } from "../instances/fixture";
import { DOCTOR_ISSUES, needsAttention, NODE_RECORDS, nodeStatus, type NodeRecord } from "../nodes/fixture";
import { isFailed, isTurn, OPERATIONS, targetName } from "../operations/fixture";
import { isProblem, PROCESSES, processState } from "../processes/fixture";
import { ago, now, ownerName } from "../processes/workload";
import { ROUTES } from "../routes/fixture";
import { SCHEDULES } from "../schedules/fixture";
import { instanceById, instanceName, type Place, type StateName } from "../shared";
import { startOf } from "../recording/clock";
import { NOW } from "../recording/outlook";
import { bySeriousness, shortName, standingOf, whereOf, type Safety } from "../recording/safety";
import { when } from "../recording/words";

/** A state in words. An ordinary one has no `state`. */
export interface State {
  readonly words: string;
  readonly state?: StateName | undefined;
}
const plain = (word: string) => word.charAt(0).toUpperCase() + word.slice(1);

/** What is not as it should be, and the page that says more. */
export interface Issue {
  readonly id: string;
  readonly kind: string;
  readonly name: string;
  readonly where: string;
  readonly state: State;
  readonly to: Place;
  readonly since?: string | undefined;
  /** What is wrong, as the verdict says it. */
  readonly said: string;
}

const DAY = 24 * 3600 * 1000;
/** Machines first, then what serves, then what runs on them, then what happened. */
const RANK = ["Node", "Route", "Instance", "Process", "Firewall", "Schedule", "AI account", "Operation", "Doctor"];
/** What is left of a quota, in percent, when it is nearly gone. */
const QUOTA = 5;
const since = (time: number | undefined) => (time === undefined ? undefined : ago(time, now()));

function issuesOf(nodes: readonly NodeRecord[], rules: readonly FirewallRule[]) {
  const all: Issue[] = [
    ...nodes.filter(needsAttention).map((node): Issue => {
      const { label, state } = nodeStatus(node);
      return {
        id: `node-${node.id}`,
        kind: "Node",
        name: node.name,
        where: "—",
        state: { words: label, state },
        to: { view: "nodes", item: node.id },
        since: node.connection === "Offline" ? node.heartbeat : undefined,
        said: node.connection === "Offline" ? `${node.name} is offline` : `${node.name} is not as Orbit set it up`,
      };
    }),
    ...ROUTES.filter((route) => route.status === "failed").map(
      (route): Issue => ({
        id: `route-${route.id}`,
        kind: "Route",
        name: route.domain,
        where: route.nodeId,
        state: { words: route.errorCode ?? "Failed", state: "failed" },
        to: { view: "routes", item: route.id },
        said: `${route.domain} does not answer`,
      }),
    ),
    ...RECORDS.filter((record) => record.status === "Failed").map(
      (record): Issue => ({
        id: `instance-${record.id}`,
        kind: "Instance",
        name: instanceName(record),
        where: record.nodeId,
        state: { words: record.status, state: "failed" },
        to: { view: "instances", item: record.id },
        said: `${instanceName(record)} was not set up`,
      }),
    ),
    ...PROCESSES.filter(isProblem).map(
      (process): Issue => ({
        id: `process-${process.id}`,
        kind: "Process",
        name: process.name,
        where: ownerName(process.owner),
        state: processState(process),
        to: { view: "processes", item: process.id },
        said: `${process.name} of ${ownerName(process.owner)} is down`,
      }),
    ),
    ...rules
      .filter((rule) => rule.status !== "active")
      .map(
        (rule): Issue => ({
          id: `firewall-${rule.id}`,
          kind: "Firewall",
          name: ruleTitle(rule),
          where: rule.nodeId,
          state: { words: plain(rule.status), state: "failed" },
          to: { view: "firewall", item: rule.id },
          said: `a firewall rule of ${rule.nodeId} failed`,
        }),
      ),
    ...SCHEDULES.flatMap((schedule): Issue[] => {
      const row = { id: `schedule-${schedule.id}`, kind: "Schedule", name: schedule.name, where: ownerName(schedule.owner), to: { view: "schedules", item: schedule.id }, since: since(schedule.lastRun) };
      if (schedule.status === "failed") return [{ ...row, state: { words: "Failed", state: "failed" }, said: `${schedule.name} is not scheduled` }];
      if (!schedule.enabled) return [{ ...row, state: { words: "Disabled" }, said: `${schedule.name} is off` }];
      return schedule.lastResult === "failed" ? [{ ...row, state: { words: "Last run failed", state: "failed" }, said: `the last ${schedule.name} failed` }] : [];
    }),
    // An account that was switched off is out of the pool on purpose
    ...PROVIDERS.flatMap((provider) =>
      provider.accounts
        .filter((account) => !account.disabled)
        .flatMap((account): Issue[] => {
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
              said: account.error ? `an account of ${provider.name} is signed out` : `an account of ${provider.name} is used up`,
            },
          ];
        }),
    ),
    ...OPERATIONS.filter((operation) => isFailed(operation) && !isTurn(operation) && now() - operation.created < DAY).map((operation): Issue => {
      const site = operation.target.type === "instance" ? instanceById(operation.target.id) : undefined;
      return {
        id: `operation-${operation.id}`,
        kind: "Operation",
        name: `${operation.kind} #${operation.id}`,
        where: targetName(operation.target),
        state: { words: operation.failedStep ? `Failed at ${operation.failedStep}` : plain(operation.status), state: "failed" },
        to: { view: "operations", item: String(operation.id) },
        since: since(operation.finished ?? operation.created),
        said: operation.kind === "instance.deploy" && site?.kind === "production" ? `${site.projectId}’s deploy failed` : `${operation.kind} failed`,
      };
    }),
    ...DOCTOR_ISSUES.map(
      (issue): Issue => ({
        id: `doctor-${issue.code}`,
        kind: "Doctor",
        name: issue.code,
        where: `node-3 · ${issue.resource}`,
        state: { words: issue.findings > 1 ? `${issue.findings}x drift` : "Drift", state: "attention" },
        to: { view: "nodes", item: "node-3" },
        since: issue.since,
        said: `node-3 is not as Orbit set it up`,
      }),
    ),
  ];
  // An operation whose target already is a problem is not told twice
  const known = new Set(all.map((issue) => issue.id));
  const told = all.filter((issue) => {
    const operation = OPERATIONS.find(({ id }) => issue.id === `operation-${id}`);
    return !operation || !known.has(`${operation.target.type}-${operation.target.id}`);
  });
  const sorted = told.sort((a, b) => RANK.indexOf(a.kind) - RANK.indexOf(b.kind));
  return {
    critical: sorted.filter((issue) => issue.state.state === "failed"),
    warnings: sorted.filter((issue) => issue.state.state !== "failed"),
  };
}
export interface Issues {
  readonly critical: readonly Issue[];
  readonly warnings: readonly Issue[];
}

/** Everything that is not as it should be, as the other pages have it now. */
export function useIssues() {
  const nodes = NODE_RECORDS.use();
  const rules = RULES.use();
  return useMemo(() => issuesOf(nodes, rules), [nodes, rules]);
}
export const isVulnerability = ({ kind }: Issue) => kind === "Vulnerability";
/** The problems with those vulnerabilities that need a person, and whether Orbit still looks for them. */
export function withSafety({ critical, warnings }: Issues, { vulnerabilities, lookedUp }: Safety): Issues {
  const unsafe = vulnerabilities.filter((item) => standingOf(item, lookedUp) === "needs you").sort(bySeriousness(lookedUp));
  return {
    critical: [
      ...critical.filter(({ kind }) => kind === "Node"),
      ...unsafe.map(
        (item): Issue => ({
          id: item.id,
          kind: "Vulnerability",
          name: item.package,
          where: whereOf(item),
          state: { words: "Needs you", state: "failed" },
          to: item.places[0]!.to,
          since: `${Math.max(1, Math.round((item.known - lookedUp) / 24))}d ago`,
          said: `${item.places.length === 1 ? `${item.places[0]!.name}’s ` : ""}${shortName(item)} is vulnerable`,
        }),
      ),
      ...critical.filter(({ kind }) => kind !== "Node"),
    ],
    warnings: lookedUp
      ? [
          {
            id: "lookup",
            kind: "Lookup",
            name: "Vulnerabilities",
            where: "—",
            state: { words: "Not looked up", state: "attention" },
            to: { view: "projects" },
            since: `${Math.round(lookedUp / 24)}d ago`,
            said: `Vulnerabilities were not looked up since ${when(startOf(lookedUp), NOW)}`,
          },
          ...warnings,
        ]
      : warnings,
  };
}
/** What a person hears first: a machine that is gone, then what is not safe, then a site that could not go live, then
 *  the rest in order. */
export const urgency = (issue: Issue) =>
  issue.kind === "Node" ? 0 : isVulnerability(issue) ? 1 : issue.said.endsWith("deploy failed") ? 2 : 3 + RANK.indexOf(issue.kind);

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
