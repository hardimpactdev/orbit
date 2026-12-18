import { describe, expect, test } from "bun:test";
import { readdirSync, readFileSync } from "node:fs";
import { resolve } from "node:path";
import { normalizeHubEntry } from "../src/bridge";
import {
  buildUnifiedDiffFromContents,
  extractFilesFromDiffPage,
  mergeCodeFiles,
  parseUnifiedDiff,
  unquoteGitPath,
} from "../src/lib/diff";
import {
  availableMergeMethods,
  availableReviewVerdicts,
  availableUpdateMethods,
  buildFixFailingChecksPrompt,
  buildFixReviewThreadsPrompt,
  canSubmitReview,
  isSafeExternalUrl,
  isSafeMarkdownImageUrl,
  parsePullRequestUrl,
  resolveThreadPullRequestTarget,
  summarizeChecks,
} from "../src/lib/prLogic";
import { highlightLanguage, highlightLine } from "../src/lib/highlight";
import {
  checkDuration,
  checkRunStatus,
  classifyProviderUnavailable,
  entryProjectName,
  FILE_DIFF_VIEWBOX_LEFT_INSET,
  fileDiffOpticalInsetPx,
  filteredChecks,
  filterForServerState,
  INBOX_FILTERS,
  inboxFilterCount,
  matchesInboxFilter,
  MONOGRAM_TONE_COUNT,
  prProjectMark,
  resolveInboxStatusBadge,
  serverStateForFilter,
} from "../src/lib/prStatus";
import type { PullRequestDetail } from "../src/types";

describe("git diff parsing and host merge", () => {
  test("unquotes octal UTF-8 and escaped git paths", () => {
    expect(unquoteGitPath(String.raw`"caf\303\251.rs"`)).toBe("café.rs");
    expect(unquoteGitPath(String.raw`"a space \"quoted\"\\name\t.txt"`)).toBe(
      'a space "quoted"\\name\t.txt',
    );
    expect(unquoteGitPath("plain/path.ts")).toBe("plain/path.ts");
  });

  test("extracts normal and withheld files preserving host counts", () => {
    const patch = [
      "diff --git a/one.rs b/one.rs",
      "--- a/one.rs",
      "+++ b/one.rs",
      "@@ -1 +1 @@",
      "-old",
      "+new",
      String.raw`diff --git "a/caf\303\251.rs" "b/caf\303\251.rs"`,
      String.raw`--- "a/caf\303\251.rs"`,
      String.raw`+++ "b/caf\303\251.rs"`,
      "",
    ].join("\n");
    const files = extractFilesFromDiffPage({
      patch,
      omittedFileStats: [{ path: "café.rs", additions: 2, deletions: 2 }],
      truncated: true,
      nextCursor: null,
    });
    expect(files).toHaveLength(2);
    expect(files[0].path).toBe("one.rs");
    expect(files[0].patch?.hunks).toHaveLength(1);
    expect(files[1].path).toBe("café.rs");
    expect(files[1].additions).toBe(2);
    expect(files[1].deletions).toBe(2);
    expect(files[1].patch).toBeNull();
  });

  test("merges viewed files, host diff files, and review thread paths without duplicates", () => {
    const parsed = extractFilesFromDiffPage({
      patch:
        "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -1 +1 @@\n-a\n+b\n",
      truncated: false,
      nextCursor: null,
    });
    const merged = mergeCodeFiles(
      [{ path: "src/a.ts", state: "viewed" }],
      parsed,
      ["src/a.ts", "src/commented.ts"],
    );
    expect(merged.files.map((f) => f.path)).toEqual(["src/a.ts", "src/commented.ts"]);
    expect(merged.viewedMap["src/a.ts"]).toBe("viewed");
    expect(merged.files[0].patch?.additions).toBe(1);
    expect(merged.files[1].patch).toBeNull();
  });

  test("builds exact and approximate diffs from file contents", () => {
    const exact = buildUnifiedDiffFromContents(
      "a.txt",
      "a.txt",
      "one\ntwo\nthree\n",
      "one\nTWO\nthree\n",
    );
    expect(exact.approximate).toBe(false);
    expect(exact.additions).toBe(1);
    expect(exact.deletions).toBe(1);

    const middle = "unchanged\n".repeat(1200);
    const approx = buildUnifiedDiffFromContents(
      "big.txt",
      "big.txt",
      `old first\n${middle}old last\n`,
      `new first\n${middle}new last\n`,
    );
    expect(approx.approximate).toBe(true);
    expect(approx.hunks).toHaveLength(1);
    expect(parseUnifiedDiff("").length).toBe(0);
  });
});

