// A database: how it is reached, its tables and its users.
import {
  Card,
  Cards,
  Copy,
  Detail,
  Loading,
  Menu,
  nodeById,
  PanelBarButton,
  PanelBarGroup,
  Properties,
  Property,
  PropertyLink,
  Status,
  Table,
  useConfirm,
  usePrompt,
  type PageProps,
} from "../shared";
import { copyFeedText } from "../../../../../lab-ios/src/components/copyFeedText";
import { serverPage } from "../recording/databases";
import { useFleet } from "../recording/fleet";
import { NOW } from "../recording/outlook";
import { bytes, moment } from "../recording/words";
import { backupOf, type Database, type DatabaseUser } from "./fixture";

/** A long list ends in "…"; its tooltip has all of it. */
const privilegesOf = ({ privileges }: DatabaseUser) => {
  const all = privileges.join(", ");
  return <span data-tip={privileges.length > 2 ? all : undefined}>{all}</span>;
};

export function DatabaseDetail({
  database,
  tables,
  users,
  open,
  onDestroy,
}: {
  database: Database;
  tables: "ready" | "loading" | "failed";
  users: "ready" | "failed";
  open: PageProps["open"];
  onDestroy: () => void;
}) {
  const confirm = useConfirm();
  const said = usePrompt();
  const backup = backupOf(database, useFleet().scene);
  const node = nodeById(database.nodeId)!;
  const command = `orbit database:query ${database.slug}`;
  const query = async () =>
    said.tell(
      `${(await copyFeedText(command)) ? "Copied" : "Run"} ${command}. The query console needs an interactive terminal.`,
    );
  /** A value to use elsewhere. */
  const copied = (value: string, what: string) => (
    <>
      <span className="mcx-databases-cut">{value}</span>
      <Copy value={value} label={`Copy ${what}`} />
    </>
  );
  return (
    <Detail
      list="Databases"
      current={database.slug}
      onBack={() => open({})}
      title={database.slug}
      actions={
        <PanelBarGroup>
          <Menu
            label={`Actions for ${database.slug}`}
            entries={[
              { label: "Query", icon: "terminal", run: () => void query() },
              "separator",
              {
                label: "Destroy",
                icon: "delete",
                danger: true,
                run: () =>
                  confirm.ask({
                    title: `Destroy ${database.slug}`,
                    body: "This destroys the connection record. The physical database is not dropped.",
                    confirm: "Destroy",
                    destructive: true,
                    run: onDestroy,
                  }),
              },
            ]}
          >
            {(opener) => <PanelBarButton icon="more-horizontal" label="Actions" {...opener} />}
          </Menu>
        </PanelBarGroup>
      }
      notices={said.view}
    >
      <Cards columns>
        <Properties wide>
          <Property icon="layers" label="Driver">
            {database.driver}
          </Property>
          {database.server && (
            <Property icon="database" label="Server">
              <PropertyLink onClick={() => open(serverPage(database.server!))}>{database.server}</PropertyLink>
            </Property>
          )}
          <Property icon="server" label="Node">
            <PropertyLink onClick={() => open({ view: "nodes", item: node.id })}>{node.name}</PropertyLink>
          </Property>
          <Property icon="disk" label="Size">
            {bytes(database.size)}
          </Property>
          {(backup || database.production) && (
            <Property icon="history" label="Last backup">
              {backup ? moment(backup, NOW) : <Status state="attention">No backup</Status>}
            </Property>
          )}
          {database.host && (
            <Property icon="plug" label="Host">
              {copied(database.host, "host")}
            </Property>
          )}
          {database.path && (
            <Property icon="folder" label="Path">
              {copied(database.path, "path")}
            </Property>
          )}
          {database.database && (
            <Property icon="database" label="Database">
              {copied(database.database, "database name")}
            </Property>
          )}
          {database.username && (
            <Property icon="user" label="Username">
              {copied(database.username, "username")}
            </Property>
          )}
          {database.username && (
            <Property icon="lock" label="Password">
              <span aria-label="Set, not shown">••••••••</span>
            </Property>
          )}
        </Properties>
        <Card title="Tables" {...(tables === "ready" && database.tables.length > 0 && { count: database.tables.length })}>
          {tables === "loading" ? (
            <Loading />
          ) : tables === "failed" ? (
            <p className="mcx-databases-failed">
              <Status state="attention">Could not load tables: the server did not answer.</Status>
            </p>
          ) : (
            <Table
              label="Tables"
              rows={database.tables}
              rowId={(table) => table}
              empty="No tables."
              columns={[{ key: "table", label: "Table", flex: true, cell: (table) => table }]}
            />
          )}
        </Card>
        <Card title="Users" {...(users === "ready" && database.users.length > 0 && { count: database.users.length })}>
          {users === "failed" ? (
            <p className="mcx-databases-failed">
              <Status state="attention">Database users unavailable right now.</Status>
            </p>
          ) : (
            <Table
              label="Users"
              rows={database.users}
              rowId={(user) => user.username}
              empty="No users recorded."
              detail={(user) => user.createdBy && `Created by ${user.createdBy}`}
              columns={[
                { key: "username", label: "Username", flex: true, cell: (user) => user.username },
                { key: "privileges", label: "Privileges", flex: true, cell: privilegesOf },
                { key: "created", label: "Created by", flex: true, cell: (user) => user.createdBy ?? "—", from: 480 },
              ]}
            />
          )}
        </Card>
      </Cards>
      {confirm.view}
    </Detail>
  );
}
