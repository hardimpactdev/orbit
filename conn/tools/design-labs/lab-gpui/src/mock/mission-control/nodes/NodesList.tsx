// Every node: how busy they were, as the Dashboard has it, then each as it is now.
import { useState } from "react";
import { PeriodFilter, useFleet } from "../recording/fleet";
import type { History } from "../recording/history";
import { fillingOf } from "../recording/outlook";
import { Recording } from "../recording/Recording";
import { NotLoaded, rowsOn } from "../recording/Rows";
import { onNode } from "../recording/safety";
import { plural, start } from "../recording/words";
import {
  EmptyState,
  Failed,
  Loading,
  Meter,
  Page,
  PanelBarButton,
  Status,
  Table,
  useLabChoice,
  type Column,
  type PageProps,
} from "../shared";
import { DISK_FULL, FULL, NODE_RECORDS, needsAttention, nodesIn, nodeStatus, type Metrics, type NodeRecord } from "./fixture";
import "./nodes.css";

/** A node with what the list says of it beside its own record. */
interface NodeRow extends NodeRecord {
  /** Nothing where Orbit does not know it. */
  readonly restart?: boolean | undefined;
  readonly packages?: boolean | undefined;
  readonly tools?: number | undefined;
  readonly vulnerabilities?: ReturnType<typeof onNode> | undefined;
  /** Its disk is full before long, as its row over the list says. */
  readonly filling: boolean;
}
const rowOf = (node: NodeRecord, { safety, machines }: History, known: boolean): NodeRow => ({
  ...node,
  filling: machines.some(({ id, now, size, daily }) => id === node.id && fillingOf(now.disk, size, daily).soon),
  ...(known && {
    vulnerabilities: onNode(safety, node.id),
    ...(node.connection !== "Offline" && {
      restart: safety.restarts.includes(node.id),
      packages: safety.lateNodes.includes(node.id),
      tools: safety.lateTools[node.id] ?? 0,
    }),
  }),
});
const FILTERS: readonly { readonly name: string; readonly has: (node: NodeRow) => boolean }[] = [
  { name: "All", has: () => true },
  { name: "Online", has: (node) => node.connection === "Online" },
  { name: "Attention", has: (node) => needsAttention(node) || !!node.restart || !!node.vulnerabilities?.urgent || isFull(node) },
];

const average = (cores: readonly number[]) => cores.reduce((sum, core) => sum + core, 0) / cores.length;
/** Its memory or its disk is as good as used up. */
const isFull = ({ metrics, filling }: NodeRow) => filling || (!!metrics && (share(metrics.memory) >= FULL.bad || share(metrics.disk) >= DISK_FULL.warn));
export const share = ([used, total]: readonly [number, number]) => used / total;

export const NodeStatus = ({ node }: { node: NodeRecord }) => {
  const { label, state } = nodeStatus(node);
  return (
    <span data-tip={node.updating ? `Updating — ${node.updating}` : (node.failure?.code ?? node.reason)}>
      <Status {...(state && { state })}>{label}</Status>
    </span>
  );
};

const none = <span className="mcx-nodes-none">—</span>;
function load(key: string, label: string, ratio: (metrics: Metrics) => number, from?: number): Column<NodeRow> {
  return {
    key,
    label,
    flex: true,
    ...(from && { from }),
    cell: ({ metrics }) => (metrics ? <Meter ratio={ratio(metrics)} {...FULL} /> : none),
    sort: ({ metrics }) => (metrics ? ratio(metrics) : -1),
  };
}
/** What is behind on a node, in words. */
const behind = ({ restart, packages, tools = 0 }: NodeRow) =>
  [packages && !restart && "packages", tools && plural(tools, "tool")].filter(Boolean).join(", ");
