// The rows that the Runners page opens with: how many jobs ran and which workflows failed, and how long a job had to wait
// for a machine. On a runner's own page how much of its time it was in use, and its jobs. All of it is counted from who
// ran what, so that a number up here is what the runners in the list come to.
import { HOUR, WORKFLOWS, type Runner, type System, type Workflow } from "../runners/fixture";
import { isWaiting, SYSTEMS, waitOf, type Known } from "../runners/reading";
import { countIn, GITHUB, hourOf, LIVE, systemOf, whoOf, type Hours, type Job } from "../runners/schedule";
import { about } from "../runners/words";
import { HOURS, PERIODS, THIS_HOUR } from "./clock";
import { countedRow, of, type Source } from "./counted";
import { highest, measuring, sum, type History, type Measure } from "./history";
import { wholes } from "./parts";
import { listed, MORE_LINES, type Entry, type Pointed, type Track } from "./tracks";
import { count, longDay, percent, plural, smallShare, start } from "./words";

const none = () => ({ jobs: new Float64Array(HOURS), failed: new Float64Array(HOURS), ran: new Float64Array(HOURS) });

/** What each runner and GitHub did, by workflow and by the hour, as it is known now. */
export type Tally = ReadonlyMap<string, ReadonlyMap<string, Hours>>;
export function tallyOf({ schedule, known }: Known): Tally {
  const tally = new Map([...schedule.hours].map(([who, own]) => [who, new Map([...own].map(([id, { jobs, failed, ran }]) => [id, { jobs: jobs.slice(), failed: failed.slice(), ran: ran.slice() }]))]));
  for (const job of schedule.jobs) {
    if (job.started === undefined || job.started > known) continue;
    // What began before and still ran in these hours is counted already, but for how long only until now
    if (hourOf(job.started) >= LIVE) continue;
    const own = tally.get(whoOf(job)) ?? tally.set(whoOf(job), new Map()).get(whoOf(job))!;
    countIn(own.get(job.workflow.id) ?? own.set(job.workflow.id, none()).get(job.workflow.id)!, job, known);
  }
  return tally;
}

/** What the list says of a runner in the period. */
export interface Did {
  readonly jobs: Measure;
  readonly failed: Measure;
  /** The share of the time it was online in which it ran something. Nothing where it was not online at all. */
  readonly used: Measure;
}
const adding = (all: readonly Float64Array[]) => (back: number) => all.reduce((total, hours) => total + hours[back]!, 0);
/** How long it was online in an hour, until now. */
function onlineIn({ away }: Runner, back: number, known: number) {
  const [from, to] = [THIS_HOUR - back * HOUR, Math.min(known, back ? THIS_HOUR - (back - 1) * HOUR : Infinity)];
  return Math.max(0, away.reduce((time, [gone, again = Infinity]) => time - Math.max(0, Math.min(again, to) - Math.max(gone, from)), to - from));
}
export function didOf(runner: Runner, tally: Tally, { known }: Known, history: History): Did {
  const own = [...(tally.get(runner.name)?.values() ?? [])];
  const measure = measuring(history.period, history.hours);
  const [ran, online] = [measure("ran", adding(own.map((hours) => hours.ran)), sum), measure("online", (back) => onlineIn(runner, back, known), sum)];
  const share = (part: number | undefined, whole: number | undefined) => (part === undefined || !whole || whole < HOUR / 60 ? undefined : Math.min(1, part / whole));
  return {
    jobs: measure("jobs", adding(own.map((hours) => hours.jobs)), sum),
    failed: measure("failed", adding(own.map((hours) => hours.failed)), sum),
    used: { id: "used", values: ran.values.map((value, at) => share(value, online.values[at])), total: share(ran.total, online.total), before: share(ran.before, online.before) },
  };
}

/** How many jobs GitHub's own machines ran. */
export const hostedOf = (tally: Tally, { period, hours }: History) => measuring(period, hours)("hosted", adding([...(tally.get(GITHUB)?.values() ?? [])].map((own) => own.jobs)), sum).total ?? 0;

