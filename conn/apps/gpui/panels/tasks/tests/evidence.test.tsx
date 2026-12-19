// Retained Hub evidence and history availability (slice 4D-5): decoding `evidence` from
// `GET /api/v1/tasks/{task}` (4B-3) and `GET /api/v1/tasks/{task}/history` (4D), rendering it after
// the task ended, its workspace was removed, its history was archived or could not be read,
// per-agent usage without double counting, resolved vs open findings, and stale-answer rejection.
import { describe, expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import { TaskDetailView, type TaskDetailViewProps } from "../src/components/TaskDetailView";
import {
  agentHistory,
  agentHistoryText,
  agentUsageById,
  evidenceFor,
  findingRows,
  revisionRows,
  sumUsage,
  taskRecordedUsage,
  usageSumText,
} from "../src/lib/detail";
import {
  type GatewayAnswer,
  HISTORY_PAGE_LIMIT,
  historyFailure,
  newlyArchived,
  readTaskHistory,
  runTaskAction,
  settleHistory,
} from "../src/lib/loading";
import { taskActions } from "../src/lib/actions";
import { decodeTaskDetail, decodeTaskEvidence, decodeTaskHistoryPage } from "../src/lib/omega";
import type { TaskAgent, TaskDetail, TaskHistoryState } from "../src/types";
import { hubProject } from "./hubFixtures";

const COMMIT = "0123456789abcdef0123456789abcdef01234567";
const MERGED = "fedcba9876543210fedcba9876543210fedcba98";
const DEPLOYED = "aaaabbbbccccddddeeeeffff0000111122223333";

function usage(sample: number, cost: number | null) {
  const totals = {
    inputTokens: 1000 * sample,
    cachedInputTokens: 300 * sample,
    cacheCreationTokens: 100 * sample,
    outputTokens: 200 * sample,
    reasoningTokens: 50 * sample,
    otherInputTokens: 0,
    otherOutputTokens: 0,
    turns: sample,
  };
  return {
    threadId: `t-${sample}`,
    totals,
    models: [{ ...totals, provider: "codex", model: "test-model" }],
    turnsWithoutUsage: 0,
    costUsd: cost,
    costSource: cost === null ? "unreported" : "provider_reported",
  };
}

/** The evidence `tasks_extension_tests.rs` (`task_show_evidence_of_an_ended_task_is_read_from_its_records_only`) pins. */
const hubEvidence = {
  checks: [
    {
      id: 1,
      subtask_id: 601,
      handoff_id: 11,
      operation_id: null,
      kind: "verification",
      commit: COMMIT,
      status: "passed",
      exit_code: 0,
      summary: "The candidate commit verified.",
      created_at: "2026-01-01 00:00:00+00:00",
    },
    {
      id: 2,
      subtask_id: 601,
      handoff_id: 14,
      operation_id: "op-2",
      kind: "command",
      commit: COMMIT,
      status: "failed",
      exit_code: 2,
      summary: "The Project check exited with code 2.",
      created_at: "2026-01-01 01:00:00+00:00",
    },
    { id: 3, kind: "command", status: "quarantined", commit: COMMIT, summary: "?" },
    { id: 4, kind: "command" },
  ],
  deliveries: [
    {
      handoff_id: 11,
      subtask_id: 601,
      agent_id: 41,
      commit: COMMIT,
      reported_checks: [{ command: "cargo test", status: "passed" }],
      verification_summary: "The targeted tests passed.",
      created_at: "2026-01-01 00:00:00+00:00",
    },
  ],
  reviews: [
    { verdict: "changes_requested", blocking_findings: [], handoff_id: 12, subtask_id: 601, agent_id: 42, commit: COMMIT, created_at: "2026-01-01 00:10:00+00:00" },
    { verdict: "approved", blocking_findings: [], title: "Fix checkout", body: "Fixes the total.", handoff_id: 13, subtask_id: 601, agent_id: 42, commit: COMMIT, created_at: "2026-01-01 00:20:00+00:00" },
    { verdict: "changes_requested", blocking_findings: [], handoff_id: 15, subtask_id: 602, agent_id: 42, commit: COMMIT, created_at: "2026-01-01 00:30:00+00:00" },
  ],
  findings: [
    { handoff_id: 12, subtask_id: 601, commit: COMMIT, category: "regression", description: "The total is wrong.", created_at: "2026-01-01 00:10:00+00:00" },
    { handoff_id: 15, subtask_id: 602, commit: COMMIT, category: "failure_state", description: "The retry loops forever.", created_at: "2026-01-01 00:30:00+00:00" },
  ],
  conversations: [
    { agent_id: 41, role: "implementer", subtask_id: 601, conn: { environment_id: "env-1", thread_id: "impl-1", link: "conn://thread/env-1/impl-1" }, provider: "codex", model: "test-model", accepted_at: "2026-01-01 00:00:00+00:00", usage: usage(1, 1.0), line_diff: null, metrics_updated_at: null },
    { agent_id: 41, role: "implementer", subtask_id: 601, conn: { environment_id: "env-1", thread_id: "impl-2", link: "conn://thread/env-1/impl-2" }, provider: "codex", model: "test-model", accepted_at: "2026-01-01 00:05:00+00:00", usage: usage(2, 2.0), line_diff: null, metrics_updated_at: null },
    { agent_id: 42, role: "reviewer", subtask_id: null, conn: { environment_id: "env-1", thread_id: "rev-1", link: "conn://thread/env-1/rev-1" }, provider: "codex", model: "test-model", accepted_at: "2026-01-01 00:10:00+00:00", usage: null, line_diff: null, metrics_updated_at: null },
  ],
  usage: {
    conversations: 3,
    conversationsWithoutUsage: 1,
    totals: { inputTokens: 3000, cachedInputTokens: 900, cacheCreationTokens: 300, outputTokens: 600, reasoningTokens: 150, otherInputTokens: 0, otherOutputTokens: 0, turns: 3 },
    models: [],
    turnsWithoutUsage: 0,
    costUsd: 3.0,
    costSource: "provider_reported",
  },
};

/** An ended, torn-down, archived task, as Hub's `task_view` returns it. */
function endedTask(extra: Record<string, unknown> = {}) {
  return {
    data: {
      id: 600,
      parent_id: null,
      project: hubProject,
      instance_id: null,
      title: "Fix checkout",
      brief: "Fix the total.",
      status: "completed",
      mode: "automated",
      pull_request: { number: 77, url: "https://github.com/acme/shop/pull/77", commit: COMMIT, state: "merged" },
      merge_commit_sha: MERGED,
      deployed_at: "2026-01-02 00:00:00+00:00",
      deploy_commit: DEPLOYED,
      deploy_release_id: "rel-42",
      deploy_outcome: "verified",
      archived_at: "2026-01-03 00:00:00+00:00",
      subtasks: [
        { id: 601, position: 1, title: "Total", brief: "x", status: "completed" },
        { id: 602, position: 2, title: "Retry", brief: "x", status: "completed" },
      ],
      agents: [
        { id: 41, role: "implementer", scope: "per_subtask", subtask_ids: [601], state: "done", current: true, attempt: 1, conn: { environment_id: "env-1", thread_id: "impl-2" } },
        { id: 42, role: "reviewer", scope: "per_task_group", subtask_ids: [], state: "done", current: true, attempt: 1, conn: { environment_id: "env-1", thread_id: "rev-1" } },
      ],
      hub: { power: "unknown", setup: "unknown", station: "unavailable", instance_state: "missing", instance_id: null, available_actions: [], review_approval_id: null },
      evidence: hubEvidence,
      created_at: "2026-01-01T00:00:00Z",
      updated_at: "2026-01-03T00:00:00Z",
      ...extra,
    },
  };
}

function decoded(extra: Record<string, unknown> = {}): TaskDetail {
  const task = decodeTaskDetail(endedTask(extra));
  if (!task) throw new Error("fixture did not decode");
  return task;
}

function props(detail: TaskDetail, extra: Partial<TaskDetailViewProps> = {}): TaskDetailViewProps {
  return {
    navigation: { taskId: detail.id, subtaskId: null, tab: "evidence" },
    detail,
    error: null,
    listTitle: detail.title,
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

function ok(body: unknown): GatewayAnswer {
  return { status: 200, body, error: null, code: null };
}

function historyPage(attempts: unknown[], next: string | null = null, archivedAt: string | null = null) {
  return { data: { task_id: 600, archived_at: archivedAt, attempts }, meta: { next_cursor: next } };
}

function attempt(id: number, agentId: number | null, status: string, extra: Record<string, unknown> = {}) {
  return {
    id,
    agent_id: agentId,
    role: "implementer",
    subtask_id: 601,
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
      messages: [{ text: "SECRET-MESSAGE-TEXT" }],
      tool_activity: [{ tool: "SECRET-TOOL-TEXT" }],
    },
    children: [],
    ...extra,
  };
}

describe("retained evidence decodes as Hub sends it", () => {
  test("checks, deliveries, reviews, findings, conversations and Hub's usage sum", () => {
    const evidence = decodeTaskEvidence(hubEvidence)!;
    expect(evidence.checks[0]).toEqual({
      id: 1,
      subtask_id: 601,
      handoff_id: 11,
      kind: "verification",
      status: "passed",
      commit: COMMIT,
      exit_code: 0,
      summary: "The candidate commit verified.",
      created_at: "2026-01-01 00:00:00+00:00",
    });
    expect(evidence.checks[1]!.status).toBe("failed");
    expect(evidence.checks[1]!.exit_code).toBe(2);
    // An unknown status keeps Hub's word; a row with no status is left out, not the evidence.
    expect(evidence.checks[2]!.status).toBe("unknown");
    expect(evidence.checks[2]!.raw_status).toBe("quarantined");
    expect(evidence.checks).toHaveLength(3);
    expect(evidence.deliveries[0]!.reported_checks).toEqual([{ command: "cargo test", status: "passed" }]);
    expect(evidence.reviews.map((r) => r.verdict)).toEqual(["changes_requested", "approved", "changes_requested"]);
    expect(evidence.reviews[1]!.title).toBe("Fix checkout");
    expect(evidence.findings).toHaveLength(2);
    expect(evidence.conversations.map((c) => c.conn?.thread_id)).toEqual(["impl-1", "impl-2", "rev-1"]);
    expect(evidence.conversations[2]!.usage).toBeNull();
    expect(evidence.usage).toMatchObject({ conversations: 3, conversationsWithoutUsage: 1, costUsd: 3, costSource: "provider_reported" });
    expect(evidence.usage!.totals.inputTokens).toBe(3000);
  });

  test("every check status Hub sets is named", () => {
    for (const status of ["passed", "failed", "refused", "unverified", "error"]) {
      const evidence = decodeTaskEvidence({ checks: [{ kind: "command", status, commit: COMMIT, summary: "s" }] })!;
      expect(evidence.checks[0]!.status).toBe(status as never);
    }
  });

  test("a missing or malformed evidence object reads as none; empty Hub evidence reads as empty", () => {
    expect(decodeTaskEvidence(undefined)).toBeNull();
    expect(decodeTaskEvidence("x")).toBeNull();
    const empty = decodeTaskEvidence({ checks: [], deliveries: [], reviews: [], findings: [], conversations: [], usage: null })!;
    expect(empty.usage).toBeNull();
    expect(empty.checks).toEqual([]);
  });

  test("the detail keeps each revision field with its own meaning", () => {
    const task = decoded();
    expect(task.pull_request?.commit).toBe(COMMIT);
    expect(task.merge_commit_sha).toBe(MERGED);
    expect(task.deploy_commit).toBe(DEPLOYED);
    expect(task.deploy_release_id).toBe("rel-42");
    expect(task.deploy_outcome).toBe("verified");
    expect(task.archived_at).toBe("2026-01-03 00:00:00+00:00");
    expect(revisionRows(task).map((row) => [row.key, row.value])).toEqual([
      ["reviewed", COMMIT.slice(0, 12)],
      ["merged", MERGED.slice(0, 12)],
      ["deployed", `${DEPLOYED.slice(0, 12)} · release rel-42 · Verified`],
      ["archived", "2026-01-03 00:00:00+00:00"],
    ]);
    const live = decoded({ pull_request: null, merge_commit_sha: null, deploy_commit: null, deploy_release_id: null, deploy_outcome: null, archived_at: null });
    expect(revisionRows(live)).toEqual([]);
  });

  test("an older Gateway without evidence still decodes", () => {
    const { evidence: _drop, ...rest } = endedTask().data;
    const task = decodeTaskDetail({ data: rest })!;
    expect(task.evidence).toBeNull();
    expect(taskRecordedUsage(task)).toBeNull();
  });
});

describe("findings: historical vs open", () => {
  test("a later approval resolves; the latest changes_requested in its scope stays open", () => {
    const rows = findingRows(decodeTaskEvidence(hubEvidence)!);
    expect(rows.map((r) => [r.finding.description, r.state])).toEqual([
      ["The total is wrong.", "resolved"],
      ["The retry loops forever.", "active"],
    ]);
  });

  test("a later changes_requested supersedes; a later blocked review resolves nothing", () => {
    const base = decodeTaskEvidence({
      reviews: [
        { verdict: "changes_requested", handoff_id: 1, subtask_id: null, commit: COMMIT },
        { verdict: "blocked", handoff_id: 2, subtask_id: null, commit: COMMIT, capability: "macos_runtime", reason: "no Mac" },
      ],
      findings: [{ handoff_id: 1, subtask_id: null, commit: COMMIT, category: "race", description: "Races." }],
    })!;
    expect(findingRows(base)[0]!.state).toBe("active");
    const superseded = decodeTaskEvidence({
      reviews: [
        { verdict: "changes_requested", handoff_id: 1, subtask_id: null, commit: COMMIT },
        { verdict: "changes_requested", handoff_id: 3, subtask_id: null, commit: COMMIT },
      ],
      findings: [
        { handoff_id: 1, subtask_id: null, commit: COMMIT, category: "race", description: "Races." },
        { handoff_id: 3, subtask_id: null, commit: COMMIT, category: "docs", description: "Docs." },
      ],
    })!;
    expect(findingRows(superseded).map((r) => r.state)).toEqual(["superseded", "active"]);
  });

  test("the view separates open blockers from earlier findings", () => {
    const html = renderToStaticMarkup(<TaskDetailView {...props(decoded())} />);
    expect(html).toContain('aria-label="Open findings"');
    expect(html).toContain('aria-label="Earlier findings"');
    expect(html).toMatch(/data-finding="active"[^>]*>.*The retry loops forever\./s);
    expect(html).toMatch(/data-finding="resolved"[^>]*>.*Resolved by a later approval.*The total is wrong\./s);
  });
});

describe("usage: per agent across retries, task total from Hub", () => {
  test("an agent's retries sum once each; agents never re-add into the task total", () => {
    const evidence = decodeTaskEvidence(hubEvidence)!;
    const byAgent = agentUsageById(evidence);
    expect(byAgent.get(41)).toMatchObject({ conversations: 2, conversationsWithoutUsage: 0, costUsd: 3, costSource: "provider_reported" });
    expect(byAgent.get(41)!.totals!.inputTokens).toBe(3000);
    // The reviewer kept a conversation with no usage: unknown, not zero.
    expect(byAgent.get(42)).toMatchObject({ conversations: 1, conversationsWithoutUsage: 1, totals: null, costUsd: null });
    expect(usageSumText(byAgent.get(42)!)).toBe("Usage not reported");
    // The task total is Hub's own sum, shown as-is.
    expect(taskRecordedUsage(decoded())!.text).toBe("3K in · 600 out · $3.00 · 1 without usage");
  });

  test("a repeated conversation row is not counted twice", () => {
    const evidence = decodeTaskEvidence(hubEvidence)!;
    const twice = sumUsage([...evidence.conversations.slice(0, 2), evidence.conversations[1]!]);
    expect(twice.conversations).toBe(2);
    expect(twice.totals!.inputTokens).toBe(3000);
  });

  test("one conversation without a known cost leaves the cost unknown, never a partial sum", () => {
    const evidence = decodeTaskEvidence({
      conversations: [
        { agent_id: 7, conn: { environment_id: "e", thread_id: "a" }, usage: usage(1, 1.5) },
        { agent_id: 7, conn: { environment_id: "e", thread_id: "b" }, usage: usage(1, null) },
        // A cost number with an unreported source is not a known cost either.
        { agent_id: 8, conn: { environment_id: "e", thread_id: "c" }, usage: { ...usage(1, 4), costSource: "unreported" } },
      ],
      usage: { conversations: 2, conversationsWithoutUsage: 0, totals: usage(2, null).totals, turnsWithoutUsage: 0, costUsd: null, costSource: "unreported" },
    })!;
    const byAgent = agentUsageById(evidence);
    expect(byAgent.get(7)!.costUsd).toBeNull();
    expect(usageSumText(byAgent.get(7)!)).toContain("cost unknown");
    expect(byAgent.get(8)!.costUsd).toBeNull();
    expect(usageSumText(evidence.usage!)).toBe("2K in · 400 out · cost unknown");
  });

  test("agent rows show their own usage, matched by agent_id", () => {
    const html = renderToStaticMarkup(
      <TaskDetailView {...props(decoded(), { navigation: { taskId: 600, subtaskId: null, tab: "agents" } })} />,
    );
    expect(html).toMatch(/data-agent-usage="41"[^>]*>3K in · 600 out · \$3\.00/);
    expect(html).toMatch(/data-agent-usage="42"[^>]*>Usage not reported/);
    expect(html).toMatch(/data-recorded-usage[^>]*>3K in · 600 out · \$3\.00 · 1 without usage/);
  });

  test("a subtask view shows only its own records", () => {
    const task = decoded();
    const own = evidenceFor(task, 602)!;
    expect(own.checks).toEqual([]);
    expect(own.findings.map((f) => f.description)).toEqual(["The retry loops forever."]);
    expect(own.usage).toBeNull();
  });
});

describe("retained evidence stays visible", () => {
  const archived: TaskHistoryState = { taskId: 600, status: "archived", archived_at: "2026-01-03 00:00:00+00:00" };

  test("after the task ended, its workspace was removed and its history was archived", () => {
    const html = renderToStaticMarkup(<TaskDetailView {...props(decoded(), { history: archived })} />);
    expect(html).toContain('data-check="passed"');
    expect(html).toContain('data-check="failed"');
    expect(html).toContain("The candidate commit verified.");
    expect(html).toContain("exit 2");
    expect(html).toContain('data-review="approved"');
    expect(html).toContain("The targeted tests passed.");
    expect(html).toContain('data-history="archived"');
    expect(html).toContain("Conversation history was archived");
    // Revisions in the key values.
    expect(html).toContain(`data-revision="reviewed"`);
    expect(html).toContain(`data-revision="merged"`);
    expect(html).toContain(`data-revision="deployed"`);
    expect(html).toContain(`data-revision="archived"`);
    expect(html).toContain(">Evidence<");
  });

  test("when the history read is refused, unreachable or still loading", () => {
    for (const history of [
      { taskId: 600, status: "failed", failure: "access", message: "Reading a task's conversation history needs Gateway access." },
      { taskId: 600, status: "failed", failure: "unavailable", message: "The Orbit Gateway did not answer" },
      { taskId: 600, status: "loading" },
      null,
    ] as Array<TaskHistoryState | null>) {
      const html = renderToStaticMarkup(<TaskDetailView {...props(decoded({ archived_at: null }), { history })} />);
      expect(html).toContain('data-check="passed"');
      expect(html).toContain("The total is wrong.");
      if (history?.status === "failed") expect(html).toContain(`data-history-failure="${history.failure}"`);
    }
  });

  test("another task's history state is never shown", () => {
    const html = renderToStaticMarkup(
      <TaskDetailView {...props(decoded({ archived_at: null }), { history: { ...archived, taskId: 999 } })} />,
    );
    expect(html).not.toContain('data-history="archived"');
  });

  test("history availability renders without any message or tool text", async () => {
    const answer = await readTaskHistory(async () => ok(historyPage([attempt(91, 41, "incomplete", {
      history: { status: "incomplete", reason: "conn.unavailable: Conn did not answer", omitted: { items: 1 }, messages: [{ text: "SECRET-MESSAGE-TEXT" }], tool_activity: [] },
      children: [{ conn: { environment_id: "env-1", thread_id: "child-1" }, history: { status: "complete", messages: [{ text: "SECRET-CHILD" }] } }],
    })])), 600, null);
    expect(JSON.stringify(answer)).not.toContain("SECRET");
    const html = renderToStaticMarkup(<TaskDetailView {...props(decoded({ archived_at: null }), { history: answer })} />);
    expect(html).toContain('data-attempt-history="incomplete"');
    expect(html).toContain("conn.unavailable: Conn did not answer");
    expect(html).toContain('Omitted: {&quot;items&quot;:1}');
    expect(html).toContain("1 child thread: complete");
    expect(html).not.toContain("SECRET");
  });
});

describe("history availability loads independently", () => {
  test("an archived task downloads nothing", async () => {
    let calls = 0;
    const answer = await readTaskHistory(async () => {
      calls += 1;
      return ok(historyPage([]));
    }, 600, "2026-01-03 00:00:00+00:00");
    expect(calls).toBe(0);
    expect(answer).toEqual({ taskId: 600, status: "archived", archived_at: "2026-01-03 00:00:00+00:00" });
  });

  test("pages follow next_cursor once each, at Hub's page limit", async () => {
    const paths: string[] = [];
    const pages: Record<string, unknown> = {
      "": historyPage([attempt(1, 41, "complete")], "c1"),
      c1: historyPage([attempt(2, 41, "unavailable")], "c1"),
    };
    const answer = await readTaskHistory(async (path) => {
      paths.push(path);
      const cursor = new URL(path, "https://x").searchParams.get("cursor") ?? "";
      return ok(pages[cursor]);
    }, 600, null);
    expect(paths).toEqual([`/tasks/600/history?limit=${HISTORY_PAGE_LIMIT}`, `/tasks/600/history?limit=${HISTORY_PAGE_LIMIT}&cursor=c1`]);
    expect(answer.status).toBe("loaded");
    if (answer.status === "loaded") {
      expect(answer.history.attempts.map((a) => [a.id, a.history.status])).toEqual([[1, "complete"], [2, "unavailable"]]);
      expect(answer.history.truncated).toBe(false);
    }
  });

  test("a page cap marks the history truncated", async () => {
    let n = 0;
    const answer = await readTaskHistory(async () => ok(historyPage([attempt(++n, 41, "complete")], `c${n}`)), 600, null, 2);
    expect(answer.status === "loaded" && answer.history.truncated).toBe(true);
  });

  test("Hub answering archived reads as archived", async () => {
    const answer = await readTaskHistory(async () => ok(historyPage([attempt(1, 41, "archived")], null, "2026-01-03 00:00:00+00:00")), 600, null);
    expect(answer.status).toBe("archived");
  });

  test("refusals and unreachable Gateways are named, never thrown", async () => {
    const refused = await readTaskHistory(
      async () => ({ status: 403, body: null, error: "Reading a task's conversation history needs Gateway access.", code: "node_access.required" }),
      600,
      null,
    );
    expect(refused).toMatchObject({ status: "failed", failure: "access" });
    const thrown = await readTaskHistory(async () => {
      throw new Error("bridge down");
    }, 600, null);
    expect(thrown).toMatchObject({ status: "failed", failure: "unavailable" });
    const odd = await readTaskHistory(async () => ok({ data: [] }), 600, null);
    expect(odd).toMatchObject({ status: "failed", failure: "unexpected" });
    expect(historyFailure({ status: 503, code: null })).toBe("unavailable");
    expect(historyFailure({ status: 409, code: "station.unavailable" })).toBe("unavailable");
    expect(historyFailure({ status: 404, code: "not_found" })).toBe("not_found");
    expect(historyFailure({ status: 500, code: null })).toBe("other");
  });

  test("the page decoder drops messages and tool activity", () => {
    const page = decodeTaskHistoryPage(historyPage([attempt(5, 41, "complete")]))!;
    expect(JSON.stringify(page)).not.toContain("SECRET");
    expect(page.history.attempts[0]!.history).toEqual({ status: "complete", reason: null, omitted: null });
  });
});

describe("stale history answers are rejected", () => {
  const loaded = { taskId: 600, status: "loaded" as const, history: { task_id: 600, archived_at: null, attempts: [], truncated: false } };

  test("an answer overtaken by a newer read, or for a task no longer open, is dropped", () => {
    expect(settleHistory({ seq: 1, taskId: 600 }, { seq: 2, selectedTaskId: 600, archivedAt: null }, loaded)).toBeNull();
    expect(settleHistory({ seq: 3, taskId: 600 }, { seq: 3, selectedTaskId: 601, archivedAt: null }, loaded)).toBeNull();
    expect(settleHistory({ seq: 3, taskId: 600 }, { seq: 3, selectedTaskId: null, archivedAt: null }, loaded)).toBeNull();
    expect(settleHistory({ seq: 3, taskId: 600 }, { seq: 3, selectedTaskId: 600, archivedAt: null }, loaded)).toBe(loaded);
  });

  test("a task archived while the read ran shows as archived", () => {
    expect(
      settleHistory({ seq: 3, taskId: 600 }, { seq: 3, selectedTaskId: 600, archivedAt: "2026-01-03 00:00:00+00:00" }, loaded),
    ).toEqual({ taskId: 600, status: "archived", archived_at: "2026-01-03 00:00:00+00:00" });
  });
});

describe("history matches agents by identity, not by ordinals or row IDs", () => {
  const agent = (id: number, attempt: number, thread: string): TaskAgent => ({
    id,
    role: "implementer",
    attempt,
    conn: { environment_id: "env-1", thread_id: thread },
  });

  test("an attempt row whose ID equals another agent's ID or ordinal is not that agent's", () => {
    const page = decodeTaskHistoryPage(
      historyPage([
        // Conversation row 41 belongs to agent 7; agent 41 must not claim it.
        attempt(41, 7, "complete"),
        // Conversation row 2 belongs to agent 41, which is on its attempt 2.
        attempt(2, 41, "incomplete"),
      ]),
    )!;
    const attempts = page.history.attempts;
    expect(agentHistory(agent(41, 2, "thread-2"), attempts).map((a) => a.id)).toEqual([2]);
    expect(agentHistory(agent(7, 1, "thread-41"), attempts).map((a) => a.id)).toEqual([41]);
    expect(agentHistory(agent(1, 41, "nope"), attempts)).toEqual([]);
  });

  test("without an agent_id, only the same environment and thread match", () => {
    const page = decodeTaskHistoryPage(historyPage([attempt(9, null, "unavailable")]))!;
    expect(agentHistory(agent(9, 9, "other"), page.history.attempts)).toEqual([]);
    expect(agentHistory(agent(3, 1, "thread-9"), page.history.attempts).map((a) => a.id)).toEqual([9]);
  });

  test("agent rows show their own history availability", () => {
    const state: TaskHistoryState = {
      taskId: 600,
      status: "loaded",
      history: { ...decodeTaskHistoryPage(historyPage([attempt(1, 41, "complete"), attempt(2, 41, "incomplete")]))!.history, truncated: false },
    };
    expect(agentHistoryText(agent(41, 1, "x"), state)).toBe("History 1 complete, 1 incomplete");
    expect(agentHistoryText(agent(42, 1, "x"), state)).toBeNull();
    expect(agentHistoryText(agent(42, 1, "x"), { taskId: 600, status: "archived", archived_at: "t" })).toBe("History archived");
  });
});

describe("archiving keeps retained results and usage (4E-2)", () => {
  const ARCHIVED_AT = "2026-12-19T10:00:00Z";

  test("the re-read after archiving still shows checks, reviews, findings and usage", async () => {
    const before = decoded({ archived_at: null });
    expect(taskActions(before)).toContain("archive");
    const sent: string[] = [];
    const run = await runTaskAction(async (method, path) => {
      sent.push(`${method} ${path}`);
      if (method === "POST") return ok(endedTask({ archived_at: ARCHIVED_AT }));
      if (path === "/tasks/600") return ok(endedTask({ archived_at: ARCHIVED_AT }));
      return ok({ data: [] });
    }, { action: "archive", taskId: 600 }, before);
    expect(sent.filter((s) => !s.startsWith("GET "))).toEqual(["POST /tasks/600/archive"]);
    expect(run.refreshed.ok).toBe(true);
    if (!run.refreshed.ok) return;
    const after = run.refreshed.detail;
    expect(newlyArchived(before, after)).toBe(ARCHIVED_AT);
    expect(taskActions(after)).not.toContain("archive");
    expect(taskRecordedUsage(after)).toEqual(taskRecordedUsage(before));
    expect(after.evidence).toEqual(before.evidence);
    const html = renderToStaticMarkup(
      <TaskDetailView {...props(after, { history: { taskId: 600, status: "archived", archived_at: ARCHIVED_AT } })} />,
    );
    expect(html).toContain('data-check="passed"');
    expect(html).toContain('data-review="approved"');
    expect(html).toContain("The total is wrong.");
    expect(html).toContain('data-history="archived"');
    expect(html).not.toContain("SECRET");
    const keys = renderToStaticMarkup(
      <TaskDetailView {...props(after, { navigation: { taskId: 600, subtaskId: null, tab: "brief" } })} />,
    );
    expect(keys).toContain("data-recorded-usage");
    expect(keys).toContain('data-revision="archived"');
  });

  test("a failed archive leaves the evidence and the history availability as they were", async () => {
    const before = decoded({ archived_at: null });
    const run = await runTaskAction(async (method, path) => {
      if (method === "POST") return { status: 503, body: null, error: "Hub unavailable", code: null };
      return path === "/tasks/600" ? ok(endedTask({ archived_at: null })) : ok({ data: [] });
    }, { action: "archive", taskId: 600 }, before);
    expect(run.outcome.kind).toBe("failed");
    expect(run.refreshed.ok).toBe(true);
    if (!run.refreshed.ok) return;
    expect(newlyArchived(before, run.refreshed.detail)).toBeNull();
    expect(run.refreshed.detail.evidence).toEqual(before.evidence);
    expect(taskActions(run.refreshed.detail)).toContain("archive");
  });
});
