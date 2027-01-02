// The time that all rows of the Dashboard share: the periods and their buckets, by the fixtures' clock.

export const PERIODS = {
  "24h": { label: "Last 24 hours", span: "24 hours", buckets: 24, hours: 1 },
  "7d": { label: "Last 7 days", span: "7 days", buckets: 56, hours: 3 },
  "30d": { label: "Last 30 days", span: "30 days", buckets: 30, hours: 24 },
} as const;
export type Period = keyof typeof PERIODS;

const HOUR = 3_600_000;
/** The hour that runs now, by the fixtures' clock, and how far it is. */
export const THIS_HOUR = Date.parse("2026-12-29T14:00:00Z");
export const MINUTES = 32;
/** The hours of today, this one included. */
export const TODAY = 15;
/** Hours are counted back from this one, which is 0. */
export const HOURS = TODAY + 59 * 24;

/** The hours back that a period's buckets hold, oldest bucket first. A bucket starts on the clock; the last one
 *  still runs. */
export function bucketsOf(period: Period): readonly (readonly [newest: number, oldest: number])[] {
  const { buckets, hours } = PERIODS[period];
  const running = hours === 24 ? TODAY : hours;
  return Array.from({ length: buckets }, (_, index) => {
    const back = buckets - 1 - index;
    return back ? [running + (back - 1) * hours, running + back * hours - 1] : [0, running - 1];
  });
}
export const startOf = (hoursBack: number) => THIS_HOUR - hoursBack * HOUR;
/** The hours of a period, and of as many before it. */
export function spanOf(period: Period) {
  const end = bucketsOf(period)[0]![1] + 1;
  return { end, before: [end, end + PERIODS[period].buckets * PERIODS[period].hours] as const };
}

/** Chance that is the same on every load. */
export function hash(...parts: readonly number[]) {
  let value = 2166136261;
  for (const part of parts) value = Math.imul(value ^ (part + 0x9e3779b9), 16777619) ^ (value >>> 13);
  value = Math.imul(value ^ (value >>> 15), 0x5bd1e995);
  return ((value ^ (value >>> 14)) >>> 0) / 2 ** 32;
}
