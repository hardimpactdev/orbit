// The rows of one project, and of the site it has in production: the Dashboard's, of it alone. Where the Dashboard
// names projects, a project names what its own number is made of.
import { BOARD_TASKS } from "../../tasksFixture";
import { RECORDS } from "../instances/fixture";
import { bucketsOf, hash, startOf } from "./clock";
import { DEPLOYS, FINISHED, type History, type Measure } from "./history";
import { vulnerableIn } from "./node";
import { NOW } from "./outlook";
import { listed, MORE_LINES, tonedChange, type Entry, type Part, type Track } from "./tracks";
import { clock, count, monthDay, plural, seconds, start, weekday, when } from "./words";

const NONE: Measure = { id: "none", values: [], total: 0, before: 0 };
const of = (measure: Measure, at?: number) => (at === undefined ? measure.total : measure.values[at]);
/** One more or fewer of a few is no news for one project. */
const change = (measure: Measure) => ({ ...tonedChange(measure, "more"), ...((measure.before ?? 0) < 10 && { tone: "neutral" }) });
const empty = (history: History): Measure => ({ ...NONE, values: history.starts.map((_, at) => (at < history.from ? undefined : 0)) });

/** What went live, and what the time from the merge until then was made of. */
export function deploymentsOf(history: History, project: string): Track {
  const own = history.projects.find(({ id }) => id === project);
  const live: Measure = own ?? empty(history);
  const last = DEPLOYS.filter((deploy) => deploy.project === project && !deploy.failed && !deploy.running && deploy.back < history.hours).sort((a, b) => a.back - b.back)[0];
  return {
    id: "deployments",
    label: "Production deployments",
    page: "Instances",
    value: (at) => count(of(live, at) ?? 0),
    change: change(live),
    words: (at) => ({ text: at !== undefined ? "" : last ? `Last one ${when(startOf(last.back), NOW)}` : "None went live" }),
    form: "columns",
    values: live.values,
    parts: [],
    peak: count,
    entries: (at) => {
      const [took, waited] = own ? [of(own.lead, at), of(own.waited, at)] : [];
      if (took === undefined || waited === undefined) return [];
      const line = (key: string, name: string, value: number, tip?: string): Entry => ({ key, name, value: seconds(value), ...(tip && { tip }) });
      return [
        line("lead", "From merge to live", took, "Half of them took no longer"),
        line("lead:waited", "Waiting to start", Math.min(waited, took)),
        line("lead:deployed", "Deploying", Math.max(0, took - waited)),
      ];
    },
    summary: `${plural(live.total ?? 0, "deployment")} of ${project} went live${last ? `, the last one ${when(startOf(last.back), NOW)}` : ""}.`,
  };
}

/** Who came, and to which pages. Someone who opens two counts on both. */
export function visitorsOf(history: History, project: string): Track | undefined {
  const site = history.sites.find(({ id }) => id === project);
  const analytics = RECORDS.find(({ id }) => id === `${project}-production`)?.analytics;
  if (!site || !analytics) return undefined;
  const pages = analytics.pages.map(({ path, visitors }) => {
    const share = visitors["30d"] / analytics.visitors["30d"];
    return { id: path, total: Math.round(site.total! * share), before: undefined, values: site.values.map((value) => value && value * share) };
  });
  return {
    id: "visitors",
    label: "Visitors",
    page: "Instances",
    value: (at) => count(of(site, at) ?? 0),
    change: change(site),
    words: (at) => ({ text: at === undefined ? `${count(analytics.live)} here now` : "" }),
    form: "columns",
    values: site.values,
    parts: pages.map(({ id, values }): Part => ({ key: `page:${id}`, name: id, values })),
    peak: count,
    entries: (at, pointed) =>
      listed(
        pages,
        MORE_LINES,
        pointed,
        (page) => ({ key: `page:${page.id}`, name: page.id, value: count(of(page, at) ?? 0) }),
        () => ({ value: "" }),
        "pages",
      ),
    summary: `${count(site.total!)} visitors of ${project}: ${pages.slice(0, 3).map(({ id, total }) => `${id} ${count(total)}`).join(", ")}.`,
  };
}

/** The past day's are the board's own; before it only their names are known here. */
const TITLES = [
  "Keep the draft when the window closes",
  "Show who changed a setting",
  "Retry a failed import by itself",
  "Say why a sync waits",
  "Sort the list by last change",
  "Open a link in the panel it is for",
  "Tell a slow answer from none",
  "Remember the last filter",
  "Shorten long names in the middle",
  "Move the export to its own page",
  "Name the step that failed",
] as const;
/** When it was, as short as it can be said: "13:00" today, then the day. */
function dayOf(time: number) {
  const back = Math.floor(NOW / 86_400_000) - Math.floor(time / 86_400_000);
  return back ? (back < 7 ? weekday(time) : monthDay(time)) : clock(time);
}
const done = BOARD_TASKS.filter(({ lane }) => lane === "Done");
/** What was finished, the newest first. */
export function tasksOf(history: History, project: string): Track | undefined {
  const measure = history.taskProjects.find(({ id }) => id === project);
  if (!measure) return undefined;
  const buckets = bucketsOf(history.period);
  const end = buckets[0]![1];
  const seen = new Map<string, number>();
  const tasks = FINISHED.filter((task) => task.project === project && task.back <= end && task.back < history.hours).map(({ back, at }) => {
    const nth = seen.get(project) ?? 0;
    seen.set(project, nth + 1);
    const known = at < 4 ? done.filter((task) => task.project.toLowerCase() === project)[nth] : undefined;
    return { back, id: known ? String(known.id) : `${back}-${at}`, title: known?.title ?? TITLES[Math.floor(hash(back, at, 91) * TITLES.length)]!, known: !!known };
  });
  const bucketOf = (back: number) => buckets.findIndex(([first, last]) => back >= first && back <= last);
  return {
    id: "tasks",
    label: "Tasks finished",
    to: { view: "tasks" },
    page: "Tasks",
    value: (at) => count(of(measure, at) ?? 0),
    change: change(measure),
    words: (at) => ({ text: at === undefined && tasks[0] ? start(`last one ${when(startOf(tasks[0].back), NOW)}`) : "" }),
    form: "columns",
    values: measure.values,
    parts: tasks.map(({ id, title, back }): Part => ({ key: `task:${id}`, name: title, values: buckets.map((_, at) => (at === bucketOf(back) ? 1 : 0)) })),
    peak: count,
    entries: (at) => {
      const now = at === undefined ? tasks : tasks.filter(({ back }) => bucketOf(back) === at);
      const shown = now.length > MORE_LINES ? MORE_LINES - 1 : MORE_LINES;
      return [
        ...now.slice(0, shown).map((task): Entry => ({ key: `task:${task.id}`, name: task.title, value: dayOf(startOf(task.back)), standing: "quiet", tip: task.title, ...(task.known && { to: { view: "tasks", item: task.id } }) })),
        ...(now.length > shown ? [{ key: "others", name: `${now.length - shown} others`, value: "" }] : []),
      ];
    },
    summary: `${plural(measure.total ?? 0, "task")} of ${project} finished: ${tasks.slice(0, 3).map(({ title }) => title).join("; ")}.`,
  };
}

/** What the page of a project opens with: how often it went live and whether it is safe, then what else it has. */
export function tracksOfProject(history: History, project: string): readonly Track[] {
  const live = RECORDS.some(({ id }) => id === `${project}-production`);
  return [live && deploymentsOf(history, project), ...vulnerableIn(history, project), tasksOf(history, project), visitorsOf(history, project)].flatMap((track) => (track ? [track] : [])).slice(0, 3);
}
