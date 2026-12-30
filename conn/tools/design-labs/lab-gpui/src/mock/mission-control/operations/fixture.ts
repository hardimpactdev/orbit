// The operations of the shared fleet: the orders Hub gave its nodes, with their steps and output. Invented.
import type { Scene } from "../recording/history";
import { instanceById, instanceName, nodeById } from "../shared/fleet";
import { PROCESSES } from "../processes/fixture";
import { before, clock } from "../processes/workload";
import { SCHEDULES } from "../schedules/fixture";

export type OperationStatus = "queued" | "running" | "succeeded" | "failed" | "interrupted" | "cancelled";
export type StepStatus = OperationStatus | "pending" | "skipped";

export interface Step {
  readonly name: string;
  readonly status: StepStatus;
  readonly started?: number | undefined;
  readonly finished?: number | undefined;
  readonly output?: readonly string[] | undefined;
  readonly stderr?: readonly string[] | undefined;
  readonly errorCode?: string | undefined;
  readonly error?: string | undefined;
}

export interface Target {
  readonly type: "instance" | "node" | "process" | "schedule" | "task" | "route";
  readonly id: string;
}

export interface Operation {
  readonly id: number;
  readonly kind: string;
  readonly target: Target;
  readonly status: OperationStatus;
  readonly cancelRequested?: boolean;
  readonly currentStep?: string | undefined;
  readonly failedStep?: string | undefined;
  readonly errorCode?: string | undefined;
  readonly error?: string | undefined;
  readonly triggeredBy: string;
  /** The node the order came from. */
  readonly caller?: string | undefined;
  readonly sequence: number;
  readonly created: number;
  readonly started?: number | undefined;
  readonly finished?: number | undefined;
  readonly input?: Readonly<Record<string, string>> | undefined;
  readonly result?: Readonly<Record<string, string>> | undefined;
  readonly steps: readonly Step[];
}

type StepPlan = readonly [name: string, share: number, ...output: string[]];
/** What an order of each kind does, with each step's share of the time. */
const PLANS: Readonly<Record<string, readonly StepPlan[]>> = {
  "instance.deploy": [
    ["checkout", 1, "HEAD is now at 4c1f09a"],
    ["install", 4, "Installing dependencies from lock file", "118 packages installed"],
    ["build", 6, "vite v8.3.8 building for production...", "412 modules transformed.", "built in 21.40s"],
    ["migrate", 2, "INFO  Running migrations.", "2026_12_28_101500_add_receipts_table ... 38ms DONE"],
    ["activate", 1, "current -> releases/20261229"],
    ["restart processes", 2, "horizon restarted"],
    ["health", 1, "GET /up 200 in 41ms"],
  ],
  "instance.rollback": [
    ["find release", 1, "releases/20261228"],
    ["activate", 1, "current -> releases/20261228"],
    ["restart processes", 3, "queue restarted"],
    ["health", 1, "GET /up 200 in 38ms"],
  ],
  "instance.create": [
    ["copy seed", 6, "Copied 3.1 GiB in 9s"],
    ["write environment", 1],
    ["start processes", 2, "vite started"],
    ["publish route", 1, "Route is active"],
  ],
  "instance.setup": [
    ["install", 3, "118 packages installed"],
    ["seed database", 2, "INFO  Seeding database."],
    ["start processes", 1],
  ],
  "instance.wake": [
    ["start container", 3, "Container resumed"],
    ["start processes", 2],
    ["health", 1, "GET /up 200 in 64ms"],
  ],
  "instance.sleep": [
    ["stop processes", 2],
    ["stop container", 3, "Container frozen"],
  ],
  "node.converge": [
    ["read state", 1, "14 resources, 2 differ"],
    ["packages", 5, "0 to install, 6 to upgrade"],
    ["services", 3, "caddy reloaded"],
    ["firewall", 1, "9 rules, no change"],
    ["exporters", 1, "node-exporter is running"],
  ],
  "tasks.check": [
    ["prepare workspace", 1, "Workspace is at 81be220"],
    ["run checks", 9, "9 checks started", "9 of 9 passed"],
    ["report results", 1],
  ],
  "schedule.run": [["run command", 1, "Starting backup...", "Dumped database orbit (212 MB)", "Backup completed!"]],
  "process.restart": [
    ["stop unit", 2],
    ["start unit", 1, "Active: active (running)"],
  ],
  "tasks.copy_turn": [],
};

