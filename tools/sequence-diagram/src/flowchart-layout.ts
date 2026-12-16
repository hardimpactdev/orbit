import type { DecisionNodeStyle, FlowchartDirection, FlowchartRenderOptions, FlowEdge, FlowNode, FlowSubgraph, LaidOutFlowchart, LayoutEdge, LayoutEdgeLabel, LayoutNode, LayoutSubgraph, NodeColorMode, OrbitTone, ParsedFlowchart, Point } from './flowchart-types.ts';

const CANVAS_PAD = 28;
const SG_PAD_X = 24;
const SG_PAD_BOTTOM = 22;
const SG_HEADER_H = 34;
const LAYER_GAP_BASE_V = 54;
const LAYER_GAP_BASE_H = 66;
const NODE_GAP_V = 38;
const NODE_GAP_H = 32;
const DUMMY_GAP = 22;
const NODE_LINE_H = 17.5;
const LABEL_LINE_H = 14.5;

export function measureTextWidth(text: string, fontSize: number, bold = false): number {
  let units = 0;
  for (let i = 0; i < text.length; i++) {
    const code = text.codePointAt(i)!;
    if (code > 0xffff) i++;
    if (code >= 0x1100 && (code <= 0x115f || code >= 0x2e80)) {
      units += 1.04;
      continue;
    }
    const ch = text[i]!;
    if (ch === ' ') units += 0.30;
    else if ('ilI1|!.,:;\'`'.includes(ch)) units += 0.32;
    else if ('fjrt()[]{}/\\-'.includes(ch)) units += 0.39;
    else if ('mwMW@%'.includes(ch)) units += 0.88;
    else if (ch >= 'A' && ch <= 'Z') units += 0.69;
    else units += 0.56;
  }
  const weightFactor = bold ? 1.05 : 1.0;
  return units * fontSize * weightFactor * 1.05;
}

function greedyWrapParagraph(words: string[], limit: number, fontSize: number, bold: boolean): string[] {
  const out: string[] = [];
  let current = '';
  for (const word of words) {
    const candidate = current ? `${current} ${word}` : word;
    if (measureTextWidth(candidate, fontSize, bold) <= limit) {
      current = candidate;
    } else {
      if (current) out.push(current);
      if (measureTextWidth(word, fontSize, bold) <= limit) {
        current = word;
      } else {
        // Break an extra-long single token across lines so it never overflows the shape.
        let chunk = '';
        for (const ch of word) {
          if (chunk && measureTextWidth(chunk + ch, fontSize, bold) > limit) {
            out.push(chunk);
            chunk = ch;
          } else {
            chunk += ch;
          }
        }
        current = chunk;
      }
    }
  }
  if (current) out.push(current);
  return out;
}

export function wrapText(text: string, maxWidth: number, fontSize: number, bold = false): string[] {
  const paragraphs = text.split('\n');
  const lines: string[] = [];

  for (const para of paragraphs) {
    const trimmed = para.trim();
    if (!trimmed) {
      lines.push('');
      continue;
    }
    const totalW = measureTextWidth(trimmed, fontSize, bold);
    if (totalW <= maxWidth) {
      lines.push(trimmed);
      continue;
    }
    const words = trimmed.split(/\s+/);
    let wrapped = greedyWrapParagraph(words, maxWidth, fontSize, bold);
    // Balance multi-line wraps to avoid leaving a single short orphan word on the last line.
    if (wrapped.length >= 2) {
      const target = Math.min(maxWidth, Math.max(totalW / wrapped.length + 22, maxWidth * 0.62));
      const balanced = greedyWrapParagraph(words, target, fontSize, bold);
      if (balanced.length === wrapped.length) {
        wrapped = balanced;
      }
    }
    lines.push(...wrapped);
  }

  return lines.length ? lines : [''];
}

function resolveNodeTone(
  node: FlowNode,
  parsed: ParsedFlowchart,
  colorMode: NodeColorMode,
  incomingFailEdges: Set<string>
): OrbitTone {
  if (colorMode === 'neutral') return 'gray';

  if (colorMode === 'classDef') {
    for (const cls of node.classes) {
      const def = parsed.classDefs.get(cls);
      if (def?.tone) return def.tone;
    }
    return 'gray';
  }

  // colorMode === 'role': tone by shape role, with red/green reserved for explicit failure/success outcomes.
  const firstLine = (node.label.split('\n')[0] ?? '').trim().toLowerCase();
  if (node.shape === 'diamond' || node.shape === 'hexagon') return 'amber';
  if (
    incomingFailEdges.has(node.id) ||
    /^(operation fails|fails?|failed|failure|error|abort(?:ed)?|reject(?:ed)?|denied|crash|timeout|panic|invalid|dead letter)\b/i.test(
      firstLine
    )
  ) {
    return 'red';
  }
  if (/^(succeed(?:ed)?|success|complete(?:d)?|done|passed)\b/i.test(firstLine)) {
    return 'green';
  }
  if (node.shape === 'cylinder') return 'purple';
  if (node.shape === 'subroutine') return 'indigo';
  if (
    node.shape === 'parallelogram' ||
    node.shape === 'parallelogram-alt' ||
    node.shape === 'trapezoid' ||
    node.shape === 'trapezoid-alt' ||
    node.shape === 'asymmetric'
  ) {
    return 'teal';
  }
  if (node.shape === 'stadium' || node.shape === 'circle' || node.shape === 'double-circle') {
    return 'blue';
  }
  return 'gray';
}

function resolveEdgeTone(edge: FlowEdge, colorMode: NodeColorMode): OrbitTone | null {
  if (colorMode !== 'role') return null;
  if (edge.endHead === 'cross' || edge.startHead === 'cross') return 'red';
  if (!edge.label) return null;
  const lbl = edge.label.toLowerCase().trim();
  if (/\b(fail|fails|failed|error|err|non-zero|timeout|cannot|invalid|reject|abort)\b/i.test(lbl)) {
    return 'red';
  }
  if (/\b(ok|pass|passed|exit 0|succeed|success|valid)\b/i.test(lbl)) {
    return 'green';
  }
  return null;
}

interface NodeGeometry {
  width: number;
  height: number;
  lines: string[];
  decisionKind: 'card' | 'diamond' | null;
}

function computeNodeGeometry(node: FlowNode, decisionStyle: DecisionNodeStyle): NodeGeometry {
  const isDecision = node.shape === 'diamond';
  const decisionKind = isDecision ? decisionStyle : null;

  let maxTextW = 268;
  if (isDecision && decisionStyle === 'diamond') maxTextW = 165;
  else if (node.shape === 'circle' || node.shape === 'double-circle') maxTextW = 130;
  else if (isDecision && decisionStyle === 'card') maxTextW = 225;

  const lines = wrapText(node.label, maxTextW, 13, isDecision);
  const textW = Math.max(...lines.map((l) => measureTextWidth(l, 13, isDecision)), 24);
  const textH = lines.length * NODE_LINE_H;

  if (isDecision && decisionStyle === 'diamond') {
    const w = Math.max(118, Math.ceil(textW + textH * 1.12 + 44));
    const h = Math.max(70, Math.ceil(textH + textW * 0.34 + 34));
    return { width: w, height: h, lines, decisionKind };
  }

  if (isDecision && decisionStyle === 'card') {
    const w = Math.max(146, Math.ceil(textW + 40));
    const h = Math.max(60, Math.ceil(textH + 40));
    return { width: w, height: h, lines, decisionKind };
  }

  switch (node.shape) {
    case 'stadium':
      return {
        width: Math.max(100, Math.ceil(textW + 46)),
        height: Math.max(40, Math.ceil(textH + 22)),
        lines,
        decisionKind,
      };
    case 'subroutine':
      return {
        width: Math.max(112, Math.ceil(textW + 52)),
        height: Math.max(42, Math.ceil(textH + 22)),
        lines,
        decisionKind,
      };
    case 'cylinder':
      return {
        width: Math.max(104, Math.ceil(textW + 40)),
        height: Math.max(56, Math.ceil(textH + 36)),
        lines,
        decisionKind,
      };
    case 'circle': {
      const r = Math.max(28, Math.ceil(Math.hypot(textW / 2, textH / 2) + 14));
      return { width: r * 2, height: r * 2, lines, decisionKind };
    }
    case 'double-circle': {
      const r = Math.max(33, Math.ceil(Math.hypot(textW / 2, textH / 2) + 19));
      return { width: r * 2, height: r * 2, lines, decisionKind };
    }
    case 'hexagon':
      return {
        width: Math.max(116, Math.ceil(textW + 54)),
        height: Math.max(44, Math.ceil(textH + 24)),
        lines,
        decisionKind,
      };
    case 'parallelogram':
    case 'parallelogram-alt':
    case 'trapezoid':
    case 'trapezoid-alt':
    case 'asymmetric':
      return {
        width: Math.max(114, Math.ceil(textW + 52)),
        height: Math.max(42, Math.ceil(textH + 24)),
        lines,
        decisionKind,
      };
    case 'rounded':
    case 'rect':
    default:
      return {
        width: Math.max(92, Math.ceil(textW + 34)),
        height: Math.max(40, Math.ceil(textH + 22)),
        lines,
        decisionKind,
      };
  }
}

function measureEdgeLabel(label: string): { width: number; height: number; lines: string[] } {
  const lines = wrapText(label, 172, 11, true);
  const textW = Math.max(...lines.map((l) => measureTextWidth(l, 11, true)), 16);
  return {
    width: Math.ceil(textW + 18),
    height: lines.length === 1 ? 20 : Math.ceil(lines.length * LABEL_LINE_H + 8),
    lines,
  };
}

interface DagItem {
  id: string;
  width: number;
  height: number;
  order: number;
  isDummy: boolean;
  edgeId?: number | undefined;
}

interface DagEdge {
  id: number;
  from: string;
  to: string;
  minLen: number;
  labelWidth: number;
  labelHeight: number;
}

