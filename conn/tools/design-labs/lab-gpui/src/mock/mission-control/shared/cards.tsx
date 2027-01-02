// Groups of a page: from edge to edge, each under its title, 12px apart. Two columns have a line between them.
import type { ReactNode } from "react";
import { PropertyList } from "../../MissionControlProperties";
import "./shared.css";

/** Stacks groups. `columns` puts them side by side from 720px of page width. */
export const Cards = ({ columns, children }: { columns?: boolean; children: ReactNode }) => (
  <div className="mcx-cards" data-columns={columns || undefined}>
    {children}
  </div>
);

export function Card({
  title,
  label = title,
  count,
  actions,
  wide,
  children,
}: {
  title?: string;
  /** Its name, for a card without a title. */
  label?: string | undefined;
  count?: number | string;
  /** `InlineIconButton`s or a `PanelBarGroup` at the heading's end. */
  actions?: ReactNode;
  /** Takes both columns, and covers the line between them. */
  wide?: boolean;
  children: ReactNode;
}) {
  return (
    <section className="mcx-group" aria-label={label} data-wide={wide || undefined}>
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

/** What an item is and has, in the first group of its page. */
export const Properties = ({ wide, children }: { wide?: boolean; children: ReactNode }) => (
  <Card title="Properties" {...(wide && { wide })}>
    <PropertyList>{children}</PropertyList>
  </Card>
);
