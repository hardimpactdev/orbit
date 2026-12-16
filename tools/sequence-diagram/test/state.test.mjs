import assert from 'node:assert/strict';
import test from 'node:test';

import { DEFAULT_STATE_LIMITS, parseStateDiagram } from '../src/state-parser.ts';
import { layoutStateDiagram } from '../src/state-layout.ts';
import { renderLaidOutStateDiagram, renderStateDiagramSvg } from '../src/state-renderer.ts';
import { renderFlowchartSvg } from '../src/flowchart-renderer.ts';
import { renderSequenceDiagramSvg } from '../src/index.ts';
import { STATE_EXAMPLE, STATE_EXAMPLE_LR, STATE_GALLERY, detectDiagramType } from '../playground/state-samples.js';
import { assertRenderedArrowheads } from './arrowhead-check.mjs';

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

function withTopDirection(src, dir) {
  const lines = src.replaceAll('\r\n', '\n').split('\n');
  let i = 0;
  if (lines[0]?.trim() === '---') {
    i = 1;
    while (i < lines.length && lines[i].trim() !== '---') i++;
    i++;
  }
  while (i < lines.length) {
    const t = lines[i].trim();
    if (/^stateDiagram(?:-v2)?$/.test(t)) {
      const next = lines[i + 1]?.trim() ?? '';
      if (/^direction\s+(?:TB|TD|BT|LR|RL)$/i.test(next)) {
        lines[i + 1] = `  direction ${dir}`;
      } else {
        lines.splice(i + 1, 0, `  direction ${dir}`);
      }
      break;
    }
    i++;
  }
  return lines.join('\n');
}

