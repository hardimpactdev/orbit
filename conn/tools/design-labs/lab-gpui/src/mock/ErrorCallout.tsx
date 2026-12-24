// The error callout over a Tasks board card: the cause of a real error, white on red, in a compact
// callout whose arrow points at the card's centre. Body and arrow are one SVG path, so the fill
// and the shadow follow a single silhouette.
import { useEffect, useRef, type RefObject } from "react";
import "./ErrorCallout.css";

/** Geometry and timing, in CSS pixels and milliseconds. */
export const CALLOUT = {
  maxWidth: 220, // and never wider than the card
  bodyHeight: 26, // one line; the padding centres the cap height in it
  radius: 7,
  arrowWidth: 12,
  arrowHeight: 6,
  tipRadius: 1.5,
  shoulder: 2.5, // the curve where the arrow meets the body
  tipGap: 3, // from the arrow tip to the card
  edge: 8, // kept inside the window
  delay: 100,
  warm: 300, // after one closes, the next one shows without the delay
} as const;

/** Body and arrow as one outline, the arrow pointing down at `ax`. */
export function calloutPath(width: number, bodyHeight: number, ax: number) {
  const { radius: r, arrowWidth, arrowHeight, tipRadius, shoulder } = CALLOUT;
  const x0 = 0;
  const x1 = width;
  const y0 = 0;
  const base = bodyHeight;
  const hw = arrowWidth / 2;
  // The arrow stays on the straight part of the edge, between the corners.
  const min = r + hw + shoulder;
  const cx = Math.min(Math.max(ax, min), Math.max(min, width - min));
  // A virtual tip a little lower, so the rounded apex still lands `arrowHeight` below the body.
  let hv = arrowHeight;
  for (let n = 0; n < 8; n++) hv = arrowHeight + (tipRadius * hv) / (2 * Math.hypot(hw, hv));
  const len = Math.hypot(hw, hv);
  const sx = (shoulder * hw) / len;
  const sy = (shoulder * hv) / len;
  const tx = (tipRadius * hw) / len;
  const ty = (tipRadius * hv) / len;
  const f = (n: number) => Math.round(n * 1000) / 1000;
  return [
    `M${f(x0 + r)} ${f(y0)}`,
    `H${f(x1 - r)}`,
    `A${f(r)} ${f(r)} 0 0 1 ${f(x1)} ${f(y0 + r)}`,
    `V${f(base - r)}`,
    `A${f(r)} ${f(r)} 0 0 1 ${f(x1 - r)} ${f(base)}`,
    `H${f(cx + hw + shoulder)}`,
    `Q${f(cx + hw)} ${f(base)} ${f(cx + hw - sx)} ${f(base + sy)}`,
    `L${f(cx + tx)} ${f(base + hv - ty)}`,
    `Q${f(cx)} ${f(base + hv)} ${f(cx - tx)} ${f(base + hv - ty)}`,
    `L${f(cx - hw + sx)} ${f(base + sy)}`,
    `Q${f(cx - hw)} ${f(base)} ${f(cx - hw - shoulder)} ${f(base)}`,
    `H${f(x0 + r)}`,
    `A${f(r)} ${f(r)} 0 0 1 ${f(x0)} ${f(base - r)}`,
    `V${f(y0 + r)}`,
    `A${f(r)} ${f(r)} 0 0 1 ${f(x0 + r)} ${f(y0)}`,
    "Z",
  ].join("");
}

// Chromium rounds a text baseline to whole CSS pixels; a sub-pixel transform puts it back where the
// cap-height centring wants it. WebKit positions text finer and needs no correction.
const roundsBaseline = "userAgentData" in navigator;

/**
 * Shows the callout for `[data-error-callout]` cards inside `root`: on hover anywhere on the card or
 * keyboard focus in it, after `CALLOUT.delay` (none when moving straight from another one). An
 * element with its own `data-tip` (pull request, tokens) shows its plain tooltip instead. Closes
 * on leave, scroll, pointer down, Escape and resize. It ignores the pointer.
 */
