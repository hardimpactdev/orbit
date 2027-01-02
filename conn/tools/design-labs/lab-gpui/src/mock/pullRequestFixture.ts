// The pull requests of the overview and of Mission Control's detail page. Repositories and authors
// are invented. `desktopPullRequests.ts` derives the Tasks board's linked records from these.

import { generatedName } from "./generatedName";

export type PullRequestState = "open" | "draft" | "merged" | "closed";
export type ReviewDecision = "approved" | "changes-requested" | "review-required";
export type CheckStatus = "Passed" | "Running" | "Queued" | "Failed" | "Skipped";

export interface CheckRun {
  readonly name: string;
  readonly status: CheckStatus;
  readonly seconds?: number;
  readonly required?: boolean;
}
export interface PullRequestLabel {
  readonly name: string;
  readonly color: string;
}
export interface PullRequestFile {
  readonly path: string;
  readonly change: "Modified" | "Added" | "Deleted" | "Renamed";
  readonly added: number;
  readonly removed: number;
}
export interface PullRequestComment {
  readonly id: string;
  readonly author: string;
  readonly body: string;
  readonly minutesAgo: number;
  readonly review?: string;
  readonly reactions?: readonly { readonly emoji: string; readonly count: number; readonly mine?: boolean }[];
}
export interface PullRequestThread {
  readonly id: string;
  readonly path: string;
  readonly line: number;
  readonly resolved?: boolean;
  readonly outdated?: boolean;
  readonly comments: readonly PullRequestComment[];
}
export interface PullRequestCommit {
  readonly sha: string;
  readonly title: string;
  readonly minutesAgo: number;
}

export interface PullRequestRecord {
  readonly project: string;
  readonly repo: string;
  readonly number: number;
  readonly title: string;
  readonly author: string;
  readonly branch: string;
  readonly state: PullRequestState;
  /** Minutes since the last update and since it was opened. */
  readonly updated: number;
  readonly created: number;
  readonly added: number;
  readonly removed: number;
  /** Left out when no checks are known. */
  readonly checks?: readonly CheckRun[];
  readonly conflicts?: boolean;
  readonly review?: ReviewDecision;
  readonly labels: readonly PullRequestLabel[];
  readonly reviewers: readonly string[];
  readonly body: string;
  readonly behindBy?: number;
  /** Its place in the merge queue, from 1. It is still open. */
  readonly queue?: number;
  /** Its workflows run only once someone approves them, as for a new contributor. */
  readonly workflowsWait?: boolean;
  readonly autoMerge?: boolean;
  readonly comments?: readonly PullRequestComment[];
  readonly threads?: readonly PullRequestThread[];
  readonly commits?: readonly PullRequestCommit[];
  readonly files?: readonly PullRequestFile[];
}

const HOUR = 60;
const DAY = 24 * HOUR;

const runNames: readonly (readonly [name: string, seconds: number])[] = [
  ["Formatting", 8],
  ["Lint", 24],
  ["Typecheck", 72],
  ["Unit tests", 158],
  ["Build", 46],
  ["Contract tests", 52],
  ["Integration tests", 197],
  ["Browser tests", 174],
  ["Docs build", 31],
  ["Migration check", 19],
  ["Dependency audit", 12],
  ["Package", 88],
];
/** Named runs from counts, in the order passed, failed, running, queued, skipped. */
function runs(counts: { passed: number; failed?: number; running?: number; queued?: number; skipped?: number }) {
  const statuses: CheckStatus[] = [
    ...Array<CheckStatus>(counts.passed).fill("Passed"),
    ...Array<CheckStatus>(counts.failed ?? 0).fill("Failed"),
    ...Array<CheckStatus>(counts.running ?? 0).fill("Running"),
    ...Array<CheckStatus>(counts.queued ?? 0).fill("Queued"),
    ...Array<CheckStatus>(counts.skipped ?? 0).fill("Skipped"),
  ];
  return statuses.map((status, index): CheckRun => {
    const [name, seconds] = runNames[index % runNames.length]!;
    return {
      name,
      status,
      ...(status === "Queued" || status === "Skipped" ? {} : { seconds }),
      ...(index < 3 ? { required: true } : {}),
    };
  });
}

