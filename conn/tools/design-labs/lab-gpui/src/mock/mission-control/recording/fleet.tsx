// What every page with rows shares: the state the fleet is shown in, the period, and the rows made of both. A choice
// made on one page holds on the next, so that a number is the same wherever it stands.
import { useMemo } from "react";
import { useLabChoice, writeChoice, type LabChoice } from "../../labState";
import { Menu, PanelBarFilter } from "../shared";
import { PERIODS, type Period } from "./clock";
import { historyOf, type History, type Scene } from "./history";
import { unmeasured } from "./outlook";
import { tracksOf, type Track } from "./tracks";

const STATES = ["ready", "one warning", "all clear", "all safe", "gap", "new", "15 machines", "real amounts", "lookup failed", "one part failed", "loading", "error"] as const;
export type FleetState = (typeof STATES)[number];
const SCENES: Partial<Record<FleetState, Scene>> = {
  "one warning": { calm: true },
  "all clear": { calm: true },
  "all safe": { calm: true, safe: true },
  gap: { gap: true },
  new: { fresh: true, calm: true },
  "15 machines": { large: true },
  "real amounts": { large: true, real: true },
  "lookup failed": { calm: true, stale: true },
};
const NO_SCENE: Scene = {};

const PERIOD: LabChoice = {
  kind: "choice",
  section: "Mission Control",
  key: "dashboardPeriod",
  label: "Period",
  options: Object.keys(PERIODS),
  fallback: "7d",
};

export interface Fleet {
  readonly state: FleetState;
  readonly scene: Scene;
  readonly period: Period;
  readonly history: History;
  readonly tracks: readonly Track[];
}
export function useFleet(): Fleet {
  const state = useLabChoice("Mission Control", "dashboardState", "Fleet", STATES) as FleetState;
  const period = usePeriod();
  const scene = SCENES[state] ?? NO_SCENE;
  const history = useMemo(() => historyOf(period, scene), [period, scene]);
  const tracks = useMemo(() => tracksOf(history, scene.fresh ? [] : unmeasured(!!scene.calm)), [history, scene]);
  return { state, scene, period, history, tracks };
}
function usePeriod() {
  const chosen = useLabChoice(PERIOD.section, PERIOD.key, PERIOD.label, PERIOD.options, PERIOD.fallback);
  return (Object.hasOwn(PERIODS, chosen) ? chosen : PERIOD.fallback) as Period;
}

/** The period of all rows, at the end of the page's bar. */
export function PeriodFilter() {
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
