import {
  type KeyboardEvent,
  type ReactNode,
  type RefObject,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import { createPortal } from "react-dom";
import { formatDiffCount, formatRelativeTime } from "@/lib/linkedItems";
import {
  type IconName,
  MINUS_SIGN,
  checksLabel,
  conflictPill,
  pullRequestStatus,
  reviewPill,
  watchLabel,
} from "@/lib/presentation";
import type { BreakdownState, PullRequestListLine } from "@/types";
import { IconButton, Pill, StatusMark, Tooltip } from "./chrome";
import { Icon } from "./Icon";
import { MetaDot, RowShell, RowTrailing } from "./rows";

/** Each stack layer steps in 16px, up to four layers deep. */
const STACK_INDENT_PX = 16;
const STACK_MAX_DEPTH = 4;

export interface PullRequestRowProps {
  line: PullRequestListLine;
  index: number;
  nowMs: number;
  /** The thread project's `owner/repo`; rows name their repository only when it differs. */
  projectRepository: string | null;
  canWatch: boolean;
  canUnlink: boolean;
  menuOpen: boolean;
  copied: boolean;
  breakdownOpen: boolean;
  breakdown: BreakdownState | undefined;
  onOpen: () => void;
  onToggleWatch: () => void;
  onToggleMenu: () => void;
  onCloseMenu: () => void;
  onOpenExternal: () => void;
  onCopyUrl: () => void;
  onUnlink: () => void;
  onToggleBreakdown: () => void;
}

/**
 * A linked pull request: the status glyph and 14/20 title on the 20px rail with the diff stat at
 * the end, then a 13/18 metadata line under the title. Hovering or focusing the row shows its
 * actions in place of the age.
 */
export function PullRequestRow(props: PullRequestRowProps) {
  const { line, nowMs } = props;
  const { link, depth, stack } = line;
  const snap = link.snapshot ?? null;
  const status = pullRequestStatus(snap);
  const title = snap?.title || `${link.repository}#${link.number}`;
  const isOpen = !snap || snap.state === "open";
  const watching = Boolean(link.watch);
  const updatedRel = formatRelativeTime(snap?.updatedAt ?? snap?.syncedAt ?? link.linkedAt, nowMs);
  const checks = checksLabel(snap?.checksState);
  const review = reviewPill(snap?.reviewDecision);
  const conflict = conflictPill(snap);
  const hasDiff = Boolean(snap && (snap.additions != null || snap.deletions != null));
  const additions = formatDiffCount(snap?.additions ?? 0);
  const deletions = formatDiffCount(snap?.deletions ?? 0);
  const branches = snap?.headBranch ? `${snap.headBranch} → ${snap.baseBranch}` : null;
  const reference = `${link.repository}#${link.number}`;
  const showRepository =
    !props.projectRepository ||
    props.projectRepository.trim().toLowerCase() !== link.repository.trim().toLowerCase();
  const hasPills = Boolean(review || conflict || stack || watching);
  const moreRef = useRef<HTMLButtonElement | null>(null);
  const showWatch = props.canWatch && isOpen;

  return (
    <li
      style={{
        marginInlineStart: depth > 0 ? Math.min(depth, STACK_MAX_DEPTH) * STACK_INDENT_PX : undefined,
      }}
    >
      <RowShell
        id={`linked-items.pr.${props.index}`}
        active={props.menuOpen || props.copied}
        openLabel={`Open #${link.number}: ${title}`}
        openTooltip={`${title}\n${branches ? `${reference} · ${branches}` : reference}`}
        onOpen={props.onOpen}
        lead={<StatusMark status={status} />}
        title={title}
        aside={
          hasDiff ? (
            <Tooltip text="Change breakdown">
              <button
                type="button"
                aria-expanded={props.breakdownOpen}
                aria-label={`Change breakdown for #${link.number}, ${additions} added, ${deletions} deleted`}
                onClick={props.onToggleBreakdown}
                className="relative z-[1] -mx-1 flex shrink-0 cursor-pointer gap-1 rounded-[4px] px-1 text-ui tabular-nums hover:bg-row-selected aria-expanded:bg-row-selected"
              >
                <span style={{ color: "var(--pr-added)" }}>+{additions}</span>
                <span style={{ color: "var(--pr-removed)" }}>
                  {MINUS_SIGN}
                  {deletions}
                </span>
              </button>
            </Tooltip>
          ) : null
        }
        meta={
          <>
            <span className="shrink-0">#{link.number}</span>
            {showRepository ? (
              <>
                <MetaDot />
                <span className="min-w-0 truncate">{link.repository}</span>
              </>
            ) : null}
            {snap?.author?.login ? (
              <>
                <MetaDot />
                <span className="min-w-0 truncate">@{snap.author.login}</span>
              </>
            ) : null}
            {checks ? (
              <>
                <MetaDot />
                <span className="shrink-0">{checks}</span>
              </>
            ) : null}
          </>
        }
        pills={
          hasPills ? (
            <>
              {review ? <Pill spec={review} /> : null}
              {conflict ? <Pill spec={conflict} /> : null}
              {stack ? (
                <Pill spec={{ label: `Stack · ${stack.size}`, tone: "muted", icon: "layers" }} />
              ) : null}
              {watching ? (
                <Pill spec={{ label: watchLabel(link.watch), tone: "info", icon: "show" }} />
              ) : null}
            </>
          ) : null
        }
        trailing={
          <RowTrailing
            age={updatedRel}
            forceActions={props.menuOpen || props.copied}
            actions={
              <>
                {props.copied ? (
                  <span
                    role="status"
                    className="flex h-6 items-center gap-1 rounded-full px-2 text-xs"
                    style={{
                      background: "color-mix(in srgb, var(--status-success) 14%, transparent)",
                      color: "var(--success-foreground)",
                    }}
                  >
                    <Icon name="check" size={12} />
                    Copied
                  </span>
                ) : null}
                {showWatch ? (
                  <IconButton
                    icon="show"
                    label={watching ? "Stop watching pull request" : "Watch pull request"}
                    aria-pressed={watching}
                    onClick={props.onToggleWatch}
                    className={watching ? "text-info-foreground hover:text-info-foreground" : undefined}
                  />
                ) : null}
                <IconButton
                  ref={moreRef}
                  icon="more-horizontal"
                  label="More actions"
                  aria-haspopup="menu"
                  aria-expanded={props.menuOpen}
                  onClick={props.onToggleMenu}
                />
                {props.menuOpen ? (
                  <RowMenu anchor={moreRef} label={`Actions for #${link.number}`} onClose={props.onCloseMenu}>
                    <MenuItem icon="external-link" onSelect={props.onOpenExternal}>
                      Open in browser
                    </MenuItem>
                    <MenuItem icon="copy" onSelect={props.onCopyUrl}>
                      Copy URL
                    </MenuItem>
                    {props.canUnlink ? (
                      <>
                        <div role="separator" className="mx-2 my-1 h-px bg-foreground/8" />
                        <MenuItem icon="unlink" destructive onSelect={props.onUnlink}>
                          {link.source === "stack" ? "Dismiss from thread" : "Unlink pull request"}
                        </MenuItem>
                      </>
                    ) : null}
                  </RowMenu>
                ) : null}
              </>
            }
          />
        }
        below={
          props.breakdownOpen ? <BreakdownPanel state={props.breakdown} /> : null
        }
      />
    </li>
  );
}

/** The change breakdown under a pull request's metadata, aligned with its title. */
function BreakdownPanel({ state }: { state: BreakdownState | undefined }) {
  const slices =
    state?.kind === "ready" && state.data
      ? (
          [
            ["Code", state.data.code],
            ["Tests", state.data.tests],
            ["Mocks", state.data.mocks],
            ["Generated", state.data.generated],
            ...(state.data.docs ? [["Docs", state.data.docs] as const] : []),
          ] as const
        ).filter(([, slice]) => slice.additions > 0 || slice.deletions > 0)
      : [];
  return (
    <div
      role="region"
      aria-label="Change breakdown"
      className="relative z-[1] col-span-full ms-7 mt-1 rounded-lg border border-shell-divider bg-shell-control px-3 py-2 text-ui leading-[18px]"
    >
      {!state || state.kind === "loading" ? (
        <span className="flex items-center gap-2 text-muted-foreground">
          <Icon name="spinner" size={14} className="li-spin" />
          Loading change breakdown…
        </span>
      ) : null}
      {state?.kind === "error" ? (
        <span style={{ color: "var(--destructive-foreground)" }}>{state.message}</span>
      ) : null}
      {state?.kind === "ready" && slices.length > 0 ? (
        <dl className="m-0 grid grid-cols-[minmax(0,1fr)_auto_auto] gap-x-3 gap-y-1 tabular-nums">
          {slices.map(([label, slice]) => (
            <div key={label} className="contents">
              <dt className="text-muted-foreground">{label}</dt>
              <dd className="m-0 text-right" style={{ color: "var(--pr-added)" }}>
                +{formatDiffCount(slice.additions)}
              </dd>
              <dd className="m-0 text-right" style={{ color: "var(--pr-removed)" }}>
                {MINUS_SIGN}
                {formatDiffCount(slice.deletions)}
              </dd>
            </div>
          ))}
        </dl>
      ) : null}
      {state?.kind === "ready" && slices.length === 0 ? (
        <span className="text-muted-foreground">No breakdown available.</span>
      ) : null}
    </div>
  );
}

/** Menu gap under (or over) its trigger, and the room kept from the window edge. */
const MENU_GAP_PX = 4;
const MENU_EDGE_PX = 8;

/**
 * `dropdown-glass`: a 12px-radius popover with a 4px inset and 28px rows on an 8px radius, placed
 * under its trigger (over it when there is no room) and end-aligned. Focus starts on the first
 * row; arrows move between rows.
 */
function RowMenu({
  anchor,
  label,
  onClose,
  children,
}: {
  anchor: RefObject<HTMLButtonElement | null>;
  label: string;
  onClose: () => void;
  children: ReactNode;
}) {
  const ref = useRef<HTMLDivElement | null>(null);
  const [pos, setPos] = useState<{ top: number; right: number } | null>(null);

  useLayoutEffect(() => {
    const trigger = anchor.current;
    const menu = ref.current;
    if (!trigger || !menu) return;
    const rect = trigger.getBoundingClientRect();
    const height = menu.offsetHeight;
    const below = rect.bottom + MENU_GAP_PX;
    const above = rect.top - MENU_GAP_PX - height;
    const top =
      below + height > window.innerHeight - MENU_EDGE_PX && above >= MENU_EDGE_PX ? above : below;
    setPos({ top, right: Math.max(MENU_EDGE_PX, window.innerWidth - rect.right) });
  }, [anchor]);

  const onCloseRef = useRef(onClose);
  useLayoutEffect(() => {
    onCloseRef.current = onClose;
  }, [onClose]);

  // Once per opening: focus the first row, close on resize, and give focus back on close.
  useEffect(() => {
    const menu = ref.current;
    menu?.querySelector<HTMLButtonElement>('[role="menuitem"]')?.focus({ preventScroll: true });
    const trigger = anchor.current;
    const close = () => onCloseRef.current();
    window.addEventListener("resize", close);
    return () => {
      window.removeEventListener("resize", close);
      // Return focus to the trigger when the menu took it with it (Escape, or a chosen row).
      if (document.activeElement === document.body || menu?.contains(document.activeElement)) {
        trigger?.focus({ preventScroll: true });
      }
    };
  }, [anchor]);

  const onKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    if (event.key !== "ArrowDown" && event.key !== "ArrowUp" && event.key !== "Home" && event.key !== "End") {
      return;
    }
    event.preventDefault();
    const items = Array.from(
      ref.current?.querySelectorAll<HTMLButtonElement>('[role="menuitem"]') ?? [],
    );
    if (items.length === 0) return;
    const current = items.indexOf(document.activeElement as HTMLButtonElement);
    const next =
      event.key === "Home"
        ? 0
        : event.key === "End"
          ? items.length - 1
          : (current + (event.key === "ArrowDown" ? 1 : -1) + items.length) % items.length;
    items[next]?.focus();
  };

  return createPortal(
    <div
      ref={ref}
      role="menu"
      aria-label={label}
      onKeyDown={onKeyDown}
      className="fixed z-40 flex w-[200px] flex-col rounded-xl border border-foreground/8 bg-popover p-1 text-popover-foreground"
      // Off-screen, not hidden, until measured: a hidden menu could not take focus.
      style={{
        top: pos?.top ?? -9999,
        right: pos?.right ?? 0,
        boxShadow: "var(--menu-shadow)",
      }}
    >
      {children}
    </div>,
    document.body,
  );
}

function MenuItem({
  icon,
  destructive = false,
  onSelect,
  children,
}: {
  icon: IconName;
  destructive?: boolean;
  onSelect: () => void;
  children: ReactNode;
}) {
  return (
    <button
      type="button"
      role="menuitem"
      onClick={onSelect}
      className="flex h-7 w-full shrink-0 cursor-pointer items-center gap-2 rounded-lg px-2 text-left text-ui hover:bg-shell-highlight focus-visible:bg-shell-highlight focus-visible:outline-none"
      style={destructive ? { color: "var(--destructive-foreground)" } : undefined}
    >
      <Icon
        name={icon}
        size={14}
        className={destructive ? undefined : "text-muted-foreground"}
      />
      <span className="min-w-0 flex-1 truncate">{children}</span>
    </button>
  );
}
