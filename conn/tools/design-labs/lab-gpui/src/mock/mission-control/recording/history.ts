// What the Dashboard's charts are drawn from: 60 days of the shared fleet, hour by hour. Invented, but one story for
// all periods and all pages. Totals are those of Tasks, the instances' visitors and deployments are those of their
// pages, and the past day's operations are the Operations page's. Everything else follows from these: an operation
// loads the machine that does it. The same on every load.
import snapshots from "../../taskInsights.json";
import { OPERATIONS, isFailed, isTurn, type Operation } from "../operations/fixture";
import { RECORDS } from "../instances/fixture";
import { MORE_NODES, NODE_RECORDS } from "../nodes/fixture";
import { instanceById } from "../shared";
import { bucketsOf, hash, HOURS, MINUTES, spanOf, startOf, THIS_HOUR, type Period } from "./clock";
import { behindAt, safetyOf, standingOf, UPDATE_KINDS, type Safety, type SafetyScene, type UpdateKind, type Vulnerability } from "./safety";

const HOUR = 3_600_000;
export const hourOfDay = (back: number) => new Date(startOf(back)).getUTCHours();
export const wave = (hour: number, top: number) => (1 + Math.cos(((hour - top) / 12) * Math.PI)) / 2;
const bell = (back: number, middle: number, wide: number) => Math.exp(-(((back - middle) / wide) ** 2));

/** The busy moments that the charts tell of: a release over the whole fleet on Saturday morning, a larger one two
 *  weeks ago, and one in the month before. */
const RELEASES = [
  { middle: 76, wide: 2.2, load: 1, operations: 13, failed: 4 },
  { middle: 362, wide: 5, load: 0.85, operations: 34, failed: 9 },
  { middle: 1003, wide: 5, load: 0.7, operations: 30, failed: 8 },
] as const;
const release = (back: number) => RELEASES.reduce((sum, { middle, wide, load }) => sum + load * bell(back, middle, wide), 0);

/** Shares totals out over the hours, each stretch [from, to) its own, by a weight for each hour. */
function shareOut(totals: readonly (readonly [from: number, to: number, total: number])[], weight: (back: number) => number) {
  const hours = new Float64Array(HOURS);
  for (const [from, to, total] of totals) {
    let sum = 0;
    for (let back = from; back < Math.min(to, HOURS); back++) sum += weight(back);
    for (let back = from; back < Math.min(to, HOURS); back++) hours[back] = (weight(back) / sum) * total;
  }
  return hours;
}
/** The same for things that are counted: each falls in an hour by chance, sooner where the weight is. */
function countOut(totals: Parameters<typeof shareOut>[0], weight: (back: number) => number) {
  const shares = shareOut(totals, weight);
  const hours = new Float64Array(HOURS);
  for (const [from, , total] of totals)
    for (let index = 0; index < total; index++) {
      let left = hash(from, index, 57) * total;
      let back = from;
      while (left >= shares[back]!) left -= shares[back++]!;
      hours[back]! += 1;
    }
  return hours;
}

/* Tasks: the totals of its insights for each period, and what they were in the one before. */
const DAY = 24;
const WEEK = 168;
const MONTH = bucketsOf("30d")[0]![1] + 1;
const parts = (day: number, dayBefore: number, week: number, weekBefore: number, month: number, monthBefore: number) =>
  [
    [0, DAY, day],
    [DAY, 2 * DAY, dayBefore],
    [2 * DAY, WEEK, week - day - dayBefore],
    [WEEK, 2 * WEEK, weekBefore],
    [2 * WEEK, MONTH, month - week - weekBefore],
    [MONTH, HOURS, monthBefore],
  ] as const;
