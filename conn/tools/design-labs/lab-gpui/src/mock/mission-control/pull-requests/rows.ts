// The overview that is recommended: how many are open and what holds them, how many were merged, and how long that took
// and where the time went.
import { PERIODS } from "../recording/clock";
import { countedRow, of } from "../recording/counted";
import { tonedChange, type Entry, type Track } from "../recording/tracks";
import { count, plural } from "../recording/words";
import { VIEWER, type Pull } from "./fixture";
import { lasting, oldestOf, type Counted } from "./measures";
import { GROUPS, isOpen, reasonOf, REASONS, type Reason } from "./reasons";

/** What a name or a number narrows the list to. */
export interface Choice {
  /** A reason or a group of them, or `closed` for what was merged in the period. */
  readonly view: string;
  readonly project?: string;
  readonly author?: string;
  /** Only those that took at least so many minutes, the slowest first. */
  readonly slow?: number;
}
export interface Chosen {
  readonly is: (choice: Choice) => boolean;
  readonly choose: (choice: Choice) => void;
  /** A moment that was chosen: who merged most then comes first. */
  readonly moment?: number | undefined;
}
export const slugOf = (project: string) => project.toLowerCase().replaceAll(" ", "-");
const AGO = { "24h": "a day ago", "7d": "a week ago", "30d": "30 days ago" } as const;

export const pressed = ({ is, choose }: Chosen, choice: Choice, what: string): Pick<Entry, "run" | "pressed" | "tip"> => ({
  run: () => choose(choice),
  pressed: is(choice),
  tip: is(choice) ? "Shows all again" : `${what}. Shows only these`,
});
/** The same for a row's number. */
export const press = ({ is, choose }: Chosen, choice: Choice, label: string): NonNullable<Track["press"]> => ({ label: is(choice) ? "Shows all again" : label, run: () => choose(choice), pressed: is(choice) });

function openRow(pulls: readonly Pull[], { open, history }: Counted, chosen: Chosen): Track {
  const now = pulls.filter(isOpen);
  const held = (reasons: readonly Reason[]) => now.filter((pr) => reasons.includes(reasonOf(pr)));
  const stuck = held(GROUPS.stuck.reasons).length;
  const last = history.starts.length - 1;
  /** What held them is known of now only. */
  const isNow = (at?: number) => at === undefined || at === last;
  const lines = [
    { view: "checks-failed", name: REASONS["checks-failed"], own: held(["checks-failed"]), bad: true },
    { view: "conflicts", name: REASONS.conflicts, own: held(["conflicts"]), bad: true },
    { view: "ready", name: REASONS.ready, own: held(["ready"]) },
    { view: "review", name: REASONS.review, own: held(["review"]) },
    { view: "on-the-way", name: GROUPS["on-the-way"].label, own: held(GROUPS["on-the-way"].reasons) },
  ].filter(({ own }) => own.length);
  const way = GROUPS["on-the-way"].reasons.map((reason) => ({ reason, many: held([reason]).length })).filter(({ many }) => many);
  return {
    id: "open",
    label: "Open",
    page: "Pull requests",
    value: (at) => (of(open, at) === undefined ? "–" : count(of(open, at)!)),
    second: { count: (at) => (isNow(at) && now.length ? stuck : undefined), words: () => "stuck", none: "none stuck", bad: true },
    words: (at) => ({ text: at !== undefined ? "" : open.before === undefined ? "" : `${open.before ? count(open.before) : "None"} ${AGO[history.period]}` }),
    ...(stuck && { press: press(chosen, { view: "stuck" }, "Shows the stuck ones in the list") }),
    form: "level",
    values: open.values,
    parts: [],
    peak: count,
    entries: (at) =>
      lines.map(({ view, name, own, bad }): Entry => {
        const asks = view === "review" ? own.filter(({ reviewers }) => reviewers.includes(VIEWER)).length : 0;
        const split = view === "on-the-way" ? way.map(({ reason, many }) => `${count(many)} ${ON_THE_WAY[reason as keyof typeof ON_THE_WAY]}`).join(", ") : `The oldest is open for ${lasting(oldestOf(own))}`;
        return {
          key: `reason:${view}`,
          name,
          ...(isNow(at) ? { value: count(own.length), ...(bad && { standing: "urgent" as const }), ...(asks ? { note: `${count(asks)} ${asks === 1 ? "asks" : "ask"} you`, tone: "warning" as const } : view !== "on-the-way" && { note: `oldest ${lasting(oldestOf(own))}` }) } : { value: "–" }),
          ...pressed(chosen, { view }, split),
        };
      }),
    summary: `${plural(now.length, "pull request")} open, ${count(open.before ?? 0)} ${AGO[history.period]}. ${lines.map(({ name, own }) => `${name}: ${count(own.length)}`).join(". ")}.`,
  };
}
const ON_THE_WAY = { "changes-requested": "with changes requested", "in-progress": "in their checks", queued: "in the merge queue", draft: "drafts" } as const;

