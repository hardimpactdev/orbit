import type { ReactNode } from "react";
import { Tooltip } from "./chrome";

/**
 * The linked-item row (lab `.pr-list-row`): borderless, 12px padding inside the list's 8px inset
 * so content starts on the 20px rail, a 16px radius concentric with the shell, and the hover wash
 * on hover, focus or while one of its controls is active. Under the title sit a one-line 13/18
 * metadata line and, when the item has any, a line of status pills. The whole row opens the item
 * through the title button's overlay; other controls sit above it.
 */
export function RowShell({
  id,
  active,
  openLabel,
  openTooltip,
  onOpen,
  lead,
  title,
  aside,
  meta,
  trailing,
  pills,
  below,
}: {
  id: string;
  active: boolean;
  openLabel: string;
  openTooltip: string;
  onOpen: () => void;
  lead: ReactNode;
  title: string;
  aside?: ReactNode;
  meta: ReactNode;
  trailing: ReactNode;
  pills?: ReactNode;
  below?: ReactNode;
}) {
  return (
    <div
      data-row-id={id}
      data-active={active || undefined}
      className="group/row relative grid grid-cols-[minmax(0,1fr)_auto] items-center gap-x-3 gap-y-1.5 rounded-2xl p-3 hover:bg-row-hover focus-within:bg-row-hover data-[active]:bg-row-hover"
    >
      <Tooltip text={openTooltip}>
        <button
          type="button"
          aria-label={openLabel}
          onClick={onOpen}
          className="flex min-w-0 cursor-pointer items-center gap-3 text-left after:absolute after:inset-0 after:rounded-2xl after:content-[''] focus-visible:outline-none focus-visible:after:outline-1 focus-visible:after:-outline-offset-1 focus-visible:after:outline-ring focus-visible:after:outline-solid"
        >
          {lead}
          <span className="min-w-0 truncate text-sm text-foreground">{title}</span>
        </button>
      </Tooltip>
      {aside ?? <span aria-hidden />}
      <div className="col-span-full flex h-[18px] min-w-0 items-center gap-2 ps-7 text-ui leading-[18px] text-muted-foreground tabular-nums">
        <div className="flex min-w-0 flex-1 items-center gap-1 overflow-hidden whitespace-nowrap">{meta}</div>
        {trailing}
      </div>
      {pills ? <div className="col-span-full flex min-w-0 flex-wrap items-center gap-1 ps-7">{pills}</div> : null}
      {below}
    </div>
  );
}

/**
 * The end of a row's metadata line: the age, swapped for the row's actions while the row is
 * hovered, focused or has an action in progress. The actions sit on an opaque copy of the hover
 * wash so they cover what they overlap.
 */
export function RowTrailing({
  age,
  actions,
  forceActions,
}: {
  age: string | null;
  actions?: ReactNode;
  forceActions?: boolean;
}) {
  if (!actions) {
    return age ? <span className="h-[18px] shrink-0 whitespace-nowrap">{age}</span> : null;
  }
  return (
    <div className="relative flex h-[18px] shrink-0 items-center justify-end">
      {age ? (
        <span
          className={`whitespace-nowrap ${
            forceActions ? "invisible" : "group-focus-within/row:invisible group-hover/row:invisible"
          }`}
        >
          {age}
        </span>
      ) : null}
      <div
        className={`absolute top-1/2 right-0 z-[1] flex -translate-y-1/2 items-center gap-0.5 rounded-full ps-1 ${
          forceActions ? "visible" : "invisible group-focus-within/row:visible group-hover/row:visible"
        }`}
        style={{ background: "linear-gradient(var(--row-hover), var(--row-hover)), var(--background)" }}
        onClick={(event) => event.stopPropagation()}
      >
        {actions}
      </div>
    </div>
  );
}

/** The `·` between metadata items. */
export function MetaDot() {
  return (
    <i aria-hidden className="not-italic">
      ·
    </i>
  );
}

/** A list section's 32px label on the 20px rail, with its count. */
export function SectionLabel({ id, label, count }: { id: string; label: string; count: number }) {
  return (
    <h2
      id={id}
      className="m-0 flex h-8 items-center gap-1.5 px-3 text-ui font-medium text-muted-foreground"
    >
      {label}
      <span className="font-normal tabular-nums">{count}</span>
    </h2>
  );
}
