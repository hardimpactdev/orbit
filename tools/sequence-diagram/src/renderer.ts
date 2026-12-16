import { DEFAULT_ARROWHEAD_RADIUS, edgeHeadTrim, edgeTargetOutwardOffset, fmtArrow, renderEdgeHead } from './arrows.ts';
import { icon } from './icons.ts';
import { parseSequenceDiagram } from './parser.ts';
import type { ArrowHeadKind, EdgeHeadTarget } from './arrows.ts';
import type { DiagramRow, ParseLimits, RenderedDiagram, RenderedStep } from './types.ts';

export function esc(s: string): string {
  return String(s).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
}

// Mermaid shows these entities as their characters; decode them once so `esc` does not escape them twice.
export function decode(s: string): string {
  return s ? s.replace(/&lt;/g, '<').replace(/&gt;/g, '>').replace(/&amp;/g, '&') : s;
}

interface LayoutRow {
  row: DiagramRow;
  main: string;
  details: string[];
  h: number;
  y: number;
}

export function renderSequenceDiagramSvg(
  source: string,
  limits?: Partial<ParseLimits>
): RenderedDiagram {
  const { lanes, rows, frames, numbered, status } = parseSequenceDiagram(source, limits);

  const W = Math.max(900, lanes.length * 220);
  const P = 14;
  const LW = (W - 2 * P) / lanes.length;
  const idx = (id: string): number => lanes.findIndex((x) => x.id === id);
  const cx = (i: number): number => P + i * LW + LW / 2;
  const tone = (i: number): string => `var(--${lanes[i]!.tone})`;
  const tw = (s: string, px: number, mono?: boolean): number => s.length * px * (mono ? 0.6 : 0.56);

  // vertical layout
  let y = 112;
  const starts = [...frames].sort((a, b) => a.depth - b.depth);
  const pass = (i: number): void => {
    for (const f of frames) {
      if (f.end === i) {
        y += 4;
        f.y2 = y;
        y += 14;
      }
    }
    for (const f of frames) {
      for (const s of f.sections) {
        if (s.at === i) {
          s.y = y + 2;
          y += 30;
        }
      }
    }
    for (const f of starts) {
      if (f.start === i) {
        f.y1 = y;
        y += 32;
      }
    }
  };

  const laidOut: LayoutRow[] = rows.map((row, i) => {
    pass(i);
    const [main = '', ...details] = row.text.split('<br/>').map(decode);
    const h = (row.kind === 'msg' ? 40 : 42) + details.length * 12;
    const ry = y;
    y += h;
    return { row, main, details, h, y: ry };
  });
  pass(rows.length);

  const H = y + 20;
  const out: string[] = [
    `<rect class="canvas" width="${W}" height="${H}" rx="14"/><rect width="${W}" height="${H}" rx="14" fill="url(#dots)"/>`,
  ];

  // lanes, lifelines, cards
  lanes.forEach((ln, i) => {
    const x = P + i * LW;
    const c = tone(i);
    const cw = LW - 40;
    const cxr = x + 20 + cw;
    out.push(
      `<rect class="lane" x="${x + 10}" y="12" width="${LW - 20}" height="${H - 24}" rx="20"/>`,
      `<line class="life" x1="${cx(i)}" y1="84" x2="${cx(i)}" y2="${H - 22}"/>`,
      `<rect class="card" x="${x + 20}" y="28" width="${cw}" height="56" rx="10"/>`,
      `<rect class="chip" x="${x + 30}" y="42" width="28" height="28" rx="7"/>`,
      icon(ln.icon, x + 44, 56, ln.title, esc),
      `<text class="ttl" x="${x + 68}" y="52">${esc(ln.title)}</text>`,
      `<text class="sub" x="${x + 68}" y="69">${esc(ln.sub)}</text>`
    );
    if (ln.pill) {
      const t = ln.pill.toUpperCase();
      const w = tw(t, 9, false) + t.length * 0.6 + 16;
      out.push(
        `<rect x="${cxr - 12 - w}" y="19" width="${w}" height="18" rx="9" style="fill:color-mix(in srgb,${c} 16%,var(--card));stroke:color-mix(in srgb,${c} 50%,transparent)"/>`,
        `<text class="pill" x="${cxr - 12 - w / 2}" y="31.5" text-anchor="middle" style="fill:${c}">${esc(t)}</text>`
      );
    }
  });

  // activation bars: a call stays open on the receiver until its reply
  const open: Array<{ from: string; to: string; y: number }> = [];
  const bars: Array<{ lane: number; target: EdgeHeadTarget }> = [];
  laidOut.forEach(({ row: r, y: ry }) => {
    // An async message waits for no reply and a self-message stays on its own lane: neither opens or closes a bar.
    if (r.kind !== 'msg' || r.arrow.endsWith(')') || r.from === r.to) return;
    const ay = ry + 18;
    if (!r.arrow.startsWith('--')) {
      open.push({ from: r.from, to: r.to, y: ay });
    } else {
      // A reply closes the most recent matching call, even when calls nest.
      for (let k = open.length - 1; k >= 0; k--) {
        const o = open[k]!;
        if (o.from !== r.to || o.to !== r.from) continue;
        open.splice(k, 1);
        const i = idx(o.to);
        const bx = cx(i) - 5;
        const by = o.y - 8;
        const bh = ay - o.y + 16;
        bars.push({ lane: i, target: { box: { x: bx, y: by, width: 10, height: bh }, shape: 'rect' } });
        out.push(
          `<rect class="act" x="${bx}" y="${by}" width="10" height="${bh}" rx="3" style="fill:color-mix(in srgb,${tone(i)} 22%,var(--card));stroke:color-mix(in srgb,${tone(i)} 60%,transparent)"/>`
        );
        break;
      }
    }
  });

  // frames
  for (const f of frames) {
    const inside = rows
      .filter((_, ri) => ri >= f.start && ri < f.end)
      .flatMap((r) => (r.kind === 'msg' ? [idx(r.from), idx(r.to)] : r.lanes.map(idx)));
    const a = Math.min(...inside);
    const b = Math.max(...inside);
    const x1 = P + a * LW + 10;
    const x2 = P + (b + 1) * LW - 10;
    const fy1 = f.y1 ?? 0;
    const fy2 = f.y2 ?? fy1;
    out.push(`<rect class="frame" x="${x1}" y="${fy1}" width="${x2 - x1}" height="${fy2 - fy1}" rx="10"/>`);
    const tag = (yy: number, t: string, lbl: string): void => {
      const w = tw(t, 9.5) + t.length * 1;
      out.push(
        `<text class="ftag" x="${x1 + 12}" y="${yy + 19}">${t}</text><text class="flbl" x="${x1 + 20 + w}" y="${yy + 19}">${esc(lbl)}</text>`
      );
    };
    tag(fy1, f.type.toUpperCase(), f.label);
    for (const s of f.sections) {
      const sy = s.y ?? fy1;
      out.push(`<line class="frame" x1="${x1}" y1="${sy}" x2="${x2}" y2="${sy}"/>`);
      tag(sy, s.word.toUpperCase(), s.label);
    }
  }

  function pillWidth(text: string, n: string): number {
    return tw(text, 11) + (n ? 24 : 18);
  }

  // Small numbered circle on a block's left edge, centered vertically.
  function badge(x: number, yy: number, n: string, c: string): string {
    return (
      `<circle cx="${x}" cy="${yy}" r="6.5" style="fill:color-mix(in srgb,${c} 14%,var(--card));stroke:color-mix(in srgb,${c} 60%,transparent)"/>` +
      `<text class="num" x="${x}" y="${yy + 2.8}" text-anchor="middle" style="fill:${c}">${n}</text>`
    );
  }

  function pill(x: number, yy: number, text: string, n: string, c: string): string {
    const w = pillWidth(text, n);
    const tx = x + (n ? 3 : 0);
    return (
      `<rect x="${x - w / 2}" y="${yy - 10}" width="${w}" height="20" rx="10" class="epill" style="stroke:color-mix(in srgb,${c} 55%,transparent)"/>` +
      `<text class="elbl" x="${tx}" y="${yy + 3.8}" text-anchor="middle" style="fill:${c}">${esc(text)}</text>` +
      (n ? badge(x - w / 2, yy, n, c) : '')
    );
  }

  function drawDetails(lines: string[], x: number, y: number): void {
    lines.forEach((line, i) => {
      out.push(`<text class="mono" x="${x}" y="${y + 12 * i}" text-anchor="middle">${esc(line)}</text>`);
    });
  }

  function targetTipX(lane: number, targetY: number, dir: 1 | -1): number {
    const bar = bars.find(
      (b) => b.lane === lane && targetY >= b.target.box.y && targetY <= b.target.box.y + b.target.box.height
    );
    if (!bar) return cx(lane) - dir * 6;
    const rawX = cx(lane) - dir * (bar.target.box.width / 2);
    const offset = edgeTargetOutwardOffset(bar.target, { x: rawX, y: targetY }, { x: dir, y: 0 }, 'elevated');
    return rawX - dir * offset;
  }

  // rows
  laidOut.forEach(({ row: r, main, details, h, y: ry }, i) => {
    const n = numbered ? `${i + 1}` : '';
    out.push(`<g class="step" data-step="${i}">`);
    if (r.kind === 'msg') {
      const a = idx(r.from);
      const b = idx(r.to);
      const self = a === b;
      const dir: 1 | -1 = b < a ? -1 : 1;
      const fail = r.arrow.endsWith('x');
      const asyncMsg = r.arrow.endsWith(')');
      const ret = r.arrow.startsWith('--');
      const c = fail ? 'var(--red)' : tone(a);
      const ay = ry + 18;
      const headKind: ArrowHeadKind = fail ? 'cross' : asyncMsg ? 'open' : 'arrow';
      let mid: number;
      if (self) {
        // A message to the sender's own lane: a loop that leaves the lifeline and comes back below.
        const x0 = cx(a) + 6;
        const xr = x0 + 26;
        const w = pillWidth(main, n);
        const tipX = targetTipX(a, ay + 8, -1);
        const trim = edgeHeadTrim(headKind, { x: -1, y: 0 }, DEFAULT_ARROWHEAD_RADIUS);
        out.push(
          `<path class="edge loop${ret ? ' ret' : ''}" d="M${x0},${ay - 8} H${xr - 6} a6,6 0 0,1 6,6 v4 a6,6 0 0,1 -6,6 H${fmtArrow(tipX + trim)}" style="stroke:${c}"/>`
        );
        if (!ret) out.push(`<circle cx="${x0}" cy="${ay - 8}" r="2.6" style="fill:${c}"/>`);
        out.push(renderEdgeHead(headKind, { x: tipX, y: ay + 8 }, { x: tipX + 1, y: ay + 8 }, c, DEFAULT_ARROWHEAD_RADIUS));
        // The label sits right of the loop, pulled back inside the canvas when the lane is the last one.
        mid = Math.min(xr + 8 + w / 2, W - P - 6 - w / 2);
      } else {
        const x1 = cx(a) + dir * 6;
        const x2 = cx(b) - dir * 6;
        const tipX = targetTipX(b, ay, dir);
        const trim = edgeHeadTrim(headKind, { x: dir, y: 0 }, DEFAULT_ARROWHEAD_RADIUS);
        out.push(`<line class="edge${ret ? ' ret' : ''}" x1="${x1}" y1="${ay}" x2="${fmtArrow(tipX - dir * trim)}" y2="${ay}" style="stroke:${c}"/>`);
        if (!ret) out.push(`<circle cx="${x1}" cy="${ay}" r="2.6" style="fill:${c}"/>`);
        out.push(renderEdgeHead(headKind, { x: tipX, y: ay }, { x: tipX - dir, y: ay }, c, DEFAULT_ARROWHEAD_RADIUS));
        mid = (x1 + x2) / 2;
      }
      out.push(pill(mid, ay, main, n, c));
      drawDetails(details, mid, ay + 24);
    } else {
      const ls = r.lanes.map(idx);
      const c = tone(ls[0]!);
      const c0 = (cx(Math.min(...ls)) + cx(Math.max(...ls))) / 2;
      const w = details.reduce((width, line) => Math.max(width, tw(line, 10.5, true)), tw(main, 12)) + 28;
      const bx = Math.max(P + 6, Math.min(W - P - 6 - w, c0 - w / 2));
      const by = ry + 5;
      const bh = h - 10;
      out.push(
        `<rect class="note" x="${bx}" y="${by}" width="${w}" height="${bh}" rx="9"/>`,
        `<text class="lbl" x="${bx + w / 2}" y="${by + (details.length ? 19 : bh / 2 + 4)}" text-anchor="middle">${esc(main)}</text>`
      );
      if (n) out.push(badge(bx, by + bh / 2, n, c));
      drawDetails(details, bx + w / 2, by + 35);
    }
    out.push('</g>');
  });

  const steps: RenderedStep[] = laidOut.map(({ row: r, main, details }, i) => ({
    index: i,
    number: numbered ? i + 1 : null,
    kind: r.kind,
    main,
    detail: details.join('\n') || null,
    info: r.info ?? null,
    from: r.kind === 'msg' ? r.from : null,
    to: r.kind === 'msg' ? r.to : null,
    lanes: r.kind === 'note' ? r.lanes : null,
  }));

  const svg = `<svg viewBox="0 0 ${W} ${H}" role="img"><defs><pattern id="dots" width="18" height="18" patternUnits="userSpaceOnUse"><circle cx="1.5" cy="1.5" r="1" class="dot"/></pattern></defs>${out.join('')}</svg>`;
  return { svg, steps, width: W, height: H, lanes, status };
}
