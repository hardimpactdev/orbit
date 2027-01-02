// The schedules of the shared fleet: a command and the times it runs, for an instance or for a node. Invented.
import { before, clock, now, type Owner } from "../processes/workload";
import type { Scene } from "../recording/history";
import { instancesIn, MORE_INSTANCES } from "../shared/fleet";

export interface Schedule {
  readonly id: string;
  readonly name: string;
  readonly owner: Owner;
  readonly command: string;
  /** When it runs, as systemd writes it. */
  readonly calendar: string;
  readonly timeout: number;
  readonly enabled: boolean;
  readonly status: "active" | "failed";
  readonly lastRun?: number | undefined;
  readonly lastResult?: "succeeded" | "failed" | undefined;
  readonly failedStep?: string | undefined;
  readonly errorCode?: string | undefined;
  /** What one run writes. */
  readonly output: readonly string[];
  /** The seconds from one run to the next. */
  readonly every: number;
  /** The last run by its calendar, from which all before it are counted back. */
  readonly first?: number | undefined;
  /** When its calendar has it next. Not for one that is off or was never set up. */
  readonly next?: number | undefined;
  /** The seconds that a run takes, and the part of them that came in the past two months. */
  readonly takes: number;
  readonly grows: number;
}

const HOUR = 3600;
const DAY = 24 * HOUR;
/** The seconds since a time of today. */
const since = (hour: number, minute = 0) => (14 - hour) * HOUR + (32 - minute) * 60;

function schedule(
  id: string,
  name: string,
  owner: Owner,
  calendar: string,
  every: number,
  lastRun: number | undefined,
  command: string,
  output: readonly string[],
  rest: Partial<Schedule> = {},
): Schedule {
  const first = lastRun === undefined ? undefined : before(lastRun);
  const runs = rest.enabled !== false && rest.status !== "failed";
  let next = first === undefined ? undefined : first + every * 1000;
  // Not on a weekend, where it only runs on workdays
  while (next && calendar.startsWith("Mon..Fri") && [0, 6].includes(new Date(next).getUTCDay())) next += every * 1000;
  return {
    id,
    first,
    ...(runs && next && { next }),
    takes: 6,
    grows: 0,
    name,
    owner,
    calendar,
    every,
    command,
    output,
    timeout: 600,
    enabled: true,
    status: "active",
    lastRun: first,
    lastResult: lastRun === undefined ? undefined : "succeeded",
    ...rest,
  };
}
const instance = (id: string): Owner => ({ type: "instance", id });
const node = (id: string): Owner => ({ type: "node", id });
const artisan = (command: string) => `/usr/bin/php artisan ${command}`;

export const SCHEDULES: readonly Schedule[] = [
  schedule("node-1-dump-databases", "dump-databases", node("node-1"), "*-*-* 02:15:00", DAY, since(2, 15), "/usr/local/bin/orbit-dump --all --keep 14", [
    "Dumping 9 databases",
    "ledger: 1.8G in 41s",
    "orbit: 640M in 16s",
    "Kept 14 dumps, removed 1",
  ], { timeout: 3600, takes: 214, grows: 0.3 }),
  schedule("node-1-prune-images", "prune-images", node("node-1"), "Sun *-*-* 04:30:00", 7 * DAY, 2 * DAY + since(4, 30), "docker image prune --all --force --filter until=168h", [
    "Deleted 6 images",
    "Total reclaimed space: 3.2GB",
  ], { takes: 48 }),
  schedule("orbit-production-backup", "backup", instance("orbit-production"), "*-*-* 03:00:00", DAY, since(3), artisan("backup:run --only-db"), [
    "Starting backup...",
    "Dumped database orbit (212 MB)",
    "Copied orbit-production.zip to disk backups",
    "Backup completed!",
  ], { timeout: 1800, takes: 34, grows: 0.2 }),
  schedule("orbit-production-prune-activity", "prune-activity", instance("orbit-production"), "*-*-* 04:00:00", DAY, since(4), artisan("activity:prune --days=90"), [
    "Pruned 18204 records.",
  ], { takes: 12 }),
  schedule("orbit-production-renew-certificates", "renew-certificates", instance("orbit-production"), "*-*-* 00/12:20:00", DAY / 2, since(12, 20), artisan("certificates:renew"), [
    "Checked 24 certificates, none is due.",
  ]),
  schedule("ledger-production-send-invoices", "send-invoices", instance("ledger-production"), "Mon..Fri *-*-* 07:00:00", DAY, since(7), artisan("invoices:send"), [
    "Sending 38 invoices",
    "38 sent, 0 skipped",
  ], { takes: 96 }),
  schedule("ledger-production-backup", "backup", instance("ledger-production"), "*-*-* 03:30:00", DAY, since(3, 30), artisan("backup:run --only-db"), [
    "Starting backup...",
    "Dumped database ledger (1.8 GB)",
    "Backup completed!",
  ], { timeout: 1800, takes: 188, grows: 0.35 }),
  schedule("atlas-production-sync-maps", "sync-maps", instance("atlas-production"), "*-*-* *:0/15:00", 900, 2 * 60, artisan("maps:sync"), [
    "Fetching 12 regions",
    "Region 7: the tile server answered 503",
    "error: maps:sync exited with code 1",
  ], { timeout: 300, lastResult: "failed", errorCode: "schedule.exit_nonzero", takes: 22 }),
  schedule("lumen-production-reindex", "reindex", instance("lumen-production"), "*-*-* 01:00:00", DAY, since(1), artisan("scout:import --chunk=500"), [
    "Imported 48210 memories.",
  ], { timeout: 3600, takes: 412, grows: 0.15 }),
  schedule("harbor-production-backup", "backup", instance("harbor-production"), "*-*-* 03:45:00", DAY, since(3, 45), artisan("backup:run --only-db"), [
    "Starting backup...",
    "Dumped database harbor (96 MB)",
    "Backup completed!",
  ], { timeout: 1800, takes: 19 }),
  schedule("relay-production-retry-deliveries", "retry-deliveries", instance("relay-production"), "*-*-* *:0/5:00", 300, 2 * 60, artisan("deliveries:retry --limit=200"), [
    "Retried 3 deliveries, 3 accepted.",
  ], { timeout: 120, takes: 3 }),
  schedule("quill-production-send-digest", "send-digest", instance("quill-production"), "Fri *-*-* 16:00:00", 7 * DAY, undefined, artisan("digest:send"), [], { next: Date.parse("2027-01-01T16:00:00Z") }),
  schedule("orbit-dev-prune-activity", "prune-activity", instance("orbit-dev"), "*-*-* 04:00:00", DAY, 12 * DAY + since(4), artisan("activity:prune --days=7"), [
    "Pruned 311 records.",
  ], { enabled: false }),
  schedule("node-3-clean-caches", "clean-caches", node("node-3"), "*-*-* 05:00:00", DAY, since(5), "/usr/local/bin/orbit-clean --caches --older-than 14d", [
    "Removed 1240 files, 5.1G",
  ], { takes: 71 }),
  schedule("relay-dev-replay-deliveries", "replay-deliveries", instance("relay-dev"), "*-*-* *:0/30:00", 1800, DAY + since(17), artisan("deliveries:replay"), [
    "Replayed 12 deliveries.",
  ], { status: "failed", failedStep: "install_timer", errorCode: "schedule.target_unavailable" }),
];

