// The Tasks board: search toolbar and Board settings menu, the insights strip, and horizontal
// lanes of task cards (native `panels/tasks/board.rs`, `TasksPanel.tsx`, `TaskCardButton.tsx`).

import { useEffect, useRef, useState } from "react";
import {
  ALL_LANES,
  type BoardLane,
  taskCardDetail,
  taskCardTimeLabel,
  taskProjectMonogram,
  tasksBoardLanes,
} from "@/lib/board";
import { INSIGHTS, INSIGHT_PERIODS, periodMenuLabel } from "@/lib/insights";
import { taskCardBlocker } from "@/lib/hub";
import type {
  BoardSettings,
  InsightId,
  InsightsPeriod,
  TaskInsights,
  TaskLane,
  TaskSummary,
} from "@/types";
import { InsightsStrip } from "./Insights";
import { IconButton, ProjectMonogram, StatusIndicator, Tooltip } from "./chrome";
import { Icon } from "./Icon";
import { pullRequestPresentation } from "@/lib/presentation";
import { taskDisplayStatus } from "@/lib/status";
import { useElementSize } from "@/lib/useElementSize";

/** Lane minimum width (`min-w-48`). */
const LANE_MIN_WIDTH_PX = 192;
/** Gap between lanes and outer board padding (`gap-2 p-2`). */
const LANE_GAP_PX = 8;
/** Lane corner radius (`rounded-xl`). */
const LANE_RADIUS_PX = 12;
/** Project monogram size on a task card (`size-4`). */
const CARD_PROJECT_ICON_PX = 16;
/** The toolbar's control height; the menu opens 4px under it. */
const CONTROL_HEIGHT_PX = 32;
/** The toolbar's control height on a touch host, and its menus' row height. */
const TOUCH_CONTROL_HEIGHT_PX = 40;

/** Where the panel runs: the Mac (and dev) host, or the iPhone's WebKit host. */
export type BoardPlatform = "desktop" | "mobile";

/**
 * How the lanes lay out. The desktop always keeps its side-by-side lanes (scrolling sideways when
 * the panel is narrow). On the iPhone the lanes stay side by side only while every shown lane fits
 * at its minimum width; narrower (a phone held upright, or a width not measured yet) shows one lane
 * at a time with a lane switcher.
 */
export function boardLayout(platform: BoardPlatform, width: number, laneCount: number): "lanes" | "single" {
  if (platform !== "mobile") return "lanes";
  const needed = laneCount * LANE_MIN_WIDTH_PX + Math.max(laneCount - 1, 0) * LANE_GAP_PX + 2 * LANE_GAP_PX;
  return width > 0 && width >= needed ? "lanes" : "single";
}

/**
 * The lane a one-lane view shows: the picked lane while it is shown, else In progress when it has
 * tasks, else the first lane with tasks, else the first lane.
 */
export function singleLaneFor(lanes: readonly BoardLane[], picked: TaskLane | null): BoardLane | null {
  if (picked) {
    const lane = lanes.find((l) => l.id === picked);
    if (lane) return lane;
  }
  return (
    lanes.find((l) => l.id === "in_progress" && l.tasks.length > 0) ??
    lanes.find((l) => l.tasks.length > 0) ??
    lanes[0] ??
    null
  );
}

export interface BoardProps {
  /** The host; `mobile` lays out for a phone. Defaults to `desktop`. */
  platform?: BoardPlatform;
  /** Reads the board again now (the iPhone toolbar's refresh; it has no live event stream). */
  onRefresh?: () => void;
  tasks: readonly TaskSummary[];
  insights: TaskInsights | null;
  query: string;
  settings: BoardSettings;
  settingsOpen: boolean;
  expandedInsight: InsightId | null;
  nowMs: number;
  onQueryChange: (query: string) => void;
  onToggleSettings: () => void;
  onToggleLane: (lane: TaskLane) => void;
  onToggleInsight: (id: InsightId) => void;
  onSetPeriod: (period: InsightsPeriod) => void;
  onExpandInsight: (id: InsightId | null) => void;
  onOpenTask: (taskId: number) => void;
  onOpenPullRequest: (url: string) => void;
}

