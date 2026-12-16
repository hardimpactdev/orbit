import { renderSequenceDiagramSvg } from './src/index.ts';
import {
  CIRCLE_HEAD_RADIUS,
  CROSS_HEAD_HALF,
  DEFAULT_ARROWHEAD_RADIUS,
  DEFAULT_ARROWHEAD_SIDE,
  arrowheadTrim,
  buildRoundedArrowheadPath,
  edgeHeadTrim,
  edgeTargetOutwardOffset,
  renderEdgeHead,
} from './src/arrows.ts';
import { renderFlowchartSvg } from './src/flowchart-renderer.ts';
import { nodeFillStyle } from './src/flowchart-shapes.ts';
import { renderStateDiagramSvg } from './src/state-renderer.ts';
import { ICONS_IMAGES_ANIMATION_SAMPLES, NAMED_SHAPES_SAMPLES, NICKS_CHART, SAMPLES } from './samples.js';
import { STATE_EXAMPLE, STATE_EXAMPLE_LR, STATE_GALLERY, detectDiagramType } from './state-samples.js';
import {
  INSTALL_SEQUENCE_URL,
  renderElementCloseups,
  renderFamilyComparison,
  renderMatchTable,
} from './comparison.js';

const DEFAULTS = {
  theme: 'light',
  edgeStyle: 'orthogonal',
  decisionStyle: 'card',
  colorMode: 'role',
  canvasMode: 'grid',
  nodeStyle: 'elevated',
  outcomeLabelStyle: 'solid',
  arrowheadRadius: String(DEFAULT_ARROWHEAD_RADIUS),
  compareDim: 'decisionStyle',
};

const COMPARE_OPTIONS = {
  decisionStyle: [
    { value: 'card', title: 'Decision card (Proposed default)', tag: 'Compact with long text' },
    { value: 'diamond', title: 'Classic diamond', tag: 'Traditional flowchart shape' },
  ],
  edgeStyle: [
    { value: 'orthogonal', title: 'Orthogonal rounded (Proposed default)', tag: 'Matches sequence grid' },
    { value: 'curved', title: 'Smooth curves', tag: 'Organic Bézier splines' },
  ],
  colorMode: [
    { value: 'role', title: 'Tone by shape role (Proposed default)', tag: 'Semantic status' },
    { value: 'neutral', title: 'All neutral', tag: 'Monochrome calm' },
    { value: 'classDef', title: 'From classDef / class', tag: 'Mapped to 8 Orbit tones' },
  ],
  outcomeLabelStyle: [
    { value: 'solid', title: 'Solid outcome pills (Default)', tag: 'Full tone fill, high contrast' },
    { value: 'outline', title: 'Outline outcome pills', tag: 'Previous tinted border look' },
  ],
  canvasMode: [
    { value: 'grid', title: 'Dot grid canvas (Proposed default)', tag: 'Matches sequence charts' },
    { value: 'transparent', title: 'Transparent canvas', tag: 'For chat messages' },
  ],
  nodeStyle: [
    { value: 'elevated', title: 'Soft shadow (Proposed default)', tag: 'Card elevation' },
    { value: 'flat', title: 'Flat 1.25px border', tag: 'Minimal print / chat' },
  ],
};

function loadState() {
  const params = new URLSearchParams(location.search);
  let saved = {};
  try {
    saved = JSON.parse(localStorage.getItem('orbit-flowchart-playground') || '{}');
  } catch {
    saved = {};
  }
  const state = { ...DEFAULTS, ...saved };
  for (const key of Object.keys(DEFAULTS)) {
    const q = params.get(key);
    if (q) state[key] = q;
  }
  return state;
}

const state = loadState();
let lastRenderedSvg = '';
let installSequenceSource = null;
let installSequenceError = null;

function saveState() {
  try {
    localStorage.setItem('orbit-flowchart-playground', JSON.stringify(state));
  } catch {
    // ignore storage failures
  }
}

function parseArrowheadRadius(value) {
  const n = Number(value);
  return Number.isFinite(n) && n >= 0 ? n : DEFAULT_ARROWHEAD_RADIUS;
}

function renderOptions(overrides = {}) {
  return {
    edgeStyle: state.edgeStyle,
    decisionStyle: state.decisionStyle,
    colorMode: state.colorMode,
    canvasMode: state.canvasMode,
    nodeStyle: state.nodeStyle,
    outcomeLabelStyle: state.outcomeLabelStyle,
    arrowheadRadius: parseArrowheadRadius(state.arrowheadRadius),
    ...overrides,
  };
}

function applyTheme() {
  document.documentElement.classList.toggle('dark', state.theme === 'dark');
}

