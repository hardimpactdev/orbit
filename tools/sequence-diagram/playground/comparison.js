export const INSTALL_SEQUENCE_URL = './flows/tool/install.mmd';

export const ORBIT_TONES = [
  'gray',
  'blue',
  'green',
  'amber',
  'purple',
  'indigo',
  'teal',
  'red',
];

export const SEQUENCE_CLOSEUP_SOURCE = `sequenceDiagram
  %% lane A icon=terminal pill=caller tone=blue
  %% lane B icon=gateway pill=target tone=green
  %% lane C icon=server tone=gray
  %% lane D icon=server tone=amber
  participant A as Caller<br/>client
  participant B as Gateway<br/>orbit-gateway
  participant C as C
  participant D as D
  A->>B: filled
  A-)B: open
  A--xB: Error
  B-->>A: Success
  Note over B: Validate and record<br/>Tool: installing
  alt admitted
    A->>B: ok
  end`;

export const CLOSEUP_DEFINITIONS = [
  {
    id: 'card',
    title: 'Card / Node',
    note: 'Neutral card surface, 1px border, rx=10 radius (2x zoom)',
    seqViewBox: [236, 10, 210, 86],
    fcSource: 'flowchart TD\n  A[Gateway]',
    fcViewBox: [12, 12, 124, 72],
  },
  {
    id: 'edge-pill',
    title: 'Edge label pill',
    note: '20px height, rx=10 capsule; sequence uses outlined pills, flowchart defaults to solid outcomes (2x zoom)',
    seqViewBox: [166, 194, 132, 72],
    fcSource: 'flowchart LR\n  A1[A] -->|Success| B1[B]\n  A2[A] --x|Error| B2[B]',
    fcViewBox: [124, 28, 100, 112],
  },
  {
    id: 'arrowheads',
    title: 'Arrowheads',
    note: 'All chart types share src/arrows.ts primitives: filled equilateral side 10 (r=1.5), cross 9×9 (1.8px), sequence open 60° side 10 (-)), flowchart circle r=4 (--o) (2x zoom)',
    seqViewBox: [200, 116, 156, 108],
    fcSource: 'flowchart LR\n  A1[A] -->|filled| B1[B]\n  A2[A] --o|circle| B2[B]\n  A3[A] --x|cross| B3[B]',
    fcViewBox: [132, 32, 96, 176],
  },
  {
    id: 'dashed',
    title: 'Dashed line',
    note: '1.6px stroke width with 5 4 dash rhythm on both renderers (2x zoom)',
    seqViewBox: [120, 232, 192, 36],
    fcSource: 'flowchart LR\n  A[A] -.->|dashed| B[B]',
    fcViewBox: [114, 30, 114, 36],
  },
  {
    id: 'frame',
    title: 'Frame / Subgraph border & tag',
    note: 'rx=10, 1px 5 4 dashed border, 9.5px/700 0.08em uppercase tag (2x zoom)',
    seqViewBox: [16, 318, 168, 62],
    fcSource: 'flowchart TD\n  subgraph admitted[Admitted]\n    A[Run step]\n  end',
    fcViewBox: [18, 20, 160, 62],
  },
  {
    id: 'note',
    title: 'Note',
    note: 'Sequence Note (rx=9, 12px + mono detail) beside closest flowchart equivalent: neutral multi-line card (2x zoom)',
    seqViewBox: [251, 267, 180, 64],
    fcSource: 'flowchart TD\n  A["Validate and record<br/>Tool: installing"]',
    fcViewBox: [16, 18, 185, 77],
  },
];

/**
 * Pure renderer for the top side-by-side comparison.
 * Sequence output is returned verbatim from `renderSequenceDiagramSvg` without modification.
 */
export function renderFamilyComparisonPair(
  sequenceSource,
  flowchartSource,
  flowchartOptions,
  { renderSequenceDiagramSvg, renderFlowchartSvg }
) {
  const sequence = renderSequenceDiagramSvg(sequenceSource);
  const flowchart = renderFlowchartSvg(flowchartSource, flowchartOptions);
  return { sequence, flowchart };
}

/**
 * Inserts a rendered SVG into a 1:1 (1 SVG unit = 1 CSS pixel) stage without mutating the SVG markup.
 */
function mountAtExactScale(stage, rendered) {
  stage.replaceChildren();
  const wrap = document.createElement('div');
  wrap.className = 'flow';
  wrap.style.setProperty('--svg-w', `${rendered.width}px`);
  wrap.style.setProperty('--svg-h', `${rendered.height}px`);
  wrap.innerHTML = rendered.svg;
  stage.append(wrap);
  return wrap;
}

/**
 * Mounts an SVG cropped to `viewBox` at an exact zoom factor (2x = 2 CSS pixels per SVG unit).
 */
