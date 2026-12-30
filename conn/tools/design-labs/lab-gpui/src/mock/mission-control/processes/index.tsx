// The Processes page: what runs on every node, and one process with its log.
import { useMemo, useState } from "react";
import { PeriodFilter, useEachMeasured, useFleet, useRowState } from "../recording/fleet";
import { Recording } from "../recording/Recording";
import { tracksOfProcess } from "../recording/workload";
import {
  Card,
  Cards,
  Detail,
  EmptyState,
  Failed,
  Filter,
  Loading,
  Menu,
  Missing,
  Nothing,
  Page,
  PanelBarButton,
  PanelBarGroup,
  Properties,
  Property,
  Status,
  Table,
  useConfirm,
  useLabChoice,
  useLabRoute,
  type Column,
  type Order,
  type PageProps,
} from "../shared";
import { More } from "../../MissionControlProperties";
import { awayReason, isProblem, isRunning, LAST_WORDS, logOf, processState, PROCESSES, type Process } from "./fixture";
import {
  before,
  clock,
  Copied,
  matches,
  NODE_NAMES,
  NodeLink,
  orderBy,
  OwnerLink,
  ownerName,
  ownerNode,
  ownerProject,
  perNode,
  PROJECT_NAMES,
  RecordLog,
  Unread,
  useOutcome,
} from "./workload";

const statusOf = (process: Process) => processState(process).words;
const ProcessStatus = ({ process }: { process: Process }) => {
  const { words, state } = processState(process);
  return (
    <span className="mcx-processes-status" data-tip={isProblem(process) ? `Desired state: ${process.desired}` : undefined}>
      <Status state={state}>{words}</Status>
    </span>
  );
};
const cpuOf = ({ cpu }: Process) => (cpu === undefined ? "—" : `${(cpu * 100).toFixed(0)}%`);
const memoryOf = ({ memory }: Process) => (memory === undefined ? "—" : `${(memory / 1024 ** 3).toFixed(1)}G`);

const COLUMNS: readonly Column<Process>[] = [
  { key: "name", label: "Name", cell: (process) => process.name, sort: (process) => process.name },
  {
    key: "owner",
    label: "Owner",
    width: "30%",
    from: 700,
    cell: (process) => ownerName(process.owner),
    sort: (process) => ownerName(process.owner),
  },
  { key: "runtime", label: "Runtime", width: "14%", from: 840, muted: true, cell: (process) => process.runtime, sort: (process) => process.runtime },
  { key: "status", label: "Status", width: "208px", cell: (process) => <ProcessStatus process={process} />, sort: statusOf },
  { key: "cpu", label: "CPU", width: "72px", align: "end", from: 600, cell: cpuOf, sort: (process) => process.cpu ?? -1 },
  { key: "memory", label: "Mem", width: "72px", align: "end", from: 600, cell: memoryOf, sort: (process) => process.memory ?? -1 },
];

/** What a link to the page can ask for: `section` of the list. */
const STATES: Readonly<Record<string, (process: Process) => boolean>> = {
  Running: isRunning,
  Stopped: (process) => !isRunning(process),
  Issues: isProblem,
};
const stateNamed = (section: string) => Object.keys(STATES).find((name) => name.toLowerCase() === section) ?? "";

/** One process of every kind, for the inspector. */
const EXAMPLES: Readonly<Record<string, string>> = {
  running: "orbit-production-horizon",
  stopped: "harbor-production-queue",
  failed: "ledger-dev-queue",
  unexpected: "lumen-dev-reverb",
  "not observed": "kite-production-queue",
  "node offline": "relay-dev-queue",
  "of a node": "node-1-valkey",
  gone: "process-that-was-removed",
};

type Action = "start" | "stop" | "restart";
const DONE: Readonly<Record<Action, string>> = { start: "started", stop: "stopped", restart: "restarted" };

/** The tab that was chosen last on each process, for as long as the lab is open. */
const chosen = new Map<string, "log" | "overview">();
/** What is wrong with a process, or why nobody can say, in a few words after its state. */
const reasonOf = (process: Process) =>
  process.errorCode || process.failedStep
    ? [process.failedStep && `at ${process.failedStep}`, process.errorCode].filter(Boolean).join(", ")
    : process.status
      ? undefined
      : awayReason(process)?.replace(/\.$/, "");

