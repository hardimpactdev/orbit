// The Instances page's invented records, one for every instance of the shared fleet.
import type { Scene } from "../recording/history";
import { hexOf } from "../../generatedName";
import { SCHEDULES } from "../schedules/fixture";
import { INSTANCES, type FleetInstance } from "../shared";

export type Period = "24h" | "7d" | "30d";
/** What a figure is in each period. */
type Figures = Readonly<Record<Period, number>>;

export interface AnalyticsPage {
  readonly path: string;
  readonly visitors: Figures;
  /** From 0 to 1; nothing was asked of the cache without it. */
  readonly hitRate: number | null;
  readonly wakes: Figures;
}
export interface Analytics {
  readonly enabled: boolean;
  /** Where visits are tracked. One with an error is not reached. */
  readonly hosts: readonly { readonly domain: string; readonly status: string; readonly error?: string }[];
  readonly dashboard: string;
  readonly live: number;
  readonly visitors: Figures;
  readonly pageviews: Figures;
  readonly pages: readonly AnalyticsPage[];
  /** Why its figures cannot be read. */
  readonly error?: string;
}

export interface DeploymentPhase {
  readonly label: string;
  readonly state: "done" | "running" | "failed";
  readonly seconds: number;
  readonly lines: readonly string[];
}
export interface Deployment {
  readonly id: number;
  readonly minutesAgo: number;
  readonly commit: string;
  readonly branch: string;
  readonly by: "Automatic" | "Manual";
  readonly seconds?: number;
  readonly status: "Running" | "Succeeded" | "Failed";
  readonly failedStep?: string;
  readonly errorCode?: string;
  readonly bestEffort?: readonly string[];
  readonly selectedRelease?: string;
  readonly caller?: string;
}

export interface Operation {
  readonly id: number;
  readonly kind: "Deploy" | "Rollback" | "Operation";
  readonly status: "Running" | "Succeeded" | "Failed";
  readonly error?: string;
  readonly by: string;
  readonly caller: string;
}

export interface InstanceSchedule {
  readonly name: string;
  readonly calendar: string;
  readonly lastRun: "Succeeded" | "Failed" | "Never";
}
export interface Job {
  readonly id: string;
  readonly name: string;
  readonly queue: string;
  readonly at: string;
  readonly exception?: string;
}
export interface Queue {
  /** How many wait and failed; the jobs are the newest of them. */
  readonly totals: { readonly pending: number; readonly failed: number };
  readonly queues: readonly { readonly name: string; readonly length: number }[];
  readonly pending: readonly Job[];
  readonly failed: readonly Job[];
}

export interface InstanceRecord extends FleetInstance {
  readonly status: "Active" | "Creating" | "Failed";
  /** Not known before it has run. */
  readonly power?: "Awake" | "Asleep" | undefined;
  readonly checkout: string;
  readonly branch: string;
  readonly steps: number;
  /** None when the fleet has no analytics to offer. */
  readonly analytics?: Analytics | undefined;
  readonly deployments: readonly Deployment[];
  /** The one that runs, or the last one that was followed here. */
  readonly operation?: Operation;
  /** Those of the Schedules page. */
  readonly schedules: readonly InstanceSchedule[];
  /** None when it has no queue that can be read. */
  readonly queue?: Queue | undefined;
  readonly log: readonly string[];
}

export const releaseOf = (deployment: Pick<Deployment, "commit">) => deployment.commit.slice(0, 12);

const loaded = Date.now();
const two = (n: number) => String(n).padStart(2, "0");
/** `2026-12-29 14:02:11`, that many minutes before the page was opened. */
export function stamp(minutesAgo: number) {
  const at = new Date(loaded - minutesAgo * 60_000);
  return `${at.getFullYear()}-${two(at.getMonth() + 1)}-${two(at.getDate())} ${two(at.getHours())}:${two(at.getMinutes())}:${two(at.getSeconds())}`;
}
const clock = (minutesAgo: number) => stamp(minutesAgo).slice(11);

