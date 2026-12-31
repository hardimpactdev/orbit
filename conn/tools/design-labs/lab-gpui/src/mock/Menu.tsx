// The lab's one menu, for "⋯", for a filter and for a choice of values.
import {
  useEffect,
  useId,
  useLayoutEffect,
  useRef,
  useState,
  type ButtonHTMLAttributes,
  type CSSProperties,
  type KeyboardEvent,
  type ReactNode,
} from "react";
import { IconButton } from "./Button";
import { SearchField } from "./Field";
import { Icon } from "./Icon";
import "./Menu.css";

export type MenuEntry =
  | "separator"
  | { readonly heading: string }
  | {
      readonly label: string;
      readonly icon?: string;
      /** Quiet words at the row's end. */
      readonly hint?: string;
      readonly danger?: boolean;
      /** Set on a choice. */
      readonly checked?: boolean;
      readonly disabled?: boolean;
      /** The menu stays open, for more than one choice. */
      readonly keepOpen?: boolean;
      readonly run?: () => void;
    };
/** What makes a button open the menu. */
export type Opener = Pick<
  ButtonHTMLAttributes<HTMLButtonElement>,
  "aria-haspopup" | "aria-expanded" | "popoverTarget" | "style"
>;

/** The arrow keys, in an open menu. */
function move(event: KeyboardEvent<HTMLElement>) {
  const step = event.key === "ArrowDown" ? 1 : event.key === "ArrowUp" ? -1 : 0;
  if (!step) return;
  event.preventDefault();
  const items = [...event.currentTarget.querySelectorAll<HTMLElement>("input, button:enabled")];
  const at = items.indexOf(document.activeElement as HTMLElement);
  items[(at + step + items.length) % items.length]?.focus();
}

function MenuItems({ entries, onDone }: { entries: readonly MenuEntry[]; onDone: () => void }) {
  return (
    <div className="lab-menu-items">
      {entries.map((entry, index) =>
        entry === "separator" ? (
          <hr key={`separator-${index}`} />
        ) : "heading" in entry ? (
          <h4 key={entry.heading}>{entry.heading}</h4>
        ) : (
          <button
            key={`${entry.label}\u0000${index}`}
            type="button"
            role={entry.checked === undefined ? "menuitem" : "menuitemcheckbox"}
            aria-checked={entry.checked}
            data-danger={entry.danger || undefined}
            disabled={entry.disabled}
            onClick={() => {
              if (!entry.keepOpen) onDone();
              entry.run?.();
            }}
          >
            {entry.icon && <Icon name={entry.icon} />}
            <span>{entry.label}</span>
            {entry.checked && <Icon name="check" />}
            {entry.hint && <small>{entry.hint}</small>}
          </button>
        ),
      )}
      {!entries.length && <p>No matches</p>}
    </div>
  );
}

/** The same menu at the pointer, for a right click. A press outside, Escape or another window closes it. */
export function ContextMenu({
  label,
  entries,
  at,
  onClose,
}: {
  label: string;
  entries: readonly MenuEntry[];
  at: { readonly x: number; readonly y: number };
  onClose: () => void;
}) {
  const menu = useRef<HTMLDivElement>(null);
  const close = useRef(onClose);
  close.current = onClose;
  // In the top layer, and inside the window
  useLayoutEffect(() => {
    const element = menu.current!;
    if (!element.matches(":popover-open")) element.showPopover();
    element.style.left = Math.min(at.x, innerWidth - element.offsetWidth - 8) + "px";
    element.style.top = Math.min(at.y, innerHeight - element.offsetHeight - 8) + "px";
    element.focus({ preventScroll: true });
  }, [at.x, at.y]);
  // `popover="auto"` would close on the release of the very click that opened it, on macOS
  useEffect(() => {
    const onDown = (event: PointerEvent) => {
      if (!menu.current?.contains(event.target as Node)) close.current();
    };
    const onBlur = () => close.current();
    document.addEventListener("pointerdown", onDown, true);
    window.addEventListener("blur", onBlur);
    return () => {
      document.removeEventListener("pointerdown", onDown, true);
      window.removeEventListener("blur", onBlur);
    };
  }, []);
  return (
    <div
      ref={menu}
      popover="manual"
      role="menu"
      aria-label={label}
      className="lab-menu lab-context-menu"
      tabIndex={-1}
      onKeyDown={(event) => {
        if (event.key === "Escape") onClose();
        else move(event);
      }}
      onContextMenu={(event) => event.preventDefault()}
    >
      <MenuItems entries={entries} onDone={onClose} />
    </div>
  );
}

/** A button with a menu under it. `popover` closes it on Escape and on a press outside. */
export function Menu({
  label,
  entries,
  align = "end",
  find,
  open: startOpen = false,
  onClose,
  children = (opener) => <IconButton icon="more-horizontal" label={label} {...opener} />,
}: {
  label: string;
  entries: readonly MenuEntry[];
  align?: "start" | "end";
  /** Puts a search field on top, with this placeholder. */
  find?: string;
  /** Opens with the page, for a row that a menu entry just added. */
  open?: boolean;
  onClose?: () => void;
  children?: (opener: Opener) => ReactNode;
}) {
  const id = useId();
  const anchor = `--menu-${id.replace(/[^\w-]/g, "")}`;
  const menu = useRef<HTMLDivElement>(null);
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const search = query.trim().toLowerCase();
  const shown = search
    ? entries.filter((entry) => typeof entry === "object" && "label" in entry && entry.label.toLowerCase().includes(search))
    : entries;
  return (
    <>
      {children({
        "aria-haspopup": "menu",
        "aria-expanded": open,
        popoverTarget: id,
        style: { anchorName: anchor } as CSSProperties,
      })}
      <div
        id={id}
        ref={(element) => {
          menu.current = element;
          if (element && startOpen && !element.matches(":popover-open")) element.showPopover();
        }}
        popover="auto"
        role="menu"
        aria-label={label}
        className="lab-menu"
        data-align={align}
        style={{ positionAnchor: anchor } as CSSProperties}
        onKeyDown={move}
        onToggle={(event) => {
          const isOpen = event.newState === "open";
          setOpen(isOpen);
          if (isOpen) menu.current?.querySelector<HTMLElement>("input, button")?.focus({ preventScroll: true });
          else {
            setQuery("");
            onClose?.();
          }
        }}
      >
        {find && <SearchField label={find} value={query} onChange={setQuery} />}
        <MenuItems entries={shown} onDone={() => menu.current?.hidePopover()} />
      </div>
    </>
  );
}
