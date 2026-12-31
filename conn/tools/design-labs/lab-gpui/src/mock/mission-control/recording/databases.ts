// The rows that the Databases page opens with: how near each server is to the connections it takes, and which queries
// were slow. The first is of servers, the second of databases, so a line of the list is in both. A server's own page has
// the same two of it alone.
import { engineOf, isCache, serversIn, type Database, type DatabaseServer } from "../databases/fixture";
import { bucketsOf, hash, HOURS, PERIODS, startOf } from "./clock";
import { countedRow } from "./counted";
import type { Fleet } from "./fleet";
import { counting, highest, hourOfDay, measuring, wave, type Hourly, type Measure } from "./history";
import { NOW } from "./outlook";
import { listed, MORE_LINES, tonedChange, type Entry, type Part, type Pointed, type Track } from "./tracks";
import { count, percent, plural, seconds, start, when } from "./words";

const numberOf = (id: string) => [...id].reduce((all, letter) => (all * 31 + letter.charCodeAt(0)) % 9973, 7);
/** How many connections a database has at its busiest hour of a day. */
const USED: Readonly<Record<string, number>> = { ledger: 17, atlas: 5, relay: 12, orbit: 20, lumen: 18, harbor: 21, quill: 6, "orbit-cache": 34, "lumen-cache": 27, "ledger-dev": 2, "ledger-invoice-export": 1 };
function connectionsAt({ slug, production }: Database, back: number) {
  const seed = numberOf(slug);
  const usual = USED[slug] ?? (production ? 2 + (seed % 5) : 1);
  // The release on Saturday started all sites again before the old ones had let go
  const twice = production && back >= 76 && back <= 77 ? 1.5 : 1;
  return Math.max(1, Math.round(usual * twice * (0.5 + 0.38 * wave(hourOfDay(back), 14) + 0.12 * hash(seed, back, 95))));
}
export const serverPage = (slug: string) => ({ view: "databases", item: slug, section: "server" });

interface Load {
  readonly server: DatabaseServer;
  readonly databases: readonly Database[];
  /** The share of its connections that are taken. */
  readonly hourly: Hourly;
  readonly whole: Measure;
  /** The hour in which it was fullest. */
  readonly peak: number;
}
function loadsOf({ history, period, scene }: Fleet, databases: readonly Database[]): readonly Load[] {
  const measure = measuring(period, history.hours);
  const end = Math.min(history.hours, PERIODS[period].buckets * PERIODS[period].hours);
  return serversIn(scene)
    .filter(({ status }) => status !== "Stopped")
    .map((server) => {
      const own = databases.filter((database) => database.server === server.slug);
      const taken = Float64Array.from({ length: HOURS }, (_, back) => own.reduce((all, database) => all + connectionsAt(database, back), 0) / server.limit);
      const hourly = (back: number) => taken[back];
      const whole = measure(server.slug, hourly, highest);
      return { server, databases: own, hourly, whole, peak: taken.subarray(0, end).indexOf(whole.total ?? 0) };
    })
    .sort((a, b) => (b.whole.total ?? 0) - (a.whole.total ?? 0));
}
const of = (measure: Measure, at?: number) => (at === undefined ? measure.total : measure.values[at]);
const say = (value: number | undefined) => (value === undefined ? "–" : value && value < 0.005 ? "<1%" : percent(value));

