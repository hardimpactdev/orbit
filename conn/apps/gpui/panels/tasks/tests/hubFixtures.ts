// Hub task reads as `crates/ext-tasks/src/tasks.rs` (`task_view`, `hub_state`) returns them.

/** Each attention reason Hub sets (`ext-tasks` `AttentionReason`) and the kind the panel names. */
export const HUB_REASON_KINDS: Record<string, string> = {
  agent_question: "question",
  approval: "direction",
  missing_receipt: "failure",
  turn_failed: "failure",
  check_failed: "failure",
  publish_failed: "failure",
  start_failed: "failure",
  wake_failed: "blocked",
  review_limit: "blocked",
  review_blocked: "blocked",
  cleanup_failed: "removal_failure",
  pull_request_merged: "blocked",
  node_offline: "waiting",
};

export const hubProject = { id: 7, slug: "demo", name: "Demo", code: "DMO" };

/** A full Hub GET task body: readiness, admission refusal, attention, start wait and evidence. */
export const hubTaskFixture = {
  id: 508,
  parent_id: null,
  project: hubProject,
  instance_id: 3482,
  start_waiting: { code: "node_capacity", message: "Waiting for a free node", since: "2026-12-17T08:00:00Z", position: 2 },
  title: "Show Hub state",
  brief: "Render it",
  status: "running",
  mode: "automated",
  pull_request: null,
  last_admission_refusal: "required check lint is failing",
  needs_attention: true,
  attention: { reason: "review_limit", message: "Changes requested three times", since: "2026-12-17T09:00:00Z" },
  deliverables: null,
  subtasks: [],
  todo_readiness: {
    ready: false,
    issues: [{ code: "tasks.brief_invalid", message: "The brief has no Problem section." }],
  },
  created_at: "2026-12-17T07:00:00Z",
  updated_at: "2026-12-17T09:00:00Z",
  hub: {
    power: "asleep",
    setup: "ready",
    station: "unavailable",
    instance_state: "asleep",
    instance_id: 3482,
    available_actions: ["start", "cancel", "wake"],
    review_approval_id: null,
  },
};
