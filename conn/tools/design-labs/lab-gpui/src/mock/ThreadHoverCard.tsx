import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
  type RefObject,
} from "react";
import { observeResize } from "../../../lab-shared/observeResize";
import type { Thread } from "./fixtures";
import { Icon } from "./Icon";
import {
  BRANCH_CHAR_BUDGET,
  CLOSE_DELAY_MS,
  OPEN_DELAY_MS,
  ThreadHoverState,
  cardHeight,
  cardOrigin,
  fittingPrLines,
  hoverCardModel,
  hoverErrorLabel,
  middleTruncate,
  providerIconName,
  type PullRequestStateKind,
  type RowRect,
} from "./threadHoverCardState";
import "./ThreadHoverCard.css";

interface ThreadHoverCardProps {
  threads: readonly Thread[];
  threadListRef: RefObject<HTMLDivElement | null>;
  activeThreadId: string;
  sidebarOpen: boolean;
  /** Suppresses normal hover opening (menus, popovers, dialogs, settings, resize drags). */
  suppressed: boolean;
  /** Suppresses the pinned preview (e.g. Settings modal or collapsed sidebar). */
  pinnedSuppressed: boolean;
  /** Inspector `Pin hover card` toggle: keeps the active row's card open without hover. */
  pinned: boolean;
  /** Changing this value dismisses any active/pending hover card and clears the instant window. */
  dismissKey: string;
  renderProjectIcon: (thread: Thread) => ReactNode;
}

const ROW_SELECTOR = "[data-hover-thread-id]";
const OPEN_OVERLAY_SELECTOR =
  '.desktop .menu, .desktop .model-picker, .desktop [popover="auto"]:popover-open, .desktop dialog[open]';

function findRow(target: EventTarget | null): HTMLElement | null {
  return target instanceof Element ? target.closest<HTMLElement>(ROW_SELECTOR) : null;
}

