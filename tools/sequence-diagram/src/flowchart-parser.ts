import type { ClassDefStyle, EdgeHead, EdgeLineStyle, FlowchartDirection, FlowchartLimits, FlowEdge, FlowNode, FlowSubgraph, NodeShape, OrbitTone, ParsedFlowchart } from './flowchart-types.ts';

export const DEFAULT_FLOWCHART_LIMITS: Readonly<FlowchartLimits> = Object.freeze({
  maxBytes: 512 * 1024,
  maxLines: 5000,
  maxNodes: 200,
  maxEdges: 500,
  maxSubgraphs: 64,
});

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

function utf8ByteLength(value: string): number {
  if (typeof TextEncoder === 'function') {
    return new TextEncoder().encode(value).length;
  }
  return value.length;
}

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

  // Low-saturation neutrals map cleanly to gray.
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
    // If fill is white/very light gray, check stroke next before settling on gray.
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

function stripLineComment(line: string): string {
  let inQuotes = false;
  for (let i = 0; i < line.length; i++) {
    const ch = line[i]!;
    if (ch === '"' && line[i - 1] !== '\\') {
      inQuotes = !inQuotes;
      continue;
    }
    if (!inQuotes && ch === '%' && line[i + 1] === '%') {
      return line.slice(0, i);
    }
  }
  return line;
}

