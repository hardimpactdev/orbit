// A workflow's page: its latest runs side by side, where its jobs run and how that goes there, and the runs as a list.
import { useState } from "react";
import { useSize } from "../recording/Chart";
import { StatisticText } from "../../Statistic";
import { Card, Cards, Detail, DetailNotice, PropertyLink, Status, Table, type Column, type PageProps } from "../shared";
import { count, moment, when } from "../recording/words";
import { FAILS, isRunning, LATEST, paceOf, tookOf, waited, waitOf, type Known, type Pass, type Record } from "./reading";
import { linkTo } from "../recording/Recording";
import { RunList } from "./Lists";
import type { Job } from "./schedule";
import { about, changeOf, placeOf, speed, titleOf } from "./words";

/** The latest runs as columns, as high as they took long, against what is usual. */
function Passes({ record: { passes, usual, failed, over }, now, open }: { record: Record; now: number; open: PageProps["open"] }) {
  const [box, { width, height }] = useSize<HTMLDivElement>();
  const [at, setAt] = useState<number>();
  const shown = Math.min(at ?? passes.length - 1, passes.length - 1);
  const pass = passes[shown]!;
  const took = (entry: Pass) => tookOf(entry, now) ?? 0;
  const top = Math.max(1, ...passes.map(took), (usual ?? 0) * 1.25);
  const [head, foot] = [14, 8];
  const y = (value: number) => height - foot - (value / top) * (height - head - foot);
  const slot = width / LATEST;
  const go = (next: number) => setAt(Math.max(0, Math.min(passes.length - 1, next)));
  return (
    <div className="mcx-runners-passes" role="group" aria-label="Latest runs">
      <div className="mcx-runners-what">
        <StatisticText label="Usually" value={usual === undefined ? "–" : about(usual)} />
        <span className="mcx-runners-idle">
          {failed || "None"} of {over} failed
        </span>
      </div>
      <div
        ref={box}
        className="mcx-runners-when"
        role="slider"
        tabIndex={0}
        aria-label="Run"
        aria-valuemin={1}
        aria-valuemax={passes.length}
        aria-valuenow={shown + 1}
        aria-valuetext={`${titleOf(pass.run)}, ${pass.failed ? "failed after" : pass.ended === undefined ? "runs for" : "took"} ${about(took(pass))}, ${when(pass.run.at, now)}`}
        onKeyDown={(event) => {
          if (event.key === "Enter") return open(placeOf(pass.run));
          const next = { ArrowLeft: shown - 1, ArrowRight: shown + 1, Home: 0, End: passes.length - 1 }[event.key];
          if (event.key === "Escape") setAt(undefined);
          if (next === undefined) return;
          event.preventDefault();
          go(next);
        }}
        onPointerMove={(event) => go(Math.floor((event.clientX - event.currentTarget.getBoundingClientRect().left) / slot) - (LATEST - passes.length))}
        onPointerLeave={(event) => event.pointerType !== "touch" && setAt(undefined)}
        onBlur={() => setAt(undefined)}
        onClick={() => at !== undefined && open(placeOf(pass.run))}
      >
        {width > 0 && (
          <svg width={width} height={height} aria-hidden="true">
            {passes.map((entry, index) => {
              const high = Math.max(2, height - foot - y(took(entry)));
              return <rect key={entry.run.id} className="mcx-runners-bar" data-tone={entry.failed ? "failed" : entry.ended === undefined ? "runs" : "done"} data-back={(at !== undefined && index !== shown) || undefined} x={(LATEST - passes.length + index) * slot + 1} y={height - foot - high} width={Math.max(2, Math.min(40, slot - 2))} height={high} rx={2} />;
            })}
            {usual !== undefined && <path className="mcx-runners-usual" d={`M0 ${Math.round(y(usual)) + 0.5}H${width}`} />}
          </svg>
        )}
      </div>
      <div className="mcx-runners-which">
        <a className="mcx-runners-pass" {...linkTo(placeOf(pass.run), open)}>
          <span>{titleOf(pass.run)}</span>
          <Status {...(pass.failed ? { state: "failed" as const } : pass.ended === undefined ? { state: "running" as const } : {})}>
            {pass.failed ? "Failed after " : pass.ended === undefined ? "Runs for " : "Took "}
            {about(took(pass))}
          </Status>
          <small>
            {changeOf(pass.run) === "—" ? "" : `${changeOf(pass.run)} · `}
            {moment(pass.run.at, now)}
          </small>
        </a>
      </div>
    </div>
  );
}

