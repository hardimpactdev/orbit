// The Firewall page's invented rules. A node's own Firewall tab shows the same ones, so a rule that is added,
// removed or switched on one page is so on the other, until the page is loaded again.
import { useSyncExternalStore } from "react";
import type { Scene } from "../recording/history";
import { MORE_NODES, NODES, nodeById, type StateName } from "../shared";

export type RuleAction = "allow" | "deny";
export type Protocol = "tcp" | "udp" | "any";
/** How a rule compares with what the node last reported. */
export type LiveMatch = "exact" | "drift" | "missing" | "no report";

export interface FirewallRule {
  readonly id: string;
  readonly nodeId: string;
  readonly label?: string;
  readonly port: string;
  readonly protocol: Protocol;
  readonly action: RuleAction;
  readonly source: string;
  readonly interface?: string;
  readonly status: "active" | "failed";
  readonly match: LiveMatch;
  readonly failedStep?: string;
  readonly errorCode?: string;
}

/** A small value that several pages read, with a new render for each when it changes. */
export function store<T>(initial: T) {
  let value = initial;
  const listeners = new Set<() => void>();
  const subscribe = (listener: () => void) => {
    listeners.add(listener);
    return () => void listeners.delete(listener);
  };
  return {
    get: () => value,
    change(step: (now: T) => T) {
      value = step(value);
      for (const listener of listeners) listener();
    },
    use: () => useSyncExternalStore(subscribe, () => value),
  };
}

const active = { status: "active", match: "exact" } as const;

export const RULES = store<readonly FirewallRule[]>([
  { id: "rule-1", nodeId: "node-1", label: "https-public", port: "443", protocol: "tcp", action: "allow", source: "any", ...active },
  { id: "rule-2", nodeId: "node-1", label: "http-redirect", port: "80", protocol: "tcp", action: "allow", source: "any", ...active },
  { id: "rule-3", nodeId: "node-1", label: "http3", port: "443", protocol: "udp", action: "allow", source: "any", ...active },
  { id: "rule-4", nodeId: "node-1", label: "ssh-office", port: "22", protocol: "tcp", action: "allow", source: "203.0.113.24", ...active },
  { id: "rule-5", nodeId: "node-1", label: "postgres-private", port: "5432", protocol: "tcp", action: "allow", source: "192.0.2.0/24", interface: "wg0", ...active },
  { id: "rule-6", nodeId: "node-1", port: "3306", protocol: "tcp", action: "deny", source: "any", ...active },
  {
    id: "rule-7",
    nodeId: "node-1",
    label: "backup-pull",
    port: "873",
    protocol: "tcp",
    action: "allow",
    source: "198.51.100.40",
    status: "failed",
    match: "missing",
    failedStep: "apply",
    errorCode: "firewall.apply_failed",
  },
  { id: "rule-8", nodeId: "node-3", label: "https-private", port: "443", protocol: "tcp", action: "allow", source: "192.0.2.0/24", interface: "wg0", ...active },
  { id: "rule-9", nodeId: "node-3", label: "ssh-private", port: "22", protocol: "tcp", action: "allow", source: "192.0.2.0/24", interface: "wg0", ...active },
  { id: "rule-10", nodeId: "node-3", label: "metrics", port: "9100", protocol: "tcp", action: "allow", source: "192.0.2.11", status: "active", match: "drift" },
  { id: "rule-11", nodeId: "node-3", label: "dev-servers", port: "5173:5199", protocol: "tcp", action: "allow", source: "192.0.2.0/24", status: "active", match: "missing" },
  { id: "rule-12", nodeId: "node-3", label: "mail-preview", port: "8025", protocol: "tcp", action: "allow", source: "192.0.2.0/24", status: "active", match: "no report" },
]);

/** Only a node with a Linux firewall can have rules. */
export const FIREWALL_NODES = NODES.filter((node) => node.platform === "linux");
const MORE = MORE_NODES.filter((node) => node.platform === "linux");
const MORE_RULES = MORE.flatMap(({ id, roles }): readonly FirewallRule[] => [
  { id: `rule-${id}-ssh`, nodeId: id, label: "ssh-private", port: "22", protocol: "tcp", action: "allow", source: "192.0.2.0/24", interface: "wg0", ...active },
  { id: `rule-${id}-metrics`, nodeId: id, label: "metrics", port: "9100", protocol: "tcp", action: "allow", source: "192.0.2.11", ...active },
  ...(roles.includes("app-prod") ? [{ id: `rule-${id}-https`, nodeId: id, label: "https-public", port: "443", protocol: "tcp" as const, action: "allow" as const, source: "any", ...active }] : []),
]);
/** The nodes with a firewall, as the state of the fleet has them. */
export const firewallsIn = ({ fresh = false, large = false }: Scene) => (fresh ? FIREWALL_NODES.slice(0, 1) : large ? [...FIREWALL_NODES, ...MORE] : FIREWALL_NODES);
/** Their rules: all in place in a calm fleet. */
export function rulesIn(rules: readonly FirewallRule[], scene: Scene): readonly FirewallRule[] {
  const nodes = new Set(firewallsIn(scene).map(({ id }) => id));
  const shown = [...rules, ...(scene.large ? MORE_RULES : [])].filter(({ nodeId }) => nodes.has(nodeId));
  return scene.calm ? shown.map(({ failedStep: _, errorCode: __, ...rule }) => ({ ...rule, ...active })) : shown;
}
export const ruleNode = (rule: Pick<FirewallRule, "nodeId">) => nodeById(rule.nodeId)?.name ?? rule.nodeId;

export const portOf = ({ port, protocol }: { port: string; protocol: string }) =>
  port === "any" ? "any" : `${port}/${protocol}`;
/** What makes a rule the one it is: its action can change, these cannot. */
export const identity = (rule: Pick<FirewallRule, "port" | "protocol" | "source">) => `${portOf(rule)} from ${rule.source}`;
export const ruleTitle = (rule: FirewallRule) => `${portOf(rule)} ${rule.action} ${rule.source}`;

/** One word for a rule in a list: its own state, or how the node differs from it. */
export function ruleState(rule: Pick<FirewallRule, "status" | "match">): { label: string; state?: StateName } {
  if (rule.status === "failed") return { label: "Failed", state: "failed" };
  if (rule.match === "drift") return { label: "Drift", state: "attention" };
  if (rule.match === "missing") return { label: "Missing", state: "attention" };
  if (rule.match === "no report") return { label: "No report", state: "attention" };
  return { label: "Active" };
}

let next = 13;
/** Adds a rule, or puts back the one with the same port, protocol and source. */
export function addRule(rule: Omit<FirewallRule, "id" | "status" | "match">) {
  const id = `rule-${next++}`;
  RULES.change((rules) => [
    ...rules.filter((other) => other.nodeId !== rule.nodeId || identity(other) !== identity(rule)),
    { ...rule, id, ...active },
  ]);
  return id;
}
export const removeRule = (id: string) => RULES.change((rules) => rules.filter((rule) => rule.id !== id));

/** The Hub takes a moment for everything it does on a node. */
export const later = (run: () => void, ms = 900) => void setTimeout(run, ms);