/** What a larger fleet has more: each site's backup, one after the other through the night, and its cleaning up. */
const MORE_SCHEDULES: readonly Schedule[] = MORE_INSTANCES.flatMap((site, index) => {
  if (site.kind !== "production") return [];
  const [hour, minute] = [index % 5, (index * 7) % 60];
  const at = (hours: number) => `*-*-* ${String(hours).padStart(2, "0")}:${String(minute).padStart(2, "0")}:00`;
  return [
    schedule(`${site.id}-backup`, "backup", instance(site.id), at(hour), DAY, since(hour, minute), artisan("backup:run --only-db"), ["Backup completed!"], { timeout: 1800, takes: 14 + ((index * 37) % 160), grows: 0.2 }),
    schedule(`${site.id}-prune-activity`, "prune-activity", instance(site.id), at(5), DAY, since(5, minute), artisan("activity:prune --days=90"), ["Pruned 412 records."], { takes: 5 + (index % 9) }),
    schedule(`${site.id}-retry-deliveries`, "retry-deliveries", instance(site.id), "*-*-* *:0/30:00", 1800, 2 * 60, artisan("deliveries:retry --limit=200"), ["Retried 0 deliveries."], { timeout: 120, takes: 2 }),
  ];
});
/** The schedules as the state of the fleet has them: a new one has those of its first machine and instance, and in a calm
 *  one all of them did their work. */
export function schedulesIn(schedules: readonly Schedule[], scene: Scene): readonly Schedule[] {
  const instances = new Set(instancesIn(scene).map(({ id }) => id));
  const shown = [...schedules, ...(scene.real ? MORE_SCHEDULES : [])].filter(({ owner }) => (owner.type === "instance" ? instances.has(owner.id) : !scene.fresh || owner.id === "node-1"));
  if (!scene.calm) return shown;
  return shown.map((entry) => {
    if (!isFailing(entry)) return entry;
    const { failedStep: _, errorCode: __, ...rest } = entry;
    return { ...rest, status: "active", lastResult: "succeeded", next: entry.next ?? before(-28 * 60) };
  });
}

/** Not as it should be: Hub could not set it up, or its last run failed. */
export const isFailing = (schedule: Schedule) =>
  schedule.status === "failed" || schedule.lastResult === "failed" || !!schedule.errorCode;

const lines = (schedule: Schedule, start: number, output: readonly string[]) => [
  `${clock(start)} Started ${schedule.name}.`,
  ...output.map((line, index) => `${clock(start + (index + 1) * 1700)} ${line}`),
  `${clock(start + (output.length + 1) * 1700)} ${/error/.test(output.at(-1) ?? "") ? "Failed" : "Finished"} ${schedule.name}.`,
];
/** The output of its last runs, one after the other. */
export const logOf = (schedule: Schedule) =>
  schedule.lastRun === undefined
    ? []
    : [3, 2, 1, 0].flatMap((back) => lines(schedule, schedule.lastRun! - back * schedule.every * 1000, schedule.output));
export const runLines = (schedule: Schedule) => lines(schedule, now(), schedule.output);
