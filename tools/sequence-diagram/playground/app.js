import { renderSequenceDiagramSvg } from './src/index.ts';
import { renderFlowchartSvg } from './src/flowchart-renderer.ts';
import { ICONS_IMAGES_ANIMATION_SAMPLES, NAMED_SHAPES_SAMPLES, NICKS_CHART, SAMPLES } from './samples.js';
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

function renderOptions(overrides = {}) {
  return {
    edgeStyle: state.edgeStyle,
    decisionStyle: state.decisionStyle,
    colorMode: state.colorMode,
    canvasMode: state.canvasMode,
    nodeStyle: state.nodeStyle,
    outcomeLabelStyle: state.outcomeLabelStyle,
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
    const current = state[key];
    group.querySelectorAll('button[data-value]').forEach((btn) => {
      btn.classList.toggle('active', btn.dataset.value === current);
    });
  });
}

function renderInto(container, source, opts) {
  container.replaceChildren();
  try {
    const t0 = performance.now();
    const res = renderFlowchartSvg(source, opts);
    const ms = (performance.now() - t0).toFixed(1);
    const wrap = document.createElement('div');
    wrap.className = 'flow';
    wrap.innerHTML = res.svg;
    container.append(wrap);
    return { ok: true, res, ms };
  } catch (err) {
    const box = document.createElement('div');
    box.className = 'error-box';
    box.textContent = err instanceof Error ? err.message : String(err);
    container.append(box);
    return { ok: false, error: err };
  }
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
  const result = renderInto(stage, input.value, renderOptions());
  out.replaceChildren(stage);

  if (result.ok) {
    lastRenderedSvg = result.res.svg;
    stats.textContent = `${result.res.direction} · ${result.res.nodeCount} nodes · ${result.res.edgeCount} edges · ${result.res.subgraphCount} subgraphs · ${result.res.width}×${result.res.height} · ${result.ms} ms`;
  } else {
    lastRenderedSvg = '';
    stats.textContent = 'Parse error (see message below)';
  }
}

function renderSampleList(listId, samples) {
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
        renderInto(stage, item.source, opts);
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
      sh.textContent = 'Shared Mermaid body (with flowchart/graph TD, TB, BT, LR, RL)';
      const pre = document.createElement('pre');
      pre.textContent = sample.multiDirection[0].source;
      srcPane.append(sh, pre);
      card.append(srcPane);
    } else {
      const body = document.createElement('div');
      body.className = 'sample-body';

      const stage = document.createElement('div');
      stage.className = `diagram-stage${opts.canvasMode === 'transparent' ? ' transparent-demo' : ''}`;
      renderInto(stage, sample.source, opts);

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

function renderAll() {
  syncControls();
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

  const presetRow = document.getElementById('preset-row');
  const presets = [
    { label: "Nick's chart", src: NICKS_CHART },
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
      editorInput.value = p.src;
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
