// The schedules of the shared fleet: a command and the times it runs, for an instance or for a node. Invented.
import { before, clock, now, type Owner } from "../processes/workload";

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
  return {
    id,
    name,
    owner,
    calendar,
    every,
    command,
    output,
    timeout: 600,
    enabled: true,
    status: "active",
    lastRun: lastRun === undefined ? undefined : before(lastRun),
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
  ], { timeout: 3600 }),
  schedule("node-1-prune-images", "prune-images", node("node-1"), "Sun *-*-* 04:30:00", 7 * DAY, 2 * DAY + since(4, 30), "docker image prune --all --force --filter until=168h", [
    "Deleted 6 images",
    "Total reclaimed space: 3.2GB",
  ]),
  schedule("orbit-production-backup", "backup", instance("orbit-production"), "*-*-* 03:00:00", DAY, since(3), artisan("backup:run --only-db"), [
    "Starting backup...",
    "Dumped database orbit (212 MB)",
    "Copied orbit-production.zip to disk backups",
    "Backup completed!",
  ], { timeout: 1800 }),
  schedule("orbit-production-prune-activity", "prune-activity", instance("orbit-production"), "*-*-* 04:00:00", DAY, since(4), artisan("activity:prune --days=90"), [
    "Pruned 18204 records.",
  ]),
  schedule("orbit-production-renew-certificates", "renew-certificates", instance("orbit-production"), "*-*-* 00/12:20:00", DAY / 2, since(12, 20), artisan("certificates:renew"), [
    "Checked 24 certificates, none is due.",
  ]),
  schedule("ledger-production-send-invoices", "send-invoices", instance("ledger-production"), "Mon..Fri *-*-* 07:00:00", DAY, since(7), artisan("invoices:send"), [
    "Sending 38 invoices",
    "38 sent, 0 skipped",
  ]),
  schedule("ledger-production-backup", "backup", instance("ledger-production"), "*-*-* 03:30:00", DAY, since(3, 30), artisan("backup:run --only-db"), [
    "Starting backup...",
    "Dumped database ledger (1.8 GB)",
    "Backup completed!",
  ], { timeout: 1800 }),
  schedule("atlas-production-sync-maps", "sync-maps", instance("atlas-production"), "*-*-* *:0/15:00", 900, 2 * 60, artisan("maps:sync"), [
    "Fetching 12 regions",
    "Region 7: the tile server answered 503",
    "error: maps:sync exited with code 1",
  ], { timeout: 300, lastResult: "failed", errorCode: "schedule.exit_nonzero" }),
  schedule("lumen-production-reindex", "reindex", instance("lumen-production"), "*-*-* 01:00:00", DAY, since(1), artisan("scout:import --chunk=500"), [
    "Imported 48210 memories.",
  ], { timeout: 3600 }),
  schedule("harbor-production-backup", "backup", instance("harbor-production"), "*-*-* 03:45:00", DAY, since(3, 45), artisan("backup:run --only-db"), [
    "Starting backup...",
    "Dumped database harbor (96 MB)",
    "Backup completed!",
  ], { timeout: 1800 }),
  schedule("relay-production-retry-deliveries", "retry-deliveries", instance("relay-production"), "*-*-* *:0/5:00", 300, 2 * 60, artisan("deliveries:retry --limit=200"), [
    "Retried 3 deliveries, 3 accepted.",
  ], { timeout: 120 }),
  schedule("quill-production-send-digest", "send-digest", instance("quill-production"), "Fri *-*-* 16:00:00", 7 * DAY, undefined, artisan("digest:send"), []),
  schedule("orbit-dev-prune-activity", "prune-activity", instance("orbit-dev"), "*-*-* 04:00:00", DAY, 12 * DAY + since(4), artisan("activity:prune --days=7"), [
    "Pruned 311 records.",
  ], { enabled: false }),
  schedule("node-3-clean-caches", "clean-caches", node("node-3"), "*-*-* 05:00:00", DAY, since(5), "/usr/local/bin/orbit-clean --caches --older-than 14d", [
    "Removed 1240 files, 5.1G",
  ]),
  schedule("relay-dev-replay-deliveries", "replay-deliveries", instance("relay-dev"), "*-*-* *:0/30:00", 1800, DAY + since(17), artisan("deliveries:replay"), [
    "Replayed 12 deliveries.",
  ], { status: "failed", failedStep: "install_timer", errorCode: "schedule.target_unavailable" }),
];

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
