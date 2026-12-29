// The invented fleet every page shares, so that a name on one page is the same thing on the next. Pages add
// their own records in their `fixture.ts` and point at these by `id`.
import { generatedName } from "../../generatedName";

export interface FleetNode {
  readonly id: string;
  readonly name: string;
  readonly platform: "linux" | "macos";
  readonly roles: readonly string[];
  readonly online: boolean;
}

export interface FleetProject {
  readonly id: string;
  readonly slug: string;
  readonly name: string;
  readonly repository: string;
}

export interface FleetInstance {
  readonly id: string;
  readonly projectId: string;
  readonly nodeId: string;
  readonly name: string;
  readonly kind: "development" | "production";
  readonly domain: string;
}

export const NODES: readonly FleetNode[] = [
  { id: "node-1", name: "node-1", platform: "linux", roles: ["hub", "app-prod", "app-dev", "database"], online: true },
  { id: "node-2", name: "node-2", platform: "macos", roles: ["app-dev", "runner"], online: true },
  { id: "node-3", name: "node-3", platform: "linux", roles: ["app-dev", "runner"], online: true },
  { id: "node-4", name: "node-4", platform: "macos", roles: ["app-dev"], online: false },
];

export const PROJECTS: readonly FleetProject[] = [
  "Orbit",
  "Ledger",
  "Atlas",
  "Lumen",
  "Harbor",
  "Relay",
  "Quill",
  "Kite",
  "Compass",
].map((name) => {
  const slug = name.toLowerCase();
  return { id: slug, slug, name, repository: `example-org/${slug}` };
});

/** Twenty: each project's production instance, a development one for the first seven, two feature instances and
 *  those of the board's tasks 482 and 489. */
export const INSTANCES: readonly FleetInstance[] = [
  ...PROJECTS.map((project) => ({
    id: `${project.slug}-production`,
    projectId: project.id,
    nodeId: "node-1",
    name: "production",
    kind: "production" as const,
    domain: `${project.slug}.example.com`,
  })),
  ...PROJECTS.slice(0, 7).map((project, index) => ({
    id: `${project.slug}-dev`,
    projectId: project.id,
    nodeId: ["node-2", "node-3", "node-4"][index % 3]!,
    name: "dev",
    kind: "development" as const,
    domain: `${project.slug}.example.test`,
  })),
  ...[
    { id: "orbit-instance-filters", projectId: "orbit", nodeId: "node-3", name: "instance-filters" },
    { id: "ledger-invoice-export", projectId: "ledger", nodeId: "node-2", name: "invoice-export" },
    { id: "task-482", projectId: "orbit", nodeId: "node-1", name: generatedName(482) },
    { id: "task-489", projectId: "orbit", nodeId: "node-2", name: generatedName(489) },
  ].map((instance) => ({
    ...instance,
    kind: "development" as const,
    // A task's instance answers at its task, not at its long generated name.
    domain: `${instance.id.startsWith("task-") ? instance.id : instance.name}.${instance.projectId}.example.test`,
  })),
];

export const nodeById = (id: string) => NODES.find((node) => node.id === id);
export const projectById = (id: string) => PROJECTS.find((project) => project.id === id);
export const instanceById = (id: string) => INSTANCES.find((instance) => instance.id === id);
/** `project/instance`, as the real panel writes it. */
export const instanceName = (instance: FleetInstance) => `${instance.projectId}/${instance.name}`;
