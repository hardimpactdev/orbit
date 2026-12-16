import { decode, esc } from './renderer.ts';
import { parseFlowchart } from './flowchart-parser.ts';
import { layoutFlowchart } from './flowchart-layout.ts';
import { fmt, renderNodeShape, renderOrbitIconChip, toneVar } from './flowchart-shapes.ts';
import type { CanvasStyle, EdgeHead, EdgeRoutingStyle, FlowchartLimits, FlowchartRenderOptions, FormattedLine, LayoutEdge, LayoutNode, LayoutSubgraph, NodeElevationStyle, NodeShape, OutcomeLabelStyle, Point, RectBox, RenderedFlowchart } from './flowchart-types.ts';

let patternCounter = 0;

function escAttr(s: string): string {
  return esc(s).replace(/"/g, '&quot;').replace(/'/g, '&#39;');
}

function renderFormattedLine(spans: FormattedLine, baseBold: boolean): string {
  if (spans.length === 1 && !spans[0]!.italic && spans[0]!.bold === baseBold) {
    return esc(decode(spans[0]!.text));
  }
  return spans
    .map((sp) => {
      const content = esc(decode(sp.text));
      const needsBold = sp.bold && !baseBold;
      if (needsBold && sp.italic) return `<tspan class="fc-md-bi">${content}</tspan>`;
      if (needsBold) return `<tspan class="fc-md-b">${content}</tspan>`;
      if (sp.italic) return `<tspan class="fc-md-i">${content}</tspan>`;
      return content;
    })
    .join('');
}

function renderNodeText(ln: LayoutNode): string {
  const { x, y, width: w, height: h, lines, formattedLines, node, decisionKind, textBox } = ln;
  const inlineIcon = node.shape === 'icon' && node.media?.icon ? undefined : node.media?.inlineIcon;
  if (lines.length === 0 && !inlineIcon) return '';
  const lineH = 17.5;
  const textCy = textBox ? textBox.y + textBox.height / 2 : y + h / 2;

  if (lines.length === 0 && inlineIcon) {
    const iconX = textBox ? textBox.x + textBox.width / 2 : x + w / 2;
    return renderOrbitIconChip(inlineIcon, iconX, textCy);
  }

  let iconSvg = '';
  let textX = textBox ? textBox.x + textBox.width / 2 : x + w / 2;
  if (inlineIcon && textBox) {
    iconSvg = renderOrbitIconChip(inlineIcon, textBox.x + 14, textCy);
    textX = textBox.x + 36 + (textBox.width - 36) / 2;
  }

  const totalH = lines.length * lineH;
  const startY = textCy - totalH / 2 + 13;
  const baseBold = decisionKind !== null || node.shape === 'stadium';
  const cls = baseBold ? 'fc-lbl fc-lbl-strong' : 'fc-lbl';

  const textSvg = lines
    .map((line, idx) => {
      const fl = formattedLines[idx];
      const inner = fl ? renderFormattedLine(fl, baseBold) : esc(decode(line));
      return `<text class="${cls}" x="${fmt(textX)}" y="${fmt(startY + idx * lineH)}" text-anchor="middle">${inner}</text>`;
    })
    .join('');

  return iconSvg + textSvg;
}

function renderSubgraph(ls: LayoutSubgraph): string {
  const { x, y, width: w, height: h, titleLines, titleFormattedLines, depth, subgraph, collapsed, collapsedCount } = ls;
  if (collapsed) {
    const badgeText = collapsedCount > 0 ? `+ ${collapsedCount}` : '+';
    const badgeW = Math.max(24, Math.ceil(badgeText.length * 6.5 + 14));
    const badgeH = 20;
    const badgeX = x + w - 14 - badgeW;
    const badgeY = y + h / 2 - badgeH / 2;
    const lineH = 17.5;
    const linesToDraw = titleLines.length > 0 ? titleLines : [subgraph.title || subgraph.id];
    const totalH = linesToDraw.length * lineH;
    const startY = y + h / 2 - totalH / 2 + 13;

    const parts: string[] = [
      `<g class="fc-subgraph fc-subgraph-collapsed" data-subgraph="${escAttr(subgraph.id)}" data-collapsed="true">`,
      `<rect class="fc-shape fc-sg-collapsed" x="${fmt(x)}" y="${fmt(y)}" width="${fmt(w)}" height="${fmt(h)}" rx="10"/>`,
      `<rect class="fc-sg-badge" x="${fmt(badgeX)}" y="${fmt(badgeY)}" width="${fmt(badgeW)}" height="${badgeH}" rx="10"/>`,
      `<text class="fc-sg-badge-text" x="${fmt(badgeX + badgeW / 2)}" y="${fmt(badgeY + 13.5)}" text-anchor="middle">${esc(badgeText)}</text>`,
    ];
    linesToDraw.forEach((line, i) => {
      const fl = titleFormattedLines[i];
      const inner = fl ? renderFormattedLine(fl, true) : esc(decode(line));
      parts.push(
        `<text class="fc-lbl fc-lbl-strong fc-sg-collapsed-title" x="${fmt(x + 16)}" y="${fmt(startY + i * lineH)}">${inner}</text>`
      );
    });
    parts.push('</g>');
    return parts.join('');
  }

  const cls = depth > 1 ? 'fc-sg fc-sg-nested' : 'fc-sg';
  const parts: string[] = [
    `<g class="fc-subgraph" data-subgraph="${escAttr(subgraph.id)}">`,
    `<rect class="${cls}" x="${fmt(x)}" y="${fmt(y)}" width="${fmt(w)}" height="${fmt(h)}" rx="10"/>`,
  ];
  if (titleLines.length > 0) {
    titleLines.forEach((line, i) => {
      const fl = titleFormattedLines[i];
      const inner = fl ? renderFormattedLine(fl, true) : esc(decode(line));
      parts.push(
        `<text class="fc-sg-title" x="${fmt(x + 14)}" y="${fmt(y + 21 + i * 15)}">${inner}</text>`
      );
    });
  }
  parts.push('</g>');
  return parts.join('');
}

function trimEndpoint(a: Point, b: Point, trim: number): Point {
  const dx = b.x - a.x;
  const dy = b.y - a.y;
  const len = Math.hypot(dx, dy);
  if (len <= trim + 1) return a;
  return { x: b.x - (dx / len) * trim, y: b.y - (dy / len) * trim };
}

function buildOrthogonalPath(pts: Point[]): string {
  if (pts.length < 2) return '';
  if (pts.length === 2) {
    return `M${fmt(pts[0]!.x)},${fmt(pts[0]!.y)} L${fmt(pts[1]!.x)},${fmt(pts[1]!.y)}`;
  }

  const parts: string[] = [`M${fmt(pts[0]!.x)},${fmt(pts[0]!.y)}`];
  for (let i = 1; i < pts.length - 1; i++) {
    const prev = pts[i - 1]!;
    const curr = pts[i]!;
    const next = pts[i + 1]!;
    const d1 = Math.hypot(curr.x - prev.x, curr.y - prev.y);
    const d2 = Math.hypot(next.x - curr.x, next.y - curr.y);
    const r = Math.min(10, d1 / 2, d2 / 2);
    if (r < 1) {
      parts.push(`L${fmt(curr.x)},${fmt(curr.y)}`);
      continue;
    }
    const before = {
      x: curr.x - ((curr.x - prev.x) / d1) * r,
      y: curr.y - ((curr.y - prev.y) / d1) * r,
    };
    const after = {
      x: curr.x + ((next.x - curr.x) / d2) * r,
      y: curr.y + ((next.y - curr.y) / d2) * r,
    };
    parts.push(`L${fmt(before.x)},${fmt(before.y)} Q${fmt(curr.x)},${fmt(curr.y)} ${fmt(after.x)},${fmt(after.y)}`);
  }
  const last = pts.at(-1)!;
  parts.push(`L${fmt(last.x)},${fmt(last.y)}`);
  return parts.join(' ');
}

function buildCurvedPath(pts: Point[]): string {
  if (pts.length < 2) return '';
  if (pts.length === 2) {
    return `M${fmt(pts[0]!.x)},${fmt(pts[0]!.y)} L${fmt(pts[1]!.x)},${fmt(pts[1]!.y)}`;
  }
  if (pts.length === 3) {
    const [p0, p1, p2] = pts;
    return `M${fmt(p0!.x)},${fmt(p0!.y)} Q${fmt(p1!.x)},${fmt(p1!.y)} ${fmt(p2!.x)},${fmt(p2!.y)}`;
  }
  if (pts.length === 4) {
    const [p0, p1, p2, p3] = pts;
    return `M${fmt(p0!.x)},${fmt(p0!.y)} C${fmt(p1!.x)},${fmt(p1!.y)} ${fmt(p2!.x)},${fmt(p2!.y)} ${fmt(p3!.x)},${fmt(p3!.y)}`;
  }

  // Smooth quadratic B-spline through segment midpoints: stays inside the obstacle-free corridor.
  const parts: string[] = [`M${fmt(pts[0]!.x)},${fmt(pts[0]!.y)}`];
  const firstMid = { x: (pts[0]!.x + pts[1]!.x) / 2, y: (pts[0]!.y + pts[1]!.y) / 2 };
  parts.push(`L${fmt(firstMid.x)},${fmt(firstMid.y)}`);
  for (let i = 1; i < pts.length - 1; i++) {
    const curr = pts[i]!;
    const next = pts[i + 1]!;
    const mid = { x: (curr.x + next.x) / 2, y: (curr.y + next.y) / 2 };
    parts.push(`Q${fmt(curr.x)},${fmt(curr.y)} ${fmt(mid.x)},${fmt(mid.y)}`);
  }
  const last = pts.at(-1)!;
  parts.push(`L${fmt(last.x)},${fmt(last.y)}`);
  return parts.join(' ');
}

export const DEFAULT_ARROWHEAD_SIDE = 10;
export const DEFAULT_ARROWHEAD_RADIUS = 1.5;

const ARROWHEAD_SQRT3 = Math.sqrt(3);

// Keep in sync with tools/sequence-diagram/src/flowchart.css (all stroked shapes use stroke-linejoin: round).
const SHAPE_STROKE_WIDTH = 1;
const FLAT_SHAPE_STROKE_WIDTH = 1.25;
const SUBGRAPH_STROKE_WIDTH = 1;
const BRACE_STROKE_WIDTH = 1.5;
const CIRCLE_HEAD_RADIUS = 4;
const CIRCLE_HEAD_STROKE_WIDTH = 1.6;
const CIRCLE_HEAD_OUTER_RADIUS = CIRCLE_HEAD_RADIUS + CIRCLE_HEAD_STROKE_WIDTH / 2;
const CROSS_HEAD_HALF = 4.5;
const CROSS_HEAD_STROKE_WIDTH = 1.8;

export interface EdgeHeadTarget {
  box: RectBox;
  shape: NodeShape | 'subgraph';
  collapsed?: boolean | undefined;
  linesCount?: number | undefined;
}

function fmtArrow(n: number): string {
  const rounded = Math.round(n * 10000) / 10000;
  return Object.is(rounded, -0) ? '0' : String(rounded);
}

function clampArrowRadius(side: number, radius: number): number {
  const raw = Number.isFinite(radius) ? radius : DEFAULT_ARROWHEAD_RADIUS;
  return Math.max(0, Math.min(raw, side / (2 * ARROWHEAD_SQRT3)));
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

function unitDirection(from: Point, to: Point): Point {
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

function crossHeadBack(ux: number, uy: number): number {
  return CROSS_HEAD_HALF * (Math.abs(ux) + Math.abs(uy)) + CROSS_HEAD_STROKE_WIDTH / 2;
}

/** Pull-back from the head's placed outer tip to where the edge stroke should terminate. */
export function edgeHeadTrim(head: EdgeHead, dir: Point, arrowheadRadius: number): number {
  if (head === 'arrow') return arrowheadTrim(DEFAULT_ARROWHEAD_SIDE, arrowheadRadius);
  if (head === 'circle') return 8;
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
  head: EdgeHead,
  tip: Point,
  from: Point,
  color: string,
  arrowheadRadius: number,
  end?: 'start' | 'end'
): string {
  if (head === 'none') return '';
  const { x: ux, y: uy } = unitDirection(from, tip);
  const endAttr = end ? ` data-end="${end}"` : '';

  if (head === 'arrow') {
    const d = buildRoundedArrowheadPath(tip, { x: ux, y: uy }, DEFAULT_ARROWHEAD_SIDE, arrowheadRadius);
    return `<path class="fc-head-arrow"${endAttr} d="${d}" style="fill:${color}"/>`;
  }

  if (head === 'circle') {
    const cx = tip.x - ux * CIRCLE_HEAD_OUTER_RADIUS;
    const cy = tip.y - uy * CIRCLE_HEAD_OUTER_RADIUS;
    return `<circle class="fc-head-circle"${endAttr} cx="${fmtArrow(cx)}" cy="${fmtArrow(cy)}" r="${CIRCLE_HEAD_RADIUS}" style="stroke:${color}"/>`;
  }

  // cross (9x9 matching sequence diagram's failed arrow, with round caps flush against `tip`)
  const back = crossHeadBack(ux, uy);
  const cx = tip.x - ux * back;
  const cy = tip.y - uy * back;
  const r = CROSS_HEAD_HALF;
  return `<path class="fc-head-cross"${endAttr} d="M${fmtArrow(cx - r)},${fmtArrow(cy - r)} L${fmtArrow(cx + r)},${fmtArrow(cy + r)} M${fmtArrow(cx + r)},${fmtArrow(cy - r)} L${fmtArrow(cx - r)},${fmtArrow(cy + r)}" style="stroke:${color}"/>`;
}

function renderEdge(
  re: LayoutEdge,
  edgeStyle: EdgeRoutingStyle,
  canvasMode: CanvasStyle,
  nodeStyle: NodeElevationStyle,
  outcomeLabelStyle: OutcomeLabelStyle,
  arrowheadRadius: number,
  startTarget: EdgeHeadTarget | undefined,
  endTarget: EdgeHeadTarget | undefined
): { pathSvg: string; headsSvg: string; labelSvg: string } {
  const { edge, points, tone } = re;
  if (edge.lineStyle === 'invisible' || points.length < 2) {
    return { pathSvg: '', headsSvg: '', labelSvg: '' };
  }

  const strokeColor = tone ? toneVar(tone) : 'var(--muted)';
  const headParts: string[] = [];

  let startTrim = 0;
  if (edge.startHead !== 'none') {
    const rawTip = points[0]!;
    const from = arrowOriginPoint(points, 0, 1);
    const dir = unitDirection(from, rawTip);
    const offset = startTarget ? edgeTargetOutwardOffset(startTarget, rawTip, dir, nodeStyle) : 0;
    const tip = { x: rawTip.x - dir.x * offset, y: rawTip.y - dir.y * offset };
    startTrim = offset + edgeHeadTrim(edge.startHead, dir, arrowheadRadius);
    headParts.push(renderEdgeHead(edge.startHead, tip, { x: tip.x - dir.x, y: tip.y - dir.y }, strokeColor, arrowheadRadius, 'start'));
  }

  let endTrim = 0;
  if (edge.endHead !== 'none') {
    const lastIdx = points.length - 1;
    const rawTip = points[lastIdx]!;
    const from = arrowOriginPoint(points, lastIdx, -1);
    const dir = unitDirection(from, rawTip);
    const offset = endTarget ? edgeTargetOutwardOffset(endTarget, rawTip, dir, nodeStyle) : 0;
    const tip = { x: rawTip.x - dir.x * offset, y: rawTip.y - dir.y * offset };
    endTrim = offset + edgeHeadTrim(edge.endHead, dir, arrowheadRadius);
    headParts.push(renderEdgeHead(edge.endHead, tip, { x: tip.x - dir.x, y: tip.y - dir.y }, strokeColor, arrowheadRadius, 'end'));
  }

  const drawPts = trimEdgePoints(points, startTrim, endTrim);
  const effectiveRouting: EdgeRoutingStyle = re.routing ?? edgeStyle;
  const d = effectiveRouting === 'curved' ? buildCurvedPath(drawPts) : buildOrthogonalPath(drawPts);
  const cls =
    'fc-edge' +
    (edge.lineStyle === 'dotted' ? ' fc-dotted' : '') +
    (edge.lineStyle === 'thick' ? ' fc-thick' : '');
  const idAttr = edge.id ? ` data-edge-id="${escAttr(edge.id)}"` : '';

  const pathSvg =
    `<g class="fc-edge-group" data-edge="${edge.index}"${idAttr} data-routing="${effectiveRouting}">` +
    `<path class="${cls}" d="${d}" style="stroke:${strokeColor}"/></g>`;
  const headsSvg = headParts.length > 0 ? `<g class="fc-head-group" data-edge="${edge.index}"${idAttr}>${headParts.join('')}</g>` : '';

  let labelSvg = '';
  if (re.label) {
    const { x, y, width: lw, height: lh, lines, formattedLines, step } = re.label;
    const isSolid = tone !== null && outcomeLabelStyle === 'solid';
    const pillBg = isSolid ? toneVar(tone) : canvasMode === 'transparent' ? 'var(--card)' : 'var(--canvas)';
    const borderCol = isSolid
      ? toneVar(tone)
      : tone
        ? `color-mix(in srgb,${toneVar(tone)} 55%,transparent)`
        : 'color-mix(in srgb,var(--border) 82%,transparent)';
    const pillCls = isSolid ? 'fc-epill fc-epill-solid' : 'fc-epill';
    const lblCls = isSolid ? 'fc-elbl fc-elbl-solid' : 'fc-elbl';
    const lblStyle = isSolid ? '' : ` style="fill:${tone ? toneVar(tone) : 'var(--muted)'}"`;
    const lineH = 14.5;
    const rx = lines.length > 1 ? 8 : lh / 2;

    const lParts: string[] = [
      `<g class="fc-elbl-group" data-edge="${edge.index}"${idAttr}${tone ? ` data-tone="${tone}"` : ''}${step !== null ? ` data-step="${step}"` : ''}>`,
      `<rect class="${pillCls}" x="${fmt(x - lw / 2)}" y="${fmt(y - lh / 2)}" width="${fmt(lw)}" height="${fmt(lh)}" rx="${fmt(rx)}" style="fill:${pillBg};stroke:${borderCol}"/>`,
    ];

    if (lines.length === 0 && step !== null) {
      lParts.push(
        `<text class="${lblCls} fc-step-num" x="${fmt(x)}" y="${fmt(y + 3.8)}" text-anchor="middle"${lblStyle}>${step}</text>`
      );
    } else {
      let textX = x;
      if (step !== null) {
        const badgeCx = x - lw / 2 + 10.5;
        const badgeFill = isSolid
          ? 'color-mix(in srgb,var(--fc-solid-ink) 20%,transparent)'
          : 'color-mix(in srgb,var(--lane) 90%,var(--card))';
        const badgeStroke = isSolid ? 'var(--fc-solid-ink)' : borderCol;
        lParts.push(
          `<circle class="fc-step-badge" cx="${fmt(badgeCx)}" cy="${fmt(y)}" r="7" style="fill:${badgeFill};stroke:${badgeStroke}"/>`,
          `<text class="${lblCls} fc-step-num" x="${fmt(badgeCx)}" y="${fmt(y + 3.2)}" text-anchor="middle"${lblStyle}>${step}</text>`
        );
        textX = x + 8;
      }
      const textStartY = lines.length === 1 ? y + 3.8 : y - (lines.length * lineH) / 2 + 11;
      lines.forEach((line, idx) => {
        const fl = formattedLines[idx];
        const inner = fl ? renderFormattedLine(fl, true) : esc(decode(line));
        lParts.push(
          `<text class="${lblCls}" x="${fmt(textX)}" y="${fmt(textStartY + idx * lineH)}" text-anchor="middle"${lblStyle}>${inner}</text>`
        );
      });
    }
    lParts.push('</g>');
    labelSvg = lParts.join('');
  }

  return { pathSvg, headsSvg, labelSvg };
}

export function renderFlowchartSvg(
  source: string,
  options?: FlowchartRenderOptions
): RenderedFlowchart {
  const edgeStyle: EdgeRoutingStyle = options?.edgeStyle ?? 'orthogonal';
  const canvasMode: CanvasStyle = options?.canvasMode ?? 'grid';
  const nodeStyle: NodeElevationStyle = options?.nodeStyle ?? 'elevated';
  const outcomeLabelStyle: OutcomeLabelStyle = options?.outcomeLabelStyle ?? 'solid';
  const arrowheadRadius: number = options?.arrowheadRadius ?? DEFAULT_ARROWHEAD_RADIUS;

  const limits: Partial<FlowchartLimits> = {};
  if (options?.maxBytes !== undefined) limits.maxBytes = options.maxBytes;
  if (options?.maxLines !== undefined) limits.maxLines = options.maxLines;
  if (options?.maxNodes !== undefined) limits.maxNodes = options.maxNodes;
  if (options?.maxEdges !== undefined) limits.maxEdges = options.maxEdges;
  if (options?.maxSubgraphs !== undefined) limits.maxSubgraphs = options.maxSubgraphs;
  if (options?.maxSubgraphDepth !== undefined) limits.maxSubgraphDepth = options.maxSubgraphDepth;

  const parsed = parseFlowchart(source, limits);
  const laid = layoutFlowchart(parsed, options);

  const patId = `fc-dots-${++patternCounter}`;
  const out: string[] = [];

  if (canvasMode === 'grid') {
    out.push(
      `<rect class="canvas" width="${laid.width}" height="${laid.height}" rx="14"/>`,
      `<rect width="${laid.width}" height="${laid.height}" rx="14" fill="url(#${patId})"/>`
    );
  }

  // Optional chart title from YAML front matter / init directive
  if (laid.titleLines.length > 0) {
    const titleParts = laid.titleLines.map(
      (line, idx) =>
        `<text class="fc-chart-title" x="${fmt(laid.width / 2)}" y="${fmt(laid.titleY + idx * 21)}" text-anchor="middle">${esc(decode(line))}</text>`
    );
    out.push(`<g class="fc-title-group">${titleParts.join('')}</g>`);
  }

  const nodeTargets = new Map<string, EdgeHeadTarget>(laid.nodes.map((ln) => [ln.node.id, nodeEdgeTarget(ln)]));
  const sgTargets = new Map<string, EdgeHeadTarget>(laid.subgraphs.map((ls) => [ls.subgraph.id, subgraphEdgeTarget(ls)]));

  // Layer 1: Open subgraph frames
  for (const ls of laid.subgraphs) {
    if (!ls.collapsed) out.push(renderSubgraph(ls));
  }

  // Layer 2: Edge paths (heads are emitted after nodes so nothing paints over them)
  const edgeHeads: string[] = [];
  const edgeLabels: string[] = [];
  for (const re of laid.edges) {
    const startTarget = re.edge.fromIsSubgraph ? sgTargets.get(re.edge.from) : nodeTargets.get(re.edge.from);
    const endTarget = re.edge.toIsSubgraph ? sgTargets.get(re.edge.to) : nodeTargets.get(re.edge.to);
    const { pathSvg, headsSvg, labelSvg } = renderEdge(
      re,
      edgeStyle,
      canvasMode,
      nodeStyle,
      outcomeLabelStyle,
      arrowheadRadius,
      startTarget,
      endTarget
    );
    if (pathSvg) out.push(pathSvg);
    if (headsSvg) edgeHeads.push(headsSvg);
    if (labelSvg) edgeLabels.push(labelSvg);
  }

  // Layer 3: Nodes and collapsed subgraph boxes
  for (const ls of laid.subgraphs) {
    if (ls.collapsed) out.push(renderSubgraph(ls));
  }
  for (const ln of laid.nodes) {
    out.push(
      `<g class="fc-node" data-node="${escAttr(ln.node.id)}">${renderNodeShape(ln)}${renderNodeText(ln)}</g>`
    );
  }

  // Layer 4: Edge heads above nodes, collapsed subgraphs, and frames
  for (const head of edgeHeads) {
    out.push(head);
  }

  // Layer 5: Edge label pills on top of edges
  for (const lbl of edgeLabels) {
    out.push(lbl);
  }

  const defs =
    canvasMode === 'grid'
      ? `<defs><pattern id="${patId}" width="18" height="18" patternUnits="userSpaceOnUse"><circle cx="1.5" cy="1.5" r="1" class="dot"/></pattern></defs>`
      : '';

  const rootCls = `fc-svg${nodeStyle === 'flat' ? ' fc-flat' : ''}${canvasMode === 'transparent' ? ' fc-transparent' : ''}`;
  const ariaLabel = laid.title ? `Flowchart: ${escAttr(laid.title)}` : 'Flowchart diagram';
  const svg = `<svg class="${rootCls}" viewBox="0 0 ${laid.width} ${laid.height}" width="${laid.width}" height="${laid.height}" role="img" aria-label="${ariaLabel}">${defs}${out.join('')}</svg>`;

  return {
    svg,
    width: laid.width,
    height: laid.height,
    direction: laid.direction,
    nodeCount: laid.nodes.length,
    edgeCount: laid.edges.length,
    subgraphCount: laid.subgraphs.length,
  };
}
