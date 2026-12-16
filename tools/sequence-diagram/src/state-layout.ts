import { layoutFlowchart, measureTextWidth, wrapText } from './flowchart-layout.ts';
import type { FlowchartDirection, FlowEdge, FlowNode, FlowSubgraph, LaidOutFlowchart, LayoutNode, LayoutSubgraph, NodeColorMode, OrbitTone, ParsedFlowchart, Point, RectBox } from './flowchart-types.ts';
import type { LaidOutStateDiagram, LayoutStateDivider, LayoutStateNote, ParsedStateDiagram, StateComposite, StateNode, StateNodeMeta, StateRegion, StateRenderOptions } from './state-types.ts';

const STATE_CANVAS_PAD = 28;
const TITLE_FONT_SIZE = 13;
const STATE_TITLE_LINE_H = 17.5;
const DESC_FONT_SIZE = 10.5;
const DESC_LINE_H = 15;
const DESC_GAP = 6;
const CARD_PAD_X = 17;
const CARD_PAD_Y = 11;
const CARD_MAX_TEXT_W = 268;
const CARD_MIN_W = 92;

const START_RADIUS = 13;
const END_RADIUS = 14;
const CHOICE_SIZE = 34;
const FORK_LONG = 88;
const FORK_THICK = 10;

const NOTE_FONT_SIZE = 12;
const NOTE_LINE_H = 16;
const NOTE_PAD_X = 14;
const NOTE_PAD_Y = 10;
const NOTE_MAX_TEXT_W = 210;
const NOTE_GAP = 24;

function measureMonoWidth(text: string, fontSize: number): number {
  let units = 0;
  for (let i = 0; i < text.length; i++) {
    const code = text.codePointAt(i)!;
    if (code > 0xffff) i++;
    units += code >= 0x1100 && (code <= 0x115f || code >= 0x2e80) ? 1.04 : 0.62;
  }
  return units * fontSize;
}

function wrapMonoLine(text: string, maxWidth: number, fontSize: number): string[] {
  const trimmed = text.trim();
  if (!trimmed) return [];
  if (measureMonoWidth(trimmed, fontSize) <= maxWidth) return [trimmed];
  const words = trimmed.split(/\s+/);
  const out: string[] = [];
  let cur = '';
  for (const word of words) {
    if (!cur) {
      cur = word;
      continue;
    }
    const candidate = `${cur} ${word}`;
    if (measureMonoWidth(candidate, fontSize) <= maxWidth) {
      cur = candidate;
    } else {
      out.push(cur);
      cur = word;
    }
  }
  if (cur) out.push(cur);
  return out;
}

function wrapMultilineText(text: string, maxWidth: number, fontSize: number, bold: boolean): string[] {
  const rawParagraphs = text.split('\n');
  const out: string[] = [];
  for (const para of rawParagraphs) {
    const wrapped = wrapText(para, maxWidth, fontSize, bold);
    if (wrapped.length === 0) out.push('');
    else out.push(...wrapped);
  }
  return out.length > 0 ? out : [''];
}

function stateRectsOverlap(a: RectBox, b: RectBox, pad = 0): boolean {
  return (
    a.x - pad < b.x + b.width &&
    a.x + a.width + pad > b.x &&
    a.y - pad < b.y + b.height &&
    a.y + a.height + pad > b.y
  );
}

function segmentCrossesRect(a: Point, b: Point, r: RectBox, pad = 2): boolean {
  const minX = r.x - pad;
  const maxX = r.x + r.width + pad;
  const minY = r.y - pad;
  const maxY = r.y + r.height + pad;
  const dx = b.x - a.x;
  const dy = b.y - a.y;
  let t0 = 0;
  let t1 = 1;
  const checks: ReadonlyArray<readonly [number, number]> = [
    [-dx, a.x - minX],
    [dx, maxX - a.x],
    [-dy, a.y - minY],
    [dy, maxY - a.y],
  ];
  for (const [p, q] of checks) {
    if (Math.abs(p) < 1e-9) {
      if (q < 0) return false;
    } else {
      const rv = q / p;
      if (p < 0) {
        if (rv > t1) return false;
        if (rv > t0) t0 = rv;
      } else {
        if (rv < t0) return false;
        if (rv < t1) t1 = rv;
      }
    }
  }
  return t0 <= t1;
}

function clamp(v: number, lo: number, hi: number): number {
  return Math.max(lo, Math.min(hi, v));
}

function makeBaseFlowNode(id: string, order: number, subgraphId: string | null, classes: string[]): FlowNode {
  return {
    id,
    label: '',
    isMarkdown: false,
    hasExplicitLabel: true,
    shape: 'rect',
    declared: true,
    subgraphId,
    classes: [...classes],
    order,
  };
}

function probeStateTones(parsed: ParsedStateDiagram, colorMode: NodeColorMode): Map<string, OrbitTone> {
  const tones = new Map<string, OrbitTone>();
  const probeNodes: FlowNode[] = [];
  for (const s of parsed.states) {
    if (s.kind === 'start' || s.kind === 'end') {
      tones.set(s.id, 'gray');
      continue;
    }
    if (s.kind === 'choice' || (s.kind === 'state' && s.descriptions.length > 0)) {
      const fn = makeBaseFlowNode(s.id, s.order, null, s.classes);
      if (s.kind === 'choice') {
        fn.shape = 'diamond';
        fn.label = '';
      } else {
        fn.shape = 'rect';
        fn.label = s.title;
      }
      probeNodes.push(fn);
    }
  }
  if (probeNodes.length === 0) return tones;

  const probeChart: ParsedFlowchart = {
    keyword: 'flowchart',
    direction: parsed.direction,
    title: null,
    config: { curve: null, stepNumbers: false, stepDuration: null, markdownAutoWrap: false },
    nodes: probeNodes,
    edges: [],
    subgraphs: [],
    classDefs: parsed.classDefs,
  };
  const laid = layoutFlowchart(probeChart, { colorMode, decisionStyle: 'diamond' });
  for (const ln of laid.nodes) {
    tones.set(ln.node.id, ln.tone);
  }
  return tones;
}