/** Agents work day and night, a little less towards the morning. */
const agents = (back: number) => (0.55 + 0.45 * wave(hourOfDay(back), 15)) * (0.5 + hash(back, 7)) + release(back) * 1.6;
const MERGED = countOut(parts(4, 4, 27, 30, 117, 129), (back) => agents(back) * (0.4 + hash(back, 3)));
/** Whose tasks they were. The past day's are those in the board's lane Done. */
const OF_LATE = ["orbit", "lumen", "orbit", "atlas"];
const TASK_PROJECTS = [["orbit", 0.52], ["ledger", 0.16], ["atlas", 0.12], ["lumen", 0.1], ["quill", 0.1]] as const;
/** The finished tasks, the newest first. */
export const FINISHED = [...MERGED].flatMap((count, back) => Array.from({ length: count }, (_, index) => ({ back, index }))).map(({ back, index }, at) => {
  let pick = hash(back, index, 51);
  return { back, at, project: OF_LATE[at] ?? (TASK_PROJECTS.find(([, share]) => (pick -= share) < 0) ?? TASK_PROJECTS[0])[0] };
});
const TOKENS = shareOut(parts(6.77e6, 7.44e6, 45.7e6, 55.7e6, 198e6, 238.6e6), agents);
/** Each model's part of an hour's tokens. The first one takes over from the second in the past week. */
const MODELS: readonly (readonly [name: string, provider: string, weight: (back: number) => number])[] = [
  ["GPT-6.2-Sol", "codex", (back) => 0.34 + 0.34 / (1 + Math.exp((back - 120) / 30))],
  ["Claude Opus 5.5", "claude", (back) => 0.44 - 0.2 / (1 + Math.exp((back - 120) / 30))],
  ["Gemini 4 Neon", "antigravity", () => 0.11],
  ["Claude Haiku 5.5", "claude", () => 0.07],
  ["Grok 4.7", "grok", () => 0.03],
];

/* Deployments: the instances' own, and older ones in the same rhythm than their pages list. */
interface Deploy {
  readonly project: string;
  readonly at: number;
  readonly back: number;
  readonly failed: boolean;
  readonly running: boolean;
  /** Seconds from the merge until it started, and then until it was live. */
  readonly waited: number;
  readonly took: number;
}
const hoursBack = (minutesAgo: number) => Math.max(0, Math.ceil((minutesAgo - MINUTES) / 60));
export const DEPLOYS: readonly Deploy[] = RECORDS.filter((record) => record.kind === "production" && record.deployments.length > 0).flatMap(
  (record, site) => {
    const listed = record.deployments;
    const deploy = (index: number, minutesAgo: number, took: number, failed: boolean, running = false): Deploy => {
      const back = hoursBack(minutesAgo);
      // Waiting became shorter over the weeks; one project's queue is slower than the others'
      const usual = 9 + Math.min(back, 700) / 70 + (record.projectId === "harbor" ? 14 : 0);
      return { project: record.projectId, at: THIS_HOUR + (MINUTES - minutesAgo) * 60_000, back, failed, running, took, waited: usual * 60 * (0.55 + 0.9 * hash(site, index, 5)) };
    };
    const known = listed.map((item, index) => deploy(index, item.minutesAgo, item.seconds ?? 45, item.status === "Failed", item.status === "Running"));
    const older: Deploy[] = [];
    for (let index = listed.length, at = listed.at(-1)!.minutesAgo; hoursBack(at) < HOURS; index++) {
      at += 240 + hash(site, index) * 1900;
      older.push(deploy(index, at, 38 + hash(site, index, 2) * 60, hash(site, index, 9) < 0.05));
    }
    return [...known, ...older].filter(({ back }) => back < HOURS);
  },
);

