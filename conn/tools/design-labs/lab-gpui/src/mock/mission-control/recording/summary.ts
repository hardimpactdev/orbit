// Records that have something in common: how many there were, how many of them failed and how long they took, over the
// period and in each of its moments. The rows of Activity and of Operations are made of these.
import { bucketsOf, HOURS, spanOf, THIS_HOUR } from "./clock";
import type { History, Measure } from "./history";

/** What a record has to say: a command that was given, or an operation of its kind. */
export interface Told {
  readonly at: number;
  readonly command: string;
  readonly caller?: string | undefined;
  readonly status: string;
  readonly error?: string | undefined;
  /** Without one it has not ended. */
  readonly duration?: number | undefined;
}
/** Who gave a command that has no caller. */
export const ORBIT = "Orbit itself";
export const callerOf = ({ caller }: Pick<Told, "caller">) => caller ?? ORBIT;

const HOUR = 3_600_000;
const hourOf = ({ at }: Told) => Math.max(0, Math.ceil((THIS_HOUR - at) / HOUR));
/** When the period begins, and each of its moments ends. */
export const beginOf = (history: History) => history.starts[history.from]!;
export function momentAt({ starts }: History, at: number) {
  return { from: starts[at]!, to: starts[at + 1] ?? Infinity };
}

/** Records that have something in common: how many, and how long they took, in each part of the period and before it. */
interface Group {
  readonly id: string;
  readonly records: Told[];
  readonly counts: number[];
  readonly times: number[][];
  readonly timesBefore: number[];
  before: number;
}
export interface Known extends Group {
  readonly all: Measure;
  /** What half of them took no longer than, and 95 of a hundred. */
  readonly usual: Measure;
  readonly slow: Measure;
}
/** The value that this part of them does not go beyond. */
export function partOf(values: number[], part: number) {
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
export function summaryOf(records: readonly Told[], history: History): Summary {
  const buckets = bucketsOf(history.period);
  const { before } = spanOf(history.period);
  const place = new Int16Array(HOURS).fill(-2);
  buckets.forEach(([first, last], index) => place.fill(index, first, last + 1));
  place.fill(-1, before[0], Math.min(HOURS, before[1]));
  const sets = { every: new Map<string, Group>(), failed: new Map<string, Group>(), commands: new Map<string, Group>(), callers: new Map<string, Group>(), errors: new Map<string, Group>(), failedCommands: new Map<string, Group>(), failedCallers: new Map<string, Group>() };
  const add = (set: Map<string, Group>, id: string, record: Told, index: number) => {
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
    const time = (part: number): Measure => ({ id: group.id, values: values((index) => partOf(group.times[index]!, part)), total: partOf(all, part), before: old ? undefined : partOf(group.timesBefore, part) });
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
