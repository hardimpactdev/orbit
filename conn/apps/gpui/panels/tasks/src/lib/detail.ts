// Task detail: status text, the subtask lead, the Agents tab and usage text.
// Port of the native `conn-orbit/src/detail.rs`.

import type {
  CostSource,
  EvidenceCheck,
  EvidenceConversation,
  EvidenceFinding,
  EvidenceReview,
  HistoryAttempt,
  HistoryAvailability,
  HistoryStatus,
  Subtask,
  TaskAgent,
  TaskAttention,
  TaskDetail,
  TaskEvidence,
  TaskHistoryState,
  TaskMetrics,
  UsageTokens,
} from "@/types";
import { DASH, formatDuration, formatTokens, localeNumber } from "./format";
import { hubEvidenceText } from "./hub";
import { decodeTaskDetail } from "./omega";
import {
  type DisplayStatus,
  agentAttention,
  agentDisplayStatus,
  attentionIndicator,
  attentionReasonText,
  pullRequestDisplayStatus,
  subtaskDisplayStatus,
  taskDisplayStatus,
} from "./status";

export type ImplementerMode = "per_subtask" | "shared" | "task";

/** A missing, null or unknown mode reads as `task`: one agent for the whole task. */
export function implementerMode(task: TaskDetail): ImplementerMode {
  const mode = task.execution?.implementer_mode;
  return mode === "per_subtask" || mode === "shared" ? mode : "task";
}

function agentRole(agent: TaskAgent): "implementer" | "reviewer" | "unknown" {
  return agent.role === "implementer" || agent.role === "reviewer" ? agent.role : "unknown";
}

function agentSubtaskIds(agent: TaskAgent): number[] {
  return Array.isArray(agent.subtask_ids) ? agent.subtask_ids : [];
}

function agentAttempt(agent: TaskAgent): number {
  return typeof agent.attempt === "number" && agent.attempt >= 1 ? agent.attempt : 1;
}

/** The implementer that works on every subtask when Orbit runs a task with one shared agent. */
export function sharedImplementer(task: TaskDetail): TaskAgent | null {
  if (implementerMode(task) !== "shared") return null;
  return task.agents.find((agent) => agentRole(agent) === "implementer" && agent.current === true) ?? null;
}

function currentImplementer(task: TaskDetail, subtask: Subtask): TaskAgent | null {
  const byId =
    subtask.current_implementer_agent_id != null
      ? task.agents.find((agent) => agent.id === subtask.current_implementer_agent_id)
      : undefined;
  if (byId) return byId;
  for (let i = task.agents.length - 1; i >= 0; i--) {
    const agent = task.agents[i]!;
    if (agentRole(agent) === "implementer" && agent.current === true && agentSubtaskIds(agent).includes(subtask.id)) {
      return agent;
    }
  }
  return null;
}

export function subtaskStatusText(subtask: Subtask, task: TaskDetail): string {
  const implementer =
    implementerMode(task) === "shared" ? sharedImplementer(task) : currentImplementer(task, subtask);
  const status = subtaskStatus(task, subtask, implementer);
  if (status.state === "question" || status.state === "approval") return status.label;
  if (task.status === "waiting_for_review" && subtask.status === "reviewing") {
    return pullRequestDisplayStatus(task.pull_request)?.label ?? "Waiting for review";
  }
  switch (subtask.status) {
    case "todo":
      return "Not started";
    case "reserved":
      return "Starting";
    case "running":
      return "In progress";
    case "reviewing":
      return "In review";
    case "completed":
      return "Done";
    case "failed":
      return "Failed";
    case "cancelled":
      return "Cancelled";
    default:
      return "Unknown state";
  }
}

function started(subtask: Subtask): boolean {
  return subtask.status !== "todo" && subtask.status !== "reserved";
}

function subtaskStatus(task: TaskDetail, subtask: Subtask, implementer: TaskAgent | null): DisplayStatus {
  return subtaskDisplayStatus(task, subtask, implementer !== null ? agentDisplayStatus(implementer) : null);
}

