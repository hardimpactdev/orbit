import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { bootstrapConnPanel, connRpc, dispatchHostAction, subscribeConnEvents } from "@/bridge";
import { EmptyState, IconButton, LoadingState, Notice, PillButton } from "@/components/chrome";
import { IssueRow } from "@/components/IssueRow";
import { LinkPullRequestDialog } from "@/components/LinkPullRequestDialog";
import { PullRequestRow } from "@/components/PullRequestRow";
import { SectionLabel } from "@/components/rows";
import {
  buildChangeRequestUrl,
  findProjectForLink,
  formatFooterSummary,
  isSafeHttpUrl,
  parseProjectRepoInfo,
  parseServerCapabilities,
  parseThreadLinkedData,
  pullRequestKey,
  pullRequestListLines,
  resolveLinkPullRequestInput,
  resolveThreadPullRequestChains,
  threadIssueKey,
  visibleThreadPullRequests,
} from "@/lib/linkedItems";
import type {
  BreakdownState,
  ChangeBreakdown,
  ConnPanelBridgeConfig,
  ConnPanelContext,
  IssueDetailSummary,
  ProjectRepoInfo,
  ServerCapabilities,
  ThreadIssueLink,
  ThreadLinkedData,
  ThreadPullRequestLink,
  WebMcpTool,
} from "@/types";

type LoadState =
  | { kind: "loading" }
  | { kind: "ready"; data: ThreadLinkedData }
  | { kind: "error"; message: string };

const DEFAULT_CAPABILITIES: ServerCapabilities = {
  pullRequests: true,
  threadPullRequestLinking: true,
  threadPullRequestWatch: true,
  issues: true,
};

function normalizeOptionalId(value: unknown): string | null {
  if (typeof value !== "string") return null;
  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : null;
}

function isValidIssueDetailSummary(detail: unknown): detail is IssueDetailSummary {
  if (!detail || typeof detail !== "object") return false;
  const obj = detail as Record<string, unknown>;
  if (typeof obj.title !== "string") return false;
  const state = obj.state;
  if (!state || typeof state !== "object") return false;
  const stateObj = state as Record<string, unknown>;
  return (
    (stateObj.category === "open" || stateObj.category === "closed") &&
    typeof stateObj.name === "string"
  );
}

function breakdownFingerprint(link: ThreadPullRequestLink): string {
  const snap = link.snapshot;
  return `${snap?.syncedAt ?? ""}|${snap?.additions ?? ""}|${snap?.deletions ?? ""}|${snap?.changedFiles ?? ""}`;
}

function parsePrRefArgs(input: Record<string, unknown>): {
  host: string;
  repository: string;
  number: number;
} {
  const host = normalizeOptionalId(input.host);
  if (!host) {
    throw new Error("host must be a non-empty string.");
  }
  const repository = normalizeOptionalId(input.repository);
  if (!repository) {
    throw new Error("repository must be a non-empty string.");
  }
  const number = input.number;
  if (typeof number !== "number" || !Number.isSafeInteger(number) || number < 1) {
    throw new Error("number must be an integer >= 1.");
  }
  return { host, repository, number };
}

function contextsEqual(a: ConnPanelContext | null, b: ConnPanelContext): boolean {
  return (
    a !== null &&
    a.ownerKey === b.ownerKey &&
    a.threadId === b.threadId &&
    a.projectId === b.projectId &&
    a.workspaceRoot === b.workspaceRoot
  );
}

