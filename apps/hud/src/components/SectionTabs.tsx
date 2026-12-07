import { useEffect, useRef } from "react";
import { Activity, Box, Cpu, Globe, LayoutDashboard, Server, Zap } from "lucide-react";
import { cn } from "@/lib/format";
import { SECTION_TITLES } from "@/lib/panelRoute";
import type { HudTab } from "@/types";

const TABS: Array<{ id: HudTab; label: string; icon: typeof LayoutDashboard }> = [
  { id: "overview", label: "Dashboard", icon: LayoutDashboard },
  { id: "nodes", label: "Nodes", icon: Server },
  { id: "instances", label: "Instances", icon: Box },
  { id: "routes", label: "Routes", icon: Globe },
  { id: "processes", label: "Processes", icon: Cpu },
  { id: "operations", label: "Ops", icon: Zap },
  { id: "activity", label: "Activity", icon: Activity },
];

/** Space kept between a revealed tab and the strip's edge. */
const REVEAL_MARGIN_PX = 6;

const TAB_BASE =
  "inline-flex h-7 shrink-0 cursor-pointer items-center gap-1.5 rounded-control px-2 text-ui focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none";

/**
 * The active tab has a fill and an underline; hover only brightens the text. A hovered tab must never look active,
 * because the pointer often rests on the last tab clicked while the section changes another way. The highlight does
 * not fade: it moves in the same frame as the list, so the page never shows one section under another's tab.
 */
export function tabClass(active: boolean): string {
  return cn(
    TAB_BASE,
    active
      ? "bg-shell-control font-medium text-foreground shadow-[inset_0_-2px_0_var(--color-foreground)]"
      : "text-muted-foreground hover:text-foreground",
  );
}

/** The strip's `scrollLeft` that shows the whole item, moving as little as possible. */
export function revealScrollLeft(
  strip: { scrollLeft: number; clientWidth: number },
  item: { offsetLeft: number; offsetWidth: number },
  margin = REVEAL_MARGIN_PX,
): number {
  const left = item.offsetLeft - margin;
  const right = item.offsetLeft + item.offsetWidth + margin;
  if (left < strip.scrollLeft) return Math.max(0, left);
  if (right > strip.scrollLeft + strip.clientWidth) return right - strip.clientWidth;
  return strip.scrollLeft;
}

function OrbitGlyph() {
  return (
    <svg aria-hidden viewBox="0 0 24 24" className="size-3.5" fill="none" stroke="currentColor" strokeWidth="2">
      <circle cx="12" cy="12" r="3" />
      <ellipse cx="12" cy="12" rx="9" ry="4.5" transform="rotate(-25 12 12)" />
    </svg>
  );
}

export function SectionTabs({
  active,
  counts,
  onSelect,
}: {
  active: HudTab;
  counts: Partial<Record<HudTab, number | null>>;
  onSelect: (tab: HudTab) => void;
}) {
  const stripRef = useRef<HTMLElement>(null);

  // However the section changed, its tab scrolls into view.
  useEffect(() => {
    const strip = stripRef.current;
    const item = strip?.querySelector<HTMLElement>(`[data-tab="${active}"]`);
    if (strip && item) strip.scrollLeft = revealScrollLeft(strip, item);
  }, [active]);

  return (
    <nav
      ref={stripRef}
      aria-label="Orbit HUD sections"
      className="relative flex h-9 shrink-0 items-center gap-0.5 overflow-x-auto border-b border-shell-divider px-1.5 [scrollbar-width:none] [&::-webkit-scrollbar]:hidden"
    >
      {TABS.map((item) => {
        const Icon = item.icon;
        const count = counts[item.id] ?? null;
        const isActive = active === item.id;
        return (
          <button
            key={item.id}
            type="button"
            data-tab={item.id}
            aria-current={isActive ? "page" : undefined}
            title={SECTION_TITLES[item.id]}
            onClick={() => onSelect(item.id)}
            className={tabClass(isActive)}
          >
            {item.id === "overview" ? <OrbitGlyph /> : <Icon aria-hidden className="size-3.5" />}
            <span className={cn(item.id === "overview" && "sr-only @min-[480px]:not-sr-only")}>{item.label}</span>
            {count !== null && (
              <span className={cn("text-xs tabular-nums", item.id === "operations" ? "text-info-foreground" : "text-muted-foreground/80")}>
                {count}
              </span>
            )}
          </button>
        );
      })}
    </nav>
  );
}
