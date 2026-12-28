// The desktop Tasks panel's fixture: board cards and task details in one place.
// `id` is Orbit's global database ID (the `?item=` route); `key` is the per-project ID cards show.
import { requests } from "./desktopPullRequests";
import { generatedName } from "./generatedName";

/** Each Orbit project has a unique three-letter code; its tasks are numbered per project. */
export const PROJECT_CODES = {
  Orbit: "ORB",
  "Mission Control": "MSC",
  Ledger: "LDG",
  Atlas: "ATL",
  Quill: "QLL",
  Lumen: "LUM",
} as const;
export type TaskProject = keyof typeof PROJECT_CODES;

/** `hub.instance_state` for a task waiting on its checks. Sleeping is not a task status. */
export const INSTANCE_STATES = ["awake", "asleep", "waking"] as const;
export type InstanceState = (typeof INSTANCE_STATES)[number];

/** An acceptance criterion. `checked`: the implementer reported it done; the reviewer still verifies it. */
export interface TaskObjective {
  readonly id: string;
  readonly position: number;
  readonly title: string;
  readonly checked: boolean;
  readonly area?: string;
  readonly verify_note?: string;
}

export interface TaskAgent {
  readonly role: string;
  readonly provider: "codex" | "claudeAgent";
  readonly model: string;
  readonly state: "Working" | "Idle" | "Done" | "Failed";
  readonly assignment: string;
}

/** The board's four lanes. Review, checks and the wait to merge stay in In progress until merge. */
export const BOARD_LANES = ["Backlog", "To do", "In progress", "Done"] as const;
export type BoardLane = (typeof BOARD_LANES)[number];

/** The lab's fixed clock: card durations are measured from the timestamps below up to this moment. */
export const BOARD_NOW = "2026-12-24T09:30:00Z";

export interface BoardTask {
  readonly id: number;
  readonly project: TaskProject;
  readonly number: number;
  readonly title: string;
  readonly lane: BoardLane;
  readonly status: string;
  /** The machine the task runs on; Backlog and To do tasks have none yet. */
  readonly node?: string;
  readonly pr: number | null;
  /** The task's instance and its branch, both with the name Orbit generates. */
  readonly workspace?: string;
  readonly branch?: string;
  /** Agent time and tokens spent so far. */
  readonly agent_minutes?: number;
  readonly tokens?: number;
  /** Lines added and deleted, for a task without a linked pull request record. */
  readonly diff?: { readonly added: number; readonly removed: number };
  readonly brief: string;
  readonly objectives: readonly TaskObjective[];
  readonly agents: readonly TaskAgent[];
  /** The agents and the review are done; the task waits for its pull request's checks while they
   *  are pending or failing (`checks`), or for the merge once they pass (`merge`). */
  readonly waitingOn?: "checks" | "merge";
  /** The task needs a person: an agent asked a question. */
  readonly attention?: string;
  /** A real error a person must triage, in plain words: a short cause and, when there is one, the
   *  explanation. Never an internal key, and nothing Orbit handles by itself (merge conflicts, a
   *  merge that is not ready, checks running or being repaired, waiting for a slot, waking). */
  readonly error?: { readonly cause: string; readonly detail?: string };
  /** `hub.instance_state` when it is not the State inspector's switch or plain awake. */
  readonly instance?: InstanceState;
  readonly created_at: string;
  /** When the task moved to To do. */
  readonly todo_at?: string;
  readonly started_at?: string;
  readonly merged_at?: string;
  /** When a task that changes no code finished; a coding task ends at `merged_at`. */
  readonly completed_at?: string;
  readonly failed_at?: string;
  /** `false` for a task that changes no code, such as research or an audit with a report: it has
   *  no branch, pull request, line diff, checks or merge. */
  readonly changesCode?: false;
}

export const taskKey = (task: Pick<BoardTask, "project" | "number">) =>
  `${PROJECT_CODES[task.project]}-${task.number}`;

export const checkedCount = (task: Pick<BoardTask, "objectives">) =>
  task.objectives.filter((objective) => objective.checked).length;

/** The compact count for tokens and line diffs: `832`, `2.2K`, `999.9K`, `1.4M`, `2K`.
 *  At most one decimal, rounded down, without a trailing `.0`. Tooltips give the exact number. */
export function formatCount(value: number) {
  const n = Math.max(0, Math.floor(value));
  if (n < 1_000) return String(n);
  const [unit, suffix] = n < 1_000_000 ? [1_000, "K"] : [1_000_000, "M"];
  const tenths = Math.floor(n / (unit / 10));
  return (tenths % 10 ? (tenths / 10).toFixed(1) : String(tenths / 10)) + suffix;
}

