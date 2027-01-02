// The processes of the shared fleet: what runs on a node, for an instance or for the node itself. Invented.
import type { Scene } from "../recording/history";
import { healthState } from "../shared/health";
import { INSTANCES, instancesIn, MORE_INSTANCES, MORE_NODES, nodeById, type FleetInstance } from "../shared/fleet";
import { ownerName, ownerNode, type Owner } from "./workload";

export interface Process {
  readonly id: string;
  readonly name: string;
  readonly owner: Owner;
  readonly runtime: "systemd" | "docker";
  readonly command: string;
  readonly directory: string;
  readonly restart: string;
  readonly desired: "running" | "stopped";
  /** As the node reports it. Left out when it could not be read. */
  readonly status?: string | undefined;
  /** A share of one core. */
  readonly cpu?: number | undefined;
  readonly memory?: number | undefined;
  readonly failedStep?: string | undefined;
  readonly errorCode?: string | undefined;
}

const COMMANDS: Readonly<Record<string, string>> = {
  horizon: "/usr/bin/php artisan horizon",
  queue: "/usr/bin/php artisan queue:work --sleep=1 --tries=3",
  reverb: "/usr/bin/php artisan reverb:start --host=127.0.0.1",
  vite: "npm run dev -- --host 127.0.0.1",
};
type Reading = readonly [name: string, cpu: number, megabytes: number];
/** What each instance runs, with its share of a core and its memory. */
const OF_INSTANCE: Readonly<Record<string, readonly Reading[]>> = {
  "orbit-production": [["horizon", 0.24, 512], ["reverb", 0.06, 196]],
  "ledger-production": [["horizon", 0.11, 388]],
  "atlas-production": [["queue", 0.03, 142]],
  "lumen-production": [["horizon", 0.41, 1240], ["reverb", 0.09, 236]],
  "harbor-production": [["queue", 0, 0]],
  "relay-production": [["queue", 0.18, 304], ["reverb", 0.05, 188]],
  "quill-production": [["queue", 0.02, 128]],
  "kite-production": [["queue", 0.01, 118]],
  "orbit-dev": [["horizon", 0.04, 296], ["vite", 0.12, 418]],
  "ledger-dev": [["queue", 0, 0], ["vite", 0.07, 362]],
  "atlas-dev": [["vite", 0, 0]],
  "lumen-dev": [["reverb", 0.02, 164], ["vite", 0.09, 404]],
  "harbor-dev": [["vite", 0, 0]],
  "relay-dev": [["queue", 0, 0], ["vite", 0, 0]],
  "quill-dev": [["vite", 0, 0]],
  "orbit-instance-filters": [["vite", 0.06, 352]],
  "ledger-invoice-export": [["vite", 0, 0]],
  "task-482": [["vite", 0.14, 436]],
  "task-489": [["vite", 0, 0]],
};
/** These sleep, so nothing in them can be read. The Instances page has them asleep too. */
const ASLEEP = new Set(["kite-production", "atlas-dev", "relay-dev", "quill-dev", "ledger-invoice-export", "task-489"]);
/** What is not simply running as it should. */
const EXCEPTIONS: Readonly<Record<string, Partial<Process>>> = {
  "harbor-production-queue": { status: "inactive", cpu: undefined, memory: undefined },
  "ledger-dev-queue": {
    status: "failed",
    cpu: undefined,
    memory: undefined,
    failedStep: "start",
    errorCode: "process.exited",
  },
  "lumen-dev-reverb": { desired: "stopped" },
  "harbor-dev-vite": { desired: "stopped", status: "inactive", cpu: undefined, memory: undefined },
};

/** Since how many hours one that should run does not, and one that was stopped on purpose. */
export const STOPPED: Readonly<Record<string, number>> = { "harbor-production-queue": 1, "ledger-dev-queue": 5, "harbor-dev-vite": 6 };

const megabytes = (count: number) => count * 1024 ** 2;

