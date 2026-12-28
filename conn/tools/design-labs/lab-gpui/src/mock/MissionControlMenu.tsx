// The one menu of Mission Control's detail pages: "⋯", the merge method, labels and reviewers.
import { useId, useRef, useState, type CSSProperties, type KeyboardEvent, type ReactNode } from "react";
import { Icon } from "./Icon";
import { PillButton, type PillLook } from "./PillButton";
import "./MissionControlMenu.css";

export type MenuEntry =
  | "separator"
  | {
      readonly label: string;
      /** Quiet words at the row's end. */
      readonly hint?: string;
      readonly danger?: boolean;
      /** Set on a choice; the menu stays open for several. */
      readonly checked?: boolean;
      readonly keepOpen?: boolean;
      readonly run?: () => void;
    };

/** A button with a menu under it. `popover` closes it on Escape and on a press outside. */
export function Menu({
  label,
  entries,
  align = "end",
  open: startOpen = false,
  onClose,
  look = { variant: "ghost", round: true },
  disabled = false,
  children = <Icon name="more-horizontal" />,
}: {
  label: string;
  entries: readonly MenuEntry[];
  align?: "start" | "end";
  /** Opens with the page, for a row that a menu entry just added. */
  open?: boolean;
  onClose?: () => void;
  look?: PillLook;
  disabled?: boolean;
  children?: ReactNode;
}) {
  const id = useId();
  const anchor = `--mc-menu-${id.replace(/[^\w-]/g, "")}`;
  const menu = useRef<HTMLDivElement>(null);
  const [open, setOpen] = useState(false);
  function move(event: KeyboardEvent) {
    const step = event.key === "ArrowDown" ? 1 : event.key === "ArrowUp" ? -1 : 0;
    if (!step) return;
    event.preventDefault();
    const items = [...menu.current!.querySelectorAll("button")];
    const at = items.indexOf(document.activeElement as HTMLButtonElement);
    items[(at + step + items.length) % items.length]?.focus();
  }
  return (
    <>
      <PillButton
        {...look}
        aria-label={label}
        aria-haspopup="menu"
        aria-expanded={open}
        aria-disabled={disabled || undefined}
        data-tip={open ? undefined : label}
        popoverTarget={disabled ? undefined : id}
        style={{ anchorName: anchor } as CSSProperties}
      >
        {children}
      </PillButton>
      <div
        id={id}
        ref={(element) => {
          menu.current = element;
          if (element && startOpen && !element.matches(":popover-open")) element.showPopover();
        }}
        popover="auto"
        role="menu"
        aria-label={label}
        className="mc-menu"
        data-align={align}
        style={{ positionAnchor: anchor } as CSSProperties}
        onKeyDown={move}
        onToggle={(event) => {
          const shown = event.newState === "open";
          setOpen(shown);
          if (shown) menu.current?.querySelector("button")?.focus({ preventScroll: true });
          else onClose?.();
        }}
      >
        {entries.map((entry, index) =>
          entry === "separator" ? (
            <hr key={`separator-${index}`} />
          ) : (
            <button
              key={entry.label}
              type="button"
              role={entry.checked === undefined ? "menuitem" : "menuitemcheckbox"}
              aria-checked={entry.checked}
              data-danger={entry.danger || undefined}
              onClick={() => {
                if (!entry.keepOpen) menu.current?.hidePopover();
                entry.run?.();
              }}
            >
              <span>{entry.label}</span>
              {entry.hint && <small>{entry.hint}</small>}
              {entry.checked && <Icon name="check" />}
            </button>
          ),
        )}
      </div>
    </>
  );
}
