// A row that counts what happened: how often, how many of them went wrong, and what was behind it. What went wrong is
// said first, in red, also where it is a few among many.
import type { Place } from "../shared";
import type { History, Measure } from "./history";
import { listed, MORE_LINES, type Entry, type Pointed, type Second, type Track, type Words } from "./tracks";
import { count, plural } from "./words";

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
  /** The note matters more than all of the name. */
  readonly firm?: boolean;
  /** What is counted, for a name's tooltip where the list says how many went wrong: "run". */
  readonly each?: string;
  /** What the others are, together. */
  readonly many: string;
  readonly summary: string;
  /** A moment that was chosen: those with most then come first. */
  readonly chosen?: number | undefined;
}

/** Those with most that went wrong first, then those with most. */
const inOrder = (sources: readonly Source[], chosen?: number) =>
  sources
    .filter(({ all }) => all.total)
    .sort((a, b) => (chosen === undefined ? 0 : (of(b.all, chosen) ?? 0) - (of(a.all, chosen) ?? 0)) || (b.bad?.total ?? 0) - (a.bad?.total ?? 0) || (b.all.total ?? 0) - (a.all.total ?? 0));

export function countedRow({ id, label, page, to, all, bad, second, change, say = count, words, sources, wrong, notes = ({ note }) => note, firm, each, many, summary, chosen }: Counted): Track {
  const sorted = inOrder(sources, chosen).map((source) => ({ ...source, id: source.key, values: source.all.values, total: source.all.total, before: undefined }));
  const sum = (measures: readonly (Measure | undefined)[], at?: number) => measures.reduce((total, measure) => total + (of(measure, at) ?? 0), 0);
  /** One list has one measure: how many went wrong where something did, for every line, else how many there were. */
  const said = (some: readonly Source[], at?: number): Pick<Entry, "value" | "standing"> => {
    if (!wrong || !of(bad, at)) return { value: say(sum(some.map((source) => source.all), at)) };
    const failed = sum(some.map((source) => source.bad), at);
    return failed ? { value: `${count(failed)} ${wrong}`, standing: "urgent" } : { value: `none ${wrong}`, standing: "quiet" };
  };
  /** Those that went wrong are named, and all others are one line. */
  const failing = wrong ? sorted.filter((source) => source.bad?.total).length : 0;
  const lines = failing ? Math.min(MORE_LINES, failing + 1) : MORE_LINES;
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
        lines,
        pointed,
        (source): Entry => {
          const note = notes(source, at);
          const tip = [source.tip, each && plural(of(source.all, at) ?? 0, each)].filter(Boolean).join(": ");
          return { key: source.key, name: source.name, ...(note && { note }), ...(note?.includes("/") && { fits: false }), ...(firm && { firm }), ...said([source], at), ...(source.to && { to: source.to }), ...(tip && { tip }) };
        },
        (rest) => said(rest, at),
        many,
      ),
    summary,
  };
}

/** Which buckets are known: none before Orbit began to measure. */
export const nothing = (history: History, id: string): Measure => ({ id, values: history.starts.map((_, at) => (at < history.from ? undefined : 0)), total: 0, before: undefined });
