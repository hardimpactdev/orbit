// What the Activity page opens with: which commands failed, how many there were and how long they took, each by command
// or by who gave it, and what of that stands out. All of it is counted from the records of its list, so that a number
// up here is as many lines down there.
import { JOB_COMMANDS, type Activity } from "../activity/fixture";
import { bucketsOf, HOURS, PERIODS, spanOf, THIS_HOUR } from "./clock";
import { countedRow, of } from "./counted";
import type { History, Measure } from "./history";
import { NOW } from "./outlook";
import { listed, MORE_LINES, tonedChange, type Entry, type Pointed, type Track } from "./tracks";
import { changed, count, plural, seconds, smallShare, tokens, when } from "./words";

export type By = "command" | "caller";
/** Who gave a command that has no caller. */
export const ORBIT = "Orbit itself";
export const callerOf = ({ caller }: Pick<Activity, "caller">) => caller ?? ORBIT;

/** "6ms", "1.4s", "12s", "1m 24s". */
export const lasted = (ms: number) => (ms < 1000 ? `${Math.round(ms)}ms` : ms < 9_950 ? `${(ms / 1000).toFixed(1)}s` : seconds(ms / 1000));
/** An error without the family that its command says already: "host_unavailable" of `instance:wake`. */
export function shortError(error: string, command: string) {
  const [family, ...rest] = error.split(".");
  const own = command.split(":").map((part) => part.replaceAll("-", "_"));
  return rest.length && (own.includes(family!) || own.includes(family!.replace(/s$/, ""))) ? rest.join(".") : error;
}

const HOUR = 3_600_000;
const hourOf = ({ at }: Activity) => Math.max(0, Math.ceil((THIS_HOUR - at) / HOUR));
/** When the period begins, and each of its moments ends. */
export const beginOf = (history: History) => history.starts[history.from]!;
export function momentAt({ starts }: History, at: number) {
  return { from: starts[at]!, to: starts[at + 1] ?? Infinity };
}

/** Records that have something in common: how many, and how long they took, in each part of the period and before it. */
interface Group {
  readonly id: string;
  readonly records: Activity[];
  readonly counts: number[];
  readonly times: number[][];
  readonly timesBefore: number[];
  before: number;
}
interface Known extends Group {
  readonly all: Measure;
  /** What half of them took no longer than, and 95 of a hundred. */
  readonly usual: Measure;
  readonly slow: Measure;
}
/** The value that this part of them does not go beyond. */
function at(values: number[], part: number) {
  if (!values.length) return undefined;
  return values.sort((a, b) => a - b)[Math.min(values.length - 1, Math.floor(part * values.length))];
}
export interface Summary {
  readonly history: History;
  readonly every: Known;
  readonly failed: Known;
  readonly commands: readonly Known[];
  readonly callers: readonly Known[];
  /** The failed ones: of a command with one error, and of a caller. */
  readonly errors: readonly Known[];
  readonly failedCommands: readonly Known[];
  readonly failedCallers: readonly Known[];
}
export const errorKey = (command: string, error: string) => `${command}|${error}`;

/** Goes through the records once. */
export function summaryOf(records: readonly Activity[], history: History): Summary {
  const buckets = bucketsOf(history.period);
  const { before } = spanOf(history.period);
  const place = new Int16Array(HOURS).fill(-2);
  buckets.forEach(([first, last], index) => place.fill(index, first, last + 1));
  place.fill(-1, before[0], Math.min(HOURS, before[1]));
  const sets = { every: new Map<string, Group>(), failed: new Map<string, Group>(), commands: new Map<string, Group>(), callers: new Map<string, Group>(), errors: new Map<string, Group>(), failedCommands: new Map<string, Group>(), failedCallers: new Map<string, Group>() };
  const add = (set: Map<string, Group>, id: string, record: Activity, index: number) => {
    let group = set.get(id);
    if (!group) set.set(id, (group = { id, records: [], counts: buckets.map(() => 0), times: buckets.map(() => []), timesBefore: [], before: 0 }));
    if (index < 0) {
      group.before++;
      if (record.duration !== undefined) group.timesBefore.push(record.duration);
      return;
    }
    group.records.push(record);
    group.counts[index]!++;
    if (record.duration !== undefined) group.times[index]!.push(record.duration);
  };
  for (const record of records) {
    const hour = hourOf(record);
    const index = hour < HOURS ? place[hour]! : -2;
    if (index === -2) continue;
    add(sets.every, "every", record, index);
    add(sets.commands, record.command, record, index);
    add(sets.callers, callerOf(record), record, index);
    if (record.status !== "failed") continue;
    add(sets.failed, "failed", record, index);
    add(sets.errors, errorKey(record.command, record.error ?? ""), record, index);
    add(sets.failedCommands, record.command, record, index);
    add(sets.failedCallers, callerOf(record), record, index);
  }
  const old = history.hours < HOURS;
  const known = (group: Group): Known => {
    const values = <T>(of: (index: number) => T) => buckets.map((_, index) => (index < history.from ? undefined : of(index)));
    const all = group.times.flat();
    const time = (part: number): Measure => ({ id: group.id, values: values((index) => at(group.times[index]!, part)), total: at(all, part), before: old ? undefined : at(group.timesBefore, part) });
    return { ...group, all: { id: group.id, values: values((index) => group.counts[index]!), total: group.records.length, before: old ? undefined : group.before }, usual: time(0.5), slow: time(0.95) };
  };
  const list = (set: Map<string, Group>) => [...set.values()].map(known);
  const none: Group = { id: "none", records: [], counts: buckets.map(() => 0), times: buckets.map(() => []), timesBefore: [], before: 0 };
  return {
    history,
    every: known(sets.every.get("every") ?? none),
    failed: known(sets.failed.get("failed") ?? none),
    commands: list(sets.commands),
    callers: list(sets.callers),
    errors: list(sets.errors),
    failedCommands: list(sets.failedCommands),
    failedCallers: list(sets.failedCallers),
  };
}

