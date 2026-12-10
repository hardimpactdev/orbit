// Renderer tests for docs/flow.js. Run from the repository root: node --test docs/flows/render_test.mjs
// The file ends in .mjs so the docs site, which loads every .js file under docs/, leaves it alone.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const SOURCE = readFileSync(new URL('../flow.js', import.meta.url), 'utf8');

// The few DOM calls flow.js makes: enough to mount one chart and read back its SVG and panel.
function element(tag) {
  const node = {
    tag,
    className: '',
    textContent: '',
    innerHTML: '',
    dataset: {},
    children: [],
    listeners: {},
    append: (...items) => node.children.push(...items),
    replaceChildren: (...items) => (node.children = items),
    addEventListener: (name, handler) => (node.listeners[name] = handler),
    querySelectorAll: () => [],
  };
  return node;
}

// Renders `src` as the chart placed at `name` and answers its SVG and the step panel.
function render(src) {
  const at = element('div');
  at.dataset.chart = 'test/chart';
  const window = { orbitFlows: { charts: { 'test/chart': { kind: 'test.chart', src } } } };
  const document = {
    documentElement: element('html'),
    createElement: element,
    addEventListener: () => {},
    querySelectorAll: () => (at.dataset.done ? [] : [at]),
  };
  class MutationObserver {
    observe() {}
  }
  vm.runInNewContext(SOURCE, { window, document, MutationObserver });
  const [root] = at.children;
  const [, host, panel] = root.children;
  return { svg: host.innerHTML, root, panel };
}

const text = (node) => [node.textContent, ...node.children.map((c) => (typeof c === 'string' ? c : text(c)))].join(' ');
const count = (svg, needle) => svg.split(needle).length - 1;

const LANES = `sequenceDiagram
  autonumber
  %% lane A tone=amber
  %% lane N tone=green
  %% lane G tone=blue
  participant A as Agent
  participant N as NATS
  participant G as Gateway
`;

test('every supported arrow draws one step', () => {
  const { svg } = render(`${LANES}  G->>N: call
  N-->>G: reply
  G-xN: failed call
  N--xG: failed reply
  A-)N: async
  A--)N: async reply
`);
  assert.equal(count(svg, '<g class="step"'), 6);
  for (const label of ['call', 'reply', 'failed call', 'failed reply', 'async', 'async reply']) {
    assert.ok(svg.includes(`>${label}</text>`), label);
  }
});

test('an async arrow has an open head and keeps its number', () => {
  const { svg } = render(`${LANES}  N->>A: Deliver order
  A--)N: Progress per phase<br/>orbit.agent.{node}.progress
  N--)G: Record Operation progress
  A-->>N: Publish receipt
`);
  assert.equal(count(svg, '<g class="step"'), 4);
  assert.equal(count(svg, 'class="open"'), 2);
  assert.ok(svg.includes('>Progress per phase</text>'));
  assert.ok(svg.includes('>orbit.agent.{node}.progress</text>'));
  // The receipt is step 4: the two progress steps before it were counted.
  assert.match(svg, /class="num"[^>]*>4<\/text>/);
});

test('an async arrow does not close the activation bar of the order it reports on', () => {
  const bars = (src) => count(render(src).svg, 'class="act"');
  // The reply closes the bar; the progress line before it must not.
  const src = `${LANES}  N->>A: Deliver order
  A--)N: Progress
  A-->>N: Publish receipt
`;
  assert.equal(bars(src), 1);
  const { svg } = render(src);
  const bar = svg.match(/class="act"[^>]*height="([\d.]+)"/);
  // Three rows of 40 px: the bar runs from the order to the receipt, not to the progress line.
  assert.equal(Number(bar[1]), 96);
});

test('a self-message draws a loop inside the canvas', () => {
  const { svg, panel, root } = render(`${LANES}  G->>G: Validate and hold both Nodes
  G-->>N: after
`);
  assert.equal(count(svg, 'class="edge loop"'), 1);
  assert.ok(svg.includes('>Validate and hold both Nodes</text>'));
  assert.doesNotMatch(svg, /NaN/);
  // No zero-length or backwards line stands in for the loop, and it opens no activation bar.
  assert.equal(count(svg, '<line class="edge"'), 0);
  assert.equal(count(svg, 'class="act"'), 0);
  const width = Number(svg.match(/viewBox="0 0 (\d+)/)[1]);
  const label = svg.match(/class="epill"/g).length;
  assert.equal(label, 2);
  for (const [, x, w] of svg.matchAll(/<rect x="([\d.]+)" y="[\d.]+" width="([\d.]+)" height="20" rx="10" class="epill"/g)) {
    assert.ok(Number(x) >= 0 && Number(x) + Number(w) <= width, 'label stays inside the canvas');
  }
  root.listeners.keydown({ key: 'ArrowDown', preventDefault() {} });
  assert.match(text(panel), /Step 1 of 2 · Gateway → Gateway/);
});

test('entities in a label show as their characters', () => {
  const { svg, panel, root } = render(`${LANES}  G->>N: Publish order<br/>&lt;op&gt;.node.converge on orbit.agent.{node}.orders
`);
  assert.ok(svg.includes('&lt;op&gt;.node.converge'));
  assert.ok(!svg.includes('&amp;lt;'));
  root.listeners.keydown({ key: 'ArrowDown', preventDefault() {} });
  assert.match(text(panel), /<op>\.node\.converge/);
});

test('a lane icon the renderer knows draws a glyph', () => {
  const { svg } = render(`sequenceDiagram
  %% lane GH icon=cloud tone=green
  participant GH as GitHub
  Note over GH: Answer
`);
  assert.equal(count(svg, 'class="glyph-t"'), 0);
  assert.equal(count(svg, 'class="glyph"'), 1);
});