const ofInstance = (instance: FleetInstance, readings: readonly Reading[]) =>
  readings.map(([name, cpu, memory]): Process => {
    const read = nodeById(instance.nodeId)!.online && !ASLEEP.has(instance.id);
    return {
      id: `${instance.id}-${name}`,
      name,
      owner: { type: "instance", id: instance.id },
      runtime: "systemd",
      command: COMMANDS[name]!,
      directory: `/srv/${instance.projectId}/${instance.name}`,
      restart: "on-failure",
      desired: "running",
      status: read ? "active" : undefined,
      cpu: read ? cpu : undefined,
      memory: read ? megabytes(memory) : undefined,
      ...EXCEPTIONS[`${instance.id}-${name}`],
    };
  });
const ofInstances = INSTANCES.flatMap((instance) => ofInstance(instance, OF_INSTANCE[instance.id] ?? []));
const ofNode = (node: string, name: string, image: string, cpu: number, memory: number): Process => ({
  id: `${node}-${name}`,
  name,
  owner: { type: "node", id: node },
  runtime: "docker",
  command: image,
  directory: `/var/lib/orbit/${name}`,
  restart: "always",
  desired: "running",
  status: "running",
  cpu,
  memory: megabytes(memory),
});

export const PROCESSES: readonly Process[] = [
  ofNode("node-1", "caddy", "caddy:2 caddy run --config /etc/caddy/Caddyfile", 0.03, 84),
  ofNode("node-1", "postgres", "postgres:17 postgres", 0.32, 2360),
  ofNode("node-1", "valkey", "valkey/valkey:8 valkey-server --save 60 1", 0.04, 212),
  ofNode("node-3", "valkey", "valkey/valkey:8 valkey-server", 0.01, 64),
  ...ofInstances,
];

/** What a larger fleet runs more. */
const MORE: readonly Process[] = [
  ...MORE_NODES.filter(({ roles }) => roles.includes("app-prod")).map(({ id }, index) => ofNode(id, "caddy", "caddy:2 caddy run --config /etc/caddy/Caddyfile", 0.02 + index / 100, 72 + index * 9)),
  ofNode("node-7", "postgres", "postgres:17 postgres", 0.26, 1980),
  ofNode("node-7", "valkey", "valkey/valkey:8 valkey-server --save 60 1", 0.03, 180),
];
const MORE_OF_INSTANCES = MORE_INSTANCES.flatMap((instance, index) => {
  const more = (index * 7) % 11;
  return ofInstance(instance, instance.kind === "production" ? [["horizon", 0.03 + more / 90, 260 + more * 31], ["queue", 0.01 + more / 300, 120 + more * 6], ["reverb", 0.01 + more / 250, 150 + more * 8]] : [["queue", 0.01, 110 + more * 4], ["vite", 0.02 + more / 160, 330 + more * 12]]);
});
/** The processes as the state of the fleet has them: a new one has those of its first machine and instance, in a calm one
 *  all run that should, and a large one has more. */
export function processesIn(processes: readonly Process[], scene: Scene): readonly Process[] {
  const instances = new Set(instancesIn(scene).map(({ id }) => id));
  const shown = [...processes, ...(scene.large ? MORE : []), ...(scene.real ? MORE_OF_INSTANCES : [])].filter(({ owner }) => (owner.type === "instance" ? instances.has(owner.id) : !scene.fresh || owner.id === "node-1"));
  if (!scene.calm) return shown;
  return shown.map((process) => {
    if (!isProblem(process)) return process;
    const like = PROCESSES.find((other) => other.name === process.name && other.cpu)!;
    const { failedStep: _, errorCode: __, ...rest } = process;
    return { ...rest, desired: "running", status: "active", cpu: process.cpu ?? like.cpu, memory: process.memory ?? like.memory };
  });
}

