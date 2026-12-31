// The rows that the Firewall page opens with: who knocked at a closed door, and which rules a node does not have as they
// were asked for. The first is of the nodes, the second of the rules, so a line of the list is in both.
import { ruleState, type FirewallRule } from "../firewall/fixture";
import { bucketsOf, hash, HOURS, PERIODS, startOf } from "./clock";
import { countedRow } from "./counted";
import type { Fleet } from "./fleet";
import { levels, measuring, sum, type Measure } from "./history";
import { NOW } from "./outlook";
import { listed, MORE_LINES, tonedChange, type Entry, type Track } from "./tracks";
import { count, percent, plural, start, tokens, when } from "./words";

/** What is tried most: a port, what listens there, and its part of all attempts. */
const PORTS = [
  ["22", "SSH", 0.38],
  ["23", "Telnet", 0.17],
  ["8080", "HTTP", 0.12],
  ["3306", "MySQL", 0.11],
  ["445", "SMB", 0.1],
  ["5432", "PostgreSQL", 0.07],
  ["6379", "Redis", 0.05],
] as const;
/** How many an hour a node sees. One that the internet reaches sees them all day, one behind it a few from its own network. */
const KNOCKS: Readonly<Record<string, number>> = { "node-1": 352, "node-3": 0.7, "node-5": 288, "node-7": 311, "node-12": 264 };
/** One network went through all passwords in the night to Sunday, and another two weeks ago. */
const BURSTS = [
  { node: "node-1", from: 56, to: 60, times: 8.4 },
  { node: "node-1", from: 330, to: 341, times: 5.1 },
  { node: "node-1", from: 911, to: 914, times: 9.2 },
];
function knocksAt(node: string, port: number, back: number) {
  const seed = Number(node.slice(5));
  const [, , share] = PORTS[port]!;
  const burst = port ? undefined : BURSTS.find(({ node: at, from, to }) => at === node && back >= from && back < to);
  const usual = (KNOCKS[node] ?? 0.4) * share * (0.5 + hash(seed, back, port + 11)) * (0.5 + hash(seed, Math.floor(back / 7), port));
  return Math.floor(usual * (burst ? burst.times / share / 1.6 : 1) + hash(seed, back, port + 31));
}

/** Since when a rule is not as it was asked for, in hours back. One that was changed here a moment ago is so since now. */
const SINCE: Readonly<Record<string, number>> = { "rule-7": 5, "rule-10": 76, "rule-11": 51, "rule-12": 2 };
/** The same of times that are over: a release that took a node's rules away, and what was put right by hand. */
const EPISODES = [
  { rule: "rule-9", from: 77, to: 73 },
  { rule: "rule-3", from: 181, to: 160 },
  { rule: "rule-8", from: 366, to: 352 },
  { rule: "rule-9", from: 366, to: 352 },
  { rule: "rule-5", from: 366, to: 340 },
  { rule: "rule-10", from: 1006, to: 960 },
];
const isUnknown = ({ match, status }: FirewallRule) => match === "no report" && status === "active";
/** It failed, differs from what was asked for, or is not there. What nobody reported is not known to be so. */
export const isAway = (rule: FirewallRule) => rule.status === "failed" || (rule.match !== "exact" && !isUnknown(rule));
const nameOf = (rule: FirewallRule) => rule.label ?? `${rule.port}/${rule.protocol} ${rule.action}`;

