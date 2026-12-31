// Whether CI can be trusted now, in a sentence: what waits in vain and what keeps failing, or that all is well. Under it
// what one wants to know before a push: how long a job that comes now would wait.
import type { ReactNode } from "react";
import { linkTo } from "../recording/Recording";
import { Loading, StateIcon, type PageProps, type Place } from "../shared";
import { clock, plural } from "../recording/words";
import { FAILS, isForgotten, isOnline, isRunning, isSlow, isWaiting, nextStart, poolOf, reasonOf, SYSTEMS, waitOf, type Known, type Record } from "./reading";
import { MINUTE, type System } from "./fixture";
import type { Job } from "./schedule";
import { about } from "./words";

/** A wait that is longer needs a look, though it ends by itself. */
const LONG = 15 * MINUTE;
const A = { macOS: "a Mac", Linux: "a Linux runner" } as const satisfies { [key in System]: string };

interface Said {
  readonly bad?: boolean;
  readonly to: Place;
  readonly words: string;
  /** The jobs that it speaks of. */
  readonly of: (job: Job) => boolean;
}
function problemsOf({ schedule, known }: Known, records: readonly Record[]): readonly Said[] {
  const { runners, jobs } = schedule;
  const waiting = jobs.filter((job) => job.asks !== "github" && isWaiting(job, known));
  const vain = new Map<string, Job[]>();
  const queued: Job[] = [];
  for (const job of waiting) {
    const { able, blocked } = reasonOf(job, runners, known);
    if (!blocked) queued.push(job);
    else {
      const key = able.map(({ name }) => name).join(", ");
      vain.set(key, [...(vain.get(key) ?? []), job]);
    }
  }
  return [
    ...[...vain].map(([names, own]): Said => {
      const who = own.length === 1 ? `${own[0]!.workflow.name} waits` : `${own.length} jobs wait`;
      if (!names) return { bad: true, of: (job) => own.includes(job), to: { item: own[0]!.workflow.id }, words: `${who} for ${own[0]!.asks.at(-1)}, which no runner has` };
      const several = names.includes(",");
      return { bad: true, of: (job) => own.includes(job), to: { item: names.split(", ")[0]! }, words: `${who} for ${several ? `one of ${names}, which are` : `${names}, which is`} offline` };
    }),
    ...records
      .filter(({ streak }) => streak >= FAILS)
      .map(({ workflow, streak }): Said => ({ bad: true, of: (job) => job.workflow === workflow, to: { item: workflow.id }, words: `${workflow.project}’s ${workflow.name} failed ${streak} times in a row` })),
    ...SYSTEMS.flatMap((system): Said[] => {
      const own = queued.filter((job) => poolOf(job.asks) === system && waitOf(job, known) > LONG);
      return own.length ? [{ of: (job) => own.includes(job), to: { section: "runs" }, words: `${plural(own.length, "job waits", "jobs wait")} for ${A[system]}, the longest ${about(waitOf(own[0]!, known))}` }] : [];
    }),
  ];
}

const listed = (words: readonly string[]) => (words.length < 2 ? words.join("") : `${words.slice(0, -1).join(", ")} and ${words.at(-1)}`);
/** "A new job waits about 24m for a Mac, and starts at once on Linux and at GitHub." */
function aheadOf({ schedule, known }: Known) {
  const pools = SYSTEMS.filter((system) => schedule.runners.some((runner) => runner.system === system && !isForgotten(runner, known)));
  const times = pools.map((system) => ({ system, wait: nextStart(schedule.runners, schedule.jobs, system, known) }));
  const late = times.filter(({ wait }) => wait !== undefined && wait >= MINUTE);
  const free = [...times.filter(({ wait = MINUTE }) => wait < MINUTE).map(({ system }) => (system === "macOS" ? "on a Mac" : "on Linux")), "at GitHub"];
  const gone = times.filter(({ wait }) => wait === undefined).map(({ system }) => `No ${system} runner is online.`);
  if (!pools.length) return "Everything runs on GitHub’s machines. No runner is registered.";
  if (!late.length) return [!gone.length ? "A new job starts at once, wherever it runs." : `A new job starts at once ${listed(free)}.`, ...gone].join(" ");
  return [`A new job waits about ${listed(late.map(({ system, wait }) => `${about(wait!)} for ${A[system]}`))}, and starts at once ${listed(free)}.`, ...gone].join(" ");
}

export function Verdict({ known: all, records, refused, waiting, onPoint, open }: { known: Known; records: readonly Record[]; refused?: boolean; waiting?: boolean; onPoint: (of: ((job: Job) => boolean) | undefined) => void; open: PageProps["open"] }) {
  const link = ({ to, words, of }: Said) => (
    <a {...linkTo({ view: "runners", ...to }, open)} onPointerEnter={() => onPoint(of)} onPointerLeave={() => onPoint(undefined)} onFocus={() => onPoint(of)} onBlur={() => onPoint(undefined)}>
      {words}
    </a>
  );
  if (waiting)
    return (
      <section className="mcx-runners-verdict" aria-label="Verdict">
        <Loading />
      </section>
    );
  const { schedule, known } = all;
  const problems = problemsOf(all, records);
  const [first, second] = problems;
  const running = schedule.jobs.filter((job) => isRunning(job, known));
  const slow = running.filter((job) => isSlow(job, known));
  const away = schedule.runners.filter((runner) => !isForgotten(runner, known) && !isOnline(runner, known));
  const state = refused ? "attention" : first?.bad ? "failed" : first || away.length ? "attention" : undefined;
  const words: ReactNode[] = [
    aheadOf(all),
    ...slow.map((job) => (
      <>
        {link({ of: (other) => other === job, to: { item: job.workflow.id }, words: `${job.workflow.project}’s ${job.workflow.name}` })} takes {about(known - job.started!)} so far, usually {about(job.usual)}.
      </>
    )),
    ...problems.slice(2).map((said) => <>{link({ ...said, words: said.words[0]!.toUpperCase() + said.words.slice(1) })}.</>),
  ];
  return (
    <section className="mcx-runners-verdict" aria-label="Verdict" data-state={state}>
      {state && <StateIcon state={state} />}
      <h3>
        {refused ? (
          `GitHub has refused Orbit since ${clock(known)}.`
        ) : first ? (
          <>
            {link(first)}
            {second && <>, and {link(second)}</>}.
          </>
        ) : away.length ? (
          <>
            {away.length === 1 ? link({ of: (job) => job.runner === away[0]!.name, to: { item: away[0]!.name }, words: `${away[0]!.name} is offline` }) : `${away.length} runners are offline`}, and nothing waits for {away.length === 1 ? "it" : "them"}.
          </>
        ) : running.length ? (
          "Nothing waits, and nothing keeps failing."
        ) : (
          "Nothing runs, and nothing waits."
        )}
      </h3>
      <p>
        {refused
          ? "Orbit has asked too often this hour, and may ask again at 14:41. What you see is how it was then."
          : words.map((part, index) => (
              <span key={index}>
                {index > 0 && " "}
                {part}
              </span>
            ))}
      </p>
    </section>
  );
}
