import {
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type ComponentProps,
  type HTMLAttributes,
  type InputHTMLAttributes,
  type KeyboardEvent,
  type ReactNode,
} from "react";

import { Icon, type Glyph } from "./Icon";

// The parts the lab's panels share (`tools/design-labs/lab-gpui/src/mock`: `PanelBar`, `Pill`,
// `Checkbox`, `TextBox`), under the lab's class names.

const classes = (...names: (string | undefined)[]) => names.filter(Boolean).join(" ");

/**
 * One row of controls, 4px from the edges and from each other. `line` divides it from what follows;
 * `underLine` is for a nested row right under another one's line, whose tabs need no space above.
 */
export function Bar({
  label,
  line,
  underLine,
  children,
  ...props
}: HTMLAttributes<HTMLDivElement> & { label: string; line?: boolean; underLine?: boolean }) {
  return (
    <div
      role="toolbar"
      aria-label={label}
      {...props}
      className="panel-bar"
      data-line={line || undefined}
      data-under-line={underLine || undefined}
    >
      {children}
    </div>
  );
}

/** Controls that belong together. `wide` takes the width that is left. */
export const BarGroup = ({
  wide,
  className,
  ...props
}: HTMLAttributes<HTMLSpanElement> & { wide?: boolean }) => (
  <span {...props} className={classes("panel-bar-group", className)} data-wide={wide || undefined} />
);

/** A short line in a group, between a selector and the text beside it. */
export const BarDivider = () => <i className="panel-bar-divider" aria-hidden="true" />;

/** Pushes what follows to the far end. */
export const BarSpacer = () => <i className="panel-bar-spacer" />;

/** With only an icon a button is square and `label` is its tooltip; with words they stand beside it. */
export function BarButton({
  icon,
  label,
  caret,
  children,
  className,
  ...props
}: ComponentProps<"button"> & { icon?: Glyph; label: string; caret?: boolean }) {
  return (
    <button
      type="button"
      aria-label={label}
      data-tip={children ? undefined : label}
      {...props}
      className={classes("panel-bar-button", className)}
      data-text={children ? true : undefined}
    >
      {icon && <Icon name={icon} />}
      {children}
      {caret && <Icon name="chevron-down" />}
    </button>
  );
}

/** The main action on `item`, submitting `form`. `running` is what it says while it waits. */
export const Play = ({
  label,
  item,
  running,
  disabled,
  form,
}: {
  label: string;
  /** What it runs, as the list shows it: for screen readers, which do not have the list in view. */
  item: string;
  running?: string | false;
  disabled?: boolean;
  form: string;
}) => (
  <BarButton
    type="submit"
    form={form}
    icon={running ? "spinner" : "play"}
    label={(running || label) + " " + item}
    data-tip={running || label + " (⌘↵)"}
    data-primary
    aria-busy={!!running || undefined}
    disabled={!!running || disabled}
  />
);

/** What a pill is about: a state, or the kind of a value, in the colour that kind has in JSON. */
export type Tone =
  | "neutral"
  | "success"
  | "warning"
  | "error"
  | "string"
  | "number"
  | "choice"
  | "object";

/** A word that stands behind a name: a state, a hint, a type. */
export const Pill = ({
  tone = "neutral",
  tip,
  children,
}: {
  tone?: Tone;
  tip?: string;
  children: ReactNode;
}) => (
  <span className="tone-pill" data-tone={tone} data-tip={tip}>
    {children}
  </span>
);

/** A real checkbox, drawn as a 14px box. */
export const Checkbox = (props: Omit<InputHTMLAttributes<HTMLInputElement>, "type">) => (
  <span className="mcp-checkbox">
    <input type="checkbox" {...props} />
    <Icon name="check" />
  </span>
);

/**
 * One tooltip for every `[data-tip]` element inside `root`, as the lab's desktop tooltip: shown
 * under its anchor on hover or keyboard focus and hidden on press, typing, scroll or resize.
 */
export function Tooltip() {
  const ref = useRef<HTMLDivElement>(null);
  useEffect(() => {
    const tip = ref.current;
    const root = tip?.parentElement;
    if (!tip || !root) return;
    const anchorOf = (target: EventTarget | null) =>
      target instanceof Element ? target.closest<HTMLElement>("[data-tip]") : null;
    const hide = () => {
      tip.hidden = true;
    };
    function show(event: Event) {
      const anchor = anchorOf(event.target);
      if (!tip || !anchor?.dataset.tip || anchor.getAttribute("aria-expanded") === "true") return;
      // A menu gives the focus back to its button, also after a press
      if (event.type === "focusin" && !(event.target as Element).matches(":focus-visible")) return;
      tip.textContent = anchor.dataset.tip;
      tip.hidden = false;
      const rect = anchor.getBoundingClientRect();
      const box = tip.getBoundingClientRect();
      const left = rect.left + (rect.width - box.width) / 2;
      tip.style.left = Math.max(4, Math.min(left, window.innerWidth - box.width - 4)) + "px";
      tip.style.top =
        (rect.bottom + box.height + 8 <= window.innerHeight
          ? rect.bottom + 4
          : Math.max(4, rect.top - box.height - 4)) + "px";
    }
    function leave(event: PointerEvent | FocusEvent) {
      if (anchorOf(event.target) !== anchorOf(event.relatedTarget)) hide();
    }
    root.addEventListener("pointerover", show);
    root.addEventListener("pointerout", leave);
    root.addEventListener("focusin", show);
    root.addEventListener("focusout", leave);
    root.addEventListener("pointerdown", hide);
    root.addEventListener("keydown", hide);
    window.addEventListener("scroll", hide, true);
    window.addEventListener("resize", hide);
    return () => {
      root.removeEventListener("pointerover", show);
      root.removeEventListener("pointerout", leave);
      root.removeEventListener("focusin", show);
      root.removeEventListener("focusout", leave);
      root.removeEventListener("pointerdown", hide);
      root.removeEventListener("keydown", hide);
      window.removeEventListener("scroll", hide, true);
      window.removeEventListener("resize", hide);
    };
  }, []);
  return <div className="mcp-tooltip" ref={ref} role="tooltip" hidden />;
}