function assertStateLayoutInvariants(laidState, context) {
  const laid = laidState.flowchart;
  assert.ok(Number.isFinite(laid.width) && laid.width > 0, `${context}: positive finite width`);
  assert.ok(Number.isFinite(laid.height) && laid.height > 0, `${context}: positive finite height`);

  // 1. No two node boxes overlap; all nodes stay within canvas bounds; text fits inside shape.
  for (let i = 0; i < laid.nodes.length; i++) {
    const a = laid.nodes[i];
    assert.ok(
      a.x >= -0.5 && a.y >= -0.5 && a.x + a.width <= laid.width + 0.5 && a.y + a.height <= laid.height + 0.5,
      `${context}: node ${a.node.id} stays inside canvas bounds`
    );
    if (a.textBox) {
      assert.ok(
        a.textBox.x >= a.x - 0.5 &&
          a.textBox.y >= a.y - 0.5 &&
          a.textBox.x + a.textBox.width <= a.x + a.width + 0.5 &&
          a.textBox.y + a.textBox.height <= a.y + a.height + 0.5,
        `${context}: text of ${a.node.id} fits inside its shape`
      );
    }
    for (let j = i + 1; j < laid.nodes.length; j++) {
      const b = laid.nodes[j];
      assert.equal(
        rectsOverlap(a, b, 0.5),
        false,
        `${context}: nodes ${a.node.id} and ${b.node.id} overlap`
      );
    }
  }

  // 2. No edge label overlaps a node or another edge label, and stays within canvas bounds.
  const labels = laid.edges.filter((e) => e.label).map((e) => e.label);
  for (let i = 0; i < labels.length; i++) {
    const la = labels[i];
    const ra = { x: la.x - la.width / 2, y: la.y - la.height / 2, width: la.width, height: la.height };
    assert.ok(
      ra.x >= -0.5 && ra.y >= -0.5 && ra.x + ra.width <= laid.width + 0.5 && ra.y + ra.height <= laid.height + 0.5,
      `${context}: label "${la.lines.join(' ')}" stays inside canvas bounds`
    );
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

  // 3. No visible edge segment crosses an unrelated node interior, and subgraph endpoints stay attached to their frame border.
  const nodeMap = new Map(laid.nodes.map((n) => [n.node.id, n]));
  const sgMap = new Map(laid.subgraphs.map((s) => [s.subgraph.id, s]));
  const assertOnBoxBorder = (pt, box, msg) => {
    const onX = (Math.abs(pt.x - box.x) <= 1.5 || Math.abs(pt.x - (box.x + box.width)) <= 1.5) &&
      pt.y >= box.y - 1.5 && pt.y <= box.y + box.height + 1.5;
    const onY = (Math.abs(pt.y - box.y) <= 1.5 || Math.abs(pt.y - (box.y + box.height)) <= 1.5) &&
      pt.x >= box.x - 1.5 && pt.x <= box.x + box.width + 1.5;
    assert.ok(onX || onY, msg);
  };
  for (const re of laid.edges) {
    if (re.edge.lineStyle === 'invisible') continue;
    if (re.edge.fromIsSubgraph) {
      assertOnBoxBorder(re.points[0], sgMap.get(re.edge.from), `${context}: edge ${re.edge.from}->${re.edge.to} start detached from composite border`);
    }
    if (re.edge.toIsSubgraph) {
      assertOnBoxBorder(re.points[re.points.length - 1], sgMap.get(re.edge.to), `${context}: edge ${re.edge.from}->${re.edge.to} end detached from composite border`);
    }
    for (let i = 0; i < re.points.length - 1; i++) {
      const p0 = re.points[i];
      const p1 = re.points[i + 1];
      for (const n of laid.nodes) {
        if ((!re.edge.fromIsSubgraph && n.node.id === re.edge.from) || (!re.edge.toIsSubgraph && n.node.id === re.edge.to)) {
          continue;
        }
        assert.equal(
          segmentCrossesRectInterior(p0, p1, n, 1),
          false,
          `${context}: edge ${re.edge.from}->${re.edge.to} seg ${i} crosses node ${n.node.id}`
        );
      }
    }
  }

  // 4. Every composite frame contains all of its direct nodes, child subgraphs, and internal self-loops.
  for (const ls of laid.subgraphs) {
    assert.ok(
      ls.x >= -0.5 && ls.y >= -0.5 && ls.x + ls.width <= laid.width + 0.5 && ls.y + ls.height <= laid.height + 0.5,
      `${context}: frame ${ls.subgraph.id} stays inside canvas bounds`
    );
    for (const nid of ls.subgraph.nodeIds) {
      const n = nodeMap.get(nid);
      assert.ok(n, `${context}: frame ${ls.subgraph.id} references missing node ${nid}`);
      assert.ok(
        n.x >= ls.x - 0.5 &&
          n.y >= ls.y - 0.5 &&
          n.x + n.width <= ls.x + ls.width + 0.5 &&
          n.y + n.height <= ls.y + ls.height + 0.5,
        `${context}: frame ${ls.subgraph.id} does not contain node ${nid}`
      );
    }
    for (const cid of ls.subgraph.childSubgraphIds) {
      const c = sgMap.get(cid);
      assert.ok(c, `${context}: frame ${ls.subgraph.id} references missing child ${cid}`);
      assert.ok(
        c.x >= ls.x - 0.5 &&
          c.y >= ls.y - 0.5 &&
          c.x + c.width <= ls.x + ls.width + 0.5 &&
          c.y + c.height <= ls.y + ls.height + 0.5,
        `${context}: frame ${ls.subgraph.id} does not contain child ${cid}`
      );
    }
  }
  for (const re of laid.edges) {
    if (!re.isSelfLoop || re.edge.fromIsSubgraph) continue;
    const owner = nodeMap.get(re.edge.from);
    if (!owner?.node.subgraphId) continue;
    let cur = owner.node.subgraphId;
    while (cur) {
      const ls = sgMap.get(cur);
      if (!ls) break;
      for (const pt of re.points) {
        assert.ok(
          pt.x >= ls.x - 0.5 && pt.x <= ls.x + ls.width + 0.5 && pt.y >= ls.y - 0.5 && pt.y <= ls.y + ls.height + 0.5,
          `${context}: self-loop on ${owner.node.id} exits frame ${ls.subgraph.id}`
        );
      }
      if (re.label) {
        const lr = { x: re.label.x - re.label.width / 2, y: re.label.y - re.label.height / 2, width: re.label.width, height: re.label.height };
        assert.ok(
          lr.x >= ls.x - 0.5 && lr.x + lr.width <= ls.x + ls.width + 0.5 && lr.y >= ls.y - 0.5 && lr.y + lr.height <= ls.y + ls.height + 0.5,
          `${context}: self-loop label on ${owner.node.id} exits frame ${ls.subgraph.id}`
        );
      }
      cur = ls.subgraph.parentId;
    }
  }

  // 5. Concurrency dividers lie strictly inside their composite frame and cross no node.
  for (const d of laidState.dividers) {
    const ls = sgMap.get(d.compositeId);
    assert.ok(ls, `${context}: divider references missing composite ${d.compositeId}`);
    assert.ok(
      d.x1 >= ls.x - 0.5 && d.x2 <= ls.x + ls.width + 0.5 && d.y1 >= ls.y - 0.5 && d.y2 <= ls.y + ls.height + 0.5,
      `${context}: divider in ${d.compositeId} lies outside frame`
    );
    for (const n of laid.nodes) {
      assert.equal(
        segmentCrossesRectInterior({ x: d.x1, y: d.y1 }, { x: d.x2, y: d.y2 }, n, 1),
        false,
        `${context}: divider in ${d.compositeId} crosses node ${n.node.id}`
      );
    }
  }

  // 6. Notes stay inside canvas, text fits inside note, placed on requested side, no overlap, connector clears nodes.
  for (let i = 0; i < laidState.notes.length; i++) {
    const nt = laidState.notes[i];
    assert.ok(
      nt.x >= -0.5 && nt.y >= -0.5 && nt.x + nt.width <= laid.width + 0.5 && nt.y + nt.height <= laid.height + 0.5,
      `${context}: note ${nt.note.index} stays inside canvas bounds`
    );
    assert.ok(
      nt.textBox.x >= nt.x - 0.5 &&
        nt.textBox.y >= nt.y - 0.5 &&
        nt.textBox.x + nt.textBox.width <= nt.x + nt.width + 0.5 &&
        nt.textBox.y + nt.textBox.height <= nt.y + nt.height + 0.5,
      `${context}: note ${nt.note.index} text fits inside card`
    );
    const target = nt.note.targetIsComposite ? sgMap.get(nt.note.target) : nodeMap.get(nt.note.target);
    assert.ok(target, `${context}: note ${nt.note.index} target ${nt.note.target} exists`);
    if (nt.note.side === 'right') {
      assert.ok(nt.x >= target.x + target.width - 0.5, `${context}: note right of ${nt.note.target} stays to its right`);
    } else {
      assert.ok(nt.x + nt.width <= target.x + 0.5, `${context}: note left of ${nt.note.target} stays to its left`);
    }
    for (const n of laid.nodes) {
      assert.equal(rectsOverlap(nt, n, 0.5), false, `${context}: note overlaps node ${n.node.id}`);
    }
    for (const la of labels) {
      const ra = { x: la.x - la.width / 2, y: la.y - la.height / 2, width: la.width, height: la.height };
      assert.equal(rectsOverlap(nt, ra, 0.5), false, `${context}: note overlaps label "${la.lines.join(' ')}"`);
    }
    for (let j = i + 1; j < laidState.notes.length; j++) {
      assert.equal(rectsOverlap(nt, laidState.notes[j], 0.5), false, `${context}: two notes overlap`);
    }
    for (let k = 0; k < nt.connector.length - 1; k++) {
      for (const n of laid.nodes) {
        if (!nt.note.targetIsComposite && n.node.id === nt.note.target) continue;
        assert.equal(
          segmentCrossesRectInterior(nt.connector[k], nt.connector[k + 1], n, 1),
          false,
          `${context}: note connector crosses unrelated node ${n.node.id}`
        );
      }
    }
  }
}

test('parses accepted state diagram syntax accurately', () => {
  const src = `\uFEFF---
# comment inside front matter
title: "Release pipeline"
---
%% leading comment
stateDiagram-v2
  direction LR
  Idle
  state "Waiting for \\"signal\\"" as Wait
  Wait : entry: arm timer
  Wait : poll: 5s
  state fork-1 <<fork>>
  state join-1 <<JOIN>>
  state decide <<Choice>>
  [*] --> Idle
  Idle-->Wait : trigger: go %% inline comment
  Wait:::info --> fork-1
  state "Run phase" as Run {
    direction TB
    [*] --> Alpha
    Alpha --> Beta : ok
    Beta --> [*]
    --
    [*] --> Gamma
    Gamma --> Delta : pass
  }
  state Empty {}
  state Single { Only }
  fork-1 --> Run
  fork-1 --> Empty
  Run --> join-1
  Empty --> join-1
  Single --> join-1
  join-1 --> decide
  decide --> Done : pass
  decide --> Failed : fails
  Done --> [*]
  Failed --> [*]
  note right of Idle : first line\\nsecond line
  note left of Run
    multi line note
    for composite
  end note
  classDef info fill:#3b82f6,stroke-dasharray:4\\,2;
  classDef bad fill:#ef4444
  class Failed bad;
`;
  const parsed = parseStateDiagram(src);
  assert.equal(parsed.version, 'v2');
  assert.equal(parsed.direction, 'LR');
  assert.equal(parsed.title, 'Release pipeline');

  const byId = new Map(parsed.states.map((s) => [s.id, s]));
  assert.equal(byId.get('Wait').title, 'Waiting for "signal"');
  assert.deepEqual(byId.get('Wait').descriptions, ['entry: arm timer', 'poll: 5s']);
  assert.deepEqual(byId.get('Wait').classes, ['info']);
  assert.equal(byId.get('fork-1').kind, 'fork');
  assert.equal(byId.get('join-1').kind, 'join');
  assert.equal(byId.get('decide').kind, 'choice');
  assert.deepEqual(byId.get('Failed').classes, ['bad']);
  assert.equal(parsed.classDefs.get('info').tone, 'blue');
  assert.equal(parsed.classDefs.get('bad').tone, 'red');

  const run = parsed.composites.find((c) => c.id === 'Run');
  assert.ok(run);
  assert.equal(run.title, 'Run phase');
  assert.equal(run.direction, 'TB');
  assert.equal(run.regions.length, 2);

  // Separate start nodes for root and each concurrent region inside Run
  const starts = parsed.states.filter((s) => s.kind === 'start');
  assert.equal(starts.length, 3);
  // Two end nodes: root (shared by Done and Failed) and Run region 0
  const ends = parsed.states.filter((s) => s.kind === 'end');
  assert.equal(ends.length, 2);

  assert.equal(parsed.notes.length, 2);
  assert.deepEqual(parsed.notes[0].lines, ['first line', 'second line']);
  assert.equal(parsed.notes[1].targetIsComposite, true);
  assert.deepEqual(parsed.notes[1].lines, ['multi line note', 'for composite']);
});

test('supports stateDiagram v1 header, [*] --> [*], implicit-to-composite upgrade, and colons/arrows in labels', () => {
  const v1 = parseStateDiagram('stateDiagram\r\n  [*] --> [*]\r\n');
  assert.equal(v1.version, 'v1');
  assert.equal(v1.direction, 'TB');
  assert.equal(v1.states.length, 2);
  assert.equal(v1.transitions.length, 1);

  const up = parseStateDiagram(`stateDiagram-v2
  state "Labeled group" as Group
  Start --> Group : http: 200 --> ok
  state Group {
    Inner : note: ready
  }
  Group --> Group : retry
`);
  assert.equal(up.composites.length, 1);
  assert.equal(up.composites[0].title, 'Labeled group');
  assert.equal(up.transitions[0].toIsComposite, true);
  assert.equal(up.transitions[0].label, 'http: 200 --> ok');
  assert.equal(up.transitions[1].fromIsComposite, true);
  assert.equal(up.transitions[1].toIsComposite, true);
});

test('refuses unsupported or malformed syntax with line-numbered plain-words errors', () => {
  assert.throws(() => parseStateDiagram(null), /Expected state diagram source text/);

  const badCases = [
    ['empty', '   \n%% only comment\n', /Line 1:.*stateDiagram-v2/],
    ['wrong header', 'flowchart TD\n  A --> B', /Line 1:.*stateDiagram-v2/],
    ['unclosed front matter', '---\ntitle: Hi\nstateDiagram-v2\n', /Line 1:.*Unclosed YAML front matter/],
    ['unsupported front matter key', '---\nfoo: bar\n---\nstateDiagram-v2\n', /Line 2:.*Unsupported front matter field "foo"/],
    ['unclosed composite', 'stateDiagram-v2\n  [*] --> Running\n  state Running {\n    [*] --> A\n', /Line 3:.*Unclosed composite state "Running".*\}/],
    ['stray brace', 'stateDiagram-v2\n  A --> B\n}\n', /Line 3:.*Unexpected "\}"/],
    ['unclosed note', 'stateDiagram-v2\n  A\n  note right of A\n    hello\n', /Line 3:.*Unclosed note.*"A"/],
    ['empty multiline note', 'stateDiagram-v2\n  A\n  note left of A\n  end note\n', /Line 3:.*cannot be empty/],
    ['empty singleline note', 'stateDiagram-v2\n  A\n  note right of A :\n', /Line 3:.*cannot be empty/],
    ['stray end note', 'stateDiagram-v2\n  end note\n', /Line 2:.*Unexpected "end note"/],
    ['bad note side', 'stateDiagram-v2\n  A\n  note above of A : hi\n', /Line 3:.*left of.*right of/],
    ['note on star', 'stateDiagram-v2\n  note right of [*] : hi\n', /Line 2:.*\[\*\]/],
    ['note unknown target', 'stateDiagram-v2\n  A\n  note right of Ghost : hi\n', /Line 3:.*unknown state "Ghost"/],
    ['divider outside composite', 'stateDiagram-v2\n  A\n  --\n  B\n', /Line 3:.*only allowed inside a composite/],
    ['empty leading region', 'stateDiagram-v2\n  state C {\n    --\n    A\n  }\n', /Line 3:.*Empty concurrency region/],
    ['empty trailing region', 'stateDiagram-v2\n  state C {\n    A\n    --\n  }\n', /Line 5:.*Empty concurrency region/],
    ['invalid direction', 'stateDiagram-v2\n  direction XX\n', /Line 2:.*Invalid direction "XX"/],
    ['single dash arrow', 'stateDiagram-v2\n  A -> B\n', /Line 2:.*-->/],
    ['chained transition', 'stateDiagram-v2\n  A --> B --> C\n', /Line 2:.*Chained transitions/],
    ['incomplete transition', 'stateDiagram-v2\n  A -->\n', /Line 2:.*Incomplete transition/],
    ['empty transition label', 'stateDiagram-v2\n  A --> B :\n', /Line 2:.*Expected transition label/],
    ['empty description', 'stateDiagram-v2\n  A :\n', /Line 2:.*Expected state description/],
    ['unknown stereotype', 'stateDiagram-v2\n  state X <<bogus>>\n', /Line 2:.*Unknown state stereotype/],
    ['composite and stereotype', 'stateDiagram-v2\n  state X <<choice>>\n  state X {\n    A\n  }\n', /Line 3:.*cannot be both/],
    ['duplicate composite', 'stateDiagram-v2\n  state X { A }\n  state X { B }\n', /Line 3:.*already defined/],
    ['bad classDef', 'stateDiagram-v2\n  classDef foo\n', /Line 2:.*Invalid classDef/],
    ['bad classDef prop', 'stateDiagram-v2\n  classDef foo bogus\n', /Line 2:.*Invalid style property/],
    ['class unknown state', 'stateDiagram-v2\n  class Ghost info\n', /Line 2:.*unknown state "Ghost"/],
    ['class on star', 'stateDiagram-v2\n  [*]::info --> A\n', /Line 2:.*\[\*\]/],
    ['init directive', 'stateDiagram-v2\n  %%{init: {}}%%\n', /Line 2:.*Init directives are not supported/],
    ['unclosed quote', 'stateDiagram-v2\n  state "oops as A\n', /Line 2:.*Unclosed quoted/],
    ['missing as', 'stateDiagram-v2\n  state "oops" A\n', /Line 2:.*Expected "as <id>"/],
    ['bare star', 'stateDiagram-v2\n  [*]\n', /Line 2:.*must be part of a transition/],
    ['unrecognized', 'stateDiagram-v2\n  totally bogus statement here\n', /Line 2:.*Unrecognized/],
  ];

  for (const [label, src, pattern] of badCases) {
    assert.throws(() => renderStateDiagramSvg(src), pattern, `expected error for: ${label}`);
  }
});

