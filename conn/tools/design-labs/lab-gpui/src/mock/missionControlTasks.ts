// What Mission Control's task page shows beyond the board's fixture: status, delivery revisions,
// recorded usage and evidence. The states and their words come from the Hub's contract
// (`contracts/hub-operations/src/task.rs`, `crates/ext-tasks/src/{evidence/delivery,problem}.rs`).
import { hexOf } from "./generatedName";
import { BOARD_NOW, findTask, taskPullRequest, type BoardTask, type TaskAgent } from "./tasksFixture";

/** `DeliveryStageState`. An open pull request is `active` and reads "Open". */
export type StageState =
  | "passed"
  | "failed"
  | "active"
  | "pending"
  | "blocked"
  | "superseded"
  | "not-applicable";
export const STAGES = ["Review", "Checks", "Preview", "PR", "Queue", "Merge", "Deploy", "Verify"] as const;
type Stages = readonly [
  review: StageState,
  checks: StageState,
  preview: StageState,
  pr: StageState,
  queue: StageState,
  merge: StageState,
  deploy: StageState,
  verify: StageState,
];

export interface Revision {
  readonly number: number;
  readonly commit: string;
  readonly minutesAgo: number;
  readonly current: boolean;
  readonly stages: Stages;
}
export interface RecordedUsage {
  readonly input: number;
  readonly output: number;
  readonly cost: number;
}
export type TaskTone = "working" | "waiting" | "question" | "attention" | "open" | "done" | "idle";
export interface AgentRecord extends TaskAgent {
  readonly usage?: RecordedUsage;
  readonly history?: "Complete" | "Unavailable";
  /** What the agent asks, or why it failed. */
  readonly attention?: string;
}
export interface EvidenceCheck {
  readonly status: "Passed" | "Failed" | "Unverified";
  readonly commit: string;
  readonly exit: number | null;
  readonly minutesAgo: number;
  readonly summary: string;
}
export interface EvidenceDelivery {
  readonly commit: string;
  readonly minutesAgo: number;
  readonly summary: string;
  readonly reported: readonly string[];
}
export interface EvidenceReview {
  readonly verdict: "Approved" | "Changes requested";
  readonly commit: string;
  readonly minutesAgo: number;
  readonly title?: string;
}
export interface EvidenceFinding {
  readonly category: string;
  readonly state: "Open" | "Resolved by a later approval" | "Superseded by a later review";
  readonly description: string;
  readonly commit: string;
  readonly minutesAgo: number;
}

export interface TaskRecord {
  readonly status: { readonly label: string; readonly tone: TaskTone };
  /** Who needs a person, and for what. */
  readonly attention?: {
    readonly title: string;
    readonly tone: TaskTone;
    readonly who: string;
    readonly reason: string;
    readonly message: string;
    readonly minutesAgo: number;
  };
  readonly problem?: { readonly cause: string; readonly detail?: string };
  readonly actions: readonly string[];
  readonly blockedBy?: string;
  /** The task it waits for before it can start. */
  readonly waitsFor?: number;
  /** What an agent does now, in plain words, when the review does not say it: "resolving a merge conflict". */
  readonly doing?: string;
  /** The instance's situation when it is not the board's awake, asleep or waking. */
  readonly instance?: { readonly label: string; readonly alarming: boolean };
  readonly usage?: RecordedUsage;
  readonly reviewed?: string;
  /** Oldest first, as the Hub sends them; the page shows the newest first. */
  readonly revisions: readonly Revision[];
  readonly agents: readonly AgentRecord[];
  readonly checks: readonly EvidenceCheck[];
  readonly deliveries: readonly EvidenceDelivery[];
  readonly reviews: readonly EvidenceReview[];
  readonly findings: readonly EvidenceFinding[];
}

/** The states the State inspector switches between, by the task that shows each. */
export const TASK_STATES = {
  contradictory: 503,
  checks: 476,
  question: 459,
  deployed: 465,
  failed: 468,
  "to do": 474,
  blocked: 478,
  queued: 494,
} as const;
/** The five states of a task's review, by the task that shows each. */
export const REVIEW_STATES = {
  waiting: 471,
  reviewing: 482,
  approved: 476,
  changes: 503,
  "no review": 464,
} as const;

