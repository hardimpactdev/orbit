// Is everything safe and up to date? The known vulnerabilities of the fleet's packages, and what Orbit updated and
// still has to. Advisories, their ids and their packages are invented. What the other pages say is taken from them:
// a project's findings, a machine's tools and the restart it waits for.
import { NODE_RECORDS } from "../nodes/fixture";
import { TOOL_SETS } from "../nodes/tools";
import { dependencyResults } from "../projects/dependenciesFixture";
import { INSTANCES, NODES, PROJECTS, type Place } from "../shared";
import { hash, HOURS } from "./clock";

/* Vulnerabilities. Times are hours back from now. */
export type Severity = "critical" | "high" | "moderate" | "low";
export type Standing = "needs you" | "being fixed" | "no fix yet" | "accepted" | "can wait" | "fixed";
export interface Vulnerability {
  readonly id: string;
  readonly package: string;
  readonly severity: Severity;
  /** The projects and machines that have it. */
  readonly places: readonly { readonly name: string; readonly to: Place }[];
  /** It runs in production, where the internet reaches it. */
  readonly exposed: boolean;
  /** It is known to be used in attacks. */
  readonly exploited?: boolean;
  /** Since when it is known here, and since when there is a version without it. */
  readonly known: number;
  readonly fix?: number;
  /** Since when a task or a maintenance run is on it. */
  readonly work?: number;
  /** Since when that cannot go on without a person, and why. */
  readonly stuck?: { readonly since: number; readonly why: string };
  /** Since when a person accepts it. */
  readonly accepted?: number;
  readonly gone?: number;
}

const DAY = 24;
/** How long a task may work on one before a person has to look, by how serious it is. */
const PATIENCE: Partial<Record<Severity, number>> = { critical: 2 * DAY, high: 7 * DAY };
/** How long Orbit may take to begin. */
const START = DAY;

/**
 * What a vulnerability asks at a moment. A person is needed for one that is critical or high, in something that runs
 * in production and can be reached from the internet, and that Orbit is not about to remove: there is a fix, and its
 * task stopped, never began or takes too long; or there is none, and it is already used in attacks. All others are
 * somebody's work already, wait for a fix, or for the weekly round.
 */