function buildAncestorSubgraphs(
  startSgId: string | null,
  sgMap: Map<string, LayoutSubgraph>
): LayoutSubgraph[] {
  const out: LayoutSubgraph[] = [];
  let cur = startSgId;
  while (cur) {
    const ls = sgMap.get(cur);
    if (!ls) break;
    out.push(ls);
    cur = ls.subgraph.parentId;
  }
  return out;
}

function snapEndpointToMarker(
  pts: Point[],
  isStart: boolean,
  ln: LayoutNode,
  meta: StateNodeMeta
): void {
  if (pts.length < 2) return;
  const epIdx = isStart ? 0 : pts.length - 1;
  const adjIdx = isStart ? 1 : pts.length - 2;
  const ep = pts[epIdx]!;
  const adj = pts[adjIdx]!;
  const cx = ln.x + ln.width / 2;
  const cy = ln.y + ln.height / 2;
  const horiz = Math.abs(ep.x - adj.x) > Math.abs(ep.y - adj.y);

  if (meta.kind === 'start' || meta.kind === 'end') {
    const r = meta.kind === 'start' ? START_RADIUS : END_RADIUS;
    if (!horiz) {
      const dx = clamp(ep.x - cx, -(r - 3), r - 3);
      const dy = Math.sqrt(Math.max(1, r * r - dx * dx));
      ep.y = ep.y <= cy ? cy - dy : cy + dy;
      if (Math.abs(ep.x - (cx + dx)) > 0.01) {
        const oldX = ep.x;
        ep.x = cx + dx;
        if (Math.abs(adj.x - oldX) < 0.5 && pts.length > 2) adj.x = ep.x;
      }
    } else {
      const dy = clamp(ep.y - cy, -(r - 3), r - 3);
      const dx = Math.sqrt(Math.max(1, r * r - dy * dy));
      ep.x = ep.x <= cx ? cx - dx : cx + dx;
      if (Math.abs(ep.y - (cy + dy)) > 0.01) {
        const oldY = ep.y;
        ep.y = cy + dy;
        if (Math.abs(adj.y - oldY) < 0.5 && pts.length > 2) adj.y = ep.y;
      }
    }
    return;
  }

  if (meta.kind === 'choice') {
    const hr = CHOICE_SIZE / 2;
    if (!horiz) {
      const dx = clamp(ep.x - cx, -(hr - 2), hr - 2);
      const dy = hr - Math.abs(dx);
      ep.y = ep.y <= cy ? cy - dy : cy + dy;
      if (Math.abs(ep.x - (cx + dx)) > 0.01) {
        const oldX = ep.x;
        ep.x = cx + dx;
        if (Math.abs(adj.x - oldX) < 0.5 && pts.length > 2) adj.x = ep.x;
      }
    } else {
      const dy = clamp(ep.y - cy, -(hr - 2), hr - 2);
      const dx = hr - Math.abs(dy);
      ep.x = ep.x <= cx ? cx - dx : cx + dx;
      if (Math.abs(ep.y - (cy + dy)) > 0.01) {
        const oldY = ep.y;
        ep.y = cy + dy;
        if (Math.abs(adj.y - oldY) < 0.5 && pts.length > 2) adj.y = ep.y;
      }
    }
    return;
  }

  if (meta.kind === 'fork' || meta.kind === 'join') {
    if (!horiz) {
      ep.y = ep.y <= cy ? ln.y : ln.y + ln.height;
      const newX = clamp(ep.x, ln.x + 6, ln.x + ln.width - 6);
      if (Math.abs(ep.x - newX) > 0.01) {
        const oldX = ep.x;
        ep.x = newX;
        if (Math.abs(adj.x - oldX) < 0.5 && pts.length > 2) adj.x = newX;
      }
    } else {
      ep.x = ep.x <= cx ? ln.x : ln.x + ln.width;
      const newY = clamp(ep.y, ln.y + 6, ln.y + ln.height - 6);
      if (Math.abs(ep.y - newY) > 0.01) {
        const oldY = ep.y;
        ep.y = newY;
        if (Math.abs(adj.y - oldY) < 0.5 && pts.length > 2) adj.y = newY;
      }
    }
  }
}

