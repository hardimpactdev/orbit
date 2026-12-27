export interface ConnPanelBridgeConfig {
  url: string;
  token: string;
  /**
   * How the panel reaches its host. `loopback` (default) is the Mac Conn Server bridge at `url` with
   * `token`: `/conn/rpc`, `/api/send`, `/conn/host-action` and `/conn/events`. `webkit` is the
   * iPhone `window.webkit.messageHandlers.connPanel` handler, which relays only Hub `api.send`
   * requests; it has no URL and no token, and nothing is injected into the page.
   */
  transport?: "loopback" | "webkit";
  /**
   * The Hub this Mac is configured for (`ORBIT_HUB_URL`, else `ORBIT_GATEWAY_URL`), as an origin.
   * Absent when neither is set, on iPhone and from an older host: the default Hub then.
   */
  hubUrl?: string;
}

/** One request to the iPhone `connPanel` message handler (`PanelBridge.swift`). */
export interface WebKitPanelRequest {
  method: string;
  url: string;
  headers?: Record<string, string>;
  body?: string;
  bodyBase64?: string;
  timeoutMs?: number;
}

/** The iPhone `connPanel` handler's reply. `text` is present when the body is UTF-8. */
export interface WebKitPanelResponse {
  status: number;
  statusText: string;
  headers: Record<string, string>;
  bodyBase64: string;
  text?: string;
  truncated: boolean;
}

export interface WebKitMessageHandler {
  postMessage: (message: unknown) => Promise<unknown> | unknown;
}

export interface ConnPanelTheme {
  appearance: "light" | "dark";
  vars: Record<string, string>;
}

export interface ConnPanelContext {
  /** An opaque key for the owner's panels. Never parse it: it is not an environment id. */
  ownerKey: string;
  /**
   * The Conn Server environment that owns the panel (Mac `WebPanelContext.environmentId`). A host
   * that sends it declares the native Code handoff; `null` or absent means it must not be sent.
   */
  environmentId?: string | null;
  threadId?: string | null;
  projectId?: string | null;
  workspaceRoot?: string | null;
}

export interface WebMcpTool {
  name: string;
  description: string;
  inputSchema: Record<string, unknown>;
  annotations?: Record<string, unknown>;
  execute: (args: Record<string, unknown>, client?: unknown) => Promise<unknown> | unknown;
}

declare global {
  interface Window {
    webkit?: {
      messageHandlers?: Record<string, WebKitMessageHandler | undefined>;
    };
  }
  interface Navigator {
    modelContext?: {
      provideContext?: (options: { tools: WebMcpTool[] }) => void;
      registerTool?: (tool: WebMcpTool, options?: { signal?: AbortSignal }) => void;
    };
  }
  interface Window {
    __connPanel?: {
      setBridge: (bridge: ConnPanelBridgeConfig) => void;
      setTheme: (theme: ConnPanelTheme) => void;
      setContext: (context: ConnPanelContext) => void;
      handleToolCall: (toolName: string, args: unknown) => Promise<unknown>;
    };
    __connPanelPending?: Array<
      | { type: "bridge"; payload: ConnPanelBridgeConfig }
      | { type: "theme"; payload: ConnPanelTheme }
      | { type: "context"; payload: ConnPanelContext }
    >;
  }
}

export type PullRequestState = "open" | "closed" | "merged";
export type PullRequestListState = "all" | "open" | "closed" | "merged";
export type PullRequestInvolvement = "all" | "reviewing" | "authored";
export type PullRequestMergeability = "mergeable" | "conflicting" | "unknown";
export type PullRequestMergeMethod = "merge" | "squash" | "rebase" | "fast-forward";
export type PullRequestUpdateMethod = "merge" | "rebase";
export type PullRequestReviewVerdict = "comment" | "approve" | "request-changes";
export type PullRequestFileViewedState = "unviewed" | "viewed" | "dismissed";
export type PullRequestDiffSide = "left" | "right";
export type ReviewDiffChangeType = "change" | "rename-pure" | "rename-changed" | "new" | "deleted";
export type PullRequestSummaryReviewDecision =
  | "approved"
  | "changes-requested"
  | "review-required";
export type PullRequestSummaryChecksState = "passing" | "failing" | "pending";
export type PullRequestCheckStatus =
  | "pending"
  | "action-required"
  | "success"
  | "failure"
  | "skipped"
  | "neutral"
  | "cancelled";

export type PullRequestAction =
  | "merge"
  | "ready"
  | "draft"
  | "close"
  | "reopen"
  | "delete-branch"
  | "update-branch"
  | "enable-auto-merge"
  | "disable-auto-merge"
  | "revert"
  | "approve-workflows";

export type IssueReactionContent =
  | "thumbs-up"
  | "thumbs-down"
  | "laugh"
  | "hooray"
  | "confused"
  | "heart"
  | "rocket"
  | "eyes";