interface DagLayoutResult {
  positions: Map<string, { x: number; y: number; rank: number }>;
  waypoints: Map<number, Point[]>;
  backEdgeIds: Set<number>;
  width: number;
  height: number;
}

function layoutDag(
  items: DagItem[],
  edges: DagEdge[],
  direction: FlowchartDirection
): DagLayoutResult {
  const isHoriz = direction === 'LR' || direction === 'RL';
  const isRev = direction === 'BT' || direction === 'RL';

  if (items.length === 0) {
    return {
      positions: new Map(),
      waypoints: new Map(),
      backEdgeIds: new Set(),
      width: 0,
      height: 0,
    };
  }

  const itemMap = new Map<string, DagItem>(items.map((it) => [it.id, it]));
  const primaryDim = (it: DagItem): number => (isHoriz ? it.width : it.height);
  const crossDim = (it: DagItem): number => (isHoriz ? it.height : it.width);

  // 1. Cycle breaking via DFS starting from sources (in-degree 0), then declaration order.
  const outAdj = new Map<string, DagEdge[]>();
  const inCount = new Map<string, number>();
  for (const it of items) {
    outAdj.set(it.id, []);
    inCount.set(it.id, 0);
  }
  for (const e of edges) {
    if (e.from === e.to) continue;
    if (!itemMap.has(e.from) || !itemMap.has(e.to)) continue;
    outAdj.get(e.from)!.push(e);
    inCount.set(e.to, (inCount.get(e.to) ?? 0) + 1);
  }

  const visited = new Set<string>();
  const onStack = new Set<string>();
  const backEdgeIds = new Set<number>();

  const sortedStarts = [...items].sort((a, b) => {
    const ia = inCount.get(a.id) ?? 0;
    const ib = inCount.get(b.id) ?? 0;
    if ((ia === 0) !== (ib === 0)) return ia === 0 ? -1 : 1;
    return a.order - b.order;
  });

  function dfs(u: string): void {
    visited.add(u);
    onStack.add(u);
    for (const e of outAdj.get(u) ?? []) {
      if (onStack.has(e.to)) {
        backEdgeIds.add(e.id);
      } else if (!visited.has(e.to)) {
        dfs(e.to);
      }
    }
    onStack.delete(u);
  }

  for (const it of sortedStarts) {
    if (!visited.has(it.id)) dfs(it.id);
  }

  const forwardEdges = edges.filter(
    (e) => e.from !== e.to && itemMap.has(e.from) && itemMap.has(e.to) && !backEdgeIds.has(e.id)
  );

  // 2. Longest-path rank assignment on DAG.
  const rank = new Map<string, number>();
  for (const it of items) rank.set(it.id, 0);

  const dagOut = new Map<string, DagEdge[]>();
  const dagIn = new Map<string, DagEdge[]>();
  const indeg = new Map<string, number>();
  for (const it of items) {
    dagOut.set(it.id, []);
    dagIn.set(it.id, []);
    indeg.set(it.id, 0);
  }
  for (const e of forwardEdges) {
    dagOut.get(e.from)!.push(e);
    dagIn.get(e.to)!.push(e);
    indeg.set(e.to, (indeg.get(e.to) ?? 0) + 1);
  }

  const queue: string[] = items
    .filter((it) => (indeg.get(it.id) ?? 0) === 0)
    .sort((a, b) => a.order - b.order)
    .map((it) => it.id);

  const topo: string[] = [];
  while (queue.length > 0) {
    const u = queue.shift()!;
    topo.push(u);
    const ru = rank.get(u) ?? 0;
    for (const e of dagOut.get(u) ?? []) {
      const nextR = ru + Math.max(1, e.minLen);
      if (nextR > (rank.get(e.to) ?? 0)) {
        rank.set(e.to, nextR);
      }
      const d = (indeg.get(e.to) ?? 1) - 1;
      indeg.set(e.to, d);
      if (d === 0) queue.push(e.to);
    }
  }

  // Pull isolated-source nodes closer to their children so roots don't float far above.
  for (let i = topo.length - 1; i >= 0; i--) {
    const u = topo[i]!;
    if ((dagIn.get(u)?.length ?? 0) === 0 && (dagOut.get(u)?.length ?? 0) > 0) {
      let best = Infinity;
      for (const e of dagOut.get(u)!) {
        best = Math.min(best, (rank.get(e.to) ?? 0) - Math.max(1, e.minLen));
      }
      if (Number.isFinite(best) && best > (rank.get(u) ?? 0)) {
        rank.set(u, best);
      }
    }
  }

  // Normalize min rank to 0.
  let minR = Infinity;
  let maxR = 0;
  for (const r of rank.values()) {
    if (r < minR) minR = r;
    if (r > maxR) maxR = r;
  }
  if (!Number.isFinite(minR)) minR = 0;
  if (minR > 0) {
    for (const [id, r] of rank) rank.set(id, r - minR);
    maxR -= minR;
  }

  // 3. Insert dummy nodes for long forward edges (span > 1) so they reserve corridors and never cross nodes.
  const allItems = new Map<string, DagItem>(itemMap);
  const segEdges: Array<{ from: string; to: string; origEdgeId: number }> = [];
  const edgeDummyIds = new Map<number, string[]>();
  const rankMap = new Map<string, number>(rank);

  for (const e of forwardEdges) {
    const rFrom = rank.get(e.from) ?? 0;
    const rTo = rank.get(e.to) ?? 0;
    const span = rTo - rFrom;
    if (span <= 1) {
      segEdges.push({ from: e.from, to: e.to, origEdgeId: e.id });
    } else {
      const dummies: string[] = [];
      let prev = e.from;
      for (let r = rFrom + 1; r < rTo; r++) {
        const dId = `__d_${e.id}_${r}`;
        const reserveW = !isHoriz && e.labelWidth > 0 && r === rFrom + 1 ? Math.min(84, e.labelWidth * 0.6) : 14;
        const reserveH = isHoriz && e.labelHeight > 0 && r === rFrom + 1 ? Math.max(22, e.labelHeight) : 14;
        allItems.set(dId, {
          id: dId,
          width: isHoriz ? 10 : reserveW,
          height: isHoriz ? reserveH : 10,
          order: 100000 + e.id * 100 + r,
          isDummy: true,
          edgeId: e.id,
        });
        rankMap.set(dId, r);
        dummies.push(dId);
        segEdges.push({ from: prev, to: dId, origEdgeId: e.id });
        prev = dId;
      }
      segEdges.push({ from: prev, to: e.to, origEdgeId: e.id });
      edgeDummyIds.set(e.id, dummies);
    }
  }

  // Build layers
  const layers: string[][] = Array.from({ length: maxR + 1 }, () => []);
  for (const [id, r] of rankMap) {
    layers[r]!.push(id);
  }
  for (const layer of layers) {
    layer.sort((a, b) => (allItems.get(a)!.order ?? 0) - (allItems.get(b)!.order ?? 0));
  }

  // Build adjacent layer incidence maps
  const upperNeighbors = new Map<string, string[]>();
  const lowerNeighbors = new Map<string, string[]>();
  for (const id of allItems.keys()) {
    upperNeighbors.set(id, []);
    lowerNeighbors.set(id, []);
  }
  for (const se of segEdges) {
    lowerNeighbors.get(se.from)!.push(se.to);
    upperNeighbors.get(se.to)!.push(se.from);
  }

  // 4. Crossing minimization (barycenter sweeps + adjacent swap refinement).
  function countLayerCrossings(topLayer: string[], botLayer: string[]): number {
    const botPos = new Map<string, number>(botLayer.map((id, idx) => [id, idx]));
    const pairs: Array<[number, number]> = [];
    for (let i = 0; i < topLayer.length; i++) {
      const u = topLayer[i]!;
      for (const v of lowerNeighbors.get(u) ?? []) {
        const bp = botPos.get(v);
        if (bp !== undefined) pairs.push([i, bp]);
      }
    }
    let crossings = 0;
    for (let i = 0; i < pairs.length; i++) {
      const [u1, v1] = pairs[i]!;
      for (let j = i + 1; j < pairs.length; j++) {
        const [u2, v2] = pairs[j]!;
        if ((u1 < u2 && v1 > v2) || (u1 > u2 && v1 < v2)) crossings++;
      }
    }
    return crossings;
  }

  function totalCrossings(ls: string[][]): number {
    let total = 0;
    for (let r = 0; r < ls.length - 1; r++) {
      total += countLayerCrossings(ls[r]!, ls[r + 1]!);
    }
    return total;
  }

  let bestLayers = layers.map((l) => [...l]);
  let bestCross = totalCrossings(bestLayers);

  for (let iter = 0; iter < 12 && bestCross > 0; iter++) {
    // Downward sweep
    for (let r = 1; r < layers.length; r++) {
      const prevPos = new Map<string, number>(layers[r - 1]!.map((id, idx) => [id, idx]));
      const scores = new Map<string, number>();
      layers[r]!.forEach((id, idx) => {
        const ns = upperNeighbors.get(id) ?? [];
        if (ns.length === 0) {
          scores.set(id, idx);
        } else {
          const sum = ns.reduce((acc, n) => acc + (prevPos.get(n) ?? idx), 0);
          scores.set(id, sum / ns.length);
        }
      });
      layers[r]!.sort((a, b) => {
        const diff = (scores.get(a) ?? 0) - (scores.get(b) ?? 0);
        if (Math.abs(diff) > 1e-6) return diff;
        return (allItems.get(a)!.order ?? 0) - (allItems.get(b)!.order ?? 0);
      });
    }

    // Upward sweep
    for (let r = layers.length - 2; r >= 0; r--) {
      const nextPos = new Map<string, number>(layers[r + 1]!.map((id, idx) => [id, idx]));
      const scores = new Map<string, number>();
      layers[r]!.forEach((id, idx) => {
        const ns = lowerNeighbors.get(id) ?? [];
        if (ns.length === 0) {
          scores.set(id, idx);
        } else {
          const sum = ns.reduce((acc, n) => acc + (nextPos.get(n) ?? idx), 0);
          scores.set(id, sum / ns.length);
        }
      });
      layers[r]!.sort((a, b) => {
        const diff = (scores.get(a) ?? 0) - (scores.get(b) ?? 0);
        if (Math.abs(diff) > 1e-6) return diff;
        return (allItems.get(a)!.order ?? 0) - (allItems.get(b)!.order ?? 0);
      });
    }

    // Local adjacent swap refinement
    let improved = true;
    while (improved) {
      improved = false;
      for (let r = 0; r < layers.length; r++) {
        const layer = layers[r]!;
        for (let i = 0; i < layer.length - 1; i++) {
          const before =
            (r > 0 ? countLayerCrossings(layers[r - 1]!, layer) : 0) +
            (r < layers.length - 1 ? countLayerCrossings(layer, layers[r + 1]!) : 0);
          [layer[i], layer[i + 1]] = [layer[i + 1]!, layer[i]!];
          const after =
            (r > 0 ? countLayerCrossings(layers[r - 1]!, layer) : 0) +
            (r < layers.length - 1 ? countLayerCrossings(layer, layers[r + 1]!) : 0);
          if (after < before) {
            improved = true;
          } else {
            [layer[i], layer[i + 1]] = [layer[i + 1]!, layer[i]!];
          }
        }
      }
    }

    const c = totalCrossings(layers);
    if (c < bestCross) {
      bestCross = c;
      bestLayers = layers.map((l) => [...l]);
    }
  }

  const finalLayers = bestLayers;

  // 5. Coordinate assignment
  // 5a. Primary axis (layer positions)
  const layerThick: number[] = finalLayers.map((layer) => {
    let maxT = 0;
    for (const id of layer) {
      const it = allItems.get(id)!;
      if (!it.isDummy) maxT = Math.max(maxT, primaryDim(it));
    }
    return Math.max(maxT, 24);
  });

  // Compute dynamic gap between layer r and layer r + 1 based on labels on edges crossing between them.
  const layerGaps: number[] = [];
  for (let r = 0; r < finalLayers.length - 1; r++) {
    let gap = isHoriz ? LAYER_GAP_BASE_H : LAYER_GAP_BASE_V;
    for (const e of forwardEdges) {
      const rf = rank.get(e.from) ?? 0;
      const rt = rank.get(e.to) ?? 0;
      if (rf === r && rt === r + 1 && e.labelWidth > 0) {
        if (isHoriz) {
          gap = Math.max(gap, Math.min(210, e.labelWidth + 40));
        } else {
          gap = Math.max(gap, e.labelHeight + 44);
        }
      }
    }
    layerGaps.push(gap);
  }

  const layerCenterPrimary: number[] = [];
  let cursorP = 0;
  for (let r = 0; r < finalLayers.length; r++) {
    layerCenterPrimary.push(cursorP + layerThick[r]! / 2);
    cursorP += layerThick[r]! + (layerGaps[r] ?? 0);
  }
  const totalPrimary = cursorP;

  // 5b. Secondary axis (cross-layer alignment with strict non-overlap)
  const crossGap = (a: DagItem, b: DagItem): number => {
    if (a.isDummy && b.isDummy) return DUMMY_GAP;
    if (a.isDummy || b.isDummy) return isHoriz ? 24 : 28;
    return isHoriz ? NODE_GAP_H : NODE_GAP_V;
  };

  const crossCenter = new Map<string, number>();

  // Initial centered placement per layer
  for (const layer of finalLayers) {
    let cur = 0;
    const rawCenters: number[] = [];
    for (let i = 0; i < layer.length; i++) {
      const it = allItems.get(layer[i]!)!;
      const sz = crossDim(it);
      if (i > 0) {
        const prev = allItems.get(layer[i - 1]!)!;
        cur += crossGap(prev, it);
      }
      rawCenters.push(cur + sz / 2);
      cur += sz;
    }
    const halfSpan = cur / 2;
    layer.forEach((id, i) => {
      crossCenter.set(id, rawCenters[i]! - halfSpan);
    });
  }

  function packLayerTowardTargets(layer: string[], targets: number[]): void {
    const n = layer.length;
    if (n === 0) return;

    // Start from target positions, then resolve pairwise overlaps via isotonic block averaging.
    interface Block {
      indices: number[];
      desiredSum: number;
      offsets: number[]; // offset of each member relative to first member of block
    }

    const blocks: Block[] = [];
    for (let i = 0; i < n; i++) {
      blocks.push({
        indices: [i],
        desiredSum: targets[i]!,
        offsets: [0],
      });

      while (blocks.length >= 2) {
        const right = blocks[blocks.length - 1]!;
        const left = blocks[blocks.length - 2]!;
        const leftAnchor =
          (left.desiredSum - left.offsets.reduce((a, b) => a + b, 0)) / left.indices.length;
        const rightAnchor =
          (right.desiredSum - right.offsets.reduce((a, b) => a + b, 0)) / right.indices.length;

        const leftLastIdx = left.indices[left.indices.length - 1]!;
        const rightFirstIdx = right.indices[0]!;
        const leftLastPos = leftAnchor + left.offsets[left.offsets.length - 1]!;
        const rightFirstPos = rightAnchor;

        const leftItem = allItems.get(layer[leftLastIdx]!)!;
        const rightItem = allItems.get(layer[rightFirstIdx]!)!;
        const minDist = crossDim(leftItem) / 2 + crossGap(leftItem, rightItem) + crossDim(rightItem) / 2;

        if (rightFirstPos - leftLastPos < minDist) {
          const shift = left.offsets[left.offsets.length - 1]! + minDist;
          for (let k = 0; k < right.indices.length; k++) {
            left.indices.push(right.indices[k]!);
            left.offsets.push(shift + right.offsets[k]!);
          }
          left.desiredSum += right.desiredSum;
          blocks.pop();
        } else {
          break;
        }
      }
    }

    for (const blk of blocks) {
      const anchor = (blk.desiredSum - blk.offsets.reduce((a, b) => a + b, 0)) / blk.indices.length;
      for (let k = 0; k < blk.indices.length; k++) {
        crossCenter.set(layer[blk.indices[k]!]!, anchor + blk.offsets[k]!);
      }
    }
  }

  // Iterative downward & upward coordinate refinement
  for (let pass = 0; pass < 10; pass++) {
    // Downward
    for (let r = 1; r < finalLayers.length; r++) {
      const layer = finalLayers[r]!;
      const targets = layer.map((id) => {
        const ups = upperNeighbors.get(id) ?? [];
        if (ups.length === 0) return crossCenter.get(id) ?? 0;
        const avg = ups.reduce((s, u) => s + (crossCenter.get(u) ?? 0), 0) / ups.length;
        return avg;
      });
      packLayerTowardTargets(layer, targets);
    }
    // Upward
    for (let r = finalLayers.length - 2; r >= 0; r--) {
      const layer = finalLayers[r]!;
      const targets = layer.map((id) => {
        const downs = lowerNeighbors.get(id) ?? [];
        if (downs.length === 0) return crossCenter.get(id) ?? 0;
        const avg = downs.reduce((s, d) => s + (crossCenter.get(d) ?? 0), 0) / downs.length;
        return avg;
      });
      packLayerTowardTargets(layer, targets);
    }
  }

  // Normalize cross coordinates so min edge is 0
  let minC = Infinity;
  let maxC = -Infinity;
  for (const [id, c] of crossCenter) {
    const sz = crossDim(allItems.get(id)!);
    minC = Math.min(minC, c - sz / 2);
    maxC = Math.max(maxC, c + sz / 2);
  }
  if (!Number.isFinite(minC)) {
    minC = 0;
    maxC = 0;
  }

  const positions = new Map<string, { x: number; y: number; rank: number }>();
  const allCoords = new Map<string, Point>();

  for (const [id, it] of allItems) {
    const r = rankMap.get(id) ?? 0;
    let p = layerCenterPrimary[r]!;
    if (isRev) p = totalPrimary - p;
    const c = (crossCenter.get(id) ?? 0) - minC;
    const cx = isHoriz ? p : c;
    const cy = isHoriz ? c : p;
    allCoords.set(id, { x: cx, y: cy });
    if (!it.isDummy) {
      positions.set(id, {
        x: cx - it.width / 2,
        y: cy - it.height / 2,
        rank: r,
      });
    }
  }

  const waypoints = new Map<number, Point[]>();
  for (const [edgeId, dummies] of edgeDummyIds) {
    waypoints.set(
      edgeId,
      dummies.map((dId) => allCoords.get(dId)!)
    );
  }

  const totalCross = Math.max(0, maxC - minC);
  return {
    positions,
    waypoints,
    backEdgeIds,
    width: isHoriz ? totalPrimary : totalCross,
    height: isHoriz ? totalCross : totalPrimary,
  };
}

