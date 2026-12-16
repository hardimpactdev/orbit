// The display-state mapping behind every status indicator, over every task status, attention
// reason and pull request condition Orbit's task read can return, and the shared indicator.
import { describe, expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import { StatusIndicator } from "../src/components/chrome";
import { decodeTaskRow } from "../src/lib/omega";
import {
  DISPLAY_STATES,
  DISPLAY_STYLE,
  type DisplayState,
  agentDisplayStatus,
  subtaskDisplayStatus,
  taskDisplayStatus,
} from "../src/lib/status";
import type { Subtask, TaskDetail, TaskStatus, TaskSummary } from "../src/types";

const project = { id: 7, slug: "demo", name: "Demo" };

/** A Hub task row decoded the way the panel reads it. */
function hubTask(status: string, extra: Record<string, unknown> = {}): TaskSummary {
  const row = decodeTaskRow({ id: 1, title: "T", status, project, ...extra });
  if (!row) throw new Error(`row off the contract: ${status}`);
  return row;
}

const pr = { number: 12, url: "https://github.com/o/r/pull/12", commit: "abc" };
const state = (task: TaskSummary) => taskDisplayStatus(task).state;

describe("task display state", () => {
  test("every status without attention", () => {
    const expected: Record<TaskStatus, DisplayState> = {
      backlog: "idle",
      todo: "idle",
      reserved: "waiting",
      running: "working",
      reviewing: "working",
      settling: "working",
      waiting_for_review: "waiting",
      completed: "done",
      failed: "attention",
      cancelled: "cancelled",
    };
    for (const [status, want] of Object.entries(expected)) {
      expect([status, state(hubTask(status))]).toEqual([status, want]);
    }
  });

  test("waiting for merge: waiting for review with an open pull request", () => {
    // Hub sends no PR state; an unstated state counts as open.
    expect(taskDisplayStatus(hubTask("waiting_for_review", { pull_request: pr }))).toEqual({
      state: "waiting_for_merge",
      label: "Waiting for merge",
    });
    expect(state(hubTask("waiting_for_review", { pull_request: { ...pr, state: "open" } }))).toBe("waiting_for_merge");
    expect(state(hubTask("waiting_for_review", { pull_request: { ...pr, state: "merged" } }))).toBe("waiting_for_merge");
    expect(taskDisplayStatus(hubTask("waiting_for_review", { pull_request: { ...pr, state: "closed" } }))).toEqual({
      state: "waiting",
      label: "Waiting for review",
    });
    expect(taskDisplayStatus(hubTask("waiting_for_review", { pull_request: null }))).toEqual({
      state: "waiting",
      label: "Waiting for review",
    });
    // A post-PR fix round works again, with the PR still open.
    expect(state(hubTask("running", { pull_request: pr }))).toBe("working");
    expect(state(hubTask("reviewing", { pull_request: pr }))).toBe("working");
    expect(state(hubTask("completed", { pull_request: { ...pr, state: "merged" } }))).toBe("done");
  });

  test("a todo task Orbit holds for an Instance waits", () => {
    const queued = hubTask("todo", { start_waiting: { code: "capacity", message: "No node", position: 2 } });
    expect(taskDisplayStatus(queued)).toEqual({ state: "waiting", label: "Waiting to start" });
  });

  test("every attention reason Orbit sets, on every status", () => {
    const reasons: Record<string, { state: DisplayState; label: string }> = {
      agent_question: { state: "question", label: "Needs answer" },
      approval: { state: "question", label: "Needs approval" },
      check_failed: { state: "attention", label: "Needs attention: checks failed" },
      ci_failed: { state: "attention", label: "Needs attention: CI failed" },
      publish_failed: { state: "attention", label: "Needs attention: publishing failed" },
      cleanup_failed: { state: "attention", label: "Needs attention: cleanup failed" },
      turn_failed: { state: "attention", label: "Needs attention: agent turn failed" },
      start_failed: { state: "attention", label: "Needs attention: start failed" },
      missing_receipt: { state: "attention", label: "Needs attention: agent handoff missing" },
      some_future_reason: { state: "attention", label: "Needs attention" },
    };
    const live: TaskStatus[] = ["backlog", "todo", "reserved", "running", "reviewing", "settling", "waiting_for_review", "completed"];
    for (const [reason, want] of Object.entries(reasons)) {
      for (const status of live) {
        const task = hubTask(status, { attention: { reason, message: "m", since: "x" }, pull_request: pr });
        expect([reason, status, taskDisplayStatus(task)]).toEqual([reason, status, want]);
      }
      // A question still wins over an ended task; a failure does not hide failed or cancelled.
      const failed = taskDisplayStatus(hubTask("failed", { attention: { reason } }));
      const cancelled = taskDisplayStatus(hubTask("cancelled", { attention: { reason } }));
      if (want.state === "question") {
        expect(failed).toEqual(want);
        expect(cancelled).toEqual(want);
      } else {
        expect(failed).toEqual({ state: "attention", label: "Failed" });
        expect(cancelled).toEqual({ state: "cancelled", label: "Cancelled" });
      }
    }
  });

  test("legacy attention kinds", () => {
    const kind = (k: string) => taskDisplayStatus(hubTask("running", { attention: { kind: k } }));
    expect(kind("question").state).toBe("question");
    expect(kind("direction")).toEqual({ state: "question", label: "Needs approval" });
    expect(kind("failure").state).toBe("attention");
    expect(kind("removal_failure")).toEqual({ state: "attention", label: "Needs attention: removal failed" });
    expect(kind("observation").state).toBe("working");
  });

  test("an unknown status reads as not started", () => {
    const task = { ...hubTask("todo"), status: "paused" as TaskStatus };
    expect(taskDisplayStatus(task)).toEqual({ state: "idle", label: "Unknown state" });
  });

  test("states that had their own colour keep a distinct look", () => {
    // Working, question, failure and done each had a dot; cancelled had none.
    const looks = (["working", "question", "attention", "waiting_for_merge", "waiting", "cancelled"] as const).map(
      (s) => `${DISPLAY_STYLE[s].glyph}|${DISPLAY_STYLE[s].color}`,
    );
    expect(new Set(looks).size).toBe(looks.length);
    expect(DISPLAY_STYLE.done.glyph).toBeNull();
    expect(DISPLAY_STYLE.cancelled.glyph).not.toBeNull();
  });
});

describe("subtask display state", () => {
  const sub = (status: Subtask["status"], extra: Partial<Subtask> = {}): Subtask => ({
    id: 1,
    position: 1,
    title: "S",
    brief: "",
    deliverables: [],
    status,
    ...extra,
  });
  const task = (status: TaskStatus, extra: Partial<TaskDetail> = {}): TaskDetail => ({
    ...hubTask(status),
    brief: "",
    subtasks: [],
    agents: [],
    ...extra,
  });

  test("every subtask status", () => {
    const expected: Record<Subtask["status"], DisplayState> = {
      todo: "idle",
      reserved: "waiting",
      running: "working",
      reviewing: "working",
      completed: "done",
      failed: "attention",
      cancelled: "cancelled",
      unknown: "idle",
    };
    for (const [status, want] of Object.entries(expected)) {
      const got = subtaskDisplayStatus(task("running"), sub(status as Subtask["status"]), false).state;
      expect([status, got]).toEqual([status, want]);
    }
  });

  test("a reviewed subtask shares its task's wait", () => {
    expect(subtaskDisplayStatus(task("waiting_for_review", { pull_request: pr }), sub("reviewing"), false).state).toBe(
      "waiting_for_merge",
    );
    expect(subtaskDisplayStatus(task("waiting_for_review"), sub("reviewing"), false)).toEqual({
      state: "waiting",
      label: "Waiting for review",
    });
  });

  test("a question or an asking implementer wins", () => {
    expect(subtaskDisplayStatus(task("running"), sub("running", { attention: { kind: "question" } }), false).state).toBe(
      "question",
    );
    expect(subtaskDisplayStatus(task("running"), sub("running"), true).state).toBe("question");
    expect(subtaskDisplayStatus(task("running"), sub("running", { attention: { kind: "failure" } }), false).state).toBe(
      "attention",
    );
  });
});

describe("agent display state", () => {
  test("every observed agent state", () => {
    const a = (s: string | null, needs_input = false) => agentDisplayStatus({ id: 1, role: "implementer", state: s, needs_input }).state;
    expect(a("working")).toBe("working");
    expect(a("asking_for_input")).toBe("question");
    expect(a("idle", true)).toBe("question");
    expect(a("failed")).toBe("attention");
    expect(a("done")).toBe("done");
    expect(a("idle")).toBe("idle");
    expect(a(null)).toBe("idle");
  });
});

describe("StatusIndicator", () => {
  test("names each state in plain words with the native glyph and colour, and never animates", () => {
    for (const state of DISPLAY_STATES) {
      const label = DISPLAY_STYLE[state].label;
      const inline = renderToStaticMarkup(<StatusIndicator status={{ state, label }} />);
      expect(inline).toContain(`aria-label="${label}"`);
      expect(inline).toContain(`data-status="${state}"`);
      expect(inline).not.toContain("tasks-spin");
      expect(inline).not.toContain("animate");
      const badge = renderToStaticMarkup(
        <StatusIndicator status={{ state, label }} ring="var(--tasks-card)">
          <span>M</span>
        </StatusIndicator>,
      );
      if (DISPLAY_STYLE[state].glyph) {
        expect(badge).toContain(`aria-label="${label}"`);
        expect(badge).toContain(DISPLAY_STYLE[state].color);
      } else {
        // Done and not started draw no badge.
        expect(badge).not.toContain("aria-label");
      }
    }
  });

  test("waiting for merge is purple and named", () => {
    const html = renderToStaticMarkup(
      <StatusIndicator status={{ state: "waiting_for_merge", label: "Waiting for merge" }} ring="red">
        <span />
      </StatusIndicator>,
    );
    expect(html).toContain('aria-label="Waiting for merge"');
    expect(html).toContain("var(--tasks-purple)");
  });
});
