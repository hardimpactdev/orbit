// An item's page: breadcrumb, title with actions, properties, tabs. It is the detail page of Tasks and Pull
// requests, with the trail also in the shell's bar when the panel is narrow.
import type { ReactNode } from "react";
import type { Trail } from "../../MissionControlBreadcrumb";
import { DetailPage, MissingPage } from "../../MissionControlPage";
import { DetailTabs, type DetailTab } from "../../MissionControlTabs";
import { useTrail } from "./trail";
import "./shared.css";

export function Detail({
  list,
  current,
  via,
  onBack,
  title,
  actions,
  notices,
  properties,
  rows,
  tabs,
  section,
  onSection,
  children,
}: Trail & {
  title: ReactNode;
  /** A bar's parts: the main action, then `PanelBarGroup`s of icon buttons. */
  actions?: ReactNode;
  /** `DetailNotice`s, a confirmation's result. */
  notices?: ReactNode;
  /** A `PropertyList`. */
  properties?: ReactNode;
  /** Rows of the recording that are about all of its tabs. */
  rows?: ReactNode;
  tabs?: readonly DetailTab[];
  /** The open tab; the first one when empty. */
  section?: string;
  onSection?: (id: string) => void;
  children: ReactNode;
}) {
  const trail = { list, current, onBack, ...(via && { via }) };
  useTrail(trail);
  return (
    <div className="mcx">
      <DetailPage
        {...trail}
        title={<h2>{title}</h2>}
        actions={actions}
        notices={notices}
        properties={properties}
        rows={rows && <div className="mcx-rows">{rows}</div>}
        tabs={
          tabs && (
            <DetailTabs
              label={current}
              tabs={tabs}
              active={section || tabs[0]!.id}
              onSelect={(id) => onSection?.(id)}
            />
          )
        }
      >
        {children}
      </DetailPage>
    </div>
  );
}

/** The page of an item that is not there. */
export function Missing({ children, ...trail }: Trail & { children: ReactNode }) {
  useTrail(trail);
  return (
    <div className="mcx">
      <MissingPage {...trail}>{children}</MissingPage>
    </div>
  );
}
