// The Activity page's invented records: every command that someone or something gave Orbit in the past 60 days, in the
// proportions of a real Hub. Most are answered in a few milliseconds and a few take seconds, a handful of commands makes
// up most of them, a third is Orbit's own and has no caller, and what fails does so in two or three ways. Successful
// reads are mostly not kept. A command that starts a job is answered at once, whatever becomes of the job: that is on the
// Operations page, which has the same jobs.
import { OPERATIONS, isTurn, type Operation } from "../operations/fixture";
import { before, now } from "../processes/workload";
import { hash, HOURS, startOf, THIS_HOUR } from "../recording/clock";
import { ORDERS, wave } from "../recording/history";
import type { Scene } from "../recording/history";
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
type Entry = Omit<Activity, "id" | "request" | "address" | "properties"> & {
  /** What was stored with it, once someone looks. */
  readonly stored: () => Readonly<Record<string, unknown>>;
};

/** Who gives a command: the node it came from. Orbit's own have none. */
type Givers = readonly (string | undefined)[];
const AGENTS: Givers = ["node-1", "node-1", "node-3", "node-1", "node-3"];
const PEOPLE: Givers = ["node-2", "node-2", "node-2", "node-3", "node-4"];
const ORBIT: Givers = [undefined];

interface Kind {
  readonly command: string;
  readonly method: string;
  readonly path: (instance: string, number: number) => string;
  /** How often on a usual day, by whom, and whether that is in the daytime or all day long. */
  readonly often: number;
  readonly by: Givers;
  readonly daily?: boolean;
  /** How long it usually takes, in milliseconds, and how far the slow ones are from that. */
  readonly takes: number;
  readonly spread?: number;
  readonly subject?: string;
  /** Now and then it is refused or fails: of how many one, and as what. */
  readonly fails?: { readonly oneIn: number; readonly error: string; readonly message: string; readonly exitCode?: number; readonly duration?: number };
  readonly properties?: (instance: string, number: number) => Readonly<Record<string, unknown>>;
}
const task = (number: number) => 440 + (number % 63);
const KINDS: readonly Kind[] = [
  { command: "task:update", method: "PATCH", path: (_, number) => `/api/v1/tasks/${task(number)}`, often: 206, by: AGENTS, takes: 5, properties: (_, number) => ({ payload: { status: number % 3 ? "in_progress" : "review" } }), fails: { oneIn: 260, error: "validation_failed", message: "The given data was invalid." } },
  { command: "conn:profile:settings:patch", method: "PATCH", path: () => "/api/v1/conn/profiles/me/settings", often: 92, by: PEOPLE, daily: true, takes: 7, spread: 0.8, properties: () => ({ payload: { version: 212, keys: ["layout"] } }), fails: { oneIn: 55, error: "conn.settings_version_conflict", message: "The settings were changed somewhere else in the meantime." } },
  { command: "realtime:auth", method: "POST", path: () => "/api/v1/realtime/auth", often: 74, by: PEOPLE, daily: true, takes: 2 },
  { command: "hub:auto-release:deploy", method: "POST", path: () => "/internal/auto-release", often: 48, by: ORBIT, takes: 3 },
  { command: "hub:release-storage:sync", method: "POST", path: () => "/internal/release-storage", often: 48, by: ORBIT, takes: 41, spread: 0.7, fails: { oneIn: 240, error: "release_storage.unavailable", message: "The storage did not answer in time.", duration: 5_000 } },
  { command: "hub:auto-signing:reconcile", method: "POST", path: () => "/internal/auto-signing", often: 96, by: ORBIT, takes: 2, fails: { oneIn: 120, error: "macos_signing.ci_run_unsuccessful", message: "The build that should be signed did not succeed." } },
  { command: "task:turn", method: "POST", path: (_, number) => `/api/v1/tasks/${task(number)}/turns`, often: 39, by: AGENTS, takes: 11, fails: { oneIn: 26, error: "tasks.turn_in_progress", message: "The agent still works on its last turn." } },
  {
    command: "instance:exec",
    method: "POST",
    path: (instance) => `/api/v1/instances/${instance}/exec`,
    often: 21,
    by: AGENTS,
    takes: 1_900,
    spread: 0.9,
    subject: "instance",
    fails: { oneIn: 30, error: "instance.exec_failed", message: "The command ended with exit code 2.", exitCode: 2 },
    properties: () => ({ payload: { command: ["php", "artisan", "about"], timeout: 60, tty: false } }),
  },
  {
    command: "database:query",
    method: "POST",
    path: (instance) => `/api/v1/databases/${instance}/query`,
    often: 24,
    by: ["node-3", "node-3", "node-2"],
    daily: true,
    takes: 95,
    spread: 0.9,
    subject: "database",
    fails: { oneIn: 90, error: "database.query_timeout", message: "The query was stopped after 10 seconds.", duration: 10_000 },
    properties: (_, number) => ({ payload: { write: true }, result: { rows: number % 90 } }),
  },
  { command: "project-document:write", method: "PUT", path: () => "/api/v1/projects/orbit/documents", often: 17, by: AGENTS, takes: 14 },
  { command: "node:show", method: "GET", path: () => "/api/v1/nodes/node-9", often: 2.2, by: ["node-4"], takes: 1, fails: { oneIn: 1, error: "not_found", message: "There is no such node." } },
  {
    command: "route:update",
    method: "PATCH",
    path: (instance) => `/api/v1/routes/${instance}`,
    often: 3.4,
    by: PEOPLE,
    daily: true,
    takes: 640,
    subject: "route",
    fails: { oneIn: 14, error: "route.domain_conflict", message: "Another route of this fleet already answers at this domain." },
    properties: () => ({ payload: { publication: "private", upstream: null } }),
  },
  { command: "env:update", method: "PATCH", path: (instance) => `/api/v1/instances/${instance}/env`, often: 5, by: PEOPLE, daily: true, takes: 320, subject: "instance", properties: () => ({ payload: { keys: ["CACHE_STORE", "LOG_LEVEL"], restart: true } }) },
  { command: "firewall-rule:create", method: "POST", path: () => "/api/v1/nodes/node-3/firewall-rules", often: 0.7, by: PEOPLE, daily: true, takes: 860, properties: () => ({ payload: { port: "9100", protocol: "tcp", source: "192.0.2.11" } }) },
];
const kindOf = (command: string) => KINDS.find((kind) => kind.command === command)!;

