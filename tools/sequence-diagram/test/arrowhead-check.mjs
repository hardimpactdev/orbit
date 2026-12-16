import assert from 'node:assert/strict';

function lineIntersection(a1, a2, b1, b2) {
  const dax = a2.x - a1.x;
  const day = a2.y - a1.y;
  const dbx = b2.x - b1.x;
  const dby = b2.y - b1.y;
  const denom = dax * dby - day * dbx;
  assert.ok(Math.abs(denom) > 1e-6, 'triangle sides must not be parallel');
  const t = ((b1.x - a1.x) * dby - (b1.y - a1.y) * dbx) / denom;
  return { x: a1.x + t * dax, y: a1.y + t * day };
}

function angleDeg(prev, vertex, next) {
  const ax = prev.x - vertex.x;
  const ay = prev.y - vertex.y;
  const bx = next.x - vertex.x;
  const by = next.y - vertex.y;
  const cos = (ax * bx + ay * by) / (Math.hypot(ax, ay) * Math.hypot(bx, by));
  return (Math.acos(Math.max(-1, Math.min(1, cos))) * 180) / Math.PI;
}

/** Compute the center of a circular SVG arc (rot=0, large=0, sweep=1). */
function arcCenterCW(start, end, r) {
  const mx = (start.x + end.x) / 2;
  const my = (start.y + end.y) / 2;
  const cx = end.x - start.x;
  const cy = end.y - start.y;
  const chord = Math.hypot(cx, cy);
  assert.ok(chord <= 2 * r + 1e-3, `chord ${chord} exceeds diameter ${2 * r}`);
  const h = Math.sqrt(Math.max(0, r * r - (chord / 2) ** 2));
  // In SVG y-down coordinates, sweep=1 (CW) puts the center to the right of start->end: (-cy, cx)/chord.
  return { x: mx + (-cy / chord) * h, y: my + (cx / chord) * h };
}

function sampleArcCW(center, start, end, r, steps = 48) {
  const a0 = Math.atan2(start.y - center.y, start.x - center.x);
  let a1 = Math.atan2(end.y - center.y, end.x - center.x);
  while (a1 <= a0) a1 += Math.PI * 2;
  const pts = [];
  for (let i = 0; i <= steps; i++) {
    const a = a0 + ((a1 - a0) * i) / steps;
    pts.push({ x: center.x + r * Math.cos(a), y: center.y + r * Math.sin(a) });
  }
  return pts;
}

/**
 * Parse a rounded-triangle arrowhead SVG `d` string emitted by buildRoundedArrowheadPath,
 * reconstruct its underlying sharp triangle from the three straight sides, recover its
 * three arc centers, and return a densely sampled outline polygon.
 */
