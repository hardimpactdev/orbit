// The bar at the top or bottom of a panel: every group of controls, selector and search in a rounded
// container of its own, tabs and the main action loose beside them. The same parts float over content.
import {
  useLayoutEffect,
  useRef,
  type ButtonHTMLAttributes,
  type ComponentProps,
  type HTMLAttributes,
  type InputHTMLAttributes,
  type ReactNode,
  type Ref,
} from "react";
import { Icon } from "./Icon";
import { Pill, type Tone } from "./Pill";
import "./PanelBar.css";

const classes = (...names: (string | false | undefined)[]) => names.filter(Boolean).join(" ");

/**
 * One row of controls, `--control-inset` from the edges and from each other. One part takes the width that
 * is left: a field, a selector, a `wide` group or a `PanelBarSpacer`. Under a top bar, what follows is one surface with
 * it. `line` draws a line to the content, under a top bar and over a bottom one: for a panel of several
 * parts, or where the content would run into the bar. `underLine` is for a nested bar, right under another one's
 * line: its underlined tabs have no extra space above them.
 */
export function PanelBar({
  edge = "top",
  line,
  underLine,
  label,
  className,
  children,
  ...props
}: HTMLAttributes<HTMLDivElement> & {
  edge?: "top" | "bottom";
  line?: boolean;
  underLine?: boolean;
  label: string;
  ref?: Ref<HTMLDivElement>;
}) {
  return (
    <div
      role="toolbar"
      aria-label={label}
      {...props}
      className={classes("panel-bar", className)}
      data-edge={edge}
      data-line={line || undefined}
      data-under-line={underLine || undefined}
    >
      <div className="panel-bar-box">{children}</div>
    </div>
  );
}

/** Controls that belong together. `wide` takes the width that is left: a choice and its field. */
export const PanelBarGroup = ({ className, wide, ...props }: HTMLAttributes<HTMLSpanElement> & { wide?: boolean }) => (
  <span {...props} className={classes("panel-bar-group", className)} data-wide={wide || undefined} />
);

/** A short line in a container, between a selector and the text it stands beside. */
export const PanelBarDivider = () => <i className="panel-bar-divider" aria-hidden="true" />;

/**
 * Tabs: loose in the bar, without a container, the chosen one filled. With `underline` it has a line under it
 * instead, on the bar's own `line`. The arrow keys move between them.
 */
export function PanelBarTabs<T extends string>({
  label,
  underline,
  tabs,
  active,
  onPick,
}: {
  label: string;
  underline?: boolean;
  /** `name` is what a tab shows where that is not its `id`, `tone` makes its count a pill in the colour of a
   *  state, and `label` says both in full where the count alone does not. */
  tabs: readonly { id: T; name?: string; count?: number | string | undefined; tone?: Tone | undefined; label?: string | undefined }[];
  active: T;
  onPick: (tab: T) => void;
}) {
  const strip = useRef<HTMLSpanElement>(null);
  // Too many for a narrow panel, the tabs scroll; the chosen one is always in full view
  useLayoutEffect(() => {
    const bounds = strip.current!.getBoundingClientRect();
    const tab = strip.current!.querySelector('[aria-selected="true"]')?.getBoundingClientRect();
    if (tab) strip.current!.scrollLeft += Math.min(0, tab.left - bounds.left) + Math.max(0, tab.right - bounds.right);
  }, [active]);
  return (
    <span
      ref={strip}
      className="panel-bar-tabs"
      data-underline={underline || undefined}
      role="tablist"
      aria-label={label}
      onKeyDown={(event) => {
        const step = event.key === "ArrowRight" ? 1 : event.key === "ArrowLeft" ? -1 : 0;
        if (!step) return;
        event.preventDefault();
        const at = tabs.findIndex((tab) => tab.id === active);
        const next = (at + step + tabs.length) % tabs.length;
        onPick(tabs[next]!.id);
        event.currentTarget.querySelectorAll("button")[next]?.focus();
      }}
    >
      {tabs.map(({ id, name = id, count, tone, label = count === undefined ? name : `${name} ${count}` }) => (
        <PanelBarButton
          key={id}
          role="tab"
          label={label}
          aria-selected={id === active}
          aria-pressed={id === active}
          tabIndex={id === active ? 0 : -1}
          onClick={() => onPick(id)}
        >
          {name}
          {count !== undefined && (tone ? <Pill tone={tone}>{count}</Pill> : <small>{count}</small>)}
        </PanelBarButton>
      ))}
    </span>
  );
}

/**
 * A container that floats over content and stays while it scrolls: at its top right, or `at="bottom"`. It
 * stands first in an element with the class `panel-bar-view`. For what changes content, a row of tabs or a bar
 * over it is the first place.
 */
export const PanelBarFloat = ({
  label,
  at = "top",
  children,
}: {
  label: string;
  at?: "top" | "bottom";
  children: ReactNode;
}) => (
  <PanelBar edge="bottom" label={label} className="panel-bar-float" data-at={at}>
    <PanelBarGroup>{children}</PanelBarGroup>
  </PanelBar>
);

/** Pushes what follows to the far end. */
export const PanelBarSpacer = () => <i className="panel-bar-spacer" />;

/** Plain text in the bar: a name, a status. It shortens before the controls do. */
export const PanelBarText = ({ className, ...props }: HTMLAttributes<HTMLSpanElement>) => (
  <span {...props} className={classes("panel-bar-text", className)} />
);