/** In place of what is not known yet. */
const FROM_NOW = { text: "Known from now on" };
function mergedRow({ opened, merged, closed, history, fresh }: Counted, single: boolean, chosen: Chosen): Track {
  const { span } = PERIODS[history.period];
  const all = merged.every.all;
  // Of one project it is told who, of several where
  const groups = single ? merged.callers : merged.commands;
  const keyOf = (id: string) => (single ? `author:${id}` : `project:${slugOf(id)}`);
  const choiceOf = (id: string): Choice => ({ view: "closed", ...(single ? { author: id } : { project: id }) });
  const row = countedRow({
    id: "merged",
    label: "Merged",
    page: "Pull requests",
    all,
    // Fewer are no fault
    change: { ...tonedChange(all, "more"), tone: "neutral" },
    words: (at) => fresh ? FROM_NOW : ({ text: of(opened.every.all, at) ? `${count(of(opened.every.all, at)!)} opened` : "None opened" }),
    sources: groups.map((group) => ({ key: keyOf(group.id), name: single ? group.id : slugOf(group.id), all: group.all })),
    chosen: chosen.moment,
    many: single ? "authors" : "projects",
    summary: `${plural(all.total ?? 0, "pull request")} merged in ${span}, ${count(opened.every.all.total ?? 0)} opened and ${count(closed)} closed without a merge. Most: ${[...groups].sort((a, b) => b.all.total! - a.all.total!).slice(0, 3).map((group) => `${group.id} ${count(group.all.total!)}`).join(", ")}.`,
  });
  return {
    ...row,
    ...(fresh && { value: () => "–", change: { change: "", tone: "neutral" } }),
    ...(all.total && { press: press(chosen, { view: "closed" }, "Shows the merged ones in the list") }),
    entries: (at, pointed) =>
      row.entries!(at, pointed).map((entry): Entry => {
        const group = groups.find(({ id }) => keyOf(id) === entry.key);
        return group ? { ...entry, ...pressed(chosen, choiceOf(group.id), `${plural(group.all.total!, "merge")}, usually within ${lasting(group.usual.total!)}`) } : entry;
      }),
  };
}

function timeRow(pulls: readonly Pull[], { merged: { every, commands }, stages, history, fresh }: Counted, chosen: Chosen): Track {
  const { span } = PERIODS[history.period];
  const time = (value: number | undefined) => (value === undefined ? "–" : lasting(value));
  const now = (reasons: readonly Reason[]) => pulls.filter((pr) => isOpen(pr) && reasons.includes(reasonOf(pr))).length;
  const went = [
    { view: "not-ready", name: "Checks and review", own: stages.ready, many: now(GROUPS["not-ready"].reasons), tip: "From opening until it is ready" },
    { view: "ready", name: "Waiting to be queued", own: stages.waited, many: now(["ready"]), tip: "From ready until the merge queue" },
    { view: "queued", name: "In merge queue", own: stages.queued, many: now(["queued"]), tip: "From the merge queue until merged" },
  ];
  const slowest: Choice = { view: "closed", slow: every.slow.total ?? 0 };
  return {
    id: "time",
    label: "Time to merge",
    page: "Pull requests",
    value: (at) => time(of(every.usual, at)),
    whose: (at) => (of(every.usual, at) === undefined ? undefined : "usually"),
    words: (at) => {
      const [value, was] = [of(every.slow, at), every.usual.before];
      if (value === undefined) return fresh ? FROM_NOW : { text: "None merged" };
      const longer = at === undefined && was !== undefined && every.usual.total! >= 2 * was;
      return longer ? { text: `Was ${time(was)}`, tone: "warning" } : { text: `Slowest 5% over ${time(value)}` };
    },
    ...(every.slow.total !== undefined && { press: press(chosen, slowest, `Half were merged within ${time(every.usual.total)} of being opened. Shows the slowest 5%`) }),
    // A column is the number over time. One that took days would press what is usual to the floor, so the slowest are in words
    form: "columns",
    values: every.usual.values,
    parts: commands.map(({ id, usual }) => ({ key: `project:${slugOf(id)}`, name: id, values: usual.values })),
    peak: lasting,
    entries: (at) =>
      went.map(
        ({ view, name, own, many, tip }): Entry => ({
          key: `stage:${view}`,
          name,
          ...(at === undefined && many > 0 && { note: `${count(many)} now` }),
          value: time(of(own.usual, at)),
          ...(many ? pressed(chosen, { view }, `${tip}: usually ${time(own.usual.total)}. ${count(many)} ${many === 1 ? "is" : "are"} there now`) : { tip: `${tip}: usually ${time(own.usual.total)}. None is there now` }),
        }),
      ),
    summary: every.usual.total === undefined ? `Nothing was merged in ${span}.` : `Half of those merged in ${span} were merged within ${time(every.usual.total)} of being opened, and 95 of a hundred within ${time(every.slow.total)}. ${went.map(({ name, own }) => `${name}: usually ${time(own.usual.total)}`).join(". ")}.`,
  };
}

export const overviewRows = (pulls: readonly Pull[], counted: Counted, single: boolean, chosen: Chosen): readonly Track[] => [openRow(pulls, counted, chosen), mergedRow(counted, single, chosen), timeRow(pulls, counted, chosen)];