function splitStatements(line: string): string[] {
  const out: string[] = [];
  let start = 0;
  let inQuotes = false;
  let sq = 0;
  let paren = 0;
  let brace = 0;
  let inPipe = false;

  for (let i = 0; i < line.length; i++) {
    const ch = line[i]!;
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

function normalizeLabel(raw: string): string {
  return raw
    .replace(/\\"/g, '"')
    .replace(/#quot;/g, '"')
    .replace(/<br\s*\/?>/gi, '\n')
    .replace(/\\n/g, '\n')
    .trim();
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
  return false;
}

interface ParsedNodeExpr {
  id: string;
  shape: NodeShape | null;
  label: string | null;
  classes: string[];
}

interface ParsedEdgeOp {
  lineStyle: EdgeLineStyle;
  startHead: EdgeHead;
  endHead: EdgeHead;
  label: string | null;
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
      // Allow a single hyphen inside an ID (e.g. `step-1`) when it does not begin an edge operator.
      if (ch === '-' && !isArrowStartAt(this.src, this.pos) && isIdStart(this.src[this.pos + 1] ?? '')) {
        this.pos++;
        continue;
      }
      break;
    }
    return this.src.slice(start, this.pos);
  }

  private tryReadQuotedBefore(closers: string[]): { text: string; closer: string } | null {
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
            return { text: inner, closer };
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
  ): { text: string; closer: string } {
    const quoted = this.tryReadQuotedBefore(closers);
    if (quoted) return quoted;

    const start = this.pos;
    let depth = 0;

    for (let i = start; i < this.src.length; i++) {
      const ch = this.src[i]!;
      if (depth === 0) {
        for (const closer of closers) {
          if (this.src.startsWith(closer, i)) {
            const inner = this.src.slice(start, i);
            this.pos = i + closer.length;
            return { text: inner, closer };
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

  readNodeExpr(): ParsedNodeExpr {
    this.skipSpaces();
    const id = this.readId();
    let shape: NodeShape | null = null;
    let label: string | null = null;

    // Detect unsupported Mermaid v11 `@{ ... }` node metadata syntax clearly.
    const savedBeforeMeta = this.pos;
    this.skipSpaces();
    if (this.src.startsWith('@{', this.pos)) {
      this.fail('Mermaid v11 "@{ ... }" node syntax is not supported. Use standard bracket shapes.');
    }
    this.pos = savedBeforeMeta;

    const rem = this.rest();
    if (rem.startsWith('(((')) {
      this.pos += 3;
      const body = this.readShapeBody(id, '(', [')))'], ')))');
      shape = 'double-circle';
      label = normalizeLabel(body.text);
    } else if (rem.startsWith('((')) {
      this.pos += 2;
      const body = this.readShapeBody(id, '(', ['))'], '))');
      shape = 'circle';
      label = normalizeLabel(body.text);
    } else if (rem.startsWith('([')) {
      this.pos += 2;
      const body = this.readShapeBody(id, '[', ['])'], '])');
      shape = 'stadium';
      label = normalizeLabel(body.text);
    } else if (rem.startsWith('[[')) {
      this.pos += 2;
      const body = this.readShapeBody(id, '[', [']]'], ']]');
      shape = 'subroutine';
      label = normalizeLabel(body.text);
    } else if (rem.startsWith('[(')) {
      this.pos += 2;
      const body = this.readShapeBody(id, '(', [')]'], ')]');
      shape = 'cylinder';
      label = normalizeLabel(body.text);
    } else if (rem.startsWith('{{')) {
      this.pos += 2;
      const body = this.readShapeBody(id, '{', ['}}'], '}}');
      shape = 'hexagon';
      label = normalizeLabel(body.text);
    } else if (rem.startsWith('[/')) {
      this.pos += 2;
      const body = this.readShapeBody(id, '[', ['/]','\\]'], '/] or \\]');
      shape = body.closer === '/]' ? 'parallelogram' : 'trapezoid';
      label = normalizeLabel(body.text);
    } else if (rem.startsWith('[\\')) {
      this.pos += 2;
      const body = this.readShapeBody(id, '[', ['\\]', '/]'], '\\] or /]');
      shape = body.closer === '\\]' ? 'parallelogram-alt' : 'trapezoid-alt';
      label = normalizeLabel(body.text);
    } else if (rem.startsWith('[')) {
      this.pos += 1;
      const body = this.readShapeBody(id, '[', [']'], ']');
      shape = 'rect';
      label = normalizeLabel(body.text);
    } else if (rem.startsWith('(')) {
      this.pos += 1;
      const body = this.readShapeBody(id, '(', [')'], ')');
      shape = 'rounded';
      label = normalizeLabel(body.text);
    } else if (rem.startsWith('{')) {
      this.pos += 1;
      const body = this.readShapeBody(id, '{', ['}'], '}');
      shape = 'diamond';
      label = normalizeLabel(body.text);
    } else if (rem.startsWith('>')) {
      this.pos += 1;
      const body = this.readShapeBody(id, '[', [']'], ']');
      shape = 'asymmetric';
      label = normalizeLabel(body.text);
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

    return { id, shape, label, classes };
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

  private readPipeLabel(): string | null {
    this.skipSpaces();
    if (this.peek() !== '|') return null;
    this.pos++;
    const start = this.pos;

    // Support quoted pipe labels like `-->|"text with | or arrows"|`
    this.skipSpaces();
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
            const text = normalizeLabel(this.src.slice(qStart, i));
            this.pos = j + 1;
            return text;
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
    const text = normalizeLabel(this.src.slice(start, closeIdx));
    this.pos = closeIdx + 1;
    return text;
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

    const rem = this.rest();

    // Detect unsupported Mermaid v11 named edge IDs (`e1@-->`).
    if (/^[A-Za-z_][A-Za-z0-9_-]*@/.test(rem)) {
      this.fail('Named edge IDs ("id@-->") are not supported.');
    }

    // Detect invalid single-dash arrows like `->`, `-o`, `-x`.
    if (/^-(?:>|o|x)(?!-)/.test(rem)) {
      this.fail(`Single-dash arrow "${rem.slice(0, 2)}" is not supported in flowcharts. Use "-->", "--o", or "--x" instead.`);
    }

    // 1. Invisible edge: `~~~` (3 or more tildes)
    let m = rem.match(/^(~{3,})/);
    if (m) {
      this.pos += m[0].length;
      const label = this.readPipeLabel();
      return {
        lineStyle: 'invisible',
        startHead: 'none',
        endHead: 'none',
        label,
        minLen: Math.max(1, m[1]!.length - 2),
      };
    }

    // 2. Dotted inline text edge: `([<ox])?-. <text> .-(>+|[ox])?`
    m = rem.match(/^([<ox])?-\.\s+((?:"(?:\\.|[^"])*"|[^.\r\n])+?)\s+\.-([>ox])?(?=\s|[A-Za-z0-9_]|$)/);
    if (m) {
      const rawText = m[2]!.trim();
      const unwrapped = rawText.startsWith('"') && rawText.endsWith('"') ? rawText.slice(1, -1) : rawText;
      this.pos += m[0].length;
      return {
        lineStyle: 'dotted',
        startHead: this.parseHeadChar(m[1]),
        endHead: this.parseHeadChar(m[3]),
        label: normalizeLabel(unwrapped),
        minLen: 1,
      };
    }

    // 3. Direct dotted edge: `([<ox])?-\.+-(>+|[ox])?`
    m = rem.match(/^([<ox])?(-\.+-)([>ox])?/);
    if (m) {
      const dots = (m[2]!.match(/\./g) ?? []).length;
      this.pos += m[0].length;
      const label = this.readPipeLabel();
      return {
        lineStyle: 'dotted',
        startHead: this.parseHeadChar(m[1]),
        endHead: this.parseHeadChar(m[3]),
        label,
        minLen: Math.max(1, dots),
      };
    }

    // 4. Thick inline text edge: `([<ox])?== <text> ==(>|[ox]|=)`
    m = rem.match(/^([<ox])?==\s+((?:"(?:\\.|[^"])*"|.+?))\s+(={2,})([>ox])?(?=\s|[A-Za-z0-9_]|$)/);
    if (m && (m[4] || m[3]!.length >= 3)) {
      const rawText = m[2]!.trim();
      const unwrapped = rawText.startsWith('"') && rawText.endsWith('"') ? rawText.slice(1, -1) : rawText;
      this.pos += m[0].length;
      return {
        lineStyle: 'thick',
        startHead: this.parseHeadChar(m[1]),
        endHead: this.parseHeadChar(m[4]),
        label: normalizeLabel(unwrapped),
        minLen: Math.max(1, m[3]!.length - (m[4] ? 1 : 2)),
      };
    }

    // 5. Direct thick edge: `([<ox])?={2,}([>ox])?` (must be >=3 `=` if headless)
    m = rem.match(/^([<ox])?(={2,})([>ox])?/);
    if (m && (m[1] || m[3] || m[2]!.length >= 3)) {
      this.pos += m[0].length;
      const label = this.readPipeLabel();
      return {
        lineStyle: 'thick',
        startHead: this.parseHeadChar(m[1]),
        endHead: this.parseHeadChar(m[3]),
        label,
        minLen: Math.max(1, m[2]!.length - (m[3] || m[1] ? 1 : 2)),
      };
    }

    // 6. Solid inline text edge: `([<ox])?-- <text> --(>|[ox]|-)`
    m = rem.match(/^([<ox])?--\s+((?:"(?:\\.|[^"])*"|.+?))\s+(-{2,})([>ox])?(?=\s|[A-Za-z0-9_]|$)/);
    if (m && (m[4] || m[3]!.length >= 3)) {
      const rawText = m[2]!.trim();
      const unwrapped = rawText.startsWith('"') && rawText.endsWith('"') ? rawText.slice(1, -1) : rawText;
      this.pos += m[0].length;
      return {
        lineStyle: 'solid',
        startHead: this.parseHeadChar(m[1]),
        endHead: this.parseHeadChar(m[4]),
        label: normalizeLabel(unwrapped),
        minLen: Math.max(1, m[3]!.length - (m[4] ? 1 : 2)),
      };
    }

    // 7. Direct solid edge: `([<ox])?-{2,}([>ox])?` (must be >=3 `-` if headless, or have a head)
    m = rem.match(/^([<ox])?(-{2,})([>ox])?/);
    if (m && (m[1] || m[3] || m[2]!.length >= 3)) {
      this.pos += m[0].length;
      const label = this.readPipeLabel();
      return {
        lineStyle: 'solid',
        startHead: this.parseHeadChar(m[1]),
        endHead: this.parseHeadChar(m[3]),
        label,
        minLen: Math.max(1, m[2]!.length - (m[3] || m[1] ? 1 : 2)),
      };
    }

    return null;
  }
}

function parseStyleProps(raw: string): Record<string, string> {
  const props: Record<string, string> = {};
  for (const part of raw.split(',')) {
    const trimmed = part.trim();
    if (!trimmed) continue;
    const colon = trimmed.indexOf(':');
    if (colon <= 0) continue;
    const key = trimmed.slice(0, colon).trim().toLowerCase();
    const val = trimmed.slice(colon + 1).trim();
    if (key && val) props[key] = val;
  }
  return props;
}

export function parseFlowchart(src: string, limits?: Partial<FlowchartLimits>): ParsedFlowchart {
  if (typeof src !== 'string') {
    throw new Error('Expected flowchart source text.');
  }

  const maxBytes = limits?.maxBytes ?? DEFAULT_FLOWCHART_LIMITS.maxBytes;
  const maxLines = limits?.maxLines ?? DEFAULT_FLOWCHART_LIMITS.maxLines;
  const maxNodes = limits?.maxNodes ?? DEFAULT_FLOWCHART_LIMITS.maxNodes;
  const maxEdges = limits?.maxEdges ?? DEFAULT_FLOWCHART_LIMITS.maxEdges;
  const maxSubgraphs = limits?.maxSubgraphs ?? DEFAULT_FLOWCHART_LIMITS.maxSubgraphs;

  if (src.length > maxBytes || utf8ByteLength(src) > maxBytes) {
    throw new Error(`Flowchart source exceeds the ${maxBytes}-byte limit.`);
  }

  const rawLines = src.split(/\r?\n/);
  if (rawLines.length > maxLines) {
    throw new Error(`Flowchart source exceeds the ${maxLines}-line limit.`);
  }

  let keyword: 'flowchart' | 'graph' | null = null;
  let direction: FlowchartDirection = 'TD';

  const nodeMap = new Map<string, FlowNode>();
  const nodes: FlowNode[] = [];
  const edges: FlowEdge[] = [];
  const subgraphs: FlowSubgraph[] = [];
  const subgraphMap = new Map<string, FlowSubgraph>();
  const subgraphStack: Array<{ sg: FlowSubgraph; lineNo: number }> = [];
  const classDefs = new Map<string, ClassDefStyle>();
  const pendingClasses: Array<{ nodeIds: string[]; className: string }> = [];
  let autoSgSeq = 0;

  function ensureNode(expr: ParsedNodeExpr, lineNo: number, activeSubgraph: FlowSubgraph | null): FlowNode {
    const existing = nodeMap.get(expr.id);
    if (existing) {
      if (expr.shape !== null && expr.label !== null) {
        existing.shape = expr.shape;
        existing.label = expr.label || expr.id;
        existing.declared = true;
      }
      for (const cls of expr.classes) {
        if (!existing.classes.includes(cls)) existing.classes.push(cls);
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

    const node: FlowNode = {
      id: expr.id,
      label: expr.label !== null ? (expr.label || expr.id) : expr.id,
      shape: expr.shape ?? 'rect',
      declared: expr.shape !== null,
      subgraphId: activeSubgraph ? activeSubgraph.id : null,
      classes: [...expr.classes],
      order: nodes.length,
    };
    nodeMap.set(node.id, node);
    nodes.push(node);
    if (activeSubgraph) {
      activeSubgraph.nodeIds.push(node.id);
    }
    return node;
  }

  for (let lineIdx = 0; lineIdx < rawLines.length; lineIdx++) {
    const lineNo = lineIdx + 1;
    const withoutComment = stripLineComment(rawLines[lineIdx]!);
    const statements = splitStatements(withoutComment);

    for (const rawStmt of statements) {
      const stmt = rawStmt.trim();
      if (!stmt) continue;

      const fail = (why: string): never => {
        throw new Error(`Line ${lineNo}: ${why}`);
      };

      // Header
      const headerMatch = stmt.match(/^(flowchart|graph)(?:\s+(\S+))?(?:\s+(.+))?$/);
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
      const sgMatch = stmt.match(/^subgraph(?:\s+(.*))?$/);
      if (sgMatch) {
        if (subgraphs.length >= maxSubgraphs) {
          fail(`Flowchart exceeds the ${maxSubgraphs}-subgraph limit.`);
        }
        const arg = (sgMatch[1] ?? '').trim();
        let sgId = '';
        let sgTitle = '';

        if (!arg) {
          autoSgSeq++;
          sgId = `__sg_${autoSgSeq}`;
          sgTitle = '';
        } else {
          // Form 1: `subgraph id ["Title"]` or `subgraph id [Title]`
          const idBracket = arg.match(/^([A-Za-z_][A-Za-z0-9_-]*)\s*\[(.*)\]$/);
          if (idBracket) {
            sgId = idBracket[1]!;
            let rawTitle = idBracket[2]!.trim();
            if (rawTitle.startsWith('"') && rawTitle.endsWith('"') && rawTitle.length >= 2) {
              rawTitle = rawTitle.slice(1, -1);
            }
            sgTitle = normalizeLabel(rawTitle);
          } else if (arg.startsWith('"') && arg.endsWith('"') && arg.length >= 2) {
            // Form 2: `subgraph "Title"`
            autoSgSeq++;
            sgId = `__sg_${autoSgSeq}`;
            sgTitle = normalizeLabel(arg.slice(1, -1));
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
            sgTitle = normalizeLabel(arg);
          }
        }

        if (subgraphMap.has(sgId)) {
          fail(`Duplicate subgraph id "${sgId}".`);
        }

        const parent = subgraphStack.at(-1)?.sg ?? null;
        const sg: FlowSubgraph = {
          id: sgId,
          title: sgTitle,
          parentId: parent ? parent.id : null,
          direction: null,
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
      const dirMatch = stmt.match(/^direction\s+(\S+)(?:\s+(.+))?$/);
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

      // `classDef <name> <styles>`
      const classDefMatch = stmt.match(/^classDef\s+([A-Za-z_][A-Za-z0-9_-]*)\s+(.+)$/);
      if (classDefMatch) {
        const name = classDefMatch[1]!;
        const props = parseStyleProps(classDefMatch[2]!);
        const tone = resolveClassDefTone(name, props);
        classDefs.set(name, { name, props, tone });
        continue;
      }
      if (/^classDef\b/.test(stmt)) {
        fail('Invalid classDef statement. Expected "classDef name prop:value".');
      }

      // `class <id1,id2> <className>`
      const classMatch = stmt.match(/^class\s+([A-Za-z0-9_-]+(?:\s*,\s*[A-Za-z0-9_-]+)*)\s+([A-Za-z_][A-Za-z0-9_-]*)$/);
      if (classMatch) {
        const ids = classMatch[1]!.split(',').map((s) => s.trim()).filter(Boolean);
        if (!ids.length) fail('Expected at least one node id in class statement.');
        pendingClasses.push({ nodeIds: ids, className: classMatch[2]! });
        continue;
      }
      if (/^class\b/.test(stmt)) {
        fail('Invalid class statement. Expected "class nodeA,nodeB className".');
      }

      // `style <id> <props>` — accepted and ignored (never paints arbitrary colors)
      if (/^style\s+[A-Za-z0-9_-]+(?:\s*,\s*[A-Za-z0-9_-]+)*\s+.+$/.test(stmt)) {
        continue;
      }
      if (/^style\b/.test(stmt)) {
        fail('Invalid style statement. Expected "style nodeId prop:value".');
      }

      // `linkStyle <default|indices> <props>` — accepted and ignored
      if (/^linkStyle\s+(?:default|\d+(?:\s*,\s*\d+)*)\s+.+$/.test(stmt)) {
        continue;
      }
      if (/^linkStyle\b/.test(stmt)) {
        fail('Invalid linkStyle statement. Expected "linkStyle default|0,1 prop:value".');
      }

      // `click <id> ...` — accepted, completely inert (never executes or links)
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

      // Otherwise parse node(s) and edge chain
      const scanner = new LineScanner(stmt, lineNo);
      const activeSubgraph = subgraphStack.at(-1)?.sg ?? null;

      let leftGroup = scanner.readNodeGroup();
      let hasEdge = false;

      while (!scanner.eof()) {
        const op = scanner.tryReadEdgeOp();
        if (!op) {
          const rest = scanner.rest().slice(0, 24);
          scanner.fail(`Unexpected syntax "${rest}" (missing or unsupported edge operator).`);
        }
        hasEdge = true;
        if (scanner.eof()) {
          scanner.fail('Expected a target node after edge operator.');
        }
        const rightGroup = scanner.readNodeGroup();

        for (const left of leftGroup) {
          const leftIsSg = left.shape === null && subgraphMap.has(left.id) && !nodeMap.has(left.id);
          if (!leftIsSg) ensureNode(left, lineNo, activeSubgraph);
          for (const right of rightGroup) {
            const rightIsSg = right.shape === null && subgraphMap.has(right.id) && !nodeMap.has(right.id);
            if (!rightIsSg) ensureNode(right, lineNo, activeSubgraph);
            if (edges.length >= maxEdges) {
              fail(`Flowchart exceeds the ${maxEdges}-edge limit.`);
            }
            edges.push({
              index: edges.length,
              from: left.id,
              to: right.id,
              lineStyle: op.lineStyle,
              startHead: op.startHead,
              endHead: op.endHead,
              label: op.label,
              minLen: op.minLen,
              fromIsSubgraph: leftIsSg,
              toIsSubgraph: rightIsSg,
            });
          }
        }

        leftGroup = rightGroup;
      }

      if (!hasEdge) {
        for (const expr of leftGroup) {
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

  // Apply `class nodeA,nodeB className` statements.
  for (const item of pendingClasses) {
    for (const id of item.nodeIds) {
      const node = finalNodeMap.get(id);
      if (node && !node.classes.includes(item.className)) {
        node.classes.push(item.className);
      }
    }
  }

  if (finalNodes.length === 0 && subgraphs.length === 0) {
    throw new Error('Flowchart contains no nodes or subgraphs.');
  }

  return {
    keyword,
    direction,
    nodes: finalNodes,
    edges,
    subgraphs,
    classDefs,
  };
}