/**
 * What leads a subtask row. Per subtask, a started subtask shows its implementer with the
 * subtask's state as its badge. Shared, only the subtask the agent is on shows it. Otherwise the
 * state's indicator leads; an unstarted subtask keeps a faint ring.
 */
export type SubtaskLead =
  | { kind: "agent"; agent: TaskAgent; status: DisplayStatus }
  | { kind: "state"; status: DisplayStatus };

export function subtaskLead(task: TaskDetail, subtask: Subtask): SubtaskLead {
  if (!started(subtask)) return { kind: "state", status: subtaskStatus(task, subtask, null) };
  if (implementerMode(task) === "shared") {
    const shared = sharedImplementer(task);
    const active = subtask.status === "running" || subtask.status === "reviewing";
    return shared && active
      ? { kind: "agent", agent: shared, status: subtaskStatus(task, subtask, shared) }
      : { kind: "state", status: subtaskStatus(task, subtask, null) };
  }
  const implementer = currentImplementer(task, subtask);
  const status = subtaskStatus(task, subtask, implementer);
  return implementer ? { kind: "agent", agent: implementer, status } : { kind: "state", status };
}

export interface AgentRow {
  agent: TaskAgent;
  label: string;
  /** Only an agent with a Conn conversation opens; the rest are plain rows. */
  conversation: { environment_id: string; thread_id: string } | null;
}

export interface AgentsModel {
  current: AgentRow[];
  earlier: AgentRow[];
}

function roleText(agent: TaskAgent): string {
  const role = agentRole(agent);
  return role === "implementer" ? "Implementer" : role === "reviewer" ? "Reviewer" : "Agent";
}

/**
 * The Agents tab for the task (`subtaskId` null) or one subtask: current agents, then earlier
 * attempts. A shared implementer appears once, as "Implementer · all subtasks".
 */
export function agentsFor(task: TaskDetail, subtaskId: number | null): AgentsModel {
  const shared = sharedImplementer(task)?.id ?? null;
  const label = (agent: TaskAgent): string => {
    if (agent.id === shared) return "Implementer · all subtasks";
    const role = roleText(agent);
    if (subtaskId !== null) return role;
    const ids = agentSubtaskIds(agent);
    if (ids.length === 0) return `${role} · whole task`;
    if (ids.length === 1) {
      const sub = task.subtasks.find((s) => s.id === ids[0]);
      return sub ? `${role} · ${sub.title}` : role;
    }
    return role;
  };
  const relevant = (agent: TaskAgent): boolean => {
    if (agent.id === shared) return true;
    if (subtaskId === null) return true;
    const ids = agentSubtaskIds(agent);
    return ids.length === 0 || ids.includes(subtaskId);
  };
  // Implementers before reviewers, each in Orbit's oldest-first order.
  const ordered = [
    ...task.agents.filter((a) => relevant(a) && agentRole(a) === "implementer"),
    ...task.agents.filter((a) => relevant(a) && agentRole(a) !== "implementer"),
  ];
  const row = (agent: TaskAgent): AgentRow => {
    const base = label(agent);
    const conn = agent.conn;
    return {
      agent,
      label: agentAttempt(agent) > 1 ? `${base} · attempt ${agentAttempt(agent)}` : base,
      conversation:
        conn && typeof conn.environment_id === "string" && typeof conn.thread_id === "string" ? conn : null,
    };
  };
  return {
    current: ordered.filter((a) => a.current === true).map(row),
    earlier: ordered.filter((a) => a.current !== true).map(row),
  };
}

/** The agent row's title (its assignment) and quiet detail line (role parts and model). */
export function agentRowText(
  task: TaskDetail,
  selectedSubtask: Subtask | null,
  row: AgentRow,
): { title: string; detail: string } {
  const ids = agentSubtaskIds(row.agent);
  const assignment = ids.length === 1 ? task.subtasks.find((s) => s.id === ids[0]) ?? null : selectedSubtask;
  const title = assignment ? assignment.title : task.title;
  const detail = row.label.split(" · ").filter((part) => part !== title);
  if (row.agent.model) detail.push(row.agent.model);
  return { title, detail: detail.join(" · ") };
}

