// A number under its name, and how it changed: the Tasks page's insights and the Dashboard's tracks. Each draws its
// own grid of cells, with 1px lines between them and no containers.
import type { ReactNode } from "react";
import "./Statistic.css";

/** How a number differs from the period before: an arrow and "−9%". `tone` says whether that is good. */
export function Change({ change, tone }: { change: string; tone?: string | undefined }) {
  if (!change) return null;
  const direction = change.startsWith("−") ? "down" : change.startsWith("+") ? "up" : undefined;
  return (
    <span className="board-metric-change" data-tone={tone}>
      {direction && <i aria-hidden="true" data-direction={direction} />}
      {change}
    </span>
  );
}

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
