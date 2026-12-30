// A node's Overview tab: how busy and how safe it was, what Doctor found, its properties and load, and what is on it.
import { useState } from "react";
import {
  Card,
  Cards,
  Copy,
  INSTANCES,
  Loading,
  Meter,
  PanelBarButton,
  PanelBarGroup,
  Property,
  PropertyList,
  projectById,
  Status,
  Table,
  useLabChoice,
  type PageProps,
} from "../shared";
import { More } from "../../MissionControlProperties";
import { RECORDS } from "../instances/fixture";
import { OPERATIONS } from "../operations/fixture";
import { PROCESSES, processState } from "../processes/fixture";
import { ago, now } from "../processes/workload";
import { SCHEDULES } from "../schedules/fixture";
import type { Fleet } from "../recording/fleet";
import { tracksOfNode } from "../recording/node";
import { Recording } from "../recording/Recording";
import { NotLoaded } from "../recording/Rows";
import { DOCTOR_ISSUES, FULL, type Check, type NodeRecord } from "./fixture";
import { share } from "./NodesList";

/** An operation on a node, in the words of its row. */
export interface NodeOperation {
  readonly id: number;
  readonly kind: string;
  readonly status: string;
  readonly step?: string | undefined;
  readonly started: string;
  /** Started on this page, so the Operations page does not know it. */
  readonly here?: boolean;
}

const capital = (word: string) => word[0]!.toUpperCase() + word.slice(1);
const CHECKS = {
  ok: { label: "OK" },
  drift: { label: "Drift", state: "attention" },
  unverifiable: { label: "Unverifiable", state: "attention" },
} as const;

/** Doctor's words for the whole node. */
function verdict(node: NodeRecord) {
  const count = (status: Check["status"]) => node.checks.filter((check) => check.status === status).length;
  const [drift, unknown] = [count("drift"), count("unverifiable")];
  const some = (n: number, words: string) => `${n} ${words}${n === 1 ? "" : "s"}`;
  if (node.connection === "Agentless") return "Agentless node. No agent checks apply.";
  if (drift) return `${node.name} has ${some(drift, "drifted check")}.${unknown ? ` ${unknown} could not be verified.` : ""}`;
  return node.reason ?? (unknown ? `${some(unknown, "check")} could not be verified.` : `${node.name} has no drift.`);
}

const INSTANCE = "instance:";