/** When one thing went wrong again and again: from and to in minutes ago, how many times, for whom. */
interface Burst {
  readonly from: number;
  readonly to: number;
  readonly times: number;
  readonly by: string | undefined;
  readonly command: string;
  readonly error: string;
  readonly message: string;
  readonly takes: number;
  readonly subject?: string;
}
const HOUR = 60;
const BURSTS: readonly Burst[] = [
  // node-2 has no memory left since noon, so an agent's instance there cannot wake. The one order that got as far as the
  // node is on the Operations page; all others were refused before there was a job
  { from: 2 * HOUR + 20, to: 6, times: 46, by: "node-1", command: "instance:wake", error: "instance.host_unavailable", message: "The node has no memory left for this instance.", takes: 9, subject: "instance task-489" },
  // The month's invoices were made on Monday, and what else asked their database for something waited in vain
  { from: 26 * HOUR + 10, to: 24 * HOUR - 5, times: 23, by: "node-3", command: "database:query", error: "database.query_timeout", message: "The query was stopped after 10 seconds.", takes: 10_000, subject: "database ledger" },
  // While all was released on Saturday, deploys were asked for again before the last one had ended
  { from: 76 * HOUR + 30, to: 74 * HOUR + 40, times: 14, by: "node-2", command: "instance:deploy", error: "operation.target_busy", message: "Another operation holds this instance.", takes: 6, subject: "instance orbit-production" },
  { from: 363 * HOUR, to: 360 * HOUR, times: 19, by: "node-2", command: "instance:deploy", error: "operation.target_busy", message: "Another operation holds this instance.", takes: 6, subject: "instance ledger-production" },
  { from: 700 * HOUR, to: 694 * HOUR, times: 31, by: undefined, command: "hub:release-storage:sync", error: "release_storage.unavailable", message: "The storage did not answer in time.", takes: 5_000 },
];
/** The page's worst day: a client from before the last release sends what the Hub no longer takes, a query that waits for
 *  others makes them wait, and the storage is gone. */
