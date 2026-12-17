import type {
  PullRequestCheck,
  PullRequestListEntry,
  PullRequestListState,
  PullRequestSummaryChecksState,
} from "@/types";

/* ------------------------------------------------------------------------------------------------
 * Inbox status badge (`lab-gpui/src/mock/pullRequestBadge.ts`, design lab #318)
 * ---------------------------------------------------------------------------------------------- */

export type PrBadgeIcon =
  | "pull-request"
  | "circle-dashed-dot"
  | "error-circle"
  | "pull-request-draft"
  | "pull-request-closed"
  | "merge";

/** `success` = `--success`, `info` = `--info`, `error` = `--destructive`, `muted` = `--muted-foreground`. */
export type PrBadgeTone = "success" | "info" | "error" | "muted";

export type InboxStatusBadgeKey =
  | "open-passed"
  | "open-running"
  | "open-failed"
  | "draft"
  | "closed"
  | "merged";

export interface InboxStatusBadge {
  key: InboxStatusBadgeKey;
  icon: PrBadgeIcon;
  tone: PrBadgeTone;
  label: string;
  /** Turns once every 8s (`working-turn`), held under `prefers-reduced-motion: reduce`. */
  turns: boolean;
}

/**
 * The combined PR state + checks badge on the inbox row's project mark. Merged is `--info`, as in
 * the lab and native `hover_card.rs` (`tokens.info`):
 * Draft → `pull-request-draft` (muted), Closed → `pull-request-closed` (error),
 * Merged → `merge` (info), open + running checks → `circle-dashed-dot` (info, turning),
 * open + failing checks → `error-circle` (error), every other open PR → `pull-request` (success).
 */
export function resolveInboxStatusBadge(
  entry: Pick<PullRequestListEntry, "state" | "isDraft" | "checksState">,
): InboxStatusBadge {
  if (entry.state === "merged") {
    return { key: "merged", icon: "merge", tone: "info", label: "Merged", turns: false };
  }
  if (entry.state === "closed") {
    return {
      key: "closed",
      icon: "pull-request-closed",
      tone: "error",
      label: "Closed",
      turns: false,
    };
  }
  if (entry.isDraft) {
    return { key: "draft", icon: "pull-request-draft", tone: "muted", label: "Draft", turns: false };
  }
  if (entry.checksState === "pending") {
    return {
      key: "open-running",
      icon: "circle-dashed-dot",
      tone: "info",
      label: "Open · Checks running",
      turns: true,
    };
  }
  if (entry.checksState === "failing") {
    return {
      key: "open-failed",
      icon: "error-circle",
      tone: "error",
      label: "Open · Checks failed",
      turns: false,
    };
  }
  const checks = checksStateLabel(entry.checksState);
  return {
    key: "open-passed",
    icon: "pull-request",
    tone: "success",
    label: checks ? `Open · ${checks}` : "Open",
    turns: false,
  };
}

/** The lab's `pr.checks` wording for a list entry's rolled-up checks state. */
export function checksStateLabel(state: PullRequestSummaryChecksState | null | undefined): string | null {
  switch (state) {
    case "passing":
      return "Checks passed";
    case "failing":
      return "Checks failed";
    case "pending":
      return "Checks running";
    default:
      return null;
  }
}

/* ------------------------------------------------------------------------------------------------
 * Project mark (`prProjectMark`, design lab #318)
 * ---------------------------------------------------------------------------------------------- */

export interface PrProjectMark {
  /** Known workspace project mark (`mark-conn`, …); unset for a monogram tone mark. */
  known?: string;
  monogram: string;
  /** One of {@link MONOGRAM_TONE_COUNT} deterministic monogram tones. */
  tone?: number;
}

const KNOWN_MARKS: Record<string, { known: string; monogram: string }> = {
  conn: { known: "conn", monogram: "CN" },
  orbit: { known: "orbit", monogram: "OR" },
  apps: { known: "apps", monogram: "AS" },
  "conn - dev": { known: "conn-dev", monogram: "CD" },
  "no project": { known: "no-project", monogram: "GL" },
};