export function agentStateText(agent: TaskAgent): string {
  if (agent.state === "awaiting_approval") return "Needs approval";
  if (agent.needs_input === true) return "Needs answer";
  switch (agent.state) {
    case "working":
      return "Working";
    case "asking_for_input":
      return "Needs answer";
    case "stopped":
      return "Stopped";
    case "idle":
      return "Idle";
    case "done":
      return "Done";
    case "failed":
      return "Failed";
    case null:
    case undefined:
      return "Not observed yet";
    default:
      return "Unknown state";
  }
}

/**
 * The attention an agent holds, in plain words: its reason, then Hub's safe message. `null` when it
 * needs none.
 */
export function agentAttentionText(agent: TaskAgent): string | null {
  const attention = agentAttention(agent);
  if (!attention || !attentionIndicator(attention)) return null;
  const reason = capitalise(attentionReasonText(attention.reason));
  return attentionText({ reason, message: attention.question ?? attention.message ?? null }) || null;
}

/** One thing the task needs from a person, or that keeps it waiting, with who holds it. */
export interface AttentionItem {
  key: string;
  /** Who holds it: one agent, a subtask, or the task itself (an attention no agent holds). */
  source: "agent" | "subtask" | "task";
  agentId: number | null;
  /** The attention's kind (`AttentionKind`), named from Hub's reason. */
  kind: TaskAttention["kind"];
  indicator: DisplayStatus & { title: string };
  /** The holder in plain words: the agent's row label, the subtask's title, or "Task". */
  who: string;
  /** The reason in plain words, capitalised; `null` when Hub named none. */
  reason: string | null;
  /** Hub's safe plain-language message, or the agent's question. */
  message: string | null;
  since: string | null;
  /** The full accessible label: indicator, holder, reason and message. */
  label: string;
}

const INDICATOR_ORDER: Record<string, number> = { approval: 0, question: 1, attention: 2, waiting: 3 };

function capitalise(text: string | null): string | null {
  return text ? text[0]!.toUpperCase() + text.slice(1) : null;
}

/** The attention's text as the view shows it: its reason, then Hub's message or question. */
export function attentionText(item: Pick<AttentionItem, "reason" | "message">): string {
  if (item.reason && item.message) return `${item.reason}: ${item.message}`;
  return item.reason ?? item.message ?? "";
}

function attentionItem(
  key: string,
  source: AttentionItem["source"],
  agentId: number | null,
  who: string,
  attention: TaskAttention,
): AttentionItem | null {
  const indicator = attentionIndicator(attention);
  if (!indicator) return null;
  const reason = capitalise(attentionReasonText(attention.reason));
  const message = attention.question ?? attention.message ?? null;
  const text = attentionText({ reason, message });
  return {
    key,
    source,
    agentId,
    kind: attention.kind,
    indicator,
    who,
    reason,
    message,
    since: attention.since ?? null,
    label: [`${indicator.title}: ${who}`, text].filter(Boolean).join(" — "),
  };
}

/**
 * The agents whose attention counts now: current agents only, and in each (role, assignment)
 * group only the latest, so a superseded attempt never keeps flagging the task.
 */
function attendingAgents(rows: AgentRow[]): AgentRow[] {
  const latest = new Map<string, AgentRow>();
  for (const row of rows) {
    const ids = agentSubtaskIds(row.agent);
    const key = `${row.agent.role}:${ids.length > 0 ? ids.join(",") : "task"}`;
    const prev = latest.get(key);
    if (!prev || agentAttempt(row.agent) >= agentAttempt(prev.agent)) latest.set(key, row);
  }
  return rows.filter((row) => [...latest.values()].includes(row));
}