/** "1.4s", then in whole seconds. */
const long = (took: number) => (took < 9.95 ? `${took.toFixed(1)}s` : seconds(took));
interface Slow {
  readonly back: number;
  readonly took: number;
}
/** How often a query of a database takes over a second, in a hundred hours of a working day. */
const SLOW: Readonly<Record<string, number>> = { ledger: 84, lumen: 41, harbor: 22, relay: 9, orbit: 12, quill: 3, atlas: 2 };
/** How long the longest of them take, over the second. */
const LONGEST: Readonly<Record<string, number>> = { ledger: 13.4, lumen: 6.8, harbor: 4.4 };
/** The invoices of the month were made on Monday, in one query for each customer. */
const BATCHES = [
  { database: "ledger", back: 25, times: 23 },
  { database: "ledger", back: 24, times: 9 },
  { database: "lumen", back: 77, times: 11 },
  { database: "harbor", back: 401, times: 17 },
];
const slow = new Map<string, readonly Slow[]>();
function slowOf(database: Database): readonly Slow[] {
  const known = slow.get(database.slug);
  if (known) return known;
  const seed = numberOf(database.slug);
  const often = SLOW[database.slug] ?? (database.production && !isCache(database) ? seed % 5 : 0);
  const found: Slow[] = [];
  for (let back = 0; back < HOURS; back++) {
    const batch = BATCHES.find((entry) => entry.database === database.slug && entry.back === back)?.times ?? 0;
    const times = batch + Math.floor((often / 100) * (0.2 + 1.2 * wave(hourOfDay(back), 14)) + hash(seed, back, 96));
    for (let index = 0; index < times; index++) found.push({ back, took: 1 + (LONGEST[database.slug] ?? 1.9) * hash(seed, back, index, 97) ** 5 });
  }
  slow.set(database.slug, found);
  return found;
}
function slowRow({ history, period }: Fleet, databases: readonly Database[]): Track {
  const { span, buckets, hours } = PERIODS[period];
  const counted = counting(measuring(period, history.hours));
  const own = databases.map((database) => ({ database, queries: slowOf(database) }));
  const all = counted("slow", own.flatMap(({ queries }) => queries));
  const ends = bucketsOf(period);
  /** The one that took longest, in the period or in a bucket of it. */
  const longest = (queries: readonly Slow[], at?: number) => {
    const [from, to] = at === undefined ? [0, Math.min(history.hours, ends[0]![1] + 1) - 1] : ends[at]!;
    return queries.reduce((most, { back, took }) => (back >= from && back <= to ? Math.max(most, took) : most), 0);
  };
  const every = own.flatMap(({ queries }) => queries);
  return countedRow({
    id: "slow",
    label: "Slow queries",
    page: "Databases",
    all,
    change: tonedChange(all, "less"),
    words: (at) => ({ text: of(all, at) ? `Over a second, up to ${long(longest(every, at))}` : "None took over a second" }),
    sources: own.map(({ database, queries }) => ({ key: `database:${database.slug}`, name: database.slug, all: counted(database.slug, queries), to: { view: "databases", item: database.slug } })),
    notes: ({ key }, at) => {
      const took = longest(own.find(({ database }) => key === `database:${database.slug}`)!.queries, at);
      return took ? `up to ${long(took)}` : undefined;
    },
    many: "databases",
    summary: `${plural(all.total ?? 0, "query", "queries")} took over a second in ${span}, in ${buckets} parts of ${plural(hours, "hour")}.`,
  });
}

