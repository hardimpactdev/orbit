// Panel groups in a window of their own, beside the one that every thread has as its right panel (`Panel.tsx`): panels as
// tabs, without a thread, a thread list or a composer.
// A mock: the lab's stage is the display, and each window on it stands for a real one. `?panel-group=<panels>` shows
// them on a bare desktop, `PanelGroupWindows` over the thread their panels were opened from.
import {
  Suspense,
  useEffect,
  useLayoutEffect,
  useReducer,
  useRef,
  useState,
  useSyncExternalStore,
  type CSSProperties,
  type PointerEvent,
} from "react";
import { observeResize } from "../../../lab-shared/observeResize";
import { DesktopTooltip } from "./DesktopTooltip";
import { groupPanels, panelSlug, type GroupPanel } from "./fixtures";
import { Icon } from "./Icon";
import { LabInspector } from "./LabInspector";
import { DraftStorageContext, InThreadContext, ownDraftStorage } from "./LabProjectContext";
import { LabActiveContext, readChoice, subscribe, useLabChoice, useLabRoute, writeChoice, type LabChoice } from "./labState";
import { ContextMenu } from "./Menu";
import { MissionControlPanel, type MissionControlRoute } from "./MissionControlPanel";
import { TaskBoard, workspacePanels } from "./Panel";
import { AddPanel, afterClose, panelIcons, PanelTabs, PanelTitle } from "./PanelTabs";
import { currentTheme } from "./themes";
import "./desktop.css";
import "./PanelGroup.css";

/** The lab's name for them in the URL and in the inspector. */
const PARAM = "panel-group";
const SECTION = "Panel group";
// Links from before had another name for both. Rewritten before anything reads the URL, they open the same windows.
{
  const url = location.href.replace(/([?&])standalone=/, `$1${PARAM}=`).replaceAll("state.standalone.", `state.${PARAM}.`);
  if (url !== location.href) history.replaceState(history.state, "", url);
}
export const isPanelGroupPage = () => new URLSearchParams(location.search).has(PARAM);

/** A panel in a group. Always one of its own, also when a thread or another group has the same kind. */
interface GroupedPanel {
  readonly id: number;
  readonly panel: GroupPanel;
}
interface PanelGroup {
  readonly id: number;
  /** In the order of their tabs, never empty: a group closes with its last panel. */
  readonly panels: readonly GroupedPanel[];
  /** The one that shows. */
  readonly active: number;
}
interface Box {
  readonly x: number;
  readonly y: number;
  readonly w: number;
  readonly h: number;
}
type Edge = "n" | "s" | "e" | "w" | "ne" | "nw" | "se" | "sw";
type Over = "desktop" | "thread";

const SIZES = ["small", "normal", "fill"] as const;
type Size = (typeof SIZES)[number];

const choice = (key: string, label: string, options: readonly string[], fallback = options[0]!): LabChoice => ({
  kind: "choice",
  section: SECTION,
  key,
  label,
  options,
  fallback,
});
const barChoice = choice("bar", "Bar (⌘B)", ["shown", "hidden"]);
const activeChoice = choice("window", "Window", ["active", "inactive"]);
const sizeChoice = choice("size", "Size", SIZES, "normal");
/** The line along the panel's card, with or without it. */
const lineChoice = choice("line", "Line along the card", ["on", "off"]);
/** What the windows stand on, on the bare desktop: something to see through the glass, or a plain colour. */
const desktopChoice = choice("desktop", "Desktop", ["picture", "plain"]);
/** The value of a choice. An old link may have one that is no longer there. */
function useChoice({ section, key, label, options, fallback }: LabChoice, visible = true) {
  const value = useLabChoice(section, key, label, options, fallback, visible);
  return options.includes(value) ? value : fallback;
}

/** What shows for each scene in the inspector; the first one takes any panel. */
const SCENES = {
  "one panel": "mission-control",
  "three panels": "mission-control.devices.browser",
  "many panels": "browser.database.mcp.api*.devices.mission-control.browser.database",
  "two windows": "mission-control.browser.database,devices.mcp",
};

/** How high the bar is, which a window never leaves the display with. */
const BAR = 36;
const MIN = { w: 360, h: 280 };
/** Devices is made for this width, and so is any panel beside another window. */
const NARROW = 420;

let lastId = 0;
/** Groups as the URL has them: a comma between two, a dot between two panels, a star after the one that shows if that
 *  is not the first. */
