// Dev-only preview fixture (`?fixture=preview`, optional `&theme=light`, `&view=detail`,
// `&tab=description|checks|timeline|code`, `&state=all|open|merged|closed`). Production builds
// drop this file entirely via `import.meta.env.DEV` in `main.tsx`.

import { useEffect, useState } from "react";
import { applyTheme } from "@/bridge";
import { DetailView } from "@/components/DetailView";
import { InboxView } from "@/components/InboxView";
import { extractFilesFromDiffPage } from "@/lib/diff";
import type {
  DetailTab,
  PullRequestActivity,
  PullRequestDetail,
  PullRequestListEntry,
  PullRequestListState,
} from "@/types";

const params = new URLSearchParams(window.location.search);

const LIGHT_VARS: Record<string, string> = {
  background: "#ffffff",
  foreground: "#27272a",
  muted: "#f4f4f5",
  "muted-foreground": "#71717b",
  card: "#fcfcfc",
  "card-foreground": "#27272a",
  popover: "#ffffff",
  "popover-foreground": "#27272a",
  secondary: "#f4f4f5",
  "secondary-foreground": "#27272a",
  border: "#e4e4e7",
  ring: "#1b4ed8",
  primary: "#1b4ed8",
  "primary-foreground": "#ffffff",
  accent: "#f4f4f5",
  "accent-foreground": "#18181b",
  destructive: "#fb2c36",
  "destructive-foreground": "#c10007",
  warning: "#fe9a00",
  "warning-foreground": "#bb4d00",
  success: "oklch(69.6% 0.17 162.48)",
  "success-foreground": "oklch(50.8% 0.118 165.612)",
  info: "oklch(62.3% 0.214 259.815)",
  "info-foreground": "oklch(48.8% 0.243 264.376)",
  "code-background": "#fafafa",
  "shell-field": "#ffffff",
  "shell-control": "#f4f4f5",
  "shell-divider": "#e4e4e7",
};

if (params.get("theme") === "light") {
  applyTheme({ appearance: "light", vars: LIGHT_VARS });
}

const NOW = Date.now();
const ago = (minutes: number) => new Date(NOW - minutes * 60_000).toISOString();

const FIXTURE_ENTRIES: PullRequestListEntry[] = [
  {
    provider: "github",
    host: "github.com",
    projectId: "proj-conn",
    projectTitle: "Conn",
    repository: "nckrtl/conn",
    number: 140,
    title: "Align PR inbox status badges, 16px hover rings, and detail gutters",
    url: "https://github.com/nckrtl/conn/pull/140",
    author: { login: "nick" },
    headBranch: "feat/pr-panel-polish",
    baseBranch: "main",
    state: "open",
    isDraft: false,
    mergeability: "mergeable",
    additions: 184,
    deletions: 42,
    createdAt: ago(180),
    updatedAt: ago(8),
    viewerReviewRequested: false,
    labels: [{ name: "gpui", color: "3b82f6" }],
    reviewDecision: "approved",
    checksState: "passing",
  },
  {
    provider: "github",
    host: "github.com",
    projectId: "proj-orbit",
    projectTitle: "Orbit Runner",
    repository: "hardimpactdev/orbit-runner",
    number: 355,
    title: "Stream incremental syntax highlight states across long turns",
    url: "https://github.com/hardimpactdev/orbit-runner/pull/355",
    author: { login: "nick" },
    headBranch: "feat/stream-highlight",
    baseBranch: "main",
    state: "open",
    isDraft: false,
    mergeability: "mergeable",
    additions: 312,
    deletions: 89,
    createdAt: ago(240),
    updatedAt: ago(14),
    viewerReviewRequested: true,
    labels: [],
    reviewDecision: "review-required",
    checksState: "pending",
  },
  {
    provider: "github",
    host: "github.com",
    projectId: "proj-router",
    projectTitle: "Hero Router",
    repository: "hardimpactdev/hero-router",
    number: 88,
    title: "Guard QUIC fallback reconnect loop on sleeping macOS hosts",
    url: "https://github.com/hardimpactdev/hero-router/pull/88",
    author: { login: "alex" },
    headBranch: "fix/quic-wake",
    baseBranch: "main",
    state: "open",
    isDraft: false,
    mergeability: "conflicting",
    additions: 67,
    deletions: 19,
    createdAt: ago(420),
    updatedAt: ago(45),
    viewerReviewRequested: false,
    labels: [{ name: "bug", color: "ef4444" }],
    reviewDecision: "changes-requested",
    checksState: "failing",
  },
  {
    provider: "github",
    host: "github.com",
    projectId: "proj-conn",
    projectTitle: "Conn",
    repository: "nckrtl/conn",
    number: 141,
    title: "WIP: explore compact check summaries in detail header",
    url: "https://github.com/nckrtl/conn/pull/141",
    author: { login: "nick" },
    headBranch: "wip/compact-checks",
    baseBranch: "main",
    state: "open",
    isDraft: true,
    mergeability: "mergeable",
    additions: 24,
    deletions: 6,
    createdAt: ago(95),
    updatedAt: ago(62),
    viewerReviewRequested: false,
    labels: [],
    reviewDecision: null,
    checksState: null,
  },
  {
    provider: "github",
    host: "github.com",
    projectId: "proj-orbit",
    projectTitle: "Orbit Runner",
    repository: "hardimpactdev/orbit-runner",
    number: 347,
    title: "Tiered cold pack store and 14-day retention pruning",
    url: "https://github.com/hardimpactdev/orbit-runner/pull/347",
    author: { login: "nick" },
    headBranch: "feat/tiered-storage",
    baseBranch: "main",
    state: "merged",
    isDraft: false,
    mergeability: "mergeable",
    additions: 940,
    deletions: 215,
    createdAt: ago(1600),
    updatedAt: ago(300),
    viewerReviewRequested: false,
    labels: [],
    reviewDecision: "approved",
    checksState: "passing",
  },
  {
    provider: "github",
    host: "github.com",
    projectId: "proj-router",
    projectTitle: "Hero Router",
    repository: "hardimpactdev/hero-router",
    number: 79,
    title: "Revert experimental double-buffered socket reader",
    url: "https://github.com/hardimpactdev/hero-router/pull/79",
    author: { login: "sam" },
    headBranch: "revert/double-buf",
    baseBranch: "main",
    state: "closed",
    isDraft: false,
    mergeability: "unknown",
    additions: 12,
    deletions: 54,
    createdAt: ago(2800),
    updatedAt: ago(900),
    viewerReviewRequested: false,
    labels: [],
    reviewDecision: null,
    checksState: "failing",
  },
];

