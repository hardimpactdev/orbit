import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { DEFAULT_FLOWCHART_LIMITS, parseFlowchart } from '../src/flowchart-parser.ts';
import { layoutFlowchart } from '../src/flowchart-layout.ts';
import { renderFlowchartSvg } from '../src/flowchart-renderer.ts';
import { createLayoutBudget } from '../src/flowchart-routing.ts';

const FIXTURE_DIR = new URL('./fixtures/flowchart/', import.meta.url);
const ALL_DIRS = ['TD', 'TB', 'BT', 'LR', 'RL'];

function makeSeededRng(seed) {
  let s = seed >>> 0;
  return () => {
    s = (Math.imul(s, 1103515245) + 12345) & 0x7fffffff;
    return s / 0x7fffffff;
  };
}

function rewriteDirection(src, dir) {
  return src.replace(/^(\s*(?:flowchart|graph))\s+(?:TD|TB|BT|LR|RL)\b/m, `$1 ${dir}`);
}

// Second-round review generator (20 charts, seeds 1..20 * 7919).
function generateRound2Charts() {
  const verbs = ['Validate', 'Fetch', 'Store', 'Notify', 'Retry', 'Parse', 'Check', 'Approve', 'Reject', 'Queue', 'Send', 'Log'];
  const objs = ['request', 'token', 'order', 'payment', 'user record', 'invoice', 'cache', 'job', 'report', 'webhook'];
  const out = [];
  for (let i = 1; i <= 20; i++) {
    const seed = i * 7919;
    const r = makeSeededRng(seed);
    const n = 10 + Math.floor(r() * 31);
    const dir = ['TD', 'LR', 'TD', 'LR', 'BT', 'RL'][seed % 6];
    const lines = [`flowchart ${dir}`];
    for (let k = 0; k < n; k++) {
      const lab = `${verbs[Math.floor(r() * verbs.length)]} ${objs[Math.floor(r() * objs.length)]}`;
      const dec = r() < 0.2;
      lines.push(dec ? `  n${k}{"${lab}?"}` : r() < 0.1 ? `  n${k}([${lab}])` : `  n${k}["${lab}"]`);
    }
    for (let k = 1; k < n; k++) {
      const p = Math.max(0, k - 1 - Math.floor(r() * 3));
      const lab = r() < 0.3 ? (r() < 0.5 ? '|yes|' : '|no|') : '';
      lines.push(`  n${p} -->${lab} n${k}`);
    }
    const extra = Math.floor(n * 0.3);
    for (let k = 0; k < extra; k++) {
      const a = Math.floor(r() * n);
      const b = Math.floor(r() * n);
      if (a === b) continue;
      lines.push(`  n${a} -->${r() < 0.3 ? '|retry|' : ''} n${b}`);
    }
    if (r() < 0.5) {
      const s = Math.floor(r() * (n - 5));
      lines.push('  subgraph G1["Stage one"]');
      for (let k = s; k < s + 4; k++) lines.push(`    n${k}`);
      lines.push('  end');
    }
    out.push({ name: `rc${i}`, src: lines.join('\n') });
  }
  return out;
}

const VERBS = [
  'Validate', 'Fetch', 'Store', 'Notify', 'Retry', 'Parse', 'Check', 'Approve',
  'Reject', 'Queue', 'Send', 'Log', 'Enrich', 'Score', 'Route', 'Archive',
  'Reconcile', 'Render', 'Index', 'Bill', 'Verify', 'Dispatch', 'Transform', 'Sync',
];
const OBJS = [
  'request', 'token', 'order', 'payment', 'user record', 'invoice', 'cache entry',
  'job', 'report', 'webhook', 'session', 'shipment', 'refund', 'audit event',
  'search index', 'feature flag', 'ledger', 'manifest',
];
const SG_NAMES = [
  'Edge', 'Gateway', 'Auth', 'Orders', 'Payments', 'Inventory', 'Shipping',
  'Notifications', 'Analytics', 'Data platform', 'Ops', 'Billing', 'Search', 'Admin',
];
const EDGE_LABELS = [
  'yes', 'no', 'on success', 'on failure', 'retry', 'async', 'HTTP 200',
  'timeout', 'publishes', 'reads', 'writes', 'emits event', 'calls', 'fallback',
];
const LONG_TAIL = ' — includes validation, normalization and downstream audit logging';

