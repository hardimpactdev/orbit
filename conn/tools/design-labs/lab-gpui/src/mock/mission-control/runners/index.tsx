// The Runners page: what is wrong with CI now, how many jobs ran and failed and how long one had to wait, then what waits
// now and every runner with what it does. How each workflow did is the same list's other side.
import { useMemo, useState } from "react";
import { PeriodFilter, useLinks, useRowState } from "../recording/fleet";
import { PERIODS } from "../recording/clock";
import { linkTo, Recording } from "../recording/Recording";
import { didOf, hostedOf, runnerRows, tallyOf } from "../recording/runners";
import { count, plural } from "../recording/words";
import { EmptyState, Failed, Filter, Loading, Missing, Page, PanelBarButton, type PageProps } from "../shared";
import { MINUTE, type System } from "./fixture";
import { useKnown } from "./known";
import { Group, lineOf, matches, RunnerList, waitingIn, WaitingList, WorkflowList, type RunnerLine } from "./Lists";
import { goneSince, isForgotten, isRunning, ownRunners, recordsOf, SYSTEMS, type Known, type WorkflowRecord } from "./reading";
import { RunnerDetail } from "./RunnerDetail";
import { systemOf } from "./schedule";
import { Verdict } from "./Verdict";
import { about, refOf } from "./words";
import { WorkflowDetail } from "./WorkflowDetail";
import "./runners.css";

export default function RunnersPage({ item, section, open }: PageProps) {
  const { state, known, fleet } = useKnown();
  const { history } = fleet;
  const [search, setSearch] = useState("");
  const [system, setSystem] = useState("");
  const records = useMemo(() => recordsOf(known), [known]);
  // What was counted changes with the minute, not with every look at the clock
  const tally = useMemo(() => tallyOf(known), [known.schedule, Math.floor(known.known / MINUTE)]);
  const tracks = useMemo(() => runnerRows(known, tally, history, system, (next) => setSystem((now) => (now === next ? "" : next))), [tally, history, system]);
  const opening = useRowState(fleet, "jobs", "Jobs");
  const runners = useLinks(({ runner }: RunnerLine) => [`runner:${runner.name}`, `system:${runner.system}`]);
  const workflows = useLinks(({ workflow }: WorkflowRecord) => `workflow:${workflow.id}`);

  const runner = known.schedule.runners.find(({ name }) => name === item);
  const record = records.find(({ workflow }) => workflow.id === item);
  if (runner) return <RunnerDetail key={item} runner={runner} known={known} tally={tally} open={open} />;
  if (record) return <WorkflowDetail key={item} record={record} known={known} open={open} />;
  if (item)
    return (
      <Missing list="Runners" current={item} onBack={() => open({})}>
        No runner and no workflow has this name.
      </Missing>
    );
  if (fleet.state === "error" || ["error", "no access", "nothing yet"].includes(state))
    return (
      <Page label="Runners">
        {state === "no access" ? (
          <EmptyState icon="lock" title="Orbit cannot read GitHub Actions">
            Its GitHub App needs to be allowed to read Actions and self-hosted runners.
          </EmptyState>
        ) : state === "nothing yet" ? (
          <EmptyState icon="workflow" title="Nothing has run yet">
            Once GitHub Actions runs a job of one of your projects, it shows here with the runner that took it.
          </EmptyState>
        ) : (
          <Failed title="Runners not loaded" message="The Hub did not answer in time." retry={() => {}} />
        )}
      </Page>
    );
  const waiting = opening.waiting || state === "loading";
  const own = ownRunners(known);
  const byWorkflow = section === "workflows" || !own.length;
  const links = byWorkflow ? workflows : runners;
  const { span } = PERIODS[fleet.period];
  const queue = waitingIn(known);
  const lines = own
    .filter((entry) => !system || entry.system === system)
    .map((entry) => lineOf(entry, didOf(entry, tally, known, history), known))
    .filter(({ runner: entry, job }) => matches(search, entry.name, entry.system, entry.nodeId, ...entry.labels, job?.workflow.name, job && refOf(job.run)));
  const list = <RunnerList lines={lines} known={known} span={span} marks={runners.list} open={open} empty="No runner matches." />;
  return (
    <Page
      label="Runners"
      period={<PeriodFilter />}
      rows={
        <>
          <Verdict known={known} records={records} refused={state === "GitHub refused"} waiting={waiting} open={open} />
          <Recording history={history} tracks={tracks} waiting={waiting} notes={opening.notes} {...links.rows} open={open} />
        </>
      }
      line={false}
      search={search}
      onSearch={setSearch}
      searchLabel={byWorkflow ? "Search workflows" : "Search runners"}
      {...(own.length > 0 && {
        filters: (
          <>
            <ListSwitch byWorkflow={byWorkflow} open={open} />
            <Filter label="System" icon="computer-mini" value={system} options={SYSTEMS} onChange={(next) => setSystem(next as System | "")} />
          </>
        ),
      })}
    >
      {waiting ? (
        <Loading label="Loading runners…" />
      ) : byWorkflow ? (
        <WorkflowList
          records={records.filter(({ workflow, passes }) => matches(search, workflow.name, workflow.project) && (!system || passes.some(({ jobs }) => jobs.some(({ asks }) => systemOf(asks) === system))))}
          known={known}
          marks={workflows.list}
          open={open}
        />
      ) : (
        <>
          {queue.length > 0 && <WaitingList waiting={queue} known={known} open={open} />}
          {queue.length > 0 ? (
            <Group title="Runners" count={lines.length}>
              {list}
            </Group>
          ) : (
            list
          )}
          <Rest known={known} hosted={hostedOf(tally, history)} span={span} open={open} />
        </>
      )}
    </Page>
  );
}

/** Two sides of the same jobs: who ran them, and what they were. */
const ListSwitch = ({ byWorkflow, open }: { byWorkflow: boolean; open: PageProps["open"] }) =>
  ["Runners", "Workflows"].map((name) => (
    <PanelBarButton key={name} label={name} aria-pressed={byWorkflow === (name === "Workflows")} onClick={() => open(name === "Workflows" ? { section: "workflows" } : {})}>
      {name}
    </PanelBarButton>
  ));

/** What is not in the list, because nobody looks after it. */
function Rest({ known: { schedule, known }, hosted, span, open }: { known: Known; hosted: number; span: string; open: PageProps["open"] }) {
  const now = schedule.jobs.filter((job) => job.asks === "github" && isRunning(job, known)).length;
  const old = schedule.runners.filter((runner) => isForgotten(runner, known));
  return (
    <p className="mcx-runners-end">
      GitHub’s own machines ran {plural(hosted, "more job")} in {span}, and run {now ? count(now) : "none"} now.
      {old.length > 0 && (
        <>
          {" "}
          GitHub also lists {plural(old.length, "runner")} not seen for {about(known - Math.max(...old.map((runner) => goneSince(runner, known)!)))} or more:{" "}
          {old.map(({ name }, index) => (
            <span key={name}>
              {index > 0 && ", "}
              <a {...linkTo({ view: "runners", item: name }, open)}>{name}</a>
            </span>
          ))}
          .
        </>
      )}
    </p>
  );
}