export function NodeOverview({
  node,
  fleet,
  started,
  report,
  checking,
  onCheck,
  onDismiss,
  open,
}: {
  node: NodeRecord;
  fleet: Fleet;
  /** The operations started on this page. */
  started: readonly NodeOperation[];
  /** Doctor was asked: every check shows, not only the differences. */
  report: boolean;
  checking: boolean;
  onCheck: () => void;
  onDismiss: () => void;
} & Pick<PageProps, "open">) {
  const doctor = useLabChoice("Mission Control", "nodeDoctor", "Doctor", ["checks", "issue counts"]);
  const metrics = useLabChoice("Mission Control", "nodeMetrics", "Metrics", ["ready", "loading", "none", "not available"]);
  const load = metrics === "ready" ? node.metrics : undefined;
  const { history, state } = fleet;
  const tracks = tracksOfNode(history, node);
  const [retried, setRetried] = useState(false);
  /** The instance that is pointed at in the rows, and in its table. */
  const [named, setNamed] = useState<string>();
  const [listed, setListed] = useState<string>();
  const differences = node.health === "Drifted" ? node.checks.filter((check) => check.status === "drift") : [];
  const instances = INSTANCES.filter((instance) => instance.nodeId === node.id).map((instance) => ({
    ...instance,
    status: RECORDS.find(({ id }) => id === instance.id)?.status ?? "Active",
  }));
  const own = ({ owner }: { owner: { type: string; id: string } }) => owner.type === "node" && owner.id === node.id;
  const processes = PROCESSES.filter(own);
  const schedules = SCHEDULES.filter(own);
  const operations: readonly NodeOperation[] = [
    ...started,
    ...OPERATIONS.filter(({ target }) => target.type === "node" && target.id === node.id).map((operation) => ({
      id: operation.id,
      kind: operation.kind,
      status: capital(operation.status),
      step: operation.failedStep ?? operation.currentStep ?? operation.errorCode,
      started: operation.started === undefined ? "—" : ago(operation.started, now()),
    })),
  ];
  const check = (
    <PanelBarGroup>
      <PanelBarButton icon="diagnostics" label="Run doctor" disabled={checking} onClick={onCheck}>
        {checking ? "Checking…" : "Run doctor"}
      </PanelBarButton>
    </PanelBarGroup>
  );
  const mono = (value: string, label: string) => (
    <>
      <span className="mc-cut">{value}</span>
      <Copy value={value} label={`Copy ${label}`} />
    </>
  );
  return (
    <>
      {tracks.length > 0 && (load || metrics === "loading") && (
        <Recording
          history={history}
          tracks={tracks}
          waiting={state === "loading" || metrics === "loading"}
          notes={state === "one part failed" && !retried ? { disk: <NotLoaded what="Disk" retry={() => setRetried(true)} /> } : {}}
          marked={listed && INSTANCE + listed}
          onPoint={(key) => setNamed(key?.startsWith(INSTANCE) ? key.slice(INSTANCE.length) : undefined)}
          open={open}
        />
      )}
      <Cards columns={!!load}>
        {report ? (
          <Card
            title="Doctor report"
            count={`${node.checks.length} ${node.checks.length === 1 ? "check" : "checks"}`}
            wide
            actions={
              <PanelBarGroup>
                <PanelBarButton icon="close" label="Dismiss" onClick={onDismiss} />
              </PanelBarGroup>
            }
          >
            <p className="mcx-nodes-line">{verdict(node)}</p>
            {node.checks.length > 0 && <Checks label="Doctor report" rows={node.checks} />}
          </Card>
        ) : doctor === "issue counts" ? (
          <Card title="Active doctor issues" count={DOCTOR_ISSUES.reduce((sum, { findings }) => sum + findings, 0)} wide actions={check}>
            <Table
              label="Active doctor issues"
              rows={DOCTOR_ISSUES}
              rowId={(issue) => issue.code}
              detail={(issue) => `${issue.resource} · ${issue.since}`}
              columns={[
                { key: "code", label: "Code", flex: true, cell: (issue) => <Status state="attention">{issue.code}</Status> },
                { key: "findings", label: "Findings", width: "88px", align: "end", cell: (issue) => issue.findings, sort: (issue) => issue.findings },
                { key: "resource", label: "Resource", from: 480, flex: true, muted: true, cell: (issue) => issue.resource },
                { key: "since", label: "Since", from: 560, width: "96px", align: "end", muted: true, cell: (issue) => issue.since },
              ]}
            />
          </Card>
        ) : (
          differences.length > 0 && (
            <Card title="Differences" count={differences.length} wide actions={check}>
              <Checks label="Differences" rows={differences.slice(0, 3)} />
              {(differences.length > 3 || node.checks.some(({ status }) => status === "unverifiable")) && (
                <p className="mcx-nodes-foot">
                  {differences.length > 3 ? `${differences.length - 3} more in Doctor.` : "Some checks could not be verified."}
                </p>
              )}
            </Card>
          )
        )}
        <Card title="Properties">
          <PropertyList>
            <Property icon="tag" label="Name">
              {mono(node.name, "name")}
            </Property>
            <Property icon="link" label="Connection">
              <Status {...(node.connection === "Offline" && { state: "failed" })}>{node.connection}</Status>
            </Property>
            <Property icon="activity" label="Health">
              <Status {...(node.health === "Offline" ? { state: "failed" } : ["Drifted", "Unverified"].includes(node.health) && { state: "attention" })}>
                {node.health}
              </Status>
            </Property>
            {node.updating && (
              <Property icon="refresh" label="Update">
                <Status state="running">Updating</Status>
                <More>· {node.updating}</More>
              </Property>
            )}
            {node.connection !== "Agentless" && (
              <>
                <Property icon="clock" label="Last heartbeat">
                  {node.heartbeat}
                </Property>
                <Property icon="history" label="Last state report">
                  <span className={node.reportExpired ? "mc-warn" : undefined}>
                    {node.report}
                    {node.reportExpired && " (expired)"}
                  </span>
                </Property>
              </>
            )}
            <Property icon="layers" label="Roles">
              <span className="mc-cut" data-tip={node.roles.join(", ")}>
                {node.roles.join(", ")}
              </span>
            </Property>
            <Property icon="computer-mini" label="Platform">
              {node.platform === "macos" ? "macOS" : "Linux"}
            </Property>
            <Property icon="cpu" label="Architecture">
              {node.architecture}
            </Property>
            {node.version && (
              <Property icon="package" label="Version">
                {node.version}
              </Property>
            )}
            {node.tld && (
              <Property icon="globe" label="TLD">
                {node.tld}
              </Property>
            )}
            <Property icon="shield" label="WireGuard IP">
              {mono(node.wireguard, "WireGuard IP")}
            </Property>
            {node.lan && (
              <Property icon="route" label="LAN IP">
                {mono(node.lan, "LAN IP")}
              </Property>
            )}
            <Property icon="terminal" label="SSH">
              {mono(node.ssh, "SSH address")}
            </Property>
            {node.failure && (
              <Property icon="workflow" label="Failed step">
                <span className="mc-alarm mc-cut">
                  {node.failure.step} ({node.failure.code})
                </span>
              </Property>
            )}
          </PropertyList>
        </Card>
        <Card title="Metrics now" {...(load && { count: `up ${load.uptime}` })}>
          {metrics === "loading" ? (
            <Loading />
          ) : metrics === "not available" ? (
            <p className="mcx-nodes-line" data-quiet="">Metrics are not available on this node.</p>
          ) : !load ? (
            <p className="mcx-nodes-line" data-quiet="">No metrics.</p>
          ) : (
            <Load {...load} />
          )}
        </Card>
        <Card title="Instances on this node" count={instances.length} wide>
          <Table
            label="Instances on this node"
            rows={instances}
            rowId={(instance) => instance.id}
            onOpen={(instance) => open({ view: "instances", item: instance.id })}
            marked={named}
            onPoint={setListed}
            detail={(instance) => `${instance.kind} · ${instance.domain}`}
            empty="None."
            columns={[
              { key: "project", label: "Project", flex: true, cell: (instance) => projectById(instance.projectId)!.slug, sort: (instance) => instance.projectId },
              { key: "name", label: "Name", flex: true, cell: (instance) => instance.name, sort: (instance) => instance.name },
              { key: "placement", label: "Placement", from: 480, width: "112px", muted: true, cell: (instance) => instance.kind, sort: (instance) => instance.kind },
              { key: "domain", label: "Domain", from: 620, flex: true, muted: true, cell: (instance) => instance.domain, sort: (instance) => instance.domain },
              {
                key: "status",
                label: "Status",
                width: "104px",
                cell: ({ status }) => <Status {...(status === "Failed" ? { state: "failed" } : status === "Creating" && { state: "running" })}>{status}</Status>,
                sort: (instance) => instance.status,
              },
            ]}
          />
        </Card>
        <Card title="Node processes" count={processes.length} wide>
          <Table
            label="Node processes"
            rows={processes}
            rowId={(process) => process.id}
            onOpen={(process) => open({ view: "processes", item: process.id })}
            empty="None."
            columns={[
              { key: "name", label: "Name", flex: true, cell: (process) => process.name, sort: (process) => process.name },
              {
                key: "status",
                label: "Status",
                width: "120px",
                cell: (process) => (
                  <Status state={processState(process).state}>{processState(process).words}</Status>
                ),
                sort: (process) => process.status ?? "",
              },
              { key: "cpu", label: "CPU", width: "64px", align: "end", cell: ({ cpu }) => (cpu === undefined ? "—" : `${Math.round(cpu * 100)}%`), sort: ({ cpu }) => cpu ?? -1 },
              { key: "memory", label: "Mem", width: "64px", align: "end", cell: ({ memory }) => (memory === undefined ? "—" : `${(memory / 1024 ** 3).toFixed(1)}G`), sort: ({ memory }) => memory ?? -1 },
            ]}
          />
        </Card>
        {schedules.length > 0 && (
          <Card title="Node schedules" count={schedules.length} wide>
            <Table
              label="Node schedules"
              rows={schedules}
              rowId={(schedule) => schedule.id}
              onOpen={(schedule) => open({ view: "schedules", item: schedule.id })}
              columns={[
                { key: "name", label: "Name", flex: true, cell: (schedule) => schedule.name, sort: (schedule) => schedule.name },
                { key: "calendar", label: "Calendar", flex: true, muted: true, cell: (schedule) => schedule.calendar },
                {
                  key: "last",
                  label: "Last run",
                  width: "120px",
                  cell: ({ lastResult }) => <Status {...(lastResult === "failed" && { state: "failed" })}>{capital(lastResult ?? "never")}</Status>,
                  sort: ({ lastResult }) => lastResult ?? "",
                },
              ]}
            />
          </Card>
        )}
        {operations.length > 0 && (
          <Card title="Node operations" count={operations.length} wide>
            <Table
              label="Node operations"
              rows={operations}
              rowId={(operation) => String(operation.id)}
              onOpen={(operation) => open({ view: "operations", ...(!operation.here && { item: String(operation.id) }) })}
              detail={(operation) => operation.step ?? "—"}
              columns={[
                { key: "kind", label: "Operation", flex: true, cell: (operation) => operation.kind, sort: (operation) => operation.kind },
                {
                  key: "status",
                  label: "Status",
                  width: "120px",
                  cell: ({ status }) => <Status {...(["Failed", "Interrupted"].includes(status) ? { state: "failed" } : status === "Running" && { state: "running" })}>{status}</Status>,
                  sort: (operation) => operation.status,
                },
                { key: "step", label: "Step", from: 520, flex: true, muted: true, cell: (operation) => operation.step ?? "—" },
                { key: "started", label: "Started", width: "88px", align: "end", muted: true, cell: (operation) => operation.started },
              ]}
            />
          </Card>
        )}
      </Cards>
    </>
  );
}