export type DetailTab = "description" | "checks" | "timeline" | "code";
export type PanelViewMode = "detail" | "inbox";

export interface IssueActor {
  isBot?: boolean;
  login: string;
  name?: string | null;
  avatarUrl?: string | null;
}

export interface IssueLabel {
  name: string;
  color?: string | null;
  description?: string | null;
}

export interface IssueReaction {
  content: IssueReactionContent;
  count: number;
  actors: string[];
  viewerHasReacted: boolean;
}

export interface PullRequestRef {
  projectId: string;
  projectSlug?: string | null;
  host?: string | null;
  expectedAccountId?: string | null;
  allowStale?: boolean | null;
  repository: string;
  number: number;
}

export interface ResolvedPullRequestTarget {
  reference: PullRequestRef;
  url?: string | null;
}

export interface PullRequestCheck {
  name: string;
  status: PullRequestCheckStatus;
  startedAt?: string | null;
  completedAt?: string | null;
  description?: string | null;
  url?: string | null;
  required?: boolean;
  placeholder?: boolean;
}

export interface PullRequestCapabilities {
  diff: boolean;
  comment: boolean;
  actions: Array<PullRequestAction | null>;
  mergeMethods: Array<PullRequestMergeMethod | null>;
  deleteBranch?: boolean;
  updateMethods?: Array<PullRequestUpdateMethod | null>;
  search: boolean;
  reactions?: boolean;
  viewedFiles?: "host" | "environment" | null;
  review: {
    inlineComment: boolean;
    rangeComment?: boolean;
    reply: boolean;
    resolve: boolean;
    verdicts: Array<PullRequestReviewVerdict | null>;
  };
  reviewers: {
    request: boolean;
    listCandidates: boolean;
    searchCandidates?: boolean;
  };
  edit?: {
    changeRequest: boolean;
    comment: boolean;
    maintainerEdits?: boolean;
  };
  labels?: boolean;
  withheldFileDiff?: boolean;
}

export interface PullRequestViewerPermissions {
  stackRebase?: boolean;
  actions: Array<PullRequestAction | null>;
  comment: boolean;
  resolve: boolean;
  verdicts: Array<PullRequestReviewVerdict | null>;
  requestReviewers: boolean;
  updateMethods?: Array<PullRequestUpdateMethod | null>;
  labels?: boolean;
  editChangeRequest?: boolean;
  maintainerEdits?: boolean;
}

export interface PullRequestMergeCapabilities {
  merge: boolean;
  squash: boolean;
  rebase: boolean;
  "fast-forward"?: boolean;
}

export interface PullRequestDetail {
  provider: string;
  capabilities: PullRequestCapabilities;
  viewerPermissions: PullRequestViewerPermissions;
  projectId: string;
  projectTitle: string;
  workspaceRoot: string;
  repository: string;
  number: number;
  title: string;
  body: string;
  url: string;
  author?: IssueActor | null;
  state: PullRequestState;
  isDraft: boolean;
  mergeability: PullRequestMergeability;
  rebaseRequired?: boolean;
  additions: number;
  deletions: number;
  changedFiles: number;
  headBranch: string;
  headRepositoryNameWithOwner?: string | null;
  headSha?: string | null;
  /** The base commit the pull request is compared against (Hub `baseRefOid`). */
  baseSha?: string | null;
  baseBranch: string;
  createdAt: string;
  updatedAt: string;
  observedAt?: number;
  mergedAt?: string | null;
  mergeCommitSha?: string | null;
  mergedBy?: IssueActor | null;
  closedAt?: string | null;
  reviewers: IssueActor[];
  labels: IssueLabel[];
  checks: PullRequestCheck[];
  mergeCapabilities: PullRequestMergeCapabilities;
  viewer?: string | null;
  baseComparison?: "up-to-date" | "behind" | "unknown" | null;
  behindBy?: number | null;
  autoMergeEnabled?: boolean;
  autoMergeMethod?: PullRequestMergeMethod | null;
  workflowApprovalsRequired?: number | null;
  mergeQueueRemoval?: { id: string; removedAt: string; reason?: string | null } | null;
  maintainerCanModify?: boolean;
}

export interface PullRequestComment {
  id: string;
  kind: "issue-comment" | "review-comment" | "review";
  author?: IssueActor | null;
  body: string;
  createdAt: string;
  editedAt?: string | null;
  url?: string | null;
  path?: string | null;
  reviewState?: string | null;
  reactions?: IssueReaction[];
  canEdit?: boolean;
}

export interface PullRequestThreadComment {
  id: string;
  author?: IssueActor | null;
  body: string;
  createdAt: string;
  editedAt?: string | null;
  url?: string | null;
  reviewUrl?: string | null;
  reactions?: IssueReaction[];
  canEdit?: boolean;
}

