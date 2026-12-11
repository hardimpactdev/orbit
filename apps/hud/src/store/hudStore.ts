import { create } from "zustand";
import {
  clearCachedFleet,
  loadCachedFleet,
  saveCachedFleet,
  type CachedFleetPayload,
} from "@/lib/fleetCache";
import { fetchFleetSnapshot, fetchOperation, fetchProcessLogs } from "@/lib/hudClient";
import { nodeSummary } from "@/lib/nodeHealth";
import { sectionForRecord, type PanelRoute } from "@/lib/panelRoute";
import {
  applyRealtimeEvent,
  createRealtimeClient,
  type FleetCollections,
  type RealtimeController,
  type RealtimeOptions,
} from "@/lib/realtime";
import { currentHudBuildId, purgeServiceWorkerCaches } from "@/lib/swRegister";
import type {
  ConnPanelContext,
  GatewayStatus,
  HudRealtimeEvent,
  HudTab,
  InspectorTarget,
  RealtimeLiveness,
  SwCacheState,
} from "@/types";

export interface HudState extends FleetCollections {
  context: ConnPanelContext | null;
  /** Which Gateway the cache belongs to: the page's origin, whose server forwards to one Gateway. */
  cacheKey: string;

  tab: HudTab;
  query: string;
  nodeFilter: string | null;
  statusFilter: string | null;

  status: GatewayStatus | null;
  loading: boolean;
  refreshing: boolean;
  lastUpdatedAt: number | null;
  errors: string[];
  nodeReadFailed: boolean;
  nodeListReadAt: number | null;

  cacheHydrated: boolean;
  cacheReady: boolean;
  cacheSavedAt: number | null;
  cacheHydrateMs: number | null;

  realtimeStatus: RealtimeLiveness;
  realtimeDetail: string | null;
  realtimeEventCount: number;
  lastRealtimeEvent: { type: string; at: string } | null;

  swStatus: SwCacheState;
  swBuildId: string;
  swUpdateBuildId: string | null;
  swServedFromCache: boolean;

  inspector: InspectorTarget | null;
  logsText: string | null;
  logsLoading: boolean;
  logsError: string | null;

  setContext: (context: ConnPanelContext) => void;
  setTab: (tab: HudTab) => void;
  /** Every move between pages (tab click, panel tool, deep link, back/forward, record links) goes through here. */
  navigate: (route: PanelRoute) => void;
  setQuery: (query: string) => void;
  setFilters: (patch: { nodeFilter?: string | null; statusFilter?: string | null }) => void;
  clearFilters: () => void;
  setSwState: (patch: {
    status: SwCacheState;
    buildId: string;
    servedFromCache: boolean;
    updateBuildId?: string | null;
  }) => void;
  hydrateFromCache: () => Promise<boolean>;
  refresh: (silent?: boolean, scope?: "fleet" | "nodes") => Promise<void>;
  applyEvent: (event: HudRealtimeEvent) => void;
  startRealtime: (overrides?: Partial<RealtimeOptions>) => void;
  stopRealtime: () => void;
  reconnectRealtime: () => void;
  openInspector: (target: InspectorTarget | null, loadLogs?: boolean) => void;
  loadInspectorLogs: (target: InspectorTarget) => Promise<void>;
  clearLocalCaches: (includeServiceWorker?: boolean) => Promise<void>;
}

let refreshSeq = 0;
let persistTimer: ReturnType<typeof setTimeout> | null = null;
let realtime: RealtimeController | null = null;
let hydration: Promise<boolean> | null = null;
/** Events that arrive while the lists load; they are applied on top of the fresh lists. */
let pendingEvents: HudRealtimeEvent[] | null = null;

function cachePayload(s: HudState): CachedFleetPayload {
  return {
    status: s.status,
    nodes: s.nodes,
    instances: s.instances,
    routes: s.routes,
    processes: s.processes,
    operations: s.operations,
    activities: s.activities,
  };
}

function hasFleetData(p: CachedFleetPayload): boolean {
  return p.status !== null || p.nodes.length > 0 || p.instances.length > 0 || p.processes.length > 0;
}

function defaultCacheKey(): string {
  return typeof window !== "undefined" && window.location ? window.location.origin : "default";
}