const parse = (value: string): PanelGroup[] =>
  value.split(",").flatMap((names) => {
    let active = 0;
    const panels = names.split(".").flatMap((name) => {
      const panel = groupPanels.find((entry) => panelSlug(entry) === name.replace("*", ""));
      if (!panel) return [];
      const id = ++lastId;
      if (name.endsWith("*")) active = id;
      return [{ id, panel }];
    });
    return panels[0] ? [{ id: ++lastId, panels, active: active || panels[0].id }] : [];
  });
const format = (groups: readonly PanelGroup[]) =>
  groups
    .map(({ panels, active }) => panels.map(({ id, panel }, index) => panelSlug(panel) + (index && id === active ? "*" : "")).join("."))
    .join(",");
const activePanel = ({ panels, active }: PanelGroup) => panels.find(({ id }) => id === active)!.panel;

/** The open groups, the one in front last in `order`. `value` is what the URL has, `write` puts it there. */
function usePanelGroups(value: string, write: (value: string) => void) {
  const read = () => {
    const groups = parse(value);
    return { value, groups, order: groups.map(({ id }) => id) };
  };
  // Held here and not in state, which could reach a render later than the URL does: that would read the panels anew.
  const held = useRef<ReturnType<typeof read>>(null);
  if (held.current?.value !== value) held.current = read();
  const now = held as { current: ReturnType<typeof read> };
  const [, redraw] = useReducer((n: number) => n + 1, 0);
  function change(edit: (groups: readonly PanelGroup[]) => readonly PanelGroup[], front?: number) {
    const before = now.current;
    const groups = edit(before.groups);
    const order = [...before.order, ...groups.map(({ id }) => id)].filter(
      (id, index, all) => all.indexOf(id) === index && id !== front && groups.some((group) => group.id === id),
    );
    now.current = { value: format(groups), groups: [...groups], order: front ? [...order, front] : order };
    redraw();
    if (now.current.value !== before.value) write(now.current.value);
  }
  const edit = (id: number, how: (group: PanelGroup) => PanelGroup, front?: number) =>
    change((groups) => groups.map((group) => (group.id === id ? how(group) : group)), front);
  const close = (id: number) => change((groups) => groups.filter((group) => group.id !== id));
  return {
    groups: now.current.groups,
    order: now.current.order,
    /** Opens a new panel: in a group, or in a new window. */
    open(panel: GroupPanel, group?: number) {
      const added = { id: ++lastId, panel };
      if (group) edit(group, ({ panels, ...rest }) => ({ ...rest, panels: [...panels, added], active: added.id }), group);
      else {
        const id = ++lastId;
        change((groups) => [...groups, { id, panels: [added], active: added.id }], id);
      }
      writeChoice(activeChoice, "active");
    },
    close,
    select: (group: number, active: number) => edit(group, (all) => ({ ...all, active })),
    closePanel(group: number, id: number) {
      const all = now.current.groups.find((entry) => entry.id === group);
      if (!all) return;
      const panels = all.panels.filter((entry) => entry.id !== id);
      const next = afterClose(panels, all.panels.findIndex((entry) => entry.id === id));
      if (!next) close(group);
      else edit(group, () => ({ ...all, panels, active: all.active === id ? next.id : all.active }));
    },
    movePanel: (group: number, id: number, index: number) =>
      edit(group, ({ panels, ...rest }) => ({
        ...rest,
        panels: panels.filter((entry) => entry.id !== id).toSpliced(index, 0, panels.find((entry) => entry.id === id)!),
      })),
    raise: (group: number) => change((groups) => groups, group),
  };
}
type PanelGroups = ReturnType<typeof usePanelGroups>;

/** What a thread's menus say of an open window: the panel that it shows, and how many more it has. */
export interface GroupWindow {
  readonly id: number;
  readonly name: GroupPanel;
  readonly more: number;
}
const openedChoice = choice("opened", "Opened from the thread", [], "");
/** The groups opened from the thread, and their windows from front to back. The URL has them, so a link opens them again. */
export function useThreadPanelGroups() {
  const value = useSyncExternalStore(subscribe, () => readChoice(SECTION, "opened", ""));
  const groups = usePanelGroups(value, (next) => writeChoice(openedChoice, next));
  const windows = groups.order.toReversed().map((id): GroupWindow => {
    const group = groups.groups.find((entry) => entry.id === id)!;
    return { id, name: activePanel(group), more: group.panels.length - 1 };
  });
  return { ...groups, windows };
}

