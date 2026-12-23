const peers = { gateway: 768, "app-dev": 1024, allowed: 512, denied: 512 };
const single = { memory: peers, roles: { "app-dev": "app-dev" } };
const nested = {
  memory: { gateway: 1024, "app-a": 6144, "app-b": 6144, allowed: 512 },
  roles: { "app-a": "app-dev", "app-b": "app-dev" },
};
export const topologies = {
  firewall: { ...single, chart: "firewall-rule/create" },
  release: { ...single, chart: "gateway/release-deploy", managed: true },
  deploy: {
    ...nested,
    chart: "instance/deploy-production",
    poolGiB: 18,
    roles: { "app-a": "app-dev", "app-b": "app-prod" },
    pools: { "app-a": ["instance-pool"], "app-b": ["release-pool"] },
  },
  transfer: {
    ...nested,
    chart: "instance/transfer",
    poolGiB: 32,
    pools: { "app-a": ["instance-pool", "release-pool"], "app-b": ["instance-pool", "release-pool"] },
  },
} as const;
export type Topology = keyof typeof topologies;
export type Guest = keyof typeof peers | keyof typeof nested.memory;
export type App = keyof typeof nested.roles;
export const apps = Object.keys(nested.roles) as App[];
export type Node = App | "app-dev";
export function topology(value: string): Topology {
  if (!Object.hasOwn(topologies, value)) throw Error("unknown proof topology");
  return value as Topology;
}
export function spec(w: { topology: Topology }): {
  chart: string;
  memory: Partial<Record<Guest, number>>;
  roles: Partial<Record<Node, string>>;
  managed?: boolean;
  poolGiB?: number;
  pools?: Record<App, readonly string[]>;
} {
  return topologies[topology(w.topology)];
}
export const appNodes = (w: { topology: Topology }) => Object.keys(spec(w).roles) as Node[];