export const useHudStore = create<HudState>((set, get) => {
  const schedulePersist = (delayMs = 400) => {
    if (persistTimer !== null) clearTimeout(persistTimer);
    persistTimer = setTimeout(() => {
      persistTimer = null;
      const s = get();
      const payload = cachePayload(s);
      if (!hasFleetData(payload)) return;
      const savedAt = Date.now();
      void saveCachedFleet(s.cacheKey, payload, savedAt).then(() => set({ cacheSavedAt: savedAt }));
    }, delayMs);
  };

  const applyNow = (event: HudRealtimeEvent) => {
    const patch = applyRealtimeEvent(get(), event);
    const changed = Object.keys(patch).length > 0;
    set((s) => ({
      ...patch,
      realtimeEventCount: s.realtimeEventCount + 1,
      lastRealtimeEvent: { type: event.type, at: event.at },
      ...(changed ? { lastUpdatedAt: Date.now() } : {}),
    }));
    if (changed) schedulePersist();
  };

  return {
    context: null,
    cacheKey: defaultCacheKey(),

    tab: "overview",
    query: "",
    nodeFilter: null,
    statusFilter: null,

    status: null,
    nodes: [],
    instances: [],
    routes: [],
    processes: [],
    operations: [],
    activities: [],

    loading: true,
    refreshing: false,
    lastUpdatedAt: null,
    errors: [],
    nodeReadFailed: false,
    nodeListReadAt: null,

    cacheHydrated: false,
    cacheReady: false,
    cacheSavedAt: null,
    cacheHydrateMs: null,

    realtimeStatus: "idle",
    realtimeDetail: null,
    realtimeEventCount: 0,
    lastRealtimeEvent: null,

    swStatus: "registering",
    swBuildId: currentHudBuildId(),
    swUpdateBuildId: null,
    swServedFromCache: false,

    inspector: null,
    logsText: null,
    logsLoading: false,
    logsError: null,

    setContext(context) {
      set({ context });
    },

    setTab(tab) {
      // A section is its list page: leaving for (or re-entering) a section closes the record.
      set({ tab, inspector: null, logsText: null, logsError: null, logsLoading: false });
    },

    navigate(route) {
      if (route.record) get().openInspector(route.record);
      else get().setTab(route.tab);
    },

    setQuery(query) {
      set({ query });
    },

    setFilters(patch) {
      set((s) => ({
        nodeFilter: patch.nodeFilter !== undefined ? patch.nodeFilter : s.nodeFilter,
        statusFilter: patch.statusFilter !== undefined ? patch.statusFilter : s.statusFilter,
      }));
    },

    clearFilters() {
      set({ query: "", nodeFilter: null, statusFilter: null });
    },

    setSwState(patch) {
      set({
        swStatus: patch.status,
        swBuildId: patch.buildId,
        swServedFromCache: patch.servedFromCache,
        swUpdateBuildId: patch.updateBuildId ?? get().swUpdateBuildId,
      });
    },

    async hydrateFromCache() {
      if (get().cacheReady) return get().cacheHydrated;
      if (hydration) return hydration;
      hydration = (async () => {
        try {
          const found = await loadCachedFleet(get().cacheKey);
          if (!found || !hasFleetData(found.record)) {
            set({ cacheReady: true, cacheHydrated: false });
            return false;
          }
          // Never overwrite fresher live data when the network beat IndexedDB.
          const now = get();
          if (now.lastUpdatedAt !== null && now.lastUpdatedAt >= found.record.savedAt) {
            set({ cacheReady: true, cacheSavedAt: found.record.savedAt, cacheHydrateMs: found.durationMs });
            return true;
          }
          const r = found.record;
          set({
            status: r.status,
            nodes: r.nodes,
            instances: r.instances,
            routes: r.routes,
            processes: r.processes,
            operations: r.operations,
            activities: r.activities,
            loading: false,
            lastUpdatedAt: r.savedAt,
            cacheReady: true,
            cacheHydrated: true,
            cacheSavedAt: r.savedAt,
            cacheHydrateMs: found.durationMs,
          });
          return true;
        } catch {
          set({ cacheReady: true, cacheHydrated: false });
          return false;
        } finally {
          hydration = null;
        }
      })();
      return hydration;
    },

    async refresh(silent = false, scope = "fleet") {
      const seq = ++refreshSeq;
      const startedAt = Date.now();
      pendingEvents = pendingEvents ?? [];
      set({ loading: !silent && get().lastUpdatedAt === null, refreshing: true });
      try {
        const snap = await fetchFleetSnapshot(scope);
        if (seq !== refreshSeq) return;
        const now = Date.now();
        const anyLoaded = snap.nodes !== null || snap.instances !== null || snap.processes !== null;
        set((prev) => ({
          status: snap.status ?? prev.status,
          nodes: snap.nodes ?? prev.nodes.map(nodeSummary),
          nodeReadFailed: snap.nodes === null,
          nodeListReadAt: snap.nodes === null ? null : startedAt,
          instances: snap.instances ?? prev.instances,
          routes: snap.routes ?? prev.routes,
          processes: snap.processes ?? prev.processes,
          operations: snap.operations ?? prev.operations,
          activities: snap.activities ?? prev.activities,
          errors: scope === "fleet" ? snap.errors : [...prev.errors.filter((error) => !error.startsWith("nodes: ")), ...snap.errors],
          loading: false,
          refreshing: false,
          lastUpdatedAt: anyLoaded ? now : prev.lastUpdatedAt,
        }));
      } catch (err) {
        if (seq !== refreshSeq) return;
        set((prev) => ({
          errors: [err instanceof Error ? err.message : String(err)],
          nodes: prev.nodes.map(nodeSummary),
          nodeReadFailed: true,
          nodeListReadAt: null,
          loading: false,
          refreshing: false,
        }));
      }
      // Events that arrived while the lists loaded are newer than the lists: apply them on top.
      const queued = pendingEvents ?? [];
      pendingEvents = null;
      for (const event of queued) applyNow(event);
      schedulePersist(0);
    },

    applyEvent(event) {
      if (pendingEvents) {
        pendingEvents.push(event);
        return;
      }
      applyNow(event);
    },

    startRealtime(overrides) {
      if (!realtime) {
        realtime = createRealtimeClient({
          onStatus: (status, detail) => set({ realtimeStatus: status, realtimeDetail: detail ?? null }),
          onSubscribed: (reconnected) => {
            // Events have no replay: after a gap (or on top of a cached paint) the lists load again.
            if (reconnected || get().cacheHydrated) void get().refresh(true);
          },
          onEvent: (event) => get().applyEvent(event),
          ...overrides,
        });
      }
      realtime.start();
    },

    stopRealtime() {
      realtime?.stop();
    },

    reconnectRealtime() {
      if (!realtime) get().startRealtime();
      else realtime.reconnectNow();
    },

    openInspector(target, loadLogs = false) {
      set({
        ...(target ? { tab: sectionForRecord(target.kind) } : {}),
        inspector: target,
        logsText: null,
        logsError: null,
        logsLoading: false,
      });
      if (target?.kind === "node" && !get().refreshing) void get().refresh(true, "nodes");
      if (target?.kind === "operation") {
        // The list may not carry progress; the show does.
        void fetchOperation(target.id)
          .then((op) =>
            set((s) =>
              applyRealtimeEvent(s, {
                type: "operation.updated",
                id: op.id,
                at: new Date().toISOString(),
                data: op as unknown as Record<string, unknown>,
              }),
            ),
          )
          .catch(() => {});
      }
      if (target && loadLogs) void get().loadInspectorLogs(target);
    },

    async loadInspectorLogs(target) {
      if (target.kind !== "process") return;
      set({ logsLoading: true, logsError: null });
      const same = () => get().inspector?.kind === target.kind && get().inspector?.id === target.id;
      try {
        const text = await fetchProcessLogs(target.id, 140);
        if (same()) set({ logsText: text || "(no log lines)", logsLoading: false });
      } catch (err) {
        if (same()) set({ logsError: err instanceof Error ? err.message : String(err), logsLoading: false });
      }
    },

    async clearLocalCaches(includeServiceWorker = false) {
      await clearCachedFleet(get().cacheKey);
      if (includeServiceWorker) await purgeServiceWorkerCaches();
      set({ cacheHydrated: false, cacheSavedAt: null, cacheHydrateMs: null });
    },
  };
});

export async function refreshLiveNodeInspector(): Promise<void> {
  const { inspector, realtimeStatus, refreshing, refresh } = useHudStore.getState();
  if (inspector?.kind === "node" && realtimeStatus === "live" && !refreshing) {
    await refresh(true, "nodes");
  }
}

/** Test helper: resets the module's timers, controller and queues between cases. */
export function resetHudStoreInternalsForTest(): void {
  if (persistTimer !== null) clearTimeout(persistTimer);
  persistTimer = null;
  realtime?.stop();
  realtime = null;
  hydration = null;
  pendingEvents = null;
  refreshSeq = 0;
}
