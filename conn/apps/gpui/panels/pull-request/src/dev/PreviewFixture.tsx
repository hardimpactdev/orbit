// Dev-only preview fixture (`?fixture=preview`). Production builds drop this file via
// `import.meta.env.DEV` in `main.tsx`. It mirrors the design lab's pull request fixtures
// (`lab-ios/src/data/pullRequests.ts`, lab #318) so the panel and the lab can be compared side by
// side.
//
// Parameters:
//   theme=light            T3 Code Light (the lab's `theme=light`); default Dark Ocean.
//   view=detail            Detail view of #140; `tab=description|checks|timeline|code`.
//   state=open|all|…       Inbox `pullRequests.list` state (default open, the lab's default).
//   inbox=list|none|signed-out|no-cli|no-server|loading   Inbox data state.
//   caps=lab               Hide panel-only affordances (merge, comments, reactions, pickers).
//   activity=full          Add review threads, comments, reactions and commits to #140.

import { useEffect, useState } from "react";
import { applyTheme } from "@/bridge";
import { DetailView } from "@/components/DetailView";
import { InboxView } from "@/components/InboxView";
import type { FileDiffState } from "@/components/CodeTab";
import { type CodeFileEntry, parseUnifiedDiff } from "@/lib/diff";
import type {
  DetailTab,
  PullRequestActivity,
  PullRequestCheck,
  PullRequestDetail,
  PullRequestListEntry,
  PullRequestListState,
} from "@/types";

const params = new URLSearchParams(window.location.search);
const labCaps = params.get("caps") === "lab";
const fullActivity = params.get("activity") === "full";
const inboxMode = params.get("inbox") ?? "list";

/* The host's `theme_payload` for Dark Ocean and T3 Code Light, from their theme roles. */
const DARK_OCEAN_VARS: Record<string, string> = {
  background: "oklch(0.2154 0.0096 250)",
  foreground: "oklch(0.9903 0.0025 250)",
  muted: "oklch(0.2443 0.011 250)",
  "muted-foreground": "oklch(0.6919 0.0049 250)",
  card: "oklch(0.1676 0.0072 250)",
  "card-foreground": "oklch(0.9903 0.0025 250)",
  popover: "oklch(0.3235 0.0055 250)",
  "popover-foreground": "oklch(0.9903 0.0025 250)",
  secondary: "oklch(0.2837 0.0129 250)",
  "secondary-foreground": "oklch(0.9903 0.0025 250)",
  border: "oklch(0.27 0.009 250)",
  ring: "oklch(0.7589 0.037 250)",
  primary: "oklch(0.7934 0.0368 250)",
  "primary-foreground": "oklch(0.222 0.006 250)",
  accent: "oklch(0.3383 0.0156 250)",
  "accent-foreground": "oklch(0.9903 0.0025 250)",
  destructive: "oklch(0.655108 0.221148 23.473)",
  "destructive-foreground": "oklch(0.702184 0.189226 22.228)",
  success: "oklch(0.696 0.17 162.48)",
  "success-foreground": "oklch(0.765 0.177 163.223)",
  warning: "oklch(0.772406 0.172798 65.367)",
  "warning-foreground": "oklch(0.829017 0.171221 81.038)",
  info: "oklch(0.623 0.214 259.815)",
  "info-foreground": "oklch(0.707 0.165 254.624)",
  "code-background": "oklch(0.2216 0.0066 250)",
  "shell-field": "color-mix(in oklab, oklch(0.2154 0.0096 250) 92%, oklch(0.9903 0.0025 250))",
  "shell-control": "color-mix(in oklab, oklch(0.2154 0.0096 250) 91%, oklch(0.9903 0.0025 250))",
  "shell-divider": "color-mix(in oklab, oklch(0.2154 0.0096 250) 89%, oklch(0.9903 0.0025 250))",
};

