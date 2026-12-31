// The Databases page: how full the servers are and which queries were slow, then every database, on whatever server it
// is. A server is no line of the list: it is what several of them have in common. It is named over the list, narrows it,
// and has a page of its own.
import { useMemo, useState } from "react";
import { databaseRows } from "../recording/databases";
import { PeriodFilter, useFleet, useLinks, useRowState } from "../recording/fleet";
import { Recording } from "../recording/Recording";
import { bytes } from "../recording/words";
import { EmptyState, Failed, Filter, Loading, Missing, Page, Status, Table, useLabChoice, usePrompt, type Column, type PageProps } from "../shared";
import { DatabaseStatus, LastBackup, nodeName } from "./cells";
import { DatabaseDetail } from "./DatabaseDetail";
import { backupOf, DATABASES, databasesIn, engineOf, serversIn, type Database, type DatabaseServer } from "./fixture";
import { ServerDetail } from "./ServerDetail";
import "./databases.css";

const STATES = ["ready", "loading", "error", "empty", "no servers", "tables loading", "tables failed", "users failed"];
/** A database with what the list says of its server and of its last copy. */
interface DatabaseRow extends Database {
  readonly on?: DatabaseServer | undefined;
  readonly backup?: number | undefined;
}
const inOrder = (names: readonly string[]) => [...new Set(names)].sort((a, b) => a.localeCompare(b, "en", { numeric: true }));
const engine = ({ driver, on }: DatabaseRow) => engineOf({ driver, tag: on?.tag });
/** A file answers as long as its instance does. */
const statusOf = ({ on }: DatabaseRow) => on?.status ?? "Active";

const COLUMNS: readonly Column<DatabaseRow>[] = [
  { key: "name", label: "Name", flex: true, cell: (row) => row.slug, sort: (row) => row.slug },
  { key: "server", label: "Server", flex: true, from: 640, cell: (row) => row.server ?? "—", sort: (row) => row.server ?? "" },
  { key: "node", label: "Node", width: "96px", from: 640, cell: (row) => nodeName(row.nodeId), sort: (row) => nodeName(row.nodeId) },
  { key: "engine", label: "Engine", width: "136px", from: 900, cell: engine, sort: engine },
  { key: "size", label: "Size", width: "96px", align: "end", from: 760, cell: (row) => bytes(row.size), sort: (row) => row.size },
  { key: "backup", label: "Last backup", width: "144px", from: 460, cell: (row) => <LastBackup database={row} at={row.backup} />, sort: (row) => row.backup ?? (row.production ? 0 : 1) },
  { key: "status", label: "Status", width: "104px", cell: (row) => <DatabaseStatus status={statusOf(row)} />, sort: statusOf },
];
/** A narrow row's second line. */
const detail = (row: DatabaseRow, out: readonly string[]) =>
  // Its size alone is not worth a line
  out.includes("server") &&
  [out.includes("server") && (row.server ?? engine(row)), out.includes("node") && nodeName(row.nodeId), out.includes("size") && bytes(row.size), out.includes("backup") && row.production && !row.backup && <Status key="backup" state="attention">No backup</Status>].filter(Boolean).flatMap((part, index) => (index ? [" · ", part] : [part]));

