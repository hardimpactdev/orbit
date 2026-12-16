import type { EdgeHead, LayoutNode, LayoutSubgraph, NodeElevationStyle, NodeShape, Point, RectBox } from './flowchart-types.ts';

export type ArrowHeadKind = EdgeHead | 'open';

export const DEFAULT_ARROWHEAD_SIDE = 10;
export const DEFAULT_ARROWHEAD_RADIUS = 1.5;
export const OPEN_HEAD_STROKE_WIDTH = 1.6;
export const CIRCLE_HEAD_RADIUS = 4;
export const CIRCLE_HEAD_STROKE_WIDTH = 1.6;
export const CIRCLE_HEAD_OUTER_RADIUS = CIRCLE_HEAD_RADIUS + CIRCLE_HEAD_STROKE_WIDTH / 2;
export const CROSS_HEAD_HALF = 4.5;
export const CROSS_HEAD_STROKE_WIDTH = 1.8;

const ARROWHEAD_SQRT3 = Math.sqrt(3);

// Keep in sync with tools/sequence-diagram/src/flowchart.css (all stroked shapes use stroke-linejoin: round).
const SHAPE_STROKE_WIDTH = 1;
const FLAT_SHAPE_STROKE_WIDTH = 1.25;
const SUBGRAPH_STROKE_WIDTH = 1;
const BRACE_STROKE_WIDTH = 1.5;

export interface EdgeHeadTarget {
  box: RectBox;
  shape: NodeShape | 'subgraph';
  collapsed?: boolean | undefined;
  linesCount?: number | undefined;
}

export function fmtArrow(n: number): string {
  const rounded = Math.round(n * 10000) / 10000;
  return Object.is(rounded, -0) ? '0' : String(rounded);
}

function clampArrowRadius(side: number, radius: number): number {
  const raw = Number.isFinite(radius) ? radius : DEFAULT_ARROWHEAD_RADIUS;
  return Math.max(0, Math.min(raw, side / (2 * ARROWHEAD_SQRT3)));
}

function trimEndpoint(a: Point, b: Point, trim: number): Point {
  const dx = b.x - a.x;
  const dy = b.y - a.y;
  const len = Math.hypot(dx, dy);
  if (len <= trim + 1) return a;
  return { x: b.x - (dx / len) * trim, y: b.y - (dy / len) * trim };
}

/** Pull-back distance so an edge stroke ends strictly inside the arrowhead's base midpoint. */
export function arrowheadTrim(
  side: number = DEFAULT_ARROWHEAD_SIDE,
  radius: number = DEFAULT_ARROWHEAD_RADIUS
): number {
  const s = Math.max(0, Number.isFinite(side) ? side : DEFAULT_ARROWHEAD_SIDE);
  const r = clampArrowRadius(s, radius);
  const depth = (s * ARROWHEAD_SQRT3) / 2 - r;
  return Math.max(0, depth - Math.min(1, depth * 0.25));
}

/** Pull-back distance so an edge stroke ends at the open chevron's round join center. */
export function openArrowheadTrim(strokeWidth: number = OPEN_HEAD_STROKE_WIDTH): number {
  const sw = Math.max(0, Number.isFinite(strokeWidth) ? strokeWidth : OPEN_HEAD_STROKE_WIDTH);
  return sw / 2;
}

/** Nearest point along `points` distinct from `points[tipIdx]`, for a stable tangent direction. */
export function arrowOriginPoint(points: Point[], tipIdx: number, step: 1 | -1): Point {
  const tip = points[tipIdx]!;
  for (let i = tipIdx + step; i >= 0 && i < points.length; i += step) {
    const p = points[i]!;
    if (Math.hypot(tip.x - p.x, tip.y - p.y) > 1e-4) return p;
  }
  return points[tipIdx + step] ?? tip;
}

/**
 * SVG path `d` for a filled equilateral triangle of `side` length with all three corners
 * filleted to circular arcs of `radius`, pointing along `dir` with the rounded tip's extreme
 * point placed exactly at `tip`.
 */