const T3_LIGHT_VARS: Record<string, string> = {
  background: "color-mix(in oklab, #fafafa 40%, #fcfcfc)",
  foreground: "#27272a",
  muted: "#fafafa",
  "muted-foreground": "#71717b",
  card: "#ffffff",
  "card-foreground": "#27272a",
  popover: "#ffffff",
  "popover-foreground": "#27272a",
  secondary: "#fafafa",
  "secondary-foreground": "#27272a",
  border: "#e4e4e7",
  ring: "#1b4ed8",
  primary: "#1b4ed8",
  "primary-foreground": "#ffffff",
  accent: "#f4f4f5",
  "accent-foreground": "#18181b",
  destructive: "#fb2c36",
  "destructive-foreground": "#c10007",
  success: "oklch(0.696 0.17 162.48)",
  "success-foreground": "oklch(0.508 0.118 165.612)",
  warning: "#fe9a00",
  "warning-foreground": "#bb4d00",
  info: "oklch(0.623 0.214 259.815)",
  "info-foreground": "oklch(0.488 0.243 264.376)",
  "code-background": "#ffffff",
  "shell-field": "color-mix(in srgb, #fafafa 40%, transparent)",
  "shell-control": "#fafafa",
  "shell-divider": "color-mix(in oklab, #fafafa 90%, #27272a)",
};

applyTheme(
  params.get("theme") === "light"
    ? { appearance: "light", vars: T3_LIGHT_VARS }
    : { appearance: "dark", vars: DARK_OCEAN_VARS },
);

const NOW = Date.now();
const ago = (minutes: number) => new Date(NOW - minutes * 60_000).toISOString();
const DAY = 24 * 60;

function entry(
  partial: Pick<
    PullRequestListEntry,
    "projectTitle" | "repository" | "number" | "title" | "headBranch" | "additions" | "deletions"
  > & {
    author: string;
    minutesAgo: number;
    state: "open" | "closed" | "merged";
    isDraft?: boolean;
    checksState: PullRequestListEntry["checksState"];
    label: string;
  },
): PullRequestListEntry {
  return {
    provider: "github",
    host: "github.com",
    projectId: `proj-${partial.projectTitle.toLowerCase()}`,
    projectTitle: partial.projectTitle,
    repository: partial.repository,
    number: partial.number,
    title: partial.title,
    url: `https://github.com/${partial.repository}/pull/${partial.number}`,
    author: { login: partial.author },
    headBranch: partial.headBranch,
    baseBranch: "main",
    state: partial.state,
    isDraft: partial.isDraft ?? false,
    mergeability: "mergeable",
    additions: partial.additions,
    deletions: partial.deletions,
    createdAt: ago(partial.minutesAgo + 120),
    updatedAt: ago(partial.minutesAgo),
    viewerReviewRequested: false,
    labels: [{ name: partial.label, color: "3b82f6" }],
    reviewDecision: null,
    checksState: partial.checksState,
  };
}

// The lab's `requests` plus the desktop sidebar-sweep PR, in the lab's order.
const FIXTURE_ENTRIES: PullRequestListEntry[] = [
  entry({
    projectTitle: "Hauzer",
    repository: "hardimpactdev/hauzer",
    number: 140,
    title: "Add price changes and document controls for recurring expenses",
    author: "nckrtl",
    minutesAgo: 25 * DAY,
    state: "open",
    checksState: "passing",
    label: "expenses",
    additions: 318,
    deletions: 22,
    headBranch: "feat/recurring-expenses",
  }),
  entry({
    projectTitle: "Conn",
    repository: "nckrtl/conn",
    number: 1931,
    title: "Attach images in the composer",
    author: "orbit-bot",
    minutesAgo: 4,
    state: "open",
    checksState: "pending",
    label: "orbit",
    additions: 842,
    deletions: 113,
    headBranch: "orbit/482-image-attachments",
  }),
  entry({
    projectTitle: "Conn",
    repository: "nckrtl/conn",
    number: 1928,
    title: "Defer draft persistence when pasting into long threads",
    author: "nckrtl",
    minutesAgo: 12,
    state: "closed",
    checksState: "passing",
    label: "performance",
    additions: 46,
    deletions: 12,
    headBranch: "orbit/479-paste-performance",
  }),
  entry({
    projectTitle: "Orbit",
    repository: "hardimpactdev/orbit",
    number: 4812,
    title: "Renew TLS certificates before expiry",
    author: "orbit-bot",
    minutesAgo: 38,
    state: "open",
    checksState: "failing",
    label: "gateway",
    additions: 64,
    deletions: 18,
    headBranch: "fix/tls-renewal",
  }),
  entry({
    projectTitle: "Hauzer",
    repository: "nckrtl/hauzer",
    number: 211,
    title: "Show household inventory on the map",
    author: "nckrtl",
    minutesAgo: 120,
    state: "merged",
    checksState: "passing",
    label: "mobile",
    additions: 124,
    deletions: 37,
    headBranch: "feat/map-view",
  }),
  entry({
    projectTitle: "Conn",
    repository: "nckrtl/conn",
    number: 1934,
    title: "Restore the last open thread on launch",
    author: "nckrtl",
    minutesAgo: 8,
    state: "open",
    isDraft: true,
    checksState: "passing",
    label: "mobile",
    additions: 72,
    deletions: 16,
    headBranch: "feat/restore-thread",
  }),
  entry({
    projectTitle: "Conn",
    repository: "nckrtl/conn",
    number: 1924,
    title: "Show the last agent message above a question",
    author: "orbit-bot",
    minutesAgo: 60,
    state: "open",
    checksState: "pending",
    label: "mobile",
    additions: 56,
    deletions: 8,
    headBranch: "orbit/471-question-context",
  }),
  entry({
    projectTitle: "Conn",
    repository: "nckrtl/conn",
    number: 1902,
    title: "feat(web): sidebar sweep selects a range of threads",
    author: "nckrtl",
    minutesAgo: 26 * 60,
    state: "merged",
    checksState: "passing",
    label: "enhancement",
    additions: 301,
    deletions: 58,
    headBranch: "feat/sidebar-sweep-range",
  }),
];

