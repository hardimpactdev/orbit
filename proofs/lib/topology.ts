const nested = { gateway: 1024, "app-a": 6144, "app-b": 6144, allowed: 512 };
export const topologies = {
  // World A: a managed Gateway, one bare Node, one that already serves production, and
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
  deploy: {
    memory: nested,
    poolGiB: 18,
    roles: { "app-a": "app-dev", "app-b": "app-prod" },
    pools: { "app-a": ["instance-pool"], "app-b": ["release-pool"] },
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
export type Node = App | "app-dev" | "node-a" | "node-b";
export type Guest = Node | "gateway" | "allowed" | "denied" | "machine";
export function topology(value: string): Topology {
  if (!Object.hasOwn(topologies, value)) throw Error("unknown proof topology");
  return value as Topology;
}
export type Spec = {
  memory: Partial<Record<Guest, number>>;
  // The Nodes that enroll while the world is made, each with its first role.
  roles: Partial<Record<Node, string | null>>;
  managed?: boolean;
  poolGiB?: number;
  pools?: Partial<Record<Node, readonly string[]>>;
  machines?: readonly Guest[];
};
export function spec(w: { topology: Topology }): Spec {
  return topologies[topology(w.topology)];
}
export const appNodes = (w: { topology: Topology }) => Object.keys(spec(w).roles) as Node[];
export const devNodes = (w: { topology: Topology }) =>
  appNodes(w).filter((n) => spec(w).roles[n] === "app-dev");

// Only a world whose Nodes host Instances needs their origin repository.
export const hosts = (w: { topology: Topology }) => !spec(w).managed;

// Every live proof belongs to one of three worlds, which a runner can pick by letter.
export const worlds: Record<"a" | "b" | "c", readonly Topology[]> = {
  a: ["control"],
  b: ["deploy"],
  c: ["transfer-dev", "transfer-prod"],
};

// A golden world has its addresses baked in, so each topology and slot owns one
// fixed bridge subnet in 10.241.0.0/16. Two slots can run side by side.
export function subnet(name: Topology, slot = 0) {
  if (!Number.isInteger(slot) || slot < 0 || slot > 9) throw Error("invalid proof slot, expected 0 to 9");
  const index = Object.keys(topologies).indexOf(topology(name));
  return `10.241.${10 + 10 * index + slot}.1/24`;
}
