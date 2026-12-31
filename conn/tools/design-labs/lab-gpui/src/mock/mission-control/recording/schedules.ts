// The rows that the Schedules page opens with: how often something ran and failed, and what took longest. All of it comes
// from the runs themselves: each schedule's times, how long it takes and when it could not do its work.
import { ownerName } from "../processes/workload";
import type { Schedule } from "../schedules/fixture";
import { hash, HOURS, PERIODS, startOf, THIS_HOUR } from "./clock";
import { countedRow, of } from "./counted";
import type { Fleet } from "./fleet";
import { counting, highest, measuring, sum, type Measure } from "./history";
import { NOW } from "./outlook";
import { ownerShort } from "./processes";
import { listed, MORE_LINES, type Entry, type Pointed, type Track } from "./tracks";
import { count, percent, plural, seconds, smallShare, when } from "./words";

const HOUR = 3_600_000;
export interface Run {
  readonly back: number;
  readonly took: number;
  readonly failed: boolean;
}
/** Hours back between which every run of a schedule failed. */
const FAILURES: Readonly<Record<string, readonly (readonly [from: number, to: number])[]>> = {
  // The tile server answers 503 since late this morning, as it did for two hours while everything was released
  "atlas-production-sync-maps": [[3, 0], [77, 76], [470, 466]],
  "ledger-production-backup": [[131, 130]],
  "node-3-clean-caches": [[57, 57]],
  "relay-production-retry-deliveries": [[362, 361]],
};
const numberOf = (id: string) => [...id].reduce((all, letter) => (all * 31 + letter.charCodeAt(0)) % 9973, 7);

const seen = new Map<string, readonly Run[]>();
/** The runs of a schedule in the time that is known, the newest first. */
export function runsOf(schedule: Schedule): readonly Run[] {
  const known = seen.get(schedule.id);
  if (known) return known;
  const { id, first, every, calendar, takes, grows } = schedule;
  const seed = numberOf(id);
  const runs: Run[] = [];
  for (let time = first ?? -Infinity; time > THIS_HOUR - HOURS * HOUR; time -= every * 1000) {
    if (calendar.startsWith("Mon..Fri") && [0, 6].includes(new Date(time).getUTCDay())) continue;
    const back = Math.max(0, Math.ceil((THIS_HOUR - time) / HOUR));
    // On the day of the release the machines had more to do
    const busy = back > 70 && back < 92 ? 1.5 : 1;
    runs.push({
      back,
      took: Math.max(1, takes * busy * (1 - (grows * back) / HOURS) * (0.9 + 0.2 * hash(seed, runs.length, 98))),
      failed: !!FAILURES[id]?.some(([from, to]) => back <= from && back >= to),
    });
  }
  seen.set(id, runs);
  return runs;
}

