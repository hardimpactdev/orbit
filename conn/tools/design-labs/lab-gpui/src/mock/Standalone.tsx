// Standalone panels: one panel in a borderless window of its own, without a thread, a tab strip or a composer.
// A mock: the lab's stage is the display, and each window on it stands for a real one. `?standalone=<panel>` shows
// them on a bare desktop, `StandaloneWindows` over the thread one was opened from.
import {
  Suspense,
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  useSyncExternalStore,
  type CSSProperties,
  type PointerEvent,
} from "react";
import { observeResize } from "../../../lab-shared/observeResize";
import { DesktopTooltip } from "./DesktopTooltip";
import { panelSlug, standalonePanels, type StandalonePanel } from "./fixtures";
import { Icon } from "./Icon";
import { LabInspector } from "./LabInspector";
import { subscribe, useLabAction, useLabChoice, useLabRoute, writeChoice, type LabChoice } from "./labState";
import { MissionControlPanel, type MissionControlRoute } from "./MissionControlPanel";
import { panelIcons, TaskBoard, workspacePanels } from "./Panel";
import { currentTheme } from "./themes";
import "./desktop.css";
import "./Standalone.css";

export interface StandaloneItem {
  readonly id: number;
  readonly panel: StandalonePanel;
}
interface Box {
  readonly x: number;
  readonly y: number;
  readonly w: number;
  readonly h: number;
}
type Edge = "n" | "s" | "e" | "w" | "ne" | "nw" | "se" | "sw";

const FRAMES = ["border", "none", "joined"] as const;
type Frame = (typeof FRAMES)[number];
const SIZES = ["small", "normal", "fill"] as const;
type Size = (typeof SIZES)[number];

const choice = (key: string, label: string, options: readonly string[]): LabChoice => ({
  kind: "choice",
  section: "Standalone",
  key,
  label,
  options,
  fallback: options[0]!,
});
const frameChoice = choice("frame", "Frame", FRAMES);
const controlsChoice = choice("controls", "Window controls", ["on hover", "shown"]);
const activeChoice = choice("window", "Window", ["active", "inactive"]);
const sizeChoice: LabChoice = { ...choice("size", "Size", SIZES), fallback: "normal" };
const sceneChoice = choice("scene", "Scene", ["one", "two"]);
const openedChoice = choice("opened", "Opened from the thread", ["none", ...standalonePanels.map(panelSlug)]);
const useChoice = ({ section, key, label, options, fallback }: LabChoice, visible = true) =>
  useLabChoice(section, key, label, options, fallback, visible);

/** The space over a window that its controls take while they show. */
const CONTROLS_ROOM: Record<Frame, number> = { border: 28, none: 32, joined: 0 };
/** What is bare along a window's top edge: the border, or what is over the panel's first container. */
const EDGE = 4;
/** As high as a panel's first bar: while the controls push the panel down, they wait until the pointer is past it. */
const BAR = 40;
const OPEN_AFTER = 150;
const CLOSE_AFTER = 250;
const MIN = { w: 360, h: 280 };

let lastId = 0;
const parse = (value: string): StandaloneItem[] =>
  value.split(",").flatMap((name) => {
    const panel = standalonePanels.find((entry) => panelSlug(entry) === name);
    return panel ? [{ id: ++lastId, panel }] : [];
  });

/** The standalone panels opened from the thread. The URL has their names, so a link opens them again. */
export function useOpenedStandalone(visible: boolean) {
  const value = useChoice(openedChoice, visible);
  const [opened, setOpened] = useState(() => ({ value, windows: parse(value) }));
  let { windows } = opened;
  if (opened.value !== value) {
    windows = parse(value);
    setOpened({ value, windows });
  }
  function change(next: StandaloneItem[]) {
    const names = next.map(({ panel }) => panelSlug(panel)).join(",") || "none";
    setOpened({ value: names, windows: next });
    writeChoice(openedChoice, names);
  }
  return {
    windows,
    open: (panel: StandalonePanel) => {
      change([...windows, { id: ++lastId, panel }]);
      writeChoice(activeChoice, "active");
    },
    close: (id: number) => change(windows.filter((item) => item.id !== id)),
  };
}