function syncControls() {
  applyTheme();
  document.querySelectorAll('.seg[data-control]').forEach((group) => {
    const key = group.dataset.control;
    const current = String(state[key]);
    group.querySelectorAll('button[data-value]').forEach((btn) => {
      btn.classList.toggle('active', btn.dataset.value === current);
    });
  });
}

function renderInto(container, source, opts, kind = 'flowchart') {
  container.replaceChildren();
  try {
    const t0 = performance.now();
    let res;
    if (kind === 'state') {
      res = renderStateDiagramSvg(source, opts);
    } else if (kind === 'sequence') {
      res = renderSequenceDiagramSvg(source);
    } else {
      res = renderFlowchartSvg(source, opts);
    }
    const ms = (performance.now() - t0).toFixed(1);
    const wrap = document.createElement('div');
    wrap.className = 'flow';
    wrap.innerHTML = res.svg;
    container.append(wrap);
    return { ok: true, res, ms, wrap, kind };
  } catch (err) {
    const box = document.createElement('div');
    box.className = 'error-box';
    box.textContent = err instanceof Error ? err.message : String(err);
    container.append(box);
    return { ok: false, error: err, kind };
  }
}

function renderInto1x(container, source, opts, kind) {
  const result = renderInto(container, source, opts, kind);
  if (result.ok && result.wrap) {
    result.wrap.style.setProperty('--svg-w', `${result.res.width}px`);
    result.wrap.style.setProperty('--svg-h', `${result.res.height}px`);
  }
  return result;
}

function renderComparison() {
  const grid = document.getElementById('compare-grid');
  grid.replaceChildren();
  const dim = state.compareDim;
  const variants = COMPARE_OPTIONS[dim] || COMPARE_OPTIONS.decisionStyle;
  const classSample = SAMPLES.find((s) => s.id === 'styling-directives');
  const source = dim === 'colorMode' ? classSample.source : NICKS_CHART;

  for (const variant of variants) {
    const card = document.createElement('div');
    card.className = 'compare-card';

    const head = document.createElement('div');
    head.className = 'card-header';
    const h3 = document.createElement('h3');
    h3.textContent = variant.title;
    const tag = document.createElement('span');
    tag.className = 'card-tag';
    tag.textContent = variant.tag;
    head.append(h3, tag);

    const stage = document.createElement('div');
    const effCanvas = dim === 'canvasMode' ? variant.value : state.canvasMode;
    stage.className = `diagram-stage${effCanvas === 'transparent' ? ' transparent-demo' : ''}`;
    renderInto(stage, source, renderOptions({ [dim]: variant.value }));

    card.append(head, stage);
    grid.append(card);
  }
}

function renderEditor() {
  const input = document.getElementById('editor-input');
  const out = document.getElementById('editor-output');
  const stats = document.getElementById('editor-stats');
  const stage = document.createElement('div');
  stage.className = `diagram-stage${state.canvasMode === 'transparent' ? ' transparent-demo' : ''}`;
  stage.style.borderRadius = '10px';
  stage.style.border = '1px solid var(--line)';
  const detected = detectDiagramType(input.value);
  const result = renderInto(stage, input.value, renderOptions(), detected);
  out.replaceChildren(stage);

  if (result.ok) {
    lastRenderedSvg = result.res.svg;
    if (detected === 'state') {
      stats.textContent = `State · ${result.res.direction} · ${result.res.stateCount} states · ${result.res.transitionCount} transitions · ${result.res.compositeCount} composites · ${result.res.width}×${result.res.height} · ${result.ms} ms`;
    } else if (detected === 'sequence') {
      stats.textContent = `Sequence · ${result.res.lanes.length} lanes · ${result.res.steps.length} steps · ${result.res.width}×${result.res.height} · ${result.ms} ms`;
    } else {
      stats.textContent = `${result.res.direction} · ${result.res.nodeCount} nodes · ${result.res.edgeCount} edges · ${result.res.subgraphCount} subgraphs · ${result.res.width}×${result.res.height} · ${result.ms} ms`;
    }
  } else {
    lastRenderedSvg = '';
    stats.textContent = 'Parse error (see message below)';
  }
}