export function parseRoundedArrowhead(d) {
  const tokens = d.match(/[MLAZmlaz]|-?\d+(?:\.\d+)?(?:e[-+]?\d+)?/g) || [];
  let i = 0;
  const num = () => Number(tokens[i++]);
  const cmds = [];
  while (i < tokens.length) {
    const op = tokens[i++];
    if (op === 'M' || op === 'L') {
      cmds.push({ op, x: num(), y: num() });
    } else if (op === 'A') {
      cmds.push({ op, rx: num(), ry: num(), rot: num(), large: num(), sweep: num(), x: num(), y: num() });
    } else if (op === 'Z' || op === 'z') {
      cmds.push({ op: 'Z' });
    } else {
      assert.fail(`Unexpected SVG path token "${op}" in "${d}"`);
    }
  }
  assert.equal(cmds[0]?.op, 'M', `expected M start in "${d}"`);
  assert.equal(cmds.at(-1)?.op, 'Z', `expected Z end in "${d}"`);

  const arcs = [];
  const sides = [];
  const outline = [];
  let cur = { x: cmds[0].x, y: cmds[0].y };
  const start = cur;

  for (let k = 1; k < cmds.length; k++) {
    const c = cmds[k];
    if (c.op === 'A') {
      assert.ok(Math.abs(c.rx - c.ry) < 1e-6, `arc must be circular: rx=${c.rx}, ry=${c.ry}`);
      assert.equal(c.rot, 0);
      assert.equal(c.large, 0);
      assert.equal(c.sweep, 1);
      const next = { x: c.x, y: c.y };
      const center = arcCenterCW(cur, next, c.rx);
      arcs.push({ start: cur, end: next, r: c.rx, center });
      outline.push(...sampleArcCW(center, cur, next, c.rx));
      cur = next;
    } else if (c.op === 'L') {
      const next = { x: c.x, y: c.y };
      sides.push([cur, next]);
      cur = next;
    } else if (c.op === 'Z') {
      if (Math.hypot(start.x - cur.x, start.y - cur.y) > 1e-4) {
        sides.push([cur, start]);
      }
      cur = start;
    }
  }

  assert.equal(arcs.length, 3, `expected 3 arcs, got ${arcs.length} in "${d}"`);
  assert.equal(sides.length, 3, `expected 3 straight sides, got ${sides.length} in "${d}"`);

  // sides[2] -> arc[0] -> sides[0] -> arc[1] -> sides[1] -> arc[2] -> sides[2]
  const vertices = [
    lineIntersection(sides[2][0], sides[2][1], sides[0][0], sides[0][1]),
    lineIntersection(sides[0][0], sides[0][1], sides[1][0], sides[1][1]),
    lineIntersection(sides[1][0], sides[1][1], sides[2][0], sides[2][1]),
  ];
  const sideLengths = [
    Math.hypot(vertices[1].x - vertices[0].x, vertices[1].y - vertices[0].y),
    Math.hypot(vertices[2].x - vertices[1].x, vertices[2].y - vertices[1].y),
    Math.hypot(vertices[0].x - vertices[2].x, vertices[0].y - vertices[2].y),
  ];
  const angles = [
    angleDeg(vertices[2], vertices[0], vertices[1]),
    angleDeg(vertices[0], vertices[1], vertices[2]),
    angleDeg(vertices[1], vertices[2], vertices[0]),
  ];
  return { arcs, sides, vertices, sideLengths, angles, outline };
}

export function pointInConvexPolygon(p, poly, tol = 1e-3) {
  let sign = 0;
  for (let i = 0; i < poly.length; i++) {
    const a = poly[i];
    const b = poly[(i + 1) % poly.length];
    const len = Math.hypot(b.x - a.x, b.y - a.y);
    if (len < 1e-9) continue;
    const cross = ((b.x - a.x) * (p.y - a.y) - (b.y - a.y) * (p.x - a.x)) / len;
    if (cross > tol) {
      if (sign < 0) return false;
      sign = 1;
    } else if (cross < -tol) {
      if (sign > 0) return false;
      sign = -1;
    }
  }
  return true;
}

function pointInPolygon(p, poly) {
  let inside = false;
  for (let i = 0, j = poly.length - 1; i < poly.length; j = i++) {
    const xi = poly[i].x;
    const yi = poly[i].y;
    const xj = poly[j].x;
    const yj = poly[j].y;
    if ((yi > p.y) !== (yj > p.y) && p.x < ((xj - xi) * (p.y - yi)) / (yj - yi) + xi) {
      inside = !inside;
    }
  }
  return inside;
}

function distToPolygonEdges(p, poly) {
  let best = Infinity;
  for (let i = 0; i < poly.length; i++) {
    const a = poly[i];
    const b = poly[(i + 1) % poly.length];
    const dx = b.x - a.x;
    const dy = b.y - a.y;
    const l2 = dx * dx + dy * dy;
    const t = l2 > 1e-12 ? Math.max(0, Math.min(1, ((p.x - a.x) * dx + (p.y - a.y) * dy) / l2)) : 0;
    const d = Math.hypot(p.x - (a.x + t * dx), p.y - (a.y + t * dy));
    if (d < best) best = d;
  }
  return best;
}

