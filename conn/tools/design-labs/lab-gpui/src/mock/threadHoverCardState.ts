// Pure state machine, geometry, truncation, and view-model helpers for the sidebar
// thread hover flyout. Mirrors GPUI `sidebar/hover_card_state.rs`, `sidebar/hover_card.rs`,
// `sidebar/thread_list.rs::middle_truncate`, `conn-state/src/sidebar_rows.rs::issue_badge`,
// and `app/linked.rs::machine_icon_path`.

/** `TooltipProvider delay={150}` (`OPEN_DELAY`). */
export const OPEN_DELAY_MS = 150;
/** `TooltipProvider closeDelay={0}`: closes immediately on leave. */
export const CLOSE_DELAY_MS = 0;
/** `TooltipProvider timeout={400}`: entering a row within this window after leave opens at once. */
export const INSTANT_WINDOW_MS = 400;

/** `sideOffset={4}` (`SIDE_OFFSET_PX`). */
export const SIDE_OFFSET_PX = 4;
/** Tooltip positioner `collisionPadding` (`COLLISION_PADDING_PX`). */
export const COLLISION_PADDING_PX = 5;
/** `max-w-80` (`CARD_MAX_WIDTH_PX`). */
export const CARD_MAX_WIDTH_PX = 320;
/** `rounded-lg` in GPUI `sidebar/hover_card.rs` (`CARD_RADIUS_PX`); lab defaults to `14px` to match `ThreadDetails`. */
export const CARD_RADIUS_PX = 8;
/** Characters of branch that fit one row at `max-w-80` (`BRANCH_CHAR_BUDGET`). */
export const BRANCH_CHAR_BUDGET = 38;

export const HOVER_CARD_RADII = ["8px", "12px", "14px", "16px"] as const;
export type HoverCardRadius = (typeof HOVER_CARD_RADII)[number];

/** Viewport-space bounds of the anchored sidebar row and viewport dimensions. */
export interface RowRect {
  x: number;
  y: number;
  width: number;
  height: number;
  viewportHeight: number;
  viewportWidth?: number | undefined;
}

/** Result of reporting a pointer enter on a sidebar row (`Entered`). */
export type Entered =
  | { readonly kind: "shown" }
  | { readonly kind: "wait"; readonly generation: number }
  | { readonly kind: "unchanged" };

/**
 * Tracks which sidebar row's hover card is open or waiting to open, plus the
 * generation token used to discard stale open-delay timers and the `closedAt`
 * timestamp used for the `400ms` instant re-open window.
 */
export class ThreadHoverState {
  private _openFor: string | null = null;
  private _pendingFor: string | null = null;
  private _generation = 0;
  private _closedAt: number | null = null;
  private _rowRect: RowRect | null = null;
  private _suppressed = false;

  get openFor(): string | null {
    return this._openFor;
  }

  get pendingFor(): string | null {
    return this._pendingFor;
  }

  get generation(): number {
    return this._generation;
  }

  get closedAt(): number | null {
    return this._closedAt;
  }

  get rowRect(): RowRect | null {
    return this._rowRect;
  }

  get suppressed(): boolean {
    return this._suppressed;
  }

  setRowRect(rect: RowRect | null): void {
    this._rowRect = rect;
  }

  /**
   * Enables or disables suppression (open menu/popover/dialog/settings, rename,
   * resize drag / pointer capture). Enabling suppression immediately dismisses
   * any visible or pending hover card and returns whether the visible card changed.
   */
  setSuppressed(next: boolean): boolean {
    this._suppressed = next;
    if (next) {
      return this.dismiss();
    }
    return false;
  }

  /** The pointer entered `threadId`'s row. */
  enter(threadId: string, nowMs: number): Entered {
    if (this._suppressed) {
      return { kind: "unchanged" };
    }
    if (this._openFor === threadId) {
      return { kind: "unchanged" };
    }
    this._generation += 1;
    this._pendingFor = null;
    const recentlyClosed =
      this._closedAt !== null && Math.max(0, nowMs - this._closedAt) <= INSTANT_WINDOW_MS;
    if (recentlyClosed || this._openFor !== null) {
      this._openFor = threadId;
      this._closedAt = null;
      this._rowRect = null;
      return { kind: "shown" };
    }
    this._pendingFor = threadId;
    return { kind: "wait", generation: this._generation };
  }

