// The read-only Hub history viewer (slice 4D-4): agents on a removed task instance open their kept
// conversation in the panel from `GET /tasks/{task}/history?attempt={id}` instead of sending
// `openTaskAgent`; live and sleeping ones keep the native open. Retries and child threads are
// picked explicitly, the view starts at the first message, incomplete exports keep what was
// captured, and an archive, an access loss or an SSE invalidation clears the content at once,
// in memory only, with no storage, cache or WebMCP leakage.
import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { renderToStaticMarkup } from "react-dom/server";
import { TaskDetailView, type TaskDetailViewProps } from "../src/components/TaskDetailView";
import {
  type ViewerGate,
  TaskHistoryContent,
  TaskHistoryView,
  shownAttemptId,
  viewerGate,
} from "../src/components/TaskHistoryView";
import {
  HistoryViewerSession,
  type OpenTaskAgentAction,
  type ViewerState,
  agentRoute,
  decodeHistoryContentPage,
  instanceRemoved,
  openAgent,
  readHistoryAttempt,
  scrollToFirstMessage,
  viewerAttempts,
} from "../src/lib/historyViewer";
import { normalizeTaskDetail } from "../src/lib/detail";
import { type GatewayAnswer, newlyArchived, settleHistory } from "../src/lib/loading";
import { decodeTaskAgents, decodeTaskHistoryPage, mergeTaskDetailAgents } from "../src/lib/omega";
import { buildTasksTools } from "../src/lib/tools";
import type { HubInstanceState, TaskDetail, TaskHistoryState, TaskStatus } from "../src/types";
import { hubProject } from "./hubFixtures";

const TASK_ID = 600;
const SECRET = "SECRET-MESSAGE-TEXT";
const SECRET_TOOL = "SECRET-TOOL-TEXT";

function ok(body: unknown): GatewayAnswer {
  return { status: 200, body, error: null, code: null };
}

/** An attempt as `evidence/history.rs` `read` shows it, with its export's content. */
function attempt(id: number, agentId: number | null, status: string, extra: Record<string, unknown> = {}) {
  return {
    id,
    agent_id: agentId,
    role: "implementer",
    subtask_id: null,
    conn: { environment_id: "env-1", thread_id: `thread-${id}`, link: `conn://thread/env-1/thread-${id}` },
    provider: "codex",
    model: "test-model",
    effort: "high",
    accepted_at: "2026-01-01 00:00:00+00:00",
    history: {
      status,
      reason: null,
      omitted: null,
      envelope_version: 1,
      exported_at: "2026-01-01 00:00:00+00:00",
      messages:
        status === "complete" || status === "incomplete"
          ? [
              { itemId: `m-${id}-1`, type: "user_message", role: "user", text: `${SECRET} first ${id}` },
              { itemId: `m-${id}-2`, type: "assistant_message", role: "assistant", text: `${SECRET} reply ${id}` },
            ]
          : null,
      tool_activity: status === "complete" || status === "incomplete" ? [{ tool: "bash", status: "completed", summary: SECRET_TOOL }] : null,
    },
    children: [],
    ...extra,
  };
}

function page(attempts: unknown[], archivedAt: string | null = null) {
  return { data: { task_id: TASK_ID, archived_at: archivedAt, attempts }, meta: { next_cursor: null } };
}

/** The availability the panel already read (`readTaskHistory`): content dropped by `omega.ts`. */
function availability(attempts: unknown[]): TaskHistoryState {
  return { taskId: TASK_ID, status: "loaded", history: { ...decodeTaskHistoryPage(page(attempts))!.history, truncated: false } };
}

function hub(instance_state: HubInstanceState) {
  return {
    power: instance_state === "awake" ? "awake" : instance_state === "asleep" ? "asleep" : "unknown",
    setup: "ready",
    station: instance_state === "awake" ? "usable" : "unavailable",
    instance_state,
    instance_id: instance_state === "missing" || instance_state === "unknown" ? null : 91,
    available_actions: instance_state === "asleep" ? ["wake"] : [],
    review_approval_id: null,
  };
}