/** Independent Euclidean distance from (px, py) to an axis-aligned ellipse via angle sampling + golden-section search. */
function independentEllipseDistance(px, py, rx, ry) {
  const ax = Math.abs(px);
  const ay = Math.abs(py);
  const samples = 180;
  let bestT = 0;
  let bestD2 = Infinity;
  for (let i = 0; i <= samples; i++) {
    const t = (Math.PI / 2) * (i / samples);
    const dx = ax - rx * Math.cos(t);
    const dy = ay - ry * Math.sin(t);
    const d2 = dx * dx + dy * dy;
    if (d2 < bestD2) {
      bestD2 = d2;
      bestT = t;
    }
  }
  const step = (Math.PI / 2) / samples;
  let lo = Math.max(0, bestT - step);
  let hi = Math.min(Math.PI / 2, bestT + step);
  const phi = (Math.sqrt(5) - 1) / 2;
  const dist2 = (t) => {
    const dx = ax - rx * Math.cos(t);
    const dy = ay - ry * Math.sin(t);
    return dx * dx + dy * dy;
  };
  let c = hi - phi * (hi - lo);
  let d = lo + phi * (hi - lo);
  let fc = dist2(c);
  let fd = dist2(d);
  for (let i = 0; i < 40; i++) {
    if (fc < fd) {
      hi = d;
      d = c;
      fd = fc;
      c = hi - phi * (hi - lo);
      fc = dist2(c);
    } else {
      lo = c;
      c = d;
      fc = fd;
      d = lo + phi * (hi - lo);
      fd = dist2(d);
    }
  }
  return Math.sqrt(Math.min(fc, fd));
}

function polygonForShape(box, shape) {
  const { x, y, width: w, height: h } = box;
  const cx = x + w / 2;
  const cy = y + h / 2;
  const sk = Math.min(15, w * 0.16);
  const cut = Math.min(16, h * 0.36);
  const notch = Math.min(14, w * 0.16);
  switch (shape) {
    case 'diamond':
      return [{ x: cx, y }, { x: x + w, y: cy }, { x: cx, y: y + h }, { x, y: cy }];
    case 'tri':
      return [{ x: cx, y }, { x: x + w, y: y + h }, { x, y: y + h }];
    case 'flip-tri':
      return [{ x, y }, { x: x + w, y }, { x: cx, y: y + h }];
    case 'hexagon':
      return [
        { x: x + cut, y },
        { x: x + w - cut, y },
        { x: x + w, y: cy },
        { x: x + w - cut, y: y + h },
        { x: x + cut, y: y + h },
        { x, y: cy },
      ];
    case 'parallelogram':
      return [{ x: x + sk, y }, { x: x + w, y }, { x: x + w - sk, y: y + h }, { x, y: y + h }];
    case 'parallelogram-alt':
      return [{ x, y }, { x: x + w - sk, y }, { x: x + w, y: y + h }, { x: x + sk, y: y + h }];
    case 'trapezoid':
      return [{ x: x + sk, y }, { x: x + w - sk, y }, { x: x + w, y: y + h }, { x, y: y + h }];
    case 'trapezoid-alt':
      return [{ x, y }, { x: x + w, y }, { x: x + w - sk, y: y + h }, { x: x + sk, y: y + h }];
    case 'asymmetric':
      return [{ x, y }, { x: x + w, y }, { x: x + w, y: y + h }, { x, y: y + h }, { x: x + notch, y: cy }];
    default:
      return null;
  }
}