  /** The pointer left `threadId`'s row. Returns whether the visible card changed. */
  leave(threadId: string, nowMs: number): boolean {
    if (this._pendingFor === threadId) {
      this._pendingFor = null;
      this._generation += 1;
    }
    if (this._openFor === threadId) {
      this._openFor = null;
      this._rowRect = null;
      this._closedAt = nowMs;
      this._generation += 1;
      return true;
    }
    return false;
  }

  /** The open delay for `generation` ran out. Returns whether the card opened. */
  elapse(generation: number): boolean {
    if (this._suppressed || this._generation !== generation || this._pendingFor === null) {
      return false;
    }
    this._openFor = this._pendingFor;
    this._pendingFor = null;
    this._rowRect = null;
    return true;
  }

  /**
   * Closes the card and cancels a pending open (row press, scroll, menu, escape,
   * blur, navigation). Unlike `leave`, this clears the instant re-open window.
   * Returns whether the visible card changed.
   */
  dismiss(): boolean {
    this._pendingFor = null;
    this._generation += 1;
    this._closedAt = null;
    this._rowRect = null;
    const wasOpen = this._openFor !== null;
    this._openFor = null;
    return wasOpen;
  }
}

export type EnvironmentMachineKind =
  | "cloud"
  | "desktop"
  | "laptop"
  | "mac-mini"
  | "mac-studio"
  | "server";

export interface HoverIssue {
  key: string;
  title: string;
}

export interface IssueBadge {
  text: string;
  label: string;
}

export type HoverErrorKind = "usage_limit" | "failed";

export type PullRequestStateKind = "open" | "draft" | "closed" | "merged";

export interface ThreadPullRequestInput {
  number: number;
  title?: string | undefined;
  repository?: string | undefined;
  state?: PullRequestStateKind | undefined;
  isDraft?: boolean | undefined;
  /** ISO-8601 timestamp or epoch ms; newer sorts first. */
  updatedAt?: string | number | undefined;
  linkedAt?: string | number | undefined;
  /** Mirrors GPUI `ThreadPullRequestLinkSource::StackDismissed`. */
  source?: string | undefined;
  dismissed?: boolean | undefined;
}

export interface HoverPullRequest {
  number: number;
  title: string;
  state: PullRequestStateKind | null;
}

export interface HoverCardThreadInput {
  id: string;
  title: string;
  project: string;
  branch?: string | undefined;
  provider?: string | undefined;
  model?: string | undefined;
  environment?: string | undefined;
  environmentIcon?: EnvironmentMachineKind | undefined;
  issues?: readonly HoverIssue[] | undefined;
  subagents?: readonly unknown[] | undefined;
  subagentCount?: number | undefined;
  handedOffFrom?: readonly string[] | undefined;
  error?: HoverErrorKind | undefined;
  prs?: readonly ThreadPullRequestInput[] | undefined;
}

/** What the hover card displays for a thread, in GPUI's row order. */
export interface HoverCardModel {
  title: string;
  project: string;
  environment: string | null;
  environmentIcon: string;
  branch: string | null;
  issues: IssueBadge | null;
  providerId: string;
  provider: string;
  model: string;
  subagents: number | null;
  handedOffFrom: string | null;
  error: HoverErrorKind | null;
  pullRequests: HoverPullRequest[];
}

export function hoverErrorLabel(error: HoverErrorKind): string {
  return error === "usage_limit" ? "Usage limit reached" : "Error occurred";
}

