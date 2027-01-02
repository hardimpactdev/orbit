// The Schedules page: what ran, what failed and what took longest, then every timed command in the order in which they run
// next; and one with the output of its runs.
import { useMemo, useState } from "react";
import { More } from "../../MissionControlProperties";
import { PeriodFilter, useFleet, useLinks, useRowState } from "../recording/fleet";
import { NOW } from "../recording/outlook";
import { ownerShort } from "../recording/processes";
import { Recording } from "../recording/Recording";
import { runsOf, scheduleRows } from "../recording/schedules";
import { coming, moment, seconds } from "../recording/words";
import {
  Copied,
  matches,
  namesOf,
  NodeLink,
  now,
  orderBy,
  OwnerLink,
  ownerName,
  ownerNode,
  ownerProject,
  PROJECT_NAMES,
  RecordLog,
  Unread,
  useOutcome,
  utc,
} from "../processes/workload";
import {
  Cards,
  Detail,
  DetailNotice,
  EmptyState,
  Failed,
  Filter,
  Loading,
  Missing,
  Page,
  PanelBarPlay,
  Properties,
  Property,
  Status,
  Switch,
  Table,
  useLabChoice,
  useLabRoute,
  type Column,
  type Order,
  type PageProps,
} from "../shared";
import "./schedules.css";
import { isFailing, logOf, runLines, SCHEDULES, schedulesIn, type Schedule } from "./fixture";

const RESULTS = { succeeded: "Succeeded", failed: "Failed" } as const;
const resultOf = ({ lastResult }: Schedule) => (lastResult ? RESULTS[lastResult] : "Never");
const LastRun = ({ schedule }: { schedule: Schedule }) => (
  <span className="mcx-processes-status">
    <Status {...(schedule.lastResult === "failed" ? { state: "failed" } : {})}>{resultOf(schedule)}</Status>
  </span>
);

/** When it ran last, and that it failed. */
function Last({ lastRun, lastResult }: Schedule) {
  if (lastRun === undefined) return "Never";
  const time = moment(lastRun, NOW);
  return lastResult === "failed" ? <Status state="failed">Failed {time[0]!.toLowerCase() + time.slice(1)}</Status> : time;
}
/** When it runs next, or why it does not. */
const Next = ({ next, enabled, status }: Schedule) => (status === "failed" ? <Status state="failed">Not scheduled</Status> : enabled && next ? coming(next, NOW) : "Off");
const tookOf = (schedule: Schedule) => (schedule.enabled ? runsOf(schedule)[0]?.took : undefined);
/** What it runs in. A node's own runs in none. */
const instanceOf = (schedule: Schedule) => (schedule.owner.type === "node" ? "—" : ownerShort(schedule));

const COLUMNS: readonly Column<Schedule>[] = [
  { key: "name", label: "Name", flex: true, cell: (schedule) => schedule.name, sort: (schedule) => schedule.name },
  { key: "instance", label: "Instance", flex: true, from: 680, cell: instanceOf, sort: (schedule) => (schedule.owner.type === "node" ? "" : ownerName(schedule.owner)) },
  { key: "node", label: "Node", width: "96px", from: 680, cell: (schedule) => ownerNode(schedule.owner).name, sort: (schedule) => ownerNode(schedule.owner).name },
  { key: "calendar", label: "Calendar", width: "200px", from: 1000, cell: (schedule) => schedule.calendar, sort: (schedule) => schedule.calendar },
  { key: "took", label: "Took", width: "88px", align: "end", from: 860, cell: (schedule) => (tookOf(schedule) === undefined ? "—" : seconds(tookOf(schedule)!)), sort: (schedule) => tookOf(schedule) ?? -1 },
  { key: "last", label: "Last run", width: "160px", cell: (schedule) => <Last {...schedule} />, sort: (schedule) => schedule.lastRun ?? 0 },
  // One that should run and cannot comes first, one that is off after all that do
  { key: "next", label: "Next run", width: "136px", from: 440, cell: (schedule) => <Next {...schedule} />, sort: (schedule) => (schedule.status === "failed" ? 0 : (schedule.enabled && schedule.next) || 1e15) },
];
/** A narrow row's second line: where it runs, and when. */
const detail = (schedule: Schedule, out: readonly string[]) =>
  [out.includes("node") && ownerNode(schedule.owner).name, out.includes("instance") && instanceOf(schedule), out.includes("next") ? <Next {...schedule} /> : out.includes("instance") && schedule.calendar]
    .filter((part) => part && part !== "—")
    .flatMap((part, index) => (index ? [" · ", <span key={index}>{part}</span>] : [<span key={index}>{part}</span>]));

