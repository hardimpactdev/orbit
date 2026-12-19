// Dev-only fixture: every status indicator at once, without live data. `main.tsx` loads it only
// when `import.meta.env.DEV` and `?fixture=status`; production builds drop it. Add `&theme=light`
// for the light palette and `&task=<id>` (or click a card) to pick the detail shown below.

import { useState } from "react";
import { applyTheme } from "@/bridge";
import { Board } from "@/components/Board";
import { TaskDetailView } from "@/components/TaskDetailView";
import { DEFAULT_BOARD_SETTINGS } from "@/lib/board";
import { decodeTaskDetail, decodeTaskRow } from "@/lib/omega";
import type { TaskDetail, TaskSummary } from "@/types";

const params = new URLSearchParams(window.location.search);

// T3 Code Light roles (`conn-theme/src/palette_data.rs`), as the host would push them.
const LIGHT_VARS: Record<string, string> = {
  background: "#ffffff",
  foreground: "#27272a",
  muted: "#fafafa",
  "muted-foreground": "#71717b",
  card: "#fcfcfc",
  "card-foreground": "#27272a",
  popover: "#ffffff",
  "popover-foreground": "#27272a",
  secondary: "#fafafa",
  "secondary-foreground": "#27272a",
  border: "#e4e4e7",
  ring: "#1b4ed8",
  primary: "#1b4ed8",
  "primary-foreground": "#ffffff",
  accent: "#f4f4f5",
  "accent-foreground": "#18181b",
  destructive: "#fb2c36",
  "destructive-foreground": "#c10007",
  warning: "#fe9a00",
  "warning-foreground": "#bb4d00",
  success: "oklch(69.6% 0.17 162.48)",
  "success-foreground": "oklch(50.8% 0.118 165.612)",
  info: "oklch(62.3% 0.214 259.815)",
  "info-foreground": "oklch(48.8% 0.243 264.376)",
  "code-background": "#fafafa",
  "shell-field": "#ffffff",
  "shell-control": "#f4f4f5",
  "shell-divider": "#e4e4e7",
};

if (params.get("theme") === "light") applyTheme({ appearance: "light", vars: LIGHT_VARS });

const NOW = Date.now();
const ago = (minutes: number) => new Date(NOW - minutes * 60_000).toISOString();
const project = { id: 1, slug: "conn", name: "Conn" };
const pr = (number: number, extra: Record<string, unknown> = {}) => ({
  number,
  url: `https://github.com/hardimpactdev/orbit/pull/${number}`,
  commit: "0123abc",
  ...extra,
});

/** Rows as Orbit's Hub returns them (`{ reason, message }` attention, a PR without a state). */
const RAW_TASKS: Record<string, unknown>[] = [
  { id: 101, title: "Backlog: sketch the merge view", status: "backlog" },
  { id: 102, title: "To do: tidy the lane header", status: "todo" },
  {
    id: 103,
    title: "To do, queued for an Instance",
    status: "todo",
    start_waiting: { code: "node_capacity", message: "Waiting for a free node", position: 2 },
  },
  { id: 104, title: "Working: implementer on it", status: "running" },
  { id: 105, title: "Working: reviewer on it", status: "reviewing" },
  {
    id: 106,
    title: "Question: agent asks which API to use",
    status: "running",
    attention: { reason: "agent_question", message: "REST or GraphQL?", since: ago(4) },
  },
  {
    id: 107,
    title: "Approval: agent asks to run a command",
    status: "running",
    attention: { reason: "approval", message: "rm -rf build", since: ago(2) },
  },
  { id: 108, title: "Waiting for review, PR not published yet", status: "waiting_for_review" },
  { id: 109, title: "Pull request open, checks running", status: "waiting_for_review", pull_request: pr(4242) },
  {
    id: 110,
    title: "CI failed three rounds",
    status: "waiting_for_review",
    pull_request: pr(4243),
    attention: { reason: "check_failed", message: "lint failed", since: ago(30) },
  },
  {
    id: 111,
    title: "Publishing failed",
    status: "waiting_for_review",
    attention: { reason: "publish_failed", message: "GitHub 502", since: ago(12) },
  },
  { id: 112, title: "Failed task", status: "failed" },
  { id: 113, title: "Done: merged", status: "completed", pull_request: pr(4200, { state: "merged" }) },
  { id: 114, title: "Cancelled task", status: "cancelled" },
  {
    id: 115,
    title: "Sleeping: implementer paused, instance asleep",
    status: "running",
    hub: { power: "asleep", setup: "ready", station: "unavailable", instance_state: "asleep", instance_id: 915, available_actions: ["wake", "cancel"] },
  },
  {
    id: 116,
    title: "Blocked: review limit reached",
    status: "running",
    attention: { reason: "review_limit", message: "Changes requested three times", since: ago(40) },
    hub: { power: "awake", setup: "ready", station: "usable", instance_state: "awake", instance_id: 916, available_actions: ["start", "cancel"] },
  },
  {
    id: 117,
    title: "Waiting: node offline",
    status: "running",
    attention: { reason: "node_offline", message: "beast stopped answering", since: ago(6) },
    hub: { power: "unknown", setup: "unknown", station: "unknown", instance_state: "unknown", instance_id: null, available_actions: [] },
  },
  {
    id: 118,
    title: "Backlog: brief not ready",
    status: "backlog",
    todo_readiness: { ready: false, issues: [{ code: "tasks.brief_invalid", message: "The brief has no Problem section." }] },
    hub: { power: "unknown", setup: "unknown", station: "unknown", instance_state: "unassigned", instance_id: null, available_actions: [] },
  },
  {
    id: 119,
    title: "Merge refused",
    status: "waiting_for_review",
    pull_request: pr(4244),
    last_admission_refusal: "required check lint is failing",
  },
  { id: 120, title: "A status this version does not know", status: "paused" },
  {
    id: 121,
    title: "Evidence this version does not know",
    status: "running",
    hub: { power: "hibernating", setup: "ready", station: "unavailable", instance_state: "migrating", instance_id: 921, available_actions: [] },
  },
];