const Checks = ({ label, rows }: { label: string; rows: readonly Check[] }) => (
  <Table
    label={label}
    rows={rows}
    rowId={(check) => `${check.family}/${check.name}`}
    detail={(check) => <span data-tip={check.message}>{[check.family, check.message].filter(Boolean).join(" · ")}</span>}
    columns={[
      { key: "check", label: "Check", flex: true, cell: (check) => check.name, sort: (check) => check.name },
      { key: "family", label: "Family", from: 600, width: "88px", muted: true, cell: (check) => check.family, sort: (check) => check.family },
      {
        key: "status",
        label: "Status",
        width: "120px",
        cell: (check) => {
          const { label, ...state } = CHECKS[check.status];
          return <Status {...state}>{label}</Status>;
        },
        sort: (check) => check.status,
      },
      { key: "detail", label: "Detail", from: 600, flex: true, muted: true, cell: (check) => <span data-tip={check.message}>{check.message ?? "—"}</span> },
    ]}
  />
);

/** The load of every core, then of the memory and the swap. The disk's is in the rows. */
function Load({ cores, memory, swap }: NonNullable<NodeRecord["metrics"]>) {
  const of = ([used, total]: readonly [number, number]) => `${used.toFixed(1)}G/${total}G`;
  return (
    <div className="mcx-nodes-load">
      <div>
        {cores.map((core, index) => (
          <Meter key={index} label={String(index)} ratio={core} {...FULL} />
        ))}
      </div>
      <div>
        <Meter label="Mem" ratio={share(memory)} reading={of(memory)} {...FULL} />
        <Meter label="Swp" ratio={share(swap)} reading={of(swap)} {...FULL} />
      </div>
    </div>
  );
}