/** What a list can be narrowed to from up here. */
export interface Choice {
  readonly command?: string;
  readonly caller?: string;
  readonly error?: string;
  readonly failed?: boolean;
  /** Only those that took at least this long, in milliseconds. */
  readonly slow?: number;
  /** The slowest first. */
  readonly slowest?: boolean;
}

/* What stands out. */
export interface Finding {
  /** What it is about, and what is said of it. */
  readonly name: string;
  readonly said: string;
  /** It goes on. */
  readonly bad: boolean;
  readonly choice: Choice;
}
/** So long without one of them, and they no longer belong together. */
const APART = 6 * HOUR;
const GOES_ON = 2 * HOUR;
/** Fewer than these are chance. */
const SOME = 8;
const MANY = 20;
/** Failures of one kind that belong together: the most of them, from when until when. */
function runOf(records: readonly Activity[]) {
  const times = records.map((record) => record.at).sort((a, b) => a - b);
  const runs: number[][] = [];
  for (const time of times) {
    const last = runs.at(-1);
    if (last && time - last.at(-1)! < APART) last.push(time);
    else runs.push([time]);
  }
  return runs.sort((a, b) => b.length - a.length)[0] ?? [];
}
/** Who gave nearly all of them. */
function giverOf(records: readonly Activity[]) {
  const first = callerOf(records[0]!);
  return records.filter((record) => callerOf(record) === first).length >= records.length * 0.9 ? first : undefined;
}
/**
 * What is not as it was in the period before: what fails again and again, then what became slow, then who asks for much
 * more. What goes on comes first. Two at most.
 */
export function findingsOf({ every, errors, commands, callers }: Summary): readonly Finding[] {
  const more = ({ all }: Known, least: number, times: number) => all.before !== undefined && all.total! >= least && all.total! >= times * Math.max(1, all.before);
  const fails = errors
    .filter((group) => more(group, SOME, 3))
    .map((group) => {
      const run = runOf(group.records);
      const [command, error] = group.id.split("|") as [string, string];
      const giver = giverOf(group.records);
      const bad = NOW - run.at(-1)! < GOES_ON;
      const since = when(Math.floor(run[0]! / HOUR) * HOUR, NOW);
      return { size: group.all.total!, name: command, said: `${bad ? `fails since ${since}` : `failed often ${since}`} with ${shortError(error, command)}${giver ? `, given by ${giver}` : ""}`, bad, choice: { command, error, failed: true } };
    })
    .sort((a, b) => Number(b.bad) - Number(a.bad) || b.size - a.size);
  const slower = commands
    .filter(({ all, usual }) => all.total! >= MANY && all.before! >= MANY && usual.total! >= 2 * usual.before! && usual.total! > 100)
    .map((group) => ({ name: group.id, said: `usually takes ${lasted(group.usual.total!)}, was ${lasted(group.usual.before!)}`, bad: false, choice: { command: group.id, slowest: true } }));
  // Whatever command it is, the slowest wait longer than they did
  const waits = every.slow.before && every.slow.total! >= 2 * every.slow.before && every.slow.total! > 1000 ? [{ name: "The slowest 5%", said: `take over ${lasted(every.slow.total!)}, was ${lasted(every.slow.before)}`, bad: false, choice: { slow: every.slow.total!, slowest: true } }] : [];
  const busier = callers.filter((group) => more(group, 100, 2)).map((group) => ({ name: group.id, said: `gives ${count(group.all.total! / Math.max(1, group.all.before!))} times as many commands as before`, bad: false, choice: { caller: group.id } }));
  return [...fails, ...slower, ...waits, ...busier].slice(0, 2).map(({ name, said, bad, choice }) => ({ name, said, bad, choice }));
}