function escapeAttr(value: string): string {
  return typeof CSS !== "undefined" && typeof CSS.escape === "function"
    ? CSS.escape(value)
    : value.replace(/["\\]/g, "\\$&");
}

function hasOpenOverlay(): boolean {
  return document.querySelector(OPEN_OVERLAY_SELECTOR) !== null;
}

function prIconName(state: PullRequestStateKind | null): string {
  switch (state) {
    case "draft":
      return "pull-request-draft";
    case "closed":
      return "pull-request-closed";
    case "merged":
      return "merge";
    case "open":
    default:
      return "pull-request";
  }
}

function showManualPopover(el: HTMLDivElement): void {
  if (typeof el.showPopover === "function" && !el.matches(":popover-open")) {
    el.showPopover();
  }
}

function hideManualPopover(el: HTMLDivElement): void {
  if (typeof el.hidePopover === "function" && el.matches(":popover-open")) {
    el.hidePopover();
  }
}

/**
 * Faithful top-layer replica of Conn Desktop's sidebar `ThreadHoverCard` flyout
 * (`conn/apps/gpui/crates/conn-app/src/sidebar/hover_card.rs`).
 */
export function ThreadHoverCard({
  threads,
  threadListRef,
  activeThreadId,
  sidebarOpen,
  suppressed,
  pinnedSuppressed,
  pinned,
  dismissKey,
  renderProjectIcon,
}: ThreadHoverCardProps) {
  const cardRef = useRef<HTMLDivElement>(null);
  const machineRef = useRef<ThreadHoverState | null>(null);
  if (!machineRef.current) machineRef.current = new ThreadHoverState();

  const openTimerRef = useRef<number | null>(null);
  const closeTimerRef = useRef<number | null>(null);
  const pinnedRef = useRef(pinned);
  pinnedRef.current = pinned;
  const suppressedRef = useRef(suppressed);
  suppressedRef.current = suppressed;
  const lastScrolledPinKeyRef = useRef<string | null>(null);

  const [hoveredId, setHoveredId] = useState<string | null>(null);
  const [prLimit, setPrLimit] = useState<{ threadId: string; count: number } | null>(null);
  const [resolvedPinId, setResolvedPinId] = useState<string | null>(null);
  const [positionVersion, setPositionVersion] = useState(0);

  const threadsById = useMemo(() => {
    const map = new Map<string, Thread>();
    for (const item of threads) map.set(item.id, item);
    return map;
  }, [threads]);

  const clearTimers = useCallback(() => {
    if (openTimerRef.current !== null) {
      window.clearTimeout(openTimerRef.current);
      openTimerRef.current = null;
    }
    if (closeTimerRef.current !== null) {
      window.clearTimeout(closeTimerRef.current);
      closeTimerRef.current = null;
    }
  }, []);

  const dismiss = useCallback(() => {
    clearTimers();
    const machine = machineRef.current!;
    if (machine.dismiss()) {
      setHoveredId(null);
    }
  }, [clearTimers]);

  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- sync external suppression state into the hover machine
  useEffect(() => {
    const machine = machineRef.current!;
    if (suppressed) {
      clearTimers();
      if (machine.setSuppressed(true)) setHoveredId(null);
    } else {
      machine.setSuppressed(false);
    }
  }, [suppressed, clearTimers]);

  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- dismiss hover card on thread/route/filter navigation
  useEffect(() => {
    dismiss();
  }, [dismissKey, dismiss]);

  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- reset transient hover state when toggling pin mode
  useEffect(() => {
    if (!pinned) {
      lastScrolledPinKeyRef.current = null;
      setResolvedPinId(null);
      dismiss();
    }
  }, [pinned, dismiss]);

  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- attach delegated hover/dismiss listeners to `.thread-list`
  useEffect(() => {
    const list = sidebarOpen ? threadListRef.current : null;
    if (!list) return;
    const machine = machineRef.current!;

    function onPointerOver(event: PointerEvent) {
      if (pinnedRef.current || event.pointerType === "touch") return;
      const row = findRow(event.target);
      if (!row || row === findRow(event.relatedTarget)) return;
      const id = row.dataset.hoverThreadId;
      if (!id) return;
      if (suppressedRef.current || hasOpenOverlay()) {
        dismiss();
        return;
      }
      if (closeTimerRef.current !== null) {
        window.clearTimeout(closeTimerRef.current);
        closeTimerRef.current = null;
      }
      const entered = machine.enter(id, performance.now());
      if (entered.kind === "shown") {
        if (openTimerRef.current !== null) {
          window.clearTimeout(openTimerRef.current);
          openTimerRef.current = null;
        }
        setHoveredId(id);
      } else if (entered.kind === "wait") {
        if (openTimerRef.current !== null) {
          window.clearTimeout(openTimerRef.current);
        }
        const { generation } = entered;
        openTimerRef.current = window.setTimeout(() => {
          openTimerRef.current = null;
          if (pinnedRef.current || suppressedRef.current || hasOpenOverlay()) {
            dismiss();
            return;
          }
          if (machine.elapse(generation)) {
            setHoveredId(machine.openFor);
          }
        }, OPEN_DELAY_MS);
      }
    }

    function leaveRow(id: string) {
      const run = () => {
        if (machine.leave(id, performance.now())) {
          setHoveredId(machine.openFor);
        }
      };
      if (CLOSE_DELAY_MS <= 0) {
        if (openTimerRef.current !== null && machine.pendingFor === id) {
          window.clearTimeout(openTimerRef.current);
          openTimerRef.current = null;
        }
        run();
      } else {
        closeTimerRef.current = window.setTimeout(() => {
          closeTimerRef.current = null;
          run();
        }, CLOSE_DELAY_MS);
      }
    }

    function onPointerOut(event: PointerEvent) {
      if (pinnedRef.current) return;
      const row = findRow(event.target);
      if (!row || row === findRow(event.relatedTarget)) return;
      const id = row.dataset.hoverThreadId;
      if (id) leaveRow(id);
    }

    function onPointerLeave() {
      if (pinnedRef.current) return;
      const id = machine.openFor ?? machine.pendingFor;
      if (id) leaveRow(id);
    }

    function onPointerDown(event: PointerEvent) {
      if (pinnedRef.current || event.button !== 0) return;
      if (findRow(event.target)) {
        dismiss();
      }
    }

    function onScroll() {
      if (pinnedRef.current) {
        setPositionVersion((v) => v + 1);
      } else {
        dismiss();
      }
    }

    list.addEventListener("pointerover", onPointerOver);
    list.addEventListener("pointerout", onPointerOut);
    list.addEventListener("pointerleave", onPointerLeave);
    list.addEventListener("pointerdown", onPointerDown);
    list.addEventListener("scroll", onScroll, { passive: true });
    return () => {
      list.removeEventListener("pointerover", onPointerOver);
      list.removeEventListener("pointerout", onPointerOut);
      list.removeEventListener("pointerleave", onPointerLeave);
      list.removeEventListener("pointerdown", onPointerDown);
      list.removeEventListener("scroll", onScroll);
    };
  }, [sidebarOpen, threadListRef, dismiss]);

  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- global dismiss on Escape, blur, overlay open, and resize capture
  useEffect(() => {
    const card = cardRef.current;

    function onKeyDown(event: KeyboardEvent) {
      if (event.key === "Escape" && !pinnedRef.current) {
        dismiss();
      }
    }

    function onBlur() {
      if (!pinnedRef.current) {
        dismiss();
      }
    }

    function onToggle(event: Event) {
      if (pinnedRef.current) return;
      const target = event.target;
      if (!(target instanceof HTMLElement)) return;
      if (target === card || target.classList.contains("desktop-tooltip")) return;
      const newState = (event as ToggleEvent).newState;
      if (newState === "open" || target.matches(":popover-open")) {
        dismiss();
      }
    }

    function onDocumentPointerDown(event: PointerEvent) {
      if (pinnedRef.current) return;
      const target = event.target;
      if (!(target instanceof Element)) return;
      if (target.closest(".seam, .terminal-resize, .model-button, .tool, .menu")) {
        dismiss();
      }
    }

    function onResize() {
      setPositionVersion((v) => v + 1);
    }

    window.addEventListener("keydown", onKeyDown);
    window.addEventListener("blur", onBlur);
    window.addEventListener("resize", onResize);
    document.addEventListener("toggle", onToggle, true);
    document.addEventListener("pointerdown", onDocumentPointerDown, true);

    const desktop = card?.closest<HTMLElement>(".desktop");
    const stopDesktopResize = desktop ? observeResize(desktop, onResize) : undefined;
    const list = threadListRef.current;
    const stopListResize = list ? observeResize(list, onResize) : undefined;

    return () => {
      window.removeEventListener("keydown", onKeyDown);
      window.removeEventListener("blur", onBlur);
      window.removeEventListener("resize", onResize);
      document.removeEventListener("toggle", onToggle, true);
      document.removeEventListener("pointerdown", onDocumentPointerDown, true);
      stopDesktopResize?.();
      stopListResize?.();
    };
  }, [sidebarOpen, threadListRef, dismiss]);

  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- clear pending timers on unmount
  useEffect(() => clearTimers, [clearTimers]);

  const targetId = pinned
    ? pinnedSuppressed || !sidebarOpen
      ? null
      : (resolvedPinId ?? activeThreadId)
    : suppressed || !sidebarOpen
      ? null
      : hoveredId;

  const targetThread = targetId ? (threadsById.get(targetId) ?? null) : null;
  const model = useMemo(() => (targetThread ? hoverCardModel(targetThread) : null), [targetThread]);

  const visiblePrCount =
    model && prLimit && prLimit.threadId === targetThread?.id
      ? Math.min(prLimit.count, model.pullRequests.length)
      : (model?.pullRequests.length ?? 0);

  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- measure anchored row, trim PRs, and position top-layer popover before paint
  useLayoutEffect(() => {
    const card = cardRef.current;
    const list = sidebarOpen ? threadListRef.current : null;
    if (!card || !list) {
      if (card) hideManualPopover(card);
      return;
    }

    if (pinned && !pinnedSuppressed) {
      let row = list.querySelector<HTMLElement>(
        `[data-hover-thread-id="${escapeAttr(activeThreadId)}"]`,
      );
      if (!row) {
        row = list.querySelector<HTMLElement>(ROW_SELECTOR);
      }
      const nextId = row?.dataset.hoverThreadId ?? null;
      if (nextId !== resolvedPinId) {
        setResolvedPinId(nextId);
        if (!nextId) {
          hideManualPopover(card);
        }
        return;
      }
      if (!row || !nextId || !targetThread || !model || targetThread.id !== nextId) {
        hideManualPopover(card);
        return;
      }
      const pinKey = `${nextId}`;
      if (lastScrolledPinKeyRef.current !== pinKey) {
        const listRect = list.getBoundingClientRect();
        const initialRect = row.getBoundingClientRect();
        if (initialRect.top < listRect.top || initialRect.bottom > listRect.bottom) {
          row.scrollIntoView({ block: "nearest" });
        }
        lastScrolledPinKeyRef.current = pinKey;
      }
      positionCard(card, row, targetThread.id, model);
      return;
    }

    if (suppressed || !targetThread || !model) {
      hideManualPopover(card);
      return;
    }
    const row = list.querySelector<HTMLElement>(
      `[data-hover-thread-id="${escapeAttr(targetThread.id)}"]`,
    );
    if (!row) {
      hideManualPopover(card);
      return;
    }
    positionCard(card, row, targetThread.id, model);

    function positionCard(
      popover: HTMLDivElement,
      rowEl: HTMLElement,
      threadId: string,
      cardModel: ReturnType<typeof hoverCardModel>,
    ) {
      const rect = rowEl.getBoundingClientRect();
      const desktopRect = popover.closest<HTMLElement>(".desktop")?.getBoundingClientRect();
      const boundsLeft = desktopRect ? Math.max(0, desktopRect.left) : 0;
      const boundsTop = desktopRect ? Math.max(0, desktopRect.top) : 0;
      const boundsRight = desktopRect
        ? Math.min(window.innerWidth, desktopRect.right)
        : window.innerWidth;
      const boundsBottom = desktopRect
        ? Math.min(window.innerHeight, desktopRect.bottom)
        : window.innerHeight;
      const rowRect: RowRect = {
        x: rect.left - boundsLeft,
        y: rect.top - boundsTop,
        width: rect.width,
        height: rect.height,
        viewportHeight: Math.max(0, boundsBottom - boundsTop),
        viewportWidth: Math.max(0, boundsRight - boundsLeft),
      };
      machineRef.current?.setRowRect(rowRect);
      const fitting = fittingPrLines(cardModel, rowRect);
      const current =
        prLimit && prLimit.threadId === threadId ? prLimit.count : cardModel.pullRequests.length;
      if (fitting !== current) {
        setPrLimit({ threadId, count: fitting });
        return;
      }
      showManualPopover(popover);
      const cardWidth = popover.getBoundingClientRect().width;
      const height = cardHeight(cardModel, fitting);
      const origin = cardOrigin(rowRect, height, cardWidth);
      popover.style.left = `${boundsLeft + origin.x}px`;
      popover.style.top = `${boundsTop + origin.y}px`;
    }
  }, [
    activeThreadId,
    dismissKey,
    model,
    pinned,
    pinnedSuppressed,
    positionVersion,
    prLimit,
    resolvedPinId,
    sidebarOpen,
    suppressed,
    targetThread,
    threadListRef,
  ]);

  const modelLabel = model ? (model.model || model.provider) : "";
  const shownPrs = model ? model.pullRequests.slice(0, visiblePrCount) : [];

  return (
    <div
      ref={cardRef}
      className="thread-hover-card"
      data-testid="sidebar-thread-hover-card"
      data-pinned={pinned || undefined}
      popover="manual"
      role="tooltip"
      aria-label={model ? `Thread preview: ${model.title}` : undefined}
    >
      {model && targetThread && (
        <div className="thread-hover-card-body">
          <div className="thread-hover-card-title" data-part="title">
            {model.title}
          </div>
          <div className="thread-hover-card-details" data-part="details">
            <div className="thread-hover-card-row" data-row="project">
              <span className="mark-wrap thread-hover-card-project-mark" aria-hidden="true">
                {renderProjectIcon(targetThread)}
              </span>
              <span className="thread-hover-card-label">{model.project}</span>
            </div>
            {model.environment !== null && (
              <div className="thread-hover-card-row" data-row="environment">
                <span className="thread-hover-card-icon">
                  <Icon name={model.environmentIcon} />
                </span>
                <span className="thread-hover-card-label">{model.environment}</span>
              </div>
            )}
            {model.branch !== null && (
              <div className="thread-hover-card-row" data-row="branch">
                <span className="thread-hover-card-icon">
                  <Icon name="branch" />
                </span>
                <span className="thread-hover-card-label">
                  {middleTruncate(model.branch, BRANCH_CHAR_BUDGET)}
                </span>
              </div>
            )}
            {model.issues !== null && (
              <div className="thread-hover-card-row" data-row="issues">
                <span className="thread-hover-card-icon">
                  <Icon name="circle-dot" />
                </span>
                <span className="thread-hover-card-label">{model.issues.label}</span>
              </div>
            )}
            <div className="thread-hover-card-row" data-row="model">
              <span className="thread-hover-card-provider">
                <Icon name={providerIconName(model.providerId)} />
              </span>
              <span className="thread-hover-card-label">{modelLabel}</span>
            </div>
            {model.subagents !== null && (
              <div className="thread-hover-card-row" data-row="subagents">
                <span className="thread-hover-card-icon">
                  <Icon name="agent" />
                </span>
                <span className="thread-hover-card-label">
                  {model.subagents === 1 ? "1 subagent" : `${model.subagents} subagents`}
                </span>
              </div>
            )}
            {model.handedOffFrom !== null && (
              <div className="thread-hover-card-row" data-row="handoff">
                <span className="thread-hover-card-icon">
                  <Icon name="switch" />
                </span>
                <span className="thread-hover-card-label">
                  Handed off from {model.handedOffFrom}
                </span>
              </div>
            )}
            {model.error !== null && (
              <div
                className="thread-hover-card-row"
                data-row="error"
                data-tone={model.error === "usage_limit" ? "warning" : "destructive"}
              >
                <span className="thread-hover-card-icon">
                  <Icon name="warning" />
                </span>
                <span className="thread-hover-card-label">{hoverErrorLabel(model.error)}</span>
              </div>
            )}
          </div>
          {shownPrs.length > 0 && (
            <div className="thread-hover-card-prs" data-part="prs">
              {shownPrs.map((pr) => (
                <div className="thread-hover-card-pr" key={pr.number}>
                  <span
                    className="thread-hover-card-icon thread-hover-card-pr-icon"
                    data-state={pr.state ?? "unknown"}
                  >
                    <Icon name={prIconName(pr.state)} />
                  </span>
                  <span className="thread-hover-card-pr-number">#{pr.number}</span>
                  <span className="thread-hover-card-label">{pr.title}</span>
                </div>
              ))}
            </div>
          )}
        </div>
      )}
    </div>
  );
}