export function buildRoundedArrowheadPath(
  tip: Point,
  dir: Point,
  side: number = DEFAULT_ARROWHEAD_SIDE,
  radius: number = DEFAULT_ARROWHEAD_RADIUS
): string {
  const s = Math.max(0, Number.isFinite(side) ? side : DEFAULT_ARROWHEAD_SIDE);
  if (s <= 1e-6) return '';
  const len = Math.hypot(dir.x, dir.y);
  const ux = len > 1e-6 ? dir.x / len : 0;
  const uy = len > 1e-6 ? dir.y / len : 1;
  const px = -uy;
  const py = ux;

  const h = (s * ARROWHEAD_SQRT3) / 2;
  const half = s / 2;
  const r = clampArrowRadius(s, radius);

  // At 60° corners the fillet retreats by r/sin(30°) - r = r; push apex forward so the arc kisses `tip`.
  const v0x = tip.x + ux * r;
  const v0y = tip.y + uy * r;
  const v1x = v0x - ux * h + px * half;
  const v1y = v0y - uy * h + py * half;
  const v2x = v0x - ux * h - px * half;
  const v2y = v0y - uy * h - py * half;

  if (r <= 1e-4) {
    return `M${fmtArrow(v0x)},${fmtArrow(v0y)} L${fmtArrow(v1x)},${fmtArrow(v1y)} L${fmtArrow(v2x)},${fmtArrow(v2y)} Z`;
  }

  const f = (r * ARROWHEAD_SQRT3) / s;
  const pt = (ax: number, ay: number, bx: number, by: number): string =>
    `${fmtArrow(ax + (bx - ax) * f)},${fmtArrow(ay + (by - ay) * f)}`;
  const rs = fmtArrow(r);
  const seg = (ax: number, ay: number, bx: number, by: number): string =>
    f < 0.5 - 1e-6 ? ` L${pt(ax, ay, bx, by)}` : '';

  return (
    `M${pt(v0x, v0y, v2x, v2y)} ` +
    `A${rs},${rs} 0 0,1 ${pt(v0x, v0y, v1x, v1y)}` +
    `${seg(v1x, v1y, v0x, v0y)} ` +
    `A${rs},${rs} 0 0,1 ${pt(v1x, v1y, v2x, v2y)}` +
    `${seg(v2x, v2y, v1x, v1y)} ` +
    `A${rs},${rs} 0 0,1 ${pt(v2x, v2y, v0x, v0y)} Z`
  );
}

/**
 * SVG path `d` for a stroked 60° open chevron with leg length `side`, drawn with round caps
 * and a round join of `strokeWidth`, pulled back by half the stroke width so the outer edge
 * of the join touches `tip`.
 */
export function buildOpenArrowheadPath(
  tip: Point,
  dir: Point,
  side: number = DEFAULT_ARROWHEAD_SIDE,
  strokeWidth: number = OPEN_HEAD_STROKE_WIDTH
): string {
  const s = Math.max(0, Number.isFinite(side) ? side : DEFAULT_ARROWHEAD_SIDE);
  if (s <= 1e-6) return '';
  const sw = Math.max(0, Number.isFinite(strokeWidth) ? strokeWidth : OPEN_HEAD_STROKE_WIDTH);
  const len = Math.hypot(dir.x, dir.y);
  const ux = len > 1e-6 ? dir.x / len : 0;
  const uy = len > 1e-6 ? dir.y / len : 1;
  const px = -uy;
  const py = ux;

  const h = (s * ARROWHEAD_SQRT3) / 2;
  const half = s / 2;
  const ax = tip.x - ux * (sw / 2);
  const ay = tip.y - uy * (sw / 2);
  const l1x = ax - ux * h + px * half;
  const l1y = ay - uy * h + py * half;
  const l2x = ax - ux * h - px * half;
  const l2y = ay - uy * h - py * half;
  return `M${fmtArrow(l1x)},${fmtArrow(l1y)} L${fmtArrow(ax)},${fmtArrow(ay)} L${fmtArrow(l2x)},${fmtArrow(l2y)}`;
}