// Deterministic generator of 75 realistic charts (60 TD/LR + 15 TB/BT/RL):
// 20..200 nodes, 0..14 subgraphs (including nested, opposite-direction, collapsed,
// and subgraph-endpoint edges), mixed shapes, labelled edges, back edges, self-loops.
export function generateRealisticCharts() {
  const charts = [];
  for (let i = 0; i < 75; i++) {
    const r = makeSeededRng(294001 + i * 104729);
    const pick = (arr) => arr[Math.floor(r() * arr.length)];
    const dir = i < 60 ? (i % 2 === 0 ? 'TD' : 'LR') : ['TB', 'BT', 'RL'][i % 3];
    const n = 20 + Math.floor(((i * 37) % 75) * (180 / 74));
    const sgCount = i % 10 === 0 ? 0 : 1 + ((i * 5) % 14);
    const nested = sgCount >= 2 && i % 3 === 1;
    const sgDir = sgCount >= 2 && i % 4 === 2;
    const useLong = i % 5 === 3;
    const useMd = i % 4 === 1;
    const useSgEdges = sgCount >= 3 && i % 6 === 4;
    const useCollapsed = sgCount >= 3 && i % 9 === 5;
    const useSelfLoops = i % 2 === 1;
    const dense = i % 5 === 0;

    const lines = [`flowchart ${dir}`];
    const groups = [];
    const sgIds = [];
    let id = 0;

    const declNode = (nid) => {
      let lab = `${pick(VERBS)} ${pick(OBJS)}`;
      if (useLong && r() < 0.14) lab += LONG_TAIL;
      const u = r();
      if (useMd && u < 0.14) return `n${nid}["\`**${pick(VERBS)}** _${pick(OBJS)}_\`"]`;
      if (u < 0.16) return `n${nid}{"${lab}?"}`;
      if (u < 0.24) return `n${nid}[(${pick(OBJS)} DB)]`;
      if (u < 0.32) return `n${nid}(["${lab}"])`;
      if (u < 0.38) return `n${nid}("${lab}")`;
      if (u < 0.43) return `n${nid}{{"${lab}"}}`;
      if (u < 0.46) return `n${nid}(("${pick(VERBS)}"))`;
      if (u < 0.50) return `n${nid}[["${lab}"]]`;
      return `n${nid}["${lab}"]`;
    };

    if (sgCount === 0) {
      const ids = [];
      for (let k = 0; k < n; k++, id++) {
        lines.push('  ' + declNode(id));
        ids.push(id);
      }
      groups.push(ids);
    } else {
      const loose = i % 3 === 0 ? Math.min(4, Math.floor(n / 6)) : 0;
      const looseIds = [];
      for (let k = 0; k < loose && id < n; k++, id++) {
        lines.push('  ' + declNode(id));
        looseIds.push(id);
      }
      if (looseIds.length) groups.push(looseIds);

      const per = Math.ceil((n - id) / sgCount);
      for (let g = 0; g < sgCount && id < n; g++) {
        const sgId = `sg${g}`;
        sgIds.push(sgId);
        const name = SG_NAMES[g % SG_NAMES.length] + (g >= SG_NAMES.length ? ` ${g}` : '');
        const isCollapsed = useCollapsed && g === sgCount - 1;
        const isNested = nested && !isCollapsed && g % 3 === 2 && per >= 4;
        lines.push(`  subgraph ${sgId}["${name}"]`);
        if (sgDir && g % 2 === 1) lines.push(`    direction ${dir === 'LR' || dir === 'RL' ? 'TB' : 'LR'}`);
        const ids = [];
        let openedInner = false;
        for (let k = 0; k < per && id < n; k++, id++) {
          lines.push((openedInner ? '      ' : '    ') + declNode(id));
          ids.push(id);
          if (isNested && !openedInner && k === Math.floor(per / 2) && k < per - 1 && id + 1 < n) {
            lines.push(`    subgraph ${sgId}x["${name} inner"]`);
            openedInner = true;
          }
        }
        if (openedInner) lines.push('    end');
        lines.push('  end');
        if (isCollapsed) lines.push(`  ${sgId}@{ view: collapsed }`);
        groups.push(ids);
      }
    }

    let edgeCount = 0;
    const addEdge = (a, b, forceLabel = '') => {
      if (edgeCount >= 360) return;
      edgeCount++;
      let lab = forceLabel ? `|"${forceLabel}"|` : '';
      if (!lab && r() < 0.34) {
        const txt = pick(EDGE_LABELS);
        lab = useLong && r() < 0.08 ? `|"${txt} after upstream ack"|` : `|${txt}|`;
      }
      const arrow = r() < 0.12 ? '-.->' : r() < 0.18 ? '==>' : '-->';
      lines.push(`  ${a} ${arrow}${lab} ${b}`);
    };

    for (const ids of groups) {
      for (let k = 1; k < ids.length; k++) {
        addEdge(`n${ids[Math.max(0, k - 1 - Math.floor(r() * 3))]}`, `n${ids[k]}`);
      }
    }
    for (let g = 1; g < groups.length; g++) {
      addEdge(`n${pick(groups[Math.floor(r() * g)])}`, `n${pick(groups[g])}`);
      if (r() < 0.5) addEdge(`n${pick(groups[g - 1])}`, `n${pick(groups[g])}`);
    }
    if (useSgEdges && sgIds.length >= 2) {
      for (let k = 0; k < Math.min(4, sgIds.length - 1); k++) {
        const a = sgIds[k];
        const b = sgIds[(k + 2) % sgIds.length];
        if (a !== b) addEdge(a, b, 'group');
      }
    }
    const backCount = Math.max(2, Math.floor(id * 0.06));
    for (let k = 0; k < backCount; k++) {
      const hi = 1 + Math.floor(r() * (id - 1));
      const lo = Math.floor(r() * hi);
      addEdge(`n${hi}`, `n${lo}`, k === 0 ? 'retry' : '');
    }
    const extra = Math.floor(id * (dense ? 0.5 : 0.22));
    for (let k = 0; k < extra; k++) {
      const a = Math.floor(r() * id);
      const b = Math.floor(r() * id);
      if (a !== b) addEdge(`n${a}`, `n${b}`);
    }
    if (useSelfLoops) {
      const loops = 1 + (i % 3);
      for (let k = 0; k < loops; k++) {
        const a = Math.floor(r() * id);
        addEdge(`n${a}`, `n${a}`, k === 0 ? 'poll' : '');
      }
    }
    charts.push({ name: `gen${i}_${dir}_${id}n_${sgIds.length}sg`, src: lines.join('\n') + '\n' });
  }
  return charts;
}

