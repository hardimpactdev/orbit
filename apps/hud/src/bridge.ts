import { SECTIONS } from "@/lib/panelRoute";
import { isUp } from "@/lib/process";
import { useHudStore } from "@/store/hudStore";
import type { ConnPanelContext, ConnPanelTheme, HudTab, InspectorTarget } from "@/types";

export function applyTheme(theme: ConnPanelTheme): void {
  const root = document.documentElement;
  root.dataset.appearance = theme.appearance;
  root.classList.toggle("dark", theme.appearance === "dark");
  root.style.colorScheme = theme.appearance;
  for (const [rawKey, value] of Object.entries(theme.vars)) {
    root.style.setProperty(rawKey.startsWith("--") ? rawKey : `--${rawKey}`, value);
  }
}

function text(v: unknown): string | null {
  return typeof v === "string" && v.trim() ? v.trim() : null;
}

/** Conn's panel tools (`conn-panel.json`): orbit_navigate, orbit_inspect, orbit_refresh. */
export async function handleToolCall(tool: string, rawArgs: unknown): Promise<unknown> {
  const args = rawArgs && typeof rawArgs === "object" ? (rawArgs as Record<string, unknown>) : {};
  const store = useHudStore.getState();

  if (tool === "orbit_navigate") {
    const tab = text(args.tab)?.toLowerCase() as HudTab | undefined;
    if (tab && SECTIONS.includes(tab)) store.navigate({ tab, record: null });
    if (typeof args.query === "string") store.setQuery(args.query);
    store.setFilters({
      nodeFilter: typeof args.node === "string" ? text(args.node) : undefined,
      statusFilter: typeof args.status === "string" ? text(args.status) : undefined,
    });
    const s = useHudStore.getState();
    return { ok: true, tab: s.tab, query: s.query, nodeFilter: s.nodeFilter, statusFilter: s.statusFilter };
  }

  if (tool === "orbit_refresh") {
    await store.refresh(true);
    const s = useHudStore.getState();
    return {
      ok: s.errors.length === 0,
      gateway: s.status ? { version: s.status.version, nats_connected: s.status.nats_connected } : null,
      realtime: s.realtimeStatus,
      nodes: { total: s.nodes.length, online: s.nodes.filter((n) => n.online).length },
      instances: s.instances.length,
      routes: s.routes.length,
      processes: { total: s.processes.length, running: s.processes.filter(isUp).length },
      runningOperations: s.operations.filter((o) => o.status === "running").length,
      errors: s.errors,
    };
  }

  if (tool === "orbit_inspect") {
    if (store.lastUpdatedAt === null) await store.refresh(true);
    const s = useHudStore.getState();
    const kind = text(args.kind)?.toLowerCase();
    const id = args.id;
    const name = text(args.name)?.toLowerCase() ?? null;
    let target: InspectorTarget | null = null;
    if (kind === "node") {
      const sel = (typeof id === "string" ? id : name)?.toLowerCase();
      const n = s.nodes.find((x) => x.name.toLowerCase() === sel);
      if (n) target = { kind: "node", id: n.name };
    } else if (kind === "operation") {
      const o = s.operations.find((x) => x.id === id);
      if (o) target = { kind: "operation", id: o.id };
    } else if (kind === "instance" || kind === "route" || kind === "process") {
      const rows: Array<{ id: number; label: string }> =
        kind === "instance"
          ? s.instances.map((x) => ({ id: x.id, label: `${x.project}/${x.name}` }))
          : kind === "route"
            ? s.routes.map((x) => ({ id: x.id, label: x.domain }))
            : s.processes.map((x) => ({ id: x.id, label: x.name }));
      const hit =
        (typeof id === "number" ? rows.find((r) => r.id === id) : undefined) ??
        (name ? rows.find((r) => r.label.toLowerCase() === name || r.label.toLowerCase().includes(name)) : undefined);
      if (hit) target = { kind, id: hit.id };
    } else {
      throw new Error(`Unsupported inspect kind: ${kind ?? "(none)"}`);
    }
    if (!target) throw new Error(`${kind} not found (${String(id ?? name ?? "no selector")})`);
    const logs = args.logs === true && target.kind === "process";
    s.openInspector(target, logs);
    if (logs) await useHudStore.getState().loadInspectorLogs(target);
    return { ok: true, ...target, logsLoaded: logs };
  }

  throw new Error(`Unknown Orbit HUD tool: ${tool}`);
}

export function bootstrapConnPanel(): void {
  const params = new URLSearchParams(window.location.search);
  const ownerKey = params.get("ownerKey");
  if (ownerKey) {
    useHudStore.getState().setContext({
      ownerKey,
      threadId: params.get("threadId"),
      projectId: params.get("projectId"),
      workspaceRoot: params.get("workspaceRoot"),
    });
  }
  const api = {
    setContext(context: ConnPanelContext) {
      useHudStore.getState().setContext(context);
    },
    setTheme(theme: ConnPanelTheme) {
      applyTheme(theme);
    },
    handleToolCall,
  };
  window.__connPanel = api;
  const pending = window.__connPanelPending;
  if (Array.isArray(pending) && pending.length > 0) {
    window.__connPanelPending = [];
    for (const item of pending) {
      if (item.type === "theme") api.setTheme(item.payload);
      else if (item.type === "context") api.setContext(item.payload);
    }
  }
}
