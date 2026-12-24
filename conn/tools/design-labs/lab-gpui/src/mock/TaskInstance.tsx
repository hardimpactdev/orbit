import { useLabChoice } from "./labState";
import { BOARD_TASKS, INSTANCE_STATES, taskKey, type BoardTask, type InstanceState } from "./tasksFixture";

const waitingTask = BOARD_TASKS.find((task) => task.waitingOn);

/** `hub.instance_state` of ORB-287, which waits for its checks, switched in the State inspector's
 *  Tasks section. It drives that card's badge and the detail page's Instance row. */
export function useInstanceState(visible = true): InstanceState {
  const value = useLabChoice(
    "Tasks",
    "instance",
    waitingTask ? `${taskKey(waitingTask)} instance` : "Instance",
    INSTANCE_STATES,
    "asleep",
    visible,
  );
  return (INSTANCE_STATES as readonly string[]).includes(value) ? (value as InstanceState) : "asleep";
}

/** A running task's instance state: the switch for ORB-287, the fixture's value or awake otherwise. */
export function taskInstance(task: BoardTask, switched: InstanceState): InstanceState {
  return task.id === waitingTask?.id ? switched : (task.instance ?? "awake");
}

export const instanceStateText: Record<InstanceState, string> = {
  awake: "Awake",
  asleep: "Asleep",
  waking: "Waking",
};