function segEnters(ax, ay, bx, by, x0, x1, y0, y1) {
  if (Math.max(ax, bx) <= x0 || Math.min(ax, bx) >= x1 || Math.max(ay, by) <= y0 || Math.min(ay, by) >= y1) return false;
  const dx = bx - ax;
  const dy = by - ay;
  let t0 = 0;
  let t1 = 1;
  for (const [p, q] of [[-dx, ax - x0], [dx, x1 - ax], [-dy, ay - y0], [dy, y1 - ay]]) {
    if (Math.abs(p) < 1e-12) {
      if (q <= 0) return false;
    } else {
      const t = q / p;
      if (p < 0) {
        if (t > t1) return false;
        if (t > t0) t0 = t;
      } else {
        if (t < t0) return false;
        if (t < t1) t1 = t;
      }
    }
  }
  return t0 < t1;
}

function quadEnters(x0, y0, x1, y1, x2, y2, rx0, rx1, ry0, ry1, depth = 16) {
  if (Math.max(x0, x1, x2) <= rx0 || Math.min(x0, x1, x2) >= rx1 || Math.max(y0, y1, y2) <= ry0 || Math.min(y0, y1, y2) >= ry1) {
    return false;
  }
  if (depth <= 0 || (Math.abs(2 * x1 - x0 - x2) <= 0.2 && Math.abs(2 * y1 - y0 - y2) <= 0.2)) {
    return segEnters(x0, y0, x2, y2, rx0, rx1, ry0, ry1);
  }
  const a = (x0 + x1) / 2;
  const b = (y0 + y1) / 2;
  const c = (x1 + x2) / 2;
  const e = (y1 + y2) / 2;
  const mx = (a + c) / 2;
  const my = (b + e) / 2;
  if (mx > rx0 && mx < rx1 && my > ry0 && my < ry1) return true;
  return quadEnters(x0, y0, a, b, mx, my, rx0, rx1, ry0, ry1, depth - 1) || quadEnters(mx, my, c, e, x2, y2, rx0, rx1, ry0, ry1, depth - 1);
}