/** The task's linked pull request, as the Pull requests panel opens it (`repo#number`). */
export function taskPullRequest(task: BoardTask) {
  if (task.pr === null) return undefined;
  const record = requests.find((pr) => pr.number === task.pr);
  // A pull request the preview has no record of opens the panel's "unavailable" page.
  if (!record) return { id: String(task.pr), number: task.pr, state: "open" as const, checks: "", queue: undefined };
  const state =
    record.state === "Merged"
      ? ("merged" as const)
      : record.state === "Closed"
        ? ("closed" as const)
        : ("open" as const);
  const queue = (record as { queue?: number }).queue;
  return { id: `${record.repo}#${record.number}`, number: record.number, state, checks: record.checks, queue };
}

/** Lines added and deleted: the linked pull request's record, else the task's own count. */
export function taskChanges(task: BoardTask): { added: number; removed: number } | undefined {
  const record = task.pr === null ? undefined : requests.find((pr) => pr.number === task.pr);
  return record ? { added: record.added, removed: record.removed } : task.diff;
}

/** One compact format for card durations: `12m`, `3h 20m`, `2d 4h`. */
export function formatDuration(minutes: number) {
  const m = Math.max(1, Math.round(minutes));
  if (m < 60) return `${m}m`;
  if (m < 24 * 60) return m % 60 ? `${Math.floor(m / 60)}h ${m % 60}m` : `${m / 60}h`;
  const hours = Math.floor((m % (24 * 60)) / 60);
  return `${Math.floor(m / (24 * 60))}d` + (hours ? ` ${hours}h` : "");
}
const minutesBetween = (from: string, to: string) => (Date.parse(to) - Date.parse(from)) / 60_000;

/** What the card's top-right duration measures in each lane, from the task's timestamps. */
export function cardDuration(task: BoardTask): { value: string; label: string } {
  const since = (from: string) => formatDuration(minutesBetween(from, BOARD_NOW));
  switch (task.lane) {
    case "Backlog": {
      const value = since(task.created_at);
      return { value, label: `Created ${value} ago` };
    }
    case "To do": {
      const value = since(task.todo_at ?? task.created_at);
      return { value, label: `In To do for ${value}` };
    }
    case "In progress": {
      // Review, checks and sleep do not reset it.
      const value = since(task.started_at ?? task.created_at);
      return { value, label: `In progress for ${value}` };
    }
    case "Done": {
      // A fixed total from start to merge, or to completion for a task without code; a failed
      // task counts to its failure.
      const completed = task.merged_at ?? task.completed_at;
      const end = completed ?? task.failed_at ?? BOARD_NOW;
      const value = formatDuration(minutesBetween(task.started_at ?? task.created_at, end));
      return { value, label: completed ? `Completed in ${value}` : `Failed after ${value}` };
    }
  }
}

const objectives = (
  ...items: readonly [id: string, title: string, checked: boolean, extra?: Pick<TaskObjective, "area" | "verify_note">][]
): TaskObjective[] =>
  items.map(([id, title, checked, extra], index) => ({ id, position: index + 1, title, checked, ...extra }));

const implementer = (state: TaskAgent["state"], model = "Codex 5.5"): TaskAgent => ({
  role: "Implementer",
  provider: "codex",
  model,
  state,
  assignment: "Implement the brief",
});
const reviewer = (state: TaskAgent["state"], assignment = "Review the pull request"): TaskAgent => ({
  role: "Reviewer",
  provider: "claudeAgent",
  model: "Claude Opus 5.5",
  state,
  assignment,
});

