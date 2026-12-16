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

function segmentsCrossStrict(a, b, c, d) {
  const orient = (p, q, r) => (q.x - p.x) * (r.y - p.y) - (q.y - p.y) * (r.x - p.x);
  const o1 = orient(a, b, c);
  const o2 = orient(a, b, d);
  const o3 = orient(c, d, a);
  const o4 = orient(c, d, b);
  return ((o1 > 1e-6 && o2 < -1e-6) || (o1 < -1e-6 && o2 > 1e-6)) && ((o3 > 1e-6 && o4 < -1e-6) || (o3 < -1e-6 && o4 > 1e-6));
}

function signedDistanceToShape(p, box, shape) {
  const cx = box.x + box.width / 2;
  const cy = box.y + box.height / 2;
  if (shape === 'fr-circ' || shape === 'f-circ' || shape === 'sm-circ' || shape === 'cross-circ' || shape === 'circle' || shape === 'double-circle') {
    const r = shape === 'f-circ' || shape === 'sm-circ' ? 13 : shape === 'fr-circ' || shape === 'cross-circ' ? 14 : Math.min(box.width, box.height) / 2;
    return Math.hypot(p.x - cx, p.y - cy) - r;
  }
  if (shape === 'diamond') {
    const hw = box.width / 2;
    const hh = box.height / 2;
    const norm = Math.hypot(1 / hw, 1 / hh);
    return (Math.abs(p.x - cx) / hw + Math.abs(p.y - cy) / hh - 1) / norm;
  }
  // Signed distance to axis-aligned rectangle (negative inside, 0 on border, positive outside).
  const dx = Math.max(box.x - p.x, 0, p.x - (box.x + box.width));
  const dy = Math.max(box.y - p.y, 0, p.y - (box.y + box.height));
  if (dx > 0 || dy > 0) return Math.hypot(dx, dy);
  return -Math.min(p.x - box.x, box.x + box.width - p.x, p.y - box.y, box.y + box.height - p.y);
}

function outlineIntersectsRectInterior(outline, box, eps = 0.05) {
  const minX = box.x + eps;
  const maxX = box.x + box.width - eps;
  const minY = box.y + eps;
  const maxY = box.y + box.height - eps;
  if (minX >= maxX || minY >= maxY) return false;
  for (const p of outline) {
    if (p.x > minX && p.x < maxX && p.y > minY && p.y < maxY) return true;
  }
  const corners = [
    { x: minX, y: minY },
    { x: maxX, y: minY },
    { x: maxX, y: maxY },
    { x: minX, y: maxY },
  ];
  for (const c of corners) {
    if (pointInConvexPolygon(c, outline, -eps)) return true;
  }
  for (let i = 0; i < outline.length; i++) {
    const a = outline[i];
    const b = outline[(i + 1) % outline.length];
    for (let j = 0; j < 4; j++) {
      if (segmentsCrossStrict(a, b, corners[j], corners[(j + 1) % 4])) return true;
    }
  }
  return false;
}

export function extractEdgeGroups(svg) {
  const groups = new Map();
  const re = /<g class="fc-edge-group[^"]*"[^>]*data-edge="(\d+)"[^>]*>([\s\S]*?)<\/g>/g;
  for (const m of svg.matchAll(re)) {
    const index = Number(m[1]);
    const body = m[2];
    const edgeMatch = body.match(/<path class="fc-edge[^"]*" d="([^"]+)"/);
    const heads = [...body.matchAll(/<path class="fc-head-arrow" d="([^"]+)"/g)].map((h) => h[1]);
    groups.set(index, { edgeD: edgeMatch ? edgeMatch[1] : null, heads, body });
  }
  return groups;
}

function edgeEndpointsFromD(d) {
  const nums = d.match(/-?\d+(?:\.\d+)?(?:e[-+]?\d+)?/g)?.map(Number) || [];
  assert.ok(nums.length >= 4, `edge path too short: "${d}"`);
  return {
    start: { x: nums[0], y: nums[1] },
    end: { x: nums[nums.length - 2], y: nums[nums.length - 1] },
  };
}

/**
 * Verify every rendered filled arrowhead on a laid-out flowchart or state diagram:
 * - No legacy `<polygon class="fc-head-arrow">` remains.
 * - Each arrowhead's extreme point sits on its target border within 0.5.
 * - Each edge line endpoint lies inside its arrowhead's rounded outline (and triangle).
 * - No arrowhead intersects any non-target node, nor penetrates its target node interior.
 */
