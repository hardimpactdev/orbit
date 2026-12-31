// The tabs over a panel, and the button that adds one: over a thread's right panel (`Panel.tsx`) and in the window of
// a panel group (`PanelGroup.tsx`).
import { useId, useLayoutEffect, useRef, useState, type CSSProperties, type MouseEvent, type ReactNode } from "react";
import { observeResize } from "../../../lab-shared/observeResize";
import type { Panel } from "./fixtures";
import { Icon, Tool } from "./Icon";
import "./PanelTabs.css";

export const panelIcons: Record<Panel, string> = {
  Tasks: "checklist",
  Browser: "globe",
  Terminal: "terminal-window",
  Files: "files",
  Diff: "file-diff",
  "Pull requests": "pull-request",
  Devices: "phone",
  Database: "database",
  MCP: "mcp",
  API: "webhook",
  "Mission Control": "orbit",
};

export interface PanelTab<T> {
  readonly id: T;
  readonly label: string;
  readonly icon: ReactNode;
}

/** What shows after the tab at `index` closed: the one now in its place, else the last. As in the app. */
export const afterClose = <T,>(remaining: readonly T[], index: number) => remaining[Math.min(index, remaining.length - 1)];

/** From where a press becomes a drag. */
const DRAG_FROM = 4;

/** The tabs, one of them open. They are dragged into another order; without room they scroll, the open one in sight. */
export function PanelTabs<T extends string | number>({
  label,
  tabs,
  active,
  onSelect,
  onClose,
  onMove,
  onMenu,
}: {
  label: string;
  tabs: readonly PanelTab<T>[];
  active: T;
  onSelect: (id: T) => void;
  onClose: (id: T) => void;
  /** Puts a tab at a place in the order. */
  onMove: (id: T, index: number) => void;
  onMenu: (id: T, at: { readonly x: number; readonly y: number }) => void;
}) {
  const strip = useRef<HTMLDivElement>(null);
  const [dragged, setDragged] = useState<{ readonly id: T; readonly left: number } | null>(null);
  const latest = useRef({ tabs, onMove });
  latest.current = { tabs, onMove };
  const cellOf = (id: T) => strip.current!.children[latest.current.tabs.findIndex((tab) => tab.id === id)] as HTMLElement | undefined;

  // The open tab is always in full view, also in a strip that got narrower
  useLayoutEffect(() => {
    const row = strip.current!;
    const show = () => {
      const bounds = row.getBoundingClientRect();
      const tab = row.querySelector('[aria-selected="true"]')?.getBoundingClientRect();
      if (tab) row.scrollLeft += Math.min(0, tab.left - bounds.left) + Math.max(0, Math.min(tab.right - bounds.right, tab.left - bounds.left));
    };
    show();
    return observeResize(row, show);
  }, [active, tabs.length]);

  // The dragged tab stays under the pointer, wherever its place in the row is now
  useLayoutEffect(() => {
    if (!dragged) return;
    const cell = cellOf(dragged.id);
    if (!cell) return;
    cell.style.transform = `translateX(${dragged.left - cell.offsetLeft}px)`;
    return () => void (cell.style.transform = "");
  });

  /** On the document: the tab's element moves in the row while it is held. */
  function hold(event: MouseEvent, id: T) {
    const from = event.clientX;
    const grip = from - event.currentTarget.getBoundingClientRect().left;
    let moving = false;
    const pull = (now: PointerEvent) => {
      if (!moving && Math.abs(now.clientX - from) < DRAG_FROM) return;
      moving = true;
      const row = strip.current;
      const own = row && cellOf(id);
      if (!own || !now.buttons) return end();
      const bounds = row.getBoundingClientRect();
      row.scrollLeft += Math.min(0, now.clientX - bounds.left) + Math.max(0, now.clientX - bounds.right);
      const gap = Number.parseFloat(getComputedStyle(row).columnGap) || 0;
      const others = ([...row.children] as HTMLElement[]).filter((cell) => cell !== own);
      // Where its left edge would be at each place in the order.
      const places = others.reduce((all, cell) => [...all, all.at(-1)! + cell.offsetWidth + gap], [0]);
      const left = Math.max(0, Math.min(now.clientX - bounds.left + row.scrollLeft - grip, places.at(-1)!));
      const nearest = places.reduce((best, place, index) => (Math.abs(place - left) < Math.abs(places[best]! - left) ? index : best), 0);
      setDragged({ id, left });
      if (latest.current.tabs[nearest]?.id !== id) latest.current.onMove(id, nearest);
    };
    const end = () => {
      setDragged(null);
      document.removeEventListener("pointermove", pull);
      document.removeEventListener("pointerup", end);
      document.removeEventListener("pointercancel", end);
    };
    document.addEventListener("pointermove", pull);
    document.addEventListener("pointerup", end);
    document.addEventListener("pointercancel", end);
  }

  return (
    <div ref={strip} className="panel-tabs" role="tablist" aria-label={label}>
      {tabs.map((tab) => (
        <div
          key={tab.id}
          role="tab"
          tabIndex={0}
          className="panel-tab"
          aria-selected={tab.id === active}
          data-active={tab.id === active || undefined}
          data-dragged={tab.id === dragged?.id || undefined}
          onMouseDown={(event) => {
            if (event.button === 0) {
              onSelect(tab.id);
              hold(event, tab.id);
            } else if (event.button === 1) {
              event.preventDefault();
              onClose(tab.id);
            }
          }}
          onKeyDown={(event) => {
            if (event.target === event.currentTarget && (event.key === "Enter" || event.key === " ")) onSelect(tab.id);
          }}
          onContextMenu={(event) => {
            event.preventDefault();
            onMenu(tab.id, { x: event.clientX, y: event.clientY });
          }}
        >
          <button
            type="button"
            className="panel-tab-close"
            aria-label={"Close " + tab.label}
            onMouseDown={(event) => {
              if (event.button !== 0) return;
              event.stopPropagation();
              onClose(tab.id);
            }}
            // From the keyboard: a press of the mouse has closed it already.
            onClick={(event) => {
              if (!event.detail) onClose(tab.id);
            }}
          >
            <span className="panel-tab-glyph">{tab.icon}</span>
            <span className="panel-tab-x">
              <Icon name="close" />
            </span>
          </button>
          <span className="panel-tab-label">{tab.label}</span>
        </div>
      ))}
    </div>
  );
}

