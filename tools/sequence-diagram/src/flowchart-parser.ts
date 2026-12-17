import { utf8ByteLength } from './parser.ts';
import type { ClassDefStyle, EdgeHead, EdgeLineStyle, EdgeRoutingStyle, FlowchartConfig, FlowchartDirection, FlowchartLimits, FlowEdge, FlowNode, FlowSubgraph, IconForm, MediaLabelPos, NodeMediaSpec, NodeShape, OrbitIconName, OrbitTone, ParsedFlowchart } from './flowchart-types.ts';

export const DEFAULT_FLOWCHART_LIMITS: Readonly<FlowchartLimits> = Object.freeze({
  maxBytes: 128 * 1024,
  maxLines: 5000,
  maxLineLength: 8192,
  maxNodes: 200,
  maxEdges: 500,
  maxSubgraphs: 64,
  maxSubgraphDepth: 16,
  maxLabelLength: 2000,
  maxRanks: 300,
  maxDummyNodes: 8000,
  maxLayoutWork: 45_000_000,
});

function checkLabelLength(value: string, kind: string, limit: number, lineNo: number): void {
  if (value.length > limit) {
    throw new Error(`Line ${lineNo}: ${kind} exceeds the ${limit}-character limit.`);
  }
}

function checkLineLength(value: string, limit: number, lineNo: number): void {
  if (value.length > limit) {
    throw new Error(`Line ${lineNo}: Flowchart line exceeds the ${limit}-character limit.`);
  }
}

const MAX_EDGE_MIN_LEN = 10;

function clampEdgeMinLen(raw: number): number {
  return Math.min(MAX_EDGE_MIN_LEN, Math.max(1, raw));
}

const DIRECTIONS = new Set<FlowchartDirection>(['TD', 'TB', 'BT', 'LR', 'RL']);

const ORBIT_TONES = new Set<OrbitTone>([
  'gray',
  'blue',
  'green',
  'amber',
  'purple',
  'indigo',
  'teal',
  'red',
]);

// All 53 Mermaid v11.3+ short shape names in canonical order.
export const NAMED_SHAPE_SHORT_NAMES: readonly string[] = Object.freeze([
  'bang',
  'browser',
  'bucket',
  'notch-rect',
  'cloud',
  'hourglass',
  'bolt',
  'brace',
  'brace-r',
  'braces',
  'console',
  'lean-r',
  'lean-l',
  'datastore',
  'cyl',
  'diam',
  'delay',
  'h-cyl',
  'lin-cyl',
  'curv-trap',
  'div-rect',
  'doc',
  'rounded',
  'tri',
  'folder',
  'fork',
  'win-pane',
  'f-circ',
  'lin-doc',
  'lin-rect',
  'notch-pent',
  'flip-tri',
  'sl-rect',
  'trap-t',
  'docs',
  'st-rect',
  'odd',
  'flag',
  'person',
  'hex',
  'trap-b',
  'rect',
  'circle',
  'sm-circ',
  'dbl-circ',
  'fr-circ',
  'bow-rect',
  'fr-rect',
  'cross-circ',
  'tag-doc',
  'tag-rect',
  'stadium',
  'text',
]);

// Maps every v11.3+ short name and documented Mermaid alias onto its canonical NodeShape.
const NAMED_SHAPE_MAP: Record<string, NodeShape> = {
  // 14 shared classic shapes
  rect: 'rect',
  proc: 'rect',
  process: 'rect',
  rectangle: 'rect',
  rounded: 'rounded',
  event: 'rounded',
  stadium: 'stadium',
  pill: 'stadium',
  terminal: 'stadium',
  'fr-rect': 'subroutine',
  'framed-rectangle': 'subroutine',
  subproc: 'subroutine',
  subprocess: 'subroutine',
  subroutine: 'subroutine',
  cyl: 'cylinder',
  cylinder: 'cylinder',
  database: 'cylinder',
  db: 'cylinder',
  circle: 'circle',
  circ: 'circle',
  'dbl-circ': 'double-circle',
  'double-circle': 'double-circle',
  odd: 'asymmetric',
  asymmetric: 'asymmetric',
  diam: 'diamond',
  decision: 'diamond',
  diamond: 'diamond',
  question: 'diamond',
  hex: 'hexagon',
  hexagon: 'hexagon',
  prepare: 'hexagon',
  'lean-r': 'parallelogram',
  'in-out': 'parallelogram',
  'lean-right': 'parallelogram',
  'lean-l': 'parallelogram-alt',
  'lean-left': 'parallelogram-alt',
  'out-in': 'parallelogram-alt',
  'trap-b': 'trapezoid',
  priority: 'trapezoid',
  trapezoid: 'trapezoid',
  'trapezoid-bottom': 'trapezoid',
  'trap-t': 'trapezoid-alt',
  'inv-trapezoid': 'trapezoid-alt',
  manual: 'trapezoid-alt',
  'trapezoid-top': 'trapezoid-alt',
  // Classic ellipse
  ellipse: 'ellipse',
  // Remaining 39 v11.3+ named shapes + documented aliases
  bang: 'bang',
  browser: 'browser',
  bucket: 'bucket',
  'notch-rect': 'notch-rect',
  card: 'notch-rect',
  'notched-rectangle': 'notch-rect',
  cloud: 'cloud',
  hourglass: 'hourglass',
  collate: 'hourglass',
  bolt: 'bolt',
  'com-link': 'bolt',
  'lightning-bolt': 'bolt',
  brace: 'brace',
  'brace-l': 'brace',
  comment: 'brace',
  'brace-r': 'brace-r',
  braces: 'braces',
  console: 'console',
  datastore: 'datastore',
  'data-store': 'datastore',
  delay: 'delay',
  'half-rounded-rectangle': 'delay',
  'h-cyl': 'h-cyl',
  das: 'h-cyl',
  'horizontal-cylinder': 'h-cyl',
  'lin-cyl': 'lin-cyl',
  disk: 'lin-cyl',
  'lined-cylinder': 'lin-cyl',
  'curv-trap': 'curv-trap',
  'curved-trapezoid': 'curv-trap',
  display: 'curv-trap',
  'div-rect': 'div-rect',
  'div-proc': 'div-rect',
  'divided-process': 'div-rect',
  'divided-rectangle': 'div-rect',
  doc: 'doc',
  document: 'doc',
  tri: 'tri',
  extract: 'tri',
  triangle: 'tri',
  folder: 'folder',
  directory: 'folder',
  fork: 'fork',
  join: 'fork',
  'win-pane': 'win-pane',
  'internal-storage': 'win-pane',
  'window-pane': 'win-pane',
  'f-circ': 'f-circ',
  'filled-circle': 'f-circ',
  junction: 'f-circ',
  'lin-doc': 'lin-doc',
  'lined-document': 'lin-doc',
  'lin-rect': 'lin-rect',
  'lin-proc': 'lin-rect',
  'lined-process': 'lin-rect',
  'lined-rectangle': 'lin-rect',
  'shaded-process': 'lin-rect',
  'notch-pent': 'notch-pent',
  'loop-limit': 'notch-pent',
  'notched-pentagon': 'notch-pent',
  'flip-tri': 'flip-tri',
  'flipped-triangle': 'flip-tri',
  'manual-file': 'flip-tri',
  'sl-rect': 'sl-rect',
  'manual-input': 'sl-rect',
  'sloped-rectangle': 'sl-rect',
  docs: 'docs',
  documents: 'docs',
  'st-doc': 'docs',
  'stacked-document': 'docs',
  'st-rect': 'st-rect',
  processes: 'st-rect',
  procs: 'st-rect',
  'stacked-rectangle': 'st-rect',
  flag: 'flag',
  'paper-tape': 'flag',
  person: 'person',
  'sm-circ': 'sm-circ',
  'small-circle': 'sm-circ',
  start: 'sm-circ',
  'fr-circ': 'fr-circ',
  'framed-circle': 'fr-circ',
  stop: 'fr-circ',
  'bow-rect': 'bow-rect',
  'bow-tie-rectangle': 'bow-rect',
  'stored-data': 'bow-rect',
  'cross-circ': 'cross-circ',
  'crossed-circle': 'cross-circ',
  summary: 'cross-circ',
  'tag-doc': 'tag-doc',
  'tagged-document': 'tag-doc',
  'tag-rect': 'tag-rect',
  'tag-proc': 'tag-rect',
  'tagged-process': 'tag-rect',
  'tagged-rectangle': 'tag-rect',
  text: 'text',
};

// Marker/media shapes that default to an empty label when no explicit label is given in @{ ... }.
const EMPTY_DEFAULT_LABEL_SHAPES = new Set<NodeShape>([
  'sm-circ',
  'f-circ',
  'fr-circ',
  'cross-circ',
  'fork',
  'icon',
  'img',
]);

export function resolveNamedShape(raw: string): NodeShape | null {
  const key = raw.trim().toLowerCase();
  return Object.hasOwn(NAMED_SHAPE_MAP, key) ? NAMED_SHAPE_MAP[key]! : null;
}

const ORTHOGONAL_CURVES = new Set(['linear', 'step', 'stepbefore', 'stepafter']);
const CURVED_CURVES = new Set([
  'basis',
  'bumpx',
  'bumpy',
  'cardinal',
  'catmullrom',
  'monotonex',
  'monotoney',
  'natural',
]);

export function mapMermaidCurve(raw: string): EdgeRoutingStyle | null {
  const key = raw.trim().toLowerCase();
  if (ORTHOGONAL_CURVES.has(key)) return 'orthogonal';
  if (CURVED_CURVES.has(key)) return 'curved';
  return null;
}

const NAMED_COLORS: Record<string, [number, number, number]> = {
  red: [207, 34, 46],
  crimson: [220, 20, 60],
  firebrick: [178, 34, 34],
  darkred: [139, 0, 0],
  salmon: [250, 128, 114],
  coral: [255, 127, 80],
  tomato: [255, 99, 71],
  pink: [255, 182, 193],
  lightpink: [255, 182, 193],
  hotpink: [255, 105, 180],
  rose: [244, 63, 94],
  orange: [245, 158, 11],
  darkorange: [255, 140, 0],
  amber: [217, 119, 6],
  gold: [255, 215, 0],
  yellow: [234, 179, 8],
  lightyellow: [254, 249, 195],
  khaki: [240, 230, 140],
  brown: [165, 42, 42],
  green: [26, 127, 55],
  darkgreen: [0, 100, 0],
  forestgreen: [34, 139, 34],
  limegreen: [50, 205, 50],
  lime: [132, 204, 22],
  lightgreen: [144, 238, 144],
  mint: [16, 185, 129],
  emerald: [16, 185, 129],
  olive: [128, 128, 0],
  teal: [15, 118, 110],
  cyan: [6, 182, 212],
  aqua: [0, 255, 255],
  turquoise: [64, 224, 208],
  darkcyan: [0, 139, 139],
  lightcyan: [207, 250, 254],
  blue: [9, 105, 218],
  lightblue: [147, 197, 253],
  skyblue: [56, 189, 248],
  dodgerblue: [30, 144, 255],
  royalblue: [65, 105, 225],
  steelblue: [70, 130, 180],
  darkblue: [0, 0, 139],
  navy: [0, 0, 128],
  indigo: [79, 70, 229],
  slateblue: [106, 90, 205],
  purple: [130, 80, 223],
  violet: [139, 92, 246],
  lavender: [196, 181, 253],
  magenta: [217, 70, 239],
  fuchsia: [217, 70, 239],
  plum: [221, 160, 221],
  orchid: [218, 112, 214],
  gray: [107, 114, 128],
  grey: [107, 114, 128],
  lightgray: [209, 213, 219],
  lightgrey: [209, 213, 219],
  darkgray: [75, 85, 99],
  darkgrey: [75, 85, 99],
  silver: [192, 192, 192],
  slate: [100, 116, 139],
  white: [255, 255, 255],
  black: [17, 24, 39],
};

