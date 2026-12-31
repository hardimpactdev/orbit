// The board: every runner a line, every job a bar. Over the runners of a system stands who waits for one of them, and
// under them all what runs at GitHub.
import { useMemo, useState } from "react";
import { Icon, Meter, Status, type PageProps } from "../shared";
import { clock, plural, shortDay } from "../recording/words";
import { allBusy, busyShare, goneSince, hasFailed, isForgotten, isOnline, isRunning, isSlow, isWaiting, onlineTimes, poolOf, reasonOf, spanOf, stacked, SYSTEMS, waited, waitOf, type Known, type Period } from "./reading";
import { HOUR, MINUTE, type Runner, type System } from "./fixture";
import type { Job, Run } from "./schedule";
import { Timetable, type Line, type Tick } from "./Timetable";
import { about, momentOf, placeOf, refOf, sayOf } from "./words";

/** The full hours, as many as there is room for. */
function ticksOf(from: number, period: Period): readonly Tick[] {
  const span = spanOf(period);
  const each = period === "6h" ? HOUR : 3 * HOUR;
  const found: Tick[] = [];
  for (let time = Math.ceil(from / each) * each; time < from + span; time += each) found.push({ at: (time - from) / span, words: new Date(time).getUTCHours() || period === "6h" ? clock(time) : shortDay(time) });
  return found;
}

/** A job's workflow, and what it is of: its pull request, or its project. */
export const Named = ({ run, name }: { run: Run; name: string }) => (
  <span className="mcx-runners-named">
    <span>{name}</span>
    <small>{run.pullRequest === undefined ? run.project : refOf(run)}</small>
  </span>
);

/** What a runner does at a moment. */
function Does({ runner, jobs, job: pointed, at, known, now }: { runner: Runner; jobs: readonly Job[]; job: Job | undefined; at: number; known: number; now: boolean }) {
  const job = pointed ?? jobs.find((entry) => isRunning(entry, at));
  if (job) {
    const took = Math.min(job.ended!, known) - job.started!;
    const over = isSlow(job, known);
    const failed = hasFailed(job, known);
    return (
      <>
        <Named run={job.run} name={job.workflow.name} />
        {now || job.ended! > known ? (
          <Meter ratio={over ? 1 : took / job.usual} reading={over ? `${about(took)}, usually ${about(job.usual)}` : `${about(took)} of ${about(job.usual)}`} warn={over ? 0 : 2} bad={2} />
        ) : (
          <span className="mcx-runners-end" data-tone={failed ? "bad" : undefined}>
            {failed && "Failed after "}
            {about(took)}
          </span>
        )}
      </>
    );
  }
  const gone = goneSince(runner, at);
  if (gone !== undefined && isForgotten(runner, at)) return <span className="mcx-runners-idle">Not seen for {about(at - gone)}</span>;
  if (gone !== undefined)
    return (
      <>
        <Status state="failed">Offline</Status>
        <span className="mcx-runners-end">{about(at - gone)}</span>
      </>
    );
  const last = jobs.findLast(({ ended = Infinity }) => ended <= at)?.ended;
  return (
    <>
      <span className="mcx-runners-idle">Idle</span>
      {last !== undefined && <span className="mcx-runners-end">{about(at - last)}</span>}
    </>
  );
}

/** Who waits for a runner of this system, for how long and what for: in vain first, then the longest. */
function Waits({ runners, jobs, at, now, most }: { runners: readonly Runner[]; jobs: readonly Job[]; at: number; now: boolean; most: number }) {
  const waiting = jobs.filter((job) => isWaiting(job, at)).sort((a, b) => Number(reasonOf(b, runners, at).blocked) - Number(reasonOf(a, runners, at).blocked) || a.created - b.created);
  if (!waiting.length) return <p className="mcx-runners-idle">{now ? "Nothing waits" : "Nothing waited"}</p>;
  const shown = waiting.length > most ? waiting.slice(0, most - 1) : waiting;
  const rest = waiting.slice(shown.length);
  return (
    <ul>
      {shown.map((job) => {
        const { able, blocked } = reasonOf(job, runners, at);
        return (
          <li key={job.id}>
            <Named run={job.run} name={job.workflow.name} />
            <span className="mcx-runners-end" data-tone={blocked ? "warning" : undefined}>
              {blocked && `needs ${able[0]?.name ?? job.asks.at(-1)} · `}
              {about(waitOf(job, at))}
            </span>
          </li>
        );
      })}
      {rest.length > 0 && (
        <li>
          <span className="mcx-runners-idle">{rest.length} more</span>
          <span className="mcx-runners-end">{about(waitOf(rest[0]!, at))}</span>
        </li>
      )}
    </ul>
  );
}
/** The workflows of these jobs: the first, and how many more. */
const namesOf = (jobs: readonly Job[]) => {
  const names = [...new Set(jobs.map(({ workflow }) => workflow.name))];
  return names.length > 1 ? `${names[0]} +${names.length - 1}` : names[0]!;
};
/** What runs at GitHub: by what started it, as that has a job on many machines at once. */
function Hosted({ jobs, at, job: pointed }: { jobs: readonly Job[]; at: number; job: Job | undefined }) {
  const running = jobs.filter((job) => isRunning(job, at));
  if (!running.length) return <p className="mcx-runners-idle">Nothing runs</p>;
  const groups = [...new Set(running.map(({ run }) => run))].sort((a, b) => b.at - a.at).map((run) => [run, running.filter((job) => job.run === run)] as const);
  const shown = groups.length > 4 ? groups.slice(0, 3) : groups;
  const rest = groups.slice(shown.length);
  return (
    <ul>
      {shown.map(([run, own]) => (
        <li key={run.id} data-on={pointed?.run === run || undefined}>
          <Named run={run} name={namesOf(own)} />
          <span className="mcx-runners-end">{plural(own.length, "job")}</span>
        </li>
      ))}
      {rest.length > 0 && (
        <li>
          <span className="mcx-runners-idle">{rest.length} more</span>
          <span className="mcx-runners-end">{plural(rest.reduce((sum, [, own]) => sum + own.length, 0), "job")}</span>
        </li>
      )}
    </ul>
  );
}

