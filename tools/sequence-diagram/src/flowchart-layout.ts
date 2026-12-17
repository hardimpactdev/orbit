import { DEFAULT_FLOWCHART_LIMITS } from './flowchart-parser.ts';
import { createLayoutBudget, createOrthogonalRouter, segmentIntersectsRect, spend } from './flowchart-routing.ts';
import type { LayoutBudget, RoutingObstacle } from './flowchart-routing.ts';
import type { DecisionNodeStyle, FlowchartDirection, FlowchartRenderOptions, FlowEdge, FlowNode, FlowSubgraph, FormattedLine, LaidOutFlowchart, LayoutEdge, LayoutNode, LayoutSubgraph, NodeColorMode, OrbitTone, ParsedFlowchart, Point, RectBox, TextSpan } from './flowchart-types.ts';

const CANVAS_PAD = 28;
const SG_PAD_X = 24;
const SG_PAD_BOTTOM = 22;
const SG_HEADER_H = 34;
const LAYER_GAP_BASE_V = 54;
const LAYER_GAP_BASE_H = 66;
const NODE_GAP_V = 38;
const NODE_GAP_H = 32;
const DUMMY_GAP = 22;
const NODE_LINE_H = 17.5;
const LABEL_LINE_H = 14.5;
const TITLE_LINE_H = 21;

export function measureTextWidth(text: string, fontSize: number, bold = false, budget?: LayoutBudget): number {
  spend(budget, text.length * 4);
  let units = 0;
  for (let i = 0; i < text.length; i++) {
    const code = text.codePointAt(i)!;
    if (code > 0xffff) i++;
    if (code >= 0x1100 && (code <= 0x115f || code >= 0x2e80)) {
      units += 1.04;
      continue;
    }
    const ch = text[i]!;
    if (ch === ' ') units += 0.30;
    else if ('ilI1|!.,:;\'`'.includes(ch)) units += 0.32;
    else if ('fjrt()[]{}/\\-'.includes(ch)) units += 0.39;
    else if ('mwMW@%'.includes(ch)) units += 0.88;
    else if (ch >= 'A' && ch <= 'Z') units += 0.69;
    else units += 0.56;
  }
  const weightFactor = bold ? 1.05 : 1.0;
  return units * fontSize * weightFactor * 1.05;
}

export function parseMarkdownSpans(text: string, baseBold = false, budget?: LayoutBudget): TextSpan[] {
  const len = text.length;
  spend(budget, len * 2);
  const hasStar = text.indexOf('*') !== -1;
  const hasUnder = text.indexOf('_') !== -1;
  if (!hasStar && !hasUnder) {
    return [{ text, bold: baseBold, italic: false }];
  }

  const isWordCharAt = (idx: number): boolean => {
    if (idx < 0 || idx >= len) return false;
    const c = text.charCodeAt(idx);
    return (c >= 48 && c <= 57) || (c >= 65 && c <= 90) || (c >= 97 && c <= 122);
  };

  // Pre-index candidate closing markers once so unclosed delimiters stay O(n).
  const star1: number[] = [];
  const star2: number[] = [];
  const star3: number[] = [];
  if (hasStar) {
    for (let k = 0; k < len; k++) {
      if (text.charCodeAt(k) === 42) {
        star1.push(k);
        if (k + 1 < len && text.charCodeAt(k + 1) === 42) {
          star2.push(k);
          if (k + 2 < len && text.charCodeAt(k + 2) === 42) {
            star3.push(k);
          }
        }
      }
    }
  }

  const under1Close: number[] = [];
  const under2Close: number[] = [];
  if (hasUnder) {
    for (let k = 0; k < len; k++) {
      if (text.charCodeAt(k) === 95) {
        if (k > 0 && text.charCodeAt(k - 1) !== 32 && !isWordCharAt(k + 1)) {
          under1Close.push(k);
        }
        if (k + 1 < len && text.charCodeAt(k + 1) === 95 && !isWordCharAt(k + 2)) {
          under2Close.push(k);
        }
      }
    }
  }

  const spans: TextSpan[] = [];
  let i = 0;
  let plainStart = 0;
  let star1Ptr = 0;
  let star2Ptr = 0;
  let star3Ptr = 0;
  let under1Ptr = 0;
  let under2Ptr = 0;

  const flushPlain = (endIdx: number): void => {
    if (endIdx > plainStart) {
      spans.push({ text: text.slice(plainStart, endIdx), bold: baseBold, italic: false });
    }
  };

  while (i < len) {
    const ch = text.charCodeAt(i);
    if (ch === 42) {
      // ***bold italic***
      if (i + 2 < len && text.charCodeAt(i + 1) === 42 && text.charCodeAt(i + 2) === 42) {
        while (star3Ptr < star3.length && star3[star3Ptr]! < i + 3) star3Ptr++;
        const end = star3Ptr < star3.length ? star3[star3Ptr]! : -1;
        if (end > i + 3) {
          flushPlain(i);
          spans.push({ text: text.slice(i + 3, end), bold: true, italic: true });
          i = end + 3;
          plainStart = i;
          continue;
        }
      }
      // **bold**
      if (i + 1 < len && text.charCodeAt(i + 1) === 42) {
        while (star2Ptr < star2.length && star2[star2Ptr]! < i + 2) star2Ptr++;
        const end = star2Ptr < star2.length ? star2[star2Ptr]! : -1;
        if (end > i + 2) {
          flushPlain(i);
          spans.push({ text: text.slice(i + 2, end), bold: true, italic: false });
          i = end + 2;
          plainStart = i;
          continue;
        }
      }
      // *italic*
      if (text.charCodeAt(i + 1) !== 42 && text.charCodeAt(i + 1) !== 32) {
        while (star1Ptr < star1.length && star1[star1Ptr]! < i + 1) star1Ptr++;
        const end = star1Ptr < star1.length ? star1[star1Ptr]! : -1;
        if (end > i + 1 && text.charCodeAt(end - 1) !== 32) {
          flushPlain(i);
          spans.push({ text: text.slice(i + 1, end), bold: baseBold, italic: true });
          i = end + 1;
          plainStart = i;
          continue;
        }
      }
    } else if (ch === 95 && !isWordCharAt(i - 1)) {
      // __bold__ (only on non-intraword boundaries)
      if (i + 1 < len && text.charCodeAt(i + 1) === 95) {
        // An immediate empty `____` steps forward by 2, matching the original indexOf scan.
        const minEnd =
          i + 3 < len && text.charCodeAt(i + 2) === 95 && text.charCodeAt(i + 3) === 95 ? i + 4 : i + 3;
        while (under2Ptr < under2Close.length && under2Close[under2Ptr]! < minEnd) under2Ptr++;
        const end = under2Ptr < under2Close.length ? under2Close[under2Ptr]! : -1;
        if (end > i + 2) {
          flushPlain(i);
          spans.push({ text: text.slice(i + 2, end), bold: true, italic: false });
          i = end + 2;
          plainStart = i;
          continue;
        }
      }
      // _italic_ (only on non-intraword boundaries so snake_case stays intact)
      if (text.charCodeAt(i + 1) !== 95 && text.charCodeAt(i + 1) !== 32) {
        while (under1Ptr < under1Close.length && under1Close[under1Ptr]! < i + 2) under1Ptr++;
        const end = under1Ptr < under1Close.length ? under1Close[under1Ptr]! : -1;
        if (end > i + 1) {
          flushPlain(i);
          spans.push({ text: text.slice(i + 1, end), bold: baseBold, italic: true });
          i = end + 1;
          plainStart = i;
          continue;
        }
      }
    }
    i++;
  }
  flushPlain(len);
  return spans.length ? spans : [{ text: '', bold: baseBold, italic: false }];
}

function measureFormattedLineWidth(line: FormattedLine, fontSize: number, budget?: LayoutBudget): number {
  spend(budget, line.length);
  let w = 0;
  for (const sp of line) w += measureTextWidth(sp.text, fontSize, sp.bold, budget);
  return w;
}

function mergeAdjacentSpans(spans: TextSpan[], budget?: LayoutBudget): TextSpan[] {
  spend(budget, spans.length);
  const out: TextSpan[] = [];
  for (const sp of spans) {
    if (!sp.text) continue;
    const prev = out.at(-1);
    if (prev && prev.bold === sp.bold && prev.italic === sp.italic) {
      prev.text += sp.text;
    } else {
      out.push({ ...sp });
    }
  }
  return out;
}

function wrapFormattedParagraph(
  spans: TextSpan[],
  limit: number,
  fontSize: number,
  budget?: LayoutBudget
): FormattedLine[] {
  // Tokenize into words keeping each token's bold/italic style.
  spend(budget, spans.length);
  const tokens: Array<{ text: string; bold: boolean; italic: boolean; spaceBefore: boolean }> = [];
  let pendingSpace = false;
  for (const sp of spans) {
    const parts = sp.text.split(/(\s+)/);
    spend(budget, parts.length);
    for (const part of parts) {
      if (!part) continue;
      if (/^\s+$/.test(part)) {
        pendingSpace = true;
      } else {
        tokens.push({ text: part, bold: sp.bold, italic: sp.italic, spaceBefore: pendingSpace && tokens.length > 0 });
        pendingSpace = false;
      }
    }
  }
  if (!tokens.length) return [[{ text: '', bold: false, italic: false }]];

  const lines: FormattedLine[] = [];
  let cur: TextSpan[] = [];
  let curW = 0;

  spend(budget, tokens.length);
  for (const tok of tokens) {
    const spaceW = tok.spaceBefore && cur.length > 0 ? measureTextWidth(' ', fontSize, tok.bold, budget) : 0;
    const tokW = measureTextWidth(tok.text, fontSize, tok.bold, budget);
    if (cur.length > 0 && curW + spaceW + tokW > limit) {
      lines.push(mergeAdjacentSpans(cur, budget));
      cur = [];
      curW = 0;
    }
    if (tokW <= limit) {
      if (cur.length > 0 && tok.spaceBefore) {
        const prev = cur.at(-1)!;
        const spBold = prev.bold && tok.bold;
        const spItalic = prev.italic && tok.italic;
        cur.push({ text: ' ', bold: spBold, italic: spItalic });
        curW += spaceW;
      }
      cur.push({ text: tok.text, bold: tok.bold, italic: tok.italic });
      curW += tokW;
    } else {
      // Break an extra-long single token across lines so it never overflows.
      let chunk = '';
      for (const ch of tok.text) {
        spend(budget, 1);
        if (chunk && measureTextWidth(chunk + ch, fontSize, tok.bold, budget) > limit) {
          if (cur.length > 0) {
            lines.push(mergeAdjacentSpans(cur, budget));
            cur = [];
            curW = 0;
          }
          lines.push([{ text: chunk, bold: tok.bold, italic: tok.italic }]);
          chunk = ch;
        } else {
          chunk += ch;
        }
      }
      if (chunk) {
        cur.push({ text: chunk, bold: tok.bold, italic: tok.italic });
        curW = measureTextWidth(chunk, fontSize, tok.bold, budget);
      }
    }
  }
  if (cur.length > 0) lines.push(mergeAdjacentSpans(cur, budget));
  return lines.length ? lines : [[{ text: '', bold: false, italic: false }]];
}

function greedyWrapParagraph(words: string[], limit: number, fontSize: number, bold: boolean, budget?: LayoutBudget): string[] {
  spend(budget, words.length);
  const out: string[] = [];
  let current = '';
  for (const word of words) {
    const candidate = current ? `${current} ${word}` : word;
    if (measureTextWidth(candidate, fontSize, bold, budget) <= limit) {
      current = candidate;
    } else {
      if (current) out.push(current);
      if (measureTextWidth(word, fontSize, bold, budget) <= limit) {
        current = word;
      } else {
        let chunk = '';
        for (const ch of word) {
          spend(budget, 1);
          if (chunk && measureTextWidth(chunk + ch, fontSize, bold, budget) > limit) {
            out.push(chunk);
            chunk = ch;
          } else {
            chunk += ch;
          }
        }
        current = chunk;
      }
    }
  }
  if (current) out.push(current);
  return out;
}

export function wrapText(text: string, maxWidth: number, fontSize: number, bold = false, budget?: LayoutBudget): string[] {
  const paragraphs = text.split('\n');
  spend(budget, paragraphs.length);
  const lines: string[] = [];

  for (const para of paragraphs) {
    const trimmed = para.trim();
    if (!trimmed) {
      lines.push('');
      continue;
    }
    const totalW = measureTextWidth(trimmed, fontSize, bold, budget);
    if (totalW <= maxWidth) {
      lines.push(trimmed);
      continue;
    }
    const words = trimmed.split(/\s+/);
    let wrapped = greedyWrapParagraph(words, maxWidth, fontSize, bold, budget);
    if (wrapped.length >= 2) {
      const target = Math.min(maxWidth, Math.max(totalW / wrapped.length + 22, maxWidth * 0.62));
      const balanced = greedyWrapParagraph(words, target, fontSize, bold, budget);
      if (balanced.length === wrapped.length) {
        wrapped = balanced;
      }
    }
    spend(budget, wrapped.length);
    lines.push(...wrapped);
  }

  return lines.length ? lines : [''];
}

function wrapStyledText(
  text: string,
  isMarkdown: boolean,
  maxWidth: number,
  fontSize: number,
  baseBold: boolean,
  autoWrap: boolean,
  budget?: LayoutBudget
): { lines: string[]; formattedLines: FormattedLine[]; textWidth: number } {
  if (!text) {
    return { lines: [], formattedLines: [], textWidth: 0 };
  }
  if (!isMarkdown) {
    const lines = wrapText(text, maxWidth, fontSize, baseBold, budget);
    spend(budget, lines.length * 120);
    const formattedLines: FormattedLine[] = lines.map((l) => [{ text: l, bold: baseBold, italic: false }]);
    const textWidth = Math.max(...lines.map((l) => measureTextWidth(l, fontSize, baseBold, budget)), 0);
    return { lines, formattedLines, textWidth };
  }

  const paragraphs = text.split('\n');
  spend(budget, paragraphs.length);
  const formattedLines: FormattedLine[] = [];
  for (const para of paragraphs) {
    const trimmed = para.trim();
    if (!trimmed) {
      formattedLines.push([{ text: '', bold: baseBold, italic: false }]);
      continue;
    }
    const spans = parseMarkdownSpans(trimmed, baseBold, budget);
    spend(budget, spans.length * 40);
    const totalW = measureFormattedLineWidth(spans, fontSize, budget);
    if (!autoWrap || totalW <= maxWidth) {
      formattedLines.push(spans);
    } else {
      let wrapped = wrapFormattedParagraph(spans, maxWidth, fontSize, budget);
      if (wrapped.length >= 2) {
        const target = Math.min(maxWidth, Math.max(totalW / wrapped.length + 22, maxWidth * 0.62));
        const balanced = wrapFormattedParagraph(spans, target, fontSize, budget);
        if (balanced.length === wrapped.length) wrapped = balanced;
      }
      spend(budget, wrapped.length);
      formattedLines.push(...wrapped);
    }
  }
  spend(budget, formattedLines.length * 120);
  const lines = formattedLines.map((fl) => fl.map((s) => s.text).join(''));
  const textWidth = Math.max(...formattedLines.map((fl) => measureFormattedLineWidth(fl, fontSize, budget)), 0);
  return { lines, formattedLines, textWidth };
}