const color = {
  hub: "3b82f6",
  desktop: "8b5cf6",
  timeline: "14b8a6",
  deploy: "f59e0b",
  dependencies: "6b7280",
  bug: "ef4444",
  sync: "10b981",
  search: "ec4899",
  docs: "64748b",
} as const;
const label = (name: string, hex: string = color.hub): PullRequestLabel => ({ name, color: hex });

/** The open ones, then the closed ones; the overview sorts them by their last update. */
export const PULL_REQUESTS: readonly PullRequestRecord[] = (
  [
    {
      project: "Orbit",
      repo: "example-org/orbit",
      number: 1931,
      title: "Attach images in the composer",
      author: "orbit-agent",
      branch: generatedName(482),
      state: "open",
      updated: 4,
      created: 52,
      added: 842,
      removed: 113,
      checks: runs({ passed: 4, running: 2, queued: 6 }),
      review: "review-required",
      labels: [label("composer", color.desktop)],
      reviewers: [],
      body: "Attach images on desktop and iOS, show each attachment above the input, and check the selected model’s image limits.",
      commits: [{ sha: "5d0e7b1c42", title: "feat(composer): attach images to a draft", minutesAgo: 20 }],
    },
    // The pull request of the contradictory task (ORB-303): review failed, checks passed, open.
    {
      project: "Orbit",
      repo: "example-org/orbit",
      number: 4893,
      title: "Keep a task’s card in its lane while its checks run again",
      author: "orbit-agent",
      branch: generatedName(503),
      state: "open",
      updated: 11,
      created: 31,
      added: 908,
      removed: 1530,
      checks: runs({ passed: 10 }),
      review: "changes-requested",
      labels: [label("board", color.desktop), label("hub")],
      reviewers: ["orbit-reviewer"],
      body: "A card keeps its lane while a rerun of its checks is in progress.\n\n## What changed\n\n- The Hub reports one lane per task, computed from its latest delivery.\n- The board no longer derives the lane from the pull request’s checks.\n- The old lane resolver and its fixtures are gone.\n\n## Verification\n\n- `npm run test -- board` passes.\n- A rerun on a task with an open pull request keeps its card in **In progress**.",
      comments: [
        {
          id: "c1",
          author: "orbit-reviewer",
          review: "changes requested",
          minutesAgo: 12,
          body: "A task whose pull request was closed still shows in **In progress**. One blocking finding is on the lane rule.",
        },
      ],
      threads: [
        {
          id: "t1",
          path: "crates/hub/src/board/lanes.rs",
          line: 84,
          comments: [
            {
              id: "t1c1",
              author: "orbit-reviewer",
              minutesAgo: 12,
              body: "`lane_of` ignores a closed pull request, so the card never leaves **In progress**.",
            },
          ],
        },
      ],
      commits: [
        { sha: "9c41e7ab20", title: "feat(board): report one lane per task", minutesAgo: 34 },
        { sha: "3f8a21c9d4", title: "refactor(board): remove the old lane resolver", minutesAgo: 31 },
      ],
      files: [
        { path: "crates/hub/src/board/lanes.rs", change: "Modified", added: 412, removed: 96 },
        { path: "crates/hub/src/board/resolver.rs", change: "Deleted", added: 0, removed: 1204 },
        { path: "crates/hub/src/api/tasks.rs", change: "Modified", added: 74, removed: 52 },
        { path: "panel/src/board/Board.tsx", change: "Modified", added: 188, removed: 178 },
        { path: "panel/src/board/lanes.test.ts", change: "Added", added: 234, removed: 0 },
      ],
    },
    {
      project: "Orbit",
      repo: "example-org/orbit",
      number: 4890,
      title: "Renew the Hub certificate on the serving node",
      author: "orbit-agent",
      branch: generatedName(476),
      state: "open",
      updated: 40,
      created: 2 * HOUR,
      added: 64,
      removed: 18,
      checks: runs({ passed: 6, running: 2, queued: 2 }),
      review: "approved",
      labels: [label("hub")],
      reviewers: ["orbit-reviewer"],
      autoMerge: true,
      body: "Renew the Hub certificate before expiry and verify it on the serving node.",
      comments: [
        {
          id: "c1",
          author: "orbit-reviewer",
          review: "approved",
          minutesAgo: 46,
          body: "The renewed certificate is served, and its expiry date matches the one the Hub stored.",
        },
      ],
      commits: [{ sha: "71be0d93aa", title: "fix(hub): renew the certificate before it expires", minutesAgo: 95 }],
      files: [
        { path: "crates/hub/src/tls/renew.rs", change: "Modified", added: 52, removed: 14 },
        { path: "crates/hub/src/tls/mod.rs", change: "Modified", added: 12, removed: 4 },
      ],
    },
    {
      project: "Orbit",
      repo: "example-org/orbit",
      number: 4879,
      title: "Offer Retry on a failed deploy",
      author: "orbit-agent",
      branch: generatedName(491),
      state: "open",
      updated: 55,
      created: 9 * HOUR,
      added: 96,
      removed: 21,
      checks: runs({ passed: 9 }),
      review: "approved",
      labels: [label("deploy", color.deploy)],
      reviewers: ["orbit-reviewer", "dev-one"],
      body: "A failed deploy offers **Retry**, which runs the deploy step once.\n\n- The button shows only while the deploy is failed.\n- A second press while a retry runs does nothing.",
      comments: [
        {
          id: "c1",
          author: "orbit-reviewer",
          review: "approved",
          minutesAgo: 70,
          body: "A retry runs once, also after a double click.",
          reactions: [{ emoji: "👍", count: 2, mine: true }],
        },
      ],
      commits: [
        { sha: "c02f6d1e88", title: "feat(deploy): retry a failed deploy", minutesAgo: 8 * HOUR },
        { sha: "e7719b5a03", title: "test(deploy): a retry runs once", minutesAgo: 7 * HOUR },
      ],
      files: [
        { path: "crates/ext-tasks/src/deploy/retry.rs", change: "Added", added: 71, removed: 0 },
        { path: "crates/ext-tasks/src/deploy/mod.rs", change: "Modified", added: 25, removed: 21 },
      ],
    },
    {
      project: "Orbit",
      repo: "example-org/orbit",
      number: 1924,
      title: "Show the last agent message above a question",
      author: "orbit-agent",
      branch: generatedName(471),
      state: "open",
      updated: 58,
      created: 84,
      added: 56,
      removed: 8,
      checks: runs({ passed: 3, running: 1, queued: 2 }),
      labels: [label("composer", color.desktop)],
      reviewers: [],
      body: "Keep the preceding agent message visible while choosing an answer.",
    },
    {
      project: "Orbit",
      repo: "example-org/orbit",
      number: 4867,
      title: "Move task receipts to the objective evidence format",
      author: "orbit-agent",
      branch: generatedName(485),
      state: "open",
      updated: 4 * HOUR,
      created: 30 * HOUR,
      added: 2340,
      removed: 1180,
      checks: runs({ passed: 4, running: 3, queued: 5 }),
      review: "review-required",
      labels: [label("hub")],
      reviewers: ["orbit-reviewer"],
      behindBy: 3,
      body: "Receipts report evidence per objective, and old receipts still parse. See [the format](https://example.com/objective-evidence).\n\n- [x] The schema carries evidence per objective\n- [x] Old receipts still parse\n- [ ] The old receipt writer is removed",
      commits: [
        { sha: "0a9d3c77f1", title: "feat(receipts): evidence per objective", minutesAgo: 26 * HOUR },
        { sha: "b45e80c6d9", title: "feat(store): migrate stored receipts", minutesAgo: 9 * HOUR },
        { sha: "44f1ea2b07", title: "docs(tasks): explain objective evidence", minutesAgo: 4 * HOUR },
      ],
      files: [
        { path: "crates/ext-tasks/src/receipt.rs", change: "Modified", added: 811, removed: 402 },
        { path: "crates/ext-tasks/src/evidence/mod.rs", change: "Modified", added: 590, removed: 388 },
        { path: "crates/ext-tasks/src/evidence/objective.rs", change: "Added", added: 402, removed: 0 },
        { path: "crates/ext-tasks/src/evidence/legacy.rs", change: "Renamed", added: 21, removed: 34 },
        { path: "crates/hub/src/api/tasks.rs", change: "Modified", added: 118, removed: 77 },
        { path: "docs/concepts/tasks.mdx", change: "Modified", added: 96, removed: 41 },
        { path: "docs/openapi.json", change: "Modified", added: 302, removed: 238 },
      ],
    },
    {
      project: "Ledger",
      repo: "example-labs/ledger",
      number: 57,
      title: "Bump the sync client from 4.2.0 to 4.3.1",
      author: "dependency-bot",
      branch: "deps/sync-client-4.3.1",
      state: "open",
      updated: 48,
      created: 3 * HOUR,
      added: 14,
      removed: 14,
      checks: runs({ passed: 2 }),
      labels: [label("dependencies", color.dependencies)],
      reviewers: [],
      body: "Bumps the sync client from 4.2.0 to 4.3.1.\n\n> 4.3.1 fixes a reconnect loop after the device wakes.",
    },
    {
      project: "Orbit",
      repo: "example-org/orbit",
      number: 4871,
      title: "Collapse repeated tool calls in the timeline",
      author: "orbit-agent",
      branch: generatedName(487),
      state: "open",
      updated: 5 * HOUR,
      created: 27 * HOUR,
      added: 318,
      removed: 74,
      checks: runs({ passed: 10 }),
      review: "changes-requested",
      labels: [label("timeline", color.timeline)],
      reviewers: ["orbit-reviewer"],
      body: "Group runs of the same tool call into one row that expands.",
    },
    {
      project: "Relay",
      repo: "example-studio/relay",
      number: 318,
      title: "Retry a delivery when the receiver answers late",
      author: "dev-two",
      branch: "fix/late-receivers",
      state: "open",
      updated: 19,
      created: 28 * HOUR,
      added: 955,
      removed: 11,
      checks: runs({ passed: 7, failed: 2, skipped: 1 }),
      review: "review-required",
      labels: [label("bug", color.bug), label("delivery", color.deploy)],
      reviewers: ["dev-one"],
      body: "A delivery whose receiver answers after the timeout runs once more, for at most two seconds.",
      comments: [
        {
          id: "c1",
          author: "dev-one",
          minutesAgo: 6 * HOUR,
          body: "The browser tests time out on the last step. Is the two-second limit too short for the CI machine?",
        },
      ],
      threads: [
        {
          id: "t1",
          path: "src/delivery/retry.ts",
          line: 41,
          comments: [
            {
              id: "t1c1",
              author: "dev-one",
              minutesAgo: 6 * HOUR,
              body: "Should this stop as soon as the receiver is removed?",
            },
            { id: "t1c2", author: "dev-two", minutesAgo: 5 * HOUR, body: "Yes, I will add it." },
          ],
        },
        {
          id: "t2",
          path: "src/delivery/retry.ts",
          line: 12,
          resolved: true,
          comments: [{ id: "t2c1", author: "dev-one", minutesAgo: 20 * HOUR, body: "Name the constant." }],
        },
      ],
      commits: [
        { sha: "a81c5e90d2", title: "fix(delivery): retry a late receiver", minutesAgo: 27 * HOUR },
        { sha: "17d2bb4f6c", title: "test(delivery): a receiver that answers late", minutesAgo: 19 },
      ],
      files: [
        { path: "src/delivery/retry.ts", change: "Modified", added: 118, removed: 11 },
        { path: "src/delivery/retry.test.ts", change: "Added", added: 837, removed: 0 },
      ],
    },
    {
      project: "Orbit",
      repo: "example-org/orbit",
      number: 4874,
      title: "Show each node’s uptime in Devices",
      author: "orbit-agent",
      branch: generatedName(489),
      state: "open",
      updated: 11 * HOUR,
      created: 20 * HOUR,
      added: 142,
      removed: 19,
      checks: runs({ passed: 8 }),
      review: "review-required",
      labels: [label("devices", color.desktop)],
      reviewers: ["orbit-reviewer"],
      body: "Each node card shows how long the node has been up.",
    },
    {
      project: "Orbit",
      repo: "example-org/orbit",
      number: 4882,
      title: "Restore the last open thread on launch",
      author: "orbit-agent",
      branch: generatedName(481),
      state: "open",
      updated: 26 * HOUR,
      created: 2 * DAY,
      added: 72,
      removed: 16,
      checks: runs({ passed: 7 }),
      conflicts: true,
      review: "approved",
      labels: [label("desktop", color.desktop)],
      reviewers: ["orbit-reviewer"],
      behindBy: 14,
      body: "Reopen the last open thread at its saved scroll position.",
      comments: [
        {
          id: "c1",
          author: "orbit-reviewer",
          review: "approved",
          minutesAgo: 27 * HOUR,
          body: "The thread reopens where it was left.",
        },
      ],
      commits: [{ sha: "2be6f0a71d", title: "feat(desktop): restore the last open thread", minutesAgo: 2 * DAY }],
      files: [
        { path: "desktop/src/session/restore.rs", change: "Added", added: 58, removed: 0 },
        { path: "desktop/src/session/mod.rs", change: "Modified", added: 14, removed: 16 },
      ],
    },
    {
      project: "Mission Control",
      repo: "example-org/mission-control",
      number: 212,
      title: "Rebuild the instance list on the shared table",
      author: "dev-one",
      branch: "feat/shared-table",
      state: "draft",
      updated: 2 * HOUR,
      created: 3 * DAY,
      added: 4012,
      removed: 1530,
      checks: runs({ passed: 1, running: 1 }),
      conflicts: true,
      labels: [label("instances", color.desktop), label("refactor", color.docs)],
      reviewers: [],
      behindBy: 21,
      body: "Moves the instance list to the shared table, with the same columns and sorting.\n\nNot ready: the narrow layout still wraps.",
      commits: [
        { sha: "d9034cc1be", title: "refactor(instances): use the shared table", minutesAgo: 3 * DAY },
        { sha: "6ef19a5c02", title: "wip: narrow layout", minutesAgo: 2 * HOUR },
      ],
      files: [
        { path: "src/instances/InstanceList.tsx", change: "Modified", added: 1874, removed: 1306 },
        { path: "src/shared/Table.tsx", change: "Added", added: 2138, removed: 0 },
        { path: "src/instances/columns.ts", change: "Deleted", added: 0, removed: 224 },
      ],
    },
    {
      project: "Harbor",
      repo: "example-research-collective/harbor-search-service",
      number: 88,
      title:
        "Rank recent documents above older matches when both score the same, keep the order stable while results stream in, and explain in each result why it sits where it does",
      author: "a-contributor-with-a-long-name",
      branch: "feat/rank-recent-documents-above-older-matches-with-a-stable-order",
      state: "open",
      updated: 3 * HOUR,
      created: 9 * DAY,
      added: 12_480,
      removed: 3_907,
      checks: runs({ passed: 12 }),
      review: "changes-requested",
      labels: [
        label("search", color.search),
        label("ranking", color.timeline),
        label("needs migration", color.deploy),
        label("api"),
        label("documentation", color.docs),
        label("good to pair on", color.sync),
        label("performance", color.bug),
        label("release notes needed", color.desktop),
        label("breaking change", color.bug),
        label("streaming", color.timeline),
      ],
      reviewers: [
        "dev-one",
        "dev-two",
        "dev-three",
        "orbit-reviewer",
        "a-reviewer-with-a-long-name",
        "example-research-collective/search",
        "example-research-collective/docs",
      ],
      behindBy: 6,
      body: "Two documents that match a query equally well now sort newest first.\n\n## Outcome\n\nThe order never changes while results stream in, and each result says why it sits where it does.\n\n## Notes\n\n1. The score is rounded to three decimals before it is compared.\n2. A result without a date sorts last.\n\n```ts\nresults.sort((a, b) => b.score - a.score || b.writtenAt - a.writtenAt);\n```",
      comments: [
        {
          id: "c1",
          author: "a-reviewer-with-a-long-name",
          review: "changes requested",
          minutesAgo: 3 * DAY,
          body: "The rounded score moves two of the sample results. Compare the exact score and use the date only for a real tie.",
          reactions: [
            { emoji: "👍", count: 4 },
            { emoji: "👀", count: 1, mine: true },
          ],
        },
        {
          id: "c2",
          author: "a-contributor-with-a-long-name",
          minutesAgo: 3 * HOUR,
          body: "Done for the API. The command line still rounds.",
        },
      ],
      commits: [
        { sha: "f30b7de481", title: "feat(search): sort equal matches newest first", minutesAgo: 9 * DAY },
        { sha: "8aa2c91e57", title: "feat(search): explain each result’s place", minutesAgo: 5 * DAY },
        { sha: "c6671fd09b", title: "fix(search): compare the exact score", minutesAgo: 2 * DAY },
      ],
      files: [
        { path: "services/search/src/ranking/recency.ts", change: "Added", added: 2310, removed: 0 },
        { path: "services/search/src/ranking/index.ts", change: "Modified", added: 1480, removed: 1207 },
        { path: "services/search/src/stream/order.ts", change: "Modified", added: 990, removed: 610 },
        { path: "services/search/src/explain/reasons.ts", change: "Added", added: 1722, removed: 0 },
        { path: "services/search/src/explain/legacy.ts", change: "Deleted", added: 0, removed: 1844 },
        { path: "services/search/test/ranking.test.ts", change: "Modified", added: 4180, removed: 201 },
        { path: "services/search/test/stream.test.ts", change: "Modified", added: 1598, removed: 45 },
        { path: "docs/search/ranking.md", change: "Modified", added: 200, removed: 0 },
      ],
    },
    {
      project: "Atlas",
      repo: "example-org/atlas",
      number: 233,
      title: "Show opening hours on a place’s details",
      author: "example-dev",
      branch: "feat/opening-hours",
      state: "open",
      updated: 4 * DAY,
      created: 5 * DAY,
      added: 187,
      removed: 42,
      workflowsWait: true,
      labels: [],
      reviewers: [],
      body: "",
    },
    {
      project: "Ledger",
      repo: "example-labs/ledger",
      number: 54,
      title: "Export a ledger as an encrypted archive",
      author: "dev-two",
      branch: "feat/encrypted-export",
      state: "draft",
      updated: 6 * DAY,
      created: 8 * DAY,
      added: 611,
      removed: 27,
      checks: runs({ passed: 2 }),
      labels: [label("export", color.sync)],
      reviewers: [],
      body: "Writes every record and attachment to one archive that only the ledger key opens.",
      commits: [
        { sha: "e5a07b3c91", title: "feat(export): write an encrypted archive", minutesAgo: 7 * DAY },
        { sha: "20cf84d6ab", title: "wip: restore into an empty ledger", minutesAgo: 6 * DAY },
      ],
      files: [
        { path: "src/export/archive.ts", change: "Added", added: 402, removed: 0 },
        { path: "src/export/archive.test.ts", change: "Added", added: 181, removed: 0 },
        { path: "src/export/index.ts", change: "Modified", added: 28, removed: 27 },
      ],
    },
    {
      project: "Compass",
      repo: "example-studio/compass",
      number: 311,
      title: "Bump the bundler from 8.2.0 to 8.3.8 and its plugins",
      author: "dependency-bot",
      branch: "deps/bundler-8.3.8",
      state: "open",
      updated: 8 * HOUR,
      created: 9 * HOUR,
      added: 1204,
      removed: 1188,
      checks: runs({ passed: 1, failed: 1 }),
      labels: [label("dependencies", color.dependencies)],
      reviewers: [],
      body: "Bumps the bundler from 8.2.0 to 8.3.8.",
    },
    {
      project: "Harbor",
      repo: "example-research-collective/harbor-search-service",
      number: 81,
      title: "Keep a document’s source link after it is merged with another",
      author: "dev-three",
      branch: "fix/keep-source-link",
      state: "open",
      updated: 16 * DAY,
      created: 20 * DAY,
      added: 78,
      removed: 9,
      checks: runs({ passed: 2 }),
      conflicts: true,
      review: "approved",
      labels: [label("search", color.search)],
      reviewers: ["dev-one"],
      body: "A merged document lists the source of every part.",
    },
    {
      project: "Mission Control",
      repo: "example-org/mission-control",
      number: 198,
      title: "Group the instance list by node",
      author: "dev-three",
      branch: "feat/group-by-node",
      state: "open",
      updated: 34 * DAY,
      created: 41 * DAY,
      added: 264,
      removed: 131,
      checks: runs({ passed: 2 }),
      review: "review-required",
      labels: [label("instances", color.desktop)],
      reviewers: ["dev-one"],
      body: "Groups instances under their node, with the node’s free disk in the heading.",
    },
    // In the merge queue, first and second in line.
    {
      project: "Orbit",
      repo: "example-org/orbit",
      number: 4885,
      title: "Keep the node list’s order while it refreshes",
      author: "dev-one",
      branch: "fix/node-order",
      state: "open",
      updated: 9,
      created: 26 * HOUR,
      added: 38,
      removed: 12,
      checks: runs({ passed: 9 }),
      review: "approved",
      queue: 1,
      labels: [label("hub")],
      reviewers: ["dev-two"],
      body: "Nodes keep their place while their state refreshes.",
    },
    {
      project: "Orbit",
      repo: "example-org/orbit",
      number: 4887,
      title: "Name the node in every failed deploy",
      author: "orbit-agent",
      branch: generatedName(494),
      state: "open",
      updated: 6,
      created: 5 * HOUR,
      added: 73,
      removed: 20,
      checks: runs({ passed: 10 }),
      review: "approved",
      queue: 2,
      labels: [label("deploy", color.deploy)],
      reviewers: ["orbit-reviewer"],
      body: "A failed deploy says which node it failed on.",
      comments: [
        {
          id: "c1",
          author: "orbit-reviewer",
          review: "approved",
          minutesAgo: 32,
          body: "Every failure names its node.",
        },
      ],
      commits: [{ sha: "6b2d90e4fa", title: "feat(deploy): name the node that failed", minutesAgo: 4 * HOUR }],
      files: [{ path: "crates/ext-tasks/src/deploy/failure.rs", change: "Modified", added: 73, removed: 20 }],
    },
    // The Closed view.
    {
      project: "Orbit",
      repo: "example-org/orbit",
      number: 1928,
      title: "Defer draft persistence when pasting into long threads",
      author: "orbit-agent",
      branch: generatedName(479),
      state: "closed",
      updated: 12,
      created: 3 * HOUR,
      added: 46,
      removed: 12,
      checks: runs({ passed: 6 }),
      labels: [label("performance", color.bug)],
      reviewers: [],
      body: "Keep paste responsive while an open thread has a long message history.",
    },
    {
      project: "Atlas",
      repo: "example-org/atlas",
      number: 211,
      title: "Show household inventory on the map",
      author: "example-dev",
      branch: generatedName(465),
      state: "merged",
      updated: 2 * HOUR,
      created: 4 * HOUR,
      added: 124,
      removed: 37,
      checks: runs({ passed: 7 }),
      review: "approved",
      labels: [label("map", color.sync)],
      reviewers: ["orbit-reviewer"],
      body: "Open the map from inventory and select a location to see the items stored there.",
      comments: [
        {
          id: "c1",
          author: "orbit-reviewer",
          review: "approved",
          minutesAgo: 135,
          body: "Every storage location shows, and pins at one location share a pin.",
        },
      ],
      commits: [
        { sha: "4c7e19b2f8", title: "feat(map): show storage locations", minutesAgo: 230 },
        { sha: "b8d05f3a6e", title: "fix(map): group pins at one location", minutesAgo: 160 },
      ],
      files: [
        { path: "app/map/InventoryMap.tsx", change: "Added", added: 98, removed: 0 },
        { path: "app/inventory/InventoryList.tsx", change: "Modified", added: 26, removed: 37 },
      ],
    },
    {
      project: "Ledger",
      repo: "example-labs/ledger",
      number: 49,
      title: "Bump the crypto library from 2.1.4 to 2.1.5",
      author: "dependency-bot",
      branch: "deps/crypto-2.1.5",
      state: "merged",
      updated: 27 * HOUR,
      created: 2 * DAY,
      added: 6,
      removed: 6,
      checks: runs({ passed: 2 }),
      labels: [label("dependencies", color.dependencies)],
      reviewers: [],
      body: "Bumps the crypto library from 2.1.4 to 2.1.5.",
    },
    {
      project: "Kite",
      repo: "example-studio/kite",
      number: 296,
      title: "Keep labels readable in high contrast",
      author: "dev-one",
      branch: "fix/high-contrast",
      state: "merged",
      updated: 3 * DAY,
      created: 6 * DAY,
      added: 88,
      removed: 31,
      checks: runs({ passed: 10 }),
      review: "approved",
      labels: [label("theme", color.desktop)],
      reviewers: ["dev-two"],
      body: "Labels use the system colours when the page is in high contrast.",
    },
    {
      project: "Orbit",
      repo: "example-org/orbit",
      number: 4840,
      title: "Correct the retry steps in the task guide",
      author: "orbit-agent",
      branch: generatedName(464),
      state: "merged",
      updated: 12_719,
      created: 12_736,
      added: 14,
      removed: 9,
      checks: runs({ passed: 4 }),
      labels: [label("docs", color.docs)],
      reviewers: [],
      body: "The guide describes Retry for a failed task instead of starting it again.",
    },
    {
      project: "Mission Control",
      repo: "example-org/mission-control",
      number: 190,
      title: "Try a dense layout for the instance list",
      author: "dev-three",
      branch: "try/dense-instances",
      state: "closed",
      updated: 12 * DAY,
      created: 19 * DAY,
      added: 1310,
      removed: 420,
      checks: runs({ passed: 1, failed: 1 }),
      conflicts: true,
      labels: [],
      reviewers: [],
      body: "Closed: the shared table replaces it.",
    },
  ] satisfies PullRequestRecord[]
);

