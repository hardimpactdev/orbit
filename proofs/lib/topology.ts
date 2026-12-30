const nested = { gateway: 1024, "app-a": 6144, "app-b": 6144, allowed: 512 };
export const topologies = {
  // World A: a managed Hub, one bare Node, one that already serves production, and
  // two plain peers. The packages every role needs are installed on both Nodes.
  control: {
    memory: { gateway: 2048, "node-a": 2048, "node-b": 2048, allowed: 512, denied: 512, machine: 1536 },
    managed: true,
    poolGiB: 24,
    roles: { "node-a": null, "node-b": "app-prod" },
    pools: { "node-a": ["instance-pool", "release-pool"], "node-b": ["instance-pool", "release-pool"] },
    // Growing a Btrfs filesystem needs a capability no unprivileged container has. One
    // virtual machine supplies its own kernel. It stays off until a proof starts it.
    machines: ["machine"],
  },
  // World B: one development Node with every service an Instance uses, and two production
  // Nodes. A database server can move from `dev` to `app-a`, never to `app-b`.
  app: {
    memory: { gateway: 2048, dev: 6144, "app-a": 6144, "app-b": 4096, allowed: 512, denied: 512 },
    // A sleeping Instance is frozen and its memory moves to swap. Without any it is stopped.
    swap: { dev: 4096, "app-a": 4096 },
    poolGiB: 32,
    roles: { dev: ["app-dev", "database", "websocket"], "app-a": ["app-prod", "database"], "app-b": "app-prod" },
    pools: { dev: ["instance-pool"], "app-a": ["release-pool"], "app-b": ["release-pool"] },
    composer: true,
    metrics: ["dev"],
    packages: {
      gateway: ["jq", "sqlite3", "python3"],
      dev: ["docker.io", "python3", "busybox-static", "wireguard-tools"],
      "app-a": ["docker.io", "python3", "busybox-static", "wireguard-tools"],
      "app-b": ["wireguard-tools"],
      denied: ["curl", "ca-certificates"],
    },
  },
  "transfer-dev": {
    memory: nested,
    poolGiB: 32,
    roles: { "app-a": "app-dev", "app-b": "app-dev" },
    pools: { "app-a": ["instance-pool"], "app-b": ["instance-pool"] },
  },
  // Only a development Instance can be cloned to production, so the production
  // pair needs one development Node to clone from. No transfer touches that Node.
  "transfer-prod": {
    memory: { ...nested, "app-dev": 6144 },
    poolGiB: 32,
    roles: { "app-a": "app-prod", "app-b": "app-prod", "app-dev": "app-dev" },
    pools: { "app-a": ["release-pool"], "app-b": ["release-pool"], "app-dev": ["instance-pool"] },
  },
} as const;
export type Topology = keyof typeof topologies;
export const apps = ["app-a", "app-b"] as const;
export type App = (typeof apps)[number];
export type Node = App | "dev" | "app-dev" | "node-a" | "node-b";
export type Guest = Node | "gateway" | "allowed" | "denied" | "machine";
export function topology(value: string): Topology {
  if (!Object.hasOwn(topologies, value)) throw Error("unknown proof topology");
  return value as Topology;
}
export type Spec = {
  memory: Partial<Record<Guest, number>>;
  // The Nodes that enroll while the world is made, each with the roles it starts with.
  roles: Partial<Record<Node, string | readonly string[] | null>>;
  managed?: boolean;
  poolGiB?: number;
  pools?: Partial<Record<Node, readonly string[]>>;
  machines?: readonly Guest[];
  // MiB of the host's swap a guest may use. A guest that is not named gets none.
  swap?: Partial<Record<Guest, number>>;
  // Development Nodes keep the packages of the PHP applications in proofs/fixtures.
  composer?: boolean;
  // Nodes that keep the images of the Metrics extension.
  metrics?: readonly Node[];
  // What a guest of this topology needs beyond what every world installs.
  packages?: Partial<Record<Guest, readonly string[]>>;
};
export function spec(w: { topology: Topology }): Spec {
  return topologies[topology(w.topology)];
}
export const appNodes = (w: { topology: Topology }) => Object.keys(spec(w).roles) as Node[];
export function rolesOf(w: { topology: Topology }, node: Node): readonly string[] {
  const roles = spec(w).roles[node] ?? [];
  return typeof roles === "string" ? [roles] : roles;
}
const nodesWith = (role: string) => (w: { topology: Topology }) =>
  appNodes(w).filter((node) => rolesOf(w, node).includes(role));
export const devNodes = nodesWith("app-dev");
export const databaseNodes = nodesWith("database");

// Only a world whose Nodes host Instances needs their origin repository.
export const hosts = (w: { topology: Topology }) => !spec(w).managed;

// Every live proof belongs to one of three worlds, which a runner can pick by letter.
export const worlds: Record<"a" | "b" | "c", readonly Topology[]> = {
  a: ["control"],
  b: ["app"],
  c: ["transfer-dev", "transfer-prod"],
};

// A golden world has its addresses baked in, so each topology and slot owns one
// fixed bridge subnet in 10.241.0.0/16. Two slots can run side by side.
export function subnet(name: Topology, slot = 0) {
  if (!Number.isInteger(slot) || slot < 0 || slot > 9) throw Error("invalid proof slot, expected 0 to 9");
  const index = Object.keys(topologies).indexOf(topology(name));
  return `10.241.${10 + 10 * index + slot}.1/24`;
}
