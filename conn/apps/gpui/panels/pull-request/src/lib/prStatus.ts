import type { PullRequestListEntry } from "@/types";

export type SuperheroIconName =
  | "circle-dashed-dot"
  | "error-circle"
  | "file-diff"
  | "merge"
  | "pull-request"
  | "pull-request-closed"
  | "pull-request-draft";

/** Conn's canonical 18-color project identity palette order (`sidebar/mod.rs` / `projectIdentity.ts`). */
export const PROJECT_ICON_COLORS = [
  "gray",
  "red",
  "orange",
  "amber",
  "yellow",
  "lime",
  "green",
  "emerald",
  "teal",
  "cyan",
  "sky",
  "blue",
  "indigo",
  "violet",
  "purple",
  "fuchsia",
  "pink",
  "rose",
] as const;

export type ProjectIconColor = (typeof PROJECT_ICON_COLORS)[number];

/**
 * Extracts the repository leaf name (e.g. `"nckrtl/conn"` -> `"conn"`) with fallback to
 * `projectTitle`, so monograms match the project name shown in Conn's thread sidebar.
 */
export function repoDisplaySeed(repository: string, projectTitle?: string | null): string {
  const segments = repository
    .trim()
    .split("/")
    .map((s) => s.trim())
    .filter(Boolean);
  if (segments.length > 0) {
    return segments[segments.length - 1]!;
  }
  const fallback = (projectTitle ?? "").trim();
  return fallback || "project";
}

/**
 * Derives Conn's 2-character uppercase project monogram (`sidebar/mod.rs:project_monogram`):
 * - Splits into alphanumeric words; returns `"PR"` if none.
 * - Takes the first character of the first word, plus:
 *   1. the first digit in the rest of the first word (e.g. `"t3code"` -> `"T3"`), or
 *   2. the first character of the last word when multi-word (e.g. `"orbit-runner"` -> `"OR"`), or
 *   3. the last character of a single word (e.g. `"conn"` -> `"CN"`).
 */
export function projectMonogram(name: string): string {
  const words = name.split(/[^a-zA-Z0-9]+/).filter(Boolean);
  if (words.length === 0) return "PR";
  const firstWord = words[0]!;
  const chars = [...firstWord];
  const first = chars[0];
  if (!first) return "PR";
  const rest = chars.slice(1);
  const digit = rest.find((c) => c >= "0" && c <= "9");
  const second =
    digit ??
    (words.length > 1 ? [...words[words.length - 1]!][0] : rest[rest.length - 1]) ??
    first;
  return `${first}${second}`.toUpperCase().slice(0, 2);
}

/** Deterministically hashes `name` onto Conn's 18-color palette (`sidebar/mod.rs:project_identity_color`). */
export function projectIdentityColor(name: string): ProjectIconColor {
  const trimmed = name.trim().toLowerCase();
  const seed = trimmed || "project";
  let index = 0;
  for (const ch of seed) {
    index = (Math.imul(index, 31) + (ch.codePointAt(0) ?? 0)) >>> 0;
    index %= PROJECT_ICON_COLORS.length;
  }
  return PROJECT_ICON_COLORS[index]!;
}

/** Maps a `ProjectIconColor` to a theme-derived CSS color (`panels/tasks/src/lib/board.ts`). */
export function projectIconCssColor(color: ProjectIconColor): string {
  const mix = (a: string, pa: number, b: string) =>
    `color-mix(in srgb, var(${a}) ${pa}%, var(${b}))`;
  switch (color) {
    case "gray":
      return "var(--muted-foreground)";
    case "red":
      return "var(--destructive)";
    case "rose":
      return mix("--destructive", 78, "--foreground");
    case "pink":
      return mix("--destructive", 70, "--info-foreground");
    case "orange":
      return mix("--warning", 65, "--destructive");
    case "amber":
      return "var(--warning)";
    case "yellow":
      return "var(--warning-foreground)";
    case "lime":
      return mix("--success-foreground", 60, "--warning-foreground");
    case "green":
    case "emerald":
      return "var(--success-foreground)";
    case "teal":
      return mix("--success-foreground", 55, "--info-foreground");
    case "cyan":
      return mix("--info-foreground", 65, "--success-foreground");
    case "sky":
    case "blue":
      return "var(--info-foreground)";
    case "indigo":
      return mix("--info-foreground", 72, "--destructive");
    case "violet":
    case "purple":
      return mix("--info-foreground", 52, "--destructive");
    case "fuchsia":
      return mix("--destructive", 60, "--info-foreground");
  }
}

