// Who ran what, and who waited. Jobs are taken in the order in which they came, each by the first runner that has its
// labels, is online and is free; GitHub's own machines take one at once. All the page says follows from this list.
import { hash } from "../recording/clock";
import { LOADED, MINUTE, MORE_RUNNERS, RUNNERS, SECOND, triggers, WORKFLOWS, type Asks, type Event, type Runner, type Workflow } from "./fixture";

export type Result = "success" | "failure";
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
  readonly result: Result;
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
export interface Schedule {
  readonly runners: readonly Runner[];
  readonly runs: readonly Run[];
  /** In the order in which they came. */
  readonly jobs: readonly Job[];
}

export const has = (runner: Runner, asks: Asks) => asks !== "github" && asks.every((label) => runner.labels.includes(label));
/** When it connects again, or `time` if it is connected then. */
export function onlineFrom({ away }: Runner, time: number) {
  const gone = away.find(([from, to = Infinity]) => from <= time && time < to);
  return gone ? (gone[1] ?? Infinity) : time;
}

function scheduleOf(runners: readonly Runner[], pace: number): Schedule {
  const free = new Map(runners.map(({ name }) => [name, 0]));
  let id = 88_410_000;
  const runs = triggers(pace).map(({ at, project, event, pullRequest, workflows, fails = [], slow = 1 }, index): Run => {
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
        const job = { id: (id += 3), run, workflow, asks, created, usual };
        if (asks === "github") {
          const started = created + (1 + Math.round(hash(index, place, 14) * 3)) * SECOND;
          jobs.push({ ...job, started, ended: started + takes, result: failed ? "failure" : "success" });
          continue;
        }
        const taken = runners
          .filter((runner) => has(runner, asks))
          .map((runner, at) => ({ runner, started: onlineFrom(runner, Math.max(created + 2 * SECOND, free.get(runner.name)! + 3 * SECOND)), turn: hash(id, at) / (1 + 0.7 * at) }))
          // Of those that are free GitHub takes any, the first ones a little more often
          .sort((a, b) => a.started - b.started || b.turn - a.turn)[0];
        if (!taken || taken.started === Infinity) {
          jobs.push({ ...job, result: "success" });
          continue;
        }
        const { runner, started } = taken;
        // A runner that goes takes its job with it
        const gone = runner.away.find(([from]) => from > started && from < started + takes * (runner.pace ?? 1))?.[0];
        const ended = gone ?? started + takes * (runner.pace ?? 1);
        free.set(runner.name, ended);
        jobs.push({ ...job, runner: runner.name, started, ended, result: failed || gone ? "failure" : "success" });
      }
    return run;
  });
  return { runners, runs, jobs: runs.flatMap(({ jobs }) => jobs).sort((a, b) => a.created - b.created) };
}

const FLEETS = {
  usual: { runners: RUNNERS, pace: 1 },
  large: { runners: [...RUNNERS, ...MORE_RUNNERS], pace: 2.6 },
  none: { runners: [], pace: 1 },
} as const satisfies Record<string, { runners: readonly Runner[]; pace: number }>;
const made = new Map<keyof typeof FLEETS, Schedule>();
/** The same on every load, and only made once. */
export function schedule(fleet: keyof typeof FLEETS) {
  const known = made.get(fleet) ?? scheduleOf(FLEETS[fleet].runners, FLEETS[fleet].pace);
  made.set(fleet, known);
  return known;
}

/* What the page can be asked to show, as a moment of the same week: see `useKnown`. */
export const MOMENTS = {
  night: LOADED - (9 * 60 + 41) * MINUTE,
  morning: LOADED - (6 * 60 + 38) * MINUTE,
} as const;
export const workflowById = (id: string) => WORKFLOWS.find((workflow) => workflow.id === id);