/**
 * Everything the task (`subtaskId` null) or one subtask needs from a person now, each held by its
 * own agent: sibling agents' questions, approvals and failures show side by side. The task's (and
 * a subtask's) own attention shows too when no current agent holds that reason, so an attention
 * with no agent (a failed cleanup, an offline node) is never lost. An approval comes first, then
 * questions, failures and waits.
 */
export function attentionItems(task: TaskDetail, subtaskId: number | null): AttentionItem[] {
  const items: AttentionItem[] = [];
  const held = new Set<string>();
  const all = attendingAgents(agentsFor(task, null).current);
  for (const row of all) {
    const attention = agentAttention(row.agent);
    const reason = attention?.reason;
    if (reason) held.add(reason);
  }
  const relevant = subtaskId === null ? all : attendingAgents(agentsFor(task, subtaskId).current);
  for (const row of relevant) {
    const attention = agentAttention(row.agent);
    if (!attention) continue;
    const item = attentionItem(`agent-${row.agent.id}`, "agent", row.agent.id, row.label, attention);
    if (item) items.push(item);
  }
  const unheld = (attention: TaskAttention | null | undefined): attention is TaskAttention =>
    !!attention && !(attention.reason && held.has(attention.reason));
  const subtasks = subtaskId === null ? task.subtasks : task.subtasks.filter((s) => s.id === subtaskId);
  for (const sub of subtasks) {
    if (!unheld(sub.attention)) continue;
    const item = attentionItem(`subtask-${sub.id}`, "subtask", null, sub.title, sub.attention);
    if (item) items.push(item);
  }
  if (unheld(task.attention)) {
    const item = attentionItem("task", "task", null, "Task", task.attention);
    if (item) items.push(item);
  }
  return items
    .map((item, index) => ({ item, index }))
    .sort((a, b) => (INDICATOR_ORDER[a.item.indicator.state] ?? 9) - (INDICATOR_ORDER[b.item.indicator.state] ?? 9) || a.index - b.index)
    .map(({ item }) => item);
}

/**
 * The open task's status, reading its agents too: an approval or a question any current agent
 * holds comes first, then the task's own state. A failure an agent holds shows while the task is
 * not finished.
 */
export function detailDisplayStatus(task: TaskDetail, items: AttentionItem[] = attentionItems(task, null)): DisplayStatus {
  const ask = items.find((item) => item.indicator.state === "approval" || item.indicator.state === "question");
  if (ask) return { state: ask.indicator.state, label: ask.indicator.title };
  const status = taskDisplayStatus(task);
  if (status.state === "attention" || task.status === "completed" || task.status === "cancelled") return status;
  const failure = items.find((item) => item.indicator.state === "attention");
  return failure ? { state: "attention", label: failure.indicator.label } : status;
}

/** Orbit names providers by CLI; Conn's marks are keyed by brand. */
export type ProviderBrand = "claude" | "openai" | "grok" | "antigravity";

export function providerBrand(provider: string | null | undefined): ProviderBrand | null {
  if (!provider) return null;
  const lower = provider.toLowerCase();
  if (lower.includes("antigravity") || lower.includes("gemini")) return "antigravity";
  if (["claude", "anthropic", "haiku", "sonnet", "opus"].some((n) => lower.includes(n))) return "claude";
  if (lower.includes("codex") || lower.includes("openai") || lower.includes("gpt")) return "openai";
  if (lower.includes("grok")) return "grok";
  return null;
}

function num(value: unknown): number | null {
  return typeof value === "number" && Number.isFinite(value) ? value : null;
}

function tokensText(tokens: number): string {
  return `${formatTokens(tokens)} tokens`;
}

export interface TaskUsage {
  text: string;
  /** `[added, deleted]`. */
  lines: [number, number] | null;
  description: string;
}

/**
 * The task's usage row. Tokens come from Orbit as one total; never sum agents here. Lines are a
 * branch snapshot against the default branch, not a sum of subtasks.
 */