export function providerLabel(providerId: string | undefined): string {
  switch (providerId) {
    case "claude":
    case "claudeAgent":
      return "Claude";
    case "openai":
    case "codex":
      return "Codex";
    case "antigravity":
      return "Antigravity";
    case "grok":
      return "Grok";
    default: {
      const trimmed = providerId?.trim();
      return trimmed ? trimmed : "Claude";
    }
  }
}

export function providerIconName(providerId: string | undefined): string {
  switch (providerId) {
    case "claude":
    case "claudeAgent":
      return "claude";
    case "openai":
    case "codex":
      return "openai";
    case "antigravity":
      return "antigravity";
    case "grok":
      return "grok";
    default:
      return "agent";
  }
}

export function defaultModelForProvider(providerId: string | undefined): string {
  switch (providerId) {
    case "openai":
    case "codex":
      return "GPT-6.2 Astra";
    case "antigravity":
      return "Gemini 3.6 Flash";
    case "grok":
      return "Grok 4.7";
    case "claude":
    case "claudeAgent":
    default:
      return "Opus 5.5";
  }
}

export function environmentIconName(kind: EnvironmentMachineKind | undefined): string {
  switch (kind) {
    case "cloud":
      return "cloud";
    case "desktop":
      return "desktop";
    case "laptop":
      return "laptop";
    case "mac-mini":
      return "computer-mini";
    case "mac-studio":
      return "computer-studio";
    default:
      return "server";
  }
}

function nonEmpty(value: string | undefined): string | null {
  const trimmed = value?.trim();
  return trimmed ? trimmed : null;
}

/** `MiddleTruncate`: keeps the branch prefix and suffix (`feat/…-fix`). */
export function middleTruncate(value: string, maxChars: number): string {
  const chars = Array.from(value);
  const count = chars.length;
  if (count <= maxChars || maxChars < 5) {
    return value;
  }
  const keep = maxChars - 1;
  const head = Math.ceil(keep / 2);
  const tail = keep - head;
  return `${chars.slice(0, head).join("")}\u2026${chars.slice(count - tail).join("")}`;
}

/** Mirrors `conn-state/src/sidebar_rows.rs::issue_badge`. */
export function issueBadge(issues: readonly HoverIssue[] | undefined): IssueBadge | null {
  if (!issues || issues.length === 0) {
    return null;
  }
  if (issues.length === 1) {
    const first = issues[0]!;
    return {
      text: first.key,
      label: `Issue ${first.key}: ${first.title}`,
    };
  }
  return {
    text: String(issues.length),
    label: `${issues.length} linked issues`,
  };
}

function isDismissedPr(link: ThreadPullRequestInput): boolean {
  if (link.dismissed === true) return true;
  return link.source === "StackDismissed" || link.source === "stackDismissed";
}

function normalizePrStamp(link: ThreadPullRequestInput): string | number {
  const raw = link.updatedAt ?? link.linkedAt;
  return raw === undefined ? "" : raw;
}

function comparePrStampsDesc(a: ThreadPullRequestInput, b: ThreadPullRequestInput): number {
  const sa = normalizePrStamp(a);
  const sb = normalizePrStamp(b);
  if (typeof sa === "number" && typeof sb === "number") {
    return sb - sa;
  }
  const strA = typeof sa === "number" ? new Date(sa).toISOString() : sa;
  const strB = typeof sb === "number" ? new Date(sb).toISOString() : sb;
  if (strB > strA) return 1;
  if (strB < strA) return -1;
  return 0;
}

function normalizePrState(link: ThreadPullRequestInput): PullRequestStateKind | null {
  if (link.state === "draft") return "draft";
  if (link.state === "open" && link.isDraft) return "draft";
  return link.state ?? null;
}

/** Excludes dismissed links and sorts newest update first (`hover_card_state.rs:242-269`). */
export function visiblePullRequests(
  links: readonly ThreadPullRequestInput[] | undefined,
): HoverPullRequest[] {
  if (!links || links.length === 0) return [];
  return links
    .filter((link) => !isDismissedPr(link))
    .slice()
    .sort(comparePrStampsDesc)
    .map((link) => ({
      number: link.number,
      title: link.title ?? link.repository ?? "",
      state: normalizePrState(link),
    }));
}