const Updates = (node: NodeRow) => {
  if (node.tools === undefined) return none;
  const late = behind(node);
  return (
    <span className="mcx-nodes-asks">
      {node.restart && <Status state="attention">Restart</Status>}
      <span>{late ? `${start(late)} behind` : !node.restart && "None behind"}</span>
    </span>
  );
};
/** Both in one line. */
const asksOf = (node: NodeRow) => {
  const known = node.vulnerabilities;
  const late = behind(node);
  return [
    node.restart && "Needs a restart",
    late && `${node.restart ? late : start(late)} behind`,
    !!known?.known && (known.urgent ? plural(known.urgent, "vulnerability needs you", "vulnerabilities need you") : plural(known.known, "vulnerability", "vulnerabilities")),
  ]
    .filter(Boolean)
    .join(" · ");
};
const Vulnerabilities = ({ vulnerabilities: known }: NodeRow) => {
  if (!known) return none;
  return (
    <span className="mcx-nodes-asks">
      {known.urgent > 0 && (
        <Status state="failed">
          {known.urgent} {known.urgent === 1 ? "needs" : "need"} you
        </Status>
      )}
      <span>{known.urgent ? known.known > known.urgent && `of ${known.known}` : !known.known ? "None known" : `${known.known} known${known.fixing ? `, ${known.fixing} being fixed` : ""}`}</span>
    </span>
  );
};
const free = ([used, total]: readonly [number, number]) => {
  const left = total - used;
  return left < 1000 ? `${Math.round(left)}G free` : `${(left / 1000).toFixed(1)}T free`;
};
const COLUMNS: readonly Column<NodeRow>[] = [
  { key: "name", label: "Name", width: "112px", cell: (node) => <span data-tip={node.roles.join(", ")}>{node.name}</span>, sort: (node) => node.name },
  { key: "status", label: "Status", width: "112px", cell: (node) => <NodeStatus node={node} />, sort: (node) => nodeStatus(node).label },
  load("cpu", "CPU now", ({ cores }) => average(cores)),
  load("memory", "Memory now", ({ memory }) => share(memory), 480),
  {
    key: "disk",
    label: "Disk",
    flex: true,
    cell: ({ metrics, filling }) =>
      metrics ? (
        <span className="mcx-nodes-free">
          <Meter ratio={share(metrics.disk)} reading={free(metrics.disk)} {...DISK_FULL} {...(filling && { warn: 0 })} />
        </span>
      ) : (
        none
      ),
    sort: ({ metrics }) => (metrics ? share(metrics.disk) : -1),
  },
  {
    key: "updates",
    label: "Updates",
    from: 980,
    width: "176px",
    cell: Updates,
    sort: ({ restart, tools }) => (tools === undefined ? -1 : (restart ? 1000 : 0) + tools),
  },
  {
    key: "vulnerabilities",
    label: "Vulnerabilities",
    from: 980,
    width: "184px",
    cell: Vulnerabilities,
    sort: ({ vulnerabilities: known }) => (known ? known.urgent * 1000 + known.known : -1),
  },
  { key: "wireguard", label: "WireGuard IP", from: 1200, width: "116px", muted: true, cell: (node) => node.wireguard, sort: (node) => node.wireguard },
  { key: "uptime", label: "Uptime", from: 1200, width: "84px", align: "end", muted: true, cell: (node) => node.metrics?.uptime ?? "—" },
];
/** The rows of the recording that name nodes. What is behind and what is vulnerable are columns here: per node they are
 *  a fact, not a trend. */
const ROWS = ["cpu", "memory", "disk"];
const KEY = "node:";

