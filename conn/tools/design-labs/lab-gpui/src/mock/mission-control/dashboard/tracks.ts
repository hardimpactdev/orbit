// The rows of the Dashboard's recording. Each answers three questions: what it came to, when that was, and which
// projects, kinds, models or machines were behind it. `at` is a moment, a bucket of the period; without one a row
// speaks of the whole period.
import type { Place } from "../shared";
import { PERIODS, startOf } from "./clock";
import type { History, Measure } from "./history";
import { fillingOf, NOW } from "./outlook";
import { changed, count, longDay, percent, plural, seconds, start, tokens, toneOf, when } from "./words";

export type Values = readonly (number | undefined)[];

/** One of those behind a number. */
export interface Entry {
  /** The same thing has the same key in every row: a project's deployments and its visitors. */
  readonly key: string;
  readonly name: string;
  /** It has a line of its own in the chart. */
  readonly drawn?: boolean;
  readonly note?: string;
  /** What the note says is wrong. */
  readonly tone?: "warning";
  readonly value: string;
  readonly to?: Place;
  readonly tip?: string;
}
/** What a name's part of the chart is. */
export interface Part {
  readonly key: string;
  readonly name: string;
  readonly values: Values;
}
export interface Words {
  readonly text: string;
  readonly change?: string;
  readonly tone?: "warning";
}
export interface Track {
  readonly id: string;
  readonly label: string;
  readonly to: Place;
  /** The name of the page that `to` leads to. */
  readonly page: string;
  readonly value: (at?: number) => string;
  /** The machine that the number is of, beside it. */
  readonly whose?: (at?: number) => string | undefined;
  /** How many of them went wrong: a second number, in red. */
  readonly wrong?: (at?: number) => number;
  readonly change?: { readonly change: string; readonly tone: string };
  readonly words: (at?: number) => Words;
  /** Columns for what happened, a line for how long, a line per machine for how full. */
  readonly form: "columns" | "line" | "lines";
  readonly values: Values;
  /** The part of the columns that failed. */
  readonly failed?: Values;
  readonly parts: readonly Part[];
  /** The top of the scale. Without it the highest value is. */
  readonly top?: number;
  /** Its highest point has a dot: `words` says when that was. */
  readonly marked?: boolean;
  /** A value in words: the highest is written at its place. */
  readonly peak: (value: number) => string;
  readonly entries: (at?: number, pointed?: string) => readonly Entry[];
  /** What it says to who does not see it. */
  readonly summary: string;
}

const sumOf = (values: readonly (number | undefined)[]) => values.reduce<number>((sum, value) => sum + (value ?? 0), 0);
const of = (measure: Measure, at?: number) => (at === undefined ? measure.total : measure.values[at]);
const say = (value: number | undefined, words: (value: number) => string) => (value === undefined ? "–" : words(value));

/** The first ones by name, and the others as one. The one that is `pointed` at elsewhere takes the others' place. */
function listed<Item extends Measure>(
  items: readonly Item[],
  lines: number,
  pointed: string | undefined,
  entry: (item: Item) => Entry,
  others: (rest: readonly Item[]) => Omit<Entry, "key" | "name">,
  many: string,
): readonly Entry[] {
  if (items.length <= lines) return items.map(entry);
  const rest = items.slice(lines - 1);
  const own = rest.map(entry).find(({ key }) => key === pointed);
  if (own) return [...items.slice(0, lines - 1).map(entry), own];
  return [...items.slice(0, lines - 1).map(entry), { key: "others", name: `${rest.length} others`, tip: `${rest.length} other ${many}`, ...others(rest) }];
}

export const LINES = 3;
export const MORE_LINES = 4;

