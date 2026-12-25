const peers = { gateway: 768, "app-dev": 1024, allowed: 512, denied: 512 };
const single = { memory: peers, roles: { "app-dev": "app-dev" } };
const nested = { gateway: 1024, "app-a": 6144, "app-b": 6144, allowed: 512 };
export const topologies = {
  firewall: single,
  release: { ...single, managed: true },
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
export type Node = App | "app-dev";
export type Guest = Node | "gateway" | "allowed" | "denied";
export function topology(value: string): Topology {
  if (!Object.hasOwn(topologies, value)) throw Error("unknown proof topology");
  return value as Topology;
}
export type Spec = {
  memory: Partial<Record<Guest, number>>;
  roles: Partial<Record<Node, string>>;
  managed?: boolean;
  poolGiB?: number;
  pools?: Partial<Record<Node, readonly string[]>>;
};
export function spec(w: { topology: Topology }): Spec {
  return topologies[topology(w.topology)];
}
export const appNodes = (w: { topology: Topology }) => Object.keys(spec(w).roles) as Node[];
export const devNodes = (w: { topology: Topology }) =>
  appNodes(w).filter((n) => spec(w).roles[n] === "app-dev");

// A golden world has its addresses baked in, so each topology and slot owns one
// fixed bridge subnet in 10.241.0.0/16. Two slots can run side by side.
export function subnet(name: Topology, slot = 0) {
  if (!Number.isInteger(slot) || slot < 0 || slot > 9) throw Error("invalid proof slot, expected 0 to 9");
  const index = Object.keys(topologies).indexOf(topology(name));
  return `10.241.${10 + 10 * index + slot}.1/24`;
}
