// The rows that the Operations page opens with: how many there were and which kinds failed, and how long they took. Both
// are counted from the operations of its list, and a name, a number or a moment of them narrows it.
import { isActive, isFailed, isTurn, type Operation } from "../operations/fixture";
import { PERIODS } from "./clock";
import { countedRow } from "./counted";
import { durationRow } from "./duration";
import type { Fleet } from "./fleet";
import type { History } from "./history";
import { NOW } from "./outlook";
import { rowsOn } from "./Rows";
import { partOf, summaryOf, type Known, type Summary } from "./summary";
import type { Entry, Track } from "./tracks";
import { plural, seconds } from "./words";

/** Seconds from when it was made until it ended, as Orbit's own figure has it: what it waited for its turn is in it. */
export const tookOf = ({ created, finished }: Operation, at: number) => ((finished ?? at) - created) / 1000;

/** Where it has little room, from two minutes on without seconds. */
export const about = (value: number) => seconds(value < 120 ? value : Math.round(value / 60) * 60);

/** What the list can be narrowed to from up here. */
export interface Choice {
  readonly kind?: string;
  readonly failed?: boolean;
  /** Only those that took at least so many seconds. */
  readonly slow?: number;
  /** The slowest first. */
  readonly slowest?: boolean;
}

/** An agent's turns are its task's work, and are in no row. */
export const operationSummary = (operations: readonly Operation[], history: History): Summary =>
  summaryOf(
    operations.filter((operation) => !isTurn(operation)).map((operation) => ({ at: operation.created, command: operation.kind, caller: operation.caller, status: isFailed(operation) ? "failed" : operation.status, ...(operation.finished !== undefined && { duration: tookOf(operation, 0) }) })),
    history,
  );

/** Fewer than these are chance. */
const SOME = 5;
/** Half of them take at least twice as long as half of them did, and it is worth a word. */
const isSlower = ({ usual, times, timesBefore }: Known) => times.flat().length >= SOME && timesBefore.length >= SOME && usual.total! >= 2 * usual.before! && usual.total! - usual.before! >= 30;

/** One that still runs far beyond what its kind takes. */
export interface Overdue {
  readonly operation: Operation;
  /** What half of its kind take at most, in seconds. */
  readonly usual: number;
}
/** What is usual is what was so for a month, whatever period the page has: a bad week does not make itself the rule. */
const RULE = 30 * 24 * 3_600_000;
/** Three times as long as usual, longer than the slowest of them, and by minutes: then something holds it up. */
export function overdueIn(operations: readonly Operation[]): readonly Overdue[] {
  return operations
    .filter((operation) => isActive(operation) && operation.started !== undefined && !isTurn(operation))
    .flatMap((operation): Overdue[] => {
      const times = operations.flatMap((other) => (other.kind === operation.kind && other.finished !== undefined && other.created >= NOW - RULE ? [tookOf(other, 0)] : []));
      if (times.length < SOME) return [];
      const [usual, slow, took] = [partOf(times, 0.5)!, partOf(times, 0.95)!, tookOf(operation, NOW)];
      return took >= 3 * usual && took > slow && took - usual >= 300 ? [{ operation, usual }] : [];
    })
    .sort((a, b) => tookOf(b.operation, NOW) / b.usual - tookOf(a.operation, NOW) / a.usual);
}

/** `is` says whether the list is narrowed to a choice, and `choose` narrows it, or lets go of it again. */
export function operationRows(fleet: Fleet, summary: Summary, is: (choice: Choice) => boolean, choose: (choice: Choice) => void, chosen?: number): readonly Track[] {
  const [track] = rowsOn(fleet, { view: "operations" }, ["operations"]);
  const { every, failed, commands, failedCommands } = summary;
  const { span } = PERIODS[fleet.period];
  const keyOf = ({ id }: Pick<Known, "id">) => `kind:${id}`;
  const pressed = (choice: Choice, what: string, shows = "these") => ({ run: () => choose(choice), pressed: is(choice), tip: is(choice) ? "Shows all again" : `${what}. Shows only ${shows}` });
  const badOf = (id: string) => failedCommands.find((group) => group.id === id);

  // Beside how many failed stands of which kinds they were. How long they took has a row of its own
  const kinds = countedRow({
    id: "operations",
    label: "Operations",
    page: "Operations",
    all: every.all,
    bad: failed.all,
    words: track!.words,
    sources: commands.map((group) => ({ key: keyOf(group), name: group.id, all: group.all, bad: badOf(group.id)?.all })),
    wrong: "failed",
    chosen,
    many: "kinds",
    summary: track!.summary,
  });
  const failedOnes: Choice = { failed: true };
  const slowest: Choice = { slow: every.slow.total ?? 0, slowest: true };
  const all = every.times.flat();
  const mean = all.reduce((sum, value) => sum + value, 0) / Math.max(1, all.length);
  /** Of those that take longer than they did the one with most. */
  const late = commands.filter(isSlower).sort((a, b) => b.usual.total! / b.usual.before! - a.usual.total! / a.usual.before!)[0];
  return [
    {
      ...track!,
      to: undefined,
      parts: kinds.parts,
      ...(failed.all.total && { press: { label: is(failedOnes) ? "Shows all again" : "Shows the failed ones in the list", run: () => choose(failedOnes), pressed: is(failedOnes) } }),
      entries: (at, pointed) =>
        kinds.entries!(at, pointed).map((entry): Entry => {
          const group = commands.find((other) => keyOf(other) === entry.key);
          if (!group) return entry;
          const wrong = badOf(group.id)?.all.total;
          return { ...entry, ...pressed({ kind: group.id, ...(wrong && { failed: true }) }, wrong ? `${wrong} of ${plural(group.all.total!, "operation")} failed` : plural(group.all.total!, "operation"), wrong ? "the failed ones" : undefined) };
        }),
    },
    durationRow({
      page: "Operations",
      every,
      groups: commands,
      keyOf,
      least: 1,
      say: seconds,
      scale: [
        { value: 60, words: "1m" },
        { value: 600, words: "10m" },
        { value: 3_600, words: "1h" },
      ],
      press: {
        // Who looks for an average finds it, and why it is not the number
        label: is(slowest) ? "Shows all again" : `Half of them took no longer. The average is ${seconds(mean)}, for a few long ones pull it up. Shows the slowest 5%`,
        run: () => choose(slowest),
        pressed: is(slowest),
      },
      entry: (group) =>
        pressed(
          { kind: group.id, slowest: true },
          `Half of ${plural(group.times.flat().length, "operation")} took no longer than ${seconds(group.usual.total!)}${group.usual.before === undefined ? "" : `, ${seconds(group.usual.before)} in the ${span} before`}; 5% took longer than ${seconds(group.slow.total!)}`,
        ),
      slower: isSlower,
      ...(late && { found: { text: `${late.id} ${about(late.usual.total!)}`, change: `was ${about(late.usual.before!)}`, tone: "warning" as const } }),
      what: "operations",
      many: "kinds",
      span,
      chosen,
    }),
  ];
}
