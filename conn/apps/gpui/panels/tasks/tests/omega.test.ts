import { describe, expect, test } from "bun:test";
import { extractTasksPage } from "../src/lib/board";
import { agentsFor, agentStateText, normalizeTaskDetail } from "../src/lib/detail";
import { agentDisplayStatus } from "../src/lib/status";
import {
  decodeTaskInsights,
  insightByProvider,
  insightChangeText,
  insightHint,
  insightResult,
  insightTrend,
  INSIGHTS,
} from "../src/lib/insights";
import {
  decodeHubState,
  decodeOmegaInsights,
  decodeTaskAgents,
  decodeTodoReadiness,
  decodeTasksPage,
  hydrateTaskWorkspaces,
  hydrateWorkspaces,
  instancesQueryFor,
  mergeTaskDetailAgents,
} from "../src/lib/omega";
import type { TaskSummary } from "../src/types";
import { HUB_REASON_KINDS, hubTaskFixture } from "./hubFixtures";

// The Omega task view, as `crates/conn-orbit/src/client.rs` tests read it.
const omegaTask = {
  id: 42,
  instance_id: null,
  parent_id: null,
  project: { id: 7, slug: "demo", name: "Demo", code: "DMO" },
  title: "Fix the demo",
  brief: "Deliver it",
  status: "waiting_for_review",
  pull_request: { number: 19, url: "https://example.test/pull/19", commit: "0123456789" },
  needs_attention: true,
  attention: { reason: "agent_question", message: "Which report?", since: "2026-12-09T12:00:00Z" },
  deliverables: [{ id: "check", type: "command", description: "Run checks", command: "cargo test", directory: "." }],
  subtasks: [
    {
      id: 44,
      parent_id: 42,
      position: 2,
      title: "Fix it",
      brief: "",
      status: "todo",
    },
    {
      id: 43,
      parent_id: 42,
      position: 1,
      title: "Read the report",
      brief: "Read it",
      status: "reviewing",
      deliverables: [{ id: "report", type: "review", description: "Check the report" }],
    },
  ],
};

const instanceRow = {
  id: 3482,
  name: "task-482",
  status: "active",
  power: "awake",
  node: "beast",
  project: "conn",
  project_id: 78,
  branch: "fix/demo",
  conn: { environment_id: "env-1", url: "https://task-482.beast.orbit" },
};

function linked(id: number, instanceId: number | null, slug = "conn"): TaskSummary {
  return {
    id,
    title: `Task ${id}`,
    status: "running",
    instance_id: instanceId,
    workspace: null,
    project: { id: 78, slug, name: "Conn" },
  };
}

