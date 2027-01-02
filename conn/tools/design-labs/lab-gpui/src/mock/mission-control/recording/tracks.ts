// The rows of the Dashboard's recording. Each answers three questions: what it came to, when that was, and which
// projects, kinds, models or machines were behind it. `at` is a moment, a bucket of the period; without one a row
// speaks of the whole period.
import { BOARD_TASKS } from "../../tasksFixture";
import type { Place } from "../shared";
import { bucketsOf, PERIODS, startOf } from "./clock";
import type { History, Measure } from "./history";
import { fillingOf, NOW } from "./outlook";
import { aboutOf, bySeriousness, shortName, standingOf, whereOf, type Vulnerability } from "./safety";
import { changed, clock, count, longDay, percent, plural, seconds, start, tokens, toneOf, weekday, when } from "./words";

export type Values = readonly (number | undefined)[];

/** One of those behind a number. */
export interface Entry {
  /** The same thing has the same key in every row: a project's deployments and its visitors. */
  readonly key: string;
  readonly name: string;
  /** It has a line of its own in the chart. */
  readonly drawn?: boolean;
  readonly note?: string;
  /** What the note says further: the first to go. */
  readonly more?: string;
  /** The note is there as a whole or not at all: the name has its room first. So is every note with a number, which cut
   *  short says nothing. `false` is for a name in the note that has a number: an instance's may be cut. */
  readonly fits?: boolean;
  /** The note is what matters: the name gives way to it. */
  readonly firm?: boolean;
  /** What the note says is wrong. */
  readonly tone?: "warning";
  readonly value: string;
  /** The value is a state in words, that needs a person, a look or neither, or how long the note's is. */
  readonly standing?: "urgent" | "look" | "quiet" | "age";
  readonly to?: Place;
  /** What it does here, where it leads to no other place, and whether that is done. */
  readonly run?: () => void;
  readonly pressed?: boolean;
  readonly tip?: string;
  /** What else it stands for: a model for its provider. Pointing at one points at these too. */
  readonly of?: readonly string[];
}
/** The keys of what is pointed at. */
export type Pointed = readonly string[];
/** What a name's part of the chart is. */
export interface Part {
  readonly key: string;
  readonly name: string;
  readonly values: Values;
  /** Of a range, where it begins. */
  readonly low?: Values;
  /** It is drawn only while it is pointed at. */
  readonly quiet?: boolean;
}
export interface Words {
  readonly text: string;
  readonly change?: string;
  /** What needs a look, what is broken, or what is being worked on. */
  readonly tone?: "warning" | "bad" | "busy";
}
/** A second number, as large as the first: how many of them went wrong, or what is still to do. */
export interface Second {
  readonly count: (at?: number) => number | undefined;
  readonly words: (count: number) => string;
  /** In place of a zero. */
  readonly none: string;
  /** Red. */
  readonly bad?: boolean;
}
export interface Track {
  readonly id: string;
  readonly label: string;
  /** Without it the row stands on the page it would lead to. */
  readonly to?: Place | undefined;
  /** The name of the page that `to` leads to. */
  readonly page: string;
  /** What a press on its number does here, in words, and whether that is done. */
  readonly press?: { readonly label: string; readonly run: () => void; readonly pressed: boolean };
  readonly value: (at?: number) => string;
  /** The machine that the number is of, beside it, or what it is a part of. */
  readonly whose?: (at?: number) => string | undefined;
  readonly second?: Second;
  readonly change?: { readonly change: string; readonly tone: string };
  readonly words: (at?: number) => Words;
  /** Columns for what happened, a level for how many there are, a line per machine for how full, a range for how long
   *  something takes: a column up to the slowest, and a line in it at what is usual (`low`). */
  readonly form: "columns" | "level" | "lines" | "range";
  readonly values: Values;
  readonly low?: Values;
  /** For a range from next to nothing to very much: every tenfold is as long, and these heights have a name. */
  readonly scale?: readonly { readonly value: number; readonly words: string }[];
  /** The red part of it. */
  readonly bad?: Values;
  readonly parts: readonly Part[];
  /** The top of the scale. Without it the highest value is. */
  readonly top?: number;
  /** The scale goes up to this at least, so that one of two does not fill half of it. */
  readonly least?: number;
  /** Its highest point has a dot: `words` says when that was. */
  readonly marked?: boolean;
  /** A value in words: the highest is written at its place. */
  readonly peak: (value: number) => string;
  /** Without it the row has no names, and with no names in any row the charts have their room. */
  readonly entries?: (at?: number, pointed?: Pointed) => readonly Entry[];
  /** What it says to who does not see it. */
  readonly summary: string;
}

