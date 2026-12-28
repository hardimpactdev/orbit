import {
  lazy,
  Suspense,
  useEffect,
  useId,
  useLayoutEffect,
  useRef,
  useState,
  type ReactNode,
} from "react";
import { Icon, Tool } from "./Icon";
import { LabActiveContext, useLabChoice, writeChoice } from "./labState";
import { EmptyState } from "./EmptyState";
import { panels, type Panel } from "./fixtures";
import { useHasProject } from "./LabProjectContext";
import { ZedFileIcon } from "./ZedIcon";
import "./PanelTabs.css";
import { prProjectMark } from "./pullRequestBadge";
import { RowStatusBadge, type BadgeStatus } from "./RowStatusBadge";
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
const workspacePanels = {
  Devices: DevicesPanel,
  Database: DatabasePanel,
  MCP: McpPanel,
  API: ApiPanel,
} as const;

const panelIcons: Record<Panel, string> = {
  Tasks: "checklist",
  Files: "files",
  "Pull requests": "pull-request",
  Devices: "phone",
  Database: "database",
  MCP: "mcp",
  API: "webhook",
  "Mission Control": "orbit",
};

type Surface = Panel | `file:${string}`;
const isFile = (tab: Surface): tab is `file:${string}` => tab.startsWith("file:");
const needsProject = (panel: Panel) => panel === "Files" || panel === "MCP" || panel === "API";

