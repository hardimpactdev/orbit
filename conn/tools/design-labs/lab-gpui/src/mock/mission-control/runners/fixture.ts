// The Runners page's invented records: the runners of the shared fleet, the workflows of its projects, and what started
// them over two months. Nothing here says who waited or who was busy: `schedule.ts` works that out, one job after another.
import { hash, HOURS, MINUTES, THIS_HOUR } from "../recording/clock";

export const SECOND = 1000;
export const MINUTE = 60 * SECOND;
export const HOUR = 60 * MINUTE;
export const DAY = 24 * HOUR;
/** A runner that was not seen for longer is forgotten. */
export const FEW_DAYS = 7 * DAY;
/** The fixtures' clock when the page loads. */
export const LOADED = THIS_HOUR + MINUTES * MINUTE;
const before = (minutes: number) => LOADED - minutes * MINUTE;

export type System = "macOS" | "Linux";
export interface Runner {
  readonly name: string;
  readonly system: System;
  /** The node it is on, where Orbit knows it. */
  readonly nodeId?: string;
  readonly labels: readonly string[];
  /** How long it takes for what the others need 1 for. */
  readonly pace?: number;
  /** When it was not connected to GitHub: from, and to if it came back. */
  readonly away: readonly (readonly [from: number, to?: number])[];
}
const runner = (name: string, system: System, nodeId: string | undefined, away: Runner["away"] = [], ...labels: string[]): Runner => ({
  name,
  system,
  ...(nodeId && { nodeId }),
  labels: ["self-hosted", system.toLowerCase(), system === "macOS" ? "arm64" : "x64", ...labels],
  away,
});
/** Four Macs and four on Linux, and four that GitHub still lists though their machines are long gone. */
export const RUNNERS: readonly Runner[] = [
  runner("mac-1", "macOS", "node-2"),
  runner("mac-2", "macOS", "node-2"),
  runner("mac-3", "macOS", "node-2", [[before(320)]], "xcode-27"),
  // It went with its machine, whose last heartbeat is two hours old
  { ...runner("mac-4", "macOS", "node-4", [[before(121)]]), pace: 1.19 },
  runner("linux-1", "Linux", "node-3"),
  runner("linux-2", "Linux", "node-3"),
  runner("linux-3", "Linux", "node-3", [[before(1475), before(1440)]]),
  { ...runner("linux-4", "Linux", "node-3"), pace: 1.08 },
  ...[8.4, 8.4, 11.2, 12.9].map((days, index) => runner(`builder-${index + 1}`, "Linux", undefined, [[LOADED - days * DAY]])),
];
/** What a larger fleet has more: the runners of its other nodes with that role. */
export const MORE_RUNNERS: readonly Runner[] = [
  ...[5, 6, 7, 8].map((at) => runner(`linux-${at}`, "Linux", "node-8")),
  ...[5, 6].map((at) => runner(`mac-${at}`, "macOS", "node-10")),
  ...[7, 8, 9].map((at) => runner(`mac-${at}`, "macOS", "node-11", at === 9 ? [[before(47)]] : [])),
  ...[9, 10, 11, 12].map((at) => runner(`linux-${at}`, "Linux", "node-14")),
];

/** Where a job asks to run: on one of GitHub's machines, or on a runner of our own that has all of these labels. */
export type Asks = "github" | readonly string[];
const MAC = ["self-hosted", "macos"];
const XCODE = ["self-hosted", "macos", "xcode-27"];
const LINUX = ["self-hosted", "linux"];

