// Per-agent attention from `GET /api/v1/tasks/{task}/agents` (slice 5C-4, contract 5C-2): the
// `/agents` read is authoritative, an empty list included; sibling agents' questions, approvals
// and failures show side by side with plain-language reasons and accessible labels; superseded
// attempts never flag the task; and browsing never wakes a sleeping instance or clears attention.
import { afterEach, describe, expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import { orbitGatewaySend } from "../src/bridge";
import { TaskDetailView, type TaskDetailViewProps } from "../src/components/TaskDetailView";
import {
  agentAttentionText,
  agentsFor,
  attentionItems,
  detailDisplayStatus,
  normalizeTaskDetail,
  subtaskLead,
  subtaskStatusText,
} from "../src/lib/detail";
import { type GatewayAnswer, readTaskDetail, readTaskHistory } from "../src/lib/loading";
import { ATTENTION_MESSAGE_MAX, decodeTaskAgents, mergeTaskDetailAgents } from "../src/lib/omega";
import { agentAttention, agentDisplayStatus, subtaskDisplayStatus } from "../src/lib/status";
import type { TaskDetail, TasksDetailTab } from "../src/types";
import { hubProject } from "./hubFixtures";

const TASK_ID = 700;

/** A Hub `task-agent-list` row (`workflow.rs` `Agent::view`), every required field present. */
function agentRow(id: number, extra: Record<string, unknown> = {}) {
  return {
    id,
    role: "implementer",
    scope: "per_subtask",
    subtask_id: null,
    provider: "codex",
    model: "gpt-5.4",
    effort: null,
    state: "working",
    usage: null,
    line_diff: null,
    conn: null,
    attention_reason: null,
    attention_message: null,
    created_at: "2026-12-18T10:00:00Z",
    turns: [],
    conversations: [],
    usage_total: null,
    ...extra,
  };
}

/** A Hub task with two subtasks, asleep, offering wake: the state browsing must never change. */
function hubTask(extra: Record<string, unknown> = {}) {
  return {
    id: TASK_ID,
    project: hubProject,
    title: "Ship the attention badges",
    brief: "Show who needs what.",
    status: "running",
    instance_id: 91,
    attention: { reason: "agent_question", message: "REST or GraphQL?", since: "2026-12-18T10:05:00Z" },
    subtasks: [
      { id: 701, position: 1, title: "API client", brief: "", status: "running" },
      { id: 702, position: 2, title: "Badges", brief: "", status: "running" },
    ],
    hub: {
      power: "asleep",
      setup: "ready",
      station: "unavailable",
      instance_state: "asleep",
      instance_id: 91,
      available_actions: ["wake", "cancel"],
      review_approval_id: null,
    },
    ...extra,
  };
}

/** Two sibling implementers: one asks a question while the other's checks failed. */
const SIBLINGS = [
  agentRow(11, {
    subtask_id: 701,
    state: "asking_for_input",
    attention_reason: "agent_question",
    attention_message: "REST or GraphQL?",
    conn: { environment_id: "env-1", thread_id: "th-11", link: "conn://thread/env-1/th-11" },
  }),
  agentRow(12, {
    subtask_id: 702,
    state: "failed",
    attention_reason: "check_failed",
    attention_message: "The Project check exited with code 2.",
  }),
];

function detailWith(agents: unknown[], task: Record<string, unknown> = {}): TaskDetail {
  return mergeTaskDetailAgents(normalizeTaskDetail({ data: hubTask(task) })!, decodeTaskAgents({ data: agents }));
}

function props(detail: TaskDetail | null, extra: Partial<TaskDetailViewProps> = {}): TaskDetailViewProps {
  return {
    navigation: { taskId: TASK_ID, subtaskId: null, tab: "brief" },
    detail,
    error: null,
    listTitle: "Ship the attention badges",
    liveStatus: "live",
    notice: null,
    expandedSubtasks: new Set(),
    onBack: () => {},
    onRetry: () => {},
    onOpenSubtask: () => {},
    onSetTab: () => {},
    onToggleSubtask: () => {},
    onOpenPullRequest: () => {},
    onOpenAgent: () => {},
    ...extra,
  };
}

function render(detail: TaskDetail | null, tab: TasksDetailTab = "brief", subtaskId: number | null = null): string {
  return renderToStaticMarkup(<TaskDetailView {...props(detail, { navigation: { taskId: TASK_ID, subtaskId, tab } })} />);
}

function ok(body: unknown): GatewayAnswer {
  return { status: 200, body, error: null, code: null };
}

function down(status = 503): GatewayAnswer {
  return { status, body: null, error: "Station unavailable", code: "station.unavailable" };
}

describe("decoding agent attention (5C-2 task-agent-list)", () => {
  test("keeps every Hub reason typed, a new word aside, and the message only with a reason", () => {
    const reasons = [
      "agent_question",
      "approval",
      "missing_receipt",
      "turn_failed",
      "check_failed",
      "publish_failed",
      "start_failed",
      "wake_failed",
      "review_limit",
      "review_blocked",
      "cleanup_failed",
      "pull_request_merged",
      "node_offline",
    ];
    const agents = decodeTaskAgents({
      data: [
        ...reasons.map((reason, i) => agentRow(i + 1, { attention_reason: reason, attention_message: `m${i}` })),
        agentRow(90, { attention_reason: "future_reason", attention_message: "Something new" }),
        agentRow(91, { attention_reason: null, attention_message: "stale text" }),
        agentRow(92, { attention_reason: 5, attention_message: 6 }),
      ],
    })!;
    reasons.forEach((reason, i) => {
      expect(agents[i]).toMatchObject({ attention_reason: reason, raw_attention_reason: null, attention_message: `m${i}` });
    });
    expect(agents[13]).toMatchObject({ attention_reason: null, raw_attention_reason: "future_reason", attention_message: "Something new" });
    expect(agents[14]).toMatchObject({ attention_reason: null, raw_attention_reason: null, attention_message: null });
    expect(agents[15]).toMatchObject({ attention_reason: null, attention_message: null });
    // An unknown reason still shows, in Hub's words, as needing attention.
    expect(agentDisplayStatus(agents[13]!)).toEqual({ state: "attention", label: "Needs attention: future reason" });
  });

  test("decodes every agent state, stopped included", () => {
    const states = ["idle", "working", "asking_for_input", "awaiting_approval", "done", "failed", "stopped"];
    const agents = decodeTaskAgents({ data: states.map((state, i) => agentRow(i + 1, { state })) })!;
    expect(agents.map((a) => agentDisplayStatus(a).state)).toEqual([
      "idle",
      "working",
      "question",
      "approval",
      "done",
      "attention",
      "cancelled",
    ]);
    expect(agentDisplayStatus(agents[6]!).label).toBe("Stopped");
  });

  test("keeps the message on one line, without control characters, and bounded", () => {
    const [agent] = decodeTaskAgents({
      data: [agentRow(1, { attention_reason: "turn_failed", attention_message: `Line one\n\u001b[31mred\u0007 ${"x".repeat(400)}` })],
    })!;
    const message = agent!.attention_message!;
    expect(message.startsWith("Line one [31mred ")).toBe(true);
    expect(message).not.toMatch(/[\u0000-\u001f\u007f]/);
    expect(message.length).toBeLessThanOrEqual(ATTENTION_MESSAGE_MAX);
    expect(message.endsWith("…")).toBe(true);
  });
});

describe("the /agents read is authoritative", () => {
  test("replaces embedded agents, and an empty list clears them", () => {
    const embedded = normalizeTaskDetail({
      data: hubTask({ agents: [agentRow(5, { state: "asking_for_input", attention_reason: "agent_question" })] }),
    })!;
    expect(embedded.agents.map((a) => a.id)).toEqual([5]);
    expect(mergeTaskDetailAgents(embedded, decodeTaskAgents({ data: SIBLINGS })).agents.map((a) => a.id)).toEqual([11, 12]);
    const cleared = mergeTaskDetailAgents(embedded, decodeTaskAgents({ data: [] }));
    expect(cleared.agents).toEqual([]);
    // A failed or off-contract read keeps the detail's own agents.
    expect(mergeTaskDetailAgents(embedded, decodeTaskAgents({ nope: true })).agents.map((a) => a.id)).toEqual([5]);
    expect(mergeTaskDetailAgents(embedded, null).agents.map((a) => a.id)).toEqual([5]);
  });

  test("readTaskDetail: [] from /agents wins over embedded agents", async () => {
    const get = async (path: string) =>
      path.endsWith("/agents")
        ? ok({ data: [] })
        : ok({ data: hubTask({ agents: [agentRow(5, { state: "asking_for_input", attention_reason: "agent_question" })] }) });
    const result = await readTaskDetail(get, TASK_ID);
    expect(result.ok && result.detail.agents).toEqual([]);
  });

  test("readTaskDetail: a failed /agents read keeps the agents shown before, with their attention", async () => {
    const first = await readTaskDetail(async (path) => (path.endsWith("/agents") ? ok({ data: SIBLINGS }) : ok({ data: hubTask() })), TASK_ID);
    if (!first.ok) throw new Error("first read failed");
    for (const failing of [async () => down(), async () => Promise.reject(new Error("offline")), async () => ok({ unexpected: 1 })]) {
      const again = await readTaskDetail(
        async (path) => (path.endsWith("/agents") ? failing() : ok({ data: hubTask() })),
        TASK_ID,
        first.detail,
      );
      if (!again.ok) throw new Error("refresh failed");
      expect(again.detail.agents.map((a) => [a.id, a.attention_reason])).toEqual([
        [11, "agent_question"],
        [12, "check_failed"],
      ]);
    }
    // Another task's agents are never borrowed.
    const other = await readTaskDetail(
      async (path) => (path.endsWith("/agents") ? down() : ok({ data: hubTask({ id: 701 }) })),
      701,
      first.detail,
    );
    expect(other.ok && other.detail.agents).toEqual([]);
  });

  test("per_task_group: one implementer for the task group works every subtask", () => {
    const detail = detailWith([
      agentRow(20, { scope: "per_task_group", state: "awaiting_approval", attention_reason: "approval", attention_message: "Run the migration?" }),
      agentRow(21, { role: "reviewer", scope: "per_task_group", state: "idle" }),
    ], { attention: { reason: "approval", message: "Run the migration?" } });
    expect(detail.execution?.implementer_mode).toBe("shared");
    const model = agentsFor(detail, 702);
    expect(model.current.map((r) => r.label)).toEqual(["Implementer · all subtasks", "Reviewer"]);
    // Its approval shows once for the task, and on the subtask it works on.
    expect(attentionItems(detail, null).map((i) => [i.who, i.indicator.title])).toEqual([["Implementer · all subtasks", "Needs approval"]]);
    expect(attentionItems(detail, 702).map((i) => i.indicator.state)).toEqual(["approval"]);
    expect(subtaskStatusText(detail.subtasks[1]!, detail)).toBe("Needs approval");
    // Without subtasks it is simply the task's implementer.
    const lone = detailWith([agentRow(20, { scope: "per_task_group" })], { subtasks: [] });
    expect(lone.execution?.implementer_mode ?? "task").toBe("task");
  });
});

describe("approval, question and failure indicators", () => {
  test("awaiting_approval is an approval, checked before a generic needs_input", () => {
    const both = { id: 1, role: "implementer", state: "awaiting_approval", needs_input: true };
    expect(agentDisplayStatus(both)).toEqual({ state: "approval", label: "Needs approval" });
    expect(agentAttention(both)).toMatchObject({ kind: "direction", reason: "approval" });
    expect(agentDisplayStatus({ id: 2, role: "implementer", state: "idle", needs_input: true })).toEqual({
      state: "question",
      label: "Needs answer",
    });
    // An approving implementer shows on its subtask even over a subtask question.
    const detail = detailWith([agentRow(30, { subtask_id: 701, state: "awaiting_approval", attention_reason: "approval" })]);
    const sub = { ...detail.subtasks[0]!, attention: { kind: "question" as const } };
    expect(subtaskDisplayStatus(detail, sub, agentDisplayStatus(detail.agents[0]!)).state).toBe("approval");
  });

  test("simultaneous sibling question and failure show independently", () => {
    const detail = detailWith(SIBLINGS);
    const items = attentionItems(detail, null);
    expect(items.map((i) => [i.source, i.agentId, i.indicator.state, i.indicator.title])).toEqual([
      ["agent", 11, "question", "Needs answer"],
      ["agent", 12, "attention", "Failed"],
    ]);
    // The task's own agent_question is the asking agent's: shown once, not twice.
    expect(items.some((i) => i.source === "task")).toBe(false);
    expect(items[0]!.label).toBe("Needs answer: Implementer · API client — Agent asks a question: REST or GraphQL?");
    expect(items[1]!.label).toBe("Failed: Implementer · Badges — Checks failed: The Project check exited with code 2.");
    expect(detailDisplayStatus(detail)).toEqual({ state: "question", label: "Needs answer" });
    // Each subtask shows its own agent's attention.
    expect(subtaskLead(detail, detail.subtasks[0]!)).toMatchObject({ kind: "agent", status: { state: "question" } });
    expect(subtaskLead(detail, detail.subtasks[1]!)).toMatchObject({ kind: "agent", status: { state: "attention" } });
    expect(attentionItems(detail, 702).map((i) => i.agentId)).toEqual([12]);
  });

  test("the title, overview, Status, agent icons and rows name each with accessible labels", () => {
    const detail = detailWith(SIBLINGS);
    const brief = render(detail);
    // Title chips: one per kind, each naming its holder and reason.
    expect(brief).toMatch(/<ul aria-label="Task attention"/);
    expect(brief).toContain(
      'aria-label="Needs answer: Implementer · API client — Agent asks a question: REST or GraphQL?" data-attention-badge="question"',
    );
    expect(brief).toContain(
      'aria-label="Failed: Implementer · Badges — Checks failed: The Project check exited with code 2." data-attention-badge="attention"',
    );
    // Status row and the attention row of the key values.
    expect(brief).toMatch(/data-status="question"[^>]*>.*?<span class="truncate">Needs answer<\/span>/s);
    expect(brief).toContain('data-attention-row="question"');
    expect(brief).toContain('data-attention-row="attention"');
    // Overview: each attention in plain words, its holder named.
    expect(brief).toContain('data-attention="question" data-attention-state="question" data-attention-source="agent"');
    expect(brief).toContain('data-attention="failure" data-attention-state="attention" data-attention-source="agent"');
    expect(brief).toContain("Checks failed: The Project check exited with code 2.");

    const agents = render(detail, "agents");
    expect(agents).toContain('data-agent-state="question"');
    expect(agents).toContain(">Needs answer</span>");
    expect(agents).toContain('data-agent-state="attention"');
    expect(agents).toMatch(/data-agent-attention="12"[^>]*>Checks failed: The Project check exited with code 2\.</);
    expect(agents).toContain('aria-label="Needs attention: checks failed: Checks failed: The Project check exited with code 2."');
    // AgentIcon badges: help for the question, error circle for the failure.
    expect(agents).toMatch(/role="img" aria-label="Needs answer" data-status="question"/);
    expect(agents).toMatch(/role="img" aria-label="Needs attention: checks failed" data-status="attention"/);
  });

  test("an approval renders as Needs approval, distinct from a question", () => {
    const detail = detailWith([
      agentRow(40, { subtask_id: 701, state: "awaiting_approval", attention_reason: "approval", attention_message: "Run bun install?" }),
    ], { attention: { reason: "approval", message: "Run bun install?" } });
    const html = render(detail);
    expect(html).toContain('data-attention-badge="approval"');
    expect(html).toContain("Needs approval: Implementer · API client — Agent asks for approval: Run bun install?");
    expect(html).not.toContain('data-attention-badge="question"');
    const agents = render(detail, "agents");
    expect(agents).toContain('data-agent-state="approval"');
    expect(agents).toContain(">Needs approval</span>");
  });

  test("task-level attention with no agent is kept", () => {
    const detail = detailWith(SIBLINGS, { attention: { reason: "node_offline", message: "beast is offline", since: "2026-12-18T10:00:00Z" } });
    const items = attentionItems(detail, null);
    expect(items.map((i) => [i.source, i.indicator.state])).toEqual([
      ["agent", "question"],
      ["agent", "attention"],
      ["task", "waiting"],
    ]);
    // It applies to the whole task, so a subtask shows it too.
    expect(attentionItems(detail, 701).map((i) => i.source)).toEqual(["agent", "task"]);
    const cleanup = detailWith([], { attention: { reason: "cleanup_failed", message: "Could not remove the Instance." } });
    expect(attentionItems(cleanup, null).map((i) => i.label)).toEqual([
      "Removal failed: Task — Cleanup failed: Could not remove the Instance.",
    ]);
    expect(render(cleanup)).toContain('data-attention-source="task"');
  });

  test("a superseded attempt never flags the current task", () => {
    // Legacy rows without `current`: two attempts of one implementer, the earlier still marked failed.
    const detail = detailWith(
      [
        agentRow(50, { subtask_id: 701, state: "failed", attention_reason: "turn_failed", attention_message: "The turn failed." }),
        agentRow(51, { subtask_id: 701, state: "working" }),
      ],
      { attention: null },
    );
    const model = agentsFor(detail, null);
    expect(model.current.map((r) => r.agent.id)).toEqual([51]);
    expect(model.earlier.map((r) => r.agent.id)).toEqual([50]);
    expect(attentionItems(detail, null)).toEqual([]);
    expect(detailDisplayStatus(detail).state).toBe("working");
    const html = render(detail, "agents");
    expect(html).not.toContain("data-agent-attention");
    expect(html).not.toContain('data-attention-badge');
    // An active earlier attempt still derived as current is outranked by the latest of its group.
    const active = detailWith(
      [
        agentRow(60, { subtask_id: 701, state: "asking_for_input", attention_reason: "agent_question", attention_message: "old?" }),
        agentRow(61, { subtask_id: 701, state: "working" }),
      ],
      { attention: null },
    );
    expect(attentionItems(active, null)).toEqual([]);
  });

  test("agent attention text is Hub's plain-language reason and message", () => {
    const [agent] = decodeTaskAgents({ data: [agentRow(1, { attention_reason: "publish_failed", attention_message: "The branch could not be pushed." })] })!;
    expect(agentAttentionText(agent!)).toBe("Publishing failed: The branch could not be pushed.");
    const [quiet] = decodeTaskAgents({ data: [agentRow(2, { attention_reason: "start_failed" })] })!;
    expect(agentAttentionText(quiet!)).toBe("Start failed");
    const [none] = decodeTaskAgents({ data: [agentRow(3)] })!;
    expect(agentAttentionText(none!)).toBeNull();
  });
});

// ── Request trace: browsing reads, and only reads ─────────────────────────────────────────────

interface TracedRequest {
  method: string;
  url: string;
  body: unknown;
}

const realFetch = globalThis.fetch;
afterEach(() => {
  globalThis.fetch = realFetch;
});

/**
 * Records every request the panel sends through the bridge's `/api/send`, answering from `reply`
 * (`undefined` fails the bridge call itself).
 */
function traceBridge(reply: (method: string, url: string) => { status: number; body: unknown } | undefined) {
  const trace: TracedRequest[] = [];
  globalThis.fetch = (async (_url: string, init: { body: string }) => {
    const payload = JSON.parse(init.body) as { method: string; url: string; body: string | null };
    trace.push({ method: payload.method, url: payload.url, body: payload.body });
    const answer = reply(payload.method, payload.url);
    if (!answer) return new Response("bridge down", { status: 502 });
    return new Response(
      JSON.stringify({ status: answer.status, body: JSON.stringify(answer.body), error: answer.status >= 400 ? "Station unavailable" : null }),
      { status: 200 },
    );
  }) as unknown as typeof fetch;
  const bridge = { url: "http://127.0.0.1:4000", token: "t" };
  // As App.tsx's `gatewayAnswer`: a GET below `/api/v1` through `orbitGatewaySend`.
  const get = async (path: string): Promise<GatewayAnswer> => {
    const res = await orbitGatewaySend(bridge, "GET", `https://gateway.orbit/api/v1${path}`);
    return { status: res.status, body: res.body, error: res.error, code: res.code };
  };
  return { trace, get };
}

const MUTATION = /\/(wake|start|cancel|complete|request-changes|archive)(\?|$)/;

describe("recorded request trace: browsing never wakes or clears attention", () => {
  test("open, refresh, tab switch, failed reads and reopening a sleeping task only GET", async () => {
    let agentsDown = false;
    let taskDown = false;
    const { trace, get } = traceBridge((_method, url) => {
      if (url.includes("/history")) return agentsDown ? { status: 503, body: { message: "down" } } : { status: 200, body: { data: { task_id: TASK_ID, archived_at: null, attempts: [] }, meta: { next_cursor: null } } };
      if (url.endsWith(`/tasks/${TASK_ID}/agents`)) return agentsDown ? undefined : { status: 200, body: { data: SIBLINGS } };
      if (url.endsWith(`/tasks/${TASK_ID}`)) return taskDown ? { status: 503, body: { message: "down" } } : { status: 200, body: { data: hubTask() } };
      if (url.includes("/instances")) return { status: 200, body: { data: [], meta: { next_cursor: null } } };
      return { status: 404, body: {} };
    });

    // Open.
    const opened = await readTaskDetail(get, TASK_ID);
    if (!opened.ok) throw new Error("open failed");
    expect(opened.detail.hub?.power).toBe("asleep");
    expect(opened.detail.hub?.available_actions).toContain("wake");
    await readTaskHistory(get, TASK_ID, opened.detail.archived_at);
    const openedItems = attentionItems(opened.detail, null).map((i) => i.label);
    expect(openedItems).toHaveLength(2);

    // Tab switches render, and send nothing.
    const before = trace.length;
    for (const tab of ["brief", "subtasks", "agents", "evidence"] as const) render(opened.detail, tab);
    render(opened.detail, "agents", 702);
    expect(trace.length).toBe(before);

    // Quiet refresh.
    const refreshed = await readTaskDetail(get, TASK_ID, opened.detail);
    if (!refreshed.ok) throw new Error("refresh failed");
    expect(attentionItems(refreshed.detail, null).map((i) => i.label)).toEqual(openedItems);

    // Failed reads: /agents and history down, then the task itself.
    agentsDown = true;
    const partial = await readTaskDetail(get, TASK_ID, refreshed.detail);
    if (!partial.ok) throw new Error("partial read failed");
    expect(attentionItems(partial.detail, null).map((i) => i.label)).toEqual(openedItems);
    const failedHistory = await readTaskHistory(get, TASK_ID, null);
    expect(failedHistory.status).toBe("failed");
    taskDown = true;
    const failed = await readTaskDetail(get, TASK_ID, partial.detail);
    expect(failed.ok).toBe(false);

    // Reopening the sleeping task (back, then open again): a fresh read, still asleep, still asking.
    agentsDown = false;
    taskDown = false;
    const reopened = await readTaskDetail(get, TASK_ID);
    if (!reopened.ok) throw new Error("reopen failed");
    await readTaskHistory(get, TASK_ID, reopened.detail.archived_at);
    expect(reopened.detail.hub?.power).toBe("asleep");
    expect(attentionItems(reopened.detail, null).map((i) => i.label)).toEqual(openedItems);
    const html = render(reopened.detail);
    expect(html).toContain('data-attention-badge="question"');
    expect(html).toContain('data-attention-badge="attention"');
    // Read-only without an action host: no wake button, even though Hub offers wake.
    expect(html).not.toMatch(/<button[^>]*>[^<]*Wake/);

    // The whole trace: GETs only, no body, nothing that wakes, starts or changes the task.
    expect(trace.length).toBeGreaterThan(0);
    for (const request of trace) {
      expect([request.method, request.url]).toEqual(["GET", request.url]);
      expect(request.body).toBeNull();
      expect(MUTATION.test(new URL(request.url).pathname)).toBe(false);
    }
    const paths = new Set(trace.map((r) => new URL(r.url).pathname));
    expect([...paths].sort()).toEqual(
      [`/api/v1/tasks/${TASK_ID}`, `/api/v1/tasks/${TASK_ID}/agents`, `/api/v1/tasks/${TASK_ID}/history`, "/api/v1/instances"].sort(),
    );
  });
});
