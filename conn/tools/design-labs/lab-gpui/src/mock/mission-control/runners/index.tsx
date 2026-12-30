// The Runners page: the nodes that run CI jobs, the jobs they run and wait for, and how each runner did.
import { useState, type ReactNode } from "react";
import {
  Card,
  Cards,
  EmptyState,
  Failed,
  Loading,
  Page,
  Status,
  Table,
  useLabChoice,
  type Column,
  type PageProps,
  stateOf,
} from "../shared";
import { CiNodeCard, PlacesLegend } from "./CiNodeCard";
import { CI_NODES, JOBS, WINDOW_HOURS, type Job } from "./fixture";
import { ago, duration, percent } from "./words";
import "./runners.css";

const SPAN = `last ${WINDOW_HOURS} h`;
const STATES = ["ready", "loading", "error", "empty", "refresh failed", "partly read", "stale"];

const isActive = (job: Job) => job.state === "In progress" || job.state === "Queued";
const JobState = ({ job }: { job: Job }) => (
  <Status state={stateOf(job.state)}>{job.state}</Status>
);
const openJob = (job: Job) => window.open(`https://example.com/${job.repository}/actions/jobs/${job.id}`, "_blank", "noopener");

const jobColumns: readonly Column<Job>[] = [
  { key: "job", label: "Job", flex: true, cell: (job) => job.job },
  { key: "repository", label: "Repository", flex: true, cell: (job) => job.repository, muted: true, from: 720 },
  { key: "workflow", label: "Workflow", flex: true, cell: (job) => job.workflow, muted: true, from: 720 },
  { key: "runner", label: "Runner", cell: (job) => job.runner ?? "—", muted: true, from: 400 },
];
const activeColumns: readonly Column<Job>[] = [
  ...jobColumns,
  { key: "state", label: "State", cell: (job) => <JobState job={job} /> },
  { key: "since", label: "Since", align: "end", cell: (job) => duration(job.since), sort: (job) => job.since ?? 0, muted: true },
];
const recentColumns: readonly Column<Job>[] = [
  ...jobColumns,
  { key: "result", label: "Result", cell: (job) => <JobState job={job} /> },
  { key: "wait", label: "Wait", align: "end", cell: (job) => duration(job.wait), sort: (job) => job.wait ?? -1, muted: true, from: 720 },
  { key: "run", label: "Run", align: "end", cell: (job) => duration(job.run), sort: (job) => job.run ?? -1, muted: true, from: 480 },
  { key: "ended", label: "Ended", align: "end", cell: (job) => ago(job.ended ?? 0), sort: (job) => job.ended ?? 0, muted: true },
];

const RUNNERS = CI_NODES.flatMap((node) => node.runners.map((runner) => ({ ...runner, node: node.id })));
type RunnerRow = (typeof RUNNERS)[number];
const failureShare = (runner: RunnerRow) => (runner.jobs ? runner.failed / runner.jobs : 0);
const busyShare = (runner: RunnerRow) => runner.busySeconds / (WINDOW_HOURS * 3600);
const runnerColumns: readonly Column<RunnerRow>[] = [
  { key: "runner", label: "Runner", flex: true, cell: (runner) => runner.name },
  { key: "node", label: "Node", cell: (runner) => runner.node, muted: true, from: 640 },
  { key: "jobs", label: "Jobs", align: "end", cell: (runner) => runner.jobs, sort: (runner) => runner.jobs, muted: true },
  {
    key: "failed",
    label: "Failed",
    align: "end",
    cell: (runner) =>
      runner.jobs ? (
        <span data-failed={runner.failed > 0 || undefined} className="mcx-runners-failed">
          {runner.failed} ({percent(failureShare(runner))})
        </span>
      ) : (
        "—"
      ),
    sort: failureShare,
    muted: true,
  },
  { key: "wait", label: "Queue wait", align: "end", cell: (runner) => duration(runner.wait), sort: (runner) => runner.wait ?? -1, muted: true, from: 480 },
  { key: "run", label: "Run time", align: "end", cell: (runner) => duration(runner.run), sort: (runner) => runner.run ?? -1, muted: true, from: 400 },
  { key: "busy", label: "Busy", align: "end", cell: (runner) => percent(busyShare(runner)), sort: busyShare, muted: true, from: 640 },
];