function cubicEnters(x0, y0, x1, y1, x2, y2, x3, y3, rx0, rx1, ry0, ry1, depth = 16) {
  if (
    Math.max(x0, x1, x2, x3) <= rx0 ||
    Math.min(x0, x1, x2, x3) >= rx1 ||
    Math.max(y0, y1, y2, y3) <= ry0 ||
    Math.min(y0, y1, y2, y3) >= ry1
  ) {
    return false;
  }
  if (
    depth <= 0 ||
    (Math.max(Math.abs(3 * x1 - 2 * x0 - x3), Math.abs(3 * x2 - x0 - 2 * x3)) <= 0.2 &&
      Math.max(Math.abs(3 * y1 - 2 * y0 - y3), Math.abs(3 * y2 - y0 - 2 * y3)) <= 0.2)
  ) {
    return segEnters(x0, y0, x3, y3, rx0, rx1, ry0, ry1);
  }
  const x01 = (x0 + x1) / 2;
  const y01 = (y0 + y1) / 2;
  const x12 = (x1 + x2) / 2;
  const y12 = (y1 + y2) / 2;
  const x23 = (x2 + x3) / 2;
  const y23 = (y2 + y3) / 2;
  const x012 = (x01 + x12) / 2;
  const y012 = (y01 + y12) / 2;
  const x123 = (x12 + x23) / 2;
  const y123 = (y12 + y23) / 2;
  const mx = (x012 + x123) / 2;
  const my = (y012 + y123) / 2;
  if (mx > rx0 && mx < rx1 && my > ry0 && my < ry1) return true;
  return (
    cubicEnters(x0, y0, x01, y01, x012, y012, mx, my, rx0, rx1, ry0, ry1, depth - 1) ||
    cubicEnters(mx, my, x123, y123, x23, y23, x3, y3, rx0, rx1, ry0, ry1, depth - 1)
  );
}

function parseSvgPath(d) {
  const toks = d.match(/[MLQC]|-?\d+(?:\.\d+)?/g) ?? [];
  const segs = [];
  let i = 0;
  let cx = 0;
  let cy = 0;
  let minX = Infinity;
  let maxX = -Infinity;
  let minY = Infinity;
  let maxY = -Infinity;
  const upd = (x, y) => {
    if (x < minX) minX = x;
    if (x > maxX) maxX = x;
    if (y < minY) minY = y;
    if (y > maxY) maxY = y;
  };
  while (i < toks.length) {
    const cmd = toks[i++];
    if (cmd === 'M') {
      cx = +toks[i++];
      cy = +toks[i++];
      upd(cx, cy);
    } else if (cmd === 'L') {
      const nx = +toks[i++];
      const ny = +toks[i++];
      upd(nx, ny);
      segs.push(['L', cx, cy, nx, ny]);
      cx = nx;
      cy = ny;
    } else if (cmd === 'Q') {
      const x1 = +toks[i++];
      const y1 = +toks[i++];
      const x2 = +toks[i++];
      const y2 = +toks[i++];
      upd(x1, y1);
      upd(x2, y2);
      segs.push(['Q', cx, cy, x1, y1, x2, y2]);
      cx = x2;
      cy = y2;
    } else if (cmd === 'C') {
      const x1 = +toks[i++];
      const y1 = +toks[i++];
      const x2 = +toks[i++];
      const y2 = +toks[i++];
      const x3 = +toks[i++];
      const y3 = +toks[i++];
      upd(x1, y1);
      upd(x2, y2);
      upd(x3, y3);
      segs.push(['C', cx, cy, x1, y1, x2, y2, x3, y3]);
      cx = x3;
      cy = y3;
    }
  }
  return { segs, minX, maxX, minY, maxY };
}

function parsedPathHitsRect(p, r) {
  const rx0 = r.x + 1;
  const rx1 = r.x + r.width - 1;
  const ry0 = r.y + 1;
  const ry1 = r.y + r.height - 1;
  if (rx0 >= rx1 || ry0 >= ry1) return false;
  if (p.maxX <= rx0 || p.minX >= rx1 || p.maxY <= ry0 || p.minY >= ry1) return false;
  for (const s of p.segs) {
    if (s[0] === 'L' && segEnters(s[1], s[2], s[3], s[4], rx0, rx1, ry0, ry1)) return true;
    if (s[0] === 'Q' && quadEnters(s[1], s[2], s[3], s[4], s[5], s[6], rx0, rx1, ry0, ry1)) return true;
    if (s[0] === 'C' && cubicEnters(s[1], s[2], s[3], s[4], s[5], s[6], s[7], s[8], rx0, rx1, ry0, ry1)) return true;
  }
  return false;
}

