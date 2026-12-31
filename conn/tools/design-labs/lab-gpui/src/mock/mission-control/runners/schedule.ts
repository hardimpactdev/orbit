// Who ran what, and who waited. Jobs are taken in the order in which they came, each by the first runner that has its
// labels, is online and is free; GitHub's own machines take one at once. All the page says follows from this list: the
// jobs of the last days one by one, and those before them counted by the hour.
import { hash, HOURS, THIS_HOUR } from "../recording/clock";
import { DAY, HOUR, MORE_RUNNERS, RUNNERS, SECOND, triggers, type Asks, type Event, type Runner, type Story, type System, type Workflow } from "./fixture";

export interface Job {
  readonly id: number;
  readonly run: Run;
  readonly workflow: Workflow;
  readonly asks: Asks;
  /** The runner that took it, or none while it waits; nothing for one of GitHub's machines. */
  readonly runner?: string;
  readonly created: number;
  /** None while no online runner has its labels. */
  readonly started?: number;
  readonly ended?: number;
  readonly fails: boolean;
  /** How long it takes as a rule, in milliseconds. */
  readonly usual: number;
}
/** What a push, the merge queue or the clock made run: all jobs of all its workflows. */
export interface Run {
  readonly id: string;
  readonly project: string;
  readonly event: Event;
  readonly pullRequest?: number;
  readonly commit: string;
  readonly at: number;
  readonly jobs: readonly Job[];
}
/** What an hour came to, for each hour back from this one. */
export interface Hours {
  readonly jobs: Float64Array;
  readonly failed: Float64Array;
  /** How long they ran in it, in milliseconds. */
  readonly ran: Float64Array;
}
const noHours = (): Hours => ({ jobs: new Float64Array(HOURS), failed: new Float64Array(HOURS), ran: new Float64Array(HOURS) });
export interface Schedule {
  readonly runners: readonly Runner[];
  readonly runs: readonly Run[];
  /** Those of the last days, in the order in which they came. */
  readonly jobs: readonly Job[];
  /** All that began before the last hours, by `whoOf` and workflow. */
  readonly hours: ReadonlyMap<string, ReadonlyMap<string, Hours>>;
  /** The longest that a job which came in an hour had to wait for a runner of this system. */
  readonly waits: Readonly<Record<System, Float64Array>>;
}

export const GITHUB = "GitHub";
export const whoOf = ({ runner = GITHUB }: Job) => runner;
export const hourOf = (time: number) => Math.max(0, Math.ceil((THIS_HOUR - time) / HOUR));
/** Which runners a job is for. */
export const systemOf = (asks: Asks): System | undefined => (asks === "github" ? undefined : asks.includes("macos") ? "macOS" : "Linux");
export const has = (runner: Runner, asks: Asks) => asks !== "github" && asks.every((label) => runner.labels.includes(label));
/** When it connects again, or `time` if it is connected then. */
export function onlineFrom({ away }: Runner, time: number) {
  const gone = away.find(([from, to = Infinity]) => from <= time && time < to);
  return gone ? (gone[1] ?? Infinity) : time;
}

/** So long the Hub keeps single jobs here. Those before are only counted. */
const KEPT = 10 * DAY;
/** What began in these last hours is counted when it is asked for: it may still run. */
export const LIVE = 3;

/** Adds a job to what the hours came to, as it is at `at`. */
export function countIn(hours: Hours, { started = Infinity, ended = Infinity, fails }: Job, at: number, oldest = HOURS - 1) {
  if (started > at) return;
  const [first, last] = [hourOf(started), hourOf(Math.min(ended, at))];
  if (first <= oldest) {
    hours.jobs[first]! += 1;
    if (fails && ended <= at) hours.failed[first]! += 1;
  }
  for (let hour = Math.min(first, oldest); hour >= last; hour--) {
    const end = hour ? THIS_HOUR - (hour - 1) * HOUR : Infinity;
    hours.ran[hour]! += Math.max(0, Math.min(ended, at, end) - Math.max(started, THIS_HOUR - hour * HOUR));
  }
}

