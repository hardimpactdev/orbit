// The Routes page's invented records: one for every instance of the shared fleet, under the instance's id, and
// four others.
import { INSTANCES, type FleetInstance } from "../shared/fleet";

export const KINDS = ["App", "Process", "Proxy"] as const;
export const PUBLICATIONS = ["Private", "Public"] as const;

export interface RouteTarget {
  readonly instanceId: string;
  readonly position: number;
}

export interface Route {
  readonly id: string;
  readonly domain: string;
  readonly kind: (typeof KINDS)[number];
  readonly publication: (typeof PUBLICATIONS)[number];
  readonly provenance: "Managed" | "Custom";
  readonly status: "active" | "pending" | "removing" | "failed";
  readonly targets: readonly RouteTarget[];
  /** What answers where no instance does. */
  readonly process?: { readonly id: string; readonly name: string };
  readonly projectId?: string;
  readonly nodeId: string;
  readonly cluster?: string;
  readonly upstream?: string;
  readonly failedStep?: string;
  readonly errorCode?: string;
}

/** What differs from an ordinary route of an instance. */
const SPECIAL: Readonly<Record<string, Partial<Route>>> = {
  "harbor-production": { cluster: "edge" },
  "relay-production": { cluster: "edge" },
  "relay-dev": { status: "failed", failedStep: "certificate", errorCode: "route.certificate_failed" },
  "task-489": { status: "pending" },
};

const ofInstance = (instance: FleetInstance, index: number): Route => ({
  id: instance.id,
  domain: instance.domain,
  kind: "App",
  publication: instance.kind === "production" ? "Public" : "Private",
  provenance: "Managed",
  status: "active",
  targets: [{ instanceId: instance.id, position: 0 }],
  projectId: instance.projectId,
  nodeId: instance.nodeId,
  upstream: `127.0.0.1:${8001 + index}`,
  ...SPECIAL[instance.id],
});

export const ROUTES: readonly Route[] = [
  ...INSTANCES.map(ofInstance),
  {
    id: "orbit-reverb",
    domain: "ws.orbit.example.com",
    kind: "Process",
    publication: "Public",
    provenance: "Managed",
    status: "active",
    targets: [],
    process: { id: "orbit-production-reverb", name: "reverb" },
    projectId: "orbit",
    nodeId: "node-1",
    upstream: "127.0.0.1:6001",
  },
  {
    id: "lumen-reverb",
    domain: "ws.lumen.example.test",
    kind: "Process",
    publication: "Private",
    provenance: "Managed",
    status: "active",
    targets: [],
    process: { id: "lumen-dev-reverb", name: "reverb" },
    projectId: "lumen",
    nodeId: "node-2",
    upstream: "127.0.0.1:6002",
  },
  {
    id: "metrics",
    domain: "metrics.example.test",
    kind: "Proxy",
    publication: "Private",
    provenance: "Custom",
    status: "active",
    targets: [],
    nodeId: "node-1",
    upstream: "127.0.0.1:3000",
  },
  {
    id: "status",
    domain: "status.example.com",
    kind: "Proxy",
    publication: "Public",
    provenance: "Custom",
    status: "active",
    targets: [],
    nodeId: "node-1",
    upstream: "127.0.0.1:3001",
  },
];
