// Every node: the measured ones with their load, then the others.
import { useState } from "react";
import {
  Card,
  Cards,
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
import { NODE_RECORDS, needsAttention, nodeStatus, type Metrics, type NodeRecord } from "./fixture";
import "./nodes.css";

const FILTERS: readonly { readonly name: string; readonly has: (node: NodeRecord) => boolean }[] = [
  { name: "All", has: () => true },
  { name: "Online", has: (node) => node.connection === "Online" },
  { name: "Attention", has: needsAttention },
];

const average = (cores: readonly number[]) => cores.reduce((sum, core) => sum + core, 0) / cores.length;
export const share = ([used, total]: readonly [number, number]) => used / total;

export const NodeStatus = ({ node }: { node: NodeRecord }) => {
  const { label, state } = nodeStatus(node);
  return (
    <span data-tip={node.updating ? `Updating — ${node.updating}` : (node.failure?.code ?? node.reason)}>
      <Status {...(state && { state })}>{label}</Status>
    </span>
  );
};

const name: Column<NodeRecord> = { key: "name", label: "Name", flex: true, cell: (node) => node.name, sort: (node) => node.name };
const status: Column<NodeRecord> = {
  key: "status",
  label: "Status",
  width: "112px",
  cell: (node) => <NodeStatus node={node} />,
  sort: (node) => nodeStatus(node).label,
};
const wireguard: Column<NodeRecord> = {
  key: "wireguard",
  label: "WireGuard IP",
  width: "120px",
  cell: (node) => node.wireguard,
  sort: (node) => node.wireguard,
};

function load(key: string, label: string, ratio: (metrics: Metrics) => number, limits: { warn?: number; bad?: number } = {}): Column<NodeRecord> {
  return {
    key,
    label,
    flex: true,
    cell: ({ metrics }) => (metrics ? <Meter ratio={ratio(metrics)} {...limits} /> : <span className="mcx-nodes-none">—</span>),
    sort: ({ metrics }) => (metrics ? ratio(metrics) : -1),
  };
}
const TRACKED: readonly Column<NodeRecord>[] = [
  name,
  status,
  {
    key: "roles",
    label: "Roles",
    from: 760,
    width: "64px",
    cell: (node) => <span data-tip={node.roles.join(", ")}>{node.roles.length}</span>,
    sort: (node) => node.roles.length,
  },
  { ...wireguard, from: 620 },
  load("cpu", "CPU", ({ cores }) => average(cores)),
  load("memory", "Mem", ({ memory }) => share(memory)),
  load("disk", "Disk", ({ disk }) => share(disk), { warn: 0.8, bad: 0.9 }),
  { key: "uptime", label: "Uptime", from: 700, width: "80px", muted: true, cell: (node) => node.metrics?.uptime ?? "—" },
];
const OTHER: readonly Column<NodeRecord>[] = [
  name,
  status,
  { key: "architecture", label: "Architecture", from: 480, flex: true, muted: true, cell: (node) => node.architecture, sort: (node) => node.architecture },
  { ...wireguard, flex: true },
];

export function NodesList({ open }: Pick<PageProps, "open">) {
  const all = NODE_RECORDS.use();
  const [search, setSearch] = useState("");
  const [filter, setFilter] = useState("All");
  const state = useLabChoice("Mission Control", "nodesState", "Nodes", ["ready", "loading", "error", "empty"]);
  const measured = useLabChoice("Mission Control", "nodesMetrics", "Node metrics", ["ready", "unavailable"]) === "ready";
  const nodes = state === "ready" ? (measured ? all : all.map(({ metrics: _, ...node }): NodeRecord => node)) : [];
  const words = search.trim().toLowerCase();
  const shown = nodes.filter(
    (node) =>
      FILTERS.find(({ name }) => name === filter)!.has(node) &&
      [node.name, node.wireguard, node.lan, node.ssh, node.platform, node.architecture, node.tld, nodeStatus(node).label, ...node.roles]
        .join(" ")
        .toLowerCase()
        .includes(words),
  );
  const table = (label: string, tracked: boolean, columns: readonly Column<NodeRecord>[]) => {
    const rows = shown.filter((node) => node.tracked === tracked);
    return (
      <Card title={label} count={rows.length}>
        <div className="mcx-nodes-list mcx-nodes-even" data-tracked={tracked || undefined}>
          <Table
            label={label}
            columns={columns}
            rows={rows}
            rowId={(node) => node.id}
            onOpen={(node) => open({ item: node.id })}
            detail={(node) => (tracked ? [node.wireguard, node.roles.join(", ")].join(" · ") : node.architecture)}
            empty={words || filter !== "All" ? "No node matches." : "None."}
          />
        </div>
      </Card>
    );
  };
  return (
    <Page
      label="Nodes"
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
          <PanelBarButton icon="add" label="Create node" onClick={() => open({ item: "new" })} />
        </>
      }
    >
      {state === "loading" ? (
        <Loading />
      ) : state === "error" ? (
        <Failed title="Nodes not loaded" message="The Hub did not answer in time." retry={() => {}} />
      ) : state === "empty" ? (
        <EmptyState icon="server" title="No nodes" action={{ label: "Create node", icon: "add", onClick: () => open({ item: "new" }) }}>
          Add the first machine to the fleet.
        </EmptyState>
      ) : (
        <Cards>
          {table("Tracked nodes", true, TRACKED)}
          {table("Other nodes", false, OTHER)}
        </Cards>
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