function parseCssColor(raw: string): [number, number, number] | null {
  const s = raw.trim().toLowerCase();
  if (!s || s === 'none' || s === 'transparent') return null;
  if (Object.hasOwn(NAMED_COLORS, s)) return NAMED_COLORS[s]!;
  let m = s.match(/^#([0-9a-f]{3})$/);
  if (m) {
    const h = m[1]!;
    return [
      parseInt(h[0]! + h[0]!, 16),
      parseInt(h[1]! + h[1]!, 16),
      parseInt(h[2]! + h[2]!, 16),
    ];
  }
  m = s.match(/^#([0-9a-f]{6})(?:[0-9a-f]{2})?$/);
  if (m) {
    const h = m[1]!;
    return [
      parseInt(h.slice(0, 2), 16),
      parseInt(h.slice(2, 4), 16),
      parseInt(h.slice(4, 6), 16),
    ];
  }
  m = s.match(/^rgba?\(\s*(\d+)\s*,\s*(\d+)\s*,\s*(\d+)/);
  if (m) {
    return [
      Math.min(255, Number(m[1])),
      Math.min(255, Number(m[2])),
      Math.min(255, Number(m[3])),
    ];
  }
  m = s.match(/^hsla?\(\s*(\d+(?:\.\d+)?)\s*,\s*(\d+(?:\.\d+)?)%\s*,\s*(\d+(?:\.\d+)?)%/);
  if (m) {
    const h = ((Number(m[1]) % 360) + 360) % 360;
    const sat = Math.max(0, Math.min(100, Number(m[2]))) / 100;
    const lig = Math.max(0, Math.min(100, Number(m[3]))) / 100;
    const c = (1 - Math.abs(2 * lig - 1)) * sat;
    const x = c * (1 - Math.abs(((h / 60) % 2) - 1));
    const n = lig - c / 2;
    let r = 0;
    let g = 0;
    let b = 0;
    if (h < 60) [r, g, b] = [c, x, 0];
    else if (h < 120) [r, g, b] = [x, c, 0];
    else if (h < 180) [r, g, b] = [0, c, x];
    else if (h < 240) [r, g, b] = [0, x, c];
    else if (h < 300) [r, g, b] = [x, 0, c];
    else [r, g, b] = [c, 0, x];
    return [Math.round((r + n) * 255), Math.round((g + n) * 255), Math.round((b + n) * 255)];
  }
  return null;
}

export function mapRgbToOrbitTone(r: number, g: number, b: number): OrbitTone {
  const rn = r / 255;
  const gn = g / 255;
  const bn = b / 255;
  const max = Math.max(rn, gn, bn);
  const min = Math.min(rn, gn, bn);
  const d = max - min;
  const l = (max + min) / 2;
  const s = d === 0 ? 0 : d / (1 - Math.abs(2 * l - 1));

  if (s < 0.14 || l > 0.96 || l < 0.08) return 'gray';

  let h = 0;
  if (d > 0) {
    if (max === rn) h = ((gn - bn) / d + (gn < bn ? 6 : 0)) * 60;
    else if (max === gn) h = ((bn - rn) / d + 2) * 60;
    else h = ((rn - gn) / d + 4) * 60;
  }

  if (h < 20 || h >= 330) return 'red';
  if (h < 65) return 'amber';
  if (h < 155) return 'green';
  if (h < 192) return 'teal';
  if (h < 232) return 'blue';
  if (h < 262) return 'indigo';
  return 'purple';
}

export function resolveClassDefTone(name: string, props: Record<string, string>): OrbitTone | null {
  const lowered = name.toLowerCase();
  if (ORBIT_TONES.has(lowered as OrbitTone)) return lowered as OrbitTone;
  if (lowered === 'grey') return 'gray';

  for (const key of ['fill', 'stroke', 'color']) {
    const val = props[key];
    if (!val) continue;
    const rgb = parseCssColor(val);
    if (!rgb) continue;
    const tone = mapRgbToOrbitTone(rgb[0], rgb[1], rgb[2]);
    const strokeVal = props['stroke'];
    if (key === 'fill' && tone === 'gray' && strokeVal) {
      const strokeRgb = parseCssColor(strokeVal);
      if (strokeRgb) {
        const strokeTone = mapRgbToOrbitTone(strokeRgb[0], strokeRgb[1], strokeRgb[2]);
        if (strokeTone !== 'gray') return strokeTone;
      }
    }
    return tone;
  }
  return null;
}

const FA_TOKEN_RE = /\b(?:fa|fab|fas|far|fal|fad|fak):fa-([A-Za-z0-9_-]+)\b/gi;

// Explicit map from requested icon names (after stripping any pack: and fa- prefix) to Orbit's ten icons.
export const ORBIT_ICON_MAP: Readonly<Record<string, OrbitIconName>> = {
  terminal: 'terminal',
  console: 'terminal',
  shell: 'terminal',
  cli: 'terminal',
  desktop: 'desktop',
  laptop: 'desktop',
  computer: 'desktop',
  monitor: 'desktop',
  mobile: 'mobile',
  phone: 'mobile',
  smartphone: 'mobile',
  browser: 'browser',
  globe: 'browser',
  window: 'browser',
  web: 'browser',
  gateway: 'gateway',
  network: 'gateway',
  route: 'gateway',
  door: 'gateway',
  shield: 'gateway',
  router: 'gateway',
  workflow: 'workflow',
  sitemap: 'workflow',
  diagram: 'workflow',
  project: 'workflow',
  pipeline: 'workflow',
  server: 'server',
  host: 'server',
  machine: 'server',
  database: 'database',
  db: 'database',
  storage: 'database',
  cloud: 'cloud',
  lsp: 'lsp',
  code: 'lsp',
  ide: 'lsp',
  editor: 'lsp',
  'file-code': 'lsp',
};

export function resolveOrbitIcon(raw: string): OrbitIconName | null {
  let key = raw.trim().toLowerCase();
  if (!key) return null;
  const colon = key.indexOf(':');
  if (colon >= 0) key = key.slice(colon + 1);
  if (key.startsWith('fa-')) key = key.slice(3);
  return Object.hasOwn(ORBIT_ICON_MAP, key) ? ORBIT_ICON_MAP[key]! : null;
}

interface NormalizedLabel {
  text: string;
  isMarkdown: boolean;
  inlineIcon: OrbitIconName | undefined;
}

function normalizeLabelInfo(raw: string, alreadyUnquoted = false): NormalizedLabel {
  let s = raw;
  let isMarkdown = false;

  if (!alreadyUnquoted) {
    const t = s.trim();
    if (t.startsWith('"`') && t.endsWith('`"') && t.length >= 4) {
      s = t.slice(2, -2);
      isMarkdown = true;
    } else if (t.startsWith('"') && t.endsWith('"') && t.length >= 2) {
      s = t.slice(1, -1);
    }
  } else if (s.startsWith('`') && s.endsWith('`') && s.length >= 2) {
    s = s.slice(1, -1);
    isMarkdown = true;
  }

  let inlineIcon: OrbitIconName | undefined;
  let hasFaToken = false;
  for (const m of s.matchAll(FA_TOKEN_RE)) {
    hasFaToken = true;
    if (!inlineIcon && m[1]) {
      inlineIcon = resolveOrbitIcon(m[1]) ?? undefined;
    }
  }
  if (hasFaToken) {
    s = s.replace(FA_TOKEN_RE, '').replace(/[ \t]{2,}/g, ' ');
  }

  s = s
    .replace(/\\"/g, '"')
    .replace(/#quot;/g, '"')
    .replace(/<br\s*\/?>/gi, '\n')
    .replace(/\\n/g, '\n');

  if (isMarkdown || hasFaToken) {
    // Trim leading/trailing whitespace on each line while preserving explicit blank lines.
    s = s
      .split('\n')
      .map((line) => line.trim())
      .join('\n')
      .trim();
  } else {
    s = s.trim();
  }

  return { text: s, isMarkdown, inlineIcon };
}

function stripLineComment(line: string): string {
  let inQuotes = false;
  let inMd = false;
  let inInit = false;
  for (let i = 0; i < line.length; i++) {
    const ch = line[i]!;
    if (inInit) {
      if (ch === '}' && line[i + 1] === '%' && line[i + 2] === '%') {
        inInit = false;
        i += 2;
      }
      continue;
    }
    if (inMd) {
      if (ch === '`' && line[i + 1] === '"') {
        inMd = false;
        i++;
      }
      continue;
    }
    if (!inQuotes && ch === '"' && line[i + 1] === '`') {
      inMd = true;
      i++;
      continue;
    }
    if (ch === '"' && line[i - 1] !== '\\') {
      inQuotes = !inQuotes;
      continue;
    }
    if (!inQuotes && ch === '%' && line[i + 1] === '%') {
      // Keep %%{...}%% directive blocks intact; strip ordinary %% comments.
      if (line[i + 2] === '{') {
        inInit = true;
        i += 2;
        continue;
      }
      return line.slice(0, i);
    }
  }
  return line;
}

function splitStatements(line: string): string[] {
  const out: string[] = [];
  let start = 0;
  let inQuotes = false;
  let inMd = false;
  let sq = 0;
  let paren = 0;
  let brace = 0;
  let inPipe = false;

  for (let i = 0; i < line.length; i++) {
    const ch = line[i]!;
    if (inMd) {
      if (ch === '`' && line[i + 1] === '"') {
        inMd = false;
        i++;
      }
      continue;
    }
    if (!inQuotes && ch === '"' && line[i + 1] === '`') {
      inMd = true;
      i++;
      continue;
    }
    if (ch === '"' && line[i - 1] !== '\\') {
      inQuotes = !inQuotes;
      continue;
    }
    if (inQuotes) continue;
    if (ch === '|' && sq === 0 && paren === 0 && brace === 0) {
      inPipe = !inPipe;
      continue;
    }
    if (inPipe) continue;
    if (ch === '[') sq++;
    else if (ch === ']' && sq > 0) sq--;
    else if (ch === '(') paren++;
    else if (ch === ')' && paren > 0) paren--;
    else if (ch === '{') brace++;
    else if (ch === '}' && brace > 0) brace--;
    else if (ch === ';' && sq === 0 && paren === 0 && brace === 0) {
      out.push(line.slice(start, i));
      start = i + 1;
    }
  }
  out.push(line.slice(start));
  return out;
}

function parseYamlFrontMatter(
  rawLines: string[],
  config: FlowchartConfig,
  maxLabelLength: number
): { startIdx: number; title: string | null } {
  let first = 0;
  while (first < rawLines.length && rawLines[first]!.trim() === '') first++;
  if (first >= rawLines.length || rawLines[first]!.trim() !== '---') {
    return { startIdx: 0, title: null };
  }

  let end = -1;
  for (let i = first + 1; i < rawLines.length; i++) {
    if (rawLines[i]!.trim() === '---') {
      end = i;
      break;
    }
  }
  if (end === -1) {
    throw new Error(`Line ${first + 1}: Unclosed YAML front matter block (expected closing "---").`);
  }

  let title: string | null = null;
  const pathStack: Array<{ indent: number; key: string }> = [];

  for (let i = first + 1; i < end; i++) {
    const raw = rawLines[i]!;
    const trimmed = raw.trim();
    if (!trimmed || trimmed.startsWith('#')) continue;
    const indent = raw.search(/\S/);
    const colonIdx = trimmed.indexOf(':');
    if (colonIdx <= 0) continue;

    const key = trimmed.slice(0, colonIdx).trim();
    let val = trimmed.slice(colonIdx + 1).trim();
    // Strip trailing YAML inline comment when unquoted
    if (val && !val.startsWith('"') && !val.startsWith("'")) {
      const hashIdx = val.indexOf(' #');
      if (hashIdx !== -1) val = val.slice(0, hashIdx).trim();
    }
    if ((val.startsWith('"') && val.endsWith('"')) || (val.startsWith("'") && val.endsWith("'"))) {
      val = val.slice(1, -1);
    }

    while (pathStack.length > 0 && pathStack.at(-1)!.indent >= indent) {
      pathStack.pop();
    }
    pathStack.push({ indent, key });
    const fullPath = pathStack.map((p) => p.key).join('.');

    if (fullPath === 'title' && val) {
      checkLabelLength(val, 'Chart title', maxLabelLength, i + 1);
      title = val;
    } else if (fullPath === 'config.flowchart.curve' && val) {
      const mapped = mapMermaidCurve(val);
      if (!mapped) {
        throw new Error(`Line ${i + 1}: Unknown flowchart curve "${val}" in front matter config.`);
      }
      config.curve = mapped;
    } else if (fullPath === 'config.flowchart.stepNumbers' && val) {
      config.stepNumbers = val.toLowerCase() === 'true';
    } else if (fullPath === 'config.flowchart.stepDuration' && val) {
      const num = Number(val);
      if (Number.isFinite(num) && num > 0) config.stepDuration = num;
    } else if (fullPath === 'config.markdownAutoWrap' && val) {
      config.markdownAutoWrap = val.toLowerCase() !== 'false';
    }
  }

  return { startIdx: end + 1, title };
}

function parseInitDirective(body: string, lineNo: number, config: FlowchartConfig): string | null {
  // Convert relaxed Mermaid JSON (single quotes / unquoted keys / trailing commas) to strict JSON.
  let json = '';
  let i = 0;
  while (i < body.length) {
    const ch = body[i]!;
    if (ch === '"' || ch === "'") {
      const q = ch;
      json += '"';
      i++;
      while (i < body.length) {
        const c = body[i]!;
        if (c === '\\' && i + 1 < body.length) {
          const next = body[i + 1]!;
          json += next === "'" ? "'" : '\\' + next;
          i += 2;
          continue;
        }
        if (c === q) {
          i++;
          break;
        }
        if (c === '"') json += '\\"';
        else json += c;
        i++;
      }
      json += '"';
      continue;
    }
    json += ch;
    i++;
  }
  // Quote unquoted object keys and remove trailing commas.
  json = json
    .replace(/([{,]\s*)([A-Za-z_$][A-Za-z0-9_$-]*)(\s*:)/g, '$1"$2"$3')
    .replace(/,(\s*[}\]])/g, '$1');

  let parsed: unknown;
  try {
    parsed = JSON.parse(json);
  } catch {
    throw new Error(`Line ${lineNo}: Invalid %%{init: ...}%% directive JSON.`);
  }
  if (!parsed || typeof parsed !== 'object') return null;

  const obj = parsed as Record<string, unknown>;
  let title: string | null = null;
  if (typeof obj['title'] === 'string' && obj['title'].trim()) {
    title = obj['title'].trim();
  }
  if (typeof obj['markdownAutoWrap'] === 'boolean') {
    config.markdownAutoWrap = obj['markdownAutoWrap'];
  }
  const fc = obj['flowchart'];
  if (fc && typeof fc === 'object') {
    const fcObj = fc as Record<string, unknown>;
    if (typeof fcObj['curve'] === 'string' && fcObj['curve'].trim()) {
      const mapped = mapMermaidCurve(fcObj['curve']);
      if (!mapped) {
        throw new Error(`Line ${lineNo}: Unknown flowchart curve "${fcObj['curve']}" in init directive.`);
      }
      config.curve = mapped;
    }
    if (typeof fcObj['stepNumbers'] === 'boolean') {
      config.stepNumbers = fcObj['stepNumbers'];
    }
    if (typeof fcObj['stepDuration'] === 'number' && fcObj['stepDuration'] > 0) {
      config.stepDuration = fcObj['stepDuration'];
    }
  }
  return title;
}

interface LogicalLine {
  text: string;
  lineNo: number;
}

function coalesceLogicalLines(rawLines: string[], startIdx: number, maxLineLength: number): LogicalLine[] {
  const result: LogicalLine[] = [];
  let buf = '';
  let bufLineNo = startIdx + 1;
  let inMd = false;
  let metaDepth = 0;
  let inInit = false;
  let inAccDescr = false;

  for (let idx = startIdx; idx < rawLines.length; idx++) {
    const lineNo = idx + 1;
    const raw = rawLines[idx]!;

    if (inAccDescr) {
      buf += '\n' + raw;
      checkLineLength(buf, maxLineLength, bufLineNo);
      if (raw.includes('}')) {
        inAccDescr = false;
        result.push({ text: buf, lineNo: bufLineNo });
        buf = '';
      }
      continue;
    }

    if (buf === '' && !inMd && metaDepth === 0 && !inInit) {
      if (/^\s*acc(?:Title|Descr)\s*:(?!::)/.test(raw)) {
        result.push({ text: raw, lineNo });
        continue;
      }
      const accOpen = raw.match(/^\s*accDescr\s*\{/);
      if (accOpen) {
        if (raw.slice(accOpen[0].length).includes('}')) {
          result.push({ text: raw, lineNo });
        } else {
          buf = raw;
          bufLineNo = lineNo;
          inAccDescr = true;
        }
        continue;
      }
    }

    if (buf === '') {
      bufLineNo = lineNo;
      buf = raw;
    } else if (inMd) {
      buf += '\n' + raw;
    } else {
      buf += ' ' + raw.trim();
    }
    checkLineLength(buf, maxLineLength, bufLineNo);

    // Scan the newly added raw fragment to update open-construct state.
    let inQuotes = false;
    for (let i = 0; i < raw.length; i++) {
      const ch = raw[i]!;
      if (inInit) {
        if (ch === '}' && raw[i + 1] === '%' && raw[i + 2] === '%') {
          inInit = false;
          i += 2;
        }
        continue;
      }
      if (inMd) {
        if (ch === '`' && raw[i + 1] === '"') {
          inMd = false;
          i++;
        }
        continue;
      }
      if (!inQuotes && ch === '%' && raw[i + 1] === '%' && raw[i + 2] === '{') {
        inInit = true;
        i += 2;
        continue;
      }
      if (!inQuotes && ch === '%' && raw[i + 1] === '%') {
        // Rest of physical line is a comment
        break;
      }
      if (!inQuotes && ch === '"' && raw[i + 1] === '`') {
        inMd = true;
        i++;
        continue;
      }
      if (ch === '"' && raw[i - 1] !== '\\') {
        if (metaDepth > 0 || raw.indexOf('"', i + 1) !== -1) {
          inQuotes = !inQuotes;
        }
        continue;
      }
      if (inQuotes) continue;
      if (ch === '@' && raw[i + 1] === '{') {
        metaDepth++;
        i++;
        continue;
      }
      if (metaDepth > 0) {
        if (ch === '{') metaDepth++;
        else if (ch === '}') metaDepth--;
      }
    }

    if (!inMd && metaDepth === 0 && !inInit) {
      result.push({ text: buf, lineNo: bufLineNo });
      buf = '';
    }
  }

  if (inAccDescr) {
    throw new Error(`Line ${bufLineNo}: Unclosed accDescr block (expected "}").`);
  }
  if (inInit) {
    throw new Error(`Line ${bufLineNo}: Unclosed %%{init: ...}%% directive (expected "}%%").`);
  }
  if (inMd) {
    throw new Error(`Line ${bufLineNo}: Unclosed markdown string (expected \`").`);
  }
  if (metaDepth > 0) {
    throw new Error(`Line ${bufLineNo}: Unclosed metadata block "@{ ... }" (expected "}").`);
  }
  if (buf) {
    result.push({ text: buf, lineNo: bufLineNo });
  }
  return result;
}

function parseMetadataEntries(inner: string, lineNo: number): Record<string, { value: string; isMarkdown: boolean; quoted: boolean }> {
  const entries: Record<string, { value: string; isMarkdown: boolean; quoted: boolean }> = {};
  let pos = 0;
  const len = inner.length;

  const skipSep = (): void => {
    while (pos < len && /[\s,]/.test(inner[pos]!)) pos++;
  };

  while (pos < len) {
    skipSep();
    if (pos >= len) break;

    const keyStart = pos;
    while (pos < len && /[A-Za-z0-9_-]/.test(inner[pos]!)) pos++;
    const key = inner.slice(keyStart, pos).trim();
    if (!key) {
      throw new Error(`Line ${lineNo}: Expected a property name in "@{ ... }" near "${inner.slice(pos, pos + 20)}".`);
    }

    while (pos < len && /\s/.test(inner[pos]!)) pos++;
    if (inner[pos] !== ':') {
      throw new Error(`Line ${lineNo}: Expected ":" after property "${key}" in "@{ ... }".`);
    }
    pos++;
    while (pos < len && /\s/.test(inner[pos]!)) pos++;

    let value = '';
    let isMarkdown = false;
    let quoted = false;

    if (inner.startsWith('"`', pos)) {
      const close = inner.indexOf('`"', pos + 2);
      if (close === -1) {
        throw new Error(`Line ${lineNo}: Unclosed markdown string for "${key}" in "@{ ... }".`);
      }
      value = inner.slice(pos + 2, close);
      isMarkdown = true;
      quoted = true;
      pos = close + 2;
    } else if (inner[pos] === '"' || inner[pos] === "'") {
      const q = inner[pos]!;
      pos++;
      const start = pos;
      let closed = false;
      while (pos < len) {
        if (inner[pos] === '\\' && pos + 1 < len) {
          pos += 2;
          continue;
        }
        if (inner[pos] === q) {
          value = inner.slice(start, pos);
          pos++;
          closed = true;
          quoted = true;
          break;
        }
        pos++;
      }
      if (!closed) {
        throw new Error(`Line ${lineNo}: Unclosed quoted value for "${key}" in "@{ ... }".`);
      }
    } else {
      const start = pos;
      while (pos < len && inner[pos] !== ',' && inner[pos] !== '\n') pos++;
      value = inner.slice(start, pos).trim();
    }

    entries[key.toLowerCase()] = { value, isMarkdown, quoted };
  }

  return entries;
}

interface InlineEdgeMatch {
  startHead: string | undefined;
  rawLabel: string;
  runLen: number;
  endHead: string | undefined;
  consumed: number;
}

function isWhitespaceAt(s: string, idx: number): boolean {
  if (idx < 0 || idx >= s.length) return false;
  const c = s.charCodeAt(idx);
  if (c === 32 || c === 9 || c === 10 || c === 13 || c === 11 || c === 12 || c === 0xa0) return true;
  return c >= 0x1680 && /\s/.test(s[idx]!);
}

// Linear-time matcher for inline-text edges (`-. text .->`, `== text ==>`, `-- text -->`).
// Avoids the cubic backtracking of `/\s+(.+?)\s+-{2,}/` on long whitespace runs.
function matchInlineTextEdge(rem: string, kind: 'dotted' | 'thick' | 'solid'): InlineEdgeMatch | null {
  const len = rem.length;
  let p = 0;
  let startHead: string | undefined;
  if (p < len && (rem[p] === '<' || rem[p] === 'o' || rem[p] === 'x')) {
    startHead = rem[p];
    p++;
  }
  const openToken = kind === 'dotted' ? '-.' : kind === 'thick' ? '==' : '--';
  if (!rem.startsWith(openToken, p)) return null;
  p += 2;
  const wsStart = p;
  while (p < len && isWhitespaceAt(rem, p)) p++;
  if (p === wsStart) return null;

  const matchCloserAt = (c: number): { runLen: number; endHead: string | undefined; endPos: number } | null => {
    let runLen: number;
    let after: number;
    if (kind === 'dotted') {
      if (!rem.startsWith('.-', c)) return null;
      runLen = 1;
      after = c + 2;
    } else {
      const code = kind === 'thick' ? 61 : 45;
      let k = c;
      while (k < len && rem.charCodeAt(k) === code) k++;
      runLen = k - c;
      if (runLen < 2) return null;
      after = k;
    }
    let endHead: string | undefined;
    if (after < len && (rem[after] === '>' || rem[after] === 'o' || rem[after] === 'x')) {
      endHead = rem[after];
      after++;
    }
    if (after < len && !isWhitespaceAt(rem, after) && !isIdStart(rem[after]!)) return null;
    return { runLen, endHead, endPos: after };
  };

  const matchTrailingCloser = (afterLabel: number): { runLen: number; endHead: string | undefined; endPos: number } | null => {
    let c = afterLabel;
    while (c < len && isWhitespaceAt(rem, c)) c++;
    if (c === afterLabel) return null;
    return matchCloserAt(c);
  };

  if (rem.startsWith('"`', p)) {
    const close = rem.indexOf('`"', p + 2);
    if (close !== -1) {
      const cl = matchTrailingCloser(close + 2);
      if (cl) return { startHead, rawLabel: rem.slice(p, close + 2), ...cl, consumed: cl.endPos };
    }
  }
  if (rem.charCodeAt(p) === 34) {
    let q = p + 1;
    while (q < len) {
      const c = rem.charCodeAt(q);
      if (c === 92 && q + 1 < len) {
        q += 2;
        continue;
      }
      if (c === 34) {
        const cl = matchTrailingCloser(q + 1);
        if (cl) return { startHead, rawLabel: rem.slice(p, q + 1), ...cl, consumed: cl.endPos };
        break;
      }
      q++;
    }
  }
  if (p - wsStart >= 3) {
    const cl = matchCloserAt(p);
    if (cl) return { startHead, rawLabel: ' ', ...cl, consumed: cl.endPos };
  }

  let lineEnd = p;
  while (lineEnd < len) {
    const c = rem.charCodeAt(lineEnd);
    if (c === 10 || c === 13 || c === 0x2028 || c === 0x2029) break;
    lineEnd++;
  }
  const matchAfterLineEnd = (): InlineEdgeMatch | null => {
    let afterNl = lineEnd;
    while (afterNl < len && isWhitespaceAt(rem, afterNl)) afterNl++;
    if (afterNl === lineEnd || afterNl === p) return null;
    const cl = matchCloserAt(afterNl);
    return cl ? { startHead, rawLabel: rem.slice(p, lineEnd), ...cl, consumed: cl.endPos } : null;
  };
  if (kind === 'dotted') {
    const dot = rem.indexOf('.', p);
    if (dot !== -1 && dot < lineEnd) {
      if (dot <= p || !isWhitespaceAt(rem, dot - 1)) return null;
      const cl = matchCloserAt(dot);
      return cl ? { startHead, rawLabel: rem.slice(p, dot), ...cl, consumed: cl.endPos } : null;
    }
    return matchAfterLineEnd();
  }
  const needle = kind === 'thick' ? '==' : '--';
  const code = kind === 'thick' ? 61 : 45;
  let search = p + 2;
  while (search < lineEnd) {
    const c = rem.indexOf(needle, search);
    if (c === -1 || c >= lineEnd) break;
    if (isWhitespaceAt(rem, c - 1)) {
      const cl = matchCloserAt(c);
      if (cl) return { startHead, rawLabel: rem.slice(p, c), ...cl, consumed: cl.endPos };
    }
    let next = c + 2;
    while (next < lineEnd && rem.charCodeAt(next) === code) next++;
    search = next;
  }
  return matchAfterLineEnd();
}

function isIdStart(ch: string): boolean {
  return /[A-Za-z0-9_]/.test(ch);
}

function isArrowStartAt(s: string, pos: number): boolean {
  const ch = s[pos];
  const next = s[pos + 1];
  if (!ch) return false;
  if (ch === '-') {
    return next === '-' || next === '.' || next === '>' || next === 'o' || next === 'x';
  }
  if (ch === '=' && next === '=') return true;
  if (ch === '~' && next === '~') return true;
  if (ch === '<' && (next === '-' || next === '=')) return true;
  if (
    (ch === 'o' || ch === 'x') &&
    (s.startsWith('--', pos + 1) || s.startsWith('-.', pos + 1) || s.startsWith('==', pos + 1))
  ) {
    return true;
  }
  return false;
}

interface ParsedMetaRaw {
  entries: Record<string, { value: string; isMarkdown: boolean; quoted: boolean }>;
  lineNo: number;
}

interface ParsedNodeExpr {
  id: string;
  shape: NodeShape | null;
  label: string | null;
  isMarkdown: boolean;
  inlineIcon: OrbitIconName | undefined;
  hasExplicitLabel: boolean;
  media?: NodeMediaSpec | undefined;
  meta?: ParsedMetaRaw | undefined;
  classes: string[];
}

interface ParsedEdgeOp {
  id: string | null;
  lineStyle: EdgeLineStyle;
  startHead: EdgeHead;
  endHead: EdgeHead;
  label: string | null;
  isMarkdown: boolean;
  minLen: number;
}

class LineScanner {
  readonly src: string;
  readonly lineNo: number;
  pos = 0;

  constructor(src: string, lineNo: number) {
    this.src = src;
    this.lineNo = lineNo;
  }

  fail(why: string): never {
    throw new Error(`Line ${this.lineNo}: ${why}`);
  }

  skipSpaces(): void {
    while (this.pos < this.src.length && /\s/.test(this.src[this.pos]!)) {
      this.pos++;
    }
  }

  eof(): boolean {
    this.skipSpaces();
    return this.pos >= this.src.length;
  }

  peek(n = 0): string {
    return this.src[this.pos + n] ?? '';
  }

  rest(): string {
    return this.src.slice(this.pos);
  }

  readId(): string {
    this.skipSpaces();
    const start = this.pos;
    if (start >= this.src.length || !isIdStart(this.src[start]!)) {
      this.fail(`Expected a node identifier near "${this.rest().slice(0, 20)}".`);
    }
    while (this.pos < this.src.length) {
      const ch = this.src[this.pos]!;
      if (isIdStart(ch)) {
        this.pos++;
        continue;
      }
      if (ch === '-' && !isArrowStartAt(this.src, this.pos) && isIdStart(this.src[this.pos + 1] ?? '')) {
        this.pos++;
        continue;
      }
      break;
    }
    return this.src.slice(start, this.pos);
  }

  private tryReadQuotedBefore(closers: string[]): { text: string; closer: string; isMarkdown: boolean } | null {
    if (this.src.startsWith('"`', this.pos)) {
      const close = this.src.indexOf('`"', this.pos + 2);
      if (close !== -1) {
        let j = close + 2;
        while (j < this.src.length && /\s/.test(this.src[j]!)) j++;
        for (const closer of closers) {
          if (this.src.startsWith(closer, j)) {
            const inner = this.src.slice(this.pos + 2, close);
            this.pos = j + closer.length;
            return { text: inner, closer, isMarkdown: true };
          }
        }
      }
      return null;
    }
    if (this.src[this.pos] !== '"') return null;
    let i = this.pos + 1;
    while (i < this.src.length) {
      const ch = this.src[i]!;
      if (ch === '\\' && i + 1 < this.src.length) {
        i += 2;
        continue;
      }
      if (ch === '"') {
        let j = i + 1;
        while (j < this.src.length && /\s/.test(this.src[j]!)) j++;
        for (const closer of closers) {
          if (this.src.startsWith(closer, j)) {
            const inner = this.src.slice(this.pos + 1, i);
            this.pos = j + closer.length;
            return { text: inner, closer, isMarkdown: false };
          }
        }
        return null;
      }
      i++;
    }
    return null;
  }

  private readShapeBody(
    nodeId: string,
    openChar: string,
    closers: string[],
    expectedClose: string
  ): { text: string; closer: string; isMarkdown: boolean; quoted: boolean } {
    const quoted = this.tryReadQuotedBefore(closers);
    if (quoted) return { ...quoted, quoted: true };

    const start = this.pos;
    let depth = 0;

    for (let i = start; i < this.src.length; i++) {
      const ch = this.src[i]!;
      if (depth === 0) {
        for (const closer of closers) {
          if (this.src.startsWith(closer, i)) {
            const inner = this.src.slice(start, i);
            this.pos = i + closer.length;
            return { text: inner, closer, isMarkdown: false, quoted: false };
          }
        }
      }

      if (openChar === '[' && ch === '[') depth++;
      else if (openChar === '[' && ch === ']' && depth > 0) depth--;
      else if (openChar === '(' && ch === '(') depth++;
      else if (openChar === '(' && ch === ')' && depth > 0) depth--;
      else if (openChar === '{' && ch === '{') depth++;
      else if (openChar === '{' && ch === '}' && depth > 0) depth--;
    }

    this.fail(`Unclosed shape delimiter for node "${nodeId}" (expected "${expectedClose}").`);
  }

  private readMetaBlock(): ParsedMetaRaw {
    // Assumes `this.src.startsWith('@{', this.pos)`
    this.pos += 2;
    const start = this.pos;
    let depth = 1;
    let inQuotes = false;
    let quoteChar = '';
    let inMd = false;

    while (this.pos < this.src.length) {
      const ch = this.src[this.pos]!;
      if (inMd) {
        if (ch === '`' && this.src[this.pos + 1] === '"') {
          inMd = false;
          this.pos += 2;
          continue;
        }
        this.pos++;
        continue;
      }
      if (!inQuotes && ch === '"' && this.src[this.pos + 1] === '`') {
        inMd = true;
        this.pos += 2;
        continue;
      }
      if (inQuotes) {
        if (ch === '\\' && this.pos + 1 < this.src.length) {
          this.pos += 2;
          continue;
        }
        if (ch === quoteChar) inQuotes = false;
        this.pos++;
        continue;
      }
      if (ch === '"' || ch === "'") {
        inQuotes = true;
        quoteChar = ch;
        this.pos++;
        continue;
      }
      if (ch === '{') depth++;
      else if (ch === '}') {
        depth--;
        if (depth === 0) {
          const inner = this.src.slice(start, this.pos);
          this.pos++;
          return { entries: parseMetadataEntries(inner, this.lineNo), lineNo: this.lineNo };
        }
      }
      this.pos++;
    }

    this.fail('Unclosed metadata block "@{ ... }" (expected "}").');
  }

  readNodeExpr(): ParsedNodeExpr {
    this.skipSpaces();
    const id = this.readId();
    let shape: NodeShape | null = null;
    let label: string | null = null;
    let isMarkdown = false;
    let inlineIcon: OrbitIconName | undefined;
    let hasExplicitLabel = false;
    let media: NodeMediaSpec | undefined;
    let meta: ParsedMetaRaw | undefined;

    // Check for Mermaid v11+ `@{ ... }` node/subgraph/edge metadata block.
    const savedBeforeMeta = this.pos;
    this.skipSpaces();
    if (this.src.startsWith('@{', this.pos)) {
      meta = this.readMetaBlock();
    } else {
      this.pos = savedBeforeMeta;
    }

    if (meta) {
      const e = meta.entries;
      if (e['shape']) {
        const resolved = resolveNamedShape(e['shape'].value);
        if (!resolved) {
          this.fail(`Unknown flowchart shape "${e['shape'].value}" on node "${id}".`);
        }
        shape = resolved;
      }
      if (e['icon']) {
        shape = 'icon';
        const resolvedIcon = resolveOrbitIcon(e['icon'].value);
        const formRaw = e['form']?.value.toLowerCase();
        const form: IconForm =
          formRaw === 'square' || formRaw === 'circle' || formRaw === 'rounded' ? formRaw : 'none';
        const posRaw = e['pos']?.value.toLowerCase();
        const pos: MediaLabelPos = posRaw === 't' ? 't' : 'b';
        const hNum = e['h'] ? Number(e['h'].value) : 48;
        const height = Number.isFinite(hNum) && hNum > 0 ? Math.max(24, Math.min(160, hNum)) : 48;
        media = { ...(resolvedIcon ? { icon: resolvedIcon } : {}), form, pos, height };
      } else if (e['img']) {
        // Security: discard img URL immediately; never retain or emit it anywhere.
        shape = 'img';
        const posRaw = e['pos']?.value.toLowerCase();
        const pos: MediaLabelPos = posRaw === 't' ? 't' : 'b';
        const wNum = e['w'] ? Number(e['w'].value) : NaN;
        const hNum = e['h'] ? Number(e['h'].value) : NaN;
        const constraint = e['constraint']?.value.toLowerCase() === 'on' ? 'on' : 'off';
        const height = Number.isFinite(hNum) && hNum > 0 ? Math.max(28, Math.min(280, hNum)) : 60;
        const width =
          Number.isFinite(wNum) && wNum > 0
            ? Math.max(28, Math.min(360, wNum))
            : constraint === 'on'
              ? Math.round(height * 1.33)
              : 80;
        media = { pos, width, height, constraint };
      }

      if (e['label']) {
        const raw = e['label'];
        const norm = raw.isMarkdown
          ? normalizeLabelInfo('`' + raw.value + '`', true)
          : normalizeLabelInfo(raw.value, raw.quoted);
        label = norm.text;
        isMarkdown = norm.isMarkdown;
        inlineIcon = norm.inlineIcon;
        hasExplicitLabel = true;
      } else if (shape !== null) {
        if (EMPTY_DEFAULT_LABEL_SHAPES.has(shape) && !(shape === 'icon' && !media?.icon)) {
          label = '';
          hasExplicitLabel = false;
        } else {
          label = id;
          hasExplicitLabel = false;
        }
      }
    } else {
      const rem = this.rest();
      const applyBody = (
        s: NodeShape,
        body: { text: string; isMarkdown: boolean; quoted: boolean }
      ): void => {
        const norm = body.isMarkdown
          ? normalizeLabelInfo('`' + body.text + '`', true)
          : normalizeLabelInfo(body.text, body.quoted);
        shape = s;
        label = norm.text;
        isMarkdown = norm.isMarkdown;
        inlineIcon = norm.inlineIcon;
        hasExplicitLabel = true;
      };

      if (rem.startsWith('(((')) {
        this.pos += 3;
        applyBody('double-circle', this.readShapeBody(id, '(', [')))'], ')))'));
      } else if (rem.startsWith('((')) {
        this.pos += 2;
        applyBody('circle', this.readShapeBody(id, '(', ['))'], '))'));
      } else if (rem.startsWith('([')) {
        this.pos += 2;
        applyBody('stadium', this.readShapeBody(id, '[', ['])'], '])'));
      } else if (rem.startsWith('(-')) {
        this.pos += 2;
        applyBody('ellipse', this.readShapeBody(id, '(', ['-)'], '-)'));
      } else if (rem.startsWith('[[')) {
        this.pos += 2;
        applyBody('subroutine', this.readShapeBody(id, '[', [']]'], ']]'));
      } else if (rem.startsWith('[(')) {
        this.pos += 2;
        applyBody('cylinder', this.readShapeBody(id, '(', [')]'], ')]'));
      } else if (rem.startsWith('{{')) {
        this.pos += 2;
        applyBody('hexagon', this.readShapeBody(id, '{', ['}}'], '}}'));
      } else if (rem.startsWith('[/')) {
        this.pos += 2;
        const body = this.readShapeBody(id, '[', ['/]','\\]'], '/] or \\]');
        applyBody(body.closer === '/]' ? 'parallelogram' : 'trapezoid', body);
      } else if (rem.startsWith('[\\')) {
        this.pos += 2;
        const body = this.readShapeBody(id, '[', ['\\]', '/]'], '\\] or /]');
        applyBody(body.closer === '\\]' ? 'parallelogram-alt' : 'trapezoid-alt', body);
      } else if (rem.startsWith('[')) {
        this.pos += 1;
        applyBody('rect', this.readShapeBody(id, '[', [']'], ']'));
      } else if (rem.startsWith('(')) {
        this.pos += 1;
        applyBody('rounded', this.readShapeBody(id, '(', [')'], ')'));
      } else if (rem.startsWith('{')) {
        this.pos += 1;
        applyBody('diamond', this.readShapeBody(id, '{', ['}'], '}'));
      } else if (rem.startsWith('>')) {
        this.pos += 1;
        applyBody('asymmetric', this.readShapeBody(id, '[', [']'], ']'));
      }
    }

    const classes: string[] = [];
    while (this.src.startsWith(':::', this.pos)) {
      this.pos += 3;
      const clsMatch = this.rest().match(/^([A-Za-z_][A-Za-z0-9_-]*)/);
      if (!clsMatch) {
        this.fail(`Expected a class name after ":::" on node "${id}".`);
      }
      classes.push(clsMatch[1]!);
      this.pos += clsMatch[1]!.length;
    }

    return { id, shape, label, isMarkdown, inlineIcon, hasExplicitLabel, media, meta, classes };
  }

  readNodeGroup(): ParsedNodeExpr[] {
    const group: ParsedNodeExpr[] = [this.readNodeExpr()];
    while (true) {
      this.skipSpaces();
      if (this.peek() === '&') {
        this.pos++;
        this.skipSpaces();
        group.push(this.readNodeExpr());
      } else {
        break;
      }
    }
    return group;
  }

  private readPipeLabel(): { text: string; isMarkdown: boolean } | null {
    this.skipSpaces();
    if (this.peek() !== '|') return null;
    this.pos++;
    const start = this.pos;

    this.skipSpaces();
    if (this.src.startsWith('"`', this.pos)) {
      const close = this.src.indexOf('`"', this.pos + 2);
      if (close !== -1) {
        let j = close + 2;
        while (j < this.src.length && /\s/.test(this.src[j]!)) j++;
        if (this.src[j] === '|') {
          const norm = normalizeLabelInfo('`' + this.src.slice(this.pos + 2, close) + '`', true);
          this.pos = j + 1;
          return { text: norm.text, isMarkdown: norm.isMarkdown };
        }
      }
    }
    if (this.peek() === '"') {
      const qStart = this.pos + 1;
      let i = qStart;
      while (i < this.src.length) {
        if (this.src[i] === '\\' && i + 1 < this.src.length) {
          i += 2;
          continue;
        }
        if (this.src[i] === '"') {
          let j = i + 1;
          while (j < this.src.length && /\s/.test(this.src[j]!)) j++;
          if (this.src[j] === '|') {
            const norm = normalizeLabelInfo(this.src.slice(qStart, i), true);
            this.pos = j + 1;
            return { text: norm.text, isMarkdown: norm.isMarkdown };
          }
          break;
        }
        i++;
      }
    }

    const closeIdx = this.src.indexOf('|', start);
    if (closeIdx === -1) {
      this.fail('Unclosed edge label (expected "|").');
    }
    const norm = normalizeLabelInfo(this.src.slice(start, closeIdx));
    this.pos = closeIdx + 1;
    return { text: norm.text, isMarkdown: norm.isMarkdown };
  }

  private parseHeadChar(ch: string | undefined): EdgeHead {
    if (ch === '<' || ch === '>') return 'arrow';
    if (ch === 'o') return 'circle';
    if (ch === 'x') return 'cross';
    return 'none';
  }

  tryReadEdgeOp(): ParsedEdgeOp | null {
    this.skipSpaces();
    if (this.pos >= this.src.length) return null;

    const savedPos = this.pos;
    let edgeId: string | null = null;
    const idPrefix = this.rest().match(/^([A-Za-z_][A-Za-z0-9_-]*)@(?=[-=.o<x~])/);
    if (idPrefix) {
      edgeId = idPrefix[1]!;
      this.pos += idPrefix[0].length;
    }

    const rem = this.rest();

    if (/^-(?:>|o|x)(?!-)/.test(rem)) {
      this.fail(`Single-dash arrow "${rem.slice(0, 2)}" is not supported in flowcharts. Use "-->", "--o", or "--x" instead.`);
    }

    // 1. Invisible edge: `~~~`
    let m = rem.match(/^(~{3,})/);
    if (m) {
      this.pos += m[0].length;
      const pipe = this.readPipeLabel();
      return {
        id: edgeId,
        lineStyle: 'invisible',
        startHead: 'none',
        endHead: 'none',
        label: pipe ? pipe.text : null,
        isMarkdown: pipe ? pipe.isMarkdown : false,
        minLen: clampEdgeMinLen(m[1]!.length - 2),
      };
    }

    // 2. Dotted inline text edge
    const dotInline = matchInlineTextEdge(rem, 'dotted');
    if (dotInline) {
      const norm = normalizeLabelInfo(dotInline.rawLabel.trim());
      this.pos += dotInline.consumed;
      return {
        id: edgeId,
        lineStyle: 'dotted',
        startHead: this.parseHeadChar(dotInline.startHead),
        endHead: this.parseHeadChar(dotInline.endHead),
        label: norm.text,
        isMarkdown: norm.isMarkdown,
        minLen: 1,
      };
    }

    // 3. Direct dotted edge
    m = rem.match(/^([<ox])?(-\.+-)([>ox])?/);
    if (m) {
      const dots = m[2]!.length - 2;
      this.pos += m[0].length;
      const pipe = this.readPipeLabel();
      return {
        id: edgeId,
        lineStyle: 'dotted',
        startHead: this.parseHeadChar(m[1]),
        endHead: this.parseHeadChar(m[3]),
        label: pipe ? pipe.text : null,
        isMarkdown: pipe ? pipe.isMarkdown : false,
        minLen: clampEdgeMinLen(dots),
      };
    }

    // 4. Thick inline text edge
    const thickInline = matchInlineTextEdge(rem, 'thick');
    if (thickInline && (thickInline.endHead || thickInline.runLen >= 3)) {
      const norm = normalizeLabelInfo(thickInline.rawLabel.trim());
      this.pos += thickInline.consumed;
      return {
        id: edgeId,
        lineStyle: 'thick',
        startHead: this.parseHeadChar(thickInline.startHead),
        endHead: this.parseHeadChar(thickInline.endHead),
        label: norm.text,
        isMarkdown: norm.isMarkdown,
        minLen: clampEdgeMinLen(thickInline.runLen - (thickInline.endHead ? 1 : 2)),
      };
    }

    // 5. Direct thick edge
    m = rem.match(/^([<ox])?(={2,})([>ox])?/);
    if (m && (m[1] || m[3] || m[2]!.length >= 3)) {
      this.pos += m[0].length;
      const pipe = this.readPipeLabel();
      return {
        id: edgeId,
        lineStyle: 'thick',
        startHead: this.parseHeadChar(m[1]),
        endHead: this.parseHeadChar(m[3]),
        label: pipe ? pipe.text : null,
        isMarkdown: pipe ? pipe.isMarkdown : false,
        minLen: clampEdgeMinLen(m[2]!.length - (m[3] || m[1] ? 1 : 2)),
      };
    }

    // 6. Solid inline text edge
    const solidInline = matchInlineTextEdge(rem, 'solid');
    if (solidInline && (solidInline.endHead || solidInline.runLen >= 3)) {
      const norm = normalizeLabelInfo(solidInline.rawLabel.trim());
      this.pos += solidInline.consumed;
      return {
        id: edgeId,
        lineStyle: 'solid',
        startHead: this.parseHeadChar(solidInline.startHead),
        endHead: this.parseHeadChar(solidInline.endHead),
        label: norm.text,
        isMarkdown: norm.isMarkdown,
        minLen: clampEdgeMinLen(solidInline.runLen - (solidInline.endHead ? 1 : 2)),
      };
    }

    // 7. Direct solid edge
    m = rem.match(/^([<ox])?(-{2,})([>ox])?/);
    if (m && (m[1] || m[3] || m[2]!.length >= 3)) {
      this.pos += m[0].length;
      const pipe = this.readPipeLabel();
      return {
        id: edgeId,
        lineStyle: 'solid',
        startHead: this.parseHeadChar(m[1]),
        endHead: this.parseHeadChar(m[3]),
        label: pipe ? pipe.text : null,
        isMarkdown: pipe ? pipe.isMarkdown : false,
        minLen: clampEdgeMinLen(m[2]!.length - (m[3] || m[1] ? 1 : 2)),
      };
    }

    if (edgeId !== null) {
      this.fail(`Expected an edge operator after "${edgeId}@".`);
    }
    this.pos = savedPos;
    return null;
  }
}

const CLASS_NAME_RE = /^[A-Za-z_][A-Za-z0-9_-]*$/;
const TARGET_ID_RE = /^[A-Za-z0-9_-]+$/;
const LINK_INDEX_RE = /^\d+$/;

// Linear-time scanner for `<keyword> <item1, item2, ...> <rest>` statements.
// Splits on commas once and validates each item without backtracking.
function parseKeywordListStatement(
  stmt: string,
  keyword: string,
  itemRe: RegExp,
  allowDefault = false
): { items: string[]; rest: string } | null {
  if (!stmt.startsWith(keyword)) return null;
  let start = keyword.length;
  if (start >= stmt.length || !isWhitespaceAt(stmt, start)) return null;
  while (start < stmt.length && isWhitespaceAt(stmt, start)) start++;
  if (start >= stmt.length) return null;

  const tail = stmt.slice(start);
  const parts = tail.split(',');
  const items: string[] = [];
  let offset = 0;

  for (let idx = 0; idx < parts.length; idx++) {
    const part = parts[idx]!;
    let a = 0;
    while (a < part.length && isWhitespaceAt(part, a)) a++;
    let b = part.length;
    while (b > a && isWhitespaceAt(part, b - 1)) b--;
    if (a === b) return null;

    let ws = a;
    while (ws < b && !isWhitespaceAt(part, ws)) ws++;
    const token = part.slice(a, ws);

    if (ws < b) {
      if (allowDefault && idx === 0 && token === 'default') {
        items.push(token);
      } else if (itemRe.test(token)) {
        items.push(token);
      } else {
        return null;
      }
      let restStart = ws;
      while (restStart < part.length && isWhitespaceAt(part, restStart)) restStart++;
      const rest = tail.slice(offset + restStart).trim();
      return rest ? { items, rest } : null;
    }

    if (!itemRe.test(token)) return null;
    items.push(token);
    offset += part.length + 1;
  }

  return null;
}

// Linear-time extractor for `%%{init: ...}%%` directives on a single logical line.
// Stops immediately once no closing `}%%` remains so repeated unclosed `%%{init:` stays O(n).
function extractInitDirectives(line: string): { bodies: string[]; cleaned: string } | null {
  if (line.indexOf('}%%') === -1) return null;
  let bodies: string[] | null = null;
  let cleaned = '';
  let lastEmit = 0;
  let search = 0;

  while (search < line.length) {
    const open = line.indexOf('%%{', search);
    if (open === -1) break;
    let p = open + 3;
    while (p < line.length && isWhitespaceAt(line, p)) p++;
    if (line.slice(p, p + 4).toLowerCase() !== 'init') {
      search = p;
      continue;
    }
    p += 4;
    while (p < line.length && isWhitespaceAt(line, p)) p++;
    if (line[p] !== ':') {
      search = p;
      continue;
    }
    const close = line.indexOf('}%%', p + 1);
    if (close === -1) break;
    if (!bodies) bodies = [];
    bodies.push(line.slice(p + 1, close));
    cleaned += line.slice(lastEmit, open);
    lastEmit = close + 3;
    search = lastEmit;
  }

  if (!bodies) return null;
  cleaned += line.slice(lastEmit);
  return { bodies, cleaned: cleaned.trim() };
}

function parseStyleProps(raw: string): Record<string, string> {
  const props: Record<string, string> = {};
  // Split on unescaped commas (Mermaid allows \, inside stroke-dasharray).
  const parts = raw.split(/(?<!\\),/);
  for (const part of parts) {
    const trimmed = part.trim();
    if (!trimmed) continue;
    const colon = trimmed.indexOf(':');
    if (colon <= 0) continue;
    const key = trimmed.slice(0, colon).trim().toLowerCase();
    const val = trimmed.slice(colon + 1).trim().replace(/\\,/g, ',');
    if (key && val) props[key] = val;
  }
  return props;
}

/**
 * Parse a Mermaid flowchart definition.
 * Thrown Error messages are plain text and may echo untrusted source text
 * verbatim; callers must insert them as text (never as HTML).
 */
export function parseFlowchart(src: string, limits?: Partial<FlowchartLimits>): ParsedFlowchart {
  if (typeof src !== 'string') {
    throw new Error('Expected flowchart source text.');
  }

  const maxBytes = limits?.maxBytes ?? DEFAULT_FLOWCHART_LIMITS.maxBytes;
  const maxLines = limits?.maxLines ?? DEFAULT_FLOWCHART_LIMITS.maxLines;
  const maxLineLength = limits?.maxLineLength ?? DEFAULT_FLOWCHART_LIMITS.maxLineLength;
  const maxNodes = limits?.maxNodes ?? DEFAULT_FLOWCHART_LIMITS.maxNodes;
  const maxEdges = limits?.maxEdges ?? DEFAULT_FLOWCHART_LIMITS.maxEdges;
  const maxSubgraphs = limits?.maxSubgraphs ?? DEFAULT_FLOWCHART_LIMITS.maxSubgraphs;
  const maxSubgraphDepth = limits?.maxSubgraphDepth ?? DEFAULT_FLOWCHART_LIMITS.maxSubgraphDepth;
  const maxLabelLength = limits?.maxLabelLength ?? DEFAULT_FLOWCHART_LIMITS.maxLabelLength;

  if (src.length > maxBytes || utf8ByteLength(src) > maxBytes) {
    throw new Error(`Flowchart source exceeds the ${maxBytes}-byte limit.`);
  }

  // Treat CRLF, LF, lone CR, U+2028, and U+2029 uniformly as line breaks so no
  // non-LF line terminator survives into logical lines or regex `.` matching.
  const rawLines = src.split(/\r\n|[\r\n\u2028\u2029]/);
  if (rawLines.length > maxLines) {
    throw new Error(`Flowchart source exceeds the ${maxLines}-line limit.`);
  }
  for (let i = 0; i < rawLines.length; i++) {
    checkLineLength(rawLines[i]!, maxLineLength, i + 1);
  }

  const config: FlowchartConfig = {
    curve: null,
    stepNumbers: false,
    stepDuration: null,
    markdownAutoWrap: true,
  };

  const front = parseYamlFrontMatter(rawLines, config, maxLabelLength);
  let title: string | null = front.title;
  let accTitle: string | null = null;
  let accDescr: string | null = null;
  const logicalLines = coalesceLogicalLines(rawLines, front.startIdx, maxLineLength);

  let keyword: 'flowchart' | 'graph' | null = null;
  let direction: FlowchartDirection = 'TD';

  const nodeMap = new Map<string, FlowNode>();
  const nodeClassSets = new Map<string, Set<string>>();
  const edgeClassSets = new Map<FlowEdge, Set<string>>();
  const addUniqueClass = (classes: string[], set: Set<string>, cls: string): void => {
    if (!set.has(cls)) {
      set.add(cls);
      classes.push(cls);
    }
  };
  const nodes: FlowNode[] = [];
  const edges: FlowEdge[] = [];
  const edgeById = new Map<string, FlowEdge>();
  const subgraphs: FlowSubgraph[] = [];
  const subgraphMap = new Map<string, FlowSubgraph>();
  const subgraphStack: Array<{ sg: FlowSubgraph; lineNo: number }> = [];
  const classDefs = new Map<string, ClassDefStyle>();
  const pendingClasses: Array<{ targetIds: string[]; className: string }> = [];
  const pendingTargetMeta: Array<{ id: string; meta: ParsedMetaRaw }> = [];
  let autoSgSeq = 0;

  function ensureNode(expr: ParsedNodeExpr, lineNo: number, activeSubgraph: FlowSubgraph | null): FlowNode {
    if (expr.label !== null) {
      checkLabelLength(expr.label, 'Node label', maxLabelLength, lineNo);
    }
    const existing = nodeMap.get(expr.id);
    if (existing) {
      if (expr.shape !== null && expr.label !== null) {
        const allowEmptyDefault =
          EMPTY_DEFAULT_LABEL_SHAPES.has(expr.shape) && !(expr.shape === 'icon' && !expr.media?.icon);
        const nextLabel = expr.hasExplicitLabel || allowEmptyDefault ? expr.label : expr.label || expr.id;
        checkLabelLength(nextLabel, 'Node label', maxLabelLength, lineNo);
        existing.shape = expr.shape;
        existing.label = nextLabel;
        existing.isMarkdown = expr.isMarkdown;
        existing.hasExplicitLabel = expr.hasExplicitLabel;
        existing.declared = true;
        if (!expr.inlineIcon && existing.media?.inlineIcon) {
          const rest: NodeMediaSpec = { ...existing.media };
          delete rest.inlineIcon;
          existing.media = Object.keys(rest).length > 0 ? rest : undefined;
        }
      }
      if (expr.media) {
        existing.media =
          expr.shape === 'icon'
            ? { ...existing.media, ...expr.media, icon: expr.media.icon }
            : { ...existing.media, ...expr.media };
      }
      if (expr.inlineIcon) {
        existing.media = { ...existing.media, inlineIcon: expr.inlineIcon };
      }
      const existingClasses = nodeClassSets.get(existing.id)!;
      for (const cls of expr.classes) {
        addUniqueClass(existing.classes, existingClasses, cls);
      }
      if (existing.subgraphId === null && activeSubgraph) {
        existing.subgraphId = activeSubgraph.id;
        if (!activeSubgraph.nodeIds.includes(existing.id)) {
          activeSubgraph.nodeIds.push(existing.id);
        }
      }
      return existing;
    }

    if (nodes.length >= maxNodes) {
      throw new Error(`Line ${lineNo}: Flowchart exceeds the ${maxNodes}-node limit.`);
    }

    const shape: NodeShape = expr.shape ?? 'rect';
    const allowEmptyDefault =
      EMPTY_DEFAULT_LABEL_SHAPES.has(shape) && !(shape === 'icon' && !expr.media?.icon);
    const label =
      expr.label !== null
        ? expr.hasExplicitLabel || allowEmptyDefault
          ? expr.label
          : expr.label || expr.id
        : expr.id;
    checkLabelLength(label, 'Node label', maxLabelLength, lineNo);
    const media: NodeMediaSpec | undefined =
      expr.media || expr.inlineIcon
        ? { ...expr.media, ...(expr.inlineIcon ? { inlineIcon: expr.inlineIcon } : {}) }
        : undefined;

    const node: FlowNode = {
      id: expr.id,
      label,
      isMarkdown: expr.isMarkdown,
      hasExplicitLabel: expr.hasExplicitLabel,
      shape,
      declared: expr.shape !== null,
      subgraphId: activeSubgraph ? activeSubgraph.id : null,
      classes: [...expr.classes],
      media,
      order: nodes.length,
    };
    nodeMap.set(node.id, node);
    nodeClassSets.set(node.id, new Set(node.classes));
    nodes.push(node);
    if (activeSubgraph) {
      activeSubgraph.nodeIds.push(node.id);
    }
    return node;
  }

  for (const logical of logicalLines) {
    const lineNo = logical.lineNo;
    checkLineLength(logical.text, maxLineLength, lineNo);
    const rawTrimmed = logical.text.trim();

    const accTitleMatch = rawTrimmed.match(/^accTitle\s*:(?!::)([\s\S]*)$/);
    if (accTitleMatch) {
      if (keyword === null) {
        throw new Error(`Line ${lineNo}: Expected a "flowchart" or "graph" header first (for example "flowchart TD").`);
      }
      const nextAccTitle = accTitleMatch[1]!.trim();
      if (nextAccTitle) checkLabelLength(nextAccTitle, 'accTitle', maxLabelLength, lineNo);
      accTitle = nextAccTitle || null;
      continue;
    }

    const accDescrLineMatch = rawTrimmed.match(/^accDescr\s*:(?!::)([\s\S]*)$/);
    if (accDescrLineMatch) {
      if (keyword === null) {
        throw new Error(`Line ${lineNo}: Expected a "flowchart" or "graph" header first (for example "flowchart TD").`);
      }
      const nextAccDescr = accDescrLineMatch[1]!.trim();
      if (nextAccDescr) checkLabelLength(nextAccDescr, 'accDescr', maxLabelLength, lineNo);
      accDescr = nextAccDescr || null;
      continue;
    }

    const accDescrOpen = rawTrimmed.match(/^accDescr\s*\{/);
    if (accDescrOpen) {
      if (keyword === null) {
        throw new Error(`Line ${lineNo}: Expected a "flowchart" or "graph" header first (for example "flowchart TD").`);
      }
      const closeIdx = rawTrimmed.indexOf('}', accDescrOpen[0].length);
      if (closeIdx === -1) {
        throw new Error(`Line ${lineNo}: Unclosed accDescr block (expected "}").`);
      }
      const trailing = stripLineComment(rawTrimmed.slice(closeIdx + 1)).replace(/;$/, '').trim();
      if (trailing) {
        throw new Error(`Line ${lineNo}: Unexpected trailing text "${trailing.slice(0, 24)}" after accDescr block.`);
      }
      const body = rawTrimmed
        .slice(accDescrOpen[0].length, closeIdx)
        .split('\n')
        .map((line) => line.trim())
        .join('\n')
        .trim();
      if (body) checkLabelLength(body, 'accDescr', maxLabelLength, lineNo);
      accDescr = body || null;
      continue;
    }

    let cleaned = stripLineComment(logical.text).trim();
    if (!cleaned) continue;

    // Extract any %%{init: ...}%% directives on this line.
    const extractedInit = extractInitDirectives(cleaned);
    if (extractedInit) {
      for (const body of extractedInit.bodies) {
        const initTitle = parseInitDirective(body.trim(), lineNo, config);
        if (initTitle) {
          checkLabelLength(initTitle, 'Chart title', maxLabelLength, lineNo);
          if (!title) title = initTitle;
        }
      }
      cleaned = extractedInit.cleaned;
      if (!cleaned) continue;
    }

    const statements = splitStatements(cleaned);

    for (const rawStmt of statements) {
      const stmt = rawStmt.trim();
      if (!stmt) continue;

      const fail = (why: string): never => {
        throw new Error(`Line ${lineNo}: ${why}`);
      };

      // Header
      const headerMatch = stmt.match(/^(flowchart|graph)(?:\s+(\S+))?(?:\s+([\s\S]+))?$/);
      if (headerMatch) {
        if (keyword !== null) {
          fail(`Duplicate "${headerMatch[1]}" header.`);
        }
        if (headerMatch[3]) {
          fail(`Unexpected trailing text "${headerMatch[3]}" in flowchart header.`);
        }
        keyword = headerMatch[1] as 'flowchart' | 'graph';
        const dirToken = headerMatch[2];
        if (dirToken) {
          if (!DIRECTIONS.has(dirToken as FlowchartDirection)) {
            fail(`Unsupported flowchart direction "${dirToken}". Use TD, TB, BT, LR, or RL.`);
          }
          direction = dirToken as FlowchartDirection;
        }
        continue;
      }

      if (keyword === null) {
        fail('Expected a "flowchart" or "graph" header first (for example "flowchart TD").');
      }

      // `end` closes current subgraph
      if (stmt === 'end') {
        const closed = subgraphStack.pop();
        if (!closed) {
          fail('Unexpected "end" outside a subgraph.');
        }
        continue;
      }

      // `subgraph ...`
      const sgMatch = stmt.match(/^subgraph(?:\s+([\s\S]*))?$/);
      if (sgMatch) {
        if (subgraphs.length >= maxSubgraphs) {
          fail(`Flowchart exceeds the ${maxSubgraphs}-subgraph limit.`);
        }
        if (subgraphStack.length >= maxSubgraphDepth) {
          fail(`Subgraph nesting exceeds the ${maxSubgraphDepth}-level limit.`);
        }
        const arg = (sgMatch[1] ?? '').trim();
        let sgId = '';
        let sgTitle = '';
        let sgTitleMd = false;

        if (!arg) {
          autoSgSeq++;
          sgId = `__sg_${autoSgSeq}`;
          sgTitle = '';
        } else {
          // Form 1: `subgraph id ["Title"]` or `subgraph id ["`Markdown`"]` or `subgraph id [Title]`
          const idBracket = arg.match(/^([A-Za-z_][A-Za-z0-9_-]*)\s*\[([\s\S]*)\]$/);
          if (idBracket) {
            sgId = idBracket[1]!;
            const norm = normalizeLabelInfo(idBracket[2]!.trim());
            sgTitle = norm.text;
            sgTitleMd = norm.isMarkdown;
          } else if (arg.startsWith('"`') && arg.endsWith('`"') && arg.length >= 4) {
            // Form 2a: `subgraph "`Markdown`"`
            autoSgSeq++;
            sgId = `__sg_${autoSgSeq}`;
            const norm = normalizeLabelInfo(arg);
            sgTitle = norm.text;
            sgTitleMd = norm.isMarkdown;
          } else if (arg.startsWith('"') && arg.endsWith('"') && arg.length >= 2) {
            // Form 2b: `subgraph "Title"`
            autoSgSeq++;
            sgId = `__sg_${autoSgSeq}`;
            const norm = normalizeLabelInfo(arg);
            sgTitle = norm.text;
            sgTitleMd = norm.isMarkdown;
          } else if (/^[A-Za-z_][A-Za-z0-9_-]*$/.test(arg)) {
            // Form 3: `subgraph id`
            sgId = arg;
            sgTitle = arg;
          } else if (arg.includes('[') && !arg.includes(']')) {
            fail('Unclosed subgraph title bracket (expected "]").');
          } else {
            // Form 4: `subgraph Plain Title Words`
            autoSgSeq++;
            sgId = `__sg_${autoSgSeq}`;
            const norm = normalizeLabelInfo(arg);
            sgTitle = norm.text;
            sgTitleMd = norm.isMarkdown;
          }
        }

        if (subgraphMap.has(sgId)) {
          fail(`Duplicate subgraph id "${sgId}".`);
        }
        checkLabelLength(sgTitle, 'Subgraph label', maxLabelLength, lineNo);

        const parent = subgraphStack.at(-1)?.sg ?? null;
        const sg: FlowSubgraph = {
          id: sgId,
          title: sgTitle,
          titleIsMarkdown: sgTitleMd,
          parentId: parent ? parent.id : null,
          direction: null,
          collapsed: false,
          nodeIds: [],
          childSubgraphIds: [],
          order: subgraphs.length,
        };
        subgraphs.push(sg);
        subgraphMap.set(sgId, sg);
        if (parent) {
          parent.childSubgraphIds.push(sgId);
        }
        subgraphStack.push({ sg, lineNo });
        continue;
      }

      // `direction <DIR>`
      const dirMatch = stmt.match(/^direction\s+(\S+)(?:\s+([\s\S]+))?$/);
      if (dirMatch) {
        if (dirMatch[2]) fail(`Unexpected text "${dirMatch[2]}" after direction.`);
        const dirToken = dirMatch[1]!;
        if (!DIRECTIONS.has(dirToken as FlowchartDirection)) {
          fail(`Unsupported direction "${dirToken}". Use TD, TB, BT, LR, or RL.`);
        }
        const top = subgraphStack.at(-1)?.sg;
        if (top) {
          top.direction = dirToken as FlowchartDirection;
        } else {
          direction = dirToken as FlowchartDirection;
        }
        continue;
      }

      // `classDef <name1,name2> <styles>`
      const classDefParsed = parseKeywordListStatement(stmt, 'classDef', CLASS_NAME_RE);
      if (classDefParsed) {
        const props = parseStyleProps(classDefParsed.rest);
        for (const name of classDefParsed.items) {
          const tone = resolveClassDefTone(name, props);
          classDefs.set(name, { name, props, tone });
        }
        continue;
      }
      if (/^classDef\b/.test(stmt)) {
        fail('Invalid classDef statement. Expected "classDef name prop:value".');
      }

      // `class <id1,id2> <className>` (applies to nodes and named edges)
      const classParsed = parseKeywordListStatement(stmt, 'class', TARGET_ID_RE);
      if (classParsed && CLASS_NAME_RE.test(classParsed.rest)) {
        if (!classParsed.items.length) fail('Expected at least one id in class statement.');
        pendingClasses.push({ targetIds: classParsed.items, className: classParsed.rest });
        continue;
      }
      if (/^class\b/.test(stmt)) {
        fail('Invalid class statement. Expected "class nodeA,nodeB className".');
      }

      // `style <id> <props>` — accepted and ignored (never paints arbitrary colors)
      if (parseKeywordListStatement(stmt, 'style', TARGET_ID_RE)) {
        continue;
      }
      if (/^style\b/.test(stmt)) {
        fail('Invalid style statement. Expected "style nodeId prop:value".');
      }

      // `linkStyle <default|indices> <props>` — accepted and ignored
      if (parseKeywordListStatement(stmt, 'linkStyle', LINK_INDEX_RE, true)) {
        continue;
      }
      if (/^linkStyle\b/.test(stmt)) {
        fail('Invalid linkStyle statement. Expected "linkStyle default|0,1 prop:value".');
      }

      // `click <id> ...` — accepted, completely inert
      if (/^click\s+[A-Za-z_][A-Za-z0-9_-]*\b/.test(stmt)) {
        continue;
      }
      if (/^click\b/.test(stmt)) {
        fail('Invalid click statement. Expected "click nodeId ...".');
      }

      // Standalone `href` directive — accepted, completely inert
      if (/^href\s+/.test(stmt)) {
        continue;
      }

      // Otherwise parse node(s), standalone metadata statement (`e1@{...}` / `sg1@{ view: collapsed }`), or edge chain
      const scanner: LineScanner = new LineScanner(stmt, lineNo);
      const activeSubgraph = subgraphStack.at(-1)?.sg ?? null;

      let leftGroup = scanner.readNodeGroup();
      for (const expr of leftGroup) {
        if (expr.label !== null) checkLabelLength(expr.label, 'Node label', maxLabelLength, lineNo);
      }
      let hasEdge = false;

      while (!scanner.eof()) {
        const op = scanner.tryReadEdgeOp();
        if (!op) {
          const rest = scanner.rest().slice(0, 24);
          scanner.fail(`Unexpected syntax "${rest}" (missing or unsupported edge operator).`);
        }
        if (op.label !== null) {
          checkLabelLength(op.label, 'Edge label', maxLabelLength, lineNo);
        }
        hasEdge = true;
        if (scanner.eof()) {
          scanner.fail('Expected a target node after edge operator.');
        }
        const rightGroup = scanner.readNodeGroup();
        for (const expr of rightGroup) {
          if (expr.label !== null) checkLabelLength(expr.label, 'Node label', maxLabelLength, lineNo);
        }

        for (const left of leftGroup) {
          const leftIsSg = left.shape === null && subgraphMap.has(left.id) && !nodeMap.has(left.id);
          if (!leftIsSg) ensureNode(left, lineNo, activeSubgraph);
          for (const right of rightGroup) {
            const rightIsSg = right.shape === null && subgraphMap.has(right.id) && !nodeMap.has(right.id);
            if (!rightIsSg) ensureNode(right, lineNo, activeSubgraph);
            if (edges.length >= maxEdges) {
              fail(`Flowchart exceeds the ${maxEdges}-edge limit.`);
            }
            const edge: FlowEdge = {
              index: edges.length,
              id: op.id,
              from: left.id,
              to: right.id,
              lineStyle: op.lineStyle,
              startHead: op.startHead,
              endHead: op.endHead,
              label: op.label,
              isMarkdown: op.isMarkdown,
              minLen: op.minLen,
              fromIsSubgraph: leftIsSg,
              toIsSubgraph: rightIsSg,
              classes: [],
              curve: null,
              animate: false,
              animation: null,
              step: null,
            };
            edges.push(edge);
            if (edge.id) {
              edgeById.set(edge.id, edge);
            }
          }
        }

        leftGroup = rightGroup;
      }

      if (!hasEdge) {
        for (const expr of leftGroup) {
          // Check if this standalone `id@{ ... }` targets an edge or a subgraph view rather than creating a node.
          if (expr.meta && expr.shape === null && expr.label === null) {
            pendingTargetMeta.push({ id: expr.id, meta: expr.meta });
            continue;
          }
          const isSg = expr.shape === null && subgraphMap.has(expr.id) && !nodeMap.has(expr.id);
          if (!isSg) ensureNode(expr, lineNo, activeSubgraph);
        }
      }
    }
  }

  if (keyword === null) {
    throw new Error('Expected a "flowchart" or "graph" header (for example "flowchart TD").');
  }

  if (subgraphStack.length > 0) {
    const unclosed = subgraphStack.at(-1)!;
    const label = unclosed.sg.title || unclosed.sg.id;
    throw new Error(`Line ${unclosed.lineNo}: Subgraph "${label}" is missing its "end".`);
  }

  // Apply standalone `id@{ ... }` metadata to edges or subgraphs (e.g., `e1@{ curve: basis, step: 1 }`, `one@{ view: collapsed }`).
  for (const item of pendingTargetMeta) {
    const entries = item.meta.entries;
    const metaLine = item.meta.lineNo;

    const edge = edgeById.get(item.id);
    if (edge) {
      if (entries['curve']) {
        const mapped = mapMermaidCurve(entries['curve'].value);
        if (!mapped) {
          throw new Error(`Line ${metaLine}: Unknown curve "${entries['curve'].value}" on edge "${item.id}".`);
        }
        edge.curve = mapped;
      }
      if (entries['animate']) {
        edge.animate = entries['animate'].value.toLowerCase() === 'true';
      }
      if (entries['animation']) {
        const anim = entries['animation'].value.toLowerCase();
        if (anim === 'fast' || anim === 'slow') {
          edge.animation = anim;
          edge.animate = true;
        }
      }
      if (entries['step']) {
        const n = Number(entries['step'].value);
        if (Number.isInteger(n) && n >= 1) {
          edge.step = n;
        }
      }
      continue;
    }

    const sg = subgraphMap.get(item.id);
    if (sg) {
      if (entries['view']) {
        const viewVal = entries['view'].value.toLowerCase();
        if (viewVal === 'collapsed') {
          if (!sg.title) checkLabelLength(sg.id, 'Subgraph label', maxLabelLength, metaLine);
          sg.collapsed = true;
        } else if (viewVal === 'expanded') sg.collapsed = false;
        else {
          throw new Error(`Line ${metaLine}: Unsupported subgraph view "${entries['view'].value}" on "${item.id}". Use "collapsed" or "expanded".`);
        }
      }
      continue;
    }

    // If a node already exists with this id (e.g. metadata without shape/label), keep it; otherwise fail if unknown target.
    if (!nodeMap.has(item.id)) {
      if (entries['view']) {
        throw new Error(`Line ${metaLine}: Subgraph "${item.id}" not found for "@{ view: ${entries['view'].value} }".`);
      }
      if (entries['curve'] || entries['animate'] || entries['animation'] || entries['step']) {
        throw new Error(`Line ${metaLine}: Edge "${item.id}" not found (declare it with "${item.id}@-->" first).`);
      }
    }
  }

  // Reconcile edges whose endpoint matched a subgraph declared AFTER the edge appeared.
  for (const edge of edges) {
    if (!edge.fromIsSubgraph && subgraphMap.has(edge.from)) {
      const node = nodeMap.get(edge.from);
      if (node && !node.declared) {
        edge.fromIsSubgraph = true;
      }
    }
    if (!edge.toIsSubgraph && subgraphMap.has(edge.to)) {
      const node = nodeMap.get(edge.to);
      if (node && !node.declared) {
        edge.toIsSubgraph = true;
      }
    }
  }

  // Remove implicit phantom nodes that turned out to be forward-referenced subgraph IDs.
  const phantomSgIds = new Set<string>();
  for (const edge of edges) {
    if (edge.fromIsSubgraph) phantomSgIds.add(edge.from);
    if (edge.toIsSubgraph) phantomSgIds.add(edge.to);
  }
  const finalNodes = nodes.filter((n) => !(phantomSgIds.has(n.id) && !n.declared));
  const finalNodeMap = new Map(finalNodes.map((n) => [n.id, n]));
  for (const sg of subgraphs) {
    sg.nodeIds = sg.nodeIds.filter((id) => finalNodeMap.has(id));
  }

  // Apply `class id1,id2 className` statements to matching nodes AND named edges.
  for (const item of pendingClasses) {
    for (const id of item.targetIds) {
      const node = finalNodeMap.get(id);
      if (node) {
        addUniqueClass(node.classes, nodeClassSets.get(node.id)!, item.className);
      }
      const edge = edgeById.get(id);
      if (edge) {
        let eSet = edgeClassSets.get(edge);
        if (!eSet) {
          eSet = new Set(edge.classes);
          edgeClassSets.set(edge, eSet);
        }
        addUniqueClass(edge.classes, eSet, item.className);
      }
    }
  }

  if (finalNodes.length === 0 && subgraphs.length === 0) {
    throw new Error('Flowchart contains no nodes or subgraphs.');
  }

  return {
    keyword,
    direction,
    title,
    accTitle,
    accDescr,
    config,
    nodes: finalNodes,
    edges,
    subgraphs,
    classDefs,
  };
}