function crossHeadBack(
  ux: number,
  uy: number,
  half: number = CROSS_HEAD_HALF,
  strokeWidth: number = CROSS_HEAD_STROKE_WIDTH
): number {
  return half * (Math.abs(ux) + Math.abs(uy)) + strokeWidth / 2;
}

/** SVG path `d` for a stroked cross head whose round caps sit flush against `tip`. */
export function buildCrossHeadPath(
  tip: Point,
  dir: Point,
  half: number = CROSS_HEAD_HALF,
  strokeWidth: number = CROSS_HEAD_STROKE_WIDTH
): string {
  const len = Math.hypot(dir.x, dir.y);
  const ux = len > 1e-6 ? dir.x / len : 0;
  const uy = len > 1e-6 ? dir.y / len : 1;
  const back = crossHeadBack(ux, uy, half, strokeWidth);
  const cx = tip.x - ux * back;
  const cy = tip.y - uy * back;
  return `M${fmtArrow(cx - half)},${fmtArrow(cy - half)} L${fmtArrow(cx + half)},${fmtArrow(cy + half)} M${fmtArrow(cx + half)},${fmtArrow(cy - half)} L${fmtArrow(cx - half)},${fmtArrow(cy + half)}`;
}

/** Center of a circle head whose outer stroke edge sits flush against `tip`. */
export function circleHeadCenter(
  tip: Point,
  dir: Point,
  radius: number = CIRCLE_HEAD_RADIUS,
  strokeWidth: number = CIRCLE_HEAD_STROKE_WIDTH
): Point {
  const len = Math.hypot(dir.x, dir.y);
  const ux = len > 1e-6 ? dir.x / len : 0;
  const uy = len > 1e-6 ? dir.y / len : 1;
  const outer = radius + strokeWidth / 2;
  return { x: tip.x - ux * outer, y: tip.y - uy * outer };
}

export function unitDirection(from: Point, to: Point): Point {
  const dx = to.x - from.x;
  const dy = to.y - from.y;
  const len = Math.hypot(dx, dy);
  return len > 1e-4 ? { x: dx / len, y: dy / len } : { x: 0, y: 1 };
}

export function nodeEdgeTarget(ln: LayoutNode): EdgeHeadTarget {
  return {
    box: { x: ln.x, y: ln.y, width: ln.width, height: ln.height },
    shape: ln.decisionKind === 'card' ? 'rect' : ln.decisionKind === 'diamond' ? 'diamond' : ln.node.shape,
    linesCount: ln.lines.length,
  };
}

export function subgraphEdgeTarget(ls: LayoutSubgraph): EdgeHeadTarget {
  return {
    box: { x: ls.x, y: ls.y, width: ls.width, height: ls.height },
    shape: 'subgraph',
    collapsed: ls.collapsed,
  };
}

/** Stroke width (in SVG user units) of the target border actually painted at `tip`. */
export function targetBorderStrokeWidth(
  target: EdgeHeadTarget,
  tip: Point,
  nodeStyle: NodeElevationStyle = 'elevated'
): number {
  const shapeStroke = nodeStyle === 'flat' ? FLAT_SHAPE_STROKE_WIDTH : SHAPE_STROKE_WIDTH;
  if (target.shape === 'subgraph') {
    return target.collapsed ? shapeStroke : SUBGRAPH_STROKE_WIDTH;
  }
  if (target.shape === 'text') return 0;
  const { x, y, width: w, height: h } = target.box;
  const onLeft = Math.abs(tip.x - x) <= 0.5 && tip.y >= y - 0.5 && tip.y <= y + h + 0.5;
  const onRight = Math.abs(tip.x - (x + w)) <= 0.5 && tip.y >= y - 0.5 && tip.y <= y + h + 0.5;
  if (target.shape === 'brace') return onLeft ? BRACE_STROKE_WIDTH : 0;
  if (target.shape === 'brace-r') return onRight ? BRACE_STROKE_WIDTH : 0;
  if (target.shape === 'braces') return onLeft || onRight ? BRACE_STROKE_WIDTH : 0;
  if (target.shape === 'datastore' && onRight && tip.y > y + shapeStroke / 2 && tip.y < y + h - shapeStroke / 2) {
    return 0;
  }
  return shapeStroke;
}