interface Place {
  readonly name: string;
  readonly own: boolean;
  readonly jobs: readonly Job[];
}
const placeColumns: readonly Column<Place>[] = [
  { key: "name", label: "Runner", flex: true, cell: ({ name }) => name },
  { key: "jobs", label: "Jobs", width: "80px", align: "end", cell: ({ jobs }) => count(jobs.length), sort: ({ jobs }) => jobs.length },
  { key: "failed", label: "Failed", width: "88px", align: "end", cell: ({ jobs }) => jobs.filter(({ result }) => result === "failure").length || "None", sort: ({ jobs }) => jobs.filter(({ result }) => result === "failure").length },
  { key: "speed", label: "Speed", width: "112px", align: "end", cell: ({ jobs }) => speed(paceOf(jobs, Infinity)), sort: ({ jobs }) => paceOf(jobs, Infinity) ?? 0 },
  { key: "wait", label: "Longest wait", width: "128px", from: 480, align: "end", cell: ({ jobs }) => { const longest = Math.max(...jobs.map((job) => waitOf(job, Infinity))); return jobs.some((job) => waited(job, Infinity)) ? about(longest) : "—"; } },
];

export function WorkflowDetail({ record, known: all, open }: { record: Record; known: Known; open: PageProps["open"] }) {
  const { workflow, passes, streak } = record;
  const { schedule, known, since } = all;
  const fails = streak >= FAILS;
  const well = passes.findLast(({ failed, ended }) => !failed && ended !== undefined);
  const first = passes.filter(({ ended }) => ended !== undefined).at(-streak)!;
  const jobs = schedule.jobs.filter((job) => job.workflow === workflow && job.created >= since && (job.ended ?? Infinity) <= known);
  const places = [...new Set(jobs.map(({ runner }) => runner ?? "GitHub"))].sort((a, b) => Number(a === "GitHub") - Number(b === "GitHub") || a.localeCompare(b, "en", { numeric: true })).map((name): Place => ({ name, own: name !== "GitHub", jobs: jobs.filter(({ runner = "GitHub" }) => runner === name) }));
  const runs = passes.map(({ run, jobs }) => ({ ...run, jobs })).reverse();
  return (
    <Detail
      list="Runners"
      current={`${workflow.project} ${workflow.name}`}
      onBack={() => open({})}
      title={workflow.name}
      facts={
        <>
          {fails ? <Status state="failed">Last {streak} failed</Status> : passes.some((pass) => pass.jobs.some((job) => isRunning(job, known))) ? <Status state="running">Running</Status> : "Idle"}
          <PropertyLink onClick={() => open({ view: "projects", item: workflow.project })}>{workflow.project}</PropertyLink>
          {workflow.jobs.length === 1 ? "1 job in a run" : `${workflow.jobs.length} jobs in a run`}
        </>
      }
      notices={
        fails &&
        well && (
          <DetailNotice tone="error" lead={`Fails since ${when(first.run.at, known)}.`}>
            The last run that went well: {titleOf(well.run)}, {changeOf(well.run)}, {when(well.run.at, known)}.
          </DetailNotice>
        )
      }
    >
      <Passes record={record} now={known} open={open} />
      <Cards>
        {places.some(({ own }) => own) && (
          <Card title="Where it ran" count="7 days">
            <Table label="Where it ran" columns={placeColumns} rows={places} rowId={({ name }) => name} onOpen={({ name, own }) => own && open({ item: name })} />
          </Card>
        )}
        <Card title="Latest runs" count={runs.length}>
          <RunList label="Latest runs" runs={runs} known={all} open={open} hides={workflow.jobs.length === 1 ? ["project", "jobs"] : ["project"]} />
        </Card>
      </Cards>
    </Detail>
  );
}
