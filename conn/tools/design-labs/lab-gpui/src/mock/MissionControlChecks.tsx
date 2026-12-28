// The Checks tab of Mission Control's redesigned pull request page.
import { useState } from "react";
import { Icon } from "./Icon";
import { Menu } from "./MissionControlMenu";
import { StateIcon, type StateName } from "./MissionControlProperties";
import type { CheckRun, CheckStatus } from "./pullRequestFixture";
import { PillButton } from "./PillButton";
import "./MissionControlChecks.css";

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

export function CheckList({ checks }: { checks: readonly CheckRun[] }) {
  const [filter, setFilter] = useState<(typeof filters)[number]>("All");
  if (!checks.length) return <p className="mc-checks-none">No checks have reported yet.</p>;
  const having = (status: (typeof filters)[number]) =>
    status === "All" ? checks : checks.filter((check) => check.status === status);
  const shown = having(filter);
  const skipped = having("Skipped").length;
  return (
    <section className="mc-checks" aria-label="Checks">
      <header>
        <span>
          {/* Counted as the Checks property counts: a skipped check is no part of the result. */}
          {filter === "All"
            ? `${having("Passed").length} of ${checks.length - skipped} passed${skipped ? `, ${skipped} skipped` : ""}`
            : `${shown.length} ${filter.toLowerCase()}`}
        </span>
        {having("Failed").length > 0 && (
          <PillButton size="small">
            <Icon name="ai" />
            Fix failing checks
          </PillButton>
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
          <Icon name="filter" />
        </Menu>
      </header>
      <ul>
        {shown.map((check) => (
          <li key={check.name}>
            <button type="button" data-tip={`Open ${check.name}`}>
              <StateIcon state={states[check.status]} label={check.status} />
              <span className="mc-check-name">{check.name}</span>
              {check.required && <small>Required</small>}
              <time>{check.seconds === undefined ? "" : duration(check.seconds)}</time>
            </button>
          </li>
        ))}
      </ul>
    </section>
  );
}