export default function RunnersPage({ open }: PageProps) {
  const state = useLabChoice("Mission Control", "runnersState", "Runners", STATES);
  const [search, setSearch] = useState("");
  const [retried, setRetried] = useState(false);
  const words = search.trim().toLowerCase();
  const has = (...values: (string | undefined)[]) => !words || values.some((value) => value?.toLowerCase().includes(words));

  if (state === "loading" || state === "empty" || (state === "error" && !retried)) {
    return (
      <Page label="Runners">
        {state === "loading" ? (
          <Loading label="Loading runners…" />
        ) : state === "empty" ? (
          <EmptyState icon="workflow" title="No CI nodes">
            No node has an active ci-runner role.
          </EmptyState>
        ) : (
          <Failed title="Runners not loaded" message="The Hub did not answer in time." retry={() => setRetried(true)} />
        )}
      </Page>
    );
  }

  const jobs = JOBS.filter((job) => has(job.repository, job.workflow, job.job, job.runner, job.state));
  const active = jobs.filter(isActive);
  const recent = jobs.filter((job) => !isActive(job));
  const runners = RUNNERS.filter((runner) => has(runner.name, runner.node));
  // What the lists of jobs leave out, under each of them.
  const note: ReactNode = state === "partly read" && (
    <p className="mcx-runners-note">
      <Status state="attention">Partly read: example-org/ledger</Status>
    </p>
  );
  const where = (job: Job) => `${job.repository} · ${job.workflow}`;
  return (
    <Page label="Runners" line={false} search={search} onSearch={setSearch}>
      {state === "refresh failed" && (
        <p className="mcx-runners-note">
          <Status state="attention">Refresh failed, showing the previous snapshot: the Hub did not answer in time.</Status>
        </p>
      )}
      <div className="mcx-runners-nodes">
        <Cards columns>
          {CI_NODES.map((node, index) =>
            state !== "stale" ? (
              <CiNodeCard key={node.id} node={node} open={open} />
            ) : index === 0 ? (
              <CiNodeCard key={node.id} node={{ ...node, runners: [] }} open={open} stale="no runner state" metrics={false} />
            ) : (
              <CiNodeCard key={node.id} node={node} open={open} stale="metrics outdated" />
            ),
          )}
        </Cards>
        <PlacesLegend />
      </div>
      <Cards>
        <Card title="Running and queued" count={active.length}>
          <Table
            label="Running and queued"
            roomy
            rows={active}
            rowId={(job) => String(job.id)}
            columns={activeColumns}
            onOpen={openJob}
            detail={where}
            empty="No running or queued jobs."
          />
          {note}
        </Card>
        <Card title={`Runners, ${SPAN}`} count={runners.length}>
          <Table
            label={`Runners, ${SPAN}`}
            roomy
            rows={runners}
            rowId={(runner) => runner.name}
            columns={runnerColumns}
            detail={(runner) => `${runner.node} · busy ${percent(busyShare(runner))}`}
            empty="No runners."
          />
          {note}
        </Card>
        <Card title={`Recent jobs, ${SPAN}`} count={recent.length}>
          <Table
            label={`Recent jobs, ${SPAN}`}
            roomy
            rows={recent}
            rowId={(job) => String(job.id)}
            columns={recentColumns}
            onOpen={openJob}
            detail={(job) => `${where(job)} · wait ${duration(job.wait)}`}
            empty="No completed jobs."
          />
          {note}
        </Card>
      </Cards>
    </Page>
  );
}