function renderSampleList(listId, samples, kind = 'flowchart') {
  const list = document.getElementById(listId);
  if (!list) return;
  list.replaceChildren();
  const opts = renderOptions();

  for (const sample of samples) {
    const card = document.createElement('article');
    card.className = 'sample-card';
    card.id = `sample-${sample.id}`;

    const head = document.createElement('div');
    head.className = 'card-header';
    const titleWrap = document.createElement('div');
    const h3 = document.createElement('h3');
    h3.textContent = sample.title;
    const desc = document.createElement('p');
    desc.className = 'desc';
    desc.textContent = sample.description;
    titleWrap.append(h3, desc);
    head.append(titleWrap);

    if (!sample.multiDirection) {
      const loadBtn = document.createElement('button');
      loadBtn.type = 'button';
      loadBtn.className = 'btn';
      loadBtn.textContent = 'Open in editor';
      loadBtn.addEventListener('click', () => {
        document.getElementById('editor-input').value = sample.source;
        renderEditor();
        document.getElementById('editor-section').scrollIntoView({ behavior: 'smooth' });
      });
      head.append(loadBtn);
    }

    card.append(head);

    if (sample.multiDirection) {
      const grid = document.createElement('div');
      grid.className = 'dir-grid';
      for (const item of sample.multiDirection) {
        const cell = document.createElement('div');
        cell.className = 'dir-item';
        const ch = document.createElement('div');
        ch.className = 'dir-item-head';
        ch.textContent = item.label;
        const stage = document.createElement('div');
        stage.className = `diagram-stage${opts.canvasMode === 'transparent' ? ' transparent-demo' : ''}`;
        renderInto(stage, item.source, opts, kind);
        cell.append(ch, stage);
        grid.append(cell);
      }
      card.append(grid);

      const srcPane = document.createElement('div');
      srcPane.className = 'sample-source';
      srcPane.style.borderLeft = '0';
      srcPane.style.borderTop = '1px solid var(--line)';
      const sh = document.createElement('div');
      sh.className = 'sample-source-head';
      sh.textContent =
        kind === 'state'
          ? 'Shared Mermaid state source'
          : 'Shared Mermaid body (with flowchart/graph TD, TB, BT, LR, RL)';
      const pre = document.createElement('pre');
      pre.textContent = sample.multiDirection[0].source;
      srcPane.append(sh, pre);
      card.append(srcPane);
    } else {
      const body = document.createElement('div');
      body.className = 'sample-body';

      const stage = document.createElement('div');
      stage.className = `diagram-stage${opts.canvasMode === 'transparent' ? ' transparent-demo' : ''}`;
      renderInto(stage, sample.source, opts, kind);

      const srcPane = document.createElement('div');
      srcPane.className = 'sample-source';
      const sh = document.createElement('div');
      sh.className = 'sample-source-head';
      sh.textContent = 'Mermaid source';
      const pre = document.createElement('pre');
      pre.textContent = sample.source;
      srcPane.append(sh, pre);

      body.append(stage, srcPane);
      card.append(body);
    }

    list.append(card);
  }
}

function renderGallery() {
  renderSampleList('gallery-list', SAMPLES);
  renderSampleList('named-shapes-list', NAMED_SHAPES_SAMPLES);
  renderSampleList('icons-images-animation-list', ICONS_IMAGES_ANIMATION_SAMPLES);
}

function renderFamilySection() {
  const seqStage = document.getElementById('seq-compare-stage');
  const fcStage = document.getElementById('fc-compare-stage');
  const seqMeta = document.getElementById('seq-compare-meta');
  const fcMeta = document.getElementById('fc-compare-meta');
  const closeupGrid = document.getElementById('closeup-grid');
  const swatchStrip = document.getElementById('swatch-strip');
  const matchContainer = document.getElementById('match-table-container');
  const opts = renderOptions();

  fcStage.classList.toggle('transparent-demo', opts.canvasMode === 'transparent');

  let familyRefs = { seqWrap: null, fcWrap: null };
  if (installSequenceSource !== null) {
    familyRefs = renderFamilyComparison({
      seqStage,
      fcStage,
      seqMeta,
      fcMeta,
      sequenceSource: installSequenceSource,
      flowchartSource: NICKS_CHART,
      flowchartOptions: opts,
      renderSequenceDiagramSvg,
      renderFlowchartSvg,
    });
  } else if (installSequenceError) {
    seqStage.replaceChildren();
    const box = document.createElement('div');
    box.className = 'error-box';
    box.textContent = `Could not load ${INSTALL_SEQUENCE_URL}: ${installSequenceError}`;
    seqStage.append(box);
    seqMeta.textContent = 'Load error';
    const fcRes = renderInto(fcStage, NICKS_CHART, opts);
    if (fcRes.ok) {
      const wrap = fcStage.querySelector('.flow');
      if (wrap) {
        wrap.style.setProperty('--svg-w', `${fcRes.res.width}px`);
        wrap.style.setProperty('--svg-h', `${fcRes.res.height}px`);
      }
      familyRefs.fcWrap = wrap;
      fcMeta.textContent = `${fcRes.res.width}×${fcRes.res.height} px · 1:1 · ${fcRes.res.nodeCount} nodes · ${fcRes.res.edgeCount} edges`;
    }
  }

  const closeupRefs = renderElementCloseups(closeupGrid, swatchStrip, opts, {
    renderSequenceDiagramSvg,
    renderFlowchartSvg,
  });
  if (familyRefs.seqWrap && familyRefs.fcWrap) {
    renderMatchTable(matchContainer, {
      seqWrap: familyRefs.seqWrap,
      fcWrap: familyRefs.fcWrap,
      closeupRefs,
      flowchartOptions: opts,
    });
  }
}

