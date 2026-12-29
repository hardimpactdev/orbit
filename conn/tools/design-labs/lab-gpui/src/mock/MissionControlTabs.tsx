// The tabs of a task and of a pull request.
import { PanelBar, PanelBarTabs } from "./PanelBar";
import "./MissionControlTabs.css";

export interface DetailTab {
  readonly id: string;
  readonly label: string;
  /** How much the tab holds. Left out when that is nothing. */
  readonly count?: number | undefined;
  /** Counts up to this number: `4/12`. */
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
    <PanelBar line label={`${label} toolbar`} className="mc-detail-tabs">
      <PanelBarTabs
        underline
        label={label}
        active={active}
        onPick={onSelect}
        tabs={tabs.map((tab) => ({
          id: tab.id,
          name: tab.label,
          count: tab.of ? `${tab.count}/${tab.of}` : tab.count || undefined,
        }))}
      />
    </PanelBar>
  );
}