const RELEASE = { release: "20261229143102", commit: "4c1f09a7be21" };

function operation(
  id: number,
  kind: string,
  target: Target,
  status: OperationStatus,
  /** Seconds before the page loaded. */
  created: number,
  /** Seconds it took, or has taken when it still runs. */
  took: number,
  triggeredBy: string,
  caller: string | undefined,
  {
    at = PLANS[kind]!.length,
    output,
    stderr,
    ...rest
  }: Partial<Operation> & { /** The step it is at, or ended at. */ at?: number; output?: readonly string[]; stderr?: readonly string[] } = {},
): Operation {
  const plan = PLANS[kind]!;
  const start = status === "queued" ? undefined : before(created - 1);
  const ended = status !== "queued" && status !== "running";
  const finish = start !== undefined && ended ? start + took * 1000 : undefined;
  // All of the time went into the steps that ran
  const ran = plan.slice(0, Math.min(at + 1, plan.length)).reduce((sum, [, share]) => sum + share, 0);
  let time = start ?? 0;
  const steps = plan.map(([name, share, ...words], index): Step => {
    if (start === undefined || index > at) return { name, status: ended ? "skipped" : "pending" };
    const started = time;
    time += (took * 1000 * share) / ran;
    if (index < at) return { name, status: "succeeded", started, finished: time, output: words };
    return {
      name,
      status,
      started,
      finished: finish && time,
      output: output ?? words.slice(0, 1),
      stderr,
      errorCode: rest.errorCode,
      error: rest.error,
    };
  });
  const current = plan[at]?.[0];
  return {
    id,
    kind,
    target,
    status,
    triggeredBy,
    caller,
    sequence: Math.min(at, plan.length) * 2 + (ended ? 2 : 1),
    created: before(created),
    started: start,
    finished: finish,
    steps,
    ...(status === "running" && { currentStep: current }),
    ...((status === "failed" || status === "interrupted") && { failedStep: current }),
    ...rest,
  };
}
const on = (type: Target["type"], id: string): Target => ({ type, id });
const MINUTE = 60;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;