test('escapes hostile HTML/SVG payloads in titles, descriptions, labels, composites, and notes', () => {
  const src = `---
title: <script>alert("t")</script>
---
stateDiagram-v2
  state "<script>alert('s')</script>" as A
  A : <script>alert(1)</script> & <img src=x onerror=alert(2)>
  state "<svg onload=alert(3)>" as Box {
    B : safe
  }
  A --> Box : <script>alert('e')</script>
  note right of A : <script>alert('n')</script>
`;
  const out = renderStateDiagramSvg(src);
  assert.ok(!/<script\b/i.test(out.svg), 'no raw <script> tag in SVG');
  assert.ok(!/<\/script>/i.test(out.svg), 'no raw </script> tag in SVG');
  assert.ok(!/<img\b/i.test(out.svg), 'no raw <img> tag in SVG');
  assert.equal((out.svg.match(/<svg\b/gi) || []).length, 1, 'only the single root <svg> element');
  assert.ok(!/href=/i.test(out.svg), 'no href attributes');
  assert.ok(out.svg.includes('&lt;script&gt;alert(1)&lt;/script&gt;'), 'description script shows as escaped text');
  assert.ok(out.svg.includes("&lt;script&gt;alert('e')&lt;/script&gt;"), 'label script shows as escaped text');
  assert.ok(out.svg.includes("&lt;script&gt;alert('n')&lt;/script&gt;"), 'note script shows as escaped text');
});

