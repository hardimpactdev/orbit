// A row that counts what happened: how often, how many of them went wrong, and what was behind it. What went wrong is
// said first, in red, also where it is a few among many.
import type { Place } from "../shared";
import type { History, Measure } from "./history";
import { listed, MORE_LINES, type Entry, type Pointed, type Second, type Track, type Words } from "./tracks";
import { count } from "./words";

export const of = (measure: Measure | undefined, at?: number) => (at === undefined ? measure?.total : measure?.values[at]);

/** One of those that a count is made of. */
export interface Source {
  readonly key: string;
  readonly name: string;
  /** What it belongs to. */
  readonly note?: string | undefined;
  readonly all: Measure;
  readonly bad?: Measure | undefined;
  readonly to?: Place;
  readonly tip?: string;
}
interface Counted {
  readonly id: string;
  readonly label: string;
  readonly page: string;
  readonly to?: Place | undefined;
  readonly all: Measure;
  readonly bad?: Measure;
  readonly second?: Omit<Second, "count" | "bad">;
  readonly change?: Track["change"];
  /** How a number is written. */
  readonly say?: (value: number) => string;
  readonly words: (at?: number) => Words;
  readonly sources: readonly Source[];
  /** What one that went wrong is said as: "17 failed". */
  readonly wrong?: string;
  readonly notes?: (source: Source, at?: number) => string | undefined;
  /** What the others are, together. */
  readonly many: string;
  readonly summary: string;
}

/** Those with most that went wrong first, then those with most. */
const inOrder = (sources: readonly Source[]) =>
  sources.filter(({ all }) => all.total).sort((a, b) => (b.bad?.total ?? 0) - (a.bad?.total ?? 0) || (b.all.total ?? 0) - (a.all.total ?? 0));

export function countedRow({ id, label, page, to, all, bad, second, change, say = count, words, sources, wrong, notes = ({ note }) => note, many, summary }: Counted): Track {
  const sorted = inOrder(sources).map((source) => ({ ...source, id: source.key, values: source.all.values, total: source.all.total, before: undefined }));
  const said = (some: readonly Source[], at?: number): Pick<Entry, "value" | "standing"> => {
    const [sum, failed] = [some.reduce((total, source) => total + (of(source.all, at) ?? 0), 0), some.reduce((total, source) => total + (of(source.bad, at) ?? 0), 0)];
    return failed && wrong ? { value: `${count(failed)} ${wrong}`, standing: "urgent" } : { value: say(sum) };
  };
  return {
    id,
    label,
    to,
    page,
    value: (at) => (of(all, at) === undefined ? "–" : say(of(all, at)!)),
    ...(second && bad && { second: { ...second, bad: true, count: (at?: number) => (of(all, at) ? of(bad, at) : undefined) } }),
    ...(change && { change }),
    words,
    form: "columns",
    values: all.values,
    ...(bad && { bad: bad.values }),
    parts: sorted.map(({ key, name, values }) => ({ key, name, values })),
    peak: say,
    entries: (at?: number, pointed?: Pointed) =>
      listed(
        sorted,
        MORE_LINES,
        pointed,
        (source): Entry => {
          const note = notes(source, at);
          return { key: source.key, name: source.name, ...(note && { note }), ...said([source], at), ...(source.to && { to: source.to }), ...(source.tip && { tip: source.tip }) };
        },
        (rest) => said(rest, at),
        many,
      ),
    summary,
  };
}

/** Which buckets are known: none before Orbit began to measure. */
export const nothing = (history: History, id: string): Measure => ({ id, values: history.starts.map((_, at) => (at < history.from ? undefined : 0)), total: 0, before: undefined });
