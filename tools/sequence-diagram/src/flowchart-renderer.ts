import { DEFAULT_ARROWHEAD_RADIUS, arrowOriginPoint, edgeHeadTrim, edgeTargetOutwardOffset, nodeEdgeTarget, renderEdgeHead, subgraphEdgeTarget, trimEdgePoints, unitDirection } from './arrows.ts';
import { decode, esc } from './renderer.ts';
import { parseFlowchart } from './flowchart-parser.ts';
import { layoutFlowchart } from './flowchart-layout.ts';
import { fmt, renderNodeShape, renderOrbitIconChip, toneVar } from './flowchart-shapes.ts';
import type { EdgeHeadTarget } from './arrows.ts';
import type { CanvasStyle, EdgeRoutingStyle, FlowchartLimits, FlowchartRenderOptions, FormattedLine, LayoutEdge, LayoutNode, LayoutSubgraph, NodeElevationStyle, OutcomeLabelStyle, Point, RenderedFlowchart } from './flowchart-types.ts';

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
