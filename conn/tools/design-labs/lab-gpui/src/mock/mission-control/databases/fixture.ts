// The Databases page's invented records. Nodes and projects are those of the shared fleet; the addresses are from
// the range that is reserved for documentation. A server runs on a node and holds databases; a database is what an
// instance uses, on a server or as a file of its own.
import type { Scene } from "../recording/history";
import { SCHEDULES } from "../schedules/fixture";
import { instancesIn, MORE_INSTANCES } from "../shared/fleet";

export interface DatabaseServer {
  readonly slug: string;
  readonly driver: string;
  /** The version it runs. */
  readonly tag: string;
  readonly nodeId: string;
  readonly endpoint: string;
  readonly status: "Active" | "Updating" | "Stopped";
  /** How many connections it takes at once. */
  readonly limit: number;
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
  /** The server that holds it. A file has none. */
  readonly server?: string;
  /** The project it is of, and its size in bytes. */
  readonly projectId: string;
  readonly size: number;
  /** In production something should back it up. A cache can be lost. */
  readonly production?: boolean;
  readonly host?: string;
  readonly path?: string;
  readonly database?: string;
  readonly username?: string;
  readonly tables: readonly string[];
  readonly users: readonly DatabaseUser[];
}

export const SERVERS: readonly DatabaseServer[] = [
  { slug: "postgres-main", driver: "pgsql", tag: "17", nodeId: "node-1", endpoint: "192.0.2.10:5432", status: "Active", limit: 100 },
  { slug: "mysql-main", driver: "mysql", tag: "8.4", nodeId: "node-1", endpoint: "192.0.2.10:3306", status: "Active", limit: 151 },
  { slug: "valkey-main", driver: "redis", tag: "8", nodeId: "node-1", endpoint: "192.0.2.10:6379", status: "Active", limit: 1000 },
  { slug: "valkey-dev", driver: "redis", tag: "8", nodeId: "node-3", endpoint: "192.0.2.30:6379", status: "Active", limit: 1000 },
  { slug: "postgres-dev", driver: "pgsql", tag: "17", nodeId: "node-3", endpoint: "192.0.2.30:5432", status: "Stopped", limit: 100 },
];

const MIB = 1024 ** 2;
const LARAVEL = ["cache", "cache_locks", "failed_jobs", "job_batches", "jobs", "migrations", "sessions", "users"];
const READ = ["SELECT"];
const WRITE = ["SELECT", "INSERT", "UPDATE", "DELETE"];

export const DATABASES: readonly Database[] = [
  {
    slug: "ledger",
    server: "postgres-main",
    projectId: "ledger",
    size: 1840 * MIB,
    production: true,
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
    server: "postgres-main",
    projectId: "atlas",
    size: 318 * MIB,
    production: true,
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
    server: "mysql-main",
    projectId: "harbor",
    size: 96 * MIB,
    production: true,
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
    server: "postgres-main",
    projectId: "relay",
    size: 472 * MIB,
    production: true,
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
    server: "postgres-dev",
    projectId: "ledger",
    size: 84 * MIB,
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
    projectId: "kite",
    size: 11 * MIB,
    production: true,
    driver: "sqlite",
    nodeId: "node-1",
    path: "/srv/apps/kite/shared/database.sqlite",
    tables: [...LARAVEL, "flights"].sort(),
    users: [],
  },
  ...(
    [
      ["orbit", "pgsql", "postgres-main", "orbit", 212, true, ["activities", "nodes", "operations"]],
      ["lumen", "pgsql", "postgres-main", "lumen", 905, true, ["embeddings", "memories"]],
      ["quill", "mysql", "mysql-main", "quill", 143, true, ["drafts", "notes"]],
      ["orbit-cache", "redis", "valkey-main", "orbit", 38, false, []],
      ["lumen-cache", "redis", "valkey-main", "lumen", 121, false, []],
      ["ledger-invoice-export", "pgsql", "postgres-dev", "ledger", 79, false, []],
    ] as const
  ).map(([slug, driver, server, projectId, size, production, own], index): Database => {
    const { nodeId, endpoint } = SERVERS.find((entry) => entry.slug === server)!;
    const cache = driver === "redis";
    return {
      slug,
      driver,
      server,
      projectId,
      size: size * MIB,
      production,
      nodeId,
      host: endpoint,
      database: cache ? String(index) : `${slug.replaceAll("-", "_")}${production ? "_production" : ""}`,
      username: slug.replaceAll("-", "_"),
      tables: cache ? [] : [...LARAVEL, ...own].sort(),
      users: [{ username: slug.replaceAll("-", "_"), privileges: ["ALL"], createdBy: "orbit" }],
    };
  }),
];