/** A made-up commit that stays the same for the same task and revision. */
const commit = (task: BoardTask, revision: number) => hexOf(task.id * 7919 + revision * 104_729, 40);

const minutesSince = (iso: string | undefined) =>
  iso === undefined ? 0 : Math.round((Date.parse(BOARD_NOW) - Date.parse(iso)) / 60_000);

/** The stored time, as the evidence lists print it. */
export const recordedAt = (minutesAgo: number) =>
  new Date(Date.parse(BOARD_NOW) - minutesAgo * 60_000).toISOString().replace(".000Z", "Z");

/** The board lists only this task's implementer; its page shows the reviewer as well. */
const withReviewer = (task: BoardTask, history: "Complete" | "Unavailable"): readonly AgentRecord[] => [
  {
    ...task.agents[0]!,
    usage: { input: 3_100_000, output: 16_000, cost: 1.88 },
    history,
  },
  {
    role: "Reviewer",
    provider: "claudeAgent",
    model: "claude-opus-5-6",
    state: "Done",
    assignment: "Review the pull request",
    usage: { input: 900_000, output: 4_000, cost: 0.61 },
    history,
  },
];
const TWO_AGENTS: RecordedUsage = { input: 4_000_000, output: 20_000, cost: 2.49 };

const PASSED_AFTER_REVIEW = ["passed", "not-applicable", "passed", "passed", "passed", "passed", "passed"] as const;
const PASSED: Stages = ["passed", ...PASSED_AFTER_REVIEW];
const REPLACED: Stages = [
  "failed",
  "passed",
  "not-applicable",
  "superseded",
  "superseded",
  "superseded",
  "not-applicable",
  "not-applicable",
];