function detail(status: TaskStatus, state: HubInstanceState | null, extra: Record<string, unknown> = {}): TaskDetail {
  const task = normalizeTaskDetail({
    data: {
      id: TASK_ID,
      project: hubProject,
      title: "Ship the viewer",
      brief: "Read history.",
      status,
      subtasks: [],
      ...(state ? { hub: hub(state) } : {}),
      ...extra,
    },
  })!;
  return mergeTaskDetailAgents(
    task,
    decodeTaskAgents({
      data: [
        { id: 41, role: "implementer", state: "done", conn: { environment_id: "env-1", thread_id: "live-41" } },
        // No Conn thread: only Hub's kept history can show it.
        { id: 42, role: "reviewer", state: "done", conn: null },
      ],
    }),
  );
}

function tabProps(task: TaskDetail, extra: Partial<TaskDetailViewProps> = {}): TaskDetailViewProps {
  return {
    navigation: { taskId: TASK_ID, subtaskId: null, tab: "agents" },
    detail: task,
    error: null,
    listTitle: task.title,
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

/** A read that waits until the test settles it. */
function pending(): { get: (path: string) => Promise<GatewayAnswer>; paths: string[]; settle: (a: GatewayAnswer) => void } {
  const paths: string[] = [];
  let settle: (a: GatewayAnswer) => void = () => {};
  return {
    paths,
    settle: (a) => settle(a),
    get: (path) => {
      paths.push(path);
      return new Promise((done) => {
        settle = done;
      });
    },
  };
}

function content(gate: ViewerGate, state: ViewerState, attemptId: number | null = null, child: number | null = null): string {
  return renderToStaticMarkup(
    <TaskHistoryContent
      title="Ship the viewer"
      detail="Implementer · test-model"
      gate={gate}
      state={state}
      attemptId={attemptId}
      child={child}
      onPickAttempt={() => {}}
      onPickChild={() => {}}
    />,
  );
}

async function loaded(rows: unknown[], id: number): Promise<ViewerState> {
  const session = new HistoryViewerSession(async () => ok(page(rows)), TASK_ID);
  await session.load(id);
  return session.snapshot();
}

describe("which agents open the read-only history", () => {
  test("a removed instance opens history: missing, removing, archived, and ended tasks whose binding went", () => {
    expect(instanceRemoved(detail("running", "missing"))).toBe(true);
    expect(instanceRemoved(detail("running", "removing"))).toBe(true);
    // Hub observes every ended task as `unknown` once its binding is removed.
    expect(instanceRemoved(detail("completed", "unknown"))).toBe(true);
    expect(instanceRemoved(detail("cancelled", "unassigned"))).toBe(true);
    expect(instanceRemoved(detail("failed", "missing"))).toBe(true);
    expect(instanceRemoved(detail("completed", "unknown", { archived_at: "2026-01-03 00:00:00+00:00" }))).toBe(true);
  });

  test("live and sleeping instances keep the native open; not knowing never counts as removed", () => {
    for (const state of ["awake", "asleep", "waking", "creating", "failed"] as const) {
      expect(instanceRemoved(detail("running", state))).toBe(false);
    }
    // An open task Hub cannot read the inventory for, or a read without `hub` at all.
    expect(instanceRemoved(detail("running", "unknown"))).toBe(false);
    expect(instanceRemoved(detail("completed", null))).toBe(false);
    expect(instanceRemoved(detail("running", "unassigned"))).toBe(false);
  });

  test("the route follows the task, never a stale row", () => {
    const pick = { agentId: 41, environmentId: "env-1", threadId: "live-41" };
    expect(agentRoute(detail("completed", "unknown"), pick)).toEqual({ kind: "history", agentId: 41 });
    expect(agentRoute(detail("running", "asleep"), pick)).toEqual({ kind: "native", environmentId: "env-1", threadId: "live-41" });
    expect(agentRoute(detail("running", "awake"), { ...pick, environmentId: null, threadId: null })).toEqual({ kind: "none" });
    // A history row whose task is no longer shown falls back to nothing, never the live thread.
    expect(agentRoute(null, { ...pick, via: "history" })).toEqual({ kind: "none" });
  });

  test("a removed agent never dispatches openTaskAgent; a sleeping one dispatches exactly once", async () => {
    const sent: OpenTaskAgentAction[] = [];
    const shown: number[] = [];
    const deps = { dispatch: async (a: OpenTaskAgentAction) => void sent.push(a), showHistory: (id: number) => void shown.push(id) };
    const open = { agentId: 41, environmentId: "env-1", threadId: "live-41", title: "Ship the viewer", detail: "Implementer" };

    for (const removed of [detail("completed", "unknown"), detail("running", "missing"), detail("running", "removing")]) {
      expect(await openAgent(removed, TASK_ID, open, deps)).toBe("history");
    }
    expect(await openAgent(detail("completed", "unknown"), TASK_ID, { ...open, agentId: 42, environmentId: null, threadId: null }, deps)).toBe(
      "history",
    );
    expect(sent).toEqual([]);
    expect(shown).toEqual([41, 41, 41, 42]);

    expect(await openAgent(detail("running", "asleep"), TASK_ID, open, deps)).toBe("native");
    expect(await openAgent(detail("running", "awake"), TASK_ID, open, deps)).toBe("native");
    expect(sent).toEqual([
      { action: "openTaskAgent", environmentId: "env-1", threadId: "live-41", taskId: TASK_ID, agentLabel: "Ship the viewer", agentRole: "Implementer" },
      { action: "openTaskAgent", environmentId: "env-1", threadId: "live-41", taskId: TASK_ID, agentLabel: "Ship the viewer", agentRole: "Implementer" },
    ]);
    expect(shown).toHaveLength(4);
  });

  test("agent rows: removed rows open history (even without a thread); live rows open natively", () => {
    const kept = availability([attempt(100, 41, "complete"), attempt(101, 42, "complete")]);
    const removed = renderToStaticMarkup(<TaskDetailView {...tabProps(detail("completed", "unknown"), { history: kept })} />);
    expect(removed.match(/data-agent-opens="history"/g)).toHaveLength(2);
    expect(removed).not.toContain('data-agent-opens="native"');

    const asleep = renderToStaticMarkup(<TaskDetailView {...tabProps(detail("running", "asleep"), { history: kept })} />);
    expect(asleep.match(/data-agent-opens="native"/g)).toHaveLength(1);
    expect(asleep).not.toContain('data-agent-opens="history"');

    // A removed agent with neither a thread nor kept attempts stays a plain row.
    const none = renderToStaticMarkup(<TaskDetailView {...tabProps(detail("completed", "unknown"), { history: availability([]) })} />);
    expect(none.match(/data-agent-opens="history"/g)).toHaveLength(1);
  });
});

describe("the targeted attempt read", () => {
  test("reads by the conversation row ID, never the agent ID or ordinal", async () => {
    const paths: string[] = [];
    // Row 2 belongs to agent 41; agent 41's ID is not an attempt ID.
    const read = await readHistoryAttempt(async (path) => {
      paths.push(path);
      return ok(page([attempt(2, 41, "complete")]));
    }, TASK_ID, 2);
    expect(paths).toEqual([`/tasks/${TASK_ID}/history?attempt=2`]);
    expect(read.status).toBe("loaded");
    if (read.status === "loaded") {
      expect(read.attempt.id).toBe(2);
      expect(read.attempt.main.messages.map((m) => m.text)).toEqual([`${SECRET} first 2`, `${SECRET} reply 2`]);
      expect(read.attempt.main.tools).toEqual([{ key: "t0", name: "bash", status: "completed", detail: SECRET_TOOL }]);
    }
  });

  test("viewer attempts match by agent_id first, by environment and thread only without one", () => {
    const state = availability([attempt(41, 7, "complete"), attempt(2, 41, "incomplete"), attempt(9, null, "complete")]);
    expect(viewerAttempts({ id: 41, conn: { environment_id: "env-1", thread_id: "thread-41" } }, state).map((a) => a.id)).toEqual([2]);
    expect(viewerAttempts({ id: 3, conn: { environment_id: "env-1", thread_id: "thread-9" } }, state).map((a) => a.id)).toEqual([9]);
    expect(viewerAttempts({ id: 9, conn: null }, state)).toEqual([]);
  });

  test("403 node_access.required is an access denial and 404 not_found is unavailable", async () => {
    const denied = await readHistoryAttempt(
      async () => ({ status: 403, body: null, error: "Reading a task's conversation history needs Gateway access.", code: "node_access.required" }),
      TASK_ID,
      5,
    );
    expect(denied.status).toBe("denied");
    const missing = await readHistoryAttempt(
      async () => ({ status: 404, body: null, error: "attempt 5 is not an attempt of task 600", code: "not_found" }),
      TASK_ID,
      5,
    );
    expect(missing.status).toBe("unavailable");
    const broken = await readHistoryAttempt(async () => ({ status: 500, body: null, error: "boom", code: "internal" }), TASK_ID, 5);
    expect(broken.status).toBe("failed");
    const thrown = await readHistoryAttempt(async () => {
      throw new Error("bridge down");
    }, TASK_ID, 5);
    expect(thrown.status).toBe("failed");
    expect(await readHistoryAttempt(async () => ok({ nope: true }), TASK_ID, 5)).toMatchObject({ status: "failed" });
    // A page that names another attempt is not this one's.
    expect(await readHistoryAttempt(async () => ok(page([attempt(6, 41, "complete")])), TASK_ID, 5)).toMatchObject({ status: "unavailable" });
    // Never a non-positive ID.
    let calls = 0;
    expect(await readHistoryAttempt(async () => (calls++, ok(page([]))), TASK_ID, 0)).toMatchObject({ status: "unavailable" });
    expect(calls).toBe(0);
  });

  test("an archived page reads as archived, without content", async () => {
    const read = await readHistoryAttempt(async () => ok(page([attempt(5, 41, "archived")], "2026-01-03 00:00:00+00:00")), TASK_ID, 5);
    expect(read).toEqual({ status: "archived" });
  });

  test("an incomplete export keeps its partial messages, tool activity and omission notice", async () => {
    const row = attempt(101, 41, "incomplete");
    row.history.reason = "item_too_large: an exported entry exceeds the reply budget by itself" as never;
    row.history.omitted = { items: 3, oversized_items: ["item-9"] } as never;
    (row.history.messages as unknown[]).push({ itemId: "m-x", type: "assistant_message", role: "assistant", text: null, textOmitted: true });
    const state = await loaded([row], 101);
    expect(state.phase).toBe("loaded");
    if (state.phase !== "loaded") return;
    expect(state.attempt.main.status).toBe("incomplete");
    expect(state.attempt.main.messages).toHaveLength(3);
    expect(state.attempt.main.messages[2]).toMatchObject({ textOmitted: true, text: null });
    const html = content(viewerGate({ id: 41, conn: null }, availability([row]), null), state, 101);
    expect(html).toContain("data-history-incomplete");
    expect(html).toContain("item_too_large");
    expect(html).toContain("Left out: {&quot;items&quot;:3,&quot;oversized_items&quot;:[&quot;item-9&quot;]}");
    expect(html).toContain(`${SECRET} first 101`);
    expect(html).toContain(SECRET_TOOL);
    expect(html).toContain("Text not kept.");
  });

  test("the availability decoder still strips content", () => {
    const decoded = decodeTaskHistoryPage(page([attempt(1, 41, "complete")]));
    expect(JSON.stringify(decoded)).not.toContain(SECRET);
    // Only the viewer's own decoder reads it.
    expect(JSON.stringify(decodeHistoryContentPage(page([attempt(1, 41, "complete")]), 1))).toContain(SECRET);
  });
});

describe("retry and child selection", () => {
  const rows = [
    attempt(100, 41, "complete"),
    attempt(101, 41, "incomplete", {
      children: [
        { conn: { environment_id: "env-1", thread_id: "child-a" }, history: { status: "complete", messages: [{ type: "user_message", role: "user", text: "child A text" }], tool_activity: [] } },
        { conn: { environment_id: "env-1", thread_id: "child-b" }, history: { status: "unavailable", messages: null, tool_activity: null } },
      ],
    }),
  ];
  const state = availability(rows);
  const agent = { id: 41, conn: { environment_id: "env-1", thread_id: "live-41" } };

  test("the latest attempt shows first; a pick stands while it is still offered", () => {
    const gate = viewerGate(agent, state, null);
    expect(gate.kind).toBe("attempts");
    if (gate.kind !== "attempts") return;
    expect(shownAttemptId(gate.attempts, null)).toBe(101);
    expect(shownAttemptId(gate.attempts, 100)).toBe(100);
    expect(shownAttemptId(gate.attempts, 999)).toBe(101);
    expect(shownAttemptId([], null)).toBeNull();
  });

  test("several attempts and child threads are offered as explicit picks", async () => {
    const gate = viewerGate(agent, state, null);
    const shown = await loaded(rows, 101);
    const html = content(gate, shown, 101);
    expect(html).toContain('aria-label="Attempts"');
    expect(html).toMatch(/aria-selected="true" data-pick="101"/);
    expect(html).toMatch(/aria-selected="false" data-pick="100"/);
    expect(html).toContain('aria-label="Threads"');
    expect(html).toMatch(/aria-selected="true" data-pick="main"/);
    expect(html).toContain('data-pick="child-0"');
    expect(html).toContain('data-pick="child-1"');
    expect(html).toContain(`${SECRET} first 101`);
    expect(html).not.toContain("child A text");

    const child = content(gate, shown, 101, 0);
    expect(child).toContain("child A text");
    expect(child).not.toContain(`${SECRET} first 101`);
    expect(content(gate, shown, 101, 1)).toContain('data-history-state="unavailable"');
  });

  test("one attempt without children offers no picker", async () => {
    const one = [attempt(100, 41, "complete")];
    const html = content(viewerGate(agent, availability(one), null), await loaded(one, 100), 100);
    expect(html).not.toContain('role="tablist"');
  });
});

describe("the view starts at the first message", () => {
  test("the first message is marked and comes before every other message", async () => {
    const rows = [attempt(100, 41, "complete")];
    const html = content(viewerGate({ id: 41, conn: null }, availability(rows), null), await loaded(rows, 100), 100);
    expect(html.match(/data-first-message/g)).toHaveLength(1);
    const first = html.indexOf("data-first-message");
    expect(first).toBeLessThan(html.indexOf(`${SECRET} first 100`));
    expect(html.indexOf(`${SECRET} first 100`)).toBeLessThan(html.indexOf(`${SECRET} reply 100`));
  });

  test("scrolling puts the first message at the top, or the top when there is none", () => {
    const container = { scrollTop: 480 };
    scrollToFirstMessage(container, { offsetTop: 96 }, 0);
    expect(container.scrollTop).toBe(96);
    scrollToFirstMessage(container, null);
    expect(container.scrollTop).toBe(0);
    expect(() => scrollToFirstMessage(null, { offsetTop: 1 })).not.toThrow();
  });
});

describe("states the viewer shows", () => {
  const agent = { id: 41, conn: null };
  test("complete, archived, denied, unavailable and checking", async () => {
    const rows = [attempt(100, 41, "complete")];
    const complete = content(viewerGate(agent, availability(rows), null), await loaded(rows, 100), 100);
    expect(complete).toContain('data-history-export="complete"');
    expect(content({ kind: "archived" }, { phase: "idle" })).toContain('data-history-state="archived"');
    expect(viewerGate(agent, { taskId: TASK_ID, status: "failed", failure: "access", message: "no" }, null)).toEqual({ kind: "denied" });
    expect(content({ kind: "denied" }, { phase: "idle" })).toContain('data-history-state="denied"');
    expect(viewerGate(agent, availability([]), null).kind).toBe("unavailable");
    expect(viewerGate(agent, { taskId: TASK_ID, status: "failed", failure: "not_found", message: "no" }, null).kind).toBe("unavailable");
    expect(viewerGate(agent, null, null)).toEqual({ kind: "checking" });
    expect(viewerGate(agent, { taskId: TASK_ID, status: "archived", archived_at: "t" }, null)).toEqual({ kind: "archived" });
  });

  test("an archive or an access loss hides content the session still holds", async () => {
    const rows = [attempt(100, 41, "complete")];
    const held = await loaded(rows, 100);
    expect(content(viewerGate(agent, availability(rows), "2026-01-03 00:00:00+00:00"), held, 100)).not.toContain(SECRET);
    expect(
      content(viewerGate(agent, { taskId: TASK_ID, status: "failed", failure: "access", message: "x" }, null), held, 100),
    ).not.toContain(SECRET);
  });

  test("the viewer is read-only: no composer, input or live-open control", async () => {
    const rows = [attempt(100, 41, "complete")];
    const session = new HistoryViewerSession(async () => ok(page(rows)), TASK_ID);
    await session.load(100);
    const html = renderToStaticMarkup(
      <TaskHistoryView
        taskId={TASK_ID}
        title="Ship the viewer"
        detail="Implementer"
        agent={agent}
        history={availability(rows)}
        archivedAt={null}
        session={session}
        epoch={0}
        onClose={() => {}}
      />,
    );
    expect(html).toContain("Read-only");
    expect(html).toContain(`${SECRET} first 100`);
    expect(html).not.toMatch(/<textarea|<input|contenteditable|<form/i);
  });
});

describe("invalidation clears content at once", () => {
  test("an archive during the fetch drops the answer and shows archived", async () => {
    const read = pending();
    const session = new HistoryViewerSession(read.get, TASK_ID);
    const load = session.load(100);
    expect(session.snapshot()).toEqual({ phase: "loading", attemptId: 100 });
    session.archive();
    read.settle(ok(page([attempt(100, 41, "complete")])));
    await load;
    expect(session.snapshot()).toEqual({ phase: "archived" });
    expect(JSON.stringify(session.snapshot())).not.toContain(SECRET);
  });

  test("an SSE invalidation clears loaded content synchronously and drops the read in flight", async () => {
    const read = pending();
    const session = new HistoryViewerSession(read.get, TASK_ID);
    let notified = 0;
    session.subscribe(() => notified++);
    const first = session.load(100);
    read.settle(ok(page([attempt(100, 41, "complete")])));
    await first;
    expect(session.snapshot().phase).toBe("loaded");

    // The reload after an invalidation is in flight when a second invalidation lands.
    const again = session.load(100);
    session.invalidate();
    expect(session.snapshot()).toEqual({ phase: "idle" });
    read.settle(ok(page([attempt(100, 41, "complete")])));
    await again;
    expect(session.snapshot()).toEqual({ phase: "idle" });
    expect(notified).toBeGreaterThanOrEqual(3);
  });

  test("a newer pick overtakes an older read", async () => {
    const answers: Array<(a: GatewayAnswer) => void> = [];
    const session = new HistoryViewerSession((path) => new Promise((done) => void answers.push(done)), TASK_ID);
    const older = session.load(100);
    const newer = session.load(101);
    answers[1]!(ok(page([attempt(101, 41, "complete")])));
    answers[0]!(ok(page([attempt(100, 41, "complete")])));
    await Promise.all([older, newer]);
    const state = session.snapshot();
    expect(state.phase === "loaded" && state.attempt.id).toBe(101);
  });

  test("close (dispose) drops everything and refuses later reads", async () => {
    const read = pending();
    const session = new HistoryViewerSession(read.get, TASK_ID);
    const load = session.load(100);
    session.dispose();
    read.settle(ok(page([attempt(100, 41, "complete")])));
    await load;
    expect(session.snapshot()).toEqual({ phase: "idle" });
    await session.load(100);
    expect(read.paths).toHaveLength(1);
    expect(session.isDisposed).toBe(true);
  });

  test("the panel wires SSE invalidation, archive, access loss, navigation and close to the viewer", () => {
    const app = readFileSync(new URL("../src/App.tsx", import.meta.url), "utf8");
    const sse = app.slice(app.indexOf('event === "orbit.tasks.invalidation"'), app.indexOf("const listPoll"));
    expect(sse).toContain("invalidateViewer()");
    // Every place the open task's data is cleared or left also closes the viewer.
    expect(app.match(/closeViewer\(\);/g)!.length).toBeGreaterThanOrEqual(8);
    expect(app).toContain("archivedAt={shownTask?.archived_at ?? null}");
  });
});

describe("no persistent storage, cache, log or WebMCP leakage", () => {
  const writes: string[] = [];
  const logged: string[] = [];
  const saved: Record<string, unknown> = {};
  const originals = { ...console };
  beforeEach(() => {
    writes.length = 0;
    logged.length = 0;
    const storage = {
      getItem: () => null,
      setItem: (key: string, value: string) => void writes.push(`${key}=${value}`),
      removeItem: () => {},
      clear: () => {},
      key: () => null,
      length: 0,
    };
    for (const name of ["localStorage", "sessionStorage"]) {
      saved[name] = (globalThis as Record<string, unknown>)[name];
      (globalThis as Record<string, unknown>)[name] = storage;
    }
    for (const level of ["log", "info", "debug", "warn", "error"] as const) {
      console[level] = (...args: unknown[]) => void logged.push(args.map(String).join(" "));
    }
  });
  afterEach(() => {
    for (const name of ["localStorage", "sessionStorage"]) (globalThis as Record<string, unknown>)[name] = saved[name];
    Object.assign(console, originals);
  });

  test("reading and showing content writes nothing to storage or logs", async () => {
    const rows = [attempt(100, 41, "complete")];
    const session = new HistoryViewerSession(async () => ok(page(rows)), TASK_ID);
    await session.load(100);
    renderToStaticMarkup(
      <TaskHistoryView
        taskId={TASK_ID}
        title="t"
        detail="d"
        agent={{ id: 41, conn: null }}
        history={availability(rows)}
        archivedAt={null}
        session={session}
        epoch={0}
        onClose={() => {}}
      />,
    );
    session.invalidate();
    expect(writes).toEqual([]);
    expect(logged.join("\n")).not.toContain(SECRET);
  });

  test("WebMCP tools never see viewer content", async () => {
    const rows = [attempt(100, 41, "complete")];
    const session = new HistoryViewerSession(async () => ok(page(rows)), TASK_ID);
    await session.load(100);
    const tools = buildTasksTools({
      state: () => ({ tasks: [detail("completed", "unknown")], query: "", settings: { hiddenLanes: [], hiddenInsights: [], insightPeriod: "7d" } as never, insights: null }),
      openTask: () => {},
      showBoard: () => {},
      setQuery: () => {},
      updateSettings: () => {},
      fetchInsights: async () => null,
    });
    const outputs: unknown[] = [];
    for (const tool of tools) {
      if (tool.annotations?.readOnlyHint) outputs.push(await tool.execute({}));
    }
    expect(outputs.length).toBeGreaterThan(0);
    expect(JSON.stringify(outputs)).not.toContain(SECRET);
    expect(JSON.stringify(outputs)).not.toContain(SECRET_TOOL);
  });

  test("the viewer's sources touch no storage, cache, logs or host actions", () => {
    for (const file of ["../src/lib/historyViewer.ts", "../src/components/TaskHistoryView.tsx"]) {
      const source = readFileSync(new URL(file, import.meta.url), "utf8").replace(/\/\/.*$|\/\*[\s\S]*?\*\//gm, "");
      expect(source).not.toMatch(/localStorage|sessionStorage|indexedDB|caches\.|console\.|dispatchHostAction|postMessage/);
    }
    // The viewer session never enters the snapshot WebMCP reads.
    const app = readFileSync(new URL("../src/App.tsx", import.meta.url), "utf8");
    const snapshot = app.slice(app.indexOf("const stateRef = useRef("), app.indexOf("const setBridgeIfChanged"));
    expect(snapshot).not.toMatch(/viewer/i);
  });
});

describe("Archive task closes and invalidates the viewer (4E-2)", () => {
  const ARCHIVED_AT = "2026-12-19T10:00:00Z";
  const app = () => readFileSync(new URL("../src/App.tsx", import.meta.url), "utf8");

  test("a detail read that newly names archived_at reports it, here or by someone else", () => {
    const before = detail("completed", "unassigned", { parent_id: null });
    const after = detail("completed", "unassigned", { parent_id: null, archived_at: ARCHIVED_AT });
    expect(newlyArchived(before, after)).toBe(ARCHIVED_AT);
    // First read of an already archived task: the history shows archived too.
    expect(newlyArchived(null, after)).toBe(ARCHIVED_AT);
    // Nothing new: still archived, or not archived.
    expect(newlyArchived(after, after)).toBeNull();
    expect(newlyArchived(before, before)).toBeNull();
    // Another task's earlier archive says nothing about this one.
    expect(newlyArchived({ ...after, id: TASK_ID + 1 }, after)).toBe(ARCHIVED_AT);
  });

  test("the panel closes the viewer and drops history reads on every newly read archive", () => {
    const src = app();
    const apply = src.slice(src.indexOf("const applyArchived = useCallback("), src.indexOf("const updateSettings"));
    expect(apply).toContain("closeViewer();");
    expect(apply).toContain("historyReqIdRef.current += 1;");
    expect(apply).toContain('setHistory({ taskId, status: "archived", archived_at: archivedAt });');
    // Quiet refreshes (SSE invalidation, polls) and the archive's own re-read both apply it.
    const load = src.slice(src.indexOf("const loadTaskDetail = useCallback("), src.indexOf("const loadHistory = useCallback("));
    expect(load).toContain("const archivedAt = newlyArchived(stateRef.current.detail, result.detail);");
    // The detail late history answers are checked against is set before they can land.
    expect(load).toContain("stateRef.current.detail = result.detail;");
    expect(load).toContain("if (archivedAt) applyArchived(taskId, archivedAt);");
    const sse = src.slice(src.indexOf('event === "orbit.tasks.invalidation"'), src.indexOf("const listPoll"));
    expect(sse).toContain("invalidateViewer();");
    expect(sse).toContain("void loadTaskDetail(selected, true);");
  });

  test("an open viewer's content goes at once and its late answer is dropped", async () => {
    const read = pending();
    const session = new HistoryViewerSession(read.get, TASK_ID);
    const first = session.load(100);
    read.settle(ok(page([attempt(100, 41, "complete")])));
    await first;
    expect(JSON.stringify(session.snapshot())).toContain(SECRET);
    // A reread is in flight when the archive is observed: closeViewer disposes the session.
    const late = session.load(100);
    session.dispose();
    expect(session.snapshot()).toEqual({ phase: "idle" });
    read.settle(ok(page([attempt(100, 41, "complete")])));
    await late;
    expect(session.snapshot()).toEqual({ phase: "idle" });
    expect(JSON.stringify(session.snapshot())).not.toContain(SECRET);
    // And it can never read again.
    await session.load(100);
    expect(read.paths).toHaveLength(2);
  });

  test("a late availability answer cannot bring back purged history", () => {
    const loaded = availability([attempt(100, 41, "complete")]);
    // The archive bumped the sequence: the read started before it is dropped.
    expect(settleHistory({ seq: 4, taskId: TASK_ID }, { seq: 5, selectedTaskId: TASK_ID, archivedAt: ARCHIVED_AT }, loaded)).toBeNull();
    // Even a read that kept its sequence shows archived, never the availability read before.
    expect(settleHistory({ seq: 5, taskId: TASK_ID }, { seq: 5, selectedTaskId: TASK_ID, archivedAt: ARCHIVED_AT }, loaded)).toEqual({
      taskId: TASK_ID,
      status: "archived",
      archived_at: ARCHIVED_AT,
    });
  });

  test("the archived task's agents open the viewer only to show archived", () => {
    const archived = detail("completed", "unassigned", { parent_id: null, archived_at: ARCHIVED_AT });
    expect(instanceRemoved(archived)).toBe(true);
    const html = renderToStaticMarkup(
      <TaskHistoryView
        taskId={TASK_ID}
        title="Ship the viewer"
        detail="Implementer"
        agent={archived.agents[0]!}
        history={{ taskId: TASK_ID, status: "archived", archived_at: ARCHIVED_AT }}
        archivedAt={ARCHIVED_AT}
        session={new HistoryViewerSession(async () => ok(page([attempt(100, 41, "complete")])), TASK_ID)}
        epoch={0}
        onClose={() => {}}
      />,
    );
    expect(html).not.toContain(SECRET);
    expect(html).not.toContain(SECRET_TOOL);
  });
});
