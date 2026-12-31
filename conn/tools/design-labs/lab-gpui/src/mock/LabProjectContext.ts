import { createContext, useContext } from "react";
import { useLabChoice } from "./labState";

export const LabProjectContext = createContext("No project");
/** False in a panel group, which belongs to no thread. */
export const InThreadContext = createContext(true);

/** Whether the open thread has a project. Defaults to the fixture thread's own; the inspector can flip it. */
export function useHasProject() {
  const project = useContext(LabProjectContext);
  const own = project === "No project" ? "none" : "linked";
  return useLabChoice("Thread", "project", "Project", ["linked", "none"], own) === "linked";
}