// #140's review sample files (`reviewSamples[140]`).
const SAMPLE_FILES = [
  {
    path: "app/Models/RecurringExpense.php",
    additions: 196,
    deletions: 14,
    excerpt: [
      " class RecurringExpense extends Model",
      " {",
      "+    public function priceChanges(): HasMany",
      "+    {",
      "+        return $this->hasMany(ExpensePriceChange::class);",
      "+    }",
      "+",
      "+    public function priceAt(CarbonImmutable $date): int",
      "+    {",
      "+        $change = $this->priceChanges()",
      "+            ->whereDate('effective_on', '<=', $date)",
      "+            ->orderByDesc('effective_on')",
      "+            ->first();",
      "+",
      "+        return $change?->amount ?? $this->price;",
      "+    }",
      "+",
      "     public function recordPayment(CarbonImmutable $date): Payment",
      "     {",
      "-        $amount = $this->price;",
      "-",
      "         return $this->payments()->create([",
      "             'paid_on' => $date,",
      "-            'amount' => $amount,",
      "+            'amount' => $this->priceAt($date),",
      "             'currency' => $this->currency,",
      "         ]);",
      "     }",
      "+",
      "+    public function documents(): HasMany",
      "+    {",
      "+        return $this->hasMany(ExpenseDocument::class)",
      "+            ->latest('created_at');",
      "+    }",
      " }",
    ],
  },
  {
    path: "resources/js/expenses/Documents.vue",
    additions: 122,
    deletions: 8,
    excerpt: [
      ' <script setup lang="ts">',
      "-import type { ExpenseDocument } from './types';",
      "+import type { RecurringExpense } from './types';",
      " import DocumentList from './DocumentList.vue';",
      "+import DocumentUpload from './DocumentUpload.vue';",
      " ",
      "-defineProps<{ documents: ExpenseDocument[] }>();",
      "+defineProps<{ expense: RecurringExpense }>();",
      "+const emit = defineEmits<{",
      "+  upload: [file: File];",
      "+  remove: [documentId: number];",
      "+}>();",
      " </script>",
      " ",
      " <template>",
      '-  <DocumentList :items="documents" />',
      "+  <section>",
      "+    <DocumentUpload @select=\"emit('upload', $event)\" />",
      "+    <DocumentList",
      '+      :items="expense.documents"',
      "+      editable",
      "+      @remove=\"emit('remove', $event)\"",
      "+    />",
      "+  </section>",
      " </template>",
    ],
  },
];

function unifiedPatch(file: (typeof SAMPLE_FILES)[number]): string {
  const oldCount = file.excerpt.filter((l) => !l.startsWith("+")).length;
  const newCount = file.excerpt.filter((l) => !l.startsWith("-")).length;
  return [
    `diff --git a/${file.path} b/${file.path}`,
    `--- a/${file.path}`,
    `+++ b/${file.path}`,
    `@@ -1,${oldCount} +1,${newCount} @@`,
    ...file.excerpt,
  ].join("\n");
}