/* Deployments: the newest first, each on a commit of its own. */
function deployments(seed: number, count: number, first: number, newest: Partial<Deployment> = {}): Deployment[] {
  let minutesAgo = first;
  return Array.from({ length: count }, (_, index) => {
    if (index) minutesAgo += 95 + ((seed * 7 + index * 389) % 1900);
    const commit = hexOf(seed * 977 + index * 131 + 5, 40);
    const manual = (seed + index) % 4 === 0;
    const failed = index > 0 && (seed + index) % 11 === 0;
    return {
      id: seed * 100 + count - index,
      minutesAgo,
      commit,
      branch: "main",
      by: manual ? "Manual" : "Automatic",
      ...(manual && { caller: "node-2" }),
      seconds: failed ? 23 : 38 + ((seed * 13 + index * 17) % 61),
      status: failed ? "Failed" : "Succeeded",
      ...(failed
        ? { failedStep: "npm run build", errorCode: "deployment.step_failed" }
        : { selectedRelease: commit.slice(0, 12) }),
      ...(index === 0 && newest),
    } satisfies Deployment;
  });
}

/** A deployment's phases with what they printed, up to the one it failed or is in. */
export function phasesOf(deployment: Deployment): DeploymentPhase[] {
  const release = releaseOf(deployment);
  const all: [label: string, seconds: number, lines: string[]][] = [
    ["source preparation", 3, [`stdout: Fetching ${deployment.branch}`, `stdout: HEAD is now at ${deployment.commit.slice(0, 7)}`]],
    [
      "build: composer install",
      9,
      [
        "stdout: Installing dependencies from lock file",
        "stdout: Verifying lock file contents can be installed on current platform.",
        "stdout: Package operations: 118 installs, 0 updates, 0 removals",
        "stdout: Generating optimized autoload files",
      ],
    ],
    [
      "build: npm run build",
      14,
      deployment.failedStep === "npm run build"
        ? ["stdout: vite building for production...", "stderr: error during build:", 'stderr: Could not resolve "./charts/Trend" from "resources/js/pages/Overview.tsx"']
        : [
            "stdout: vite building for production...",
            "stdout: 1284 modules transformed.",
            "stdout: public/build/manifest.json        14.20 kB",
            "stdout: public/build/assets/app.css       61.07 kB",
            "stdout: public/build/assets/app.js       412.55 kB",
            "stderr: warning: some chunks are larger than 400 kB after minification",
            "stdout: built in 11.84s",
          ],
    ],
    [
      "before activation: migrate",
      4,
      deployment.failedStep === "migrate"
        ? ["stdout: Running migrations.", "stderr: error: column \"archived_at\" of relation \"shipments\" already exists", "stderr: exited 1"]
        : ["stdout: Running migrations.", "stdout: 2026_12_28_101500_add_archived_at_index ....... 38ms DONE"],
    ],
    ["activation", 2, [`stdout: Release ${release} is live`]],
    [
      "after activation: warm cache",
      3,
      deployment.bestEffort ? ["stdout: Warming 40 pages", "stderr: warning: 3 pages answered 503", "stderr: exited 1"] : ["stdout: Warming 40 pages", "stdout: Done"],
    ],
    ["after activation: restart processes", 2, ["stdout: queue restarted", "stdout: web restarted"]],
  ];
  const last =
    deployment.status === "Running" ? 2 : deployment.failedStep ? all.findIndex(([label]) => label.endsWith(deployment.failedStep!)) : all.length - 1;
  return all.slice(0, last + 1).map(([label, seconds, lines], index) => ({
    label,
    seconds,
    lines: deployment.status === "Running" && index === last ? lines.slice(0, 1) : lines,
    state: index < last || deployment.status === "Succeeded" ? "done" : deployment.status === "Running" ? "running" : "failed",
  }));
}
/** The log as the Hub writes it: a line for every phase, then its output. */
export const logOf = (phases: readonly DeploymentPhase[]) =>
  phases.flatMap((phase) => [
    `== ${phase.label} (${phase.state}${phase.state === "running" ? "" : `, ${phase.seconds}s`}) ==`,
    ...phase.lines,
  ]);