/** Newest first. The pages of the instances lead to some of these by number. */
export const OPERATIONS: readonly Operation[] = [
  operation(8844, "instance.deploy", on("instance", "atlas-production"), "queued", 38, 0, "dev-one", "node-2", {
    input: { branch: "main", commit: "9d20c4e8f1b6" },
  }),
  operation(8843, "instance.create", on("instance", "compass-production"), "running", 52, 52, "dev-one", "node-2", {
    at: 0,
    output: ["Reading the project's repository"],
    input: { project: "compass", branch: "main", placement: "node-1" },
  }),
  operation(8842, "tasks.copy_turn", on("task", "482"), "succeeded", 70, 2, "orbit-agent", "node-1"),
  operation(8841, "instance.deploy", on("instance", "ledger-production"), "running", 96, 96, "dev-one", "node-2", {
    at: 2,
    output: ["vite v8.3.8 building for production...", "transforming..."],
    input: { branch: "main", commit: "4c1f09a7be21" },
  }),
  operation(8840, "node.converge", on("node", "node-3"), "running", 4 * MINUTE + 12, 4 * MINUTE + 12, "orbit-hub", undefined, {
    at: 1,
    output: ["0 to install, 6 to upgrade", "Unpacking openssl (3.5.4)..."],
    input: { role: "app-dev", reason: "release" },
  }),
  operation(8839, "process.restart", on("process", "orbit-production-horizon"), "succeeded", 12 * MINUTE, 4, "dev-one", "node-2"),
  operation(8838, "instance.wake", on("instance", "task-489"), "failed", 14 * MINUTE, 31, "orbit-agent", "node-1", {
    at: 0,
    output: [],
    errorCode: "instance.host_unavailable",
    error: "The node has no memory left for this instance.",
  }),
  operation(8837, "tasks.copy_turn", on("task", "489"), "succeeded", 16 * MINUTE, 3, "orbit-agent", "node-2"),
  operation(8836, "instance.deploy", on("instance", "harbor-production"), "failed", 18 * MINUTE, 58, "dev-two", "node-3", {
    at: 3,
    output: ["INFO  Running migrations.", "2026_12_29_090000_add_unique_slug ... 214ms FAIL"],
    stderr: ["SQLSTATE[23505]: Unique violation: 7 duplicate key value", "Key (slug)=(north-pier) is duplicated."],
    errorCode: "deployment.step_failed",
    error: "php artisan migrate --force exited 1",
    input: { branch: "main", commit: "b7e3310c52da" },
  }),
  operation(8835, "tasks.check", on("task", "482"), "succeeded", 51 * MINUTE, 312, "orbit-agent", "node-1", {
    result: { passed: "9", failed: "0" },
  }),
  operation(8834, "instance.wake", on("instance", "lumen-dev"), "succeeded", 78 * MINUTE, 6, "dev-two", "node-3"),
  operation(8833, "tasks.copy_turn", on("task", "489"), "succeeded", 100 * MINUTE, 3, "orbit-agent", "node-2"),
  operation(8832, "instance.create", on("instance", "task-489"), "succeeded", 2 * HOUR, 19, "orbit-agent", "node-1", {
    input: { project: "orbit", branch: "tasks/489", placement: "node-2" },
    result: { domain: "task-489.orbit.example.test" },
  }),
  operation(8831, "instance.deploy", on("instance", "lumen-production"), "cancelled", 3 * HOUR, 23, "dev-two", "node-3", {
    at: 2,
    cancelRequested: true,
    input: { branch: "main", commit: "18fa77d0c93b" },
  }),
  operation(8830, "instance.sleep", on("instance", "quill-dev"), "succeeded", 5 * HOUR, 3, "orbit-hub", undefined),
  operation(8829, "instance.setup", on("instance", "harbor-dev"), "failed", 6 * HOUR, 44, "dev-two", "node-3", {
    at: 1,
    stderr: ["Class \"HarborSeeder\" does not exist"],
    errorCode: "instance.setup_step_failed",
    error: "php artisan db:seed exited 1",
  }),
  operation(8828, "schedule.run", on("schedule", "orbit-production-backup"), "succeeded", 11 * HOUR + 32 * MINUTE, 34, "orbit-hub", undefined),
  operation(8827, "node.converge", on("node", "node-4"), "failed", 17 * HOUR, 61, "orbit-hub", undefined, {
    at: 0,
    output: [],
    errorCode: "node.offline",
    error: "The node did not answer within 60 seconds.",
    input: { role: "app-dev", reason: "release" },
  }),
  operation(8826, "instance.rollback", on("instance", "harbor-production"), "succeeded", 18 * HOUR, 14, "dev-one", "node-2", {
    input: { release: "20261228" },
    result: { release: "20261228", commit: "6ad0f1e922c7" },
  }),
  operation(8825, "instance.deploy", on("instance", "harbor-production"), "succeeded", 18 * HOUR + 9 * MINUTE, 71, "dev-one", "node-2", {
    input: { branch: "main", commit: "e2b81f40a6d9" },
    result: RELEASE,
  }),
  operation(8824, "tasks.check", on("task", "476"), "interrupted", 21 * HOUR, 140, "orbit-agent", "node-1", {
    at: 1,
    errorCode: "operation.interrupted",
    error: "The node restarted while the checks ran.",
  }),
  operation(8823, "node.converge", on("node", "node-1"), "succeeded", 23 * HOUR, 96, "orbit-hub", undefined, {
    input: { role: "hub", reason: "release" },
    result: { changed: "2", unchanged: "12" },
  }),
  operation(8822, "instance.deploy", on("instance", "ledger-production"), "succeeded", 26 * HOUR, 83, "dev-two", "Removed Node (7)", {
    input: { branch: "main", commit: "0c44be7a913f" },
    result: RELEASE,
  }),
  operation(8821, "instance.create", on("instance", "ledger-invoice-export"), "succeeded", DAY + 5 * HOUR, 22, "dev-one", "node-2", {
    input: { project: "ledger", branch: "invoice-export", placement: "node-2" },
    result: { domain: "invoice-export.ledger.example.test" },
  }),
  operation(8820, "instance.deploy", on("instance", "orbit-production"), "succeeded", 2 * DAY + HOUR, 94, "dev-one", "node-2", {
    input: { branch: "main", commit: "77d1c0b5e8f2" },
    result: RELEASE,
  }),
  operation(8819, "node.converge", on("node", "node-2"), "succeeded", 2 * DAY + 3 * HOUR, 71, "orbit-hub", undefined),
];