/** `away` are the machines that nothing measures, and why. */
export function tracksOf(history: History, away: readonly { readonly id: string; readonly name: string; readonly why: string }[]): readonly Track[] {
  const { live, projects, merged, lead, waited, took, operations, failed, kinds, machines, peaks, visitors, sites, unread } = history;
  const project = (id: string): Place => ({ view: "instances", item: `${id}-production` });
  /** The share of the operations that failed, in this period or the one before. */
  const failing = (when: "total" | "before") => (operations[when] && failed[when] !== undefined ? percent(failed[when] / operations[when]) : undefined);
  const { span } = PERIODS[history.period];

  /** Machines by how full they were, the fullest first. */
  const load = (key: "cpu" | "memory" | "disk") => {
    const measures = machines.map((machine) => machine[key]).sort((a, b) => (b.total ?? 0) - (a.total ?? 0));
    const fullest = (at?: number) =>
      measures.reduce<Measure | undefined>((best, item) => ((of(item, at) ?? -1) > (best ? (of(best, at) ?? -1) : -1) ? item : best), undefined);
    /** In a large fleet those that are not measured count with the others. */
    const large = measures.length + away.length > MORE_LINES;
    return {
      measures,
      fullest,
      values: history.starts.map((_, at) => fullest(at)?.values[at]),
      entries: (at: number | undefined, pointed: string | undefined, note: (item: Measure) => Partial<Entry>): readonly Entry[] => [
        ...listed(
          measures,
          MORE_LINES,
          pointed,
          (item) => ({ key: `node:${item.id}`, name: item.id, drawn: true, value: say(of(item, at), percent), to: { view: "nodes", item: item.id }, ...note(item) }),
          (rest) => ({ ...(away.length > 0 && { note: `${away.length} ${away[0]!.why}` }), value: `≤ ${say(rest.reduce<number | undefined>((most, item) => Math.max(most ?? 0, of(item, at) ?? 0), undefined), percent)}`, to: { view: "nodes" } }),
          "machines",
        ),
        ...(large ? [] : away).map(({ id, name, why }): Entry => ({ key: `node:${id}`, name, note: why, value: "–", to: { view: "nodes", item: id }, tip: `${name} is ${why}, so nothing measures it` })),
      ],
      parts: measures.map((item): Part => ({ key: `node:${item.id}`, name: item.id, values: item.values })),
    };
  };
  const capacity = (key: "cpu" | "memory", label: string): Track => {
    const { measures, fullest, values, entries, parts } = load(key);
    const words = (at?: number): Words => {
      const item = fullest(at);
      return { text: !item ? "Not measured" : at === undefined ? start(when(startOf(peaks[key][item.id]!), NOW)) : "" };
    };
    return {
      id: key,
      label,
      to: { view: "nodes" },
      page: "Nodes",
      value: (at) => say(fullest(at) && of(fullest(at)!, at), percent),
      whose: (at) => fullest(at)?.id,
      words,
      form: "lines",
      values,
      parts,
      top: 1,
      marked: true,
      peak: percent,
      entries: (at, pointed) => entries(at, pointed, () => ({})),
      summary: `${label} in ${span}: ${measures.map((item) => `${item.id} at most ${say(item.total, percent)}, ${when(startOf(peaks[key][item.id]!), NOW)}`).join("; ")}.`,
    };
  };

  const disk = load("disk");
  const filling = (id: string) => {
    const machine = machines.find((item) => item.id === id)!;
    return fillingOf(machine.disk.total ?? 0, machine.size, machine.daily);
  };
  /** The disk that is full first, which need not be the fullest. */
  const next = [...disk.measures].filter((item) => item.total !== undefined).sort((a, b) => filling(a.id).days - filling(b.id).days)[0];

  const gained = [...sites]
    .filter((site) => site.before)
    .map((site) => ({ site, by: site.total! - site.before! }))
    .sort((a, b) => Math.abs(b.by) - Math.abs(a.by))[0];

  return [
    {
      id: "live",
      label: "Went live",
      to: { view: "instances" },
      page: "Instances",
      value: (at) => say(of(live, at), count),
      change: tonedChange(live, "more"),
      words: (at) => {
        const tasks = of(merged, at);
        return tasks === undefined ? { text: "" } : { text: `${plural(tasks, "task")} merged`, ...(at === undefined && { change: changed(merged.total, merged.before) }) };
      },
      form: "columns",
      values: live.values,
      parts: projects.map((item) => ({ key: `project:${item.id}`, name: item.id, values: item.values })),
      peak: count,
      entries: (at, pointed) =>
        listed(
          projects,
          LINES,
          pointed,
          (item) => ({ key: `project:${item.id}`, name: item.id, value: say(of(item, at), count), to: project(item.id), ...(at === undefined && { note: changed(item.total, item.before) }) }),
          (rest) => ({ value: count(sumOf(rest.map((item) => of(item, at)))), to: { view: "instances" } }),
          "projects",
        ),
      summary: `${plural(live.total ?? 0, "deployment")} went live in ${span}, most of ${projects.slice(0, 2).map((item) => `${item.id} (${count(item.total!)})`).join(" and ")}.`,
    },
    {
      id: "lead",
      label: "From merge to live",
      to: { view: "tasks" },
      page: "Tasks",
      value: (at) => say(of(lead, at), seconds),
      change: tonedChange(lead, "less"),
      words: (at) => {
        const deployments = of(live, at) ?? 0;
        return { text: !deployments ? "Nothing went live" : deployments === 1 ? "One deployment" : at === undefined ? "Half were faster" : `Middle of ${count(deployments)}` };
      },
      form: "line",
      values: lead.values,
      parts: [
        { key: "waited", name: "Waiting to start", values: waited.values },
        { key: "took", name: "Deploying", values: took.values },
      ],
      peak: seconds,
      entries: (at) => [
        { key: "waited", name: "Waiting to start", value: say(of(waited, at), seconds), to: { view: "tasks" } },
        { key: "took", name: "Deploying", value: say(of(took, at), seconds), to: { view: "operations" } },
      ],
      summary: `From merge to live took ${say(lead.total, seconds)} in the middle case: ${say(waited.total, seconds)} waiting and ${say(took.total, seconds)} deploying.`,
    },
    {
      id: "operations",
      label: "Operations",
      to: { view: "operations", section: "failed" },
      page: "Operations",
      value: (at) => say(of(operations, at), count),
      wrong: (at) => of(failed, at) ?? 0,
      words: (at) => {
        if (!of(operations, at)) return { text: "None ran" };
        if (at !== undefined) return { text: "" };
        const was = failing("before");
        // "None failed" is said beside the number
        if (!failed.total) return { text: failed.before ? `Was ${was}` : "" };
        return { text: `${failing("total")} of them${was ? `, was ${was}` : ""}` };
      },
      form: "columns",
      values: operations.values,
      failed: failed.values,
      parts: [],
      peak: count,
      entries: (at, pointed) => [
        // Says what the times under it are: its parts
        { key: "together", name: "Took in all", value: seconds(sumOf(kinds.map((item) => of(item, at)))) },
        ...listed(
          kinds,
          LINES,
          pointed,
          (item) => {
            const wrong = of(item.failures, at);
            return { key: `kind:${item.id}`, name: item.id, ...(wrong && { note: `${count(wrong)} failed` }), value: say(of(item, at), seconds), to: { view: "operations" }, tip: `${item.id} took ${say(of(item, at), seconds)} in all` };
          },
          (rest) => {
            const wrong = sumOf(rest.map((item) => of(item.failures, at)));
            return { ...(wrong && { note: `${count(wrong)} failed` }), value: seconds(sumOf(rest.map((item) => of(item, at)))), to: { view: "operations" } };
          },
          "kinds",
        ),
      ],
      summary: `${count(failed.total ?? 0)} of ${plural(operations.total ?? 0, "operation")} failed in ${span}. ${kinds[0] ? `${kinds[0].id} took most time, ${seconds(kinds[0].total!)}.` : ""}`,
    },
    {
      id: "tokens",
      label: "Tokens spent",
      to: { view: "tasks" },
      page: "Tasks",
      value: (at) => say(of(history.tokens, at), tokens),
      change: { change: changed(history.tokens.total, history.tokens.before), tone: "neutral" },
      words: (at) => {
        if (at === undefined) return history.perTask ? { text: `${history.perTask.value} per task`, change: history.perTask.change } : { text: "" };
        const tasks = of(merged, at);
        return { text: tasks ? `${plural(tasks, "task")} merged` : "No task merged" };
      },
      form: "columns",
      values: history.tokens.values,
      parts: history.models.map((item) => ({ key: `model:${item.id}`, name: item.id, values: item.values })),
      peak: tokens,
      entries: (at, pointed) =>
        listed(
          history.models,
          LINES,
          pointed,
          (item) => ({ key: `model:${item.id}`, name: item.id, value: say(of(item, at), tokens), to: { view: "ai-router", item: item.provider }, ...(at === undefined && { note: changed(item.total, item.before) }) }),
          (rest) => ({ value: tokens(sumOf(rest.map((item) => of(item, at)))), to: { view: "ai-router" } }),
          "models",
        ),
      summary: `${say(history.tokens.total, tokens)} tokens in ${span}: ${history.models.map((item) => `${item.id} ${tokens(item.total!)}`).join(", ")}.`,
    },
    capacity("cpu", "Busiest CPU"),
    capacity("memory", "Fullest memory"),
    {
      id: "disk",
      label: "Fullest disk",
      to: { view: "nodes" },
      page: "Nodes",
      value: (at) => say(disk.fullest(at) && of(disk.fullest(at)!, at), percent),
      whose: (at) => disk.fullest(at)?.id,
      words: (at) => {
        if (at !== undefined || !next) return { text: disk.fullest(at) ? "" : "Not measured" };
        const { words, soon } = filling(next.id);
        return { text: next.id === disk.fullest()?.id ? start(words) : `${next.id} ${words}`, ...(soon && { tone: "warning" as const }) };
      },
      form: "lines",
      values: disk.values,
      parts: disk.parts,
      top: 1,
      peak: percent,
      entries: (at, pointed) =>
        disk.entries(at, pointed, (item) => {
          if (at !== undefined || item.total === undefined) return {};
          const machine = machines.find(({ id }) => id === item.id)!;
          const { left, soon } = filling(item.id);
          return { note: left, ...(soon && { tone: "warning" as const }), tip: `${item.id} gains ${machine.daily.toFixed(1)} GiB a day, by its past week` };
        }),
      summary: `Disks now: ${disk.measures.map((item) => `${item.id} ${say(item.total, percent)}, ${filling(item.id).words}`).join("; ")}.`,
    },
    {
      id: "visitors",
      label: "Visitors",
      to: { view: "instances" },
      page: "Instances",
      value: (at) => say(of(visitors, at), count),
      change: tonedChange(visitors, "more"),
      words: (at) => {
        if (at !== undefined || !gained) return { text: "" };
        return { text: `${gained.site.id} ${gained.by < 0 ? "lost" : "gained"} ${count(Math.abs(gained.by))}` };
      },
      form: "columns",
      values: visitors.values,
      parts: sites.map((item) => ({ key: `project:${item.id}`, name: item.id, values: item.values })),
      peak: count,
      entries: (at, pointed) => {
        const lines = MORE_LINES + 1 - unread.length;
        return [
          ...listed(
            sites,
            lines,
            pointed,
            (item) => ({ key: `project:${item.id}`, name: item.id, value: say(of(item, at), count), to: project(item.id), ...(at === undefined && { note: changed(item.total, item.before) }) }),
            (rest) => ({ value: count(sumOf(rest.map((item) => of(item, at)))), to: { view: "instances" } }),
            "sites",
          ),
          ...unread.map((id): Entry => ({ key: `project:${id}`, name: id, note: "not read", value: "–", to: project(id), tip: "Plausible did not answer within 10 seconds" })),
        ];
      },
      summary: `${say(visitors.total, count)} visitors in ${span}: ${sites.map((item) => `${item.id} ${count(item.total!)}`).join(", ")}.`,
    },
  ];
}
function tonedChange(measure: Measure, better: "more" | "less") {
  const change = changed(measure.total, measure.before);
  return { change, tone: toneOf(change, better) };
}

/** A row's number in words, with what went wrong and whose it is. */
export const spokenOf = ({ value, wrong, whose }: Track, at: number) => [value(at), wrong?.(at) && `${count(wrong(at))} failed`, whose?.(at)].filter(Boolean).join(", ");

/** A moment by name: "Sat 26 Dec, 09:00–12:00". The last one still runs. */
export function momentOf({ period, starts }: History, at: number) {
  const start = starts[at]!;
  const last = at === starts.length - 1;
  if (period === "30d") return last ? "Today, so far" : longDay(start);
  const time = (value: number) => new Date(value).toISOString().slice(11, 16);
  const end = last ? "now" : time(start + (period === "7d" ? 3 : 1) * 3_600_000);
  return `${longDay(start)}, ${time(start)}–${end}`;
}
