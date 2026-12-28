// What Mission Control's redesigned pages say about a task: one state, in plain words.
import type { Tone } from "./MissionControlProperties";
import type { TaskRecord } from "./missionControlTasks";
import { formatAge } from "./pullRequestFixture";
import type { BoardTask } from "./tasksFixture";

export interface PlainStatus {
  readonly text: string;
  /** Left out while nothing happens: "To do" and "Backlog" need no sign. */
  readonly icon?: string;
  readonly tone: Tone;
  readonly turns?: true;
}
const minutes = (from: string, to: string) => (Date.parse(to) - Date.parse(from)) / 60_000;

export const isRunning = (task: BoardTask) =>
  task.lane === "In progress" &&
  !task.waitingOn &&
  !task.attention &&
  !task.error &&
  task.agents.some((agent) => agent.state === "Working");

export function plainStatus(task: BoardTask, record: TaskRecord, now: string): PlainStatus {
  if (task.attention) return { text: "Waiting for your answer", icon: "help", tone: "warning" };
  if (task.failed_at) return { text: "Failed", icon: "error-circle", tone: "bad" };
  if (task.error) return { text: "Stopped · needs you", icon: "error-circle", tone: "bad" };
  switch (task.lane) {
    case "Backlog":
      return { text: "Backlog", tone: "quiet" };
    case "To do":
      return record.waitsFor
        ? { text: "Waiting to start", icon: "clock", tone: "quiet" }
        : { text: "To do", tone: "quiet" };
    case "Done": {
      const deployed = record.revisions.at(-1)?.stages[6] === "passed" && task.merged_at;
      return {
        text: deployed ? `Deployed · ${formatAge(minutes(deployed, now))}` : "Done",
        icon: "check",
        tone: "good",
      };
    }
    case "In progress":
      if (task.waitingOn === "checks") return { text: "Waiting for checks", icon: "clock", tone: "quiet" };
      if (task.waitingOn === "merge") return { text: "Waiting to merge", icon: "clock", tone: "quiet" };
      if (record.doing) return { text: `Working · ${record.doing}`, icon: "circle-dashed-dot", tone: "busy", turns: true };
      if (task.agents.some((agent) => agent.role === "Reviewer" && agent.state === "Working"))
        return { text: "In review", icon: "circle-dashed-dot", tone: "busy", turns: true };
      return { text: "Working", icon: "circle-dashed-dot", tone: "busy", turns: true };
  }
}
