// Renderer tests for docs/sequence-diagram.js + docs/flow.js. Run from the repository root:
//   node --test docs/flows/render_test.mjs
// The file ends in .mjs so the docs site, which loads every .js file under docs/, leaves it alone.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import '../../tools/sequence-diagram/test/renderer.test.mjs';
import '../../tools/sequence-diagram/test/flowchart.test.mjs';
import '../../tools/sequence-diagram/test/flowchart-adversarial.test.mjs';
import '../../tools/sequence-diagram/test/flowchart-routing.test.mjs';

const BUNDLE = readFileSync(new URL('../sequence-diagram.js', import.meta.url), 'utf8');
const ADAPTER = readFileSync(new URL('../flow.js', import.meta.url), 'utf8');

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

function page(window, placements) {
  const document = {
    documentElement: element('html'),
    createElement: element,
    addEventListener: () => {},
    querySelectorAll: () => placements.filter((at) => !at.dataset.done),
  };
  class MutationObserver {
    observe() {}
  }
  return vm.createContext({ window, globalThis: window, document, MutationObserver, TextEncoder });
}

test('chart scripts mount only available charts once in any load order', () => {
  const task = readFileSync(new URL('../flows-data/task/start.js', import.meta.url), 'utf8');
  const instance = readFileSync(new URL('../flows-data/instance/create.js', import.meta.url), 'utf8');
  for (const scripts of [
    [BUNDLE, ADAPTER, task, instance],
    [instance, ADAPTER, task, BUNDLE],
    [ADAPTER, instance, BUNDLE, task],
    [task, instance, BUNDLE, ADAPTER],
  ]) {
    const placements = ['task/start', 'instance/create'].map((name) => {
      const at = element('div');
      at.dataset.chart = name;
      return at;
    });
    const window = {};
    const context = page(window, placements);
    const loaded = new Set();
    for (const script of [...scripts, task]) {
      vm.runInContext(script, context);
      loaded.add(script);
      const ready = loaded.has(BUNDLE) && loaded.has(ADAPTER);
      assert.equal(placements[0].children.length, Number(ready && loaded.has(task)));
      assert.equal(placements[1].children.length, Number(ready && loaded.has(instance)));
    }
    assert.ok(window.orbitFlows.charts['task/start']);
    assert.ok(window.orbitFlows.charts['instance/create']);
  }
});

// Mount a chart with the two scripts in either load order.
function render(src, scripts = [BUNDLE, ADAPTER]) {
  const at = element('div');
  at.dataset.chart = 'test/chart';
  const window = { orbitFlows: { charts: { 'test/chart': { kind: 'test.chart', src } } } };
  const context = page(window, [at]);
  for (const script of scripts) vm.runInContext(script, context);
  assert.equal(at.children.length, 1);
  window.orbitMountFlows();
  assert.equal(at.children.length, 1);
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
  participant G as Hub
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
  assert.equal(count(svg, 'class="edge"'), 3);
  assert.equal(count(svg, 'class="edge ret"'), 3);
  assert.equal(count(svg, 'class="x"'), 2);
  assert.equal(count(svg, 'class="open"'), 2);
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
  assert.match(text(panel), /Step 1 of 2 · Hub → Hub/);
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
  %% lane D icon=desktop tone=blue
  participant GH as GitHub
  participant D as Desktop
  Note over GH,D: Answer
`);
  assert.equal(count(svg, 'class="glyph-t"'), 0);
  assert.equal(count(svg, 'class="glyph"'), 2);
});

test('the protected rename chart keeps its glyphs under the icon name it was written with', () => {
  const src = readFileSync(new URL('hub/hub-rename.mmd', import.meta.url), 'utf8');
  assert.match(src, /%% lane H icon=gateway /);
  const { svg } = render(src);
  assert.equal(count(svg, 'class="glyph-t"'), 0);
  assert.equal(svg, render(src.replace('icon=gateway', 'icon=hub')).svg);
});

test('the adapter can load first and keeps every error line in the SVG and panel', () => {
  const src = readFileSync(new URL('realtime/auth.mmd', import.meta.url), 'utf8');
  const { svg, root, panel } = render(src, [ADAPTER, BUNDLE]);
  const step = svg.split('<g class="step"').find((s) => s.includes('>Error reply</text>'));
  assert.match(step, />403 peer\.identity_unknown.*<\/text>.*>422 validation\.failed<\/text>/);
  const index = step.match(/data-step="(\d+)"/)[1];
  root.children[1].listeners.click({ target: { closest: () => ({ dataset: { step: index } }) } });
  assert.match(text(panel), /403 peer\.identity_unknown.*\n422 validation\.failed/);
});

test('nested calls to the same receiver close in reverse order', () => {
  const { svg } = render(LANES + 'G->>N: outer\nG->>N: inner\nN-->>G: one\nN-->>G: two');
  const bars = [...svg.matchAll(/class="act"[^>]*height="(\d+)"/g)];
  assert.deepEqual(bars.map((bar) => Number(bar[1])), [56, 136]);
});
