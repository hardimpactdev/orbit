import { type ReactNode, useCallback, useMemo, useRef, useState } from "react";
import { ChecksTab } from "@/components/ChecksTab";
import { CodeTab, type FileDiffState } from "@/components/CodeTab";
import { Counts } from "@/components/Counts";
import { Icon, Tool } from "@/components/Icon";
import { MarkdownBody } from "@/components/MarkdownBody";
import { ReactionsBar } from "@/components/ReactionsBar";
import { TimelineTab } from "@/components/TimelineTab";
import type { CodeFileEntry } from "@/lib/diff";
import {
  availableActions,
  availableMergeMethods,
  availableUpdateMethods,
  formatRelativeTime,
  summarizeChecks,
} from "@/lib/prLogic";
import { useDismiss } from "@/lib/useDismiss";
import type {
  DetailTab,
  IssueReactionContent,
  PullRequestAction,
  PullRequestActivity,
  PullRequestCheck,
  PullRequestDetail,
  PullRequestFileViewedState,
  PullRequestLabelCandidate,
  PullRequestMergeMethod,
  PullRequestReviewerCandidate,
  PullRequestReviewThread,
  PullRequestReviewVerdict,
} from "@/types";

interface DetailViewProps {
  detail: PullRequestDetail;
  activity: PullRequestActivity | null;
  loadingActivity: boolean;
  activeTab: DetailTab;
  notice: string | null;
  actionPending: boolean;
  refreshing: boolean;
  codeFiles: CodeFileEntry[];
  loadingCodeFiles: boolean;
  codeFilesError: string | null;
  viewedStates: Record<string, PullRequestFileViewedState>;
  diffsByPath: Record<string, FileDiffState>;
  selectedFilePath: string | null;
  reviewerCandidates: PullRequestReviewerCandidate[];
  reviewersLoading: boolean;
  labelCandidates: PullRequestLabelCandidate[];
  labelsLoading: boolean;
  /**
   * Whether Station RPC backs reviewer and label pickers and viewed-file state. `false` on iPhone,
   * where only Hub `api.send` is relayed: those controls are hidden, never left to fail.
   */
  stationExtras?: boolean;
  /** Whether the host can send a prompt to the active thread (`Fix failing checks`, `Fix comments`). */
  canSendPrompt?: boolean;
  onDismissNotice: () => void;
  onTabChange: (tab: DetailTab) => void;
  onBackToInbox: () => void;
  onRefresh: () => void;
  onOpenExternal: (url: string) => void;
  onRunAction: (
    action: PullRequestAction,
    opts?: { mergeMethod?: PullRequestMergeMethod; updateMethod?: "merge" | "rebase" },
  ) => Promise<void>;
  onUpdatePr: (patch: { title?: string; body?: string }) => Promise<void>;
  onLoadReviewers: () => void;
  onToggleReviewer: (candidate: PullRequestReviewerCandidate) => Promise<void>;
  onLoadLabels: () => void;
  onToggleLabel: (candidate: PullRequestLabelCandidate) => Promise<void>;
  onAddComment: (body: string) => Promise<void>;
  onReplyThread: (threadId: string, body: string) => Promise<void>;
  onResolveThread: (threadId: string, resolved: boolean) => Promise<void>;
  onSubmitReview: (verdict: PullRequestReviewVerdict, body: string) => Promise<void>;
  onToggleReaction: (
    subjectId: string | null,
    content: IssueReactionContent,
    reacted: boolean,
  ) => void;
  onSelectFile: (path: string, opts?: { forceFullContents?: boolean }) => void;
  onJumpToFile: (path: string) => void;
  onToggleViewed: (path: string, viewed: boolean) => void;
  onFixFailingChecks: (checks: PullRequestCheck[]) => void;
  onFixReviewThreads: (threads: PullRequestReviewThread[]) => void;
}

const SECTIONS: Array<{ id: DetailTab; label: string }> = [
  { id: "description", label: "Description" },
  { id: "checks", label: "Checks" },
  { id: "timeline", label: "Timeline" },
  { id: "code", label: "Code" },
];