/* Analytics. */
const pages = (entries: readonly [path: string, share: number, hitRate: number | null, wakes: number][], total: Figures) =>
  entries.map(([path, share, hitRate, wakes]) => ({
    path,
    visitors: { "24h": Math.round(total["24h"] * share), "7d": Math.round(total["7d"] * share), "30d": Math.round(total["30d"] * share) },
    hitRate,
    wakes: { "24h": wakes, "7d": wakes * 6, "30d": wakes * 23 },
  }));
function analytics(domain: string, day: number, more: Partial<Analytics> = {}): Analytics {
  const visitors = { "24h": day, "7d": Math.round(day * 6.4), "30d": Math.round(day * 26.8) };
  return {
    enabled: true,
    hosts: [{ domain: `analytics.${domain}`, status: "active" }],
    dashboard: `analytics.example.com/${domain}`,
    live: Math.max(1, Math.round(day / 90)),
    visitors,
    pageviews: { "24h": Math.round(day * 2.7), "7d": Math.round(day * 17.9), "30d": Math.round(day * 74.2) },
    pages: pages(
      [
        ["/", 0.52, 0.964, 3],
        ["/pricing", 0.21, 0.941, 1],
        ["/docs", 0.17, 0.887, 0],
        ["/docs/getting-started", 0.12, 0.902, 0],
        ["/changelog", 0.08, 0.853, 2],
        ["/sign-in", 0.07, null, 0],
        ["/docs/deployments/rolling-back-a-release", 0.03, 0.612, 1],
        ["/about", 0.02, 0.979, 0],
      ],
      visitors,
    ),
    ...more,
  };
}
/** What Enable analytics switches on. */
export const enabledAnalytics = (record: InstanceRecord) => analytics(record.domain, 0, { live: 0, pages: [] });
const offered = (domain: string): Analytics => ({ ...analytics(domain, 0), enabled: false, hosts: [], pages: [] });

/* Queues. */
const job = (id: string, name: string, queue: string, minutesAgo: number, exception?: string): Job => ({
  id,
  name,
  queue,
  at: clock(minutesAgo),
  ...(exception && { exception }),
});
const EMPTY_QUEUE: Queue = { totals: { pending: 0, failed: 0 }, queues: [{ name: "default", length: 0 }], pending: [], failed: [] };

const RESULTS = { succeeded: "Succeeded", failed: "Failed" } as const;
const schedulesOf = (id: string): InstanceSchedule[] =>
  SCHEDULES.filter(({ owner }) => owner.type === "instance" && owner.id === id).map(({ name, calendar, lastResult }) => ({
    name,
    calendar,
    lastRun: lastResult ? RESULTS[lastResult] : "Never",
  }));

/* The application's log. */
const REQUESTS = [
  ["GET /", 38],
  ["GET /docs/getting-started", 51],
  ["POST /session", 122],
  ["GET /account", 64],
  ["GET /api/search?q=invoice", 87],
  ["GET /changelog", 29],
  ["PATCH /account/preferences", 96],
] as const;
/** The line at `index`; the page goes on counting while the log is followed. */
export function logLine(record: Pick<FleetInstance, "kind">, index: number, minutesAgo = 0) {
  const at = minutesAgo ? stamp(minutesAgo) : stamp((loaded - Date.now()) / 60_000);
  const [request, ms] = REQUESTS[index % REQUESTS.length]!;
  const place = record.kind === "production" ? "production" : "local";
  if (index % 23 === 11) return `[${at}] ${place}.WARNING: Slow query on "documents" took 1.8s`;
  if (index % 41 === 17) return `[${at}] ${place}.ERROR: The mail server did not answer within 5s, the message is sent again`;
  return `[${at}] ${place}.INFO: ${request} 200 in ${ms + (index % 5) * 7}ms`;
}
const log = (fleet: FleetInstance, count: number, ending = 0.2) =>
  Array.from({ length: count }, (_, index) => logLine(fleet, index, ending + (count - index) * 0.3));

