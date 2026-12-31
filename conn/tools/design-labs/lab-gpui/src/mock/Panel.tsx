import {
  lazy,
  Suspense,
  useLayoutEffect,
  useRef,
  useState,
  type ReactNode,
} from "react";
import { Icon, Tool } from "./Icon";
import { LabActiveContext, useLabChoice, writeChoice } from "./labState";
import { EmptyState } from "./EmptyState";
import { panels, standsAlone, type Panel, type StandalonePanel } from "./fixtures";
import { ZedFileIcon } from "./ZedIcon";
import "./PanelTabs.css";
import { prProjectMark } from "./pullRequestBadge";
import { PanelBar, PanelBarDivider, PanelBarFilter, PanelBarGroup, PanelBarSearch } from "./PanelBar";
import { ContextMenu, Menu } from "./Menu";
import { ConnectionStatus } from "./MissionControlConnection";
import { ordinal } from "./pullRequestFixture";
import { StateBadge, StateIcon, type StateName } from "./StateIcon";
import {
  BOARD_LANES,
  BOARD_TASKS,
  cardDuration,
  checkedCount,
  formatCount,
  taskChanges,
  taskKey,
  taskPullRequest,
  type BoardTask,
  type InstanceState,
} from "./tasksFixture";
import { taskInstance, useInstanceState } from "./TaskInstance";
import { ErrorCallout } from "./ErrorCallout";
import { FilesPanel, type FileLocation, type FileSelection } from "./FilesPanel";
import { ORBIT_DOCUMENT } from "./filesFixture";
import { MissionControlPanel, type MissionControlRoute } from "./MissionControlPanel";
import { PullRequestsPanel } from "./PullRequestsPanel";
import { PullRequestDetailPanel } from "./PullRequestDetailPanel";
import { TaskInsights, metricOptions, periods, type Period } from "./TaskInsights";
import { TaskDetailPanel } from "./TaskDetailPanel";

const ApiPanel = lazy(async () => ({ default: (await import("./ApiPanel")).ApiPanel }));
const McpPanel = lazy(async () => ({ default: (await import("./McpPanel")).McpPanel }));
const DatabasePanel = lazy(async () => ({
  default: (await import("./DatabasePanel")).DatabasePanel,
}));
const DevicesPanel = lazy(async () => ({
  default: (await import("./DevicesPanel")).DevicesPanel,
}));
const BrowserPanel = lazy(async () => ({
  default: (await import("./BrowserPanel")).BrowserPanel,
}));
const DiffPanel = lazy(async () => ({
  default: (await import("./DiffPanel")).DiffPanel,
}));
const TerminalPanel = lazy(async () => ({
  default: (await import("./TerminalPanel")).TerminalPanel,
}));
export const workspacePanels = {
  Browser: BrowserPanel,
  Terminal: TerminalPanel,
  Diff: DiffPanel,
  Devices: DevicesPanel,
  Database: DatabasePanel,
  MCP: McpPanel,
  API: ApiPanel,
} as const;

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

type Surface = Panel | `file:${string}`;
const isFile = (tab: Surface): tab is `file:${string}` => tab.startsWith("file:");

