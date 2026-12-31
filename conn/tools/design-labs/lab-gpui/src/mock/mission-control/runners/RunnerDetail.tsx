// A runner's page: the timetable with a line for each of its days, what it runs against how that goes elsewhere, what it
// is, and its latest jobs.
import { useMemo } from "react";
import { Card, Cards, Detail, DetailNotice, Meter, nodeById, Pill, Properties, Property, PropertyLink, Status, Table, type Column, type PageProps } from "../shared";
import { DISK_FULL, FULL, NODE_RECORDS, nodesIn } from "../nodes/fixture";
import { Moment } from "../processes/workload";
import { useFleet } from "../recording/fleet";
import { clock, count, plural, shortDay, start } from "../recording/words";
import { busyShare, goneSince, hasFailed, isForgotten, isRunning, isWaiting, onlineTimes, paceOf, reasonOf, waited, waitOf, type Known } from "./reading";
import { DAY, type Runner, type Workflow } from "./fixture";
import { has, type Job } from "./schedule";
import { Named, percent } from "./Board";
import { Timetable, type Line, type Tick } from "./Timetable";
import { about, changeOf, placeOf, refOf, sayOf, speed } from "./words";

const DAYS = 7;
const LATEST_JOBS = 25;
const HOURS: readonly Tick[] = [3, 6, 9, 12, 15, 18, 21].map((hour) => ({ at: hour / 24, words: `${String(hour).padStart(2, "0")}:00` }));

interface Kind {
  readonly workflow: Workflow;
  readonly jobs: number;
  readonly failed: number;
  /** Against what the same jobs take on all runners. */
  readonly pace: number | undefined;
}
const kindsOf = (own: readonly Job[], at: number): readonly Kind[] =>
  [...new Set(own.map(({ workflow }) => workflow))]
    .map((workflow) => {
      const jobs = own.filter((job) => job.workflow === workflow);
      return { workflow, jobs: jobs.length, failed: jobs.filter((job) => hasFailed(job, at)).length, pace: paceOf(jobs, at) };
    })
    .sort((a, b) => b.jobs - a.jobs);
const kindColumns: readonly Column<Kind>[] = [
  { key: "name", label: "Workflow", flex: true, cell: ({ workflow }) => workflow.name, sort: ({ workflow }) => workflow.name },
  { key: "project", label: "Project", width: "92px", from: 480, cell: ({ workflow }) => workflow.project, sort: ({ workflow }) => workflow.project },
  { key: "jobs", label: "Jobs", width: "72px", align: "end", cell: ({ jobs }) => count(jobs), sort: ({ jobs }) => jobs },
  { key: "failed", label: "Failed", width: "80px", align: "end", cell: ({ failed }) => failed || "None", sort: ({ failed }) => failed },
  { key: "speed", label: "Speed", width: "112px", align: "end", cell: ({ pace }) => speed(pace), sort: ({ pace = 0 }) => pace },
];
const jobColumns = (now: number): readonly Column<Job>[] => [
  { key: "name", label: "Workflow", flex: true, cell: ({ workflow }) => workflow.name },
  { key: "change", label: "Change", width: "88px", from: 400, cell: ({ run }) => changeOf(run) },
  { key: "project", label: "Project", width: "92px", from: 620, cell: ({ workflow }) => workflow.project },
  { key: "status", label: "Status", width: "116px", cell: (job) => (isRunning(job, now) ? <Status state="running">Running</Status> : job.result === "failure" ? <Status state="failed">Failed</Status> : <Status>Succeeded</Status>) },
  { key: "waited", label: "Waited", width: "80px", from: 620, align: "end", cell: (job) => (waited(job, now) ? about(waitOf(job, now)) : "—") },
  { key: "took", label: "Took", width: "72px", from: 480, align: "end", cell: ({ started, ended }) => about(Math.min(ended!, now) - started!) },
  { key: "started", label: "Started", width: "136px", from: 560, align: "end", cell: ({ started }) => <Moment time={started!} now={now} /> },
];

