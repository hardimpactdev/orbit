import { useCallback, useEffect, useRef, type KeyboardEvent as ReactKeyboardEvent } from "react";
import {
  Activity,
  AlertCircle,
  ArrowDownToLine,
  Box,
  Cpu,
  Database,
  Globe,
  HardDrive,
  LayoutDashboard,
  Radio,
  RefreshCw,
  Search,
  Server,
  Trash2,
  WifiOff,
  X,
  Zap,
} from "lucide-react";
import { StatusDot } from "@/components/Badges";
import { InspectorDrawer } from "@/components/InspectorDrawer";
import { OverviewView } from "@/components/OverviewView";
import {
  ActivityView,
  InstancesView,
  NodesView,
  OperationsView,
  ProcessesView,
  RoutesView,
} from "@/components/ResourceViews";
import { cn, formatDurationMs, formatRelativeTime, shortSha } from "@/lib/format";
import { formatRoute, parseRoute, SECTION_TITLES, type PanelRoute } from "@/lib/panelRoute";
import { applySwUpdate } from "@/lib/swRegister";
import { useHudStore } from "@/store/hudStore";
import type { HudTab, RealtimeLiveness } from "@/types";

const TABS: Array<{ id: HudTab; label: string; icon: typeof LayoutDashboard }> = [
  { id: "overview", label: "Dashboard", icon: LayoutDashboard },
  { id: "nodes", label: "Nodes", icon: Server },
  { id: "instances", label: "Instances", icon: Box },
  { id: "routes", label: "Routes", icon: Globe },
  { id: "processes", label: "Processes", icon: Cpu },
  { id: "operations", label: "Ops", icon: Zap },
  { id: "activity", label: "Activity", icon: Activity },
];

/** A 24px icon button with a 14px glyph, quiet until hovered. */
const ICON_BUTTON =
  "flex size-6 shrink-0 cursor-pointer items-center justify-center rounded-control text-muted-foreground transition-colors hover:bg-shell-control hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none disabled:opacity-50";

/** How often the lists load while the live subscription is down. */
export const POLL_MS = 30_000;

function OrbitGlyph() {
  return (
    <svg aria-hidden viewBox="0 0 24 24" className="size-3.5" fill="none" stroke="currentColor" strokeWidth="2">
      <circle cx="12" cy="12" r="3" />
      <ellipse cx="12" cy="12" rx="9" ry="4.5" transform="rotate(-25 12 12)" />
    </svg>
  );
}

export function realtimeBadge(status: RealtimeLiveness, events: number) {
  switch (status) {
    case "live":
      return { label: "Live", title: `Subscribed to Orbit events (${events} received). Click to reconnect.`, tone: "live" as const };
    case "connecting":
      return { label: "Connecting", title: "Connecting to Orbit events…", tone: "warn" as const };
    case "reconnecting":
      return { label: "Reconnecting", title: "Events disconnected; reconnecting. Lists load every 30 s meanwhile.", tone: "warn" as const };
    case "offline":
      return { label: "Offline", title: "Offline: showing the cached lists.", tone: "offline" as const };
    default:
      return { label: "Polling", title: "Lists load every 30 s. Click to retry live events.", tone: "muted" as const };
  }
}