const waitedUntil = ({ started = Infinity }: Job) => started;
const WAITING_LINES = 3;
/** With more runners of a system than this, those that did nothing share a line. */
const FEW = 6;
export const percent = (share: number | undefined) => (share === undefined ? "–" : `${Math.round(share * 100)}%`);

export function Board({ known: all, period, lit, onPoint, open, quiet }: { known: Known; period: Period; lit: ((job: Job) => boolean) | undefined; onPoint: (job: Job | undefined) => void; open: PageProps["open"]; quiet?: boolean }) {
  const { schedule, now, known, since } = all;
  const span = spanOf(period);
  const from = now - span;
  const jobs = useMemo(() => schedule.jobs.filter(({ created }) => created >= since), [schedule, since]);
  // The stacks keep their order while time goes on
  const { waits, hosted, rows } = useMemo(() => {
    const hosted = jobs.filter(({ asks }) => asks === "github");
    const waits = new Map(SYSTEMS.map((system) => [system, jobs.filter((job) => poolOf(job.asks) === system)]));
    const rows = new Map([
      ...stacked(hosted, (job) => [job.started!, job.ended!]),
      ...SYSTEMS.flatMap((system) => [...stacked(waits.get(system)!.filter((job) => waited(job, Infinity)), (job) => [job.created, job.started ?? Infinity])]),
    ]);
    return { waits, hosted, rows };
  }, [jobs]);
  const shown = schedule.runners.filter((runner) => !isForgotten(runner, known));
  const [unfolded, setUnfolded] = useState<readonly string[]>([]);
  const start = Math.max(from, since);
  const minute = Math.floor(known / MINUTE);
  const full = useMemo(() => new Map(SYSTEMS.map((system) => [system, allBusy(shown.filter((runner) => runner.system === system), jobs, start, known)])), [jobs, period, minute]);

  /** What does not follow the clock, so that nothing moves under who looks: which runners share a line, and for how many
   *  that wait at once there is room. */
  const fixed = useMemo(
    () =>
      new Map(
        SYSTEMS.map((system) => {
          const own = waits.get(system)!;
          const worked = new Set(own.filter(({ started = Infinity, ended = 0 }) => started <= known && ended > from).map(({ runner }) => runner));
          const there = shown.filter((runner) => runner.system === system);
          const most = Math.max(0, ...own.filter((job) => job.created <= known && waitedUntil(job) > from && waited(job, known)).map((job) => rows.get(job)! + 1));
          return [system, { idle: there.length > FEW ? there.filter((runner) => !worked.has(runner.name) && isOnline(runner, known)) : [], room: Math.min(WAITING_LINES, Math.max(2, most)) }] as const;
        }),
      ),
    [jobs, period],
  );
  const poolLine = (system: System, runners: readonly Runner[]): Line => {
    const own = waits.get(system)!;
    const online = runners.filter((runner) => isOnline(runner, known)).length;
    const time = full.get(system)!;
    const bars = own.filter((job) => job.created <= known && waitedUntil(job) > from && waited(job, known)).map((job) => ({ job, from: job.created, ...(waitedUntil(job) <= known && { to: job.started! }), row: rows.get(job)!, waits: reasonOf(job, runners, known).blocked ? ("in vain" as const) : ("its turn" as const) }));
    const { room } = fixed.get(system)!;
    return {
      id: system,
      form: "stack",
      head: true,
      from,
      room,
      bars,
      what: (
        <>
          <b>{system}</b>
          <small>
            {quiet && "–"}
            <span hidden={quiet}>
              {online} of {runners.length} online
            </span>
            {!quiet && <span>{time >= MINUTE ? `all busy ${about(time)}` : "never all busy"}</span>}
          </small>
        </>
      ),
      which: (at) => <Waits runners={runners} jobs={own} at={at ?? known} now={at === undefined} most={room} />,
      summary: `Waiting for ${system}: ${plural(own.filter((job) => isWaiting(job, known)).length, "job")} now. All runners were busy for ${about(time)}.`,
    };
  };
  const runnerLine = (runner: Runner): Line => {
    const own = jobs.filter((job) => job.runner === runner.name && job.started! <= known && job.ended! > from);
    const share = busyShare(runner, own, start, known);
    return {
      id: runner.name,
      form: "line",
      from,
      there: onlineTimes(runner, start, known),
      bars: own.map((job) => ({ job, from: job.started!, to: job.ended! })),
      what: (
        <>
          <span>{runner.name}</span>
          <small>{runner.nodeId}</small>
          <em>{quiet ? "–" : percent(share)}</em>
        </>
      ),
      to: { item: runner.name },
      which: (at, job) => <Does runner={runner} jobs={own} job={job} at={at ?? known} known={known} now={at === undefined} />,
      summary: `${runner.name}: ${plural(own.length, "job")}, busy ${percent(share)} of the time.`,
    };
  };
  /** Runners of which there is nothing to see: one line, until they are asked for. */
  const folded = (id: string, runners: readonly Runner[], words: string): readonly Line[] => {
    if (!runners.length) return [];
    const on = unfolded.includes(id);
    const line: Line = {
      id,
      form: "line",
      from,
      bars: [],
      what: (
        <span className="mcx-runners-idle mcx-runners-fold">
          {plural(runners.length, "other")}
          <Icon name={on ? "chevron-up" : "chevron-down"} />
        </span>
      ),
      run: { on, press: () => setUnfolded(on ? unfolded.filter((other) => other !== id) : [...unfolded, id]) },
      which: () => <span className="mcx-runners-idle">{words}</span>,
      summary: `${plural(runners.length, "other runner")}. ${words}.`,
    };
    return [line, ...(on ? runners.map(runnerLine) : [])];
  };
  const linesOf = (system: System): readonly Line[] => {
    const all = schedule.runners.filter((runner) => runner.system === system);
    const there = all.filter((runner) => !isForgotten(runner, known));
    const old = all.filter((runner) => isForgotten(runner, known));
    if (!all.length) return [];
    const { idle } = fixed.get(system)!;
    const begun = idle.filter(({ name }) => waits.get(system)!.some((job) => job.runner === name && isRunning(job, known)));
    return [
      poolLine(system, there),
      ...there.filter((runner) => !idle.includes(runner)).map(runnerLine),
      ...folded(`${system}, idle`, idle, begun.length ? `${plural(begun.length, "job")} now` : "Idle all the time"),
      ...folded(`${system}, old`, old, old.length ? `Not seen for ${about(known - Math.max(...old.map((runner) => goneSince(runner, known)!)))} or more` : ""),
    ];
  };
  /** All of a moment, for who hears it. */
  const tell = (at: number) => {
    const own = jobs.filter((job) => job.runner !== undefined && isRunning(job, at));
    const waiting = jobs.filter((job) => job.asks !== "github" && isWaiting(job, at));
    return [
      waiting.length ? `Waiting: ${waiting.map(({ workflow }) => workflow.name).join(", ")}.` : "Nothing waits.",
      own.length ? `Running: ${own.map(({ runner, workflow, run }) => `${workflow.name} ${refOf(run)} on ${runner}`).join(", ")}.` : "All runners are idle.",
      `At GitHub: ${plural(hosted.filter((job) => isRunning(job, at)).length, "job")}.`,
    ].join(" ");
  };
  const most = Math.max(0, ...hosted.filter((job) => job.ended! > from && job.started! <= known).map((job) => rows.get(job)! + 1));
  const lines: readonly Line[] = [
    ...SYSTEMS.flatMap(linesOf),
    {
      id: "GitHub",
      form: "stack",
      head: true,
      from,
      room: 4,
      bars: hosted.filter((job) => job.started! <= known && job.ended! > from).map((job) => ({ job, from: job.started!, to: job.ended!, row: rows.get(job)! })),
      what: (
        <>
          <b>GitHub</b>
          <small>{quiet ? "–" : `at most ${plural(most, "job")} at once`}</small>
        </>
      ),
      which: (at, job) => <Hosted jobs={hosted} at={at ?? known} job={job} />,
      summary: `GitHub’s machines: ${plural(hosted.filter((job) => isRunning(job, known)).length, "job")} now, at most ${most} at once.`,
    },
  ];
  return (
    <Timetable
      label="Runners over time"
      lines={lines}
      span={span}
      known={known}
      now={now}
      since={since}
      ticks={ticksOf(from, period)}
      nameOf={(time) => momentOf(time, now)}
      what={
        <>
          <span>Runner</span>
          <span>Busy</span>
        </>
      }
      which={known < now - MINUTE ? `At ${clock(known)}` : "Now"}
      lit={lit}
      onPoint={onPoint}
      tell={tell}
      say={(job) => sayOf(job, known)}
      leads={(job) => placeOf(job.run, job.workflow.id)}
      open={open}
      {...(quiet && { quiet })}
    />
  );
}