const seedOf = (id: string) => INSTANCES.findIndex((instance) => instance.id === id) + 41;

const production = (fleet: FleetInstance): InstanceRecord => {
  const seed = seedOf(fleet.id);
  return {
    ...fleet,
    status: "Active",
    power: "Awake",
    checkout: "/srv/app/current",
    branch: "main",
    steps: 5,
    analytics: analytics(fleet.domain, 180 + (seed % 7) * 60),
    deployments: deployments(seed, 6 + (seed % 5), 60 * (seed % 9) + 47),
    schedules: schedulesOf(fleet.id),
    queue: EMPTY_QUEUE,
    log: log(fleet, 60),
  };
};
const development = (fleet: FleetInstance): InstanceRecord => ({
  ...fleet,
  status: "Active",
  power: "Awake",
  checkout: "/srv/workspace",
  branch: "main",
  steps: 3,
  deployments: [],
  schedules: schedulesOf(fleet.id),
  log: log(fleet, 24),
});
const asleep = { power: "Asleep" } as const;

/** What sets an instance apart from the others of its kind. */
const special: Readonly<Record<string, (fleet: FleetInstance) => Partial<InstanceRecord>>> = {
  // Everything there is to show, and all of it fine.
  "orbit-production": (fleet) => ({
    analytics: analytics(fleet.domain, 1_284),
    deployments: deployments(41, 31, 52, { bestEffort: ["best-effort step warm cache exited 1"] }),
    queue: {
      totals: { pending: 4, failed: 0 },
      queues: [
        { name: "default", length: 3 },
        { name: "mail", length: 1 },
      ],
      pending: [
        job("p1", "SendWeeklyDigest", "mail", 0.2),
        job("p2", "RefreshSearchIndex", "default", 0.5),
        job("p3", "ResizeUploadedImage", "default", 0.6),
        job("p4", "ResizeUploadedImage", "default", 0.7),
      ],
      failed: [],
    },
  }),
  // A deployment is under way.
  "ledger-production": (fleet) => {
    const [newest, ...rest] = deployments(42, 9, 1);
    const { seconds: _, selectedRelease: __, ...started } = newest!;
    return {
      analytics: analytics(fleet.domain, 312),
      deployments: [{ ...started, status: "Running", by: "Manual", caller: "node-2" }, ...rest],
      operation: { id: 8841, kind: "Deploy", status: "Running", by: "dev-one", caller: "node-2" },
    };
  },
  // Its figures cannot be read, and one of its tracking hosts is not reached.
  "atlas-production": (fleet) => ({
    analytics: analytics(fleet.domain, 96, {
      hosts: [
        { domain: `analytics.${fleet.domain}`, status: "active" },
        { domain: "analytics.atlas-maps.example.com", status: "failed", error: "route.not_reachable" },
      ],
      error: "Plausible did not answer within 10 seconds.",
    }),
  }),
  // Its last deployment failed, and so did three jobs.
  "harbor-production": () => ({
    deployments: deployments(45, 8, 18, {
      status: "Failed",
      seconds: 31,
      by: "Manual",
      caller: "node-3",
      failedStep: "migrate",
      errorCode: "deployment.step_failed",
      selectedRelease: hexOf(45 * 977 + 131 + 5, 40).slice(0, 12),
    }),
    operation: { id: 8836, kind: "Deploy", status: "Failed", error: "deployment.step_failed", by: "dev-two", caller: "node-3" },
    queue: {
      totals: { pending: 27, failed: 3 },
      queues: [{ name: "default", length: 27 }],
      pending: Array.from({ length: 12 }, (_, index) => job(`h${index}`, index % 3 ? "UpdateShipmentStatus" : "NotifyRecipient", "default", 1 + index * 1.4)),
      failed: [
        job("f1", "UpdateShipmentStatus", "default", 19, "The carrier answered 429 Too Many Requests"),
        job("f2", "UpdateShipmentStatus", "default", 21, "The carrier answered 429 Too Many Requests"),
        job("f3", "ImportManifest", "default", 74, "Undefined array key \"weight\" in ManifestRow on line 88"),
      ],
    },
  }),
  // Nobody visits, so it sleeps until someone does.
  "kite-production": (fleet) => ({ ...asleep, analytics: analytics(fleet.domain, 14, { live: 0 }), log: log(fleet, 60, 210) }),
  // Analytics can be switched on.
  "quill-production": (fleet) => ({ analytics: offered(fleet.domain) }),
  // Just made: nothing has run yet.
  "compass-production": () => ({
    status: "Creating",
    power: undefined,
    steps: 0,
    analytics: undefined,
    deployments: [],
    operation: { id: 8843, kind: "Operation", status: "Running", by: "dev-one", caller: "node-2" },
    queue: undefined,
    log: [],
  }),
  // The default of its project: it follows `main`, and the others are copies of it.
  "orbit-dev": (fleet) => ({
    analytics: analytics(fleet.domain, 9, { live: 1 }),
    deployments: deployments(50, 5, 84),
    queue: EMPTY_QUEUE,
  }),
  "ledger-dev": (fleet) => ({ ...asleep, deployments: deployments(51, 4, 1310), log: log(fleet, 24, 1290) }),
  "atlas-dev": (fleet) => ({ ...asleep, log: log(fleet, 24, 4400) }),
  "lumen-dev": () => ({ deployments: deployments(53, 3, 340) }),
  "harbor-dev": () => ({
    status: "Failed",
    power: "Awake",
    operation: { id: 8829, kind: "Operation", status: "Failed", error: "instance.setup_step_failed", by: "dev-two", caller: "node-3" },
    log: [],
  }),
  "relay-dev": (fleet) => ({ ...asleep, log: log(fleet, 24, 4400) }),
  "quill-dev": (fleet) => ({ ...asleep, log: log(fleet, 24, 640) }),
  // Copies of a default for a feature, each on its own branch.
  "orbit-instance-filters": () => ({ branch: "feature/instance-filters" }),
  "ledger-invoice-export": (fleet) => ({ ...asleep, branch: "feature/invoice-export", log: log(fleet, 24, 190) }),
  // A task's: the name and the branch Orbit generates.
  "task-482": (fleet) => ({ branch: fleet.name, log: log(fleet, 40) }),
  "task-489": (fleet) => ({
    ...asleep,
    branch: fleet.name,
    operation: { id: 8838, kind: "Operation", status: "Failed", error: "instance.host_unavailable", by: "orbit-agent", caller: "node-1" },
    log: log(fleet, 24, 75),
  }),
};

/** Projects reads their `status` and `schedules`. */
export const RECORDS: readonly InstanceRecord[] = INSTANCES.map((fleet) => ({
  ...(fleet.kind === "production" ? production(fleet) : development(fleet)),
  ...special[fleet.id]?.(fleet),
}));

/** The instances as the state of the fleet has them: nothing failed in a calm one, and a new one has its first. */
export function recordsIn(records: readonly InstanceRecord[], { calm = false, fresh = false }: Scene): readonly InstanceRecord[] {
  const shown = fresh ? records.filter(({ id }) => id === "orbit-production") : records;
  if (!calm) return shown;
  return shown.map(({ operation, ...record }) => ({
    ...record,
    status: record.status === "Failed" ? "Active" : record.status,
    deployments: record.deployments.map(({ failedStep: _, errorCode: __, ...deployment }) => ({ ...deployment, status: deployment.status === "Failed" ? "Succeeded" : deployment.status })),
    ...(operation && operation.status !== "Failed" && { operation }),
  }));
}