function resolveNodeTone(
  node: FlowNode,
  parsed: ParsedFlowchart,
  colorMode: NodeColorMode,
  incomingFailEdges: Set<string>,
  budget: LayoutBudget
): OrbitTone {
  if (colorMode === 'neutral') return 'gray';

  if (colorMode === 'classDef') {
    spend(budget, node.classes.length);
    for (const cls of node.classes) {
      const def = parsed.classDefs.get(cls);
      if (def?.tone) return def.tone;
    }
    return 'gray';
  }

  // colorMode === 'role': tone by shape role, with red/green reserved for explicit failure/success outcomes.
  const firstLine = (node.label.split('\n')[0] ?? '').trim().toLowerCase();
  if (node.shape === 'diamond' || node.shape === 'hexagon' || node.shape === 'notch-pent' || node.shape === 'bolt') {
    return 'amber';
  }
  if (
    incomingFailEdges.has(node.id) ||
    /^(operation fails|fails?|failed|failure|error|abort(?:ed)?|reject(?:ed)?|denied|crash|timeout|panic|invalid|dead letter)\b/i.test(
      firstLine
    )
  ) {
    return 'red';
  }
  if (/^(succeed(?:ed)?|success|complete(?:d)?|done|passed)\b/i.test(firstLine)) {
    return 'green';
  }
  if (
    node.shape === 'cylinder' ||
    node.shape === 'h-cyl' ||
    node.shape === 'lin-cyl' ||
    node.shape === 'datastore' ||
    node.shape === 'bucket' ||
    node.shape === 'bow-rect' ||
    node.shape === 'win-pane'
  ) {
    return 'purple';
  }
  if (
    node.shape === 'subroutine' ||
    node.shape === 'div-rect' ||
    node.shape === 'lin-rect' ||
    node.shape === 'st-rect' ||
    node.shape === 'tag-rect' ||
    node.shape === 'browser' ||
    node.shape === 'console'
  ) {
    return 'indigo';
  }
  if (
    node.shape === 'parallelogram' ||
    node.shape === 'parallelogram-alt' ||
    node.shape === 'trapezoid' ||
    node.shape === 'trapezoid-alt' ||
    node.shape === 'asymmetric' ||
    node.shape === 'curv-trap' ||
    node.shape === 'sl-rect' ||
    node.shape === 'doc' ||
    node.shape === 'docs' ||
    node.shape === 'lin-doc' ||
    node.shape === 'tag-doc' ||
    node.shape === 'flag' ||
    node.shape === 'notch-rect' ||
    node.shape === 'folder'
  ) {
    return 'teal';
  }
  if (
    node.shape === 'stadium' ||
    node.shape === 'circle' ||
    node.shape === 'double-circle' ||
    node.shape === 'ellipse' ||
    node.shape === 'sm-circ' ||
    node.shape === 'f-circ' ||
    node.shape === 'fr-circ' ||
    node.shape === 'cross-circ' ||
    node.shape === 'cloud' ||
    node.shape === 'person' ||
    node.shape === 'delay' ||
    node.shape === 'tri' ||
    node.shape === 'flip-tri' ||
    node.shape === 'hourglass' ||
    node.shape === 'bang'
  ) {
    return 'blue';
  }
  return 'gray';
}

function resolveEdgeTone(edge: FlowEdge, parsed: ParsedFlowchart, colorMode: NodeColorMode, budget: LayoutBudget): OrbitTone | null {
  if (colorMode === 'neutral') return null;

  if (colorMode === 'classDef') {
    spend(budget, edge.classes.length);
    for (const cls of edge.classes) {
      const def = parsed.classDefs.get(cls);
      if (def?.tone) return def.tone;
    }
    return null;
  }

  if (edge.endHead === 'cross' || edge.startHead === 'cross') return 'red';
  if (!edge.label) return null;
  const lbl = edge.label.toLowerCase().trim();
  if (/\b(fail|fails|failed|error|err|non-zero|timeout|cannot|invalid|reject|abort)\b/i.test(lbl)) {
    return 'red';
  }
  if (/\b(ok|pass|passed|exit 0|succeed|success|valid)\b/i.test(lbl)) {
    return 'green';
  }
  return null;
}

// Local text placement relative to the node's top-left (0, 0)
interface NodeGeometry {
  width: number;
  height: number;
  lines: string[];
  formattedLines: FormattedLine[];
  textRelBox: RectBox | null;
  decisionKind: 'card' | 'diamond' | null;
}

function makeCenteredTextRel(cx: number, cy: number, textW: number, textH: number): RectBox | null {
  if (textW <= 0 || textH <= 0) return null;
  return { x: cx - textW / 2, y: cy - textH / 2, width: textW, height: textH };
}

function computeNodeGeometry(
  node: FlowNode,
  decisionStyle: DecisionNodeStyle,
  autoWrap: boolean,
  budget: LayoutBudget
): NodeGeometry {
  const isDecision = node.shape === 'diamond';
  const decisionKind = isDecision ? decisionStyle : null;
  const baseBold = isDecision || node.shape === 'stadium';

  let maxTextW = 268;
  if (isDecision && decisionStyle === 'diamond') maxTextW = 165;
  else if (node.shape === 'circle' || node.shape === 'double-circle') maxTextW = 130;
  else if (node.shape === 'tri' || node.shape === 'flip-tri') maxTextW = 128;
  else if (isDecision && decisionStyle === 'card') maxTextW = 225;
  else if (node.shape === 'icon' || node.shape === 'img') maxTextW = 180;

  const styled = wrapStyledText(node.label, node.isMarkdown, maxTextW, 13, baseBold, autoWrap, budget);
  const { lines, formattedLines } = styled;
  const inlineIcon = node.shape === 'icon' && node.media?.icon ? undefined : node.media?.inlineIcon;
  const inlineIconExtra = inlineIcon ? (lines.length > 0 ? 36 : 28) : 0;
  const textW = lines.length > 0 ? Math.max(styled.textWidth + inlineIconExtra, 16) : inlineIconExtra;
  const textH = lines.length > 0 ? Math.max(lines.length * NODE_LINE_H, inlineIcon ? 28 : 0) : inlineIcon ? 28 : 0;

  // 1. Decision shapes
  if (isDecision && decisionStyle === 'diamond') {
    const tw = Math.max(textW, 24);
    const th = Math.max(textH, NODE_LINE_H);
    const w = Math.max(118, Math.ceil(tw + th * 1.12 + 44));
    const h = Math.max(70, Math.ceil(th + tw * 0.34 + 34));
    return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, h / 2, textW, textH), decisionKind };
  }
  if (isDecision && decisionStyle === 'card') {
    const tw = Math.max(textW, 24);
    const th = Math.max(textH, NODE_LINE_H);
    const w = Math.max(146, Math.ceil(tw + 40));
    const h = Math.max(60, Math.ceil(th + 40));
    return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, h / 2 + 8, textW, textH), decisionKind };
  }

  // 2. Media shapes (Orbit icon chip & framed image placeholder)
  // Unmapped icon nodes have no icon and fall through to standard rectangular label-only sizing.
  if (node.shape === 'icon' && node.media?.icon) {
    const chipSize = 28;
    const padX = 16;
    const padY = 10;
    const gap = lines.length > 0 ? 6 : 0;
    const w = lines.length > 0 ? Math.max(84, Math.ceil(textW + padX * 2)) : 48;
    const h = lines.length > 0 ? Math.ceil(padY * 2 + chipSize + gap + textH) : 48;
    const pos = node.media.pos ?? 'b';
    const textCy = pos === 't' ? padY + textH / 2 : padY + chipSize + gap + textH / 2;
    return {
      width: w,
      height: h,
      lines,
      formattedLines,
      textRelBox: lines.length > 0 ? makeCenteredTextRel(w / 2, textCy, textW, textH) : null,
      decisionKind,
    };
  }

  if (node.shape === 'img') {
    const imgW = node.media?.width ?? 80;
    const imgH = node.media?.height ?? 60;
    const padX = 12;
    const padY = 10;
    const gap = lines.length > 0 ? 8 : 0;
    const w = Math.max(imgW + padX * 2, Math.ceil(textW + padX * 2), 84);
    const h = Math.ceil(padY * 2 + imgH + gap + textH);
    const pos = node.media?.pos ?? 'b';
    const textCy = pos === 't' ? padY + textH / 2 : padY + imgH + gap + textH / 2;
    return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, textCy, textW, textH), decisionKind };
  }

  // 3. Symbolic marker shapes (symbol on top + optional label neatly below inside bounding box)
  if (
    node.shape === 'sm-circ' ||
    node.shape === 'f-circ' ||
    node.shape === 'fr-circ' ||
    node.shape === 'cross-circ' ||
    node.shape === 'fork' ||
    node.shape === 'bolt' ||
    node.shape === 'hourglass'
  ) {
    const symW = node.shape === 'fork' ? Math.max(88, Math.ceil(textW + 24)) : node.shape === 'hourglass' ? 42 : node.shape === 'bolt' ? 32 : 30;
    const symH = node.shape === 'fork' ? 12 : node.shape === 'hourglass' ? 34 : node.shape === 'bolt' ? 34 : 30;
    if (lines.length === 0) {
      return { width: symW + 8, height: symH + 8, lines, formattedLines, textRelBox: null, decisionKind };
    }
    const padX = 12;
    const padY = 8;
    const gap = 6;
    const w = Math.max(symW + padX * 2, Math.ceil(textW + padX * 2), 72);
    const h = Math.ceil(padY * 2 + symH + gap + textH);
    const textCy = padY + symH + gap + textH / 2;
    return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, textCy, textW, textH), decisionKind };
  }

  const tw = Math.max(textW, 24);
  const th = Math.max(textH, NODE_LINE_H);

  switch (node.shape) {
    case 'stadium': {
      const w = Math.max(100, Math.ceil(tw + 46));
      const h = Math.max(40, Math.ceil(th + 22));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, h / 2, textW, textH), decisionKind };
    }
    case 'ellipse': {
      const w = Math.max(106, Math.ceil(tw * 1.44 + 30));
      const h = Math.max(46, Math.ceil(th * 1.44 + 20));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, h / 2, textW, textH), decisionKind };
    }
    case 'subroutine': {
      const w = Math.max(112, Math.ceil(tw + 52));
      const h = Math.max(42, Math.ceil(th + 22));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, h / 2, textW, textH), decisionKind };
    }
    case 'cylinder': {
      const w = Math.max(104, Math.ceil(tw + 40));
      const h = Math.max(56, Math.ceil(th + 36));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, h / 2 + 4, textW, textH), decisionKind };
    }
    case 'lin-cyl': {
      const w = Math.max(108, Math.ceil(tw + 40));
      const h = Math.max(64, Math.ceil(th + 42));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, h / 2 + 7, textW, textH), decisionKind };
    }
    case 'h-cyl': {
      const w = Math.max(122, Math.ceil(tw + 56));
      const h = Math.max(44, Math.ceil(th + 24));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2 - 4, h / 2, textW, textH), decisionKind };
    }
    case 'bucket': {
      const w = Math.max(116, Math.ceil(tw + 54));
      const h = Math.max(58, Math.ceil(th + 38));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, h / 2 + 5, textW, textH), decisionKind };
    }
    case 'circle': {
      const r = Math.max(28, Math.ceil(Math.hypot(tw / 2, th / 2) + 14));
      return { width: r * 2, height: r * 2, lines, formattedLines, textRelBox: makeCenteredTextRel(r, r, textW, textH), decisionKind };
    }
    case 'double-circle': {
      const r = Math.max(33, Math.ceil(Math.hypot(tw / 2, th / 2) + 19));
      return { width: r * 2, height: r * 2, lines, formattedLines, textRelBox: makeCenteredTextRel(r, r, textW, textH), decisionKind };
    }
    case 'hexagon': {
      const w = Math.max(116, Math.ceil(tw + 54));
      const h = Math.max(44, Math.ceil(th + 24));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, h / 2, textW, textH), decisionKind };
    }
    case 'tri': {
      const w = Math.max(112, Math.ceil(tw * 2.25 + 36));
      const h = Math.max(68, Math.ceil(th * 2.5 + 36));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, h * 0.68, textW, textH), decisionKind };
    }
    case 'flip-tri': {
      const w = Math.max(112, Math.ceil(tw * 2.25 + 36));
      const h = Math.max(68, Math.ceil(th * 2.5 + 36));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, h * 0.32, textW, textH), decisionKind };
    }
    case 'browser':
    case 'console': {
      const w = Math.max(126, Math.ceil(tw + 38));
      const h = Math.max(58, Math.ceil(th + 40));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, h / 2 + 10, textW, textH), decisionKind };
    }
    case 'folder': {
      const w = Math.max(118, Math.ceil(tw + 36));
      const h = Math.max(54, Math.ceil(th + 34));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, h / 2 + 6, textW, textH), decisionKind };
    }
    case 'div-rect': {
      const w = Math.max(108, Math.ceil(tw + 36));
      const h = Math.max(52, Math.ceil(th + 34));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, h / 2 + 7, textW, textH), decisionKind };
    }
    case 'win-pane': {
      const w = Math.max(118, Math.ceil(tw + 48));
      const h = Math.max(52, Math.ceil(th + 34));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2 + 6, h / 2 + 7, textW, textH), decisionKind };
    }
    case 'lin-rect':
    case 'datastore': {
      const w = Math.max(112, Math.ceil(tw + 46));
      const h = Math.max(42, Math.ceil(th + 22));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2 + 5, h / 2, textW, textH), decisionKind };
    }
    case 'st-rect': {
      const w = Math.max(112, Math.ceil(tw + 44));
      const h = Math.max(48, Math.ceil(th + 32));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel((w - 10) / 2, (h - 10) / 2, textW, textH), decisionKind };
    }
    case 'doc':
    case 'tag-doc': {
      const w = Math.max(110, Math.ceil(tw + 38));
      const h = Math.max(50, Math.ceil(th + 32));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, h / 2 - 4, textW, textH), decisionKind };
    }
    case 'lin-doc': {
      const w = Math.max(118, Math.ceil(tw + 48));
      const h = Math.max(50, Math.ceil(th + 32));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2 + 5, h / 2 - 4, textW, textH), decisionKind };
    }
    case 'docs': {
      const w = Math.max(120, Math.ceil(tw + 48));
      const h = Math.max(58, Math.ceil(th + 40));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel((w - 10) / 2, (h - 10) / 2 - 3, textW, textH), decisionKind };
    }
    case 'flag': {
      const w = Math.max(116, Math.ceil(tw + 40));
      const h = Math.max(54, Math.ceil(th + 34));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, h / 2, textW, textH), decisionKind };
    }
    case 'delay': {
      const h = Math.max(42, Math.ceil(th + 22));
      const w = Math.max(114, Math.ceil(tw + h * 0.55 + 28));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2 - 5, h / 2, textW, textH), decisionKind };
    }
    case 'curv-trap':
    case 'bow-rect': {
      const w = Math.max(122, Math.ceil(tw + 56));
      const h = Math.max(44, Math.ceil(th + 24));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, h / 2, textW, textH), decisionKind };
    }
    case 'cloud': {
      const w = Math.max(132, Math.ceil(tw + 62));
      const h = Math.max(64, Math.ceil(th + 42));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, h / 2 + 4, textW, textH), decisionKind };
    }
    case 'bang': {
      const w = Math.max(134, Math.ceil(tw + 68));
      const h = Math.max(66, Math.ceil(th + 44));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, h / 2, textW, textH), decisionKind };
    }
    case 'person': {
      const w = Math.max(114, Math.ceil(tw + 40));
      const h = Math.max(68, Math.ceil(th + 48));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, 28 + (h - 28) / 2, textW, textH), decisionKind };
    }
    case 'sl-rect': {
      const w = Math.max(114, Math.ceil(tw + 38));
      const h = Math.max(48, Math.ceil(th + 32));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, h / 2 + 5, textW, textH), decisionKind };
    }
    case 'notch-rect':
    case 'notch-pent':
    case 'tag-rect': {
      const w = Math.max(114, Math.ceil(tw + 44));
      const h = Math.max(44, Math.ceil(th + 24));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, h / 2, textW, textH), decisionKind };
    }
    case 'brace':
    case 'brace-r':
    case 'braces': {
      const w = Math.max(100, Math.ceil(tw + 38));
      const h = Math.max(40, Math.ceil(th + 20));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, h / 2, textW, textH), decisionKind };
    }
    case 'text': {
      const w = Math.max(64, Math.ceil(tw + 20));
      const h = Math.max(30, Math.ceil(th + 14));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, h / 2, textW, textH), decisionKind };
    }
    case 'parallelogram':
    case 'parallelogram-alt':
    case 'trapezoid':
    case 'trapezoid-alt':
    case 'asymmetric': {
      const w = Math.max(114, Math.ceil(tw + 52));
      const h = Math.max(42, Math.ceil(th + 24));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, h / 2, textW, textH), decisionKind };
    }
    case 'rounded':
    case 'rect':
    default: {
      const w = Math.max(92, Math.ceil(tw + 34));
      const h = Math.max(40, Math.ceil(th + 22));
      return { width: w, height: h, lines, formattedLines, textRelBox: makeCenteredTextRel(w / 2, h / 2, textW, textH), decisionKind };
    }
  }
}

