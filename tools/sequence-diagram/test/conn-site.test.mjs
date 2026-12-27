// Conn docs site adapter (conn/docs/flow.js) on the shared bundle Orbit already ships (docs/sequence-diagram.js).
// Run from the repository root:
//   node --test tools/sequence-diagram/test/conn-site.test.mjs
// It loads only the Conn site's own scripts and chart data plus the Orbit bundle, in the order a page may load them.
import assert from 'node:assert/strict';
import { readFileSync, readdirSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const root = new URL('../../../', import.meta.url);
const read = (file) => readFileSync(new URL(file, root), 'utf8');
const BUNDLE = read('docs/sequence-diagram.js');
const ADAPTER = read('conn/docs/flow.js');
const shards = Object.fromEntries(
  readdirSync(new URL('conn/docs/flows-data/', root), { recursive: true })
    .filter((name) => name.endsWith('.js'))
    .sort()
    .map((name) => [name, read(`conn/docs/flows-data/${name}`)])
);
const DATA = Object.values(shards).join('\n');

// The few DOM calls the adapter and the panel make.
function element(tag) {
  const node = {
    tag,
    className: '',
    textContent: '',
    innerHTML: '',
    dataset: {},
    children: [],
    listeners: {},
    classList: { toggle() {} },
    append: (...items) => node.children.push(...items),
    replaceChildren: (...items) => (node.children = items),
    addEventListener: (name, handler) => (node.listeners[name] = handler),
    querySelectorAll: () => [],
  };
  return node;
}

// A page with one placement per chart name. `charts` replaces the Conn chart data when given.
function page(names, { charts, order = ['data', 'bundle', 'adapter'] } = {}) {
  const spots = names.map((name) => {
    const at = element('div');
    at.dataset.chart = name;
    return at;
  });
  const window = {};
  const calls = [];
  // Record every shared createChart call the adapter makes, whichever script loads first.
  let api;
  Object.defineProperty(window, 'OrbitSequenceDiagram', {
    configurable: true,
    get: () => api,
    set(value) {
      api = Object.freeze({
        ...value,
        createChart(kind, src, ...rest) {
          calls.push(kind);
          return value.createChart(kind, src, ...rest);
        },
      });
    },
  });
  const document = {
    documentElement: element('html'),
    createElement: element,
    addEventListener: () => {},
    querySelectorAll: (selector) => spots.filter((at) => !selector.includes(':not([data-done])') || !at.dataset.done),
  };
  class MutationObserver {
    observe() {}
  }
  const context = vm.createContext({ window, globalThis: window, document, MutationObserver, TextEncoder });
  const scripts = {
    ...shards,
    data: charts ? `window.connFlows = ${JSON.stringify({ charts })};` : DATA,
    bundle: BUNDLE,
    adapter: ADAPTER,
  };
  for (const name of order) vm.runInContext(scripts[name], context);
  return { window, spots, calls, real: () => api };
}

const count = (svg, needle) => svg.split(needle).length - 1;
const text = (node) =>
  typeof node === 'string' ? node : [node.textContent, ...node.children.map(text)].join(' ');
const chartOf = (at) => {
  assert.equal(at.children.length, 1, `${at.dataset.chart} mounts one chart`);
  const [chart] = at.children;
  const [head, host, panel] = chart.children;
  return { chart, head, host, panel, svg: host.innerHTML };
};
const DATA_CHARTS = (() => {
  const window = {};
  vm.runInNewContext(DATA, { window });
  return window.connFlows.charts;
})();
const ORDERS = [
  ['data', 'bundle', 'adapter'],
  ['data', 'adapter', 'bundle'],
  ['adapter', 'data', 'bundle'],
  ['adapter', 'bundle', 'data'],
  ['bundle', 'adapter', 'data'],
];

// The remote subagent chart's steps, in order (labels as the SVG escapes them).
const REMOTE_SUBAGENT_STEPS = [
  'Call delegate_task',
  'Resolve held session',
  'Target URL &amp; held bearer',
  'Launch remote child thread',
  'Return remote threadId &amp; runId',
  'Record remote task &amp; spawn follower',
  'Return taskId &amp; childThreadId',
  'Wait on remote run',
  'Still running or terminal state',
  'Read final assistant reply',
  'Final summary text',
  'Complete task &amp; wake parent',
  'Deliver child result',
  'Cancel remote run',
];

test('the remote subagent chart draws both self-messages on the Local server lane with Conn icons', () => {
  for (const order of ORDERS) {
    const { spots, calls } = page(['remote-subagent'], { order });
    const { svg, head } = chartOf(spots[0]);
    const loops = [...svg.matchAll(/<path class="edge loop" d="M([\d.]+),/g)].map((m) => Number(m[1]));
    assert.equal(loops.length, 2, `${order}: two self-message loops`);
    assert.deepEqual(calls, ['subagent.remote_delegate'], `${order}: one shared createChart call`);
    const lifelines = [...svg.matchAll(/<line class="life" x1="([\d.]+)"/g)].map((m) => Number(m[1]));
    assert.equal(lifelines.length, 4, order.join());
    // Both loops leave the Local Conn Server lifeline (lane 2, blue) and close on it.
    for (const x of loops) assert.equal(x, lifelines[1] + 6, order.join());
    const loopSteps = svg.split('<g class="step"').filter((s) => s.includes('class="edge loop"'));
    assert.deepEqual(
      loopSteps.map((s) => s.match(/class="elbl"[^>]*>([^<]*)</)[1]),
      ['Record remote task &amp; spawn follower', 'Complete task &amp; wake parent']
    );
    for (const step of loopSteps) assert.match(step, /class="edge loop" d="[^"]*" style="stroke:var\(--blue\)"/);
    // Lane icons: terminal, server, shield, server (each card's chip at lane x + 44, y 56).
    assert.equal(count(svg, 'class="glyph-t"'), 0);
    const glyphs = [...svg.matchAll(/<path d="M([\d.]+),([\d.]+) [^"]*" class="glyph"\/>/g)];
    const lane = (x) => lifelines.findIndex((c) => Math.abs(c - x) < (lifelines[1] - lifelines[0]) / 2);
    const icons = glyphs.map((m) => {
      const [x, y] = [Number(m[1]), Number(m[2])];
      return { lane: lane(x), d: m[0] };
    });
    const iconAt = (i, shape) => icons.some((g) => g.lane === i && shape.test(g.d));
    assert.ok(iconAt(0, / l4,4 l-4,4 M[\d.]+,60 h6"/), 'Parent: terminal');
    assert.ok(iconAt(1, / h14 v6 h-14 z M[\d.]+,57 h14 v6 h-14 z"/), 'Local: server');
    assert.ok(iconAt(2, / l6,2\.5 v4 c0,4 -3,6\.5 -6,7\.5/), 'Orbit: shield');
    assert.ok(iconAt(3, / h14 v6 h-14 z M[\d.]+,57 h14 v6 h-14 z"/), 'Remote: server');
    assert.equal(count(svg, 'class="glyph-f"'), 4, 'two server dots per server lane');
    // Steps, arrows, line styles, activations and frames. Orbit's held session is the only
    // route: the stored peer-link branch (retired in 2B-7) has no step and no frame.
    assert.equal(count(svg, '<g class="step"'), 14);
    assert.deepEqual(
      svg.split('<g class="step"').slice(1).map((s) => s.match(/class="elbl"[^>]*>([^<]*)</)?.[1]),
      REMOTE_SUBAGENT_STEPS,
      order.join()
    );
    assert.equal(count(svg, '<line class="edge'), 12);
    assert.equal(count(svg, '<line class="edge ret"'), 6);
    assert.equal(count(svg, 'class="act"'), 5);
    assert.deepEqual([...svg.matchAll(/class="num"[^>]*>(\d+)</g)].map((m) => Number(m[1])), [...Array(15).keys()].slice(1));
    assert.deepEqual([...svg.matchAll(/class="ftag"[^>]*>(\w+)</g)].map((m) => m[1]), ['LOOP', 'ALT', 'ELSE']);
    assert.doesNotMatch(svg, /Reuse stored link token|Stored manual link|peer-links\.json|link-orbit/);
    assert.match(text(head), /subagent\.remote_delegate.*reviewed/);
  }
});

test('chart scripts can load on either side of the adapter and mount each chart once', () => {
  const names = ['remote-subagent', 'thread-lifecycle'];
  const [remote, thread] = names.map((name) => `${name}.js`);
  for (const order of [
    [remote, 'adapter', 'bundle', thread, remote],
    ['bundle', 'adapter', thread, remote, thread],
    [thread, 'adapter', remote, 'bundle', thread],
  ]) {
    const { spots, calls } = page(names, { order });
    assert.equal(calls.length, 2);
    for (const at of spots) chartOf(at);
  }
});

test('mounting is idempotent and the step details work', () => {
  const { window, spots, calls } = page(['remote-subagent', 'thread-lifecycle']);
  for (let i = 0; i < 3; i++) window.connMountFlows();
  assert.equal(calls.length, 2);
  const { chart, host, panel } = chartOf(spots[0]);
  assert.equal(chartOf(spots[1]).chart.children.length, 3);
  assert.match(text(panel), /Click a step in the chart/);
  const step = host.innerHTML.split('<g class="step"').findIndex((s) => s.includes('>Record remote task')) - 1;
  assert.equal(step, 5, 'Record remote task is the sixth step');
  host.listeners.click({ target: { closest: () => ({ dataset: { step: String(step) } }) } });
  assert.match(text(panel), /Step 6 of 14 · Local Conn Server → Local Conn Server/);
  assert.match(text(panel), /Record remote task & spawn follower/);
  assert.match(text(panel), /delegated_task\.remote\.request/);
  assert.match(text(panel), /MAX_FOLLOWERS = 1024/);
  chart.listeners.keydown({ key: 'ArrowDown', preventDefault() {} });
  assert.match(text(panel), /Step 7 of 14 · Local Conn Server → Parent Agent/);
  assert.match(text(panel), /Return taskId & childThreadId/);
  chart.listeners.keydown({ key: 'Escape', preventDefault() {} });
  assert.match(text(panel), /Click a step in the chart/);
});

test('every placed Conn chart matches the shared renderer', () => {
  const names = Object.keys(DATA_CHARTS);
  assert.ok(names.length >= 6);
  const { spots, calls, real } = page(names);
  assert.equal(calls.length, names.length);
  let steps = 0;
  for (const at of spots) {
    const { svg } = chartOf(at);
    assert.equal(svg, real().renderSvg(DATA_CHARTS[at.dataset.chart].src).svg, at.dataset.chart);
    steps += count(svg, '<g class="step"');
  }
  assert.ok(steps > 0);
});

test('Orbit task/start and instance/create draw their open arrows on the Conn site', () => {
  const charts = {};
  for (const name of ['task/start', 'instance/create']) {
    charts[name] = { kind: name.replace('/', '.'), src: read(`docs/flows/${name}.mmd`) };
  }
  const { spots, calls } = page(Object.keys(charts), { charts });
  assert.equal(calls.length, 2);
  for (const at of spots) {
    const src = charts[at.dataset.chart].src;
    const rows = src.split('\n').map((s) => s.trim()).filter((s) => /^(Note over |\w+\s*-)/.test(s));
    const open = rows.filter((s) => /^\w+\s*--?\)/.test(s)).length;
    assert.ok(open > 0, at.dataset.chart);
    const { svg } = chartOf(at);
    assert.equal(count(svg, '<g class="step"'), rows.length, at.dataset.chart);
    assert.equal(count(svg, 'class="open"'), open, at.dataset.chart);
  }
});

test('escaped labels show as text and malformed input shows its error as text', () => {
  const charts = {
    escaped: {
      kind: 'test.escaped',
      src: 'sequenceDiagram\n  participant A as <b>A</b>\n  participant B\n  A->>B: Publish &lt;op&gt;<br/>a &amp; b <img/>\n',
    },
    broken: { kind: 'test.broken', src: 'sequenceDiagram\n  participant A\n  A->>Z: <img src=x onerror=bad>\n' },
    after: { kind: 'test.after', src: 'sequenceDiagram\n  participant A\n  A->>A: still drawn\n' },
  };
  const { spots, calls } = page(Object.keys(charts), { charts });
  assert.deepEqual(calls, ['test.escaped', 'test.broken', 'test.after']);
  const escaped = chartOf(spots[0]).svg;
  assert.match(escaped, />Publish &lt;op&gt;</);
  assert.match(escaped, />a &amp; b &lt;img\/&gt;</);
  assert.doesNotMatch(escaped, /<(b|img)\b/);
  const [error] = spots[1].children;
  assert.equal(spots[1].children.length, 1);
  assert.equal(error.innerHTML, '');
  assert.equal(error.textContent, 'Flow test.broken could not be drawn: Line 3: Declare participant Z before using it.');
  assert.equal(count(chartOf(spots[2]).svg, 'class="edge loop"'), 1);
});
