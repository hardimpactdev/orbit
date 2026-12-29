import {
  useId,
  useRef,
  useState,
  type ButtonHTMLAttributes,
  type CSSProperties,
  type KeyboardEvent,
  type ReactNode,
} from "react";

import { navigate } from "./Chrome";
import { Icon } from "./Icon";

export type MenuEntry =
  | "separator"
  | { readonly heading: string }
  | {
      readonly label: string;
      /** Quiet words at the row's end. */
      readonly hint?: string;
      /** Set on a choice. */
      readonly checked?: boolean;
      readonly disabled?: boolean;
      readonly run: () => void;
    };

/** What makes a button open the menu. */
export type Opener = Pick<
  ButtonHTMLAttributes<HTMLButtonElement>,
  "aria-haspopup" | "aria-expanded" | "popoverTarget" | "style"
>;

/** A letter goes to the next row that starts with it, as in the system's own menus. */
function findByLetter(e: KeyboardEvent<HTMLElement>) {
  if (e.key.length !== 1 || e.key === " " || e.metaKey || e.ctrlKey || e.altKey) return;
  const items = [...e.currentTarget.querySelectorAll<HTMLButtonElement>("button:not([disabled])")];
  const after = items.indexOf(document.activeElement as HTMLButtonElement) + 1;
  [...items.slice(after), ...items.slice(0, after)]
    .find((item) => item.textContent.toLowerCase().startsWith(e.key.toLowerCase()))
    ?.focus();
}

/** The lab's `Menu`: a button with a menu under it. The popover closes on Escape and on a press outside. */
export function Menu({
  label,
  entries,
  onOpen,
  children,
}: {
  label: string;
  entries: readonly MenuEntry[];
  onOpen?: () => void;
  children: (opener: Opener) => ReactNode;
}) {
  const id = useId();
  const anchor = "--menu-" + id.replace(/[^\w-]/g, "");
  const menu = useRef<HTMLDivElement>(null);
  const [open, setOpen] = useState(false);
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
        ref={menu}
        popover="auto"
        role="menu"
        aria-label={label}
        className="mcp-menu"
        style={{ positionAnchor: anchor } as CSSProperties}
        onKeyDown={(e) => {
          navigate(e, "button:not([disabled])", false);
          findByLetter(e);
        }}
        onToggle={(e) => {
          const opened = e.newState === "open";
          setOpen(opened);
          if (!opened) return;
          onOpen?.();
          const rows = e.currentTarget;
          (
            rows.querySelector<HTMLElement>('[aria-checked="true"]:not([disabled])') ??
            rows.querySelector<HTMLElement>("button:not([disabled])")
          )?.focus();
        }}
      >
        {entries.map((entry, index) =>
          entry === "separator" ? (
            <hr key={index} />
          ) : "heading" in entry ? (
            <small key={index}>{entry.heading}</small>
          ) : (
            <button
              key={index}
              type="button"
              role={entry.checked === undefined ? "menuitem" : "menuitemcheckbox"}
              aria-checked={entry.checked}
              disabled={entry.disabled}
              onClick={() => {
                menu.current?.hidePopover();
                entry.run();
              }}
            >
              <span>{entry.label}</span>
              {entry.checked && <Icon name="check" />}
              {entry.hint && <small>{entry.hint}</small>}
            </button>
          ),
        )}
      </div>
    </>
  );
}
