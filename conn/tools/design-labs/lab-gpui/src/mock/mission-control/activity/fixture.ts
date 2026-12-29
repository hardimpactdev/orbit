// The Activity page's invented records: every command that reached the Hub. The ones that became an operation are
// those of the Operations page; the others are answered at once.
import { OPERATIONS, type Operation } from "../operations/fixture";
import { before, now } from "../processes/workload";
import { INSTANCES, NODES } from "../shared/fleet";

export type ActivityStatus = "running" | "succeeded" | "failed";
export interface Activity {
  readonly id: number;
  readonly command: string;
  readonly status: ActivityStatus;
  readonly at: number;
  readonly duration?: number | undefined;
  /** Nodes. One that has left the fleet is its number, and what the Hub does by itself has none. */
  readonly caller?: string | undefined;
  readonly target?: string | undefined;
  readonly address?: string | undefined;
  readonly error?: string | undefined;
  readonly message?: string | undefined;
  readonly operation?: number | undefined;
  readonly exitCode?: number | undefined;
  readonly subject?: string | undefined;
  readonly request: string;
  readonly properties: Readonly<Record<string, unknown>>;
}
type Entry = Omit<Activity, "id" | "request" | "address">;

interface Kind {
  readonly command: string;
  readonly method: string;
  readonly path: (instance: string, number: number) => string;
  /** How long it takes, in milliseconds. */
  readonly takes: number;
  readonly subject?: string;
  readonly fails?: { readonly error: string; readonly message: string; readonly exitCode?: number; readonly duration?: number };
  readonly properties?: (instance: string, number: number) => Readonly<Record<string, unknown>>;
}
const KINDS: readonly Kind[] = [
  { command: "task:claim", method: "POST", path: () => "/api/v1/tasks/claim", takes: 180, properties: (_, number) => ({ payload: { lane: "To do", limit: 1 + (number % 2) } }) },
  {
    command: "instance:exec",
    method: "POST",
    path: (instance) => `/api/v1/instances/${instance}/exec`,
    takes: 5_400,
    subject: "instance",
    fails: { error: "instance.exec_failed", message: "The command ended with exit code 2.", exitCode: 2 },
    properties: () => ({ payload: { command: ["php", "artisan", "about"], timeout: 60, tty: false } }),
  },
  { command: "instance:logs", method: "GET", path: (instance) => `/api/v1/instances/${instance}/logs`, takes: 210, subject: "instance", properties: () => ({ query: { lines: 200, since: null } }) },
  {
    command: "route:apply",
    method: "PUT",
    path: (instance) => `/api/v1/routes/${instance}`,
    takes: 640,
    subject: "route",
    fails: { error: "route.domain_taken", message: "Another route of this fleet already answers at this domain." },
    properties: () => ({ payload: { publication: "private", upstream: null, tls: true } }),
  },
  { command: "task:report", method: "POST", path: (_, number) => `/api/v1/tasks/${470 + (number % 24)}/report`, takes: 240 },
  {
    command: "database:query",
    method: "POST",
    path: (instance) => `/api/v1/databases/${instance}/query`,
    takes: 95,
    subject: "database",
    fails: { error: "database.query_timeout", message: "The query was stopped after 10 seconds.", duration: 10_000 },
    properties: (_, number) => ({ payload: { read_only: true, rows: 100 }, result: { rows: number % 90 } }),
  },
  { command: "env:set", method: "PATCH", path: (instance) => `/api/v1/instances/${instance}/env`, takes: 320, subject: "instance", properties: () => ({ payload: { keys: ["CACHE_STORE", "LOG_LEVEL"], restart: true } }) },
  { command: "firewall:allow", method: "POST", path: () => "/api/v1/firewall/rules", takes: 860, properties: () => ({ payload: { port: "9100", protocol: "tcp", source: "192.0.2.11" } }) },
];

const hex = (seed: number, length: number) => {
  let value = seed;
  let text = "";
  while (text.length < length) {
    value = (value * 1_103_515_245 + 12_345) % 2_147_483_648;
    text += value.toString(16).padStart(8, "0").slice(0, 4);
  }
  return text.slice(0, length);
};
const CALLERS = ["node-2", "node-3", "node-1", "node-2", "node-3", "node-2", "node-4"];

