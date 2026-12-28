// The one way Mission Control draws a state: a state goes in, and this file alone decides its glyph,
// colour, size and motion.
import { Glyph } from "./Glyph";
import "./StateIcon.css";

const STATES = {
  passed: { icon: "check-circle", tone: "good" },
  /** Something works on it right now. The only blue state, and the only one that turns. */
  running: { icon: "circle-dashed-dot", tone: "busy" },
  waiting: { icon: "circle", tone: "quiet" },
  /** It waits for something else than its turn: for checks, for the merge. */
  paused: { icon: "clock", tone: "quiet" },
  /** Paused, and its instance sleeps. */
  asleep: { icon: "theme-dark", tone: "quiet" },
  failed: { icon: "error-circle", tone: "bad" },
  attention: { icon: "error-circle", tone: "warning" },
  question: { icon: "help", tone: "warning" },
  skipped: { icon: "remove", tone: "quiet" },
  open: { icon: "pull-request", tone: "good" },
  draft: { icon: "pull-request-draft", tone: "quiet" },
  /** Open, and it waits in line for its merge. */
  queued: { icon: "merge-queue", tone: "warning" },
  merged: { icon: "merge", tone: "merged" },
  closed: { icon: "pull-request-closed", tone: "bad" },
} as const satisfies Record<string, { icon: string; tone: string }>;
export type StateName = keyof typeof STATES;
export type StateTone = (typeof STATES)[StateName]["tone"];
/** The colour of the words beside a state's icon (`data-state-tone`). */
export const toneOf = (state: StateName): StateTone => STATES[state].tone;

/** Every turning icon counts from the page's start, so all of them point the same way. */
function inStep(icon: HTMLElement | null) {
  for (const turn of icon?.getAnimations({ subtree: true }) ?? []) turn.startTime = 0;
}

/** `small` is for badges and 12px lines: a 9px shape instead of 12px, for every state alike. */
export function StateIcon({ state, small = false, label }: { state: StateName; small?: boolean; label?: string }) {
  const { icon, tone } = STATES[state];
  return (
    <span
      className="state-icon"
      data-state-tone={tone}
      data-turns={state === "running" || undefined}
      ref={inStep}
      onAnimationStart={(event) => inStep(event.currentTarget)}
      {...(label ? { role: "img", "aria-label": label, "data-tip": label } : {})}
    >
      <Glyph name={icon} small={small} />
    </span>
  );
}

/** A state on the corner of a project's mark, cut out of it in the colour behind (`--badge-behind`). */
export function StateBadge({ state, label, tip }: { state: StateName; label?: string; tip?: string }) {
  return (
    <span className="state-badge">
      <span data-tip={tip} {...(label ? { role: "img", "aria-label": label } : {})}>
        <StateIcon state={state} small />
      </span>
    </span>
  );
}