function expandSubgraphsForSelfLoops(
  laid: LaidOutFlowchart,
  nodeMap: Map<string, LayoutNode>,
  sgMap: Map<string, LayoutSubgraph>
): void {
  const pad = 14;
  for (const re of laid.edges) {
    if (!re.isSelfLoop || re.edge.fromIsSubgraph) continue;
    const owner = nodeMap.get(re.edge.from);
    if (!owner || !owner.node.subgraphId) continue;

    let minX = owner.x;
    let maxX = owner.x + owner.width;
    let minY = owner.y;
    let maxY = owner.y + owner.height;
    for (const pt of re.points) {
      minX = Math.min(minX, pt.x - 6);
      maxX = Math.max(maxX, pt.x + 6);
      minY = Math.min(minY, pt.y - 6);
      maxY = Math.max(maxY, pt.y + 6);
    }
    if (re.label) {
      minX = Math.min(minX, re.label.x - re.label.width / 2 - 4);
      maxX = Math.max(maxX, re.label.x + re.label.width / 2 + 4);
      minY = Math.min(minY, re.label.y - re.label.height / 2 - 4);
      maxY = Math.max(maxY, re.label.y + re.label.height / 2 + 4);
    }

    const ancestors = buildAncestorSubgraphs(owner.node.subgraphId, sgMap);
    for (const ls of ancestors) {
      const oldRight = ls.x + ls.width;
      const oldLeft = ls.x;
      const oldBottom = ls.y + ls.height;
      const oldTop = ls.y;

      const growR = Math.max(0, maxX + pad - oldRight);
      const growL = Math.max(0, oldLeft - (minX - pad));
      const growB = Math.max(0, maxY + pad - oldBottom);
      const growT = Math.max(0, oldTop - (minY - pad));

      const sgId = ls.subgraph.id;
      if (growR > 0) {
        ls.width += growR;
        shiftAcrossCutX(laid, oldRight, growR, sgId, re.edge.index);
      }
      if (growL > 0) {
        ls.x -= growL;
        ls.width += growL;
        shiftLeftOfCutX(laid, oldLeft, growL, sgId, re.edge.index);
      }
      if (growB > 0) {
        ls.height += growB;
        shiftAcrossCutY(laid, oldBottom, growB, sgId, re.edge.index);
      }
      if (growT > 0) {
        ls.y -= growT;
        ls.height += growT;
        shiftAboveCutY(laid, oldTop, growT, sgId, re.edge.index);
      }
    }
  }
}

function shiftAcrossCutX(laid: LaidOutFlowchart, cutX: number, dx: number, expandedSgId: string, skipEdgeIdx: number): void {
  const shiftedNodes = new Set<string>();
  const shiftedSgs = new Set<string>();
  const grownSgs = new Set<string>([expandedSgId]);
  for (const n of laid.nodes) {
    if (n.x >= cutX - 1) {
      n.x += dx;
      if (n.textBox) n.textBox.x += dx;
      shiftedNodes.add(n.node.id);
    }
  }
  for (const s of laid.subgraphs) {
    if (s.subgraph.id === expandedSgId) continue;
    if (s.x >= cutX - 1) {
      s.x += dx;
      shiftedSgs.add(s.subgraph.id);
    } else if (s.x < cutX - 1 && s.x + s.width >= cutX - 1) {
      s.width += dx;
      grownSgs.add(s.subgraph.id);
    }
  }
  for (const e of laid.edges) {
    if (e.edge.index === skipEdgeIdx) continue;
    const nPts = e.points.length;
    for (let i = 0; i < nPts; i++) {
      const pt = e.points[i]!;
      if (pt.x < cutX - 1) continue;
      if (i === 0) {
        const keepAttached = e.edge.fromIsSubgraph
          ? grownSgs.has(e.edge.from) || shiftedSgs.has(e.edge.from)
          : shiftedNodes.has(e.edge.from);
        if (!keepAttached) continue;
      }
      if (i === nPts - 1) {
        const keepAttached = e.edge.toIsSubgraph
          ? grownSgs.has(e.edge.to) || shiftedSgs.has(e.edge.to)
          : shiftedNodes.has(e.edge.to);
        if (!keepAttached) continue;
      }
      pt.x += dx;
    }
    if (e.label && e.label.x >= cutX - 1) {
      e.label.x += dx;
    }
  }
}

function shiftLeftOfCutX(laid: LaidOutFlowchart, cutX: number, dx: number, expandedSgId: string, skipEdgeIdx: number): void {
  const shiftedNodes = new Set<string>();
  const shiftedSgs = new Set<string>();
  const grownSgs = new Set<string>([expandedSgId]);
  for (const n of laid.nodes) {
    if (n.x + n.width <= cutX + 1) {
      n.x -= dx;
      if (n.textBox) n.textBox.x -= dx;
      shiftedNodes.add(n.node.id);
    }
  }
  for (const s of laid.subgraphs) {
    if (s.subgraph.id === expandedSgId) continue;
    if (s.x + s.width <= cutX + 1) {
      s.x -= dx;
      shiftedSgs.add(s.subgraph.id);
    } else if (s.x <= cutX + 1 && s.x + s.width > cutX + 1) {
      s.x -= dx;
      s.width += dx;
      grownSgs.add(s.subgraph.id);
    }
  }
  for (const e of laid.edges) {
    if (e.edge.index === skipEdgeIdx) continue;
    const nPts = e.points.length;
    for (let i = 0; i < nPts; i++) {
      const pt = e.points[i]!;
      if (pt.x > cutX + 1) continue;
      if (i === 0) {
        const keepAttached = e.edge.fromIsSubgraph
          ? grownSgs.has(e.edge.from) || shiftedSgs.has(e.edge.from)
          : shiftedNodes.has(e.edge.from);
        if (!keepAttached) continue;
      }
      if (i === nPts - 1) {
        const keepAttached = e.edge.toIsSubgraph
          ? grownSgs.has(e.edge.to) || shiftedSgs.has(e.edge.to)
          : shiftedNodes.has(e.edge.to);
        if (!keepAttached) continue;
      }
      pt.x -= dx;
    }
    if (e.label && e.label.x <= cutX + 1) {
      e.label.x -= dx;
    }
  }
}

