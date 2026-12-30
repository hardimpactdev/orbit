// One rule for a state's colour in all of Mission Control. A page knows what a thing's state is; this says how it
// looks. Grey for what is as it should be, or off on purpose. Blue, with its turning icon, for what is being worked
// on. Amber for what differs or needs a look and still works. Red for what is broken, or down while it should run.
import type { StateName } from "../../StateIcon";

export type Health = "normal" | "busy" | "look" | "broken";

const ICONS: Readonly<Record<Health, StateName | undefined>> = {
  normal: undefined,
  busy: "running",
  look: "attention",
  broken: "failed",
};

/** The words that mean the same wherever they stand. */
const WORDS: Readonly<Record<string, Health>> = {
  busy: "busy",
  creating: "busy",
  "in progress": "busy",
  pending: "busy",
  removing: "busy",
  starting: "busy",
  updating: "busy",
  drift: "look",
  drifted: "look",
  missing: "look",
  "no report": "look",
  "not observed": "look",
  unverifiable: "look",
  unverified: "look",
  error: "broken",
  failed: "broken",
  failure: "broken",
  interrupted: "broken",
  offline: "broken",
};

export const healthState = (health: Health) => ICONS[health];
/** A source's word as an icon. What "Stopped", "Inactive", "Disabled" or "Running" mean depends on what should
 *  be: the page decides that, and says it with `healthState`. */
export const stateOf = (word: string) => ICONS[WORDS[word.toLowerCase()] ?? "normal"];