const overlaps = (a, b, pad = 0) =>
  a.x < b.x + b.width - pad && b.x < a.x + a.width - pad && a.y < b.y + b.height - pad && b.y < a.y + a.height - pad;

function assertGeometryClean(name, src, opts = {}) {
  const parsed = parseFlowchart(src);
  const laid = layoutFlowchart(parsed, opts);
  const rendered = renderFlowchartSvg(src, opts);
  const tag = `${name} (${opts.edgeStyle ?? 'orthogonal'}/${opts.decisionStyle ?? 'card'})`;

  const solid = [
    ...laid.nodes.map((nd) => ({ id: nd.node.id, isSg: false, box: nd })),
    ...laid.subgraphs.filter((sg) => sg.collapsed).map((sg) => ({ id: sg.subgraph.id, isSg: true, box: sg })),
  ];

  // No node / collapsed-subgraph overlaps
  for (let i = 0; i < solid.length; i++) {
    for (let j = i + 1; j < solid.length; j++) {
      assert.ok(
        !overlaps(solid[i].box, solid[j].box, 0.5),
        `${tag}: box overlap between ${solid[i].id} and ${solid[j].id}`
      );
    }
  }

  // Text fits inside shapes
  for (const nd of laid.nodes) {
    const tb = nd.textBox;
    if (!tb) continue;
    assert.ok(
      tb.x >= nd.x - 0.5 &&
        tb.y >= nd.y - 0.5 &&
        tb.x + tb.width <= nd.x + nd.width + 0.5 &&
        tb.y + tb.height <= nd.y + nd.height + 0.5,
      `${tag}: text outside shape for ${nd.node.id}`
    );
  }

  // No label on a node or on another label
  const labels = laid.edges
    .filter((e) => e.label)
    .map((e) => ({
      edge: e.edge.index,
      x: e.label.x - e.label.width / 2,
      y: e.label.y - e.label.height / 2,
      width: e.label.width,
      height: e.label.height,
    }));
  for (const lb of labels) {
    for (const s of solid) {
      assert.ok(!overlaps(lb, s.box, 1), `${tag}: label on edge ${lb.edge} overlaps ${s.id}`);
    }
  }
  for (let i = 0; i < labels.length; i++) {
    for (let j = i + 1; j < labels.length; j++) {
      assert.ok(!overlaps(labels[i], labels[j], 1), `${tag}: labels on edges ${labels[i].edge} and ${labels[j].edge} overlap`);
    }
  }

  // No edge polyline segment or rendered SVG curve > 1 px inside an unrelated node/collapsed subgraph
  const edgePaths = new Map();
  for (const m of rendered.svg.matchAll(/<g class="fc-edge-group" data-edge="(\d+)"[^>]*><path [^>]*d="([^"]+)"/g)) {
    edgePaths.set(+m[1], parseSvgPath(m[2]));
  }
  for (const e of laid.edges) {
    const svgPath = edgePaths.get(e.edge.index);
    for (const s of solid) {
      if ((s.id === e.edge.from && s.isSg === e.edge.fromIsSubgraph) || (s.id === e.edge.to && s.isSg === e.edge.toIsSubgraph)) {
        continue;
      }
      const x0 = s.box.x + 1;
      const x1 = s.box.x + s.box.width - 1;
      const y0 = s.box.y + 1;
      const y1 = s.box.y + s.box.height - 1;
      if (x0 >= x1 || y0 >= y1) continue;
      for (let k = 0; k < e.points.length - 1; k++) {
        assert.ok(
          !segEnters(e.points[k].x, e.points[k].y, e.points[k + 1].x, e.points[k + 1].y, x0, x1, y0, y1),
          `${tag}: edge ${e.edge.index} (${e.edge.from} -> ${e.edge.to}) polyline crosses ${s.id}`
        );
      }
      if (svgPath) {
        assert.ok(
          !parsedPathHitsRect(svgPath, s.box),
          `${tag}: edge ${e.edge.index} (${e.edge.from} -> ${e.edge.to}) SVG path crosses ${s.id}`
        );
      }
    }
  }
}

