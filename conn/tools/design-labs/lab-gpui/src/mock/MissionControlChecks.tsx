// The Checks tab of Mission Control's pull request page.
import { useState } from "react";
import { Menu } from "./Menu";
import { Nothing, Row, Rows } from "./MissionControlRows";
import { PanelBar, PanelBarButton, PanelBarGroup, PanelBarSpacer, PanelBarText } from "./PanelBar";
import { checksSummary, type CheckStatus, type PullRequestRecord } from "./pullRequestFixture";
import { StateIcon, type StateName } from "./StateIcon";

const states: Record<CheckStatus, StateName> = {
  Passed: "passed",
  Running: "running",
  Queued: "waiting",
  Failed: "failed",
  Skipped: "skipped",
};
const filters = ["All", "Passed", "Running", "Queued", "Failed", "Skipped"] as const;
const duration = (seconds: number) =>
  seconds < 60 ? `${seconds}s` : `${Math.floor(seconds / 60)}m ${seconds % 60}s`;

export function CheckList({ pr }: { pr: PullRequestRecord }) {
  const [filter, setFilter] = useState<(typeof filters)[number]>("All");
  const summary = checksSummary(pr);
  const checks = pr.checks ?? [];
  if (!summary)
    return (
      <Nothing>
        {pr.workflowsWait ? "The workflows run once someone approves them." : "No checks have reported yet."}
      </Nothing>
    );
  const having = (status: (typeof filters)[number]) =>
    status === "All" ? checks : checks.filter((check) => check.status === status);
  const shown = having(filter);
  const skipped = having("Skipped").length;
  return (
    <section aria-label="Checks">
      <PanelBar line label="Checks toolbar" className="mc-tab-bar">
        <PanelBarText>
          {filter === "All"
            ? `${summary.passed} of ${summary.total} passed${skipped ? `, ${skipped} skipped` : ""}`
            : `${shown.length} ${filter.toLowerCase()}`}
        </PanelBarText>
        <PanelBarSpacer />
        <PanelBarGroup>
          {summary.failed > 0 && (
            <PanelBarButton icon="ai" label="Fix failing checks">
              Fix failing checks
            </PanelBarButton>
          )}
          <Menu
            label="Filter checks"
            entries={filters
              .filter((status) => having(status).length > 0)
              .map((status) => ({
                label: status,
                hint: String(having(status).length),
                checked: status === filter,
                run: () => setFilter(status),
              }))}
          >
            {(opener) => <PanelBarButton icon="filter" label="Filter checks" {...opener} />}
          </Menu>
        </PanelBarGroup>
      </PanelBar>
      <Rows>
        {shown.map((check) => (
          <Row
            key={check.name}
            icon={<StateIcon state={states[check.status]} label={check.status} />}
            title={check.name}
            detail={check.required && "Required"}
            end={check.seconds !== undefined && <time>{duration(check.seconds)}</time>}
            tip={`Open ${check.name}`}
            onOpen={() => {}}
          />
        ))}
      </Rows>
    </section>
  );
}
