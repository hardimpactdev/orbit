export const ICON_NAMES = [
  'terminal',
  'desktop',
  'mobile',
  'browser',
  'hub',
  'workflow',
  'server',
  'database',
  'cloud',
  'lsp',
] as const;

// The shield's former name, which a saved chart may still select. A new chart names the icon `hub`.
const FORMER_ICONS: Record<string, string> = { gateway: 'hub' };

export function icon(
  requested: string | undefined,
  x: number,
  y: number,
  title: string,
  esc: (s: string) => string
): string {
  const paths: Record<string, string> = {
    terminal: `M${x - 6},${y - 4} l4,4 l-4,4 M${x},${y + 4} h6`,
    desktop: `M${x - 7},${y - 6} h14 v9 h-14 z M${x - 3},${y + 6} h6 M${x},${y + 3} v3`,
    mobile: `M${x - 4.5},${y - 7} h9 v14 h-9 z M${x - 1.5},${y + 4.5} h3`,
    browser: `M${x - 7},${y - 6} h14 v12 h-14 z M${x - 7},${y - 2} h14`,
    hub: `M${x},${y - 7} l6,2.5 v4 c0,4 -3,6.5 -6,7.5 c-3,-1 -6,-3.5 -6,-7.5 v-4 z`,
    workflow: `M${x - 3},${y - 4} h6 M${x - 5},${y - 2} l3.6,5.2 M${x + 5},${y - 2} l-3.6,5.2`,
    server: `M${x - 7},${y - 7} h14 v6 h-14 z M${x - 7},${y + 1} h14 v6 h-14 z`,
    database: `M${x - 6},${y - 4.5} a6,2.2 0 1,0 12,0 a6,2.2 0 1,0 -12,0 M${x - 6},${y - 4.5} v9 a6,2.2 0 0,0 12,0 v-9 M${x - 6},${y} a6,2.2 0 0,0 12,0`,
    cloud: `M${x - 4},${y + 5} h8.5 a3.5,3.5 0 0,0 .4,-7 a5,5 0 0,0 -9.6,-1.2 a4.1,4.1 0 0,0 .7,8.2 z`,
    lsp: `M${x - 5},${y - 4} l-3,4 l3,4 M${x + 5},${y - 4} l3,4 l-3,4 M${x + 1.5},${y - 6} l-3,12`,
  };
  const name = requested && Object.hasOwn(FORMER_ICONS, requested) ? FORMER_ICONS[requested] : requested;
  const p = name && Object.hasOwn(paths, name) ? paths[name] : undefined;
  if (!p) {
    return `<text class="glyph-t" x="${x}" y="${y + 4.5}" text-anchor="middle">${esc(title[0] ?? '')}</text>`;
  }
  const dots =
    name === 'workflow'
      ? [
          [x - 5, y - 4],
          [x + 5, y - 4],
          [x, y + 5],
        ]
          .map(([a, b]) => `<circle cx="${a}" cy="${b}" r="2.2" class="glyph"/>`)
          .join('')
      : name === 'server'
        ? `<circle cx="${x + 4}" cy="${y - 4}" r=".9" class="glyph-f"/><circle cx="${x + 4}" cy="${y + 4}" r=".9" class="glyph-f"/>`
        : '';
  return `<path d="${p}" class="glyph"/>${dots}`;
}
