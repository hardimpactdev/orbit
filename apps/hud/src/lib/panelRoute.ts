import type { HudTab, InspectorTarget } from "@/types";

/**
 * The HUD's page stack: Dashboard → section list → record. It lives in the URL hash so back/forward and a reload keep
 * the place, in a browser and inside Conn's panel frame alike.
 */
export interface PanelRoute {
  tab: HudTab;
  record: InspectorTarget | null;
}

export const SECTIONS: HudTab[] = [
  "overview",
  "nodes",
  "instances",
  "routes",
  "processes",
  "operations",
  "activity",
];

const RECORD_SECTION: Record<InspectorTarget["kind"], HudTab> = {
  node: "nodes",
  instance: "instances",
  route: "routes",
  process: "processes",
  operation: "operations",
};

const SECTION_RECORD: Partial<Record<HudTab, InspectorTarget["kind"]>> = {
  nodes: "node",
  instances: "instance",
  routes: "route",
  processes: "process",
  operations: "operation",
};

export const SECTION_TITLES: Record<HudTab, string> = {
  overview: "Dashboard",
  nodes: "Nodes",
  instances: "Instances",
  routes: "Routes",
  processes: "Processes",
  operations: "Operations",
  activity: "Activity",
};

export function sectionForRecord(kind: InspectorTarget["kind"]): HudTab {
  return RECORD_SECTION[kind];
}

export function formatRoute(route: PanelRoute): string {
  if (route.record) {
    return `#/${RECORD_SECTION[route.record.kind]}/${encodeURIComponent(String(route.record.id))}`;
  }
  return route.tab === "overview" ? "#/" : `#/${route.tab}`;
}

export function parseRoute(hash: string): PanelRoute {
  const parts = hash.replace(/^#\/?/, "").split("/").filter(Boolean);
  const tab = SECTIONS.find((s) => s === parts[0]) ?? "overview";
  const kind = SECTION_RECORD[tab];
  const raw = parts[1] !== undefined ? decodeURIComponent(parts[1]) : null;
  if (!kind || raw === null || raw === "") return { tab, record: null };
  // Nodes are named and Operations have UUIDs; every other record has a numeric id.
  if (kind === "node" || kind === "operation") return { tab, record: { kind, id: raw } };
  if (!/^\d+$/.test(raw)) return { tab, record: null };
  return { tab, record: { kind, id: Number(raw) } };
}
