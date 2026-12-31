// The two lists under the timetable: how each workflow did, and what each push made run.
import { Meter, Status, Table, type Column, type PageProps } from "../shared";
import { Moment } from "../processes/workload";
import { FAILS, hasFailed, isRunning, isWaiting, LATEST, passOf, poolOf, SYSTEMS, tookOf, waited, type Known, type Record } from "./reading";
import type { Job, Run } from "./schedule";
import { Strip } from "./Strip";
import { about, changeOf, placeOf, refOf, titleOf } from "./words";

export const matches = (search: string, ...values: readonly string[]) => {
  const words = search.trim().toLowerCase();
  return !words || values.some((value) => value.toLowerCase().includes(words));
};
export const inJob = (search: string, { run, workflow, runner = "" }: Job) => matches(search, workflow.name, run.project, refOf(run), run.commit, runner, titleOf(run));

/** Where its jobs run, in the order of the timetable. */
const placesOf = ({ passes }: Record) => {
  const pools = new Set(passes.flatMap(({ jobs }) => jobs.map(({ asks }) => poolOf(asks))));
  return [...SYSTEMS, "github" as const].filter((pool) => pools.has(pool)).map((pool) => (pool === "github" ? "GitHub" : pool)).join(", ");
};
const Failures = ({ record: { streak, failed, over } }: { record: Record }) => (streak >= FAILS ? <Status state="failed">Last {streak} failed</Status> : failed ? `${failed} of ${over}` : over ? "None" : "—");

const workflowColumns = (now: number, most: number): readonly Column<Record>[] => [
  { key: "name", label: "Workflow", flex: true, cell: ({ workflow }) => workflow.name, sort: ({ workflow }) => workflow.name },
  { key: "project", label: "Project", flex: true, from: 620, cell: ({ workflow }) => workflow.project, sort: ({ workflow }) => workflow.project },
  { key: "on", label: "Runs on", width: "128px", from: 900, cell: placesOf, sort: placesOf },
  { key: "latest", label: `Last ${LATEST} runs`, width: `${LATEST * 6 + 16}px`, from: 560, cell: (record) => <Strip record={record} now={now} most={most} /> },
  { key: "usual", label: "Usually", width: "88px", align: "end", cell: ({ usual }) => (usual === undefined ? "—" : about(usual)), sort: ({ usual = 0 }) => usual },
  { key: "failed", label: "Failed", width: "136px", cell: (record) => <Failures record={record} />, sort: ({ failed, over, streak }) => (streak >= FAILS ? 1 : 0) + failed / Math.max(1, over) },
  { key: "last", label: "Last run", width: "136px", from: 760, align: "end", cell: ({ passes }) => <Moment time={passes.at(-1)!.run.at} now={now} />, sort: ({ passes }) => passes.at(-1)!.run.at },
];

export function WorkflowList({ records, known: { known }, pointed, onPoint, open }: { records: readonly Record[]; known: Known; pointed: Job | undefined; onPoint: (record: Record | undefined) => void; open: PageProps["open"] }) {
  // What keeps failing first, then what ran last
  const sorted = [...records].sort((a, b) => Number(b.streak >= FAILS) - Number(a.streak >= FAILS) || b.passes.at(-1)!.run.at - a.passes.at(-1)!.run.at);
  return (
    <Table
      label="Workflows"
      columns={workflowColumns(known, LATEST)}
      rows={sorted}
      rowId={({ workflow }) => workflow.id}
      onOpen={({ workflow }) => open({ item: workflow.id })}
      marked={({ workflow }) => pointed?.workflow === workflow}
      onPoint={onPoint}
      detail={({ workflow }, out) => out.includes("project") && workflow.project}
      empty="No workflow matches."
    />
  );
}

const over = (run: Run, at: number) => run.jobs.filter(({ ended = Infinity }) => ended <= at).length;
function RunState({ run, at }: { run: Run; at: number }) {
  const failed = run.jobs.filter((job) => hasFailed(job, at)).length;
  if (failed) return <Status state="failed">{failed} failed</Status>;
  if (run.jobs.some((job) => isRunning(job, at))) return <Status state="running">Running</Status>;
  return run.jobs.some((job) => isWaiting(job, at)) ? <Status>Waiting</Status> : <Status>Succeeded</Status>;
}
const runColumns = (now: number): readonly Column<Run>[] => [
  { key: "title", label: "Run", flex: true, cell: titleOf },
  { key: "change", label: "Change", width: "88px", from: 700, cell: changeOf },
  { key: "project", label: "Project", width: "92px", from: 700, cell: ({ project }) => project },
  { key: "event", label: "Event", width: "116px", from: 1100, cell: ({ event }) => event },
  { key: "status", label: "Status", width: "112px", cell: (run) => <RunState run={run} at={now} /> },
  { key: "jobs", label: "Jobs", width: "128px", from: 480, cell: (run) => <Meter ratio={over(run, now) / run.jobs.length} reading={`${over(run, now)} of ${run.jobs.length}`} warn={2} bad={2} /> },
  { key: "waited", label: "Waited", width: "80px", from: 860, align: "end", cell: (run) => { const pass = passOf(run, run.jobs, now); return run.jobs.some((job) => waited(job, now)) ? about(pass.waited) : "—"; } },
  { key: "took", label: "Took", width: "72px", from: 620, align: "end", cell: (run) => { const took = tookOf(passOf(run, run.jobs, now), now); return took === undefined ? "—" : about(took); } },
  { key: "started", label: "Started", width: "132px", from: 760, align: "end", cell: ({ at }) => <Moment time={at} now={now} /> },
];
/** As many as are looked through at once: the older ones are found by searching. */
const MOST = 100;
export function RunList({ runs, known: { known }, pointed, onPoint, open, label = "Runs", hides = [] }: { runs: readonly Run[]; known: Known; pointed?: Job | undefined; onPoint?: (run: Run | undefined) => void; open: PageProps["open"]; label?: string; hides?: readonly string[] }) {
  return (
    <Table
      label={label}
      columns={runColumns(known).filter(({ key }) => !hides.includes(key))}
      rows={runs.slice(0, MOST)}
      rowId={({ id }) => id}
      onOpen={(run) => open(placeOf(run))}
      marked={(run) => pointed?.run === run}
      {...(onPoint && { onPoint })}
      detail={(run, out) => (out.includes("change") ? [!hides.includes("project") && run.project, changeOf(run) !== "—" && changeOf(run), out.includes("took") && about(tookOf(passOf(run, run.jobs, known), known) ?? 0)].filter(Boolean).join(" · ") : null)}
      empty="No run matches."
    />
  );
}