function measureEdgeLabel(
  label: string | null,
  isMarkdown: boolean,
  step: number | null,
  autoWrap: boolean,
  budget: LayoutBudget
): { width: number; height: number; lines: string[]; formattedLines: FormattedLine[]; step: number | null } | null {
  if (!label && step === null) return null;
  if (!label && step !== null) {
    return { width: 22, height: 22, lines: [], formattedLines: [], step };
  }
  const styled = wrapStyledText(label!, isMarkdown, 172, 11, true, autoWrap, budget);
  const textW = Math.max(styled.textWidth, 16);
  const stepPad = step !== null ? 16 : 0;
  return {
    width: Math.ceil(textW + 18 + stepPad),
    height: styled.lines.length <= 1 ? 20 : Math.ceil(styled.lines.length * LABEL_LINE_H + 8),
    lines: styled.lines,
    formattedLines: styled.formattedLines,
    step,
  };
}

interface DagItem {
  id: string;
  width: number;
  height: number;
  order: number;
  isDummy: boolean;
  edgeId?: number | undefined;
}

interface DagEdge {
  id: number;
  from: string;
  to: string;
  minLen: number;
  labelWidth: number;
  labelHeight: number;
}

interface DagLayoutResult {
  positions: Map<string, { x: number; y: number; rank: number }>;
  waypoints: Map<number, Point[]>;
  backEdgeIds: Set<number>;
  width: number;
  height: number;
}

interface LayoutRankState {
  readonly maxRanks: number;
  readonly maxDummyNodes: number;
  ranksUsed: number;
  dummiesUsed: number;
  remainingItems: number;
}