const ENGINES: Readonly<Record<string, string>> = { pgsql: "PostgreSQL", mysql: "MySQL", redis: "Valkey", sqlite: "SQLite" };
/** "PostgreSQL 17", or "SQLite" without a server. */
export const engineOf = ({ driver, tag }: { readonly driver: string; readonly tag?: string | undefined }) => [ENGINES[driver], tag].filter(Boolean).join(" ");
export const isCache = ({ driver }: Pick<Database, "driver">) => driver === "redis";

/** When something last copied it: the project's own backup, or what dumps all of its node's servers. */
export function backupOf({ projectId, nodeId, production, server, slug }: Database, { calm = false, fresh = false }: Scene = {}): number | undefined {
  if (!production || fresh) return undefined;
  const all = SCHEDULES.find(({ id }) => id === "node-1-dump-databases")!;
  const own = SCHEDULES.find(({ id }) => id === `${projectId}-production-backup`);
  // A dump reads the servers. A file of an instance is in none of them
  const times = [own, (nodeId === "node-1" && server) || calm || !SLUGS.has(slug) ? all : undefined].flatMap((schedule) => schedule?.lastRun ?? []);
  return times.length ? Math.max(...times) : undefined;
}
const SLUGS = new Set(DATABASES.map(({ slug }) => slug));

const MORE_SERVERS: readonly DatabaseServer[] = [
  { slug: "postgres-apps", driver: "pgsql", tag: "17", nodeId: "node-7", endpoint: "192.0.2.17:5432", status: "Active", limit: 400 },
  { slug: "mysql-apps", driver: "mysql", tag: "8.4", nodeId: "node-7", endpoint: "192.0.2.17:3306", status: "Active", limit: 300 },
];
const MORE_DATABASES: readonly Database[] = MORE_INSTANCES.map(({ projectId, kind }, index) => {
  const { slug: server, driver, nodeId, endpoint } = MORE_SERVERS[index % 3 ? 0 : 1]!;
  const slug = kind === "production" ? projectId : `${projectId}-dev`;
  const name = slug.replaceAll("-", "_");
  return { slug, driver, server, projectId, size: (18 + ((index * 137) % 700)) * MIB, production: kind === "production", nodeId, host: endpoint, database: name, username: name, tables: LARAVEL, users: [{ username: name, privileges: ["ALL"], createdBy: "orbit" }] };
});
/** The servers as the state of the fleet has them: none is down in a calm one, and a new one has what its first instance uses. */
export function serversIn({ calm = false, fresh = false, real = false }: Scene): readonly DatabaseServer[] {
  const shown = fresh ? SERVERS.filter(({ slug }) => slug === "postgres-main" || slug === "valkey-main") : real ? [...SERVERS, ...MORE_SERVERS] : SERVERS;
  return calm ? shown.map((server) => ({ ...server, status: "Active" })) : shown;
}
export function databasesIn(databases: readonly Database[], scene: Scene): readonly Database[] {
  const projects = new Set(instancesIn(scene).map(({ projectId }) => projectId));
  const shown = [...databases, ...(scene.real ? MORE_DATABASES : [])].filter(({ projectId }) => projects.has(projectId));
  // An hour after it was installed no night has passed in which one could be backed up
  return scene.fresh ? shown.map((database) => ({ ...database, production: false })) : shown;
}