export function RunnerDetail({ runner, known: all, open }: { runner: Runner; known: Known; open: PageProps["open"] }) {
  const { schedule, known, since } = all;
  const jobs = useMemo(() => schedule.jobs.filter((job) => job.runner === runner.name && job.started! <= known && job.created >= since), [schedule, runner, known, since]);
  const fleet = useFleet();
  // As full as the Nodes page says
  const node = nodesIn(NODE_RECORDS.use(), fleet.scene, fleet.history).find(({ id }) => id === runner.nodeId);
  const now = jobs.find((job) => isRunning(job, known));
  const gone = goneSince(runner, known);
  const forgotten = isForgotten(runner, known);
  const hopes = gone === undefined ? [] : schedule.jobs.filter((job) => isWaiting(job, known) && has(runner, job.asks) && reasonOf(job, schedule.runners, known).blocked);
  const today = Math.floor(known / DAY) * DAY;
  const lines = Array.from({ length: Math.min(DAYS, 1 + Math.ceil((today - since) / DAY)) }, (_, back): Line => {
    const from = today - back * DAY;
    const own = jobs.filter((job) => job.started! < from + DAY && job.ended! > from);
    const share = busyShare(runner, own, Math.max(from, since), Math.min(known, from + DAY));
    const failed = own.filter((job) => hasFailed(job, known)).length;
    return {
      id: shortDay(from),
      form: "line",
      from,
      there: onlineTimes(runner, from, Math.min(known, from + DAY)),
      bars: own.map((job) => ({ job, from: job.started!, to: job.ended! })),
      what: (
        <>
          <span>{back ? shortDay(from) : "Today"}</span>
          <em>{percent(share)}</em>
        </>
      ),
      which: (_, job) =>
        job ? (
          <>
            <Named run={job.run} name={job.workflow.name} />
            <span className="mcx-runners-end" data-tone={hasFailed(job, known) ? "bad" : undefined}>
              {hasFailed(job, known) && "Failed after "}
              {about(Math.min(job.ended!, known) - job.started!)}
            </span>
          </>
        ) : (
          <>
            <span className={own.length ? undefined : "mcx-runners-idle"}>{own.length ? plural(own.length, "job") : share === undefined ? "Offline" : "No jobs"}</span>
            {failed > 0 && (
              <span className="mcx-runners-end" data-tone="bad">
                {failed} failed
              </span>
            )}
          </>
        ),
      summary: `${shortDay(from)}: ${plural(own.length, "job")}, ${failed} failed, busy ${percent(share)} of the time.`,
    };
  });
  const kinds = kindsOf(jobs, known);
  const metrics = node?.metrics;
  const notice = hopes.length ? (
    <DetailNotice tone="error" lead={plural(hopes.length, "job waits for it.", "jobs wait for it.")}>
      {hopes[0]!.workflow.name} {refOf(hopes[0]!.run)} asks for {hopes[0]!.asks.at(-1)}, and no runner that is online has that label.
    </DetailNotice>
  ) : forgotten ? (
    <p className="mc-detail-notice">GitHub still lists it, and removes a runner by itself after 14 days without a sign of it.</p>
  ) : (
    gone !== undefined && node?.connection === "Offline" && <DetailNotice tone="error" lead={`${node.name} is offline.`}>It comes back with its node.</DetailNotice>
  );
  return (
    <Detail
      list="Runners"
      current={runner.name}
      onBack={() => open({})}
      title={runner.name}
      facts={
        <>
          {gone !== undefined ? <Status {...(!forgotten && { state: "failed" })}>{forgotten ? `Not seen for ${about(known - gone)}` : `Offline for ${about(known - gone)}`}</Status> : now ? <Status state="running">Busy</Status> : "Idle"}
          {runner.system}
          {now && (
            <PropertyLink onClick={() => open(placeOf(now.run, now.workflow.id))}>
              {now.workflow.name} {refOf(now.run)}, {about(known - now.started!)} of {about(now.usual)}
            </PropertyLink>
          )}
        </>
      }
      notices={notice}
    >
      {!forgotten && (
        <Timetable
          label={`${runner.name} by day`}
          lines={lines}
          span={DAY}
          known={known}
          ticks={HOURS}
          nameOf={(at) => `${start(shortDay(at))} ${clock(at)}`}
          what={
            <>
              <span>Day</span>
              <span>Busy</span>
            </>
          }
          which="Jobs"
          then="Jobs"
          say={(job) => sayOf(job, known)}
          leads={(job) => placeOf(job.run, job.workflow.id)}
          open={open}
        />
      )}
      <Cards columns={!forgotten}>
        {!forgotten && (
          <Card title="What it runs">
            <Table label="What it runs" columns={kindColumns} rows={kinds} rowId={({ workflow }) => workflow.id} onOpen={({ workflow }) => open({ item: workflow.id })} detail={({ workflow }, out) => out.includes("project") && workflow.project} empty="It has not run a job in 7 days." />
          </Card>
        )}
        <Properties>
          <Property icon="server" label="Node">
            {runner.nodeId ? <PropertyLink onClick={() => open({ view: "nodes", item: runner.nodeId! })}>{nodeById(runner.nodeId)!.name}</PropertyLink> : <span className="mc-quiet">No node that Orbit knows</span>}
          </Property>
          <Property icon="tag" label="Labels">
            <span className="mcx-runners-labels">
              {runner.labels.map((label) => (
                <Pill key={label}>{label}</Pill>
              ))}
            </span>
          </Property>
          {metrics && (
            <>
              <Property icon="cpu" label="CPU now">
                <Meter ratio={metrics.cores.reduce((sum, core) => sum + core, 0) / metrics.cores.length} {...FULL} />
              </Property>
              <Property icon="layers" label="Memory now">
                <Meter ratio={metrics.memory[0] / metrics.memory[1]} {...FULL} />
              </Property>
              <Property icon="database" label="Disk">
                <Meter ratio={metrics.disk[0] / metrics.disk[1]} {...DISK_FULL} />
              </Property>
            </>
          )}
        </Properties>
        {!forgotten && (
          <Card title="Latest jobs" wide>
            <Table
              label="Latest jobs"
              columns={jobColumns(known)}
              rows={[...jobs].sort((a, b) => b.started! - a.started!).slice(0, LATEST_JOBS)}
              rowId={({ id }) => String(id)}
              onOpen={(job) => open(placeOf(job.run, job.workflow.id))}
              detail={({ run, workflow }, out) => [out.includes("project") && workflow.project, out.includes("change") && changeOf(run)].filter(Boolean).join(" · ")}
              empty="It has not run a job in 7 days."
            />
          </Card>
        )}
      </Cards>
    </Detail>
  );
}