export function App() {
  const [bridge, setBridge] = useState<ConnPanelBridgeConfig | null>(null);
  const [context, setContext] = useState<ConnPanelContext | null>(null);
  const [connected, setConnected] = useState<boolean>(true);
  const [capabilities, setCapabilities] = useState<ServerCapabilities>(DEFAULT_CAPABILITIES);
  const [projects, setProjects] = useState<Record<string, ProjectRepoInfo>>({});
  const [loadState, setLoadState] = useState<LoadState>({ kind: "loading" });
  const [issueDetails, setIssueDetails] = useState<Record<string, IssueDetailSummary>>({});
  const [breakdowns, setBreakdowns] = useState<Record<string, BreakdownState>>({});
  const [openBreakdownKey, setOpenBreakdownKey] = useState<string | null>(null);
  const [openMenuKey, setOpenMenuKey] = useState<string | null>(null);
  const [actionNotice, setActionNotice] = useState<string | null>(null);
  const [copiedKey, setCopiedKey] = useState<string | null>(null);
  const [nowMs, setNowMs] = useState<number>(() => Date.now());

  // Link Pull Request modal state
  const [linkDialogOpen, setLinkDialogOpen] = useState(false);
  const [linkInput, setLinkInput] = useState("");
  const [linkDirty, setLinkDirty] = useState(false);
  const [linkPending, setLinkPending] = useState(false);
  const [linkError, setLinkError] = useState<string | null>(null);

  const loadGenRef = useRef(0);
  const threadSessionRef = useRef(0);
  const loadedForRef = useRef<{ bridgeKey: string; threadId: string | null } | null>(null);
  const inFlightReloadRef = useRef<{
    key: string;
    generation: number;
    promise: Promise<ThreadLinkedData | null>;
  } | null>(null);
  const commandSeqRef = useRef(0);
  const issueDetailsRef = useRef<Record<string, IssueDetailSummary>>({});
  const inFlightIssuesRef = useRef<Set<string>>(new Set());
  const breakdownMetaRef = useRef<Record<string, string>>({});
  const copyTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const linkReturnFocusRef = useRef<HTMLElement | null>(null);

  const stateRef = useRef({
    bridge,
    context,
    capabilities,
    projects,
    loadState,
    nowMs,
  });
  stateRef.current.capabilities = capabilities;
  stateRef.current.nowMs = nowMs;

  const getBridgeKey = (b: ConnPanelBridgeConfig | null): string =>
    b ? `${b.url}\0${b.token}` : "";

  const setLoadStateSynced = useCallback((next: LoadState) => {
    stateRef.current.loadState = next;
    setLoadState(next);
  }, []);

  const setBridgeSynced = useCallback(
    (next: ConnPanelBridgeConfig) => {
      const cur = stateRef.current.bridge;
      if (cur && cur.url === next.url && cur.token === next.token) {
        return;
      }
      stateRef.current.bridge = next;
      threadSessionRef.current += 1;
      loadGenRef.current += 1;
      loadedForRef.current = null;
      inFlightReloadRef.current = null;
      setLoadStateSynced({ kind: "loading" });
      setBridge(next);
    },
    [setLoadStateSynced],
  );

  const setContextSynced = useCallback(
    (next: ConnPanelContext) => {
      if (contextsEqual(stateRef.current.context, next)) {
        return;
      }
      const threadChanged = (stateRef.current.context?.threadId ?? null) !== (next.threadId ?? null);
      stateRef.current.context = next;
      if (threadChanged) {
        threadSessionRef.current += 1;
        loadGenRef.current += 1;
        loadedForRef.current = null;
        inFlightReloadRef.current = null;
        setLoadStateSynced({ kind: "loading" });
      }
      setContext(next);
    },
    [setLoadStateSynced],
  );

  const setProjectsSynced = useCallback(
    (updater: (prev: Record<string, ProjectRepoInfo>) => Record<string, ProjectRepoInfo>) => {
      const next = updater(stateRef.current.projects);
      stateRef.current.projects = next;
      setProjects(next);
    },
    [],
  );

  const nextCommandId = useCallback((verb: string): string => {
    commandSeqRef.current += 1;
    return `linked-items-${verb}-${Date.now()}-${commandSeqRef.current}`;
  }, []);

  // Stable, so an open row menu keeps its focus across re-renders.
  const closeMenu = useCallback(() => setOpenMenuKey(null), []);

  const currentProject = useMemo((): ProjectRepoInfo | null => {
    const pid =
      normalizeOptionalId(loadState.kind === "ready" ? loadState.data.projectId : null) ??
      normalizeOptionalId(context?.projectId);
    if (pid && projects[pid]) return projects[pid];
    if (context?.workspaceRoot) {
      return Object.values(projects).find((p) => p.workspaceRoot === context.workspaceRoot) ?? null;
    }
    return null;
  }, [context?.projectId, context?.workspaceRoot, loadState, projects]);

  const fetchIssueDetails = useCallback(
    async (
      activeBridge: ConnPanelBridgeConfig,
      issues: readonly ThreadIssueLink[],
      session: number,
      caps: ServerCapabilities,
    ) => {
      if (!caps.issues || issues.length === 0) return;
      const missing: Array<{ key: string; issue: ThreadIssueLink }> = [];
      for (const issue of issues) {
        const key = threadIssueKey(issue);
        if (issueDetailsRef.current[key] || inFlightIssuesRef.current.has(key)) {
          continue;
        }
        inFlightIssuesRef.current.add(key);
        missing.push({ key, issue });
      }
      if (missing.length === 0) return;

      const results = await Promise.allSettled(
        missing.map(async ({ key, issue }) => {
          try {
            const detail = await connRpc<unknown>(activeBridge, "issues.detail", {
              projectId: issue.projectId,
              tracker: issue.tracker,
              host: issue.host,
              scope: issue.scope,
              key: issue.key,
            });
            return { key, detail };
          } finally {
            inFlightIssuesRef.current.delete(key);
          }
        }),
      );

      if (threadSessionRef.current !== session) return;
      const updates: Record<string, IssueDetailSummary> = {};
      let hasUpdates = false;
      for (const settled of results) {
        if (settled.status !== "fulfilled") continue;
        const { key, detail } = settled.value;
        if (isValidIssueDetailSummary(detail)) {
          issueDetailsRef.current[key] = detail;
          updates[key] = detail;
          hasUpdates = true;
        }
      }
      if (hasUpdates) {
        setIssueDetails((prev) => ({ ...prev, ...updates }));
      }
    },
    [],
  );

  const invalidateStaleBreakdowns = useCallback((prs: readonly ThreadPullRequestLink[]) => {
    const fingerprints = new Map<string, string>();
    for (const pr of prs) {
      fingerprints.set(pullRequestKey(pr), breakdownFingerprint(pr));
    }
    const staleKeys = new Set<string>();
    for (const [key, cachedFp] of Object.entries(breakdownMetaRef.current)) {
      if (fingerprints.get(key) !== cachedFp) {
        staleKeys.add(key);
      }
    }
    if (staleKeys.size > 0) {
      for (const key of staleKeys) {
        delete breakdownMetaRef.current[key];
      }
      setBreakdowns((prev) => {
        let changed = false;
        const next = { ...prev };
        for (const key of staleKeys) {
          if (key in next) {
            delete next[key];
            changed = true;
          }
        }
        return changed ? next : prev;
      });
    }
    setOpenBreakdownKey((prev) =>
      prev && (staleKeys.has(prev) || !fingerprints.has(prev)) ? null : prev,
    );
  }, []);

  const applyThreadData = useCallback(
    (
      data: ThreadLinkedData,
      activeBridge: ConnPanelBridgeConfig,
      threadId: string | null,
      session: number,
    ) => {
      loadedForRef.current = { bridgeKey: getBridgeKey(activeBridge), threadId };
      setNowMs(Date.now());
      setLoadStateSynced({ kind: "ready", data });
      invalidateStaleBreakdowns(data.pullRequests);
      void fetchIssueDetails(activeBridge, data.issues, session, stateRef.current.capabilities);
    },
    [fetchIssueDetails, invalidateStaleBreakdowns, setLoadStateSynced],
  );

  const reloadThread = useCallback(
    async (
      quiet: boolean,
      options?: { joinInFlight?: boolean },
    ): Promise<ThreadLinkedData | null> => {
      const activeBridge = stateRef.current.bridge;
      const activeContext = stateRef.current.context;
      if (!activeBridge || !activeContext) {
        return null;
      }
      const threadId = activeContext.threadId ?? null;
      if (!threadId) {
        loadGenRef.current += 1;
        inFlightReloadRef.current = null;
        const emptyData: ThreadLinkedData = {
          projectId: normalizeOptionalId(activeContext.projectId),
          pullRequests: [],
          issues: [],
        };
        loadedForRef.current = { bridgeKey: getBridgeKey(activeBridge), threadId: null };
        setLoadStateSynced({ kind: "ready", data: emptyData });
        return emptyData;
      }

      const rKey = `${getBridgeKey(activeBridge)}\0${threadId}`;
      if (options?.joinInFlight && inFlightReloadRef.current?.key === rKey) {
        return await inFlightReloadRef.current.promise;
      }

      const generation = ++loadGenRef.current;
      const session = threadSessionRef.current;
      if (!quiet) {
        setLoadStateSynced({ kind: "loading" });
      }

      const resolveAfterPreemption = async (): Promise<ThreadLinkedData | null> => {
        const activeInFlight = inFlightReloadRef.current;
        if (activeInFlight && activeInFlight.key === rKey && activeInFlight.generation !== generation) {
          return await activeInFlight.promise;
        }
        const curLoaded = loadedForRef.current;
        if (
          curLoaded &&
          curLoaded.bridgeKey === getBridgeKey(activeBridge) &&
          curLoaded.threadId === threadId &&
          stateRef.current.loadState.kind === "ready"
        ) {
          return stateRef.current.loadState.data;
        }
        return null;
      };

      const run = (async (): Promise<ThreadLinkedData | null> => {
        try {
          const projection = await connRpc<Record<string, unknown>>(
            activeBridge,
            "orchestration.getThreadProjection",
            { threadId },
          );
          if (loadGenRef.current !== generation) {
            return await resolveAfterPreemption();
          }
          const threadJson =
            projection && typeof projection === "object" && "thread" in projection
              ? projection.thread
              : projection;
          const data = parseThreadLinkedData(threadJson);
          applyThreadData(data, activeBridge, threadId, session);
          return data;
        } catch (err) {
          if (loadGenRef.current !== generation) {
            return await resolveAfterPreemption();
          }
          if (!quiet || stateRef.current.loadState.kind !== "ready") {
            setLoadStateSynced({
              kind: "error",
              message: err instanceof Error ? err.message : String(err),
            });
          }
          return stateRef.current.loadState.kind === "ready"
            ? stateRef.current.loadState.data
            : null;
        } finally {
          if (inFlightReloadRef.current?.generation === generation) {
            inFlightReloadRef.current = null;
          }
        }
      })();

      inFlightReloadRef.current = { key: rKey, generation, promise: run };
      return await run;
    },
    [applyThreadData, setLoadStateSynced],
  );

  const openPullRequest = useCallback(async (link: ThreadPullRequestLink) => {
    const activeBridge = stateRef.current.bridge;
    if (!activeBridge) return;
    setOpenMenuKey(null);
    const safeUrl = isSafeHttpUrl(link.url);
    if (!safeUrl) {
      setActionNotice("Pull request has an invalid URL.");
      return;
    }
    const threadProjectId =
      normalizeOptionalId(
        stateRef.current.loadState.kind === "ready" ? stateRef.current.loadState.data.projectId : null,
      ) ?? normalizeOptionalId(stateRef.current.context?.projectId);
    const projectId = findProjectForLink(
      Object.values(stateRef.current.projects),
      threadProjectId,
      link,
    );
    try {
      setActionNotice(null);
      await dispatchHostAction(activeBridge, {
        action: "openPullRequest",
        ...(projectId ? { projectId } : {}),
        host: link.host,
        repository: link.repository,
        number: link.number,
        url: safeUrl,
      });
    } catch (err) {
      setActionNotice(err instanceof Error ? err.message : String(err));
    }
  }, []);

  const openIssue = useCallback(async (issue: ThreadIssueLink) => {
    const activeBridge = stateRef.current.bridge;
    if (!activeBridge) return;
    setOpenMenuKey(null);
    const safeUrl = isSafeHttpUrl(issue.url);
    if (!safeUrl) {
      setActionNotice("Issue has an invalid URL.");
      return;
    }
    try {
      setActionNotice(null);
      await dispatchHostAction(activeBridge, {
        action: "openIssue",
        projectId: issue.projectId,
        tracker: issue.tracker,
        host: issue.host,
        scope: issue.scope,
        key: issue.key,
        displayKey: issue.displayKey,
        url: safeUrl,
      });
    } catch (err) {
      setActionNotice(err instanceof Error ? err.message : String(err));
    }
  }, []);

  const openExternalUrl = useCallback(async (rawUrl: string) => {
    const activeBridge = stateRef.current.bridge;
    if (!activeBridge) return;
    const safeUrl = isSafeHttpUrl(rawUrl);
    if (!safeUrl) {
      setActionNotice("Cannot open invalid URL.");
      return;
    }
    try {
      setActionNotice(null);
      await dispatchHostAction(activeBridge, {
        action: "openExternal",
        url: safeUrl,
      });
    } catch (err) {
      setActionNotice(err instanceof Error ? err.message : String(err));
    }
  }, []);

  const setWatching = useCallback(
    async (
      link: Pick<ThreadPullRequestLink, "host" | "repository" | "number">,
      watching: boolean,
      until?: "checks" | "merged",
    ) => {
      const activeBridge = stateRef.current.bridge;
      const threadId = stateRef.current.context?.threadId;
      if (!activeBridge || !threadId) {
        throw new Error("No active thread is selected.");
      }
      setOpenMenuKey(null);
      setActionNotice(null);
      const payload: Record<string, unknown> = {
        type: "thread.pull-request.watch",
        commandId: nextCommandId("watch"),
        threadId,
        host: link.host,
        repository: link.repository,
        number: link.number,
        watching,
      };
      if (until) payload.until = until;
      await connRpc(activeBridge, "orchestration.dispatchCommand", payload);
      await reloadThread(true);
    },
    [nextCommandId, reloadThread],
  );

  const unlinkPullRequest = useCallback(
    async (link: Pick<ThreadPullRequestLink, "host" | "repository" | "number">) => {
      const activeBridge = stateRef.current.bridge;
      const threadId = stateRef.current.context?.threadId;
      if (!activeBridge || !threadId) {
        throw new Error("No active thread is selected.");
      }
      setOpenMenuKey(null);
      setOpenBreakdownKey(null);
      setActionNotice(null);
      await connRpc(activeBridge, "orchestration.dispatchCommand", {
        type: "thread.pull-request.unlink",
        commandId: nextCommandId("unlink"),
        threadId,
        host: link.host,
        repository: link.repository,
        number: link.number,
      });
      await reloadThread(true);
    },
    [nextCommandId, reloadThread],
  );

  const linkPullRequestByInput = useCallback(
    async (rawInput: string) => {
      const activeBridge = stateRef.current.bridge;
      const threadId = stateRef.current.context?.threadId;
      if (!activeBridge || !threadId) {
        throw new Error("The thread's environment is not available.");
      }
      const pid =
        normalizeOptionalId(
          stateRef.current.loadState.kind === "ready"
            ? stateRef.current.loadState.data.projectId
            : null,
        ) ?? normalizeOptionalId(stateRef.current.context?.projectId);
      const proj =
        (pid && stateRef.current.projects[pid]) ||
        (stateRef.current.context?.workspaceRoot
          ? Object.values(stateRef.current.projects).find(
              (p) => p.workspaceRoot === stateRef.current.context?.workspaceRoot,
            ) ?? null
          : null);
      const resolution = resolveLinkPullRequestInput(rawInput, proj);
      if (resolution.kind === "empty") {
        throw new Error("Enter a pull request URL or number.");
      }
      if (resolution.kind === "error") {
        throw new Error(resolution.message);
      }
      const { parsed } = resolution;
      await connRpc(activeBridge, "orchestration.dispatchCommand", {
        type: "thread.pull-request.link",
        commandId: nextCommandId("link"),
        threadId,
        host: parsed.host,
        repository: parsed.repository,
        number: parsed.number,
        url: parsed.url,
        source: "manual",
      });
      await reloadThread(true);
      return parsed;
    },
    [nextCommandId, reloadThread],
  );

  const toggleBreakdown = useCallback(
    async (key: string, link: ThreadPullRequestLink) => {
      setOpenMenuKey(null);
      if (openBreakdownKey === key) {
        setOpenBreakdownKey(null);
        return;
      }
      setOpenBreakdownKey(key);
      const existing = breakdowns[key];
      if (existing && existing.kind !== "error") return;
      const activeBridge = stateRef.current.bridge;
      if (!activeBridge) return;
      const session = threadSessionRef.current;
      const fp = breakdownFingerprint(link);
      const threadProjectId =
        normalizeOptionalId(
          stateRef.current.loadState.kind === "ready"
            ? stateRef.current.loadState.data.projectId
            : null,
        ) ?? normalizeOptionalId(stateRef.current.context?.projectId);
      const projectId = findProjectForLink(
        Object.values(stateRef.current.projects),
        threadProjectId,
        link,
      );
      if (!projectId) {
        setBreakdowns((prev) => ({
          ...prev,
          [key]: { kind: "error", message: "Project not found for pull request." },
        }));
        return;
      }
      setBreakdowns((prev) => ({ ...prev, [key]: { kind: "loading" } }));
      try {
        const result = await connRpc<ChangeBreakdown | null>(
          activeBridge,
          "pullRequests.changeBreakdown",
          {
            projectId,
            host: link.host,
            repository: link.repository,
            number: link.number,
          },
        );
        if (threadSessionRef.current !== session) {
          return;
        }
        const latestPr =
          stateRef.current.loadState.kind === "ready"
            ? stateRef.current.loadState.data.pullRequests.find((pr) => pullRequestKey(pr) === key)
            : undefined;
        if (!latestPr || breakdownFingerprint(latestPr) !== fp) {
          setBreakdowns((prev) => {
            if (!(key in prev)) return prev;
            const next = { ...prev };
            delete next[key];
            return next;
          });
          setOpenBreakdownKey((prev) => (prev === key ? null : prev));
          return;
        }
        breakdownMetaRef.current[key] = fp;
        setBreakdowns((prev) => ({ ...prev, [key]: { kind: "ready", data: result } }));
      } catch (err) {
        if (threadSessionRef.current !== session) {
          return;
        }
        setBreakdowns((prev) => ({
          ...prev,
          [key]: {
            kind: "error",
            message: err instanceof Error ? err.message : String(err),
          },
        }));
      }
    },
    [breakdowns, openBreakdownKey],
  );

  const buildTools = useCallback((): WebMcpTool[] => {
    return [
      {
        name: "list_linked_items",
        description:
          "List the active thread's linked pull requests (including stack chains) and linked issues.",
        annotations: { readOnlyHint: true, idempotentHint: true },
        inputSchema: { type: "object", properties: {} },
        execute: async () => {
          const curBefore = stateRef.current;
          const expectedBridgeKey = getBridgeKey(curBefore.bridge);
          const expectedThreadId = curBefore.context?.threadId ?? null;
          const isLoadedForCurrent =
            loadedForRef.current !== null &&
            loadedForRef.current.bridgeKey === expectedBridgeKey &&
            loadedForRef.current.threadId === expectedThreadId;

          let data: ThreadLinkedData | null =
            isLoadedForCurrent && curBefore.loadState.kind === "ready"
              ? curBefore.loadState.data
              : null;
          if (!data) {
            data = await reloadThread(true, { joinInFlight: true });
          }
          const cur = stateRef.current;
          const resolvedData =
            data ??
            (cur.loadState.kind === "ready" &&
            loadedForRef.current?.bridgeKey === getBridgeKey(cur.bridge) &&
            loadedForRef.current?.threadId === (cur.context?.threadId ?? null)
              ? cur.loadState.data
              : null);
          const visible = resolvedData ? visibleThreadPullRequests(resolvedData.pullRequests) : [];
          return {
            threadId: cur.context?.threadId ?? null,
            projectId:
              normalizeOptionalId(resolvedData?.projectId) ??
              normalizeOptionalId(cur.context?.projectId),
            capabilities: cur.capabilities,
            pullRequests: visible,
            chains: resolveThreadPullRequestChains(visible),
            issues: resolvedData?.issues ?? [],
          };
        },
      },
      {
        name: "link_pull_request",
        description: "Link a pull request to the active thread by URL or PR number (e.g. '#123').",
        inputSchema: {
          type: "object",
          properties: {
            input: {
              type: "string",
              description: "Full pull request URL or PR number such as '#123'.",
            },
          },
          required: ["input"],
        },
        execute: async (input) => {
          if (typeof input.input !== "string" || !input.input.trim()) {
            throw new Error("input must be a non-empty pull request URL or number.");
          }
          const parsed = await linkPullRequestByInput(input.input);
          return { ok: true, linked: parsed };
        },
      },
      {
        name: "unlink_pull_request",
        description: "Unlink a pull request from the active thread.",
        annotations: { destructiveHint: true },
        inputSchema: {
          type: "object",
          properties: {
            host: { type: "string" },
            repository: { type: "string" },
            number: { type: "integer", minimum: 1 },
          },
          required: ["host", "repository", "number"],
        },
        execute: async (input) => {
          const ref = parsePrRefArgs(input);
          await unlinkPullRequest(ref);
          return { ok: true };
        },
      },
      {
        name: "set_watch",
        description: "Enable or disable watch mode for a linked pull request on the active thread.",
        inputSchema: {
          type: "object",
          properties: {
            host: { type: "string" },
            repository: { type: "string" },
            number: { type: "integer", minimum: 1 },
            enabled: { type: "boolean" },
            until: { type: "string", enum: ["checks", "merged"] },
          },
          required: ["host", "repository", "number", "enabled"],
        },
        execute: async (input) => {
          const ref = parsePrRefArgs(input);
          if (typeof input.enabled !== "boolean") {
            throw new Error("enabled must be a boolean.");
          }
          let until: "checks" | "merged" | undefined;
          if (input.until !== undefined && input.until !== null) {
            if (input.until !== "checks" && input.until !== "merged") {
              throw new Error('until must be "checks" or "merged".');
            }
            until = input.until;
          }
          await setWatching(ref, input.enabled, until);
          return { ok: true };
        },
      },
      {
        name: "open_pull_request",
        description: "Open a linked pull request in Conn's Pull request panel.",
        inputSchema: {
          type: "object",
          properties: {
            host: { type: "string" },
            repository: { type: "string" },
            number: { type: "integer", minimum: 1 },
            url: { type: "string" },
            projectId: { type: "string" },
          },
          required: ["host", "repository", "number"],
        },
        execute: async (input) => {
          const activeBridge = stateRef.current.bridge;
          if (!activeBridge) throw new Error("Bridge unavailable");
          const { host, repository, number } = parsePrRefArgs(input);
          const allProjects = Object.values(stateRef.current.projects);
          const threadProjectId =
            normalizeOptionalId(
              stateRef.current.loadState.kind === "ready"
                ? stateRef.current.loadState.data.projectId
                : null,
            ) ?? normalizeOptionalId(stateRef.current.context?.projectId);

          let explicitProjectId: string | null = null;
          if (input.projectId !== undefined && input.projectId !== null) {
            if (typeof input.projectId !== "string") {
              throw new Error("projectId must be a string.");
            }
            explicitProjectId = normalizeOptionalId(input.projectId);
          }
          const projectId =
            explicitProjectId ??
            findProjectForLink(allProjects, threadProjectId, { host, repository });

          let url: string | null = null;
          if (input.url !== undefined && input.url !== null) {
            url = isSafeHttpUrl(input.url);
            if (!url) {
              throw new Error("url must be a valid http(s) URL.");
            }
          } else {
            const targetKey = pullRequestKey({ host, repository, number });
            const linkedPr =
              stateRef.current.loadState.kind === "ready"
                ? stateRef.current.loadState.data.pullRequests.find(
                    (pr) => pullRequestKey(pr) === targetKey,
                  )
                : undefined;
            const existingUrl = linkedPr ? isSafeHttpUrl(linkedPr.url) : null;
            if (existingUrl) {
              url = existingUrl;
            } else {
              const matchedProject =
                allProjects.find(
                  (p) =>
                    p.host?.trim().toLowerCase() === host.toLowerCase() &&
                    p.repository?.trim().toLowerCase() === repository.toLowerCase(),
                ) ?? null;
              url = isSafeHttpUrl(buildChangeRequestUrl(matchedProject, host, repository, number));
            }
          }
          if (!url) {
            throw new Error("Could not resolve a valid http(s) URL for the pull request.");
          }

          await dispatchHostAction(activeBridge, {
            action: "openPullRequest",
            ...(projectId ? { projectId } : {}),
            host,
            repository,
            number,
            url,
          });
          return { ok: true };
        },
      },
    ];
  }, [linkPullRequestByInput, reloadThread, setWatching, unlinkPullRequest]);

  // Bootstrap host protocol & WebMCP tools once on mount.
  useEffect(() => {
    return bootstrapConnPanel({
      onBridge: setBridgeSynced,
      onContext: setContextSynced,
      tools: buildTools,
      hasContext: () => stateRef.current.context !== null,
    });
  }, [buildTools, setBridgeSynced, setContextSynced]);

  // Clean up clipboard feedback timer on unmount.
  useEffect(() => {
    return () => {
      if (copyTimerRef.current !== null) {
        clearTimeout(copyTimerRef.current);
        copyTimerRef.current = null;
      }
    };
  }, []);

  // Minute clock for relative timestamps.
  useEffect(() => {
    const id = setInterval(() => setNowMs(Date.now()), 60_000);
    return () => clearInterval(id);
  }, []);

  // Fetch capabilities + open SSE event stream whenever bridge changes.
  useEffect(() => {
    if (!bridge) return;
    let cancelled = false;

    const loadCapabilities = async () => {
      try {
        const cfg = await connRpc(bridge, "server.getConfig", {});
        if (!cancelled) {
          const parsedCaps = parseServerCapabilities(cfg);
          stateRef.current.capabilities = parsedCaps;
          setCapabilities(parsedCaps);
        }
      } catch {
        // Keep defaults if config lags.
      }
    };
    void loadCapabilities();

    const stopSse = subscribeConnEvents(bridge, ({ event, data }) => {
      if (cancelled) return;
      if (event === "connection" && data && typeof data === "object") {
        const isConnected = Boolean((data as { connected?: unknown }).connected);
        setConnected(isConnected);
        if (isConnected) {
          void loadCapabilities();
          void reloadThread(true);
        }
        return;
      }
      if (event === "pullRequests.linkedThreadRefresh") {
        void reloadThread(true);
        return;
      }
      if (event === "orchestration.shell" && data && typeof data === "object") {
        const item = data as Record<string, unknown>;
        if (item.kind === "snapshot" && item.snapshot && typeof item.snapshot === "object") {
          const snap = item.snapshot as Record<string, unknown>;
          if (Array.isArray(snap.projects)) {
            const nextProjects: Record<string, ProjectRepoInfo> = {};
            for (const raw of snap.projects) {
              if (raw && typeof raw === "object") {
                const parsed = parseProjectRepoInfo(raw as Record<string, unknown>);
                if (parsed) nextProjects[parsed.id] = parsed;
              }
            }
            setProjectsSynced(() => nextProjects);
          }
          const activeThreadId = stateRef.current.context?.threadId;
          if (activeThreadId) {
            const allThreads = [
              ...(Array.isArray(snap.threads) ? snap.threads : []),
              ...(Array.isArray(snap.archivedThreads) ? snap.archivedThreads : []),
            ];
            const found = allThreads.find(
              (t) => t && typeof t === "object" && (t as { id?: unknown }).id === activeThreadId,
            );
            if (found) {
              loadGenRef.current += 1;
              inFlightReloadRef.current = null;
              const parsed = parseThreadLinkedData(found);
              applyThreadData(parsed, bridge, activeThreadId, threadSessionRef.current);
            }
          }
        } else if (item.kind === "project.updated" && item.project && typeof item.project === "object") {
          const parsed = parseProjectRepoInfo(item.project as Record<string, unknown>);
          if (parsed) {
            setProjectsSynced((prev) => ({ ...prev, [parsed.id]: parsed }));
          }
        } else if (item.kind === "project.removed" && typeof item.projectId === "string") {
          const removedId = item.projectId;
          setProjectsSynced((prev) => {
            if (!(removedId in prev)) return prev;
            const next = { ...prev };
            delete next[removedId];
            return next;
          });
        } else if (item.kind === "thread.updated" && item.thread && typeof item.thread === "object") {
          const activeThreadId = stateRef.current.context?.threadId;
          if (activeThreadId && (item.thread as { id?: unknown }).id === activeThreadId) {
            loadGenRef.current += 1;
            inFlightReloadRef.current = null;
            const parsed = parseThreadLinkedData(item.thread);
            applyThreadData(parsed, bridge, activeThreadId, threadSessionRef.current);
          }
        } else if (item.kind === "thread.removed") {
          const activeThreadId = stateRef.current.context?.threadId;
          if (activeThreadId && item.threadId === activeThreadId) {
            void reloadThread(true);
          }
        } else if (item.kind === "snapshot-required") {
          void reloadThread(true);
        }
      }
    });

    return () => {
      cancelled = true;
      stopSse();
    };
  }, [applyThreadData, bridge, reloadThread, setProjectsSynced]);

  // Reload whenever active thread or bridge changes (only once context has been delivered).
  useEffect(() => {
    setOpenBreakdownKey(null);
    setOpenMenuKey(null);
    setBreakdowns({});
    breakdownMetaRef.current = {};
    setIssueDetails({});
    issueDetailsRef.current = {};
    inFlightIssuesRef.current.clear();
    setActionNotice(null);
    if (bridge && context) {
      void reloadThread(false);
    }
  }, [bridge, context, context?.threadId, reloadThread]);

  // Escape closes dialogs/menus.
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        if (linkDialogOpen && !linkPending) {
          setLinkDialogOpen(false);
          setLinkError(null);
        } else if (openMenuKey) {
          setOpenMenuKey(null);
        } else if (openBreakdownKey) {
          setOpenBreakdownKey(null);
        }
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [linkDialogOpen, linkPending, openBreakdownKey, openMenuKey]);

  // Return focus to whatever opened the Link pull request dialog once it closes.
  useEffect(() => {
    if (linkDialogOpen) return;
    const target = linkReturnFocusRef.current;
    linkReturnFocusRef.current = null;
    if (target?.isConnected) target.focus({ preventScroll: true });
  }, [linkDialogOpen]);

  const lines = useMemo(() => {
    if (loadState.kind !== "ready") return [];
    return pullRequestListLines(resolveThreadPullRequestChains(loadState.data.pullRequests));
  }, [loadState]);

  const issues = useMemo(() => {
    if (loadState.kind !== "ready") return [];
    return loadState.data.issues;
  }, [loadState]);

  const openPrCount = useMemo(
    () => lines.filter((l) => !l.link.snapshot || l.link.snapshot.state === "open").length,
    [lines],
  );

  const lastSyncedIso = useMemo(() => {
    let best: string | null = null;
    let bestMs = 0;
    for (const line of lines) {
      const ts = line.link.snapshot?.syncedAt;
      if (ts) {
        const ms = Date.parse(ts);
        if (Number.isFinite(ms) && ms > bestMs) {
          bestMs = ms;
          best = ts;
        }
      }
    }
    return best;
  }, [lines]);

  const linkResolution = useMemo(
    () => resolveLinkPullRequestInput(linkInput, currentProject),
    [linkInput, currentProject],
  );

  const handleSubmitLink = async (e: React.FormEvent) => {
    e.preventDefault();
    if (linkPending) return;
    setLinkDirty(true);
    if (linkResolution.kind !== "resolved") return;
    setLinkPending(true);
    setLinkError(null);
    try {
      await linkPullRequestByInput(linkInput);
      setLinkDialogOpen(false);
      setLinkInput("");
      setLinkDirty(false);
    } catch (err) {
      setLinkError(err instanceof Error ? err.message : String(err));
    } finally {
      setLinkPending(false);
    }
  };

  const openLinkDialog = () => {
    setOpenMenuKey(null);
    linkReturnFocusRef.current =
      document.activeElement instanceof HTMLElement ? document.activeElement : null;
    setLinkInput("");
    setLinkDirty(false);
    setLinkError(null);
    setLinkDialogOpen(true);
  };

  const closeLinkDialog = () => {
    setLinkDialogOpen(false);
    setLinkError(null);
  };

  const copyPullRequestUrl = (key: string, url: string) => {
    setOpenMenuKey(null);
    const clipboard = navigator.clipboard;
    if (!clipboard?.writeText) {
      setActionNotice("Clipboard is unavailable.");
      return;
    }
    void clipboard
      .writeText(url)
      .then(() => {
        setCopiedKey(key);
        if (copyTimerRef.current !== null) {
          clearTimeout(copyTimerRef.current);
        }
        copyTimerRef.current = setTimeout(() => {
          copyTimerRef.current = null;
          setCopiedKey(null);
        }, 1500);
      })
      .catch(() => {
        setActionNotice("Could not copy URL to clipboard.");
      });
  };

  const reportActionError = (err: unknown) => {
    setActionNotice(err instanceof Error ? err.message : String(err));
  };

  if (!context?.threadId) {
    return (
      <div className="flex h-full flex-col bg-background text-ui text-foreground">
        <EmptyState
          icon="link"
          title="No thread selected"
          description="Select a thread to view or link pull requests and issues."
        />
      </div>
    );
  }

  if (!connected && loadState.kind !== "ready") {
    return (
      <div className="flex h-full flex-col bg-background text-ui text-foreground">
        <EmptyState
          icon="unplug"
          title="Environment disconnected"
          description="Connect to a Conn server to load linked items."
        />
      </div>
    );
  }

  const canLink = capabilities.threadPullRequestLinking;
  const ready = loadState.kind === "ready";
  const hasPullRequests = ready && lines.length > 0;
  const hasIssues = ready && issues.length > 0;
  const showSectionLabels = hasPullRequests && hasIssues;

  return (
    <div
      className="relative flex h-full flex-col overflow-hidden bg-background text-ui text-foreground"
      onClick={() => {
        if (openMenuKey) setOpenMenuKey(null);
      }}
    >
      {/* Conn toolbar: 8px padding around 32px controls over a 1px divider, 49px in all. */}
      <div
        role="toolbar"
        aria-label="Linked items"
        className="flex h-[49px] w-full shrink-0 items-center gap-2 border-b border-shell-divider p-2"
      >
        <div className="min-w-0 flex-1 truncate ps-3 text-muted-foreground tabular-nums">
          {hasPullRequests
            ? formatFooterSummary(openPrCount, lines.length, lastSyncedIso, nowMs)
            : "Linked items"}
        </div>
        <IconButton
          toolbar
          icon="refresh"
          label="Refresh linked items"
          onClick={() => void reloadThread(false)}
        />
        {canLink ? (
          <PillButton icon="add" onClick={openLinkDialog}>
            Link PR
          </PillButton>
        ) : null}
      </div>

      {actionNotice ? (
        <Notice onDismiss={() => setActionNotice(null)}>{actionNotice}</Notice>
      ) : null}

      {loadState.kind === "loading" ? <LoadingState label="Loading linked items" /> : null}

      {loadState.kind === "error" ? (
        <EmptyState
          icon="error-circle"
          title="Could not load linked items"
          description={loadState.message}
          actions={[{ label: "Retry", icon: "refresh", onClick: () => void reloadThread(false) }]}
        />
      ) : null}

      {ready && !hasPullRequests && !hasIssues ? (
        <EmptyState
          icon="link"
          title="No linked pull requests or issues"
          description="Pull requests created or mentioned by agents appear here automatically."
          actions={canLink ? [{ label: "Link pull request", icon: "add", onClick: openLinkDialog }] : []}
        />
      ) : null}

      {hasPullRequests || hasIssues ? (
        <div
          className="min-h-0 flex-1 overflow-y-auto p-2"
          onScroll={() => {
            if (openMenuKey) setOpenMenuKey(null);
          }}
        >
          {hasPullRequests ? (
            <section
              aria-label={showSectionLabels ? undefined : "Pull requests"}
              aria-labelledby={showSectionLabels ? "linked-items-pull-requests" : undefined}
            >
              {showSectionLabels ? (
                <SectionLabel id="linked-items-pull-requests" label="Pull requests" count={lines.length} />
              ) : null}
              <ul className="m-0 flex list-none flex-col gap-1 p-0">
                {lines.map((line, index) => {
                  const { link } = line;
                  const key = pullRequestKey(link);
                  const isMenuOpen = openMenuKey === key;
                  return (
                    <PullRequestRow
                      key={key}
                      line={line}
                      index={index}
                      nowMs={nowMs}
                      projectRepository={currentProject?.repository ?? null}
                      canWatch={capabilities.threadPullRequestWatch}
                      canUnlink={canLink}
                      menuOpen={isMenuOpen}
                      copied={copiedKey === key}
                      breakdownOpen={openBreakdownKey === key}
                      breakdown={breakdowns[key]}
                      onOpen={() => void openPullRequest(link)}
                      onToggleWatch={() =>
                        void setWatching(link, !link.watch).catch(reportActionError)
                      }
                      onToggleMenu={() => setOpenMenuKey(isMenuOpen ? null : key)}
                      onCloseMenu={closeMenu}
                      onOpenExternal={() => {
                        setOpenMenuKey(null);
                        void openExternalUrl(link.url);
                      }}
                      onCopyUrl={() => copyPullRequestUrl(key, link.url)}
                      onUnlink={() => void unlinkPullRequest(link).catch(reportActionError)}
                      onToggleBreakdown={() => void toggleBreakdown(key, link)}
                    />
                  );
                })}
              </ul>
            </section>
          ) : null}

          {hasIssues ? (
            <section
              className={hasPullRequests ? "mt-2" : undefined}
              aria-label={showSectionLabels ? undefined : "Issues"}
              aria-labelledby={showSectionLabels ? "linked-items-issues" : undefined}
            >
              {showSectionLabels ? (
                <SectionLabel id="linked-items-issues" label="Issues" count={issues.length} />
              ) : null}
              <ul className="m-0 flex list-none flex-col gap-1 p-0">
                {issues.map((issue, index) => {
                  const key = threadIssueKey(issue);
                  return (
                    <IssueRow
                      key={key}
                      issue={issue}
                      detail={issueDetails[key]}
                      index={index}
                      nowMs={nowMs}
                      onOpen={() => void openIssue(issue)}
                    />
                  );
                })}
              </ul>
            </section>
          ) : null}
        </div>
      ) : null}

      {linkDialogOpen ? (
        <LinkPullRequestDialog
          input={linkInput}
          dirty={linkDirty}
          pending={linkPending}
          error={linkError}
          resolution={linkResolution}
          repository={currentProject?.repository ?? null}
          onInputChange={(value) => {
            setLinkInput(value);
            setLinkError(null);
          }}
          onAttempt={() => setLinkDirty(true)}
          onCancel={closeLinkDialog}
          onSubmit={(event) => void handleSubmitLink(event)}
        />
      ) : null}
    </div>
  );
}