describe("Orbit Omega task list", () => {
  test("decodes a page: attention kind and question, subtask counts and the cursor", () => {
    const page = decodeTasksPage({ data: [omegaTask], meta: { next_cursor: "3432" } })!;
    expect(page.nextCursor).toBe("3432");
    expect(page.skipped).toBe(0);
    const task = page.rows[0]!;
    expect(task.attention).toMatchObject({ kind: "question", question: "Which report?" });
    expect(task.subtask_counts).toEqual({ total: 2, todo: 1, running: 1, completed: 0, failed: 0, cancelled: 0 });
    expect(task.pull_request?.number).toBe(19);
    expect(task.workspace ?? null).toBeNull();
  });

  test("names each Hub attention reason's kind instead of collapsing it into failure", () => {
    const row = (reason: string) => ({ ...omegaTask, attention: { reason, message: "x", since: "2026-12-09T12:00:00Z" } });
    const page = decodeTasksPage({ data: Object.keys(HUB_REASON_KINDS).map(row), meta: { next_cursor: null } })!;
    expect(Object.fromEntries(page.rows.map((t) => [t.attention?.reason, t.attention?.kind]))).toEqual(HUB_REASON_KINDS);
    const approval = page.rows.find((t) => t.attention?.reason === "approval")!;
    expect(approval.attention?.question).toBeUndefined();
    expect(approval.attention).toMatchObject({ message: "x", since: "2026-12-09T12:00:00Z" });
    expect(page.nextCursor).toBeNull();
  });

  test("leaves out rows off the contract, not the page", () => {
    const page = decodeTasksPage({
      data: [
        omegaTask,
        { ...omegaTask, id: 43, status: "future_status" },
        { ...omegaTask, id: 44, pull_request: { number: 1, url: "u", state: "draft" } },
        { ...omegaTask, id: 45, attention: { kind: "mystery" } },
        { ...omegaTask, id: 46, project: null },
        { id: "47" },
        { ...omegaTask, id: 48, project: { id: 7, slug: null, name: null } },
        { ...omegaTask, id: 49, attention: "broken" },
      ],
    })!;
    // An unknown status or attention stays on the board, named as unknown.
    expect(page.rows.map((t) => t.id)).toEqual([42, 43, 45, 48]);
    expect(page.skipped).toBe(4);
    expect(page.rows[1]).toMatchObject({ status: "unknown", raw_status: "future_status" });
    expect(page.rows[2]!.attention?.kind).toBe("unknown");
    expect(page.rows[3]!.project).toMatchObject({ slug: "", name: "" });
  });

  test("rejects an envelope that is not a list", () => {
    expect(decodeTasksPage({ tasks: [omegaTask] })).toBeNull();
    expect(decodeTasksPage({ data: [], meta: { next_cursor: 5 } })).toBeNull();
    expect(extractTasksPage({ data: {} })).toEqual({ rows: [], nextCursor: null });
  });
});

describe("Orbit Omega task detail", () => {
  test("decodes the detail with subtasks in position order", () => {
    const detail = normalizeTaskDetail({ data: omegaTask })!;
    expect(detail.id).toBe(42);
    expect(detail.subtasks.map((s) => s.id)).toEqual([43, 44]);
    expect(detail.subtasks[0]!.deliverables[0]!.id).toBe("report");
    expect(detail.subtasks[1]!.deliverables).toEqual([]);
    expect(detail.attention?.kind).toBe("question");
    expect(detail.agents).toEqual([]);
  });

  test("sets aside literals it does not name instead of failing", () => {
    const detail = normalizeTaskDetail({
      data: {
        ...omegaTask,
        attention: "broken",
        pull_request: { number: 19, url: "u", state: "draft" },
        workspace: { instance_id: 1, name: "w", status: "active", power_state: "hibernating" },
      },
    })!;
    expect(detail.attention).toBeNull();
    expect(detail.pull_request?.state).toBeNull();
    expect(detail.workspace?.power_state).toBeNull();
  });
});