export const MONOGRAM_TONE_COUNT = 12;

/**
 * The 16×16 project mark for an inbox row: the thread list's mark for known workspace projects,
 * otherwise a deterministic 2-character monogram (first letter, then the first digit of the first
 * word, the first letter of the last word, or the first word's last letter) in one of 12 tones.
 */
export function prProjectMark(project: string): PrProjectMark {
  const normalized = project.trim().normalize("NFKC");
  const known = KNOWN_MARKS[normalized.toLowerCase()];
  if (known) return { ...known };

  const words = normalized.match(/[\p{L}\p{N}]+/gu) ?? ["PR"];
  const first = words[0]!;
  const second =
    first.slice(1).match(/\d/)?.[0] ?? (words.length > 1 ? words.at(-1)![0]! : first.at(-1)!);
  const tone = Array.from(normalized.toLowerCase()).reduce(
    (n, c) => (n * 31 + c.codePointAt(0)!) % MONOGRAM_TONE_COUNT,
    0,
  );
  return { monogram: (first[0]! + second).toUpperCase(), tone };
}

/** The project name a list entry's mark is drawn for: its Conn project, else the repository leaf. */
export function entryProjectName(entry: Pick<PullRequestListEntry, "projectTitle" | "repository">): string {
  const title = (entry.projectTitle ?? "").trim();
  if (title) return title;
  const leaf = entry.repository.split("/").filter(Boolean).at(-1);
  return leaf ?? "PR";
}

/* ------------------------------------------------------------------------------------------------
 * Inbox filter (`PullRequestsPanel.tsx` filters, design lab #318)
 * ---------------------------------------------------------------------------------------------- */

export const INBOX_FILTERS = [
  "All",
  "Open",
  "In progress",
  "Checks passed",
  "Checks failed",
  "Draft",
  "Merged",
  "Closed",
] as const;
export type InboxFilter = (typeof INBOX_FILTERS)[number];

/** The `pullRequests.list` state a filter loads; the status filters refine open results locally. */
export function serverStateForFilter(filter: InboxFilter): PullRequestListState {
  switch (filter) {
    case "All":
      return "all";
    case "Merged":
      return "merged";
    case "Closed":
      return "closed";
    default:
      return "open";
  }
}

/** The filter that shows a whole `pullRequests.list` state (WebMCP `open_inbox`). */
export function filterForServerState(state: PullRequestListState): InboxFilter {
  switch (state) {
    case "all":
      return "All";
    case "merged":
      return "Merged";
    case "closed":
      return "Closed";
    default:
      return "Open";
  }
}

export function matchesInboxFilter(
  entry: Pick<PullRequestListEntry, "state" | "isDraft" | "checksState">,
  filter: InboxFilter,
): boolean {
  switch (filter) {
    case "All":
      return true;
    case "Open":
      return entry.state === "open";
    case "Merged":
      return entry.state === "merged";
    case "Closed":
      return entry.state === "closed";
    case "Draft":
      return entry.state === "open" && entry.isDraft;
    case "In progress":
      return entry.state === "open" && !entry.isDraft && entry.checksState === "pending";
    case "Checks passed":
      return entry.state === "open" && !entry.isDraft && entry.checksState === "passing";
    case "Checks failed":
      return entry.state === "open" && !entry.isDraft && entry.checksState === "failing";
  }
}

/**
 * The count beside a filter option, or `null` when the loaded state cannot answer it (for example
 * Merged while only open pull requests are loaded).
 */
export function inboxFilterCount(
  entries: ReadonlyArray<Pick<PullRequestListEntry, "state" | "isDraft" | "checksState">>,
  filter: InboxFilter,
  loadedState: PullRequestListState,
): number | null {
  const target = serverStateForFilter(filter);
  if (loadedState !== "all" && target !== loadedState) return null;
  return entries.filter((entry) => matchesInboxFilter(entry, filter)).length;
}