const SAMPLE_PATCH = SAMPLE_FILES.map(unifiedPatch).join("\n");
const PARSED = parseUnifiedDiff(SAMPLE_PATCH);
const SAMPLE_CODE_FILES: CodeFileEntry[] = SAMPLE_FILES.map((file, i) => ({
  path: file.path,
  oldPath: file.path,
  changeType: "change",
  additions: file.additions,
  deletions: file.deletions,
  hasHostCounts: true,
  patch: PARSED[i] ?? null,
}));

const CHECK_RUNS: Array<[string, number]> = [
  ["Formatting", 8],
  ["Lint", 24],
  ["Typecheck", 72],
  ["Unit tests", 158],
  ["Build", 46],
  ["Contract tests", 52],
  ["Integration tests", 197],
  ["Browser tests", 174],
];
const CHECKS_DONE = NOW - 25 * DAY * 60_000;
const SAMPLE_CHECKS: PullRequestCheck[] = CHECK_RUNS.map(([name, seconds]) => ({
  name,
  status: "success",
  startedAt: new Date(CHECKS_DONE - seconds * 1000).toISOString(),
  completedAt: new Date(CHECKS_DONE).toISOString(),
  url: `https://github.com/hardimpactdev/hauzer/actions/runs/${name.length}`,
}));

const verdicts = labCaps ? [] : (["approve", "comment", "request-changes"] as const);
const actions = labCaps ? [] : (["merge", "draft", "close"] as const);

const SAMPLE_DETAIL: PullRequestDetail = {
  provider: "github",
  capabilities: {
    diff: true,
    comment: !labCaps,
    actions: [...actions],
    mergeMethods: ["squash", "merge", "rebase"],
    search: true,
    reactions: !labCaps,
    viewedFiles: "host",
    review: {
      inlineComment: !labCaps,
      reply: !labCaps,
      resolve: !labCaps,
      verdicts: [...verdicts],
    },
    reviewers: { request: !labCaps, listCandidates: !labCaps },
    edit: { changeRequest: !labCaps, comment: !labCaps },
    labels: !labCaps,
  },
  viewerPermissions: {
    actions: [...actions],
    comment: !labCaps,
    resolve: !labCaps,
    verdicts: [...verdicts],
    requestReviewers: !labCaps,
    labels: !labCaps,
    editChangeRequest: !labCaps,
  },
  projectId: "proj-hauzer",
  projectTitle: "Hauzer",
  workspaceRoot: "/workspace/hauzer",
  repository: "hardimpactdev/hauzer",
  number: 140,
  title: "Add price changes and document controls for recurring expenses",
  body:
    "Track price changes and manage documents for recurring expenses.\n\n" +
    "Record each price change with its effective date and keep supporting documents on the recurring expense. Earlier payments retain the price that applied at the time.",
  url: "https://github.com/hardimpactdev/hauzer/pull/140",
  author: { login: "nckrtl" },
  state: "open",
  isDraft: false,
  mergeability: "mergeable",
  additions: 318,
  deletions: 22,
  changedFiles: SAMPLE_CODE_FILES.length,
  headBranch: "feat/recurring-expenses",
  baseBranch: "main",
  createdAt: ago(25 * DAY + 60),
  updatedAt: ago(25 * DAY),
  reviewers: [],
  labels: [{ name: "expenses", color: "3b82f6" }],
  checks: SAMPLE_CHECKS,
  mergeCapabilities: { merge: true, squash: true, rebase: true },
};

