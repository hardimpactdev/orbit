import { FEED_THREAD } from "../../../lab-ios/src/data/fixtures";
import type {
  EnvironmentMachineKind,
  HoverErrorKind,
  HoverIssue,
  ThreadPullRequestInput,
} from "./threadHoverCardState";

export interface Thread {
  id: string;
  title: string;
  project: string;
  branch: string;
  age: string;
  prompt: string;
  reply: string;
  waiting?: boolean;
  provider?: "claude" | "openai";
  mark?: string | undefined;
  group?: string;
  subagents?: Subagent[] | undefined;
  /** Pinned threads sit above the pinned divider. */
  pinned?: boolean;
  /** The thread asks you a question; its badge is the amber question circle. */
  question?: boolean;
  /** Set on a subagent thread: the thread that started it. */
  parentId?: string;
  /** The sidebar row status (GPUI `RowStatus`); `question` above wins. */
  status?: RowStatus;
  /** Its server is disconnected: the row shows only the red bolt. */
  disconnected?: boolean;
  /** Optional environment display name shown in the hover card. */
  environment?: string | undefined;
  /** Machine icon kind for `environment` (matches GPUI `machine_icon_path`). */
  environmentIcon?: EnvironmentMachineKind | undefined;
  /** Model trigger label shown in the hover card (e.g. `Opus 5.5`). */
  model?: string | undefined;
  /** Linked issues shown in the hover card (not on the sidebar row). */
  issues?: readonly HoverIssue[] | undefined;
  /** Optional override when direct subagents exist outside `subagents`. */
  subagentCount?: number | undefined;
  /** Previous provider instance ids before a handoff. */
  handedOffFrom?: readonly string[] | undefined;
  /** Hover-card error state (`usage_limit` warning or `failed` destructive). */
  error?: HoverErrorKind | undefined;
  /** Linked pull requests shown in the hover-card footer. */
  prs?: readonly ThreadPullRequestInput[] | undefined;
}

/** GPUI `RowStatus` (`sidebar/thread_list.rs`). `done` (an unseen completion) draws no badge. */
export type RowStatus = "working" | "goal" | "waiting" | "approval" | "failed" | "done";


// Direct children only: the list never shows a subagent's own subagents.
export interface Subagent {
  id: string;
  title: string;
  provider: "claude" | "openai" | "antigravity";
  status: "working" | "waiting" | "idle";
}

const subagentsByThread: Record<string, Subagent[]> = {
  "server-cache": [
    { id: "server-cache-schema", title: "Write the cache schema migration", provider: "openai", status: "working" },
    { id: "server-cache-review", title: "Review cache invalidation", provider: "claude", status: "waiting" },
    { id: "server-cache-bench", title: "Benchmark cold start", provider: "antigravity", status: "idle" },
  ],
  "ios-cache": [{ id: "ios-cache-sync", title: "Foreground sync on resume", provider: "openai", status: "working" }],
  node: [
    { id: "node-hostname", title: "Run hostname on node-2", provider: "claude", status: "working" },
    { id: "node-report", title: "Report the result back", provider: "claude", status: "waiting" },
  ],
};