function shiftAcrossCutY(laid: LaidOutFlowchart, cutY: number, dy: number, expandedSgId: string, skipEdgeIdx: number): void {
  const shiftedNodes = new Set<string>();
  const shiftedSgs = new Set<string>();
  const grownSgs = new Set<string>([expandedSgId]);
  for (const n of laid.nodes) {
    if (n.y >= cutY - 1) {
      n.y += dy;
      if (n.textBox) n.textBox.y += dy;
      shiftedNodes.add(n.node.id);
    }
  }
  for (const s of laid.subgraphs) {
    if (s.subgraph.id === expandedSgId) continue;
    if (s.y >= cutY - 1) {
      s.y += dy;
      shiftedSgs.add(s.subgraph.id);
    } else if (s.y < cutY - 1 && s.y + s.height >= cutY - 1) {
      s.height += dy;
      grownSgs.add(s.subgraph.id);
    }
  }
  for (const e of laid.edges) {
    if (e.edge.index === skipEdgeIdx) continue;
    const nPts = e.points.length;
    for (let i = 0; i < nPts; i++) {
      const pt = e.points[i]!;
      if (pt.y < cutY - 1) continue;
      if (i === 0) {
        const keepAttached = e.edge.fromIsSubgraph
          ? grownSgs.has(e.edge.from) || shiftedSgs.has(e.edge.from)
          : shiftedNodes.has(e.edge.from);
        if (!keepAttached) continue;
      }
      if (i === nPts - 1) {
        const keepAttached = e.edge.toIsSubgraph
          ? grownSgs.has(e.edge.to) || shiftedSgs.has(e.edge.to)
          : shiftedNodes.has(e.edge.to);
        if (!keepAttached) continue;
      }
      pt.y += dy;
    }
    if (e.label && e.label.y >= cutY - 1) {
      e.label.y += dy;
    }
  }
}

function shiftAboveCutY(laid: LaidOutFlowchart, cutY: number, dy: number, expandedSgId: string, skipEdgeIdx: number): void {
  const shiftedNodes = new Set<string>();
  const shiftedSgs = new Set<string>();
  const grownSgs = new Set<string>([expandedSgId]);
  for (const n of laid.nodes) {
    if (n.y + n.height <= cutY + 1) {
      n.y -= dy;
      if (n.textBox) n.textBox.y -= dy;
      shiftedNodes.add(n.node.id);
    }
  }
  for (const s of laid.subgraphs) {
    if (s.subgraph.id === expandedSgId) continue;
    if (s.y + s.height <= cutY + 1) {
      s.y -= dy;
      shiftedSgs.add(s.subgraph.id);
    } else if (s.y <= cutY + 1 && s.y + s.height > cutY + 1) {
      s.y -= dy;
      s.height += dy;
      grownSgs.add(s.subgraph.id);
    }
  }
  for (const e of laid.edges) {
    if (e.edge.index === skipEdgeIdx) continue;
    const nPts = e.points.length;
    for (let i = 0; i < nPts; i++) {
      const pt = e.points[i]!;
      if (pt.y > cutY + 1) continue;
      if (i === 0) {
        const keepAttached = e.edge.fromIsSubgraph
          ? grownSgs.has(e.edge.from) || shiftedSgs.has(e.edge.from)
          : shiftedNodes.has(e.edge.from);
        if (!keepAttached) continue;
      }
      if (i === nPts - 1) {
        const keepAttached = e.edge.toIsSubgraph
          ? grownSgs.has(e.edge.to) || shiftedSgs.has(e.edge.to)
          : shiftedNodes.has(e.edge.to);
        if (!keepAttached) continue;
      }
      pt.y -= dy;
    }
    if (e.label && e.label.y <= cutY + 1) {
      e.label.y -= dy;
    }
  }
}

function buildNoteConnector(
  target: RectBox,
  noteBox: RectBox,
  side: 'left' | 'right',
  obstacles: RectBox[]
): Point[] {
  const ty = target.y + target.height / 2;
  const ny = noteBox.y + noteBox.height / 2;
  const tx = side === 'right' ? target.x + target.width : target.x;
  const nx = side === 'right' ? noteBox.x : noteBox.x + noteBox.width;
  if (Math.abs(ty - ny) <= 2) {
    return [
      { x: tx, y: ty },
      { x: nx, y: ty },
    ];
  }
  const sign = side === 'right' ? 1 : -1;
  const span = Math.abs(nx - tx);
  const candidates = [14, 24, 34, 48, span / 2].filter((d) => d > 4 && d < span - 4);
  if (candidates.length === 0) candidates.push(span / 2);
  let fallback: Point[] | null = null;
  for (const d of candidates) {
    const midX = tx + sign * d;
    const pts: Point[] = [
      { x: tx, y: ty },
      { x: midX, y: ty },
      { x: midX, y: ny },
      { x: nx, y: ny },
    ];
    if (!fallback) fallback = pts;
    let hits = false;
    for (let i = 0; i < pts.length - 1 && !hits; i++) {
      for (const obs of obstacles) {
        if (segmentCrossesRect(pts[i]!, pts[i + 1]!, obs, 2)) {
          hits = true;
          break;
        }
      }
    }
    if (!hits) return pts;
  }
  return fallback!;
}

