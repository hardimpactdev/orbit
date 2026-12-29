// The Databases page's invented records. Nodes and projects are those of the shared fleet; the addresses are from
// the range that is reserved for documentation.

export interface DatabaseServer {
  readonly slug: string;
  readonly driver: string;
  /** The version it runs. */
  readonly tag: string;
  readonly nodeId: string;
  readonly endpoint: string;
  readonly status: "Active" | "Updating" | "Stopped";
}

export interface DatabaseUser {
  readonly username: string;
  readonly privileges: readonly string[];
  readonly createdBy?: string;
}

/** A connection to a database: on a server, or a file in an instance. */
export interface Database {
  readonly slug: string;
  readonly driver: string;
  readonly nodeId: string;
  readonly host?: string;
  readonly path?: string;
  readonly database?: string;
  readonly username?: string;
  readonly tables: readonly string[];
  readonly users: readonly DatabaseUser[];
}

export const SERVERS: readonly DatabaseServer[] = [
  { slug: "postgres-main", driver: "pgsql", tag: "17", nodeId: "node-1", endpoint: "192.0.2.10:5432", status: "Active" },
  { slug: "mysql-main", driver: "mysql", tag: "8.4", nodeId: "node-1", endpoint: "192.0.2.10:3306", status: "Active" },
  { slug: "valkey-main", driver: "redis", tag: "8", nodeId: "node-1", endpoint: "192.0.2.10:6379", status: "Active" },
  { slug: "valkey-dev", driver: "redis", tag: "8", nodeId: "node-3", endpoint: "192.0.2.30:6379", status: "Active" },
  { slug: "postgres-dev", driver: "pgsql", tag: "17", nodeId: "node-3", endpoint: "192.0.2.30:5432", status: "Stopped" },
];

const LARAVEL = ["cache", "cache_locks", "failed_jobs", "job_batches", "jobs", "migrations", "sessions", "users"];
const READ = ["SELECT"];
const WRITE = ["SELECT", "INSERT", "UPDATE", "DELETE"];

export const DATABASES: readonly Database[] = [
  {
    slug: "ledger",
    driver: "pgsql",
    nodeId: "node-1",
    host: "192.0.2.10:5432",
    database: "ledger_production",
    username: "ledger",
    tables: [...LARAVEL, "accounts", "entries", "invoice_lines", "invoices", "payments"].sort(),
    users: [
      { username: "ledger", privileges: ["ALL"], createdBy: "orbit" },
      { username: "ledger_reports", privileges: READ, createdBy: "ledger/production" },
      { username: "ledger_import", privileges: WRITE },
    ],
  },
  {
    slug: "atlas",
    driver: "pgsql",
    nodeId: "node-1",
    host: "192.0.2.10:5432",
    database: "atlas_production",
    username: "atlas",
    tables: [...LARAVEL, "layers", "maps", "places"].sort(),
    users: [{ username: "atlas", privileges: ["ALL"], createdBy: "orbit" }],
  },
  {
    slug: "harbor",
    driver: "mysql",
    nodeId: "node-1",
    host: "192.0.2.10:3306",
    database: "harbor_production",
    username: "harbor",
    tables: [...LARAVEL, "documents", "index_runs", "sources"].sort(),
    users: [
      { username: "harbor", privileges: ["ALL"], createdBy: "orbit" },
      { username: "harbor_search", privileges: READ, createdBy: "harbor/production" },
    ],
  },
  {
    slug: "relay",
    driver: "pgsql",
    nodeId: "node-1",
    host: "192.0.2.10:5432",
    database: "relay_production",
    username: "relay",
    tables: [...LARAVEL, "deliveries", "endpoints", "events"].sort(),
    users: [{ username: "relay", privileges: ["ALL"], createdBy: "orbit" }],
  },
  {
    slug: "ledger-dev",
    driver: "pgsql",
    nodeId: "node-3",
    host: "192.0.2.30:5432",
    database: "ledger_dev",
    username: "ledger",
    tables: [],
    users: [{ username: "ledger", privileges: ["ALL"], createdBy: "orbit" }],
  },
  {
    slug: "kite",
    driver: "sqlite",
    nodeId: "node-1",
    path: "/srv/apps/kite/shared/database.sqlite",
    tables: [...LARAVEL, "flights"].sort(),
    users: [],
  },
];