const SAMPLE_PATCH = [
  "diff --git a/src/components/InboxView.tsx b/src/components/InboxView.tsx",
  "--- a/src/components/InboxView.tsx",
  "+++ b/src/components/InboxView.tsx",
  "@@ -351,6 +351,10 @@ export function InboxView() {",
  "   return (",
  '-    <button className="px-3 py-2.5 hover:bg-muted/60">',
  '+    <button className="pr-inbox-row px-3 py-2.5">',
  "+      <ProjectStatusMark repository={entry.repository} badge={badge} />",
  "       <div className=\"min-w-0 flex-1\">",
  "         <span>{entry.title}</span>",
  "diff --git a/src/components/CodeTab.tsx b/src/components/CodeTab.tsx",
  "--- a/src/components/CodeTab.tsx",
  "+++ b/src/components/CodeTab.tsx",
  "@@ -224,4 +224,6 @@ export function CodeTab() {",
  "   return (",
  '-    <div className="flex h-full flex-col overflow-hidden">',
  '+    <div className="flex h-full min-h-0 flex-1 flex-col overflow-hidden">',
  "+      {/* Unified 20px optical left & right rails */}",
  "       <div className=\"flex shrink-0 flex-col\">",
].join("\n");

const SAMPLE_CODE_FILES = extractFilesFromDiffPage({
  patch: SAMPLE_PATCH,
  truncated: false,
  nextCursor: null,
});

const SAMPLE_DETAIL: PullRequestDetail = {
  provider: "github",
  capabilities: {
    diff: true,
    comment: true,
    actions: ["merge", "draft", "close"],
    mergeMethods: ["squash", "merge", "rebase"],
    search: true,
    reactions: true,
    viewedFiles: "host",
    review: {
      inlineComment: true,
      reply: true,
      resolve: true,
      verdicts: ["approve", "comment", "request-changes"],
    },
    reviewers: { request: true, listCandidates: true },
    edit: { changeRequest: true, comment: true },
    labels: true,
  },
  viewerPermissions: {
    actions: ["merge", "draft", "close"],
    comment: true,
    resolve: true,
    verdicts: ["approve", "comment", "request-changes"],
    requestReviewers: true,
    labels: true,
    editChangeRequest: true,
  },
  projectId: "proj-conn",
  projectTitle: "Conn",
  workspaceRoot: "/workspace/conn",
  repository: "nckrtl/conn",
  number: 140,
  title: "Align PR inbox status badges, 16px hover rings, and detail gutters",
  body: "Harmonizes the PR inbox rows with native Conn Desktop thread rows (`16x16` project monogram + `13x13` top-right superhero status disc with opaque hover cutout and `16px` concentric row hover radius) and aligns `DetailView` / `CodeTab` on a unified `20px` horizontal rail.",
  url: "https://github.com/nckrtl/conn/pull/140",
  author: { login: "nick" },
  state: "open",
  isDraft: false,
  mergeability: "mergeable",
  additions: 184,
  deletions: 42,
  changedFiles: SAMPLE_CODE_FILES.length,
  headBranch: "feat/pr-panel-polish",
  baseBranch: "main",
  createdAt: ago(180),
  updatedAt: ago(8),
  reviewers: [{ login: "alex" }],
  labels: [{ name: "gpui", color: "3b82f6" }],
  checks: [
    { name: "typecheck", status: "success", required: true },
    { name: "bun test", status: "success", required: true },
    { name: "vite build", status: "success" },
  ],
  mergeCapabilities: { merge: true, squash: true, rebase: true },
};

