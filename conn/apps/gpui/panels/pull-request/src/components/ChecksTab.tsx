import { useCallback, useMemo, useRef, useState } from "react";
import { Icon, Tool } from "@/components/Icon";
import {
  type CheckFilter,
  type CheckRunStatus,
  checkDuration,
  checkRunStatus,
  filteredChecks,
} from "@/lib/prStatus";
import { useDismiss } from "@/lib/useDismiss";
import type { PullRequestCheck } from "@/types";

/** The lab's 18px status ring (`StatusRing` in `lab-ios/src/components/Icon.tsx`). */
function StatusRing({ spinning }: { spinning: boolean }) {
  return (
    <svg
      className={spinning ? "ios-status-spinner" : undefined}
      width="18"
      height="18"
      viewBox="0 0 24 24"
      aria-hidden="true"
    >
      <circle
        cx="12"
        cy="12"
        r="8.75"
        fill="none"
        stroke="currentColor"
        strokeWidth="2"
        strokeLinecap="round"
        strokeDasharray={spinning ? "39 16" : undefined}
      />
    </svg>
  );
}

function CheckIndicator({ status }: { status: CheckRunStatus }) {
  return (
    <span
      className="ios-check-indicator"
      data-status={status}
      role="img"
      aria-label={status}
      title={status}
    >
      {status === "Passed" || status === "Failed" ? (
        <Icon name={status === "Passed" ? "check-circle" : "error-circle"} />
      ) : (
        <StatusRing spinning={status === "Running"} />
      )}
    </span>
  );
}

export function ChecksTab({
  checks,
  onOpenExternal,
  onFixFailingChecks,
}: {
  checks: PullRequestCheck[];
  onOpenExternal: (url: string) => void;
  onFixFailingChecks?: (checks: PullRequestCheck[]) => void;
}) {
  const [filter, setFilter] = useState<CheckFilter>("All");
  const [filterOpen, setFilterOpen] = useState(false);
  const filterRef = useRef<HTMLDivElement>(null);
  const closeFilter = useCallback(() => setFilterOpen(false), []);
  useDismiss(filterOpen, filterRef, closeFilter);

  const result = useMemo(() => {
    const options = filteredChecks(checks, "All").options;
    const active = options.some((option) => option.label === filter) ? filter : "All";
    return { ...filteredChecks(checks, active), active };
  }, [checks, filter]);
  const failing = useMemo(
    () => checks.filter((check) => checkRunStatus(check) === "Failed"),
    [checks],
  );

  return (
    <section className="pr-detail-activity" aria-label="Checks">
      <div className="pr-detail-toolbar">
        <div className="pr-activity-heading">
          <strong>Checks</strong>
          <small>{checks.length > 0 ? result.summary : "No checks reported"}</small>
        </div>
        {failing.length > 0 && onFixFailingChecks && (
          <button type="button" onClick={() => onFixFailingChecks(failing)}>
            <Icon name="ai" />
            Fix failing checks
          </button>
        )}
        {checks.length > 0 && (
          <div className="pr-anchor" ref={filterRef}>
            <Tool
              icon="filter"
              label="Filter checks"
              aria-expanded={filterOpen}
              aria-haspopup="true"
              onClick={() => setFilterOpen((open) => !open)}
            />
            {filterOpen && (
              <div className="pr-check-filter" role="group" aria-label="Check status">
                {result.options.map(({ label, count }) => (
                  <button
                    key={label}
                    type="button"
                    aria-pressed={label === result.active}
                    onClick={() => {
                      setFilter(label);
                      setFilterOpen(false);
                    }}
                  >
                    {label} · {count}
                    {label === result.active && <Icon name="check" />}
                  </button>
                ))}
              </div>
            )}
          </div>
        )}
      </div>
      {checks.length > 0 ? (
        <div className="pr-activity-body">
          {result.visible.map((check, index) => {
            const status = checkRunStatus(check);
            const duration = checkDuration(check);
            const content = (
              <>
                <CheckIndicator status={status} />
                <span className="ios-check-name" title={check.description ?? undefined}>
                  {check.name}
                </span>
                {check.required && <small className="ios-check-required">Required</small>}
                <small className="ios-check-duration">
                  {status === "Queued" ? "—" : (duration ?? "")}
                </small>
              </>
            );
            const key = `${check.name}-${index}`;
            return check.url ? (
              <button
                key={key}
                type="button"
                className="ios-check-row"
                title={`Open ${check.name} details`}
                onClick={() => onOpenExternal(check.url!)}
              >
                {content}
              </button>
            ) : (
              <div key={key} className="ios-check-row">
                {content}
              </div>
            );
          })}
        </div>
      ) : (
        <p className="pr-detail-unavailable">No CI checks reported yet.</p>
      )}
    </section>
  );
}