interface RectBox {
  x: number;
  y: number;
  width: number;
  height: number;
}

function rectsOverlap(a: RectBox, b: RectBox, pad = 0): boolean {
  return (
    a.x - pad < b.x + b.width &&
    a.x + a.width + pad > b.x &&
    a.y - pad < b.y + b.height &&
    a.y + a.height + pad > b.y
  );
}

function shapeBoundaryPoint(
  box: RectBox,
  shape: FlowNode['shape'] | 'subgraph',
  decisionStyle: DecisionNodeStyle,
  target: Point
): Point {
  const cx = box.x + box.width / 2;
  const cy = box.y + box.height / 2;
  const dx = target.x - cx;
  const dy = target.y - cy;
  if (Math.abs(dx) < 1e-4 && Math.abs(dy) < 1e-4) {
    return { x: cx, y: box.y + box.height };
  }

  if (shape === 'circle' || shape === 'double-circle') {
    const r = box.width / 2;
    const len = Math.hypot(dx, dy);
    return { x: cx + (dx / len) * r, y: cy + (dy / len) * r };
  }

  if (shape === 'diamond' && decisionStyle === 'diamond') {
    const hw = box.width / 2;
    const hh = box.height / 2;
    const denom = Math.abs(dx) / hw + Math.abs(dy) / hh;
    const t = denom > 0 ? 1 / denom : 1;
    return { x: cx + dx * t, y: cy + dy * t };
  }

  if (shape === 'hexagon') {
    const hw = box.width / 2;
    const hh = box.height / 2;
    const cut = Math.min(16, box.height * 0.36);
    const poly: Point[] = [
      { x: cx - hw + cut, y: cy - hh },
      { x: cx + hw - cut, y: cy - hh },
      { x: cx + hw, y: cy },
      { x: cx + hw - cut, y: cy + hh },
      { x: cx - hw + cut, y: cy + hh },
      { x: cx - hw, y: cy },
    ];
    return rayPolygonIntersection({ x: cx, y: cy }, { x: dx, y: dy }, poly);
  }

  if (shape === 'parallelogram') {
    const sk = Math.min(15, box.width * 0.16);
    const poly: Point[] = [
      { x: box.x + sk, y: box.y },
      { x: box.x + box.width, y: box.y },
      { x: box.x + box.width - sk, y: box.y + box.height },
      { x: box.x, y: box.y + box.height },
    ];
    return rayPolygonIntersection({ x: cx, y: cy }, { x: dx, y: dy }, poly);
  }

  if (shape === 'parallelogram-alt') {
    const sk = Math.min(15, box.width * 0.16);
    const poly: Point[] = [
      { x: box.x, y: box.y },
      { x: box.x + box.width - sk, y: box.y },
      { x: box.x + box.width, y: box.y + box.height },
      { x: box.x + sk, y: box.y + box.height },
    ];
    return rayPolygonIntersection({ x: cx, y: cy }, { x: dx, y: dy }, poly);
  }

  if (shape === 'trapezoid') {
    const sk = Math.min(15, box.width * 0.16);
    const poly: Point[] = [
      { x: box.x + sk, y: box.y },
      { x: box.x + box.width - sk, y: box.y },
      { x: box.x + box.width, y: box.y + box.height },
      { x: box.x, y: box.y + box.height },
    ];
    return rayPolygonIntersection({ x: cx, y: cy }, { x: dx, y: dy }, poly);
  }

  if (shape === 'trapezoid-alt') {
    const sk = Math.min(15, box.width * 0.16);
    const poly: Point[] = [
      { x: box.x, y: box.y },
      { x: box.x + box.width, y: box.y },
      { x: box.x + box.width - sk, y: box.y + box.height },
      { x: box.x + sk, y: box.y + box.height },
    ];
    return rayPolygonIntersection({ x: cx, y: cy }, { x: dx, y: dy }, poly);
  }

  if (shape === 'asymmetric') {
    const notch = Math.min(14, box.width * 0.16);
    const poly: Point[] = [
      { x: box.x, y: box.y },
      { x: box.x + box.width, y: box.y },
      { x: box.x + box.width, y: box.y + box.height },
      { x: box.x, y: box.y + box.height },
      { x: box.x + notch, y: cy },
    ];
    return rayPolygonIntersection({ x: cx, y: cy }, { x: dx, y: dy }, poly);
  }

  // Default: bounding box intersection
  const hw = box.width / 2;
  const hh = box.height / 2;
  const tx = Math.abs(dx) > 1e-6 ? hw / Math.abs(dx) : Infinity;
  const ty = Math.abs(dy) > 1e-6 ? hh / Math.abs(dy) : Infinity;
  const t = Math.min(tx, ty);
  return { x: cx + dx * t, y: cy + dy * t };
}