function answered(seed: number, at: number, outcome: ActivityStatus): Entry {
  const failed = outcome === "failed";
  const kinds = failed ? KINDS.filter((kind) => kind.fails) : KINDS;
  const kind = kinds[(seed * 5) % kinds.length]!;
  const instance = INSTANCES[(seed * 7) % INSTANCES.length]!;
  // What stands on a node that is away is not asked for
  const target = instance.nodeId === "node-4" ? "node-3" : instance.nodeId;
  return {
    command: kind.command,
    status: outcome,
    at,
    duration: outcome === "running" ? undefined : Math.round(kind.takes * (0.6 + (seed % 11) / 12)),
    caller: CALLERS[(seed * 3) % CALLERS.length]!,
    target: kind.command.startsWith("task") ? undefined : target,
    ...(failed && kind.fails),
    exitCode: failed ? kind.fails?.exitCode : kind.command === "instance:exec" && outcome === "succeeded" ? 0 : undefined,
    subject: kind.subject && `${kind.subject} ${instance.id}`,
    properties: { method: kind.method, path: kind.path(instance.id, seed), ...kind.properties?.(instance.id, seed) },
  };
}

const nodeOf = ({ type, id }: Operation["target"]) => (type === "node" ? id : INSTANCES.find((instance) => id.startsWith(instance.id))?.nodeId);
/** An operation as the command that asked for it. */
function asked(operation: Operation): Entry {
  const { target, status } = operation;
  const active = status === "queued" || status === "running";
  const failed = !active && status !== "succeeded";
  const [family, action] = operation.kind.split(".") as [string, string];
  return {
    command: `${family}:${action.replaceAll("_", "-")}`,
    status: active ? "running" : failed ? "failed" : "succeeded",
    at: operation.created,
    duration: operation.finished && operation.finished - operation.created,
    caller: operation.caller?.replace(/^Removed Node \((\d+)\)$/, "#$1"),
    target: nodeOf(target),
    error: operation.errorCode ?? (status === "cancelled" ? "operation.cancelled" : undefined),
    message: operation.error ?? (status === "cancelled" ? "The operation was cancelled before it had finished." : undefined),
    operation: operation.id,
    exitCode: active ? undefined : failed ? 1 : 0,
    subject: `${target.type} ${target.id}`,
    properties: {
      method: "POST",
      path: `/api/v1/${family.replace(/s?$/, "s")}/${target.id}/${action}`,
      ...(operation.input && { payload: operation.input }),
      ...(operation.result && { result: operation.result }),
    },
  };
}

const NEWEST_ID = 48_231;
const OTHERS = 112;
/** The ones that did not end well, by how far back they are. */
const FAILED = new Set([13, 41, 77]);
const complete = (entry: Entry, id: number): Activity => {
  const node = NODES.findIndex(({ id: name }) => name === entry.caller);
  return { ...entry, id, address: node < 0 ? undefined : `192.0.2.${11 + node}`, request: `req_${hex(id * 17, 24)}` };
};

/** Everything the Hub kept, the newest first. */
export const ACTIVITIES: readonly Activity[] = [
  ...OPERATIONS.map(asked),
  // Busy at first, then as far apart as in a night
  ...Array.from({ length: OTHERS }, (_, back) =>
    answered(back, before(9 + back * 83 + ((back * 29) % 53) + Math.max(0, back - 50) * 2400), back === 0 ? "running" : FAILED.has(back) ? "failed" : "succeeded"),
  ),
]
  .sort((a, b) => b.at - a.at)
  .map((entry, back) => complete(entry, NEWEST_ID - back));
export const COMMANDS = [...new Set(ACTIVITIES.map((row) => row.command))].sort();
/** What comes in while someone looks. */
export const arriving = (count: number): Activity => complete(answered(200 + count, now(), "succeeded"), NEWEST_ID + count);

export const NONE = "—";
/** `payload.branch` and `payload.steps[0]`: what was stored with a record, a line for each value. */
export function flatten(value: unknown, prefix = ""): readonly { readonly key: string; readonly value: string }[] {
  if (value === null || value === undefined) return [{ key: prefix, value: NONE }];
  if (typeof value !== "object") return [{ key: prefix, value: typeof value === "boolean" ? (value ? "yes" : "no") : String(value) }];
  const entries = Array.isArray(value)
    ? value.map((child, index) => [`${prefix}[${index}]`, child] as const)
    : Object.entries(value).map(([key, child]) => [prefix ? `${prefix}.${key}` : key, child] as const);
  if (!entries.length && prefix) return [{ key: prefix, value: Array.isArray(value) ? "[]" : "{}" }];
  return entries.flatMap(([key, child]) => flatten(child, key));
}