/** Quiet figures before the containers at the end of a row of tabs: a time, a size. It takes the width that is
 *  left; where there is no room, the last figure goes first. */
export const PanelBarFigures = ({ children }: { children: readonly string[] }) => (
  <PanelBarText className="panel-bar-figures">
    {children.map((figure, index) => (
      <span key={index}>{figure}</span>
    ))}
  </PanelBarText>
);

/**
 * A control: 24px in a container, 28px on the bar itself. With only an icon it is square and `label` is its
 * tooltip; with children it shows them beside the icon. A selector adds `caret` and `aria-expanded`, a
 * toggle `aria-pressed`.
 */
export function PanelBarButton({
  icon,
  label,
  caret,
  primary,
  children,
  className,
  ...props
}: ButtonHTMLAttributes<HTMLButtonElement> & {
  /** An icon's name, or a drawing the icon set does not have. */
  icon?: string | ReactNode;
  label: string;
  caret?: boolean;
  /** The bar's main action, a button of its own beside the containers. */
  primary?: boolean;
  ref?: Ref<HTMLButtonElement>;
}) {
  return (
    <button
      type="button"
      aria-label={label}
      data-tip={children ? undefined : label}
      {...props}
      className={classes("panel-bar-button", className)}
      data-text={children ? true : undefined}
      data-primary={primary || undefined}
    >
      {typeof icon === "string" ? <Icon name={icon} /> : icon}
      {children}
      {caret && <Icon name="chevron-down" />}
    </button>
  );
}

/**
 * A filter in the bar, that opens a menu: its icon, its words, a count if it has one, and a chevron. `used` tints
 * it: something is left out. Between two of them stands a `PanelBarDivider`. In a narrow bar the words give way,
 * and `name` is its tooltip while none of them is seen.
 */
export const PanelBarFilter = ({
  name,
  count,
  used = false,
  className,
  children,
  ...props
}: Omit<ComponentProps<typeof PanelBarButton>, "caret" | "primary"> & { name: string; count?: number; used?: boolean }) => (
  <PanelBarButton
    {...props}
    className={classes("panel-bar-filter", className)}
    caret
    data-on={used}
    onPointerEnter={({ currentTarget }) => {
      const words = [...currentTarget.querySelectorAll(":scope > span:not(.icon)")];
      if (words.some((word) => word.checkVisibility())) delete currentTarget.dataset.tip;
      else currentTarget.dataset.tip = name;
    }}
  >
    {children}
    {count !== undefined && <small>{count}</small>}
  </PanelBarButton>
);

/**
 * The main action of a panel that runs something: a filled square with a play icon. Its name and its shortcut
 * are in the tooltip. `running` is what it says while it waits, with a spinner in the same place.
 */
export function PanelBarPlay({
  label,
  tip = `${label} (⌘↵)`,
  running,
  disabled,
  ...props
}: ButtonHTMLAttributes<HTMLButtonElement> & { label: string; tip?: string; running?: string | false }) {
  return (
    <PanelBarButton
      {...props}
      primary
      icon={running ? "spinner" : "play"}
      label={running || label}
      data-tip={running || tip}
      aria-busy={!!running || undefined}
      disabled={!!running || disabled}
    />
  );
}

/**
 * A selector that takes the width that is left, as an address does: the icon, the name and a quiet `detail` at
 * the start, the chevron at the end. The detail shortens before the name. All of the container opens the menu,
 * its `children`, which it is the positioned parent of.
 */
export function PanelBarSelector({
  name,
  detail,
  className,
  children,
  ...props
}: ComponentProps<typeof PanelBarButton> & { name: string; detail?: string | undefined }) {
  return (
    <PanelBarGroup wide className={classes("panel-bar-selector", className)}>
      <PanelBarButton caret {...props}>
        <span className="panel-bar-selector-text">
          <span>{name}</span>
          {detail && <small>{detail}</small>}
        </span>
      </PanelBarButton>
      {children}
    </PanelBarGroup>
  );
}

/** A text field, in a container of its own or in the group it stands in. A click anywhere on it lands in the input. */
export function PanelBarField({
  icon,
  children,
  className,
  ...props
}: InputHTMLAttributes<HTMLInputElement> & { icon?: string; children?: ReactNode; ref?: Ref<HTMLInputElement> }) {
  return (
    <label className={classes("panel-bar-field", className)}>
      {icon && <Icon name={icon} />}
      <input spellCheck={false} {...props} />
      {children}
    </label>
  );
}

/** The search over a list, in a bar of its own or beside the list's buttons. Escape empties and leaves it;
 *  `clearable` adds an X that empties it and stays. */
export function PanelBarSearch({
  label,
  placeholder = label,
  value,
  onChange,
  disabled,
  clearable,
}: {
  label: string;
  placeholder?: string;
  value: string;
  onChange: (value: string) => void;
  disabled?: boolean;
  clearable?: boolean;
}) {
  return (
    <PanelBarField
      icon="search"
      aria-label={label}
      placeholder={placeholder}
      value={value}
      disabled={disabled}
      onChange={(event) => onChange(event.target.value)}
      onKeyDown={(event) => {
        if (event.key !== "Escape") return;
        onChange("");
        event.currentTarget.blur();
      }}
    >
      {clearable && value && (
        <PanelBarButton
          icon="close"
          label="Clear search"
          onClick={(event) => {
            event.currentTarget.parentElement!.querySelector("input")!.focus();
            onChange("");
          }}
        />
      )}
    </PanelBarField>
  );
}
