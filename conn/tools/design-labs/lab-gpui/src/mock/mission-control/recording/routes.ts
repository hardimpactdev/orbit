// The rows that the Routes page opens with: what the fleet's domains were asked for, and what they could not answer.
// Requests follow the sites' visitors, so a busy hour is one on both pages. A visitor makes many, and so do machines.
import { RECORDS } from "../instances/fixture";
import type { Route } from "../routes/fixture";
import { hash, HOURS, PERIODS, startOf } from "./clock";
import { countedRow, type Source } from "./counted";
import type { Fleet } from "./fleet";
import { hourOfDay, measuring, sum, visitorsAt, wave, type Measure } from "./history";
import { NOW } from "./outlook";
import { tonedChange, type Track } from "./tracks";
import { count, plural, smallShare, tokens, when } from "./words";

const seedOf = (text: string) => [...text].reduce((all, letter) => (all * 31 + letter.charCodeAt(0)) % 9973, 7);
/** The visitors a day of a site whose own are not known, by the kind of its route. */
const GUESSED = 60;
const day = (back: number) => (0.12 + wave(hourOfDay(back), 15) ** 1.6) / 0.5;

/** What a domain was asked for in an hour. */
function requestsAt(route: Route, back: number) {
  const seed = seedOf(route.id);
  const sway = 0.75 + 0.5 * hash(seed, back, 61);
  // Grafana asks for its figures all day, and the status page is asked by whoever watches it
  if (route.kind === "Proxy") return (route.publication === "Public" ? 74 : 122) * sway;
  const record = RECORDS.find(({ id }) => id === (route.targets[0]?.instanceId ?? `${route.projectId}-production`));
  if (route.kind === "Process") return (route.publication === "Public" ? 46 : 5) * day(back) * sway;
  if (record?.status === "Creating") return 0;
  if (route.publication === "Private") {
    // One that sleeps now was used until some days ago
    const since = record?.power === "Asleep" ? 20 + Math.round(hash(seed, 3) * 60) : 0;
    return back < since || route.status !== "active" ? 0 : 26 * wave(hourOfDay(back), 14) * hash(seed, Math.floor(back / 4), 62) ** 2;
  }
  const known = route.projectId && visitorsAt(route.projectId, back);
  const visitors = known || (((record?.analytics?.visitors["24h"] || GUESSED) / 24) * day(back));
  return visitors * (21 + (seed % 7)) * (0.9 + 0.2 * hash(seed, back, 63)) + 34 * sway;
}

/** When a domain answered with an error of its own: how long ago, and how many times in that hour. */
const FAILURES: Readonly<Record<string, readonly (readonly [back: number, times: number])[]>> = {
  // Its migration failed this afternoon, and left the pages that need it without an answer
  "harbor-production": [[0, 214], [77, 61], [76, 38]],
  // The release on Saturday restarted all sites at once
  "orbit-production": [[77, 44], [76, 27], [181, 19]],
  "relay-production": [[76, 33], [111, 9]],
  "lumen-production": [[93, 41], [92, 17], [260, 72]],
  "orbit-instance-filters": [[25, 12], [27, 7]],
  "ledger-production": [[362, 118], [363, 40]],
  "atlas-production": [[361, 22], [1003, 95]],
};
/** A request now and then fails anywhere. */
const stray = (route: Route, back: number) => (route.publication === "Public" && hash(seedOf(route.id), back, 64) < 0.018 ? 1 + Math.floor(3 * hash(seedOf(route.id), back, 65)) : 0);
const failedAt = (route: Route, back: number, calm: boolean) => (requestsAt(route, back) ? (FAILURES[route.id]?.find(([at]) => at === back && !(calm && back < 60))?.[1] ?? stray(route, back)) : 0);

export function routeRows({ history, scene, period }: Fleet, routes: readonly Route[]): readonly Track[] {
  const measure = measuring(period, history.hours);
  const own = routes.map((route) => {
    const [asked, failed] = [new Float64Array(HOURS), new Float64Array(HOURS)];
    for (let back = 0; back < HOURS; back++) {
      asked[back] = Math.round(requestsAt(route, back));
      failed[back] = failedAt(route, back, !!scene.calm);
    }
    return { route, asked: measure(route.id, (back) => asked[back], sum), failed: measure(route.id, (back) => failed[back], sum) };
  });
  const together = (id: string, all: readonly Measure[]): Measure => {
    const add = (values: readonly (number | undefined)[]) => (values.every((value) => value === undefined) ? undefined : values.reduce<number>((total, value) => total + (value ?? 0), 0));
    return { id, values: history.starts.map((_, at) => (at < history.from ? undefined : add(all.map(({ values }) => values[at])) ?? 0)), total: add(all.map(({ total }) => total)) ?? 0, before: add(all.map(({ before }) => before)) };
  };
  const asked = together("requests", own.map((entry) => entry.asked));
  const failed = together("failures", own.map((entry) => entry.failed));
  const source = (route: Route, all: Measure, tip?: string): Source => ({ key: `route:${route.id}`, name: route.domain, all, to: { view: "routes", item: route.id }, ...(tip && { tip }) });
  const { span, hours } = PERIODS[period];
  const minutes = Math.min(history.hours, PERIODS[period].buckets * hours) * 60;
  const rate = (at?: number) => {
    const value = at === undefined ? asked.total! / minutes : (asked.values[at] ?? 0) / (hours * 60);
    return { text: `${value < 10 ? Number(value.toPrecision(2)) : count(value)} a minute` };
  };
  /** The hour in which most of a domain's failed. */
  const worst = (id: string) => FAILURES[id]?.filter(([back]) => back < Math.min(history.hours, PERIODS[period].buckets * hours)).sort((a, b) => b[1] - a[1])[0]?.[0];
  return [
    countedRow({
      id: "requests",
      label: "Requests",
      page: "Routes",
      all: asked,
      change: tonedChange(asked, "more"),
      say: tokens,
      words: rate,
      sources: own.map((entry) => source(entry.route, entry.asked)),
      many: "domains",
      summary: `${tokens(asked.total!)} requests in ${span}, for ${plural(own.filter((entry) => entry.asked.total).length, "domain")}.`,
    }),
    countedRow({
      id: "failures",
      label: "Failed answers",
      page: "Routes",
      all: failed,
      bad: failed,
      change: tonedChange(failed, "less"),
      words: (at) => {
        const [all, wrong] = at === undefined ? [asked.total, failed.total] : [asked.values[at], failed.values[at]];
        return { text: !all ? "No requests" : wrong ? `${smallShare(wrong / all)} of all requests` : "Every request was answered" };
      },
      sources: own.map((entry) => {
        const at = worst(entry.route.id);
        return source(entry.route, entry.failed, at === undefined ? undefined : `Most of them ${when(startOf(at), NOW)}`);
      }),
      notes: ({ key }, at) => {
        const entry = own.find(({ route }) => key === `route:${route.id}`)!;
        const [all, wrong] = at === undefined ? [entry.asked.total, entry.failed.total] : [entry.asked.values[at], entry.failed.values[at]];
        return all && wrong ? smallShare(wrong / all) : undefined;
      },
      firm: true,
      many: "domains",
      summary: `${plural(failed.total!, "request")} failed in ${span}, ${smallShare(asked.total ? failed.total! / asked.total : 0)} of all.`,
    }),
  ];
}
