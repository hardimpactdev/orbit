// What is wrong with CI now, in a sentence, or that all is well. Under it what one wants to know before a push: how soon
// a new job would start.
import { linkTo } from "../recording/Recording";
import { clock } from "../recording/words";
import { Loading, StateIcon, type PageProps, type Place } from "../shared";
import { MINUTE, type System } from "./fixture";
import { isOnline, isRunning, keepsFailing, ownRunners, queueOf, SYSTEMS, waitOf, type Known, type WorkflowRecord, type Waiting } from "./reading";
import { systemOf } from "./schedule";
import { about } from "./words";

/** A wait that is longer needs a look, though it ends by itself. */
const LONG = 15 * MINUTE;
const A = { macOS: "a Mac", Linux: "a Linux runner" } as const satisfies { [key in System]: string };
const ON = { macOS: "on a Mac", Linux: "on Linux" } as const satisfies { [key in System]: string };

interface Said {
  readonly bad?: boolean;
  readonly to: Place;
  readonly words: string;
}
const listed = (words: readonly string[]) => (words.length < 2 ? words.join("") : `${words.slice(0, -1).join(", ")} and ${words.at(-1)}`);
const namesOf = ({ missing = [] }: Waiting) => missing.map(({ name }) => name);

function problemsOf(known: Known, waiting: readonly Waiting[], records: readonly WorkflowRecord[]): readonly Said[] {
  const stuck = waiting.filter(({ missing }) => missing);
  const turns = waiting.filter(({ missing, job }) => !missing && waitOf(job, known.known) > LONG);
  const away = ownRunners(known).filter((runner) => !isOnline(runner, known.known));
  const all: Said[] = [
    ...[...new Set(stuck.map((entry) => namesOf(entry).join()))].map((key): Said => {
      const own = stuck.filter((entry) => namesOf(entry).join() === key);
      const [first, names] = [own[0]!, namesOf(own[0]!)];
      const who = `${own.length === 1 ? first.job.workflow.name : `${own.length} jobs`} cannot start`;
      if (!names.length) return { bad: true, to: { item: first.job.workflow.id }, words: `${who}: no runner has the label ${(first.job.asks as readonly string[]).at(-1)}` };
      return { bad: true, to: { item: names[0]! }, words: `${who} while ${listed(names)} ${names.length === 1 ? "is" : "are"} offline` };
    }),
    ...records.filter(keepsFailing).map(({ workflow, streak }): Said => ({ bad: true, to: { item: workflow.id }, words: `${workflow.project}’s ${workflow.name} failed ${streak} times in a row` })),
    ...SYSTEMS.flatMap((system): Said[] => {
      const own = turns.filter(({ job }) => systemOf(job.asks) === system);
      return own.length ? [{ to: { item: own[0]!.job.workflow.id }, words: `${own.length === 1 ? "A job waits" : `${own.length} jobs wait`} for ${A[system]}, the longest for ${about(waitOf(own[0]!.job, known.known))}` }] : [];
    }),
  ];
  if (all.length || !away.length) return all;
  return [{ to: { item: away[0]!.name }, words: `${listed(away.map(({ name }) => name))} ${away.length === 1 ? "is" : "are"} offline` }];
}

/** "A new job would start in about 20m on a Mac, and at once anywhere else." */
function soonOf(known: Known, next: Partial<{ readonly [key in System]: number }>) {
  const own = ownRunners(known);
  const there = SYSTEMS.filter((system) => own.some((runner) => runner.system === system));
  if (!there.length) return "All jobs run on GitHub’s own machines, and start at once.";
  const late = there.filter((system) => (next[system] ?? 0) >= MINUTE).map((system) => `in about ${about(next[system]!)} ${ON[system]}`);
  const never = there.filter((system) => next[system] === undefined).map((system) => `not at all ${ON[system]}`);
  if (!late.length && !never.length) return "A new job would start at once.";
  return `A new job would start ${listed([...late, ...never])}, and at once anywhere else.`;
}

export function Verdict({ known, records, refused, waiting: loading, open }: { known: Known; records: readonly WorkflowRecord[]; refused: boolean; waiting: boolean; open: PageProps["open"] }) {
  if (loading)
    return (
      <section className="mcx-runners-verdict" aria-label="Verdict">
        <Loading />
      </section>
    );
  const link = ({ to, words }: Said) => <a {...linkTo({ view: "runners", ...to }, open)}>{words}</a>;
  const { waiting, next } = queueOf(known);
  const [first, second] = problemsOf(known, waiting, records);
  const state = refused ? "attention" : first ? (first.bad ? "failed" : "attention") : undefined;
  return (
    <section className="mcx-runners-verdict" aria-label="Verdict" data-state={state}>
      {state && <StateIcon state={state} />}
      <h3>
        {refused ? (
          `GitHub has refused Orbit since ${clock(known.known)}.`
        ) : first ? (
          <>
            {link(first)}
            {second && <>, and {link(second)}</>}.
          </>
        ) : known.schedule.jobs.some((job) => isRunning(job, known.known)) ? (
          "All is well."
        ) : (
          "All is well, and nothing runs."
        )}
      </h3>
      <p>{refused ? "Orbit has asked too often this hour, and may ask again at 14:41. This is how it was then." : soonOf(known, next)}</p>
    </section>
  );
}
