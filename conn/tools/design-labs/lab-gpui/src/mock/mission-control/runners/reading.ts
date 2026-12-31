// What the schedule comes to at a moment and over a time: who runs what, what waits and why, how busy a runner was,
// how a workflow did. The same functions answer for now and for any moment that is pointed at.
import { DAY, HOUR, MINUTE, WORKFLOWS, type Asks, type Runner, type System, type Workflow } from "./fixture";
import { has, onlineFrom, type Job, type Run, type Schedule } from "./schedule";

/** What is known: the jobs from `since` on, as they were at `known`. On the page it is `now`. */
export interface Known {
  readonly schedule: Schedule;
  readonly now: number;
  readonly known: number;
  readonly since: number;
}

export const SYSTEMS: readonly System[] = ["macOS", "Linux"];
/** Which runners a job is for. */
export const poolOf = (asks: Asks): System | "github" => (asks === "github" ? "github" : asks.includes("macos") ? "macOS" : "Linux");
/** A runner that was not seen for so long is no trouble of today: what is left of it is its name at GitHub. */
const FORGOTTEN = 7 * DAY;
export const isForgotten = (runner: Runner, at: number) => {
  const gone = runner.away.at(-1);
  return !!gone && gone[1] === undefined && at - gone[0] > FORGOTTEN;
};
export const isOnline = (runner: Runner, at: number) => onlineFrom(runner, at) === at;
/** The times that it was connected, between two moments. */
export function onlineTimes(runner: Runner, from: number, to: number): readonly (readonly [from: number, to: number])[] {
  const turns = [from, ...runner.away.flatMap(([gone, back = Infinity]) => [gone, back]), to].filter((time) => time >= from && time <= to);
  return turns.slice(1).flatMap((end, index) => (end > turns[index]! && isOnline(runner, turns[index]!) ? [[turns[index]!, end] as const] : []));
}
/** Since when it is offline. */
export const goneSince = (runner: Runner, at: number) => runner.away.find(([from, to = Infinity]) => from <= at && at < to)?.[0];

export const isRunning = ({ started = Infinity, ended = Infinity }: Job, at: number) => started <= at && at < ended;
export const hasFailed = ({ result, ended = Infinity }: Job, at: number) => result === "failure" && ended <= at;
export const isWaiting = ({ created, started = Infinity }: Job, at: number) => created <= at && at < started;
/** Under this a job was taken at once. */
const AT_ONCE = 15_000;
export const waitOf = ({ created, started }: Job, at: number) => Math.min(started ?? Infinity, at) - created;
export const waited = (job: Job, at: number) => waitOf(job, at) > AT_ONCE;
/** Longer than this over what is usual, and a job that runs is slow. */
export const isSlow = ({ started, usual }: Job, at: number) => started !== undefined && at - started > usual * 1.3 && at - started - usual > 2 * MINUTE;

/** The share of the time it was connected that a runner worked. None where it was not connected at all. */
export function busyShare(runner: Runner, jobs: readonly Job[], from: number, to: number) {
  const away = runner.away.reduce((sum, [start, end = Infinity]) => sum + Math.max(0, Math.min(end, to) - Math.max(start, from)), 0);
  const there = to - from - away;
  if (there < MINUTE) return undefined;
  const worked = jobs.reduce((sum, { started = Infinity, ended = Infinity }) => sum + Math.max(0, Math.min(ended, to) - Math.max(started, from)), 0);
  return Math.min(1, worked / there);
}
/** How long none of these runners was free: every one that was connected worked. */
export function allBusy(runners: readonly Runner[], jobs: readonly Job[], from: number, to: number) {
  const STEP = MINUTE / 2;
  const own = new Map(runners.map(({ name }) => [name, jobs.filter((job) => job.runner === name && (job.ended ?? Infinity) > from && (job.started ?? Infinity) < to)]));
  let time = 0;
  for (let at = from + STEP / 2; at < to; at += STEP) {
    const online = runners.filter((runner) => isOnline(runner, at));
    if (online.length && online.every(({ name }) => own.get(name)!.some((job) => isRunning(job, at)))) time += STEP;
  }
  return time;
}