/* Operations. */
export interface Order {
  readonly kind: string;
  readonly node: string;
  /** What it was about, where that is a project. */
  readonly project?: string;
  /** When it was made, and in which hour back. */
  readonly at: number;
  readonly back: number;
  readonly failed: boolean;
  readonly took: number;
}
function nodeOf({ target, caller }: Operation) {
  if (target.type === "node") return target.id;
  if (target.type === "instance") return instanceById(target.id)?.nodeId ?? "node-1";
  return target.type === "task" ? "node-3" : (caller ?? "node-1");
}
const listed: readonly Order[] = OPERATIONS.filter((operation) => !isTurn(operation)).map((operation) => ({
  kind: operation.kind,
  node: nodeOf(operation),
  at: operation.created,
  back: Math.max(0, Math.ceil((THIS_HOUR - operation.created) / HOUR)),
  failed: isFailed(operation),
  took: operation.started === undefined ? 0 : ((operation.finished ?? THIS_HOUR + MINUTES * 60_000) - operation.started) / 1000,
}));
/** What the fleet does by itself: its kinds, how often of a hundred, how long, and how often of a hundred it fails. */
const KINDS: readonly (readonly [kind: string, often: number, least: number, most: number, fails: number, nodes: readonly string[]])[] = [
  ["tasks.check", 34, 150, 700, 6, ["node-3", "node-3", "node-2"]],
  ["node.converge", 12, 60, 260, 5, ["node-1", "node-2", "node-3"]],
  ["instance.create", 12, 18, 42, 2, ["node-2", "node-3"]],
  ["instance.wake", 18, 5, 31, 4, ["node-2", "node-3"]],
  ["schedule.run", 16, 20, 90, 1, ["node-1"]],
  ["process.restart", 8, 3, 9, 1, ["node-1"]],
];
function made(back: number, index: number, fails?: boolean): Order {
  let pick = hash(back, index, 11) * 100;
  const [kind, , least, most, chance, nodes] = KINDS.find(([, often]) => (pick -= often) < 0) ?? KINDS[0]!;
  return {
    kind,
    node: nodes[Math.floor(hash(back, index, 12) * nodes.length)]!,
    at: startOf(back) + hash(back, index, 15) * HOUR,
    back,
    failed: fails ?? hash(back, index, 13) * 100 < chance,
    took: least + hash(back, index, 14) * (most - least),
  };
}
const KNOWN = 2 * DAY + 3;
export const ORDERS: readonly Order[] = [
  ...listed,
  // A deployment is an operation too. One that failed in the past days is on the Operations page already.
  ...DEPLOYS.filter((deploy) => !deploy.running && (deploy.back > KNOWN || !deploy.failed)).map(
    ({ project, at, back, failed, took }): Order => ({ kind: "instance.deploy", node: "node-1", project, at, back, failed, took }),
  ),
  ...Array.from({ length: HOURS - DAY }, (_, index) => index + DAY).flatMap((back) => {
    const usual = Math.floor(0.45 + 1.1 * hash(back, 21) * (0.4 + 0.6 * wave(hourOfDay(back), 14)));
    return Array.from({ length: usual }, (_, index) => made(back, index, back > KNOWN ? undefined : false));
  }),
  ...RELEASES.flatMap(({ middle, wide, operations, failed }, which) =>
    Array.from({ length: operations }, (_, index) => {
      const back = Math.round(middle + (hash(which, index, 31) - 0.5) * 2.2 * wide);
      const order = made(back, 100 + index, index < failed);
      return index % 3 ? { ...order, kind: "tasks.check", took: 420 + order.took } : { ...order, kind: "node.converge" };
    }),
  ),
];