function shapeBoundaryPolygon(box: RectBox, shape: NodeShape): Point[] | null {
  const { x, y, width: w, height: h } = box;
  const cx = x + w / 2;
  const cy = y + h / 2;
  const sk = Math.min(15, w * 0.16);
  switch (shape) {
    case 'diamond':
      return [
        { x: cx, y },
        { x: x + w, y: cy },
        { x: cx, y: y + h },
        { x, y: cy },
      ];
    case 'tri':
      return [
        { x: cx, y },
        { x: x + w, y: y + h },
        { x, y: y + h },
      ];
    case 'flip-tri':
      return [
        { x, y },
        { x: x + w, y },
        { x: cx, y: y + h },
      ];
    case 'hexagon': {
      const cut = Math.min(16, h * 0.36);
      return [
        { x: x + cut, y },
        { x: x + w - cut, y },
        { x: x + w, y: cy },
        { x: x + w - cut, y: y + h },
        { x: x + cut, y: y + h },
        { x, y: cy },
      ];
    }
    case 'parallelogram':
      return [
        { x: x + sk, y },
        { x: x + w, y },
        { x: x + w - sk, y: y + h },
        { x, y: y + h },
      ];
    case 'parallelogram-alt':
      return [
        { x, y },
        { x: x + w - sk, y },
        { x: x + w, y: y + h },
        { x: x + sk, y: y + h },
      ];
    case 'trapezoid':
      return [
        { x: x + sk, y },
        { x: x + w - sk, y },
        { x: x + w, y: y + h },
        { x, y: y + h },
      ];
    case 'trapezoid-alt':
      return [
        { x, y },
        { x: x + w, y },
        { x: x + w - sk, y: y + h },
        { x: x + sk, y: y + h },
      ];
    case 'asymmetric': {
      const notch = Math.min(14, w * 0.16);
      return [
        { x, y },
        { x: x + w, y },
        { x: x + w, y: y + h },
        { x, y: y + h },
        { x: x + notch, y: cy },
      ];
    }
    default:
      return null;
  }
}

function distToPolygon(p: Point, poly: Point[]): number {
  let best = Infinity;
  for (let i = 0; i < poly.length; i++) {
    const a = poly[i]!;
    const b = poly[(i + 1) % poly.length]!;
    const dx = b.x - a.x;
    const dy = b.y - a.y;
    const l2 = dx * dx + dy * dy;
    const t = l2 > 1e-12 ? Math.max(0, Math.min(1, ((p.x - a.x) * dx + (p.y - a.y) * dy) / l2)) : 0;
    const d = Math.hypot(p.x - (a.x + t * dx), p.y - (a.y + t * dy));
    if (d < best) best = d;
  }
  return best;
}

function raySlabInterval(o: number, d: number, lo: number, hi: number): [number, number] | null {
  if (Math.abs(d) < 1e-12) {
    return o >= lo && o <= hi ? [-Infinity, Infinity] : null;
  }
  const t1 = (lo - o) / d;
  const t2 = (hi - o) / d;
  return t1 <= t2 ? [t1, t2] : [t2, t1];
}

function rayDiskInterval(origin: Point, v: Point, center: Point, r: number): [number, number] | null {
  const ox = origin.x - center.x;
  const oy = origin.y - center.y;
  const b = ox * v.x + oy * v.y;
  const disc = b * b - (ox * ox + oy * oy - r * r);
  if (disc < 0) return null;
  const s = Math.sqrt(disc);
  return [-b - s, -b + s];
}

