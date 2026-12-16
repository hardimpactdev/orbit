import { decode, esc } from './renderer.ts';
import { parseFlowchart } from './flowchart-parser.ts';
import { layoutFlowchart } from './flowchart-layout.ts';
import type { CanvasStyle, EdgeHead, EdgeRoutingStyle, FlowchartLimits, FlowchartRenderOptions, LayoutEdge, LayoutNode, LayoutSubgraph, NodeElevationStyle, OrbitTone, OutcomeLabelStyle, Point, RenderedFlowchart } from './flowchart-types.ts';

let patternCounter = 0;

function escAttr(s: string): string {
  return esc(s).replace(/"/g, '&quot;').replace(/'/g, '&#39;');
}

function fmt(n: number): string {
  return Number.isInteger(n) ? String(n) : n.toFixed(1).replace(/\.0$/, '');
}

function toneVar(tone: OrbitTone): string {
  return `var(--${tone})`;
}

function nodeFillStyle(tone: OrbitTone): string {
  if (tone === 'gray') return '';
  const c = toneVar(tone);
  return ` style="fill:color-mix(in srgb,${c} 11%,var(--card));stroke:color-mix(in srgb,${c} 58%,var(--border))"`;
}

function renderNodeShape(ln: LayoutNode): string {
  const { x, y, width: w, height: h, node, tone, decisionKind } = ln;
  const cx = x + w / 2;
  const cy = y + h / 2;
  const style = nodeFillStyle(tone);
  const shapeClass = `fc-shape${tone !== 'gray' ? ' fc-toned' : ''}`;

  if (decisionKind === 'card') {
    const accent = tone === 'gray' ? 'var(--amber)' : toneVar(tone);
    const pillW = 76;
    const pillH = 16;
    const pillX = cx - pillW / 2;
    const pillY = y + 7;
    const gx = pillX + 10;
    const gy = pillY + pillH / 2;
    return (
      `<rect class="${shapeClass}" x="${fmt(x)}" y="${fmt(y)}" width="${fmt(w)}" height="${fmt(h)}" rx="10"${style}/>` +
      `<rect class="fc-dpill" x="${fmt(pillX)}" y="${fmt(pillY)}" width="${pillW}" height="${pillH}" rx="8" style="fill:color-mix(in srgb,${accent} 16%,var(--card));stroke:color-mix(in srgb,${accent} 50%,transparent)"/>` +
      `<path class="fc-dglyph" d="M${fmt(gx)},${fmt(gy - 4)} L${fmt(gx + 4)},${fmt(gy)} L${fmt(gx)},${fmt(gy + 4)} L${fmt(gx - 4)},${fmt(gy)} Z" style="stroke:${accent};fill:color-mix(in srgb,${accent} 24%,transparent)"/>` +
      `<text class="fc-dtag" x="${fmt(pillX + 45)}" y="${fmt(pillY + 11)}" text-anchor="middle" style="fill:${accent}">DECISION</text>`
    );
  }

  if (decisionKind === 'diamond') {
    const pts = `${fmt(cx)},${fmt(y)} ${fmt(x + w)},${fmt(cy)} ${fmt(cx)},${fmt(y + h)} ${fmt(x)},${fmt(cy)}`;
    return `<polygon class="${shapeClass}" points="${pts}"${style}/>`;
  }

  switch (node.shape) {
    case 'rounded':
      return `<rect class="${shapeClass}" x="${fmt(x)}" y="${fmt(y)}" width="${fmt(w)}" height="${fmt(h)}" rx="14"${style}/>`;
    case 'stadium':
      return `<rect class="${shapeClass}" x="${fmt(x)}" y="${fmt(y)}" width="${fmt(w)}" height="${fmt(h)}" rx="${fmt(h / 2)}"${style}/>`;
    case 'subroutine': {
      const inset = 10;
      const lineStyle = tone !== 'gray' ? ` style="stroke:color-mix(in srgb,${toneVar(tone)} 58%,var(--border))"` : '';
      return (
        `<rect class="${shapeClass}" x="${fmt(x)}" y="${fmt(y)}" width="${fmt(w)}" height="${fmt(h)}" rx="7"${style}/>` +
        `<line class="fc-inner" x1="${fmt(x + inset)}" y1="${fmt(y)}" x2="${fmt(x + inset)}" y2="${fmt(y + h)}"${lineStyle}/>` +
        `<line class="fc-inner" x1="${fmt(x + w - inset)}" y1="${fmt(y)}" x2="${fmt(x + w - inset)}" y2="${fmt(y + h)}"${lineStyle}/>`
      );
    }
    case 'cylinder': {
      const rx = w / 2;
      const ry = Math.min(10, h * 0.17);
      const topY = y + ry;
      const botY = y + h - ry;
      const d =
        `M${fmt(x)},${fmt(topY)} ` +
        `A${fmt(rx)},${fmt(ry)} 0 0,1 ${fmt(x + w)},${fmt(topY)} ` +
        `V${fmt(botY)} ` +
        `A${fmt(rx)},${fmt(ry)} 0 0,1 ${fmt(x)},${fmt(botY)} Z`;
      const rimStyle = tone !== 'gray' ? ` style="stroke:color-mix(in srgb,${toneVar(tone)} 58%,var(--border))"` : '';
      return (
        `<path class="${shapeClass}" d="${d}"${style}/>` +
        `<path class="fc-inner" d="M${fmt(x)},${fmt(topY)} A${fmt(rx)},${fmt(ry)} 0 0,0 ${fmt(x + w)},${fmt(topY)}"${rimStyle}/>`
      );
    }
    case 'circle':
      return `<circle class="${shapeClass}" cx="${fmt(cx)}" cy="${fmt(cy)}" r="${fmt(w / 2)}"${style}/>`;
    case 'double-circle': {
      const r = w / 2;
      const innerStyle = tone !== 'gray' ? ` style="stroke:color-mix(in srgb,${toneVar(tone)} 58%,var(--border))"` : '';
      return (
        `<circle class="${shapeClass}" cx="${fmt(cx)}" cy="${fmt(cy)}" r="${fmt(r)}"${style}/>` +
        `<circle class="fc-inner" cx="${fmt(cx)}" cy="${fmt(cy)}" r="${fmt(Math.max(4, r - 5))}"${innerStyle}/>`
      );
    }
    case 'hexagon': {
      const cut = Math.min(16, h * 0.36);
      const pts = [
        `${fmt(x + cut)},${fmt(y)}`,
        `${fmt(x + w - cut)},${fmt(y)}`,
        `${fmt(x + w)},${fmt(cy)}`,
        `${fmt(x + w - cut)},${fmt(y + h)}`,
        `${fmt(x + cut)},${fmt(y + h)}`,
        `${fmt(x)},${fmt(cy)}`,
      ].join(' ');
      return `<polygon class="${shapeClass}" points="${pts}"${style}/>`;
    }
    case 'parallelogram': {
      const sk = Math.min(15, w * 0.16);
      const pts = `${fmt(x + sk)},${fmt(y)} ${fmt(x + w)},${fmt(y)} ${fmt(x + w - sk)},${fmt(y + h)} ${fmt(x)},${fmt(y + h)}`;
      return `<polygon class="${shapeClass}" points="${pts}"${style}/>`;
    }
    case 'parallelogram-alt': {
      const sk = Math.min(15, w * 0.16);
      const pts = `${fmt(x)},${fmt(y)} ${fmt(x + w - sk)},${fmt(y)} ${fmt(x + w)},${fmt(y + h)} ${fmt(x + sk)},${fmt(y + h)}`;
      return `<polygon class="${shapeClass}" points="${pts}"${style}/>`;
    }
    case 'trapezoid': {
      const sk = Math.min(15, w * 0.16);
      const pts = `${fmt(x + sk)},${fmt(y)} ${fmt(x + w - sk)},${fmt(y)} ${fmt(x + w)},${fmt(y + h)} ${fmt(x)},${fmt(y + h)}`;
      return `<polygon class="${shapeClass}" points="${pts}"${style}/>`;
    }
    case 'trapezoid-alt': {
      const sk = Math.min(15, w * 0.16);
      const pts = `${fmt(x)},${fmt(y)} ${fmt(x + w)},${fmt(y)} ${fmt(x + w - sk)},${fmt(y + h)} ${fmt(x + sk)},${fmt(y + h)}`;
      return `<polygon class="${shapeClass}" points="${pts}"${style}/>`;
    }
    case 'asymmetric': {
      const notch = Math.min(14, w * 0.16);
      const pts = `${fmt(x)},${fmt(y)} ${fmt(x + w)},${fmt(y)} ${fmt(x + w)},${fmt(y + h)} ${fmt(x)},${fmt(y + h)} ${fmt(x + notch)},${fmt(cy)}`;
      return `<polygon class="${shapeClass}" points="${pts}"${style}/>`;
    }
    case 'rect':
    default:
      return `<rect class="${shapeClass}" x="${fmt(x)}" y="${fmt(y)}" width="${fmt(w)}" height="${fmt(h)}" rx="10"${style}/>`;
  }
}

function renderNodeText(ln: LayoutNode): string {
  const { x, y, width: w, height: h, lines, node, decisionKind } = ln;
  const lineH = 17.5;
  const textX = x + w / 2;
  const yOffset = node.shape === 'cylinder' ? 4 : decisionKind === 'card' ? 8 : 0;
  const totalH = lines.length * lineH;
  const startY = y + h / 2 - totalH / 2 + 13 + yOffset;
  const cls = decisionKind !== null || node.shape === 'stadium' ? 'fc-lbl fc-lbl-strong' : 'fc-lbl';

  return lines
    .map(
      (line, idx) =>
        `<text class="${cls}" x="${fmt(textX)}" y="${fmt(startY + idx * lineH)}" text-anchor="middle">${esc(decode(line))}</text>`
    )
    .join('');
}

function renderSubgraph(ls: LayoutSubgraph): string {
  const { x, y, width: w, height: h, titleLines, depth, subgraph } = ls;
  const cls = depth > 1 ? 'fc-sg fc-sg-nested' : 'fc-sg';
  const parts: string[] = [
    `<g class="fc-subgraph" data-subgraph="${escAttr(subgraph.id)}">`,
    `<rect class="${cls}" x="${fmt(x)}" y="${fmt(y)}" width="${fmt(w)}" height="${fmt(h)}" rx="10"/>`,
  ];
  if (titleLines.length > 0) {
    titleLines.forEach((line, i) => {
      parts.push(
        `<text class="fc-sg-title" x="${fmt(x + 14)}" y="${fmt(y + 21 + i * 15)}">${esc(decode(line))}</text>`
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

function renderEdgeHead(head: EdgeHead, tip: Point, from: Point, color: string): string {
  if (head === 'none') return '';
  const dx = tip.x - from.x;
  const dy = tip.y - from.y;
  const len = Math.hypot(dx, dy);
  const ux = len > 1e-4 ? dx / len : 0;
  const uy = len > 1e-4 ? dy / len : 1;
  const px = -uy;
  const py = ux;

  if (head === 'arrow') {
    const back = 9;
    const half = 5;
    const p1 = { x: tip.x - ux * back + px * half, y: tip.y - uy * back + py * half };
    const p2 = { x: tip.x - ux * back - px * half, y: tip.y - uy * back - py * half };
    return `<polygon class="fc-head-arrow" points="${fmt(tip.x)},${fmt(tip.y)} ${fmt(p1.x)},${fmt(p1.y)} ${fmt(p2.x)},${fmt(p2.y)}" style="fill:${color}"/>`;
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
  outcomeLabelStyle: OutcomeLabelStyle
): { pathSvg: string; labelSvg: string } {
  const { edge, points, tone } = re;
  if (edge.lineStyle === 'invisible' || points.length < 2) {
    return { pathSvg: '', labelSvg: '' };
  }

  const strokeColor = tone ? toneVar(tone) : 'var(--muted)';
  const headTrim = (h: EdgeHead): number => (h === 'arrow' ? 7 : h === 'circle' ? 8 : h === 'cross' ? 6 : 0);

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

  const d = edgeStyle === 'curved' ? buildCurvedPath(drawPts) : buildOrthogonalPath(drawPts);
  const cls =
    'fc-edge' +
    (edge.lineStyle === 'dotted' ? ' fc-dotted' : '') +
    (edge.lineStyle === 'thick' ? ' fc-thick' : '');

  const pathParts: string[] = [
    `<g class="fc-edge-group" data-edge="${edge.index}">`,
    `<path class="${cls}" d="${d}" style="stroke:${strokeColor}"/>`,
  ];

  if (edge.startHead !== 'none') {
    pathParts.push(renderEdgeHead(edge.startHead, points[0]!, points[1]!, strokeColor));
  }
  if (edge.endHead !== 'none') {
    pathParts.push(
      renderEdgeHead(edge.endHead, points[points.length - 1]!, points[points.length - 2]!, strokeColor)
    );
  }
  pathParts.push('</g>');

  let labelSvg = '';
  if (re.label) {
    const { x, y, width: lw, height: lh, lines } = re.label;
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
    const textStartY = lines.length === 1 ? y + 3.8 : y - (lines.length * lineH) / 2 + 11;
    const rx = lines.length > 1 ? 8 : lh / 2;

    const lParts: string[] = [
      `<g class="fc-elbl-group" data-edge="${edge.index}"${tone ? ` data-tone="${tone}"` : ''}>`,
      `<rect class="${pillCls}" x="${fmt(x - lw / 2)}" y="${fmt(y - lh / 2)}" width="${fmt(lw)}" height="${fmt(lh)}" rx="${fmt(rx)}" style="fill:${pillBg};stroke:${borderCol}"/>`,
    ];
    lines.forEach((line, idx) => {
      lParts.push(
        `<text class="${lblCls}" x="${fmt(x)}" y="${fmt(textStartY + idx * lineH)}" text-anchor="middle"${lblStyle}>${esc(decode(line))}</text>`
      );
    });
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

  const limits: Partial<FlowchartLimits> = {};
  if (options?.maxBytes !== undefined) limits.maxBytes = options.maxBytes;
  if (options?.maxLines !== undefined) limits.maxLines = options.maxLines;
  if (options?.maxNodes !== undefined) limits.maxNodes = options.maxNodes;
  if (options?.maxEdges !== undefined) limits.maxEdges = options.maxEdges;
  if (options?.maxSubgraphs !== undefined) limits.maxSubgraphs = options.maxSubgraphs;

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

  // Layer 1: Subgraph frames
  for (const ls of laid.subgraphs) {
    out.push(renderSubgraph(ls));
  }

  // Layer 2: Edge paths & arrowheads (below nodes so arrowheads kiss node borders cleanly)
  const edgeLabels: string[] = [];
  for (const re of laid.edges) {
    const { pathSvg, labelSvg } = renderEdge(re, edgeStyle, canvasMode, outcomeLabelStyle);
    if (pathSvg) out.push(pathSvg);
    if (labelSvg) edgeLabels.push(labelSvg);
  }

  // Layer 3: Nodes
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
  const svg = `<svg class="${rootCls}" viewBox="0 0 ${laid.width} ${laid.height}" width="${laid.width}" height="${laid.height}" role="img" aria-label="Flowchart diagram">${defs}${out.join('')}</svg>`;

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