const explicit: Record<number, (task: BoardTask) => Partial<TaskRecord>> = {
  // The main complaint: Working, but its merge is refused, its review failed and Start is offered.
  503: (task) => {
    const sha = commit(task, 1);
    return {
      status: { label: "Working", tone: "working" },
      actions: ["Start", "Cancel task"],
      blockedBy: "Merge refused for now",
      usage: { input: 22_100_000, output: 97_000, cost: 12.88 },
      reviewed: sha,
      revisions: [
        {
          number: 1,
          commit: sha,
          minutesAgo: 31,
          current: true,
          stages: ["failed", "passed", "not-applicable", "active", "pending", "pending", "pending", "pending"],
        },
      ],
      agents: [
        {
          ...task.agents[0]!,
          usage: { input: 18_000_000, output: 86_000, cost: 9.71 },
          history: "Unavailable",
        },
        {
          ...task.agents[1]!,
          usage: { input: 4_100_000, output: 11_000, cost: 3.17 },
          history: "Unavailable",
        },
      ],
      checks: [
        {
          status: "Passed",
          commit: sha,
          exit: 0,
          minutesAgo: 32,
          summary: "The Project check and 2 objective commands passed.",
        },
      ],
      deliveries: [
        {
          commit: sha,
          minutesAgo: 34,
          summary:
            "The Hub reports one lane per task and the board reads it. A rerun on an open pull request keeps its card in In progress.",
          reported: ["npm run test -- board passed", "cargo test -p hub board passed"],
        },
      ],
      reviews: [{ verdict: "Changes requested", commit: sha, minutesAgo: 12 }],
      findings: [
        {
          category: "correctness",
          state: "Open",
          description:
            "A task whose pull request was closed stays in In progress: the lane rule ignores a closed pull request.",
          commit: sha,
          minutesAgo: 12,
        },
      ],
    };
  },
  476: (task) => {
    const sha = commit(task, 1);
    return {
      status: { label: "Waiting for checks", tone: "waiting" },
      actions: ["Request changes", "Cancel task"],
      blockedBy: "Checks have not passed",
      usage: TWO_AGENTS,
      agents: withReviewer(task, "Unavailable"),
      reviewed: sha,
      revisions: [
        {
          number: 1,
          commit: sha,
          minutesAgo: 40,
          current: true,
          stages: ["passed", "pending", "not-applicable", "active", "pending", "pending", "pending", "pending"],
        },
      ],
      reviews: [
        {
          verdict: "Approved",
          commit: sha,
          minutesAgo: 46,
          title: "Renew the Hub certificate on the serving node",
        },
      ],
    };
  },
  459: (task) => ({
    status: { label: "Needs answer", tone: "question" },
    attention: {
      title: "Needs answer",
      tone: "question",
      who: "Implementer · whole task",
      reason: "Agent asks a question",
      message:
        "Which device name should the banner show: the one the person gave the device, or its model name when it has none?",
      minutesAgo: 18,
    },
    actions: ["Cancel task"],
    usage: { input: 2_700_000, output: 14_000, cost: 1.62 },
    agents: task.agents.map((agent) => ({
      ...agent,
      usage: { input: 2_700_000, output: 14_000, cost: 1.62 },
      attention:
        "Agent asks a question: Which device name should the banner show: the one the person gave the device, or its model name when it has none?",
    })),
  }),
  465: (task) => {
    const first = commit(task, 1);
    const second = commit(task, 2);
    const merged = minutesSince(task.merged_at);
    return {
      status: { label: "Done", tone: "done" },
      actions: ["Archive task"],
      usage: TWO_AGENTS,
      agents: withReviewer(task, "Complete"),
      reviewed: second,
      revisions: [
        { number: 1, commit: first, minutesAgo: merged + 58, current: false, stages: REPLACED },
        { number: 2, commit: second, minutesAgo: merged + 21, current: true, stages: PASSED },
      ],
      checks: [
        {
          status: "Passed",
          commit: first,
          exit: 0,
          minutesAgo: merged + 60,
          summary: "The Project check and 4 objective commands passed.",
        },
        {
          status: "Passed",
          commit: second,
          exit: 0,
          minutesAgo: merged + 23,
          summary: "The Project check and 4 objective commands passed.",
        },
      ],
      deliveries: [
        {
          commit: first,
          minutesAgo: merged + 62,
          summary: "Every storage location shows on the map, and a pin lists the items stored there.",
          reported: ["npm test passed"],
        },
        {
          commit: second,
          minutesAgo: merged + 25,
          summary: "Items at one location share a pin.",
          reported: ["npm test passed", "npm run lint passed"],
        },
      ],
      reviews: [
        { verdict: "Changes requested", commit: first, minutesAgo: merged + 50 },
        {
          verdict: "Approved",
          commit: second,
          minutesAgo: merged + 19,
          title: "Show household inventory on the map",
        },
      ],
      findings: [
        {
          category: "missing requirement",
          state: "Resolved by a later approval",
          description: "Two items at one location draw two pins on top of each other.",
          commit: first,
          minutesAgo: merged + 50,
        },
      ],
    };
  },
  481: () => ({ doing: "resolving a merge conflict" }),
  // To do, and it cannot start before another task is done.
  478: () => ({
    status: { label: "Waiting to start", tone: "waiting" },
    blockedBy: "ORB-295 is not completed",
    waitsFor: 489,
  }),
  // Its instance could not wake because it is gone: an alarming state.
  489: () => ({ instance: { label: "Missing", alarming: true } }),
  // It ended before anything was published, so there is no revision and no pull request.
  468: (task) => {
    const sha = commit(task, 1);
    const failed = minutesSince(task.failed_at);
    return {
      status: { label: "Failed", tone: "attention" },
      actions: ["Retry", "Archive task"],
      usage: { input: 6_900_000, output: 31_000, cost: 4.02 },
      checks: [
        {
          status: "Failed",
          commit: sha,
          exit: 1,
          minutesAgo: failed + 6,
          summary: "Objective sleeping-node failed: the deploy timed out after 120 seconds.",
        },
      ],
      deliveries: [
        {
          commit: sha,
          minutesAgo: failed + 9,
          summary: "The deploy waits for the node’s first successful readiness check.",
          reported: ["cargo test -p deploy passed"],
        },
      ],
      agents: task.agents.map((agent) => ({
        ...agent,
        usage: { input: 6_900_000, output: 31_000, cost: 4.02 },
        history: "Complete" as const,
        attention: "Agent turn failed: The node did not accept a connection before the deploy timed out.",
      })),
    };
  },
};

