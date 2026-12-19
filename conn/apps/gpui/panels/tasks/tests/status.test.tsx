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
import { HUB_REASON_KINDS } from "./hubFixtures";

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

  test("pull request open: waiting for review with an open pull request", () => {
    // Hub sends no PR state and no check status; an unstated state counts as open.
    expect(taskDisplayStatus(hubTask("waiting_for_review", { pull_request: pr }))).toEqual({
      state: "pr_open",
      label: "Pull request open",
    });
    expect(state(hubTask("waiting_for_review", { pull_request: { ...pr, state: "open" } }))).toBe("pr_open");
    // No merged state: a merged pull request is no open one; the task goes to Done.
    expect(state(hubTask("waiting_for_review", { pull_request: { ...pr, state: "merged" } }))).toBe("waiting");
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
      approval: { state: "approval", label: "Needs approval" },
      missing_receipt: { state: "attention", label: "Needs attention: agent handoff missing" },
      turn_failed: { state: "attention", label: "Needs attention: agent turn failed" },
      check_failed: { state: "attention", label: "Needs attention: checks failed" },
      publish_failed: { state: "attention", label: "Needs attention: publishing failed" },
      start_failed: { state: "attention", label: "Needs attention: start failed" },
      cleanup_failed: { state: "attention", label: "Needs attention: cleanup failed" },
      // Holds for a person's decision: blocked, not a failure.
      wake_failed: { state: "attention", label: "Blocked: instance could not wake" },
      review_limit: { state: "attention", label: "Blocked: review limit reached" },
      review_blocked: { state: "attention", label: "Blocked: review blocked" },
      pull_request_merged: { state: "attention", label: "Blocked: pull request merged" },
      // Legacy reason, still named.
      ci_failed: { state: "attention", label: "Needs attention: CI failed" },
      // A reason this version does not name stays visible in Hub's words.
      some_future_reason: { state: "attention", label: "Needs attention: some future reason" },
    };
    // Every reason Hub sets is covered here or in the waiting test below.
    for (const reason of Object.keys(HUB_REASON_KINDS)) {
      expect([reason, reason in reasons || reason === "node_offline"]).toEqual([reason, true]);
    }
    const live: TaskStatus[] = ["backlog", "todo", "reserved", "running", "reviewing", "settling", "waiting_for_review", "completed"];
    for (const [reason, want] of Object.entries(reasons)) {
      for (const status of live) {
        const task = hubTask(status, { attention: { reason, message: "m", since: "x" }, pull_request: pr });
        expect([reason, status, taskDisplayStatus(task)]).toEqual([reason, status, want]);
      }
      // A question or approval still wins over an ended task; a failure does not hide failed or cancelled.
      const failed = taskDisplayStatus(hubTask("failed", { attention: { reason } }));
      const cancelled = taskDisplayStatus(hubTask("cancelled", { attention: { reason } }));
      if (want.state === "question" || want.state === "approval") {
        expect(failed).toEqual(want);
        expect(cancelled).toEqual(want);
      } else {
        expect(failed).toEqual({ state: "attention", label: "Failed" });
        expect(cancelled).toEqual({ state: "cancelled", label: "Cancelled" });
      }
    }
  });

  test("node offline waits on the machine, not the user", () => {
    const attention = { reason: "node_offline", message: "beast is offline", since: "x" };
    for (const status of ["running", "reviewing", "todo", "waiting_for_review"]) {
      expect(taskDisplayStatus(hubTask(status, { attention }))).toEqual({ state: "waiting", label: "Waiting: node offline" });
    }
    expect(state(hubTask("completed", { attention }))).toBe("done");
    expect(taskDisplayStatus(hubTask("failed", { attention }))).toEqual({ state: "attention", label: "Failed" });
  });

  test("Hub evidence and blockers never change the status: a sleeping task stays what it is", () => {
    const hub = { power: "asleep", setup: "ready", station: "unavailable", instance_state: "asleep", available_actions: ["wake"] };
    expect(taskDisplayStatus(hubTask("running", { hub }))).toEqual({ state: "working", label: "Working" });
    const refused = hubTask("waiting_for_review", { last_admission_refusal: "lint failing", pull_request: pr });
    expect(state(refused)).toBe("pr_open");
    const unready = hubTask("backlog", { todo_readiness: { ready: false, issues: [{ code: "c", message: "m" }] } });
    expect(taskDisplayStatus(unready)).toEqual({ state: "idle", label: "Backlog" });
  });

  test("legacy attention kinds", () => {
    const kind = (k: string) => taskDisplayStatus(hubTask("running", { attention: { kind: k } }));
    expect(kind("question").state).toBe("question");
    expect(kind("direction")).toEqual({ state: "approval", label: "Needs approval" });
    expect(kind("failure").state).toBe("attention");
    expect(kind("removal_failure")).toEqual({ state: "attention", label: "Needs attention: removal failed" });
    expect(kind("observation").state).toBe("working");
  });

  test("an unknown status reads as not started, named in Hub's word", () => {
    const task = { ...hubTask("todo"), status: "paused" as TaskStatus };
    expect(taskDisplayStatus(task)).toEqual({ state: "idle", label: "Unknown state" });
    expect(taskDisplayStatus(hubTask("paused"))).toEqual({ state: "idle", label: "Unknown state: paused" });
    expect(hubTask("paused")).toMatchObject({ status: "unknown", raw_status: "paused" });
  });

  test("states that had their own colour keep a distinct look", () => {
    // Working, question, failure and done each had a dot; cancelled had none.
    const looks = (["working", "question", "approval", "attention", "pr_open", "waiting", "cancelled"] as const).map(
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
    expect(subtaskDisplayStatus(task("waiting_for_review", { pull_request: pr }), sub("reviewing"), false)).toEqual({
      state: "pr_open",
      label: "Pull request open",
    });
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
  test("each state draws native's thread-list badge (row_status.rs status_badge)", () => {
    const native: Record<DisplayState, [string | null, string, boolean]> = {
      working: ["circle-dashed-dot", "var(--info)", true],
      waiting: ["clock", "var(--muted-foreground)", false],
      question: ["help", "var(--warning)", false],
      approval: ["lock", "var(--warning)", false],
      attention: ["error-circle", "var(--destructive)", false],
      pr_open: ["merge", "var(--success)", false],
      done: [null, "var(--muted-foreground)", false],
      cancelled: ["clear-circle", "var(--muted-foreground)", false],
      idle: [null, "var(--muted-foreground)", false],
    };
    for (const s of DISPLAY_STATES) {
      const { glyph, color, turns } = DISPLAY_STYLE[s];
      expect([s, glyph, color, turns]).toEqual([s, ...native[s]]);
    }
  });

  test("names each state in plain words with the native glyph and colour; only Working turns", () => {
    for (const state of DISPLAY_STATES) {
      const label = DISPLAY_STYLE[state].label;
      const inline = renderToStaticMarkup(<StatusIndicator status={{ state, label }} />);
      expect(inline).toContain(`aria-label="${label}"`);
      expect(inline).toContain(`data-status="${state}"`);
      expect(inline.includes("tasks-turn")).toBe(state === "working");
      expect(inline).not.toContain("tasks-spin");
      const badge = renderToStaticMarkup(
        <StatusIndicator status={{ state, label }} ring="var(--tasks-card)">
          <span>M</span>
        </StatusIndicator>,
      );
      if (DISPLAY_STYLE[state].glyph) {
        expect(badge).toContain(`aria-label="${label}"`);
        expect(badge).toContain(DISPLAY_STYLE[state].color);
        expect(badge.includes("tasks-turn")).toBe(state === "working");
      } else {
        // Done and not started draw no badge.
        expect(badge).not.toContain("aria-label");
      }
    }
  });

  test("an open pull request is the open-PR green and named", () => {
    const html = renderToStaticMarkup(
      <StatusIndicator status={{ state: "pr_open", label: "Pull request open" }} ring="red">
        <span />
      </StatusIndicator>,
    );
    expect(html).toContain('aria-label="Pull request open"');
    expect(html).toContain("var(--success)");
  });

  test("the turn is 8s linear and stops for reduced motion", async () => {
    const css = await Bun.file(new URL("../src/index.css", import.meta.url)).text();
    expect(css).toMatch(/\.tasks-turn\s*{\s*animation: tasks-spin 8s linear infinite;/);
    expect(css).toMatch(/@media \(prefers-reduced-motion: reduce\)\s*{\s*\.tasks-turn\s*{\s*animation: none;/);
    expect(css).not.toContain("tasks-purple");
  });
});
