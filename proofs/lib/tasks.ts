import { expect } from "bun:test";
import { until } from "./incus";
import type { instances } from "./instances";

export const objective = { id: "tests", position: 1, title: "Tests pass.", verify_command: "true" };
export const brief = (problem: string, outcome = "The private preview serves the proof page with marker A.") =>
  `**Problem:**\n- ${problem}\n\n**Expected outcome:**\n- ${outcome}\n\n**Guardrails:**\n- Must hold: only public/orbit-proof.html changes; nothing is pushed or published.\n`;

// Tasks that run on a copy of their Project's default Instance.
export function tasks(steps: ReturnType<typeof instances>) {
  const { ok, call, wait } = steps;
  const task = (id: number) => ok("GET", "/tasks/" + id).data;
  // A task that enters `todo` asks for its own start.
  function todo(project_id: number, title: string, text: string) {
    const body = { project_id, title, mode: "manual", brief: text, objectives: [objective] };
    const { id } = ok("POST", "/tasks", body, { status: 201 }).data;
    expect(ok("PATCH", "/tasks/" + id, { status: "todo" }).data).toMatchObject({ status: "todo", mode: "manual", interactive: { phase: "pending" } });
    return id as number;
  }
  // The task of an annotation batch edits in turns until it is finished. A Project has one at a time, and it enters
  // `todo` by itself.
  async function edits(project_id: number, title: string, text: string) {
    const body = { project_id, batch_id: title, entry: "annotator", annotations: text, title, brief: text, objectives: [objective] };
    const { task_id } = ok("POST", "/tasks/annotator-batches", body, { status: 201 }).data;
    await until("the batch's task in todo", 30, () => task(task_id).status === "todo");
    expect(task(task_id)).toMatchObject({ mode: "manual", manual_gate: null, interactive: { phase: "pending" } });
    return task_id as number;
  }
  // Starting it again is allowed once that one lets go of it, and changes nothing it has.
  async function start(id: number, seconds = 240) {
    let reply: any;
    await until("the task's own start", seconds, () => (reply = call("POST", `/tasks/${id}/start`)).code !== "extension.busy");
    expect([reply.status, reply.code, reply.data?.kind]).toEqual([202, undefined, "tasks.provision"]);
    return wait(reply.data.id, seconds);
  }
  return { task, todo, edits, start };
}