test('enforces state diagram input limits', () => {
  assert.equal(DEFAULT_STATE_LIMITS.maxNodes, 200);
  assert.throws(
    () => parseStateDiagram('stateDiagram-v2\n  A --> B', { maxBytes: 10 }),
    /byte size limit/
  );
  assert.throws(
    () => parseStateDiagram('stateDiagram-v2\n  A\n  B\n  C', { maxLines: 2 }),
    /line limit/
  );
  assert.throws(
    () => parseStateDiagram('stateDiagram-v2\n  A\n  B\n  C', { maxNodes: 2 }),
    /Line 4:.*node limit/
  );
  assert.throws(
    () => parseStateDiagram('stateDiagram-v2\n  A --> B\n  B --> C', { maxEdges: 1 }),
    /Line 3:.*transition limit/
  );
  assert.throws(
    () => parseStateDiagram('stateDiagram-v2\n  state A { X }\n  state B { Y }', { maxSubgraphs: 1 }),
    /Line 3:.*composite-state limit/
  );
  assert.throws(
    () => parseStateDiagram('stateDiagram-v2\n  state A {\n    state B {\n      X\n    }\n  }', { maxSubgraphDepth: 1 }),
    /Line 3:.*nesting exceeds/
  );
});

test('reuses flowchart role tones, keeps start/end neutral, orients fork/join bars, and respects style switches', () => {
  const parsed = parseStateDiagram(STATE_EXAMPLE);
  const laidRole = layoutStateDiagram(parsed, { colorMode: 'role' });
  const nodeById = new Map(laidRole.flowchart.nodes.map((n) => [n.node.id, n]));

  assert.equal(nodeById.get('Failed').tone, 'red');
  assert.equal(nodeById.get('Completed').tone, 'green');
  assert.equal(nodeById.get('verdict').tone, 'amber');
  assert.equal(nodeById.get('Backlog').tone, 'gray');
  assert.equal(nodeById.get('Cancelled').tone, 'gray');

  for (const n of laidRole.flowchart.nodes) {
    const kind = laidRole.nodeMeta.get(n.node.id).kind;
    if (kind === 'start' || kind === 'end') {
      assert.equal(n.tone, 'gray', `${kind} marker must be neutral`);
    }
  }

  const edgeByLabel = new Map(laidRole.flowchart.edges.filter((e) => e.edge.label).map((e) => [e.edge.label, e]));
  assert.equal(edgeByLabel.get('checks pass').tone, 'green');
  assert.equal(edgeByLabel.get('fails').tone, 'red');
  assert.equal(edgeByLabel.get('brief approved').tone, null);

  const svgSolid = renderStateDiagramSvg(STATE_EXAMPLE, { outcomeLabelStyle: 'solid' }).svg;
  assert.ok(svgSolid.includes('fc-epill fc-epill-solid'), 'outcome edge labels render solid pills by default');
  assert.ok(svgSolid.includes('fc-elbl fc-elbl-solid'));
  assert.ok(!/<animate|@keyframes|animation:/i.test(svgSolid), 'no motion in output');
  assert.ok(!/<image\b|https?:/i.test(svgSolid), 'no remote images or URLs');

  const svgOutline = renderStateDiagramSvg(STATE_EXAMPLE, { outcomeLabelStyle: 'outline' }).svg;
  assert.ok(!svgOutline.includes('fc-epill-solid'), 'outline mode disables solid outcome pills');

  const laidNeutral = layoutStateDiagram(parsed, { colorMode: 'neutral' });
  assert.ok(laidNeutral.flowchart.nodes.every((n) => n.tone === 'gray'));
  assert.ok(laidNeutral.flowchart.edges.every((e) => e.tone === null));

  // classDef mode
  const cdSample = STATE_GALLERY.find((s) => s.id === 'state-classdef').source;
  const laidCd = layoutStateDiagram(parseStateDiagram(cdSample), { colorMode: 'classDef' });
  const cdById = new Map(laidCd.flowchart.nodes.map((n) => [n.node.id, n]));
  assert.equal(cdById.get('Queued').tone, 'blue');
  assert.equal(cdById.get('Building').tone, 'indigo');
  assert.equal(cdById.get('Verify').tone, 'amber');
  assert.equal(cdById.get('Completed').tone, 'green');
  assert.equal(cdById.get('Failed').tone, 'red');

  // Descriptions use sequence-style mono .sub
  const descSample = STATE_GALLERY.find((s) => s.id === 'state-descriptions').source;
  const descSvg = renderStateDiagramSvg(descSample).svg;
  assert.ok(descSvg.includes('class="sub st-sub"'), 'descriptions use .sub mono detail style');
  assert.ok(descSvg.includes('class="fc-lbl fc-lbl-strong"'), 'description card titles are strong');
  assert.ok(descSvg.includes('Worker lifecycle'), 'front-matter title is rendered');

  // Fork/join bar orientation matches flow direction
  const fjBase = `stateDiagram-v2
  state f <<fork>>
  state j <<join>>
  [*] --> f
  f --> A
  f --> B
  A --> j
  B --> j
  j --> [*]`;
  for (const d of ALL_DIRECTIONS) {
    const ls = layoutStateDiagram(parseStateDiagram(withTopDirection(fjBase, d)));
    const f = ls.flowchart.nodes.find((n) => n.node.id === 'f');
    const j = ls.flowchart.nodes.find((n) => n.node.id === 'j');
    if (d === 'LR' || d === 'RL') {
      assert.ok(f.height > f.width * 4, `fork is vertical in ${d}`);
      assert.ok(j.height > j.width * 4, `join is vertical in ${d}`);
    } else {
      assert.ok(f.width > f.height * 4, `fork is horizontal in ${d}`);
      assert.ok(j.width > j.height * 4, `join is horizontal in ${d}`);
    }
  }
});

