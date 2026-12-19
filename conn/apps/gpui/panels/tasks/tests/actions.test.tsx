// Hub's offered task actions (slice 2E-26): what the panel shows (only `hub.available_actions`),
// the exact request each sends, retry-stable request IDs, destructive confirmation, refusal and
// stale feedback, and the authoritative re-read through lib/loading.ts.
import { afterEach, describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { renderToStaticMarkup } from "react-dom/server";
import { orbitGatewaySend } from "../src/bridge";
import { type TaskActionsProps, TaskDetailView, type TaskDetailViewProps } from "../src/components/TaskDetailView";
import {
  ARCHIVE_CONFIRM,
  type HubActionName,
  type TaskActionName,
  type TaskActionRequest,
  actionOutcome,
  archiveEligible,
  attemptFor,
  attemptKey,
  buildActionRequest,
  buildArchiveRequest,
  keepsAttempt,
  newRequestId,
  offeredActions,
  promptFor,
  taskActions,
} from "../src/lib/actions";
import { normalizeTaskDetail } from "../src/lib/detail";
import { type GatewayAnswer, type GatewaySend, runTaskAction, sendTaskAction } from "../src/lib/loading";
import type { HubTaskState, TaskDetail } from "../src/types";
import { hubTaskFixture } from "./hubFixtures";

const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
const ALL: HubActionName[] = ["move_to_todo", "start", "complete", "cancel", "request_changes", "wake"];

function hub(extra: Partial<HubTaskState> = {}): HubTaskState {
  return {
    power: "asleep",
    setup: "ready",
    station: "unavailable",
    instance_state: "asleep",
    instance_id: 3482,
    available_actions: [...ALL],
    review_approval_id: "appr-7f3c",
    unrecognized: [],
    ...extra,
  };
}

interface Sent {
  method: string;
  path: string;
  /** `arguments.length` of the send: 2 when no body was passed at all. */
  args: number;
  body: unknown;
}

/** A Gateway that records each send and answers from `answer`. */
function recorder(answer: (method: string, path: string) => GatewayAnswer = () => ok({ data: {} })) {
  const sent: Sent[] = [];
  const send: GatewaySend = async (...args: Parameters<GatewaySend>) => {
    const [method, path, body] = args;
    sent.push({ method, path, args: args.length, body });
    return answer(method, path);
  };
  return { sent, send };
}

function ok(body: unknown, status = 200): GatewayAnswer {
  return { status, body, error: null, code: null };
}

function refusal(status: number, message: string, code = "tasks.conflict"): GatewayAnswer {
  return { status, body: { error: { code, message } }, error: message, code };
}

function request(action: HubActionName, state: HubTaskState = hub(), feedback = "Rename the flag"): TaskActionRequest {
  const attempt =
    action === "wake" || action === "request_changes"
      ? attemptFor(null, 508, action, attemptKey(action, state, feedback))
      : null;
  const built = buildActionRequest(508, state, action, attempt, feedback);
  if (!built.ok) throw new Error(built.message);
  return built.request;
}

describe("offered actions come only from hub.available_actions", () => {
  test("every one of the six Hub offers is shown, in Hub's order", () => {
    expect(offeredActions(hub())).toEqual(ALL);
    expect(offeredActions(hub({ available_actions: ["cancel", "start"] }))).toEqual(["cancel", "start"]);
  });

  test("nothing is offered without Hub's read or when Hub offers nothing", () => {
    expect(offeredActions(null)).toEqual([]);
    expect(offeredActions(undefined)).toEqual([]);
    expect(offeredActions(hub({ available_actions: [] }))).toEqual([]);
  });

  test("names Hub may add later and routes the panel never offers are not shown", () => {
    const state = hub({ available_actions: ["resolve_conflicts", "archive", "finish", "turn", "model_set", "teleport", "start", "start"] });
    expect(offeredActions(state)).toEqual(["start"]);
  });

  test("wake needs Hub's instance_id; request_changes needs Hub's review_approval_id", () => {
    expect(offeredActions(hub({ instance_id: null }))).not.toContain("wake");
    expect(offeredActions(hub({ review_approval_id: null }))).not.toContain("request_changes");
    expect(offeredActions(hub({ review_approval_id: "" }))).not.toContain("request_changes");
  });

  test("the decoded Hub fixture offers exactly what it sends", () => {
    const detail = normalizeTaskDetail({ data: hubTaskFixture })!;
    expect(offeredActions(detail.hub)).toEqual(["start", "cancel", "wake"]);
  });
});

describe("each action sends exactly what its Hub route takes", () => {
  test("move_to_todo is PATCH /tasks/{task} with status todo", async () => {
    const { sent, send } = recorder();
    await sendTaskAction(send, request("move_to_todo"));
    expect(sent).toEqual([{ method: "PATCH", path: "/tasks/508", args: 3, body: { status: "todo" } }]);
  });

  test("start is POST /tasks/{task}/start with an empty object", async () => {
    const { sent, send } = recorder();
    await sendTaskAction(send, request("start"));
    expect(sent).toEqual([{ method: "POST", path: "/tasks/508/start", args: 3, body: {} }]);
  });

  test("complete and cancel send no body at all, so never force", async () => {
    for (const action of ["complete", "cancel"] as const) {
      const { sent, send } = recorder();
      await sendTaskAction(send, request(action));
      expect(sent).toEqual([{ method: "POST", path: `/tasks/508/${action}`, args: 2, body: undefined }]);
    }
  });

  test("wake sends exactly request_id and Hub's instance_id", async () => {
    const { sent, send } = recorder();
    await sendTaskAction(send, request("wake", hub({ instance_id: 9001 })));
    expect(sent).toHaveLength(1);
    expect(sent[0]!.method).toBe("POST");
    expect(sent[0]!.path).toBe("/tasks/508/wake");
    const body = sent[0]!.body as Record<string, unknown>;
    expect(Object.keys(body).sort()).toEqual(["instance_id", "request_id"]);
    expect(body.instance_id).toBe(9001);
    expect(body.request_id).toMatch(UUID);
    expect(body.request_id).not.toBe("00000000-0000-0000-0000-000000000000");
  });

  test("request_changes sends exactly Hub's review_approval_id, the feedback and request_id", async () => {
    const { sent, send } = recorder();
    await sendTaskAction(send, request("request_changes", hub(), "  Rename the flag  "));
    expect(sent[0]!.method).toBe("POST");
    expect(sent[0]!.path).toBe("/tasks/508/request-changes");
    const body = sent[0]!.body as Record<string, unknown>;
    expect(Object.keys(body).sort()).toEqual(["feedback", "request_id", "review_approval_id"]);
    expect(body.review_approval_id).toBe("appr-7f3c");
    expect(body.feedback).toBe("Rename the flag");
    expect(body.request_id).toMatch(UUID);
  });

  test("request_changes needs feedback before it sends", () => {
    const state = hub();
    const attempt = attemptFor(null, 508, "request_changes", attemptKey("request_changes", state, ""));
    expect(buildActionRequest(508, state, "request_changes", attempt, "   ")).toEqual({
      ok: false,
      message: "Write what should change before you request changes.",
    });
  });

  test("the bridge relays the method and a JSON body through /api/send, and no body as null", async () => {
    const posts: Array<{ url: string; payload: Record<string, unknown> }> = [];
    globalThis.fetch = (async (url: string, init: { body: string }) => {
      posts.push({ url, payload: JSON.parse(init.body) });
      return new Response(JSON.stringify({ status: 202, body: "{}", error: null }), { status: 200 });
    }) as unknown as typeof fetch;
    const bridge = { url: "http://127.0.0.1:4000", token: "t" };
    await orbitGatewaySend(bridge, "POST", "https://gateway.orbit/api/v1/tasks/508/complete");
    await orbitGatewaySend(bridge, "POST", "https://gateway.orbit/api/v1/tasks/508/wake", { request_id: "r", instance_id: 3 });
    await orbitGatewaySend(bridge, "PATCH", "https://gateway.orbit/api/v1/tasks/508", { status: "todo" });
    expect(posts.map((p) => p.url)).toEqual(Array(3).fill("http://127.0.0.1:4000/api/send"));
    expect(posts[0]!.payload).toMatchObject({ method: "POST", url: "https://gateway.orbit/api/v1/tasks/508/complete", body: null });
    expect(posts[1]!.payload).toMatchObject({ method: "POST", body: '{"request_id":"r","instance_id":3}' });
    expect(posts[1]!.payload.headers).toContainEqual({ name: "Content-Type", value: "application/json" });
    expect(posts[2]!.payload).toMatchObject({ method: "PATCH", body: '{"status":"todo"}' });
  });
});

const realFetch = globalThis.fetch;
afterEach(() => {
  globalThis.fetch = realFetch;
});

describe("retry-stable request IDs", () => {
  test("new IDs are non-nil UUIDs; a nil or malformed source is skipped", () => {
    expect(newRequestId()).toMatch(UUID);
    const ids = ["00000000-0000-0000-0000-000000000000", "nope", "1B4E28BA-2FA1-11D2-883F-0016D3CCA427"];
    expect(newRequestId(() => ids.shift()!)).toBe("1b4e28ba-2fa1-11d2-883f-0016d3cca427");
  });

  test("a failed wake is retried with the same request_id; a done one starts a new attempt", async () => {
    const state = hub();
    let answers = [refusal(0, "The bridge did not answer"), ok({ data: {} }, 202)];
    const { sent, send } = recorder((method) => (method === "GET" ? ok({ data: hubTaskFixture }) : answers.shift()!));
    let attempt = attemptFor(null, 508, "wake", attemptKey("wake", state));
    const run = async () => {
      attempt = attemptFor(attempt, 508, "wake", attemptKey("wake", state));
      const built = buildActionRequest(508, state, "wake", attempt);
      if (!built.ok) throw new Error(built.message);
      const result = await runTaskAction(send, built.request);
      return result.outcome;
    };
    const first = await run();
    expect(first.kind).toBe("failed");
    expect(keepsAttempt(first)).toBe(true);
    const second = await run();
    expect(second.kind).toBe("done");
    const wakes = sent.filter((s) => s.method === "POST").map((s) => (s.body as { request_id: string }).request_id);
    expect(wakes).toHaveLength(2);
    expect(wakes[0]).toBe(wakes[1]!);
    expect(keepsAttempt(second)).toBe(false);
    answers = [ok({ data: {} }, 202)];
    const next = attemptFor(null, 508, "wake", attemptKey("wake", state));
    expect(next.requestId).not.toBe(wakes[0]!);
  });

  test("a request_changes retry reuses its request_id while the approval and feedback stay the same", () => {
    const state = hub();
    const first = attemptFor(null, 508, "request_changes", attemptKey("request_changes", state, "Rename the flag"));
    const retry = attemptFor(first, 508, "request_changes", attemptKey("request_changes", state, " Rename the flag "));
    expect(retry).toBe(first);
    const a = buildActionRequest(508, state, "request_changes", first, "Rename the flag");
    const b = buildActionRequest(508, state, "request_changes", retry, "Rename the flag");
    expect(a.ok && b.ok && a.request.action === "request_changes" && b.request.action === "request_changes").toBe(true);
    if (a.ok && b.ok && "requestId" in a.request && "requestId" in b.request) expect(a.request.requestId).toBe(b.request.requestId);
    // Other feedback, a new approval, another task or action is a new attempt.
    expect(attemptFor(first, 508, "request_changes", attemptKey("request_changes", state, "Other")).requestId).not.toBe(first.requestId);
    const reapproved = hub({ review_approval_id: "appr-8a01" });
    expect(attemptFor(first, 508, "request_changes", attemptKey("request_changes", reapproved, "Rename the flag")).requestId).not.toBe(
      first.requestId,
    );
    expect(attemptFor(first, 509, "request_changes", first.key).requestId).not.toBe(first.requestId);
    expect(attemptFor(first, 508, "wake", first.key).requestId).not.toBe(first.requestId);
  });

  test("a wake against a replaced instance is a new attempt", () => {
    const first = attemptFor(null, 508, "wake", attemptKey("wake", hub({ instance_id: 1 })));
    expect(attemptFor(first, 508, "wake", attemptKey("wake", hub({ instance_id: 2 }))).requestId).not.toBe(first.requestId);
  });
});

describe("refusal and stale feedback", () => {
  test("an action Hub no longer offers is not sent", () => {
    const stale = hub({ available_actions: ["cancel"] });
    expect(buildActionRequest(508, stale, "start", null)).toEqual({ ok: false, message: "Start is no longer offered for this task." });
    expect(buildActionRequest(508, null, "cancel", null)).toEqual({ ok: false, message: "Cancel task is no longer offered for this task." });
  });

  test("a 409 or 404 is a stale refusal; a 403 or 422 is a refusal; no answer or a 5xx is a retryable failure", () => {
    const stale = actionOutcome("start", refusal(409, "Task 508 is already running."));
    expect(stale).toEqual({
      kind: "refused",
      message: "Start was refused: Task 508 is already running. The task changed since it was shown; it has been refreshed.",
    });
    expect(actionOutcome("cancel", refusal(404, "Task not found")).message).toContain("changed since it was shown");
    expect(actionOutcome("complete", refusal(403, "Not allowed"))).toEqual({ kind: "refused", message: "Complete was refused: Not allowed." });
    expect(actionOutcome("wake", refusal(422, "instance_id: is not the task instance")).kind).toBe("refused");
    expect(actionOutcome("wake", refusal(0, "offline")).kind).toBe("failed");
    expect(actionOutcome("wake", refusal(502, "Bad gateway")).message).toBe(
      "Wake did not finish: Bad gateway. Try again to resend the same request.",
    );
    expect(keepsAttempt(stale)).toBe(false);
    expect(actionOutcome("wake", ok({}, 202))).toEqual({
      kind: "done",
      message: "Wake: sent. The Gateway accepted it; the task updates when it finishes.",
    });
  });
});

describe("refresh through lib/loading.ts", () => {
  test("after the action, the task is re-read with readTaskDetail, refused or not", async () => {
    for (const answer of [ok({ data: {} }, 202), refusal(409, "Task changed")]) {
      const refreshedTask = { ...hubTaskFixture, status: "todo", hub: { ...hubTaskFixture.hub, available_actions: ["cancel"] } };
      const { sent, send } = recorder((method, path) =>
        method === "GET" ? (path === "/tasks/508" ? ok({ data: refreshedTask }) : ok({ data: [] })) : answer,
      );
      const run = await runTaskAction(send, request("start"));
      expect(sent[0]).toMatchObject({ method: "POST", path: "/tasks/508/start" });
      expect(sent.slice(1).map((s) => `${s.method} ${s.path.split("?")[0]}`)).toContain("GET /tasks/508");
      expect(sent.slice(1).every((s) => s.method === "GET")).toBe(true);
      expect(run.refreshed.ok).toBe(true);
      if (run.refreshed.ok) {
        expect(run.refreshed.detail.status).toBe("todo");
        expect(offeredActions(run.refreshed.detail.hub)).toEqual(["cancel"]);
      }
    }
  });

  test("a thrown send reads as a failure and still refreshes", async () => {
    let reads = 0;
    const send: GatewaySend = async (method) => {
      if (method !== "GET") throw new Error("socket closed");
      reads++;
      return ok({ data: hubTaskFixture });
    };
    const run = await runTaskAction(send, request("move_to_todo"));
    expect(run.outcome.kind).toBe("failed");
    expect(run.outcome.message).toContain("socket closed");
    expect(reads).toBeGreaterThan(0);
  });
});

describe("the detail view's actions", () => {
  const detail: TaskDetail = normalizeTaskDetail({ data: { ...hubTaskFixture, hub: { ...hubTaskFixture.hub, available_actions: ALL, review_approval_id: "appr-7f3c" } } })!;

  function view(actions: Partial<TaskActionsProps> | null, d: TaskDetail = detail): string {
    const props: TaskDetailViewProps = {
      navigation: { taskId: d.id, subtaskId: null, tab: "brief" },
      detail: d,
      error: null,
      listTitle: null,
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
      ...(actions
        ? {
            actions: {
              offered: offeredActions(d.hub),
              pending: null,
              prompt: null,
              result: null,
              onPress: () => {},
              onConfirm: () => {},
              onDismissPrompt: () => {},
              onDismissResult: () => {},
              ...actions,
            },
          }
        : {}),
    };
    return renderToStaticMarkup(<TaskDetailView {...props} />);
  }

  test("shows a button for each offered action and none Hub did not offer", () => {
    const html = view({});
    const shown = [...html.matchAll(/data-action="([a-z_]+)"/g)].map((m) => m[1]);
    expect(shown).toEqual(ALL);
    for (const label of ["Move to To do", "Start", "Complete", "Cancel task", "Request changes", "Wake"]) expect(html).toContain(`>${label}</button>`);
    expect(html).not.toContain("resolve");
    const fewer = normalizeTaskDetail({ data: hubTaskFixture })!;
    expect([...view({}, fewer).matchAll(/data-action="([a-z_]+)"/g)].map((m) => m[1])).toEqual(["start", "cancel", "wake"]);
    const none = normalizeTaskDetail({ data: { ...hubTaskFixture, hub: { ...hubTaskFixture.hub, available_actions: [] } } })!;
    expect(view({}, none)).not.toContain('aria-label="Task actions"');
  });

  test("while one runs, it shows its pending label and every action waits", () => {
    const html = view({ pending: "start" });
    expect(html).toContain('aria-busy="true"');
    expect(html).toContain("Starting…");
    const buttons = [...html.matchAll(/<button[^>]*data-action="[a-z_]+"[^>]*>/g)].map((m) => m[0]);
    expect(buttons).toHaveLength(ALL.length);
    for (const b of buttons) expect(b).toContain("disabled");
  });

  test("complete and cancel ask to confirm; start and wake send right away; request_changes asks for feedback", () => {
    expect(promptFor("complete")).toEqual({ action: "complete", kind: "confirm" });
    expect(promptFor("cancel")).toEqual({ action: "cancel", kind: "confirm" });
    expect(promptFor("start")).toBeNull();
    expect(promptFor("wake")).toBeNull();
    expect(promptFor("move_to_todo")).toBeNull();
    expect(promptFor("request_changes")).toEqual({ action: "request_changes", kind: "feedback" });
    const confirm = view({ prompt: { action: "cancel", kind: "confirm" } });
    expect(confirm).toContain('role="alertdialog"');
    expect(confirm).toContain("Cancel this task? Its work stops and cannot be resumed.");
    expect(confirm).toContain('data-confirm="cancel"');
    expect(view({}).includes("alertdialog")).toBe(false);
    const feedback = view({ prompt: { action: "request_changes", kind: "feedback" } });
    expect(feedback).toContain("What should change?");
    expect(feedback).toMatch(/<button[^>]*data-confirm="request_changes"[^>]*disabled/);
    // A prompt for an action Hub stopped offering is not shown.
    const fewer = normalizeTaskDetail({ data: hubTaskFixture })!;
    expect(view({ prompt: { action: "complete", kind: "confirm" } }, fewer)).not.toContain("alertdialog");
  });

  test("a refusal shows as an alert with Hub's reason; success as a status", () => {
    const refused = view({ result: actionOutcome("start", refusal(409, "Task 508 is already running")) });
    expect(refused).toContain('role="alert"');
    expect(refused).toContain('data-action-result="refused"');
    expect(refused).toContain("Start was refused: Task 508 is already running. The task changed since it was shown");
    const done = view({ result: actionOutcome("wake", ok({}, 202)) });
    expect(done).toContain('data-action-result="done"');
  });

  test("a host without actions and a subtask page show no lifecycle controls", () => {
    expect(view(null)).not.toContain("data-action=");
    const withSubtask = normalizeTaskDetail({
      data: { ...hubTaskFixture, hub: detail.hub, subtasks: [{ id: 11, position: 1, title: "Part", brief: "", status: "running" }] },
    })!;
    const props = {
      navigation: { taskId: withSubtask.id, subtaskId: 11, tab: "brief" as const },
      detail: withSubtask,
      error: null,
      listTitle: null,
      liveStatus: "live" as const,
      notice: null,
      expandedSubtasks: new Set<number>(),
      onBack: () => {},
      onRetry: () => {},
      onOpenSubtask: () => {},
      onSetTab: () => {},
      onToggleSubtask: () => {},
      onOpenPullRequest: () => {},
      onOpenAgent: () => {},
      actions: {
        offered: offeredActions(withSubtask.hub),
        pending: null,
        prompt: null,
        result: null,
        onPress: () => {},
        onConfirm: () => {},
        onDismissPrompt: () => {},
        onDismissResult: () => {},
      },
    };
    expect(renderToStaticMarkup(<TaskDetailView {...props} />)).not.toContain("data-action=");
  });
});

describe("Archive task (4E-2)", () => {
  /** An ended top-level task as Hub's `task:show` sends it; Hub never offers `archive`. */
  function ended(extra: Record<string, unknown> = {}): TaskDetail {
    return normalizeTaskDetail({
      data: {
        ...hubTaskFixture,
        status: "completed",
        archived_at: null,
        hub: { ...hubTaskFixture.hub, available_actions: [] },
        ...extra,
      },
    })!;
  }
  const ARCHIVED_AT = "2026-12-19T10:00:00Z";

  function view(d: TaskDetail, actions: Partial<TaskActionsProps> = {}): string {
    return renderToStaticMarkup(
      <TaskDetailView
        navigation={{ taskId: d.id, subtaskId: null, tab: "brief" }}
        detail={d}
        error={null}
        listTitle={null}
        liveStatus="live"
        notice={null}
        expandedSubtasks={new Set()}
        onBack={() => {}}
        onRetry={() => {}}
        onOpenSubtask={() => {}}
        onSetTab={() => {}}
        onToggleSubtask={() => {}}
        onOpenPullRequest={() => {}}
        onOpenAgent={() => {}}
        actions={{
          offered: taskActions(d),
          pending: null,
          prompt: null,
          result: null,
          onPress: () => {},
          onConfirm: () => {},
          onDismissPrompt: () => {},
          onDismissResult: () => {},
          ...actions,
        }}
      />,
    );
  }

  test("only an ended, unarchived top-level task is eligible", () => {
    for (const status of ["completed", "failed", "cancelled"]) {
      expect(archiveEligible(ended({ status }))).toBe(true);
      expect(taskActions(ended({ status }))).toEqual(["archive"]);
    }
    for (const status of ["backlog", "todo", "reserved", "running", "waiting", "blocked"]) {
      expect(archiveEligible(ended({ status }))).toBe(false);
    }
    // Already archived.
    expect(archiveEligible(ended({ archived_at: ARCHIVED_AT }))).toBe(false);
    // A subtask is archived with its task; a read that names no parent proves nothing.
    expect(archiveEligible(ended({ parent_id: 508 }))).toBe(false);
    const { parent_id: _dropped, ...noParent } = { ...hubTaskFixture, status: "completed" };
    expect(archiveEligible(normalizeTaskDetail({ data: noParent })!)).toBe(false);
    expect(archiveEligible(null)).toBe(false);
    // Hub's own offer never adds it, and Hub's offers keep their order before it.
    expect(offeredActions(hub({ available_actions: ["archive"] }))).toEqual([]);
    expect(taskActions(ended({ hub: hub({ available_actions: ["cancel", "archive"] }) }))).toEqual(["cancel", "archive"]);
    expect(taskActions(ended({ status: "running", hub: hub({ available_actions: ["archive"] }) }))).toEqual([]);
  });

  test("the button shows only when eligible, and pressing it asks to confirm first", () => {
    const html = view(ended());
    expect([...html.matchAll(/data-action="([a-z_]+)"/g)].map((m) => m[1])).toEqual(["archive"]);
    expect(html).toContain(">Archive task</button>");
    for (const d of [ended({ status: "running" }), ended({ archived_at: ARCHIVED_AT }), ended({ parent_id: 508 })]) {
      expect(view(d)).not.toContain('data-action="archive"');
    }
    expect(promptFor("archive")).toEqual({ action: "archive", kind: "confirm" });
  });

  test("the confirmation warns of the permanent deletion and what remains, with a Cancel", () => {
    expect(ARCHIVE_CONFIRM).toContain("conversations and tool activity are permanently deleted");
    expect(ARCHIVE_CONFIRM).toContain("results, findings and usage remain");
    const html = view(ended(), { prompt: { action: "archive", kind: "confirm" } });
    expect(html).toContain('role="alertdialog"');
    expect(html).toContain('aria-label="Archive task"');
    expect(html).toContain("permanently deleted and cannot be restored");
    expect(html).toMatch(/<button[^>]*data-confirm="archive"[^>]*>Archive task<\/button>/);
    expect(html).toMatch(/<button[^>]*data-dismiss="archive"[^>]*>Cancel<\/button>/);
    // Other prompts keep their own dismiss label.
    const cancel = view(ended({ status: "running", hub: hub({ available_actions: ["cancel"] }) }), {
      prompt: { action: "cancel", kind: "confirm" },
    });
    expect(cancel).toMatch(/data-dismiss="cancel"[^>]*>Not now<\/button>/);
    // A prompt for a task that stopped being eligible is not shown.
    expect(view(ended({ archived_at: ARCHIVED_AT }), { prompt: { action: "archive", kind: "confirm" } })).not.toContain("alertdialog");
  });

  test("Cancel sends nothing: pressing and dismissing never reaches the Gateway", () => {
    const { sent } = recorder();
    // Pressing opens the prompt and sends nothing (App.tsx pressAction); Cancel only closes it.
    expect(promptFor("archive")).not.toBeNull();
    const html = view(ended(), { prompt: { action: "archive", kind: "confirm" } });
    expect(html).toContain('data-dismiss="archive"');
    expect(sent).toEqual([]);
    const app = readFileSync(new URL("../src/App.tsx", import.meta.url), "utf8");
    // Cancel only closes the prompt: no send, no read, no change to the task or the viewer.
    expect(app).toContain("onDismissPrompt: () => setActionPrompt(null),");
    const press = app.slice(app.indexOf("const pressAction = useCallback("), app.indexOf("const openPullRequest"));
    expect(press).toContain("setActionPrompt(prompt);");
  });

  test("confirming sends one bodyless POST /tasks/{id}/archive, then reads the task again", async () => {
    const built = buildArchiveRequest(508, ended());
    expect(built).toEqual({ ok: true, request: { action: "archive", taskId: 508 } });
    const archivedTask = { ...hubTaskFixture, status: "completed", archived_at: ARCHIVED_AT, hub: { ...hubTaskFixture.hub, available_actions: [] } };
    const { sent, send } = recorder((method, path) =>
      method === "POST" ? ok({ data: archivedTask }) : path === "/tasks/508" ? ok({ data: archivedTask }) : ok({ data: [] }),
    );
    const run = await runTaskAction(send, (built as { ok: true; request: TaskActionRequest }).request, ended());
    const posts = sent.filter((s) => s.method !== "GET");
    expect(posts).toEqual([{ method: "POST", path: "/tasks/508/archive", args: 2, body: undefined }]);
    expect(sent.filter((s) => s.method === "GET").map((s) => s.path)).toContain("/tasks/508");
    expect(run.outcome.kind).toBe("done");
    expect(run.outcome.message).toContain("Task archived");
    expect(run.refreshed.ok && run.refreshed.detail.archived_at).toBe(ARCHIVED_AT);
    if (run.refreshed.ok) expect(taskActions(run.refreshed.detail)).toEqual([]);
  });

  test("an ineligible or other task's archive is not sent", () => {
    expect(buildArchiveRequest(508, ended({ status: "running" }))).toEqual({
      ok: false,
      message: "Archive task is no longer offered for this task.",
    });
    expect(buildArchiveRequest(508, ended({ archived_at: ARCHIVED_AT })).ok).toBe(false);
    expect(buildArchiveRequest(999, ended()).ok).toBe(false);
    expect(buildArchiveRequest(508, null).ok).toBe(false);
  });

  test("a failed archive shows an error, and the task is not marked archived", async () => {
    for (const answer of [refusal(409, "Archive a task once it has ended", "tasks.not_archivable"), refusal(502, "Bad gateway")]) {
      const still = { ...hubTaskFixture, status: "completed", archived_at: null, hub: { ...hubTaskFixture.hub, available_actions: [] } };
      const { sent, send } = recorder((method, path) =>
        method === "POST" ? answer : path === "/tasks/508" ? ok({ data: still }) : ok({ data: [] }),
      );
      const run = await runTaskAction(send, { action: "archive", taskId: 508 }, ended());
      expect(sent.filter((s) => s.method === "POST")).toHaveLength(1);
      expect(run.outcome.kind).not.toBe("done");
      expect(run.outcome.message).toContain("Archive task");
      expect(run.refreshed.ok && run.refreshed.detail.archived_at).toBeNull();
      if (run.refreshed.ok) expect(taskActions(run.refreshed.detail)).toEqual(["archive"]);
      const html = view(ended(), { result: run.outcome });
      expect(html).toContain('role="alert"');
      expect(html).not.toContain("Task archived");
    }
    // A thrown send is a failure too; the read still runs.
    const thrown: GatewaySend = async (method) => {
      if (method === "POST") throw new Error("socket closed");
      return ok({ data: { ...hubTaskFixture, status: "completed" } });
    };
    expect((await runTaskAction(thrown, { action: "archive", taskId: 508 })).outcome.kind).toBe("failed");
  });

  test("the panel only closes the viewer for a successful archive or a newly read archived_at", () => {
    const app = readFileSync(new URL("../src/App.tsx", import.meta.url), "utf8");
    const run = app.slice(app.indexOf("const runAction = useCallback("), app.indexOf("const pressAction = useCallback("));
    expect(run).toContain('action === "archive" ? buildArchiveRequest(taskId, shown)');
    expect(run).toContain('if (action === "archive" && run.outcome.kind === "done") {');
    expect(run).toContain("if (archivedAt) applyArchived(taskId, archivedAt);");
    expect(app).toContain("offered: detail?.id === navigation.taskId ? taskActions(detail) : [],");
  });
});
