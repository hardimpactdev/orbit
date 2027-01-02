// An item's page, every one in the same order: breadcrumb, title with actions, what one needs at first sight, notices,
// tabs. Then its content: the rows of the recording that are about it, its properties in a card, and the rest. The frame
// is that of Tasks' and Pull requests' pages, with the trail also in the shell's bar when the panel is narrow.
import type { ReactNode } from "react";
import type { Trail } from "../../MissionControlBreadcrumb";
import { DetailPage, MissingPage } from "../../MissionControlPage";
import { DetailTabs, type DetailTab } from "../../MissionControlTabs";
import { parts } from "./page";
import { useTrail } from "./trail";
import "./shared.css";

export function Detail({
  list,
  current,
  via,
  onBack,
  title,
  facts,
  actions,
  notices,
  tabs,
  section,
  onSection,
  children,
}: Trail & {
  title: ReactNode;
  /** One line under the title: its state, its address. What stands here is not said again among the properties. */
  facts?: ReactNode;
  /** A bar's parts: the main action, then `PanelBarGroup`s of icon buttons. */
  actions?: ReactNode;
  /** `DetailNotice`s, a confirmation's result. */
  notices?: ReactNode;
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
        notices={
          <>
            {facts && (
              <p className="mcx-facts">
                {parts(facts).map((fact, index) => (
                  <span key={index}>{fact}</span>
                ))}
              </p>
            )}
            {notices}
          </>
        }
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