async function loadInstallSequence() {
  try {
    const resp = await fetch(INSTALL_SEQUENCE_URL, { cache: 'no-store' });
    if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
    installSequenceSource = await resp.text();
    installSequenceError = null;
  } catch (err) {
    installSequenceSource = null;
    installSequenceError = err instanceof Error ? err.message : String(err);
  }
  renderFamilySection();
}

function buildArrowheadPreviewTarget(spec) {
  const { kind = 'node', node } = spec;
  if (kind === 'diamond') {
    const box = { x: -5, y: 15, width: 34, height: 34 };
    const cx = box.x + box.width / 2;
    const cy = box.y + box.height / 2;
    const pts = `${cx},${box.y} ${box.x + box.width},${cy} ${cx},${box.y + box.height} ${box.x},${cy}`;
    return {
      target: { box, shape: 'diamond', linesCount: 0 },
      shapeSvg: `<polygon class="fc-shape fc-toned" points="${pts}"${nodeFillStyle('amber')}/>`,
    };
  }
  if (kind === 'composite') {
    const box = { x: 16, y: -10, width: 32, height: 42 };
    // Offset the 5 4 dash pattern so a 5px dash is centered right at (16, 11).
    return {
      target: { box, shape: 'subgraph', collapsed: false },
      shapeSvg: `<rect class="fc-sg" x="${box.x}" y="${box.y}" width="${box.width}" height="${box.height}" rx="10" style="stroke-dashoffset:2.62"/>`,
    };
  }
  const box = { x: node.x, y: node.y, width: node.w, height: node.h };
  const isToned = kind === 'toned';
  const cls = isToned ? 'fc-shape fc-toned' : 'fc-shape';
  const style = isToned ? nodeFillStyle('blue') : '';
  return {
    target: { box, shape: 'rect', linesCount: 1 },
    shapeSvg: `<rect class="${cls}" x="${node.x}" y="${node.y}" width="${node.w}" height="${node.h}" rx="10"${style}/>`,
  };
}

function buildPrimitivePreviewSvg(primitive, chartKind, radius, flat) {
  const vw = 24;
  const vh = 22;
  const zoom = 6;
  const rawTip = { x: 16, y: 11 };
  const dir = { x: 1, y: 0 };
  const isSeq = chartKind === 'sequence';
  const isOld = chartKind === 'old';
  const nodeStyle = !isSeq && flat ? 'flat' : 'elevated';
  const target = isSeq
    ? { box: { x: 16, y: -4, width: 10, height: 30 }, shape: 'rect' }
    : { box: { x: 16, y: -6, width: 14, height: 34 }, shape: 'rect', linesCount: 1 };
  const color = primitive === 'cross' ? 'var(--red)' : 'var(--muted)';
  const edgeCls = isSeq ? 'edge' : 'fc-edge';
  const bgSvg = isSeq
    ? `<rect class="canvas" width="${vw}" height="${vh}"/><rect class="lane" x="-6" y="-6" width="38" height="34" rx="10"/><line class="life" x1="21" y1="0" x2="21" y2="${vh}"/>`
    : `<rect class="canvas" width="${vw}" height="${vh}"/>`;
  const shapeSvg = isSeq
    ? `<rect class="act" x="16" y="-4" width="10" height="30" rx="3" style="fill:color-mix(in srgb,var(--blue) 22%,var(--card));stroke:color-mix(in srgb,var(--blue) 60%,transparent)"/>`
    : chartKind === 'state'
      ? `<rect class="fc-shape fc-toned" x="16" y="-6" width="14" height="34" rx="10"${nodeFillStyle('blue')}/>`
      : `<rect class="fc-shape" x="16" y="-6" width="14" height="34" rx="10"/>`;

  let edgeSvg;
  let headSvg;
  let layers;
  if (isOld) {
    const trim = primitive === 'arrow' ? 7 : primitive === 'circle' ? CIRCLE_HEAD_RADIUS * 2 : 0;
    edgeSvg = `<path class="fc-edge" d="M0,11 L${rawTip.x - trim},11" style="stroke:${color}"/>`;
    if (primitive === 'arrow') {
      headSvg = `<polygon class="fc-head-arrow" points="16,11 7,16 7,6" style="fill:${color}"/>`;
    } else if (primitive === 'open') {
      headSvg = `<path class="open" d="M7,6 L16,11 L7,16" style="stroke:${color}"/>`;
    } else if (primitive === 'cross') {
      const r = CROSS_HEAD_HALF;
      headSvg = `<path class="x" d="M${16 - r},${11 - r} l${r * 2},${r * 2} m0,-${r * 2} l-${r * 2},${r * 2}" style="stroke:${color}"/>`;
    } else {
      headSvg = `<circle class="fc-head-circle" cx="${16 - CIRCLE_HEAD_RADIUS}" cy="11" r="${CIRCLE_HEAD_RADIUS}" style="stroke:${color}"/>`;
    }
    layers = edgeSvg + headSvg + shapeSvg;
  } else {
    const headRadius = isSeq ? DEFAULT_ARROWHEAD_RADIUS : radius;
    const offset = edgeTargetOutwardOffset(target, rawTip, dir, nodeStyle);
    const tip = { x: rawTip.x - offset, y: rawTip.y };
    const trim = edgeHeadTrim(primitive, dir, headRadius);
    edgeSvg = `<path class="${edgeCls}" d="M0,11 L${tip.x - trim},11" style="stroke:${color}"/>`;
    headSvg = renderEdgeHead(primitive, tip, { x: tip.x - 1, y: tip.y }, color, headRadius);
    layers = edgeSvg + shapeSvg + headSvg;
  }

  const cls = `fc-svg ah-preview-svg${!isSeq && flat ? ' fc-flat' : ''}`;
  const label = `${chartKind} ${primitive} arrowhead`;
  return (
    `<svg class="${cls}" viewBox="0 0 ${vw} ${vh}" width="${vw * zoom}" height="${vh * zoom}" ` +
    `style="width:${vw * zoom}px;height:${vh * zoom}px;max-width:none;" role="img" aria-label="${label}">` +
    bgSvg +
    layers +
    `</svg>`
  );
}

