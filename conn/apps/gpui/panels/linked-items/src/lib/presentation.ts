import type {
  IssueDetailSummary,
  PullRequestSummaryChecksState,
  PullRequestSummaryReviewDecision,
  ThreadPullRequestSnapshot,
  ThreadPullRequestWatch,
} from "@/types";

/** The bundled superheroicons 16/solid glyphs (`src/assets/superhero/<name>.svg`). */
export const ICON_NAMES = [
  "add",
  "blocked",
  "check",
  "check-circle",
  "circle-dashed-dot",
  "circle-dot",
  "close",
  "comment",
  "copy",
  "error-circle",
  "external-link",
  "layers",
  "link",
  "merge",
  "more-horizontal",
  "pull-request",
  "pull-request-closed",
  "pull-request-draft",
  "refresh",
  "show",
  "spinner",
  "unlink",
  "unplug",
] as const;

export type IconName = (typeof ICON_NAMES)[number];

/** Status inks: `success` green, `info` blue, `error` red, `muted` grey, `warning` amber. */
export type Tone = "success" | "info" | "error" | "muted" | "warning";

export interface StatusGlyph {
  icon: IconName;
  tone: Tone;
  /** Turns once every 8s, as Conn's waiting badges do. */
  turns: boolean;
  /** Plain words for the tooltip and the accessible label. */
  label: string;
}

/**
 * The combined status glyph of a pull request row (lab `prStatusBadge`, GPUI `hover_card.rs`):
 * merged blue, closed red, draft grey, and an open pull request by its checks: running is the
 * turning blue dashed ring, failed the red error circle, otherwise the green pull request.
 */
export function pullRequestStatus(
  snapshot: ThreadPullRequestSnapshot | null | undefined,
): StatusGlyph {
  if (!snapshot) {
    return { icon: "pull-request", tone: "muted", turns: false, label: "Pull request" };
  }
  if (snapshot.state === "merged") {
    return { icon: "merge", tone: "info", turns: false, label: "Merged" };
  }
  if (snapshot.state === "closed") {
    return { icon: "pull-request-closed", tone: "error", turns: false, label: "Closed" };
  }
  if (snapshot.isDraft) {
    return { icon: "pull-request-draft", tone: "muted", turns: false, label: "Draft" };
  }
  if (snapshot.checksState === "pending") {
    return {
      icon: "circle-dashed-dot",
      tone: "info",
      turns: true,
      label: "Open · Checks running",
    };
  }
  if (snapshot.checksState === "failing") {
    return { icon: "error-circle", tone: "error", turns: false, label: "Open · Checks failed" };
  }
  return {
    icon: "pull-request",
    tone: "success",
    turns: false,
    label: snapshot.checksState === "passing" ? "Open · Checks passed" : "Open",
  };
}

/** The checks summary in a pull request's metadata line. */
export function checksLabel(state: PullRequestSummaryChecksState | null | undefined): string | null {
  switch (state) {
    case "passing":
      return "Checks passed";
    case "pending":
      return "Checks running";
    case "failing":
      return "Checks failed";
    default:
      return null;
  }
}

export interface PillSpec {
  label: string;
  tone: Tone;
  icon?: IconName;
}

export function reviewPill(
  decision: PullRequestSummaryReviewDecision | null | undefined,
): PillSpec | null {
  switch (decision) {
    case "approved":
      return { label: "Approved", tone: "success", icon: "check" };
    case "changes-requested":
      return { label: "Changes requested", tone: "error" };
    case "review-required":
      return { label: "Review required", tone: "muted" };
    default:
      return null;
  }
}

/** An open, ready pull request that conflicts with its base or must be rebased. */
export function conflictPill(snapshot: ThreadPullRequestSnapshot | null | undefined): PillSpec | null {
  if (!snapshot || snapshot.state !== "open" || snapshot.isDraft) return null;
  if (snapshot.mergeability === "conflicting") {
    return { label: "Conflicts", tone: "warning", icon: "error-circle" };
  }
  if (snapshot.rebaseRequired) {
    return { label: "Needs rebase", tone: "warning", icon: "error-circle" };
  }
  return null;
}

export function watchLabel(watch: ThreadPullRequestWatch | null | undefined): string {
  return watch?.until === "checks" ? "Watching checks" : "Watching";
}

/**
 * An issue's state glyph (GPUI `link_preview.rs` `issue_chip`): open is the green dot, completed
 * the merged ink, closed any other way the grey blocked circle. The tracker's state name labels it.
 */
export function issueStatus(detail: IssueDetailSummary | null | undefined): StatusGlyph {
  if (!detail) {
    return { icon: "circle-dot", tone: "muted", turns: false, label: "Issue" };
  }
  if (detail.state.category === "closed") {
    const reason = detail.state.closeReason?.trim().toLowerCase();
    if (reason && reason !== "completed") {
      return { icon: "blocked", tone: "muted", turns: false, label: detail.state.name };
    }
    return { icon: "check-circle", tone: "info", turns: false, label: detail.state.name };
  }
  return { icon: "circle-dot", tone: "success", turns: false, label: detail.state.name };
}

/** `−` (U+2212), the minus Conn's diff stats print. */
export const MINUS_SIGN = "−";