/** The jobs of these, by workflow. */
function jobsRow({ history, all, own, words, summary }: { history: History; all: readonly (readonly [id: string, hours: Hours])[]; own: Track["parts"]; words: (share: string | undefined, was: string | undefined) => string; summary: (jobs: number, failed: number) => string }): Track {
  const measure = measuring(history.period, history.hours);
  const jobs = measure("jobs", adding(all.map(([, hours]) => hours.jobs)), sum);
  const failed = measure("failed", adding(all.map(([, hours]) => hours.failed)), sum);
  const part = (wrong: number | undefined, whole: number | undefined) => (wrong !== undefined && whole ? smallShare(wrong / whole) : undefined);
  const row = countedRow({
    id: "jobs",
    label: "Jobs",
    page: "Runners",
    all: jobs,
    bad: failed,
    second: { words: () => "failed", none: "none failed" },
    words: (at) => ({ text: !of(jobs, at) ? "None ran" : at === undefined ? words(failed.total ? part(failed.total, jobs.total) : undefined, part(failed.before, jobs.before)) : "" }),
    sources: WORKFLOWS.flatMap((workflow): Source[] => {
      const hours = all.filter(([id]) => id === workflow.id).map(([, entry]) => entry);
      if (!hours.length) return [];
      return [{ ...named(workflow), all: measure(workflow.id, adding(hours.map((entry) => entry.jobs)), sum), bad: measure(workflow.id, adding(hours.map((entry) => entry.failed)), sum) }];
    }),
    wrong: "failed",
    each: "job",
    many: "workflows",
    summary: summary(jobs.total ?? 0, failed.total ?? 0),
  });
  return { ...row, parts: [...row.parts, ...own] };
}
const named = (workflow: Workflow) => ({ key: `workflow:${workflow.id}`, name: workflow.name, note: workflow.project, to: { view: "runners", item: workflow.id }, tip: `${workflow.name} of ${workflow.project}` });

const FOR = { macOS: "for a Mac", Linux: "for a Linux runner" } as const satisfies Record<System, string>;

/** `narrow` shows only the runners of a system in the list, or all again. */
export function runnerRows(known: Known, tally: Tally, history: History, chosen: string, narrow: (system: System) => void): readonly Track[] {
  const { schedule } = known;
  const { span } = PERIODS[history.period];
  const measure = measuring(history.period, history.hours);
  const systems = SYSTEMS.filter((system) => schedule.runners.some((runner) => runner.system === system));
  const late = schedule.jobs.filter((job) => job.created <= known.known && hourOf(job.created) < LIVE);
  const longest = (jobs: readonly Job[], hour: number) => highest(jobs.filter((job) => hourOf(job.created) === hour).map((job) => waitOf(job, known.known))) ?? 0;
  const waits = systems
    .map((system) => {
      const own = late.filter((job) => systemOf(job.asks) === system);
      const now = Array.from({ length: LIVE }, (_, hour) => longest(own, hour));
      return { system, ...measure(system, (back) => (back < LIVE ? now[back] : schedule.waits[system][back]), highest) };
    })
    .sort((a, b) => (b.total ?? 0) - (a.total ?? 0));
  const most = (at?: number) => waits.reduce<(typeof waits)[number] | undefined>((best, entry) => ((of(entry, at) ?? -1) > (best ? (of(best, at) ?? -1) : -1) ? entry : best), undefined);
  /** Seconds are no wait: that is how long GitHub takes to hand a job over. */
  const said = (time: number | undefined) => (time === undefined ? "–" : time < HOUR / 60 ? "None" : about(time));
  const still = schedule.jobs.some((job) => job.asks !== "github" && isWaiting(job, known.known) && waitOf(job, known.known) === most()?.total);
  return [
    jobsRow({
      history,
      all: [...tally.values()].flatMap((own) => [...own]),
      own: [...tally].filter(([who]) => who !== GITHUB).map(([who, own]) => ({ key: `runner:${who}`, name: who, values: measure(who, adding([...own.values()].map((hours) => hours.jobs)), sum).values })),
      words: (share, was) => (share ? `${share} of them${was ? `, was ${was}` : ""}` : was ? `Was ${was}` : ""),
      summary: (jobs, failed) => `${plural(jobs, "job")} in ${span}, ${count(failed)} of them failed.`,
    }),
    ...(systems.length
      ? [
          {
            id: "wait",
            label: "Longest wait",
            page: "Runners",
            value: (at) => said(most(at) && of(most(at)!, at)),
            whose: (at) => ((of(most(at)!, at) ?? 0) < HOUR / 60 ? undefined : FOR[most(at)!.system]),
            words: (at) => ({ text: at !== undefined ? "" : still ? "Still waiting" : (most()?.total ?? 0) < HOUR / 60 ? "Every job started at once" : "Most jobs start at once" }),
            form: "columns",
            values: history.starts.map((_, at) => (at < history.from ? undefined : of(most(at)!, at))),
            // Half an hour at least, so that a few minutes do not look like much
            least: HOUR / 2,
            parts: waits.map(({ system, values }) => ({ key: `system:${system}`, name: start(FOR[system]), values })),
            peak: said,
            entries: (at?: number, pointed?: Pointed) =>
              listed(waits, MORE_LINES, pointed, ({ system, ...own }): Entry => ({ key: `system:${system}`, name: start(FOR[system]), value: said(of(own, at)), run: () => narrow(system), pressed: chosen === system, tip: chosen === system ? "Shows all again" : "Shows only these runners" }), () => ({ value: "" }), "systems"),
            summary: `The longest that a job waited for a machine in ${span}: ${waits.map((own) => `${FOR[own.system]} ${said(own.total)}`).join(", ")}.`,
          } satisfies Track,
        ]
      : []),
  ];
}

