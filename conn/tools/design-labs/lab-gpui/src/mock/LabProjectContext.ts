import { createContext, useContext } from "react";
import { useLabChoice } from "./labState";

export const LabProjectContext = createContext("No project");
/** False in a window of its own, whose panels belong to no thread. */
export const InThreadContext = createContext(true);

/** Where a panel keeps its drafts. In a thread that is the browser's storage, by project. A panel in a window of its own
 *  is a new one: it has its own (`ownDraftStorage`), which starts empty and goes with it. */
export type DraftStorage = Pick<Storage, "getItem" | "setItem" | "removeItem">;
export const DraftStorageContext = createContext<DraftStorage>({
  getItem: (key) => localStorage.getItem(key),
  setItem: (key, value) => localStorage.setItem(key, value),
  removeItem: (key) => localStorage.removeItem(key),
});
export function ownDraftStorage(): DraftStorage {
  const kept = new Map<string, string>();
  return {
    getItem: (key) => kept.get(key) ?? null,
    setItem: (key, value) => void kept.set(key, value),
    removeItem: (key) => void kept.delete(key),
  };
}

/** Whether the open thread has a project. Defaults to the fixture thread's own; the inspector can flip it. */
export function useHasProject() {
  const project = useContext(LabProjectContext);
  const own = project === "No project" ? "none" : "linked";
  return useLabChoice("Thread", "project", "Project", ["linked", "none"], own) === "linked";
}