const fit = (n: number, least: number, most: number) => Math.max(least, Math.min(n, Math.max(least, most)));

/** Where a window opens on a display of `W` by `H`. */
function placed(size: Size, item: StandaloneItem, index: number, count: number, over: "desktop" | "thread", W: number, H: number): Box {
  // Two side by side: Devices is a narrow panel, the other one has the rest.
  const narrow = 420;
  if (over === "desktop" && count === 2) {
    const gap = size === "fill" ? 4 : 24;
    const outer = size === "fill" ? 0 : 24;
    const isNarrow = size === "small" || item.panel === "Devices";
    const other = size === "small" ? narrow : fit(W - narrow - gap - 2 * outer, MIN.w, size === "fill" ? W : 1000);
    const h = size === "fill" ? H : fit(size === "small" ? 640 : 720, MIN.h, H - 80);
    const w = isNarrow ? narrow : other;
    const left = size === "fill" ? 0 : Math.max(0, (W - narrow - other - gap) / 2);
    return { x: Math.round(index ? left + other + gap : left), y: Math.round((H - h) / 2), w, h };
  }
  if (size === "fill") return { x: 0, y: 0, w: W, h: H };
  // Over a thread it opens under the window's top bar, so that the tab it came from stays in sight.
  const top = over === "thread" ? 112 : 40;
  const w = fit(size === "small" ? narrow : 1000, MIN.w, W - (over === "thread" ? 96 : 48));
  const h = fit(size === "small" ? 640 : 720, MIN.h, H - top - 40);
  return {
    x: Math.round((W - w) / 2) + index * 28,
    y: (over === "thread" ? top : Math.round((H - h) / 2)) + index * 28,
    w,
    h,
  };
}

/** The windows on their display: which one is in front and active, and where each one is. */
export function StandaloneWindows({
  windows,
  onClose,
  over,
  appearance,
}: {
  windows: readonly StandaloneItem[];
  onClose: (id: number) => void;
  over: "desktop" | "thread";
  appearance: string;
}) {
  const shown = windows.length > 0;
  const frame = useChoice(frameChoice, shown || over === "desktop") as Frame;
  const controls = useChoice(controlsChoice, (shown || over === "desktop") && frame !== "joined") === "shown";
  const active = useChoice(activeChoice, shown || over === "desktop") === "active";
  const size = useChoice(sizeChoice, shown || over === "desktop") as Size;
  const layer = useRef<HTMLDivElement>(null);
  const [display, setDisplay] = useState<{ W: number; H: number }>();
  // The display is as large as the lab's stage
  useLayoutEffect(() => {
    const element = layer.current!;
    const measure = () => setDisplay({ W: element.clientWidth, H: element.clientHeight });
    measure();
    return observeResize(element, measure);
  }, []);

  // Their order, the one in front last. A new one opens in front.
  const [stack, setStack] = useState<readonly number[]>([]);
  const order = [...stack.filter((id) => windows.some((item) => item.id === id)), ...windows.map(({ id }) => id).filter((id) => !stack.includes(id))];
  if (order.length !== stack.length || order.some((id, index) => id !== stack[index])) setStack(order);
  const front = order.at(-1);
  // A press on a window brings it to the front, and one beside it makes it inactive
  useEffect(() => {
    const onDown = (event: globalThis.PointerEvent) => {
      const target = event.target as Element;
      if (target.closest(".lab-inspector, .lab-inspector-tab")) return;
      const id = Number(target.closest<HTMLElement>(".standalone")?.dataset.id);
      if (id) setStack((all) => [...all.filter((other) => other !== id), id]);
      writeChoice(activeChoice, id ? "active" : "inactive");
    };
    if (!shown) return;
    document.addEventListener("pointerdown", onDown, true);
    return () => document.removeEventListener("pointerdown", onDown, true);
  }, [shown]);
  // ⌘B hides the border of the active one and brings it back. In the lab all of them share the choice.
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (!(event.metaKey || event.ctrlKey) || event.shiftKey || event.altKey || event.key.toLowerCase() !== "b") return;
      if (!shown || !active || frame === "joined") return;
      event.preventDefault();
      writeChoice(frameChoice, frame === "border" ? "none" : "border");
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [active, frame, shown]);

  // Where a window was moved to, until another size is chosen.
  const [moved, setMoved] = useState<{ size: string; boxes: Record<number, { box?: Box; fills: boolean }> }>({ size, boxes: {} });
  const boxes = moved.size === size ? moved.boxes : {};
  const move = (id: number, next: { box?: Box; fills: boolean }) =>
    setMoved((all) => ({ size, boxes: { ...(all.size === size ? all.boxes : {}), [id]: next } }));

  return (
    <div ref={layer} className="standalone-layer" data-over={over}>
      {display &&
        windows.map((item, index) => {
          const { W, H } = display;
          const own = boxes[item.id];
          const fills = own ? own.fills : size === "fill";
          const free = own?.box ?? placed(size === "fill" ? "normal" : size, item, index, windows.length, over, W, H);
          const box = fills ? (own ? { x: 0, y: 0, w: W, h: H } : placed("fill", item, index, windows.length, over, W, H)) : free;
          return (
            <StandaloneWindow
              key={item.id}
              item={item}
              appearance={appearance}
              frame={frame}
              controls={controls}
              active={active && item.id === front}
              level={order.indexOf(item.id) + 1}
              // Never out of reach: some of its top edge stays on the display.
              box={{ ...box, x: fit(box.x, 80 - box.w, W - 80), y: fit(box.y, 0, H - BAR) }}
              fills={fills}
              free={free}
              linked={over === "desktop" && index === 0}
              onBox={(next) => move(item.id, { box: next, fills: false })}
              onFill={() => move(item.id, { box: fills ? free : box, fills: !fills })}
              onClose={() => onClose(item.id)}
            />
          );
        })}
    </div>
  );
}