export function firewallRows({ history, period, scene }: Fleet, rules: readonly FirewallRule[], nodes: readonly string[]): readonly Track[] {
  const { span } = PERIODS[period];
  const measure = measuring(period, history.hours);
  const knocks = nodes.map((node) => {
    const ports = PORTS.map((_, port) => Float64Array.from({ length: HOURS }, (_, back) => knocksAt(node, port, back)));
    return { node, ports: ports.map((hours, port) => measure(PORTS[port]![0], (back) => hours[back], sum)), all: measure(node, (back) => ports.reduce((all, hours) => all + hours[back]!, 0), sum) };
  });
  const over = (id: string, some: readonly Measure[]): Measure => {
    const add = (values: readonly (number | undefined)[]) => (values.includes(undefined) ? undefined : (values as readonly number[]).reduce((all, value) => all + value, 0));
    return { id, values: history.starts.map((_, at) => add(some.map(({ values }) => values[at]))), total: add(some.map(({ total }) => total)), before: add(some.map(({ before }) => before)) };
  };
  const of = (item: Measure, at?: number) => (at === undefined ? item.total : item.values[at]) ?? 0;
  const blocked = over("blocked", knocks.map(({ all }) => all));
  const byPort = PORTS.map(([port], index) => over(port, knocks.map(({ ports }) => ports[index]!)));
  /** The port that was tried most, of all nodes or of one. */
  const most = (ports: readonly Measure[], at?: number) => ports.reduce((best, item, index) => (of(item, at) > of(ports[best]!, at) ? index : best), 0);
  const tried = most(byPort);

  const instants = bucketsOf(period).map(([first]) => first);
  /** Since when, and until when, each rule was away. */
  const away = [
    ...rules.filter(isAway).map((rule) => ({ rule, from: SINCE[rule.id] ?? 0, to: 0 })),
    ...(scene.fresh ? [] : EPISODES).flatMap(({ rule: id, from, to }) => {
      const rule = rules.find((entry) => entry.id === id);
      return rule ? [{ rule, from, to }] : [];
    }),
  ];
  const awayAt = (back: number) => away.filter(({ from, to }) => back <= from && back >= to);
  const now = away.filter(({ to }) => !to).sort((a, b) => Number(b.rule.status === "failed") - Number(a.rule.status === "failed") || b.from - a.from);
  const unknown = rules.filter(isUnknown);
  const level = levels(period, !!scene.fresh && !rules.length);
  const [missing, failed] = [level("away", (back) => awayAt(back).length), level("failed", (back) => awayAt(back).filter(({ rule }) => rule.status === "failed" && back <= (SINCE[rule.id] ?? 0)).length)];
  const inPlace = rules.length - now.length - unknown.length;
  const key = (rule: FirewallRule) => `rule:${rule.id}`;
  const listing = [...now.map(({ rule, from }) => ({ rule, from })), ...unknown.map((rule) => ({ rule, from: SINCE[rule.id] ?? 0 }))];

  return [
    countedRow({
      id: "blocked",
      label: "Blocked attempts",
      page: "Firewall",
      all: blocked,
      // More of them is no fault of anyone here
      change: { ...tonedChange(blocked, "less"), tone: "neutral" },
      say: (value) => (value < 10_000 ? count(value) : tokens(value)),
      words: (at) => {
        const [all, port] = [of(blocked, at), at === undefined ? tried : most(byPort, at)];
        return { text: all ? `${percent(of(byPort[port]!, at) / all)} at port ${PORTS[port]![0]}, ${PORTS[port]![1]}` : "Nobody tried" };
      },
      sources: knocks.map(({ node, all }) => ({ key: `node:${node}`, name: node, all, to: { view: "nodes", item: node, section: "firewall" }, tip: `Refused by ${node}, whatever the port` })),
      notes: ({ key }, at) => {
        const { ports, all } = knocks.find(({ node }) => key === `node:${node}`)!;
        return of(all, at) ? `mostly port ${PORTS[most(ports, at)]![0]}` : undefined;
      },
      many: "machines",
      summary: `${count(blocked.total ?? 0)} attempts were blocked in ${span}, most at port ${PORTS[tried]![0]}: ${knocks.map(({ node, all }) => `${node} ${count(all.total ?? 0)}`).join(", ")}.`,
    }),
    {
      id: "rules",
      label: "Rules not in place",
      page: "Firewall",
      value: (at) => (of(missing, at) || (at === undefined ? missing.total : missing.values[at]) !== undefined ? count(of(missing, at)) : "–"),
      second: { count: (at) => (of(missing, at) ? of(failed, at) : undefined), words: () => "failed", none: "none failed", bad: true },
      words: (at) => {
        if (at !== undefined) return { text: "" };
        return { text: now.length || unknown.length ? `${count(inPlace)} of ${count(rules.length)} are in place` : `All ${count(rules.length)} are in place` };
      },
      form: "level",
      least: 4,
      values: missing.values,
      bad: failed.values,
      parts: rules.map((rule) => ({ key: key(rule), name: nameOf(rule), values: instants.map((back, at) => (at < history.from ? undefined : awayAt(back).some((entry) => entry.rule === rule) ? 1 : undefined)) })),
      peak: count,
      entries: (at, pointed) => {
        const back = at === undefined ? 0 : instants[at]!;
        return listed(
          listing.map((entry) => ({ ...entry, id: key(entry.rule), values: [], total: 1, before: undefined })),
          MORE_LINES,
          pointed,
          ({ rule, from }): Entry => {
            const state = ruleState(rule).label.toLowerCase();
            const yet = back > from;
            return { key: key(rule), name: nameOf(rule), note: rule.nodeId, value: yet ? "in place" : state, standing: yet ? "quiet" : rule.status === "failed" ? "urgent" : "look", to: { view: "firewall", item: rule.id }, tip: `${start(state)} since ${when(startOf(from), NOW)}` };
          },
          (rest) => ({ value: "", tip: rest.map(({ rule }) => nameOf(rule)).join(", ") }),
          "rules",
        );
      },
      summary: now.length ? `${plural(now.length, "rule")} of ${count(rules.length)} not in place: ${now.map(({ rule, from }) => `${nameOf(rule)} on ${rule.nodeId}, ${ruleState(rule).label.toLowerCase()} since ${when(startOf(from), NOW)}`).join("; ")}.` : `All ${count(rules.length)} rules are in place.`,
    },
  ];
}