export function taskUsage(metrics: TaskMetrics | null | undefined): TaskUsage {
  const duration = num(metrics?.duration_ms);
  const tokens = num(metrics?.tokens);
  const added = num(metrics?.lines_added);
  const deleted = num(metrics?.lines_deleted);
  const text =
    duration === null && tokens === null
      ? DASH
      : `${duration === null ? DASH : formatDuration(duration)} · ${tokens === null ? DASH : tokensText(tokens)}`;
  const lines: [number, number] | null = added !== null && deleted !== null ? [added, deleted] : null;
  const description = [
    duration === null ? "Duration not reported." : `${formatDuration(duration)} across all attempts.`,
    tokens === null ? "Tokens not reported." : `${tokensText(tokens)} across all agents.`,
    lines === null
      ? "Branch diff not reported yet."
      : `Branch diff against the default branch at the last report: ${localeNumber(lines[0])} added, ${localeNumber(lines[1])} removed.`,
  ].join(" ");
  return { text, lines, description };
}

/** A subtask's duration and tokens line, with dashes for what Orbit did not report. */
export function subtaskMetaText(metrics: TaskMetrics | null | undefined): string {
  const duration = num(metrics?.duration_ms);
  const tokens = num(metrics?.tokens);
  return `${duration === null ? DASH : formatDuration(duration)} · ${tokens === null ? DASH : tokensText(tokens)}`;
}

/** The quiet metadata line under a subtask row: status, then what Orbit reported. */
export function subtaskRowMeta(subtask: Subtask, task: TaskDetail): string {
  const parts = [subtaskStatusText(subtask, task)];
  const tokens = num(subtask.metrics?.tokens);
  const duration = num(subtask.metrics?.duration_ms);
  if (tokens !== null) parts.push(tokensText(tokens));
  if (duration !== null) parts.push(formatDuration(duration));
  return parts.join(" · ");
}

/**
 * The Workspace row: Hub's `hub.instance_state` is the only lifecycle evidence; the Instance
 * inventory's name and machine are descriptive. `alarming` marks a failed or missing instance.
 */
export interface TaskWorkspaceRow {
  name: string | null;
  state: string;
  alarming: boolean;
}

export function taskWorkspaceRow(task: TaskDetail): TaskWorkspaceRow {
  const workspace = task.workspace ?? null;
  const name = workspace?.name ? workspace.name : null;
  const node = workspace?.node?.name ? `on ${workspace.node.name}` : null;
  const hub = hubEvidenceText(task.hub);
  const state = hub ? hub.instance : "Not reported";
  return { name, state: [node, state].filter(Boolean).join(" · "), alarming: hub?.alarming ?? false };
}

// ── Retained evidence ─────────────────────────────────────────────────────────────────────────

/** The evidence a view shows: the whole task's, or only one subtask's own records. */
export function evidenceFor(task: TaskDetail, subtaskId: number | null): TaskEvidence | null {
  const evidence = task.evidence ?? null;
  if (!evidence || subtaskId === null) return evidence;
  const own = <T extends { subtask_id: number | null }>(rows: T[]) => rows.filter((row) => row.subtask_id === subtaskId);
  return {
    checks: own(evidence.checks),
    deliveries: own(evidence.deliveries),
    reviews: own(evidence.reviews),
    findings: own(evidence.findings),
    conversations: own(evidence.conversations),
    // Hub's sum is the whole task's; a subtask's own total is summed from its conversations.
    usage: null,
  };
}

/** A commit as the panel shows it: its first 12 characters. */
export function shortCommit(commit: string | null | undefined): string {
  return typeof commit === "string" && commit.trim() ? commit.trim().slice(0, 12) : DASH;
}

export const CHECK_STATUS_TEXT: Record<EvidenceCheck["status"], string> = {
  passed: "Passed",
  failed: "Failed",
  refused: "Refused",
  unverified: "Unverified",
  error: "Could not run",
  unknown: "Unknown",
};