describe("Hub's full GET task contract (ext-tasks tasks.rs task_view, hub_state)", () => {
  test("decodes readiness, admission refusal, full attention and hub evidence", () => {
    const detail = normalizeTaskDetail({ data: hubTaskFixture })!;
    expect(detail.todo_readiness).toEqual({
      ready: false,
      issues: [{ code: "tasks.brief_invalid", message: "The brief has no Problem section." }],
    });
    expect(detail.last_admission_refusal).toBe("required check lint is failing");
    expect(detail.attention).toEqual({
      kind: "blocked",
      reason: "review_limit",
      message: "Changes requested three times",
      since: "2026-12-17T09:00:00Z",
    });
    expect(detail.start_waiting).toMatchObject({ code: "node_capacity", position: 2 });
    expect(detail.hub).toEqual({
      power: "asleep",
      setup: "ready",
      station: "unavailable",
      instance_state: "asleep",
      instance_id: 3482,
      available_actions: ["start", "cancel", "wake"],
      review_approval_id: null,
      unrecognized: [],
    });
    // The list reads the same contract.
    expect(decodeTasksPage({ data: [hubTaskFixture] })!.rows[0]!.hub?.instance_state).toBe("asleep");
  });

  test("every hub literal Hub returns decodes as itself", () => {
    for (const power of ["unknown", "awake", "asleep"]) expect(decodeHubState({ power })!.power).toBe(power as never);
    for (const setup of ["unknown", "ready", "not_ready"]) expect(decodeHubState({ setup })!.setup).toBe(setup as never);
    for (const station of ["unknown", "unavailable", "usable"]) expect(decodeHubState({ station })!.station).toBe(station as never);
    for (const s of ["unassigned", "creating", "asleep", "waking", "awake", "failed", "removing", "missing", "unknown"]) {
      expect(decodeHubState({ instance_state: s })!.instance_state).toBe(s as never);
    }
    expect(decodeHubState({ instance_state: "awake" })!.unrecognized).toEqual([]);
  });

  test("unknown evidence reads as unknown and keeps Hub's word", () => {
    const hub = decodeHubState({
      power: "hibernating",
      setup: 3,
      station: "usable",
      instance_state: "migrating",
      available_actions: ["wake", "teleport", 5],
    })!;
    expect(hub).toMatchObject({ power: "unknown", setup: "unknown", station: "usable", instance_state: "unknown" });
    expect(hub.available_actions).toEqual(["wake", "teleport"]);
    expect(hub.unrecognized).toEqual([
      { field: "power", value: "hibernating" },
      { field: "setup", value: "3" },
      { field: "instance_state", value: "migrating" },
      { field: "available_actions", value: "teleport" },
    ]);
    // A missing or null `hub` is no evidence, not unknown evidence.
    expect(decodeHubState(null)).toBeNull();
    expect(normalizeTaskDetail({ data: { ...hubTaskFixture, hub: undefined } })!.hub ?? null).toBeNull();
    expect(decodeHubState({})).toMatchObject({ power: "unknown", setup: "unknown", station: "unknown", instance_state: "unknown" });
  });

  test("readiness off the contract reads as absent; bad issues are dropped", () => {
    expect(decodeTodoReadiness({ ready: "yes" })).toBeNull();
    expect(decodeTodoReadiness({ ready: true })).toEqual({ ready: true, issues: [] });
    expect(decodeTodoReadiness({ ready: false, issues: [{ code: "x" }, { code: "a", message: "b" }] })).toEqual({
      ready: false,
      issues: [{ code: "a", message: "b" }],
    });
  });

  test("subtask attention uses Hub's reasons too", () => {
    const detail = normalizeTaskDetail({
      data: { ...omegaTask, subtasks: [{ id: 43, position: 1, title: "s", status: "running", attention: { reason: "node_offline" } }] },
    })!;
    expect(detail.subtasks[0]).toMatchObject({ status: "running", attention: { kind: "waiting", reason: "node_offline" } });
  });
});

