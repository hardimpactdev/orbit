import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { handleToolCall } from "@/bridge";
import { revealScrollLeft, SectionTabs } from "@/components/SectionTabs";
import { createMemoryFleetStorage, setFleetCacheStorageForTest } from "@/lib/fleetCache";
import { setFetcherForTest } from "@/lib/hudClient";
import { parseRoute, SECTIONS } from "@/lib/panelRoute";
import { resetHudStoreInternalsForTest, useHudStore } from "@/store/hudStore";
import type { HudTab } from "@/types";

const initial = useHudStore.getState();
const OP = "5c514e4c-90ba-438f-bb11-9b992fcadbf1";

beforeEach(() => {
  resetHudStoreInternalsForTest();
  setFleetCacheStorageForTest(createMemoryFleetStorage());
  // Opening an Operation loads its show; answer it so no request leaves the test.
  setFetcherForTest(async () => new Response(JSON.stringify({ data: { id: OP, node: "app-dev", kind: "process.restart", status: "running" } })));
  useHudStore.setState(initial, true);
  useHudStore.setState({
    processes: [{ id: 1, node: "app-dev", instance_id: null, name: "queue", runtime: "systemd", desired_state: "running", status: "active", runtime_status: "active" }],
    operations: [{ id: OP, node: "app-dev", kind: "process.restart", status: "running", error: null, created_at: "", finished_at: null }],
    lastUpdatedAt: 1,
  } as never);
});

afterEach(async () => {
  // Let the Operation show that opening a record starts land here, not in the next file's store.
  await new Promise((r) => setTimeout(r, 0));
  resetHudStoreInternalsForTest();
  setFetcherForTest(null);
  setFleetCacheStorageForTest(null);
  useHudStore.setState(initial, true);
});

/** Renders the tab strip for the store's section and returns each tab's state as the page shows it. */
function renderedTabs() {
  const html = renderToStaticMarkup(
    createElement(SectionTabs, { active: useHudStore.getState().tab, counts: { processes: 4, operations: 1 }, onSelect: () => {} }),
  );
  return [...html.matchAll(/<button [^>]*>/g)].map(([tag]) => ({
    tab: /data-tab="([^"]+)"/.exec(tag)![1] as HudTab,
    current: tag.includes('aria-current="page"'),
    classes: /class="([^"]*)"/.exec(tag)![1].split(" "),
  }));
}

/** The section the page shows must be the one tab that looks and reads as active. */
function expectActive(section: HudTab) {
  expect(useHudStore.getState().tab).toBe(section);
  const tabs = renderedTabs();
  expect(tabs.filter((t) => t.current).map((t) => t.tab)).toEqual([section]);
  const active = tabs.find((t) => t.current)!;
  // The highlight moves at once; a fade leaves the old tab lit while the new section already shows.
  for (const t of tabs) expect(t.classes.some((c) => c.startsWith("transition"))).toBe(false);
  const activeLook = active.classes.filter((c) => c.startsWith("bg-") || c.startsWith("shadow-"));
  expect(activeLook.length).toBeGreaterThan(0);
  for (const other of tabs.filter((t) => !t.current)) {
    // A hovered tab never takes the active tab's fill or underline.
    const hoverLook = other.classes.filter((c) => c.startsWith("hover:")).map((c) => c.slice("hover:".length));
    expect(hoverLook.some((c) => c.startsWith("bg-") || c.startsWith("shadow-"))).toBe(false);
    expect(other.classes.some((c) => activeLook.includes(c))).toBe(false);
  }
}

describe("the active tab follows the shown section", () => {
  test("tab click", () => {
    for (const section of SECTIONS) {
      useHudStore.getState().navigate({ tab: section, record: null });
      expectActive(section);
    }
  });

  test("orbit_navigate panel tool, also with a record open in another section", async () => {
    useHudStore.getState().navigate({ tab: "processes", record: { kind: "process", id: 1 } });
    expectActive("processes");
    await handleToolCall("orbit_navigate", { tab: "Operations" });
    expectActive("operations");
    expect(useHudStore.getState().inspector).toBeNull();
  });

  test("orbit_inspect panel tool", async () => {
    useHudStore.getState().navigate({ tab: "processes", record: null });
    await handleToolCall("orbit_inspect", { kind: "operation", id: OP });
    expectActive("operations");
  });

  test("deep link and back/forward (panelRoute)", () => {
    for (const [hash, section] of [
      ["#/operations", "operations"],
      [`#/operations/${OP}`, "operations"],
      ["#/processes/1", "processes"],
      ["#/activity", "activity"],
      ["#/", "overview"],
    ] as const) {
      useHudStore.getState().navigate(parseRoute(hash));
      expectActive(section);
    }
  });

  test("inspector back and the record path's section link", () => {
    useHudStore.getState().navigate({ tab: "processes", record: null });
    useHudStore.getState().navigate({ tab: "operations", record: { kind: "operation", id: OP } });
    expectActive("operations");
    useHudStore.getState().openInspector(null);
    expectActive("operations");
    useHudStore.getState().navigate({ tab: "processes", record: { kind: "process", id: 1 } });
    useHudStore.getState().navigate({ tab: "processes", record: null });
    expectActive("processes");
    expect(useHudStore.getState().inspector).toBeNull();
  });
});

describe("revealScrollLeft", () => {
  const strip = { scrollLeft: 0, clientWidth: 520 };

  test("scrolls right until a tab cut off at the right edge shows whole", () => {
    // "Ops" at the 520 px panel width: starts at 460, 70 wide.
    expect(revealScrollLeft(strip, { offsetLeft: 460, offsetWidth: 70 })).toBe(460 + 70 + 6 - 520);
  });

  test("scrolls left for a tab cut off at the left edge, never past 0", () => {
    expect(revealScrollLeft({ scrollLeft: 120, clientWidth: 520 }, { offsetLeft: 60, offsetWidth: 80 })).toBe(54);
    expect(revealScrollLeft({ scrollLeft: 120, clientWidth: 520 }, { offsetLeft: 2, offsetWidth: 80 })).toBe(0);
  });

  test("leaves a tab that already shows whole where it is", () => {
    expect(revealScrollLeft({ scrollLeft: 30, clientWidth: 520 }, { offsetLeft: 200, offsetWidth: 80 })).toBe(30);
  });
});