/* Machines: the highest of each hour, from 0 to 1. */
export interface Machine {
  readonly id: string;
  /** Nothing where it was not measured. */
  readonly cpu: readonly (number | undefined)[];
  readonly memory: readonly (number | undefined)[];
  readonly disk: readonly (number | undefined)[];
  /** What its disk holds, and what it gained in a day over the past week, in GiB. */
  readonly size: number;
  readonly daily: number;
}
const clip = (value: number) => Math.min(0.985, Math.max(0.03, value));
const busy = new Map<string, Float64Array>();
for (const { node, back, took } of ORDERS) {
  const hours = busy.get(node) ?? busy.set(node, new Float64Array(HOURS)).get(node)!;
  hours[back]! += took;
}
interface Habit {
  readonly cpu: number;
  /** How much of its CPU follows the visitors and the agents, and an operation of ten minutes adds. */
  readonly visitors: number;
  readonly agents: number;
  readonly work: number;
  readonly memory: number;
  readonly grows: number;
  /** GiB a day, in the past two weeks and before. */
  readonly daily: readonly [now: number, before: number];
}
const HABITS: Readonly<Record<string, Habit>> = {
  "node-1": { cpu: 0.14, visitors: 0.16, agents: 0.02, work: 0.16, memory: 0.5, grows: 0.05, daily: [0.9, 0.9] },
  "node-2": { cpu: 0.12, visitors: 0, agents: 0.4, work: 0.1, memory: 0.42, grows: 0.36, daily: [2.1, 2.4] },
  "node-3": { cpu: 0.08, visitors: 0, agents: 0.2, work: 0.24, memory: 0.3, grows: 0.2, daily: [17.9, 8.5] },
};
function machine(id: string, habit: Habit, seed: number, disk: number, size: number, calm: boolean): Machine {
  const work = busy.get(id);
  const hours = Array.from({ length: HOURS }, (_, back) => back);
  const load = (back: number) => habit.agents * (agents(back) / 1.5) * 0.9 + habit.work * Math.min(1.5, (work?.[back] ?? 0) / 600);
  const daily = calm ? Math.min(habit.daily[0], 1.6) : habit.daily[0];
  return {
    id,
    size,
    daily,
    cpu: hours.map((back) =>
      clip(habit.cpu + habit.visitors * wave(hourOfDay(back), 14) + load(back) + 0.07 * (hash(seed, back) - 0.5) + (seed === 2 ? 0.16 * bell(back, 76, 2.4) + 0.12 * bell(back, 362, 7) : 0)),
    ),
    memory: hours.map((back) => {
      // This morning the agents' machine filled up until an instance could not wake (operation 8838)
      const full = !calm && seed === 1 ? 0.27 * bell(back, 0, 3.4) + (back ? 0 : 0.12) : 0;
      return clip(habit.memory + habit.grows * Math.min(1, agents(back) / 1.7) + 0.035 * (hash(seed, back, 2) - 0.5) + full);
    }),
    disk: hours.map((back) => {
      const recent = Math.min(back, 2 * WEEK);
      return clip((disk - (recent * daily + (back - recent) * (calm ? daily : habit.daily[1])) / DAY + (hash(seed, back, 3) - 0.5) * size * 0.002) / size);
    }),
  };
}
const seeds = Object.keys(HABITS);
const measured = (calm: boolean) =>
  NODE_RECORDS.get()
    .filter((node) => node.metrics)
    .map((node) => machine(node.id, HABITS[node.id]!, seeds.indexOf(node.id), node.metrics!.disk[0], node.metrics!.disk[1], calm));

/* Visitors. */
interface Site {
  readonly project: string;
  /** Absent while its figures cannot be read. */
  readonly hours?: Float64Array;
}
/** What a site had a week and a month ago, against now. */
const THEN: Readonly<Record<string, readonly [day: number, week: number, month: number]>> = {
  orbit: [0.94, 0.95, 0.86],
  relay: [1.05, 0.92, 0.97],
  harbor: [1.42, 1.27, 1.08],
  ledger: [0.8, 0.74, 0.7],
  lumen: [1, 1.02, 1.04],
  kite: [1.1, 0.9, 1],
};
const SITES: readonly Site[] = RECORDS.filter((record) => record.kind === "production" && record.analytics?.enabled).map((record, seed) => {
  const { visitors, error } = record.analytics!;
  if (error) return { project: record.projectId };
  const [day, week, month] = THEN[record.projectId] ?? [1, 1, 1];
  const totals = parts(visitors["24h"], visitors["24h"] * day, visitors["7d"], visitors["7d"] * week, visitors["30d"], visitors["30d"] * month);
  return { project: record.projectId, hours: shareOut(totals, (back) => (0.12 + wave(hourOfDay(back), 15) ** 1.6) * (0.82 + 0.36 * hash(seed, back, 41))) };
});

/** How many came to a site in an hour. Nothing where that is not counted. */
export const visitorsAt = (project: string, back: number) => SITES.find((site) => site.project === project)?.hours?.[back];

/** What the page can be shown with, beside the fleet as it is. */
export interface Scene extends SafetyScene {
  /** Nothing is wrong, and nothing runs out. */
  readonly calm?: boolean;
  /** A machine was not measured for a while. */
  readonly gap?: boolean;
  /** Orbit was installed an hour ago. */
  readonly fresh?: boolean;
}