const TROUBLE: readonly Burst[] = [
  { from: 19 * HOUR, to: 1, times: 412, by: "node-3", command: "task:update", error: "validation_failed", message: "The given data was invalid.", takes: 3 },
  { from: 5 * HOUR, to: 2, times: 118, by: "node-3", command: "database:query", error: "database.query_timeout", message: "The query was stopped after 10 seconds.", takes: 10_000, subject: "database ledger" },
  { from: 9 * HOUR, to: 4, times: 57, by: undefined, command: "hub:release-storage:sync", error: "release_storage.unavailable", message: "The storage did not answer in time.", takes: 5_000 },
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
/** A command that was answered at once. */
function answered(kind: Kind, seed: number, at: number, running = false): Entry {
  const instance = INSTANCES[Math.floor(hash(seed, 41) * INSTANCES.length)]!;
  const failed = !!kind.fails && !running && hash(seed, 42) < 1 / kind.fails.oneIn;
  // Most are near the usual, and one now and then is many times slower
  const far = (hash(seed, 43) + hash(seed, 44) + hash(seed, 45) - 1.5) / 0.5;
  const took = kind.takes * Math.exp((kind.spread ?? 0.45) * far) * (hash(seed, 46) < 0.015 ? 7 : 1);
  return {
    command: kind.command,
    status: running ? "running" : failed ? "failed" : "succeeded",
    at,
    duration: running ? undefined : Math.max(1, Math.round((failed && kind.fails!.duration) || took)),
    caller: kind.by[Math.floor(hash(seed, 47) * kind.by.length)],
    // What stands on a node that is away is not asked for
    target: kind.subject ? (instance.nodeId === "node-4" ? "node-3" : instance.nodeId) : undefined,
    ...(failed && { error: kind.fails!.error, message: kind.fails!.message }),
    exitCode: failed ? kind.fails!.exitCode : kind.command === "instance:exec" && !running ? 0 : undefined,
    subject: kind.subject && `${kind.subject} ${instance.id}`,
    stored: () => ({ method: kind.method, path: kind.path(instance.id, seed), ...kind.properties?.(instance.id, seed) }),
  };
}
const burst = ({ from, to, times, by, command, error, message, takes, subject }: Burst, index: number): Entry[] =>
  Array.from({ length: times }, (_, nth) => ({
    command,
    status: "failed",
    // More and more of them towards the end, as whoever asks tries again
    at: before((to + (from - to) * hash(index, nth, 51) ** 1.3) * 60),
    duration: Math.round(takes * (takes > 1_000 ? 1 : 0.6 + 0.8 * hash(index, nth, 52))),
    caller: by,
    target: subject?.startsWith("instance task") ? "node-2" : subject && "node-1",
    error,
    message,
    exitCode: undefined,
    subject,
    stored: () => ({ method: "POST", path: `/api/v1/${command.split(":")[0]}s/${subject?.split(" ")[1] ?? ""}` }),
  }));

const nodeOf = ({ type, id }: Operation["target"]) => (type === "node" ? id : INSTANCES.find((instance) => id.startsWith(instance.id))?.nodeId);
/** What is done in a task is not asked for by a command of its own. */
const isAsked = (kind: string) => !kind.startsWith("tasks.");
const commandOf = (kind: string) => kind.replace(".", ":").replaceAll("_", "-");
/** The command that started a job. It was answered once the job was accepted. */
function started(kind: string, seed: number, rest: Pick<Entry, "at" | "caller" | "target"> & Partial<Entry>): Entry {
  const [family, action] = kind.split(".") as [string, string];
  return {
    command: commandOf(kind),
    status: "succeeded",
    duration: Math.round(24 * Math.exp(1.1 * hash(seed, 58))),
    exitCode: 0,
    stored: () => ({ method: "POST", path: `/api/v1/${family.replace(/s?$/, "s")}/${action}` }),
    ...rest,
  };
}
/** Those of the Operations page's list, which their records lead to. */
const LISTED = OPERATIONS.filter(({ kind }) => isAsked(kind)).map((operation): Entry => {
  const { id, kind, target, created, caller, input } = operation;
  return started(kind, id, {
    at: created,
    caller: caller?.replace(/^Removed Node \((\d+)\)$/, "#$1"),
    target: nodeOf(target),
    operation: id,
    subject: `${target.type} ${target.id}`,
    stored: () => ({ method: "POST", path: `/api/v1/${kind.split(".")[0]!.replace(/s?$/, "s")}/${target.id}/${kind.split(".")[1]}`, ...(input && { payload: input }) }),
  });
});
/** And those from before it. */
const EARLIER = ORDERS.slice(OPERATIONS.filter((operation) => !isTurn(operation)).length)
  .filter(({ kind }) => isAsked(kind))
  .map(({ kind, node, back }, index) =>
    started(kind, index, {
      at: startOf(back) + hash(back, index, 53) * (back ? 3_600_000 : 0),
      caller: ["node.converge", "schedule.run"].includes(kind) || hash(index, 54) < 0.4 ? undefined : "node-2",
      target: node,
      subject: `node ${node}`,
    }),
  );
/** The commands that start a job. */
export const JOB_COMMANDS = new Set(ORDERS.map(({ kind }) => commandOf(kind)));

const NEWEST_ID = 48_231;
/** A record. What was stored with it is only made when someone opens it: there are tens of thousands. */
class Kept implements Activity {
  declare readonly command: string;
  declare readonly status: ActivityStatus;
  declare readonly at: number;
  declare readonly caller?: string | undefined;
  private declare readonly stored: Entry["stored"];
  constructor(
    entry: Entry,
    readonly id: number,
  ) {
    Object.assign(this, entry);
  }
  get address() {
    const node = NODES.findIndex(({ id }) => id === this.caller);
    return node < 0 ? undefined : `192.0.2.${11 + node}`;
  }
  get request() {
    return `req_${hex(this.id * 17, 24)}`;
  }
  get properties() {
    return this.stored();
  }
}
/** How far the hour that runs now is. */
const SO_FAR = (before(0) - THIS_HOUR) / 3_600_000;
const day = (back: number) => {
  const time = new Date(startOf(back));
  return ([0, 6].includes(time.getUTCDay()) ? 0.45 : 1.15) * (0.1 + 1.8 * wave(time.getUTCHours(), 14) ** 1.5) * 1.15;
};
/** All day and night, a little less towards the morning. Orbit's own come like a clock. */
const always = (back: number) => 0.7 + 0.6 * wave(new Date(startOf(back)).getUTCHours(), 15);

function usual(): Entry[] {
  const found: Entry[] = [answered(kindOf("task:update"), 7, before(9), true)];
  for (let back = 0; back < HOURS; back++)
    KINDS.forEach((kind, which) => {
      const part = back ? 1 : SO_FAR;
      const rhythm = kind.by === ORBIT ? 1 : (kind.daily ? day(back) : always(back)) * (0.6 + 0.8 * hash(back, which, 55));
      const times = Math.floor((kind.often / 24) * rhythm * part + (kind.by === ORBIT ? 0.5 : hash(back, which, 56)));
      for (let nth = 0; nth < times; nth++) found.push(answered(kind, back * 1_000 + which * 40 + nth, startOf(back) + 60_000 + hash(back, which, nth, 57) * 3_600_000 * part * 0.95));
    });
  return found;
}
/** Those of the newest hours that have come by now, newest first. */
const inOrder = (entries: readonly Entry[]) =>
  entries
    .filter(({ at }) => at <= before(5))
    .sort((a, b) => b.at - a.at)
    .map((entry, back): Activity => new Kept(entry, NEWEST_ID - back));

const made = new Map<string, readonly Activity[]>();
/** Everything the Hub kept, the newest first, as the state of the fleet has it: nothing failed again and again of late in
 *  a calm one, and a new one has what came since then. `trouble` is its worst day. */
export function activitiesIn({ calm = false, fresh = false }: Scene, trouble = false): readonly Activity[] {
  const key = [calm, fresh, trouble].join();
  const known = made.get(key);
  if (known) return known;
  const bursts = [...BURSTS, ...(trouble ? TROUBLE : [])].filter(({ to }) => !(calm && to < 14 * 24 * HOUR)).flatMap(burst);
  const all = inOrder([...usual(), ...LISTED, ...EARLIER, ...bursts]).filter(({ at }) => !fresh || at >= startOf(1));
  made.set(key, all);
  return all;
}
/** What comes in while someone looks. */
export const arriving = (count: number): Activity => new Kept(answered(KINDS[count % 3]!, 900_000 + count, now()), NEWEST_ID + count);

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
