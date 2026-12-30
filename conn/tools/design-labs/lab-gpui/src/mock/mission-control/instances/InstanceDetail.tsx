// An instance's page: where it runs and how it is, then everything that belongs to it.
import { useState } from "react";
import {
  Card,
  Cards,
  Copy,
  Detail,
  DetailNotice,
  Loading,
  Menu,
  nodeById,
  PanelBarGroup,
  PanelBarButton,
  Property,
  PropertyLink,
  PropertyList,
  Status,
  Table,
  useConfirm,
  useLabChoice,
  usePrompt,
  type PageProps,
} from "../shared";
import { shortName } from "../../generatedName";
import { formatAge } from "../../pullRequestFixture";
import { Dependencies } from "../projects/Dependencies";
import { PROCESSES, processState, type Process } from "../processes/fixture";
import { AnalyticsCards } from "./AnalyticsCards";
import { PeriodFilter, useEachMeasured, useFleet, useLinks, useRowState } from "../recording/fleet";
import { deploymentsOf, visitorsOf } from "../recording/project";
import { Recording } from "../recording/Recording";
import { tracksOfInstance } from "../recording/workload";
import { ApplicationLog } from "./ApplicationLog";
import { DeploymentStatus } from "./DeploymentDetail";
import {
  enabledAnalytics,
  releaseOf,
  stamp,
  type Deployment,
  type InstanceRecord,
  type InstanceSchedule,
  type Operation,
} from "./fixture";
import { ProfileDialog } from "./ProfileDialog";
import { QueueCards } from "./QueueCards";
import { Scroller } from "./Scroller";

/** `project/instance`, with a generated name's middle left out. */
export const nameOf = (record: InstanceRecord) => `${record.projectId}/${shortName(record.name)}`;

export const InstanceStatus = ({ status }: Pick<InstanceRecord, "status">) =>
  status === "Active" ? <Status>{status}</Status> : <Status state={status === "Failed" ? "failed" : "running"}>{status}</Status>;

/** As the real panel writes it, and as every page here does. */
export const placementOf = (record: InstanceRecord) => record.kind;

const OPERATION_STATES = { Running: "running", Succeeded: undefined, Failed: "failed" } as const;
const MOST = 25;
/** Without an answer from the instance: it sleeps, or its node is away. */
const unread = (process: Process): Process => ({ ...process, status: undefined, cpu: undefined, memory: undefined });

const processStatus = (process: Process) => {
  const { words, state } = processState(process);
  return <Status state={state}>{words}</Status>;
};
const Processes = ({ rows, onOpen, ...links }: { rows: readonly Process[]; onOpen: (row: Process) => void } & Pick<Parameters<typeof Table<Process>>[0], "marked" | "onPoint">) => (
  <Table
    {...links}
    label="Processes"
    rows={rows}
    rowId={(row) => row.id}
    onOpen={onOpen}
    empty="None."
    columns={[
      { key: "name", label: "Name", cell: (row) => row.name, sort: (row) => row.name },
      { key: "status", label: "Status", cell: processStatus, sort: (row) => row.status ?? "not observed" },
      {
        key: "cpu",
        label: "CPU",
        align: "end",
        muted: true,
        cell: (row) => (row.cpu === undefined ? "—" : `${Math.round(row.cpu * 100)}%`),
        sort: (row) => row.cpu ?? -1,
      },
      {
        key: "memory",
        label: "Mem",
        align: "end",
        muted: true,
        cell: (row) => (row.memory === undefined ? "—" : `${(row.memory / 1024 ** 3).toFixed(1)}G`),
        sort: (row) => row.memory ?? -1,
      },
    ]}
  />
);

const Schedules = ({ rows, onOpen }: { rows: readonly InstanceSchedule[]; onOpen: (row: InstanceSchedule) => void }) => (
  <Table
    label="Schedules"
    rows={rows}
    rowId={(row) => row.name}
    onOpen={onOpen}
    empty="None."
    columns={[
      { key: "name", label: "Name", cell: (row) => row.name, sort: (row) => row.name },
      { key: "calendar", label: "Calendar", muted: true, cell: (row) => row.calendar, sort: (row) => row.calendar },
      {
        key: "last",
        label: "Last run",
        cell: (row) => (row.lastRun === "Failed" ? <Status state="failed">{row.lastRun}</Status> : <Status>{row.lastRun}</Status>),
        sort: (row) => row.lastRun,
      },
    ]}
  />
);

