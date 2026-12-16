import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import vm from 'node:vm';
import { checkTargets } from '../build.mjs';
import {
  CIRCLE_HEAD_OUTER_RADIUS,
  CROSS_HEAD_HALF,
  CROSS_HEAD_STROKE_WIDTH,
  DEFAULT_ARROWHEAD_RADIUS,
  DEFAULT_ARROWHEAD_SIDE,
  OPEN_HEAD_STROKE_WIDTH,
  buildCrossHeadPath,
  buildOpenArrowheadPath,
  buildRoundedArrowheadPath,
  circleHeadCenter,
  fmtArrow,
} from '../src/arrows.ts';
import { layoutFlowchart } from '../src/flowchart-layout.ts';
import { parseFlowchart } from '../src/flowchart-parser.ts';
import { renderFlowchartSvg } from '../src/flowchart-renderer.ts';
import { renderSequenceDiagramSvg } from '../src/index.ts';
import { layoutStateDiagram } from '../src/state-layout.ts';
import { parseStateDiagram } from '../src/state-parser.ts';
import { renderStateDiagramSvg } from '../src/state-renderer.ts';

const root = new URL('../../../', import.meta.url);
const read = (file) => readFileSync(new URL(file, root), 'utf8');
const sandbox = { TextEncoder };
vm.runInNewContext(read('docs/sequence-diagram.js'), sandbox);
const api = sandbox.OrbitSequenceDiagram;
const count = (svg, needle) => svg.split(needle).length - 1;

test('committed assets match the sources and checks never repair bad copies', (t) => {
  assert.deepEqual(checkTargets(), []);
  const dir = mkdtempSync(join(tmpdir(), 'sequence-diagram-'));
  t.after(() => rmSync(dir, { recursive: true }));
  mkdirSync(join(dir, 'docs'));
  const css = join(dir, 'docs/flow.css');
  writeFileSync(css, 'stale');
  assert.deepEqual(checkTargets(dir), ['docs/sequence-diagram.js is missing', 'docs/flow.css is stale']);
  assert.deepEqual(readdirSync(join(dir, 'docs')), ['flow.css']);
  assert.equal(readFileSync(css, 'utf8'), 'stale');
});

for (const site of ['docs', 'conn/docs']) {
  test(`every ${site} source preserves its notes, messages and arrow styles`, (t) => {
    const dir = `${site}/flows/`;
    const files = readdirSync(new URL(dir, root), { recursive: true }).filter((p) => p.endsWith('.mmd'));
    assert.ok(files.length);
    let total = 0;
    for (const file of files) {
      const src = read(dir + file);
      const { svg, steps, lanes } = api.renderSvg(src);
      assert.equal(count(svg, 'class="glyph-t"'), lanes.filter((lane) => !lane.icon).length, file);
      assert.equal(svg, renderSequenceDiagramSvg(src).svg, file);
      assert.doesNotMatch(svg, /NaN|Infinity|undefined/, file);
      const rows = src.split(/\r?\n/).map((s) => s.trim()).filter((s) => /^(Note over |\w+\s*-)/.test(s));
      assert.equal(steps.length, rows.length, file);
      assert.equal(count(svg, '<g class="step"'), rows.length, file);
      assert.equal(count(svg, 'class="fc-head-arrow"'), rows.filter((s) => /^\w+\s*--?>>/.test(s)).length, file);
      assert.equal(count(svg, 'class="fc-head-cross"'), rows.filter((s) => /^\w+\s*--?x/.test(s)).length, file);
      assert.equal(count(svg, 'class="fc-head-open"'), rows.filter((s) => /^\w+\s*--?\)/.test(s)).length, file);
      assert.equal(count(svg, ' ret"'), rows.filter((s) => /^\w+\s*--/.test(s)).length, file);
      for (const [i, row] of rows.entries()) {
        const label = row.slice(row.indexOf(':') + 1).trim().replaceAll('<br/>', '\n')
          .replaceAll('&lt;', '<').replaceAll('&gt;', '>').replaceAll('&amp;', '&');
        const { main, detail } = steps[i];
        assert.equal(detail === null ? main : main + '\n' + detail, label, file);
      }
      total += steps.length;
    }
    t.diagnostic(`${files.length} sources, ${total} steps`);
  });
}