test('reviewer realistic fixture charts (15) have zero edge-through-node and layout violations', () => {
  for (let i = 1; i <= 15; i++) {
    const src = readFileSync(new URL(`real${i}.mmd`, FIXTURE_DIR), 'utf8');
    assertGeometryClean(`real${i}`, src, { edgeStyle: 'orthogonal' });
    assertGeometryClean(`real${i}`, src, { edgeStyle: 'curved' });
    assertGeometryClean(`real${i}`, src, { edgeStyle: 'orthogonal', decisionStyle: 'diamond' });
  }
  // Exercise all five directions on the densest mixed-direction fixtures
  for (const i of [4, 8, 14]) {
    const src = readFileSync(new URL(`real${i}.mmd`, FIXTURE_DIR), 'utf8');
    for (const dir of ALL_DIRS) {
      const flipped = rewriteDirection(src, dir);
      assertGeometryClean(`real${i}_${dir}`, flipped, { edgeStyle: 'orthogonal' });
      assertGeometryClean(`real${i}_${dir}`, flipped, { edgeStyle: 'curved' });
    }
  }
});

test('round-2 generated charts (20) have zero edge-through-node and layout violations', () => {
  for (const c of generateRound2Charts()) {
    assertGeometryClean(c.name, c.src, { edgeStyle: 'orthogonal' });
    assertGeometryClean(c.name, c.src, { edgeStyle: 'curved' });
  }
});

test('seeded realistic generator (75 charts, 20-200 nodes, 0-14 subgraphs) passes geometry checks', () => {
  for (const c of generateRealisticCharts()) {
    assertGeometryClean(c.name, c.src, { edgeStyle: 'orthogonal' });
    assertGeometryClean(c.name, c.src, { edgeStyle: 'curved' });
  }
});

test('targeted container, subgraph-endpoint, back-edge, and self-loop cases pass in all directions and modes', () => {
  for (const dir of ALL_DIRS) {
    const alt = dir === 'LR' || dir === 'RL' ? 'TB' : 'LR';
    const cases = [
      [
        `boxed-self-${dir}`,
        `flowchart ${dir}\n  t --> c\n  c --> b\n  t --> l\n  l --> b\n  t --> r\n  r --> b\n  c -->|poll| c\n  c --> c\n  c --> c\n  l --> l\n  r --> r\n`,
      ],
      [
        `sg-endpoints-${dir}`,
        `flowchart ${dir}\n  subgraph A["Alpha"]\n    direction ${alt}\n    a1 --> a2 --> a3\n    a1{"ok?"} -->|yes| a3\n  end\n  subgraph B["Beta"]\n    b1((cir)) --> b2{{hex}}\n    b2 -->|back| b1\n  end\n  subgraph C["Collapsed"]\n    c1 --> c2\n  end\n  C@{ view: collapsed }\n  subgraph D["Outer"]\n    d1 --> d2\n    subgraph D2["Inner"]\n      d3 --> d4\n    end\n    d2 --> d3\n  end\n  A --> B --> C --> D\n  A -->|skip| D\n  D -->|retry| A\n  A --> A\n  C --> A\n  a2 --> d4\n  d4 --> a1\n  d4 --> B\n  A --> d3\n  a2 --> A\n`,
      ],
      [
        `enclosing-sg-${dir}`,
        `flowchart ${dir}\n  subgraph S["Scope"]\n    n1 --> n2 --> n3\n    n4 --> n5 --> n6\n    n1 --> n5\n    n2 --> S\n    S --> n4\n  end\n  ext1 --> S --> ext2\n  ext2 --> n3\n  n6 --> ext1\n`,
      ],
    ];
    for (const [name, src] of cases) {
      for (const edgeStyle of ['orthogonal', 'curved']) {
        for (const decisionStyle of ['card', 'diamond']) {
          assertGeometryClean(name, src, { edgeStyle, decisionStyle });
        }
      }
    }
  }
});

test('orthogonal routing and curve checks are counted by the shared layout work budget', () => {
  const src = readFileSync(new URL('real14.mmd', FIXTURE_DIR), 'utf8');
  const parsed = parseFlowchart(src);
  const budget = createLayoutBudget(DEFAULT_FLOWCHART_LIMITS.maxLayoutWork);
  layoutFlowchart(parsed, {}, budget);
  assert.ok(budget.used > 0 && budget.used < DEFAULT_FLOWCHART_LIMITS.maxLayoutWork * 0.25);
  assert.throws(
    () => renderFlowchartSvg(src, { edgeStyle: 'curved', maxLayoutWork: Math.max(10, Math.floor(budget.used * 0.5)) }),
    /layout budget/
  );
  // Rendering curved mode with the default budget succeeds and spends budget on curve checks too
  assert.throws(
    () => renderFlowchartSvg(src, { edgeStyle: 'curved', maxLayoutWork: budget.used }),
    /layout budget/
  );
});