export function SidePanel({
  panel,
  maximized,
  onMaximize,
  item,
  section,
  sub,
  file,
  reveal,
  onAddSelection,
  onFile,
  onTask,
  onPr,
  onSection,
  view,
  onMissionControl,
  seam,
  onPanel,
  onStandalone,
  onClose,
}: {
  panel: Panel;
  maximized: boolean;
  onMaximize: () => void;
  item: string;
  section: string;
  sub: string;
  file: string;
  reveal: FileLocation | undefined;
  onFile: (location: FileLocation | null) => void;
  onAddSelection: (selection: FileSelection) => void;
  onTask: (id: number | null) => void;
  onPr: (id: string | null) => void;
  onSection: (section: string, file?: string) => void;
  /** Mission Control's open section. */
  view: string;
  onMissionControl: (route: MissionControlRoute) => void;
  seam: import("react").ReactNode;
  onPanel: (panel: Panel) => void;
  /** Opens a new standalone panel. The tab stays as it is. */
  onStandalone: (panel: StandalonePanel) => void;
  onClose: () => void;
}) {
  // A file opens as its own tab (`PanelSurface::File`) next to the Files tree tab.
  const activeFile = panel === "Files" && reveal ? reveal.path : null;
  const active: Surface = activeFile ? `file:${activeFile}` : panel;
  const [openTabs, setOpenTabs] = useState<Surface[]>(() => (activeFile ? ["Files", active] : [panel]));
  const missing = [panel, active].filter((tab, i, all) => all.indexOf(tab) === i && !openTabs.includes(tab));
  if (missing.length) setOpenTabs([...openTabs, ...missing]);
  const [menu, setMenu] = useState(false);
  const [tabMenu, setTabMenu] = useState<{ tab: Surface; x: number; y: number } | null>(null);
  function select(tab: Surface) {
    if (tab === active) return;
    if (isFile(tab)) onFile({ path: tab.slice(5), start: 0, end: 0 });
    else onPanel(tab);
  }
  function close(tab: Surface) {
    const remaining = openTabs.filter((t) => t !== tab);
    setOpenTabs(remaining);
    if (tab !== active) return;
    const next = remaining.at(-1);
    if (next) select(next);
    else onClose();
  }
  return (
    <aside className="panel" aria-label="Right panel">
      {seam}
      <header>
        <div className="panel-tabs" role="tablist" aria-label="Right panel tabs">
          {openTabs.map((tab) => {
            const path = isFile(tab) ? tab.slice(5) : undefined;
            // An Orbit document goes by its project and number, with the panel's own icon.
            const document = path?.startsWith(ORBIT_DOCUMENT) ? path.slice(ORBIT_DOCUMENT.length) : undefined;
            const file = document ? undefined : path;
            const label = document ?? file?.split("/").at(-1) ?? tab;
            return (
              <div
                key={tab}
                role="tab"
                tabIndex={0}
                className="panel-tab"
                aria-selected={tab === active}
                data-active={tab === active || undefined}
                onMouseDown={(event) => {
                  if (event.button === 0) select(tab);
                  else if (event.button === 1) {
                    event.preventDefault();
                    close(tab);
                  }
                }}
                onKeyDown={(event) => {
                  if (event.key === "Enter" || event.key === " ") select(tab);
                }}
                onContextMenu={(event) => {
                  event.preventDefault();
                  setTabMenu({ tab, x: event.clientX, y: event.clientY });
                }}
              >
                <button
                  type="button"
                  className="panel-tab-close"
                  aria-label={"Close " + label}
                  onMouseDown={(event) => {
                    if (event.button !== 0) return;
                    event.stopPropagation();
                    close(tab);
                  }}
                >
                  <span className="panel-tab-glyph">
                    {file ? <ZedFileIcon path={file} /> : <Icon name={panelIcons[document ? "Files" : (tab as Panel)]} />}
                  </span>
                  <span className="panel-tab-x">
                    <Icon name="close" />
                  </span>
                </button>
                <span className="panel-tab-label">{label}</span>
              </div>
            );
          })}
        </div>
        <Tool icon="add" label="Add panel" aria-expanded={menu} onClick={() => setMenu(!menu)} />
        <div className="spacer" />
        <Tool
          icon={maximized ? "minimize" : "maximize"}
          label={maximized ? "Restore right panel" : "Maximize right panel"}
          onClick={onMaximize}
        />
        <Tool icon="sidebar-right" label="Close panel" onClick={onClose} />
        {menu && (
          <div className="menu" popover="manual" ref={(element) => element?.showPopover()}>
            {panels.map((p) => (
              <div key={p} className="panel-add">
                <button
                  onClick={() => {
                    if (p !== panel || activeFile) onPanel(p);
                    setMenu(false);
                  }}
                >
                  <Icon name={panelIcons[p]} />
                  {p}
                </button>
                {standsAlone(p) && (
                  <button
                    className="panel-add-standalone"
                    aria-label={`Open ${p} standalone`}
                    data-tip="Open standalone"
                    onClick={() => {
                      setMenu(false);
                      onStandalone(p);
                    }}
                  >
                    <Icon name="picture-in-picture" />
                  </button>
                )}
              </div>
            ))}
          </div>
        )}
        {tabMenu && (
          <ContextMenu
            label="Tab actions"
            at={tabMenu}
            onClose={() => setTabMenu(null)}
            entries={[
              ...(standsAlone(tabMenu.tab)
                ? ([
                    {
                      label: "Open standalone",
                      icon: "picture-in-picture",
                      run: () => onStandalone(tabMenu.tab as StandalonePanel),
                    },
                    "separator",
                  ] as const)
                : []),
              { label: "Close tab", icon: "close", run: () => close(tabMenu.tab) },
            ]}
          />
        )}
      </header>
      <div className="panel-body">
        {panel === "Tasks" &&
          (item ? (
            <TaskDetailPanel
              key={item}
              id={Number(item)}
              section={section}
              onNavigate={onSection}
              onBack={() => onTask(null)}
              onOpenPr={onPr}
            />
          ) : (
            <TaskBoard onTask={onTask} onPr={onPr} />
          ))}
        {panel === "Pull requests" &&
          (item ? (
            <PullRequestDetailPanel
              key={item}
              id={item}
              section={section}
              file={file}
              onNavigate={onSection}
              onBack={() => onPr(null)}
              onOpenTask={onTask}
            />
          ) : (
            <PullRequestsPanel onOpen={onPr} view={section} onView={onSection} />
          ))}
        {panel === "Mission Control" && (
          <MissionControlPanel
            sub={sub}
            view={view}
            item={item}
            section={section}
            file={file}
            onRoute={onMissionControl}
            board={(open) => <TaskBoard {...open} />}
          />
        )}
        {panel === "Files" && (
          <FilesPanel file={activeFile} reveal={reveal} onOpen={onFile} onAddSelection={onAddSelection} />
        )}
        {openTabs.map((tab) => {
          if (!(tab in workspacePanels)) return null;
          const Workspace = workspacePanels[tab as keyof typeof workspacePanels];
          return (
            <div key={tab} hidden={tab !== panel} className="panel-workspace">
              <LabActiveContext value={tab === panel}>
                <Suspense fallback={null}>
                  <Workspace />
                </Suspense>
              </LabActiveContext>
            </div>
          );
        })}
      </div>
    </aside>
  );
}