describe("pull request URL, target resolution, permissions, and safety", () => {
  test("parses GitHub, GitLab, Bitbucket, Forgejo, and Azure DevOps URLs strictly", () => {
    expect(parsePullRequestUrl("https://github.com/nckrtl/conn/pull/709")).toEqual({
      host: "github.com",
      repository: "nckrtl/conn",
      number: 709,
    });
    expect(parsePullRequestUrl("https://gitlab.com/org/team/repo/-/merge_requests/42")).toEqual({
      host: "gitlab.com",
      repository: "org/team/repo",
      number: 42,
    });
    expect(parsePullRequestUrl("https://bitbucket.org/ws/repo/pull-requests/15")).toEqual({
      host: "bitbucket.org",
      repository: "ws/repo",
      number: 15,
    });
    expect(parsePullRequestUrl("https://codeberg.org/org/repo/pr/88")).toEqual({
      host: "codeberg.org",
      repository: "org/repo",
      number: 88,
    });
    expect(parsePullRequestUrl("https://dev.azure.com/org/proj/_git/repo/pullrequest/9")).toEqual({
      host: "dev.azure.com",
      repository: "org/proj/_git/repo",
      number: 9,
    });
    // Must reject trailing non-digits and non-http(s) schemes.
    expect(parsePullRequestUrl("https://github.com/nckrtl/conn/pull/123foo")).toBeNull();
    expect(parsePullRequestUrl("javascript:alert(1)")).toBeNull();
  });

  test("filters stack-dismissed tombstones, prefers newest open PR, and parses legacy host from url", () => {
    const resolved = resolveThreadPullRequestTarget({
      id: "t1",
      projectId: "proj-1",
      pullRequests: [
        {
          host: "github.com",
          repository: "nckrtl/conn",
          number: 701,
          url: "https://github.com/nckrtl/conn/pull/701",
          source: "stack-dismissed",
          linkedAt: "2026-12-09T12:00:00Z",
          snapshot: { state: "open" },
        },
        {
          host: "github.com",
          repository: "nckrtl/conn",
          number: 702,
          url: "https://github.com/nckrtl/conn/pull/702",
          source: "manual",
          linkedAt: "2026-12-09T11:00:00Z",
          snapshot: { state: "merged" },
        },
        {
          host: "github.com",
          repository: "nckrtl/conn",
          number: 703,
          url: "https://github.com/nckrtl/conn/pull/703",
          source: "manual",
          linkedAt: "2026-12-09T09:00:00Z",
          snapshot: { state: "open" },
        },
        {
          host: "github.com",
          repository: "nckrtl/conn",
          number: 709,
          url: "https://github.com/nckrtl/conn/pull/709",
          source: "agent",
          linkedAt: "2026-12-09T10:00:00Z",
          snapshot: { state: "open" },
        },
      ],
    });
    expect(resolved?.reference.number).toBe(709);

    const legacy = resolveThreadPullRequestTarget({
      id: "t2",
      projectId: "proj-2",
      linkedPullRequest: {
        repository: "org/sub/repo",
        number: 55,
        url: "https://gitlab.com/org/sub/repo/-/merge_requests/55",
      },
    });
    expect(legacy).toEqual({
      reference: {
        projectId: "proj-2",
        host: "gitlab.com",
        repository: "org/sub/repo",
        number: 55,
      },
      url: "https://gitlab.com/org/sub/repo/-/merge_requests/55",
    });
  });

  test("honors empty viewerPermissions.verdicts, mergeCapabilities, updateMethods, and Forgejo/Gitea reviews", () => {
    const detail = {
      capabilities: {
        actions: ["merge", "update-branch"],
        mergeMethods: ["merge", "squash", "rebase"],
        updateMethods: ["merge", "rebase"],
        review: {
          inlineComment: true,
          reply: true,
          resolve: true,
          verdicts: ["approve", "comment", "request-changes"],
        },
      },
      viewerPermissions: {
        actions: ["merge", "update-branch"],
        verdicts: [],
        updateMethods: ["merge"],
      },
      mergeCapabilities: {
        merge: false,
        squash: false,
        rebase: false,
      },
    } as unknown as PullRequestDetail;

    expect(availableReviewVerdicts(detail)).toEqual([]);
    expect(availableMergeMethods(detail)).toEqual([]);
    expect(availableUpdateMethods(detail)).toEqual(["merge"]);

    expect(canSubmitReview("approve", "", "github")).toBe(true);
    expect(canSubmitReview("request-changes", "", "github")).toBe(false);
    expect(canSubmitReview("request-changes", "", "forgejo")).toBe(false);
    expect(canSubmitReview("request-changes", "", "gitea")).toBe(false);
    expect(canSubmitReview("request-changes", "Please fix null check", "forgejo")).toBe(true);
  });

  test("validates external links and blocks loopback/non-http markdown images", () => {
    expect(isSafeExternalUrl("HTTPS://Example.com/pr/1")).toBe("HTTPS://Example.com/pr/1");
    expect(isSafeExternalUrl("https://")).toBeNull();
    expect(isSafeExternalUrl("https://example.com/\nfoo")).toBeNull();
    expect(isSafeExternalUrl("javascript:alert(1)")).toBeNull();

    expect(isSafeMarkdownImageUrl("https://cdn.example.com/img.png")).toBe(
      "https://cdn.example.com/img.png",
    );
    expect(isSafeMarkdownImageUrl("http://127.0.0.1:4321/secret")).toBeNull();
    expect(isSafeMarkdownImageUrl("http://localhost:8080/x.png")).toBeNull();
    expect(isSafeMarkdownImageUrl("http://[::1]:3000/x.png")).toBeNull();
    expect(isSafeMarkdownImageUrl("http://[::]:3000/x.png")).toBeNull();
    expect(isSafeMarkdownImageUrl("http://[::ffff:127.0.0.1]/x.png")).toBeNull();
    expect(isSafeMarkdownImageUrl("http://[::ffff:0.0.0.0]/x.png")).toBeNull();
    expect(isSafeMarkdownImageUrl("data:image/png;base64,abc")).toBeNull();
  });

  test("summarizes checks and builds fix prompts", () => {
    const summary = summarizeChecks([
      { name: "clippy", status: "success", required: true },
      { name: "tests", status: "failure", required: true, description: "2 failed" },
      { name: "deploy", status: "pending" },
      { name: "lint", status: "skipped" },
    ]);
    expect(summary).toEqual({
      total: 4,
      passing: 1,
      failing: 1,
      pending: 1,
      neutral: 1,
      requiredFailing: 1,
    });

    const sampleDetail = {
      repository: "nckrtl/conn",
      number: 709,
      headBranch: "feat/webmcp",
    } as PullRequestDetail;
    expect(
      buildFixFailingChecksPrompt(sampleDetail, [
        { name: "tests", status: "failure", description: "2 failed" },
      ]),
    ).toContain("tests: 2 failed");
    expect(
      buildFixReviewThreadsPrompt(sampleDetail, [
        {
          id: "th-1",
          path: "src/app.ts",
          line: 42,
          side: "right",
          isResolved: false,
          isOutdated: false,
          comments: [
            {
              id: "c1",
              author: { login: "nick" },
              body: "Handle empty state here",
              createdAt: "2026-01-01T00:00:00Z",
            },
          ],
        },
      ]),
    ).toContain("src/app.ts:42 (@nick): Handle empty state here");
  });
});