export function Board(props: BoardProps) {
  const platform = props.platform ?? "desktop";
  const searching = props.query.trim() !== "";
  const lanes = tasksBoardLanes(props.tasks, props.query, props.settings.hiddenLanes);
  const [boardRef, size] = useElementSize<HTMLDivElement>();
  const [pickedLane, setPickedLane] = useState<TaskLane | null>(null);
  const layout = boardLayout(platform, size.width, lanes.length);
  const minLanesWidth = lanes.length * LANE_MIN_WIDTH_PX + Math.max(lanes.length - 1, 0) * LANE_GAP_PX;
  const single = layout === "single" ? singleLaneFor(lanes, pickedLane) : null;
  return (
    <div ref={boardRef} data-board-layout={layout} className="flex min-h-0 w-full flex-1 flex-col">
      <BoardToolbar {...props} />
      <div aria-label="Task board" role="region" className="flex min-h-0 w-full flex-1 flex-col overflow-y-auto">
        <InsightsStrip
          insights={props.insights}
          period={props.settings.insightPeriod}
          searching={searching}
          hidden={props.settings.hiddenInsights}
          expanded={props.expandedInsight}
          onExpand={props.onExpandInsight}
        />
        {layout === "single" ? (
          <div aria-label="Task lanes" role="group" className="flex min-h-[256px] w-full flex-1 flex-col">
            <LaneSwitcher
              lanes={lanes}
              selected={single?.id ?? null}
              searching={searching}
              onSelect={setPickedLane}
            />
            {single ? (
              <div
                role="tabpanel"
                id={`lane-panel-${single.id}`}
                aria-labelledby={`lane-tab-${single.id}`}
                className="flex min-h-0 w-full flex-1 flex-col"
                style={{ padding: LANE_GAP_PX, paddingTop: 0 }}
              >
                <Lane
                  lane={single}
                  searching={searching}
                  nowMs={props.nowMs}
                  fill
                  onOpenTask={props.onOpenTask}
                  onOpenPullRequest={props.onOpenPullRequest}
                />
              </div>
            ) : null}
          </div>
        ) : (
          <div
            aria-label="Task lanes"
            role="group"
            className="flex min-h-[256px] w-full flex-1 overflow-x-auto"
            style={{ padding: LANE_GAP_PX }}
          >
            <div className="flex min-h-[256px] w-full flex-1 items-stretch" style={{ minWidth: minLanesWidth, gap: LANE_GAP_PX }}>
              {lanes.map((lane) => (
                <Lane
                  key={lane.id}
                  lane={lane}
                  searching={searching}
                  nowMs={props.nowMs}
                  onOpenTask={props.onOpenTask}
                  onOpenPullRequest={props.onOpenPullRequest}
                />
              ))}
            </div>
          </div>
        )}
      </div>
    </div>
  );
}

/** The one-lane view's lane picker: one touch-sized tab per shown lane, with its count. */
function LaneSwitcher({
  lanes,
  selected,
  searching,
  onSelect,
}: {
  lanes: readonly BoardLane[];
  selected: TaskLane | null;
  searching: boolean;
  onSelect: (lane: TaskLane) => void;
}) {
  return (
    <div
      role="tablist"
      aria-label="Lanes"
      className="flex w-full shrink-0 gap-[6px] overflow-x-auto"
      style={{ padding: LANE_GAP_PX }}
    >
      {lanes.map((lane) => {
        const isSelected = lane.id === selected;
        const count = searching ? `${lane.tasks.length}/${lane.total}` : String(lane.tasks.length);
        return (
          <button
            key={lane.id}
            id={`lane-tab-${lane.id}`}
            type="button"
            role="tab"
            aria-selected={isSelected}
            aria-controls={isSelected ? `lane-panel-${lane.id}` : undefined}
            onClick={() => onSelect(lane.id)}
            className={`flex shrink-0 cursor-pointer items-center gap-[6px] rounded-full border px-[14px] text-[14px] leading-[20px] ${
              isSelected
                ? "border-shell-divider-header bg-shell-highlight text-foreground"
                : "border-shell-divider bg-shell-control text-muted-foreground"
            }`}
            style={{ minHeight: TOUCH_CONTROL_HEIGHT_PX - 4 }}
          >
            <span className="font-medium">{lane.label}</span>
            <span className="text-muted-foreground">{count}</span>
          </button>
        );
      })}
    </div>
  );
}