/** A check's status word, keeping Hub's own word when this version does not name it. */
export function checkStatusText(check: EvidenceCheck): string {
  return check.status === "unknown" && check.raw_status ? check.raw_status : CHECK_STATUS_TEXT[check.status];
}

export function checkKindText(check: EvidenceCheck): string {
  if (check.kind === "command") return "Project check";
  if (check.kind === "verification") return "Commit verification";
  return check.raw_kind ?? "Check";
}

export function reviewVerdictText(review: EvidenceReview): string {
  switch (review.verdict) {
    case "approved":
      return "Approved";
    case "changes_requested":
      return "Changes requested";
    case "blocked":
      return "Could not verify";
    default:
      return review.raw_verdict ?? "Unknown verdict";
  }
}

/**
 * Whether a finding still blocks. Findings belong to a `changes_requested` review of one scope
 * (the task or one subtask). A later approval in the same scope resolves them; a later
 * `changes_requested` review supersedes them with its own findings. A later `blocked` review
 * verified nothing, so it neither resolves nor supersedes.
 */
export type FindingState = "active" | "resolved" | "superseded";

export interface FindingRow {
  finding: EvidenceFinding;
  state: FindingState;
}

function reviewOrder(review: { handoff_id: number | null }, index: number): number {
  return review.handoff_id ?? index;
}

export function findingRows(evidence: TaskEvidence): FindingRow[] {
  const reviews = evidence.reviews.map((review, index) => ({ review, order: reviewOrder(review, index) }));
  return evidence.findings.map((finding, index) => {
    const order = reviewOrder(finding, index);
    let state: FindingState = "active";
    for (const { review, order: at } of reviews) {
      if (review.subtask_id !== finding.subtask_id || at <= order) continue;
      if (review.verdict === "approved") {
        state = "resolved";
        break;
      }
      if (review.verdict === "changes_requested") state = "superseded";
    }
    return { finding, state };
  });
}

export const FINDING_STATE_TEXT: Record<FindingState, string> = {
  active: "Open",
  resolved: "Resolved by a later approval",
  superseded: "Superseded by a later review",
};

/** One revision row: each field keeps its own meaning. */
export interface RevisionRow {
  key: "reviewed" | "merged" | "deployed" | "archived";
  label: string;
  value: string;
  detail: string | null;
}

const DEPLOY_OUTCOME_TEXT: Record<string, string> = {
  verified: "Verified",
  failed: "Failed",
  rolled_back: "Rolled back",
};

/**
 * The revisions Hub recorded, in order: the reviewed commit it published on the pull request,
 * the commit GitHub merged it as, the last release's commit and outcome, and when the history
 * was archived. Only the ones Hub reported.
 */
export function revisionRows(task: TaskDetail): RevisionRow[] {
  const rows: RevisionRow[] = [];
  const reviewed = task.pull_request?.commit ?? null;
  if (reviewed) rows.push({ key: "reviewed", label: "Reviewed commit", value: shortCommit(reviewed), detail: reviewed });
  if (task.merge_commit_sha) {
    rows.push({ key: "merged", label: "Merge commit", value: shortCommit(task.merge_commit_sha), detail: task.merge_commit_sha });
  }
  if (task.deploy_commit || task.deploy_release_id || task.deploy_outcome) {
    const outcome = task.deploy_outcome ? DEPLOY_OUTCOME_TEXT[task.deploy_outcome] ?? task.deploy_outcome : null;
    const parts = [
      task.deploy_commit ? shortCommit(task.deploy_commit) : null,
      task.deploy_release_id ? `release ${task.deploy_release_id}` : null,
      outcome,
    ].filter((part): part is string => part !== null);
    rows.push({ key: "deployed", label: "Deployed", value: parts.join(" · "), detail: task.deploy_commit ?? null });
  }
  if (task.archived_at) {
    rows.push({ key: "archived", label: "Archived", value: task.archived_at, detail: "Conversation history was deleted." });
  }
  return rows;
}

// ── Usage ─────────────────────────────────────────────────────────────────────────────────────