describe("inbox status badges and project marks (design lab #318)", () => {
  const badge = (state: "open" | "closed" | "merged", isDraft: boolean, checksState: unknown) =>
    resolveInboxStatusBadge({
      state,
      isDraft,
      checksState: checksState as "passing" | "failing" | "pending" | null | undefined,
    });

  test("maps all 6 PR states plus the open fallback to lab icons and tones", () => {
    expect(badge("open", false, "passing")).toEqual({
      key: "open-passed",
      icon: "pull-request",
      tone: "success",
      label: "Open · Checks passed",
      turns: false,
    });
    expect(badge("open", false, null)).toMatchObject({ key: "open-passed", label: "Open" });
    expect(badge("open", false, undefined)).toMatchObject({ key: "open-passed", label: "Open" });
    expect(badge("open", false, "pending")).toEqual({
      key: "open-running",
      icon: "circle-dashed-dot",
      tone: "info",
      label: "Open · Checks running",
      turns: true,
    });
    expect(badge("open", false, "failing")).toEqual({
      key: "open-failed",
      icon: "error-circle",
      tone: "error",
      label: "Open · Checks failed",
      turns: false,
    });
    expect(badge("open", true, "failing")).toMatchObject({
      key: "draft",
      icon: "pull-request-draft",
      tone: "muted",
      turns: false,
    });
    expect(badge("closed", false, "passing")).toMatchObject({
      key: "closed",
      icon: "pull-request-closed",
      tone: "error",
    });
    expect(badge("merged", false, "pending")).toMatchObject({
      key: "merged",
      icon: "merge",
      tone: "info",
      turns: false,
    });
  });

  test("resolves known workspace marks and deterministic monogram tones like the lab", () => {
    expect(prProjectMark("Conn")).toEqual({ known: "conn", monogram: "CN" });
    expect(prProjectMark(" orbit ")).toEqual({ known: "orbit", monogram: "OR" });
    expect(prProjectMark("Conn - Dev")).toEqual({ known: "conn-dev", monogram: "CD" });
    expect(prProjectMark("No project")).toEqual({ known: "no-project", monogram: "GL" });
    expect(prProjectMark("Hauzer")).toEqual({ monogram: "HR", tone: 7 });
    expect(prProjectMark("t3code")).toMatchObject({ monogram: "T3" });
    expect(prProjectMark("hero-router")).toMatchObject({ monogram: "HR" });
    expect(prProjectMark("Hauzer")).toEqual(prProjectMark("Hauzer"));
    for (const name of ["Hauzer", "t3code", "hero-router", "Café", "x"]) {
      const tone = prProjectMark(name).tone ?? -1;
      expect(tone).toBeGreaterThanOrEqual(0);
      expect(tone).toBeLessThan(MONOGRAM_TONE_COUNT);
    }
    expect(entryProjectName({ projectTitle: "Hauzer", repository: "nckrtl/hauzer" })).toBe("Hauzer");
    expect(entryProjectName({ projectTitle: " ", repository: "hardimpactdev/orbit" })).toBe("orbit");
  });
});