export const pullRequestId = (pr: Pick<PullRequestRecord, "repo" | "number">) => `${pr.repo}#${pr.number}`;

/** By `repo#number`, or by the bare number as the old links use it. */
export const findPullRequest = (id: string) =>
  PULL_REQUESTS.find((pr) => pullRequestId(pr) === id || String(pr.number) === id);

/** `just now`, `11m ago`, `3h ago`, `4d ago`, `1mo ago` (the panel's `formatRelativeTime`). */
export function formatAge(minutes: number) {
  if (minutes < 1) return "just now";
  if (minutes < HOUR) return `${Math.floor(minutes)}m ago`;
  if (minutes < DAY) return `${Math.floor(minutes / HOUR)}h ago`;
  if (minutes < 30 * DAY) return `${Math.floor(minutes / DAY)}d ago`;
  return `${Math.floor(minutes / (30 * DAY))}mo ago`;
}

/** How a pull request looks: its state, or that it waits in the merge queue. */
export const lookOf = (pr: Pick<PullRequestRecord, "state" | "queue">): PullRequestState | "queued" =>
  pr.queue ? "queued" : pr.state;
/** `1st`, `2nd`, `3rd`, `4th`. */
export const ordinal = (n: number) =>
  n + (n % 100 > 10 && n % 100 < 14 ? "th" : (["th", "st", "nd", "rd"][n % 10] ?? "th"));