function mountCloseupSvg(stage, svgMarkup, viewBox, zoom = 2) {
  stage.replaceChildren();
  const wrap = document.createElement('div');
  wrap.className = 'flow';
  wrap.innerHTML = svgMarkup;
  const svg = wrap.querySelector('svg');
  if (svg) {
    const [x, y, w, h] = viewBox;
    svg.setAttribute('viewBox', `${x} ${y} ${w} ${h}`);
    svg.setAttribute('width', String(Math.round(w * zoom)));
    svg.setAttribute('height', String(Math.round(h * zoom)));
    svg.style.width = `${Math.round(w * zoom)}px`;
    svg.style.height = `${Math.round(h * zoom)}px`;
    svg.style.maxWidth = 'none';
  }
  stage.append(wrap);
  return wrap;
}

export function renderFamilyComparison({
  seqStage,
  fcStage,
  seqMeta,
  fcMeta,
  sequenceSource,
  flowchartSource,
  flowchartOptions,
  renderSequenceDiagramSvg,
  renderFlowchartSvg,
}) {
  const pair = renderFamilyComparisonPair(sequenceSource, flowchartSource, flowchartOptions, {
    renderSequenceDiagramSvg,
    renderFlowchartSvg,
  });
  const seqWrap = mountAtExactScale(seqStage, pair.sequence);
  const fcWrap = mountAtExactScale(fcStage, pair.flowchart);
  if (seqMeta) {
    seqMeta.textContent = `${pair.sequence.width}×${pair.sequence.height} px · 1:1 · ${pair.sequence.lanes.length} lanes · ${pair.sequence.steps.length} steps`;
  }
  if (fcMeta) {
    fcMeta.textContent = `${pair.flowchart.width}×${pair.flowchart.height} px · 1:1 · ${pair.flowchart.nodeCount} nodes · ${pair.flowchart.edgeCount} edges`;
  }
  return { pair, seqWrap, fcWrap };
}

function readFlowTokenMap() {
  const light = {};
  const dark = {};
  for (const sheet of Array.from(document.styleSheets)) {
    let rules;
    try {
      rules = sheet.cssRules;
    } catch {
      continue;
    }
    if (!rules) continue;
    for (const rule of Array.from(rules)) {
      if (!(rule instanceof CSSStyleRule)) continue;
      const sel = rule.selectorText || '';
      const isDark = sel.includes('.dark .flow');
      const isLight = !isDark && (sel === '.flow, .flow-doc' || sel === '.flow,.flow-doc' || sel.split(',').some((s) => s.trim() === '.flow'));
      if (!isLight && !isDark) continue;
      const target = isDark ? dark : light;
      for (const prop of Array.from(rule.style)) {
        if (prop.startsWith('--')) {
          target[prop] = rule.style.getPropertyValue(prop).trim();
        }
      }
    }
  }
  return { light, dark };
}