function StandaloneWindow({
  item,
  appearance,
  frame,
  controls,
  active,
  level,
  box,
  fills,
  free,
  linked,
  onBox,
  onFill,
  onClose,
}: {
  item: StandaloneItem;
  appearance: string;
  frame: Frame;
  /** Keeps the window's controls in sight, to look at them. */
  controls: boolean;
  active: boolean;
  level: number;
  box: Box;
  fills: boolean;
  /** Its place and size while it does not fill the display. */
  free: Box;
  linked: boolean;
  onBox: (box: Box) => void;
  onFill: () => void;
  onClose: () => void;
}) {
  const root = useRef<HTMLElement>(null);
  const strip = useRef<HTMLDivElement>(null);
  const [hovered, setHovered] = useState(false);
  const [dragging, setDragging] = useState<"move" | Edge | null>(null);
  const timer = useRef(0);
  const waits = useRef<"open" | "close" | null>(null);
  useEffect(() => () => clearTimeout(timer.current), []);

  // The controls take the room over the window. Only what is missing there, at the display's top, the panel gives.
  const room = CONTROLS_ROOM[frame];
  const open = room > 0 && (controls || hovered);
  const up = Math.min(room, box.y);
  const push = open ? room - up : 0;

  function wait(what: "open" | "close" | null) {
    if (waits.current === what) return;
    waits.current = what;
    clearTimeout(timer.current);
    if (!what) return;
    timer.current = window.setTimeout(
      () => {
        waits.current = null;
        setHovered(what === "open");
      },
      what === "open" ? OPEN_AFTER : CLOSE_AFTER,
    );
  }
  /** The pointer rests on the top edge: the controls come. It is past them, and nothing would move under it: they go. */
  function watch(event: PointerEvent) {
    if (!room || drag.current) return;
    const y = event.clientY - root.current!.getBoundingClientRect().top;
    if (!hovered) wait(y >= 0 && y < EDGE && !event.buttons ? "open" : null);
    else if (strip.current!.querySelector(":focus-visible")) wait(null);
    else wait(y < (push ? push + BAR : EDGE) ? null : "close");
  }

  const drag = useRef<{ what: "move" | Edge; x: number; y: number; box: Box; started: boolean } | null>(null);
  /** Whether a press here takes hold of the window: its border, its controls' bar and, joined, what is bare in the
   *  panel's own bar. */
  function holds(target: Element) {
    if (target.closest(".standalone-hold")) return true;
    if (frame !== "joined" || target.closest("button, a, input, label, select, textarea, [popover]")) return false;
    // Over Mission Control's sidebar the space beside the buttons is `.mc-layout`'s own.
    const bar = target.closest(".panel-bar, .mc-bar") ?? (target.matches(".mc-layout") ? target : null);
    return !!bar && bar.getBoundingClientRect().top - root.current!.getBoundingClientRect().top < EDGE;
  }
  function press(event: PointerEvent) {
    if (event.button) return;
    const target = event.target as Element;
    const edge = (target as HTMLElement).dataset?.edge as Edge | undefined;
    const what = target.matches(".standalone-resize") ? edge! : holds(target) ? "move" : null;
    if (!what) return;
    drag.current = { what, x: event.clientX, y: event.clientY, box, started: false };
    // At once: its edges are thin, and the pointer may leave them with its first step. A button keeps its click.
    if (!target.closest("button")) root.current!.setPointerCapture(event.pointerId);
    wait(null);
  }
  function pull(event: PointerEvent) {
    // A release that never came, as one outside the browser's window, ends it too.
    if (drag.current && !event.buttons) release();
    const from = drag.current;
    if (!from) return watch(event);
    const dx = event.clientX - from.x;
    const dy = event.clientY - from.y;
    if (!from.started) {
      // A click on one of its buttons is no drag.
      if (Math.hypot(dx, dy) < 3) return;
      from.started = true;
      root.current!.setPointerCapture(event.pointerId);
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

  const lights = (
    <span className="standalone-lights standalone-hold">
      <button type="button" data-light="close" aria-label="Close" onClick={onClose}>
        <svg viewBox="0 0 12 12" aria-hidden="true">
          <path d="m3.75 3.75 4.5 4.5m0-4.5-4.5 4.5" />
        </svg>
      </button>
      <button type="button" data-light="minimize" aria-label="Minimize">
        <svg viewBox="0 0 12 12" aria-hidden="true">
          <path d="M3 6h6" />
        </svg>
      </button>
      <button type="button" data-light="fill" aria-label={fills ? "Restore the size" : "Fill the display"} onClick={onFill}>
        <svg viewBox="0 0 12 12" aria-hidden="true">
          <path data-solid="" d="M3.5 7.4v-3.9h3.9zM8.5 4.6v3.9h-3.9z" />
        </svg>
      </button>
    </span>
  );
  return (
    <section
      ref={root}
      className="desktop standalone"
      aria-label={`${item.panel}, standalone panel`}
      data-id={item.id}
      data-panels="separate"
      data-theme={appearance}
      data-frame={frame}
      data-active={active}
      data-open={open}
      data-dragging={dragging ?? undefined}
      style={
        {
          left: box.x,
          top: box.y,
          width: box.w,
          height: box.h,
          zIndex: level,
          "--up": up + "px",
          "--push": push + "px",
        } as CSSProperties
      }
      onPointerDown={press}
      // Holding the window selects no text and drags none. A double click there fills the display, as on a title bar.
      onMouseDown={(event) => {
        if (!drag.current || (event.target as Element).closest("button")) return;
        event.preventDefault();
        if (event.detail !== 2 || drag.current.what !== "move") return;
        release();
        onFill();
      }}
      onDragStart={(event) => {
        if (drag.current) event.preventDefault();
      }}
      onPointerMove={pull}
      onPointerUp={release}
      onPointerCancel={release}
      onLostPointerCapture={release}
      onPointerLeave={() => {
        if (hovered && !drag.current) wait("close");
        else if (!drag.current) wait(null);
      }}
    >
      <DesktopTooltip />
      <div className="standalone-shell standalone-hold" />
      {frame === "joined" ? (
        <div className="standalone-lead standalone-hold">{lights}</div>
      ) : (
        <div
          ref={strip}
          className="standalone-strip standalone-hold"
          // The keyboard reaches them while they are hidden, and so shows them.
          onFocus={(event) => {
            if (!event.target.matches(":focus-visible")) return;
            wait(null);
            setHovered(true);
          }}
          onBlur={(event) => {
            if (!event.currentTarget.contains(event.relatedTarget)) wait("close");
          }}
        >
          <div className="standalone-bar">
            {lights}
            <Icon name={panelIcons[item.panel]} />
            <strong>{item.panel}</strong>
          </div>
        </div>
      )}
      <div className="panel">
        <div className="panel-body">
          <PanelContent panel={item.panel} linked={linked} />
        </div>
        {frame !== "border" && <div className="standalone-edge standalone-hold" />}
      </div>
      {(["n", "s", "e", "w", "ne", "nw", "se", "sw"] as const).map((edge) => (
        <i key={edge} className="standalone-resize" data-edge={edge} />
      ))}
    </section>
  );
}

/** The panel itself, the same as in a thread. Each window has its own. */
function PanelContent({ panel, linked }: { panel: StandalonePanel; linked: boolean }) {
  const [route, setRoute] = useState<MissionControlRoute>(() => {
    const params = new URLSearchParams(linked ? location.search : "");
    const read = (key: string) => params.get(key) ?? "";
    return { view: read("view"), item: read("item"), section: read("section"), sub: read("sub"), file: read("file") };
  });
  const go = useCallback(
    (next: MissionControlRoute) => {
      setRoute(next);
      if (!linked) return;
      const url = new URL(location.href);
      for (const key of ["view", "item", "section", "sub", "file"] as const) {
        if (next[key]) url.searchParams.set(key, next[key]);
        else url.searchParams.delete(key);
      }
      history.replaceState(history.state, "", url);
    },
    [linked],
  );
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
      <Suspense fallback={null}>
        <Workspace />
      </Suspense>
    </div>
  );
}

/** `?standalone=<panel>`: standalone panels on a bare desktop. */
export function StandaloneLab() {
  const params = new URLSearchParams(useSyncExternalStore(subscribe, () => location.search));
  const theme = currentTheme();
  const name = params.get("standalone") ?? "";
  const panel = standalonePanels.find((entry) => panelSlug(entry) === name);
  const show = (key: string, value: string) => {
    const url = new URL(location.href);
    url.searchParams.set(key, value);
    if (key === "standalone") for (const old of ["view", "item", "section", "sub", "file"]) url.searchParams.delete(old);
    history.replaceState(history.state, "", url);
    window.dispatchEvent(new PopStateEvent("popstate"));
  };
  useLabRoute("Standalone", "panel", "Panel", standalonePanels.map(panelSlug), name, (value) => show("standalone", value));
  const scene = useChoice(sceneChoice);
  useLabRoute("Standalone", "theme", "Theme", ["dark", "light"], theme.appearance, (value) => show("theme", value));
  // The second one is Devices, or Mission Control beside Devices.
  const wanted = !panel ? "" : scene === "two" ? `${name},${panelSlug(panel === "Devices" ? "Mission Control" : "Devices")}` : name;
  const [state, setState] = useState(() => ({ wanted, windows: parse(wanted) }));
  let { windows } = state;
  if (state.wanted !== wanted) {
    windows = parse(wanted);
    setState({ wanted, windows });
  }
  useLabAction("Standalone", "reopen", "Open again", () => setState({ wanted, windows: parse(wanted) }), "Opens the windows as they were at first");
  return (
    <div
      className="lab-shell standalone-lab"
      data-theme={theme.appearance}
      style={Object.fromEntries(Object.entries(theme.colors).map(([key, value]) => ["--native-" + key, value])) as CSSProperties}
    >
      <div className="lab-stage standalone-display">
        {!windows.length && (
          <p>
            {panel
              ? "Closed. “Open again” in the State inspector brings it back."
              : `This panel does not open standalone. These do: ${standalonePanels.join(", ")}.`}
          </p>
        )}
        <StandaloneWindows
          over="desktop"
          appearance={theme.appearance}
          windows={windows}
          onClose={(id) => setState({ wanted, windows: windows.filter((item) => item.id !== id) })}
        />
      </div>
      <LabInspector appearance={theme.appearance} panel={panel ?? null} />
    </div>
  );
}
