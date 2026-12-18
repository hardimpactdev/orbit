import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import vm from 'node:vm';
import { checkTargets } from '../build.mjs';
import { renderSequenceDiagramSvg } from '../src/index.ts';

const root = new URL('../../../', import.meta.url);
const read = (file) => readFileSync(new URL(file, root), 'utf8');
const sandbox = { TextEncoder };
vm.runInNewContext(read('docs/sequence-diagram.js'), sandbox);
const api = sandbox.OrbitSequenceDiagram;
const count = (svg, needle) => svg.split(needle).length - 1;

test('committed assets match the sources and checks never repair bad copies', (t) => {
  assert.deepEqual(checkTargets(), []);
  assert.equal(api.parseFlowchart, undefined);
  assert.equal(api.renderFlowchartSvg, undefined);
  assert.equal(api.FLOWCHART_LIMITS, undefined);
  const dir = mkdtempSync(join(tmpdir(), 'sequence-diagram-'));
  t.after(() => rmSync(dir, { recursive: true }));
  mkdirSync(join(dir, 'docs'));
  mkdirSync(join(dir, 'conn/docs'), { recursive: true });
  mkdirSync(join(dir, 'tools/sequence-diagram/dist'), { recursive: true });
  const css = join(dir, 'docs/flow.css');
  const connJs = join(dir, 'conn/docs/sequence-diagram.js');
  const distJs = join(dir, 'tools/sequence-diagram/dist/diagram.js');
  writeFileSync(css, 'stale');
  writeFileSync(connJs, 'stale');
  writeFileSync(distJs, 'stale');
  assert.deepEqual(checkTargets(dir), [
    'docs/sequence-diagram.js is missing',
    'docs/flow.css is stale',
    'conn/docs/sequence-diagram.js is stale',
    'conn/docs/flow.css is missing',
    'tools/sequence-diagram/dist/diagram.js is stale',
    'tools/sequence-diagram/dist/diagram.css is missing',
    'conn/apps/gpui/crates/conn-panel-files/assets/diagram.js is missing',
    'conn/apps/gpui/crates/conn-panel-files/assets/diagram.css is missing',
  ]);
  assert.deepEqual(readdirSync(join(dir, 'docs')), ['flow.css']);
  assert.deepEqual(readdirSync(join(dir, 'conn/docs')), ['sequence-diagram.js']);
  assert.equal(readFileSync(connJs, 'utf8'), 'stale');
  assert.deepEqual(readdirSync(join(dir, 'tools/sequence-diagram/dist')), ['diagram.js']);
  assert.equal(readFileSync(css, 'utf8'), 'stale');
  assert.equal(readFileSync(distJs, 'utf8'), 'stale');
});

test('every copy ships the same generated bundle and stylesheet', (t) => {
  const files = 'conn/apps/gpui/crates/conn-panel-files/assets/';
  const generated = ['docs/sequence-diagram.js', 'docs/flow.css', 'conn/docs/sequence-diagram.js', 'conn/docs/flow.css',
    'tools/sequence-diagram/dist/diagram.js', 'tools/sequence-diagram/dist/diagram.css',
    `${files}diagram.js`, `${files}diagram.css`];
  assert.equal(read('conn/docs/sequence-diagram.js'), read('docs/sequence-diagram.js'));
  assert.equal(read('conn/docs/flow.css'), read('docs/flow.css'));
  // Conn Desktop's Files panel embeds its own copy of the full bundle.
  assert.equal(read(`${files}diagram.js`), read('tools/sequence-diagram/dist/diagram.js'));
  assert.equal(read(`${files}diagram.css`), read('tools/sequence-diagram/dist/diagram.css'));
  // One changed byte in any single copy is reported for that copy alone and left as it is.
  for (const changed of generated) {
    const dir = mkdtempSync(join(tmpdir(), 'sequence-diagram-'));
    t.after(() => rmSync(dir, { recursive: true }));
    for (const file of generated) {
      mkdirSync(join(dir, file, '..'), { recursive: true });
      writeFileSync(join(dir, file), read(file) + (file === changed ? ' ' : ''));
    }
    assert.deepEqual(checkTargets(dir), [`${changed} is stale`]);
    assert.equal(readFileSync(join(dir, changed), 'utf8'), read(changed) + ' ');
  }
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
      assert.equal(count(svg, 'class="open"'), rows.filter((s) => /^\w+\s*--?\)/.test(s)).length, file);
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
  assert.equal(steps.length, 14);
  // Orbit's held session is the only route; the stored peer-link branch was retired in 2B-7.
  assert.deepEqual(Array.from(steps.slice(0, 4), (s) => s.main), [
    'Call delegate_task', 'Resolve held session', 'Target URL & held bearer', 'Launch remote child thread',
  ]);
  assert.doesNotMatch(svg, /Reuse stored link token|Stored manual link|peer-links\.json|link-orbit/);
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
