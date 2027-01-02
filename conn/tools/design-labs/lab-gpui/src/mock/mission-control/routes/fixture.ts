// The Routes page's invented records: one for every instance of the shared fleet, under the instance's id, and
// four others.
import type { Scene } from "../recording/history";
import { INSTANCES, instancesIn, MORE_INSTANCES, type FleetInstance } from "../shared/fleet";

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
  /** Who signed its certificate, and how many days that lasts if nothing renews it. */
  readonly certificate?: { readonly by: string; readonly days: number };
}
/** A certificate is renewed when a third of its time is left. One with less than this many days was not. */
export const RENEWED = 14;

/** What differs from an ordinary route of an instance. */
const SPECIAL: Readonly<Record<string, Partial<Route>>> = {
  "harbor-production": { cluster: "edge" },
  "relay-production": { cluster: "edge" },
  "relay-dev": { status: "failed", failedStep: "certificate", errorCode: "route.certificate_failed" },
  "task-489": { status: "pending" },
};
/** A public domain has a certificate of its own, for 90 days. A private one's comes from its node, whose own certificate
 *  is what runs out: 365 days, renewed when 90 are left. */
const NODE_DAYS: Readonly<Record<string, number>> = { "node-1": 318, "node-2": 254, "node-3": 137, "node-4": 201 };
function certified(route: Route): Route {
  if (route.status !== "active") return route;
  const seed = [...route.domain].reduce((sum, letter) => (sum * 31 + letter.charCodeAt(0)) % 997, 7);
  const days = route.publication === "Public" ? 31 + (seed % 58) : (NODE_DAYS[route.nodeId] ?? 95 + (seed % 260));
  return { ...route, certificate: { by: route.publication === "Public" ? "a public authority" : route.nodeId, days: NOT_RENEWED[route.id] ?? days } };
}
/** Its renewal is refused: the domain's check does not reach what stands behind the proxy. */
const NOT_RENEWED: Readonly<Record<string, number>> = { status: 6 };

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

export const ROUTES: readonly Route[] = ([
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
] satisfies readonly Route[] as readonly Route[]).map(certified);
const MORE_ROUTES = MORE_INSTANCES.map((instance, index) => certified(ofInstance(instance, INSTANCES.length + index)));

/** The routes as the state of the fleet has them: all work in a calm one, a new one has its first, and a large one more. */
export function routesIn(scene: Scene): readonly Route[] {
  if (scene.fresh) return ROUTES.filter(({ id }) => instancesIn(scene).some((instance) => instance.id === id));
  const all = scene.real ? [...ROUTES, ...MORE_ROUTES] : ROUTES;
  if (!scene.calm) return all;
  return all.map(({ failedStep: _, errorCode: __, ...route }) => {
    const well = certified({ ...route, status: route.status === "failed" ? "active" : route.status });
    return well.certificate && well.certificate.days < RENEWED ? { ...well, certificate: { ...well.certificate, days: 61 } } : well;
  });
}