/** Exact half stroke width painted at `rawTip`, matching flowchart.css. */
export function expectedHalfStroke(target, rawTip, nodeStyle = 'elevated') {
  const shapeHalf = nodeStyle === 'flat' ? 0.625 : 0.5;
  if (target.isSg) return target.collapsed ? shapeHalf : 0.5;
  if (target.shape === 'text') return 0;
  const { x, y, width: w, height: h } = target.box;
  const onLeft = Math.abs(rawTip.x - x) <= 0.5 && rawTip.y >= y - 0.5 && rawTip.y <= y + h + 0.5;
  const onRight = Math.abs(rawTip.x - (x + w)) <= 0.5 && rawTip.y >= y - 0.5 && rawTip.y <= y + h + 0.5;
  if (target.shape === 'brace') return onLeft ? 0.75 : 0;
  if (target.shape === 'brace-r') return onRight ? 0.75 : 0;
  if (target.shape === 'braces') return onLeft || onRight ? 0.75 : 0;
  if (target.shape === 'datastore' && onRight && rawTip.y > y + shapeHalf && rawTip.y < y + h - shapeHalf) return 0;
  return shapeHalf;
}

/** Exact Euclidean signed distance to the target's anchored boundary (positive outside, negative inside). */
export function signedDistanceToTarget(p, target, rawTip) {
  const { box, shape, linesCount } = target;
  const cx = box.x + box.width / 2;
  const cy = box.y + box.height / 2;

  if (shape === 'circle' || shape === 'double-circle') {
    const r = box.width / 2;
    if (Math.abs(Math.hypot(rawTip.x - cx, rawTip.y - cy) - r) <= 0.5) {
      return Math.hypot(p.x - cx, p.y - cy) - r;
    }
  } else if (shape === 'f-circ' || shape === 'sm-circ' || shape === 'fr-circ' || shape === 'cross-circ') {
    const r = shape === 'f-circ' || shape === 'sm-circ' ? 13 : 14;
    const symCy = linesCount === 0 ? cy : box.y + 8 + 15;
    if (Math.abs(Math.hypot(rawTip.x - cx, rawTip.y - symCy) - r) <= 0.5) {
      return Math.hypot(p.x - cx, p.y - symCy) - r;
    }
    if (Math.abs(box.width - box.height) < 1) {
      const br = box.width / 2;
      if (Math.abs(Math.hypot(rawTip.x - cx, rawTip.y - cy) - br) <= 0.5) {
        return Math.hypot(p.x - cx, p.y - cy) - br;
      }
    }
  } else if (shape === 'ellipse') {
    const rx = box.width / 2;
    const ry = box.height / 2;
    if (Math.abs(Math.hypot((rawTip.x - cx) / rx, (rawTip.y - cy) / ry) - 1) <= 0.05) {
      const d = independentEllipseDistance(p.x - cx, p.y - cy, rx, ry);
      return Math.hypot((p.x - cx) / rx, (p.y - cy) / ry) < 1 ? -d : d;
    }
  } else if (!target.isSg) {
    const poly = polygonForShape(box, shape);
    if (poly && distToPolygonEdges(rawTip, poly) <= 0.5) {
      const d = distToPolygonEdges(p, poly);
      return pointInPolygon(p, poly) ? -d : d;
    }
  }

  const dx = Math.max(box.x - p.x, 0, p.x - (box.x + box.width));
  const dy = Math.max(box.y - p.y, 0, p.y - (box.y + box.height));
  if (dx > 0 || dy > 0) return Math.hypot(dx, dy);
  return -Math.min(p.x - box.x, box.x + box.width - p.x, p.y - box.y, box.y + box.height - p.y);
}

/** Find matching `</g>` end index (exclusive) for a `<g ...>` opening tag starting at `openStart`. */
function findGroupEnd(svg, openStart) {
  const tagRe = /<\/?g(?:\s[^>]*)?>/g;
  tagRe.lastIndex = openStart;
  let depth = 0;
  let m;
  while ((m = tagRe.exec(svg)) !== null) {
    if (m[0].startsWith('</g')) {
      depth--;
      if (depth === 0) return m.index + m[0].length;
    } else if (!m[0].endsWith('/>')) {
      depth++;
    }
  }
  return -1;
}