/** How the others of a fleet of fifteen are used: CPU by itself, with the visitors and with the agents, memory, and what
 *  the disk gains in a day. Their sizes are the Nodes page's. */
const LARGE = [
  ["node-5", 0.1, 0.1, 0.3, 0.41, 2.2],
  ["node-6", 0.06, 0.04, 0.12, 0.33, 0.4],
  ["node-7", 0.16, 0.34, 0.1, 0.52, 3.8],
  ["node-8", 0.09, 0.22, 0.2, 0.46, 5.1],
  ["node-9", 0.05, 0.02, 0.05, 0.21, 0.3],
  ["node-10", 0.12, 0.12, 0.16, 0.6, 0.8],
  ["node-11", 0.07, 0.28, 0.12, 0.38, 2.9],
  ["node-12", 0.2, 0.05, 0.06, 0.66, 6.2],
  ["node-13", 0.04, 0.03, 0.04, 0.28, 0.1],
  ["node-14", 0.11, 0.18, 0.14, 0.44, 9.4],
  ["node-15", 0.06, 0.08, 0.1, 0.35, 1.2],
] as const;

export interface Measure {
  readonly id: string;
  /** One for each bucket. Nothing where there was nothing to measure. */
  readonly values: readonly (number | undefined)[];
  /** Over the whole period, and over the one before. */
  readonly total: number | undefined;
  readonly before: number | undefined;
}
export interface History {
  readonly period: Period;
  /** When each bucket starts. */
  readonly starts: readonly number[];
  /** The bucket in which Orbit began to measure, where that is in the period. */
  readonly from: number;
  /** How many hours are known, back from now. */
  readonly hours: number;
  readonly tasks: Measure;
  readonly taskProjects: readonly Measure[];
  readonly live: Measure;
  /** Seconds from the merge until it was live, the middle one, and of these until it started. */
  readonly lead: Measure;
  readonly waited: Measure;
  readonly projects: readonly (Measure & { readonly lead: Measure; readonly waited: Measure })[];
  readonly operations: Measure;
  readonly failed: Measure;
  /** Seconds of each kind. */
  readonly kinds: readonly (Measure & { readonly failures: Measure; /** How many there were. */ readonly ran: Measure })[];
  readonly tokens: Measure;
  /** What a task took, as the Tasks page has it: tokens that led to nothing are not in it. */
  readonly perTask?: { readonly value: string; readonly change: string } | undefined;
  readonly models: readonly (Measure & { readonly provider: string })[];
  readonly machines: readonly {
    readonly id: string;
    readonly size: number;
    readonly daily: number;
    readonly cpu: Measure;
    readonly memory: Measure;
    readonly disk: Measure;
    /** The same hour by hour, from 0 to 1, and as it is now. */
    readonly hourly: Readonly<Record<Load, Hourly>>;
    readonly now: Readonly<Record<Load, number>>;
  }[];
  /** The hour each machine's CPU and memory stood highest, in hours back. */
  readonly peaks: Readonly<Record<"cpu" | "memory", Readonly<Record<string, number>>>>;
  /** The known vulnerabilities, and those of them that need a person: how many there are at each moment. */
  readonly open: Measure;
  readonly urgent: Measure;
  /** What Orbit updated, and what is behind. */
  readonly updates: Measure;
  readonly updateKinds: readonly (Measure & { readonly id: UpdateKind; readonly behind: Measure })[];
  readonly behind: Measure;
  readonly safety: Safety;
  readonly visitors: Measure;
  readonly sites: readonly Measure[];
  /** Sites whose figures cannot be read. */
  readonly unread: readonly string[];
}

/** What is measured of a machine. */
export type Load = "cpu" | "memory" | "disk";
export type Hourly = (back: number) => number | undefined;
type Fold = (values: readonly number[]) => number | undefined;
export const sum: Fold = (values) => values.reduce((total, value) => total + value, 0);
export const highest: Fold = (values) => (values.length ? Math.max(...values) : undefined);
/** Hours run back in time, so the first is the newest. */
const newest: Fold = (values) => values[0];

