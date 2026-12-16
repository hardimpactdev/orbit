import { decode, esc } from './renderer.ts';
import { parseFlowchart } from './flowchart-parser.ts';
import { layoutFlowchart } from './flowchart-layout.ts';
import { fmt, renderNodeShape, renderOrbitIconChip, toneVar } from './flowchart-shapes.ts';
import type { CanvasStyle, EdgeHead, EdgeRoutingStyle, FlowchartLimits, FlowchartRenderOptions, FormattedLine, LayoutEdge, LayoutNode, LayoutSubgraph, NodeElevationStyle, OutcomeLabelStyle, Point, RenderedFlowchart } from './flowchart-types.ts';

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

function renderEdgeHead(head: EdgeHead, tip: Point, from: Point, color: string, arrowheadRadius: number): string {
  if (head === 'none') return '';
  const dx = tip.x - from.x;
  const dy = tip.y - from.y;
  const len = Math.hypot(dx, dy);
  const ux = len > 1e-4 ? dx / len : 0;
  const uy = len > 1e-4 ? dy / len : 1;

  if (head === 'arrow') {
    const d = buildRoundedArrowheadPath(tip, { x: ux, y: uy }, DEFAULT_ARROWHEAD_SIDE, arrowheadRadius);
    return `<path class="fc-head-arrow" d="${d}" style="fill:${color}"/>`;
  }

  if (head === 'circle') {
    const cx = tip.x - ux * 4.5;
    const cy = tip.y - uy * 4.5;
    return `<circle class="fc-head-circle" cx="${fmt(cx)}" cy="${fmt(cy)}" r="4" style="stroke:${color}"/>`;
  }

  // cross (9x9 matching sequence diagram's failed arrow)
  const cx = tip.x - ux * 6.5;
  const cy = tip.y - uy * 6.5;
  const r = 4.5;
  return `<path class="fc-head-cross" d="M${fmt(cx - r)},${fmt(cy - r)} L${fmt(cx + r)},${fmt(cy + r)} M${fmt(cx + r)},${fmt(cy - r)} L${fmt(cx - r)},${fmt(cy + r)}" style="stroke:${color}"/>`;
}

function renderEdge(
  re: LayoutEdge,
  edgeStyle: EdgeRoutingStyle,
  canvasMode: CanvasStyle,
  outcomeLabelStyle: OutcomeLabelStyle,
  arrowheadRadius: number
): { pathSvg: string; labelSvg: string } {
  const { edge, points, tone } = re;
  if (edge.lineStyle === 'invisible' || points.length < 2) {
    return { pathSvg: '', labelSvg: '' };
  }

  const strokeColor = tone ? toneVar(tone) : 'var(--muted)';
  const arrowTrim = arrowheadTrim(DEFAULT_ARROWHEAD_SIDE, arrowheadRadius);
  const headTrim = (h: EdgeHead): number => (h === 'arrow' ? arrowTrim : h === 'circle' ? 8 : h === 'cross' ? 6 : 0);

  const drawPts = points.map((p) => ({ ...p }));
  const startTrim = headTrim(edge.startHead);
  const endTrim = headTrim(edge.endHead);
  if (startTrim > 0 && drawPts.length >= 2) {
    drawPts[0] = trimEndpoint(drawPts[1]!, drawPts[0]!, startTrim);
  }
  if (endTrim > 0 && drawPts.length >= 2) {
    const lastIdx = drawPts.length - 1;
    drawPts[lastIdx] = trimEndpoint(drawPts[lastIdx - 1]!, drawPts[lastIdx]!, endTrim);
  }

  const effectiveRouting: EdgeRoutingStyle = re.routing ?? edgeStyle;
  const d = effectiveRouting === 'curved' ? buildCurvedPath(drawPts) : buildOrthogonalPath(drawPts);
  const cls =
    'fc-edge' +
    (edge.lineStyle === 'dotted' ? ' fc-dotted' : '') +
    (edge.lineStyle === 'thick' ? ' fc-thick' : '');
  const idAttr = edge.id ? ` data-edge-id="${escAttr(edge.id)}"` : '';

  const pathParts: string[] = [
    `<g class="fc-edge-group" data-edge="${edge.index}"${idAttr} data-routing="${effectiveRouting}">`,
    `<path class="${cls}" d="${d}" style="stroke:${strokeColor}"/>`,
  ];

  if (edge.startHead !== 'none') {
    pathParts.push(renderEdgeHead(edge.startHead, points[0]!, arrowOriginPoint(points, 0, 1), strokeColor, arrowheadRadius));
  }
  if (edge.endHead !== 'none') {
    const lastIdx = points.length - 1;
    pathParts.push(
      renderEdgeHead(edge.endHead, points[lastIdx]!, arrowOriginPoint(points, lastIdx, -1), strokeColor, arrowheadRadius)
    );
  }
  pathParts.push('</g>');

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

  return { pathSvg: pathParts.join(''), labelSvg };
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

  // Layer 1: Open subgraph frames
  for (const ls of laid.subgraphs) {
    if (!ls.collapsed) out.push(renderSubgraph(ls));
  }

  // Layer 2: Edge paths & arrowheads (below nodes so arrowheads kiss node borders cleanly)
  const edgeLabels: string[] = [];
  for (const re of laid.edges) {
    const { pathSvg, labelSvg } = renderEdge(re, edgeStyle, canvasMode, outcomeLabelStyle, arrowheadRadius);
    if (pathSvg) out.push(pathSvg);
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

  // Layer 4: Edge label pills on top of edges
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
