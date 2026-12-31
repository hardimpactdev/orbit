// What the page knows and when that was: the states of the lab, and the clock that runs.
import { useContext, useMemo } from "react";
import { ConnectionContext } from "../../MissionControlConnection";
import { useNow } from "../processes/workload";
import { useFleet, type Fleet } from "../recording/fleet";
import { useLabChoice } from "../shared";
import { HOUR, LOADED, MINUTE, SECOND } from "./fixture";
import type { Known } from "./reading";
import { schedule, type FleetName } from "./schedule";

const STATES = ["ready", "all idle", "GitHub refused", "no runners", "nothing yet", "no access", "loading", "error"] as const;
export type State = (typeof STATES)[number];

const nameOf = (state: State, { calm, fresh, large }: Fleet["scene"]): FleetName => (state === "all idle" ? "idle" : fresh ? "fresh" : state === "no runners" ? "none" : large ? "large" : calm ? "calm" : "usual");
/** The page writes minutes, so it looks at the clock every few seconds. */
const STEP = 5 * SECOND;
export function useKnown() {
  const state = useLabChoice("Mission Control", "runnersState", "Runners", STATES) as State;
  const fleet = useFleet();
  const connection = useContext(ConnectionContext).now;
  const time = useNow(connection === "live" && state !== "loading");
  const now = LOADED + Math.floor((time - LOADED) / STEP) * STEP;
  const known = useMemo((): Known => {
    const made = schedule(nameOf(state, fleet.scene));
    const age = state === "GitHub refused" ? 20 * MINUTE : connection === "offline" ? 2 * MINUTE : 0;
    return { schedule: made, now, known: now - age, since: fleet.scene.fresh ? LOADED - HOUR : made.runs[0]!.at };
  }, [state, connection, now, fleet.scene]);
  return { state, known, fleet };
}
