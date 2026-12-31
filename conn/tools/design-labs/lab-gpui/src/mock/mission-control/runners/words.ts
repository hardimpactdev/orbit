// How the Runners page writes times and names its runs.
import { findPullRequest, type PullRequestRecord } from "../../pullRequestFixture";
import type { Place } from "../shared";
import { clock, when } from "../recording/words";
import { DAY, HOUR, MINUTE } from "./fixture";
import type { Job, Run } from "./schedule";

/** "40s", "12m", "1h 5m", "19 days": as much as one reads at a glance. */
export function about(time: number) {
  if (time < MINUTE - 500) return `${Math.max(1, Math.round(time / 1000))}s`;
  const minutes = Math.round(time / MINUTE);
  if (minutes < 60) return `${minutes}m`;
  if (time >= 2 * DAY) return `${Math.floor(time / DAY)} days`;
  return minutes % 60 ? `${Math.floor(minutes / 60)}h ${minutes % 60}m` : `${minutes / 60}h`;
}
/** "As usual", "19% slower". A few percent are chance. */
export function speed(pace: number | undefined) {
  if (pace === undefined) return "—";
  const more = Math.round((pace - 1) * 100);
  return Math.abs(more) < 6 ? "As usual" : more > 0 ? `${more}% slower` : `${-more}% faster`;
}
/** "13:20" today, with its day before that. */
export const momentOf = (time: number, now: number) => (Math.floor(time / DAY) === Math.floor(now / DAY) || now - time < 12 * HOUR ? clock(time) : when(time, now));

/** The pull request as its own page has it. Numbers are only one repository's, so its project has to be the same. */
export function pullRequestOf({ project, pullRequest }: Pick<Run, "project" | "pullRequest">): PullRequestRecord | undefined {
  const found = pullRequest === undefined ? undefined : findPullRequest(String(pullRequest));
  return found?.project.toLowerCase() === project ? found : undefined;
}
/** What a run is of, beside its project: "#4885", "main", "on schedule". */
export const refOf = ({ event, pullRequest }: Run) => (pullRequest !== undefined ? `#${pullRequest}` : event === "Schedule" ? "on schedule" : "main");
/** The change that it ran for, in a column: its pull request or its commit. */
export const changeOf = ({ event, pullRequest, commit }: Run) => (pullRequest !== undefined ? `#${pullRequest}` : event === "Schedule" ? "—" : commit);
/** A job in a sentence, for who hears it. */
export function sayOf({ workflow, run, runner, created, started = Infinity, ended = Infinity, result }: Job, at: number) {
  const waited = started <= at && started - created > MINUTE ? `waited ${about(started - created)}, ` : "";
  const did = started > at ? `waits for ${about(at - created)}` : ended > at ? `runs for ${about(at - started)}` : `${result === "failure" ? "failed after" : "took"} ${about(ended - started)}`;
  return `${workflow.project} ${workflow.name}, ${refOf(run)}${runner && started <= at ? `, on ${runner}` : ""}, ${waited}${did}`;
}
export function titleOf(run: Run) {
  const known = pullRequestOf(run);
  if (known) return known.title;
  return run.event === "Schedule" ? `${run.jobs[0]!.workflow.name}, on schedule` : "Push to main";
}
/** Where a run is looked into: its pull request's checks, else the workflow that ran. */
export function placeOf(run: Run, workflowId = run.jobs[0]!.workflow.id): Place {
  const known = pullRequestOf(run);
  return known ? { view: "pull-requests", item: `${known.repo}#${known.number}`, section: "checks" } : { view: "runners", item: workflowId };
}