const SAMPLE_ACTIVITY: PullRequestActivity = {
  comments: [],
  commentCount: 0,
  commentsTruncated: false,
  reviewThreads: [],
  commits: [
    {
      oid: "80f81cd",
      messageHeadline: "feat(pr-panel): harmonize inbox badges and 20px detail rails",
      committedDate: ago(15),
    },
  ],
};

function installMockRpcFetch() {
  const originalFetch = window.fetch.bind(window);
  window.fetch = async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    if (url.endsWith("/conn/rpc") && init?.body) {
      const req = JSON.parse(String(init.body)) as {
        method: string;
        payload?: { state?: PullRequestListState; query?: string };
      };
      if (req.method === "pullRequests.list") {
        const state = req.payload?.state ?? "open";
        const query = (req.payload?.query ?? "").toLowerCase();
        const filtered = FIXTURE_ENTRIES.filter((e) => {
          if (state !== "all" && e.state !== state) return false;
          if (query && !`${e.title} ${e.repository}#${e.number}`.toLowerCase().includes(query)) {
            return false;
          }
          return true;
        });
        return new Response(
          JSON.stringify({
            ok: true,
            result: {
              viewers: {},
              providers: [],
              entries: filtered,
              errors: [],
              truncated: false,
              nextCursors: {},
            },
          }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        );
      }
      if (req.method === "pullRequests.listStats") {
        return new Response(JSON.stringify({ ok: true, result: { stats: [] } }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
    }
    return originalFetch(input, init);
  };
  return () => {
    window.fetch = originalFetch;
  };
}

export function PreviewFixture() {
  const [ready, setReady] = useState(false);
  const [view, setView] = useState<"inbox" | "detail">(
    params.get("view") === "detail" ? "detail" : "inbox",
  );
  const initialTabParam = params.get("tab");
  const [activeTab, setActiveTab] = useState<DetailTab>(
    initialTabParam === "code" ||
      initialTabParam === "checks" ||
      initialTabParam === "timeline"
      ? initialTabParam
      : "description",
  );
  const initialStateParam = params.get("state");
  const initialState: PullRequestListState =
    initialStateParam === "all" ||
    initialStateParam === "merged" ||
    initialStateParam === "closed"
      ? initialStateParam
      : "all";
  const [selectedPath, setSelectedPath] = useState<string | null>(
    SAMPLE_CODE_FILES[0]?.path ?? null,
  );
  const [viewedStates, setViewedStates] = useState<Record<string, "viewed" | "unviewed">>({});

  useEffect(() => {
    const restore = installMockRpcFetch();
    setReady(true);
    return restore;
  }, []);

  if (!ready) return null;

  if (view === "detail") {
    return (
      <DetailView
        detail={SAMPLE_DETAIL}
        activity={SAMPLE_ACTIVITY}
        loadingActivity={false}
        activeTab={activeTab}
        notice={null}
        actionPending={false}
        refreshing={false}
        codeFiles={SAMPLE_CODE_FILES}
        loadingCodeFiles={false}
        codeFilesError={null}
        viewedStates={viewedStates}
        diffsByPath={{}}
        selectedFilePath={selectedPath}
        reviewerCandidates={[]}
        reviewersLoading={false}
        labelCandidates={[]}
        labelsLoading={false}
        onDismissNotice={() => {}}
        onTabChange={setActiveTab}
        onBackToInbox={() => setView("inbox")}
        onRefresh={() => {}}
        onOpenExternal={() => {}}
        onRunAction={async () => {}}
        onUpdatePr={async () => {}}
        onLoadReviewers={() => {}}
        onToggleReviewer={async () => {}}
        onLoadLabels={() => {}}
        onToggleLabel={async () => {}}
        onAddComment={async () => {}}
        onReplyThread={async () => {}}
        onResolveThread={async () => {}}
        onSubmitReview={async () => {}}
        onToggleReaction={() => {}}
        onSelectFile={(path) => setSelectedPath(path)}
        onJumpToFile={(path) => {
          setSelectedPath(path);
          setActiveTab("code");
        }}
        onToggleViewed={(path, viewed) =>
          setViewedStates((prev) => ({ ...prev, [path]: viewed ? "viewed" : "unviewed" }))
        }
        onFixFailingChecks={() => {}}
        onFixReviewThreads={() => {}}
      />
    );
  }

  return (
    <InboxView
      bridge={{ url: "http://127.0.0.1:0", token: "preview" }}
      context={{ ownerKey: "preview", projectId: "proj-conn" }}
      initialState={initialState}
      refreshNonce={0}
      onOpenPullRequest={() => setView("detail")}
    />
  );
}
