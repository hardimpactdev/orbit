// What Mission Control's detail pages share: their icons, their states and their property list.
import {
  createContext,
  useContext,
  useLayoutEffect,
  useRef,
  useState,
  type CSSProperties,
  type ReactNode,
} from "react";
import { Icon } from "./Icon";
import type { PullRequestState } from "./pullRequestFixture";
import { formatCount } from "./tasksFixture";
import "./MissionControlProperties.css";

export const PROPERTY_ICONS = ["balanced", "original", "none"] as const;
export type PropertyIcons = (typeof PROPERTY_ICONS)[number];
/** The State inspector's switch: one optical size, each glyph as it was, or labels alone. */
export const PropertyIconsContext = createContext<PropertyIcons>("balanced");

/** Glyphs that fill their 16px box up to 14px. At 14px their longest side is 12px, as the others'
 *  is at 16px. A glyph that is drawn wrong is fixed in the icon library, not here. */
const drawnAt: Readonly<Record<string, number>> = {
  agent: 14,
  "check-circle": 14,
  clock: 14,
  "comment-text": 14,
  commit: 14,
  "error-circle": 14,
  help: 14,
  lock: 14,
  thread: 14,
  users: 14,
};

/** An icon in the 16px slot all of the pages' icons share, drawn at its optical size. */
export function SlotIcon({ name, size = drawnAt[name] ?? 16, className }: { name: string; size?: number; className?: string }) {
  return (
    <span
      className={className ? `mc-slot-icon ${className}` : "mc-slot-icon"}
      style={{ "--size": `${size}px` } as CSSProperties}
    >
      <Icon name={name} />
    </span>
  );
}

/** A property's icon, centred on the lowercase letters of the label beside it. */
export function PropertyIcon({ name, original }: { name: string; original?: string }) {
  const icons = useContext(PropertyIconsContext);
  if (icons === "none") return null;
  return icons === "balanced" ? (
    <SlotIcon name={name} className="mc-property-icon" />
  ) : (
    <SlotIcon name={original ?? name} size={16} className="mc-property-icon" />
  );
}

/** Every state the pages show, with its one icon and colour: in the properties, the delivery line and
 *  the tabs. Add a state here, never an icon where it is used. */
const STATES = {
  passed: { icon: "check-circle", tone: "good" },
  running: { icon: "circle-dashed-dot", tone: "busy" },
  /** An agent at work: running, and it turns. */
  working: { icon: "circle-dashed-dot", tone: "busy", turns: true },
  waiting: { icon: "circle", tone: "quiet" },
  /** It waits for something else than its turn: for checks, for the merge. */
  paused: { icon: "clock", tone: "quiet" },
  failed: { icon: "error-circle", tone: "bad" },
  attention: { icon: "error-circle", tone: "warning" },
  question: { icon: "help", tone: "warning" },
  skipped: { icon: "remove", tone: "quiet" },
  open: { icon: "pull-request", tone: "good" },
  draft: { icon: "pull-request-draft", tone: "quiet" },
  merged: { icon: "merge", tone: "merged" },
  closed: { icon: "pull-request-closed", tone: "bad" },
} as const satisfies Record<string, { icon: string; tone: string; turns?: true }>;
export type StateName = keyof typeof STATES;
export type Tone = (typeof STATES)[StateName]["tone"];
export const toneOf = (state: StateName): Tone => STATES[state].tone;

/** A state's icon in its colour. `tick` draws passed as a bare tick, for a line of many. */
export function StateIcon({ state, tick = false, label }: { state: StateName; tick?: boolean; label?: string }) {
  const { icon, tone, ...rest } = STATES[state];
  return (
    <span
      className="mc-state-icon"
      data-tone={tone}
      data-turns={"turns" in rest || undefined}
      {...(label ? { role: "img", "aria-label": label, "data-tip": label } : {})}
    >
      <SlotIcon name={tick && state === "passed" ? "check" : icon} />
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

/** The pages' one property list: an icon, a muted label and a value, each property on one line. */
export function PropertyList({ children }: { children: ReactNode }) {
  return <dl className="mc-properties">{children}</dl>;
}
/** A property. Leave it out when there is no value to show. */
export function Property({
  icon,
  original,
  label,
  children,
}: {
  icon: string;
  original?: string;
  label: string;
  children: ReactNode;
}) {
  return (
    <div>
      <dt>
        <PropertyIcon name={icon} {...(original ? { original } : {})} />
        {label}
      </dt>
      <dd>{children}</dd>
    </div>
  );
}

/** A value that leads somewhere: a page, or a tab of this one. */
export function PropertyLink({
  onClick,
  tip,
  children,
}: {
  onClick: () => void;
  tip?: string | undefined;
  children: ReactNode;
}) {
  return (
    <button type="button" className="mc-property-link" data-tip={tip} onClick={onClick}>
      {children}
    </button>
  );
}

/** Lines added and removed, short; the tooltip has the exact numbers. */
export function LineDiff({ added, removed }: { added: number; removed: number }) {
  const exact = `${added.toLocaleString("en-US")} lines added, ${removed.toLocaleString("en-US")} removed`;
  return (
    <span className="mc-line-diff" data-tip={exact} aria-label={exact}>
      <span data-kind="added">+{formatCount(added)}</span> <span data-kind="removed">−{formatCount(removed)}</span>
    </span>
  );
}

/** Pills on one line: as many as fit, then how many more there are. */
export function FittingPills({ names }: { names: readonly string[] }) {
  const line = useRef<HTMLSpanElement>(null);
  const [shown, setShown] = useState(names.length);
  // Counts the pills that fit, again at every new width
  useLayoutEffect(() => {
    const element = line.current;
    const row = element?.parentElement;
    if (!element || !row) return;
    const gap = 4;
    const fit = () => {
      const beside = [...row.children].reduce(
        (sum, child) => (child === element ? sum : sum + (child as HTMLElement).offsetWidth + 6),
        0,
      );
      const room = row.clientWidth - beside;
      const widths = [...element.querySelectorAll<HTMLElement>("[data-pill]")].map((pill) => pill.offsetWidth + gap);
      const upTo = (count: number) => widths.slice(0, count).reduce((sum, width) => sum + width, -gap);
      if (upTo(widths.length) <= room) return setShown(widths.length);
      // 36px hold the gap and the "+12" after the last pill.
      let count = widths.length - 1;
      while (count > 1 && upTo(count) > room - 36) count--;
      setShown(count);
    };
    fit();
    const observer = new ResizeObserver(fit);
    observer.observe(row);
    return () => observer.disconnect();
  }, [names]);
  const hidden = names.slice(shown);
  return (
    <span className="mc-pills" ref={line}>
      {names.map((name, index) => (
        <span key={name} data-pill="" className="mc-pill" data-hidden={index >= shown || undefined}>
          {name}
        </span>
      ))}
      {hidden.length > 0 && (
        <span className="mc-pills-more" data-tip={hidden.join(", ")} aria-label={`and ${hidden.join(", ")}`}>
          +{hidden.length}
        </span>
      )}
    </span>
  );
}
