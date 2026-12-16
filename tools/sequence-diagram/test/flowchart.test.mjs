import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { ICON_NAMES, icon } from '../src/icons.ts';
import {
  DEFAULT_FLOWCHART_LIMITS,
  NAMED_SHAPE_SHORT_NAMES,
  ORBIT_ICON_MAP,
  parseFlowchart,
  resolveOrbitIcon,
} from '../src/flowchart-parser.ts';
import { layoutFlowchart } from '../src/flowchart-layout.ts';
import {
  DEFAULT_ARROWHEAD_RADIUS,
  DEFAULT_ARROWHEAD_SIDE,
  buildRoundedArrowheadPath,
  edgeTargetOutwardOffset,
  targetBorderStrokeWidth,
} from '../src/arrows.ts';
import { renderFlowchartSvg } from '../src/flowchart-renderer.ts';
import { assertRenderedArrowheads, parseRoundedArrowhead } from './arrowhead-check.mjs';
import { renderSequenceDiagramSvg } from '../src/index.ts';
import { ICONS_IMAGES_ANIMATION_SAMPLES, NAMED_SHAPES_SAMPLES, NICKS_CHART, SAMPLES } from '../playground/samples.js';
import {
  CLOSEUP_DEFINITIONS,
  INSTALL_SEQUENCE_URL,
  ORBIT_TONES,
  SEQUENCE_CLOSEUP_SOURCE,
  renderFamilyComparison,
  renderFamilyComparisonPair,
} from '../playground/comparison.js';

const ALL_DIRECTIONS = ['TD', 'TB', 'BT', 'LR', 'RL'];

function rectsOverlap(a, b, tol = 0.5) {
  return (
    a.x + tol < b.x + b.width &&
    a.x + a.width - tol > b.x &&
    a.y + tol < b.y + b.height &&
    a.y + a.height - tol > b.y
  );
}

