import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { parseFlowchart } from '../src/flowchart-parser.ts';
import { layoutFlowchart } from '../src/flowchart-layout.ts';
import { renderFlowchartSvg } from '../src/flowchart-renderer.ts';
import { renderSequenceDiagramSvg } from '../src/index.ts';
import { NICKS_CHART, SAMPLES } from '../playground/samples.js';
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

  // 4. Every subgraph frame contains all of its direct nodes and child subgraphs.
  const nodeMap = new Map(laid.nodes.map((n) => [n.node.id, n]));
  const sgMap = new Map(laid.subgraphs.map((s) => [s.subgraph.id, s]));
  for (const ls of laid.subgraphs) {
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
  assert.throws(() => renderFlowchartSvg('flowchart TD\n  A @{ shape: rect }'), /Line 2:.*Mermaid v11/i);
  assert.throws(() => renderFlowchartSvg('flowchart TD\n  A e1@--> B'), /Line 2:.*Named edge IDs/i);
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