describe("Orbit Omega workspace hydration", () => {
  test("gives tasks with an Instance and no workspace the Instance's workspace", () => {
    const [hydrated, untouched, noInstance] = hydrateWorkspaces(
      [linked(1, 3482), { ...linked(2, 3482), workspace: { instance_id: 9, name: "kept", status: "active" } }, linked(3, null)],
      [instanceRow, { id: "bad" }],
    );
    expect(hydrated!.workspace).toEqual({
      instance_id: 3482,
      name: "task-482",
      // The inventory's status and power are not lifecycle evidence; Hub's `hub` is.
      status: "",
      power_state: null,
      node: { id: 0, name: "beast" },
      branch: "fix/demo",
      conn_environment_id: "env-1",
    });
    expect(untouched!.workspace?.name).toBe("kept");
    expect(noInstance!.workspace).toBeNull();
  });

  test("never reads the inventory's status or power as lifecycle evidence", () => {
    const [task] = hydrateWorkspaces([linked(1, 5)], [{ id: 5, name: "x", status: "destroying", power: "asleep" }]);
    expect(task!.workspace).toMatchObject({ name: "x", status: "", power_state: null, node: null, branch: null });
  });

  test("joins Hub's verified instance first", () => {
    const task = { ...linked(1, 7), hub: { ...decodeHubState({ instance_id: 3482 })! } };
    const [hydrated] = hydrateWorkspaces([task], [instanceRow, { id: 7, name: "stale" }]);
    expect(hydrated!.workspace?.name).toBe("task-482");
    expect(instancesQueryFor([{ ...linked(1, null), hub: decodeHubState({ instance_id: 9 }) }])).not.toBeNull();
  });

  test("asks for Instances only when needed, narrowed to a lone task's project", () => {
    expect(instancesQueryFor([linked(1, null)])).toBeNull();
    expect(instancesQueryFor([linked(1, 5, "demo")])?.toString()).toBe("limit=200&project=demo");
    expect(instancesQueryFor([linked(1, 5), linked(2, 6)])?.toString()).toBe("limit=200");
  });

  test("follows Instance pages and stays best-effort when they fail", async () => {
    const paths: string[] = [];
    const pages: Record<string, unknown> = {
      "/instances?limit=200": { data: [{ id: 6, name: "first" }], meta: { next_cursor: "p2" } },
      "/instances?limit=200&cursor=p2": { data: [instanceRow], meta: { next_cursor: null } },
    };
    const tasks = [linked(1, 6), linked(2, 3482)];
    const hydrated = await hydrateTaskWorkspaces(tasks, async (path) => {
      paths.push(path);
      return pages[path];
    });
    expect(paths).toEqual(["/instances?limit=200", "/instances?limit=200&cursor=p2"]);
    expect(hydrated.map((t) => t.workspace?.name)).toEqual(["first", "task-482"]);

    const failed = await hydrateTaskWorkspaces(tasks, async () => {
      throw new Error("node_access.required");
    });
    expect(failed.map((t) => t.workspace)).toEqual([null, null]);

    // A cursor seen twice stops the read instead of looping.
    const looping = await hydrateTaskWorkspaces(tasks, async () => ({ data: [], meta: { next_cursor: "same" } }));
    expect(looping.map((t) => t.workspace)).toEqual([null, null]);

    let called = false;
    await hydrateTaskWorkspaces([linked(1, null)], async () => {
      called = true;
      return null;
    });
    expect(called).toBe(false);
  });
});

describe("Orbit Omega insights", () => {
  const omegaInsights = {
    data: [
      {
        project_id: 7,
        throughput: { completed: 3, failed: 1, merged: 2 },
        cycle_time_seconds: { samples: 3, p50: 60, p90: 100, p95: 100 },
        review_rounds: 4,
        failure_causes: { check_failed: 1 },
      },
      {
        project_id: 8,
        throughput: { completed: 5, failed: 0, merged: 5 },
        cycle_time_seconds: { samples: 0, p50: null, p90: null, p95: null },
        review_rounds: 2,
        failure_causes: {},
      },
    ],
  };

  test("sums per-Project throughput and review rounds", () => {
    const insights = decodeOmegaInsights(omegaInsights, "7d")!;
    expect(insights.period).toBe("7d");
    expect(insights.current).toEqual({ tasks: 9, completed: 8, merged: 7, review_rounds: 6 });
    expect(insights.previous).toEqual({});
    expect(insights.daily).toEqual([]);
    expect(insights.projects?.[0]?.cycle_time_seconds.p50).toBe(60);
    expect(insights.projects?.[0]?.failure_causes.check_failed).toBe(1);
  });

  test("the board reads completed tasks and shows no change without an earlier period", () => {
    const insights = decodeTaskInsights(omegaInsights, "30d")!;
    const completed = insightResult(insights, "completed");
    expect(completed).toEqual({ value: 8, change: null });
    expect(insightChangeText(INSIGHTS[0]!, completed)).toBe("No earlier data");
    expect(insightResult(insights, "spent").value).toBeNull();
  });

  test("falls back to the legacy envelope when the answer is not Omega's", () => {
    expect(decodeOmegaInsights({ data: [{ project_id: 7 }] }, "7d")).toBeNull();
    expect(decodeOmegaInsights({ data: { current: {} } }, "7d")).toBeNull();
    const legacy = decodeTaskInsights(
      { data: { period: "7d", current: { merged: 12 }, previous: { merged: 10 }, daily: [] } },
      "7d",
    )!;
    expect(insightResult(legacy, "completed")).toEqual({ value: 12, change: 20 });
    expect(legacy.projects).toBeUndefined();
  });

  test("an empty Omega answer is zeros, not dashes", () => {
    const insights = decodeOmegaInsights({ data: [] }, "24h")!;
    expect(insights.current).toEqual({ tasks: 0, completed: 0, merged: 0, review_rounds: 0 });
  });
});