function rayPolygonIntersection(origin: Point, dir: Point, poly: Point[]): Point {
  let bestT = Infinity;
  for (let i = 0; i < poly.length; i++) {
    const a = poly[i]!;
    const b = poly[(i + 1) % poly.length]!;
    const ex = b.x - a.x;
    const ey = b.y - a.y;
    const denom = dir.x * ey - dir.y * ex;
    if (Math.abs(denom) < 1e-9) continue;
    const qpx = a.x - origin.x;
    const qpy = a.y - origin.y;
    const t = (qpx * ey - qpy * ex) / denom;
    const u = (qpx * dir.y - qpy * dir.x) / denom;
    if (t >= 0 && u >= -1e-6 && u <= 1 + 1e-6 && t < bestT) {
      bestT = t;
    }
  }
  if (!Number.isFinite(bestT)) return origin;
  return { x: origin.x + dir.x * bestT, y: origin.y + dir.y * bestT };
}

function simplifyPolyline(pts: Point[]): Point[] {
  const dedup: Point[] = [];
  for (const p of pts) {
    const last = dedup.at(-1);
    if (!last || Math.hypot(p.x - last.x, p.y - last.y) > 0.5) {
      dedup.push(p);
    }
  }
  if (dedup.length <= 2) return dedup;
  const out: Point[] = [dedup[0]!];
  for (let i = 1; i < dedup.length - 1; i++) {
    const prev = out.at(-1)!;
    const cur = dedup[i]!;
    const next = dedup[i + 1]!;
    const collinearX = Math.abs(prev.x - cur.x) < 0.8 && Math.abs(cur.x - next.x) < 0.8;
    const collinearY = Math.abs(prev.y - cur.y) < 0.8 && Math.abs(cur.y - next.y) < 0.8;
    if (!collinearX && !collinearY) out.push(cur);
  }
  out.push(dedup.at(-1)!);
  return out;
}

function pointAtFraction(pts: Point[], frac: number): { point: Point; tangent: Point } {
  if (pts.length < 2) return { point: pts[0] ?? { x: 0, y: 0 }, tangent: { x: 1, y: 0 } };
  let total = 0;
  const lens: number[] = [];
  for (let i = 0; i < pts.length - 1; i++) {
    const d = Math.hypot(pts[i + 1]!.x - pts[i]!.x, pts[i + 1]!.y - pts[i]!.y);
    lens.push(d);
    total += d;
  }
  if (total < 1e-4) return { point: pts[0]!, tangent: { x: 1, y: 0 } };
  const target = Math.max(0, Math.min(1, frac)) * total;
  let acc = 0;
  for (let i = 0; i < lens.length; i++) {
    const d = lens[i]!;
    if (acc + d >= target || i === lens.length - 1) {
      const local = d > 1e-4 ? (target - acc) / d : 0;
      const a = pts[i]!;
      const b = pts[i + 1]!;
      const len = Math.max(1e-4, d);
      return {
        point: { x: a.x + (b.x - a.x) * local, y: a.y + (b.y - a.y) * local },
        tangent: { x: (b.x - a.x) / len, y: (b.y - a.y) / len },
      };
    }
    acc += d;
  }
  return { point: pts[0]!, tangent: { x: 1, y: 0 } };
}

function segmentIntersectsRect(a: Point, b: Point, r: RectBox, pad = 2): boolean {
  const minX = r.x - pad;
  const maxX = r.x + r.width + pad;
  const minY = r.y - pad;
  const maxY = r.y + r.height + pad;
  const segMinX = Math.min(a.x, b.x);
  const segMaxX = Math.max(a.x, b.x);
  const segMinY = Math.min(a.y, b.y);
  const segMaxY = Math.max(a.y, b.y);
  if (segMaxX < minX || segMinX > maxX || segMaxY < minY || segMinY > maxY) return false;
  // Orthogonal segment check is exact with AABB; for diagonal segments use Liang-Barsky.
  const dx = b.x - a.x;
  const dy = b.y - a.y;
  let t0 = 0;
  let t1 = 1;
  const checks: Array<[number, number]> = [
    [-dx, a.x - minX],
    [dx, maxX - a.x],
    [-dy, a.y - minY],
    [dy, maxY - a.y],
  ];
  for (const [p, q] of checks) {
    if (Math.abs(p) < 1e-9) {
      if (q < 0) return false;
    } else {
      const rVal = q / p;
      if (p < 0) {
        if (rVal > t1) return false;
        if (rVal > t0) t0 = rVal;
      } else {
        if (rVal < t0) return false;
        if (rVal < t1) t1 = rVal;
      }
    }
  }
  return t0 <= t1;
}

