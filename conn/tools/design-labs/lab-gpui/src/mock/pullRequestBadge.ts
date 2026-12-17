export type PrBadgeIcon =
  | "pull-request"
  | "circle-dashed-dot"
  | "error-circle"
  | "pull-request-draft"
  | "pull-request-closed"
  | "merge";

export type PrBadgeTone = "success" | "info" | "error" | "muted";

export interface PrBadgeSpec {
  icon: PrBadgeIcon;
  tone: PrBadgeTone;
  color: string;
  turns: boolean;
  label: string;
}

/**
 * Combined status badge for a desktop PR inbox row.
 * Merged uses `var(--status-info)` to match `ThreadHoverCard` / `hover_card.rs` (`tokens.info`)
 * rather than the real PR panel's violet.
 */
export function prStatusBadge(pr: { state: string; checks: string }): PrBadgeSpec {
  if (pr.state === "Draft") {
    return {
      icon: "pull-request-draft",
      tone: "muted",
      color: "var(--native-mutedForeground, var(--muted))",
      turns: false,
      label: "Draft",
    };
  }
  if (pr.state === "Closed") {
    return {
      icon: "pull-request-closed",
      tone: "error",
      color: "var(--native-error)",
      turns: false,
      label: "Closed",
    };
  }
  if (pr.state === "Merged") {
    return {
      icon: "merge",
      tone: "info",
      color: "var(--status-info)",
      turns: false,
      label: "Merged",
    };
  }
  if (pr.checks === "Checks running") {
    return {
      icon: "circle-dashed-dot",
      tone: "info",
      color: "var(--status-info)",
      turns: true,
      label: "Open · Checks running",
    };
  }
  if (pr.checks === "Checks failed") {
    return {
      icon: "error-circle",
      tone: "error",
      color: "var(--native-error)",
      turns: false,
      label: "Open · Checks failed",
    };
  }
  return {
    icon: "pull-request",
    tone: "success",
    color: "var(--status-success)",
    turns: false,
    label: pr.checks ? `Open · ${pr.checks}` : "Open",
  };
}

export interface PrProjectMarkSpec {
  className: string;
  monogram: string;
  tone?: number;
}

const KNOWN_MARKS: Record<string, { className: string; monogram: string }> = {
  conn: { className: "mark mark-conn", monogram: "CN" },
  orbit: { className: "mark mark-orbit", monogram: "OR" },
  apps: { className: "mark mark-apps", monogram: "AS" },
  "conn - dev": { className: "mark mark-Conn---Dev", monogram: "CD" },
  "no project": { className: "mark mark-No-project", monogram: "GL" },
};

export const MONOGRAM_TONE_COUNT = 12;

/**
 * Resolves a project's 16x16 desktop mark. Known workspace projects reuse the thread list's
 * `.mark-*` classes; other projects (e.g. `Hauzer`) get a deterministic 2-char monogram and tone.
 */
export function prProjectMark(project: string): PrProjectMarkSpec {
  const normalized = project.trim().normalize("NFKC");
  const known = KNOWN_MARKS[normalized.toLowerCase()];
  if (known) return known;

  const words = normalized.match(/[\p{L}\p{N}]+/gu) ?? ["PR"];
  const first = words[0]!;
  const second =
    first.slice(1).match(/\d/)?.[0] ?? (words.length > 1 ? words.at(-1)![0]! : first.at(-1)!);
  const tone = Array.from(normalized.toLowerCase()).reduce(
    (n, c) => (n * 31 + c.codePointAt(0)!) % MONOGRAM_TONE_COUNT,
    0,
  );
  return {
    className: "mark pr-list-mark-monogram",
    monogram: (first[0]! + second).toUpperCase(),
    tone,
  };
}
