// What the schedule comes to at a moment: who runs what, what waits and why, how a workflow did.
import { FEW_DAYS, MINUTE, WORKFLOWS, type Runner, type System, type Workflow } from "./fixture";
import { has, onlineFrom, systemOf, type Job, type Run, type Schedule } from "./schedule";

/** What is known: the jobs from `since` on, as they were at `known`. On the page it is `now`. */
export interface Known {
  readonly schedule: Schedule;
  readonly now: number;
  readonly known: number;
  readonly since: number;
}

export const SYSTEMS: readonly System[] = ["macOS", "Linux"];
/** A runner that was not seen for so long is no trouble of today: what is left of it is its name at GitHub. */
export const isForgotten = (runner: Runner, at: number) => {
  const gone = runner.away.at(-1);
  return !!gone && gone[1] === undefined && at - gone[0] > FEW_DAYS;
};
export const isOnline = (runner: Runner, at: number) => onlineFrom(runner, at) === at;
/** Since when it is offline. */
export const goneSince = (runner: Runner, at: number) => runner.away.find(([from, to = Infinity]) => from <= at && at < to)?.[0];
/** Those that are there, or should be. */
export const ownRunners = ({ schedule, known }: Known) => schedule.runners.filter((runner) => !isForgotten(runner, known));

export const isRunning = ({ started = Infinity, ended = Infinity }: Job, at: number) => started <= at && at < ended;
export const hasFailed = ({ fails, ended = Infinity }: Job, at: number) => fails && ended <= at;
export const isWaiting = ({ created, started = Infinity }: Job, at: number) => created <= at && at < started;
export const waitOf = ({ created, started = Infinity }: Job, at: number) => Math.min(started, at) - created;
/** Longer than this over what is usual, and a job that runs is slow. */
export const isSlow = ({ started, usual }: Job, at: number) => started !== undefined && at - started > usual * 1.3 && at - started - usual > 2 * MINUTE;

/** A job that has no runner yet, and what it waits for: one that is offline, or its turn, which comes in about so long. */
export interface Waiting {
  readonly job: Job;
  /** The runners that could take it, where none of them is online. */
  readonly missing?: readonly Runner[];
  readonly turn?: number;
}
/** All that wait, those that nobody can take first, then the longest; and how long a new job would. Each job is taken to
 *  last as long as it usually does, and one that is over that may end any moment. */
export function queueOf({ schedule, known }: Known) {
  const waiting = schedule.jobs.filter((job) => job.asks !== "github" && isWaiting(job, known));
  const found: Waiting[] = [];
  const next: Partial<Record<System, number>> = {};
  for (const system of SYSTEMS) {
    const online = schedule.runners.filter((runner) => runner.system === system && isOnline(runner, known));
    const free = online.map((runner) => {
      const job = schedule.jobs.find((entry) => entry.runner === runner.name && isRunning(entry, known));
      return { runner, from: job ? Math.max(known, job.started! + job.usual) : known };
    });
    for (const job of waiting.filter((entry) => systemOf(entry.asks) === system)) {
      const able = free.filter(({ runner }) => has(runner, job.asks)).sort((a, b) => a.from - b.from)[0];
      if (!able) found.push({ job, missing: schedule.runners.filter((runner) => has(runner, job.asks) && !isForgotten(runner, known)) });
      else {
        found.push({ job, turn: able.from - known });
        able.from += job.usual;
      }
    }
    if (free.length) next[system] = Math.min(...free.map(({ from }) => from)) - known;
  }
  return { waiting: found.sort((a, b) => Number(!!b.missing) - Number(!!a.missing) || a.job.created - b.job.created), next };
}

export const median = (values: readonly number[]) => {
  const sorted = [...values].sort((a, b) => a - b);
  return sorted.length ? (sorted[Math.floor((sorted.length - 1) / 2)]! + sorted[Math.ceil((sorted.length - 1) / 2)]!) / 2 : undefined;
};
/** How long jobs took against what each of them takes as a rule: 1.2 is a fifth longer. None before there are three. */
export function paceOf(jobs: readonly Job[], at: number) {
  const well = jobs.filter(({ fails, ended = Infinity }) => !fails && ended <= at);
  return well.length < 3 ? undefined : median(well.map(({ started, ended, usual }) => (ended! - started!) / usual));
}

/** One time that a workflow ran: from when its first job started until the last one ended. */
export interface Pass {
  readonly run: Run;
  readonly jobs: readonly Job[];
  readonly started?: number;
  readonly ended?: number;
  readonly failed: number;
}
export function passOf(run: Run, jobs: readonly Job[], at: number): Pass {
  const started = Math.min(...jobs.map((job) => job.started ?? Infinity));
  const over = jobs.every((job) => (job.ended ?? Infinity) <= at);
  return { run, jobs, ...(started <= at && { started }), ...(over && { ended: Math.max(...jobs.map((job) => job.ended!)) }), failed: jobs.filter((job) => hasFailed(job, at)).length };
}
export const tookOf = ({ started, ended }: Pick<Pass, "started" | "ended">, at: number) => (started === undefined ? undefined : (ended ?? at) - started);

/** How a workflow did in its latest runs, the newest last. */
export interface WorkflowRecord {
  readonly workflow: Workflow;
  readonly passes: readonly Pass[];
  /** The middle of what those took that went well. None before there are three. */
  readonly usual?: number;
  readonly failed: number;
  readonly over: number;
  /** How many of the newest ones failed, one after another. */
  readonly streak: number;
}
export const LATEST = 30;
const FEW = 3;
/** From here on it is the workflow that fails, not one change. */
const IN_A_ROW = 3;
export const keepsFailing = ({ streak }: WorkflowRecord) => streak >= IN_A_ROW;
export function recordOf(workflow: Workflow, { schedule, known, since }: Known): WorkflowRecord {
  const passes = schedule.runs
    .filter((run) => run.at >= since && run.at <= known)
    .flatMap((run) => {
      const jobs = run.jobs.filter((job) => job.workflow.id === workflow.id && job.created <= known);
      return jobs.length ? [passOf(run, jobs, known)] : [];
    })
    .slice(-LATEST);
  const over = passes.filter(({ ended }) => ended !== undefined);
  const well = over.filter(({ failed }) => !failed).map((pass) => tookOf(pass, known)!);
  const usual = well.length >= FEW ? median(well) : undefined;
  const lastWell = over.findLastIndex(({ failed }) => !failed);
  return { workflow, passes, ...(usual !== undefined && { usual }), failed: over.filter(({ failed }) => failed).length, over: over.length, streak: over.length - 1 - lastWell };
}
/** What keeps failing first, then what ran last. */
export const recordsOf = (known: Known) =>
  WORKFLOWS.map((workflow) => recordOf(workflow, known))
    .filter(({ passes }) => passes.length)
    .sort((a, b) => Number(keepsFailing(b)) - Number(keepsFailing(a)) || b.passes.at(-1)!.run.at - a.passes.at(-1)!.run.at);