type Popover = "actions" | "merge-method" | "reviewers" | "labels" | null;

const MERGE_LABELS: Record<PullRequestMergeMethod, string> = {
  merge: "Merge",
  squash: "Squash",
  rebase: "Rebase",
  "fast-forward": "Fast-forward",
};

function MetaRow({
  icon,
  label,
  children,
}: {
  icon: Parameters<typeof Icon>[0]["name"];
  label: string;
  children: ReactNode;
}) {
  return (
    <div>
      <dt>
        <Icon name={icon} />
        {label}
      </dt>
      <dd>{children}</dd>
    </div>
  );
}

export function DetailView({
  detail,
  activity,
  loadingActivity,
  activeTab,
  notice,
  actionPending,
  refreshing,
  codeFiles,
  loadingCodeFiles,
  codeFilesError,
  viewedStates,
  diffsByPath,
  selectedFilePath,
  reviewerCandidates,
  reviewersLoading,
  labelCandidates,
  labelsLoading,
  stationExtras = true,
  canSendPrompt = true,
  onDismissNotice,
  onTabChange,
  onBackToInbox,
  onRefresh,
  onOpenExternal,
  onRunAction,
  onUpdatePr,
  onLoadReviewers,
  onToggleReviewer,
  onLoadLabels,
  onToggleLabel,
  onAddComment,
  onReplyThread,
  onResolveThread,
  onSubmitReview,
  onToggleReaction,
  onSelectFile,
  onJumpToFile,
  onToggleViewed,
  onFixFailingChecks,
  onFixReviewThreads,
}: DetailViewProps) {
  const [condensed, setCondensed] = useState(false);
  const [copiedBranch, setCopiedBranch] = useState<"idle" | "copied" | "failed">("idle");
  const [popover, setPopover] = useState<Popover>(null);
  const [confirmingAction, setConfirmingAction] = useState<PullRequestAction | null>(null);
  const [editingTitle, setEditingTitle] = useState(false);
  const [titleDraft, setTitleDraft] = useState(detail.title);
  const [editingBody, setEditingBody] = useState(false);
  const [bodyDraft, setBodyDraft] = useState(detail.body);
  const [savingEdit, setSavingEdit] = useState(false);

  const actionsRef = useRef<HTMLDivElement>(null);
  const mergeRef = useRef<HTMLDivElement>(null);
  const reviewersRef = useRef<HTMLDivElement>(null);
  const labelsRef = useRef<HTMLDivElement>(null);
  const closePopovers = useCallback(() => {
    setPopover(null);
    setConfirmingAction(null);
  }, []);
  const popoverRef =
    popover === "actions"
      ? actionsRef
      : popover === "merge-method"
        ? mergeRef
        : popover === "reviewers"
          ? reviewersRef
          : labelsRef;
  useDismiss(popover !== null, popoverRef, closePopovers);
  // A merge confirmation lives on the merge pill, outside any popover.
  useDismiss(confirmingAction === "merge" && popover === null, mergeRef, closePopovers);

  const togglePopover = (next: Exclude<Popover, null>) => {
    setConfirmingAction(null);
    setPopover((current) => (current === next ? null : next));
  };

  const actions = useMemo(() => availableActions(detail), [detail]);
  const mergeMethods = useMemo(() => availableMergeMethods(detail), [detail]);
  const updateMethods = useMemo(() => availableUpdateMethods(detail), [detail]);
  const [selectedMergeMethod, setSelectedMergeMethod] = useState<PullRequestMergeMethod>(
    mergeMethods.includes("squash") ? "squash" : (mergeMethods[0] ?? "merge"),
  );
  const effectiveMergeMethod = mergeMethods.includes(selectedMergeMethod)
    ? selectedMergeMethod
    : (mergeMethods[0] ?? "merge");

  const canEdit = Boolean(
    detail.capabilities.edit?.changeRequest && detail.viewerPermissions.editChangeRequest !== false,
  );
  const canPickReviewers =
    stationExtras &&
    detail.capabilities.reviewers.request &&
    detail.capabilities.reviewers.listCandidates &&
    detail.viewerPermissions.requestReviewers;
  const canPickLabels = Boolean(
    stationExtras && detail.capabilities.labels && detail.viewerPermissions.labels,
  );
  const canToggleViewed = Boolean(stationExtras && detail.capabilities.viewedFiles);
  const reactionsEnabled = Boolean(detail.capabilities.reactions);
  const isOpen = detail.state === "open";
  const showMerge =
    isOpen && !detail.isDraft && actions.has("merge") && mergeMethods.length > 0;

  const overflowItems: Array<{
    key: string;
    label: string;
    danger?: boolean;
    confirm?: PullRequestAction;
    run: () => void;
  }> = [];
  if (canEdit) {
    overflowItems.push({
      key: "edit-title",
      label: "Edit title",
      run: () => {
        setTitleDraft(detail.title);
        setEditingTitle(true);
        setCondensed(false);
      },
    });
    overflowItems.push({
      key: "edit-body",
      label: "Edit description",
      run: () => {
        setBodyDraft(detail.body);
        setEditingBody(true);
        onTabChange("description");
      },
    });
  }
  const runPlain = (action: PullRequestAction, opts?: Parameters<typeof onRunAction>[1]) => () =>
    void onRunAction(action, opts);
  if (isOpen && detail.isDraft && actions.has("ready")) {
    overflowItems.push({ key: "ready", label: "Mark ready for review", run: runPlain("ready") });
  }
  if (isOpen && !detail.isDraft && actions.has("draft")) {
    overflowItems.push({ key: "draft", label: "Convert to draft", run: runPlain("draft") });
  }
  if (isOpen && actions.has("update-branch")) {
    for (const method of updateMethods) {
      overflowItems.push({
        key: `update-${method}`,
        label: updateMethods.length > 1 ? `Update branch (${method})` : "Update branch",
        run: runPlain("update-branch", { updateMethod: method }),
      });
    }
  }
  if (isOpen && !detail.autoMergeEnabled && actions.has("enable-auto-merge") && mergeMethods.length > 0) {
    overflowItems.push({
      key: "auto-merge-on",
      label: `Enable auto-merge (${effectiveMergeMethod})`,
      run: runPlain("enable-auto-merge", { mergeMethod: effectiveMergeMethod }),
    });
  }
  if (isOpen && detail.autoMergeEnabled && actions.has("disable-auto-merge")) {
    overflowItems.push({
      key: "auto-merge-off",
      label: "Disable auto-merge",
      run: runPlain("disable-auto-merge"),
    });
  }
  if (isOpen && (detail.workflowApprovalsRequired ?? 0) > 0 && actions.has("approve-workflows")) {
    overflowItems.push({
      key: "approve-workflows",
      label: "Approve workflows",
      run: runPlain("approve-workflows"),
    });
  }
  if (isOpen && actions.has("close")) {
    overflowItems.push({
      key: "close",
      label: "Close pull request",
      danger: true,
      confirm: "close",
      run: runPlain("close"),
    });
  }
  if (detail.state === "closed" && actions.has("reopen")) {
    overflowItems.push({ key: "reopen", label: "Reopen pull request", run: runPlain("reopen") });
  }
  if (detail.state === "merged" && actions.has("revert")) {
    overflowItems.push({
      key: "revert",
      label: "Revert pull request",
      confirm: "revert",
      run: runPlain("revert"),
    });
  }
  if (!isOpen && actions.has("delete-branch")) {
    overflowItems.push({
      key: "delete-branch",
      label: "Delete branch",
      danger: true,
      confirm: "delete-branch",
      run: runPlain("delete-branch"),
    });
  }

  const CONFIRM_LABELS: Partial<Record<PullRequestAction, string>> = {
    close: "Click again to confirm close",
    revert: "Click again to confirm revert",
    "delete-branch": "Click again to delete branch",
  };

  const checksSummary = useMemo(() => summarizeChecks(detail.checks), [detail.checks]);
  const unresolvedThreadCount = useMemo(
    () => (activity?.reviewThreads ?? []).filter((t) => !t.isResolved).length,
    [activity?.reviewThreads],
  );

  const handleCopyBranch = async () => {
    try {
      await navigator.clipboard.writeText(detail.headBranch);
      setCopiedBranch("copied");
    } catch {
      // Clipboard may be restricted in the embedded view.
      setCopiedBranch("failed");
    }
    setTimeout(() => setCopiedBranch("idle"), 1500);
  };

  const handleSaveTitle = async () => {
    const trimmed = titleDraft.trim();
    if (!trimmed || trimmed === detail.title) {
      setEditingTitle(false);
      return;
    }
    setSavingEdit(true);
    try {
      await onUpdatePr({ title: trimmed });
      setEditingTitle(false);
    } catch {
      // App.tsx surfaces the error notice; keep the editor open for retry.
    } finally {
      setSavingEdit(false);
    }
  };

  const handleSaveBody = async () => {
    setSavingEdit(true);
    try {
      await onUpdatePr({ body: bodyDraft });
      setEditingBody(false);
    } catch {
      // App.tsx surfaces the error notice; keep the editor open for retry.
    } finally {
      setSavingEdit(false);
    }
  };

  const stateLabel =
    detail.state === "merged"
      ? "Merged"
      : detail.state === "closed"
        ? "Closed"
        : detail.isDraft
          ? "Draft"
          : "Open";

  const mergeStatus: Array<{ text: string; tone?: "error" | "warning" }> = [];
  if (isOpen && detail.mergeability === "conflicting") {
    mergeStatus.push({ text: `Conflicts with ${detail.baseBranch}`, tone: "error" });
  }
  if (isOpen && detail.autoMergeEnabled) {
    mergeStatus.push({ text: `Auto-merge (${detail.autoMergeMethod ?? "merge"}) enabled` });
  }
  if (detail.baseComparison === "behind" && (detail.behindBy ?? 0) > 0) {
    mergeStatus.push({
      text: `Behind ${detail.baseBranch} by ${detail.behindBy}`,
      tone: "warning",
    });
  }

  const tabCount = (id: DetailTab): { text: string; tone: "error" | "warning" } | null => {
    if (id === "checks" && checksSummary.failing > 0) {
      return { text: `${checksSummary.failing} failed`, tone: "error" };
    }
    if (id === "timeline" && unresolvedThreadCount > 0) {
      return { text: `${unresolvedThreadCount} open`, tone: "warning" };
    }
    return null;
  };

  return (
    <div className="pr-scroll">
      <section className="pr-detail" aria-label={`Pull request #${detail.number}`}>
        <nav className="pr-detail-nav" aria-label="Pull request breadcrumb">
          <button type="button" className="pr-detail-back" onClick={onBackToInbox}>
            <Icon name="chevron-left" /> Pull requests
          </button>
          <span aria-hidden="true">/</span>
          <span aria-current="page" title={`${detail.repository}#${detail.number}`}>
            #{detail.number}
          </span>
          <div className="pr-detail-nav-end">
            {showMerge && (
              <div
                className="pr-merge pr-anchor"
                ref={mergeRef}
                data-confirm={confirmingAction === "merge" || undefined}
              >
                <button
                  type="button"
                  disabled={actionPending}
                  title={`${MERGE_LABELS[effectiveMergeMethod]} pull request`}
                  onClick={() => {
                    if (confirmingAction !== "merge") {
                      setPopover(null);
                      setConfirmingAction("merge");
                      return;
                    }
                    setConfirmingAction(null);
                    void onRunAction("merge", { mergeMethod: effectiveMergeMethod });
                  }}
                >
                  <Icon
                    name={actionPending ? "spinner" : "merge"}
                    className={actionPending ? "pr-spin" : undefined}
                  />
                  {confirmingAction === "merge"
                    ? `Confirm ${effectiveMergeMethod}?`
                    : MERGE_LABELS[effectiveMergeMethod]}
                </button>
                {mergeMethods.length > 1 && (
                  <button
                    type="button"
                    aria-label="Choose merge method"
                    aria-expanded={popover === "merge-method"}
                    onClick={() => togglePopover("merge-method")}
                  >
                    <Icon name="chevron-down" />
                  </button>
                )}
                {popover === "merge-method" && (
                  <div className="pr-menu" role="menu" aria-label="Merge method">
                    {mergeMethods.map((method) => (
                      <button
                        key={method}
                        type="button"
                        role="menuitemradio"
                        aria-checked={effectiveMergeMethod === method}
                        onClick={() => {
                          setSelectedMergeMethod(method);
                          setPopover(null);
                        }}
                      >
                        {MERGE_LABELS[method]}
                        {effectiveMergeMethod === method && <Icon name="check" />}
                      </button>
                    ))}
                  </div>
                )}
              </div>
            )}
            <div className="panel-tools">
              <Tool
                icon="refresh"
                label="Refresh pull request"
                disabled={refreshing}
                className={refreshing ? "pr-tool-busy" : undefined}
                onClick={onRefresh}
              />
              <Tool
                icon="external-link"
                label="Open in browser"
                onClick={() => onOpenExternal(detail.url)}
              />
              {overflowItems.length > 0 && (
                <div className="pr-anchor" ref={actionsRef}>
                  <Tool
                    icon="more-horizontal"
                    label="Pull request actions"
                    aria-haspopup="menu"
                    aria-expanded={popover === "actions"}
                    onClick={() => togglePopover("actions")}
                  />
                  {popover === "actions" && (
                    <div className="pr-menu" role="menu" aria-label="Pull request actions">
                      {overflowItems.map((item) => {
                        const confirming = item.confirm && confirmingAction === item.confirm;
                        return (
                          <button
                            key={item.key}
                            type="button"
                            role="menuitem"
                            disabled={actionPending && item.key !== "edit-title" && item.key !== "edit-body"}
                            data-danger={item.danger || undefined}
                            data-confirm={confirming || undefined}
                            onClick={() => {
                              if (item.confirm && confirmingAction !== item.confirm) {
                                setConfirmingAction(item.confirm);
                                return;
                              }
                              closePopovers();
                              item.run();
                            }}
                          >
                            {confirming ? CONFIRM_LABELS[item.confirm!] : item.label}
                          </button>
                        );
                      })}
                    </div>
                  )}
                </div>
              )}
            </div>
          </div>
        </nav>

        {notice && (
          <div className="pr-notice" role="alert">
            <Icon name="warning" />
            <span>{notice}</span>
            <Tool icon="close" label="Dismiss notice" onClick={onDismissNotice} />
          </div>
        )}

        <div className="pr-detail-title">
          {editingTitle ? (
            <div className="pr-edit-row">
              <input
                type="text"
                className="pr-field"
                aria-label="Pull request title"
                value={titleDraft}
                autoFocus
                onChange={(e) => setTitleDraft(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter") void handleSaveTitle();
                  if (e.key === "Escape") setEditingTitle(false);
                }}
              />
              <button
                type="button"
                className="pr-pill"
                data-size="small"
                data-variant="primary"
                disabled={savingEdit}
                onClick={() => void handleSaveTitle()}
              >
                Save
              </button>
              <Tool icon="close" label="Cancel editing" onClick={() => setEditingTitle(false)} />
            </div>
          ) : (
            <h2 title={detail.title}>{detail.title}</h2>
          )}
          <span className="pr-detail-state" data-state={stateLabel}>
            {stateLabel}
          </span>
          <Tool
            label={condensed ? "Show details" : "Hide details"}
            icon={condensed ? "chevron-down" : "chevron-up"}
            aria-expanded={!condensed}
            onClick={() => setCondensed(!condensed)}
          />
        </div>

        {!condensed && (
          <dl className="pr-detail-meta">
            <MetaRow icon="folder-git" label="Repository">
              {detail.repository}
            </MetaRow>
            <MetaRow icon="agent" label="Author">
              {detail.author?.login ?? <span className="pr-detail-muted">Unknown</span>}
            </MetaRow>
            <MetaRow icon="clock" label="Updated at">
              {formatRelativeTime(detail.updatedAt)}
            </MetaRow>
            <MetaRow icon="branch" label="Branch">
              <span className="pr-detail-branch">
                {detail.headBranch} → {detail.baseBranch}
              </span>
              <Tool
                label={
                  copiedBranch === "copied"
                    ? "Branch copied"
                    : copiedBranch === "failed"
                      ? "Copy unavailable"
                      : "Copy branch"
                }
                icon={copiedBranch === "copied" ? "check" : "copy"}
                onClick={() => void handleCopyBranch()}
              />
            </MetaRow>
            <MetaRow icon="file-diff" label="Changes">
              <Counts added={detail.additions} removed={detail.deletions} />
            </MetaRow>
            <MetaRow icon="layers" label="Labels">
              {detail.labels.length > 0 ? (
                detail.labels.map((label) => (
                  <span key={label.name} className="pr-detail-label">
                    {label.name}
                  </span>
                ))
              ) : (
                <span className="pr-detail-muted">None</span>
              )}
              {canPickLabels && (
                <div className="pr-anchor" ref={labelsRef}>
                  <Tool
                    icon="edit"
                    label="Edit labels"
                    aria-haspopup="menu"
                    aria-expanded={popover === "labels"}
                    onClick={() => {
                      const opening = popover !== "labels";
                      togglePopover("labels");
                      if (opening) onLoadLabels();
                    }}
                  />
                  {popover === "labels" && (
                    <div className="pr-menu" data-align="start" role="menu" aria-label="Labels">
                      <div className="pr-menu-label">Labels</div>
                      {labelsLoading ? (
                        <div className="pr-menu-note">Loading…</div>
                      ) : labelCandidates.length === 0 ? (
                        <div className="pr-menu-note">No labels.</div>
                      ) : (
                        <div className="pr-menu-scroll">
                          {labelCandidates.map((cand) => (
                            <button
                              key={cand.name}
                              type="button"
                              role="menuitemcheckbox"
                              aria-checked={cand.isApplied}
                              onClick={() => void onToggleLabel(cand)}
                            >
                              <span className="pr-menu-item-label">
                                {cand.color && (
                                  <span
                                    className="pr-detail-label-dot"
                                    style={{ backgroundColor: `#${cand.color.replace(/^#/, "")}` }}
                                  />
                                )}
                                {cand.name}
                              </span>
                              {cand.isApplied && <Icon name="check" />}
                            </button>
                          ))}
                        </div>
                      )}
                    </div>
                  )}
                </div>
              )}
            </MetaRow>
            {(detail.reviewers.length > 0 || canPickReviewers) && (
              <MetaRow icon="users" label="Reviewers">
                {detail.reviewers.length > 0 ? (
                  detail.reviewers.map((r) => r.login).join(", ")
                ) : (
                  <span className="pr-detail-muted">None</span>
                )}
                {canPickReviewers && (
                  <div className="pr-anchor" ref={reviewersRef}>
                    <Tool
                      icon="edit"
                      label="Request reviewers"
                      aria-haspopup="menu"
                      aria-expanded={popover === "reviewers"}
                      onClick={() => {
                        const opening = popover !== "reviewers";
                        togglePopover("reviewers");
                        if (opening) onLoadReviewers();
                      }}
                    />
                    {popover === "reviewers" && (
                      <div
                        className="pr-menu"
                        data-align="start"
                        role="menu"
                        aria-label="Request reviewers"
                      >
                        <div className="pr-menu-label">Request reviewers</div>
                        {reviewersLoading ? (
                          <div className="pr-menu-note">Loading…</div>
                        ) : reviewerCandidates.length === 0 ? (
                          <div className="pr-menu-note">No reviewer candidates.</div>
                        ) : (
                          <div className="pr-menu-scroll">
                            {reviewerCandidates.map((cand) => (
                              <button
                                key={`${cand.kind}:${cand.id}`}
                                type="button"
                                role="menuitemcheckbox"
                                aria-checked={cand.isRequested}
                                onClick={() => void onToggleReviewer(cand)}
                              >
                                <span className="pr-menu-item-label">{cand.login}</span>
                                {cand.isRequested && <Icon name="check" />}
                              </button>
                            ))}
                          </div>
                        )}
                      </div>
                    )}
                  </div>
                )}
              </MetaRow>
            )}
            {mergeStatus.length > 0 && (
              <MetaRow icon="merge" label="Merge">
                {mergeStatus.map((item, i) => (
                  <span key={item.text} className="pr-detail-merge-status" data-tone={item.tone}>
                    {i > 0 ? "· " : ""}
                    {item.text}
                  </span>
                ))}
              </MetaRow>
            )}
          </dl>
        )}

        <nav className="detail-tabs" aria-label="Pull request sections">
          {SECTIONS.map((tab) => {
            const count = tabCount(tab.id);
            return (
              <button
                key={tab.id}
                type="button"
                aria-pressed={tab.id === activeTab}
                onClick={() => onTabChange(tab.id)}
              >
                {tab.label}
                {count && (
                  <span className="detail-tab-count" data-tone={count.tone}>
                    {count.text}
                  </span>
                )}
              </button>
            );
          })}
        </nav>

        {activeTab === "description" && (
          <div className="pr-detail-description">
            {editingBody ? (
              <div className="pr-edit-body">
                <textarea
                  rows={12}
                  className="pr-field pr-field-mono"
                  aria-label="Pull request description"
                  value={bodyDraft}
                  autoFocus
                  onChange={(e) => setBodyDraft(e.target.value)}
                />
                <div className="pr-edit-actions">
                  <button
                    type="button"
                    className="pr-pill"
                    data-size="small"
                    onClick={() => setEditingBody(false)}
                  >
                    Cancel
                  </button>
                  <button
                    type="button"
                    className="pr-pill"
                    data-size="small"
                    data-variant="primary"
                    disabled={savingEdit}
                    onClick={() => void handleSaveBody()}
                  >
                    Save
                  </button>
                </div>
              </div>
            ) : (
              <>
                <MarkdownBody
                  content={detail.body}
                  emptyText="No description provided."
                  onOpenExternal={onOpenExternal}
                />
                <ReactionsBar
                  reactions={activity?.reactions}
                  enabled={reactionsEnabled}
                  onToggle={(content, reacted) => onToggleReaction(null, content, reacted)}
                />
              </>
            )}
          </div>
        )}

        {activeTab === "checks" && (
          <ChecksTab
            checks={detail.checks}
            onOpenExternal={onOpenExternal}
            onFixFailingChecks={canSendPrompt ? onFixFailingChecks : undefined}
          />
        )}

        {activeTab === "timeline" && (
          <TimelineTab
            detail={detail}
            activity={activity}
            loadingActivity={loadingActivity}
            onAddComment={onAddComment}
            onReplyThread={onReplyThread}
            onResolveThread={onResolveThread}
            onSubmitReview={onSubmitReview}
            onToggleReaction={onToggleReaction}
            onFixReviewThreads={canSendPrompt ? onFixReviewThreads : undefined}
            onOpenExternal={onOpenExternal}
            onJumpToFile={onJumpToFile}
          />
        )}

        {activeTab === "code" && (
          <CodeTab
            files={codeFiles}
            loadingFiles={loadingCodeFiles}
            filesError={codeFilesError}
            viewedStates={viewedStates}
            canToggleViewed={canToggleViewed}
            diffsByPath={diffsByPath}
            selectedPath={selectedFilePath}
            reviewThreads={activity?.reviewThreads ?? []}
            canReply={detail.capabilities.review.reply && detail.viewerPermissions.comment}
            canResolve={detail.capabilities.review.resolve && detail.viewerPermissions.resolve}
            reactionsEnabled={reactionsEnabled}
            onSelectFile={onSelectFile}
            onToggleViewed={onToggleViewed}
            onReplyThread={onReplyThread}
            onResolveThread={onResolveThread}
            onToggleReaction={onToggleReaction}
            onOpenExternal={onOpenExternal}
          />
        )}
      </section>
    </div>
  );
}