/** Why a job waits: for one of the runners that are busy, or for a label that nothing online has. */
export function reasonOf(job: Job, runners: readonly Runner[], at: number) {
  const able = runners.filter((runner) => has(runner, job.asks));
  const online = able.filter((runner) => isOnline(runner, at));
  return { able, online, blocked: !online.length };
}
/** When each runner is through with what it runs, by what is usual. One that is over that already may end any moment. */
const freeAt = (runner: Runner, jobs: readonly Job[], at: number) => {
  const job = jobs.find((entry) => entry.runner === runner.name && isRunning(entry, at));
  return job ? Math.max(at, job.started! + job.usual) : at;
};
/** How long a job that comes now would wait: after all that wait already, each as long as it usually takes. */
export function nextStart(runners: readonly Runner[], jobs: readonly Job[], system: System, at: number) {
  const online = runners.filter((runner) => runner.system === system && isOnline(runner, at));
  if (!online.length) return undefined;
  const free = online.map((runner) => ({ runner, from: freeAt(runner, jobs, at) }));
  const first = () => free.sort((a, b) => a.from - b.from)[0]!;
  for (const job of jobs.filter((entry) => poolOf(entry.asks) === system && isWaiting(entry, at) && online.some((runner) => has(runner, entry.asks)))) first().from += job.usual;
  return first().from - at;
}

/** Bars that lie over each other take a line each, the lowest that is free: as high as there were at once. */
export function stacked(jobs: readonly Job[], span: (job: Job) => readonly [number, number]) {
  const rows: number[] = [];
  return new Map(
    [...jobs]
      .sort((a, b) => span(a)[0] - span(b)[0])
      .map((job) => {
        const [from, to] = span(job);
        const free = rows.findIndex((end) => end <= from);
        const row = free < 0 ? rows.length : free;
        rows[row] = to;
        return [job, row] as const;
      }),
  );
}

export const median = (values: readonly number[]) => {
  const sorted = [...values].sort((a, b) => a - b);
  return sorted.length ? (sorted[Math.floor((sorted.length - 1) / 2)]! + sorted[Math.ceil((sorted.length - 1) / 2)]!) / 2 : undefined;
};

/** How long jobs took against what each of them takes as a rule: 1.2 is a fifth longer. None before there are three. */
export function paceOf(jobs: readonly Job[], at: number) {
  const well = jobs.filter(({ result, ended = Infinity }) => result === "success" && ended <= at);
  return well.length < 3 ? undefined : median(well.map(({ started, ended, usual }) => (ended! - started!) / usual));
}

/** One time that a workflow ran: from when its first job started until the last one ended. */
export interface Pass {
  readonly run: Run;
  readonly jobs: readonly Job[];
  readonly created: number;
  readonly started?: number;
  readonly ended?: number;
  readonly failed: boolean;
  /** The longest that one of its jobs waited. */
  readonly waited: number;
}
export function passOf(run: Run, jobs: readonly Job[], at: number): Pass {
  const started = Math.min(...jobs.map((job) => job.started ?? Infinity));
  const over = jobs.every((job) => (job.ended ?? Infinity) <= at);
  return {
    run,
    jobs,
    created: Math.min(...jobs.map(({ created }) => created)),
    ...(started <= at && { started }),
    ...(over && { ended: Math.max(...jobs.map((job) => job.ended!)) }),
    failed: jobs.some((job) => hasFailed(job, at)),
    waited: Math.max(...jobs.map((job) => waitOf(job, at))),
  };
}
export const tookOf = ({ started, ended }: Pick<Pass, "started" | "ended">, at: number) => (started === undefined ? undefined : (ended ?? at) - started);

/** How a workflow did in its latest runs, the newest last. */
export interface Record {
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
export const FAILS = 3;
export function recordOf(workflow: Workflow, { schedule, known, since }: Known): Record {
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
export const recordsOf = (known: Known) => WORKFLOWS.map((workflow) => recordOf(workflow, known)).filter(({ passes }) => passes.length);

/** The hours that are shown. */
export const PERIODS = {
  "6h": { label: "Last 6 hours", words: "6 hours", hours: 6 },
  "24h": { label: "Last 24 hours", words: "24 hours", hours: 24 },
} as const;
export type Period = keyof typeof PERIODS;
export const spanOf = (period: Period) => PERIODS[period].hours * HOUR;
