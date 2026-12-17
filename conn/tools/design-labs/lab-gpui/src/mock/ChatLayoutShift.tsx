// Faithfully reproduces Conn Desktop's (GPUI) live chat turn transition and layout shift.
// Ported from `chat/cache.rs`, `chat/render.rs`, `chat/work_rows.rs`, `chat/timeline_spacing.rs`,
// `chat/thread_sync.rs`, and `gpui-fast`'s `ListState` (`ListAlignment::Top` + `FollowMode::Tail`).
import {
  Fragment,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type MutableRefObject,
  type RefObject,
} from "react";
import { createPortal } from "react-dom";
import { observeResize } from "../../../lab-shared/observeResize";
import { Icon } from "./Icon";
import {
  useLabAction,
  useLabChoice,
  useLabReadout,
  writeChoice,
  type LabChoice,
  type LabReadoutRow,
} from "./labState";
import {
  ALL_PHASES,
  DEFAULT_DRAFT,
  HISTORY_ENTRIES,
  IDLE_GAP_OPTIONS,
  REPLY_CHUNKS,
  REPLY_SIZES,
  RUNWAY_MIN_HEIGHT_PX,
  SPACING,
  SPEED_MULTIPLIER,
  SPEED_OPTIONS,
  STREAMING_WORKING_OPTIONS,
  TAIL_GAP_OPTIONS,
  TAIL_GAP_PX,
  TAIL_MODES,
  THINKING_PHASES,
  TURN_KINDS,
  buildSimulatedTurnEntries,
  buildVirtualItems,
  computeRunwayFloorPx,
  computeSlotFloorPx,
  formatFoldLabel,
  formatPxCompact,
  formatWorkingElapsed,
  hasLiveWorkGroup,
  liveThoughtPreview,
  parseSimpleMarkdown,
  resolveActiveSlotState,
  snapshotTurnForPhase,
  spaceBelow,
  toolIconName,
  virtualItemsOptionsForMode,
  type ActiveSlotState,
  type IdleGapOption,
  type ReplySize,
  type SimulatedTurn,
  type SpeedOption,
  type StreamingWorkingOption,
  type TailGapOption,
  type TailMode,
  type TimelineEntry,
  type TurnKind,
  type TurnPhase,
  type VirtualItem,
  type WorkEntry,
} from "./chatLayoutShiftFixture";
import "./ChatLayoutShift.css";

interface ShiftMetrics {
  lastLabel: string;
  lastUserDy: number | null;
  userToAnswer: number | null;
  userOnFinish: number | null;
  replyOnFinish: number | null;
  maxJump: number | null;
  cumulativeAbs: number;
  userGuideBefore: number | null;
  userGuideNow: number | null;
  userGuideLabel: string;
  replyGuideBefore: number | null;
  replyGuideNow: number | null;
  replyGuideLabel: string;
}

const EMPTY_METRICS: ShiftMetrics = {
  lastLabel: "",
  lastUserDy: null,
  userToAnswer: null,
  userOnFinish: null,
  replyOnFinish: null,
  maxJump: null,
  cumulativeAbs: 0,
  userGuideBefore: null,
  userGuideNow: null,
  userGuideLabel: "",
  replyGuideBefore: null,
  replyGuideNow: null,
  replyGuideLabel: "",
};

function formatSignedPx(value: number | null): string {
  if (value === null) return "—";
  const rounded = Math.round(value * 100) / 100;
  if (Math.abs(rounded) < 0.05) return "0.0 px";
  const sign = rounded > 0 ? "+" : "";
  const arrow = rounded > 0 ? " ↓" : " ↑";
  return `${sign}${rounded.toFixed(1)} px${arrow}`;
}

function toneForDelta(value: number | null): LabReadoutRow["tone"] {
  if (value === null || Math.abs(value) < 0.05) return "muted";
  return value > 0 ? "down" : "up";
}