function rayPolygonStrokeExit(origin: Point, v: Point, poly: Point[], half: number): number {
  // Stroked shapes use stroke-linejoin: round, so the painted border is the union of
  // radius-`half` capsules along each edge (a circular arc of radius `half` at every vertex).
  const intervals: [number, number][] = [];
  for (let i = 0; i < poly.length; i++) {
    const a = poly[i]!;
    const b = poly[(i + 1) % poly.length]!;
    const disk = rayDiskInterval(origin, v, a, half);
    if (disk && disk[1] >= 0) intervals.push(disk);
    const ex = b.x - a.x;
    const ey = b.y - a.y;
    const len = Math.hypot(ex, ey);
    if (len < 1e-9) continue;
    const tx = ex / len;
    const ty = ey / len;
    const nx = -ty;
    const ny = tx;
    const ox = origin.x - a.x;
    const oy = origin.y - a.y;
    const sInt = raySlabInterval(ox * tx + oy * ty, v.x * tx + v.y * ty, 0, len);
    if (!sInt) continue;
    const nInt = raySlabInterval(ox * nx + oy * ny, v.x * nx + v.y * ny, -half, half);
    if (!nInt) continue;
    const lo = Math.max(sInt[0], nInt[0]);
    const hi = Math.min(sInt[1], nInt[1]);
    if (lo <= hi && hi >= 0) intervals.push([lo, hi]);
  }
  intervals.sort((p, q) => p[0] - q[0]);
  let exit = 0;
  for (const [lo, hi] of intervals) {
    if (lo <= exit + 1e-6) {
      if (hi > exit) exit = hi;
    } else {
      break;
    }
  }
  return Math.min(exit, half * 16);
}

function rayCircleStrokeExit(origin: Point, v: Point, cx: number, cy: number, r: number, half: number): number {
  const ox = origin.x - cx;
  const oy = origin.y - cy;
  const b = ox * v.x + oy * v.y;
  const c0 = ox * ox + oy * oy;
  if (b >= -1e-6) {
    const outer = r + half;
    return Math.min(half * 16, Math.max(0, -b + Math.sqrt(Math.max(0, b * b - (c0 - outer * outer)))));
  }
  const inner = Math.max(0, r - half);
  const disc = b * b - (c0 - inner * inner);
  return disc >= 0 ? Math.min(half * 16, Math.max(0, -b - Math.sqrt(disc))) : 0;
}

function distToEllipse(px: number, py: number, rx: number, ry: number): number {
  const ax = Math.abs(px);
  const ay = Math.abs(py);
  if (rx <= 1e-6 || ry <= 1e-6) return Math.hypot(Math.max(0, ax - rx), Math.max(0, ay - ry));
  let tx = Math.SQRT1_2;
  let ty = Math.SQRT1_2;
  for (let i = 0; i < 8; i++) {
    const x = rx * tx;
    const y = ry * ty;
    const ex = ((rx * rx - ry * ry) * tx * tx * tx) / rx;
    const ey = ((ry * ry - rx * rx) * ty * ty * ty) / ry;
    const qx = ax - ex;
    const qy = ay - ey;
    const r = Math.hypot(y - ey, x - ex);
    const q = Math.hypot(qy, qx);
    if (q <= 1e-12) break;
    tx = Math.max(0, Math.min(1, ((qx * r) / q + ex) / rx));
    ty = Math.max(0, Math.min(1, ((qy * r) / q + ey) / ry));
    const t = Math.hypot(tx, ty);
    if (t <= 1e-12) break;
    tx /= t;
    ty /= t;
  }
  return Math.hypot(ax - rx * tx, ay - ry * ty);
}

function rayEllipseStrokeExit(origin: Point, v: Point, cx: number, cy: number, rx: number, ry: number, half: number): number {
  const ox = origin.x - cx;
  const oy = origin.y - cy;
  const maxT = half * 16;
  let hi = half;
  while (hi < maxT && distToEllipse(ox + hi * v.x, oy + hi * v.y, rx, ry) < half) {
    hi = Math.min(maxT, hi * 2);
  }
  if (distToEllipse(ox + hi * v.x, oy + hi * v.y, rx, ry) < half) return hi;
  let lo = 0;
  for (let i = 0; i < 24; i++) {
    const mid = (lo + hi) / 2;
    if (distToEllipse(ox + mid * v.x, oy + mid * v.y, rx, ry) < half) lo = mid;
    else hi = mid;
  }
  return (lo + hi) / 2;
}

