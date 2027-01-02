// How the Runners page writes times and names its runs.
import { findPullRequest, type PullRequestRecord } from "../../pullRequestFixture";
import type { Place } from "../shared";
import { clock, when } from "../recording/words";
import { DAY, MINUTE } from "./fixture";
import type { Run } from "./schedule";

/** "40s", "12m", "1h 5m", "19 days": as much as one reads at a glance. */
export function about(time: number) {
  if (time < MINUTE - 500) return `${Math.max(1, Math.round(time / 1000))}s`;
  const minutes = Math.round(time / MINUTE);
  if (minutes < 60) return `${minutes}m`;
  if (time >= 2 * DAY) return `${Math.floor(time / DAY)} days`;
  return minutes % 60 ? `${Math.floor(minutes / 60)}h ${minutes % 60}m` : `${minutes / 60}h`;
}
/** "09:12" today, "Sat 10:02" before that. */
export const since = (time: number, now: number) => (Math.floor(time / DAY) === Math.floor(now / DAY) ? clock(time) : when(time, now));

/** The pull request as its own page has it. Numbers are only one repository's, so its project has to be the same. */
export function pullRequestOf({ project, pullRequest }: Pick<Run, "project" | "pullRequest">): PullRequestRecord | undefined {
  const found = pullRequest === undefined ? undefined : findPullRequest(String(pullRequest));
  return found?.project.toLowerCase() === project ? found : undefined;
}
/** What a run is of, beside its workflow: "#4885", else its project. */
export const refOf = ({ project, pullRequest }: Run) => (pullRequest === undefined ? project : `#${pullRequest}`);
/** The change that it ran for, in a column: its pull request or its commit. */
export const changeOf = ({ event, pullRequest, commit }: Run) => (pullRequest !== undefined ? `#${pullRequest}` : event === "Schedule" ? "—" : commit);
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
