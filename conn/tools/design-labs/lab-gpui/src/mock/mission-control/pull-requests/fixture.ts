// The pull requests of the past sixty days, beside those of `pullRequestFixture.ts`: for each finished task its own, and
// what people and bots opened. Invented, and the same on every load.
import { generatedName } from "../../generatedName";
import { PULL_REQUESTS, pullRequestId, type PullRequestRecord } from "../../pullRequestFixture";
import { hash, HOURS, MINUTES, startOf, THIS_HOUR } from "../recording/clock";
import { FINISHED, hourOfDay, wave } from "../recording/history";
import { isOpen } from "./reasons";

const MINUTE = 60_000;
const HOUR = 60;
const DAY = 24 * HOUR;
export const NOW = THIS_HOUR + MINUTES * MINUTE;
/** Whose page it is: a review that asks this one waits for the reader. */
export const VIEWER = "dev-one";

/** What the time from opening to merging went into, in minutes. */
export interface Stages {
  /** Its checks, its reviews, and what they made necessary. */
  readonly checks: number;
  readonly review: number;
  /** Ready, and not in the merge queue yet. */
  readonly waited: number;
  readonly queued: number;
}
export interface Pull extends PullRequestRecord {
  /** How long it took, or has taken. Of one that was not merged there is nothing to tell. */
  readonly stages?: Stages;
}
/** When it was opened, and when it was merged or closed. */
export const openedAt = ({ created }: Pick<Pull, "created">) => NOW - created * MINUTE;
export const endedAt = (pr: Pull) => (isOpen(pr) ? undefined : NOW - pr.updated * MINUTE);
export const tookOf = ({ created, updated }: Pick<Pull, "created" | "updated">) => created - updated;

const REPOS = new Map(PULL_REQUESTS.map(({ project, repo }) => [project, repo]));
const repoOf = (project: string) => REPOS.get(project) ?? `example-org/${project.toLowerCase()}`;
const LAST: Readonly<Record<string, number>> = { Orbit: 4892, Ledger: 56, Atlas: 232, Relay: 317, Harbor: 87, Lumen: 412, Kite: 295, Quill: 164, Compass: 310, "Mission Control": 211 };

const VERBS = ["Show", "Keep", "Load", "Sort", "Remember", "Test", "Explain", "Read"] as const;
const THINGS = ["the last address", "open filters", "long names", "the delivery log", "a failed import", "empty results", "the period", "weekly totals", "retries", "the sign-in page", "invoice numbers", "map tiles"] as const;
const PLACES = ["in the list", "on a phone", "after a reload", "in the export", "for a new account", "in dark mode", "while offline", "when it is slow"] as const;
const PACKAGES = ["vite", "typescript", "axum", "tokio", "laravel/framework", "phpunit", "react", "serde"] as const;
const pick = <T>(list: readonly T[], ...seed: number[]) => list[Math.floor(hash(...seed) * list.length)]!;
const titleOf = (seed: number) => `${pick(VERBS, seed, 81)} ${pick(THINGS, seed, 82)} ${pick(PLACES, seed, 83)}`;

/** Most are merged on the day they are opened, some the next one, and a few wait for days. */
function stagesOf(seed: number, back: number, bot: boolean): Stages {
  const [chance, size] = [hash(seed, 84), hash(seed, 85)];
  const checks = 14 + 26 * hash(seed, 86) + (chance > 0.8 ? 40 * size : 0);
  const review = bot ? 4 + 30 * size : chance < 0.72 ? 18 + 150 * size ** 1.6 : chance < 0.94 ? 5 * HOUR + 15 * HOUR * size : DAY + 2.4 * DAY * size;
  // On the morning of the release everyone wanted to merge
  const crowd = back > 70 && back < 84 ? 2.6 : 1;
  return { checks, review, waited: 2 + 16 * hash(seed, 87) ** 2, queued: (11 + 22 * hash(seed, 88)) * crowd };
}
interface Seed {
  readonly project: string;
  readonly author: string;
  readonly back: number;
  readonly bot?: boolean;
}
const PEOPLE = ["dev-one", "dev-two", "dev-three", "example-dev"] as const;
const WHERE = [["Orbit", 0.4], ["Relay", 0.14], ["Atlas", 0.13], ["Lumen", 0.12], ["Kite", 0.09], ["Harbor", 0.06], ["Quill", 0.04], ["Mission Control", 0.02]] as const;
function whereOf(...seed: number[]) {
  let share = hash(...seed);
  return (WHERE.find(([, part]) => (share -= part) < 0) ?? WHERE[0])[0];
}
function seeds(): Seed[] {
  const all: Seed[] = FINISHED.filter(({ back }) => back < HOURS).map(({ project, back }) => ({ project: project[0]!.toUpperCase() + project.slice(1), author: "orbit-agent", back }));
  for (let back = 0; back < HOURS; back++) {
    const time = new Date(startOf(back));
    const weekend = [0, 6].includes(time.getUTCDay());
    const people = (weekend ? 0.25 : 1.35) * wave(hourOfDay(back), 14) ** 2.2 * (0.5 + hash(back, 89));
    for (let index = 0; index < Math.floor(people + hash(back, 90)); index++) all.push({ project: whereOf(back, index, 91), author: pick(PEOPLE, back, index, 92), back });
    // The weekly round of the packages
    if (time.getUTCDay() === 1 && time.getUTCHours() === 6) for (let index = 0; index < 7; index++) all.push({ project: whereOf(back, index, 93), author: "dependency-bot", back, bot: true });
  }
  return all.sort((a, b) => a.back - b.back);
}
/** The newest first. Those that are on the page of their own already are left to it. */
export const PAST: readonly Pull[] = (() => {
  const next = { ...LAST };
  const taken = new Set(PULL_REQUESTS.map(pullRequestId));
  return seeds().flatMap(({ project, author, back, bot = false }, index): Pull[] => {
    const repo = repoOf(project);
    let number = next[project]!;
    while (taken.has(pullRequestId({ repo, number }))) number--;
    if (number < 1) return [];
    next[project] = number - 1;
    const ended = (NOW - startOf(back)) / MINUTE - hash(index, 94) * (back ? HOUR : MINUTES - 1);
    const stages = stagesOf(index, back, bot);
    const merged = hash(index, 95) > (author === "orbit-agent" ? 0 : 0.07);
    const added = Math.round(6 + 900 * hash(index, 96) ** 3);
    return [
      {
        project,
        repo,
        number,
        title: bot ? `Bump ${pick(PACKAGES, index, 97)} to ${1 + Math.floor(hash(index, 98) * 8)}.${Math.floor(hash(index, 99) * 20)}` : titleOf(index),
        author,
        branch: author === "orbit-agent" ? generatedName(481 - (index % 400)) : `${bot ? "bump" : "fix"}/${number}`,
        state: merged ? "merged" : "closed",
        updated: ended,
        created: ended + stages.checks + stages.review + stages.waited + stages.queued,
        added,
        removed: Math.round(added * hash(index, 100)),
        checks: Array.from({ length: 6 }, (_, at) => ({ name: ["Formatting", "Lint", "Typecheck", "Unit tests", "Build", "Browser tests"][at]!, status: "Passed" as const, seconds: 20 + 20 * at })),
        ...(merged && !bot && { review: "approved" as const }),
        labels: [],
        reviewers: bot ? [] : ["orbit-reviewer"],
        body: "",
        ...(merged && { stages }),
      },
    ];
  });
})();
export const findPast = (id: string) => PAST.find((pr) => pullRequestId(pr) === id);

