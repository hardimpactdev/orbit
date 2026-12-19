import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { bootstrapConnPanel, dispatchHostAction, orbitGatewaySend, sameHost, subscribeConnEvents } from "@/bridge";
import { Board } from "@/components/Board";
import { EmptyState, IconButton, LoadingState } from "@/components/chrome";
import { type AgentOpen, type DetailNavigation, TaskDetailView } from "@/components/TaskDetailView";
import { TaskHistoryView } from "@/components/TaskHistoryView";
import { HistoryViewerSession, openAgent as routeAgentOpen } from "@/lib/historyViewer";
import {
  type ActionOutcome,
  type ActionPrompt,
  type TaskActionAttempt,
  type TaskActionName,
  attemptFor,
  attemptKey,
  buildActionRequest,
  buildArchiveRequest,
  keepsAttempt,
  promptFor,
  taskActions,
} from "@/lib/actions";
import {
  type TasksError,
  loadBoardSettings,
  normalizeHiddenLanes,
  parsePullRequestUrlParts,
  saveBoardSettings,
  tasksErrorNotice,
} from "@/lib/board";
import { decodeTaskInsights, insightsShownFor } from "@/lib/insights";
import {
  type GatewayAnswer,
  type GatewaySend,
  failedListReadEffect,
  failedReadEffect,
  isCurrentReply,
  newlyArchived,
  projectKeyOf,
  publishListRead,
  readTaskDetail,
  readTaskHistory,
  readTaskList,
  runTaskAction,
  settleHistory,
} from "@/lib/loading";
import { openTaskInFleet } from "@/lib/fleet";
import { hydrateTaskWorkspaces } from "@/lib/omega";
import { buildTasksTools } from "@/lib/tools";
import type {
  BoardSettings,
  ConnPanelHost,
  ConnPanelContext,
  InsightId,
  InsightsPeriod,
  TaskDetail,
  TaskHistoryState,
  TaskInsights,
  TaskLane,
  TaskSummary,
  TasksDetailTab,
  TasksLiveStatus,
  WebMcpTool,
} from "@/types";

const ORBIT_BASE = "https://gateway.orbit/api/v1";
/** Orbit's insights refresh every 5 minutes. */
const INSIGHTS_POLL_MS = 300_000;
/** The list re-reads every 30 seconds when realtime updates are not flowing. */
const LIST_POLL_MS = 30_000;
/** Card times and working durations tick every minute. */
const CLOCK_TICK_MS = 60_000;
/** How long a cold-boot `list_tasks` waits for the first board read. */
const LIST_READY_TIMEOUT_MS = 15_000;

/** A Gateway request below `/api/v1`: a read, or one of Hub's offered task actions. */
function gatewaySend(
  bridge: ConnPanelHost,
  method: Parameters<GatewaySend>[0],
  path: string,
  body: unknown = null,
): Promise<GatewayAnswer> {
  return orbitGatewaySend(bridge, method, `${ORBIT_BASE}${path}`, body);
}

/** A Gateway read below `/api/v1`. */
function gatewayAnswer(bridge: ConnPanelHost, path: string): Promise<GatewayAnswer> {
  return gatewaySend(bridge, "GET", path);
}

/** A Gateway read below `/api/v1` as JSON; throws when it fails, for best-effort callers. */
async function gatewayJson(bridge: ConnPanelHost, path: string): Promise<unknown> {
  const res = await gatewayAnswer(bridge, path);
  if (res.error) throw new Error(res.error);
  return res.body;
}

/**
 * The agent whose kept history the read-only viewer shows. Identity only: the content lives in the
 * viewer's `HistoryViewerSession`, never here, in the board snapshot WebMCP reads, or in storage.
 */
interface HistoryViewerTarget {
  taskId: number;
  agentId: number;
  conn: { environment_id: string; thread_id: string } | null;
  title: string;
  detail: string;
}