/** What the inspector opens: one operation in every state. */
export const EXAMPLES: Readonly<Record<string, string>> = {
  queued: "8844",
  running: "8841",
  failed: "8836",
  "node offline": "8827",
  interrupted: "8824",
  cancelled: "8831",
  succeeded: "8825",
  "no steps": "8842",
  gone: "8100",
};

export const isActive = ({ status }: Pick<Operation, "status">) => status === "queued" || status === "running";
export const isFailed = ({ status }: Pick<Operation, "status">) => status === "failed" || status === "interrupted";
/** An agent's turn in a task: work of the task, not of the fleet. */
export const isTurn = ({ kind }: Operation) => kind === "tasks.copy_turn";
export const titleOf = ({ kind }: Operation) =>
  kind === "instance.deploy" ? "Deploy" : kind === "instance.rollback" ? "Rollback" : "Operation";

/** A target in words: `relay/production`, `node-3`, `task 482`. */
export function targetName({ type, id }: Target) {
  if (type === "instance") return instanceName(instanceById(id)!);
  if (type === "node") return nodeById(id)!.name;
  if (type === "process") return PROCESSES.find((process) => process.id === id)?.name ?? `process ${id}`;
  if (type === "schedule") return SCHEDULES.find((schedule) => schedule.id === id)?.name ?? `schedule ${id}`;
  return `${type} ${id}`;
}
/** The page of a target, for those that have one. */
export const targetView = ({ type }: Target) =>
  ({ instance: "instances", node: "nodes", process: "processes", schedule: "schedules" } as Record<string, string>)[type];

/** What happened, line by line: each step with what it wrote, then how it ended. */
export function logOf(operation: Operation) {
  const at = (time: number | undefined) => clock(time ?? operation.created);
  const lines = [`${at(operation.started)} Operation #${operation.id} (${operation.kind}), ${operation.status}`];
  for (const step of operation.steps) {
    if (step.status === "pending" || step.status === "skipped") continue;
    lines.push(`${at(step.started)} [${step.status}] ${step.name}`);
    for (const line of step.output ?? []) lines.push(`           ${line}`);
    for (const line of step.stderr ?? []) lines.push(`           stderr: ${line}`);
    if (step.error) lines.push(`${at(step.finished)} error: [${step.errorCode}] ${step.error}`);
  }
  if (operation.finished) lines.push(`${at(operation.finished)} Finished: ${operation.status}`);
  return lines;
}
/** What the step that runs goes on with. */
export const NEXT: Readonly<Record<string, readonly string[]>> = {
  "instance.deploy": ["resources/js/pages/deliveries.tsx", "resources/js/pages/endpoints.tsx", "resources/js/components/chart.tsx", "rendering chunks..."],
  "instance.create": ["Counting objects: 4182, done.", "Receiving objects: 48%", "Receiving objects: 91%", "Resolving deltas: 100%, done."],
  "node.converge": ["Setting up openssl (3.5.4)...", "Unpacking curl (8.17.0)...", "Setting up curl (8.17.0)...", "Processing triggers for systemd..."],
};

/** The operations as the state of the fleet has them: none failed in a calm one, and a new one has those since then. */
export const operationsIn = (operations: readonly Operation[], { calm = false, fresh = false }: Scene): readonly Operation[] =>
  operations.filter((operation) => !(calm && isFailed(operation)) && !(fresh && before(2 * 3600) > operation.created));