/** What a link to the page can ask for: `section` of the list. */
const STATES: Readonly<Record<string, (schedule: Schedule) => boolean>> = {
  Enabled: (schedule) => schedule.enabled,
  Disabled: (schedule) => !schedule.enabled,
  Failed: isFailing,
  Issues: (schedule) => isFailing(schedule) || !schedule.enabled,
};
const stateNamed = (section: string) => Object.keys(STATES).find((name) => name.toLowerCase() === section) ?? "";

/** One schedule of every kind, for the inspector. */
const EXAMPLES: Readonly<Record<string, string>> = {
  enabled: "orbit-production-backup",
  disabled: "orbit-dev-prune-activity",
  "last run failed": "atlas-production-sync-maps",
  "not set up": "relay-dev-replay-deliveries",
  "never ran": "quill-production-send-digest",
  "of a node": "node-3-clean-caches",
  gone: "schedule-that-was-removed",
};

function SchedulePage({
  schedule,
  section,
  open,
  change,
}: Pick<PageProps, "section" | "open"> & { schedule: Schedule; change: (next: Schedule) => void }) {
  const outcome = useOutcome();
  const [ran, setRan] = useState<readonly string[]>([]);
  const node = ownerNode(schedule.owner);
  // Its past does not change with a run from here, which comes after it
  const past = useMemo(() => logOf(schedule), [schedule.id]);
  const runNow = () =>
    outcome.start("run", () => {
      if (!node.online) return { lead: `Schedule ${schedule.name} did not run.`, text: `${node.name} is offline.` };
      setRan([...ran, ...runLines(schedule)]);
      change({ ...schedule, lastRun: now(), lastResult: schedule.lastResult ?? "succeeded" });
      return `Schedule ${schedule.name} ran.`;
    });
  const enable = (enabled: boolean) =>
    outcome.start("enable", () => {
      if (!node.online)
        return { lead: `Schedule ${schedule.name} was not ${enabled ? "enabled" : "disabled"}.`, text: `${node.name} is offline.` };
      change({ ...schedule, enabled });
      return `Schedule ${schedule.name} ${enabled ? "enabled" : "disabled"}.`;
    });
  return (
    <Detail
      list="Schedules"
      current={schedule.name}
      onBack={() => open({})}
      title={schedule.name}
      actions={
        <PanelBarPlay
          label="Run now"
          tip="Run now"
          running={outcome.busy === "run" && `Running ${schedule.name}`}
          disabled={!!outcome.busy}
          onClick={runNow}
        />
      }
      facts={
        <Status {...(schedule.status === "failed" ? { state: "failed" } : {})}>{schedule.status === "failed" ? "Failed" : "Active"}</Status>
      }
      notices={
        <>
          {schedule.errorCode && (
            <DetailNotice tone="error" lead={schedule.failedStep ? `Failed at ${schedule.failedStep}` : "Last run failed"}>
              {schedule.errorCode}
            </DetailNotice>
          )}
          {outcome.view}
        </>
      }
      tabs={[
        { id: "overview", label: "Overview" },
        { id: "log", label: "Log" },
      ]}
      section={section === "log" ? "log" : ""}
      onSection={(next) => open({ item: schedule.id, section: next === "overview" ? "" : next })}
    >
      {section === "log" ? (
        <RecordLog lines={[...past, ...ran]} live={node.online} />
      ) : (
        <Cards>
          <Properties>
            <Property icon="package" label="Instance">
              <OwnerLink owner={schedule.owner} open={open} />
            </Property>
            <Property icon="server" label="Node">
              <NodeLink owner={schedule.owner} open={open} />
            </Property>
            <Property icon="scheduled" label="Calendar">
              <Copied value={schedule.calendar} label="calendar" mono />
            </Property>
            <Property icon="power" label="Desired timer">
              <Switch label="Desired timer" checked={schedule.enabled} disabled={!!outcome.busy} onChange={enable} />
              {schedule.enabled ? "Enabled" : "Disabled"}
            </Property>
            <Property icon="clock" label="Last run">
              <LastRun schedule={schedule} />
              {schedule.lastRun !== undefined && <More>{utc(schedule.lastRun)}</More>}
            </Property>
            <Property icon="tag" label="Name">
              <Copied value={schedule.name} label="name" />
            </Property>
            <Property icon="terminal" label="Command">
              <Copied value={schedule.command} label="command" mono />
            </Property>
            <Property icon="clock" label="Timeout">
              {`${schedule.timeout} s`}
            </Property>
            {schedule.failedStep && (
              <Property icon="error-circle" label="Failed step">
                <span className="mc-cut mcx-processes-mono mcx-processes-bad">
                  {schedule.failedStep}
                </span>
              </Property>
            )}
            {schedule.errorCode && (
              <Property icon="warning" label="Error code">
                <Copied value={schedule.errorCode} label="error code" mono bad />
              </Property>
            )}
          </Properties>
        </Cards>
      )}
    </Detail>
  );
}

