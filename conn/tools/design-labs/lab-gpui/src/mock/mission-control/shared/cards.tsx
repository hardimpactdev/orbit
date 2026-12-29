// Groups of cards, as in the Devices list: 16px corners, 4px from the page's edges, 12px apart. Or `lane`s, as on
// the Tasks board.
import { createContext, useContext, type ReactNode } from "react";
import "./shared.css";

const InLanes = createContext(false);

/** Stacks cards. `columns` puts them side by side from 720px of page width, `lanes` makes every one a lane. */
export const Cards = ({ columns, lanes = false, children }: { columns?: boolean; lanes?: boolean; children: ReactNode }) => (
  <InLanes value={lanes}>
    <div className="mcx-cards" data-columns={columns || undefined} data-lanes={lanes || undefined}>
      {children}
    </div>
  </InLanes>
);

export function Card({
  title,
  label = title,
  count,
  actions,
  wide,
  lane,
  children,
}: {
  title?: string;
  /** Its name, for a card without a title. */
  label?: string | undefined;
  count?: number | string;
  /** `InlineIconButton`s or a `PanelBarGroup` at the heading's end. */
  actions?: ReactNode;
  /** Takes both columns. */
  wide?: boolean;
  /** As a lane on the Tasks board: the title inside, the content in a container against its edges. */
  lane?: boolean;
  children: ReactNode;
}) {
  const inLanes = useContext(InLanes);
  return (
    <section className="mcx-group" aria-label={label} data-wide={wide || undefined} data-lane={lane || inLanes || undefined}>
      {title && (
        <div className="mcx-group-head">
          <h3>{title}</h3>
          {count !== undefined && <small>{count}</small>}
          {actions && <span className="mcx-group-actions">{actions}</span>}
        </div>
      )}
      <div className="mcx-card">{children}</div>
    </section>
  );
}