export function assertRenderedArrowheads(
  svg,
  laid,
  radius,
  context,
  getShape = (ln) => (ln.decisionKind === 'card' ? 'rect' : ln.decisionKind === 'diamond' ? 'diamond' : ln.node.shape)
) {
  assert.equal(svg.includes('<polygon class="fc-head-arrow"'), false, `${context}: legacy polygon arrowhead found`);
  const groups = extractEdgeGroups(svg);
  const nodeMap = new Map(laid.nodes.map((n) => [n.node.id, n]));
  const sgMap = new Map(laid.subgraphs.map((s) => [s.subgraph.id, s]));

  for (const re of laid.edges) {
    if (re.edge.lineStyle === 'invisible' || re.points.length < 2) continue;
    const expectedHeads = [];
    if (re.edge.startHead === 'arrow') {
      expectedHeads.push({ which: 'start', tip: re.points[0], from: re.points[1], targetId: re.edge.from, isSg: re.edge.fromIsSubgraph });
    }
    if (re.edge.endHead === 'arrow') {
      expectedHeads.push({ which: 'end', tip: re.points.at(-1), from: re.points.at(-2), targetId: re.edge.to, isSg: re.edge.toIsSubgraph });
    }
    if (expectedHeads.length === 0) continue;

    const grp = groups.get(re.edge.index);
    assert.ok(grp && grp.edgeD, `${context}: missing edge group for ${re.edge.from}->${re.edge.to}`);
    assert.equal(grp.heads.length, expectedHeads.length, `${context}: head count mismatch for ${re.edge.from}->${re.edge.to}`);
    const endpoints = edgeEndpointsFromD(grp.edgeD);

    expectedHeads.forEach((exp, idx) => {
      const parsed = parseRoundedArrowhead(grp.heads[idx]);
      for (const arc of parsed.arcs) {
        assert.ok(Math.abs(arc.r - radius) < 1e-3, `${context}: arc radius ${arc.r} != ${radius}`);
      }
      const dx = exp.tip.x - exp.from.x;
      const dy = exp.tip.y - exp.from.y;
      const len = Math.hypot(dx, dy);
      const ux = dx / len;
      const uy = dy / len;

      let extreme = parsed.outline[0];
      let maxProj = -Infinity;
      for (const p of parsed.outline) {
        const proj = p.x * ux + p.y * uy;
        if (proj > maxProj) {
          maxProj = proj;
          extreme = p;
        }
      }

      const targetBox = exp.isSg ? sgMap.get(exp.targetId) : nodeMap.get(exp.targetId);
      assert.ok(targetBox, `${context}: missing target ${exp.targetId}`);
      const targetShape = exp.isSg ? 'rect' : getShape(targetBox);
      const borderDist = Math.abs(signedDistanceToShape(extreme, targetBox, targetShape));
      assert.ok(
        borderDist <= 0.5,
        `${context}: ${re.edge.from}->${re.edge.to} (${exp.which}) tip (${extreme.x.toFixed(2)},${extreme.y.toFixed(2)}) is ${borderDist.toFixed(3)} from ${exp.targetId} (${targetShape}) border`
      );

      // Edge line end must sit inside the arrowhead's triangle and rounded outline.
      const lineEnd = exp.which === 'start' ? endpoints.start : endpoints.end;
      assert.ok(
        pointInConvexPolygon(lineEnd, parsed.vertices, 1e-3),
        `${context}: ${re.edge.from}->${re.edge.to} (${exp.which}) edge end (${lineEnd.x},${lineEnd.y}) outside arrowhead triangle`
      );
      assert.ok(
        pointInConvexPolygon(lineEnd, parsed.outline, 0.05),
        `${context}: ${re.edge.from}->${re.edge.to} (${exp.which}) edge end (${lineEnd.x},${lineEnd.y}) outside rounded arrowhead`
      );

      // Must not penetrate a flat target border; oblique entry onto a circle/diamond border stays within the 0.5px stroke.
      if (!exp.isSg) {
        const isCurvedOrTilted =
          targetShape === 'fr-circ' ||
          targetShape === 'f-circ' ||
          targetShape === 'sm-circ' ||
          targetShape === 'cross-circ' ||
          targetShape === 'circle' ||
          targetShape === 'double-circle' ||
          targetShape === 'diamond';
        const tol = isCurvedOrTilted ? 0.5 : 0.01;
        for (const p of parsed.outline) {
          const sd = signedDistanceToShape(p, targetBox, targetShape);
          assert.ok(
            sd >= -tol,
            `${context}: ${re.edge.from}->${re.edge.to} (${exp.which}) penetrates target ${exp.targetId} by ${(-sd).toFixed(3)}`
          );
        }
      }

      // Must not intersect any other node's interior.
      for (const n of laid.nodes) {
        if (!exp.isSg && n.node.id === exp.targetId) continue;
        assert.equal(
          outlineIntersectsRectInterior(parsed.outline, n, 0.05),
          false,
          `${context}: ${re.edge.from}->${re.edge.to} (${exp.which}) arrowhead intersects node ${n.node.id}`
        );
      }
    });
  }
}
