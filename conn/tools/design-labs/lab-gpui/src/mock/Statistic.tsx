// A number under its name: the Tasks page's insights and the Dashboard's statistics. Each draws its own grid of
// cells, with 1px lines between them and no containers.
import type { ReactNode } from "react";
import "./Statistic.css";

export function StatisticText({
  label,
  note,
  value,
  children,
}: {
  label: string;
  /** Quiet words beside the name: the period. */
  note?: string;
  /** "–" where it is not known. */
  value: ReactNode;
  /** What stands beside the number. */
  children?: ReactNode;
}) {
  return (
    <>
      <span className="board-metric-label">
        {label}
        {note && <small>{note}</small>}
      </span>
      <span className="board-metric-summary">
        <strong>{value}</strong>
        {children}
      </span>
    </>
  );
}