describe("inbox filter and unavailable states", () => {
  const entries = [
    { state: "open", isDraft: false, checksState: "passing" },
    { state: "open", isDraft: false, checksState: "pending" },
    { state: "open", isDraft: false, checksState: "failing" },
    { state: "open", isDraft: true, checksState: "passing" },
    { state: "merged", isDraft: false, checksState: "passing" },
    { state: "closed", isDraft: false, checksState: null },
  ] as const;

  test("loads one server state per filter and refines open results locally", () => {
    expect([...INBOX_FILTERS]).toEqual([
      "All",
      "Open",
      "In progress",
      "Checks passed",
      "Checks failed",
      "Draft",
      "Merged",
      "Closed",
    ]);
    expect(INBOX_FILTERS.map(serverStateForFilter)).toEqual([
      "all",
      "open",
      "open",
      "open",
      "open",
      "open",
      "merged",
      "closed",
    ]);
    for (const state of ["all", "open", "merged", "closed"] as const) {
      expect(serverStateForFilter(filterForServerState(state))).toBe(state);
    }
    const counts = INBOX_FILTERS.map((f) => entries.filter((e) => matchesInboxFilter(e, f)).length);
    expect(counts).toEqual([6, 4, 1, 1, 1, 1, 1, 1]);
    expect(inboxFilterCount(entries, "Checks failed", "all")).toBe(1);
    expect(inboxFilterCount(entries, "Draft", "open")).toBe(1);
    expect(inboxFilterCount(entries, "Merged", "open")).toBeNull();
    expect(inboxFilterCount(entries, "All", "open")).toBeNull();
  });

  test("classifies provider details into the lab's unavailable empty states", () => {
    expect(classifyProviderUnavailable("The source-control CLI is not installed")).toEqual({
      icon: "terminal",
      title: "Source-control CLI missing",
    });
    expect(classifyProviderUnavailable("gh: command not found").icon).toBe("terminal");
    expect(classifyProviderUnavailable("Sign in to GitHub to view pull requests").icon).toBe("lock");
    expect(classifyProviderUnavailable("token expired").title).toBe("Not signed in");
    expect(classifyProviderUnavailable(null)).toEqual({
      icon: "unplug",
      title: "Pull requests unavailable",
    });
  });
});

