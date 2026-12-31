// What stands under the rows: the jobs that wait now, the runners with what each does, and how each workflow did.
import type { ReactNode } from "react";
import { Moment } from "../processes/workload";
import type { Did } from "../recording/runners";
import { count, moment, percent } from "../recording/words";
import { Meter, Status, Table, type Column, type PageProps } from "../shared";
import { MINUTE, type Runner } from "./fixture";
import { goneSince, isForgotten, isRunning, isSlow, keepsFailing, LATEST, queueOf, tookOf, waitOf, type Known, type WorkflowRecord, type Waiting } from "./reading";
import { systemOf, type Job } from "./schedule";
import { Strip } from "./Strip";
import { about, changeOf, placeOf, refOf, since, titleOf } from "./words";

export const matches = (search: string, ...values: readonly (string | undefined)[]) => {
  const words = search.trim().toLowerCase();
  return !words || values.some((value) => value?.toLowerCase().includes(words));
};
/** A list under its title, as groups have it on other pages. Its headings stay on top while one is in it. */
export const Group = ({ title, count: many, children }: { title: string; count: number; children: ReactNode }) => (
  <section className="mcx-list mcx-runners-group" aria-label={title}>
    <div className="mcx-group-head">
      <h3>{title}</h3>
      <small>{many}</small>
    </div>
    {children}
  </section>
);
const Quiet = ({ children }: { children: ReactNode }) => <span className="mcx-runners-quiet">{children}</span>;

/* What waits. */

/** Who gets a runner sooner does not wait. */
const WAITS = MINUTE;
const LINES = 5;
const reason = ({ missing, turn = 0, job }: Waiting) => {
  if (!missing) return `A free ${systemOf(job.asks) === "macOS" ? "Mac" : "Linux runner"}, ${turn < MINUTE ? "any moment" : `in about ${about(turn)}`}`;
  if (!missing.length) return `A runner with the label ${(job.asks as readonly string[]).at(-1)}`;
  return `${missing.map(({ name }) => name).join(" or ")}, offline`;
};
export const waitingIn = (known: Known) => queueOf(known).waiting.filter(({ job, missing }) => missing || waitOf(job, known.known) >= WAITS);
export function WaitingList({ waiting, known, open }: { waiting: readonly Waiting[]; known: Known; open: PageProps["open"] }) {
  const rest = waiting.slice(LINES);
  const columns: readonly Column<Waiting>[] = [
    {
      key: "job",
      label: "Job",
      flex: true,
      cell: ({ job }) => (
        <span className="mcx-runners-now">
          <span>{job.workflow.name}</span>
          <Quiet>{refOf(job.run)}</Quiet>
        </span>
      ),
    },
    { key: "for", label: "Waits for", flex: true, from: 560, cell: (entry) => (entry.missing ? <Status state="attention">{reason(entry)}</Status> : reason(entry)) },
    { key: "waited", label: "Waited", width: "88px", align: "end", cell: ({ job }) => about(waitOf(job, known.known)) },
  ];
  return (
    <Group title="Waiting now" count={waiting.length}>
      <Table label="Waiting now" columns={columns} rows={waiting.slice(0, LINES)} rowId={({ job }) => String(job.id)} onOpen={({ job }) => open(placeOf(job.run, job.workflow.id))} detail={(entry, out) => out.includes("for") && `Waits for ${reason(entry).replace(/^A /, "a ")}`} />
      {rest.length > 0 && (
        <p className="mcx-runners-end">
          {rest.length} more, the longest for {about(waitOf(rest[0]!.job, known.known))}.
        </p>
      )}
    </Group>
  );
}

/* The runners. */

export interface RunnerLine {
  readonly runner: Runner;
  readonly did: Did;
  /** What it runs. */
  readonly job?: Job | undefined;
  readonly gone?: number | undefined;
}
export const lineOf = (runner: Runner, did: Did, { schedule, known }: Known): RunnerLine => ({ runner, did, job: schedule.jobs.find((job) => job.runner === runner.name && isRunning(job, known)), gone: goneSince(runner, known) });
export const progress = ({ started, usual }: Job, at: number) => (isSlow({ started, usual } as Job, at) ? `${about(at - started!)}, usually ${about(usual)}` : `${about(at - started!)} of about ${about(usual)}`);
export function Does({ line: { runner, job, gone }, at, short }: { line: Pick<RunnerLine, "runner" | "job" | "gone">; at: number; short?: boolean }) {
  if (gone !== undefined) return isForgotten(runner, at) ? `Not seen for ${about(at - gone)}` : <Status state="failed">Offline since {since(gone, at)}</Status>;
  if (!job) return "Idle";
  const slow = isSlow(job, at);
  return (
    <span className="mcx-runners-now">
      <Status state={slow ? "attention" : "running"}>
        {job.workflow.name} {refOf(job.run)}
      </Status>
      {!short && <Quiet>{progress(job, at)}</Quiet>}
    </span>
  );
}
/** What needs a person first. The others keep their place, whatever they do. */
const rank = ({ job, gone }: RunnerLine, at: number) => (gone !== undefined ? 0 : job && isSlow(job, at) ? 1 : 2);
const share = (value: number | undefined) => (value === undefined ? "—" : percent(value));