function renderInlineText(text: string) {
  const parts = text.split(/(`[^`]+`|\*\*[^*]+\*\*)/g);
  return parts.map((part, idx) => {
    if (part.startsWith("`") && part.endsWith("`") && part.length >= 2) {
      return (
        <code key={idx} className="ls-inline-code">
          {part.slice(1, -1)}
        </code>
      );
    }
    if (part.startsWith("**") && part.endsWith("**") && part.length >= 4) {
      return <strong key={idx}>{part.slice(2, -2)}</strong>;
    }
    return <Fragment key={idx}>{part}</Fragment>;
  });
}

function formatClockTime(date: Date): string {
  return date.toLocaleTimeString("en-US", { hour: "numeric", minute: "2-digit" });
}

interface WorkingGhost {
  id: number;
  top: number;
  label: string;
  showThinking: boolean;
  liveThought: string | null;
  liveTool: { icon: string; title: string } | null;
  liveThinkingStatus: boolean;
}

interface TailGuide {
  top: number;
  bottom: number;
  composerInset: number;
  label: string;
}

interface SlotSummary {
  minHeightPx: number;
  isHeld: boolean;
}

function summarizeLiveWorkGroup(entries: readonly WorkEntry[]) {
  let latestThought: { id: string; text: string } | null = null;
  for (let i = entries.length - 1; i >= 0; i--) {
    const e = entries[i]!;
    if (e.kind === "thinking") {
      const preview = liveThoughtPreview(e.text);
      if (preview) {
        latestThought = { id: e.id, text: preview };
        break;
      }
    }
  }

  let activeEntry: WorkEntry | undefined;
  for (let i = entries.length - 1; i >= 0; i--) {
    const e = entries[i]!;
    if (
      (e.kind === "tool" && e.status === "running") ||
      (e.kind === "thinking" && e.streaming)
    ) {
      activeEntry = e;
      break;
    }
  }
  activeEntry ??= entries.at(-1);
  return { latestThought, activeEntry };
}

function prefersReducedMotion(): boolean {
  return (
    typeof window !== "undefined" &&
    typeof window.matchMedia === "function" &&
    window.matchMedia("(prefers-reduced-motion: reduce)").matches
  );
}

interface ChatLayoutShiftProps {
  scrollRef: RefObject<HTMLDivElement | null>;
  dockRef: RefObject<HTMLDivElement | null>;
  sendHandlerRef: MutableRefObject<((text: string) => void) | null>;
  stopHandlerRef: MutableRefObject<(() => void) | null>;
  onRunningChange: (running: boolean) => void;
  onResetComposer: () => void;
}

export default function ChatLayoutShift({
  scrollRef,
  dockRef,
  sendHandlerRef,
  stopHandlerRef,
  onRunningChange,
  onResetComposer,
}: ChatLayoutShiftProps) {
  const rawMode = useLabChoice("Turn", "mode", "Mode", TAIL_MODES, "current");
  const mode: TailMode = TAIL_MODES.includes(rawMode as TailMode)
    ? (rawMode as TailMode)
    : "current";

  const rawGap = useLabChoice(
    "Turn",
    "gap",
    "Tail gap",
    TAIL_GAP_OPTIONS,
    "180px",
    mode === "reserved",
  );
  const gap: TailGapOption = TAIL_GAP_OPTIONS.includes(rawGap as TailGapOption)
    ? (rawGap as TailGapOption)
    : "180px";

  const rawIdleGap = useLabChoice(
    "Turn",
    "idle",
    "Idle gap",
    IDLE_GAP_OPTIONS,
    "per-turn",
    mode === "reserved",
  );
  const idleGap: IdleGapOption = IDLE_GAP_OPTIONS.includes(rawIdleGap as IdleGapOption)
    ? (rawIdleGap as IdleGapOption)
    : "per-turn";

  const rawStreamingWorking = useLabChoice(
    "Turn",
    "streamingWorking",
    "Streaming",
    STREAMING_WORKING_OPTIONS,
    "hide",
    mode !== "current",
  );
  const streamingWorking: StreamingWorkingOption = STREAMING_WORKING_OPTIONS.includes(
    rawStreamingWorking as StreamingWorkingOption,
  )
    ? (rawStreamingWorking as StreamingWorkingOption)
    : "hide";

  const rawKind = useLabChoice("Turn", "kind", "Turn", TURN_KINDS, "thinking-only");
  const kind: TurnKind = TURN_KINDS.includes(rawKind as TurnKind)
    ? (rawKind as TurnKind)
    : "thinking-only";

  const phaseOptions = kind === "with-tools" ? ALL_PHASES : THINKING_PHASES;
  const rawPhase = useLabChoice("Turn", "phase", "Phase", phaseOptions, "idle");
  const phase: TurnPhase = ALL_PHASES.includes(rawPhase as TurnPhase)
    ? rawPhase === "tools" && kind === "thinking-only"
      ? "reasoning"
      : (rawPhase as TurnPhase)
    : "idle";

  const rawReply = useLabChoice("Turn", "reply", "Reply", REPLY_SIZES, "medium");
  const reply: ReplySize = REPLY_SIZES.includes(rawReply as ReplySize)
    ? (rawReply as ReplySize)
    : "medium";

  const rawSpeed = useLabChoice("Turn", "speed", "Speed", SPEED_OPTIONS, "1x");
  const speed: SpeedOption = SPEED_OPTIONS.includes(rawSpeed as SpeedOption)
    ? (rawSpeed as SpeedOption)
    : "1x";

  const guides = useLabChoice("Turn", "guides", "Shift guides", ["off", "on"], "off") === "on";

  const [settledTurns, setSettledTurns] = useState<TimelineEntry[]>([]);
  const [activeTurn, setActiveTurn] = useState<SimulatedTurn | null>(() =>
    phase === "idle"
      ? null
      : snapshotTurnForPhase(
          "sim-1",
          "sim-run-1",
          DEFAULT_DRAFT,
          "10:32 AM",
          kind,
          reply,
          phase,
        ),
  );
  const [isPlaying, setIsPlaying] = useState(false);
  const [expandedIds, setExpandedIds] = useState<Set<string>>(() => new Set());
  const [copiedId, setCopiedId] = useState<string | null>(null);
  const [followingTail, setFollowingTail] = useState(true);
  const [metrics, setMetrics] = useState<ShiftMetrics>(EMPTY_METRICS);
  const [guideHost, setGuideHost] = useState<HTMLElement | null>(null);
  const [hwmState, setHwmState] = useState<{ key: string; value: number }>({ key: "", value: 0 });
  const [runwayFloor, setRunwayFloor] = useState<number>(RUNWAY_MIN_HEIGHT_PX);
  const [slotSummary, setSlotSummary] = useState<SlotSummary | null>(null);
  const [exitingWorking, setExitingWorking] = useState<WorkingGhost | null>(null);
  const [replyFadeId, setReplyFadeId] = useState<string | null>(null);
  const [tailGuide, setTailGuide] = useState<TailGuide | null>(null);
  const [resizeTick, setResizeTick] = useState(0);

  const timersRef = useRef<number[]>([]);
  const copyTimerRef = useRef<number | null>(null);
  const fadeTimerRef = useRef<number | null>(null);
  const replyFadeTimerRef = useRef<number | null>(null);
  const ghostSeqRef = useRef(0);
  const runTokenRef = useRef(0);
  const turnSeqRef = useRef(activeTurn ? 1 : 0);
  const lastPromptRef = useRef(DEFAULT_DRAFT);
  const internalPhaseWriteRef = useRef<TurnPhase | null>(null);
  const prevChoicePhaseRef = useRef<TurnPhase>(phase);
  const activeTurnRef = useRef(activeTurn);
  activeTurnRef.current = activeTurn;

  const followingTailRef = useRef(true);
  const lastScrollTopRef = useRef(0);
  const lastProgrammaticTopRef = useRef<number | null>(null);
  const didInitialScrollRef = useRef(false);

  const activeUserRef = useRef<HTMLDivElement | null>(null);
  const activeUserRowRef = useRef<HTMLDivElement | null>(null);
  const activeReplyRef = useRef<HTMLDivElement | null>(null);
  const activeAssistantItemRef = useRef<HTMLDivElement | null>(null);
  const activeWorkingRef = useRef<HTMLDivElement | null>(null);
  const slotRef = useRef<HTMLDivElement | null>(null);
  const slotContentRef = useRef<HTMLDivElement | null>(null);
  const idleLastItemRef = useRef<HTMLDivElement | null>(null);
  const highWaterMarkRef = useRef<{ key: string; value: number }>({ key: "", value: 0 });
  const lastWorkingSnapshotRef = useRef<Omit<WorkingGhost, "id"> | null>(null);
  const activeGroupExpandedRef = useRef(false);
  const prevLayoutRef = useRef<{
    sig: string;
    configSig: string;
    turnId: string;
    phase: TurnPhase;
    userTop: number | null;
    replyTop: number | null;
    hadWorking: boolean;
    hadAssistant: boolean;
  } | null>(null);

  const phaseChoiceMeta: LabChoice = useMemo(
    () => ({
      kind: "choice",
      section: "Turn",
      key: "phase",
      label: "Phase",
      options: phaseOptions,
      fallback: "idle",
    }),
    [phaseOptions],
  );

  const setPhaseParam = useCallback(
    (next: TurnPhase) => {
      internalPhaseWriteRef.current = next;
      prevChoicePhaseRef.current = next;
      writeChoice(phaseChoiceMeta, next);
    },
    [phaseChoiceMeta],
  );

  const clearTimers = useCallback(() => {
    runTokenRef.current++;
    for (const id of timersRef.current) window.clearTimeout(id);
    timersRef.current = [];
    if (copyTimerRef.current !== null) {
      window.clearTimeout(copyTimerRef.current);
      copyTimerRef.current = null;
    }
  }, []);

  const schedule = useCallback((token: number, delayMs: number, fn: () => void) => {
    const id = window.setTimeout(() => {
      if (runTokenRef.current !== token) return;
      fn();
    }, Math.max(0, Math.round(delayMs)));
    timersRef.current.push(id);
  }, []);

  const clearFadeEffects = useCallback(() => {
    if (fadeTimerRef.current !== null) {
      window.clearTimeout(fadeTimerRef.current);
      fadeTimerRef.current = null;
    }
    if (replyFadeTimerRef.current !== null) {
      window.clearTimeout(replyFadeTimerRef.current);
      replyFadeTimerRef.current = null;
    }
    setExitingWorking(null);
    setReplyFadeId(null);
  }, []);

  const resetHighWaterMark = useCallback(() => {
    highWaterMarkRef.current = { key: "", value: 0 };
    lastWorkingSnapshotRef.current = null;
    setHwmState((cur) => (cur.key === "" && cur.value === 0 ? cur : { key: "", value: 0 }));
  }, []);

  const resetMeasurement = useCallback(() => {
    prevLayoutRef.current = null;
    setMetrics(EMPTY_METRICS);
  }, []);

  const snapToTail = useCallback(() => {
    followingTailRef.current = true;
    setFollowingTail(true);
    const scroll = scrollRef.current;
    if (scroll) {
      const nextTop = Math.max(0, scroll.scrollHeight - scroll.clientHeight);
      lastProgrammaticTopRef.current = nextTop;
      lastScrollTopRef.current = nextTop;
      scroll.scrollTop = nextTop;
    }
  }, [scrollRef]);

  const startPlayback = useCallback(
    (promptText: string, appendPriorActive: boolean) => {
      clearTimers();
      const token = runTokenRef.current;
      const mult = SPEED_MULTIPLIER[speed];
      const scale = (ms: number) => ms / mult;

      const prior = activeTurnRef.current;
      if (appendPriorActive && prior) {
        const donePrior = snapshotTurnForPhase(
          prior.id,
          prior.runId,
          prior.prompt,
          prior.createdAt,
          prior.kind,
          prior.reply,
          "done",
        );
        const { entries: doneEntries } = buildSimulatedTurnEntries(donePrior);
        setSettledTurns((prev) => [...prev, ...doneEntries]);
      }

      const seq = ++turnSeqRef.current;
      const id = `sim-${seq}`;
      const runId = `sim-run-${seq}`;
      const createdAt = formatClockTime(new Date());
      lastPromptRef.current = promptText;

      resetMeasurement();
      resetHighWaterMark();
      clearFadeEffects();
      followingTailRef.current = true;
      setFollowingTail(true);
      setIsPlaying(true);
      setPhaseParam("working");

      // Immediate optimistic user bubble (`working = false`), matching `set_optimistic_sends`.
      const base: SimulatedTurn = {
        id,
        runId,
        prompt: promptText,
        createdAt,
        kind,
        reply,
        phase: "working",
        optimisticSent: true,
        subStep: 0,
        chunkCount: 0,
        assistantSettledWhileWorking: false,
        elapsedMs: 0,
      };
      setActiveTurn(base);

      // 1 Hz elapsed counter ticker for `Working for Ns` (`chat/spinner.rs:47`, scaled with Speed).
      const startElapsedTicker = (originMs: number) => {
        const tick = (sec: number) => {
          schedule(token, scale(originMs + sec * 1000), () => {
            setActiveTurn((cur) =>
              cur && cur.id === id && cur.phase !== "done"
                ? { ...cur, elapsedMs: sec * 1000 }
                : cur,
            );
            if (sec < 120) tick(sec + 1);
          });
        };
        tick(1);
      };

      let t = 140;
      // 1. RunCreated -> `working = true`, solo `Working` row ("Working for 0s" + "Thinking").
      schedule(token, scale(t), () => {
        setActiveTurn((cur) => (cur?.id === id ? { ...cur, optimisticSent: false } : cur));
      });
      startElapsedTicker(t);

      // 2. Reasoning starts (1-line partial -> 2-line wrapped frozen sentence -> bold heading).
      t += 850;
      schedule(token, scale(t), () => {
        setPhaseParam("reasoning");
        setActiveTurn((cur) =>
          cur?.id === id ? { ...cur, phase: "reasoning", subStep: 0, optimisticSent: false } : cur,
        );
      });
      t += 650;
      schedule(token, scale(t), () => {
        setActiveTurn((cur) =>
          cur?.id === id ? { ...cur, phase: "reasoning", subStep: 1 } : cur,
        );
      });

      if (kind === "thinking-only") {
        t += 900;
        schedule(token, scale(t), () => {
          setActiveTurn((cur) =>
            cur?.id === id ? { ...cur, phase: "reasoning", subStep: 2 } : cur,
          );
        });
        t += 950;
      } else {
        // 3. Tool calls (`with-tools`): thought stays on row 1, shimmering tool on row 2.
        t += 700;
        schedule(token, scale(t), () => {
          setPhaseParam("tools");
          setActiveTurn((cur) => (cur?.id === id ? { ...cur, phase: "tools", subStep: 0 } : cur));
        });
        t += 750;
        schedule(token, scale(t), () => {
          setActiveTurn((cur) => (cur?.id === id ? { ...cur, phase: "tools", subStep: 1 } : cur));
        });
        t += 750;
        schedule(token, scale(t), () => {
          setActiveTurn((cur) => (cur?.id === id ? { ...cur, phase: "tools", subStep: 2 } : cur));
        });
        t += 650;
        // Brief completed-tool beat while `working = true` (keeps shimmering, no "Worked" flash).
        schedule(token, scale(t), () => {
          setActiveTurn((cur) => (cur?.id === id ? { ...cur, phase: "tools", subStep: 3 } : cur));
        });
        t += 350;
      }

      // 4. First assistant delta arrives: `WorkGroup` collapses to `Worked for Ns`,
      //    and `Working` jumps below the assistant row with a 51px gap.
      const chunks = REPLY_CHUNKS[reply];
      for (let i = 1; i <= chunks.length; i++) {
        const count = i;
        schedule(token, scale(t), () => {
          if (count === 1) setPhaseParam("streaming");
          setActiveTurn((cur) =>
            cur?.id === id
              ? {
                  ...cur,
                  phase: "streaming",
                  chunkCount: count,
                  assistantSettledWhileWorking: false,
                }
              : cur,
          );
        });
        t += reply === "short" ? 420 : reply === "medium" ? 340 : 280;
      }

      // Brief beat where `assistant.completed` arrived while `working` is still `true`
      // (`show_meta` remains false and `Working` still sits underneath).
      schedule(token, scale(t), () => {
        setActiveTurn((cur) =>
          cur?.id === id ? { ...cur, assistantSettledWhileWorking: true } : cur,
        );
      });
      t += 380;

      // 5. RunUpdated(Completed): `working = false`, `Working` vanishes, `show_meta` turns on.
      schedule(token, scale(t), () => {
        setPhaseParam("done");
        setIsPlaying(false);
        setActiveTurn((cur) =>
          cur?.id === id
            ? {
                ...cur,
                phase: "done",
                chunkCount: chunks.length,
                assistantSettledWhileWorking: false,
              }
            : cur,
        );
      });
    },
    [
      clearFadeEffects,
      clearTimers,
      kind,
      reply,
      resetHighWaterMark,
      resetMeasurement,
      schedule,
      setPhaseParam,
      speed,
    ],
  );

  const replayTurn = useCallback(() => {
    const prompt = activeTurnRef.current?.prompt ?? lastPromptRef.current ?? DEFAULT_DRAFT;
    startPlayback(prompt, false);
  }, [startPlayback]);

  const stopTurn = useCallback(() => {
    clearTimers();
    setIsPlaying(false);
    if (activeTurnRef.current && activeTurnRef.current.phase !== "done") {
      setPhaseParam("done");
      setActiveTurn((cur) =>
        cur
          ? {
              ...cur,
              optimisticSent: false,
              phase: "done",
              chunkCount: REPLY_CHUNKS[cur.reply].length,
              assistantSettledWhileWorking: false,
            }
          : null,
      );
    }
  }, [clearTimers, setPhaseParam]);

  const resetTurn = useCallback(() => {
    clearTimers();
    clearFadeEffects();
    resetHighWaterMark();
    setIsPlaying(false);
    setSettledTurns([]);
    setActiveTurn(null);
    setExpandedIds(new Set());
    setSlotSummary(null);
    setTailGuide(null);
    lastPromptRef.current = DEFAULT_DRAFT;
    resetMeasurement();
    setPhaseParam("idle");
    onResetComposer();
    followingTailRef.current = true;
    setFollowingTail(true);
  }, [clearFadeEffects, clearTimers, onResetComposer, resetHighWaterMark, resetMeasurement, setPhaseParam]);

  // Wire Composer Send / Stop handlers.
  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- exposes live callbacks to parent Composer ref
  useEffect(() => {
    sendHandlerRef.current = (text: string) => {
      const trimmed = text.trim();
      startPlayback(trimmed || DEFAULT_DRAFT, true);
    };
    stopHandlerRef.current = stopTurn;
    return () => {
      sendHandlerRef.current = null;
      stopHandlerRef.current = null;
    };
  }, [sendHandlerRef, startPlayback, stopHandlerRef, stopTurn]);

  // Clear all timers on unmount / thread switch.
  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- cleans up pending simulation timers on unmount
  useEffect(
    () => () => {
      clearTimers();
      if (fadeTimerRef.current !== null) {
        window.clearTimeout(fadeTimerRef.current);
        fadeTimerRef.current = null;
      }
      if (replyFadeTimerRef.current !== null) {
        window.clearTimeout(replyFadeTimerRef.current);
        replyFadeTimerRef.current = null;
      }
    },
    [clearTimers],
  );

  // Track `running` state for Composer's primary button.
  const isWorking =
    activeTurn !== null && !activeTurn.optimisticSent && activeTurn.phase !== "done";
  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- reports running status to parent Composer
  useEffect(() => {
    onRunningChange(isWorking);
    return () => onRunningChange(false);
  }, [isWorking, onRunningChange]);

  // React to manual `Phase` clicks in `LabInspector` (or `Reset all` / URL navigation).
  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- synchronizes simulated turn with external URL phase choice
  useEffect(() => {
    if (prevChoicePhaseRef.current === phase) return;
    prevChoicePhaseRef.current = phase;
    if (internalPhaseWriteRef.current === phase) {
      internalPhaseWriteRef.current = null;
      return;
    }
    internalPhaseWriteRef.current = null;
    clearTimers();
    setIsPlaying(false);
    if (phase === "idle") {
      clearFadeEffects();
      resetHighWaterMark();
      setActiveTurn(null);
      resetMeasurement();
      snapToTail();
      return;
    }
    const existing = activeTurnRef.current;
    const id = existing?.id ?? `sim-${++turnSeqRef.current}`;
    const runId = existing?.runId ?? `sim-run-${turnSeqRef.current}`;
    const prompt = existing?.prompt ?? lastPromptRef.current ?? DEFAULT_DRAFT;
    const createdAt = existing?.createdAt ?? "10:32 AM";
    setActiveTurn(snapshotTurnForPhase(id, runId, prompt, createdAt, kind, reply, phase));
  }, [clearFadeEffects, clearTimers, kind, phase, reply, resetHighWaterMark, resetMeasurement, snapToTail]);

  // Sync `Turn` kind or `Reply` size changes when paused on an active turn.
  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- keeps paused turn snapshot aligned with kind/reply choices
  useEffect(() => {
    setActiveTurn((cur) => {
      if (!cur || (cur.kind === kind && cur.reply === reply)) return cur;
      const nextPhase = cur.phase === "tools" && kind === "thinking-only" ? "reasoning" : cur.phase;
      if (nextPhase !== cur.phase) setPhaseParam(nextPhase);
      if (isPlaying) {
        return {
          ...cur,
          kind,
          reply,
          phase: nextPhase,
          chunkCount: Math.min(cur.chunkCount, REPLY_CHUNKS[reply].length),
        };
      }
      return snapshotTurnForPhase(cur.id, cur.runId, cur.prompt, cur.createdAt, kind, reply, nextPhase);
    });
  }, [isPlaying, kind, reply, setPhaseParam]);

  // `R` shortcut outside editable controls.
  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- binds replay keyboard shortcut while this thread is open
  useEffect(() => {
    function onKeyDown(event: KeyboardEvent) {
      if (event.metaKey || event.ctrlKey || event.altKey || event.repeat) return;
      if (event.key !== "r" && event.key !== "R") return;
      const target = event.target instanceof HTMLElement ? event.target : null;
      if (
        target &&
        (target.isContentEditable ||
          target.closest("input, textarea, select, [contenteditable=''], [contenteditable='true']"))
      ) {
        return;
      }
      event.preventDefault();
      replayTurn();
    }
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [replayTurn]);

  // Track the `.chat-thread` container for portaling non-flowing `Shift guides`.
  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- reads DOM parent of timeline scroll container
  useLayoutEffect(() => {
    setGuideHost(scrollRef.current?.parentElement ?? null);
  }, [scrollRef]);

  // Mirror GPUI `ListState` wheel/scroll tracking (`list.rs:924-926`, `1283-1289`).
  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- subscribes to scroll container to track FollowMode::Tail
  useEffect(() => {
    const scroll = scrollRef.current;
    if (!scroll) return;
    lastScrollTopRef.current = scroll.scrollTop;
    function onScroll() {
      if (!scroll) return;
      const top = scroll.scrollTop;
      const maxTop = Math.max(0, scroll.scrollHeight - scroll.clientHeight);
      const distFromBottom = maxTop - top;
      const programmed = lastProgrammaticTopRef.current;
      if (programmed !== null && Math.abs(top - programmed) <= 1.5) {
        lastProgrammaticTopRef.current = null;
        lastScrollTopRef.current = top;
        return;
      }
      lastProgrammaticTopRef.current = null;
      const prevTop = lastScrollTopRef.current;
      lastScrollTopRef.current = top;
      if (top < prevTop - 0.5 && distFromBottom > 1.5) {
        if (followingTailRef.current) {
          followingTailRef.current = false;
          setFollowingTail(false);
        }
      } else if (distFromBottom <= 1.5) {
        if (!followingTailRef.current) {
          followingTailRef.current = true;
          setFollowingTail(true);
        }
      }
      // Keep any visible shift guides aligned with manual scrolling by updating "now" lines.
      const scrollDelta = top - prevTop;
      if (Math.abs(scrollDelta) > 0.25) {
        setMetrics((cur) => {
          if (
            cur.userGuideBefore === null &&
            cur.userGuideNow === null &&
            cur.replyGuideBefore === null &&
            cur.replyGuideNow === null
          ) {
            return cur;
          }
          return {
            ...cur,
            userGuideBefore:
              cur.userGuideBefore === null ? null : cur.userGuideBefore - scrollDelta,
            userGuideNow: cur.userGuideNow === null ? null : cur.userGuideNow - scrollDelta,
            replyGuideBefore:
              cur.replyGuideBefore === null ? null : cur.replyGuideBefore - scrollDelta,
            replyGuideNow: cur.replyGuideNow === null ? null : cur.replyGuideNow - scrollDelta,
          };
        });
        setTailGuide((cur) =>
          cur ? { ...cur, top: cur.top - scrollDelta, bottom: cur.bottom - scrollDelta } : cur,
        );
      }
    }
    scroll.addEventListener("scroll", onScroll, { passive: true });
    return () => scroll.removeEventListener("scroll", onScroll);
  }, [scrollRef]);

  const { allEntries, working } = useMemo(() => {
    if (!activeTurn) {
      return { allEntries: [...HISTORY_ENTRIES, ...settledTurns], working: false };
    }
    const sim = buildSimulatedTurnEntries(activeTurn);
    return {
      allEntries: [...HISTORY_ENTRIES, ...settledTurns, ...sim.entries],
      working: sim.working,
    };
  }, [activeTurn, settledTurns]);

  const virtualItems = useMemo(
    () => buildVirtualItems(allEntries, working, virtualItemsOptionsForMode(mode, streamingWorking)),
    [allEntries, mode, streamingWorking, working],
  );
  const liveGroup = hasLiveWorkGroup(virtualItems);
  const expandedSig = useMemo(() => [...expandedIds].sort().join(","), [expandedIds]);
  const useSlot = mode !== "current" && activeTurn !== null;
  const configSig = `${mode}|${gap}|${idleGap}|${streamingWorking}`;
  const slotResetKey = [
    activeTurn?.id ?? "none",
    configSig,
    kind,
    reply,
    activeTurn?.kind ?? kind,
    activeTurn?.reply ?? reply,
  ].join("|");
  const activeHwm = hwmState.key === slotResetKey ? hwmState.value : 0;
  const renderedSlotMin = useSlot
    ? Math.max(computeSlotFloorPx(mode, gap, runwayFloor), activeHwm)
    : 0;

  activeGroupExpandedRef.current =
    activeTurn !== null &&
    virtualItems.some(
      (item) =>
        item.kind === "work-group" &&
        item.entries.some((entry) => entry.runId === activeTurn.runId) &&
        expandedIds.has(item.id),
    );

  // Re-measure synchronously before paint when the timeline, dock, or active slot content resizes
  // (e.g. window resize in `runway` mode or late font wrapping during `streaming`).
  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- subscribes to DOM resize observer for runway/high-water-mark sizing
  useLayoutEffect(() => {
    if (mode === "current") return;
    const targets: Element[] = [];
    if (scrollRef.current) targets.push(scrollRef.current);
    if (dockRef.current) targets.push(dockRef.current);
    if (useSlot && slotContentRef.current) targets.push(slotContentRef.current);
    if (targets.length === 0) return;
    return observeResize(targets, () => setResizeTick((n) => n + 1));
  }, [dockRef, mode, scrollRef, useSlot]);

  const layoutSig = activeTurn
    ? [
        settledTurns.length,
        activeTurn.id,
        activeTurn.phase,
        activeTurn.optimisticSent ? 1 : 0,
        activeTurn.subStep,
        activeTurn.chunkCount,
        activeTurn.assistantSettledWhileWorking ? 1 : 0,
        activeTurn.kind,
        activeTurn.reply,
        expandedSig,
      ].join("|")
    : `idle|${settledTurns.length}|${expandedSig}`;

  // Apply active-turn slot floor/high-water-mark, GPUI `FollowMode::Tail` scroll clamping,
  // crossfade ghost capture, and post-layout shift measurement synchronously before paint.
  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- synchronizes slot min-height, scroll clamping, and post-layout rects before paint
  useLayoutEffect(() => {
    const scroll = scrollRef.current;
    if (!scroll) return;

    const dockHeight =
      dockRef.current?.offsetHeight ??
      (Number.parseFloat(scroll.style.getPropertyValue("--chat-dock-height")) || 0);

    if (highWaterMarkRef.current.key !== slotResetKey) {
      highWaterMarkRef.current = { key: slotResetKey, value: 0 };
      lastWorkingSnapshotRef.current = null;
      setHwmState((cur) =>
        cur.key === slotResetKey && cur.value === 0 ? cur : { key: slotResetKey, value: 0 },
      );
      clearFadeEffects();
    }

    let currentSlotState: ActiveSlotState | null = null;
    if (useSlot && activeTurn && slotRef.current && slotContentRef.current) {
      let nextRunwayFloor = runwayFloor;
      if (mode === "runway") {
        const userRowH = activeUserRowRef.current?.getBoundingClientRect().height ?? 0;
        nextRunwayFloor = computeRunwayFloorPx(scroll.clientHeight, userRowH, dockHeight);
        setRunwayFloor((cur) => (Math.abs(cur - nextRunwayFloor) > 0.01 ? nextRunwayFloor : cur));
      }
      const contentH = slotContentRef.current.getBoundingClientRect().height;
      const latch = activeTurn.phase !== "done" && !activeGroupExpandedRef.current;
      currentSlotState = resolveActiveSlotState({
        mode,
        gap,
        runwayFloorPx: nextRunwayFloor,
        contentHeightPx: contentH,
        prevHighWaterMarkPx: highWaterMarkRef.current.value,
        latchHighWaterMark: latch,
      });
      highWaterMarkRef.current = { key: slotResetKey, value: currentSlotState.highWaterMarkPx };
      // Apply directly to the DOM before clamping scroll or measuring rects (prevents any 1-frame snap).
      slotRef.current.style.setProperty("--ls-slot-min", `${currentSlotState.minHeightPx}px`);
      const nextHwm = currentSlotState.highWaterMarkPx;
      const nextMin = currentSlotState.minHeightPx;
      const nextHeld = currentSlotState.isHeld;
      setHwmState((cur) =>
        cur.key === slotResetKey && Math.abs(cur.value - nextHwm) <= 0.01
          ? cur
          : { key: slotResetKey, value: nextHwm },
      );
      setSlotSummary((cur) =>
        cur && Math.abs(cur.minHeightPx - nextMin) <= 0.01 && cur.isHeld === nextHeld
          ? cur
          : { minHeightPx: nextMin, isHeld: nextHeld },
      );
    } else {
      setSlotSummary((cur) => (cur === null ? cur : null));
    }

    const maxTop = Math.max(0, scroll.scrollHeight - scroll.clientHeight);
    if (!didInitialScrollRef.current || followingTailRef.current) {
      didInitialScrollRef.current = true;
      if (mode === "current") {
        lastProgrammaticTopRef.current = maxTop;
        lastScrollTopRef.current = maxTop;
        scroll.scrollTop = maxTop;
      } else {
        // Clamp to the true sub-pixel maximum when fractional heights (e.g. 140.25px / 22.75px)
        // cause integer `scrollHeight` to round down by a fraction of a pixel.
        scroll.scrollTop = maxTop > 0 ? maxTop + 1 : 0;
        const applied = scroll.scrollTop;
        lastProgrammaticTopRef.current = applied;
        lastScrollTopRef.current = applied;
      }
    } else {
      // Browser clamps `scrollTop` to `maxTop` when content shrinks, mirroring `list.rs:1176-1234`.
      const clamped = scroll.scrollTop;
      lastScrollTopRef.current = clamped;
      if (maxTop - clamped <= 1.5 && !followingTailRef.current) {
        followingTailRef.current = true;
        setFollowingTail(true);
      }
    }

    const timelineRect = scroll.getBoundingClientRect();
    if (guides && mode !== "current") {
      const composerTop = dockRef.current
        ? dockRef.current.getBoundingClientRect().top - timelineRect.top
        : scroll.clientHeight - dockHeight;
      const composerInset = Math.max(0, timelineRect.height - composerTop);
      let nextGuide: TailGuide | null = null;
      if (useSlot && slotRef.current && slotContentRef.current && currentSlotState) {
        const contentRect = slotContentRef.current.getBoundingClientRect();
        const slotRect = slotRef.current.getBoundingClientRect();
        const contentBottom = contentRect.bottom - timelineRect.top - SPACING.END_GAP_PX;
        const slotBottom = slotRect.bottom - timelineRect.top - dockHeight;
        if (slotBottom - contentBottom > SPACING.END_GAP_PX + 0.5) {
          const label = currentSlotState.isHeld
            ? `held tail · ${formatPxCompact(currentSlotState.minHeightPx)}px`
            : mode === "runway"
              ? `runway · ${formatPxCompact(currentSlotState.floorPx)}px`
              : `reserved gap · ${formatPxCompact(currentSlotState.floorPx)}px`;
          nextGuide = { top: contentBottom, bottom: slotBottom, composerInset, label };
        }
      } else if (!activeTurn && mode === "reserved" && idleGap === "always" && idleLastItemRef.current) {
        const reservedPx = TAIL_GAP_PX[gap];
        const lastRect = idleLastItemRef.current.getBoundingClientRect();
        const slotBottom = lastRect.bottom - timelineRect.top - dockHeight;
        nextGuide = {
          top: slotBottom - reservedPx,
          bottom: slotBottom,
          composerInset,
          label: `reserved gap · ${formatPxCompact(reservedPx)}px`,
        };
      }
      setTailGuide((cur) => {
        if (cur === null && nextGuide === null) return cur;
        if (
          cur &&
          nextGuide &&
          cur.label === nextGuide.label &&
          Math.abs(cur.top - nextGuide.top) <= 0.1 &&
          Math.abs(cur.bottom - nextGuide.bottom) <= 0.1 &&
          Math.abs(cur.composerInset - nextGuide.composerInset) <= 0.1
        ) {
          return cur;
        }
        return nextGuide;
      });
    } else {
      setTailGuide((cur) => (cur === null ? cur : null));
    }

    const prev = prevLayoutRef.current;
    if (!activeTurn) {
      if (prev && prev.configSig !== configSig) setMetrics(EMPTY_METRICS);
      prevLayoutRef.current = null;
      lastWorkingSnapshotRef.current = null;
      return;
    }

    const nowHasWorking = virtualItems.some((item) => item.kind === "working");
    const activeReplyKey = `${activeTurn.id}-a`;
    const nowHasAssistant = virtualItems.some(
      (item) => item.kind === "assistant" && item.entry.id === activeReplyKey,
    );

    const userTop = activeUserRef.current
      ? activeUserRef.current.getBoundingClientRect().top - timelineRect.top
      : null;
    const replyTop = activeReplyRef.current
      ? activeReplyRef.current.getBoundingClientRect().top - timelineRect.top
      : null;
    const curPhase: TurnPhase = activeTurn.optimisticSent ? "idle" : activeTurn.phase;

    const captureWorkingSnapshot = () => {
      if (!useSlot || !nowHasWorking || !activeWorkingRef.current || !slotRef.current) {
        lastWorkingSnapshotRef.current = null;
        return;
      }
      const top =
        activeWorkingRef.current.getBoundingClientRect().top -
        slotRef.current.getBoundingClientRect().top;
      let liveThought: string | null = null;
      let liveTool: { icon: string; title: string } | null = null;
      let liveThinkingStatus = false;
      if (liveGroup) {
        const lastItem = virtualItems.at(-1);
        if (lastItem?.kind === "work-group" && lastItem.hasActive) {
          const { latestThought, activeEntry } = summarizeLiveWorkGroup(lastItem.entries);
          liveThought = latestThought?.text ?? null;
          if (activeEntry?.kind === "tool") {
            liveTool = { icon: toolIconName(activeEntry.toolKind), title: activeEntry.title };
          } else if (
            activeEntry?.kind === "thinking" &&
            (latestThought === null || latestThought.id === activeEntry.id)
          ) {
            liveThinkingStatus = true;
          }
        }
      }
      lastWorkingSnapshotRef.current = {
        top,
        label: formatWorkingElapsed(activeTurn.elapsedMs),
        showThinking: !liveGroup,
        liveThought,
        liveTool,
        liveThinkingStatus,
      };
    };

    if (
      useSlot &&
      prev &&
      prev.turnId === activeTurn.id &&
      prev.configSig === configSig &&
      prev.sig !== layoutSig &&
      prev.hadWorking &&
      !nowHasWorking &&
      lastWorkingSnapshotRef.current &&
      !prefersReducedMotion()
    ) {
      const snap = lastWorkingSnapshotRef.current;
      // If a manual `streaming -> done` jump appended new reply text over the old `Working` spot,
      // skip the ghost so it never overlaps newly revealed prose.
      const coveredByExpandedReply =
        prev.phase === "streaming" &&
        activeAssistantItemRef.current !== null &&
        slotRef.current !== null &&
        snap.top <
          activeAssistantItemRef.current.getBoundingClientRect().bottom -
            SPACING.END_GAP_PX -
            slotRef.current.getBoundingClientRect().top -
            2;
      if (!coveredByExpandedReply) {
        if (fadeTimerRef.current !== null) window.clearTimeout(fadeTimerRef.current);
        setExitingWorking({ ...snap, id: ++ghostSeqRef.current });
        fadeTimerRef.current = window.setTimeout(() => {
          fadeTimerRef.current = null;
          setExitingWorking(null);
        }, 160);
        if (!prev.hadAssistant && nowHasAssistant) {
          if (replyFadeTimerRef.current !== null) window.clearTimeout(replyFadeTimerRef.current);
          setReplyFadeId(activeTurn.id);
          replyFadeTimerRef.current = window.setTimeout(() => {
            replyFadeTimerRef.current = null;
            setReplyFadeId(null);
          }, 160);
        }
      }
    }

    captureWorkingSnapshot();

    prevLayoutRef.current = {
      sig: layoutSig,
      configSig,
      turnId: activeTurn.id,
      phase: curPhase,
      userTop,
      replyTop,
      hadWorking: nowHasWorking,
      hadAssistant: nowHasAssistant,
    };

    if (prev && prev.configSig !== configSig) {
      setMetrics(EMPTY_METRICS);
      return;
    }
    if (!prev || prev.turnId !== activeTurn.id || prev.sig === layoutSig) {
      return;
    }

    const userDy = prev.userTop !== null && userTop !== null ? userTop - prev.userTop : null;
    const replyDy = prev.replyTop !== null && replyTop !== null ? replyTop - prev.replyTop : null;
    const fromPreAnswer =
      prev.phase === "working" || prev.phase === "reasoning" || prev.phase === "tools";
    const toStreaming = activeTurn.phase === "streaming" && !activeTurn.optimisticSent;
    const toDone = activeTurn.phase === "done";
    const phaseChanged = prev.phase !== activeTurn.phase;
    const label = phaseChanged
      ? `${prev.phase === "idle" ? "send" : prev.phase} → ${activeTurn.phase}`
      : activeTurn.phase === "streaming"
        ? "stream chunk"
        : activeTurn.phase;

    setMetrics((cur) => {
      const next: ShiftMetrics = {
        ...cur,
        lastLabel: label,
        lastUserDy: userDy ?? cur.lastUserDy,
      };
      if (userDy !== null) {
        next.cumulativeAbs = cur.cumulativeAbs + Math.abs(userDy);
        if (cur.maxJump === null || Math.abs(userDy) >= Math.abs(cur.maxJump)) {
          next.maxJump = userDy;
        }
      }
      if (fromPreAnswer && toStreaming && userDy !== null) {
        next.userToAnswer = userDy;
        next.userGuideBefore = prev.userTop;
        next.userGuideNow = userTop;
        next.userGuideLabel = `user ${formatSignedPx(userDy)}`;
      }
      if ((prev.phase === "streaming" || fromPreAnswer) && toDone) {
        if (userDy !== null) {
          next.userOnFinish = userDy;
          next.userGuideBefore = prev.userTop;
          next.userGuideNow = userTop;
          next.userGuideLabel = `user ${formatSignedPx(userDy)}`;
        }
        if (replyDy !== null) {
          next.replyOnFinish = replyDy;
          next.replyGuideBefore = prev.replyTop;
          next.replyGuideNow = replyTop;
          next.replyGuideLabel = `reply ${formatSignedPx(replyDy)}`;
        }
      } else if (userDy !== null && Math.abs(userDy) >= 0.5 && curPhase !== "streaming") {
        next.userGuideBefore = prev.userTop;
        next.userGuideNow = userTop;
        next.userGuideLabel = `user ${formatSignedPx(userDy)}`;
      } else if (toStreaming && next.userGuideNow !== null && userTop !== null) {
        next.userGuideNow = userTop;
        if (next.userGuideBefore !== null) {
          next.userGuideLabel = `user ${formatSignedPx(userTop - next.userGuideBefore)}`;
        }
      }
      return next;
    });
  }, [
    activeTurn,
    clearFadeEffects,
    configSig,
    dockRef,
    gap,
    guides,
    idleGap,
    layoutSig,
    liveGroup,
    mode,
    resizeTick,
    runwayFloor,
    scrollRef,
    slotResetKey,
    useSlot,
    virtualItems,
  ]);

  // Register inspector actions and read-only shift meter.
  useLabAction(
    "Turn",
    "play",
    activeTurn ? "Replay (R)" : "Play (R)",
    replayTurn,
    "Play the simulated turn end to end (shortcut: R outside inputs)",
  );
  useLabAction(
    "Turn",
    "reset",
    "Reset",
    resetTurn,
    "Clear the simulated turn and restore the default draft",
  );

  const meterRows: LabReadoutRow[] = useMemo(
    () => [
      {
        label: metrics.lastLabel ? `Last (${metrics.lastLabel})` : "Last step",
        value: formatSignedPx(metrics.lastUserDy),
        tone: toneForDelta(metrics.lastUserDy),
      },
      {
        label: "User → answer",
        value: formatSignedPx(metrics.userToAnswer),
        tone: toneForDelta(metrics.userToAnswer),
      },
      {
        label: "User on finish",
        value: formatSignedPx(metrics.userOnFinish),
        tone: toneForDelta(metrics.userOnFinish),
      },
      {
        label: "Reply on finish",
        value: formatSignedPx(metrics.replyOnFinish),
        tone: toneForDelta(metrics.replyOnFinish),
      },
      {
        label: "Max jump",
        value: formatSignedPx(metrics.maxJump),
        tone: toneForDelta(metrics.maxJump),
      },
      {
        label: "Cumulative |Δy|",
        value: `${metrics.cumulativeAbs.toFixed(1)} px`,
        tone: metrics.cumulativeAbs > 0 ? "neutral" : "muted",
      },
      ...(mode === "current"
        ? []
        : [
            {
              label: mode === "runway" ? "Runway slot" : "Tail slot",
              value: slotSummary
                ? `${formatPxCompact(slotSummary.minHeightPx)} px${slotSummary.isHeld ? " held" : ""}`
                : mode === "reserved" && idleGap === "always"
                  ? `${formatPxCompact(TAIL_GAP_PX[gap])} px`
                  : "—",
              tone: (slotSummary?.isHeld ? "neutral" : "muted") as LabReadoutRow["tone"],
            },
          ]),
      {
        label: "Scroll",
        value: followingTail ? "tail" : "paused",
        tone: followingTail ? "muted" : "up",
      },
    ],
    [followingTail, gap, idleGap, metrics, mode, slotSummary],
  );

  useLabReadout(
    "Turn",
    "meter",
    "Shift meter",
    meterRows,
    "Signed viewport Y shift (+ ↓ down, − ↑ up). Press R outside inputs to replay.",
  );

  function toggleExpanded(id: string) {
    setExpandedIds((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }

  function copyText(id: string, text: string) {
    void navigator.clipboard?.writeText(text).catch(() => {});
    setCopiedId(id);
    if (copyTimerRef.current !== null) window.clearTimeout(copyTimerRef.current);
    copyTimerRef.current = window.setTimeout(() => {
      copyTimerRef.current = null;
      setCopiedId((cur) => (cur === id ? null : cur));
    }, 1200);
  }

  function renderWorkStep(entry: WorkEntry, live: boolean) {
    if (entry.kind === "thinking") {
      const streaming = entry.streaming && live;
      const expanded = expandedIds.has(entry.id);
      const trimmed = entry.text.trim();
      const firstLine = trimmed
        .split(/\r?\n/)
        .map((l) => l.trim())
        .find(Boolean);
      const hasBody = trimmed.length > 0;
      const label =
        expanded || !firstLine ? (streaming ? "Thinking" : "Thought") : firstLine;
      return (
        <div key={entry.id} className="ls-step-wrap">
          <button
            type="button"
            className="ls-step-row"
            data-interactive={hasBody ? "true" : "false"}
            aria-expanded={hasBody ? expanded : undefined}
            onClick={() => hasBody && toggleExpanded(entry.id)}
          >
            <span className="ls-icon-box">
              <Icon name="thinking" />
            </span>
            <span className="ls-step-label">
              {streaming ? <span className="ls-shimmer">{label}</span> : label}
            </span>
            {hasBody && (
              <span className="ls-step-caret">
                <Icon name={expanded ? "chevron-down" : "chevron-right"} />
              </span>
            )}
          </button>
          {expanded && hasBody && <div className="ls-thinking-detail">{trimmed}</div>}
        </div>
      );
    }

    const expanded = expandedIds.has(entry.id);
    const hasDetail = !!entry.detail?.trim();
    const runningTool = entry.status === "running";
    return (
      <div key={entry.id} className="ls-step-wrap">
        <button
          type="button"
          className="ls-step-row"
          data-interactive={hasDetail ? "true" : "false"}
          aria-expanded={hasDetail ? expanded : undefined}
          onClick={() => hasDetail && toggleExpanded(entry.id)}
        >
          <span className="ls-icon-box">
            <Icon name={toolIconName(entry.toolKind)} />
          </span>
          <span className="ls-step-label">
            {runningTool ? <span className="ls-shimmer">{entry.title}</span> : entry.title}
          </span>
          {hasDetail && (
            <span className="ls-step-caret">
              <Icon name={expanded ? "chevron-down" : "chevron-right"} />
            </span>
          )}
        </button>
        {expanded && hasDetail && <pre className="ls-tool-detail">{entry.detail}</pre>}
      </div>
    );
  }

  function renderLiveWorkGroup(groupId: string, entries: readonly WorkEntry[]) {
    const { latestThought, activeEntry } = summarizeLiveWorkGroup(entries);

    return (
      <button
        type="button"
        className="ls-live-group"
        aria-expanded={false}
        aria-label="Expand live work steps"
        onClick={() => toggleExpanded(groupId)}
      >
        {latestThought && (
          <div className="ls-live-thought" data-ls-live-thought="">
            <span className="ls-icon-box">
              <Icon name="thinking" />
            </span>
            <span className="ls-live-thought-text">{latestThought.text}</span>
          </div>
        )}
        {activeEntry?.kind === "tool" && (
          <div className="ls-live-tool" data-ls-live-tool="">
            <span className="ls-icon-box">
              <Icon name={toolIconName(activeEntry.toolKind)} />
            </span>
            <span className="ls-live-tool-text">
              {working && activeEntry.status !== "failed" ? (
                <span className="ls-shimmer">{activeEntry.title}</span>
              ) : (
                activeEntry.title
              )}
            </span>
          </div>
        )}
        {activeEntry?.kind === "thinking" &&
          (latestThought === null || latestThought.id === activeEntry.id) && (
            <div className="ls-live-status" data-ls-live-status="">
              <span className="ls-icon-box">
                <Icon name="thinking" />
              </span>
              <span>
                {working || activeEntry.streaming ? (
                  <span className="ls-shimmer">Thinking</span>
                ) : (
                  "Thought"
                )}
              </span>
            </div>
          )}
      </button>
    );
  }

  const activeUserId = activeTurn ? `${activeTurn.id}-u` : null;
  const activeReplyId = activeTurn ? `${activeTurn.id}-a` : null;

  const guidesOverlay =
    guides &&
    guideHost &&
    createPortal(
      <div className="ls-guides-layer" aria-hidden="true">
        {mode !== "current" && tailGuide && (
          <div className="ls-guide-tail-clip" style={{ bottom: tailGuide.composerInset }}>
            <div
              className="ls-guide-band"
              data-kind="tail"
              style={{
                top: tailGuide.top,
                height: Math.max(0, tailGuide.bottom - tailGuide.top),
              }}
            />
            <div
              className="ls-guide-line"
              data-kind="tail"
              data-flip={tailGuide.top < 20 ? "below" : undefined}
              style={{ top: tailGuide.top }}
            >
              <span className="ls-guide-tag">{tailGuide.label}</span>
            </div>
            <div
              className="ls-guide-line"
              data-kind="tail"
              data-role="floor"
              style={{ top: tailGuide.bottom }}
            />
          </div>
        )}
        {metrics.userGuideBefore !== null && metrics.userGuideNow !== null && (
          <>
            <div
              className="ls-guide-band"
              data-kind="user"
              style={{
                top: Math.min(metrics.userGuideBefore, metrics.userGuideNow),
                height: Math.abs(metrics.userGuideNow - metrics.userGuideBefore),
              }}
            />
            <div
              className="ls-guide-line"
              data-kind="user"
              data-role="before"
              style={{ top: metrics.userGuideBefore }}
            >
              <span className="ls-guide-tag">user before</span>
            </div>
            <div
              className="ls-guide-line"
              data-kind="user"
              data-role="now"
              data-flip={metrics.userGuideNow >= metrics.userGuideBefore ? "below" : undefined}
              style={{ top: metrics.userGuideNow }}
            >
              <span className="ls-guide-tag">{metrics.userGuideLabel || "user now"}</span>
            </div>
          </>
        )}
        {metrics.replyGuideBefore !== null && metrics.replyGuideNow !== null && (
          <>
            <div
              className="ls-guide-band"
              data-kind="reply"
              style={{
                top: Math.min(metrics.replyGuideBefore, metrics.replyGuideNow),
                height: Math.abs(metrics.replyGuideNow - metrics.replyGuideBefore),
              }}
            />
            <div
              className="ls-guide-line"
              data-kind="reply"
              data-role="before"
              style={{ top: metrics.replyGuideBefore }}
            >
              <span className="ls-guide-tag">reply before</span>
            </div>
            <div
              className="ls-guide-line"
              data-kind="reply"
              data-role="now"
              data-flip={metrics.replyGuideNow >= metrics.replyGuideBefore ? "below" : undefined}
              style={{ top: metrics.replyGuideNow }}
            >
              <span className="ls-guide-tag">{metrics.replyGuideLabel || "reply now"}</span>
            </div>
          </>
        )}
      </div>,
      guideHost,
    );

  const fadeReplyIn = replyFadeId !== null && activeTurn?.id === replyFadeId;

  function renderVirtualItem(
    item: VirtualItem,
    idx: number,
    opts: { isLastInTimeline: boolean; suppressBottomPadding: boolean; inSlot: boolean },
  ) {
    const below = opts.suppressBottomPadding
      ? null
      : spaceBelow(virtualItems, idx, expandedIds, liveGroup);
    const isFirst = idx === 0;
    const isIdleAlwaysLast =
      !opts.inSlot &&
      opts.isLastInTimeline &&
      activeTurn === null &&
      mode === "reserved" &&
      idleGap === "always";
    const isBaselineLast = !opts.inSlot && opts.isLastInTimeline && !isIdleAlwaysLast;
    const style: CSSProperties = {
      ...(isFirst ? { paddingTop: SPACING.START_GAP_PX } : {}),
      ...(below !== null ? { paddingBottom: below } : {}),
      ...(opts.inSlot && opts.isLastInTimeline ? { paddingBottom: SPACING.END_GAP_PX } : {}),
      ...(isIdleAlwaysLast
        ? { paddingBottom: `calc(${TAIL_GAP_PX[gap]}px + var(--chat-dock-height, 0px))` }
        : {}),
    };
    const itemClass = `ls-vitem${isBaselineLast ? " ls-vitem-last" : ""}`;

    if (item.kind === "user") {
      const isActive = item.entry.id === activeUserId;
      return (
        <div
          key={item.id}
          ref={isIdleAlwaysLast ? idleLastItemRef : undefined}
          className={itemClass}
          style={style}
          data-ls-item="user"
        >
          <div ref={isActive ? activeUserRowRef : undefined} className="ls-user-row">
            <div
              ref={isActive ? activeUserRef : undefined}
              className="ls-bubble"
              data-ls-active-user={isActive ? "" : undefined}
              data-grouped-prev={item.groupedWithPrevious ? "true" : undefined}
              data-grouped-next={item.groupedWithNext ? "true" : undefined}
            >
              {renderInlineText(item.entry.text)}
            </div>
            {!item.groupedWithNext && (
              <div className="ls-user-actions-wrap">
                <div className="ls-user-actions">
                  <span className="ls-timestamp">{item.entry.createdAt}</span>
                  <button
                    type="button"
                    className="ls-action-btn"
                    aria-label="Copy message"
                    onClick={() => copyText(item.entry.id, item.entry.text)}
                  >
                    <Icon name={copiedId === item.entry.id ? "check" : "copy"} />
                  </button>
                </div>
              </div>
            )}
          </div>
        </div>
      );
    }

    if (item.kind === "assistant") {
      const isActive = item.entry.id === activeReplyId;
      const blocks = parseSimpleMarkdown(item.entry.markdown);
      const isReservedMeta = item.reserveMeta && !item.showMeta;
      return (
        <div
          key={item.id}
          ref={isActive ? activeAssistantItemRef : isIdleAlwaysLast ? idleLastItemRef : undefined}
          className={itemClass}
          style={style}
          data-ls-item="assistant"
          data-ls-show-meta={item.showMeta ? "true" : "false"}
          data-ls-reserve-meta={isReservedMeta ? "true" : undefined}
        >
          <div className="ls-assistant-row">
            <div
              ref={isActive ? activeReplyRef : undefined}
              className={`ls-assistant-body${isActive && fadeReplyIn ? " ls-reply-fade-in" : ""}`}
              data-ls-active-reply={isActive ? "" : undefined}
            >
              {blocks.map((block, bIdx) =>
                block.kind === "paragraph" ? (
                  <p key={bIdx}>{renderInlineText(block.text)}</p>
                ) : (
                  <div key={bIdx} className="ls-code-block">
                    <div className="ls-code-head">
                      <span>{block.lang || "text"}</span>
                      <button
                        type="button"
                        className="ls-action-btn"
                        aria-label="Copy code"
                        onClick={() => copyText(`${item.entry.id}-code-${bIdx}`, block.code)}
                      >
                        <Icon
                          name={copiedId === `${item.entry.id}-code-${bIdx}` ? "check" : "copy"}
                        />
                      </button>
                    </div>
                    <pre>
                      <code>{block.code}</code>
                    </pre>
                  </div>
                ),
              )}
            </div>
            {item.reserveMeta && (
              <div
                className={`ls-assistant-meta${isReservedMeta ? " ls-assistant-meta-reserved" : ""}`}
                aria-hidden={isReservedMeta ? true : undefined}
              >
                <button
                  type="button"
                  className="ls-action-btn"
                  aria-label="Copy message"
                  tabIndex={isReservedMeta ? -1 : undefined}
                  onClick={() => copyText(item.entry.id, item.entry.markdown)}
                >
                  <Icon name={copiedId === item.entry.id ? "check" : "copy"} />
                </button>
                <button
                  type="button"
                  className="ls-action-btn"
                  aria-label="Fork from this response"
                  tabIndex={isReservedMeta ? -1 : undefined}
                >
                  <Icon name="fork" />
                </button>
                <span className="ls-timestamp">{item.entry.createdAt}</span>
              </div>
            )}
          </div>
        </div>
      );
    }

    if (item.kind === "work-group") {
      const manuallyExpanded = expandedIds.has(item.id);
      return (
        <div
          key={item.id}
          ref={isIdleAlwaysLast ? idleLastItemRef : undefined}
          className={itemClass}
          style={style}
          data-ls-item="work-group"
          data-ls-active={item.hasActive ? "true" : "false"}
        >
          {item.hasActive && !manuallyExpanded ? (
            renderLiveWorkGroup(item.id, item.entries)
          ) : (
            <div className={`ls-work-group${opts.inSlot && fadeReplyIn ? " ls-reply-fade-in" : ""}`}>
              {!item.hasActive ? (
                <div className="ls-divider-header">
                  <button
                    type="button"
                    className="ls-fold-btn"
                    aria-expanded={manuallyExpanded}
                    onClick={() => toggleExpanded(item.id)}
                  >
                    <span>{formatFoldLabel(item.durationMs)}</span>
                    <Icon name={manuallyExpanded ? "chevron-down" : "chevron-right"} />
                  </button>
                </div>
              ) : (
                <div>
                  <button
                    type="button"
                    className="ls-collapse-live-btn"
                    aria-expanded={true}
                    onClick={() => toggleExpanded(item.id)}
                  >
                    <span>Hide {item.entries.length} steps</span>
                    <Icon name="chevron-down" />
                  </button>
                </div>
              )}
              {manuallyExpanded &&
                item.entries.length > 0 &&
                (item.hasActive ? (
                  <div className="ls-live-expanded-list">
                    {item.entries.map((entry) => renderWorkStep(entry, true))}
                  </div>
                ) : (
                  <div className="ls-settled-expanded-list">
                    {item.entries.map((entry) => (
                      <div key={entry.id} className="ls-settled-step">
                        {renderWorkStep(entry, false)}
                      </div>
                    ))}
                  </div>
                ))}
            </div>
          )}
        </div>
      );
    }

    // `VirtualItem::Working` (`chat/work_rows.rs:733-800`).
    const workingLabel = formatWorkingElapsed(activeTurn?.elapsedMs ?? 0);
    return (
      <div
        key={item.id}
        ref={opts.inSlot ? activeWorkingRef : undefined}
        className={itemClass}
        style={style}
        data-ls-item="working"
      >
        <div className="ls-working-col">
          <div className="ls-divider-header">
            <div className="ls-working-label">{workingLabel}</div>
          </div>
          {!liveGroup && (
            <div className="ls-working-thinking" data-ls-working-thinking="">
              <span className="ls-icon-box">
                <Icon name="thinking" />
              </span>
              <span>
                <span className="ls-shimmer">Thinking</span>
              </span>
            </div>
          )}
        </div>
      </div>
    );
  }

  const activeUserIdx =
    useSlot && activeUserId
      ? virtualItems.findIndex((item) => item.kind === "user" && item.entry.id === activeUserId)
      : -1;

  if (useSlot && activeUserIdx >= 0) {
    const beforeAndUser = virtualItems.slice(0, activeUserIdx + 1);
    const afterUser = virtualItems.slice(activeUserIdx + 1);
    const gapAfterUser = spaceBelow(virtualItems, activeUserIdx, expandedIds, liveGroup) ?? 0;
    return (
      <>
        {beforeAndUser.map((item, idx) =>
          renderVirtualItem(item, idx, {
            isLastInTimeline: false,
            suppressBottomPadding: idx === activeUserIdx,
            inSlot: false,
          }),
        )}
        <div
          ref={slotRef}
          className="ls-turn-slot"
          data-ls-mode={mode}
          style={{ "--ls-slot-min": `${renderedSlotMin}px` } as CSSProperties}
        >
          <div
            ref={slotContentRef}
            className="ls-turn-slot-content"
            style={
              afterUser.length > 0 ? { paddingTop: gapAfterUser } : { height: SPACING.END_GAP_PX }
            }
          >
            {afterUser.map((item, offset) =>
              renderVirtualItem(item, activeUserIdx + 1 + offset, {
                isLastInTimeline: offset === afterUser.length - 1,
                suppressBottomPadding: false,
                inSlot: true,
              }),
            )}
          </div>
          {exitingWorking && (
            <div
              key={exitingWorking.id}
              className="ls-working-ghost"
              aria-hidden="true"
              style={{ top: exitingWorking.top }}
            >
              <div className="ls-working-col">
                <div className="ls-divider-header">
                  <div className="ls-working-label">{exitingWorking.label}</div>
                </div>
                {exitingWorking.showThinking && (
                  <div className="ls-working-thinking">
                    <span className="ls-icon-box">
                      <Icon name="thinking" />
                    </span>
                    <span>Thinking</span>
                  </div>
                )}
              </div>
              {(exitingWorking.liveThought ||
                exitingWorking.liveTool ||
                exitingWorking.liveThinkingStatus) && (
                <div className="ls-working-ghost-group">
                  {exitingWorking.liveThought && (
                    <div className="ls-live-thought">
                      <span className="ls-icon-box">
                        <Icon name="thinking" />
                      </span>
                      <span className="ls-live-thought-text">{exitingWorking.liveThought}</span>
                    </div>
                  )}
                  {exitingWorking.liveTool && (
                    <div className="ls-live-tool">
                      <span className="ls-icon-box">
                        <Icon name={exitingWorking.liveTool.icon} />
                      </span>
                      <span className="ls-live-tool-text">{exitingWorking.liveTool.title}</span>
                    </div>
                  )}
                  {exitingWorking.liveThinkingStatus && (
                    <div className="ls-live-status">
                      <span className="ls-icon-box">
                        <Icon name="thinking" />
                      </span>
                      <span>Thinking</span>
                    </div>
                  )}
                </div>
              )}
            </div>
          )}
        </div>
        {guidesOverlay}
      </>
    );
  }

  return (
    <>
      {virtualItems.map((item, idx) =>
        renderVirtualItem(item, idx, {
          isLastInTimeline: idx === virtualItems.length - 1,
          suppressBottomPadding: false,
          inSlot: false,
        }),
      )}
      {guidesOverlay}
    </>
  );
}