export function standingOf(item: Vulnerability, back: number): Standing | undefined {
  const since = (time: number | undefined) => time !== undefined && back <= time;
  if (!since(item.known)) return undefined;
  if (since(item.gone)) return "fixed";
  if (since(item.accepted)) return "accepted";
  const patience = item.exposed ? PATIENCE[item.severity] : undefined;
  if (!since(item.fix)) return patience && item.exploited ? "needs you" : "no fix yet";
  const stuck = since(item.stuck?.since);
  if (since(item.work) && !stuck && (!patience || item.work! - back <= patience)) return "being fixed";
  if (!patience) return "can wait";
  return stuck || since(item.work) || item.fix! - back > START ? "needs you" : "being fixed";
}
const ORDER: readonly Standing[] = ["needs you", "being fixed", "no fix yet", "accepted", "can wait", "fixed"];
const SEVERITIES: readonly Severity[] = ["critical", "high", "moderate", "low"];
/** The most serious first: what a person has to do, then by severity. */
export const bySeriousness = (back: number) => (a: Vulnerability, b: Vulnerability) => {
  const first = (item: Vulnerability) => (standingOf(item, back) === "needs you" ? 0 : 1);
  return (
    first(a) - first(b) ||
    SEVERITIES.indexOf(a.severity) - SEVERITIES.indexOf(b.severity) ||
    ORDER.indexOf(standingOf(a, back) ?? "fixed") - ORDER.indexOf(standingOf(b, back) ?? "fixed") ||
    a.known - b.known
  );
};
/** A package without its registry's scope, as a row has room for. */
export const shortName = (item: Vulnerability) => item.package.replace(/^@example\//, "");
export const whereOf = ({ places }: Vulnerability, many = "places") => (places.length === 1 ? places[0]!.name : `${places.length} ${many}`);
/** What to know before you open it. */
export function aboutOf(item: Vulnerability, back = 0) {
  const standing = standingOf(item, back);
  const reasons: Partial<Record<Standing, string>> = {
    "needs you": item.stuck?.why ?? (item.fix === undefined ? "Used in attacks, and there is no fix" : "Its task takes too long"),
    "being fixed": "A task is on it",
    "no fix yet": "Orbit takes the fix once there is one",
    accepted: "Accepted until 1 Mar",
    "can wait": item.stuck?.why ?? (item.exposed ? "For the weekly round" : "Not reachable in production: for the weekly round"),
  };
  return [`${item.package}, ${item.id}, ${item.severity}`, standing && reasons[standing]].filter(Boolean).join(". ");
}

const inProject = (id: string) => ({ name: id, to: { view: "projects", item: id, section: "dependencies" } });
const onMachine = (id: string) => ({ name: id, to: { view: "nodes", item: id, section: "tools" } });

/** The lookup runs every morning at six, so that is when one becomes known. */
const morning = (days: number) => 8 + days * DAY;
/** The weekly rounds began on Tuesdays at six: the last one today. */
const ROUND = 7 * DAY;

/** The fleet's own. The two of orbit are the findings of its Dependencies page. */
const OPEN: readonly Vulnerability[] = [
  {
    id: "EXA-2026-0127",
    package: "@example/session-store",
    severity: "high",
    places: [inProject("orbit")],
    exposed: true,
    known: morning(10),
    fix: morning(10),
    work: morning(9),
    stuck: { since: morning(3) - 5, why: "The fixed version needs a newer runtime than orbit allows" },
  },
  { id: "EXA-2026-0151", package: "example-tls", severity: "critical", places: [onMachine("node-1")], exposed: true, known: morning(0), fix: morning(0), work: 5 },
  { id: "EXA-2026-0133", package: "example-codec", severity: "high", places: [onMachine("node-1"), onMachine("node-2")], exposed: true, known: morning(12) },
  { id: "EXA-2026-0142", package: "@example/markdown", severity: "high", places: [inProject("orbit")], exposed: true, known: morning(1), fix: morning(1), work: morning(0) },
  { id: "EXA-2026-0098", package: "example-zip", severity: "high", places: [onMachine("node-3")], exposed: false, known: morning(33), fix: morning(20), accepted: morning(16) },
  {
    id: "EXA-2026-0139",
    package: "example-kernel",
    severity: "high",
    places: [onMachine("node-3")],
    exposed: false,
    known: morning(9),
    fix: morning(9),
    stuck: { since: morning(9), why: "The fix is installed and waits for a restart" },
  },
  { id: "EXA-2026-0145", package: "example-locale", severity: "moderate", places: [onMachine("node-1")], exposed: true, known: morning(2), fix: morning(2), work: morning(0) },
  { id: "EXA-2026-0136", package: "example-fonts", severity: "moderate", places: [onMachine("node-3")], exposed: false, known: morning(6), fix: morning(5) },
  { id: "EXA-2026-0131", package: "example-shell", severity: "moderate", places: [onMachine("node-2")], exposed: false, known: morning(8), fix: morning(8) },
  { id: "EXA-2026-0122", package: "example-pager", severity: "low", places: [onMachine("node-3")], exposed: false, known: morning(16), fix: morning(15) },
  { id: "EXA-2026-0113", package: "example-printer", severity: "low", places: [onMachine("node-2")], exposed: false, known: morning(23), fix: morning(23) },
  { id: "EXA-2026-0104", package: "example-editor", severity: "low", places: [onMachine("node-1")], exposed: false, known: morning(29), fix: morning(28) },
];

const NAMES = "router forms client charts dates queue cache icons table dialog metrics runner bundler parser images mailer search flags logger money pdf socket limiter csv colors i18n schema tokens diff events".split(" ");
/** The ones that came and went before now: most with the round after them, some with a task of their own. `often` a
 *  day, and as many of them at a time. */
function past(often: number, seed: number): Vulnerability[] {
  return Array.from({ length: 90 }, (_, days) => days + 1).flatMap((days) =>
    Array.from({ length: Math.floor(often + hash(seed, days)) }, (_, index): Vulnerability => {
      const known = morning(days);
      const chance = hash(seed, days, index, 2);
      const severity: Severity = chance < 0.05 ? "critical" : chance < 0.25 ? "high" : chance < 0.7 ? "moderate" : "low";
      const rounds = 1 + Math.floor(hash(seed, days, index, 3) * 2);
      const round = Math.max(8, 8 + Math.ceil(((known - 8) / ROUND) - rounds) * ROUND);
      const own = known - (1 + Math.floor(hash(seed, days, index, 4) * 4)) * DAY;
      const exposed = hash(seed, days, index, 7) < 0.4;
      // What is serious and exposed never waited for a round
      const soon = exposed && chance < 0.25;
      const gone = soon
        ? known - Math.floor((chance < 0.05 ? 20 : 60) * (0.3 + hash(seed, days, index, 6)))
        : (severity === "low" || hash(seed, days, index, 5) < 0.6 ? round : own) - Math.floor(hash(seed, days, index, 6) * 30);
      return {
        id: `EXA-2026-1${String(days * 10 + index).padStart(3, "0")}`,
        package: `@example/${NAMES[(days * 7 + index) % NAMES.length]}`,
        severity,
        places: [inProject(PROJECTS[(days + index) % PROJECTS.length]!.id)],
        exposed,
        known,
        fix: known,
        work: known - 2,
        gone: Math.max(1, Math.min(known - 3, gone)),
      };
    }),
  );
}
/** Three times a person had to decide, and did. */
const DECIDED: readonly Vulnerability[] = ([[17, 40, 2], [26, 20, 3], [47, 30, 4]] as const).map(([days, after, took], index) => ({
  id: `EXA-2026-09${10 + index}`,
  package: `@example/${NAMES[index * 5]}`,
  severity: "critical",
  places: [inProject("orbit")],
  exposed: true,
  known: morning(days),
  fix: morning(days),
  work: morning(days) - 2,
  stuck: { since: morning(days) - after, why: "It needs a new major version" },
  gone: morning(days) - after - took * DAY,
}));

/** What thirty projects and fifteen machines have today: some five hundred package entries of the eighteen thousand,
 *  which are 143 vulnerabilities. */
export const ENTRIES = { all: 18_204, affected: 506 };
const MANY_PROJECTS = 30;
function many(): Vulnerability[] {
  const groups: readonly (readonly [count: number, severities: readonly Severity[], exposed: boolean, extra: (known: number) => Partial<Vulnerability>])[] = [
    [31, ["critical", "high", "high", "moderate"], true, (known) => ({ fix: known, work: known - 2 })],
    [22, ["high", "moderate", "moderate", "low"], true, () => ({})],
    [9, ["high", "moderate"], false, (known) => ({ fix: known, accepted: Math.max(1, known - 3 * DAY) })],
    [78, ["high", "moderate", "moderate", "low", "low"], false, (known) => ({ fix: known })],
  ];
  return groups.flatMap(([count, severities, exposed, extra], group) =>
    Array.from({ length: count }, (_, index): Vulnerability => {
      // What is serious and being fixed is not older than Orbit may take for it
      const severity = severities[index % severities.length]!;
      const days = group === 0 ? ((PATIENCE[severity] ?? 30 * DAY) / DAY) * 0.95 : 85;
      const known = morning(Math.floor(days * hash(group, index, 61)));
      const places = 1 + Math.floor(hash(group, index, 62) ** 3 * 9);
      return {
        id: `EXA-2026-2${String(group * 100 + index).padStart(3, "0")}`,
        package: `@example/${NAMES[(index * 11 + group) % NAMES.length]}`,
        severity,
        places: Array.from({ length: places }, (_, at) => inProject(PROJECTS[(index + at) % PROJECTS.length]!.id)),
        exposed,
        known,
        ...extra(known),
      };
    }),
  );
}
const REAL: readonly Vulnerability[] = [
  { ...OPEN[0]!, places: ["orbit", "ledger", "relay", "quill"].map(inProject) },
  {
    id: "EXA-2026-0157",
    package: "example-tls",
    severity: "critical",
    places: ["node-1", "node-12"].map(onMachine),
    exposed: true,
    known: morning(4),
    fix: morning(4),
    stuck: { since: morning(3), why: "The fix is installed and waits for a restart" },
  },
  { id: "EXA-2026-0149", package: "@example/uploads", severity: "high", places: [inProject("harbor")], exposed: true, exploited: true, known: morning(1) },
];

/* Updates. */
export const UPDATE_KINDS = ["machines", "tools", "projects", "instances"] as const;
export type UpdateKind = (typeof UPDATE_KINDS)[number];
export interface Behind {
  readonly count: number;
  readonly of: number;
  /** How long the oldest waits, in days. */
  readonly oldest: number;
}
export interface Applied {
  readonly kind: UpdateKind;
  readonly back: number;
  readonly count: number;
}

/** Hours since the round before a moment began. */
const sinceRound = (back: number) => (back <= 8 ? 8 - back : (ROUND - ((back - 8) % ROUND)) % ROUND);
/** What Orbit brought by itself: the machines' packages at three in the night, tools an hour later, the projects'
 *  dependencies in the day and a half after a round began, and the instances with them. */
function applied(size: number): Applied[] {
  const some = (value: number) => Math.floor(value * size);
  return Array.from({ length: HOURS }, (_, back) => back).flatMap((back): Applied[] => {
    const hour = (14 - (back % DAY) + DAY) % DAY;
    const after = sinceRound(back);
    const round = after < 36 ? Math.sin(((after + 2) / 38) * Math.PI) : 0;
    const list: Applied[] = [
      { kind: "machines", back, count: hour === 3 ? some(2 + 9 * hash(back, 71)) : 0 },
      { kind: "tools", back, count: hour === 4 ? some(2.2 * hash(back, 72)) : 0 },
      { kind: "projects", back, count: Math.floor(round * size * 3.4 * hash(back, 73) + (hash(back, 74) < 0.03 ? 1 : 0)) },
      { kind: "instances", back, count: Math.floor((round * 0.8 + 0.07) * size * 1.3 * hash(back, 75) + 0.1) },
    ];
    return list.filter(({ count }) => count > 0);
  });
}
/** What was behind at a moment, from what is now: it grows through the week and shrinks with a round. */
const SWING: Record<UpdateKind, number> = { machines: 0.6, tools: 0.5, projects: 1.3, instances: 1.2 };
const share = (since: number) => (since < 36 ? 1 - since / 36 : (since - 36) / 132);
export function behindAt(kind: UpdateKind, { count, of }: Behind, back: number) {
  const swing = Math.max(2, count) * SWING[kind] * (share(sinceRound(back)) - share(8)) + (back > 12 ? 1.6 * (hash(Math.floor(back / 12), kind.length) - 0.4) : 0);
  return Math.min(of, Math.max(0, count + Math.round(swing)));
}

const MANY_RESTARTS = ["node-1", "node-3", "node-6", "node-8", "node-9", "node-10", "node-12", "node-13", "node-15"];
const restarting = () =>
  NODE_RECORDS.get()
    .filter((node) => node.reboot)
    .map((node) => node.id);
const lateTools = () => Object.fromEntries(Object.entries(TOOL_SETS.get()).map(([node, set]) => [node, set.tools.filter((tool) => tool.latest).length]));
/** With fifteen machines, 64 in all. */
const MANY_LATE = Object.fromEntries([4, 2, 1, 0, 6, 3, 9, 7, 4, 5, 6, 8, 2, 4, 3].map((count, index) => [`node-${index + 1}`, count]));
const fleetBehind = (): Record<UpdateKind, Behind> => {
  const sets = Object.values(TOOL_SETS.get());
  const tools = sets.flatMap((set) => set.tools);
  return {
    machines: { count: restarting().length, of: NODES.length, oldest: 9 },
    tools: { count: tools.filter((tool) => tool.latest).length, of: tools.length, oldest: 26 },
    projects: {
      count: PROJECTS.filter(({ id }) => Object.values(dependencyResults(id).reports).some((report) => report.findings.length)).length,
      of: PROJECTS.length,
      oldest: 13,
    },
    instances: { count: 3, of: INSTANCES.length, oldest: 6 },
  };
};
const scaled = (behind: Record<UpdateKind, Behind>, counts: readonly [number, number][]) =>
  Object.fromEntries(UPDATE_KINDS.map((kind, index) => [kind, { ...behind[kind], count: counts[index]![0], oldest: counts[index]![1] }])) as Record<UpdateKind, Behind>;

export interface Safety {
  readonly vulnerabilities: readonly Vulnerability[];
  /** The last lookup, in hours back. Everything known is as old as that. */
  readonly lookedUp: number;
  /** How many package entries were looked up, and how many of them have one, where that is worth to know. */
  readonly entries?: { readonly all: number; readonly affected: number };
  readonly applied: readonly Applied[];
  readonly behind: Readonly<Record<UpdateKind, Behind>>;
  /** The machines that wait for a restart, and how many tools each has behind. */
  readonly restarts: readonly string[];
  /** The machines whose own packages are behind. */
  readonly lateNodes: readonly string[];
  readonly lateTools: Readonly<Record<string, number>>;
}
/** The known vulnerabilities of a machine or a project: all, those that need a person, and those being fixed. */
export function knownAt({ vulnerabilities, lookedUp }: Safety, place: string) {
  const standings = vulnerabilities
    .filter(({ places }) => places.some(({ name }) => name === place))
    .map((item) => standingOf(item, lookedUp))
    .filter((standing) => standing && standing !== "fixed");
  const count = (which: Standing) => standings.filter((standing) => standing === which).length;
  return { known: standings.length, urgent: count("needs you"), fixing: count("being fixed") };
}
export interface SafetyScene {
  /** Nothing needs a person, or there is nothing at all. */
  readonly calm?: boolean;
  readonly safe?: boolean;
  /** Thirty projects. */
  readonly real?: boolean;
  /** Fifteen machines. */
  readonly large?: boolean;
  /** The advisories could not be asked for since yesterday morning. */
  readonly stale?: boolean;
}
export function safetyOf({ calm = false, safe = false, real = false, stale = false, large = false }: SafetyScene): Safety {
  const fleet = fleetBehind();
  const behind = large ? { ...fleet, machines: { ...fleet.machines, of: 15 } } : fleet;
  const lookedUp = stale ? morning(1) : 0;
  if (real)
    return {
      vulnerabilities: [...REAL, ...many(), ...past(8, 91), ...DECIDED],
      lookedUp,
      entries: ENTRIES,
      applied: applied(6),
      behind: {
        machines: { count: 11, of: 15, oldest: 41 },
        tools: { count: 64, of: 188, oldest: 58 },
        projects: { count: 18, of: MANY_PROJECTS, oldest: 21 },
        instances: { count: 23, of: 61, oldest: 12 },
      },
      lateTools: MANY_LATE,
      restarts: MANY_RESTARTS,
      lateNodes: [...MANY_RESTARTS, "node-5", "node-11"],
    };
  // In a calm fleet the runtime was raised on Saturday, and what is left waits for the round
  const open = safe
    ? OPEN.map((item, index) => ({ ...item, stuck: undefined, accepted: undefined, fix: item.fix ?? morning(2), work: item.fix ?? morning(2), gone: 2 + index * 5 }))
    : calm
      ? OPEN.map((item) => (item.stuck ? { ...item, stuck: undefined, gone: morning(2) - 4 } : item))
      : OPEN;
  return {
    vulnerabilities: [...open.map((item) => ({ ...item, gone: item.gone === undefined ? undefined : Math.min(item.gone, item.known) }) as Vulnerability), ...past(0.8, 81), ...DECIDED],
    lookedUp,
    applied: applied(1),
    behind: safe ? scaled(behind, [[0, 0], [0, 0], [0, 0], [0, 0]]) : calm ? scaled(behind, [[0, 0], [2, 5], [1, 6], [1, 2]]) : behind,
    lateTools: safe ? {} : calm ? { "node-1": 1, "node-2": 1 } : lateTools(),
    restarts: calm || safe ? [] : restarting(),
    lateNodes: calm || safe ? [] : restarting(),
  };
}