export const threads: Thread[] = [
  {
    id: "heroicons-lucide",
    title: "Expand Heroicons with Lucide Designs",
    project: "apps",
    branch: "heroicons-lucide",
    age: "4m",
    waiting: true,
    prompt: "How do the new glyphs look at sidebar size?",
    reply:
      "The solid 16 set keeps the small controls legible. The thread list and composer use the same glyphs.",
  },
  {
    id: "orbit-task-delivery",
    title: "Improve Orbit Task Delivery Speed",
    project: "orbit",
    branch: "main",
    age: "13m",
    waiting: true,
    prompt: "Where does task delivery spend its time?",
    reply:
      "The receipt arrives before the workspace is ready. The next step is to measure the time between those two events.",
  },
  {
    id: FEED_THREAD.key,
    title: FEED_THREAD.title,
    project: FEED_THREAD.project,
    branch: FEED_THREAD.branch ?? "",
    age: `${FEED_THREAD.minutesAgo}m`,
    provider: FEED_THREAD.instanceId === "claudeAgent" ? "claude" : "openai",
    prompt: "",
    reply: "",
  },
  {
    id: "orbit-task-receipt",
    title: "Hand two features to Orbit",
    project: "conn",
    branch: "main",
    age: "3h",
    prompt: "Hand the image attachments and the thread search work to Orbit.",
    reply: "I’ll create two Orbit tasks, one per feature.",
  },
  {
    id: "delegation-smoke",
    title: "Delegation test: agent → node-2",
    project: "No project",
    branch: "",
    age: "3h",
    environment: "node-2",
    environmentIcon: "mac-mini",
    model: "Opus 5.5",
    prompt:
      "Run the shell command `hostname`. Then call conn_thread_send with environmentId 19d47977-2bb3-4… and the result.",
    reply: "CHILD DONE node-2",
  },
  {
    id: "image-attachments",
    title: "Plan image attachments in the composer",
    project: "conn",
    branch: "main",
    age: "5h",
    environment: "node-1",
    environmentIcon: "server",
    model: "Opus 5.5",
    prs: [
      {
        number: 1931,
        title: "Attach images in the composer",
        state: "open",
        updatedAt: "2026-12-17T11:39:00Z",
      },
    ],
    prompt: "How should paste and drop work in the composer?",
    reply:
      "Keep the attachment visible until the message is sent. Show a preview, the filename, and a remove action on each chip.",
  },
  {
    id: "flaky-sync-tests",
    title: "Fix the flaky sync tests",
    project: "conn",
    branch: "fix/sync-tests",
    age: "10h",
    waiting: true,
    environment: "node-1",
    environmentIcon: "server",
    model: "Sonnet 5.5",
    prs: [
      {
        number: 1950,
        title: "Flush WAL checkpoint before reopening thread cache",
        state: "draft",
        updatedAt: "2026-12-17T08:10:00Z",
      },
      {
        number: 1952,
        title: "Wait for cache ack in deterministic sync harness",
        state: "open",
        updatedAt: "2026-12-17T10:25:00Z",
      },
      {
        number: 1924,
        title: "Replace sleep-based sync polling with barrier",
        state: "closed",
        updatedAt: "2026-12-15T19:00:00Z",
      },
      {
        number: 1936,
        title: "Serialize concurrent snapshot writes in tests",
        state: "merged",
        updatedAt: "2026-12-16T16:40:00Z",
      },
    ],
    prompt: "Can we make the cache test deterministic?",
    reply:
      "Wait for the cache write to finish before reopening the thread. The test can then assert the restored messages directly.",
  },
];

// The compact delegation workspace in the native comparison capture.
const referenceSidebar = [
  [
    "server-cache",
    "Build Conn Server thread cache",
    "conn",
    "feature/restore-branch",
    "1h",
    "What should the thread cache store?",
    "Keep the thread list and the latest messages together so reopening a thread can paint from disk.",
  ],
  [
    "ios-cache",
    "iOS offline cache, foreground sync",
    "conn",
    "feature/offline-model",
    "14m",
    "How does the list catch up when iOS comes back to the foreground?",
    "Show the cached list first, then apply thread updates from each connected environment.",
  ],
  [
    "gpui-cache",
    "GPUI offline cache production pass",
    "conn",
    "feature/offline-model",
    "14m",
    "Can GPUI reopen a cached thread while the server is offline?",
    "The sidebar and the latest messages can load from disk. When the connection returns, the timeline can catch up without moving the scroll position.",
  ],
  [
    "storage",
    "Conn External Storage",
    "apps",
    "",
    "2h",
    "Which data belongs in local storage?",
    "The local copy holds the thread outline and recent messages. The server supplies older messages when you scroll back.",
  ],
  [
    "link-node-2",
    "Link node-2 to the agent node",
    "No project",
    "",
    "3h",
    "Which environment should this child thread use?",
    "Select node-2 in the environment picker before starting the child thread.",
  ],
  [
    "agent-smoke",
    "agent smoke",
    "No project",
    "",
    "3h",
    "Which host handled the child run?",
    "node-2",
  ],
  [
    "free-space",
    "Find and Free Disk Space",
    "No project",
    "",
    "4m",
    "Where is the build using disk space?",
    "The largest items in this example are the incremental build directory and the local debug artifacts.",
  ],
  [
    "cached-threads",
    "GPUI cached thread list restoration",
    "conn",
    "spike/cached",
    "55m",
    "What happens when I reopen a long thread?",
    "The thread list and recent messages appear first. Older messages load when you jump to an earlier prompt.",
  ],
  [
    "quill-remarks",
    "Quill remarks",
    "apps",
    "",
    "12m",
    "Check the spacing above the thread title.",
    "The native card uses the same title inset in both appearances.",
  ],
  [
    "performance",
    "Thread performance",
    "apps",
    "",
    "1m",
    "Where should we measure startup?",
    "Measure from navigation to the first visible thread text, then repeat with a warm cache.",
  ],
  [
    "node",
    "Agent node delegation",
    "Conn - Dev",
    "conn/9-dev",
    "8m",
    "Send the child task to node-2.",
    "The child thread is attached to the selected environment.",
  ],
  [
    "zed",
    "Zed editor support",
    "Conn - Dev",
    "",
    "12m",
    "Can I use Zed to open a workspace?",
    "Open thread details and choose Zed from the editor menu.",
  ],
] as const;
// One row per GPUI status. `node` pursues a goal, so it keeps Goal while its subagents work.
const rowStatusById: Record<string, RowStatus> = {
  "gpui-cache": "working",
  storage: "goal",
  node: "goal",
  "quill-remarks": "approval",
  performance: "waiting",
  "free-space": "failed",
  "link-node-2": "done",
};
// Optional hover-card metadata showcasing GPUI's fields (PRs, issues, handoff, errors, long branch).
const hoverMetaById: Record<
  string,
  Pick<
    Thread,
    | "branch"
    | "environment"
    | "environmentIcon"
    | "model"
    | "issues"
    | "handedOffFrom"
    | "error"
    | "prs"
  >
