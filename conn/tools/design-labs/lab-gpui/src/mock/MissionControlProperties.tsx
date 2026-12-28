// What Mission Control's pages share in their property lists.
import type { PullRequestState } from "./pullRequestFixture";
import "./MissionControlProperties.css";

const stateLabels: Record<PullRequestState, string> = {
  open: "Open",
  draft: "Draft",
  merged: "Merged",
  closed: "Closed",
};

/** A pull request's state: near-black text on the solid state colour. */
export function StatePill({ state }: { state: PullRequestState }) {
  return (
    <span className="mc-state-pill" data-state={state}>
      {stateLabels[state]}
    </span>
  );
}