export function databaseRows(fleet: Fleet, databases: readonly Database[]): readonly Track[] {
  const { history, period, scene } = fleet;
  const loads = loadsOf(fleet, databases);
  const fullest = (at?: number) => loads.reduce<Load | undefined>((best, load) => ((of(load.whole, at) ?? -1) > (best ? (of(best.whole, at) ?? -1) : -1) ? load : best), undefined);
  const connections = (load: Load, at?: number) => count((of(load.whole, at) ?? 0) * load.server.limit);
  const taken = (load: Load, at?: number) => `${connections(load, at)} of ${count(load.server.limit)}`;
  const stopped = serversIn(scene).filter(({ status }) => status === "Stopped");
  const top = fullest();
  const share = top?.whole.total ?? 0;
  return [
    {
      id: "connections",
      label: "Fullest server",
      page: top?.server.slug ?? "Databases",
      ...(top && { to: serverPage(top.server.slug) }),
      value: (at) => say(fullest(at) && of(fullest(at)!.whole, at)),
      whose: (at) => fullest(at)?.server.slug,
      words: (at) => {
        const load = fullest(at);
        if (!load) return { text: "No server runs" };
        const words = `${taken(load, at)} connections`;
        return at === undefined ? { text: words, ...(share >= 0.9 && { tone: "warning" as const }) } : { text: words };
      },
      form: "lines",
      values: history.starts.map((_, at) => fullest(at) && of(fullest(at)!.whole, at)),
      parts: loads.map(({ server, whole }, index) => ({ key: `server:${server.slug}`, name: server.slug, values: whole.values, ...(index >= MORE_LINES && { quiet: true }) })),
      top: 1,
      marked: true,
      peak: percent,
      entries: (at?: number, pointed?: Pointed) => {
        // One that stands still is always named: it is why its databases do not answer
        const lines = Math.max(2, MORE_LINES + 1 - stopped.length);
        return [
          ...listed(
            loads.map((load) => ({ ...load.whole, load })),
            lines,
            pointed,
            ({ load }): Entry => ({ key: `server:${load.server.slug}`, name: load.server.slug, drawn: true, note: connections(load, at), more: `of ${count(load.server.limit)}`, value: say(of(load.whole, at)), to: serverPage(load.server.slug), tip: `${load.server.slug}, ${engineOf(load.server)} on ${load.server.nodeId}: ${taken(load, at)} connections${at === undefined ? `, fullest ${when(startOf(load.peak), NOW)}` : ""}` }),
            (rest) => ({ value: `≤ ${say(highest(rest.map(({ load }) => of(load.whole, at) ?? 0)))}` }),
            "servers",
          ),
          ...stopped.slice(0, 2).map(({ slug }): Entry => ({ key: `server:${slug}`, name: slug, value: "stopped", standing: "urgent", to: serverPage(slug), tip: `${slug} is stopped, so nothing in it answers` })),
        ];
      },
      summary: `Connections in ${PERIODS[period].span}: ${loads.map((load) => `${load.server.slug} at most ${taken(load)}, ${when(startOf(load.peak), NOW)}`).join("; ")}${stopped.length ? `. Stopped: ${stopped.map(({ slug }) => slug).join(", ")}` : ""}.`,
    },
    slowRow(fleet, databases),
  ];
}

/** Of one server: the databases that its connections are of come to its number. */
export function serverRows(fleet: Fleet, slug: string, all: readonly Database[]): readonly Track[] {
  const { history, period } = fleet;
  const load = loadsOf(fleet, all).find(({ server }) => server.slug === slug);
  if (!load) return [];
  const { server, databases, whole, peak, hourly } = load;
  /** A bucket's number is of its fullest hour, and so are its parts. */
  const hours = bucketsOf(period).map(([first, last], at) => {
    for (let back = first; back <= last; back++) if (hourly(back) === whole.values[at]) return back;
    return first;
  });
  const parts = databases.map((database) => ({ database, id: database.slug, total: connectionsAt(database, peak), before: undefined, values: hours.map((back, at) => (whole.values[at] === undefined ? undefined : connectionsAt(database, back))) })).sort((a, b) => b.total - a.total);
  const row = slowRow(fleet, databases);
  return [
    {
      id: "connections",
      label: "Connections",
      page: "Databases",
      value: (at) => count((of(whole, at) ?? 0) * server.limit),
      whose: () => `of ${count(server.limit)}`,
      words: (at) => ({ text: at === undefined ? start(when(startOf(peak), NOW)) : "" }),
      form: "lines",
      values: whole.values,
      parts: [
        { key: `server:${slug}`, name: slug, values: whole.values },
        ...parts.map(({ database, values }): Part => ({ key: `database:${database.slug}`, name: database.slug, values: values.map((value) => value && value / server.limit), quiet: true })),
      ],
      top: 1,
      marked: true,
      peak: percent,
      entries: (at, pointed) =>
        listed(
          parts,
          MORE_LINES,
          pointed,
          ({ database, ...part }): Entry => ({ key: `database:${database.slug}`, name: database.slug, value: count(of(part, at) ?? 0), to: { view: "databases", item: database.slug } }),
          (rest) => ({ value: count(rest.reduce((all, part) => all + (of(part, at) ?? 0), 0)) }),
          "databases",
        ),
      summary: `${slug} had at most ${count((whole.total ?? 0) * server.limit)} of ${count(server.limit)} connections, ${when(startOf(peak), NOW)}.`,
    },
    ...(databases.some((database) => !isCache(database)) ? [row] : []),
  ];
}
