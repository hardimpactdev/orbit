// Linking a task to its Fleet Instance or its retained record (slice 6B-3): the exact
// `openFleetInstance` host action (6B-2), states read only from Hub's task record, missing and
// non-positive IDs, an older host, stale Project replies, sleeping, torn-down and archived tasks.
import { afterEach, describe, expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import { dispatchHostAction } from "../src/bridge";
import { TaskDetailView, type TaskDetailViewProps } from "../src/components/TaskDetailView";
import {
  type OpenFleetInstanceAction,
  isUnsupportedHostAction,
  openFleetInstanceAction,
  openTaskInFleet,
  taskFleetLink,
} from "../src/lib/fleet";
import { type GatewayAnswer, isCurrentReply, projectKeyOf, readTaskDetail } from "../src/lib/loading";
import { decodeTaskDetail, hydrateWorkspaces } from "../src/lib/omega";
import type { TaskDetail } from "../src/types";
import { hubProject, hubTaskFixture } from "./hubFixtures";

const INSTANCE = 3482;
const instanceRow = { id: INSTANCE, project: "demo", project_id: 7, name: "task-508", node: "beast", branch: "task-508" };

/** A decoded task bound to Instance 3482, with the inventory row joined unless `workspace: false`. */
function task(extra: Record<string, unknown> = {}, opts: { workspace?: boolean } = {}): TaskDetail {
  const hub = { ...hubTaskFixture.hub, ...((extra.hub as Record<string, unknown>) ?? {}) };
  const decoded = decodeTaskDetail({ data: { ...hubTaskFixture, attention: null, ...extra, hub } });
  if (!decoded) throw new Error("fixture did not decode");
  if (opts.workspace === false) return decoded;
  const [joined] = hydrateWorkspaces([decoded], [instanceRow]);
  return joined!;
}

function props(detail: TaskDetail, extra: Partial<TaskDetailViewProps> = {}): TaskDetailViewProps {
  return {
    navigation: { taskId: detail.id, subtaskId: null, tab: "brief" },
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
    onOpenFleetInstance: () => {},
    ...extra,
  };
}

function render(detail: TaskDetail, extra: Partial<TaskDetailViewProps> = {}): string {
  return renderToStaticMarkup(<TaskDetailView {...props(detail, extra)} />);
}

/** A fake host: records each action, and answers as `answer` says. */
function fakeHost(answer: (action: OpenFleetInstanceAction) => Promise<void> = async () => {}) {
  const sent: OpenFleetInstanceAction[] = [];
  return {
    sent,
    send: (action: OpenFleetInstanceAction) => {
      sent.push(action);
      return answer(action);
    },
  };
}

describe("the Fleet host action", () => {
  const realFetch = globalThis.fetch;
  afterEach(() => {
    globalThis.fetch = realFetch;
  });

  test("sends exactly 6B-2's openFleetInstance body to /conn/host-action", async () => {
    const calls: { url: string; init: RequestInit }[] = [];
    globalThis.fetch = (async (url: string, init: RequestInit) => {
      calls.push({ url, init });
      return new Response("{}", { status: 200 });
    }) as unknown as typeof fetch;
    const bridge = { url: "http://127.0.0.1:4100", token: "tok" };
    const outcome = await openTaskInFleet((action) => dispatchHostAction(bridge, { ...action }), task(), INSTANCE);
    expect(outcome).toEqual({ ok: true, instanceId: INSTANCE });
    expect(calls).toHaveLength(1);
    expect(calls[0]!.url).toBe("http://127.0.0.1:4100/conn/host-action");
    expect(calls[0]!.init.method).toBe("POST");
    expect(calls[0]!.init.body).toBe(`{"action":"openFleetInstance","instanceId":${INSTANCE}}`);
    expect(JSON.parse(String(calls[0]!.init.body))).toEqual({ action: "openFleetInstance", instanceId: INSTANCE });
  });

  test("a missing or non-positive ID never becomes a request", () => {
    for (const id of [null, undefined, 0, -3, 1.5, "3482", Number.NaN]) expect(openFleetInstanceAction(id)).toBeNull();
    expect(openFleetInstanceAction(7)).toEqual({ action: "openFleetInstance", instanceId: 7 });
  });

  test("the view offers Fleet for a bound, listed Instance, and pressing it names that Instance", () => {
    const html = render(task({ hub: { instance_state: "awake", power: "awake" } }));
    expect(html).toContain(`data-fleet-instance="${INSTANCE}"`);
    expect(html).toContain(`aria-label="Show instance #${INSTANCE} in Fleet"`);
    expect(html).toContain('data-fleet-state="awake"');
  });

  test("without a host callback the row stays text", () => {
    const html = render(task(), { onOpenFleetInstance: undefined });
    expect(html).not.toContain("data-fleet-instance");
    expect(html).toContain('data-fleet-state="asleep"');
  });
});

describe("missing IDs and stale Instances", () => {
  test("no Hub instance ID, or a non-positive one, offers no Fleet and sends nothing", async () => {
    for (const instance_id of [null, 0, -4]) {
      const t = task({ instance_id: null, hub: { instance_state: "awake", instance_id } }, { workspace: false });
      expect(taskFleetLink(t).instanceId).toBeNull();
      expect(render(t)).not.toContain("data-fleet-instance");
      const host = fakeHost();
      const outcome = await openTaskInFleet(host.send, t, INSTANCE);
      expect(outcome.ok).toBe(false);
      expect(host.sent).toEqual([]);
    }
  });

  test("a press for an Instance the task no longer offers is not sent", async () => {
    const host = fakeHost();
    expect(await openTaskInFleet(host.send, task(), 9999)).toMatchObject({ ok: false, sent: false });
    expect(await openTaskInFleet(host.send, null, INSTANCE)).toMatchObject({ ok: false, sent: false });
    // Hub moved the task to Instance 77, which the inventory does not list: nothing opens.
    const moved = task({ hub: { instance_id: 77 } });
    expect(await openTaskInFleet(host.send, moved, INSTANCE)).toMatchObject({ ok: false, sent: false });
    expect(await openTaskInFleet(host.send, moved, 77)).toMatchObject({ ok: false, sent: false });
    expect(host.sent).toEqual([]);
  });

  test("Hub's missing Instance is alarming and never opened", () => {
    const t = task({ hub: { instance_state: "missing" } });
    const fleet = taskFleetLink(t);
    expect(fleet).toMatchObject({ state: "missing", instanceId: null, alarming: true, recordTaskId: 508 });
    expect(render(t)).not.toContain("data-fleet-instance");
  });

  test("an Instance absent from the inventory is not offered, and is never read as archived", () => {
    const fleet = taskFleetLink(task({}, { workspace: false }));
    expect(fleet.state).toBe("asleep");
    expect(fleet.instanceId).toBeNull();
    expect(fleet.note).toContain("not in your Instances");
  });
});

describe("an older or refusing host", () => {
  test("an unsupported host action is reported, sent once, and nothing else is opened", async () => {
    const host = fakeHost(async () => {
      throw new Error("Invalid host action: unknown variant `openFleetInstance`, expected one of `openPullRequest`");
    });
    const outcome = await openTaskInFleet(host.send, task(), INSTANCE);
    expect(outcome).toMatchObject({ ok: false, sent: true });
    expect(!outcome.ok && outcome.message).toContain("cannot open Fleet");
    expect(host.sent).toEqual([{ action: "openFleetInstance", instanceId: INSTANCE }]);
  });

  test("another refusal keeps the host's words", async () => {
    const host = fakeHost(async () => {
      throw new Error("Host action failed (503)");
    });
    const outcome = await openTaskInFleet(host.send, task(), INSTANCE);
    expect(!outcome.ok && outcome.message).toBe(`Fleet did not open instance #${INSTANCE}: Host action failed (503)`);
    expect(host.sent).toHaveLength(1);
    expect(isUnsupportedHostAction("Host action failed (503)")).toBe(false);
    expect(isUnsupportedHostAction("Host action failed (404)")).toBe(true);
  });
});

describe("stale Project replies", () => {
  test("a reply read for another Project is not current", () => {
    expect(projectKeyOf({ projectId: " p1 " })).toBe("p1");
    expect(projectKeyOf({ projectId: "" })).toBeNull();
    expect(projectKeyOf(null)).toBeNull();
    expect(isCurrentReply({ seq: 3, project: "p1" }, { seq: 3, project: "p1" })).toBe(true);
    expect(isCurrentReply({ seq: 3, project: "p1" }, { seq: 3, project: "p2" })).toBe(false);
    expect(isCurrentReply({ seq: 3, project: "p1" }, { seq: 4, project: "p1" })).toBe(false);
  });

  test("an Instance row of another Project never becomes the task's workspace or Fleet link", async () => {
    const base = task({}, { workspace: false });
    for (const row of [
      { ...instanceRow, project_id: 99 },
      { ...instanceRow, project: "other", project_id: undefined },
    ]) {
      const [joined] = hydrateWorkspaces([base], [row]);
      expect(joined!.workspace ?? null).toBeNull();
      expect(taskFleetLink(joined!).instanceId).toBeNull();
    }
    // The detail read joins the same way: an /instances reply for another Project is dropped.
    const answers: Record<string, unknown> = {
      [`/tasks/508`]: { data: { ...hubTaskFixture, project: hubProject } },
      [`/tasks/508/agents`]: { data: [] },
      [`/instances?limit=200&project=demo`]: { data: [{ ...instanceRow, project: "other", project_id: 99 }], meta: {} },
    };
    const get = async (path: string): Promise<GatewayAnswer> => ({ status: 200, body: answers[path] ?? null, error: null, code: null });
    const read = await readTaskDetail(get, 508);
    expect(read.ok && read.detail.workspace).toBeFalsy();
    expect(read.ok && taskFleetLink(read.detail).instanceId).toBeNull();
    answers[`/instances?limit=200&project=demo`] = { data: [instanceRow], meta: {} };
    const good = await readTaskDetail(get, 508);
    expect(good.ok && taskFleetLink(good.detail).instanceId).toBe(INSTANCE);
  });
});

describe("each state from Hub's task record", () => {
  test("a sleeping Instance opens in Fleet without waking", async () => {
    const t = task({ hub: { instance_state: "asleep", power: "asleep", available_actions: ["wake"] } });
    const fleet = taskFleetLink(t);
    expect(fleet).toMatchObject({ state: "asleep", label: "Asleep", instanceId: INSTANCE });
    expect(fleet.note).toContain("does not wake");
    const host = fakeHost();
    await openTaskInFleet(host.send, t, INSTANCE);
    // Only navigation: no wake or other action is asked of the host.
    expect(host.sent).toEqual([{ action: "openFleetInstance", instanceId: INSTANCE }]);
  });

  test("never started, creating and awake read distinctly", () => {
    const never = taskFleetLink(task({ status: "todo", instance_id: null, hub: { instance_state: "unassigned", instance_id: null } }, { workspace: false }));
    expect(never).toMatchObject({ state: "never_started", label: "Not started", instanceId: null });
    expect(taskFleetLink(task({ hub: { instance_state: "creating" } }))).toMatchObject({ state: "creating", instanceId: INSTANCE });
    expect(taskFleetLink(task({ hub: { instance_state: "awake" } }))).toMatchObject({ state: "awake", instanceId: INSTANCE });
  });

  test("a torn-down task keeps its task ID as the record and offers no Fleet", () => {
    for (const t of [
      task({ status: "completed", instance_id: null, hub: { instance_state: "unassigned", instance_id: null } }, { workspace: false }),
      task({ status: "completed", hub: { instance_state: "removing" } }),
    ]) {
      const fleet = taskFleetLink(t);
      expect(fleet.state).toBe("ended");
      expect(fleet.instanceId).toBeNull();
      expect(fleet.recordTaskId).toBe(508);
      expect(fleet.note).toContain("task #508");
      const html = render(t);
      expect(html).toContain('data-fleet-state="ended"');
      expect(html).toContain('data-record-task="508"');
      expect(html).not.toContain("data-fleet-instance");
    }
  });

  test("an archived task shows its record and no running host, even when Hub still names an Instance", () => {
    const t = task({ status: "completed", archived_at: "2026-12-18T10:00:00Z", hub: { instance_state: "awake", power: "awake" } });
    expect(t.workspace?.instance_id).toBe(INSTANCE);
    const fleet = taskFleetLink(t);
    expect(fleet).toMatchObject({ state: "archived", label: "Archived", instanceId: null, recordTaskId: 508 });
    expect(fleet.note).toContain("No running instance");
    expect(fleet.note).toContain("task #508");
    const html = render(t);
    expect(html).toContain('data-fleet-state="archived"');
    expect(html).not.toContain("data-fleet-instance");
  });

  test("no Hub evidence reads as not reported, not archived", () => {
    const decoded = decodeTaskDetail({ data: { ...hubTaskFixture, hub: undefined } })!;
    expect(taskFleetLink(decoded)).toMatchObject({ state: "unreported", instanceId: null });
  });
});
