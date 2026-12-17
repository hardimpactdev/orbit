// Fixture data, GPUI `RowCache` projection (`chat/cache.rs`), and exact spacing rules
// (`chat/timeline_spacing.rs`, `chat/work_rows.rs`) for the `chat-layout-shift` lab thread.

import { layoutShiftDraft } from "./fixtures";

export const DEFAULT_DRAFT = layoutShiftDraft;

export const TURN_KINDS = ["thinking-only", "with-tools"] as const;
export type TurnKind = (typeof TURN_KINDS)[number];

export const REPLY_SIZES = ["short", "medium", "long"] as const;
export type ReplySize = (typeof REPLY_SIZES)[number];

export const SPEED_OPTIONS = ["1x", "0.35x", "0.15x"] as const;
export type SpeedOption = (typeof SPEED_OPTIONS)[number];

export const ALL_PHASES = ["idle", "working", "reasoning", "tools", "streaming", "done"] as const;
export const THINKING_PHASES = ["idle", "working", "reasoning", "streaming", "done"] as const;
export type TurnPhase = (typeof ALL_PHASES)[number];

export const TAIL_MODES = ["current", "reserved", "runway"] as const;
export type TailMode = (typeof TAIL_MODES)[number];

export const TAIL_GAP_OPTIONS = ["140px", "180px", "240px", "320px"] as const;
export type TailGapOption = (typeof TAIL_GAP_OPTIONS)[number];

// `140px` matches GPUI's exact `Assistant (no meta) -> Working -> composer` tail
// (`51.0 + 61.25 + 28.0 = 140.25px`) so there is no 0.25px sub-pixel jump.
export const TAIL_GAP_PX: Record<TailGapOption, number> = {
  "140px": 140.25,
  "180px": 180.0,
  "240px": 240.0,
  "320px": 320.0,
};

export const IDLE_GAP_OPTIONS = ["per-turn", "always"] as const;
export type IdleGapOption = (typeof IDLE_GAP_OPTIONS)[number];

export const STREAMING_WORKING_OPTIONS = ["hide", "below"] as const;
export type StreamingWorkingOption = (typeof STREAMING_WORKING_OPTIONS)[number];

export const RUNWAY_MIN_HEIGHT_PX = 180.0;

export const SPEED_MULTIPLIER: Record<SpeedOption, number> = {
  "1x": 1,
  "0.35x": 0.35,
  "0.15x": 0.15,
};

// Exact constants from `conn/apps/gpui/crates/conn-app/src/chat/timeline_spacing.rs` & `mod.rs`.
export const SPACING = {
  BLOCK_GAP_PX: 62.5,
  BODY_INK_TOP_PX: 6.0,
  BODY_INK_BOTTOM_PX: 5.5,
  DIVIDER_GAP_PX: 5.5 + 10.5 + 6.0, // 22.0
  USER_GAP_PX: 75.0,
  GROUPED_USER_GAP_PX: 75.0,
  END_GAP_PX: 28.0,
  START_GAP_PX: 16.0,
  COMPOSER_CARD_INSET_PX: 8.0,
  WORK_ROW_INK_TOP_PX: 6.0,
  WORK_ROW_INK_BOTTOM_PX: 6.0,
  THINKING_ROW_PAD_PX: 4.0,
  ASSISTANT_META_HEIGHT_PX: 4.0 + 24.0, // 28.0
  USER_ACTIONS_HEIGHT_PX: 2.0 + 24.0, // 26.0
} as const;

export type ToolKind = "read" | "search" | "command" | "edit";

export type TimelineEntry =
  | {
      kind: "user";
      id: string;
      text: string;
      createdAt: string;
      runId: string;
    }
  | {
      kind: "thinking";
      id: string;
      text: string;
      streaming: boolean;
      durationMs?: number | undefined;
      runId: string;
    }
  | {
      kind: "tool";
      id: string;
      toolKind: ToolKind;
      title: string;
      detail?: string | undefined;
      status: "running" | "completed" | "failed";
      durationMs?: number | undefined;
      runId: string;
    }
  | {
      kind: "assistant";
      id: string;
      markdown: string;
      streaming: boolean;
      createdAt: string;
      runId: string;
      status: "running" | "completed" | "failed";
    };

export type WorkEntry = Extract<TimelineEntry, { kind: "thinking" | "tool" }>;

export type VirtualItem =
  | {
      kind: "user";
      id: string;
      entry: Extract<TimelineEntry, { kind: "user" }>;
      groupedWithPrevious: boolean;
      groupedWithNext: boolean;
    }
  | {
      kind: "assistant";
      id: string;
      entry: Extract<TimelineEntry, { kind: "assistant" }>;
      followedByWork: boolean;
      showMeta: boolean;
      /** True when the 28px hover-actions row occupies layout (matches `showMeta` in `current`). */
      reserveMeta: boolean;
    }
  | {
      kind: "work-group";
      id: string;
      entries: WorkEntry[];
      hasActive: boolean;
      durationMs: number | null;
    }
  | {
      kind: "working";
      id: "working";
    };

type Role = "block" | "user";
type Lead = { role: Role; top: number };
type Tail = { role: Role; bottom: number; divider: boolean };

function isWorkEntry(entry: TimelineEntry): entry is WorkEntry {
  return entry.kind === "thinking" || entry.kind === "tool";
}

function isActiveWorkEntry(entry: WorkEntry): boolean {
  return entry.kind === "thinking" ? entry.streaming : entry.status === "running";
}