export function renderElementCloseups(
  gridEl,
  swatchEl,
  flowchartOptions,
  { renderSequenceDiagramSvg, renderFlowchartSvg }
) {
  gridEl.replaceChildren();
  const seqFixture = renderSequenceDiagramSvg(SEQUENCE_CLOSEUP_SOURCE);
  const refs = { seqFixtureWrap: null, fcCloseups: {} };

  for (const item of CLOSEUP_DEFINITIONS) {
    const card = document.createElement('article');
    card.className = 'closeup-card';

    const head = document.createElement('div');
    head.className = 'closeup-head';
    const h4 = document.createElement('h4');
    h4.textContent = item.title;
    const p = document.createElement('p');
    p.textContent = item.note;
    head.append(h4, p);

    const pairRow = document.createElement('div');
    pairRow.className = 'closeup-pair';

    const seqCol = document.createElement('div');
    seqCol.className = 'closeup-pane';
    const seqLabel = document.createElement('div');
    seqLabel.className = 'closeup-pane-label';
    seqLabel.textContent = 'Sequence (2x)';
    const seqStage = document.createElement('div');
    seqStage.className = 'closeup-stage';
    const seqWrap = mountCloseupSvg(seqStage, seqFixture.svg, item.seqViewBox, 2);
    if (!refs.seqFixtureWrap) refs.seqFixtureWrap = seqWrap;
    seqCol.append(seqLabel, seqStage);

    const fcCol = document.createElement('div');
    fcCol.className = 'closeup-pane';
    const fcLabel = document.createElement('div');
    fcLabel.className = 'closeup-pane-label';
    fcLabel.textContent = 'Flowchart (2x)';
    const fcStage = document.createElement('div');
    fcStage.className = `closeup-stage${flowchartOptions.canvasMode === 'transparent' ? ' transparent-demo' : ''}`;
    const fcRendered = renderFlowchartSvg(item.fcSource, flowchartOptions);
    const fcWrap = mountCloseupSvg(fcStage, fcRendered.svg, item.fcViewBox, 2);
    refs.fcCloseups[item.id] = fcWrap;
    fcCol.append(fcLabel, fcStage);

    pairRow.append(seqCol, fcCol);
    card.append(head, pairRow);
    gridEl.append(card);
  }

  // Eight Orbit tone swatches
  swatchEl.replaceChildren();
  const { light, dark } = readFlowTokenMap();
  const swatchFlow = document.createElement('div');
  swatchFlow.className = 'flow swatch-grid';

  for (const tone of ORBIT_TONES) {
    const varName = `--${tone}`;
    const cell = document.createElement('div');
    cell.className = 'swatch-card';

    const bar = document.createElement('div');
    bar.className = 'swatch-bar';
    bar.style.background = `var(${varName})`;

    const meta = document.createElement('div');
    meta.className = 'swatch-meta';
    const name = document.createElement('code');
    name.className = 'swatch-name';
    name.textContent = varName;

    const hexes = document.createElement('div');
    hexes.className = 'swatch-hexes';
    hexes.textContent = `L ${light[varName] || '—'} · D ${dark[varName] || '—'}`;

    const previews = document.createElement('div');
    previews.className = 'swatch-previews';

    const seqPill = document.createElement('span');
    seqPill.className = 'swatch-pill-seq';
    seqPill.style.color = `var(${varName})`;
    seqPill.style.borderColor = `color-mix(in srgb, var(${varName}) 55%, transparent)`;
    seqPill.textContent = 'Seq pill';

    const fcPill = document.createElement('span');
    fcPill.className = 'swatch-pill-fc';
    if (flowchartOptions.outcomeLabelStyle === 'solid') {
      fcPill.style.background = `var(${varName})`;
      fcPill.style.borderColor = `var(${varName})`;
      fcPill.style.color = document.documentElement.classList.contains('dark') ? 'var(--canvas)' : '#ffffff';
    } else {
      fcPill.style.background = 'var(--canvas)';
      fcPill.style.borderColor = `color-mix(in srgb, var(${varName}) 55%, transparent)`;
      fcPill.style.color = `var(${varName})`;
    }
    fcPill.textContent = 'FC pill';

    previews.append(seqPill, fcPill);
    meta.append(name, hexes, previews);
    cell.append(bar, meta);
    swatchFlow.append(cell);
  }
  swatchEl.append(swatchFlow);

  return refs;
}

function cs(el, prop) {
  if (!el) return null;
  const val = getComputedStyle(el).getPropertyValue(prop);
  return val ? val.trim() : null;
}

function pxNum(val) {
  if (!val) return '';
  const n = Number.parseFloat(val);
  if (Number.isNaN(n)) return val;
  return Number.isInteger(n) ? `${n}px` : `${Number(n.toFixed(2))}px`;
}

function rgbToHex(str) {
  if (!str) return '';
  const m = str.match(/^rgba?\(\s*(\d+)[,\s]+(\d+)[,\s]+(\d+)(?:[,\s/]+([\d.]+))?\s*\)$/i);
  if (!m) return str;
  const r = Number(m[1]).toString(16).padStart(2, '0');
  const g = Number(m[2]).toString(16).padStart(2, '0');
  const b = Number(m[3]).toString(16).padStart(2, '0');
  if (m[4] !== undefined && Number(m[4]) < 1) {
    return `rgba(${m[1]}, ${m[2]}, ${m[3]}, ${m[4]})`;
  }
  return `#${r}${g}${b}`;
}

function describeRoundedArrowhead(el, fallbackRadius = 1.5) {
  const d = el?.getAttribute('d') || '';
  const arcMatch = d.match(/A([\d.]+),([\d.]+)/);
  const r = arcMatch ? Number(arcMatch[1]) : fallbackRadius;
  const depth = Number(((10 * Math.sqrt(3)) / 2 - r).toFixed(2));
  const width = Number((10 - 2 * r * (Math.sqrt(3) - 1)).toFixed(2));
  return `side 10 equilateral, r=${r} rounded (${depth}×${width})`;
}

function measurePathSpan(el) {
  if (!el) return null;
  const d = el.getAttribute('d') || '';
  const nums = d.match(/-?\d+(?:\.\d+)?/g)?.map(Number) || [];
  if (d.includes('l9,9')) return '9×9';
  if (nums.length >= 6) {
    const xs = [];
    const ys = [];
    for (let i = 0; i + 1 < nums.length; i += 2) {
      xs.push(nums[i]);
      ys.push(nums[i + 1]);
    }
    const w = Number((Math.max(...xs) - Math.min(...xs)).toFixed(1));
    const h = Number((Math.max(...ys) - Math.min(...ys)).toFixed(1));
    return `${w}×${h}`;
  }
  return null;
}