test('example and every gallery sample pass geometric layout invariants in all five directions', () => {
  // Example + LR copy
  for (const dir of ALL_DIRECTIONS) {
    const src = withTopDirection(STATE_EXAMPLE, dir);
    const laid = layoutStateDiagram(parseStateDiagram(src));
    assertStateLayoutInvariants(laid, `example (${dir})`);

    // Explicit self-transition check on Implementing --> Implementing
    const loop = laid.flowchart.edges.find((e) => e.edge.from === 'Implementing' && e.edge.to === 'Implementing');
    assert.ok(loop && loop.isSelfLoop, `example (${dir}): Implementing self-loop exists`);
    assert.ok(loop.points.length >= 4, `example (${dir}): Implementing self-loop draws a 4+ point loop`);
    assert.ok(loop.label && loop.label.lines.join(' ') === 'repair', `example (${dir}): self-loop label preserved`);
  }

  const lrRes = renderStateDiagramSvg(STATE_EXAMPLE_LR);
  assert.equal(lrRes.direction, 'LR');
  assert.ok(lrRes.width > lrRes.height, 'LR example is wider than tall');

  // Gallery samples
  for (const sample of STATE_GALLERY) {
    if (sample.expectError) {
      assert.throws(() => renderStateDiagramSvg(sample.source), /Line \d+:/, `${sample.id} must throw line-numbered error`);
      continue;
    }
    const sources = sample.multiDirection
      ? sample.multiDirection.flatMap((m) =>
          ALL_DIRECTIONS.map((d) => ({ tag: `${sample.id}/${m.label} (${d})`, src: withTopDirection(m.source, d) }))
        )
      : ALL_DIRECTIONS.map((d) => ({ tag: `${sample.id} (${d})`, src: withTopDirection(sample.source, d) }));

    for (const item of sources) {
      const laid = layoutStateDiagram(parseStateDiagram(item.src));
      assertStateLayoutInvariants(laid, item.tag);
      const rendered = renderStateDiagramSvg(item.src);
      assert.ok(!/<animate|@keyframes|animation:/i.test(rendered.svg), `${item.tag}: no motion`);
    }
  }

  // Concurrency dividers: 2 dividers for 3 regions, vertical in TB and horizontal in LR
  const concSrc = STATE_GALLERY.find((s) => s.id === 'state-concurrency').source;
  const concTb = layoutStateDiagram(parseStateDiagram(withTopDirection(concSrc, 'TB')));
  assert.equal(concTb.dividers.length, 2);
  for (const d of concTb.dividers) {
    assert.ok(Math.abs(d.x1 - d.x2) < 0.5 && d.y2 > d.y1 + 20, 'TB concurrency divider is vertical');
  }
  const concLr = layoutStateDiagram(parseStateDiagram(withTopDirection(concSrc, 'LR')));
  assert.equal(concLr.dividers.length, 2);
  for (const d of concLr.dividers) {
    assert.ok(Math.abs(d.y1 - d.y2) < 0.5 && d.x2 > d.x1 + 20, 'LR concurrency divider is horizontal');
  }
});