function scheduleOf(runners: readonly Runner[], story: Story): Schedule {
  const free = new Map(runners.map(({ name }) => [name, 0]));
  const hours = new Map<string, Map<string, Hours>>();
  const waits = { macOS: new Float64Array(HOURS), Linux: new Float64Array(HOURS) };
  const runs: Run[] = [];
  let id = 88_410_000;
  for (const [index, { at, project, event, pullRequest, workflows, fails = [], slow = 1 }] of triggers(story).entries()) {
    const jobs: Job[] = [];
    const run: Run = { id: String(9_120_000 + index * 7), project, event, ...(pullRequest && { pullRequest }), commit: Math.floor(hash(index, 11) * 16 ** 7).toString(16).padStart(7, "0"), at, jobs };
    for (const workflow of workflows)
      for (const [place, [wants, seconds]] of workflow.jobs.entries()) {
        // Without a runner of our own everything is written for GitHub's machines
        const asks = runners.length ? wants : "github";
        const created = at + Math.round(hash(index, place, 12) * 3) * SECOND;
        const usual = seconds * SECOND;
        const failed = fails.includes(`${workflow.id}:${place}`);
        const takes = usual * slow * (0.86 + 0.3 * hash(index, place, 13)) * (failed ? 0.7 : 1);
        const job = { id: (id += 3), run, workflow, asks, created, usual, fails: failed };
        if (asks === "github") {
          const started = created + (1 + Math.round(hash(index, place, 14) * 3)) * SECOND;
          jobs.push({ ...job, started, ended: started + takes });
          continue;
        }
        const taken = runners
          .filter((runner) => has(runner, asks))
          .map((runner, at) => ({ runner, started: onlineFrom(runner, Math.max(created + 2 * SECOND, free.get(runner.name)! + 3 * SECOND)), turn: hash(id, at) / (1 + 0.7 * at) }))
          // Of those that are free GitHub takes any, the first ones a little more often
          .sort((a, b) => a.started - b.started || b.turn - a.turn)[0];
        const hour = hourOf(created);
        if (!taken || taken.started === Infinity) {
          jobs.push(job);
          continue;
        }
        const { runner, started } = taken;
        if (hour < HOURS) waits[systemOf(asks)!][hour] = Math.max(waits[systemOf(asks)!][hour]!, started - created);
        // A runner that goes takes its job with it
        const gone = runner.away.find(([from]) => from > started && from < started + takes * (runner.pace ?? 1))?.[0];
        const ended = gone ?? started + takes * (runner.pace ?? 1);
        free.set(runner.name, ended);
        jobs.push({ ...job, runner: runner.name, started, ended, fails: failed || !!gone });
      }
    for (const job of jobs) {
      if (hourOf(job.started ?? job.created) < LIVE || job.started === undefined || hourOf(job.started) >= HOURS) continue;
      const own = hours.get(whoOf(job)) ?? hours.set(whoOf(job), new Map()).get(whoOf(job))!;
      countIn(own.get(job.workflow.id) ?? own.set(job.workflow.id, noHours()).get(job.workflow.id)!, job, Infinity);
    }
    if (at > THIS_HOUR - KEPT) runs.push(run);
  }
  return { runners, runs, jobs: runs.flatMap(({ jobs }) => jobs).sort((a, b) => a.created - b.created), hours, waits };
}

const back = (runner: Runner): Runner => ({ ...runner, away: runner.away.filter(([, to]) => to !== undefined) });
/** All that are there, as if none had gone today. */
const WELL = RUNNERS.map((runner) => (runner.nodeId ? back(runner) : runner));
const FLEETS = {
  usual: { runners: RUNNERS, story: {} },
  calm: { runners: WELL, story: { calm: true } },
  idle: { runners: WELL, story: { calm: true, lull: true } },
  large: { runners: [...RUNNERS, ...MORE_RUNNERS], story: { pace: 2.6 } },
  none: { runners: [], story: {} },
  fresh: { runners: [], story: { calm: true } },
} as const satisfies Record<string, { runners: readonly Runner[]; story: Story }>;
export type FleetName = keyof typeof FLEETS;
const made = new Map<FleetName, Schedule>();
/** The same on every load, and only made once. */
export function schedule(fleet: FleetName) {
  const known = made.get(fleet) ?? scheduleOf(FLEETS[fleet].runners, FLEETS[fleet].story);
  made.set(fleet, known);
  return known;
}
