// The Databases page: the servers of the fleet and the databases Orbit knows, whatever they run on.
import { useState } from "react";
import {
  Card,
  Cards,
  EmptyState,
  Failed,
  Filter,
  Loading,
  Missing,
  nodeById,
  Page,
  Status,
  Table,
  useLabChoice,
  usePrompt,
  type PageProps,
  healthState,
  stateOf,
} from "../shared";
import { DatabaseDetail } from "./DatabaseDetail";
import { DATABASES, SERVERS, type Database } from "./fixture";
import "./databases.css";

const STATES = ["ready", "loading", "error", "empty", "no servers", "tables loading", "tables failed", "users failed"];

const nodeName = (id: string) => nodeById(id)?.name ?? id;
const NODE_NAMES = [...new Set([...SERVERS, ...DATABASES].map((entry) => nodeName(entry.nodeId)))].sort();
const endpointOf = (database: Database) => database.host ?? database.path ?? "—";

export default function DatabasesPage({ item, open }: PageProps) {
  const state = useLabChoice("Mission Control", "databasesState", "Databases", STATES);
  const [search, setSearch] = useState("");
  const [node, setNode] = useState("");
  const [retried, setRetried] = useState(false);
  const [destroyed, setDestroyed] = useState<readonly string[]>([]);
  const said = usePrompt();

  const databases = DATABASES.filter((database) => !destroyed.includes(database.slug));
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
      <Missing list="Databases" current={item} onBack={() => open({})}>
        {database ? "Loading…" : "There is no such database. Its connection may have been destroyed."}
      </Missing>
    );
  }

  const words = search.trim().toLowerCase();
  const has = (nodeId: string, ...values: (string | undefined)[]) =>
    (!node || nodeName(nodeId) === node) &&
    (!words || [nodeName(nodeId), ...values].some((value) => value?.toLowerCase().includes(words)));
  const servers = SERVERS.filter((server) => has(server.nodeId, server.slug, server.driver, server.tag, server.endpoint, server.status));
  const shown = databases.filter((entry) => has(entry.nodeId, entry.slug, entry.driver, entry.database, endpointOf(entry)));
  return (
    <Page
      label="Databases"
      line={false}
      search={search}
      onSearch={setSearch}
      filters={<Filter label="Node" icon="server" value={node} options={NODE_NAMES} onChange={setNode} />}
    >
      {said.view && <div className="mcx-databases-said">{said.view}</div>}
      {state === "loading" ? (
        <Loading />
      ) : state === "error" && !retried ? (
        <Failed title="Databases not loaded" message="The Hub did not answer in time." retry={() => setRetried(true)} />
      ) : state === "empty" ? (
        <EmptyState icon="database" title="No databases">
          A database appears here once a server or an instance has one.
        </EmptyState>
      ) : (
        <Cards>
          {state !== "no servers" && (
            <Card title="Database servers" count={servers.length}>
              <Table
                label="Database servers"
                roomy
                rows={servers}
                rowId={(server) => server.slug}
                onOpen={(server) => open({ view: "nodes", item: server.nodeId })}
                detail={(server) => `${server.driver}:${server.tag} · ${nodeName(server.nodeId)} · ${server.endpoint}`}
                empty={words || node ? "No server matches." : "No servers."}
                columns={[
                  { key: "server", label: "Server", flex: true, cell: (server) => server.slug, sort: (server) => server.slug },
                  {
                    key: "driver",
                    label: "Driver",
                    flex: true,
                    cell: (server) => `${server.driver}:${server.tag}`,
                    sort: (server) => server.driver,
                    muted: true,
                    from: 640,
                  },
                  {
                    key: "node",
                    label: "Node",
                    flex: true,
                    cell: (server) => nodeName(server.nodeId),
                    sort: (server) => server.nodeId,
                    muted: true,
                    from: 640,
                  },
                  { key: "endpoint", label: "Endpoint", flex: true, cell: (server) => server.endpoint, muted: true, from: 640 },
                  {
                    key: "status",
                    label: "Status",
                    width: "104px",
                    cell: (server) => (
                      <Status state={server.status === "Stopped" ? healthState("broken") : stateOf(server.status)}>{server.status}</Status>
                    ),
                    sort: (server) => server.status,
                  },
                ]}
              />
            </Card>
          )}
          <Card title="Databases" count={shown.length}>
            <Table
              label="Databases"
              roomy
              rows={shown}
              rowId={(database) => database.slug}
              onOpen={(database) => open({ item: database.slug })}
              detail={(database) => [endpointOf(database), database.database].filter(Boolean).join(" · ")}
              empty={words || node ? "No database matches." : "No databases."}
              columns={[
                { key: "slug", label: "Slug", flex: true, cell: (database) => database.slug, sort: (database) => database.slug },
                {
                  key: "driver",
                  label: "Driver",
                  cell: (database) => database.driver,
                  sort: (database) => database.driver,
                  muted: true,
                  from: 400,
                },
                {
                  key: "node",
                  label: "Node",
                  cell: (database) => nodeName(database.nodeId),
                  sort: (database) => database.nodeId,
                  muted: true,
                },
                { key: "host", label: "Host", flex: true, cell: endpointOf, muted: true, from: 640 },
                { key: "database", label: "Database", flex: true, cell: (database) => database.database ?? "—", muted: true, from: 640 },
              ]}
            />
          </Card>
        </Cards>
      )}
    </Page>
  );
}