/** Makes measures of what is known hour by hour, for the last `hours`. */
export function measuring(period: Period, hours: number) {
  const { end, before } = spanOf(period);
  const over = (hourly: Hourly, fold: Fold, from: number, to: number) => {
    const values: number[] = [];
    for (let back = from; back < Math.min(to, hours); back++) {
      const value = hourly(back);
      if (value !== undefined) values.push(value);
    }
    return from >= hours ? undefined : fold(values);
  };
  return (id: string, hourly: Hourly, fold: Fold): Measure => ({
    id,
    values: bucketsOf(period).map(([first, last]) => over(hourly, fold, first, last + 1)),
    total: over(hourly, fold, 0, end),
    before: hours < HOURS ? undefined : over(hourly, fold, ...before),
  });
}
/** Counts what happened, or adds up a value of it. */
export const counting =
  (measure: ReturnType<typeof measuring>) =>
  <Item extends { readonly back: number }>(id: string, items: readonly Item[], value: (item: Item) => number = () => 1): Measure => {
    const hours = new Float64Array(HOURS);
    for (const item of items) if (item.back < HOURS) hours[item.back]! += value(item);
    return measure(id, (back) => hours[back], sum);
  };
/** How many there are at a moment: a bucket has the number at its end, and none after the last lookup. */
export const levels =
  (period: Period, fresh: boolean) =>
  (id: string, at: (back: number) => number, since = 0): Measure => ({
    id,
    values: bucketsOf(period).map(([first]) => (fresh || first < since ? undefined : at(first))),
    total: fresh ? undefined : at(since),
    before: fresh ? undefined : at(spanOf(period).end),
  });
/** The known vulnerabilities, and those that need a person. */
export function knownIn({ vulnerabilities, lookedUp }: Safety, period: Period, fresh = false): Pick<History, "open" | "urgent"> {
  const level = levels(period, fresh);
  const known = (which: (item: Vulnerability, back: number) => boolean) => (back: number) => vulnerabilities.filter((item) => which(item, back)).length;
  return {
    open: level("open", known((item, back) => !["fixed", undefined].includes(standingOf(item, back))), lookedUp),
    urgent: level("urgent", known((item, back) => standingOf(item, back) === "needs you"), lookedUp),
  };
}

