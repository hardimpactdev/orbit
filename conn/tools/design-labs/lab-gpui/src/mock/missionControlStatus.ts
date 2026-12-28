// What Mission Control's redesigned pages say about a task: one state, in plain words.
import type { StateName } from "./MissionControlProperties";
import type { TaskRecord } from "./missionControlTasks";
import { formatAge } from "./pullRequestFixture";
import type { BoardTask } from "./tasksFixture";

export interface PlainStatus {
  readonly text: string;
  /** Left out while nothing happens: "To do" and "Backlog" need no sign. */
  readonly state?: StateName;
}
const minutes = (from: string, to: string) => (Date.parse(to) - Date.parse(from)) / 60_000;

export const isRunning = (task: BoardTask) =>
  task.lane === "In progress" &&
  !task.waitingOn &&
  !task.attention &&
  !task.error &&
  task.agents.some((agent) => agent.state === "Working");

export function plainStatus(task: BoardTask, record: TaskRecord, now: string): PlainStatus {
  if (task.attention) return { text: "Waiting for your answer", state: "question" };
  if (task.failed_at) return { text: "Failed", state: "failed" };
  if (task.error) return { text: "Stopped · needs you", state: "failed" };
  switch (task.lane) {
    case "Backlog":
      return { text: "Backlog" };
    case "To do":
      return record.waitsFor
        ? { text: "Waiting to start", state: "paused" }
        : { text: "To do" };
    case "Done": {
      const deployed = record.revisions.at(-1)?.stages[6] === "passed" && task.merged_at;
      return {
        text: deployed ? `Deployed · ${formatAge(minutes(deployed, now))}` : "Done",
        state: "passed",
      };
    }
    case "In progress":
      if (task.waitingOn === "checks") return { text: "Waiting for checks", state: "paused" };
      if (task.waitingOn === "merge") return { text: "Waiting to merge", state: "paused" };
      if (record.doing) return { text: `Working · ${record.doing}`, state: "working" };
      if (task.agents.some((agent) => agent.role === "Reviewer" && agent.state === "Working"))
        return { text: "In review", state: "working" };
      return { text: "Working", state: "working" };
  }
}