> = {
  "server-cache": {
    branch: "feature/restore-branch",
    environment: "node-3",
    environmentIcon: "mac-studio",
    model: "GPT-6.2 Astra",
    issues: [{ key: "CON-418", title: "Persist sidebar thread cache across reconnects" }],
    // Deliberately unsorted, with one StackDismissed link newer than the rest to exercise sorting/filtering.
    prs: [
      {
        number: 1939,
        title: "Add cache schema version and migration guard",
        state: "merged",
        updatedAt: "2026-12-16T21:15:00Z",
      },
      {
        number: 1919,
        title: "Superseded snapshot format experiment",
        state: "open",
        source: "StackDismissed",
        updatedAt: "2026-12-17T11:20:00Z",
      },
      {
        number: 1948,
        title: "Persist latest thread snapshots in SQLite cache",
        state: "open",
        updatedAt: "2026-12-17T10:55:00Z",
      },
      {
        number: 1928,
        title: "Defer draft persistence when pasting into long threads",
        state: "closed",
        updatedAt: "2026-12-16T14:00:00Z",
      },
      {
        number: 1944,
        title: "Hydrate unread counts before initial sync completes",
        state: "open",
        isDraft: true,
        updatedAt: "2026-12-17T09:40:00Z",
      },
    ],
  },
  "ios-cache": {
    branch: "feature/offline-model",
    environment: "node-4",
    environmentIcon: "laptop",
    model: "GPT-6.2 Sol",
    handedOffFrom: ["claudeAgent"],
  },
  "gpui-cache": {
    // 45 chars: exercises `middleTruncate` at `BRANCH_CHAR_BUDGET = 38`.
    branch: "feature/offline-cache-production-pass-v2-sync",
    environment: "node-1",
    environmentIcon: "server",
    model: "GPT-6.2 Astra",
  },
  "free-space": {
    branch: "",
    environment: "node-2",
    environmentIcon: "mac-mini",
    model: "GPT-6.1 Sol",
    error: "failed",
  },
  performance: {
    branch: "",
    environment: "node-3",
    environmentIcon: "mac-studio",
    model: "GPT-6.2 Astra",
    error: "usage_limit",
  },
  node: {
    branch: "conn/9-dev",
    environment: "node-2",
    environmentIcon: "mac-mini",
    model: "Opus 5.5",
    issues: [
      { key: "ORB-91", title: "Route subagent runs to linked node-2" },
      { key: "ORB-94", title: "Show environment icon on hover card" },
    ],
    handedOffFrom: ["codex"],
  },
};
const capturedThreads: Thread[] = referenceSidebar.map(
  ([id, title, project, branch, age, prompt, reply]) => ({
    id,
    title,
    project,
    branch,
    age,
    prompt,
    reply,
    provider: ["link-node-2", "agent-smoke", "quill-remarks", "node"].includes(id)
      ? "claude"
      : "openai",
    waiting: ["ios-cache", "gpui-cache", "free-space", "quill-remarks", "node", "zed"].includes(
      id,
    ),
    mark: ["link-node-2", "free-space"].includes(id)
      ? "folder"
      : ["quill-remarks", "performance"].includes(id)
        ? "idea"
        : undefined,
    group: id === "agent-smoke" ? "General" : project,
    subagents: subagentsByThread[id],
    ...(id === "zed" ? { question: true } : {}),
    ...(rowStatusById[id] ? { status: rowStatusById[id] } : {}),
    ...(id === "cached-threads" ? { disconnected: true } : {}),
    ...(id === "server-cache" || id === "ios-cache" ? { pinned: true } : {}),
    ...hoverMetaById[id],
  }),
);
export const delegationThread = threads.find((t) => t.id === "delegation-smoke")!;
export const imageGallery: Thread = {
  id: "twelve-images",
  title: "Twelve image attachments",
  project: "conn",
  branch: "",
  age: "now",
  prompt: "Here are the 12 images.",
  reply: "",
};
export const filesThread: Thread = {
  id: "files-walkthrough",
  title: "Trace the order total",
  project: "orders",
  branch: "main",
  age: "now",
  prompt: "Where does the order total on this page come from?",
  reply:
    "The controller passes the order to the Blade view. Here is where the template displays its total.",
};
/** A running turn with follow-ups in the queue tray (`?queue=`, `?pending=`). */
export const queueThread: Thread = {
  id: "queued-follow-ups",
  title: "Queued follow-ups",
  project: "conn",
  branch: "main",
  age: "now",
  waiting: true,
  provider: "claude",
  prompt: "Run the whole test suite and fix what breaks.",
  reply: "",
};
/** Finished background commands, notices and warnings (`?work=`, `?expanded=1`). */
export const backgroundThread: Thread = {
  id: "background-commands",
  title: "Background commands",
  project: "conn",
  branch: "main",
  age: "now",
  provider: "claude",
  prompt: "Rebuild the dev app and tell me when it is up.",
  reply: "The rebuild runs in the background. I will report when it ends.",
};
/** Long scrollable thread reproducing GPUI's live turn transition and layout shift. */
export const layoutShiftDraft = "Does the layout jump when the working row finishes?";
export const layoutShiftThread: Thread = {
  id: "chat-layout-shift",
  title: "Chat turn layout shift",
  project: "conn",
  branch: "conn-chat-lab",
  age: "now",
  provider: "claude",
  environment: "conn-chat-lab",
  environmentIcon: "cloud",
  model: "Opus 5.5",
  prompt: "",
  reply: "",
};
export const comparisonThreads = [
  ...capturedThreads.slice(0, 4),
  delegationThread,
  ...capturedThreads.slice(4),
  ...threads.filter((t) => t !== delegationThread),
  filesThread,
  queueThread,
  backgroundThread,
  layoutShiftThread,
  imageGallery,
  {
    ...imageGallery,
    id: "image-layouts",
    title: "Image attachment layouts",
    prompt: "",
  },
];
export const defaultThread = threads[3]!;
// Each subagent opens as its own thread, so the sidebar can mark which one is open.
export const subagentThreads: Thread[] = comparisonThreads.flatMap((parent) =>
  (parent.subagents ?? []).map((a) => ({
    id: a.id,
    parentId: parent.id,
    title: a.title,
    project: parent.project,
    branch: parent.branch,
    age: parent.age,
    provider: a.provider === "claude" ? "claude" : "openai",
    environment: parent.environment,
    environmentIcon: parent.environmentIcon,
    model:
      a.provider === "claude"
        ? "Sonnet 5.5"
        : a.provider === "antigravity"
          ? "Gemini 3.6 Flash"
          : "GPT-6.2 Sol",
    prompt: a.title + ".",
    reply: a.status === "waiting" ? "Waiting on another subagent." : "Working on it.",
  })),
);
export const tasks = [
  {
    id: 482,
    title: "Image attachments in the composer",
    status: "Working",
    pr: 1931,
  },
  {
    id: 470,
    title: "Thread search across environments",
    status: "In review",
    pr: 1902,
  },
] as const;
export type Task = (typeof tasks)[number];

/** As the "+" menu lists them: Conn's built-in panels in its order (`RightPanelTab::MENU_ORDER`), then
 *  the others. Each works in every thread, with or without a project. */
export const panels = [
  "Browser",
  "Database",
  "Terminal",
  "Files",
  "Diff",
  "Pull requests",
  "Devices",
  "Tasks",
  "MCP",
  "API",
  "Mission Control",
] as const;
export type Panel = (typeof panels)[number];
/** The panels that also open as a standalone panel, in a window of their own. The others belong to a thread. */
export const standalonePanels = ["Mission Control", "Browser", "Database", "MCP", "API", "Devices"] as const satisfies readonly Panel[];
export type StandalonePanel = (typeof standalonePanels)[number];
export const standsAlone = (panel: string): panel is StandalonePanel =>
  (standalonePanels as readonly string[]).includes(panel);
/** A panel's name in the URL. */
export const panelSlug = (panel: Panel) => panel.toLowerCase().replaceAll(" ", "-");
