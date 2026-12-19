// Where a task's Instance can be seen: Mission Control's native Fleet for a live, bound Instance,
// or the task's own retained record once the Instance is gone or the task is archived.
//
// Hub's task record is the only lifecycle evidence (`hub.instance_state`, `hub.instance_id`,
// `archived_at`). The `GET /api/v1/instances` row (`task.workspace`) only says the Instance is in
// the caller's inventory: a missing row never means the task was archived or torn down. Opening
// Fleet is navigation only (`openFleetInstance`, 6B-2): it never connects to, wakes or changes the
// Instance, and nothing here falls back to another Node, Station connection or Instance.

import type { TaskDetail, TaskStatus } from "@/types";

export type TaskFleetState =
  /** Hub has not bound an Instance yet, and the task has not ended. */
  | "never_started"
  | "creating"
  | "waking"
  | "awake"
  | "asleep"
  /** Setup failed; the Instance still exists. */
  | "failed"
  /** Hub bound an Instance it no longer finds. */
  | "missing"
  /** The task ended and its Instance is torn down, or is being torn down. */
  | "ended"
  /** `task:archive` deleted the conversation history (`archived_at`). */
  | "archived"
  /** Hub sent no instance evidence, or a state this version does not name. */
  | "unreported";

export interface TaskFleetLink {
  state: TaskFleetState;
  /** The state in one or two words. */
  label: string;
  /** What the person can do or expect, in plain words. */
  note: string;
  /** The Hub Instance Fleet may show; `null` whenever the view must not offer Fleet. */
  instanceId: number | null;
  /** The durable destination of the task's record: always the task itself. */
  recordTaskId: number;
  alarming: boolean;
}

const ENDED_STATUSES: ReadonlySet<TaskStatus> = new Set(["completed", "failed", "cancelled"]);

/** A Hub Instance ID the host accepts (`instanceId` > 0), or `null`. */
export function validInstanceId(value: unknown): number | null {
  return typeof value === "number" && Number.isSafeInteger(value) && value > 0 ? value : null;
}

function link(
  task: TaskDetail,
  state: TaskFleetState,
  label: string,
  note: string,
  instanceId: number | null = null,
  alarming = false,
): TaskFleetLink {
  return { state, label, note, instanceId, recordTaskId: task.id, alarming };
}

/** Live states whose Instance Fleet can show. */
const LIVE_LABEL: Partial<Record<string, [TaskFleetState, string]>> = {
  creating: ["creating", "Creating"],
  waking: ["waking", "Waking"],
  awake: ["awake", "Awake"],
  asleep: ["asleep", "Asleep"],
  failed: ["failed", "Setup failed"],
};

/**
 * Where the task's Instance can be seen, from Hub's task record. Fleet is offered only for a
 * live Instance Hub binds by a positive ID that the caller's Instance inventory also lists.
 */
export function taskFleetLink(task: TaskDetail): TaskFleetLink {
  const record = `Its record stays on task #${task.id}.`;
  if (typeof task.archived_at === "string" && task.archived_at.trim()) {
    return link(
      task,
      "archived",
      "Archived",
      `No running instance. Conversation history was deleted; retained evidence stays on task #${task.id}.`,
    );
  }
  const hub = task.hub ?? null;
  if (!hub) return link(task, "unreported", "Not reported", "Hub did not report this task's instance.");
  const id = validInstanceId(hub.instance_id);
  const name = id === null ? "The instance" : `Instance #${id}`;
  switch (hub.instance_state) {
    case "unassigned":
      return ENDED_STATUSES.has(task.status)
        ? link(task, "ended", "Ended", `No running instance: it was torn down. ${record}`)
        : link(task, "never_started", "Not started", "Hub has not created an instance for this task yet.");
    case "removing":
      return link(task, "ended", "Tearing down", `${name} is being removed. ${record}`);
    case "missing":
      return link(task, "missing", "Missing", `${name} is gone from Hub, so Fleet cannot show it. ${record}`, null, true);
    case "unknown":
      return link(task, "unreported", "Unknown", "Hub sent an instance state this panel does not know.");
  }
  const live = LIVE_LABEL[hub.instance_state];
  if (!live) return link(task, "unreported", "Unknown", "Hub sent an instance state this panel does not know.");
  const [state, label] = live;
  const alarming = state === "failed";
  if (id === null) return link(task, state, label, "Hub named no instance, so Fleet cannot show it.", null, alarming);
  // The inventory row is descriptive only, but without it Fleet has nothing to select.
  if (task.workspace?.instance_id !== id) {
    return link(task, state, label, `${name} is not in your Instances, so Fleet cannot show it.`, null, alarming);
  }
  const wakes = state === "asleep" ? " Opening Fleet does not wake it." : "";
  return link(task, state, label, `Show ${name} in Fleet.${wakes}`, id, alarming);
}

/** The exact `POST /conn/host-action` body that shows Hub Instance `instanceId` in Fleet (6B-2). */
export interface OpenFleetInstanceAction {
  action: "openFleetInstance";
  instanceId: number;
}

/** The host action for a valid Instance ID, or `null`: a missing or non-positive ID is never sent. */
export function openFleetInstanceAction(instanceId: unknown): OpenFleetInstanceAction | null {
  const id = validInstanceId(instanceId);
  return id === null ? null : { action: "openFleetInstance", instanceId: id };
}

export type FleetOpenOutcome =
  | { ok: true; instanceId: number }
  /** Nothing was sent: the shown task no longer offers this Instance. */
  | { ok: false; sent: false; message: string }
  /** The host refused or could not take the action. */
  | { ok: false; sent: true; message: string };

/** Whether a host's refusal says it does not know `openFleetInstance` (an older Conn). */
export function isUnsupportedHostAction(message: string): boolean {
  return /unknown variant|invalid host action|not supported|unsupported|\(404\)|\(405\)|\(501\)/i.test(message);
}

/**
 * Asks the host to show the task's Instance in Fleet. `requested` is the Instance the person
 * pressed; it is sent only while the shown task still offers exactly that Instance, so a stale
 * press never opens another one. A refusal is reported as-is: nothing else is opened instead.
 */
export async function openTaskInFleet(
  send: (action: OpenFleetInstanceAction) => Promise<void>,
  task: TaskDetail | null,
  requested: number,
): Promise<FleetOpenOutcome> {
  const offered = task ? taskFleetLink(task).instanceId : null;
  const action = offered !== null && offered === requested ? openFleetInstanceAction(offered) : null;
  if (!action) {
    return { ok: false, sent: false, message: "This task no longer has that instance, so Fleet was not opened." };
  }
  try {
    await send(action);
    return { ok: true, instanceId: action.instanceId };
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    return {
      ok: false,
      sent: true,
      message: isUnsupportedHostAction(message)
        ? `This Conn version cannot open Fleet from Tasks. Instance #${action.instanceId} was not opened.`
        : `Fleet did not open instance #${action.instanceId}: ${message}`,
    };
  }
}