function placeNotes(
  parsed: ParsedStateDiagram,
  laid: LaidOutFlowchart,
  nodeMap: Map<string, LayoutNode>,
  sgMap: Map<string, LayoutSubgraph>,
  hiddenRegionIds: Set<string>
): LayoutStateNote[] {
  const placed: LayoutStateNote[] = [];
  if (parsed.notes.length === 0) return placed;

  const occupied: RectBox[] = [];
  for (const n of laid.nodes) {
    occupied.push({ x: n.x, y: n.y, width: n.width, height: n.height });
  }
  for (const e of laid.edges) {
    if (e.label) {
      occupied.push({
        x: e.label.x - e.label.width / 2,
        y: e.label.y - e.label.height / 2,
        width: e.label.width,
        height: e.label.height,
      });
    }
  }
  for (const s of laid.subgraphs) {
    if (hiddenRegionIds.has(s.subgraph.id)) continue;
    if (s.titleLines.length > 0) {
      const tw = Math.max(...s.titleLines.map((l) => measureTextWidth(l, 11, true))) + 24;
      occupied.push({ x: s.x + 8, y: s.y + 4, width: tw, height: s.titleLines.length * 15 + 10 });
    }
  }

  for (const note of parsed.notes) {
    const targetNode = note.targetIsComposite ? undefined : nodeMap.get(note.target);
    const targetSg = note.targetIsComposite ? sgMap.get(note.target) : undefined;
    const targetBox: RectBox | null = targetNode
      ? { x: targetNode.x, y: targetNode.y, width: targetNode.width, height: targetNode.height }
      : targetSg
        ? { x: targetSg.x, y: targetSg.y, width: targetSg.width, height: targetSg.height }
        : null;
    if (!targetBox) continue;

    const wrapped: string[] = [];
    for (const rawLine of note.lines) {
      const wl = wrapText(rawLine, NOTE_MAX_TEXT_W, NOTE_FONT_SIZE, false);
      if (wl.length > 0) wrapped.push(...wl);
    }
    if (wrapped.length === 0) wrapped.push('');

    const textW = Math.max(24, ...wrapped.map((l) => measureTextWidth(l, NOTE_FONT_SIZE, false)));
    const textH = wrapped.length * NOTE_LINE_H;
    const nw = Math.max(84, Math.ceil(textW + NOTE_PAD_X * 2));
    const nh = Math.max(36, Math.ceil(textH + NOTE_PAD_Y * 2));

    const targetAncestorIds = new Set<string>();
    if (targetSg) targetAncestorIds.add(targetSg.subgraph.id);
    const startParent = targetSg ? targetSg.subgraph.parentId : (targetNode?.node.subgraphId ?? null);
    for (const anc of buildAncestorSubgraphs(startParent, sgMap)) {
      targetAncestorIds.add(anc.subgraph.id);
    }

    const unrelatedSgs = laid.subgraphs.filter(
      (s) => !hiddenRegionIds.has(s.subgraph.id) && !targetAncestorIds.has(s.subgraph.id)
    );
    const unrelatedNodes = laid.nodes.filter((n) => n.node.id !== note.target);

    const baseX = note.side === 'right' ? targetBox.x + targetBox.width + NOTE_GAP : targetBox.x - NOTE_GAP - nw;
    const baseY = targetBox.y + targetBox.height / 2 - nh / 2;

    const connectorHitsNode = (conn: Point[]): boolean => {
      for (let i = 0; i < conn.length - 1; i++) {
        for (const un of unrelatedNodes) {
          if (segmentCrossesRect(conn[i]!, conn[i + 1]!, un, 2)) return true;
        }
      }
      return false;
    };

    const hitsEdge = (box: RectBox): boolean => {
      for (const e of laid.edges) {
        if (e.edge.lineStyle === 'invisible') continue;
        for (let i = 0; i < e.points.length - 1; i++) {
          if (segmentCrossesRect(e.points[i]!, e.points[i + 1]!, box, 3)) return true;
        }
      }
      return false;
    };

    const isFree = (box: RectBox, allowSgOverlap: boolean, checkEdges: boolean, checkConn: boolean): boolean => {
      if (occupied.some((occ) => stateRectsOverlap(box, occ, 8))) return false;
      if (!allowSgOverlap && unrelatedSgs.some((s) => stateRectsOverlap(box, s, 8))) return false;
      if (checkEdges && hitsEdge(box)) return false;
      if (checkConn && connectorHitsNode(buildNoteConnector(targetBox, box, note.side, unrelatedNodes))) return false;
      return true;
    };

    const sign = note.side === 'right' ? 1 : -1;
    const yOffsets: number[] = [0];
    for (let dy = 18; dy <= 280; dy += 18) {
      yOffsets.push(-dy, dy);
    }
    const xOffsets: number[] = [0, 16, 36, 60, 90, 128, 172, 224];

    let chosenBox: RectBox | null = null;
    const passes: ReadonlyArray<readonly [boolean, boolean, boolean]> = [
      [false, true, true],
      [false, false, true],
      [true, false, true],
      [false, false, false],
      [true, false, false],
    ];
    outer: for (const [allowSg, checkEdges, checkConn] of passes) {
      for (const xo of xOffsets) {
        for (const yo of yOffsets) {
          const cand: RectBox = { x: baseX + sign * xo, y: baseY + yo, width: nw, height: nh };
          if (isFree(cand, allowSg, checkEdges, checkConn)) {
            chosenBox = cand;
            break outer;
          }
        }
      }
    }

    if (!chosenBox) {
      // Final fallback: push outside the entire horizontal span on the requested side.
      let extremeX = baseX;
      for (const occ of occupied) {
        extremeX = note.side === 'right' ? Math.max(extremeX, occ.x + occ.width + 18) : Math.min(extremeX, occ.x - nw - 18);
      }
      chosenBox = { x: extremeX, y: baseY, width: nw, height: nh };
    }

    const connector = buildNoteConnector(targetBox, chosenBox, note.side, unrelatedNodes);
    placed.push({
      note,
      x: chosenBox.x,
      y: chosenBox.y,
      width: nw,
      height: nh,
      lines: wrapped,
      textBox: {
        x: chosenBox.x + (nw - textW) / 2,
        y: chosenBox.y + (nh - textH) / 2,
        width: textW,
        height: textH,
      },
      connector,
      tone: 'gray',
    });
    occupied.push(chosenBox);
  }

  return placed;
}

