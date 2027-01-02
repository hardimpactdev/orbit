// A server: how near it is to the connections it takes, what it is, and the databases it holds.
import { serverRows } from "../recording/databases";
import { PeriodFilter, useLinks, useRowState, type Fleet } from "../recording/fleet";
import { Recording } from "../recording/Recording";
import { Card, Cards, Copy, Detail, PanelBarGroup, Properties, Property, PropertyLink, Table, type PageProps } from "../shared";
import { DatabaseStatus, LastBackup, nodeName } from "./cells";
import { backupOf, engineOf, type Database, type DatabaseServer } from "./fixture";
import { bytes, count } from "../recording/words";

export function ServerDetail({ server, databases, fleet, open }: { server: DatabaseServer; databases: readonly Database[]; fleet: Fleet; open: PageProps["open"] }) {
  const tracks = serverRows(fleet, server.slug, databases);
  const rows = useRowState(fleet, "connections", "Connections");
  const links = useLinks((database: Database) => `database:${database.slug}`);
  const own = databases.filter((database) => database.server === server.slug);
  return (
    <Detail
      list="Databases"
      current={server.slug}
      onBack={() => open({})}
      title={server.slug}
      facts={
        <>
          <DatabaseStatus status={server.status} />
          <span>{engineOf(server)}</span>
        </>
      }
      {...(tracks.length > 0 && {
        actions: (
          <PanelBarGroup>
            <PeriodFilter />
          </PanelBarGroup>
        ),
      })}
    >
      {tracks.length > 0 && <Recording history={fleet.history} tracks={tracks} open={open} {...rows} {...links.rows} />}
      <Cards>
        <Properties>
          <Property icon="server" label="Node">
            <PropertyLink onClick={() => open({ view: "nodes", item: server.nodeId })}>{nodeName(server.nodeId)}</PropertyLink>
          </Property>
          <Property icon="plug" label="Endpoint">
            <span className="mcx-databases-cut">{server.endpoint}</span>
            <Copy value={server.endpoint} label="Copy endpoint" />
          </Property>
          <Property icon="layers" label="Driver">
            {server.driver}
          </Property>
          <Property icon="link" label="Connections">
            {count(server.limit)} at most
          </Property>
        </Properties>
        <Card title="Databases" count={own.length}>
          <Table
            label="Databases"
            {...links.list}
            rows={own}
            rowId={(database) => database.slug}
            onOpen={(database) => open({ item: database.slug })}
            sortedBy={{ key: "name" }}
            empty="No databases."
            columns={[
              { key: "name", label: "Name", flex: true, cell: (database) => database.slug, sort: (database) => database.slug },
              { key: "size", label: "Size", width: "96px", align: "end", from: 440, cell: (database) => bytes(database.size), sort: (database) => database.size },
              { key: "backup", label: "Last backup", width: "144px", cell: (database) => <LastBackup database={database} at={backupOf(database, fleet.scene)} />, sort: (database) => backupOf(database, fleet.scene) ?? 0 },
            ]}
          />
        </Card>
      </Cards>
    </Detail>
  );
}