function buildArrowheadPreviewSvg(spec, mode, radius, flat) {
  const vw = 24;
  const vh = 22;
  const zoom = 6;
  const { dir, start } = spec;
  const { target, shapeSvg } = buildArrowheadPreviewTarget(spec);
  const offset =
    mode === 'fixed' ? edgeTargetOutwardOffset(target, spec.tip, dir, flat ? 'flat' : 'elevated') : 0;
  const tip = { x: spec.tip.x - dir.x * offset, y: spec.tip.y - dir.y * offset };
  const trim = mode === 'old' ? 7 : arrowheadTrim(DEFAULT_ARROWHEAD_SIDE, radius);
  const endX = tip.x - dir.x * trim;
  const endY = tip.y - dir.y * trim;
  let headSvg;
  if (mode === 'old') {
    const px = -dir.y;
    const py = dir.x;
    const p1x = tip.x - dir.x * 9 + px * 5;
    const p1y = tip.y - dir.y * 9 + py * 5;
    const p2x = tip.x - dir.x * 9 - px * 5;
    const p2y = tip.y - dir.y * 9 - py * 5;
    headSvg = `<polygon class="fc-head-arrow" points="${tip.x},${tip.y} ${p1x},${p1y} ${p2x},${p2y}" style="fill:var(--muted)"/>`;
  } else {
    const d = buildRoundedArrowheadPath(tip, dir, DEFAULT_ARROWHEAD_SIDE, radius);
    headSvg = `<path class="fc-head-arrow" d="${d}" style="fill:var(--muted)"/>`;
  }
  const cls = `fc-svg ah-preview-svg${flat ? ' fc-flat' : ''}`;
  const modeLabel = mode === 'old' ? 'Old sharp 9×10' : mode === 'before' ? `Before r=${radius}` : `Fixed r=${radius}`;
  const label = `${modeLabel} arrowhead (${spec.name})`;
  const edgeSvg = `<path class="fc-edge" d="M${start.x},${start.y} L${endX},${endY}" style="stroke:var(--muted)"/>`;
  const layers = mode === 'fixed' ? edgeSvg + shapeSvg + headSvg : edgeSvg + headSvg + shapeSvg;
  return (
    `<svg class="${cls}" viewBox="0 0 ${vw} ${vh}" width="${vw * zoom}" height="${vh * zoom}" ` +
    `style="width:${vw * zoom}px;height:${vh * zoom}px;max-width:none;" role="img" aria-label="${label}">` +
    `<rect class="canvas" width="${vw}" height="${vh}"/>` +
    layers +
    `</svg>`
  );
}