test('remote delegation draws two self-loops, a follower loop and five activations', () => {
  const { svg, steps } = api.renderSvg(read('conn/docs/flows/remote-subagent.mmd'));
  assert.equal(steps.length, 15);
  assert.equal(count(svg, 'class="edge loop"'), 2);
  assert.equal(count(svg, '<line class="edge'), 12);
  assert.equal(count(svg, 'class="act"'), 5);
  assert.match(svg, />LOOP<\/text>/);
  assert.match(svg, /Follower waits in 45 s steps/);
});

test('labels, lane metadata and frame text cannot add SVG markup', () => {
  const { svg, steps } = api.renderSvg(`sequenceDiagram
    %% lane A icon=constructor pill=<svg/onload=bad>
    participant A as <script><br/><image/>
    opt </text><script>
    A->>A: &lt;b&gt;&amp;lt;<br/><foreignObject/>
    Note over A: <img/><br/>first<br/>second
    end`);
  assert.doesNotMatch(svg, /<(script|image|foreignObject|img)\b|<svg\//i);
  assert.match(svg, /&lt;SVG\/ONLOAD=BAD&gt;/);
  assert.match(svg, /&lt;b&gt;&amp;lt;/);
  assert.equal(steps[0].main, '<b>&lt;');
  assert.equal(steps[1].detail, 'first\nsecond');
  assert.match(svg, />second<\/text>/);
});

test('invalid input fails before drawing a partial chart', () => {
  const start = 'sequenceDiagram\nparticipant A\n';
  for (const body of ['A->B: bad', 'A->>B: undeclared', 'participant A', 'end', 'else',
    'loop open\nA->>A: x', 'opt x\nand y\nA->>A: x\nend', '%% lane A tone=x"onclick=bad']) {
    assert.throws(() => api.renderSvg(start + body), /Line \d+:|missing its end/, body);
  }
  assert.throws(() => api.renderSvg({}), /source text/);
  assert.throws(() => api.renderSvg(start + '%% lane B tone=blue'), /no declared participant/);
  const src = start + 'Note over A: é';
  assert.throws(() => api.renderSvg(src, { maxBytes: src.length }), /byte limit/);
  assert.throws(() => api.renderSvg(src, { maxLines: 2 }), /line limit/);
  assert.throws(() => api.renderSvg(src, { maxParticipants: 0 }), /participant limit/);
  assert.throws(() => api.renderSvg(src, { maxSteps: 0 }), /step limit/);
});

test('sequence, flowchart, and state renderers emit exact shared head paths from src/arrows.ts', () => {
  // Sequence: 2 lanes -> W=900, P=14, LW=436, cx(1)=668; bare lifeline tip = 662, bar tip = 662.5.
  const seqBare = renderSequenceDiagramSvg('sequenceDiagram\nparticipant A\nparticipant B\nA->>B: c\nA-)B: a\nA-xB: f\n').svg;
  const seqBar = renderSequenceDiagramSvg('sequenceDiagram\nparticipant A\nparticipant B\nA->>B: c\nB-->>A: r\n').svg;
  const seqLaneB = [...seqBare.matchAll(/<line class="life" x1="([\d.-]+)"/g)].map((m) => Number(m[1]))[1];
  assert.equal(
    seqBare.match(/<path class="fc-head-arrow" d="([^"]+)"/)[1],
    buildRoundedArrowheadPath({ x: seqLaneB - 6, y: 130 }, { x: 1, y: 0 }, DEFAULT_ARROWHEAD_SIDE, DEFAULT_ARROWHEAD_RADIUS)
  );
  assert.equal(
    seqBar.match(/<path class="fc-head-arrow" d="([^"]+)"/)[1],
    buildRoundedArrowheadPath({ x: seqLaneB - 5.5, y: 130 }, { x: 1, y: 0 }, DEFAULT_ARROWHEAD_SIDE, DEFAULT_ARROWHEAD_RADIUS)
  );
  assert.equal(
    seqBare.match(/<path class="fc-head-open" d="([^"]+)"/)[1],
    buildOpenArrowheadPath({ x: seqLaneB - 6, y: 170 }, { x: 1, y: 0 }, DEFAULT_ARROWHEAD_SIDE, OPEN_HEAD_STROKE_WIDTH)
  );
  assert.equal(
    seqBare.match(/<path class="fc-head-cross" d="([^"]+)"/)[1],
    buildCrossHeadPath({ x: seqLaneB - 6, y: 210 }, { x: 1, y: 0 }, CROSS_HEAD_HALF, CROSS_HEAD_STROKE_WIDTH)
  );

  // Flowchart: filled, cross, and circle heads match arrows.ts at exact outer border tip.
  const fcSrc = 'flowchart LR\n  A[A] --> B[B]\n  C[C] --x D[D]\n  E[E] --o F[F]\n';
  const fcLaid = layoutFlowchart(parseFlowchart(fcSrc));
  const fcSvg = renderFlowchartSvg(fcSrc).svg;
  const fcTip = (id) => {
    const raw = fcLaid.edges.find((e) => e.edge.to === id).points.at(-1);
    return { x: raw.x - 0.5, y: raw.y };
  };
  assert.equal(
    fcSvg.match(/<path class="fc-head-arrow"[^>]* d="([^"]+)"/)[1],
    buildRoundedArrowheadPath(fcTip('B'), { x: 1, y: 0 }, DEFAULT_ARROWHEAD_SIDE, DEFAULT_ARROWHEAD_RADIUS)
  );
  assert.equal(
    fcSvg.match(/<path class="fc-head-cross"[^>]* d="([^"]+)"/)[1],
    buildCrossHeadPath(fcTip('D'), { x: 1, y: 0 }, CROSS_HEAD_HALF, CROSS_HEAD_STROKE_WIDTH)
  );
  const circMatch = fcSvg.match(/<circle class="fc-head-circle"[^>]* cx="([\d.-]+)" cy="([\d.-]+)" r="([\d.-]+)"/);
  assert.ok(circMatch);
  const center = circleHeadCenter(fcTip('F'), { x: 1, y: 0 });
  assert.equal(circMatch[1], fmtArrow(center.x));
  assert.equal(circMatch[2], fmtArrow(center.y));
  assert.equal(Number(circMatch[3]) + 0.8, CIRCLE_HEAD_OUTER_RADIUS);

  // State: filled head matches arrows.ts at exact outer border tip.
  const stSrc = 'stateDiagram-v2\n  direction LR\n  Idle --> Active\n';
  const stLaid = layoutStateDiagram(parseStateDiagram(stSrc));
  const stSvg = renderStateDiagramSvg(stSrc).svg;
  const stRaw = stLaid.flowchart.edges[0].points.at(-1);
  assert.equal(
    stSvg.match(/<path class="fc-head-arrow"[^>]* d="([^"]+)"/)[1],
    buildRoundedArrowheadPath({ x: stRaw.x - 0.5, y: stRaw.y }, { x: 1, y: 0 }, DEFAULT_ARROWHEAD_SIDE, DEFAULT_ARROWHEAD_RADIUS)
  );
});

test('no renderer or helper outside src/arrows.ts constructs an arrowhead path or polygon', () => {
  const srcDir = new URL('../src/', import.meta.url);
  for (const file of readdirSync(srcDir).filter((f) => f.endsWith('.ts') && f !== 'arrows.ts')) {
    const text = readFileSync(new URL(file, srcDir), 'utf8');
    assert.doesNotMatch(text, /fc-head-(?:arrow|open|cross|circle)|class="(?:x|open)"|<marker\b/, file);
    if (file !== 'flowchart-shapes.ts') {
      assert.doesNotMatch(text, /<polygon\b/, file);
    }
    if (file.endsWith('renderer.ts')) {
      for (const m of text.matchAll(/<path\b[^>]*>/g)) {
        assert.match(m[0], /class="(?:edge loop|fc-edge|st-note-link|\$\{cls\})/, `${file}: unexpected path ${m[0]}`);
      }
    }
  }
});