export function historyOf(period: Period, scene: Scene = {}): History {
  const { calm = false, gap = false, fresh = false, large = false } = scene;
  const buckets = bucketsOf(period);
  const { end, before } = spanOf(period);
  const history = fresh ? 2 : HOURS;
  const measure = measuring(period, history);
  const counted = counting(measure);
  const largest = <Part extends Measure>(list: readonly Part[]) =>
    [...list].filter(({ total }) => total).sort((a, b) => b.total! - a.total!);

  const deploys = DEPLOYS.filter(({ failed, running }) => !failed && !running).filter(({ project }) => !fresh || project === "orbit");
  /** The middle one of the deployments in a stretch. */
  const middle = (id: string, seconds: (deploy: Deploy) => number, own: readonly Deploy[] = deploys): Measure => {
    const of = (from: number, to: number) => {
      const values = own.filter(({ back }) => back >= from && back < Math.min(to, history)).map(seconds).sort((a, b) => a - b);
      return values.length ? values[Math.floor(values.length / 2)] : undefined;
    };
    return { id, values: buckets.map(([first, last]) => of(first, last + 1)), total: of(0, end), before: fresh ? undefined : of(...before) };
  };
  // A calm fleet had its failures too, but not lately
  const orders = calm ? ORDERS.map((order) => (order.back < 60 ? { ...order, failed: false } : order)) : ORDERS;
  const machines = [
    ...measured(calm).filter((_, index) => !fresh || !index),
    ...(large
      ? LARGE.map(([id, cpu, visitors, agentsPart, memory, daily], index) => {
          const [used, size] = MORE_NODES[index]!.metrics!.disk;
          return machine(id, { cpu, visitors, agents: agentsPart, work: 0.1, memory, grows: 0.14, daily: [daily, daily] }, 20 + index, used, size, calm);
        })
      : []),
  ].map((item) => {
    // Its exporter did not answer for a sixth of the period
    const lost = (back: number) => gap && item.id === "node-2" && back > end * 0.22 && back < end * 0.4;
    const read = (values: readonly (number | undefined)[]): Hourly => (back) => (lost(back) ? undefined : values[back]);
    const hourly = { cpu: read(item.cpu), memory: read(item.memory), disk: read(item.disk) };
    return {
      id: item.id,
      size: item.size,
      daily: item.daily,
      cpu: measure(item.id, hourly.cpu, highest),
      memory: measure(item.id, hourly.memory, highest),
      disk: measure(item.id, hourly.disk, newest),
      hourly,
      now: { cpu: item.cpu[0]!, memory: item.memory[0]!, disk: item.disk[0]! },
    };
  });
  const peak = (key: "cpu" | "memory") =>
    Object.fromEntries(
      machines.map((item) => {
        const values = Array.from({ length: Math.min(end, history) }, (_, back) => item.hourly[key](back) ?? 0);
        return [item.id, values.indexOf(Math.max(...values))];
      }),
    );
  const safety = safetyOf(scene);
  const level = levels(period, fresh);
  const updateKinds = UPDATE_KINDS.map((kind) => ({
    ...counted(kind, safety.applied.filter((item) => item.kind === kind), ({ count }) => count),
    id: kind,
    behind: level(kind, (back) => behindAt(kind, safety.behind[kind], back)),
  }));
  const sites = SITES.flatMap(({ project, hours }) => (hours && !fresh ? [measure(project, (back) => hours[back], sum)] : []));
  return {
    period,
    starts: buckets.map(([, oldest]) => startOf(oldest)),
    from: fresh ? buckets.findIndex(([, oldest]) => oldest < history) + (buckets.at(-1)![1] >= history ? buckets.length : 0) : 0,
    hours: history,
    tasks: measure("tasks", (back) => MERGED[back], sum),
    taskProjects: largest(TASK_PROJECTS.map(([project]) => counted(project, FINISHED.filter((task) => task.project === project)))),
    live: counted("live", deploys),
    lead: middle("lead", ({ waited, took }) => waited + took),
    waited: middle("waited", ({ waited }) => waited),
    projects: largest(
      [...new Set(deploys.map(({ project }) => project))].map((project) => {
        const own = deploys.filter((deploy) => deploy.project === project);
        return { ...counted(project, own), lead: middle(project, ({ waited, took }) => waited + took, own), waited: middle(project, ({ waited }) => waited, own) };
      }),
    ),
    operations: counted("operations", orders),
    failed: counted("failed", orders.filter(({ failed }) => failed)),
    kinds: largest(
      [...new Set(orders.map(({ kind }) => kind))].map((kind) => {
        const same = orders.filter((order) => order.kind === kind);
        return { ...counted(kind, same, ({ took }) => took), failures: counted(kind, same.filter(({ failed }) => failed)), ran: counted(kind, same) };
      }),
    ),
    tokens: measure("tokens", (back) => TOKENS[back], sum),
    perTask: fresh ? undefined : snapshots[period].find(({ id }) => id === "tokens"),
    models: largest(
      MODELS.map(([name, provider, weight]) => ({
        ...measure(name, (back) => (TOKENS[back]! * weight(back)) / MODELS.reduce((all, [, , other]) => all + other(back), 0), sum),
        provider,
      })),
    ),
    machines,
    peaks: { cpu: peak("cpu"), memory: peak("memory") },
    ...knownIn(safety, period, fresh),
    updates: counted("updates", safety.applied, ({ count }) => count),
    updateKinds,
    behind: level("behind", (back) => UPDATE_KINDS.reduce((all, kind) => all + behindAt(kind, safety.behind[kind], back), 0)),
    safety,
    visitors: measure("visitors", (back) => (fresh ? undefined : SITES.reduce((all, { hours }) => all + (hours?.[back] ?? 0), 0)), sum),
    sites: largest(sites),
    unread: fresh || calm ? [] : SITES.flatMap(({ project, hours }) => (hours ? [] : [project])),
  };
}
