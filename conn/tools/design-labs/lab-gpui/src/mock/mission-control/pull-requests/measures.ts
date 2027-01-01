// What the overview counts, all of it from the pull requests themselves: how many were open at any time, how many were
// opened and merged, and how long that took.
import { bucketsOf, THIS_HOUR, startOf } from "../recording/clock";
import { levels, type History, type Measure } from "../recording/history";
import { summaryOf, type Known, type Summary, type Told } from "../recording/summary";
import { endedAt, openedAt, tookOf, type Pull, type Stages } from "./fixture";
import { isOpen } from "./reasons";

/** "34m", "2h 40m", "1d 8h", "12d": minutes in words, as exact as one needs them. */
export function lasting(minutes: number) {
  const whole = Math.max(1, Math.round(minutes));
  if (whole < 60) return `${whole}m`;
  const hours = Math.floor(whole / 60);
  if (hours < 10) return whole % 60 ? `${hours}h ${whole % 60}m` : `${hours}h`;
  if (hours < 24) return `${Math.round(whole / 60)}h`;
  const [days, rest] = [Math.floor(whole / 1440), Math.round((whole % 1440) / 60) % 24];
  return days < 10 && rest ? `${days}d ${rest}h` : `${days}d`;
}

const HOUR = 3_600_000;
const told = (pulls: readonly Pull[], at: (pr: Pull) => number, duration?: (pr: Pull) => number | undefined): readonly Told[] =>
  pulls.map((pr) => ({ at: at(pr), command: pr.project, caller: pr.author, status: pr.state, duration: duration?.(pr) }));

export interface Counted {
  readonly history: History;
  readonly open: Measure;
  /** Of these by project and by author: `commands` and `callers`. */
  readonly opened: Summary;
  readonly merged: Summary;
  readonly closed: number;
  /** Orbit has only just begun to look: what was merged before it does not know. */
  readonly fresh: boolean;
  /** What the time of the merged ones went into. */
  readonly stages: { readonly [key in keyof Stages | "ready" | "merging"]: Known };
}
export function countedIn(pulls: readonly Pull[], history: History): Counted {
  const ended = pulls.filter((pr) => !isOpen(pr));
  const merged = ended.filter(({ state }) => state === "merged");
  /** How many there were at the end of an hour back. */
  const change = new Int32Array(history.hours + 2);
  const late = (time: number) => Math.max(0, Math.ceil((THIS_HOUR - time) / HOUR));
  let now = 0;
  for (const pr of pulls) {
    const end = endedAt(pr);
    if (end === undefined) now++;
    if (late(openedAt(pr)) < change.length) change[late(openedAt(pr))]! += 1;
    if (end !== undefined && late(end) < change.length) change[late(end)]! -= 1;
  }
  const at = [now];
  for (let back = 0; back < change.length; back++) at.push(at[back]! - change[back]!);
  const fresh = history.from > 0;
  const level = levels(history.period, false)("open", (back) => at[back]!);
  const open = fresh ? { ...level, values: level.values.map((value, index) => (index < history.from ? undefined : value)), before: undefined } : level;
  const stage = (of: (stages: Stages) => number) => summaryOf(told(merged, (pr) => endedAt(pr)!, (pr) => pr.stages && of(pr.stages)), history).every;
  const first = startOf(bucketsOf(history.period)[0]![1]);
  return {
    history,
    open,
    fresh,
    opened: summaryOf(told(pulls, openedAt), history),
    merged: summaryOf(told(merged, (pr) => endedAt(pr)!, tookOf), history),
    closed: ended.filter((pr) => pr.state === "closed" && endedAt(pr)! >= first).length,
    stages: {
      checks: stage(({ checks }) => checks),
      review: stage(({ review }) => review),
      ready: stage(({ checks, review }) => checks + review),
      waited: stage(({ waited }) => waited),
      queued: stage(({ queued }) => queued),
      merging: stage(({ waited, queued }) => waited + queued),
    },
  };
}
/** The longest that one of these is open, in minutes. */
export const oldestOf = (pulls: readonly Pull[]) => Math.max(0, ...pulls.map(({ created }) => created));