function ProcessPage({
  process,
  section,
  open,
  change,
}: Pick<PageProps, "section" | "open"> & { process: Process; change: (next: Process | undefined) => void }) {
  const outcome = useOutcome();
  const confirm = useConfirm();
  const running = isRunning(process);
  const away = awayReason(process);
  const act = (action: Action) =>
    outcome.start(action, () => {
      if (away) return { lead: `Process ${process.name} was not ${DONE[action]}.`, text: away };
      const example = PROCESSES.find((other) => other.name === process.name && other.cpu)!;
      change({
        ...process,
        failedStep: undefined,
        errorCode: undefined,
        ...(action === "stop"
          ? { desired: "stopped", status: process.runtime === "docker" ? "exited" : "inactive", cpu: undefined, memory: undefined }
          : {
            desired: "running",
            status: process.runtime === "docker" ? "running" : "active",
            cpu: process.cpu ?? example.cpu,
            memory: process.memory ?? example.memory,
          }),
      });
      return `Process ${process.name} ${DONE[action]}.`;
    });
  const { start, next } = logOf(process);
  const lines = useMemo(() => {
    if (away) return [];
    const at = (index: number, count: number) => clock(before((count - index) * 47));
    const written = running
      ? [...start, ...Array.from({ length: 22 }, (_, index) => next[index % next.length]!)]
      : [...start, ...next.slice(0, 4), ...(LAST_WORDS[process.id] ?? ["Stopped."])];
    return written.map((line, index) => `${at(index, written.length)} ${line}`);
  }, [process.id, running, away, start, next]);
  const button = (action: Action, icon: string, label: string) => (
    <PanelBarButton
      icon={outcome.busy === action ? "spinner" : icon}
      label={label}
      aria-busy={outcome.busy === action || undefined}
      disabled={!!outcome.busy}
      onClick={() => act(action)}
    />
  );
  const fleet = useFleet();
  const each = useEachMeasured();
  const tracks = tracksOfProcess(fleet.history, process);
  const opening = useRowState(fleet, "cpu", "CPU");
  // It is mostly opened for its log. An address that names a tab opens that one
  const tab = section ? (section === "log" ? "log" : "overview") : (chosen.get(process.id) ?? "log");
  const measured = each || process.owner.type === "node";
  return (
    <>
      <Detail
        list="Processes"
        current={process.name}
        onBack={() => open({})}
        title={process.name}
        actions={
          <>
            {tab === "overview" && tracks.length > 0 && measured && (
              <PanelBarGroup>
                <PeriodFilter />
              </PanelBarGroup>
            )}
            <PanelBarGroup>
              {button("restart", "retry", "Restart")}
              {running ? button("stop", "stop", "Stop") : button("start", "play", "Start")}
            </PanelBarGroup>
            <PanelBarGroup>
              <Menu
                label="Process actions"
                entries={[
                  {
                    label: "Destroy",
                    danger: true,
                    run: () =>
                      confirm.ask({
                        title: `Destroy ${process.name}`,
                        body: "Its unit or container is removed from the node.",
                        confirm: "Destroy process",
                        destructive: true,
                        run: () => {
                          change(undefined);
                          open({});
                        },
                      }),
                  },
                ]}
              >
                {(opener) => <PanelBarButton icon="more-horizontal" label="Process actions" {...opener} />}
              </Menu>
            </PanelBarGroup>
          </>
        }
        facts={
          <>
            <ProcessStatus process={process} />
            {reasonOf(process)}
          </>
        }
        notices={outcome.view}
        tabs={[
          { id: "log", label: "Log" },
          { id: "overview", label: "Overview" },
        ]}
        section={tab}
        onSection={(next) => {
          chosen.set(process.id, next === "log" ? "log" : "overview");
          open({ item: process.id, section: next });
        }}
      >
        {tab === "log" ? (
          <RecordLog fill lines={lines} next={next} live={running} />
        ) : (
          <>
            {tracks.length > 0 &&
              (measured ? (
                <Recording history={fleet.history} tracks={tracks} open={open} {...opening} />
              ) : (
                <p className="mcx-recording-whole">{ownerNode(process.owner).name} knows its load as a whole, not what each process takes.</p>
              ))}
            <Cards>
              <Properties>
                <Property icon="package" label="Owner">
                  <OwnerLink owner={process.owner} open={open} />
                </Property>
                <Property icon="server" label="Node">
                  <NodeLink owner={process.owner} open={open} />
                </Property>
                <Property icon="cpu" label="CPU now">
                  <span className="mcx-processes-figure">{cpuOf(process)}</span>
                </Property>
                <Property icon="memory" label="Memory now">
                  <span className="mcx-processes-figure">{memoryOf(process)}</span>
                </Property>
                <Property icon="tag" label="Name">
                  <Copied value={process.name} label="name" />
                </Property>
                <Property icon="layers" label="Runtime">
                  {process.runtime}
                </Property>
                <Property icon="terminal" label="Command">
                  <Copied value={process.command} label="command" mono />
                </Property>
                <Property icon="folder-open" label="Working directory">
                  <Copied value={process.directory} label="working directory" mono />
                </Property>
                <Property icon="retry" label="Restart policy">
                  {process.restart}
                </Property>
                <Property icon="target" label="Desired state">
                  {process.desired}
                </Property>
                {process.failedStep && (
                  <Property icon="error-circle" label="Failed step">
                    <span className="mc-cut mcx-processes-mono mcx-processes-bad">
                      {process.failedStep}
                    </span>
                  </Property>
                )}
                {process.errorCode && (
                  <Property icon="warning" label="Error code">
                    <Copied value={process.errorCode} label="error code" mono bad />
                  </Property>
                )}
              </Properties>
            </Cards>
          </>
        )}
      </Detail>
      {confirm.view}
    </>
  );
}