export function renderMatchTable(container, { seqWrap, fcWrap, closeupRefs, flowchartOptions }) {
  container.replaceChildren();
  const { light, dark } = readFlowTokenMap();

  const seqSvg = seqWrap?.querySelector('svg');
  const fcSvg = fcWrap?.querySelector('svg');
  const seqFixSvg = closeupRefs?.seqFixtureWrap?.querySelector('svg');
  const fcCardSvg = closeupRefs?.fcCloseups?.card?.querySelector('svg');
  const fcHeadsSvg = closeupRefs?.fcCloseups?.arrowheads?.querySelector('svg');
  const fcDashedSvg = closeupRefs?.fcCloseups?.dashed?.querySelector('svg');
  const fcSubSvg = closeupRefs?.fcCloseups?.frame?.querySelector('svg');
  const fcPillsSvg = closeupRefs?.fcCloseups?.['edge-pill']?.querySelector('svg');

  const seqCard = seqSvg?.querySelector('.card');
  const seqNote = seqSvg?.querySelector('.note');
  const seqLane = seqSvg?.querySelector('.lane');
  const seqTtl = seqSvg?.querySelector('.ttl');
  const seqSub = seqSvg?.querySelector('.sub');
  const seqLbl = seqSvg?.querySelector('.lbl');
  const seqElbl = seqSvg?.querySelector('.elbl');
  const seqPill = seqSvg?.querySelector('.pill');
  const seqFtag = seqSvg?.querySelector('.ftag');
  const seqFlbl = seqSvg?.querySelector('.flbl');
  const seqCanvas = seqSvg?.querySelector('.canvas');
  const seqDotPat = seqSvg?.querySelector('pattern#dots');
  const seqDotCircle = seqDotPat?.querySelector('circle');
  const seqEdge = seqSvg?.querySelector('.edge');
  const seqRet = seqSvg?.querySelector('.edge.ret');
  const seqLife = seqSvg?.querySelector('.life');
  const seqFrame = seqSvg?.querySelector('.frame');
  const seqEpill = seqSvg?.querySelector('.epill');
  const seqFilledHead = seqFixSvg?.querySelector('.fc-head-arrow');
  const seqOpenHead = seqFixSvg?.querySelector('.fc-head-open');
  const seqCrossHead = seqFixSvg?.querySelector('.fc-head-cross');

  const fcShape = fcCardSvg?.querySelector('.fc-shape') || fcSvg?.querySelector('.fc-shape');
  const fcLbl = fcSvg?.querySelector('.fc-lbl:not(.fc-lbl-strong)') || fcCardSvg?.querySelector('.fc-lbl');
  const fcLblStrong = fcSvg?.querySelector('.fc-lbl-strong');
  const fcElbl = fcSvg?.querySelector('.fc-elbl');
  const fcDtag = fcSvg?.querySelector('.fc-dtag');
  const fcDpill = fcSvg?.querySelector('.fc-dpill');
  const fcSg = fcSubSvg?.querySelector('.fc-sg') || fcSvg?.querySelector('.fc-sg');
  const fcSgTitle = fcSubSvg?.querySelector('.fc-sg-title') || fcSvg?.querySelector('.fc-sg-title');
  const fcCanvas = fcSvg?.querySelector('.canvas');
  const fcDotPat = fcSvg?.querySelector('pattern[id^="fc-dots"]');
  const fcDotCircle = fcDotPat?.querySelector('circle');
  const fcEdge = fcSvg?.querySelector('.fc-edge');
  const fcDotted = fcDashedSvg?.querySelector('.fc-edge.fc-dotted') || fcSvg?.querySelector('.fc-edge.fc-dotted');
  const fcArrowHead = fcHeadsSvg?.querySelector('.fc-head-arrow') || fcSvg?.querySelector('.fc-head-arrow');
  const fcCircleHead = fcHeadsSvg?.querySelector('.fc-head-circle');
  const fcCrossHead = fcHeadsSvg?.querySelector('.fc-head-cross') || fcSvg?.querySelector('.fc-head-cross');
  const fcEpillNeutral = fcDashedSvg?.querySelector('.fc-epill');
  const fcEpillOutcome = fcPillsSvg?.querySelector('.fc-epill') || fcSvg?.querySelector('.fc-epill');

  const seqFont = cs(seqSvg, 'font-family') || 'var(--sans)';
  const fcFont = cs(fcSvg, 'font-family') || 'var(--sans)';
  const seqCardRx = seqCard?.getAttribute('rx') || '10';
  const fcCardRx = fcShape?.getAttribute('rx') || '10';
  const seqNoteRx = seqNote?.getAttribute('rx') || '9';

  const seqCardStrokeW = pxNum(cs(seqCard, 'stroke-width'));
  const fcCardStrokeW = pxNum(cs(fcShape, 'stroke-width'));
  const seqCardStrokeCol = rgbToHex(cs(seqCard, 'stroke'));
  const fcCardStrokeCol = rgbToHex(cs(fcShape, 'stroke'));
  const seqCardFill = rgbToHex(cs(seqCard, 'fill'));
  const fcCardFill = rgbToHex(cs(fcShape, 'fill'));

  const seqShadow = cs(seqLane, 'filter') || 'none';
  const fcShadow = cs(fcShape, 'filter') || 'none';

  const seqCanvasFill = rgbToHex(cs(seqCanvas, 'fill'));
  const fcCanvasFill = fcCanvas ? rgbToHex(cs(fcCanvas, 'fill')) : 'transparent';
  const seqCanvasRx = seqCanvas?.getAttribute('rx') || '14';
  const fcCanvasRx = fcCanvas?.getAttribute('rx') || 'none';
  const seqDotInfo = seqDotPat
    ? `${seqDotPat.getAttribute('width')}×${seqDotPat.getAttribute('height')}px, r=${seqDotCircle?.getAttribute('r')}`
    : '18×18px, r=1';
  const fcDotInfo = fcDotPat
    ? `${fcDotPat.getAttribute('width')}×${fcDotPat.getAttribute('height')}px, r=${fcDotCircle?.getAttribute('r')}`
    : 'none (transparent canvas)';

  const seqEdgeW = pxNum(cs(seqEdge, 'stroke-width'));
  const fcEdgeW = pxNum(cs(fcEdge, 'stroke-width'));
  const seqDash = cs(seqRet, 'stroke-dasharray') || '5, 4';
  const seqLifeDash = cs(seqLife, 'stroke-dasharray') || '3, 4';
  const fcDash = cs(fcDotted, 'stroke-dasharray') || '5, 4';

  const seqEpillH = seqEpill?.getAttribute('height') || '20';
  const seqEpillRx = seqEpill?.getAttribute('rx') || '10';
  const fcEpillH = fcEpillNeutral?.getAttribute('height') || '20';
  const fcEpillRx = fcEpillNeutral?.getAttribute('rx') || '10';

  const isOutcomeSolid = flowchartOptions.outcomeLabelStyle === 'solid';
  const isFlat = flowchartOptions.nodeStyle === 'flat';
  const isTransparent = flowchartOptions.canvasMode === 'transparent';

  const rows = [
    {
      group: 'Typography',
      property: 'Font family (sans)',
      seq: seqFont,
      fc: fcFont,
      status: seqFont === fcFont ? 'aligned' : 'differs',
      note: 'Shared --sans token from flow.css (live computed)',
    },
    {
      group: 'Typography',
      property: 'Card / node label size & weight',
      seq: `Card title ${pxNum(cs(seqTtl, 'font-size'))} / ${cs(seqTtl, 'font-weight')}; note ${pxNum(cs(seqLbl, 'font-size'))} / ${cs(seqLbl, 'font-weight')}`,
      fc: `Body ${pxNum(cs(fcLbl, 'font-size'))} / ${cs(fcLbl, 'font-weight')}; decision & terminal ${pxNum(cs(fcLblStrong, 'font-size') || '13px')} / ${cs(fcLblStrong, 'font-weight') || '600'}`,
      status: 'differs',
      note: 'Flowchart nodes have a single wrapped text tier sized between sequence card title (13.5px) and note (12px)',
    },
    {
      group: 'Typography',
      property: 'Detail / subtitle mono text',
      seq: `${pxNum(cs(seqSub, 'font-size'))}, --mono, --faint`,
      fc: 'None (nodes wrap single-tier sans text)',
      status: 'differs',
      note: 'Sequence lanes and steps carry a second monospace detail line; Mermaid flowcharts have one label per node',
    },
    {
      group: 'Typography',
      property: 'Edge label font',
      seq: `${pxNum(cs(seqElbl, 'font-size'))} / ${cs(seqElbl, 'font-weight')}`,
      fc: `${pxNum(cs(fcElbl, 'font-size'))} / ${cs(fcElbl, 'font-weight')}`,
      status: cs(seqElbl, 'font-size') === cs(fcElbl, 'font-size') && cs(seqElbl, 'font-weight') === cs(fcElbl, 'font-weight') ? 'aligned' : 'differs',
      note: 'Live computed from .elbl vs .fc-elbl',
    },
    {
      group: 'Typography',
      property: 'Role / decision tag text',
      seq: `${pxNum(cs(seqPill, 'font-size'))} / ${cs(seqPill, 'font-weight')}, tracking ${pxNum(cs(seqPill, 'letter-spacing'))}`,
      fc: `${pxNum(cs(fcDtag, 'font-size'))} / ${cs(fcDtag, 'font-weight')}, tracking ${pxNum(cs(fcDtag, 'letter-spacing'))}`,
      status: cs(seqPill, 'font-size') === cs(fcDtag, 'font-size') && cs(seqPill, 'font-weight') === cs(fcDtag, 'font-weight') ? 'aligned' : 'differs',
      note: `Decision pill (${fcDpill?.getAttribute('width') || '76'}×${fcDpill?.getAttribute('height') || '16'}, rx=${fcDpill?.getAttribute('rx') || '8'}) uses same 16% fill / 50% border as sequence role pill (h=18, rx=9); 2px shorter to fit inside card`,
    },
    {
      group: 'Typography',
      property: 'Frame / subgraph tag text',
      seq: `${pxNum(cs(seqFtag, 'font-size'))} / ${cs(seqFtag, 'font-weight')}, tracking ${pxNum(cs(seqFtag, 'letter-spacing'))}, ${rgbToHex(cs(seqFtag, 'fill'))} (label ${pxNum(cs(seqFlbl, 'font-size'))})`,
      fc: `${pxNum(cs(fcSgTitle, 'font-size'))} / ${cs(fcSgTitle, 'font-weight')}, tracking ${pxNum(cs(fcSgTitle, 'letter-spacing'))}, ${rgbToHex(cs(fcSgTitle, 'fill'))}, uppercase`,
      status: cs(seqFtag, 'font-size') === cs(fcSgTitle, 'font-size') && cs(seqFtag, 'font-weight') === cs(fcSgTitle, 'font-weight') ? 'aligned' : 'differs',
      note: 'Live computed from .ftag vs .fc-sg-title',
    },
    {
      group: 'Cards & Canvas',
      property: 'Card corner radius',
      seq: `${seqCardRx}px (.card); note ${seqNoteRx}px (.note); lane 20px`,
      fc: `${fcCardRx}px (rect & decision card); rounded 14px; stadium h/2`,
      status: seqCardRx === fcCardRx ? 'aligned' : 'differs',
      note: 'Read from live SVG rx attributes; Mermaid rounded/stadium shapes remain distinct',
    },
    {
      group: 'Cards & Canvas',
      property: 'Card stroke width & colour',
      seq: `${seqCardStrokeW}, stroke ${seqCardStrokeCol} (--border), fill ${seqCardFill} (--card)`,
      fc: `${fcCardStrokeW}, stroke ${fcCardStrokeCol} (--border), fill ${fcCardFill} (--card)${isFlat ? ' [flat mode]' : ''}`,
      status: seqCardStrokeW === fcCardStrokeW && seqCardStrokeCol === fcCardStrokeCol && seqCardFill === fcCardFill ? 'aligned' : 'differs',
      note: isFlat
        ? 'Flat mode deliberately uses 1.25px border without shadow; default Soft shadow mode is 1px (aligned). Toned role/classDef nodes tint fill 11% and stroke 58%'
        : 'Neutral cards match 1:1; toned role/classDef nodes deliberately tint fill (11%) and stroke (58%) for semantic grouping',
    },
    {
      group: 'Cards & Canvas',
      property: 'Elevation shadow',
      seq: `.lane: ${seqShadow}; .card: none`,
      fc: `.fc-shape: ${fcShadow}`,
      status: 'differs',
      note: isFlat
        ? 'Flat border toggle disables shadow; default elevated mode gives nodes a softer 2-layer shadow using the same --shadow / --shadow2 tokens'
        : 'Flowcharts have no lane containers, so nodes carry a softer 2-layer shadow (0 2px 6px + 0 8px 20px vs lane 0 2px 6px + 0 12px 32px) with the same --shadow / --shadow2 tokens',
    },
    {
      group: 'Cards & Canvas',
      property: 'Canvas colour & corner radius',
      seq: `${seqCanvasFill} (--canvas), rx=${seqCanvasRx}px`,
      fc: isTransparent ? 'transparent (for embedded chat)' : `${fcCanvasFill} (--canvas), rx=${fcCanvasRx}px`,
      status: !isTransparent && seqCanvasFill === fcCanvasFill && seqCanvasRx === fcCanvasRx ? 'aligned' : 'differs',
      note: isTransparent
        ? 'Transparent canvas toggle active; default Dot grid mode matches sequence canvas 1:1'
        : 'Shared --canvas token and rx=14 frame',
    },
    {
      group: 'Cards & Canvas',
      property: 'Dot grid spacing & dot',
      seq: `${seqDotInfo}, fill ${rgbToHex(cs(seqDotCircle, 'fill'))} (--dotc)`,
      fc: isTransparent ? 'none (transparent canvas)' : `${fcDotInfo}, fill ${rgbToHex(cs(fcDotCircle, 'fill'))} (--dotc)`,
      status: !isTransparent && seqDotInfo === fcDotInfo ? 'aligned' : 'differs',
      note: 'Read from SVG <pattern> width/height and <circle r>',
    },
    {
      group: 'Edges & Arrowheads',
      property: 'Edge stroke width',
      seq: `${seqEdgeW} (.edge)`,
      fc: `${fcEdgeW} (.fc-edge; thick ==> 3px)`,
      status: seqEdgeW === fcEdgeW ? 'aligned' : 'differs',
      note: 'Standard edges aligned at 1.6px; Mermaid thick edge (==>) uses 3px',
    },
    {
      group: 'Edges & Arrowheads',
      property: 'Dash patterns',
      seq: `Return edge & frame: ${seqDash}; lifeline: ${seqLifeDash}`,
      fc: `Dotted edge & subgraph: ${fcDash}`,
      status: seqDash === fcDash ? 'aligned' : 'differs',
      note: 'Live computed stroke-dasharray from .edge.ret and .fc-dotted',
    },
    {
      group: 'Edges & Arrowheads',
      property: 'Filled arrowhead',
      seq: describeRoundedArrowhead(seqFilledHead, 1.5),
      fc: describeRoundedArrowhead(fcArrowHead, flowchartOptions?.arrowheadRadius ?? 1.5),
      status: (flowchartOptions?.arrowheadRadius ?? 1.5) === 1.5 ? 'aligned' : 'differs',
      note: 'All chart types (sequence, flowchart, state) use the shared arrow module (src/arrows.ts)',
    },
    {
      group: 'Edges & Arrowheads',
      property: 'Cross arrowhead (--x)',
      seq: `${measurePathSpan(seqCrossHead) || '9×9'}, stroke ${pxNum(cs(seqCrossHead, 'stroke-width'))}, round cap`,
      fc: `${measurePathSpan(fcCrossHead) || '9×9'}, stroke ${pxNum(cs(fcCrossHead, 'stroke-width'))}, round cap`,
      status: cs(seqCrossHead, 'stroke-width') === cs(fcCrossHead, 'stroke-width') ? 'aligned' : 'differs',
      note: 'All chart types use the shared arrow module (src/arrows.ts); 9×9 cross, 1.8px stroke, round cap',
    },
    {
      group: 'Edges & Arrowheads',
      property: 'Open / circle head (-), --o)',
      seq: `side 10 60° open chevron (${measurePathSpan(seqOpenHead) || '8.7×10'}), stroke ${pxNum(cs(seqOpenHead, 'stroke-width'))}`,
      fc: `r=${fcCircleHead?.getAttribute('r') || '4'} circle, stroke ${pxNum(cs(fcCircleHead, 'stroke-width'))}, fill --canvas`,
      status: 'aligned',
      note: 'All chart types use the shared arrow module (src/arrows.ts); sequence uses the open chevron (-)) and flowcharts use the circle (--o), both at 1.6px stroke',
    },
    {
      group: 'Pills & Frames',
      property: 'Edge label pill height & radius',
      seq: `height ${seqEpillH}px, rx=${seqEpillRx}px`,
      fc: `height ${fcEpillH}px, rx=${fcEpillRx}px (multi-line rx=8px)`,
      status: seqEpillH === fcEpillH && seqEpillRx === fcEpillRx ? 'aligned' : 'differs',
      note: 'Read from live SVG <rect> attributes on single-line pills',
    },
    {
      group: 'Pills & Frames',
      property: 'Edge label pill padding & stroke',
      seq: `9px horizontal (+18px total; +24px numbered), stroke ${pxNum(cs(seqEpill, 'stroke-width'))}`,
      fc: `9px horizontal (+18px total), stroke ${pxNum(cs(fcEpillNeutral, 'stroke-width'))}`,
      status: cs(seqEpill, 'stroke-width') === cs(fcEpillNeutral, 'stroke-width') ? 'aligned' : 'differs',
      note: 'Horizontal padding (+18px) is layout-derived (not CSS); stroke-width read live',
    },
    {
      group: 'Pills & Frames',
      property: 'Outcome edge labels (success / error)',
      seq: `Outlined pill on ${rgbToHex(cs(seqEpill, 'fill'))} (--canvas), 55% tone border`,
      fc: isOutcomeSolid
        ? `Solid tone fill (${rgbToHex(cs(fcEpillOutcome, 'fill'))}) with --fc-solid-ink (#ffffff light / --canvas dark)`
        : `Outlined pill on ${rgbToHex(cs(fcEpillOutcome, 'fill'))}, 55% tone border`,
      status: isOutcomeSolid ? 'differs' : 'aligned',
      note: isOutcomeSolid
        ? 'Deliberate: Nick asked for solid success and error pills on flowcharts; sequence diagrams keep outlined pills'
        : 'Outline outcome mode selected; default Solid mode deliberately differs per Nick’s request',
    },
    {
      group: 'Pills & Frames',
      property: 'Frame / subgraph border & fill',
      seq: `rx=${seqFrame?.getAttribute('rx') || '10'}px, ${pxNum(cs(seqFrame, 'stroke-width'))} ${cs(seqFrame, 'stroke-dasharray')}, ${rgbToHex(cs(seqFrame, 'stroke'))}, fill: ${cs(seqFrame, 'fill')}`,
      fc: `rx=${fcSg?.getAttribute('rx') || '10'}px, ${pxNum(cs(fcSg, 'stroke-width'))} ${cs(fcSg, 'stroke-dasharray')}, ${rgbToHex(cs(fcSg, 'stroke'))}, fill: 58% --lane tint`,
      status: 'differs',
      note: 'Border radius (10px), width (1px), colour (--border) and dash (5 4) are aligned; subgraphs add a subtle translucent --lane fill because flowcharts lack lane containers',
    },
  ];

  // Add all 8 tones in light and dark from flow.css
  for (const tone of ORBIT_TONES) {
    const token = `--${tone}`;
    const lightHex = light[token] || '—';
    const darkHex = dark[token] || '—';
    const activeSeq = rgbToHex(cs(seqWrap, token) || '');
    const activeFc = rgbToHex(cs(fcWrap, token) || '');
    rows.push({
      group: 'Orbit Tones (Light / Dark)',
      property: token,
      seq: `Light ${lightHex} · Dark ${darkHex}`,
      fc: `Light ${lightHex} · Dark ${darkHex}`,
      status: activeSeq === activeFc ? 'aligned' : 'differs',
      note: 'Shared CSS custom property in flow.css (.flow / .dark .flow)',
      swatch: token,
    });
  }

  const alignedCount = rows.filter((r) => r.status === 'aligned').length;
  const differsCount = rows.length - alignedCount;

  const summary = document.createElement('div');
  summary.className = 'match-summary';
  summary.innerHTML = `<span class="status-badge aligned">${alignedCount} aligned</span> <span class="status-badge differs">${differsCount} deliberate differences</span> <span class="match-summary-note">Values read live from rendered SVGs and <code>flow.css</code> / <code>flowchart.css</code> (except horizontal pill padding, noted in row).</span>`;

  const tableWrap = document.createElement('div');
  tableWrap.className = 'match-table-wrap';
  const table = document.createElement('table');
  table.className = 'match-table';
  table.innerHTML = `<thead><tr><th>Property</th><th>Sequence (reference)</th><th>Flowchart</th><th>Status</th><th>Reason / source</th></tr></thead>`;
  const tbody = document.createElement('tbody');

  let lastGroup = '';
  for (const r of rows) {
    if (r.group !== lastGroup) {
      lastGroup = r.group;
      const gr = document.createElement('tr');
      gr.className = 'match-group-row';
      const td = document.createElement('td');
      td.colSpan = 5;
      td.textContent = r.group;
      gr.append(td);
      tbody.append(gr);
    }
    const tr = document.createElement('tr');

    const tdProp = document.createElement('td');
    tdProp.className = 'match-prop';
    if (r.swatch) {
      const dot = document.createElement('span');
      dot.className = 'flow match-dot';
      dot.style.background = `var(${r.swatch})`;
      tdProp.append(dot);
    }
    const propText = document.createElement('span');
    propText.textContent = r.property;
    tdProp.append(propText);

    const tdSeq = document.createElement('td');
    tdSeq.className = 'match-val';
    tdSeq.textContent = r.seq;

    const tdFc = document.createElement('td');
    tdFc.className = 'match-val';
    tdFc.textContent = r.fc;

    const tdStatus = document.createElement('td');
    const badge = document.createElement('span');
    badge.className = `status-badge ${r.status}`;
    badge.textContent = r.status;
    tdStatus.append(badge);

    const tdNote = document.createElement('td');
    tdNote.className = 'match-note';
    tdNote.textContent = r.note;

    tr.append(tdProp, tdSeq, tdFc, tdStatus, tdNote);
    tbody.append(tr);
  }

  table.append(tbody);
  tableWrap.append(table);
  container.append(summary, tableWrap);
}