export function scheduleRows({ history, period, scene }: Fleet, schedules: readonly Schedule[]): readonly Track[] {
  const { span } = PERIODS[period];
  const measure = measuring(period, history.hours);
  const counted = counting(measure);
  const own = schedules.map((schedule) => {
    const runs = runsOf(schedule).map((run) => (scene.calm && run.back < 60 ? { ...run, failed: false } : run));
    const longest = new Map<number, number>();
    for (const { back, took } of runs) longest.set(back, Math.max(longest.get(back) ?? 0, took));
    return { schedule, longest, all: counted(schedule.id, runs), failed: counted(schedule.id, runs.filter((run) => run.failed)), took: measure(schedule.id, (back) => longest.get(back), highest) };
  });
  const together = (id: string, which: (entry: (typeof own)[number]) => Measure) => ({
    id,
    values: history.starts.map((_, at) => (at < history.from ? undefined : sum(own.map((entry) => which(entry).values[at] ?? 0)))),
    total: sum(own.map((entry) => which(entry).total ?? 0)) ?? 0,
    before: history.hours < HOURS ? undefined : sum(own.map((entry) => which(entry).before ?? 0)),
  });
  const [all, failed] = [together("runs", (entry) => entry.all), together("failed", (entry) => entry.failed)];
  const named = ({ schedule }: (typeof own)[number]) => ({ key: `schedule:${schedule.id}`, name: schedule.name, note: ownerShort(schedule), ...(schedule.owner.type === "instance" && { fits: false }), to: { view: "schedules", item: schedule.id }, tip: `${schedule.name} of ${ownerName(schedule.owner)}` });

  const long = own.filter(({ took }) => took.total !== undefined).sort((a, b) => b.took.total! - a.took.total!);
  const first = (at?: number) => long.reduce<(typeof own)[number] | undefined>((best, entry) => ((of(entry.took, at) ?? -1) > (best ? (of(best.took, at) ?? -1) : -1) ? entry : best), undefined);
  const written = (value: number | undefined) => (value === undefined ? "–" : seconds(value));
  const top = first();
  /** When the longest of all was, and how near it came to being stopped. */
  const peak = top && [...top.longest].find(([, took]) => took === top.took.total)![0];
  const near = top ? top.took.total! / top.schedule.timeout : 0;
  const share = failed.total && all.total ? smallShare(failed.total / all.total) : undefined;
  const was = all.before && failed.before !== undefined ? smallShare(failed.before / all.before) : undefined;

  return [
    countedRow({
      id: "runs",
      label: "Runs",
      page: "Schedules",
      all,
      bad: failed,
      second: { words: () => "failed", none: "none failed" },
      words: (at) => {
        if (!of(all, at)) return { text: "None ran" };
        return { text: at !== undefined ? "" : share ? `${share} of them${was ? `, was ${was}` : ""}` : was && failed.before ? `Was ${was}` : "" };
      },
      sources: own.map((entry) => ({ ...named(entry), all: entry.all, bad: entry.failed })),
      wrong: "failed",
      each: "run",
      many: "schedules",
      summary: `${plural(all.total, "run")} of ${plural(own.filter((entry) => entry.all.total).length, "schedule")} in ${span}, ${count(failed.total)} of them failed.`,
    }),
    {
      id: "longest",
      label: "Longest run",
      page: top ? `${top.schedule.name} of ${ownerName(top.schedule.owner)}` : "Schedules",
      ...(top && { to: { view: "schedules", item: top.schedule.id } }),
      value: (at) => written(first(at) && of(first(at)!.took, at)),
      whose: (at) => first(at)?.schedule.name,
      words: (at) => {
        if (at !== undefined || peak === undefined) return { text: first(at) ? "" : "None ran" };
        const time = when(startOf(peak), NOW);
        return { text: `${time[0]!.toUpperCase()}${time.slice(1)}, ${percent(near)} of its limit`, ...(near > 0.8 && { tone: "warning" as const }) };
      },
      form: "columns",
      values: history.starts.map((_, at) => first(at) && of(first(at)!.took, at)),
      parts: long.map((entry) => ({ key: `schedule:${entry.schedule.id}`, name: entry.schedule.name, values: entry.took.values })),
      peak: seconds,
      entries: (at?: number, pointed?: Pointed) =>
        listed(
          long.map((entry) => ({ ...entry.took, entry })),
          MORE_LINES,
          pointed,
          ({ entry }): Entry => ({ ...named(entry), value: written(of(entry.took, at)), tip: `${named(entry).tip} is stopped after ${seconds(entry.schedule.timeout)}` }),
          (rest) => ({ value: `≤ ${written(highest(rest.flatMap(({ entry }) => of(entry.took, at) ?? [])))}` }),
          "schedules",
        ),
      summary: long.length ? `The longest runs in ${span}: ${long.slice(0, 3).map(({ schedule, took }) => `${schedule.name} of ${ownerName(schedule.owner)} ${seconds(took.total!)}`).join(", ")}.` : `Nothing ran in ${span}.`,
    },
  ];
}