export interface VirtualItemsOptions {
  /** Omit the trailing `VirtualItem::Working` row once the final item is an assistant message. */
  hideWorkingAfterAssistant?: boolean | undefined;
  /** Keep `ASSISTANT_META_HEIGHT_PX` (28px) in layout on terminal assistant messages while active. */
  reserveAssistantMeta?: boolean | undefined;
}

export function virtualItemsOptionsForMode(
  mode: TailMode,
  streamingWorking: StreamingWorkingOption,
): VirtualItemsOptions | undefined {
  if (mode === "current") return undefined;
  return {
    hideWorkingAfterAssistant: streamingWorking === "hide",
    reserveAssistantMeta: true,
  };
}

/** 1:1 port of `RowCache::rebuild_virtual_items` (`chat/cache.rs:714-1042`). */
export function buildVirtualItems(
  entries: readonly TimelineEntry[],
  working: boolean,
  options?: VirtualItemsOptions,
): VirtualItem[] {
  const hideWorkingAfterAssistant = options?.hideWorkingAfterAssistant ?? false;
  const reserveAssistantMeta = options?.reserveAssistantMeta ?? false;
  const lastAssistantByRun = new Map<string, number>();
  for (let i = 0; i < entries.length; i++) {
    const entry = entries[i]!;
    if (entry.kind === "assistant") {
      lastAssistantByRun.set(entry.runId, i);
    }
  }

  let liveTurnStart = Number.POSITIVE_INFINITY;
  if (working) {
    for (let i = entries.length - 1; i >= 0; i--) {
      if (entries[i]!.kind === "user") {
        liveTurnStart = i + 1;
        break;
      }
    }
    if (liveTurnStart === Number.POSITIVE_INFINITY) liveTurnStart = 0;
  }

  const baseItems: VirtualItem[] = [];
  let idx = 0;
  while (idx < entries.length) {
    const entry = entries[idx]!;
    if (isWorkEntry(entry)) {
      const start = idx;
      const groupEntries: WorkEntry[] = [];
      let totalDuration = 0;
      let hasDuration = false;
      while (idx < entries.length) {
        const cur = entries[idx]!;
        if (!isWorkEntry(cur)) break;
        groupEntries.push(cur);
        if (cur.durationMs !== undefined) {
          totalDuration += cur.durationMs;
          hasDuration = true;
        }
        idx++;
      }
      const first = entries[start]!;
      baseItems.push({
        kind: "work-group",
        id: `work-group-${first.id}`,
        entries: groupEntries,
        hasActive: groupEntries.some(isActiveWorkEntry),
        durationMs: hasDuration ? totalDuration : null,
      });
    } else if (entry.kind === "user") {
      const prev = idx > 0 ? entries[idx - 1] : undefined;
      const next = idx + 1 < entries.length ? entries[idx + 1] : undefined;
      baseItems.push({
        kind: "user",
        id: entry.id,
        entry,
        groupedWithPrevious: prev?.kind === "user",
        groupedWithNext: next?.kind === "user",
      });
      idx++;
    } else {
      const terminal = lastAssistantByRun.get(entry.runId) === idx;
      // `cache.rs:806`: hover meta bar stays hidden while streaming or inside the live working turn.
      const showMeta = terminal && !entry.streaming && idx < liveTurnStart;
      const reserveMeta = showMeta || (reserveAssistantMeta && terminal);
      const next = idx + 1 < entries.length ? entries[idx + 1] : undefined;
      baseItems.push({
        kind: "assistant",
        id: entry.id,
        entry,
        followedByWork: next !== undefined && isWorkEntry(next),
        showMeta,
        reserveMeta,
      });
      idx++;
    }
  }

  // `cache.rs:857-869`: only the newest work group with no user message after it can be live.
  let lastUser = -1;
  let lastGroup = -1;
  for (let i = baseItems.length - 1; i >= 0; i--) {
    const item = baseItems[i]!;
    if (lastUser === -1 && item.kind === "user") lastUser = i;
    if (lastGroup === -1 && item.kind === "work-group") lastGroup = i;
  }
  for (let i = 0; i < baseItems.length; i++) {
    const item = baseItems[i]!;
    if (item.kind === "work-group" && (i !== lastGroup || lastUser > i)) {
      item.hasActive = false;
    }
  }

  // `cache.rs:873-875`: trailing WorkGroup stays live while `working` is true (no "Worked" flash).
  const tailItem = baseItems.at(-1);
  if (working && tailItem?.kind === "work-group") {
    tailItem.hasActive = true;
  }

  // `cache.rs:877-884`: Working sits immediately before a trailing WorkGroup; otherwise at the end.
  const workingBeforeIdx =
    working && tailItem?.kind === "work-group" ? baseItems.length - 1 : null;
  const suppressTrailingWorking =
    hideWorkingAfterAssistant && workingBeforeIdx === null && tailItem?.kind === "assistant";

  const items: VirtualItem[] = [];
  for (let i = 0; i < baseItems.length; i++) {
    if (workingBeforeIdx === i) {
      items.push({ kind: "working", id: "working" });
    }
    items.push(baseItems[i]!);
  }
  if (working && workingBeforeIdx === null && !suppressTrailingWorking) {
    items.push({ kind: "working", id: "working" });
  }
  return items;
}