/**
 * Distance to pull an edge head back from its geometric boundary point `tip` (along `-dir`,
 * opposite the arrow direction pointing into `target`) so it lands on the outer painted edge
 * of `target`'s border stroke.
 */
export function edgeTargetOutwardOffset(
  target: EdgeHeadTarget,
  tip: Point,
  dir: Point,
  nodeStyle: NodeElevationStyle = 'elevated'
): number {
  const half = targetBorderStrokeWidth(target, tip, nodeStyle) / 2;
  if (half <= 0) return 0;
  const len = Math.hypot(dir.x, dir.y);
  const ux = len > 1e-6 ? dir.x / len : 0;
  const uy = len > 1e-6 ? dir.y / len : 1;
  const v = { x: -ux, y: -uy };
  const { box, shape } = target;
  const cx = box.x + box.width / 2;
  const cy = box.y + box.height / 2;

  if (shape === 'circle' || shape === 'double-circle') {
    const r = box.width / 2;
    if (Math.abs(Math.hypot(tip.x - cx, tip.y - cy) - r) <= 0.5) {
      return rayCircleStrokeExit(tip, v, cx, cy, r, half);
    }
  } else if (shape === 'f-circ' || shape === 'sm-circ' || shape === 'fr-circ' || shape === 'cross-circ') {
    const r = shape === 'f-circ' || shape === 'sm-circ' ? 13 : 14;
    const symCy = (target.linesCount ?? 0) === 0 ? cy : box.y + 8 + 15;
    if (Math.abs(Math.hypot(tip.x - cx, tip.y - symCy) - r) <= 0.5) {
      return rayCircleStrokeExit(tip, v, cx, symCy, r, half);
    }
    if (Math.abs(box.width - box.height) < 1) {
      const br = box.width / 2;
      if (Math.abs(Math.hypot(tip.x - cx, tip.y - cy) - br) <= 0.5) {
        return rayCircleStrokeExit(tip, v, cx, cy, br, half);
      }
    }
  } else if (shape === 'ellipse') {
    const rx = box.width / 2;
    const ry = box.height / 2;
    if (rx > 1e-4 && ry > 1e-4 && Math.abs(Math.hypot((tip.x - cx) / rx, (tip.y - cy) / ry) - 1) <= 0.05) {
      return rayEllipseStrokeExit(tip, v, cx, cy, rx, ry, half);
    }
  } else if (shape !== 'subgraph') {
    const poly = shapeBoundaryPolygon(box, shape);
    if (poly && distToPolygon(tip, poly) <= 0.5) {
      return rayPolygonStrokeExit(tip, v, poly, half);
    }
  }

  const rectPoly: Point[] = [
    { x: box.x, y: box.y },
    { x: box.x + box.width, y: box.y },
    { x: box.x + box.width, y: box.y + box.height },
    { x: box.x, y: box.y + box.height },
  ];
  if (distToPolygon(tip, rectPoly) <= 0.5) {
    return rayPolygonStrokeExit(tip, v, rectPoly, half);
  }
  return half;
}

/** Pull-back from the head's placed outer tip to where the edge stroke should terminate. */
export function edgeHeadTrim(
  head: ArrowHeadKind,
  dir: Point,
  arrowheadRadius: number = DEFAULT_ARROWHEAD_RADIUS
): number {
  if (head === 'arrow') return arrowheadTrim(DEFAULT_ARROWHEAD_SIDE, arrowheadRadius);
  if (head === 'open') return openArrowheadTrim(OPEN_HEAD_STROKE_WIDTH);
  if (head === 'circle') return CIRCLE_HEAD_RADIUS * 2;
  if (head === 'cross') {
    const len = Math.hypot(dir.x, dir.y);
    const ux = len > 1e-4 ? dir.x / len : 0;
    const uy = len > 1e-4 ? dir.y / len : 1;
    return crossHeadBack(ux, uy);
  }
  return 0;
}