function buildDividers(
  parsed: ParsedStateDiagram,
  sgMap: Map<string, LayoutSubgraph>
): LayoutStateDivider[] {
  const dividers: LayoutStateDivider[] = [];
  for (const comp of parsed.composites) {
    if (comp.regions.length <= 1) continue;
    const outer = sgMap.get(comp.id);
    if (!outer) continue;
    const regionBoxes: LayoutSubgraph[] = [];
    for (const r of comp.regions) {
      const box = sgMap.get(r.id);
      if (box) regionBoxes.push(box);
    }
    if (regionBoxes.length <= 1) continue;

    let minCx = Infinity;
    let maxCx = -Infinity;
    let minCy = Infinity;
    let maxCy = -Infinity;
    for (const rb of regionBoxes) {
      const cx = rb.x + rb.width / 2;
      const cy = rb.y + rb.height / 2;
      minCx = Math.min(minCx, cx);
      maxCx = Math.max(maxCx, cx);
      minCy = Math.min(minCy, cy);
      maxCy = Math.max(maxCy, cy);
    }
    const sideBySide = maxCx - minCx >= maxCy - minCy;

    if (sideBySide) {
      regionBoxes.sort((a, b) => a.x - b.x);
      const headerBottom = outer.titleLines.length > 0 ? outer.y + Math.max(30, outer.titleLines.length * 15 + 14) : outer.y;
      for (let i = 0; i < regionBoxes.length - 1; i++) {
        const a = regionBoxes[i]!;
        const b = regionBoxes[i + 1]!;
        const midX = clamp((a.x + a.width + b.x) / 2, outer.x + 8, outer.x + outer.width - 8);
        dividers.push({
          compositeId: comp.id,
          x1: midX,
          y1: headerBottom,
          x2: midX,
          y2: outer.y + outer.height,
        });
      }
    } else {
      regionBoxes.sort((a, b) => a.y - b.y);
      for (let i = 0; i < regionBoxes.length - 1; i++) {
        const a = regionBoxes[i]!;
        const b = regionBoxes[i + 1]!;
        const midY = clamp((a.y + a.height + b.y) / 2, outer.y + 8, outer.y + outer.height - 8);
        dividers.push({
          compositeId: comp.id,
          x1: outer.x,
          y1: midY,
          x2: outer.x + outer.width,
          y2: midY,
        });
      }
    }
  }
  return dividers;
}

function renormalizeCanvas(
  laid: LaidOutFlowchart,
  dividers: LayoutStateDivider[],
  notes: LayoutStateNote[]
): void {
  let minX = Infinity;
  let minY = Infinity;
  let maxX = -Infinity;
  let maxY = -Infinity;
  const expand = (x1: number, y1: number, x2: number, y2: number): void => {
    minX = Math.min(minX, x1);
    minY = Math.min(minY, y1);
    maxX = Math.max(maxX, x2);
    maxY = Math.max(maxY, y2);
  };

  for (const ln of laid.nodes) expand(ln.x, ln.y, ln.x + ln.width, ln.y + ln.height);
  for (const ls of laid.subgraphs) expand(ls.x, ls.y, ls.x + ls.width, ls.y + ls.height);
  for (const re of laid.edges) {
    if (re.edge.lineStyle === 'invisible') continue;
    for (const pt of re.points) expand(pt.x - 10, pt.y - 10, pt.x + 10, pt.y + 10);
    if (re.label) {
      expand(
        re.label.x - re.label.width / 2,
        re.label.y - re.label.height / 2,
        re.label.x + re.label.width / 2,
        re.label.y + re.label.height / 2
      );
    }
  }
  for (const n of notes) {
    expand(n.x, n.y, n.x + n.width, n.y + n.height);
    for (const pt of n.connector) expand(pt.x - 4, pt.y - 4, pt.x + 4, pt.y + 4);
  }

  if (!Number.isFinite(minX)) {
    minX = 0;
    minY = 0;
    maxX = 200;
    maxY = 100;
  }

  const titleBlockH = laid.titleLines.length > 0 ? laid.titleLines.length * 21 + 16 : 0;
  const titleW = laid.titleLines.length > 0 ? Math.max(...laid.titleLines.map((l) => measureTextWidth(l, 15, true))) : 0;
  const contentW = maxX - minX;
  const finalInnerW = Math.max(contentW, titleW);
  const centerExtraX = (finalInnerW - contentW) / 2;

  const shiftX = STATE_CANVAS_PAD - minX + centerExtraX;
  const shiftY = STATE_CANVAS_PAD + titleBlockH - minY;

  for (const ln of laid.nodes) {
    ln.x += shiftX;
    ln.y += shiftY;
    if (ln.textBox) {
      ln.textBox.x += shiftX;
      ln.textBox.y += shiftY;
    }
  }
  for (const ls of laid.subgraphs) {
    ls.x += shiftX;
    ls.y += shiftY;
  }
  for (const re of laid.edges) {
    for (const pt of re.points) {
      pt.x += shiftX;
      pt.y += shiftY;
    }
    if (re.label) {
      re.label.x += shiftX;
      re.label.y += shiftY;
    }
  }
  for (const d of dividers) {
    d.x1 += shiftX;
    d.y1 += shiftY;
    d.x2 += shiftX;
    d.y2 += shiftY;
  }
  for (const n of notes) {
    n.x += shiftX;
    n.y += shiftY;
    n.textBox.x += shiftX;
    n.textBox.y += shiftY;
    for (const pt of n.connector) {
      pt.x += shiftX;
      pt.y += shiftY;
    }
  }

  laid.titleY = STATE_CANVAS_PAD + 14;
  laid.width = Math.ceil(finalInnerW + STATE_CANVAS_PAD * 2);
  laid.height = Math.ceil(maxY - minY + titleBlockH + STATE_CANVAS_PAD * 2);
}

