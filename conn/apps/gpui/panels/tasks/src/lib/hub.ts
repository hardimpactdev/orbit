// Hub's authoritative task state in plain words: the instance evidence (`hub`), and the concrete
// blockers a task reports (`todo_readiness`, `last_admission_refusal`, `start_waiting`,
// attention). Read-only: nothing here offers or runs a lifecycle action (lib/actions.ts does), and
// opening a task wakes nothing.

import type { HubInstanceState, HubTaskState, TaskSummary } from "@/types";
import { attentionReasonText } from "./status";

/** The task instance's situation, as Hub's `hub.instance_state` names it. */
export const HUB_INSTANCE_TEXT: Record<HubInstanceState, string> = {
  unassigned: "No workspace yet",
  creating: "Creating",
  asleep: "Asleep",
  waking: "Waking",
  awake: "Awake",
  failed: "Setup failed",
  removing: "Removing",
  missing: "Missing",
  unknown: "Unknown",
};

const POWER_TEXT: Record<HubTaskState["power"], string> = { awake: "awake", asleep: "asleep", unknown: "unknown" };
const SETUP_TEXT: Record<HubTaskState["setup"], string> = { ready: "ready", not_ready: "not ready", unknown: "unknown" };
const STATION_TEXT: Record<HubTaskState["station"], string> = {
  usable: "usable",
  unavailable: "unavailable",
  unknown: "unknown",
};

export interface HubEvidenceText {
  /** The instance's situation (`instance_state`). */
  instance: string;
  /** Whether the instance's situation is a problem a person should see. */
  alarming: boolean;
  /** Power, setup and Station on one line. */
  facts: string;
  /** What Hub sent that this version does not name, in Hub's words; empty when nothing. */
  unrecognized: string;
}

/** Hub's evidence in plain words, or `null` when the read carried none. */
export function hubEvidenceText(hub: HubTaskState | null | undefined): HubEvidenceText | null {
  if (!hub) return null;
  return {
    instance: HUB_INSTANCE_TEXT[hub.instance_state],
    alarming: hub.instance_state === "failed" || hub.instance_state === "missing",
    facts: `Power ${POWER_TEXT[hub.power]} · Setup ${SETUP_TEXT[hub.setup]} · Station ${STATION_TEXT[hub.station]}`,
    unrecognized: hub.unrecognized.map((u) => `${u.field.replaceAll("_", " ")} “${u.value}”`).join(", "),
  };
}

export type BlockerKind = "attention" | "admission" | "readiness" | "start_waiting";

export interface TaskBlocker {
  kind: BlockerKind;
  /** The blocker in plain words, with Hub's message. */
  text: string;
}

function sentence(text: string): string {
  return text ? text[0]!.toUpperCase() + text.slice(1) : text;
}

/**
 * What holds the task, most pressing first: an attention that is not a question (questions show
 * as the status), the last merge admission refusal, then readiness issues of a `backlog` task and
 * a start that waits for an Instance.
 */
export function taskBlockers(task: TaskSummary): TaskBlocker[] {
  const out: TaskBlocker[] = [];
  const attention = task.attention ?? null;
  if (attention && attention.kind !== "question" && attention.kind !== "direction" && attention.kind !== "observation") {
    const reason = attentionReasonText(attention.reason);
    const message = attention.message ?? null;
    const text = [reason ? sentence(reason) : null, message].filter(Boolean).join(": ");
    if (text) out.push({ kind: "attention", text });
  }
  if (task.last_admission_refusal) out.push({ kind: "admission", text: `Merge refused: ${task.last_admission_refusal}` });
  const readiness = task.todo_readiness ?? null;
  if (readiness && !readiness.ready) {
    if (readiness.issues.length === 0) out.push({ kind: "readiness", text: "Not ready for to do" });
    for (const issue of readiness.issues) out.push({ kind: "readiness", text: `Not ready: ${issue.message}` });
  }
  const waiting = task.start_waiting ?? null;
  if (waiting) {
    const position = typeof waiting.position === "number" ? ` (#${waiting.position} in queue)` : "";
    out.push({ kind: "start_waiting", text: `${waiting.message || "Waiting for an Instance"}${position}` });
  }
  return out;
}

/** Instance situations worth a word on a card; the rest stay quiet. */
const CARD_INSTANCE: Partial<Record<HubInstanceState, string>> = {
  creating: "Creating workspace",
  asleep: "Asleep",
  waking: "Waking",
  failed: "Workspace setup failed",
  removing: "Removing workspace",
  missing: "Workspace missing",
};

/**
 * The card's one blocker line: its most pressing blocker (with a count of the rest), else Hub's
 * instance situation when it matters. Empty when nothing holds the task.
 */
export function taskCardBlocker(task: TaskSummary): string {
  const blockers = taskBlockers(task);
  if (blockers.length > 0) {
    const more = blockers.length > 1 ? ` (+${blockers.length - 1})` : "";
    return `${blockers[0]!.text}${more}`;
  }
  const state = task.hub?.instance_state;
  return (state && CARD_INSTANCE[state]) || "";
}