// Orbit PR #113: Omega counts completed tasks that have not merged yet.
describe("completed tasks that have not merged yet", () => {
  const project = {
    project_id: 7,
    throughput: { completed: 2, failed: 0, merged: 0 },
    cycle_time_seconds: { samples: 2, p50: 60, p90: 90, p95: 95 },
    review_rounds: 1,
    failure_causes: {},
  };
  const bucket = (key: "date" | "hour", at: string, completed: number) => ({
    [key]: at,
    tasks: completed,
    completed,
    merged: 0,
  });
  const wire = (period: "7d" | "24h", daily: unknown[], hourly: unknown[]) => ({
    data: {
      period,
      current: { tasks: 2, completed: 2, merged: 0 },
      previous: { tasks: 0, completed: 0, merged: 0 },
      weekly: [],
      daily,
      hourly,
      breakdowns: {
        model: [
          { key: "claude-opus-5-5", label: "Opus", tasks: 1, completed: 1, merged: 0 },
          { key: "gpt-5.5-codex", label: "Codex", tasks: 1, completed: 1, merged: 0 },
        ],
      },
      projects: [project],
    },
  });
  const cases = [
    wire("7d", [bucket("date", "2026-11-18", 0), bucket("date", "2026-11-19", 2)], []),
    wire("24h", [], [bucket("hour", "2026-11-19T10:00:00+00:00", 1), bucket("hour", "2026-11-19T11:00:00+00:00", 1)]),
  ];

  for (const raw of cases) {
    test(`the headline, sparkline and provider split agree (${raw.data.period})`, () => {
      const insights = decodeTaskInsights(raw, raw.data.period)!;
      expect(insights.projects?.[0]?.throughput.completed).toBe(2);
      expect(insightResult(insights, "completed").value).toBe(2);
      expect(insightTrend(insights, "completed")!.at(-1)!.value).toBe(2);
      expect(insightByProvider(insights, "completed")).toEqual([
        { provider: "Codex", value: 1 },
        { provider: "Claude", value: 1 },
      ]);
      // Merge-based numbers still read merges.
      expect(insightByProvider(insights, "tokens")).toEqual([
        { provider: "Codex", value: null },
        { provider: "Claude", value: null },
      ]);
      expect(insightHint("completed", insights)).toBe(
        "Tasks that completed in the period, whether or not their PR merged.",
      );
    });
  }
});

describe("summary envelope edge cases match the native decoder", () => {
  const wire = (projects: unknown, daily: unknown[] = []) => ({
    data: { period: "7d", current: { tasks: 2, merged: 0 }, previous: {}, daily, projects },
  });
  const goodProject = {
    project_id: 8,
    throughput: { completed: 2, failed: 0, merged: 0 },
    cycle_time_seconds: { samples: 0, p50: null, p90: null, p95: null },
    review_rounds: 0,
    failure_causes: {},
  };

  test("drops malformed project rows and keeps the merges hint", () => {
    const insights = decodeTaskInsights(wire([{ project_id: 7, throughput: {} }]), "7d")!;
    expect(insights.projects).toEqual([]);
    expect(insightHint("completed", insights)).toStartWith("Tasks that merged in the period.");
    const mixed = decodeTaskInsights(wire([{ project_id: 7, throughput: {} }, goodProject]), "7d")!;
    expect(mixed.projects?.map((p) => p.project_id)).toEqual([8]);
  });

  test("ignores projects that are not an array", () => {
    for (const projects of [7, "seven", { project_id: 7 }]) {
      const insights = decodeTaskInsights(wire(projects), "7d")!;
      expect(insights).not.toBeNull();
      expect(insights.projects).toBeUndefined();
    }
  });

  test("keeps buckets with completed but no merged, drops buckets with neither", () => {
    const insights = decodeTaskInsights(
      wire(undefined, [
        { date: "2026-11-17", completed: 2 },
        { date: "2026-11-18", completed: 1, merged: null },
        { date: "2026-11-19", merged: 3 },
        { date: "2026-11-20", tasks: 4 },
      ]),
      "7d",
    )!;
    expect(insights.daily.map((b) => [b.date, b.merged, b.values.completed ?? null])).toEqual([
      ["2026-11-17", 0, 2],
      ["2026-11-18", 0, 1],
      ["2026-11-19", 3, null],
    ]);
  });
});