function buildFlowNodeAndMeta(
  s: StateNode,
  subgraphId: string | null,
  flowDir: FlowchartDirection
): { flowNode: FlowNode; meta: StateNodeMeta } {
  const isHorizFlow = flowDir === 'LR' || flowDir === 'RL';
  const flowNode = makeBaseFlowNode(s.id, s.order, subgraphId, s.classes);
  const meta: StateNodeMeta = {
    kind: s.kind,
    title: s.title,
    titleLines: [],
    descriptionLines: [],
    titleLineH: STATE_TITLE_LINE_H,
    descLineH: DESC_LINE_H,
    descGap: DESC_GAP,
    horizontalBar: !isHorizFlow,
    displayId: s.id,
    flowDirection: flowDir,
  };

  if (s.kind === 'start') {
    flowNode.shape = 'f-circ';
    flowNode.label = '';
    return { flowNode, meta };
  }
  if (s.kind === 'end') {
    flowNode.shape = 'fr-circ';
    flowNode.label = '';
    return { flowNode, meta };
  }
  if (s.kind === 'choice') {
    flowNode.shape = 'sm-circ';
    flowNode.label = '';
    return { flowNode, meta };
  }
  if (s.kind === 'fork' || s.kind === 'join') {
    if (!isHorizFlow) {
      flowNode.shape = 'fork';
      flowNode.label = '';
    } else {
      flowNode.shape = 'img';
      flowNode.label = '';
      flowNode.media = { width: 1, height: FORK_LONG - 12 };
    }
    return { flowNode, meta };
  }

  if (s.descriptions.length === 0) {
    flowNode.shape = 'rect';
    flowNode.label = s.title;
    return { flowNode, meta };
  }

  const titleLines = wrapMultilineText(s.title, CARD_MAX_TEXT_W, TITLE_FONT_SIZE, true);
  const descLines: string[] = [];
  for (const d of s.descriptions) {
    const wl = wrapMonoLine(d, CARD_MAX_TEXT_W, DESC_FONT_SIZE);
    if (wl.length > 0) descLines.push(...wl);
  }
  const titleW = Math.max(16, ...titleLines.map((l) => measureTextWidth(l, TITLE_FONT_SIZE, true)));
  const descW = descLines.length > 0 ? Math.max(...descLines.map((l) => measureMonoWidth(l, DESC_FONT_SIZE))) : 0;
  const contentW = Math.max(titleW, descW);
  const contentH = titleLines.length * STATE_TITLE_LINE_H + (descLines.length > 0 ? DESC_GAP + descLines.length * DESC_LINE_H : 0);
  const cardW = Math.max(CARD_MIN_W, Math.ceil(contentW + CARD_PAD_X * 2));
  const cardH = Math.max(48, Math.ceil(contentH + CARD_PAD_Y * 2));

  flowNode.shape = 'img';
  flowNode.label = '';
  flowNode.media = { width: Math.max(0, cardW - 24), height: Math.max(0, cardH - 20) };
  meta.titleLines = titleLines;
  meta.descriptionLines = descLines;
  return { flowNode, meta };
}