function renderArrowheadShowcase(opts) {
  const body = document.getElementById('arrowhead-compare-body');
  const meta = document.getElementById('arrowhead-compare-meta');
  if (!body) return;
  const radius = opts.arrowheadRadius;
  const flat = opts.nodeStyle === 'flat';
  const nodeStrokeLabel = flat ? '1.25px flat' : '1px';
  if (meta) meta.textContent = `6× zoom · r=${radius} · ${nodeStrokeLabel}`;

  const rightNode = { x: 16, y: -6, w: 14, h: 34 };
  const groups = [
    {
      title: 'By target',
      specs: [
        { name: 'node border', kind: 'node', label: `Node (${nodeStrokeLabel} border) →`, tip: { x: 16, y: 11 }, dir: { x: 1, y: 0 }, start: { x: 2, y: 11 }, node: rightNode },
        { name: 'toned node', kind: 'toned', label: `Toned node (${nodeStrokeLabel}) →`, tip: { x: 16, y: 11 }, dir: { x: 1, y: 0 }, start: { x: 2, y: 11 }, node: rightNode },
        { name: 'choice diamond vertex', kind: 'diamond', label: `Choice diamond vertex (${nodeStrokeLabel}) ↓`, tip: { x: 12, y: 15 }, dir: { x: 0, y: 1 }, start: { x: 12, y: 2 } },
        { name: 'dashed composite frame', kind: 'composite', label: 'Dashed composite frame (1px) →', tip: { x: 16, y: 11 }, dir: { x: 1, y: 0 }, start: { x: 2, y: 11 } },
      ],
    },
    {
      title: 'By direction',
      specs: [
        { name: 'right', kind: 'node', label: 'Right →', tip: { x: 16, y: 11 }, dir: { x: 1, y: 0 }, start: { x: 2, y: 11 }, node: rightNode },
        { name: 'left', kind: 'node', label: 'Left ←', tip: { x: 8, y: 11 }, dir: { x: -1, y: 0 }, start: { x: 22, y: 11 }, node: { x: -6, y: -6, w: 14, h: 34 } },
        { name: 'down', kind: 'node', label: 'Down ↓', tip: { x: 12, y: 15 }, dir: { x: 0, y: 1 }, start: { x: 12, y: 2 }, node: { x: -6, y: 15, w: 36, h: 14 } },
        { name: 'up', kind: 'node', label: 'Up ↑', tip: { x: 12, y: 7 }, dir: { x: 0, y: -1 }, start: { x: 12, y: 20 }, node: { x: -6, y: -7, w: 36, h: 14 } },
      ],
    },
  ];
  const variants = [
    { mode: 'old', caption: 'Old 9×10' },
    { mode: 'before', caption: `Before r=${radius}` },
    { mode: 'fixed', caption: `Fixed r=${radius}` },
  ];
  const themes = [
    { label: 'Light', cls: 'ah-band ah-light' },
    { label: 'Dark', cls: 'ah-band dark ah-dark' },
  ];

  const seqCap = radius === DEFAULT_ARROWHEAD_RADIUS ? 'Sequence' : `Sequence (r=${DEFAULT_ARROWHEAD_RADIUS})`;
  const primitiveSpecs = [
    {
      kind: 'arrow',
      label: `Filled (->> / -->) · side ${DEFAULT_ARROWHEAD_SIDE}, r=${radius}`,
      cols: [
        { chart: 'old', caption: 'Old sharp 9×10' },
        { chart: 'sequence', caption: seqCap },
        { chart: 'flowchart', caption: 'Flowchart' },
        { chart: 'state', caption: 'State' },
      ],
    },
    {
      kind: 'open',
      label: `Open (-)) · 60°, side ${DEFAULT_ARROWHEAD_SIDE}, 1.6px`,
      cols: [
        { chart: 'old', caption: 'Old 9×10 open' },
        { chart: 'sequence', caption: 'Sequence' },
        { chart: 'flowchart', caption: 'Flowchart (shared)' },
        { chart: 'state', caption: 'State (shared)' },
      ],
    },
    {
      kind: 'cross',
      label: 'Cross (-x / --x) · 9×9, 1.8px',
      cols: [
        { chart: 'old', caption: 'Old 9×9 cross' },
        { chart: 'sequence', caption: 'Sequence' },
        { chart: 'flowchart', caption: 'Flowchart' },
        { chart: 'state', caption: 'State (shared)' },
      ],
    },
    {
      kind: 'circle',
      label: `Circle (--o) · r=${CIRCLE_HEAD_RADIUS}, 1.6px`,
      cols: [
        { chart: 'old', caption: 'Old r=4 circle' },
        { chart: 'sequence', caption: 'Sequence (shared)' },
        { chart: 'flowchart', caption: 'Flowchart' },
        { chart: 'state', caption: 'State (shared)' },
      ],
    },
  ];

  const wrap = document.createElement('div');
  wrap.className = 'ah-themes';
  for (const theme of themes) {
    const band = document.createElement('div');
    band.className = theme.cls;
    const title = document.createElement('div');
    title.className = 'ah-band-title';
    title.textContent = theme.label;
    band.append(title);

    const primSub = document.createElement('div');
    primSub.className = 'ah-sub-title';
    primSub.textContent = 'Shared primitives across chart types (src/arrows.ts)';
    const primGrid = document.createElement('div');
    primGrid.className = 'ah-prim-grid';
    for (const pSpec of primitiveSpecs) {
      const cell = document.createElement('div');
      cell.className = 'ah-dir-cell';
      const lbl = document.createElement('div');
      lbl.className = 'ah-dir-label';
      lbl.textContent = pSpec.label;
      const pair = document.createElement('div');
      pair.className = 'ah-pair';
      for (const col of pSpec.cols) {
        const item = document.createElement('div');
        item.className = 'ah-item';
        const svgHost = document.createElement('div');
        svgHost.className = 'flow ah-preview-wrap';
        svgHost.innerHTML = buildPrimitivePreviewSvg(pSpec.kind, col.chart, radius, flat);
        const cap = document.createElement('span');
        cap.className = 'ah-item-label';
        cap.textContent = col.caption;
        item.append(svgHost, cap);
        pair.append(item);
      }
      cell.append(lbl, pair);
      primGrid.append(cell);
    }
    band.append(primSub, primGrid);

    for (const group of groups) {
      const sub = document.createElement('div');
      sub.className = 'ah-sub-title';
      sub.textContent = group.title;
      const grid = document.createElement('div');
      grid.className = 'ah-dir-grid';

      for (const spec of group.specs) {
        const cell = document.createElement('div');
        cell.className = 'ah-dir-cell';
        const lbl = document.createElement('div');
        lbl.className = 'ah-dir-label';
        lbl.textContent = spec.label;
        const pair = document.createElement('div');
        pair.className = 'ah-pair';

        for (const variant of variants) {
          const item = document.createElement('div');
          item.className = 'ah-item';
          const svgHost = document.createElement('div');
          svgHost.className = 'flow ah-preview-wrap';
          svgHost.innerHTML = buildArrowheadPreviewSvg(spec, variant.mode, radius, flat);
          const cap = document.createElement('span');
          cap.className = 'ah-item-label';
          cap.textContent = variant.caption;
          item.append(svgHost, cap);
          pair.append(item);
        }

        cell.append(lbl, pair);
        grid.append(cell);
      }

      band.append(sub, grid);
    }

    wrap.append(band);
  }
  body.replaceChildren(wrap);
}