/** The scene that these groups are, whichever of their panels shows. */
const sceneOf = (value: string) =>
  groupPanels.some((panel) => panelSlug(panel) === value)
    ? "one panel"
    : (Object.entries(SCENES).find(([, panels]) => panels.replaceAll("*", "") === value.replaceAll("*", ""))?.[0] ?? "");
/** The scenes over a thread, in the inspector while a panel is open there. */
export function ThreadPanelGroupScenes() {
  const value = readChoice(SECTION, "opened", "");
  useLabRoute(SECTION, "opened", openedChoice.label, ["none", ...Object.keys(SCENES)], value ? sceneOf(value) : "none", (scene) =>
    writeChoice(openedChoice, SCENES[scene as keyof typeof SCENES] ?? ""),
  );
  return null;
}

const fit = (n: number, least: number, most: number) => Math.max(least, Math.min(n, Math.max(least, most)));

/** Where a window opens on a display of `W` by `H`. */
function placed(size: Size, index: number, count: number, over: Over, W: number, H: number): Box {
  // Two side by side: a narrow one, and one that has the rest.
  if (over === "desktop" && count === 2) {
    const [gap, outer] = size === "fill" ? [4, 0] : [24, 24];
    const wide = size === "small" ? NARROW : fit(W - NARROW - gap - 2 * outer, MIN.w, size === "fill" ? W : 1000);
    const h = size === "fill" ? H : fit(size === "small" ? 640 : 720, MIN.h, H - 80);
    const left = size === "fill" ? 0 : Math.max(0, (W - NARROW - wide - gap) / 2);
    return { x: Math.round(index ? left + wide + gap : left), y: Math.round((H - h) / 2), w: index ? NARROW : wide, h };
  }
  if (size === "fill") return { x: 0, y: 0, w: W, h: H };
  // Over a thread it opens under the window's top bar, so that the tab it came from stays in sight.
  const top = over === "thread" ? 112 : 40;
  const w = fit(size === "small" ? NARROW : 1000, MIN.w, W - (over === "thread" ? 96 : 48));
  const h = fit(size === "small" ? 640 : 720, MIN.h, H - top - 40);
  return {
    x: Math.round((W - w) / 2) + index * 28,
    y: (over === "thread" ? top : Math.round((H - h) / 2)) + index * 28,
    w,
    h,
  };
}