/** `render.rs:624-632`: true iff the final virtual item is an active `WorkGroup`. */
export function hasLiveWorkGroup(items: readonly VirtualItem[]): boolean {
  const last = items.at(-1);
  return last?.kind === "work-group" && last.hasActive;
}

function leadOf(item: VirtualItem): Lead {
  if (item.kind === "user") return { role: "user", top: 0 };
  if (item.kind === "work-group" && item.hasActive) {
    return { role: "block", top: SPACING.WORK_ROW_INK_TOP_PX };
  }
  return { role: "block", top: SPACING.BODY_INK_TOP_PX };
}

function tailOf(item: VirtualItem, expandedIds: ReadonlySet<string>, liveGroup: boolean): Tail {
  if (item.kind === "user") {
    return {
      role: "user",
      bottom: item.groupedWithNext ? 0 : SPACING.USER_ACTIONS_HEIGHT_PX,
      divider: false,
    };
  }
  if (item.kind === "assistant") {
    return {
      role: "block",
      bottom:
        SPACING.BODY_INK_BOTTOM_PX + (item.reserveMeta ? SPACING.ASSISTANT_META_HEIGHT_PX : 0),
      divider: false,
    };
  }
  if (item.kind === "work-group") {
    if (item.hasActive) {
      return { role: "block", bottom: SPACING.WORK_ROW_INK_BOTTOM_PX, divider: false };
    }
    if (expandedIds.has(item.id) && item.entries.length > 0) {
      return { role: "block", bottom: 0, divider: true };
    }
    return { role: "block", bottom: SPACING.BODY_INK_BOTTOM_PX, divider: true };
  }
  if (liveGroup) {
    return { role: "block", bottom: SPACING.BODY_INK_BOTTOM_PX, divider: true };
  }
  return {
    role: "block",
    bottom: SPACING.THINKING_ROW_PAD_PX + SPACING.WORK_ROW_INK_BOTTOM_PX,
    divider: false,
  };
}

/** 1:1 port of `timeline_spacing::space_between` (`timeline_spacing.rs:108-121`). */
export function spaceBelow(
  items: readonly VirtualItem[],
  index: number,
  expandedIds: ReadonlySet<string>,
  liveGroup: boolean,
): number | null {
  const next = items[index + 1];
  if (!next) return null;
  const tail = tailOf(items[index]!, expandedIds, liveGroup);
  const lead = leadOf(next);
  let gap: number;
  if (tail.role === "user" && lead.role === "user") gap = SPACING.GROUPED_USER_GAP_PX;
  else if (tail.role === "user" || lead.role === "user") gap = SPACING.USER_GAP_PX;
  else if (tail.divider) gap = SPACING.DIVIDER_GAP_PX;
  else gap = SPACING.BLOCK_GAP_PX;
  return Math.max(0, gap - tail.bottom - lead.top);
}

/**
 * Computes the active-turn response-slot floor for `runway` mode so the sent `User` bubble lands
 * `START_GAP_PX` (16px) below the top of `.timeline`.
 *
 * In `lab-gpui`, `.chat-dock` starts flush at the composer card's top border (without GPUI's
 * `pt(8.0)` lane inset), so `dockHeight === composer_height_applied - COMPOSER_CARD_INSET_PX`.
 */
export function computeRunwayFloorPx(
  timelineClientHeight: number,
  userRowHeight: number,
  dockHeight: number,
): number {
  return Math.max(
    RUNWAY_MIN_HEIGHT_PX,
    timelineClientHeight - SPACING.START_GAP_PX - userRowHeight - dockHeight,
  );
}

export function computeSlotFloorPx(
  mode: TailMode,
  gap: TailGapOption,
  runwayFloorPx: number,
): number {
  if (mode === "reserved") return TAIL_GAP_PX[gap];
  if (mode === "runway") return runwayFloorPx;
  return SPACING.END_GAP_PX;
}

export function computeIdleEndGapPx(
  mode: TailMode,
  gap: TailGapOption,
  idleGap: IdleGapOption,
): number {
  if (mode === "reserved" && idleGap === "always") return TAIL_GAP_PX[gap];
  return SPACING.END_GAP_PX;
}

export interface ActiveSlotState {
  floorPx: number;
  /** Max natural response-slot content height reached so far in this turn (excludes `floorPx`). */
  highWaterMarkPx: number;
  minHeightPx: number;
  totalHeightPx: number;
  /** True when `highWaterMarkPx` is actively holding empty tail space above `floorPx`. */
  isHeld: boolean;
}

export function resolveActiveSlotState(params: {
  mode: TailMode;
  gap: TailGapOption;
  runwayFloorPx: number;
  contentHeightPx: number;
  prevHighWaterMarkPx: number;
  latchHighWaterMark: boolean;
}): ActiveSlotState {
  const { mode, gap, runwayFloorPx, contentHeightPx, prevHighWaterMarkPx, latchHighWaterMark } =
    params;
  const floorPx = computeSlotFloorPx(mode, gap, runwayFloorPx);
  if (mode === "current") {
    return {
      floorPx: SPACING.END_GAP_PX,
      highWaterMarkPx: 0,
      minHeightPx: 0,
      totalHeightPx: contentHeightPx,
      isHeld: false,
    };
  }
  const highWaterMarkPx = latchHighWaterMark
    ? Math.max(prevHighWaterMarkPx, contentHeightPx)
    : prevHighWaterMarkPx;
  const minHeightPx = Math.max(floorPx, highWaterMarkPx);
  const totalHeightPx = Math.max(minHeightPx, contentHeightPx);
  const isHeld = minHeightPx > floorPx + 0.5 && minHeightPx > contentHeightPx + 0.5;
  return { floorPx, highWaterMarkPx, minHeightPx, totalHeightPx, isHeld };
}

