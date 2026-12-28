// What Mission Control's pages share in their property lists.
import { createContext, useContext, type CSSProperties } from "react";
import { Icon } from "./Icon";
import type { PullRequestState } from "./pullRequestFixture";
import "./MissionControlProperties.css";

export const PROPERTY_ICONS = ["balanced", "original", "none"] as const;
export type PropertyIcons = (typeof PROPERTY_ICONS)[number];
/** The State inspector's switch: one optical size, each glyph as it was, or labels alone. */
export const PropertyIconsContext = createContext<PropertyIcons>("balanced");

/** Glyphs that fill their 16px box up to 14px. At 14px their longest side is 12px, as the others'
 *  is at 16px. A glyph that is drawn wrong is fixed in the icon library, not here. */
const drawnAt: Readonly<Record<string, number>> = { agent: 14, clock: 14, help: 14, lock: 14, users: 14 };

/** A property's icon in its 16px slot, centred on the lowercase letters of the label beside it. */
export function PropertyIcon({ name, original }: { name: string; original?: { name?: string; size?: number } }) {
  const icons = useContext(PropertyIconsContext);
  if (icons === "none") return null;
  const balanced = icons === "balanced";
  const size = balanced ? (drawnAt[name] ?? 16) : (original?.size ?? 16);
  return (
    <span className="mc-property-icon" style={{ "--size": `${size}px` } as CSSProperties}>
      <Icon name={balanced ? name : (original?.name ?? name)} />
    </span>
  );
}

const stateLabels: Record<PullRequestState, string> = {
  open: "Open",
  draft: "Draft",
  merged: "Merged",
  closed: "Closed",
};

/** A pull request's state: near-black text on the solid state colour. */
export function StatePill({ state }: { state: PullRequestState }) {
  return (
    <span className="mc-state-pill" data-state={state}>
      {stateLabels[state]}
    </span>
  );
}
