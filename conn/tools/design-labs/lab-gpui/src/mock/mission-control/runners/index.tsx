// The Runners page: whether CI is well, a timetable of who ran what and what waits, and how each workflow did.
import { useMemo, useState } from "react";
import { EmptyState, Failed, Missing, Page, PanelBarButton, type PageProps } from "../shared";
import { recordsOf } from "./reading";
import { Board } from "./Board";
import { PeriodChoice, useKnown } from "./known";
import { inJob, RunList, WorkflowList } from "./Lists";
import { RunnerDetail } from "./RunnerDetail";
import type { Job } from "./schedule";
import { Verdict } from "./Verdict";
import { WorkflowDetail } from "./WorkflowDetail";
import "./runners.css";

export default function RunnersPage({ item, section, open }: PageProps) {
  const { state, known, period } = useKnown();
  const [search, setSearch] = useState("");
  const [pointed, setPointed] = useState<Job>();
  const [listed, setListed] = useState<{ readonly has: (job: Job) => boolean }>();
  const records = useMemo(() => recordsOf(known), [known]);
  const runner = known.schedule.runners.find(({ name }) => name === item);
  const record = records.find(({ workflow }) => workflow.id === item);
  if (runner) return <RunnerDetail key={item} runner={runner} known={known} open={open} />;
  if (record) return <WorkflowDetail key={item} record={record} known={known} open={open} />;
  if (item)
    return (
      <Missing list="Runners" current={item} onBack={() => open({})}>
        No runner and no workflow has this name.
      </Missing>
    );
  if (state === "error" || state === "no access" || state === "nothing yet")
    return (
      <Page label="Runners">
        {state === "error" ? (
          <Failed title="Runners not loaded" message="The Hub did not answer in time." retry={() => {}} />
        ) : state === "nothing yet" ? (
          <EmptyState icon="workflow" title="Nothing has run yet">
            Once GitHub Actions runs a job of one of your projects, it shows here with the runner that took it.
          </EmptyState>
        ) : (
          <EmptyState icon="lock" title="Orbit cannot read GitHub Actions">
            Its GitHub App needs to be allowed to read Actions and self-hosted runners.
          </EmptyState>
        )}
      </Page>
    );
  const waiting = state === "loading";
  const byRun = section === "runs";
  const has = search.trim() ? (job: Job) => inJob(search, job) : undefined;
  const runs = known.schedule.runs.filter((run) => run.at <= known.known && run.at >= known.since && (!has || run.jobs.some(has))).reverse();
  const point = <T,>(of: T | undefined, test: (job: Job, of: T) => boolean) => setListed(of && { has: (job) => test(job, of) });
  return (
    <Page
      label="Runners"
      period={<PeriodChoice />}
      rows={
        <>
          <Verdict known={known} records={records} refused={state === "GitHub refused"} waiting={waiting} onPoint={(has) => setListed(has && { has })} open={open} />
          <Board key={state} known={known} period={period} lit={listed?.has ?? has} onPoint={setPointed} open={open} quiet={waiting} />
        </>
      }
      line={false}
      search={search}
      onSearch={setSearch}
      searchLabel="Search workflows and runs"
      filters={<ListSwitch byRun={byRun} open={open} />}
    >
      {waiting ? null : byRun ? (
        <RunList runs={runs} known={known} pointed={pointed} onPoint={(run) => point(run, (job, of) => job.run === of)} open={open} />
      ) : (
        <WorkflowList records={records.filter(({ passes }) => !has || passes.some(({ jobs }) => jobs.some(has)))} known={known} pointed={pointed} onPoint={(record) => point(record, (job, of) => job.workflow === of.workflow)} open={open} />
      )}
    </Page>
  );
}

/** Two lists of the same jobs: how each workflow did, and what each push made run. */
const ListSwitch = ({ byRun, open }: { byRun: boolean; open: PageProps["open"] }) =>
  ["Workflows", "Runs"].map((name) => (
    <PanelBarButton key={name} label={name} aria-pressed={byRun === (name === "Runs")} onClick={() => open(name === "Runs" ? { section: "runs" } : {})}>
      {name}
    </PanelBarButton>
  ));