function sameProvider(a: string, b: string): boolean {
  return providerLabel(a) === providerLabel(b);
}

/** Builds the rows to display; `null` fields hide their row. */
export function hoverCardModel(thread: HoverCardThreadInput): HoverCardModel {
  const providerId = thread.provider ?? "claude";
  const provider = providerLabel(providerId);
  const previous = (thread.handedOffFrom ?? [])
    .filter((id) => !sameProvider(id, providerId))
    .map((id) => providerLabel(id));
  const rawSubagentCount = thread.subagentCount ?? thread.subagents?.length ?? 0;
  const model =
    thread.model !== undefined ? thread.model.trim() : defaultModelForProvider(providerId);

  return {
    title: thread.title,
    project: nonEmpty(thread.project) ?? "No project",
    environment: nonEmpty(thread.environment),
    environmentIcon: environmentIconName(thread.environmentIcon),
    branch: nonEmpty(thread.branch),
    issues: issueBadge(thread.issues),
    providerId,
    provider,
    model,
    subagents: rawSubagentCount > 0 ? rawSubagentCount : null,
    handedOffFrom: previous.length > 0 ? previous.join(", ") : null,
    error: thread.error ?? null,
    pullRequests: visiblePullRequests(thread.prs),
  };
}

/** Rows between the title and the PR footer (`detail_row_count`). */
export function detailRowCount(model: HoverCardModel): number {
  return (
    1 +
    (model.environment !== null ? 1 : 0) +
    (model.branch !== null ? 1 : 0) +
    (model.issues !== null ? 1 : 0) +
    1 +
    (model.subagents !== null ? 1 : 0) +
    (model.handedOffFrom !== null ? 1 : 0) +
    (model.error !== null ? 1 : 0)
  );
}

/**
 * Exact card height with `prLines` footer lines (`hover_card_state.rs:301-315`):
 * border 2 + outer padding 8 + body padding 16 + title 17.5 + gap 8 + detail rows
 * (20 each, 6 apart) + footer (gap 8, border 1, padding 8, lines 20 each, 6 apart).
 */
export function cardHeight(model: HoverCardModel, prLines: number): number {
  const list = (n: number) => (n === 0 ? 0 : n * 20 + (n - 1) * 6);
  const footer = prLines === 0 ? 0 : 8 + 1 + 8 + list(prLines);
  return 2 + 8 + 16 + 17.5 + 8 + list(detailRowCount(model)) + footer;
}

/**
 * How many PR footer lines fit between the row's top and the viewport bottom, so
 * the card stays level with the row instead of sliding upward (`fitting_pr_lines`).
 */
export function fittingPrLines(model: HoverCardModel, row: RowRect): number {
  const available = row.viewportHeight - COLLISION_PADDING_PX - row.y;
  for (let lines = model.pullRequests.length; lines >= 0; lines -= 1) {
    if (cardHeight(model, lines) <= available) {
      return lines;
    }
  }
  return 0;
}

/**
 * Top-left of the card (`side="right" align="start"`): level with the row's top,
 * `SIDE_OFFSET_PX` right of its edge. Slides up only if it still overflows after
 * trimming PRs, and clamps horizontally when `viewportWidth` and `cardWidth` are given.
 */
export function cardOrigin(
  row: RowRect,
  height: number,
  cardWidth?: number | undefined,
): { x: number; y: number } {
  const lowestTop = row.viewportHeight - COLLISION_PADDING_PX - height;
  const y = Math.max(COLLISION_PADDING_PX, Math.min(row.y, lowestTop));
  let x = row.x + row.width + SIDE_OFFSET_PX;
  if (row.viewportWidth !== undefined && cardWidth !== undefined) {
    const rightmostLeft = row.viewportWidth - COLLISION_PADDING_PX - cardWidth;
    x = Math.max(COLLISION_PADDING_PX, Math.min(x, rightmostLeft));
  }
  return { x, y };
}
