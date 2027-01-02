// A runner's page: what it does now, how much of each day it was in use and how its jobs went, what it is, and its
// latest jobs.
import { useMemo } from "react";
import { DISK_FULL, FULL, NODE_RECORDS, nodesIn } from "../nodes/fixture";
import { Moment } from "../processes/workload";
import { useFleet } from "../recording/fleet";
import { historyOf } from "../recording/history";
import { Recording } from "../recording/Recording";
import { rowsOfRunner, type Tally } from "../recording/runners";
import { moment, plural } from "../recording/words";
import { Card, Cards, Detail, DetailNotice, Meter, nodeById, Pill, Properties, Property, PropertyLink, Status, Table, type Column, type PageProps } from "../shared";
import type { Runner } from "./fixture";
import { Does, progress } from "./Lists";
import { goneSince, isForgotten, isRunning, paceOf, queueOf, waitOf, type Known } from "./reading";
import type { Job } from "./schedule";
import { about, changeOf, placeOf } from "./words";

const LATEST_JOBS = 25;
const jobColumns = (now: number): readonly Column<Job>[] => [
  { key: "name", label: "Workflow", flex: true, cell: ({ workflow }) => workflow.name },
  { key: "project", label: "Project", width: "92px", from: 620, cell: ({ workflow }) => workflow.project },
  { key: "change", label: "Change", width: "88px", from: 480, cell: ({ run }) => changeOf(run) },
  { key: "status", label: "Status", width: "116px", cell: (job) => (isRunning(job, now) ? <Status state="running">Running</Status> : job.fails ? <Status state="failed">Failed</Status> : "Succeeded") },
  { key: "waited", label: "Waited", width: "80px", from: 760, align: "end", cell: (job) => about(waitOf(job, now)) },
  { key: "took", label: "Took", width: "72px", from: 480, align: "end", cell: ({ started, ended }) => about(Math.min(ended!, now) - started!) },
  { key: "started", label: "Started", width: "136px", from: 560, align: "end", cell: ({ started }) => <Moment time={started!} now={now} /> },
];
/** A few percent are chance. */
const speed = (pace: number) => (Math.abs(pace - 1) < 0.06 ? "As fast as the others" : `${Math.abs(Math.round((pace - 1) * 100))}% ${pace > 1 ? "slower" : "faster"} than the others`);

export function RunnerDetail({ runner, known: all, tally, open }: { runner: Runner; known: Known; tally: Tally; open: PageProps["open"] }) {
  const { schedule, known, since } = all;
  const fleet = useFleet();
  // A column a day, whatever the lists show
  const history = useMemo(() => historyOf("30d", fleet.scene), [fleet.scene]);
  const tracks = useMemo(() => rowsOfRunner(runner, all, tally, history), [runner, tally, history]);
  const jobs = schedule.jobs.filter((job) => job.runner === runner.name && job.started! <= known && job.created >= since);
  // As full as the Nodes page says
  const node = nodesIn(NODE_RECORDS.use(), fleet.scene, fleet.history).find(({ id }) => id === runner.nodeId);
  const job = jobs.find((entry) => isRunning(entry, known));
  const gone = goneSince(runner, known);
  const forgotten = isForgotten(runner, known);
  const hopes = queueOf(all).waiting.filter(({ missing }) => missing?.includes(runner));
  const pace = paceOf(jobs, known);
  const { metrics } = node ?? {};
  const does = <Does line={{ runner, job, gone }} at={known} short />;
  const notice = hopes.length ? (
    <DetailNotice tone="error" lead={plural(hopes.length, "job cannot start without it.", "jobs cannot start without it.")}>
      {hopes[0]!.job.workflow.name} has waited for {about(waitOf(hopes[0]!.job, known))}.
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
          {job ? <PropertyLink onClick={() => open(placeOf(job.run, job.workflow.id))}>{does}</PropertyLink> : does}
          {job && progress(job, known)}
          {runner.system}
        </>
      }
      notices={notice}
    >
      {!forgotten && <Recording history={history} tracks={tracks} open={open} />}
      <Cards>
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
          {pace !== undefined && (
            <Property icon="fast" label="Speed">
              {speed(pace)}
            </Property>
          )}
          {metrics && (
            <>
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
          <Card title="Latest jobs">
            <Table
              label="Latest jobs"
              columns={jobColumns(known)}
              rows={[...jobs].sort((a, b) => b.started! - a.started!).slice(0, LATEST_JOBS)}
              rowId={({ id }) => String(id)}
              onOpen={(entry) => open(placeOf(entry.run, entry.workflow.id))}
              detail={({ run, started, workflow }, out) => out.includes("started") && [out.includes("change") && changeOf(run) !== "—" && changeOf(run), workflow.project, moment(started!, known)].filter(Boolean).join(" · ")}
              empty="It has not run a job lately."
            />
          </Card>
        )}
      </Cards>
    </Detail>
  );
}