export default function SchedulesPage({ item, section, open }: PageProps) {
  const state = useLabChoice("Mission Control", "schedulesState", "Schedules", ["ready", "loading", "error", "empty"]);
  useLabRoute(
    "Mission Control",
    "schedule",
    "Schedule",
    Object.keys(EXAMPLES),
    Object.keys(EXAMPLES).find((name) => EXAMPLES[name] === item) ?? "",
    (name) => open({ item: EXAMPLES[name]! }),
  );
  const [schedules, setSchedules] = useState(SCHEDULES);
  const [search, setSearch] = useState("");
  const [node, setNode] = useState("");
  const [project, setProject] = useState("");
  // The list says what runs next
  const [order, setOrder] = useState<Order>({ key: "next" });
  const [failed, setFailed] = useState(true);
  const status = stateNamed(section);
  const fleet = useFleet();
  const all = useMemo(() => schedulesIn(schedules, fleet.scene), [schedules, fleet.scene]);
  const tracks = useMemo(() => scheduleRows(fleet, all), [fleet.history, all]);
  const opening = useRowState(fleet, "runs", "Runs");
  const links = useLinks((schedule: Schedule) => `schedule:${schedule.id}`);

  if (item && (state === "loading" || (state === "error" && failed)))
    return <Unread list="Schedules" what="Schedule" loading={state === "loading"} retry={() => setFailed(false)} onBack={() => open({})} />;
  if (item) {
    const schedule = all.find((other) => other.id === item);
    return schedule ? (
      <SchedulePage
        key={item}
        schedule={schedule}
        section={section}
        open={open}
        change={(next) => setSchedules(schedules.map((other) => (other.id === item ? next : other)))}
      />
    ) : (
      <Missing list="Schedules" current={item} onBack={() => open({})}>
        This schedule is not there any more.
      </Missing>
    );
  }

  if (fleet.state === "error" || state === "empty")
    return (
      <Page label="Schedules" title={<span aria-hidden="true">Schedules</span>}>
        {state === "empty" ? (
          <EmptyState icon="scheduled" title="No schedules">
            Nothing in this fleet runs at set times.
          </EmptyState>
        ) : (
          <Failed title="Schedules not loaded" message="The Hub did not answer in time." retry={() => {}} />
        )}
      </Page>
    );
  const loading = opening.waiting || state === "loading";
  const shown = all.filter(
    (schedule) =>
      (!node || ownerNode(schedule.owner).name === node) &&
      (!project || ownerProject(schedule.owner) === project) &&
      (!status || STATES[status]!(schedule)) &&
      matches(
        search,
        schedule.name,
        schedule.calendar,
        schedule.command,
        schedule.status,
        schedule.enabled ? "enabled" : "disabled",
        resultOf(schedule),
        ownerName(schedule.owner),
        ownerNode(schedule.owner).name,
      ),
  );
  return (
    <Page
      label="Schedules"
      period={<PeriodFilter />}
      rows={<Recording history={fleet.history} tracks={tracks} open={open} waiting={loading} notes={opening.notes} {...links.rows} long />}
      line={false}
      search={search}
      onSearch={setSearch}
      filters={
        <>
          <Filter
            label="Status"
            icon="circle-dot"
            value={status}
            options={Object.keys(STATES)}
            counts={Object.fromEntries(Object.entries(STATES).map(([name, has]) => [name, all.filter(has).length]))}
            onChange={(next) => open({ section: next.toLowerCase() })}
          />
          <Filter label="Node" icon="server" value={node} options={namesOf(all)} onChange={setNode} />
          <Filter label="Project" icon="folder-git" value={project} options={PROJECT_NAMES} onChange={setProject} />
        </>
      }
    >
      {loading ? (
        <Loading label="Connecting to the Orbit Hub…" />
      ) : state === "error" && failed ? (
        <Failed title="Schedules not loaded" message="The Hub did not answer in time." retry={() => setFailed(false)} />
      ) : (
        <Table
          label="Schedules"
          {...links.list}
          rows={shown}
          rowId={(schedule) => schedule.id}
          onOpen={(schedule) => open({ item: schedule.id })}
          columns={COLUMNS}
          order={order}
          onOrder={(next) => setOrder(orderBy(next, order, ["last", "took"]))}
          detail={detail}
          empty="No schedule matches."
        />
      )}
    </Page>
  );
}
