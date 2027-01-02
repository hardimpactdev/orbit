import { type ComponentProps, type ReactNode, useLayoutEffect, useRef } from "react";

import { Icon, type IconName } from "@/components/Icon";
import type { BadgeVariant } from "@/lib/responseView";
import { cn } from "@/lib/utils";

// The bar and the parts of the desktop's panels: conn/tools/design-labs/lab-gpui/README.md, "Panel
// bars" and "Parts". Containers are 28px with 10px corners, 4px from the edges and from each other;
// what reacts in one stands 2px inside it, 24px with 8px corners.

const CONTAINER = "box-border h-7 min-w-0 rounded-[10px] border border-line bg-control";

/** One row of controls. */
export function Bar({ className, ...props }: ComponentProps<"div">) {
  return <div className={cn("flex shrink-0 items-center gap-1 p-1", className)} {...props} />;
}

/** Controls that belong together, in one container. */
export function BarGroup({ className, ...props }: ComponentProps<"div">) {
  return (
    <div
      className={cn(
        CONTAINER,
        "flex shrink-0 items-center gap-0.5 px-px outline-ring has-[input:not([type=checkbox]):focus]:outline-1 has-[textarea:focus]:outline-1",
        className,
      )}
      {...props}
    />
  );
}

/** A short line in a container, between two of its parts. */
export function BarDivider({ className }: { className?: string }) {
  return <i aria-hidden className={cn("h-3.5 w-px shrink-0 bg-line", className)} />;
}

/** A control in a container. With only an icon it is square; `caret` is for one that opens a menu. */
export function BarButton({
  icon,
  caret = false,
  className,
  children,
  ...props
}: ComponentProps<"button"> & { icon?: IconName; caret?: boolean }) {
  return (
    <button
      type="button"
      className={cn(
        "flex h-6 min-w-6 shrink-0 cursor-pointer items-center justify-center gap-1.5 rounded-[8px] font-medium whitespace-nowrap text-muted-foreground outline-ring hover:bg-control-hover hover:text-foreground focus-visible:outline-1 aria-expanded:bg-control-hover aria-expanded:text-foreground data-on:bg-control-hover data-on:text-foreground",
        children !== undefined && "px-2",
        className,
      )}
      {...props}
    >
      {icon ? <Icon name={icon} size={16} /> : null}
      {children}
      {caret ? <Icon name="chevron-down" size={16} /> : null}
    </button>
  );
}

/** The panel's main action: a filled square on the bar itself, with a spinner while it runs. It is
 * never `disabled`, so it keeps the focus and its tooltip; `off` says that it does nothing now. */
export function PlayButton({
  running,
  off,
  ...props
}: ComponentProps<"button"> & { running: boolean; off: boolean }) {
  return (
    <button
      type="button"
      aria-busy={running || undefined}
      aria-disabled={running || off || undefined}
      className={cn(
        "flex size-7 shrink-0 items-center justify-center rounded-[10px] bg-primary text-primary-foreground outline-offset-1 outline-ring focus-visible:outline-2",
        running || off
          ? "cursor-default"
          : "cursor-pointer hover:bg-[color-mix(in_oklab,var(--primary)_88%,var(--foreground))]",
        off && !running && "opacity-35",
      )}
      {...props}
    >
      {running ? (
        <Icon name="spinner" size={16} className="animate-spin" />
      ) : (
        // The triangle's weight is at its left.
        <Icon name="play" size={16} className="translate-x-px" />
      )}
    </button>
  );
}

const PILL_TONE: Record<BadgeVariant, string> = {
  success: "bg-status-success/12 text-status-success",
  info: "bg-status-info/12 text-status-info",
  warning: "bg-status-warning/12 text-status-warning",
  error: "bg-status-error/12 text-status-error",
};

export interface SectionTab<T extends string> {
  readonly id: T;
  readonly label: string;
  readonly count?: number;
  /** A state after the word, as a pill in its colour. */
  readonly status?: { readonly text: string; readonly variant: BadgeVariant };
}

/** Underlined tabs on a bar with a line, 12px under the controls above them, and what the open tab
 * needs at the end. The arrow keys move between them. */
