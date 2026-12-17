import type { Arrow, DiagramRow, DiagramStatus, Frame, Lane, LaneMeta, ParseLimits, ParsedDiagram } from './types.ts';

// The Mermaid message arrows the renderer draws. docs/flows/check.py reads this list, so a chart
// that uses another arrow fails the check and no line is dropped unseen. Longer arrows come first.
//   ->>  call          -->>  reply
//   -x   failed call   --x   failed reply
//   -)   async message --)   async reply or progress (open arrowhead, no activation bar)
export const ARROWS = ['-->>', '->>', '--x', '-x', '--)', '-)'] as const;

const MESSAGE = new RegExp(
  `^(\\w+)\\s*(${ARROWS.map((a) => a.replace(/[)]/g, '\\$&')).join('|')})\\s*(\\w+)\\s*:\\s*(.+)$`
);

export const DEFAULT_LIMITS: Readonly<ParseLimits> = Object.freeze({
  maxBytes: 512 * 1024,
  maxLines: 5000,
  maxParticipants: 64,
  maxSteps: 2000,
});

export function utf8ByteLength(value: string): number {
  if (typeof TextEncoder === 'function') {
    return new TextEncoder().encode(value).length;
  }
  return value.length;
}

export function parseSequenceDiagram(src: string, limits?: Partial<ParseLimits>): ParsedDiagram {
  if (typeof src !== 'string') {
    throw new Error('Expected sequence diagram source text.');
  }
  const maxBytes = limits?.maxBytes ?? DEFAULT_LIMITS.maxBytes;
  const maxLines = limits?.maxLines ?? DEFAULT_LIMITS.maxLines;
  const maxParticipants = limits?.maxParticipants ?? DEFAULT_LIMITS.maxParticipants;
  const maxSteps = limits?.maxSteps ?? DEFAULT_LIMITS.maxSteps;

  // Fail fast before allocating UTF-8 bytes on gigantic inputs.
  if (src.length > maxBytes || utf8ByteLength(src) > maxBytes) {
    throw new Error(`Diagram source exceeds the ${maxBytes}-byte limit.`);
  }

  const lines = src.split(/\r?\n/);
  if (lines.length > maxLines) {
    throw new Error(`Diagram source exceeds the ${maxLines}-line limit.`);
  }

  const lanes: Lane[] = [];
  const rows: DiagramRow[] = [];
  const frames: Frame[] = [];
  const stack: Frame[] = [];
  const meta = new Map<string, LaneMeta>();
  const participants = new Set<string>();
  let numbered = false;
  let started = false;
  let status: DiagramStatus = null;

  for (const [index, raw] of lines.entries()) {
    const l = raw.trim();
    function fail(why: string): never {
      throw new Error(`Line ${index + 1}: ${why}`);
    }
    const requireParticipant = (id: string): void => {
      if (!participants.has(id)) fail(`Declare participant ${id} before using it.`);
    };

    let m: RegExpMatchArray | null;
    if ((m = l.match(/^%%\s*lane\s+(\w+)\s+(.*)$/))) {
      const laneId = m[1]!;
      const tokens = m[2]!.trim().split(/\s+/).filter(Boolean);
      const opts = new Map<string, string>();
      for (const token of tokens) {
        const eq = token.indexOf('=');
        if (eq <= 0) fail('Invalid lane option.');
        opts.set(token.slice(0, eq), token.slice(eq + 1));
      }
      const tone = opts.get('tone') ?? 'gray';
      if (!/^[a-zA-Z0-9_-]+$/.test(tone)) fail('Invalid lane tone.');
      meta.set(laneId, { icon: opts.get('icon'), pill: opts.get('pill'), tone });
      continue;
    }
    if (status === null && (m = l.match(/^%%\s*status:\s*(reviewed|draft)\b/))) {
      status = m[1] as 'reviewed' | 'draft';
    }
    // `%%> text` lines explain the step above them; Mermaid treats them as comments.
    if ((m = l.match(/^%%>\s?(.*)$/))) {
      const last = rows.at(-1);
      if (last) {
        last.info = (last.info ? last.info + '\n' : '') + m[1]!;
      }
      continue;
    }
    if (!l || l.startsWith('%%')) continue;
    if (l === 'sequenceDiagram') {
      if (started) fail('Duplicate sequenceDiagram header.');
      started = true;
      continue;
    }
    if (!started) fail('Expected sequenceDiagram as the first statement.');
    if (l === 'autonumber') {
      numbered = true;
      continue;
    }
    if ((m = l.match(/^participant\s+(\w+)(?:\s+as\s+(.+))?$/))) {
      const id = m[1]!;
      if (participants.has(id)) fail(`Duplicate participant ${id}.`);
      if (lanes.length >= maxParticipants) fail(`Diagram exceeds the ${maxParticipants}-participant limit.`);
      participants.add(id);
      const [t = id, s = ''] = (m[2] || id).split('<br/>');
      lanes.push({ id, title: t, sub: s, tone: 'gray' });
      continue;
    }
    if ((m = l.match(/^(alt|loop|opt|par)\b\s*(.*)$/))) {
      stack.push({
        type: m[1] as Frame['type'],
        label: m[2]!,
        start: rows.length,
        end: rows.length,
        sections: [],
        depth: stack.length,
      });
      continue;
    }
    if ((m = l.match(/^(else|and)\b\s*(.*)$/))) {
      const top = stack.at(-1);
      if (!top) fail(`Unexpected ${m[1]!} outside a block.`);
      if (top.type !== (m[1] === 'else' ? 'alt' : 'par')) fail(`Unexpected ${m[1]} in ${top.type}.`);
      top.sections.push({ at: rows.length, word: m[1] as 'else' | 'and', label: m[2]! });
      continue;
    }
    if (l === 'end') {
      const f = stack.pop();
      if (!f) fail('Unexpected end outside a block.');
      if (f.start === rows.length) fail('The block contains no steps.');
      f.end = rows.length;
      frames.push(f);
      continue;
    }
    if ((m = l.match(/^Note\s+over\s+([\w,\s]+):\s*(.+)$/))) {
      const ids = m[1]!.split(',').map((s) => s.trim());
      if (ids.includes('')) fail('Missing participant in Note over.');
      ids.forEach(requireParticipant);
      if (rows.length >= maxSteps) fail(`Diagram exceeds the ${maxSteps}-step limit.`);
      rows.push({ kind: 'note', lanes: ids, text: m[2]! });
      continue;
    }
    if ((m = l.match(MESSAGE))) {
      const from = m[1]!;
      const arrow = m[2] as Arrow;
      const to = m[3]!;
      const text = m[4]!;
      requireParticipant(from);
      requireParticipant(to);
      if (rows.length >= maxSteps) fail(`Diagram exceeds the ${maxSteps}-step limit.`);
      rows.push({ kind: 'msg', from, to, arrow, text });
      continue;
    }
    fail('Unsupported sequence diagram statement.');
  }

  if (!started || !lanes.length) {
    throw new Error('Expected a sequenceDiagram with a declared participant.');
  }
  if (stack.length) {
    throw new Error('A block is missing its end.');
  }
  for (const id of meta.keys()) {
    if (!participants.has(id)) throw new Error(`Lane ${id} has no declared participant.`);
  }
  for (const ln of lanes) {
    const laneMeta = meta.get(ln.id);
    if (laneMeta) {
      ln.tone = laneMeta.tone;
      if (laneMeta.icon !== undefined) ln.icon = laneMeta.icon;
      if (laneMeta.pill !== undefined) ln.pill = laneMeta.pill;
    }
  }

  return { lanes, rows, frames, numbered, status };
}
