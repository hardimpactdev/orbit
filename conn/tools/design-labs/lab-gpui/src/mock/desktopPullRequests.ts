import {
  requests as sharedRequests,
  reviewSamples,
  type LabPullRequest as SharedRequest,
} from "../../../lab-ios/src/data/pullRequests";
import { sidebarSweep } from "../pr/sidebarSweep";
import { checksSummary, formatAge, PULL_REQUESTS } from "./pullRequestFixture";

const desktopRequest = {
  number: sidebarSweep.number,
  repo: sidebarSweep.repository,
  title: sidebarSweep.title,
  branch: sidebarSweep.head,
  author: sidebarSweep.author,
  added: sidebarSweep.additions,
  removed: sidebarSweep.deletions,
  updated: sidebarSweep.updatedHoursAgo + "h",
  project: "Conn",
  state: "Merged",
  checks: "Checks passed",
  label: "enhancement",
  environment: "",
  body: "Select a range of threads by sweeping across the sidebar.",
  totalChecks: null,
  passedChecks: null,
} as const;
/** The overview's pull requests in the shape of the shared records, for the Tasks board's links. */
const boardRequests = PULL_REQUESTS.map((pr) => {
  const checks = checksSummary(pr);
  return {
    project: pr.project,
    repo: pr.repo,
    number: pr.number,
    title: pr.title,
    author: pr.author,
    environment: "",
    updated: formatAge(pr.updated).replace(" ago", ""),
    state: { open: "Open", draft: "Draft", merged: "Merged", closed: "Closed" }[pr.state],
    checks: checks ? { passed: "Checks passed", failed: "Checks failed", running: "Checks running" }[checks.result] : "",
    label: pr.labels[0]?.name ?? "",
    passedChecks: checks?.passed ?? null,
    totalChecks: checks?.total ?? null,
    added: pr.added,
    removed: pr.removed,
    branch: pr.branch,
    body: pr.body,
    queue: pr.queue,
  };
  // The shared records' type is their literal values; these have the same shape with their own.
}) as unknown as readonly SharedRequest[];
export type LabPullRequest = SharedRequest | typeof desktopRequest;
/** The board finds a task's pull request by number, so its own records come first. */
export const requests: readonly LabPullRequest[] = [
  ...boardRequests,
  ...sharedRequests.filter((pr) => !PULL_REQUESTS.some((own) => own.repo === pr.repo && own.number === pr.number)),
  desktopRequest,
];
export function reviewSample(pr: LabPullRequest) {
  return pr.number === desktopRequest.number ? undefined : reviewSamples[pr.number];
}
