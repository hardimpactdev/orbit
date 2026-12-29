// The lab's one menu, for "⋯", for a filter and for a choice of values.
import {
  useId,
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
  function move(event: KeyboardEvent) {
    const step = event.key === "ArrowDown" ? 1 : event.key === "ArrowUp" ? -1 : 0;
    if (!step) return;
    event.preventDefault();
    const items = [...menu.current!.querySelectorAll<HTMLElement>("input, button:enabled")];
    const at = items.indexOf(document.activeElement as HTMLElement);
    items[(at + step + items.length) % items.length]?.focus();
  }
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
        <div className="lab-menu-items">
          {shown.map((entry, index) =>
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
                  if (!entry.keepOpen) menu.current?.hidePopover();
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
          {!shown.length && <p>No matches</p>}
        </div>
      </div>
    </>
  );
}
