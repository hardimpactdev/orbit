// The row for how long something takes, the same on every page that has it: what half of them take at most, which is what
// one gets as a rule, and what the slowest five of a hundred go beyond, over time and by name. An average would say
// neither, for a few long ones pull it up.
import { of } from "./counted";
import type { Known } from "./summary";
import { listed, MORE_LINES, type Entry, type Pointed, type Track, type Words } from "./tracks";
import { changed } from "./words";

/** From here on a change is news: a few percent are not. */
export const news = (now: number | undefined, then: number | undefined) => (then === 0 && now ? "new" : now !== undefined && then && Math.abs(now / then - 1) >= 0.1 ? changed(now, then) : undefined);

interface Lasting {
  readonly page: string;
  readonly every: Known;
  /** Those of one name, each. */
  readonly groups: readonly Known[];
  readonly keyOf: (group: Known) => string;
  /** So many there have to be before one is named. */
  readonly least?: number;
  /** A time in words, in the unit of the records. */
  readonly say: (value: number) => string;
  /** Where the slowest take a thousand times as long as usual: the heights that have a name. Else twice as high is twice as long. */
  readonly scale?: NonNullable<Track["scale"]>;
  /** What its number does. */
  readonly press: NonNullable<Track["press"]>;
  /** What a name does, and what its tooltip says first. */
  readonly entry: (group: Known) => Pick<Entry, "run" | "pressed" | "tip">;
  /** It takes much longer than it did. */
  readonly slower?: (group: Known) => boolean;
  /** What needs a look, in place of what the slowest take. */
  readonly found?: Words | undefined;
  /** What they are together, "commands", and what the names are. */
  readonly what: string;
  readonly many: string;
  readonly span: string;
  /** A moment that was chosen: what was slowest then comes first. */
  readonly chosen?: number | undefined;
}

export function durationRow({ page, every, groups, keyOf, least = 3, say, scale, press, entry, slower, found, what, many, span, chosen }: Lasting): Track {
  const slow = groups.filter((group) => group.records.length >= least && group.slow.total !== undefined).sort((a, b) => (chosen === undefined ? 0 : (of(b.slow, chosen) ?? -1) - (of(a.slow, chosen) ?? -1)) || b.slow.total! - a.slow.total!);
  const time = (value: number | undefined) => (value === undefined ? "–" : say(value));
  const worse = every.slow.before !== undefined && every.slow.total !== undefined && every.slow.total >= 2 * every.slow.before;
  const top = Math.max(1, ...every.slow.values.map((value) => value ?? 0));
  return {
    id: "duration",
    label: "Duration",
    page,
    value: (at) => time(of(every.usual, at)),
    whose: (at) => (of(every.usual, at) === undefined ? undefined : "usually"),
    words: (at) => {
      const [value, then] = [of(every.slow, at), every.slow.before];
      if (value === undefined) return { text: `No ${what}` };
      if (at === undefined && found) return found;
      const text = `Slowest 5% over ${say(value)}`;
      if (at !== undefined || then === undefined) return { text };
      return { text, change: `was ${say(then)}`, ...(worse && { tone: "warning" as const }) };
    },
    ...(every.slow.total !== undefined && { press }),
    form: "range",
    values: every.slow.values,
    low: every.usual.values,
    ...(scale && { scale: scale.filter(({ value }) => value < top * 0.7) }),
    parts: groups.map((group) => ({ key: keyOf(group), name: group.id, values: group.slow.values, low: group.usual.values })),
    peak: say,
    entries: (at?: number, pointed?: Pointed) =>
      listed(
        slow.map((group) => ({ ...group.slow, group })),
        MORE_LINES,
        pointed,
        ({ group }): Entry => ({
          key: keyOf(group),
          name: group.id,
          // Of one or two nothing is usual
          ...(of(group.usual, at) !== undefined && group.records.length >= 3 && { note: `usually ${time(of(group.usual, at))}` }),
          ...(at === undefined && slower?.(group) && { tone: "warning" as const }),
          value: time(of(group.slow, at)),
          ...entry(group),
        }),
        (rest) => {
          const times = rest.flatMap(({ group }) => of(group.slow, at) ?? []);
          return { value: times.length ? `≤ ${say(Math.max(...times))}` : "–" };
        },
        many,
      ),
    summary: `Half of the ${what} in ${span} took no longer than ${time(every.usual.total)}, and 95 of a hundred no longer than ${time(every.slow.total)}. The slowest: ${slow.slice(0, 3).map((group) => `${group.id} ${time(group.slow.total)}`).join(", ")}.`,
  };
}