export interface PullRequestReviewThread {
  id: string;
  path: string;
  line?: number | null;
  side: PullRequestDiffSide;
  isResolved: boolean;
  isOutdated: boolean;
  comments: PullRequestThreadComment[];
  commentCount?: number;
  nextCommentsCursor?: string | null;
  canResolve?: boolean;
}

export interface PullRequestCommit {
  oid: string;
  messageHeadline: string;
  committedDate: string;
  additions?: number;
  deletions?: number;
  authors?: IssueActor[];
}

export interface PullRequestActivity {
  author?: IssueActor | null;
  reviewers?: IssueActor[];
  comments: PullRequestComment[];
  commentCount: number;
  commentsTruncated: boolean;
  reviewThreadsTruncated?: boolean;
  reviewThreads: PullRequestReviewThread[];
  commits: PullRequestCommit[];
  reactions?: IssueReaction[];
}

export interface PullRequestProviderSummary {
  host: string;
  kind: string;
  searchesOnHost: boolean;
  projectCount: number;
  projectIds?: string[];
  configured: boolean;
  detail?: string | null;
}

export interface PullRequestListEntry {
  provider: string;
  host: string;
  projectId: string;
  projectSlug?: string | null;
  projectTitle: string;
  projectCode?: string | null;
  repository: string;
  number: number;
  title: string;
  url: string;
  author?: IssueActor | null;
  headBranch: string;
  baseBranch: string;
  state: PullRequestState;
  isDraft: boolean;
  mergeability: PullRequestMergeability;
  rebaseRequired?: boolean;
  additions: number;
  deletions: number;
  createdAt: string;
  updatedAt: string;
  viewerReviewRequested: boolean;
  labels: IssueLabel[];
  reviewDecision?: PullRequestSummaryReviewDecision | null;
  checksState?: PullRequestSummaryChecksState | null;
}

export interface HubPullRequestsSyncStatus {
  trackedProjects: number;
  syncedProjects: number;
  lastSyncedAt?: string | null;
  degraded: boolean;
  notice?: string | null;
}

export interface HubPullRequestListResponse {
  entries: Array<
    Omit<PullRequestListEntry, "provider" | "mergeability"> & {
      provider?: string;
      mergeability?: PullRequestMergeability | null;
    }
  >;
  truncated: boolean;
  nextCursor?: string | null;
  viewerLogin?: string | null;
  canWrite: boolean;
  sync: HubPullRequestsSyncStatus;
}

export interface HubPullRequestLookupResponse {
  entry: Omit<PullRequestListEntry, "provider" | "mergeability"> & {
    provider?: string;
    mergeability?: PullRequestMergeability | null;
  };
}

export interface HubPullRequestViewResponse<T = unknown> {
  projectSlug: string;
  projectId: string;
  host: string;
  repository: string;
  number: number;
  view: string;
  canWrite: boolean;
  data: T;
}

export interface HubPullRequestRefreshResponse {
  queued: boolean;
  sync: HubPullRequestsSyncStatus;
}

export interface PullRequestListResult {
  viewers: Record<string, string>;
  providers: PullRequestProviderSummary[];
  entries: PullRequestListEntry[];
  errors: Array<{ projectId: string; projectTitle?: string; detail?: string; message?: string }>;
  truncated: boolean;
  nextCursors: Record<string, string>;
}

export interface PullRequestListStatsResult {
  stats: Array<{
    projectId: string;
    repository: string;
    number: number;
    additions: number;
    deletions: number;
  }>;
}

export interface PullRequestOmittedFileStat {
  path: string;
  additions: number;
  deletions: number;
}

export interface PullRequestDiffResult {
  patch: string;
  truncated: boolean;
  nextCursor: string | null;
  omittedFileStats?: PullRequestOmittedFileStat[];
  withheldFilesReadable?: boolean;
}

export interface PullRequestFilesViewedResult {
  files: Array<{ path: string; state: PullRequestFileViewedState }>;
  truncated: boolean;
}

export interface PullRequestReviewerCandidate {
  isBot?: boolean;
  login: string;
  name?: string | null;
  avatarUrl?: string | null;
  id: string;
  kind: "user" | "team";
  isRequested: boolean;
}

export interface PullRequestLabelCandidate {
  name: string;
  color?: string | null;
  description?: string | null;
  isApplied: boolean;
}

export interface ThreadPullRequestLink {
  host?: string | null;
  repository: string;
  number: number;
  url: string;
  projectId?: string | null;
  source?: string | null;
  linkedAt?: string | null;
  snapshot?: {
    state?: string | null;
    updatedAt?: string | null;
    syncedAt?: string | null;
  } | null;
}

export interface ThreadProjectionResponse {
  thread: {
    id: string;
    projectId: string;
    branch?: string | null;
    worktreePath?: string | null;
    pullRequests?: ThreadPullRequestLink[] | null;
    linkedPullRequest?: ThreadPullRequestLink | null;
    branchPullRequest?: ThreadPullRequestLink | null;
  };
}
