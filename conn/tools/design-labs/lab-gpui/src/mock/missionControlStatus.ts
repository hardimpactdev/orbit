// What Mission Control's redesigned pages say about a task: one state, in plain words.
import type { StateName } from "./StateIcon";
import type { Revision, TaskRecord } from "./missionControlTasks";
import { findPullRequest, formatAge, type PullRequestRecord, type ReviewDecision } from "./pullRequestFixture";
import { taskPullRequest, type BoardTask } from "./tasksFixture";

/** What a pull request's review says, with the state it is: its words have that colour everywhere. */
export const REVIEWS = {
  approved: { text: "Approved", state: "passed" },
  "changes-requested": { text: "Changes requested", state: "failed" },
  "review-required": { text: "Review required", state: "waiting" },
} as const satisfies Record<ReviewDecision, { text: string; state: StateName }>;

export interface PlainStatus {
  readonly text: string;
  /** Left out while nothing happens: "To do" and "Backlog" need no sign. */
  readonly state?: StateName;
}
const minutes = (from: string, to: string) => (Date.parse(to) - Date.parse(from)) / 60_000;

export const isRunning = (task: BoardTask) =>
  task.lane === "In progress" &&
  !task.waitingOn &&
  !task.attention &&
  !task.error &&
  task.agents.some((agent) => agent.state === "Working");

/** Where a revision's review stands. The Status row and the delivery line both read this. */
export type ReviewState = "waiting" | "in-progress" | "approved" | "changes-requested" | "blocked" | "none";

/** Nothing more is reviewed or checked on a revision that is replaced, merged or closed. */
export const isOver = (revision: Revision, pr: PullRequestRecord | undefined) =>
  !revision.current || revision.stages[5] === "passed" || pr?.state === "merged" || pr?.state === "closed";

export function reviewState(revision: Revision, record: TaskRecord, pr: PullRequestRecord | undefined): ReviewState {
  const over = isOver(revision, pr);
  if (!over && record.agents.some((agent) => agent.role === "Reviewer" && agent.state === "Working"))
    return "in-progress";
  const [recorded] = revision.stages;
  if (recorded === "passed") return "approved";
  if (recorded === "failed") return "changes-requested";
  if (recorded === "blocked") return "blocked";
  // Someone may have reviewed the pull request itself, without a record on the task.
  if (revision.current && (pr?.review === "approved" || pr?.review === "changes-requested")) return pr.review;
  return over ? "none" : "waiting";
}

export function plainStatus(task: BoardTask, record: TaskRecord, now: string): PlainStatus {
  if (task.attention) return { text: "Waiting for your answer", state: "question" };
  if (task.failed_at) return { text: "Failed", state: "failed" };
  if (task.error) return { text: "Stopped · needs you", state: "failed" };
  switch (task.lane) {
    case "Backlog":
      return { text: "Backlog" };
    case "To do":
      return record.waitsFor
        ? { text: "Waiting to start", state: "paused" }
        : { text: "To do" };
    case "Done": {
      const deployed = record.revisions.at(-1)?.stages[6] === "passed" && task.merged_at;
      return {
        text: deployed ? `Deployed · ${formatAge(minutes(deployed, now))}` : "Done",
        state: "passed",
      };
    }
    case "In progress": {
      if (task.waitingOn === "checks") return { text: "Waiting for checks", state: "paused" };
      if (task.waitingOn === "merge")
        return taskPullRequest(task)?.queue
          ? { text: "In merge queue", state: "queued" }
          : { text: "Waiting to merge", state: "paused" };
      if (record.doing) return { text: `Working · ${record.doing}`, state: "running" };
      const revision = record.revisions.at(-1);
      const linked = taskPullRequest(task);
      const review = revision && reviewState(revision, record, linked && findPullRequest(linked.id));
      if (review === "in-progress") return { text: "In review", state: "running" };
      if (review === "changes-requested") return { text: "Working · fixing review findings", state: "running" };
      return { text: "Working", state: "running" };
    }
  }
}
