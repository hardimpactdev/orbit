import type { LayoutNode, OrbitTone } from './flowchart-types.ts';

function fmt(n: number): string {
  return Number.isInteger(n) ? String(n) : n.toFixed(1).replace(/\.0$/, '');
}

export function toneVar(tone: OrbitTone): string {
  return `var(--${tone})`;
}

export function nodeFillStyle(tone: OrbitTone): string {
  if (tone === 'gray') return '';
  const c = toneVar(tone);
  return ` style="fill:color-mix(in srgb,${c} 11%,var(--card));stroke:color-mix(in srgb,${c} 58%,var(--border))"`;
}

function innerStrokeStyle(tone: OrbitTone): string {
  if (tone === 'gray') return '';
  return ` style="stroke:color-mix(in srgb,${toneVar(tone)} 58%,var(--border))"`;
}

function solidAccentFill(tone: OrbitTone): string {
  return tone !== 'gray' ? toneVar(tone) : 'var(--text)';
}

function docWavePath(x: number, y: number, w: number, h: number, topRightCut = 0): string {
  const r = Math.min(8, w * 0.12, h * 0.16);
  const waveBase = y + h - 5;
  const waveAmp = 5;
  const xMid = x + w / 2;
  const topRight =
    topRightCut > 0
      ? `H${fmt(x + w - topRightCut)} L${fmt(x + w)},${fmt(y + topRightCut)}`
      : `H${fmt(x + w - r)} Q${fmt(x + w)},${fmt(y)} ${fmt(x + w)},${fmt(y + r)}`;
  return (
    `M${fmt(x)},${fmt(y + r)} ` +
    `Q${fmt(x)},${fmt(y)} ${fmt(x + r)},${fmt(y)} ` +
    `${topRight} ` +
    `V${fmt(waveBase)} ` +
    `Q${fmt(x + w * 0.75)},${fmt(waveBase - waveAmp)} ${fmt(xMid)},${fmt(waveBase)} ` +
    `Q${fmt(x + w * 0.25)},${fmt(waveBase + waveAmp)} ${fmt(x)},${fmt(waveBase - 1)} Z`
  );
}

function buildBangPath(x: number, y: number, w: number, h: number): string {
  // Starburst tracing peaks along the outer box and valleys inset by fixed max depth,
  // guaranteeing the inner safe rectangle stays well outside any node textBox.
  const sx = Math.min(11, w * 0.09);
  const sy = Math.min(9, h * 0.14);
  const ix0 = x + sx;
  const ix1 = x + w - sx;
  const iy0 = y + sy;
  const iy1 = y + h - sy;
  const pts: [number, number][] = [];

  const topSteps = 3;
  pts.push([x + sx * 0.35, y + sy * 0.35]);
  for (let i = 0; i < topSteps; i++) {
    const vx = ix0 + ((ix1 - ix0) * (i + 0.5)) / topSteps;
    pts.push([vx, iy0]);
    if (i < topSteps - 1) {
      const px = ix0 + ((ix1 - ix0) * (i + 1)) / topSteps;
      pts.push([px, y]);
    }
  }
  pts.push([x + w - sx * 0.35, y + sy * 0.35]);

  const sideSteps = 2;
  for (let i = 0; i < sideSteps; i++) {
    const vy = iy0 + ((iy1 - iy0) * (i + 0.5)) / sideSteps;
    pts.push([ix1, vy]);
    if (i < sideSteps - 1) {
      const py = iy0 + ((iy1 - iy0) * (i + 1)) / sideSteps;
      pts.push([x + w, py]);
    }
  }
  pts.push([x + w - sx * 0.35, y + h - sy * 0.35]);

  for (let i = topSteps - 1; i >= 0; i--) {
    const vx = ix0 + ((ix1 - ix0) * (i + 0.5)) / topSteps;
    pts.push([vx, iy1]);
    if (i > 0) {
      const px = ix0 + ((ix1 - ix0) * i) / topSteps;
      pts.push([px, y + h]);
    }
  }
  pts.push([x + sx * 0.35, y + h - sy * 0.35]);

  for (let i = sideSteps - 1; i >= 0; i--) {
    const vy = iy0 + ((iy1 - iy0) * (i + 0.5)) / sideSteps;
    pts.push([ix0, vy]);
    if (i > 0) {
      const py = iy0 + ((iy1 - iy0) * i) / sideSteps;
      pts.push([x, py]);
    }
  }

  return pts.map(([px, py]) => `${fmt(px)},${fmt(py)}`).join(' ');
}