function layoutDag(
  items: DagItem[],
  edges: DagEdge[],
  direction: FlowchartDirection,
  rankState: LayoutRankState,
  budget: LayoutBudget
): DagLayoutResult {
  const isHoriz = direction === 'LR' || direction === 'RL';
  const isRev = direction === 'BT' || direction === 'RL';

  if (items.length === 0) {
    return {
      positions: new Map(),
      waypoints: new Map(),
      backEdgeIds: new Set(),
      width: 0,
      height: 0,
    };
  }

  const itemMap = new Map<string, DagItem>(items.map((it) => [it.id, it]));
  const primaryDim = (it: DagItem): number => (isHoriz ? it.width : it.height);
  const crossDim = (it: DagItem): number => (isHoriz ? it.height : it.width);

  spend(budget, items.length + edges.length);
  const outAdj = new Map<string, DagEdge[]>();
  const inCount = new Map<string, number>();
  for (const it of items) {
    outAdj.set(it.id, []);
    inCount.set(it.id, 0);
  }
  for (const e of edges) {
    if (e.from === e.to) continue;
    if (!itemMap.has(e.from) || !itemMap.has(e.to)) continue;
    outAdj.get(e.from)!.push(e);
    inCount.set(e.to, (inCount.get(e.to) ?? 0) + 1);
  }

  const visited = new Set<string>();
  const onStack = new Set<string>();
  const backEdgeIds = new Set<number>();

  const sortedStarts = [...items].sort((a, b) => {
    const ia = inCount.get(a.id) ?? 0;
    const ib = inCount.get(b.id) ?? 0;
    if ((ia === 0) !== (ib === 0)) return ia === 0 ? -1 : 1;
    return a.order - b.order;
  });

  function dfs(u: string): void {
    spend(budget, 1);
    visited.add(u);
    onStack.add(u);
    const outs = outAdj.get(u) ?? [];
    spend(budget, outs.length);
    for (const e of outs) {
      if (onStack.has(e.to)) {
        backEdgeIds.add(e.id);
      } else if (!visited.has(e.to)) {
        dfs(e.to);
      }
    }
    onStack.delete(u);
  }

  for (const it of sortedStarts) {
    if (!visited.has(it.id)) dfs(it.id);
  }

  const forwardEdges = edges.filter(
    (e) => e.from !== e.to && itemMap.has(e.from) && itemMap.has(e.to) && !backEdgeIds.has(e.id)
  );

  const dagOut = new Map<string, DagEdge[]>();
  const dagIn = new Map<string, DagEdge[]>();
  const indeg = new Map<string, number>();
  for (const it of items) {
    dagOut.set(it.id, []);
    dagIn.set(it.id, []);
    indeg.set(it.id, 0);
  }
  for (const e of forwardEdges) {
    dagOut.get(e.from)!.push(e);
    dagIn.get(e.to)!.push(e);
    indeg.set(e.to, (indeg.get(e.to) ?? 0) + 1);
  }

  const queue: string[] = items
    .filter((it) => (indeg.get(it.id) ?? 0) === 0)
    .sort((a, b) => a.order - b.order)
    .map((it) => it.id);

  const topo: string[] = [];
  spend(budget, items.length + forwardEdges.length);
  while (queue.length > 0) {
    spend(budget, 1);
    const u = queue.shift()!;
    topo.push(u);
    for (const e of dagOut.get(u) ?? []) {
      const d = (indeg.get(e.to) ?? 1) - 1;
      indeg.set(e.to, d);
      if (d === 0) queue.push(e.to);
    }
  }

  const computeRanks = (
    edgeLen: (e: DagEdge) => number
  ): { rank: Map<string, number>; maxR: number; dummyCount: number } => {
    spend(budget, items.length + forwardEdges.length);
    const rMap = new Map<string, number>();
    for (const it of items) rMap.set(it.id, 0);
    for (const u of topo) {
      const ru = rMap.get(u) ?? 0;
      for (const e of dagOut.get(u) ?? []) {
        const nextR = ru + edgeLen(e);
        if (nextR > (rMap.get(e.to) ?? 0)) {
          rMap.set(e.to, nextR);
        }
      }
    }
    for (let i = topo.length - 1; i >= 0; i--) {
      const u = topo[i]!;
      const outs = dagOut.get(u);
      if ((dagIn.get(u)?.length ?? 0) === 0 && (outs?.length ?? 0) > 0) {
        spend(budget, outs!.length);
        let best = Infinity;
        for (const e of outs!) {
          best = Math.min(best, (rMap.get(e.to) ?? 0) - edgeLen(e));
        }
        if (Number.isFinite(best) && best > (rMap.get(u) ?? 0)) {
          rMap.set(u, best);
        }
      }
    }
    let minR = Infinity;
    let maxRVal = 0;
    for (const r of rMap.values()) {
      if (r < minR) minR = r;
      if (r > maxRVal) maxRVal = r;
    }
    if (!Number.isFinite(minR)) minR = 0;
    if (minR > 0) {
      for (const [id, r] of rMap) rMap.set(id, r - minR);
      maxRVal -= minR;
    }
    let dummyCount = 0;
    for (const e of forwardEdges) {
      const span = (rMap.get(e.to) ?? 0) - (rMap.get(e.from) ?? 0);
      if (span > 1) dummyCount += span - 1;
    }
    return { rank: rMap, maxR: maxRVal, dummyCount };
  };

  const reservedForLater = Math.max(0, rankState.remainingItems - items.length);
  rankState.remainingItems -= items.length;
  const rankAvail = rankState.maxRanks - rankState.ranksUsed;
  const dummyAvail = rankState.maxDummyNodes - rankState.dummiesUsed;
  const fits = (cand: { maxR: number; dummyCount: number }): boolean =>
    cand.maxR + 1 <= rankAvail && cand.dummyCount <= dummyAvail;

  let chosen = computeRanks((e) => Math.max(1, e.minLen));
  if (!fits(chosen) || (reservedForLater > 0 && chosen.maxR + 1 > rankAvail - reservedForLater && forwardEdges.some((e) => e.minLen > 1))) {
    const hasExtra = forwardEdges.some((e) => e.minLen > 1);
    const unit = hasExtra ? computeRanks(() => 1) : chosen;
    if (unit.maxR + 1 > rankAvail) {
      throw new Error(`This flowchart is too complex to draw (exceeds the ${rankState.maxRanks}-rank limit).`);
    }
    if (unit.dummyCount > dummyAvail) {
      throw new Error(`This flowchart is too complex to draw (exceeds the ${rankState.maxDummyNodes}-dummy-node limit).`);
    }
    let extraBudget = Math.max(0, rankAvail - reservedForLater - (unit.maxR + 1));
    if (hasExtra && extraBudget > 0) {
      const effLen = new Map<number, number>();
      for (const e of forwardEdges) {
        const want = Math.max(1, e.minLen) - 1;
        if (want > 0 && extraBudget > 0) {
          const take = Math.min(want, extraBudget);
          effLen.set(e.id, 1 + take);
          extraBudget -= take;
        }
      }
      const capped = computeRanks((e) => effLen.get(e.id) ?? 1);
      chosen = fits(capped) ? capped : unit;
    } else {
      chosen = unit;
    }
  }

  const { rank, maxR, dummyCount } = chosen;
  rankState.ranksUsed += maxR + 1;
  rankState.dummiesUsed += dummyCount;
  spend(budget, forwardEdges.length + dummyCount * 8 + maxR + 1);

  const allItems = new Map<string, DagItem>(itemMap);
  const segEdges: Array<{ from: string; to: string; origEdgeId: number }> = [];
  const edgeDummyIds = new Map<number, string[]>();
  const rankMap = new Map<string, number>(rank);

  for (const e of forwardEdges) {
    const rFrom = rank.get(e.from) ?? 0;
    const rTo = rank.get(e.to) ?? 0;
    const span = rTo - rFrom;
    if (span <= 1) {
      segEdges.push({ from: e.from, to: e.to, origEdgeId: e.id });
    } else {
      const dummies: string[] = [];
      let prev = e.from;
      for (let r = rFrom + 1; r < rTo; r++) {
        const dId = `__d_${e.id}_${r}`;
        const reserveW = !isHoriz && e.labelWidth > 0 && r === rFrom + 1 ? Math.min(84, e.labelWidth * 0.6) : 14;
        const reserveH = isHoriz && e.labelHeight > 0 && r === rFrom + 1 ? Math.max(22, e.labelHeight) : 14;
        allItems.set(dId, {
          id: dId,
          width: isHoriz ? 10 : reserveW,
          height: isHoriz ? reserveH : 10,
          order: 100000 + e.id * 100 + r,
          isDummy: true,
          edgeId: e.id,
        });
        rankMap.set(dId, r);
        dummies.push(dId);
        segEdges.push({ from: prev, to: dId, origEdgeId: e.id });
        prev = dId;
      }
      segEdges.push({ from: prev, to: e.to, origEdgeId: e.id });
      edgeDummyIds.set(e.id, dummies);
    }
  }

  const layers: string[][] = Array.from({ length: maxR + 1 }, () => []);
  for (const [id, r] of rankMap) {
    layers[r]!.push(id);
  }
  for (const layer of layers) {
    layer.sort((a, b) => (allItems.get(a)!.order ?? 0) - (allItems.get(b)!.order ?? 0));
  }

  const upperNeighbors = new Map<string, string[]>();
  const lowerNeighbors = new Map<string, string[]>();
  for (const id of allItems.keys()) {
    upperNeighbors.set(id, []);
    lowerNeighbors.set(id, []);
  }
  for (const se of segEdges) {
    lowerNeighbors.get(se.from)!.push(se.to);
    upperNeighbors.get(se.to)!.push(se.from);
  }

  const idToIdx = new Map<string, number>();
  const idxToId: string[] = [];
  const itemOrder = new Int32Array(allItems.size);
  const itemCrossDim = new Float64Array(allItems.size);
  const itemIsDummy = new Uint8Array(allItems.size);
  for (const [id, it] of allItems) {
    const idx = idxToId.length;
    idToIdx.set(id, idx);
    idxToId.push(id);
    itemOrder[idx] = it.order ?? 0;
    itemCrossDim[idx] = crossDim(it);
    itemIsDummy[idx] = it.isDummy ? 1 : 0;
  }
  const itemCount = idxToId.length;
  spend(budget, itemCount + segEdges.length);
  const upperAdj: number[][] = Array.from({ length: itemCount }, () => []);
  const lowerAdj: number[][] = Array.from({ length: itemCount }, () => []);
  for (const [id, ns] of upperNeighbors) {
    const ui = idToIdx.get(id)!;
    const dst = upperAdj[ui]!;
    for (const n of ns) dst.push(idToIdx.get(n)!);
  }
  for (const [id, ns] of lowerNeighbors) {
    const ui = idToIdx.get(id)!;
    const dst = lowerAdj[ui]!;
    for (const n of ns) dst.push(idToIdx.get(n)!);
  }

  const idxLayers: number[][] = layers.map((layer) => layer.map((id) => idToIdx.get(id)!));
  const nodePos = new Int32Array(itemCount);
  const scores = new Float64Array(itemCount);
  const EMPTY_NUMS: number[] = [];

  function syncLayerPos(layer: number[]): void {
    spend(budget, layer.length);
    for (let i = 0; i < layer.length; i++) nodePos[layer[i]!] = i;
  }
  for (const layer of idxLayers) syncLayerPos(layer);

  let maxLayerLen = 0;
  for (const layer of idxLayers) {
    if (layer.length > maxLayerLen) maxLayerLen = layer.length;
  }
  const bit = new Int32Array(maxLayerLen + 1);

  function countLayerCrossings(topLayer: number[], botLayer: number[]): number {
    const m = botLayer.length;
    if (m <= 1 || topLayer.length <= 1) return 0;
    spend(budget, m + topLayer.length);
    bit.fill(0, 0, m + 1);
    let inserted = 0;
    let crossings = 0;
    const bitSteps = 32 - Math.clz32(m + 1);
    for (let i = 0; i < topLayer.length; i++) {
      const adj = lowerAdj[topLayer[i]!]!;
      const len = adj.length;
      if (len === 0) continue;
      spend(budget, len * bitSteps * 2);
      for (let k = 0; k < len; k++) {
        let idx = nodePos[adj[k]!]! + 1;
        let le = 0;
        while (idx > 0) {
          le += bit[idx]!;
          idx &= idx - 1;
        }
        crossings += inserted - le;
      }
      for (let k = 0; k < len; k++) {
        let idx = nodePos[adj[k]!]! + 1;
        while (idx <= m) {
          bit[idx] = bit[idx]! + 1;
          idx += idx & -idx;
        }
      }
      inserted += len;
    }
    return crossings;
  }

  function totalCrossings(ls: number[][]): number {
    spend(budget, ls.length);
    let total = 0;
    for (let r = 0; r < ls.length - 1; r++) {
      total += countLayerCrossings(ls[r]!, ls[r + 1]!);
    }
    return total;
  }

  function fillSortedPositions(layer: number[], adjList: number[][], singles: Int32Array, multis: number[][]): void {
    spend(budget, layer.length);
    for (let i = 0; i < layer.length; i++) {
      const adj = adjList[layer[i]!]!;
      const len = adj.length;
      if (len === 0) {
        singles[i] = -1;
      } else if (len === 1) {
        singles[i] = nodePos[adj[0]!]!;
      } else {
        singles[i] = -2;
        if (len === 2) {
          spend(budget, 2);
          const a = nodePos[adj[0]!]!;
          const b = nodePos[adj[1]!]!;
          multis[i] = a <= b ? [a, b] : [b, a];
        } else {
          spend(budget, len * (32 - Math.clz32(len)));
          const out = new Array<number>(len);
          for (let k = 0; k < len; k++) out[k] = nodePos[adj[k]!]!;
          out.sort((a, b) => a - b);
          multis[i] = out;
        }
      }
    }
  }

  function pairCrossingDelta(sa: number, sb: number, a: number[], b: number[]): number {
    if (sa === -1 || sb === -1) return 0;
    if (sa >= 0 && sb >= 0) return sa > sb ? 1 : sa < sb ? -1 : 0;
    if (sa >= 0) {
      spend(budget, b.length);
      let gt = 0;
      let lt = 0;
      for (let i = 0; i < b.length; i++) {
        const y = b[i]!;
        if (sa > y) gt++;
        else if (sa < y) lt++;
      }
      return gt - lt;
    }
    if (sb >= 0) {
      spend(budget, a.length);
      let gt = 0;
      let lt = 0;
      for (let i = 0; i < a.length; i++) {
        const x = a[i]!;
        if (x > sb) gt++;
        else if (x < sb) lt++;
      }
      return gt - lt;
    }
    const lb = b.length;
    spend(budget, a.length + lb);
    let gt = 0;
    let lt = 0;
    let j = 0;
    let k = 0;
    for (let i = 0; i < a.length; i++) {
      const x = a[i]!;
      while (j < lb && b[j]! < x) j++;
      while (k < lb && b[k]! <= x) k++;
      gt += j;
      lt += lb - k;
    }
    return gt - lt;
  }

  const upSingles = new Int32Array(maxLayerLen);
  const downSingles = new Int32Array(maxLayerLen);
  const upMultis: number[][] = new Array<number[]>(maxLayerLen).fill(EMPTY_NUMS);
  const downMultis: number[][] = new Array<number[]>(maxLayerLen).fill(EMPTY_NUMS);

  const MAX_SWAP_SWEEPS = 4;
  let bestLayers = idxLayers.map((l) => [...l]);
  let bestCross = totalCrossings(bestLayers);

  const compareByScore = (a: number, b: number): number => {
    const diff = scores[a]! - scores[b]!;
    if (Math.abs(diff) > 1e-6) return diff;
    return itemOrder[a]! - itemOrder[b]!;
  };

  for (let iter = 0; iter < 12 && bestCross > 0; iter++) {
    for (let r = 1; r < idxLayers.length; r++) {
      const layer = idxLayers[r]!;
      spend(budget, layer.length + 1);
      for (let idx = 0; idx < layer.length; idx++) {
        const id = layer[idx]!;
        const ns = upperAdj[id]!;
        if (ns.length === 0) {
          scores[id] = idx;
        } else {
          spend(budget, ns.length);
          let sum = 0;
          for (let k = 0; k < ns.length; k++) sum += nodePos[ns[k]!]!;
          scores[id] = sum / ns.length;
        }
      }
      if (layer.length > 1) spend(budget, layer.length * (32 - Math.clz32(layer.length)));
      layer.sort(compareByScore);
      syncLayerPos(layer);
    }

    for (let r = idxLayers.length - 2; r >= 0; r--) {
      const layer = idxLayers[r]!;
      spend(budget, layer.length + 1);
      for (let idx = 0; idx < layer.length; idx++) {
        const id = layer[idx]!;
        const ns = lowerAdj[id]!;
        if (ns.length === 0) {
          scores[id] = idx;
        } else {
          spend(budget, ns.length);
          let sum = 0;
          for (let k = 0; k < ns.length; k++) sum += nodePos[ns[k]!]!;
          scores[id] = sum / ns.length;
        }
      }
      if (layer.length > 1) spend(budget, layer.length * (32 - Math.clz32(layer.length)));
      layer.sort(compareByScore);
      syncLayerPos(layer);
    }

    let c = totalCrossings(idxLayers);
    for (let sweep = 0; sweep < MAX_SWAP_SWEEPS && c > 0; sweep++) {
      let improved = false;
      for (let r = 0; r < idxLayers.length; r++) {
        const layer = idxLayers[r]!;
        if (layer.length <= 1) continue;
        const hasUp = r > 0;
        const hasDown = r < idxLayers.length - 1;
        if (hasUp) fillSortedPositions(layer, upperAdj, upSingles, upMultis);
        if (hasDown) fillSortedPositions(layer, lowerAdj, downSingles, downMultis);
        spend(budget, layer.length);
        for (let i = 0; i < layer.length - 1; i++) {
          let delta = 0;
          if (hasUp) delta += pairCrossingDelta(upSingles[i]!, upSingles[i + 1]!, upMultis[i]!, upMultis[i + 1]!);
          if (hasDown) delta += pairCrossingDelta(downSingles[i]!, downSingles[i + 1]!, downMultis[i]!, downMultis[i + 1]!);
          if (delta > 0) {
            const u = layer[i]!;
            const v = layer[i + 1]!;
            layer[i] = v;
            layer[i + 1] = u;
            nodePos[v] = i;
            nodePos[u] = i + 1;
            if (hasUp) {
              const ts = upSingles[i]!;
              upSingles[i] = upSingles[i + 1]!;
              upSingles[i + 1] = ts;
              const tm = upMultis[i]!;
              upMultis[i] = upMultis[i + 1]!;
              upMultis[i + 1] = tm;
            }
            if (hasDown) {
              const ts = downSingles[i]!;
              downSingles[i] = downSingles[i + 1]!;
              downSingles[i + 1] = ts;
              const tm = downMultis[i]!;
              downMultis[i] = downMultis[i + 1]!;
              downMultis[i + 1] = tm;
            }
            c -= delta;
            improved = true;
          }
        }
      }
      if (!improved) break;
    }

    if (c < bestCross) {
      bestCross = c;
      bestLayers = idxLayers.map((l) => [...l]);
    }
  }

  const finalLayers = bestLayers.map((layer) => layer.map((idx) => idxToId[idx]!));

  const layerThick: number[] = finalLayers.map((layer) => {
    let maxT = 0;
    for (const id of layer) {
      const it = allItems.get(id)!;
      if (!it.isDummy) maxT = Math.max(maxT, primaryDim(it));
    }
    return Math.max(maxT, 24);
  });

  const layerGaps: number[] = [];
  spend(budget, finalLayers.length * forwardEdges.length + itemCount);
  for (let r = 0; r < finalLayers.length - 1; r++) {
    let gap = isHoriz ? LAYER_GAP_BASE_H : LAYER_GAP_BASE_V;
    for (const e of forwardEdges) {
      const rf = rank.get(e.from) ?? 0;
      const rt = rank.get(e.to) ?? 0;
      if (rf === r && rt === r + 1 && e.labelWidth > 0) {
        if (isHoriz) {
          gap = Math.max(gap, Math.min(210, e.labelWidth + 40));
        } else {
          gap = Math.max(gap, e.labelHeight + 44);
        }
      }
    }
    layerGaps.push(gap);
  }

  const layerCenterPrimary: number[] = [];
  let cursorP = 0;
  for (let r = 0; r < finalLayers.length; r++) {
    layerCenterPrimary.push(cursorP + layerThick[r]! / 2);
    cursorP += layerThick[r]! + (layerGaps[r] ?? 0);
  }
  const totalPrimary = cursorP;

  const mixGap = isHoriz ? 24 : 28;
  const nodeGap = isHoriz ? NODE_GAP_H : NODE_GAP_V;
  const crossGapIdx = (aIdx: number, bIdx: number): number => {
    const da = itemIsDummy[aIdx]!;
    const db = itemIsDummy[bIdx]!;
    if (da && db) return DUMMY_GAP;
    if (da || db) return mixGap;
    return nodeGap;
  };

  const crossCenter = new Float64Array(itemCount);
  const packTargets = new Float64Array(maxLayerLen);
  const packStepDist = new Float64Array(maxLayerLen);
  const blkStart = new Int32Array(maxLayerLen);
  const blkEnd = new Int32Array(maxLayerLen);
  const blkDesiredSum = new Float64Array(maxLayerLen);
  const blkOffsetSum = new Float64Array(maxLayerLen);
  const blkLastOffset = new Float64Array(maxLayerLen);

  for (const layer of bestLayers) {
    const n = layer.length;
    if (n === 0) continue;
    let cur = 0;
    for (let i = 0; i < n; i++) {
      const idx = layer[i]!;
      const sz = itemCrossDim[idx]!;
      if (i > 0) cur += crossGapIdx(layer[i - 1]!, idx);
      packTargets[i] = cur + sz / 2;
      cur += sz;
    }
    const halfSpan = cur / 2;
    for (let i = 0; i < n; i++) {
      crossCenter[layer[i]!] = packTargets[i]! - halfSpan;
    }
  }

  function packLayerTowardTargets(layer: number[], n: number): void {
    if (n === 0) return;
    spend(budget, n);

    let top = 0;
    for (let i = 0; i < n; i++) {
      if (i > 0) {
        const prevIdx = layer[i - 1]!;
        const curIdx = layer[i]!;
        packStepDist[i] = itemCrossDim[prevIdx]! / 2 + crossGapIdx(prevIdx, curIdx) + itemCrossDim[curIdx]! / 2;
      } else {
        packStepDist[0] = 0;
      }
      blkStart[top] = i;
      blkEnd[top] = i;
      blkDesiredSum[top] = packTargets[i]!;
      blkOffsetSum[top] = 0;
      blkLastOffset[top] = 0;
      top++;

      while (top >= 2) {
        const r = top - 1;
        const l = top - 2;
        const leftLen = blkEnd[l]! - blkStart[l]! + 1;
        const rightLen = blkEnd[r]! - blkStart[r]! + 1;
        const leftAnchor = (blkDesiredSum[l]! - blkOffsetSum[l]!) / leftLen;
        const rightAnchor = (blkDesiredSum[r]! - blkOffsetSum[r]!) / rightLen;
        const leftLastPos = leftAnchor + blkLastOffset[l]!;
        const minDist = packStepDist[blkStart[r]!]!;

        if (rightAnchor - leftLastPos < minDist) {
          const shift = blkLastOffset[l]! + minDist;
          blkEnd[l] = blkEnd[r]!;
          blkDesiredSum[l] = blkDesiredSum[l]! + blkDesiredSum[r]!;
          blkOffsetSum[l] = blkOffsetSum[l]! + rightLen * shift + blkOffsetSum[r]!;
          blkLastOffset[l] = shift + blkLastOffset[r]!;
          top--;
          spend(budget, 1);
        } else {
          break;
        }
      }
    }

    for (let b = 0; b < top; b++) {
      const s = blkStart[b]!;
      const e = blkEnd[b]!;
      const anchor = (blkDesiredSum[b]! - blkOffsetSum[b]!) / (e - s + 1);
      let off = 0;
      for (let k = s; k <= e; k++) {
        if (k > s) off += packStepDist[k]!;
        crossCenter[layer[k]!] = anchor + off;
      }
    }
  }

  for (let pass = 0; pass < 10; pass++) {
    spend(budget, bestLayers.length);
    for (let r = 1; r < bestLayers.length; r++) {
      const layer = bestLayers[r]!;
      const n = layer.length;
      for (let i = 0; i < n; i++) {
        const id = layer[i]!;
        const ups = upperAdj[id]!;
        if (ups.length === 0) {
          packTargets[i] = crossCenter[id]!;
        } else {
          spend(budget, ups.length);
          let sum = 0;
          for (let k = 0; k < ups.length; k++) sum += crossCenter[ups[k]!]!;
          packTargets[i] = sum / ups.length;
        }
      }
      packLayerTowardTargets(layer, n);
    }
    for (let r = bestLayers.length - 2; r >= 0; r--) {
      const layer = bestLayers[r]!;
      const n = layer.length;
      for (let i = 0; i < n; i++) {
        const id = layer[i]!;
        const downs = lowerAdj[id]!;
        if (downs.length === 0) {
          packTargets[i] = crossCenter[id]!;
        } else {
          spend(budget, downs.length);
          let sum = 0;
          for (let k = 0; k < downs.length; k++) sum += crossCenter[downs[k]!]!;
          packTargets[i] = sum / downs.length;
        }
      }
      packLayerTowardTargets(layer, n);
    }
  }

  let minC = Infinity;
  let maxC = -Infinity;
  for (let idx = 0; idx < itemCount; idx++) {
    const c = crossCenter[idx]!;
    const sz = itemCrossDim[idx]!;
    if (c - sz / 2 < minC) minC = c - sz / 2;
    if (c + sz / 2 > maxC) maxC = c + sz / 2;
  }
  if (!Number.isFinite(minC)) {
    minC = 0;
    maxC = 0;
  }

  const positions = new Map<string, { x: number; y: number; rank: number }>();
  const allCoords = new Map<string, Point>();
  spend(budget, itemCount);

  for (const [id, it] of allItems) {
    const r = rankMap.get(id) ?? 0;
    let p = layerCenterPrimary[r]!;
    if (isRev) p = totalPrimary - p;
    const c = crossCenter[idToIdx.get(id)!]! - minC;
    const cx = isHoriz ? p : c;
    const cy = isHoriz ? c : p;
    allCoords.set(id, { x: cx, y: cy });
    if (!it.isDummy) {
      positions.set(id, {
        x: cx - it.width / 2,
        y: cy - it.height / 2,
        rank: r,
      });
    }
  }

  const waypoints = new Map<number, Point[]>();
  for (const [edgeId, dummies] of edgeDummyIds) {
    waypoints.set(
      edgeId,
      dummies.map((dId) => allCoords.get(dId)!)
    );
  }

  const totalCross = Math.max(0, maxC - minC);
  return {
    positions,
    waypoints,
    backEdgeIds,
    width: isHoriz ? totalPrimary : totalCross,
    height: isHoriz ? totalCross : totalPrimary,
  };
}

function rectsOverlap(a: RectBox, b: RectBox, pad = 0): boolean {
  return (
    a.x - pad < b.x + b.width &&
    a.x + a.width + pad > b.x &&
    a.y - pad < b.y + b.height &&
    a.y + a.height + pad > b.y
  );
}

