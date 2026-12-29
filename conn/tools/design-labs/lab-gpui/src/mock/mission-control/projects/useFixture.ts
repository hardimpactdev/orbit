// A state of these pages in the lab's inspector, that a button on the page can leave too ("Try again").
import { writeChoice } from "../../labState";
import { useLabChoice } from "../shared";

const SECTION = "Mission Control";

export function useFixture<State extends string>(key: string, label: string, states: readonly State[]) {
  const state = useLabChoice(SECTION, key, label, states) as State;
  const set = (next: State) =>
    writeChoice({ kind: "choice", section: SECTION, key, label, options: states, fallback: states[0]! }, next);
  return [state, set] as const;
}
