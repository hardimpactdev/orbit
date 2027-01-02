// A row whose names are parts of its number: what took how much of it, at every moment, so that they always add up.
import type { Place } from "../shared";
import { bucketsOf } from "./clock";
import type { History, Hourly, Measure } from "./history";
import { listed, MORE_LINES, type Entry, type Part, type Pointed } from "./tracks";

/** What takes a part, with its weight at an hour. */
export interface Taker {
  readonly key: string;
  readonly name: string;
  readonly to?: Place;
  readonly tip?: string;
  readonly weight: (back: number) => number;
}

/** Shares in whole percents that come to the whole's: the largest fractions are rounded up. */
export function wholes(shares: readonly number[], whole: number): readonly number[] {
  const left = Math.round(whole * 100) - shares.reduce((all, share) => all + Math.floor(share * 100), 0);
  const first = shares.map((share, index) => [(share * 100) % 1, index] as const).sort(([a], [b]) => b - a).slice(0, left).map(([, index]) => index);
  return shares.map((share, index) => Math.floor(share * 100) + (first.includes(index) ? 1 : 0));
}

/** One taker's part of a whole at an hour. */
export const partAt = (hourly: Hourly, takers: readonly Taker[], taker: Taker, back: number) => {
  const value = hourly(back);
  return value === undefined ? undefined : (value * taker.weight(back)) / takers.reduce((all, other) => all + other.weight(back), 0);
};

/**
 * `whole` is the row's own measure, from 0 to 1, and `top` the hour its total is of. A bucket's number is of the hour
 * it was reached in, and so are the parts of it. `last` is a line under them that says something about them.
 */
export function partsOf(
  { period }: History,
  { whole, hourly, top, newest = false }: { readonly whole: Measure; readonly hourly: Hourly; readonly top: number; readonly newest?: boolean },
  takers: readonly Taker[],
  last?: Entry,
): { readonly parts: readonly Part[]; readonly entries: (at?: number, pointed?: Pointed) => readonly Entry[] } {
  const hours = bucketsOf(period).map(([first, oldest], at) => {
    if (newest) return first;
    for (let back = first; back <= oldest; back++) if (hourly(back) === whole.values[at]) return back;
    return first;
  });
  const parts = takers
    .map((taker) => ({
      ...taker,
      id: taker.key,
      values: hours.map((back, at) => (whole.values[at] === undefined ? undefined : partAt(hourly, takers, taker, back))),
      total: partAt(hourly, takers, taker, top),
      before: undefined,
    }))
    .sort((a, b) => (b.total ?? 0) - (a.total ?? 0));
  const of = (measure: Measure, at?: number) => (at === undefined ? measure.total : measure.values[at]);
  /** What some of them come to at a moment. */
  function together(some: readonly Measure[], at?: number) {
    const all = of(whole, at);
    if (all === undefined) return "–";
    const written = wholes(parts.map((part) => of(part, at) ?? 0), all);
    const sum = parts.reduce((total, part, index) => total + (some.some(({ id }) => id === part.id) ? written[index]! : 0), 0);
    return !sum && some.some((part) => of(part, at)) ? "<1%" : `${sum}%`;
  }
  return {
    parts: parts.map(({ key, name, values }) => ({ key, name, values, quiet: true })),
    entries: (at, pointed) => [
      ...listed(
        parts,
        last ? MORE_LINES - 1 : MORE_LINES,
        pointed,
        ({ key, name, to, tip, ...part }): Entry => ({ key, name, value: together([part], at), ...(to && { to }), ...(tip && { tip }) }),
        (rest) => ({ value: together(rest, at) }),
        "instances",
      ),
      ...(last ? [last] : []),
    ],
  };
}
