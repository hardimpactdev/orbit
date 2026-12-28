// The tabs of a task and of a pull request.
import { Fragment } from "react";
import "./MissionControlTabs.css";

export interface DetailTab {
  readonly id: string;
  readonly label: string;
  /** How much the tab holds. Left out when that is nothing. */
  readonly count?: number | undefined;
  /** Counts up to this number: `4/12`. The tab keeps the room for `12/12`. */
  readonly of?: number;
}

export function DetailTabs({
  label,
  tabs,
  active,
  onSelect,
}: {
  label: string;
  tabs: readonly DetailTab[];
  active: string;
  onSelect: (id: string) => void;
}) {
  return (
    <div className="mc-tabs" role="tablist" aria-label={label}>
      {tabs.map((tab, index) => (
        <Fragment key={tab.id}>
          {index > 0 && <i aria-hidden="true" />}
          <button type="button" role="tab" aria-selected={tab.id === active} onClick={() => onSelect(tab.id)}>
            {tab.label}
            {tab.of ? (
              <span data-widest={`${tab.of}/${tab.of}`}>{`${tab.count}/${tab.of}`}</span>
            ) : (
              !!tab.count && <span>{tab.count}</span>
            )}
          </button>
        </Fragment>
      ))}
    </div>
  );
}