/** What a process's state means. Only one that was read can be down. */
export type Health = "healthy" | "not observed" | "failed" | "stopped" | "unexpected";
export const isRunning = ({ status }: Process) => status === "active" || status === "running";
export function healthOf(process: Process): Health {
  if (process.status === "failed") return "failed";
  if (!process.status) return "not observed";
  if (process.desired === "running") return isRunning(process) ? "healthy" : "stopped";
  return isRunning(process) ? "unexpected" : "healthy";
}
export const isProblem = (process: Process) => ["failed", "stopped", "unexpected"].includes(healthOf(process));
/** Its state in words and colour. What runs against its wish says what was wished. */
export function processState(process: Process) {
  const word = process.status ?? "not observed";
  const words = word[0]!.toUpperCase() + word.slice(1);
  const health = healthOf(process);
  if (health === "stopped") return { words: `${words}, wanted running`, state: healthState("broken") };
  if (health === "unexpected") return { words: `${words}, wanted stopped`, state: healthState("look") };
  if (health === "failed") return { words, state: healthState("broken") };
  // Where its instance sleeps, on purpose, there is nothing to observe
  if (health === "not observed" && !ASLEEP.has(process.owner.id)) return { words, state: healthState("look") };
  return { words, state: undefined };
}
/** Why nothing can be done with a process now, if so. */
export function awayReason({ owner }: Process) {
  if (!ownerNode(owner).online) return `${ownerNode(owner).name} is offline.`;
  return ASLEEP.has(owner.id) ? `${ownerName(owner)} is asleep.` : undefined;
}

/** What each program writes: its start, then what it goes on with. */
const LOGS: Readonly<Record<string, { readonly start: readonly string[]; readonly next: readonly string[] }>> = {
  horizon: {
    start: ["Horizon started successfully.", "Supervisor default: 4 processes on queues default, mail"],
    next: [
      "App\\Jobs\\SyncRecords ................. RUNNING",
      "App\\Jobs\\SyncRecords ............ 184.21ms DONE",
      "App\\Jobs\\SendDigest .................. RUNNING",
      "App\\Jobs\\SendDigest ............. 92.40ms DONE",
      "App\\Jobs\\RefreshIndex ................ RUNNING",
      "warning: queue default waited 6s, longer than 5s",
      "App\\Jobs\\RefreshIndex .............. 1.38s DONE",
    ],
  },
  queue: {
    start: ["INFO  Processing jobs from the [default] queue."],
    next: [
      "App\\Jobs\\DeliverWebhook .............. RUNNING",
      "App\\Jobs\\DeliverWebhook ......... 48.07ms DONE",
      "App\\Jobs\\PruneUploads ................ RUNNING",
      "App\\Jobs\\PruneUploads .......... 210.66ms DONE",
    ],
  },
  reverb: {
    start: ["INFO  Starting server on 127.0.0.1:8080."],
    next: ["Connection established .... 214.7730", "Message received .......... 214.7730", "Connection pruned ......... 198.1204"],
  },
  vite: {
    start: ["VITE v8.3.8  ready in 412 ms", "Local:   http://127.0.0.1:5173/"],
    next: [
      "[vite] hmr update /resources/js/app.ts",
      "[vite] hmr update /resources/css/app.css",
      "[vite] page reload resources/views/layout.blade.php",
    ],
  },
  caddy: {
    start: ["INFO using config from file", "INFO serving initial configuration"],
    next: ["INFO handled request GET / 200 in 12ms", "INFO handled request GET /up 200 in 3ms", "INFO handled request POST /events 202 in 21ms"],
  },
  postgres: {
    start: ["LOG:  database system is ready to accept connections"],
    next: ["LOG:  checkpoint starting: time", "LOG:  checkpoint complete: wrote 412 buffers (2.5%)", "LOG:  automatic vacuum of table \"ledger.public.entries\""],
  },
  valkey: {
    start: ["* Server initialized", "* Ready to accept connections tcp"],
    next: ["* 100 changes in 300 seconds. Saving...", "* Background saving started by pid 218", "* Background saving terminated with success"],
  },
};
export const logOf = ({ name }: Process) => LOGS[name]!;
/** What a process wrote last when it went down. */
export const LAST_WORDS: Readonly<Record<string, readonly string[]>> = {
  "harbor-production-queue": ["Received SIGTERM, finishing the current job.", "Stopped after 4182 jobs."],
  "ledger-dev-queue": [
    "SQLSTATE[HY000] [2002] Connection refused",
    "error: Main process exited, code=exited, status=1/FAILURE",
    "error: Failed with result 'exit-code'. Start request repeated too quickly.",
  ],
};