function rayPolygonIntersection(origin: Point, dir: Point, poly: Point[]): Point {
  let bestT = Infinity;
  for (let i = 0; i < poly.length; i++) {
    const a = poly[i]!;
    const b = poly[(i + 1) % poly.length]!;
    const ex = b.x - a.x;
    const ey = b.y - a.y;
    const denom = dir.x * ey - dir.y * ex;
    if (Math.abs(denom) < 1e-9) continue;
    const qpx = a.x - origin.x;
    const qpy = a.y - origin.y;
    const t = (qpx * ey - qpy * ex) / denom;
    const u = (qpx * dir.y - qpy * dir.x) / denom;
    if (t >= 0 && u >= -1e-6 && u <= 1 + 1e-6 && t < bestT) {
      bestT = t;
    }
  }
  if (!Number.isFinite(bestT)) return origin;
  return { x: origin.x + dir.x * bestT, y: origin.y + dir.y * bestT };
}

function shapeBoundaryPoint(
  box: RectBox,
  shape: FlowNode['shape'] | 'subgraph',
  decisionStyle: DecisionNodeStyle,
  target: Point
): Point {
  const cx = box.x + box.width / 2;
  const cy = box.y + box.height / 2;
  const dx = target.x - cx;
  const dy = target.y - cy;
  if (Math.abs(dx) < 1e-4 && Math.abs(dy) < 1e-4) {
    return { x: cx, y: box.y + box.height };
  }

  if (
    shape === 'circle' ||
    shape === 'double-circle' ||
    ((shape === 'sm-circ' || shape === 'f-circ' || shape === 'fr-circ' || shape === 'cross-circ') &&
      Math.abs(box.width - box.height) < 1)
  ) {
    const r = box.width / 2;
    const len = Math.hypot(dx, dy);
    return { x: cx + (dx / len) * r, y: cy + (dy / len) * r };
  }

  if (shape === 'ellipse') {
    const rx = box.width / 2;
    const ry = box.height / 2;
    const denom = Math.hypot(dx / rx, dy / ry);
    const t = denom > 1e-6 ? 1 / denom : 1;
    return { x: cx + dx * t, y: cy + dy * t };
  }

  if (shape === 'diamond' && decisionStyle === 'diamond') {
    const hw = box.width / 2;
    const hh = box.height / 2;
    const denom = Math.abs(dx) / hw + Math.abs(dy) / hh;
    const t = denom > 0 ? 1 / denom : 1;
    return { x: cx + dx * t, y: cy + dy * t };
  }

  if (shape === 'tri') {
    const poly: Point[] = [
      { x: cx, y: box.y },
      { x: box.x + box.width, y: box.y + box.height },
      { x: box.x, y: box.y + box.height },
    ];
    return rayPolygonIntersection({ x: cx, y: cy }, { x: dx, y: dy }, poly);
  }

  if (shape === 'flip-tri') {
    const poly: Point[] = [
      { x: box.x, y: box.y },
      { x: box.x + box.width, y: box.y },
      { x: cx, y: box.y + box.height },
    ];
    return rayPolygonIntersection({ x: cx, y: cy }, { x: dx, y: dy }, poly);
  }

  if (shape === 'hexagon') {
    const hw = box.width / 2;
    const hh = box.height / 2;
    const cut = Math.min(16, box.height * 0.36);
    const poly: Point[] = [
      { x: cx - hw + cut, y: cy - hh },
      { x: cx + hw - cut, y: cy - hh },
      { x: cx + hw, y: cy },
      { x: cx + hw - cut, y: cy + hh },
      { x: cx - hw + cut, y: cy + hh },
      { x: cx - hw, y: cy },
    ];
    return rayPolygonIntersection({ x: cx, y: cy }, { x: dx, y: dy }, poly);
  }

  if (shape === 'parallelogram') {
    const sk = Math.min(15, box.width * 0.16);
    const poly: Point[] = [
      { x: box.x + sk, y: box.y },
      { x: box.x + box.width, y: box.y },
      { x: box.x + box.width - sk, y: box.y + box.height },
      { x: box.x, y: box.y + box.height },
    ];
    return rayPolygonIntersection({ x: cx, y: cy }, { x: dx, y: dy }, poly);
  }

  if (shape === 'parallelogram-alt') {
    const sk = Math.min(15, box.width * 0.16);
    const poly: Point[] = [
      { x: box.x, y: box.y },
      { x: box.x + box.width - sk, y: box.y },
      { x: box.x + box.width, y: box.y + box.height },
      { x: box.x + sk, y: box.y + box.height },
    ];
    return rayPolygonIntersection({ x: cx, y: cy }, { x: dx, y: dy }, poly);
  }

  if (shape === 'trapezoid') {
    const sk = Math.min(15, box.width * 0.16);
    const poly: Point[] = [
      { x: box.x + sk, y: box.y },
      { x: box.x + box.width - sk, y: box.y },
      { x: box.x + box.width, y: box.y + box.height },
      { x: box.x, y: box.y + box.height },
    ];
    return rayPolygonIntersection({ x: cx, y: cy }, { x: dx, y: dy }, poly);
  }

  if (shape === 'trapezoid-alt') {
    const sk = Math.min(15, box.width * 0.16);
    const poly: Point[] = [
      { x: box.x, y: box.y },
      { x: box.x + box.width, y: box.y },
      { x: box.x + box.width - sk, y: box.y + box.height },
      { x: box.x + sk, y: box.y + box.height },
    ];
    return rayPolygonIntersection({ x: cx, y: cy }, { x: dx, y: dy }, poly);
  }

  if (shape === 'asymmetric') {
    const notch = Math.min(14, box.width * 0.16);
    const poly: Point[] = [
      { x: box.x, y: box.y },
      { x: box.x + box.width, y: box.y },
      { x: box.x + box.width, y: box.y + box.height },
      { x: box.x, y: box.y + box.height },
      { x: box.x + notch, y: cy },
    ];
    return rayPolygonIntersection({ x: cx, y: cy }, { x: dx, y: dy }, poly);
  }

  const hw = box.width / 2;
  const hh = box.height / 2;
  const tx = Math.abs(dx) > 1e-6 ? hw / Math.abs(dx) : Infinity;
  const ty = Math.abs(dy) > 1e-6 ? hh / Math.abs(dy) : Infinity;
  const t = Math.min(tx, ty);
  return { x: cx + dx * t, y: cy + dy * t };
}

function simplifyPolyline(pts: Point[], budget?: LayoutBudget): Point[] {
  spend(budget, pts.length);
  const dedup: Point[] = [];
  for (const p of pts) {
    const last = dedup.at(-1);
    if (!last || Math.hypot(p.x - last.x, p.y - last.y) > 0.5) {
      dedup.push(p);
    }
  }
  if (dedup.length <= 2) return dedup;
  const out: Point[] = [dedup[0]!];
  for (let i = 1; i < dedup.length - 1; i++) {
    const prev = out.at(-1)!;
    const cur = dedup[i]!;
    const next = dedup[i + 1]!;
    const collinearX = Math.abs(prev.x - cur.x) < 0.8 && Math.abs(cur.x - next.x) < 0.8;
    const collinearY = Math.abs(prev.y - cur.y) < 0.8 && Math.abs(cur.y - next.y) < 0.8;
    if (!collinearX && !collinearY) out.push(cur);
  }
  out.push(dedup.at(-1)!);
  return out;
}

function pointAtFraction(pts: Point[], frac: number, budget?: LayoutBudget): { point: Point; tangent: Point } {
  if (pts.length < 2) return { point: pts[0] ?? { x: 0, y: 0 }, tangent: { x: 1, y: 0 } };
  spend(budget, pts.length);
  let total = 0;
  const lens: number[] = [];
  for (let i = 0; i < pts.length - 1; i++) {
    const d = Math.hypot(pts[i + 1]!.x - pts[i]!.x, pts[i + 1]!.y - pts[i]!.y);
    lens.push(d);
    total += d;
  }
  if (total < 1e-4) return { point: pts[0]!, tangent: { x: 1, y: 0 } };
  const target = Math.max(0, Math.min(1, frac)) * total;
  let acc = 0;
  for (let i = 0; i < lens.length; i++) {
    const d = lens[i]!;
    if (acc + d >= target || i === lens.length - 1) {
      const local = d > 1e-4 ? (target - acc) / d : 0;
      const a = pts[i]!;
      const b = pts[i + 1]!;
      const len = Math.max(1e-4, d);
      return {
        point: { x: a.x + (b.x - a.x) * local, y: a.y + (b.y - a.y) * local },
        tangent: { x: (b.x - a.x) / len, y: (b.y - a.y) / len },
      };
    }
    acc += d;
  }
  return { point: pts[0]!, tangent: { x: 1, y: 0 } };
}

