// The alternative: the way of a pull request, a row for each of its stations. How long one usually stays there, and which
// ones are there now.
import { PERIODS } from "../recording/clock";
import { of } from "../recording/counted";
import type { Known } from "../recording/summary";
import { listed, MORE_LINES, type Entry, type Track } from "../recording/tracks";
import { count, plural } from "../recording/words";
import type { Measure } from "../recording/history";
import { checksSummary, ordinal, pullRequestId } from "../../pullRequestFixture";
import type { Pull } from "./fixture";
import { lasting, type Counted } from "./measures";
import { GROUPS, isOpen, reasonOf, REASONS, type Group, type Reason } from "./reasons";
import { press, slugOf, type Chosen } from "./rows";

/** What holds it there, beside its name. */
function noteOf(pr: Pull): string {
  const [reason, checks] = [reasonOf(pr), checksSummary(pr)];
  if (reason === "checks-failed") return `${checks!.failed} failed`;
  if (reason === "in-progress") return `${checks!.passed} of ${checks!.total}`;
  if (reason === "queued") return `${ordinal(pr.queue!)} in line`;
  return { conflicts: "conflicts", ready: "ready", review: "needs a review", "changes-requested": "needs changes", draft: "draft" }[reason];
}
const STUCK: readonly Reason[] = GROUPS.stuck.reasons;

function station(pulls: readonly Pull[], { history }: Counted, chosen: Chosen, { id, label, own, words, nobody }: { id: Group; label: string; own: Known; words: (many: (reason: Reason) => number) => string; nobody: string }): Track {
  const { span } = PERIODS[history.period];
  const reasons: readonly Reason[] = GROUPS[id].reasons;
  // What is stuck first, then who is there for longest
  const there = pulls.filter((pr) => isOpen(pr) && reasons.includes(reasonOf(pr))).sort((a, b) => Number(STUCK.includes(reasonOf(b))) - Number(STUCK.includes(reasonOf(a))) || b.created - a.created);
  const many = (reason: Reason) => there.filter((pr) => reasonOf(pr) === reason).length;
  const time = (value: number | undefined) => (value === undefined ? "–" : lasting(value));
  const stuck = there.filter((pr) => STUCK.includes(reasonOf(pr))).length;
  return {
    id,
    label,
    page: "Pull requests",
    value: (at) => time(of(own.usual, at)),
    whose: (at) => (of(own.usual, at) === undefined ? undefined : "usually"),
    words: (at) => (at !== undefined ? { text: "" } : there.length ? { text: words(many), ...(stuck && { tone: "bad" as const }) } : { text: nobody }),
    ...(there.length && { press: press(chosen, { view: id }, `Shows the ${there.length === 1 ? "one" : count(there.length)} there now in the list`) }),
    form: "columns",
    values: own.usual.values,
    parts: [],
    peak: lasting,
    entries: (_, pointed) =>
      listed(
        there.map((pr) => ({ id: pullRequestId(pr), values: [], total: pr.created, before: undefined, pr }) satisfies Measure & { readonly pr: Pull }),
        MORE_LINES,
        pointed,
        ({ pr }): Entry => ({ key: `pull:${pullRequestId(pr)}`, name: `${slugOf(pr.project)} #${pr.number}`, note: noteOf(pr), fits: true, ...(STUCK.includes(reasonOf(pr)) && { standing: "urgent" as const }), value: lasting(pr.created), to: { view: "pull-requests", item: pullRequestId(pr) }, tip: `${pr.title}. Open for ${lasting(pr.created)}` }),
        (rest) => ({ value: `≤ ${lasting(Math.max(...rest.map(({ pr }) => pr.created)))}` }),
        "pull requests",
      ),
    summary: `${label}: usually ${time(own.usual.total)} in ${span}. ${plural(there.length, "pull request")} there now${there.length ? `: ${there.slice(0, 3).map((pr) => `${pr.project} #${pr.number}, ${REASONS[reasonOf(pr)]}`).join("; ")}` : ""}.`,
  };
}

const joined = (...parts: readonly (string | false)[]) => parts.filter(Boolean).join(", ");
const some = (many: number, words: string) => many > 0 && `${count(many)} ${words}`;
export const stationRows = (pulls: readonly Pull[], counted: Counted, chosen: Chosen): readonly Track[] => [
  station(pulls, counted, chosen, { id: "checks", label: "Checks", own: counted.stages.checks, words: (many) => joined(some(many("checks-failed"), "failed"), some(many("conflicts"), "in conflict")) || joined(some(many("in-progress"), "run")), nobody: "None run" }),
  station(pulls, counted, chosen, { id: "reviews", label: "Review", own: counted.stages.review, words: (many) => joined(some(many("review"), "to review"), some(many("changes-requested"), "to change")), nobody: "None waits for a review" }),
  station(pulls, counted, chosen, { id: "merging", label: "Merge", own: counted.stages.merging, words: (many) => joined(some(many("ready"), "ready"), some(many("queued"), "in the queue")), nobody: "None is ready" }),
];