/** Finds a task by title, by its project ID (`ORB-287`, `orb287`) or by its database ID (`476`, `#476`). */
function matchesTask(task: BoardTask, query: string) {
  const q = query.trim().toLowerCase();
  if (!q) return true;
  const key = taskKey(task).toLowerCase();
  const compact = q.replace(/[\s-]+/g, "");
  return (
    task.title.toLowerCase().includes(q) ||
    key.includes(q) ||
    (compact !== "" && key.replace("-", "").includes(compact)) ||
    (/^#?\d+$/.test(q) && Number(q.replace("#", "")) === task.id)
  );
}
/** The card's one status badge: what needs a person (a question, an error) wins, then what the
 *  task's instance is doing while it waits for checks or the merge, then working agents. */
function cardBadge(task: BoardTask, instance: InstanceState): { state: StateName; label: string } | null {
  if (task.attention) return { state: "question", label: `Needs you · ${task.attention}` };
  // Red: "Needs attention" while the task still runs, "Failed" once it ended failed.
  if (task.failed_at) return { state: "failed", label: "Failed" };
  if (task.error) return { state: "failed", label: "Needs attention" };
  if (task.waitingOn && task.changesCode !== false) {
    const waiting = task.waitingOn === "checks" ? "waiting for checks" : "waiting to merge";
    if (instance === "asleep") return { state: "asleep", label: `Asleep · ${waiting}` };
    if (instance === "waking") return { state: "paused", label: "Waking" };
    return { state: "paused", label: waiting === "waiting for checks" ? "Waiting for checks" : "Waiting to merge" };
  }
  if (task.lane === "In progress" && task.agents.some((agent) => agent.state === "Working"))
    return { state: "running", label: "Working" };
  return null;
}
const boardLanes: readonly string[] = BOARD_LANES;

/** objectives · tokens · line diff · pull request on one line. A property without a value is
 *  left out with its separator. When the line does not fit, it first tightens the spacing, then
 *  hides the tokens, then the line diff; hidden values stay in the card's accessible description
 *  and on the detail page. Objectives and the pull request always show. */
function CardMeta({
  task,
  id,
  onPr,
}: {
  task: BoardTask;
  id: string;
  onPr: (id: string) => void;
}) {
  const ref = useRef<HTMLElement>(null);
  // 0 as designed, 1 tighter spacing, 2 without tokens, 3 also without the line diff.
  const [fit, setFit] = useState(0);
  const [width, setWidth] = useState(0);
  useLayoutEffect(() => {
    const line = ref.current;
    if (!line) return;
    const observer = new ResizeObserver(([entry]) => setWidth(Math.round(entry!.contentRect.width)));
    observer.observe(line);
    return () => observer.disconnect();
  }, []);
  // A new lane width starts the fitting again
  useLayoutEffect(() => setFit(0), [width]);
  // Steps down until the line fits, before paint
  useLayoutEffect(() => {
    const line = ref.current;
    if (line && fit < 3 && line.scrollWidth > line.clientWidth) setFit(fit + 1);
  });

  const pr = task.lane === "In progress" || task.lane === "Done" ? taskPullRequest(task) : undefined;
  const checks =
    task.waitingOn === "checks" ? "checks running" : task.waitingOn === "merge" ? "checks passed" : pr?.checks.toLowerCase();
  const changes = taskChanges(task);
  const exact = (n: number) => n.toLocaleString("en-US");
  const parts: { key: string; tip?: string; label?: string; dropped?: boolean; value: ReactNode }[] = [];
  if (task.objectives.length) {
    const label = `${checkedCount(task)} of ${task.objectives.length} objectives checked`;
    parts.push({ key: "objectives", tip: label, label, value: `${checkedCount(task)}/${task.objectives.length}` });
  }
  if (task.tokens) {
    const label = `${exact(task.tokens)} tokens spent`;
    parts.push({ key: "tokens", tip: label, label, dropped: fit >= 2, value: formatCount(task.tokens) });
  }
  if (changes) {
    const label = `${exact(changes.added)} lines added, ${exact(changes.removed)} removed`;
    parts.push({
      key: "diff",
      tip: label,
      label,
      dropped: fit >= 3,
      value: (
        <span className="board-card-diff">
          <span data-kind="added">+{formatCount(changes.added)}</span>{" "}
          <span data-kind="removed">−{formatCount(changes.removed)}</span>
        </span>
      ),
    });
  }
  if (pr) {
    const label =
      `Pull request #${pr.number} · ` +
      (pr.queue ? `${ordinal(pr.queue)} in the merge queue` : pr.state + (pr.state === "open" && checks ? `, ${checks}` : ""));
    parts.push({
      key: "pr",
      value: (
        <button
          type="button"
          className="board-card-pr"
          aria-label={label}
          data-tip={label}
          onClick={(event) => {
            event.stopPropagation();
            onPr(pr.id);
          }}
        >
          <StateIcon state={pr.queue ? "queued" : pr.state} small />
          {pr.number}
        </button>
      ),
    });
  }
  return (
    <small className="board-card-meta" id={id} ref={ref} data-fit={fit}>
      {parts.map((part, index) => (
        <span
          key={part.key}
          className="board-card-part"
          data-dropped={part.dropped || undefined}
          data-tip={part.dropped ? undefined : part.tip}
        >
          {parts.slice(0, index).some((before) => !before.dropped) && (
            <span className="board-card-sep" aria-hidden="true">
              ·
            </span>
          )}
          {part.label ? (
            <>
              <span aria-hidden="true">{part.value}</span>
              <span className="board-sr">{part.label}.</span>
            </>
          ) : (
            part.value
          )}
        </span>
      ))}
    </small>
  );
}
/** A lane's cards, scrolling inside the lane under its fixed header. The cards fade out at an edge
 *  with more to show (the Files breadcrumb's `data-fade-*` mask, vertical). */
function LaneCards({ children }: { children: ReactNode }) {
  const scroller = useRef<HTMLDivElement>(null);
  const list = useRef<HTMLDivElement>(null);
  // Keeps the edge fades aligned with the DOM scroll and size
  useLayoutEffect(() => {
    const area = scroller.current;
    if (!area || !list.current) return;
    const sync = () => {
      area.toggleAttribute("data-fade-top", area.scrollTop > 0.5);
      area.toggleAttribute("data-fade-bottom", area.scrollHeight - area.clientHeight - area.scrollTop > 0.5);
    };
    sync();
    area.addEventListener("scroll", sync, { passive: true });
    const observer = new ResizeObserver(sync);
    observer.observe(area);
    observer.observe(list.current);
    return () => {
      observer.disconnect();
      area.removeEventListener("scroll", sync);
    };
  }, []);
  return (
    <div className="board-lane-cards" ref={scroller}>
      <div ref={list}>{children}</div>
    </div>
  );
}
type BoardPreferences = { lanes: string[]; metrics: string[]; period: Period };
const boardStorage = "conn.gpui-lab.task-board";
const defaultBoard: BoardPreferences = { lanes: [], metrics: [], period: "30d" };
function readBoard(): BoardPreferences {
  try {
    const saved = JSON.parse(
      localStorage.getItem(boardStorage) ?? "null",
    ) as Partial<BoardPreferences> | null;
    if (!saved) return defaultBoard;
    const lanes = boardLanes.filter(
      (lane) => Array.isArray(saved.lanes) && saved.lanes.includes(lane),
    );
    return {
      lanes: lanes.length < boardLanes.length ? lanes : [],
      metrics: metricOptions
        .map((metric) => metric.id)
        .filter((id) => Array.isArray(saved.metrics) && saved.metrics.includes(id)),
      period: saved.period && Object.hasOwn(periods, saved.period) ? saved.period : "30d",
    };
  } catch {
    return defaultBoard;
  }
}
export function TaskBoard({
  onTask,
  onPr,
}: {
  onTask: (id: number) => void;
  onPr: (id: string) => void;
}) {
  const [filter, setFilter] = useState("");
  const [preferences, setPreferences] = useState(readBoard);
  const data = useLabChoice("Tasks", "data", "Board", taskStates);
  const instance = useInstanceState();
  const boardRef = useRef<HTMLDivElement>(null);
  function update(next: BoardPreferences) {
    setPreferences(next);
    try {
      localStorage.setItem(boardStorage, JSON.stringify(next));
    } catch {
      /* Keep preferences in memory when storage is unavailable. */
    }
  }
  function toggle(key: "lanes" | "metrics", id: string) {
    const hidden = preferences[key];
    update({
      ...preferences,
      [key]: hidden.includes(id) ? hidden.filter((v) => v !== id) : [...hidden, id],
    });
  }
  const lanes = boardLanes.filter((lane) => !preferences.lanes.includes(lane));
  const insights = metricOptions.length - preferences.metrics.length;
  return (
    <div className="task-board" ref={boardRef}>
      <ErrorCallout root={boardRef} />
      <h2 className="board-sr">Tasks</h2>
      <PanelBar line label="Tasks toolbar" className="board-bar">
        <PanelBarSearch clearable label="Search tasks" value={filter} onChange={setFilter} />
        <span className="board-filters">
          <ConnectionStatus />
          <PanelBarGroup>
            <Menu
              label="Lanes"
              entries={boardLanes.map((lane) => {
                const shown = !preferences.lanes.includes(lane);
                return {
                  label: lane,
                  checked: shown,
                  keepOpen: true,
                  // One lane always stays.
                  disabled: shown && lanes.length === 1,
                  run: () => toggle("lanes", lane),
                };
              })}
            >
              {(opener) => (
                <PanelBarFilter
                  icon="diff-split"
                  name="Lanes"
                  label={`Lanes, ${lanes.length} of ${boardLanes.length}`}
                  count={lanes.length}
                  used={lanes.length < boardLanes.length}
                  {...opener}
                >
                  <span>Lanes</span>
                </PanelBarFilter>
              )}
            </Menu>
            <PanelBarDivider />
            <Menu
              label="Insights"
              entries={metricOptions.map(({ id, label }) => ({
                label,
                checked: !preferences.metrics.includes(id),
                keepOpen: true,
                run: () => toggle("metrics", id),
              }))}
            >
              {(opener) => (
                <PanelBarFilter
                  icon="chart"
                  name="Insights"
                  label={`Insights, ${insights} of ${metricOptions.length}`}
                  count={insights}
                  {...opener}
                >
                  <span>Insights</span>
                </PanelBarFilter>
              )}
            </Menu>
            <PanelBarDivider />
            <Menu
              label="Insights period"
              entries={Object.entries(periods).map(([key, label]) => ({
                label,
                checked: preferences.period === key,
                run: () => update({ ...preferences, period: key as Period }),
              }))}
            >
              {(opener) => (
                <PanelBarFilter
                  icon="clock"
                  name="Insights period"
                  label={`Insights period, ${periods[preferences.period]}`}
                  {...opener}
                >
                  <span>{periods[preferences.period]}</span>
                  <span className="board-period">{preferences.period}</span>
                </PanelBarFilter>
              )}
            </Menu>
          </PanelBarGroup>
        </span>
      </PanelBar>
      {data !== "tasks" ? (
        <div className="board-notice">
          <TaskNotice data={data} />
        </div>
      ) : (
      <div className="board-scroll">
        <TaskInsights period={preferences.period} hidden={preferences.metrics} />
        <div className="board-lanes">
          {lanes
            .map((lane) => {
              const items = BOARD_TASKS.filter((t) => t.lane === lane && matchesTask(t, filter));
              return (
                <section key={lane}>
                  <header>
                    {lane}
                    <i className="spacer" />
                    {items.length}
                  </header>
                  <LaneCards>
                    {!items.length && (
                      <p className="board-lane-empty">{filter.trim() ? "No matches" : "Nothing here"}</p>
                    )}
                    {items.map((t) => {
                      const mark = prProjectMark(t.project);
                      const badge = cardBadge(t, taskInstance(t, instance));
                      const duration = cardDuration(t);
                      // The whole card opens the task; its pull request number is its own button.
                      return (
                        <div
                          className="board-card"
                          key={t.id}
                          // An error card's only words on the board: its cause, in the error
                          // callout above it. Its badge has no tooltip of its own.
                          data-error-callout={t.error?.cause}
                          onClick={() => onTask(t.id)}
                          // Keyboard focus brings the whole card into view, clear of the lane's fades.
                          onFocus={(event) => event.currentTarget.scrollIntoView({ block: "nearest" })}
                          onPointerEnter={(event) => {
                            // The machine name has a tooltip only when it is truncated.
                            const node = event.currentTarget.querySelector<HTMLElement>(".board-card-node");
                            if (node?.scrollWidth && node.scrollWidth > node.clientWidth)
                              node.dataset.tip = node.textContent ?? "";
                            else if (node) delete node.dataset.tip;
                          }}
                        >
                          <button
                            type="button"
                            className="board-card-open"
                            aria-describedby={`board-card-meta-${t.id}`}
                          >
                            <small>
                              <span className="mark-wrap">
                                <i className={mark.className} data-tone={mark.tone}>
                                  {mark.monogram}
                                </i>
                                {badge && <StateBadge state={badge.state} {...(t.error ? {} : { tip: badge.label })} />}
                              </span>
                              <span className="board-card-key">{taskKey(t)}</span>
                              {badge && <span className="board-sr">{badge.label}.</span>}
                              {t.error && <span className="board-sr">{t.error.cause}.</span>}
                              {/* The machine takes the duration's place while the card is hovered
                                  or focused; both are always in the accessible name. */}
                              <span className="board-card-corner">
                                <span
                                  className="board-card-time"
                                  aria-hidden="true"
                                  data-tip={t.node ? undefined : duration.label}
                                >
                                  {duration.value}
                                </span>
                                {t.node && (
                                  <span className="board-card-node" aria-hidden="true">
                                    {t.node}
                                  </span>
                                )}
                                <span className="board-sr">
                                  {duration.label}.{t.node && ` Runs on ${t.node}.`}
                                </span>
                              </span>
                            </small>
                            <span className="board-card-title">{t.title}</span>
                          </button>
                          <CardMeta task={t} id={`board-card-meta-${t.id}`} onPr={onPr} />
                        </div>
                      );
                    })}
                  </LaneCards>
                </section>
              );
            })}
        </div>
      </div>
      )}
    </div>
  );
}

const taskStates = ["tasks", "none", "loading", "no access", "turned off", "unavailable"] as const;
const retryTasks = () => writeChoice(
  { kind: "choice", section: "Tasks", key: "data", label: "Board", options: taskStates, fallback: "tasks" },
  "tasks",
);
// The board's notices, with GPUI's titles (`conn-orbit` board.rs `tasks_error_notice`) and icons.
function TaskNotice({ data }: { data: string }) {
  if (data === "loading") return <p className="board-loading" role="status">Loading tasks…</p>;
  if (data === "none")
    return (
      <EmptyState icon="checklist" title="No tasks">
        Tasks Orbit runs for this project show here.
      </EmptyState>
    );
  const retry = { label: "Try again", icon: "refresh", onClick: retryTasks };
  if (data === "no access")
    return (
      <EmptyState icon="lock" title="No access to Orbit" action={retry}>
        Orbit turned this device away. Ask an Orbit admin for access, then try again.
      </EmptyState>
    );
  if (data === "turned off")
    return (
      <EmptyState icon="lock" title="Tasks are turned off in Orbit" action={retry}>
        Turn on Tasks for this project in Orbit to see them here.
      </EmptyState>
    );
  return (
    <EmptyState icon="unplug" title="Tasks are unavailable" action={retry}>
      Orbit didn't answer. Check the connection, then try again.
    </EmptyState>
  );
}