export function layoutFlowchart(
  parsed: ParsedFlowchart,
  options?: FlowchartRenderOptions,
  sharedBudget?: LayoutBudget
): LaidOutFlowchart {
  const decisionStyle: DecisionNodeStyle = options?.decisionStyle ?? 'card';
  const colorMode: NodeColorMode = options?.colorMode ?? 'role';
  const autoWrap = parsed.config.markdownAutoWrap;
  const maxRanks = options?.maxRanks ?? DEFAULT_FLOWCHART_LIMITS.maxRanks;
  const maxDummyNodes = options?.maxDummyNodes ?? DEFAULT_FLOWCHART_LIMITS.maxDummyNodes;
  const budget = sharedBudget ?? createLayoutBudget(options?.maxLayoutWork ?? DEFAULT_FLOWCHART_LIMITS.maxLayoutWork);

  const subgraphMap = new Map<string, FlowSubgraph>(parsed.subgraphs.map((s) => [s.id, s]));
  const nodeMap = new Map<string, FlowNode>(parsed.nodes.map((n) => [n.id, n]));
  spend(budget, parsed.nodes.length + parsed.subgraphs.length + parsed.edges.length);

  // Resolve collapsed subgraphs: any node/subgraph inside a collapsed ancestor redirects to the outermost collapsed ancestor.
  function outermostCollapsedAncestor(id: string, isSg: boolean): string | null {
    let cur: string | null = isSg ? id : (nodeMap.get(id)?.subgraphId ?? null);
    let outermost: string | null = null;
    while (cur) {
      spend(budget, 1);
      const sg = subgraphMap.get(cur);
      if (!sg) break;
      if (sg.collapsed) outermost = sg.id;
      cur = sg.parentId;
    }
    return outermost;
  }

  function isHiddenByCollapse(id: string, isSg: boolean): boolean {
    const collapsed = outermostCollapsedAncestor(id, isSg);
    if (!collapsed) return false;
    // The outermost collapsed subgraph itself stays visible as a compact closed box.
    return !(isSg && collapsed === id);
  }

  const collapsedNodeCounts = new Map<string, number>();
  for (const n of parsed.nodes) {
    const col = outermostCollapsedAncestor(n.id, false);
    if (col) {
      collapsedNodeCounts.set(col, (collapsedNodeCounts.get(col) ?? 0) + 1);
    }
  }

  const visibleNodes = parsed.nodes.filter((n) => !isHiddenByCollapse(n.id, false));
  const visibleSubgraphs = parsed.subgraphs.filter((s) => !isHiddenByCollapse(s.id, true));

  // Redirect edges that cross into/out of collapsed subgraphs and drop internal edges of collapsed subgraphs.
  const activeEdges: FlowEdge[] = [];
  for (const e of parsed.edges) {
    const colFrom = outermostCollapsedAncestor(e.from, e.fromIsSubgraph);
    const colTo = outermostCollapsedAncestor(e.to, e.toIsSubgraph);
    const fromId = colFrom ?? e.from;
    const fromIsSg = colFrom ? true : e.fromIsSubgraph;
    const toId = colTo ?? e.to;
    const toIsSg = colTo ? true : e.toIsSubgraph;
    if (colFrom && colFrom === colTo) {
      // Internal edge inside a collapsed subgraph is dropped.
      continue;
    }
    if (fromId === e.from && fromIsSg === e.fromIsSubgraph && toId === e.to && toIsSg === e.toIsSubgraph) {
      activeEdges.push(e);
    } else {
      activeEdges.push({
        ...e,
        from: fromId,
        fromIsSubgraph: fromIsSg,
        to: toId,
        toIsSubgraph: toIsSg,
      });
    }
  }

  const incomingFailEdges = new Set<string>();
  for (const e of activeEdges) {
    if (e.endHead === 'cross') incomingFailEdges.add(e.to);
  }

  const nodeGeom = new Map<string, NodeGeometry>();
  const nodeTone = new Map<string, OrbitTone>();
  spend(budget, visibleNodes.length);
  for (const n of visibleNodes) {
    nodeGeom.set(n.id, computeNodeGeometry(n, decisionStyle, autoWrap, budget));
    nodeTone.set(n.id, resolveNodeTone(n, parsed, colorMode, incomingFailEdges, budget));
  }

  function ownerChain(id: string, isSg: boolean): string[] {
    const chain: string[] = [id];
    let cur: string | null = isSg ? (subgraphMap.get(id)?.parentId ?? null) : (nodeMap.get(id)?.subgraphId ?? null);
    while (cur) {
      spend(budget, 1);
      chain.push(cur);
      cur = subgraphMap.get(cur)?.parentId ?? null;
    }
    return chain;
  }

  interface ContainerLayout {
    width: number;
    height: number;
    nodePos: Map<string, { x: number; y: number; rank: number }>;
    sgRects: Map<
      string,
      {
        x: number;
        y: number;
        width: number;
        height: number;
        depth: number;
        titleLines: string[];
        titleFormattedLines: FormattedLine[];
        collapsed: boolean;
        collapsedCount: number;
      }
    >;
    waypoints: Map<number, Point[]>;
    backEdgeIds: Set<number>;
    direction: FlowchartDirection;
  }

  function layoutContainer(sgId: string | null, depth: number, inheritedDir: FlowchartDirection): ContainerLayout {
    const sg = sgId ? subgraphMap.get(sgId)! : null;
    const dir: FlowchartDirection = sg?.direction ?? inheritedDir;

    const childNodeIds = sg
      ? sg.nodeIds.filter((nid) => !isHiddenByCollapse(nid, false))
      : visibleNodes.filter((n) => n.subgraphId === null).map((n) => n.id);
    const childSgIds = sg
      ? sg.childSubgraphIds.filter((cid) => !isHiddenByCollapse(cid, true))
      : visibleSubgraphs.filter((s) => s.parentId === null).map((s) => s.id);

    const childSgLayouts = new Map<string, ContainerLayout>();
    const childSgTitles = new Map<string, { lines: string[]; formattedLines: FormattedLine[] }>();
    const childSgHeaderH = new Map<string, number>();

    for (const csgId of childSgIds) {
      const csg = subgraphMap.get(csgId)!;
      if (csg.collapsed) {
        const displayTitle = csg.title || csg.id;
        const styled = wrapStyledText(displayTitle, csg.titleIsMarkdown, 210, 13, true, autoWrap, budget);
        const count = collapsedNodeCounts.get(csgId) ?? 0;
        const badgeText = count > 0 ? `+ ${count}` : '+';
        const badgeW = measureTextWidth(badgeText, 10, true, budget) + 18;
        const boxW = Math.max(136, Math.ceil(styled.textWidth + badgeW + 44));
        const boxH = Math.max(50, Math.ceil(Math.max(1, styled.lines.length) * NODE_LINE_H + 28));
        childSgLayouts.set(csgId, {
          width: boxW,
          height: boxH,
          nodePos: new Map(),
          sgRects: new Map(),
          waypoints: new Map(),
          backEdgeIds: new Set(),
          direction: dir,
        });
        childSgTitles.set(csgId, { lines: styled.lines, formattedLines: styled.formattedLines });
        childSgHeaderH.set(csgId, boxH);
        continue;
      }

      const subLayout = layoutContainer(csgId, depth + 1, dir);
      const maxTitleW = Math.max(160, subLayout.width + SG_PAD_X * 2 - 24);
      const styledTitle = csg.title
        ? wrapStyledText(csg.title, csg.titleIsMarkdown, maxTitleW, 11, true, autoWrap, budget)
        : { lines: [], formattedLines: [], textWidth: 0 };
      const titleW = styledTitle.lines.length ? styledTitle.textWidth + 28 : 0;
      const headerH = styledTitle.lines.length ? Math.max(SG_HEADER_H, styledTitle.lines.length * 15 + 16) : 16;
      const boxW = Math.max(120, subLayout.width + SG_PAD_X * 2, titleW);
      const boxH = Math.max(64, subLayout.height + headerH + SG_PAD_BOTTOM);
      childSgLayouts.set(csgId, { ...subLayout, width: boxW, height: boxH });
      childSgTitles.set(csgId, { lines: styledTitle.lines, formattedLines: styledTitle.formattedLines });
      childSgHeaderH.set(csgId, headerH);
    }

    const memberSet = new Set<string>([...childNodeIds, ...childSgIds]);
    const dagItems: DagItem[] = [];
    for (const nid of childNodeIds) {
      const n = nodeMap.get(nid)!;
      const g = nodeGeom.get(nid)!;
      dagItems.push({ id: nid, width: g.width, height: g.height, order: n.order, isDummy: false });
    }
    for (const csgId of childSgIds) {
      const csg = subgraphMap.get(csgId)!;
      const lay = childSgLayouts.get(csgId)!;
      dagItems.push({ id: csgId, width: lay.width, height: lay.height, order: csg.order + 0.5, isDummy: false });
    }

    function directChildFor(id: string, isSg: boolean): string | null {
      const chain = ownerChain(id, isSg);
      for (const candidate of chain) {
        if (memberSet.has(candidate)) return candidate;
      }
      return null;
    }

    const dagEdges: DagEdge[] = [];
    const directEdgeMap = new Set<number>();
    spend(budget, childNodeIds.length + childSgIds.length + activeEdges.length);

    for (const e of activeEdges) {
      const u = directChildFor(e.from, e.fromIsSubgraph);
      const v = directChildFor(e.to, e.toIsSubgraph);
      if (!u || !v || u === v) continue;
      const lbl = measureEdgeLabel(e.label, e.isMarkdown, e.step, autoWrap, budget);
      dagEdges.push({
        id: e.index,
        from: u,
        to: v,
        minLen: e.minLen,
        labelWidth: lbl ? lbl.width : 0,
        labelHeight: lbl ? lbl.height : 0,
      });
      if (u === e.from && v === e.to) {
        directEdgeMap.add(e.index);
      }
    }

    const dag = layoutDag(dagItems, dagEdges, dir, rankState, budget);

    const nodePos = new Map<string, { x: number; y: number; rank: number }>();
    const sgRects = new Map<
      string,
      {
        x: number;
        y: number;
        width: number;
        height: number;
        depth: number;
        titleLines: string[];
        titleFormattedLines: FormattedLine[];
        collapsed: boolean;
        collapsedCount: number;
      }
    >();
    const waypoints = new Map<number, Point[]>();
    const backEdgeIds = new Set<number>(dag.backEdgeIds);

    for (const nid of childNodeIds) {
      const p = dag.positions.get(nid)!;
      nodePos.set(nid, p);
    }

    for (const [edgeId, pts] of dag.waypoints) {
      if (directEdgeMap.has(edgeId)) {
        waypoints.set(edgeId, pts);
      }
    }

    for (const csgId of childSgIds) {
      const csg = subgraphMap.get(csgId)!;
      const p = dag.positions.get(csgId)!;
      const lay = childSgLayouts.get(csgId)!;
      const headerH = childSgHeaderH.get(csgId)!;
      const titleInfo = childSgTitles.get(csgId)!;

      sgRects.set(csgId, {
        x: p.x,
        y: p.y,
        width: lay.width,
        height: lay.height,
        depth: depth + 1,
        titleLines: titleInfo.lines,
        titleFormattedLines: titleInfo.formattedLines,
        collapsed: csg.collapsed,
        collapsedCount: collapsedNodeCounts.get(csgId) ?? 0,
      });

      if (csg.collapsed) continue;

      const innerContentW = lay.width - SG_PAD_X * 2;
      let maxInnerX = 0;
      for (const [nid, np] of lay.nodePos) {
        const nw = nodeGeom.get(nid)?.width ?? 0;
        maxInnerX = Math.max(maxInnerX, np.x + nw);
      }
      for (const sr of lay.sgRects.values()) {
        maxInnerX = Math.max(maxInnerX, sr.x + sr.width);
      }
      const extraX = maxInnerX > 0 ? Math.max(0, (innerContentW - maxInnerX) / 2) : 0;
      const ox = p.x + SG_PAD_X + extraX;
      const oy = p.y + headerH;

      for (const [nid, np] of lay.nodePos) {
        nodePos.set(nid, { x: np.x + ox, y: np.y + oy, rank: np.rank });
      }
      spend(budget, lay.nodePos.size * 2 + lay.sgRects.size * 2 + lay.waypoints.size + lay.backEdgeIds.size);
      for (const [subSgId, sr] of lay.sgRects) {
        sgRects.set(subSgId, {
          ...sr,
          x: sr.x + ox,
          y: sr.y + oy,
        });
      }
      for (const [eid, pts] of lay.waypoints) {
        spend(budget, pts.length);
        waypoints.set(
          eid,
          pts.map((pt) => ({ x: pt.x + ox, y: pt.y + oy }))
        );
      }
      for (const bid of lay.backEdgeIds) {
        backEdgeIds.add(bid);
      }
    }

    return {
      width: dag.width,
      height: dag.height,
      nodePos,
      sgRects,
      waypoints,
      backEdgeIds,
      direction: dir,
    };
  }

  const rankState: LayoutRankState = {
    maxRanks,
    maxDummyNodes,
    ranksUsed: 0,
    dummiesUsed: 0,
    remainingItems: visibleNodes.length + visibleSubgraphs.length,
  };
  const rootLayout = layoutContainer(null, 0, parsed.direction);

  const layoutNodes: LayoutNode[] = visibleNodes.map((node) => {
    const pos = rootLayout.nodePos.get(node.id) ?? { x: 0, y: 0, rank: 0 };
    const geom = nodeGeom.get(node.id)!;
    const textBox: RectBox | null = geom.textRelBox
      ? {
          x: pos.x + geom.textRelBox.x,
          y: pos.y + geom.textRelBox.y,
          width: geom.textRelBox.width,
          height: geom.textRelBox.height,
        }
      : null;
    return {
      node,
      x: pos.x,
      y: pos.y,
      width: geom.width,
      height: geom.height,
      lines: geom.lines,
      formattedLines: geom.formattedLines,
      textBox,
      tone: nodeTone.get(node.id)!,
      decisionKind: geom.decisionKind,
      rank: pos.rank,
    };
  });

  const layoutNodeMap = new Map<string, LayoutNode>(layoutNodes.map((ln) => [ln.node.id, ln]));

  const layoutSubgraphs: LayoutSubgraph[] = visibleSubgraphs.map((sg) => {
    const r = rootLayout.sgRects.get(sg.id) ?? {
      x: 0,
      y: 0,
      width: 120,
      height: 64,
      depth: 1,
      titleLines: sg.title ? [sg.title] : [],
      titleFormattedLines: sg.title ? [[{ text: sg.title, bold: true, italic: false }]] : [],
      collapsed: sg.collapsed,
      collapsedCount: collapsedNodeCounts.get(sg.id) ?? 0,
    };
    return {
      subgraph: sg,
      x: r.x,
      y: r.y,
      width: r.width,
      height: r.height,
      depth: r.depth,
      titleLines: r.titleLines,
      titleFormattedLines: r.titleFormattedLines,
      collapsed: r.collapsed,
      collapsedCount: r.collapsedCount,
    };
  });
  layoutSubgraphs.sort((a, b) => a.depth - b.depth || a.subgraph.order - b.subgraph.order);
  const layoutSgMap = new Map<string, LayoutSubgraph>(layoutSubgraphs.map((ls) => [ls.subgraph.id, ls]));

  // Group parallel edges between the same unordered endpoint pair
  const pairGroups = new Map<string, FlowEdge[]>();
  for (const e of activeEdges) {
    if (e.from === e.to && e.fromIsSubgraph === e.toIsSubgraph) continue;
    const ka = `${e.fromIsSubgraph ? 'sg:' : 'n:'}${e.from}`;
    const kb = `${e.toIsSubgraph ? 'sg:' : 'n:'}${e.to}`;
    const key = ka < kb ? `${ka}||${kb}` : `${kb}||${ka}`;
    const list = pairGroups.get(key) ?? [];
    list.push(e);
    pairGroups.set(key, list);
  }

  const parallelOffsetMap = new Map<number, number>();
  for (const group of pairGroups.values()) {
    if (group.length <= 1) {
      parallelOffsetMap.set(group[0]!.index, 0);
      continue;
    }
    const mid = (group.length - 1) / 2;
    group.forEach((e, idx) => {
      parallelOffsetMap.set(e.index, idx - mid);
    });
  }

  function getEndpoint(id: string, isSg: boolean): { box: RectBox; shape: FlowNode['shape'] | 'subgraph'; dir: FlowchartDirection } | null {
    if (isSg) {
      const ls = layoutSgMap.get(id);
      if (!ls) return null;
      return {
        box: { x: ls.x, y: ls.y, width: ls.width, height: ls.height },
        shape: 'subgraph',
        dir: ls.subgraph.direction ?? parsed.direction,
      };
    }
    const ln = layoutNodeMap.get(id);
    if (!ln) return null;
    let dir = parsed.direction;
    let sgId = ln.node.subgraphId;
    while (sgId) {
      spend(budget, 1);
      const sg = subgraphMap.get(sgId);
      if (sg?.direction) {
        dir = sg.direction;
        break;
      }
      sgId = sg?.parentId ?? null;
    }
    return {
      box: { x: ln.x, y: ln.y, width: ln.width, height: ln.height },
      shape: ln.node.shape,
      dir,
    };
  }

  function effectiveDir(e: FlowEdge): FlowchartDirection {
    const fromAncestors = ownerChain(e.from, e.fromIsSubgraph).slice(1);
    const toAncestorSet = new Set(ownerChain(e.to, e.toIsSubgraph).slice(1));
    let lca: string | null = null;
    for (const sgId of fromAncestors) {
      if (toAncestorSet.has(sgId)) {
        lca = sgId;
        break;
      }
    }
    while (lca) {
      spend(budget, 1);
      const sg = subgraphMap.get(lca);
      if (sg?.direction) return sg.direction;
      lca = sg?.parentId ?? null;
    }
    return parsed.direction;
  }

  const outPortSlots = new Map<string, FlowEdge[]>();
  const inPortSlots = new Map<string, FlowEdge[]>();
  for (const e of activeEdges) {
    if (e.from === e.to && e.fromIsSubgraph === e.toIsSubgraph) continue;
    if (rootLayout.backEdgeIds.has(e.index)) continue;
    const fKey = `${e.fromIsSubgraph ? 'sg:' : 'n:'}${e.from}`;
    const tKey = `${e.toIsSubgraph ? 'sg:' : 'n:'}${e.to}`;
    (outPortSlots.get(fKey) ?? (outPortSlots.set(fKey, []), outPortSlots.get(fKey)!)).push(e);
    (inPortSlots.get(tKey) ?? (inPortSlots.set(tKey, []), inPortSlots.get(tKey)!)).push(e);
  }

  function portFraction(list: FlowEdge[] | undefined, edge: FlowEdge, isOut: boolean, isHoriz: boolean): number {
    if (!list || list.length <= 1) return 0;
    spend(budget, list.length * (32 - Math.clz32(list.length)) * 2 + list.length);
    const sorted = [...list].sort((a, b) => {
      const ea = getEndpoint(isOut ? a.to : a.from, isOut ? a.toIsSubgraph : a.fromIsSubgraph);
      const eb = getEndpoint(isOut ? b.to : b.from, isOut ? b.toIsSubgraph : b.fromIsSubgraph);
      if (!ea || !eb) return a.index - b.index;
      const ca = isHoriz ? ea.box.y + ea.box.height / 2 : ea.box.x + ea.box.width / 2;
      const cb = isHoriz ? eb.box.y + eb.box.height / 2 : eb.box.x + eb.box.width / 2;
      if (Math.abs(ca - cb) > 1) return ca - cb;
      return a.index - b.index;
    });
    const idx = sorted.findIndex((x) => x.index === edge.index);
    const mid = (sorted.length - 1) / 2;
    return sorted.length > 1 ? (idx - mid) / Math.max(1, sorted.length - 1) : 0;
  }

  let backChannelIdx = 0;
  const selfLoopCount = new Map<string, number>();

  // Obstacles include all visible nodes AND all collapsed subgraphs (which act like closed node boxes).
  const allObstacleBoxes: Array<{ id: string; isSg: boolean; box: RectBox }> = [
    ...layoutNodes.map((ln) => ({
      id: ln.node.id,
      isSg: false,
      box: { x: ln.x, y: ln.y, width: ln.width, height: ln.height },
    })),
    ...layoutSubgraphs
      .filter((ls) => ls.collapsed)
      .map((ls) => ({
        id: ls.subgraph.id,
        isSg: true,
        box: { x: ls.x, y: ls.y, width: ls.width, height: ls.height },
      })),
  ];

  const routedEdges: LayoutEdge[] = [];
  const reroutedEdgeIndices = new Set<number>();
  const endpointOpenSgIds = new Set<string>();
  for (const e of activeEdges) {
    if (e.fromIsSubgraph) endpointOpenSgIds.add(e.from);
    if (e.toIsSubgraph) endpointOpenSgIds.add(e.to);
  }
  const openSgSeedBoxes: RectBox[] = [];
  for (const ls of layoutSubgraphs) {
    if (!ls.collapsed && endpointOpenSgIds.has(ls.subgraph.id)) {
      openSgSeedBoxes.push({ x: ls.x, y: ls.y, width: ls.width, height: ls.height });
    }
  }
  const routerObstacles: RoutingObstacle[] = allObstacleBoxes;
  const orthoRouter = createOrthogonalRouter(routerObstacles, openSgSeedBoxes, budget);
  const usesPolygonBoundary = (s: FlowNode['shape'] | 'subgraph'): boolean =>
    s === 'circle' ||
    s === 'double-circle' ||
    s === 'ellipse' ||
    s === 'hexagon' ||
    s === 'tri' ||
    s === 'flip-tri' ||
    s === 'parallelogram' ||
    s === 'parallelogram-alt' ||
    s === 'trapezoid' ||
    s === 'trapezoid-alt' ||
    s === 'asymmetric';
  spend(budget, activeEdges.length + allObstacleBoxes.length);

  for (const e of activeEdges) {
    const src = getEndpoint(e.from, e.fromIsSubgraph);
    const dst = getEndpoint(e.to, e.toIsSubgraph);
    if (!src || !dst) continue;

    const dir = effectiveDir(e);
    const isHoriz = dir === 'LR' || dir === 'RL';
    const isRev = dir === 'BT' || dir === 'RL';
    const edgeTone = resolveEdgeTone(e, parsed, colorMode, budget);
    const isSelfLoop = e.from === e.to && e.fromIsSubgraph === e.toIsSubgraph;
    const isBack = !isSelfLoop && rootLayout.backEdgeIds.has(e.index);
    const pOff = parallelOffsetMap.get(e.index) ?? 0;

    let points: Point[] = [];

    spend(budget, allObstacleBoxes.length);
    const obstacles = allObstacleBoxes.filter(
      (nb) => !(nb.id === e.from && nb.isSg === e.fromIsSubgraph) && !(nb.id === e.to && nb.isSg === e.toIsSubgraph)
    );
    const polylineHitsObstacle = (pts: Point[]): boolean => {
      for (let i = 0; i < pts.length - 1; i++) {
        const a = pts[i]!;
        const b = pts[i + 1]!;
        const sMinX = a.x < b.x ? a.x : b.x;
        const sMaxX = a.x > b.x ? a.x : b.x;
        const sMinY = a.y < b.y ? a.y : b.y;
        const sMaxY = a.y > b.y ? a.y : b.y;
        for (let j = 0; j < obstacles.length; j++) {
          const box = obstacles[j]!.box;
          if (sMaxX < box.x - 2 || sMinX > box.x + box.width + 2 || sMaxY < box.y - 2 || sMinY > box.y + box.height + 2) {
            continue;
          }
          if (segmentIntersectsRect(a, b, box, 2)) {
            spend(budget, j + 1);
            return true;
          }
        }
        spend(budget, obstacles.length + 1);
      }
      return false;
    };

    if (isSelfLoop) {
      const k = selfLoopCount.get(e.from) ?? 0;
      selfLoopCount.set(e.from, k + 1);
      const b = src.box;
      const reach = 34 + k * 24;
      if (isHoriz) {
        const x1 = b.x + b.width * 0.68;
        const x2 = b.x + b.width * 0.32;
        const bottomLoop: Point[] = [
          { x: x1, y: b.y + b.height },
          { x: x1, y: b.y + b.height + reach },
          { x: x2, y: b.y + b.height + reach },
          { x: x2, y: b.y + b.height },
        ];
        const topLoop: Point[] = [
          { x: x1, y: b.y },
          { x: x1, y: b.y - reach },
          { x: x2, y: b.y - reach },
          { x: x2, y: b.y },
        ];
        if (!polylineHitsObstacle(bottomLoop)) points = bottomLoop;
        else if (!polylineHitsObstacle(topLoop)) points = topLoop;
        else {
          const tight = Math.min(20, reach);
          points = [
            { x: x1, y: b.y + b.height },
            { x: x1, y: b.y + b.height + tight },
            { x: x2, y: b.y + b.height + tight },
            { x: x2, y: b.y + b.height },
          ];
        }
      } else {
        const y1 = b.y + b.height * 0.32;
        const y2 = b.y + b.height * 0.68;
        const rightLoop: Point[] = [
          { x: b.x + b.width, y: y1 },
          { x: b.x + b.width + reach, y: y1 },
          { x: b.x + b.width + reach, y: y2 },
          { x: b.x + b.width, y: y2 },
        ];
        const leftLoop: Point[] = [
          { x: b.x, y: y1 },
          { x: b.x - reach, y: y1 },
          { x: b.x - reach, y: y2 },
          { x: b.x, y: y2 },
        ];
        if (!polylineHitsObstacle(rightLoop)) points = rightLoop;
        else if (!polylineHitsObstacle(leftLoop)) points = leftLoop;
        else {
          const tight = Math.min(22, reach);
          points = [
            { x: b.x + b.width, y: y1 },
            { x: b.x + b.width + tight, y: y1 },
            { x: b.x + b.width + tight, y: y2 },
            { x: b.x + b.width, y: y2 },
          ];
        }
      }
    } else if (isBack) {
      const channel = backChannelIdx++;
      const sb = src.box;
      const db = dst.box;
      const scx = sb.x + sb.width / 2;
      const scy = sb.y + sb.height / 2;
      const dcx = db.x + db.width / 2;
      const dcy = db.y + db.height / 2;
      const sign = isRev ? -1 : 1;

      if (isHoriz) {
        const spanMinX = Math.min(sb.x, db.x) - 10;
        const spanMaxX = Math.max(sb.x + sb.width, db.x + db.width) + 10;
        let minY = Math.min(sb.y, db.y);
        let maxY = Math.max(sb.y + sb.height, db.y + db.height);
        spend(budget, allObstacleBoxes.length);
        for (const nb of allObstacleBoxes) {
          if (nb.box.x + nb.box.width >= spanMinX && nb.box.x <= spanMaxX) {
            minY = Math.min(minY, nb.box.y);
            maxY = Math.max(maxY, nb.box.y + nb.box.height);
          }
        }
        const botLaneY = maxY + 34 + channel * 30;
        const topLaneY = minY - 34 - channel * 30;
        const makeDirect = (laneY: number): Point[] => {
          const s = shapeBoundaryPoint(sb, src.shape, decisionStyle, { x: scx, y: laneY });
          const d = shapeBoundaryPoint(db, dst.shape, decisionStyle, { x: dcx, y: laneY });
          return simplifyPolyline([s, { x: s.x, y: laneY }, { x: d.x, y: laneY }, d]);
        };
        const botDirect = makeDirect(botLaneY);
        const topDirect = makeDirect(topLaneY);
        if (!polylineHitsObstacle(botDirect)) points = botDirect;
        else if (!polylineHitsObstacle(topDirect)) points = topDirect;
        else {
          const sx = isRev ? sb.x : sb.x + sb.width;
          const dx = isRev ? db.x + db.width : db.x;
          const sGutter = sx + sign * 18;
          const dGutter = dx - sign * 18;
          points = simplifyPolyline([
            { x: sx, y: scy },
            { x: sGutter, y: scy },
            { x: sGutter, y: botLaneY },
            { x: dGutter, y: botLaneY },
            { x: dGutter, y: dcy },
            { x: dx, y: dcy },
          ]);
        }
      } else {
        const spanMinY = Math.min(sb.y, db.y) - 10;
        const spanMaxY = Math.max(sb.y + sb.height, db.y + db.height) + 10;
        let minX = Math.min(sb.x, db.x);
        let maxX = Math.max(sb.x + sb.width, db.x + db.width);
        spend(budget, allObstacleBoxes.length);
        for (const nb of allObstacleBoxes) {
          if (nb.box.y + nb.box.height >= spanMinY && nb.box.y <= spanMaxY) {
            minX = Math.min(minX, nb.box.x);
            maxX = Math.max(maxX, nb.box.x + nb.box.width);
          }
        }
        const rightLaneX = maxX + 36 + channel * 32;
        const leftLaneX = minX - 36 - channel * 32;
        const makeDirect = (laneX: number): Point[] => {
          const s = shapeBoundaryPoint(sb, src.shape, decisionStyle, { x: laneX, y: scy });
          const d = shapeBoundaryPoint(db, dst.shape, decisionStyle, { x: laneX, y: dcy });
          return simplifyPolyline([s, { x: laneX, y: s.y }, { x: laneX, y: d.y }, d]);
        };
        const rightDirect = makeDirect(rightLaneX);
        const leftDirect = makeDirect(leftLaneX);
        if (!polylineHitsObstacle(rightDirect)) points = rightDirect;
        else if (!polylineHitsObstacle(leftDirect)) points = leftDirect;
        else {
          const sy = isRev ? sb.y : sb.y + sb.height;
          const dy = isRev ? db.y + db.height : db.y;
          const sGutter = sy + sign * 18;
          const dGutter = dy - sign * 18;
          points = simplifyPolyline([
            { x: scx, y: sy },
            { x: scx, y: sGutter },
            { x: rightLaneX, y: sGutter },
            { x: rightLaneX, y: dGutter },
            { x: dcx, y: dGutter },
            { x: dcx, y: dy },
          ]);
        }
      }
    } else {
      const sb = src.box;
      const db = dst.box;
      const scx = sb.x + sb.width / 2;
      const scy = sb.y + sb.height / 2;
      const dcx = db.x + db.width / 2;
      const dcy = db.y + db.height / 2;
      const wps = rootLayout.waypoints.get(e.index) ?? [];
      const firstTarget = wps[0] ?? { x: dcx, y: dcy };

      const fKey = `${e.fromIsSubgraph ? 'sg:' : 'n:'}${e.from}`;
      const tKey = `${e.toIsSubgraph ? 'sg:' : 'n:'}${e.to}`;
      const outFrac = portFraction(outPortSlots.get(fKey), e, true, isHoriz);
      const inFrac = portFraction(inPortSlots.get(tKey), e, false, isHoriz);

      let startPt: Point;
      let endPt: Point;
      const sign = isRev ? -1 : 1;

      if (src.shape === 'diamond' && decisionStyle === 'diamond') {
        if (!isHoriz) {
          if (firstTarget.x < scx - sb.width * 0.22) startPt = { x: sb.x, y: scy };
          else if (firstTarget.x > scx + sb.width * 0.22) startPt = { x: sb.x + sb.width, y: scy };
          else startPt = { x: scx, y: isRev ? sb.y : sb.y + sb.height };
        } else {
          if (firstTarget.y < scy - sb.height * 0.22) startPt = { x: scx, y: sb.y };
          else if (firstTarget.y > scy + sb.height * 0.22) startPt = { x: scx, y: sb.y + sb.height };
          else startPt = { x: isRev ? sb.x : sb.x + sb.width, y: scy };
        }
      } else if (usesPolygonBoundary(src.shape)) {
        const aim = isHoriz
          ? { x: scx + sign * 80, y: scy + outFrac * sb.height * 0.42 + pOff * 14 }
          : { x: scx + outFrac * sb.width * 0.42 + pOff * 14, y: scy + sign * 80 };
        startPt = shapeBoundaryPoint(sb, src.shape, decisionStyle, aim);
      } else {
        if (isHoriz) {
          const offset = outFrac * Math.min(sb.height * 0.44, 28) + pOff * 12;
          startPt = {
            x: isRev ? sb.x : sb.x + sb.width,
            y: Math.max(sb.y + 8, Math.min(sb.y + sb.height - 8, scy + offset)),
          };
        } else {
          const offset = outFrac * Math.min(sb.width * 0.48, 56) + pOff * 18;
          startPt = {
            x: Math.max(sb.x + 12, Math.min(sb.x + sb.width - 12, scx + offset)),
            y: isRev ? sb.y : sb.y + sb.height,
          };
        }
      }

      if (dst.shape === 'diamond' && decisionStyle === 'diamond') {
        if (!isHoriz) endPt = { x: dcx, y: isRev ? db.y + db.height : db.y };
        else endPt = { x: isRev ? db.x + db.width : db.x, y: dcy };
      } else if (usesPolygonBoundary(dst.shape)) {
        const aim = isHoriz
          ? { x: dcx - sign * 80, y: dcy + inFrac * db.height * 0.42 + pOff * 14 }
          : { x: dcx + inFrac * db.width * 0.42 + pOff * 14, y: dcy - sign * 80 };
        endPt = shapeBoundaryPoint(db, dst.shape, decisionStyle, aim);
      } else {
        if (isHoriz) {
          const offset = inFrac * Math.min(db.height * 0.44, 28) + pOff * 12;
          endPt = {
            x: isRev ? db.x + db.width : db.x,
            y: Math.max(db.y + 8, Math.min(db.y + db.height - 8, dcy + offset)),
          };
        } else {
          const offset = inFrac * Math.min(db.width * 0.48, 56) + pOff * 18;
          endPt = {
            x: Math.max(db.x + 12, Math.min(db.x + db.width - 12, dcx + offset)),
            y: isRev ? db.y + db.height : db.y,
          };
        }
      }

      const pShift = pOff * 28;
      if (wps.length > 0) {
        spend(budget, wps.length);
        const corridor: Point[] = [startPt];
        const firstWp = wps[0]!;
        if (!isHoriz) {
          const exitedSide = Math.abs(startPt.y - scy) < 1 && Math.abs(startPt.x - scx) > 4;
          if (exitedSide) {
            corridor.push({ x: firstWp.x + pShift, y: startPt.y });
          } else {
            const bendY = startPt.y + sign * 18;
            corridor.push({ x: startPt.x, y: bendY });
            corridor.push({ x: firstWp.x + pShift, y: bendY });
          }
          for (const wp of wps) corridor.push({ x: wp.x + pShift, y: wp.y });
          const lastWp = wps.at(-1)!;
          const endBendY = endPt.y - sign * 18;
          corridor.push({ x: lastWp.x + pShift, y: endBendY });
          corridor.push({ x: endPt.x, y: endBendY });
        } else {
          const exitedSide = Math.abs(startPt.x - scx) < 1 && Math.abs(startPt.y - scy) > 4;
          if (exitedSide) {
            corridor.push({ x: startPt.x, y: firstWp.y + pShift });
          } else {
            const bendX = startPt.x + sign * 18;
            corridor.push({ x: bendX, y: startPt.y });
            corridor.push({ x: bendX, y: firstWp.y + pShift });
          }
          for (const wp of wps) corridor.push({ x: wp.x, y: wp.y + pShift });
          const lastWp = wps.at(-1)!;
          const endBendX = endPt.x - sign * 18;
          corridor.push({ x: endBendX, y: lastWp.y + pShift });
          corridor.push({ x: endBendX, y: endPt.y });
        }
        corridor.push(endPt);
        points = simplifyPolyline(corridor, budget);
      } else {
        if (!isHoriz) {
          const exitedSide = Math.abs(startPt.y - scy) < 1 && Math.abs(startPt.x - scx) > 4;
          const forwardOk = isRev ? endPt.y < startPt.y - 6 : endPt.y > startPt.y + 6;
          if (exitedSide && forwardOk) {
            points = simplifyPolyline([startPt, { x: endPt.x, y: startPt.y }, endPt]);
          } else if (Math.abs(startPt.x - endPt.x) < 2 && pOff === 0 && forwardOk) {
            points = [startPt, endPt];
          } else if (forwardOk) {
            const midY = (startPt.y + endPt.y) / 2 + pOff * 8;
            if (Math.abs(pOff) > 0 && Math.abs(startPt.x - endPt.x) < 36) {
              const bowX = (startPt.x + endPt.x) / 2 + pOff * 54;
              const y1 = startPt.y + sign * 16;
              const y2 = endPt.y - sign * 16;
              points = simplifyPolyline([startPt, { x: startPt.x, y: y1 }, { x: bowX, y: y1 }, { x: bowX, y: y2 }, { x: endPt.x, y: y2 }, endPt]);
            } else {
              points = simplifyPolyline([startPt, { x: startPt.x, y: midY }, { x: endPt.x, y: midY }, endPt]);
            }
          } else {
            const laneX =
              startPt.x < endPt.x
                ? Math.max(sb.x + sb.width, db.x + db.width) + 28
                : Math.min(sb.x, db.x) - 28;
            const sSide = shapeBoundaryPoint(sb, src.shape, decisionStyle, { x: laneX, y: scy });
            const dSide = shapeBoundaryPoint(db, dst.shape, decisionStyle, { x: laneX, y: dcy });
            points = simplifyPolyline([sSide, { x: laneX, y: sSide.y }, { x: laneX, y: dSide.y }, dSide]);
          }
        } else {
          const exitedSide = Math.abs(startPt.x - scx) < 1 && Math.abs(startPt.y - scy) > 4;
          const forwardOk = isRev ? endPt.x < startPt.x - 6 : endPt.x > startPt.x + 6;
          if (exitedSide && forwardOk) {
            points = simplifyPolyline([startPt, { x: startPt.x, y: endPt.y }, endPt]);
          } else if (Math.abs(startPt.y - endPt.y) < 2 && pOff === 0 && forwardOk) {
            points = [startPt, endPt];
          } else if (forwardOk) {
            const midX = (startPt.x + endPt.x) / 2 + pOff * 8;
            if (Math.abs(pOff) > 0 && Math.abs(startPt.y - endPt.y) < 30) {
              const bowY = (startPt.y + endPt.y) / 2 + pOff * 42;
              const x1 = startPt.x + sign * 16;
              const x2 = endPt.x - sign * 16;
              points = simplifyPolyline([startPt, { x: x1, y: startPt.y }, { x: x1, y: bowY }, { x: x2, y: bowY }, { x: x2, y: endPt.y }, endPt]);
            } else {
              points = simplifyPolyline([startPt, { x: midX, y: startPt.y }, { x: midX, y: endPt.y }, endPt]);
            }
          } else {
            const laneY = Math.max(sb.y + sb.height, db.y + db.height) + 28;
            const sSide = shapeBoundaryPoint(sb, src.shape, decisionStyle, { x: scx, y: laneY });
            const dSide = shapeBoundaryPoint(db, dst.shape, decisionStyle, { x: dcx, y: laneY });
            points = simplifyPolyline([sSide, { x: sSide.x, y: laneY }, { x: dSide.x, y: laneY }, dSide]);
          }
        }
      }

      if (polylineHitsObstacle(points) && points.length >= 2) {
        const sPt = points[0]!;
        const ePt = points.at(-1)!;
        if (!isHoriz) {
          const minY = Math.min(sPt.y, ePt.y);
          const maxY = Math.max(sPt.y, ePt.y);
          let minObsX = Infinity;
          let maxObsX = -Infinity;
          spend(budget, obstacles.length);
          for (const obs of obstacles) {
            if (obs.box.y + obs.box.height >= minY && obs.box.y <= maxY) {
              minObsX = Math.min(minObsX, obs.box.x);
              maxObsX = Math.max(maxObsX, obs.box.x + obs.box.width);
            }
          }
          if (Number.isFinite(minObsX)) {
            const leftDetour = minObsX - 24;
            const rightDetour = maxObsX + 24;
            const avgX = (sPt.x + ePt.x) / 2;
            const detourX = Math.abs(avgX - leftDetour) < Math.abs(avgX - rightDetour) ? leftDetour : rightDetour;
            const y1 = sPt.y + sign * 16;
            const y2 = ePt.y - sign * 16;
            const cand = simplifyPolyline([sPt, { x: sPt.x, y: y1 }, { x: detourX, y: y1 }, { x: detourX, y: y2 }, { x: ePt.x, y: y2 }, ePt]);
            if (!polylineHitsObstacle(cand)) points = cand;
          }
        } else {
          const minX = Math.min(sPt.x, ePt.x);
          const maxX = Math.max(sPt.x, ePt.x);
          let minObsY = Infinity;
          let maxObsY = -Infinity;
          spend(budget, obstacles.length);
          for (const obs of obstacles) {
            if (obs.box.x + obs.box.width >= minX && obs.box.x <= maxX) {
              minObsY = Math.min(minObsY, obs.box.y);
              maxObsY = Math.max(maxObsY, obs.box.y + obs.box.height);
            }
          }
          if (Number.isFinite(minObsY)) {
            const topDetour = minObsY - 24;
            const botDetour = maxObsY + 24;
            const avgY = (sPt.y + ePt.y) / 2;
            const detourY = Math.abs(avgY - topDetour) < Math.abs(avgY - botDetour) ? topDetour : botDetour;
            const x1 = sPt.x + sign * 16;
            const x2 = ePt.x - sign * 16;
            const cand = simplifyPolyline([sPt, { x: x1, y: sPt.y }, { x: x1, y: detourY }, { x: x2, y: detourY }, { x: x2, y: ePt.y }, ePt]);
            if (!polylineHitsObstacle(cand)) points = cand;
          }
        }
      }
    }

    if (polylineHitsObstacle(points)) {
      const boundaryFn = (isSrc: boolean, face: 0 | 1 | 2 | 3, coord: number): Point => {
        const ep = isSrc ? src : dst;
        const b = ep.box;
        const cx = b.x + b.width / 2;
        const cy = b.y + b.height / 2;
        const my = Math.min(6, b.height * 0.25);
        const mx = Math.min(6, b.width * 0.25);
        const cyClamped = Math.max(b.y + my, Math.min(b.y + b.height - my, coord));
        const cxClamped = Math.max(b.x + mx, Math.min(b.x + b.width - mx, coord));
        if (ep.shape === 'diamond' && decisionStyle === 'diamond') {
          if (face === 0) return { x: b.x + b.width, y: cy };
          if (face === 1) return { x: b.x, y: cy };
          if (face === 2) return { x: cx, y: b.y + b.height };
          return { x: cx, y: b.y };
        }
        if (usesPolygonBoundary(ep.shape)) {
          const aim =
            face === 0
              ? { x: b.x + b.width + 120, y: cyClamped }
              : face === 1
                ? { x: b.x - 120, y: cyClamped }
                : face === 2
                  ? { x: cxClamped, y: b.y + b.height + 120 }
                  : { x: cxClamped, y: b.y - 120 };
          return shapeBoundaryPoint(b, ep.shape, decisionStyle, aim);
        }
        if (face === 0) return { x: b.x + b.width, y: cyClamped };
        if (face === 1) return { x: b.x, y: cyClamped };
        if (face === 2) return { x: cxClamped, y: b.y + b.height };
        return { x: cxClamped, y: b.y };
      };
      const prefSrc = points[0] ?? { x: src.box.x + src.box.width / 2, y: src.box.y + src.box.height / 2 };
      const prefDst = points.at(-1) ?? { x: dst.box.x + dst.box.width / 2, y: dst.box.y + dst.box.height / 2 };
      const routed = isSelfLoop
        ? orthoRouter.routeSelfLoop(
            src.box, e.from, e.fromIsSubgraph, isHoriz, (selfLoopCount.get(e.from) ?? 1) - 1, boundaryFn
          )
        : orthoRouter.routeEdge(
            src.box, dst.box, e.from, e.fromIsSubgraph, e.to, e.toIsSubgraph,
            prefSrc, prefDst, isHoriz, isRev, isBack, boundaryFn
          );
      if (routed && routed.length >= 2) {
        points = routed;
        reroutedEdgeIndices.add(e.index);
      }
    }

    routedEdges.push({
      edge: e,
      points,
      isBackEdge: isBack,
      isSelfLoop,
      parallelOffset: pOff,
      label: null,
      tone: edgeTone,
      routing: e.curve ?? parsed.config.curve ?? null,
    });
  }

  // Place edge labels (and step-only badges) with collision avoidance.
  const occupied: RectBox[] = [];
  for (const ln of layoutNodes) {
    occupied.push({ x: ln.x, y: ln.y, width: ln.width, height: ln.height });
  }
  for (const ls of layoutSubgraphs) {
    if (ls.collapsed) {
      occupied.push({ x: ls.x, y: ls.y, width: ls.width, height: ls.height });
    } else if (ls.titleLines.length > 0) {
      const tw = Math.max(...ls.titleLines.map((l) => measureTextWidth(l, 11, true, budget))) + 24;
      occupied.push({ x: ls.x + 8, y: ls.y + 4, width: tw, height: ls.titleLines.length * 15 + 10 });
    }
  }

  const overlapsOccupied = (rect: RectBox, pad: number): boolean => {
    for (let k = 0; k < occupied.length; k++) {
      if (rectsOverlap(rect, occupied[k]!, pad)) {
        spend(budget, k + 1);
        return true;
      }
    }
    spend(budget, occupied.length + 1);
    return false;
  };

  spend(budget, routedEdges.length);
  for (const re of routedEdges) {
    if (re.edge.lineStyle === 'invisible' || re.points.length < 2) continue;
    const measured = measureEdgeLabel(re.edge.label, re.edge.isMarkdown, re.edge.step, autoWrap, budget);
    if (!measured) continue;
    const { width: lw, height: lh, lines, formattedLines, step } = measured;

    const candidates: Point[] = [];
    if (re.isSelfLoop && re.points.length >= 4) {
      const p1 = re.points[1]!;
      const p2 = re.points[2]!;
      const dir = effectiveDir(re.edge);
      if (dir === 'LR' || dir === 'RL') {
        candidates.push({ x: (p1.x + p2.x) / 2, y: p1.y + lh / 2 + 6 });
        candidates.push({ x: (p1.x + p2.x) / 2, y: p1.y });
      } else {
        candidates.push({ x: p1.x + lw / 2 + 8, y: (p1.y + p2.y) / 2 });
        candidates.push({ x: p1.x, y: (p1.y + p2.y) / 2 });
      }
    } else if (re.isBackEdge && !reroutedEdgeIndices.has(re.edge.index) && re.points.length >= 4) {
      const p1 = re.points[1]!;
      const p2 = re.points[2]!;
      for (const f of [0.5, 0.35, 0.65, 0.25, 0.75]) {
        candidates.push({ x: p1.x + (p2.x - p1.x) * f, y: p1.y + (p2.y - p1.y) * f });
      }
    } else if (re.isBackEdge && re.points.length >= 2) {
      let bestIdx = 0;
      let bestLen = -1;
      for (let i = 0; i < re.points.length - 1; i++) {
        const d = Math.hypot(re.points[i + 1]!.x - re.points[i]!.x, re.points[i + 1]!.y - re.points[i]!.y);
        if (d > bestLen) {
          bestLen = d;
          bestIdx = i;
        }
      }
      const p1 = re.points[bestIdx]!;
      const p2 = re.points[bestIdx + 1]!;
      for (const f of [0.5, 0.35, 0.65, 0.2, 0.8]) {
        candidates.push({ x: p1.x + (p2.x - p1.x) * f, y: p1.y + (p2.y - p1.y) * f });
      }
    } else {
      const fracs = [0.5, 0.42, 0.58, 0.33, 0.67, 0.25, 0.75, 0.18, 0.82];
      for (const f of fracs) {
        candidates.push(pointAtFraction(re.points, f, budget).point);
      }
      const mid = pointAtFraction(re.points, 0.5, budget);
      const nx = -mid.tangent.y;
      const ny = mid.tangent.x;
      for (const dist of [16, -16, 28, -28, 42, -42]) {
        candidates.push({ x: mid.point.x + nx * dist, y: mid.point.y + ny * dist });
      }
    }

    let chosen: Point = candidates[0]!;
    let placed = false;

    for (const c of candidates) {
      const rect: RectBox = { x: c.x - lw / 2, y: c.y - lh / 2, width: lw, height: lh };
      if (!overlapsOccupied(rect, 6)) {
        chosen = c;
        placed = true;
        break;
      }
    }

    if (!placed) {
      const base = candidates[0]!;
      outer: for (let r = 14; r <= 160; r += 12) {
        const offsets: ReadonlyArray<readonly [number, number]> = [
          [0, -r],
          [0, r],
          [r, 0],
          [-r, 0],
          [r, -r],
          [-r, -r],
          [r, r],
          [-r, r],
        ];
        for (const [dx, dy] of offsets) {
          const rect: RectBox = { x: base.x + dx - lw / 2, y: base.y + dy - lh / 2, width: lw, height: lh };
          if (!overlapsOccupied(rect, 5)) {
            chosen = { x: base.x + dx, y: base.y + dy };
            placed = true;
            break outer;
          }
        }
      }
    }

    if (!placed) {
      const base = candidates[0]!;
      const step = Math.max(18, Math.ceil(lh + 6));
      outerWide: for (let r = 160 + step; r <= 720; r += step) {
        const offsets: ReadonlyArray<readonly [number, number]> = [
          [0, -r], [0, r], [r, 0], [-r, 0], [r, -r], [-r, -r], [r, r], [-r, r],
        ];
        for (const [dx, dy] of offsets) {
          const rect: RectBox = { x: base.x + dx - lw / 2, y: base.y + dy - lh / 2, width: lw, height: lh };
          if (!overlapsOccupied(rect, 4)) {
            chosen = { x: base.x + dx, y: base.y + dy };
            placed = true;
            break outerWide;
          }
        }
      }
    }

    if (!placed) {
      let stripY = 0;
      for (let k = 0; k < occupied.length; k++) {
        const bottom = occupied[k]!.y + occupied[k]!.height;
        if (k === 0 || bottom > stripY) stripY = bottom;
      }
      spend(budget, occupied.length + 1);
      chosen = { x: candidates[0]!.x, y: stripY + 8 + lh / 2 };
    }

    re.label = { x: chosen.x, y: chosen.y, width: lw, height: lh, lines, formattedLines, step };
    occupied.push({ x: chosen.x - lw / 2, y: chosen.y - lh / 2, width: lw, height: lh });
  }

  // Final global bounding box normalization (plus optional front-matter title above the chart)
  let minX = Infinity;
  let minY = Infinity;
  let maxX = -Infinity;
  let maxY = -Infinity;

  const expand = (x1: number, y1: number, x2: number, y2: number): void => {
    minX = Math.min(minX, x1);
    minY = Math.min(minY, y1);
    maxX = Math.max(maxX, x2);
    maxY = Math.max(maxY, y2);
  };

  for (const ln of layoutNodes) expand(ln.x, ln.y, ln.x + ln.width, ln.y + ln.height);
  for (const ls of layoutSubgraphs) expand(ls.x, ls.y, ls.x + ls.width, ls.y + ls.height);
  for (const re of routedEdges) {
    if (re.edge.lineStyle === 'invisible') continue;
    spend(budget, re.points.length + 1);
    for (const pt of re.points) expand(pt.x - 10, pt.y - 10, pt.x + 10, pt.y + 10);
    if (re.label) {
      expand(
        re.label.x - re.label.width / 2,
        re.label.y - re.label.height / 2,
        re.label.x + re.label.width / 2,
        re.label.y + re.label.height / 2
      );
    }
  }

  if (!Number.isFinite(minX)) {
    minX = 0;
    minY = 0;
    maxX = 200;
    maxY = 100;
  }

  const contentW = maxX - minX;
  const titleLines = parsed.title ? wrapText(parsed.title, Math.max(320, contentW), 15, true, budget) : [];
  const titleW = titleLines.length ? Math.max(...titleLines.map((l) => measureTextWidth(l, 15, true, budget))) : 0;
  const titleBlockH = titleLines.length ? titleLines.length * TITLE_LINE_H + 16 : 0;

  const finalInnerW = Math.max(contentW, titleW);
  const centerExtraX = (finalInnerW - contentW) / 2;
  const shiftX = CANVAS_PAD - minX + centerExtraX;
  const shiftY = CANVAS_PAD + titleBlockH - minY;

  for (const ln of layoutNodes) {
    ln.x += shiftX;
    ln.y += shiftY;
    if (ln.textBox) {
      ln.textBox.x += shiftX;
      ln.textBox.y += shiftY;
    }
  }
  for (const ls of layoutSubgraphs) {
    ls.x += shiftX;
    ls.y += shiftY;
  }
  for (const re of routedEdges) {
    spend(budget, re.points.length + 1);
    for (const pt of re.points) {
      pt.x += shiftX;
      pt.y += shiftY;
    }
    if (re.label) {
      re.label.x += shiftX;
      re.label.y += shiftY;
    }
  }

  const totalWidth = Math.ceil(finalInnerW + CANVAS_PAD * 2);
  const totalHeight = Math.ceil(maxY - minY + titleBlockH + CANVAS_PAD * 2);

  return {
    direction: parsed.direction,
    title: parsed.title,
    titleLines,
    titleY: CANVAS_PAD + 14,
    configCurve: parsed.config.curve,
    width: totalWidth,
    height: totalHeight,
    nodes: layoutNodes,
    edges: routedEdges,
    subgraphs: layoutSubgraphs,
  };
}