test('realistic unclosed composite failure reports line number and reason without affecting later renders', () => {
  const broken = STATE_GALLERY.find((s) => s.id === 'state-error-preview').source;
  assert.throws(
    () => renderStateDiagramSvg(broken),
    (err) => err instanceof Error && err.message.includes('Line 3') && err.message.includes('Running') && err.message.includes('}')
  );
  // Subsequent valid renders keep working
  const ok = renderStateDiagramSvg(STATE_EXAMPLE);
  assert.equal(ok.stateCount, 15);
  assert.equal(ok.compositeCount, 1);
  assert.equal(ok.noteCount, 1);
});

test('playground header detector selects state, flowchart, and sequence renderers accurately', () => {
  assert.equal(detectDiagramType(STATE_EXAMPLE), 'state');
  assert.equal(detectDiagramType('---\ntitle: X\n---\n%% c\nstateDiagram\n  A --> B'), 'state');
  assert.equal(detectDiagramType('flowchart TD\n  A --> B'), 'flowchart');
  assert.equal(detectDiagramType('graph LR\n  A --> B'), 'flowchart');
  assert.equal(detectDiagramType('sequenceDiagram\n  participant A\n  participant B\n  A->>B: hi'), 'sequence');

  // Verify each detected branch produces a valid SVG with its renderer
  assert.ok(renderStateDiagramSvg('stateDiagram-v2\n  A --> B').svg.startsWith('<svg'));
  assert.ok(renderFlowchartSvg('flowchart TD\n  A --> B').svg.startsWith('<svg'));
  assert.ok(renderSequenceDiagramSvg('sequenceDiagram\n  participant A\n  participant B\n  A->>B: hi').svg.startsWith('<svg'));
});