const TASKS: TaskSummary[] = RAW_TASKS.map((row, index) =>
  decodeTaskRow({
    project,
    created_at: ago(20 + index * 7),
    updated_at: ago(index * 3),
    last_activity_at: ago(index * 3),
    subtask_counts: { total: 3, todo: 1, running: 1, completed: 1, failed: 0, cancelled: 0 },
    workspace: { instance_id: 900 + index, name: `task-${row.id}`, status: "active", node: { id: 1, name: "beast" }, conn_environment_id: "env" },
    ...row,
  }),
).filter((task): task is TaskSummary => task !== null);

const sub = (id: number, position: number, title: string, status: string, extra: Record<string, unknown> = {}) => ({
  id,
  position,
  title,
  brief: "",
  deliverables: [],
  status,
  ...extra,
});

/** The detail of `id`: its row plus subtasks and agents in every state. */
function detailFor(id: number): TaskDetail | null {
  const row = RAW_TASKS.find((t) => t.id === id) ?? RAW_TASKS[8]!;
  const reviewed = row.status === "waiting_for_review";
  return decodeTaskDetail({
    data: {
      ...TASKS.find((t) => t.id === row.id),
      ...row,
      project,
      brief: "Fixture task for checking every status indicator.",
      execution: { implementer_mode: "per_subtask" },
      subtasks: [
        sub(1, 1, "Completed subtask", "completed"),
        sub(2, 2, reviewed ? "Reviewed, waiting with the task" : "Running subtask", reviewed ? "reviewing" : "running", {
          current_implementer_agent_id: 12,
        }),
        sub(3, 3, "Implementer asks a question", "running", { current_implementer_agent_id: 13 }),
        sub(4, 4, "Failed subtask", "failed"),
        sub(5, 5, "Starting subtask", "reserved"),
        sub(6, 6, "Cancelled subtask", "cancelled"),
        sub(7, 7, "Not started subtask", "todo"),
      ],
      agents: [
        { id: 11, role: "implementer", subtask_ids: [1], current: false, state: "done", provider: "claude", model: "claude-opus-5-5" },
        { id: 12, role: "implementer", subtask_ids: [2], current: true, state: reviewed ? "idle" : "working", provider: "codex", model: "gpt-5.5" },
        { id: 13, role: "implementer", subtask_ids: [3], current: true, state: "asking_for_input", provider: "claude" },
        { id: 14, role: "reviewer", subtask_ids: [4], current: true, state: "failed", provider: "grok" },
      ],
    },
  });
}

export function StatusFixture() {
  const [taskId, setTaskId] = useState(() => Number(params.get("task")) || 109);
  const [tab, setTab] = useState<"brief" | "subtasks" | "agents">("subtasks");
  const detail = detailFor(taskId);
  const noop = () => {};
  return (
    <div className="flex h-full w-full flex-col overflow-y-auto">
      <div className="flex h-[620px] shrink-0 flex-col">
        <Board
          tasks={TASKS}
          insights={null}
          query=""
          settings={{ ...DEFAULT_BOARD_SETTINGS, hiddenInsights: [] }}
          settingsOpen={false}
          expandedInsight={null}
          nowMs={NOW}
          onQueryChange={noop}
          onToggleSettings={noop}
          onToggleLane={noop}
          onToggleInsight={noop}
          onSetPeriod={noop}
          onExpandInsight={noop}
          onOpenTask={(id) => {
            setTaskId(id);
            setTab("subtasks");
          }}
          onOpenPullRequest={noop}
        />
      </div>
      <div className="flex h-[760px] shrink-0 flex-col border-t border-shell-divider">
        <TaskDetailView
          navigation={{ taskId, subtaskId: null, tab }}
          detail={detail}
          error={null}
          listTitle={null}
          liveStatus="live"
          notice={null}
          expandedSubtasks={new Set()}
          onBack={noop}
          onRetry={noop}
          onOpenSubtask={noop}
          onSetTab={setTab}
          onToggleSubtask={noop}
          onOpenPullRequest={noop}
          onOpenAgent={noop}
        />
      </div>
    </div>
  );
}