export interface Workflow {
  readonly id: string;
  readonly project: string;
  readonly name: string;
  /** Its jobs: where each asks to run, and how many seconds it takes as a rule. */
  readonly jobs: readonly (readonly [asks: Asks, seconds: number])[];
}
const workflow = (project: string, name: string, ...jobs: Workflow["jobs"]): Workflow => ({ id: `${project}-${name.toLowerCase().replaceAll(" ", "-")}`, project, name, jobs });
const github = (...seconds: number[]) => seconds.map((value) => ["github", value] as const);
const CHECKS = workflow("orbit", "Checks", ...github(38, 71, 164, 236, 412, 540, 610), [LINUX, 214], [LINUX, 486]);
const MAC_APP = workflow("orbit", "Conn for Mac", [MAC, 850]);
const IPHONE = workflow("orbit", "Conn for iPhone", [MAC, 560]);
const SIMULATOR = workflow("orbit", "Simulator check", [XCODE, 390]);
const LEDGER = workflow("ledger", "Tests", ...github(48, 96, 181, 265));
const LEDGER_DEPLOY = workflow("ledger", "Deploy", ...github(54));
const ATLAS = workflow("atlas", "Tests", [LINUX, 152], [LINUX, 188]);
const HARBOR = workflow("harbor", "Tests", [LINUX, 212], [LINUX, 340]);
const SEARCH = workflow("harbor", "Search index", [LINUX, 1270]);
const RELAY = workflow("relay", "Tests", ...github(58, 131, 206));
const LUMEN = workflow("lumen", "Tests", ...github(66, 142));
const COMPASS = workflow("compass", "Tests", ...github(41, 187));
export const WORKFLOWS: readonly Workflow[] = [CHECKS, MAC_APP, IPHONE, SIMULATOR, LEDGER, LEDGER_DEPLOY, ATLAS, HARBOR, SEARCH, RELAY, LUMEN, COMPASS];

export type Event = "Pull request" | "Merge queue" | "Push" | "Schedule";
/** What made workflows start: a change that was pushed, or the clock. */
export interface Trigger {
  readonly at: number;
  readonly project: string;
  readonly event: Event;
  readonly pullRequest?: number;
  readonly workflows: readonly Workflow[];
  /** The jobs that fail, as `workflow id`:`place`. */
  readonly fails?: readonly string[];
  /** How much longer than as a rule it takes. */
  readonly slow?: number;
}

/** The last hour and a half, told one by one, so that what runs now is what the pull requests and nodes say of it. */
const LATELY: readonly (readonly [minutes: number, event: Event, pullRequest: number | undefined, workflows: readonly Workflow[], more?: Pick<Trigger, "fails" | "slow">])[] = [
  [91, "Merge queue", 4874, [CHECKS, MAC_APP]],
  [86, "Pull request", 57, [LEDGER]],
  [84, "Pull request", 1924, [CHECKS, IPHONE]],
  [79, "Pull request", 318, [RELAY], { fails: ["relay-tests:1"] }],
  [73, "Push", undefined, [LUMEN]],
  [66, "Pull request", 4890, [CHECKS, MAC_APP]],
  [58, "Pull request", 1924, [SIMULATOR]],
  [55, "Merge queue", 4879, [CHECKS, IPHONE]],
  [52, "Pull request", 1931, [CHECKS, MAC_APP, IPHONE]],
  [48, "Pull request", 57, [LEDGER]],
  [47, "Schedule", undefined, [SEARCH], { slow: 2.9 }],
  [40, "Pull request", 4890, [CHECKS]],
  [34, "Push", undefined, [HARBOR]],
  [31, "Pull request", 4893, [CHECKS]],
  [20, "Push", undefined, [CHECKS, MAC_APP, IPHONE]],
  [19, "Pull request", 318, [RELAY], { fails: ["relay-tests:1", "relay-tests:2"] }],
  [13, "Push", undefined, [ATLAS]],
  [9, "Merge queue", 4885, [CHECKS, MAC_APP, IPHONE]],
  [6, "Merge queue", 4887, [CHECKS, MAC_APP]],
  [4, "Pull request", 1931, [CHECKS, MAC_APP, IPHONE]],
  [2.6, "Push", undefined, [LEDGER, LEDGER_DEPLOY]],
];
const PROJECT_OF: Readonly<Record<number, string>> = { 57: "ledger", 318: "relay" };