export default function DatabasesPage({ item, section, open }: PageProps) {
  const state = useLabChoice("Mission Control", "databasesState", "Databases", STATES);
  const [search, setSearch] = useState("");
  const [node, setNode] = useState("");
  const [server, setServer] = useState("");
  const [retried, setRetried] = useState(false);
  const [destroyed, setDestroyed] = useState<readonly string[]>([]);
  const said = usePrompt();
  const fleet = useFleet();
  const { scene } = fleet;
  const bare = state === "no servers";
  const servers = useMemo(() => (bare ? [] : serversIn(scene)), [scene, bare]);
  const databases = useMemo(
    () =>
      databasesIn(DATABASES, scene)
        .filter((database) => !destroyed.includes(database.slug) && !(bare && database.server))
        .map((database): DatabaseRow => ({ ...database, on: servers.find(({ slug }) => slug === database.server), backup: backupOf(database, scene) })),
    [scene, servers, destroyed, bare],
  );
  const tracks = useMemo(() => databaseRows(fleet, databases), [fleet.history, databases]);
  const opening = useRowState(fleet, "connections", "Connections");
  const links = useLinks((database: DatabaseRow) => [`database:${database.slug}`, `server:${database.server}`]);

  const missing = (what: string) => (
    <Missing list="Databases" current={item} onBack={() => open({})}>
      {what}
    </Missing>
  );
  if (item && section === "server") {
    const found = servers.find((entry) => entry.slug === item);
    return found && state !== "loading" ? <ServerDetail key={item} server={found} databases={databases} fleet={fleet} open={open} /> : missing(found ? "Loading…" : "There is no such server. It may have been removed.");
  }
  if (item) {
    const database = databases.find((entry) => entry.slug === item);
    return database && state !== "loading" ? (
      <DatabaseDetail
        key={database.slug}
        database={database}
        tables={state === "tables loading" ? "loading" : state === "tables failed" ? "failed" : "ready"}
        users={state === "users failed" ? "failed" : "ready"}
        open={open}
        onDestroy={() => {
          setDestroyed([...destroyed, database.slug]);
          said.tell(`Database connection ${database.slug} destroyed.`);
          open({});
        }}
      />
    ) : (
      missing(database ? "Loading…" : "There is no such database. Its connection may have been destroyed.")
    );
  }

  if (fleet.state === "error" || state === "empty")
    return (
      <Page label="Databases" title={<span aria-hidden="true">Databases</span>}>
        {state === "empty" ? (
          <EmptyState icon="database" title="No databases">
            A database appears here once a server or an instance has one.
          </EmptyState>
        ) : (
          <Failed title="Databases not loaded" message="The Hub did not answer in time." retry={() => {}} />
        )}
      </Page>
    );
  const loading = opening.waiting || state === "loading";
  const words = search.trim().toLowerCase();
  const shown = databases.filter(
    (row) =>
      (!node || nodeName(row.nodeId) === node) &&
      (!server || row.server === server) &&
      [row.slug, row.server, nodeName(row.nodeId), engine(row), row.driver, row.database, row.host, row.path, statusOf(row)].some((value) => value?.toLowerCase().includes(words)),
  );
  return (
    <Page
      label="Databases"
      period={<PeriodFilter />}
      // Without a server there is nothing to measure
      rows={
        !bare && <Recording
          history={fleet.history}
          tracks={tracks}
          open={open}
          waiting={loading}
          notes={opening.notes}
          {...links.rows}
          lineTo={(key) => ({ view: "databases", item: key.slice("server:".length), section: "server" })}
          things="the servers"
        />
      }
      line={false}
      search={search}
      onSearch={setSearch}
      filters={
        <>
          <Filter label="Server" icon="database" value={server} options={inOrder(servers.map(({ slug }) => slug))} onChange={setServer} />
          <Filter label="Node" icon="server" value={node} options={inOrder(databases.map((row) => nodeName(row.nodeId)))} onChange={setNode} />
        </>
      }
    >
      {said.view && <div className="mcx-databases-said">{said.view}</div>}
      {loading ? (
        <Loading />
      ) : state === "error" && !retried ? (
        <Failed title="Databases not loaded" message="The Hub did not answer in time." retry={() => setRetried(true)} />
      ) : (
        <Table
          label="Databases"
          {...links.list}
          rows={shown}
          rowId={(row) => row.slug}
          onOpen={(row) => open({ item: row.slug })}
          columns={COLUMNS}
          sortedBy={{ key: "name" }}
          detail={(row, out) => detail(row, out) || null}
          empty={server && !databases.some((row) => row.server === server) ? `Nothing is on ${server} yet.` : "No database matches."}
        />
      )}
    </Page>
  );
}