/** Search field + Board settings pill (`BoardToolbar`). */
function BoardToolbar(props: BoardProps) {
  const inputRef = useRef<HTMLInputElement | null>(null);
  const touch = props.platform === "mobile";
  const controlHeight = touch ? TOUCH_CONTROL_HEIGHT_PX : CONTROL_HEIGHT_PX;
  return (
    <div
      role="toolbar"
      aria-label="Tasks toolbar"
      className="flex w-full shrink-0 items-center gap-[8px] border-b border-shell-divider p-[8px]"
    >
      <div
        style={{ height: controlHeight }}
        className="flex min-w-0 flex-1 items-center gap-[6px] rounded-full border border-shell-divider-header bg-shell-field pr-[6px] pl-[10px] text-ui hover:bg-shell-control"
        onMouseDown={(event) => {
          if (event.target !== inputRef.current) {
            event.preventDefault();
            inputRef.current?.focus();
          }
        }}
      >
        <Icon name="search" size={16} style={{ color: "color-mix(in srgb, var(--muted-foreground) 50%, transparent)" }} />
        <input
          ref={inputRef}
          type="text"
          aria-label="Search tasks"
          placeholder="Search tasks"
          value={props.query}
          spellCheck={false}
          autoComplete="off"
          onChange={(event) => props.onQueryChange(event.target.value)}
          onKeyDown={(event) => {
            if (event.key === "Escape" && props.query) {
              event.stopPropagation();
              props.onQueryChange("");
            }
          }}
          className="h-full min-w-0 flex-1 bg-transparent text-ui text-foreground outline-none placeholder:text-muted-foreground focus-visible:outline-none"
        />
        {props.query ? <IconButton icon="close" label="Clear search" onClick={() => props.onQueryChange("")} /> : null}
      </div>
      {props.onRefresh ? (
        <button
          type="button"
          aria-label="Refresh tasks"
          onClick={props.onRefresh}
          style={{ width: controlHeight, height: controlHeight }}
          className="flex shrink-0 cursor-pointer items-center justify-center rounded-full border border-shell-divider-header bg-shell-control text-muted-foreground hover:bg-shell-highlight"
        >
          <Icon name="refresh" size={16} />
        </button>
      ) : null}
      <div className="relative shrink-0" onMouseDown={(event) => event.stopPropagation()}>
        <Tooltip text="Board settings">
          <button
            type="button"
            aria-label="Board settings"
            aria-expanded={props.settingsOpen}
            aria-haspopup="menu"
            onClick={props.onToggleSettings}
            style={{ width: controlHeight, height: controlHeight }}
            className={`flex cursor-pointer items-center justify-center rounded-full border border-shell-divider-header hover:bg-shell-highlight ${
              props.settingsOpen ? "bg-shell-highlight text-foreground" : "bg-shell-control text-muted-foreground"
            }`}
          >
            <Icon name="adjust" size={16} />
          </button>
        </Tooltip>
        {props.settingsOpen ? <SettingsMenu {...props} /> : null}
      </div>
    </div>
  );
}

function MenuGroupLabel({ children }: { children: string }) {
  return <div className="px-[8px] py-[4px] text-[12px] leading-[16px] font-medium text-muted-foreground">{children}</div>;
}

function MenuSeparator() {
  return <div role="separator" className="-mx-[4px] my-[4px] h-px" style={{ background: "color-mix(in srgb, var(--foreground) 8%, transparent)" }} />;
}