const Deployments = ({ rows, onOpen }: { rows: readonly Deployment[]; onOpen: (row: Deployment) => void }) => (
  <Table
    label="Deployments"
    rows={rows}
    rowId={(row) => String(row.id)}
    onOpen={onOpen}
    // Without the commit, which the release starts with
    detail={(row) => [row.branch, row.by, row.seconds !== undefined && `${row.seconds}s`].filter(Boolean).join(" · ")}
    columns={[
      { key: "started", label: "Started", flex: true, cell: (row) => <span data-tip={stamp(row.minutesAgo)}>{formatAge(row.minutesAgo)}</span>, sort: (row) => -row.minutesAgo },
      { key: "release", label: "Release", mono: true, cell: releaseOf, sort: releaseOf },
      { key: "branch", label: "Branch", from: 640, muted: true, cell: (row) => row.branch, sort: (row) => row.branch },
      { key: "commit", label: "Commit", from: 640, muted: true, mono: true, cell: (row) => row.commit.slice(0, 7), sort: (row) => row.commit },
      { key: "by", label: "By", from: 640, muted: true, cell: (row) => row.by, sort: (row) => row.by },
      {
        key: "duration",
        label: "Duration",
        from: 640,
        muted: true,
        align: "end",
        cell: (row) => (row.seconds === undefined ? "—" : `${row.seconds}s`),
        sort: (row) => row.seconds ?? -1,
      },
      { key: "status", label: "Status", cell: (row) => <DeploymentStatus status={row.status} />, sort: (row) => row.status },
    ]}
  />
);

function OperationCard({ operation, onOpen }: { operation: Operation; onOpen: () => void }) {
  return (
    <Card title={operation.kind} count={`${operation.by} · ${operation.caller}`} wide>
      <Table
        label={operation.kind}
        rows={[operation]}
        rowId={(row) => String(row.id)}
        onOpen={onOpen}
        columns={[
          { key: "id", label: "Operation", cell: (row) => row.id },
          {
            key: "status",
            label: "Status",
            cell: (row) => {
              const state = OPERATION_STATES[row.status];
              return <Status {...(state && { state })}>{row.status}</Status>;
            },
          },
          { key: "error", label: "Error", muted: true, cell: (row) => row.error ?? "—" },
        ]}
      />
    </Card>
  );
}

/** What the real page's Properties holds beside what is under the title: how it is set up. */
function Setup({ record, wide }: { record: InstanceRecord; wide: boolean }) {
  const live = record.deployments.find((deployment) => deployment.status === "Succeeded");
  const { analytics } = record;
  return (
    <Card title="Properties" wide={wide}>
      <PropertyList>
        {live && (
          <Property icon="tag" label="Release">
            <span className="mc-cut">{releaseOf(live)}</span>
            <Copy value={releaseOf(live)} label="Copy release" />
          </Property>
        )}
        {analytics?.enabled && (
          <>
            {analytics.hosts.map((host) => (
              <Property key={host.domain} icon="chart" label="Analytics">
                {host.error ? (
                  <span className={`mc-cut ${host.status === "failed" ? "mc-alarm" : "mc-warn"}`} data-tip={host.error}>
                    {host.domain} · {host.status}
                  </span>
                ) : (
                  <PropertyLink onClick={() => {}} tip="Open the tracking script">
                    <span className="mc-cut">{host.domain}</span>
                  </PropertyLink>
                )}
              </Property>
            ))}
            <Property icon="apps" label="Dashboard">
              <PropertyLink onClick={() => {}} tip="Open the dashboard">
                <span className="mc-cut">{analytics.dashboard}</span>
              </PropertyLink>
            </Property>
          </>
        )}
        <Property icon="folder-open" label="Checkout">
          <span className="mc-cut">{record.checkout}</span>
          <Copy value={record.checkout} label="Copy path" />
        </Property>
        <Property icon="branch" label="Selected branch">
          <span className="mc-cut" data-tip={record.branch}>
            {shortName(record.branch)}
          </span>
          <Copy value={record.branch} label="Copy branch name" />
        </Property>
        <Property icon="list" label="Deploy steps">
          {record.steps} steps
        </Property>
      </PropertyList>
    </Card>
  );
}

