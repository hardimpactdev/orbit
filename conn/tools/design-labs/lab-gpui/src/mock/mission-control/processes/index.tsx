// The Processes page: what was started again and what takes most, then everything that runs; and one process with its log.
import { useMemo, useState } from "react";
import { PeriodFilter, useEachMeasured, useFleet, useLinks, useRowState } from "../recording/fleet";
import { ownerShort, processRows } from "../recording/processes";
import { Recording } from "../recording/Recording";
import { bytes } from "../recording/words";
import { tracksOfProcess } from "../recording/workload";
import {
  Cards,
  Detail,
  EmptyState,
  Failed,
  Filter,
  Loading,
  Menu,
  Missing,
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
import { awayReason, isProblem, isRunning, LAST_WORDS, logOf, processesIn, processState, PROCESSES, type Process } from "./fixture";
import {
  before,
  clock,
  Copied,
  matches,
  namesOf,
  NodeLink,
  orderBy,
  OwnerLink,
  ownerName,
  ownerNode,
  ownerProject,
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
const memoryOf = ({ memory }: Process) => (memory === undefined ? "—" : bytes(memory));
/** What it runs in. A node's own runs in none. */
const instanceOf = (process: Process) => (process.owner.type === "node" ? "—" : ownerShort(process));

const COLUMNS: readonly Column<Process>[] = [
  { key: "name", label: "Name", flex: true, cell: (process) => process.name, sort: (process) => process.name },
  { key: "instance", label: "Instance", flex: true, from: 640, cell: instanceOf, sort: (process) => (process.owner.type === "node" ? "" : ownerName(process.owner)) },
  { key: "node", label: "Node", width: "96px", from: 640, cell: (process) => ownerNode(process.owner).name, sort: (process) => ownerNode(process.owner).name },
  { key: "runtime", label: "Runtime", width: "112px", from: 960, cell: (process) => process.runtime, sort: (process) => process.runtime },
  { key: "status", label: "Status", width: "208px", cell: (process) => <ProcessStatus process={process} />, sort: statusOf },
  { key: "cpu", label: "CPU now", width: "104px", align: "end", from: 760, cell: cpuOf, sort: (process) => process.cpu ?? -1 },
  { key: "memory", label: "Memory now", width: "128px", align: "end", from: 760, cell: memoryOf, sort: (process) => process.memory ?? -1 },
];
/** A narrow row's second line: where it runs, and what it takes. */
const detail = (process: Process, out: readonly string[]) =>
  [out.includes("node") && ownerNode(process.owner).name, out.includes("instance") && instanceOf(process), out.includes("cpu") && cpuOf(process), out.includes("memory") && memoryOf(process)]
    .filter((part) => part && part !== "—")
    .join(" · ") || null;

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
  // What runs in one instance stands together, the nodes' own first
  const [order, setOrder] = useState<Order>({ key: "instance" });
  const [failed, setFailed] = useState(true);
  const status = stateNamed(section);
  const fleet = useFleet();
  const each = useEachMeasured();
  // Where only the machines are measured, nobody knows what one process of an instance takes
  const all = useMemo(
    () => processesIn(processes, fleet.scene).map((process) => (each || process.owner.type === "node" ? process : { ...process, cpu: undefined, memory: undefined })),
    [processes, fleet.scene, each],
  );
  const tracks = useMemo(() => processRows(fleet, all, each), [fleet.history, all, each]);
  const opening = useRowState(fleet, "restarts", "Restarts");
  const links = useLinks((process: Process) => `process:${process.id}`);

  if (item && (state === "loading" || (state === "error" && failed)))
    return <Unread list="Processes" what="Process" loading={state === "loading"} retry={() => setFailed(false)} onBack={() => open({})} />;
  if (item) {
    const process = all.find((other) => other.id === item);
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

  if (fleet.state === "error" || state === "empty")
    return (
      <Page label="Processes" title={<span aria-hidden="true">Processes</span>}>
        {state === "empty" ? (
          <EmptyState icon="cpu" title="No processes">
            Nothing runs on the nodes of this fleet.
          </EmptyState>
        ) : (
          <Failed title="Processes not loaded" message="The Hub did not answer in time." retry={() => {}} />
        )}
      </Page>
    );
  const loading = opening.waiting || state === "loading";
  const shown = all.filter(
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
      period={<PeriodFilter />}
      rows={
        <Recording
          history={fleet.history}
          tracks={tracks}
          open={open}
          waiting={loading}
          notes={opening.notes}
          {...links.rows}
          lineTo={(key) => ({ view: "processes", item: key.slice("process:".length), section: "overview" })}
          things="the processes"
          long
        />
      }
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
        <Failed title="Processes not loaded" message="The Hub did not answer in time." retry={() => setFailed(false)} />
      ) : (
        <Table
          label="Processes"
          {...links.list}
          rows={shown}
          rowId={(process) => process.id}
          onOpen={(process) => open({ item: process.id })}
          columns={COLUMNS}
          order={order}
          onOrder={(next) => setOrder(orderBy(next, order, ["cpu", "memory"]))}
          detail={detail}
          empty="No process matches."
        />
      )}
    </Page>
  );
}