describe("Orbit Hub task agents (/api/v1/tasks/{task}/agents)", () => {
  test("decodes running agents with subtask_id, conn thread, derived current/attempt, and awaiting_approval", () => {
    const agents = decodeTaskAgents({
      data: [
        {
          id: 201,
          role: "implementer",
          scope: "per_subtask",
          subtask_id: null,
          provider: "claudeAgent",
          model: "claude-opus-5-5",
          effort: "medium",
          state: "failed",
          conn: { environment_id: "env-1", thread_id: "thread-old", link: "conn://thread/env-1/thread-old" },
        },
        {
          id: 206,
          role: "implementer",
          scope: "per_subtask",
          subtask_id: null,
          provider: "claudeAgent",
          model: "claude-opus-5-5",
          effort: "medium",
          state: "working",
          conn: { environment_id: "env-1", thread_id: "thread-live", link: "conn://thread/env-1/thread-live" },
        },
        {
          id: 207,
          role: "reviewer",
          scope: "task",
          subtask_id: 43,
          provider: "codex",
          model: "gpt-5.4",
          state: "awaiting_approval",
          conn: null,
        },
      ],
    })!;

    expect(agents).toHaveLength(3);
    expect(agents[0]).toMatchObject({ id: 201, current: false, attempt: 1, subtask_ids: [] });
    expect(agents[1]).toMatchObject({
      id: 206,
      current: true,
      attempt: 2,
      subtask_ids: [],
      conn: { environment_id: "env-1", thread_id: "thread-live" },
    });
    expect(agents[2]).toMatchObject({ id: 207, current: true, attempt: 1, subtask_ids: [43] });
    expect(agentDisplayStatus(agents[2]!)).toEqual({ state: "approval", label: "Needs approval" });
    expect(agentStateText(agents[2]!)).toBe("Needs approval");

    const detail = mergeTaskDetailAgents(normalizeTaskDetail({ data: { ...omegaTask, subtasks: [] } })!, agents);
    const model = agentsFor(detail, null);
    expect(model.current.map((r) => r.agent.id)).toEqual([206, 207]);
    expect(model.earlier.map((r) => r.agent.id)).toEqual([201]);
    expect(model.current[0]!.conversation).toEqual({
      environment_id: "env-1",
      thread_id: "thread-live",
      link: "conn://thread/env-1/thread-live",
    });
  });

  test("infers shared implementer mode when Hub agents report scope: shared", () => {
    const agents = decodeTaskAgents({
      data: [{ id: 10, role: "implementer", scope: "shared", subtask_id: null, state: "working" }],
    })!;
    const detail = mergeTaskDetailAgents(normalizeTaskDetail({ data: omegaTask })!, agents);
    expect(detail.execution?.implementer_mode).toBe("shared");
    expect(agentsFor(detail, null).current[0]!.label).toBe("Implementer · all subtasks");
  });
});

describe("Hub evidence decodes the same twice", () => {
  test("a detail read keeps every unrecognized value once", () => {
    const detail = normalizeTaskDetail({
      data: { ...hubTaskFixture, hub: { ...hubTaskFixture.hub, power: "hibernating", available_actions: ["teleport"] } },
    })!;
    expect(detail.hub?.unrecognized).toEqual([
      { field: "power", value: "hibernating" },
      { field: "available_actions", value: "teleport" },
    ]);
  });
});
