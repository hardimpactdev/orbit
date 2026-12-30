// The Schedules page: every timed command in the fleet, and one with the output of its runs.
import { useMemo, useState } from "react";
import { More } from "../../MissionControlProperties";
import {
  Copied,
  matches,
  NODE_NAMES,
  NodeLink,
  now,
  OwnerLink,
  ownerName,
  ownerNode,
  ownerProject,
  perNode,
  PROJECT_NAMES,
  RecordLog,
  Unread,
  useOutcome,
  utc,
} from "../processes/workload";
import {
  Card,
  Cards,
  Detail,
  DetailNotice,
  EmptyState,
  Failed,
  Filter,
  Loading,
  Missing,
  Nothing,
  Page,
  PanelBarPlay,
  Property,
  PropertyList,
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
import { isFailing, logOf, runLines, SCHEDULES, type Schedule } from "./fixture";

const RESULTS = { succeeded: "Succeeded", failed: "Failed" } as const;
const resultOf = ({ lastResult }: Schedule) => (lastResult ? RESULTS[lastResult] : "Never");
const LastRun = ({ schedule }: { schedule: Schedule }) => (
  <span className="mcx-processes-status">
    <Status {...(schedule.lastResult === "failed" ? { state: "failed" } : {})}>{resultOf(schedule)}</Status>
  </span>
);

const COLUMNS: readonly Column<Schedule>[] = [
  {
    key: "name",
    label: "Name",
    cell: (schedule) => (
      <>
        {schedule.name}
        {!schedule.enabled && <span className="mc-quiet"> · disabled</span>}
        {schedule.status === "failed" && <span className="mcx-schedules-failed"> · failed</span>}
      </>
    ),
    sort: (schedule) => schedule.name,
  },
  {
    key: "instance",
    label: "Instance",
    width: "26%",
    from: 600,
    cell: (schedule) => ownerName(schedule.owner),
    sort: (schedule) => ownerName(schedule.owner),
  },
  { key: "calendar", label: "Calendar", width: "28%", from: 600, muted: true, cell: (schedule) => schedule.calendar, sort: (schedule) => schedule.calendar },
  { key: "result", label: "Last run", width: "136px", cell: (schedule) => <LastRun schedule={schedule} />, sort: resultOf },
];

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
      properties={
        <PropertyList>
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
          <Property icon="circle-dot" label="Status">
            <Status {...(schedule.status === "failed" ? { state: "failed" } : {})}>
              {schedule.status === "failed" ? "Failed" : "Active"}
            </Status>
          </Property>
          <Property icon="clock" label="Last run">
            <LastRun schedule={schedule} />
            {schedule.lastRun !== undefined && <More>{utc(schedule.lastRun)}</More>}
          </Property>
        </PropertyList>
      }
      tabs={[
        { id: "log", label: "Log" },
        { id: "details", label: "Details" },
      ]}
      section={section}
      onSection={(next) => open({ item: schedule.id, section: next })}
    >
      {section === "details" ? (
        <Cards>
          <Card label="Details">
            <PropertyList>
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
            </PropertyList>
          </Card>
        </Cards>
      ) : (
        <RecordLog lines={[...past, ...ran]} live={node.online} />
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
  const [order, setOrder] = useState<Order>();
  const [failed, setFailed] = useState(true);
  const status = stateNamed(section);

  if (item && (state === "loading" || (state === "error" && failed)))
    return <Unread list="Schedules" what="Schedule" loading={state === "loading"} retry={() => setFailed(false)} onBack={() => open({})} />;
  if (item) {
    const schedule = schedules.find((other) => other.id === item);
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

  const shown = schedules.filter(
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
      line={false}
      search={search}
      onSearch={setSearch}
      filters={
        <>
          {status && (
            <Filter label="Status" icon="circle-dot" value={status} options={[status]} onChange={() => open({})} />
          )}
          <Filter label="Node" icon="server" value={node} options={NODE_NAMES} onChange={setNode} />
          <Filter label="Project" icon="folder-git" value={project} options={PROJECT_NAMES} onChange={setProject} />
        </>
      }
    >
      {state === "loading" ? (
        <Loading label="Connecting to the Orbit Hub…" />
      ) : state === "error" && failed ? (
        <Failed title="Schedules not loaded" message="The Hub did not answer in time." retry={() => setFailed(false)} />
      ) : state === "empty" ? (
        <EmptyState icon="scheduled" title="No schedules">
          Nothing in this fleet runs at set times.
        </EmptyState>
      ) : shown.length === 0 ? (
        <Nothing>No schedule matches.</Nothing>
      ) : (
        <div className="mcx-processes-list">
          <Cards>
            {perNode(shown).map(({ node, rows }) => (
              <Card key={node.id} title={node.name} count={rows.length}>
                <Table
                  label={`Schedules on ${node.name}`}
                  roomy
                  rows={rows}
                  rowId={(schedule) => schedule.id}
                  onOpen={(schedule) => open({ item: schedule.id })}
                  columns={COLUMNS}
                  order={order}
                  onOrder={setOrder}
                  detail={(schedule) => `${ownerName(schedule.owner)} · ${schedule.calendar}`}
                />
              </Card>
            ))}
          </Cards>
        </div>
      )}
    </Page>
  );
}