/** Assert every head element appears strictly after every node, subgraph/composite frame, and note card. */
export function assertHeadsAfterNodesAndFrames(svg, context) {
  let lastNodeOrFrameEnd = -1;
  const nfRe = /<g class="(?:fc-node|fc-subgraph|st-note)(?:\s|")[^>]*>/g;
  for (const m of svg.matchAll(nfRe)) {
    const end = findGroupEnd(svg, m.index);
    assert.ok(end > m.index, `${context}: unclosed node/frame group at ${m.index}`);
    if (end > lastNodeOrFrameEnd) lastNodeOrFrameEnd = end;
  }

  const headRe = /<(?:g class="fc-head-group"|(?:path|circle) class="fc-head-(?:arrow|circle|cross)")[^>]*>/g;
  for (const m of svg.matchAll(headRe)) {
    assert.ok(
      m.index >= lastNodeOrFrameEnd,
      `${context}: head element at ${m.index} appears before end of node/frame at ${lastNodeOrFrameEnd}`
    );
  }

  let lastEdgeEnd = -1;
  const edgeRe = /<g class="fc-edge-group(?:\s|")[^>]*>/g;
  for (const m of svg.matchAll(edgeRe)) {
    const end = findGroupEnd(svg, m.index);
    assert.ok(end > m.index, `${context}: unclosed edge group at ${m.index}`);
    const body = svg.slice(m.index, end);
    assert.equal(body.includes('fc-head-'), false, `${context}: head element left inside fc-edge-group`);
    if (end > lastEdgeEnd) lastEdgeEnd = end;
  }

  const lblRe = /<g class="fc-elbl-group(?:\s|")[^>]*>/g;
  for (const m of svg.matchAll(lblRe)) {
    assert.ok(
      m.index >= lastEdgeEnd,
      `${context}: edge label pill at ${m.index} appears before edge line end at ${lastEdgeEnd}`
    );
  }
}

export function extractEdgePaths(svg) {
  const paths = new Map();
  const re = /<g class="fc-edge-group(?:\s|")[^>]*data-edge="(\d+)"[^>]*>/g;
  for (const m of svg.matchAll(re)) {
    const end = findGroupEnd(svg, m.index);
    const body = svg.slice(m.index, end);
    const edgeMatch = body.match(/<path class="fc-edge[^"]*" d="([^"]+)"/);
    paths.set(Number(m[1]), edgeMatch ? edgeMatch[1] : null);
  }
  return paths;
}

export function extractEdgeHeads(svg) {
  const byEdge = new Map();
  const re = /<g class="fc-head-group"[^>]*data-edge="(\d+)"[^>]*>/g;
  for (const m of svg.matchAll(re)) {
    const end = findGroupEnd(svg, m.index);
    const body = svg.slice(m.index, end);
    const heads = [];
    const elRe = /<(path|circle)\s+class="fc-head-(arrow|circle|cross)"([^>]*)\/>/g;
    for (const h of body.matchAll(elRe)) {
      const attrs = h[3];
      const attr = (name) => attrs.match(new RegExp(`(?:^|\\s)${name}="([^"]+)"`))?.[1] ?? null;
      heads.push({
        tag: h[1],
        kind: h[2],
        end: attr('data-end'),
        d: attr('d'),
        cx: attr('cx') !== null ? Number(attr('cx')) : null,
        cy: attr('cy') !== null ? Number(attr('cy')) : null,
        r: attr('r') !== null ? Number(attr('r')) : null,
      });
    }
    byEdge.set(Number(m[1]), heads);
  }
  return byEdge;
}

function edgeEndpointsFromD(d) {
  const nums = d.match(/-?\d+(?:\.\d+)?(?:e[-+]?\d+)?/g)?.map(Number) || [];
  assert.ok(nums.length >= 4, `edge path too short: "${d}"`);
  return {
    start: { x: nums[0], y: nums[1] },
    end: { x: nums[nums.length - 2], y: nums[nums.length - 1] },
  };
}