/** A tab's icon and name where nothing can be chosen: they stand where they do on a tab, without its shape. */
export const PanelTitle = ({ label, icon }: Omit<PanelTab<never>, "id">) => (
  <div className="panel-tabs">
    <div className="panel-tab panel-title">
      <span className="panel-tab-close">
        <span className="panel-tab-glyph">{icon}</span>
      </span>
      <span className="panel-tab-label">{label}</span>
    </div>
  </div>
);

export interface AddAction {
  readonly label: string;
  readonly icon: string;
  readonly run: () => void;
}
/** "+" after the tabs, and its menu of panels. A panel can have more buttons at the end of its row. */
export function AddPanel<T extends Panel>({
  panels,
  onAdd,
  actions,
}: {
  panels: readonly T[];
  onAdd: (panel: T) => void;
  actions?: (panel: T) => readonly AddAction[];
}) {
  const id = useId();
  const menu = useRef<HTMLDivElement>(null);
  const [open, setOpen] = useState(false);
  const pick = (run: () => void) => () => {
    menu.current!.hidePopover();
    run();
  };
  return (
    <>
      <Tool icon="add" label="Add panel" aria-expanded={open} popoverTarget={id} style={{ anchorName: "--panel-add" } as CSSProperties} />
      <div ref={menu} id={id} className="menu" popover="auto" aria-label="Add panel" onToggle={(event) => setOpen(event.newState === "open")}>
        {panels.map((panel) => (
          <div key={panel} className="panel-add">
            <button type="button" onClick={pick(() => onAdd(panel))}>
              <Icon name={panelIcons[panel]} />
              {panel}
            </button>
            {actions?.(panel).map(({ label, icon, run }) => (
              <button key={icon} type="button" className="panel-add-action" aria-label={`${panel}: ${label}`} data-tip={label} onClick={pick(run)}>
                <Icon name={icon} />
              </button>
            ))}
          </div>
        ))}
      </div>
    </>
  );
}
