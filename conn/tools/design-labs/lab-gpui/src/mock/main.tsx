import {
  Fragment,
  lazy,
  Suspense,
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type CSSProperties,
} from "react";
import { createRoot } from "react-dom/client";
import { LabInspector } from "./LabInspector";
import { observeResize } from "../../../lab-shared/observeResize";
import { Settings, settingsPages } from "./Settings";
import { PanelBar, PanelBarButton, PanelBarGroup, PanelBarSearch } from "./PanelBar";
import { ShellDivider } from "./ShellDivider";
import "./ThreadTools.css";
import { RowStatusBadge, goalBadge, rowStatus } from "./RowStatusBadge";
import { GoalStrip, useGoalState } from "./GoalStrip";
import { useAnnotations } from "./AnnotationTray";
import { NODE_CONVERSATION } from "./nodeConversation";
import { useLabChoice, writeChoice, type LabChoice } from "./labState";
import { currentTheme } from "./themes";
import {
  ImageAttachments,
  ImageLayoutExamples,
  ImageMessage,
  sampleImages,
  type SampleImage,
} from "./ImageAttachments";
import { Composer } from "./Composer";
import { DesktopTooltip } from "./DesktopTooltip";
import { ThreadHoverCard } from "./ThreadHoverCard";
import { Icon, Tool } from "./Icon";
import { SidePanel } from "./Panel";
import { PanelGroupLab, PanelGroupWindows, ThreadPanelGroupScenes, useThreadPanelGroups } from "./PanelGroup";
import { LabProjectContext } from "./LabProjectContext";
import { ThreadDetails } from "./ThreadDetails";
import {
  QUEUED_FIXTURE,
  QueueTray,
  type ForcedHover,
  type PendingSend,
  type QueuedMessage,
} from "./QueueTray";
import { walkthroughReveal, type FileLocation, type FileSelection } from "./FilesPanel";
import {
  comparisonThreads,
  subagentThreads,
  delegationThread,
  defaultThread,
  filesThread,
  imageGallery,
  panels,
  panelSlug,
  queueThread,
  backgroundThread,
  layoutShiftDraft,
  layoutShiftThread,
  tasks,
  type Panel,
} from "./fixtures";
import { BackgroundWorkFeed } from "./BackgroundWork";
import "./desktop.css";

const ThreadCardFeed = lazy(() => import("./ThreadCardFeed"));
const TerminalPanel = lazy(async () => ({ default: (await import("./TerminalPanel")).TerminalPanel }));
const DesktopRequestDock = lazy(async () => ({
  default: (await import("./ThreadCardFeed")).DesktopRequestDock,
}));
const ChatLayoutShift = lazy(() => import("./ChatLayoutShift"));

interface PanelLocation {
  /** Mission Control's open section. */
  view?: string;
  item?: string;
  section?: string;
  /** One level under an item's section. */
  sub?: string;
  file?: string;
  start?: number;
  end?: number;
  details?: boolean;
}
// What a link can open besides a thread and a panel.
const settingsChoice: LabChoice = {
  kind: "choice",
  section: "Shell",
  key: "settings",
  label: "Settings",
  options: ["closed", ...settingsPages],
  fallback: "closed",
};
const drawerChoice: LabChoice = {
  kind: "choice",
  section: "Shell",
  key: "terminalDrawer",
  label: "Terminal drawer",
  options: ["closed", "open"],
  fallback: "closed",
};
/** Hidden from the start in a narrow window, where the list lies over the thread. */
const threadListChoice: LabChoice = {
  kind: "choice",
  section: "Shell",
  key: "threadList",
  label: "Thread list",
  options: ["shown", "hidden"],
  fallback: innerWidth >= 760 ? "shown" : "hidden",
};
const useChoice = ({ section, key, label, options, fallback }: LabChoice) =>
  useLabChoice(section, key, label, options, fallback);

const allThreads = [...comparisonThreads, ...subagentThreads];

function readRoute() {
  const url = new URL(location.href);
  const params = url.searchParams;
  const id = params.get("thread") ?? url.hash.split("/").pop();
  const panel = panels.find((p) => panelSlug(p) === params.get("panel")?.toLowerCase()) ?? null;
  const file = params.get("file") ?? "";
  const start = Math.max(1, Number.parseInt(params.get("start") ?? "", 10) || 1);
  const end = Math.max(start, Number.parseInt(params.get("end") ?? "", 10) || start);
  return {
    thread: allThreads.find((t) => t.id === id) ?? delegationThread,
    panel,
    view: params.get("view") ?? "",
    item: params.get("item") ?? "",
    section: params.get("section") ?? "",
    sub: params.get("sub") ?? "",
    file,
    details: params.get("details") === "1",
    reveal: panel === "Files" && file ? { path: file, start, end } : undefined,
  };
}
function panelUrl(id: string, panel: Panel | null, location: PanelLocation = {}) {
  const url = new URL(window.location.href);
  url.searchParams.delete("thread");
  url.hash = "/environment-render/" + id;
  url.searchParams.set("panel", panel ? panelSlug(panel) : "none");
  for (const key of ["view", "item", "section", "sub", "file", "start", "end", "details"] as const) {
    const value = location[key];
    if (value) url.searchParams.set(key, value === true ? "1" : String(value));
    else url.searchParams.delete(key);
  }
  return url;
}
/** `?queue=N` queued rows (the queue thread defaults to 2), `?pending=sending|offline`. */
function readQueue(threadId: string): { rows: QueuedMessage[]; pending: PendingSend[] } {
  const params = new URLSearchParams(location.search);
  const count = Number.parseInt(params.get("queue") ?? "", 10);
  const rows = Array.from(
    { length: Number.isNaN(count) ? (threadId === queueThread.id ? 2 : 0) : Math.max(0, count) },
    (_, i) => ({ id: "queued-" + (i + 1), text: QUEUED_FIXTURE[i % QUEUED_FIXTURE.length]! }),
  );
  const state = params.get("pending");
  const pending: PendingSend[] =
    state === "sending" || state === "offline"
      ? [
          {
            id: "pending-1",
            text: "Also check the Database panel in light mode.",
            status: state === "offline" ? "Waiting for connection" : "Sending…",
          },
        ]
      : [];
  return { rows, pending };
}
/** `?queue-hover=2` hovers the second row; `2:steer|remove|more` hovers its button, `2:menu`
 * opens its ⋯ menu. */