function renderStateSection() {
  const opts = renderOptions();
  const transparent = opts.canvasMode === 'transparent';

  renderArrowheadShowcase(opts);

  const heroStage = document.getElementById('state-hero-stage');
  const heroSource = document.getElementById('state-hero-source');
  const heroMeta = document.getElementById('state-hero-meta');
  if (heroStage && heroSource && heroMeta) {
    heroStage.classList.toggle('transparent-demo', transparent);
    heroSource.textContent = STATE_EXAMPLE;
    const res = renderInto(heroStage, STATE_EXAMPLE, opts, 'state');
    if (res.ok) {
      heroMeta.textContent = `${res.res.direction} · ${res.res.width}×${res.res.height} px · ${res.res.stateCount} states · ${res.res.transitionCount} transitions · ${res.ms} ms`;
    } else {
      heroMeta.textContent = 'Error';
    }
  }

  const lrStage = document.getElementById('state-hero-lr-stage');
  const lrMeta = document.getElementById('state-hero-lr-meta');
  if (lrStage && lrMeta) {
    lrStage.classList.toggle('transparent-demo', transparent);
    const res = renderInto1x(lrStage, STATE_EXAMPLE_LR, opts, 'state');
    if (res.ok) {
      lrMeta.textContent = `${res.res.direction} · ${res.res.width}×${res.res.height} px · 1:1 · ${res.ms} ms`;
    } else {
      lrMeta.textContent = 'Error';
    }
  }

  const pairFcStage = document.getElementById('fc-vs-state-fc-stage');
  const pairFcMeta = document.getElementById('fc-vs-state-fc-meta');
  if (pairFcStage && pairFcMeta) {
    pairFcStage.classList.toggle('transparent-demo', transparent);
    const res = renderInto1x(pairFcStage, NICKS_CHART, opts, 'flowchart');
    pairFcMeta.textContent = res.ok
      ? `${res.res.width}×${res.res.height} px · 1:1 · ${res.res.nodeCount} nodes`
      : 'Error';
  }

  const pairStStage = document.getElementById('fc-vs-state-st-stage');
  const pairStMeta = document.getElementById('fc-vs-state-st-meta');
  if (pairStStage && pairStMeta) {
    pairStStage.classList.toggle('transparent-demo', transparent);
    const res = renderInto1x(pairStStage, STATE_EXAMPLE, opts, 'state');
    pairStMeta.textContent = res.ok
      ? `${res.res.width}×${res.res.height} px · 1:1 · ${res.res.stateCount} states`
      : 'Error';
  }

  renderSampleList('state-gallery-list', STATE_GALLERY, 'state');
}