/** Everything people wrote: on the pull request and in its review threads. */
export const commentCount = (pr: Pick<PullRequestRecord, "comments" | "threads">) =>
  (pr.comments?.length ?? 0) + (pr.threads ?? []).reduce((sum, thread) => sum + thread.comments.length, 0);

/** How a project merges unless a person chooses another way. */
export type MergeMethod = "squash" | "merge" | "rebase";
const mergeMethods: Readonly<Record<string, MergeMethod>> = { Ledger: "rebase", Harbor: "merge" };
export const usualMerge = (pr: Pick<PullRequestRecord, "project">): MergeMethod => mergeMethods[pr.project] ?? "squash";

/** The rolled-up result: one failure fails it, an unfinished run keeps it running. */
export function checksSummary(pr: Pick<PullRequestRecord, "checks">) {
  const checks = pr.checks;
  if (!checks?.length) return undefined;
  const counted = checks.filter((check) => check.status !== "Skipped");
  const passed = counted.filter((check) => check.status === "Passed").length;
  const failed = counted.filter((check) => check.status === "Failed").length;
  const result: "passed" | "failed" | "running" =
    failed > 0 ? "failed" : passed < counted.length ? "running" : "passed";
  return { passed, failed, total: counted.length, result };
}

/** The states the State inspector switches between, by the pull request that shows each. */
export const PULL_REQUEST_STATES = {
  running: "example-org/orbit#4890",
  ready: "example-org/orbit#4879",
  failing: "example-studio/relay#318",
  conflicts: "example-org/orbit#4882",
  draft: "example-labs/ledger#54",
  approval: "example-org/atlas#233",
  queued: "example-org/orbit#4887",
  merged: "example-org/atlas#211",
  closed: "example-org/orbit#1928",
  long: "example-research-collective/harbor-search-service#88",
} as const;
