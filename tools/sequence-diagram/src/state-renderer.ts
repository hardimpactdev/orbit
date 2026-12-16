import { decode, esc } from './renderer.ts';
import { DEFAULT_ARROWHEAD_RADIUS, arrowOriginPoint, edgeHeadTrim, edgeTargetOutwardOffset, renderEdgeHead, subgraphEdgeTarget, trimEdgePoints } from './flowchart-renderer.ts';
import { fmt, renderNodeShape, toneVar } from './flowchart-shapes.ts';
import { parseStateDiagram } from './state-parser.ts';
import { layoutStateDiagram } from './state-layout.ts';
import type { EdgeHeadTarget } from './flowchart-renderer.ts';
import type { CanvasStyle, EdgeRoutingStyle, LayoutEdge, LayoutNode, LayoutSubgraph, NodeElevationStyle, NodeShape, OutcomeLabelStyle, Point } from './flowchart-types.ts';
import type { LaidOutStateDiagram, LayoutStateNote, RenderedStateDiagram, StateLimits, StateNodeMeta, StateRenderOptions } from './state-types.ts';

let statePatternCounter = 0;

function stateEscAttr(s: string): string {
  return esc(s).replace(/"/g, '&quot;').replace(/'/g, '&#39;');
}

function stateBuildOrthogonalPath(pts: Point[]): string {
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
  const last = pts[pts.length - 1]!;
  parts.push(`L${fmt(last.x)},${fmt(last.y)}`);
  return parts.join(' ');
}

function stateBuildCurvedPath(pts: Point[]): string {
  if (pts.length < 2) return '';
  if (pts.length === 2) {
    return `M${fmt(pts[0]!.x)},${fmt(pts[0]!.y)} L${fmt(pts[1]!.x)},${fmt(pts[1]!.y)}`;
  }
  if (pts.length === 3) {
    return `M${fmt(pts[0]!.x)},${fmt(pts[0]!.y)} Q${fmt(pts[1]!.x)},${fmt(pts[1]!.y)} ${fmt(pts[2]!.x)},${fmt(pts[2]!.y)}`;
  }
  if (pts.length === 4) {
    return `M${fmt(pts[0]!.x)},${fmt(pts[0]!.y)} C${fmt(pts[1]!.x)},${fmt(pts[1]!.y)} ${fmt(pts[2]!.x)},${fmt(pts[2]!.y)} ${fmt(pts[3]!.x)},${fmt(pts[3]!.y)}`;
  }
  const parts: string[] = [`M${fmt(pts[0]!.x)},${fmt(pts[0]!.y)}`];
  const firstMid = { x: (pts[0]!.x + pts[1]!.x) / 2, y: (pts[0]!.y + pts[1]!.y) / 2 };
  parts.push(`L${fmt(firstMid.x)},${fmt(firstMid.y)}`);
  for (let i = 1; i < pts.length - 1; i++) {
    const curr = pts[i]!;
    const next = pts[i + 1]!;
    const mid = { x: (curr.x + next.x) / 2, y: (curr.y + next.y) / 2 };
    parts.push(`Q${fmt(curr.x)},${fmt(curr.y)} ${fmt(mid.x)},${fmt(mid.y)}`);
  }
  const last = pts[pts.length - 1]!;
  parts.push(`L${fmt(last.x)},${fmt(last.y)}`);
  return parts.join(' ');
}

function stateNodeTarget(ln: LayoutNode, meta: StateNodeMeta | undefined): EdgeHeadTarget {
  const kind = meta?.kind ?? 'state';
  const shape: NodeShape =
    kind === 'start'
      ? 'f-circ'
      : kind === 'end'
        ? 'fr-circ'
        : kind === 'choice'
          ? 'diamond'
          : kind === 'fork' || kind === 'join'
            ? 'fork'
            : 'rect';
  return {
    box: { x: ln.x, y: ln.y, width: ln.width, height: ln.height },
    shape,
    linesCount: kind === 'state' ? ln.lines.length : 0,
  };
}

function renderCompositeFrame(ls: LayoutSubgraph, visualDepth: number): string {
  const { x, y, width: w, height: h, titleLines, subgraph } = ls;
  const cls = visualDepth > 1 ? 'fc-sg fc-sg-nested' : 'fc-sg';
  const parts: string[] = [
    `<g class="fc-subgraph st-composite" data-subgraph="${stateEscAttr(subgraph.id)}">`,
    `<rect class="${cls}" x="${fmt(x)}" y="${fmt(y)}" width="${fmt(w)}" height="${fmt(h)}" rx="10"/>`,
  ];
  titleLines.forEach((line, i) => {
    parts.push(
      `<text class="fc-sg-title" x="${fmt(x + 14)}" y="${fmt(y + 21 + i * 15)}">${esc(decode(line))}</text>`
    );
  });
  parts.push('</g>');
  return parts.join('');
}

function renderStateNode(ln: LayoutNode, meta: StateNodeMeta | undefined): string {
  const kind = meta?.kind ?? 'state';
  const cx = ln.x + ln.width / 2;

  let shapeSvg = '';
  let textSvg = '';

  if (kind === 'start') {
    shapeSvg = renderNodeShape({ ...ln, tone: 'gray', lines: [], node: { ...ln.node, shape: 'f-circ' } });
  } else if (kind === 'end') {
    shapeSvg = renderNodeShape({ ...ln, tone: 'gray', lines: [], node: { ...ln.node, shape: 'fr-circ' } });
  } else if (kind === 'choice') {
    shapeSvg = renderNodeShape({ ...ln, lines: [], decisionKind: 'diamond', node: { ...ln.node, shape: 'diamond' } });
  } else if (kind === 'fork' || kind === 'join') {
    if (meta && !meta.horizontalBar) {
      const fillCol = ln.tone !== 'gray' ? toneVar(ln.tone) : 'var(--text)';
      const shapeClass = `fc-shape fc-solid-marker${ln.tone !== 'gray' ? ' fc-toned' : ''}`;
      shapeSvg = `<rect class="${shapeClass}" x="${fmt(ln.x)}" y="${fmt(ln.y)}" width="${fmt(ln.width)}" height="${fmt(ln.height)}" rx="5" style="fill:${fillCol};stroke:${fillCol}"/>`;
    } else {
      shapeSvg = renderNodeShape({
        ...ln,
        x: ln.x - 4,
        width: ln.width + 8,
        lines: [],
        node: { ...ln.node, shape: 'fork' },
      });
    }
  } else if (meta && meta.descriptionLines.length > 0) {
    shapeSvg = renderNodeShape({ ...ln, node: { ...ln.node, shape: 'rect' } });
    const totalH =
      meta.titleLines.length * meta.titleLineH + meta.descGap + meta.descriptionLines.length * meta.descLineH;
    const topY = ln.y + (ln.height - totalH) / 2;
    const tParts: string[] = [];
    meta.titleLines.forEach((line, idx) => {
      tParts.push(
        `<text class="fc-lbl fc-lbl-strong" x="${fmt(cx)}" y="${fmt(topY + idx * meta.titleLineH + 13)}" text-anchor="middle">${esc(decode(line))}</text>`
      );
    });
    const descTopY = topY + meta.titleLines.length * meta.titleLineH + meta.descGap;
    meta.descriptionLines.forEach((line, idx) => {
      tParts.push(
        `<text class="sub st-sub" x="${fmt(cx)}" y="${fmt(descTopY + idx * meta.descLineH + 10.5)}" text-anchor="middle">${esc(decode(line))}</text>`
      );
    });
    textSvg = tParts.join('');
  } else {
    shapeSvg = renderNodeShape({ ...ln, node: { ...ln.node, shape: 'rect' } });
    const lines = ln.lines;
    if (lines.length > 0) {
      const lineH = 17.5;
      const totalH = lines.length * lineH;
      const startY = ln.y + ln.height / 2 - totalH / 2 + 13;
      textSvg = lines
        .map(
          (line, idx) =>
            `<text class="fc-lbl" x="${fmt(cx)}" y="${fmt(startY + idx * lineH)}" text-anchor="middle">${esc(decode(line))}</text>`
        )
        .join('');
    }
  }

  return `<g class="fc-node st-node" data-node="${stateEscAttr(ln.node.id)}" data-state-kind="${kind}">${shapeSvg}${textSvg}</g>`;
}

function renderTransition(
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

  const placeEnd = (head: LayoutEdge['edge']['endHead'], tipIdx: number, step: 1 | -1, target: EdgeHeadTarget | undefined, which: 'start' | 'end'): number => {
    if (head === 'none') return 0;
    const rawTip = points[tipIdx]!;
    const from = arrowOriginPoint(points, tipIdx, step);
    const dx = rawTip.x - from.x;
    const dy = rawTip.y - from.y;
    const len = Math.hypot(dx, dy);
    const ux = len > 1e-4 ? dx / len : 0;
    const uy = len > 1e-4 ? dy / len : 1;
    const offset = target ? edgeTargetOutwardOffset(target, rawTip, { x: ux, y: uy }, nodeStyle) : 0;
    const tip = { x: rawTip.x - ux * offset, y: rawTip.y - uy * offset };
    headParts.push(renderEdgeHead(head, tip, { x: tip.x - ux, y: tip.y - uy }, strokeColor, arrowheadRadius, which));
    return offset + edgeHeadTrim(head, { x: ux, y: uy }, arrowheadRadius);
  };

  const startTrim = placeEnd(edge.startHead, 0, 1, startTarget, 'start');
  const endTrim = placeEnd(edge.endHead, points.length - 1, -1, endTarget, 'end');
  const drawPts = trimEdgePoints(points, startTrim, endTrim);

  const effectiveRouting: EdgeRoutingStyle = re.routing ?? edgeStyle;
  const d = effectiveRouting === 'curved' ? stateBuildCurvedPath(drawPts) : stateBuildOrthogonalPath(drawPts);
  const pathSvg =
    `<g class="fc-edge-group st-transition" data-edge="${edge.index}" data-routing="${effectiveRouting}">` +
    `<path class="fc-edge" d="${d}" style="stroke:${strokeColor}"/></g>`;
  const headsSvg = headParts.length > 0 ? `<g class="fc-head-group" data-edge="${edge.index}">${headParts.join('')}</g>` : '';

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
    const rx = lines.length > 1 ? 8 : lh / 2;
    const textStartY = lines.length === 1 ? y + 3.8 : y - (lines.length * lineH) / 2 + 11;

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

  return { pathSvg, headsSvg, labelSvg };
}

function renderNoteCard(ln: LayoutStateNote): string {
  const { x, y, width: w, height: h, lines, note } = ln;
  const cx = x + w / 2;
  const lineH = 16;
  const totalH = lines.length * lineH;
  const startY = y + (h - totalH) / 2 + 12;
  const parts: string[] = [
    `<g class="st-note" data-note="${note.index}" data-target="${stateEscAttr(note.target)}" data-side="${note.side}">`,
    `<rect class="note st-note-card" x="${fmt(x)}" y="${fmt(y)}" width="${fmt(w)}" height="${fmt(h)}" rx="9"/>`,
  ];
  lines.forEach((line, idx) => {
    parts.push(
      `<text class="lbl" x="${fmt(cx)}" y="${fmt(startY + idx * lineH)}" text-anchor="middle">${esc(decode(line))}</text>`
    );
  });
  parts.push('</g>');
  return parts.join('');
}

export function renderLaidOutStateDiagram(
  laidState: LaidOutStateDiagram,
  options?: StateRenderOptions
): RenderedStateDiagram {
  const edgeStyle: EdgeRoutingStyle = options?.edgeStyle ?? 'orthogonal';
  const canvasMode: CanvasStyle = options?.canvasMode ?? 'grid';
  const nodeStyle: NodeElevationStyle = options?.nodeStyle ?? 'elevated';
  const outcomeLabelStyle: OutcomeLabelStyle = options?.outcomeLabelStyle ?? 'solid';
  const arrowheadRadius: number = options?.arrowheadRadius ?? DEFAULT_ARROWHEAD_RADIUS;

  const { flowchart: laid, nodeMeta, hiddenRegionIds, dividers, notes } = laidState;
  const patId = `st-dots-${++statePatternCounter}`;
  const out: string[] = [];

  if (canvasMode === 'grid') {
    out.push(
      `<rect class="canvas" width="${laid.width}" height="${laid.height}" rx="14"/>`,
      `<rect width="${laid.width}" height="${laid.height}" rx="14" fill="url(#${patId})"/>`
    );
  }

  if (laid.titleLines.length > 0) {
    const titleParts = laid.titleLines.map(
      (line, idx) =>
        `<text class="fc-chart-title" x="${fmt(laid.width / 2)}" y="${fmt(laid.titleY + idx * 21)}" text-anchor="middle">${esc(decode(line))}</text>`
    );
    out.push(`<g class="fc-title-group">${titleParts.join('')}</g>`);
  }

  // Layer 1: Composite state frames (skipping internal concurrency region wrappers)
  const sgParentMap = new Map<string, string | null>(laid.subgraphs.map((s) => [s.subgraph.id, s.subgraph.parentId]));
  const visibleDepth = (id: string): number => {
    let d = 1;
    let cur = sgParentMap.get(id) ?? null;
    while (cur) {
      if (!hiddenRegionIds.has(cur)) d++;
      cur = sgParentMap.get(cur) ?? null;
    }
    return d;
  };
  let compositeCount = 0;
  for (const ls of laid.subgraphs) {
    if (hiddenRegionIds.has(ls.subgraph.id)) continue;
    compositeCount++;
    out.push(renderCompositeFrame(ls, visibleDepth(ls.subgraph.id)));
  }

  // Layer 1b: Concurrency dividers inside composite frames
  for (const d of dividers) {
    out.push(
      `<line class="st-divider" data-composite="${stateEscAttr(d.compositeId)}" x1="${fmt(d.x1)}" y1="${fmt(d.y1)}" x2="${fmt(d.x2)}" y2="${fmt(d.y2)}"/>`
    );
  }

  // Layer 2: Note connector dashed lines & transition paths
  for (const n of notes) {
    const connPath = stateBuildOrthogonalPath(n.connector);
    if (connPath) {
      out.push(`<path class="st-note-link" data-note="${n.note.index}" d="${connPath}"/>`);
    }
  }

  const nodeTargets = new Map<string, EdgeHeadTarget>(
    laid.nodes.map((ln) => [ln.node.id, stateNodeTarget(ln, nodeMeta.get(ln.node.id))])
  );
  const sgTargets = new Map<string, EdgeHeadTarget>(
    laid.subgraphs.map((ls) => [ls.subgraph.id, subgraphEdgeTarget(ls)])
  );

  const edgeHeads: string[] = [];
  const edgeLabels: string[] = [];
  for (const re of laid.edges) {
    const startTarget = re.edge.fromIsSubgraph ? sgTargets.get(re.edge.from) : nodeTargets.get(re.edge.from);
    const endTarget = re.edge.toIsSubgraph ? sgTargets.get(re.edge.to) : nodeTargets.get(re.edge.to);
    const { pathSvg, headsSvg, labelSvg } = renderTransition(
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

  // Layer 3: State nodes & pseudo-state markers
  for (const ln of laid.nodes) {
    out.push(renderStateNode(ln, nodeMeta.get(ln.node.id)));
  }

  // Layer 4: Note cards
  for (const n of notes) {
    out.push(renderNoteCard(n));
  }

  // Layer 5: Transition heads above frames, nodes, and note cards
  for (const head of edgeHeads) {
    out.push(head);
  }

  // Layer 6: Transition label pills on top of edges
  for (const lbl of edgeLabels) {
    out.push(lbl);
  }

  const defs =
    canvasMode === 'grid'
      ? `<defs><pattern id="${patId}" width="18" height="18" patternUnits="userSpaceOnUse"><circle cx="1.5" cy="1.5" r="1" class="dot"/></pattern></defs>`
      : '';

  const rootCls = `fc-svg st-svg${nodeStyle === 'flat' ? ' fc-flat' : ''}${canvasMode === 'transparent' ? ' fc-transparent' : ''}`;
  const ariaLabel = laid.title ? `State diagram: ${stateEscAttr(laid.title)}` : 'State diagram';
  const svg = `<svg class="${rootCls}" viewBox="0 0 ${laid.width} ${laid.height}" width="${laid.width}" height="${laid.height}" role="img" aria-label="${ariaLabel}">${defs}${out.join('')}</svg>`;

  return {
    svg,
    width: laid.width,
    height: laid.height,
    direction: laid.direction,
    stateCount: laid.nodes.length,
    transitionCount: laid.edges.length,
    compositeCount,
    noteCount: notes.length,
  };
}

export function renderStateDiagramSvg(
  source: string,
  options?: StateRenderOptions
): RenderedStateDiagram {
  const limits: Partial<StateLimits> = {};
  if (options?.maxBytes !== undefined) limits.maxBytes = options.maxBytes;
  if (options?.maxLines !== undefined) limits.maxLines = options.maxLines;
  if (options?.maxNodes !== undefined) limits.maxNodes = options.maxNodes;
  if (options?.maxEdges !== undefined) limits.maxEdges = options.maxEdges;
  if (options?.maxSubgraphs !== undefined) limits.maxSubgraphs = options.maxSubgraphs;
  if (options?.maxSubgraphDepth !== undefined) limits.maxSubgraphDepth = options.maxSubgraphDepth;

  const parsed = parseStateDiagram(source, limits);
  const laid = layoutStateDiagram(parsed, options);
  return renderLaidOutStateDiagram(laid, options);
}