/** The layout a host gets: the iPhone's WebKit host is `mobile`; the Mac and dev hosts `desktop`. */
export function panelPlatform(host: ConnPanelHost | null): "desktop" | "mobile" {
  return host?.kind === "webkit" ? "mobile" : "desktop";
}

/** A promise that settles once, with its resolver. */
function deferred(): { promise: Promise<void>; resolve: () => void } {
  let resolve: () => void = () => {};
  const promise = new Promise<void>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

export function App() {
  const [bridge, setBridge] = useState<ConnPanelHost | null>(null);
  const [context, setContext] = useState<ConnPanelContext | null>(null);
  const [liveStatus, setLiveStatus] = useState<TasksLiveStatus>("connecting");
  const [tasks, setTasks] = useState<TaskSummary[]>([]);
  const [listLoaded, setListLoaded] = useState(false);
  const [listError, setListError] = useState<TasksError | null>(null);
  const [insights, setInsights] = useState<TaskInsights | null>(null);
  const [settings, setSettings] = useState<BoardSettings>(() => loadBoardSettings());
  const [query, setQuery] = useState("");
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [expandedInsight, setExpandedInsight] = useState<InsightId | null>(null);
  const [nowMs, setNowMs] = useState(() => Date.now());

  const [navigation, setNavigation] = useState<DetailNavigation | null>(null);
  const [openSeq, setOpenSeq] = useState(0);
  const [detail, setDetail] = useState<TaskDetail | null>(null);
  const [detailError, setDetailError] = useState<TasksError | null>(null);
  /** The open task's history availability, read on its own so it never holds up the detail. */
  const [history, setHistory] = useState<TaskHistoryState | null>(null);
  const [expandedSubtasks, setExpandedSubtasks] = useState<ReadonlySet<number>>(() => new Set());
  const [actionNotice, setActionNotice] = useState<string | null>(null);
  /** The task action in flight, its open prompt, and the last one's answer. */
  const [pendingAction, setPendingAction] = useState<TaskActionName | null>(null);
  const [actionPrompt, setActionPrompt] = useState<ActionPrompt | null>(null);
  const [actionResult, setActionResult] = useState<ActionOutcome | null>(null);
  /** The attempt whose request ID a retry reuses (`wake`, `request_changes`). */
  const actionAttemptRef = useRef<TaskActionAttempt | null>(null);
  const pendingActionRef = useRef(false);
  /** The read-only history viewer, when open, and the bump that makes it read again. */
  const [viewer, setViewer] = useState<HistoryViewerTarget | null>(null);
  const [viewerEpoch, setViewerEpoch] = useState(0);
  /** The viewer's transient content; outside `stateRef`, so WebMCP never reaches it. */
  const viewerSessionRef = useRef<HistoryViewerSession | null>(null);

  const listReqIdRef = useRef(0);
  /** Settles when the first board read finishes, for a WebMCP `list_tasks` during cold boot. */
  const listReady = useRef(deferred());
  const insightsReqIdRef = useRef(0);
  const detailReqIdRef = useRef(0);
  const historyReqIdRef = useRef(0);

  const selectedTaskId = navigation?.taskId ?? null;
  const stateRef = useRef({ bridge, context, tasks, listLoaded, insights, settings, query, selectedTaskId, detail });
  stateRef.current = { bridge, context, tasks, listLoaded, insights, settings, query, selectedTaskId, detail };

  const setBridgeIfChanged = useCallback((next: ConnPanelHost) => {
    setBridge((prev) => (sameHost(prev, next) ? prev : next));
  }, []);

  /** Closes the history viewer: its content and any read in flight go at once. */
  const closeViewer = useCallback(() => {
    viewerSessionRef.current?.dispose();
    viewerSessionRef.current = null;
    setViewer(null);
  }, []);

  /** An invalidation: the viewer's content is cleared now, then read again. */
  const invalidateViewer = useCallback(() => {
    const session = viewerSessionRef.current;
    if (!session) return;
    session.invalidate();
    setViewerEpoch((n) => n + 1);
  }, []);

  /**
   * The open task is archived (`archived_at` newly read, here or by someone else): its history is
   * gone from Hub, so the viewer closes, every history read in flight is dropped and the history
   * shows as archived. A late answer can no longer bring purged content back.
   */
  const applyArchived = useCallback(
    (taskId: number, archivedAt: string) => {
      closeViewer();
      historyReqIdRef.current += 1;
      setHistory({ taskId, status: "archived", archived_at: archivedAt });
    },
    [closeViewer],
  );

  const updateSettings = useCallback((updater: (prev: BoardSettings) => BoardSettings) => {
    setSettings((prev) => {
      const next = updater(prev);
      saveBoardSettings(next);
      return next;
    });
  }, []);

  const loadTasks = useCallback(async (quiet: boolean) => {
    const activeBridge = stateRef.current.bridge;
    if (!activeBridge) return;
    const ticket = { seq: ++listReqIdRef.current, project: projectKeyOf(stateRef.current.context) };
    const stale = () =>
      !isCurrentReply(ticket, { seq: listReqIdRef.current, project: projectKeyOf(stateRef.current.context) });
    const hadTasks = stateRef.current.tasks.length > 0;
    if (!quiet && !hadTasks) setListLoaded(false);
    // React state for the render, and the snapshot the WebMCP tools read right away.
    const settle = (next: TaskSummary[] | null) => {
      if (next) setTasks(next);
      setListLoaded(true);
      publishListRead(stateRef.current, next, listReady.current.resolve);
    };
    const result = await readTaskList((path) => gatewayAnswer(activeBridge, path));
    if (stale()) return;
    if (!result.ok) {
      const effect = failedListReadEffect(result.error, { quiet, hasData: stateRef.current.tasks.length > 0 });
      if (effect.showError) setListError(result.error);
      if (effect.clearOpenTask) {
        // Revoked access or disabled Tasks: an open task must not stay readable either.
        setDetail(null);
        setDetailError(result.error);
        stateRef.current.detail = null;
        // An in-flight detail or history read must not bring the revoked task back.
        detailReqIdRef.current += 1;
        historyReqIdRef.current += 1;
        setHistory(null);
        closeViewer();
      }
      settle(effect.clearTasks ? [] : null);
      return;
    }
    // Omega links Instances by ID; read their workspaces best-effort.
    const hydrated = await hydrateTaskWorkspaces(result.tasks, (path) => gatewayJson(activeBridge, path));
    if (stale()) return;
    setListError(null);
    setNowMs(Date.now());
    settle(hydrated);
  }, [closeViewer]);

  const fetchInsights = useCallback(
    async (activeBridge: ConnPanelHost, period: InsightsPeriod): Promise<TaskInsights | null> => {
      try {
        const res = await orbitGatewaySend(activeBridge, "GET", `${ORBIT_BASE}/task-insights?period=${encodeURIComponent(period)}`);
        if (!res.error && res.body) return decodeTaskInsights(res.body, period);
      } catch {
        // Insights are best-effort and never block the task board.
      }
      return null;
    },
    [],
  );

  const loadInsights = useCallback(
    async (period: InsightsPeriod) => {
      const activeBridge = stateRef.current.bridge;
      if (!activeBridge) return;
      const reqId = ++insightsReqIdRef.current;
      // Another period's numbers never show under this one: dashes until it reads.
      if (stateRef.current.insights && stateRef.current.insights.period !== period) setInsights(null);
      const decoded = await fetchInsights(activeBridge, period);
      if (reqId !== insightsReqIdRef.current) return;
      // As in the native panel, a failed read shows dashes rather than older numbers.
      setInsights(decoded);
    },
    [fetchInsights],
  );

  const loadTaskDetail = useCallback(async (taskId: number, quiet: boolean) => {
    const activeBridge = stateRef.current.bridge;
    if (!activeBridge) return;
    const ticket = { seq: ++detailReqIdRef.current, project: projectKeyOf(stateRef.current.context) };
    if (!quiet) setDetailError(null);
    // A reply for another task, overtaken by a newer read, or read before a Project switch is dropped.
    const stale = () =>
      !isCurrentReply(ticket, { seq: detailReqIdRef.current, project: projectKeyOf(stateRef.current.context) }) ||
      stateRef.current.selectedTaskId !== taskId;
    const fail = (error: TasksError) => {
      const effect = failedReadEffect(error, { quiet, hasData: stateRef.current.detail?.id === taskId });
      if (effect.clearData) {
        setDetail(null);
        historyReqIdRef.current += 1;
        setHistory(null);
        closeViewer();
      }
      if (effect.showError) setDetailError(error);
    };
    // Reads only: opening a task wakes nothing.
    const result = await readTaskDetail((path) => gatewayAnswer(activeBridge, path), taskId, stateRef.current.detail);
    if (stale()) return;
    if (!result.ok) {
      fail(result.error);
      return;
    }
    const archivedAt = newlyArchived(stateRef.current.detail, result.detail);
    setDetail(result.detail);
    stateRef.current.detail = result.detail;
    setDetailError(null);
    if (archivedAt) applyArchived(taskId, archivedAt);
  }, [applyArchived, closeViewer]);

  /**
   * Reads the open task's history availability. Non-blocking: the detail and its retained
   * evidence show whatever this read does. A task already archived reads nothing. An answer for
   * a task no longer open, overtaken by a newer read, or read before an archive is not shown.
   */
  const loadHistory = useCallback(async (taskId: number, archivedAt: string | null) => {
    const activeBridge = stateRef.current.bridge;
    if (!activeBridge) return;
    const request = { seq: ++historyReqIdRef.current, taskId };
    setHistory((prev) =>
      archivedAt ? prev : prev && prev.taskId === taskId && prev.status !== "failed" ? prev : { taskId, status: "loading" },
    );
    const answer = await readTaskHistory((path) => gatewayAnswer(activeBridge, path), taskId, archivedAt);
    const shown = stateRef.current.detail;
    const settled = settleHistory(
      request,
      {
        seq: historyReqIdRef.current,
        selectedTaskId: stateRef.current.selectedTaskId,
        archivedAt: shown?.id === taskId ? shown.archived_at : null,
      },
      answer,
    );
    if (settled) setHistory(settled);
  }, []);

  const openTask = useCallback((taskId: number) => {
    closeViewer();
    if (stateRef.current.selectedTaskId !== taskId) {
      setDetail(null);
      setHistory(null);
      historyReqIdRef.current += 1;
      setExpandedSubtasks(new Set());
    }
    setNavigation({ taskId, subtaskId: null, tab: "brief" });
    setDetailError(null);
    setActionNotice(null);
    setActionPrompt(null);
    setActionResult(null);
    setSettingsOpen(false);
    setOpenSeq((n) => n + 1);
  }, [closeViewer]);

  const showBoard = useCallback(() => {
    closeViewer();
    // A detail or history read still in flight must not reopen the task.
    detailReqIdRef.current += 1;
    historyReqIdRef.current += 1;
    setNavigation(null);
    setDetail(null);
    setHistory(null);
    setDetailError(null);
    setActionNotice(null);
    setActionPrompt(null);
    setActionResult(null);
    setExpandedSubtasks(new Set());
  }, [closeViewer]);

  /**
   * Sends one action Hub offers for the open task, then shows Hub's answer: the task re-read
   * through `runTaskAction` (lib/loading.ts) and the board refreshed. Nothing is changed locally
   * on a guess; a refused or stale action shows why and what Hub offers now.
   */
  const runAction = useCallback(
    async (action: TaskActionName, feedback = "") => {
      const activeBridge = stateRef.current.bridge;
      const taskId = stateRef.current.selectedTaskId;
      const shown = stateRef.current.detail;
      if (!activeBridge || taskId === null || shown?.id !== taskId || pendingActionRef.current) return;
      const hub = shown.hub ?? null;
      const needsId = action === "wake" || action === "request_changes";
      const attempt = needsId && hub ? attemptFor(actionAttemptRef.current, taskId, action, attemptKey(action, hub, feedback)) : null;
      // `archive` is offered from the task's own detail, never from Hub's `available_actions`.
      const built =
        action === "archive" ? buildArchiveRequest(taskId, shown) : buildActionRequest(taskId, hub, action, attempt, feedback);
      setActionPrompt(null);
      if (!built.ok) {
        setActionResult({ kind: "refused", message: built.message });
        return;
      }
      actionAttemptRef.current = attempt;
      pendingActionRef.current = true;
      setPendingAction(action);
      setActionResult(null);
      const run = await runTaskAction(
        (method, path, body) => gatewaySend(activeBridge, method, path, body),
        built.request,
        shown,
      );
      pendingActionRef.current = false;
      setPendingAction(null);
      if (!keepsAttempt(run.outcome) && actionAttemptRef.current === attempt) actionAttemptRef.current = null;
      void loadTasks(true);
      if (stateRef.current.selectedTaskId !== taskId) return;
      // This read is newer than any still in flight.
      detailReqIdRef.current += 1;
      if (action === "archive" && run.outcome.kind === "done") {
        // Hub purged the history: nothing read before the archive may still show or arrive.
        closeViewer();
        historyReqIdRef.current += 1;
      }
      if (run.refreshed.ok) {
        const archivedAt = newlyArchived(stateRef.current.detail, run.refreshed.detail);
        setDetail(run.refreshed.detail);
        stateRef.current.detail = run.refreshed.detail;
        setDetailError(null);
        if (archivedAt) applyArchived(taskId, archivedAt);
      } else {
        const effect = failedReadEffect(run.refreshed.error, { quiet: true, hasData: true });
        if (effect.clearData) {
          setDetail(null);
          historyReqIdRef.current += 1;
          setHistory(null);
          closeViewer();
        }
        if (effect.showError) setDetailError(run.refreshed.error);
      }
      setActionResult(run.outcome);
    },
    [applyArchived, closeViewer, loadTasks],
  );

  const pressAction = useCallback(
    (action: TaskActionName) => {
      const prompt = promptFor(action);
      if (prompt) {
        setActionResult(null);
        setActionPrompt(prompt);
      } else void runAction(action);
    },
    [runAction],
  );

  const openPullRequest = useCallback(async (url: string) => {
    const activeBridge = stateRef.current.bridge;
    const trimmed = url.trim();
    if (!activeBridge || !trimmed) return;
    setActionNotice(null);
    try {
      const parts = parsePullRequestUrlParts(trimmed);
      if (parts) {
        const rawProjectId = stateRef.current.context?.projectId;
        const projectId = typeof rawProjectId === "string" && rawProjectId.trim() ? rawProjectId.trim() : null;
        await dispatchHostAction(activeBridge, {
          action: "openPullRequest",
          projectId,
          host: parts.host,
          repository: parts.repository,
          number: parts.number,
          url: parts.url,
        });
      } else {
        await dispatchHostAction(activeBridge, { action: "openExternal", url: trimmed });
      }
    } catch (err) {
      setActionNotice(err instanceof Error ? err.message : String(err));
    }
  }, []);

  /**
   * Opens a clicked agent. An agent on a removed task instance opens Hub's read-only history here
   * in the panel and never sends `openTaskAgent`; a live or sleeping one opens natively.
   */
  const openAgent = useCallback(async (open: AgentOpen) => {
    const activeBridge = stateRef.current.bridge;
    const taskId = stateRef.current.selectedTaskId;
    if (!activeBridge || taskId === null) return;
    setActionNotice(null);
    try {
      await routeAgentOpen(stateRef.current.detail, taskId, open, {
        dispatch: (action) => dispatchHostAction(activeBridge, { ...action }),
        showHistory: (agentId) => {
          viewerSessionRef.current?.dispose();
          viewerSessionRef.current = new HistoryViewerSession((path) => gatewayAnswer(activeBridge, path), taskId);
          const conn =
            open.environmentId && open.threadId ? { environment_id: open.environmentId, thread_id: open.threadId } : null;
          setViewer({ taskId, agentId, conn, title: open.title, detail: open.detail });
        },
      });
    } catch (err) {
      setActionNotice(err instanceof Error ? err.message : String(err));
    }
  }, []);

  /**
   * Shows the open task's bound Instance in Mission Control's Fleet (`openFleetInstance`).
   * Navigation only; sent only while the shown task still offers exactly that Instance, and a
   * refusal (an older Conn, a stale Instance) is shown without opening anything else.
   */
  const openFleet = useCallback(async (instanceId: number) => {
    const activeBridge = stateRef.current.bridge;
    const taskId = stateRef.current.selectedTaskId;
    if (!activeBridge || taskId === null) return;
    const shown = stateRef.current.detail;
    setActionNotice(null);
    const outcome = await openTaskInFleet(
      (action) => dispatchHostAction(activeBridge, { ...action }),
      shown?.id === taskId ? shown : null,
      instanceId,
    );
    if (!outcome.ok && stateRef.current.selectedTaskId === taskId) setActionNotice(outcome.message);
  }, []);

  const buildTools = useCallback(
    (): WebMcpTool[] =>
      buildTasksTools({
        state: () => stateRef.current,
        whenListReady: () =>
          Promise.race([
            listReady.current.promise,
            new Promise<void>((done) => setTimeout(done, LIST_READY_TIMEOUT_MS)),
          ]),
        openTask,
        showBoard,
        setQuery,
        updateSettings,
        fetchInsights: async (period) => {
          const activeBridge = stateRef.current.bridge;
          const fetched = activeBridge ? await fetchInsights(activeBridge, period) : null;
          // A read of the board's own period refreshes the strip too.
          if (fetched && period === stateRef.current.settings.insightPeriod) setInsights(fetched);
          return fetched;
        },
      }),
    [fetchInsights, openTask, showBoard, updateSettings],
  );

  useEffect(() => {
    bootstrapConnPanel({ onBridge: setBridgeIfChanged, onContext: setContext, tools: buildTools });
  }, [buildTools, setBridgeIfChanged]);

  useEffect(() => {
    const id = setInterval(() => setNowMs(Date.now()), CLOCK_TICK_MS);
    return () => clearInterval(id);
  }, []);

  // Data loads, Orbit realtime invalidations over SSE, and the fallback polls.
  useEffect(() => {
    if (!bridge) return;
    void loadTasks(false);
    const stopSse = subscribeConnEvents(bridge, ({ event, data }) => {
      if (event === "orbit.tasks.status" && data && typeof data === "object") {
        const s = (data as { status?: string }).status;
        if (s === "connecting" || s === "live" || s === "polling") setLiveStatus(s);
      } else if (event === "orbit.tasks.invalidation" && data && typeof data === "object") {
        void loadTasks(true);
        const taskId = (data as { taskId?: number }).taskId;
        const selected = stateRef.current.selectedTaskId;
        if (selected !== null && (taskId === undefined || taskId === selected)) {
          // The open history's content goes at once; it is read again only if Hub still has it.
          invalidateViewer();
          void loadTaskDetail(selected, true);
        }
      }
    });
    const listPoll = setInterval(() => {
      void loadTasks(true);
      const selected = stateRef.current.selectedTaskId;
      if (selected !== null) void loadTaskDetail(selected, true);
    }, LIST_POLL_MS);
    const insightsPoll = setInterval(() => void loadInsights(stateRef.current.settings.insightPeriod), INSIGHTS_POLL_MS);
    // The iPhone host has no event stream: coming back to the foreground reads the board again.
    const onVisible = () => {
      if (document.visibilityState !== "visible") return;
      void loadTasks(true);
      const selected = stateRef.current.selectedTaskId;
      if (selected !== null) void loadTaskDetail(selected, true);
    };
    const pollsOnForeground = bridge.kind === "webkit" && typeof document !== "undefined";
    if (pollsOnForeground) document.addEventListener("visibilitychange", onVisible);
    return () => {
      stopSse();
      clearInterval(listPoll);
      clearInterval(insightsPoll);
      if (pollsOnForeground) document.removeEventListener("visibilitychange", onVisible);
    };
  }, [bridge, invalidateViewer, loadInsights, loadTaskDetail, loadTasks]);

  // A Project switch drops every read still in flight for the old Project and reads again.
  const projectKey = projectKeyOf(context);
  const shownProjectKey = useRef(projectKey);
  useEffect(() => {
    if (shownProjectKey.current === projectKey) return;
    shownProjectKey.current = projectKey;
    listReqIdRef.current += 1;
    detailReqIdRef.current += 1;
    setActionNotice(null);
    closeViewer();
    if (!bridge) return;
    void loadTasks(true);
    const selected = stateRef.current.selectedTaskId;
    if (selected !== null) void loadTaskDetail(selected, true);
  }, [bridge, closeViewer, loadTaskDetail, loadTasks, projectKey]);

  useEffect(() => {
    if (bridge && selectedTaskId !== null) void loadTaskDetail(selectedTaskId, false);
  }, [bridge, loadTaskDetail, openSeq, selectedTaskId]);

  // History availability loads once the open task's detail names its `archived_at`: on open, on a
  // reopen, and again when the task is archived. Quiet detail refreshes read no history.
  const shownDetail = detail && detail.id === selectedTaskId ? detail : null;
  const historyTaskId = shownDetail?.id ?? null;
  const historyArchivedAt = shownDetail?.archived_at ?? null;
  useEffect(() => {
    if (bridge && historyTaskId !== null) void loadHistory(historyTaskId, historyArchivedAt);
  }, [bridge, loadHistory, openSeq, historyTaskId, historyArchivedAt]);

  useEffect(() => {
    if (bridge) void loadInsights(settings.insightPeriod);
  }, [bridge, loadInsights, settings.insightPeriod]);

  // Escape closes the settings menu first, then an open insight chart.
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      if (settingsOpen) {
        setSettingsOpen(false);
        event.preventDefault();
      } else if (expandedInsight) {
        setExpandedInsight(null);
        event.preventDefault();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [expandedInsight, settingsOpen]);

  const listTitle = useMemo(
    () => (selectedTaskId !== null ? tasks.find((t) => t.id === selectedTaskId)?.title ?? null : null),
    [selectedTaskId, tasks],
  );

  const platform = panelPlatform(bridge);
  let body: React.ReactNode;
  const viewerSession = viewerSessionRef.current;
  if (navigation && viewer && viewer.taskId === navigation.taskId && viewerSession && !viewerSession.isDisposed) {
    const shownTask = detail?.id === navigation.taskId ? detail : null;
    const agent = shownTask?.agents.find((a) => a.id === viewer.agentId) ?? { id: viewer.agentId, conn: viewer.conn };
    body = (
      <TaskHistoryView
        taskId={viewer.taskId}
        title={viewer.title}
        detail={viewer.detail}
        agent={agent}
        history={history?.taskId === viewer.taskId ? history : null}
        archivedAt={shownTask?.archived_at ?? null}
        session={viewerSession}
        epoch={viewerEpoch}
        onClose={closeViewer}
      />
    );
  } else if (navigation) {
    body = (
      <TaskDetailView
        key={navigation.taskId}
        navigation={navigation}
        detail={detail?.id === navigation.taskId ? detail : null}
        error={detailError}
        listTitle={listTitle}
        liveStatus={liveStatus}
        notice={actionNotice}
        expandedSubtasks={expandedSubtasks}
        onBack={showBoard}
        onRetry={() => void loadTaskDetail(navigation.taskId, false)}
        onOpenSubtask={(subtaskId, tab) => {
          closeViewer();
          setNavigation((prev) => (prev ? { ...prev, subtaskId, tab: tab ?? "brief" } : prev));
        }}
        onSetTab={(tab: TasksDetailTab) => {
          closeViewer();
          setNavigation((prev) => (prev ? { ...prev, tab } : prev));
        }}
        onToggleSubtask={(id) =>
          setExpandedSubtasks((prev) => {
            const next = new Set(prev);
            if (!next.delete(id)) next.add(id);
            return next;
          })
        }
        onOpenPullRequest={(url) => void openPullRequest(url)}
        onOpenAgent={(open) => void openAgent(open)}
        onOpenFleetInstance={(instanceId) => void openFleet(instanceId)}
        history={history}
        actions={{
          offered: detail?.id === navigation.taskId ? taskActions(detail) : [],
          pending: pendingAction,
          prompt: actionPrompt,
          result: actionResult,
          onPress: pressAction,
          onConfirm: (action, feedback) => void runAction(action, feedback),
          onDismissPrompt: () => setActionPrompt(null),
          onDismissResult: () => setActionResult(null),
        }}
      />
    );
  } else if (!bridge || (!listLoaded && tasks.length === 0)) {
    body = <LoadingState label="Loading Orbit tasks" />;
  } else if (listError && tasks.length === 0) {
    const notice = tasksErrorNotice(listError);
    body = (
      <EmptyState
        icon={notice.icon}
        title={notice.title}
        description={listError.message}
        actions={[{ label: "Try again", icon: "refresh", onClick: () => void loadTasks(false) }]}
      />
    );
  } else if (tasks.length === 0) {
    body = <EmptyState icon="checklist" title="No tasks" description="Tasks Orbit runs for this project show here." />;
  } else {
    body = (
      <>
        {actionNotice ? (
          <div className="m-1 flex items-center gap-2 rounded-lg bg-warning/10 px-3 py-2 text-ui text-warning">
            <span className="min-w-0 flex-1">{actionNotice}</span>
            <IconButton icon="close" label="Dismiss" onClick={() => setActionNotice(null)} />
          </div>
        ) : null}
        <Board
          platform={platform}
          onRefresh={platform === "mobile" ? () => void loadTasks(false) : undefined}
          tasks={tasks}
          insights={insightsShownFor(insights, settings.insightPeriod)}
          query={query}
          settings={settings}
          settingsOpen={settingsOpen}
          expandedInsight={expandedInsight}
          nowMs={nowMs}
          onQueryChange={setQuery}
          onToggleSettings={() => setSettingsOpen((open) => !open)}
          onToggleLane={(lane: TaskLane) =>
            updateSettings((prev) => ({
              ...prev,
              hiddenLanes: prev.hiddenLanes.includes(lane)
                ? prev.hiddenLanes.filter((l) => l !== lane)
                : normalizeHiddenLanes([...prev.hiddenLanes, lane]),
            }))
          }
          onToggleInsight={(id) => {
            if (expandedInsight === id) setExpandedInsight(null);
            updateSettings((prev) => ({
              ...prev,
              hiddenInsights: prev.hiddenInsights.includes(id)
                ? prev.hiddenInsights.filter((i) => i !== id)
                : [...prev.hiddenInsights, id],
            }));
          }}
          onSetPeriod={(period) => updateSettings((prev) => ({ ...prev, insightPeriod: period }))}
          onExpandInsight={setExpandedInsight}
          onOpenTask={openTask}
          onOpenPullRequest={(url) => void openPullRequest(url)}
        />
      </>
    );
  }

  return (
    <main
      aria-label="Tasks"
      data-platform={platform}
      className="flex h-full min-h-0 w-full flex-col overflow-hidden bg-background text-foreground"
      onMouseDown={() => {
        if (settingsOpen) setSettingsOpen(false);
      }}
    >
      {body}
    </main>
  );
}