export function deriveProjectIdentity(
  repository: string,
  projectTitle?: string | null,
): { text: string; color: ProjectIconColor; cssColor: string } {
  const seed = repoDisplaySeed(repository, projectTitle);
  const color = projectIdentityColor(seed);
  return {
    text: projectMonogram(seed),
    color,
    cssColor: projectIconCssColor(color),
  };
}

export type InboxStatusBadgeKey =
  | "open-passed"
  | "open-running"
  | "open-failed"
  | "draft"
  | "closed"
  | "merged";

export interface InboxStatusBadge {
  key: InboxStatusBadgeKey;
  icon: SuperheroIconName;
  color: string;
  label: string;
  turns: boolean;
}

/**
 * Combined PR-state + CI-checks badge shown at the top-right corner of the inbox project tile.
 * Mirrors native Conn Desktop (`row_status.rs` / `hover_card.rs` / `panels/tasks`):
 * - Merged -> `merge` (info/blue)
 * - Closed -> `pull-request-closed` (destructive/red)
 * - Draft -> `pull-request-draft` (muted grey)
 * - Open + failing checks -> `error-circle` (destructive/red)
 * - Open + pending/running checks -> `circle-dashed-dot` (info/blue, spinning 8s)
 * - Open + passing / absent / unknown checks -> `pull-request` (success/green)
 */
export function resolveInboxStatusBadge(
  entry: Pick<PullRequestListEntry, "state" | "isDraft" | "checksState">,
): InboxStatusBadge {
  if (entry.state === "merged") {
    return {
      key: "merged",
      icon: "merge",
      color: "var(--info)",
      label: "Merged",
      turns: false,
    };
  }
  if (entry.state === "closed") {
    return {
      key: "closed",
      icon: "pull-request-closed",
      color: "var(--destructive)",
      label: "Closed",
      turns: false,
    };
  }
  if (entry.isDraft) {
    return {
      key: "draft",
      icon: "pull-request-draft",
      color: "var(--muted-foreground)",
      label: "Draft",
      turns: false,
    };
  }
  if (entry.checksState === "failing") {
    return {
      key: "open-failed",
      icon: "error-circle",
      color: "var(--destructive)",
      label: "Open · Checks failed",
      turns: false,
    };
  }
  if (entry.checksState === "pending") {
    return {
      key: "open-running",
      icon: "circle-dashed-dot",
      color: "var(--info)",
      label: "Open · Checks running",
      turns: true,
    };
  }
  return {
    key: "open-passed",
    icon: "pull-request",
    color: "var(--success)",
    label: entry.checksState === "passing" ? "Open · Checks passed" : "Open",
    turns: false,
  };
}

/**
 * `superhero/16/solid/file-diff.svg` draws its left document edge at `x = 2.5` inside its
 * `16x16` viewBox (`M4 2a1.5 1.5 0 0 0-1.5 1.5v9...`). Compensating by `2.5 * size / 16`
 * aligns the icon's visible stroke flush with text on the canonical left rail.
 */
export const FILE_DIFF_VIEWBOX_LEFT_INSET = 2.5;
export const FILE_DIFF_VIEWBOX_SIZE = 16;

export function fileDiffOpticalInsetPx(sizePx: number): number {
  return (FILE_DIFF_VIEWBOX_LEFT_INSET * sizePx) / FILE_DIFF_VIEWBOX_SIZE;
}