export interface InboxUnavailable {
  icon: "lock" | "terminal" | "unplug";
  title: string;
}

/**
 * The lab's unavailable empty states (GPUI `pull_request/logic.rs` texts) for a provider's
 * `detail`: signed out, CLI missing, or a generic unavailable state.
 */
export function classifyProviderUnavailable(detail: string | null | undefined): InboxUnavailable {
  const text = (detail ?? "").toLowerCase();
  if (/not installed|not found|missing|no such file|command not found/.test(text)) {
    return { icon: "terminal", title: "Source-control CLI missing" };
  }
  if (/sign|log ?in|auth|token|credential/.test(text)) {
    return { icon: "lock", title: "Not signed in" };
  }
  return { icon: "unplug", title: "Pull requests unavailable" };
}

/* ------------------------------------------------------------------------------------------------
 * Checks tab (`CheckRows` + `filteredChecks`, design lab #318)
 * ---------------------------------------------------------------------------------------------- */

export const CHECK_FILTERS = ["All", "Passed", "Running", "Queued", "Failed", "Skipped"] as const;
export type CheckFilter = (typeof CHECK_FILTERS)[number];
export type CheckRunStatus = Exclude<CheckFilter, "All">;

export function checkRunStatus(check: Pick<PullRequestCheck, "status" | "startedAt">): CheckRunStatus {
  switch (check.status) {
    case "success":
      return "Passed";
    case "failure":
    case "action-required":
    case "cancelled":
      return "Failed";
    case "pending":
      return check.startedAt ? "Running" : "Queued";
    default:
      return "Skipped";
  }
}

/** A check's run time (`8s`, `1m 12s`, `1h 4m`); running checks count up to `nowMs`. */
export function checkDuration(
  check: Pick<PullRequestCheck, "startedAt" | "completedAt">,
  nowMs = Date.now(),
): string | null {
  if (!check.startedAt) return null;
  const start = Date.parse(check.startedAt);
  const end = check.completedAt ? Date.parse(check.completedAt) : nowMs;
  if (Number.isNaN(start) || Number.isNaN(end)) return null;
  const total = Math.max(0, Math.round((end - start) / 1000));
  const hours = Math.floor(total / 3600);
  const minutes = Math.floor((total % 3600) / 60);
  const seconds = total % 60;
  if (hours > 0) return `${hours}h ${minutes}m`;
  if (minutes > 0) return `${minutes}m ${seconds}s`;
  return `${seconds}s`;
}

export function filteredChecks<T extends Pick<PullRequestCheck, "status" | "startedAt">>(
  checks: readonly T[],
  filter: CheckFilter,
) {
  const statuses = checks.map((check) => checkRunStatus(check));
  const passed = statuses.filter((status) => status === "Passed").length;
  const options = CHECK_FILTERS.map((label) => ({
    label,
    count: label === "All" ? checks.length : statuses.filter((status) => status === label).length,
  })).filter((option) => option.count > 0);
  const visible = filter === "All" ? [...checks] : checks.filter((_, i) => statuses[i] === filter);
  const summary =
    filter === "All"
      ? `${passed} of ${checks.length} checks passed`
      : `${visible.length} of ${checks.length} checks ${filter.toLowerCase()}`;
  return { visible, options, summary };
}

/* ------------------------------------------------------------------------------------------------
 * Optical alignment
 * ---------------------------------------------------------------------------------------------- */

/**
 * `superhero/16/solid/file-diff.svg` draws its left page edge at `x = 2.5` inside its 16×16
 * viewBox. Insetting a 16px icon by `2.5px` puts its ink on the 20px text rail
 * (`--pr-file-icon-inset` in the lab).
 */
export const FILE_DIFF_VIEWBOX_LEFT_INSET = 2.5;
export const FILE_DIFF_VIEWBOX_SIZE = 16;

export function fileDiffOpticalInsetPx(sizePx: number): number {
  return (FILE_DIFF_VIEWBOX_LEFT_INSET * sizePx) / FILE_DIFF_VIEWBOX_SIZE;
}