function buildCloudPath(x: number, y: number, w: number, h: number): string {
  // Smooth multi-lobe cloud around an inset inner perimeter so wide/tall labels never clip.
  const sx = Math.min(14, w * 0.12);
  const topDip = Math.min(13, h * 0.2);
  const botDip = Math.min(7, h * 0.12);
  const x0 = x + sx;
  const x1 = x + w - sx;
  const yTop = y + topDip;
  const yBot = y + h - botDip;
  const iw = x1 - x0;
  const cy = y + h / 2;

  return (
    `M${fmt(x0)},${fmt(yTop)} ` +
    // Top 3 soft bumps
    `C${fmt(x0 + iw * 0.04)},${fmt(y - 1)} ${fmt(x0 + iw * 0.28)},${fmt(y - 1)} ${fmt(x0 + iw * 0.34)},${fmt(yTop - 3)} ` +
    `C${fmt(x0 + iw * 0.42)},${fmt(y - 3)} ${fmt(x0 + iw * 0.62)},${fmt(y - 3)} ${fmt(x0 + iw * 0.7)},${fmt(yTop - 2)} ` +
    `C${fmt(x0 + iw * 0.78)},${fmt(y)} ${fmt(x1 - iw * 0.02)},${fmt(y + 2)} ${fmt(x1)},${fmt(yTop + 2)} ` +
    // Right rounded lobe
    `C${fmt(x + w + 2)},${fmt(yTop + 4)} ${fmt(x + w + 2)},${fmt(yBot - 2)} ${fmt(x1)},${fmt(yBot)} ` +
    // Bottom 2 gentle lobes
    `C${fmt(x1 - iw * 0.08)},${fmt(y + h + 1)} ${fmt(x0 + iw * 0.56)},${fmt(y + h + 1)} ${fmt(x0 + iw * 0.5)},${fmt(yBot + 1)} ` +
    `C${fmt(x0 + iw * 0.42)},${fmt(y + h + 1)} ${fmt(x0 + iw * 0.08)},${fmt(y + h + 1)} ${fmt(x0)},${fmt(yBot)} ` +
    // Left rounded lobe
    `C${fmt(x - 2)},${fmt(yBot - 2)} ${fmt(x - 2)},${fmt(cy - 10)} ${fmt(x0)},${fmt(yTop)} Z`
  );
}

function buildCurlyBrace(bx: number, y: number, h: number, side: 'left' | 'right'): string {
  const dir = side === 'left' ? 1 : -1;
  const tipX = side === 'left' ? bx : bx;
  const armX = bx + dir * 9;
  const midX = bx + dir * 5;
  const cy = y + h / 2;
  const r = Math.min(7, h * 0.18);
  return (
    `M${fmt(armX)},${fmt(y + 1)} ` +
    `Q${fmt(midX)},${fmt(y + 1)} ${fmt(midX)},${fmt(y + r + 1)} ` +
    `V${fmt(cy - r)} ` +
    `Q${fmt(midX)},${fmt(cy)} ${fmt(tipX)},${fmt(cy)} ` +
    `Q${fmt(midX)},${fmt(cy)} ${fmt(midX)},${fmt(cy + r)} ` +
    `V${fmt(y + h - r - 1)} ` +
    `Q${fmt(midX)},${fmt(y + h - 1)} ${fmt(armX)},${fmt(y + h - 1)}`
  );
}

function renderIconPlaceholderGlyph(cx: number, cy: number, size: number, strokeCol: string): string {
  // Neutral geometric placeholder glyph (no external icon fonts or packs).
  const half = Math.max(7, Math.min(18, size * 0.34));
  const gap = Math.max(2, half * 0.24);
  const cell = (half * 2 - gap) / 2;
  const x0 = cx - half;
  const y0 = cy - half;
  return (
    `<g class="fc-placeholder-glyph" style="stroke:${strokeCol}">` +
    `<rect x="${fmt(x0)}" y="${fmt(y0)}" width="${fmt(cell)}" height="${fmt(cell)}" rx="2"/>` +
    `<rect x="${fmt(x0 + cell + gap)}" y="${fmt(y0)}" width="${fmt(cell)}" height="${fmt(cell)}" rx="2"/>` +
    `<rect x="${fmt(x0)}" y="${fmt(y0 + cell + gap)}" width="${fmt(cell)}" height="${fmt(cell)}" rx="2"/>` +
    `<circle cx="${fmt(x0 + cell + gap + cell / 2)}" cy="${fmt(y0 + cell + gap + cell / 2)}" r="${fmt(cell / 2)}"/>` +
    `</g>`
  );
}

export function renderInlineIconBadge(x: number, cy: number, tone: OrbitTone): string {
  const strokeCol = tone !== 'gray' ? toneVar(tone) : 'var(--muted)';
  return renderIconPlaceholderGlyph(x, cy, 14, strokeCol);
}

