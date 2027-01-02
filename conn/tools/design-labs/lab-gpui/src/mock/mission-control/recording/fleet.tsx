// What every page with rows shares: the state the fleet is shown in, the period, and the rows made of both. A choice
// made on one page holds on the next, so that a number is the same wherever it stands.
import { useMemo, useState } from "react";
import { useLabChoice, writeChoice, type LabChoice } from "../../labState";
import { Menu, PanelBarFilter } from "../shared";
import { PERIODS, type Period } from "./clock";
import { historyOf, type History, type Scene } from "./history";
import { unmeasured } from "./outlook";
import { NotLoaded } from "./Rows";
import { tracksOf, type Pointed, type Track } from "./tracks";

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

/** The rows and the list of a page point at each other. `keyOf` is what a line of the list is in the rows: itself, and
 *  also what it belongs to where a row names that, as a database's server. */
export function useLinks<Row>(keyOf: (row: Row) => string | Pointed | undefined) {
  const [named, setNamed] = useState<Pointed>([]);
  const [listed, setListed] = useState<Pointed>();
  const keysOf = (row: Row): Pointed | undefined => {
    const keys = keyOf(row);
    return typeof keys === "string" ? [keys] : keys;
  };
  return {
    /** All that is pointed at, wherever. */
    pointed: listed ?? named,
    rows: { ...(listed && { marked: listed }), onPoint: setNamed },
    list: {
      marked: (row: Row) => !!keysOf(row)?.some((key) => named.includes(key)),
      onPoint: (row: Row | undefined) => setListed(row && keysOf(row)),
    },
  };
}

/** What the state of the fleet does to a page's rows: none is there yet, or the one with this id did not load. */
export function useRowState({ state }: Fleet, id: string, what: string) {
  const [retried, setRetried] = useState(false);
  return {
    waiting: state === "loading",
    notes: state === "one part failed" && !retried ? { [id]: <NotLoaded what={what} retry={() => setRetried(true)} /> } : {},
  };
}

/** Whether the machines measure each instance by itself. Some only know their load as a whole. */
export const useEachMeasured = () => useLabChoice("Mission Control", "eachInstance", "Load of each instance", ["measured", "not measured"]) === "measured";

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