function MenuCheckRow({
  label,
  checked,
  disabled = false,
  touch = false,
  role,
  onPress,
}: {
  label: string;
  checked: boolean;
  disabled?: boolean;
  touch?: boolean;
  role: "menuitemcheckbox" | "menuitemradio";
  onPress: () => void;
}) {
  return (
    <button
      type="button"
      role={role}
      aria-checked={checked}
      aria-disabled={disabled || undefined}
      disabled={disabled}
      style={touch ? { minHeight: TOUCH_CONTROL_HEIGHT_PX } : undefined}
      onClick={(event) => {
        event.stopPropagation();
        if (!disabled) onPress();
      }}
      className={`flex min-h-[28px] w-full items-center gap-[8px] rounded-[5px] px-[8px] py-[4px] text-left text-[13px] leading-[20px] text-foreground ${
        disabled ? "opacity-50" : "cursor-pointer hover:bg-shell-highlight"
      }`}
    >
      <span className="min-w-0 flex-1 truncate">{label}</span>
      <span className="flex size-[16px] shrink-0 items-center justify-center">{checked ? <Icon name="check" size={14} /> : null}</span>
    </button>
  );
}

/** Right-aligned `dropdown-glass` Board settings menu: Lanes, Insights, Insights period. */
function SettingsMenu(props: BoardProps) {
  const menuRef = useRef<HTMLDivElement | null>(null);
  useEffect(() => {
    menuRef.current?.querySelector<HTMLButtonElement>("button:not([disabled])")?.focus({ preventScroll: true });
  }, []);
  const hiddenCount = props.settings.hiddenLanes.length;
  const touch = props.platform === "mobile";
  return (
    <div
      ref={menuRef}
      role="menu"
      aria-label="Board settings menu"
      className="absolute right-0 z-30 flex w-[200px] flex-col overflow-y-auto rounded-[10px] bg-popover p-[4px] text-popover-foreground"
      style={{
        top: (touch ? TOUCH_CONTROL_HEIGHT_PX : CONTROL_HEIGHT_PX) + 4,
        maxHeight: "min(520px, calc(100vh - 52px))",
        border: "1px solid color-mix(in srgb, var(--foreground) 8%, transparent)",
        boxShadow: "var(--tasks-menu-shadow)",
      }}
    >
      <MenuGroupLabel>Lanes</MenuGroupLabel>
      {ALL_LANES.map((lane) => {
        const shown = !props.settings.hiddenLanes.includes(lane.id);
        return (
          <MenuCheckRow
            key={lane.id}
            touch={touch}
            role="menuitemcheckbox"
            label={lane.label}
            checked={shown}
            // The last lane on stays on.
            disabled={shown && hiddenCount === ALL_LANES.length - 1}
            onPress={() => props.onToggleLane(lane.id)}
          />
        );
      })}
      <MenuSeparator />
      <MenuGroupLabel>Insights</MenuGroupLabel>
      {INSIGHTS.map((spec) => (
        <MenuCheckRow
          key={spec.id}
          touch={touch}
          role="menuitemcheckbox"
          label={spec.label}
          checked={!props.settings.hiddenInsights.includes(spec.id)}
          onPress={() => props.onToggleInsight(spec.id)}
        />
      ))}
      <MenuSeparator />
      <MenuGroupLabel>Insights period</MenuGroupLabel>
      {INSIGHT_PERIODS.map((period) => (
        <MenuCheckRow
          key={period}
          touch={touch}
          role="menuitemradio"
          label={periodMenuLabel(period)}
          checked={props.settings.insightPeriod === period}
          onPress={() => props.onSetPeriod(period)}
        />
      ))}
    </div>
  );
}