// Conn work lives in the Orbit project. Per-project numbers follow database order.
export const BOARD_TASKS: readonly BoardTask[] = [
  {
    id: 482,
    created_at: "2026-12-22T01:30:00Z",
    todo_at: "2026-12-22T03:30:00Z",
    started_at: "2026-12-24T08:38:00Z",
    project: "Orbit",
    number: 291,
    title: "Image attachments in the composer",
    lane: "In progress",
    status: "In progress",
    node: "node-1",
    pr: 1931,
    agent_minutes: 52,
    tokens: 1_820_000,
    workspace: generatedName(482),
    branch: generatedName(482),
    brief:
      "Let users attach images to a message in the composer on desktop and iOS.\n\n## Outcome\nA user can paste, drop or pick an image. It appears as a chip above the input and travels with the message to providers that accept images.\n\n## Constraints\n- Check the selected model’s image limits before upload.\n- Keep the input responsive while generating thumbnails.\n- Keep attachments with the draft when switching threads.",
    objectives: objectives(
      ["upload-limits", "The composer knows each provider’s size, type and model limits", true, {
        area: "server",
        verify_note: "Attach a 25 MB PNG for a model that takes 20 MB: the chip names the limit.",
      }],
      ["attachment-chips", "Attached images show as chips with a thumbnail, filename and remove button", false, {
        area: "composer",
        verify_note: "Remove a chip with the keyboard: focus stays in the input.",
      }],
      ["paste-and-drop", "Pasted and dropped images join the current draft", false, { area: "composer" }],
      ["ios-photo-picker", "The iOS photo picker adds images to the same draft", false, { area: "ios" }],
    ),
    agents: [implementer("Idle"), reviewer("Working")],
  },
  {
    id: 479,
    created_at: "2026-12-21T04:30:00Z",
    todo_at: "2026-12-21T09:30:00Z",
    started_at: "2026-12-24T09:18:00Z",
    project: "Orbit",
    number: 289,
    title: "Paste performance in long threads",
    lane: "In progress",
    status: "In progress",
    node: "node-1",
    pr: 1928,
    agent_minutes: 12,
    tokens: 310_000,
    workspace: generatedName(479),
    branch: generatedName(479),
    brief:
      "Pasting into a long thread stalls the composer. Find the slow call and keep paste under one frame.",
    objectives: objectives(
      ["blocking-call", "An input trace names the call that blocks paste", true, { area: "composer" }],
      ["deferred-draft", "Draft persistence runs after the frame that shows the paste", false, { area: "composer" }],
      ["one-frame-paste", "Paste in a 2,000-message thread stays under one frame", false, {
        verify_note: "Compare input latency in the same thread before and after the fix.",
      }],
    ),
    agents: [implementer("Working")],
  },
  {
    id: 476,
    created_at: "2026-12-20T08:30:00Z",
    todo_at: "2026-12-20T09:30:00Z",
    started_at: "2026-12-24T07:18:00Z",
    project: "Orbit",
    number: 287,
    title: "Fix TLS renewal",
    lane: "In progress",
    status: "In progress",
    node: "node-2",
    pr: 4890,
    agent_minutes: 38,
    tokens: 640_000,
    workspace: generatedName(476),
    branch: generatedName(476),
    brief:
      "Renew the Hub certificate before expiry and verify the renewed certificate on the serving node.",
    objectives: objectives(
      ["renew-before-expiry", "The Hub renews its certificate before the current one expires", true, {
        area: "hub",
      }],
      ["served-expiry", "The serving node presents the renewed certificate", true, {
        area: "hub",
        verify_note: "Read the certificate the Hub serves and compare its expiry date.",
      }],
    ),
    agents: [implementer("Done")],
    waitingOn: "checks",
  },
  // A merge conflict Orbit is repairing: just Working, no error line.
  {
    id: 481,
    created_at: "2026-12-21T14:00:00Z",
    todo_at: "2026-12-21T15:00:00Z",
    started_at: "2026-12-23T22:40:00Z",
    project: "Orbit",
    number: 290,
    title: "Restore the last open thread on launch",
    lane: "In progress",
    status: "In progress",
    node: "node-2",
    pr: 4882,
    agent_minutes: 58,
    tokens: 1_340_000,
    workspace: generatedName(481),
    branch: generatedName(481),
    brief: "Reopen the thread a user had open when the desktop app quit, scrolled to where they left it.",
    objectives: objectives(
      ["reopen", "The last open thread reopens on launch", true, { area: "desktop" }],
      ["scroll", "It opens at the saved scroll position", true, { area: "desktop" }],
      ["missing", "A deleted thread opens the thread list instead", false, { area: "desktop" }],
    ),
    agents: [
      { ...implementer("Working"), assignment: "Resolve the merge conflict with main" },
      reviewer("Done"),
    ],
  },
  // Real errors a person must triage: the red failed badge and a plain-words line.
  {
    id: 487,
    created_at: "2026-12-23T02:00:00Z",
    todo_at: "2026-12-23T03:00:00Z",
    started_at: "2026-12-23T05:30:00Z",
    project: "Orbit",
    number: 294,
    title: "Collapse repeated tool calls in the timeline",
    lane: "In progress",
    status: "In progress",
    node: "node-1",
    pr: 4871,
    agent_minutes: 146,
    tokens: 3_420_000,
    workspace: generatedName(487),
    branch: generatedName(487),
    brief: "Group runs of the same tool call into one row that expands, so long turns stay readable.",
    objectives: objectives(
      ["group", "Three or more identical tool calls in a row show as one group", true, { area: "timeline" }],
      ["expand", "The group expands to every call and its output", true, { area: "timeline" }],
      ["failures", "A failing call inside a group stays visible without expanding it", false, {
        area: "timeline",
        verify_note: "Make the second of five calls fail; its error shows on the collapsed row.",
      }],
    ),
    agents: [implementer("Idle"), reviewer("Done")],
    error: {
      cause: "Review limit reached",
      detail:
        "The reviewer still asks for changes after 3 rounds: a failing call inside a collapsed group stays hidden, and the last two fixes moved the problem instead of solving it. Start the task again with guidance, or take it over.",
    },
  },
  {
    id: 489,
    created_at: "2026-12-23T07:40:00Z",
    todo_at: "2026-12-23T08:10:00Z",
    started_at: "2026-12-24T01:15:00Z",
    project: "Orbit",
    number: 295,
    title: "Show each node’s uptime in Devices",
    lane: "In progress",
    status: "In progress",
    node: "node-2",
    pr: 4874,
    agent_minutes: 37,
    tokens: 860_000,
    workspace: generatedName(489),
    branch: generatedName(489),
    brief: "Show how long each node has been up on its Devices card.",
    objectives: objectives(
      ["uptime", "Each node card shows its uptime", true, { area: "devices" }],
      ["offline", "An offline node shows when it was last seen instead", true, { area: "devices" }],
    ),
    agents: [implementer("Idle"), reviewer("Idle")],
    instance: "asleep",
    error: { cause: "Instance could not wake" },
  },
  // Checks passed; it waits for the merge.
  {
    id: 491,
    created_at: "2026-12-23T13:20:00Z",
    todo_at: "2026-12-23T13:40:00Z",
    started_at: "2026-12-23T20:05:00Z",
    project: "Orbit",
    number: 296,
    title: "Offer Retry on a failed deploy",
    lane: "In progress",
    status: "In progress",
    node: "node-1",
    pr: 4879,
    agent_minutes: 49,
    tokens: 1_120_000,
    workspace: generatedName(491),
    branch: generatedName(491),
    brief: "Let a person retry a failed deploy from its task without starting the task again.",
    objectives: objectives(
      ["retry", "A failed deploy offers Retry", true, { area: "deploy" }],
      ["once", "A retry runs the deploy step once", true, { area: "deploy" }],
    ),
    agents: [implementer("Done"), reviewer("Done")],
    waitingOn: "merge",
  },
  {
    id: 471,
    created_at: "2026-12-17T11:30:00Z",
    todo_at: "2026-12-17T13:30:00Z",
    started_at: "2026-12-24T08:06:00Z",
    project: "Orbit",
    number: 284,
    title:
      "Show the agent's last message above the question so the user has the context to pick the right answer",
    lane: "In progress",
    status: "In progress",
    node: "node-1",
    pr: 1924,
    agent_minutes: 66,
    tokens: 2_300_000,
    workspace: generatedName(471),
    branch: generatedName(471),
    brief:
      "Keep the agent’s last message visible when a question opens so the user can read the context before choosing an answer.",
    objectives: objectives(
      ["preceding-message", "The question shows the agent’s last message above the choices", true, { area: "composer" }],
      ["latest-response", "The context is the response right before the question", true, { area: "composer" }],
      ["standalone-question", "A question without a preceding message stays compact", true, { area: "composer" }],
      ["long-context", "The answer choices stay reachable under long context", false, {
        area: "composer",
        verify_note: "Open a question after a 3,000-word reply in a 900px window.",
      }],
      ["both-themes", "The question reads well in light and dark", false],
    ),
    agents: [implementer("Working")],
  },
  {
    id: 468,
    created_at: "2026-12-16T03:30:00Z",
    todo_at: "2026-12-16T04:30:00Z",
    started_at: "2026-12-16T10:30:00Z",
    failed_at: "2026-12-16T12:35:00Z",
    project: "Orbit",
    number: 281,
    title: "Retry the deploy step when the node is waking",
    lane: "Done",
    status: "Failed",
    node: "ci-runner-1",
    pr: null,
    agent_minutes: 41,
    tokens: 1_260_000,
    diff: { added: 18, removed: 2 },
    workspace: generatedName(468),
    branch: generatedName(468),
    brief:
      "Retry deployment after a sleeping node becomes ready. The last attempt ended before the node accepted a connection.",
    objectives: objectives(
      ["wait-for-readiness", "The deploy waits for the node’s first successful readiness check", false, {
        area: "deploy",
      }],
      ["retry-when-ready", "The deploy retries once the node accepts work", false, { area: "deploy" }],
      ["sleeping-node", "A deploy to a sleeping node succeeds end to end", false, {
        verify_note: "Put the node to sleep, then start a deploy.",
      }],
    ),
    agents: [implementer("Failed")],
    error: {
      cause: "Deploy step failed",
      detail: "The node did not accept a connection before the deploy timed out.",
    },
  },
  {
    id: 465,
    created_at: "2026-12-15T13:30:00Z",
    todo_at: "2026-12-15T14:30:00Z",
    started_at: "2026-12-16T07:30:00Z",
    merged_at: "2026-12-16T09:17:00Z",
    project: "Atlas",
    number: 14,
    title: "Map view",
    lane: "Done",
    status: "Completed",
    node: "node-1",
    pr: 211,
    agent_minutes: 47,
    tokens: 1_100_000,
    workspace: generatedName(465),
    branch: generatedName(465),
    brief: "Show the household inventory on a map and open the items stored at a selected location.",
    objectives: objectives(
      ["load-locations", "Every storage location appears on the map", true, { area: "map" }],
      ["group-pins", "Items at one location share a pin", true, { area: "map" }],
      ["location-items", "Selecting a pin lists the items stored there", true, { area: "map" }],
      ["back-to-list", "Back returns from a location to the inventory list", true, { area: "navigation" }],
    ),
    agents: [implementer("Done")],
  },
  // Its pull request is second in the merge queue.
  {
    id: 494,
    created_at: "2026-12-23T18:10:00Z",
    todo_at: "2026-12-23T18:20:00Z",
    started_at: "2026-12-24T04:05:00Z",
    project: "Orbit",
    number: 297,
    title: "Name the node in every failed deploy",
    lane: "In progress",
    status: "In progress",
    node: "node-2",
    pr: 4887,
    agent_minutes: 27,
    tokens: 610_000,
    workspace: generatedName(494),
    branch: generatedName(494),
    brief: "A failed deploy only says that it failed. Name the node, so a person knows where to look.",
    objectives: objectives(
      ["name", "A failed deploy names its node", true, { area: "deploy" }],
      ["log", "The task’s evidence names it too", true, { area: "deploy" }],
    ),
    agents: [implementer("Done"), reviewer("Done")],
    waitingOn: "merge",
  },
  // A small change that merged without a review.
  {
    id: 464,
    created_at: "2026-12-15T12:10:00Z",
    todo_at: "2026-12-15T12:20:00Z",
    started_at: "2026-12-15T13:05:00Z",
    merged_at: "2026-12-15T13:31:00Z",
    project: "Orbit",
    number: 279,
    title: "Correct the retry steps in the task guide",
    lane: "Done",
    status: "Completed",
    node: "node-2",
    pr: 4840,
    agent_minutes: 9,
    tokens: 180_000,
    workspace: generatedName(464),
    branch: generatedName(464),
    brief: "The task guide still says to start a failed task again. Describe Retry instead.",
    objectives: objectives(["retry-steps", "The guide describes Retry for a failed task", true, { area: "docs" }]),
    agents: [implementer("Done")],
  },
  {
    id: 459,
    created_at: "2026-12-15T05:30:00Z",
    todo_at: "2026-12-15T09:30:00Z",
    started_at: "2026-12-24T08:20:00Z",
    project: "Ledger",
    number: 38,
    title: "Sync conflict banner: keep both copies, and explain which device wrote the newer one",
    lane: "In progress",
    status: "In progress",
    node: "node-2",
    pr: null,
    agent_minutes: 31,
    tokens: 520_000,
    diff: { added: 131, removed: 44 },
    workspace: generatedName(459),
    branch: generatedName(459),
    brief:
      "Preserve both edits after a sync conflict and identify the device that wrote each copy.",
    objectives: objectives(
      ["keep-both", "Both versions survive a sync conflict as recoverable records", true, { area: "sync" }],
      ["newer-edit", "The banner names the device and time of the newer edit", false, { area: "banner" }],
    ),
    agents: [implementer("Idle")],
    attention: "the implementer asked which device name the banner should show",
  },
  {
    id: 474,
    created_at: "2026-12-19T03:30:00Z",
    todo_at: "2026-12-24T06:10:00Z",
    project: "Orbit",
    number: 286,
    title: "Restore desktop tabs after restart",
    lane: "To do",
    status: "To do",
    pr: null,
    brief: "Reopen the preview tabs a user had open when the desktop app restarts.",
    objectives: objectives(
      ["save-tabs", "Open preview tabs are saved per window", false, { area: "desktop" }],
      ["reopen-tabs", "Saved tabs reopen before the first paint after a restart", false, { area: "desktop" }],
    ),
    agents: [],
  },
  {
    id: 486,
    created_at: "2026-12-23T00:30:00Z",
    todo_at: "2026-12-23T07:30:00Z",
    project: "Mission Control",
    number: 64,
    title: "Show each node’s free disk in the instance list",
    lane: "To do",
    status: "To do",
    pr: null,
    brief: "Show how much disk each node has left, next to its instances, so a full node is easy to spot.",
    objectives: objectives(
      ["free-disk", "Each node row shows its free disk", false, { area: "instances" }],
      ["low-disk", "A node under its disk floor says so in words, not only in color", false, { area: "instances" }],
      ["live-figure", "The figure updates without reloading the page", false],
    ),
    agents: [],
  },
  {
    id: 500,
    created_at: "2026-12-24T08:52:00Z",
    project: "Orbit",
    number: 302,
    title: "Drop images from Finder onto a thread",
    lane: "Backlog",
    status: "Backlog",
    pr: null,
    brief: "Dropping image files anywhere on a thread attaches them to the draft.",
    objectives: objectives(
      ["drop-anywhere", "Images dropped anywhere on a thread attach to its draft", false, { area: "desktop" }],
      ["non-image", "Dropping a file that is not an image explains why it was not attached", false, {
        area: "desktop",
      }],
    ),
    agents: [],
  },
  {
    id: 495,
    created_at: "2026-12-24T03:15:00Z",
    project: "Lumen",
    number: 41,
    title: "Rank recent memories above older matches",
    lane: "Backlog",
    status: "Backlog",
    pr: null,
    brief: "When two memories match a query equally well, show the more recent one first.",
    objectives: objectives(
      ["recency-rank", "Equal matches sort newest first", false, { area: "search" }],
      ["explain-rank", "Each result shows when it was written", false, { area: "search" }],
    ),
    agents: [],
  },
  {
    id: 470,
    created_at: "2026-12-17T07:30:00Z",
    todo_at: "2026-12-18T09:30:00Z",
    started_at: "2026-12-22T05:30:00Z",
    project: "Orbit",
    number: 283,
    title: "Thread search across environments",
    lane: "In progress",
    status: "In progress",
    node: "node-1",
    pr: null,
    agent_minutes: 167,
    tokens: 4_600_000,
    diff: { added: 486, removed: 97 },
    workspace: generatedName(470),
    branch: generatedName(470),
    brief:
      "Search connected environments and open a matching thread.\n\n## Outcome\nOne search box finds threads in every connected environment. Picking a result opens the thread in its own environment.\n\n## Constraints\n- Keep results responsive while an environment is slow or offline.\n- Show which environment each match comes from.",
    objectives: objectives(
      ["index-per-environment", "Each environment keeps its own search index", true, {
        area: "server",
        verify_note: "Take one environment offline: the others still answer.",
      }],
      ["merged-results", "Matches from every environment merge into one ranked list", true, { area: "sidebar" }],
      ["jump-to-match", "Picking a result opens the thread at the matching message", false, { area: "sidebar" }],
    ),
    agents: [implementer("Idle", "GPT-5.5 Codex"), reviewer("Working")],
  },
  {
    id: 490,
    created_at: "2026-12-23T11:30:00Z",
    todo_at: "2026-12-23T12:30:00Z",
    started_at: "2026-12-24T03:50:00Z",
    project: "Quill",
    number: 23,
    title: "Keep remarks pinned to their element after a layout change",
    lane: "In progress",
    status: "In progress",
    node: "node-2",
    pr: null,
    agent_minutes: 96,
    tokens: 2_900_000,
    diff: { added: 1460, removed: 312 },
    workspace: generatedName(490),
    branch: generatedName(490),
    brief: "A remark stays on the element it describes when the page reflows or the window resizes.",
    objectives: objectives(
      ["reflow", "A remark follows its element when the page reflows", true, { area: "overlay" }],
      ["resize", "A remark follows its element when the window resizes", true, { area: "overlay" }],
      ["missing-element", "A remark whose element is gone says so", true, {
        verify_note: "Delete the element in devtools, then reopen the remark.",
      }],
    ),
    agents: [implementer("Done"), reviewer("Working")],
  },
  // Long values for the card's bottom line: 12/14 · #4867 · 12.4M · +2.3K −1.1K.
  {
    id: 485,
    created_at: "2026-12-22T20:00:00Z",
    todo_at: "2026-12-22T21:00:00Z",
    started_at: "2026-12-23T03:10:00Z",
    project: "Orbit",
    number: 293,
    title: "Move task receipts to the objective evidence format",
    lane: "In progress",
    status: "In progress",
    node: "ci-runner-europe-west-12",
    pr: 4867,
    agent_minutes: 412,
    tokens: 12_400_000,
    workspace: generatedName(485),
    branch: generatedName(485),
    brief:
      "Receipts report evidence per objective instead of per step. Keep reading old receipts until every task instance writes the new format.",
    objectives: objectives(
      ["schema", "The receipt schema carries evidence per objective", true, { area: "hub" }],
      ["validate", "The Hub rejects evidence for an unknown objective", true, { area: "hub" }],
      ["old-receipts", "Old receipts still parse", true, { area: "hub" }],
      ["agent-writes", "Agents write the new format", true, { area: "agent" }],
      ["mail", "Receipt mail lists evidence under each objective", true, { area: "mail" }],
      ["api", "The tasks API returns evidence with each objective", true, { area: "api" }],
      ["openapi", "The OpenAPI document describes the new fields", true, { area: "api" }],
      ["detail", "The task detail page shows each objective’s evidence", true, { area: "panel" }],
      ["checked-only", "Only an accepted delivery checks an objective", true, { area: "hub" }],
      ["migrate", "Stored receipts migrate without downtime", true, { area: "store" }],
      ["metrics", "Delivery metrics count objectives, not steps", true, { area: "metrics" }],
      ["docs", "The task guide explains objective evidence", true, { area: "docs" }],
      ["fan-out", "A fan-out proof run passes on every node", false, { area: "proof" }],
      ["remove-old", "The old receipt writer is removed", false, { area: "agent" }],
    ),
    agents: [implementer("Working"), reviewer("Idle")],
  },
  // Contradicts itself, as the shipped panel can: it runs again after a failed review while its
  // checks passed and its pull request is open. `missionControlTasks.ts` holds the rest.
  {
    id: 503,
    created_at: "2026-12-24T06:02:00Z",
    todo_at: "2026-12-24T06:10:00Z",
    started_at: "2026-12-24T07:21:00Z",
    project: "Orbit",
    number: 303,
    title: "Keep a task’s card in its lane while its checks run again",
    lane: "In progress",
    status: "Working",
    node: "node-2",
    pr: 4893,
    agent_minutes: 118,
    tokens: 4_100_000,
    workspace: generatedName(503),
    branch: generatedName(503),
    brief:
      "A rerun of a task’s checks moves its card out of In progress and back again. Keep the card where it is until the task itself moves.\n\n## Outcome\nA card changes lanes only when its task does.\n\n## Constraints\n- Compute the lane in one place, in the Hub.\n- Remove the old lane resolver with its fixtures.",
    objectives: objectives(
      ["one-lane", "The Hub reports one lane per task", true, { area: "hub" }],
      ["rerun", "A rerun of the checks keeps the card in its lane", true, {
        area: "board",
        verify_note: "Rerun a finished check on an open pull request and watch the board.",
      }],
    ),
    agents: [
      { ...implementer("Working"), provider: "claudeAgent", model: "claude-opus-5-6" },
      { ...reviewer("Done"), provider: "codex", model: "gpt-6.3-astra" },
    ],
  },
  // A full To do lane, to check that lanes scroll without a visible scrollbar.
  {
    id: 473,
    created_at: "2026-12-18T16:20:00Z",
    todo_at: "2026-12-23T15:05:00Z",
    project: "Orbit",
    number: 285,
    title: "Show the pull request’s check summary on the task detail page",
    lane: "To do",
    status: "To do",
    pr: null,
    brief: "Name each failing check and link to its log from the task.",
    objectives: objectives(
      ["check-names", "Each check shows its name and state", false, { area: "detail" }],
      ["check-logs", "A failing check links to its log", false, { area: "detail" }],
    ),
    agents: [],
  },
  {
    id: 478,
    created_at: "2026-12-20T19:45:00Z",
    todo_at: "2026-12-24T01:40:00Z",
    project: "Orbit",
    number: 288,
    title: "Explain a failed wake in the task’s attention notice",
    lane: "To do",
    status: "To do",
    pr: null,
    brief: "When a sleeping instance cannot wake, say why and what starts it again.",
    objectives: objectives(
      ["wake-reason", "The notice names why the instance did not wake", false, { area: "attention" }],
      ["wake-retry", "The notice offers to start the task again", false, { area: "attention" }],
      ["wake-docs", "The task guide describes a failed wake", false, { area: "docs" }],
    ),
    agents: [],
  },
  {
    id: 484,
    created_at: "2026-12-22T10:00:00Z",
    todo_at: "2026-12-22T11:00:00Z",
    project: "Orbit",
    number: 292,
    title: "Retry a stuck receipt from the task menu",
    lane: "To do",
    status: "To do",
    pr: null,
    brief: "Let a user resend a delivery receipt that Orbit never acknowledged.",
    objectives: objectives(
      ["retry-item", "The task menu offers Retry receipt while a receipt is unacknowledged", false, {
        area: "menu",
      }],
      ["retry-once", "A retried receipt is delivered once", false, { area: "server" }],
    ),
    agents: [],
  },
  {
    id: 488,
    created_at: "2026-12-23T04:10:00Z",
    todo_at: "2026-12-23T09:00:00Z",
    project: "Ledger",
    number: 39,
    title: "Export a ledger as an encrypted archive",
    lane: "To do",
    status: "To do",
    pr: null,
    brief: "Write every record and attachment to one archive that only the ledger key opens.",
    objectives: objectives(
      ["archive", "Export writes one encrypted archive", false, { area: "export" }],
      ["restore", "The archive restores into an empty ledger", false, { area: "export" }],
      ["wrong-key", "A wrong key fails without revealing record names", false, { area: "export" }],
    ),
    agents: [],
  },
  {
    id: 492,
    created_at: "2026-12-23T16:00:00Z",
    todo_at: "2026-12-23T18:30:00Z",
    project: "Atlas",
    number: 15,
    title: "Show opening hours on a place’s details",
    lane: "To do",
    status: "To do",
    pr: null,
    brief: "Show today’s opening hours first and the rest of the week below.",
    objectives: objectives(
      ["today", "Today’s hours show first", false, { area: "details" }],
      ["closed-now", "A closed place says when it opens next", false, { area: "details" }],
    ),
    agents: [],
  },
  {
    id: 493,
    created_at: "2026-12-23T19:20:00Z",
    todo_at: "2026-12-24T09:21:00Z",
    project: "Mission Control",
    number: 65,
    title: "Filter the instance list by node",
    lane: "To do",
    status: "To do",
    pr: null,
    brief: "Pick one or more nodes to show only their instances.",
    objectives: objectives(
      ["node-filter", "The list filters by one or more nodes", false, { area: "instances" }],
      ["filter-url", "The filter survives a reload", false, { area: "instances" }],
    ),
    agents: [],
  },
  // Tasks that change no code: an audit still running and finished research, each with a report.
  {
    id: 466,
    created_at: "2026-12-15T22:10:00Z",
    todo_at: "2026-12-16T08:00:00Z",
    started_at: "2026-12-24T06:35:00Z",
    project: "Orbit",
    number: 280,
    title: "Audit disk usage on every node and recommend what to clean",
    lane: "In progress",
    status: "In progress",
    node: "node-1",
    pr: null,
    changesCode: false,
    agent_minutes: 44,
    tokens: 940_000,
    workspace: generatedName(466),
    brief:
      "Measure what fills each node’s disk and write a report that ranks what can be removed safely.\n\n## Outcome\nOne report per fleet: free space per node, the largest directories, and a cleanup list with the space each step frees.\n\n## Constraints\n- Read only: change nothing on the nodes.\n- Leave shared build caches and other checkouts’ targets alone.",
    objectives: objectives(
      ["per-node", "The report lists free space on every node", true, { area: "report" }],
      ["largest", "It names the ten largest directories per node", true, { area: "report" }],
      ["cleanup", "Each cleanup step says how much space it frees and whether it is safe", false, {
        area: "report",
      }],
      ["owners", "Each step names who owns the data it removes", false, {
        verify_note: "Spot-check three steps against the node’s checkouts.",
      }],
    ),
    agents: [implementer("Working")],
  },
  {
    id: 462,
    created_at: "2026-12-15T09:40:00Z",
    todo_at: "2026-12-15T10:00:00Z",
    started_at: "2026-12-15T10:20:00Z",
    completed_at: "2026-12-15T11:32:00Z",
    project: "Lumen",
    number: 39,
    title: "Research how memory tools weigh recency against relevance",
    lane: "Done",
    status: "Completed",
    node: "node-2",
    pr: null,
    changesCode: false,
    agent_minutes: 54,
    tokens: 1_460_000,
    workspace: generatedName(462),
    brief:
      "Compare how memory and search tools rank a recent match against an older, closer one, and recommend a rule for Lumen.\n\n## Outcome\nA short report with each tool’s rule, an example query, and one recommended rule with its trade-offs.",
    objectives: objectives(
      ["survey", "The report compares at least five tools’ ranking rules", true, { area: "report" }],
      ["examples", "Each rule has an example query and its result order", true, { area: "report" }],
      ["recommendation", "It recommends one rule for Lumen and names its trade-offs", true, {
        area: "report",
      }],
      ["sources", "Every claim links to its source", true, {
        verify_note: "Open three links and check they support the claim.",
      }],
    ),
    agents: [implementer("Done"), reviewer("Done", "Review the report")],
  },
];

export const findTask = (id: number) => BOARD_TASKS.find((task) => task.id === id);