export const sumOf = (values: readonly (number | undefined)[]) => values.reduce<number>((sum, value) => sum + (value ?? 0), 0);
const of = (measure: Measure, at?: number) => (at === undefined ? measure.total : measure.values[at]);
const say = (value: number | undefined, words: (value: number) => string) => (value === undefined ? "–" : words(value));

/** The first ones by name, and the others as one. The one that is `pointed` at elsewhere takes the others' place. */
export function listed<Item extends Measure>(
  items: readonly Item[],
  lines: number,
  pointed: Pointed | undefined,
  entry: (item: Item) => Entry,
  others: (rest: readonly Item[]) => Omit<Entry, "key" | "name">,
  many: string,
): readonly Entry[] {
  if (items.length <= lines) return items.map(entry);
  const rest = items.slice(lines - 1);
  const own = rest.map(entry).find(({ key }) => pointed?.includes(key));
  if (own) return [...items.slice(0, lines - 1).map(entry), own];
  return [...items.slice(0, lines - 1).map(entry), { key: "others", name: `${rest.length} others`, tip: `${rest.length} other ${many}`, ...others(rest) }];
}

const LINES = 3;
export const MORE_LINES = 4;
/** Vulnerabilities by name, over the line with the others. */
const NAMED = 3;
const UPDATE_PAGES = { machines: "nodes", tools: "nodes", projects: "projects", instances: "instances" } as const;
/** How many tasks a lane of the board has. */
const lane = (name: string) => BOARD_TASKS.filter((task) => task.lane === name).length;