describe("checks tab filter, status and durations", () => {
  const at = (s: number) => new Date(Date.UTC(2026, 0, 1, 0, 0, s)).toISOString();
  const checks = [
    { status: "success", startedAt: at(0), completedAt: at(8) },
    { status: "success", startedAt: at(0), completedAt: at(72) },
    { status: "failure", startedAt: at(0), completedAt: at(3840) },
    { status: "pending", startedAt: at(0), completedAt: null },
    { status: "pending", startedAt: null, completedAt: null },
    { status: "skipped", startedAt: null, completedAt: null },
  ] as const;

  test("maps host check status to the lab's filter groups", () => {
    expect(checks.map((c) => checkRunStatus(c))).toEqual([
      "Passed",
      "Passed",
      "Failed",
      "Running",
      "Queued",
      "Skipped",
    ]);
    expect(checkRunStatus({ status: "cancelled", startedAt: null })).toBe("Failed");
  });

  test("formats durations as 8s, 1m 12s and 1h 4m, counting running checks up to now", () => {
    expect(checkDuration(checks[0])).toBe("8s");
    expect(checkDuration(checks[1])).toBe("1m 12s");
    expect(checkDuration(checks[2])).toBe("1h 4m");
    expect(checkDuration(checks[3], Date.parse(at(30)))).toBe("30s");
    expect(checkDuration(checks[4])).toBeNull();
  });

  test("lists only filter options with matches and summarizes the visible checks", () => {
    const all = filteredChecks(checks, "All");
    expect(all.options).toEqual([
      { label: "All", count: 6 },
      { label: "Passed", count: 2 },
      { label: "Running", count: 1 },
      { label: "Queued", count: 1 },
      { label: "Failed", count: 1 },
      { label: "Skipped", count: 1 },
    ]);
    expect(all.summary).toBe("2 of 6 checks passed");
    const failed = filteredChecks(checks, "Failed");
    expect(failed.visible).toEqual([checks[2]]);
    expect(failed.summary).toBe("1 of 6 checks failed");
    const passingOnly = filteredChecks([checks[0], checks[1]], "All");
    expect(passingOnly.options.map((o) => o.label)).toEqual(["All", "Passed"]);
  });
});

describe("code tab highlighting", () => {
  test("detects code files and colors keywords, strings and titles only", () => {
    expect(highlightLanguage("app/Models/RecurringExpense.php")).toBe("php");
    expect(highlightLanguage("resources/js/expenses/Documents.vue")).toBe("vue");
    expect(highlightLanguage("README.md")).toBeNull();
    expect(highlightLine("    public function priceAt(CarbonImmutable $date): int", "php")).toEqual([
      { text: "    ", kind: null },
      { text: "public", kind: "keyword" },
      { text: " ", kind: null },
      { text: "function", kind: "keyword" },
      { text: " ", kind: null },
      { text: "priceAt", kind: "title" },
      { text: "(CarbonImmutable $date): ", kind: null },
      { text: "int", kind: "title" },
    ]);
    // Like highlight.js: parameter types and members after `::` stay plain; return types do not.
    expect(highlightLine("return $this->hasMany(ExpensePriceChange::class);", "php")).toEqual([
      { text: "return", kind: "keyword" },
      { text: " $this->", kind: null },
      { text: "hasMany", kind: "title" },
      { text: "(", kind: null },
      { text: "ExpensePriceChange", kind: "title" },
      { text: "::class);", kind: null },
    ]);
    expect(
      highlightLine("fn f(v: Vec<Item>) -> Option<Item> {", "rs").filter((t) => t.kind === "title"),
    ).toEqual([
      { text: "f", kind: "title" },
      { text: "Option", kind: "title" },
      { text: "Item", kind: "title" },
    ]);
    expect(highlightLine("const a = 'x'; // const note", "ts")).toEqual([
      { text: "const", kind: "keyword" },
      { text: " a = ", kind: null },
      { text: "'x'", kind: "string" },
      { text: "; // const note", kind: null },
    ]);
    expect(highlightLine("#[derive(Debug)]", "rs").some((t) => t.text === "derive" && t.kind === "title")).toBe(true);
    expect(highlightLine("let x = 1", null)).toEqual([{ text: "let x = 1", kind: null }]);
  });
});

