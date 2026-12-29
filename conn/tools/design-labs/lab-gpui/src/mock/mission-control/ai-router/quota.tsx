// What is left of a quota, and whether it lasts: the bar is what remains, the line where it would stand with an
// even use. A bar that ends before its line runs out before the quota starts again.
import type { Account, QuotaWindow } from "./fixture";

export const PACE_LEGEND = "Line: even pace · Bar past line = on track";

/** What would be left with an even use, in percent. */
function paceOf({ hours, resetsIn }: QuotaWindow) {
  const minutes = hours * 60;
  return resetsIn && resetsIn <= minutes ? (resetsIn / minutes) * 100 : undefined;
}

export interface PacedWindow extends QuotaWindow {
  readonly pace?: number | undefined;
}
export const paced = (windows: readonly QuotaWindow[]): readonly PacedWindow[] =>
  windows.map((window) => ({ ...window, pace: paceOf(window) }));

const mean = (values: readonly number[]) => values.reduce((sum, value) => sum + value, 0) / values.length;

/** A provider's windows: the mean of the accounts that are on, and the first one to start again. */
export function pooled(accounts: readonly Account[]): readonly PacedWindow[] {
  const windows = accounts.filter((account) => !account.disabled).flatMap((account) => paced(account.windows));
  return [...new Set(windows.map((window) => window.label))].map((label) => {
    const same = windows.filter((window) => window.label === label);
    const paces = same.flatMap((window) => window.pace ?? []);
    return {
      label,
      hours: same[0]!.hours,
      remaining: mean(same.map((window) => window.remaining)),
      resetsIn: Math.min(...same.map((window) => window.resetsIn ?? Infinity)),
      pace: paces.length === same.length ? mean(paces) : undefined,
    };
  });
}

export function resetText({ resetsIn }: QuotaWindow) {
  if (!resetsIn || !Number.isFinite(resetsIn)) return "—";
  const parts = [
    [Math.floor(resetsIn / 1440), "d"],
    [Math.floor((resetsIn % 1440) / 60), "h"],
    [resetsIn % 60, "m"],
  ] as const;
  return parts.flatMap(([value, unit]) => (value ? `${value}${unit}` : [])).join(" ");
}
export const remainingText = ({ label, remaining }: QuotaWindow) => `${label} ${Math.round(remaining)}%`;

/** One line per window: its name, what is left as a bar, and the figure. */
export function QuotaBars({ windows }: { windows: readonly PacedWindow[] }) {
  if (!windows.length) return <span className="mcx-ai-router-none">No quota reported</span>;
  return (
    <span className="mcx-ai-router-lines">
      {windows.map((window) => {
        const { label, remaining, pace } = window;
        const behind = pace !== undefined && remaining < pace;
        const hint =
          pace === undefined
            ? undefined
            : `${Math.round(pace)}% remaining at an even pace. ${
                behind ? "Usage is ahead of pace; quota may run out before reset." : "On pace to last until reset."
              }`;
        return (
          <span
            key={label}
            className="mcx-ai-router-quota"
            data-behind={behind || undefined}
            data-tip={hint}
            role="meter"
            aria-label={`${label} remaining`}
            aria-valuemin={0}
            aria-valuemax={100}
            aria-valuenow={Math.round(remaining)}
            aria-valuetext={[`${Math.round(remaining)}% remaining.`, hint].filter(Boolean).join(" ")}
          >
            <span>{label}</span>
            <i>
              <b style={{ width: `${remaining}%` }} />
              {pace !== undefined && <u style={{ left: `${pace}%` }} />}
            </i>
            <span>{Math.round(remaining)}%</span>
          </span>
        );
      })}
    </span>
  );
}

/** When each window starts again, on the line of its bar. */
export const QuotaResets = ({ windows }: { windows: readonly QuotaWindow[] }) =>
  windows.length ? (
    <span className="mcx-ai-router-lines">
      {windows.map((window) => (
        <span key={window.label}>{resetText(window)}</span>
      ))}
    </span>
  ) : (
    "—"
  );