/** A usage sum: tokens of the conversations that reported usage, and the cost when every one knows it. */
export interface UsageSum {
  conversations: number;
  conversationsWithoutUsage: number;
  /** Null when no conversation reported usage: unknown, not zero. */
  totals: UsageTokens | null;
  /** Null when any conversation with usage has no known cost: a partial sum is never shown. */
  costUsd: number | null;
  costSource: CostSource;
}

function addTokens(sum: UsageTokens, part: UsageTokens): UsageTokens {
  return {
    inputTokens: sum.inputTokens + part.inputTokens,
    cachedInputTokens: sum.cachedInputTokens + part.cachedInputTokens,
    cacheCreationTokens: sum.cacheCreationTokens + part.cacheCreationTokens,
    outputTokens: sum.outputTokens + part.outputTokens,
    reasoningTokens: sum.reasoningTokens + part.reasoningTokens,
    otherInputTokens: sum.otherInputTokens + part.otherInputTokens,
    otherOutputTokens: sum.otherOutputTokens + part.otherOutputTokens,
    turns: sum.turns + part.turns,
  };
}

function conversationKey(conversation: EvidenceConversation, index: number): string {
  return conversation.conn ? `${conversation.conn.environment_id}\u0000${conversation.conn.thread_id}` : `#${index}`;
}

/** Sums conversations as Hub's `UsageTotal` does: each conversation (thread) once. */
export function sumUsage(conversations: readonly EvidenceConversation[]): UsageSum {
  const seen = new Set<string>();
  let counted = 0;
  let without = 0;
  let totals: UsageTokens | null = null;
  let cost: number | null = 0;
  let estimated = false;
  conversations.forEach((conversation, index) => {
    const key = `${conversation.agent_id}\u0000${conversationKey(conversation, index)}`;
    if (seen.has(key)) return;
    seen.add(key);
    counted += 1;
    const usage = conversation.usage;
    if (!usage) {
      without += 1;
      return;
    }
    totals = totals ? addTokens(totals, usage.totals) : { ...usage.totals };
    if (usage.costUsd === null) cost = null;
    else {
      estimated ||= usage.costSource === "estimated";
      if (cost !== null) cost += usage.costUsd;
    }
  });
  const costUsd = totals === null ? null : cost;
  return {
    conversations: counted,
    conversationsWithoutUsage: without,
    totals,
    costUsd,
    costSource: costUsd === null ? "unreported" : estimated ? "estimated" : "provider_reported",
  };
}

/**
 * Each agent's usage, summed over its own retries: matched by `agent_id`, never by an attempt
 * ordinal or a conversation row's ID. An agent with no kept conversation has no entry.
 */
export function agentUsageById(evidence: TaskEvidence | null | undefined): Map<number, UsageSum> {
  const byAgent = new Map<number, EvidenceConversation[]>();
  for (const conversation of evidence?.conversations ?? []) {
    const list = byAgent.get(conversation.agent_id);
    if (list) list.push(conversation);
    else byAgent.set(conversation.agent_id, [conversation]);
  }
  const out = new Map<number, UsageSum>();
  for (const [id, list] of byAgent) out.set(id, sumUsage(list));
  return out;
}

export function formatCost(costUsd: number): string {
  return `$${costUsd < 0.01 && costUsd > 0 ? costUsd.toFixed(4) : costUsd.toFixed(2)}`;
}

/** Usage as text: tokens in and out, then the cost or that it is unknown. */
export function usageSumText(sum: Pick<UsageSum, "totals" | "costUsd" | "costSource" | "conversationsWithoutUsage">): string {
  if (!sum.totals) return "Usage not reported";
  const parts = [
    `${formatTokens(sum.totals.inputTokens)} in · ${formatTokens(sum.totals.outputTokens)} out`,
    sum.costUsd === null ? "cost unknown" : `${formatCost(sum.costUsd)}${sum.costSource === "estimated" ? " (estimated)" : ""}`,
  ];
  if (sum.conversationsWithoutUsage > 0) {
    parts.push(`${sum.conversationsWithoutUsage} without usage`);
  }
  return parts.join(" · ");
}

