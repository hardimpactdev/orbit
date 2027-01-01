// What holds an open pull request: one thing each, the one that has to be solved first. In the same order its own page says
// why it cannot be merged.
import { checksSummary, type PullRequestRecord } from "../../pullRequestFixture";

export const REASONS = {
  "checks-failed": "Checks failed",
  conflicts: "Conflicts",
  ready: "Ready to merge",
  review: "Needs a review",
  "changes-requested": "Changes requested",
  "in-progress": "Checks run",
  queued: "In merge queue",
  draft: "Draft",
} as const;
export type Reason = keyof typeof REASONS;

export const isOpen = ({ state }: Pick<PullRequestRecord, "state">) => state === "open" || state === "draft";
export function reasonOf(pr: PullRequestRecord): Reason {
  const checks = checksSummary(pr)?.result;
  if (pr.state === "draft") return "draft";
  if (pr.queue) return "queued";
  if (pr.conflicts) return "conflicts";
  if (checks === "failed") return "checks-failed";
  if (pr.review === "changes-requested") return "changes-requested";
  // Of someone who is new here the checks run only once a person has looked
  if (pr.review === "review-required" || pr.workflowsWait) return "review";
  return checks === "running" ? "in-progress" : "ready";
}

/** Reasons that belong together. They are views of the list too, by their `id` in the address. */
export const GROUPS = {
  /** It goes no further by itself. */
  stuck: { label: "Stuck", reasons: ["checks-failed", "conflicts"] },
  /** Nobody has to do anything but whoever works on it. */
  "on-the-way": { label: "On their way", reasons: ["changes-requested", "in-progress", "queued", "draft"] },
  /** Before the merge: what its checks and its review take. */
  "not-ready": { label: "In checks or review", reasons: ["checks-failed", "conflicts", "review", "changes-requested", "in-progress"] },
  checks: { label: "In checks", reasons: ["checks-failed", "conflicts", "in-progress"] },
  reviews: { label: "In review", reasons: ["review", "changes-requested"] },
  merging: { label: "To be merged", reasons: ["ready", "queued"] },
} as const satisfies Record<string, { readonly label: string; readonly reasons: readonly Reason[] }>;
export type Group = keyof typeof GROUPS;

/** The reasons that a view of the list has, nothing for all of them. */
export const reasonsOf = (view: string): readonly Reason[] | undefined => (view in REASONS ? [view as Reason] : view in GROUPS ? GROUPS[view as Group].reasons : undefined);