/** One lane column (`Backlog`, `To do`, `In progress`, `Done`). */
function Lane({
  lane,
  searching,
  nowMs,
  fill = false,
  onOpenTask,
  onOpenPullRequest,
}: {
  lane: BoardLane;
  searching: boolean;
  nowMs: number;
  /** Fills the width (the one-lane view) instead of sharing it at a minimum width. */
  fill?: boolean;
  onOpenTask: (taskId: number) => void;
  onOpenPullRequest: (url: string) => void;
}) {
  const count = searching ? `${lane.tasks.length} of ${lane.total}` : String(lane.tasks.length);
  return (
    <section
      aria-label={lane.label}
      className="flex min-h-0 flex-col bg-tasks-lane p-[6px]"
      style={
        fill
          ? { width: "100%", flex: "1 1 auto", borderRadius: LANE_RADIUS_PX }
          : { minWidth: LANE_MIN_WIDTH_PX, flex: "1 1 0px", borderRadius: LANE_RADIUS_PX }
      }
    >
      <header className="flex h-[28px] w-full shrink-0 items-center justify-between px-[8px] text-[13px] leading-[20px] text-muted-foreground">
        <span className="font-medium">{lane.label}</span>
        <span>{count}</span>
      </header>
      <div role="list" aria-label={`${lane.label} tasks`} className="flex min-h-0 w-full flex-1 flex-col gap-[6px] overflow-y-auto">
        {lane.tasks.length === 0 ? (
          <div className="flex w-full justify-center px-[4px] py-[10px] text-[12px] leading-[16px] text-muted-foreground">
            {searching && lane.total > 0 ? "No matches" : "Nothing here"}
          </div>
        ) : (
          lane.tasks.map((task) => (
            <TaskCard key={task.id} task={task} nowMs={nowMs} onOpen={onOpenTask} onOpenPullRequest={onOpenPullRequest} />
          ))
        )}
      </div>
    </section>
  );
}

/** One task card (`TaskCardButton.tsx`). */
function TaskCard({
  task,
  nowMs,
  onOpen,
  onOpenPullRequest,
}: {
  task: TaskSummary;
  nowMs: number;
  onOpen: (taskId: number) => void;
  onOpenPullRequest: (url: string) => void;
}) {
  const detail = taskCardDetail(task);
  const blocker = taskCardBlocker(task);
  const time = taskCardTimeLabel(task, nowMs);
  const monogram = taskProjectMonogram(task.project);
  const status = taskDisplayStatus(task);
  const pr = task.pull_request ?? null;
  const prLook = pr ? pullRequestPresentation(pr.state) : null;
  const hasFooter = detail !== "" || pr !== null;
  return (
      <div
        role="listitem"
        aria-label={`Task #${task.id}: ${task.title} (${status.label})`}
        tabIndex={0}
        onClick={() => onOpen(task.id)}
        onKeyDown={(event) => {
          if (event.key === "Enter" || event.key === " ") {
            event.preventDefault();
            onOpen(task.id);
          }
        }}
        className="flex w-full shrink-0 cursor-pointer flex-col gap-[6px] rounded-[8px] bg-tasks-card px-[10px] py-[8px] hover:bg-tasks-card-hover"
      >
        <div className="flex w-full items-center gap-[6px] text-[12px] leading-[16px]">
          <StatusIndicator status={status} ring="var(--tasks-card)">
            <ProjectMonogram text={monogram.letter} color={monogram.color} size={CARD_PROJECT_ICON_PX} />
          </StatusIndicator>
          <span className="min-w-0 flex-1 truncate text-muted-foreground">#{task.id}</span>
          <span className="sr-only">{status.label}</span>
          <span className="shrink-0" style={{ color: "color-mix(in srgb, var(--muted-foreground) 80%, transparent)" }}>
            {time}
          </span>
        </div>
        <div className="w-full text-[14px] leading-[20px] text-foreground [overflow-wrap:anywhere]">{task.title}</div>
        {blocker ? (
          <div
            data-card-blocker=""
            title={blocker}
            className="w-full truncate text-[12px] leading-[16px]"
            style={{ color: "color-mix(in srgb, var(--foreground) 75%, transparent)" }}
          >
            {blocker}
          </div>
        ) : null}
        {hasFooter ? (
          <div className="flex w-full items-center gap-[8px] text-[12px] leading-[16px] text-muted-foreground">
            <span className="min-w-0 flex-1 truncate">{detail}</span>
            {pr && prLook ? (
              <button
                type="button"
                aria-label={`Open pull request #${pr.number}`}
                onMouseDown={(event) => event.stopPropagation()}
                onClick={(event) => {
                  event.stopPropagation();
                  onOpenPullRequest(pr.url);
                }}
                onKeyDown={(event) => event.stopPropagation()}
                className="flex shrink-0 cursor-pointer items-center gap-[4px] rounded-[4px] text-[13px] leading-[16px]"
                style={{ color: prLook.color }}
              >
                <Icon name={prLook.icon} size={14} />#{pr.number}
              </button>
            ) : null}
          </div>
        ) : null}
      </div>
  );
}