/** Of those that have a page of their own it is not told what their time went into: what is more than usual was the review. */
const withStages = (pr: PullRequestRecord): Pull => {
  if (pr.state !== "merged") return pr;
  const took = tookOf(pr);
  const [checks, waited, queued] = [Math.min(38, took * 0.3), Math.min(6, took * 0.1), Math.min(24, took * 0.2)];
  return { ...pr, stages: { checks, review: took - checks - waited - queued, waited, queued } };
};

/** So many that nobody knows them all: what three weeks left behind. */
const MANY: readonly Pull[] = Array.from({ length: 164 }, (_, index): Pull => {
  const project = whereOf(index, 101);
  const kind = hash(index, 102);
  const created = 30 + 21 * DAY * hash(index, 103) ** 1.7;
  const passed = kind < 0.13 || (kind > 0.55 && kind < 0.72) ? 4 : 6;
  return {
    project,
    repo: repoOf(project),
    number: LAST[project]! + 200 + index,
    title: titleOf(index + 5_000),
    author: index % 3 ? pick(PEOPLE, index, 104) : "orbit-agent",
    branch: `fix/${index}`,
    state: kind > 0.93 ? "draft" : "open",
    updated: created * (0.1 + 0.8 * hash(index, 105)),
    created,
    added: Math.round(6 + 900 * hash(index, 106) ** 3),
    removed: Math.round(300 * hash(index, 107) ** 2),
    checks: Array.from({ length: 6 }, (_, at) => ({ name: `Check ${at + 1}`, status: at < passed ? ("Passed" as const) : kind < 0.13 ? ("Failed" as const) : ("Running" as const), seconds: 40 })),
    ...(kind >= 0.13 && kind < 0.2 && { conflicts: true }),
    review: kind < 0.3 ? "approved" : kind < 0.55 ? "review-required" : kind < 0.72 ? "approved" : "changes-requested",
    labels: [],
    reviewers: kind >= 0.3 && kind < 0.34 ? [VIEWER] : ["orbit-reviewer"],
    body: "",
  };
});

export const STATES = ["ready", "nothing open", "many open", "nothing yet", "one project", "GitHub refused", "no access", "loading", "error"] as const;
export type State = (typeof STATES)[number];
/** So many minutes ago GitHub answered last. */
export const REFUSED = 20;
/** All pull requests as a state of the page has them. In a calm fleet none is stuck. */
export function pullsIn(state: State, { calm = false, fresh = false }: { readonly calm?: boolean; readonly fresh?: boolean }): readonly Pull[] {
  const all: readonly Pull[] = [...PULL_REQUESTS.map(withStages), ...(state === "many open" ? MANY : []), ...PAST];
  const stuck = (pr: Pull) => isOpen(pr) && (pr.conflicts || pr.checks?.some(({ status }) => status === "Failed"));
  return all.map((pr) => (state === "GitHub refused" && isOpen(pr) ? { ...pr, updated: pr.updated + REFUSED, created: pr.created + REFUSED } : pr)).filter((pr) => {
    if (state === "nothing open" && isOpen(pr)) return false;
    if (state === "one project" && pr.project !== "Orbit") return false;
    // What was merged before Orbit knew the repository it has not seen
    if ((state === "nothing yet" || fresh) && !isOpen(pr)) return false;
    return !(calm && stuck(pr));
  });
}