/** The windows on their display: which one is in front and active, and where each one is. */
export function PanelGroupWindows({ groups: all, over, appearance }: { groups: PanelGroups; over: Over; appearance: string }) {
  const { groups, order } = all;
  const shown = groups.length > 0;
  const bar = useChoice(barChoice, shown);
  const size = useChoice(sizeChoice, shown) as Size;
  const line = useChoice(lineChoice, shown);
  const active = useChoice(activeChoice, shown) === "active";
  const front = order.at(-1);
  // On the bare desktop the URL has the page of the first Mission Control that was opened.
  const linked = groups
    .flatMap(({ panels }) => (over === "desktop" ? panels : []))
    .filter(({ panel }) => panel === "Mission Control")
    .map(({ id }) => id)
    .sort((a, b) => a - b)[0];
  const layer = useRef<HTMLDivElement>(null);
  const [display, setDisplay] = useState<{ W: number; H: number }>();
  // The display is as large as the lab's stage
  useLayoutEffect(() => {
    const element = layer.current!;
    const measure = () => setDisplay({ W: element.clientWidth, H: element.clientHeight });
    measure();
    return observeResize(element, measure);
  }, []);

  const raise = useRef(all.raise);
  raise.current = all.raise;
  // A press on a window brings it to the front, and one beside it makes it inactive
  useEffect(() => {
    if (!shown) return;
    const onDown = (event: globalThis.PointerEvent) => {
      const target = event.target as Element;
      if (target.closest(".lab-inspector, .lab-inspector-tab")) return;
      const id = Number(target.closest<HTMLElement>(".group-window")?.dataset.id);
      if (id) raise.current(id);
      writeChoice(activeChoice, id ? "active" : "inactive");
    };
    document.addEventListener("pointerdown", onDown, true);
    return () => document.removeEventListener("pointerdown", onDown, true);
  }, [shown]);

  // ⌘B is for the active window alone, the inspector for all of them: what is set here lasts until that changes.
  const [own, setOwn] = useState<{ bar: string; hidden: Record<number, boolean> }>({ bar, hidden: {} });
  const hides = (id: number) => (own.bar === bar ? own.hidden[id] : undefined) ?? bar === "hidden";
  const toggleBar = useRef(() => {});
  toggleBar.current = () => {
    const hidden = Object.fromEntries(groups.map(({ id }) => [id, id === front ? !hides(id) : hides(id)]));
    const states = new Set(Object.values(hidden));
    if (states.size === 1) writeChoice(barChoice, states.has(true) ? "hidden" : "shown");
    setOwn({ bar: states.size > 1 ? bar : "", hidden });
  };
  useEffect(() => {
    if (!shown || !active) return;
    const onKey = (event: KeyboardEvent) => {
      if (!(event.metaKey || event.ctrlKey) || event.shiftKey || event.altKey || event.key.toLowerCase() !== "b") return;
      event.preventDefault();
      if (!event.repeat) toggleBar.current();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [active, shown]);

  // Where a window was moved to, until another size is chosen.
  const [moved, setMoved] = useState<{ size: string; boxes: Record<number, { box: Box; fills: boolean }> }>({ size, boxes: {} });
  const boxes = moved.size === size ? moved.boxes : {};
  // It opens in the first place that is free, and stays there when another one closes.
  const places = useRef(new Map<number, { index: number; count: number }>());
  places.current = new Map([...places.current].filter(([id]) => groups.some((group) => group.id === id)));
  for (const { id } of groups) {
    if (places.current.has(id)) continue;
    const taken = [...places.current.values()].map(({ index }) => index);
    places.current.set(id, { index: groups.findIndex((_, index) => !taken.includes(index)), count: groups.length });
  }
  const move = (id: number, box: Box, fills = false) =>
    setMoved((last) => ({ size, boxes: { ...(last.size === size ? last.boxes : {}), [id]: { box, fills } } }));

  return (
    <div ref={layer} className="group-windows">
      {display &&
        groups.map((group) => {
          const { W, H } = display;
          const { index, count } = places.current.get(group.id)!;
          const place = (as: Size) => placed(as, index, count, over, W, H);
          const mine = boxes[group.id];
          const fills = mine ? mine.fills : size === "fill";
          const free = mine?.box ?? place(size === "fill" ? "normal" : size);
          const box = !fills ? free : mine ? { x: 0, y: 0, w: W, h: H } : place("fill");
          return (
            <PanelGroupWindow
              key={group.id}
              group={group}
              groups={all}
              appearance={appearance}
              linked={linked}
              line={line}
              bare={hides(group.id)}
              active={active && group.id === front}
              level={order.indexOf(group.id) + 1}
              // Never out of reach: some of its bar stays on the display.
              box={{ ...box, x: fit(box.x, 80 - box.w, W - 80), y: fit(box.y, 0, H - BAR) }}
              fills={fills}
              free={free}
              onBox={(next) => move(group.id, next)}
              onFill={() => move(group.id, fills ? free : box, !fills)}
            />
          );
        })}
    </div>
  );
}

function PanelGroupWindow({
  group,
  groups,
  appearance,
  linked,
  line,
  bare,
  active,
  level,
  box,
  fills,
  free,
  onBox,
  onFill,
}: {
  group: PanelGroup;
  groups: PanelGroups;
  appearance: string;
  /** The Mission Control whose page is in the URL. */
  linked: number | undefined;
  line: string;
  /** Without its bar. */
  bare: boolean;
  active: boolean;
  level: number;
  box: Box;
  fills: boolean;
  /** Its place and size while it does not fill the display. */
  free: Box;
  onBox: (box: Box) => void;
  onFill: () => void;
}) {
  const root = useRef<HTMLElement>(null);
  const [dragging, setDragging] = useState<"move" | Edge | null>(null);
  const [menu, setMenu] = useState<{ id: number; x: number; y: number } | null>(null);
  const drag = useRef<{ what: "move" | Edge; x: number; y: number; box: Box; started: boolean } | null>(null);

  function press(event: PointerEvent) {
    if (event.button) return;
    const target = event.target as HTMLElement;
    // The window is held by its shell beside what stands in the bar, and without a bar by the top edge.
    const holds =
      target.matches(".group-window > .panel, .group-edge") ||
      (target.closest(".group-window > .panel > header") && !target.closest("button, [role=tab], [popover]"));
    const what = target.matches(".group-resize") ? (target.dataset.edge as Edge) : holds ? "move" : null;
    if (!what) return;
    drag.current = { what, x: event.clientX, y: event.clientY, box, started: false };
    // At once: its edges are thin, and the pointer may leave them with its first step.
    root.current!.setPointerCapture(event.pointerId);
  }
  function pull(event: PointerEvent) {
    // A release that never came, as one outside the browser's window, ends it too.
    if (drag.current && !event.buttons) release();
    const from = drag.current;
    if (!from) return;
    const dx = event.clientX - from.x;
    const dy = event.clientY - from.y;
    if (!from.started) {
      if (Math.hypot(dx, dy) < 3) return;
      from.started = true;
      setDragging(from.what);
      // Pulled away, a window that fills the display has its own size again, under the pointer.
      if (fills && from.what === "move") {
        const stage = root.current!.parentElement!.getBoundingClientRect();
        const share = (from.x - stage.left - from.box.x) / from.box.w;
        from.box = { ...free, x: from.x - stage.left - share * free.w, y: from.box.y };
      }
    }
    const { x, y, w, h } = from.box;
    if (from.what === "move") return onBox({ x: x + dx, y: Math.max(0, y + dy), w, h });
    const left = from.what.includes("w") ? Math.min(dx, w - MIN.w) : 0;
    const top = from.what.includes("n") ? Math.max(-y, Math.min(dy, h - MIN.h)) : 0;
    onBox({
      x: x + left,
      y: y + top,
      w: from.what.includes("e") ? Math.max(MIN.w, w + dx) : w - left,
      h: from.what.includes("s") ? Math.max(MIN.h, h + dy) : h - top,
    });
  }
  function release() {
    drag.current = null;
    setDragging(null);
  }

  const name = activePanel(group);
  return (
    <section
      ref={root}
      className="desktop group-window"
      aria-label={`${name}, panel group of ${group.panels.length}`}
      data-id={group.id}
      data-panels="separate"
      data-theme={appearance}
      data-line={line}
      data-bare={bare}
      data-active={active}
      data-dragging={dragging ?? undefined}
      style={{ left: box.x, top: box.y, width: box.w, height: box.h, zIndex: level }}
      onPointerDown={press}
      // Holding the window selects no text. A double click there fills the display, as on a title bar.
      onMouseDown={(event) => {
        if (!drag.current) return;
        event.preventDefault();
        if (event.detail !== 2 || drag.current.what !== "move") return;
        release();
        onFill();
      }}
      onPointerMove={pull}
      onPointerUp={release}
      onPointerCancel={release}
      onLostPointerCapture={release}
    >
      <DesktopTooltip />
      <div className="panel">
        <header hidden={bare}>
          <span className="group-lights">
            <button type="button" data-light="close" aria-label="Close window" onClick={() => groups.close(group.id)}>
              <svg viewBox="0 0 14 14" aria-hidden="true">
                <path d="m4.5 4.5 5 5m0-5-5 5" />
              </svg>
            </button>
            <button type="button" data-light="minimize" aria-label="Minimize">
              <svg viewBox="0 0 14 14" aria-hidden="true">
                <path d="M3.5 7h7" />
              </svg>
            </button>
            <button type="button" data-light="fill" aria-label={fills ? "Restore the size" : "Fill the display"} onClick={onFill}>
              <svg viewBox="0 0 14 14" aria-hidden="true">
                <path data-solid="" d="M4.1 8.7v-4.6h4.6zM9.9 5.3v4.6h-4.6z" />
              </svg>
            </button>
          </span>
          {/* One panel is the window's title, not a tab. */}
          {group.panels.length === 1 ? (
            <PanelTitle label={name} icon={<Icon name={panelIcons[name]} />} />
          ) : (
            <PanelTabs
              label="Panels in this window"
              tabs={group.panels.map(({ id, panel }) => ({ id, label: panel, icon: <Icon name={panelIcons[panel]} /> }))}
              active={group.active}
              onSelect={(id) => groups.select(group.id, id)}
              onClose={(id) => groups.closePanel(group.id, id)}
              onMove={(id, index) => groups.movePanel(group.id, id, index)}
              onMenu={(id, at) => setMenu({ id, ...at })}
            />
          )}
          <AddPanel panels={groupPanels} onAdd={(panel) => groups.open(panel, group.id)} />
          <div className="spacer" />
          {menu && (
            <ContextMenu
              label="Tab actions"
              at={menu}
              onClose={() => setMenu(null)}
              entries={[{ label: "Close tab", icon: "close", run: () => groups.closePanel(group.id, menu.id) }]}
            />
          )}
        </header>
        {/* Each panel has its own card and stays in it, hidden, while another one shows. In the order they were opened:
            an element that moves in the page would lose how far it was scrolled. */}
        {group.panels
          .toSorted((a, b) => a.id - b.id)
          .map(({ id, panel }) => (
            <div key={id} className="panel-body" hidden={id !== group.active}>
              <InThreadContext value={false}>
                <LabActiveContext value={id === group.active}>
                  <PanelContent panel={panel} linked={id === linked} />
                </LabActiveContext>
              </InThreadContext>
            </div>
          ))}
        {bare && <div className="group-edge" />}
      </div>
      {(["n", "s", "e", "w", "ne", "nw", "se", "sw"] as const).map((edge) => (
        <i key={edge} className="group-resize" data-edge={edge} />
      ))}
    </section>
  );
}

const ROUTE = ["view", "item", "section", "sub", "file"] as const;

/** The panel itself, the same as in a thread. `linked`: Mission Control has its page in the URL. */
function PanelContent({ panel, linked }: { panel: GroupPanel; linked: boolean }) {
  const [route, setRoute] = useState<MissionControlRoute>(() => {
    const params = new URLSearchParams(linked ? location.search : "");
    const [view, item, section, sub, file] = ROUTE.map((key) => params.get(key) ?? "") as [string, string, string, string, string];
    return { view, item, section, sub, file };
  });
  const [drafts] = useState(ownDraftStorage);
  function go(next: MissionControlRoute) {
    setRoute(next);
    if (!linked) return;
    const url = new URL(location.href);
    for (const key of ROUTE) {
      if (next[key]) url.searchParams.set(key, next[key]);
      else url.searchParams.delete(key);
    }
    history.replaceState(history.state, "", url);
  }
  if (panel === "Mission Control")
    return (
      <MissionControlPanel
        view={route.view}
        item={route.item ?? ""}
        section={route.section ?? ""}
        sub={route.sub ?? ""}
        file={route.file ?? ""}
        onRoute={go}
        board={(open) => <TaskBoard {...open} />}
      />
    );
  const Workspace = workspacePanels[panel];
  return (
    <div className="panel-workspace">
      <DraftStorageContext value={drafts}>
        <Suspense fallback={null}>
          <Workspace />
        </Suspense>
      </DraftStorageContext>
    </div>
  );
}

/** The scenes on the bare desktop, first in the inspector. */
function PanelGroupScenes({ value, onShow }: { value: string; onShow: (key: string, value: string) => void }) {
  useLabRoute(SECTION, "scene", "Scene", Object.keys(SCENES), sceneOf(value), (scene) =>
    onShow(PARAM, SCENES[scene as keyof typeof SCENES]),
  );
  useLabRoute(SECTION, "panel", "The one panel", groupPanels.map(panelSlug), value, (name) => onShow(PARAM, name));
  useLabRoute(SECTION, "theme", "Theme", ["dark", "light"], currentTheme().appearance, (theme) => onShow("theme", theme));
  return null;
}

/** `?panel-group=<panels>`: panel groups on a bare desktop. */
export function PanelGroupLab() {
  const value = new URLSearchParams(useSyncExternalStore(subscribe, () => location.search)).get(PARAM) ?? "";
  const theme = currentTheme();
  const show = (key: string, next: string, keepsPage = key !== PARAM) => {
    const url = new URL(location.href);
    url.searchParams.set(key, next);
    if (!keepsPage) for (const old of ROUTE) url.searchParams.delete(old);
    history.replaceState(history.state, "", url);
    window.dispatchEvent(new PopStateEvent("popstate"));
  };
  const all = usePanelGroups(value, (next) => show(PARAM, next, next.includes("mission-control")));
  const [first] = all.groups;
  const desktop = useChoice(desktopChoice);
  return (
    <div
      className="lab-shell group-lab"
      data-theme={theme.appearance}
      style={Object.fromEntries(Object.entries(theme.colors).map(([key, color]) => ["--native-" + key, color])) as CSSProperties}
    >
      <PanelGroupScenes value={value} onShow={show} />
      <div className="lab-stage group-display" data-desktop={desktop}>
        {!first && (
          <p>
            {value
              ? `That panel belongs to a thread. These go in a window of their own: ${groupPanels.join(", ")}.`
              : "The window closed with its last panel. A scene in the State inspector opens it again."}
          </p>
        )}
        <PanelGroupWindows over="desktop" appearance={theme.appearance} groups={all} />
      </div>
      <LabInspector appearance={theme.appearance} panel={first ? activePanel(first) : null} />
    </div>
  );
}