export function HudPanel() {
  const tab = useHudStore((s) => s.tab);
  const query = useHudStore((s) => s.query);
  const nodeFilter = useHudStore((s) => s.nodeFilter);
  const statusFilter = useHudStore((s) => s.statusFilter);
  const status = useHudStore((s) => s.status);
  const nodes = useHudStore((s) => s.nodes);
  const instances = useHudStore((s) => s.instances);
  const routes = useHudStore((s) => s.routes);
  const processes = useHudStore((s) => s.processes);
  const operations = useHudStore((s) => s.operations);
  const loading = useHudStore((s) => s.loading);
  const refreshing = useHudStore((s) => s.refreshing);
  const errors = useHudStore((s) => s.errors);
  const cacheHydrated = useHudStore((s) => s.cacheHydrated);
  const cacheSavedAt = useHudStore((s) => s.cacheSavedAt);
  const cacheHydrateMs = useHudStore((s) => s.cacheHydrateMs);
  const realtimeStatus = useHudStore((s) => s.realtimeStatus);
  const realtimeDetail = useHudStore((s) => s.realtimeDetail);
  const realtimeEventCount = useHudStore((s) => s.realtimeEventCount);
  const lastRealtimeEvent = useHudStore((s) => s.lastRealtimeEvent);
  const swStatus = useHudStore((s) => s.swStatus);
  const swBuildId = useHudStore((s) => s.swBuildId);
  const swServedFromCache = useHudStore((s) => s.swServedFromCache);
  const inspector = useHudStore((s) => s.inspector);

  const setTab = useHudStore((s) => s.setTab);
  const setQuery = useHudStore((s) => s.setQuery);
  const setFilters = useHudStore((s) => s.setFilters);
  const clearFilters = useHudStore((s) => s.clearFilters);
  const hydrateFromCache = useHudStore((s) => s.hydrateFromCache);
  const startRealtime = useHudStore((s) => s.startRealtime);
  const stopRealtime = useHudStore((s) => s.stopRealtime);
  const reconnectRealtime = useHudStore((s) => s.reconnectRealtime);
  const clearLocalCaches = useHudStore((s) => s.clearLocalCaches);
  const refresh = useHudStore((s) => s.refresh);
  const openInspector = useHudStore((s) => s.openInspector);

  const searchRef = useRef<HTMLInputElement>(null);
  const listRef = useRef<HTMLElement>(null);

  const navigate = useCallback(
    (route: PanelRoute) => {
      if (route.record) openInspector(route.record);
      else setTab(route.tab);
    },
    [setTab, openInspector],
  );

  // The page stack lives in the URL hash: open the linked page, follow back/forward, push each move once.
  useEffect(() => {
    const initial = parseRoute(window.location.hash);
    if (initial.tab !== "overview" || initial.record) navigate(initial);
    const onPopState = () => navigate(parseRoute(window.location.hash));
    window.addEventListener("popstate", onPopState);
    let queued = false;
    const unsubscribe = useHudStore.subscribe((state, prev) => {
      if (state.tab === prev.tab && state.inspector === prev.inspector) return;
      if (queued) return;
      queued = true;
      queueMicrotask(() => {
        queued = false;
        const { tab: t, inspector: r } = useHudStore.getState();
        const hash = formatRoute({ tab: t, record: r });
        if (hash !== (window.location.hash || "#/")) window.history.pushState(null, "", hash);
      });
    });
    return () => {
      window.removeEventListener("popstate", onPopState);
      unsubscribe();
    };
  }, [navigate]);

  // Arrow keys walk the rows; Enter or Space opens the focused one.
  const onListKeyDown = useCallback((e: ReactKeyboardEvent<HTMLElement>) => {
    const target = e.target as HTMLElement;
    if (!target.matches("[data-record-row]")) return;
    if (e.key === "Enter" || e.key === " ") {
      e.preventDefault();
      target.click();
      return;
    }
    if (e.key !== "ArrowDown" && e.key !== "ArrowUp") return;
    const rows = Array.from(listRef.current?.querySelectorAll<HTMLElement>("[data-record-row]") ?? []);
    const next = rows[rows.indexOf(target) + (e.key === "ArrowDown" ? 1 : -1)];
    if (next) {
      e.preventDefault();
      next.focus();
    }
  }, []);

  // Local first: paint from IndexedDB, then load the lists and subscribe to events.
  useEffect(() => {
    let active = true;
    void hydrateFromCache().then((hydrated) => {
      if (!active) return;
      void refresh(hydrated);
      startRealtime();
    });
    return () => {
      active = false;
      stopRealtime();
    };
  }, [hydrateFromCache, refresh, startRealtime, stopRealtime]);

  // Poll only while the subscription is down.
  useEffect(() => {
    if (realtimeStatus === "live" || realtimeStatus === "offline") return;
    const timer = window.setInterval(() => {
      if (!document.hidden) void refresh(true);
    }, POLL_MS);
    return () => window.clearInterval(timer);
  }, [realtimeStatus, refresh]);

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "/" && document.activeElement?.tagName !== "INPUT") {
        e.preventDefault();
        searchRef.current?.focus();
      } else if (e.key === "Escape" && document.activeElement === searchRef.current) {
        setQuery("");
        searchRef.current?.blur();
      } else if (e.key === "Escape" && useHudStore.getState().inspector) {
        e.preventDefault();
        openInspector(null);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [setQuery, openInspector]);

  const runningOps = operations.filter((o) => o.status === "running").length;
  const badgeCount = (id: HudTab): number | null => {
    switch (id) {
      case "nodes":
        return nodes.length || null;
      case "instances":
        return instances.length || null;
      case "routes":
        return routes.length || null;
      case "processes":
        return processes.length || null;
      case "operations":
        return runningOps || null;
      default:
        return null;
    }
  };

  const rt = realtimeBadge(realtimeStatus, realtimeEventCount);
  const hasFilters = Boolean(nodeFilter || statusFilter);
  const stale = realtimeStatus === "offline" || (errors.length > 0 && cacheSavedAt !== null);
  const healthy = status?.nats_connected && status.database_ok;

  return (
    <div
      className="@container flex h-full flex-col bg-background text-ui text-foreground select-none"
      data-hud-hydrated={cacheHydrated ? "true" : "false"}
      data-hud-realtime={realtimeStatus}
      data-hud-sw={swStatus}
    >
      <nav
        aria-label="Orbit HUD sections"
        className="flex h-9 shrink-0 items-center gap-0.5 overflow-x-auto border-b border-shell-divider px-1.5 [scrollbar-width:none] [&::-webkit-scrollbar]:hidden"
      >
        {TABS.map((item) => {
          const Icon = item.icon;
          const count = badgeCount(item.id);
          return (
            <button
              key={item.id}
              type="button"
              data-tab={item.id}
              aria-current={tab === item.id ? "page" : undefined}
              title={SECTION_TITLES[item.id]}
              onClick={() => navigate({ tab: item.id, record: null })}
              className={cn(
                "inline-flex h-7 shrink-0 cursor-pointer items-center gap-1.5 rounded-control px-2 text-ui transition-colors focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none",
                tab === item.id
                  ? "bg-shell-control text-foreground"
                  : "text-muted-foreground hover:bg-shell-control/70 hover:text-foreground",
              )}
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

      <div className="flex shrink-0 items-center gap-2 px-2 py-1.5">
        <label className="flex h-8 min-w-0 flex-1 items-center gap-2 rounded-control bg-shell-field px-2.5 focus-within:ring-2 focus-within:ring-ring">
          <Search aria-hidden className="size-4 shrink-0 opacity-50" />
          <input
            ref={searchRef}
            type="search"
            aria-label={`Search ${SECTION_TITLES[tab].toLowerCase()}`}
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            placeholder={`Search ${SECTION_TITLES[tab].toLowerCase()}`}
            spellCheck={false}
            className="h-full min-w-0 flex-1 bg-transparent text-ui text-foreground outline-none placeholder:text-muted-foreground/70 [&::-webkit-search-cancel-button]:hidden"
          />
          {query ? (
            <button type="button" aria-label="Clear search" onClick={() => setQuery("")} className="flex size-5 shrink-0 items-center justify-center rounded-sm text-muted-foreground hover:text-foreground">
              <X aria-hidden className="size-3.5" />
            </button>
          ) : (
            <kbd className="hidden shrink-0 font-sans text-xs text-muted-foreground/60 @min-[360px]:inline">/</kbd>
          )}
        </label>
        <div role="group" aria-label="Fleet updates" className="flex shrink-0 items-center gap-0.5">
          <span
            data-testid="realtime-label"
            className="hidden items-center gap-1.5 px-1 text-xs text-muted-foreground @min-[400px]:inline-flex"
            title={realtimeDetail ?? undefined}
          >
            <StatusDot
              tone={realtimeStatus === "live" ? "success" : realtimeStatus === "offline" ? "danger" : "warning"}
              pulse={realtimeStatus === "live"}
            />
            {rt.label}
          </span>
          <button
            type="button"
            aria-label={rt.title}
            title={rt.title}
            onClick={() => reconnectRealtime()}
            className={cn(ICON_BUTTON, rt.tone === "live" && "text-success-foreground", (rt.tone === "warn" || rt.tone === "offline") && "text-warning-foreground")}
          >
            {rt.tone === "offline" ? <WifiOff aria-hidden className="size-3.5" /> : <Radio aria-hidden className="size-3.5" />}
          </button>
          <button type="button" aria-label="Refresh now" title="Refresh now" disabled={refreshing} onClick={() => void refresh(true)} className={ICON_BUTTON}>
            <RefreshCw aria-hidden className={cn("size-3.5", refreshing && "animate-spin")} />
          </button>
        </div>
      </div>

      {hasFilters && (
        <div className="flex shrink-0 flex-wrap items-center gap-1.5 border-b border-shell-divider/70 bg-muted/40 px-3 py-1.5 text-xs">
          <span className="text-muted-foreground">Filters:</span>
          {nodeFilter && (
            <button type="button" onClick={() => setFilters({ nodeFilter: null })} className="inline-flex items-center gap-1 rounded bg-accent px-1.5 py-0.5 text-foreground">
              node:{nodeFilter} <X className="h-2.5 w-2.5" />
            </button>
          )}
          {statusFilter && (
            <button type="button" onClick={() => setFilters({ statusFilter: null })} className="inline-flex items-center gap-1 rounded bg-accent px-1.5 py-0.5 text-foreground">
              status:{statusFilter} <X className="h-2.5 w-2.5" />
            </button>
          )}
          <button type="button" onClick={clearFilters} className="ml-auto text-muted-foreground hover:text-foreground">
            Clear all
          </button>
        </div>
      )}

      {stale ? (
        <div className="flex shrink-0 items-center gap-2 border-b border-warning/30 bg-warning/10 px-3 py-1.5 text-xs text-warning-foreground">
          <WifiOff className="h-3.5 w-3.5 shrink-0" />
          <span className="truncate">
            {realtimeStatus === "offline"
              ? cacheSavedAt
                ? `Offline: cached lists from ${formatRelativeTime(new Date(cacheSavedAt).toISOString())}`
                : "Offline: no cached lists yet"
              : `Gateway unreachable: showing cached lists (${errors[0]})`}
          </span>
        </div>
      ) : errors.length > 0 ? (
        <div className="flex shrink-0 items-start gap-2 border-b border-destructive/30 bg-destructive/12 px-3 py-2 text-ui text-destructive-foreground">
          <AlertCircle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
          <div className="min-w-0 flex-1">
            <div className="font-medium">Gateway error</div>
            <div className="truncate font-mono text-xs opacity-90">{errors[0]}</div>
          </div>
        </div>
      ) : null}

      <div className="flex min-h-0 flex-1">
        <main
          ref={listRef}
          onKeyDown={onListKeyDown}
          aria-label={`${SECTION_TITLES[tab]} list`}
          className={cn("min-h-0 min-w-0 flex-1 overflow-y-auto select-text", inspector && "hidden @min-[720px]:block")}
        >
          {loading ? (
            <div className="flex h-40 items-center justify-center gap-2 text-ui text-muted-foreground">
              <RefreshCw aria-hidden className="size-3.5 animate-spin" />
              Connecting to the Gateway…
            </div>
          ) : (
            <>
              {tab === "overview" && <OverviewView />}
              {tab === "nodes" && <NodesView />}
              {tab === "instances" && <InstancesView />}
              {tab === "routes" && <RoutesView />}
              {tab === "processes" && <ProcessesView />}
              {tab === "operations" && <OperationsView />}
              {tab === "activity" && <ActivityView />}
            </>
          )}
        </main>
        {inspector && (
          <div className="flex min-h-0 w-full min-w-0 flex-col select-text @min-[720px]:w-[min(30rem,45%)] @min-[720px]:shrink-0 @min-[720px]:border-l @min-[720px]:border-shell-divider">
            <InspectorDrawer navigate={navigate} />
          </div>
        )}
      </div>

      <footer className="flex shrink-0 items-center justify-between gap-2 border-t border-shell-divider bg-card/60 px-2.5 py-1 text-xs text-muted-foreground">
        <div className="flex min-w-0 items-center gap-2.5 overflow-hidden">
          <span className="inline-flex items-center gap-1" title={status ? `Gateway ${status.version}` : undefined}>
            <StatusDot tone={status ? (healthy ? "success" : "warning") : "neutral"} />
            {status ? `Gateway ${status.version}` : "Gateway —"}
          </span>
          {swStatus === "update-ready" ? (
            <button type="button" onClick={applySwUpdate} className="inline-flex items-center gap-1 rounded bg-info/20 px-1.5 py-0.5 font-medium text-info-foreground hover:bg-info/30">
              <ArrowDownToLine className="h-2.5 w-2.5" />
              Update ready · Reload
            </button>
          ) : (
            <span className="inline-flex items-center gap-1 truncate" title={`Shell cache: ${swStatus} (build ${swBuildId})`}>
              <HardDrive className="h-2.5 w-2.5 shrink-0 opacity-75" />
              {swServedFromCache ? `Cached · ${shortSha(swBuildId)}` : swStatus === "cached" ? `Shell ${shortSha(swBuildId)}` : swStatus === "dev" ? "Dev" : swStatus === "unsupported" ? "No shell cache" : "Syncing"}
            </span>
          )}
          <span className="inline-flex items-center gap-1 truncate">
            <Database className="h-2.5 w-2.5 shrink-0 opacity-75" />
            {cacheHydrated && cacheHydrateMs !== null ? `Cache ${formatDurationMs(cacheHydrateMs)}` : cacheSavedAt ? "Cache saved" : "Cache cold"}
          </span>
          {lastRealtimeEvent && (
            <span data-testid="last-event" className="hidden truncate font-mono opacity-80 @min-[400px]:inline" title={`Last event at ${lastRealtimeEvent.at}`}>
              {lastRealtimeEvent.type} ({realtimeEventCount})
            </span>
          )}
        </div>
        <button
          type="button"
          title="Clear the cached lists"
          onClick={() => void clearLocalCaches(false)}
          className="inline-flex shrink-0 items-center gap-1 rounded px-1 py-0.5 text-muted-foreground/80 hover:bg-muted hover:text-foreground"
        >
          <Trash2 className="h-2.5 w-2.5" />
        </button>
      </footer>
    </div>
  );
}
