// The Runners page's invented records: the CI nodes of the shared fleet with their runners, and the jobs of the
// last 48 hours. Times are seconds, sizes GiB.
import { PROJECTS } from "../shared/fleet";

export const WINDOW_HOURS = 48;

export interface Usage {
  readonly used: number;
  readonly total: number;
}

export interface Runner {
  readonly name: string;
  readonly state: "Busy" | "Idle" | "Stopped" | "Starting";
  readonly version: string;
  readonly jobs: number;
  readonly failed: number;
  /** The medians over the window; none without jobs. */
  readonly wait?: number;
  readonly run?: number;
  readonly busySeconds: number;
}

export interface CiNode {
  readonly id: string;
  readonly places: number;
  /** Instances that hold a place while a proof runs on them. */
  readonly proofs: readonly string[];
  readonly cpu: number;
  readonly memory: Usage;
  readonly disk: Usage;
  readonly runners: readonly Runner[];
}

export interface Job {
  readonly id: number;
  readonly repository: string;
  readonly workflow: string;
  readonly job: string;
  readonly runner?: string;
  readonly state: "In progress" | "Queued" | "Success" | "Failure" | "Cancelled";
  /** Since it started, or since it was queued. */
  readonly since?: number;
  readonly wait?: number;
  readonly run?: number;
  /** How long ago it ended. */
  readonly ended?: number;
}

const HOUR = 3600;
export const CI_NODES: readonly CiNode[] = [
  {
    id: "node-2",
    places: 4,
    proofs: ["ledger-proof-57"],
    cpu: 38.4,
    memory: { used: 27.8, total: 64 },
    disk: { used: 412.6, total: 926.4 },
    runners: [
      { name: "mac-1", state: "Busy", version: "2.330.0", jobs: 41, failed: 3, wait: 6, run: 512, busySeconds: 21.4 * HOUR },
      { name: "mac-2", state: "Busy", version: "2.330.0", jobs: 38, failed: 1, wait: 8, run: 468, busySeconds: 18.9 * HOUR },
      { name: "mac-3", state: "Idle", version: "2.330.0", jobs: 12, failed: 0, wait: 5, run: 334, busySeconds: 4.2 * HOUR },
    ],
  },
  {
    id: "node-3",
    places: 4,
    proofs: [],
    cpu: 12.1,
    memory: { used: 13.6, total: 31.3 },
    disk: { used: 1521.4, total: 1832.7 },
    runners: [
      { name: "linux-1", state: "Busy", version: "2.330.0", jobs: 96, failed: 7, wait: 4, run: 151, busySeconds: 9.8 * HOUR },
      { name: "linux-2", state: "Idle", version: "2.330.0", jobs: 88, failed: 2, wait: 4, run: 143, busySeconds: 8.1 * HOUR },
      { name: "linux-3", state: "Stopped", version: "2.329.0", jobs: 0, failed: 0, busySeconds: 0 },
    ],
  },
];

const [orbit, ledger, atlas, , harbor] = PROJECTS.map((project) => project.repository) as [string, string, string, string, string];
const MINUTE = 60;
const done = (
  id: number,
  repository: string,
  workflow: string,
  job: string,
  runner: string,
  [wait, run, ended]: readonly [number, number, number],
  state: Job["state"] = "Success",
): Job => ({ id, repository, workflow, job, runner, state, wait, run, ended: ended * MINUTE });

export const JOBS: readonly Job[] = [
  { id: 9120, repository: orbit, workflow: "Conn for Mac", job: "Build and sign", runner: "mac-1", state: "In progress", since: 724 },
  { id: 9122, repository: orbit, workflow: "Conn for iPhone", job: "Simulator tests", runner: "mac-2", state: "In progress", since: 318 },
  { id: 9124, repository: ledger, workflow: "Tests", job: "Browser tests", runner: "linux-1", state: "In progress", since: 46 },
  { id: 9125, repository: orbit, workflow: "Conn for Mac", job: "Notarize", state: "Queued", since: 38 },
  { id: 9126, repository: harbor, workflow: "Tests", job: "Search index", state: "Queued", since: 9 },
  done(9119, ledger, "Tests", "Unit tests", "linux-2", [4, 96, 1]),
  done(9118, orbit, "Checks", "Rust tests", "linux-1", [3, 642, 3]),
  done(9117, orbit, "Checks", "Lint", "linux-2", [3, 71, 9]),
  done(9112, atlas, "Tests", "Unit tests", "linux-1", [5, 188, 17], "Failure"),
  done(9110, orbit, "Conn for Mac", "Build and sign", "mac-1", [6, 871, 24]),
  done(9108, harbor, "Deploy", "Release", "linux-2", [2, 54, 41]),
  done(9101, orbit, "Conn for iPhone", "Simulator tests", "mac-2", [11, 468, 58], "Cancelled"),
  done(9094, ledger, "Tests", "Browser tests", "linux-1", [4, 265, 76]),
  done(9087, atlas, "Deploy", "Release", "linux-2", [3, 61, 142]),
  done(9080, orbit, "Checks", "Rust tests", "linux-1", [4, 655, 190]),
  done(9071, orbit, "Conn for Mac", "Build and sign", "mac-3", [5, 334, 260]),
  done(9052, harbor, "Tests", "Search index", "linux-1", [6, 212, 540], "Failure"),
  done(9031, ledger, "Tests", "Unit tests", "linux-2", [4, 93, 1510]),
];