export function formatPxCompact(value: number): string {
  const rounded = Math.round(value * 100) / 100;
  if (Number.isInteger(rounded)) return String(rounded);
  if (Math.abs(rounded * 10 - Math.round(rounded * 10)) < 1e-6) return rounded.toFixed(1);
  return rounded.toFixed(2);
}

/** 1:1 port of `format_working_elapsed` (`work_rows.rs:823-836`). */
export function formatWorkingElapsed(elapsedMs: number): string {
  const secs = Math.max(0, Math.floor(elapsedMs / 1000));
  if (secs < 60) return `Working for ${secs}s`;
  const mins = Math.floor(secs / 60);
  const rem = secs % 60;
  return rem === 0 ? `Working for ${mins}m` : `Working for ${mins}m ${rem}s`;
}

/** 1:1 port of `format_fold_label` (`work_rows.rs:953-963`) for completed groups. */
export function formatFoldLabel(durationMs: number | null): string {
  if (durationMs === null || durationMs <= 0) return "Worked";
  const secs = Math.max(1, Math.round(durationMs / 1000));
  if (secs < 60) return `Worked for ${secs}s`;
  const mins = Math.floor(secs / 60);
  const rem = secs % 60;
  return rem === 0 ? `Worked for ${mins}m` : `Worked for ${mins}m ${rem}s`;
}

function stripMarkdownLinks(input: string): string {
  return input.replace(/!?\[([^\]]+)\]\([^)]+\)/g, "$1");
}