/** How much is pushed in an hour of the day: little at night, most in the afternoon, half of it at the weekend. */
function rhythm(time: number) {
  const date = new Date(time);
  const hour = date.getUTCHours() + date.getUTCMinutes() / 60;
  const day = Math.exp(-(((hour - 15) / 4.6) ** 2)) + 0.45 * Math.exp(-(((hour - 10) / 2) ** 2));
  return (0.05 + day) * (date.getUTCDay() % 6 ? 1 : 0.45);
}
const ORBIT_PULLS = [4871, 4867, 4882, 4874, 4887, 4885, 4879, 1928, 4893];
/** What was pushed before that, and what comes after, by chance and by the hour of the day. */
function pushes(from: number, to: number, pace: number, calm: boolean): readonly Trigger[] {
  const found: Trigger[] = [];
  for (let time = from, index = 0; time < to; time += 4 * MINUTE, index++) {
    const at = time + hash(index, 1) * 4 * MINUTE;
    if (hash(index, 2) > rhythm(at) * 0.98 * pace) continue;
    const pick = hash(index, 3);
    const chance = hash(index, 4);
    const event: Event = chance < 0.5 ? "Pull request" : chance < 0.75 ? "Merge queue" : "Push";
    const failed = hash(index, 5) < 0.13;
    if (pick < 0.62) {
      const app = hash(index, 6);
      const workflows = [CHECKS, ...(app < 0.56 ? [MAC_APP] : []), ...(app > 0.24 && app < 0.72 ? [IPHONE] : []), ...(app > 0.95 && at < before(330) ? [SIMULATOR] : [])];
      const broken = workflows[Math.floor(hash(index, 7) * workflows.length)]!;
      const pullRequest = ORBIT_PULLS[Math.floor(hash(index, 8) * ORBIT_PULLS.length)]!;
      found.push({ at, project: "orbit", event, ...(event !== "Push" && { pullRequest }), workflows, ...(failed && { fails: broken.jobs.map((_, place) => `${broken.id}:${place}`).filter((_, place) => hash(index, place, 9) < 0.4 || broken.jobs.length === 1) }) });
      continue;
    }
    const one = pick < 0.72 ? LEDGER : pick < 0.79 ? ATLAS : pick < 0.86 ? HARBOR : pick < 0.91 ? RELAY : pick < 0.96 ? LUMEN : COMPASS;
    // Relay's tests fail since this morning
    const fails = one === RELAY && !calm ? at > before(300) : failed;
    const live = one === LEDGER && !failed && hash(index, 10) < 0.5;
    found.push({ at, project: one.project, event: "Push", workflows: live ? [one, LEDGER_DEPLOY] : [one], ...(fails && { fails: [`${one.id}:1`] }) });
  }
  return found;
}
/** Four times a day, a quarter to. */
const clockwork = (from: number, to: number): readonly Trigger[] => {
  const found: Trigger[] = [];
  for (let at = Math.ceil(from / (6 * HOUR)) * 6 * HOUR + (105 * MINUTE); at < to; at += 6 * HOUR) if (at < before(95) || at > before(-1)) found.push({ at, project: "harbor", event: "Schedule", workflows: [SEARCH] });
  return found;
};

/** What can be different: all is well, nothing has come for a while, or a larger fleet. */
export interface Story {
  readonly calm?: boolean;
  readonly lull?: boolean;
  readonly pace?: number;
}
/** How long nothing came in a lull. */
const LULL = 75;
/** Everything that starts workflows, from two months ago to some hours after the page has loaded. */
export function triggers({ calm = false, lull = false, pace = 1 }: Story): readonly Trigger[] {
  const from = THIS_HOUR - HOURS * HOUR;
  const lately = LATELY.map(([minutes, event, pullRequest, workflows, more]): Trigger => ({ at: before(minutes), project: PROJECT_OF[pullRequest ?? 0] ?? workflows[0]!.project, event, ...(pullRequest && { pullRequest }), workflows, ...(!calm && more) }));
  const all = [...pushes(from, before(95), pace, calm), ...lately, ...pushes(before(-4), LOADED + 5 * HOUR, pace, calm), ...clockwork(from, LOADED + 5 * HOUR)];
  return all.filter(({ at }) => !lull || at < before(LULL) || at > before(-20)).sort((a, b) => a.at - b.at);
}