function derivedStatus(task: BoardTask): TaskRecord["status"] {
  if (task.attention) return { label: "Needs answer", tone: "question" };
  if (task.failed_at) return { label: "Failed", tone: "attention" };
  if (task.error) return { label: `Needs attention: ${task.error.cause.toLowerCase()}`, tone: "attention" };
  switch (task.lane) {
    case "Backlog":
      return { label: "Backlog", tone: "idle" };
    case "To do":
      return { label: "To do", tone: "idle" };
    case "Done":
      return { label: "Done", tone: "done" };
    case "In progress":
      if (task.waitingOn === "merge") return { label: "Waiting to merge", tone: "waiting" };
      if (task.agents.some((agent) => agent.role === "Reviewer" && agent.state === "Working"))
        return { label: "Reviewing", tone: "working" };
      return { label: "Working", tone: "working" };
  }
}

function derivedActions(task: BoardTask): readonly string[] {
  switch (task.lane) {
    case "Backlog":
      return ["Move to To do", "Cancel task"];
    case "To do":
      return ["Start", "Cancel task"];
    case "Done":
      return ["Archive task"];
    case "In progress":
      if (task.error) return ["Start", "Cancel task"];
      return task.waitingOn ? ["Request changes", "Cancel task"] : ["Cancel task"];
  }
}

/** The page of a task without its own record, from what the board knows. */
function derived(task: BoardTask): TaskRecord {
  const pr = taskPullRequest(task);
  const reviewer = task.agents.find((agent) => agent.role === "Reviewer");
  const approved = task.waitingOn !== undefined;
  const rejected = task.error?.cause === "Review limit reached";
  const sha = commit(task, 1);
  // A merged revision was published shortly before its merge.
  const published = task.merged_at
    ? minutesSince(task.merged_at) + 12
    : Math.max(8, Math.round(minutesSince(task.started_at) * 0.4));
  // Recorded usage counts every turn's whole input, so it is far above the board's tokens.
  const share = (part: number): RecordedUsage => ({
    input: Math.round((task.tokens ?? 0) * 5.3 * part),
    output: Math.round((task.tokens ?? 0) * 0.024 * part),
    cost: Number((((task.tokens ?? 0) / 1_000_000) * 3.1 * part).toFixed(2)),
  });
  const ended = task.lane === "Done";
  const revisions: Revision[] = pr
    ? [
        {
          number: 1,
          commit: sha,
          minutesAgo: published,
          current: true,
          stages: ended
            ? // A task can merge without a reviewer.
              [reviewer ? "passed" : "not-applicable", ...PASSED_AFTER_REVIEW]
            : [
                approved ? "passed" : rejected ? "failed" : "not-applicable",
                "passed",
                "not-applicable",
                "active",
                "pending",
                "pending",
                "pending",
                "pending",
              ],
        },
      ]
    : [];
  return {
    status: derivedStatus(task),
    ...(task.error ? { problem: task.error } : {}),
    actions: derivedActions(task),
    ...(task.tokens ? { usage: share(1) } : {}),
    ...(pr && (approved || rejected) ? { reviewed: sha } : {}),
    revisions,
    agents: task.agents.map((agent) => ({
      ...agent,
      ...(task.tokens ? { usage: share(task.agents.length === 1 ? 1 : agent === reviewer ? 0.2 : 0.8) } : {}),
      history: ended ? "Complete" : "Unavailable",
    })),
    checks: pr
      ? [{ status: "Passed", commit: sha, exit: 0, minutesAgo: published + 2, summary: "The Project check passed." }]
      : [],
    deliveries: pr
      ? [
          {
            commit: sha,
            minutesAgo: published + 4,
            summary: "The delivered commit covers the checked objectives.",
            reported: ["npm test passed"],
          },
        ]
      : [],
    reviews:
      pr && (approved || rejected)
        ? [
            {
              verdict: approved ? "Approved" : "Changes requested",
              commit: sha,
              minutesAgo: Math.round(published * 0.6),
              ...(approved ? { title: task.title } : {}),
            },
          ]
        : [],
    findings: rejected
      ? [
          {
            category: "correctness",
            state: "Open",
            description: "A failing call inside a collapsed group stays hidden.",
            commit: sha,
            minutesAgo: Math.round(published * 0.6),
          },
        ]
      : [],
  };
}

export function taskRecord(id: number): { task: BoardTask; record: TaskRecord } | undefined {
  const task = findTask(id);
  if (!task) return undefined;
  return { task, record: { ...derived(task), ...explicit[id]?.(task) } };
}