/** Arrow keys, Home and End between the buttons of a row or a list. */
export function navigate(e: KeyboardEvent, selector: string, horizontal: boolean) {
  const keys = horizontal ? ["ArrowLeft", "ArrowRight"] : ["ArrowUp", "ArrowDown"];
  if (![...keys, "Home", "End"].includes(e.key)) return;
  const items = Array.from(e.currentTarget.querySelectorAll<HTMLButtonElement>(selector));
  const index = items.indexOf(document.activeElement as HTMLButtonElement);
  if (index < 0) return;
  e.preventDefault();
  const next =
    e.key === "Home"
      ? 0
      : e.key === "End"
        ? items.length - 1
        : (index + (e.key === keys[0] ? -1 : 1) + items.length) % items.length;
  items[next].focus();
  if (horizontal) items[next].click();
}

/** Underlined tabs, on the line of the `Bar` they stand in. */
export function Tabs<T extends string>({
  label,
  items,
  active,
  onSelect,
}: {
  label: string;
  /** `error` puts a red pill with that word behind the tab's own. */
  items: readonly { id: T; count?: number; error?: string }[];
  active: T;
  onSelect: (tab: T) => void;
}) {
  const strip = useRef<HTMLDivElement>(null);
  // Without room for all of them the tabs scroll; the chosen one is always in full view
  useLayoutEffect(() => {
    const row = strip.current!.getBoundingClientRect();
    const tab = strip.current!.querySelector('[aria-selected="true"]')!.getBoundingClientRect();
    strip.current!.scrollLeft +=
      Math.min(0, tab.left - row.left) + Math.max(0, tab.right - row.right);
  }, [active]);
  return (
    <div
      ref={strip}
      className="panel-bar-tabs"
      role="tablist"
      aria-label={label}
      onKeyDown={(e) => navigate(e, "button", true)}
    >
      {items.map(({ id, count, error }) => (
        <button
          type="button"
          role="tab"
          key={id}
          className="panel-bar-button"
          aria-label={error ? id + ", " + error.toLowerCase() : undefined}
          aria-selected={id === active}
          tabIndex={id === active ? 0 : -1}
          onClick={() => onSelect(id)}
        >
          {id}
          {count !== undefined && <small>{count}</small>}
          {error && <Pill tone="error">{error}</Pill>}
        </button>
      ))}
    </div>
  );
}

export function Empty({ children }: { children: ReactNode }) {
  return (
    <div className="mcp-empty" role="status">
      {children}
    </div>
  );
}

/** What is wrong, or with `quiet` what is only good to know. */
export const Notice = ({ quiet, children }: { quiet?: boolean; children: ReactNode }) => (
  <p className="mcp-notice" role={quiet ? "status" : "alert"} data-quiet={quiet || undefined}>
    {children}
  </p>
);

export function Rail({
  kind,
  items,
  selected,
  select,
  error,
  loading,
  templates,
}: {
  kind: string;
  items: readonly { id: string; label: string; detail?: string }[];
  selected?: string | null;
  select: (id: string) => void;
  error?: string;
  loading?: boolean;
  templates?: string;
}) {
  const [filter, setFilter] = useState("");
  const needle = filter.trim().toLowerCase();
  const matches = (i: (typeof items)[number]) =>
    (i.label + " " + (i.detail ?? "")).toLowerCase().includes(needle);
  const found = items.filter(matches);
  // What is open beside the list stays in it, at its top, so that what play runs is always seen
  const kept = items.filter((i) => i.id === selected && !matches(i));
  const list = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    if (needle) list.current!.scrollTop = 0;
  }, [needle]);
  const label = "Filter " + kind.toLowerCase();
  return (
    <aside className="mcp-items">
      <Bar role="search" label={label}>
        <label className="panel-bar-field">
          <Icon name="search" />
          <input
            type="search"
            aria-label={label}
            placeholder={kind}
            spellCheck={false}
            value={filter}
            onChange={(e) => setFilter(e.target.value)}
            onKeyDown={(e) => {
              if (e.key !== "Escape") return;
              setFilter("");
              e.currentTarget.blur();
            }}
          />
        </label>
      </Bar>
      <div
        ref={list}
        className="mcp-items-list"
        role="group"
        aria-label={kind}
        onKeyDown={(e) => navigate(e, "button", false)}
      >
        {error && (
          <p className="mcp-items-error" role="alert">
            <Icon name="error-circle" />
            <span>{error}</span>
          </p>
        )}
        {[...kept, ...found].map((i) => (
          <div key={i.id}>
            {!needle && i.id === templates && <small>Templates</small>}
            <button type="button" aria-pressed={i.id === selected} onClick={() => select(i.id)}>
              <span>{i.label}</span>
            </button>
          </div>
        ))}
        {!found.length && (
          <p>{loading ? "Loading…" : needle ? "No matches" : "No " + kind.toLowerCase()}</p>
        )}
      </div>
    </aside>
  );
}