export function layoutStateDiagram(
  parsed: ParsedStateDiagram,
  options?: StateRenderOptions
): LaidOutStateDiagram {
  const colorMode: NodeColorMode = options?.colorMode ?? 'role';
  const compositeMap = new Map<string, StateComposite>(parsed.composites.map((c) => [c.id, c]));
  const regionMap = new Map<string, StateRegion>();
  for (const c of parsed.composites) {
    for (const r of c.regions) regionMap.set(r.id, r);
  }

  const hiddenRegionIds = new Set<string>();
  const compositeDisplayIds = new Map<string, string>();

  const containerSubgraphId = (regionId: string | null): string | null => {
    if (!regionId) return null;
    const reg = regionMap.get(regionId);
    if (!reg) return null;
    const comp = compositeMap.get(reg.compositeId);
    if (!comp) return null;
    return comp.regions.length > 1 ? reg.id : comp.id;
  };

  const resolveFlowDirection = (regionId: string | null): FlowchartDirection => {
    let cur = regionId;
    while (cur) {
      const reg = regionMap.get(cur);
      if (!reg) break;
      if (reg.direction) return reg.direction;
      const comp = compositeMap.get(reg.compositeId);
      if (!comp) break;
      if (comp.direction) return comp.direction;
      cur = comp.parentRegionId;
    }
    return parsed.direction;
  };

  const flowSubgraphs: FlowSubgraph[] = [];
  for (const comp of parsed.composites) {
    compositeDisplayIds.set(comp.id, comp.id);
    const parentId = containerSubgraphId(comp.parentRegionId);
    if (comp.regions.length === 1) {
      const only = comp.regions[0]!;
      flowSubgraphs.push({
        id: comp.id,
        title: comp.title,
        titleIsMarkdown: false,
        parentId,
        direction: only.direction ?? comp.direction,
        collapsed: false,
        nodeIds: [...only.stateIds],
        childSubgraphIds: [...only.childCompositeIds],
        order: comp.order,
      });
    } else {
      flowSubgraphs.push({
        id: comp.id,
        title: comp.title,
        titleIsMarkdown: false,
        parentId,
        direction: comp.direction,
        collapsed: false,
        nodeIds: [],
        childSubgraphIds: comp.regions.map((r) => r.id),
        order: comp.order,
      });
      for (const r of comp.regions) {
        hiddenRegionIds.add(r.id);
        flowSubgraphs.push({
          id: r.id,
          title: '',
          titleIsMarkdown: false,
          parentId: comp.id,
          direction: r.direction,
          collapsed: false,
          nodeIds: [...r.stateIds],
          childSubgraphIds: [...r.childCompositeIds],
          order: comp.order + (r.index + 1) * 0.01,
        });
      }
    }
  }

  const nodeMeta = new Map<string, StateNodeMeta>();
  const flowNodes: FlowNode[] = [];
  for (const s of parsed.states) {
    const sgId = containerSubgraphId(s.parentRegionId);
    const flowDir = resolveFlowDirection(s.parentRegionId);
    const { flowNode, meta } = buildFlowNodeAndMeta(s, sgId, flowDir);
    flowNodes.push(flowNode);
    nodeMeta.set(s.id, meta);
  }

  const flowEdges: FlowEdge[] = parsed.transitions.map((t) => ({
    index: t.index,
    id: null,
    from: t.from,
    to: t.to,
    lineStyle: 'solid',
    startHead: 'none',
    endHead: 'arrow',
    label: t.label,
    isMarkdown: false,
    minLen: 1,
    fromIsSubgraph: t.fromIsComposite,
    toIsSubgraph: t.toIsComposite,
    classes: [],
    curve: null,
    animate: false,
    animation: null,
    step: null,
  }));

  const flowChart: ParsedFlowchart = {
    keyword: 'flowchart',
    direction: parsed.direction,
    title: parsed.title,
    config: { curve: null, stepNumbers: false, stepDuration: null, markdownAutoWrap: false },
    nodes: flowNodes,
    edges: flowEdges,
    subgraphs: flowSubgraphs,
    classDefs: parsed.classDefs,
  };

  const laid = layoutFlowchart(flowChart, { ...options, decisionStyle: 'diamond' });
  const probedTones = probeStateTones(parsed, colorMode);
  const nodeMap = new Map<string, LayoutNode>(laid.nodes.map((n) => [n.node.id, n]));
  const sgMap = new Map<string, LayoutSubgraph>(laid.subgraphs.map((s) => [s.subgraph.id, s]));

  // Apply tones from flowchart probe and reshape markers + description textBoxes.
  for (const ln of laid.nodes) {
    const meta = nodeMeta.get(ln.node.id);
    if (!meta) continue;
    const probed = probedTones.get(ln.node.id);
    if (probed !== undefined) ln.tone = probed;

    if (meta.kind === 'state' && meta.descriptionLines.length > 0) {
      ln.node.shape = 'rect';
      const titleW = Math.max(16, ...meta.titleLines.map((l) => measureTextWidth(l, TITLE_FONT_SIZE, true)));
      const descW = Math.max(...meta.descriptionLines.map((l) => measureMonoWidth(l, DESC_FONT_SIZE)));
      const tw = Math.max(titleW, descW);
      const th = meta.titleLines.length * meta.titleLineH + meta.descGap + meta.descriptionLines.length * meta.descLineH;
      ln.lines = [...meta.titleLines, ...meta.descriptionLines];
      ln.textBox = {
        x: ln.x + (ln.width - tw) / 2,
        y: ln.y + (ln.height - th) / 2,
        width: tw,
        height: th,
      };
      continue;
    }

    if (meta.kind === 'state') {
      meta.titleLines = ln.lines;
      continue;
    }

    const cx = ln.x + ln.width / 2;
    const cy = ln.y + ln.height / 2;
    let targetW = ln.width;
    let targetH = ln.height;
    if (meta.kind === 'start') {
      targetW = START_RADIUS * 2;
      targetH = START_RADIUS * 2;
      ln.node.shape = 'f-circ';
    } else if (meta.kind === 'end') {
      targetW = END_RADIUS * 2;
      targetH = END_RADIUS * 2;
      ln.node.shape = 'fr-circ';
    } else if (meta.kind === 'choice') {
      targetW = CHOICE_SIZE;
      targetH = CHOICE_SIZE;
      ln.node.shape = 'diamond';
      ln.decisionKind = 'diamond';
    } else if (meta.kind === 'fork' || meta.kind === 'join') {
      targetW = meta.horizontalBar ? FORK_LONG : FORK_THICK;
      targetH = meta.horizontalBar ? FORK_THICK : FORK_LONG;
      ln.node.shape = 'fork';
    }

    ln.x = cx - targetW / 2;
    ln.y = cy - targetH / 2;
    ln.width = targetW;
    ln.height = targetH;
    ln.textBox = null;
  }

  // Snap edge endpoints onto the exact shrunken marker boundaries.
  for (const re of laid.edges) {
    if (!re.edge.fromIsSubgraph) {
      const src = nodeMap.get(re.edge.from);
      const meta = nodeMeta.get(re.edge.from);
      if (src && meta && meta.kind !== 'state') snapEndpointToMarker(re.points, true, src, meta);
    }
    if (!re.edge.toIsSubgraph) {
      const dst = nodeMap.get(re.edge.to);
      const meta = nodeMeta.get(re.edge.to);
      if (dst && meta && meta.kind !== 'state') snapEndpointToMarker(re.points, false, dst, meta);
    }
  }

  // Ensure composite frames enclose internal self-loops and their labels.
  expandSubgraphsForSelfLoops(laid, nodeMap, sgMap);

  // Extract concurrency divider lines from hidden region subgraphs.
  const dividers = buildDividers(parsed, sgMap);

  // Place notes on the requested side without overlapping states, labels, or frames.
  const notes = placeNotes(parsed, laid, nodeMap, sgMap, hiddenRegionIds);

  // Re-normalize coordinates and canvas size after expansions and note placement.
  renormalizeCanvas(laid, dividers, notes);

  return {
    flowchart: laid,
    nodeMeta,
    hiddenRegionIds,
    compositeDisplayIds,
    dividers,
    notes,
    width: laid.width,
    height: laid.height,
    direction: laid.direction,
  };
}