export function RunnerList({ lines, known: { known, now }, span, marks, open, empty }: { lines: readonly RunnerLine[]; known: Known; span: string; marks: { readonly marked: (line: RunnerLine) => boolean; readonly onPoint: (line: RunnerLine | undefined) => void }; open: PageProps["open"]; empty: string }) {
  const columns: readonly Column<RunnerLine>[] = [
    { key: "name", label: "Name", width: "112px", cell: ({ runner }) => runner.name, sort: ({ runner }) => runner.name },
    { key: "now", label: now - known > MINUTE ? `At ${since(known, now)}` : "Now", flex: true, cell: (line) => <Does line={line} at={known} /> },
    { key: "system", label: "System", width: "88px", from: 760, cell: ({ runner }) => runner.system, sort: ({ runner }) => runner.system },
    { key: "node", label: "Node", width: "88px", from: 680, cell: ({ runner }) => runner.nodeId ?? "—", sort: ({ runner }) => runner.nodeId ?? "" },
    { key: "used", label: `In use in ${span}`, width: "176px", from: 900, cell: ({ did }) => (did.used.total === undefined ? "—" : <Meter ratio={did.used.total} warn={2} bad={2} />), sort: ({ did }) => did.used.total ?? -1 },
    { key: "jobs", label: "Jobs", width: "72px", from: 520, align: "end", cell: ({ did }) => count(did.jobs.total ?? 0), sort: ({ did }) => did.jobs.total ?? 0 },
    { key: "failed", label: "Failed", width: "80px", from: 520, align: "end", cell: ({ did }) => (did.failed.total ? count(did.failed.total) : "None"), sort: ({ did }) => did.failed.total ?? 0 },
  ];
  return (
    <Table
      label="Runners"
      columns={columns}
      rows={[...lines].sort((a, b) => rank(a, known) - rank(b, known) || b.runner.system.localeCompare(a.runner.system) || a.runner.name.localeCompare(b.runner.name, "en", { numeric: true }))}
      rowId={({ runner }) => runner.name}
      onOpen={({ runner }) => open({ item: runner.name })}
      {...marks}
      detail={({ runner, did }, out) =>
        out.includes("used") &&
        [out.includes("node") && runner.nodeId, `${share(did.used.total)} in use in ${span}`, out.includes("jobs") && `${count(did.jobs.total ?? 0)} jobs, ${did.failed.total ? count(did.failed.total) : "none"} failed`].filter(Boolean).join(" · ")
      }
      empty={empty}
    />
  );
}

/* The workflows. */

const Failures = ({ record }: { record: WorkflowRecord }) => (keepsFailing(record) ? <Status state="failed">Last {record.streak} failed</Status> : record.failed ? `${record.failed} of ${record.over}` : record.over ? "None" : "—");
export function WorkflowList({ records, known: { known }, marks, open }: { records: readonly WorkflowRecord[]; known: Known; marks: { readonly marked: (record: WorkflowRecord) => boolean; readonly onPoint: (record: WorkflowRecord | undefined) => void }; open: PageProps["open"] }) {
  const last = ({ passes }: WorkflowRecord) => passes.at(-1)!.run.at;
  const columns: readonly Column<WorkflowRecord>[] = [
    { key: "name", label: "Workflow", flex: true, cell: ({ workflow }) => workflow.name, sort: ({ workflow }) => workflow.name },
    { key: "project", label: "Project", flex: true, from: 620, cell: ({ workflow }) => workflow.project, sort: ({ workflow }) => workflow.project },
    { key: "latest", label: `Last ${LATEST} runs`, width: `${LATEST * 6 + 16}px`, from: 560, cell: (record) => <Strip record={record} now={known} most={LATEST} /> },
    { key: "failed", label: "Failed", width: "136px", cell: (record) => <Failures record={record} />, sort: (record) => (keepsFailing(record) ? 1 : 0) + record.failed / Math.max(1, record.over) },
    { key: "usual", label: "Usually takes", width: "128px", align: "end", from: 440, cell: ({ usual }) => (usual === undefined ? "—" : about(usual)), sort: ({ usual = 0 }) => usual },
    { key: "last", label: "Last run", width: "136px", from: 760, align: "end", cell: (record) => <Moment time={last(record)} now={known} />, sort: last },
  ];
  return (
    <Table
      label="Workflows"
      columns={columns}
      rows={records}
      rowId={({ workflow }) => workflow.id}
      onOpen={({ workflow }) => open({ item: workflow.id })}
      {...marks}
      detail={({ workflow, usual, ...record }, out) => out.includes("project") && [workflow.project, out.includes("usual") && usual !== undefined && `usually ${about(usual)}`, moment(record.passes.at(-1)!.run.at, known)].filter(Boolean).join(" · ")}
      empty="No workflow matches."
    />
  );
}

/** The latest runs of one workflow. */
export function RunList({ record: { passes }, known: { known }, open }: { record: WorkflowRecord; known: Known; open: PageProps["open"] }) {
  const columns: readonly Column<(typeof passes)[number]>[] = [
    { key: "title", label: "Run", flex: true, cell: ({ run }) => titleOf(run) },
    { key: "change", label: "Change", width: "88px", from: 560, cell: ({ run }) => changeOf(run) },
    { key: "status", label: "Status", width: "120px", cell: ({ failed, ended, started }) => (failed ? <Status state="failed">Failed</Status> : ended !== undefined ? "Succeeded" : started === undefined ? "Waiting" : <Status state="running">Running</Status>) },
    { key: "took", label: "Took", width: "72px", from: 440, align: "end", cell: (pass) => { const took = tookOf(pass, known); return took === undefined ? "—" : about(took); } },
    { key: "started", label: "Started", width: "136px", from: 640, align: "end", cell: ({ run }) => <Moment time={run.at} now={known} /> },
  ];
  return (
    <Table
      label="Latest runs"
      columns={columns}
      rows={[...passes].reverse()}
      rowId={({ run }) => run.id}
      onOpen={({ run, jobs }) => open(placeOf(run, jobs[0]!.workflow.id))}
      detail={({ run }, out) => out.includes("started") && [out.includes("change") && changeOf(run) !== "—" && changeOf(run), moment(run.at, known)].filter(Boolean).join(" · ")}
    />
  );
}