export default function ProcessesPage({ item, section, open }: PageProps) {
  const state = useLabChoice("Mission Control", "processesState", "Processes", ["ready", "loading", "error", "empty"]);
  useLabRoute(
    "Mission Control",
    "process",
    "Process",
    Object.keys(EXAMPLES),
    Object.keys(EXAMPLES).find((name) => EXAMPLES[name] === item) ?? "",
    (name) => open({ item: EXAMPLES[name]! }),
  );
  const [processes, setProcesses] = useState(PROCESSES);
  const [search, setSearch] = useState("");
  const [node, setNode] = useState("");
  const [project, setProject] = useState("");
  const [order, setOrder] = useState<Order>();
  const [failed, setFailed] = useState(true);
  const status = stateNamed(section);

  if (item && (state === "loading" || (state === "error" && failed)))
    return <Unread list="Processes" what="Process" loading={state === "loading"} retry={() => setFailed(false)} onBack={() => open({})} />;
  if (item) {
    const process = processes.find((other) => other.id === item);
    return process ? (
      <ProcessPage
        key={item}
        process={process}
        section={section}
        open={open}
        change={(next) => setProcesses(processes.flatMap((other) => (other.id !== item ? [other] : next ? [next] : [])))}
      />
    ) : (
      <Missing list="Processes" current={item} onBack={() => open({})}>
        This process is not there any more.
      </Missing>
    );
  }

  const shown = processes.filter(
    (process) =>
      (!node || ownerNode(process.owner).name === node) &&
      (!project || ownerProject(process.owner) === project) &&
      (!status || STATES[status]!(process)) &&
      matches(
        search,
        process.name,
        process.runtime,
        statusOf(process),
        process.desired,
        ownerName(process.owner),
        ownerNode(process.owner).name,
        process.command,
      ),
  );
  return (
    <Page
      label="Processes"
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
        <Failed title="Processes not loaded" message="The Hub did not answer in time." retry={() => setFailed(false)} />
      ) : state === "empty" ? (
        <EmptyState icon="cpu" title="No processes">
          Nothing runs on the nodes of this fleet.
        </EmptyState>
      ) : shown.length === 0 ? (
        <Nothing>No process matches.</Nothing>
      ) : (
        <div className="mcx-processes-list">
          <Cards>
            {perNode(shown).map(({ node, rows }) => (
              <Card key={node.id} title={node.name} count={rows.length}>
                <Table
                  label={`Processes on ${node.name}`}
                  rows={rows}
                  rowId={(process) => process.id}
                  onOpen={(process) => open({ item: process.id })}
                  columns={COLUMNS}
                  order={order}
                  onOrder={(next) => setOrder(orderBy(next, order, ["cpu", "memory"]))}
                  detail={(process) =>
                    [ownerName(process.owner), process.runtime, cpuOf(process), memoryOf(process)].filter((part) => part !== "—").join(" · ")
                  }
                />
              </Card>
            ))}
          </Cards>
        </div>
      )}
    </Page>
  );
}