/** `away` are the machines that nothing measures, and why. */
export function tracksOf(history: History, away: readonly { readonly id: string; readonly name: string; readonly why: string }[]): readonly Track[] {
  const { tasks, taskProjects, live, projects, lead, operations, failed, kinds, machines, peaks, open, urgent, updates, updateKinds, behind, safety, visitors, sites, unread } = history;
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
      entries: (at: number | undefined, pointed: Pointed | undefined, note: (item: Measure) => Partial<Entry>): readonly Entry[] => [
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

  const onBoard = history.from ? "1 in progress, none waiting" : `${lane("In progress")} in progress, ${lane("To do")} waiting`;
  /** The hour that a bucket ends with, and the one of the last lookup. */
  const instants = bucketsOf(history.period).map(([first]) => first);
  const latest = safety.lookedUp;
  const isOpen = (item: Vulnerability, back: number) => back >= latest && !["fixed", undefined].includes(standingOf(item, back));
  const standing = (which: string, at?: number) => {
    const back = at === undefined ? latest : instants[at]!;
    return back < latest ? 0 : safety.vulnerabilities.filter((item) => standingOf(item, back) === which).length;
  };
  /** The most serious first. Where none is left, those that were fixed last. */
  const known = open.total === undefined ? [] : safety.vulnerabilities.filter((item) => isOpen(item, latest)).sort(bySeriousness(latest));
  const worst = known.length ? known : safety.vulnerabilities.filter((item) => standingOf(item, latest) === "fixed").sort((a, b) => a.gone! - b.gone!).slice(0, NAMED);
  /** One more has the others' line to itself. */
  const names = worst.slice(0, worst.length === NAMED + 1 ? NAMED + 1 : NAMED);
  function advisories(at?: number): readonly Entry[] {
    const back = at === undefined ? latest : instants[at]!;
    const said = (item: Vulnerability) => (back < latest ? undefined : standingOf(item, back));
    // The others are those of the same moment, which may be gone by now
    const named = new Set(names);
    const rest = safety.vulnerabilities.filter((item) => isOpen(item, back) && !named.has(item));
    const forYou = rest.filter((item) => said(item) === "needs you").length;
    return [
      ...names.map(
        (item): Entry => ({
          key: `advisory:${item.id}`,
          name: shortName(item),
          note: whereOf(item),
          value: said(item) ?? "–",
          standing: said(item) === "needs you" ? "urgent" : "quiet",
          to: item.places[0]!.to,
          tip: aboutOf(item, back),
        }),
      ),
      ...(rest.length
        ? [
            {
              key: "others",
              name: `${count(rest.length)} others`,
              value: forYou ? `${count(forYou)} ${forYou === 1 ? "needs" : "need"} you` : "nothing to do",
              standing: forYou ? ("urgent" as const) : ("quiet" as const),
              to: { view: "projects" },
              tip: `${(["being fixed", "no fix yet", "accepted", "can wait"] as const)
                .map((which) => `${count(rest.filter((item) => said(item) === which).length)} ${which}`)
                .join(", ")}${safety.entries ? `. All of them in ${count(safety.entries.affected)} of ${count(safety.entries.all)} package entries` : ""}`,
            },
          ]
        : []),
    ];
  }

  return [
    {
      id: "tasks",
      label: "Tasks finished",
      to: { view: "tasks" },
      page: "Tasks",
      value: (at) => say(of(tasks, at), count),
      change: tonedChange(tasks, "more"),
      words: (at) => ({ text: at === undefined ? onBoard : "" }),
      form: "columns",
      values: tasks.values,
      parts: taskProjects.map((item) => ({ key: `project:${item.id}`, name: item.id, values: item.values })),
      peak: count,
      entries: (at, pointed) =>
        listed(
          taskProjects,
          LINES,
          pointed,
          (item) => ({ key: `project:${item.id}`, name: item.id, value: say(of(item, at), count), to: { view: "tasks" }, ...(at === undefined && { note: changed(item.total, item.before) }) }),
          (rest) => ({ value: count(sumOf(rest.map((item) => of(item, at)))), to: { view: "tasks" } }),
          "projects",
        ),
      summary: `${plural(tasks.total ?? 0, "task")} finished in ${span}, most of ${taskProjects.slice(0, 2).map((item) => `${item.id} (${count(item.total!)})`).join(" and ")}. ${onBoard}.`,
    },
    {
      id: "operations",
      label: "Operations",
      to: { view: "operations", section: "failed" },
      page: "Operations",
      value: (at) => say(of(operations, at), count),
      second: { count: (at) => of(failed, at), words: () => "failed", none: "none failed", bad: true },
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
      bad: failed.values,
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
      id: "vulnerabilities",
      label: "Vulnerabilities",
      to: known[0]?.places[0]?.to ?? { view: "projects" },
      page: known[0] ? `${known[0].places[0]!.name}, where the most serious one is` : "Projects",
      value: (at) => say(of(open, at), count),
      second: { count: (at) => (of(open, at) ? of(urgent, at) : undefined), words: (many) => (many === 1 ? "needs you" : "need you"), none: "none needs you", bad: true },
      words: (at) => {
        if (latest && at === undefined) return { text: `Looked up ${weekday(startOf(latest))} ${clock(startOf(latest))}`, tone: "warning" };
        if (at === undefined && !open.total && worst[0]) return { text: `Last one fixed ${when(startOf(worst[0].gone!), NOW)}` };
        const fixing = standing("being fixed", at);
        return fixing ? { text: `${count(fixing)} being fixed`, ...(at === undefined && { tone: "busy" as const }) } : { text: "" };
      },
      form: "level",
      values: open.values,
      bad: urgent.values,
      parts: names.map((item) => ({ key: `advisory:${item.id}`, name: shortName(item), values: instants.map((back) => (isOpen(item, back) ? 1 : undefined)) })),
      peak: count,
      entries: (at) => advisories(at),
      summary: `${plural(open.total ?? 0, "known vulnerability", "known vulnerabilities")}, ${count(urgent.total ?? 0)} of them for you: ${names.map((item) => `${shortName(item)} in ${whereOf(item)}, ${standingOf(item, latest)}`).join("; ")}.`,
    },
    {
      id: "updates",
      label: "Updates by Orbit",
      to: { view: "nodes" },
      page: "Nodes",
      value: (at) => say(of(updates, at), count),
      second: { count: (at) => of(behind, at), words: () => "behind", none: "none behind" },
      words: (at) => {
        const [first, ...more] = safety.restarts;
        if (at !== undefined || !first) return { text: "" };
        return { text: more.length ? `${more.length + 1} machines to restart` : `${first} needs a restart`, tone: "warning" };
      },
      form: "columns",
      values: updates.values,
      parts: updateKinds.map((item) => ({ key: `updated:${item.id}`, name: item.id, values: item.values })),
      peak: count,
      entries: (at) =>
        updateKinds.map((item) => {
          const { of: all, oldest } = safety.behind[item.id];
          const late = of(item.behind, at);
          return {
            key: `updated:${item.id}`,
            name: item.id,
            // Reads on from the name: "tools 7 of 19 behind 26 days"
            ...(late === undefined
              ? { value: "–" }
              : !late
                ? { value: "none behind", standing: "quiet" as const }
                : at === undefined
                  ? { note: `${count(late)} of ${count(all)} behind`, firm: true, value: plural(oldest, "day"), standing: "age" as const }
                  : { value: `${count(late)} behind` }),
            to: { view: UPDATE_PAGES[item.id] },
            tip: `${plural(item.total ?? 0, "update")} of ${item.id} in ${span}. ${late ? `${plural(late, item.id.slice(0, -1))} behind, the oldest for ${plural(oldest, "day")}` : "None is behind"}`,
          };
        }),
      summary: `Orbit made ${plural(updates.total ?? 0, "update")} in ${span}. Behind are ${updateKinds.map((item) => `${count(item.behind.total ?? 0)} of ${count(safety.behind[item.id].of)} ${item.id}`).join(", ")}. ${safety.restarts.length ? `${safety.restarts.join(", ")} ${safety.restarts.length === 1 ? "waits" : "wait"} for a restart.` : "No machine waits for a restart."}`,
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
    {
      id: "deployments",
      label: "Production deployments",
      to: { view: "instances" },
      page: "Instances",
      value: (at) => say(of(live, at), count),
      change: tonedChange(live, "more"),
      words: (at) => {
        const took = of(lead, at);
        return took === undefined ? { text: "Nothing went live" } : { text: `${seconds(took)} after the merge`, ...(at === undefined && { change: changed(lead.total, lead.before) }) };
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
          (item) => {
            const took = of(item.lead, at);
            return {
              key: `project:${item.id}`,
              name: item.id,
              value: say(of(item, at), count),
              to: project(item.id),
              ...(took !== undefined && { note: `in ${seconds(took)}`, tip: `Half of ${item.id}’s were live within ${seconds(took)} of the merge, ${seconds(of(item.waited, at)!)} of it waiting to start` }),
            };
          },
          (rest) => ({ value: count(sumOf(rest.map((item) => of(item, at)))), to: { view: "instances" } }),
          "projects",
        ),
      summary: `${plural(live.total ?? 0, "deployment")} went live in ${span}, half of them within ${say(lead.total, seconds)} of the merge, most of ${projects.slice(0, 2).map((item) => `${item.id} (${count(item.total!)})`).join(" and ")}.`,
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
        const finished = of(tasks, at);
        return { text: finished ? `${plural(finished, "task")} finished` : "No task finished" };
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
  ];
}
export function tonedChange(measure: Measure, better: "more" | "less") {
  const change = changed(measure.total, measure.before);
  return { change, tone: toneOf(change, better) };
}

/** A row's number in words, with its second one and whose it is. */
export function spokenOf({ value, second, whose, form, words }: Track, at: number) {
  const more = second?.count(at);
  return [value(at), more && `${count(more)} ${second!.words(more)}`, whose?.(at), form === "range" && words(at).text].filter(Boolean).join(", ");
}

/** A moment by name: "Sat 26 Dec, 09:00–12:00". The last one still runs. */
export function momentOf({ period, starts }: History, at: number) {
  const start = starts[at]!;
  const last = at === starts.length - 1;
  if (period === "30d") return last ? "Today, so far" : longDay(start);
  const time = (value: number) => new Date(value).toISOString().slice(11, 16);
  const end = last ? "now" : time(start + (period === "7d" ? 3 : 1) * 3_600_000);
  return `${longDay(start)}, ${time(start)}–${end}`;
}