export function NodesList({ open }: Pick<PageProps, "open">) {
  const fleet = useFleet();
  const { history, scene, state } = fleet;
  const all = NODE_RECORDS.use();
  const [search, setSearch] = useState("");
  const [filter, setFilter] = useState("All");
  const list = useLabChoice("Mission Control", "nodesState", "Nodes", ["ready", "loading", "error", "empty"]);
  const measured = useLabChoice("Mission Control", "nodesMetrics", "Node metrics", ["ready", "unavailable"]) === "ready";
  const [retried, setRetried] = useState(false);
  /** The node that is pointed at in the rows, and in the list. */
  const [named, setNamed] = useState<string>();
  const [listed, setListed] = useState<string>();
  const loading = state === "loading" || list === "loading";
  const known = history.open.total !== undefined;
  const nodes = nodesIn(all, scene, history).map((node) => rowOf(measured ? node : (({ metrics: _, ...rest }) => rest)(node), history, known));
  const words = search.trim().toLowerCase();
  const shown = nodes.filter(
    (node) =>
      FILTERS.find(({ name }) => name === filter)!.has(node) &&
      [node.name, node.wireguard, node.lan, node.ssh, node.platform, node.architecture, node.tld, nodeStatus(node).label, ...node.roles]
        .join(" ")
        .toLowerCase()
        .includes(words),
  );
  const notes = {
    ...(!measured && Object.fromEntries(ROWS.map((id) => [id, "Nothing is measured. Prometheus does not answer."]))),
    ...(state === "one part failed" && !retried && { disk: <NotLoaded what="Disks" retry={() => setRetried(true)} /> }),
  };
  const create = () => open({ item: "new" });
  const add = <PanelBarButton icon="add" label="Create node" onClick={create} />;
  if (state === "error" || list === "empty")
    return (
      <Page label="Nodes" title={<span aria-hidden="true">Nodes</span>} actions={add}>
        {list === "empty" ? (
          <EmptyState icon="server" title="No nodes" action={{ label: "Create node", icon: "add", onClick: create }}>
            Add the first machine to the fleet.
          </EmptyState>
        ) : (
          <Failed title="Nodes not loaded" message="The Hub did not answer in time." retry={() => {}} />
        )}
      </Page>
    );
  return (
    <Page
      label="Nodes"
      period={<PeriodFilter />}
      rows={
        <Recording
          history={history}
          tracks={rowsOn(fleet, { view: "nodes", itemOf: (name) => name }, ROWS)}
          waiting={loading}
          notes={notes}
          marked={listed && KEY + listed}
          onPoint={(key) => setNamed(key?.startsWith(KEY) ? key.slice(KEY.length) : undefined)}
          lineTo={(key) => ({ view: "nodes", item: key.slice(KEY.length) })}
          open={open}
        />
      }
      line={false}
      search={search}
      onSearch={setSearch}
      filters={
        <FilterSwitch
          value={filter}
          count={(name) => nodes.filter(FILTERS.find((entry) => entry.name === name)!.has).length}
          onChange={setFilter}
        />
      }
      actions={
        <>
          {words && filter !== "All" && (
            <PanelBarButton
              icon="clear-circle"
              label="Clear search and filter"
              onClick={() => {
                setSearch("");
                setFilter("All");
              }}
            />
          )}
          {add}
        </>
      }
    >
      {loading ? (
        <Loading />
      ) : list === "error" ? (
        <Failed title="Nodes not loaded" message="The Hub did not answer in time." retry={() => {}} />
      ) : (
        <Table
          label="Nodes"
          roomy
          columns={COLUMNS}
          rows={shown}
          rowId={(node) => node.id}
          onOpen={(node) => open({ item: node.id })}
          marked={named}
          onPoint={setListed}
          // Without their columns, what is behind and what is vulnerable stand under all of the row
          detail={(node, out) => (out.includes("updates") && asksOf(node)) || null}
          empty={words || filter !== "All" ? "No node matches." : "None."}
        />
      )}
    </Page>
  );
}

/** All, online, or in need of a look: one list in three states, as Open and Closed are for pull requests. */
function FilterSwitch({ value, count, onChange }: { value: string; count: (name: string) => number; onChange: (name: string) => void }) {
  return FILTERS.filter(({ name }) => name !== "Attention" || count(name) || value === name).map(({ name }) => (
    <PanelBarButton key={name} label={`${name}, ${count(name)}`} className="mcx-nodes-filter" aria-pressed={value === name} onClick={() => onChange(name)}>
      {name}
      <small>{count(name)}</small>
    </PanelBarButton>
  ));
}