export function trimEdgePoints(points: Point[], startTrim: number, endTrim: number): Point[] {
  const drawPts = points.map((p) => ({ ...p }));
  while (drawPts.length > 2 && Math.hypot(drawPts[1]!.x - drawPts[0]!.x, drawPts[1]!.y - drawPts[0]!.y) <= 1e-4) {
    drawPts.shift();
  }
  while (
    drawPts.length > 2 &&
    Math.hypot(
      drawPts[drawPts.length - 1]!.x - drawPts[drawPts.length - 2]!.x,
      drawPts[drawPts.length - 1]!.y - drawPts[drawPts.length - 2]!.y
    ) <= 1e-4
  ) {
    drawPts.pop();
  }
  if (drawPts.length < 2) return drawPts;
  if (drawPts.length === 2 && startTrim > 0 && endTrim > 0) {
    const p0 = drawPts[0]!;
    const p1 = drawPts[1]!;
    const dx = p1.x - p0.x;
    const dy = p1.y - p0.y;
    const len = Math.hypot(dx, dy);
    if (len <= 1e-4) return drawPts;
    if (startTrim + endTrim >= len) {
      const t = startTrim / (startTrim + endTrim);
      const mid = { x: p0.x + dx * t, y: p0.y + dy * t };
      drawPts[0] = mid;
      drawPts[1] = { ...mid };
      return drawPts;
    }
    drawPts[0] = { x: p0.x + (dx / len) * startTrim, y: p0.y + (dy / len) * startTrim };
    drawPts[1] = { x: p1.x - (dx / len) * endTrim, y: p1.y - (dy / len) * endTrim };
    return drawPts;
  }
  if (startTrim > 0) {
    drawPts[0] = trimEndpoint(drawPts[1]!, drawPts[0]!, startTrim);
  }
  if (endTrim > 0) {
    const lastIdx = drawPts.length - 1;
    drawPts[lastIdx] = trimEndpoint(drawPts[lastIdx - 1]!, drawPts[lastIdx]!, endTrim);
  }
  return drawPts;
}

export function renderEdgeHead(
  head: ArrowHeadKind,
  tip: Point,
  from: Point,
  color: string,
  arrowheadRadius: number = DEFAULT_ARROWHEAD_RADIUS,
  end?: 'start' | 'end'
): string {
  if (head === 'none') return '';
  const { x: ux, y: uy } = unitDirection(from, tip);
  const endAttr = end ? ` data-end="${end}"` : '';

  if (head === 'arrow') {
    const d = buildRoundedArrowheadPath(tip, { x: ux, y: uy }, DEFAULT_ARROWHEAD_SIDE, arrowheadRadius);
    return `<path class="fc-head-arrow"${endAttr} d="${d}" style="fill:${color}"/>`;
  }

  if (head === 'open') {
    const d = buildOpenArrowheadPath(tip, { x: ux, y: uy }, DEFAULT_ARROWHEAD_SIDE, OPEN_HEAD_STROKE_WIDTH);
    return `<path class="fc-head-open"${endAttr} d="${d}" style="stroke:${color}"/>`;
  }

  if (head === 'circle') {
    const { x: cx, y: cy } = circleHeadCenter(tip, { x: ux, y: uy }, CIRCLE_HEAD_RADIUS, CIRCLE_HEAD_STROKE_WIDTH);
    return `<circle class="fc-head-circle"${endAttr} cx="${fmtArrow(cx)}" cy="${fmtArrow(cy)}" r="${CIRCLE_HEAD_RADIUS}" style="stroke:${color}"/>`;
  }

  const d = buildCrossHeadPath(tip, { x: ux, y: uy }, CROSS_HEAD_HALF, CROSS_HEAD_STROKE_WIDTH);
  return `<path class="fc-head-cross"${endAttr} d="${d}" style="stroke:${color}"/>`;
}