export function InstanceDetail({
  record,
  section,
  open,
  change,
}: Pick<PageProps, "section" | "open"> & {
  record: InstanceRecord;
  change: (next: (now: InstanceRecord) => Partial<InstanceRecord>) => void;
}) {
  const state = useLabChoice("Mission Control", "instanceState", "Instance", ["ready", "loading", "partly unavailable"]);
  const fails = useLabChoice("Mission Control", "instanceAction", "Instance actions", ["work", "fail"]) === "fail";
  const prompt = usePrompt();
  const confirm = useConfirm();
  const [profiles, setProfiles] = useState(false);
  /** The action that could not start. */
  const [refused, setRefused] = useState<string>();
  const name = nameOf(record);
  const node = nodeById(record.nodeId)!;
  const asleep = record.power === "Asleep";
  const unavailable = state === "partly unavailable";
  const deployments = record.deployments.slice(0, MOST);

  /** Starts an action's operation; `done` is what it changed once it is over. */
  function start(kind: Operation["kind"], action: string, begun: Partial<InstanceRecord>, done: (now: InstanceRecord) => Partial<InstanceRecord>) {
    if (fails) return setRefused(action);
    setRefused(undefined);
    const id = nextOperation++;
    const operation: Operation = { id, kind, status: "Running", by: "dev-one", caller: "node-2" };
    change(() => ({ ...begun, operation }));
    prompt.tell(`${action} of ${name} started as operation ${id}.`);
    setTimeout(() => change((now) => ({ ...done(now), ...(now.operation?.id === id && { operation: { ...operation, status: "Succeeded" } }) })), 5_000);
  }
  function deploy() {
    const [last] = record.deployments;
    const { deployment, over } = newDeployment(record, last);
    start("Deploy", "Deploy", { deployments: [deployment, ...record.deployments] }, (now) => ({
      deployments: now.deployments.map((entry) => (entry.id === deployment.id ? over : entry)),
    }));
  }
  const power = () =>
    start("Operation", asleep ? "Wake" : "Sleep", {}, () => ({ power: asleep ? "Awake" : "Asleep" }));
  const { analytics } = record;
  const fleet = useFleet();
  const { history } = fleet;
  const each = useEachMeasured();
  const production = record.kind === "production";
  const overview = section !== "dependencies" && state !== "loading";
  /** In production who came and what went live, else how much of its node it takes. */
  const tracks = !overview ? [] : production ? [visitorsOf(history, record.projectId), deploymentsOf(history, record.projectId)].flatMap((track) => track ?? []) : each ? tracksOfInstance(history, record) : [];
  const whole = overview && !production && !each && history.machines.some(({ id }) => id === record.nodeId);
  const rows = useRowState(fleet, tracks[0]?.id ?? "", tracks[0]?.label ?? "");
  const links = useLinks(({ id }: { readonly id: string }) => `process:${id}`);
  const processes = PROCESSES.filter(({ owner }) => owner.type === "instance" && owner.id === record.id).map((process) =>
    asleep ? unread(process) : process.status || !node.online ? process : { ...process, status: "active", cpu: 0.02, memory: 180 * 1024 ** 2 },
  );

  return (
    <>
      <Detail
        list="Instances"
        current={name}
        onBack={() => open({})}
        title={name}
        actions={
          <>
            {tracks.length > 0 && (
              <PanelBarGroup>
                <PeriodFilter />
              </PanelBarGroup>
            )}
            <PanelBarGroup>
              <Menu
                label={`Actions for ${name}`}
                entries={[
                  ...(analytics && !analytics.enabled
                    ? [
                        {
                          label: "Enable analytics",
                          icon: "chart",
                          run: () => start("Operation", "Analytics enable", {}, (now) => ({ analytics: enabledAnalytics(now) })),
                        },
                      ]
                    : []),
                  { label: "Deploy", icon: "rocket", run: deploy },
                  { label: "Profile", icon: "usage", run: () => setProfiles(true) },
                  "separator",
                  { label: asleep ? "Wake" : "Sleep", icon: asleep ? "snooze-off" : "snooze", run: power },
                  ...(analytics?.enabled
                    ? ([
                        "separator",
                        {
                          label: "Disable analytics",
                          icon: "chart",
                          danger: true,
                          run: () =>
                            confirm.ask({
                              title: "Disable analytics",
                              body: `Remove every analytics tracking host of ${name}? Plausible stops receiving its visits.`,
                              confirm: "Disable analytics",
                              destructive: true,
                              run: () =>
                                start("Operation", "Analytics disable", {}, () => ({ analytics: { ...analytics, enabled: false } })),
                            }),
                        },
                      ] as const)
                    : []),
                ]}
              >
                {(opener) => <PanelBarButton icon="more-horizontal" label="Actions" {...opener} />}
              </Menu>
            </PanelBarGroup>
          </>
        }
        notices={
          <>
            {prompt.view}
            {refused && (
              <DetailNotice tone="error" lead={`${refused} not started.`}>
                {node.name} is not reachable.
              </DetailNotice>
            )}
          </>
        }
        properties={
          <PropertyList>
            <Property icon="folder-git" label="Project">
              <PropertyLink onClick={() => open({ view: "projects", item: record.projectId })}>{record.projectId}</PropertyLink>
            </Property>
            <Property icon="server" label="Node">
              <PropertyLink onClick={() => open({ view: "nodes", item: node.id })}>{node.name}</PropertyLink>
            </Property>
            <Property icon="layers" label="Placement">
              {placementOf(record)}
            </Property>
            <Property icon="globe" label="Domain">
              <PropertyLink onClick={() => {}} tip={`Open https://${record.domain}`}>
                <span className="mc-cut">{record.domain}</span>
              </PropertyLink>
              <Copy value={`https://${record.domain}`} label="Copy URL" />
            </Property>
            <Property icon="circle" label="Status">
              <InstanceStatus status={record.status} />
            </Property>
            {record.power && (
              <Property icon="power" label="Power">
                {record.power}
              </Property>
            )}
          </PropertyList>
        }
        tabs={[
          { id: "overview", label: "Overview" },
          { id: "dependencies", label: "Dependencies" },
        ]}
        section={section}
        onSection={(next) => open({ item: record.id, section: next === "overview" ? "" : next })}
      >
        {state === "loading" ? (
          <Loading />
        ) : section === "dependencies" ? (
          <Dependencies project={record.projectId} instance={record.id} />
        ) : (
          <>
            {tracks.length > 0 && <Recording history={history} tracks={tracks} open={open} {...rows} {...links.rows} />}
            {whole && <p className="mcx-recording-whole">{node.name} knows its load as a whole, not what each instance takes.</p>}
            <Cards columns>
              <AnalyticsCards record={record} unavailable={unavailable} period={fleet.period} />
              <Setup record={record} wide={!deployments.length} />
              {deployments.length > 0 && (
                <Card title="Deployments" count={record.deployments.length > MOST ? `Latest ${MOST}` : record.deployments.length}>
                  <Scroller>
                    <Deployments rows={deployments} onOpen={(row) => open({ item: record.id, section: "deployment", sub: String(row.id) })} />
                  </Scroller>
                </Card>
              )}
              {record.operation && (
                <OperationCard operation={record.operation} onOpen={() => open({ view: "operations", item: String(record.operation!.id) })} />
              )}
              <Card title="Processes" count={processes.length}>
                <Processes rows={processes} onOpen={(row) => open({ view: "processes", item: row.id })} {...links.list} />
              </Card>
              <Card title="Schedules" count={record.schedules.length}>
                <Schedules rows={record.schedules} onOpen={(row) => open({ view: "schedules", item: `${record.id}-${row.name}` })} />
              </Card>
              {record.queue && !unavailable && <QueueCards queue={record.queue} />}
              <ApplicationLog record={record} unavailable={unavailable} />
            </Cards>
          </>
        )}
      </Detail>
      {confirm.view}
      {profiles && <ProfileDialog record={record} name={name} onClose={() => setProfiles(false)} />}
    </>
  );
}

let nextOperation = 8_844;

/** A deployment of the newest commit: as it starts, and as it is once it is live. */
function newDeployment(record: InstanceRecord, last: Deployment | undefined) {
  const id = (last?.id ?? 9_000) + 1;
  const commit = [...(last?.commit ?? "4b0d2b0968df3caa74ad39d34cfe485f07cd7659")].reverse().join("");
  const deployment: Deployment = { id, minutesAgo: 0, commit, branch: record.branch, by: "Manual", caller: "node-2", status: "Running" };
  return { deployment, over: { ...deployment, seconds: 5, status: "Succeeded", selectedRelease: commit.slice(0, 12) } satisfies Deployment };
}
