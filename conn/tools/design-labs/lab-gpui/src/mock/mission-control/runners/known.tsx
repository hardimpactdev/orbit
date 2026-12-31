// What the page knows and when that was: the states of the lab, the clock that runs, and the hours that are shown.
import { useContext, useMemo } from "react";
import { ConnectionContext } from "../../MissionControlConnection";
import { writeChoice, type LabChoice } from "../../labState";
import { useNow } from "../processes/workload";
import { Menu, PanelBarFilter, useLabChoice } from "../shared";
import { PERIODS, type Known, type Period } from "./reading";
import { LOADED, MINUTE, SECOND } from "./fixture";
import { MOMENTS, schedule } from "./schedule";

const STATES = ["ready", "all well", "all idle", "GitHub refused", "200 jobs", "many runners", "no runners", "nothing yet", "no access", "loading", "error"] as const;
export type State = (typeof STATES)[number];

const PERIOD: LabChoice = { kind: "choice", section: "Mission Control", key: "runnersPeriod", label: "Runners’ hours", options: Object.keys(PERIODS), fallback: "6h" };
const usePeriod = () => {
  const chosen = useLabChoice(PERIOD.section, PERIOD.key, PERIOD.label, PERIOD.options, PERIOD.fallback);
  return (Object.hasOwn(PERIODS, chosen) ? chosen : PERIOD.fallback) as Period;
};
/** The hours of the timetable. It draws single jobs, so it has fewer than the rows of the other pages. */
export function PeriodChoice() {
  const period = usePeriod();
  return (
    <Menu label="Period" entries={Object.entries(PERIODS).map(([key, { label }]) => ({ label, checked: key === period, run: () => writeChoice(PERIOD, key) }))}>
      {(opener) => (
        <PanelBarFilter icon="clock" name="Period" label={`Period, ${PERIODS[period].label}`} {...opener}>
          <span>{PERIODS[period].label}</span>
        </PanelBarFilter>
      )}
    </Menu>
  );
}

/** A bar grows by a pixel in minutes, so the page looks at the clock every few seconds. */
const STEP = 5 * SECOND;
export function useKnown() {
  const state = useLabChoice("Mission Control", "runnersState", "Runners", STATES) as State;
  const period = usePeriod();
  const connection = useContext(ConnectionContext).now;
  const time = useNow(connection === "live" && state !== "loading");
  const ran = Math.floor((time - LOADED) / STEP) * STEP;
  const known = useMemo((): Known => {
    const made = schedule(state === "many runners" ? "large" : state === "no runners" ? "none" : "usual");
    const now = (state === "all idle" ? MOMENTS.night : state === "all well" ? MOMENTS.morning : LOADED) + ran;
    const age = state === "GitHub refused" ? 20 * MINUTE : connection === "offline" ? 2 * MINUTE : 0;
    const read = now - age;
    const jobs = made.jobs.filter(({ created }) => created <= read);
    return {
      schedule: made,
      now,
      known: read,
      since: state === "200 jobs" ? jobs.at(-200)!.created : made.jobs[0]!.created,
    };
  }, [state, connection, ran]);
  return { state, known, period };
}