export function ErrorCallout({ root }: { root: RefObject<HTMLElement | null> }) {
  const ref = useRef<HTMLDivElement>(null);
  const svgRef = useRef<SVGSVGElement>(null);
  const pathRef = useRef<SVGPathElement>(null);
  const textRef = useRef<HTMLSpanElement>(null);
  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- delegates hover and keyboard focus on the board's error cards
  useEffect(() => {
    const board = root.current;
    const element = ref.current;
    if (!board || !element) return;
    const callout: HTMLDivElement = element;
    const text = textRef.current!;
    let card: HTMLElement | null = null;
    let timer = 0;
    let byFocus = false;
    let closer = 0;
    let lastOpen = -Infinity;
    const isOpen = () => callout.dataset.state === "open";

    function place(target: HTMLElement) {
      const cause = target.dataset.errorCallout;
      if (!cause || !target.isConnected) return;
      const rect = target.getBoundingClientRect();
      const wasOpen = isOpen() && callout.matches(":popover-open");
      window.clearTimeout(closer);
      text.textContent = cause;
      text.style.transform = "";
      callout.style.maxWidth = Math.min(CALLOUT.maxWidth, rect.width) + "px";
      delete callout.dataset.flip;
      if (!callout.matches(":popover-open")) callout.showPopover();
      // Layout sizes, not the bounding box: the entrance transform must not shrink the shape.
      const w = callout.offsetWidth;
      const h = callout.offsetHeight;
      const flip = rect.top - CALLOUT.tipGap - h < CALLOUT.edge;
      if (flip) callout.dataset.flip = "";
      const centre = rect.left + rect.width / 2;
      const left = Math.min(Math.max(centre - w / 2, CALLOUT.edge), window.innerWidth - CALLOUT.edge - w);
      const top = flip ? rect.bottom + CALLOUT.tipGap : rect.top - CALLOUT.tipGap - h;
      const ax = centre - left;
      const svg = svgRef.current!;
      svg.setAttribute("width", String(w));
      svg.setAttribute("height", String(h));
      svg.setAttribute("viewBox", `0 0 ${w} ${h}`);
      const path = pathRef.current!;
      path.setAttribute("d", calloutPath(w, h - CALLOUT.arrowHeight, ax));
      path.setAttribute("transform", flip ? `matrix(1 0 0 -1 0 ${h})` : "");
      callout.style.left = left + "px";
      callout.style.top = top + "px";
      // Grow from the arrow tip.
      callout.style.transformOrigin = `${ax}px ${flip ? "0%" : "100%"}`;
      if (roundsBaseline) {
        const padTop = parseFloat(getComputedStyle(text).paddingTop);
        const cap = CALLOUT.bodyHeight - 2 * padTop;
        const baseline = top + (flip ? CALLOUT.arrowHeight : 0) + padTop + cap;
        text.style.transform = `translateY(${(baseline - Math.round(baseline)).toFixed(3)}px)`;
      }
      card = target;
      if (!wasOpen) {
        // Start from the closed pose, then animate to open.
        callout.dataset.state = "closed";
        void callout.offsetWidth;
        callout.dataset.state = "open";
      }
      lastOpen = performance.now();
    }
    function close(now = false, keepFocusShow = false) {
      if (!(keepFocusShow && byFocus)) {
        window.clearTimeout(timer);
        timer = 0;
      }
      if (!callout.matches(":popover-open")) return;
      if (isOpen()) lastOpen = performance.now();
      card = null;
      callout.dataset.state = "closed";
      window.clearTimeout(closer);
      closer = window.setTimeout(() => {
        if (callout.dataset.state === "closed" && callout.matches(":popover-open")) callout.hidePopover();
      }, now ? 0 : 120);
    }
    function want(target: HTMLElement, focus: boolean) {
      if (target === card && isOpen()) return;
      window.clearTimeout(timer);
      byFocus = focus;
      const warm = isOpen() || performance.now() - lastOpen < CALLOUT.warm;
      const run = () => {
        timer = 0;
        if (focus && !target.contains(document.activeElement)) return;
        place(target);
      };
      // Keyboard focus may scroll the card into view first, so even a warm one waits a frame.
      if (warm && !focus) run();
      else timer = window.setTimeout(run, warm ? 20 : CALLOUT.delay);
    }
    /** The error card the event is over, unless an element with its own tooltip is closer. */
    function errorCard(target: EventTarget | null) {
      if (!(target instanceof Element)) return null;
      const own = target.closest("[data-tip], [data-error-callout]");
      return own instanceof HTMLElement && own.hasAttribute("data-error-callout") ? own : null;
    }
    const over = (event: PointerEvent) => {
      const next = errorCard(event.target);
      if (next) want(next, false);
      else if (card || timer) close();
    };
    const out = (event: PointerEvent) => {
      if (!errorCard(event.relatedTarget)) close();
    };
    const focusIn = (event: FocusEvent) => {
      const next = errorCard(event.target);
      if (next) want(next, true);
      else close();
    };
    const focusOut = (event: FocusEvent) => {
      if (!errorCard(event.relatedTarget)) close();
    };
    const key = (event: KeyboardEvent) => {
      if (event.key === "Escape") close();
    };
    // A scroll closes it at once; a show that keyboard focus asked for still follows the scroll.
    const scroll = () => close(true, true);
    const down = () => close(true);
    board.addEventListener("pointerover", over);
    board.addEventListener("pointerout", out);
    board.addEventListener("focusin", focusIn);
    board.addEventListener("focusout", focusOut);
    board.addEventListener("pointerdown", down);
    document.addEventListener("keydown", key);
    window.addEventListener("scroll", scroll, true);
    window.addEventListener("resize", scroll);
    return () => {
      window.clearTimeout(timer);
      window.clearTimeout(closer);
      board.removeEventListener("pointerover", over);
      board.removeEventListener("pointerout", out);
      board.removeEventListener("focusin", focusIn);
      board.removeEventListener("focusout", focusOut);
      board.removeEventListener("pointerdown", down);
      document.removeEventListener("keydown", key);
      window.removeEventListener("scroll", scroll, true);
      window.removeEventListener("resize", scroll);
    };
  }, [root]);
  return (
    <div
      ref={ref}
      className="error-callout"
      data-state="closed"
      popover="manual"
      aria-hidden="true"
    >
      <svg ref={svgRef} className="error-callout-shape" aria-hidden="true">
        <defs>
          {/* box-shadow 0 1px 2px rgb(0 0 0 / .35), 0 6px 16px -4px rgb(0 0 0 / .45), on the silhouette */}
          <filter
            id="error-callout-shadow"
            x="-60%"
            y="-120%"
            width="220%"
            height="340%"
            colorInterpolationFilters="sRGB"
          >
            <feGaussianBlur in="SourceAlpha" stdDeviation="1" result="near-blur" />
            <feOffset in="near-blur" dy="1" result="near-offset" />
            <feFlood floodColor="#000" floodOpacity="0.35" />
            <feComposite in2="near-offset" operator="in" result="near" />
            <feMorphology in="SourceAlpha" operator="erode" radius="4" result="far-spread" />
            <feGaussianBlur in="far-spread" stdDeviation="8" result="far-blur" />
            <feOffset in="far-blur" dy="6" result="far-offset" />
            <feFlood floodColor="#000" floodOpacity="0.45" />
            <feComposite in2="far-offset" operator="in" result="far" />
            <feMerge>
              <feMergeNode in="far" />
              <feMergeNode in="near" />
              <feMergeNode in="SourceGraphic" />
            </feMerge>
          </filter>
        </defs>
        {/* The shadow sits on an unmirrored group, so a flipped callout still casts it downwards. */}
        <g filter="url(#error-callout-shadow)">
          <path ref={pathRef} />
        </g>
      </svg>
      <span ref={textRef} className="error-callout-text" />
    </div>
  );
}