function stripMarkdownLinePrefix(line: string): string {
  return line
    .trim()
    .replace(/^#+\s+/, "")
    .replace(/^[-*+]\s+/, "")
    .replace(/^\d+\.\s+/, "")
    .trim();
}

/** 1:1 port of `live_thought_preview` (`work_rows.rs:843-893`). */
export function liveThoughtPreview(markdown: string): string | null {
  const trimmed = markdown.trim();
  if (!trimmed) return null;
  const firstLine = trimmed.split(/\r?\n/, 1)[0]?.trim() ?? "";
  const headingMatch = /^\*\*([^*\r\n]+)\*\*$/.exec(firstLine);
  const heading = headingMatch?.[1];
  const source = heading ?? trimmed;
  const cleaned = stripMarkdownLinks(source)
    .split(/\r?\n/)
    .map(stripMarkdownLinePrefix)
    .filter(Boolean)
    .join(" ")
    .replaceAll("**", "")
    .replaceAll("~~", "")
    .replaceAll("`", "");
  const collapsed = cleaned.split(/\s+/).filter(Boolean).join(" ");
  if (!collapsed) return null;
  if (heading !== undefined) return collapsed;

  for (let i = 0; i < collapsed.length; i++) {
    const ch = collapsed[i];
    if (ch === "." || ch === "?" || ch === "!") {
      let end = i + 1;
      const next = collapsed[end];
      if (next === '"' || next === "'" || next === "\u201D" || next === "\u2019" || next === ")") {
        end++;
      }
      const after = collapsed[end];
      if (after === " " || after === "\t" || after === "\n" || after === "\r") {
        return collapsed.slice(0, end);
      }
    }
  }
  return collapsed;
}

export function toolIconName(kind: ToolKind): string {
  switch (kind) {
    case "read":
      return "file-text";
    case "search":
      return "file-search";
    case "command":
      return "terminal";
    case "edit":
      return "file-diff";
  }
}

export type MarkdownBlock =
  | { kind: "paragraph"; text: string }
  | { kind: "code"; lang: string; code: string };

export function parseSimpleMarkdown(markdown: string): MarkdownBlock[] {
  const blocks: MarkdownBlock[] = [];
  const lines = markdown.split("\n");
  let para: string[] = [];
  let inCode = false;
  let codeLang = "";
  let codeLines: string[] = [];

  const flushPara = () => {
    if (para.length > 0) {
      blocks.push({ kind: "paragraph", text: para.join("\n") });
      para = [];
    }
  };

  for (const line of lines) {
    if (line.startsWith("```")) {
      if (!inCode) {
        flushPara();
        inCode = true;
        codeLang = line.slice(3).trim();
        codeLines = [];
      } else {
        blocks.push({ kind: "code", lang: codeLang, code: codeLines.join("\n") });
        inCode = false;
        codeLang = "";
        codeLines = [];
      }
      continue;
    }
    if (inCode) {
      codeLines.push(line);
      continue;
    }
    if (line.trim() === "") {
      flushPara();
    } else {
      para.push(line);
    }
  }
  if (inCode) {
    blocks.push({ kind: "code", lang: codeLang, code: codeLines.join("\n") });
  } else {
    flushPara();
  }
  return blocks;
}

// 9 realistic prior turns (~2,800px tall at 736px lane width) so the thread scrolls comfortably
// at 760–1100px desktop heights and starts pinned to the bottom.
export const HISTORY_ENTRIES: readonly TimelineEntry[] = [
  {
    kind: "user",
    id: "h-u-1",
    text: "Does `ChatView` still use `ListAlignment::Top` or did it switch to `Bottom`?",
    createdAt: "10:12 AM",
    runId: "h-run-1",
  },
  {
    kind: "assistant",
    id: "h-a-1",
    markdown:
      "It constructs `ListState::new(0, ListAlignment::Top, px(600.0))` in `chat/mod.rs` and immediately enables `FollowMode::Tail`. Short threads stay pinned to the top because `ListAlignment::Top` clamps the scroll offset at zero, while overflowing threads walk backwards from `item_count` so the last row stays glued to the bottom.",
    streaming: false,
    createdAt: "10:12 AM",
    runId: "h-run-1",
    status: "completed",
  },
  {
    kind: "user",
    id: "h-u-2",
    text: "What disconnects tail-following when I scroll up?",
    createdAt: "10:14 AM",
    runId: "h-run-2",
  },
  {
    kind: "assistant",
    id: "h-a-2",
    markdown:
      "Any upward wheel or trackpad delta calls `follow_state.stop_following()`. While paused, `ChatView::reading_position` records the top visible entry id and its pixel offset so `apply_list_sync` can restore that exact anchor after splicing new items at the tail.\n\nScrolling back within `1.0px` of the end — or submitting a new message — calls `start_following()` and snaps back to `item_count`.",
    streaming: false,
    createdAt: "10:14 AM",
    runId: "h-run-2",
    status: "completed",
  },
  {
    kind: "user",
    id: "h-u-3",
    text: "Can you check the exact bottom padding on the last timeline item?",
    createdAt: "10:17 AM",
    runId: "h-run-3",
  },
  {
    kind: "thinking",
    id: "h-th-3",
    text: "Checking `render_virtual_item` and `timeline_spacing.rs` for the clearance above the floating composer lane.\nThe composer lane measures its own height in a canvas and writes it back into `composer_height_applied`.",
    streaming: false,
    durationMs: 2_100,
    runId: "h-run-3",
  },
  {
    kind: "tool",
    id: "h-t-3a",
    toolKind: "read",
    title: "Read conn/apps/gpui/crates/conn-app/src/chat/render.rs",
    detail: "Lines 514–522: END_GAP_PX - COMPOSER_CARD_INSET_PX + self.composer_height_applied",
    status: "completed",
    durationMs: 1_900,
    runId: "h-run-3",
  },
  {
    kind: "assistant",
    id: "h-a-3",
    markdown:
      "The last item carries the entire composer clearance as its bottom padding, with `END_GAP_PX = 28.0` and `COMPOSER_CARD_INSET_PX = 8.0`:\n\n```rust\nNone => {\n    timeline_spacing::END_GAP_PX\n        - COMPOSER_CARD_INSET_PX\n        + self.composer_height_applied\n}\n```\n\nBecause the floating composer lane adds `pt(8.0)` above the card, subtracting `COMPOSER_CARD_INSET_PX` leaves every final row's layout bottom **28px** above the composer card edge.",
    streaming: false,
    createdAt: "10:17 AM",
    runId: "h-run-3",
    status: "completed",
  },
  {
    kind: "user",
    id: "h-u-4",
    text: "Does the hover actions bar under a reply stay reserved at rest?",
    createdAt: "10:19 AM",
    runId: "h-run-4",
  },
  {
    kind: "assistant",
    id: "h-a-4",
    markdown:
      "Yes, once the turn settles. `render_assistant_meta` draws at `opacity(0.0)` and turns to `1.0` on group hover, reserving `4px` top margin plus a `24px` button row (`ASSISTANT_META_HEIGHT_PX = 28.0`). While the turn is still streaming, `show_meta` is `false`, so that `28px` is omitted until `working` flips to `false`.",
    streaming: false,
    createdAt: "10:19 AM",
    runId: "h-run-4",
    status: "completed",
  },
  {
    kind: "user",
    id: "h-u-5",
    text: "And the user bubble does the same thing?",
    createdAt: "10:21 AM",
    runId: "h-run-5",
  },
  {
    kind: "assistant",
    id: "h-a-5",
    markdown:
      "Right — the last bubble in a consecutive run reserves `26px` below it (`2px` top padding plus the `24px` copy button and timestamp). `timeline_spacing` subtracts that from `USER_GAP_PX` (`75.0px`), so the actual `padding-bottom` below a user row before a text or working row is `75.0 - 26.0 - 6.0 = 43.0px`.",
    streaming: false,
    createdAt: "10:21 AM",
    runId: "h-run-5",
    status: "completed",
  },
  {
    kind: "user",
    id: "h-u-6",
    text: "Wait — does `Working for Ns` still draw a horizontal hairline underneath, or did we remove that?",
    createdAt: "10:24 AM",
    runId: "h-run-6",
  },
  {
    kind: "assistant",
    id: "h-a-6",
    markdown:
      "It was removed from `divider_header` in `work_rows.rs`. The spacing helper still calls it `Tail::divider()` and uses `DIVIDER_GAP_PX` (`22.0px` visible, `10.5px` padding between line boxes), so both `Working for Ns` and a collapsed `Worked for Ns` header read cleanly with no border line.\n\nOnly an expanded settled fold paints `1px` top, bottom, and per-step hairlines using `shell_divider` at 70% alpha.",
    streaming: false,
    createdAt: "10:24 AM",
    runId: "h-run-6",
    status: "completed",
  },
  {
    kind: "user",
    id: "h-u-7",
    text: "What about a thinking-only turn with no tool calls — does it hide the fold or still collapse into `Worked for Ns`?",
    createdAt: "10:26 AM",
    runId: "h-run-7",
  },
  {
    kind: "thinking",
    id: "h-th-7",
    text: "**Checking `is_work_entry` in `cache.rs`**\nBoth `TimelineEntry::Thinking` and `TimelineEntry::Tool` return `true`.",
    streaming: false,
    durationMs: 3_400,
    runId: "h-run-7",
  },
  {
    kind: "tool",
    id: "h-t-7a",
    toolKind: "search",
    title: "Search is_work_entry in conn/apps/gpui/crates/conn-app/src/chat",
    detail: "cache.rs:314: matches!(entry, TimelineEntry::Thinking { .. } | TimelineEntry::Tool { .. })",
    status: "completed",
    durationMs: 2_600,
    runId: "h-run-7",
  },
  {
    kind: "tool",
    id: "h-t-7b",
    toolKind: "command",
    title: "cargo test -p conn-app bottom_gap",
    detail: "running 6 tests\ntest chat::bottom_gap_tests::gap_holds_when_a_running_turn_ends ... ok",
    status: "completed",
    durationMs: 5_000,
    runId: "h-run-7",
  },
  {
    kind: "assistant",
    id: "h-a-7",
    markdown:
      "GPUI treats `Thinking`-only groups identically to `Thinking + Tool` groups. Whenever a `TimelineEntry::Thinking` item is present, `cache.rs` wraps it in a `VirtualItem::WorkGroup`, and once the assistant reply starts streaming and `Thinking.streaming` turns `false`, it collapses into a clickable `Worked for Ns` header — never removed.\n\nIf a provider emits no `Thinking` entry at all, only the synthetic `VirtualItem::Working` row appears while active and disappears completely when `working` flips to `false`.",
    streaming: false,
    createdAt: "10:26 AM",
    runId: "h-run-7",
    status: "completed",
  },
  {
    kind: "user",
    id: "h-u-8",
    text: "Keep `Worked for Ns` clickable so I can inspect the expanded hairlines too.",
    createdAt: "10:29 AM",
    runId: "h-run-8",
  },
  {
    kind: "assistant",
    id: "h-a-8",
    markdown:
      "Done. Both folded groups above and the new turn's fold expand with the `10.5px` top margin, `70%` `shell_divider` borders, and `6px` per-step vertical padding.",
    streaming: false,
    createdAt: "10:29 AM",
    runId: "h-run-8",
    status: "completed",
  },
  {
    kind: "user",
    id: "h-u-9",
    text: "Okay, let's watch a live turn at the bottom of this thread and measure the jump.",
    createdAt: "10:31 AM",
    runId: "h-run-9",
  },
  {
    kind: "assistant",
    id: "h-a-9",
    markdown:
      "Press **Enter** in the composer below (or click **Play** / press `R` outside the input) to run a turn with GPUI's exact row order, spacing, and `FollowMode::Tail` anchoring.\n\nWatch what happens when `Working for Ns` and the shimmering `Thinking` line move below the streaming prose and then disappear as `working` flips to `false`.",
    streaming: false,
    createdAt: "10:31 AM",
    runId: "h-run-9",
    status: "completed",
  },
];

export const REPLY_CHUNKS: Record<ReplySize, readonly string[]> = {
  short: [
    "Yes — removing the trailing working row ",
    "drops everything above it by 84.25px.",
  ],
  medium: [
    "Yes. While prose is still streaming, ",
    "`VirtualItem::Working` drops below the assistant message with a `51px` block gap ",
    "and renders both `Working for Ns` and the shimmering `Thinking` line (`61.25px`).\n\n",
    "When the run finishes, that `112.25px` disappears while the hidden `28px` hover-actions row ",
    "turns on — a net **-84.25px** shrink that pulls the prompt, fold header, and reply down together.",
  ],
  long: [
    "Yes, there are actually two shifts in a single turn while `FollowMode::Tail` is active.\n\n",
    "First, as soon as the first assistant token arrives, `base_items.last()` is no longer the `WorkGroup`. ",
    "`cache.rs` collapses the live thought into `Worked for Ns` (`22.75px`) and appends `VirtualItem::Working` ",
    "after the assistant row — separated by `BLOCK_GAP_PX - 5.5 - 6.0 = 51.0px` and re-showing the `38.5px` `Thinking` row.\n\n",
    "Second, when `RunUpdated` sets `working = false` and `show_meta` becomes `true`, ",
    "the bottom loses `51.0 + 61.25 = 112.25px` and gains `28.0px`:\n\n",
    "```rust\n// Net tail delta when `working` flips false\nlet removed = 51.0 + 22.75 + 38.5; // 112.25px\nlet added = 4.0 + 24.0;            //  28.00px (show_meta)\nassert_eq!(added - removed, -84.25);\n```\n\n",
    "Because the list clamps its bottom to the viewport (`28px` above the composer card), ",
    "the user bubble, fold header, and reply all jump **downward by +84.25px** on the final frame.",
  ],
};

export interface SimulatedTurn {
  id: string;
  runId: string;
  prompt: string;
  createdAt: string;
  kind: TurnKind;
  reply: ReplySize;
  phase: Exclude<TurnPhase, "idle">;
  /** Brief optimistic-send beat (`working = false`) before `RunCreated` flips `working = true`. */
  optimisticSent: boolean;
  /** Sub-step within `reasoning` (0..2) or `tools` (0..3). */
  subStep: number;
  /** Number of `REPLY_CHUNKS[reply]` visible during `streaming`. */
  chunkCount: number;
  /** Simulates the moment `assistant.completed` lands while `working` is still `true`. */
  assistantSettledWhileWorking: boolean;
  /** Elapsed ms displayed in `Working for Ns`. */
  elapsedMs: number;
}

const THOUGHT_1_PARTIAL =
  "Checking how ListState handles FollowMode::Tail when the turn finishes";
const THOUGHT_1_FULL =
  "Checking how ListState handles FollowMode::Tail when the turn finishes, and why the working row moves under streaming prose. Even as this second sentence streams in, `live_thought_preview` freezes on the first sentence.";
const THOUGHT_2_THINKING =
  "**Comparing thinking-only and tool turns**\nBoth map into `VirtualItem::WorkGroup` in `cache.rs:746`, so the reasoning collapses into `Worked for Ns` instead of vanishing.";
const THOUGHT_2_TOOLS =
  "**Checking bottom gap spacing**\nVerified `END_GAP_PX = 28.0`, `BLOCK_GAP_PX = 62.5`, and `ASSISTANT_META_HEIGHT_PX = 28.0`.";

export function buildSimulatedTurnEntries(turn: SimulatedTurn): {
  entries: TimelineEntry[];
  working: boolean;
} {
  const entries: TimelineEntry[] = [
    {
      kind: "user",
      id: `${turn.id}-u`,
      text: turn.prompt,
      createdAt: turn.createdAt,
      runId: turn.runId,
    },
  ];

  if (turn.optimisticSent) {
    return { entries, working: false };
  }

  if (turn.phase === "working") {
    return { entries, working: true };
  }

  const effectivePhase =
    turn.phase === "tools" && turn.kind === "thinking-only" ? "reasoning" : turn.phase;

  if (effectivePhase === "reasoning") {
    if (turn.subStep <= 0) {
      entries.push({
        kind: "thinking",
        id: `${turn.id}-th-1`,
        text: THOUGHT_1_PARTIAL,
        streaming: true,
        runId: turn.runId,
      });
    } else if (turn.subStep === 1) {
      entries.push({
        kind: "thinking",
        id: `${turn.id}-th-1`,
        text: THOUGHT_1_FULL,
        streaming: true,
        runId: turn.runId,
      });
    } else {
      entries.push(
        {
          kind: "thinking",
          id: `${turn.id}-th-1`,
          text: THOUGHT_1_FULL,
          streaming: false,
          durationMs: 1_800,
          runId: turn.runId,
        },
        {
          kind: "thinking",
          id: `${turn.id}-th-2`,
          text: turn.kind === "thinking-only" ? THOUGHT_2_THINKING : THOUGHT_2_TOOLS,
          streaming: true,
          runId: turn.runId,
        },
      );
    }
    return { entries, working: true };
  }

  if (effectivePhase === "tools") {
    entries.push({
      kind: "thinking",
      id: `${turn.id}-th-1`,
      text: THOUGHT_1_FULL,
      streaming: false,
      durationMs: 1_500,
      runId: turn.runId,
    });
    if (turn.subStep <= 0) {
      entries.push({
        kind: "tool",
        id: `${turn.id}-t-1`,
        toolKind: "read",
        title: "Read conn/apps/gpui/crates/conn-app/src/chat/cache.rs",
        detail: "Lines 871–900 & 1013–1015: placement of VirtualItem::Working",
        status: "running",
        runId: turn.runId,
      });
    } else if (turn.subStep === 1) {
      entries.push(
        {
          kind: "tool",
          id: `${turn.id}-t-1`,
          toolKind: "read",
          title: "Read conn/apps/gpui/crates/conn-app/src/chat/cache.rs",
          detail: "Lines 871–900 & 1013–1015: placement of VirtualItem::Working",
          status: "completed",
          durationMs: 1_100,
          runId: turn.runId,
        },
        {
          kind: "tool",
          id: `${turn.id}-t-2`,
          toolKind: "search",
          title: "Search FollowMode::Tail in chat/navigation.rs and thread_sync.rs",
          detail: "thread_sync.rs:329, 339 · mod.rs:590 · navigation.rs:353",
          status: "running",
          runId: turn.runId,
        },
      );
    } else {
      entries.push(
        {
          kind: "tool",
          id: `${turn.id}-t-1`,
          toolKind: "read",
          title: "Read conn/apps/gpui/crates/conn-app/src/chat/cache.rs",
          detail: "Lines 871–900 & 1013–1015: placement of VirtualItem::Working",
          status: "completed",
          durationMs: 1_100,
          runId: turn.runId,
        },
        {
          kind: "tool",
          id: `${turn.id}-t-2`,
          toolKind: "search",
          title: "Search FollowMode::Tail in chat/navigation.rs and thread_sync.rs",
          detail: "thread_sync.rs:329, 339 · mod.rs:590 · navigation.rs:353",
          status: "completed",
          durationMs: 900,
          runId: turn.runId,
        },
        {
          kind: "thinking",
          id: `${turn.id}-th-2`,
          text: THOUGHT_2_TOOLS,
          streaming: false,
          durationMs: 700,
          runId: turn.runId,
        },
        {
          kind: "tool",
          id: `${turn.id}-t-3`,
          toolKind: "command",
          title: "cargo test -p conn-app bottom_gap_tests",
          detail: "test chat::bottom_gap_tests::gap_holds_when_a_running_turn_ends ... ok",
          status: turn.subStep >= 3 ? "completed" : "running",
          durationMs: turn.subStep >= 3 ? 1_200 : undefined,
          runId: turn.runId,
        },
      );
    }
    return { entries, working: true };
  }

  // `streaming` or `done`: prior work group is settled (`streaming: false`, tools `completed`).
  if (turn.kind === "thinking-only") {
    entries.push(
      {
        kind: "thinking",
        id: `${turn.id}-th-1`,
        text: THOUGHT_1_FULL,
        streaming: false,
        durationMs: 1_900,
        runId: turn.runId,
      },
      {
        kind: "thinking",
        id: `${turn.id}-th-2`,
        text: THOUGHT_2_THINKING,
        streaming: false,
        durationMs: 1_400,
        runId: turn.runId,
      },
    );
  } else {
    entries.push(
      {
        kind: "thinking",
        id: `${turn.id}-th-1`,
        text: THOUGHT_1_FULL,
        streaming: false,
        durationMs: 1_500,
        runId: turn.runId,
      },
      {
        kind: "tool",
        id: `${turn.id}-t-1`,
        toolKind: "read",
        title: "Read conn/apps/gpui/crates/conn-app/src/chat/cache.rs",
        detail: "Lines 871–900 & 1013–1015: placement of VirtualItem::Working",
        status: "completed",
        durationMs: 1_100,
        runId: turn.runId,
      },
      {
        kind: "tool",
        id: `${turn.id}-t-2`,
        toolKind: "search",
        title: "Search FollowMode::Tail in chat/navigation.rs and thread_sync.rs",
        detail: "thread_sync.rs:329, 339 · mod.rs:590 · navigation.rs:353",
        status: "completed",
        durationMs: 900,
        runId: turn.runId,
      },
      {
        kind: "thinking",
        id: `${turn.id}-th-2`,
        text: THOUGHT_2_TOOLS,
        streaming: false,
        durationMs: 700,
        runId: turn.runId,
      },
      {
        kind: "tool",
        id: `${turn.id}-t-3`,
        toolKind: "command",
        title: "cargo test -p conn-app bottom_gap_tests",
        detail: "test chat::bottom_gap_tests::gap_holds_when_a_running_turn_ends ... ok",
        status: "completed",
        durationMs: 1_200,
        runId: turn.runId,
      },
    );
  }

  const chunks = REPLY_CHUNKS[turn.reply];
  if (turn.phase === "streaming") {
    const count = Math.max(1, Math.min(turn.chunkCount, chunks.length));
    entries.push({
      kind: "assistant",
      id: `${turn.id}-a`,
      markdown: chunks.slice(0, count).join(""),
      streaming: !turn.assistantSettledWhileWorking,
      createdAt: turn.createdAt,
      runId: turn.runId,
      status: turn.assistantSettledWhileWorking ? "completed" : "running",
    });
    return { entries, working: true };
  }

  entries.push({
    kind: "assistant",
    id: `${turn.id}-a`,
    markdown: chunks.join(""),
    streaming: false,
    createdAt: turn.createdAt,
    runId: turn.runId,
    status: "completed",
  });
  return { entries, working: false };
}

/** Static snapshot used when jumping directly to a phase via `LabInspector` or URL query. */
export function snapshotTurnForPhase(
  id: string,
  runId: string,
  prompt: string,
  createdAt: string,
  kind: TurnKind,
  reply: ReplySize,
  phase: Exclude<TurnPhase, "idle">,
): SimulatedTurn {
  const chunks = REPLY_CHUNKS[reply];
  const midChunks = Math.max(1, Math.ceil(chunks.length * 0.5));
  const normalized = phase === "tools" && kind === "thinking-only" ? "reasoning" : phase;
  switch (normalized) {
    case "working":
      return {
        id,
        runId,
        prompt,
        createdAt,
        kind,
        reply,
        phase: "working",
        optimisticSent: false,
        subStep: 0,
        chunkCount: 0,
        assistantSettledWhileWorking: false,
        elapsedMs: 1_000,
      };
    case "reasoning":
      return {
        id,
        runId,
        prompt,
        createdAt,
        kind,
        reply,
        phase: "reasoning",
        optimisticSent: false,
        subStep: 1,
        chunkCount: 0,
        assistantSettledWhileWorking: false,
        elapsedMs: 3_000,
      };
    case "tools":
      return {
        id,
        runId,
        prompt,
        createdAt,
        kind,
        reply,
        phase: "tools",
        optimisticSent: false,
        subStep: 1,
        chunkCount: 0,
        assistantSettledWhileWorking: false,
        elapsedMs: 5_000,
      };
    case "streaming":
      return {
        id,
        runId,
        prompt,
        createdAt,
        kind,
        reply,
        phase: "streaming",
        optimisticSent: false,
        subStep: 0,
        chunkCount: midChunks,
        assistantSettledWhileWorking: false,
        elapsedMs: 6_000,
      };
    case "done":
      return {
        id,
        runId,
        prompt,
        createdAt,
        kind,
        reply,
        phase: "done",
        optimisticSent: false,
        subStep: 0,
        chunkCount: chunks.length,
        assistantSettledWhileWorking: false,
        elapsedMs: kind === "with-tools" ? 5_400 : 3_300,
      };
  }
}