export function layoutFlowchart(
  parsed: ParsedFlowchart,
  options?: FlowchartRenderOptions
): LaidOutFlowchart {
  const decisionStyle: DecisionNodeStyle = options?.decisionStyle ?? 'card';
  const colorMode: NodeColorMode = options?.colorMode ?? 'role';

  const incomingFailEdges = new Set<string>();
  for (const e of parsed.edges) {
    if (e.endHead === 'cross') incomingFailEdges.add(e.to);
  }

  const nodeGeom = new Map<string, NodeGeometry>();
  const nodeTone = new Map<string, OrbitTone>();
  for (const n of parsed.nodes) {
    nodeGeom.set(n.id, computeNodeGeometry(n, decisionStyle));
    nodeTone.set(n.id, resolveNodeTone(n, parsed, colorMode, incomingFailEdges));
  }

  const subgraphMap = new Map<string, FlowSubgraph>(parsed.subgraphs.map((s) => [s.id, s]));
  const nodeMap = new Map<string, FlowNode>(parsed.nodes.map((n) => [n.id, n]));

  // Helper: map any entity id (node or subgraph) to its ancestor chain [self, parent, ..., root]
  function ownerChain(id: string, isSg: boolean): string[] {
    const chain: string[] = [id];
    let cur: string | null = isSg ? (subgraphMap.get(id)?.parentId ?? null) : (nodeMap.get(id)?.subgraphId ?? null);
    while (cur) {
      chain.push(cur);
      cur = subgraphMap.get(cur)?.parentId ?? null;
    }
    return chain;
  }

  // Recursively lay out a container (`sgId === null` means the root chart).
  interface ContainerLayout {
    width: number;
    height: number;
    nodePos: Map<string, { x: number; y: number; rank: number }>;
    sgRects: Map<string, { x: number; y: number; width: number; height: number; depth: number; titleLines: string[] }>;
    waypoints: Map<number, Point[]>;
    backEdgeIds: Set<number>;
    direction: FlowchartDirection;
  }

  function layoutContainer(sgId: string | null, depth: number, inheritedDir: FlowchartDirection): ContainerLayout {
    const sg = sgId ? subgraphMap.get(sgId)! : null;
    const dir: FlowchartDirection = sg?.direction ?? inheritedDir;

    const childNodeIds = sg
      ? sg.nodeIds
      : parsed.nodes.filter((n) => n.subgraphId === null).map((n) => n.id);
    const childSgIds = sg
      ? sg.childSubgraphIds
      : parsed.subgraphs.filter((s) => s.parentId === null).map((s) => s.id);

    // Lay out child subgraphs bottom-up first.
    const childSgLayouts = new Map<string, ContainerLayout>();
    const childSgTitles = new Map<string, string[]>();
    const childSgHeaderH = new Map<string, number>();

    for (const csgId of childSgIds) {
      const csg = subgraphMap.get(csgId)!;
      const subLayout = layoutContainer(csgId, depth + 1, dir);
      const titleLines = csg.title ? wrapText(csg.title, Math.max(160, subLayout.width + SG_PAD_X * 2 - 24), 11, true) : [];
      const titleW = titleLines.length
        ? Math.max(...titleLines.map((l) => measureTextWidth(l, 11, true))) + 28
        : 0;
      const headerH = titleLines.length ? Math.max(SG_HEADER_H, titleLines.length * 15 + 16) : 16;
      const boxW = Math.max(120, subLayout.width + SG_PAD_X * 2, titleW);
      const boxH = Math.max(64, subLayout.height + headerH + SG_PAD_BOTTOM);
      childSgLayouts.set(csgId, { ...subLayout, width: boxW, height: boxH });
      childSgTitles.set(csgId, titleLines);
      childSgHeaderH.set(csgId, headerH);
    }

    // Build DAG items at this container level.
    const memberSet = new Set<string>([...childNodeIds, ...childSgIds]);
    const dagItems: DagItem[] = [];
    for (const nid of childNodeIds) {
      const n = nodeMap.get(nid)!;
      const g = nodeGeom.get(nid)!;
      dagItems.push({ id: nid, width: g.width, height: g.height, order: n.order, isDummy: false });
    }
    for (const csgId of childSgIds) {
      const csg = subgraphMap.get(csgId)!;
      const lay = childSgLayouts.get(csgId)!;
      dagItems.push({ id: csgId, width: lay.width, height: lay.height, order: csg.order + 0.5, isDummy: false });
    }

    // Project every edge whose both endpoints live inside this container (possibly inside different child subgraphs)
    // onto the direct children of this container.
    function directChildFor(id: string, isSg: boolean): string | null {
      const chain = ownerChain(id, isSg);
      for (const candidate of chain) {
        if (memberSet.has(candidate)) return candidate;
      }
      return null;
    }

    const dagEdges: DagEdge[] = [];
    const directEdgeMap = new Set<number>();

    for (const e of parsed.edges) {
      const u = directChildFor(e.from, e.fromIsSubgraph);
      const v = directChildFor(e.to, e.toIsSubgraph);
      if (!u || !v || u === v) continue;
      // Only direct edges (not already handled inside a single child subgraph) reach here because u !== v!
      const lbl = e.label ? measureEdgeLabel(e.label) : null;
      dagEdges.push({
        id: e.index,
        from: u,
        to: v,
        minLen: e.minLen,
        labelWidth: lbl ? lbl.width : 0,
        labelHeight: lbl ? lbl.height : 0,
      });
      if (u === e.from && v === e.to) {
        directEdgeMap.add(e.index);
      }
    }

    const dag = layoutDag(dagItems, dagEdges, dir);

    const nodePos = new Map<string, { x: number; y: number; rank: number }>();
    const sgRects = new Map<
      string,
      { x: number; y: number; width: number; height: number; depth: number; titleLines: string[] }
    >();
    const waypoints = new Map<number, Point[]>();
    const backEdgeIds = new Set<number>(dag.backEdgeIds);

    for (const nid of childNodeIds) {
      const p = dag.positions.get(nid)!;
      nodePos.set(nid, p);
    }

    for (const [edgeId, pts] of dag.waypoints) {
      if (directEdgeMap.has(edgeId)) {
        waypoints.set(edgeId, pts);
      }
    }

    for (const csgId of childSgIds) {
      const p = dag.positions.get(csgId)!;
      const lay = childSgLayouts.get(csgId)!;
      const headerH = childSgHeaderH.get(csgId)!;
      const titleLines = childSgTitles.get(csgId)!;

      // Center inner content horizontally if title stretched box wider than content
      const innerContentW = lay.width - SG_PAD_X * 2;
      let maxInnerX = 0;
      for (const [nid, np] of lay.nodePos) {
        const nw = nodeGeom.get(nid)?.width ?? 0;
        maxInnerX = Math.max(maxInnerX, np.x + nw);
      }
      for (const sr of lay.sgRects.values()) {
        maxInnerX = Math.max(maxInnerX, sr.x + sr.width);
      }
      const extraX = maxInnerX > 0 ? Math.max(0, (innerContentW - maxInnerX) / 2) : 0;
      const ox = p.x + SG_PAD_X + extraX;
      const oy = p.y + headerH;

      sgRects.set(csgId, {
        x: p.x,
        y: p.y,
        width: lay.width,
        height: lay.height,
        depth: depth + 1,
        titleLines,
      });

      for (const [nid, np] of lay.nodePos) {
        nodePos.set(nid, { x: np.x + ox, y: np.y + oy, rank: np.rank });
      }
      for (const [subSgId, sr] of lay.sgRects) {
        sgRects.set(subSgId, {
          x: sr.x + ox,
          y: sr.y + oy,
          width: sr.width,
          height: sr.height,
          depth: sr.depth,
          titleLines: sr.titleLines,
        });
      }
      for (const [eid, pts] of lay.waypoints) {
        waypoints.set(
          eid,
          pts.map((pt) => ({ x: pt.x + ox, y: pt.y + oy }))
        );
      }
      for (const bid of lay.backEdgeIds) {
        backEdgeIds.add(bid);
      }
    }

    return {
      width: dag.width,
      height: dag.height,
      nodePos,
      sgRects,
      waypoints,
      backEdgeIds,
      direction: dir,
    };
  }

  const rootLayout = layoutContainer(null, 0, parsed.direction);

  const layoutNodes: LayoutNode[] = parsed.nodes.map((node) => {
    const pos = rootLayout.nodePos.get(node.id) ?? { x: 0, y: 0, rank: 0 };
    const geom = nodeGeom.get(node.id)!;
    return {
      node,
      x: pos.x,
      y: pos.y,
      width: geom.width,
      height: geom.height,
      lines: geom.lines,
      tone: nodeTone.get(node.id)!,
      decisionKind: geom.decisionKind,
      rank: pos.rank,
    };
  });

  const layoutNodeMap = new Map<string, LayoutNode>(layoutNodes.map((ln) => [ln.node.id, ln]));

  const layoutSubgraphs: LayoutSubgraph[] = parsed.subgraphs.map((sg) => {
    const r = rootLayout.sgRects.get(sg.id) ?? {
      x: 0,
      y: 0,
      width: 120,
      height: 64,
      depth: 1,
      titleLines: sg.title ? [sg.title] : [],
    };
    return {
      subgraph: sg,
      x: r.x,
      y: r.y,
      width: r.width,
      height: r.height,
      depth: r.depth,
      titleLines: r.titleLines,
    };
  });
  // Sort subgraphs outer-to-inner for paint order
  layoutSubgraphs.sort((a, b) => a.depth - b.depth || a.subgraph.order - b.subgraph.order);
  const layoutSgMap = new Map<string, LayoutSubgraph>(layoutSubgraphs.map((ls) => [ls.subgraph.id, ls]));

  // Group parallel edges between the same unordered endpoint pair
  const pairGroups = new Map<string, FlowEdge[]>();
  for (const e of parsed.edges) {
    if (e.from === e.to && e.fromIsSubgraph === e.toIsSubgraph) continue;
    const ka = `${e.fromIsSubgraph ? 'sg:' : 'n:'}${e.from}`;
    const kb = `${e.toIsSubgraph ? 'sg:' : 'n:'}${e.to}`;
    const key = ka < kb ? `${ka}||${kb}` : `${kb}||${ka}`;
    const list = pairGroups.get(key) ?? [];
    list.push(e);
    pairGroups.set(key, list);
  }

  const parallelOffsetMap = new Map<number, number>();
  for (const group of pairGroups.values()) {
    if (group.length <= 1) {
      parallelOffsetMap.set(group[0]!.index, 0);
      continue;
    }
    const mid = (group.length - 1) / 2;
    group.forEach((e, idx) => {
      parallelOffsetMap.set(e.index, idx - mid);
    });
  }

  // Helper to fetch endpoint box & shape
  function getEndpoint(id: string, isSg: boolean): { box: RectBox; shape: FlowNode['shape'] | 'subgraph'; dir: FlowchartDirection } | null {
    if (isSg) {
      const ls = layoutSgMap.get(id);
      if (!ls) return null;
      return {
        box: { x: ls.x, y: ls.y, width: ls.width, height: ls.height },
        shape: 'subgraph',
        dir: ls.subgraph.direction ?? parsed.direction,
      };
    }
    const ln = layoutNodeMap.get(id);
    if (!ln) return null;
    let dir = parsed.direction;
    let sgId = ln.node.subgraphId;
    while (sgId) {
      const sg = subgraphMap.get(sgId);
      if (sg?.direction) {
        dir = sg.direction;
        break;
      }
      sgId = sg?.parentId ?? null;
    }
    return {
      box: { x: ln.x, y: ln.y, width: ln.width, height: ln.height },
      shape: ln.node.shape,
      dir,
    };
  }

  // Effective flow direction between two endpoints: use the lowest common ancestor container's direction.
  function effectiveDir(e: FlowEdge): FlowchartDirection {
    const fromAncestors = ownerChain(e.from, e.fromIsSubgraph).slice(1);
    const toAncestorSet = new Set(ownerChain(e.to, e.toIsSubgraph).slice(1));
    let lca: string | null = null;
    for (const sgId of fromAncestors) {
      if (toAncestorSet.has(sgId)) {
        lca = sgId;
        break;
      }
    }
    while (lca) {
      const sg = subgraphMap.get(lca);
      if (sg?.direction) return sg.direction;
      lca = sg?.parentId ?? null;
    }
    return parsed.direction;
  }

  // Pre-compute port distribution for edges leaving or entering rectangular faces
  const outPortSlots = new Map<string, FlowEdge[]>();
  const inPortSlots = new Map<string, FlowEdge[]>();
  for (const e of parsed.edges) {
    if (e.from === e.to && e.fromIsSubgraph === e.toIsSubgraph) continue;
    if (rootLayout.backEdgeIds.has(e.index)) continue;
    const fKey = `${e.fromIsSubgraph ? 'sg:' : 'n:'}${e.from}`;
    const tKey = `${e.toIsSubgraph ? 'sg:' : 'n:'}${e.to}`;
    (outPortSlots.get(fKey) ?? (outPortSlots.set(fKey, []), outPortSlots.get(fKey)!)).push(e);
    (inPortSlots.get(tKey) ?? (inPortSlots.set(tKey, []), inPortSlots.get(tKey)!)).push(e);
  }

  function portFraction(list: FlowEdge[] | undefined, edge: FlowEdge, isOut: boolean, isHoriz: boolean): number {
    if (!list || list.length <= 1) return 0;
    const sorted = [...list].sort((a, b) => {
      const ea = getEndpoint(isOut ? a.to : a.from, isOut ? a.toIsSubgraph : a.fromIsSubgraph);
      const eb = getEndpoint(isOut ? b.to : b.from, isOut ? b.toIsSubgraph : b.fromIsSubgraph);
      if (!ea || !eb) return a.index - b.index;
      const ca = isHoriz ? ea.box.y + ea.box.height / 2 : ea.box.x + ea.box.width / 2;
      const cb = isHoriz ? eb.box.y + eb.box.height / 2 : eb.box.x + eb.box.width / 2;
      if (Math.abs(ca - cb) > 1) return ca - cb;
      return a.index - b.index;
    });
    const idx = sorted.findIndex((x) => x.index === edge.index);
    const mid = (sorted.length - 1) / 2;
    return sorted.length > 1 ? (idx - mid) / Math.max(1, sorted.length - 1) : 0;
  }

  // Track back-edge channels so multiple back-edges never overlap
  let backChannelIdx = 0;
  const selfLoopCount = new Map<string, number>();

  const allNodeBoxes = layoutNodes.map((ln) => ({
    id: ln.node.id,
    box: { x: ln.x, y: ln.y, width: ln.width, height: ln.height },
  }));

  const routedEdges: LayoutEdge[] = [];

  for (const e of parsed.edges) {
    const src = getEndpoint(e.from, e.fromIsSubgraph);
    const dst = getEndpoint(e.to, e.toIsSubgraph);
    if (!src || !dst) continue;

    const dir = effectiveDir(e);
    const isHoriz = dir === 'LR' || dir === 'RL';
    const isRev = dir === 'BT' || dir === 'RL';
    const edgeTone = resolveEdgeTone(e, colorMode);
    const isSelfLoop = e.from === e.to && e.fromIsSubgraph === e.toIsSubgraph;
    const isBack = !isSelfLoop && rootLayout.backEdgeIds.has(e.index);
    const pOff = parallelOffsetMap.get(e.index) ?? 0;

    let points: Point[] = [];

    const obstacles = allNodeBoxes.filter(
      (nb) => nb.id !== e.from && nb.id !== e.to
    );
    const polylineHitsObstacle = (pts: Point[]): boolean => {
      for (let i = 0; i < pts.length - 1; i++) {
        for (const obs of obstacles) {
          if (segmentIntersectsRect(pts[i]!, pts[i + 1]!, obs.box, 2)) {
            return true;
          }
        }
      }
      return false;
    };

    if (isSelfLoop) {
      const k = selfLoopCount.get(e.from) ?? 0;
      selfLoopCount.set(e.from, k + 1);
      const b = src.box;
      const reach = 34 + k * 24;
      if (isHoriz) {
        const x1 = b.x + b.width * 0.68;
        const x2 = b.x + b.width * 0.32;
        const bottomLoop: Point[] = [
          { x: x1, y: b.y + b.height },
          { x: x1, y: b.y + b.height + reach },
          { x: x2, y: b.y + b.height + reach },
          { x: x2, y: b.y + b.height },
        ];
        const topLoop: Point[] = [
          { x: x1, y: b.y },
          { x: x1, y: b.y - reach },
          { x: x2, y: b.y - reach },
          { x: x2, y: b.y },
        ];
        if (!polylineHitsObstacle(bottomLoop)) {
          points = bottomLoop;
        } else if (!polylineHitsObstacle(topLoop)) {
          points = topLoop;
        } else {
          const tight = Math.min(20, reach);
          points = [
            { x: x1, y: b.y + b.height },
            { x: x1, y: b.y + b.height + tight },
            { x: x2, y: b.y + b.height + tight },
            { x: x2, y: b.y + b.height },
          ];
        }
      } else {
        const y1 = b.y + b.height * 0.32;
        const y2 = b.y + b.height * 0.68;
        const rightLoop: Point[] = [
          { x: b.x + b.width, y: y1 },
          { x: b.x + b.width + reach, y: y1 },
          { x: b.x + b.width + reach, y: y2 },
          { x: b.x + b.width, y: y2 },
        ];
        const leftLoop: Point[] = [
          { x: b.x, y: y1 },
          { x: b.x - reach, y: y1 },
          { x: b.x - reach, y: y2 },
          { x: b.x, y: y2 },
        ];
        if (!polylineHitsObstacle(rightLoop)) {
          points = rightLoop;
        } else if (!polylineHitsObstacle(leftLoop)) {
          points = leftLoop;
        } else {
          const tight = Math.min(22, reach);
          points = [
            { x: b.x + b.width, y: y1 },
            { x: b.x + b.width + tight, y: y1 },
            { x: b.x + b.width + tight, y: y2 },
            { x: b.x + b.width, y: y2 },
          ];
        }
      }
    } else if (isBack) {
      // Route back-edges cleanly outside the outer perimeter of all spanned nodes
      const channel = backChannelIdx++;
      const sb = src.box;
      const db = dst.box;
      const scx = sb.x + sb.width / 2;
      const scy = sb.y + sb.height / 2;
      const dcx = db.x + db.width / 2;
      const dcy = db.y + db.height / 2;
      const sign = isRev ? -1 : 1;

      if (isHoriz) {
        const spanMinX = Math.min(sb.x, db.x) - 10;
        const spanMaxX = Math.max(sb.x + sb.width, db.x + db.width) + 10;
        let minY = Math.min(sb.y, db.y);
        let maxY = Math.max(sb.y + sb.height, db.y + db.height);
        for (const nb of allNodeBoxes) {
          if (nb.box.x + nb.box.width >= spanMinX && nb.box.x <= spanMaxX) {
            minY = Math.min(minY, nb.box.y);
            maxY = Math.max(maxY, nb.box.y + nb.box.height);
          }
        }
        const botLaneY = maxY + 34 + channel * 30;
        const topLaneY = minY - 34 - channel * 30;
        const makeDirect = (laneY: number): Point[] => {
          const s = shapeBoundaryPoint(sb, src.shape, decisionStyle, { x: scx, y: laneY });
          const d = shapeBoundaryPoint(db, dst.shape, decisionStyle, { x: dcx, y: laneY });
          return simplifyPolyline([s, { x: s.x, y: laneY }, { x: d.x, y: laneY }, d]);
        };
        const botDirect = makeDirect(botLaneY);
        const topDirect = makeDirect(topLaneY);
        if (!polylineHitsObstacle(botDirect)) {
          points = botDirect;
        } else if (!polylineHitsObstacle(topDirect)) {
          points = topDirect;
        } else {
          // Step into inter-rank gutters before heading to the perimeter lane so sibling nodes are never crossed.
          const sx = isRev ? sb.x : sb.x + sb.width;
          const dx = isRev ? db.x + db.width : db.x;
          const sGutter = sx + sign * 18;
          const dGutter = dx - sign * 18;
          points = simplifyPolyline([
            { x: sx, y: scy },
            { x: sGutter, y: scy },
            { x: sGutter, y: botLaneY },
            { x: dGutter, y: botLaneY },
            { x: dGutter, y: dcy },
            { x: dx, y: dcy },
          ]);
        }
      } else {
        const spanMinY = Math.min(sb.y, db.y) - 10;
        const spanMaxY = Math.max(sb.y + sb.height, db.y + db.height) + 10;
        let minX = Math.min(sb.x, db.x);
        let maxX = Math.max(sb.x + sb.width, db.x + db.width);
        for (const nb of allNodeBoxes) {
          if (nb.box.y + nb.box.height >= spanMinY && nb.box.y <= spanMaxY) {
            minX = Math.min(minX, nb.box.x);
            maxX = Math.max(maxX, nb.box.x + nb.box.width);
          }
        }
        const rightLaneX = maxX + 36 + channel * 32;
        const leftLaneX = minX - 36 - channel * 32;
        const makeDirect = (laneX: number): Point[] => {
          const s = shapeBoundaryPoint(sb, src.shape, decisionStyle, { x: laneX, y: scy });
          const d = shapeBoundaryPoint(db, dst.shape, decisionStyle, { x: laneX, y: dcy });
          return simplifyPolyline([s, { x: laneX, y: s.y }, { x: laneX, y: d.y }, d]);
        };
        const rightDirect = makeDirect(rightLaneX);
        const leftDirect = makeDirect(leftLaneX);
        if (!polylineHitsObstacle(rightDirect)) {
          points = rightDirect;
        } else if (!polylineHitsObstacle(leftDirect)) {
          points = leftDirect;
        } else {
          // Step into inter-rank gutters before heading to the perimeter lane so sibling nodes are never crossed.
          const sy = isRev ? sb.y : sb.y + sb.height;
          const dy = isRev ? db.y + db.height : db.y;
          const sGutter = sy + sign * 18;
          const dGutter = dy - sign * 18;
          points = simplifyPolyline([
            { x: scx, y: sy },
            { x: scx, y: sGutter },
            { x: rightLaneX, y: sGutter },
            { x: rightLaneX, y: dGutter },
            { x: dcx, y: dGutter },
            { x: dcx, y: dy },
          ]);
        }
      }
    } else {
      const sb = src.box;
      const db = dst.box;
      const scx = sb.x + sb.width / 2;
      const scy = sb.y + sb.height / 2;
      const dcx = db.x + db.width / 2;
      const dcy = db.y + db.height / 2;
      const wps = rootLayout.waypoints.get(e.index) ?? [];
      const firstTarget = wps[0] ?? { x: dcx, y: dcy };

      const fKey = `${e.fromIsSubgraph ? 'sg:' : 'n:'}${e.from}`;
      const tKey = `${e.toIsSubgraph ? 'sg:' : 'n:'}${e.to}`;
      const outFrac = portFraction(outPortSlots.get(fKey), e, true, isHoriz);
      const inFrac = portFraction(inPortSlots.get(tKey), e, false, isHoriz);

      // Compute start & end anchor points
      let startPt: Point;
      let endPt: Point;
      const sign = isRev ? -1 : 1;

      if (src.shape === 'diamond' && decisionStyle === 'diamond') {
        if (!isHoriz) {
          if (firstTarget.x < scx - sb.width * 0.22) {
            startPt = { x: sb.x, y: scy };
          } else if (firstTarget.x > scx + sb.width * 0.22) {
            startPt = { x: sb.x + sb.width, y: scy };
          } else {
            startPt = { x: scx, y: isRev ? sb.y : sb.y + sb.height };
          }
        } else {
          if (firstTarget.y < scy - sb.height * 0.22) {
            startPt = { x: scx, y: sb.y };
          } else if (firstTarget.y > scy + sb.height * 0.22) {
            startPt = { x: scx, y: sb.y + sb.height };
          } else {
            startPt = { x: isRev ? sb.x : sb.x + sb.width, y: scy };
          }
        }
      } else if (
        src.shape === 'circle' ||
        src.shape === 'double-circle' ||
        src.shape === 'hexagon' ||
        src.shape === 'parallelogram' ||
        src.shape === 'parallelogram-alt' ||
        src.shape === 'trapezoid' ||
        src.shape === 'trapezoid-alt' ||
        src.shape === 'asymmetric'
      ) {
        const aim = isHoriz
          ? { x: scx + sign * 80, y: scy + outFrac * sb.height * 0.45 + pOff * 16 }
          : { x: scx + outFrac * sb.width * 0.45 + pOff * 16, y: scy + sign * 80 };
        startPt = shapeBoundaryPoint(sb, src.shape, decisionStyle, aim);
      } else {
        if (isHoriz) {
          const offset = outFrac * Math.min(sb.height * 0.44, 28) + pOff * 12;
          startPt = {
            x: isRev ? sb.x : sb.x + sb.width,
            y: Math.max(sb.y + 8, Math.min(sb.y + sb.height - 8, scy + offset)),
          };
        } else {
          const offset = outFrac * Math.min(sb.width * 0.48, 56) + pOff * 18;
          startPt = {
            x: Math.max(sb.x + 12, Math.min(sb.x + sb.width - 12, scx + offset)),
            y: isRev ? sb.y : sb.y + sb.height,
          };
        }
      }

      if (dst.shape === 'diamond' && decisionStyle === 'diamond') {
        if (!isHoriz) {
          endPt = { x: dcx, y: isRev ? db.y + db.height : db.y };
        } else {
          endPt = { x: isRev ? db.x + db.width : db.x, y: dcy };
        }
      } else if (
        dst.shape === 'circle' ||
        dst.shape === 'double-circle' ||
        dst.shape === 'hexagon' ||
        dst.shape === 'parallelogram' ||
        dst.shape === 'parallelogram-alt' ||
        dst.shape === 'trapezoid' ||
        dst.shape === 'trapezoid-alt' ||
        dst.shape === 'asymmetric'
      ) {
        const aim = isHoriz
          ? { x: dcx - sign * 80, y: dcy + inFrac * db.height * 0.45 + pOff * 16 }
          : { x: dcx + inFrac * db.width * 0.45 + pOff * 16, y: dcy - sign * 80 };
        endPt = shapeBoundaryPoint(db, dst.shape, decisionStyle, aim);
      } else {
        if (isHoriz) {
          const offset = inFrac * Math.min(db.height * 0.44, 28) + pOff * 12;
          endPt = {
            x: isRev ? db.x + db.width : db.x,
            y: Math.max(db.y + 8, Math.min(db.y + db.height - 8, dcy + offset)),
          };
        } else {
          const offset = inFrac * Math.min(db.width * 0.48, 56) + pOff * 18;
          endPt = {
            x: Math.max(db.x + 12, Math.min(db.x + db.width - 12, dcx + offset)),
            y: isRev ? db.y + db.height : db.y,
          };
        }
      }

      // Build orthogonal polyline through waypoints (or clean elbow for direct edges)
      const pShift = pOff * 28;
      if (wps.length > 0) {
        const corridor: Point[] = [startPt];
        const firstWp = wps[0]!;
        if (!isHoriz) {
          const exitedSide = Math.abs(startPt.y - scy) < 1 && Math.abs(startPt.x - scx) > 4;
          if (exitedSide) {
            corridor.push({ x: firstWp.x + pShift, y: startPt.y });
          } else {
            const bendY = startPt.y + sign * 18;
            corridor.push({ x: startPt.x, y: bendY });
            corridor.push({ x: firstWp.x + pShift, y: bendY });
          }
          for (const wp of wps) {
            corridor.push({ x: wp.x + pShift, y: wp.y });
          }
          const lastWp = wps.at(-1)!;
          const endBendY = endPt.y - sign * 18;
          corridor.push({ x: lastWp.x + pShift, y: endBendY });
          corridor.push({ x: endPt.x, y: endBendY });
        } else {
          const exitedSide = Math.abs(startPt.x - scx) < 1 && Math.abs(startPt.y - scy) > 4;
          if (exitedSide) {
            corridor.push({ x: startPt.x, y: firstWp.y + pShift });
          } else {
            const bendX = startPt.x + sign * 18;
            corridor.push({ x: bendX, y: startPt.y });
            corridor.push({ x: bendX, y: firstWp.y + pShift });
          }
          for (const wp of wps) {
            corridor.push({ x: wp.x, y: wp.y + pShift });
          }
          const lastWp = wps.at(-1)!;
          const endBendX = endPt.x - sign * 18;
          corridor.push({ x: endBendX, y: lastWp.y + pShift });
          corridor.push({ x: endBendX, y: endPt.y });
        }
        corridor.push(endPt);
        points = simplifyPolyline(corridor);
      } else {
        // Direct edge (adjacent ranks or cross-subgraph)
        if (!isHoriz) {
          const exitedSide = Math.abs(startPt.y - scy) < 1 && Math.abs(startPt.x - scx) > 4;
          const forwardOk = isRev ? endPt.y < startPt.y - 6 : endPt.y > startPt.y + 6;
          if (exitedSide && forwardOk) {
            points = simplifyPolyline([startPt, { x: endPt.x, y: startPt.y }, endPt]);
          } else if (Math.abs(startPt.x - endPt.x) < 2 && pOff === 0 && forwardOk) {
            points = [startPt, endPt];
          } else if (forwardOk) {
            const midY = (startPt.y + endPt.y) / 2 + pOff * 8;
            if (Math.abs(pOff) > 0 && Math.abs(startPt.x - endPt.x) < 36) {
              // Parallel edges between vertically aligned nodes bow horizontally
              const bowX = (startPt.x + endPt.x) / 2 + pOff * 54;
              const y1 = startPt.y + sign * 16;
              const y2 = endPt.y - sign * 16;
              points = simplifyPolyline([
                startPt,
                { x: startPt.x, y: y1 },
                { x: bowX, y: y1 },
                { x: bowX, y: y2 },
                { x: endPt.x, y: y2 },
                endPt,
              ]);
            } else {
              points = simplifyPolyline([
                startPt,
                { x: startPt.x, y: midY },
                { x: endPt.x, y: midY },
                endPt,
              ]);
            }
          } else {
            // Non-forward direct edge (e.g. same-rank cross-subgraph edge)
            const laneX =
              startPt.x < endPt.x
                ? Math.max(sb.x + sb.width, db.x + db.width) + 28
                : Math.min(sb.x, db.x) - 28;
            const sSide = shapeBoundaryPoint(sb, src.shape, decisionStyle, { x: laneX, y: scy });
            const dSide = shapeBoundaryPoint(db, dst.shape, decisionStyle, { x: laneX, y: dcy });
            points = simplifyPolyline([sSide, { x: laneX, y: sSide.y }, { x: laneX, y: dSide.y }, dSide]);
          }
        } else {
          const exitedSide = Math.abs(startPt.x - scx) < 1 && Math.abs(startPt.y - scy) > 4;
          const forwardOk = isRev ? endPt.x < startPt.x - 6 : endPt.x > startPt.x + 6;
          if (exitedSide && forwardOk) {
            points = simplifyPolyline([startPt, { x: startPt.x, y: endPt.y }, endPt]);
          } else if (Math.abs(startPt.y - endPt.y) < 2 && pOff === 0 && forwardOk) {
            points = [startPt, endPt];
          } else if (forwardOk) {
            const midX = (startPt.x + endPt.x) / 2 + pOff * 8;
            if (Math.abs(pOff) > 0 && Math.abs(startPt.y - endPt.y) < 30) {
              const bowY = (startPt.y + endPt.y) / 2 + pOff * 42;
              const x1 = startPt.x + sign * 16;
              const x2 = endPt.x - sign * 16;
              points = simplifyPolyline([
                startPt,
                { x: x1, y: startPt.y },
                { x: x1, y: bowY },
                { x: x2, y: bowY },
                { x: x2, y: endPt.y },
                endPt,
              ]);
            } else {
              points = simplifyPolyline([
                startPt,
                { x: midX, y: startPt.y },
                { x: midX, y: endPt.y },
                endPt,
              ]);
            }
          } else {
            const laneY = Math.max(sb.y + sb.height, db.y + db.height) + 28;
            const sSide = shapeBoundaryPoint(sb, src.shape, decisionStyle, { x: scx, y: laneY });
            const dSide = shapeBoundaryPoint(db, dst.shape, decisionStyle, { x: dcx, y: laneY });
            points = simplifyPolyline([sSide, { x: sSide.x, y: laneY }, { x: dSide.x, y: laneY }, dSide]);
          }
        }
      }

      // Check if any intermediate segment passes through an unrelated node (e.g. cross-subgraph edges)
      const hitsObstacle = polylineHitsObstacle(points);
      if (hitsObstacle && points.length >= 2) {
        const sPt = points[0]!;
        const ePt = points.at(-1)!;
        if (!isHoriz) {
          // Detour around outer left or right of blocking nodes
          const minY = Math.min(sPt.y, ePt.y);
          const maxY = Math.max(sPt.y, ePt.y);
          let minObsX = Infinity;
          let maxObsX = -Infinity;
          for (const obs of obstacles) {
            if (obs.box.y + obs.box.height >= minY && obs.box.y <= maxY) {
              minObsX = Math.min(minObsX, obs.box.x);
              maxObsX = Math.max(maxObsX, obs.box.x + obs.box.width);
            }
          }
          if (Number.isFinite(minObsX)) {
            const leftDetour = minObsX - 24;
            const rightDetour = maxObsX + 24;
            const avgX = (sPt.x + ePt.x) / 2;
            const detourX = Math.abs(avgX - leftDetour) < Math.abs(avgX - rightDetour) ? leftDetour : rightDetour;
            const y1 = sPt.y + sign * 16;
            const y2 = ePt.y - sign * 16;
            points = simplifyPolyline([
              sPt,
              { x: sPt.x, y: y1 },
              { x: detourX, y: y1 },
              { x: detourX, y: y2 },
              { x: ePt.x, y: y2 },
              ePt,
            ]);
          }
        } else {
          const minX = Math.min(sPt.x, ePt.x);
          const maxX = Math.max(sPt.x, ePt.x);
          let minObsY = Infinity;
          let maxObsY = -Infinity;
          for (const obs of obstacles) {
            if (obs.box.x + obs.box.width >= minX && obs.box.x <= maxX) {
              minObsY = Math.min(minObsY, obs.box.y);
              maxObsY = Math.max(maxObsY, obs.box.y + obs.box.height);
            }
          }
          if (Number.isFinite(minObsY)) {
            const topDetour = minObsY - 24;
            const botDetour = maxObsY + 24;
            const avgY = (sPt.y + ePt.y) / 2;
            const detourY = Math.abs(avgY - topDetour) < Math.abs(avgY - botDetour) ? topDetour : botDetour;
            const x1 = sPt.x + sign * 16;
            const x2 = ePt.x - sign * 16;
            points = simplifyPolyline([
              sPt,
              { x: x1, y: sPt.y },
              { x: x1, y: detourY },
              { x: x2, y: detourY },
              { x: x2, y: ePt.y },
              ePt,
            ]);
          }
        }
      }
    }

    routedEdges.push({
      edge: e,
      points,
      isBackEdge: isBack,
      isSelfLoop,
      parallelOffset: pOff,
      label: null,
      tone: edgeTone,
    });
  }

  // Place edge labels with explicit collision avoidance against all nodes, subgraph titles, and other labels.
  const occupied: RectBox[] = [];
  for (const ln of layoutNodes) {
    occupied.push({ x: ln.x, y: ln.y, width: ln.width, height: ln.height });
  }
  for (const ls of layoutSubgraphs) {
    if (ls.titleLines.length > 0) {
      const tw = Math.max(...ls.titleLines.map((l) => measureTextWidth(l, 11, true))) + 24;
      occupied.push({ x: ls.x + 8, y: ls.y + 4, width: tw, height: ls.titleLines.length * 15 + 10 });
    }
  }

  for (const re of routedEdges) {
    if (!re.edge.label || re.edge.lineStyle === 'invisible' || re.points.length < 2) continue;
    const measured = measureEdgeLabel(re.edge.label);
    const { width: lw, height: lh, lines } = measured;

    const candidates: Point[] = [];
    if (re.isSelfLoop && re.points.length >= 4) {
      const p1 = re.points[1]!;
      const p2 = re.points[2]!;
      const dir = effectiveDir(re.edge);
      if (dir === 'LR' || dir === 'RL') {
        candidates.push({ x: (p1.x + p2.x) / 2, y: p1.y + lh / 2 + 6 });
        candidates.push({ x: (p1.x + p2.x) / 2, y: p1.y });
      } else {
        candidates.push({ x: p1.x + lw / 2 + 8, y: (p1.y + p2.y) / 2 });
        candidates.push({ x: p1.x, y: (p1.y + p2.y) / 2 });
      }
    } else if (re.isBackEdge && re.points.length >= 4) {
      const p1 = re.points[1]!;
      const p2 = re.points[2]!;
      for (const f of [0.5, 0.35, 0.65, 0.25, 0.75]) {
        candidates.push({
          x: p1.x + (p2.x - p1.x) * f,
          y: p1.y + (p2.y - p1.y) * f,
        });
      }
    } else {
      const fracs = [0.5, 0.42, 0.58, 0.33, 0.67, 0.25, 0.75, 0.18, 0.82];
      for (const f of fracs) {
        const sample = pointAtFraction(re.points, f);
        candidates.push(sample.point);
      }
      // Also try perpendicular nudges around midpoint
      const mid = pointAtFraction(re.points, 0.5);
      const nx = -mid.tangent.y;
      const ny = mid.tangent.x;
      for (const dist of [16, -16, 28, -28, 42, -42]) {
        candidates.push({ x: mid.point.x + nx * dist, y: mid.point.y + ny * dist });
      }
    }

    let chosen: Point = candidates[0]!;
    let placed = false;

    for (const c of candidates) {
      const rect: RectBox = { x: c.x - lw / 2, y: c.y - lh / 2, width: lw, height: lh };
      let collides = false;
      for (const occ of occupied) {
        if (rectsOverlap(rect, occ, 6)) {
          collides = true;
          break;
        }
      }
      if (!collides) {
        chosen = c;
        placed = true;
        break;
      }
    }

    if (!placed) {
      // Spiral search outward around the midpoint until clear
      const base = candidates[0]!;
      outer: for (let r = 14; r <= 140; r += 12) {
        const offsets: ReadonlyArray<readonly [number, number]> = [
          [0, -r],
          [0, r],
          [r, 0],
          [-r, 0],
          [r, -r],
          [-r, -r],
          [r, r],
          [-r, r],
        ];
        for (const [dx, dy] of offsets) {
          const rect: RectBox = {
            x: base.x + dx - lw / 2,
            y: base.y + dy - lh / 2,
            width: lw,
            height: lh,
          };
          if (!occupied.some((occ) => rectsOverlap(rect, occ, 5))) {
            chosen = { x: base.x + dx, y: base.y + dy };
            break outer;
          }
        }
      }
    }

    re.label = { x: chosen.x, y: chosen.y, width: lw, height: lh, lines };
    occupied.push({ x: chosen.x - lw / 2, y: chosen.y - lh / 2, width: lw, height: lh });
  }

  // Final global bounding box normalization (includes every node, subgraph, edge point, and edge label!)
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

  for (const ln of layoutNodes) expand(ln.x, ln.y, ln.x + ln.width, ln.y + ln.height);
  for (const ls of layoutSubgraphs) expand(ls.x, ls.y, ls.x + ls.width, ls.y + ls.height);
  for (const re of routedEdges) {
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

  if (!Number.isFinite(minX)) {
    minX = 0;
    minY = 0;
    maxX = 200;
    maxY = 100;
  }

  const shiftX = CANVAS_PAD - minX;
  const shiftY = CANVAS_PAD - minY;

  for (const ln of layoutNodes) {
    ln.x += shiftX;
    ln.y += shiftY;
  }
  for (const ls of layoutSubgraphs) {
    ls.x += shiftX;
    ls.y += shiftY;
  }
  for (const re of routedEdges) {
    for (const pt of re.points) {
      pt.x += shiftX;
      pt.y += shiftY;
    }
    if (re.label) {
      re.label.x += shiftX;
      re.label.y += shiftY;
    }
  }

  const totalWidth = Math.ceil(maxX - minX + CANVAS_PAD * 2);
  const totalHeight = Math.ceil(maxY - minY + CANVAS_PAD * 2);

  return {
    direction: parsed.direction,
    width: totalWidth,
    height: totalHeight,
    nodes: layoutNodes,
    edges: routedEdges,
    subgraphs: layoutSubgraphs,
  };
}