const SAMPLE_ACTIVITY: PullRequestActivity = {
  comments: [
    {
      id: "c-review-note",
      kind: "issue-comment",
      author: { login: "orbit-bot" },
      body: "Earlier payments keep their original amount after a price change.",
      createdAt: ago(25 * DAY + 30),
      reactions: fullActivity
        ? [{ content: "thumbs-up", count: 2, viewerHasReacted: true, actors: ["nckrtl", "alex"] }]
        : [],
    },
  ],
  commentCount: 1,
  commentsTruncated: false,
  reviewThreads: fullActivity
    ? [
        {
          id: "t1",
          path: "app/Models/RecurringExpense.php",
          line: 8,
          side: "right",
          isResolved: false,
          isOutdated: false,
          comments: [
            {
              id: "tc1",
              author: { login: "alex" },
              body: "Should `priceAt` fall back to the first change before `effective_on`?",
              createdAt: ago(25 * DAY + 20),
            },
          ],
        },
      ]
    : [],
  commits: fullActivity
    ? [
        {
          oid: "80f81cd4b2",
          messageHeadline: "feat(expenses): record price changes",
          committedDate: ago(25 * DAY + 50),
        },
      ]
    : [],
};

function json(result: unknown) {
  return new Response(JSON.stringify({ ok: true, result }), {
    status: 200,
    headers: { "Content-Type": "application/json" },
  });
}

function installMockFetch() {
  const originalFetch = window.fetch.bind(window);
  window.fetch = async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    if (url.endsWith("/conn/pull-requests/diff")) {
      return json({ patch: SAMPLE_PATCH, truncated: false, nextCursor: null });
    }
    if (url.endsWith("/conn/rpc") && init?.body) {
      const req = JSON.parse(String(init.body)) as {
        method: string;
        payload?: { state?: PullRequestListState; query?: string; involvement?: string };
      };
      if (req.method === "pullRequests.list") {
        if (inboxMode === "loading") return new Promise<Response>(() => {});
        if (inboxMode === "no-server") {
          return new Response(JSON.stringify({ ok: false, error: "Conn server unreachable." }), {
            status: 502,
            headers: { "Content-Type": "application/json" },
          });
        }
        const unconfigured =
          inboxMode === "signed-out"
            ? "Sign in to your source-control host to view pull requests."
            : inboxMode === "no-cli"
              ? "The source-control CLI is not installed on this server."
              : null;
        const state = req.payload?.state ?? "open";
        const query = (req.payload?.query ?? "").toLowerCase();
        const filtered =
          inboxMode === "list"
            ? FIXTURE_ENTRIES.filter((e) => {
                if (state !== "all" && e.state !== state) return false;
                if (req.payload?.involvement === "authored" && e.author?.login !== "nckrtl") {
                  return false;
                }
                if (query && !`${e.title} ${e.repository}#${e.number}`.toLowerCase().includes(query)) {
                  return false;
                }
                return true;
              })
            : [];
        return json({
          viewers: {},
          providers: [
            {
              host: "github.com",
              kind: "github",
              searchesOnHost: true,
              projectCount: 3,
              configured: !unconfigured,
              detail: unconfigured,
            },
          ],
          entries: filtered,
          errors: [],
          truncated: false,
          nextCursors: {},
        });
      }
      if (req.method === "pullRequests.listStats") {
        return json({ stats: [] });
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
  const tabParam = params.get("tab");
  const [activeTab, setActiveTab] = useState<DetailTab>(
    tabParam === "code" || tabParam === "checks" || tabParam === "timeline"
      ? tabParam
      : "description",
  );
  const stateParam = params.get("state");
  const initialState: PullRequestListState =
    stateParam === "all" || stateParam === "merged" || stateParam === "closed"
      ? stateParam
      : "open";
  const [selectedPath, setSelectedPath] = useState<string | null>(
    SAMPLE_CODE_FILES[0]?.path ?? null,
  );
  const [viewedStates, setViewedStates] = useState<Record<string, "viewed" | "unviewed">>({});
  const [diffsByPath] = useState<Record<string, FileDiffState>>({});

  useEffect(() => {
    const restore = installMockFetch();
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
        notice={params.get("notice")}
        actionPending={false}
        refreshing={false}
        codeFiles={SAMPLE_CODE_FILES}
        loadingCodeFiles={false}
        codeFilesError={null}
        viewedStates={viewedStates}
        diffsByPath={diffsByPath}
        selectedFilePath={selectedPath}
        reviewerCandidates={[
          { kind: "user", id: "alex", login: "alex", isRequested: false },
          { kind: "user", id: "sam", login: "sam", isRequested: true },
        ]}
        reviewersLoading={false}
        labelCandidates={[
          { name: "expenses", color: "3b82f6", isApplied: true },
          { name: "bug", color: "ef4444", isApplied: false },
        ]}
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