export function renderNodeShape(ln: LayoutNode): string {
  const { x, y, width: w, height: h, node, tone, decisionKind, lines } = ln;
  const cx = x + w / 2;
  const cy = y + h / 2;
  const style = nodeFillStyle(tone);
  const innerStyle = innerStrokeStyle(tone);
  const shapeClass = `fc-shape${tone !== 'gray' ? ' fc-toned' : ''}`;

  // Classic decision variants
  if (decisionKind === 'card') {
    const accent = tone === 'gray' ? 'var(--amber)' : toneVar(tone);
    const pillW = 76;
    const pillH = 16;
    const pillX = cx - pillW / 2;
    const pillY = y + 7;
    const gx = pillX + 10;
    const gy = pillY + pillH / 2;
    return (
      `<rect class="${shapeClass}" x="${fmt(x)}" y="${fmt(y)}" width="${fmt(w)}" height="${fmt(h)}" rx="10"${style}/>` +
      `<rect class="fc-dpill" x="${fmt(pillX)}" y="${fmt(pillY)}" width="${pillW}" height="${pillH}" rx="8" style="fill:color-mix(in srgb,${accent} 16%,var(--card));stroke:color-mix(in srgb,${accent} 50%,transparent)"/>` +
      `<path class="fc-dglyph" d="M${fmt(gx)},${fmt(gy - 4)} L${fmt(gx + 4)},${fmt(gy)} L${fmt(gx)},${fmt(gy + 4)} L${fmt(gx - 4)},${fmt(gy)} Z" style="stroke:${accent};fill:color-mix(in srgb,${accent} 24%,transparent)"/>` +
      `<text class="fc-dtag" x="${fmt(pillX + 45)}" y="${fmt(pillY + 11)}" text-anchor="middle" style="fill:${accent}">DECISION</text>`
    );
  }

  if (decisionKind === 'diamond') {
    const pts = `${fmt(cx)},${fmt(y)} ${fmt(x + w)},${fmt(cy)} ${fmt(cx)},${fmt(y + h)} ${fmt(x)},${fmt(cy)}`;
    return `<polygon class="${shapeClass}" points="${pts}"${style}/>`;
  }

  switch (node.shape) {
    // --- 14 classic shapes (shared with corresponding v11+ short names) ---
    case 'rounded':
      return `<rect class="${shapeClass}" x="${fmt(x)}" y="${fmt(y)}" width="${fmt(w)}" height="${fmt(h)}" rx="14"${style}/>`;
    case 'stadium':
      return `<rect class="${shapeClass}" x="${fmt(x)}" y="${fmt(y)}" width="${fmt(w)}" height="${fmt(h)}" rx="${fmt(h / 2)}"${style}/>`;
    case 'subroutine': {
      const inset = 10;
      return (
        `<rect class="${shapeClass}" x="${fmt(x)}" y="${fmt(y)}" width="${fmt(w)}" height="${fmt(h)}" rx="7"${style}/>` +
        `<line class="fc-inner" x1="${fmt(x + inset)}" y1="${fmt(y)}" x2="${fmt(x + inset)}" y2="${fmt(y + h)}"${innerStyle}/>` +
        `<line class="fc-inner" x1="${fmt(x + w - inset)}" y1="${fmt(y)}" x2="${fmt(x + w - inset)}" y2="${fmt(y + h)}"${innerStyle}/>`
      );
    }
    case 'cylinder': {
      const rx = w / 2;
      const ry = Math.min(10, h * 0.17);
      const topY = y + ry;
      const botY = y + h - ry;
      const d =
        `M${fmt(x)},${fmt(topY)} ` +
        `A${fmt(rx)},${fmt(ry)} 0 0,1 ${fmt(x + w)},${fmt(topY)} ` +
        `V${fmt(botY)} ` +
        `A${fmt(rx)},${fmt(ry)} 0 0,1 ${fmt(x)},${fmt(botY)} Z`;
      return (
        `<path class="${shapeClass}" d="${d}"${style}/>` +
        `<path class="fc-inner" d="M${fmt(x)},${fmt(topY)} A${fmt(rx)},${fmt(ry)} 0 0,0 ${fmt(x + w)},${fmt(topY)}"${innerStyle}/>`
      );
    }
    case 'circle':
      return `<circle class="${shapeClass}" cx="${fmt(cx)}" cy="${fmt(cy)}" r="${fmt(w / 2)}"${style}/>`;
    case 'double-circle': {
      const r = w / 2;
      return (
        `<circle class="${shapeClass}" cx="${fmt(cx)}" cy="${fmt(cy)}" r="${fmt(r)}"${style}/>` +
        `<circle class="fc-inner" cx="${fmt(cx)}" cy="${fmt(cy)}" r="${fmt(Math.max(4, r - 5))}"${innerStyle}/>`
      );
    }
    case 'hexagon': {
      const cut = Math.min(16, h * 0.36);
      const pts = [
        `${fmt(x + cut)},${fmt(y)}`,
        `${fmt(x + w - cut)},${fmt(y)}`,
        `${fmt(x + w)},${fmt(cy)}`,
        `${fmt(x + w - cut)},${fmt(y + h)}`,
        `${fmt(x + cut)},${fmt(y + h)}`,
        `${fmt(x)},${fmt(cy)}`,
      ].join(' ');
      return `<polygon class="${shapeClass}" points="${pts}"${style}/>`;
    }
    case 'parallelogram': {
      const sk = Math.min(15, w * 0.16);
      const pts = `${fmt(x + sk)},${fmt(y)} ${fmt(x + w)},${fmt(y)} ${fmt(x + w - sk)},${fmt(y + h)} ${fmt(x)},${fmt(y + h)}`;
      return `<polygon class="${shapeClass}" points="${pts}"${style}/>`;
    }
    case 'parallelogram-alt': {
      const sk = Math.min(15, w * 0.16);
      const pts = `${fmt(x)},${fmt(y)} ${fmt(x + w - sk)},${fmt(y)} ${fmt(x + w)},${fmt(y + h)} ${fmt(x + sk)},${fmt(y + h)}`;
      return `<polygon class="${shapeClass}" points="${pts}"${style}/>`;
    }
    case 'trapezoid': {
      const sk = Math.min(15, w * 0.16);
      const pts = `${fmt(x + sk)},${fmt(y)} ${fmt(x + w - sk)},${fmt(y)} ${fmt(x + w)},${fmt(y + h)} ${fmt(x)},${fmt(y + h)}`;
      return `<polygon class="${shapeClass}" points="${pts}"${style}/>`;
    }
    case 'trapezoid-alt': {
      const sk = Math.min(15, w * 0.16);
      const pts = `${fmt(x)},${fmt(y)} ${fmt(x + w)},${fmt(y)} ${fmt(x + w - sk)},${fmt(y + h)} ${fmt(x + sk)},${fmt(y + h)}`;
      return `<polygon class="${shapeClass}" points="${pts}"${style}/>`;
    }
    case 'asymmetric': {
      const notch = Math.min(14, w * 0.16);
      const pts = `${fmt(x)},${fmt(y)} ${fmt(x + w)},${fmt(y)} ${fmt(x + w)},${fmt(y + h)} ${fmt(x)},${fmt(y + h)} ${fmt(x + notch)},${fmt(cy)}`;
      return `<polygon class="${shapeClass}" points="${pts}"${style}/>`;
    }

    // --- Classic ellipse (-text-) ---
    case 'ellipse':
      return `<ellipse class="${shapeClass}" cx="${fmt(cx)}" cy="${fmt(cy)}" rx="${fmt(w / 2)}" ry="${fmt(h / 2)}"${style}/>`;

    // --- 39 Mermaid v11.3+ named shapes ---
    case 'bang':
      return `<polygon class="${shapeClass}" points="${buildBangPath(x, y, w, h)}"${style}/>`;

    case 'cloud':
      return `<path class="${shapeClass}" d="${buildCloudPath(x, y, w, h)}"${style}/>`;

    case 'browser': {
      const barY = y + 18;
      const dotY = y + 9;
      return (
        `<rect class="${shapeClass}" x="${fmt(x)}" y="${fmt(y)}" width="${fmt(w)}" height="${fmt(h)}" rx="10"${style}/>` +
        `<line class="fc-inner" x1="${fmt(x)}" y1="${fmt(barY)}" x2="${fmt(x + w)}" y2="${fmt(barY)}"${innerStyle}/>` +
        `<circle class="fc-win-dot" cx="${fmt(x + 12)}" cy="${fmt(dotY)}" r="2.2"/>` +
        `<circle class="fc-win-dot" cx="${fmt(x + 20)}" cy="${fmt(dotY)}" r="2.2"/>` +
        `<circle class="fc-win-dot" cx="${fmt(x + 28)}" cy="${fmt(dotY)}" r="2.2"/>`
      );
    }

    case 'console': {
      const barY = y + 18;
      return (
        `<rect class="${shapeClass}" x="${fmt(x)}" y="${fmt(y)}" width="${fmt(w)}" height="${fmt(h)}" rx="10"${style}/>` +
        `<line class="fc-inner" x1="${fmt(x)}" y1="${fmt(barY)}" x2="${fmt(x + w)}" y2="${fmt(barY)}"${innerStyle}/>` +
        `<path class="fc-inner" d="M${fmt(x + 10)},${fmt(y + 6)} L${fmt(x + 14.5)},${fmt(y + 9.5)} L${fmt(x + 10)},${fmt(y + 13)} M${fmt(x + 17)},${fmt(y + 13)} H${fmt(x + 23)}"${innerStyle}/>`
      );
    }

    case 'bucket': {
      const rxTop = w / 2;
      const ry = Math.min(9, h * 0.16);
      const inset = Math.min(11, w * 0.1);
      const rxBot = Math.max(8, w / 2 - inset);
      const ryBot = ry * 0.85;
      const topY = y + ry;
      const botY = y + h - ryBot;
      const d =
        `M${fmt(x)},${fmt(topY)} ` +
        `A${fmt(rxTop)},${fmt(ry)} 0 0,1 ${fmt(x + w)},${fmt(topY)} ` +
        `L${fmt(x + w - inset)},${fmt(botY)} ` +
        `A${fmt(rxBot)},${fmt(ryBot)} 0 0,1 ${fmt(x + inset)},${fmt(botY)} Z`;
      return (
        `<path class="${shapeClass}" d="${d}"${style}/>` +
        `<path class="fc-inner" d="M${fmt(x)},${fmt(topY)} A${fmt(rxTop)},${fmt(ry)} 0 0,0 ${fmt(x + w)},${fmt(topY)}"${innerStyle}/>`
      );
    }

    case 'notch-rect': {
      const c = Math.min(12, h * 0.28);
      const r = 8;
      const d =
        `M${fmt(x + c)},${fmt(y)} ` +
        `H${fmt(x + w - r)} Q${fmt(x + w)},${fmt(y)} ${fmt(x + w)},${fmt(y + r)} ` +
        `V${fmt(y + h - r)} Q${fmt(x + w)},${fmt(y + h)} ${fmt(x + w - r)},${fmt(y + h)} ` +
        `H${fmt(x + r)} Q${fmt(x)},${fmt(y + h)} ${fmt(x)},${fmt(y + h - r)} ` +
        `V${fmt(y + c)} Z`;
      return `<path class="${shapeClass}" d="${d}"${style}/>`;
    }

    case 'notch-pent': {
      const c = Math.min(12, h * 0.28);
      const r = 8;
      const d =
        `M${fmt(x + c)},${fmt(y)} ` +
        `H${fmt(x + w - c)} ` +
        `L${fmt(x + w)},${fmt(y + c)} ` +
        `V${fmt(y + h - r)} Q${fmt(x + w)},${fmt(y + h)} ${fmt(x + w - r)},${fmt(y + h)} ` +
        `H${fmt(x + r)} Q${fmt(x)},${fmt(y + h)} ${fmt(x)},${fmt(y + h - r)} ` +
        `V${fmt(y + c)} Z`;
      return `<path class="${shapeClass}" d="${d}"${style}/>`;
    }

    case 'tag-rect': {
      const r = 8;
      const tag = Math.min(12, h * 0.28);
      const d =
        `M${fmt(x + r)},${fmt(y)} ` +
        `H${fmt(x + w - r)} Q${fmt(x + w)},${fmt(y)} ${fmt(x + w)},${fmt(y + r)} ` +
        `V${fmt(y + h)} ` +
        `H${fmt(x + r)} Q${fmt(x)},${fmt(y + h)} ${fmt(x)},${fmt(y + h - r)} ` +
        `V${fmt(y + r)} Q${fmt(x)},${fmt(y)} ${fmt(x + r)},${fmt(y)} Z`;
      return (
        `<path class="${shapeClass}" d="${d}"${style}/>` +
        `<line class="fc-inner" x1="${fmt(x + w - tag)}" y1="${fmt(y + h)}" x2="${fmt(x + w)}" y2="${fmt(y + h - tag)}"${innerStyle}/>`
      );
    }

    case 'lin-cyl': {
      const rx = w / 2;
      const ry = Math.min(8, h * 0.13);
      const topY = y + ry;
      const botY = y + h - ry;
      const d =
        `M${fmt(x)},${fmt(topY)} ` +
        `A${fmt(rx)},${fmt(ry)} 0 0,1 ${fmt(x + w)},${fmt(topY)} ` +
        `V${fmt(botY)} ` +
        `A${fmt(rx)},${fmt(ry)} 0 0,1 ${fmt(x)},${fmt(botY)} Z`;
      const arc = (ay: number): string =>
        `<path class="fc-inner" d="M${fmt(x)},${fmt(ay)} A${fmt(rx)},${fmt(ry)} 0 0,0 ${fmt(x + w)},${fmt(ay)}"${innerStyle}/>`;
      return `<path class="${shapeClass}" d="${d}"${style}/>${arc(topY)}${arc(topY + 4)}${arc(topY + 8)}`;
    }

    case 'h-cyl': {
      const rx = Math.min(10, w * 0.1);
      const ry = h / 2;
      const leftX = x + rx;
      const rightX = x + w - rx;
      const d =
        `M${fmt(leftX)},${fmt(y)} ` +
        `H${fmt(rightX)} ` +
        `A${fmt(rx)},${fmt(ry)} 0 0,1 ${fmt(rightX)},${fmt(y + h)} ` +
        `H${fmt(leftX)} ` +
        `A${fmt(rx)},${fmt(ry)} 0 0,1 ${fmt(leftX)},${fmt(y)} Z`;
      return (
        `<path class="${shapeClass}" d="${d}"${style}/>` +
        `<path class="fc-inner" d="M${fmt(rightX)},${fmt(y)} A${fmt(rx)},${fmt(ry)} 0 0,0 ${fmt(rightX)},${fmt(y + h)}"${innerStyle}/>`
      );
    }

    case 'delay': {
      const r = h / 2;
      const straight = Math.max(x + 8, x + w - r);
      const lc = 4;
      const d =
        `M${fmt(x + lc)},${fmt(y)} ` +
        `H${fmt(straight)} ` +
        `A${fmt(r)},${fmt(r)} 0 0,1 ${fmt(straight)},${fmt(y + h)} ` +
        `H${fmt(x + lc)} Q${fmt(x)},${fmt(y + h)} ${fmt(x)},${fmt(y + h - lc)} ` +
        `V${fmt(y + lc)} Q${fmt(x)},${fmt(y)} ${fmt(x + lc)},${fmt(y)} Z`;
      return `<path class="${shapeClass}" d="${d}"${style}/>`;
    }

    case 'curv-trap': {
      const cut = Math.min(16, w * 0.14);
      const curve = Math.min(14, w * 0.12);
      const d =
        `M${fmt(x + cut)},${fmt(y)} ` +
        `H${fmt(x + w - curve)} ` +
        `Q${fmt(x + w + curve * 0.4)},${fmt(cy)} ${fmt(x + w - curve)},${fmt(y + h)} ` +
        `H${fmt(x + cut)} ` +
        `L${fmt(x)},${fmt(cy)} Z`;
      return `<path class="${shapeClass}" d="${d}"${style}/>`;
    }

    case 'bow-rect': {
      const bow = Math.min(11, w * 0.1);
      const d =
        `M${fmt(x)},${fmt(y)} ` +
        `H${fmt(x + w)} ` +
        `Q${fmt(x + w - bow * 2)},${fmt(cy)} ${fmt(x + w)},${fmt(y + h)} ` +
        `H${fmt(x)} ` +
        `Q${fmt(x + bow * 2)},${fmt(cy)} ${fmt(x)},${fmt(y)} Z`;
      return `<path class="${shapeClass}" d="${d}"${style}/>`;
    }

    case 'div-rect': {
      const barY = y + 13;
      return (
        `<rect class="${shapeClass}" x="${fmt(x)}" y="${fmt(y)}" width="${fmt(w)}" height="${fmt(h)}" rx="10"${style}/>` +
        `<line class="fc-inner" x1="${fmt(x)}" y1="${fmt(barY)}" x2="${fmt(x + w)}" y2="${fmt(barY)}"${innerStyle}/>`
      );
    }

    case 'win-pane': {
      const barY = y + 13;
      const barX = x + 12;
      return (
        `<rect class="${shapeClass}" x="${fmt(x)}" y="${fmt(y)}" width="${fmt(w)}" height="${fmt(h)}" rx="10"${style}/>` +
        `<line class="fc-inner" x1="${fmt(x)}" y1="${fmt(barY)}" x2="${fmt(x + w)}" y2="${fmt(barY)}"${innerStyle}/>` +
        `<line class="fc-inner" x1="${fmt(barX)}" y1="${fmt(y)}" x2="${fmt(barX)}" y2="${fmt(y + h)}"${innerStyle}/>`
      );
    }

    case 'lin-rect': {
      const barX = x + 11;
      return (
        `<rect class="${shapeClass}" x="${fmt(x)}" y="${fmt(y)}" width="${fmt(w)}" height="${fmt(h)}" rx="10"${style}/>` +
        `<line class="fc-inner" x1="${fmt(barX)}" y1="${fmt(y)}" x2="${fmt(barX)}" y2="${fmt(y + h)}"${innerStyle}/>`
      );
    }

    case 'datastore': {
      const barX = x + 11;
      const fillOnly =
        tone !== 'gray'
          ? ` style="fill:color-mix(in srgb,${toneVar(tone)} 11%,var(--card));stroke:none"`
          : ' style="stroke:none"';
      const frame = `M${fmt(x + w)},${fmt(y)} H${fmt(x)} V${fmt(y + h)} H${fmt(x + w)}`;
      return (
        `<rect class="${shapeClass}" x="${fmt(x)}" y="${fmt(y)}" width="${fmt(w)}" height="${fmt(h)}"${fillOnly}/>` +
        `<path class="fc-open-frame" d="${frame}"${innerStyle}/>` +
        `<line class="fc-inner" x1="${fmt(barX)}" y1="${fmt(y)}" x2="${fmt(barX)}" y2="${fmt(y + h)}"${innerStyle}/>`
      );
    }

    case 'doc':
      return `<path class="${shapeClass}" d="${docWavePath(x, y, w, h)}"${style}/>`;

    case 'lin-doc': {
      const barX = x + 11;
      return (
        `<path class="${shapeClass}" d="${docWavePath(x, y, w, h)}"${style}/>` +
        `<line class="fc-inner" x1="${fmt(barX)}" y1="${fmt(y)}" x2="${fmt(barX)}" y2="${fmt(y + h - 4)}"${innerStyle}/>`
      );
    }

    case 'tag-doc': {
      const cut = 11;
      return (
        `<path class="${shapeClass}" d="${docWavePath(x, y, w, h, cut)}"${style}/>` +
        `<path class="fc-inner" d="M${fmt(x + w - cut)},${fmt(y)} V${fmt(y + cut)} H${fmt(x + w)}"${innerStyle}/>`
      );
    }

    case 'docs': {
      const sw = w - 10;
      const sh = h - 10;
      return (
        `<path class="${shapeClass}" d="${docWavePath(x + 10, y + 10, sw, sh)}"${style}/>` +
        `<path class="${shapeClass}" d="${docWavePath(x + 5, y + 5, sw, sh)}"${style}/>` +
        `<path class="${shapeClass}" d="${docWavePath(x, y, sw, sh)}"${style}/>`
      );
    }

    case 'st-rect': {
      const sw = w - 10;
      const sh = h - 10;
      return (
        `<rect class="${shapeClass}" x="${fmt(x + 10)}" y="${fmt(y + 10)}" width="${fmt(sw)}" height="${fmt(sh)}" rx="10"${style}/>` +
        `<rect class="${shapeClass}" x="${fmt(x + 5)}" y="${fmt(y + 5)}" width="${fmt(sw)}" height="${fmt(sh)}" rx="10"${style}/>` +
        `<rect class="${shapeClass}" x="${fmt(x)}" y="${fmt(y)}" width="${fmt(sw)}" height="${fmt(sh)}" rx="10"${style}/>`
      );
    }

    case 'flag': {
      const amp = 5;
      const topBase = y + 5;
      const botBase = y + h - 5;
      const d =
        `M${fmt(x)},${fmt(topBase)} ` +
        `Q${fmt(x + w * 0.25)},${fmt(topBase - amp)} ${fmt(cx)},${fmt(topBase)} ` +
        `Q${fmt(x + w * 0.75)},${fmt(topBase + amp)} ${fmt(x + w)},${fmt(topBase)} ` +
        `V${fmt(botBase)} ` +
        `Q${fmt(x + w * 0.75)},${fmt(botBase + amp)} ${fmt(cx)},${fmt(botBase)} ` +
        `Q${fmt(x + w * 0.25)},${fmt(botBase - amp)} ${fmt(x)},${fmt(botBase)} Z`;
      return `<path class="${shapeClass}" d="${d}"${style}/>`;
    }

    case 'sl-rect': {
      const drop = 11;
      const pts = `${fmt(x)},${fmt(y + drop)} ${fmt(x + w)},${fmt(y)} ${fmt(x + w)},${fmt(y + h)} ${fmt(x)},${fmt(y + h)}`;
      return `<polygon class="${shapeClass}" points="${pts}"${style}/>`;
    }

    case 'tri': {
      const pts = `${fmt(cx)},${fmt(y)} ${fmt(x + w)},${fmt(y + h)} ${fmt(x)},${fmt(y + h)}`;
      return `<polygon class="${shapeClass}" points="${pts}"${style}/>`;
    }

    case 'flip-tri': {
      const pts = `${fmt(x)},${fmt(y)} ${fmt(x + w)},${fmt(y)} ${fmt(cx)},${fmt(y + h)}`;
      return `<polygon class="${shapeClass}" points="${pts}"${style}/>`;
    }

    case 'folder': {
      const tabW = Math.min(44, w * 0.36);
      const tabH = 10;
      const r = 8;
      const d =
        `M${fmt(x)},${fmt(y + tabH)} ` +
        `V${fmt(y + 4)} Q${fmt(x)},${fmt(y)} ${fmt(x + 4)},${fmt(y)} ` +
        `H${fmt(x + tabW - 4)} Q${fmt(x + tabW)},${fmt(y)} ${fmt(x + tabW + 3)},${fmt(y + 4)} ` +
        `L${fmt(x + tabW + 7)},${fmt(y + tabH)} ` +
        `H${fmt(x + w - r)} Q${fmt(x + w)},${fmt(y + tabH)} ${fmt(x + w)},${fmt(y + tabH + r)} ` +
        `V${fmt(y + h - r)} Q${fmt(x + w)},${fmt(y + h)} ${fmt(x + w - r)},${fmt(y + h)} ` +
        `H${fmt(x + r)} Q${fmt(x)},${fmt(y + h)} ${fmt(x)},${fmt(y + h - r)} Z`;
      return `<path class="${shapeClass}" d="${d}"${style}/>`;
    }

    case 'person': {
      const headR = 10;
      const headCy = y + 11;
      const bodyY = y + 24;
      const bodyH = Math.max(24, h - 24);
      const topR = Math.min(14, bodyH * 0.38);
      const botR = 10;
      const bodyD =
        `M${fmt(x)},${fmt(bodyY + topR)} ` +
        `Q${fmt(x)},${fmt(bodyY)} ${fmt(x + topR)},${fmt(bodyY)} ` +
        `H${fmt(x + w - topR)} Q${fmt(x + w)},${fmt(bodyY)} ${fmt(x + w)},${fmt(bodyY + topR)} ` +
        `V${fmt(y + h - botR)} Q${fmt(x + w)},${fmt(y + h)} ${fmt(x + w - botR)},${fmt(y + h)} ` +
        `H${fmt(x + botR)} Q${fmt(x)},${fmt(y + h)} ${fmt(x)},${fmt(y + h - botR)} Z`;
      return (
        `<circle class="${shapeClass}" cx="${fmt(cx)}" cy="${fmt(headCy)}" r="${headR}"${style}/>` +
        `<path class="${shapeClass}" d="${bodyD}"${style}/>`
      );
    }

    case 'brace':
      return `<path class="fc-brace" d="${buildCurlyBrace(x + 1, y, h, 'left')}"${innerStyle}/>`;

    case 'brace-r':
      return `<path class="fc-brace" d="${buildCurlyBrace(x + w - 1, y, h, 'right')}"${innerStyle}/>`;

    case 'braces':
      return (
        `<path class="fc-brace" d="${buildCurlyBrace(x + 1, y, h, 'left')}"${innerStyle}/>` +
        `<path class="fc-brace" d="${buildCurlyBrace(x + w - 1, y, h, 'right')}"${innerStyle}/>`
      );

    case 'text':
      return '';

    // --- Symbolic marker shapes (symbol at top when labeled, centered when unlabeled) ---
    case 'sm-circ': {
      const symCy = lines.length === 0 ? cy : y + 8 + 15;
      return `<circle class="${shapeClass}" cx="${fmt(cx)}" cy="${fmt(symCy)}" r="13"${style}/>`;
    }

    case 'f-circ': {
      const symCy = lines.length === 0 ? cy : y + 8 + 15;
      const fillCol = solidAccentFill(tone);
      return `<circle class="${shapeClass} fc-solid-marker" cx="${fmt(cx)}" cy="${fmt(symCy)}" r="13" style="fill:${fillCol};stroke:${fillCol}"/>`;
    }

    case 'fr-circ': {
      const symCy = lines.length === 0 ? cy : y + 8 + 15;
      const fillCol = solidAccentFill(tone);
      return (
        `<circle class="${shapeClass}" cx="${fmt(cx)}" cy="${fmt(symCy)}" r="14"${style}/>` +
        `<circle class="fc-marker-core" cx="${fmt(cx)}" cy="${fmt(symCy)}" r="7.5" style="fill:${fillCol}"/>`
      );
    }

    case 'cross-circ': {
      const symCy = lines.length === 0 ? cy : y + 8 + 15;
      const r = 14;
      const d = r * 0.68;
      return (
        `<circle class="${shapeClass}" cx="${fmt(cx)}" cy="${fmt(symCy)}" r="${r}"${style}/>` +
        `<path class="fc-inner" d="M${fmt(cx - d)},${fmt(symCy - d)} L${fmt(cx + d)},${fmt(symCy + d)} M${fmt(cx + d)},${fmt(symCy - d)} L${fmt(cx - d)},${fmt(symCy + d)}"${innerStyle}/>`
      );
    }

    case 'fork': {
      const barH = 10;
      const barW = lines.length === 0 ? Math.max(24, w - 8) : Math.max(76, w - 24);
      const barX = cx - barW / 2;
      const barY = lines.length === 0 ? cy - barH / 2 : y + 8 + 1;
      const fillCol = solidAccentFill(tone);
      return `<rect class="${shapeClass} fc-solid-marker" x="${fmt(barX)}" y="${fmt(barY)}" width="${fmt(barW)}" height="${barH}" rx="5" style="fill:${fillCol};stroke:${fillCol}"/>`;
    }

    case 'hourglass': {
      const symCy = lines.length === 0 ? cy : y + 8 + 17;
      const hw = 18;
      const hh = 15;
      const pts = [
        `${fmt(cx - hw)},${fmt(symCy - hh)}`,
        `${fmt(cx + hw)},${fmt(symCy - hh)}`,
        `${fmt(cx)},${fmt(symCy)}`,
        `${fmt(cx + hw)},${fmt(symCy + hh)}`,
        `${fmt(cx - hw)},${fmt(symCy + hh)}`,
        `${fmt(cx)},${fmt(symCy)}`,
      ].join(' ');
      return `<polygon class="${shapeClass}" points="${pts}"${style}/>`;
    }

    case 'bolt': {
      const symCy = lines.length === 0 ? cy : y + 8 + 17;
      const pts = [
        `${fmt(cx + 2)},${fmt(symCy - 16)}`,
        `${fmt(cx - 12)},${fmt(symCy + 2)}`,
        `${fmt(cx - 1)},${fmt(symCy + 2)}`,
        `${fmt(cx - 5)},${fmt(symCy + 16)}`,
        `${fmt(cx + 12)},${fmt(symCy - 3)}`,
        `${fmt(cx + 1)},${fmt(symCy - 3)}`,
      ].join(' ');
      return `<polygon class="${shapeClass}" points="${pts}"${style}/>`;
    }

    // --- Held-for-decision safe stand-ins (icon & img) ---
    case 'icon': {
      const iconH = node.media?.height ?? 48;
      const form = node.media?.form ?? 'none';
      const boxSize = form === 'none' ? iconH : iconH + 16;
      const pos = node.media?.pos ?? 'b';
      const padY = 10;
      const boxY = pos === 't' ? y + h - padY - boxSize : y + padY;
      const boxX = cx - boxSize / 2;
      const glyphCy = boxY + boxSize / 2;
      const glyphStroke = tone !== 'gray' ? toneVar(tone) : 'var(--muted)';
      let frameSvg = '';
      if (form === 'circle') {
        frameSvg = `<circle class="${shapeClass}" cx="${fmt(cx)}" cy="${fmt(glyphCy)}" r="${fmt(boxSize / 2)}"${style}/>`;
      } else if (form === 'square') {
        frameSvg = `<rect class="${shapeClass}" x="${fmt(boxX)}" y="${fmt(boxY)}" width="${fmt(boxSize)}" height="${fmt(boxSize)}" rx="3"${style}/>`;
      } else if (form === 'rounded') {
        frameSvg = `<rect class="${shapeClass}" x="${fmt(boxX)}" y="${fmt(boxY)}" width="${fmt(boxSize)}" height="${fmt(boxSize)}" rx="10"${style}/>`;
      }
      return frameSvg + renderIconPlaceholderGlyph(cx, glyphCy, iconH, glyphStroke);
    }

    case 'img': {
      // Safe framed placeholder at requested size — URL is never retained or emitted.
      const imgW = node.media?.width ?? 80;
      const imgH = node.media?.height ?? 60;
      const pos = node.media?.pos ?? 'b';
      const padY = 10;
      const boxY = pos === 't' ? y + h - padY - imgH : y + padY;
      const boxX = cx - imgW / 2;
      const strokeCol = tone !== 'gray' ? toneVar(tone) : 'var(--muted)';
      const pLeft = boxX + imgW * 0.16;
      const pRight = boxX + imgW * 0.84;
      const pBot = boxY + imgH * 0.78;
      const peak1X = boxX + imgW * 0.4;
      const peak1Y = boxY + imgH * 0.42;
      const dipX = boxX + imgW * 0.54;
      const dipY = boxY + imgH * 0.6;
      const peak2X = boxX + imgW * 0.68;
      const peak2Y = boxY + imgH * 0.5;
      const sunX = boxX + imgW * 0.72;
      const sunY = boxY + imgH * 0.28;
      const sunR = Math.max(3, Math.min(6, Math.min(imgW, imgH) * 0.08));
      return (
        `<rect class="${shapeClass} fc-img-frame" x="${fmt(boxX)}" y="${fmt(boxY)}" width="${fmt(imgW)}" height="${fmt(imgH)}" rx="8"${style}/>` +
        `<g class="fc-placeholder-glyph" style="stroke:${strokeCol}">` +
        `<circle cx="${fmt(sunX)}" cy="${fmt(sunY)}" r="${fmt(sunR)}"/>` +
        `<path d="M${fmt(pLeft)},${fmt(pBot)} L${fmt(peak1X)},${fmt(peak1Y)} L${fmt(dipX)},${fmt(dipY)} L${fmt(peak2X)},${fmt(peak2Y)} L${fmt(pRight)},${fmt(pBot)}"/>` +
        `</g>`
      );
    }

    case 'rect':
    default:
      return `<rect class="${shapeClass}" x="${fmt(x)}" y="${fmt(y)}" width="${fmt(w)}" height="${fmt(h)}" rx="10"${style}/>`;
  }
}