/** The task's recorded usage: Hub's own `evidence.usage` sum, never re-added from agents. */
export function taskRecordedUsage(task: TaskDetail): { text: string; description: string } | null {
  const evidence = task.evidence;
  if (!evidence) return null;
  const usage = evidence.usage;
  if (!usage) {
    return evidence.conversations.length > 0
      ? { text: "Usage not reported", description: "No kept conversation reported usage." }
      : null;
  }
  const text = usageSumText(usage);
  const description = [
    `Summed by Orbit over ${localeNumber(usage.conversations)} kept conversation${usage.conversations === 1 ? "" : "s"}, each counted once.`,
    usage.conversationsWithoutUsage > 0 ? `${localeNumber(usage.conversationsWithoutUsage)} reported no usage and add nothing.` : null,
    usage.costUsd === null ? "The cost is unknown: at least one conversation did not report it." : null,
  ]
    .filter(Boolean)
    .join(" ");
  return { text, description };
}

// ── History availability ──────────────────────────────────────────────────────────────────────

export const HISTORY_STATUS_TEXT: Record<HistoryStatus, string> = {
  complete: "Complete",
  incomplete: "Incomplete",
  unavailable: "Unavailable",
  archived: "Archived",
  unknown: "Unknown",
};

export function historyStatusText(history: HistoryAvailability): string {
  return history.status === "unknown" && history.raw_status ? history.raw_status : HISTORY_STATUS_TEXT[history.status];
}

/** The attempts of one agent, matched by `agent_id` and else by its Conn thread identity. */
export function agentHistory(agent: TaskAgent, attempts: readonly HistoryAttempt[]): HistoryAttempt[] {
  return attempts.filter((attempt) => {
    if (attempt.agent_id !== null) return attempt.agent_id === agent.id;
    const conn = agent.conn;
    return (
      conn != null &&
      attempt.conn !== null &&
      attempt.conn.environment_id === conn.environment_id &&
      attempt.conn.thread_id === conn.thread_id
    );
  });
}

/** One agent's history availability as a short line, or null when the panel has nothing to say. */
export function agentHistoryText(agent: TaskAgent, state: TaskHistoryState | null): string | null {
  if (!state) return null;
  if (state.status === "archived") return "History archived";
  if (state.status !== "loaded") return null;
  const own = agentHistory(agent, state.history.attempts);
  if (own.length === 0) return null;
  const counts = new Map<string, number>();
  for (const attempt of own) {
    const word = historyStatusText(attempt.history);
    counts.set(word, (counts.get(word) ?? 0) + 1);
  }
  const parts = [...counts].map(([word, n]) => (own.length === 1 ? word : `${n} ${word.toLowerCase()}`));
  return `History ${own.length === 1 ? parts[0]!.toLowerCase() : parts.join(", ")}`;
}

/** The history section's lead line for any state. */
export function historyStateText(state: TaskHistoryState | null): string {
  if (!state || state.status === "loading") return "Checking conversation history…";
  if (state.status === "archived") return "Conversation history was archived. The retained records above stay.";
  if (state.status === "failed") {
    switch (state.failure) {
      case "access":
        return "Conversation history needs Gateway access. The retained records above stay.";
      case "unavailable":
        return "Conversation history could not be reached right now.";
      case "not_found":
        return "Orbit has no conversation history for this task.";
      default:
        return `Conversation history could not be read: ${state.message}`;
    }
  }
  const n = state.history.attempts.length;
  if (n === 0) return "No conversation was kept.";
  return `${localeNumber(n)}${state.history.truncated ? "+" : ""} kept conversation${n === 1 ? "" : "s"}.`;
}

/** A raw Orbit task detail body (`{ data: task }`), decoded like the native client. */
export function normalizeTaskDetail(body: unknown): TaskDetail | null {
  return decodeTaskDetail(body);
}