function segmentCrossesRectInterior(a, b, r, eps = 1) {
  const minX = r.x + eps;
  const maxX = r.x + r.width - eps;
  const minY = r.y + eps;
  const maxY = r.y + r.height - eps;
  if (minX >= maxX || minY >= maxY) return false;
  const dx = b.x - a.x;
  const dy = b.y - a.y;
  let t0 = 0;
  let t1 = 1;
  const checks = [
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
  return t0 < t1 - 1e-6;
}

function assertLayoutInvariants(laid, context) {
  assert.ok(Number.isFinite(laid.width) && laid.width > 0, `${context}: positive finite width`);
  assert.ok(Number.isFinite(laid.height) && laid.height > 0, `${context}: positive finite height`);

  // 1. No two node boxes overlap and all nodes stay within canvas bounds.
  for (let i = 0; i < laid.nodes.length; i++) {
    const a = laid.nodes[i];
    assert.ok(
      a.x >= -0.5 && a.y >= -0.5 && a.x + a.width <= laid.width + 0.5 && a.y + a.height <= laid.height + 0.5,
      `${context}: node ${a.node.id} stays inside canvas bounds`
    );
    for (let j = i + 1; j < laid.nodes.length; j++) {
      const b = laid.nodes[j];
      assert.equal(
        rectsOverlap(a, b, 0.5),
        false,
        `${context}: nodes ${a.node.id} and ${b.node.id} overlap`
      );
    }
  }

  // 2. No edge label overlaps a node or another edge label.
  const labels = laid.edges.filter((e) => e.label).map((e) => e.label);
  for (let i = 0; i < labels.length; i++) {
    const la = labels[i];
    const ra = { x: la.x - la.width / 2, y: la.y - la.height / 2, width: la.width, height: la.height };
    for (let j = i + 1; j < labels.length; j++) {
      const lb = labels[j];
      const rb = { x: lb.x - lb.width / 2, y: lb.y - lb.height / 2, width: lb.width, height: lb.height };
      assert.equal(
        rectsOverlap(ra, rb, 0.5),
        false,
        `${context}: labels "${la.lines.join(' ')}" and "${lb.lines.join(' ')}" overlap`
      );
    }
    for (const n of laid.nodes) {
      assert.equal(
        rectsOverlap(ra, n, 0.5),
        false,
        `${context}: label "${la.lines.join(' ')}" overlaps node ${n.node.id}`
      );
    }
  }

  // 3. No visible edge segment crosses a node it does not connect to.
  for (const re of laid.edges) {
    if (re.edge.lineStyle === 'invisible') continue;
    for (let i = 0; i < re.points.length - 1; i++) {
      const p0 = re.points[i];
      const p1 = re.points[i + 1];
      for (const n of laid.nodes) {
        if (n.node.id === re.edge.from || n.node.id === re.edge.to) continue;
        assert.equal(
          segmentCrossesRectInterior(p0, p1, n, 1),
          false,
          `${context}: edge ${re.edge.from}->${re.edge.to} segment ${i} crosses node ${n.node.id}`
        );
      }
    }
  }

  // 4. Every open subgraph frame contains all of its direct nodes and child subgraphs;
  // collapsed subgraphs act as closed boxes that hide their members and do not overlap nodes/labels/each other.
  const nodeMap = new Map(laid.nodes.map((n) => [n.node.id, n]));
  const sgMap = new Map(laid.subgraphs.map((s) => [s.subgraph.id, s]));
  const collapsedSgs = laid.subgraphs.filter((s) => s.collapsed);
  for (let i = 0; i < collapsedSgs.length; i++) {
    const cs = collapsedSgs[i];
    assert.ok(
      cs.x >= -0.5 && cs.y >= -0.5 && cs.x + cs.width <= laid.width + 0.5 && cs.y + cs.height <= laid.height + 0.5,
      `${context}: collapsed subgraph ${cs.subgraph.id} stays inside canvas bounds`
    );
    for (const n of laid.nodes) {
      assert.equal(rectsOverlap(cs, n, 0.5), false, `${context}: collapsed subgraph ${cs.subgraph.id} overlaps node ${n.node.id}`);
    }
    for (let j = i + 1; j < collapsedSgs.length; j++) {
      assert.equal(
        rectsOverlap(cs, collapsedSgs[j], 0.5),
        false,
        `${context}: collapsed subgraphs ${cs.subgraph.id} and ${collapsedSgs[j].subgraph.id} overlap`
      );
    }
    for (const la of labels) {
      const ra = { x: la.x - la.width / 2, y: la.y - la.height / 2, width: la.width, height: la.height };
      assert.equal(rectsOverlap(cs, ra, 0.5), false, `${context}: label overlaps collapsed subgraph ${cs.subgraph.id}`);
    }
  }
  for (const ls of laid.subgraphs) {
    if (ls.collapsed) {
      for (const nid of ls.subgraph.nodeIds) {
        assert.equal(nodeMap.has(nid), false, `${context}: collapsed subgraph ${ls.subgraph.id} should hide member node ${nid}`);
      }
      continue;
    }
    for (const nid of ls.subgraph.nodeIds) {
      const n = nodeMap.get(nid);
      assert.ok(n, `${context}: subgraph ${ls.subgraph.id} references missing node ${nid}`);
      assert.ok(
        n.x >= ls.x - 0.5 &&
          n.y >= ls.y - 0.5 &&
          n.x + n.width <= ls.x + ls.width + 0.5 &&
          n.y + n.height <= ls.y + ls.height + 0.5,
        `${context}: subgraph ${ls.subgraph.id} does not contain node ${nid}`
      );
    }
    for (const csgId of ls.subgraph.childSubgraphIds) {
      const cs = sgMap.get(csgId);
      assert.ok(cs, `${context}: subgraph ${ls.subgraph.id} references missing child ${csgId}`);
      assert.ok(
        cs.x >= ls.x - 0.5 &&
          cs.y >= ls.y - 0.5 &&
          cs.x + cs.width <= ls.x + ls.width + 0.5 &&
          cs.y + cs.height <= ls.y + ls.height + 0.5,
        `${context}: subgraph ${ls.subgraph.id} does not contain child subgraph ${csgId}`
      );
    }
  }
}

function rewriteHeaderDirection(src, dir) {
  return src.replace(/^(\s*(?:%%[^\n]*\n\s*)*(?:flowchart|graph))\s+\S+/m, `$1 ${dir}`);
}

test('parses and renders Nick acceptance chart cleanly across all directions and style options', () => {
  const parsed = parseFlowchart(NICKS_CHART);
  assert.equal(parsed.keyword, 'flowchart');
  assert.equal(parsed.direction, 'TD');
  assert.equal(parsed.nodes.length, 11);
  assert.equal(parsed.edges.length, 12);

  const nodeE = parsed.nodes.find((n) => n.id === 'E');
  assert.ok(nodeE);
  assert.equal(nodeE.shape, 'diamond');
  assert.equal(nodeE.label, 'CLI manager and\npackage has a binary?');

  // Check role tones on Nick's chart (preparation step B stays neutral; outcomes F1/F2 red, S1/S2 green)
  const laidDefault = layoutFlowchart(parsed, { decisionStyle: 'card', colorMode: 'role' });
  const toneOf = (id) => laidDefault.nodes.find((n) => n.node.id === id)?.tone;
  assert.equal(toneOf('A'), 'gray');
  assert.equal(toneOf('B'), 'gray');
  assert.equal(toneOf('C'), 'amber');
  assert.equal(toneOf('E'), 'amber');
  assert.equal(toneOf('F1'), 'red');
  assert.equal(toneOf('F2'), 'red');
  assert.equal(toneOf('S1'), 'green');
  assert.equal(toneOf('S2'), 'green');

  for (const dir of ALL_DIRECTIONS) {
    const src = rewriteHeaderDirection(NICKS_CHART, dir);
    const dirParsed = parseFlowchart(src);
    for (const decisionStyle of ['card', 'diamond']) {
      for (const edgeStyle of ['orthogonal', 'curved']) {
        for (const colorMode of ['role', 'neutral', 'classDef']) {
          const laid = layoutFlowchart(dirParsed, { decisionStyle, edgeStyle, colorMode });
          assertLayoutInvariants(laid, `Nick[${dir}/${decisionStyle}/${edgeStyle}/${colorMode}]`);
          const rendered = renderFlowchartSvg(src, { decisionStyle, edgeStyle, colorMode });
          assert.doesNotMatch(rendered.svg, /NaN|Infinity|undefined/);
          assert.equal(rendered.nodeCount, 11);
          assert.equal(rendered.edgeCount, 12);
        }
      }
    }
  }
});

test('every gallery sample passes geometric layout invariants in every direction', () => {
  const galleryCases = [];
  for (const sample of SAMPLES) {
    if (sample.expectError) continue;
    if (sample.multiDirection) {
      galleryCases.push({ id: sample.id, source: sample.multiDirection[0].source });
    } else {
      galleryCases.push({ id: sample.id, source: sample.source });
    }
  }

  for (const item of galleryCases) {
    for (const dir of ALL_DIRECTIONS) {
      const src = rewriteHeaderDirection(item.source, dir);
      const parsed = parseFlowchart(src);
      for (const decisionStyle of ['card', 'diamond']) {
        const laid = layoutFlowchart(parsed, { decisionStyle, colorMode: 'role' });
        assertLayoutInvariants(laid, `${item.id}[${dir}/${decisionStyle}]`);
        const { svg } = renderFlowchartSvg(src, { decisionStyle, edgeStyle: 'orthogonal' });
        assert.doesNotMatch(svg, /NaN|Infinity|undefined/);
      }
    }
  }
});

test('back-edges and self-loops with sibling nodes never cross unrelated nodes in any direction', () => {
  const src = `flowchart TD
    Start([Begin]) --> Left[Worker A]
    Start --> Right[Worker B]
    Left -->|retry| Start
    Left -->|ping| Left
    Right -->|done| End([Done])
    Left --> End`;
  for (const dir of ALL_DIRECTIONS) {
    const parsed = parseFlowchart(rewriteHeaderDirection(src, dir));
    const laid = layoutFlowchart(parsed);
    assertLayoutInvariants(laid, `sibling-loop[${dir}]`);
  }
});

test('supports flowchart and graph headers with all five directions', () => {
  for (const kw of ['flowchart', 'graph']) {
    for (const dir of ['TD', 'TB', 'BT', 'LR', 'RL']) {
      const src = `${kw} ${dir}\n  A[Start] --> B[Middle] --> C[End]`;
      const parsed = parseFlowchart(src);
      assert.equal(parsed.keyword, kw);
      assert.equal(parsed.direction, dir);
      const laid = layoutFlowchart(parsed);
      const a = laid.nodes.find((n) => n.node.id === 'A');
      const c = laid.nodes.find((n) => n.node.id === 'C');
      assert.ok(a && c);
      if (dir === 'TD' || dir === 'TB') assert.ok(a.y < c.y, dir);
      if (dir === 'BT') assert.ok(a.y > c.y, dir);
      if (dir === 'LR') assert.ok(a.x < c.x, dir);
      if (dir === 'RL') assert.ok(a.x > c.x, dir);
      const { svg } = renderFlowchartSvg(src);
      assert.doesNotMatch(svg, /NaN|Infinity|undefined/);
    }
  }
});

test('parses all 14 node shapes accurately', () => {
  const src = `flowchart LR
    n1[Rectangle]
    n2(Rounded)
    n3([Stadium])
    n4[[Subroutine]]
    n5[(Cylinder)]
    n6((Circle))
    n7(((Double Circle)))
    n8>Asymmetric]
    n9{Diamond}
    n10{{Hexagon}}
    n11[/Parallelogram/]
    n12[\\Parallelogram Alt\\]
    n13[/Trapezoid\\]
    n14[\\Trapezoid Alt/]`;
  const parsed = parseFlowchart(src);
  const shapes = Object.fromEntries(parsed.nodes.map((n) => [n.id, n.shape]));
  assert.deepEqual(shapes, {
    n1: 'rect',
    n2: 'rounded',
    n3: 'stadium',
    n4: 'subroutine',
    n5: 'cylinder',
    n6: 'circle',
    n7: 'double-circle',
    n8: 'asymmetric',
    n9: 'diamond',
    n10: 'hexagon',
    n11: 'parallelogram',
    n12: 'parallelogram-alt',
    n13: 'trapezoid',
    n14: 'trapezoid-alt',
  });
  const { svg } = renderFlowchartSvg(src);
  assert.doesNotMatch(svg, /NaN|Infinity|undefined/);
});

test('parses all edge types, heads, label forms, extra lengths, chains and & fan-out', () => {
  const src = `flowchart TD
    A --> B --- C -.-> D ==> E ~~~ F
    A --o G --x H <--> I o--o J x--x K
    A -->|pipe label| L
    A -- inline label --> M
    A -. dotted text .-> N
    A == thick text ==> O
    A ----> P
    Q & R --> S & T`;
  const parsed = parseFlowchart(src);
  assert.equal(parsed.edges[0].lineStyle, 'solid');
  assert.equal(parsed.edges[0].endHead, 'arrow');
  assert.equal(parsed.edges[1].lineStyle, 'solid');
  assert.equal(parsed.edges[1].endHead, 'none');
  assert.equal(parsed.edges[2].lineStyle, 'dotted');
  assert.equal(parsed.edges[3].lineStyle, 'thick');
  assert.equal(parsed.edges[4].lineStyle, 'invisible');
  assert.equal(parsed.edges[5].endHead, 'circle');
  assert.equal(parsed.edges[6].endHead, 'cross');
  assert.equal(parsed.edges[7].startHead, 'arrow');
  assert.equal(parsed.edges[7].endHead, 'arrow');
  assert.equal(parsed.edges[8].startHead, 'circle');
  assert.equal(parsed.edges[8].endHead, 'circle');
  assert.equal(parsed.edges[9].startHead, 'cross');
  assert.equal(parsed.edges[9].endHead, 'cross');
  assert.equal(parsed.edges[10].label, 'pipe label');
  assert.equal(parsed.edges[11].label, 'inline label');
  assert.equal(parsed.edges[12].label, 'dotted text');
  assert.equal(parsed.edges[13].label, 'thick text');
  assert.ok(parsed.edges[14].minLen >= 2);
  // Fan-out Q & R --> S & T creates 4 edges
  const fanEdges = parsed.edges.slice(15);
  assert.equal(fanEdges.length, 4);
  assert.deepEqual(
    fanEdges.map((e) => `${e.from}->${e.to}`),
    ['Q->S', 'Q->T', 'R->S', 'R->T']
  );
  const { svg } = renderFlowchartSvg(src);
  assert.doesNotMatch(svg, /NaN|Infinity|undefined/);
});

test('supports nested subgraphs, subgraph directions, cross-border and subgraph-targeted edges', () => {
  const src = `flowchart TD
    Ext[External Client] --> sgOuter
    subgraph sgOuter ["API Gateway"]
      direction LR
      Auth[Auth Check] --> sgInner
      subgraph sgInner ["Worker Pool"]
        direction TD
        W1[Decode] --> W2[Execute]
      end
    end
    W2 --> Done([Response])`;
  const parsed = parseFlowchart(src);
  assert.equal(parsed.subgraphs.length, 2);
  const laid = layoutFlowchart(parsed);
  const outer = laid.subgraphs.find((s) => s.subgraph.id === 'sgOuter');
  const inner = laid.subgraphs.find((s) => s.subgraph.id === 'sgInner');
  const w1 = laid.nodes.find((n) => n.node.id === 'W1');
  const w2 = laid.nodes.find((n) => n.node.id === 'W2');
  assert.ok(outer && inner && w1 && w2);
  // Inner subgraph must be completely contained inside outer subgraph
  assert.ok(inner.x >= outer.x && inner.y >= outer.y);
  assert.ok(inner.x + inner.width <= outer.x + outer.width);
  assert.ok(inner.y + inner.height <= outer.y + outer.height);
  // Members must be contained inside their subgraph
  assert.ok(w1.x >= inner.x && w1.y >= inner.y);
  assert.ok(w2.x + w2.width <= inner.x + inner.width);
  assert.ok(w2.y + w2.height <= inner.y + inner.height);
  // W1 -> W2 inside TD inner subgraph flows vertically
  assert.ok(w1.y < w2.y);

  const { svg } = renderFlowchartSvg(src);
  assert.doesNotMatch(svg, /NaN|Infinity|undefined/);
});

test('handles cycles, back-edges, self-loops, and parallel edges cleanly', () => {
  const src = `flowchart TD
    A[Start] --> B[Process]
    B -->|retry| A
    B -->|self check| B
    B -->|fast path| C[Finish]
    B -.->|fallback| C`;
  const parsed = parseFlowchart(src);
  const laid = layoutFlowchart(parsed);
  assert.equal(laid.edges.filter((e) => e.isBackEdge).length, 1);
  assert.equal(laid.edges.filter((e) => e.isSelfLoop).length, 1);
  const { svg } = renderFlowchartSvg(src);
  assert.doesNotMatch(svg, /NaN|Infinity|undefined/);
});

test('parses comments, classDef, class, :::, style, linkStyle, click and href safely', () => {
  const src = `%% Header comment
  flowchart LR
    %% Inline node comment
    A[Start]:::ok --> B[Warn] --> C[Fail]
    classDef ok fill:#22c55e,stroke:#15803d
    classDef warn fill:#f59e0b
    classDef err fill:#ef4444
    class B warn
    class C err
    style A fill:#ff00ff,stroke-width:9px
    linkStyle 0 stroke:#00ff00
    click A "https://evil.example/xss" "Click me" _blank
    click B callback "Tooltip"
    href C "javascript:alert(1)"`;
  const parsed = parseFlowchart(src);
  assert.equal(parsed.classDefs.get('ok')?.tone, 'green');
  assert.equal(parsed.classDefs.get('warn')?.tone, 'amber');
  assert.equal(parsed.classDefs.get('err')?.tone, 'red');
  const laid = layoutFlowchart(parsed, { colorMode: 'classDef' });
  assert.equal(laid.nodes.find((n) => n.node.id === 'A')?.tone, 'green');
  assert.equal(laid.nodes.find((n) => n.node.id === 'B')?.tone, 'amber');
  assert.equal(laid.nodes.find((n) => n.node.id === 'C')?.tone, 'red');

  const { svg } = renderFlowchartSvg(src, { colorMode: 'classDef' });
  // Must never emit links, javascript:, or raw arbitrary hex fills from style/classDef
  assert.doesNotMatch(svg, /href=|javascript:|evil\.example|#ff00ff|#00ff00|onclick/i);
});

test('escapes hostile HTML/SVG payloads in labels and subgraph titles', () => {
  const src = `flowchart TD
    subgraph sg1 ["<script>alert(0)</script>"]
      A["<script>alert(1)</script>"] -->|"<b>bold</b>"| B["><img src=x onerror=1>]
      B --> C["\\"><img src=x onerror=2>"]
    end`;
  const { svg } = renderFlowchartSvg(src);
  assert.doesNotMatch(svg, /<(script|img|foreignObject|image|iframe)\b|<[^>]*\bon\w+=/i);
  assert.match(svg, /&lt;script&gt;alert\(1\)&lt;\/script&gt;/);
  assert.match(svg, /"&gt;&lt;img src=x onerror=1&gt;/);
  assert.match(svg, /"&gt;&lt;img src=x onerror=2&gt;/);
  assert.match(svg, /&lt;b&gt;bold&lt;\/b&gt;/);
});

test('handles unquoted quote-containing labels followed by quoted nodes, chained inline labels, and spaced class lists', () => {
  const src = `flowchart TD
    A["><img src=x onerror=1>] -- step one --> B["Quoted ok"] -- step two --> C[Final]
    classDef warn fill:#f59e0b
    class A, B warn`;
  const parsed = parseFlowchart(src);
  assert.equal(parsed.nodes.length, 3);
  assert.equal(parsed.nodes[0].label, '"><img src=x onerror=1>');
  assert.equal(parsed.nodes[1].label, 'Quoted ok');
  assert.deepEqual(parsed.nodes[0].classes, ['warn']);
  assert.deepEqual(parsed.nodes[1].classes, ['warn']);
  assert.equal(parsed.edges.length, 2);
  assert.equal(parsed.edges[0].label, 'step one');
  assert.equal(parsed.edges[1].label, 'step two');
  const { svg } = renderFlowchartSvg(src, { colorMode: 'classDef' });
  assert.doesNotMatch(svg, /<img\b|<[^>]*\bon\w+=/i);
  assert.match(svg, /"&gt;&lt;img src=x onerror=1&gt;/);
});

test('renders solid outcome edge labels for success and failure tones while keeping neutral labels outlined', () => {
  const src = `flowchart TD
    A[Run] -->|ok| B[Succeed]
    A -->|fails| C[Operation fails]
    A -->|yes| D[Branch yes]
    A -->|no| E[Branch no]`;

  // Default (solid outcome labels)
  const { svg } = renderFlowchartSvg(src);
  const groupFor = (idx) => {
    const m = svg.match(new RegExp(`<g class="fc-elbl-group" data-edge="${idx}"[^>]*>[\\s\\S]*?<\\/g>`));
    assert.ok(m, `Expected label group for edge ${idx}`);
    return m[0];
  };

  // Edge 0 (ok -> green) and Edge 1 (fails -> red) get solid pill and solid text classes
  const okGroup = groupFor(0);
  assert.match(okGroup, /data-tone="green"/);
  assert.match(okGroup, /class="fc-epill fc-epill-solid"/);
  assert.match(okGroup, /class="fc-elbl fc-elbl-solid"/);
  assert.match(okGroup, /fill:var\(--green\)/);

  const failGroup = groupFor(1);
  assert.match(failGroup, /data-tone="red"/);
  assert.match(failGroup, /class="fc-epill fc-epill-solid"/);
  assert.match(failGroup, /class="fc-elbl fc-elbl-solid"/);
  assert.match(failGroup, /fill:var\(--red\)/);

  // Edge 2 (yes) and Edge 3 (no) stay neutral outlined
  for (const idx of [2, 3]) {
    const g = groupFor(idx);
    assert.doesNotMatch(g, /fc-epill-solid|fc-elbl-solid|data-tone=/);
  }

  // Outline mode disables solid classes even for ok/fails
  const outlineSvg = renderFlowchartSvg(src, { outcomeLabelStyle: 'outline' }).svg;
  assert.doesNotMatch(outlineSvg, /fc-epill-solid|fc-elbl-solid/);

  // All-neutral colour mode never emits solid outcome labels
  const neutralSvg = renderFlowchartSvg(src, { colorMode: 'neutral' }).svg;
  assert.doesNotMatch(neutralSvg, /fc-epill-solid|fc-elbl-solid/);

  // Stylesheet provides high-contrast solid ink for both light and dark themes
  const css = readFileSync(new URL('../src/flowchart.css', import.meta.url), 'utf8');
  assert.match(css, /\.flow \.fc-svg\s*\{[^}]*--fc-solid-ink:\s*#ffffff/s);
  assert.match(css, /\.dark \.flow \.fc-svg\s*\{[^}]*--fc-solid-ink:\s*var\(--canvas\)/s);
  assert.match(css, /\.flow \.fc-elbl\.fc-elbl-solid\s*\{[^}]*fill:\s*var\(--fc-solid-ink\)/s);
});

test('refuses unsupported or malformed syntax with line-numbered plain-English errors', () => {
  assert.throws(() => renderFlowchartSvg('sequenceDiagram\n  A->>B: hi'), /Line 1:.*flowchart.*graph/i);
  assert.throws(() => renderFlowchartSvg('flowchart XY\n  A --> B'), /Line 1:.*direction "XY"/i);
  assert.throws(() => renderFlowchartSvg('flowchart TD\n  A --> B{unclosed'), /Line 2:.*Unclosed shape.*B/i);
  assert.throws(() => renderFlowchartSvg('flowchart TD\n  A -> B'), /Line 2:.*Single-dash arrow/i);
  assert.throws(() => renderFlowchartSvg('flowchart TD\n  A -->|unclosed B'), /Line 2:.*Unclosed edge label/i);
  assert.throws(() => renderFlowchartSvg('flowchart TD\n  A -->'), /Line 2:.*target node/i);
  assert.throws(() => renderFlowchartSvg('flowchart TD\n  subgraph S\n  A --> B'), /Line 2:.*missing its "end"/i);
  assert.throws(() => renderFlowchartSvg('flowchart TD\n  end'), /Line 2:.*Unexpected "end"/i);
  assert.throws(() => renderFlowchartSvg('flowchart TD\n  A@{ shape: banana }'), /Line 2:.*Unknown flowchart shape "banana"/i);
  assert.throws(() => renderFlowchartSvg('flowchart TD\n  A B'), /Line 2:/i);
  assert.throws(() => renderFlowchartSvg('flowchart TD'), /no nodes or subgraphs/i);
});

test('playground comparison sequence side is unmodified renderSequenceDiagramSvg output for docs/flows/tool/install.mmd', () => {
  const installMmd = readFileSync(new URL('../../../docs/flows/tool/install.mmd', import.meta.url), 'utf8');
  const expected = renderSequenceDiagramSvg(installMmd);

  const pair = renderFamilyComparisonPair(installMmd, NICKS_CHART, undefined, {
    renderSequenceDiagramSvg,
    renderFlowchartSvg,
  });

  assert.equal(pair.sequence.svg, expected.svg);
  assert.equal(pair.sequence.width, expected.width);
  assert.equal(pair.sequence.height, expected.height);
  assert.deepEqual(pair.sequence.steps, expected.steps);
  assert.deepEqual(pair.sequence.lanes, expected.lanes);
  assert.ok(pair.flowchart.svg.startsWith('<svg '));
  assert.equal(INSTALL_SEQUENCE_URL, './flows/tool/install.mmd');

  // Verify DOM mounting inserts the sequence SVG string verbatim and sets 1:1 dimensions on the wrapper.
  const makeEl = () => {
    const props = new Map();
    const el = {
      className: '',
      innerHTML: '',
      textContent: '',
      children: [],
      style: {
        setProperty(k, v) {
          props.set(k, v);
        },
        getPropertyValue(k) {
          return props.get(k) || '';
        },
      },
      replaceChildren(...nodes) {
        this.children = [...nodes];
      },
      append(...nodes) {
        this.children.push(...nodes);
      },
    };
    return el;
  };
  const prevDoc = globalThis.document;
  globalThis.document = { createElement: () => makeEl() };
  try {
    const seqStage = makeEl();
    const fcStage = makeEl();
    const seqMeta = makeEl();
    const fcMeta = makeEl();
    const { seqWrap, fcWrap } = renderFamilyComparison({
      seqStage,
      fcStage,
      seqMeta,
      fcMeta,
      sequenceSource: installMmd,
      flowchartSource: NICKS_CHART,
      flowchartOptions: undefined,
      renderSequenceDiagramSvg,
      renderFlowchartSvg,
    });
    assert.equal(seqWrap.innerHTML, expected.svg);
    assert.equal(seqWrap.style.getPropertyValue('--svg-w'), `${expected.width}px`);
    assert.equal(seqWrap.style.getPropertyValue('--svg-h'), `${expected.height}px`);
    assert.equal(fcWrap.style.getPropertyValue('--svg-w'), `${pair.flowchart.width}px`);
    assert.equal(fcWrap.style.getPropertyValue('--svg-h'), `${pair.flowchart.height}px`);
  } finally {
    if (prevDoc === undefined) delete globalThis.document;
    else globalThis.document = prevDoc;
  }

  // Verify app.js imports renderSequenceDiagramSvg from the unmodified sequence entry point.
  const appJs = readFileSync(new URL('../playground/app.js', import.meta.url), 'utf8');
  assert.match(appJs, /import\s*\{\s*renderSequenceDiagramSvg\s*\}\s*from\s*'\.\/src\/index\.ts'/);

  // Verify all element close-ups and 8 Orbit tones render cleanly.
  assert.deepEqual(ORBIT_TONES, ['gray', 'blue', 'green', 'amber', 'purple', 'indigo', 'teal', 'red']);
  const seqCloseup = renderSequenceDiagramSvg(SEQUENCE_CLOSEUP_SOURCE);
  for (const def of CLOSEUP_DEFINITIONS) {
    const [sx, sy, sw, sh] = def.seqViewBox;
    assert.ok(sx >= 0 && sy >= 0 && sx + sw <= seqCloseup.width && sy + sh <= seqCloseup.height, `seq crop ${def.id} out of bounds`);
    const fcCloseup = renderFlowchartSvg(def.fcSource);
    const [fx, fy, fw, fh] = def.fcViewBox;
    assert.ok(fx >= 0 && fy >= 0 && fx + fw <= fcCloseup.width && fy + fh <= fcCloseup.height, `fc crop ${def.id} out of bounds`);
  }
});

function pointInPolygon(px, py, poly) {
  let inside = false;
  for (let i = 0, j = poly.length - 1; i < poly.length; j = i++) {
    const xi = poly[i][0];
    const yi = poly[i][1];
    const xj = poly[j][0];
    const yj = poly[j][1];
    const intersect = yi > py !== yj > py && px <= ((xj - xi) * (py - yi)) / (yj - yi) + xi + 1e-6;
    if (intersect) inside = !inside;
  }
  return inside;
}

function assertTextInsideShape(ln, context) {
  const tb = ln.textBox;
  if (!tb) return;
  const { x, y, width: w, height: h, node, decisionKind } = ln;
  const cx = x + w / 2;
  const cy = y + h / 2;
  const corners = [
    [tb.x, tb.y],
    [tb.x + tb.width, tb.y],
    [tb.x + tb.width, tb.y + tb.height],
    [tb.x, tb.y + tb.height],
  ];

  // Universal bounding-box containment
  for (const [px, py] of corners) {
    assert.ok(
      px >= x - 0.1 && px <= x + w + 0.1 && py >= y - 0.1 && py <= y + h + 0.1,
      `${context}: textBox corner (${px.toFixed(1)},${py.toFixed(1)}) outside node bbox`
    );
  }

  // Exact inner contour containment per shape family
  if (decisionKind === 'diamond') {
    for (const [px, py] of corners) {
      const d = Math.abs(px - cx) / (w / 2) + Math.abs(py - cy) / (h / 2);
      assert.ok(d <= 1.001, `${context}: diamond textBox exceeds diamond border (${d.toFixed(3)})`);
    }
  } else if (node.shape === 'circle' || node.shape === 'double-circle') {
    const r = node.shape === 'double-circle' ? Math.max(4, w / 2 - 5) : w / 2;
    for (const [px, py] of corners) {
      const dist = Math.hypot(px - cx, py - cy);
      assert.ok(dist <= r + 0.1, `${context}: circle textBox corner dist ${dist.toFixed(1)} > r ${r.toFixed(1)}`);
    }
  } else if (node.shape === 'ellipse') {
    const rx = w / 2;
    const ry = h / 2;
    for (const [px, py] of corners) {
      const v = ((px - cx) / rx) ** 2 + ((py - cy) / ry) ** 2;
      assert.ok(v <= 1.001, `${context}: ellipse textBox outside ellipse (${v.toFixed(3)})`);
    }
  } else if (node.shape === 'tri') {
    const poly = [
      [cx, y],
      [x + w, y + h],
      [x, y + h],
    ];
    for (const [px, py] of corners) {
      assert.ok(pointInPolygon(px, py, poly), `${context}: tri textBox corner outside triangle`);
    }
  } else if (node.shape === 'flip-tri') {
    const poly = [
      [x, y],
      [x + w, y],
      [cx, y + h],
    ];
    for (const [px, py] of corners) {
      assert.ok(pointInPolygon(px, py, poly), `${context}: flip-tri textBox corner outside triangle`);
    }
  } else if (node.shape === 'hexagon') {
    const cut = Math.min(16, h * 0.36);
    const poly = [
      [x + cut, y],
      [x + w - cut, y],
      [x + w, cy],
      [x + w - cut, y + h],
      [x + cut, y + h],
      [x, cy],
    ];
    for (const [px, py] of corners) {
      assert.ok(pointInPolygon(px, py, poly), `${context}: hexagon textBox outside hexagon`);
    }
  } else if (node.shape === 'parallelogram') {
    const sk = Math.min(15, w * 0.16);
    const poly = [
      [x + sk, y],
      [x + w, y],
      [x + w - sk, y + h],
      [x, y + h],
    ];
    for (const [px, py] of corners) {
      assert.ok(pointInPolygon(px, py, poly), `${context}: parallelogram textBox outside shape`);
    }
  } else if (node.shape === 'parallelogram-alt') {
    const sk = Math.min(15, w * 0.16);
    const poly = [
      [x, y],
      [x + w - sk, y],
      [x + w, y + h],
      [x + sk, y + h],
    ];
    for (const [px, py] of corners) {
      assert.ok(pointInPolygon(px, py, poly), `${context}: parallelogram-alt textBox outside shape`);
    }
  } else if (node.shape === 'trapezoid') {
    const sk = Math.min(15, w * 0.16);
    const poly = [
      [x + sk, y],
      [x + w - sk, y],
      [x + w, y + h],
      [x, y + h],
    ];
    for (const [px, py] of corners) {
      assert.ok(pointInPolygon(px, py, poly), `${context}: trapezoid textBox outside shape`);
    }
  } else if (node.shape === 'trapezoid-alt') {
    const sk = Math.min(15, w * 0.16);
    const poly = [
      [x, y],
      [x + w, y],
      [x + w - sk, y + h],
      [x + sk, y + h],
    ];
    for (const [px, py] of corners) {
      assert.ok(pointInPolygon(px, py, poly), `${context}: trapezoid-alt textBox outside shape`);
    }
  } else if (node.shape === 'asymmetric') {
    const notch = Math.min(14, w * 0.16);
    const poly = [
      [x, y],
      [x + w, y],
      [x + w, y + h],
      [x, y + h],
      [x + notch, cy],
    ];
    for (const [px, py] of corners) {
      assert.ok(pointInPolygon(px, py, poly), `${context}: asymmetric textBox outside shape`);
    }
  } else if (node.shape === 'browser' || node.shape === 'console') {
    assert.ok(tb.y >= y + 18, `${context}: text overlaps window title bar`);
  } else if (node.shape === 'folder') {
    assert.ok(tb.y >= y + 10, `${context}: text overlaps folder tab`);
  } else if (node.shape === 'div-rect') {
    assert.ok(tb.y >= y + 13, `${context}: text overlaps divided header`);
  } else if (node.shape === 'win-pane') {
    assert.ok(tb.x >= x + 12 && tb.y >= y + 13, `${context}: text overlaps window pane lines`);
  } else if (node.shape === 'lin-rect' || node.shape === 'datastore' || node.shape === 'lin-doc') {
    assert.ok(tb.x >= x + 11, `${context}: text overlaps left inner line`);
  } else if (node.shape === 'subroutine') {
    assert.ok(tb.x >= x + 10 && tb.x + tb.width <= x + w - 10, `${context}: text overlaps subroutine bars`);
  } else if (node.shape === 'st-rect' || node.shape === 'docs') {
    assert.ok(tb.x + tb.width <= x + w - 10 && tb.y + tb.height <= y + h - 10, `${context}: text leaves front stacked sheet`);
  } else if (node.shape === 'doc' || node.shape === 'tag-doc') {
    assert.ok(tb.y + tb.height <= y + h - 10, `${context}: text touches document bottom wave`);
  } else if (node.shape === 'flag') {
    assert.ok(tb.y >= y + 10 && tb.y + tb.height <= y + h - 10, `${context}: text touches flag waves`);
  } else if (node.shape === 'sl-rect') {
    assert.ok(tb.y >= y + 11, `${context}: text crosses sloped top edge`);
  } else if (node.shape === 'person') {
    assert.ok(tb.y >= y + 24, `${context}: text overlaps person head`);
  } else if (node.shape === 'cylinder') {
    const ry = Math.min(10, h * 0.17);
    assert.ok(tb.y >= y + 2 * ry - 1 && tb.y + tb.height <= y + h - ry + 1, `${context}: text leaves cylinder body`);
  } else if (node.shape === 'lin-cyl') {
    const ry = Math.min(8, h * 0.13);
    assert.ok(tb.y >= y + 2 * ry + 8 - 1 && tb.y + tb.height <= y + h - ry + 1, `${context}: text leaves lined cylinder body`);
  } else if (node.shape === 'h-cyl') {
    const rx = Math.min(10, w * 0.1);
    assert.ok(tb.x >= x + rx && tb.x + tb.width <= x + w - 2 * rx, `${context}: text overlaps h-cyl caps`);
  } else if (node.shape === 'bucket') {
    const inset = Math.min(11, w * 0.1);
    const ry = Math.min(9, h * 0.16);
    assert.ok(tb.x >= x + inset && tb.x + tb.width <= x + w - inset && tb.y >= y + 2 * ry - 1, `${context}: text leaves bucket body`);
  } else if (node.shape === 'bow-rect') {
    const bow = Math.min(11, w * 0.1);
    assert.ok(tb.x >= x + bow && tb.x + tb.width <= x + w - bow, `${context}: text overlaps bow-rect inward curves`);
  } else if (node.shape === 'curv-trap') {
    const cut = Math.min(16, w * 0.14);
    assert.ok(tb.x >= x + cut && tb.x + tb.width <= x + w - 8, `${context}: text leaves curv-trap body`);
  } else if (node.shape === 'delay') {
    const r = h / 2;
    const straight = Math.max(x + 8, x + w - r);
    for (const [px, py] of corners) {
      if (px > straight) {
        const dist = Math.hypot(px - straight, py - cy);
        assert.ok(dist <= r + 0.1, `${context}: delay textBox exceeds right semicircle`);
      }
    }
  } else if (node.shape === 'bang') {
    const sx = Math.min(11, w * 0.09);
    const sy = Math.min(9, h * 0.14);
    assert.ok(tb.x >= x + sx && tb.x + tb.width <= x + w - sx && tb.y >= y + sy && tb.y + tb.height <= y + h - sy, `${context}: bang textBox crosses inner valleys`);
  } else if (node.shape === 'cloud') {
    const sx = Math.min(14, w * 0.12);
    const topDip = Math.min(13, h * 0.2);
    const botDip = Math.min(7, h * 0.12);
    assert.ok(tb.x >= x + sx && tb.x + tb.width <= x + w - sx && tb.y >= y + topDip && tb.y + tb.height <= y + h - botDip, `${context}: cloud textBox crosses cloud lobes`);
  } else if (node.shape === 'brace') {
    assert.ok(tb.x >= x + 10, `${context}: text overlaps left curly brace`);
  } else if (node.shape === 'brace-r') {
    assert.ok(tb.x + tb.width <= x + w - 10, `${context}: text overlaps right curly brace`);
  } else if (node.shape === 'braces') {
    assert.ok(tb.x >= x + 10 && tb.x + tb.width <= x + w - 10, `${context}: text overlaps curly braces`);
  } else if (
    node.shape === 'sm-circ' ||
    node.shape === 'f-circ' ||
    node.shape === 'fr-circ' ||
    node.shape === 'cross-circ' ||
    node.shape === 'fork' ||
    node.shape === 'bolt' ||
    node.shape === 'hourglass'
  ) {
    const symH = node.shape === 'fork' ? 12 : node.shape === 'hourglass' || node.shape === 'bolt' ? 34 : 30;
    assert.ok(tb.y >= y + 8 + symH, `${context}: marker label overlaps top symbol`);
  }
}

test('parses and renders all 53 Mermaid v11+ named shapes, aliases, classic reuse, and text-box containment', () => {
  assert.equal(NAMED_SHAPE_SHORT_NAMES.length, 53);

  // Verify gallery covers all 53 short names
  const galleryJoined = NAMED_SHAPES_SAMPLES.map((s) => s.source).join('\n');
  for (const name of NAMED_SHAPE_SHORT_NAMES) {
    assert.ok(
      galleryJoined.includes(`shape: ${name},`),
      `Named shapes gallery missing short name "${name}"`
    );
  }

  // Test every named shape with both short label and multi-line label, verifying textBox inside shape
  for (const name of NAMED_SHAPE_SHORT_NAMES) {
    for (const label of [name, `Line one for ${name}<br/>Second longer line`]) {
      const src = `flowchart TD\n  N@{ shape: ${name}, label: "${label}" }`;
      const parsed = parseFlowchart(src);
      assert.equal(parsed.nodes.length, 1);
      for (const decisionStyle of ['card', 'diamond']) {
        const laid = layoutFlowchart(parsed, { decisionStyle });
        assertLayoutInvariants(laid, `${name} (${decisionStyle})`);
        assertTextInsideShape(laid.nodes[0], `${name} (${decisionStyle}, "${label}")`);
        const out = renderFlowchartSvg(src, { decisionStyle });
        assert.ok(out.svg.includes('<svg ') && out.svg.includes('</svg>'));
      }
    }
  }

  // Verify documented aliases map to the expected canonical shapes
  const aliasPairs = [
    ['diamond', 'diamond'],
    ['decision', 'diamond'],
    ['database', 'cylinder'],
    ['db', 'cylinder'],
    ['subproc', 'subroutine'],
    ['subprocess', 'subroutine'],
    ['processes', 'st-rect'],
    ['procs', 'st-rect'],
    ['manual-input', 'sl-rect'],
    ['paper-tape', 'flag'],
    ['das', 'h-cyl'],
    ['disk', 'lin-cyl'],
    ['display', 'curv-trap'],
    ['comment', 'brace'],
    ['framed-circle', 'fr-circ'],
    ['stop', 'fr-circ'],
    ['start', 'sm-circ'],
    ['junction', 'f-circ'],
    ['summary', 'cross-circ'],
    ['card', 'notch-rect'],
    ['collate', 'hourglass'],
    ['com-link', 'bolt'],
    ['extract', 'tri'],
    ['manual-file', 'flip-tri'],
    ['loop-limit', 'notch-pent'],
    ['stored-data', 'bow-rect'],
    ['internal-storage', 'win-pane'],
    ['shaded-process', 'lin-rect'],
    ['divided-process', 'div-rect'],
    ['stacked-document', 'docs'],
    ['tagged-document', 'tag-doc'],
    ['tagged-process', 'tag-rect'],
    ['directory', 'folder'],
    ['join', 'fork'],
    ['event', 'rounded'],
    ['terminal', 'stadium'],
    ['prepare', 'hexagon'],
    ['priority', 'trapezoid'],
    ['manual', 'trapezoid-alt'],
    ['in-out', 'parallelogram'],
    ['out-in', 'parallelogram-alt'],
  ];
  for (const [alias, expectedShape] of aliasPairs) {
    const p = parseFlowchart(`flowchart TD\n  A@{ shape: ${alias}, label: "X" }`);
    assert.equal(p.nodes[0].shape, expectedShape, `alias ${alias} -> ${expectedShape}`);
  }

  // Verify named shapes equal to classic ones emit the exact same node SVG markup
  const classicPairs = [
    ['A[Hello]', 'A@{ shape: rect, label: "Hello" }'],
    ['A(Hello)', 'A@{ shape: rounded, label: "Hello" }'],
    ['A([Hello])', 'A@{ shape: stadium, label: "Hello" }'],
    ['A[[Hello]]', 'A@{ shape: fr-rect, label: "Hello" }'],
    ['A[(Hello)]', 'A@{ shape: cyl, label: "Hello" }'],
    ['A((Hello))', 'A@{ shape: circle, label: "Hello" }'],
    ['A(((Hello)))', 'A@{ shape: dbl-circ, label: "Hello" }'],
    ['A>Hello]', 'A@{ shape: odd, label: "Hello" }'],
    ['A{Hello}', 'A@{ shape: diam, label: "Hello" }'],
    ['A{{Hello}}', 'A@{ shape: hex, label: "Hello" }'],
    ['A[/Hello/]', 'A@{ shape: lean-r, label: "Hello" }'],
    ['A[\\Hello\\]', 'A@{ shape: lean-l, label: "Hello" }'],
    ['A[/Hello\\]', 'A@{ shape: trap-b, label: "Hello" }'],
    ['A[\\Hello/]', 'A@{ shape: trap-t, label: "Hello" }'],
  ];
  for (const [classicDecl, namedDecl] of classicPairs) {
    const s1 = renderFlowchartSvg(`flowchart TD\n  ${classicDecl}`, { canvasMode: 'transparent' });
    const s2 = renderFlowchartSvg(`flowchart TD\n  ${namedDecl}`, { canvasMode: 'transparent' });
    assert.equal(s2.svg, s1.svg, `named shape ${namedDecl} should match classic ${classicDecl}`);
  }

  // Verify every Named shapes gallery sample passes geometric invariants in all 5 directions
  for (const sample of NAMED_SHAPES_SAMPLES) {
    for (const dir of ALL_DIRECTIONS) {
      const redirected = sample.source.replace(/^(flowchart|graph)\s+\w+/m, `$1 ${dir}`);
      const parsed = parseFlowchart(redirected);
      const laid = layoutFlowchart(parsed);
      assertLayoutInvariants(laid, `${sample.id} (${dir})`);
      for (const ln of laid.nodes) {
        assertTextInsideShape(ln, `${sample.id} (${dir}) node ${ln.node.id}`);
      }
    }
  }
});

test('supports named edge IDs, per-edge curve mapping, and class styling on edges', () => {
  const src = `flowchart LR
    A[One] e1@-->|l1| B[Two]
    A e2@-->|l2| C[Three]
    B e3@-->|l3| D[Four]
    C e4@-->|l4| D
    D e5@--> E[Five]
    D e6@--> F[Six]
    e1@{ curve: linear }
    e2@{ curve: step }
    e3@{ curve: stepBefore }
    e4@{ curve: stepAfter }
    e5@{ curve: basis }
    e6@{ curve: monotoneX }
    classDef hi stroke:#3b82f6
    classDef err stroke:#ef4444
    class e1,e5 hi
    class e2 err`;

  const parsed = parseFlowchart(src);
  const byId = new Map(parsed.edges.map((e) => [e.id, e]));
  assert.equal(byId.get('e1').curve, 'orthogonal');
  assert.equal(byId.get('e2').curve, 'orthogonal');
  assert.equal(byId.get('e3').curve, 'orthogonal');
  assert.equal(byId.get('e4').curve, 'orthogonal');
  assert.equal(byId.get('e5').curve, 'curved');
  assert.equal(byId.get('e6').curve, 'curved');
  assert.deepEqual(byId.get('e1').classes, ['hi']);
  assert.deepEqual(byId.get('e5').classes, ['hi']);
  assert.deepEqual(byId.get('e2').classes, ['err']);

  // Verify remaining Mermaid curve names map to curved
  for (const curve of ['bumpX', 'bumpY', 'cardinal', 'catmullRom', 'monotoneY', 'natural']) {
    const p = parseFlowchart(`flowchart TD\n  A e1@--> B\n  e1@{ curve: ${curve} }`);
    assert.equal(p.edges[0].curve, 'curved', `curve ${curve} should map to curved`);
  }

  // Verify layout & renderer honour per-edge routing and classDef tone
  const laid = layoutFlowchart(parsed, { colorMode: 'classDef', edgeStyle: 'orthogonal' });
  const laidById = new Map(laid.edges.map((re) => [re.edge.id, re]));
  assert.equal(laidById.get('e1').routing, 'orthogonal');
  assert.equal(laidById.get('e5').routing, 'curved');
  assert.equal(laidById.get('e1').tone, 'blue');
  assert.equal(laidById.get('e2').tone, 'red');

  const rendered = renderFlowchartSvg(src, { colorMode: 'classDef', edgeStyle: 'orthogonal' });
  assert.match(rendered.svg, /data-edge-id="e1" data-routing="orthogonal"/);
  assert.match(rendered.svg, /data-edge-id="e5" data-routing="curved"/);

  // Unknown curve and unknown edge ID fail with line numbers
  assert.throws(
    () => parseFlowchart('flowchart TD\n  A e1@--> B\n  e1@{ curve: zigzag }'),
    /Line 3:.*Unknown curve "zigzag"/i
  );
  assert.throws(
    () => parseFlowchart('flowchart TD\n  A --> B\n  missing@{ curve: basis }'),
    /Line 3:.*Edge "missing" not found/i
  );
});

test('supports markdown strings with bold/italic, wrapping, real line breaks, snake_case preservation, and HTML escaping', () => {
  const src = `flowchart TD
    subgraph sg1 ["\`**Deploy** _Stage_ for snake_case_app\`"]
      A["\`**Bold** and *italic* and _emph with snake_case_var_ and ***both***
Second real line with plain_snake_case_name and very long description that should automatically wrap across lines without overflowing\`"]
      B["\`<script>alert(1)</script> <b>raw</b>\`"]
      A -->|"\`**ok** _via_ fast_path_v2\`"| B
    end`;

  const parsed = parseFlowchart(src);
  assert.equal(parsed.subgraphs[0].titleIsMarkdown, true);
  assert.equal(parsed.nodes[0].isMarkdown, true);
  assert.equal(parsed.edges[0].isMarkdown, true);

  const laid = layoutFlowchart(parsed);
  assertLayoutInvariants(laid, 'markdown-test');
  const nodeA = laid.nodes.find((n) => n.node.id === 'A');
  assert.ok(nodeA.lines.length >= 3, `expected real line break + auto-wrap, got ${nodeA.lines.length} lines`);

  // snake_case must NOT turn italic
  const allSpans = nodeA.formattedLines.flat();
  const snakeSpan = allSpans.find((sp) => sp.text.includes('plain_snake_case_name'));
  assert.ok(snakeSpan, 'expected plain_snake_case_name span');
  assert.equal(snakeSpan.italic, false, 'plain_snake_case_name must not be italic');

  // _emph with snake_case_var_ SHOULD be italic and preserve underscores
  const emphSpan = allSpans.find((sp) => sp.text.includes('emph') || sp.text.includes('snake_case_var'));
  assert.ok(emphSpan && emphSpan.italic, '_emph with snake_case_var_ should be italic');

  const out = renderFlowchartSvg(src);
  assert.ok(out.svg.includes('<tspan class="fc-md-b">Bold</tspan>'));
  assert.ok(out.svg.includes('<tspan class="fc-md-i">italic</tspan>'));
  assert.ok(out.svg.includes('<tspan class="fc-md-bi">both</tspan>'));
  assert.ok(out.svg.includes('<tspan class="fc-md-i">Stage</tspan>'));
  assert.ok(out.svg.includes('<tspan class="fc-md-i">via</tspan>'));
  assert.ok(!out.svg.includes('<script>'), 'markdown HTML must be escaped');
  assert.ok(!out.svg.includes('<b>raw</b>'), 'markdown HTML tags must be escaped');
  assert.ok(out.svg.includes('&lt;script&gt;alert(1)&lt;/script&gt;'));
  assert.ok(out.svg.includes('&lt;b&gt;raw&lt;/b&gt;'));
});

test('supports collapsed subgraphs, ellipse syntax, two-headed o--o / x--x edges, YAML front matter, and %%{init}%%', () => {
  // 1. Collapsed subgraph: edges to internal members attach to the collapsed box boundary
  const colSrc = `flowchart TD
    In[Input] --> M1
    subgraph one ["Auth Pipeline"]
      M1[Step 1] --> M2[Step 2]
    end
    M2 --> Out[Output]
    one@{ view: collapsed }`;

  for (const dir of ALL_DIRECTIONS) {
    const src = colSrc.replace('flowchart TD', `flowchart ${dir}`);
    const parsed = parseFlowchart(src);
    assert.equal(parsed.subgraphs[0].collapsed, true);
    const laid = layoutFlowchart(parsed);
    assertLayoutInvariants(laid, `collapsed (${dir})`);
    assert.deepEqual(
      laid.nodes.map((n) => n.node.id).sort(),
      ['In', 'Out']
    );
    const box = laid.subgraphs.find((s) => s.subgraph.id === 'one');
    assert.ok(box && box.collapsed && box.collapsedCount === 2);
    // Incoming edge (In -> one) must end on the collapsed box border
    const inEdge = laid.edges.find((e) => e.edge.from === 'In');
    assert.ok(inEdge && inEdge.edge.to === 'one' && inEdge.edge.toIsSubgraph);
    const endPt = inEdge.points.at(-1);
    const onBoxX = Math.abs(endPt.x - box.x) <= 1.5 || Math.abs(endPt.x - (box.x + box.width)) <= 1.5;
    const onBoxY = Math.abs(endPt.y - box.y) <= 1.5 || Math.abs(endPt.y - (box.y + box.height)) <= 1.5;
    assert.ok(onBoxX || onBoxY, `collapsed (${dir}): incoming edge endpoint not on collapsed box border`);

    // Outgoing edge (one -> Out) must start on the collapsed box border
    const outEdge = laid.edges.find((e) => e.edge.to === 'Out');
    assert.ok(outEdge && outEdge.edge.from === 'one' && outEdge.edge.fromIsSubgraph);
    const startPt = outEdge.points[0];
    const startOnBoxX = Math.abs(startPt.x - box.x) <= 1.5 || Math.abs(startPt.x - (box.x + box.width)) <= 1.5;
    const startOnBoxY = Math.abs(startPt.y - box.y) <= 1.5 || Math.abs(startPt.y - (box.y + box.height)) <= 1.5;
    assert.ok(startOnBoxX || startOnBoxY, `collapsed (${dir}): outgoing edge start point not on collapsed box border`);
  }
  const colSvg = renderFlowchartSvg(colSrc).svg;
  assert.ok(colSvg.includes('data-collapsed="true"'));
  assert.ok(colSvg.includes('fc-sg-badge'));
  assert.ok(colSvg.includes('+ 2'));

  // 2. Classic ellipse id(-text-) + text inside ellipse
  const ellSrc = 'flowchart LR\n  E(-Ellipse Label-) --> F(-Second line<br/>inside ellipse-)';
  const ellParsed = parseFlowchart(ellSrc);
  assert.equal(ellParsed.nodes[0].shape, 'ellipse');
  assert.equal(ellParsed.nodes[1].shape, 'ellipse');
  const ellLaid = layoutFlowchart(ellParsed);
  for (const ln of ellLaid.nodes) assertTextInsideShape(ln, `ellipse ${ln.node.id}`);
  assert.ok(renderFlowchartSvg(ellSrc).svg.includes('<ellipse '));

  // 3. Two-headed o--o and x--x (and longer/dotted/thick variants)
  const twoHeadSrc = `flowchart LR
    A o--o B
    B x--x C
    C o-.-o D
    D x==x E`;
  const twoParsed = parseFlowchart(twoHeadSrc);
  assert.equal(twoParsed.edges[0].startHead, 'circle');
  assert.equal(twoParsed.edges[0].endHead, 'circle');
  assert.equal(twoParsed.edges[1].startHead, 'cross');
  assert.equal(twoParsed.edges[1].endHead, 'cross');
  assert.equal(twoParsed.edges[2].startHead, 'circle');
  assert.equal(twoParsed.edges[2].endHead, 'circle');
  assert.equal(twoParsed.edges[3].startHead, 'cross');
  assert.equal(twoParsed.edges[3].endHead, 'cross');
  const twoSvg = renderFlowchartSvg(twoHeadSrc).svg;
  assert.equal((twoSvg.match(/class="fc-head-circle"/g) || []).length, 4);
  assert.equal((twoSvg.match(/class="fc-head-cross"/g) || []).length, 4);

  // 4. YAML front matter title + config.flowchart.curve + ignored unknown config
  const yamlSrc = `---
title: Deployment Verification Flow
config:
  theme: dark
  look: handDrawn
  flowchart:
    curve: cardinal
    nodeSpacing: 60
    htmlLabels: false
---
flowchart TD
  A[Start] --> B[End]`;
  const yamlParsed = parseFlowchart(yamlSrc);
  assert.equal(yamlParsed.title, 'Deployment Verification Flow');
  assert.equal(yamlParsed.config.curve, 'curved');
  const yamlLaid = layoutFlowchart(yamlParsed);
  assert.ok(yamlLaid.titleLines.includes('Deployment Verification Flow'));
  assert.ok(yamlLaid.nodes[0].y > yamlLaid.titleY, 'nodes must sit below chart title');
  const yamlSvg = renderFlowchartSvg(yamlSrc).svg;
  assert.ok(yamlSvg.includes('class="fc-chart-title"'));
  assert.ok(yamlSvg.includes('Deployment Verification Flow'));
  assert.ok(yamlSvg.includes('data-routing="curved"'));

  // YAML front matter with linear/step curve maps to orthogonal even if option asks curved
  const yamlOrtho = `---
config:
  flowchart:
    curve: stepAfter
---
flowchart TD
  A --> B`;
  assert.ok(renderFlowchartSvg(yamlOrtho, { edgeStyle: 'curved' }).svg.includes('data-routing="orthogonal"'));

  // 5. %%{init: ...}%% directives accepted (with curve and arbitrary ignored config)
  const initSrc = `%%{init: {'theme': 'forest', 'flowchart': {'curve': 'basis', 'rankSpacing': 40}}}%%
flowchart LR
  A[Init] --> B[Works]`;
  const initParsed = parseFlowchart(initSrc);
  assert.equal(initParsed.config.curve, 'curved');
  assert.ok(renderFlowchartSvg(initSrc).svg.includes('data-routing="curved"'));
});

function extractNodeGroupSvg(svg, nodeId) {
  const re = new RegExp(`<g class="fc-node" data-node="${nodeId}">([\\s\\S]*?)</g>`);
  const m = svg.match(re);
  assert.ok(m, `Expected node group for "${nodeId}" in SVG`);
  return m[1];
}

function chipCenter(chipMatch) {
  return [
    Number((Number(chipMatch[1]) + 14).toFixed(1)),
    Number((Number(chipMatch[2]) + 14).toFixed(1)),
  ];
}

test('applies final rules for icons, images, and animation safely', () => {
  assert.equal(ICONS_IMAGES_ANIMATION_SAMPLES.length, 4);

  // 1. Explicit Orbit icon mapping table covers all 10 icons and only those 10 icons
  const mappedTargets = new Set(Object.values(ORBIT_ICON_MAP));
  for (const target of mappedTargets) {
    assert.ok(ICON_NAMES.includes(target), `Unexpected mapping target "${target}"`);
  }
  for (const name of ICON_NAMES) {
    assert.ok(mappedTargets.has(name), `Orbit icon "${name}" has no entry in ORBIT_ICON_MAP`);
    assert.equal(resolveOrbitIcon(name), name);
    assert.equal(resolveOrbitIcon(`fa:${name}`), name);
    assert.equal(resolveOrbitIcon(`fas:fa-${name}`), name);
  }
  assert.equal(resolveOrbitIcon('fa:user'), null);
  assert.equal(resolveOrbitIcon('fa:rocket'), null);
  assert.equal(resolveOrbitIcon('fa:check'), null);
  assert.equal(resolveOrbitIcon('https://evil.example/icon.svg'), null);

  // 2. Icon shapes (matched vs unmapped) and inline fa:/fab:/fas:/far:/fal:/fad:/fak: tokens
  const iconSrc = `flowchart LR
    U@{ icon: "fa:user", form: "circle", label: "User", pos: "b", h: 44 } --> S@{ icon: "fa:server", form: "square", label: "Server", pos: "t", h: 36 }
    S --> R@{ icon: "fa:box", form: "rounded", label: "Box", pos: "b", h: 40 }
    R --> Bare@{ icon: "fa:unicorn" }
    Bare --> BadUrl@{ icon: "https://evil.example/x.svg", label: "Safe" }
    BadUrl --> MatchInline["fa:fa-database Primary DB"]
    MatchInline --> UnmatchInline["fa:fa-check Verified"]
    UnmatchInline -->|"fas:fa-check edge ok"| AllPrefixes["fab:fa-cloud Cloud Node"]
    subgraph sg_fa ["far:fa-globe Web Tier"]
      P1["fas:fa-code Code"] --> P2["fal:fa-phone Call"]
      P2 --> P3["fad:fa-sitemap Flow"]
      P3 --> P4["fak:fa-terminal Term"]
      P4 --> P5["fa:fa-check fa:fa-server Multi"]
    end`;
  const iconParsed = parseFlowchart(iconSrc);
  const byId = new Map(iconParsed.nodes.map((n) => [n.id, n]));
  assert.equal(byId.get('U').shape, 'icon');
  assert.equal(byId.get('U').media.icon, undefined);
  assert.equal(byId.get('S').media.icon, 'server');
  assert.equal(byId.get('S').media.pos, 't');
  assert.equal(byId.get('Bare').label, 'Bare');
  assert.equal(byId.get('BadUrl').media.icon, undefined);
  assert.equal(byId.get('MatchInline').media.inlineIcon, 'database');
  assert.equal(byId.get('MatchInline').label, 'Primary DB');
  assert.equal(byId.get('UnmatchInline').media, undefined);
  assert.equal(byId.get('UnmatchInline').label, 'Verified');
  assert.equal(byId.get('AllPrefixes').media.inlineIcon, 'cloud');
  assert.equal(byId.get('P1').media.inlineIcon, 'lsp');
  assert.equal(byId.get('P2').media.inlineIcon, 'mobile');
  assert.equal(byId.get('P3').media.inlineIcon, 'workflow');
  assert.equal(byId.get('P4').media.inlineIcon, 'terminal');
  assert.equal(byId.get('P5').media.inlineIcon, 'server');
  assert.equal(byId.get('P5').label, 'Multi');

  const iconOut = renderFlowchartSvg(iconSrc);
  assert.ok(!/class="fc-placeholder-glyph"/.test(iconOut.svg), 'icon nodes must not emit placeholder glyphs');
  assert.ok(!/\b(?:fa|fab|fas|far|fal|fad|fak):/i.test(iconOut.svg), 'fa: tokens must never appear in output text');
  assert.ok(!/fontawesome|@import|https?:|evil\.example/i.test(iconOut.svg), 'no external font or URL should be emitted');
  assert.ok(iconOut.svg.includes('edge ok'));
  assert.ok(iconOut.svg.includes('Web Tier'));

  // Verify mapped icon node contains chip, exact Orbit icon SVG, and label (pos: "t" places label above chip)
  const serverGroup = extractNodeGroupSvg(iconOut.svg, 'S');
  const serverChip = serverGroup.match(/<rect class="chip" x="([0-9.-]+)" y="([0-9.-]+)" width="28" height="28" rx="3"\/>/);
  assert.ok(serverChip, 'mapped icon node S should render a 28x28 chip');
  const [sx, sy] = chipCenter(serverChip);
  const expectedServerIcon = icon('server', sx, sy, '', (s) => s);
  assert.ok(serverGroup.includes(expectedServerIcon), 'mapped icon node S must contain Orbit server icon path');
  assert.ok(serverGroup.includes('>Server</text>'));
  const serverLaid = layoutFlowchart(iconParsed).nodes.find((n) => n.node.id === 'S');
  assert.ok(Number(serverChip[2]) > serverLaid.textBox.y + serverLaid.textBox.height, 'pos: "t" chip must sit below text');

  // Verify icon-only matched node and inline icons inside non-rect shapes
  const extraSrc = `flowchart LR
    Solo@{ icon: "fa:cloud" } --> D{"fa:fa-route Route?"}
    D --> C(("fa:fa-globe Web"))
    C --> St(["fa:fa-terminal Run CLI"])`;
  const extraLaid = layoutFlowchart(parseFlowchart(extraSrc));
  for (const ln of extraLaid.nodes) {
    assertTextInsideShape(ln, `extra icon node ${ln.node.id}`);
  }
  const extraSvg = renderFlowchartSvg(extraSrc).svg;
  const soloGroup = extractNodeGroupSvg(extraSvg, 'Solo');
  assert.ok(soloGroup.includes('class="chip"') && soloGroup.includes('class="glyph"'));
  assert.ok(!/<text\b/.test(soloGroup), 'icon-only matched node without label should emit no <text>');

  // Verify unmapped icon nodes contain only their label and no icon/chip/placeholder glyph
  for (const [id, expectedLabel] of [
    ['U', 'User'],
    ['R', 'Box'],
    ['Bare', 'Bare'],
    ['BadUrl', 'Safe'],
    ['UnmatchInline', 'Verified'],
  ]) {
    const g = extractNodeGroupSvg(iconOut.svg, id);
    assert.ok(g.includes(`>${expectedLabel}</text>`), `${id} should keep label "${expectedLabel}"`);
    assert.ok(!/class="chip"|class="glyph|fc-placeholder-glyph|<path\b|<circle\b/.test(g), `${id} must contain only its label with no glyph`);
  }

  // Verify matched inline icon contains chip, exact Orbit database icon path, and remaining label
  const inlineGroup = extractNodeGroupSvg(iconOut.svg, 'MatchInline');
  const inlineChip = inlineGroup.match(/<rect class="chip" x="([0-9.-]+)" y="([0-9.-]+)" width="28" height="28" rx="7"\/>/);
  assert.ok(inlineChip, 'matched inline fa: token should render a 28x28 chip');
  const [ix, iy] = chipCenter(inlineChip);
  const expectedDbIcon = icon('database', ix, iy, '', (s) => s);
  assert.ok(inlineGroup.includes(expectedDbIcon), 'matched inline fa: token must contain Orbit database icon path');
  assert.ok(inlineGroup.includes('>Primary DB</text>'));

  // 3. Playground row of all 10 Orbit icons renders each mapped icon on one horizontal row in TD
  const orbitSample = ICONS_IMAGES_ANIMATION_SAMPLES.find((s) => s.id === 'media-orbit-icons');
  assert.ok(orbitSample);
  const orbitLaid = layoutFlowchart(parseFlowchart(orbitSample.source));
  assert.equal(orbitLaid.nodes.length, 10);
  const rowY = orbitLaid.nodes[0].y;
  for (let i = 1; i < orbitLaid.nodes.length; i++) {
    assert.ok(Math.abs(orbitLaid.nodes[i].y - rowY) < 0.5, 'all 10 Orbit icon nodes should sit on one row');
    assert.ok(orbitLaid.nodes[i].x > orbitLaid.nodes[i - 1].x, 'row nodes should progress left to right');
  }
  const orbitSvg = renderFlowchartSvg(orbitSample.source).svg;
  const renderedIcons = new Set();
  for (const ln of orbitLaid.nodes) {
    const name = ln.node.media?.icon;
    assert.ok(name && ICON_NAMES.includes(name));
    renderedIcons.add(name);
    const g = extractNodeGroupSvg(orbitSvg, ln.node.id);
    const chip = g.match(/<rect class="chip" x="([0-9.-]+)" y="([0-9.-]+)" width="28" height="28" rx="7"\/>/);
    assert.ok(chip, `icon row node ${ln.node.id} should render a chip`);
    const [cx, cy] = chipCenter(chip);
    const expected = icon(name, cx, cy, '', (s) => s);
    assert.ok(g.includes(expected), `icon row node ${ln.node.id} must include Orbit "${name}" icon path`);
    assert.ok(g.includes(`>${name}</text>`));
  }
  assert.equal(renderedIcons.size, ICON_NAMES.length);

  // 4. Image shapes: framed placeholder at requested w x h, ZERO http/URL/image tag in SVG
  const imgSrc = `flowchart TD
    Pic1@{ img: "https://evil.example.com/secret.png?token=123", label: "Diagram Preview", w: 120, h: 72, pos: "b", constraint: "on" }
    Pic2@{ img: "http://another.example/pic.jpg", label: "Top Caption", w: 96, h: 54, pos: "t", constraint: "off" }
    Pic3@{ img: "https://no-label.example/a.webp", h: 60, constraint: "on" }
    Pic1 --> Pic2 --> Pic3`;
  const imgOut = renderFlowchartSvg(imgSrc);
  assert.ok(!/http/i.test(imgOut.svg), 'image placeholder SVG must contain no "http" substring');
  assert.ok(!/evil\.example\.com|secret\.png|another\.example|no-label\.example/i.test(imgOut.svg));
  assert.ok(!/<image\b|href=/i.test(imgOut.svg), 'must never emit SVG <image> or href');
  assert.ok(imgOut.svg.includes('fc-img-frame'));
  assert.ok(imgOut.svg.includes('width="120" height="72"'));
  assert.ok(imgOut.svg.includes('width="96" height="54"'));
  assert.ok(imgOut.svg.includes('Diagram Preview'));
  assert.ok(imgOut.svg.includes('Top Caption'));

  // 5. Animation & step numbers: static edges, no motion, step number shown on edge label pill
  const animSrc = `---
config:
  flowchart:
    stepNumbers: true
    stepDuration: 800
---
flowchart LR
  A[Start] e1@-->|prepare| B[Run]
  B e2@--> C[Finish]
  C e3@-->|done| D([End])
  e1@{ animate: true, step: 1 }
  e2@{ animation: fast, step: 2 }
  e3@{ animation: slow }`;
  const animParsed = parseFlowchart(animSrc);
  assert.equal(animParsed.config.stepNumbers, true);
  assert.equal(animParsed.config.stepDuration, 800);
  assert.equal(animParsed.edges[0].animate, true);
  assert.equal(animParsed.edges[0].step, 1);
  assert.equal(animParsed.edges[1].animation, 'fast');
  assert.equal(animParsed.edges[1].step, 2);
  assert.equal(animParsed.edges[2].animation, 'slow');
  assert.equal(animParsed.edges[2].step, null);

  const animOut = renderFlowchartSvg(animSrc);
  assert.ok(animOut.svg.includes('data-step="1"'));
  assert.ok(animOut.svg.includes('data-step="2"'));
  assert.ok(animOut.svg.includes('fc-step-badge'));
  assert.ok(animOut.svg.includes('fc-step-num'));
  assert.ok(!/<animate|@keyframes|animation:/i.test(animOut.svg), 'edges must be static with no motion');

  // 6. All Icons, images and animation playground samples pass geometric invariants in all 5 directions
  for (const sample of ICONS_IMAGES_ANIMATION_SAMPLES) {
    for (const dir of ALL_DIRECTIONS) {
      const redirected = rewriteHeaderDirection(sample.source, dir);
      const parsed = parseFlowchart(redirected);
      const laid = layoutFlowchart(parsed);
      assertLayoutInvariants(laid, `${sample.id} (${dir})`);
      const out = renderFlowchartSvg(redirected);
      assert.ok(!/<animate|@keyframes|animation:/i.test(out.svg), `${sample.id} (${dir}) must contain no motion`);
      assert.ok(!/\b(?:fa|fab|fas|far|fal|fad|fak):/i.test(out.svg), `${sample.id} (${dir}) must not emit fa: tokens`);
      for (const ln of laid.nodes) {
        assertTextInsideShape(ln, `${sample.id} (${dir}) node ${ln.node.id}`);
        if (ln.node.shape === 'icon' && ln.node.media?.icon && ln.textBox) {
          const g = extractNodeGroupSvg(out.svg, ln.node.id);
          const chip = g.match(/<rect class="chip" x="([0-9.-]+)" y="([0-9.-]+)" width="28" height="28"/);
          assert.ok(chip, `${sample.id} (${dir}) node ${ln.node.id} missing chip`);
          const chipRect = { x: Number(chip[1]), y: Number(chip[2]), width: 28, height: 28 };
          assert.ok(
            chipRect.x >= ln.x - 0.1 &&
              chipRect.x + chipRect.width <= ln.x + ln.width + 0.1 &&
              chipRect.y >= ln.y - 0.1 &&
              chipRect.y + chipRect.height <= ln.y + ln.height + 0.1,
            `${sample.id} (${dir}) node ${ln.node.id}: chip outside node bounds`
          );
          assert.ok(!rectsOverlap(chipRect, ln.textBox), `${sample.id} (${dir}) node ${ln.node.id}: chip overlaps text`);
        }
      }
      if (sample.id === 'media-images') {
        assert.ok(!/http/i.test(out.svg), `media-images (${dir}) SVG must contain no http`);
      }
    }
  }

  // 7. No <animate anywhere across all valid gallery, named-shape, and acceptance chart outputs
  for (const src of [
    NICKS_CHART,
    ...SAMPLES.filter((s) => !s.expectError).flatMap((s) =>
      s.multiDirection ? s.multiDirection.map((m) => m.source) : [s.source]
    ),
    ...NAMED_SHAPES_SAMPLES.map((s) => s.source),
  ]) {
    assert.ok(!/<animate/i.test(renderFlowchartSvg(src).svg), 'no flowchart output may contain <animate');
  }
});

test('enforces flowchart input limits with plain-words errors and works from the shared bundle', () => {
  assert.ok(Object.isFrozen(DEFAULT_FLOWCHART_LIMITS));
  assert.ok(DEFAULT_FLOWCHART_LIMITS.maxBytes > 0);
  assert.ok(DEFAULT_FLOWCHART_LIMITS.maxNodes > 0);
  assert.ok(DEFAULT_FLOWCHART_LIMITS.maxEdges > 0);
  assert.ok(DEFAULT_FLOWCHART_LIMITS.maxSubgraphDepth > 0);

  const utf8Src = 'flowchart TD\n  A[Café] --> B[Done]\n';
  assert.throws(() => parseFlowchart(utf8Src, { maxBytes: utf8Src.length }), /byte limit/);
  assert.throws(() => renderFlowchartSvg(utf8Src, { maxBytes: 10 }), /byte limit/);
  assert.throws(() => parseFlowchart(utf8Src, { maxLines: 2 }), /line limit/);
  assert.throws(() => parseFlowchart('flowchart TD\n  A --> B --> C\n', { maxNodes: 2 }), /2-node limit/);
  assert.throws(() => renderFlowchartSvg('flowchart TD\n  A --> B --> C\n', { maxEdges: 1 }), /1-edge limit/);

  const siblingSubgraphs = [
    'flowchart TD',
    '  subgraph s1 [First]',
    '    A[One]',
    '  end',
    '  subgraph s2 [Second]',
    '    B[Two]',
    '  end',
  ].join('\n');
  assert.equal(parseFlowchart(siblingSubgraphs, { maxSubgraphDepth: 1 }).subgraphs.length, 2);
  assert.throws(() => parseFlowchart(siblingSubgraphs, { maxSubgraphs: 1 }), /1-subgraph limit/);

  const nestedSubgraphs = [
    'flowchart TD',
    '  subgraph outer [Outer]',
    '    subgraph mid [Middle]',
    '      subgraph inner [Inner]',
    '        A[Deep]',
    '      end',
    '    end',
    '  end',
  ].join('\n');
  assert.equal(parseFlowchart(nestedSubgraphs, { maxSubgraphDepth: 3 }).subgraphs.length, 3);
  assert.throws(
    () => parseFlowchart(nestedSubgraphs, { maxSubgraphDepth: 2 }),
    /Line 4: Subgraph nesting exceeds the 2-level limit\./
  );
  assert.throws(
    () => renderFlowchartSvg(nestedSubgraphs, { maxSubgraphDepth: 2 }),
    /Subgraph nesting exceeds the 2-level limit\./
  );

  // Shared browser bundle exposes parseFlowchart, renderFlowchartSvg, and FLOWCHART_LIMITS
  const bundle = readFileSync(new URL('../../../docs/sequence-diagram.js', import.meta.url), 'utf8');
  const sandbox = { TextEncoder };
  vm.runInNewContext(bundle, sandbox);
  const api = sandbox.OrbitSequenceDiagram;
  assert.equal(typeof api.parseFlowchart, 'function');
  assert.equal(typeof api.renderFlowchartSvg, 'function');
  assert.deepEqual({ ...api.FLOWCHART_LIMITS }, DEFAULT_FLOWCHART_LIMITS);
  assert.equal(api.parseFlowchart(utf8Src).nodes.length, 2);
  assert.match(api.renderFlowchartSvg(utf8Src).svg, /<svg class="fc-svg"/);
  assert.throws(() => api.renderFlowchartSvg(nestedSubgraphs, { maxSubgraphDepth: 2 }), /2-level limit/);
});

test('buildRoundedArrowheadPath builds an exact equilateral triangle with equal arcs touching tip', () => {
  const dirs = [
    { name: 'right', x: 1, y: 0 },
    { name: 'left', x: -1, y: 0 },
    { name: 'down', x: 0, y: 1 },
    { name: 'up', x: 0, y: -1 },
    { name: '30deg', x: Math.cos(Math.PI / 6), y: Math.sin(Math.PI / 6) },
    { name: 'unnormalized', x: 12, y: -5 },
  ];
  const tip = { x: 123.4, y: 56.7 };
  assert.equal(DEFAULT_ARROWHEAD_SIDE, 10);
  assert.equal(DEFAULT_ARROWHEAD_RADIUS, 1.5);

  for (const radius of [1, 1.5, 2]) {
    for (const dir of dirs) {
      const len = Math.hypot(dir.x, dir.y);
      const ux = dir.x / len;
      const uy = dir.y / len;
      const d = buildRoundedArrowheadPath(tip, dir, 10, radius);
      const parsed = parseRoundedArrowhead(d);

      for (let i = 0; i < 3; i++) {
        assert.ok(
          Math.abs(parsed.sideLengths[i] - 10) <= 0.01,
          `${dir.name} r=${radius}: side ${i} = ${parsed.sideLengths[i]}`
        );
        assert.ok(
          Math.abs(parsed.angles[i] - 60) <= 0.1,
          `${dir.name} r=${radius}: angle ${i} = ${parsed.angles[i]}`
        );
        assert.ok(
          Math.abs(parsed.arcs[i].r - radius) <= 1e-3,
          `${dir.name} r=${radius}: arc ${i} radius = ${parsed.arcs[i].r}`
        );
      }

      // Centre line lies on the tip's axis; tip arc center sits at tip - r*u, extreme point at tip.
      const cx = (parsed.vertices[0].x + parsed.vertices[1].x + parsed.vertices[2].x) / 3;
      const cy = (parsed.vertices[0].y + parsed.vertices[1].y + parsed.vertices[2].y) / 3;
      assert.ok(Math.abs((cx - tip.x) * -uy + (cy - tip.y) * ux) <= 1e-3, `${dir.name} r=${radius}: centroid off axis`);

      const tipArc = parsed.arcs[0];
      const exactExtreme = { x: tipArc.center.x + ux * tipArc.r, y: tipArc.center.y + uy * tipArc.r };
      assert.ok(
        Math.hypot(exactExtreme.x - tip.x, exactExtreme.y - tip.y) <= 1e-3,
        `${dir.name} r=${radius}: extreme (${exactExtreme.x},${exactExtreme.y}) != tip (${tip.x},${tip.y})`
      );
      for (const p of parsed.outline) {
        assert.ok((p.x - tip.x) * ux + (p.y - tip.y) * uy <= 1e-3, `${dir.name} r=${radius}: outline overshoots tip`);
      }
    }
  }
});

test('flowchart heads touch outer border stroke within 0.1 and render above nodes across Nick chart and all gallery samples', () => {
  const allSamples = [
    ...SAMPLES,
    ...NAMED_SHAPES_SAMPLES,
    ...ICONS_IMAGES_ANIMATION_SAMPLES,
  ].filter((s) => !s.expectError);

  const sampleSources = allSamples.flatMap((s) =>
    s.multiDirection
      ? s.multiDirection.map((m, i) => ({ id: `${s.id}[${i}]`, source: m.source, fixedDir: true }))
      : [{ id: s.id, source: s.source, fixedDir: false }]
  );

  for (const dir of ALL_DIRECTIONS) {
    const src = NICKS_CHART.replace(/^flowchart\s+\S+/m, `flowchart ${dir}`);
    for (const decisionStyle of ['card', 'diamond']) {
      const laid = layoutFlowchart(parseFlowchart(src), { decisionStyle });
      for (const edgeStyle of ['orthogonal', 'curved']) {
        for (const nodeStyle of ['elevated', 'flat']) {
          for (const radius of [1, 1.5, 2]) {
            const rendered = renderFlowchartSvg(src, { decisionStyle, edgeStyle, nodeStyle, arrowheadRadius: radius });
            assert.equal(rendered.width, laid.width);
            assert.equal(rendered.height, laid.height);
            assertRenderedArrowheads(
              rendered.svg,
              laid,
              radius,
              `NICKS_CHART (${dir}, ${decisionStyle}, ${edgeStyle}, ${nodeStyle}, r=${radius})`,
              undefined,
              nodeStyle
            );
          }
        }
      }
    }
  }

  for (const sample of sampleSources) {
    const dirs = sample.fixedDir ? [null] : ALL_DIRECTIONS;
    for (const dir of dirs) {
      const src = dir ? sample.source.replace(/^(\s*(?:flowchart|graph)\s+)\S+/m, `$1${dir}`) : sample.source;
      for (const decisionStyle of ['card', 'diamond']) {
        const laid = layoutFlowchart(parseFlowchart(src), { decisionStyle });
        for (const edgeStyle of ['orthogonal', 'curved']) {
          for (const nodeStyle of ['elevated', 'flat']) {
            const rendered = renderFlowchartSvg(src, { decisionStyle, edgeStyle, nodeStyle });
            assert.equal(rendered.width, laid.width);
            assert.equal(rendered.height, laid.height);
            assertRenderedArrowheads(
              rendered.svg,
              laid,
              DEFAULT_ARROWHEAD_RADIUS,
              `${sample.id} (${dir ?? 'fixed'}, ${decisionStyle}, ${edgeStyle}, ${nodeStyle})`,
              undefined,
              nodeStyle
            );
          }
        }
      }
    }
  }

  // Two-headed (arrow, circle, cross), self-loop, curved, thick, dotted, and open edges.
  const mixed = [
    'flowchart LR',
    '  A[Alpha] <--> B[Beta]',
    '  B --> B',
    '  A ==> C[Thick]',
    '  B -.-> D[Dotted]',
    '  A --o E[Circle]',
    '  A --x F[Cross]',
    '  A o--o H[TwoCirc]',
    '  A x--x I[TwoCross]',
    '  A --- G[Open]',
  ].join('\n');
  for (const dir of ALL_DIRECTIONS) {
    const src = mixed.replace('flowchart LR', `flowchart ${dir}`);
    const laidMixed = layoutFlowchart(parseFlowchart(src));
    for (const edgeStyle of ['orthogonal', 'curved']) {
      for (const nodeStyle of ['elevated', 'flat']) {
        for (const radius of [1, 1.5, 2]) {
          const { svg } = renderFlowchartSvg(src, { edgeStyle, nodeStyle, arrowheadRadius: radius });
          assertRenderedArrowheads(svg, laidMixed, radius, `mixed (${dir}, ${edgeStyle}, ${nodeStyle}, r=${radius})`, undefined, nodeStyle);
          assert.ok(svg.includes('<circle class="fc-head-circle"'), 'circle head kept');
          assert.ok(svg.includes('<path class="fc-head-cross"'), 'cross head kept');
        }
      }
    }
  }
});

test('flowchart outward offset covers every target kind, diamond vertices, diagonal circle entry, and matches CSS', () => {
  const css = readFileSync(new URL('../src/flowchart.css', import.meta.url), 'utf8');
  assert.match(css, /\.flow \.fc-shape\s*\{[^}]*stroke-width:\s*1\s*;[^}]*stroke-linejoin:\s*round\s*;/s);
  assert.match(css, /\.flow \.fc-svg\.fc-flat \.fc-shape\s*\{[^}]*stroke-width:\s*1\.25\s*;/s);
  assert.match(css, /\.flow \.fc-sg\s*\{[^}]*stroke-width:\s*1\s*;/s);
  assert.match(css, /\.flow \.fc-brace\s*\{[^}]*stroke-width:\s*1\.5\s*;/s);
  assert.match(css, /\.flow \.fc-head-circle\s*\{[^}]*stroke-width:\s*1\.6\s*;/s);
  assert.match(css, /\.flow \.fc-head-cross\s*\{[^}]*stroke-width:\s*1\.8\s*;\s*stroke-linecap:\s*round\s*;/s);

  // Neutral, toned, decision card, diamond, circles, fork/join, named shapes, collapsed & open subgraphs.
  const kinds = [
    'flowchart TD',
    '  classDef hi fill:#e0f2fe,stroke:#0284c7',
    '  N[Neutral] --> T[Toned]:::hi',
    '  T --> DC{Decision?}',
    '  DC -->|yes| C((Circle))',
    '  DC -->|no| ST@{ shape: f-circ, label: "" }',
    '  T --> EN@{ shape: fr-circ, label: "" }',
    '  T --> FK@{ shape: fork, label: "" }',
    '  C --> HX{{Hex}}',
    '  C --> EL(-Ellipse-)',
    '  C --> CY[(Cyl)]',
    '  C --> TR@{ shape: tri, label: "Tri" }',
    '  C --> AS@{ shape: asymmetric, label: "Flag" }',
    '  C --> DS@{ shape: datastore, label: "Store" }',
    '  DS <--> N',
    '  C --> BR@{ shape: braces, label: "Note" }',
    '  C --> TX@{ shape: text, label: "Plain" }',
    '  N <--> sgOpen',
    '  subgraph sgOpen ["Open Frame"]',
    '    O1[Inside]',
    '  end',
    '  N <--> sgCol',
    '  subgraph sgCol ["Collapsed Frame"]',
    '    K1[Hidden]',
    '  end',
    '  sgCol@{ view: collapsed }',
  ].join('\n');
  for (const decisionStyle of ['card', 'diamond']) {
    for (const dir of ALL_DIRECTIONS) {
      const src = kinds.replace('flowchart TD', `flowchart ${dir}`);
      const laid = layoutFlowchart(parseFlowchart(src), { decisionStyle });
      for (const nodeStyle of ['elevated', 'flat']) {
        const { svg } = renderFlowchartSvg(src, { decisionStyle, nodeStyle });
        assertRenderedArrowheads(svg, laid, DEFAULT_ARROWHEAD_RADIUS, `kinds (${dir}, ${decisionStyle}, ${nodeStyle})`, undefined, nodeStyle);
      }
    }
  }

  // Open subgraph stays 1px in flat mode; collapsed subgraph scales to 1.25px in flat mode.
  const openSg = { box: { x: 0, y: 0, width: 100, height: 80 }, shape: 'subgraph', collapsed: false };
  const colSg = { box: { x: 0, y: 0, width: 100, height: 48 }, shape: 'subgraph', collapsed: true };
  assert.equal(targetBorderStrokeWidth(openSg, { x: 0, y: 40 }, 'flat'), 1);
  assert.equal(targetBorderStrokeWidth(colSg, { x: 0, y: 24 }, 'elevated'), 1);
  assert.equal(targetBorderStrokeWidth(colSg, { x: 0, y: 24 }, 'flat'), 1.25);

  // Diamond vertex (stroke-linejoin: round -> circular join of radius halfStroke) vs sloped edge (halfStroke / cos(45°)).
  const diamond = { box: { x: 0, y: 0, width: 34, height: 34 }, shape: 'diamond', linesCount: 0 };
  assert.ok(Math.abs(edgeTargetOutwardOffset(diamond, { x: 17, y: 0 }, { x: 0, y: 1 }, 'elevated') - 0.5) < 1e-6);
  assert.ok(Math.abs(edgeTargetOutwardOffset(diamond, { x: 17, y: 0 }, { x: 0, y: 1 }, 'flat') - 0.625) < 1e-6);
  assert.ok(Math.abs(edgeTargetOutwardOffset(diamond, { x: 7, y: 10 }, { x: 0, y: 1 }, 'elevated') - 0.5 * Math.SQRT2) < 1e-6);
  assert.ok(Math.abs(edgeTargetOutwardOffset(diamond, { x: 7, y: 10 }, { x: 0, y: 1 }, 'flat') - 0.625 * Math.SQRT2) < 1e-6);
  // Near-vertex point transitions smoothly onto the round join arc centered at (17, 0).
  const nearOff = edgeTargetOutwardOffset(diamond, { x: 16.9, y: 0.1 }, { x: 0, y: 1 }, 'elevated');
  assert.ok(Math.abs(Math.hypot(16.9 - 17, 0.1 - nearOff - 0) - 0.5) < 1e-6);

  // Diagonal entry into a circle (30° off normal and 45° arrow direction).
  const circle = { box: { x: 0, y: 0, width: 28, height: 28 }, shape: 'fr-circ', linesCount: 0 };
  const cTip = { x: 14 - 7, y: 14 - Math.sqrt(14 * 14 - 49) };
  for (const [dir, nodeStyle, expectedR] of [
    [{ x: 0, y: 1 }, 'elevated', 14.5],
    [{ x: 0, y: 1 }, 'flat', 14.625],
    [{ x: 1, y: 1 }, 'elevated', 14.5],
    [{ x: -0.5, y: 1 }, 'elevated', 14.5],
  ]) {
    const off = edgeTargetOutwardOffset(circle, cTip, dir, nodeStyle);
    const len = Math.hypot(dir.x, dir.y);
    const placed = { x: cTip.x - (dir.x / len) * off, y: cTip.y - (dir.y / len) * off };
    assert.ok(Math.abs(Math.hypot(placed.x - 14, placed.y - 14) - expectedR) < 1e-6, `circle ${nodeStyle} diag r mismatch`);
  }

  // Two-headed diagonal entry into a large circle + open datastore right side + brace/text.
  const ds = { box: { x: 10, y: 20, width: 100, height: 40 }, shape: 'datastore', linesCount: 1 };
  assert.equal(targetBorderStrokeWidth(ds, { x: 10, y: 40 }, 'elevated'), 1);
  assert.equal(targetBorderStrokeWidth(ds, { x: 110, y: 40 }, 'elevated'), 0);
  const br = { box: { x: 10, y: 20, width: 100, height: 40 }, shape: 'brace', linesCount: 1 };
  assert.equal(targetBorderStrokeWidth(br, { x: 10, y: 40 }, 'elevated'), 1.5);
  assert.equal(targetBorderStrokeWidth(br, { x: 110, y: 40 }, 'elevated'), 0);
  const tx = { box: { x: 10, y: 20, width: 100, height: 40 }, shape: 'text', linesCount: 1 };
  assert.equal(targetBorderStrokeWidth(tx, { x: 10, y: 40 }, 'flat'), 0);
});