describe("optical inset, reduced motion, theme tokens and superhero icons", () => {
  const panelRoot = resolve(import.meta.dir, "..");
  const css = readFileSync(resolve(panelRoot, "src/index.css"), "utf8");
  const reducedMotionBlocks = [...css.matchAll(/@media\s*\(prefers-reduced-motion:\s*reduce\)\s*\{([\s\S]*?)\n\}/g)]
    .map((m) => m[1])
    .join("\n");

  test("scales the file-diff optical left inset and keeps the lab's 2.5px CSS inset", () => {
    expect(FILE_DIFF_VIEWBOX_LEFT_INSET).toBe(2.5);
    expect(fileDiffOpticalInsetPx(16)).toBe(2.5);
    expect(fileDiffOpticalInsetPx(14)).toBe(2.1875);
    expect(css).toContain("--pr-file-icon-inset: 2.5px;");
  });

  test("keeps the badge cutout opaque and the row hover concentric", () => {
    expect(css).toMatch(
      /linear-gradient\(var\(--pr-row-bg\), var\(--pr-row-bg\)\) border-box,\s*var\(--pr-bg\) border-box/,
    );
    expect(css).toContain("border-radius: calc(var(--pr-shell-radius) - 8px);");
  });

  test("stops every animation under prefers-reduced-motion", () => {
    const animated = [...css.matchAll(/([^{}]+)\{[^{}]*\banimation:\s*(?!none)[^;]+;/g)].map((m) =>
      m[1]!.trim(),
    );
    expect(animated.length).toBeGreaterThan(0);
    for (const selector of animated) {
      expect(reducedMotionBlocks).toContain(selector);
    }
    expect(reducedMotionBlocks).toMatch(/\.pr-list-badge\[data-turns="true"\] \.icon svg \{\s*animation: none;/);
  });

  test("reads colors from host theme variables, with light overrides", () => {
    for (const token of ["--background", "--foreground", "--muted-foreground", "--popover", "--ring"]) {
      expect(css).toContain(`var(${token})`);
    }
    expect(css).toContain(":root[data-appearance=\"light\"] {");
  });

  test("copies superhero 16/solid icons verbatim and only uses bundled glyph names", () => {
    const assetsDir = resolve(panelRoot, "src/assets/superhero");
    const sourceDir = resolve(panelRoot, "../../crates/conn-assets/assets/icons/superhero/16/solid");
    const local = readdirSync(assetsDir).filter((f) => f.endsWith(".svg"));
    expect(local.length).toBeGreaterThan(40);
    for (const file of local) {
      expect(readFileSync(resolve(assetsDir, file), "utf8")).toBe(
        readFileSync(resolve(sourceDir, file), "utf8"),
      );
    }

    const iconsTs = readFileSync(resolve(panelRoot, "src/lib/icons.ts"), "utf8");
    const registered = new Set(
      [...iconsTs.matchAll(/@\/assets\/superhero\/([\w-]+)\.svg\?raw/g)].map((m) => m[1]!),
    );
    expect([...registered].sort()).toEqual(local.map((f) => f.replace(/\.svg$/, "")).sort());

    const sources = ["src/App.tsx", ...readdirSync(resolve(panelRoot, "src/components")).map((f) => `src/components/${f}`)];
    for (const rel of sources) {
      const text = readFileSync(resolve(panelRoot, rel), "utf8");
      expect(text).not.toContain("lucide-react");
      for (const m of text.matchAll(/\b(?:name|icon)="([a-z][\w-]*)"/g)) {
        expect(registered.has(m[1]!)).toBe(true);
      }
    }
  });
});

describe("Orbit Hub pull requests contract", () => {
  const panelRoot = resolve(import.meta.dir, "..");

  test("normalizes Hub entries with defaults for provider and mergeability", () => {
    const normalized = normalizeHubEntry({
      host: "github.com",
      projectId: "78",
      projectSlug: "orbit",
      projectTitle: "Orbit",
      projectCode: "OR",
      repository: "hardimpactdev/orbit",
      number: 388,
      title: "Hub PR",
      url: "https://github.com/hardimpactdev/orbit/pull/388",
      headBranch: "feat/hub",
      baseBranch: "main",
      state: "open",
      isDraft: false,
      additions: 10,
      deletions: 2,
      createdAt: "2026-12-17T10:00:00Z",
      updatedAt: "2026-12-17T12:00:00Z",
      viewerReviewRequested: false,
      labels: [],
      mergeability: null,
    });
    expect(normalized.provider).toBe("github");
    expect(normalized.mergeability).toBe("unknown");
    expect(normalized.projectSlug).toBe("orbit");
  });

  test("defaults the unified Pull requests panel to the inbox overview", () => {
    const appTsx = readFileSync(resolve(panelRoot, "src/App.tsx"), "utf8");
    expect(appTsx).toContain('useState<PanelViewMode>("inbox")');
    expect(appTsx).toContain('ev.event === "orbit.pull_requests.invalidation"');
    const manifest = JSON.parse(readFileSync(resolve(panelRoot, "conn-panel.json"), "utf8")) as {
      name: string;
    };
    expect(manifest.name).toBe("Pull requests");
  });
});