/** `is` says whether the list is narrowed to a choice, and `choose` narrows it, or lets go of it again. At a moment that
 *  is `chosen` the names are those that were behind it. */
export function activityRows(summary: Summary, by: By, is: (choice: Choice) => boolean, choose: (choice: Choice) => void, chosen?: number): readonly Track[] {
  const { history, every, failed } = summary;
  const { span } = PERIODS[history.period];
  const groups = by === "command" ? summary.commands : summary.callers;
  const keyed = (group: Known) => `${by}:${group.id}`;
  /** A name narrows the list. */
  const pressed = (choice: Choice, what: string) => ({ run: () => choose(choice), pressed: is(choice), tip: is(choice) ? "Shows all again" : `${what}. Shows only these` });
  const share = (at?: number) => (of(every.all, at) ? smallShare((of(failed.all, at) ?? 0) / of(every.all, at)!) : undefined);
  const was = every.all.before && failed.all.before !== undefined ? smallShare(failed.all.before / every.all.before) : undefined;

  const wrong = countedRow({
    id: "failed",
    label: "Failed",
    page: "Activity",
    all: failed.all,
    bad: failed.all,
    // One or two more on a day are chance
    change: { ...tonedChange(failed.all, "less"), ...((failed.all.total ?? 0) < 1.25 * (failed.all.before ?? 0) && (failed.all.total ?? 0) > (failed.all.before ?? 0) && { tone: "neutral" }) },
    words: (at) => ({ text: !of(every.all, at) ? "No commands" : !of(failed.all, at) ? "Every command succeeded" : `${share(at)} of all${at === undefined && was ? `, was ${was}` : ""}` }),
    sources: (by === "command" ? summary.errors : summary.failedCallers).map((group) => {
      const [command, error = ""] = group.id.split("|") as [string, string?];
      if (by === "caller") {
        const most = [...new Set(group.records.map((record) => record.command))].map((name) => ({ name, times: group.records.filter((record) => record.command === name).length })).sort((a, b) => b.times - a.times)[0];
        return { key: `caller:${group.id}`, name: group.id, all: group.all, ...(most && { note: `mostly ${most.name}` }) };
      }
      return { key: `error:${group.id}`, name: command, note: shortError(error, command), all: group.all };
    }),
    chosen,
    many: by === "command" ? "errors" : "callers",
    summary: `${count(failed.all.total ?? 0)} of ${plural(every.all.total ?? 0, "command")} failed in ${span}. ${[...summary.errors].sort((a, b) => b.all.total! - a.all.total!).slice(0, 3).map((group) => `${group.id.replace("|", " with ")} ${count(group.all.total!)}`).join(", ")}.`,
  });
  const failing = (key: string): Choice => {
    const id = key.slice(key.indexOf(":") + 1);
    const [command, error] = id.split("|") as [string, string];
    return key.startsWith("caller:") ? { caller: id, failed: true } : { command, error, failed: true };
  };
  const isNamed = (key: string) => key !== "others";
  const before = (total: number | undefined) => (total === undefined ? "" : `, ${total ? count(total) : "none"} in the ${span} before`);

  const all = countedRow({
    id: "commands",
    label: "Commands",
    page: "Activity",
    all: every.all,
    // More of them is neither good nor bad
    change: { ...tonedChange(every.all, "more"), tone: "neutral" },
    say: (value) => (value < 10_000 ? count(value) : tokens(value)),
    // Where one reads which command is used most, it has to be said
    words: (at) => ({ text: at === undefined ? "Reads are not counted" : "" }),
    sources: groups.map((group) => ({ key: keyed(group), name: group.id, all: group.all })),
    notes: ({ key }, at) => {
      const group = groups.find((entry) => keyed(entry) === key)!;
      return at === undefined ? news(group.all.total, group.all.before) : undefined;
    },
    chosen,
    many: by === "command" ? "commands" : "callers",
    summary: `${plural(every.all.total ?? 0, "command")} in ${span}, without successful reads. Most: ${[...groups].sort((a, b) => b.all.total! - a.all.total!).slice(0, 3).map((group) => `${group.id} ${count(group.all.total!)}`).join(", ")}.`,
  });

  const slow = groups.filter((group) => group.records.length >= 3 && group.slow.total !== undefined).sort((a, b) => (chosen === undefined ? 0 : (of(b.slow, chosen) ?? -1) - (of(a.slow, chosen) ?? -1)) || b.slow.total! - a.slow.total!);
  const time = (value: number | undefined) => (value === undefined ? "–" : lasted(value));
  /** A few percent are no news. */
  const news = (now: number | undefined, then: number | undefined) => (then === 0 && now ? "new" : now !== undefined && then && Math.abs(now / then - 1) >= 0.1 ? changed(now, then) : undefined);
  const worse = every.slow.before !== undefined && every.slow.total !== undefined && every.slow.total >= 2 * every.slow.before;
  const slowest: Choice = { slow: every.slow.total ?? 0, slowest: true };
  const top = Math.max(1, ...every.slow.values.map((value) => value ?? 0));

  return [
    {
      ...wrong,
      // A few that failed do not fill the chart: its scale goes to a tenth of what was asked at least
      least: Math.max(1, ...every.all.values.map((value) => value ?? 0)) / 10,
      // Of a command all that failed is a part of it too, for whoever points at the command elsewhere
      parts: [...wrong.parts, ...(by === "command" ? summary.failedCommands.map((group) => ({ key: `command:${group.id}`, name: group.id, values: group.all.values })) : [])],
      ...(failed.all.total && { press: { label: is({ failed: true }) ? "Shows all again" : "Shows the failed ones in the list", run: () => choose({ failed: true }), pressed: is({ failed: true }) } }),
      entries: (at, pointed) =>
        wrong.entries!(at, pointed).map((entry): Entry => {
          if (!isNamed(entry.key)) return entry;
          const choice = failing(entry.key);
          const group = (by === "command" ? summary.errors : summary.failedCallers).find(({ id }) => id === entry.key.slice(entry.key.indexOf(":") + 1))!;
          return { ...entry, ...(choice.command && { of: [`command:${choice.command}`] }), ...(entry.name.length > 18 && { fits: true }), ...pressed(choice, `${choice.error ?? "Failed"}: ${plural(group.all.total!, "time")}${before(group.all.before)}`) };
        }),
    },
    {
      ...all,
      entries: (at, pointed) =>
        all.entries!(at, pointed).map((entry): Entry => {
          if (!isNamed(entry.key)) return entry;
          const group = groups.find((other) => keyed(other) === entry.key)!;
          return { ...entry, ...pressed({ [by]: group.id }, `${plural(group.all.total!, "time")}${before(group.all.before)}`) };
        }),
    },
    {
      id: "duration",
      label: "Duration",
      page: "Activity",
      value: (at) => time(of(every.usual, at)),
      whose: (at) => (of(every.usual, at) === undefined ? undefined : "usually"),
      words: (at) => {
        const [value, then] = [of(every.slow, at), every.slow.before];
        if (value === undefined) return { text: "No commands" };
        const text = `Slowest 5% over ${lasted(value)}`;
        if (at !== undefined || then === undefined) return { text };
        return { text, change: `was ${lasted(then)}`, ...(worse && { tone: "warning" as const }) };
      },
      ...(every.slow.total !== undefined && { press: { label: is(slowest) ? "Shows all again" : "Shows the slowest 5% in the list", run: () => choose(slowest), pressed: is(slowest) } }),
      form: "range",
      values: every.slow.values,
      low: every.usual.values,
      scale: [
        { value: 10, words: "10ms" },
        { value: 1_000, words: "1s" },
        { value: 100_000, words: "2m" },
      ].filter(({ value }) => value < top * 0.7),
      parts: groups.map((group) => ({ key: keyed(group), name: group.id, values: group.slow.values, low: group.usual.values })),
      peak: lasted,
      entries: (at?: number, pointed?: Pointed) =>
        listed(
          slow.map((group) => ({ ...group.slow, group })),
          MORE_LINES,
          pointed,
          ({ group }): Entry => ({
            key: keyed(group),
            name: group.id,
            ...(of(group.usual, at) !== undefined && { note: `usually ${time(of(group.usual, at))}` }),
            value: time(of(group.slow, at)),
            ...pressed({ [by]: group.id, slowest: true }, `5% of them take longer than ${time(group.slow.total)}${by === "command" && JOB_COMMANDS.has(group.id) ? " to be accepted. The job itself is in Operations" : ""}`),
          }),
          (rest) => ({ value: `≤ ${time(rest.reduce<number | undefined>((most, { group }) => Math.max(most ?? 0, of(group.slow, at) ?? 0), undefined))}` }),
          by === "command" ? "commands" : "callers",
        ),
      summary: `Half of the commands in ${span} took no longer than ${time(every.usual.total)}, and 95 of a hundred no longer than ${time(every.slow.total)}. The slowest: ${slow.slice(0, 3).map((group) => `${group.id} ${time(group.slow.total)}`).join(", ")}.`,
    },
  ];
}
