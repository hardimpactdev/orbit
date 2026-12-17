import { type ReactNode, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { connPullRequestDiffPage, connRpc } from "@/bridge";
import { EmptyState, LoadingRow } from "@/components/EmptyState";
import { Icon } from "@/components/Icon";
import { extractFilesFromDiffPage } from "@/lib/diff";
import { formatRelativeTime } from "@/lib/prLogic";
import {
  checksStateLabel,
  classifyProviderUnavailable,
  entryProjectName,
  filterForServerState,
  INBOX_FILTERS,
  type InboxFilter,
  inboxFilterCount,
  matchesInboxFilter,
  prProjectMark,
  resolveInboxStatusBadge,
  serverStateForFilter,
} from "@/lib/prStatus";
import { useDismiss } from "@/lib/useDismiss";
import type {
  ConnPanelBridgeConfig,
  ConnPanelContext,
  PullRequestInvolvement,
  PullRequestListEntry,
  PullRequestListResult,
  PullRequestListState,
  PullRequestListStatsResult,
  ResolvedPullRequestTarget,
} from "@/types";

interface InboxViewProps {
  bridge: ConnPanelBridgeConfig | null;
  context: ConnPanelContext | null;
  initialState?: PullRequestListState;
  initialInvolvement?: PullRequestInvolvement;
  initialQuery?: string;
  commandNonce?: number;
  refreshNonce: number;
  onOpenPullRequest: (target: ResolvedPullRequestTarget) => void;
  onInboxSnapshot?: (snapshot: {
    state: PullRequestListState;
    involvement: PullRequestInvolvement;
    query: string;
    count: number;
  }) => void;
}

const INVOLVEMENT_OPTIONS: Array<{ id: PullRequestInvolvement; label: string }> = [
  { id: "all", label: "All" },
  { id: "reviewing", label: "Reviewing" },
  { id: "authored", label: "Mine" },
];

interface ChangedFilesState {
  status: "loading" | "loaded" | "error";
  files?: Array<{ path: string; additions: number; deletions: number }>;
  more?: boolean;
  error?: string;
}

const entryKey = (e: {
  projectId: string;
  host?: string | null;
  repository: string;
  number: number;
}) => `${e.projectId}::${(e.host ?? "").toLowerCase()}::${e.repository}#${e.number}`;

const entryKeyNoHost = (e: { projectId: string; repository: string; number: number }) =>
  `${e.projectId}::::${e.repository}#${e.number}`;

/** The row's review state, folded into its metadata line. */
function reviewSegment(entry: PullRequestListEntry): string | null {
  if (entry.state !== "open") return null;
  if (entry.mergeability === "conflicting") return "Conflicts";
  if (entry.reviewDecision === "changes-requested") return "Changes requested";
  if (entry.viewerReviewRequested) return "Review requested";
  if (entry.reviewDecision === "approved") return "Approved";
  return null;
}

export function InboxView({
  bridge,
  context,
  initialState = "open",
  initialInvolvement = "all",
  initialQuery = "",
  commandNonce = 0,
  refreshNonce,
  onOpenPullRequest,
  onInboxSnapshot,
}: InboxViewProps) {
  const [filter, setFilter] = useState<InboxFilter>(() => filterForServerState(initialState));
  const [involvement, setInvolvement] = useState<PullRequestInvolvement>(initialInvolvement);
  const [scopeCurrentProject, setScopeCurrentProject] = useState(false);
  const [queryInput, setQueryInput] = useState(initialQuery);
  const [query, setQuery] = useState(initialQuery);
  const [entries, setEntries] = useState<PullRequestListEntry[]>([]);
  const [nextCursors, setNextCursors] = useState<Record<string, string>>({});
  const [truncated, setTruncated] = useState(false);
  const [loading, setLoading] = useState(false);
  const [loadingMore, setLoadingMore] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [providerNotice, setProviderNotice] = useState<string | null>(null);
  const [unconfiguredDetail, setUnconfiguredDetail] = useState<string | null>(null);
  const [loadedState, setLoadedState] = useState<PullRequestListState | null>(null);
  const [statsByKey, setStatsByKey] = useState<
    Record<string, { additions: number; deletions: number }>
  >({});
  const [menuOpen, setMenuOpen] = useState(false);
  const [expanded, setExpanded] = useState<string | null>(null);
  const [changedFiles, setChangedFiles] = useState<Record<string, ChangedFilesState>>({});
  const generationRef = useRef(0);
  const menuRef = useRef<HTMLDivElement>(null);
  const closeMenu = useCallback(() => setMenuOpen(false), []);
  useDismiss(menuOpen, menuRef, closeMenu);

  const stateFilter = serverStateForFilter(filter);

  useEffect(() => {
    setFilter(filterForServerState(initialState));
  }, [initialState, commandNonce]);

  useEffect(() => {
    setInvolvement(initialInvolvement);
  }, [initialInvolvement, commandNonce]);

  useEffect(() => {
    setQueryInput(initialQuery);
    setQuery(initialQuery);
  }, [initialQuery, commandNonce]);

  useEffect(() => {
    const timer = setTimeout(() => setQuery(queryInput.trim()), 250);
    return () => clearTimeout(timer);
  }, [queryInput]);

  const fetchStats = useCallback(
    async (items: PullRequestListEntry[], generation: number) => {
      if (!bridge) return;
      const missing = items.filter((e) => e.additions === 0 && e.deletions === 0).slice(0, 30);
      if (missing.length === 0) return;
      const BATCH_SIZE = 25;
      for (let i = 0; i < missing.length; i += BATCH_SIZE) {
        const batch = missing.slice(i, i + BATCH_SIZE);
        const batchHostByRepoNum = new Map<string, string>();
        for (const item of batch) {
          batchHostByRepoNum.set(entryKeyNoHost(item), item.host);
        }
        try {
          const res = await connRpc<PullRequestListStatsResult>(bridge, "pullRequests.listStats", {
            refs: batch.map((e) => ({
              projectId: e.projectId,
              host: e.host,
              repository: e.repository,
              number: e.number,
            })),
          });
          if (generationRef.current !== generation) return;
          setStatsByKey((prev) => {
            const next = { ...prev };
            for (const stat of res.stats ?? []) {
              const statHost =
                (stat as { host?: string | null }).host ??
                batchHostByRepoNum.get(entryKeyNoHost(stat)) ??
                "";
              next[entryKey({ ...stat, host: statHost })] = {
                additions: stat.additions,
                deletions: stat.deletions,
              };
            }
            return next;
          });
        } catch {
          // Optional stats hydration failure is non-fatal.
        }
      }
    },
    [bridge],
  );

  const loadList = useCallback(
    async (cursors?: Record<string, string>) => {
      if (!bridge) return;
      const generation = ++generationRef.current;
      const append = Boolean(cursors && Object.keys(cursors).length > 0);
      if (append) {
        setLoadingMore(true);
      } else {
        setLoading(true);
        setError(null);
      }
      try {
        const payload: Record<string, unknown> = {
          state: stateFilter,
          involvement,
          limit: 30,
        };
        if (scopeCurrentProject && context?.projectId) {
          payload.projectId = context.projectId;
        }
        if (query) {
          payload.query = query;
        }
        if (append && cursors) {
          payload.cursors = cursors;
        }
        const res = await connRpc<PullRequestListResult>(bridge, "pullRequests.list", payload);
        if (generationRef.current !== generation) return;
        const incoming = res.entries ?? [];
        setEntries((prev) => {
          if (!append) return incoming;
          const seen = new Set(prev.map(entryKey));
          return [...prev, ...incoming.filter((item) => !seen.has(entryKey(item)))];
        });
        setLoadedState(stateFilter);
        setNextCursors(res.nextCursors ?? {});
        setTruncated(Boolean(res.truncated));
        const unconfigured = (res.providers ?? []).filter((p) => !p.configured && p.detail);
        if (res.errors?.length) {
          setProviderNotice(
            res.errors[0].detail ?? res.errors[0].message ?? "Some projects failed to load.",
          );
        } else if (unconfigured.length > 0 && incoming.length === 0) {
          setProviderNotice(unconfigured[0].detail ?? null);
        } else {
          setProviderNotice(null);
        }
        if (!append) {
          const configured = (res.providers ?? []).some((p) => p.configured);
          setUnconfiguredDetail(
            !configured && unconfigured.length > 0 && incoming.length === 0
              ? (unconfigured[0].detail ?? null)
              : null,
          );
        }
        void fetchStats(incoming, generation);
      } catch (err) {
        if (generationRef.current !== generation) return;
        setError(err instanceof Error ? err.message : String(err));
      } finally {
        if (generationRef.current === generation) {
          setLoading(false);
          setLoadingMore(false);
        }
      }
    },
    [bridge, context?.projectId, fetchStats, involvement, query, scopeCurrentProject, stateFilter],
  );

  useEffect(() => {
    void loadList();
  }, [loadList, refreshNonce]);

  // Rows for the active filter. Until the new server state arrives, keep the previous rows only
  // when they can answer the filter.
  const rows = useMemo(
    () =>
      loadedState === null || loadedState === "all" || loadedState === stateFilter
        ? entries.filter((entry) => matchesInboxFilter(entry, filter))
        : [],
    [entries, filter, loadedState, stateFilter],
  );

  useEffect(() => {
    onInboxSnapshot?.({
      state: stateFilter,
      involvement,
      query,
      count: rows.length,
    });
  }, [involvement, onInboxSnapshot, query, rows.length, stateFilter]);

  const toggleChangedFiles = useCallback(
    (entry: PullRequestListEntry) => {
      const key = entryKey(entry);
      setExpanded((current) => (current === key ? null : key));
      if (!bridge || changedFiles[key]?.status === "loaded" || changedFiles[key]?.status === "loading") {
        return;
      }
      setChangedFiles((prev) => ({ ...prev, [key]: { status: "loading" } }));
      void connPullRequestDiffPage(bridge, {
        projectId: entry.projectId,
        host: entry.host,
        repository: entry.repository,
        number: entry.number,
      })
        .then((page) => {
          const files = extractFilesFromDiffPage(page).map((file) => ({
            path: file.path,
            additions: file.additions,
            deletions: file.deletions,
          }));
          setChangedFiles((prev) => ({
            ...prev,
            [key]: { status: "loaded", files, more: Boolean(page.nextCursor) },
          }));
        })
        .catch((err: unknown) => {
          setChangedFiles((prev) => ({
            ...prev,
            [key]: { status: "error", error: err instanceof Error ? err.message : String(err) },
          }));
        });
    },
    [bridge, changedFiles],
  );

  const hasMore = truncated && Object.keys(nextCursors).length > 0;
  const countSource = loadedState ?? stateFilter;
  const optionLabel = (option: InboxFilter) => {
    const count =
      loadedState === null ? null : inboxFilterCount(entries, option, countSource);
    return count === null ? option : `${option} (${count})`;
  };
  const refinements = [
    involvement === "reviewing" ? "Reviewing" : involvement === "authored" ? "Mine" : null,
    scopeCurrentProject && context?.projectId ? "This project" : null,
  ].filter(Boolean);
  const pillLabel = [optionLabel(filter), ...refinements].join(" · ");
  const filtersActive =
    Boolean(query) || filter !== "All" || involvement !== "all" || scopeCurrentProject;

  const clearFilters = () => {
    setQueryInput("");
    setQuery("");
    setFilter("All");
    setInvolvement("all");
    setScopeCurrentProject(false);
  };

  let body: ReactNode;
  let listShown = false;
  const unavailableShown = Boolean(unconfiguredDetail) && entries.length === 0;
  // Unavailable, failed and empty inboxes show only the lab's empty state, as the lab does.
  let bareState = unavailableShown || Boolean(error && entries.length === 0 && !loading);
  if (loading && entries.length === 0) {
    body = <LoadingRow label="Loading pull requests…" />;
  } else if (error && entries.length === 0) {
    body = (
      <EmptyState
        icon="unplug"
        title="Pull requests unavailable"
        actions={[{ label: "Retry", icon: "refresh", onClick: () => void loadList() }]}
      >
        {error}
      </EmptyState>
    );
  } else if (unavailableShown) {
    const unavailable = classifyProviderUnavailable(unconfiguredDetail);
    body = (
      <EmptyState icon={unavailable.icon} title={unavailable.title}>
        {unconfiguredDetail}
      </EmptyState>
    );
  } else if (
    entries.length === 0 &&
    !query &&
    involvement === "all" &&
    !scopeCurrentProject &&
    (filter === "All" || filter === filterForServerState(initialState))
  ) {
    // Nothing to list in the default view: the lab's empty state, without the toolbar. A narrower
    // default (Open) keeps one way to reach merged and closed pull requests.
    bareState = true;
    body = (
      <EmptyState
        icon="pull-request"
        title="No pull requests"
        actions={
          filter === "All"
            ? undefined
            : [{ label: "Show all", icon: "pull-request", onClick: () => setFilter("All") }]
        }
      >
        Pull requests from this workspace&apos;s repositories show here.
      </EmptyState>
    );
  } else {
    listShown = true;
    body = (
      <>
        <ul className="pr-list-rows">
          {rows.map((entry) => {
            const key = entryKey(entry);
            const hydrated = statsByKey[key];
            const additions = hydrated ? hydrated.additions : entry.additions;
            const deletions = hydrated ? hydrated.deletions : entry.deletions;
            const badge = resolveInboxStatusBadge(entry);
            const mark = prProjectMark(entryProjectName(entry));
            const checks = checksStateLabel(entry.checksState);
            const review = reviewSegment(entry);
            const open = expanded === key;
            const files = changedFiles[key];
            const age = formatRelativeTime(entry.updatedAt);
            return (
              <li key={key}>
                <div className="pr-list-row">
                  <button
                    type="button"
                    className="pr-list-open"
                    aria-label={`Open ${entry.repository}#${entry.number}: ${entry.title}`}
                    title={`${entry.repository}#${entry.number}`}
                    onClick={() =>
                      onOpenPullRequest({
                        reference: {
                          projectId: entry.projectId,
                          host: entry.host,
                          repository: entry.repository,
                          number: entry.number,
                        },
                        url: entry.url,
                      })
                    }
                  >
                    <span className="pr-list-mark-wrap">
                      <span
                        className={mark.known ? "mark" : "mark pr-list-mark-monogram"}
                        data-known={mark.known}
                        data-tone={mark.tone}
                        aria-hidden="true"
                      >
                        {mark.monogram}
                      </span>
                      <span
                        className="pr-list-badge"
                        data-tone={badge.tone}
                        data-turns={badge.turns || undefined}
                        data-pr-status={badge.key}
                        role="img"
                        aria-label={badge.label}
                      >
                        <Icon name={badge.icon} />
                      </span>
                    </span>
                    <span className="pr-list-title">{entry.title}</span>
                  </button>
                  {(additions > 0 || deletions > 0) && (
                    <button
                      type="button"
                      className="pr-list-stat"
                      title="Change breakdown"
                      aria-label={`Change breakdown for #${entry.number}, ${additions} added, ${deletions} deleted`}
                      aria-expanded={open}
                      disabled={!bridge}
                      onClick={() => toggleChangedFiles(entry)}
                    >
                      <span>+{additions}</span>
                      <span>−{deletions}</span>
                    </button>
                  )}
                  <div className="pr-list-metadata">
                    <span>#{entry.number}</span>
                    {entry.author?.login && (
                      <>
                        <i aria-hidden="true">·</i>
                        <span className="pr-list-author">{entry.author.login}</span>
                      </>
                    )}
                    {checks && (
                      <>
                        <i aria-hidden="true">·</i>
                        <span>{checks}</span>
                      </>
                    )}
                    {review && (
                      <>
                        <i aria-hidden="true">·</i>
                        <span className="pr-list-author">{review}</span>
                      </>
                    )}
                    {age && <span className="pr-list-age">{age}</span>}
                  </div>
                </div>
                {open && (
                  <ul className="pr-list-changes" aria-label={`Changed files in #${entry.number}`}>
                    {(!files || files.status === "loading") && (
                      <li data-note="">Loading changed files…</li>
                    )}
                    {files?.status === "error" && <li data-note="">{files.error}</li>}
                    {files?.status === "loaded" && files.files?.length === 0 && (
                      <li data-note="">No file changes.</li>
                    )}
                    {files?.files?.map((file) => (
                      <li key={file.path}>
                        <Icon name="file-code" />
                        <code title={file.path}>{file.path}</code>
                        <span>+{file.additions}</span>
                        <span>−{file.deletions}</span>
                      </li>
                    ))}
                    {files?.more && <li data-note="">More files are listed under Code.</li>}
                  </ul>
                )}
              </li>
            );
          })}
        </ul>
        {rows.length === 0 && !loading && (
          <div className="pr-list-empty">
            No matching pull requests
            {filtersActive && (
              <button type="button" onClick={clearFilters}>
                Clear filters
              </button>
            )}
          </div>
        )}
        {hasMore && (
          <div className="pr-list-more">
            <button
              type="button"
              className="lab-empty-action"
              disabled={loadingMore}
              onClick={() => void loadList(nextCursors)}
            >
              {loadingMore && <Icon name="spinner" className="pr-spin" />}
              Load more
            </button>
          </div>
        )}
      </>
    );
  }

  return (
    <div className="pr-scroll">
      <section className="pr-list" aria-label="Pull requests">
        {!bareState && (
          <div className="pr-list-tools">
            <label className="search">
              <Icon name="search" />
              <input
                type="search"
                aria-label="Search pull requests"
                placeholder="Search pull requests"
                value={queryInput}
                onChange={(e) => setQueryInput(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Escape") setQueryInput("");
                }}
              />
            </label>
            <div className="pr-list-filter-wrap" ref={menuRef}>
              <button
                type="button"
                className="pr-list-filter"
                aria-label="Filter pull requests"
                aria-haspopup="menu"
                aria-expanded={menuOpen}
                onClick={() => setMenuOpen((v) => !v)}
              >
                <Icon name="filter" />
                <span className="pr-list-filter-value">
                  <span>{pillLabel}</span>
                  {INBOX_FILTERS.map((option) => (
                    <span key={option} aria-hidden="true">
                      {optionLabel(option)}
                    </span>
                  ))}
                </span>
                <Icon name="chevron-down" className="pr-list-filter-chevron" />
              </button>
              {menuOpen && (
                <div className="pr-menu" role="menu" aria-label="Filter pull requests">
                  {INBOX_FILTERS.map((option) => (
                    <button
                      key={option}
                      type="button"
                      role="menuitemradio"
                      aria-checked={option === filter}
                      onClick={() => {
                        setFilter(option);
                        setMenuOpen(false);
                      }}
                    >
                      {optionLabel(option)}
                      {option === filter && <Icon name="check" />}
                    </button>
                  ))}
                  <div className="pr-menu-sep" role="separator" />
                  <div className="pr-menu-label">Involvement</div>
                  {INVOLVEMENT_OPTIONS.map((option) => (
                    <button
                      key={option.id}
                      type="button"
                      role="menuitemradio"
                      aria-checked={option.id === involvement}
                      onClick={() => {
                        setInvolvement(option.id);
                        setMenuOpen(false);
                      }}
                    >
                      {option.label}
                      {option.id === involvement && <Icon name="check" />}
                    </button>
                  ))}
                  {context?.projectId && (
                    <>
                      <div className="pr-menu-sep" role="separator" />
                      <div className="pr-menu-label">Projects</div>
                      {[
                        { scoped: false, label: "All projects" },
                        { scoped: true, label: "This project" },
                      ].map((option) => (
                        <button
                          key={option.label}
                          type="button"
                          role="menuitemradio"
                          aria-checked={option.scoped === scopeCurrentProject}
                          onClick={() => {
                            setScopeCurrentProject(option.scoped);
                            setMenuOpen(false);
                          }}
                        >
                          {option.label}
                          {option.scoped === scopeCurrentProject && <Icon name="check" />}
                        </button>
                      ))}
                    </>
                  )}
                  <div className="pr-menu-sep" role="separator" />
                  <button
                    type="button"
                    role="menuitem"
                    disabled={loading}
                    onClick={() => {
                      setMenuOpen(false);
                      void loadList();
                    }}
                  >
                    Refresh
                    <Icon name="refresh" className={loading ? "pr-spin" : undefined} />
                  </button>
                </div>
              )}
            </div>
          </div>
        )}
        {providerNotice && !bareState && (
          <div className="pr-notice" role="status">
            <Icon name="warning" />
            <span>{providerNotice}</span>
          </div>
        )}
        {error && entries.length > 0 && (
          <div className="pr-notice" data-tone="error" role="alert">
            <Icon name="error-circle" />
            <span>{error}</span>
          </div>
        )}
        {body}
        {listShown && (
          <div className="pr-list-footer" role="status">
            {rows.length} of {entries.length}
            {hasMore ? "+" : ""} pull requests
          </div>
        )}
      </section>
    </div>
  );
}