/** A runner's own rows: a column for each of its last thirty days. */
export function rowsOfRunner(runner: Runner, known: Known, tally: Tally, history: History): readonly Track[] {
  const own = [...(tally.get(runner.name) ?? [])];
  const { used } = didOf(runner, tally, known, history);
  const { span } = PERIODS[history.period];
  const measure = measuring(history.period, history.hours);
  const times = own.map(([id, hours]) => ({ workflow: WORKFLOWS.find((workflow) => workflow.id === id)!, ...measure(id, adding([hours.ran]), sum) })).sort((a, b) => (b.total ?? 0) - (a.total ?? 0));
  const share = (value: number | undefined) => (value === undefined ? "–" : percent(value));
  /** What each workflow took of it: together they are the number. */
  const parts = (at?: number) => {
    const all = of(used, at);
    const whole = times.reduce((total, time) => total + (of(time, at) ?? 0), 0);
    return wholes(times.map((time) => (all && whole ? (all * (of(time, at) ?? 0)) / whole : 0)), all ?? 0);
  };
  const most = used.values.reduce<number>((best, value, at) => ((value ?? 0) > (used.values[best] ?? 0) ? at : best), 0);
  return [
    {
      id: "used",
      label: "In use",
      page: "Runners",
      value: (at) => share(of(used, at)),
      whose: (at) => (at === undefined ? `of the last ${span}` : "of the day"),
      words: (at) => ({ text: at !== undefined ? (of(used, at) === undefined ? "Offline" : "") : used.values[most] ? `Most ${most === used.values.length - 1 ? "today" : `on ${longDay(history.starts[most]!)}`}` : "" }),
      form: "columns",
      values: used.values,
      top: 1,
      parts: times.map(({ workflow, values }, index) => ({ key: `workflow:${workflow.id}`, name: workflow.name, values: values.map((_, at) => parts(at)[index]! / 100) })),
      peak: percent,
      entries: (at?: number, pointed?: Pointed) => {
        const written = parts(at);
        return listed(
          times,
          MORE_LINES,
          pointed,
          ({ workflow }): Entry => ({ ...named(workflow), value: `${written[times.findIndex((time) => time.workflow === workflow)]}%` }),
          (rest) => ({ value: `${rest.reduce((total, time) => total + written[times.indexOf(time)]!, 0)}%` }),
          "workflows",
        );
      },
      summary: `${runner.name} was in use for ${share(used.total)} of the time it was online in ${span}. ${times.slice(0, 3).map(({ workflow }, index) => `${workflow.name} ${parts()[index]}%`).join(", ")}.`,
    },
    jobsRow({ history, all: own, own: [], words: (part) => (part ? `${part} of them` : ""), summary: (jobs, failed) => `${plural(jobs, "job")} on ${runner.name} in ${span}, ${count(failed)} of them failed.` }),
  ];
}