export function SectionTabs<T extends string>({
  label,
  tabs,
  value,
  onChange,
  children,
}: {
  label: string;
  tabs: readonly SectionTab<T>[];
  value: T;
  onChange: (tab: T) => void;
  children?: ReactNode;
}) {
  const strip = useRef<HTMLDivElement>(null);
  // Too many for a narrow panel, the tabs scroll; the open one is always in full view.
  useLayoutEffect(() => {
    strip.current
      ?.querySelector('[aria-selected="true"]')
      ?.scrollIntoView({ block: "nearest", inline: "nearest" });
  }, [value]);
  return (
    <Bar className="border-b border-list-line pt-2">
      <div
        ref={strip}
        role="tablist"
        aria-label={label}
        className="-mt-1 -mb-[5px] flex min-w-0 gap-2 overflow-x-auto [scrollbar-width:none]"
        onKeyDown={(event) => {
          const step = event.key === "ArrowRight" ? 1 : event.key === "ArrowLeft" ? -1 : 0;
          if (step === 0) return;
          event.preventDefault();
          const at = tabs.findIndex((tab) => tab.id === value);
          const next = (at + step + tabs.length) % tabs.length;
          onChange(tabs[next].id);
          event.currentTarget.querySelectorAll("button")[next]?.focus();
        }}
      >
        {tabs.map((tab) => {
          const active = tab.id === value;
          return (
            <button
              key={tab.id}
              type="button"
              role="tab"
              aria-label={tab.status ? `${tab.label}, status ${tab.status.text}` : undefined}
              aria-selected={active}
              tabIndex={active ? 0 : -1}
              onClick={() => onChange(tab.id)}
              className={cn(
                "relative flex h-[37px] shrink-0 cursor-pointer items-center gap-1.5 px-2 pb-px font-medium whitespace-nowrap -outline-offset-2 outline-ring focus-visible:outline-1",
                active ? "text-foreground" : "text-muted-foreground hover:text-foreground",
              )}
            >
              {tab.label}
              {tab.count ? (
                <span className="font-normal text-muted-foreground tabular-nums">{tab.count}</span>
              ) : null}
              {tab.status ? (
                <span
                  className={cn(
                    "h-[18px] rounded-full px-1.5 font-mono text-[11px] leading-[18px] font-semibold",
                    PILL_TONE[tab.status.variant],
                  )}
                >
                  {tab.status.text}
                </span>
              ) : null}
              {active ? (
                <span className="absolute inset-x-0 bottom-0 h-0.5 bg-foreground/80" />
              ) : null}
            </button>
          );
        })}
      </div>
      {children}
    </Bar>
  );
}

/** Quiet figures before the containers at the end of a row of tabs. They take the width that is
 * left; where there is no room the last one goes first. */
export function BarFigures({ children }: { children: readonly string[] }) {
  return (
    <div className="flex h-5 min-w-0 flex-1 flex-wrap content-start justify-end gap-2 overflow-hidden ps-2 pe-1 text-muted-foreground tabular-nums">
      {/* The line's first item, without a width: a figure can only wrap away behind another. */}
      <i aria-hidden className="-me-2 h-5 w-0" />
      {children.map((figure) => (
        <span key={figure} className="whitespace-nowrap">
          {figure}
        </span>
      ))}
    </div>
  );
}

/** A 14px box with a line, or filled with a check. */
export function Checkbox({ className, ...props }: Omit<ComponentProps<"input">, "type">) {
  return (
    <span className={cn("relative size-3.5 shrink-0", className)}>
      <input
        type="checkbox"
        className="peer m-0 block size-full cursor-pointer appearance-none rounded-[5px] border border-muted-foreground outline-offset-1 outline-ring hover:border-foreground hover:bg-hover focus-visible:outline-2 checked:border-transparent checked:bg-foreground checked:hover:border-transparent checked:hover:bg-[color-mix(in_oklab,var(--foreground)_85%,var(--background))]"
        {...props}
      />
      <Icon
        name="check"
        size={12}
        className="pointer-events-none invisible absolute inset-px text-background peer-checked:visible"
      />
    </span>
  );
}

/** One line of text in a container, under its label in a form. */
export function TextLine({ className, ...props }: ComponentProps<"input">) {
  return (
    <input
      autoComplete="off"
      spellCheck={false}
      className={cn(
        CONTAINER,
        "w-full px-[9px] font-mono text-xs leading-5 text-foreground outline-ring placeholder:text-muted-foreground/70 focus:outline-1",
        className,
      )}
      {...props}
    />
  );
}

/** What is wrong, over the content it is about. */
export function WarningNotice({ children }: { children: ReactNode }) {
  return (
    <div
      role="alert"
      className="mx-1 mt-1 flex shrink-0 items-center gap-2 rounded-[8px] bg-warning/12 p-2 text-notice"
    >
      <Icon name="error-circle" size={14} />
      <div className="min-w-0 break-words">{children}</div>
    </div>
  );
}

/** One quiet line in place of rows or fields. */
export function EmptyNote({ children }: { children: ReactNode }) {
  return <p className="m-0 px-2 pt-1 text-muted-foreground">{children}</p>;
}