function distinctOrigin(points, tipIdx, step) {
  const tip = points[tipIdx];
  for (let i = tipIdx + step; i >= 0 && i < points.length; i += step) {
    const p = points[i];
    if (Math.hypot(tip.x - p.x, tip.y - p.y) > 1e-4) return p;
  }
  return points[tipIdx + step] ?? tip;
}

/**
 * Verify every rendered edge head (arrow, circle, cross; start and end) on a laid-out
 * flowchart or state diagram:
 * - No legacy `<polygon class="fc-head-arrow">` remains.
 * - Every head element is emitted after every node, subgraph/composite frame, and note card.
 * - Every head's extreme painted point sits on its target's outer stroke edge within 0.1.
 * - Every edge line endpoint terminates inside/at its head.
 */
export function assertRenderedArrowheads(
  svg,
  laid,
  radius,
  context,
  getShape = (ln) => (ln.decisionKind === 'card' ? 'rect' : ln.decisionKind === 'diamond' ? 'diamond' : ln.node.shape),
  nodeStyle = 'elevated'
) {
  assert.equal(svg.includes('<polygon class="fc-head-arrow"'), false, `${context}: legacy polygon arrowhead found`);
  assertHeadsAfterNodesAndFrames(svg, context);

  const edgePaths = extractEdgePaths(svg);
  const edgeHeads = extractEdgeHeads(svg);
  const nodeMap = new Map(laid.nodes.map((n) => [n.node.id, n]));
  const sgMap = new Map(laid.subgraphs.map((s) => [s.subgraph.id, s]));

  for (const re of laid.edges) {
    if (re.edge.lineStyle === 'invisible' || re.points.length < 2) continue;
    const expected = [];
    if (re.edge.startHead !== 'none') {
      expected.push({
        which: 'start',
        kind: re.edge.startHead,
        rawTip: re.points[0],
        from: distinctOrigin(re.points, 0, 1),
        targetId: re.edge.from,
        isSg: re.edge.fromIsSubgraph,
      });
    }
    if (re.edge.endHead !== 'none') {
      const last = re.points.length - 1;
      expected.push({
        which: 'end',
        kind: re.edge.endHead,
        rawTip: re.points[last],
        from: distinctOrigin(re.points, last, -1),
        targetId: re.edge.to,
        isSg: re.edge.toIsSubgraph,
      });
    }

    const edgeD = edgePaths.get(re.edge.index);
    assert.ok(edgeD, `${context}: missing edge path for ${re.edge.from}->${re.edge.to}`);
    const heads = edgeHeads.get(re.edge.index) || [];
    assert.equal(heads.length, expected.length, `${context}: head count mismatch for ${re.edge.from}->${re.edge.to}`);
    if (expected.length === 0) continue;

    const endpoints = edgeEndpointsFromD(edgeD);
    for (let idx = 0; idx < expected.length; idx++) {
      const exp = expected[idx];
      const rendered = heads[idx];
      assert.equal(rendered.kind, exp.kind, `${context}: head kind mismatch for ${re.edge.from}->${re.edge.to} (${exp.which})`);
      assert.equal(rendered.end, exp.which, `${context}: head end mismatch for ${re.edge.from}->${re.edge.to} (${exp.which})`);

      const dx = exp.rawTip.x - exp.from.x;
      const dy = exp.rawTip.y - exp.from.y;
      const len = Math.hypot(dx, dy);
      const ux = dx / len;
      const uy = dy / len;

      const targetObj = exp.isSg ? sgMap.get(exp.targetId) : nodeMap.get(exp.targetId);
      assert.ok(targetObj, `${context}: missing target ${exp.targetId}`);
      const target = {
        box: { x: targetObj.x, y: targetObj.y, width: targetObj.width, height: targetObj.height },
        shape: exp.isSg ? 'rect' : getShape(targetObj),
        isSg: exp.isSg,
        collapsed: exp.isSg ? Boolean(targetObj.collapsed) : false,
        linesCount: exp.isSg ? 0 : targetObj.lines.length,
      };
      const halfStroke = expectedHalfStroke(target, exp.rawTip, nodeStyle);
      const probe = { x: exp.rawTip.x - ux * 0.25, y: exp.rawTip.y - uy * 0.25 };
      const fromOutside = signedDistanceToTarget(probe, target, exp.rawTip) >= -1e-4;
      const expectedSd = fromOutside ? halfStroke : -halfStroke;
      const lineEnd = exp.which === 'start' ? endpoints.start : endpoints.end;
      const label = `${context}: ${re.edge.from}->${re.edge.to} (${exp.which} ${exp.kind} -> ${exp.targetId}:${exp.isSg ? 'sg' : target.shape})`;

      let extreme;
      if (exp.kind === 'arrow') {
        const parsed = parseRoundedArrowhead(rendered.d);
        for (const arc of parsed.arcs) {
          assert.ok(Math.abs(arc.r - radius) < 1e-3, `${label}: arc radius ${arc.r} != ${radius}`);
        }
        const tipArc = parsed.arcs[0];
        extreme = { x: tipArc.center.x + ux * tipArc.r, y: tipArc.center.y + uy * tipArc.r };
        assert.ok(
          pointInConvexPolygon(lineEnd, parsed.vertices, 0.08),
          `${label}: edge end (${lineEnd.x},${lineEnd.y}) outside arrowhead triangle`
        );
        assert.ok(
          pointInConvexPolygon(lineEnd, parsed.outline, 0.12),
          `${label}: edge end (${lineEnd.x},${lineEnd.y}) outside rounded arrowhead`
        );
      } else if (exp.kind === 'circle') {
        assert.equal(rendered.r, 4, `${label}: circle head radius ${rendered.r} != 4`);
        const outerR = rendered.r + 1.6 / 2;
        extreme = { x: rendered.cx + ux * outerR, y: rendered.cy + uy * outerR };
        const lineDist = Math.hypot(lineEnd.x - rendered.cx, lineEnd.y - rendered.cy);
        assert.ok(lineDist <= rendered.r + 0.1, `${label}: edge end ${lineDist.toFixed(3)} from circle center > r=4`);
      } else {
        const nums = rendered.d.match(/-?\d+(?:\.\d+)?/g)?.map(Number) || [];
        assert.equal(nums.length, 8, `${label}: expected 4 endpoints in cross path "${rendered.d}"`);
        const pts = [
          { x: nums[0], y: nums[1] },
          { x: nums[2], y: nums[3] },
          { x: nums[4], y: nums[5] },
          { x: nums[6], y: nums[7] },
        ];
        const cx = (pts[0].x + pts[1].x + pts[2].x + pts[3].x) / 4;
        const cy = (pts[0].y + pts[1].y + pts[2].y + pts[3].y) / 4;
        const maxRelProj = Math.max(...pts.map((p) => (p.x - cx) * ux + (p.y - cy) * uy)) + 1.8 / 2;
        extreme = { x: cx + ux * maxRelProj, y: cy + uy * maxRelProj };
        const lineDist = Math.hypot(lineEnd.x - cx, lineEnd.y - cy);
        assert.ok(lineDist <= 0.2, `${label}: edge end ${lineDist.toFixed(3)} from cross center (${cx},${cy})`);
      }

      const perpErr = Math.abs((extreme.x - exp.rawTip.x) * -uy + (extreme.y - exp.rawTip.y) * ux);
      assert.ok(perpErr <= 0.02, `${label}: extreme off arrow ray by ${perpErr.toFixed(4)}`);

      const sd = signedDistanceToTarget(extreme, target, exp.rawTip);
      assert.ok(
        Math.abs(sd - expectedSd) <= 0.1,
        `${label}: extreme (${extreme.x.toFixed(3)},${extreme.y.toFixed(3)}) sd=${sd.toFixed(4)} != expected ${expectedSd.toFixed(4)}`
      );
    }
  }
}