function renderAll() {
  syncControls();
  renderStateSection();
  renderFamilySection();
  renderComparison();
  renderEditor();
  renderGallery();
}

function initControls() {
  document.querySelectorAll('.seg[data-control]').forEach((group) => {
    const key = group.dataset.control;
    group.querySelectorAll('button[data-value]').forEach((btn) => {
      btn.addEventListener('click', () => {
        state[key] = btn.dataset.value;
        saveState();
        renderAll();
      });
    });
  });

  document.getElementById('reset-defaults').addEventListener('click', () => {
    Object.assign(state, DEFAULTS);
    saveState();
    renderAll();
  });

  const editorInput = document.getElementById('editor-input');
  editorInput.value = NICKS_CHART;
  editorInput.addEventListener('input', () => renderEditor());

  const openInEditor = (src) => {
    editorInput.value = src;
    renderEditor();
    document.getElementById('editor-section').scrollIntoView({ behavior: 'smooth' });
  };
  const heroOpen = document.getElementById('state-hero-open');
  if (heroOpen) heroOpen.addEventListener('click', () => openInEditor(STATE_EXAMPLE));
  const heroLrOpen = document.getElementById('state-hero-lr-open');
  if (heroLrOpen) heroLrOpen.addEventListener('click', () => openInEditor(STATE_EXAMPLE_LR));

  const presetRow = document.getElementById('preset-row');
  const presets = [
    { label: 'State example', src: STATE_EXAMPLE },
    { label: 'State (LR)', src: STATE_EXAMPLE_LR },
    { label: 'State error', src: STATE_GALLERY.find((s) => s.id === 'state-error-preview').source },
    { label: "Nick's chart", src: NICKS_CHART },
    { label: 'Sequence chart', getSrc: () => installSequenceSource || 'sequenceDiagram\n  participant A as Client\n  participant B as Server\n  A->>B: Request\n  B-->>A: Response' },
    { label: 'All shapes', src: SAMPLES.find((s) => s.id === 'all-shapes').source },
    { label: 'Edges & &', src: SAMPLES.find((s) => s.id === 'all-edges').source },
    { label: 'Subgraphs', src: SAMPLES.find((s) => s.id === 'subgraphs').source },
    { label: 'Cycles & loop', src: SAMPLES.find((s) => s.id === 'cycles-loops').source },
    { label: 'classDef', src: SAMPLES.find((s) => s.id === 'styling-directives').source },
    { label: 'XSS test', src: SAMPLES.find((s) => s.id === 'escaping-safety').source },
    { label: 'Syntax error', src: SAMPLES.find((s) => s.id === 'error-preview').source },
  ];
  for (const p of presets) {
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = 'preset-btn';
    btn.textContent = p.label;
    btn.addEventListener('click', () => {
      editorInput.value = p.getSrc ? p.getSrc() : p.src;
      renderEditor();
    });
    presetRow.append(btn);
  }

  document.getElementById('copy-svg').addEventListener('click', async () => {
    if (!lastRenderedSvg) return;
    try {
      await navigator.clipboard.writeText(lastRenderedSvg);
      const btn = document.getElementById('copy-svg');
      btn.textContent = 'Copied!';
      setTimeout(() => {
        btn.textContent = 'Copy SVG';
      }, 1200);
    } catch {
      // clipboard unavailable
    }
  });
}

function initLiveReload() {
  if (typeof EventSource !== 'function') return;
  const statusEl = document.getElementById('live-status');
  const connect = () => {
    const es = new EventSource('./events');
    es.addEventListener('reload', () => {
      location.reload();
    });
    es.onerror = () => {
      es.close();
      if (statusEl) statusEl.style.opacity = '0.6';
      setTimeout(connect, 1500);
    };
    es.onopen = () => {
      if (statusEl) statusEl.style.opacity = '1';
    };
  };
  connect();
}

initControls();
renderAll();
loadInstallSequence();
initLiveReload();