function readForcedHover(): ForcedHover | undefined {
  const [row, part] = (new URLSearchParams(location.search).get("queue-hover") ?? "").split(":");
  const index = Number.parseInt(row ?? "", 10);
  if (!index) return undefined;
  return part === "menu"
    ? { row: index, button: "more", menu: true }
    : {
        row: index,
        button: part === "steer" || part === "remove" || part === "more" ? part : undefined,
      };
}
const locationLabel = (range: FileLocation) =>
  range.path + "#L" + range.start + (range.end !== range.start ? "–L" + range.end : "");

function ProjectMark({ name }: { name: string }) {
  return (
    <span aria-hidden="true" className={"mark mark-" + name.replaceAll(" ", "-")}>
      {name === "conn"
        ? "CN"
        : name === "orbit"
          ? "OR"
          : name === "No project"
            ? "GL"
            : name === "Conn - Dev"
              ? "CD"
              : "AS"}
    </span>
  );
}
function DesktopLab() {
  const [sidebarWidth, setSidebarWidth] = useState(253.3671875);
  const [panelWidth, setPanelWidth] = useState(600);
  const settingsPage = useChoice(settingsChoice);
  const appearanceMenu = settingsPage !== settingsChoice.fallback;
  const setAppearanceMenu = (open: boolean) => writeChoice(settingsChoice, open ? "Appearance" : settingsChoice.fallback);
  const [expanded, setExpanded] = useState(false);
  const [route, setRoute] = useState(readRoute);
  const { thread, panel, details } = route;
  const [draftSelections, setDraftSelections] = useState<Record<string, FileSelection[]>>({});
  const selections = draftSelections[thread.id] ?? [];
  const [query, setQuery] = useState("");
  const [project, setProject] = useState("");
  const [projectFromRail, setProjectFromRail] = useState(false);
  const [filter, setFilter] = useState(false);
  const sidebar = useChoice(threadListChoice) === "shown";
  const setSidebar = (shown: boolean) => writeChoice(threadListChoice, shown ? "shown" : "hidden");
  const terminal = useChoice(drawerChoice) === "open";
  const setTerminal = (open: boolean) => writeChoice(drawerChoice, open ? "open" : "closed");
  // The right panel's size lives in the URL. Mission Control opens maximized, every other panel does not.
  const panelSize: LabChoice = {
    kind: "choice",
    section: "Shell",
    key: "panel",
    label: "Right panel",
    options: ["normal", "maximized"],
    fallback: panel === "Mission Control" ? "maximized" : "normal",
  };
  const maxPanel =
    useLabChoice(panelSize.section, panelSize.key, panelSize.label, panelSize.options, panelSize.fallback, !!panel) ===
    "maximized";
  // Panel groups with panels opened from this thread. Their windows lie over this one.
  const panelGroups = useThreadPanelGroups();
  const [theme, setTheme] = useState(currentTheme);
  const [opaque, setOpaque] = useState(false);
  const [context, setContext] = useState(false);
  const [resizing, setResizing] = useState(false);
  const nextMessage = useRef(0);
  const stage = new URLSearchParams(location.search).get("stage");
  const draftExample = stage === "composer";
  // `?stage=general`: a new General thread's draft (GPUI `render_draft_hero`).
  const generalDraft = stage === "general";
  const [draftImages, setDraftImages] = useState<SampleImage[]>(() =>
    draftExample ? sampleImages : [],
  );
  const gallery = thread.id === imageGallery.id;
  const isLayoutShift = thread.id === layoutShiftThread.id;
  const [layoutShiftRunning, setLayoutShiftRunning] = useState(false);
  const [layoutShiftComposerKey, setLayoutShiftComposerKey] = useState(0);
  const layoutShiftSendRef = useRef<((text: string) => void) | null>(null);
  const layoutShiftStopRef = useRef<(() => void) | null>(null);
  const resetLayoutShiftComposer = useCallback(() => setLayoutShiftComposerKey((n) => n + 1), []);
  const [sent, setSent] = useState<
    Record<
      string,
      { id: string; text: string; images: SampleImage[]; selections: FileSelection[] }[]
    >
  >({});
  const [queues, setQueues] = useState<Record<string, QueuedMessage[]>>({});
  const [editingQueued, setEditingQueued] = useState<{ id: string; text: string }>();
  const fixtureQueue = readQueue(thread.id);
  // Annotations wait in the same pile as queued messages; the inspector's count keys the pile.
  const annotations = useAnnotations(thread.id);
  const queueKey = thread.id + ":" + annotations.count;
  const queue = queues[queueKey] ?? [...fixtureQueue.rows, ...annotations.rows];
  const running =
    queue.some((row) => row.kind !== "annotation") || fixtureQueue.pending.length > 0;
  function setQueue(next: QueuedMessage[]) {
    setQueues((all) => ({ ...all, [queueKey]: next }));
  }
  function moveQueuedTo(id: string, index: number) {
    const from = queue.findIndex((row) => row.id === id);
    if (from < 0 || from === index) return;
    const next = [...queue];
    next.splice(index, 0, next.splice(from, 1)[0]!);
    setQueue(next);
  }
  function moveQueued(id: string, step: -1 | 1) {
    const from = queue.findIndex((row) => row.id === id);
    const to = from + step;
    if (from < 0 || to < 0 || to >= queue.length) return;
    const next = [...queue];
    next.splice(to, 0, next.splice(from, 1)[0]!);
    setQueue(next);
  }
  function send(text: string, images: SampleImage[], sentSelections: FileSelection[]) {
    const id = String(++nextMessage.current);
    setSent((current) => ({
      ...current,
      [thread.id]: [
        ...(current[thread.id] ?? []),
        { id, text, images, selections: sentSelections },
      ],
    }));
  }
  const end = useRef<HTMLDivElement>(null);
  const desktopRef = useRef<HTMLDivElement>(null);
  /** The right panel's width as the seam drags it, held to what the layout shows (GPUI
   *  `drag_right_panel_width`): at most 70% of the window, 1000px (`--dock`'s cap) and what leaves
   *  the thread `--thread-min`, so the stored width never runs past the drawn one. */
  function clampPanelWidth(wanted: number) {
    const desktop = desktopRef.current;
    const card = desktop?.querySelector<HTMLElement>(":scope > .conversation > .chat-card");
    const side = desktop?.querySelector<HTMLElement>(":scope > .panel");
    let max = Math.min(1000, innerWidth * 0.7);
    if (desktop && card && side) {
      const threadMin = Number.parseFloat(getComputedStyle(desktop).getPropertyValue("--thread-min")) || 0;
      const room = card.getBoundingClientRect().width + side.getBoundingClientRect().width;
      max = Math.min(max, room - threadMin);
    }
    // Below its own 360px the panel takes only what the thread leaves.
    return Math.max(Math.min(360, max), Math.min(wanted, max));
  }
  const timeline = useRef<HTMLDivElement>(null);
  const chatDock = useRef<HTMLDivElement>(null);
  const threadListRef = useRef<HTMLDivElement>(null);
  const extra = sent[thread.id];
  // Keep the scroll clearance in sync with the overlaid dock
  useLayoutEffect(() => {
    const scroll = timeline.current;
    const dock = chatDock.current;
    if (!scroll || !dock) return;
    const measure = () => {
      const atEnd = scroll.scrollHeight - scroll.clientHeight - scroll.scrollTop <= 1;
      scroll.style.setProperty("--chat-dock-height", `${dock.offsetHeight}px`);
      if (atEnd) scroll.scrollTop = scroll.scrollHeight;
    };
    measure();
    return observeResize(dock, measure);
  }, []);
  // Synchronize the fixture with browser history.
  useEffect(() => {
    const sync = () => {
      setRoute(readRoute());
      setTheme(currentTheme());
    };
    window.addEventListener("popstate", sync);
    window.addEventListener("hashchange", sync);
    return () => {
      window.removeEventListener("popstate", sync);
      window.removeEventListener("hashchange", sync);
    };
  }, []);
  // Scroll the timeline DOM to the submitted message.
  useEffect(() => {
    if (extra?.length) end.current?.scrollIntoView({ block: "nearest" });
  }, [extra]);
  function navigate(id: string, nextPanel: Panel | null, next: PanelLocation = {}) {
    const url = panelUrl(id, nextPanel, next);
    if (url.href !== window.location.href) history.pushState(null, "", url);
    setRoute(readRoute());
  }
  function selectTask(id: number | null) {
    navigate(thread.id, "Tasks", { item: id === null ? "" : String(id) });
  }
  function selectPr(id: string | null) {
    navigate(thread.id, "Pull requests", { item: id ?? "" });
  }
  function setDetails(open: boolean) {
    navigate(thread.id, panel, {
      view: route.view,
      item: route.item,
      section: route.section,
      sub: route.sub,
      file: route.file,
      ...(route.reveal ? { start: route.reveal.start, end: route.reveal.end } : {}),
      details: open,
    });
  }
  function addSelection(selection: FileSelection) {
    setDraftSelections((all) => {
      const previous = all[thread.id] ?? [];
      return {
        ...all,
        [thread.id]: [
          ...previous.filter(
            (s) =>
              s.path !== selection.path || s.start !== selection.start || s.end !== selection.end,
          ),
          selection,
        ],
      };
    });
  }
  function sourceLink(range: FileLocation) {
    const next = { file: range.path, start: range.start, end: range.end };
    return (
      <a
        className="source-reference"
        aria-label={"Open " + locationLabel(range)}
        href={panelUrl(thread.id, "Files", next).href}
        onClick={(event) => {
          if (event.button || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey)
            return;
          event.preventDefault();
          navigate(thread.id, "Files", next);
        }}
      >
        <Icon name="file-code" />
        {locationLabel(range).split("/").at(-1)}
      </a>
    );
  }
  function chooseTheme(id: string) {
    const url = new URL(location.href);
    url.searchParams.set("theme", id);
    history.replaceState(null, "", url);
    setTheme(currentTheme());
  }
  const palette = theme.colors;
  const style = Object.fromEntries(
    Object.entries(palette).map(([key, value]) => ["--native-" + key, value]),
  ) as CSSProperties;
  Object.assign(style, {
    "--gallery-columns": new URLSearchParams(location.search).get("columns") === "3" ? 3 : 4,
    "--sidebar-width": sidebarWidth + "px",
    "--panel-width": panelWidth + "px",
  });
  // A subagent's breadcrumb puts its parent thread in front of its own title.
  const parentThread = thread.parentId
    ? comparisonThreads.find((t) => t.id === thread.parentId)
    : undefined;
  // Lab: frame the desktop window inside a 24px abstract-wallpaper stage to inspect outer corner radii.
  const windowFrame =
    useLabChoice("Shell", "frame", "Window frame", ["framed", "full"]) === "full"
      ? "full"
      : "framed";
  // Lab: separate panels on the outer shell, against the joined columns the Mac app draws today.
  const shellPanels =
    useLabChoice("Shell", "panels", "Panels", ["separate", "current"]) === "current"
      ? "current"
      : "separate";
  // Lab: the space between the separate panels: the outer inset's 4px, or the former 2px.
  const narrowGap =
    useLabChoice("Shell", "panelGap", "Panel gap", ["4px", "2px"], "4px", shellPanels === "separate") === "2px" &&
    shellPanels === "separate";
  // Lab: the separate panels' radius on all four corners: concentric with the window (14px), or 24px.
  const rawPanelCorners = useLabChoice(
    "Shell",
    "panelCorners",
    "Panel corners",
    ["14px", "24px"],
    "14px",
    shellPanels === "separate",
  );
  const wideCorners = shellPanels === "separate" && rawPanelCorners === "24px";
  // Lab: the thread list's search and tools on the outer shell above its card, or in the card's top.
  const threadTools =
    useLabChoice("Shell", "threadTools", "Thread tools", ["outside", "inside"], "outside", shellPanels === "separate") ===
      "outside" && shellPanels === "separate"
      ? "outside"
      : "inside";
  const pinHoverCard =
    useLabChoice("Shell", "pinHoverCard", "Pin hover card", ["off", "on"], "off") === "on";
  // Lab: compare hiding the 54px far-left workspace rail (moving Settings into the sidebar header) against the current shell.
  const sideRail =
    useLabChoice("Shell", "rail", "Side rail", ["hidden", "current"]) === "current"
      ? "current"
      : "hidden";
  const railHidden = sideRail === "hidden";
  const sidebarMinWidth = railHidden ? 180 : 153;
  const sidebarMainMin = railHidden ? 640 : 694;
  /** The sidebar's width as its seam drags it, held to `--side-col`'s limits in `desktop.css`. */
  function clampSidebarWidth(wanted: number) {
    const desktop = desktopRef.current;
    if (!desktop) return wanted;
    const gap = Number.parseFloat(getComputedStyle(desktop).getPropertyValue("--panel-gap")) || 0;
    const max = Math.min(420, desktop.clientWidth - sidebarMainMin - gap);
    return Math.max(sidebarMinWidth, Math.min(wanted, max));
  }
  // Bypass a workspace selection made from the rail when the rail is hidden so the list cannot stay stranded.
  const activeProject = railHidden && projectFromRail ? "" : project;
  // Lab: the whole server drops; every row shows the red bolt.
  const server = useLabChoice("Sidebar", "server", "Server", ["connected", "disconnected"]);
  // The open thread's goal (State inspector › Goal): its row shows the goal's state.
  const openGoal = useGoalState(thread.id, thread.status === "goal");
  const matched = comparisonThreads.filter(
    (t) =>
      (!activeProject || t.project === activeProject) &&
      (t.title + " " + t.project + " " + t.branch).toLowerCase().includes(query.toLowerCase()),
  );
  const projectMenu = filter && (
    <div className="menu">
      {["", "conn", "apps", "orbit"].map((p) => (
        <button
          key={p}
          onClick={() => {
            setProject(p);
            setProjectFromRail(false);
            setFilter(false);
          }}
        >
          {p || "All projects"}
          {p === activeProject && <Icon name="check" />}
        </button>
      ))}
    </div>
  );
  return (
    <div className="lab-shell" data-frame={windowFrame} data-theme={theme.appearance} style={style}>
    <div className="lab-stage">
    <div
      ref={desktopRef}
      className="desktop"
      data-theme={theme.appearance}
      data-opaque={opaque}
      data-sidebar={sidebar}
      data-panel={!!panel}
      data-max-panel={!!panel && maxPanel}
      data-panels={shellPanels}
      data-thread-tools={threadTools}
      data-rail={sideRail}
      style={
        {
          ...(narrowGap && { "--panel-gap": "2px" }),
          ...(wideCorners && { "--shell-radius": "24px" }),
        } as CSSProperties
      }
    >
      <DesktopTooltip />
      <ThreadHoverCard
        threads={allThreads}
        threadListRef={threadListRef}
        activeThreadId={thread.id}
        sidebarOpen={sidebar}
        suppressed={appearanceMenu || filter || details || resizing || !sidebar}
        pinnedSuppressed={appearanceMenu || !sidebar}
        pinned={pinHoverCard}
        dismissKey={`${thread.id}|${panel ?? ""}|${details ? "1" : "0"}|${query}|${activeProject}|${sideRail}|${windowFrame}`}
        renderProjectIcon={(item) =>
          item.mark ? <Icon name={item.mark} /> : <ProjectMark name={item.project} />
        }
      />
      <div className="traffic" aria-hidden="true">
        <i />
        <i />
        <i />
      </div>
      {sidebar && !railHidden && (
        <nav className="rail" aria-label="Workspaces">
          <Tool
            icon="layers"
            label="All projects"
            aria-pressed={!project}
            onClick={() => {
              setProject("");
              setProjectFromRail(false);
            }}
          />
          {["orbit", "conn"].map((p) => (
            <button
              key={p}
              className="tool"
              data-tip={p}
              aria-label={p + " workspace"}
              aria-pressed={project === p}
              onClick={() => {
                const next = project === p ? "" : p;
                setProject(next);
                setProjectFromRail(next !== "");
              }}
            >
              <Icon name={p === "orbit" ? "orbit" : "conn-mark"} />
            </button>
          ))}
          <span className="rail-static">
            <Icon name="add" />
          </span>
          <div className="spacer" />
          <Tool
            icon="chart"
            label="Tasks & usage"
            aria-pressed={panel === "Tasks"}
            onClick={() => navigate(thread.id, panel === "Tasks" ? null : "Tasks")}
          />
          <Tool
            icon="pull-request"
            label="Pull requests"
            aria-pressed={panel === "Pull requests"}
            onClick={() => navigate(thread.id, panel === "Pull requests" ? null : "Pull requests")}
          />
          <div className="rail-settings">
            <Tool
              icon="settings"
              label="Settings"
              aria-expanded={appearanceMenu}
              onClick={() => setAppearanceMenu(!appearanceMenu)}
            />
          </div>
        </nav>
      )}
      {sidebar && (
        <aside className="sidebar" aria-label="Threads">
          <header>
            <Tool label="Hide sidebar" icon="sidebar-left" onClick={() => setSidebar(false)} />
            {railHidden && (
              <Tool
                icon="settings"
                label="Settings"
                aria-expanded={appearanceMenu}
                onClick={() => setAppearanceMenu(!appearanceMenu)}
              />
            )}
          </header>
          {threadTools === "outside" ? (
            <PanelBar label="Thread tools" className="thread-bar">
              <PanelBarSearch label="Search threads" placeholder="Search" value={query} onChange={setQuery} />
              <PanelBarGroup>
                <span className="thread-filter">
                  <PanelBarButton
                    icon="filter"
                    label="Filter by project"
                    aria-expanded={filter}
                    onClick={() => setFilter(!filter)}
                  />
                  {projectMenu}
                </span>
                <PanelBarButton icon="compose" label="New thread" />
              </PanelBarGroup>
            </PanelBar>
          ) : (
            <div className="search-row">
              <label className="search">
                <Icon name="search" />
                <input
                  aria-label="Search threads"
                  placeholder="Search"
                  value={query}
                  onChange={(e) => setQuery(e.target.value)}
                />
              </label>
              <span className="search-actions">
                <Tool
                  icon="filter"
                  label="Filter by project"
                  aria-expanded={filter}
                  onClick={() => setFilter(!filter)}
                />
                <Tool icon="compose" label="New thread" />
              </span>
              {projectMenu}
            </div>
          )}
          <div className="thread-list" ref={threadListRef}>
            {matched.map((t, index) => {
              // Idle subagents stay out of the list: only working or waiting ones show.
              const active = (t.subagents ?? []).filter((a) => a.status !== "idle");
              const open = (id: string) => {
                navigate(id, panel);
                if (innerWidth < 760) setSidebar(false);
              };
              return (
                <Fragment key={t.id}>
                <div className="thread-group">
                  <button
                    className="thread-row"
                    data-hover-thread-id={t.id}
                    aria-current={t.id === thread.id ? "page" : undefined}
                    onClick={() => open(t.id)}
                  >
                    <span className="mark-wrap">
                      {t.mark ? <Icon name={t.mark} /> : <ProjectMark name={t.project} />}
                      {(() => {
                        const status = rowStatus(
                          t,
                          active,
                          server === "disconnected",
                          t.id === thread.id ? goalBadge(openGoal) : undefined,
                        );
                        return status && <RowStatusBadge status={status} />;
                      })()}
                    </span>
                    <span className="row-copy">
                      <span className="row-title">
                        <strong>{t.title}</strong>
                        {t.pinned && (
                          <span className="pin-indicator" title="Unpin thread">
                            <Icon name="pin" />
                            <Icon name="unpin" />
                          </span>
                        )}
                      </span>
                    </span>
                  </button>
                  {active.map((a) => (
                    <button
                      className="subagent"
                      key={a.id}
                      data-hover-thread-id={a.id}
                      aria-current={a.id === thread.id ? "page" : undefined}
                      onClick={() => open(a.id)}
                    >
                      <span className="subagent-mark">
                        <Icon name={a.provider} />
                        <RowStatusBadge
                          status={
                            server === "disconnected" || t.disconnected
                              ? "disconnected"
                              : a.status === "working"
                                ? "working"
                                : "waiting"
                          }
                          title={
                            server === "disconnected" || t.disconnected
                              ? "Disconnected"
                              : a.status === "working"
                                ? "Working"
                                : "Waiting on another subagent"
                          }
                        />
                      </span>
                      <span className="subagent-title">{a.title}</span>
                    </button>
                  ))}
                </div>
                {/* pinned-divider: a hairline between the Pinned and Active groups. */}
                {t.pinned && !matched[index + 1]?.pinned && matched.length > index + 1 && (
                  <div className="pinned-divider" role="separator" />
                )}
                </Fragment>
              );
            })}
            {!matched.length && <p className="empty">No matching threads</p>}
          </div>
          <Seam
            label="Resize sidebar"
            width={sidebarWidth}
            clamp={clampSidebarWidth}
            onWidth={setSidebarWidth}
            onDraggingChange={setResizing}
          />
          <ShellDivider />
        </aside>
      )}
      <main className="conversation">
        <header>
          {!sidebar &&
            (railHidden ? (
              <span className="header-leading-actions">
                <Tool icon="sidebar-left" label="Show sidebar" onClick={() => setSidebar(true)} />
                <Tool
                  icon="settings"
                  label="Settings"
                  aria-expanded={appearanceMenu}
                  onClick={() => setAppearanceMenu(!appearanceMenu)}
                />
              </span>
            ) : (
              <Tool icon="sidebar-left" label="Show sidebar" onClick={() => setSidebar(true)} />
            ))}
          <Icon name="folder" />
          <span className="project-name">{thread.project}</span>
          <span className="slash">/</span>
          {parentThread && (
            <>
              <button
                className="parent-crumb"
                title={parentThread.title}
                onClick={() => navigate(parentThread.id, panel)}
              >
                {parentThread.title}
              </button>
              <span className="slash">/</span>
            </>
          )}
          <strong className="title">{thread.title}</strong>
          <div className="spacer" />
          <span className="header-actions">
            <Tool
              label="Toggle thread details"
              icon="panel-menu"
              aria-pressed={details}
              onClick={() => setDetails(!details)}
            />
            <Tool
              label="Toggle terminal"
              icon="panel-bottom"
              aria-pressed={terminal}
              onClick={() => setTerminal(!terminal)}
            />
            <Tool
              label="Toggle right panel"
              icon="sidebar-right"
              aria-pressed={!!panel}
              onClick={() => navigate(thread.id, panel ? null : "Tasks")}
            />
          </span>
        </header>
        {details && (
          <ThreadDetails
            key={thread.id}
            thread={thread}
            onClose={() => setDetails(false)}
            onOpenPr={selectPr}
            onOpenTask={selectTask}
            onOpenFiles={() => navigate(thread.id, "Files")}
          />
        )}
        <article className="chat-card">
          <div className="chat-thread" data-hero={generalDraft || undefined}>
            <div className="timeline" ref={timeline}>
              {generalDraft && <h1 className="draft-heading">What should we work on?</h1>}
              <div
                className={"messages" + (isLayoutShift ? " messages-layout-shift" : "")}
                hidden={generalDraft}
              >
                {isLayoutShift ? (
                  <Suspense fallback={null}>
                    <ChatLayoutShift
                      scrollRef={timeline}
                      dockRef={chatDock}
                      sendHandlerRef={layoutShiftSendRef}
                      stopHandlerRef={layoutShiftStopRef}
                      onRunningChange={setLayoutShiftRunning}
                      onResetComposer={resetLayoutShiftComposer}
                    />
                  </Suspense>
                ) : thread.id === "delegation-smoke" ? (
                  <>
                    <button
                      className="agent-line"
                      aria-expanded={expanded}
                      onClick={() => setExpanded(!expanded)}
                    >
                      <Icon name="agent" />
                      <strong>Agent</strong>
                      <span>{thread.prompt}</span>
                      <Icon name="chevron-right" />
                    </button>
                    {expanded && <p>{thread.prompt}</p>}
                    <div className="worked">
                      Worked for 9.3s <Icon name="chevron-right" />
                    </div>
                  </>
                ) : thread.id === "stalled-threads" ? (
                  <Suspense fallback={null}>
                    <ThreadCardFeed theme={theme} onOpenTask={selectTask} />
                  </Suspense>
                ) : thread.id === queueThread.id ? (
                  <>
                    <p className="bubble">{thread.prompt}</p>
                    <div className="worked">
                      Working for 12s <Icon name="chevron-right" />
                    </div>
                  </>
                ) : thread.id === "image-layouts" ? (
                  <ImageLayoutExamples />
                ) : gallery ? (
                  !draftExample && <ImageMessage images={sampleImages} text={thread.prompt} />
                ) : (
                  <p className="bubble">{thread.prompt}</p>
                )}
                {thread.reply && <p className="assistant-reply">{thread.reply}</p>}
                {thread.id === "node" &&
                  NODE_CONVERSATION.map((m, i) =>
                    m.role === "user" ? (
                      <p key={i} className="bubble">
                        {m.text}
                      </p>
                    ) : (
                      <p key={i} className="assistant-reply">
                        {m.text}
                      </p>
                    ),
                  )}
                {thread.id === backgroundThread.id && <BackgroundWorkFeed />}
                {thread.id === filesThread.id && sourceLink(walkthroughReveal)}
                {thread.id === "image-attachments" && (
                  <p>
                    <a href="/image-preview/index.html">Open image preview</a>
                  </p>
                )}
                {thread.id === defaultThread.id && (
                  <>
                    <div className="task-receipts">
                      {tasks.map((t) => (
                        <button key={t.id} onClick={() => selectTask(t.id)}>
                          <span>
                            <Icon name="checklist" />
                            <strong>{t.title}</strong>
                            <i className={t.status === "Working" ? "working" : "review"} />
                          </span>
                          <small>
                            conn · #{t.id} · node-1 <em>#{t.pr}</em>
                          </small>
                        </button>
                      ))}
                    </div>
                    <p>Both tasks are in Orbit. Open one to follow its subtasks.</p>
                  </>
                )}

                {extra?.map((msg) => (
                  <div key={msg.id} className="user-message">
                    {msg.selections.map((selection) => (
                      <div key={locationLabel(selection)} className="sent-code-reference">
                        {sourceLink(selection)}
                        <details>
                          <summary>Selected code</summary>
                          <pre>{selection.text}</pre>
                        </details>
                      </div>
                    ))}
                    {msg.images?.length ? (
                      <ImageMessage images={msg.images} text={msg.text} />
                    ) : (
                      msg.text && <p className="bubble">{msg.text}</p>
                    )}
                  </div>
                ))}
                <div className="timeline-end" ref={end} />
              </div>
            </div>
            <div className="chat-dock" ref={chatDock}>
              <Composer
                key={
                  thread.id +
                  ":" +
                  (editingQueued?.id ?? "") +
                  (isLayoutShift ? ":" + layoutShiftComposerKey : "")
                }
                agentSmoke={thread.id === "delegation-smoke"}
                running={isLayoutShift ? layoutShiftRunning : running}
                editing={editingQueued}
                defaultDraft={isLayoutShift ? layoutShiftDraft : undefined}
                onStop={isLayoutShift ? () => layoutShiftStopRef.current?.() : undefined}
                belowPrompt={<GoalStrip threadId={thread.id} hasGoal={thread.status === "goal"} />}
                abovePrompt={
                  <>
                  {thread.id === "stalled-threads" ? (
                    <Suspense fallback={null}>
                      <DesktopRequestDock theme={theme} />
                    </Suspense>
                  ) : (
                    <QueueTray
                      rows={queue}
                      pending={fixtureQueue.pending}
                      onMoveTo={moveQueuedTo}
                      forced={readForcedHover()}
                      editing={editingQueued?.id}
                      onSteer={(id) => {
                        const row = queue.find((r) => r.id === id);
                        setQueue(queue.filter((r) => r.id !== id));
                        if (row) send(row.text, [], []);
                      }}
                      onRemove={(id) => setQueue(queue.filter((r) => r.id !== id))}
                      onMove={moveQueued}
                      onEdit={(id) => {
                        const row = queue.find((r) => r.id === id);
                        setEditingQueued(row ? { id: row.id, text: row.text } : undefined);
                      }}
                    />
                  )}
                  </>
                }
                attachments={
                  selections.length || (gallery && draftImages.length) ? (
                    <>
                      {selections.map((selection) => (
                        <div className="composer-code-reference" key={locationLabel(selection)}>
                          <details>
                            <summary>
                              <Icon name="file-code" /> {locationLabel(selection)}
                            </summary>
                            <pre>{selection.text}</pre>
                          </details>
                          <Tool
                            icon="close"
                            label={"Remove " + locationLabel(selection)}
                            onClick={() =>
                              setDraftSelections((all) => ({
                                ...all,
                                [thread.id]: (all[thread.id] ?? []).filter((s) => s !== selection),
                              }))
                            }
                          />
                        </div>
                      ))}
                      {gallery && draftImages.length > 0 && (
                        <ImageAttachments
                          images={draftImages}
                          onRemove={(image) =>
                            setDraftImages((current) => current.filter((entry) => entry !== image))
                          }
                        />
                      )}
                    </>
                  ) : null
                }
                onSend={(message, followUp) => {
                  if (editingQueued) {
                    setQueue(
                      queue.map((row) =>
                        row.id === editingQueued.id ? { ...row, text: message } : row,
                      ),
                    );
                    setEditingQueued(undefined);
                    return;
                  }
                  if (isLayoutShift) {
                    layoutShiftSendRef.current?.(message);
                    return;
                  }
                  // While a turn runs, a follow-up waits in the tray unless Steer is chosen.
                  if (running && followUp === "Queue") {
                    setQueue([...queue, { id: "queued-" + ++nextMessage.current, text: message }]);
                    return;
                  }
                  const images = gallery ? draftImages : [];
                  if (images.length) setDraftImages([]);
                  if (selections.length) setDraftSelections((all) => ({ ...all, [thread.id]: [] }));
                  send(message, images, selections);
                }}
              />
              {context && (
                <div className="composer-context">
                  <Icon name="folder" />
                  Local
                  <Icon name="branch" />
                  {thread.branch || "main"}
                </div>
              )}
            </div>
          </div>
          {terminal && <TerminalDrawer onDraggingChange={setResizing} />}
        </article>
        <ShellDivider />
      </main>
      {appearanceMenu && (
        <Settings
          page={settingsPage}
          onPage={(page) => writeChoice(settingsChoice, page)}
          id={theme.id}
          onTheme={chooseTheme}
          onClose={() => setAppearanceMenu(false)}
          opaque={opaque}
          onOpaque={() => setOpaque(!opaque)}
          context={context}
          onContext={() => setContext(!context)}
        />
      )}
      {panel && (
        <LabProjectContext.Provider value={thread.project}>
          <ThreadPanelGroupScenes />
          <SidePanel
            panel={panel}
            maximized={maxPanel}
            onMaximize={() => writeChoice(panelSize, maxPanel ? "normal" : "maximized")}
            key={thread.id}
            item={route.item}
            section={route.section}
            sub={route.sub}
            file={route.file}
            reveal={route.reveal}
            onFile={(range) =>
              navigate(
                thread.id,
                "Files",
                range ? { file: range.path, start: range.start, end: range.end } : {},
              )
            }
            onAddSelection={addSelection}
            onTask={selectTask}
            onPr={selectPr}
            onSection={(section, file = "") =>
              navigate(thread.id, panel, { item: route.item, section, file })
            }
            view={route.view}
            onMissionControl={(next) => navigate(thread.id, "Mission Control", next)}
            seam={
              <Seam
                label="Resize right panel"
                width={panelWidth}
                reverse
                clamp={clampPanelWidth}
                onWidth={setPanelWidth}
                onDraggingChange={setResizing}
              />
            }
            onPanel={(p) => navigate(thread.id, p)}
            windows={panelGroups.windows}
            onWindow={panelGroups.open}
            onClose={() => {
              writeChoice(panelSize, panelSize.fallback);
              navigate(thread.id, null);
            }}
          />
        </LabProjectContext.Provider>
      )}
    </div>
    <PanelGroupWindows over="thread" appearance={theme.appearance} groups={panelGroups} />
    </div>
    <LabInspector appearance={theme.appearance} panel={panel} />
    </div>
  );
}
/** The Terminal panel under the thread, in the thread's own card, as in Conn: only its height is its own. */
function TerminalDrawer({ onDraggingChange }: { onDraggingChange?: (dragging: boolean) => void }) {
  const [height, setHeight] = useState(280);
  const drag = useRef<{ y: number; height: number } | null>(null);
  return (
    <section className="terminal" aria-label="Terminal" style={{ height }}>
      <div
        className="terminal-resize"
        role="separator"
        aria-label="Resize terminal"
        aria-orientation="horizontal"
        onDoubleClick={() => setHeight(280)}
        onPointerDown={(e) => {
          drag.current = { y: e.clientY, height: e.currentTarget.parentElement!.offsetHeight };
          e.currentTarget.setPointerCapture(e.pointerId);
          onDraggingChange?.(true);
        }}
        onPointerMove={(e) => {
          if (!drag.current) return;
          // At most three quarters of the card (`max-height`), so that turning back responds at once.
          const most = e.currentTarget.closest(".chat-card")!.clientHeight * 0.75;
          const wanted = drag.current.height + drag.current.y - e.clientY;
          const next = Math.min(most, Math.max(180, wanted));
          if (next !== wanted) drag.current = { y: e.clientY, height: next };
          setHeight(next);
        }}
        onPointerUp={() => {
          if (drag.current) {
            drag.current = null;
            onDraggingChange?.(false);
          }
        }}
        onLostPointerCapture={() => {
          if (drag.current) {
            drag.current = null;
            onDraggingChange?.(false);
          }
        }}
      />
      <Suspense fallback={null}>
        <TerminalPanel />
      </Suspense>
    </section>
  );
}
// Native seams track the pointer until release, including outside their original bounds.
function Seam({
  label,
  width,
  onWidth,
  clamp,
  reverse = false,
  onDraggingChange,
}: {
  label: string;
  width: number;
  onWidth: (n: number) => void;
  /** Holds the width to what the layout can show. A drag that hits the limit continues from it,
   *  so turning back responds at once. */
  clamp?: (n: number) => number;
  reverse?: boolean;
  onDraggingChange?: (dragging: boolean) => void;
}) {
  const drag = useRef<{ x: number; width: number } | null>(null);
  return (
    <div
      className={"seam" + (reverse ? " left" : "")}
      role="separator"
      aria-label={label}
      aria-orientation="vertical"
      aria-valuenow={Math.round(width)}
      tabIndex={0}
      onPointerDown={(e) => {
        drag.current = { x: e.clientX, width: clamp ? clamp(width) : width };
        e.currentTarget.setPointerCapture(e.pointerId);
        onDraggingChange?.(true);
      }}
      onPointerMove={(e) => {
        if (!drag.current) return;
        const wanted = drag.current.width + (e.clientX - drag.current.x) * (reverse ? -1 : 1);
        if (!clamp) return onWidth(wanted);
        const next = clamp(wanted);
        if (next !== wanted) drag.current = { x: e.clientX, width: next };
        onWidth(next);
      }}
      onPointerUp={() => {
        if (drag.current) {
          drag.current = null;
          onDraggingChange?.(false);
        }
      }}
      onLostPointerCapture={() => {
        if (drag.current) {
          drag.current = null;
          onDraggingChange?.(false);
        }
      }}
      onKeyDown={(e) => {
        if (e.key === "ArrowLeft" || e.key === "ArrowRight") {
          e.preventDefault();
          const next = (clamp ? clamp(width) : width) + (e.key === "ArrowRight" ? 8 : -8) * (reverse ? -1 : 1);
          onWidth(clamp ? clamp(next) : next);
        }
      }}
    />
  );
}
const bare = new URLSearchParams(location.search).has("standalone");
createRoot(document.getElementById("root")!).render(bare ? <PanelGroupLab /> : <DesktopLab />);