export function SidePanel({
  panel,
  maximized,
  onMaximize,
  item,
  section,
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
  onClose,
}: {
  panel: Panel;
  maximized: boolean;
  onMaximize: () => void;
  item: string;
  section: string;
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
  onClose: () => void;
}) {
  const hasProject = useHasProject();
  // Files, MCP and API belong to a project; a thread without one never offers them.
  const available = panels.filter((p) => hasProject || !needsProject(p));
  const blocked = !available.includes(panel);
  const shown = blocked ? available[0]! : panel;
  // Moves the URL off a panel this thread cannot show
  useEffect(() => {
    if (blocked) onPanel(available[0]!);
  }, [blocked]);
  // A file opens as its own tab (`PanelSurface::File`) next to the Files tree tab.
  const activeFile = shown === "Files" && reveal ? reveal.path : null;
  const active: Surface = activeFile ? `file:${activeFile}` : shown;
  const [openTabs, setOpenTabs] = useState<Surface[]>(() => (activeFile ? ["Files", active] : [shown]));
  const missing = [shown, active].filter((tab, i, all) => all.indexOf(tab) === i && !openTabs.includes(tab));
  if (missing.length) setOpenTabs([...openTabs, ...missing]);
  const tabs = openTabs.filter((tab) => (isFile(tab) ? hasProject : available.includes(tab)));
  const [menu, setMenu] = useState(false);
  function select(tab: Surface) {
    if (tab === active) return;
    if (isFile(tab)) onFile({ path: tab.slice(5), start: 1, end: 1 });
    else onPanel(tab);
  }
  function close(tab: Surface) {
    const remaining = openTabs.filter((t) => t !== tab);
    setOpenTabs(remaining);
    if (tab !== active) return;
    const next = remaining.filter((t) => tabs.includes(t)).at(-1);
    if (next) select(next);
    else onClose();
  }
  return (
    <aside className="panel" aria-label="Right panel">
      {seam}
      <header>
        <div className="panel-tabs" role="tablist" aria-label="Right panel tabs">
          {tabs.map((tab) => {
            const label = isFile(tab) ? tab.slice(5).split("/").at(-1)! : tab;
            const file = isFile(tab) ? tab.slice(5) : undefined;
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
                    {file ? <ZedFileIcon path={file} /> : <Icon name={panelIcons[tab as Panel]} />}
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
          <div className="menu">
            {available.map((p) => (
              <button
                key={p}
                onClick={() => {
                  if (p !== shown || activeFile) onPanel(p);
                  setMenu(false);
                }}
              >
                <Icon name={panelIcons[p]} />
                {p}
              </button>
            ))}
          </div>
        )}
      </header>
      <div className="panel-body">
        {shown === "Tasks" &&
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
        {shown === "Pull requests" &&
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
        {shown === "Mission Control" && (
          <MissionControlPanel
            view={view}
            item={item}
            section={section}
            file={file}
            onRoute={onMissionControl}
            board={(open) => <TaskBoard {...open} />}
          />
        )}
        {shown === "Files" && (
          <FilesPanel file={activeFile} reveal={reveal} onOpen={onFile} onAddSelection={onAddSelection} />
        )}
        {tabs.map((tab) => {
          if (tab !== "Devices" && tab !== "Database" && tab !== "MCP" && tab !== "API")
            return null;
          const Workspace = workspacePanels[tab];
          return (
            <div key={tab} hidden={tab !== shown} className="panel-workspace">
              <LabActiveContext value={tab === shown}>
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
function cardBadge(task: BoardTask, instance: InstanceState): { status: BadgeStatus; label: string } | null {
  if (task.attention) return { status: "question", label: `Needs you · ${task.attention}` };
  // Red: "Needs attention" while the task still runs, "Failed" once it ended failed.
  if (task.failed_at) return { status: "failed", label: "Failed" };
  if (task.error) return { status: "failed", label: "Needs attention" };
  if (task.waitingOn && task.changesCode !== false) {
    const waiting = task.waitingOn === "checks" ? "waiting for checks" : "waiting to merge";
    if (instance === "asleep") return { status: "asleep", label: `Asleep · ${waiting}` };
    if (instance === "waking") return { status: "waiting", label: "Waking" };
    return { status: "waiting", label: waiting === "waiting for checks" ? "Waiting for checks" : "Waiting to merge" };
  }
  if (task.lane === "In progress" && task.agents.some((agent) => agent.state === "Working"))
    return { status: "working", label: "Working" };
  return null;
}
const boardLanes: readonly string[] = BOARD_LANES;

const prIcons = { open: "pull-request", merged: "merge", closed: "pull-request-closed" } as const;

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
      `Pull request #${pr.number} · ${pr.state}` + (pr.state === "open" && checks ? `, ${checks}` : "");
    parts.push({
      key: "pr",
      value: (
        <button
          type="button"
          className="board-card-pr"
          data-state={pr.state}
          aria-label={label}
          data-tip={label}
          onClick={(event) => {
            event.stopPropagation();
            onPr(pr.id);
          }}
        >
          <Icon name={prIcons[pr.state]} />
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
function TaskBoard({
  onTask,
  onPr,
}: {
  onTask: (id: number) => void;
  onPr: (id: string) => void;
}) {
  const [filter, setFilter] = useState("");
  const menuId = useId();
  const [settings, setSettings] = useState(false);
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
  return (
    <div className="task-board" ref={boardRef}>
      <ErrorCallout root={boardRef} />
      <header>
        <label className="search">
          <Icon name="search" />
          <input
            value={filter}
            aria-label="Search tasks"
            placeholder="Search tasks"
            onChange={(e) => setFilter(e.target.value)}
          />
        </label>
        <Tool
          label="Board settings"
          icon="filter"
          aria-expanded={settings}
          popoverTarget={menuId}
        />
        <div
          className="board-settings-menu"
          id={menuId}
          popover="auto"
          onToggle={(e) => setSettings(e.newState === "open")}
        >
          <div className="board-settings-label">Lanes</div>
          {boardLanes.map((lane) => (
            <button
              type="button"
              key={lane}
              aria-pressed={!preferences.lanes.includes(lane)}
              disabled={
                !preferences.lanes.includes(lane) &&
                preferences.lanes.length === boardLanes.length - 1
              }
              onClick={() => toggle("lanes", lane)}
            >
              {lane}
              {!preferences.lanes.includes(lane) && <Icon name="check" />}
            </button>
          ))}
          <div className="board-settings-label">Insights</div>
          {metricOptions.map(({ id, label }) => (
            <button
              type="button"
              key={id}
              aria-pressed={!preferences.metrics.includes(id)}
              onClick={() => toggle("metrics", id)}
            >
              {label}
              {!preferences.metrics.includes(id) && <Icon name="check" />}
            </button>
          ))}
          <div className="board-settings-label">Insights period</div>
          {Object.entries(periods).map(([key, label]) => (
            <button
              type="button"
              key={key}
              aria-pressed={preferences.period === key}
              onClick={() => update({ ...preferences, period: key as Period })}
            >
              {label}
              {preferences.period === key && <Icon name="check" />}
            </button>
          ))}
        </div>
      </header>
      {data !== "tasks" ? (
        <TaskNotice data={data} />
      ) : (
      <div className="board-scroll">
        <TaskInsights period={preferences.period} hidden={preferences.metrics} />
        <div className="board-lanes">
          {boardLanes
            .filter((lane) => !preferences.lanes.includes(lane))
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
                                {badge &&
                                  (t.error ? (
                                    <RowStatusBadge status={badge.status} title="" />
                                  ) : (
                                    <RowStatusBadge status={badge.status} tip={badge.label} />
                                  ))}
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
                            {t.title}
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
