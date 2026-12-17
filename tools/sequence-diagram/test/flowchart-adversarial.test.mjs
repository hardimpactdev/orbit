import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { DEFAULT_FLOWCHART_LIMITS, parseFlowchart } from '../src/flowchart-parser.ts';
import { layoutFlowchart, parseMarkdownSpans } from '../src/flowchart-layout.ts';
import { renderFlowchartSvg } from '../src/flowchart-renderer.ts';

const BUNDLE_PATH = new URL('../dist/diagram.js', import.meta.url);
const LIMIT_OR_COMPLEX_RE = /\b(limit|too complex|exceeds)\b/i;

function makeRng(seed) {
  let s = seed;
  return () => {
    s = (s * 1103515245 + 12345) & 0x7fffffff;
    return s / 0x7fffffff;
  };
}

const lines = (n, fn) => Array.from({ length: n }, (_, i) => fn(i)).join('\n');

function padToBytes(prefix, unit, suffix, maxBytes) {
  const budget = Math.max(0, maxBytes - Buffer.byteLength(prefix) - Buffer.byteLength(suffix));
  const unitBytes = Buffer.byteLength(unit);
  return prefix + unit.repeat(Math.floor(budget / unitBytes)) + suffix;
}

export function buildAdversarialCases(L = DEFAULT_FLOWCHART_LIMITS) {
  const N = L.maxNodes;
  const E = L.maxEdges;
  const B = L.maxBytes;
  const ML = L.maxLabelLength;
  const D14 = '-'.repeat(14);
  const lhs20 = Array.from({ length: 20 }, (_, i) => `a${i}`).join(' & ');
  const rhs25 = Array.from({ length: 25 }, (_, i) => `b${i}`).join(' & ');
  const lhs22 = Array.from({ length: 22 }, (_, i) => `a${i}`).join('&');
  const rhs22 = Array.from({ length: 22 }, (_, i) => `b${i}`).join('&');
  const noWrap = '---\nconfig:\n  markdownAutoWrap: false\n---\n';

  const makeRandom = (seed, labeled, dir = 'TD', lblFn = (i) => `label ${i}`, hex = false) => {
    const r = makeRng(seed);
    const out = [`flowchart ${dir}`];
    if (hex) {
      for (let i = 0; i < N; i++) out.push(`n${i}{{"node ${i}"}}`);
    }
    for (let i = 0; i < E; i++) {
      const a = Math.floor(r() * N);
      const b = Math.floor(r() * N);
      out.push(labeled ? `n${a} -- "${lblFn(i)}" --> n${b}` : `n${a} --> n${b}`);
    }
    return out.join('\n');
  };

  /** @type {Array<{ name: string; src: string; opts?: object; allowSyntaxError?: boolean }>} */
  const cases = [
    // Review round 1: dense random graphs and over-long arrows
    { name: 'r1 dense random s1', src: makeRandom(1, false) },
    { name: 'r1 dense random s7', src: makeRandom(7, false) },
    { name: 'r1 dense random labeled s2', src: makeRandom(2, true) },
    { name: 'r1 dense random 180c labels', src: makeRandom(2, true, 'TD', (i) => 'lorem ipsum dolor sit amet '.repeat(6) + i) },
    { name: 'r1 dense random hex curved RL', src: makeRandom(7, true, 'RL', (i) => `e${i}`, true), opts: { edgeStyle: 'curved', decisionStyle: 'diamond' } },
    { name: 'r1 minlen 20x200', src: 'flowchart TD\n' + lines(20, (i) => `a${i % 30}${'-'.repeat(200)}>b${(i * 7) % 30}`) },
    { name: 'r1 minlen 50x1000', src: 'flowchart TD\n' + lines(50, (i) => `a${i % 30}${'-'.repeat(1000)}>b${(i * 7) % 30}`) },
    { name: 'r1 minlen 100x2000 (over maxBytes)', src: 'flowchart TD\n' + lines(100, (i) => `a${i % 30}${'-'.repeat(2000)}>b${(i * 7) % 30}`) },
    { name: 'r1 chain maxNodes', src: 'flowchart TD\n' + lines(N - 1, (i) => `n${i}-->n${i + 1}`) },
    { name: 'r1 cycle maxNodes LR', src: 'flowchart LR\n' + lines(N - 1, (i) => `n${i}-->n${i + 1}`) + `\nn${N - 1}-->n0` },
    { name: 'r1 star back edges', src: 'flowchart TD\n' + lines(E / 2, (i) => `a${i % 50}-->b\nb-->a${i % 50}`) },
    { name: 'r1 max depth subgraph', src: 'flowchart TD\n' + lines(L.maxSubgraphDepth, (i) => `subgraph s${i}`) + '\nx-->y\n' + lines(L.maxSubgraphDepth, () => 'end') },
    { name: 'r1 many subgraphs connected', src: 'flowchart TD\n' + lines(L.maxSubgraphs, (i) => `subgraph s${i}\na${i}-->b${i}\nend`) + '\n' + lines(L.maxSubgraphs - 1, (i) => `s${i}-->s${i + 1}`) },
    { name: 'r1 subgraph cycle', src: 'flowchart TD\nsubgraph A\na1\nend\nsubgraph B\nb1\nend\nA-->B\nB-->A\nA-->A' },

    // Review round 2: quadratic Markdown delimiters and cumulative rank/dummy chains
    { name: 'r2 node md -_a x16000', src: `flowchart TD\nA["\`${'-_a'.repeat(16000)}\`"]` },
    { name: 'r2 node md -__a x16000', src: `flowchart TD\nA["\`${'-__a'.repeat(16000)}\`"]` },
    { name: 'r2 edge md -_a x16000', src: `flowchart TD\nA -- "\`${'-_a'.repeat(16000)}\`" --> B` },
    { name: 'r2 long chain + 301 n0->n199', src: 'flowchart TD\n' + lines(N - 1, (i) => `n${i}${D14}>n${i + 1}`) + '\n' + lines(301, () => 'n0-->n199') },
    { name: 'r2 long chain + 301 spread fwd', src: 'flowchart TD\n' + lines(N - 1, (i) => `n${i}${D14}>n${i + 1}`) + '\n' + lines(301, (i) => `n${i % 20}-->n${199 - (i % 20)}`) },
    { name: 'r2 short chain + 301 spread fwd', src: 'flowchart TD\n' + lines(N - 1, (i) => `n${i}-->n${i + 1}`) + '\n' + lines(301, (i) => `n${i % 10}-->n${199 - (i % 10)}`) },
    { name: 'r2 long chain + 301 labeled fwd', src: 'flowchart TD\n' + lines(N - 1, (i) => `n${i}${D14}>n${i + 1}`) + '\n' + lines(301, (i) => `n${i % 20} -- "lbl ${i}" --> n${199 - (i % 20)}`) },
    { name: 'r2 long chain + 50 fwd', src: 'flowchart TD\n' + lines(N - 1, (i) => `n${i}${D14}>n${i + 1}`) + '\n' + lines(50, (i) => `n${i % 20}-->n${199 - (i % 20)}`) },
    { name: 'r2 two long paths 100', src: 'flowchart TD\n' + lines(99, (i) => `a${i}${D14}>a${i + 1}`) + '\n' + lines(99, (i) => `b${i}${D14}>b${i + 1}`) + '\na0-->b99' },
    { name: 'r2 chain of max-len edges only', src: 'flowchart TD\n' + lines(N - 1, (i) => `n${i}${D14}>n${i + 1}`) },
    { name: 'r2 64 sibling sgs max-len edges', src: 'flowchart TD\n' + lines(L.maxSubgraphs, (g) => `subgraph s${g}\na${g}${D14}>b${g}\nend`) + '\n' + lines(L.maxSubgraphs - 1, (g) => `s${g}${D14}>s${g + 1}`) },

    // Complete bipartite and layered shapes
    { name: 'K22x22', src: 'flowchart TD\n' + lines(484, (i) => `a${(i / 22) | 0}-->b${i % 22}`) },
    { name: 'K22x22 labeled', src: 'flowchart TD\n' + lines(484, (i) => `a${(i / 22) | 0} -- "e${i}" --> b${i % 22}`) },
    { name: '3-layer K', src: 'flowchart TD\n' + lines(250, (i) => `a${(i / 16) | 0}-->b${i % 16}`) + '\n' + lines(250, (i) => `b${(i / 16) | 0}-->c${i % 16}`) },
    {
      name: 'layered 10x20 labeled',
      src: (() => {
        let s = 'flowchart TD\n';
        let c = 0;
        for (let l = 0; l < 9 && c < E; l++) {
          for (let i = 0; i < 20 && c < E; i++) {
            for (let j = 0; j < 3 && c < E; j++) {
              s += `n${l}_${i} -- "ok ${c}" --> n${l + 1}_${(i * 7 + j * 5) % 20}\n`;
              c++;
            }
          }
        }
        return s;
      })(),
    },

    // Hub, chains with back edges, self-loops, parallel edges
    { name: 'hub with every edge', src: 'flowchart TD\n' + lines(199, (i) => `h-->n${i}`) + '\n' + lines(301, (i) => `n${i % 199}-->h`) },
    { name: 'hub with every edge labeled', src: 'flowchart TD\n' + lines(199, (i) => `h -- "o${i}" --> n${i}`) + '\n' + lines(301, (i) => `n${i % 199} -- "i${i}" --> h`) },
    { name: 'long chain + 301 back edges', src: 'flowchart TD\n' + lines(199, (i) => `n${i}-->n${i + 1}`) + '\n' + lines(301, (i) => `n${(i * 37) % 200}-->n${(i * 11) % 200}`) },
    { name: 'long chain + all back to 0', src: 'flowchart TD\n' + lines(199, (i) => `n${i}-->n${i + 1}`) + '\n' + lines(199, (i) => `n${i + 1}-->n0`) },
    { name: 'chain + 100x80 skip (8k dummies)', src: 'flowchart TD\n' + lines(199, (i) => `n${i} -- "e${i}" --> n${i + 1}`) + '\n' + lines(100, (i) => `n${i % 50} -- "f${i}" --> n${(i % 50) + 79}`) + '\n' + lines(201, (i) => `n${(i % 50) + 79} -- "b${i}" --> n${i % 50}`) },
    { name: '300 self-loops', src: 'flowchart TD\n' + lines(300, (i) => `a -- "loop ${i}" --> a`) },
    { name: '500 self-loops labeled', src: 'flowchart TD\n' + lines(E, (i) => `a -- "loop ${i}" --> a`) },
    { name: '300 parallel edges', src: 'flowchart TD\n' + lines(300, (i) => `a -- "par ${i}" --> b`) },
    { name: '500 parallel edges labeled BT', src: 'flowchart BT\n' + lines(E, (i) => `a -- "parallel label ${i}" --> b`) },

    // Maximum-length labels on edges and & fan-out amplification
    { name: '60 edges with max-length word labels', src: 'flowchart TD\n' + lines(60, (i) => `n${i % 20} -- "${'word '.repeat(Math.floor(ML / 5))}" --> n${(i + 1) % 20}`) },
    { name: '60 edges with max-length single word', src: 'flowchart TD\n' + lines(60, (i) => `n${i % 20} -- "${'a'.repeat(ML)}" --> n${(i + 1) % 20}`) },
    { name: 'fanout 20x25 max-length single word', src: `flowchart TD\n${lhs20} -- "${'a'.repeat(ML)}" --> ${rhs25}` },
    { name: 'fanout 20x25 max-length < word', src: `flowchart TD\n${lhs20} -- "${'<'.repeat(ML)}" --> ${rhs25}` },
    { name: 'fanout 20x25 max-length spaced words', src: `flowchart TD\n${lhs20} -- "${'ab '.repeat(Math.floor(ML / 3))}" --> ${rhs25}` },
    { name: 'fanout 20x25 max-length <br/> lines', src: `flowchart TD\n${lhs20} -- "a${'<br/>'.repeat(ML - 2)}a" --> ${rhs25}` },
    { name: 'fanout 20x25 300 newlines', src: `flowchart TD\n${lhs20} -- "a${'\\n'.repeat(300)}a" --> ${rhs25}` },
    { name: 'fanout 20x25 md tspans nowrap', src: `${noWrap}flowchart TD\n${lhs20} -- "\`${'*a*'.repeat(Math.floor(ML / 3))}\`" --> ${rhs25}` },
    { name: 'fanout 20x25 md < tspans nowrap', src: `${noWrap}flowchart TD\n${lhs20} -- "\`${'*<*'.repeat(Math.floor(ML / 3))}\`" --> ${rhs25}` },
    { name: 'fanout 22x22 entity-like 2000', src: `flowchart TD\n${lhs22} -- "${'&amp;'.repeat(Math.floor(ML / 5))}" --> ${rhs22}` },

    // Maximum-length Markdown labels (at exact limit)
    { name: 'max md label -_a', src: `flowchart TD\nA["\`${'-_a'.repeat(Math.floor(ML / 3))}\`"]` },
    { name: 'max md label *a', src: `flowchart TD\nA["\`${'*a'.repeat(Math.floor(ML / 2))}\`"]` },
    { name: 'max md label __a', src: `flowchart TD\nA["\`${'__a'.repeat(Math.floor(ML / 3))}\`"]` },
    { name: 'max md label backticks', src: `flowchart TD\nA["\`${'a`b '.repeat(Math.floor(ML / 4))}\`"]` },
    { name: 'max md label <br/>', src: `flowchart TD\nA["\`a${'<br/>'.repeat(ML - 2)}a\`"]` },
    { name: 'max md label entities', src: `flowchart TD\nA["\`${'&amp;&lt;&gt;'.repeat(Math.floor(ML / 13))}\`"]` },
    { name: 'max md edge -_a', src: `flowchart TD\nA -- "\`${'-_a'.repeat(Math.floor(ML / 3))}\`" --> B` },

    // Deeply nested subgraphs with edges across every border
    {
      name: '16 nested subgraphs + 500 crossing edges',
      src: (() => {
        let s = 'flowchart TD\n';
        for (let d = 0; d < L.maxSubgraphDepth; d++) {
          s += `subgraph s${d}\n`;
          for (let k = 0; k < 12; k++) s += `n${d}_${k}\n`;
        }
        for (let d = 0; d < L.maxSubgraphDepth; d++) s += 'end\n';
        for (let i = 0; i < E; i++) s += `n${i % 16}_${i % 12}-->n${(i * 7) % 16}_${(i * 5) % 12}\n`;
        return s;
      })(),
    },
    {
      name: '64 subgraphs 4x16 mixed direction + 500 edges',
      src: (() => {
        let s = 'flowchart TD\n';
        for (let g = 0; g < 4; g++) {
          for (let d = 0; d < 16; d++) {
            s += `subgraph s${g}_${d}\ndirection ${['LR', 'TB', 'RL', 'BT'][d % 4]}\n`;
            for (let k = 0; k < 3; k++) s += `n${g}_${d}_${k}\n`;
          }
          for (let d = 0; d < 16; d++) s += 'end\n';
        }
        for (let i = 0; i < E; i++) {
          s += `n${i % 4}_${(i * 3) % 16}_${i % 3}-->n${(i * 7 + 1) % 4}_${(i * 5) % 16}_${(i + 1) % 3}\n`;
        }
        return s;
      })(),
    },
    {
      name: '64 subgraphs sg-to-node labeled 500 edges',
      src: 'flowchart TD\n' + lines(64, (g) => `subgraph s${g}\nn${g}_0\nn${g}_1\nn${g}_2\nend`) + '\n' + lines(E, (i) => `s${i % 64} -- "edge label ${i}" --> n${(i * 13 + 1) % 64}_${i % 3}`),
    },
    {
      name: '64 subgraphs sg-to-node 500 edges curved',
      src: 'flowchart LR\n' + lines(64, (g) => `subgraph s${g}\nn${g}_0\nn${g}_1\nn${g}_2\nend`) + '\n' + lines(E, (i) => `s${i % 64} --> n${(i * 13 + 1) % 64}_${i % 3}`),
      opts: { edgeStyle: 'curved' },
    },

    // & fan-out lines
    { name: 'amp fanout 22x22', src: `flowchart TD\n${lhs22} --> ${rhs22}` },
    { name: 'amp chain 20x5', src: 'flowchart TD\n' + Array.from({ length: 20 }, (_, l) => Array.from({ length: 5 }, (_, i) => `n${l}_${i}`).join(' & ')).join(' --> ') },
    { name: 'amp chain 21x5 labeled', src: 'flowchart TD\n' + Array.from({ length: 21 }, (_, l) => Array.from({ length: 5 }, (_, i) => `n${l}_${i}`).join(' & ')).join(' -- "some label here" --> ') },
    { name: 'amp fanout 150x150 over edge limit', src: 'flowchart TD\n' + Array.from({ length: 150 }, (_, i) => `a${i}`).join(' & ') + ' --> ' + Array.from({ length: 150 }, (_, i) => `b${i}`).join(' & ') },
    { name: 'amp 30k repeated node no edge', src: padToBytes('flowchart TD\n', 'A & ', 'A', B) },

    // Inline-text-edge whitespace backtracking regressions
    { name: 'ws-edge solid 120k spaces', src: 'flowchart TD\nA -- ' + ' '.repeat(120000) + 'x', allowSyntaxError: true },
    { name: 'ws-edge thick 120k spaces', src: 'flowchart TD\nA == ' + ' '.repeat(120000) + 'x', allowSyntaxError: true },
    { name: 'ws-edge dotted 120k spaces', src: 'flowchart TD\nA -. ' + ' '.repeat(120000) + 'x', allowSyntaxError: true },

    // Size-limit (maxBytes) sources for every statement kind
    { name: 'size frontmatter comment', src: padToBytes('---\n# ', 'x', '\n---\nflowchart TD\nA', B) },
    { name: 'size frontmatter title', src: padToBytes('---\ntitle: "', 'x', '"\n---\nflowchart TD\nA', B) },
    { name: 'size init directive', src: padToBytes("%%{init: {'title': '", '"', "'}}%%\nflowchart TD\nA", B) },
    { name: 'size init deep json', src: '%%{init: ' + '{"a":'.repeat(5000) + '1' + '}'.repeat(5000) + '}%%\nflowchart TD\nA', allowSyntaxError: true },
    { name: 'size accTitle', src: padToBytes('flowchart TD\naccTitle: ', 'x', '\nA', B) },
    { name: 'size accDescr inline', src: padToBytes('flowchart TD\naccDescr: ', 'x', '\nA', B) },
    { name: 'size accDescr block', src: padToBytes('flowchart TD\naccDescr {\n', 'a ', '\n}\nA', B) },
    { name: 'size comment line', src: padToBytes('flowchart TD\nA\n%%', 'x', '', B) },
    { name: 'size subgraph title', src: padToBytes('flowchart TD\nsubgraph "', 'x', '"\nA\nend', B) },
    { name: 'size direction + semicolons', src: padToBytes('flowchart TD\ndirection TD', ';', '\nA', B) },
    { name: 'size classDef props', src: padToBytes('flowchart TD\nA\nclassDef c ', 'k:v,', '', B) },
    { name: 'size classDef names', src: padToBytes('flowchart TD\nA\nclassDef ', 'c,', 'z fill:red', B) },
    { name: 'size class targets', src: padToBytes('flowchart TD\nA\nclass ', 'A,', 'A foo', B) },
    { name: 'size style statement', src: padToBytes('flowchart TD\nA\nstyle ', 'A,', 'A fill:red', B) },
    { name: 'size linkStyle statement', src: padToBytes('flowchart TD\nA-->B\nlinkStyle ', '0,', '0 stroke:red', B) },
    { name: 'size click statement', src: padToBytes('flowchart TD\nA\nclick A "', 'x', '"', B) },
    { name: 'size href statement', src: padToBytes('flowchart TD\nA\nhref "', 'x', '"', B) },
    { name: 'size node plain label', src: padToBytes('flowchart TD\nA["', 'a ', '"]', B) },
    { name: 'size node unclosed label', src: padToBytes('flowchart TD\nA["', 'a', '\n', B), allowSyntaxError: true },
    { name: 'size node long id', src: padToBytes('flowchart TD\n', 'a', '-->b', B) },
    { name: 'size node md *_', src: padToBytes('flowchart TD\nA["`', '*_', '`"]', B) },
    { name: 'size node br', src: padToBytes('flowchart TD\nA["', '<br/>', '"]', B) },
    { name: 'size node fa tokens', src: padToBytes('flowchart TD\nA["', 'fa:fa-x ', '"]', B) },
    { name: 'size node meta', src: padToBytes('flowchart TD\nA@{ ', 'label: "x", ', ' }', B) },
    { name: 'size node brackets', src: padToBytes('flowchart TD\nA', '[', '', B), allowSyntaxError: true },
    { name: 'size node classes dup', src: 'flowchart TD\nA\nA' + Array.from({ length: 14000 }, (_, i) => `:::c${i}`).join('') },
    { name: 'size edge dashes', src: padToBytes('flowchart TD\nA', '-', 'B', B), allowSyntaxError: true },
    { name: 'size edge dashes x', src: padToBytes('flowchart TD\nA ', '-', 'x', B), allowSyntaxError: true },
    { name: 'size edge equals', src: padToBytes('flowchart TD\nA', '=', 'B', B), allowSyntaxError: true },
    { name: 'size edge dots', src: padToBytes('flowchart TD\nA-', '.', '-B', B) },
    { name: 'size edge pipe unclosed', src: padToBytes('flowchart TD\nA-->|', 'a', '\n', B), allowSyntaxError: true },
    { name: 'size semicolons', src: padToBytes('flowchart TD\n', 'A;', '', B) },
    // Size over maxBytes
    { name: 'size over maxBytes', src: 'flowchart TD\nA\n%%' + 'x'.repeat(B) },

    // Review round 3: reviewer's backtracking inputs (default limits and raised maxLineLength)
    ...[undefined, { maxLineLength: B }].flatMap((opts) => {
      const tag = opts ? ' (128K line)' : '';
      return [
        { name: `r3 linkStyle CR${tag}`, src: padToBytes('flowchart TD\nA-->B\nlinkStyle 1 ,', '1 ,', '1 x\ry\n', B), opts, allowSyntaxError: true },
        { name: `r3 style CR${tag}`, src: padToBytes('flowchart TD\nA-->B\nstyle a ,', 'a ,', 'a x\ry\n', B), opts, allowSyntaxError: true },
        { name: `r3 classDef u2028${tag}`, src: padToBytes('flowchart TD\nA-->B\nclassDef a ,', 'a ,', 'a x\u2028y\n', B), opts, allowSyntaxError: true },
        { name: `r3 classDef CR${tag}`, src: padToBytes('flowchart TD\nA-->B\nclassDef a ,', 'a ,', 'a x\ry\n', B), opts, allowSyntaxError: true },
        { name: `r3 class CR${tag}`, src: padToBytes('flowchart TD\nA-->B\nclass a ,', 'a ,', 'a x\ry\n', B), opts, allowSyntaxError: true },
        { name: `r3 linkStyle u2028${tag}`, src: padToBytes('flowchart TD\nA-->B\nlinkStyle 1 ,', '1 ,', '1 x\u2028y\n', B), opts, allowSyntaxError: true },
        { name: `r3 linkStyle bad tail${tag}`, src: padToBytes('flowchart TD\nA-->B\nlinkStyle 1 ,', '1 ,', '1 !', B), opts, allowSyntaxError: true },
        { name: `r3 linkStyle no tail${tag}`, src: padToBytes('flowchart TD\nA-->B\nlinkStyle 1 ,', '1 ,', '1', B), opts, allowSyntaxError: true },
        { name: `r3 style trailing comma${tag}`, src: padToBytes('flowchart TD\nA-->B\nstyle a ,', 'a ,', 'a , x', B), opts, allowSyntaxError: true },
        { name: `r3 classDef no props${tag}`, src: padToBytes('flowchart TD\nA-->B\nclassDef a ,', 'a ,', 'a', B), opts, allowSyntaxError: true },
        { name: `r3 class bad tail${tag}`, src: padToBytes('flowchart TD\nA-->B\nclass a ,', 'a ,', 'a !bad', B), opts, allowSyntaxError: true },
        { name: `r3 init quoted repeated${tag}`, src: padToBytes('flowchart TD\nA["', '%%{init:', '"]\n', B), opts, allowSyntaxError: true },
        { name: `r3 init one close then repeated${tag}`, src: padToBytes('%%{init:{}}%%\nflowchart TD\nA["', '%%{init:', '"]\n', B), opts, allowSyntaxError: true },
      ];
    }),
  ];

  // Malformed variants at the size limit for every statement kind the parser accepts
  const stmtSpecs = [
    ['frontmatter', '---\n', 'k : v , ', '\n---\nflowchart TD\nA'],
    ['init', '%%{init: {', 'a : 1 , ', '}%%\nflowchart TD\nA'],
    ['comment', 'flowchart TD\nA\n%% ', 'x , ', ''],
    ['header', 'flowchart TD ', 'x , ', '\nA'],
    ['graph', 'graph LR ', 'x , ', '\nA'],
    ['accTitle', 'flowchart TD\naccTitle : ', 'x , ', '\nA'],
    ['accDescr', 'flowchart TD\naccDescr : ', 'x , ', '\nA'],
    ['accDescrBlock', 'flowchart TD\naccDescr { ', 'x , ', '\nA'],
    ['subgraph', 'flowchart TD\nsubgraph sg [', 'x , ', '\nA\nend'],
    ['end', 'flowchart TD\nsubgraph sg\nA\nend ', 'x , ', ''],
    ['direction', 'flowchart TD\ndirection LR ', 'x , ', '\nA'],
    ['classDef', 'flowchart TD\nA\nclassDef ', 'a , ', 'a x'],
    ['class', 'flowchart TD\nA\nclass ', 'a , ', 'a c'],
    ['style', 'flowchart TD\nA\nstyle ', 'a , ', 'a x'],
    ['linkStyle', 'flowchart TD\nA-->B\nlinkStyle ', '1 , ', '1 x'],
    ['click', 'flowchart TD\nA\nclick A ', '"x" , ', ''],
    ['href', 'flowchart TD\nA\nhref ', '"x" , ', ''],
    ['node', 'flowchart TD\nA[', 'x , ', ''],
    ['nodeMeta', 'flowchart TD\nA@{ ', 'k : "v" , ', ''],
    ['nodeClass', 'flowchart TD\nA', ':::c', ':::!'],
    ['edgePipe', 'flowchart TD\nA-->|', 'x , ', ''],
    ['edgeSolid', 'flowchart TD\nA -- ', 'x - ', ' B'],
    ['edgeThick', 'flowchart TD\nA == ', 'x = ', ' B'],
    ['edgeDot', 'flowchart TD\nA -. ', 'x . ', ' B'],
    ['fanout', 'flowchart TD\n', 'A & ', 'A &'],
  ];
  const badTails = [
    ['cr', 'x\ry'],
    ['u2028', 'x\u2028y'],
    ['u2029', 'x\u2029y'],
    ['nul', 'x\0y'],
    ['unclosed', ''],
  ];
  for (const [kind, head, unit, tail] of stmtSpecs) {
    for (const [tname, extra] of badTails) {
      cases.push({
        name: `r3 stmt ${kind} ${tname}`,
        src: padToBytes(head, unit, extra + tail, B),
        allowSyntaxError: true,
      });
    }
    cases.push({
      name: `r3 stmt ${kind} 128K line`,
      src: padToBytes(head, unit, 'x\0y' + tail, B),
      opts: { maxLineLength: B },
      allowSyntaxError: true,
    });
  }

  // Joined logical lines exceeding maxLineLength via short physical lines
  cases.push(
    { name: 'r3 joined accDescr over line limit', src: 'flowchart TD\naccDescr {\n' + lines(200, () => 'a'.repeat(100)) + '\n}\nA' },
    { name: 'r3 joined markdown over line limit', src: 'flowchart TD\nA["`\n' + lines(200, () => 'a'.repeat(100)) + '\n`"]' },
    { name: 'r3 joined meta over line limit', src: 'flowchart TD\nA@{\n' + lines(200, (i) => `k${i}: "${'a'.repeat(80)}",`) + '\n}' },
    { name: 'r3 joined init over line limit', src: '%%{init: {\n' + lines(200, (i) => `"k${i}": "${'a'.repeat(80)}",`) + '\n}}%%\nflowchart TD\nA' },
    { name: 'r3 many lone CRs over maxLines', src: 'flowchart TD\nA' + '\r'.repeat(L.maxLines + 5) },
    { name: 'r3 many u2028 over maxLines', src: 'flowchart TD\nA' + '\u2028'.repeat(L.maxLines + 5) },
  );

  // Very long runs of every grammar punctuation character
  for (const ch of ['-', '=', '.', '~', '[', ']', '(', ')', '{', '}', '<', '>', '/', '\\', '|', '"', "'", '`', '@', ':', ';', ',', '&', '%', '#', '*', '_']) {
    cases.push({
      name: `r3 punct run ${ch.codePointAt(0)}`,
      src: padToBytes('flowchart TD\nA', ch, 'B\0\r\u2028', B),
      allowSyntaxError: true,
    });
  }

  return cases;
}

test('enforces source, label, rank, dummy-node, and layout-work limits with plain errors', () => {
  const L = DEFAULT_FLOWCHART_LIMITS;
  assert.equal(L.maxBytes, 128 * 1024);
  assert.equal(L.maxLineLength, 8192);
  assert.equal(L.maxLabelLength, 2000);
  assert.ok(L.maxRanks > L.maxNodes && L.maxRanks <= 500);
  assert.ok(L.maxDummyNodes >= 6000 && L.maxDummyNodes <= 20000);
  assert.ok(L.maxLayoutWork > 0);

  // Bundle exposes the exact same FLOWCHART_LIMITS object
  const ctx = { TextEncoder };
  vm.createContext(ctx);
  vm.runInContext(readFileSync(BUNDLE_PATH, 'utf8'), ctx);
  assert.deepEqual({ ...ctx.OrbitSequenceDiagram.FLOWCHART_LIMITS }, L);

  // Source byte limit
  assert.throws(
    () => parseFlowchart('flowchart TD\nA\n%%' + 'x'.repeat(L.maxBytes)),
    new RegExp(`${L.maxBytes}-byte limit`)
  );

  // Maximum logical line length (raw, front matter, and joined multi-line constructs)
  assert.ok(parseFlowchart('flowchart TD\n%%' + 'x'.repeat(38) + '\nA', { maxLineLength: 40 }));
  assert.throws(
    () => parseFlowchart('flowchart TD\n%%' + 'x'.repeat(39) + '\nA', { maxLineLength: 40 }),
    /Line 2: Flowchart line exceeds the 40-character limit\./
  );
  assert.throws(
    () => renderFlowchartSvg('---\ntitle: "' + 'x'.repeat(40) + '"\n---\nflowchart TD\nA', { maxLineLength: 40 }),
    /Line 2: Flowchart line exceeds the 40-character limit\./
  );
  assert.throws(
    () => parseFlowchart('flowchart TD\nA["`\n' + 'x'.repeat(25) + '\n' + 'y'.repeat(25) + '\n`"]', { maxLineLength: 40 }),
    /Line 2: Flowchart line exceeds the 40-character limit\./
  );
  assert.throws(
    () => parseFlowchart('flowchart TD\naccDescr {\n' + 'x'.repeat(25) + '\n' + 'y'.repeat(25) + '\n}\nA', { maxLineLength: 40 }),
    /Line 2: Flowchart line exceeds the 40-character limit\./
  );

  // Lone CR, U+2028, and U+2029 are treated uniformly as line breaks
  for (const sep of ['\r', '\u2028', '\u2029']) {
    const p = parseFlowchart(`flowchart TD${sep}A-->B${sep}B-->C`);
    assert.equal(p.nodes.length, 3);
    assert.equal(p.edges.length, 2);
    assert.throws(() => parseFlowchart(`flowchart TD${sep}A${sep}B`, { maxLines: 2 }), /2-line limit/);
    assert.throws(() => parseFlowchart(`flowchart TD${sep}A${sep}end`), /Line 3:/);
  }

  // Linear list-statement parser semantics (classDef, class, style, linkStyle)
  assert.ok(parseFlowchart('flowchart TD\nA-->B\nclassDef a , b fill:#f00,stroke:#0f0\nclass A , B a\nstyle A , B fill:#00f\nlinkStyle 0 stroke:#0f0\nlinkStyle default stroke:#00f'));
  assert.throws(() => parseFlowchart('flowchart TD\nA-->B\nlinkStyle default, 0 stroke:#0f0'), /Invalid linkStyle/);
  assert.throws(() => parseFlowchart('flowchart TD\nA-->B\nlinkStyle 0 , stroke:#0f0'), /Invalid linkStyle/);
  assert.throws(() => parseFlowchart('flowchart TD\nA\nclassDef a , fill:#f00'), /Invalid classDef/);
  assert.throws(() => parseFlowchart('flowchart TD\nA\nclassDef a,'), /Invalid classDef/);
  assert.throws(() => parseFlowchart('flowchart TD\nA\nclass A , B !bad'), /Invalid class statement/);
  assert.throws(() => parseFlowchart('flowchart TD\nA\nstyle A , B'), /Invalid style/);

  // Label length limit on every label/title/acc field with exact line numbers
  const ok20 = 'a'.repeat(20);
  const bad21 = 'a'.repeat(21);
  const lim = { maxLabelLength: 20 };
  assert.ok(parseFlowchart(`---\ntitle: "${ok20}"\n---\nflowchart TD\nA["${ok20}"] -- "${ok20}" --> B\naccTitle: ${ok20}\naccDescr: ${ok20}\nsubgraph s ["${ok20}"]\nC\nend`, lim));
  assert.throws(() => parseFlowchart(`---\ntitle: "${bad21}"\n---\nflowchart TD\nA`, lim), /Line 2: Chart title exceeds the 20-character limit\./);
  assert.throws(() => parseFlowchart(`%%{init: {'title': '${bad21}'}}%%\nflowchart TD\nA`, lim), /Line 1: Chart title exceeds the 20-character limit\./);
  assert.throws(() => parseFlowchart(`flowchart TD\n  A["${bad21}"]`, lim), /Line 2: Node label exceeds the 20-character limit\./);
  assert.throws(() => parseFlowchart(`flowchart TD\n  A\n  A["${bad21}"]`, lim), /Line 3: Node label exceeds the 20-character limit\./);
  assert.throws(() => parseFlowchart(`flowchart TD\n  ${bad21}`, lim), /Line 2: Node label exceeds the 20-character limit\./);
  assert.throws(() => parseFlowchart(`flowchart TD\n  A -- "${bad21}" --> B`, lim), /Line 2: Edge label exceeds the 20-character limit\./);
  assert.throws(() => parseFlowchart(`flowchart TD\n  A -->|${bad21}| B`, lim), /Line 2: Edge label exceeds the 20-character limit\./);
  assert.throws(() => parseFlowchart(`flowchart TD\n  subgraph s ["${bad21}"]\n  A\n  end`, lim), /Line 2: Subgraph label exceeds the 20-character limit\./);
  assert.throws(() => parseFlowchart(`flowchart TD\n  subgraph ${bad21}\n  A\n  end`, lim), /Line 2: Subgraph label exceeds the 20-character limit\./);
  assert.throws(() => parseFlowchart(`flowchart TD\n  subgraph ${bad21} [""]\n  A\n  end\n  ${bad21}@{ view: collapsed }`, lim), /Line 5: Subgraph label exceeds the 20-character limit\./);
  assert.throws(() => parseFlowchart(`flowchart TD\n  accTitle: ${bad21}\n  A`, lim), /Line 2: accTitle exceeds the 20-character limit\./);
  assert.throws(() => parseFlowchart(`flowchart TD\n  accDescr: ${bad21}\n  A`, lim), /Line 2: accDescr exceeds the 20-character limit\./);
  assert.throws(() => parseFlowchart(`flowchart TD\n  accDescr {\n    ${bad21}\n  }\n  A`, lim), /Line 2: accDescr exceeds the 20-character limit\./);

  // Rank limit shortens extra-length edges before refusing
  const stretched = 'flowchart TD\n  A ------> B ------> C\n';
  const shortened = layoutFlowchart(parseFlowchart(stretched), { maxRanks: 5 });
  const maxRank = Math.max(...shortened.nodes.map((n) => n.rank));
  assert.ok(maxRank < 5, `expected shortened layout in <5 ranks, got ${maxRank + 1}`);
  const full = layoutFlowchart(parseFlowchart(stretched), { maxRanks: 20 });
  assert.ok(Math.max(...full.nodes.map((n) => n.rank)) > maxRank, 'expected unshortened layout to preserve extra ranks');
  assert.throws(() => renderFlowchartSvg(stretched, { maxRanks: 2 }), /2-rank limit/);

  // Dummy-node limit shortens extra-length edges before refusing
  const dummyStretched = 'flowchart TD\n  A ------> B ------> C\n  A --> C\n  A --> C\n  A --> C\n';
  assert.ok(renderFlowchartSvg(dummyStretched, { maxDummyNodes: 3 }).svg.startsWith('<svg'));
  const tooManyDummies = 'flowchart TD\n' + lines(10, (i) => `n${i}-->n${i + 1}`) + '\n' + lines(5, () => 'n0-->n10');
  assert.throws(() => renderFlowchartSvg(tooManyDummies, { maxDummyNodes: 10 }), /10-dummy-node limit/);

  // Layout work budget: throws deterministically when tight, leaves output identical when under budget
  const sample = 'flowchart TD\n  A["Start"] --> B{"Check"}\n  B -- "Yes" --> C["Done"]\n  B -- "No" --> D["Retry"]\n  D --> B\n';
  const parsedSample = parseFlowchart(sample);
  assert.throws(() => renderFlowchartSvg(sample, { maxLayoutWork: 5 }), /layout budget of 5 exceeded/);
  const baseLayout = layoutFlowchart(parsedSample);
  const tightOkLayout = layoutFlowchart(parsedSample, { maxLayoutWork: 1_000_000 });
  assert.deepEqual(tightOkLayout, baseLayout);
});

test('parseMarkdownSpans is linear and preserves edge-case semantics across all delimiters', () => {
  assert.deepEqual(parseMarkdownSpans('***hi***'), [{ text: 'hi', bold: true, italic: true }]);
  assert.deepEqual(parseMarkdownSpans('**hi**'), [{ text: 'hi', bold: true, italic: false }]);
  assert.deepEqual(parseMarkdownSpans('__hi__'), [{ text: 'hi', bold: true, italic: false }]);
  assert.deepEqual(parseMarkdownSpans('*hi*'), [{ text: 'hi', bold: false, italic: true }]);
  assert.deepEqual(parseMarkdownSpans('_hi_'), [{ text: 'hi', bold: false, italic: true }]);
  assert.deepEqual(parseMarkdownSpans('snake_case_name'), [{ text: 'snake_case_name', bold: false, italic: false }]);
  assert.deepEqual(parseMarkdownSpans('_____ '), [{ text: '_____ ', bold: false, italic: false }]);
  assert.deepEqual(parseMarkdownSpans('______'), [{ text: '__', bold: true, italic: false }]);

  for (const pat of ['-_a', '-__a', '*a', '**a', '***a', 'a*']) {
    const start = performance.now();
    parseMarkdownSpans(pat.repeat(16000));
    const ms = performance.now() - start;
    assert.ok(ms < 200, `parseMarkdownSpans(${pat} x16000) took ${ms.toFixed(1)} ms`);
  }
});

test('every adversarial input finishes within 2 s', (t) => {
  const cases = buildAdversarialCases();
  let slowestName = '';
  let slowestMs = 0;

  for (const c of cases) {
    const start = performance.now();
    try {
      const res = renderFlowchartSvg(c.src, c.opts);
      assert.ok(res.svg.startsWith('<svg class="fc-svg"'), `${c.name}: expected SVG output`);
    } catch (err) {
      assert.ok(err instanceof Error, `${c.name}: expected Error instance`);
      if (!c.allowSyntaxError) {
        assert.match(err.message, LIMIT_OR_COMPLEX_RE, `${c.name}: unexpected error "${err.message}"`);
      }
    }
    const elapsed = performance.now() - start;
    if (elapsed > slowestMs) {
      slowestMs = elapsed;
      slowestName = c.name;
    }
    assert.ok(elapsed < 2000, `${c.name} took ${elapsed.toFixed(1)} ms (threshold 2000 ms)`);
  }

  t.diagnostic(`Ran ${cases.length} adversarial cases; slowest: ${slowestName} (${slowestMs.toFixed(1)} ms)`);
});