test('task lifecycle and all state gallery samples place heads on outer border stroke within 0.1 and above nodes/frames', () => {
  const shapeFor = (laidState) => (ln) => {
    const kind = laidState.nodeMeta.get(ln.node.id)?.kind;
    if (kind === 'start') return 'f-circ';
    if (kind === 'end') return 'fr-circ';
    if (kind === 'choice') return 'diamond';
    if (kind === 'fork' || kind === 'join') return 'fork';
    return 'rect';
  };

  for (const dir of ALL_DIRECTIONS) {
    const src = withTopDirection(STATE_EXAMPLE, dir);
    const laidState = layoutStateDiagram(parseStateDiagram(src));
    const getShape = shapeFor(laidState);
    for (const edgeStyle of ['orthogonal', 'curved']) {
      for (const nodeStyle of ['elevated', 'flat']) {
        for (const radius of [1, 1.5, 2]) {
          const rendered = renderStateDiagramSvg(src, { edgeStyle, nodeStyle, arrowheadRadius: radius });
          assert.equal(rendered.width, laidState.width);
          assert.equal(rendered.height, laidState.height);
          assertRenderedArrowheads(
            rendered.svg,
            laidState.flowchart,
            radius,
            `STATE_EXAMPLE (${dir}, ${edgeStyle}, ${nodeStyle}, r=${radius})`,
            getShape,
            nodeStyle
          );
        }
      }
    }
  }

  const gallerySources = STATE_GALLERY.filter((s) => !s.expectError).flatMap((s) =>
    s.multiDirection
      ? s.multiDirection.map((m, i) => ({ id: `${s.id}[${i}]`, source: m.source, fixedDir: false }))
      : [{ id: s.id, source: s.source, fixedDir: false }]
  );
  for (const sample of gallerySources) {
    for (const dir of ALL_DIRECTIONS) {
      const src = withTopDirection(sample.source, dir);
      const laidState = layoutStateDiagram(parseStateDiagram(src));
      const getShape = shapeFor(laidState);
      for (const edgeStyle of ['orthogonal', 'curved']) {
        for (const nodeStyle of ['elevated', 'flat']) {
          const rendered = renderStateDiagramSvg(src, { edgeStyle, nodeStyle });
          assert.equal(rendered.width, laidState.width);
          assert.equal(rendered.height, laidState.height);
          assertRenderedArrowheads(
            rendered.svg,
            laidState.flowchart,
            1.5,
            `${sample.id} (${dir}, ${edgeStyle}, ${nodeStyle})`,
            getShape,
            nodeStyle
          );
        }
      }
    }
  }

  // Choice diamond with multiple incoming edges (off-vertex sloped entry), fork/join (TB & LR), and start/end/composite.
  const multiChoice = `stateDiagram-v2
    state gate <<choice>>
    A --> gate
    B --> gate
    C --> gate
    gate --> [*]`;
  for (const dir of ALL_DIRECTIONS) {
    const src = withTopDirection(multiChoice, dir);
    const laidState = layoutStateDiagram(parseStateDiagram(src));
    for (const nodeStyle of ['elevated', 'flat']) {
      const { svg } = renderStateDiagramSvg(src, { nodeStyle });
      assertRenderedArrowheads(svg, laidState.flowchart, 1.5, `multiChoice (${dir}, ${nodeStyle})`, shapeFor(laidState), nodeStyle);
    }
  }

  // Start circle targeted directly (two-headed transition rendered via renderLaidOutStateDiagram).
  const startTarget = layoutStateDiagram(parseStateDiagram('stateDiagram-v2\n  [*] --> Active\n  Active --> [*]'));
  for (const re of startTarget.flowchart.edges) {
    re.edge.startHead = 'arrow';
  }
  for (const nodeStyle of ['elevated', 'flat']) {
    const { svg } = renderLaidOutStateDiagram(startTarget, { nodeStyle });
    assertRenderedArrowheads(svg, startTarget.flowchart, 1.5, `twoHeadedStart (${nodeStyle})`, shapeFor(startTarget), nodeStyle);
  }
});
